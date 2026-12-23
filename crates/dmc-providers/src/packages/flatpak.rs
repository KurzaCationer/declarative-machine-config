use std::collections::BTreeMap;

use dmc_core::command::CommandSpec;
use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, Result};

/// Tier-2 best-effort Flatpak Provider (user-space `--user`, unprivileged).
#[derive(Debug, Default)]
pub struct FlatpakProvider;

impl Provider for FlatpakProvider {
    fn id(&self) -> &'static str {
        "flatpak"
    }

    fn phase(&self) -> ExecutionPhase {
        ExecutionPhase::Packages
    }

    fn requires_elevation(&self, _action: &PlannedActionKind, _resource: &DesiredResource) -> bool {
        false
    }

    fn inspect(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> Result<InspectState> {
        let app_id = resource.resource_id().item_id().to_string();
        let out = ctx
            .runner
            .run(&CommandSpec::new("flatpak", ["info", "--user", &app_id]))?;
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
        let (kind, reason) = match (observed, local_state_entry) {
            (InspectState::Absent, Some(e)) if e.provenance == Provenance::Installed => (
                PlannedActionKind::Reinstall,
                "managed flatpak was removed; reinstalling",
            ),
            (InspectState::Absent, _) => (PlannedActionKind::Create, "install via flatpak --user"),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "already installed (recording as pre-existing)",
            ),
            _ => (PlannedActionKind::Noop, "already installed"),
        };

        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "flatpak".to_string(),
            phase: ExecutionPhase::Packages,
            kind,
            elevated: false,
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
        let app_id = resource.resource_id().item_id().to_string();
        let mut args = vec!["install", "--user"];
        if ctx.yes {
            args.push("-y");
        }
        args.push(&app_id);

        let out = ctx
            .runner
            .run(&CommandSpec::new("flatpak", args).interactive(!ctx.yes && ctx.interactive))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "flatpak".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("flatpak install failed: {}", out.stderr.trim()),
            });
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        Ok(ApplyOutcome::Changed {
            entry: Some(LocalStateEntry::new("flatpak", &app_id, provenance)),
            message: format!("installed flatpak:{app_id}"),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let mut args = vec!["uninstall", "--user"];
        if ctx.yes {
            args.push("-y");
        }
        args.push(&entry.id);
        let out = ctx
            .runner
            .run(&CommandSpec::new("flatpak", args).interactive(!ctx.yes && ctx.interactive))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "flatpak".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("flatpak uninstall failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan flatpak:{}", entry.id),
        })
    }

    fn upgrade(&self, ctx: &ProviderContext<'_>) -> Result<Option<String>> {
        if ctx.runner.which("flatpak").is_none() {
            return Ok(None);
        }
        let mut args = vec!["update", "--user"];
        if ctx.yes {
            args.push("-y");
        }
        let out = ctx
            .runner
            .run(&CommandSpec::new("flatpak", args).interactive(!ctx.yes && ctx.interactive))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "flatpak".to_string(),
                resource_id: "upgrade".to_string(),
                message: format!("flatpak update failed: {}", out.stderr.trim()),
            });
        }
        Ok(Some("upgraded user flatpak packages".to_string()))
    }
}
