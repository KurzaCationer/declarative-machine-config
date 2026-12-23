use dmc_core::command::CommandSpec;
use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, Result};

use super::{parse_scoped_package_name, plan_toolchain_action, present_state};

fn npm_has_package(stdout: &str, spec: &str) -> bool {
    let target = parse_scoped_package_name(spec);
    let Ok(val) = serde_json::from_str::<serde_json::Value>(stdout) else {
        return false;
    };
    val.get("dependencies")
        .and_then(|d| d.as_object())
        .is_some_and(|deps| deps.contains_key(target))
}

fn pnpm_has_package(stdout: &str, spec: &str) -> bool {
    let target = parse_scoped_package_name(spec);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return match val {
            serde_json::Value::Array(items) => items.iter().any(|item| {
                item.get("dependencies")
                    .and_then(|d| d.as_object())
                    .is_some_and(|deps| deps.contains_key(target))
            }),
            serde_json::Value::Object(map) => map
                .get("dependencies")
                .and_then(|d| d.as_object())
                .is_some_and(|deps| deps.contains_key(target)),
            _ => false,
        };
    }
    // Fallback for pnpm NDJSON output across multiple global install groups.
    trimmed.lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .and_then(|v| v.get("dependencies").and_then(|d| d.as_object()).cloned())
            .is_some_and(|deps| deps.contains_key(target))
    })
}

/// Global `npm` packages Provider.
#[derive(Debug, Default)]
pub struct NpmProvider;

impl Provider for NpmProvider {
    fn id(&self) -> &'static str {
        "npm"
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
        if ctx.runner.which("npm").is_none() {
            return Ok(InspectState::Absent);
        }
        let spec = resource.resource_id().item_id().to_string();
        let out = ctx.runner.run(&CommandSpec::new(
            "npm",
            ["list", "-g", "--depth=0", "--json"],
        ))?;
        if out.success() && npm_has_package(&out.stdout, &spec) {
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
            "npm",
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
        let out = ctx
            .runner
            .run(&CommandSpec::new("npm", ["install", "-g", &spec]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "npm".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("npm install -g failed: {}", out.stderr.trim()),
            });
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        Ok(ApplyOutcome::Changed {
            entry: Some(LocalStateEntry::new("npm", &spec, provenance)),
            message: format!("installed npm:{spec}"),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let name = parse_scoped_package_name(&entry.id);
        let out = ctx
            .runner
            .run(&CommandSpec::new("npm", ["uninstall", "-g", name]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "npm".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("npm uninstall -g failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan npm:{}", entry.id),
        })
    }

    fn upgrade(&self, ctx: &ProviderContext<'_>) -> Result<Option<String>> {
        if ctx.runner.which("npm").is_none() {
            return Ok(None);
        }
        let out = ctx.runner.run(&CommandSpec::new("npm", ["update", "-g"]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "npm".to_string(),
                resource_id: "upgrade".to_string(),
                message: format!("npm update -g failed: {}", out.stderr.trim()),
            });
        }
        Ok(Some("upgraded global npm packages".to_string()))
    }
}

/// Global `pnpm` packages Provider.
#[derive(Debug, Default)]
pub struct PnpmProvider;

impl Provider for PnpmProvider {
    fn id(&self) -> &'static str {
        "pnpm"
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
        if ctx.runner.which("pnpm").is_none() {
            return Ok(InspectState::Absent);
        }
        let spec = resource.resource_id().item_id().to_string();
        let out = ctx
            .runner
            .run(&CommandSpec::new("pnpm", ["list", "-g", "--json"]))?;
        if out.success() && pnpm_has_package(&out.stdout, &spec) {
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
            "pnpm",
            resource,
            local_state_entry,
            observed,
            "add",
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
        let out = ctx
            .runner
            .run(&CommandSpec::new("pnpm", ["add", "-g", &spec]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "pnpm".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("pnpm add -g failed: {}", out.stderr.trim()),
            });
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        Ok(ApplyOutcome::Changed {
            entry: Some(LocalStateEntry::new("pnpm", &spec, provenance)),
            message: format!("installed pnpm:{spec}"),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let name = parse_scoped_package_name(&entry.id);
        let out = ctx
            .runner
            .run(&CommandSpec::new("pnpm", ["remove", "-g", name]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "pnpm".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("pnpm remove -g failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan pnpm:{}", entry.id),
        })
    }

    fn upgrade(&self, ctx: &ProviderContext<'_>) -> Result<Option<String>> {
        if ctx.runner.which("pnpm").is_none() {
            return Ok(None);
        }
        let out = ctx
            .runner
            .run(&CommandSpec::new("pnpm", ["update", "-g"]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "pnpm".to_string(),
                resource_id: "upgrade".to_string(),
                message: format!("pnpm update -g failed: {}", out.stderr.trim()),
            });
        }
        Ok(Some("upgraded global pnpm packages".to_string()))
    }
}
