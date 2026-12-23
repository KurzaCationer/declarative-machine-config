use dmc_core::command::CommandSpec;
use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
    ProviderHealth,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, Result};

use super::{plan_toolchain_action, present_state};

/// Parameterized Provider for VS Code-family extensions (`code`, `codium`, `cursor`).
#[derive(Debug, Clone, Copy)]
pub struct EditorExtensionProvider {
    provider_id: &'static str,
    cli_binary: &'static str,
}

impl EditorExtensionProvider {
    pub const fn vscode() -> Self {
        Self {
            provider_id: "vscode",
            cli_binary: "code",
        }
    }

    pub const fn vscodium() -> Self {
        Self {
            provider_id: "vscodium",
            cli_binary: "codium",
        }
    }

    pub const fn cursor() -> Self {
        Self {
            provider_id: "cursor",
            cli_binary: "cursor",
        }
    }
}

impl Provider for EditorExtensionProvider {
    fn id(&self) -> &'static str {
        self.provider_id
    }

    fn phase(&self) -> ExecutionPhase {
        ExecutionPhase::Toolchains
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
        if ctx.runner.which(self.cli_binary).is_none() {
            return Ok(InspectState::Absent);
        }
        let ext = resource.resource_id().item_id().to_string();
        let out = ctx
            .runner
            .run(&CommandSpec::new(self.cli_binary, ["--list-extensions"]))?;
        // Extension IDs are case-insensitive in VS Code-family editors.
        let found = out
            .stdout
            .lines()
            .any(|line| line.trim().eq_ignore_ascii_case(&ext));
        if out.success() && found {
            Ok(present_state(local_state_entry))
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
        Ok(plan_toolchain_action(
            self.provider_id,
            resource,
            local_state_entry,
            observed,
            "install extension",
        ))
    }

    fn apply(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        _action: &PlannedAction,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> Result<ApplyOutcome> {
        let ext = resource.resource_id().item_id().to_string();
        let out = ctx.runner.run(&CommandSpec::new(
            self.cli_binary,
            ["--install-extension", &ext],
        ))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: self.provider_id.to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!(
                    "{} --install-extension failed: {}",
                    self.cli_binary,
                    out.stderr.trim()
                ),
            });
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        Ok(ApplyOutcome::Changed {
            entry: Some(LocalStateEntry::new(self.provider_id, &ext, provenance)),
            message: format!("installed {}:{ext}", self.provider_id),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let out = ctx.runner.run(&CommandSpec::new(
            self.cli_binary,
            ["--uninstall-extension", &entry.id],
        ))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: self.provider_id.to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!(
                    "{} --uninstall-extension failed: {}",
                    self.cli_binary,
                    out.stderr.trim()
                ),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan {}:{}", self.provider_id, entry.id),
        })
    }

    fn health_check(&self, ctx: &ProviderContext<'_>) -> ProviderHealth {
        let available = ctx.runner.which(self.cli_binary).is_some();
        ProviderHealth {
            provider: self.provider_id.to_string(),
            available,
            detail: if available {
                format!("{} found on PATH", self.cli_binary)
            } else {
                format!("{} not found on PATH", self.cli_binary)
            },
        }
    }
}
