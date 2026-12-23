use dmc_core::command::CommandSpec;
use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, Result};

use super::{plan_toolchain_action, present_state, split_name_version};

/// `mise` polyglot toolchain Provider (`mise ls --installed --json`, `mise use --global`).
#[derive(Debug, Default)]
pub struct MiseProvider;

fn version_matches(
    requested: &str,
    installed_version: &str,
    requested_version: Option<&str>,
) -> bool {
    if requested == "latest" {
        return !installed_version.is_empty();
    }
    if installed_version == requested || installed_version.starts_with(&format!("{requested}.")) {
        return true;
    }
    requested_version.is_some_and(|rv| rv == requested)
}

fn mise_has_tool(stdout: &str, spec: &str) -> bool {
    let (tool, want_ver) = split_name_version(spec);
    let Ok(val) = serde_json::from_str::<serde_json::Value>(stdout) else {
        return false;
    };
    let Some(obj) = val.as_object() else {
        return false;
    };
    let Some(entries) = obj.get(tool).and_then(|v| v.as_array()) else {
        return false;
    };
    match want_ver {
        None => !entries.is_empty(),
        Some(ver) => entries.iter().any(|entry| {
            let installed = entry
                .get("version")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let req = entry.get("requested_version").and_then(|v| v.as_str());
            version_matches(ver, installed, req)
        }),
    }
}

impl Provider for MiseProvider {
    fn id(&self) -> &'static str {
        "mise"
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
        if ctx.runner.which("mise").is_none() {
            return Ok(InspectState::Absent);
        }
        let spec = resource.resource_id().item_id().to_string();
        let out = ctx
            .runner
            .run(&CommandSpec::new("mise", ["ls", "--installed", "--json"]))?;
        if out.success() && mise_has_tool(&out.stdout, &spec) {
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
            "mise",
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
        let mut args = vec!["use", "--global"];
        if ctx.yes {
            args.push("--yes");
        }
        args.push(&spec);
        let out = ctx.runner.run(&CommandSpec::new("mise", args))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "mise".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("mise use --global failed: {}", out.stderr.trim()),
            });
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        Ok(ApplyOutcome::Changed {
            entry: Some(LocalStateEntry::new("mise", &spec, provenance)),
            message: format!("installed mise:{spec}"),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let (tool, ver) = split_name_version(&entry.id);
        let args = if ver.is_some() {
            vec!["uninstall", entry.id.as_str()]
        } else {
            vec!["uninstall", "--all", tool]
        };
        let out = ctx.runner.run(&CommandSpec::new("mise", args))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "mise".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("mise uninstall failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan mise:{}", entry.id),
        })
    }

    fn upgrade(&self, ctx: &ProviderContext<'_>) -> Result<Option<String>> {
        if ctx.runner.which("mise").is_none() {
            return Ok(None);
        }
        let mut args = vec!["upgrade"];
        if ctx.yes {
            args.push("--yes");
        }
        let out = ctx.runner.run(&CommandSpec::new("mise", args))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "mise".to_string(),
                resource_id: "upgrade".to_string(),
                message: format!("mise upgrade failed: {}", out.stderr.trim()),
            });
        }
        Ok(Some("upgraded mise tools".to_string()))
    }
}
