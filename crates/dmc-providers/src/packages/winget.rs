use std::collections::BTreeMap;

use dmc_core::command::CommandSpec;
use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, Result};

/// Windows `winget` Provider.
///
/// Always matches and tracks by exact ID (`--exact --id <Id>`).
/// Installs with `--silent --accept-package-agreements --accept-source-agreements`
/// by default, with opt-in `interactive = true` per package.
#[derive(Debug, Default)]
pub struct WingetProvider;

impl WingetProvider {
    pub fn output_contains_exact_id(stdout: &str, id: &str) -> bool {
        stdout.lines().any(|line| {
            line.split_whitespace()
                .any(|tok| tok.eq_ignore_ascii_case(id))
        })
    }
}

impl Provider for WingetProvider {
    fn id(&self) -> &'static str {
        "winget"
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
        let id = resource.resource_id().item_id().to_string();
        let out = ctx.runner.run(&CommandSpec::new(
            "winget",
            ["list", "--exact", "--id", &id, "--accept-source-agreements"],
        ))?;
        if out.success() && Self::output_contains_exact_id(&out.stdout, &id) {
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
                "managed winget package missing; reinstalling",
            ),
            (InspectState::Absent, _) => (PlannedActionKind::Create, "install via winget"),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "already installed (recording as pre-existing)",
            ),
            _ => (PlannedActionKind::Noop, "already installed"),
        };

        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "winget".to_string(),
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
        let (id, interactive_pkg) = match resource {
            DesiredResource::Package(p) => (p.id.clone(), p.interactive),
            _ => {
                return Err(CoreError::Provider {
                    provider: "winget".to_string(),
                    resource_id: resource.resource_id().to_string(),
                    message: "expected package resource".to_string(),
                });
            }
        };

        let mut args = vec![
            "install",
            "--exact",
            "--id",
            &id,
            "--accept-package-agreements",
            "--accept-source-agreements",
        ];
        if !interactive_pkg {
            args.push("--silent");
        }

        let out = ctx.runner.run(
            &CommandSpec::new("winget", args).interactive(interactive_pkg && ctx.interactive),
        )?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "winget".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("winget install failed: {}", out.stderr.trim()),
            });
        }

        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        Ok(ApplyOutcome::Changed {
            entry: Some(LocalStateEntry::new("winget", &id, provenance)),
            message: format!("installed winget:{id}"),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let mut args = vec![
            "uninstall",
            "--exact",
            "--id",
            &entry.id,
            "--accept-source-agreements",
        ];
        if ctx.yes || !ctx.interactive {
            args.push("--silent");
        }
        let out = ctx.runner.run(&CommandSpec::new("winget", args))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "winget".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("winget uninstall failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan winget:{}", entry.id),
        })
    }

    fn upgrade(&self, ctx: &ProviderContext<'_>) -> Result<Option<String>> {
        if ctx.runner.which("winget").is_none() {
            return Ok(None);
        }
        let mut args = vec![
            "upgrade",
            "--all",
            "--accept-package-agreements",
            "--accept-source-agreements",
        ];
        if ctx.yes {
            args.push("--silent");
        }
        let out = ctx
            .runner
            .run(&CommandSpec::new("winget", args).interactive(!ctx.yes && ctx.interactive))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "winget".to_string(),
                resource_id: "upgrade".to_string(),
                message: format!("winget upgrade failed: {}", out.stderr.trim()),
            });
        }
        Ok(Some("upgraded winget packages".to_string()))
    }
}
