use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use dmc_core::model::{DesiredResource, ResourceId, expand_target_path, normalize_target_path};
use dmc_core::resolver::ResolvedMachine;
use dmc_providers::capture_dotfile;
use toml_edit::{Array, DocumentMut, Item, Table, value};

/// Capture a local modification, untracked file, or package (`<provider>:<pkg>`) into the State Repository.
pub fn run_capture(
    resolved: &ResolvedMachine,
    home_dir: &Path,
    target: &str,
    feature_override: Option<&str>,
) -> Result<String> {
    // 1. Package & toolchain capture (`pacman:htop`, `winget:Git.Git`, `mise:node@22`, `uv:ruff`, `vscode:ext`, etc.).
    if let Some((provider, pkg_id)) = target.split_once(':')
        && matches!(
            provider,
            "pacman"
                | "aur"
                | "winget"
                | "scoop"
                | "choco"
                | "apt"
                | "dnf"
                | "flatpak"
                | "brew"
                | "scoop-bucket"
                | "mise"
                | "cargo"
                | "uv"
                | "npm"
                | "pnpm"
                | "vscode"
                | "vscodium"
                | "cursor"
        )
    {
        if pkg_id.trim().is_empty() {
            bail!("package/tool ID cannot be empty in '{target}'");
        }
        let manifest_path = target_manifest_path(resolved, feature_override)?;
        let (section, field) = match provider {
            "scoop-bucket" => ("packages", "scoop_buckets"),
            "pacman" | "aur" | "winget" | "scoop" | "choco" | "apt" | "dnf" | "flatpak"
            | "brew" => ("packages", provider),
            _ => ("toolchains", provider),
        };
        append_item_to_section(&manifest_path, section, field, pkg_id.trim())?;
        return Ok(format!(
            "captured {provider}:{pkg_id} into {} (commit/push when ready)",
            manifest_path.display()
        ));
    }

    // 2. Managed dotfile capture (accepts `~/.foo`, `.foo`, or absolute path inside home).
    let normalized = normalize_for_home(target, home_dir)?;
    let dotfile_id = ResourceId::new("dotfile", &normalized);
    if let Some(DesiredResource::Dotfile(df)) = resolved
        .resources
        .iter()
        .find(|r| r.resource_id() == dotfile_id)
    {
        let dest = capture_dotfile(home_dir, df)?;
        return Ok(format!(
            "captured {} -> {} (commit/push when ready)",
            df.target_normalized,
            dest.display()
        ));
    }

    // 3. Untracked live file capture -> copy into colocated feature `files/` (auto-migrating a flat
    //    `features/<name>.toml` into `features/<name>/feature.toml` + `files/`) or shared root `files/`
    //    for Machine-level captures, then append `[[dotfiles]]`.
    let live_path = expand_target_path(&normalized, home_dir);
    if !live_path.is_file() {
        bail!(
            "cannot capture '{target}': not a managed dotfile and '{}' does not exist",
            live_path.display()
        );
    }

    let (manifest_path, files_root, migrated_note) = if let Some(fname) = feature_override {
        ensure_directory_feature_for_dotfile(&resolved.repo_dir, fname)?
    } else {
        let machine_path = target_manifest_path(resolved, None)?;
        (machine_path, resolved.repo_dir.join("files"), None)
    };

    let is_abs_target = normalized.starts_with('/')
        || (normalized.len() >= 3
            && normalized.as_bytes()[0].is_ascii_alphabetic()
            && normalized.as_bytes()[1] == b':'
            && normalized.as_bytes()[2] == b'/');
    let raw_rel = if is_abs_target {
        Path::new(&normalized)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("captured")
            .to_string()
    } else {
        normalized.clone()
    };
    let source_rel = raw_rel.trim_start_matches('.').to_string();
    let source_rel = if source_rel.is_empty() {
        raw_rel
    } else {
        source_rel.trim_start_matches('/').to_string()
    };
    let target_display = if is_abs_target {
        normalized.clone()
    } else {
        format!("~/{normalized}")
    };
    let dest_path = files_root.join(&source_rel);
    if let Some(parent) = dest_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    std::fs::copy(&live_path, &dest_path).with_context(|| {
        format!(
            "failed to copy {} -> {}",
            live_path.display(),
            dest_path.display()
        )
    })?;
    append_dotfile_to_manifest(&manifest_path, &source_rel, &target_display)?;
    let migration_suffix = migrated_note.map(|n| format!(" ({n})")).unwrap_or_default();
    Ok(format!(
        "captured new dotfile {target_display} -> {} and registered in {}{migration_suffix} (commit/push when ready)",
        dest_path.display(),
        manifest_path.display()
    ))
}

fn normalize_for_home(target: &str, home_dir: &Path) -> Result<String> {
    let raw_path = Path::new(target);
    if raw_path.is_absolute()
        && let Ok(rel) = raw_path.strip_prefix(home_dir)
    {
        return Ok(normalize_target_path(&rel.to_string_lossy())?);
    }
    Ok(normalize_target_path(target)?)
}

fn target_manifest_path(
    resolved: &ResolvedMachine,
    feature_override: Option<&str>,
) -> Result<PathBuf> {
    if let Some(fname) = feature_override {
        let flat = resolved
            .repo_dir
            .join("features")
            .join(format!("{fname}.toml"));
        let dir_manifest = resolved
            .repo_dir
            .join("features")
            .join(fname)
            .join("feature.toml");
        if flat.is_file() && dir_manifest.is_file() {
            bail!(
                "duplicate feature '{fname}': both {} and {} exist",
                flat.display(),
                dir_manifest.display()
            );
        }
        if dir_manifest.is_file() {
            return Ok(dir_manifest);
        }
        if flat.is_file() {
            return Ok(flat);
        }
        bail!(
            "feature manifest does not exist for '{fname}' (expected {} or {})",
            flat.display(),
            dir_manifest.display()
        );
    }

    let path = resolved
        .repo_dir
        .join("machines")
        .join(format!("{}.toml", resolved.machine_id));
    if !path.is_file() {
        bail!("manifest does not exist: {}", path.display());
    }
    Ok(path)
}

/// Ensure feature `<fname>` is a directory feature (`features/<fname>/feature.toml` + `files/`),
/// automatically migrating a flat `features/<fname>.toml` when capturing an untracked dotfile.
fn ensure_directory_feature_for_dotfile(
    repo_dir: &Path,
    fname: &str,
) -> Result<(PathBuf, PathBuf, Option<String>)> {
    let features_dir = repo_dir.join("features");
    let flat_path = features_dir.join(format!("{fname}.toml"));
    let feature_dir = features_dir.join(fname);
    let dir_manifest = feature_dir.join("feature.toml");
    let files_root = feature_dir.join("files");

    if flat_path.is_file() && dir_manifest.is_file() {
        bail!(
            "duplicate feature '{fname}': both {} and {} exist",
            flat_path.display(),
            dir_manifest.display()
        );
    }
    if dir_manifest.is_file() {
        return Ok((dir_manifest, files_root, None));
    }
    if flat_path.is_file() {
        std::fs::create_dir_all(&files_root)
            .with_context(|| format!("failed to create {}", files_root.display()))?;
        std::fs::rename(&flat_path, &dir_manifest).with_context(|| {
            format!(
                "failed to migrate {} -> {}",
                flat_path.display(),
                dir_manifest.display()
            )
        })?;
        return Ok((
            dir_manifest,
            files_root,
            Some(format!(
                "migrated features/{fname}.toml -> features/{fname}/feature.toml"
            )),
        ));
    }

    bail!(
        "feature manifest does not exist for '{fname}' (expected {} or {})",
        flat_path.display(),
        dir_manifest.display()
    );
}

fn append_item_to_section(
    manifest_path: &Path,
    section: &str,
    field: &str,
    item_id: &str,
) -> Result<()> {
    let raw = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("failed to read {}", manifest_path.display()))?;
    let mut doc: DocumentMut = raw
        .parse()
        .with_context(|| format!("failed to parse {}", manifest_path.display()))?;

    if !doc.contains_key(section) {
        doc[section] = Item::Table(Table::new());
    }
    let table = doc[section]
        .as_table_mut()
        .with_context(|| format!("[{section}] must be a TOML table"))?;
    if !table.contains_key(field) {
        table[field] = Item::Value(toml_edit::Value::Array(Array::new()));
    }
    let arr = table[field]
        .as_array_mut()
        .with_context(|| format!("[{section}].{field} must be an array"))?;

    let already = arr.iter().any(|item| {
        item.as_str() == Some(item_id)
            || item
                .as_inline_table()
                .and_then(|t| t.get("id"))
                .and_then(|v| v.as_str())
                == Some(item_id)
    });
    if !already {
        arr.push(item_id);
        std::fs::write(manifest_path, doc.to_string())
            .with_context(|| format!("failed to write {}", manifest_path.display()))?;
    }
    Ok(())
}

fn append_dotfile_to_manifest(manifest_path: &Path, source: &str, target: &str) -> Result<()> {
    let raw = std::fs::read_to_string(manifest_path)
        .with_context(|| format!("failed to read {}", manifest_path.display()))?;
    let mut doc: DocumentMut = raw
        .parse()
        .with_context(|| format!("failed to parse {}", manifest_path.display()))?;

    let mut tbl = Table::new();
    tbl["source"] = value(source);
    tbl["target"] = value(target);
    let array_of_tables = doc
        .entry("dotfiles")
        .or_insert_with(|| Item::ArrayOfTables(toml_edit::ArrayOfTables::new()))
        .as_array_of_tables_mut()
        .context("[[dotfiles]] must be an array of tables")?;
    array_of_tables.push(tbl);
    std::fs::write(manifest_path, doc.to_string())
        .with_context(|| format!("failed to write {}", manifest_path.display()))?;
    Ok(())
}
