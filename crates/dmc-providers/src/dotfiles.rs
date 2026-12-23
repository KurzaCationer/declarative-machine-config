use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use dmc_core::model::{
    DesiredDotfile, DesiredResource, ExecutionPhase, Provenance, expand_target_path,
};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
    ProviderHealth,
};
use dmc_core::state::{LocalState, LocalStateEntry, hash_bytes, hash_source_and_vars};
use dmc_core::validate::render_template;
use dmc_core::{CoreError, DotfileMode, PlaceholderSecretResolver, Result};
use similar::TextDiff;

/// User decision when `dmc sync` detects local Drift on a managed dotfile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictChoice {
    Overwrite,
    Capture,
    Merge,
    Skip,
}

/// Strategy seam for interactive dotfile conflict handling (`[O]verwrite / [C]apture / [M]erge / [S]kip`).
pub trait ConflictResolver: Send + Sync {
    fn resolve(
        &self,
        dotfile: &DesiredDotfile,
        diff: &str,
        has_base_snapshot: bool,
    ) -> Result<ConflictChoice>;

    /// Optional hook to let the user edit a conflicted merge result in `$EDITOR`.
    fn resolve_merge_conflicts(
        &self,
        _target: &Path,
        merged_with_markers: &str,
    ) -> Result<Option<String>> {
        Ok(Some(merged_with_markers.to_string()))
    }
}

/// Default CLI interactive prompt for dotfile conflicts.
#[derive(Debug, Default)]
pub struct DefaultConflictResolver;

impl ConflictResolver for DefaultConflictResolver {
    fn resolve(
        &self,
        dotfile: &DesiredDotfile,
        diff: &str,
        has_base_snapshot: bool,
    ) -> Result<ConflictChoice> {
        let mut stderr = io::stderr().lock();
        writeln!(
            stderr,
            "\nLocal drift detected for {} (source: {})",
            dotfile.target_normalized, dotfile.source_rel
        )
        .map_err(|e| CoreError::io("stderr", e))?;
        writeln!(stderr, "{diff}").map_err(|e| CoreError::io("stderr", e))?;

        let capture_hint = if dotfile.is_template {
            "[C]apture (unavailable for .tmpl)"
        } else {
            "[C]apture"
        };
        let merge_hint = if has_base_snapshot {
            "[M]erge"
        } else {
            "[M]erge (no base snapshot)"
        };

        loop {
            write!(
                stderr,
                "Action: [O]verwrite (backup saved), {capture_hint}, {merge_hint}, [S]kip: "
            )
            .map_err(|e| CoreError::io("stderr", e))?;
            stderr.flush().map_err(|e| CoreError::io("stderr", e))?;

            let mut line = String::new();
            let n = io::stdin()
                .read_line(&mut line)
                .map_err(|e| CoreError::io("stdin", e))?;
            if n == 0 {
                return Ok(ConflictChoice::Skip);
            }
            match line.trim().to_ascii_lowercase().as_str() {
                "o" | "overwrite" => return Ok(ConflictChoice::Overwrite),
                "c" | "capture" => {
                    if dotfile.is_template {
                        writeln!(
                            stderr,
                            "Cannot blindly capture rendered output into template '{}'; use `dmc edit {}` instead.",
                            dotfile.source_rel, dotfile.target_normalized
                        )
                        .map_err(|e| CoreError::io("stderr", e))?;
                        continue;
                    }
                    return Ok(ConflictChoice::Capture);
                }
                "m" | "merge" => {
                    if !has_base_snapshot {
                        writeln!(stderr, "No base snapshot is stored for this file yet.")
                            .map_err(|e| CoreError::io("stderr", e))?;
                        continue;
                    }
                    return Ok(ConflictChoice::Merge);
                }
                "s" | "skip" | "" => return Ok(ConflictChoice::Skip),
                _ => {
                    writeln!(stderr, "Please enter O, C, M, or S.")
                        .map_err(|e| CoreError::io("stderr", e))?;
                }
            }
        }
    }

    fn resolve_merge_conflicts(
        &self,
        _target: &Path,
        merged_with_markers: &str,
    ) -> Result<Option<String>> {
        let editor = std::env::var("VISUAL")
            .or_else(|_| std::env::var("EDITOR"))
            .unwrap_or_else(|_| {
                if cfg!(windows) {
                    "notepad".to_string()
                } else {
                    "vi".to_string()
                }
            });
        let mut tmp =
            tempfile::NamedTempFile::new().map_err(|e| CoreError::io("temp merge file", e))?;
        tmp.write_all(merged_with_markers.as_bytes())
            .and_then(|_| tmp.flush())
            .map_err(|e| CoreError::io(tmp.path(), e))?;
        let status = std::process::Command::new(&editor)
            .arg(tmp.path())
            .status()
            .map_err(|e| CoreError::Command(format!("failed to launch editor '{editor}': {e}")))?;
        if !status.success() {
            return Ok(None);
        }
        let resolved =
            std::fs::read_to_string(tmp.path()).map_err(|e| CoreError::io(tmp.path(), e))?;
        Ok(Some(resolved))
    }
}

/// Native dotfiles Provider supporting static copies, MiniJinja templates, opt-in symlinks,
/// backups, content-hash drift tracking, 3-way merge, and safe capture.
pub struct DotfileProvider {
    conflict_resolver: Arc<dyn ConflictResolver>,
}

impl Default for DotfileProvider {
    fn default() -> Self {
        Self::new(Arc::new(DefaultConflictResolver))
    }
}

impl DotfileProvider {
    pub fn new(conflict_resolver: Arc<dyn ConflictResolver>) -> Self {
        Self { conflict_resolver }
    }
}

struct RenderedDesired {
    bytes: Vec<u8>,
    content_hash: String,
    source_hash: String,
    contains_secrets: bool,
    used_placeholder: bool,
}

fn prepare_desired(
    ctx: &ProviderContext<'_>,
    dotfile: &DesiredDotfile,
    local_state_entry: Option<&LocalStateEntry>,
) -> Result<RenderedDesired> {
    let source_bytes =
        std::fs::read(&dotfile.source_path).map_err(|e| CoreError::io(&dotfile.source_path, e))?;
    let source_hash = hash_source_and_vars(&source_bytes, ctx.vars);

    // Never decrypt `.age` files or call `pass-cli` in read-only drift checks.
    if dotfile.encrypted && ctx.read_only {
        return Ok(RenderedDesired {
            content_hash: source_hash.clone(),
            bytes: Vec::new(),
            source_hash,
            contains_secrets: true,
            used_placeholder: true,
        });
    }

    let plain_bytes = if dotfile.encrypted {
        ctx.secrets.decrypt_age(
            &dotfile.source_rel,
            &source_bytes,
            dotfile.age_identity.as_deref(),
        )?
    } else {
        source_bytes
    };

    if !dotfile.is_template {
        return Ok(RenderedDesired {
            content_hash: hash_bytes(&plain_bytes),
            bytes: plain_bytes,
            source_hash,
            contains_secrets: dotfile.encrypted,
            used_placeholder: false,
        });
    }

    let tmpl_text = std::str::from_utf8(&plain_bytes).map_err(|e| CoreError::Template {
        source_path: dotfile.source_path.clone(),
        message: format!("template is not valid UTF-8: {e}"),
    })?;

    // In read-only drift checks, never invoke live secret resolution (`pass-cli`).
    let (secrets, used_placeholder) =
        if ctx.read_only && local_state_entry.is_some_and(|e| e.contains_secrets) {
            (
                Arc::new(PlaceholderSecretResolver) as Arc<dyn dmc_core::SecretResolver>,
                true,
            )
        } else {
            let is_ph = ctx.secrets.is_placeholder();
            (Arc::clone(&ctx.secrets), is_ph)
        };

    let (rendered, uris) = render_template(&dotfile.source_rel, tmpl_text, ctx.vars, secrets)?;
    let bytes = rendered.into_bytes();
    Ok(RenderedDesired {
        content_hash: hash_bytes(&bytes),
        bytes,
        source_hash,
        contains_secrets: dotfile.encrypted || !uris.is_empty(),
        used_placeholder,
    })
}

pub fn unified_diff(label_old: &str, old: &str, label_new: &str, new: &str) -> String {
    TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header(label_old, label_new)
        .to_string()
}

pub(crate) fn save_backup_with_mode(
    state_dir: &Path,
    target_normalized: &str,
    target_path: &Path,
    restrict_mode: bool,
) -> Result<PathBuf> {
    let backups_dir = state_dir.join("backups");
    std::fs::create_dir_all(&backups_dir).map_err(|e| CoreError::io(&backups_dir, e))?;
    let safe_name = target_normalized.replace(['/', '\\', ':', ' '], "_");
    let ts = Utc::now().format("%Y%m%dT%H%M%SZ");
    let backup_path = backups_dir.join(format!("{ts}-{safe_name}.bak"));
    std::fs::copy(target_path, &backup_path).map_err(|e| CoreError::io(&backup_path, e))?;
    #[cfg(unix)]
    if restrict_mode {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&backup_path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| CoreError::io(&backup_path, e))?;
    }
    #[cfg(not(unix))]
    let _ = restrict_mode;
    Ok(backup_path)
}

fn save_backup(state_dir: &Path, target_normalized: &str, target_path: &Path) -> Result<PathBuf> {
    save_backup_with_mode(state_dir, target_normalized, target_path, false)
}

fn save_base_snapshot(state_dir: &Path, content_hash: &str, bytes: &[u8]) -> Result<()> {
    let path = LocalState::base_snapshot_path(state_dir, content_hash);
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| CoreError::io(parent, e))?;
    }
    std::fs::write(&path, bytes).map_err(|e| CoreError::io(&path, e))?;
    Ok(())
}

pub(crate) fn write_atomic_file_with_mode(
    target_path: &Path,
    bytes: &[u8],
    unix_mode: Option<u32>,
) -> Result<()> {
    if let Some(parent) = target_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| CoreError::io(parent, e))?;
    }
    let parent = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|e| CoreError::io(parent, e))?;
    tmp.write_all(bytes)
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|e| CoreError::io(tmp.path(), e))?;

    #[cfg(unix)]
    if let Some(mode) = unix_mode {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(tmp.path(), perms).map_err(|e| CoreError::io(tmp.path(), e))?;
    }
    #[cfg(not(unix))]
    let _ = unix_mode;

    tmp.persist(target_path)
        .map_err(|e| CoreError::io(target_path, e.error))?;
    Ok(())
}

fn write_atomic_file(target_path: &Path, bytes: &[u8], executable: Option<bool>) -> Result<()> {
    let mode = executable.map(|exec| if exec { 0o755 } else { 0o644 });
    write_atomic_file_with_mode(target_path, bytes, mode)
}

fn create_symlink_file(source_path: &Path, target_path: &Path) -> Result<()> {
    if let Some(parent) = target_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| CoreError::io(parent, e))?;
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(source_path, target_path).map_err(|e| {
            CoreError::io(
                target_path,
                io::Error::new(
                    e.kind(),
                    format!(
                        "failed to symlink {} -> {}: {e}",
                        target_path.display(),
                        source_path.display()
                    ),
                ),
            )
        })
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(source_path, target_path).map_err(|e| {
            let hint = if e.raw_os_error() == Some(1314) {
                " (enable Windows Developer Mode or switch this dotfile to mode = \"copy\")"
            } else {
                ""
            };
            CoreError::io(
                target_path,
                io::Error::new(
                    e.kind(),
                    format!(
                        "failed to symlink {} -> {}{hint}: {e}",
                        target_path.display(),
                        source_path.display()
                    ),
                ),
            )
        })
    }
}

fn make_dotfile_entry(
    dotfile: &DesiredDotfile,
    provenance: Provenance,
    content_hash: Option<String>,
    source_hash: Option<String>,
    contains_secrets: bool,
    base_snapshot_hash: Option<String>,
) -> LocalStateEntry {
    let mut entry = LocalStateEntry::new("dotfile", &dotfile.target_normalized, provenance);
    entry.content_hash = content_hash;
    entry.source_hash = source_hash;
    entry.contains_secrets = contains_secrets;
    entry.base_snapshot_hash = base_snapshot_hash;
    entry.mode = Some(match dotfile.mode {
        DotfileMode::Copy => "copy".to_string(),
        DotfileMode::Symlink => "symlink".to_string(),
    });
    entry
}

/// Capture a live static dotfile back into the State Repository.
///
/// Templated `.tmpl` sources cannot be overwritten blindly from rendered output.
pub fn capture_dotfile(home_dir: &Path, dotfile: &DesiredDotfile) -> Result<PathBuf> {
    if dotfile.encrypted {
        return Err(CoreError::Provider {
            provider: "dotfile".to_string(),
            resource_id: format!("dotfile:{}", dotfile.target_normalized),
            message: format!(
                "cannot blindly capture decrypted output into encrypted file '{}'; re-encrypt the source instead",
                dotfile.source_rel
            ),
        });
    }
    if dotfile.is_template {
        return Err(CoreError::Provider {
            provider: "dotfile".to_string(),
            resource_id: format!("dotfile:{}", dotfile.target_normalized),
            message: format!(
                "cannot blindly capture rendered output into template '{}'; edit it with `dmc edit {}`",
                dotfile.source_rel, dotfile.target_normalized
            ),
        });
    }
    let live_path = expand_target_path(&dotfile.target_normalized, home_dir);
    if !live_path.exists() {
        return Err(CoreError::ManifestNotFound(live_path));
    }
    if let Some(parent) = dotfile.source_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| CoreError::io(parent, e))?;
    }
    let bytes = std::fs::read(&live_path).map_err(|e| CoreError::io(&live_path, e))?;
    write_atomic_file(&dotfile.source_path, &bytes, None)?;
    Ok(dotfile.source_path.clone())
}

impl Provider for DotfileProvider {
    fn id(&self) -> &'static str {
        "dotfile"
    }

    fn phase(&self) -> ExecutionPhase {
        ExecutionPhase::Dotfiles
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
        let DesiredResource::Dotfile(df) = resource else {
            return Err(CoreError::Provider {
                provider: "dotfile".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: "expected dotfile resource".to_string(),
            });
        };

        let target_path = expand_target_path(&df.target_normalized, ctx.home_dir);
        let meta = match std::fs::symlink_metadata(&target_path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(InspectState::Absent),
            Err(e) => return Err(CoreError::io(&target_path, e)),
        };

        if df.mode == DotfileMode::Symlink {
            let expected_target =
                std::fs::canonicalize(&df.source_path).unwrap_or_else(|_| df.source_path.clone());
            if meta.file_type().is_symlink() {
                let link_dest =
                    std::fs::read_link(&target_path).map_err(|e| CoreError::io(&target_path, e))?;
                let actual_target = std::fs::canonicalize(&link_dest).unwrap_or(link_dest.clone());
                if actual_target == expected_target || link_dest == df.source_path {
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
                return Ok(InspectState::PresentDrifted {
                    content_hash: None,
                    diff: Some(format!(
                        "symlink points to '{}' instead of '{}'",
                        link_dest.display(),
                        df.source_path.display()
                    )),
                    reason: "symlink target mismatch".to_string(),
                    metadata: BTreeMap::new(),
                });
            }
            return Ok(InspectState::PresentDrifted {
                content_hash: None,
                diff: Some(format!(
                    "expected symlink to '{}', found regular file/directory",
                    df.source_path.display()
                )),
                reason: "target is not a symlink".to_string(),
                metadata: BTreeMap::new(),
            });
        }

        // Copy / render mode.
        let desired = prepare_desired(ctx, df, local_state_entry)?;
        let live_bytes = std::fs::read(&target_path).map_err(|e| CoreError::io(&target_path, e))?;
        let live_hash = hash_bytes(&live_bytes);

        // In read-only drift checks on secret-bearing or encrypted files, avoid comparing placeholder output.
        if ctx.read_only
            && desired.used_placeholder
            && (df.encrypted || local_state_entry.is_some_and(|e| e.contains_secrets))
            && let Some(entry) = local_state_entry
        {
            if entry.source_hash.as_deref() == Some(desired.source_hash.as_str()) {
                return Ok(InspectState::PresentMatching {
                    content_hash: Some(live_hash),
                    metadata: BTreeMap::new(),
                });
            }
            return Ok(InspectState::PresentDrifted {
                content_hash: Some(live_hash),
                diff: Some("secret file source or variables changed".to_string()),
                reason: "secret file changed (run `dmc sync` to apply)".to_string(),
                metadata: BTreeMap::new(),
            });
        }

        if live_hash == desired.content_hash {
            return if local_state_entry.is_some() {
                Ok(InspectState::PresentMatching {
                    content_hash: Some(live_hash),
                    metadata: BTreeMap::new(),
                })
            } else {
                Ok(InspectState::PresentPreExisting {
                    content_hash: Some(live_hash),
                    metadata: BTreeMap::new(),
                })
            };
        }

        let diff = if desired.contains_secrets && !ctx.secrets.is_placeholder() {
            // Never leak plaintext secrets into stored diff strings.
            Some("content differs from rendered secret template (diff redacted)".to_string())
        } else {
            let live_str = String::from_utf8_lossy(&live_bytes);
            let desired_str = String::from_utf8_lossy(&desired.bytes);
            Some(unified_diff(
                &format!("live:{}", df.target_normalized),
                &live_str,
                &format!("repo:{}", df.source_rel),
                &desired_str,
            ))
        };

        Ok(InspectState::PresentDrifted {
            content_hash: Some(live_hash),
            diff,
            reason: if local_state_entry.is_some() {
                "content differs from desired state".to_string()
            } else {
                "pre-existing file differs from desired state".to_string()
            },
            metadata: BTreeMap::new(),
        })
    }

    fn plan(
        &self,
        _ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        local_state_entry: Option<&LocalStateEntry>,
        observed: &InspectState,
    ) -> Result<PlannedAction> {
        let (kind, reason, diff, requires_prompt) = match (observed, local_state_entry) {
            (InspectState::Absent, Some(e)) if e.provenance == Provenance::Installed => (
                PlannedActionKind::Reinstall,
                "managed dotfile missing on disk; reinstalling".to_string(),
                None,
                false,
            ),
            (InspectState::Absent, _) => (
                PlannedActionKind::Create,
                "new dotfile".to_string(),
                None,
                false,
            ),
            (InspectState::PresentMatching { .. }, _) => (
                PlannedActionKind::Noop,
                "up to date".to_string(),
                None,
                false,
            ),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "pre-existing file already matches desired state".to_string(),
                None,
                false,
            ),
            (InspectState::PresentPreExisting { .. }, Some(_)) => (
                PlannedActionKind::Noop,
                "up to date".to_string(),
                None,
                false,
            ),
            (InspectState::PresentDrifted { diff, reason, .. }, _) => (
                PlannedActionKind::Update,
                reason.clone(),
                diff.clone(),
                true,
            ),
        };

        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "dotfile".to_string(),
            phase: ExecutionPhase::Dotfiles,
            kind,
            elevated: false,
            reason,
            diff,
            requires_interactive_prompt: requires_prompt,
        })
    }

    fn apply(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        action: &PlannedAction,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> Result<ApplyOutcome> {
        let DesiredResource::Dotfile(df) = resource else {
            return Err(CoreError::Provider {
                provider: "dotfile".to_string(),
                resource_id: resource.resource_id().to_string(),
                message: "expected dotfile resource".to_string(),
            });
        };

        let target_path = expand_target_path(&df.target_normalized, ctx.home_dir);

        if df.mode == DotfileMode::Symlink {
            let mut backup_path = None;
            let provenance = local_state_entry.map(|e| e.provenance).unwrap_or_else(|| {
                if target_path.exists() || std::fs::symlink_metadata(&target_path).is_ok() {
                    Provenance::PreExisting
                } else {
                    Provenance::Installed
                }
            });

            if std::fs::symlink_metadata(&target_path).is_ok() {
                if action.requires_interactive_prompt && !ctx.yes && ctx.interactive {
                    let choice = self.conflict_resolver.resolve(
                        df,
                        action.diff.as_deref().unwrap_or(""),
                        false,
                    )?;
                    match choice {
                        ConflictChoice::Skip => {
                            return Ok(ApplyOutcome::Skipped {
                                message: format!("skipped {}", df.target_normalized),
                            });
                        }
                        ConflictChoice::Capture => {
                            let dest = capture_dotfile(ctx.home_dir, df)?;
                            return Ok(ApplyOutcome::Changed {
                                entry: Some(make_dotfile_entry(
                                    df, provenance, None, None, false, None,
                                )),
                                message: format!(
                                    "captured {} -> {}",
                                    df.target_normalized,
                                    dest.display()
                                ),
                                backup_path: None,
                            });
                        }
                        ConflictChoice::Merge | ConflictChoice::Overwrite => {}
                    }
                }
                if std::fs::metadata(&target_path).is_ok_and(|m| m.is_file()) {
                    backup_path = Some(
                        save_backup(ctx.state_dir, &df.target_normalized, &target_path)?
                            .display()
                            .to_string(),
                    );
                }
                std::fs::remove_file(&target_path).map_err(|e| CoreError::io(&target_path, e))?;
            }

            create_symlink_file(&df.source_path, &target_path)?;
            return Ok(ApplyOutcome::Changed {
                entry: Some(make_dotfile_entry(df, provenance, None, None, false, None)),
                message: format!(
                    "symlinked {} -> {}",
                    df.target_normalized,
                    df.source_path.display()
                ),
                backup_path,
            });
        }

        // Copy / rendered mode.
        let desired = prepare_desired(ctx, df, local_state_entry)?;
        let target_exists = target_path.exists();
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(if target_exists {
                Provenance::PreExisting
            } else {
                Provenance::Installed
            });

        let mut backup_path = None;
        if target_exists && action.kind == PlannedActionKind::Update {
            let base_bytes = local_state_entry
                .and_then(|e| e.base_snapshot_hash.as_deref())
                .and_then(|h| std::fs::read(LocalState::base_snapshot_path(ctx.state_dir, h)).ok());
            let choice = if ctx.yes {
                ConflictChoice::Overwrite
            } else if ctx.interactive {
                self.conflict_resolver.resolve(
                    df,
                    action.diff.as_deref().unwrap_or(""),
                    base_bytes.is_some() && !desired.contains_secrets,
                )?
            } else {
                return Ok(ApplyOutcome::Skipped {
                    message: format!(
                        "skipped drifted dotfile {} (non-interactive; pass --yes to overwrite with backup)",
                        df.target_normalized
                    ),
                });
            };

            match choice {
                ConflictChoice::Skip => {
                    return Ok(ApplyOutcome::Skipped {
                        message: format!("skipped {}", df.target_normalized),
                    });
                }
                ConflictChoice::Capture => {
                    let dest = capture_dotfile(ctx.home_dir, df)?;
                    let live_bytes =
                        std::fs::read(&target_path).map_err(|e| CoreError::io(&target_path, e))?;
                    let live_hash = hash_bytes(&live_bytes);
                    let src_hash = hash_source_and_vars(&live_bytes, ctx.vars);
                    save_base_snapshot(ctx.state_dir, &live_hash, &live_bytes)?;
                    return Ok(ApplyOutcome::Changed {
                        entry: Some(make_dotfile_entry(
                            df,
                            provenance,
                            Some(live_hash.clone()),
                            Some(src_hash),
                            false,
                            Some(live_hash),
                        )),
                        message: format!("captured {} -> {}", df.target_normalized, dest.display()),
                        backup_path: None,
                    });
                }
                ConflictChoice::Merge => {
                    let base = base_bytes.ok_or_else(|| CoreError::Provider {
                        provider: "dotfile".to_string(),
                        resource_id: resource.resource_id().to_string(),
                        message: "no base snapshot available for 3-way merge".to_string(),
                    })?;
                    let live_bytes =
                        std::fs::read(&target_path).map_err(|e| CoreError::io(&target_path, e))?;
                    let base_str = String::from_utf8_lossy(&base);
                    let live_str = String::from_utf8_lossy(&live_bytes);
                    let desired_str = String::from_utf8_lossy(&desired.bytes);

                    let merged = match diffy::merge(&base_str, &live_str, &desired_str) {
                        Ok(clean) => clean,
                        Err(with_markers) => {
                            match self
                                .conflict_resolver
                                .resolve_merge_conflicts(&target_path, &with_markers)?
                            {
                                Some(resolved) => resolved,
                                None => {
                                    return Ok(ApplyOutcome::Skipped {
                                        message: format!(
                                            "aborted merge for {}",
                                            df.target_normalized
                                        ),
                                    });
                                }
                            }
                        }
                    };
                    backup_path = Some(
                        save_backup(ctx.state_dir, &df.target_normalized, &target_path)?
                            .display()
                            .to_string(),
                    );
                    let merged_bytes = merged.into_bytes();
                    write_atomic_file(&target_path, &merged_bytes, df.executable)?;
                    let merged_hash = hash_bytes(&merged_bytes);
                    save_base_snapshot(ctx.state_dir, &desired.content_hash, &desired.bytes)?;
                    return Ok(ApplyOutcome::Changed {
                        entry: Some(make_dotfile_entry(
                            df,
                            provenance,
                            Some(merged_hash),
                            Some(desired.source_hash),
                            false,
                            Some(desired.content_hash),
                        )),
                        message: format!("merged {}", df.target_normalized),
                        backup_path,
                    });
                }
                ConflictChoice::Overwrite => {
                    backup_path = Some(
                        save_backup_with_mode(
                            ctx.state_dir,
                            &df.target_normalized,
                            &target_path,
                            desired.contains_secrets,
                        )?
                        .display()
                        .to_string(),
                    );
                }
            }
        }

        let unix_mode = match df.executable {
            Some(true) => Some(0o755),
            Some(false) => Some(0o644),
            None if df.encrypted => Some(0o600),
            None => None,
        };
        write_atomic_file_with_mode(&target_path, &desired.bytes, unix_mode)?;
        let base_snapshot_hash = if !desired.contains_secrets {
            save_base_snapshot(ctx.state_dir, &desired.content_hash, &desired.bytes)?;
            Some(desired.content_hash.clone())
        } else {
            None
        };

        Ok(ApplyOutcome::Changed {
            entry: Some(make_dotfile_entry(
                df,
                provenance,
                Some(desired.content_hash),
                Some(desired.source_hash),
                desired.contains_secrets,
                base_snapshot_hash,
            )),
            message: format!("wrote {}", df.target_normalized),
            backup_path,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let target_path = expand_target_path(&entry.id, ctx.home_dir);
        match std::fs::symlink_metadata(&target_path) {
            Ok(_) => {
                std::fs::remove_file(&target_path).map_err(|e| CoreError::io(&target_path, e))?;
                Ok(ApplyOutcome::Pruned {
                    message: format!("removed orphan dotfile {}", entry.id),
                })
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(ApplyOutcome::Pruned {
                message: format!("orphan dotfile {} was already absent", entry.id),
            }),
            Err(e) => Err(CoreError::io(&target_path, e)),
        }
    }

    fn health_check(&self, _ctx: &ProviderContext<'_>) -> ProviderHealth {
        ProviderHealth {
            provider: "dotfile".to_string(),
            available: true,
            detail: "native engine ready".to_string(),
        }
    }
}
