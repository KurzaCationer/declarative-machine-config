pub mod aur;
pub mod bootstrap;
pub mod choco;
pub mod pacman;
pub mod scoop;
pub mod winget;

use std::collections::BTreeMap;
use std::sync::Arc;

use dmc_core::Provider;

pub use aur::AurProvider;
pub use bootstrap::{BootstrapPrompter, DefaultBootstrapPrompter};
pub use choco::ChocoProvider;
pub use pacman::PacmanProvider;
pub use scoop::{ScoopBucketProvider, ScoopProvider};
pub use winget::WingetProvider;

use crate::dotfiles::{ConflictResolver, DefaultConflictResolver, DotfileProvider};

/// Build the full Milestone 1 Provider registry.
pub fn default_provider_registry(
    conflict_resolver: Option<Arc<dyn ConflictResolver>>,
    bootstrap_prompter: Option<Arc<dyn BootstrapPrompter>>,
) -> BTreeMap<String, Box<dyn Provider>> {
    let conflict = conflict_resolver.unwrap_or_else(|| Arc::new(DefaultConflictResolver));
    let prompter = bootstrap_prompter.unwrap_or_else(|| Arc::new(DefaultBootstrapPrompter));

    let mut map: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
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
    map.insert("dotfile".into(), Box::new(DotfileProvider::new(conflict)));
    map
}
