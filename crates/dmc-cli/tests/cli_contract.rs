use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::TempDir;

fn dmc_cmd(repo: &std::path::Path, state: &std::path::Path) -> Command {
    let mut cmd = Command::cargo_bin("dmc").unwrap();
    cmd.env("DMC_REPO_DIR", repo).env("DMC_STATE_DIR", state);
    cmd
}

#[test]
fn validate_schema_repo_path_and_status_json_contract() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(repo.join("machines")).unwrap();
    std::fs::create_dir_all(repo.join("profiles/base/files")).unwrap();
    std::fs::write(
        repo.join("profiles/base/profile.toml"),
        "[[dotfiles]]\nsource = \"test.conf.tmpl\"\ntarget = \"~/.dmc_test_cfg\"\n[vars]\ngreeting = \"hello\"\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("profiles/base/files/test.conf.tmpl"),
        "msg={{ greeting }}\nsecret={{ secret(\"pass://Vault/Item/Key\") }}\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("machines/dev.toml"),
        "id = \"dev\"\nos = \"linux\"\ndistro = \"arch\"\nprofiles = [\"base\"]\nexclude = [\"pacman:unused\"]\n",
    )
    .unwrap();

    // repo-path
    dmc_cmd(&repo, &state)
        .arg("repo-path")
        .assert()
        .success()
        .stdout(predicate::str::contains("repo"));

    // schema emits valid JSON containing machine, profile, and sync_status definitions.
    let schema_out = dmc_cmd(&repo, &state)
        .arg("schema")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let schema: serde_json::Value = serde_json::from_slice(&schema_out).unwrap();
    assert!(schema["definitions"]["machine"].is_object());
    assert!(schema["definitions"]["profile"].is_object());
    assert!(schema["definitions"]["sync_status"].is_object());

    // validate passes with warning normally, fails under --strict.
    dmc_cmd(&repo, &state)
        .arg("validate")
        .assert()
        .success()
        .stdout(predicate::str::contains("0 error(s), 1 warning(s)"));

    dmc_cmd(&repo, &state)
        .args(["validate", "--strict"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("1 error(s)"));

    // status --format json conforms to SyncStatus schema.
    let status_out = dmc_cmd(&repo, &state)
        .args(["--machine", "dev", "status", "--format", "json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let status: serde_json::Value = serde_json::from_slice(&status_out).unwrap();
    assert!(status["state"].is_string());
    assert!(status["pending_actions"].is_number());
    assert!(status["checked_at"].is_string());

    // status --format waybar emits valid JSON with text/tooltip/class.
    let waybar_out = dmc_cmd(&repo, &state)
        .args(["--machine", "dev", "status", "--format", "waybar"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let waybar: serde_json::Value = serde_json::from_slice(&waybar_out).unwrap();
    assert!(waybar["text"].is_string());
    assert!(waybar["tooltip"].is_string());
    assert!(waybar["class"].is_string());

    // capture refuses template overwrite and supports capturing packages cleanly.
    dmc_cmd(&repo, &state)
        .args(["--machine", "dev", "capture", "~/.dmc_test_cfg"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("dmc edit"));

    dmc_cmd(&repo, &state)
        .args([
            "--machine",
            "dev",
            "capture",
            "pacman:ripgrep",
            "--profile",
            "base",
        ])
        .assert()
        .success();
    let updated_profile = std::fs::read_to_string(repo.join("profiles/base/profile.toml")).unwrap();
    assert!(updated_profile.contains("\"ripgrep\""));
}

#[test]
fn init_scaffolds_repo_and_sync_dry_run_never_mutates() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");

    dmc_cmd(&repo, &state)
        .args(["--machine", "box1", "init", "--yes"])
        .assert()
        .success();

    assert!(repo.join("machines/box1.toml").is_file());
    assert!(state.join("config.toml").is_file());

    // Adding a package to box1.toml and running `sync --dry-run` succeeds without creating state.json.
    dmc_cmd(&repo, &state)
        .args(["sync", "--dry-run", "--no-pull", "--yes"])
        .assert()
        .success();
    assert!(!state.join("state.json").exists());
}
