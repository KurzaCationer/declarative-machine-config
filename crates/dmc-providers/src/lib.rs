pub mod dotfiles;

pub use dotfiles::{
    ConflictChoice, ConflictResolver, DefaultConflictResolver, DotfileProvider, capture_dotfile,
    unified_diff,
};
