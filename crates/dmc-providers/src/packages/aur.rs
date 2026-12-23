use std::collections::BTreeMap;
use std::sync::Arc;

use dmc_core::command::CommandSpec;
use dmc_core::model::{DesiredResource, ExecutionPhase, Provenance};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
    ProviderHealth,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, Result};

use super::bootstrap::{BootstrapPrompter, DefaultBootstrapPrompter, declined_bootstrap_error};

/// Arch AUR Provider (`paru` or `yay`).
///
/// Always runs unprivileged (`makepkg` refuses root).
/// Builds are interactive by default unless `--yes` is passed.
pub struct AurProvider {
    prompter: Arc<dyn BootstrapPrompter>,
}

impl Default for AurProvider {
    fn default() -> Self {
        Self::new(Arc::new(DefaultBootstrapPrompter))
    }
}

impl AurProvider {
    pub fn new(prompter: Arc<dyn BootstrapPrompter>) -> Self {
        Self { prompter }
    }

    fn ensure_helper(&self, ctx: &ProviderContext<'_>) -> Result<String> {
        let helper = ctx.aur_helper;
        if ctx.runner.which(helper).is_some() {
            return Ok(helper.to_string());
        }
        let preview = format!(
            "git clone https://aur.archlinux.org/{helper}.git && cd {helper} && makepkg -si"
        );
        if !ctx.interactive && !ctx.yes {
            return Err(declined_bootstrap_error(helper, &preview));
        }
        let approved = if ctx.yes {
            true
        } else {
            self.prompter.confirm_bootstrap(helper, &preview)?
        };
        if !approved {
            return Err(declined_bootstrap_error(helper, &preview));
        }

        let tmp = tempfile::Builder::new()
            .prefix("dmc-aur-")
            .tempdir()
            .map_err(|e| CoreError::io("tempdir", e))?;
        let repo_url = format!("https://aur.archlinux.org/{helper}.git");
        let clone_dir = tmp.path().join(helper);
        let clone = ctx.runner.run(&CommandSpec::new(
            "git",
            ["clone", &repo_url, &clone_dir.to_string_lossy()],
        ))?;
        if !clone.success() {
            return Err(CoreError::Provider {
                provider: "aur".to_string(),
                resource_id: helper.to_string(),
                message: format!("failed to clone {helper}: {}", clone.stderr.trim()),
            });
        }
        let mut build_args = vec!["-si"];
        if ctx.yes {
            build_args.push("--noconfirm");
        }
        let build = ctx.runner.run(
            &CommandSpec::new("makepkg", build_args)
                .cwd(&clone_dir)
                .interactive(!ctx.yes && ctx.interactive),
        )?;
        if !build.success() {
            return Err(CoreError::Provider {
                provider: "aur".to_string(),
                resource_id: helper.to_string(),
                message: format!("makepkg failed for {helper}: {}", build.stderr.trim()),
            });
        }
        Ok(helper.to_string())
    }
}

impl Provider for AurProvider {
    fn id(&self) -> &'static str {
        "aur"
    }

    fn phase(&self) -> ExecutionPhase {
        ExecutionPhase::Packages
    }

    fn requires_elevation(&self, _action: &PlannedActionKind, _resource: &DesiredResource) -> bool {
        // makepkg refuses to run as root (ADR 0005).
        false
    }

    fn inspect(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> Result<InspectState> {
        let pkg = resource.resource_id().item_id().to_string();
        let query_tool = if ctx.runner.which("pacman").is_some() {
            "pacman"
        } else {
            ctx.aur_helper
        };
        let out = ctx
            .runner
            .run(&CommandSpec::new(query_tool, ["-Q", &pkg]))?;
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
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        local_state_entry: Option<&LocalStateEntry>,
        observed: &InspectState,
    ) -> Result<PlannedAction> {
        let helper = ctx.aur_helper;
        let (kind, reason) = match (observed, local_state_entry) {
            (InspectState::Absent, Some(e)) if e.provenance == Provenance::Installed => (
                PlannedActionKind::Reinstall,
                format!("managed AUR package missing; reinstalling via {helper}"),
            ),
            (InspectState::Absent, _) => (
                PlannedActionKind::Create,
                format!("install AUR package via {helper}"),
            ),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "already installed (recording as pre-existing)".to_string(),
            ),
            _ => (PlannedActionKind::Noop, "already installed".to_string()),
        };

        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "aur".to_string(),
            phase: ExecutionPhase::Packages,
            kind,
            elevated: false,
            reason,
            diff: None,
            requires_interactive_prompt: kind.is_mutating() && !ctx.yes,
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
        let helper = self.ensure_helper(ctx)?;
        let mut args = vec!["-S", "--needed"];
        if ctx.yes {
            args.push("--noconfirm");
        }
        args.push(&pkg);

        let out = ctx
            .runner
            .run(&CommandSpec::new(&helper, args).interactive(!ctx.yes && ctx.interactive))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "aur".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("{helper} install failed: {}", out.stderr.trim()),
            });
        }

        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        Ok(ApplyOutcome::Changed {
            entry: Some(LocalStateEntry::new("aur", &pkg, provenance)),
            message: format!("installed aur:{pkg} via {helper}"),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let helper = ctx.aur_helper;
        let mut args = vec!["-Rs"];
        if ctx.yes {
            args.push("--noconfirm");
        }
        args.push(&entry.id);
        let out = ctx
            .runner
            .run(&CommandSpec::new(helper, args).interactive(!ctx.yes && ctx.interactive))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "aur".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("{helper} -Rs failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan aur:{}", entry.id),
        })
    }

    fn upgrade(&self, ctx: &ProviderContext<'_>) -> Result<Option<String>> {
        let helper = ctx.aur_helper;
        if ctx.runner.which(helper).is_none() {
            return Ok(None);
        }
        let mut args = vec!["-Sua"];
        if ctx.yes {
            args.push("--noconfirm");
        }
        let out = ctx
            .runner
            .run(&CommandSpec::new(helper, args).interactive(!ctx.yes && ctx.interactive))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "aur".to_string(),
                resource_id: "upgrade".to_string(),
                message: format!("{helper} -Sua failed: {}", out.stderr.trim()),
            });
        }
        Ok(Some(format!("upgraded AUR packages via {helper} -Sua")))
    }

    fn health_check(&self, ctx: &ProviderContext<'_>) -> ProviderHealth {
        let helper = ctx.aur_helper;
        let available = ctx.runner.which(helper).is_some();
        ProviderHealth {
            provider: "aur".to_string(),
            available,
            detail: if available {
                format!("{helper} found on PATH")
            } else {
                format!("{helper} not installed (will prompt to bootstrap on sync)")
            },
        }
    }
}
