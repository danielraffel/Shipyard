#!/usr/bin/env python3
"""The proof step requires a successful check and a clean drift verdict."""
import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "verify-generated-changelog.sh"


def git(cwd, *args):
    subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True)


class VerifyGeneratedChangelogTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name)
        origin, self.work, self.bin = root / "origin.git", root / "work", root / "bin"
        git(root, "init", "--bare", "-b", "main", str(origin))
        git(root, "clone", str(origin), str(self.work))
        git(self.work, "config", "user.email", "t@example.invalid")
        git(self.work, "config", "user.name", "t")
        (self.work / "CHANGELOG.md").write_text("old\n")
        git(self.work, "add", ".")
        git(self.work, "commit", "-m", "base")
        git(self.work, "push", "origin", "HEAD:main")
        git(self.work, "checkout", "-b", "topic")
        self.bin.mkdir()

    def tearDown(self):
        self.tmp.cleanup()

    def fake_cargo(self, report, status=0):
        cargo = self.bin / "cargo"
        cargo.write_text(f"#!/bin/sh\nprintf '%s' '{report}'\nexit {status}\n")
        cargo.chmod(cargo.stat().st_mode | stat.S_IEXEC)

    def run_step(self):
        env = {**os.environ, "PATH": f"{self.bin}:{os.environ['PATH']}"}
        return subprocess.run(
            ["bash", str(SCRIPT)], cwd=self.work, env=env, capture_output=True, text=True
        )

    def change_changelog(self):
        (self.work / "CHANGELOG.md").write_text("new\n")
        git(self.work, "add", "CHANGELOG.md")
        git(self.work, "commit", "-m", "regenerate")

    def test_a_branch_that_leaves_the_changelog_alone_has_nothing_to_prove(self):
        self.fake_cargo('{"drift": true}')
        result = self.run_step()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("nothing to verify", result.stdout)

    def test_a_changed_changelog_with_a_clean_report_passes(self):
        self.change_changelog()
        self.fake_cargo('{"drift": false}')
        self.assertEqual(self.run_step().returncode, 0)

    def test_a_changed_changelog_with_drift_fails(self):
        self.change_changelog()
        self.fake_cargo('{"drift": true}', status=1)
        result = self.run_step()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('"drift": true', result.stdout)
        self.assertIn("Could not verify", result.stderr)

    def test_a_failed_release_lookup_cannot_pass(self):
        self.change_changelog()
        self.fake_cargo('', status=1)
        result = self.run_step()
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("matches the tag history", result.stdout)

    def test_a_git_diff_failure_fails_instead_of_reading_as_unchanged(self):
        self.fake_cargo('{"drift": false}')
        real_git = subprocess.run(
            ["which", "git"], capture_output=True, text=True, check=True
        ).stdout.strip()
        wrapper = self.bin / "git"
        # Everything works except `git diff`, which fails as a corrupt repo would.
        wrapper.write_text(
            f'#!/bin/sh\nif [ "$1" = diff ]; then echo "fatal: bad revision" >&2; exit 128; fi\n'
            f'exec {real_git} "$@"\n'
        )
        wrapper.chmod(wrapper.stat().st_mode | stat.S_IEXEC)
        result = self.run_step()
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("nothing to verify", result.stdout)

    def test_a_report_without_a_drift_verdict_fails(self):
        self.change_changelog()
        self.fake_cargo('{"in_sync": true}')
        self.assertNotEqual(self.run_step().returncode, 0)


if __name__ == "__main__":
    unittest.main()
