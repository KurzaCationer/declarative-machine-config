use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use dmc_core::command::CommandOutput;
use dmc_core::test_support::FakeCommandRunner;
use dmc_core::{
    ApplyOutcome, DesiredResource, ElevationSession, ExecutionPhase, InspectState, LocalState,
    LocalStateEntry, PlaceholderSecretResolver, PlannedAction, PlannedActionKind, Provenance,
    Provider, ProviderContext, ResourceId, SyncOptions, ValidationOptions, WorkerRequest,
    WorkerResponse, build_plan, execute_plan, resolve_machine_from_repo, validate_repo,
};
use tempfile::TempDir;

fn write_file(root: &std::path::Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

#[derive(Clone)]
struct MockProvider {
    id: &'static str,
    phase: ExecutionPhase,
    allow_pre_existing_prune: bool,
    live: Arc<Mutex<BTreeSet<String>>>,
    skip_ids: Arc<Mutex<BTreeSet<String>>>,
    pruned_order: Arc<Mutex<Vec<String>>>,
    fail_on: Arc<Mutex<Option<String>>>,
}

impl MockProvider {
    fn new(
        id: &'static str,
        phase: ExecutionPhase,
        allow_pre_existing_prune: bool,
        pruned_order: Arc<Mutex<Vec<String>>>,
    ) -> Self {
        Self {
            id,
            phase,
            allow_pre_existing_prune,
            live: Arc::new(Mutex::new(BTreeSet::new())),
            skip_ids: Arc::new(Mutex::new(BTreeSet::new())),
            pruned_order,
            fail_on: Arc::new(Mutex::new(None)),
        }
    }
}

impl Provider for MockProvider {
    fn id(&self) -> &'static str {
        self.id
    }

    fn phase(&self) -> ExecutionPhase {
        self.phase
    }

    fn requires_elevation(&self, _action: &PlannedActionKind, _resource: &DesiredResource) -> bool {
        false
    }

    fn can_prune_pre_existing(&self, entry: &LocalStateEntry) -> bool {
        self.allow_pre_existing_prune
            && entry
                .metadata
                .get("prior_modified")
                .and_then(|v| v.as_bool())
                == Some(true)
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
        _local_state_entry: Option<&LocalStateEntry>,
        observed: &InspectState,
    ) -> dmc_core::Result<PlannedAction> {
        let kind = match observed {
            InspectState::Absent => PlannedActionKind::Create,
            InspectState::PresentPreExisting { .. } => PlannedActionKind::RecordPreExisting,
            _ => PlannedActionKind::Noop,
        };
        Ok(PlannedAction {
            resource_id: resource.resource_id(),
            provider: self.id.to_string(),
            phase: self.phase,
            kind,
            elevated: false,
            reason: "mock".to_string(),
            diff: None,
            requires_interactive_prompt: false,
        })
    }

    fn apply(
        &self,
        _ctx: &ProviderContext<'_>,
        resource: &DesiredResource,
        _action: &PlannedAction,
        _local_state_entry: Option<&LocalStateEntry>,
    ) -> dmc_core::Result<ApplyOutcome> {
        let item = resource.resource_id().item_id().to_string();
        if self.fail_on.lock().unwrap().as_deref() == Some(item.as_str()) {
            return Err(dmc_core::CoreError::Provider {
                provider: self.id.to_string(),
                resource_id: resource.resource_id().to_string(),
                message: "boom".to_string(),
            });
        }
        if self.skip_ids.lock().unwrap().contains(&item) {
            return Ok(ApplyOutcome::Skipped {
                message: "skipped".to_string(),
            });
        }
        self.live.lock().unwrap().insert(item.clone());
        Ok(ApplyOutcome::Changed {
            entry: Some(LocalStateEntry::new(self.id, item, Provenance::Installed)),
            message: "changed".to_string(),
            backup_path: None,
        })
    }

    fn prune(
        &self,
        _ctx: &ProviderContext<'_>,
        entry: &LocalStateEntry,
    ) -> dmc_core::Result<ApplyOutcome> {
        self.pruned_order
            .lock()
            .unwrap()
            .push(format!("{}:{}", entry.provider, entry.id));
        Ok(ApplyOutcome::Pruned {
            message: "pruned".to_string(),
        })
    }
}

struct RecordingElevation {
    requests: Arc<Mutex<Vec<String>>>,
}

impl ElevationSession for RecordingElevation {
    fn execute(&mut self, request: &WorkerRequest) -> dmc_core::Result<WorkerResponse> {
        match request {
            WorkerRequest::RunHook { hook, .. } => {
                self.requests
                    .lock()
                    .unwrap()
                    .push(format!("hook:{}", hook.name));
                Ok(WorkerResponse::Completed {
                    outcome: Box::new(ApplyOutcome::Changed {
                        entry: None,
                        message: format!("ran elevated hook:{}", hook.name),
                        backup_path: None,
                    }),
                })
            }
            _ => Ok(WorkerResponse::Ack),
        }
    }

    fn shutdown(&mut self) -> dmc_core::Result<()> {
        Ok(())
    }
}

#[test]
fn validates_m2_manifests_and_collision_rules() {
    let tmp = TempDir::new().unwrap();
    write_file(
        tmp.path(),
        "features/f1.toml",
        r#"
[toolchains]
mise = ["node@22"]
uv = ["ruff"]
rustup_components = ["clippy", { name = "miri", toolchain = "nightly" }]

[[directories]]
path = "~/Projects"

[[git_repos]]
url = "https://example.com/a.git"
target = "~/Projects/a"
update = "ff-only"

[os_settings]
[[os_settings.registry]]
key = "HKCU\\Software\\Test"
name = "Flag"
value_type = "dword"
value = 1

[[os_settings.env]]
name = "EDITOR"
value = "nvim"
scope = "user"

[[os_settings.path]]
entry = "~/.local/bin"
scope = "user"

[[os_settings.systemd]]
unit = "syncthing.service"
scope = "user"
enabled = true

[[tasks]]
name = "setup"
check = "true"
apply = "echo ok"

[[hooks]]
name = "reload"
watch = ["dotfile:.config/hypr/*", "os-env:user:EDITOR"]
command = "echo reload"
"#,
    );
    write_file(
        tmp.path(),
        "features/f2.toml",
        r#"
[[directories]]
path = "~/Projects"

[os_settings]
[[os_settings.path]]
entry = "~/.local/bin/"
scope = "user"

[[git_repos]]
url = "https://example.com/b.git"
target = "~/Projects/a"
"#,
    );
    write_file(
        tmp.path(),
        "machines/m1.toml",
        "os = \"linux\"\ndistro = \"arch\"\narch = \"x86_64\"\nfeatures = [\"f1\", \"f2\"]\n",
    );

    // Collision on git-repo:~/Projects/a without override=true must fail!
    let report = validate_repo(tmp.path(), &ValidationOptions::default());
    assert!(!report.is_ok());
    assert!(
        report
            .issues
            .iter()
            .any(|i| i.message.contains("git-repo:Projects/a"))
    );

    // Adding override = true in f2 resolves collision; dirs and os.path union cleanly!
    write_file(
        tmp.path(),
        "features/f2.toml",
        r#"
[[directories]]
path = "~/Projects"

[os_settings]
[[os_settings.path]]
entry = "~/.local/bin/"
scope = "user"

[[git_repos]]
url = "https://example.com/b.git"
target = "~/Projects/a"
override = true
"#,
    );
    let ok_report = validate_repo(
        tmp.path(),
        &ValidationOptions {
            strict: true,
            ..Default::default()
        },
    );
    assert!(
        ok_report.is_ok(),
        "unexpected issues: {:?}",
        ok_report.issues
    );

    let resolved = resolve_machine_from_repo(tmp.path(), "m1", None, &BTreeMap::new()).unwrap();
    let dir_count = resolved
        .resources
        .iter()
        .filter(|r| r.provider() == "directory")
        .count();
    let path_count = resolved
        .resources
        .iter()
        .filter(|r| r.provider() == "os-path")
        .count();
    assert_eq!(dir_count, 1, "directories must deduplicate");
    assert_eq!(path_count, 1, "os.path entries must deduplicate");
}

#[test]
fn rejects_plaintext_age_keys_and_invalid_m2_fields() {
    let tmp = TempDir::new().unwrap();
    write_file(
        tmp.path(),
        "machines/bad-linux.toml",
        r#"
os = "linux"
distro = "arch"
arch = "x86_64"

[secrets]
age_identity_file = "AGE-SECRET-KEY-1THISSHOULDNOTBEINMANIFEST"
age_passphrase_ref = "not-a-pass-uri"

[os_settings]
[[os_settings.env]]
name = "BAD=NAME"
value = "x"

[[os_settings.systemd]]
unit = "foo.service"

[[tasks]]
name = "empty-apply"
check = "true"
apply = "   "

[[hooks]]
name = "bad-hook"
watch = ["no-colon"]
command = "echo hi"
"#,
    );
    write_file(
        tmp.path(),
        "machines/bad-win.toml",
        r#"
os = "windows"
distro = "windows11"
arch = "x86_64"

[os_settings]
[[os_settings.registry]]
key = "HKCU\\Software\\Test"
name = "BadDword"
value_type = "dword"
value = "not-an-integer"
"#,
    );

    let report = validate_repo(tmp.path(), &ValidationOptions::default());
    let codes: BTreeSet<&str> = report.issues.iter().map(|i| i.code.as_str()).collect();
    assert!(codes.contains("plaintext_secret_in_manifest"));
    assert!(codes.contains("invalid_secret_ref"));
    assert!(codes.contains("invalid_registry_value"));
    assert!(codes.contains("invalid_env_var"));
    assert!(codes.contains("invalid_systemd_unit"));
    assert!(codes.contains("invalid_task"));
    assert!(codes.contains("invalid_hook_watch"));
}

#[test]
fn hooks_deduplicate_skip_on_no_change_and_use_single_elevation_session() {
    let tmp = TempDir::new().unwrap();
    let state_path = tmp.path().join("state.json");
    write_file(
        tmp.path(),
        "machines/m1.toml",
        r#"
os = "linux"
distro = "arch"
arch = "x86_64"
[packages]
pacman = ["a", "b"]

[[hooks]]
name = "rebuild"
watch = ["pacman:a", "pacman:b"]
command = "echo rebuild"

[[hooks]]
name = "elev-reload"
watch = ["pacman:*"]
command = "systemctl daemon-reload"
elevated = true
"#,
    );

    let pruned = Arc::new(Mutex::new(Vec::new()));
    let pacman = MockProvider::new("pacman", ExecutionPhase::Packages, false, pruned);
    let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
    providers.insert("pacman".into(), Box::new(pacman.clone()));

    let runner = FakeCommandRunner::new();
    runner.stub_exact("sh -c echo rebuild", CommandOutput::ok("rebuilt"));

    let resolved = resolve_machine_from_repo(tmp.path(), "m1", None, &BTreeMap::new()).unwrap();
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
    let elev_opens = Arc::new(Mutex::new(0usize));
    let elev_reqs = Arc::new(Mutex::new(Vec::new()));

    // Both `a` and `b` change -> `rebuild` runs EXACTLY ONCE; `elev-reload` uses elevation.
    let plan = build_plan(&ctx, &resolved, &local_state, &providers, None).unwrap();
    assert_eq!(plan.hooks.len(), 2);
    assert!(plan.has_elevated_actions());

    let report = execute_plan(
        &ctx,
        &plan,
        &mut local_state,
        &state_path,
        &providers,
        &SyncOptions {
            machine_id: "m1".into(),
            yes: true,
            ..Default::default()
        },
        || {
            *elev_opens.lock().unwrap() += 1;
            Ok(Box::new(RecordingElevation {
                requests: Arc::clone(&elev_reqs),
            }))
        },
    )
    .unwrap();
    assert!(report.is_ok());
    assert_eq!(report.hook_results.len(), 2);
    assert_eq!(runner.recorded_lines(), vec!["sh -c echo rebuild"]);
    assert_eq!(*elev_opens.lock().unwrap(), 1);
    assert_eq!(*elev_reqs.lock().unwrap(), vec!["hook:elev-reload"]);

    // Subsequent sync: both `a` and `b` already match -> NO hooks execute.
    let plan2 = build_plan(&ctx, &resolved, &local_state, &providers, None).unwrap();
    assert!(plan2.hooks.is_empty());
    let report2 = execute_plan(
        &ctx,
        &plan2,
        &mut local_state,
        &state_path,
        &providers,
        &SyncOptions {
            machine_id: "m1".into(),
            yes: true,
            ..Default::default()
        },
        || panic!("should not elevate when no hooks trigger"),
    )
    .unwrap();
    assert!(report2.hook_results.is_empty());

    // Skipped watched resource must NOT trigger hook.
    pacman.live.lock().unwrap().clear();
    pacman.skip_ids.lock().unwrap().insert("a".into());
    pacman.skip_ids.lock().unwrap().insert("b".into());
    let mut empty_local_state = LocalState::default();
    let plan3 = build_plan(&ctx, &resolved, &empty_local_state, &providers, None).unwrap();
    let report3 = execute_plan(
        &ctx,
        &plan3,
        &mut empty_local_state,
        &state_path,
        &providers,
        &SyncOptions {
            machine_id: "m1".into(),
            yes: true,
            ..Default::default()
        },
        || panic!("should not elevate when watched resources were skipped"),
    )
    .unwrap();
    assert!(report3.hook_results.is_empty());
}

#[test]
fn reversible_os_settings_prune_in_reverse_phase_order() {
    let tmp = TempDir::new().unwrap();
    let state_path = tmp.path().join("state.json");
    write_file(
        tmp.path(),
        "machines/m1.toml",
        "os = \"linux\"\ndistro = \"arch\"\narch = \"x86_64\"\n",
    );

    let pruned_order = Arc::new(Mutex::new(Vec::new()));
    let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
    for (id, phase, reversible) in [
        ("pacman", ExecutionPhase::Packages, false),
        ("mise", ExecutionPhase::Toolchains, false),
        ("directory", ExecutionPhase::DirectoriesAndRepos, false),
        ("dotfile", ExecutionPhase::Dotfiles, false),
        ("os-registry", ExecutionPhase::OsSettings, true),
        ("task", ExecutionPhase::OsSettings, false),
    ] {
        providers.insert(
            id.into(),
            Box::new(MockProvider::new(
                id,
                phase,
                reversible,
                Arc::clone(&pruned_order),
            )),
        );
    }

    let mut local_state = LocalState::default();
    local_state.record(LocalStateEntry::new(
        "pacman",
        "ripgrep",
        Provenance::Installed,
    ));
    local_state.record(LocalStateEntry::new(
        "mise",
        "node@22",
        Provenance::Installed,
    ));
    local_state.record(LocalStateEntry::new(
        "directory",
        "Projects",
        Provenance::Installed,
    ));
    local_state.record(LocalStateEntry::new(
        "dotfile",
        ".bashrc",
        Provenance::Installed,
    ));
    local_state.record(LocalStateEntry::new("task", "setup", Provenance::Installed));

    // Modified pre-existing OS registry setting SHOULD be pruned (to restore prior value).
    let mut modified_reg = LocalStateEntry::new(
        "os-registry",
        "HKCU\\Software\\App\\Theme",
        Provenance::PreExisting,
    );
    modified_reg
        .metadata
        .insert("prior_modified".into(), serde_json::Value::Bool(true));
    local_state.record(modified_reg);

    // Unmodified pre-existing OS registry setting must NOT be pruned.
    let unmodified_reg = LocalStateEntry::new(
        "os-registry",
        "HKCU\\Software\\App\\Lang",
        Provenance::PreExisting,
    );
    local_state.record(unmodified_reg);

    let resolved = resolve_machine_from_repo(tmp.path(), "m1", None, &BTreeMap::new()).unwrap();
    let runner = FakeCommandRunner::new();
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

    let plan = build_plan(&ctx, &resolved, &local_state, &providers, None).unwrap();
    assert_eq!(
        plan.skipped_pre_existing_orphans,
        vec![ResourceId::new("os-registry", "HKCU\\Software\\App\\Lang")]
    );

    let report = execute_plan(
        &ctx,
        &plan,
        &mut local_state,
        &state_path,
        &providers,
        &SyncOptions {
            machine_id: "m1".into(),
            yes: true,
            ..Default::default()
        },
        || panic!("no elevation expected"),
    )
    .unwrap();
    assert!(report.is_ok());

    assert_eq!(
        *pruned_order.lock().unwrap(),
        vec![
            "task:setup",
            "os-registry:HKCU\\Software\\App\\Theme",
            "dotfile:.bashrc",
            "directory:Projects",
            "mise:node@22",
            "pacman:ripgrep",
        ]
    );
}
