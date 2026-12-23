use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use dmc_core::command::CommandSpec;
use dmc_core::model::{
    DesiredResource, ExecutionPhase, Provenance, expand_target_path, parse_octal_mode,
};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
    ProviderHealth,
};
use dmc_core::state::LocalStateEntry;
use dmc_core::{CoreError, GitUpdateMode, Result};

/// Managed directories Provider (Phase 3).
///
/// Safety invariant:
/// - Prunes tool-created orphan directories ONLY when completely empty; skips with notice otherwise.
#[derive(Debug, Default)]
pub struct DirectoryProvider;

fn read_dir_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .ok()
            .map(|m| m.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn set_dir_mode(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .map_err(|e| CoreError::io(path, e))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

impl Provider for DirectoryProvider {
    fn id(&self) -> &'static str {
        "directory"
    }

    fn phase(&self) -> ExecutionPhase {
        ExecutionPhase::DirectoriesAndRepos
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
        let DesiredResource::Directory(dir) = resource else {
            return Err(CoreError::Provider {
                provider: "directory".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: "expected directory resource".to_string(),
            });
        };
        let target = expand_target_path(&dir.path_normalized, ctx.home_dir);
        let meta = match std::fs::symlink_metadata(&target) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(InspectState::Absent),
            Err(e) => return Err(CoreError::io(&target, e)),
        };

        if !meta.is_dir() {
            return Ok(InspectState::PresentDrifted {
                content_hash: None,
                diff: Some(format!(
                    "{} exists but is not a directory",
                    target.display()
                )),
                reason: "target path is not a directory".to_string(),
                metadata: BTreeMap::from([("not_a_dir".into(), serde_json::Value::Bool(true))]),
            });
        }

        if cfg!(unix)
            && let Some(mode_str) = &dir.mode
        {
            let desired_mode = parse_octal_mode(mode_str)?;
            if let Some(live_mode) = read_dir_mode(&target)
                && live_mode != desired_mode
            {
                return Ok(InspectState::PresentDrifted {
                    content_hash: None,
                    diff: Some(format!("mode {live_mode:04o} -> {desired_mode:04o}")),
                    reason: "directory permissions differ".to_string(),
                    metadata: BTreeMap::new(),
                });
            }
        }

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
                "managed directory missing; recreating".to_string(),
            ),
            (InspectState::Absent, _) => {
                (PlannedActionKind::Create, "create directory".to_string())
            }
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "directory already exists (recording as pre-existing)".to_string(),
            ),
            (
                InspectState::PresentDrifted {
                    metadata, reason, ..
                },
                _,
            ) if metadata.get("not_a_dir") == Some(&serde_json::Value::Bool(true)) => {
                (PlannedActionKind::Skip, reason.clone())
            }
            (InspectState::PresentDrifted { reason, .. }, _) => {
                (PlannedActionKind::Update, reason.clone())
            }
            _ => (PlannedActionKind::Noop, "directory present".to_string()),
        };

        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "directory".to_string(),
            phase: ExecutionPhase::DirectoriesAndRepos,
            kind,
            elevated: false,
            reason,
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
        let DesiredResource::Directory(dir) = resource else {
            return Err(CoreError::Provider {
                provider: "directory".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: "expected directory resource".to_string(),
            });
        };
        let target = expand_target_path(&dir.path_normalized, ctx.home_dir);
        let existed = target.exists();
        if existed && !target.is_dir() {
            return Err(CoreError::Provider {
                provider: "directory".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: format!(
                    "refusing to overwrite non-directory at {}",
                    target.display()
                ),
            });
        }
        if !existed {
            std::fs::create_dir_all(&target).map_err(|e| CoreError::io(&target, e))?;
        }
        if let Some(mode_str) = &dir.mode {
            let mode = parse_octal_mode(mode_str)?;
            set_dir_mode(&target, mode)?;
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(if existed {
                Provenance::PreExisting
            } else {
                Provenance::Installed
            });
        let entry = LocalStateEntry::new("directory", &dir.path_normalized, provenance);
        Ok(ApplyOutcome::Changed {
            entry: Some(entry),
            message: if existed {
                format!("updated directory:{}", dir.path_normalized)
            } else {
                format!("created directory:{}", dir.path_normalized)
            },
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let target = expand_target_path(&entry.id, ctx.home_dir);
        if !target.exists() {
            return Ok(ApplyOutcome::Pruned {
                message: format!("orphan directory {} was already absent", entry.id),
            });
        }
        if !target.is_dir() {
            return Ok(ApplyOutcome::Skipped {
                message: format!(
                    "skipped pruning directory:{}: path is no longer a directory",
                    entry.id
                ),
            });
        }
        let mut iter = std::fs::read_dir(&target).map_err(|e| CoreError::io(&target, e))?;
        if iter.next().is_some() {
            // Safety invariant: never remove a non-empty directory on prune.
            return Ok(ApplyOutcome::Skipped {
                message: format!(
                    "kept non-empty orphan directory {} (remove contents manually to prune)",
                    entry.id
                ),
            });
        }
        std::fs::remove_dir(&target).map_err(|e| CoreError::io(&target, e))?;
        Ok(ApplyOutcome::Pruned {
            message: format!("removed empty orphan directory {}", entry.id),
        })
    }

    fn health_check(&self, _ctx: &ProviderContext<'_>) -> ProviderHealth {
        ProviderHealth {
            provider: "directory".to_string(),
            available: true,
            detail: "native filesystem ready".to_string(),
        }
    }
}

/// Clonable git repositories Provider (Phase 3).
///
/// Safety invariants:
/// - Fast-forward pull only when `update = "ff-only"` AND working tree is clean.
/// - Never resets or overwrites dirty work.
/// - Never deletes local git checkouts on prune (untracks + warns).
#[derive(Debug, Default)]
pub struct GitRepoProvider;

impl Provider for GitRepoProvider {
    fn id(&self) -> &'static str {
        "git-repo"
    }

    fn phase(&self) -> ExecutionPhase {
        ExecutionPhase::DirectoriesAndRepos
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
        let DesiredResource::GitRepo(repo) = resource else {
            return Err(CoreError::Provider {
                provider: "git-repo".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: "expected git_repo resource".to_string(),
            });
        };
        let target = expand_target_path(&repo.target_normalized, ctx.home_dir);
        if !target.exists() {
            return Ok(InspectState::Absent);
        }
        if !target.join(".git").exists() {
            return Ok(InspectState::PresentDrifted {
                content_hash: None,
                diff: Some(format!("{} exists and is not a git repo", target.display())),
                reason: "target exists and is not a git repository; skipping".to_string(),
                metadata: BTreeMap::from([("skip".into(), serde_json::Value::Bool(true))]),
            });
        }

        if repo.update == GitUpdateMode::None {
            return if local_state_entry.is_some() {
                Ok(InspectState::PresentMatching {
                    content_hash: None,
                    metadata: BTreeMap::new(),
                })
            } else {
                Ok(InspectState::PresentPreExisting {
                    content_hash: None,
                    metadata: BTreeMap::new(),
                })
            };
        }

        // `update = "ff-only"`: check cleanliness before touching anything.
        let target_str = target.to_string_lossy().into_owned();
        let status = ctx.runner.run(&CommandSpec::new(
            "git",
            ["-C", &target_str, "status", "--porcelain"],
        ))?;
        if !status.success() {
            return Ok(InspectState::PresentDrifted {
                content_hash: None,
                diff: None,
                reason: format!("git status failed: {}", status.stderr.trim()),
                metadata: BTreeMap::from([("skip".into(), serde_json::Value::Bool(true))]),
            });
        }
        if !status.stdout.trim().is_empty() {
            return Ok(InspectState::PresentDrifted {
                content_hash: None,
                diff: None,
                reason: "working tree is dirty; skipping ff-only update".to_string(),
                metadata: BTreeMap::from([("skip".into(), serde_json::Value::Bool(true))]),
            });
        }

        // Fetch only during active sync (never during read-only status/diff).
        if !ctx.read_only && !ctx.dry_run {
            let _ = ctx.runner.run(&CommandSpec::new(
                "git",
                ["-C", &target_str, "fetch", "--quiet"],
            ));
        }

        let behind = ctx
            .runner
            .run(&CommandSpec::new(
                "git",
                ["-C", &target_str, "rev-list", "--count", "HEAD..@{u}"],
            ))
            .ok()
            .filter(|o| o.success())
            .and_then(|o| o.stdout.trim().parse::<u32>().ok())
            .unwrap_or(0);

        if behind > 0 {
            return Ok(InspectState::PresentDrifted {
                content_hash: None,
                diff: None,
                reason: format!(
                    "clean checkout is behind upstream by {behind} commit(s) (ff-only)"
                ),
                metadata: BTreeMap::new(),
            });
        }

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
                "managed git repository missing; cloning".to_string(),
            ),
            (InspectState::Absent, _) => (
                PlannedActionKind::Create,
                "clone git repository".to_string(),
            ),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "repository already cloned (recording as pre-existing)".to_string(),
            ),
            (
                InspectState::PresentDrifted {
                    metadata, reason, ..
                },
                _,
            ) if metadata.get("skip") == Some(&serde_json::Value::Bool(true)) => {
                (PlannedActionKind::Skip, reason.clone())
            }
            (InspectState::PresentDrifted { reason, .. }, _) => {
                (PlannedActionKind::Update, reason.clone())
            }
            _ => (PlannedActionKind::Noop, "repository up to date".to_string()),
        };

        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "git-repo".to_string(),
            phase: ExecutionPhase::DirectoriesAndRepos,
            kind,
            elevated: false,
            reason,
            diff: None,
            requires_interactive_prompt: false,
        })
    }

    fn apply(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        action: &PlannedAction,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> Result<ApplyOutcome> {
        let DesiredResource::GitRepo(repo) = resource else {
            return Err(CoreError::Provider {
                provider: "git-repo".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: "expected git_repo resource".to_string(),
            });
        };
        let target = expand_target_path(&repo.target_normalized, ctx.home_dir);
        let target_str = target.to_string_lossy().into_owned();

        if matches!(
            action.kind,
            PlannedActionKind::Create | PlannedActionKind::Reinstall
        ) {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| CoreError::io(parent, e))?;
            }
            let mut args = vec!["clone"];
            if let Some(branch) = &repo.branch {
                args.push("--branch");
                args.push(branch);
            }
            args.push(&repo.url);
            args.push(&target_str);
            let out = ctx.runner.run(&CommandSpec::new("git", args))?;
            if !out.success() {
                return Err(CoreError::Provider {
                    provider: "git-repo".to_string(),
                    resource_id: resource.resource_id().to_string(),
                    message: format!("git clone failed: {}", out.stderr.trim()),
                });
            }
            let provenance = local_state_entry
                .map(|e| e.provenance)
                .unwrap_or(Provenance::Installed);
            let mut entry = LocalStateEntry::new("git-repo", &repo.target_normalized, provenance);
            entry
                .metadata
                .insert("url".into(), serde_json::Value::String(repo.url.clone()));
            return Ok(ApplyOutcome::Changed {
                entry: Some(entry),
                message: format!(
                    "cloned git-repo:{} from {}",
                    repo.target_normalized, repo.url
                ),
                backup_path: None,
            });
        }

        // Fast-forward pull: re-verify working tree is clean before pulling (never reset/overwrite).
        let status = ctx.runner.run(&CommandSpec::new(
            "git",
            ["-C", &target_str, "status", "--porcelain"],
        ))?;
        if !status.success() || !status.stdout.trim().is_empty() {
            return Ok(ApplyOutcome::Skipped {
                message: format!(
                    "skipped ff-only update for git-repo:{}: working tree is dirty",
                    repo.target_normalized
                ),
            });
        }
        let pull = ctx.runner.run(&CommandSpec::new(
            "git",
            ["-C", &target_str, "pull", "--ff-only"],
        ))?;
        if !pull.success() {
            return Ok(ApplyOutcome::Skipped {
                message: format!(
                    "skipped ff-only update for git-repo:{} ({})",
                    repo.target_normalized,
                    pull.stderr.trim()
                ),
            });
        }
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::PreExisting);
        let mut entry = LocalStateEntry::new("git-repo", &repo.target_normalized, provenance);
        entry
            .metadata
            .insert("url".into(), serde_json::Value::String(repo.url.clone()));
        Ok(ApplyOutcome::Changed {
            entry: Some(entry),
            message: format!("fast-forwarded git-repo:{}", repo.target_normalized),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        // Safety invariant: NEVER delete local git checkouts on prune — untrack + warn.
        let target = expand_target_path(&entry.id, ctx.home_dir);
        Ok(ApplyOutcome::Pruned {
            message: format!(
                "untracked git-repo:{} (local checkout preserved at {}; remove manually if desired)",
                entry.id,
                target.display()
            ),
        })
    }

    fn health_check(&self, ctx: &ProviderContext<'_>) -> ProviderHealth {
        let available = ctx.runner.which("git").is_some();
        ProviderHealth {
            provider: "git-repo".to_string(),
            available,
            detail: if available {
                "git found on PATH".to_string()
            } else {
                "git not found on PATH".to_string()
            },
        }
    }
}
