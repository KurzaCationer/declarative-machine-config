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
fn validate_schema_repo_path_and_status_json_contract() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(repo.join("machines")).unwrap();
    std::fs::create_dir_all(repo.join("features/base/files")).unwrap();
    std::fs::write(
        repo.join("features/base/feature.toml"),
        "always = true\n[[dotfiles]]\nsource = \"test.conf.tmpl\"\ntarget = \"~/.dmc_test_cfg\"\n[vars]\ngreeting = \"hello\"\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("features/base/files/test.conf.tmpl"),
        "msg={{ greeting }}\nfeatures={{ features | join(',') }}\nsecret={{ secret(\"pass://Vault/Item/Key\") }}\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("machines/dev.toml"),
        "id = \"dev\"\nos = \"linux\"\ndistro = \"arch\"\narch = \"x86_64\"\nfeatures = [\"base\"]\nexclude = [\"pacman:unused\"]\n",
    )
    .unwrap();

    // repo-path
    dmc_cmd(&repo, &state)
        .arg("repo-path")
        .assert()
        .success()
        .stdout(predicate::str::contains("repo"));

    // schema emits valid JSON containing machine, feature, and sync_status definitions.
    let schema_out = dmc_cmd(&repo, &state)
        .arg("schema")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let schema: serde_json::Value = serde_json::from_slice(&schema_out).unwrap();
    assert!(schema["definitions"]["machine"].is_object());
    assert!(schema["definitions"]["feature"].is_object());
    assert!(schema["definitions"]["sync_status"].is_object());

    // validate passes with warning normally, fails under --strict.
    dmc_cmd(&repo, &state)
        .arg("validate")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "1 feature(s): 0 error(s), 1 warning(s)",
        ));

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
            "--feature",
            "base",
        ])
        .assert()
        .success();
    let updated_feature = std::fs::read_to_string(repo.join("features/base/feature.toml")).unwrap();
    assert!(updated_feature.contains("\"ripgrep\""));
}

#[test]
fn init_scaffolds_flat_base_feature_and_sync_dry_run_never_mutates() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");

    dmc_cmd(&repo, &state)
        .args([
            "--machine",
            "box1",
            "init",
            "--description",
            "Primary workstation",
            "--yes",
        ])
        .assert()
        .success();

    assert!(repo.join("features/base.toml").is_file());
    let base_toml = std::fs::read_to_string(repo.join("features/base.toml")).unwrap();
    assert!(base_toml.contains("always = true"));

    assert!(repo.join("machines/box1.toml").is_file());
    let machine_toml = std::fs::read_to_string(repo.join("machines/box1.toml")).unwrap();
    assert!(machine_toml.contains("description = \"Primary workstation\""));
    assert!(machine_toml.contains("features = [\"base\"]"));
    assert!(state.join("config.toml").is_file());

    dmc_cmd(&repo, &state)
        .args(["validate", "--strict"])
        .assert()
        .success();

    // Running `sync --dry-run` succeeds without creating state.json.
    dmc_cmd(&repo, &state)
        .args(["sync", "--dry-run", "--no-pull", "--yes"])
        .assert()
        .success();
    assert!(!state.join("state.json").exists());
}

#[test]
fn feature_command_toggles_validates_always_and_capture_migrates_flat_feature() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();

    // Scaffold fresh repo with base (always = true).
    dmc_cmd(&repo, &state)
        .args(["--machine", "box1", "init", "--yes"])
        .assert()
        .success();

    let live = MachineFacts::detect("box1", vec![]);
    let other_os = if live.os == "windows" {
        "linux"
    } else {
        "windows"
    };

    // Add a flat cross-platform feature and an OS-incompatible feature.
    std::fs::write(
        repo.join("features/gaming.toml"),
        "description = \"Gaming stack\"\n[packages]\npacman = [\"steam\"]\nwinget = [\"Valve.Steam\"]\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("features/other-os-only.toml"),
        format!("description = \"Other OS\"\n[when]\nos = [\"{other_os}\"]\n"),
    )
    .unwrap();

    // `dmc feature list` shows always + selectable compatible features, hiding incompatible ones.
    dmc_cmd(&repo, &state)
        .args(["feature", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("[always] base"))
        .stdout(predicate::str::contains("[off]    gaming"))
        .stdout(predicate::str::contains("other-os-only").not());

    // `dmc feature enable` refuses incompatible feature.
    dmc_cmd(&repo, &state)
        .args(["feature", "enable", "other-os-only", "--no-pull"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("incompatible"));

    // `dmc feature enable gaming` updates machines/box1.toml cleanly.
    dmc_cmd(&repo, &state)
        .args(["feature", "enable", "gaming", "--no-pull"])
        .assert()
        .success();
    let after_enable = std::fs::read_to_string(repo.join("machines/box1.toml")).unwrap();
    assert!(after_enable.contains("\"gaming\""));

    // `dmc feature disable base` refuses disabling an always = true feature.
    dmc_cmd(&repo, &state)
        .args(["feature", "disable", "base", "--no-pull"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("always = true"));

    // Capturing a package into a flat feature keeps it as a flat file.
    dmc_cmd(&repo, &state)
        .args([
            "--machine",
            "box1",
            "capture",
            "uv:ruff",
            "--feature",
            "gaming",
        ])
        .assert()
        .success();
    assert!(repo.join("features/gaming.toml").is_file());
    assert!(!repo.join("features/gaming/feature.toml").exists());

    // Capturing an untracked dotfile into a flat feature auto-migrates it to a feature folder!
    let live_dotfile = home.join(".gaming_test.conf");
    std::fs::write(&live_dotfile, "fps=144\n").unwrap();
    dmc_cmd(&repo, &state)
        .args([
            "--machine",
            "box1",
            "capture",
            live_dotfile.to_str().unwrap(),
            "--feature",
            "gaming",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "migrated features/gaming.toml -> features/gaming/feature.toml",
        ));
    assert!(!repo.join("features/gaming.toml").exists());
    let migrated_manifest =
        std::fs::read_to_string(repo.join("features/gaming/feature.toml")).unwrap();
    let parsed_feature: dmc_core::FeatureManifest = toml::from_str(&migrated_manifest).unwrap();
    assert_eq!(parsed_feature.dotfiles.len(), 1);
    let captured_file = repo
        .join("features/gaming/files")
        .join(&parsed_feature.dotfiles[0].source);
    assert!(
        captured_file.is_file(),
        "expected captured file at {}",
        captured_file.display()
    );
    assert_eq!(
        std::fs::read_to_string(&captured_file).unwrap(),
        "fps=144\n"
    );

    dmc_cmd(&repo, &state)
        .args(["validate", "--strict"])
        .assert()
        .success();

    // `dmc feature disable gaming` removes gaming cleanly.
    dmc_cmd(&repo, &state)
        .args(["feature", "disable", "gaming", "--no-pull"])
        .assert()
        .success();
    let after_disable = std::fs::read_to_string(repo.join("machines/box1.toml")).unwrap();
    assert!(!after_disable.contains("\"gaming\""));
}

#[test]
fn init_and_sync_reject_incompatible_os_machine() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(repo.join("machines")).unwrap();
    std::fs::create_dir_all(repo.join("features")).unwrap();
    std::fs::write(repo.join("features/base.toml"), "always = true\n").unwrap();

    let live = MachineFacts::detect("check", vec![]);
    let (other_os, other_distro) = if live.os == "windows" {
        ("linux", "arch")
    } else {
        ("windows", "windows11")
    };
    std::fs::write(
        repo.join("machines/other.toml"),
        format!(
            "id = \"other\"\nos = \"{other_os}\"\ndistro = \"{other_distro}\"\narch = \"x86_64\"\nfeatures = [\"base\"]\n"
        ),
    )
    .unwrap();

    // init refuses selecting an incompatible existing machine.
    dmc_cmd(&repo, &state)
        .args(["--machine", "other", "init", "--yes", "--no-pull"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("incompatible"));

    // sync refuses syncing an incompatible machine manifest.
    dmc_cmd(&repo, &state)
        .args([
            "--machine",
            "other",
            "sync",
            "--dry-run",
            "--no-pull",
            "--yes",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("incompatible"));
}

#[test]
fn init_pulls_when_clean_skips_when_dirty_and_accepts_feature_flags() {
    let tmp = TempDir::new().unwrap();
    let origin = tmp.path().join("origin.git");
    let seed = tmp.path().join("seed");
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");

    // Create a bare remote repo with base (always=true) and gaming features.
    let run_git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .status()
            .expect("git must be available");
        assert!(status.success(), "git {args:?} failed");
    };
    run_git(&["init", "--bare", origin.to_str().unwrap()]);
    run_git(&["clone", origin.to_str().unwrap(), seed.to_str().unwrap()]);
    run_git(&[
        "-C",
        seed.to_str().unwrap(),
        "config",
        "user.email",
        "ci@example.com",
    ]);
    run_git(&["-C", seed.to_str().unwrap(), "config", "user.name", "CI"]);
    std::fs::create_dir_all(seed.join("features")).unwrap();
    std::fs::create_dir_all(seed.join("machines")).unwrap();
    std::fs::write(seed.join("features/base.toml"), "always = true\n").unwrap();
    std::fs::write(
        seed.join("features/gaming.toml"),
        "description = \"Gaming\"\n",
    )
    .unwrap();
    run_git(&["-C", seed.to_str().unwrap(), "add", "."]);
    run_git(&[
        "-C",
        seed.to_str().unwrap(),
        "commit",
        "-m",
        "init features",
    ]);
    run_git(&["-C", seed.to_str().unwrap(), "push", "origin", "HEAD:main"]);
    run_git(&[
        "-C",
        origin.to_str().unwrap(),
        "symbolic-ref",
        "HEAD",
        "refs/heads/main",
    ]);

    // Clone into `repo` first so we can test pull-when-clean on existing repo.
    run_git(&["clone", origin.to_str().unwrap(), repo.to_str().unwrap()]);

    // Push a second commit (a new `dev` feature) to origin from `seed`.
    std::fs::write(seed.join("features/dev.toml"), "description = \"Dev\"\n").unwrap();
    run_git(&["-C", seed.to_str().unwrap(), "add", "."]);
    run_git(&["-C", seed.to_str().unwrap(), "commit", "-m", "add dev"]);
    run_git(&["-C", seed.to_str().unwrap(), "push", "origin", "HEAD:main"]);

    // Running `dmc init` against the clean local repo pulls `dev.toml` automatically and uses `--feature dev`.
    dmc_cmd(&repo, &state)
        .args([
            "--machine",
            "host1",
            "init",
            "--description",
            "Dev host",
            "--feature",
            "dev",
            "--yes",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("pulled latest commits"));

    let host1 = std::fs::read_to_string(repo.join("machines/host1.toml")).unwrap();
    assert!(host1.contains("features = [\"base\", \"dev\"]"));

    // Repo is now dirty (uncommitted machines/host1.toml): re-running `dmc feature enable gaming`
    // must NOT pull or clobber local changes, printing the dirty-repo notice instead.
    dmc_cmd(&repo, &state)
        .args(["feature", "enable", "gaming"])
        .assert()
        .success()
        .stdout(predicate::str::contains("uncommitted changes"));
    let host1_updated = std::fs::read_to_string(repo.join("machines/host1.toml")).unwrap();
    assert!(host1_updated.contains("\"gaming\""));
}

#[test]
fn destroy_full_round_trip_uninstalls_config_deletes_repo_and_allows_fresh_init() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    let sandbox = tmp.path().join("sandbox");
    std::fs::create_dir_all(&sandbox).unwrap();

    // Scaffold fresh repo (includes `git init`) and configure machine.
    dmc_cmd(&repo, &state)
        .args(["--machine", "box1", "init", "--yes"])
        .assert()
        .success();

    let toml_path = |p: &std::path::Path| p.to_string_lossy().replace('\\', "/");
    let managed_dotfile = sandbox.join("managed.conf");
    let preexisting_dotfile = sandbox.join("preexisting.conf");
    std::fs::write(&preexisting_dotfile, "pre-existing-content\n").unwrap();
    let nested_root = sandbox.join("nested");
    let nested_mid = nested_root.join("mid");
    let nested_leaf = nested_mid.join("leaf");
    let non_empty_dir = sandbox.join("keep-dir");
    let task_marker = sandbox.join("task.marker");

    // Put source files in root files/ so flat feature resolves them cleanly.
    std::fs::write(repo.join("files/managed.conf"), "managed=true\n").unwrap();
    std::fs::write(
        repo.join("files/preexisting.conf"),
        "pre-existing-content\n",
    )
    .unwrap();

    let (task_check, task_apply, task_remove) = if cfg!(windows) {
        let p = task_marker.to_string_lossy().into_owned();
        (
            format!("if exist \"{p}\" (exit /b 0) else (exit /b 1)"),
            format!("echo ok>\"{p}\""),
            format!("del /f /q \"{p}\""),
        )
    } else {
        let p = task_marker.to_string_lossy().into_owned();
        (
            format!("test -f \"{p}\""),
            format!("touch \"{p}\""),
            format!("rm -f \"{p}\""),
        )
    };

    let machine_path = repo.join("machines/box1.toml");
    let mut machine_toml = std::fs::read_to_string(&machine_path).unwrap();
    machine_toml.push_str(&format!(
        "\n[[dotfiles]]\nsource = \"managed.conf\"\ntarget = \"{}\"\n\
         \n[[dotfiles]]\nsource = \"preexisting.conf\"\ntarget = \"{}\"\n\
         \n[[directories]]\npath = \"{}\"\n\
         \n[[directories]]\npath = \"{}\"\n\
         \n[[directories]]\npath = \"{}\"\n\
         \n[[directories]]\npath = \"{}\"\n\
         \n[[tasks]]\nname = \"marker-task\"\ncheck = {}\napply = {}\nremove = {}\n",
        toml_path(&managed_dotfile),
        toml_path(&preexisting_dotfile),
        toml_path(&nested_root),
        toml_path(&nested_mid),
        toml_path(&nested_leaf),
        toml_path(&non_empty_dir),
        toml::Value::String(task_check),
        toml::Value::String(task_apply),
        toml::Value::String(task_remove),
    ));
    std::fs::write(&machine_path, machine_toml).unwrap();

    // Sync configuration onto machine.
    dmc_cmd(&repo, &state)
        .args(["sync", "--no-pull", "--yes"])
        .assert()
        .success();
    assert_eq!(
        std::fs::read_to_string(&managed_dotfile).unwrap(),
        "managed=true\n"
    );
    assert!(nested_leaf.is_dir());
    assert!(non_empty_dir.is_dir());
    assert!(task_marker.is_file());
    assert!(state.join("state.json").is_file());

    // Place a user file inside `keep-dir` so destroy must preserve it!
    let user_file = non_empty_dir.join("user-work.txt");
    std::fs::write(&user_file, "important").unwrap();

    // Also add a read-only file inside `.git` to verify Windows read-only git cleanup works.
    let readonly_git_obj = repo.join(".git/objects/readonly-test.idx");
    std::fs::create_dir_all(readonly_git_obj.parent().unwrap()).unwrap();
    std::fs::write(&readonly_git_obj, b"pack").unwrap();
    let mut perms = std::fs::metadata(&readonly_git_obj).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&readonly_git_obj, perms).unwrap();

    // 1. `--dry-run` previews everything (including dirty repo warning) without mutating anything.
    dmc_cmd(&repo, &state)
        .args(["destroy", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("task:marker-task"))
        .stdout(predicate::str::contains("keep dotfile:"))
        .stdout(predicate::str::contains("delete local State Repository"))
        .stdout(predicate::str::contains("dry-run:"))
        .stderr(predicate::str::contains("uncommitted changes"));
    assert!(managed_dotfile.is_file());
    assert!(repo.exists());
    assert!(state.join("state.json").is_file());

    // 2. Non-interactive `dmc destroy` without `--yes` refuses cleanly and makes zero changes.
    dmc_cmd(&repo, &state)
        .arg("destroy")
        .assert()
        .failure()
        .stderr(predicate::str::contains("--yes"));
    assert!(managed_dotfile.is_file());
    assert!(repo.exists());

    // 3. `dmc destroy --yes` uninstalls managed config, deletes repo, resets local state.
    dmc_cmd(&repo, &state)
        .args(["destroy", "--yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("deleted local State Repository"))
        .stdout(predicate::str::contains("run `dmc init` to start fresh"));

    assert!(!managed_dotfile.exists());
    assert!(!nested_leaf.exists());
    assert!(!nested_mid.exists());
    assert!(!nested_root.exists());
    assert!(!task_marker.exists());
    // Pre-existing file and non-empty directory MUST be preserved!
    assert_eq!(
        std::fs::read_to_string(&preexisting_dotfile).unwrap(),
        "pre-existing-content\n"
    );
    assert_eq!(std::fs::read_to_string(&user_file).unwrap(), "important");
    // Repo and state directory are completely gone.
    assert!(!repo.exists());
    assert!(!state.exists());

    // 4. `status --format json` shows uninitialized state; second `destroy` is a clean no-op.
    let status_out = dmc_cmd(&repo, &state)
        .args(["status", "--format", "json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let status: serde_json::Value = serde_json::from_slice(&status_out).unwrap();
    assert_eq!(status["state"], "unknown");

    dmc_cmd(&repo, &state)
        .args(["destroy", "--yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("nothing to destroy"));

    // 5. Starting fresh with `dmc init --yes` works cleanly!
    dmc_cmd(&repo, &state)
        .args(["--machine", "fresh1", "init", "--yes"])
        .assert()
        .success();
    assert!(repo.join("machines/fresh1.toml").is_file());
    assert!(state.join("config.toml").is_file());
}

#[test]
fn destroy_supports_only_filters_keep_repo_missing_repo_and_init_only() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let state = tmp.path().join("state");
    let sandbox = tmp.path().join("sandbox");
    std::fs::create_dir_all(&sandbox).unwrap();

    let toml_path = |p: &std::path::Path| p.to_string_lossy().replace('\\', "/");
    let base_file = sandbox.join("base.conf");
    let extra_file = sandbox.join("extra.conf");
    let extra_dir = sandbox.join("extra-dir");

    dmc_cmd(&repo, &state)
        .args(["--machine", "box2", "init", "--yes"])
        .assert()
        .success();

    std::fs::write(repo.join("files/base.conf"), "base\n").unwrap();
    std::fs::write(repo.join("files/extra.conf"), "extra\n").unwrap();
    std::fs::write(
        repo.join("features/base.toml"),
        format!(
            "always = true\n[[dotfiles]]\nsource = \"base.conf\"\ntarget = \"{}\"\n",
            toml_path(&base_file)
        ),
    )
    .unwrap();
    std::fs::write(
        repo.join("features/extra.toml"),
        format!(
            "description = \"Extra\"\n[[dotfiles]]\nsource = \"extra.conf\"\ntarget = \"{}\"\n[[directories]]\npath = \"{}\"\n",
            toml_path(&extra_file),
            toml_path(&extra_dir)
        ),
    )
    .unwrap();

    dmc_cmd(&repo, &state)
        .args(["feature", "enable", "extra", "--no-pull"])
        .assert()
        .success();
    dmc_cmd(&repo, &state)
        .args(["sync", "--no-pull", "--yes"])
        .assert()
        .success();
    assert!(base_file.is_file());
    assert!(extra_file.is_file());
    assert!(extra_dir.is_dir());

    // 1. `--only extra` destroys only the `extra` feature's resources, keeping base, repo, and config.
    dmc_cmd(&repo, &state)
        .args(["destroy", "--only", "extra", "--yes"])
        .assert()
        .success();
    assert!(!extra_file.exists());
    assert!(!extra_dir.exists());
    assert!(base_file.is_file());
    assert!(repo.exists());
    assert!(state.join("config.toml").is_file());

    // 2. `--keep-repo` destroys remaining resources and clears local state while preserving `repo`.
    dmc_cmd(&repo, &state)
        .args(["destroy", "--keep-repo", "--yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("kept State Repository"));
    assert!(!base_file.exists());
    assert!(repo.exists());
    assert!(!state.join("config.toml").exists());
    assert!(!state.join("state.json").exists());

    // 3. Re-init (without syncing) + `dmc destroy --yes` removes the repo and config cleanly.
    dmc_cmd(&repo, &state)
        .args(["--machine", "box2", "init", "--no-pull", "--yes"])
        .assert()
        .success();
    assert!(state.join("config.toml").is_file());
    assert!(!state.join("state.json").exists());
    dmc_cmd(&repo, &state)
        .args(["destroy", "--yes"])
        .assert()
        .success();
    assert!(!repo.exists());
    assert!(!state.exists());

    // 4. Destroy still uninstalls tracked resources even if the repo was already manually deleted!
    let orphan_file = sandbox.join("orphan.conf");
    dmc_cmd(&repo, &state)
        .args(["--machine", "box3", "init", "--yes"])
        .assert()
        .success();
    std::fs::write(repo.join("files/orphan.conf"), "orphan\n").unwrap();
    std::fs::write(
        repo.join("features/base.toml"),
        format!(
            "always = true\n[[dotfiles]]\nsource = \"orphan.conf\"\ntarget = \"{}\"\n",
            toml_path(&orphan_file)
        ),
    )
    .unwrap();
    dmc_cmd(&repo, &state)
        .args(["sync", "--no-pull", "--yes"])
        .assert()
        .success();
    assert!(orphan_file.is_file());
    // Manually delete repo before running destroy.
    std::fs::remove_dir_all(&repo).unwrap_or_else(|_| {
        // On Windows, clear readonly on .git if needed.
        let _ = std::process::Command::new("cmd")
            .args(["/C", "rmdir", "/S", "/Q", repo.to_str().unwrap()])
            .status();
    });
    assert!(!repo.exists());

    dmc_cmd(&repo, &state)
        .args(["destroy", "--yes"])
        .assert()
        .success();
    assert!(!orphan_file.exists());
    assert!(!state.exists());
}
