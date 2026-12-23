use std::collections::BTreeMap;

use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance, shell_command_spec};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
    ProviderHealth,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, Result};

/// Escape-hatch idempotent Task Provider (`check`, `apply`, optional `remove`, `elevated`).
#[derive(Debug, Default)]
pub struct TaskProvider;

impl Provider for TaskProvider {
    fn id(&self) -> &'static str {
        "task"
    }

    fn phase(&self) -> ExecutionPhase {
        ExecutionPhase::OsSettings
    }

    fn requires_elevation(&self, action: &PlannedActionKind, resource: &DesiredResource) -> bool {
        match resource {
            DesiredResource::Task(t) => t.elevated && action.is_mutating(),
            _ => false,
        }
    }

    fn prune_requires_elevation(&self, entry: &LocalStateEntry) -> bool {
        let has_remove = entry
            .metadata
            .get("remove")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty());
        has_remove
            && entry
                .metadata
                .get("elevated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
    }

    fn inspect(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> Result<InspectState> {
        let DesiredResource::Task(task) = resource else {
            return Err(CoreError::Provider {
                provider: "task".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: "expected task resource".to_string(),
            });
        };

        // Never execute elevated commands during read-only drift checks (`dmc status` / `dmc diff`).
        if ctx.read_only && task.elevated {
            return Ok(InspectState::PresentDrifted {
                content_hash: None,
                diff: None,
                reason: "elevated task check skipped in read-only mode".to_string(),
                metadata: BTreeMap::from([("skip".into(), serde_json::Value::Bool(true))]),
            });
        }

        let spec = shell_command_spec(
            &task.check,
            task.shell.as_deref(),
            &ctx.facts.os,
            task.elevated,
        );
        let out = ctx.runner.run(&spec)?;
        if out.success() {
            if local_state_entry.is_some() {
                Ok(InspectState::PresentMatching {
                    content_hash: None,
                    metadata: BTreeMap::new(),
                })
            } else {
                Ok(InspectState::PresentPreExisting {
                    content_hash: None,
                    metadata: BTreeMap::new(),
                })
            }
        } else {
            Ok(InspectState::Absent)
        }
    }

    fn plan(
        &self,
        _ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        local_state_entry: Option<&LocalStateEntry>,
        observed: &InspectState,
    ) -> Result<PlannedAction> {
        let elevated = match resource {
            DesiredResource::Task(t) => t.elevated,
            _ => false,
        };
        let (kind, reason) = match (observed, local_state_entry) {
            (InspectState::Absent, Some(e)) if e.provenance == Provenance::Installed => (
                PlannedActionKind::Reinstall,
                "task check failed; re-applying".to_string(),
            ),
            (InspectState::Absent, _) => (PlannedActionKind::Create, "run task apply".to_string()),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "task check already passes (recording as pre-existing)".to_string(),
            ),
            (
                InspectState::PresentDrifted {
                    metadata, reason, ..
                },
                _,
            ) if metadata.get("skip") == Some(&serde_json::Value::Bool(true)) => {
                (PlannedActionKind::Skip, reason.clone())
            }
            _ => (PlannedActionKind::Noop, "task check passes".to_string()),
        };

        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "task".to_string(),
            phase: ExecutionPhase::OsSettings,
            kind,
            elevated: elevated && kind.is_mutating(),
            reason,
            diff: None,
            requires_interactive_prompt: false,
        })
    }

    fn apply(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        _action: &PlannedAction,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> Result<ApplyOutcome> {
        let DesiredResource::Task(task) = resource else {
            return Err(CoreError::Provider {
                provider: "task".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: "expected task resource".to_string(),
            });
        };
        let spec = shell_command_spec(
            &task.apply,
            task.shell.as_deref(),
            &ctx.facts.os,
            task.elevated,
        );
        let out = ctx.runner.run(&spec)?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "task".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!(
                    "task apply exited with {}: {}",
                    out.status_code,
                    out.stderr.trim()
                ),
            });
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        let mut entry = LocalStateEntry::new("task", &task.name, provenance);
        entry
            .metadata
            .insert("elevated".into(), serde_json::Value::Bool(task.elevated));
        if let Some(shell) = &task.shell {
            entry
                .metadata
                .insert("shell".into(), serde_json::Value::String(shell.clone()));
        }
        if let Some(remove) = &task.remove {
            entry
                .metadata
                .insert("remove".into(), serde_json::Value::String(remove.clone()));
        }
        Ok(ApplyOutcome::Changed {
            entry: Some(entry),
            message: format!("applied task:{}", task.name),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let Some(remove_cmd) = entry
            .metadata
            .get("remove")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        else {
            return Ok(ApplyOutcome::Pruned {
                message: format!("untracked task:{} (no remove command declared)", entry.id),
            });
        };
        let elevated = entry
            .metadata
            .get("elevated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let shell = entry.metadata.get("shell").and_then(|v| v.as_str());
        let spec = shell_command_spec(remove_cmd, shell, &ctx.facts.os, elevated);
        let out = ctx.runner.run(&spec)?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "task".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!(
                    "task remove exited with {}: {}",
                    out.status_code,
                    out.stderr.trim()
                ),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan task:{}", entry.id),
        })
    }

    fn health_check(&self, _ctx: &ProviderContext<'_>) -> ProviderHealth {
        ProviderHealth {
            provider: "task".to_string(),
            available: true,
            detail: "shell task runner ready".to_string(),
        }
    }
}
