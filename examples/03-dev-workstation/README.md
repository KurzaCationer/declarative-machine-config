# 03 — Developer Workstation (Directory Features, Toolchains, Dirs & Repos)

Shows how to organize a richer capability as a directory **Feature** (`features/dev/feature.toml`) with colocated files, dev toolchains, managed directories, clonable git repositories, and dotfile modes.

## What This Shows

- Directory **Feature** layout (`features/dev/feature.toml` + `features/dev/files/...`) with fallback to shared root `files/`
- All `[toolchains]` providers: `mise`, `rustup_toolchains`, `rustup_components` & `rustup_targets` (shorthand and `{ name, toolchain }`), `cargo`, `uv`, `npm`, `pnpm`, `vscode`, `vscodium`, and `cursor`
- `[[directories]]` (including optional Unix `mode`)
- `[[git_repos]]` (`branch`, `update = "ff-only"` vs. `"none"`)
- `[[dotfiles]]` options: `mode = "symlink"`, `mode = "copy"`, `executable = true`, and explicit `template = true` / `template = false`

## Non-Obvious Behavior

- **Colocated-first source lookup**: A directory feature resolves `source` from `features/<name>/files/` first and falls back to shared root `files/` (used here for `shared-ignore`).
- **`symlink` restrictions**: `mode = "symlink"` is rejected by `dmc validate` for templated or encrypted dotfiles—it is only valid for static, unencrypted files.
- **Safe pruning for directories & git repos**: Tool-created `[[directories]]` are only removed on prune if completely empty. `[[git_repos]]` are **never** deleted on prune (only untracked with a warning), and `update = "ff-only"` skips any repo with local modifications.

## Validate

```sh
dmc validate --strict --repo-dir examples/03-dev-workstation
```
