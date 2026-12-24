#!/usr/bin/env bash
set -euo pipefail

cargo build --bin dmc
DMC="$PWD/target/debug/dmc"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

"$DMC" --version
"$DMC" --repo-dir "$TMP/repo" --state-dir "$TMP/state" --machine arch-smoke init --yes
"$DMC" --repo-dir "$TMP/repo" --state-dir "$TMP/state" validate --strict
"$DMC" --repo-dir "$TMP/repo" --state-dir "$TMP/state" --machine arch-smoke status --format json

# Milestone 2 smoke: dirs, git repo (clone + dirty guard + preserve on prune), task, hook.
mkdir -p "$TMP/origin"
git init --bare "$TMP/origin/demo.git"
git clone "$TMP/origin/demo.git" "$TMP/seed"
git -C "$TMP/seed" config user.email "ci@example.com"
git -C "$TMP/seed" config user.name "CI"
echo "hello" > "$TMP/seed/README.md"
git -C "$TMP/seed" add README.md
git -C "$TMP/seed" commit -m "init"
git -C "$TMP/seed" push origin HEAD:main
git -C "$TMP/origin/demo.git" symbolic-ref HEAD refs/heads/main

cat > "$TMP/repo/machines/arch-smoke.toml" <<EOF
id = "arch-smoke"
os = "linux"
distro = "arch"
arch = "x86_64"
features = ["base"]
[[directories]]
path = "$TMP/new-dir"
[[git_repos]]
url = "$TMP/origin/demo.git"
target = "$TMP/checkout"
update = "ff-only"
[[tasks]]
name = "smoke-task"
check = "test -f $TMP/task.ok"
apply = "touch $TMP/task.ok"
remove = "rm -f $TMP/task.ok"
[[hooks]]
name = "smoke-hook"
watch = ["directory:*", "task:smoke-task"]
command = "echo fired >> $TMP/hook.log"
EOF

"$DMC" --repo-dir "$TMP/repo" --state-dir "$TMP/state" validate --strict
"$DMC" --repo-dir "$TMP/repo" --state-dir "$TMP/state" --machine arch-smoke sync --no-pull --yes
test -d "$TMP/new-dir"
test -d "$TMP/checkout/.git"
test -f "$TMP/task.ok"
test "$(wc -l < "$TMP/hook.log")" -eq 1

# Dirty checkout must never be reset or overwritten.
echo "dirty" >> "$TMP/checkout/README.md"
"$DMC" --repo-dir "$TMP/repo" --state-dir "$TMP/state" --machine arch-smoke sync --no-pull --yes
grep -q "dirty" "$TMP/checkout/README.md"

# Prune removes empty dir and runs task remove, preserves git checkout!
cat > "$TMP/repo/machines/arch-smoke.toml" <<EOF
id = "arch-smoke"
os = "linux"
distro = "arch"
arch = "x86_64"
features = ["base"]
EOF

"$DMC" --repo-dir "$TMP/repo" --state-dir "$TMP/state" --machine arch-smoke sync --no-pull --yes
test ! -d "$TMP/new-dir"
test ! -f "$TMP/task.ok"
test -d "$TMP/checkout/.git"
"$DMC" --repo-dir "$TMP/repo" --state-dir "$TMP/state" --machine arch-smoke doctor

# Assert output matches a grep pattern without piping directly to `grep -q`
# (which closes the pipe on the first match and causes SIGPIPE / exit 141
# under `set -o pipefail` whenever the producer writes additional lines).
assert_matches() {
  local output="$1"
  local pattern="$2"
  if ! grep -q -- "$pattern" <<<"$output"; then
    echo "assertion failed: expected output matching /$pattern/, got:" >&2
    printf '%s\n' "$output" >&2
    exit 1
  fi
}

# Milestone 3 smoke: tray check/pause/resume/render, tray --once, Tier-2 doctor entries,
# idempotent scripts/install.sh (zero redownloads on matching version), and self-update.
RENDER_OUT="$("$DMC" --repo-dir "$TMP/repo" --state-dir "$TMP/state" --machine arch-smoke tray render --target linux --interval-minutes 15)"
assert_matches "$RENDER_OUT" "OnUnitActiveSec=15min"
assert_matches "$RENDER_OUT" "tray check --if-unpaused"
CHECK_OUT="$("$DMC" --repo-dir "$TMP/repo" --state-dir "$TMP/state" --machine arch-smoke tray check --format json)"
assert_matches "$CHECK_OUT" '"state"'
test -f "$TMP/state/status.json"
"$DMC" --repo-dir "$TMP/repo" --state-dir "$TMP/state" --machine arch-smoke tray pause
PAUSED_OUT="$("$DMC" --repo-dir "$TMP/repo" --state-dir "$TMP/state" --machine arch-smoke tray check --if-unpaused)"
assert_matches "$PAUSED_OUT" "paused"
TRAY_OUT="$("$DMC" --repo-dir "$TMP/repo" --state-dir "$TMP/state" --machine arch-smoke tray --once)"
assert_matches "$TRAY_OUT" "Resume Checks"
"$DMC" --repo-dir "$TMP/repo" --state-dir "$TMP/state" --machine arch-smoke tray resume

DOCTOR_OUT="$("$DMC" --repo-dir "$TMP/repo" --state-dir "$TMP/state" --machine arch-smoke doctor)"
for prov in apt dnf flatpak brew; do
  assert_matches "$DOCTOR_OUT" "provider ${prov}:"
done

mkdir -p "$TMP/release" "$TMP/install-bin"
cp "$DMC" "$TMP/release/dmc-x86_64-unknown-linux-gnu"
(cd "$TMP/release" && sha256sum dmc-x86_64-unknown-linux-gnu > SHA256SUMS.txt)

python3 - "$TMP/release" "$TMP/req.log" "$TMP/port" <<'PY' &
import http.server, os, sys
root, log_path, port_path = sys.argv[1], sys.argv[2], sys.argv[3]
class Handler(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *a, **kw):
        super().__init__(*a, directory=root, **kw)
    def do_GET(self):
        with open(log_path, "a") as f:
            f.write(self.path + "\n")
        super().do_GET()
    def log_message(self, *args):
        pass
srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
with open(port_path, "w") as f:
    f.write(str(srv.server_address[1]))
srv.serve_forever()
PY
SRV_PID=$!
trap 'kill "$SRV_PID" 2>/dev/null || true; rm -rf "$TMP"' EXIT

while [ ! -s "$TMP/port" ]; do sleep 0.1; done
PORT="$(cat "$TMP/port")"

sh scripts/install.sh --version 0.1.0 --install-dir "$TMP/install-bin" --download-base-url "http://127.0.0.1:$PORT"
VER_OUT="$("$TMP/install-bin/dmc" --version)"
assert_matches "$VER_OUT" "0.1.0"
REQ_AFTER_FIRST="$(wc -l < "$TMP/req.log")"
test "$REQ_AFTER_FIRST" -eq 2
SECOND_INSTALL_OUT="$(sh scripts/install.sh --version 0.1.0 --install-dir "$TMP/install-bin" --download-base-url "http://127.0.0.1:$PORT")"
assert_matches "$SECOND_INSTALL_OUT" "skipping download"
REQ_AFTER_SECOND="$(wc -l < "$TMP/req.log")"
test "$REQ_AFTER_SECOND" -eq "$REQ_AFTER_FIRST"
REINIT_OUT="$(sh scripts/install.sh --version 0.1.0 --install-dir "$TMP/install-bin" --download-base-url "http://127.0.0.1:$PORT" --repo-url https://example.invalid/dmc-state --dry-run)"
assert_matches "$REINIT_OUT" "skipping download"
assert_matches "$REINIT_OUT" "would run .* init https://example.invalid/dmc-state"
UPDATE_OUT="$("$DMC" self-update --version 0.2.0 --base-url "http://127.0.0.1:$PORT" --target-exe "$TMP/self-updated-dmc")"
assert_matches "$UPDATE_OUT" "0.1.0 -> 0.2.0"
test -x "$TMP/self-updated-dmc"

# Destroy smoke: sync a managed directory + task, destroy (removing resources, repo, and local state), and re-init fresh.
"$DMC" --repo-dir "$TMP/destroy-repo" --state-dir "$TMP/destroy-state" --machine destroy-smoke init --yes
cat > "$TMP/destroy-repo/machines/destroy-smoke.toml" <<EOF
id = "destroy-smoke"
os = "linux"
distro = "arch"
arch = "x86_64"
features = ["base"]
[[directories]]
path = "$TMP/destroy-dir"
[[tasks]]
name = "destroy-task"
check = "test -f $TMP/destroy-task.ok"
apply = "touch $TMP/destroy-task.ok"
remove = "rm -f $TMP/destroy-task.ok"
EOF
"$DMC" --repo-dir "$TMP/destroy-repo" --state-dir "$TMP/destroy-state" --machine destroy-smoke sync --no-pull --yes
test -d "$TMP/destroy-dir"
test -f "$TMP/destroy-task.ok"
DRY_DESTROY="$("$DMC" --repo-dir "$TMP/destroy-repo" --state-dir "$TMP/destroy-state" destroy --dry-run)"
assert_matches "$DRY_DESTROY" "delete local State Repository"
test -d "$TMP/destroy-dir"
"$DMC" --repo-dir "$TMP/destroy-repo" --state-dir "$TMP/destroy-state" destroy --yes
test ! -d "$TMP/destroy-dir"
test ! -f "$TMP/destroy-task.ok"
test ! -d "$TMP/destroy-repo"
test ! -d "$TMP/destroy-state"
"$DMC" --repo-dir "$TMP/destroy-repo" --state-dir "$TMP/destroy-state" --machine destroy-smoke init --yes
test -f "$TMP/destroy-repo/machines/destroy-smoke.toml"
