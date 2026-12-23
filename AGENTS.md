# Rules

- Use git for small non-implementation changes that don't need pull requests, use graphite for any implementation changes that do need them.
- Always commit with conventional commit syntax

## Concurrency & Worktrees

- Run concurrent threads and agents in isolated git worktrees (one branch per worktree); never share a checkout across active threads, and clean up worktrees once their branch is merged or settled.
- Branch independent work from `origin/main`; only stack branches with Graphite (`gt`) when a change depends on another open PR.
- Never check out, amend, rebase, or delete a branch owned by another active worktree.
- Keep PRs small, focused, and minimal in file footprint to reduce merge conflicts and keep parallel CI queues fast; let CI cancel superseded PR runs and use auto-merge once required checks pass.
- Write parallel-safe tests and CI smoke checks: use `tempfile::TempDir` or unique GUID-scoped paths, OS-assigned loopback ports (`127.0.0.1:0`), unique registry/env names with `finally`/`trap` cleanup, and avoid mutating process-global state (`set_var`, `set_current_dir`) without isolation.
