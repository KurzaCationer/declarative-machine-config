# Rules

- Use git for small non-implementation changes that don't need pull requests; use GitHub native stacked PRs (`gh stack`) for stacked implementation changes.
- Always commit with conventional commit syntax.

## Concurrency & Worktrees

- Run concurrent threads and agents in isolated git worktrees (one branch per worktree); never share a checkout across active threads, and clean up worktrees once their branch is merged or settled.
- Branch independent work from `origin/main`; only stack branches with `gh stack` when a change depends on another open PR.
- Never check out, amend, rebase, or delete a branch owned by another active worktree.
- Keep PRs small, focused, and minimal in file footprint to reduce merge conflicts and keep parallel CI queues fast; let CI cancel superseded PR runs and use auto-merge once required checks pass.
- Write parallel-safe tests and CI smoke checks: use `tempfile::TempDir` or unique GUID-scoped paths, OS-assigned loopback ports (`127.0.0.1:0`), unique registry/env names with `finally`/`trap` cleanup, and avoid mutating process-global state (`set_var`, `set_current_dir`) without isolation.

## Using gh stack with the CI gate

Use `gh stack` for dependent PRs. The gate reads GitHub's native `pr.stack`
metadata. Chaining PR base branches alone does not establish stack membership.
By default, CI runs on the bottom and top PRs and skips middle PRs. Drafts
follow the same rule. Missing stack metadata or API errors leave CI enabled.

- Inspect the stack with `gh stack view --json`.
- Start with `gh stack init`, commit the first layer, then run `gh stack add`
  before committing each additional layer. Submit with `gh stack submit --auto`.
- After changing a lower layer, run `gh stack rebase --upstack` and resubmit.
  Avoid interactive `gh stack modify` in automation.
- After the bottom PR squash-merges, run `gh stack sync` so the remaining
  layers rebase and CI can run on the new bottom PR.
- To test a skipped middle PR, run `gh pr edit <number> --add-label run-ci`.
  Without the retrigger workflow and its token, also rerun the skipped CI
  workflow with `gh run rerun <run-id>`.

When editing CI, keep PR triggers limited to `opened`, `synchronize`, and
`reopened`. Handle `edited` and `labeled` only in the separate retrigger workflow.
Gate jobs with `!cancelled() && needs.stack-gate.outputs.should-run != 'false'`
and require successful upstream jobs where applicable. Keep `CI Required`
dependent on `stack-gate` and every gated job.
