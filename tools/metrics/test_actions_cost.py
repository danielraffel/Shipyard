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


class ApiBudget(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.calls = []
        self.runs = [run(i, created="2026-11-01T10:00:00Z") for i in range(1, 9)]

    def fetch(self, path):
        self.calls.append(path)
        if path == "repos/o/r":
            return {"private": True}
        if "/jobs" in path:
            return {"jobs": [job(60)]}
        return {"total_count": len(self.runs), "workflow_runs": self.runs}

    def collect(self, **kw):
        rd = ac.ActionsReader("o/r", self.tmp, 1000, fetch=kw.pop("fetch", self.fetch))
        return ac.collect_repo(rd, D(2026, 11, 1), D(2026, 11, 2), **kw)

    def job_calls(self):
        return [c for c in self.calls if "/jobs" in c]

    def test_cache_hit_makes_no_job_call_and_is_private(self):
        self.assertEqual(len(self.collect()["records"]), 8)
        self.assertEqual(len(self.job_calls()), 8)
        self.calls.clear()
        self.assertEqual(len(self.collect()["records"]), 8)
        self.assertEqual(self.job_calls(), [])
        f = next(Path(self.tmp).rglob("*.json"))
        self.assertEqual(f.stat().st_mode & 0o777, 0o600)
        self.assertEqual(f.parent.stat().st_mode & 0o777, 0o700)

    def test_in_progress_run_is_read_again(self):
        self.runs = [run(1, status="in_progress", conclusion=None, created="2026-11-01T10:00:00Z")]
        self.collect()
        self.collect()
        self.assertEqual(len(self.job_calls()), 2)

    def test_floor_stops_the_run_with_a_marker(self):
        out = self.collect(workers=1, budget=ac.Budget(lambda: 500, 1000))
        self.assertEqual(self.job_calls(), [])
        self.assertEqual(self.calls, ["repos/o/r"])  # not even the listing is read
        self.assertTrue(any("STOPPED" in p for p in out["partial"]))

    def test_floor_is_rechecked_and_stops_midway(self):
        self.runs = [run(i, created="2026-11-01T10:00:00Z") for i in range(1, 2 * ac.RECHECK_EVERY + 20)]
        left = iter([5000, 5000, 100])  # listing check, first job check, then under the floor
        out = self.collect(workers=1, budget=ac.Budget(lambda: next(left), 1000))
        n = len(self.job_calls())
        self.assertTrue(0 < n < len(self.runs), n)
        self.assertGreater(out["unread"], 0)
        self.assertTrue(any("STOPPED" in p for p in out["partial"]))

    def test_concurrency_never_exceeds_three(self):
        import threading
        import time
        lock, state = threading.Lock(), {"now": 0, "max": 0}

        def slow(path):
            if "/jobs" not in path:
                return self.fetch(path)
            with lock:
                state["now"] += 1
                state["max"] = max(state["max"], state["now"])
            time.sleep(0.03)
            with lock:
                state["now"] -= 1
            return {"jobs": [job(60)]}
        self.collect(fetch=slow, workers=16)
        self.assertEqual(state["max"], 3)


class Retry(unittest.TestCase):
    def test_a_dropped_read_is_tried_again(self):
        n = {"c": 0}

        def fetch(path):
            n["c"] += 1
            if n["c"] < 3:
                raise ac.pm.ReadError("reset")
            return {"ok": 1}
        ac.time.sleep, real = (lambda s: None), ac.time.sleep
        try:
            rd = ac.ActionsReader("o/r", tempfile.mkdtemp(), 100, fetch=fetch)
            self.assertEqual(rd.get("x"), {"ok": 1})
        finally:
            ac.time.sleep = real


class AllPrivate(unittest.TestCase):
    def test_listing_mints_the_token_for_the_owners_anchor(self):
        seen = {}

        class P:
            returncode, stdout, stderr = 0, '{"repositories": []}', ""

        def fake(argv, **kw):
            seen["env"] = kw.get("env", {}).get("GH_REPO")
            return P()
        real, ac.subprocess.run = ac.subprocess.run, fake
        try:
            ac.list_private("Generous-Corp")
        finally:
            ac.subprocess.run = real
        self.assertEqual(seen["env"], "Generous-Corp/pulp")

    def test_list_private_paginates_and_keeps_only_private_repos_of_the_owner(self):
        pages = {1: [{"full_name": f"o/p{i}", "private": True} for i in range(99)] + [{"full_name": "o/pub", "private": False}],
                 2: [{"full_name": "o/last", "private": True}, {"full_name": "x/other", "private": True}]}
        got, skipped = ac.list_private("o", "o/anchor", lambda p: {"repositories": pages[int(p.rsplit("page=", 1)[1])]})
        self.assertEqual(skipped, [])
        self.assertEqual(len(got), 100)
        self.assertIn("o/last", got)
        self.assertNotIn("o/pub", got)
        self.assertNotIn("x/other", got)

    def test_ops_quota_repos_are_excluded_before_any_read(self):
        repos = [{"full_name": f"o/{n}", "private": True} for n in ("ops-quota-001", "ops-quota-12", "ops-quota-x", "real")]
        kept, skipped = ac.list_private("o", "o/a", lambda p: {"repositories": repos})
        self.assertEqual((kept, skipped), (["o/ops-quota-x", "o/real"], ["o/ops-quota-001", "o/ops-quota-12"]))
        kept, skipped = ac.list_private("o", "o/a", lambda p: {"repositories": repos}, exclude=())
        self.assertEqual(len(kept), 4)

    def test_discovered_repos_are_those_with_runs_and_not_on_the_known_list(self):
        runs = {"o/known": 1, "o/busy": 1, "o/idle": 0}

        def fetch(path):
            if path.startswith("installation/repositories"):
                return {"repositories": [{"full_name": r, "private": True} for r in runs]}
            repo = "/".join(path.split("/")[1:3])
            if path == f"repos/{repo}":
                return {"private": True}
            if "/jobs" in path:
                return {"jobs": [job(60)]}
            if "per_page=1&" in path or path.endswith("per_page=1"):
                return {"total_count": runs[repo], "workflow_runs": []}
            return {"total_count": 1, "workflow_runs": [run(7, created="2026-11-01T10:00:00Z")]}
        tmp = tempfile.mkdtemp()
        try:
            out = Path(tmp) / "o.json"
            ac.main(["--repo", "o/known", "--all-private", "o", "--anchor", "o/known", "--since", "2026-11-01",
                     "--until", "2026-11-02", "--cache", tmp, "--json", str(out), "--quiet"],
                    fetch=fetch, rate=lambda r: 9999)
            rep = json.loads(out.read_text())
        finally:
            shutil.rmtree(tmp, ignore_errors=True)
        self.assertEqual(rep["discovered"], ["o/busy"])
        self.assertEqual(sorted(rep["repos"]), ["o/busy", "o/known"])


def item(day, repo, sku, qty, net, unit="Minutes", product="actions"):
    return {"date": f"{day}T00:00:00Z", "product": product, "sku": sku, "quantity": qty, "unitType": unit,
            "grossAmount": net * 2, "netAmount": net, "repositoryName": repo}


class Billing(unittest.TestCase):
    def fetch(self, path):
        m = re.search(r"year=(\d+)&month=(\d+)", path)
        self.paths.append(path)
        return {"usageItems": [
            item("2026-11-02", "gm", "Actions Windows", 100, 0.8), item("2026-11-02", "gm", "Actions storage", 5, 0.1, unit="GigabyteHours"),
            item("2026-11-30", "gm", "Actions Linux", 50, 0.4), item("2026-11-03", "forge", "Actions macOS 3-core", 10, 0.8),
            item("2026-11-04", "gm", "Copilot", 9, 9.0, product="copilot"),
            item("2026-12-01", "gm", "Actions Linux", 7, 0.5)]}

    def report(self, since, until, by=None):
        self.paths = []
        items = ac.billing_items("o", since, until, self.fetch)
        return ac.billing_report(items, since, until, by)

    def test_only_minutes_of_actions_inside_the_window_count(self):
        r = self.report(D(2026, 11, 1), D(2026, 12, 1))
        self.assertEqual(r["total"]["minutes"], 160)
        self.assertAlmostEqual(r["total"]["net"], 2.0)
        self.assertEqual(list(r["repos"]), ["gm", "forge"])  # biggest net first
        self.assertEqual(self.paths, ["organizations/o/settings/billing/usage?year=2026&month=11"])

    def test_a_window_over_two_months_reads_both(self):
        r = self.report(D(2026, 11, 30), D(2026, 12, 2))
        self.assertEqual(len(self.paths), 2)
        self.assertEqual(round(r["repos"]["gm"]["minutes"]), 114)  # two fetches each return 30 Nov and 1 Dec

    def test_by_day_buckets_and_skus(self):
        r = self.report(D(2026, 11, 1), D(2026, 12, 1), by="day")
        self.assertEqual(list(r["repos"]["gm"]["buckets"]), ["2026-11-02", "2026-11-30"])
        self.assertEqual(r["repos"]["gm"]["skus"]["Actions Windows"]["minutes"], 100)

    def test_estimate_is_checked_against_billing(self):
        b = self.report(D(2026, 11, 1), D(2026, 12, 1))
        est = {"repos": {"o/gm": {"total": {"billed": 130}}, "o/quiet": {"total": {"billed": 0}}, "o/err": {"error": "x"}}}
        c = ac.check_estimate(b, est)
        self.assertEqual(c, {"o/gm": {"billing_minutes": 150.0, "estimate_minutes": 130, "difference": -20.0, "billing_net": 1.2}})

    def test_main_reads_the_billing_report_and_checks_the_estimate(self):
        self.paths = []
        tmp = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        out = Path(tmp) / "o.json"
        ac.main(["--billing-org", "o", "--anchor", "o/x", "--since", "2026-11-01", "--until", "2026-12-01", "--by", "day",
                 "--cache", tmp, "--json", str(out), "--quiet"], billing_read=self.fetch)
        b = json.loads(out.read_text())["billing"]
        self.assertEqual(b["org"], "o")
        self.assertEqual(round(b["total"]["minutes"]), 160)

    def test_check_skips_repos_of_other_owners(self):
        b = self.report(D(2026, 11, 1), D(2026, 12, 1))
        est = {"repos": {"o/gm": {"total": {"billed": 1}}, "other/x": {"total": {"billed": 50}}}}
        self.assertEqual(list(ac.check_estimate(b, est, "o")), ["o/gm"])

    def test_compare_has_billing_deltas_per_day(self):
        a = ac.build_report({}, D(2026, 11, 1), D(2026, 11, 11))
        b = ac.build_report({}, D(2026, 12, 1), D(2026, 12, 6))
        a["billing"] = ac.billing_report([dict(item("2026-11-02", "gm", "Actions Linux", 100, 10.0), day=D(2026, 11, 2))], D(2026, 11, 1), D(2026, 11, 11))
        b["billing"] = ac.billing_report([dict(item("2026-12-02", "gm", "Actions Linux", 50, 5.0), day=D(2026, 12, 2))], D(2026, 12, 1), D(2026, 12, 6))
        c = ac.compare_reports(a, b)["billing"]["gm"]
        self.assertEqual(c["net"]["delta"], -5.0)
        self.assertEqual((c["net_per_day"]["a"], c["net_per_day"]["b"]), (1.0, 1.0))


class BillingCsv(unittest.TestCase):
    HEAD = '"date","product","sku","quantity","unit_type","applied_cost_per_quantity","gross_amount","discount_amount","net_amount","username","organization","repository","workflow_path","cost_center_name"\n'

    def write(self, rows):
        d = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, d, ignore_errors=True)
        f = Path(d) / "u.csv"
        f.write_text("\ufeff" + self.HEAD + "".join(rows), encoding="utf-8")
        return str(f)

    def row(self, day, qty, net, repo="gm", wf=".github/workflows/win.yml", unit="minutes", product="actions"):
        return f'"{day}","{product}","actions_windows","{qty}","{unit}","0.01","{net * 2}","{net}","{net}","u","o","{repo}","{wf}",""\n'

    def test_reads_minutes_in_window_with_workflow_path(self):
        f = self.write([self.row("2026-11-02", 100, 0.8), self.row("2026-11-02", 5, 0, unit="gigabyte-hours"),
                        self.row("2026-12-01", 9, 1), self.row("2026-11-03", 50, 0.4, wf=".github/workflows/lin.yml")])
        items = ac.billing_csv_items(f, D(2026, 11, 1), D(2026, 12, 1))
        self.assertEqual(len(items), 2)
        r = ac.billing_report(items, D(2026, 11, 1), D(2026, 12, 1))
        self.assertEqual(r["repos"]["gm"]["workflows"][".github/workflows/win.yml"]["minutes"], 100)
        self.assertAlmostEqual(r["total"]["net"], 1.2)

    def test_per_workflow_check_against_the_estimate(self):
        f = self.write([self.row("2026-11-02", 100, 0.8)])
        b = ac.billing_report(ac.billing_csv_items(f, D(2026, 11, 1), D(2026, 12, 1)), D(2026, 11, 1), D(2026, 12, 1))
        est = {"repos": {"o/gm": {"total": {"billed": 90}, "by_path": {".github/workflows/win.yml": 90}}}}
        w = ac.check_estimate(b, est)["o/gm"]["workflows"][".github/workflows/win.yml"]
        self.assertEqual((w["billing_minutes"], w["estimate_minutes"]), (100.0, 90))

    def test_run_path_loses_its_ref_suffix(self):
        r = ac.run_record(dict(run(), path=".github/workflows/ci.yml@refs/heads/main"), [job(60)], True)
        self.assertEqual(r["path"], ".github/workflows/ci.yml")


if __name__ == "__main__":
    unittest.main()
