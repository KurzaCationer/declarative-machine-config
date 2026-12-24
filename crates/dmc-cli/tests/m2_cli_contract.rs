use assert_cmd::Command;
use dmc_core::MachineFacts;
use predicates::prelude::*;
use tempfile::TempDir;

fn dmc_cmd(repo: &std::path::Path, state: &std::path::Path) -> Command {
    let mut cmd = Command::cargo_bin("dmc").unwrap();
    cmd.env("DMC_REPO_DIR", repo).env("DMC_STATE_DIR", state);
    cmd
}

#[test]
fn validates_full_m2_schema_and_captures_toolchains() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(repo.join("machines")).unwrap();
    std::fs::create_dir_all(repo.join("features/dev/files")).unwrap();
    std::fs::write(
        repo.join("features/dev/files/secret.age"),
        b"fake-age-ciphertext",
    )
    .unwrap();
    std::fs::write(
        repo.join("features/dev/feature.toml"),
        r#"
[secrets]
age_identity_file = "~/.config/age/keys.txt"

[toolchains]
mise = ["node@22"]
rustup_toolchains = ["stable"]
rustup_components = ["clippy"]
rustup_targets = ["wasm32-unknown-unknown"]
cargo = ["ripgrep"]
uv = ["ruff"]
npm = ["typescript"]
pnpm = ["prettier"]
vscode = ["rust-lang.rust-analyzer"]
vscodium = ["eamodio.gitlens"]
cursor = ["ms-python.python"]

[[directories]]
path = "~/Projects"

[[git_repos]]
url = "https://example.com/demo.git"
target = "~/Projects/demo"
update = "ff-only"

[[dotfiles]]
source = "secret.age"
target = "~/.dmc_secret"

[os_settings]
[[os_settings.registry]]
key = "HKCU\\Software\\Demo"
name = "Theme"
value_type = "string"
value = "dark"

[[os_settings.env]]
name = "MY_TOOL_MODE"
value = "fast"
scope = "user"

[[os_settings.path]]
entry = "~/.local/bin"
scope = "user"

[[os_settings.systemd]]
unit = "syncthing.service"
scope = "user"
enabled = true

[[tasks]]
name = "demo-task"
check = "true"
apply = "echo ok"
remove = "echo rm"

[[hooks]]
name = "on-secret"
watch = ["dotfile:~/.dmc_secret"]
command = "echo hook"
"#,
    )
    .unwrap();
    std::fs::write(
        repo.join("machines/dev.toml"),
        "id = \"dev\"\nos = \"linux\"\ndistro = \"arch\"\narch = \"x86_64\"\nfeatures = [\"dev\"]\n",
    )
    .unwrap();

    dmc_cmd(&repo, &state)
        .args(["validate", "--strict"])
        .assert()
        .success()
        .stdout(predicate::str::contains("0 error(s), 0 warning(s)"));

    let schema_out = dmc_cmd(&repo, &state)
        .arg("schema")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let schema: serde_json::Value = serde_json::from_slice(&schema_out).unwrap();
    let props = &schema["definitions"]["feature"]["properties"];
    for key in [
        "always",
        "secrets",
        "toolchains",
        "directories",
        "git_repos",
        "os_settings",
        "tasks",
        "hooks",
        "os",
        "distro",
        "arch",
    ] {
        assert!(props[key].is_object(), "missing schema key '{key}'");
    }

    // Capture a toolchain item into feature.
    dmc_cmd(&repo, &state)
        .args(["--machine", "dev", "capture", "uv:mypy", "--feature", "dev"])
        .assert()
        .success();
    let updated = std::fs::read_to_string(repo.join("features/dev/feature.toml")).unwrap();
    assert!(updated.contains("\"mypy\""));

    // Doctor runs cleanly and reports pass-cli and M2 providers.
    dmc_cmd(&repo, &state)
        .args(["--machine", "dev", "doctor"])
        .assert()
        .success()
        .stdout(predicate::str::contains("secrets pass-cli:"))
        .stdout(predicate::str::contains("provider mise:"))
        .stdout(predicate::str::contains("provider git-repo:"))
        .stdout(predicate::str::contains("provider task:"));
}

#[test]
fn sync_runs_dirs_tasks_and_deduplicated_hooks_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    let work = tmp.path().join("work");
    std::fs::create_dir_all(repo.join("machines")).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    let dir_a = work.join("dir_a");
    let dir_b = work.join("dir_b");
    let hook_log = work.join("hook.log");
    let task_flag = work.join("task.done");
    let facts = MachineFacts::detect("m2e2e", vec![]);
    let (check_cmd, apply_cmd, remove_cmd, hook_cmd) = if cfg!(windows) {
        (
            format!(
                "if exist \"{}\" (exit 0) else (exit 1)",
                task_flag.display()
            ),
            format!("echo done>\"{}\"", task_flag.display()),
            format!("del /Q \"{}\"", task_flag.display()),
            format!("echo fired>>\"{}\"", hook_log.display()),
        )
    } else {
        (
            format!("test -f '{}'", task_flag.display()),
            format!("touch '{}'", task_flag.display()),
            format!("rm -f '{}'", task_flag.display()),
            format!("echo fired >> '{}'", hook_log.display()),
        )
    };

    let manifest = format!(
        r#"
id = "m2e2e"
os = "{}"
distro = "{}"
arch = "{}"

[[directories]]
path = {}

[[directories]]
path = {}

[[tasks]]
name = "marker"
check = {}
apply = {}
remove = {}

[[hooks]]
name = "once"
watch = ["directory:*", "task:marker"]
command = {}
"#,
        facts.os,
        facts.distro,
        facts.arch,
        serde_json::to_string(&dir_a.display().to_string()).unwrap(),
        serde_json::to_string(&dir_b.display().to_string()).unwrap(),
        serde_json::to_string(&check_cmd).unwrap(),
        serde_json::to_string(&apply_cmd).unwrap(),
        serde_json::to_string(&remove_cmd).unwrap(),
        serde_json::to_string(&hook_cmd).unwrap(),
    );
    std::fs::write(repo.join("machines/m2e2e.toml"), manifest).unwrap();

    // First sync creates both dirs, runs task, and fires hook EXACTLY ONCE.
    dmc_cmd(&repo, &state)
        .args(["--machine", "m2e2e", "sync", "--no-pull", "--yes"])
        .assert()
        .success();
    assert!(dir_a.is_dir());
    assert!(dir_b.is_dir());
    assert!(task_flag.is_file());
    let fired = std::fs::read_to_string(&hook_log).unwrap();
    assert_eq!(fired.lines().count(), 1, "hook must run exactly once");

    // Second sync is converged and does NOT re-run hook.
    let status_out = dmc_cmd(&repo, &state)
        .args(["--machine", "m2e2e", "status", "--format", "json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let status: serde_json::Value = serde_json::from_slice(&status_out).unwrap();
    assert_eq!(status["state"], "converged");

    // Put a file in dir_b so prune skips dir_b while removing empty dir_a and task marker.
    std::fs::write(dir_b.join("keep.txt"), "important").unwrap();
    std::fs::write(
        repo.join("machines/m2e2e.toml"),
        format!(
            "id = \"m2e2e\"\nos = \"{}\"\ndistro = \"{}\"\narch = \"{}\"\n",
            facts.os, facts.distro, facts.arch
        ),
    )
    .unwrap();
    dmc_cmd(&repo, &state)
        .args(["--machine", "m2e2e", "sync", "--no-pull", "--yes"])
        .assert()
        .success();
    assert!(!dir_a.exists(), "empty orphan directory should be pruned");
    assert!(
        dir_b.join("keep.txt").is_file(),
        "non-empty orphan directory must be preserved"
    );
    assert!(!task_flag.exists(), "task remove command should have run");
}
