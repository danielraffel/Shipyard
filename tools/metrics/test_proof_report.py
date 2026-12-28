import copy
import datetime as dt
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import proof_report as pr  # noqa: E402

WF = ".github/workflows/build.yml"
MAC = ["self-hosted", "macOS", "ARM64", "acme-build"]
LINUX = ["ubuntu-latest"]
T0 = dt.datetime(2026, 1, 5, 10, 0, tzinfo=dt.timezone.utc)


def sha(n):
    return f"{n:040x}"


def at(minute):
    return (T0 + dt.timedelta(minutes=minute)).strftime("%Y-%m-%dT%H:%M:%SZ")


LINT = ".github/workflows/lint.yml"


class World:
    """Runs, jobs and pull requests of one window, in the form `collect` returns."""

    def __init__(self):
        self.d = {"since": at(0), "runs": {e: [] for e in pr.EVENTS}, "landed": {sha(10), sha(20)}, "jobs": {}, "pulls": {},
                  "partial": [], "reads": 0}

    def job(self, name="proof", conclusion="success", start=0, minutes=20, labels=MAC, step="", steps=None, attempt=1,
            attempt_conclusion=None):
        return {"id": attempt, "name": name, "status": "completed" if conclusion else "in_progress", "conclusion": conclusion,
                "labels": labels, "runner_name": "r", "created_at": at(start), "started_at": at(start),
                "completed_at": at(start + minutes) if conclusion else None, "run_attempt": attempt,
                "attempt_conclusion": attempt_conclusion or conclusion,
                "steps": steps if steps is not None else [{"name": step, "conclusion": "failure"}] if step else []}

    def run(self, event, head, conclusion="success", minutes=20, labels=MAC, step="", job="proof", path=WF, branch="main",
            status="completed", start=0, jobs=None):
        i = len(self.d["jobs"]) + 1
        self.d["runs"][event].append({"id": i, "event": event, "head_sha": sha(head), "head_branch": branch, "path": path,
                                      "conclusion": conclusion, "status": status, "created_at": at(start), "run_attempt": 1})
        self.d["jobs"][i] = jobs if jobs is not None else [self.job(job, conclusion, start, minutes, labels, step)]
        return i

    def group(self, number, head, base, conclusion="success", checks=None, landed=False, start=0, revision="a", merged=60, **kw):
        i = self.run("merge_group", head, conclusion, branch=f"gh-readonly-queue/main/pr-{number}-{sha(base)}", start=start, **kw)
        self.d["pulls"][sha(head)] = {"head": f"h{number}{revision}", "merged": at(start + merged), "approved": [at(start)],
                                      "admitted": at(start), "checks": {} if checks is None else checks}
        if landed:
            self.d["landed"].add(sha(head))
        return i

    def report(self, **kw):
        return pr.compute(self.d, "build.yml", "proof", **kw)

    def culprits(self):
        return [(c["pr"], c["failed_entries"]) for c in self.report()["queue"]["culprits"]]


class Proofs(unittest.TestCase):
    def test_a_proof_needs_a_long_enough_mac_job(self):
        w = World()
        w.run("push", 1)
        w.run("push", 2, minutes=2)
        w.run("push", 3, labels=LINUX)
        w.run("push", 4, "skipped", minutes=0)
        w.run("push", 5, path=".github/workflows/other.yml")
        p = w.report()["proofs"]["push"]
        self.assertEqual((p["runs"], p["proof_ran"], p["passed_without_proof"], p["no_result"]), (4, 1, 2, 1))

    def test_an_unread_run_is_named_and_never_counted_as_a_result(self):
        w = World()
        w.d["jobs"][w.run("push", 1)] = None
        p = w.report()["proofs"]["push"]
        self.assertEqual((p["unread"], p["proof_ran"], p["passed_without_proof"]), (1, 0, 0))

    def test_reuse_is_wrong_only_when_the_same_commit_later_fails_its_proof(self):
        w = World()
        w.run("push", 1, labels=LINUX)
        w.run("push", 1, "failure", step="Test")
        w.run("push", 2, labels=LINUX)
        w.run("push", 3, "failure", step="Test")
        w.run("push", 4, labels=LINUX)
        w.run("push", 4, "failure", minutes=1, step="Set up")  # it failed before it proved anything
        self.assertEqual(w.report()["wrong_reuse"], [sha(1)])

    def test_every_attempt_of_a_run_counts(self):
        w = World()
        w.run("push", 1, labels=LINUX)
        w.run("push", 1, jobs=[w.job(conclusion="failure", step="Test"), w.job(attempt=2, start=30)])
        r = w.report()
        self.assertEqual((r["proofs"]["push"]["proof_ran"], r["wrong_reuse"]), (2, [sha(1)]))

    def test_a_finished_proof_job_counts_while_a_sibling_still_runs(self):
        w = World()
        w.run("push", 1, None, status="in_progress", jobs=[w.job(), w.job("lint", None)])
        p = w.report()["proofs"]["push"]
        self.assertEqual((p["proof_ran"], p["unfinished"]), (1, 0))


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
        w.group(4, 14, 13, "failure", jobs=[w.job(conclusion="failure", steps=[
            {"name": "Test", "conclusion": "success"}, {"name": "Package", "conclusion": "failure"}])])
        w.d["jobs"][3][0]["steps"].insert(0, {"name": "Package", "conclusion": "success"})
        self.assertEqual(w.culprits(), [(1, 3), (4, 1)])

    def between(self, *steps):
        w = World()
        w.group(1, 11, 10, "failure", step="Test")
        w.group(2, 12, 11, "failure", jobs=[w.job(conclusion="failure", steps=[
            {"name": n, "conclusion": c} for n, c in steps])])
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
        w.run("merge_group", 11, path=LINT, job="lint", branch=f"gh-readonly-queue/main/pr-1-{sha(10)}")
        w.group(2, 12, 11, "failure", step="Test")
        w.run("merge_group", 12, "failure", path=LINT, job="lint", step="Lint", branch=f"gh-readonly-queue/main/pr-2-{sha(11)}")
        self.assertEqual(w.culprits(), [(1, 2), (2, 1)])

    def test_equal_job_names_in_two_workflows_are_two_failures(self):
        w = World()
        w.group(1, 11, 10, "failure", step="Test", path=LINT)
        w.run("merge_group", 11, branch=f"gh-readonly-queue/main/pr-1-{sha(10)}")
        w.group(2, 12, 11, "failure", step="Test")
        self.assertEqual(w.culprits(), [(1, 1), (2, 1)])

    def test_a_green_entry_between_ends_the_chain(self):
        w = World()
        w.group(1, 11, 10, "failure", step="Test")
        w.group(2, 12, 11)
        w.group(3, 13, 12, "failure", step="Test")
        self.assertEqual(w.culprits(), [(1, 1), (3, 1)])

    def test_the_start_of_the_window_does_not_move_the_culprit(self):
        w = self.broken_chain()
        w.d["runs"]["merge_group"][0]["created_at"] = at(-30)
        q = w.report()["queue"]
        self.assertEqual(([(c["pr"], c["failed_entries"]) for c in q["culprits"]], q["entries_built"]), ([(1, 2)], 2))
        del w.d["runs"]["merge_group"][0]  # built before the lookback
        q = w.report()["queue"]
        self.assertEqual((q["culprits"], q["failed_entries_unknown"]), ([], 2))

    def test_a_pass_on_rerun_is_a_failed_entry_without_a_culprit(self):
        w = World()
        w.group(1, 11, 10, jobs=[w.job(conclusion="failure", step="Test"), w.job(attempt=2, start=30)])
        q = w.report()["queue"]
        self.assertEqual((q["failed_entries"], q["failed_entries_passed_on_rerun"], q["culprits"]), (1, 1, []))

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
        w.d["jobs"][w.group(1, 11, 10, "failure")] = None
        q = w.report()["queue"]
        self.assertEqual((q["failed_entries"], q["failed_entries_unknown"], q["culprits"]), (1, 1, []))

    def test_a_workflow_that_failed_without_a_job_names_no_culprit(self):
        w = World()
        w.group(1, 11, 10, "startup_failure", jobs=[])
        q = w.report()["queue"]
        self.assertEqual(([f["kind"] for f in q["failures"]], q["culprits"]), (["unknown"], []))

    def test_an_unread_pull_request_leaves_what_depends_on_it_unknown(self):
        w = self.broken_chain()
        w.d["pulls"][sha(11)] = None  # the culprit's
        self.assertEqual([f["kind"] for f in w.report()["queue"]["failures"]], ["unknown"] * 3)
        w = self.broken_chain()
        w.d["pulls"][sha(13)] = None  # the last entry's
        self.assertEqual([f["kind"] for f in w.report()["queue"]["failures"]], ["culprit", "behind", "unknown"])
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
        w.run("merge_group", 13, "failure", path=LINT, job="lint", branch=f"gh-readonly-queue/main/pr-3-{sha(12)}")
        q = w.report()["queue"]
        self.assertEqual({k: [x["pr"] for x in v] for k, v in q["landed_own_proof"].items()},
                         {"red": [1], "unfinished": [2], "unknown": []})
        self.assertEqual([x["pr"] for x in q["landed_other_check_red"]], [3])
        self.assertEqual((q["culprits"], q["merged_pull_requests"]), ([], 3))
        self.assertEqual(q["approval_to_merge_minutes"]["median"], 60.0)

    def test_the_proof_job_decides_the_proof_and_a_sibling_is_another_check(self):
        w = World()
        w.group(1, 11, 10, "failure", landed=True, jobs=[w.job(attempt_conclusion="failure"), w.job("lint", "failure", start=5, step="Lint")])
        q = w.report()["queue"]
        self.assertEqual((q["landed_own_proof"]["red"], [x["pr"] for x in q["landed_other_check_red"]]), ([], [1]))

    def test_an_attempt_after_the_landing_does_not_replace_the_result(self):
        w = World()
        w.group(1, 11, 10, landed=True, jobs=[w.job(conclusion="failure", step="Test"), w.job(attempt=2, start=90)])
        w.group(2, 12, 11, landed=True, merged=10)  # its proof ended ten minutes after the merge
        w.group(3, 13, 12, landed=True, jobs=[])
        own = w.report()["queue"]["landed_own_proof"]
        self.assertEqual({k: [x["pr"] for x in v] for k, v in own.items()}, {"red": [1], "unfinished": [2], "unknown": [3]})


class Reading(unittest.TestCase):
    branch, dated, attempts, compare = "main", 9, 1, "ahead"

    def fetch(self, path):
        path = path.split("repos/acme/app/")[1]
        run = {"id": 7, "name": "Build", "path": WF, "event": "merge_group", "status": "completed", "conclusion": "failure",
               "head_sha": sha(11), "head_branch": f"gh-readonly-queue/{self.branch}/pr-5-{sha(10)}", "created_at": at(55),
               "run_attempt": self.attempts}
        if path.startswith("actions/runs?event=merge_group"):
            return {"total_count": 1, "workflow_runs": [run]}
        if path.startswith("actions/workflows/build.yml/runs"):
            return {"total_count": 0, "workflow_runs": []}
        if path.startswith("actions/runs/7/jobs?filter=all"):
            return {"jobs": [{"id": n, "name": "proof", "status": "completed", "conclusion": "failure", "labels": MAC,
                              "runner_name": "r", "created_at": at(50 + n), "started_at": at(50 + n), "completed_at": at(60 + n),
                              "steps": [{"name": "Test", "conclusion": "failure"}], "run_attempt": n}
                             for n in range(1, self.attempts + 1)]}
        if path.startswith("actions/runs/7/attempts/"):
            return {"conclusion": "failure"}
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

    def test_unread_head_checks_keep_the_admission_and_the_merge(self):
        def fetch(path):
            if "check-runs" in path:
                raise pr.pm.ReadError(path)
            return self.fetch(path)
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
        self.assertEqual([(j["run_attempt"], j["attempt_conclusion"]) for j in self.collect()["jobs"][7]], [(1, "failure"), (2, "failure")])

    def test_a_listing_over_the_search_limit_is_split(self):
        asked = []

        def fetch(path):
            if "event=push" not in path:
                return self.fetch(path)
            asked.append(path)
            whole = f"{T0:%Y-%m-%dT%H:%M:%SZ}.." in path and at(120) in path
            return {"total_count": 1500 if whole else 0, "workflow_runs": []}
        self.assertEqual(self.collect(fetch)["partial"], [])
        self.assertEqual(len(asked), 3)
        self.assertTrue(all("actions/workflows/build.yml/runs" in x and "branch=main" in x for x in asked))

    def test_a_failed_read_is_partial(self):
        for broken in ("issues/5/timeline", "actions/runs/7/jobs", "commits?", "actions/workflows/", "compare/", "check-runs"):
            def fetch(path, broken=broken):
                if broken in path:
                    raise pr.pm.ReadError(path)
                return copy.deepcopy(self.fetch(path))
            with self.subTest(broken=broken):
                rep = self.report(fetch)
                self.assertTrue(rep["partial"])
                self.assertIn("PARTIAL", pr.render_md(rep, "acme/app", T0, T0))


if __name__ == "__main__":
    unittest.main()
