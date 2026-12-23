use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::command::CommandRunner;
use crate::error::Result;
use crate::model::{DesiredResource, ExecutionPhase, MachineFacts, ResourceId};
use crate::secrets::SecretResolver;
use crate::state::LocalStateEntry;

/// Observed live state of a Resource *before* applying changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum InspectState {
    Absent,
    PresentMatching {
        content_hash: Option<String>,
        metadata: BTreeMap<String, Value>,
    },
    PresentDrifted {
        content_hash: Option<String>,
        diff: Option<String>,
        reason: String,
        metadata: BTreeMap<String, Value>,
    },
    PresentPreExisting {
        content_hash: Option<String>,
        metadata: BTreeMap<String, Value>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlannedActionKind {
    Create,
    Update,
    Reinstall,
    RecordPreExisting,
    Prune,
    Noop,
    Skip,
}

impl PlannedActionKind {
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Create => "+",
            Self::Update => "~",
            Self::Reinstall => "+",
            Self::RecordPreExisting => "=",
            Self::Prune => "-",
            Self::Noop => " ",
            Self::Skip => "!",
        }
    }

    pub fn is_mutating(self) -> bool {
        matches!(
            self,
            Self::Create | Self::Update | Self::Reinstall | Self::Prune
        )
    }

    pub fn is_pending_drift(self) -> bool {
        self.is_mutating()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedAction {
    pub resource_id: ResourceId,
    pub provider: String,
    pub phase: ExecutionPhase,
    pub kind: PlannedActionKind,
    pub elevated: bool,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    #[serde(default)]
    pub requires_interactive_prompt: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ApplyOutcome {
    Changed {
        entry: Option<LocalStateEntry>,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backup_path: Option<String>,
    },
    Unchanged {
        entry: Option<LocalStateEntry>,
        message: String,
    },
    Pruned {
        message: String,
    },
    Skipped {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderHealth {
    pub provider: String,
    pub available: bool,
    pub detail: String,
}

/// Shared execution context passed to Providers during inspect/plan/apply/prune.
pub struct ProviderContext<'a> {
    pub repo_dir: &'a Path,
    pub home_dir: &'a Path,
    pub state_dir: &'a Path,
    pub facts: &'a MachineFacts,
    pub vars: &'a BTreeMap<String, toml::Value>,
    pub aur_helper: &'a str,
    pub runner: &'a dyn CommandRunner,
    pub secrets: Arc<dyn SecretResolver>,
    pub yes: bool,
    pub dry_run: bool,
    pub interactive: bool,
    pub read_only: bool,
}

/// Core contract implemented by every Resource Provider across Milestones 1–3.
pub trait Provider: Send + Sync {
    fn id(&self) -> &'static str;
    fn phase(&self) -> ExecutionPhase;

    fn requires_elevation(&self, action: &PlannedActionKind, resource: &DesiredResource) -> bool;

    fn prune_requires_elevation(&self, _entry: &LocalStateEntry) -> bool {
        false
    }

    /// Returns true if a `PreExisting` Local State entry records a prior state that this
    /// Provider should restore when the Resource is removed from config (e.g. OS settings).
    fn can_prune_pre_existing(&self, _entry: &LocalStateEntry) -> bool {
        false
    }

    fn inspect(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> Result<InspectState>;

    fn plan(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        local_state_entry: Option<&LocalStateEntry>,
        observed: &InspectState,
    ) -> Result<PlannedAction>;

    fn apply(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        action: &PlannedAction,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> Result<ApplyOutcome>;

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome>;

    fn plan_prune(&self, entry: &LocalStateEntry) -> PlannedAction {
        PlannedAction {
            resource_id: entry.resource_id(),
            provider: entry.provider.clone(),
            phase: ExecutionPhase::PruneOrphans,
            kind: PlannedActionKind::Prune,
            elevated: self.prune_requires_elevation(entry),
            reason: "tool-installed orphan no longer declared in config".to_string(),
            diff: None,
            requires_interactive_prompt: false,
        }
    }

    /// Optional explicit upgrade hook invoked by `dmc upgrade`.
    fn upgrade(&self, _ctx: &ProviderContext<'_>) -> Result<Option<String>> {
        Ok(None)
    }

    /// Optional health check invoked by `dmc doctor`.
    fn health_check(&self, ctx: &ProviderContext<'_>) -> ProviderHealth {
        let available = ctx.runner.which(self.id()).is_some();
        ProviderHealth {
            provider: self.id().to_string(),
            available,
            detail: if available {
                "found on PATH".to_string()
            } else {
                "not found on PATH".to_string()
            },
        }
    }
}
