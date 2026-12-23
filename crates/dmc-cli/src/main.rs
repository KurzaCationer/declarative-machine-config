mod auth;
mod capture_cmd;
mod git_ops;
mod monitor;
mod paths;
mod self_update;
mod tray;

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use dmc_core::combined_json_schema;
use dmc_core::command::{CommandRunner, CommandSpec, SystemCommandRunner};
use dmc_core::engine::{SyncOptions, SyncPlan, build_plan, execute_plan};
use dmc_core::model::{DesiredResource, MachineFacts, ResourceId, normalize_target_path};
use dmc_core::provider::{PlannedActionKind, ProviderContext};
use dmc_core::resolver::{
    load_local_overrides, load_local_vars, load_repo_manifests, resolve_machine_from_repo,
};
use dmc_core::secrets::{PlaceholderSecretResolver, SecretResolver};
use dmc_core::state::LocalState;
use dmc_core::status::SyncStatus;
use dmc_core::validate::{ValidationOptions, ValidationSeverity, validate_repo};
use dmc_providers::{
    CompositeSecretResolver, ProtonPassResolver, WorkerClientOptions, WorkerServerOptions,
    default_provider_registry, is_process_elevated, open_elevated_session, run_elevated_worker,
};

use crate::monitor::{MonitorState, SchedulerSpec, SchedulerTarget};
use crate::paths::{LocalConfig, resolve_paths};

#[derive(Debug, Parser)]
#[command(
    name = "dmc",
    version,
    about = "Declarative Machine Config — cross-platform packages, dotfiles, and OS settings"
)]
struct Cli {
    /// Override State Repository checkout path.
    #[arg(long, global = true, env = "DMC_REPO_DIR")]
    repo_dir: Option<PathBuf>,

    /// Override local state directory (contains state.json, config.toml, local.toml).
    #[arg(long, global = true, env = "DMC_STATE_DIR")]
    state_dir: Option<PathBuf>,

    /// Override active declarative Machine ID.
    #[arg(long, global = true, env = "DMC_MACHINE_ID")]
    machine: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Initialize local State Repository checkout and select/scaffold a Machine manifest.
    Init {
        /// Optional git URL of the State Repository.
        repo_url: Option<String>,
        /// Auto-accept prompts and use suggested Machine ID if omitted.
        #[arg(long)]
        yes: bool,
    },
    /// Converge this Machine with its State Repository.
    Sync {
        /// Show planned actions and diffs without applying or elevating.
        #[arg(long)]
        dry_run: bool,
        /// Skip confirmation prompts and pass non-interactive flags where appropriate.
        #[arg(long)]
        yes: bool,
        /// Skip pulling remote commits before planning.
        #[arg(long, alias = "offline")]
        no_pull: bool,
        /// Restrict sync to a single provider or profile name.
        #[arg(long)]
        only: Option<String>,
    },
    /// Show full planned actions and unified file diffs without applying.
    Diff {
        /// Restrict diff to a single provider or profile name.
        #[arg(long)]
        only: Option<String>,
    },
    /// Print read-only Drift and Sync Status (never invokes sudo, UAC, or pass-cli).
    Status {
        #[arg(long, value_enum, default_value_t = StatusFormat::Human)]
        format: StatusFormat,
    },
    /// Pull local edits or untracked files/packages back into the State Repository.
    Capture {
        /// File path or `<provider>:<package>` identifier.
        target: String,
        /// Target Profile name to write into (defaults to active Machine manifest for new items).
        #[arg(long)]
        profile: Option<String>,
    },
    /// Open the backing source file or `.tmpl` in `$EDITOR` and offer to apply.
    Edit {
        /// Managed dotfile target path (e.g. `~/.gitconfig`).
        path: String,
    },
    /// Run offline validation across all Machine and Profile manifests.
    Validate {
        /// Treat warnings (such as dangling excludes) as errors.
        #[arg(long)]
        strict: bool,
        /// Emit structured JSON validation report.
        #[arg(long)]
        json: bool,
    },
    /// Print the generated JSON Schema bundle for editor validation.
    Schema,
    /// Explicitly upgrade installed packages via native Providers (separate from Sync).
    Upgrade {
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        only: Option<String>,
    },
    /// Check Provider health, State Repo validity, elevation state, and Local State integrity.
    Doctor,
    /// Run the native desktop Drift indicator tray icon and manage background Drift checks.
    Tray {
        /// Print current tray state/tooltip/actions as JSON and exit without starting a GUI/D-Bus loop.
        #[arg(long)]
        once: bool,
        #[command(subcommand)]
        action: Option<TrayCommands>,
    },
    /// Print the resolved local State Repository path.
    RepoPath,
    /// Run a git command inside the local State Repository.
    Git {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Download, checksum-verify, and atomically update dmc from GitHub Releases.
    SelfUpdate {
        /// GitHub repository hosting releases (`owner/repo`).
        #[arg(long, default_value = self_update::DEFAULT_RELEASE_REPO)]
        repo: String,
        /// Target release version or tag (defaults to the current channel's latest).
        #[arg(long, conflicts_with_all = ["nightly", "stable"])]
        version: Option<String>,
        /// Update to (or switch to) the latest nightly prerelease.
        #[arg(long, conflicts_with_all = ["stable", "version"])]
        nightly: bool,
        /// Update to (or switch to) the latest stable release.
        #[arg(long, conflicts_with_all = ["nightly", "version"])]
        stable: bool,
        /// Check whether an update is available without downloading.
        #[arg(long)]
        check: bool,
        /// Override download base URL holding the binary asset and SHA256SUMS.txt.
        #[arg(long)]
        base_url: Option<String>,
        /// Override destination binary path (hidden, used for testing).
        #[arg(long, hide = true)]
        target_exe: Option<PathBuf>,
    },
    /// Hidden internal self-worker used for single-prompt batched elevation.
    #[command(name = "__elevated-worker", hide = true)]
    ElevatedWorker {
        #[arg(long)]
        endpoint: String,
        #[arg(long)]
        token_file: PathBuf,
        #[arg(long)]
        home_dir: Option<PathBuf>,
        #[arg(long)]
        machine_id: Option<String>,
        #[arg(long)]
        aur_helper: String,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum StatusFormat {
    Human,
    Json,
    Waybar,
    Prompt,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum TrayTargetArg {
    Linux,
    Windows,
}

#[derive(Debug, Subcommand)]
enum TrayCommands {
    /// Run a strictly read-only drift check and persist cached SyncStatus JSON.
    Check {
        /// Skip running when checks are paused.
        #[arg(long)]
        if_unpaused: bool,
        #[arg(long, value_enum, default_value_t = StatusFormat::Human)]
        format: StatusFormat,
    },
    /// Show tray check pause state, configured interval, and last cached SyncStatus.
    Status {
        #[arg(long, value_enum, default_value_t = StatusFormat::Human)]
        format: StatusFormat,
    },
    /// Pause scheduled background drift checks.
    Pause,
    /// Resume scheduled background drift checks.
    Resume,
    /// Register OS login autostart for `dmc tray` (never elevated; also installs systemd timer on Linux).
    Install {
        /// Check interval in minutes (defaults to configured interval or 15).
        #[arg(long)]
        interval_minutes: Option<u32>,
        /// Print what would be written/registered without modifying OS state.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove the registered OS autostart entry and generated files.
    Uninstall,
    /// Render autostart/scheduler configuration for a target OS without installing.
    Render {
        #[arg(long, value_enum)]
        target: TrayTargetArg,
        #[arg(long, default_value_t = monitor::DEFAULT_CHECK_INTERVAL_MINUTES)]
        interval_minutes: u32,
    },
}

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let (home_dir, state_dir, repo_dir, configured_machine) =
        resolve_paths(cli.repo_dir, cli.state_dir, cli.machine)?;
    let runner = SystemCommandRunner::default();
    let interactive = io::stdin().is_terminal();

    match cli.command {
        Commands::RepoPath => {
            println!("{}", repo_dir.display());
            Ok(())
        }
        Commands::Schema => {
            println!("{}", serde_json::to_string_pretty(&combined_json_schema())?);
            Ok(())
        }
        Commands::Git { args } => {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo_dir)
                .args(&args)
                .status()
                .context("failed to execute git")?;
            std::process::exit(status.code().unwrap_or(1));
        }
        Commands::SelfUpdate {
            repo,
            version,
            nightly,
            stable,
            check,
            base_url,
            target_exe,
        } => {
            let exe = match target_exe {
                Some(p) => p,
                None => std::env::current_exe().context("failed to locate current dmc binary")?,
            };
            let current_version = env!("CARGO_PKG_VERSION").to_string();
            let channel = if nightly {
                self_update::ReleaseChannel::Nightly
            } else if stable {
                self_update::ReleaseChannel::Stable
            } else {
                self_update::ReleaseChannel::from_version(&current_version)
            };
            let opts = self_update::UpdateOptions {
                release_repo: repo,
                requested_version: version,
                channel,
                base_url,
                current_version,
                target_exe: exe,
                check_only: check,
                os: std::env::consts::OS.to_string(),
                arch: std::env::consts::ARCH.to_string(),
            };
            match self_update::perform_self_update(&opts, &self_update::UreqReleaseFetcher)? {
                self_update::UpdateOutcome::AlreadyUpToDate { version } => {
                    println!("dmc {version} is already up to date.");
                }
                self_update::UpdateOutcome::UpdateAvailable { current, target } => {
                    println!("update available: {current} -> {target}");
                }
                self_update::UpdateOutcome::Updated { from, to } => {
                    println!("updated dmc: {from} -> {to}");
                }
            }
            Ok(())
        }
        Commands::Validate { strict, json } => {
            let local_vars = load_local_vars(&state_dir.join("local.toml")).unwrap_or_default();
            let report = validate_repo(&repo_dir, &ValidationOptions { strict, local_vars });
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                for issue in &report.issues {
                    let sev = match issue.severity {
                        ValidationSeverity::Error => "ERROR",
                        ValidationSeverity::Warning => "WARN",
                    };
                    eprintln!("[{sev}] {}: {}", issue.code, issue.message);
                }
                println!(
                    "checked {} machine(s), {} profile(s): {} error(s), {} warning(s)",
                    report.machines_checked,
                    report.profiles_checked,
                    report.error_count(),
                    report.warning_count()
                );
            }
            if !report.is_ok() {
                std::process::exit(1);
            }
            Ok(())
        }
        Commands::Init { repo_url, yes } => cmd_init(
            &runner,
            &repo_dir,
            &state_dir,
            repo_url.as_deref(),
            configured_machine.as_deref(),
            yes,
            interactive,
        ),
        Commands::Sync {
            dry_run,
            yes,
            no_pull,
            only,
        } => {
            let machine_id = require_machine_id(configured_machine)?;
            if !no_pull && let Some(msg) = git_ops::pull_ff_only_if_clean(&runner, &repo_dir) {
                println!("{msg}");
            }
            cmd_sync(
                &runner,
                &repo_dir,
                &home_dir,
                &state_dir,
                &machine_id,
                dry_run,
                yes,
                only.as_deref(),
                interactive,
            )?;
            if !dry_run {
                monitor::refresh_status_best_effort(
                    &runner,
                    &repo_dir,
                    &home_dir,
                    &state_dir,
                    Some(&machine_id),
                );
            }
            Ok(())
        }
        Commands::Diff { only } => {
            let machine_id = require_machine_id(configured_machine)?;
            cmd_diff(
                &runner,
                &repo_dir,
                &home_dir,
                &state_dir,
                &machine_id,
                only.as_deref(),
            )
        }
        Commands::Status { format } => cmd_status(
            &runner,
            &repo_dir,
            &home_dir,
            &state_dir,
            configured_machine.as_deref(),
            format,
        ),
        Commands::Capture { target, profile } => {
            let machine_id = require_machine_id(configured_machine)?;
            let local_vars = load_local_vars(&state_dir.join("local.toml"))?;
            let resolved = resolve_machine_from_repo(&repo_dir, &machine_id, None, &local_vars)?;
            let msg = capture_cmd::run_capture(&resolved, &home_dir, &target, profile.as_deref())?;
            println!("{msg}");
            monitor::refresh_status_best_effort(
                &runner,
                &repo_dir,
                &home_dir,
                &state_dir,
                Some(&machine_id),
            );
            Ok(())
        }
        Commands::Edit { path } => {
            let machine_id = require_machine_id(configured_machine)?;
            cmd_edit(
                &runner,
                &repo_dir,
                &home_dir,
                &state_dir,
                &machine_id,
                &path,
                interactive,
            )
        }
        Commands::Upgrade { yes, only } => {
            let machine_id = require_machine_id(configured_machine)?;
            cmd_upgrade(
                &runner,
                &repo_dir,
                &home_dir,
                &state_dir,
                &machine_id,
                yes,
                only.as_deref(),
                interactive,
            )
        }
        Commands::Doctor => cmd_doctor(
            &runner,
            &repo_dir,
            &home_dir,
            &state_dir,
            configured_machine.as_deref(),
        ),
        Commands::Tray { once, action } => {
            if once && action.is_some() {
                bail!("--once cannot be combined with a tray subcommand");
            }
            if let Some(sub) = action {
                cmd_tray_subcommand(
                    &runner,
                    &repo_dir,
                    &home_dir,
                    &state_dir,
                    configured_machine.as_deref(),
                    sub,
                )
            } else {
                let ctx = tray::TrayContext::from_paths(
                    &repo_dir,
                    &home_dir,
                    &state_dir,
                    configured_machine.as_deref(),
                )?;
                if once {
                    tray::print_once(&ctx, &runner)
                } else {
                    tray::run_tray(ctx)
                }
            }
        }
        Commands::ElevatedWorker {
            endpoint,
            token_file,
            home_dir: worker_home_dir,
            machine_id: worker_machine_id,
            aur_helper,
        } => {
            let home_dir = worker_home_dir.unwrap_or(home_dir);
            let machine_id = worker_machine_id
                .or(configured_machine)
                .unwrap_or_else(|| "unknown".to_string());
            let local_overrides =
                load_local_overrides(&state_dir.join("local.toml")).unwrap_or_default();
            let resolved_opt =
                resolve_machine_from_repo(&repo_dir, &machine_id, None, &local_overrides.vars).ok();
            let facts = resolved_opt
                .as_ref()
                .map(|r| r.facts.clone())
                .unwrap_or_else(|| MachineFacts::detect(&machine_id, Vec::new()));
            let vars = resolved_opt
                .as_ref()
                .map(|r| r.vars.clone())
                .unwrap_or_else(|| facts.to_vars_map());
            let mut secrets_cfg = resolved_opt
                .as_ref()
                .map(|r| r.secrets_config.clone())
                .unwrap_or_default();
            secrets_cfg.merge_from(&local_overrides.secrets);
            let pass_resolver: Arc<dyn SecretResolver> = Arc::new(ProtonPassResolver::new(
                Arc::new(SystemCommandRunner::default()),
            ));
            let secrets: Arc<dyn SecretResolver> = Arc::new(CompositeSecretResolver::new(
                pass_resolver,
                secrets_cfg,
                home_dir.clone(),
            ));
            let ctx = ProviderContext {
                repo_dir: &repo_dir,
                home_dir: &home_dir,
                state_dir: &state_dir,
                facts: &facts,
                vars: &vars,
                aur_helper: &aur_helper,
                runner: &runner,
                secrets,
                yes: false,
                dry_run: false,
                interactive: io::stdin().is_terminal(),
                read_only: false,
            };
            let providers = default_provider_registry(None, None);
            run_elevated_worker(
                &WorkerServerOptions {
                    endpoint,
                    token_file,
                },
                &ctx,
                &providers,
            )?;
            Ok(())
        }
    }
}

fn require_machine_id(machine_id: Option<String>) -> Result<String> {
    machine_id.context(
        "no Machine ID configured yet; run `dmc init` or pass `--machine <id>` / set DMC_MACHINE_ID",
    )
}

fn ensure_git_installed(runner: &dyn CommandRunner, yes: bool, interactive: bool) -> Result<()> {
    if runner.which("git").is_some() {
        return Ok(());
    }
    if cfg!(windows) && runner.which("winget").is_some() {
        let should_install = yes
            || !interactive
            || confirm_prompt("`git` is missing. Install Git.Git via winget now?")?;
        if !should_install {
            bail!("git is required; install it and re-run `dmc init`");
        }
        let out = runner.run(&CommandSpec::new(
            "winget",
            [
                "install",
                "--exact",
                "--id",
                "Git.Git",
                "--accept-package-agreements",
                "--accept-source-agreements",
                "--silent",
            ],
        ))?;
        if !out.success() {
            bail!("failed to install git via winget: {}", out.stderr.trim());
        }
        runner.refresh_path();
        return Ok(());
    }
    bail!("git is not installed on PATH; install git and re-run `dmc init`");
}

fn cmd_init(
    runner: &dyn CommandRunner,
    repo_dir: &Path,
    state_dir: &Path,
    repo_url: Option<&str>,
    machine_override: Option<&str>,
    yes: bool,
    interactive: bool,
) -> Result<()> {
    if let Some(url) = repo_url {
        ensure_git_installed(runner, yes, interactive)?;
        if !repo_dir.join(".git").exists() {
            if let Some(parent) = repo_dir.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let clone_out = runner.run(&CommandSpec::new(
                "git",
                ["clone", url, &repo_dir.to_string_lossy()],
            ))?;
            if !clone_out.success() {
                if interactive && url.starts_with("https://github.com/") {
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
        }
    } else if !repo_dir.exists() {
        std::fs::create_dir_all(repo_dir.join("machines"))?;
        std::fs::create_dir_all(repo_dir.join("profiles").join("base").join("files"))?;
        std::fs::create_dir_all(repo_dir.join("files"))?;
        std::fs::write(
            repo_dir.join("profiles").join("base").join("profile.toml"),
            "description = \"Shared base profile\"\n\n[vars]\n\n[packages]\n",
        )?;
        if runner.which("git").is_some() {
            let _ = runner.run(&CommandSpec::new(
                "git",
                ["init", &repo_dir.to_string_lossy()],
            ));
        }
    }

    let manifests = load_repo_manifests(repo_dir).unwrap_or(dmc_core::resolver::RepoManifests {
        repo_dir: repo_dir.to_path_buf(),
        machines: Default::default(),
        profiles: Default::default(),
    });
    let facts = MachineFacts::detect("hint", Vec::new());
    let hint_id = format!(
        "{}-{}",
        facts.hostname.to_ascii_lowercase().replace(' ', "-"),
        facts.os
    );

    let machine_id = if let Some(m) = machine_override {
        m.to_string()
    } else if yes || !interactive {
        if manifests.machines.len() == 1 {
            manifests.machines.keys().next().unwrap().clone()
        } else {
            hint_id.clone()
        }
    } else {
        if !manifests.machines.is_empty() {
            eprintln!("Existing machines in State Repository:");
            for k in manifests.machines.keys() {
                eprintln!("  - {k}");
            }
        }
        eprint!("Select or create Machine ID [hint: {hint_id}]: ");
        io::stderr().flush()?;
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        let chosen = line.trim();
        if chosen.is_empty() {
            hint_id.clone()
        } else {
            chosen.to_string()
        }
    };

    let machine_file = repo_dir.join("machines").join(format!("{machine_id}.toml"));
    if !machine_file.exists() {
        std::fs::create_dir_all(machine_file.parent().unwrap())?;
        let default_profiles = if manifests.profiles.contains_key("base") {
            "[\"base\"]"
        } else {
            "[]"
        };
        let content = format!(
            "id = \"{machine_id}\"\nos = \"{}\"\ndistro = \"{}\"\narch = \"{}\"\nprofiles = {default_profiles}\nexclude = []\n\n[vars]\n\n[packages]\n",
            facts.os, facts.distro, facts.arch
        );
        std::fs::write(&machine_file, content)?;
        println!("scaffolded {}", machine_file.display());
    }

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
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_sync(
    runner: &dyn CommandRunner,
    repo_dir: &Path,
    home_dir: &Path,
    state_dir: &Path,
    machine_id: &str,
    dry_run: bool,
    yes: bool,
    only: Option<&str>,
    interactive: bool,
) -> Result<()> {
    let state_path = state_dir.join("state.json");
    let local_overrides = load_local_overrides(&state_dir.join("local.toml"))?;
    let mut resolved =
        resolve_machine_from_repo(repo_dir, machine_id, None, &local_overrides.vars)?;
    resolved.secrets_config.merge_from(&local_overrides.secrets);
    let mut local_state = LocalState::load(&state_path)?;
    let providers = default_provider_registry(None, None);
    let git_state = git_ops::inspect_git(runner, repo_dir);

    // Keep dry-run strictly non-interactive (never invokes pass-cli or decrypts .age files).
    let secrets: Arc<dyn SecretResolver> = if dry_run {
        Arc::new(PlaceholderSecretResolver)
    } else {
        let pass_resolver: Arc<dyn SecretResolver> = Arc::new(ProtonPassResolver::new(Arc::new(
            SystemCommandRunner::default(),
        )));
        Arc::new(CompositeSecretResolver::new(
            pass_resolver,
            resolved.secrets_config.clone(),
            home_dir.to_path_buf(),
        ))
    };

    let ctx = ProviderContext {
        repo_dir,
        home_dir,
        state_dir,
        facts: &resolved.facts,
        vars: &resolved.vars,
        aur_helper: &resolved.aur_helper,
        runner,
        secrets,
        yes,
        dry_run,
        interactive,
        read_only: dry_run,
    };

    let plan = build_plan(&ctx, &resolved, &local_state, &providers, only)?;
    print_plan(&plan);

    let mutating = plan.mutating_count();
    let recording = plan
        .items
        .iter()
        .filter(|i| i.action().kind == PlannedActionKind::RecordPreExisting)
        .count();

    if mutating == 0 && recording == 0 {
        println!("already converged.");
        return Ok(());
    }
    if dry_run {
        println!("dry-run: {mutating} mutating action(s) planned; no changes made.");
        return Ok(());
    }
    if mutating > 0
        && !yes
        && interactive
        && !confirm_prompt(&format!("Apply {mutating} planned action(s)?"))?
    {
        println!("sync cancelled.");
        return Ok(());
    }

    let elev_opts = WorkerClientOptions {
        repo_dir: repo_dir.to_path_buf(),
        home_dir: home_dir.to_path_buf(),
        state_dir: state_dir.to_path_buf(),
        machine_id: machine_id.to_string(),
        aur_helper: resolved.aur_helper.clone(),
        yes,
        interactive,
    };
    let report = execute_plan(
        &ctx,
        &plan,
        &mut local_state,
        &state_path,
        &providers,
        &SyncOptions {
            machine_id: machine_id.to_string(),
            dry_run,
            yes,
            only: only.map(str::to_string),
            is_elevated: is_process_elevated(),
            repo_commit: git_state.commit,
        },
        || open_elevated_session(&elev_opts),
    )?;

    for res in &report.results {
        match &res.outcome {
            dmc_core::ApplyOutcome::Changed {
                message,
                backup_path,
                ..
            } => {
                if let Some(b) = backup_path {
                    println!("  ok  {message} (backup: {b})");
                } else {
                    println!("  ok  {message}");
                }
            }
            dmc_core::ApplyOutcome::Unchanged { message, .. } => println!("  eq  {message}"),
            dmc_core::ApplyOutcome::Pruned { message } => println!("  rm  {message}"),
            dmc_core::ApplyOutcome::Skipped { message } => println!("  sk  {message}"),
        }
    }
    for hr in &report.hook_results {
        match &hr.outcome {
            dmc_core::ApplyOutcome::Changed { message, .. } => println!("  hk  {message}"),
            dmc_core::ApplyOutcome::Skipped { message } => println!("  sk  {message}"),
            _ => {}
        }
    }
    for err in &report.errors {
        eprintln!("  err {err}");
    }
    if !report.is_ok() {
        bail!("sync finished with {} error(s)", report.errors.len());
    }
    Ok(())
}

fn cmd_diff(
    runner: &dyn CommandRunner,
    repo_dir: &Path,
    home_dir: &Path,
    state_dir: &Path,
    machine_id: &str,
    only: Option<&str>,
) -> Result<()> {
    let local_vars = load_local_vars(&state_dir.join("local.toml"))?;
    let resolved = resolve_machine_from_repo(repo_dir, machine_id, None, &local_vars)?;
    let local_state = LocalState::load(&state_dir.join("state.json"))?;
    let providers = default_provider_registry(None, None);
    let ctx = ProviderContext {
        repo_dir,
        home_dir,
        state_dir,
        facts: &resolved.facts,
        vars: &resolved.vars,
        aur_helper: &resolved.aur_helper,
        runner,
        secrets: Arc::new(PlaceholderSecretResolver),
        yes: false,
        dry_run: true,
        interactive: false,
        read_only: true,
    };
    let plan = build_plan(&ctx, &resolved, &local_state, &providers, only)?;
    print_plan(&plan);
    Ok(())
}

fn print_status(status: &SyncStatus, format: StatusFormat) -> Result<()> {
    match format {
        StatusFormat::Human => println!("{}", status.format_human()),
        StatusFormat::Json => println!("{}", serde_json::to_string_pretty(status)?),
        StatusFormat::Waybar => println!("{}", status.format_waybar()),
        StatusFormat::Prompt => {
            let p = status.format_prompt();
            if !p.is_empty() {
                println!("{p}");
            }
        }
    }
    Ok(())
}

fn cmd_status(
    runner: &dyn CommandRunner,
    repo_dir: &Path,
    home_dir: &Path,
    state_dir: &Path,
    configured_machine: Option<&str>,
    format: StatusFormat,
) -> Result<()> {
    let status =
        monitor::compute_sync_status(runner, repo_dir, home_dir, state_dir, configured_machine);
    print_status(&status, format)
}

fn cmd_tray_subcommand(
    runner: &dyn CommandRunner,
    repo_dir: &Path,
    home_dir: &Path,
    state_dir: &Path,
    configured_machine: Option<&str>,
    action: TrayCommands,
) -> Result<()> {
    let cfg = LocalConfig::load(state_dir).unwrap_or_default();
    match action {
        TrayCommands::Check {
            if_unpaused,
            format,
        } => match monitor::run_drift_check(
            runner,
            repo_dir,
            home_dir,
            state_dir,
            configured_machine,
            if_unpaused,
        )? {
            Some(status) => print_status(&status, format),
            None => {
                if matches!(format, StatusFormat::Human) {
                    println!("drift checks are paused; skipped");
                }
                Ok(())
            }
        },
        TrayCommands::Status { format } => {
            let mstate = MonitorState::load(state_dir, cfg.check_interval_minutes)?;
            let cached = monitor::load_cached_status(state_dir);
            if matches!(format, StatusFormat::Json) {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "paused": mstate.paused,
                        "paused_at": mstate.paused_at,
                        "check_interval_minutes": mstate.check_interval_minutes,
                        "last_status": cached,
                    }))?
                );
            } else {
                println!(
                    "tray checks: {} (interval: {}m)",
                    if mstate.paused { "paused" } else { "active" },
                    mstate.check_interval_minutes
                );
                if let Some(status) = cached {
                    print_status(&status, format)?;
                } else {
                    println!("last status: <none yet; run `dmc tray check`>");
                }
            }
            Ok(())
        }
        TrayCommands::Pause => {
            let mut mstate = MonitorState::load(state_dir, cfg.check_interval_minutes)?;
            mstate.set_paused(true);
            mstate.save_atomic(state_dir)?;
            println!("paused background drift checks");
            Ok(())
        }
        TrayCommands::Resume => {
            let mut mstate = MonitorState::load(state_dir, cfg.check_interval_minutes)?;
            mstate.set_paused(false);
            mstate.save_atomic(state_dir)?;
            println!("resumed background drift checks");
            Ok(())
        }
        TrayCommands::Install {
            interval_minutes,
            dry_run,
        } => {
            let mstate = MonitorState::load(state_dir, cfg.check_interval_minutes)?;
            let interval = interval_minutes.unwrap_or(mstate.check_interval_minutes);
            let spec = SchedulerSpec {
                exe_path: std::env::current_exe().context("failed to determine dmc executable")?,
                repo_dir: Some(repo_dir.to_path_buf()),
                state_dir: Some(state_dir.to_path_buf()),
                machine_id: configured_machine.map(str::to_string),
                interval_minutes: interval,
            };
            let target = SchedulerTarget::host_default()?;
            let steps =
                monitor::install_scheduler(runner, home_dir, state_dir, target, &spec, dry_run)?;
            for step in steps {
                println!("{step}");
            }
            Ok(())
        }
        TrayCommands::Uninstall => {
            let target = SchedulerTarget::host_default()?;
            let steps = monitor::uninstall_scheduler(runner, home_dir, state_dir, target)?;
            for step in steps {
                println!("{step}");
            }
            Ok(())
        }
        TrayCommands::Render {
            target,
            interval_minutes,
        } => {
            let spec = SchedulerSpec {
                exe_path: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("dmc")),
                repo_dir: Some(repo_dir.to_path_buf()),
                state_dir: Some(state_dir.to_path_buf()),
                machine_id: configured_machine.map(str::to_string),
                interval_minutes,
            };
            match target {
                TrayTargetArg::Linux => {
                    let files = monitor::render_linux_scheduler(&spec)?;
                    println!("# {SYSTEMD_SERVICE}\n{}", files.service);
                    println!("# {SYSTEMD_TIMER}\n{}", files.timer);
                    println!("# {XDG_AUTOSTART}\n{}", files.tray_desktop);
                }
                TrayTargetArg::Windows => {
                    let win = monitor::render_windows_autostart(&spec)?;
                    print!("# {}\n{}", win.shortcut_name, win.format_display());
                }
            }
            Ok(())
        }
    }
}

const SYSTEMD_SERVICE: &str = monitor::SYSTEMD_SERVICE_NAME;
const SYSTEMD_TIMER: &str = monitor::SYSTEMD_TIMER_NAME;
const XDG_AUTOSTART: &str = monitor::XDG_AUTOSTART_NAME;

fn cmd_edit(
    runner: &dyn CommandRunner,
    repo_dir: &Path,
    home_dir: &Path,
    state_dir: &Path,
    machine_id: &str,
    path: &str,
    interactive: bool,
) -> Result<()> {
    let local_vars = load_local_vars(&state_dir.join("local.toml"))?;
    let resolved = resolve_machine_from_repo(repo_dir, machine_id, None, &local_vars)?;
    let norm = normalize_target_path(path)?;
    let id = ResourceId::new("dotfile", &norm);
    let Some(DesiredResource::Dotfile(df)) =
        resolved.resources.iter().find(|r| r.resource_id() == id)
    else {
        bail!("managed dotfile '{norm}' not found for machine '{machine_id}'");
    };
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| {
            if cfg!(windows) {
                "notepad".to_string()
            } else {
                "vi".to_string()
            }
        });
    let status = Command::new(&editor)
        .arg(&df.source_path)
        .status()
        .with_context(|| format!("failed to launch editor '{editor}'"))?;
    if !status.success() {
        bail!("editor exited with non-zero status");
    }
    if interactive && confirm_prompt("Apply updated dotfile now?")? {
        cmd_sync(
            runner,
            repo_dir,
            home_dir,
            state_dir,
            machine_id,
            false,
            false,
            Some("dotfile"),
            interactive,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_upgrade(
    runner: &dyn CommandRunner,
    repo_dir: &Path,
    home_dir: &Path,
    state_dir: &Path,
    machine_id: &str,
    yes: bool,
    only: Option<&str>,
    interactive: bool,
) -> Result<()> {
    let local_vars = load_local_vars(&state_dir.join("local.toml"))?;
    let resolved = resolve_machine_from_repo(repo_dir, machine_id, None, &local_vars)?;
    let providers = default_provider_registry(None, None);
    let ctx = ProviderContext {
        repo_dir,
        home_dir,
        state_dir,
        facts: &resolved.facts,
        vars: &resolved.vars,
        aur_helper: &resolved.aur_helper,
        runner,
        secrets: Arc::new(PlaceholderSecretResolver),
        yes,
        dry_run: false,
        interactive,
        read_only: false,
    };

    let mut session: Option<Box<dyn dmc_core::ElevationSession>> = None;
    let elevated_providers = ["pacman", "choco", "apt", "dnf"];
    let order = [
        "pacman",
        "aur",
        "apt",
        "dnf",
        "flatpak",
        "winget",
        "scoop",
        "choco",
        "brew",
        "mise",
        "rustup-toolchain",
        "uv",
        "npm",
        "pnpm",
    ];
    for pname in order {
        if let Some(filter) = only {
            let matches = filter == pname || (filter == "rustup" && pname == "rustup-toolchain");
            if !matches {
                continue;
            }
        }
        let Some(provider) = providers.get(pname) else {
            continue;
        };
        let bin = match pname {
            "aur" => resolved.aur_helper.as_str(),
            "apt" => "apt-get",
            "rustup-toolchain" => "rustup",
            other => other,
        };
        if runner.which(bin).is_none() {
            continue;
        }
        if elevated_providers.contains(&pname) && !is_process_elevated() {
            if session.is_none() {
                session = Some(open_elevated_session(&WorkerClientOptions {
                    repo_dir: repo_dir.to_path_buf(),
                    home_dir: home_dir.to_path_buf(),
                    state_dir: state_dir.to_path_buf(),
                    machine_id: machine_id.to_string(),
                    aur_helper: resolved.aur_helper.clone(),
                    yes,
                    interactive,
                })?);
            }
            let resp = session
                .as_mut()
                .unwrap()
                .execute(&dmc_core::WorkerRequest::Upgrade {
                    provider: pname.to_string(),
                    yes,
                })?;
            match resp {
                dmc_core::WorkerResponse::Completed { outcome } => match *outcome {
                    dmc_core::ApplyOutcome::Unchanged { message, .. }
                    | dmc_core::ApplyOutcome::Changed { message, .. } => println!("ok: {message}"),
                    _ => {}
                },
                dmc_core::WorkerResponse::Error { message } => {
                    bail!("{pname} upgrade failed: {message}")
                }
                dmc_core::WorkerResponse::Ack => {}
            }
        } else if let Some(msg) = provider.upgrade(&ctx)? {
            println!("ok: {msg}");
        }
    }
    if let Some(mut sess) = session {
        let _ = sess.shutdown();
    }
    Ok(())
}

fn cmd_doctor(
    runner: &dyn CommandRunner,
    repo_dir: &Path,
    home_dir: &Path,
    state_dir: &Path,
    configured_machine: Option<&str>,
) -> Result<()> {
    println!(
        "repo dir: {} (exists: {})",
        repo_dir.display(),
        repo_dir.exists()
    );
    println!("state dir: {}", state_dir.display());
    println!("machine: {}", configured_machine.unwrap_or("<not set>"));
    println!(
        "git: {}",
        if runner.which("git").is_some() {
            "found"
        } else {
            "MISSING"
        }
    );
    if is_process_elevated() {
        println!("elevation: WARNING (running dmc elevated; run as normal user per ADR 0005)");
    } else {
        println!("elevation: unprivileged (ok)");
    }

    let state_path = state_dir.join("state.json");
    match LocalState::load(&state_path) {
        Ok(local_state) => println!(
            "local state: ok ({} tracked resource(s))",
            local_state.resources.len()
        ),
        Err(err) => println!("local state: ERROR ({err})"),
    }

    if repo_dir.exists() {
        let v = validate_repo(repo_dir, &ValidationOptions::default());
        println!(
            "validate: {} ({} error(s), {} warning(s))",
            if v.is_ok() { "ok" } else { "ERROR" },
            v.error_count(),
            v.warning_count()
        );
    }

    let facts = MachineFacts::detect(configured_machine.unwrap_or("doctor"), Vec::new());
    let vars = facts.to_vars_map();
    let ctx = ProviderContext {
        repo_dir,
        home_dir,
        state_dir,
        facts: &facts,
        vars: &vars,
        aur_helper: "paru",
        runner,
        secrets: Arc::new(PlaceholderSecretResolver),
        yes: false,
        dry_run: true,
        interactive: false,
        read_only: true,
    };
    let pass_health = ProtonPassResolver::health_check(runner);
    println!(
        "secrets pass-cli: {} ({})",
        if pass_health.available {
            "available"
        } else {
            "unavailable"
        },
        pass_health.detail
    );
    let mut declared_providers = std::collections::BTreeSet::new();
    if let Some(machine_id) = configured_machine
        && repo_dir.exists()
    {
        let local_vars = load_local_vars(&state_dir.join("local.toml")).unwrap_or_default();
        if let Ok(resolved) = resolve_machine_from_repo(repo_dir, machine_id, None, &local_vars) {
            for res in &resolved.resources {
                declared_providers.insert(res.provider().to_string());
            }
        }
    }
    let providers = default_provider_registry(None, None);
    for provider in providers.values() {
        let pid = provider.id();
        if matches!(pid, "scoop" | "scoop-bucket" | "choco") {
            let bin = if pid == "choco" { "choco" } else { "scoop" };
            if runner.which(bin).is_none() && !declared_providers.contains(pid) {
                continue;
            }
        }
        let h = provider.health_check(&ctx);
        println!(
            "provider {}: {} ({})",
            h.provider,
            if h.available {
                "available"
            } else {
                "unavailable"
            },
            h.detail
        );
    }
    Ok(())
}

fn print_plan(plan: &SyncPlan) {
    for item in &plan.items {
        let a = item.action();
        if a.kind == PlannedActionKind::Noop {
            continue;
        }
        let elev = if a.elevated { " [elevated]" } else { "" };
        println!(
            "{} {}{} — {}",
            a.kind.symbol(),
            a.resource_id,
            elev,
            a.reason
        );
        if let Some(diff) = &a.diff {
            println!("{diff}");
        }
    }
    for h in &plan.hooks {
        let elev = if h.hook.elevated { " [elevated]" } else { "" };
        let triggers = h
            .triggered_by
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        println!("~ hook:{}{elev} — on_change({triggers})", h.hook.name);
    }
    for skipped in &plan.skipped_pre_existing_orphans {
        println!("  keep {skipped} (pre-existing, never pruned)");
    }
}

fn confirm_prompt(question: &str) -> Result<bool> {
    eprint!("{question} [y/N]: ");
    io::stderr().flush()?;
    let mut line = String::new();
    if io::stdin().read_line(&mut line)? == 0 {
        return Ok(false);
    }
    let ans = line.trim().to_ascii_lowercase();
    Ok(ans == "y" || ans == "yes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_elevated_worker_flags_matching_elevation_client() {
        let cli = Cli::try_parse_from([
            "dmc",
            "__elevated-worker",
            "--endpoint",
            "/tmp/worker.sock",
            "--token-file",
            "/tmp/token",
            "--repo-dir",
            "/home/alice/.dmc/repo",
            "--home-dir",
            "/home/alice",
            "--state-dir",
            "/home/alice/.local/share/dmc",
            "--machine-id",
            "laptop-linux",
            "--aur-helper",
            "paru",
        ])
        .expect("elevated-worker invocation must parse all client flags");
        assert_eq!(cli.repo_dir, Some(PathBuf::from("/home/alice/.dmc/repo")));
        assert_eq!(
            cli.state_dir,
            Some(PathBuf::from("/home/alice/.local/share/dmc"))
        );
        match cli.command {
            Commands::ElevatedWorker {
                endpoint,
                token_file,
                home_dir,
                machine_id,
                aur_helper,
            } => {
                assert_eq!(endpoint, "/tmp/worker.sock");
                assert_eq!(token_file, PathBuf::from("/tmp/token"));
                assert_eq!(home_dir, Some(PathBuf::from("/home/alice")));
                assert_eq!(machine_id.as_deref(), Some("laptop-linux"));
                assert_eq!(aur_helper, "paru");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parses_self_update_channel_flags_and_rejects_conflicts() {
        let nightly = Cli::try_parse_from(["dmc", "self-update", "--nightly"]).unwrap();
        assert!(matches!(
            nightly.command,
            Commands::SelfUpdate {
                nightly: true,
                stable: false,
                ..
            }
        ));
        let stable = Cli::try_parse_from(["dmc", "self-update", "--stable"]).unwrap();
        assert!(matches!(
            stable.command,
            Commands::SelfUpdate {
                nightly: false,
                stable: true,
                ..
            }
        ));
        assert!(Cli::try_parse_from(["dmc", "self-update", "--nightly", "--stable"]).is_err());
        assert!(
            Cli::try_parse_from(["dmc", "self-update", "--nightly", "--version", "0.1.0"]).is_err()
        );
    }
}
