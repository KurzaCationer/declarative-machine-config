#!/usr/bin/env python3
"""Resolve the next stable or nightly release version from conventional commits."""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from dataclasses import asdict, dataclass
from pathlib import Path

STABLE_TAG_RE = re.compile(r"^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
CONVENTIONAL_HEADER_RE = re.compile(
    r"^(?P<type>[a-zA-Z]+)(?:\((?P<scope>[^)\r\n]+)\))?(?P<bang>!)?:\s+.+"
)
BREAKING_FOOTER_RE = re.compile(r"^BREAKING[ -]CHANGE:\s+\S", re.MULTILINE)

BUMP_NONE = 0
BUMP_PATCH = 1
BUMP_MINOR = 2
BUMP_BREAKING = 3


@dataclass(frozen=True)
class Resolution:
    should_release: bool
    version: str
    tag: str
    prerelease: bool
    sha: str
    latest_stable_tag: str
    tag_exists: bool
    reason: str


def run_git(repo: Path, *args: str) -> str:
    result = subprocess.run(
        ["git", "-C", str(repo), *args],
        check=False,
        capture_output=True,
        text=True,
        encoding="utf-8",
    )
    if result.returncode != 0:
        raise RuntimeError(
            f"git {' '.join(args)} failed (exit {result.returncode}): {result.stderr.strip()}"
        )
    return result.stdout


def parse_stable_version(tag: str) -> tuple[int, int, int] | None:
    match = STABLE_TAG_RE.match(tag.strip())
    if not match:
        return None
    return (int(match.group(1)), int(match.group(2)), int(match.group(3)))


def classify_commit(message: str) -> int:
    normalized = message.replace("\r\n", "\n").lstrip("\n")
    if not normalized:
        return BUMP_NONE

    lines = normalized.split("\n")
    header = lines[0]
    match = CONVENTIONAL_HEADER_RE.match(header)

    if BREAKING_FOOTER_RE.search(normalized):
        return BUMP_BREAKING

    if not match:
        return BUMP_NONE

    if match.group("bang"):
        return BUMP_BREAKING

    commit_type = match.group("type").lower()
    if commit_type == "feat":
        return BUMP_MINOR
    if commit_type in {"fix", "perf"}:
        return BUMP_PATCH
    return BUMP_NONE


def bump_version(current: tuple[int, int, int], bump: int) -> tuple[int, int, int]:
    major, minor, patch = current
    if major == 0:
        if bump == BUMP_BREAKING:
            return (0, minor + 1, 0)
        return (0, minor, patch + 1)

    if bump == BUMP_BREAKING:
        return (major + 1, 0, 0)
    if bump == BUMP_MINOR:
        return (major, minor + 1, 0)
    return (major, minor, patch + 1)


def find_latest_stable_tag(repo: Path, sha: str) -> tuple[str, tuple[int, int, int]] | None:
    tags = run_git(repo, "tag", "--merged", sha).splitlines()
    candidates: list[tuple[tuple[int, int, int], str]] = []
    for raw_tag in tags:
        parsed = parse_stable_version(raw_tag)
        if parsed is not None:
            candidates.append((parsed, raw_tag.strip()))
    if not candidates:
        return None
    candidates.sort(key=lambda item: item[0], reverse=True)
    version, tag = candidates[0]
    return (tag, version)


def get_commits_since(repo: Path, base_tag: str, sha: str) -> list[str]:
    output = run_git(repo, "log", "-z", "--format=%B", f"{base_tag}..{sha}")
    if not output:
        return []
    messages = output.split("\x00")
    if messages and messages[-1] == "":
        messages.pop()
    return [msg.strip("\r\n") for msg in messages]


def check_tag_matches_sha(repo: Path, tag: str, sha: str) -> bool:
    result = subprocess.run(
        ["git", "-C", str(repo), "rev-parse", "--verify", "--quiet", f"refs/tags/{tag}"],
        check=False,
        capture_output=True,
        text=True,
        encoding="utf-8",
    )
    if result.returncode != 0:
        return False
    tagged_commit = run_git(repo, "rev-parse", f"refs/tags/{tag}^{{commit}}").strip()
    if tagged_commit != sha:
        raise ValueError(
            f"tag '{tag}' already exists on commit {tagged_commit}, expected {sha}"
        )
    return True


def resolve_version(
    repo: Path,
    channel: str,
    ref: str = "HEAD",
    initial_version: str = "0.1.0",
) -> Resolution:
    if channel not in {"stable", "nightly"}:
        raise ValueError(f"unsupported channel: {channel}")
    if parse_stable_version(f"v{initial_version}") is None:
        raise ValueError(f"invalid initial version: {initial_version}")

    sha = run_git(repo, "rev-parse", f"{ref}^{{commit}}").strip()
    latest = find_latest_stable_tag(repo, sha)

    if latest is None:
        if channel == "stable":
            version = initial_version
            tag = f"v{version}"
            tag_exists = check_tag_matches_sha(repo, tag, sha)
            return Resolution(
                should_release=True,
                version=version,
                tag=tag,
                prerelease=False,
                sha=sha,
                latest_stable_tag="",
                tag_exists=tag_exists,
                reason=f"no stable tag exists yet; bootstrapping {tag}",
            )

        commit_count = int(run_git(repo, "rev-list", "--count", sha).strip())
        version = f"{initial_version}-nightly.{commit_count}"
        tag = f"v{version}"
        tag_exists = check_tag_matches_sha(repo, tag, sha)
        return Resolution(
            should_release=True,
            version=version,
            tag=tag,
            prerelease=True,
            sha=sha,
            latest_stable_tag="",
            tag_exists=tag_exists,
            reason=f"no stable tag exists yet; nightly targeting {initial_version}",
        )

    latest_tag, latest_ver = latest
    latest_sha = run_git(repo, "rev-parse", f"refs/tags/{latest_tag}^{{commit}}").strip()
    if latest_sha == sha:
        return Resolution(
            should_release=False,
            version="",
            tag="",
            prerelease=(channel == "nightly"),
            sha=sha,
            latest_stable_tag=latest_tag,
            tag_exists=False,
            reason=f"commit is already tagged as stable {latest_tag}",
        )

    messages = get_commits_since(repo, latest_tag, sha)
    if not messages:
        return Resolution(
            should_release=False,
            version="",
            tag="",
            prerelease=(channel == "nightly"),
            sha=sha,
            latest_stable_tag=latest_tag,
            tag_exists=False,
            reason=f"no commits since {latest_tag}",
        )

    highest_bump = max(classify_commit(msg) for msg in messages)
    if highest_bump == BUMP_NONE:
        if channel == "stable":
            return Resolution(
                should_release=False,
                version="",
                tag="",
                prerelease=False,
                sha=sha,
                latest_stable_tag=latest_tag,
                tag_exists=False,
                reason=f"no releasable commits since {latest_tag}",
            )
        next_ver = bump_version(latest_ver, BUMP_PATCH)
    else:
        next_ver = bump_version(latest_ver, highest_bump)

    base_version = f"{next_ver[0]}.{next_ver[1]}.{next_ver[2]}"
    if channel == "stable":
        version = base_version
        prerelease = False
        reason = f"coalesced {len(messages)} commit(s) since {latest_tag} into v{version}"
    else:
        version = f"{base_version}-nightly.{len(messages)}"
        prerelease = True
        reason = f"nightly after {latest_tag} ({len(messages)} commit(s)) targeting {base_version}"

    tag = f"v{version}"
    tag_exists = check_tag_matches_sha(repo, tag, sha)
    return Resolution(
        should_release=True,
        version=version,
        tag=tag,
        prerelease=prerelease,
        sha=sha,
        latest_stable_tag=latest_tag,
        tag_exists=tag_exists,
        reason=reason,
    )


def write_github_outputs(path: Path, resolution: Resolution) -> None:
    values = {
        "should_release": "true" if resolution.should_release else "false",
        "version": resolution.version,
        "tag": resolution.tag,
        "prerelease": "true" if resolution.prerelease else "false",
        "sha": resolution.sha,
        "latest_stable_tag": resolution.latest_stable_tag,
        "tag_exists": "true" if resolution.tag_exists else "false",
        "reason": resolution.reason,
    }
    with path.open("a", encoding="utf-8", newline="\n") as fh:
        for key, value in values.items():
            fh.write(f"{key}={value}\n")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--channel", required=True, choices=("stable", "nightly"))
    parser.add_argument("--ref", default="HEAD")
    parser.add_argument("--repo", default=".")
    parser.add_argument("--initial-version", default="0.1.0")
    parser.add_argument("--github-output", type=Path, default=None)
    args = parser.parse_args(argv)

    resolution = resolve_version(
        repo=Path(args.repo),
        channel=args.channel,
        ref=args.ref,
        initial_version=args.initial_version,
    )

    if args.github_output is not None:
        write_github_outputs(args.github_output, resolution)

    print(json.dumps(asdict(resolution), indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
