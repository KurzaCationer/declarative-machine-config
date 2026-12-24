pub mod command;
pub mod engine;
pub mod error;
pub mod manifest;
pub mod model;
pub mod provider;
pub mod resolver;
pub mod secrets;
pub mod state;
pub mod status;
pub mod test_support;
pub mod validate;
pub mod worker;

pub use command::{CommandOutput, CommandRunner, CommandSpec, SystemCommandRunner};
pub use engine::{
    ActionExecutionResult, ElevationSession, HookExecutionResult, PlannedHook, SyncExecutionReport,
    SyncOptions, SyncPlan, build_destroy_plan, build_plan, execute_destroy_plan,
    execute_hook_local, execute_plan, is_known_provider_or_group_filter,
};
pub use error::{CoreError, Result};
pub use manifest::{
    DirectoryEntry, DotfileEntry, DotfileMode, EnvVarEntry, EtcFileEntry, FeatureManifest,
    GitRepoEntry, GitUpdateMode, HookEntry, LocalOverrides, MachineManifest, OsScope,
    OsSettingsConfig, PackageEntry, PackagesConfig, PathEntry, PlatformScopedConfig, RegistryEntry,
    RegistryValueType, RustupEntry, ScoopBucketEntry, SecretsConfig, SystemdEntry, TaskEntry,
    ToolchainsConfig, WhenCondition, combined_json_schema,
};
pub use model::{
    DesiredDirectory, DesiredDotfile, DesiredEnvVar, DesiredEtcFile, DesiredGitRepo, DesiredHook,
    DesiredPackage, DesiredPathEntry, DesiredRegistryValue, DesiredResource, DesiredScoopBucket,
    DesiredSystemdUnit, DesiredTask, DesiredToolchainItem, ExecutionPhase, MachineFacts,
    PackageProviderKind, Provenance, ResourceId, ResourceOrigin, ToolchainProviderKind,
    expand_target_path, normalize_registry_key, normalize_target_path, parse_octal_mode,
    shell_command_spec,
};
pub use provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
    ProviderHealth,
};
pub use resolver::{
    DanglingExclude, FeatureLayout, LoadedFeature, RepoManifests, ResolvedMachine,
    load_feature_manifest, load_local_overrides, load_local_vars, load_machine_manifest,
    load_repo_manifests, resolve_machine, resolve_machine_from_repo,
};
pub use secrets::{
    PlaceholderSecretResolver, RecordingSecretResolver, SecretResolver, redact_secret,
    validate_pass_uri,
};
pub use state::{LocalState, LocalStateEntry, hash_bytes, hash_source_and_vars};
pub use status::{SyncHealth, SyncStatus};
pub use validate::{
    ValidationIssue, ValidationOptions, ValidationReport, ValidationSeverity, render_template,
    validate_repo,
};
pub use worker::{WorkerRequest, WorkerResponse, read_ndjson_line, write_ndjson_line};
