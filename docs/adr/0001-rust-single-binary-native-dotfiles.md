# Build a single Rust binary with native dotfile management

We will implement this tool as a single self-contained Rust binary that handles dotfiles natively and invokes native package managers directly, rather than wrapping existing tools or relying on a scripting runtime. Fresh Arch Linux and Windows 11 installs have no shared scripting runtime, and unifying packages, dotfiles, and OS settings in one binary avoids split templating, feature composition, and state-tracking systems.

## Considered Options

- **Wrap existing tools (e.g., chezmoi + Ansible/Nix)**: Duplicates feature/variable composition across tools, breaks down cleanly on Windows 11, and complicates unified provenance tracking.
- **Go single binary**: Strong alternative with trivial cross-compilation and familiar `text/template` syntax, but Rust's type system and algebraic enums are a stronger fit for modeling desired-vs-actual state diffs, provenance states, and exhaustive reconciliation transitions.
- **Scripting runtime (Python/Node/PowerShell+Bash)**: Adds bootstrap friction on fresh OS installs and duplicates logic across Windows and Linux.
