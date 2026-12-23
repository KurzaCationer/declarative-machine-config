use dmc_core::command::CommandSpec;
use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
};
use dmc_core::state::LedgerEntry;
use dmc_core::{CoreError, Result};

use super::{normalize_py_name, plan_toolchain_action, present_state};

/// `uv tool` Python CLI tools Provider.
#[derive(Debug, Default)]
pub struct UvProvider;

fn uv_tool_list_has(stdout: &str, spec: &str) -> bool {
    let target = normalize_py_name(spec);
    stdout.lines().any(|raw| {
        if raw.trim().is_empty() || raw.starts_with(char::is_whitespace) || raw.starts_with('-') {
            return false;
        }
        if raw.starts_with("No tools installed") {
            return false;
        }
        let Some(name) = raw.split_whitespace().next() else {
            return false;
        };
        normalize_py_name(name) == target
    })
}

impl Provider for UvProvider {
    fn id(&self) -> &'static str {
        "uv"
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
        ledger_entry: Option<&LedgerEntry>,
    ) -> Result<InspectState> {
        if ctx.runner.which("uv").is_none() {
            return Ok(InspectState::Absent);
        }
        let spec = resource.resource_id().item_id().to_string();
        let out = ctx.runner.run(&CommandSpec::new("uv", ["tool", "list"]))?;
        if out.success() && uv_tool_list_has(&out.stdout, &spec) {
            Ok(present_state(ledger_entry))
        } else {
            Ok(InspectState::Absent)
        }
    }

    fn plan(
        &self,
        _ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        ledger_entry: Option<&LedgerEntry>,
        observed: &InspectState,
    ) -> Result<PlannedAction> {
        Ok(plan_toolchain_action(
            "uv",
            resource,
            ledger_entry,
            observed,
            "install",
        ))
    }

    fn apply(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        _action: &PlannedAction,
        ledger_entry: Option<&LedgerEntry>,
    ) -> Result<ApplyOutcome> {
        let spec = resource.resource_id().item_id().to_string();
        let out = ctx
            .runner
            .run(&CommandSpec::new("uv", ["tool", "install", &spec]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "uv".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("uv tool install failed: {}", out.stderr.trim()),
            });
        }
        let provenance = ledger_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        Ok(ApplyOutcome::Changed {
            entry: Some(LedgerEntry::new("uv", &spec, provenance)),
            message: format!("installed uv:{spec}"),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LedgerEntry) -> Result<ApplyOutcome> {
        let name = normalize_py_name(&entry.id);
        let out = ctx
            .runner
            .run(&CommandSpec::new("uv", ["tool", "uninstall", &name]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "uv".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("uv tool uninstall failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan uv:{}", entry.id),
        })
    }

    fn upgrade(&self, ctx: &ProviderContext<'_>) -> Result<Option<String>> {
        if ctx.runner.which("uv").is_none() {
            return Ok(None);
        }
        let out = ctx
            .runner
            .run(&CommandSpec::new("uv", ["tool", "upgrade", "--all"]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "uv".to_string(),
                resource_id: "upgrade".to_string(),
                message: format!("uv tool upgrade --all failed: {}", out.stderr.trim()),
            });
        }
        Ok(Some("upgraded uv tools".to_string()))
    }
}
