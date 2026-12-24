# 05 — Secrets & Untracked Local Overrides

Shows how to handle secrets without committing plaintext credentials to git: Proton Pass templates, native `age`-encrypted files, `[secrets]` key-reference layering, and untracked `local.toml` overrides.

## What This Shows

- Proton Pass `{{ secret("pass://Vault/Item/Field") }}` in MiniJinja templates (`files/npmrc.tmpl`)
- All `[secrets]` fields: `age_identity_file`, `age_ssh_key`, `age_identity_ref`, `age_passphrase_ref`, and `age_passphrase_env`
- Encrypted dotfiles (`.age`, `.tmpl.age`, and explicit `encrypted = true` + `template = false`) and encrypted `/etc` files (`[os_settings.etc_files]`)
- Per-file `age_identity` overrides
- Untracked per-machine overrides via [local.toml.example](./local.toml.example) (stored outside git at `<state_dir>/local.toml`)

## Non-Obvious Behavior

- **Offline `dmc validate` never needs live secrets**: `dmc validate` dry-renders `secret("pass://...")` calls using dummy placeholders (`<<SECRET:...>>`) and only checks that encrypted `.age` files exist and are non-empty, so CI can validate safely without Proton Pass or age keys.
- **No plaintext secrets in manifests**: `dmc validate` rejects raw `AGE-SECRET-KEY-...` strings anywhere in `[secrets]` or `age_identity`. Always use a local file path, an environment variable *name* (`age_passphrase_env`), or a `pass://` URI.
- **`local.toml` lives outside the State Repository**: Copy `local.toml.example` to `~/.local/share/dmc/local.toml` (Linux) or `%LOCALAPPDATA%\dmc\local.toml` (Windows 11) for machine-local `[vars]` and `[secrets]` that should never be committed.
- **Test ciphertext**: The sample encrypted files in `files/` are real ASCII-armored `age` files encrypted with the throwaway passphrase `dmc-example-passphrase` (containing non-sensitive demo text only).

## Validate

```sh
dmc validate --strict --repo-dir examples/05-secrets-and-local-overrides
```
