use dmc_core::command::CommandSpec;
use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
    ProviderHealth,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, Result};

use super::{plan_toolchain_action, present_state};

fn rustup_item_parts(resource: &DesiredResource) -> (String, Option<String>) {
    match resource {
        DesiredResource::Toolchain(t) => (t.id.clone(), t.toolchain.clone()),
        _ => (resource.resource_id().item_id().to_string(), None),
    }
}

fn rustup_entry_parts(entry: &LocalStateEntry) -> (String, Option<String>) {
    let name = entry
        .metadata
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| entry.id.clone());
    let toolchain = entry
        .metadata
        .get("toolchain")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    (name, toolchain)
}

fn rustup_list_matches(stdout: &str, name: &str) -> bool {
    let prefix = format!("{name}-");
    stdout.lines().any(|raw| {
        let token = raw.split_whitespace().next().unwrap_or("");
        token == name || token.starts_with(&prefix)
    })
}

fn rustup_health(id: &'static str, ctx: &ProviderContext<'_>) -> ProviderHealth {
    let available = ctx.runner.which("rustup").is_some();
    ProviderHealth {
        provider: id.to_string(),
        available,
        detail: if available {
            "rustup found on PATH".to_string()
        } else {
            "rustup not found on PATH".to_string()
        },
    }
}

/// Manages `rustup` toolchains (`stable`, `nightly`, `1.88.0`).
#[derive(Debug, Default)]
pub struct RustupToolchainProvider;

impl Provider for RustupToolchainProvider {
    fn id(&self) -> &'static str {
        "rustup-toolchain"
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
        if ctx.runner.which("rustup").is_none() {
            return Ok(InspectState::Absent);
        }
        let name = resource.resource_id().item_id().to_string();
        let out = ctx
            .runner
            .run(&CommandSpec::new("rustup", ["toolchain", "list"]))?;
        if out.success() && rustup_list_matches(&out.stdout, &name) {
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
            "rustup-toolchain",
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
        let name = resource.resource_id().item_id().to_string();
        let out = ctx
            .runner
            .run(&CommandSpec::new("rustup", ["toolchain", "install", &name]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "rustup-toolchain".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("rustup toolchain install failed: {}", out.stderr.trim()),
            });
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        Ok(ApplyOutcome::Changed {
            entry: Some(LocalStateEntry::new("rustup-toolchain", &name, provenance)),
            message: format!("installed rustup-toolchain:{name}"),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let out = ctx.runner.run(&CommandSpec::new(
            "rustup",
            ["toolchain", "uninstall", &entry.id],
        ))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "rustup-toolchain".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("rustup toolchain uninstall failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan rustup-toolchain:{}", entry.id),
        })
    }

    fn upgrade(&self, ctx: &ProviderContext<'_>) -> Result<Option<String>> {
        if ctx.runner.which("rustup").is_none() {
            return Ok(None);
        }
        let out = ctx.runner.run(&CommandSpec::new("rustup", ["update"]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "rustup-toolchain".to_string(),
                resource_id: "upgrade".to_string(),
                message: format!("rustup update failed: {}", out.stderr.trim()),
            });
        }
        Ok(Some("updated rustup toolchains".to_string()))
    }

    fn health_check(&self, ctx: &ProviderContext<'_>) -> ProviderHealth {
        rustup_health("rustup-toolchain", ctx)
    }
}

/// Manages `rustup` components (`rustfmt`, `clippy`, `rust-src`, optionally pinned to a toolchain).
#[derive(Debug, Default)]
pub struct RustupComponentProvider;

impl Provider for RustupComponentProvider {
    fn id(&self) -> &'static str {
        "rustup-component"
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
        if ctx.runner.which("rustup").is_none() {
            return Ok(InspectState::Absent);
        }
        let (name, tc) = rustup_item_parts(resource);
        let mut args = vec!["component", "list", "--installed"];
        if let Some(t) = tc.as_deref() {
            args.push("--toolchain");
            args.push(t);
        }
        let out = ctx.runner.run(&CommandSpec::new("rustup", args))?;
        if out.success() && rustup_list_matches(&out.stdout, &name) {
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
            "rustup-component",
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
        let (name, tc) = rustup_item_parts(resource);
        let mut args = vec!["component", "add", name.as_str()];
        if let Some(t) = tc.as_deref() {
            args.push("--toolchain");
            args.push(t);
        }
        let out = ctx.runner.run(&CommandSpec::new("rustup", args))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "rustup-component".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("rustup component add failed: {}", out.stderr.trim()),
            });
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        let mut entry = LocalStateEntry::new(
            "rustup-component",
            resource.resource_id().item_id(),
            provenance,
        );
        entry
            .metadata
            .insert("name".into(), serde_json::Value::String(name));
        if let Some(t) = tc {
            entry
                .metadata
                .insert("toolchain".into(), serde_json::Value::String(t));
        }
        Ok(ApplyOutcome::Changed {
            entry: Some(entry),
            message: format!("added {}", resource.resource_id()),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let (name, tc) = rustup_entry_parts(entry);
        let mut args = vec!["component", "remove", name.as_str()];
        if let Some(t) = tc.as_deref() {
            args.push("--toolchain");
            args.push(t);
        }
        let out = ctx.runner.run(&CommandSpec::new("rustup", args))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "rustup-component".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("rustup component remove failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan {}", entry.resource_id()),
        })
    }

    fn health_check(&self, ctx: &ProviderContext<'_>) -> ProviderHealth {
        rustup_health("rustup-component", ctx)
    }
}

/// Manages `rustup` compilation targets (`wasm32-unknown-unknown`, etc.).
#[derive(Debug, Default)]
pub struct RustupTargetProvider;

impl Provider for RustupTargetProvider {
    fn id(&self) -> &'static str {
        "rustup-target"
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
        if ctx.runner.which("rustup").is_none() {
            return Ok(InspectState::Absent);
        }
        let (name, tc) = rustup_item_parts(resource);
        let mut args = vec!["target", "list", "--installed"];
        if let Some(t) = tc.as_deref() {
            args.push("--toolchain");
            args.push(t);
        }
        let out = ctx.runner.run(&CommandSpec::new("rustup", args))?;
        let found = out.stdout.lines().any(|line| line.trim() == name);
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
            "rustup-target",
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
        let (name, tc) = rustup_item_parts(resource);
        let mut args = vec!["target", "add", name.as_str()];
        if let Some(t) = tc.as_deref() {
            args.push("--toolchain");
            args.push(t);
        }
        let out = ctx.runner.run(&CommandSpec::new("rustup", args))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "rustup-target".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("rustup target add failed: {}", out.stderr.trim()),
            });
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        let mut entry = LocalStateEntry::new(
            "rustup-target",
            resource.resource_id().item_id(),
            provenance,
        );
        entry
            .metadata
            .insert("name".into(), serde_json::Value::String(name));
        if let Some(t) = tc {
            entry
                .metadata
                .insert("toolchain".into(), serde_json::Value::String(t));
        }
        Ok(ApplyOutcome::Changed {
            entry: Some(entry),
            message: format!("added {}", resource.resource_id()),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let (name, tc) = rustup_entry_parts(entry);
        let mut args = vec!["target", "remove", name.as_str()];
        if let Some(t) = tc.as_deref() {
            args.push("--toolchain");
            args.push(t);
        }
        let out = ctx.runner.run(&CommandSpec::new("rustup", args))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "rustup-target".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("rustup target remove failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan {}", entry.resource_id()),
        })
    }

    fn health_check(&self, ctx: &ProviderContext<'_>) -> ProviderHealth {
        rustup_health("rustup-target", ctx)
    }
}
