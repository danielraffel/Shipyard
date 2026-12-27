#!/usr/bin/env python3
from __future__ import annotations

import json
import sys
import unittest
from datetime import datetime, timezone
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import release_priority_gate as gate  # noqa: E402

NOW = datetime(2026, 12, 16, 5, 0, 0, tzinfo=timezone.utc).timestamp()


POOL = [frozenset({"self-hosted", "local-mac"})]
MAC = ["self-hosted", "local-mac"]


def iso(age_s: float) -> str:
    return datetime.fromtimestamp(NOW - age_s, tz=timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def job(status="queued", labels=MAC, queued_age=60, attempt=1, attempt_age=None):
    created = iso(attempt_age if attempt_age is not None else queued_age)
    return {
        "status": status, "labels": labels, "run_attempt": attempt,
        "created_at": created, "started_at": iso(queued_age),
    }


class Clock:
    def __init__(self) -> None:
        self.t = NOW

    def __call__(self) -> float:
        return self.t

    def sleep(self, s: float) -> None:
        self.t += s


class FakeApi:
    """Release runs and their jobs; each read costs `latency` seconds."""

    def __init__(self, clock: Clock, runs=None, latency=0.0, on_poll=None) -> None:
        self.clock = clock
        self.runs = runs if runs is not None else {}
        self.latency = latency
        self.calls: list[tuple[str, float]] = []
        self.on_poll = on_poll

    def __call__(self, path: str, timeout: float) -> dict:
        self.calls.append((path, timeout))
        self.clock.t += self.latency
        if "/runs?head_sha=" in path:
            sha = path.split("head_sha=")[1].split("&")[0]
            if self.on_poll:
                self.on_poll()
            return {"workflow_runs": [
                {"id": rid, "status": r["status"]}
                for rid, r in self.runs.items() if r.get("sha") == sha
            ]}
        if "/runs?status=" in path:
            status = path.split("status=")[1].split("&")[0]
            if status == "queued" and self.on_poll:
                self.on_poll()
            return {"workflow_runs": [
                {"id": rid, "run_attempt": r.get("attempt", 1)}
                for rid, r in self.runs.items() if r["status"] == status
            ]}
        rid = int(path.split("/runs/")[1].split("/")[0])
        return {"jobs": self.runs[rid]["jobs"]}


class GateTests(unittest.TestCase):
    def wait(self, api_runs=None, max_wait=1200, interval=30, latency=0.0, on_poll=None, fetch=None, sha=""):
        clock = Clock()
        api = FakeApi(clock, api_runs, latency, on_poll)
        logs: list[str] = []
        result = gate.wait_for_release(
            fetch or api, POOL, release_sha=sha, max_wait=max_wait, interval=interval,
            clock=clock, wall=clock, sleep=clock.sleep, log=logs.append,
        )
        return result, clock.t - NOW, logs, api

    def test_no_release_run_passes_immediately(self) -> None:
        result, waited, _, _ = self.wait({})
        self.assertEqual((result, waited), ("clear", 0))

    def test_waits_until_release_mac_job_starts(self) -> None:
        runs = {7: {"status": "queued", "jobs": [job()]}}
        polls = {"n": 0}

        def on_poll():
            polls["n"] += 1
            if polls["n"] > 3:
                runs[7]["jobs"] = [job(status="in_progress")]

        result, waited, logs, _ = self.wait(runs, on_poll=on_poll)
        self.assertEqual(result, "clear")
        self.assertEqual(waited, 90)
        self.assertIn("7", logs[0])

    def test_hosted_only_release_stage_does_not_hold_the_macs(self) -> None:
        runs = {8: {"status": "in_progress", "jobs": [
            job(status="in_progress", labels=["ubuntu-latest"]),
            job(status="queued", labels=["ubuntu-24.04-arm"]),
        ]}}
        result, waited, _, _ = self.wait(runs)
        self.assertEqual((result, waited), ("clear", 0))

    def test_running_mac_job_is_not_demand(self) -> None:
        runs = {8: {"status": "in_progress", "jobs": [job(status="in_progress")]}}
        self.assertEqual(self.wait(runs)[:2], ("clear", 0))

    def test_newly_queued_signing_job_in_an_old_release_holds(self) -> None:
        # The attempt is 5 hours old; the signing job queued a minute ago.
        runs = {9: {"status": "in_progress", "jobs": [
            job(queued_age=60, attempt_age=5 * 3600)]}}
        result, waited, _, _ = self.wait(runs, max_wait=100)
        self.assertEqual(result, "timeout")
        self.assertLessEqual(waited, 100)

    def test_mac_job_queued_past_the_cutoff_is_ignored(self) -> None:
        runs = {10: {"status": "queued", "jobs": [
            job(queued_age=gate.MAX_JOB_QUEUE_SECONDS + 60)]}}
        self.assertEqual(self.wait(runs)[:2], ("clear", 0))

    def test_only_the_current_attempt_counts(self) -> None:
        runs = {11: {"status": "queued", "attempt": 3, "jobs": [job(attempt=2)]}}
        self.assertEqual(self.wait(runs)[:2], ("clear", 0))

    def test_unrelated_self_hosted_labels_do_not_hold(self) -> None:
        runs = {12: {"status": "queued", "jobs": [
            job(labels=["self-hosted", "linux-gpu"])]}}
        self.assertEqual(self.wait(runs)[:2], ("clear", 0))

    def test_wait_is_bounded(self) -> None:
        runs = {13: {"status": "queued", "jobs": [job()]}}
        result, waited, _, _ = self.wait(runs, max_wait=1200)
        self.assertEqual(result, "timeout")
        self.assertLessEqual(waited, 1200)
        self.assertGreater(waited, 1100)

    def test_slow_reads_count_against_the_budget(self) -> None:
        runs = {14: {"status": "queued", "jobs": [job()]}}
        result, waited, _, api = self.wait(runs, max_wait=1200, interval=30, latency=15)
        self.assertEqual(result, "timeout")
        self.assertLessEqual(waited, 1200)
        # No request started after the deadline, and none outlives it.
        for _, timeout in api.calls:
            self.assertGreater(timeout, 0)
            self.assertLessEqual(timeout, gate.REQUEST_TIMEOUT)

    def test_request_timeout_is_capped_by_the_remaining_budget(self) -> None:
        runs = {15: {"status": "queued", "jobs": [job()]}}
        _, _, _, api = self.wait(runs, max_wait=25, interval=10, latency=4)
        self.assertTrue(any(t < gate.REQUEST_TIMEOUT for _, t in api.calls))

    def test_sleep_ending_at_the_deadline_starts_no_new_poll(self) -> None:
        runs = {16: {"status": "queued", "jobs": [job()]}}
        result, waited, _, api = self.wait(runs, max_wait=60, interval=30)
        self.assertEqual(result, "timeout")
        self.assertEqual(waited, 60)
        self.assertEqual(len([c for c in api.calls if "status=queued" in c[0]]), 2)

    # The merge of the version pull request: its Release run comes later.

    def test_version_merge_waits_for_its_release_to_appear_and_start_its_mac_job(self) -> None:
        runs: dict = {4: {"sha": "old", "status": "completed", "jobs": []}}
        polls = {"n": 0}

        def on_poll():
            polls["n"] += 1
            if polls["n"] == 2:
                runs[5] = {"sha": "new", "status": "queued", "jobs": [
                    job(status="completed", labels=["ubuntu-latest"]),
                    {**job(status="completed"), "conclusion": "skipped"}, job()]}
            if polls["n"] == 4:
                runs[5]["jobs"][-1] = job(status="in_progress")

        result, waited, logs, _ = self.wait(runs, on_poll=on_poll, sha="new")
        self.assertEqual((result, waited), ("clear", 90))
        self.assertIn("does not exist yet", logs[0])
        self.assertIn("run 5 has not started", logs[1])

    def test_version_merge_runs_anyway_when_its_release_never_starts(self) -> None:
        for runs in ({}, {5: {"sha": "new", "status": "queued", "jobs": [job()]}}):
            result, waited, _, _ = self.wait(runs, max_wait=600, sha="new")
            self.assertEqual((result, waited), ("timeout", 600))

    def test_version_merge_does_not_wait_for_an_ended_release(self) -> None:
        runs = {5: {"sha": "new", "status": "completed", "jobs": [
            job(status="completed", labels=["ubuntu-latest"])]}}
        self.assertEqual(self.wait(runs, sha="new")[:2], ("clear", 0))

    def test_version_merge_has_ten_minutes_and_a_pull_request_twenty(self) -> None:
        pool = json.dumps({"include": [{"runs_on_json": '["self-hosted"]'}]})
        for sha, limit in (("new", 600), ("", 1200)):
            env = {"GITHUB_REPOSITORY": "o/r", "GH_TOKEN": "x", "RELEASE_SHA": sha}
            with mock.patch.dict("os.environ", env), \
                    mock.patch.object(gate, "wait_for_release", return_value="clear") as wait:
                self.assertEqual(gate.main(["--pool-matrix-json", pool]), 0)
            self.assertEqual(wait.call_args.kwargs["max_wait"], limit)
            self.assertEqual(wait.call_args.kwargs["release_sha"], sha)

    def test_api_error_fails_open(self) -> None:
        def boom(path, timeout):
            raise OSError("rate limited")

        result, waited, logs, _ = self.wait(fetch=boom)
        self.assertEqual((result, waited), ("error", 0))
        self.assertIn("proceeding", logs[0])

    def test_malformed_replies_fail_open(self) -> None:
        for reply in ({}, {"workflow_runs": [{"no_id": 1}]}, {"workflow_runs": None}):
            with self.subTest(reply=reply):
                result, _, _, _ = self.wait(fetch=lambda path, timeout, r=reply: r)
                self.assertEqual(result, "error")

        def bad_job(path, timeout):
            if "/runs?" in path:
                return {"workflow_runs": [{"id": 1, "run_attempt": 1}]}
            return {"jobs": [{"status": "queued", "labels": MAC, "created_at": "not a time"}]}

        self.assertEqual(self.wait(fetch=bad_job)[0], "error")

    def test_only_self_hosted_rows_are_pool_rows(self) -> None:
        local = json.dumps({"include": [{"runs_on_json": '["self-hosted", "local-mac"]'}]})
        hosted = json.dumps({"include": [{"runs_on_json": '"macos-latest"'}]})
        self.assertEqual(gate.pool_label_sets(local), POOL)
        for bad in (hosted, "", "not json", '{"include": [{"runs_on_json": 5}]}', "[]", "null"):
            with self.subTest(matrix=bad):
                self.assertEqual(gate.pool_label_sets(bad), [])

    def test_main_never_fails(self) -> None:
        self.assertEqual(gate.main(["--pool-matrix-json", "garbage"]), 0)
        self.assertEqual(gate.main(["--pool-matrix-json", json.dumps(
            {"include": [{"runs_on_json": '["self-hosted"]'}]})]), 0)


class WorkflowWiringTests(unittest.TestCase):
    """The gate only works if it is a separate, hosted, advisory job that only
    the shared-pool test job needs."""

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

    def test_only_a_push_waits_for_the_release_of_its_own_commit(self) -> None:
        env = self.ci["release-priority"]["steps"][-1]["env"]
        self.assertEqual(env["RELEASE_SHA"], "${{ github.event_name == 'push' && github.sha || '' }}")
        resolve = [s for s in self.ci["resolve-runners"]["steps"] if s.get("id") == "resolve"][0]
        self.assertEqual(resolve["env"]["HEAD_COMMIT_MESSAGE"], "${{ github.event.head_commit.message }}")

    def test_gate_failure_cannot_skip_or_fail_the_run(self) -> None:
        self.assertIs(self.ci["release-priority"]["continue-on-error"], True)
        condition = self.ci["test-release-pool"]["if"]
        self.assertIn("!cancelled()", condition)
        self.assertNotIn("release-priority.result", condition)

    def test_pool_job_waits_for_the_gate_and_the_other_job_does_not(self) -> None:
        self.assertIn("release-priority", self.ci["test-release-pool"]["needs"])
        self.assertEqual(self.ci["test"]["needs"], "resolve-runners")

    def test_both_test_jobs_keep_the_required_check_name(self) -> None:
        self.assertEqual(self.ci["test"]["name"], "Test ${{ matrix.name }}")
        self.assertEqual(self.ci["test-release-pool"]["name"], "Test ${{ matrix.name }}")

    def test_the_two_test_jobs_run_disjoint_matrices(self) -> None:
        self.assertIn("other_matrix_json", self.ci["test"]["strategy"]["matrix"])
        self.assertIn(
            "release_pool_matrix_json", self.ci["test-release-pool"]["strategy"]["matrix"]
        )
        self.assertIn("has_other_rows", self.ci["test"]["if"])
        self.assertIn("has_release_pool_rows", self.ci["test-release-pool"]["if"])
        self.assertIn("has_release_pool_rows", self.ci["release-priority"]["if"])

    def test_gate_is_never_a_step_inside_a_test_job(self) -> None:
        # A step runs after the runner is assigned, so waiting there
        # would hold the Mac and prioritise nothing.
        for name in ("test", "test-release-pool"):
            for step in self.ci[name]["steps"]:
                self.assertNotIn("release_priority_gate", json.dumps(step))
        action = (ROOT / ".github/actions/ci-test/action.yml").read_text(encoding="utf-8")
        self.assertNotIn("release_priority_gate", action)

    def test_both_test_jobs_run_the_same_steps(self) -> None:
        for name in ("test", "test-release-pool"):
            uses = [s.get("uses") for s in self.ci[name]["steps"]]
            self.assertEqual(uses, ["actions/checkout@v5", "./.github/actions/ci-test"])

    def test_release_workflow_does_not_wait_on_the_gate(self) -> None:
        text = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        self.assertNotIn("release_priority_gate", text)


if __name__ == "__main__":
    unittest.main()
