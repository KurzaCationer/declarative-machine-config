use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use dmc_core::test_support::FakeCommandRunner;
use dmc_core::{
    ApplyOutcome, CoreError, DesiredResource, ElevationSession, ExecutionPhase, InspectState,
    LocalState, LocalStateEntry, MachineFacts, PlaceholderSecretResolver, PlannedAction,
    PlannedActionKind, Provenance, Provider, ProviderContext, ResourceId, SyncHealth, SyncOptions,
    SyncStatus, ValidationOptions, ValidationSeverity, WorkerRequest, WorkerResponse, build_plan,
    combined_json_schema, execute_plan, resolve_machine_from_repo, validate_repo,
};
use tempfile::TempDir;

#[derive(Clone)]
struct FakeProvider {
    id: &'static str,
    phase: ExecutionPhase,
    elevated: bool,
    live: Arc<Mutex<BTreeSet<String>>>,
    fail_on: Arc<Mutex<Option<String>>>,
    applied: Arc<Mutex<Vec<String>>>,
    pruned: Arc<Mutex<Vec<String>>>,
}

impl FakeProvider {
    fn new(id: &'static str, phase: ExecutionPhase, elevated: bool) -> Self {
        Self {
            id,
            phase,
            elevated,
            live: Arc::new(Mutex::new(BTreeSet::new())),
            fail_on: Arc::new(Mutex::new(None)),
            applied: Arc::new(Mutex::new(Vec::new())),
            pruned: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl Provider for FakeProvider {
    fn id(&self) -> &'static str {
        self.id
    }

    fn phase(&self) -> ExecutionPhase {
        self.phase
    }

    fn requires_elevation(&self, _action: &PlannedActionKind, _resource: &DesiredResource) -> bool {
        self.elevated
    }

    fn prune_requires_elevation(&self, _entry: &LocalStateEntry) -> bool {
        self.elevated
    }

    fn inspect(
        &self,
        _ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> dmc_core::Result<InspectState> {
        let present = self
            .live
            .lock()
            .unwrap()
            .contains(resource.resource_id().item_id());
        if present {
            if local_state_entry.is_some() {
                Ok(InspectState::PresentMatching {
                    content_hash: None,
                    metadata: BTreeMap::new(),
                })
            } else {
                Ok(InspectState::PresentPreExisting {
                    content_hash: None,
                    metadata: BTreeMap::new(),
                })
            }
        } else {
            Ok(InspectState::Absent)
        }
    }

    fn plan(
        &self,
        _ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        local_state_entry: Option<&LocalStateEntry>,
        observed: &InspectState,
    ) -> dmc_core::Result<PlannedAction> {
        let kind = match (observed, local_state_entry) {
            (InspectState::Absent, Some(e)) if e.provenance == Provenance::Installed => {
                PlannedActionKind::Reinstall
            }
            (InspectState::Absent, _) => PlannedActionKind::Create,
            (InspectState::PresentPreExisting { .. }, None) => PlannedActionKind::RecordPreExisting,
            (InspectState::PresentMatching { .. }, _) => PlannedActionKind::Noop,
            _ => PlannedActionKind::Update,
        };
        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: self.id.to_string(),
            phase: self.phase,
            kind,
            elevated: self.elevated && kind.is_mutating(),
            reason: format!("{kind:?}"),
            diff: None,
            requires_interactive_prompt: false,
        })
    }

    fn apply(
        &self,
        _ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        _action: &PlannedAction,
        local_state_entry: Option<&LocalStateEntry>,
    ) -> dmc_core::Result<ApplyOutcome> {
        let id = resource.resource_id().item_id().to_string();
        if self.fail_on.lock().unwrap().as_deref() == Some(id.as_str()) {
            return Err(CoreError::Provider {
                provider: self.id.to_string(),
                resource_id: resource.resource_id().to_string(),
                message: "simulated crash".to_string(),
            });
        }
        self.live.lock().unwrap().insert(id.clone());
        self.applied.lock().unwrap().push(id.clone());
        let provenance = local_state_entry
            .map(|e| e.provenance)
            .unwrap_or(Provenance::Installed);
        Ok(ApplyOutcome::Changed {
            entry: Some(LocalStateEntry::new(self.id, id, provenance)),
            message: "applied".to_string(),
            backup_path: None,
        })
    }

    fn prune(
        &self,
        _ctx: &ProviderContext<'_>,
        entry: &LocalStateEntry,
    ) -> dmc_core::Result<ApplyOutcome> {
        self.live.lock().unwrap().remove(&entry.id);
        self.pruned.lock().unwrap().push(entry.id.clone());
        Ok(ApplyOutcome::Pruned {
            message: "pruned".to_string(),
        })
    }
}

struct FakeElevationSession {
    requests: Arc<Mutex<Vec<String>>>,
    shutdown_called: Arc<Mutex<bool>>,
    providers: BTreeMap<String, FakeProvider>,
}

impl ElevationSession for FakeElevationSession {
    fn execute(&mut self, request: &WorkerRequest) -> dmc_core::Result<WorkerResponse> {
        match request {
            WorkerRequest::Apply {
                resource,
                local_state_entry,
                ..
            } => {
                self.requests
                    .lock()
                    .unwrap()
                    .push(format!("apply:{}", resource.resource_id()));
                let p = &self.providers[resource.provider()];
                p.live
                    .lock()
                    .unwrap()
                    .insert(resource.resource_id().item_id().to_string());
                let prov = local_state_entry
                    .as_ref()
                    .map(|e| e.provenance)
                    .unwrap_or(Provenance::Installed);
                Ok(WorkerResponse::Completed {
                    outcome: Box::new(ApplyOutcome::Changed {
                        entry: Some(LocalStateEntry::new(
                            resource.provider(),
                            resource.resource_id().item_id(),
                            prov,
                        )),
                        message: "elevated apply".to_string(),
                        backup_path: None,
                    }),
                })
            }
            WorkerRequest::Prune {
                local_state_entry, ..
            } => {
                self.requests
                    .lock()
                    .unwrap()
                    .push(format!("prune:{}", local_state_entry.resource_id()));
                let p = &self.providers[&local_state_entry.provider];
                p.live.lock().unwrap().remove(&local_state_entry.id);
                Ok(WorkerResponse::Completed {
                    outcome: Box::new(ApplyOutcome::Pruned {
                        message: "elevated prune".to_string(),
                    }),
                })
            }
            _ => Ok(WorkerResponse::Ack),
        }
    }

    fn shutdown(&mut self) -> dmc_core::Result<()> {
        *self.shutdown_called.lock().unwrap() = true;
        Ok(())
    }
}

fn write_file(root: &std::path::Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

#[test]
fn detects_feature_cycles_and_missing_includes() {
    let tmp = TempDir::new().unwrap();
    write_file(tmp.path(), "features/a.toml", "include = [\"b\"]\n");
    write_file(tmp.path(), "features/b.toml", "include = [\"a\"]\n");
    write_file(
        tmp.path(),
        "machines/m1.toml",
        "os = \"linux\"\ndistro = \"arch\"\narch = \"x86_64\"\nfeatures = [\"a\"]\n",
    );

    let report = validate_repo(tmp.path(), &ValidationOptions::default());
    assert!(!report.is_ok());
    assert!(
        report
            .issues
            .iter()
            .any(|i| i.message.contains("a -> b -> a"))
    );
}

#[test]
fn enforces_single_override_and_machine_beats_feature() {
    let tmp = TempDir::new().unwrap();
    write_file(tmp.path(), "features/f1/files/a.txt", "from f1");
    write_file(tmp.path(), "features/f2/files/b.txt", "from f2");
    write_file(
        tmp.path(),
        "features/f1/feature.toml",
        "[[dotfiles]]\nsource = \"a.txt\"\ntarget = \"~/.testrc\"\n",
    );
    write_file(
        tmp.path(),
        "features/f2/feature.toml",
        "[[dotfiles]]\nsource = \"b.txt\"\ntarget = \"~/.testrc\"\n",
    );
    write_file(
        tmp.path(),
        "machines/m1.toml",
        "os = \"linux\"\ndistro = \"arch\"\narch = \"x86_64\"\nfeatures = [\"f1\", \"f2\"]\n",
    );

    // 0 overrides -> fail
    let r = validate_repo(tmp.path(), &ValidationOptions::default());
    assert!(!r.is_ok());
    assert!(r.issues[0].message.contains("no `override = true`"));

    // 2 overrides -> fail
    write_file(
        tmp.path(),
        "features/f1/feature.toml",
        "[[dotfiles]]\nsource = \"a.txt\"\ntarget = \"~/.testrc\"\noverride = true\n",
    );
    write_file(
        tmp.path(),
        "features/f2/feature.toml",
        "[[dotfiles]]\nsource = \"b.txt\"\ntarget = \"~/.testrc\"\noverride = true\n",
    );
    let r = validate_repo(tmp.path(), &ValidationOptions::default());
    assert!(!r.is_ok());
    assert!(r.issues[0].message.contains("expected exactly 1"));

    // 1 override -> pass
    write_file(
        tmp.path(),
        "features/f1/feature.toml",
        "[[dotfiles]]\nsource = \"a.txt\"\ntarget = \"~/.testrc\"\n",
    );
    let r = validate_repo(tmp.path(), &ValidationOptions::default());
    assert!(r.is_ok(), "unexpected issues: {:?}", r.issues);

    // Machine-level definition beats both features even with 0 overrides on features
    write_file(
        tmp.path(),
        "features/f2/feature.toml",
        "[[dotfiles]]\nsource = \"b.txt\"\ntarget = \"~/.testrc\"\n",
    );
    write_file(tmp.path(), "files/m.txt", "from machine");
    write_file(
        tmp.path(),
        "machines/m1.toml",
        "os = \"linux\"\ndistro = \"arch\"\narch = \"x86_64\"\nfeatures = [\"f1\", \"f2\"]\n[[dotfiles]]\nsource = \"m.txt\"\ntarget = \"~/.testrc\"\n",
    );
    let resolved = resolve_machine_from_repo(tmp.path(), "m1", None, &BTreeMap::new()).unwrap();
    assert_eq!(resolved.resources.len(), 1);
    match &resolved.resources[0] {
        dmc_core::DesiredResource::Dotfile(d) => assert_eq!(d.source_rel, "m.txt"),
        other => panic!("expected dotfile, got {other:?}"),
    }
}

#[test]
fn variable_layering_and_secret_placeholder_dry_render() {
    let tmp = TempDir::new().unwrap();
    write_file(
        tmp.path(),
        "features/base/feature.toml",
        "always = true\n[vars]\neditor = \"vim\"\ntheme = \"dark\"\n[[dotfiles]]\nsource = \"cfg.tmpl\"\ntarget = \"~/.cfg\"\n",
    );
    write_file(
        tmp.path(),
        "features/base/files/cfg.tmpl",
        "os={{ os }}\nfeatures={{ features | join(',') }}\neditor={{ editor }}\ntheme={{ theme }}\nlocal={{ local_only }}\nsecret={{ secret(\"pass://Vault/Item/Key\") }}\n",
    );
    write_file(
        tmp.path(),
        "machines/m1.toml",
        "os = \"linux\"\ndistro = \"arch\"\narch = \"x86_64\"\nfeatures = [\"base\"]\n[vars]\neditor = \"nvim\"\n",
    );

    let mut local_vars = BTreeMap::new();
    local_vars.insert("local_only".into(), toml::Value::String("yes".into()));
    let report = validate_repo(
        tmp.path(),
        &ValidationOptions {
            strict: true,
            local_vars: local_vars.clone(),
        },
    );
    assert!(report.is_ok(), "unexpected issues: {:?}", report.issues);

    // Missing variable fails strict dry-render
    let bad = validate_repo(tmp.path(), &ValidationOptions::default());
    assert!(!bad.is_ok());
    assert!(bad.issues.iter().any(|i| i.code == "template_render"));
}

#[test]
fn dangling_exclude_warns_normally_and_errors_under_strict() {
    let tmp = TempDir::new().unwrap();
    write_file(
        tmp.path(),
        "features/base.toml",
        "always = true\n[packages]\npacman = [\"git\"]\n",
    );
    write_file(
        tmp.path(),
        "machines/m1.toml",
        "os = \"linux\"\ndistro = \"arch\"\narch = \"x86_64\"\nfeatures = [\"base\"]\nexclude = [\"pacman:nano\", \"pacman:git\"]\n",
    );

    let warn_report = validate_repo(tmp.path(), &ValidationOptions::default());
    assert!(warn_report.is_ok());
    assert_eq!(warn_report.warning_count(), 1);
    assert_eq!(warn_report.issues[0].severity, ValidationSeverity::Warning);

    let strict_report = validate_repo(
        tmp.path(),
        &ValidationOptions {
            strict: true,
            local_vars: BTreeMap::new(),
        },
    );
    assert!(!strict_report.is_ok());
    assert_eq!(strict_report.error_count(), 1);
}

#[test]
fn provenance_orphan_pruning_reinstall_and_crash_recovery() {
    let tmp = TempDir::new().unwrap();
    let state_path = tmp.path().join("state.json");
    write_file(
        tmp.path(),
        "machines/m1.toml",
        "os = \"linux\"\ndistro = \"arch\"\narch = \"x86_64\"\n[packages]\npacman = [\"git\", \"ripgrep\", \"fd\"]\n",
    );

    let pacman = FakeProvider::new("pacman", ExecutionPhase::Packages, true);
    // Simulate `git` pre-existing before `dmc` ever ran.
    pacman.live.lock().unwrap().insert("git".into());

    let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
    providers.insert("pacman".into(), Box::new(pacman.clone()));

    let mut fake_map = BTreeMap::new();
    fake_map.insert("pacman".to_string(), pacman.clone());

    let runner = FakeCommandRunner::new();
    let resolved = resolve_machine_from_repo(
        tmp.path(),
        "m1",
        Some(MachineFacts::for_validation(
            "m1",
            Some("linux"),
            Some("arch"),
            Some("x86_64"),
            vec![],
        )),
        &BTreeMap::new(),
    )
    .unwrap();
    let ctx = ProviderContext {
        repo_dir: tmp.path(),
        home_dir: tmp.path(),
        state_dir: tmp.path(),
        facts: &resolved.facts,
        vars: &resolved.vars,
        aur_helper: "paru",
        runner: &runner,
        secrets: Arc::new(PlaceholderSecretResolver),
        yes: true,
        dry_run: false,
        interactive: false,
        read_only: false,
    };

    let mut local_state = LocalState::default();
    let opens = Arc::new(Mutex::new(0usize));
    let reqs = Arc::new(Mutex::new(Vec::new()));
    let shutdown = Arc::new(Mutex::new(false));

    // Sync 1: `git` recorded as pre-existing, `fd` and `ripgrep` installed via ONE elevated session.
    let plan = build_plan(&ctx, &resolved, &local_state, &providers, None).unwrap();
    let report = execute_plan(
        &ctx,
        &plan,
        &mut local_state,
        &state_path,
        &providers,
        &SyncOptions {
            machine_id: "m1".to_string(),
            yes: true,
            ..Default::default()
        },
        || {
            *opens.lock().unwrap() += 1;
            Ok(Box::new(FakeElevationSession {
                requests: Arc::clone(&reqs),
                shutdown_called: Arc::clone(&shutdown),
                providers: fake_map.clone(),
            }))
        },
    )
    .unwrap();
    assert!(report.is_ok());
    assert_eq!(*opens.lock().unwrap(), 1);
    assert!(*shutdown.lock().unwrap());

    let reloaded = LocalState::load(&state_path).unwrap();
    assert_eq!(
        reloaded
            .get(&ResourceId::new("pacman", "git"))
            .unwrap()
            .provenance,
        Provenance::PreExisting
    );
    assert_eq!(
        reloaded
            .get(&ResourceId::new("pacman", "ripgrep"))
            .unwrap()
            .provenance,
        Provenance::Installed
    );

    // Manually uninstall `fd` -> next sync plans Reinstall.
    pacman.live.lock().unwrap().remove("fd");
    let plan2 = build_plan(&ctx, &resolved, &reloaded, &providers, None).unwrap();
    let fd_action = plan2
        .items
        .iter()
        .find(|i| i.action().resource_id == ResourceId::new("pacman", "fd"))
        .unwrap()
        .action();
    assert_eq!(fd_action.kind, PlannedActionKind::Reinstall);

    // Remove BOTH `git` (pre-existing) and `ripgrep` (installed) from config:
    // ONLY `ripgrep` should be pruned!
    write_file(
        tmp.path(),
        "machines/m1.toml",
        "os = \"linux\"\ndistro = \"arch\"\narch = \"x86_64\"\n[packages]\npacman = [\"fd\"]\n",
    );
    let resolved2 = resolve_machine_from_repo(
        tmp.path(),
        "m1",
        Some(MachineFacts::for_validation(
            "m1",
            Some("linux"),
            Some("arch"),
            Some("x86_64"),
            vec![],
        )),
        &BTreeMap::new(),
    )
    .unwrap();
    let plan3 = build_plan(&ctx, &resolved2, &reloaded, &providers, None).unwrap();
    assert!(
        plan3
            .skipped_pre_existing_orphans
            .contains(&ResourceId::new("pacman", "git"))
    );
    assert!(plan3.items.iter().any(|i| {
        i.action().kind == PlannedActionKind::Prune
            && i.action().resource_id == ResourceId::new("pacman", "ripgrep")
    }));

    // Crash recovery test: fail on second unprivileged resource; first must already be persisted.
    let state_crash = tmp.path().join("crash-state.json");
    let scoop = FakeProvider::new("scoop", ExecutionPhase::Packages, false);
    *scoop.fail_on.lock().unwrap() = Some("b".into());
    let mut scoop_providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
    scoop_providers.insert("scoop".into(), Box::new(scoop));
    write_file(
        tmp.path(),
        "machines/m2.toml",
        "os = \"windows\"\ndistro = \"windows11\"\narch = \"x86_64\"\n[packages]\nscoop = [\"a\", \"b\"]\n",
    );
    let resolved_crash = resolve_machine_from_repo(
        tmp.path(),
        "m2",
        Some(MachineFacts::for_validation(
            "m2",
            Some("windows"),
            Some("windows11"),
            Some("x86_64"),
            vec![],
        )),
        &BTreeMap::new(),
    )
    .unwrap();
    let mut crash_local_state = LocalState::default();
    let crash_plan = build_plan(
        &ctx,
        &resolved_crash,
        &crash_local_state,
        &scoop_providers,
        None,
    )
    .unwrap();
    let crash_report = execute_plan(
        &ctx,
        &crash_plan,
        &mut crash_local_state,
        &state_crash,
        &scoop_providers,
        &SyncOptions {
            machine_id: "m2".to_string(),
            ..Default::default()
        },
        || panic!("should not elevate"),
    )
    .unwrap();
    assert!(crash_report.aborted);
    let after_crash = LocalState::load(&state_crash).unwrap();
    assert!(after_crash.get(&ResourceId::new("scoop", "a")).is_some());
    assert!(after_crash.get(&ResourceId::new("scoop", "b")).is_none());
}

#[test]
fn schema_and_sync_status_serialize_cleanly() {
    let schema = combined_json_schema();
    assert!(schema["definitions"]["machine"].is_object());
    assert!(schema["definitions"]["feature"].is_object());
    assert!(schema["definitions"]["sync_status"].is_object());

    let status = SyncStatus {
        state: SyncHealth::Converged,
        machine_id: Some("arch-box".into()),
        repo_dir: None,
        repo_commit: Some("abc1234".into()),
        repo_dirty: false,
        behind_commits: 0,
        pending_actions: 0,
        orphan_count: 0,
        drifted_dotfiles: 0,
        last_sync_at: None,
        checked_at: chrono::Utc::now(),
        summary: "all converged".into(),
        errors: vec![],
    };
    assert_eq!(status.format_prompt(), "");
    assert!(status.format_waybar().contains("converged"));
}

#[test]
fn cross_platform_feature_filters_providers_and_resolves_scoped_overrides() {
    let tmp = TempDir::new().unwrap();
    write_file(tmp.path(), "files/default.conf", "default");
    write_file(tmp.path(), "files/linux.conf", "linux");
    write_file(tmp.path(), "files/cachyos.conf", "cachyos");
    write_file(tmp.path(), "files/win.conf", "windows");
    write_file(
        tmp.path(),
        "features/base.toml",
        r#"
description = "Baseline"
always = true

[packages]
pacman = ["ripgrep"]
winget = ["BurntSushi.ripgrep.MSVC"]

[vars]
shell = "sh"

[[dotfiles]]
source = "default.conf"
target = "~/.app.conf"

[os.linux.vars]
shell = "zsh"

[[os.linux.dotfiles]]
source = "linux.conf"
target = "~/.app.conf"

[distro.arch.vars]
aur_note = "arch-family"

[distro.cachyos.vars]
shell = "fish"

[[distro.cachyos.dotfiles]]
source = "cachyos.conf"
target = "~/.app.conf"

[os.windows.vars]
shell = "pwsh"

[[os.windows.dotfiles]]
source = "win.conf"
target = "~/.app.conf"
"#,
    );
    write_file(
        tmp.path(),
        "machines/cachy.toml",
        "os = \"linux\"\ndistro = \"cachyos\"\ndistro_like = [\"arch\"]\narch = \"x86_64\"\nfeatures = [\"base\"]\n",
    );
    write_file(
        tmp.path(),
        "machines/win.toml",
        "os = \"windows\"\ndistro = \"windows11\"\narch = \"x86_64\"\nfeatures = [\"base\"]\n",
    );

    let report = validate_repo(
        tmp.path(),
        &ValidationOptions {
            strict: true,
            ..Default::default()
        },
    );
    assert!(report.is_ok(), "unexpected issues: {:?}", report.issues);
    assert_eq!(report.features_checked, 1);
    assert_eq!(report.machines_checked, 2);

    // On CachyOS: pacman included, winget filtered out, distro.cachyos beats os.linux beats top-level.
    let cachy = resolve_machine_from_repo(tmp.path(), "cachy", None, &BTreeMap::new()).unwrap();
    assert_eq!(cachy.vars["shell"], toml::Value::String("fish".into()));
    assert_eq!(
        cachy.vars["aur_note"],
        toml::Value::String("arch-family".into())
    );
    let cachy_ids: BTreeSet<String> = cachy
        .resources
        .iter()
        .map(|r| r.resource_id().to_string())
        .collect();
    assert!(cachy_ids.contains("pacman:ripgrep"));
    assert!(!cachy_ids.contains("winget:BurntSushi.ripgrep.MSVC"));
    let cachy_df = cachy
        .resources
        .iter()
        .find_map(|r| match r {
            DesiredResource::Dotfile(d) => Some(d),
            _ => None,
        })
        .unwrap();
    assert_eq!(cachy_df.source_rel, "cachyos.conf");

    // On Windows: winget included, pacman filtered out, os.windows beats top-level.
    let win = resolve_machine_from_repo(tmp.path(), "win", None, &BTreeMap::new()).unwrap();
    assert_eq!(win.vars["shell"], toml::Value::String("pwsh".into()));
    let win_ids: BTreeSet<String> = win
        .resources
        .iter()
        .map(|r| r.resource_id().to_string())
        .collect();
    assert!(win_ids.contains("winget:BurntSushi.ripgrep.MSVC"));
    assert!(!win_ids.contains("pacman:ripgrep"));
    let win_df = win
        .resources
        .iter()
        .find_map(|r| match r {
            DesiredResource::Dotfile(d) => Some(d),
            _ => None,
        })
        .unwrap();
    assert_eq!(win_df.source_rel, "win.conf");
}

#[test]
fn enforces_always_features_layout_and_rejects_impossible_configs() {
    // 1. Legacy profiles/ layout rejected with clear migration hint.
    let legacy = TempDir::new().unwrap();
    write_file(legacy.path(), "profiles/base/profile.toml", "[packages]\n");
    let r = validate_repo(legacy.path(), &ValidationOptions::default());
    assert!(!r.is_ok());
    assert_eq!(r.issues[0].code, "legacy_layout");

    // 2. Duplicate flat + directory feature rejected.
    let dup = TempDir::new().unwrap();
    write_file(dup.path(), "features/gaming.toml", "[packages]\n");
    write_file(dup.path(), "features/gaming/feature.toml", "[packages]\n");
    let r = validate_repo(dup.path(), &ValidationOptions::default());
    assert!(!r.is_ok());
    assert_eq!(r.issues[0].code, "duplicate_feature");

    // 3. Incomplete feature directory rejected.
    let inc = TempDir::new().unwrap();
    std::fs::create_dir_all(inc.path().join("features/broken")).unwrap();
    let r = validate_repo(inc.path(), &ValidationOptions::default());
    assert!(!r.is_ok());
    assert_eq!(r.issues[0].code, "incomplete_feature_dir");

    // 4. Missing always=true feature, incompatible feature, wrong-OS machine provider,
    //    and impossible scoped provider inside feature are ALL hard errors.
    let imp = TempDir::new().unwrap();
    write_file(imp.path(), "features/base.toml", "always = true\n");
    write_file(
        imp.path(),
        "features/hyprland.toml",
        "[when]\nos = [\"linux\"]\n[os.windows.vars]\nbad = true\n",
    );
    write_file(
        imp.path(),
        "features/bad-scope.toml",
        "[os.windows.packages]\npacman = [\"git\"]\n[distro.ubuntu.packages]\npacman = [\"fd\"]\n",
    );
    write_file(
        imp.path(),
        "machines/win1.toml",
        "os = \"windows\"\ndistro = \"windows11\"\narch = \"x86_64\"\nfeatures = [\"hyprland\"]\n[packages]\npacman = [\"htop\"]\n",
    );
    let r = validate_repo(imp.path(), &ValidationOptions::default());
    let codes: BTreeSet<&str> = r.issues.iter().map(|i| i.code.as_str()).collect();
    assert!(codes.contains("missing_always_feature"), "codes: {codes:?}");
    assert!(codes.contains("incompatible_feature"), "codes: {codes:?}");
    assert!(
        codes.contains("incompatible_machine_provider"),
        "codes: {codes:?}"
    );
    assert!(
        codes.contains("impossible_platform_scope"),
        "codes: {codes:?}"
    );
    assert!(
        codes.contains("impossible_platform_provider"),
        "codes: {codes:?}"
    );

    // 5. Missing required platform fields fail parse/validation.
    let missing_fields = TempDir::new().unwrap();
    write_file(
        missing_fields.path(),
        "machines/incomplete.toml",
        "os = \"linux\"\n",
    );
    let r = validate_repo(missing_fields.path(), &ValidationOptions::default());
    assert!(!r.is_ok());
}

#[test]
fn machine_platform_compatibility_matches_os_and_distro_family() {
    let cachy = MachineFacts::for_validation_with_distro_like(
        "host",
        Some("linux"),
        Some("cachyos"),
        &["arch".into()],
        Some("x86_64"),
        vec![],
    );
    assert!(cachy.is_compatible_with_machine("linux", "arch", &[]));
    assert!(cachy.is_compatible_with_machine("linux", "endeavouros", &["arch".into()]));
    assert!(!cachy.is_compatible_with_machine("linux", "ubuntu", &["debian".into()]));
    assert!(!cachy.is_compatible_with_machine("windows", "windows11", &[]));

    let win = MachineFacts::for_validation(
        "win",
        Some("windows"),
        Some("windows11"),
        Some("x86_64"),
        vec![],
    );
    assert!(win.is_compatible_with_machine("windows", "windows11", &[]));
    assert!(!win.is_compatible_with_machine("linux", "arch", &[]));
}
