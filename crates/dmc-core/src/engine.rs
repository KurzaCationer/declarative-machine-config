use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::model::{
    DesiredHook, DesiredResource, ExecutionPhase, Provenance, ResourceId, shell_command_spec,
};
use crate::provider::{ApplyOutcome, PlannedAction, PlannedActionKind, Provider, ProviderContext};
use crate::resolver::ResolvedMachine;
use crate::state::{LocalState, LocalStateEntry};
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

/// Planned operation paired with either its DesiredResource or Orphan LocalStateEntry.
#[derive(Debug, Clone)]
pub enum PlanItem {
    Desired {
        resource: DesiredResource,
        local_state_entry: Option<LocalStateEntry>,
        action: PlannedAction,
    },
    Prune {
        local_state_entry: LocalStateEntry,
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

/// Phase 7 reactive Hook scheduled when one or more watched Resources are planned to change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedHook {
    pub hook: DesiredHook,
    pub triggered_by: Vec<ResourceId>,
}

#[derive(Debug, Clone, Default)]
pub struct SyncPlan {
    pub items: Vec<PlanItem>,
    pub hooks: Vec<PlannedHook>,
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
            || self.hooks.iter().any(|h| h.hook.elevated)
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookExecutionResult {
    pub name: String,
    pub elevated: bool,
    pub triggered_by: Vec<ResourceId>,
    pub outcome: ApplyOutcome,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncExecutionReport {
    pub results: Vec<ActionExecutionResult>,
    #[serde(default)]
    pub hook_results: Vec<HookExecutionResult>,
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
    local_state: &LocalState,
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

        let local_state_entry = local_state.get(&id).cloned();
        let observed = provider.inspect(ctx, resource, local_state_entry.as_ref())?;
        let action = provider.plan(ctx, resource, local_state_entry.as_ref(), &observed)?;
        plan.items.push(PlanItem::Desired {
            resource: resource.clone(),
            local_state_entry,
            action,
        });
    }

    // Phase 6: schedule Orphans (tool-installed resources or reversible OS settings with prior state).
    let mut prunes: Vec<(u8, String, LocalStateEntry, PlannedAction)> = Vec::new();
    for (id, entry) in &local_state.resources {
        if active_ids.contains(id) {
            continue;
        }
        if let Some(filter) = only
            && !entry_matches_only_filter(entry, filter)
        {
            continue;
        }
        let Some(provider) = providers.get(&entry.provider) else {
            continue;
        };

        match entry.provenance {
            Provenance::PreExisting if !provider.can_prune_pre_existing(entry) => {
                // Never uninstall or delete unmodified pre-existing resources!
                plan.skipped_pre_existing_orphans.push(id.clone());
            }
            Provenance::Installed | Provenance::PreExisting => {
                let action = provider.plan_prune(entry);
                let order = prune_priority(&entry.provider);
                prunes.push((order, id.to_string(), entry.clone(), action));
            }
        }
    }

    // Reverse dependency order for pruning across Phases 1..=5.
    prunes.sort_by(|a, b| compare_prune_entries(&a.2, &b.2));
    for (_, _, local_state_entry, action) in prunes {
        plan.items.push(PlanItem::Prune {
            local_state_entry,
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
                        local_state_entry: ea,
                        ..
                    },
                    PlanItem::Prune {
                        local_state_entry: eb,
                        ..
                    },
                ) => compare_prune_entries(ea, eb),
                _ => std::cmp::Ordering::Equal,
            })
    });

    // Phase 7: schedule deduplicated reactive `on_change` Hooks watching any planned mutating Resource.
    let mutating_ids: Vec<ResourceId> = plan
        .items
        .iter()
        .filter(|i| i.action().kind.is_mutating())
        .map(|i| i.action().resource_id.clone())
        .collect();
    let mut seen_hooks: BTreeSet<String> = BTreeSet::new();
    for hook in &resolved.hooks {
        if !seen_hooks.insert(hook.name.clone()) {
            continue;
        }
        let triggered_by: Vec<ResourceId> = mutating_ids
            .iter()
            .filter(|id| hook.matches_resource(id))
            .cloned()
            .collect();
        if !triggered_by.is_empty() {
            plan.hooks.push(PlannedHook {
                hook: hook.clone(),
                triggered_by,
            });
        }
    }

    Ok(plan)
}

/// Returns true if `filter` names a registered Provider or built-in Provider group alias.
pub fn is_known_provider_or_group_filter(
    filter: &str,
    providers: &BTreeMap<String, Box<dyn Provider>>,
) -> bool {
    providers.contains_key(filter) || matches!(filter, "scoop" | "rustup" | "os")
}

/// Build a deterministic teardown plan that removes all dmc-installed Resources and restores
/// modified reversible OS settings recorded in Local State, in reverse dependency order.
///
/// Safety invariants (ADR 0002):
/// - Unmodified `PreExisting` resources are NEVER scheduled for deletion/uninstall; they are
///   recorded in `plan.skipped_pre_existing_orphans` so they remain untouched on the Machine
///   and can be untracked once destroy completes.
/// - Works even when the State Repository is absent (`resolved: None`); when `resolved` is
///   present, `--only` may also target a Feature name.
/// - Leaves `plan.hooks` empty so Sync `on_change` Hooks are never fired during teardown.
pub fn build_destroy_plan(
    local_state: &LocalState,
    providers: &BTreeMap<String, Box<dyn Provider>>,
    resolved: Option<&ResolvedMachine>,
    only: Option<&str>,
) -> Result<SyncPlan> {
    let mut plan = SyncPlan::default();
    let feature_matched_ids: BTreeSet<ResourceId> = match (only, resolved) {
        (Some(filter), Some(res)) => res
            .resources
            .iter()
            .filter(|r| r.matches_only_filter(filter))
            .map(|r| r.resource_id())
            .collect(),
        _ => BTreeSet::new(),
    };

    let mut prunes: Vec<(LocalStateEntry, PlannedAction)> = Vec::new();
    for (id, entry) in &local_state.resources {
        if let Some(filter) = only
            && !entry_matches_only_filter(entry, filter)
            && !feature_matched_ids.contains(id)
        {
            continue;
        }
        let Some(provider) = providers.get(&entry.provider) else {
            continue;
        };

        match entry.provenance {
            Provenance::PreExisting if !provider.can_prune_pre_existing(entry) => {
                // Never uninstall or delete unmodified pre-existing resources!
                plan.skipped_pre_existing_orphans.push(id.clone());
            }
            Provenance::Installed | Provenance::PreExisting => {
                let mut action = provider.plan_prune(entry);
                action.reason = destroy_action_reason(entry);
                prunes.push((entry.clone(), action));
            }
        }
    }

    prunes.sort_by(|a, b| compare_prune_entries(&a.0, &b.0));
    for (local_state_entry, action) in prunes {
        plan.items.push(PlanItem::Prune {
            local_state_entry,
            action,
        });
    }

    Ok(plan)
}

fn destroy_action_reason(entry: &LocalStateEntry) -> String {
    if entry.provenance == Provenance::PreExisting {
        return "restore prior pre-existing state".to_string();
    }
    match entry.provider.as_str() {
        "git-repo" => "untrack git repository (local checkout preserved)".to_string(),
        "directory" => "remove managed directory (only if empty)".to_string(),
        "task" => {
            let has_remove = entry
                .metadata
                .get("remove")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty());
            if has_remove {
                "run task remove command".to_string()
            } else {
                "untrack task (no remove command declared)".to_string()
            }
        }
        _ => "remove dmc-installed resource".to_string(),
    }
}

fn compare_prune_entries(a: &LocalStateEntry, b: &LocalStateEntry) -> std::cmp::Ordering {
    prune_priority(&a.provider)
        .cmp(&prune_priority(&b.provider))
        .then_with(|| {
            if a.provider == "directory" && b.provider == "directory" {
                let depth_a = a.id.split('/').filter(|s| !s.is_empty()).count();
                let depth_b = b.id.split('/').filter(|s| !s.is_empty()).count();
                depth_b
                    .cmp(&depth_a)
                    .then_with(|| b.id.len().cmp(&a.id.len()))
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .then_with(|| a.resource_id().cmp(&b.resource_id()))
}

fn entry_matches_only_filter(entry: &LocalStateEntry, filter: &str) -> bool {
    if entry.provider == filter {
        return true;
    }
    if filter == "scoop" && entry.provider == "scoop-bucket" {
        return true;
    }
    if filter == "rustup"
        && matches!(
            entry.provider.as_str(),
            "rustup-toolchain" | "rustup-component" | "rustup-target"
        )
    {
        return true;
    }
    if filter == "os"
        && matches!(
            entry.provider.as_str(),
            "os-registry" | "os-env" | "os-path" | "systemd" | "etc-file"
        )
    {
        return true;
    }
    false
}

fn prune_priority(provider: &str) -> u8 {
    match provider {
        // Reverse of Phases 1..=5: tasks -> OS settings -> dotfiles -> repos/dirs -> toolchains -> packages.
        "task" => 10,
        "etc-file" => 15,
        "systemd" => 20,
        "os-path" => 25,
        "os-env" => 30,
        "os-registry" => 35,
        "dotfile" => 40,
        "git-repo" => 45,
        "directory" => 50,
        "vscode" | "vscodium" | "cursor" => 55,
        "pnpm" | "npm" => 60,
        "uv" => 65,
        "cargo" => 70,
        "rustup-target" | "rustup-component" => 72,
        "rustup-toolchain" => 74,
        "mise" => 78,
        "flatpak" => 79,
        "aur" => 80,
        "pacman" => 85,
        "apt" => 86,
        "dnf" => 87,
        "brew" => 88,
        "scoop" => 90,
        "scoop-bucket" => 95,
        "choco" => 100,
        "winget" => 105,
        _ => 68,
    }
}

/// Execute a SyncPlan incrementally, persisting `state.json` atomically after each individual resource.
///
/// Privileged operations (including Phase 7 elevated Hooks) are routed through a single lazily opened
/// `ElevationSession` so the user sees at most one `sudo`/UAC prompt across the entire Sync.
pub fn execute_plan<F>(
    ctx: &ProviderContext<'_>,
    plan: &SyncPlan,
    local_state: &mut LocalState,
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
    let mut changed_ids: BTreeSet<ResourceId> = BTreeSet::new();
    let mut packages_changed = false;
    let mut refreshed_after_packages = false;

    if !options.dry_run && local_state.machine_id.is_none() && !options.machine_id.is_empty() {
        local_state.machine_id = Some(options.machine_id.clone());
    }

    for item in &plan.items {
        let action = item.action();
        if action.kind == PlannedActionKind::Noop || action.kind == PlannedActionKind::Skip {
            continue;
        }

        if !options.dry_run
            && packages_changed
            && !refreshed_after_packages
            && action.phase > ExecutionPhase::Packages
        {
            ctx.runner.refresh_path();
            refreshed_after_packages = true;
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
                    local_state_entry,
                    action,
                } => WorkerRequest::Apply {
                    resource: Box::new(resource.clone()),
                    action: Box::new(action.clone()),
                    local_state_entry: local_state_entry.clone().map(Box::new),
                    yes: options.yes,
                },
                PlanItem::Prune {
                    local_state_entry, ..
                } => WorkerRequest::Prune {
                    local_state_entry: Box::new(local_state_entry.clone()),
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
                    } => {
                        changed_ids.insert(action.resource_id.clone());
                        if action.phase == ExecutionPhase::Packages {
                            packages_changed = true;
                        }
                        local_state.record_and_save(state_path, entry.clone())?;
                    }
                    ApplyOutcome::Changed { entry: None, .. } => {
                        changed_ids.insert(action.resource_id.clone());
                        if action.phase == ExecutionPhase::Packages {
                            packages_changed = true;
                        }
                    }
                    ApplyOutcome::Unchanged {
                        entry: Some(entry), ..
                    } => {
                        local_state.record_and_save(state_path, entry.clone())?;
                    }
                    ApplyOutcome::Pruned { .. } => {
                        changed_ids.insert(action.resource_id.clone());
                        local_state.remove_and_save(state_path, &action.resource_id)?;
                    }
                    ApplyOutcome::Unchanged { entry: None, .. } | ApplyOutcome::Skipped { .. } => {}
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

    // Phase 7: execute deduplicated `on_change` Hooks only if watched Resources actually changed.
    if !report.aborted {
        let mut executed_hooks: BTreeSet<String> = BTreeSet::new();
        for planned_hook in &plan.hooks {
            if !executed_hooks.insert(planned_hook.hook.name.clone()) {
                continue;
            }
            if options.dry_run {
                report.hook_results.push(HookExecutionResult {
                    name: planned_hook.hook.name.clone(),
                    elevated: planned_hook.hook.elevated,
                    triggered_by: planned_hook.triggered_by.clone(),
                    outcome: ApplyOutcome::Skipped {
                        message: format!("dry-run: hook {}", planned_hook.hook.name),
                    },
                });
                continue;
            }
            let actually_triggered: Vec<ResourceId> = changed_ids
                .iter()
                .filter(|id| planned_hook.hook.matches_resource(id))
                .cloned()
                .collect();
            if actually_triggered.is_empty() {
                continue;
            }

            let hook_res = if planned_hook.hook.elevated && !options.is_elevated {
                if elevation.is_none() {
                    match open_elevation() {
                        Ok(sess) => elevation = Some(sess),
                        Err(err) => {
                            report.errors.push(format!(
                                "failed to acquire elevated session for hook {}: {err}",
                                planned_hook.hook.name
                            ));
                            report.aborted = true;
                            break;
                        }
                    }
                }
                let req = WorkerRequest::RunHook {
                    hook: Box::new(planned_hook.hook.clone()),
                    yes: options.yes,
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
                execute_hook_local(ctx, &planned_hook.hook)
            };

            match hook_res {
                Ok(outcome) => {
                    report.hook_results.push(HookExecutionResult {
                        name: planned_hook.hook.name.clone(),
                        elevated: planned_hook.hook.elevated,
                        triggered_by: actually_triggered,
                        outcome,
                    });
                }
                Err(err) => {
                    report
                        .errors
                        .push(format!("hook {}: {err}", planned_hook.hook.name));
                    report.aborted = true;
                    break;
                }
            }
        }
    }

    if let Some(mut sess) = elevation {
        let _ = sess.shutdown();
    }

    if !options.dry_run {
        local_state.last_sync_at = Some(Utc::now());
        if let Some(commit) = &options.repo_commit {
            local_state.last_repo_commit = Some(commit.clone());
        }
        local_state.save_atomic(state_path)?;
    }

    Ok(report)
}

/// Execute a teardown plan created by `build_destroy_plan`, persisting `state.json` atomically
/// after each individual pruned Resource.
///
/// - Privileged prunes share a single lazily opened `ElevationSession`.
/// - If acquiring elevation fails (e.g. declined `sudo`/UAC), execution aborts immediately.
/// - If an individual Provider prune returns an error, the failure is recorded, the entry stays
///   in `local_state`, and remaining prunes still proceed so one stuck package does not block
///   the rest of teardown.
/// - On clean completion (`report.is_ok()`), unmodified `PreExisting` entries are untracked from
///   `local_state` while remaining untouched on the Machine.
pub fn execute_destroy_plan<F>(
    ctx: &ProviderContext<'_>,
    plan: &SyncPlan,
    local_state: &mut LocalState,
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
            let PlanItem::Prune {
                local_state_entry, ..
            } = item
            else {
                continue;
            };
            let req = WorkerRequest::Prune {
                local_state_entry: Box::new(local_state_entry.clone()),
                yes: options.yes,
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
                if matches!(&outcome, ApplyOutcome::Pruned { .. }) {
                    local_state.remove_and_save(state_path, &action.resource_id)?;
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
            }
        }
    }

    if let Some(mut sess) = elevation {
        let _ = sess.shutdown();
    }

    if !options.dry_run && report.is_ok() {
        for id in &plan.skipped_pre_existing_orphans {
            if local_state.resources.remove(id).is_some() {
                report.results.push(ActionExecutionResult {
                    resource_id: id.clone(),
                    provider: id.provider().to_string(),
                    kind: PlannedActionKind::Skip,
                    elevated: false,
                    outcome: ApplyOutcome::Unchanged {
                        entry: None,
                        message: format!("untracked pre-existing {id} (preserved on machine)"),
                    },
                });
            }
        }
        if local_state.resources.is_empty() {
            local_state.last_sync_at = None;
            local_state.last_repo_commit = None;
        }
        if state_path.exists() || !local_state.resources.is_empty() {
            local_state.save_atomic(state_path)?;
        }
    }

    Ok(report)
}

/// Run a Hook's command directly via `ctx.runner`. Also invoked by the elevated worker.
pub fn execute_hook_local(ctx: &ProviderContext<'_>, hook: &DesiredHook) -> Result<ApplyOutcome> {
    let spec = shell_command_spec(
        &hook.command,
        hook.shell.as_deref(),
        &ctx.facts.os,
        hook.elevated,
    );
    let out = ctx.runner.run(&spec)?;
    if !out.success() {
        return Err(CoreError::Provider {
            provider: "hook".to_string(),
            resource_id: hook.resource_id().to_string(),
            message: format!(
                "hook '{}' exited with {}: {}",
                hook.name,
                out.status_code,
                out.stderr.trim()
            ),
        });
    }
    Ok(ApplyOutcome::Changed {
        entry: None,
        message: format!("ran hook:{}", hook.name),
        backup_path: None,
    })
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
            local_state_entry,
            action,
        } => {
            if action.kind == PlannedActionKind::RecordPreExisting {
                let mut entry = LocalStateEntry::new(
                    resource.provider(),
                    resource.resource_id().item_id(),
                    Provenance::PreExisting,
                );
                if let Some(existing) = local_state_entry {
                    entry = existing.clone();
                    entry.provenance = Provenance::PreExisting;
                }
                Ok(ApplyOutcome::Unchanged {
                    entry: Some(entry),
                    message: format!("recorded {} as pre-existing", resource.resource_id()),
                })
            } else {
                provider.apply(ctx, resource, action, local_state_entry.as_ref())
            }
        }
        PlanItem::Prune {
            local_state_entry, ..
        } => provider.prune(ctx, local_state_entry),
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
