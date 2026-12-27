#!/usr/bin/env python3
"""The versioning gates' base: where HEAD left its base branch.

Reproduces the false failure seen on danielraffel/Shipyard#795 and #799:
a branch cut before a version-at-land commit, checked by a dispatched run
against `origin/main`, reads main's version bump as its own edit.
"""
from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import resolve_diff_base

SCRIPTS = Path(__file__).resolve().parent
GIT_ENV = {
    "GIT_AUTHOR_NAME": "t",
    "GIT_AUTHOR_EMAIL": "t@example.com",
    "GIT_COMMITTER_NAME": "t",
    "GIT_COMMITTER_EMAIL": "t@example.com",
    "GIT_CONFIG_GLOBAL": os.devnull,
    "GIT_CONFIG_NOSYSTEM": "1",
}


def git(cwd: Path, *args: str) -> str:
    return subprocess.run(
        ["git", *args],
        cwd=cwd,
        check=True,
        capture_output=True,
        text=True,
        env={**os.environ, **GIT_ENV},
    ).stdout.strip()


def write(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


class DispatchedRunBaseTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="resolve-diff-base-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        upstream = self.tmp / "upstream"
        upstream.mkdir()
        git(upstream, "init", "-q", "-b", "main")
        write(upstream / "Cargo.toml", '[package]\nname = "shipyard"\nversion = "0.1.0"\n')
        write(upstream / "scripts" / "versioning.json",
              (SCRIPTS / "versioning.json").read_text(encoding="utf-8"))
        git(upstream, "add", ".")
        git(upstream, "commit", "-q", "-m", "base")
        self.cut = git(upstream, "rev-parse", "HEAD")
        self.work = self.tmp / "work"
        git(self.tmp, "clone", "-q", str(upstream), str(self.work))
        git(self.work, "checkout", "-q", "-b", "feat/docs")
        write(self.work / "docs" / "note.md", "a docs-only change\n")
        git(self.work, "add", ".")
        git(self.work, "commit", "-q", "-m", "docs: a note")
        # Main lands a version after the branch was cut.
        write(upstream / "Cargo.toml", '[package]\nname = "shipyard"\nversion = "0.2.0"\n')
        git(upstream, "commit", "-q", "-am", "chore: assign versions at land")
        git(self.work, "fetch", "-q", "origin")

    def version_check(self, base: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(SCRIPTS / "version_bump_check.py"), "--base", base,
             "--config", "scripts/versioning.json", "--mode=report"],
            cwd=self.work,
            capture_output=True,
            text=True,
            env={**os.environ, **GIT_ENV},
        )

    def test_a_dispatched_run_diffs_from_where_the_branch_left_main(self) -> None:
        base = resolve_diff_base.resolve("workflow_dispatch", "", "main", cwd=str(self.work))
        self.assertEqual(base, self.cut)
        result = self.version_check(base)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn("owned by version-at-land", result.stdout + result.stderr)

    def test_origin_main_reads_mains_version_bump_as_the_branchs(self) -> None:
        # The control: the base the workflow used before reports the false
        # failure on this very branch.
        result = self.version_check("origin/main")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("owned by version-at-land", result.stdout + result.stderr)
        self.assertIn("Cargo.toml", result.stdout + result.stderr)

    def test_a_pull_request_run_uses_its_own_base_branch(self) -> None:
        # `release` was cut from main after the branch, at main's version bump.
        git(self.work, "push", "-q", "origin", "origin/main:refs/heads/release")
        git(self.work, "checkout", "-q", "-b", "fix", "origin/main")
        git(self.work, "commit", "-q", "--allow-empty", "-m", "fix")
        git(self.work, "push", "-q", "origin", "HEAD:refs/heads/release")
        git(self.work, "fetch", "-q", "origin")
        fix = git(self.work, "rev-parse", "HEAD")
        main = git(self.work, "rev-parse", "origin/main")
        self.assertEqual(
            resolve_diff_base.resolve("pull_request", "release", "main", cwd=str(self.work)), fix)
        self.assertEqual(
            resolve_diff_base.resolve("pull_request", "main", "main", cwd=str(self.work)), main)

    def test_a_missing_base_branch_is_an_error_not_a_guess(self) -> None:
        with self.assertRaises(SystemExit):
            resolve_diff_base.resolve("workflow_dispatch", "", "no-such-branch",
                                      cwd=str(self.work))

    def test_pre_push_hook_uses_the_merge_base_for_default_gate_diff(self) -> None:
        hook = (SCRIPTS.parent / ".githooks" / "pre-push").read_text(encoding="utf-8")
        self.assertIn('RDB="$ROOT/scripts/resolve_diff_base.py"', hook)
        self.assertIn('BASE="$($PYTHON "$RDB" --event pre_push 2>/dev/null)"', hook)
        self.assertIn('SIZE_BASE="${SHIPYARD_PREPUSH_BASE:-origin/main}"', hook)

        base = resolve_diff_base.resolve("pre_push", "", "main", cwd=str(self.work))
        self.assertEqual(base, self.cut)
        result = self.version_check(base)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


class PullRequestRaceTests(unittest.TestCase):
    """Main moves on between GitHub's merge of the pull request and the run's fetch."""

    CHECKS = {
        "skill": ("skill_sync_check.py", "--config", "scripts/versioning.json"),
        "version": ("version_bump_check.py", "--config", "scripts/versioning.json"),
        "docs": ("doc_sync_check.py", "--map", "scripts/doc_sync_map.json"),
    }

    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="resolve-diff-base-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)

    def run_checks(self, change: dict[str, str], main_change: dict[str, str],
                   base: str | None = None) -> dict[str, subprocess.CompletedProcess[str]]:
        """Each gate's result for a pull request with `change`, while main gains `main_change`."""
        root = Path(tempfile.mkdtemp(dir=self.tmp))
        upstream, work = root / "upstream", root / "work"
        upstream.mkdir()
        git(upstream, "init", "-q", "-b", "main")
        write(upstream / "Cargo.toml", '[package]\nname = "shipyard"\nversion = "0.1.0"\n')
        for name in ("versioning.json", "skill_path_map.json", "doc_sync_map.json"):
            source = SCRIPTS / name
            if source.exists():
                write(upstream / "scripts" / name, source.read_text(encoding="utf-8"))
        for skill in json.loads((SCRIPTS / "skill_path_map.json").read_text(encoding="utf-8"))["skills"]:
            write(upstream / "skills" / skill / "SKILL.md", "skill\n")
        git(upstream, "add", ".")
        git(upstream, "commit", "-q", "-m", "base")
        git(root, "clone", "-q", str(upstream), str(work))
        git(work, "checkout", "-q", "-b", "change")
        for name, text in change.items():
            write(work / name, text)
        git(work, "add", ".")
        git(work, "commit", "-q", "-m", "docs: a change")
        # GitHub merges the head into the main of that moment, then main moves.
        git(work, "checkout", "-q", "--detach", "origin/main")
        git(work, "merge", "-q", "--no-ff", "--no-edit", "change")
        for name, text in main_change.items():
            write(upstream / name, text)
        git(upstream, "add", ".")
        git(upstream, "commit", "-q", "-m", "chore: assign versions at land")
        git(work, "fetch", "-q", "origin")
        base = base or resolve_diff_base.resolve("pull_request", "main", "main", cwd=str(work))
        return {name: subprocess.run(
            [sys.executable, str(SCRIPTS / script), "--base", base, *options, "--mode=report"],
            cwd=work, capture_output=True, text=True, env={**os.environ, **GIT_ENV},
        ) for name, (script, *options) in self.CHECKS.items()}

    BUMP = {"Cargo.toml": '[package]\nname = "shipyard"\nversion = "0.2.0"\n'}

    def test_a_clean_change_passes_after_main_got_a_version(self) -> None:
        for name, result in self.run_checks({"notes.txt": "a note\n"}, self.BUMP).items():
            self.assertEqual(result.returncode, 0, f"{name}: {result.stdout}{result.stderr}")

    def test_the_tip_of_main_reads_its_version_as_the_changes_own(self) -> None:
        # The control: the base this event used before.
        results = self.run_checks({"notes.txt": "a note\n"}, self.BUMP, base="origin/main")
        self.assertIn("[ci] \u2717", results["skill"].stdout)
        self.assertIn("owned by version-at-land", results["version"].stdout + results["version"].stderr)

    def test_a_change_without_its_skill_update_still_fails(self) -> None:
        change = {"src/lib.rs": "pub fn new() {}\n"}
        for main_change in (self.BUMP, {"skills/shipyard/SKILL.md": "updated on main\n"}):
            with self.subTest(sorted(main_change)):
                result = self.run_checks(change, main_change)["skill"]
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn("[shipyard] \u2717", result.stdout)
        # Main's own skill update hid it before.
        self.assertEqual(self.run_checks(
            change, {"skills/shipyard/SKILL.md": "updated on main\n"}, base="origin/main")["skill"].returncode, 0)

    def test_a_change_that_edits_a_version_still_fails(self) -> None:
        result = self.run_checks(
            {"Cargo.toml": '[package]\nname = "shipyard"\nversion = "9.9.9"\n'}, self.BUMP)["version"]
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("owned by version-at-land", result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
