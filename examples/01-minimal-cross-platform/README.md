# 01 — Minimal Cross-Platform Baseline

A minimal **State Repository** managing a dual-boot Arch Linux + Windows 11 desktop from a single always-on **Feature**.

## What This Shows

- Flat-first **Feature** layout (`features/base.toml`) with `always = true`
- Automatic OS/distro filtering inside `[packages]`: `pacman`, `aur_helper`, `aur`, `winget`, `scoop_buckets` (shorthand & `{ name, url }`), `scoop`, `choco`, and `{ id, interactive = true }`
- Shared root `files/` dotfiles (static `copy` and auto-detected MiniJinja `.tmpl`)
- Variable layering from built-in **Machine** facts → **Feature** `[vars]` → **Machine** `[vars]`

## Non-Obvious Behavior

- **Platform-bound package managers filter automatically**: `pacman`/`aur` are silently ignored on Windows, and `winget`/`scoop`/`choco` are silently ignored on Linux—you do not need separate `arch` / `windows` features.
- **Missing package managers react differently**: `scoop` and `choco` are never auto-bootstrapped; declaring them in a feature only fails neutrally on Windows if they are not on `PATH` (and does nothing on Linux). By contrast, a missing Arch `aur_helper` (`paru` or `yay`) prompts before bootstrapping.
- **Always-on features are explicit**: Every compatible **Machine** must list `always = true` features in `features = [...]`; `dmc init` adds them automatically and `dmc validate` enforces them.

## Validate

```sh
dmc validate --strict --repo-dir examples/01-minimal-cross-platform
```
