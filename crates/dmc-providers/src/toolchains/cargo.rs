use dmc_core::command::CommandSpec;
use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, Result};

use super::{plan_toolchain_action, present_state, split_name_version};

/// `cargo install` binaries Provider.
#[derive(Debug, Default)]
pub struct CargoProvider;

fn cargo_list_has(stdout: &str, spec: &str) -> bool {
    let (name, want_ver) = split_name_version(spec);
    stdout.lines().any(|raw| {
        if raw.starts_with(char::is_whitespace) {
            return false;
        }
        let mut parts = raw.split_whitespace();
        let Some(pkg) = parts.next() else {
            return false;
        };
        if pkg != name {
            return false;
        }
        match want_ver {
            None => true,
            Some(ver) => parts
                .next()
                .map(|v| v.trim_start_matches('v').trim_end_matches(':'))
                .is_some_and(|v| v == ver),
        }
    })
}

impl Provider for CargoProvider {
    fn id(&self) -> &'static str {
        "cargo"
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
        if ctx.runner.which("cargo").is_none() {
            return Ok(InspectState::Absent);
        }
        let spec = resource.resource_id().item_id().to_string();
        let out = ctx
            .runner
            .run(&CommandSpec::new("cargo", ["install", "--list"]))?;
        if out.success() && cargo_list_has(&out.stdout, &spec) {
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
            "cargo",
            resource,
            local_state_entry,
            observed,
            "install",
        ))
    }

    fn apply(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        _action: &PlannedAction,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> Result<ApplyOutcome> {
        let spec = resource.resource_id().item_id().to_string();
        let (name, ver) = split_name_version(&spec);
        let mut args = vec!["install", name];
        if let Some(v) = ver {
            args.push("--version");
            args.push(v);
        }
        let out = ctx.runner.run(&CommandSpec::new("cargo", args))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "cargo".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("cargo install failed: {}", out.stderr.trim()),
            });
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        Ok(ApplyOutcome::Changed {
            entry: Some(LocalStateEntry::new("cargo", &spec, provenance)),
            message: format!("installed cargo:{spec}"),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let (name, _) = split_name_version(&entry.id);
        let out = ctx
            .runner
            .run(&CommandSpec::new("cargo", ["uninstall", name]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "cargo".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("cargo uninstall failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan cargo:{}", entry.id),
        })
    }
}
