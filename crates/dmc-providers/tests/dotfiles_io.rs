use std::collections::BTreeMap;
use std::sync::Arc;

use dmc_core::test_support::FakeCommandRunner;
use dmc_core::{
    ApplyOutcome, DesiredDotfile, DesiredResource, DotfileMode, InspectState, LocalState,
    MachineFacts, PlaceholderSecretResolver, PlannedActionKind, Provenance, Provider,
    ProviderContext, ResourceOrigin,
};
use dmc_providers::{ConflictChoice, ConflictResolver, DotfileProvider, capture_dotfile};
use tempfile::TempDir;

struct FixedChoice {
    choice: ConflictChoice,
    merge_result: Option<String>,
}

impl ConflictResolver for FixedChoice {
    fn resolve(
        &self,
        _dotfile: &DesiredDotfile,
        _diff: &str,
        _has_base_snapshot: bool,
    ) -> dmc_core::Result<ConflictChoice> {
        Ok(self.choice)
    }

    fn resolve_merge_conflicts(
        &self,
        _target: &std::path::Path,
        merged_with_markers: &str,
    ) -> dmc_core::Result<Option<String>> {
        Ok(self
            .merge_result
            .clone()
            .or_else(|| Some(merged_with_markers.to_string())))
    }
}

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
        yes: false,
        dry_run: false,
        interactive: !read_only,
        read_only,
    }
}

#[test]
fn renders_template_saves_backup_on_overwrite_and_prunes() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();

    let src = repo.join("config.tmpl");
    std::fs::write(&src, "editor={{ editor }}\n").unwrap();

    let df = DesiredDotfile {
        source_rel: "config.tmpl".into(),
        source_path: src,
        target_normalized: ".config/app.conf".into(),
        mode: DotfileMode::Copy,
        is_template: true,
        encrypted: false,
        age_identity: None,
        override_existing: false,
        executable: None,
        origin: ResourceOrigin::Feature("base".into()),
    };
    let resource = DesiredResource::Dotfile(df.clone());
    let mut vars = BTreeMap::new();
    vars.insert("editor".into(), toml::Value::String("nvim".into()));
    let facts =
        MachineFacts::for_validation("m1", Some("linux"), Some("arch"), Some("x86_64"), vec![]);
    let runner = FakeCommandRunner::new();
    let provider = DotfileProvider::new(Arc::new(FixedChoice {
        choice: ConflictChoice::Overwrite,
        merge_result: None,
    }));

    // Create
    let ctx = make_ctx(&repo, &home, &state, &facts, &vars, &runner, false);
    let obs = provider.inspect(&ctx, &resource, None).unwrap();
    assert_eq!(obs, InspectState::Absent);
    let plan = provider.plan(&ctx, &resource, None, &obs).unwrap();
    assert_eq!(plan.kind, PlannedActionKind::Create);
    let out = provider.apply(&ctx, &resource, &plan, None).unwrap();
    let entry = match out {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("expected Changed, got {other:?}"),
    };
    assert_eq!(entry.provenance, Provenance::Installed);
    let live = home.join(".config").join("app.conf");
    assert_eq!(std::fs::read_to_string(&live).unwrap(), "editor=nvim\n");

    // Local drift -> Overwrite saves backup
    std::fs::write(&live, "editor=nano\n").unwrap();
    let obs2 = provider.inspect(&ctx, &resource, Some(&entry)).unwrap();
    assert!(matches!(obs2, InspectState::PresentDrifted { .. }));
    let plan2 = provider.plan(&ctx, &resource, Some(&entry), &obs2).unwrap();
    let out2 = provider
        .apply(&ctx, &resource, &plan2, Some(&entry))
        .unwrap();
    let backup = match out2 {
        ApplyOutcome::Changed {
            backup_path: Some(b),
            ..
        } => b,
        other => panic!("expected backup on overwrite, got {other:?}"),
    };
    assert_eq!(std::fs::read_to_string(backup).unwrap(), "editor=nano\n");
    assert_eq!(std::fs::read_to_string(&live).unwrap(), "editor=nvim\n");

    // Prune removes file
    let prune_out = provider.prune(&ctx, &entry).unwrap();
    assert!(matches!(prune_out, ApplyOutcome::Pruned { .. }));
    assert!(!live.exists());
}

#[test]
fn three_way_merge_and_capture_refuses_template() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();

    // Template capture must be refused.
    let tmpl_df = DesiredDotfile {
        source_rel: "a.tmpl".into(),
        source_path: repo.join("a.tmpl"),
        target_normalized: ".a".into(),
        mode: DotfileMode::Copy,
        is_template: true,
        encrypted: false,
        age_identity: None,
        override_existing: false,
        executable: None,
        origin: ResourceOrigin::Feature("base".into()),
    };
    assert!(capture_dotfile(&home, &tmpl_df).is_err());

    // Static file clean 3-way merge.
    let src = repo.join("app.ini");
    std::fs::write(&src, "line1=base\nline2=base\nline3=base\n").unwrap();
    let df = DesiredDotfile {
        source_rel: "app.ini".into(),
        source_path: src.clone(),
        target_normalized: ".app.ini".into(),
        mode: DotfileMode::Copy,
        is_template: false,
        encrypted: false,
        age_identity: None,
        override_existing: false,
        executable: None,
        origin: ResourceOrigin::Feature("base".into()),
    };
    let resource = DesiredResource::Dotfile(df.clone());
    let vars = BTreeMap::new();
    let facts =
        MachineFacts::for_validation("m1", Some("linux"), Some("arch"), Some("x86_64"), vec![]);
    let runner = FakeCommandRunner::new();
    let merger = DotfileProvider::new(Arc::new(FixedChoice {
        choice: ConflictChoice::Merge,
        merge_result: None,
    }));
    let ctx = make_ctx(&repo, &home, &state, &facts, &vars, &runner, false);

    // Initial write saves base snapshot.
    let obs = merger.inspect(&ctx, &resource, None).unwrap();
    let plan = merger.plan(&ctx, &resource, None, &obs).unwrap();
    let entry = match merger.apply(&ctx, &resource, &plan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(entry.base_snapshot_hash.is_some());

    // Disjoint edits: repo changes line1, local user changes line3.
    std::fs::write(&src, "line1=repo\nline2=base\nline3=base\n").unwrap();
    let live = home.join(".app.ini");
    std::fs::write(&live, "line1=base\nline2=base\nline3=local\n").unwrap();

    let obs2 = merger.inspect(&ctx, &resource, Some(&entry)).unwrap();
    let plan2 = merger.plan(&ctx, &resource, Some(&entry), &obs2).unwrap();
    let _ = merger.apply(&ctx, &resource, &plan2, Some(&entry)).unwrap();
    assert_eq!(
        std::fs::read_to_string(&live).unwrap(),
        "line1=repo\nline2=base\nline3=local\n"
    );

    // Capture updates static source file.
    std::fs::write(&live, "line1=captured\n").unwrap();
    capture_dotfile(&home, &df).unwrap();
    assert_eq!(std::fs::read_to_string(&src).unwrap(), "line1=captured\n");
    let _ = LocalState::default();
}

struct RealSecretStub;
impl dmc_core::SecretResolver for RealSecretStub {
    fn resolve(&self, _uri: &str) -> dmc_core::Result<String> {
        Ok("super-secret-value".to_string())
    }
}

#[test]
fn read_only_check_tracks_secret_template_by_source_hash_without_exposing_secret() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    let state = tmp.path().join("state");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();

    let src = repo.join("secret.conf.tmpl");
    std::fs::write(&src, "token={{ secret(\"pass://Vault/App/Token\") }}\n").unwrap();
    let df = DesiredDotfile {
        source_rel: "secret.conf.tmpl".into(),
        source_path: src.clone(),
        target_normalized: ".secret.conf".into(),
        mode: DotfileMode::Copy,
        is_template: true,
        encrypted: false,
        age_identity: None,
        override_existing: false,
        executable: None,
        origin: ResourceOrigin::Feature("base".into()),
    };
    let resource = DesiredResource::Dotfile(df);
    let vars = BTreeMap::new();
    let facts =
        MachineFacts::for_validation("m1", Some("linux"), Some("arch"), Some("x86_64"), vec![]);
    let runner = FakeCommandRunner::new();
    let provider = DotfileProvider::default();

    let sync_ctx = ProviderContext {
        repo_dir: &repo,
        home_dir: &home,
        state_dir: &state,
        facts: &facts,
        vars: &vars,
        aur_helper: "paru",
        runner: &runner,
        secrets: Arc::new(RealSecretStub),
        yes: true,
        dry_run: false,
        interactive: false,
        read_only: false,
    };
    let obs = provider.inspect(&sync_ctx, &resource, None).unwrap();
    let plan = provider.plan(&sync_ctx, &resource, None, &obs).unwrap();
    let entry = match provider.apply(&sync_ctx, &resource, &plan, None).unwrap() {
        ApplyOutcome::Changed { entry: Some(e), .. } => e,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(entry.contains_secrets);
    assert!(
        entry.base_snapshot_hash.is_none(),
        "must never save plaintext secret base snapshot"
    );
    let local_state_json = serde_json::to_string(&entry).unwrap();
    assert!(!local_state_json.contains("super-secret-value"));

    // Read-only check with PlaceholderSecretResolver reports PresentMatching when source/vars unchanged.
    let ro_ctx = make_ctx(&repo, &home, &state, &facts, &vars, &runner, true);
    let ro_obs = provider.inspect(&ro_ctx, &resource, Some(&entry)).unwrap();
    assert!(matches!(ro_obs, InspectState::PresentMatching { .. }));

    // Changing template source causes read-only check to flag Drift without resolving secrets.
    std::fs::write(
        &src,
        "token={{ secret(\"pass://Vault/App/Token\") }}\n# changed\n",
    )
    .unwrap();
    let ro_obs2 = provider.inspect(&ro_ctx, &resource, Some(&entry)).unwrap();
    assert!(matches!(ro_obs2, InspectState::PresentDrifted { .. }));
}
