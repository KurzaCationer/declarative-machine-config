# Run unprivileged by default and batch privileged operations

`dmc` always executes as the normal unprivileged user and isolates privileged operations into a single batched elevation boundary—acquiring `sudo` once on Arch Linux and invoking a single UAC-elevated worker (`dmc` itself) on Windows 11. Running the entire process elevated breaks user-space tools (`makepkg`/AUR helpers, `scoop`, `systemd --user`) and corrupts dotfile ownership, while elevating per resource produces unacceptable repeated UAC prompts on Windows.

## Considered Options

- **Require running the whole CLI as root / Administrator**: Simplifies `pacman`, `choco`, and `HKLM` access, but is incompatible with `makepkg` (which refuses root), `scoop` (which expects user context), and home-directory file ownership.
- **Elevate individually per privileged command**: Avoids breaking user-space tools, but triggers separate UAC prompts for every `choco`, elevated `winget`, and `HKLM` registry operation on Windows 11.

## Consequences

- Every **Provider** must declare whether each planned operation requires elevation so the execution planner can split user-space and privileged actions cleanly.
- The Windows elevated worker exchanges a serialized sub-plan and incremental **State Ledger** results with the parent process over a secure local channel so per-resource crash safety is preserved.
