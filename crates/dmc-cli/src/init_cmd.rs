use std::path::Path;

use anyhow::{Context, Result, bail};
use dialoguer::theme::ColorfulTheme;
use dialoguer::{Input, MultiSelect, Select};
use dmc_core::command::{CommandRunner, CommandSpec};
use dmc_core::model::MachineFacts;
use dmc_core::resolver::{LoadedFeature, RepoManifests, load_repo_manifests};

use crate::paths::LocalConfig;
use crate::{auth, ensure_git_installed, git_ops};

pub struct InitOptions<'a> {
    pub repo_url: Option<&'a str>,
    pub cli_machine: Option<&'a str>,
    pub configured_machine: Option<&'a str>,
    pub description: Option<&'a str>,
    pub features: &'a [String],
    pub no_pull: bool,
    pub yes: bool,
    pub interactive: bool,
}

pub fn cmd_init(
    runner: &dyn CommandRunner,
    repo_dir: &Path,
    state_dir: &Path,
    opts: &InitOptions<'_>,
) -> Result<()> {
    // 1. Prepare local State Repository: clone if URL given, pull --ff-only when clean if already cloned,
    //    or scaffold a brand-new repository when no URL and directory doesn't exist.
    if let Some(url) = opts.repo_url {
        ensure_git_installed(runner, opts.yes, opts.interactive)?;
        if !repo_dir.join(".git").exists() {
            if let Some(parent) = repo_dir.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let clone_out = runner.run(&CommandSpec::new(
                "git",
                ["clone", url, &repo_dir.to_string_lossy()],
            ))?;
            if !clone_out.success() {
                if opts.interactive && url.starts_with("https://github.com/") {
                    if let Some(creds) = auth::prompt_clone_auth_fallback(url)? {
                        let authed_url = url.replacen("https://", &format!("https://{creds}@"), 1);
                        let retry = runner.run(&CommandSpec::new(
                            "git",
                            ["clone", &authed_url, &repo_dir.to_string_lossy()],
                        ))?;
                        if !retry.success() {
                            bail!("authenticated clone failed (check token/access)");
                        }
                        // Reset remote URL so plaintext PAT is never saved inside `.git/config`.
                        let _ = runner.run(&CommandSpec::new(
                            "git",
                            [
                                "-C",
                                &repo_dir.to_string_lossy(),
                                "remote",
                                "set-url",
                                "origin",
                                url,
                            ],
                        ));
                    } else {
                        bail!("clone cancelled");
                    }
                } else {
                    bail!("git clone failed: {}", clone_out.stderr.trim());
                }
            }
        } else if !opts.no_pull
            && let Some(msg) = git_ops::pull_ff_only_if_clean(runner, repo_dir)
        {
            println!("{msg}");
        }
    } else if !repo_dir.exists() {
        scaffold_empty_repo(runner, repo_dir)?;
    } else if !opts.no_pull
        && let Some(msg) = git_ops::pull_ff_only_if_clean(runner, repo_dir)
    {
        println!("{msg}");
    }

    // 2. Load repository manifests and detect live host facts.
    let manifests = load_repo_manifests(repo_dir)
        .with_context(|| format!("failed to load state repository at {}", repo_dir.display()))?;
    let facts = MachineFacts::detect("hint", Vec::new());
    let hint_id = sanitize_machine_id(&format!("{}-{}", facts.hostname, facts.os));

    let compatible_machines: Vec<(&String, &dmc_core::MachineManifest)> = manifests
        .machines
        .iter()
        .filter(|(_, (_, m))| facts.is_compatible_with_machine(&m.os, &m.distro, &m.distro_like))
        .map(|(id, (_, m))| (id, m))
        .collect();

    let (always_features, selectable_features) = partition_compatible_features(&manifests, &facts);

    // 3. Select an existing compatible Machine or create a new Machine manifest.
    let (machine_id, created_new) = if let Some(explicit_id) = opts.cli_machine {
        validate_machine_id(explicit_id)?;
        if let Some((_, existing)) = manifests.machines.get(explicit_id) {
            if !facts.is_compatible_with_machine(
                &existing.os,
                &existing.distro,
                &existing.distro_like,
            ) {
                bail!(
                    "existing machine '{explicit_id}' targets {}/{}, which is incompatible with this host ({}/{})",
                    existing.os,
                    existing.distro,
                    facts.os,
                    facts.distro
                );
            }
            (explicit_id.to_string(), false)
        } else {
            let (desc, chosen) = resolve_new_machine_inputs(
                &manifests,
                &facts,
                &always_features,
                &selectable_features,
                opts,
            )?;
            write_machine_manifest(repo_dir, explicit_id, desc.as_deref(), &facts, &chosen)?;
            (explicit_id.to_string(), true)
        }
    } else if opts.yes || !opts.interactive {
        if compatible_machines.len() == 1 && opts.description.is_none() && opts.features.is_empty()
        {
            (compatible_machines[0].0.clone(), false)
        } else {
            let id = if manifests.machines.contains_key(&hint_id) {
                bail!(
                    "default machine ID '{hint_id}' already exists; pass `--machine <id>` to select or create a specific machine"
                );
            } else {
                hint_id.clone()
            };
            let chosen =
                combine_and_validate_features(&manifests, &facts, &always_features, opts.features)?;
            write_machine_manifest(repo_dir, &id, opts.description, &facts, &chosen)?;
            (id, true)
        }
    } else {
        interactive_select_or_create_machine(
            repo_dir,
            &manifests,
            &facts,
            &hint_id,
            opts.configured_machine,
            &compatible_machines,
            &always_features,
            &selectable_features,
            opts,
        )?
    };

    // 4. Persist local machine pointer outside the State Repository.
    let existing_cfg = LocalConfig::load(state_dir).unwrap_or_default();
    LocalConfig {
        machine_id: Some(machine_id.clone()),
        repo_dir: Some(repo_dir.to_path_buf()),
        check_interval_minutes: existing_cfg.check_interval_minutes,
    }
    .save(state_dir)?;

    println!(
        "initialized dmc for machine '{machine_id}' using repo {}",
        repo_dir.display()
    );
    if created_new {
        println!(
            "next steps: review and commit machines/{machine_id}.toml when ready, then run `dmc sync`"
        );
    } else {
        println!("next step: run `dmc sync` to converge this machine");
    }
    Ok(())
}

fn scaffold_empty_repo(runner: &dyn CommandRunner, repo_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(repo_dir.join("machines"))?;
    std::fs::create_dir_all(repo_dir.join("features"))?;
    std::fs::create_dir_all(repo_dir.join("files"))?;
    std::fs::write(
        repo_dir.join("features").join("base.toml"),
        "description = \"Core baseline configuration installed on every machine\"\nalways = true\n\n[vars]\n\n[packages]\n",
    )?;
    if runner.which("git").is_some() {
        let _ = runner.run(&CommandSpec::new(
            "git",
            ["init", &repo_dir.to_string_lossy()],
        ));
    }
    Ok(())
}

fn partition_compatible_features<'a>(
    manifests: &'a RepoManifests,
    facts: &MachineFacts,
) -> (Vec<&'a LoadedFeature>, Vec<&'a LoadedFeature>) {
    let mut always = Vec::new();
    let mut selectable = Vec::new();
    for feat in manifests.features.values() {
        if !feat.manifest.matches_facts(facts) {
            continue;
        }
        if feat.manifest.always {
            always.push(feat);
        } else {
            selectable.push(feat);
        }
    }
    (always, selectable)
}

#[allow(clippy::too_many_arguments)]
fn interactive_select_or_create_machine(
    repo_dir: &Path,
    manifests: &RepoManifests,
    facts: &MachineFacts,
    hint_id: &str,
    configured_machine: Option<&str>,
    compatible_machines: &[(&String, &dmc_core::MachineManifest)],
    always_features: &[&LoadedFeature],
    selectable_features: &[&LoadedFeature],
    opts: &InitOptions<'_>,
) -> Result<(String, bool)> {
    let theme = ColorfulTheme::default();
    let create_new = if compatible_machines.is_empty() {
        eprintln!(
            "No compatible machines found for {} ({}); creating a new machine.",
            facts.os, facts.distro
        );
        true
    } else {
        let mut items: Vec<String> = Vec::with_capacity(compatible_machines.len() + 1);
        let mut default_idx = 0usize;
        for (idx, (id, m)) in compatible_machines.iter().enumerate() {
            let current_tag = if configured_machine == Some(id.as_str()) {
                default_idx = idx;
                " [current]"
            } else {
                ""
            };
            let label = match m
                .description
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(desc) => format!("{id} ({}, {}) — {desc}{current_tag}", m.distro, m.arch),
                None => format!("{id} ({}, {}){current_tag}", m.distro, m.arch),
            };
            items.push(label);
        }
        items.push("+ Create a new machine".to_string());

        let selection = Select::with_theme(&theme)
            .with_prompt(format!(
                "Which machine is this? (host: {}/{}/{})",
                facts.os, facts.distro, facts.arch
            ))
            .items(&items)
            .default(default_idx)
            .interact()
            .context("machine selection cancelled")?;

        if selection < compatible_machines.len() {
            return Ok((compatible_machines[selection].0.clone(), false));
        }
        true
    };

    if create_new {
        let machine_id: String = Input::with_theme(&theme)
            .with_prompt("Machine ID")
            .default(hint_id.to_string())
            .validate_with(|input: &String| -> std::result::Result<(), String> {
                let trimmed = input.trim();
                validate_machine_id(trimmed).map_err(|e| e.to_string())?;
                if manifests.machines.contains_key(trimmed) {
                    return Err(format!("machine '{trimmed}' already exists"));
                }
                Ok(())
            })
            .interact_text()
            .context("machine ID input cancelled")?;
        let machine_id = machine_id.trim().to_string();

        let (desc, chosen) = resolve_new_machine_inputs(
            manifests,
            facts,
            always_features,
            selectable_features,
            opts,
        )?;
        write_machine_manifest(repo_dir, &machine_id, desc.as_deref(), facts, &chosen)?;
        return Ok((machine_id, true));
    }

    unreachable!()
}

fn resolve_new_machine_inputs(
    manifests: &RepoManifests,
    facts: &MachineFacts,
    always_features: &[&LoadedFeature],
    selectable_features: &[&LoadedFeature],
    opts: &InitOptions<'_>,
) -> Result<(Option<String>, Vec<String>)> {
    if opts.yes || !opts.interactive {
        let chosen =
            combine_and_validate_features(manifests, facts, always_features, opts.features)?;
        let desc = opts
            .description
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        return Ok((desc, chosen));
    }

    let theme = ColorfulTheme::default();
    let description = if let Some(d) = opts.description {
        let trimmed = d.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    } else {
        let raw: String = Input::with_theme(&theme)
            .with_prompt("Description (optional)")
            .allow_empty(true)
            .interact_text()
            .context("description input cancelled")?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    };

    if !always_features.is_empty() {
        let names = always_features
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!("Always-enabled features (automatically included): {names}");
    }

    let chosen_selectable: Vec<String> = if !opts.features.is_empty() {
        opts.features.to_vec()
    } else if selectable_features.is_empty() {
        Vec::new()
    } else {
        let labels: Vec<String> = selectable_features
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
        let picked = MultiSelect::with_theme(&theme)
            .with_prompt("Select features for this machine (Space to toggle, Enter to confirm)")
            .items(&labels)
            .interact()
            .context("feature selection cancelled")?;
        picked
            .into_iter()
            .map(|idx| selectable_features[idx].name.clone())
            .collect()
    };

    let final_features =
        combine_and_validate_features(manifests, facts, always_features, &chosen_selectable)?;
    Ok((description, final_features))
}

fn combine_and_validate_features(
    manifests: &RepoManifests,
    facts: &MachineFacts,
    always_features: &[&LoadedFeature],
    requested: &[String],
) -> Result<Vec<String>> {
    let mut final_list: Vec<String> = always_features.iter().map(|f| f.name.clone()).collect();
    for raw in requested {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        let Some(loaded) = manifests.features.get(name) else {
            bail!("unknown feature '{name}'");
        };
        if !loaded.manifest.matches_facts(facts) {
            bail!(
                "feature '{name}' is incompatible with this host ({}/{}/{})",
                facts.os,
                facts.distro,
                facts.arch
            );
        }
        if !final_list.iter().any(|existing| existing == name) {
            final_list.push(name.to_string());
        }
    }
    Ok(final_list)
}

fn write_machine_manifest(
    repo_dir: &Path,
    machine_id: &str,
    description: Option<&str>,
    facts: &MachineFacts,
    features: &[String],
) -> Result<()> {
    let machine_file = repo_dir.join("machines").join(format!("{machine_id}.toml"));
    if let Some(parent) = machine_file.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut lines = Vec::new();
    lines.push(format!("id = {}", toml_quote(machine_id)));
    if let Some(desc) = description.map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(format!("description = {}", toml_quote(desc)));
    }
    lines.push(format!("os = {}", toml_quote(&facts.os)));
    lines.push(format!("distro = {}", toml_quote(&facts.distro)));
    if !facts.distro_like.is_empty() {
        let like_items = facts
            .distro_like
            .iter()
            .map(|s| toml_quote(s))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("distro_like = [{like_items}]"));
    }
    lines.push(format!("arch = {}", toml_quote(&facts.arch)));
    let feat_items = features
        .iter()
        .map(|s| toml_quote(s))
        .collect::<Vec<_>>()
        .join(", ");
    lines.push(format!("features = [{feat_items}]"));
    lines.push("exclude = []".to_string());
    lines.push(String::new());
    lines.push("[vars]".to_string());
    lines.push(String::new());
    lines.push("[packages]".to_string());
    lines.push(String::new());

    std::fs::write(&machine_file, lines.join("\n"))
        .with_context(|| format!("failed to write {}", machine_file.display()))?;
    println!("scaffolded {}", machine_file.display());
    Ok(())
}

fn toml_quote(val: &str) -> String {
    serde_json::to_string(val).unwrap_or_else(|_| format!("\"{val}\""))
}

fn sanitize_machine_id(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || lower == '-' || lower == '_' || lower == '.' {
            out.push(lower);
        } else if ch.is_whitespace() {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches(['-', '.', '_']);
    if trimmed.is_empty() {
        "machine".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn validate_machine_id(id: &str) -> Result<()> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        bail!("machine ID must not be empty");
    }
    if trimmed == "." || trimmed == ".." {
        bail!("invalid machine ID '{trimmed}'");
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("invalid machine ID '{trimmed}': use only ASCII letters, digits, '-', '_', or '.'");
    }
    Ok(())
}
