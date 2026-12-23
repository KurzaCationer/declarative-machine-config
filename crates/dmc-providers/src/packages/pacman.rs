use std::collections::BTreeMap;

use dmc_core::command::CommandSpec;
use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, Result};

/// Arch Linux `pacman` Provider.
///
/// Safety invariants:
/// - Always runs privileged (`requires_elevation = true`) via batched elevation.
/// - Prunes orphans with `pacman -Rs` (never `-Rsc`).
/// - Never performs partial upgrades (`pacman -Sy <pkg>` without `-u`); if a DB refresh
///   is needed for a missing package, prompts/performs a full `pacman -Syu` first.
#[derive(Debug, Default)]
pub struct PacmanProvider;

impl PacmanProvider {
    fn needs_db_refresh(stderr: &str, stdout: &str) -> bool {
        let combined = format!("{stderr}\n{stdout}").to_ascii_lowercase();
        combined.contains("failed retrieving file")
            || combined.contains("404")
            || combined.contains("could not find database")
            || combined.contains("target not found")
            || combined.contains("failed to retrieve some files")
    }
}

impl Provider for PacmanProvider {
    fn id(&self) -> &'static str {
        "pacman"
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
        let out = ctx.runner.run(&CommandSpec::new("pacman", ["-Q", &pkg]))?;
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
                "managed pacman package was uninstalled; reinstalling",
            ),
            (InspectState::Absent, _) => (PlannedActionKind::Create, "install via pacman"),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "already installed (recording as pre-existing)",
            ),
            _ => (PlannedActionKind::Noop, "already installed"),
        };

        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "pacman".to_string(),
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
        let mut args = vec!["-S", "--needed"];
        if ctx.yes {
            args.push("--noconfirm");
        }
        args.push(&pkg);

        let install = ctx.runner.run(
            &CommandSpec::new("pacman", args.clone())
                .elevated(true)
                .interactive(!ctx.yes && ctx.interactive),
        )?;
        if install.success() {
            let provenance = local_state_entry
                .map(|e| e.provenance)
                .unwrap_or(Provenance::Installed);
            return Ok(ApplyOutcome::Changed {
                entry: Some(LocalStateEntry::new("pacman", &pkg, provenance)),
                message: format!("installed pacman:{pkg}"),
                backup_path: None,
            });
        }

        // Never run partial upgrade `pacman -Sy <pkg>`; perform full `-Syu` before retrying.
        if Self::needs_db_refresh(&install.stderr, &install.stdout) {
            let mut syu_args = vec!["-Syu"];
            if ctx.yes {
                syu_args.push("--noconfirm");
            }
            let syu = ctx.runner.run(
                &CommandSpec::new("pacman", syu_args)
                    .elevated(true)
                    .interactive(!ctx.yes && ctx.interactive),
            )?;
            if !syu.success() {
                return Err(CoreError::Provider {
                    provider: "pacman".to_string(),
                    resource_id: resource.resource_id().to_string(),
                    message: format!(
                        "full system sync (`pacman -Syu`) failed before retrying {pkg}: {}",
                        syu.stderr.trim()
                    ),
                });
            }
            let retry = ctx.runner.run(
                &CommandSpec::new("pacman", args)
                    .elevated(true)
                    .interactive(!ctx.yes && ctx.interactive),
            )?;
            if retry.success() {
                let provenance = local_state_entry
                    .map(|e| e.provenance)
                    .unwrap_or(Provenance::Installed);
                return Ok(ApplyOutcome::Changed {
                    entry: Some(LocalStateEntry::new("pacman", &pkg, provenance)),
                    message: format!("installed pacman:{pkg} after full -Syu"),
                    backup_path: None,
                });
            }
            return Err(CoreError::Provider {
                provider: "pacman".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("pacman install retry failed: {}", retry.stderr.trim()),
            });
        }

        Err(CoreError::Provider {
            provider: "pacman".to_string(),
            resource_id: resource.resource_id().to_string(),
            message: format!("pacman install failed: {}", install.stderr.trim()),
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        // Safety invariant: always `-Rs`, never `-Rsc`.
        let mut args = vec!["-Rs"];
        if ctx.yes {
            args.push("--noconfirm");
        }
        args.push(&entry.id);
        let out = ctx.runner.run(
            &CommandSpec::new("pacman", args)
                .elevated(true)
                .interactive(!ctx.yes && ctx.interactive),
        )?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "pacman".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("pacman -Rs failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan pacman:{}", entry.id),
        })
    }

    fn upgrade(&self, ctx: &ProviderContext<'_>) -> Result<Option<String>> {
        if ctx.runner.which("pacman").is_none() {
            return Ok(None);
        }
        let mut args = vec!["-Syu"];
        if ctx.yes {
            args.push("--noconfirm");
        }
        let out = ctx.runner.run(
            &CommandSpec::new("pacman", args)
                .elevated(true)
                .interactive(!ctx.yes && ctx.interactive),
        )?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "pacman".to_string(),
                resource_id: "upgrade".to_string(),
                message: format!("pacman -Syu failed: {}", out.stderr.trim()),
            });
        }
        Ok(Some("upgraded pacman packages via -Syu".to_string()))
    }
}
