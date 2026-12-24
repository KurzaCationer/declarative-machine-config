# Declarative Machine Config (`dmc`) — Implementation Design & Roadmap

This document records the agreed implementation design, safety invariants, testing architecture, and milestone phasing for `dmc`. Canonical domain terms are defined in [GLOSSARY.md](../GLOSSARY.md); key architectural trade-offs are recorded in [docs/adr/](./adr/).

---

## 1. Repositories & Distribution

- **`declarative-machine-config` (this repo)**: Single self-contained Rust CLI binary (`dmc`). Checksum-verified release binaries are published via GitHub Releases.
- **`declarative-machine-config-validate-action`** *(sibling repo under the parent dev folder, created at Milestone 1)*: Composite GitHub Action that downloads a pinned/versioned `dmc` release binary and runs `dmc validate`.
- **User's State Repository** *(separate external GitHub repo, public or private)*: Cloned locally to `~/.dmc/repo` (`%USERPROFILE%\.dmc\repo` on Windows 11) by default, overridable via `dmc init --repo-dir <path>`.
- **Self-hosted 1-command bootstrap**: This repo ships ready-to-host static scripts (`scripts/install.sh` for Arch/Linux and `scripts/install.ps1` for Windows 11) with configurable defaults (release repo + optional default **State Repository** URL).
  - Scripts must inspect `dmc --version` before downloading and **never redownload an already-installed matching version**.
- **Self-updates**: `dmc self-update` downloads, checksum-verifies, and atomically swaps the binary from GitHub Releases (using rename-and-replace on Windows for locked `.exe` files).

---

## 2. Target Platforms

- **Tier-1 (first-class)**: Arch Linux and Windows 11.
- **Tier-2 (pluggable best-effort Providers)**: Debian/Ubuntu (`apt`), Fedora (`dnf`), Flatpak, macOS (`brew`).
- **Explicit non-goals**: Bare-metal OS/disk provisioning (`archinstall`/partitioning), WSL2 (dropped for now), and central control-plane servers.

---

## 3. State Repository Layout, Composition & Validation

- **Manifests & templating**: TOML manifests (`machines/<id>.toml`, flat-first `features/<name>.toml`, or `features/<name>/feature.toml` when a **Feature** owns colocated dotfiles) backed by a generated JSON Schema for editor validation/autocomplete, and MiniJinja (Jinja2 syntax) for dotfile templates (see [ADR 0007](./adr/0007-flat-first-features-with-internal-platform-scoping.md)).
- **File placement**: Flat **Features** (`features/<name>.toml`) resolve dotfile sources from the shared root `files/` directory; directory **Features** (`features/<name>/feature.toml`) resolve from `features/<name>/files/...` first with fallback to root `files/`. Capturing an untracked dotfile into a flat **Feature** (`dmc capture <path> --feature <name>`) automatically migrates it to `features/<name>/feature.toml` + `features/<name>/files/...`.
- **Composition & internal platform scoping**:
  - **Machines** are declaratively defined in `machines/<id>.toml` (dual-booting Arch and Windows 11 on one PC = two distinct **Machines**) with required auto-filled platform facts (`os`, `distro`, `arch`, and `distro_like` when non-empty) and an independent `features = [...]` toggle list.
  - **Features** are composable cross-platform capabilities (e.g., `base`, `development`, `gaming`) supporting `include = [...]` (acyclic DAG) and optional top-level `[when]` for truly OS-exclusive capabilities.
  - Mandatory always-on **Features** set `always = true` (no hardcoded magic names; fresh repos scaffold `features/base.toml` with `always = true`), are auto-included and locked in `dmc init`, cannot be disabled via `dmc feature disable`, and must be listed explicitly in every compatible **Machine** manifest.
  - Platform differences live *inside* each **Feature** through two mechanisms: (1) automatic OS/distro filtering on inherently platform-bound **Providers** (`pacman`/`aur` → Arch-family, `apt` → Debian-family, `dnf` → Fedora/RHEL-family, `flatpak`/`systemd`/`etc_files` → Linux, `winget`/`scoop`/`scoop_buckets`/`choco`/`registry` → Windows, `brew` → macOS), and (2) self-identifying `[os.<name>]`, `[distro.<name>]`, and `[arch.<name>]` sections resolved in specificity order (`top-level → os → distro_like → distro → arch`).
  - **Machines** support an `exclude` list to opt out of specific **Resources** pulled in by any active **Feature** (including `always = true` **Features**).
  - Packages are declared explicitly per **Provider** in v1 (a user-defined Package Catalog is deferred to Tier-2 / post-v1).
- **Variable layering**: Built-in **Machine** facts (`os`, `distro`, `distro_like`, `arch`, `hostname`, `username`, `machine_id`, `features`) → **Feature** defaults (top-level → `os` → `distro_like` → `distro` → `arch`) → **Machine** overrides → optional untracked local-only overrides.
- **Offline validator (`dmc validate [--strict]`)**:
  1. TOML syntax & layout validation across all **Machine** and **Feature** manifests (rejects duplicate flat+directory **Features**, incomplete feature directories, missing required **Machine** platform fields, and legacy `profiles/` directories).
  2. Acyclic **Feature** include graph verification (no missing references or circular includes).
  3. Impossibility checks: fails if a **Machine** is missing a compatible `always = true` **Feature**, lists an OS-incompatible **Feature**, or declares a wrong-OS **Provider** directly in `machines/<id>.toml` or inside an impossible `[os.*]`/`[distro.*]` block.
  4. Per-**Machine** collision & override checks: duplicate unique **Resources** across **Features** (same file path, registry value, env var, git checkout path) fail if **0** definitions or **2 or more** definitions set `override = true`; allowed only with a single explicit `override = true`, a more specific scope within the same **Feature**, or a **Machine**-level definition (which always beats **Features**). Packages and directories union/deduplicate cleanly.
  5. Source file existence checks and MiniJinja parse + dry-render verification per **Machine** using dummy placeholders for `secret(...)` calls (catching broken templates in CI without exposing Proton Pass secrets).
  6. Dangling `exclude` entries emit warnings (errors under `--strict`).

---

## 4. Local State & Provenance Rules

- **Location & format**: Human-inspectable local JSON file stored outside the **State Repository** (`~/.local/share/dmc/state.json` on Arch Linux; `%LOCALAPPDATA%\dmc\state.json` on Windows 11).
- **Crash safety**: Persisted **incrementally after each individual Resource operation** via atomic temp-file write + rename so an interrupted **Sync** never loses `installed` **Provenance** for already-applied items.
- **Provenance invariants** (see [ADR 0002](./adr/0002-provenance-tracked-local-state.md)):
  - Every **Provider** inspects live state *before* applying so items already present are recorded as `pre-existing` and never removed on prune.
  - Tool-created **Orphans** removed from config are planned for removal by default (shown in plan confirmation; supports `--dry-run` and `--yes`).
  - Manually uninstalled managed **Resources** still declared in config plan `+ reinstall` on the next **Sync**.
  - Plaintext secrets are never written to **Local State** or logs (only rendered content hashes).

---

## 5. Execution Model, Elevation & Providers

### Elevation & Phase Order

`dmc` always runs as the normal unprivileged user and isolates privileged operations into a single batched elevation boundary—acquiring `sudo` once on Arch Linux and invoking a single UAC-elevated self-worker on Windows 11 (see [ADR 0005](./adr/0005-unprivileged-main-with-batched-elevation.md)).

Every **Sync** executes in seven deterministic phases:

1. **System & user packages** (`pacman` → AUR, `winget` / `choco` / `scoop`)
2. **Dev toolchains & editor extensions** (`mise`, `rustup` / `cargo`, `uv`, `npm` / `pnpm`, VS Code / VSCodium / Cursor)
3. **Managed directories & clonable git repositories**
4. **Dotfiles & rendered configs**
5. **OS settings & services** (Windows Registry, Env/`PATH`, Linux `systemd`, `/etc` files)
6. **Prune Orphans** (reverse dependency order)
7. **Reactive `on_change` Hooks** (deduplicated, executed once at end if watched **Resources** changed)

### Provider-Specific Behavior & Safety

- **Arch `pacman`**: Prunes **Orphans** with `pacman -Rs` (never `-Rsc`). `dmc sync` is strictly convergent and never executes partial upgrades (`pacman -Sy <pkg>` without `-u`); if a DB refresh is required to install a missing package, prompt/perform a safe full `-Syu`. Routine package updates live in `dmc upgrade`.
- **Arch AUR (`paru` / `yay`)**: Configurable helper; interactive builds by default unless `--yes` is passed.
- **Windows `winget`**: Always matches and tracks by exact ID (`--exact --id <Id>`), defaulting to `--silent --accept-package-agreements --accept-source-agreements` with opt-in `interactive = true` per package.
- **Windows `scoop` & `choco`**: Optional compatibility **Providers**; never auto-bootstrapped, and omitted from `dmc doctor` unless installed on `PATH` or declared in the active **Machine** manifest (see [ADR 0006](./adr/0006-unsigned-windows-hardening-and-tray-only-autostart.md)).
- **Bootstrapping missing package managers**: When a **Machine** declares a missing Arch AUR helper (`paru`/`yay`), prompt before bootstrapping. If the user declines during `init`, cancel cleanly and instruct them to re-run the bootstrap URL command when ready. `scoop` and `choco` fail neutrally only if declared in config and missing on `PATH`.
- **Dotfiles**:
  - Copy/render by default; opt-in `mode = "symlink"` for static, non-templated paths.
  - Native **Drift** tracking via rendered content hashes in **Local State**.
  - On local dotfile **Drift** during `dmc sync`, display a unified diff and prompt: `[O]verwrite` (saving a local backup first), `[C]apture` (static files only), `[M]erge` (3-way merge via stored base snapshot / `$EDITOR`), or `[S]kip`.
  - Templated `.tmpl` sources cannot be blindly overwritten by `dmc capture` from rendered output; show the diff and offer `dmc edit` instead.
  - `dmc capture` and `dmc edit` modify the local **State Repository** checkout and leave git commits/pushes to the user (with optional `dmc git <args>` passthrough).
- **Secrets**:
  - Official Proton Pass CLI (`pass-cli`) via `{{ secret("pass://Vault/Item/Field") }}` in MiniJinja templates, cached in memory for the duration of a single **Sync**.
  - Built-in native `age` decryption for encrypted `.age` files in git; the `age` private key may come from a local key file, passphrase, SSH key, or a `pass://` Proton Pass reference.
- **Managed directories**: Only remove tool-created directories on prune if completely empty; skip with a notice if non-empty.
- **Clonable git repositories**: Clone when missing; optionally fast-forward pull only when `update = "ff-only"` is configured **and** the working tree is clean (never reset or overwrite dirty work); never delete local git checkouts on prune (untrack + warn).
- **OS settings**: Store prior values/enablement states in **Local State** for Windows Registry (`HKCU`/`HKLM`), User/Machine Env & `PATH`, Linux `systemd` (`--user` & system), and `/etc` files so pruning restores prior state if pre-existing or removes if tool-created.
- **Escape hatches**: Idempotent **Task** (`check`, `apply`, optional `remove`, `elevated`) and deduplicated `on_change` **Hook**.

---

## 6. CLI Surface, Bootstrap & Drift Indicator

### Core CLI Commands

| Command | Purpose |
| --- | --- |
| `dmc init [repo-url] [--repo-dir <path>] [--machine <id>] [--description <text>] [--feature <name>] [--yes]` | Interactive setup (pulls `--ff-only` when existing repo is clean), GitHub Device Flow auth (PAT/SSH fallbacks), auto-install `git` on Windows if missing, pick a compatible existing **Machine** or create a new one with auto-filled OS facts + ID, optional description, and selectable **Features** |
| `dmc feature [list\|enable <name>\|disable <name>]` | Inspect or toggle per-**Machine** **Features** interactively or via subcommands (edits `machines/<id>.toml` in place, pulls `--ff-only` when clean on mutating commands, never auto-commits) |
| `dmc sync [--dry-run] [--yes] [--no-pull\|--offline] [--only <provider\|feature>]` | Fast-forward pull when `~/.dmc/repo` is clean (or apply dirty local working tree with notice), verify host OS/distro compatibility, plan, confirm, and converge |
| `dmc destroy [--dry-run] [--yes] [--only <provider\|feature>] [--keep-repo]` | Uninstall/unsync `dmc`-installed **Resources** (preserving unmodified pre-existing state), restore modified reversible OS settings, remove tray autostart, delete the local **State Repository** checkout (unless `--keep-repo`), and clear **Local State** to start fresh |
| `dmc diff [--only <provider\|feature>]` | Show full planned actions and unified file diffs without applying |
| `dmc status [--format human\|json\|waybar\|prompt]` | Read-only **Drift** & **Sync Status** output |
| `dmc capture <path\|package> [--feature <name>]` | Pull local edits or untracked files/packages into the **State Repository** (auto-migrating a flat **Feature** to a directory when capturing an untracked dotfile) |
| `dmc edit <path>` | Open backing source file or `.tmpl` in `$EDITOR` and offer to apply |
| `dmc validate [--strict]` | Offline full-repo validation (local, pre-commit, and CI) |
| `dmc upgrade` | Explicit native package upgrades across configured **Providers** |
| `dmc tray [--once] [install\|uninstall\|check\|status\|pause\|resume\|render]` | Run the native desktop status tray icon and manage background **Drift** checks |
| `dmc doctor` | Check **Provider** health, `pass-cli` auth, elevation, and **Local State** integrity |
| `dmc repo-path` / `dmc git <args>` | Print local **State Repository** path / passthrough git commands in repo |
| `dmc self-update` | Checksum-verified binary update from GitHub Releases |

### Out-of-Sync Indicator

- Read-only background **Drift** checks run on login, every 15 minutes (configurable), and immediately after `sync`/`capture`.
- Strictly non-interactive: never invokes `sudo`, UAC, or `pass-cli` (secret-bearing templates track drift via template source/vars hashes and file metadata).
- On Windows 11, `dmc tray install` creates only a Startup-folder shortcut (`dmc-tray.lnk` via COM `IShellLinkW` with `SW_SHOWMINNOACTIVE`; `dmc tray` calls `FreeConsole()`)—no Task Scheduler or `schtasks.exe`—so background checks run exclusively inside `dmc tray` (see [ADR 0006](./adr/0006-unsigned-windows-hardening-and-tray-only-autostart.md)).
- On Arch Linux, `dmc tray install` configures both XDG autostart (`dmc-tray.desktop`) and `systemd --user` `dmc-drift-check.{service,timer}`.
- Native desktop tray icon (`dmc tray` — Win32 on Windows 11, pure-Rust D-Bus `StatusNotifierItem` on Arch Linux; see [ADR 0004](./adr/0004-readonly-drift-monitor-and-native-tray.md)) shows converged vs. `behind`/`dirty`/`error` states with tooltip summary and actions (`Open Terminal & Sync`, `Show Diff`, `Check Now`, `Pause Checks`).

---

## 7. Core Architectural Seams & Testing Strategy

To allow Milestones 2 and 3 to expand additively without rewriting code or discarding earlier tests, Milestone 1 establishes four stable internal contracts:

1. **`Provider` trait**: `inspect`, `plan`, `apply`, `prune`, `requires_elevation`, `phase`.
2. **`SecretResolver` trait**: M1 registers the dry-render placeholder resolver for `dmc validate`; M2 plugs in `ProtonPassResolver` (`pass-cli`) and `AgeDecryptor`.
3. **`CommandRunner` trait**: Injected subprocess abstraction used by all external-CLI **Providers** instead of raw `std::process::Command`.
4. **`SyncStatus` JSON schema**: Emitted by `dmc status --format=json` in M1 and consumed directly by the M3 drift monitor and tray icon.

### Four-Layer Test Pyramid

- **Layer 1 — Pure engine & invariant tests (Fake Providers)**: Verify **Feature** graph resolution, platform scoping, single-override collision rules, `exclude` lists, variable layering, `installed` vs. `pre-existing` pruning, and mid-sync crash recovery. OS-agnostic and permanent across all milestones.
- **Layer 2 — Cross-platform Provider unit tests (`CommandRunner` seam)**: Verify exact CLI invocations and output parsing for `pacman`, `paru`/`yay`, `winget`, `scoop`, `choco`, `pass-cli`, `systemctl`, and `git` on any host OS.
- **Layer 3 — Real temp-directory I/O & black-box CLI contract tests (`TempDir` + `assert_cmd`)**: Test dotfiles rendering/symlinks/3-way merge/capture, directories, git clones, `age` encryption, and atomic **Local State** writes against real temporary filesystems, asserting on exit codes, structured JSON, and resulting files rather than fragile ANSI/human prose.
- **Layer 4 — Real OS smoke tests (GitHub Actions matrix)**: `archlinux` container + `windows-latest` runner execute real end-to-end smoke checks (`pacman`, `winget`/`scoop`, dotfiles, idempotent `install.sh`/`install.ps1`). Each milestone appends new provider smoke cases to the same matrix.

---

## 8. Milestone Phasing

### Milestone 1 — Core Engine & MVP
- Cargo workspace and stable core traits (`Provider`, `SecretResolver`, `CommandRunner`, `SyncStatus`).
- TOML manifest parser, **Feature** graph resolver, variable layering, JSON Schema generator, and offline `dmc validate [--strict]`.
- Sibling repository `declarative-machine-config-validate-action` (downloads versioned `dmc` and runs `dmc validate`).
- Atomic incremental JSON **Local State** with per-resource **Provenance**.
- Native dotfiles engine (MiniJinja templates, copy + opt-in symlink, backups, interactive diff/overwrite/capture/merge, `dmc capture`, `dmc edit`).
- Tier-1 system package **Providers**: Arch `pacman` + AUR (`paru`/`yay`), Windows `winget` + `scoop` (with buckets) + `choco`, with prompt-before-bootstrap handling.
- Batched single-prompt elevation (`sudo` on Arch, single UAC self-worker on Windows 11).
- Core CLI (`init`, `sync`, `diff`, `status`, `upgrade`, `doctor`, `repo-path`, `git`) + Layers 1–4 tests for Milestone 1.

### Milestone 2 — Secrets, Dev Ecosystems & OS Resources
- Official Proton Pass `pass-cli` (`pass://`) resolver with per-**Sync** in-memory caching + built-in `age` decryption (key file / passphrase / SSH / `pass://`).
- Dev-ecosystem **Providers**: `mise`, `rustup` / `cargo`, `uv`, `npm` / `pnpm`, VS Code-family extensions (`code`, `codium`, `cursor`).
- Managed directories (empty-only prune) and clonable git repositories (`ff-only` clean-only updates, never auto-deleted).
- Reversible OS settings **Providers**: Windows Registry (`HKCU`/`HKLM`), User/Machine Env & `PATH`, Linux `systemd` (`--user` & system), `/etc` files.
- Escape-hatch **Tasks** and deduplicated `on_change` **Hooks**.
- Additive Layer 2–4 tests for all Milestone 2 **Providers**.

### Milestone 3 — Tray Indicator, Bootstrap & Tier-2
- Read-only background **Drift** monitor & OS login/timer scheduler (strictly non-interactive).
- Native desktop tray icon (`dmc tray`): Win32 on Windows 11, pure-Rust D-Bus `StatusNotifierItem` (`ksni`) on Arch Linux.
- Static version-aware bootstrap scripts (`scripts/install.sh`, `scripts/install.ps1`) + `dmc self-update`.
- Tier-2 **Providers**: Debian/Ubuntu (`apt`), Fedora (`dnf`), Flatpak, macOS (`brew`).
- Additive smoke tests covering bootstrap idempotency, self-update, and Tier-2 **Providers**.
