#!/usr/bin/env python3
"""The pre-push hook's claim-fence line: a refusal stops the push, anything
else the fence cannot answer lets it through with a note."""
from __future__ import annotations

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

from test_prepush_rust_gates import HOOK, ROOT, provision

REFS = "refs/heads/fix 1111 refs/heads/fix 2222\n"
URL = "git@github.com:Generous-Corp/vellum.git"


def run_with_fence(root: Path, status: int, owner: str = "", fence_on: str = "on") -> tuple[subprocess.CompletedProcess[str], str]:
    env = os.environ.copy()
    env.pop("RUSTUP_AUTO_INSTALL", None)
    env.update(provision(root))
    env["SHIPYARD_PREPUSH_BASE"] = "HEAD"
    env["SHIPYARD_ENFORCE_PREPUSH"] = "0"
    env["SHIPYARD_CLAIM_FENCE"] = fence_on
    env["SHIPYARD_CLAIM_OWNER"] = owner
    seen = root / "fence-call.txt"
    fence = Path(env["PATH"].split(os.pathsep)[0]) / "shipyard"
    fence.write_text(
        "#!/bin/sh\n"
        f'printf \'%s\\n\' "$*" > "{seen}"\n'
        f'cat >> "{seen}"\n'
        '[ "$1 $2" = "claim check-push" ] || exit 99\n'
        f"echo 'claim-fence: stub' >&2\nexit {status}\n",
        encoding="utf-8",
    )
    fence.chmod(0o755)
    proc = subprocess.run(
        ["bash", str(HOOK), "origin", URL],
        cwd=ROOT, env=env, text=True, capture_output=True, input=REFS, timeout=120,
    )
    return proc, seen.read_text(encoding="utf-8") if seen.exists() else ""


class PrePushClaimFenceTests(unittest.TestCase):
    def test_a_refusal_stops_the_push_before_the_gates(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            proc, seen = run_with_fence(Path(td), 1)
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertIn("claim-fence: stub", proc.stderr)
        self.assertNotIn("gates clean", proc.stderr)
        self.assertEqual(seen, f"claim check-push origin {URL}\n{REFS}")

    def test_an_allowed_push_runs_the_gates(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            proc, _ = run_with_fence(Path(td), 0)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("gates clean", proc.stderr)

    def test_a_shipyard_without_the_command_fails_open_loudly(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            proc, _ = run_with_fence(Path(td), 2)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("claim check-push could not run; pushing without the check", proc.stderr)


    def test_a_repair_lane_fails_closed_when_check_push_cannot_run(self) -> None:
        for owner in ("repair-lane/repair", "Drain-Operator/operator"):
            for fence_on in ("on", ""):
                with self.subTest(owner=owner, fence=fence_on), tempfile.TemporaryDirectory() as td:
                    proc, _ = run_with_fence(Path(td), 2, owner=owner, fence_on=fence_on)
                self.assertEqual(proc.returncode, 1, proc.stderr)
                self.assertIn("a repair lane does not push without the hold-label check", proc.stderr)
                self.assertNotIn("gates clean", proc.stderr)
        # Any other owner keeps the fail-open behaviour.
        with tempfile.TemporaryDirectory() as td:
            proc, _ = run_with_fence(Path(td), 2, owner="team-lead", fence_on="")
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_a_repair_lane_without_shipyard_is_refused(self) -> None:
        for owner, refused in (("repair-lane/repair-2", True), ("team-lead", False)):
            with self.subTest(owner=owner), tempfile.TemporaryDirectory() as td:
                env = os.environ.copy()
                env.pop("RUSTUP_AUTO_INSTALL", None)
                env.update(provision(Path(td)))
                env["SHIPYARD_PREPUSH_BASE"] = "HEAD"
                env["SHIPYARD_ENFORCE_PREPUSH"] = "0"
                env["SHIPYARD_CLAIM_FENCE"] = ""
                env["SHIPYARD_CLAIM_OWNER"] = owner
                proc = subprocess.run(
                    ["bash", str(HOOK), "origin", URL],
                    cwd=ROOT, env=env, text=True, capture_output=True, input=REFS, timeout=120,
                )
                self.assertEqual(proc.returncode, 1 if refused else 0, proc.stderr)
                self.assertEqual(
                    "shipyard is not on PATH; a repair lane does not push" in proc.stderr, refused,
                    proc.stderr,
                )

    def test_a_missing_shipyard_is_named_only_when_the_fence_is_on(self) -> None:
        for fence, named in (("on", True), ("", False)):
            with self.subTest(fence=fence), tempfile.TemporaryDirectory() as td:
                env = os.environ.copy()
                env.pop("RUSTUP_AUTO_INSTALL", None)
                env.update(provision(Path(td)))
                env["SHIPYARD_PREPUSH_BASE"] = "HEAD"
                env["SHIPYARD_ENFORCE_PREPUSH"] = "0"
                env["SHIPYARD_CLAIM_FENCE"] = fence
                env.pop("SHIPYARD_CLAIM_OWNER", None)
                proc = subprocess.run(
                    ["bash", str(HOOK), "origin", URL],
                    cwd=ROOT, env=env, text=True, capture_output=True, input=REFS, timeout=120,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(
                    "shipyard is not on PATH; pushing without the check" in proc.stderr, named,
                    proc.stderr,
                )


if __name__ == "__main__":
    unittest.main()
