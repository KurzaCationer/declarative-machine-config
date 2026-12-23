use std::collections::BTreeMap;

use dmc_core::command::{CommandRunner, CommandSpec};
use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
    ProviderHealth,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, OsScope, Result};

fn systemctl_args<'a>(scope: OsScope, verb: &'a str, unit: &'a str) -> Vec<&'a str> {
    if scope.is_privileged() {
        vec![verb, unit]
    } else {
        vec!["--user", verb, unit]
    }
}

fn query_enabled(runner: &dyn CommandRunner, scope: OsScope, unit: &str) -> Result<(bool, String)> {
    let args = systemctl_args(scope, "is-enabled", unit);
    let out = runner.run(&CommandSpec::new("systemctl", args))?;
    let raw = out.stdout.trim().to_string();
    let is_enabled = out.success() && (raw == "enabled" || raw == "enabled-runtime");
    Ok((is_enabled, raw))
}

fn query_active(runner: &dyn CommandRunner, scope: OsScope, unit: &str) -> Result<(bool, String)> {
    let args = systemctl_args(scope, "is-active", unit);
    let out = runner.run(&CommandSpec::new("systemctl", args))?;
    let raw = out.stdout.trim().to_string();
    let is_active = out.success() && raw == "active";
    Ok((is_active, raw))
}

fn set_enabled(runner: &dyn CommandRunner, scope: OsScope, unit: &str, enable: bool) -> Result<()> {
    let verb = if enable { "enable" } else { "disable" };
    let args = systemctl_args(scope, verb, unit);
    let out = runner.run(&CommandSpec::new("systemctl", args).elevated(scope.is_privileged()))?;
    if !out.success() {
        return Err(CoreError::Provider {
            provider: "systemd".into(),
            resource_id: format!("systemd:{}:{unit}", scope.as_str()),
            message: format!("systemctl {verb} {unit} failed: {}", out.stderr.trim()),
        });
    }
    Ok(())
}

fn set_active(runner: &dyn CommandRunner, scope: OsScope, unit: &str, active: bool) -> Result<()> {
    let verb = if active { "start" } else { "stop" };
    let args = systemctl_args(scope, verb, unit);
    let out = runner.run(&CommandSpec::new("systemctl", args).elevated(scope.is_privileged()))?;
    if !out.success() {
        return Err(CoreError::Provider {
            provider: "systemd".into(),
            resource_id: format!("systemd:{}:{unit}", scope.as_str()),
            message: format!("systemctl {verb} {unit} failed: {}", out.stderr.trim()),
        });
    }
    Ok(())
}

fn entry_scope(entry: &LocalStateEntry) -> OsScope {
    match entry
        .metadata
        .get("scope")
        .and_then(|v| v.as_str())
        .unwrap_or("user")
    {
        "system" | "machine" => OsScope::System,
        _ => OsScope::User,
    }
}

/// Reversible Linux `systemd` unit Provider (`--user` unprivileged & system elevated).
#[derive(Debug, Default)]
pub struct SystemdProvider;

impl Provider for SystemdProvider {
    fn id(&self) -> &'static str {
        "systemd"
    }

    fn phase(&self) -> ExecutionPhase {
        ExecutionPhase::OsSettings
    }

    fn requires_elevation(&self, action: &PlannedActionKind, resource: &DesiredResource) -> bool {
        match resource {
            DesiredResource::Systemd(s) => s.scope.is_privileged() && action.is_mutating(),
            _ => false,
        }
    }

    fn prune_requires_elevation(&self, entry: &LocalStateEntry) -> bool {
        entry_scope(entry).is_privileged()
    }

    fn can_prune_pre_existing(&self, entry: &LocalStateEntry) -> bool {
        entry
            .metadata
            .get("prior_modified")
            .and_then(|v| v.as_bool())
            == Some(true)
    }

    fn inspect(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> Result<InspectState> {
        let DesiredResource::Systemd(svc) = resource else {
            return Err(CoreError::Provider {
                provider: "systemd".into(),
                resource_id: resource.resource_id().to_string(),
                message: "expected systemd resource".into(),
            });
        };
        if ctx.runner.which("systemctl").is_none() {
            return Ok(InspectState::Absent);
        }

        let mut diffs = Vec::new();
        if let Some(want_enabled) = svc.enabled {
            let (live_enabled, raw) = query_enabled(ctx.runner, svc.scope, &svc.unit)?;
            if live_enabled != want_enabled {
                diffs.push(format!("enabled: {raw} -> {want_enabled}"));
            }
        }
        if let Some(want_active) = svc.active {
            let (live_active, raw) = query_active(ctx.runner, svc.scope, &svc.unit)?;
            if live_active != want_active {
                diffs.push(format!("active: {raw} -> {want_active}"));
            }
        }

        if diffs.is_empty() {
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
            Ok(InspectState::PresentDrifted {
                content_hash: None,
                diff: Some(diffs.join(", ")),
                reason: format!("systemd unit {} state differs", svc.unit),
                metadata: BTreeMap::new(),
            })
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
            DesiredResource::Systemd(s) => s.scope.is_privileged(),
            _ => false,
        };
        let (kind, reason, diff) = match (observed, local_state_entry) {
            (InspectState::Absent, _) => (
                PlannedActionKind::Skip,
                "systemctl not available on this machine".to_string(),
                None,
            ),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "systemd unit already matches desired state (recording as pre-existing)"
                    .to_string(),
                None,
            ),
            (InspectState::PresentDrifted { diff, reason, .. }, _) => {
                (PlannedActionKind::Update, reason.clone(), diff.clone())
            }
            _ => (
                PlannedActionKind::Noop,
                "systemd unit matches desired state".to_string(),
                None,
            ),
        };
        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "systemd".to_string(),
            phase: ExecutionPhase::OsSettings,
            kind,
            elevated: elevated && kind.is_mutating(),
            reason,
            diff,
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
        let DesiredResource::Systemd(svc) = resource else {
            return Err(CoreError::Provider {
                provider: "systemd".into(),
                resource_id: resource.resource_id().to_string(),
                message: "expected systemd resource".into(),
            });
        };

        let prior_enabled = if svc.enabled.is_some() {
            Some(query_enabled(ctx.runner, svc.scope, &svc.unit)?)
        } else {
            None
        };
        let prior_active = if svc.active.is_some() {
            Some(query_active(ctx.runner, svc.scope, &svc.unit)?)
        } else {
            None
        };

        if let Some(want_enabled) = svc.enabled
            && prior_enabled
                .as_ref()
                .is_some_and(|(e, _)| *e != want_enabled)
        {
            set_enabled(ctx.runner, svc.scope, &svc.unit, want_enabled)?;
        }
        if let Some(want_active) = svc.active
            && prior_active
                .as_ref()
                .is_some_and(|(a, _)| *a != want_active)
        {
            set_active(ctx.runner, svc.scope, &svc.unit, want_active)?;
        }

        // Preserve original pre-dmc enablement/active state across repeated updates.
        let (provenance, prior, prior_modified) = if let Some(prev) = local_state_entry
            && let Some(saved) = prev.metadata.get("prior").cloned()
        {
            let pm = prev
                .metadata
                .get("prior_modified")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            (prev.provenance, saved, pm)
        } else {
            (
                Provenance::PreExisting,
                serde_json::json!({
                    "enabled": prior_enabled.as_ref().map(|(e, _)| *e),
                    "enabled_raw": prior_enabled.as_ref().map(|(_, r)| r.as_str()),
                    "active": prior_active.as_ref().map(|(a, _)| *a),
                }),
                true,
            )
        };

        let mut entry = LocalStateEntry::new("systemd", svc.canonical_item_id(), provenance);
        entry.metadata.insert(
            "scope".into(),
            serde_json::Value::String(svc.scope.as_str().to_string()),
        );
        entry
            .metadata
            .insert("unit".into(), serde_json::Value::String(svc.unit.clone()));
        entry.metadata.insert("prior".into(), prior);
        entry.metadata.insert(
            "prior_modified".into(),
            serde_json::Value::Bool(prior_modified),
        );

        Ok(ApplyOutcome::Changed {
            entry: Some(entry),
            message: format!("updated systemd:{}", svc.canonical_item_id()),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let scope = entry_scope(entry);
        let unit = entry
            .metadata
            .get("unit")
            .and_then(|v| v.as_str())
            .unwrap_or(&entry.id);
        let Some(prior) = entry.metadata.get("prior") else {
            return Ok(ApplyOutcome::Pruned {
                message: format!("untracked systemd:{} (no prior state recorded)", entry.id),
            });
        };

        if let Some(prev_enabled) = prior.get("enabled").and_then(|v| v.as_bool()) {
            set_enabled(ctx.runner, scope, unit, prev_enabled)?;
        }
        if let Some(prev_active) = prior.get("active").and_then(|v| v.as_bool()) {
            set_active(ctx.runner, scope, unit, prev_active)?;
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("restored prior state for systemd:{}", entry.id),
        })
    }

    fn health_check(&self, ctx: &ProviderContext<'_>) -> ProviderHealth {
        let available = ctx.runner.which("systemctl").is_some();
        ProviderHealth {
            provider: "systemd".to_string(),
            available,
            detail: if available {
                "systemctl found on PATH".to_string()
            } else {
                "systemctl not available (Linux only)".to_string()
            },
        }
    }
}
