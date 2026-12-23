use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dmc_core::model::{
    DesiredEtcFile, DesiredResource, ExecutionPhase, Provenance, parse_octal_mode,
};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
    ProviderHealth,
};
use dmc_core::state::{LocalStateEntry, hash_bytes, hash_source_and_vars};
use dmc_core::validate::render_template;
use dmc_core::{CoreError, PlaceholderSecretResolver, Result, SecretResolver};

use crate::dotfiles::{save_backup_with_mode, unified_diff, write_atomic_file_with_mode};

/// Reversible `/etc/...` managed files Provider (always elevated, Phase 5).
///
/// Safety invariants:
/// - Supports static files, MiniJinja `.tmpl`, and `.age` / `.tmpl.age` encrypted files.
/// - Never writes plaintext secrets to the Local State, base snapshots, or diffs.
/// - Saves a backup of any pre-existing file before modifying it so pruning restores the prior
///   file (and Unix mode) if pre-existing, or deletes it if tool-created.
#[derive(Debug, Default)]
pub struct EtcFileProvider {
    root_override: Option<PathBuf>,
}

impl EtcFileProvider {
    /// Redirect `/etc/...` paths under `root` for cross-platform Layer 3 TempDir tests.
    pub fn with_root(root: PathBuf) -> Self {
        Self {
            root_override: Some(root),
        }
    }

    fn resolve_target(&self, target_normalized: &str) -> PathBuf {
        match &self.root_override {
            Some(root) => {
                let rel = target_normalized.trim_start_matches('/');
                let mut out = root.clone();
                for seg in rel.split('/') {
                    if !seg.is_empty() {
                        out.push(seg);
                    }
                }
                out
            }
            None => PathBuf::from(target_normalized),
        }
    }
}

struct RenderedEtc {
    bytes: Vec<u8>,
    content_hash: String,
    source_hash: String,
    contains_secrets: bool,
    used_placeholder: bool,
}

fn prepare_etc_desired(
    ctx: &ProviderContext<'_>,
    file: &DesiredEtcFile,
    local_state_entry: Option<&LocalStateEntry>,
) -> Result<RenderedEtc> {
    let source_bytes =
        std::fs::read(&file.source_path).map_err(|e| CoreError::io(&file.source_path, e))?;
    let source_hash = hash_source_and_vars(&source_bytes, ctx.vars);

    if file.encrypted && ctx.read_only {
        return Ok(RenderedEtc {
            content_hash: source_hash.clone(),
            bytes: Vec::new(),
            source_hash,
            contains_secrets: true,
            used_placeholder: true,
        });
    }

    let plain_bytes = if file.encrypted {
        ctx.secrets.decrypt_age(
            &file.source_rel,
            &source_bytes,
            file.age_identity.as_deref(),
        )?
    } else {
        source_bytes
    };

    if !file.is_template {
        return Ok(RenderedEtc {
            content_hash: hash_bytes(&plain_bytes),
            bytes: plain_bytes,
            source_hash,
            contains_secrets: file.encrypted,
            used_placeholder: false,
        });
    }

    let tmpl_text = std::str::from_utf8(&plain_bytes).map_err(|e| CoreError::Template {
        source_path: file.source_path.clone(),
        message: format!("template is not valid UTF-8: {e}"),
    })?;

    let (secrets, used_placeholder) =
        if ctx.read_only && local_state_entry.is_some_and(|e| e.contains_secrets) {
            (
                Arc::new(PlaceholderSecretResolver) as Arc<dyn SecretResolver>,
                true,
            )
        } else {
            let is_ph = ctx.secrets.is_placeholder();
            (Arc::clone(&ctx.secrets), is_ph)
        };

    let (rendered, uris) = render_template(&file.source_rel, tmpl_text, ctx.vars, secrets)?;
    let bytes = rendered.into_bytes();
    Ok(RenderedEtc {
        content_hash: hash_bytes(&bytes),
        bytes,
        source_hash,
        contains_secrets: file.encrypted || !uris.is_empty(),
        used_placeholder,
    })
}

fn read_unix_mode(path: &Path) -> Option<u32> {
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

impl Provider for EtcFileProvider {
    fn id(&self) -> &'static str {
        "etc-file"
    }

    fn phase(&self) -> ExecutionPhase {
        ExecutionPhase::OsSettings
    }

    fn requires_elevation(&self, action: &PlannedActionKind, _resource: &DesiredResource) -> bool {
        action.is_mutating()
    }

    fn prune_requires_elevation(&self, _entry: &LocalStateEntry) -> bool {
        true
    }

    fn can_prune_pre_existing(&self, entry: &LocalStateEntry) -> bool {
        entry
            .metadata
            .get("prior_modified")
            .and_then(|v| v.as_bool())
            == Some(true)
    }

    fn inspect(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> Result<InspectState> {
        let DesiredResource::EtcFile(ef) = resource else {
            return Err(CoreError::Provider {
                provider: "etc-file".into(),
                resource_id: resource.resource_id().to_string(),
                message: "expected etc_file resource".into(),
            });
        };

        let target_path = self.resolve_target(&ef.target_normalized);
        match std::fs::symlink_metadata(&target_path) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(InspectState::Absent),
            Err(e) => return Err(CoreError::io(&target_path, e)),
        }

        let desired = prepare_etc_desired(ctx, ef, local_state_entry)?;
        let live_bytes = std::fs::read(&target_path).map_err(|e| CoreError::io(&target_path, e))?;
        let live_hash = hash_bytes(&live_bytes);

        if ctx.read_only
            && desired.used_placeholder
            && (ef.encrypted || local_state_entry.is_some_and(|e| e.contains_secrets))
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
                diff: Some("secret /etc file source or variables changed".to_string()),
                reason: "secret /etc file changed (run `dmc sync` to apply)".to_string(),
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
            Some("content differs from rendered secret /etc file (diff redacted)".to_string())
        } else {
            let live_str = String::from_utf8_lossy(&live_bytes);
            let desired_str = String::from_utf8_lossy(&desired.bytes);
            Some(unified_diff(
                &format!("live:{}", ef.target_normalized),
                &live_str,
                &format!("repo:{}", ef.source_rel),
                &desired_str,
            ))
        };

        Ok(InspectState::PresentDrifted {
            content_hash: Some(live_hash),
            diff,
            reason: "content differs from desired /etc file".to_string(),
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
        let (kind, reason, diff) = match (observed, local_state_entry) {
            (InspectState::Absent, Some(e)) if e.provenance == Provenance::Installed => (
                PlannedActionKind::Reinstall,
                "managed /etc file missing; reinstalling".to_string(),
                None,
            ),
            (InspectState::Absent, _) => (
                PlannedActionKind::Create,
                "write /etc file".to_string(),
                None,
            ),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "pre-existing /etc file already matches (recording as pre-existing)".to_string(),
                None,
            ),
            (InspectState::PresentDrifted { diff, reason, .. }, _) => {
                (PlannedActionKind::Update, reason.clone(), diff.clone())
            }
            _ => (PlannedActionKind::Noop, "up to date".to_string(), None),
        };
        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "etc-file".to_string(),
            phase: ExecutionPhase::OsSettings,
            kind,
            elevated: kind.is_mutating(),
            reason,
            diff,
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
        let DesiredResource::EtcFile(ef) = resource else {
            return Err(CoreError::Provider {
                provider: "etc-file".into(),
                resource_id: resource.resource_id().to_string(),
                message: "expected etc_file resource".into(),
            });
        };
        let desired = prepare_etc_desired(ctx, ef, local_state_entry)?;
        let target_path = self.resolve_target(&ef.target_normalized);
        let existed = target_path.exists();

        // Preserve original pre-dmc backup across repeated updates so prune restores cleanly.
        let mut backup_path_out = None;
        let (provenance, prior, prior_modified) = if let Some(prev) = local_state_entry
            && let Some(saved) = prev.metadata.get("prior").cloned()
        {
            let pm = prev
                .metadata
                .get("prior_modified")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            (prev.provenance, saved, pm)
        } else if existed {
            let prior_mode = read_unix_mode(&target_path);
            let bpath = save_backup_with_mode(
                ctx.state_dir,
                &ef.target_normalized,
                &target_path,
                desired.contains_secrets,
            )?;
            let bstr = bpath.display().to_string();
            backup_path_out = Some(bstr.clone());
            (
                Provenance::PreExisting,
                serde_json::json!({
                    "existed": true,
                    "backup_path": bstr,
                    "unix_mode": prior_mode,
                }),
                true,
            )
        } else {
            (
                Provenance::Installed,
                serde_json::json!({ "existed": false }),
                false,
            )
        };

        let unix_mode = match &ef.mode {
            Some(m) => Some(parse_octal_mode(m)?),
            None if ef.encrypted => Some(0o600),
            None => Some(0o644),
        };
        write_atomic_file_with_mode(&target_path, &desired.bytes, unix_mode)?;

        let mut entry = LocalStateEntry::new("etc-file", &ef.target_normalized, provenance);
        entry.content_hash = Some(desired.content_hash);
        entry.source_hash = Some(desired.source_hash);
        entry.contains_secrets = desired.contains_secrets;
        entry.metadata.insert("prior".into(), prior);
        entry.metadata.insert(
            "prior_modified".into(),
            serde_json::Value::Bool(prior_modified),
        );

        Ok(ApplyOutcome::Changed {
            entry: Some(entry),
            message: format!("wrote etc-file:{}", ef.target_normalized),
            backup_path: backup_path_out,
        })
    }

    fn prune(&self, _ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let target_path = self.resolve_target(&entry.id);
        let prior = entry.metadata.get("prior");
        let existed = prior
            .and_then(|p| p.get("existed"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if existed {
            let p = prior.unwrap();
            let Some(backup_path) = p.get("backup_path").and_then(|v| v.as_str()) else {
                return Ok(ApplyOutcome::Skipped {
                    message: format!(
                        "no backup recorded to restore pre-existing etc-file:{}",
                        entry.id
                    ),
                });
            };
            let bytes = std::fs::read(backup_path).map_err(|e| CoreError::io(backup_path, e))?;
            let mode = p
                .get("unix_mode")
                .and_then(|v| v.as_u64())
                .map(|m| m as u32);
            write_atomic_file_with_mode(&target_path, &bytes, mode)?;
            return Ok(ApplyOutcome::Pruned {
                message: format!("restored prior etc-file:{}", entry.id),
            });
        }

        match std::fs::remove_file(&target_path) {
            Ok(()) => Ok(ApplyOutcome::Pruned {
                message: format!("removed tool-created etc-file:{}", entry.id),
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(ApplyOutcome::Pruned {
                message: format!("orphan etc-file:{} was already absent", entry.id),
            }),
            Err(e) => Err(CoreError::io(&target_path, e)),
        }
    }

    fn health_check(&self, _ctx: &ProviderContext<'_>) -> ProviderHealth {
        ProviderHealth {
            provider: "etc-file".to_string(),
            available: cfg!(unix) || self.root_override.is_some(),
            detail: if cfg!(unix) || self.root_override.is_some() {
                "reversible /etc file engine ready".to_string()
            } else {
                "Unix /etc files not active on Windows".to_string()
            },
        }
    }
}
