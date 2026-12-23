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

const SCOOP_BOOTSTRAP_CMD: &str = "Invoke-RestMethod -Uri https://get.scoop.sh | Invoke-Expression";

fn ensure_scoop(ctx: &ProviderContext<'_>, prompter: &dyn BootstrapPrompter) -> Result<()> {
    if ctx.runner.which("scoop").is_some() {
        return Ok(());
    }
    if !ctx.interactive && !ctx.yes {
        return Err(declined_bootstrap_error("scoop", SCOOP_BOOTSTRAP_CMD));
    }
    let approved = if ctx.yes {
        true
    } else {
        prompter.confirm_bootstrap("scoop", SCOOP_BOOTSTRAP_CMD)?
    };
    if !approved {
        return Err(declined_bootstrap_error("scoop", SCOOP_BOOTSTRAP_CMD));
    }
    let out = ctx.runner.run(&CommandSpec::new(
        "powershell",
        [
            "-NoProfile",
            "-ExecutionPolicy",
            "RemoteSigned",
            "-Command",
            SCOOP_BOOTSTRAP_CMD,
        ],
    ))?;
    if !out.success() {
        return Err(CoreError::Provider {
            provider: "scoop".to_string(),
            resource_id: "scoop".to_string(),
            message: format!("failed to bootstrap scoop: {}", out.stderr.trim()),
        });
    }
    ctx.runner.refresh_path();
    Ok(())
}

/// Parse installed Scoop app or bucket names from `scoop list` / `scoop bucket list`.
fn list_contains_name(stdout: &str, name: &str) -> bool {
    stdout.lines().any(|raw| {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with("----")
            || line.starts_with("Name ")
            || line.starts_with("Installed apps:")
            || line.starts_with("There aren't any")
        {
            return false;
        }
        line.split_whitespace()
            .next()
            .is_some_and(|first| first.eq_ignore_ascii_case(name))
    })
}

/// Declarative Scoop buckets Provider (user-space).
pub struct ScoopBucketProvider {
    prompter: Arc<dyn BootstrapPrompter>,
}

impl Default for ScoopBucketProvider {
    fn default() -> Self {
        Self::new(Arc::new(DefaultBootstrapPrompter))
    }
}

impl ScoopBucketProvider {
    pub fn new(prompter: Arc<dyn BootstrapPrompter>) -> Self {
        Self { prompter }
    }
}

impl Provider for ScoopBucketProvider {
    fn id(&self) -> &'static str {
        "scoop-bucket"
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
        if ctx.runner.which("scoop").is_none() {
            return Ok(InspectState::Absent);
        }
        let name = resource.resource_id().item_id().to_string();
        let out = ctx
            .runner
            .run(&CommandSpec::new("scoop", ["bucket", "list"]))?;
        if out.success() && list_contains_name(&out.stdout, &name) {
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
                "managed scoop bucket missing; re-adding",
            ),
            (InspectState::Absent, _) => (PlannedActionKind::Create, "add scoop bucket"),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "bucket already present (recording as pre-existing)",
            ),
            _ => (PlannedActionKind::Noop, "bucket already added"),
        };

        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "scoop-bucket".to_string(),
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
        ensure_scoop(ctx, self.prompter.as_ref())?;
        let (name, url) = match resource {
            DesiredResource::ScoopBucket(b) => (b.name.clone(), b.url.clone()),
            _ => {
                return Err(CoreError::Provider {
                    provider: "scoop-bucket".to_string(),
                    resource_id: resource.resource_id().to_string(),
                    message: "expected scoop_bucket resource".to_string(),
                });
            }
        };
        let mut args = vec!["bucket", "add", &name];
        if let Some(u) = &url {
            args.push(u);
        }
        let out = ctx.runner.run(&CommandSpec::new("scoop", args))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "scoop-bucket".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("scoop bucket add failed: {}", out.stderr.trim()),
            });
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        let mut entry = LocalStateEntry::new("scoop-bucket", &name, provenance);
        if let Some(u) = url {
            entry
                .metadata
                .insert("url".to_string(), serde_json::Value::String(u));
        }
        Ok(ApplyOutcome::Changed {
            entry: Some(entry),
            message: format!("added scoop-bucket:{name}"),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let out = ctx
            .runner
            .run(&CommandSpec::new("scoop", ["bucket", "rm", &entry.id]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "scoop-bucket".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("scoop bucket rm failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan scoop-bucket:{}", entry.id),
        })
    }

    fn health_check(&self, ctx: &ProviderContext<'_>) -> ProviderHealth {
        let available = ctx.runner.which("scoop").is_some();
        ProviderHealth {
            provider: "scoop-bucket".to_string(),
            available,
            detail: if available {
                "scoop found on PATH".to_string()
            } else {
                "scoop not installed (will prompt to bootstrap on sync)".to_string()
            },
        }
    }
}

/// Windows Scoop packages Provider (user-space).
pub struct ScoopProvider {
    prompter: Arc<dyn BootstrapPrompter>,
}

impl Default for ScoopProvider {
    fn default() -> Self {
        Self::new(Arc::new(DefaultBootstrapPrompter))
    }
}

impl ScoopProvider {
    pub fn new(prompter: Arc<dyn BootstrapPrompter>) -> Self {
        Self { prompter }
    }
}

impl Provider for ScoopProvider {
    fn id(&self) -> &'static str {
        "scoop"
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
        if ctx.runner.which("scoop").is_none() {
            return Ok(InspectState::Absent);
        }
        let pkg = resource.resource_id().item_id().to_string();
        let out = ctx.runner.run(&CommandSpec::new("scoop", ["list"]))?;
        if out.success() && list_contains_name(&out.stdout, &pkg) {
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
                "managed scoop package missing; reinstalling",
            ),
            (InspectState::Absent, _) => (PlannedActionKind::Create, "install via scoop"),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "already installed (recording as pre-existing)",
            ),
            _ => (PlannedActionKind::Noop, "already installed"),
        };

        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "scoop".to_string(),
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
        ensure_scoop(ctx, self.prompter.as_ref())?;
        let pkg = resource.resource_id().item_id().to_string();
        let out = ctx
            .runner
            .run(&CommandSpec::new("scoop", ["install", &pkg]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "scoop".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!("scoop install failed: {}", out.stderr.trim()),
            });
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        Ok(ApplyOutcome::Changed {
            entry: Some(LocalStateEntry::new("scoop", &pkg, provenance)),
            message: format!("installed scoop:{pkg}"),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let out = ctx
            .runner
            .run(&CommandSpec::new("scoop", ["uninstall", &entry.id]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "scoop".to_string(),
                resource_id: entry.resource_id().to_string(),
                message: format!("scoop uninstall failed: {}", out.stderr.trim()),
            });
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed orphan scoop:{}", entry.id),
        })
    }

    fn upgrade(&self, ctx: &ProviderContext<'_>) -> Result<Option<String>> {
        if ctx.runner.which("scoop").is_none() {
            return Ok(None);
        }
        let out = ctx
            .runner
            .run(&CommandSpec::new("scoop", ["update", "*"]))?;
        if !out.success() {
            return Err(CoreError::Provider {
                provider: "scoop".to_string(),
                resource_id: "upgrade".to_string(),
                message: format!("scoop update * failed: {}", out.stderr.trim()),
            });
        }
        Ok(Some("upgraded scoop packages".to_string()))
    }

    fn health_check(&self, ctx: &ProviderContext<'_>) -> ProviderHealth {
        let available = ctx.runner.which("scoop").is_some();
        ProviderHealth {
            provider: "scoop".to_string(),
            available,
            detail: if available {
                "scoop found on PATH".to_string()
            } else {
                "scoop not installed (will prompt to bootstrap on sync)".to_string()
            },
        }
    }
}
