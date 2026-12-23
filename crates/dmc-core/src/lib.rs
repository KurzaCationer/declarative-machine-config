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
    ActionExecutionResult, ElevationSession, SyncExecutionReport, SyncOptions, SyncPlan,
    build_plan, execute_plan,
};
pub use error::{CoreError, Result};
pub use manifest::{
    DotfileEntry, DotfileMode, MachineManifest, PackageEntry, PackagesConfig, ProfileManifest,
    ScoopBucketEntry, WhenCondition, combined_json_schema,
};
pub use model::{
    DesiredDotfile, DesiredPackage, DesiredResource, DesiredScoopBucket, ExecutionPhase,
    MachineFacts, PackageProviderKind, Provenance, ResourceId, ResourceOrigin,
    normalize_target_path,
};
pub use provider::{
    ApplyOutcome, InspectState, PlannedAction, PlannedActionKind, Provider, ProviderContext,
    ProviderHealth,
};
pub use resolver::{
    DanglingExclude, ResolvedMachine, load_local_vars, load_machine_manifest, load_repo_manifests,
    resolve_machine, resolve_machine_from_repo,
};
pub use secrets::{PlaceholderSecretResolver, RecordingSecretResolver, SecretResolver};
pub use state::{LedgerEntry, StateLedger, hash_bytes, hash_source_and_vars};
pub use status::{SyncHealth, SyncStatus};
pub use validate::{
    ValidationIssue, ValidationOptions, ValidationReport, ValidationSeverity, render_template,
    validate_repo,
};
pub use worker::{WorkerRequest, WorkerResponse, read_ndjson_line, write_ndjson_line};
