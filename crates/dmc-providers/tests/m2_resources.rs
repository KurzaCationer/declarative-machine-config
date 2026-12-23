use std::collections::BTreeMap;
use std::sync::Arc;

use dmc_core::command::CommandOutput;
use dmc_core::test_support::FakeCommandRunner;
use dmc_core::{
    ApplyOutcome, DesiredDirectory, DesiredEnvVar, DesiredEtcFile, DesiredGitRepo,
    DesiredPathEntry, DesiredRegistryValue, DesiredResource, DesiredSystemdUnit, DesiredTask,
    GitUpdateMode, InspectState, MachineFacts, OsScope, PlaceholderSecretResolver,
    PlannedActionKind, Provenance, Provider, ProviderContext, RegistryValueType, ResourceOrigin,
};
use dmc_providers::{
    DirectoryProvider, EnvVarProvider, EtcFileProvider, GitRepoProvider, PathEntryProvider,
    SystemdProvider, TaskProvider, WindowsRegistryProvider,
};
use tempfile::TempDir;

fn make_ctx<'a>(
    repo: &'a std::path::Path,
    home: &'a std::path::Path,
    state: &'a std::path::Path,
    facts: &'a MachineFacts,
    vars: &'a BTreeMap<String, toml::Value>,
    runner: &'a FakeCommandRunner,
    read_only: bool,
) -> ProviderContext<'a> {
    ProviderContext {
        repo_dir: repo,
        home_dir: home,
        state_dir: state,
        facts,
        vars,
        aur_helper: "paru",
        runner,
        secrets: Arc::new(PlaceholderSecretResolver),
        yes: true,
        dry_run: false,
        interactive: false,
        read_only,
    }
}

#[test]
fn directory_provider_prunes_only_when_empty() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let vars = BTreeMap::new();
    let facts =
        MachineFacts::for_validation("m1", Some("linux"), Some("arch"), Some("x86_64"), vec![]);
    let runner = FakeCommandRunner::new();
    let ctx = make_ctx(&repo, &home, &state, &facts, &vars, &runner, false);
    let provider = DirectoryProvider;

    let res = DesiredResource::Directory(DesiredDirectory {
        path_normalized: "Projects/Empty".into(),
        mode: None,
        origins: vec![ResourceOrigin::Profile("base".into())],
    });
    let obs = provider.inspect(&ctx, &res, None).unwrap();
    assert_eq!(obs, InspectState::Absent);
    let plan = provider.plan(&ctx, &res, None, &obs).unwrap();
    let entry = match provider.apply(&ctx, &res, &plan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    let dir_path = home.join("Projects").join("Empty");
    assert!(dir_path.is_dir());

    // Non-empty directory MUST NOT be deleted on prune.
    std::fs::write(dir_path.join("keep.txt"), "data").unwrap();
    let skip_out = provider.prune(&ctx, &entry).unwrap();
    assert!(matches!(skip_out, ApplyOutcome::Skipped { .. }));
    assert!(dir_path.join("keep.txt").is_file());

    // Empty directory IS removed on prune.
    std::fs::remove_file(dir_path.join("keep.txt")).unwrap();
    let prune_out = provider.prune(&ctx, &entry).unwrap();
    assert!(matches!(prune_out, ApplyOutcome::Pruned { .. }));
    assert!(!dir_path.exists());
}

#[test]
fn git_repo_provider_guards_dirty_trees_and_never_deletes_on_prune() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let vars = BTreeMap::new();
    let facts =
        MachineFacts::for_validation("m1", Some("linux"), Some("arch"), Some("x86_64"), vec![]);
    let runner = FakeCommandRunner::new().with_binaries(["git"]);
    let ctx = make_ctx(&repo, &home, &state, &facts, &vars, &runner, false);
    let provider = GitRepoProvider;

    let res = DesiredResource::GitRepo(DesiredGitRepo {
        url: "https://example.com/tool.git".into(),
        target_normalized: "src/tool".into(),
        branch: Some("main".into()),
        update: GitUpdateMode::FfOnly,
        override_existing: false,
        origin: ResourceOrigin::Profile("dev".into()),
    });
    let target = home.join("src").join("tool");
    let target_str = target.to_string_lossy().into_owned();

    // Clone when absent.
    runner.stub_exact(
        format!("git clone --branch main https://example.com/tool.git {target_str}"),
        CommandOutput::ok(""),
    );
    let obs = provider.inspect(&ctx, &res, None).unwrap();
    let plan = provider.plan(&ctx, &res, None, &obs).unwrap();
    let entry = match provider.apply(&ctx, &res, &plan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };

    // Simulate existing checkout with dirty tree -> must Skip, never reset/pull!
    std::fs::create_dir_all(target.join(".git")).unwrap();
    runner.stub_exact(
        format!("git -C {target_str} status --porcelain"),
        CommandOutput::ok(" M README.md\n"),
    );
    let dirty_obs = provider.inspect(&ctx, &res, Some(&entry)).unwrap();
    let dirty_plan = provider.plan(&ctx, &res, Some(&entry), &dirty_obs).unwrap();
    assert_eq!(dirty_plan.kind, PlannedActionKind::Skip);

    // Clean checkout behind upstream -> ff-only pull.
    runner.stub_exact(
        format!("git -C {target_str} status --porcelain"),
        CommandOutput::ok(""),
    );
    runner.stub_exact(
        format!("git -C {target_str} fetch --quiet"),
        CommandOutput::ok(""),
    );
    runner.stub_exact(
        format!("git -C {target_str} rev-list --count HEAD..@{{u}}"),
        CommandOutput::ok("2\n"),
    );
    let behind_obs = provider.inspect(&ctx, &res, Some(&entry)).unwrap();
    let behind_plan = provider
        .plan(&ctx, &res, Some(&entry), &behind_obs)
        .unwrap();
    assert_eq!(behind_plan.kind, PlannedActionKind::Update);

    runner.stub_exact(
        format!("git -C {target_str} status --porcelain"),
        CommandOutput::ok(""),
    );
    runner.stub_exact(
        format!("git -C {target_str} pull --ff-only"),
        CommandOutput::ok("Updating"),
    );
    let update_out = provider
        .apply(&ctx, &res, &behind_plan, Some(&entry))
        .unwrap();
    assert!(matches!(update_out, ApplyOutcome::Changed { .. }));

    // Prune MUST preserve local checkout on disk (untrack + warn).
    let prune_out = provider.prune(&ctx, &entry).unwrap();
    match prune_out {
        ApplyOutcome::Pruned { message } => assert!(message.contains("preserved")),
        other => panic!("unexpected: {other:?}"),
    }
    assert!(target.join(".git").is_dir());
    assert!(!runner.recorded_lines().iter().any(|l| l.contains("reset")));
}

#[test]
fn windows_registry_restores_prior_value_and_elevates_hklm_only() {
    let tmp = TempDir::new().unwrap();
    let vars = BTreeMap::new();
    let facts = MachineFacts::for_validation(
        "win",
        Some("windows"),
        Some("windows11"),
        Some("x86_64"),
        vec![],
    );
    let runner = FakeCommandRunner::new().with_binaries(["reg"]);
    let ctx = make_ctx(
        tmp.path(),
        tmp.path(),
        tmp.path(),
        &facts,
        &vars,
        &runner,
        false,
    );
    let provider = WindowsRegistryProvider;

    // HKCU pre-existing modified value -> unprivileged, preserves prior across updates, restores on prune.
    let res = DesiredResource::RegistryValue(DesiredRegistryValue {
        hive: "HKCU".into(),
        subkey: r"Software\App".into(),
        key_normalized: r"HKCU\Software\App".into(),
        name: "Theme".into(),
        value_type: RegistryValueType::String,
        value_json: serde_json::json!("dark"),
        override_existing: false,
        origin: ResourceOrigin::Profile("win".into()),
    });
    assert!(!provider.requires_elevation(&PlannedActionKind::Update, &res));

    runner.stub_exact(
        r"reg query HKCU\Software\App /v Theme",
        CommandOutput::ok("\nHKEY_CURRENT_USER\\Software\\App\n    Theme    REG_SZ    light\n"),
    );
    let obs = provider.inspect(&ctx, &res, None).unwrap();
    let plan = provider.plan(&ctx, &res, None, &obs).unwrap();
    assert_eq!(plan.kind, PlannedActionKind::Update);
    assert!(!plan.elevated);

    runner.stub_exact(
        r"reg query HKCU\Software\App /v Theme",
        CommandOutput::ok("\nHKEY_CURRENT_USER\\Software\\App\n    Theme    REG_SZ    light\n"),
    );
    runner.stub_exact(
        r"reg add HKCU\Software\App /v Theme /t REG_SZ /d dark /f",
        CommandOutput::ok(""),
    );
    let entry = match provider.apply(&ctx, &res, &plan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(entry.provenance, Provenance::PreExisting);
    assert!(provider.can_prune_pre_existing(&entry));

    // Pruning restores original `light` value instead of deleting it!
    runner.stub_exact(
        r"reg add HKCU\Software\App /v Theme /t REG_SZ /d light /f",
        CommandOutput::ok(""),
    );
    let prune_out = provider.prune(&ctx, &entry).unwrap();
    match prune_out {
        ApplyOutcome::Pruned { message } => assert!(message.contains("restored prior")),
        other => panic!("unexpected: {other:?}"),
    }

    // HKLM tool-created DWORD -> elevated create and delete on prune.
    let hklm = DesiredResource::RegistryValue(DesiredRegistryValue {
        hive: "HKLM".into(),
        subkey: r"SOFTWARE\Policy".into(),
        key_normalized: r"HKLM\SOFTWARE\Policy".into(),
        name: "Enabled".into(),
        value_type: RegistryValueType::Dword,
        value_json: serde_json::json!(1),
        override_existing: false,
        origin: ResourceOrigin::Profile("win".into()),
    });
    assert!(provider.requires_elevation(&PlannedActionKind::Create, &hklm));
    runner.stub_exact(
        r"reg query HKLM\SOFTWARE\Policy /v Enabled",
        CommandOutput::fail(1, "not found"),
    );
    runner.stub_exact(
        r"reg add HKLM\SOFTWARE\Policy /v Enabled /t REG_DWORD /d 1 /f",
        CommandOutput::ok(""),
    );
    let hplan = provider
        .plan(&ctx, &hklm, None, &InspectState::Absent)
        .unwrap();
    assert!(hplan.elevated);
    let hentry = match provider.apply(&ctx, &hklm, &hplan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(provider.prune_requires_elevation(&hentry));
    runner.stub_exact(
        r"reg delete HKLM\SOFTWARE\Policy /v Enabled /f",
        CommandOutput::ok(""),
    );
    let _ = provider.prune(&ctx, &hentry).unwrap();
}

#[test]
fn env_and_path_providers_support_windows_and_unix_reversibly() {
    let tmp = TempDir::new().unwrap();
    let vars = BTreeMap::new();
    let runner = FakeCommandRunner::new().with_binaries(["reg"]);

    // Windows User Env & PATH.
    let win_facts = MachineFacts::for_validation(
        "win",
        Some("windows"),
        Some("windows11"),
        Some("x86_64"),
        vec![],
    );
    let win_ctx = make_ctx(
        tmp.path(),
        tmp.path(),
        tmp.path(),
        &win_facts,
        &vars,
        &runner,
        false,
    );
    let env_p = EnvVarProvider::for_test(None);
    let env_res = DesiredResource::EnvVar(DesiredEnvVar {
        name: "EDITOR".into(),
        value: "nvim".into(),
        scope: OsScope::User,
        override_existing: false,
        origin: ResourceOrigin::Profile("base".into()),
    });
    runner.stub_exact(
        r"reg query HKCU\Environment /v EDITOR",
        CommandOutput::fail(1, "missing"),
    );
    runner.stub_exact(
        r"reg add HKCU\Environment /v EDITOR /t REG_SZ /d nvim /f",
        CommandOutput::ok(""),
    );
    let eplan = env_p
        .plan(&win_ctx, &env_res, None, &InspectState::Absent)
        .unwrap();
    let eentry = match env_p.apply(&win_ctx, &env_res, &eplan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    runner.stub_exact(
        r"reg delete HKCU\Environment /v EDITOR /f",
        CommandOutput::ok(""),
    );
    let _ = env_p.prune(&win_ctx, &eentry).unwrap();

    // Windows PATH appends one entry and removes only that single entry on prune.
    let path_p = PathEntryProvider::for_test(None);
    let path_res = DesiredResource::PathEntry(DesiredPathEntry {
        entry: r"C:\Tools\bin".into(),
        entry_normalized: "c:/tools/bin".into(),
        scope: OsScope::User,
        origins: vec![ResourceOrigin::Profile("base".into())],
    });
    runner.stub_exact(
        r"reg query HKCU\Environment /v Path",
        CommandOutput::ok(
            "\nHKEY_CURRENT_USER\\Environment\n    Path    REG_EXPAND_SZ    C:\\Existing;C:\\Other\n",
        ),
    );
    runner.stub_exact(
        r"reg add HKCU\Environment /v Path /t REG_EXPAND_SZ /d C:\Existing;C:\Other;C:\Tools\bin /f",
        CommandOutput::ok(""),
    );
    let pplan = path_p
        .plan(&win_ctx, &path_res, None, &InspectState::Absent)
        .unwrap();
    let pentry = match path_p.apply(&win_ctx, &path_res, &pplan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    runner.stub_exact(
        r"reg query HKCU\Environment /v Path",
        CommandOutput::ok(
            "\nHKEY_CURRENT_USER\\Environment\n    Path    REG_EXPAND_SZ    C:\\Existing;C:\\Other;C:\\Tools\\bin\n",
        ),
    );
    runner.stub_exact(
        r"reg add HKCU\Environment /v Path /t REG_EXPAND_SZ /d C:\Existing;C:\Other /f",
        CommandOutput::ok(""),
    );
    let _ = path_p.prune(&win_ctx, &pentry).unwrap();

    // Linux environment.d drop-in for user env.
    let linux_facts =
        MachineFacts::for_validation("arch", Some("linux"), Some("arch"), Some("x86_64"), vec![]);
    let linux_home = tmp.path().join("home");
    let linux_state = tmp.path().join("state");
    let linux_ctx = make_ctx(
        tmp.path(),
        &linux_home,
        &linux_state,
        &linux_facts,
        &vars,
        &runner,
        false,
    );
    let leplan = env_p
        .plan(&linux_ctx, &env_res, None, &InspectState::Absent)
        .unwrap();
    let leentry = match env_p.apply(&linux_ctx, &env_res, &leplan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    let dropin = linux_home
        .join(".config")
        .join("environment.d")
        .join("50-dmc-editor.conf");
    assert_eq!(std::fs::read_to_string(&dropin).unwrap(), "EDITOR=nvim\n");
    let _ = env_p.prune(&linux_ctx, &leentry).unwrap();
    assert!(!dropin.exists());
}

#[test]
fn systemd_etc_files_and_tasks_are_reversible_and_respect_elevation() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    let etc_root = tmp.path().join("etcroot");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(etc_root.join("etc")).unwrap();

    let vars = BTreeMap::new();
    let facts =
        MachineFacts::for_validation("arch", Some("linux"), Some("arch"), Some("x86_64"), vec![]);
    let runner = FakeCommandRunner::new().with_binaries(["systemctl"]);
    let ctx = make_ctx(&repo, &home, &state, &facts, &vars, &runner, false);

    // Systemd system unit (elevated): disabled+inactive -> enable+start -> prune restores disable+stop.
    let sys_p = SystemdProvider;
    let svc_res = DesiredResource::Systemd(DesiredSystemdUnit {
        unit: "sshd.service".into(),
        scope: OsScope::System,
        enabled: Some(true),
        active: Some(true),
        override_existing: false,
        origin: ResourceOrigin::Profile("base".into()),
    });
    assert!(sys_p.requires_elevation(&PlannedActionKind::Update, &svc_res));
    runner.stub_exact(
        "systemctl is-enabled sshd.service",
        CommandOutput::fail(1, "disabled"),
    );
    runner.stub_exact(
        "systemctl is-active sshd.service",
        CommandOutput::fail(3, "inactive"),
    );
    runner.stub_exact("systemctl enable sshd.service", CommandOutput::ok(""));
    runner.stub_exact("systemctl start sshd.service", CommandOutput::ok(""));
    let splan = sys_p
        .plan(
            &ctx,
            &svc_res,
            None,
            &InspectState::PresentDrifted {
                content_hash: None,
                diff: None,
                reason: "drift".into(),
                metadata: BTreeMap::new(),
            },
        )
        .unwrap();
    let sentry = match sys_p.apply(&ctx, &svc_res, &splan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(sys_p.can_prune_pre_existing(&sentry));
    runner.stub_exact("systemctl disable sshd.service", CommandOutput::ok(""));
    runner.stub_exact("systemctl stop sshd.service", CommandOutput::ok(""));
    let _ = sys_p.prune(&ctx, &sentry).unwrap();

    // /etc file: modifies pre-existing file, backs up original, restores on prune!
    let src = repo.join("hosts");
    std::fs::write(&src, "new hosts\n").unwrap();
    let live_etc = etc_root.join("etc").join("hosts");
    std::fs::write(&live_etc, "original hosts\n").unwrap();
    let etc_p = EtcFileProvider::with_root(etc_root.clone());
    let etc_res = DesiredResource::EtcFile(DesiredEtcFile {
        source_rel: "hosts".into(),
        source_path: src,
        target_normalized: "/etc/hosts".into(),
        mode: Some("0644".into()),
        is_template: false,
        encrypted: false,
        age_identity: None,
        override_existing: false,
        origin: ResourceOrigin::Profile("base".into()),
    });
    let eobs = etc_p.inspect(&ctx, &etc_res, None).unwrap();
    let eplan = etc_p.plan(&ctx, &etc_res, None, &eobs).unwrap();
    assert!(eplan.elevated);
    let eentry = match etc_p.apply(&ctx, &etc_res, &eplan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(std::fs::read_to_string(&live_etc).unwrap(), "new hosts\n");
    let _ = etc_p.prune(&ctx, &eentry).unwrap();
    assert_eq!(
        std::fs::read_to_string(&live_etc).unwrap(),
        "original hosts\n"
    );

    // Task provider: elevated skipped in read_only, applies and removes via metadata on prune.
    let task_p = TaskProvider;
    let task_res = DesiredResource::Task(DesiredTask {
        name: "setup".into(),
        check: "test -f /flag".into(),
        apply: "touch /flag".into(),
        remove: Some("rm -f /flag".into()),
        elevated: true,
        shell: Some("sh".into()),
        override_existing: false,
        origin: ResourceOrigin::Profile("base".into()),
    });
    let ro_ctx = make_ctx(&repo, &home, &state, &facts, &vars, &runner, true);
    let ro_obs = task_p.inspect(&ro_ctx, &task_res, None).unwrap();
    let ro_plan = task_p.plan(&ro_ctx, &task_res, None, &ro_obs).unwrap();
    assert_eq!(ro_plan.kind, PlannedActionKind::Skip);

    runner.stub_exact("sh -c touch /flag", CommandOutput::ok(""));
    let tplan = task_p
        .plan(&ctx, &task_res, None, &InspectState::Absent)
        .unwrap();
    assert!(tplan.elevated);
    let tentry = match task_p.apply(&ctx, &task_res, &tplan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(task_p.prune_requires_elevation(&tentry));
    runner.stub_exact("sh -c rm -f /flag", CommandOutput::ok(""));
    let _ = task_p.prune(&ctx, &tentry).unwrap();
}
