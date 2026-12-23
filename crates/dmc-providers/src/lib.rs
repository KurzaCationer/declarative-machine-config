pub mod dotfiles;
pub mod elevation;
pub mod filesystem;
pub mod os;
pub mod packages;
pub mod secrets;
pub mod tasks;
pub mod toolchains;

pub use dotfiles::{
    ConflictChoice, ConflictResolver, DefaultConflictResolver, DotfileProvider, capture_dotfile,
    unified_diff,
};
pub use elevation::{
    WorkerClientOptions, WorkerServerOptions, is_process_elevated, open_elevated_session,
    run_elevated_worker,
};
pub use filesystem::{DirectoryProvider, GitRepoProvider};
pub use os::{
    EnvVarProvider, EtcFileProvider, InMemoryWindowsRegistry, PathEntryProvider, RegistryData,
    SystemdProvider, WindowsRegistryBackend, WindowsRegistryProvider,
};
pub use packages::{
    AptProvider, AurProvider, BootstrapPrompter, BrewProvider, ChocoProvider,
    DefaultBootstrapPrompter, DnfProvider, FlatpakProvider, PacmanProvider, ScoopBucketProvider,
    ScoopProvider, WingetProvider, default_provider_registry,
};
pub use secrets::{AgeDecryptor, CompositeSecretResolver, ProtonPassResolver};
pub use tasks::TaskProvider;
pub use toolchains::{
    CargoProvider, EditorExtensionProvider, MiseProvider, NpmProvider, PnpmProvider,
    RustupComponentProvider, RustupTargetProvider, RustupToolchainProvider, UvProvider,
};
