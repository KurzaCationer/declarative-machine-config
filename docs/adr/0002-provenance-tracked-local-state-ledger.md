# Track per-resource provenance in a local State Ledger

Every managed **Machine** maintains a local **State Ledger** recording each tracked **Resource** and its **Provenance** (`installed` vs. `pre-existing`) per **Provider**. Unlike purely declarative systems that assume full ownership and prune anything undeclared, this tool will never uninstall software or delete state that existed on the **Machine** prior to management, while still pruning tool-installed **Orphans** removed from the **Config Repository**.

## Considered Options

- **Full-ownership declarative pruning (NixOS / strict package-list sync)**: Maximizes reproducibility, but is dangerous on personal gaming and development machines where software is frequently installed ad hoc.
- **Additive-only (never uninstall anything)**: Safe, but defeats profile switching and leaves machines cluttered when removing a profile or cleaning up unused software.

## Consequences

- Every **Provider** must support inspecting whether a **Resource** already exists *before* applying so pre-existing items are recorded accurately on first observation.
- Switching a **Machine** off a **Profile** cleanly removes what this tool installed for that profile while preserving anything the user installed independently.
