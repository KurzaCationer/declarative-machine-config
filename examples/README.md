# State Repository Examples

Each folder under `examples/` is a complete, self-contained **State Repository** (`machines/`, `features/`, `files/`) validated with `dmc validate --strict`. They are ordered from simplest to most advanced so you can start small and adopt capabilities as you need them.

## Examples

| Example | Focus | Key Features Demonstrated |
| --- | --- | --- |
| [01-minimal-cross-platform](./01-minimal-cross-platform/README.md) | Dual-boot Arch + Windows 11 baseline | Flat `always = true` feature, auto-filtered `[packages]` (`pacman`, `aur_helper`, `aur`, `winget`, `scoop_buckets`, `scoop`, `choco`, `interactive = true`), shared `files/`, `.tmpl` rendering, `[vars]` layering |
| [02-composition-and-scoping](./02-composition-and-scoping/README.md) | Composition, scoping, overrides & Tier-2 | `include` DAG (top-level & scoped), `[when]`, `[os.*]` / `[distro.*]` / `[arch.*]` specificity, `distro_like`, `override = true` vs. Machine override, `exclude`, Tier-2 (`apt`, `dnf`, `flatpak`, `brew`) |
| [03-dev-workstation](./03-dev-workstation/README.md) | Directory features, toolchains, dirs & repos | `features/<name>/feature.toml` + colocated `files/` (with root fallback), `[toolchains]` (`mise`, `rustup`, `cargo`, `uv`, `npm`, `pnpm`, VS Code/VSCodium/Cursor), `[[directories]]`, `[[git_repos]]`, dotfile `symlink`/`executable`/`template` flags |
| [04-os-settings-tasks-hooks](./04-os-settings-tasks-hooks/README.md) | OS settings, escape-hatch tasks & hooks | `[os_settings]` (`registry` `HKCU`/`HKLM` & all 5 value types, `env`, `path`, `systemd`, `etc_files`), `[[tasks]]` (`check`/`apply`/`remove`/`elevated`/`shell`), `[[hooks]]` (`watch` exact & wildcard) |
| [05-secrets-and-local-overrides](./05-secrets-and-local-overrides/README.md) | Secrets & untracked local overrides | Proton Pass `secret("pass://...")`, all `[secrets]` fields, `.age` / `.tmpl.age` / explicit `encrypted`, per-file `age_identity`, encrypted `etc_files`, `local.toml.example` |

## Validating Any Example

```sh
dmc validate --strict --repo-dir examples/01-minimal-cross-platform
```

To inspect the generated JSON Schema for editor autocomplete (e.g. Taplo / Even Better TOML), run:

```sh
dmc schema
```
