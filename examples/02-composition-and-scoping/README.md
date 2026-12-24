# 02 — Feature Composition, Platform Scoping & Overrides

Demonstrates how **Features** compose, adapt internally across OS/distro/arch dimensions (including Tier-2 package managers), resolve **Resource** collisions, and let individual **Machines** opt out of inherited items.

## What This Shows

- Acyclic **Feature** DAG via `include = [...]` (both top-level and inside `[os.*]`)
- Explicit `name` field on a feature (`features/shell.toml`) vs. inferred from filename
- OS/distro/arch-exclusive **Feature** using top-level `[when]` (`features/hyprland.toml`)
- Internal platform scopes (`[os.<name>]`, `[distro.<name>]`, `[arch.<name>]`) and `distro_like` family inheritance (`cachyos` → `arch`)
- Collision resolution via single `override = true` (feature-to-feature) vs. **Machine**-level override
- Opting out of inherited resources with `exclude = [...]`
- Tier-2 best-effort package providers: `apt`, `dnf`, `flatpak`, and `brew`

## Non-Obvious Behavior

- **Scope specificity order**: Within a feature, matching blocks merge in strict order: `top-level → [os.*] → [distro.*] (via distro_like) → [distro.*] (exact) → [arch.*]`. On `laptop-cachyos` (`distro = "cachyos"`, `distro_like = ["arch"]`), both `[distro.arch]` and `[distro.cachyos]` run, with `cachyos` winning overlapping keys.
- **Single-override collision rule**: If two features declare the same unique resource (like `~/.config/shell/aliases.sh`), validation fails unless **exactly one** sets `override = true`. A **Machine**-level definition always beats features without needing `override = true`.
- **Strict `exclude` checking**: `exclude` entries are canonical resource IDs (e.g. `pacman:nano`). If an entry matches nothing active on that machine, `dmc validate` warns—and fails under `--strict`.

## Validate

```sh
dmc validate --strict --repo-dir examples/02-composition-and-scoping
```
