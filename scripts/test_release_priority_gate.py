#!/usr/bin/env python3
from __future__ import annotations

import json
import sys
import unittest
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import release_priority_gate as gate  # noqa: E402

NOW = datetime(2026, 12, 16, 5, 0, 0, tzinfo=timezone.utc).timestamp()


def run(run_id: int, age_s: float) -> dict:
    created = datetime.fromtimestamp(NOW - age_s, tz=timezone.utc)
    return {"id": run_id, "created_at": created.strftime("%Y-%m-%dT%H:%M:%SZ")}


class Clock:
    def __init__(self) -> None:
        self.t = NOW

    def __call__(self) -> float:
        return self.t

    def sleep(self, s: float) -> None:
        self.t += s


class GateTests(unittest.TestCase):
    def wait(self, fetch, max_wait=1200, interval=30):
        clock = Clock()
        logs: list[str] = []
        result = gate.wait_for_release(
            fetch, max_wait=max_wait, interval=interval,
            clock=clock, sleep=clock.sleep, log=logs.append,
        )
        return result, clock.t - NOW, logs

    def test_no_release_run_passes_immediately(self) -> None:
        result, waited, _ = self.wait(lambda status: [])
        self.assertEqual((result, waited), ("clear", 0))

    def test_waits_until_release_leaves_the_queue(self) -> None:
        polls = {"n": 0}

        def fetch(status):
            if status != "queued":
                return []
            polls["n"] += 1
            return [run(7, 600)] if polls["n"] <= 3 else []

        result, waited, logs = self.wait(fetch)
        self.assertEqual(result, "clear")
        self.assertEqual(waited, 90)
        self.assertIn("7", logs[0])

    def test_in_progress_release_also_holds_the_gate(self) -> None:
        result, waited, _ = self.wait(
            lambda status: [run(8, 60)] if status == "in_progress" else [],
            max_wait=100,
        )
        self.assertEqual(result, "timeout")
        self.assertLessEqual(waited, 100)

    def test_wait_is_bounded(self) -> None:
        result, waited, _ = self.wait(lambda status: [run(9, 60)], max_wait=1200)
        self.assertEqual(result, "timeout")
        self.assertLessEqual(waited, 1200)
        self.assertGreater(waited, 1100)

    def test_stuck_old_release_is_ignored(self) -> None:
        result, waited, _ = self.wait(
            lambda status: [run(10, gate.MAX_RUN_AGE_SECONDS + 60)]
        )
        self.assertEqual((result, waited), ("clear", 0))

    def test_api_error_fails_open(self) -> None:
        def boom(status):
            raise OSError("rate limited")

        result, waited, logs = self.wait(boom)
        self.assertEqual((result, waited), ("error", 0))
        self.assertIn("proceeding", logs[0])

    def test_only_self_hosted_matrices_are_gated(self) -> None:
        local = json.dumps(
            {"include": [{"runs_on_json": '["self-hosted", "local-mac"]'}]}
        )
        hosted = json.dumps({"include": [{"runs_on_json": '"macos-latest"'}]})
        self.assertTrue(gate.needs_local_mac(local))
        self.assertFalse(gate.needs_local_mac(hosted))
        self.assertFalse(gate.needs_local_mac(""))
        self.assertFalse(gate.needs_local_mac("not json"))


class WorkflowWiringTests(unittest.TestCase):
    """The gate only works if it is a separate, hosted job that `test` needs."""

    def setUp(self) -> None:
        import yaml

        self.ci = yaml.safe_load(
            (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        )["jobs"]

    def test_gate_runs_on_a_hosted_runner_not_a_mac(self) -> None:
        job = self.ci["release-priority"]
        self.assertEqual(job["runs-on"], "ubuntu-latest")
        self.assertLessEqual(job["timeout-minutes"], 25)
        self.assertEqual(job["permissions"].get("actions"), "read")

    def test_test_job_waits_for_the_gate_before_requesting_a_runner(self) -> None:
        needs = self.ci["test"]["needs"]
        self.assertIn("release-priority", needs)
        self.assertIn("resolve-runners", needs)

    def test_gate_is_never_a_step_inside_the_test_job(self) -> None:
        # A step runs after the runner is assigned, so waiting there
        # would hold the Mac and prioritise nothing.
        for step in self.ci["test"]["steps"]:
            self.assertNotIn("release_priority_gate", json.dumps(step))

    def test_release_workflow_does_not_wait_on_the_gate(self) -> None:
        text = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        self.assertNotIn("release_priority_gate", text)


if __name__ == "__main__":
    unittest.main()
