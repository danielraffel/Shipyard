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


class World:
    """Runs, jobs and pull requests of one window, in the form `collect` returns."""

    def __init__(self):
        self.d = {"runs": {e: [] for e in pr.EVENTS}, "landed": set(), "jobs": {}, "pulls": {}, "partial": [], "reads": 0}

    def run(self, event, head, conclusion="success", minutes=20, labels=MAC, step="", job="proof", path=WF, branch="main",
            status="completed", start=0, job_conclusion=None):
        i = len(self.d["jobs"]) + 1
        self.d["runs"][event].append({"id": i, "event": event, "head_sha": sha(head), "head_branch": branch, "path": path,
                                      "conclusion": conclusion, "status": status, "created_at": at(start), "run_attempt": 1})
        self.d["jobs"][i] = [{"name": job, "conclusion": job_conclusion or conclusion, "labels": labels, "runner_name": "r",
                              "created_at": at(start), "started_at": at(start), "completed_at": at(start + minutes),
                              "steps": [{"name": step, "conclusion": "failure"}] if step else []}]
        return i

    def group(self, number, head, base, conclusion="success", checks=None, landed=False, start=0, **kw):
        i = self.run("merge_group", head, conclusion, branch=f"gh-readonly-queue/main/pr-{number}-{sha(base)}", start=start, **kw)
        self.d["pulls"][sha(head)] = {"head": f"h{number}", "added": [at(start)], "removed": [], "merged": at(start + 60),
                                      "approved": [at(start)], "admitted": at(start), "checks": {} if checks is None else checks}
        if landed:
            self.d["landed"].add(sha(head))
        return i

    def report(self, **kw):
        return pr.compute(self.d, "build.yml", "proof", **kw)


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


class Queue(unittest.TestCase):
    def broken_chain(self):
        w = World()
        w.group(1, 11, 10, "failure", step="Test", checks={"unit": "red"})
        w.group(2, 12, 11, "failure", step="Test")
        w.group(3, 13, 12, "failure", step="Test")
        return w

    def test_a_chain_has_one_culprit(self):
        q = self.broken_chain().report()["queue"]
        self.assertEqual([(c["pr"], c["failed_groups"], c["flagged"], c["red_checks"]) for c in q["culprits"]], [(1, 3, True, ["unit"])])
        self.assertEqual([f["kind"] for f in q["failures"]], ["culprit", "behind", "behind"])
        self.assertEqual(q["culprits_not_flagged"], 0)

    def test_a_rebuilt_chain_is_followed_through_the_cancelled_culprit(self):
        w = self.broken_chain()
        w.group(1, 21, 10, "cancelled", start=30, checks={"unit": "red"})
        w.group(2, 22, 21, "failure", step="Test", start=30)
        q = w.report()["queue"]
        self.assertEqual([(c["pr"], c["failed_groups"]) for c in q["culprits"]], [(1, 4)])

    def test_a_different_failure_on_top_is_its_own_culprit(self):
        w = self.broken_chain()
        w.group(4, 14, 13, "failure", step="Package")
        self.assertEqual([c["pr"] for c in w.report()["queue"]["culprits"]], [1, 4])

    def test_a_green_entry_between_ends_the_chain(self):
        w = World()
        w.group(1, 11, 10, "failure", step="Test")
        w.group(2, 12, 11)
        w.group(3, 13, 12, "failure", step="Test")
        self.assertEqual(sorted(c["pr"] for c in w.report()["queue"]["culprits"]), [1, 3])

    def test_unflagged_and_unknown_are_kept_apart(self):
        w = World()
        w.group(1, 11, 10, "failure", step="Test", checks={"unit": "green"})
        w.group(2, 22, 20, "failure", step="Package")
        w.d["pulls"][sha(22)] = None
        q = w.report()["queue"]
        self.assertEqual((q["culprits_not_flagged"], q["culprits_unknown"]), (1, 1))

    def test_an_ignored_check_does_not_flag(self):
        q = self.broken_chain().report(ignore={"unit"})["queue"]
        self.assertEqual((q["culprits_not_flagged"], q["admitted_with_red_check"]), (1, []))

    def test_landed_red_landed_unfinished_and_culprits_are_separate(self):
        w = World()
        w.group(1, 11, 10, "failure", step="Test", landed=True)
        w.group(2, 12, 11, "cancelled", landed=True)
        w.group(3, 13, 12, landed=True)
        w.run("merge_group", 13, "failure", path=".github/workflows/lint.yml", job="lint",
              branch=f"gh-readonly-queue/main/pr-3-{sha(12)}")
        q = w.report()["queue"]
        self.assertEqual([x["pr"] for x in q["landed_own_proof_red"]], [1])
        self.assertEqual([x["pr"] for x in q["landed_own_proof_unfinished"]], [2])
        self.assertEqual([x["pr"] for x in q["landed_other_check_red"]], [3])
        self.assertEqual((q["culprits"], q["merged_pull_requests"]), ([], 3))
        self.assertEqual(q["approval_to_merge_minutes"]["median"], 60.0)


class Reading(unittest.TestCase):
    def fetch(self, path):
        path = path.split("repos/acme/app/")[1]
        run = {"id": 7, "name": "Build", "path": WF, "event": "merge_group", "status": "completed", "conclusion": "failure",
               "head_sha": sha(11), "head_branch": f"gh-readonly-queue/main/pr-5-{sha(10)}", "created_at": at(10), "run_attempt": 1}
        if path.startswith("actions/runs?event=merge_group"):
            return {"total_count": 1, "workflow_runs": [run]}
        if path.startswith("actions/workflows/build.yml/runs"):
            return {"total_count": 0, "workflow_runs": []}
        if path.startswith("actions/runs/7/jobs"):
            return {"jobs": [{"id": 1, "name": "proof", "status": "completed", "conclusion": "failure", "labels": MAC,
                              "runner_name": "r", "created_at": at(10), "started_at": at(10), "completed_at": at(20),
                              "steps": [{"name": "Test", "conclusion": "failure"}]}]}
        if path.startswith("git/commits/"):
            return {"parents": [{"sha": sha(10)}, {"sha": sha(5)}]}
        if path.startswith("issues/5/timeline"):
            return [{"event": "added_to_merge_queue", "created_at": at(9)}, {"event": "added_to_merge_queue", "created_at": at(50)}]
        if path.startswith(f"commits/{sha(5)}/check-runs"):
            def check(i, name, conclusion, done):
                return {"id": i, "name": name, "status": "completed", "conclusion": conclusion, "started_at": at(done - 2),
                        "completed_at": at(done)}
            return {"check_runs": [check(1, "early", "failure", 5), check(2, "late", "failure", 40)]}
        if path.startswith("commits?"):
            return []
        raise pr.pm.ReadError(path)

    def collect(self, fetch):
        with tempfile.TemporaryDirectory() as cache:
            rd = pr.pm.Reader("acme/app", cache, 50, fetch=fetch)
            return pr.collect(rd, "build.yml", T0, T0 + dt.timedelta(hours=2), "main", T0 + dt.timedelta(hours=3))

    def test_only_checks_red_before_the_admission_flag_the_head(self):
        d = self.collect(self.fetch)
        self.assertEqual(d["partial"], [])
        c = pr.compute(d, "build.yml", "proof")["queue"]["culprits"]
        self.assertEqual([(x["pr"], x["flagged"], x["red_checks"]) for x in c], [(5, True, ["early"])])

    def test_a_failed_read_is_partial(self):
        for broken in ("issues/5/timeline", "actions/runs/7/jobs", "commits?", "actions/workflows/"):
            def fetch(path, broken=broken):
                if broken in path:
                    raise pr.pm.ReadError(path)
                return copy.deepcopy(self.fetch(path))
            with self.subTest(broken=broken):
                rep = pr.compute(self.collect(fetch), "build.yml", "proof")
                self.assertTrue(rep["partial"])
                self.assertIn("PARTIAL", pr.render_md(rep, "acme/app", T0, T0))


if __name__ == "__main__":
    unittest.main()
