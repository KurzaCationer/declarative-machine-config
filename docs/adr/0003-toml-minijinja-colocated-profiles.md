# Use TOML manifests, MiniJinja templates, and colocated Profile files

The **Config Repository** uses TOML for declarative **Machine** and **Profile** manifests (backed by a generated JSON Schema for editor tooling) and MiniJinja (Jinja2 syntax) for dotfile templates, allowing files to live colocated inside each **Profile** directory alongside an optional shared `files/` root. Unlike `chezmoi`'s single global home-directory mirror, colocating files per **Profile** keeps multi-machine and gaming/development setups modular without littering every dotfile with profile conditionals.

## Considered Options

- **Global mirrored home tree (chezmoi-style)**: Natural for a single-machine dotfiles repo, but becomes hard to navigate when profiles vary heavily across gaming, dev, Windows, and Arch machines.
- **YAML or KDL**: YAML has subtle typing/indentation pitfalls; KDL is expressive but lacks TOML's ubiquitous Rust ecosystem and editor schema support.
- **Programmable config language (Nickel, Cue, Lua)**: Higher expressiveness, but raises the authoring barrier and complicates automated **Capture** writes back into the **Config Repository**.
