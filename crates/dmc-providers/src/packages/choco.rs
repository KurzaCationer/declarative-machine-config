use std::collections::BTreeMap;

use dmc_core::command::CommandSpec;
use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
    ProviderHealth,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, Result};

/// Windows Chocolatey Provider (always batched into the single UAC elevated worker).
#[derive(Debug, Default)]
pub struct ChocoProvider;

impl ChocoProvider {
    /// Match Chocolatey `--limit-output` lines (`<id>|<version>`).
    pub fn limit_output_contains(stdout: &str, pkg: &str) -> bool {
        stdout.lines().any(|line| {
            line.split('|')
                .next()
                .is_some_and(|name| name.trim().eq_ignore_ascii_case(pkg))
        })
    }
}

impl Provider for ChocoProvider {
    fn id(&self) -> &'static str {
        "choco"
    }

    fn phase(&self) -> ExecutionPhase {
        ExecutionPhase::Packages
    }

    fn requires_elevation(&self, action: &PlannedActionKind, _resource: &DesiredResource) -> bool {
        action.is_mutating()
    }

    fn prune_requires_elevation(&self, _entry: &LocalStateEntry) -> bool {
        true
    }

    fn inspect(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> Result<InspectState> {
        if ctx.runner.which("choco").is_none() {
            return Ok(InspectState::Absent);
        }
        let pkg = resource.resource_id().item_id().to_string();
        let out = ctx.runner.run(&CommandSpec::new(
            "choco",
            ["list", "--exact", &pkg, "--limit-output"],
        ))?;
        if out.success() && Self::limit_output_contains(&out.stdout, &pkg) {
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
        let (kind, reason) = match (observed, local_state_entry) {
            (InspectState::Absent, Some(e)) if e.provenance == Provenance::Installed => (
                PlannedActionKind::Reinstall,
                "managed choco package missing; reinstalling",
            ),
            (InspectState::Absent, _) => (PlannedActionKind::Create, "install via choco"),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "already installed (recording as pre-existing)",
            ),
            _ => (PlannedActionKind::Noop, "already installed"),
        };

        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "choco".to_string(),
            phase: ExecutionPhase::Packages,
            kind,
            elevated: kind.is_mutating(),
            reason: reason.to_string(),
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
        if ctx.runner.which("choco").is_none() {
            return Err(CoreError::Provider {
                provider: "choco".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: "choco is declared in your config but not installed on PATH".to_string(),
            });
        }
        let pkg = resource.resource_id().item_id().to_string();
        let mut args = vec!["install", &pkg];
        if ctx.yes || !ctx.interactive {
            args.push("-y");
        }
        let out = ctx
            .runner
            .run(&CommandSpec::new("choco", args).elevated(true))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "choco".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("choco install failed: {}", out.stderr.trim()),
            });
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        Ok(ApplyOutcome::Changed {
            entry: Some(LocalStateEntry::new("choco", &pkg, provenance)),
            message: format!("installed choco:{pkg}"),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let mut args = vec!["uninstall", &entry.id];
        if ctx.yes || !ctx.interactive {
            args.push("-y");
        }
        let out = ctx
            .runner
            .run(&CommandSpec::new("choco", args).elevated(true))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "choco".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("choco uninstall failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan choco:{}", entry.id),
        })
    }

    fn upgrade(&self, ctx: &ProviderContext<'_>) -> Result<Option<String>> {
        if ctx.runner.which("choco").is_none() {
            return Ok(None);
        }
        let mut args = vec!["upgrade", "all"];
        if ctx.yes {
            args.push("-y");
        }
        let out = ctx
            .runner
            .run(&CommandSpec::new("choco", args).elevated(true))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "choco".to_string(),
                resource_id: "upgrade".to_string(),
                message: format!("choco upgrade failed: {}", out.stderr.trim()),
            });
        }
        Ok(Some("upgraded choco packages".to_string()))
    }

    fn health_check(&self, ctx: &ProviderContext<'_>) -> ProviderHealth {
        let available = ctx.runner.which("choco").is_some();
        ProviderHealth {
            provider: "choco".to_string(),
            available,
            detail: if available {
                "choco found on PATH".to_string()
            } else {
                "choco not found on PATH".to_string()
            },
        }
    }
}
