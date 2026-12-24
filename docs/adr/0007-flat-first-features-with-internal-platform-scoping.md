# Use flat-first TOML Features with internal platform scoping

The **State Repository** uses TOML for declarative **Machine** (`machines/<id>.toml`) and **Feature** manifests and MiniJinja for dotfile templates, defaulting to flat single files (`features/<name>.toml`, resolving sources from shared root `files/`) with optional feature directories (`features/<name>/feature.toml` + `features/<name>/files/...`) only when a **Feature** owns feature-specific colocated files. Platform differences live inside each **Feature** via automatic OS/distro filtering on platform-bound **Providers** (`pacman`/`aur`, `apt`, `dnf`, `flatpak`, `winget`/`scoop`/`choco`, `brew`, `registry`, `systemd`, `etc_files`) and self-identifying `[os.<name>]`, `[distro.<name>]`, and `[arch.<name>]` sections—eliminating standalone OS profiles (`arch`, `windows`) and boilerplate folders while keeping capabilities independently toggleable per **Machine**.

## Considered Options

- **Directory-only colocated Profiles (`profiles/<name>/profile.toml`)**: We did this originally and dropped it because requiring a folder for every lightweight manifest created directory clutter, and single-top-level `[when]` scoping pushed OS configuration into standalone `arch`/`windows` profiles instead of cross-platform capabilities.
- **Flat files only with a global `files/` tree**: Eliminates feature folders altogether, but removes the ability to colocate feature-specific files when a **Feature** owns dedicated dotfiles.
- **Sidecar directories (`features/<name>.toml` + sibling `features/<name>/`)**: Avoids moving the `.toml` file if colocated files are added later, but splits a single **Feature** across two sibling entries under `features/`.
- **Separate OS layer (`os/arch.toml`, `os/windows.toml`) alongside capability Features**: Keeps OS names out of **Machine** feature lists, but scatters capability-specific OS settings across two hierarchies instead of grouping by capability.
- **YAML, KDL, or programmable config languages (Nickel, Cue, Lua)**: YAML has subtle typing pitfalls, KDL has narrower Rust/schema tooling, and programmable languages complicate automated **Capture** and `dmc feature` writes back into the **State Repository**.

## Consequences

- Each **Feature** has exactly one entry under `features/` (either `<name>.toml` or `<name>/feature.toml`); `dmc validate` rejects duplicates, incomplete feature directories, and legacy `profiles/` directories.
- Capturing an untracked dotfile into a flat **Feature** (`dmc capture <file> --feature <name>`) automatically migrates `features/<name>.toml` into `features/<name>/feature.toml` with its colocated `files/` directory.
- Mandatory **Features** declare `always = true` (avoiding hardcoded magic names like `"base"`), must be listed explicitly in every compatible **Machine** manifest, and are enforced by `dmc validate`.
- Toggling a **Feature** off a **Machine** lets the next **Sync** prune its tool-installed **Orphans** cleanly via **Local State** **Provenance** ([ADR 0002](./0002-provenance-tracked-local-state.md)).
