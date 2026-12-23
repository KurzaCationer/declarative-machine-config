#!/bin/sh
set -eu

# Self-hosted, version-aware bootstrap script for Declarative Machine Config (`dmc`).
# Inspects `dmc --version` before downloading, stays on the installed release channel
# (stable vs nightly) unless overridden, and never redownloads a matching version.

RELEASE_REPO="${DMC_RELEASE_REPO:-KurzaCationer/declarative-machine-config}"
VERSION="${DMC_VERSION:-latest}"
INSTALL_DIR="${DMC_INSTALL_DIR:-${HOME}/.local/bin}"
REPO_URL="${DMC_REPO_URL:-}"
DOWNLOAD_BASE_URL="${DMC_DOWNLOAD_BASE_URL:-}"
CHANNEL=""
DRY_RUN=0

case "${DMC_NIGHTLY:-}" in
  1|true|TRUE|yes|YES) CHANNEL="nightly" ;;
esac

usage() {
  cat <<'EOF'
Usage: install.sh [options]

Options:
  --release-repo <owner/repo>  GitHub repo publishing dmc releases (env: DMC_RELEASE_REPO)
  --version <ver|latest>       Target version/tag to install (env: DMC_VERSION, default: latest)
  --nightly                    Install/update from the latest nightly prerelease (env: DMC_NIGHTLY=1)
  --stable                     Install/update from the latest stable release
  --install-dir <path>         Directory to install dmc into (env: DMC_INSTALL_DIR)
  --repo-url <url>             Optional State Repository URL for `dmc init` (env: DMC_REPO_URL)
  --download-base-url <url>    Direct base URL holding binary + SHA256SUMS.txt (env: DMC_DOWNLOAD_BASE_URL)
  --dry-run                    Print actions without downloading or modifying files
  -h, --help                   Show this help
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --release-repo)
      RELEASE_REPO="$2"
      shift 2
      ;;
    --version)
      VERSION="$2"
      shift 2
      ;;
    --nightly)
      if [ "$CHANNEL" = "stable" ]; then
        echo "error: --nightly and --stable cannot be used together" >&2
        exit 2
      fi
      CHANNEL="nightly"
      shift
      ;;
    --stable)
      if [ "$CHANNEL" = "nightly" ]; then
        echo "error: --nightly and --stable cannot be used together" >&2
        exit 2
      fi
      CHANNEL="stable"
      shift
      ;;
    --install-dir)
      INSTALL_DIR="$2"
      shift 2
      ;;
    --repo-url)
      REPO_URL="$2"
      shift 2
      ;;
    --download-base-url)
      DOWNLOAD_BASE_URL="$2"
      shift 2
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

normalize_version() {
  printf '%s' "$1" | sed 's/^dmc[[:space:]]*//; s/^v//; s/[[:space:]]*$//'
}

detect_asset() {
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}:${arch}" in
    Linux:x86_64|Linux:amd64)
      printf 'dmc-x86_64-unknown-linux-gnu'
      ;;
    Linux:aarch64|Linux:arm64)
      printf 'dmc-aarch64-unknown-linux-gnu'
      ;;
    Darwin:x86_64)
      printf 'dmc-x86_64-apple-darwin'
      ;;
    Darwin:arm64|Darwin:aarch64)
      printf 'dmc-aarch64-apple-darwin'
      ;;
    *)
      echo "error: unsupported platform: ${os} ${arch}" >&2
      exit 1
      ;;
  esac
}

http_get_stdout() {
  url="$1"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$url"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO- "$url"
  else
    echo "error: neither curl nor wget is available" >&2
    exit 1
  fi
}

download_file() {
  url="$1"
  dest="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL -o "$dest" "$url"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "$dest" "$url"
  else
    echo "error: neither curl nor wget is available" >&2
    exit 1
  fi
}

sha256_file() {
  file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print $1}'
  else
    echo "error: neither sha256sum nor shasum is available" >&2
    exit 1
  fi
}

ASSET="$(detect_asset)"
TARGET_BIN="${INSTALL_DIR}/dmc"

EXISTING_BIN=""
INSTALLED_VER=""
if [ -x "$TARGET_BIN" ]; then
  EXISTING_BIN="$TARGET_BIN"
elif command -v dmc >/dev/null 2>&1; then
  EXISTING_BIN="$(command -v dmc)"
fi

if [ -n "$EXISTING_BIN" ]; then
  installed_raw="$("$EXISTING_BIN" --version 2>/dev/null || true)"
  INSTALLED_VER="$(normalize_version "$installed_raw")"
fi

# Preserve an existing nightly installation's channel unless overridden.
if [ -z "$CHANNEL" ]; then
  case "$INSTALLED_VER" in
    *-nightly*) CHANNEL="nightly" ;;
    *) CHANNEL="stable" ;;
  esac
fi

if [ "$VERSION" = "latest" ]; then
  if [ -n "$DOWNLOAD_BASE_URL" ]; then
    echo "error: --version must be pinned when using --download-base-url" >&2
    exit 1
  fi
  if [ "$CHANNEL" = "nightly" ]; then
    api_url="https://api.github.com/repos/${RELEASE_REPO}/releases?per_page=30"
    tag="$(http_get_stdout "$api_url" | tr ',' '\n' | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*-nightly[^"]*\)".*/\1/p' | head -n 1)"
    if [ -z "$tag" ]; then
      echo "error: failed to resolve latest nightly release tag from ${api_url}" >&2
      exit 1
    fi
  else
    api_url="https://api.github.com/repos/${RELEASE_REPO}/releases/latest"
    tag="$(http_get_stdout "$api_url" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
    if [ -z "$tag" ]; then
      echo "error: failed to resolve latest stable release tag from ${api_url} (pass --nightly to install the latest nightly prerelease)" >&2
      exit 1
    fi
  fi
  TARGET_TAG="$tag"
else
  case "$VERSION" in
    v*) TARGET_TAG="$VERSION" ;;
    *) TARGET_TAG="v${VERSION}" ;;
  esac
fi

TARGET_VER="$(normalize_version "$TARGET_TAG")"
NEED_INSTALL=1

if [ -n "$EXISTING_BIN" ] && [ "$INSTALLED_VER" = "$TARGET_VER" ]; then
  echo "dmc ${TARGET_VER} is already installed at ${EXISTING_BIN}; skipping download."
  TARGET_BIN="$EXISTING_BIN"
  NEED_INSTALL=0
fi

if [ -n "$DOWNLOAD_BASE_URL" ]; then
  BASE_URL="${DOWNLOAD_BASE_URL%/}"
else
  BASE_URL="https://github.com/${RELEASE_REPO}/releases/download/${TARGET_TAG}"
fi

if [ "$DRY_RUN" -eq 1 ]; then
  if [ "$NEED_INSTALL" -eq 1 ]; then
    echo "dry-run: would download ${BASE_URL}/${ASSET} and verify SHA256SUMS.txt"
    echo "dry-run: would install to ${TARGET_BIN}"
  fi
  if [ -n "$REPO_URL" ]; then
    echo "dry-run: would run ${TARGET_BIN} init ${REPO_URL}"
  fi
  exit 0
fi

if [ "$NEED_INSTALL" -eq 1 ]; then
  TMP_DIR="$(mktemp -d)"
  trap 'rm -rf "$TMP_DIR"' EXIT

  echo "downloading ${ASSET} (${TARGET_TAG})..."
  download_file "${BASE_URL}/SHA256SUMS.txt" "${TMP_DIR}/SHA256SUMS.txt"
  download_file "${BASE_URL}/${ASSET}" "${TMP_DIR}/${ASSET}"

  expected_hash="$(awk -v asset="$ASSET" '
    {
      name = $2
      sub(/^\*/, "", name)
      sub(/^\.\//, "", name)
      if (name == asset) { print tolower($1); exit }
    }
  ' "${TMP_DIR}/SHA256SUMS.txt")"

  if [ -z "$expected_hash" ]; then
    echo "error: checksum entry for ${ASSET} not found in SHA256SUMS.txt" >&2
    exit 1
  fi

  actual_hash="$(sha256_file "${TMP_DIR}/${ASSET}" | tr '[:upper:]' '[:lower:]')"
  if [ "$actual_hash" != "$expected_hash" ]; then
    echo "error: SHA-256 mismatch for ${ASSET} (expected ${expected_hash}, got ${actual_hash})" >&2
    exit 1
  fi

  mkdir -p "$INSTALL_DIR"
  STAGED="${INSTALL_DIR}/.dmc.tmp.$$"
  cp "${TMP_DIR}/${ASSET}" "$STAGED"
  chmod 0755 "$STAGED"
  mv -f "$STAGED" "$TARGET_BIN"
  echo "installed dmc ${TARGET_VER} to ${TARGET_BIN}"
fi

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    echo "note: ${INSTALL_DIR} is not on your PATH; add it to your shell profile to run 'dmc' directly."
    ;;
esac

if [ -n "$REPO_URL" ]; then
  # When piped via `curl ... | sh`, stdin is not a TTY; reattach /dev/tty if available so
  # `dmc init` can interactively select a Machine.
  if [ ! -t 0 ] && [ -r /dev/tty ] && (exec </dev/tty) 2>/dev/null; then
    "$TARGET_BIN" init "$REPO_URL" </dev/tty
  else
    "$TARGET_BIN" init "$REPO_URL"
  fi
  echo "Next steps: run 'dmc diff' to review changes, then 'dmc sync' to converge this Machine."
fi
