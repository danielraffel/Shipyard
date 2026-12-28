import contextlib
import datetime as dt
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import proof_report as pr  # noqa: E402

MAC = ["self-hosted", "macOS", "ARM64", "acme-build"]
LINUX = ["ubuntu-latest"]
T0 = dt.datetime(2026, 1, 5, 10, 0, tzinfo=dt.timezone.utc)


def at(minute):
    return (T0 + dt.timedelta(minutes=minute)).strftime("%Y-%m-%dT%H:%M:%SZ")


class Report(unittest.TestCase):
    """Every test runs the whole report on answers in GitHub's form."""

    def setUp(self):
        self.runs, self.jobs, self.asked, self.broken, self.total = [], {}, [], (), None

    def run_of(self, sha, *jobs, event="push", status="completed", branch="main"):
        n = len(self.runs) + 1
        if event == "merge_group":
            branch = f"gh-readonly-queue/{branch}/pr-5-{'a' * 40}"
        self.runs.append({"id": n, "event": event, "head_sha": sha, "head_branch": branch, "status": status, "conclusion": None,
                          "path": ".github/workflows/build.yml", "created_at": at(5)})
        self.jobs[n] = [dict(j, id=100 * n + i) for i, j in enumerate(jobs)]
        return n

    def job(self, conclusion="success", minutes=20, labels=MAC, name="proof", start=5, attempt=1):
        return {"name": name, "status": "completed" if conclusion else "in_progress", "conclusion": conclusion, "labels": labels,
                "runner_name": "r", "created_at": at(start), "started_at": at(start), "run_attempt": attempt,
                "completed_at": at(start + minutes) if conclusion else None}

    def fetch(self, path):
        path = path.split("repos/acme/app/")[1]
        self.asked.append(path)
        if any(part in path for part in self.broken):
            raise pr.pm.ReadError(path)
        if path.startswith("actions/workflows/build.yml/runs?event="):
            event = path.split("event=")[1].split("&")[0]
            rows = [r for r in self.runs if r["event"] == event]
            return {"total_count": self.total(path) if self.total else len(rows), "workflow_runs": rows}
        return {"jobs": self.jobs[int(path.split("/")[2])]} if "/jobs?filter=all" in path else self.fail(path)

    def report(self, since=at(0), until=at(120), now=None):
        with tempfile.TemporaryDirectory() as d, contextlib.redirect_stdout(io.StringIO()) as text:
            pr.main(["--repo", "acme/app", "--workflow", "build.yml", "--proof-job", "proof", "--since", since, "--until", until,
                     "--cache", d, "--json-out", f"{d}/out.json"], fetch=self.fetch, now=now or T0 + dt.timedelta(hours=3))
            rep = json.loads(Path(d, "out.json").read_text())
        self.text = text.getvalue()
        return rep

    def counts(self, event="push"):
        p = self.report()["proofs"][event]
        return {k: v for k, v in p.items() if v and k != "proof_job_mac_hours"}

    def test_a_proof_needs_a_long_enough_mac_job(self):
        self.run_of("a", self.job())
        self.run_of("b", self.job(minutes=2))
        self.run_of("c", self.job(labels=LINUX))
        self.run_of("d", self.job("skipped", minutes=0))
        self.run_of("e", self.job(name="lint"))
        self.run_of("f", self.job(labels=["macos-15"]))  # a hosted Mac
        self.assertEqual(self.counts(), {"runs": 6, "runs_without_proof_job": 1, "proof_ran": 1, "passed_without_proof": 3, "no_result": 1})
        self.assertIn("| push | 6 | 1 | 0 | 0 | 1 | 3 | 1 | 0 | 0.4 |", self.text)

    def test_the_proof_job_counts_not_its_run(self):
        self.run_of("a", self.job(), self.job(None, name="lint"), status="in_progress")
        self.run_of("b", self.job(None), status="in_progress")
        self.run_of("c", status="queued")
        self.assertEqual(self.counts(), {"runs": 3, "runs_without_proof_job": 1, "unfinished_runs": 3, "proof_ran": 1, "unfinished_jobs": 1})

    def test_every_proof_job_counts_and_one_listed_twice_counts_once(self):
        self.run_of("a", self.job("failure"), self.job(start=40, attempt=2), self.job(start=40, attempt=3))
        self.assertEqual(self.counts(), {"runs": 1, "proof_ran": 2})

    def test_an_attempt_without_a_proof_job_is_not_counted_and_the_report_says_so(self):
        self.run_of("a", self.job(start=40, attempt=2))  # the first attempt failed at startup and created no job
        self.run_of("b", self.job("failure", minutes=1), status="queued")  # its rerun has no job yet
        self.run_of("c")  # no attempt created one
        self.assertEqual(self.counts(), {"runs": 3, "runs_without_proof_job": 1, "unfinished_runs": 1, "proof_ran": 1,
                                         "no_result": 1})
        self.assertIn("An attempt that created no proof job is not counted.", self.text)

    def test_the_proof_minutes_must_be_a_finite_number_above_zero(self):
        for value in ("0", "-1", "nan", "inf", "x"):
            with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()) as err:
                pr.main(["--repo", "acme/app", "--workflow", "build.yml", "--proof-job", "proof", "--since", at(0), "--until", at(9),
                         f"--proof-minutes={value}"], fetch=self.fetch)
            self.assertIn("--proof-minutes", err.getvalue())
        self.assertEqual(self.asked, [])

    def test_reuse_is_contradicted_only_by_a_red_proof_of_the_same_commit(self):
        self.run_of("a", self.job(labels=LINUX))
        self.run_of("a", self.job("failure"), self.job(start=40, attempt=2), event="merge_group")
        self.run_of("b", self.job(labels=LINUX))
        self.run_of("c", self.job("failure"))
        self.run_of("d", self.job(labels=LINUX))
        self.run_of("d", self.job("failure", minutes=1))  # it failed before it proved anything
        self.assertEqual(self.report()["contradicted_reuse"], ["a"])

    def test_a_queue_entry_for_another_branch_is_left_out(self):
        self.run_of("a", self.job(), event="merge_group")
        self.run_of("b", self.job(), event="merge_group", branch="release/1.0")
        self.assertEqual(self.counts("merge_group"), {"runs": 1, "proof_ran": 1})
        self.assertTrue(any("event=push" in x and "&branch=main" in x for x in self.asked))
        self.assertFalse(any("event=pull_request" in x and "&branch=" in x for x in self.asked))

    def test_unread_jobs_are_named_and_never_a_result(self):
        self.run_of("a", self.job())
        n = self.run_of("b", self.job())
        self.broken = (f"runs/{n}/jobs",)
        self.assertEqual(self.counts(), {"runs": 2, "proof_ran": 1, "unread_runs": 1})
        rep = self.report()
        self.assertEqual((rep["partial_reasons"], rep["contradicted_reuse"]), (["1 of 2 runs' jobs not read in full"], None))
        self.assertIn("PARTIAL", self.text)

    def test_an_unread_listing_leaves_no_figure_behind(self):
        for event in pr.EVENTS:
            self.broken = (f"event={event}&",)
            rep = self.report()
            self.assertEqual((rep["partial"], rep["proofs"][event], rep["contradicted_reuse"]), (True, None, None))
            self.assertIn(f"| {event} | not read |", self.text)
            self.assertIn("same commit: not read.", self.text)

    def test_a_listing_over_the_search_limit_is_split(self):
        whole = f"{at(0)}..{at(120)}"
        self.total = lambda path: 1500 if whole in path else 0
        self.assertFalse(self.report()["partial"])
        push = [x for x in self.asked if "event=push" in x]
        self.assertEqual(len(push), 3)
        self.assertTrue(all("actions/workflows/build.yml/runs" in x and "branch=main" in x for x in push))

    def test_a_time_with_an_offset_is_read_as_utc(self):
        self.report(since="2026-01-05T12:00+02:00", until="2026-01-05T14:00+02:00")
        self.assertIn(f"created={at(0)}..{at(120)}", self.asked[0])

    def test_a_window_that_has_not_ended_is_partial(self):
        self.assertEqual(self.report(now=T0)["partial_reasons"], ["the window has not ended"])


if __name__ == "__main__":
    unittest.main()
