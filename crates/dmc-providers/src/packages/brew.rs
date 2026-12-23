use std::collections::BTreeMap;

use dmc_core::command::CommandSpec;
use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, Result};

/// Tier-2 best-effort Homebrew (`brew`) Provider for macOS (unprivileged).
#[derive(Debug, Default)]
pub struct BrewProvider;

impl BrewProvider {
    /// Match `<pkg> <version>...` output from `brew list --versions <pkg>`.
    pub fn versions_output_contains(stdout: &str, pkg: &str) -> bool {
        stdout.lines().any(|line| {
            line.split_whitespace()
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case(pkg))
        })
    }
}

impl Provider for BrewProvider {
    fn id(&self) -> &'static str {
        "brew"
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
        let pkg = resource.resource_id().item_id().to_string();
        let out = ctx
            .runner
            .run(&CommandSpec::new("brew", ["list", "--versions", &pkg]))?;
        if out.success() && Self::versions_output_contains(&out.stdout, &pkg) {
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
                "managed brew package was removed; reinstalling",
            ),
            (InspectState::Absent, _) => (PlannedActionKind::Create, "install via brew"),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "already installed (recording as pre-existing)",
            ),
            _ => (PlannedActionKind::Noop, "already installed"),
        };

        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "brew".to_string(),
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
        let pkg = resource.resource_id().item_id().to_string();
        let out = ctx
            .runner
            .run(&CommandSpec::new("brew", ["install", &pkg]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "brew".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("brew install failed: {}", out.stderr.trim()),
            });
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        Ok(ApplyOutcome::Changed {
            entry: Some(LocalStateEntry::new("brew", &pkg, provenance)),
            message: format!("installed brew:{pkg}"),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let out = ctx
            .runner
            .run(&CommandSpec::new("brew", ["uninstall", &entry.id]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "brew".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("brew uninstall failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan brew:{}", entry.id),
        })
    }

    fn upgrade(&self, ctx: &ProviderContext<'_>) -> Result<Option<String>> {
        if ctx.runner.which("brew").is_none() {
            return Ok(None);
        }
        let update = ctx.runner.run(&CommandSpec::new("brew", ["update"]))?;
        if !update.success() {
            return Err(CoreError::Provider {
                provider: "brew".to_string(),
                resource_id: "upgrade".to_string(),
                message: format!("brew update failed: {}", update.stderr.trim()),
            });
        }
        let out = ctx.runner.run(&CommandSpec::new("brew", ["upgrade"]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "brew".to_string(),
                resource_id: "upgrade".to_string(),
                message: format!("brew upgrade failed: {}", out.stderr.trim()),
            });
        }
        Ok(Some("upgraded brew packages".to_string()))
    }
}
