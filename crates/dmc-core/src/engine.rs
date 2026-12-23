use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::model::{DesiredResource, ExecutionPhase, Provenance, ResourceId};
use crate::provider::{ApplyOutcome, PlannedAction, PlannedActionKind, Provider, ProviderContext};
use crate::resolver::ResolvedMachine;
use crate::state::{LedgerEntry, StateLedger};
use crate::worker::{WorkerRequest, WorkerResponse};

#[derive(Debug, Clone, Default)]
pub struct SyncOptions {
    pub machine_id: String,
    pub dry_run: bool,
    pub yes: bool,
    pub only: Option<String>,
    pub is_elevated: bool,
    pub repo_commit: Option<String>,
}

/// Planned operation paired with either its DesiredResource or Orphan LedgerEntry.
#[derive(Debug, Clone)]
pub enum PlanItem {
    Desired {
        resource: DesiredResource,
        ledger_entry: Option<LedgerEntry>,
        action: PlannedAction,
    },
    Prune {
        ledger_entry: LedgerEntry,
        action: PlannedAction,
    },
}

impl PlanItem {
    pub fn action(&self) -> &PlannedAction {
        match self {
            Self::Desired { action, .. } | Self::Prune { action, .. } => action,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SyncPlan {
    pub items: Vec<PlanItem>,
    pub skipped_pre_existing_orphans: Vec<ResourceId>,
}

impl SyncPlan {
    pub fn mutating_count(&self) -> usize {
        self.items
            .iter()
            .filter(|i| i.action().kind.is_mutating())
            .count()
    }

    pub fn orphan_count(&self) -> usize {
        self.items
            .iter()
            .filter(|i| i.action().kind == PlannedActionKind::Prune)
            .count()
    }

    pub fn drifted_dotfile_count(&self) -> usize {
        self.items
            .iter()
            .filter(|i| {
                i.action().provider == "dotfile"
                    && matches!(
                        i.action().kind,
                        PlannedActionKind::Create
                            | PlannedActionKind::Update
                            | PlannedActionKind::Reinstall
                    )
            })
            .count()
    }

    pub fn has_elevated_actions(&self) -> bool {
        self.items
            .iter()
            .any(|i| i.action().elevated && i.action().kind.is_mutating())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionExecutionResult {
    pub resource_id: ResourceId,
    pub provider: String,
    pub kind: PlannedActionKind,
    pub elevated: bool,
    pub outcome: ApplyOutcome,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncExecutionReport {
    pub results: Vec<ActionExecutionResult>,
    pub errors: Vec<String>,
    pub aborted: bool,
}

impl SyncExecutionReport {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty() && !self.aborted
    }
}

/// Session abstraction for dispatching privileged operations over a single batched elevation prompt.
pub trait ElevationSession {
    fn execute(&mut self, request: &WorkerRequest) -> Result<WorkerResponse>;
    fn shutdown(&mut self) -> Result<()>;
}

/// Build a deterministic, inspect-first execution plan across all 7 phases.
pub fn build_plan(
    ctx: &ProviderContext<'_>,
    resolved: &ResolvedMachine,
    ledger: &StateLedger,
    providers: &BTreeMap<String, Box<dyn Provider>>,
    only: Option<&str>,
) -> Result<SyncPlan> {
    let mut plan = SyncPlan::default();
    let mut active_ids: BTreeSet<ResourceId> = BTreeSet::new();

    for resource in &resolved.resources {
        let id = resource.resource_id();
        active_ids.insert(id.clone());

        if let Some(filter) = only
            && !resource.matches_only_filter(filter)
        {
            continue;
        }

        let Some(provider) = providers.get(resource.provider()) else {
            continue;
        };

        let ledger_entry = ledger.get(&id).cloned();
        let observed = provider.inspect(ctx, resource, ledger_entry.as_ref())?;
        let action = provider.plan(ctx, resource, ledger_entry.as_ref(), &observed)?;
        plan.items.push(PlanItem::Desired {
            resource: resource.clone(),
            ledger_entry,
            action,
        });
    }

    // Phase 6: schedule Orphans (tool-installed resources missing from active config).
    let mut prunes: Vec<(u8, String, LedgerEntry, PlannedAction)> = Vec::new();
    for (id, entry) in &ledger.resources {
        if active_ids.contains(id) {
            continue;
        }
        if let Some(filter) = only
            && entry.provider != filter
            && !(filter == "scoop" && entry.provider == "scoop-bucket")
        {
            continue;
        }
        let Some(provider) = providers.get(&entry.provider) else {
            continue;
        };

        match entry.provenance {
            Provenance::PreExisting => {
                // Never uninstall or delete pre-existing resources!
                plan.skipped_pre_existing_orphans.push(id.clone());
            }
            Provenance::Installed => {
                let action = provider.plan_prune(entry);
                let order = prune_priority(&entry.provider);
                prunes.push((order, id.to_string(), entry.clone(), action));
            }
        }
    }

    // Reverse dependency order for pruning (e.g. dotfiles -> aur -> pacman -> scoop -> scoop-bucket).
    prunes.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, _, ledger_entry, action) in prunes {
        plan.items.push(PlanItem::Prune {
            ledger_entry,
            action,
        });
    }

    // Ensure Phase 1..=6 ordering across all plan items.
    plan.items.sort_by(|a, b| {
        a.action()
            .phase
            .cmp(&b.action().phase)
            .then_with(|| match (a, b) {
                (
                    PlanItem::Desired { resource: ra, .. },
                    PlanItem::Desired { resource: rb, .. },
                ) => ra
                    .sub_order()
                    .cmp(&rb.sub_order())
                    .then_with(|| ra.resource_id().cmp(&rb.resource_id())),
                (
                    PlanItem::Prune {
                        ledger_entry: ea, ..
                    },
                    PlanItem::Prune {
                        ledger_entry: eb, ..
                    },
                ) => prune_priority(&ea.provider)
                    .cmp(&prune_priority(&eb.provider))
                    .then_with(|| ea.resource_id().cmp(&eb.resource_id())),
                _ => std::cmp::Ordering::Equal,
            })
    });

    Ok(plan)
}

fn prune_priority(provider: &str) -> u8 {
    match provider {
        // OS settings / dotfiles first, then packages (reverse of install order), buckets last.
        "dotfile" => 10,
        "aur" => 20,
        "pacman" => 30,
        "scoop" => 40,
        "scoop-bucket" => 50,
        "choco" => 60,
        "winget" => 70,
        _ => 45,
    }
}

/// Execute a SyncPlan incrementally, persisting `state.json` atomically after each individual resource.
///
/// Privileged operations are routed through a single lazily opened `ElevationSession` so the user
/// sees at most one `sudo`/UAC prompt across the entire Sync.
pub fn execute_plan<F>(
    ctx: &ProviderContext<'_>,
    plan: &SyncPlan,
    ledger: &mut StateLedger,
    state_path: &Path,
    providers: &BTreeMap<String, Box<dyn Provider>>,
    options: &SyncOptions,
    mut open_elevation: F,
) -> Result<SyncExecutionReport>
where
    F: FnMut() -> Result<Box<dyn ElevationSession>>,
{
    let mut report = SyncExecutionReport::default();
    let mut elevation: Option<Box<dyn ElevationSession>> = None;

    if !options.dry_run && ledger.machine_id.is_none() && !options.machine_id.is_empty() {
        ledger.machine_id = Some(options.machine_id.clone());
    }

    for item in &plan.items {
        let action = item.action();
        if action.kind == PlannedActionKind::Noop || action.kind == PlannedActionKind::Skip {
            continue;
        }

        if options.dry_run {
            report.results.push(ActionExecutionResult {
                resource_id: action.resource_id.clone(),
                provider: action.provider.clone(),
                kind: action.kind,
                elevated: action.elevated,
                outcome: ApplyOutcome::Skipped {
                    message: format!("dry-run: {} {}", action.kind.symbol(), action.resource_id),
                },
            });
            continue;
        }

        let outcome_result = if action.elevated && !options.is_elevated && action.kind.is_mutating()
        {
            if elevation.is_none() {
                match open_elevation() {
                    Ok(sess) => elevation = Some(sess),
                    Err(err) => {
                        report.errors.push(format!(
                            "failed to acquire elevated session for {}: {err}",
                            action.resource_id
                        ));
                        report.aborted = true;
                        break;
                    }
                }
            }
            let req = match item {
                PlanItem::Desired {
                    resource,
                    ledger_entry,
                    action,
                } => WorkerRequest::Apply {
                    resource: Box::new(resource.clone()),
                    action: Box::new(action.clone()),
                    ledger_entry: ledger_entry.clone().map(Box::new),
                    yes: options.yes,
                },
                PlanItem::Prune { ledger_entry, .. } => WorkerRequest::Prune {
                    ledger_entry: Box::new(ledger_entry.clone()),
                    yes: options.yes,
                },
            };
            match elevation.as_mut().unwrap().execute(&req) {
                Ok(WorkerResponse::Completed { outcome }) => Ok(*outcome),
                Ok(WorkerResponse::Error { message }) => Err(CoreError::Elevation(message)),
                Ok(WorkerResponse::Ack) => Err(CoreError::Elevation(
                    "unexpected Ack response from elevated worker".to_string(),
                )),
                Err(err) => Err(err),
            }
        } else {
            execute_local_item(ctx, item, providers)
        };

        match outcome_result {
            Ok(outcome) => {
                // Persist incrementally after each individual Resource operation (ADR 0002).
                match &outcome {
                    ApplyOutcome::Changed {
                        entry: Some(entry), ..
                    }
                    | ApplyOutcome::Unchanged {
                        entry: Some(entry), ..
                    } => {
                        ledger.record_and_save(state_path, entry.clone())?;
                    }
                    ApplyOutcome::Pruned { .. } => {
                        ledger.remove_and_save(state_path, &action.resource_id)?;
                    }
                    ApplyOutcome::Changed { entry: None, .. }
                    | ApplyOutcome::Unchanged { entry: None, .. }
                    | ApplyOutcome::Skipped { .. } => {}
                }
                report.results.push(ActionExecutionResult {
                    resource_id: action.resource_id.clone(),
                    provider: action.provider.clone(),
                    kind: action.kind,
                    elevated: action.elevated,
                    outcome,
                });
            }
            Err(err) => {
                report.errors.push(format!("{}: {err}", action.resource_id));
                report.aborted = true;
                break;
            }
        }
    }

    if let Some(mut sess) = elevation {
        let _ = sess.shutdown();
    }

    if !options.dry_run {
        ledger.last_sync_at = Some(Utc::now());
        if let Some(commit) = &options.repo_commit {
            ledger.last_repo_commit = Some(commit.clone());
        }
        ledger.save_atomic(state_path)?;
    }

    Ok(report)
}

fn execute_local_item(
    ctx: &ProviderContext<'_>,
    item: &PlanItem,
    providers: &BTreeMap<String, Box<dyn Provider>>,
) -> Result<ApplyOutcome> {
    let provider = providers
        .get(&item.action().provider)
        .ok_or_else(|| CoreError::Provider {
            provider: item.action().provider.clone(),
            resource_id: item.action().resource_id.to_string(),
            message: "provider not registered".to_string(),
        })?;
    match item {
        PlanItem::Desired {
            resource,
            ledger_entry,
            action,
        } => {
            if action.kind == PlannedActionKind::RecordPreExisting {
                let mut entry = LedgerEntry::new(
                    resource.provider(),
                    resource.resource_id().item_id(),
                    Provenance::PreExisting,
                );
                if let Some(existing) = ledger_entry {
                    entry = existing.clone();
                    entry.provenance = Provenance::PreExisting;
                }
                Ok(ApplyOutcome::Unchanged {
                    entry: Some(entry),
                    message: format!("recorded {} as pre-existing", resource.resource_id()),
                })
            } else {
                provider.apply(ctx, resource, action, ledger_entry.as_ref())
            }
        }
        PlanItem::Prune { ledger_entry, .. } => provider.prune(ctx, ledger_entry),
    }
}

/// Phase-ordering helper exposed for tests and docs.
pub fn phase_order() -> &'static [ExecutionPhase] {
    &[
        ExecutionPhase::Packages,
        ExecutionPhase::Toolchains,
        ExecutionPhase::DirectoriesAndRepos,
        ExecutionPhase::Dotfiles,
        ExecutionPhase::OsSettings,
        ExecutionPhase::PruneOrphans,
        ExecutionPhase::Hooks,
    ]
}
