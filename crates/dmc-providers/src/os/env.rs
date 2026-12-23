use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dmc_core::model::{
    DesiredEnvVar, DesiredPathEntry, DesiredResource, ExecutionPhase, Provenance,
};
use dmc_core::provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
    ProviderHealth,
};
use dmc_core::state::{LocalStateEntry, hash_bytes};
use dmc_core::{CoreError, OsScope, Result};

use super::registry::{
    RegistryData, WindowsRegistryBackend, default_registry_backend, parse_registry_data,
};
use crate::dotfiles::{save_backup_with_mode, write_atomic_file_with_mode};

const WIN_USER_ENV_KEY: &str = r"HKCU\Environment";
const WIN_MACHINE_ENV_KEY: &str =
    r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment";

fn win_env_key(scope: OsScope) -> &'static str {
    if scope.is_privileged() {
        WIN_MACHINE_ENV_KEY
    } else {
        WIN_USER_ENV_KEY
    }
}

fn entry_is_privileged(entry: &LocalStateEntry) -> bool {
    entry
        .metadata
        .get("scope")
        .and_then(|v| v.as_str())
        .map(|s| s == "machine" || s == "system")
        .unwrap_or_else(|| entry.id.starts_with("machine:") || entry.id.starts_with("system:"))
}

fn broadcast_env_change(enabled: bool) {
    #[cfg(windows)]
    if enabled {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
        };
        let wide: Vec<u16> = std::ffi::OsStr::new("Environment")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut result = 0usize;
        unsafe {
            SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                0,
                wide.as_ptr() as isize,
                SMTO_ABORTIFHUNG,
                2000,
                &mut result,
            );
        }
    }
    #[cfg(not(windows))]
    let _ = enabled;
}

fn unix_slug(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

fn unix_env_dropin_path(
    home_dir: &Path,
    env_var: &DesiredEnvVar,
    etc_root: Option<&Path>,
) -> PathBuf {
    let name = format!("50-dmc-{}.conf", unix_slug(&env_var.name));
    if env_var.scope.is_privileged() {
        let base = etc_root.unwrap_or_else(|| Path::new("/"));
        base.join("etc").join("environment.d").join(name)
    } else {
        home_dir.join(".config").join("environment.d").join(name)
    }
}

fn unix_path_dropin_path(
    home_dir: &Path,
    entry: &DesiredPathEntry,
    etc_root: Option<&Path>,
) -> PathBuf {
    let short_hash = &hash_bytes(entry.entry_normalized.as_bytes())[..8];
    let name = format!("60-dmc-path-{short_hash}.conf");
    if entry.scope.is_privileged() {
        let base = etc_root.unwrap_or_else(|| Path::new("/"));
        base.join("etc").join("environment.d").join(name)
    } else {
        home_dir.join(".config").join("environment.d").join(name)
    }
}

fn format_env_dropin(name: &str, value: &str) -> String {
    format!("{name}={value}\n")
}

/// Reversible User/Machine environment variable Provider (Phase 5).
///
/// - Windows (`facts.os == "windows"`): `HKCU\Environment` (user) or `HKLM\...\Environment` (machine, elevated).
/// - Linux/Unix: `~/.config/environment.d/50-dmc-<name>.conf` (user) or `/etc/environment.d/50-dmc-<name>.conf` (machine, elevated).
pub struct EnvVarProvider {
    suppress_broadcast: bool,
    etc_root: Option<PathBuf>,
    backend: Arc<dyn WindowsRegistryBackend>,
}

impl Default for EnvVarProvider {
    fn default() -> Self {
        Self {
            suppress_broadcast: false,
            etc_root: None,
            backend: default_registry_backend(),
        }
    }
}

impl EnvVarProvider {
    pub fn for_test(etc_root: Option<PathBuf>) -> Self {
        Self::for_test_with_backend(etc_root, default_registry_backend())
    }

    pub fn for_test_with_backend(
        etc_root: Option<PathBuf>,
        backend: Arc<dyn WindowsRegistryBackend>,
    ) -> Self {
        Self {
            suppress_broadcast: true,
            etc_root,
            backend,
        }
    }
}

impl Provider for EnvVarProvider {
    fn id(&self) -> &'static str {
        "os-env"
    }

    fn phase(&self) -> ExecutionPhase {
        ExecutionPhase::OsSettings
    }

    fn requires_elevation(&self, action: &PlannedActionKind, resource: &DesiredResource) -> bool {
        match resource {
            DesiredResource::EnvVar(e) => e.scope.is_privileged() && action.is_mutating(),
            _ => false,
        }
    }

    fn prune_requires_elevation(&self, entry: &LocalStateEntry) -> bool {
        entry_is_privileged(entry)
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
        let DesiredResource::EnvVar(env) = resource else {
            return Err(CoreError::Provider {
                provider: "os-env".into(),
                resource_id: resource.resource_id().to_string(),
                message: "expected env_var resource".into(),
            });
        };

        if ctx.facts.os == "windows" {
            if !self.backend.is_available() {
                return Ok(InspectState::Absent);
            }
            let key = win_env_key(env.scope);
            return match self.backend.read_value(key, &env.name)? {
                None => Ok(InspectState::Absent),
                Some(live) if live.display_value() == env.value => {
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
                Some(live) => Ok(InspectState::PresentDrifted {
                    content_hash: None,
                    diff: Some(format!("{} -> {}", live.display_value(), env.value)),
                    reason: "environment variable value differs".to_string(),
                    metadata: BTreeMap::new(),
                }),
            };
        }

        let path = unix_env_dropin_path(ctx.home_dir, env, self.etc_root.as_deref());
        if !path.exists() {
            return Ok(InspectState::Absent);
        }
        let expected = format_env_dropin(&env.name, &env.value);
        let actual = std::fs::read_to_string(&path).map_err(|e| CoreError::io(&path, e))?;
        if actual == expected {
            if local_state_entry.is_some() {
                Ok(InspectState::PresentMatching {
                    content_hash: Some(hash_bytes(actual.as_bytes())),
                    metadata: BTreeMap::new(),
                })
            } else {
                Ok(InspectState::PresentPreExisting {
                    content_hash: Some(hash_bytes(actual.as_bytes())),
                    metadata: BTreeMap::new(),
                })
            }
        } else {
            Ok(InspectState::PresentDrifted {
                content_hash: Some(hash_bytes(actual.as_bytes())),
                diff: Some(format!("{} -> {}", actual.trim(), expected.trim())),
                reason: "environment drop-in differs".to_string(),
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
        let elevated = match resource {
            DesiredResource::EnvVar(e) => e.scope.is_privileged(),
            _ => false,
        };
        let (kind, reason, diff) = match (observed, local_state_entry) {
            (InspectState::Absent, Some(e)) if e.provenance == Provenance::Installed => (
                PlannedActionKind::Reinstall,
                "managed env var missing; recreating".to_string(),
                None,
            ),
            (InspectState::Absent, _) => (
                PlannedActionKind::Create,
                "set environment variable".to_string(),
                None,
            ),
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "env var already matches (recording as pre-existing)".to_string(),
                None,
            ),
            (InspectState::PresentDrifted { diff, reason, .. }, _) => {
                (PlannedActionKind::Update, reason.clone(), diff.clone())
            }
            _ => (PlannedActionKind::Noop, "up to date".to_string(), None),
        };
        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "os-env".to_string(),
            phase: ExecutionPhase::OsSettings,
            kind,
            elevated: elevated && kind.is_mutating(),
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
        let DesiredResource::EnvVar(env) = resource else {
            return Err(CoreError::Provider {
                provider: "os-env".into(),
                resource_id: resource.resource_id().to_string(),
                message: "expected env_var resource".into(),
            });
        };
        let mut entry =
            LocalStateEntry::new("os-env", env.canonical_item_id(), Provenance::Installed);
        entry.metadata.insert(
            "scope".into(),
            serde_json::Value::String(env.scope.as_str().to_string()),
        );
        entry
            .metadata
            .insert("name".into(), serde_json::Value::String(env.name.clone()));

        if ctx.facts.os == "windows" {
            let key = win_env_key(env.scope);
            let live_before = self.backend.read_value(key, &env.name)?;
            let desired_data = match live_before.as_ref() {
                Some(RegistryData::ExpandString(_)) => {
                    RegistryData::ExpandString(env.value.clone())
                }
                _ => RegistryData::String(env.value.clone()),
            };
            self.backend.write_value(key, &env.name, &desired_data)?;
            broadcast_env_change(!self.suppress_broadcast);

            let (provenance, prior, prior_modified) = if let Some(prev) = local_state_entry
                && let Some(saved) = prev.metadata.get("prior").cloned()
            {
                let pm = prev
                    .metadata
                    .get("prior_modified")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                (prev.provenance, saved, pm)
            } else if let Some(before) = live_before {
                (
                    Provenance::PreExisting,
                    serde_json::json!({
                        "existed": true,
                        "reg_type": before.reg_type_name(),
                        "raw_data": before.display_value(),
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

            entry.provenance = provenance;
            entry.metadata.insert(
                "backend".into(),
                serde_json::Value::String("win_reg".into()),
            );
            entry
                .metadata
                .insert("key".into(), serde_json::Value::String(key.into()));
            entry.metadata.insert("prior".into(), prior);
            entry.metadata.insert(
                "prior_modified".into(),
                serde_json::Value::Bool(prior_modified),
            );
            return Ok(ApplyOutcome::Changed {
                entry: Some(entry),
                message: format!("set os-env:{}", env.canonical_item_id()),
                backup_path: None,
            });
        }

        let path = unix_env_dropin_path(ctx.home_dir, env, self.etc_root.as_deref());
        let existed = path.exists();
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
            let backup =
                save_backup_with_mode(ctx.state_dir, &env.canonical_item_id(), &path, false)?;
            (
                Provenance::PreExisting,
                serde_json::json!({
                    "existed": true,
                    "backup_path": backup.display().to_string(),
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

        let content = format_env_dropin(&env.name, &env.value);
        write_atomic_file_with_mode(&path, content.as_bytes(), Some(0o644))?;

        entry.provenance = provenance;
        entry.metadata.insert(
            "backend".into(),
            serde_json::Value::String("unix_envd".into()),
        );
        entry.metadata.insert(
            "dropin_path".into(),
            serde_json::Value::String(path.display().to_string()),
        );
        entry.metadata.insert("prior".into(), prior);
        entry.metadata.insert(
            "prior_modified".into(),
            serde_json::Value::Bool(prior_modified),
        );
        Ok(ApplyOutcome::Changed {
            entry: Some(entry),
            message: format!("wrote env drop-in for os-env:{}", env.canonical_item_id()),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let elevated = entry_is_privileged(entry);
        let backend = entry
            .metadata
            .get("backend")
            .and_then(|v| v.as_str())
            .unwrap_or(if ctx.facts.os == "windows" {
                "win_reg"
            } else {
                "unix_envd"
            });
        let prior = entry.metadata.get("prior");
        let existed = prior
            .and_then(|p| p.get("existed"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if backend == "win_reg" {
            let key = entry
                .metadata
                .get("key")
                .and_then(|v| v.as_str())
                .unwrap_or(if elevated {
                    WIN_MACHINE_ENV_KEY
                } else {
                    WIN_USER_ENV_KEY
                });
            let name = entry
                .metadata
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if existed {
                let p = prior.unwrap();
                let reg_type = p
                    .get("reg_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("REG_SZ");
                let raw_data = p.get("raw_data").and_then(|v| v.as_str()).unwrap_or("");
                let data = parse_registry_data(reg_type, raw_data)?;
                self.backend.write_value(key, name, &data)?;
            } else {
                self.backend.delete_value(key, name)?;
            }
            broadcast_env_change(!self.suppress_broadcast);
            return Ok(ApplyOutcome::Pruned {
                message: if existed {
                    format!("restored prior os-env:{}", entry.id)
                } else {
                    format!("removed tool-created os-env:{}", entry.id)
                },
            });
        }

        if let Some(dropin) = entry.metadata.get("dropin_path").and_then(|v| v.as_str()) {
            let path = PathBuf::from(dropin);
            if existed
                && let Some(backup) = prior
                    .and_then(|p| p.get("backup_path"))
                    .and_then(|v| v.as_str())
                && Path::new(backup).exists()
            {
                let bytes = std::fs::read(backup).map_err(|e| CoreError::io(backup, e))?;
                write_atomic_file_with_mode(&path, &bytes, Some(0o644))?;
                return Ok(ApplyOutcome::Pruned {
                    message: format!("restored prior os-env:{}", entry.id),
                });
            }
            if path.exists() {
                std::fs::remove_file(&path).map_err(|e| CoreError::io(&path, e))?;
            }
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed tool-created os-env:{}", entry.id),
        })
    }

    fn health_check(&self, ctx: &ProviderContext<'_>) -> ProviderHealth {
        if ctx.facts.os == "windows" {
            let available = self.backend.is_available();
            ProviderHealth {
                provider: "os-env".to_string(),
                available,
                detail: if available {
                    "native Win32 Registry API ready for HKCU/HKLM Environment".to_string()
                } else {
                    "native Win32 Registry API unavailable".to_string()
                },
            }
        } else {
            ProviderHealth {
                provider: "os-env".to_string(),
                available: true,
                detail: "environment.d drop-in engine ready".to_string(),
            }
        }
    }
}

fn split_win_path(raw: &str) -> Vec<String> {
    raw.split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn norm_win_path_entry(s: &str) -> String {
    let mut norm = s.trim().replace('\\', "/");
    while norm.len() > 1 && norm.ends_with('/') {
        norm.pop();
    }
    norm.to_ascii_lowercase()
}

/// Reversible User/Machine `PATH` entry Provider (Phase 5).
pub struct PathEntryProvider {
    suppress_broadcast: bool,
    etc_root: Option<PathBuf>,
    backend: Arc<dyn WindowsRegistryBackend>,
}

impl Default for PathEntryProvider {
    fn default() -> Self {
        Self {
            suppress_broadcast: false,
            etc_root: None,
            backend: default_registry_backend(),
        }
    }
}

impl PathEntryProvider {
    pub fn for_test(etc_root: Option<PathBuf>) -> Self {
        Self::for_test_with_backend(etc_root, default_registry_backend())
    }

    pub fn for_test_with_backend(
        etc_root: Option<PathBuf>,
        backend: Arc<dyn WindowsRegistryBackend>,
    ) -> Self {
        Self {
            suppress_broadcast: true,
            etc_root,
            backend,
        }
    }
}

impl Provider for PathEntryProvider {
    fn id(&self) -> &'static str {
        "os-path"
    }

    fn phase(&self) -> ExecutionPhase {
        ExecutionPhase::OsSettings
    }

    fn requires_elevation(&self, action: &PlannedActionKind, resource: &DesiredResource) -> bool {
        match resource {
            DesiredResource::PathEntry(p) => p.scope.is_privileged() && action.is_mutating(),
            _ => false,
        }
    }

    fn prune_requires_elevation(&self, entry: &LocalStateEntry) -> bool {
        entry_is_privileged(entry)
    }

    fn inspect(
        &self,
        ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> Result<InspectState> {
        let DesiredResource::PathEntry(p) = resource else {
            return Err(CoreError::Provider {
                provider: "os-path".into(),
                resource_id: resource.resource_id().to_string(),
                message: "expected path_entry resource".into(),
            });
        };

        if ctx.facts.os == "windows" {
            if !self.backend.is_available() {
                return Ok(InspectState::Absent);
            }
            let key = win_env_key(p.scope);
            let live = self.backend.read_value(key, "Path")?;
            let entries = live
                .as_ref()
                .map(|l| split_win_path(&l.display_value()))
                .unwrap_or_default();
            let want = norm_win_path_entry(&p.entry);
            let present = entries.iter().any(|e| norm_win_path_entry(e) == want);
            return if present {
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
            };
        }

        let path = unix_path_dropin_path(ctx.home_dir, p, self.etc_root.as_deref());
        if !path.exists() {
            return Ok(InspectState::Absent);
        }
        let expected = format!("PATH=\"${{PATH}}:{}\"\n", p.entry);
        let actual = std::fs::read_to_string(&path).map_err(|e| CoreError::io(&path, e))?;
        if actual == expected {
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
            Ok(InspectState::PresentDrifted {
                content_hash: None,
                diff: Some(format!("{} -> {}", actual.trim(), expected.trim())),
                reason: "PATH drop-in differs".to_string(),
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
        let elevated = match resource {
            DesiredResource::PathEntry(p) => p.scope.is_privileged(),
            _ => false,
        };
        let (kind, reason) = match (observed, local_state_entry) {
            (InspectState::Absent, Some(e)) if e.provenance == Provenance::Installed => (
                PlannedActionKind::Reinstall,
                "managed PATH entry missing; re-adding".to_string(),
            ),
            (InspectState::Absent, _) => {
                (PlannedActionKind::Create, "add entry to PATH".to_string())
            }
            (InspectState::PresentPreExisting { .. }, None) => (
                PlannedActionKind::RecordPreExisting,
                "PATH entry already present (recording as pre-existing)".to_string(),
            ),
            (InspectState::PresentDrifted { reason, .. }, _) => {
                (PlannedActionKind::Update, reason.clone())
            }
            _ => (PlannedActionKind::Noop, "PATH entry present".to_string()),
        };
        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: "os-path".to_string(),
            phase: ExecutionPhase::OsSettings,
            kind,
            elevated: elevated && kind.is_mutating(),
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
        let DesiredResource::PathEntry(p) = resource else {
            return Err(CoreError::Provider {
                provider: "os-path".into(),
                resource_id: resource.resource_id().to_string(),
                message: "expected path_entry resource".into(),
            });
        };
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        let mut entry = LocalStateEntry::new("os-path", p.canonical_item_id(), provenance);
        entry.metadata.insert(
            "scope".into(),
            serde_json::Value::String(p.scope.as_str().to_string()),
        );
        entry
            .metadata
            .insert("entry".into(), serde_json::Value::String(p.entry.clone()));

        if ctx.facts.os == "windows" {
            let key = win_env_key(p.scope);
            let live = self.backend.read_value(key, "Path")?;
            let mut entries = live
                .as_ref()
                .map(|l| split_win_path(&l.display_value()))
                .unwrap_or_default();
            let want = norm_win_path_entry(&p.entry);
            if !entries.iter().any(|e| norm_win_path_entry(e) == want) {
                entries.push(p.entry.clone());
                let joined = entries.join(";");
                let data = match live.as_ref() {
                    Some(RegistryData::String(_)) => RegistryData::String(joined),
                    _ => RegistryData::ExpandString(joined),
                };
                self.backend.write_value(key, "Path", &data)?;
                broadcast_env_change(!self.suppress_broadcast);
            }
            entry.metadata.insert(
                "backend".into(),
                serde_json::Value::String("win_reg".into()),
            );
            entry
                .metadata
                .insert("key".into(), serde_json::Value::String(key.into()));
            return Ok(ApplyOutcome::Changed {
                entry: Some(entry),
                message: format!("added PATH entry {}", p.entry),
                backup_path: None,
            });
        }

        let path = unix_path_dropin_path(ctx.home_dir, p, self.etc_root.as_deref());
        let content = format!("PATH=\"${{PATH}}:{}\"\n", p.entry);
        write_atomic_file_with_mode(&path, content.as_bytes(), Some(0o644))?;
        entry.metadata.insert(
            "backend".into(),
            serde_json::Value::String("unix_envd".into()),
        );
        entry.metadata.insert(
            "dropin_path".into(),
            serde_json::Value::String(path.display().to_string()),
        );
        Ok(ApplyOutcome::Changed {
            entry: Some(entry),
            message: format!("added PATH drop-in for {}", p.entry),
            backup_path: None,
        })
    }

    fn prune(&self, ctx: &ProviderContext<'_>, entry: &LocalStateEntry) -> Result<ApplyOutcome> {
        let elevated = entry_is_privileged(entry);
        let backend = entry
            .metadata
            .get("backend")
            .and_then(|v| v.as_str())
            .unwrap_or(if ctx.facts.os == "windows" {
                "win_reg"
            } else {
                "unix_envd"
            });

        if backend == "win_reg" {
            let key = entry
                .metadata
                .get("key")
                .and_then(|v| v.as_str())
                .unwrap_or(if elevated {
                    WIN_MACHINE_ENV_KEY
                } else {
                    WIN_USER_ENV_KEY
                });
            let target_entry = entry
                .metadata
                .get("entry")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let want = norm_win_path_entry(target_entry);
            if let Some(live) = self.backend.read_value(key, "Path")? {
                let filtered: Vec<String> = split_win_path(&live.display_value())
                    .into_iter()
                    .filter(|e| norm_win_path_entry(e) != want)
                    .collect();
                let joined = filtered.join(";");
                let data = match live {
                    RegistryData::String(_) => RegistryData::String(joined),
                    _ => RegistryData::ExpandString(joined),
                };
                self.backend.write_value(key, "Path", &data)?;
                broadcast_env_change(!self.suppress_broadcast);
            }
            return Ok(ApplyOutcome::Pruned {
                message: format!("removed tool-created os-path:{}", entry.id),
            });
        }

        if let Some(dropin) = entry.metadata.get("dropin_path").and_then(|v| v.as_str()) {
            let path = Path::new(dropin);
            if path.exists() {
                std::fs::remove_file(path).map_err(|e| CoreError::io(path, e))?;
            }
        }
        Ok(ApplyOutcome::Pruned {
            message: format!("removed tool-created os-path:{}", entry.id),
        })
    }

    fn health_check(&self, ctx: &ProviderContext<'_>) -> ProviderHealth {
        if ctx.facts.os == "windows" {
            let available = self.backend.is_available();
            ProviderHealth {
                provider: "os-path".to_string(),
                available,
                detail: if available {
                    "native Win32 Registry API ready for User/Machine PATH".to_string()
                } else {
                    "native Win32 Registry API unavailable".to_string()
                },
            }
        } else {
            ProviderHealth {
                provider: "os-path".to_string(),
                available: true,
                detail: "environment.d PATH drop-in engine ready".to_string(),
            }
        }
    }
}
