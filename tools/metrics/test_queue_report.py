import contextlib
import copy
import datetime as dt
import io
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import queue_report as pr  # noqa: E402

WF = ".github/workflows/build.yml"
MAC = ["self-hosted", "macOS", "ARM64", "acme-build"]
T0 = dt.datetime(2026, 1, 5, 10, 0, tzinfo=dt.timezone.utc)


def sha(n):
    return f"{n:040x}"


def at(minute):
    return (T0 + dt.timedelta(minutes=minute)).strftime("%Y-%m-%dT%H:%M:%SZ")


LINT = ".github/workflows/lint.yml"


class World:
    """Runs, jobs and pull requests of one window, in the form `collect` returns."""

    def __init__(self):
        self.d = {"since": at(0), "runs": [],
                  "landed": {sha(10), sha(20)}, "attempts": {}, "pulls": {}, "partial": [], "reads": 0}

    def job(self, name="proof", conclusion="success", start=0, minutes=20, labels=MAC, step="", steps=None):
        return {"id": 1, "name": name, "status": "completed" if conclusion else "in_progress", "conclusion": conclusion,
                "labels": labels, "runner_name": "r", "created_at": at(start), "started_at": at(start),
                "completed_at": at(start + minutes) if conclusion else None,
                "steps": steps if steps is not None else [{"name": step, "conclusion": "failure"}] if step else []}

    def run(self, head, conclusion="success", minutes=20, labels=MAC, step="", job="proof", path=WF, branch="",
            status="completed", start=0, tries=None):
        """`tries` are the attempts before the last one and the last one's jobs: [(conclusion, jobs), ..., jobs]."""
        i = 1 + len(self.d["runs"])
        self.d["runs"].append({"id": i, "event": "merge_group", "head_sha": sha(head), "head_branch": branch, "path": path,
                                      "conclusion": conclusion, "status": status, "created_at": at(start), "run_attempt": 1})
        *before, last = tries or [[self.job(job, conclusion, start, minutes, labels, step)]]
        self.d["attempts"][i] = [{"conclusion": c, "jobs": jobs, "ended": max((j["completed_at"] or "" for j in jobs), default=at(start))}
                                 for c, jobs in [*before, (conclusion, last)]]
        return i

    def side(self, number, head, base, conclusion="success", **kw):
        """A run of another workflow on a queue entry."""
        return self.run(head, conclusion, path=LINT, job="lint", branch=f"gh-readonly-queue/main/pr-{number}-{sha(base)}", **kw)

    def group(self, number, head, base, conclusion="success", checks=None, landed=False, start=0, revision="a", merged=60, **kw):
        i = self.run(head, conclusion, branch=f"gh-readonly-queue/main/pr-{number}-{sha(base)}", start=start, **kw)
        self.d["pulls"][sha(head)] = {"head": f"h{number}{revision}", "merged": at(start + merged), "approved": [at(start)],
                                      "admitted": at(start), "checks": {} if checks is None else checks}
        if landed:
            self.d["landed"].add(sha(head))
        return i

    def report(self, **kw):
        return pr.compute(self.d, "build.yml", "proof", **kw)

    def culprits(self):
        return [(c["pr"], c["failed_entries"]) for c in self.report()["queue"]["culprits"]]


class Queue(unittest.TestCase):
    def broken_chain(self):
        w = World()
        w.group(1, 11, 10, "failure", step="Test", checks={"unit": "red"})
        w.group(2, 12, 11, "failure", step="Test")
        w.group(3, 13, 12, "failure", step="Test")
        return w

    def test_a_chain_has_one_culprit(self):
        q = self.broken_chain().report()["queue"]
        self.assertEqual([(c["pr"], c["failed_entries"], c["flagged"], c["red_checks"]) for c in q["culprits"]],
                         [(1, 3, "always", ["unit"])])
        self.assertEqual([f["kind"] for f in q["failures"]], ["culprit", "behind", "behind"])
        self.assertEqual(q["culprits_by_flag"]["never"], 0)

    def test_a_rebuilt_chain_is_followed_through_the_cancelled_culprit(self):
        w = self.broken_chain()
        w.group(1, 21, 10, "cancelled", start=30, checks={"unit": "red"})
        w.group(2, 22, 21, "failure", step="Test", start=30)
        self.assertEqual(w.culprits(), [(1, 4)])

    def test_a_repaired_revision_does_not_inherit_the_old_failure(self):
        w = self.broken_chain()
        w.group(1, 21, 10, "cancelled", start=30, revision="b")
        w.group(2, 22, 21, "failure", step="Test", start=30)
        q = w.report()["queue"]
        self.assertEqual(([(c["pr"], c["failed_entries"]) for c in q["culprits"]], q["failed_entries_unknown"]), ([(1, 3)], 1))

    def test_a_different_failure_on_top_is_its_own_culprit(self):
        w = self.broken_chain()
        w.group(4, 14, 13, "failure", tries=[[w.job(conclusion="failure", steps=[
            {"name": "Test", "conclusion": "success"}, {"name": "Package", "conclusion": "failure"}])]])
        w.d["attempts"][3][0]["jobs"][0]["steps"].insert(0, {"name": "Package", "conclusion": "success"})
        self.assertEqual(w.culprits(), [(1, 3), (4, 1)])

    def between(self, *steps):
        w = World()
        w.group(1, 11, 10, "failure", step="Test")
        w.group(2, 12, 11, "failure", tries=[[w.job(conclusion="failure", steps=[
            {"name": n, "conclusion": c} for n, c in steps])]])
        w.group(3, 13, 12, "failure", step="Test")
        return w

    def test_a_chain_does_not_cross_an_entry_that_failed_elsewhere(self):
        w = self.between(("Test", "success"), ("Package", "failure"))
        self.assertIn((3, 1), w.culprits())
        w = self.between(("Package", "failure"), ("Test", "skipped"))
        self.assertEqual([f["kind"] for f in w.report()["queue"]["failures"] if f["pr"] == 3], ["unknown"])

    def test_a_second_failure_is_not_hidden_by_a_shared_one(self):
        w = World()
        w.group(1, 11, 10, "failure", step="Test")
        w.side(1, 11, 10)
        w.group(2, 12, 11, "failure", step="Test")
        w.side(2, 12, 11, "failure", step="Lint")
        self.assertEqual(w.culprits(), [(1, 2), (2, 1)])

    def test_equal_job_names_in_two_workflows_are_two_failures(self):
        w = World()
        w.group(1, 11, 10, "failure", step="Test", path=LINT)
        w.run(11, branch=f"gh-readonly-queue/main/pr-1-{sha(10)}")
        w.group(2, 12, 11, "failure", step="Test")
        self.assertEqual(w.culprits(), [(1, 1), (2, 1)])

    def test_the_start_of_the_window_does_not_move_the_culprit(self):
        w = self.broken_chain()
        w.d["runs"][0]["created_at"] = at(-30)
        q = w.report()["queue"]
        self.assertEqual(([(c["pr"], c["failed_entries"]) for c in q["culprits"]], q["entries_built"]), ([(1, 2)], 2))
        del w.d["runs"][0]  # built before the lookback
        q = w.report()["queue"]
        self.assertEqual((q["culprits"], q["failed_entries_unknown"]), ([], 2))

    def test_a_pass_on_rerun_is_a_failed_entry_without_a_culprit(self):
        w = World()
        w.group(1, 11, 10, tries=[("failure", [w.job(conclusion="failure", step="Test")]), [w.job(start=30)]])
        w.group(2, 12, 11, tries=[("startup_failure", []), [w.job(start=30)]])
        w.group(3, 13, 12, "failure", step="Test")
        q = w.report()["queue"]
        self.assertEqual((q["failed_entries"], q["failed_entries_passed_on_rerun"], q["culprits"]), (3, 2, [
            {"pr": 3, "failed_entries": 1, "red": ["proof / Test"], "flagged": "never", "red_checks": []}]))

    def test_a_failure_that_passed_on_a_rerun_is_not_inherited(self):
        w = World()
        w.group(1, 11, 10, tries=[("failure", [w.job(conclusion="failure", step="Test")]), [w.job(start=30)]])
        w.group(1, 21, 10, "cancelled", start=40)
        w.group(2, 22, 21, "failure", step="Test", start=40)
        self.assertEqual(w.report()["queue"]["failures"][-1]["kind"], "unknown")

    def test_only_a_cancelled_entry_inherits_a_failure(self):
        for conclusion, status, expected in (("cancelled", "completed", "behind"), (None, "in_progress", "unknown")):
            w = self.broken_chain()
            w.group(1, 21, 10, conclusion, status=status, start=30)
            w.group(2, 22, 21, "failure", step="Test", start=30)
            self.assertEqual(w.report()["queue"]["failures"][-1]["kind"], expected)

    def test_a_pass_of_another_workflow_ends_the_chain(self):
        w = World()
        w.group(1, 11, 10)
        w.side(1, 11, 10)
        w.group(2, 12, 11)
        w.side(2, 12, 11, "failure", step="Lint")
        w.group(3, 13, 12, "failure", step="Test")  # and so does a proof that passed
        self.assertEqual(w.culprits(), [(2, 1), (3, 1)])

    def test_a_job_that_passed_on_a_rerun_ends_the_chain_though_its_run_failed(self):
        w = World()
        w.group(1, 11, 10, "failure", tries=[("failure", [w.job(conclusion="failure", step="Test")]),
                                             [w.job(start=30), w.job("lint", "failure", start=30, step="Lint")]])
        w.group(2, 12, 11, "failure", step="Test")
        self.assertEqual(w.culprits(), [(1, 1), (2, 1)])

    def test_unread_attempts_do_not_show_a_pass(self):
        w = World()
        w.group(1, 11, 10, "failure", step="Test")
        w.d["attempts"][w.group(2, 12, 11)] = None
        w.group(3, 13, 12, "failure", step="Test")
        self.assertEqual(w.report()["queue"]["failures"][-1]["kind"], "unknown")
        w.group(2, 12, 11)  # a second run of the same workflow was read
        self.assertEqual(w.report()["queue"]["failures"][-1]["kind"], "unknown")

    def test_a_green_workflow_without_the_job_shows_no_pass(self):
        w = World()
        w.group(1, 11, 10, tries=[[w.job("lint")]])
        w.group(2, 12, 11, "failure", step="Test")
        self.assertEqual(w.report()["queue"]["failures"][-1]["kind"], "unknown")

    def test_a_proof_that_failed_in_a_green_workflow_stays_a_failure(self):
        w = World()
        w.group(1, 11, 10, tries=[[w.job(conclusion="failure", step="Test")]])
        w.group(2, 12, 11, "failure", step="Test")
        self.assertEqual(w.culprits(), [(1, 2)])

    def test_a_failure_that_a_rerun_did_not_reach_stays_unresolved(self):
        w = self.broken_chain()
        steps = [{"name": "Package", "conclusion": "failure"}, {"name": "Test", "conclusion": "skipped"}]
        w.group(4, 14, 10, "failure", step="Package")
        w.group(5, 15, 14, "failure", tries=[("failure", [w.job(conclusion="failure", step="Test")]),
                                             [w.job(conclusion="failure", start=30, steps=steps)]])
        f = w.report()["queue"]["failures"][-1]
        self.assertEqual((f["kind"], f["behind"], f["unresolved"]), ("behind", [4], ["proof / Test"]))

    def test_a_rerun_that_settled_without_the_job_leaves_its_failure_unresolved(self):
        failed = lambda w: ("failure", [w.job(conclusion="failure", step="Test")])
        lint = lambda w, conclusion: w.job("lint", conclusion, start=30, step="Lint" if conclusion == "failure" else "")
        for last, jobs, kinds in (("failure", lambda w: [lint(w, "failure")], ["culprit", "unknown"]),
                                  ("failure", lambda w: [], ["unknown", "unknown"]),
                                  ("success", lambda w: [lint(w, "success")], ["unknown", "unknown"]),
                                  ("success", lambda w: [], ["unknown", "unknown"]),  # read, and empty
                                  ("cancelled", lambda w: [], ["culprit", "behind"])):  # settled nothing
            w = World()
            w.group(1, 11, 10, last, tries=[failed(w), jobs(w)])
            w.group(2, 12, 11, "failure", step="Test")
            q = w.report()["queue"]
            self.assertEqual([f["kind"] for f in q["failures"]], kinds, last)
            self.assertEqual("proof / Test" in q["failures"][0]["unresolved"], last != "cancelled")

    def test_a_cancellation_does_not_hide_what_settled_before_it(self):
        lint = lambda w, start: w.job("lint", "failure", start=start, step="Lint")
        package = lambda w: w.job(conclusion="failure", start=30, step="Package")
        for before, last, kind in (((), [], "behind"), ((("failure", [1]),), [], "unknown"), ((), [2], "unknown")):
            w = self.broken_chain()
            jobs = lambda ids: [{1: lint, 2: lambda w, s: package(w)}[i](w, 30) for i in ids]
            w.group(1, 21, 10, "cancelled", start=30, tries=[*((c, jobs(ids)) for c, ids in before), jobs(last)])
            w.group(2, 22, 21, "failure", step="Test", start=30)
            self.assertEqual(w.report()["queue"]["failures"][-1]["kind"], kind, (before, last))

    def test_a_green_job_that_skipped_the_step_shows_no_pass(self):
        steps = lambda conclusion: [{"name": "Test", "conclusion": conclusion}]
        for conclusion, kinds in (("skipped", ["unknown", "unknown"]), ("success", ["passed_on_rerun", "culprit"])):
            w = World()
            w.group(1, 11, 10, tries=[("failure", [w.job(conclusion="failure", step="Test")]), [w.job(start=30, steps=steps(conclusion))]])
            w.group(2, 12, 11, "failure", step="Test")
            self.assertEqual([f["kind"] for f in w.report()["queue"]["failures"]], kinds)

    def test_a_job_that_a_green_workflow_tolerates_is_no_culprit(self):
        w = World()
        w.side(1, 11, 10, tries=[[w.job("lint", "failure", step="Lint")]])
        w.group(1, 11, 10)
        w.side(2, 12, 11, "failure", step="Lint")
        w.group(2, 12, 11)
        q = w.report()["queue"]
        self.assertEqual(([(f["pr"], f["kind"]) for f in q["failures"]], q["culprits"]), ([(2, "unknown")], []))

    def test_an_unresolved_failure_shows_beside_a_known_one(self):
        w = self.broken_chain()
        w.side(2, 12, 11, "failure", step="Lint")
        w.side(1, 11, 10, None, status="in_progress")
        f = w.report()["queue"]["failures"][1]
        self.assertEqual((f["kind"], f["behind"], f["unresolved"]), ("behind", [1], ["lint / Lint"]))
        self.assertEqual(w.report()["queue"]["failed_entries_unknown"], 1)

    def test_flags_are_kept_apart(self):
        w = World()
        w.group(1, 11, 10, "failure", step="Test", checks={"unit": "green"})
        w.group(2, 22, 20, "failure", step="Package")
        w.d["pulls"][sha(22)]["checks"] = None
        w.group(3, 23, 20, "failure", step="Test", checks={"unit": "red"})
        w.group(3, 24, 20, "failure", step="Test", checks={"unit": "green"}, start=30, revision="b")
        self.assertEqual(w.report()["queue"]["culprits_by_flag"], {"never": 1, "sometimes": 1, "always": 0, "unknown": 1})

    def test_the_cancelled_first_entry_of_a_chain_is_an_admission_too(self):
        w = self.broken_chain()
        w.group(1, 21, 10, "cancelled", start=30, checks={"unit": "green"})
        w.group(2, 22, 21, "failure", step="Test", start=30)
        self.assertEqual(w.report()["queue"]["culprits_by_flag"]["sometimes"], 1)

    def test_an_ignored_check_does_not_flag(self):
        q = self.broken_chain().report(ignore={"unit"})["queue"]
        self.assertEqual((q["culprits_by_flag"]["never"], q["admitted_with_red_check"]), (1, []))

    def test_an_unread_failure_names_no_culprit(self):
        w = World()
        w.d["attempts"][w.group(1, 11, 10, "failure")] = None
        w.d["attempts"][w.group(2, 12, 10)] = None  # it passed, but perhaps not at once
        q = w.report()["queue"]
        self.assertEqual((q["failed_entries"], q["failed_entries_unknown"], q["culprits"], q["entries_unread"]), (1, 1, [], 2))

    def test_a_workflow_that_failed_without_a_job_names_no_culprit(self):
        w = World()
        w.group(1, 11, 10, "startup_failure", tries=[[]])
        q = w.report()["queue"]
        self.assertEqual(([f["kind"] for f in q["failures"]], q["culprits"]), (["unknown"], []))

    def test_an_unread_pull_request_leaves_what_depends_on_it_unknown(self):
        w = self.broken_chain()
        w.d["pulls"][sha(11)] = None  # the culprit's
        self.assertEqual([f["kind"] for f in w.report()["queue"]["failures"]], ["unknown"] * 3)
        w = self.broken_chain()
        w.d["pulls"][sha(12)] = None  # the one between
        self.assertEqual([f["kind"] for f in w.report()["queue"]["failures"]], ["culprit", "unknown", "unknown"])
        w = self.broken_chain()
        w.d["pulls"][sha(13)] = None  # the last entry's
        self.assertEqual([f["kind"] for f in w.report()["queue"]["failures"]], ["culprit", "behind", "unknown"])
        w = World()
        w.group(1, 11, 10)
        w.d["pulls"][sha(11)] = None  # it passed, but its place in the chain is not known
        w.group(2, 12, 11, "failure", step="Test")
        self.assertEqual([f["kind"] for f in w.report()["queue"]["failures"]], ["unknown"])
        for kind, group in (("landed", dict(landed=True, step="Test")), ("passed_on_rerun", dict(tries=[
                ("failure", [w.job(conclusion="failure", step="Test")]), [w.job(start=30)]]))):
            w = World()
            w.group(1, 11, 10, "failure" if kind == "landed" else "success", **group)
            q = w.report()["queue"]
            self.assertEqual((q["failures"][0]["kind"], q["failed_entries_unknown"]), (kind, 0))
            w.d["pulls"][sha(11)] = None  # the outcome stands, its cause is unknown
            q = w.report()["queue"]
            self.assertEqual((q["failures"][0]["kind"], q["failed_entries_unknown"]), (kind, 1))
        w = World()
        w.group(1, 11, 10, landed=True)
        w.group(2, 12, 11, landed=True)
        w.d["pulls"][sha(12)] = None
        r = w.report()
        q = r["queue"]
        self.assertEqual((q["merged_pull_requests"], q["approval_to_merge_minutes"], [x["pr"] for x in q["landed_own_proof"]["unknown"]]),
                         (2, None, [2]))
        self.assertIn("median, p90 | not read |", pr.render_md(r, "acme/app", T0, T0))

    def test_an_unread_branch_gives_no_landing_and_no_culprit(self):
        w = self.broken_chain()
        w.d["landed"] = None
        r = w.report()
        self.assertEqual((r["queue"]["merged_pull_requests"], r["queue"]["culprits"], r["queue"]["landed_own_proof"]), (None,) * 3)
        self.assertIn("| Merged pull requests | not read |", pr.render_md(r, "acme/app", T0, T0))

    def test_landed_red_landed_unfinished_and_culprits_are_separate(self):
        w = World()
        w.group(1, 11, 10, "failure", step="Test", landed=True)
        w.group(2, 12, 11, "cancelled", landed=True)
        w.group(3, 13, 12, landed=True)
        w.side(3, 13, 12, "failure")
        q = w.report()["queue"]
        self.assertEqual({k: [x["pr"] for x in v] for k, v in q["landed_own_proof"].items()},
                         {"red": [1], "unfinished": [2], "unknown": []})
        self.assertEqual([x["pr"] for x in q["landed_other_check"]["red"]], [3])
        self.assertEqual((q["culprits"], q["merged_pull_requests"]), ([], 3))
        self.assertEqual(q["approval_to_merge_minutes"]["median"], 60.0)

    def test_the_proof_job_decides_the_proof_and_a_sibling_is_another_check(self):
        w = World()
        w.group(1, 11, 10, "failure", landed=True, tries=[[w.job(), w.job("lint", "failure", start=5, step="Lint")]])
        q = w.report()["queue"]
        self.assertEqual((q["landed_own_proof"]["red"], [x["pr"] for x in q["landed_other_check"]["red"]]), ([], [1]))

    def test_another_check_counts_only_when_it_was_red_at_the_landing(self):
        w = World()
        w.group(1, 11, 10, landed=True)
        w.side(1, 11, 10, "failure", tries=[("cancelled", []), [w.job("lint", "failure", start=90, step="Lint")]])
        w.group(2, 12, 11, landed=True)
        w.d["attempts"][w.side(2, 12, 11, "failure")] = None
        w.group(3, 13, 12, landed=True)
        w.side(3, 13, 12, tries=[("startup_failure", []), [w.job("lint", start=90)]])
        w.group(4, 14, 13, landed=True)  # red, then green, both before the merge
        w.side(4, 14, 13, tries=[("failure", [w.job("lint", "failure", minutes=5, step="Lint")]), [w.job("lint", start=10)]])
        w.group(5, 15, 14, landed=True)
        w.side(5, 15, 14, "failure", step="Lint")
        w.d["attempts"][10][0]["jobs"][0]["completed_at"] = None
        w.group(6, 16, 15, landed=True)
        w.d["attempts"][w.side(6, 16, 15)] = None  # green now, but perhaps not at once
        w.group(7, 17, 16, landed=True)
        w.d["attempts"][w.side(7, 17, 16, "failure", step="Lint")][0]["ended"] = at(90)  # its red job had ended by the merge
        other = w.report()["queue"]["landed_other_check"]
        self.assertEqual({k: [x["pr"] for x in v] for k, v in other.items()}, {"red": [3, 7], "unknown": [2, 5, 6]})

    def test_an_attempt_after_the_landing_does_not_replace_the_result(self):
        w = World()
        w.group(1, 11, 10, landed=True, tries=[("failure", [w.job(conclusion="failure", step="Test")]), [w.job(start=90)]])
        w.group(2, 12, 11, landed=True, merged=10)  # its proof ended ten minutes after the merge
        w.group(3, 13, 12, landed=True, tries=[[]])
        own = w.report()["queue"]["landed_own_proof"]
        self.assertEqual({k: [x["pr"] for x in v] for k, v in own.items()}, {"red": [1], "unfinished": [2], "unknown": [3]})


    def test_a_rerun_without_the_job_leaves_the_landing_unknown(self):
        for conclusion, other in (("success", False), ("success", True), ("failure", True)):
            for start, own, side in ((30, "unknown", "unknown"), (90, "red", "red")):  # settled before and after the merge
                w = World()
                rest = [w.job("docs", conclusion, start=start, step="Docs" if conclusion == "failure" else "")] if other else []
                failed = lambda name: ("failure", [w.job(name, "failure", step="Test")])
                w.group(1, 11, 10, conclusion, landed=True, start=0, tries=[failed("proof"), rest])
                w.group(2, 12, 11, landed=True)
                w.side(2, 12, 11, "success", tries=[failed("lint"), rest if conclusion == "success" else []])
                for tries in w.d["attempts"].values():
                    tries[-1]["ended"] = tries[-1]["ended"] if tries[-1]["jobs"] else at(start)
                q = w.report()["queue"]
                pick = lambda figure, pr: [k for k, v in q[figure].items() if pr in [x["pr"] for x in v]]
                self.assertEqual((pick("landed_own_proof", 1), pick("landed_other_check", 2)), ([own], [side]), (conclusion, other, start))
        w.d["attempts"][1][-1]["ended"] = ""  # nobody knows when it ended
        self.assertEqual([x["pr"] for x in w.report()["queue"]["landed_own_proof"]["unknown"]], [1])


class Reading(unittest.TestCase):
    branch, dated, attempts, compare, jobless, conclusion = "main", 9, 1, "ahead", False, "failure"

    def fetch(self, path):
        path = path.split("repos/acme/app/")[1]
        run = {"id": 7, "name": "Build", "path": WF, "event": "merge_group", "status": "completed", "conclusion": self.conclusion,
               "head_sha": sha(11), "head_branch": f"gh-readonly-queue/{self.branch}/pr-5-{sha(10)}", "created_at": at(55),
               "run_attempt": self.attempts}
        if path.startswith("actions/runs?event=merge_group"):
            return {"total_count": 1, "workflow_runs": [run]}
        if path.startswith("actions/runs/7/jobs?filter=all"):
            return {"jobs": [] if self.jobless else [{"id": n, "name": "proof", "status": "completed", "conclusion": "failure", "labels": MAC,
                              "runner_name": "r", "created_at": at(50 + n), "started_at": at(50 + n), "completed_at": at(60 + n),
                              "steps": [{"name": "Test", "conclusion": "failure"}], "run_attempt": n}
                             for n in range(1, self.attempts + 1)]}
        if path.startswith("actions/runs/7/attempts/"):
            return {"conclusion": "startup_failure" if self.jobless else "failure", "updated_at": at(58)}
        if path.startswith("git/commits/"):
            return {"parents": [{"sha": sha(10)}, {"sha": sha(5)}], "committer": {"date": at(self.dated)}}
        if path.startswith("issues/5/timeline"):
            def comment(minute, verdict, head):
                return {"event": "commented", "created_at": at(minute), "body": f"Walked every changed file.\n\nverdict: {verdict} head:{sha(head)}\n"}
            return [comment(1, "APPROVE", 4), comment(2, "HOLD", 5), comment(3, "APPROVE", 5),
                    {"event": "commented", "created_at": at(2), "body": f"I would say verdict: APPROVE head:{sha(5)} soon"},
                    {"event": "added_to_merge_queue", "created_at": at(9)}, {"event": "removed_from_merge_queue", "created_at": at(45)},
                    {"event": "added_to_merge_queue", "created_at": at(50)}, {"event": "merged", "created_at": at(80)}]
        if path.startswith(f"commits/{sha(5)}/check-runs"):
            def check(i, name, conclusion, done):
                return {"id": i, "name": name, "status": "completed", "conclusion": conclusion, "started_at": at(done - 2),
                        "completed_at": at(done)}
            return {"check_runs": [check(1, "early", "failure", 5), check(2, "late", "failure", 40)]}
        if path.startswith("commits?"):
            return []
        if path.startswith(f"compare/{sha(10)}...main"):
            return {"status": self.compare}
        raise pr.pm.ReadError(path)

    def collect(self, fetch=None):
        with tempfile.TemporaryDirectory() as cache:
            rd = pr.pm.Reader("acme/app", cache, 50, fetch=fetch or self.fetch)
            return pr.collect(rd, "build.yml", T0, T0 + dt.timedelta(hours=2), "main", T0 + dt.timedelta(hours=3))

    def report(self, fetch=None):
        return pr.compute(self.collect(fetch), "build.yml", "proof")

    def test_only_checks_red_before_the_admission_flag_the_head(self):
        r = self.report()
        self.assertEqual(r["partial_reasons"], [])
        self.assertEqual([(x["pr"], x["flagged"], x["red_checks"]) for x in r["queue"]["culprits"]], [(5, "always", ["early"])])

    def test_the_queue_commit_names_the_admission_not_the_late_workflow(self):
        self.assertEqual(self.collect()["pulls"][sha(11)]["admitted"], at(9))
        self.dated = 50
        self.assertEqual(self.report()["queue"]["culprits"][0]["red_checks"], ["early", "late"])
        self.dated = 30  # no admission near it
        self.assertEqual(self.report()["queue"]["culprits_by_flag"]["unknown"], 1)

    def test_only_approvals_of_the_merged_head_are_read(self):
        p = self.collect()["pulls"][sha(11)]
        self.assertEqual((p["approved"], p["merged"]), ([at(3)], at(80)))

    def without(self, part):
        """The fetch with one kind of read failing."""
        def fetch(path):
            if part in path:
                raise pr.pm.ReadError(path)
            return copy.deepcopy(self.fetch(path))
        return fetch

    def test_unread_head_checks_keep_the_admission_and_the_merge(self):
        fetch = self.without("check-runs")
        p = self.collect(fetch)["pulls"][sha(11)]
        self.assertEqual((p["admitted"], p["merged"], p["checks"]), (at(9), at(80), None))
        self.assertEqual(self.report(fetch)["queue"]["culprits_by_flag"]["unknown"], 1)

    def test_a_queue_entry_for_another_branch_is_left_out(self):
        self.branch = "release/1.0"
        self.assertEqual(self.report()["queue"]["entries_built"], 0)

    def test_a_base_outside_the_branch_names_no_culprit(self):
        self.compare = "diverged"
        q = self.report()["queue"]
        self.assertEqual((q["culprits"], q["failed_entries_unknown"]), ([], 1))

    def test_every_attempt_is_read(self):
        self.attempts = 2
        self.assertEqual([(a["conclusion"], [j["id"] for j in a["jobs"]]) for a in self.collect()["attempts"][7]], [("failure", [1]), ("failure", [2])])
        self.jobless = True
        self.assertEqual([(a["conclusion"], a["ended"]) for a in self.collect()["attempts"][7]], [("startup_failure", at(58))] * 2)
        self.attempts, self.conclusion = 1, "success"
        self.assertEqual(self.collect()["attempts"][7][0]["ended"], at(58))

    def test_the_jobs_of_a_pass_are_read_when_the_workflow_failed_elsewhere(self):
        def fetch(failed):
            def answer(path):
                if "actions/runs?event=merge_group" in path:
                    run = self.fetch(path)["workflow_runs"][0]
                    runs = [dict(run, id=7, path=LINT, conclusion="success"), dict(run, id=8, path=LINT, conclusion=failed)]
                    return {"total_count": 2, "workflow_runs": runs}
                return self.fetch(path.replace("runs/8/", "runs/7/"))
            return answer
        self.assertEqual(set(self.collect(fetch("failure"))["attempts"]), {7, 8})
        self.assertEqual(set(self.collect(fetch("success"))["attempts"]), set())

    def test_an_unread_listing_leaves_no_figure_behind(self):
        rep = self.report(self.without("event=merge_group&"))
        self.assertEqual((rep["partial"], rep["queue"]), (True, None))
        self.assertIn("nothing is known", pr.render_md(rep, "acme/app", T0, T0))

    def test_a_fraction_of_a_second_is_refused(self):
        for bound in (["--since", "2026-01-05T12:00:00.5Z", "--until", at(180)], ["--since", at(0), "--until", "2026-01-05T12:00:00.5Z"]):
            with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()) as err:
                pr.main(["--repo", "acme/app", "--workflow", "build.yml", "--proof-job", "proof", *bound], fetch=self.fetch)
            self.assertIn("whole seconds", err.getvalue())

    def test_a_time_with_an_offset_is_read_as_utc(self):
        asked = []

        def fetch(path):
            asked.append(path)
            raise pr.pm.ReadError(path)
        with tempfile.TemporaryDirectory() as cache, contextlib.redirect_stdout(io.StringIO()):
            pr.main(["--repo", "acme/app", "--workflow", "build.yml", "--proof-job", "proof", "--since", "2026-01-05T12:00+02:00",
                     "--until", "2026-01-05T14:00+02:00", "--cache", cache], fetch=fetch)
        self.assertTrue(any(f"created={at(-360)}..{at(120)}" in x for x in asked), asked)

    def test_a_failed_read_is_partial(self):
        for broken in ("issues/5/timeline", "actions/runs/7/jobs", "commits?", "compare/", "check-runs"):
            with self.subTest(broken=broken):
                rep = self.report(self.without(broken))
                self.assertTrue(rep["partial"])
                self.assertIn("PARTIAL", pr.render_md(rep, "acme/app", T0, T0))


if __name__ == "__main__":
    unittest.main()
