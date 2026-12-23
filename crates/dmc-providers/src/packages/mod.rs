pub mod apt;
pub mod aur;
pub mod bootstrap;
pub mod brew;
pub mod choco;
pub mod dnf;
pub mod flatpak;
pub mod pacman;
pub mod scoop;
pub mod winget;

use std::collections::BTreeMap;
use std::sync::Arc;

use dmc_core::Provider;

pub use apt::AptProvider;
pub use aur::AurProvider;
pub use bootstrap::{BootstrapPrompter, DefaultBootstrapPrompter};
pub use brew::BrewProvider;
pub use choco::ChocoProvider;
pub use dnf::DnfProvider;
pub use flatpak::FlatpakProvider;
pub use pacman::PacmanProvider;
pub use scoop::{ScoopBucketProvider, ScoopProvider};
pub use winget::WingetProvider;

use crate::dotfiles::{ConflictResolver, DefaultConflictResolver, DotfileProvider};
use crate::filesystem::{DirectoryProvider, GitRepoProvider};
use crate::os::{
    EnvVarProvider, EtcFileProvider, PathEntryProvider, SystemdProvider, WindowsRegistryProvider,
};
use crate::tasks::TaskProvider;
use crate::toolchains::{
    CargoProvider, EditorExtensionProvider, MiseProvider, NpmProvider, PnpmProvider,
    RustupComponentProvider, RustupTargetProvider, RustupToolchainProvider, UvProvider,
};

/// Build the Provider registry (Milestone 1 + Milestone 2 Providers).
pub fn default_provider_registry(
    conflict_resolver: Option<Arc<dyn ConflictResolver>>,
    bootstrap_prompter: Option<Arc<dyn BootstrapPrompter>>,
) -> BTreeMap<String, Box<dyn Provider>> {
    let conflict = conflict_resolver.unwrap_or_else(|| Arc::new(DefaultConflictResolver));
    let prompter = bootstrap_prompter.unwrap_or_else(|| Arc::new(DefaultBootstrapPrompter));

    let mut map: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
    // Phase 1: System & user packages.
    map.insert("pacman".into(), Box::new(PacmanProvider));
    map.insert(
        "aur".into(),
        Box::new(AurProvider::new(Arc::clone(&prompter))),
    );
    map.insert("winget".into(), Box::new(WingetProvider));
    map.insert(
        "scoop-bucket".into(),
        Box::new(ScoopBucketProvider::new(Arc::clone(&prompter))),
    );
    map.insert(
        "scoop".into(),
        Box::new(ScoopProvider::new(Arc::clone(&prompter))),
    );
    map.insert("choco".into(), Box::new(ChocoProvider::new(prompter)));
    map.insert("apt".into(), Box::new(AptProvider));
    map.insert("dnf".into(), Box::new(DnfProvider));
    map.insert("flatpak".into(), Box::new(FlatpakProvider));
    map.insert("brew".into(), Box::new(BrewProvider));

    // Phase 2: Dev toolchains & editor extensions.
    map.insert("mise".into(), Box::new(MiseProvider));
    map.insert("rustup-toolchain".into(), Box::new(RustupToolchainProvider));
    map.insert("rustup-component".into(), Box::new(RustupComponentProvider));
    map.insert("rustup-target".into(), Box::new(RustupTargetProvider));
    map.insert("cargo".into(), Box::new(CargoProvider));
    map.insert("uv".into(), Box::new(UvProvider));
    map.insert("npm".into(), Box::new(NpmProvider));
    map.insert("pnpm".into(), Box::new(PnpmProvider));
    map.insert("vscode".into(), Box::new(EditorExtensionProvider::vscode()));
    map.insert(
        "vscodium".into(),
        Box::new(EditorExtensionProvider::vscodium()),
    );
    map.insert("cursor".into(), Box::new(EditorExtensionProvider::cursor()));

    // Phase 3: Managed directories & clonable git repositories.
    map.insert("directory".into(), Box::new(DirectoryProvider));
    map.insert("git-repo".into(), Box::new(GitRepoProvider));

    // Phase 4: Dotfiles.
    map.insert("dotfile".into(), Box::new(DotfileProvider::new(conflict)));

    // Phase 5: Reversible OS settings, services, /etc files & escape-hatch Tasks.
    map.insert("os-registry".into(), Box::new(WindowsRegistryProvider));
    map.insert("os-env".into(), Box::new(EnvVarProvider::default()));
    map.insert("os-path".into(), Box::new(PathEntryProvider::default()));
    map.insert("systemd".into(), Box::new(SystemdProvider));
    map.insert("etc-file".into(), Box::new(EtcFileProvider::default()));
    map.insert("task".into(), Box::new(TaskProvider));
    map
}
