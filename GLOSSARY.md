# Declarative Machine Config

A cross-platform system for keeping machines converged with declarative software, dotfile, and OS configurations stored in a git repository without removing unmanaged state.

## Language

**State Repository**:
The git repository that acts as the declarative source of truth for **Machines**, **Features**, and managed files.
_Avoid_: Config Repository, dotfiles repo, source repo, manifest repo

**Machine**:
A single operating system installation declaratively defined in the **State Repository** with its own identity, variables, and enabled **Features**; dual-booting two operating systems on one physical computer yields two distinct **Machines**.
_Avoid_: PC, host, computer, node

**Feature**:
A named, composable capability grouping **Resources** and included **Features** that a **Machine** enables independently—or inherits automatically when always-on—handling platform differences internally.
_Avoid_: Profile, module, bundle, role, preset

**Resource**:
A single declarative unit of desired state on a **Machine**, such as a package, dotfile, managed directory, repository checkout, OS setting, or **Task**.
_Avoid_: Item, target, asset

**Local State**:
A **Machine**-local record of every tracked **Resource** and its **Provenance**, stored outside the **State Repository**.
_Avoid_: State Ledger, cache, lockfile, state database

**Provenance**:
A **Resource**'s management lineage in **Local State**—either created by this tool or pre-existing on the **Machine** prior to management—which determines whether the tool is permitted to remove it.
_Avoid_: Ownership, origin, source

**Orphan**:
A tool-created **Resource** in **Local State** that is no longer declared by the **Machine**'s active **Features**, making it eligible for removal on **Sync**.
_Avoid_: Stale resource, leftover, unmanaged item

**Drift**:
Any difference between a **Machine**'s live state and the desired state declared in its **State Repository**, whether caused by unapplied remote commits or local modifications.
_Avoid_: Divergence, desync

**Sync**:
The convergent operation that brings a **Machine** in line with its **State Repository**—installing missing **Resources**, applying managed files and settings, and pruning **Orphans**—without upgrading already-installed packages.
_Avoid_: Apply, reconcile, deploy

**Upgrade**:
An explicit operation, separate from **Sync**, that advances installed packages to newer versions via their native **Providers**.
_Avoid_: Update, bump

**Capture**:
An explicit operation that pulls a local modification or untracked **Resource** from a **Machine** back into the **State Repository**.
_Avoid_: Re-add, import, backport

**Provider**:
A component responsible for inspecting, applying, and pruning one class of **Resource** on a **Machine** (such as a specific package manager, file renderer, or OS settings store).
_Avoid_: Backend, driver, plugin, adapter

**Sync Status**:
The read-only snapshot produced by periodic **Drift** checks describing whether a **Machine** is converged, behind remote commits, locally dirty, or errored.
_Avoid_: Health, indicator state

**Task**:
An escape-hatch **Resource** declared with an idempotent check, an apply action, and an optional removal action for state not covered by a built-in **Provider**.
_Avoid_: Script, custom command, escape hatch

**Hook**:
A deduplicated side-effect command (such as reloading a service or rebuilding a cache) that runs once at the end of a **Sync** only when its watched **Resources** changed.
_Avoid_: Trigger, callback, post-script
