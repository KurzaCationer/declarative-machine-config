# Rules

- Use git for small non-implementation changes that don't need pull requests; use GitHub native stacked PRs (`gh stack`) for stacked implementation changes.
- Always commit with conventional commit syntax.

## Concurrency & Worktrees

- Run concurrent threads and agents in isolated git worktrees (one branch per worktree); never share a checkout across active threads, and clean up worktrees once their branch is merged or settled.
- Branch independent work from `origin/main`; only stack branches with `gh stack` when a change depends on another open PR.
- Never check out, amend, rebase, or delete a branch owned by another active worktree.
- Keep PRs small, focused, and minimal in file footprint to reduce merge conflicts and keep parallel CI queues fast; let CI cancel superseded PR runs and use auto-merge once required checks pass.
- Write parallel-safe tests and CI smoke checks: use `tempfile::TempDir` or unique GUID-scoped paths, OS-assigned loopback ports (`127.0.0.1:0`), unique registry/env names with `finally`/`trap` cleanup, and avoid mutating process-global state (`set_var`, `set_current_dir`) without isolation.

## Stack-Aware CI Gate Invariants

This repository uses `.github/workflows/_stack-ci-gate.yml` to skip redundant CI on mid-stack `gh stack` PRs while running full CI on bottom, top, and standalone PRs. Preserve these invariants when editing workflows:

1. **NEVER add `edited` or `labeled` to `.github/workflows/ci.yml` (`on.pull_request.types`).**
   - A skipped run triggered by a PR description edit or unrelated label on the same commit SHA overwrites a failed required status check with green. Keep `edited`/`labeled` isolated in `.github/workflows/stack-ci-retrigger.yml`.
2. **ALWAYS use fail-open expressions on gated jobs**:
   - Top-level gated jobs: `if: ${{ !cancelled() && needs.stack-gate.outputs.should-run != 'false' }}` (never `== 'true'`).
   - Downstream jobs depending on another CI job `X`: also include `&& needs.X.result == 'success'`.
3. **ALWAYS keep `ci-required` (`CI Required`) in sync**:
   - Include `stack-gate` plus every PR CI job in `ci-required.needs` (exclude post-merge-only jobs like `nightly`).
   - Keep `if: ${{ always() && !cancelled() }}` on `ci-required`.
4. **NEVER cancel post-merge runs on `main`**: keep `cancel-in-progress: ${{ github.event_name == 'pull_request' }}`.
5. **NEVER add `actions/checkout` to `_stack-ci-gate.yml`**, and keep non-`gh-stack` PRs fail-safe (`should-run = 'true'`) and draft PRs treated the same as ready PRs.

## Stacked PR Commands for Agents (`gh stack`)

- Inspect stack state non-interactively: `gh stack view --json`
- Create and grow a stack: `gh stack init`, then `gh stack add` per layer
- Submit non-interactively: `gh stack submit --auto`
- Sync after a bottom PR squash-merges into `main`: `gh stack sync`
- Restack after editing a lower layer: `gh stack rebase --upstack`
- Force CI on a skipped mid-stack PR: `gh pr edit <number> --add-label run-ci` (and `gh run rerun <run-id>` if `STACK_CI_RERUN_TOKEN` is not configured)
- Avoid `gh stack modify` in non-interactive shells (opens a TUI).
