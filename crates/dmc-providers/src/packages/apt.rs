use std::collections::BTreeMap;

use dmc_core::command::CommandSpec;
use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
    ProviderHealth,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, Result};

/// Tier-2 best-effort Debian/Ubuntu `apt` Provider.
///
/// Uses `dpkg-query` for exact status inspection and batches privileged
/// `apt-get` calls into the single elevation boundary (ADR 0005).
#[derive(Debug, Default)]
pub struct AptProvider;

impl AptProvider {
    pub fn is_installed_status(stdout: &str) -> bool {
        stdout.trim().eq_ignore_ascii_case("install ok installed")
    }

    fn needs_index_update(stderr: &str, stdout: &str) -> bool {
        let combined = format!("{stderr}\n{stdout}").to_ascii_lowercase();
        combined.contains("unable to locate package")
            || combined.contains("has no installation candidate")
            || combined.contains("failed to fetch")
            || combined.contains("404")
    }
}

impl Provider for AptProvider {
    fn id(&self) -> &'static str {
        "apt"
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
        let out = ctx.runner.run(&CommandSpec::new(
            "dpkg-query",
            ["-W", "-f=${Status}", &pkg],
        ))?;
        if out.success() && Self::is_installed_status(&out.stdout) {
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
                "managed apt package was removed; reinstalling",
            ),
            (InspectState::Absent, _) => (PlannedActionKind::Create, "install via apt-get"),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "already installed (recording as pre-existing)",
            ),
            _ => (PlannedActionKind::Noop, "already installed"),
        };

        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "apt".to_string(),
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

        let install = ctx.runner.run(
            &CommandSpec::new("apt-get", args.clone())
                .elevated(true)
                .interactive(!ctx.yes && ctx.interactive),
        )?;
        if install.success() {
            let provenance = local_state_entry
                .map(|e| e.provenance)
                .unwrap_or(Provenance::Installed);
            return Ok(ApplyOutcome::Changed {
                entry: Some(LocalStateEntry::new("apt", &pkg, provenance)),
                message: format!("installed apt:{pkg}"),
                backup_path: None,
            });
        }

        if Self::needs_index_update(&install.stderr, &install.stdout) {
            let update = ctx.runner.run(
                &CommandSpec::new("apt-get", ["update"])
                    .elevated(true)
                    .interactive(!ctx.yes && ctx.interactive),
            )?;
            if !update.success() {
                return Err(CoreError::Provider {
                    provider: "apt".to_string(),
                    resource_id: resource.resource_id().to_string(),
                    message: format!(
                        "apt-get update failed before retrying {pkg}: {}",
                        update.stderr.trim()
                    ),
                });
            }
            let retry = ctx.runner.run(
                &CommandSpec::new("apt-get", args)
                    .elevated(true)
                    .interactive(!ctx.yes && ctx.interactive),
            )?;
            if retry.success() {
                let provenance = local_state_entry
                    .map(|e| e.provenance)
                    .unwrap_or(Provenance::Installed);
                return Ok(ApplyOutcome::Changed {
                    entry: Some(LocalStateEntry::new("apt", &pkg, provenance)),
                    message: format!("installed apt:{pkg} after apt-get update"),
                    backup_path: None,
                });
            }
            return Err(CoreError::Provider {
                provider: "apt".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("apt-get install retry failed: {}", retry.stderr.trim()),
            });
        }

        Err(CoreError::Provider {
            provider: "apt".to_string(),
            resource_id: resource.resource_id().to_string(),
            message: format!("apt-get install failed: {}", install.stderr.trim()),
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let mut args = vec!["remove"];
        if ctx.yes {
            args.push("-y");
        }
        args.push(&entry.id);
        let out = ctx.runner.run(
            &CommandSpec::new("apt-get", args)
                .elevated(true)
                .interactive(!ctx.yes && ctx.interactive),
        )?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "apt".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("apt-get remove failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan apt:{}", entry.id),
        })
    }

    fn upgrade(&self, ctx: &ProviderContext<'_>) -> Result<Option<String>> {
        if ctx.runner.which("apt-get").is_none() {
            return Ok(None);
        }
        let update = ctx.runner.run(
            &CommandSpec::new("apt-get", ["update"])
                .elevated(true)
                .interactive(!ctx.yes && ctx.interactive),
        )?;
        if !update.success() {
            return Err(CoreError::Provider {
                provider: "apt".to_string(),
                resource_id: "upgrade".to_string(),
                message: format!("apt-get update failed: {}", update.stderr.trim()),
            });
        }
        let mut args = vec!["upgrade"];
        if ctx.yes {
            args.push("-y");
        }
        let out = ctx.runner.run(
            &CommandSpec::new("apt-get", args)
                .elevated(true)
                .interactive(!ctx.yes && ctx.interactive),
        )?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "apt".to_string(),
                resource_id: "upgrade".to_string(),
                message: format!("apt-get upgrade failed: {}", out.stderr.trim()),
            });
        }
        Ok(Some("upgraded apt packages".to_string()))
    }

    fn health_check(&self, ctx: &ProviderContext<'_>) -> ProviderHealth {
        let has_apt = ctx.runner.which("apt-get").is_some();
        let has_dpkg = ctx.runner.which("dpkg-query").is_some();
        let available = has_apt && has_dpkg;
        ProviderHealth {
            provider: "apt".to_string(),
            available,
            detail: match (has_apt, has_dpkg) {
                (true, true) => "apt-get and dpkg-query found on PATH".to_string(),
                (false, _) => "apt-get not found on PATH".to_string(),
                (true, false) => "dpkg-query not found on PATH".to_string(),
            },
        }
    }
}
