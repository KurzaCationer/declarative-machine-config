pub mod dotfiles;
pub mod elevation;
pub mod packages;
pub mod secrets;
pub mod toolchains;

pub use dotfiles::{
    ConflictChoice, ConflictResolver, DefaultConflictResolver, DotfileProvider, capture_dotfile,
    unified_diff,
};
pub use elevation::{
    WorkerClientOptions, WorkerServerOptions, is_process_elevated, open_elevated_session,
    run_elevated_worker,
};
pub use packages::{
    AurProvider, BootstrapPrompter, ChocoProvider, DefaultBootstrapPrompter, PacmanProvider,
    ScoopBucketProvider, ScoopProvider, WingetProvider, default_provider_registry,
};
pub use secrets::{AgeDecryptor, CompositeSecretResolver, ProtonPassResolver};
pub use toolchains::{
    CargoProvider, EditorExtensionProvider, MiseProvider, NpmProvider, PnpmProvider,
    RustupComponentProvider, RustupTargetProvider, RustupToolchainProvider, UvProvider,
};
