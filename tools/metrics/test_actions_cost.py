import datetime as dt
import json
import re
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import actions_cost as ac  # noqa: E402

D = dt.date
HOSTED = ["ubuntu-latest"]
MAC = ["macos-latest"]
WIN = ["windows-latest"]
FLEET = ["self-hosted", "macOS", "ARM64"]


def job(secs, labels=HOSTED, conclusion="success", group="GitHub Actions", runner="GitHub Actions 1", status="completed"):
    start = dt.datetime(2026, 11, 12, 10, 0, tzinfo=dt.timezone.utc)
    return {"id": 1, "name": "j", "status": status, "conclusion": conclusion, "labels": labels,
            "runner_name": runner, "runner_group_name": group, "run_attempt": 1,
            "started_at": start.strftime("%Y-%m-%dT%H:%M:%SZ"),
            "completed_at": (start + dt.timedelta(seconds=secs)).strftime("%Y-%m-%dT%H:%M:%SZ")}


def run(i=1, name="ci", event="push", created="2026-11-12T10:00:00Z", conclusion="success", status="completed"):
    return {"id": i, "name": name, "event": event, "status": status, "conclusion": conclusion,
            "created_at": created, "run_attempt": 1}


def rec(jobs, private=True, **kw):
    return ac.run_record(run(**kw), jobs, private)


class Rounding(unittest.TestCase):
    def test_each_job_rounds_up_to_a_whole_minute(self):
        self.assertEqual(rec([job(61), job(60), job(1)])["billed"], 2 + 1 + 1)

    def test_zero_second_and_skipped_jobs_are_zero(self):
        r = rec([job(0), job(300, conclusion="skipped")])
        self.assertEqual(r["billed"], 0)

    def test_one_job_view_rounds_the_summed_seconds_once(self):
        r = rec([job(30), job(30)])
        self.assertEqual((r["billed"], r["one_job"]), (2, 1))

    def test_failed_and_cancelled_minutes(self):
        self.assertEqual(rec([job(90)], conclusion="failure")["wasted"], 2)
        self.assertEqual(rec([job(90)], conclusion="cancelled")["wasted"], 2)
        self.assertEqual(rec([job(90)])["wasted"], 0)


class Multiplier(unittest.TestCase):
    def test_os_rates(self):
        r = rec([job(60, HOSTED), job(60, WIN), job(60, MAC)])
        self.assertEqual((r["billed"], r["mult"]), (3, 1 + 2 + 10))


class HostedSplit(unittest.TestCase):
    def test_self_hosted_label_is_free(self):
        self.assertEqual(rec([job(600, FLEET, group="Default", runner="m5")])["billed"], 0)

    def test_default_group_without_label_is_free(self):
        self.assertEqual(rec([job(600, ["macOS"], group="Default")])["billed"], 0)

    def test_hosted_and_self_hosted_in_one_run(self):
        r = rec([job(120, FLEET, group="Default"), job(120, HOSTED)])
        self.assertEqual((r["billed"], r["mult"]), (2, 2))

    def test_job_that_never_got_a_runner_is_flagged_not_billed(self):
        r = rec([job(0, conclusion="cancelled", runner=None)])
        self.assertEqual((r["billed"], r["no_runner"]), (0, True))
        self.assertFalse(rec([job(60)])["no_runner"])


class PublicRepo(unittest.TestCase):
    def test_public_repository_bills_nothing(self):
        r = rec([job(600, MAC)], private=False)
        self.assertEqual((r["billed"], r["mult"], r["one_job"]), (0, 0, 0))


class Windows(unittest.TestCase):
    def test_until_is_exclusive_and_since_inclusive(self):
        s = ac.summarise([ac.run_record(run(created=c), [job(60)], True) for c in
                          ("2026-10-31T23:59:59Z", "2026-11-01T00:00:00Z", "2026-11-30T23:59:59Z", "2026-12-01T00:00:00Z")],
                         D(2026, 11, 1), D(2026, 12, 1))
        self.assertEqual(s["total"]["runs"], 2)
        self.assertEqual(s["days"], 30)

    def test_collect_drops_runs_the_api_returns_outside_the_window(self):
        runs = [run(1, created="2026-10-31T23:59:59Z"), run(2, created="2026-11-01T00:00:00Z"),
                run(3, created="2026-11-02T00:00:00Z")]

        def fetch(path):
            if path == "repos/o/r":
                return {"private": True}
            if "/jobs" in path:
                return {"jobs": [job(60)]}
            return {"total_count": len(runs), "workflow_runs": runs}  # ignores the created filter
        rd = ac.wc.CostReader("o/r", tempfile.mkdtemp(), 1000, fetch=fetch)
        try:
            out = ac.collect_repo(rd, D(2026, 11, 1), D(2026, 11, 2))
        finally:
            shutil.rmtree(rd.root, ignore_errors=True)
        self.assertEqual([r["date"] for r in out["records"]], [D(2026, 11, 1)])


class Buckets(unittest.TestCase):
    def test_day_and_week_keys(self):
        self.assertEqual(ac.bucket_key(D(2026, 11, 12), "day"), "2026-11-12")
        self.assertEqual(ac.bucket_key(D(2026, 11, 12), "week"), "2026-11-09")  # a Thursday, Monday 9th
        self.assertEqual(ac.bucket_key(D(2026, 11, 15), "week"), "2026-11-09")  # Sunday, same week
        self.assertEqual(ac.bucket_key(D(2026, 11, 16), "week"), "2026-11-16")

    def test_each_bucket_has_workflow_rows_and_a_total(self):
        rs = [rec([job(60)], name="ci", created="2026-11-09T01:00:00Z"),
              rec([job(120)], name="lint", created="2026-11-10T01:00:00Z"),
              rec([job(60)], name="ci", created="2026-11-16T01:00:00Z")]
        s = ac.summarise(rs, D(2026, 11, 9), D(2026, 11, 23), by="week")
        self.assertEqual(list(s["buckets"]), ["2026-11-09", "2026-11-16"])
        b = s["buckets"]["2026-11-09"]
        self.assertEqual((b["total"]["billed"], b["workflows"]["ci"]["billed"], b["workflows"]["lint"]["billed"]), (3, 1, 2))
        d = ac.summarise(rs, D(2026, 11, 9), D(2026, 11, 23), by="day")
        self.assertEqual(len(d["buckets"]), 3)
        self.assertEqual(ac.summarise(rs, D(2026, 11, 9), D(2026, 11, 23))["buckets"], {})

    def test_bucket_totals_sum_to_the_window_total(self):
        rs = [rec([job(60)], created=f"2026-11-{d:02d}T01:00:00Z") for d in range(9, 20)]
        s = ac.summarise(rs, D(2026, 11, 9), D(2026, 11, 23), by="week")
        self.assertEqual(sum(b["total"]["billed"] for b in s["buckets"].values()), s["total"]["billed"])


class Normalising(unittest.TestCase):
    def report(self, minutes, since, until, repo="o/r"):
        recs = [rec([job(60 * minutes)], created=f"{since.isoformat()}T01:00:00Z")]
        return ac.build_report({repo: {"private": True, "records": recs, "unread": 0, "in_flight": 0, "partial": []}},
                               since, until)

    def test_per_day_divides_by_window_length(self):
        a = self.report(30, D(2026, 11, 1), D(2026, 12, 1))
        b = self.report(30, D(2026, 12, 1), D(2026, 12, 11))
        c = ac.compare_reports(a, b)
        self.assertEqual(c["total"]["billed"]["delta"], 0)
        self.assertEqual(c["total"]["billed_per_day"]["a"], 1.0)
        self.assertEqual(c["total"]["billed_per_day"]["b"], 3.0)
        self.assertEqual(c["total"]["billed_per_day"]["pct"], 200.0)

    def test_delta_and_pct(self):
        c = ac.compare_reports(self.report(10, D(2026, 11, 1), D(2026, 11, 11)), self.report(5, D(2026, 12, 1), D(2026, 12, 11)))
        self.assertEqual(c["repos"]["o/r"]["billed"], {"a": 10, "b": 5, "delta": -5, "pct": -50.0})

    def test_like_for_like_trims_to_the_shorter_window(self):
        a, b = ac.trim_like_for_like((D(2026, 11, 1), D(2026, 12, 1)), (D(2026, 12, 1), D(2026, 12, 18)))
        self.assertEqual((a, b), ((D(2026, 11, 1), D(2026, 11, 18)), (D(2026, 12, 1), D(2026, 12, 18))))

    def test_blocked_days_give_a_per_open_day_rate(self):
        blk = ac.blocked_days(["o:2026-11-18:2026-12-01"], "o/r")
        self.assertEqual(len(blk), 13)
        self.assertEqual(ac.blocked_days(["o:2026-11-18:2026-12-01"], "other/r"), set())
        s = ac.summarise([], D(2026, 11, 1), D(2026, 12, 1), blocked=blk)
        self.assertEqual((s["days"], s["open_days"]), (30, 17))

    def test_main_compare_end_to_end(self):
        def fetch(path):
            if path == "repos/o/r":
                return {"private": True}
            if "/jobs" in path:
                return {"jobs": [job(120)]}
            m = re.search(r"created=(\d{4}-\d\d-\d\d)", path)
            day = m.group(1)
            return {"total_count": 1, "workflow_runs": [run(int(day.replace("-", "")), created=f"{day}T10:00:00Z")]}
        tmp = tempfile.mkdtemp()
        try:
            out = Path(tmp) / "o.json"
            ac.main(["--repo", "o/r", "--compare", "2026-11-01:2026-11-04", "2026-12-01:2026-12-03", "--like-for-like",
                     "--cache", tmp, "--json", str(out), "--quiet"], fetch=fetch)
            c = json.loads(out.read_text())
        finally:
            shutil.rmtree(tmp, ignore_errors=True)
        self.assertEqual((c["a"]["days"], c["b"]["days"]), (2, 2))
        self.assertEqual(c["total"]["billed"]["a"], 4)


if __name__ == "__main__":
    unittest.main()
