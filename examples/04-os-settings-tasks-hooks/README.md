# 04 — OS Settings, Tasks & Reactive Hooks

Shows reversible `[os_settings]` across Windows 11 and Arch Linux, escape-hatch idempotent `[[tasks]]`, and deduplicated Phase 7 `[[hooks]]`.

## What This Shows

- `[os_settings.registry]`: `HKCU` & `HKLM`, named values + `(Default)` value (`name = ""`), and all 5 `value_type` variants (`string`, `expand_string`, `dword`, `qword`, `multi_string`)
- `[os_settings.env]` and `[os_settings.path]` across `user` and `machine` scopes
- `[os_settings.systemd]` (`user` and `system` scopes with `enabled` and `active`)
- `[os_settings.etc_files]` (templated `/etc/...` files with Unix `mode`)
- `[[tasks]]` (`check`, `apply`, `remove`, `elevated`, `shell`)
- `[[hooks]]` (`watch` with exact IDs and trailing `*` wildcards, `elevated`, `shell`)

## Non-Obvious Behavior

- **Single batched elevation**: `dmc` runs unprivileged and batches all privileged work (`HKLM`, `machine`/`system` scopes, `/etc` files, and `elevated = true` tasks/hooks) behind at most one `sudo` or UAC prompt per `dmc sync`.
- **Reversible OS settings**: Prior registry values, env vars, `systemd` states, and `/etc` backups are recorded in **Local State** so removing an entry restores pre-existing state instead of blindly deleting it.
- **Deduplicated reactive hooks**: Each `[[hooks]]` entry runs at most once at the end of a `sync` (Phase 7) and only if at least one watched **Resource** actually changed.

## Validate

```sh
dmc validate --strict --repo-dir examples/04-os-settings-tasks-hooks
```
