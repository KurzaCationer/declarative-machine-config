use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use dmc_core::command::CommandRunner;
use dmc_core::engine::{
    SyncOptions, SyncPlan, build_destroy_plan, execute_destroy_plan,
    is_known_provider_or_group_filter,
};
use dmc_core::model::MachineFacts;
use dmc_core::provider::{PlannedActionKind, ProviderContext};
use dmc_core::resolver::{load_local_vars, resolve_machine_from_repo};
use dmc_core::secrets::PlaceholderSecretResolver;
use dmc_core::state::LocalState;
use dmc_providers::{
    WorkerClientOptions, default_provider_registry, is_process_elevated, open_elevated_session,
};

use crate::confirm_prompt;
use crate::git_ops;
use crate::monitor::{self, SchedulerTarget};

const REMOVABLE_STATE_FILES: [&str; 4] =
    ["state.json", "config.toml", "monitor.json", "status.json"];
const REMOVABLE_STATE_DIRS: [&str; 2] = ["scheduler", "base"];

pub struct DestroyOptions<'a> {
    pub dry_run: bool,
    pub yes: bool,
    pub only: Option<&'a str>,
    pub keep_repo: bool,
    pub interactive: bool,
    pub state_dir_overridden: bool,
    pub configured_machine: Option<&'a str>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct StateCleanupReport {
    removed_any: bool,
    removed_state_dir: bool,
    preserved_local_toml: Option<PathBuf>,
    preserved_backups_dir: Option<PathBuf>,
}

pub fn cmd_destroy(
    runner: &dyn CommandRunner,
    repo_dir: &Path,
    home_dir: &Path,
    state_dir: &Path,
    opts: &DestroyOptions<'_>,
) -> Result<()> {
    let state_path = state_dir.join("state.json");
    let mut local_state = LocalState::load(&state_path)?;
    let providers = default_provider_registry(None, None);

    let effective_machine = opts
        .configured_machine
        .or(local_state.machine_id.as_deref())
        .map(str::to_string);
    let local_vars = load_local_vars(&state_dir.join("local.toml")).unwrap_or_default();
    let resolved_opt = effective_machine
        .as_deref()
        .filter(|_| repo_dir.exists())
        .and_then(|mid| resolve_machine_from_repo(repo_dir, mid, None, &local_vars).ok());

    if let Some(filter) = opts.only
        && resolved_opt.is_none()
        && !is_known_provider_or_group_filter(filter, &providers)
    {
        bail!(
            "cannot filter by feature '{filter}' because the State Repository or Machine manifest could not be loaded (omit --only or pass a provider name such as 'dotfile' or 'winget')"
        );
    }

    let facts = resolved_opt
        .as_ref()
        .map(|r| r.facts.clone())
        .unwrap_or_else(|| {
            MachineFacts::detect(
                effective_machine.as_deref().unwrap_or("destroy"),
                Vec::new(),
            )
        });
    let vars = resolved_opt
        .as_ref()
        .map(|r| r.vars.clone())
        .unwrap_or_else(|| facts.to_vars_map());
    let aur_helper = resolved_opt
        .as_ref()
        .map(|r| r.aur_helper.clone())
        .unwrap_or_else(|| detect_aur_helper(runner));

    let plan = build_destroy_plan(&local_state, &providers, resolved_opt.as_ref(), opts.only)?;

    let is_full_destroy = opts.only.is_none();
    let will_uninstall_tray = is_full_destroy
        && monitor::is_autostart_present(home_dir, state_dir, opts.state_dir_overridden);
    let will_delete_repo = is_full_destroy && !opts.keep_repo && repo_dir.exists();
    let repo_warnings = if will_delete_repo {
        git_ops::inspect_repo_deletion_warnings(runner, repo_dir)
    } else {
        Vec::new()
    };
    let will_clean_state = is_full_destroy && has_removable_state_files(state_dir);

    let mutating_resources = plan.mutating_count();
    let pre_existing_count = plan.skipped_pre_existing_orphans.len();

    if mutating_resources == 0
        && pre_existing_count == 0
        && !will_uninstall_tray
        && !will_delete_repo
        && !will_clean_state
    {
        println!("nothing to destroy.");
        return Ok(());
    }

    print_destroy_plan(
        &plan,
        repo_dir,
        state_dir,
        will_uninstall_tray,
        will_delete_repo,
        &repo_warnings,
        will_clean_state,
    );

    if opts.dry_run {
        println!(
            "dry-run: {} resource(s) to remove/restore{}; no changes made.",
            mutating_resources,
            dry_run_extras_summary(will_uninstall_tray, will_delete_repo, will_clean_state)
        );
        return Ok(());
    }

    if !opts.yes && !opts.interactive {
        bail!(
            "refusing to destroy in non-interactive mode without --yes (use --dry-run to preview)"
        );
    }

    if will_delete_repo {
        validate_safe_delete_dir(repo_dir, home_dir, "local State Repository")?;
    }
    if will_clean_state {
        validate_safe_delete_dir(state_dir, home_dir, "local state directory")?;
    }

    if !opts.yes {
        let prompt = build_confirm_message(
            mutating_resources,
            pre_existing_count,
            will_uninstall_tray,
            will_delete_repo,
            will_clean_state,
        );
        if !confirm_prompt(&prompt)? {
            println!("destroy cancelled.");
            return Ok(());
        }
    }

    #[cfg(windows)]
    if will_delete_repo {
        check_repo_delete_access(repo_dir)?;
    }

    let ctx = ProviderContext {
        repo_dir,
        home_dir,
        state_dir,
        facts: &facts,
        vars: &vars,
        aur_helper: &aur_helper,
        runner,
        secrets: Arc::new(PlaceholderSecretResolver),
        yes: opts.yes,
        dry_run: false,
        interactive: opts.interactive,
        read_only: false,
    };

    let elev_opts = WorkerClientOptions {
        repo_dir: repo_dir.to_path_buf(),
        home_dir: home_dir.to_path_buf(),
        state_dir: state_dir.to_path_buf(),
        machine_id: effective_machine.unwrap_or_else(|| "destroy".to_string()),
        aur_helper: aur_helper.clone(),
        yes: opts.yes,
        interactive: opts.interactive,
    };

    let report = execute_destroy_plan(
        &ctx,
        &plan,
        &mut local_state,
        &state_path,
        &providers,
        &SyncOptions {
            machine_id: elev_opts.machine_id.clone(),
            dry_run: false,
            yes: opts.yes,
            only: opts.only.map(str::to_string),
            is_elevated: is_process_elevated(),
            repo_commit: None,
        },
        || open_elevated_session(&elev_opts),
    )?;

    for res in &report.results {
        match &res.outcome {
            dmc_core::ApplyOutcome::Pruned { message } => println!("  rm  {message}"),
            dmc_core::ApplyOutcome::Unchanged { message, .. } => println!("  eq  {message}"),
            dmc_core::ApplyOutcome::Skipped { message } => println!("  sk  {message}"),
            dmc_core::ApplyOutcome::Changed { message, .. } => println!("  ok  {message}"),
        }
    }
    for err in &report.errors {
        eprintln!("  err {err}");
    }
    if !report.is_ok() {
        if is_full_destroy {
            bail!(
                "destroy finished with {} error(s); preserved local state and repository so you can fix the error(s) and re-run `dmc destroy`",
                report.errors.len()
            );
        }
        bail!("destroy finished with {} error(s)", report.errors.len());
    }

    if !is_full_destroy {
        monitor::refresh_status_best_effort(
            runner,
            repo_dir,
            home_dir,
            state_dir,
            opts.configured_machine,
        );
        return Ok(());
    }

    if will_uninstall_tray && let Ok(target) = SchedulerTarget::host_default() {
        let steps = monitor::uninstall_scheduler(runner, home_dir, state_dir, target)?;
        for step in steps {
            println!("  rm  tray: {step}");
        }
    }

    if will_delete_repo {
        remove_dir_all_force(repo_dir)?;
        println!(
            "  rm  deleted local State Repository {}",
            repo_dir.display()
        );
        let default_parent = home_dir.join(".dmc");
        if repo_dir == default_parent.join("repo") {
            let _ = std::fs::remove_dir(&default_parent);
        }
    }

    let cleanup = clean_state_dir(state_dir)?;
    if cleanup.removed_any {
        if cleanup.removed_state_dir {
            println!(
                "  rm  removed local state directory {}",
                state_dir.display()
            );
        } else {
            println!("  rm  cleared local dmc state in {}", state_dir.display());
        }
    }
    if let Some(local_toml) = cleanup.preserved_local_toml {
        println!(
            "  note: preserved machine-local overrides at {} (remove manually if no longer needed)",
            local_toml.display()
        );
    }
    if let Some(backups_dir) = cleanup.preserved_backups_dir {
        println!(
            "  note: preserved pre-overwrite backup(s) at {} (remove manually if no longer needed)",
            backups_dir.display()
        );
    }

    if opts.keep_repo && repo_dir.exists() {
        println!(
            "destroyed dmc installation (kept State Repository at {}); run `dmc init` to start fresh.",
            repo_dir.display()
        );
    } else {
        println!("destroyed dmc installation; run `dmc init` to start fresh.");
    }
    Ok(())
}

fn detect_aur_helper(runner: &dyn CommandRunner) -> String {
    if runner.which("paru").is_some() {
        "paru".to_string()
    } else if runner.which("yay").is_some() {
        "yay".to_string()
    } else {
        "paru".to_string()
    }
}

fn print_destroy_plan(
    plan: &SyncPlan,
    repo_dir: &Path,
    state_dir: &Path,
    will_uninstall_tray: bool,
    will_delete_repo: bool,
    repo_warnings: &[String],
    will_clean_state: bool,
) {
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
    }
    for skipped in &plan.skipped_pre_existing_orphans {
        println!("  keep {skipped} (pre-existing, preserved)");
    }
    if will_uninstall_tray {
        println!("- tray autostart — remove background drift checks and login autostart");
    }
    if will_delete_repo {
        println!(
            "- repo {} — delete local State Repository checkout",
            repo_dir.display()
        );
        for warning in repo_warnings {
            eprintln!("  WARNING: {warning}");
        }
    }
    if will_clean_state {
        println!(
            "- state {} — clear local dmc state and machine configuration",
            state_dir.display()
        );
    }
}

fn dry_run_extras_summary(
    will_uninstall_tray: bool,
    will_delete_repo: bool,
    will_clean_state: bool,
) -> String {
    let mut extras = Vec::new();
    if will_uninstall_tray {
        extras.push("uninstall tray autostart");
    }
    if will_delete_repo {
        extras.push("delete local State Repository");
    }
    if will_clean_state {
        extras.push("clear local state");
    }
    if extras.is_empty() {
        String::new()
    } else {
        format!(", plus {}", extras.join(", "))
    }
}

fn build_confirm_message(
    mutating_resources: usize,
    pre_existing_count: usize,
    will_uninstall_tray: bool,
    will_delete_repo: bool,
    will_clean_state: bool,
) -> String {
    let mut parts = Vec::new();
    if mutating_resources > 0 {
        parts.push(format!("remove/restore {mutating_resources} resource(s)"));
    } else if pre_existing_count > 0 {
        parts.push(format!(
            "untrack {pre_existing_count} pre-existing resource(s)"
        ));
    }
    if will_uninstall_tray {
        parts.push("uninstall tray autostart".to_string());
    }
    if will_delete_repo {
        parts.push("delete the local State Repository".to_string());
    }
    if will_clean_state {
        parts.push("clear local dmc state".to_string());
    }
    format!("Proceed to {}?", parts.join(", "))
}

fn has_removable_state_files(state_dir: &Path) -> bool {
    REMOVABLE_STATE_FILES
        .iter()
        .any(|f| state_dir.join(f).exists())
        || REMOVABLE_STATE_DIRS
            .iter()
            .any(|d| state_dir.join(d).exists())
}

fn clean_state_dir(state_dir: &Path) -> Result<StateCleanupReport> {
    let mut report = StateCleanupReport::default();
    if !state_dir.exists() {
        return Ok(report);
    }
    for file in REMOVABLE_STATE_FILES {
        let path = state_dir.join(file);
        if std::fs::symlink_metadata(&path).is_ok() {
            remove_dir_all_force(&path)?;
            report.removed_any = true;
        }
    }
    for dir in REMOVABLE_STATE_DIRS {
        let path = state_dir.join(dir);
        if std::fs::symlink_metadata(&path).is_ok() {
            remove_dir_all_force(&path)?;
            report.removed_any = true;
        }
    }

    let local_toml = state_dir.join("local.toml");
    if local_toml.exists() {
        report.preserved_local_toml = Some(local_toml);
    }
    let backups_dir = state_dir.join("backups");
    if backups_dir.is_dir()
        && std::fs::read_dir(&backups_dir).is_ok_and(|mut it| it.next().is_some())
    {
        report.preserved_backups_dir = Some(backups_dir);
    } else if backups_dir.is_dir() {
        let _ = std::fs::remove_dir(&backups_dir);
    }

    if std::fs::read_dir(state_dir).is_ok_and(|mut it| it.next().is_none())
        && std::fs::remove_dir(state_dir).is_ok()
    {
        report.removed_state_dir = true;
    }

    Ok(report)
}

fn validate_safe_delete_dir(target: &Path, home_dir: &Path, label: &str) -> Result<()> {
    let meta = match std::fs::symlink_metadata(target) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("failed to inspect {}", target.display())),
    };

    let canon_home = std::fs::canonicalize(home_dir).unwrap_or_else(|_| home_dir.to_path_buf());
    if meta.file_type().is_symlink() {
        if target == home_dir || target == canon_home {
            bail!(
                "refusing to delete {label} at {}: path points to the home directory",
                target.display()
            );
        }
        return Ok(());
    }

    let canon_target = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    if canon_target.parent().is_none() {
        bail!(
            "refusing to delete {label} at {}: path is a filesystem root",
            target.display()
        );
    }
    if canon_target == canon_home || canon_home.starts_with(&canon_target) {
        bail!(
            "refusing to delete {label} at {}: path is the home directory or an ancestor of it",
            target.display()
        );
    }
    if let Ok(cwd) = std::env::current_dir() {
        let canon_cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);
        if canon_cwd.starts_with(&canon_target) {
            bail!(
                "refusing to delete {label} at {} because the current working directory is inside it; change directory and re-run `dmc destroy`",
                target.display()
            );
        }
    }
    Ok(())
}

#[cfg(windows)]
fn check_repo_delete_access(path: &Path) -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    // Probe the checkout itself before uninstalling resources. Opening with
    // DELETE access checks sharing without marking anything for deletion.
    retry_sharing_violation(path, || {
        std::fs::OpenOptions::new()
            .access_mode(DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .map(drop)
    })
    .with_context(|| format!("cannot delete State Repository {}", path.display()))
}

#[cfg(windows)]
fn retry_sharing_violation(
    path: &Path,
    mut operation: impl FnMut() -> io::Result<()>,
) -> Result<()> {
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;

    let mut retries = 10;
    loop {
        match operation() {
            Err(err) if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => {
                if retries == 0 {
                    return Err(err).with_context(|| format!(
                        "{} is in use. Close programs or terminals using this directory and rerun `dmc destroy`",
                        path.display()
                    ));
                }
                retries -= 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            result => return Ok(result?),
        }
    }
}

/// Recursively remove a file or directory, clearing read-only attributes (e.g. Windows `.git` pack
/// files) and never following symlinks outside the target tree.
fn remove_dir_all_force(path: &Path) -> Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("failed to inspect {}", path.display())),
    };

    if meta.file_type().is_symlink() {
        #[cfg(windows)]
        {
            if std::fs::remove_file(path).is_err() {
                std::fs::remove_dir(path)
                    .with_context(|| format!("failed to remove symlink {}", path.display()))?;
            }
        }
        #[cfg(not(windows))]
        {
            std::fs::remove_file(path)
                .with_context(|| format!("failed to remove symlink {}", path.display()))?;
        }
        return Ok(());
    }

    if !meta.is_dir() {
        clear_readonly(path, &meta);
        std::fs::remove_file(path)
            .with_context(|| format!("failed to remove {}", path.display()))?;
        return Ok(());
    }

    clear_readonly(path, &meta);
    for entry in std::fs::read_dir(path)
        .with_context(|| format!("failed to read directory {}", path.display()))?
    {
        let entry = entry.with_context(|| format!("failed to read entry in {}", path.display()))?;
        remove_dir_all_force(&entry.path())?;
    }
    #[cfg(windows)]
    let removed = retry_sharing_violation(path, || std::fs::remove_dir(path));
    #[cfg(not(windows))]
    let removed = std::fs::remove_dir(path);
    removed.with_context(|| format!("failed to remove directory {}", path.display()))?;
    Ok(())
}

fn clear_readonly(path: &Path, meta: &std::fs::Metadata) {
    let mut perms = meta.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = perms.mode();
        let wanted = if meta.is_dir() { 0o700 } else { 0o600 };
        if mode & wanted != wanted {
            perms.set_mode(mode | wanted);
            let _ = std::fs::set_permissions(path, perms);
            return;
        }
    }
    if perms.readonly() {
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = std::fs::set_permissions(path, perms);
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[cfg(windows)]
    #[test]
    fn destroy_detects_a_locked_repo_and_retries_transient_locks() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };

        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&repo)
            .unwrap();
        let err = check_repo_delete_access(&repo).unwrap_err();
        assert!(format!("{err:#}").contains("rerun `dmc destroy`"));
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            drop(lock);
        });
        remove_dir_all_force(&repo).unwrap();
        release.join().unwrap();
        assert!(!repo.exists());
    }

    #[test]
    fn remove_dir_all_force_deletes_readonly_files_without_following_symlinks() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("repo");
        let git_obj = target.join(".git").join("objects").join("pack");
        std::fs::create_dir_all(&git_obj).unwrap();
        let readonly_file = git_obj.join("pack-123.idx");
        std::fs::write(&readonly_file, b"pack-bytes").unwrap();
        let mut perms = std::fs::metadata(&readonly_file).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&readonly_file, perms).unwrap();

        let outside = tmp.path().join("outside.txt");
        std::fs::write(&outside, "keep-me").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, target.join("link.txt")).unwrap();
        }

        remove_dir_all_force(&target).unwrap();
        assert!(!target.exists());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep-me");
    }

    #[test]
    fn validate_safe_delete_dir_rejects_home_ancestors_and_cwd() {
        let tmp = TempDir::new().unwrap();
        let fake_home = tmp.path().join("users").join("alice");
        let safe_repo = fake_home.join(".dmc").join("repo");
        std::fs::create_dir_all(&safe_repo).unwrap();

        assert!(validate_safe_delete_dir(&safe_repo, &fake_home, "repo").is_ok());
        assert!(validate_safe_delete_dir(&fake_home, &fake_home, "repo").is_err());
        assert!(validate_safe_delete_dir(fake_home.parent().unwrap(), &fake_home, "repo").is_err());

        let cwd = std::env::current_dir().unwrap();
        assert!(validate_safe_delete_dir(&cwd, &fake_home, "repo").is_err());
    }

    #[test]
    fn clean_state_dir_removes_managed_metadata_and_preserves_user_files() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(state_dir.join("base")).unwrap();
        std::fs::create_dir_all(state_dir.join("scheduler")).unwrap();
        std::fs::create_dir_all(state_dir.join("backups")).unwrap();
        std::fs::write(state_dir.join("state.json"), "{}").unwrap();
        std::fs::write(state_dir.join("config.toml"), "machine_id = \"m1\"\n").unwrap();
        std::fs::write(state_dir.join("monitor.json"), "{}").unwrap();
        std::fs::write(state_dir.join("status.json"), "{}").unwrap();
        std::fs::write(state_dir.join("base/abc"), "snap").unwrap();
        std::fs::write(state_dir.join("scheduler/dmc-tray.xml"), "<xml/>").unwrap();
        std::fs::write(state_dir.join("local.toml"), "[vars]\nfoo = \"bar\"\n").unwrap();
        std::fs::write(state_dir.join("backups/old.bak"), "backup").unwrap();

        let report = clean_state_dir(&state_dir).unwrap();
        assert!(report.removed_any);
        assert!(!report.removed_state_dir);
        assert!(!state_dir.join("state.json").exists());
        assert!(!state_dir.join("config.toml").exists());
        assert!(!state_dir.join("monitor.json").exists());
        assert!(!state_dir.join("status.json").exists());
        assert!(!state_dir.join("base").exists());
        assert!(!state_dir.join("scheduler").exists());
        assert_eq!(
            report.preserved_local_toml,
            Some(state_dir.join("local.toml"))
        );
        assert_eq!(
            report.preserved_backups_dir,
            Some(state_dir.join("backups"))
        );

        // Removing preserved user files allows cleaning an empty state_dir completely.
        std::fs::remove_file(state_dir.join("local.toml")).unwrap();
        std::fs::remove_dir_all(state_dir.join("backups")).unwrap();
        std::fs::write(state_dir.join("config.toml"), "machine_id = \"m1\"\n").unwrap();
        let report2 = clean_state_dir(&state_dir).unwrap();
        assert!(report2.removed_any);
        assert!(report2.removed_state_dir);
        assert!(!state_dir.exists());
    }
}
