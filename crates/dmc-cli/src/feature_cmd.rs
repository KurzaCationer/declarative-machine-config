use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use dialoguer::MultiSelect;
use dialoguer::theme::ColorfulTheme;
use dmc_core::command::CommandRunner;
use dmc_core::model::MachineFacts;
use dmc_core::resolver::{LoadedFeature, RepoManifests, load_repo_manifests};
use toml_edit::{Array, DocumentMut, Item};

use crate::git_ops;

#[derive(Debug, Subcommand)]
pub enum FeatureCommands {
    /// List compatible Features and whether each is enabled on this Machine.
    List,
    /// Enable one or more Features on this Machine.
    Enable {
        /// Feature name(s) to enable.
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Disable one or more Features on this Machine.
    Disable {
        /// Feature name(s) to disable.
        #[arg(required = true)]
        names: Vec<String>,
    },
}

pub fn cmd_feature(
    runner: &dyn CommandRunner,
    repo_dir: &Path,
    machine_id: &str,
    action: Option<FeatureCommands>,
    no_pull: bool,
    interactive: bool,
) -> Result<()> {
    // Read-only `list` never mutates git; mutating subcommands pull --ff-only when clean.
    if !matches!(action, Some(FeatureCommands::List))
        && !no_pull
        && let Some(msg) = git_ops::pull_ff_only_if_clean(runner, repo_dir)
    {
        println!("{msg}");
    }

    let manifests = load_repo_manifests(repo_dir)
        .with_context(|| format!("failed to load state repository at {}", repo_dir.display()))?;
    let (machine_path, machine) = manifests.machines.get(machine_id).with_context(|| {
        format!(
            "machine manifest not found: {}",
            repo_dir
                .join("machines")
                .join(format!("{machine_id}.toml"))
                .display()
        )
    })?;
    let facts = MachineFacts::for_validation_with_distro_like(
        machine_id,
        Some(&machine.os),
        Some(&machine.distro),
        &machine.distro_like,
        Some(&machine.arch),
        machine.features.clone(),
    );

    match action {
        Some(FeatureCommands::List) => {
            print_feature_list(machine_id, &manifests, &facts, &machine.features);
            Ok(())
        }
        Some(FeatureCommands::Enable { names }) => {
            enable_features(machine_id, machine_path, &manifests, &facts, &names)
        }
        Some(FeatureCommands::Disable { names }) => {
            disable_features(machine_id, machine_path, &manifests, &facts, &names)
        }
        None => {
            if !interactive {
                bail!(
                    "interactive feature toggling requires a terminal; use `dmc feature list`, `dmc feature enable <name>`, or `dmc feature disable <name>`"
                );
            }
            interactive_toggle_features(
                machine_id,
                machine_path,
                &manifests,
                &facts,
                &machine.features,
            )
        }
    }
}

fn print_feature_list(
    machine_id: &str,
    manifests: &RepoManifests,
    facts: &MachineFacts,
    enabled: &[String],
) {
    let enabled_set: BTreeSet<&str> = enabled.iter().map(String::as_str).collect();
    let mut compatible: Vec<&LoadedFeature> = manifests
        .features
        .values()
        .filter(|f| f.manifest.matches_facts(facts))
        .collect();
    compatible.sort_by(|a, b| {
        b.manifest
            .always
            .cmp(&a.manifest.always)
            .then_with(|| a.name.cmp(&b.name))
    });

    println!(
        "Features for machine '{machine_id}' ({}/{}/{}):",
        facts.os, facts.distro, facts.arch
    );
    if compatible.is_empty() {
        println!("  (no compatible features defined in features/)");
        return;
    }
    for feat in compatible {
        let status = if feat.manifest.always {
            if enabled_set.contains(feat.name.as_str()) {
                "[always]"
            } else {
                "[always!]"
            }
        } else if enabled_set.contains(feat.name.as_str()) {
            "[on]    "
        } else {
            "[off]   "
        };
        match feat
            .manifest
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(desc) => println!("  {status} {} — {desc}", feat.name),
            None => println!("  {status} {}", feat.name),
        }
    }
}

fn enable_features(
    machine_id: &str,
    machine_path: &Path,
    manifests: &RepoManifests,
    facts: &MachineFacts,
    names: &[String],
) -> Result<()> {
    for raw in names {
        let name = raw.trim();
        let Some(loaded) = manifests.features.get(name) else {
            bail!("unknown feature '{name}'");
        };
        if !loaded.manifest.matches_facts(facts) {
            bail!(
                "feature '{name}' is incompatible with machine '{machine_id}' ({}/{}/{})",
                facts.os,
                facts.distro,
                facts.arch
            );
        }
    }

    let raw = std::fs::read_to_string(machine_path)
        .with_context(|| format!("failed to read {}", machine_path.display()))?;
    let mut doc: DocumentMut = raw
        .parse()
        .with_context(|| format!("failed to parse {}", machine_path.display()))?;

    if !doc.contains_key("features") {
        doc["features"] = Item::Value(toml_edit::Value::Array(Array::new()));
    }
    let arr = doc["features"]
        .as_array_mut()
        .context("`features` in machine manifest must be an array")?;

    let mut added = Vec::new();
    for raw_name in names {
        let name = raw_name.trim();
        let exists = arr.iter().any(|v| v.as_str() == Some(name));
        if !exists {
            arr.push(name);
            added.push(name.to_string());
        }
    }

    if added.is_empty() {
        println!("no changes: requested feature(s) already enabled on '{machine_id}'");
    } else {
        std::fs::write(machine_path, doc.to_string())
            .with_context(|| format!("failed to write {}", machine_path.display()))?;
        println!(
            "enabled {} on '{}' in {} (commit/push when ready and run `dmc sync`)",
            added.join(", "),
            machine_id,
            machine_path.display()
        );
    }
    Ok(())
}

fn disable_features(
    machine_id: &str,
    machine_path: &Path,
    manifests: &RepoManifests,
    facts: &MachineFacts,
    names: &[String],
) -> Result<()> {
    for raw in names {
        let name = raw.trim();
        if let Some(loaded) = manifests.features.get(name)
            && loaded.manifest.always
            && loaded.manifest.matches_facts(facts)
        {
            bail!(
                "feature '{name}' has `always = true` and cannot be disabled on '{machine_id}'; use `exclude` in {} to opt out of individual resources",
                machine_path.display()
            );
        }
    }

    let raw = std::fs::read_to_string(machine_path)
        .with_context(|| format!("failed to read {}", machine_path.display()))?;
    let mut doc: DocumentMut = raw
        .parse()
        .with_context(|| format!("failed to parse {}", machine_path.display()))?;

    let Some(arr) = doc.get_mut("features").and_then(Item::as_array_mut) else {
        println!("no changes: `features` is empty on '{machine_id}'");
        return Ok(());
    };

    let targets: BTreeSet<&str> = names.iter().map(|s| s.trim()).collect();
    let mut removed = Vec::new();
    let mut kept = Array::new();
    for item in arr.iter() {
        if let Some(s) = item.as_str()
            && targets.contains(s)
        {
            removed.push(s.to_string());
            continue;
        }
        kept.push(item.clone());
    }

    if removed.is_empty() {
        println!("no changes: requested feature(s) were not enabled on '{machine_id}'");
    } else {
        *arr = kept;
        std::fs::write(machine_path, doc.to_string())
            .with_context(|| format!("failed to write {}", machine_path.display()))?;
        println!(
            "disabled {} on '{}' in {} (run `dmc sync` to prune tool-installed orphans; commit/push when ready)",
            removed.join(", "),
            machine_id,
            machine_path.display()
        );
    }
    Ok(())
}

fn interactive_toggle_features(
    machine_id: &str,
    machine_path: &Path,
    manifests: &RepoManifests,
    facts: &MachineFacts,
    current_enabled: &[String],
) -> Result<()> {
    let mut always_names = Vec::new();
    let mut selectable: Vec<&LoadedFeature> = Vec::new();
    for feat in manifests.features.values() {
        if !feat.manifest.matches_facts(facts) {
            continue;
        }
        if feat.manifest.always {
            always_names.push(feat.name.clone());
        } else {
            selectable.push(feat);
        }
    }

    if !always_names.is_empty() {
        eprintln!(
            "Always-enabled features (locked): {}",
            always_names.join(", ")
        );
    }
    if selectable.is_empty() {
        println!(
            "no optional selectable features are defined for {}/{}/{}",
            facts.os, facts.distro, facts.arch
        );
        return Ok(());
    }

    let enabled_set: BTreeSet<&str> = current_enabled.iter().map(String::as_str).collect();
    let labels: Vec<String> = selectable
        .iter()
        .map(|f| {
            match f
                .manifest
                .description
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(desc) => format!("{} — {desc}", f.name),
                None => f.name.clone(),
            }
        })
        .collect();
    let defaults: Vec<bool> = selectable
        .iter()
        .map(|f| enabled_set.contains(f.name.as_str()))
        .collect();

    let picked = MultiSelect::with_theme(&ColorfulTheme::default())
        .with_prompt(format!(
            "Toggle features for '{machine_id}' (Space to toggle, Enter to save)"
        ))
        .items(&labels)
        .defaults(&defaults)
        .interact()
        .context("feature toggle cancelled")?;

    let mut next_features = always_names;
    for idx in picked {
        let name = selectable[idx].name.clone();
        if !next_features.contains(&name) {
            next_features.push(name);
        }
    }

    if next_features == current_enabled {
        println!("no changes to features on '{machine_id}'");
        return Ok(());
    }

    let raw = std::fs::read_to_string(machine_path)
        .with_context(|| format!("failed to read {}", machine_path.display()))?;
    let mut doc: DocumentMut = raw
        .parse()
        .with_context(|| format!("failed to parse {}", machine_path.display()))?;

    let mut arr = Array::new();
    for feat in &next_features {
        arr.push(feat.as_str());
    }
    doc["features"] = Item::Value(toml_edit::Value::Array(arr));

    std::fs::write(machine_path, doc.to_string())
        .with_context(|| format!("failed to write {}", machine_path.display()))?;
    println!(
        "updated features on '{}' in {} -> [{}] (run `dmc sync` and commit/push when ready)",
        machine_id,
        machine_path.display(),
        next_features.join(", ")
    );
    Ok(())
}
