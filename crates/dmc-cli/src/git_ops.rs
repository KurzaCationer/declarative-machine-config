use std::path::Path;

use dmc_core::command::{CommandRunner, CommandSpec};

#[derive(Debug, Clone, Default)]
pub struct GitState {
    pub is_repo: bool,
    pub commit: Option<String>,
    pub dirty: bool,
    pub behind_commits: u32,
}

/// Inspect local git status strictly read-only (never fetches or modifies working tree).
pub fn inspect_git(runner: &dyn CommandRunner, repo_dir: &Path) -> GitState {
    if !repo_dir.join(".git").exists() {
        return GitState::default();
    }
    let repo_str = repo_dir.to_string_lossy().into_owned();
    let commit = runner
        .run(&CommandSpec::new(
            "git",
            ["-C", &repo_str, "rev-parse", "--short", "HEAD"],
        ))
        .ok()
        .filter(|o| o.success())
        .map(|o| o.stdout.trim().to_string())
        .filter(|s| !s.is_empty());

    let dirty = runner
        .run(&CommandSpec::new(
            "git",
            ["-C", &repo_str, "status", "--porcelain"],
        ))
        .ok()
        .filter(|o| o.success())
        .is_some_and(|o| !o.stdout.trim().is_empty());

    let behind_commits = runner
        .run(&CommandSpec::new(
            "git",
            ["-C", &repo_str, "rev-list", "--count", "HEAD..@{u}"],
        ))
        .ok()
        .filter(|o| o.success())
        .and_then(|o| o.stdout.trim().parse::<u32>().ok())
        .unwrap_or(0);

    GitState {
        is_repo: true,
        commit,
        dirty,
        behind_commits,
    }
}

/// Fast-forward pull when the local repo checkout is clean and has an upstream configured.
pub fn pull_ff_only_if_clean(runner: &dyn CommandRunner, repo_dir: &Path) -> Option<String> {
    let state = inspect_git(runner, repo_dir);
    if !state.is_repo {
        return None;
    }
    if state.dirty {
        return Some(
            "local state repository has uncommitted changes; applying working tree without pulling"
                .to_string(),
        );
    }
    let repo_str = repo_dir.to_string_lossy().into_owned();
    let has_upstream = runner
        .run(&CommandSpec::new(
            "git",
            ["-C", &repo_str, "rev-parse", "--abbrev-ref", "@{u}"],
        ))
        .ok()
        .is_some_and(|o| o.success());
    if !has_upstream {
        return None;
    }
    match runner.run(&CommandSpec::new(
        "git",
        ["-C", &repo_str, "pull", "--ff-only"],
    )) {
        Ok(o) if o.success() => Some("pulled latest commits (ff-only)".to_string()),
        Ok(o) => Some(format!(
            "notice: git pull --ff-only skipped ({})",
            o.stderr.trim()
        )),
        Err(e) => Some(format!("notice: git pull --ff-only failed ({e})")),
    }
}
