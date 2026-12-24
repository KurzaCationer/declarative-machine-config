use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::manifest::{
    DirectoryEntry, DotfileEntry, DotfileMode, EnvVarEntry, EtcFileEntry, FeatureManifest,
    GitRepoEntry, HookEntry, LocalOverrides, MachineManifest, OsSettingsConfig, PackageEntry,
    PackagesConfig, PathEntry, PlatformScopedConfig, RegistryEntry, RustupEntry, ScoopBucketEntry,
    SecretsConfig, SystemdEntry, TaskEntry, ToolchainsConfig,
};
use crate::model::{
    DesiredDirectory, DesiredDotfile, DesiredEnvVar, DesiredEtcFile, DesiredGitRepo, DesiredHook,
    DesiredPackage, DesiredPathEntry, DesiredRegistryValue, DesiredResource, DesiredScoopBucket,
    DesiredSystemdUnit, DesiredTask, DesiredToolchainItem, MachineFacts, PackageProviderKind,
    ResourceId, ResourceOrigin, ToolchainProviderKind, known_distro_like, normalize_os,
    normalize_registry_key, normalize_target_path, validate_relative_source_path,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DanglingExclude {
    pub machine_id: String,
    pub raw_entry: String,
    pub normalized_id: String,
}

/// On-disk representation of a Feature manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureLayout {
    /// Flat single file `features/<name>.toml` (dotfile sources resolve from shared root `files/`).
    Flat,
    /// Directory `features/<name>/feature.toml` with optional colocated `features/<name>/files/`.
    Directory,
}

/// Parsed Feature manifest together with its on-disk path and layout.
#[derive(Debug, Clone)]
pub struct LoadedFeature {
    pub name: String,
    pub manifest_path: PathBuf,
    pub layout: FeatureLayout,
    pub manifest: FeatureManifest,
}

/// All parsed manifests loaded from a State Repository.
#[derive(Debug, Clone)]
pub struct RepoManifests {
    pub repo_dir: PathBuf,
    pub machines: BTreeMap<String, (PathBuf, MachineManifest)>,
    pub features: BTreeMap<String, LoadedFeature>,
}

/// Fully resolved declarative configuration for a single Machine.
#[derive(Debug, Clone)]
pub struct ResolvedMachine {
    pub machine_id: String,
    pub repo_dir: PathBuf,
    pub facts: MachineFacts,
    pub active_features: Vec<String>,
    pub aur_helper: String,
    pub vars: BTreeMap<String, toml::Value>,
    pub secrets_config: SecretsConfig,
    pub resources: Vec<DesiredResource>,
    pub hooks: Vec<DesiredHook>,
    pub dangling_excludes: Vec<DanglingExclude>,
}

impl ResolvedMachine {
    pub fn resource_map(&self) -> BTreeMap<ResourceId, &DesiredResource> {
        self.resources
            .iter()
            .map(|r| (r.resource_id(), r))
            .collect()
    }
}

pub fn load_machine_manifest(path: &Path) -> Result<MachineManifest> {
    let raw = std::fs::read_to_string(path).map_err(|e| CoreError::io(path, e))?;
    toml::from_str(&raw).map_err(|e| CoreError::TomlParse {
        path: path.to_path_buf(),
        source: Box::new(e),
    })
}

pub fn load_feature_manifest(path: &Path) -> Result<FeatureManifest> {
    let raw = std::fs::read_to_string(path).map_err(|e| CoreError::io(path, e))?;
    toml::from_str(&raw).map_err(|e| CoreError::TomlParse {
        path: path.to_path_buf(),
        source: Box::new(e),
    })
}

/// Load optional untracked local-only variable and secret-reference overrides from `local.toml`.
pub fn load_local_overrides(path: &Path) -> Result<LocalOverrides> {
    if !path.exists() {
        return Ok(LocalOverrides::default());
    }
    let raw = std::fs::read_to_string(path).map_err(|e| CoreError::io(path, e))?;
    toml::from_str(&raw).map_err(|e| CoreError::TomlParse {
        path: path.to_path_buf(),
        source: Box::new(e),
    })
}

/// Load optional untracked local-only variable overrides from `local.toml` outside the State Repo.
pub fn load_local_vars(path: &Path) -> Result<BTreeMap<String, toml::Value>> {
    Ok(load_local_overrides(path)?.vars)
}

/// Load all `machines/*.toml`, flat `features/*.toml`, and directory `features/*/feature.toml` manifests.
pub fn load_repo_manifests(repo_dir: &Path) -> Result<RepoManifests> {
    let legacy_profiles = repo_dir.join("profiles");
    if legacy_profiles.exists() {
        return Err(CoreError::LegacyLayout {
            path: legacy_profiles,
            message: "legacy 'profiles/' layout is no longer supported; migrate profiles to 'features/<name>.toml' (or 'features/<name>/feature.toml' when colocating dotfiles) and update machine manifests to use `features = [...]`".to_string(),
        });
    }

    let mut machines = BTreeMap::new();
    let machines_dir = repo_dir.join("machines");
    if machines_dir.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(&machines_dir)
            .map_err(|e| CoreError::io(&machines_dir, e))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| CoreError::io(&machines_dir, e))?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("toml") || !path.is_file() {
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or_else(|| CoreError::InvalidPath {
                    path: path.display().to_string(),
                    reason: "machine filename must be valid UTF-8".to_string(),
                })?
                .to_string();
            let manifest = load_machine_manifest(&path)?;
            machines.insert(stem, (path, manifest));
        }
    }

    let mut features: BTreeMap<String, LoadedFeature> = BTreeMap::new();
    let features_dir = repo_dir.join("features");
    if features_dir.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(&features_dir)
            .map_err(|e| CoreError::io(&features_dir, e))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| CoreError::io(&features_dir, e))?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            if path.is_file() {
                if path.extension().and_then(|s| s.to_str()) != Some("toml") {
                    continue;
                }
                let name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .ok_or_else(|| CoreError::InvalidPath {
                        path: path.display().to_string(),
                        reason: "feature filename must be valid UTF-8".to_string(),
                    })?
                    .to_string();
                if let Some(existing) = features.get(&name) {
                    return Err(CoreError::DuplicateFeature {
                        name,
                        flat_path: path,
                        dir_path: existing.manifest_path.clone(),
                    });
                }
                let manifest = load_feature_manifest(&path)?;
                features.insert(
                    name.clone(),
                    LoadedFeature {
                        name,
                        manifest_path: path,
                        layout: FeatureLayout::Flat,
                        manifest,
                    },
                );
            } else if path.is_dir() {
                let name = entry
                    .file_name()
                    .to_str()
                    .ok_or_else(|| CoreError::InvalidPath {
                        path: path.display().to_string(),
                        reason: "feature directory name must be valid UTF-8".to_string(),
                    })?
                    .to_string();
                if name.starts_with('.') {
                    continue;
                }
                let manifest_path = path.join("feature.toml");
                if !manifest_path.is_file() {
                    return Err(CoreError::IncompleteFeatureDir { name, dir: path });
                }
                if let Some(existing) = features.get(&name) {
                    return Err(CoreError::DuplicateFeature {
                        name,
                        flat_path: existing.manifest_path.clone(),
                        dir_path: manifest_path,
                    });
                }
                let manifest = load_feature_manifest(&manifest_path)?;
                features.insert(
                    name.clone(),
                    LoadedFeature {
                        name,
                        manifest_path,
                        layout: FeatureLayout::Directory,
                        manifest,
                    },
                );
            }
        }
    }

    Ok(RepoManifests {
        repo_dir: repo_dir.to_path_buf(),
        machines,
        features,
    })
}

/// Collect all child feature names referenced via `include` across top-level and platform scopes.
fn all_feature_includes(manifest: &FeatureManifest) -> Vec<&str> {
    let mut out: Vec<&str> = manifest.include.iter().map(String::as_str).collect();
    for scope in manifest
        .os
        .values()
        .chain(manifest.distro.values())
        .chain(manifest.arch.values())
    {
        out.extend(scope.include.iter().map(String::as_str));
    }
    out
}

/// Verify that all feature `include` references exist and form an acyclic DAG.
pub fn check_feature_graph(features: &BTreeMap<String, LoadedFeature>) -> Result<()> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Visit {
        Visiting,
        Done,
    }

    fn dfs(
        name: &str,
        features: &BTreeMap<String, LoadedFeature>,
        state: &mut BTreeMap<String, Visit>,
        stack: &mut Vec<String>,
    ) -> Result<()> {
        if let Some(v) = state.get(name) {
            return match v {
                Visit::Done => Ok(()),
                Visit::Visiting => {
                    let start = stack.iter().position(|s| s == name).unwrap_or(0);
                    let mut cycle_nodes: Vec<&str> =
                        stack[start..].iter().map(String::as_str).collect();
                    cycle_nodes.push(name);
                    Err(CoreError::FeatureCycle {
                        cycle: cycle_nodes.join(" -> "),
                    })
                }
            };
        }
        let loaded = features
            .get(name)
            .ok_or_else(|| CoreError::MissingFeature {
                feature: name.to_string(),
                from: stack
                    .last()
                    .cloned()
                    .unwrap_or_else(|| "<root>".to_string()),
            })?;
        state.insert(name.to_string(), Visit::Visiting);
        stack.push(name.to_string());
        for child in all_feature_includes(&loaded.manifest) {
            if !features.contains_key(child) {
                return Err(CoreError::MissingFeature {
                    feature: child.to_string(),
                    from: format!("feature '{name}'"),
                });
            }
            dfs(child, features, state, stack)?;
        }
        stack.pop();
        state.insert(name.to_string(), Visit::Done);
        Ok(())
    }

    let mut state = BTreeMap::new();
    let mut stack = Vec::new();
    for name in features.keys() {
        dfs(name, features, &mut state, &mut stack)?;
    }
    Ok(())
}

/// Return matching scoped blocks inside a Feature in specificity order:
/// `os` (rank 1) -> `distro_like` (rank 2) -> exact `distro` (rank 3) -> `arch` (rank 4).
pub(crate) fn matching_feature_scopes<'a>(
    manifest: &'a FeatureManifest,
    facts: &MachineFacts,
) -> Vec<(u8, &'a PlatformScopedConfig)> {
    let mut scopes = Vec::new();
    for (key, cfg) in &manifest.os {
        if normalize_os(key).eq_ignore_ascii_case(&facts.os) {
            scopes.push((1, cfg));
        }
    }
    for (key, cfg) in &manifest.distro {
        if !key.eq_ignore_ascii_case(&facts.distro)
            && facts
                .distro_like
                .iter()
                .any(|like| like.eq_ignore_ascii_case(key))
        {
            scopes.push((2, cfg));
        }
    }
    for (key, cfg) in &manifest.distro {
        if key.eq_ignore_ascii_case(&facts.distro) {
            scopes.push((3, cfg));
        }
    }
    for (key, cfg) in &manifest.arch {
        if key.eq_ignore_ascii_case(&facts.arch) {
            scopes.push((4, cfg));
        }
    }
    scopes
}

/// Resolve a single Machine from disk using live host facts (overlaid with declared Machine
/// platform facts) or custom `facts_override`, plus optional local vars.
pub fn resolve_machine_from_repo(
    repo_dir: &Path,
    machine_id: &str,
    facts_override: Option<MachineFacts>,
    local_vars: &BTreeMap<String, toml::Value>,
) -> Result<ResolvedMachine> {
    let manifests = load_repo_manifests(repo_dir)?;
    if !manifests.machines.contains_key(machine_id) {
        return Err(CoreError::ManifestNotFound(
            repo_dir.join("machines").join(format!("{machine_id}.toml")),
        ));
    }
    let (_, machine) = &manifests.machines[machine_id];
    let facts = facts_override.unwrap_or_else(|| {
        let mut f = MachineFacts::detect(machine_id, machine.features.clone());
        if !machine.os.trim().is_empty() {
            f.os = normalize_os(&machine.os);
        }
        if !machine.distro.trim().is_empty() {
            let normalized = machine.distro.trim().to_ascii_lowercase();
            let mut merged_like: Vec<String> = machine
                .distro_like
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if normalized == f.distro {
                for live_like in &f.distro_like {
                    if !merged_like.contains(live_like) {
                        merged_like.push(live_like.clone());
                    }
                }
            }
            for fallback in known_distro_like(&normalized) {
                let tok = (*fallback).to_string();
                if !merged_like.contains(&tok) {
                    merged_like.push(tok);
                }
            }
            f.distro = normalized;
            f.distro_like = merged_like;
        }
        if !machine.arch.trim().is_empty() {
            f.arch = machine.arch.trim().to_string();
        }
        f
    });
    resolve_machine(&manifests, machine_id, &facts, local_vars)
}

#[derive(Debug, Clone)]
struct ScopedBucket<T> {
    rank: u8,
    items: Vec<T>,
}

fn push_scoped_candidate<T>(
    map: &mut BTreeMap<String, ScopedBucket<T>>,
    key: String,
    rank: u8,
    item: T,
) {
    match map.get_mut(&key) {
        Some(bucket) if rank > bucket.rank => {
            bucket.rank = rank;
            bucket.items.clear();
            bucket.items.push(item);
        }
        Some(bucket) if rank == bucket.rank => {
            bucket.items.push(item);
        }
        Some(_) => {}
        None => {
            map.insert(
                key,
                ScopedBucket {
                    rank,
                    items: vec![item],
                },
            );
        }
    }
}

fn flush_scoped_buckets<T>(
    local: BTreeMap<String, ScopedBucket<T>>,
    global: &mut BTreeMap<String, Vec<T>>,
) {
    for (key, bucket) in local {
        global.entry(key).or_default().extend(bucket.items);
    }
}

/// Resolve a single Machine manifest against loaded Features, facts, and local overrides.
pub fn resolve_machine(
    manifests: &RepoManifests,
    machine_id: &str,
    facts: &MachineFacts,
    local_vars: &BTreeMap<String, toml::Value>,
) -> Result<ResolvedMachine> {
    let (_, machine) = manifests.machines.get(machine_id).ok_or_else(|| {
        CoreError::ManifestNotFound(
            manifests
                .repo_dir
                .join("machines")
                .join(format!("{machine_id}.toml")),
        )
    })?;

    // Build topological order of active features matching platform `[when]` conditions.
    let mut ordered_features: Vec<String> = Vec::new();
    let mut visiting = BTreeSet::new();
    let mut visited = BTreeSet::new();
    let mut stack = Vec::new();

    for top in &machine.features {
        visit_feature(
            top,
            &format!("machine '{machine_id}'"),
            true,
            machine_id,
            &manifests.features,
            facts,
            &mut visiting,
            &mut visited,
            &mut stack,
            &mut ordered_features,
        )?;
    }

    // 1. Variable & secrets layering:
    //    built-in Machine facts -> Feature defaults (top-level -> os -> distro_like -> distro -> arch)
    //    -> Machine overrides -> local untracked overrides.
    let mut final_facts = facts.clone();
    final_facts.features = ordered_features.clone();
    let mut vars = final_facts.to_vars_map();
    let mut secrets_config = SecretsConfig::default();
    for fname in &ordered_features {
        let loaded = &manifests.features[fname];
        for (k, v) in &loaded.manifest.vars {
            vars.insert(k.clone(), v.clone());
        }
        secrets_config.merge_from(&loaded.manifest.secrets);
        for (_, scope) in matching_feature_scopes(&loaded.manifest, &final_facts) {
            for (k, v) in &scope.vars {
                vars.insert(k.clone(), v.clone());
            }
            secrets_config.merge_from(&scope.secrets);
        }
    }
    for (k, v) in &machine.vars {
        vars.insert(k.clone(), v.clone());
    }
    secrets_config.merge_from(&machine.secrets);
    for (k, v) in local_vars {
        vars.insert(k.clone(), v.clone());
    }

    // 2. Collect unioned and unique resource candidates across active Features then Machine.
    let mut aur_helper: Option<String> = None;
    let mut buckets: BTreeMap<String, DesiredScoopBucket> = BTreeMap::new();
    let mut packages: BTreeMap<(PackageProviderKind, String), DesiredPackage> = BTreeMap::new();
    let mut toolchains: BTreeMap<(ToolchainProviderKind, String), DesiredToolchainItem> =
        BTreeMap::new();
    let mut directories: BTreeMap<String, DesiredDirectory> = BTreeMap::new();
    let mut path_entries: BTreeMap<String, DesiredPathEntry> = BTreeMap::new();

    let mut git_repo_candidates: BTreeMap<String, Vec<DesiredGitRepo>> = BTreeMap::new();
    let mut dotfile_candidates: BTreeMap<String, Vec<DesiredDotfile>> = BTreeMap::new();
    let mut registry_candidates: BTreeMap<String, Vec<DesiredRegistryValue>> = BTreeMap::new();
    let mut env_candidates: BTreeMap<String, Vec<DesiredEnvVar>> = BTreeMap::new();
    let mut systemd_candidates: BTreeMap<String, Vec<DesiredSystemdUnit>> = BTreeMap::new();
    let mut etc_candidates: BTreeMap<String, Vec<DesiredEtcFile>> = BTreeMap::new();
    let mut task_candidates: BTreeMap<String, Vec<DesiredTask>> = BTreeMap::new();
    let mut hook_candidates: BTreeMap<String, Vec<DesiredHook>> = BTreeMap::new();

    for fname in &ordered_features {
        let loaded = &manifests.features[fname];
        let origin = ResourceOrigin::Feature(fname.clone());

        let mut local_git_repos: BTreeMap<String, ScopedBucket<DesiredGitRepo>> = BTreeMap::new();
        let mut local_dotfiles: BTreeMap<String, ScopedBucket<DesiredDotfile>> = BTreeMap::new();
        let mut local_registry: BTreeMap<String, ScopedBucket<DesiredRegistryValue>> =
            BTreeMap::new();
        let mut local_env: BTreeMap<String, ScopedBucket<DesiredEnvVar>> = BTreeMap::new();
        let mut local_systemd: BTreeMap<String, ScopedBucket<DesiredSystemdUnit>> = BTreeMap::new();
        let mut local_etc: BTreeMap<String, ScopedBucket<DesiredEtcFile>> = BTreeMap::new();
        let mut local_tasks: BTreeMap<String, ScopedBucket<DesiredTask>> = BTreeMap::new();
        let mut local_hooks: BTreeMap<String, ScopedBucket<DesiredHook>> = BTreeMap::new();

        collect_layer_resources(
            &manifests.repo_dir,
            Some(loaded),
            &final_facts,
            &origin,
            0,
            &loaded.manifest.packages,
            &loaded.manifest.toolchains,
            &loaded.manifest.directories,
            &loaded.manifest.git_repos,
            &loaded.manifest.dotfiles,
            &loaded.manifest.os_settings,
            &loaded.manifest.tasks,
            &loaded.manifest.hooks,
            &mut aur_helper,
            &mut buckets,
            &mut packages,
            &mut toolchains,
            &mut directories,
            &mut path_entries,
            &mut local_git_repos,
            &mut local_dotfiles,
            &mut local_registry,
            &mut local_env,
            &mut local_systemd,
            &mut local_etc,
            &mut local_tasks,
            &mut local_hooks,
        )?;

        for (rank, scope) in matching_feature_scopes(&loaded.manifest, &final_facts) {
            collect_layer_resources(
                &manifests.repo_dir,
                Some(loaded),
                &final_facts,
                &origin,
                rank,
                &scope.packages,
                &scope.toolchains,
                &scope.directories,
                &scope.git_repos,
                &scope.dotfiles,
                &scope.os_settings,
                &scope.tasks,
                &scope.hooks,
                &mut aur_helper,
                &mut buckets,
                &mut packages,
                &mut toolchains,
                &mut directories,
                &mut path_entries,
                &mut local_git_repos,
                &mut local_dotfiles,
                &mut local_registry,
                &mut local_env,
                &mut local_systemd,
                &mut local_etc,
                &mut local_tasks,
                &mut local_hooks,
            )?;
        }

        flush_scoped_buckets(local_git_repos, &mut git_repo_candidates);
        flush_scoped_buckets(local_dotfiles, &mut dotfile_candidates);
        flush_scoped_buckets(local_registry, &mut registry_candidates);
        flush_scoped_buckets(local_env, &mut env_candidates);
        flush_scoped_buckets(local_systemd, &mut systemd_candidates);
        flush_scoped_buckets(local_etc, &mut etc_candidates);
        flush_scoped_buckets(local_tasks, &mut task_candidates);
        flush_scoped_buckets(local_hooks, &mut hook_candidates);
    }

    let machine_origin = ResourceOrigin::Machine(machine_id.to_string());
    let mut machine_git_repos: BTreeMap<String, ScopedBucket<DesiredGitRepo>> = BTreeMap::new();
    let mut machine_dotfiles: BTreeMap<String, ScopedBucket<DesiredDotfile>> = BTreeMap::new();
    let mut machine_registry: BTreeMap<String, ScopedBucket<DesiredRegistryValue>> =
        BTreeMap::new();
    let mut machine_env: BTreeMap<String, ScopedBucket<DesiredEnvVar>> = BTreeMap::new();
    let mut machine_systemd: BTreeMap<String, ScopedBucket<DesiredSystemdUnit>> = BTreeMap::new();
    let mut machine_etc: BTreeMap<String, ScopedBucket<DesiredEtcFile>> = BTreeMap::new();
    let mut machine_tasks: BTreeMap<String, ScopedBucket<DesiredTask>> = BTreeMap::new();
    let mut machine_hooks: BTreeMap<String, ScopedBucket<DesiredHook>> = BTreeMap::new();

    collect_layer_resources(
        &manifests.repo_dir,
        None,
        &final_facts,
        &machine_origin,
        0,
        &machine.packages,
        &machine.toolchains,
        &machine.directories,
        &machine.git_repos,
        &machine.dotfiles,
        &machine.os_settings,
        &machine.tasks,
        &machine.hooks,
        &mut aur_helper,
        &mut buckets,
        &mut packages,
        &mut toolchains,
        &mut directories,
        &mut path_entries,
        &mut machine_git_repos,
        &mut machine_dotfiles,
        &mut machine_registry,
        &mut machine_env,
        &mut machine_systemd,
        &mut machine_etc,
        &mut machine_tasks,
        &mut machine_hooks,
    )?;

    flush_scoped_buckets(machine_git_repos, &mut git_repo_candidates);
    flush_scoped_buckets(machine_dotfiles, &mut dotfile_candidates);
    flush_scoped_buckets(machine_registry, &mut registry_candidates);
    flush_scoped_buckets(machine_env, &mut env_candidates);
    flush_scoped_buckets(machine_systemd, &mut systemd_candidates);
    flush_scoped_buckets(machine_etc, &mut etc_candidates);
    flush_scoped_buckets(machine_tasks, &mut task_candidates);
    flush_scoped_buckets(machine_hooks, &mut hook_candidates);

    let aur_helper = aur_helper.unwrap_or_else(|| "paru".to_string());
    if aur_helper != "paru" && aur_helper != "yay" {
        return Err(CoreError::Provider {
            provider: "aur".to_string(),
            resource_id: "aur_helper".to_string(),
            message: format!("unsupported aur_helper '{aur_helper}'; expected 'paru' or 'yay'"),
        });
    }

    // 3. Enforce single-override collision rules for all unique Resources.
    let mut all_resources: Vec<DesiredResource> = Vec::new();
    for b in buckets.into_values() {
        all_resources.push(DesiredResource::ScoopBucket(b));
    }
    for p in packages.into_values() {
        all_resources.push(DesiredResource::Package(p));
    }
    for t in toolchains.into_values() {
        all_resources.push(DesiredResource::Toolchain(t));
    }
    for d in directories.into_values() {
        all_resources.push(DesiredResource::Directory(d));
    }
    for (target, candidates) in git_repo_candidates {
        let winner = resolve_collision(
            machine_id,
            &format!("git-repo:{target}"),
            candidates,
            |c| &c.origin,
            |c| c.override_existing,
        )?;
        all_resources.push(DesiredResource::GitRepo(winner));
    }
    for (target, candidates) in dotfile_candidates {
        let winner = resolve_collision(
            machine_id,
            &format!("dotfile:{target}"),
            candidates,
            |c| &c.origin,
            |c| c.override_existing,
        )?;
        all_resources.push(DesiredResource::Dotfile(winner));
    }
    for (key, candidates) in registry_candidates {
        let winner = resolve_collision(
            machine_id,
            &format!("os-registry:{key}"),
            candidates,
            |c| &c.origin,
            |c| c.override_existing,
        )?;
        all_resources.push(DesiredResource::RegistryValue(winner));
    }
    for (key, candidates) in env_candidates {
        let winner = resolve_collision(
            machine_id,
            &format!("os-env:{key}"),
            candidates,
            |c| &c.origin,
            |c| c.override_existing,
        )?;
        all_resources.push(DesiredResource::EnvVar(winner));
    }
    for p in path_entries.into_values() {
        all_resources.push(DesiredResource::PathEntry(p));
    }
    for (key, candidates) in systemd_candidates {
        let winner = resolve_collision(
            machine_id,
            &format!("systemd:{key}"),
            candidates,
            |c| &c.origin,
            |c| c.override_existing,
        )?;
        all_resources.push(DesiredResource::Systemd(winner));
    }
    for (target, candidates) in etc_candidates {
        let winner = resolve_collision(
            machine_id,
            &format!("etc-file:{target}"),
            candidates,
            |c| &c.origin,
            |c| c.override_existing,
        )?;
        all_resources.push(DesiredResource::EtcFile(winner));
    }
    for (name, candidates) in task_candidates {
        let winner = resolve_collision(
            machine_id,
            &format!("task:{name}"),
            candidates,
            |c| &c.origin,
            |c| c.override_existing,
        )?;
        all_resources.push(DesiredResource::Task(winner));
    }

    let mut resolved_hooks: Vec<DesiredHook> = Vec::new();
    for (name, candidates) in hook_candidates {
        let winner = resolve_collision(
            machine_id,
            &format!("hook:{name}"),
            candidates,
            |c| &c.origin,
            |c| c.override_existing,
        )?;
        resolved_hooks.push(winner);
    }

    // 4. Apply `exclude` list across resources and hooks, recording dangling entries.
    let mut exclude_map: BTreeMap<ResourceId, String> = BTreeMap::new();
    for raw in &machine.exclude {
        let parsed = ResourceId::parse(raw)?;
        exclude_map.insert(parsed, raw.clone());
    }

    let mut matched_excludes: BTreeSet<ResourceId> = BTreeSet::new();
    let mut resources: Vec<DesiredResource> = Vec::new();
    for res in all_resources {
        let id = res.resource_id();
        if exclude_map.contains_key(&id) {
            matched_excludes.insert(id);
            continue;
        }
        resources.push(res);
    }

    let mut hooks: Vec<DesiredHook> = Vec::new();
    for hook in resolved_hooks {
        let id = hook.resource_id();
        if exclude_map.contains_key(&id) {
            matched_excludes.insert(id);
            continue;
        }
        hooks.push(hook);
    }

    let mut dangling_excludes = Vec::new();
    for (norm_id, raw_entry) in exclude_map {
        if !matched_excludes.contains(&norm_id) {
            dangling_excludes.push(DanglingExclude {
                machine_id: machine_id.to_string(),
                raw_entry,
                normalized_id: norm_id.to_string(),
            });
        }
    }

    // Deterministic execution order.
    resources.sort_by(|a, b| {
        a.phase()
            .cmp(&b.phase())
            .then_with(|| a.sub_order().cmp(&b.sub_order()))
            .then_with(|| a.resource_id().cmp(&b.resource_id()))
    });
    hooks.sort_by(|a, b| a.name.cmp(&b.name));

    Ok(ResolvedMachine {
        machine_id: machine_id.to_string(),
        repo_dir: manifests.repo_dir.clone(),
        facts: final_facts,
        active_features: ordered_features,
        aur_helper,
        vars,
        secrets_config,
        resources,
        hooks,
        dangling_excludes,
    })
}

#[allow(clippy::too_many_arguments)]
fn collect_layer_resources(
    repo_dir: &Path,
    feature: Option<&LoadedFeature>,
    facts: &MachineFacts,
    origin: &ResourceOrigin,
    rank: u8,
    packages_cfg: &PackagesConfig,
    toolchains_cfg: &ToolchainsConfig,
    directories_cfg: &[DirectoryEntry],
    git_repos_cfg: &[GitRepoEntry],
    dotfiles_cfg: &[DotfileEntry],
    os_settings_cfg: &OsSettingsConfig,
    tasks_cfg: &[TaskEntry],
    hooks_cfg: &[HookEntry],
    aur_helper: &mut Option<String>,
    buckets: &mut BTreeMap<String, DesiredScoopBucket>,
    packages: &mut BTreeMap<(PackageProviderKind, String), DesiredPackage>,
    toolchains: &mut BTreeMap<(ToolchainProviderKind, String), DesiredToolchainItem>,
    directories: &mut BTreeMap<String, DesiredDirectory>,
    path_entries: &mut BTreeMap<String, DesiredPathEntry>,
    git_repo_candidates: &mut BTreeMap<String, ScopedBucket<DesiredGitRepo>>,
    dotfile_candidates: &mut BTreeMap<String, ScopedBucket<DesiredDotfile>>,
    registry_candidates: &mut BTreeMap<String, ScopedBucket<DesiredRegistryValue>>,
    env_candidates: &mut BTreeMap<String, ScopedBucket<DesiredEnvVar>>,
    systemd_candidates: &mut BTreeMap<String, ScopedBucket<DesiredSystemdUnit>>,
    etc_candidates: &mut BTreeMap<String, ScopedBucket<DesiredEtcFile>>,
    task_candidates: &mut BTreeMap<String, ScopedBucket<DesiredTask>>,
    hook_candidates: &mut BTreeMap<String, ScopedBucket<DesiredHook>>,
) -> Result<()> {
    collect_packages(packages_cfg, origin, facts, aur_helper, buckets, packages);
    collect_toolchains(toolchains_cfg, origin, toolchains);
    collect_directories(directories_cfg, origin, directories)?;
    for repo in git_repos_cfg {
        let cand = build_git_repo_candidate(repo, origin.clone())?;
        push_scoped_candidate(
            git_repo_candidates,
            cand.target_normalized.clone(),
            rank,
            cand,
        );
    }
    for df in dotfiles_cfg {
        let cand = build_dotfile_candidate(repo_dir, feature, df, origin.clone())?;
        push_scoped_candidate(
            dotfile_candidates,
            cand.target_normalized.clone(),
            rank,
            cand,
        );
    }
    collect_os_settings(
        repo_dir,
        feature,
        facts,
        rank,
        os_settings_cfg,
        origin,
        registry_candidates,
        env_candidates,
        path_entries,
        systemd_candidates,
        etc_candidates,
    )?;
    for task in tasks_cfg {
        let cand = build_task_candidate(task, origin.clone());
        push_scoped_candidate(task_candidates, cand.name.clone(), rank, cand);
    }
    for hook in hooks_cfg {
        let cand = build_hook_candidate(hook, origin.clone());
        push_scoped_candidate(hook_candidates, cand.name.clone(), rank, cand);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn visit_feature(
    name: &str,
    from: &str,
    require_compatible: bool,
    machine_id: &str,
    features: &BTreeMap<String, LoadedFeature>,
    facts: &MachineFacts,
    visiting: &mut BTreeSet<String>,
    visited: &mut BTreeSet<String>,
    stack: &mut Vec<String>,
    out: &mut Vec<String>,
) -> Result<()> {
    if visited.contains(name) {
        return Ok(());
    }
    if visiting.contains(name) {
        let start = stack.iter().position(|s| s == name).unwrap_or(0);
        let mut cycle_nodes: Vec<&str> = stack[start..].iter().map(String::as_str).collect();
        cycle_nodes.push(name);
        return Err(CoreError::FeatureCycle {
            cycle: cycle_nodes.join(" -> "),
        });
    }
    let loaded = features
        .get(name)
        .ok_or_else(|| CoreError::MissingFeature {
            feature: name.to_string(),
            from: from.to_string(),
        })?;

    if !loaded.manifest.matches_facts(facts) {
        if require_compatible {
            return Err(CoreError::IncompatiblePlatform {
                machine_id: machine_id.to_string(),
                detail: format!(
                    "feature '{name}' is not compatible with {}/{}/{}",
                    facts.os, facts.distro, facts.arch
                ),
            });
        }
        return Ok(());
    }

    visiting.insert(name.to_string());
    stack.push(name.to_string());

    for child in &loaded.manifest.include {
        visit_feature(
            child,
            &format!("feature '{name}'"),
            false,
            machine_id,
            features,
            facts,
            visiting,
            visited,
            stack,
            out,
        )?;
    }
    for (_, scope) in matching_feature_scopes(&loaded.manifest, facts) {
        for child in &scope.include {
            visit_feature(
                child,
                &format!("feature '{name}'"),
                false,
                machine_id,
                features,
                facts,
                visiting,
                visited,
                stack,
                out,
            )?;
        }
    }

    stack.pop();
    visiting.remove(name);
    visited.insert(name.to_string());
    out.push(name.to_string());
    Ok(())
}

fn collect_packages(
    cfg: &PackagesConfig,
    origin: &ResourceOrigin,
    facts: &MachineFacts,
    aur_helper: &mut Option<String>,
    buckets: &mut BTreeMap<String, DesiredScoopBucket>,
    packages: &mut BTreeMap<(PackageProviderKind, String), DesiredPackage>,
) {
    if facts.is_arch_family() {
        if let Some(h) = &cfg.aur_helper {
            *aur_helper = Some(h.clone());
        }
        for entry in &cfg.pacman {
            insert_package(packages, PackageProviderKind::Pacman, entry, origin);
        }
        for entry in &cfg.aur {
            insert_package(packages, PackageProviderKind::Aur, entry, origin);
        }
    }
    if facts.os == "windows" {
        for entry in &cfg.scoop_buckets {
            insert_bucket(buckets, entry, origin);
        }
        for entry in &cfg.winget {
            insert_package(packages, PackageProviderKind::Winget, entry, origin);
        }
        for entry in &cfg.scoop {
            insert_package(packages, PackageProviderKind::Scoop, entry, origin);
        }
        for entry in &cfg.choco {
            insert_package(packages, PackageProviderKind::Choco, entry, origin);
        }
    }
    if facts.is_debian_family() {
        for entry in &cfg.apt {
            insert_package(packages, PackageProviderKind::Apt, entry, origin);
        }
    }
    if facts.is_fedora_family() {
        for entry in &cfg.dnf {
            insert_package(packages, PackageProviderKind::Dnf, entry, origin);
        }
    }
    if facts.os == "linux" {
        for entry in &cfg.flatpak {
            insert_package(packages, PackageProviderKind::Flatpak, entry, origin);
        }
    }
    if facts.os == "macos" {
        for entry in &cfg.brew {
            insert_package(packages, PackageProviderKind::Brew, entry, origin);
        }
    }
}

fn insert_bucket(
    buckets: &mut BTreeMap<String, DesiredScoopBucket>,
    entry: &ScoopBucketEntry,
    origin: &ResourceOrigin,
) {
    let key = entry.name().to_string();
    let slot = buckets
        .entry(key.clone())
        .or_insert_with(|| DesiredScoopBucket {
            name: key,
            url: entry.url().map(str::to_string),
            origins: Vec::new(),
        });
    if slot.url.is_none()
        && let Some(url) = entry.url()
    {
        slot.url = Some(url.to_string());
    }
    if !slot.origins.contains(origin) {
        slot.origins.push(origin.clone());
    }
}

fn insert_package(
    packages: &mut BTreeMap<(PackageProviderKind, String), DesiredPackage>,
    provider: PackageProviderKind,
    entry: &PackageEntry,
    origin: &ResourceOrigin,
) {
    let key = (provider, entry.id().to_string());
    let slot = packages.entry(key).or_insert_with(|| DesiredPackage {
        provider,
        id: entry.id().to_string(),
        interactive: entry.interactive(),
        origins: Vec::new(),
    });
    slot.interactive = slot.interactive || entry.interactive();
    if !slot.origins.contains(origin) {
        slot.origins.push(origin.clone());
    }
}

fn collect_toolchains(
    cfg: &ToolchainsConfig,
    origin: &ResourceOrigin,
    out: &mut BTreeMap<(ToolchainProviderKind, String), DesiredToolchainItem>,
) {
    for id in &cfg.mise {
        insert_toolchain(out, ToolchainProviderKind::Mise, id, None, origin);
    }
    for id in &cfg.rustup_toolchains {
        insert_toolchain(
            out,
            ToolchainProviderKind::RustupToolchain,
            id,
            None,
            origin,
        );
    }
    for entry in &cfg.rustup_components {
        insert_rustup_entry(out, ToolchainProviderKind::RustupComponent, entry, origin);
    }
    for entry in &cfg.rustup_targets {
        insert_rustup_entry(out, ToolchainProviderKind::RustupTarget, entry, origin);
    }
    for id in &cfg.cargo {
        insert_toolchain(out, ToolchainProviderKind::Cargo, id, None, origin);
    }
    for id in &cfg.uv {
        insert_toolchain(out, ToolchainProviderKind::Uv, id, None, origin);
    }
    for id in &cfg.npm {
        insert_toolchain(out, ToolchainProviderKind::Npm, id, None, origin);
    }
    for id in &cfg.pnpm {
        insert_toolchain(out, ToolchainProviderKind::Pnpm, id, None, origin);
    }
    for id in &cfg.vscode {
        insert_toolchain(out, ToolchainProviderKind::Vscode, id, None, origin);
    }
    for id in &cfg.vscodium {
        insert_toolchain(out, ToolchainProviderKind::Vscodium, id, None, origin);
    }
    for id in &cfg.cursor {
        insert_toolchain(out, ToolchainProviderKind::Cursor, id, None, origin);
    }
}

fn insert_rustup_entry(
    out: &mut BTreeMap<(ToolchainProviderKind, String), DesiredToolchainItem>,
    provider: ToolchainProviderKind,
    entry: &RustupEntry,
    origin: &ResourceOrigin,
) {
    insert_toolchain(out, provider, entry.name(), entry.toolchain(), origin);
}

fn insert_toolchain(
    out: &mut BTreeMap<(ToolchainProviderKind, String), DesiredToolchainItem>,
    provider: ToolchainProviderKind,
    id: &str,
    toolchain: Option<&str>,
    origin: &ResourceOrigin,
) {
    let id_trimmed = id.trim();
    let tc_owned = toolchain
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let key_id = match &tc_owned {
        Some(tc) => format!("{tc}:{id_trimmed}"),
        None => id_trimmed.to_string(),
    };
    let slot = out
        .entry((provider, key_id))
        .or_insert_with(|| DesiredToolchainItem {
            provider,
            id: id_trimmed.to_string(),
            toolchain: tc_owned,
            origins: Vec::new(),
        });
    if !slot.origins.contains(origin) {
        slot.origins.push(origin.clone());
    }
}

fn collect_directories(
    entries: &[DirectoryEntry],
    origin: &ResourceOrigin,
    out: &mut BTreeMap<String, DesiredDirectory>,
) -> Result<()> {
    for entry in entries {
        let norm = normalize_target_path(&entry.path)?;
        let slot = out.entry(norm.clone()).or_insert_with(|| DesiredDirectory {
            path_normalized: norm,
            mode: entry.mode.clone(),
            origins: Vec::new(),
        });
        if slot.mode.is_none() && entry.mode.is_some() {
            slot.mode = entry.mode.clone();
        }
        if !slot.origins.contains(origin) {
            slot.origins.push(origin.clone());
        }
    }
    Ok(())
}

fn build_git_repo_candidate(
    entry: &GitRepoEntry,
    origin: ResourceOrigin,
) -> Result<DesiredGitRepo> {
    let target_normalized = normalize_target_path(&entry.target)?;
    Ok(DesiredGitRepo {
        url: entry.url.trim().to_string(),
        target_normalized,
        branch: entry
            .branch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        update: entry.update,
        override_existing: entry.override_existing,
        origin,
    })
}

fn build_dotfile_candidate(
    repo_dir: &Path,
    feature: Option<&LoadedFeature>,
    entry: &DotfileEntry,
    origin: ResourceOrigin,
) -> Result<DesiredDotfile> {
    let source_rel = validate_relative_source_path(&entry.source)?;
    let target_normalized = normalize_target_path(&entry.target)?;
    let encrypted = entry
        .encrypted
        .unwrap_or_else(|| source_rel.ends_with(".age"));
    let is_template = entry
        .template
        .unwrap_or_else(|| source_rel.ends_with(".tmpl") || source_rel.ends_with(".tmpl.age"));

    if entry.mode == DotfileMode::Symlink && (is_template || encrypted) {
        return Err(CoreError::InvalidPath {
            path: entry.source.clone(),
            reason:
                "mode = \"symlink\" is only allowed for static, non-templated, unencrypted dotfiles"
                    .to_string(),
        });
    }

    let source_path = resolve_source_path(repo_dir, feature, &source_rel);

    Ok(DesiredDotfile {
        source_rel,
        source_path,
        target_normalized,
        mode: entry.mode,
        is_template,
        encrypted,
        age_identity: entry.age_identity.clone(),
        override_existing: entry.override_existing,
        executable: entry.executable,
        origin,
    })
}

#[allow(clippy::too_many_arguments)]
fn collect_os_settings(
    repo_dir: &Path,
    feature: Option<&LoadedFeature>,
    facts: &MachineFacts,
    rank: u8,
    cfg: &OsSettingsConfig,
    origin: &ResourceOrigin,
    registry_out: &mut BTreeMap<String, ScopedBucket<DesiredRegistryValue>>,
    env_out: &mut BTreeMap<String, ScopedBucket<DesiredEnvVar>>,
    path_out: &mut BTreeMap<String, DesiredPathEntry>,
    systemd_out: &mut BTreeMap<String, ScopedBucket<DesiredSystemdUnit>>,
    etc_out: &mut BTreeMap<String, ScopedBucket<DesiredEtcFile>>,
) -> Result<()> {
    if facts.os == "windows" {
        for reg in &cfg.registry {
            let cand = build_registry_candidate(reg, origin.clone())?;
            let key = cand.canonical_item_id().to_ascii_lowercase();
            push_scoped_candidate(registry_out, key, rank, cand);
        }
    }
    for env in &cfg.env {
        let cand = build_env_candidate(env, origin.clone());
        let key = if facts.os == "windows" {
            cand.canonical_item_id().to_ascii_lowercase()
        } else {
            cand.canonical_item_id()
        };
        push_scoped_candidate(env_out, key, rank, cand);
    }
    for p in &cfg.path {
        let cand = build_path_candidate(p, &facts.os, origin);
        let key = if facts.os == "windows" {
            cand.canonical_item_id().to_ascii_lowercase()
        } else {
            cand.canonical_item_id()
        };
        let slot = path_out.entry(key).or_insert(cand);
        if !slot.origins.contains(origin) {
            slot.origins.push(origin.clone());
        }
    }
    if facts.os == "linux" {
        for svc in &cfg.systemd {
            let cand = build_systemd_candidate(svc, origin.clone());
            push_scoped_candidate(systemd_out, cand.canonical_item_id(), rank, cand);
        }
        for f in &cfg.etc_files {
            let cand = build_etc_file_candidate(repo_dir, feature, f, origin.clone())?;
            push_scoped_candidate(etc_out, cand.target_normalized.clone(), rank, cand);
        }
    }
    Ok(())
}

fn build_registry_candidate(
    entry: &RegistryEntry,
    origin: ResourceOrigin,
) -> Result<DesiredRegistryValue> {
    let (hive, subkey, key_normalized) = normalize_registry_key(&entry.key)?;
    let name = if entry.name.trim().is_empty() {
        "@".to_string()
    } else {
        entry.name.trim().to_string()
    };
    let value_json = serde_json::to_value(&entry.value)?;
    Ok(DesiredRegistryValue {
        hive,
        subkey,
        key_normalized,
        name,
        value_type: entry.value_type,
        value_json,
        override_existing: entry.override_existing,
        origin,
    })
}

fn build_env_candidate(entry: &EnvVarEntry, origin: ResourceOrigin) -> DesiredEnvVar {
    DesiredEnvVar {
        name: entry.name.trim().to_string(),
        value: entry.value.clone(),
        scope: entry.scope.canonical_env(),
        override_existing: entry.override_existing,
        origin,
    }
}

fn build_path_candidate(
    entry: &PathEntry,
    target_os: &str,
    origin: &ResourceOrigin,
) -> DesiredPathEntry {
    let raw = entry.entry.trim();
    let mut normalized = raw.replace('\\', "/");
    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    if target_os == "windows" {
        normalized = normalized.to_ascii_lowercase();
    }
    DesiredPathEntry {
        entry: raw.to_string(),
        entry_normalized: normalized,
        scope: entry.scope.canonical_env(),
        origins: vec![origin.clone()],
    }
}

fn build_systemd_candidate(entry: &SystemdEntry, origin: ResourceOrigin) -> DesiredSystemdUnit {
    DesiredSystemdUnit {
        unit: entry.unit.trim().to_string(),
        scope: entry.scope.canonical_systemd(),
        enabled: entry.enabled,
        active: entry.active,
        override_existing: entry.override_existing,
        origin,
    }
}

fn build_etc_file_candidate(
    repo_dir: &Path,
    feature: Option<&LoadedFeature>,
    entry: &EtcFileEntry,
    origin: ResourceOrigin,
) -> Result<DesiredEtcFile> {
    let source_rel = validate_relative_source_path(&entry.source)?;
    let target_normalized = normalize_target_path(&entry.target)?;
    if !target_normalized.starts_with("/etc/") {
        return Err(CoreError::InvalidPath {
            path: entry.target.clone(),
            reason: "/etc file target must start with '/etc/'".to_string(),
        });
    }
    let encrypted = entry
        .encrypted
        .unwrap_or_else(|| source_rel.ends_with(".age"));
    let is_template = entry
        .template
        .unwrap_or_else(|| source_rel.ends_with(".tmpl") || source_rel.ends_with(".tmpl.age"));
    let source_path = resolve_source_path(repo_dir, feature, &source_rel);
    Ok(DesiredEtcFile {
        source_rel,
        source_path,
        target_normalized,
        mode: entry.mode.clone(),
        is_template,
        encrypted,
        age_identity: entry.age_identity.clone(),
        override_existing: entry.override_existing,
        origin,
    })
}

fn build_task_candidate(entry: &TaskEntry, origin: ResourceOrigin) -> DesiredTask {
    DesiredTask {
        name: entry.name.trim().to_string(),
        check: entry.check.clone(),
        apply: entry.apply.clone(),
        remove: entry.remove.clone(),
        elevated: entry.elevated,
        shell: entry.shell.clone(),
        override_existing: entry.override_existing,
        origin,
    }
}

fn build_hook_candidate(entry: &HookEntry, origin: ResourceOrigin) -> DesiredHook {
    DesiredHook {
        name: entry.name.trim().to_string(),
        watch: entry.watch.clone(),
        command: entry.command.clone(),
        elevated: entry.elevated,
        shell: entry.shell.clone(),
        override_existing: entry.override_existing,
        origin,
    }
}

fn resolve_source_path(
    repo_dir: &Path,
    feature: Option<&LoadedFeature>,
    source_rel: &str,
) -> PathBuf {
    let shared_path = join_rel(repo_dir.join("files"), source_rel);
    if let Some(feat) = feature
        && feat.layout == FeatureLayout::Directory
    {
        let colocated = join_rel(
            repo_dir.join("features").join(&feat.name).join("files"),
            source_rel,
        );
        if colocated.exists() || !shared_path.exists() {
            return colocated;
        }
    }
    shared_path
}

fn join_rel(base: PathBuf, rel: &str) -> PathBuf {
    let mut out = base;
    for seg in rel.split('/') {
        out.push(seg);
    }
    out
}

fn resolve_collision<T, FO, FV>(
    machine_id: &str,
    resource_id: &str,
    mut candidates: Vec<T>,
    origin_of: FO,
    is_override: FV,
) -> Result<T>
where
    T: Clone,
    FO: Fn(&T) -> &ResourceOrigin,
    FV: Fn(&T) -> bool,
{
    if candidates.len() == 1 {
        return Ok(candidates.remove(0));
    }

    let machine_defs: Vec<T> = candidates
        .iter()
        .filter(|c| origin_of(c).is_machine())
        .cloned()
        .collect();

    // Machine-level definitions always beat Feature-level definitions.
    let pool = if !machine_defs.is_empty() {
        machine_defs
    } else {
        candidates
    };

    if pool.len() == 1 {
        return Ok(pool.into_iter().next().unwrap());
    }

    let overrides: Vec<usize> = pool
        .iter()
        .enumerate()
        .filter(|(_, c)| is_override(c))
        .map(|(i, _)| i)
        .collect();

    if overrides.len() == 1 {
        return Ok(pool.into_iter().nth(overrides[0]).unwrap());
    }

    let origins = pool
        .iter()
        .map(|c| origin_of(c).to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let detail = if overrides.is_empty() {
        format!("declared multiple times ({origins}) with no `override = true`")
    } else {
        format!(
            "declared multiple times ({origins}) with {} definitions setting `override = true` (expected exactly 1)",
            overrides.len()
        )
    };
    Err(CoreError::ResourceCollision {
        machine_id: machine_id.to_string(),
        resource_id: resource_id.to_string(),
        detail,
    })
}
