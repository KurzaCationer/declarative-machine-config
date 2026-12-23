#!/usr/bin/env python3
"""Ephemerally patch [workspace.package] version in Cargo.toml for release builds."""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

SEMVER_RE = re.compile(
    r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)"
    r"(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$"
)
SECTION_HEADER_RE = re.compile(r"^\s*\[([^\]]+)\]\s*(?:#.*)?$")
VERSION_LINE_RE = re.compile(
    r'^(\s*version\s*=\s*)(["\'])([^"\']*)(\2)(\s*(?:#.*)?)$'
)


def patch_cargo_toml_text(text: str, new_version: str) -> str:
    if not SEMVER_RE.match(new_version):
        raise ValueError(f"invalid SemVer version: {new_version}")

    lines = text.splitlines(keepends=True)
    in_workspace_package = False
    replaced = 0

    for idx, raw_line in enumerate(lines):
        if raw_line.endswith("\r\n"):
            line, eol = raw_line[:-2], "\r\n"
        elif raw_line.endswith("\n"):
            line, eol = raw_line[:-1], "\n"
        else:
            line, eol = raw_line, ""

        section_match = SECTION_HEADER_RE.match(line)
        if section_match:
            in_workspace_package = section_match.group(1).strip() == "workspace.package"
            continue

        if in_workspace_package:
            version_match = VERSION_LINE_RE.match(line)
            if version_match:
                prefix, quote, _old, _close, suffix = version_match.groups()
                lines[idx] = f"{prefix}{quote}{new_version}{quote}{suffix}{eol}"
                replaced += 1

    if replaced != 1:
        raise ValueError(
            f"expected exactly 1 version entry under [workspace.package], found {replaced}"
        )

    return "".join(lines)


def patch_cargo_toml(path: Path, new_version: str) -> None:
    with path.open("r", encoding="utf-8", newline="") as fh:
        original = fh.read()
    updated = patch_cargo_toml_text(original, new_version)
    with path.open("w", encoding="utf-8", newline="") as fh:
        fh.write(updated)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", help="Target SemVer version (without leading 'v').")
    parser.add_argument(
        "--cargo-toml",
        type=Path,
        default=Path("Cargo.toml"),
        help="Path to the workspace root Cargo.toml.",
    )
    args = parser.parse_args(argv)

    version = args.version.strip()
    if version.startswith("v"):
        raise SystemExit(f"error: pass version without leading 'v', got '{version}'")

    patch_cargo_toml(args.cargo_toml, version)
    print(f"patched {args.cargo_toml} [workspace.package] version to {version}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
