use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::manifest::{
    DotfileEntry, DotfileMode, LocalOverrides, MachineManifest, PackageEntry, PackagesConfig,
    ProfileManifest, ScoopBucketEntry,
};
use crate::model::{
    DesiredDotfile, DesiredPackage, DesiredResource, DesiredScoopBucket, MachineFacts,
    PackageProviderKind, ResourceId, ResourceOrigin, normalize_target_path,
    validate_relative_source_path,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DanglingExclude {
    pub machine_id: String,
    pub raw_entry: String,
    pub normalized_id: String,
}

/// All parsed manifests loaded from a Config Repository.
#[derive(Debug, Clone)]
pub struct RepoManifests {
    pub repo_dir: PathBuf,
    pub machines: BTreeMap<String, (PathBuf, MachineManifest)>,
    pub profiles: BTreeMap<String, (PathBuf, ProfileManifest)>,
}

/// Fully resolved declarative configuration for a single Machine.
#[derive(Debug, Clone)]
pub struct ResolvedMachine {
    pub machine_id: String,
    pub repo_dir: PathBuf,
    pub facts: MachineFacts,
    pub active_profiles: Vec<String>,
    pub aur_helper: String,
    pub vars: BTreeMap<String, toml::Value>,
    pub resources: Vec<DesiredResource>,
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

pub fn load_profile_manifest(path: &Path) -> Result<ProfileManifest> {
    let raw = std::fs::read_to_string(path).map_err(|e| CoreError::io(path, e))?;
    toml::from_str(&raw).map_err(|e| CoreError::TomlParse {
        path: path.to_path_buf(),
        source: Box::new(e),
    })
}

/// Load optional untracked local-only variable overrides from `local.toml` outside the Config Repo.
pub fn load_local_vars(path: &Path) -> Result<BTreeMap<String, toml::Value>> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let raw = std::fs::read_to_string(path).map_err(|e| CoreError::io(path, e))?;
    let parsed: LocalOverrides = toml::from_str(&raw).map_err(|e| CoreError::TomlParse {
        path: path.to_path_buf(),
        source: Box::new(e),
    })?;
    Ok(parsed.vars)
}

/// Load all `machines/*.toml` and `profiles/*/profile.toml` manifests from `repo_dir`.
pub fn load_repo_manifests(repo_dir: &Path) -> Result<RepoManifests> {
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

    let mut profiles = BTreeMap::new();
    let profiles_dir = repo_dir.join("profiles");
    if profiles_dir.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(&profiles_dir)
            .map_err(|e| CoreError::io(&profiles_dir, e))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| CoreError::io(&profiles_dir, e))?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let manifest_path = dir.join("profile.toml");
            if !manifest_path.is_file() {
                continue;
            }
            let name = entry
                .file_name()
                .to_str()
                .ok_or_else(|| CoreError::InvalidPath {
                    path: dir.display().to_string(),
                    reason: "profile directory name must be valid UTF-8".to_string(),
                })?
                .to_string();
            let manifest = load_profile_manifest(&manifest_path)?;
            profiles.insert(name, (manifest_path, manifest));
        }
    }

    Ok(RepoManifests {
        repo_dir: repo_dir.to_path_buf(),
        machines,
        profiles,
    })
}

/// Verify that all profile `include` references exist and form an acyclic DAG.
pub fn check_profile_graph(profiles: &BTreeMap<String, (PathBuf, ProfileManifest)>) -> Result<()> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Visit {
        Visiting,
        Done,
    }

    fn dfs(
        name: &str,
        profiles: &BTreeMap<String, (PathBuf, ProfileManifest)>,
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
                    Err(CoreError::ProfileCycle {
                        cycle: cycle_nodes.join(" -> "),
                    })
                }
            };
        }
        let (_, manifest) = profiles
            .get(name)
            .ok_or_else(|| CoreError::MissingProfile {
                profile: name.to_string(),
                from: stack
                    .last()
                    .cloned()
                    .unwrap_or_else(|| "<root>".to_string()),
            })?;
        state.insert(name.to_string(), Visit::Visiting);
        stack.push(name.to_string());
        for child in &manifest.include {
            if !profiles.contains_key(child) {
                return Err(CoreError::MissingProfile {
                    profile: child.clone(),
                    from: format!("profile '{name}'"),
                });
            }
            dfs(child, profiles, state, stack)?;
        }
        stack.pop();
        state.insert(name.to_string(), Visit::Done);
        Ok(())
    }

    let mut state = BTreeMap::new();
    let mut stack = Vec::new();
    for name in profiles.keys() {
        dfs(name, profiles, &mut state, &mut stack)?;
    }
    Ok(())
}

/// Resolve a single Machine from disk using live host facts (or custom `facts`) and optional local vars.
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
        let mut f = MachineFacts::detect(machine_id, machine.profiles.clone());
        if let Some(os) = &machine.os {
            f.os = crate::model::normalize_os(os);
        }
        if let Some(distro) = &machine.distro {
            f.distro = distro.to_ascii_lowercase();
        }
        if let Some(arch) = &machine.arch {
            f.arch = arch.clone();
        }
        f
    });
    resolve_machine(&manifests, machine_id, &facts, local_vars)
}

/// Resolve a single Machine manifest against loaded profiles, facts, and local overrides.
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

    // Build topological order of active profiles matching platform `[when]` conditions.
    let mut ordered_profiles: Vec<String> = Vec::new();
    let mut visiting = BTreeSet::new();
    let mut visited = BTreeSet::new();
    let mut stack = Vec::new();

    for top in &machine.profiles {
        visit_profile(
            top,
            &format!("machine '{machine_id}'"),
            &manifests.profiles,
            facts,
            &mut visiting,
            &mut visited,
            &mut stack,
            &mut ordered_profiles,
        )?;
    }

    // 1. Variable layering: built-in Machine facts -> Profile defaults -> Machine overrides -> local untracked overrides.
    let mut final_facts = facts.clone();
    final_facts.profiles = ordered_profiles.clone();
    let mut vars = final_facts.to_vars_map();
    for pname in &ordered_profiles {
        let (_, pmanifest) = &manifests.profiles[pname];
        for (k, v) in &pmanifest.vars {
            vars.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in &machine.vars {
        vars.insert(k.clone(), v.clone());
    }
    for (k, v) in local_vars {
        vars.insert(k.clone(), v.clone());
    }

    // 2. Collect packages, scoop buckets, and aur_helper.
    let mut aur_helper: Option<String> = None;
    let mut buckets: BTreeMap<String, DesiredScoopBucket> = BTreeMap::new();
    let mut packages: BTreeMap<(PackageProviderKind, String), DesiredPackage> = BTreeMap::new();
    let mut dotfile_candidates: BTreeMap<String, Vec<DesiredDotfile>> = BTreeMap::new();

    for pname in &ordered_profiles {
        let (_, pmanifest) = &manifests.profiles[pname];
        let origin = ResourceOrigin::Profile(pname.clone());
        collect_packages(
            &pmanifest.packages,
            &origin,
            &mut aur_helper,
            &mut buckets,
            &mut packages,
        );
        for df in &pmanifest.dotfiles {
            let candidate =
                build_dotfile_candidate(&manifests.repo_dir, Some(pname), df, origin.clone())?;
            dotfile_candidates
                .entry(candidate.target_normalized.clone())
                .or_default()
                .push(candidate);
        }
    }

    let machine_origin = ResourceOrigin::Machine(machine_id.to_string());
    if let Some(h) = &machine.packages.aur_helper {
        aur_helper = Some(h.clone());
    }
    collect_packages(
        &machine.packages,
        &machine_origin,
        &mut aur_helper,
        &mut buckets,
        &mut packages,
    );
    for df in &machine.dotfiles {
        let candidate =
            build_dotfile_candidate(&manifests.repo_dir, None, df, machine_origin.clone())?;
        dotfile_candidates
            .entry(candidate.target_normalized.clone())
            .or_default()
            .push(candidate);
    }

    let aur_helper = aur_helper.unwrap_or_else(|| "paru".to_string());
    if aur_helper != "paru" && aur_helper != "yay" {
        return Err(CoreError::Provider {
            provider: "aur".to_string(),
            resource_id: "aur_helper".to_string(),
            message: format!("unsupported aur_helper '{aur_helper}'; expected 'paru' or 'yay'"),
        });
    }

    // 3. Enforce single-override collision rules for unique Resources (dotfiles).
    let mut resolved_dotfiles: Vec<DesiredDotfile> = Vec::new();
    for (target, candidates) in dotfile_candidates {
        let winner = resolve_dotfile_collision(machine_id, &target, candidates)?;
        resolved_dotfiles.push(winner);
    }

    // Assemble desired resources before applying `exclude`.
    let mut all_resources: Vec<DesiredResource> = Vec::new();
    for b in buckets.into_values() {
        all_resources.push(DesiredResource::ScoopBucket(b));
    }
    for p in packages.into_values() {
        all_resources.push(DesiredResource::Package(p));
    }
    for d in resolved_dotfiles {
        all_resources.push(DesiredResource::Dotfile(d));
    }

    // 4. Apply `exclude` list and record dangling entries.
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

    Ok(ResolvedMachine {
        machine_id: machine_id.to_string(),
        repo_dir: manifests.repo_dir.clone(),
        facts: final_facts,
        active_profiles: ordered_profiles,
        aur_helper,
        vars,
        resources,
        dangling_excludes,
    })
}

#[allow(clippy::too_many_arguments)]
fn visit_profile(
    name: &str,
    from: &str,
    profiles: &BTreeMap<String, (PathBuf, ProfileManifest)>,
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
        return Err(CoreError::ProfileCycle {
            cycle: cycle_nodes.join(" -> "),
        });
    }
    let (_, manifest) = profiles
        .get(name)
        .ok_or_else(|| CoreError::MissingProfile {
            profile: name.to_string(),
            from: from.to_string(),
        })?;

    if let Some(cond) = &manifest.when
        && !cond.matches(&facts.os, &facts.distro, &facts.arch)
    {
        return Ok(());
    }

    visiting.insert(name.to_string());
    stack.push(name.to_string());
    for child in &manifest.include {
        visit_profile(
            child,
            &format!("profile '{name}'"),
            profiles,
            facts,
            visiting,
            visited,
            stack,
            out,
        )?;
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
    aur_helper: &mut Option<String>,
    buckets: &mut BTreeMap<String, DesiredScoopBucket>,
    packages: &mut BTreeMap<(PackageProviderKind, String), DesiredPackage>,
) {
    if let Some(h) = &cfg.aur_helper {
        *aur_helper = Some(h.clone());
    }
    for entry in &cfg.scoop_buckets {
        insert_bucket(buckets, entry, origin);
    }
    for entry in &cfg.pacman {
        insert_package(packages, PackageProviderKind::Pacman, entry, origin);
    }
    for entry in &cfg.aur {
        insert_package(packages, PackageProviderKind::Aur, entry, origin);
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

fn build_dotfile_candidate(
    repo_dir: &Path,
    profile_name: Option<&str>,
    entry: &DotfileEntry,
    origin: ResourceOrigin,
) -> Result<DesiredDotfile> {
    let source_rel = validate_relative_source_path(&entry.source)?;
    let target_normalized = normalize_target_path(&entry.target)?;
    let is_template = entry
        .template
        .unwrap_or_else(|| source_rel.ends_with(".tmpl"));

    if entry.mode == DotfileMode::Symlink && is_template {
        return Err(CoreError::InvalidPath {
            path: entry.source.clone(),
            reason: "mode = \"symlink\" is only allowed for static, non-templated dotfiles"
                .to_string(),
        });
    }

    let shared_path = join_rel(repo_dir.join("files"), &source_rel);
    let source_path = if let Some(pname) = profile_name {
        let colocated = join_rel(
            repo_dir.join("profiles").join(pname).join("files"),
            &source_rel,
        );
        if colocated.exists() || !shared_path.exists() {
            colocated
        } else {
            shared_path
        }
    } else {
        shared_path
    };

    Ok(DesiredDotfile {
        source_rel,
        source_path,
        target_normalized,
        mode: entry.mode,
        is_template,
        override_existing: entry.override_existing,
        executable: entry.executable,
        origin,
    })
}

fn join_rel(base: PathBuf, rel: &str) -> PathBuf {
    let mut out = base;
    for seg in rel.split('/') {
        out.push(seg);
    }
    out
}

fn resolve_dotfile_collision(
    machine_id: &str,
    target: &str,
    mut candidates: Vec<DesiredDotfile>,
) -> Result<DesiredDotfile> {
    if candidates.len() == 1 {
        return Ok(candidates.remove(0));
    }

    let machine_defs: Vec<DesiredDotfile> = candidates
        .iter()
        .filter(|c| c.origin.is_machine())
        .cloned()
        .collect();

    // Machine-level definitions always beat Profile-level definitions.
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
        .filter(|(_, c)| c.override_existing)
        .map(|(i, _)| i)
        .collect();

    if overrides.len() == 1 {
        return Ok(pool.into_iter().nth(overrides[0]).unwrap());
    }

    let origins = pool
        .iter()
        .map(|c| c.origin.to_string())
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
        resource_id: format!("dotfile:{target}"),
        detail,
    })
}
