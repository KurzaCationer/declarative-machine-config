use std::collections::BTreeMap;

use dmc_core::command::CommandSpec;
use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
    ProviderHealth,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, Result};

/// Tier-2 best-effort Fedora/RHEL `dnf` Provider.
///
/// Uses `rpm -q` for exact inspection and batches privileged `dnf` calls into
/// the single elevation boundary (ADR 0005).
#[derive(Debug, Default)]
pub struct DnfProvider;

impl Provider for DnfProvider {
    fn id(&self) -> &'static str {
        "dnf"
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
        let pkg = resource.resource_id().item_id().to_string();
        let out = ctx.runner.run(&CommandSpec::new("rpm", ["-q", &pkg]))?;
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
                "managed dnf package was removed; reinstalling",
            ),
            (InspectState::Absent, _) => (PlannedActionKind::Create, "install via dnf"),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "already installed (recording as pre-existing)",
            ),
            _ => (PlannedActionKind::Noop, "already installed"),
        };

        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "dnf".to_string(),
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
        let pkg = resource.resource_id().item_id().to_string();
        let mut args = vec!["install"];
        if ctx.yes {
            args.push("-y");
        }
        args.push(&pkg);

        let out = ctx.runner.run(
            &CommandSpec::new("dnf", args)
                .elevated(true)
                .interactive(!ctx.yes && ctx.interactive),
        )?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "dnf".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("dnf install failed: {}", out.stderr.trim()),
            });
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        Ok(ApplyOutcome::Changed {
            entry: Some(LocalStateEntry::new("dnf", &pkg, provenance)),
            message: format!("installed dnf:{pkg}"),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let mut args = vec!["remove"];
        if ctx.yes {
            args.push("-y");
        }
        args.push(&entry.id);
        let out = ctx.runner.run(
            &CommandSpec::new("dnf", args)
                .elevated(true)
                .interactive(!ctx.yes && ctx.interactive),
        )?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "dnf".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("dnf remove failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan dnf:{}", entry.id),
        })
    }

    fn upgrade(&self, ctx: &ProviderContext<'_>) -> Result<Option<String>> {
        if ctx.runner.which("dnf").is_none() {
            return Ok(None);
        }
        let mut args = vec!["upgrade"];
        if ctx.yes {
            args.push("-y");
        }
        let out = ctx.runner.run(
            &CommandSpec::new("dnf", args)
                .elevated(true)
                .interactive(!ctx.yes && ctx.interactive),
        )?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "dnf".to_string(),
                resource_id: "upgrade".to_string(),
                message: format!("dnf upgrade failed: {}", out.stderr.trim()),
            });
        }
        Ok(Some("upgraded dnf packages".to_string()))
    }

    fn health_check(&self, ctx: &ProviderContext<'_>) -> ProviderHealth {
        let has_dnf = ctx.runner.which("dnf").is_some();
        let has_rpm = ctx.runner.which("rpm").is_some();
        let available = has_dnf && has_rpm;
        ProviderHealth {
            provider: "dnf".to_string(),
            available,
            detail: match (has_dnf, has_rpm) {
                (true, true) => "dnf and rpm found on PATH".to_string(),
                (false, _) => "dnf not found on PATH".to_string(),
                (true, false) => "rpm not found on PATH".to_string(),
            },
        }
    }
}
