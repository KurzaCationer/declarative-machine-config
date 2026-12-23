#!/usr/bin/env python3
"""Unit tests for .github/scripts release helpers."""

from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS_DIR))

import patch_cargo_version  # noqa: E402
import resolve_version  # noqa: E402


class TempGitRepo:
    def __init__(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.path = Path(self._tmp.name)
        self._git("init", "-b", "main")
        self._git("config", "user.name", "Test User")
        self._git("config", "user.email", "test@example.com")

    def close(self) -> None:
        self._tmp.cleanup()

    def __enter__(self) -> "TempGitRepo":
        return self

    def __exit__(self, *_: object) -> None:
        self.close()

    def _git(self, *args: str) -> str:
        res = subprocess.run(
            ["git", "-C", str(self.path), *args],
            check=True,
            capture_output=True,
            text=True,
            encoding="utf-8",
        )
        return res.stdout.strip()

    def commit(self, message: str) -> str:
        self._git("commit", "--allow-empty", "-m", message)
        return self._git("rev-parse", "HEAD")

    def tag(self, name: str, annotated: bool = False) -> None:
        if annotated:
            self._git("tag", "-a", name, "-m", f"Release {name}")
        else:
            self._git("tag", name)


class ResolveVersionTests(unittest.TestCase):
    def test_bootstrap_without_tags(self) -> None:
        with TempGitRepo() as repo:
            repo.commit("chore: init")
            sha = repo.commit("feat(core): add engine")

            stable = resolve_version.resolve_version(repo.path, "stable")
            self.assertTrue(stable.should_release)
            self.assertEqual(stable.version, "0.1.0")
            self.assertEqual(stable.tag, "v0.1.0")
            self.assertFalse(stable.prerelease)
            self.assertEqual(stable.sha, sha)
            self.assertFalse(stable.tag_exists)

            nightly = resolve_version.resolve_version(repo.path, "nightly")
            self.assertTrue(nightly.should_release)
            self.assertEqual(nightly.version, "0.1.0-nightly.2")
            self.assertEqual(nightly.tag, "v0.1.0-nightly.2")
            self.assertTrue(nightly.prerelease)

    def test_skips_when_head_has_stable_tag(self) -> None:
        with TempGitRepo() as repo:
            repo.commit("feat: initial")
            repo.tag("v0.1.0", annotated=True)

            stable = resolve_version.resolve_version(repo.path, "stable")
            nightly = resolve_version.resolve_version(repo.path, "nightly")
            self.assertFalse(stable.should_release)
            self.assertFalse(nightly.should_release)
            self.assertEqual(stable.latest_stable_tag, "v0.1.0")

    def test_non_releasable_commits_skip_stable_and_patch_nightly(self) -> None:
        with TempGitRepo() as repo:
            repo.commit("feat: initial")
            repo.tag("v0.1.0")
            repo.commit("chore(ci): tidy workflow")
            repo.commit("docs: update design")
            repo.commit("refactor: split helpers")
            repo.commit("non conventional message")

            stable = resolve_version.resolve_version(repo.path, "stable")
            self.assertFalse(stable.should_release)

            nightly = resolve_version.resolve_version(repo.path, "nightly")
            self.assertTrue(nightly.should_release)
            self.assertEqual(nightly.version, "0.1.1-nightly.4")
            self.assertTrue(nightly.prerelease)

    def test_coalesces_pre_1_0_features_and_fixes_into_single_patch(self) -> None:
        with TempGitRepo() as repo:
            repo.commit("feat: initial")
            repo.tag("v0.1.0")
            repo.commit("chore: maintenance")
            repo.commit("fix(cli): handle empty input")
            repo.commit("feat(tray): add menu item")
            repo.commit("perf(core): reduce copies")
            # Nightly tags must be ignored when finding latest stable.
            repo.tag("v0.9.0-nightly.99")

            stable = resolve_version.resolve_version(repo.path, "stable")
            self.assertTrue(stable.should_release)
            self.assertEqual(stable.version, "0.1.1")
            self.assertEqual(stable.tag, "v0.1.1")
            self.assertEqual(stable.latest_stable_tag, "v0.1.0")

            nightly = resolve_version.resolve_version(repo.path, "nightly")
            self.assertEqual(nightly.version, "0.1.1-nightly.4")

    def test_pre_1_0_breaking_bumps_minor(self) -> None:
        with TempGitRepo() as repo:
            repo.commit("feat: initial")
            repo.tag("v0.1.0")
            repo.commit("feat(cli)!: drop legacy flag")
            repo.commit("fix: small follow-up")

            stable = resolve_version.resolve_version(repo.path, "stable")
            self.assertEqual(stable.version, "0.2.0")

            nightly = resolve_version.resolve_version(repo.path, "nightly")
            self.assertEqual(nightly.version, "0.2.0-nightly.2")

    def test_breaking_change_footer_detected(self) -> None:
        with TempGitRepo() as repo:
            repo.commit("feat: initial")
            repo.tag("v0.1.0")
            repo.commit("fix: change schema\n\nBREAKING CHANGE: renamed field")

            self.assertEqual(
                resolve_version.resolve_version(repo.path, "stable").version,
                "0.2.0",
            )

        with TempGitRepo() as repo:
            repo.commit("feat: initial")
            repo.tag("v0.1.0")
            repo.commit("refactor: tighten API\n\nBREAKING-CHANGE: removed method")

            self.assertEqual(
                resolve_version.resolve_version(repo.path, "stable").version,
                "0.2.0",
            )

    def test_post_1_0_semver_rules(self) -> None:
        with TempGitRepo() as repo:
            repo.commit("feat: release 1.2.3")
            repo.tag("v1.2.3")
            repo.commit("fix: patch bug")
            self.assertEqual(
                resolve_version.resolve_version(repo.path, "stable").version,
                "1.2.4",
            )

            repo.commit("feat: add subcommand")
            self.assertEqual(
                resolve_version.resolve_version(repo.path, "stable").version,
                "1.3.0",
            )
            self.assertEqual(
                resolve_version.resolve_version(repo.path, "nightly").version,
                "1.3.0-nightly.2",
            )

            repo.commit("feat!: redesign config")
            self.assertEqual(
                resolve_version.resolve_version(repo.path, "stable").version,
                "2.0.0",
            )

    def test_detects_existing_tag_same_and_different_commit(self) -> None:
        with TempGitRepo() as repo:
            repo.commit("feat: initial")
            repo.tag("v0.1.0")
            repo.commit("fix: one")
            repo.tag("v0.1.1-nightly.1")

            res = resolve_version.resolve_version(repo.path, "nightly")
            self.assertTrue(res.should_release)
            self.assertTrue(res.tag_exists)

        with TempGitRepo() as repo:
            repo.commit("feat: initial")
            repo.tag("v0.1.0")
            repo.commit("fix: one")
            repo.tag("v0.1.1-nightly.2")
            repo.commit("fix: two")

            with self.assertRaises(ValueError):
                resolve_version.resolve_version(repo.path, "nightly")


class PatchCargoVersionTests(unittest.TestCase):
    def test_patches_only_workspace_package_version_preserving_crlf(self) -> None:
        src = (
            "[workspace]\r\n"
            "members = [\"crates/a\"]\r\n"
            "\r\n"
            "[workspace.package]\r\n"
            'version = "0.1.0" # keep comment\r\n'
            'edition = "2024"\r\n'
            "\r\n"
            "[workspace.dependencies]\r\n"
            'serde = { version = "1.0", features = ["derive"] }\r\n'
            'version = "9.9.9"\r\n'
        )
        patched = patch_cargo_version.patch_cargo_toml_text(src, "0.2.0-nightly.4")
        self.assertIn('version = "0.2.0-nightly.4" # keep comment\r\n', patched)
        self.assertIn('serde = { version = "1.0", features = ["derive"] }\r\n', patched)
        self.assertIn('version = "9.9.9"\r\n', patched)

    def test_rejects_invalid_version_or_missing_section(self) -> None:
        src = '[package]\nname = "demo"\nversion = "0.1.0"\n'
        with self.assertRaises(ValueError):
            patch_cargo_version.patch_cargo_toml_text(src, "0.2.0")

        valid_src = '[workspace.package]\nversion = "0.1.0"\n'
        with self.assertRaises(ValueError):
            patch_cargo_version.patch_cargo_toml_text(valid_src, "v0.2.0")
        with self.assertRaises(ValueError):
            patch_cargo_version.patch_cargo_toml_text(valid_src, "not-a-version")

    def test_patches_file_on_disk_preserving_crlf(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            cargo_toml = Path(tmpdir) / "Cargo.toml"
            original = '[workspace.package]\r\nversion = "0.1.0"\r\n'
            with cargo_toml.open("w", encoding="utf-8", newline="") as fh:
                fh.write(original)

            patch_cargo_version.patch_cargo_toml(cargo_toml, "0.1.1-nightly.3")

            with cargo_toml.open("r", encoding="utf-8", newline="") as fh:
                self.assertEqual(
                    fh.read(),
                    '[workspace.package]\r\nversion = "0.1.1-nightly.3"\r\n',
                )


if __name__ == "__main__":
    unittest.main()
