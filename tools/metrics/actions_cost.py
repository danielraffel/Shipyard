#!/usr/bin/env python3
"""Billed GitHub Actions minutes per repository and workflow, the way GitHub bills them, for one window or two.

Run as `python3 -I tools/metrics/actions_cost.py --repo OWNER/REPO --since 2026-11-01 --until 2026-12-01`.
Standard library only. Read-only: every call is a GitHub GET through `ghread` (Generous-Corp) or `ghapp` (others).
Definitions live in docs/metrics.md ("Billed Actions minutes").

  actions_cost.py --repo R [--repo R ...] --since D --until D [--by day|week] [--blocked OWNER:D:D ...]
                  [--json OUT] [--cache DIR] [--read-cap N] [--workers N]
  actions_cost.py --repo R ... --compare SINCE:UNTIL SINCE:UNTIL [--like-for-like] [--json OUT]

`--until` is exclusive. A run belongs to the window by its `created_at` UTC date. A job is billed only when its
repository is private and it ran on a GitHub-hosted runner; each billed job is rounded up to a whole minute, and the
multiplied figure applies GitHub's per-minute rate by runner OS (Linux x1, Windows x2, macOS x10; larger runners
carry other rates and are counted at their OS rate).

Credit: the per-job rounding and the per-workflow columns (minutes per run, what the same work would bill as one
job, failed or cancelled minutes) come from skills/gha-cost/measure.py in CloudYeti's gha-cost (MIT). That script
bills self-hosted jobs and has no end date; this one does not. The notice that goes with the source:

    MIT License. Copyright (c) 2026 CloudYeti. Permission is hereby granted, free of charge, to any person
    obtaining a copy of this software and associated documentation files, to deal in the software without
    restriction, subject to the copyright notice and this permission notice being included in all copies or
    substantial portions of the software. THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND.

A run whose jobs were not read (read cap, error) or had not finished is counted under `unread` / `in_flight` and
never as zero minutes silently.
"""
from __future__ import annotations

import argparse
import collections
import datetime as dt
import json
import math
import os
import re
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor

SCHEMA = "shipyard-actions-cost/v1"
UTC = dt.timezone.utc
LIST_PAGES = 10  # the search cap is 1,000 results per query, 100 a page
JOB_PAGES = 5
DEFAULT_READ_CAP = 20000
MAX_WORKERS = 3  # the shared App budget is the scarce thing: never more than three reads in flight
DEFAULT_FLOOR = 1000  # stop, with a partial marker, when fewer API calls than this remain
DEFAULT_EXCLUDE = (r"^ops-quota-\d+$",)  # quota-raising repos that hold nothing: no read is spent on them
RECHECK_EVERY = 50  # re-read the rate limit after this many job reads
MULTIPLIER = {"linux": 1, "windows": 2, "macos": 10}
JOB_FIELDS = ("id", "name", "status", "conclusion", "started_at", "completed_at", "labels", "runner_name",
              "runner_group_name", "run_attempt")
RUN_FIELDS = ("id", "name", "path", "event", "status", "conclusion", "created_at", "run_attempt")


def _pr_metrics():
    here = os.path.dirname(os.path.abspath(__file__))
    if here not in sys.path:
        sys.path.insert(0, here)
    import workflow_cost
    return workflow_cost


wc = _pr_metrics()
pm = wc.pm


# ------------------------------------------------------------------ the billing rules
def parse_time(s):
    return dt.datetime.fromisoformat(s.replace("Z", "+00:00")) if s else None


def is_hosted(job):
    """GitHub-hosted unless the job ran on a self-hosted runner: the `self-hosted` label, or a runner group named
    `Default` (the group every self-hosted runner starts in). Hosted runners sit in `GitHub Actions` or in a
    named larger-runner group; those are billed."""
    labels = [str(x).lower() for x in (job.get("labels") or [])]
    if "self-hosted" in labels:
        return False
    return (job.get("runner_group_name") or "") != "Default"


def runner_os(job):
    labels = " ".join(str(x).lower() for x in (job.get("labels") or []))
    for key in ("macos", "windows"):
        if key in labels:
            return key
    return "linux"


def job_seconds(job):
    """Seconds the job ran, or 0 when it was skipped, never started or has not finished."""
    if job.get("conclusion") == "skipped":
        return 0.0
    s, e = parse_time(job.get("started_at")), parse_time(job.get("completed_at"))
    if not s or not e:
        return 0.0
    return max(0.0, (e - s).total_seconds())


def job_minutes(job, private):
    """(billed raw minutes, billed multiplied minutes, seconds) of one job. Zero unless private and hosted."""
    secs = job_seconds(job)
    if not private or not is_hosted(job) or secs <= 0:
        return 0, 0, secs
    m = math.ceil(secs / 60)
    return m, m * MULTIPLIER[runner_os(job)], secs


def run_record(run, jobs, private):
    """One run reduced to what the report adds up."""
    billed = mult = 0
    billed_secs = 0.0
    no_runner = False
    for j in jobs:
        m, x, secs = job_minutes(j, private)
        billed += m
        mult += x
        if m:
            billed_secs += secs
        if j.get("conclusion") != "skipped" and not j.get("runner_name") and j.get("status") == "completed":
            no_runner = True
    failed = run.get("conclusion") in ("failure", "cancelled")
    return {
        "path": (run.get("path") or "").split("@")[0], "workflow": run.get("name") or "(unnamed)", "event": run.get("event") or "unknown",
        "date": parse_time(run["created_at"]).astimezone(UTC).date(),
        "billed": billed, "mult": mult, "one_job": math.ceil(billed_secs / 60) if billed else 0,
        "wasted": billed if failed else 0, "wasted_mult": mult if failed else 0, "no_runner": no_runner,
    }


# ------------------------------------------------------------------ aggregation
def acc_new():
    return {"runs": 0, "billed": 0, "mult": 0, "one_job": 0, "wasted": 0, "wasted_mult": 0, "no_runner_runs": 0,
            "events": {}}


def acc_add(a, r):
    a["runs"] += 1
    for k in ("billed", "mult", "one_job", "wasted", "wasted_mult"):
        a[k] += r[k]
    a["no_runner_runs"] += 1 if r["no_runner"] else 0
    a["events"][r["event"]] = a["events"].get(r["event"], 0) + 1


def acc_merge(a, b):
    for k in ("runs", "billed", "mult", "one_job", "wasted", "wasted_mult", "no_runner_runs"):
        a[k] += b[k]
    for e, n in b["events"].items():
        a["events"][e] = a["events"].get(e, 0) + n


def bucket_key(d, by):
    """The bucket a UTC date falls in: its own date for `day`, the Monday of its ISO week for `week`."""
    if by == "week":
        return (d - dt.timedelta(days=d.weekday())).isoformat()
    return d.isoformat()


def date_range(since, until):
    d = since
    while d < until:
        yield d
        d += dt.timedelta(days=1)


def summarise(records, since, until, by=None, blocked=()):
    """Totals, per-workflow rows and (with `by`) per-bucket rows with a total, for run records in [since, until).
    `blocked` is a set of dates on which the repository could not run hosted jobs."""
    ndays = (until - since).days
    blocked = set(blocked)
    open_days = sum(1 for d in date_range(since, until) if d not in blocked)
    total, wfs, buckets, by_path = acc_new(), {}, {}, {}
    for r in records:
        if not since <= r["date"] < until:
            continue
        if r.get("path"):
            by_path[r["path"]] = by_path.get(r["path"], 0) + r["billed"]
        acc_add(total, r)
        acc_add(wfs.setdefault(r["workflow"], acc_new()), r)
        if by:
            b = buckets.setdefault(bucket_key(r["date"], by), {"total": acc_new(), "workflows": {}})
            acc_add(b["total"], r)
            acc_add(b["workflows"].setdefault(r["workflow"], acc_new()), r)
    return {"days": ndays, "open_days": open_days, "total": total, "workflows": wfs, "by_path": by_path,
            "buckets": dict(sorted(buckets.items()))}


def per_day(minutes, days):
    return round(minutes / days, 2) if days else 0.0


# ------------------------------------------------------------------ reading
class ActionsReader(wc.CostReader):
    """The cost Reader with its cache kept private: directories 0700, files 0600."""

    def get(self, path, tries=3):
        """A read that survives a dropped connection: two more tries, two seconds apart."""
        for n in range(tries):
            try:
                return super().get(path)
            except pm.ReadError:
                if n == tries - 1:
                    raise
                time.sleep(2)

    def save(self, kind, name, data):
        d = os.path.join(self.root, kind)
        try:
            os.makedirs(d, mode=0o700, exist_ok=True)
            tmp = os.path.join(d, f"{name}.json.tmp")
            fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
            with os.fdopen(fd, "w") as fh:
                json.dump(data, fh)
            os.replace(tmp, os.path.join(d, f"{name}.json"))
        except OSError:
            pass  # a cache that cannot be written only costs a re-read


def read_fetch(repo):
    """The reader for `repo`: ghread for Generous-Corp, ghapp otherwise. Where ghread cannot mint a token for a
    Generous-Corp repo (the reader App is not installed on it) the read falls back to ghapp, and stays there."""
    primary, app, state = pm.gh_runner(repo), pm.gh_runner("app/" + repo), {"app": False}

    def fetch(path):
        if state["app"] or not repo.startswith("Generous-Corp/"):
            return app(path)
        try:
            return primary(path)
        except pm.ReadError as e:
            if "mint" not in str(e):
                raise
            state["app"] = True
            return app(path)
    return fetch


APP_ANCHOR = {"danielraffel": "danielraffel/Shipyard", "Generous-Corp": "Generous-Corp/pulp"}


def list_private(owner, anchor=None, run=None, exclude=DEFAULT_EXCLUDE):
    """(kept, excluded): every private repository of `owner` the Shipyard App can see, from its installation
    listing, less those whose name matches an `exclude` pattern."""
    anchor = anchor or APP_ANCHOR.get(owner)
    if not anchor:
        raise ValueError(f"no anchor repository known for {owner}; pass --anchor OWNER/REPO")
    run = run or billing_fetch(owner, anchor)  # GH_REPO names the installation the token is minted for
    out, page = [], 1
    while True:
        d = run(f"installation/repositories?per_page=100&page={page}")
        items = d.get("repositories") if isinstance(d, dict) else None
        if not isinstance(items, list):
            raise pm.ReadError("unexpected shape")
        out += [x["full_name"] for x in items if x.get("private") and x["full_name"].split("/")[0] == owner]
        if len(items) < 100:
            skip = [r for r in out if any(re.search(p, r.split("/", 1)[1]) for p in exclude)]
            return sorted(set(out) - set(skip)), sorted(skip)
        page += 1


def has_runs(rd, since, until):
    """One cheap read: the number of runs created in [since, until)."""
    last = until - dt.timedelta(days=1)
    d = rd.get(f"actions/runs?created={since}..{last}&per_page=1")
    if not isinstance(d, dict) or "total_count" not in d:
        raise pm.ReadError("unexpected shape")
    return int(d["total_count"])


# ------------------------------------------------------------------ GitHub's own billing report
def billing_fetch(org, anchor=None):
    """The org billing-usage reader: the App token minted for `anchor`, since the endpoint names no repository."""
    anchor = anchor or APP_ANCHOR.get(org)
    if not anchor:
        raise ValueError(f"no anchor repository known for {org}; pass --anchor OWNER/REPO")

    def run(path):
        try:
            p = subprocess.run(["ghapp", "api", path], capture_output=True, text=True, timeout=60,
                               env=dict(os.environ, GH_REPO=anchor))
        except (OSError, subprocess.TimeoutExpired) as e:
            raise pm.ReadError(f"ghapp: {type(e).__name__}") from e
        if p.returncode != 0:
            raise pm.ReadError(f"ghapp exit {p.returncode}: {(p.stdout + p.stderr).strip()[:120]}")
        return json.loads(p.stdout)
    return run


def billing_items(org, since, until, fetch):
    """Billed-minute items of `org` dated in [since, until): one read per calendar month the window touches."""
    out, months = [], sorted({(d.year, d.month) for d in date_range(since, until)})
    for y, m in months:
        d = fetch(f"organizations/{org}/settings/billing/usage?year={y}&month={m}")
        items = d.get("usageItems") if isinstance(d, dict) else None
        if not isinstance(items, list):
            raise pm.ReadError("unexpected shape")
        for i in items:
            day = parse_time(i["date"]).astimezone(UTC).date()
            if since <= day < until and i.get("product") == "actions" and i.get("unitType") == "Minutes":
                out.append(dict(i, day=day))
    return out


def billing_csv_items(path, since, until):
    """Items from GitHub's downloaded usage report (the CSV with a workflow_path column), in the shape the API
    returns, plus `workflow_path`. Rows outside [since, until), or not Actions minutes, are dropped."""
    import csv
    out = []
    with open(path, newline="", encoding="utf-8-sig") as fh:
        for r in csv.DictReader(fh):
            day = dt.date.fromisoformat(r["date"][:10])
            if not since <= day < until or r.get("product") != "actions" or r.get("unit_type") != "minutes":
                continue
            out.append({"day": day, "product": "actions", "unitType": "Minutes", "sku": r["sku"],
                        "quantity": float(r["quantity"]), "grossAmount": float(r["gross_amount"]),
                        "netAmount": float(r["net_amount"]), "repositoryName": r["repository"],
                        "workflow_path": r.get("workflow_path") or "", "organizationName": r.get("organization")})
    return out


def bill_new():
    return {"minutes": 0.0, "gross": 0.0, "net": 0.0, "skus": {}}


def bill_add(a, i):
    for k, f in (("minutes", "quantity"), ("gross", "grossAmount"), ("net", "netAmount")):
        a[k] += i.get(f) or 0
    sk = a["skus"].setdefault(i["sku"], {"minutes": 0.0, "net": 0.0})
    sk["minutes"] += i.get("quantity") or 0
    sk["net"] += i.get("netAmount") or 0


def billing_report(items, since, until, by=None):
    """Per-repository minutes, gross and net dollars by SKU (and by day or week), and a total."""
    repos, total = {}, bill_new()
    for i in items:
        name = i.get("repositoryName") or "(org)"
        r = repos.setdefault(name, dict(bill_new(), buckets={}, workflows={}))
        bill_add(r, i)
        if i.get("workflow_path"):
            w = r["workflows"].setdefault(i["workflow_path"], {"minutes": 0.0, "net": 0.0})
            w["minutes"] += i.get("quantity") or 0
            w["net"] += i.get("netAmount") or 0
        bill_add(total, i)
        if by:
            bill_add(r["buckets"].setdefault(bucket_key(i["day"], by), bill_new()), i)
    for r in repos.values():
        r["buckets"] = dict(sorted(r["buckets"].items()))
    return {"days": (until - since).days, "repos": dict(sorted(repos.items(), key=lambda kv: -kv[1]["net"])),
            "total": total}


def check_estimate(billing, estimate, org=None):
    """Per repository: GitHub's billed minutes next to this script's run-based estimate. Only repos of the org
    the billing report covers (`org/`) are checked."""
    rows = {}
    for full, s in estimate["repos"].items():
        name = full.split("/", 1)[1]
        if org and full.split("/", 1)[0] != org:
            continue  # the billing report does not cover this owner
        if "total" not in s or name not in billing["repos"] and not s["total"]["billed"]:
            continue
        b = billing["repos"].get(name, {"minutes": 0.0, "net": 0.0})
        e = s["total"]["billed"]
        rows[full] = {"billing_minutes": round(b["minutes"], 1), "estimate_minutes": e,
                      "difference": round(e - b["minutes"], 1), "billing_net": round(b["net"], 2)}
        bw, ew = b.get("workflows") or {}, s.get("by_path") or {}
        if bw:
            rows[full]["workflows"] = {
                w: {"billing_minutes": round(bw.get(w, {"minutes": 0})["minutes"], 1), "estimate_minutes": ew.get(w, 0),
                    "billing_net": round(bw.get(w, {"net": 0})["net"], 2)}
                for w in sorted(set(bw) | set(ew), key=lambda k: -bw.get(k, {"net": 0})["net"]) if w in bw}
    return rows


def rate_remaining(repo):
    """Core API calls left in the bucket that reads `repo`: ghread for Generous-Corp, else the App. None if unknown."""
    argvs = [["ghapp", "api", "rate_limit"]]
    if repo.startswith("Generous-Corp/"):
        argvs.insert(0, ["ghread", "api", "rate_limit", "--repo", repo])
    for argv in argvs:
        try:
            p = subprocess.run(argv, capture_output=True, text=True, timeout=30)
            if p.returncode == 0:
                return int(json.loads(p.stdout)["resources"]["core"]["remaining"])
        except (OSError, ValueError, KeyError, TypeError, subprocess.TimeoutExpired):
            pass
    return None


class Budget:
    """Stops reading when the API headroom drops under `floor`. The rate limit is read at the start and again every
    RECHECK_EVERY checks; once under the floor it stays stopped. An unreadable limit does not stop the run."""

    def __init__(self, read, floor):
        self.read, self.floor, self.stopped, self.left = read, floor, False, None
        self.n, self.lock = 0, threading.Lock()

    def ok(self):
        with self.lock:
            if self.stopped:
                return False
            if self.n % RECHECK_EVERY == 0:
                self.left = self.read()
                if self.left is not None and self.left < self.floor:
                    self.stopped = True
            self.n += 1
            return not self.stopped


def list_range(rd, lo, hi):
    """Runs created in [lo, hi] (datetimes). A range whose total is over the 1,000-result search cap is split in
    half. Returns (runs, complete)."""
    q = f"actions/runs?created={lo:%Y-%m-%dT%H:%M:%SZ}..{hi:%Y-%m-%dT%H:%M:%SZ}"
    runs, total = [], None
    for page in range(1, LIST_PAGES + 1):
        d = rd.get(f"{q}&per_page=100&page={page}")
        items = d.get("workflow_runs") if isinstance(d, dict) else None
        if not isinstance(items, list):
            raise pm.ReadError("unexpected shape")
        total = d.get("total_count")
        runs += [{k: x.get(k) for k in RUN_FIELDS} for x in items]
        if len(items) < 100:
            break
    if total is None or len(runs) >= total:
        return runs, True
    if hi - lo <= dt.timedelta(seconds=1):
        return runs, False
    mid = (lo + (hi - lo) / 2).replace(microsecond=0)
    a, ca = list_range(rd, lo, mid)
    b, cb = list_range(rd, mid + dt.timedelta(seconds=1), hi)
    return a + b, ca and cb


def run_jobs(rd, run):
    """(jobs, complete), every attempt. The jobs of a completed run are cached for good."""
    cached = rd.load("ajobs", str(run["id"]))
    if cached is not None and max([j.get("run_attempt") or 1 for j in cached] or [1]) >= (run.get("run_attempt") or 1):
        return cached, True
    items, complete = rd.pages(f"actions/runs/{run['id']}/jobs?filter=all", key="jobs", max_pages=JOB_PAGES)
    jobs = [{k: x.get(k) for k in JOB_FIELDS} for x in items]
    if complete and run.get("status") == "completed":
        rd.save("ajobs", str(run["id"]), jobs)
    return jobs, complete


def collect_repo(rd, since, until, workers=MAX_WORKERS, budget=None):
    """Read one repository. Returns {"private", "records", "unread", "in_flight", "partial": [reasons]} or
    {"error": reason} when the repository cannot be read."""
    try:
        info = rd.fetch(f"repos/{rd.repo}")
        private = bool(info["private"])
    except (pm.ReadError, KeyError, TypeError) as e:
        return {"error": str(e) or "unreadable"}
    out = {"private": private, "records": [], "unread": 0, "in_flight": 0, "partial": []}
    runs, seen = [], set()
    try:
        for d in date_range(since, until):
            if budget and not budget.ok():
                break
            lo = dt.datetime(d.year, d.month, d.day, tzinfo=UTC)
            got, complete = list_range(rd, lo, lo + dt.timedelta(hours=24, seconds=-1))
            if not complete:
                out["partial"].append(f"listing of {d} is over the search cap")
            for r in got:
                created = parse_time(r["created_at"]).astimezone(UTC).date()
                if r["id"] not in seen and since <= created < until:
                    seen.add(r["id"])
                    runs.append(r)
    except pm.Truncated:
        out["partial"].append("read cap reached while listing")
    except pm.ReadError as e:
        out["partial"].append(f"listing failed: {e}")
    if not private:  # public repositories bill nothing: count the runs, read no jobs
        out["records"] = [run_record(r, [], False) for r in runs]
        return out

    def one(r):
        try:
            if budget and rd.load("ajobs", str(r["id"])) is None and not budget.ok():
                return r, None
            return r, run_jobs(rd, r)
        except (pm.Truncated, pm.ReadError):
            return r, None

    with ThreadPoolExecutor(max(1, min(workers, MAX_WORKERS))) as pool:
        for r, res in pool.map(one, runs):
            if res is None or not res[1]:
                out["unread"] += 1
                if res is None:
                    continue
            if r.get("status") != "completed":
                out["in_flight"] += 1
            out["records"].append(run_record(r, res[0], private))
    if budget and budget.stopped:
        out["partial"].append(f"STOPPED: API headroom {budget.left} fell under the floor {budget.floor}; "
                              "re-run later with the same --cache to finish")
    if out["unread"]:
        out["partial"].append(f"{out['unread']} runs' jobs not read in full (cap or error); re-run with the same --cache")
    if out["in_flight"]:
        out["partial"].append(f"{out['in_flight']} runs not finished; their unfinished jobs count zero")
    return out


# ------------------------------------------------------------------ report
def parse_window(s):
    a, _, b = s.partition(":")
    since, until = dt.date.fromisoformat(a), dt.date.fromisoformat(b)
    if until <= since:
        raise ValueError(f"empty window {s}")
    return since, until


def blocked_days(specs, repo):
    """Dates in the OWNER:SINCE:UNTIL windows that apply to `repo`."""
    out = set()
    for s in specs:
        owner, _, rest = s.partition(":")
        if repo.split("/")[0] == owner:
            a, b = parse_window(rest)
            out.update(date_range(a, b))
    return out


def build_report(data, since, until, by=None, blocked_specs=()):
    """data: {repo: collect_repo result}. Returns the JSON-ready report."""
    repos, total, tot_open = {}, acc_new(), 0
    for repo, d in data.items():
        if "error" in d:
            repos[repo] = {"error": d["error"]}
            continue
        blk = blocked_days(blocked_specs, repo)
        s = summarise(d["records"], since, until, by, blk)
        s.update(private=d["private"], blocked_days=len(blk & set(date_range(since, until))), partial=d["partial"],
                 unread=d["unread"], in_flight=d["in_flight"])
        repos[repo] = s
        acc_merge(total, s["total"])
    return {"schema": SCHEMA, "window": {"since": since.isoformat(), "until": until.isoformat(),
                                          "days": (until - since).days, "until_exclusive": True},
            "by": by, "repos": repos, "total": total}


def row(label, a, days, open_days=None):
    n = a["runs"]
    ev = " ".join(f"{k}:{v}" for k, v in sorted(a["events"].items()))
    per_run = f"{a['billed'] / n:.1f}" if n else "0.0"
    return (f"  {label[:38]:38} {a['billed']:6} min  x{a['mult']:<6} {n:5} runs  {per_run:>5} min/run"
            f"  | one job {a['one_job']}  | failed/cancelled {a['wasted']}  | no runner {a['no_runner_runs']}"
            f"  | {ev}")


def render(rep):
    w = rep["window"]
    lines = [f"Billed Actions minutes {w['since']} to {w['until']} (exclusive), {w['days']} days"]
    for repo, s in rep["repos"].items():
        if "error" in s:
            lines.append(f"\n{repo}: UNREADABLE ({s['error']})")
            continue
        t = s["total"]
        note = "" if s["private"] else "  (public: nothing billed)"
        blk = f", {s['blocked_days']} days billing-blocked" if s["blocked_days"] else ""
        lines.append(f"\n{repo}{note}: {t['billed']} min raw, {t['mult']} multiplied; "
                     f"{per_day(t['billed'], s['days'])}/day over {s['days']} days"
                     f"{blk}, {per_day(t['billed'], s['open_days'])}/open day")
        for p in s["partial"]:
            lines.append(f"  PARTIAL: {p}")
        for name, a in sorted(s["workflows"].items(), key=lambda kv: -kv[1]["billed"]):
            lines.append(row(name, a, s["days"]))
        for key, b in s["buckets"].items():
            lines.append(f"  [{rep['by']} {key}]")
            for name, a in sorted(b["workflows"].items(), key=lambda kv: -kv[1]["billed"]):
                lines.append("  " + row(name, a, 1))
            lines.append("  " + row("TOTAL " + key, b["total"], 1))
    t = rep["total"]
    if rep.get("discovered"):
        lines.append("\nPrivate repos with runs NOT on the known list: " + ", ".join(rep["discovered"]))
    if rep.get("excluded") and rep["excluded"]["count"]:
        lines.append(f"Excluded without a read: {rep['excluded']['count']} repos matching "
                     + ", ".join(rep["excluded"]["patterns"]))
    if rep.get("unprobed"):
        lines.append("Not probed (headroom floor or read error): " + ", ".join(rep["unprobed"]))
    bl = rep.get("billing")
    if bl and "error" in bl:
        lines.append(f"\nGitHub billing report for {bl['org']}: UNAVAILABLE ({bl['error']})")
    elif bl:
        lines.append(f"\nGitHub billing report for {bl['org']} (ground truth): "
                     f"{bl['total']['minutes']:.0f} min, net ${bl['total']['net']:.2f}, gross ${bl['total']['gross']:.2f}")
        for name, r in bl["repos"].items():
            if r["minutes"] or r["net"]:
                sk = ", ".join(f"{k} {v['minutes']:.0f} min ${v['net']:.2f}" for k, v in sorted(r["skus"].items()) if v["minutes"])
                lines.append(f"  {name[:34]:34} {r['minutes']:8.0f} min  net ${r['net']:8.2f}  gross ${r['gross']:8.2f}  | {sk}")
                for key, b in r["buckets"].items():
                    lines.append(f"      [{rep['by']} {key}] {b['minutes']:.0f} min net ${b['net']:.2f}")
        for full, c in bl.get("check", {}).items():
            lines.append(f"  check {full}: billing {c['billing_minutes']} min, estimate {c['estimate_minutes']} min, "
                         f"difference {c['difference']:+}")
            for w, x in list((c.get("workflows") or {}).items())[:8]:
                lines.append(f"      {w[:46]:46} billing {x['billing_minutes']:8} min ${x['billing_net']:8.2f}  estimate {x['estimate_minutes']} min")
    lines.append(f"\nTOTAL {t['billed']} min raw, {t['mult']} multiplied, {t['runs']} runs")
    return "\n".join(lines)


def trim_like_for_like(a, b):
    """Shorten both windows to the shorter one's length, each keeping its start."""
    n = min((a[1] - a[0]).days, (b[1] - b[0]).days)
    return ((a[0], a[0] + dt.timedelta(days=n)), (b[0], b[0] + dt.timedelta(days=n)))


def delta(x, y):
    d = y - x
    return {"a": x, "b": y, "delta": d, "pct": round(100 * d / x, 1) if x else None}


def compare_reports(ra, rb):
    """Two reports side by side: totals and per-day for each repo and overall, with deltas."""
    da, db = ra["window"]["days"], rb["window"]["days"]
    rows = {}
    for repo in sorted(set(ra["repos"]) | set(rb["repos"])):
        sa, sb = ra["repos"].get(repo, {}), rb["repos"].get(repo, {})
        ta, tb = sa.get("total") or acc_new(), sb.get("total") or acc_new()
        rows[repo] = {"billed": delta(ta["billed"], tb["billed"]), "mult": delta(ta["mult"], tb["mult"]),
                      "billed_per_day": delta(per_day(ta["billed"], da), per_day(tb["billed"], db)),
                      "mult_per_day": delta(per_day(ta["mult"], da), per_day(tb["mult"], db)),
                      "runs": delta(ta["runs"], tb["runs"])}
    ta, tb = ra["total"], rb["total"]
    bill = {}
    ba, bb = ra.get("billing") or {}, rb.get("billing") or {}
    if "total" in ba and "total" in bb:
        for name in sorted(set(ba["repos"]) | set(bb["repos"])):
            x, y = ba["repos"].get(name, bill_new()), bb["repos"].get(name, bill_new())
            bill[name] = {"minutes": delta(round(x["minutes"], 1), round(y["minutes"], 1)),
                          "net": delta(round(x["net"], 2), round(y["net"], 2)),
                          "net_per_day": delta(per_day(x["net"], da), per_day(y["net"], db))}
        bill["TOTAL"] = {"minutes": delta(round(ba["total"]["minutes"], 1), round(bb["total"]["minutes"], 1)),
                         "net": delta(round(ba["total"]["net"], 2), round(bb["total"]["net"], 2)),
                         "net_per_day": delta(per_day(ba["total"]["net"], da), per_day(bb["total"]["net"], db))}
    return {"schema": SCHEMA + "-compare", "billing": bill, "a": ra["window"], "b": rb["window"], "repos": rows,
            "total": {"billed": delta(ta["billed"], tb["billed"]), "mult": delta(ta["mult"], tb["mult"]),
                      "billed_per_day": delta(per_day(ta["billed"], da), per_day(tb["billed"], db)),
                      "mult_per_day": delta(per_day(ta["mult"], da), per_day(tb["mult"], db)),
                      "runs": delta(ta["runs"], tb["runs"])}}


def render_compare(c):
    a, b = c["a"], c["b"]
    lines = [f"A {a['since']}..{a['until']} ({a['days']} d)   B {b['since']}..{b['until']} ({b['days']} d)",
             f"  {'':38} {'A min':>8} {'B min':>8} {'delta':>8} {'pct':>7} | {'A /day':>8} {'B /day':>8} {'delta':>8} {'pct':>7}"]
    for repo, r in list(c["repos"].items()) + [("TOTAL", c["total"])]:
        m, d = r["billed"], r["billed_per_day"]
        f = lambda p: "n/a" if p is None else f"{p:+.1f}%"
        lines.append(f"  {repo[:38]:38} {m['a']:8} {m['b']:8} {m['delta']:+8} {f(m['pct']):>7} | "
                     f"{d['a']:8} {d['b']:8} {d['delta']:+8.2f} {f(d['pct']):>7}")
    if c.get("billing"):
        lines.append("  GitHub billing report (ground truth): net dollars")
        for name, r in c["billing"].items():
            n, d = r["net"], r["net_per_day"]
            lines.append(f"  {name[:38]:38} {n['a']:8} {n['b']:8} {n['delta']:+8} {f(n['pct']):>7} | "
                         f"{d['a']:8} {d['b']:8} {d['delta']:+8.2f} {f(d['pct']):>7}")
    return "\n".join(lines)


def read_all(repos, since, until, a):
    data = {}
    for repo in repos:
        rd = ActionsReader(repo, a.cache, a.read_cap, fetch=a.fetch or read_fetch(repo))
        budget = Budget((lambda r=repo: a.rate(r)) if a.rate else (lambda r=repo: rate_remaining(r)), a.floor)
        data[repo] = collect_repo(rd, since, until, a.workers, budget)
    return data


def main(argv=None, fetch=None, rate=None, billing_read=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--repo", action="append", default=[], help="OWNER/NAME, repeatable; the known list")
    ap.add_argument("--all-private", action="append", default=[], metavar="OWNER",
                    help="also every private repo of OWNER the Shipyard App sees that has runs in the window; repeatable")
    ap.add_argument("--billing-org", metavar="ORG",
                    help="also read GitHub's own billing report for ORG (needs the App's org Administration read) and check the run-based estimate against it")
    ap.add_argument("--exclude", action="append", default=None, metavar="REGEX",
                    help="repo-name pattern --all-private skips without a read (default: ops-quota-NNN); repeatable")
    ap.add_argument("--billing-csv", metavar="FILE",
                    help="GitHub's downloaded usage report CSV (has workflow_path); used in place of --billing-org's API read, per-workflow check included")
    ap.add_argument("--anchor", help="OWNER/REPO the App token is minted for when listing an owner not built in")
    ap.add_argument("--since", help="first UTC day, YYYY-MM-DD")
    ap.add_argument("--until", help="end UTC day, exclusive")
    ap.add_argument("--compare", nargs=2, metavar="SINCE:UNTIL", help="two windows, side by side with deltas")
    ap.add_argument("--like-for-like", action="store_true", help="with --compare, trim both windows to the shorter length")
    ap.add_argument("--by", choices=("day", "week"), help="break the window into day or ISO-week buckets with a total each")
    ap.add_argument("--blocked", action="append", default=[], metavar="OWNER:SINCE:UNTIL",
                    help="days hosted jobs on this owner's private repos were refused for billing; marked, and a per-open-day rate is given")
    ap.add_argument("--json", help="write the report here")
    ap.add_argument("--cache", default=os.path.join(os.path.expanduser("~"), ".cache", "shipyard-actions-cost"))
    ap.add_argument("--read-cap", type=int, default=DEFAULT_READ_CAP)
    ap.add_argument("--workers", type=int, default=MAX_WORKERS, help=f"parallel job reads, at most {MAX_WORKERS}")
    ap.add_argument("--floor", type=int, default=DEFAULT_FLOOR, help="stop with a partial marker when fewer API calls remain")
    ap.add_argument("--quiet", action="store_true")
    a = ap.parse_args(argv)
    a.exclude = list(DEFAULT_EXCLUDE) if a.exclude is None else a.exclude
    a.fetch, a.rate, a.billing_read = fetch, rate, billing_read
    try:
        if a.compare:
            wins = [parse_window(x) for x in a.compare]
            if a.like_for_like:
                wins = list(trim_like_for_like(*wins))
        elif a.since and a.until:
            wins = [parse_window(f"{a.since}:{a.until}")]
        else:
            ap.error("give --since and --until, or --compare")
    except ValueError as e:
        ap.error(str(e))
    if not a.repo and not a.all_private and not a.billing_org and not a.billing_csv:
        ap.error("give --repo, --all-private or --billing-org")
    repos, extra, unprobed, excluded = list(a.repo), [], [], []
    if a.all_private:
        lo, hi = min(w[0] for w in wins), max(w[1] for w in wins)
        budget = Budget(lambda: rate_remaining(a.anchor or APP_ANCHOR.get(a.all_private[0], "danielraffel/Shipyard")), a.floor)
        for owner in a.all_private:
            names, skipped = list_private(owner, a.anchor, a.fetch, tuple(a.exclude))
            excluded += skipped
            for repo in names:
                if repo in repos:
                    continue
                if not budget.ok():
                    unprobed.append(repo)
                    continue
                rd = ActionsReader(repo, a.cache, a.read_cap, fetch=a.fetch or read_fetch(repo))
                try:
                    if has_runs(rd, lo, hi):
                        extra.append(repo)
                except (pm.ReadError, pm.Truncated):
                    unprobed.append(repo)
    reps = [build_report(read_all(repos + extra, s, u, a), s, u, a.by, a.blocked) for s, u in wins]
    for r, (s, u) in zip(reps, wins):
        r["known"], r["discovered"], r["unprobed"] = sorted(a.repo), sorted(extra), sorted(unprobed)
        r["excluded"] = {"patterns": list(a.exclude), "count": len(excluded), "repos": sorted(excluded)}
        if a.billing_org or a.billing_csv:
            try:
                if a.billing_csv:
                    items = billing_csv_items(a.billing_csv, s, u)
                else:
                    items = billing_items(a.billing_org, s, u, a.billing_read or billing_fetch(a.billing_org, a.anchor))
                r["billing"] = billing_report(items, s, u, a.by)
                org = a.billing_org or (items[0].get("organizationName") if items else None)
                r["billing"]["check"] = check_estimate(r["billing"], r, org)
            except (pm.ReadError, ValueError, OSError) as e:
                r["billing"] = {"error": str(e)}
            r["billing"]["org"] = a.billing_org or "csv:" + os.path.basename(a.billing_csv)
    out = compare_reports(*reps) if a.compare else reps[0]
    if a.compare:
        out["reports"] = reps
    if a.json:
        with open(a.json, "w") as fh:
            json.dump(out, fh, indent=1, default=str)
    if not a.quiet:
        print(render_compare(out) if a.compare else render(out))
    return 0


if __name__ == "__main__":
    sys.exit(main())
