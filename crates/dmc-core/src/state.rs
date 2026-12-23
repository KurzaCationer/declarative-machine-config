use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{CoreError, Result};
use crate::model::{Provenance, ResourceId};

pub const LOCAL_STATE_VERSION: u32 = 1;

/// Per-Resource entry recorded in the Machine-local Local State.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalStateEntry {
    pub provider: String,
    pub id: String,
    pub provenance: Provenance,
    /// SHA-256 hex digest of rendered/copied file contents (never plaintext secrets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    /// SHA-256 hex digest of template source + variables (used for non-interactive drift checks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_hash: Option<String>,
    /// Hash pointing to the saved base snapshot for 3-way dotfile merges (non-secret files only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_snapshot_hash: Option<String>,
    /// File mode (`copy` or `symlink`) for dotfile entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Whether the source template referenced `secret(...)` calls.
    #[serde(default)]
    pub contains_secrets: bool,
    /// Extensible provider-specific metadata (e.g. scoop bucket URL, prior OS value in M2).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, serde_json::Value>,
    pub recorded_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl LocalStateEntry {
    pub fn new(provider: impl Into<String>, id: impl Into<String>, provenance: Provenance) -> Self {
        let now = Utc::now();
        Self {
            provider: provider.into(),
            id: id.into(),
            provenance,
            content_hash: None,
            source_hash: None,
            base_snapshot_hash: None,
            mode: None,
            contains_secrets: false,
            metadata: BTreeMap::new(),
            recorded_at: now,
            updated_at: now,
        }
    }

    pub fn resource_id(&self) -> ResourceId {
        ResourceId::new(&self.provider, &self.id)
    }

    pub fn with_recorded_at(mut self, recorded_at: DateTime<Utc>) -> Self {
        self.recorded_at = recorded_at;
        self
    }
}

/// Machine-local JSON Local State stored outside the State Repository.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalState {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_repo_commit: Option<String>,
    #[serde(default)]
    pub resources: BTreeMap<ResourceId, LocalStateEntry>,
}

impl Default for LocalState {
    fn default() -> Self {
        Self {
            version: LOCAL_STATE_VERSION,
            machine_id: None,
            last_sync_at: None,
            last_repo_commit: None,
            resources: BTreeMap::new(),
        }
    }
}

impl LocalState {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path).map_err(|e| CoreError::io(path, e))?;
        let local_state: Self = serde_json::from_str(&raw)?;
        Ok(local_state)
    }

    /// Persist atomically via temp file in the same directory + fsync + rename.
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|e| CoreError::io(parent, e))?;

        let serialized = serde_json::to_vec_pretty(self)?;
        let mut tmp =
            tempfile::NamedTempFile::new_in(parent).map_err(|e| CoreError::io(parent, e))?;
        tmp.write_all(&serialized)
            .and_then(|_| tmp.write_all(b"\n"))
            .and_then(|_| tmp.as_file().sync_all())
            .map_err(|e| CoreError::io(tmp.path(), e))?;
        tmp.persist(path)
            .map_err(|e| CoreError::io(path, e.error))?;
        Ok(())
    }

    pub fn get(&self, key: &ResourceId) -> Option<&LocalStateEntry> {
        self.resources.get(key)
    }

    pub fn record(&mut self, mut entry: LocalStateEntry) {
        let key = entry.resource_id();
        let now = Utc::now();
        if let Some(prev) = self.resources.get(&key) {
            entry.recorded_at = prev.recorded_at;
        }
        entry.updated_at = now;
        self.resources.insert(key, entry);
    }

    pub fn record_and_save(&mut self, path: &Path, entry: LocalStateEntry) -> Result<()> {
        self.record(entry);
        self.save_atomic(path)
    }

    pub fn remove_and_save(
        &mut self,
        path: &Path,
        key: &ResourceId,
    ) -> Result<Option<LocalStateEntry>> {
        let removed = self.resources.remove(key);
        self.save_atomic(path)?;
        Ok(removed)
    }

    pub fn base_snapshot_path(state_dir: &Path, hash: &str) -> PathBuf {
        state_dir.join("base").join(hash)
    }
}

pub fn hash_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

pub fn hash_source_and_vars(source: &[u8], vars: &BTreeMap<String, toml::Value>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(source);
    hasher.update(b"\0");
    if let Ok(json) = serde_json::to_vec(vars) {
        hasher.update(&json);
    }
    hex::encode(hasher.finalize())
}
