use std::collections::BTreeMap;

use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};

use crate::status::SyncStatus;

/// Platform/OS scoping condition on a Feature.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WhenCondition {
    #[serde(default)]
    pub os: Vec<String>,
    #[serde(default)]
    pub distro: Vec<String>,
    #[serde(default)]
    pub arch: Vec<String>,
}

impl WhenCondition {
    pub fn matches(&self, os: &str, distro: &str, distro_like: &[String], arch: &str) -> bool {
        if !self.os.is_empty()
            && !self
                .os
                .iter()
                .any(|o| crate::model::normalize_os(o).eq_ignore_ascii_case(os))
        {
            return false;
        }
        if !self.distro.is_empty()
            && !self.distro.iter().any(|d| {
                d.eq_ignore_ascii_case(distro)
                    || distro_like.iter().any(|like| d.eq_ignore_ascii_case(like))
            })
        {
            return false;
        }
        if !self.arch.is_empty() && !self.arch.iter().any(|a| a.eq_ignore_ascii_case(arch)) {
            return false;
        }
        true
    }
}

/// Package entry: shorthand string ID or detailed table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum PackageEntry {
    Id(String),
    Detailed(DetailedPackageEntry),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DetailedPackageEntry {
    pub id: String,
    #[serde(default)]
    pub interactive: bool,
}

impl PackageEntry {
    pub fn id(&self) -> &str {
        match self {
            Self::Id(id) => id,
            Self::Detailed(d) => &d.id,
        }
    }

    pub fn interactive(&self) -> bool {
        match self {
            Self::Id(_) => false,
            Self::Detailed(d) => d.interactive,
        }
    }
}

/// Scoop bucket entry: shorthand name or `{ name, url }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ScoopBucketEntry {
    Name(String),
    Detailed(DetailedScoopBucketEntry),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DetailedScoopBucketEntry {
    pub name: String,
    pub url: Option<String>,
}

impl ScoopBucketEntry {
    pub fn name(&self) -> &str {
        match self {
            Self::Name(name) => name,
            Self::Detailed(d) => &d.name,
        }
    }

    pub fn url(&self) -> Option<&str> {
        match self {
            Self::Name(_) => None,
            Self::Detailed(d) => d.url.as_deref(),
        }
    }
}

/// Rustup component/target entry: shorthand name or `{ name, toolchain }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum RustupEntry {
    Name(String),
    Detailed(DetailedRustupEntry),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DetailedRustupEntry {
    pub name: String,
    #[serde(default)]
    pub toolchain: Option<String>,
}

impl RustupEntry {
    pub fn name(&self) -> &str {
        match self {
            Self::Name(name) => name,
            Self::Detailed(d) => &d.name,
        }
    }

    pub fn toolchain(&self) -> Option<&str> {
        match self {
            Self::Name(_) => None,
            Self::Detailed(d) => d.toolchain.as_deref(),
        }
    }
}

/// System package declarations (Tier-1: Milestone 1; Tier-2 best-effort: Milestone 3).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PackagesConfig {
    #[serde(default)]
    pub pacman: Vec<PackageEntry>,
    #[serde(default)]
    pub aur_helper: Option<String>,
    #[serde(default)]
    pub aur: Vec<PackageEntry>,
    #[serde(default)]
    pub winget: Vec<PackageEntry>,
    #[serde(default)]
    pub scoop_buckets: Vec<ScoopBucketEntry>,
    #[serde(default)]
    pub scoop: Vec<PackageEntry>,
    #[serde(default)]
    pub choco: Vec<PackageEntry>,
    #[serde(default)]
    pub apt: Vec<PackageEntry>,
    #[serde(default)]
    pub dnf: Vec<PackageEntry>,
    #[serde(default)]
    pub flatpak: Vec<PackageEntry>,
    #[serde(default)]
    pub brew: Vec<PackageEntry>,
}

/// Dev-ecosystem toolchain & editor extension declarations (Milestone 2, Phase 2).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolchainsConfig {
    #[serde(default)]
    pub mise: Vec<String>,
    #[serde(default)]
    pub rustup_toolchains: Vec<String>,
    #[serde(default)]
    pub rustup_components: Vec<RustupEntry>,
    #[serde(default)]
    pub rustup_targets: Vec<RustupEntry>,
    #[serde(default)]
    pub cargo: Vec<String>,
    #[serde(default)]
    pub uv: Vec<String>,
    #[serde(default)]
    pub npm: Vec<String>,
    #[serde(default)]
    pub pnpm: Vec<String>,
    #[serde(default)]
    pub vscode: Vec<String>,
    #[serde(default)]
    pub vscodium: Vec<String>,
    #[serde(default)]
    pub cursor: Vec<String>,
}

/// Secret decryption key references (never plaintext keys/passphrases).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SecretsConfig {
    /// Local path to an age X25519 identity file (e.g. `~/.config/age/keys.txt`).
    #[serde(default)]
    pub age_identity_file: Option<String>,
    /// Local path to an OpenSSH private key used for age decryption (e.g. `~/.ssh/id_ed25519`).
    #[serde(default)]
    pub age_ssh_key: Option<String>,
    /// Proton Pass URI returning an age secret key identity (`pass://Vault/Item/Field`).
    #[serde(default)]
    pub age_identity_ref: Option<String>,
    /// Proton Pass URI returning a passphrase for scrypt-encrypted `.age` files or SSH keys.
    #[serde(default)]
    pub age_passphrase_ref: Option<String>,
    /// Name of an environment variable holding a passphrase (never the passphrase itself).
    #[serde(default)]
    pub age_passphrase_env: Option<String>,
}

impl SecretsConfig {
    /// Overlay non-None fields from `other` on top of `self`.
    pub fn merge_from(&mut self, other: &SecretsConfig) {
        if other.age_identity_file.is_some() {
            self.age_identity_file = other.age_identity_file.clone();
        }
        if other.age_ssh_key.is_some() {
            self.age_ssh_key = other.age_ssh_key.clone();
        }
        if other.age_identity_ref.is_some() {
            self.age_identity_ref = other.age_identity_ref.clone();
        }
        if other.age_passphrase_ref.is_some() {
            self.age_passphrase_ref = other.age_passphrase_ref.clone();
        }
        if other.age_passphrase_env.is_some() {
            self.age_passphrase_env = other.age_passphrase_env.clone();
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DotfileMode {
    #[default]
    Copy,
    Symlink,
}

/// Declarative dotfile or rendered config entry.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DotfileEntry {
    /// Relative path inside `features/<name>/files/` (for directory Features) or shared root `files/`.
    pub source: String,
    /// Target path (e.g. `~/.config/nvim/init.lua`).
    pub target: String,
    /// `copy` (default, supports templates) or `symlink` (static non-templated only).
    #[serde(default)]
    pub mode: DotfileMode,
    /// Explicitly override template detection (defaults to `.tmpl` / `.tmpl.age`).
    #[serde(default)]
    pub template: Option<bool>,
    /// Explicitly override age decryption detection (defaults to `source.ends_with(".age")`).
    #[serde(default)]
    pub encrypted: Option<bool>,
    /// Optional per-file age identity reference (file path, SSH key path, or `pass://` URI).
    #[serde(default)]
    pub age_identity: Option<String>,
    /// Allow this definition to win a collision with another Feature's definition.
    #[serde(default, rename = "override")]
    pub override_existing: bool,
    /// Optional executable bit on Unix.
    #[serde(default)]
    pub executable: Option<bool>,
}

/// Declarative managed directory entry (empty-only prune).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DirectoryEntry {
    pub path: String,
    /// Optional Unix octal mode (e.g. `"0700"`, `"0755"`).
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum GitUpdateMode {
    #[default]
    None,
    FfOnly,
}

/// Declarative clonable git repository entry (never auto-deleted on prune).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitRepoEntry {
    pub url: String,
    pub target: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub update: GitUpdateMode,
    #[serde(default, rename = "override")]
    pub override_existing: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OsScope {
    #[default]
    User,
    Machine,
    System,
}

impl OsScope {
    pub fn is_privileged(self) -> bool {
        matches!(self, Self::Machine | Self::System)
    }

    pub fn canonical_env(self) -> Self {
        match self {
            Self::User => Self::User,
            Self::Machine | Self::System => Self::Machine,
        }
    }

    pub fn canonical_systemd(self) -> Self {
        match self {
            Self::User => Self::User,
            Self::Machine | Self::System => Self::System,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Machine => "machine",
            Self::System => "system",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RegistryValueType {
    #[default]
    String,
    ExpandString,
    Dword,
    Qword,
    MultiString,
}

impl RegistryValueType {
    pub fn reg_type_name(self) -> &'static str {
        match self {
            Self::String => "REG_SZ",
            Self::ExpandString => "REG_EXPAND_SZ",
            Self::Dword => "REG_DWORD",
            Self::Qword => "REG_QWORD",
            Self::MultiString => "REG_MULTI_SZ",
        }
    }
}

/// Declarative Windows Registry value (`HKCU` or `HKLM`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RegistryEntry {
    /// Registry key path starting with `HKCU\` / `HKEY_CURRENT_USER\` or `HKLM\` / `HKEY_LOCAL_MACHINE\`.
    pub key: String,
    /// Value name (`""` or `"@"` for the key's `(Default)` value).
    pub name: String,
    #[serde(default)]
    pub value_type: RegistryValueType,
    #[schemars(with = "serde_json::Value")]
    pub value: toml::Value,
    #[serde(default, rename = "override")]
    pub override_existing: bool,
}

/// Declarative User or Machine environment variable.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnvVarEntry {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub scope: OsScope,
    #[serde(default, rename = "override")]
    pub override_existing: bool,
}

/// Declarative User or Machine `PATH` entry.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PathEntry {
    pub entry: String,
    #[serde(default)]
    pub scope: OsScope,
}

/// Declarative Linux `systemd` unit enablement/activation state.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SystemdEntry {
    pub unit: String,
    #[serde(default)]
    pub scope: OsScope,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub active: Option<bool>,
    #[serde(default, rename = "override")]
    pub override_existing: bool,
}

/// Declarative `/etc/...` file (always elevated, reversible via backup).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EtcFileEntry {
    pub source: String,
    pub target: String,
    /// Optional Unix octal mode (e.g. `"0644"`, `"0600"`).
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub template: Option<bool>,
    #[serde(default)]
    pub encrypted: Option<bool>,
    #[serde(default)]
    pub age_identity: Option<String>,
    #[serde(default, rename = "override")]
    pub override_existing: bool,
}

/// Reversible OS settings section (`[os]`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OsSettingsConfig {
    #[serde(default)]
    pub registry: Vec<RegistryEntry>,
    #[serde(default)]
    pub env: Vec<EnvVarEntry>,
    #[serde(default)]
    pub path: Vec<PathEntry>,
    #[serde(default)]
    pub systemd: Vec<SystemdEntry>,
    #[serde(default)]
    pub etc_files: Vec<EtcFileEntry>,
}

/// Escape-hatch idempotent Task (`[[tasks]]`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskEntry {
    pub name: String,
    pub check: String,
    pub apply: String,
    #[serde(default)]
    pub remove: Option<String>,
    #[serde(default)]
    pub elevated: bool,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default, rename = "override")]
    pub override_existing: bool,
}

/// Deduplicated reactive `on_change` Hook (`[[hooks]]`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HookEntry {
    pub name: String,
    pub watch: Vec<String>,
    pub command: String,
    #[serde(default)]
    pub elevated: bool,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default, rename = "override")]
    pub override_existing: bool,
}

/// Declarative Machine manifest stored at `machines/<id>.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MachineManifest {
    /// Machine ID (optional; defaults to filename stem, validated to match if set).
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// Required declared OS (`linux`, `windows`, `macos`), auto-filled by `dmc init`.
    pub os: String,
    /// Required declared distro (`arch`, `cachyos`, `windows11`, etc.), auto-filled by `dmc init`.
    pub distro: String,
    /// Optional parent distro family tokens (e.g. `["arch"]` on CachyOS), auto-filled by `dmc init`.
    #[serde(default)]
    pub distro_like: Vec<String>,
    /// Required declared CPU architecture (`x86_64`, `aarch64`), auto-filled by `dmc init`.
    pub arch: String,
    /// Enabled Feature names (must include all compatible `always = true` Features).
    #[serde(default)]
    pub features: Vec<String>,
    /// Canonical resource IDs to opt out of (e.g. `pacman:nano`, `dotfile:.bashrc`).
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Machine-level variable overrides.
    #[serde(default)]
    #[schemars(with = "BTreeMap<String, serde_json::Value>")]
    pub vars: BTreeMap<String, toml::Value>,
    #[serde(default)]
    pub secrets: SecretsConfig,
    #[serde(default)]
    pub packages: PackagesConfig,
    #[serde(default)]
    pub toolchains: ToolchainsConfig,
    #[serde(default)]
    pub directories: Vec<DirectoryEntry>,
    #[serde(default)]
    pub git_repos: Vec<GitRepoEntry>,
    #[serde(default)]
    pub dotfiles: Vec<DotfileEntry>,
    #[serde(default)]
    pub os_settings: OsSettingsConfig,
    #[serde(default)]
    pub tasks: Vec<TaskEntry>,
    #[serde(default)]
    pub hooks: Vec<HookEntry>,
}

/// Platform-scoped override section inside a Feature manifest (`[os.<name>]`, `[distro.<name>]`, `[arch.<name>]`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlatformScopedConfig {
    /// Child Features included only when this platform scope matches.
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    #[schemars(with = "BTreeMap<String, serde_json::Value>")]
    pub vars: BTreeMap<String, toml::Value>,
    #[serde(default)]
    pub secrets: SecretsConfig,
    #[serde(default)]
    pub packages: PackagesConfig,
    #[serde(default)]
    pub toolchains: ToolchainsConfig,
    #[serde(default)]
    pub directories: Vec<DirectoryEntry>,
    #[serde(default)]
    pub git_repos: Vec<GitRepoEntry>,
    #[serde(default)]
    pub dotfiles: Vec<DotfileEntry>,
    #[serde(default)]
    pub os_settings: OsSettingsConfig,
    #[serde(default)]
    pub tasks: Vec<TaskEntry>,
    #[serde(default)]
    pub hooks: Vec<HookEntry>,
}

/// Declarative Feature manifest stored at `features/<name>.toml` (flat default)
/// or `features/<name>/feature.toml` (when colocating feature-specific files).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FeatureManifest {
    /// Feature name (optional; defaults to file stem / directory name, validated to match if set).
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// Mandatory always-on Feature: auto-included in `dmc init`, cannot be disabled,
    /// and required on every compatible Machine by `dmc validate`.
    #[serde(default)]
    pub always: bool,
    /// Child Features included before this Feature's own defaults and resources.
    #[serde(default)]
    pub include: Vec<String>,
    /// Optional top-level platform condition for truly OS-exclusive Features (e.g. `hyprland`).
    #[serde(default)]
    pub when: Option<WhenCondition>,
    /// Feature default variables.
    #[serde(default)]
    #[schemars(with = "BTreeMap<String, serde_json::Value>")]
    pub vars: BTreeMap<String, toml::Value>,
    #[serde(default)]
    pub secrets: SecretsConfig,
    #[serde(default)]
    pub packages: PackagesConfig,
    #[serde(default)]
    pub toolchains: ToolchainsConfig,
    #[serde(default)]
    pub directories: Vec<DirectoryEntry>,
    #[serde(default)]
    pub git_repos: Vec<GitRepoEntry>,
    #[serde(default)]
    pub dotfiles: Vec<DotfileEntry>,
    #[serde(default)]
    pub os_settings: OsSettingsConfig,
    #[serde(default)]
    pub tasks: Vec<TaskEntry>,
    #[serde(default)]
    pub hooks: Vec<HookEntry>,
    /// OS-scoped overrides (`[os.linux]`, `[os.windows]`, `[os.macos]`, ...).
    #[serde(default)]
    pub os: BTreeMap<String, PlatformScopedConfig>,
    /// Distro-scoped overrides (`[distro.arch]`, `[distro.cachyos]`, `[distro.ubuntu]`, ...).
    #[serde(default)]
    pub distro: BTreeMap<String, PlatformScopedConfig>,
    /// CPU-architecture-scoped overrides (`[arch.x86_64]`, `[arch.aarch64]`, ...).
    #[serde(default)]
    pub arch: BTreeMap<String, PlatformScopedConfig>,
}

impl FeatureManifest {
    /// Whether this Feature's optional top-level `[when]` condition matches `facts`.
    pub fn matches_facts(&self, facts: &crate::model::MachineFacts) -> bool {
        match &self.when {
            Some(cond) => cond.matches(&facts.os, &facts.distro, &facts.distro_like, &facts.arch),
            None => true,
        }
    }
}

/// Untracked local-only variable and secret-reference overrides stored outside the State Repository (`local.toml`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalOverrides {
    #[serde(default)]
    pub vars: BTreeMap<String, toml::Value>,
    #[serde(default)]
    pub secrets: SecretsConfig,
}

/// Generate a JSON Schema bundle covering MachineManifest, FeatureManifest, and SyncStatus.
pub fn combined_json_schema() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "Declarative Machine Config Schemas",
        "definitions": {
            "machine": schema_for!(MachineManifest),
            "feature": schema_for!(FeatureManifest),
            "sync_status": schema_for!(SyncStatus),
        }
    })
}

pub fn machine_json_schema() -> serde_json::Value {
    serde_json::to_value(schema_for!(MachineManifest)).expect("schema serializes")
}

pub fn feature_json_schema() -> serde_json::Value {
    serde_json::to_value(schema_for!(FeatureManifest)).expect("schema serializes")
}
