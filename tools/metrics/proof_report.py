#!/usr/bin/env python3
"""Proof report: what the proof jobs of one repository did in any UTC window: ran in full, passed without it, no result.

  proof_report.py --repo OWNER/REPO --workflow build.yml --proof-job NAME --since 2026-01-01T10:00Z --until 2026-01-02T10:00Z
                  [--proof-minutes 5] [--branch main] [--cache DIR] [--read-cap N] [--json-out F] [--md-out F]

Run it with `python3 -I`. Standard library only, and every GitHub call is a read. It counts observed events and never
estimates a saving. A listing that could not be read leaves none of its figures behind.
Definitions live in docs/metrics.md ("Proof report").
"""
from __future__ import annotations

import argparse
import collections
import datetime as dt
import json
import math
import os
import pathlib
import re
import sys

SCHEMA = "shipyard-proof-report/v1"
EVENTS = ("pull_request", "merge_group", "push")
GROUP_RE = re.compile(r"^gh-readonly-queue/(.+)/pr-\d+-[0-9a-f]{40}$")
RED = {"failure", "timed_out", "startup_failure"}
JOB_COUNTS = ("proof_ran", "passed_without_proof", "no_result", "unfinished_jobs")
RUN_COUNTS = ("runs", "runs_without_proof_job", "unfinished_runs", "unread_runs")
DEFAULT_READ_CAP = 3000


def _workflow_cost():
    """The sibling module. `python3 -I` leaves the script's own directory off sys.path, so add it."""
    here = os.path.dirname(os.path.abspath(__file__))
    if here not in sys.path:
        sys.path.insert(0, here)
    import workflow_cost
    return workflow_cost


wc = _workflow_cost()
pm = wc.pm


def positive(text):
    """A finite number above zero. At zero, a job on any other runner would count as a proof."""
    value = float(text)
    if not (math.isfinite(value) and value > 0):
        raise argparse.ArgumentTypeError(f"{text} is not a finite number above zero")
    return value


def mac_minutes(job):
    """Minutes of a job on a self-hosted macOS runner, else 0."""
    labels = [str(x).lower() for x in job.get("labels") or []]
    return wc.job_cost(job)[0] if "self-hosted" in labels and any("macos" in x for x in labels) else 0.0


def read_proofs(rd, run, proof_job):
    """The proof jobs of a run, reruns included, or None when not read in full. A rerun keeps the run's ID, and a rerun of
    the failed jobs can list a finished job again. An attempt that created no proof job leaves no trace here."""
    try:
        items, complete = rd.pages(f"actions/runs/{run['id']}/jobs?filter=all", key="jobs", max_pages=wc.JOB_PAGES)
    except (pm.Truncated, pm.ReadError):
        return None
    if not complete:
        return None
    own = {}
    for j in items:
        if j["name"] == proof_job:
            own[j.get("started_at"), j.get("completed_at"), j.get("runner_name")] = {k: j.get(k) for k in wc.JOB_FIELDS}
    return list(own.values())


def collect(rd, workflow, proof_job, lo, hi, branch, now):
    """The data `compute` takes: {event: [(run, its proof jobs or None)] or None} and why something is missing."""
    partial, runs = [], {}
    for event in EVENTS:
        try:
            got, complete = wc.list_range(rd, event, lo, hi, branch if event == "push" else None, workflow)
        except (pm.Truncated, pm.ReadError):
            got, complete = [], False
        if not complete:
            partial.append(f"{event} runs not read in full: none of its figures is known")
            runs[event] = None
            continue
        if event == "merge_group":
            got = [r for r in got if (m := GROUP_RE.match(r["head_branch"] or "")) and m[1] == branch]
        runs[event] = [(r, read_proofs(rd, r, proof_job)) for r in got]
    read = [jobs for rows in runs.values() for _, jobs in rows or []]
    if None in read:
        partial.append(f"{read.count(None)} of {len(read)} runs' jobs not read in full")
    if hi > now:
        partial.append("the window has not ended")
    return {"runs": runs, "partial": partial, "reads": rd.calls}


def compute(data, proof_minutes=5.0):
    """The report from collected data. Pure: no reads."""
    proofs, seen = {}, collections.defaultdict(set)
    for event, rows in data["runs"].items():
        if rows is None:
            proofs[event] = None
            continue
        n, minutes = collections.Counter(runs=len(rows)), 0.0
        for run, jobs in rows:
            if jobs is None:
                n["unread_runs"] += 1
            elif not jobs:
                n["runs_without_proof_job"] += 1
            n["unfinished_runs"] += run["status"] != "completed"
            for j in jobs or []:
                mac = mac_minutes(j)
                minutes += mac
                kind = ("unfinished_jobs" if j["status"] != "completed" else "proof_ran" if mac >= proof_minutes
                        else "passed_without_proof" if j["conclusion"] == "success" else "no_result")
                n[kind] += 1
                seen[run["head_sha"]].add("red proof" if kind == "proof_ran" and j["conclusion"] in RED else kind)
        proofs[event] = dict({k: n[k] for k in RUN_COUNTS + JOB_COUNTS}, proof_job_mac_hours=round(minutes / 60, 1))
    wrong = sorted(sha for sha, kinds in seen.items() if {"passed_without_proof", "red proof"} <= kinds)
    return {"schema": SCHEMA, "partial": bool(data["partial"]), "partial_reasons": data["partial"], "reads": data["reads"],
            "proofs": proofs, "contradicted_reuse": wrong if all(p and not p["unread_runs"] for p in proofs.values()) else None}


def render_md(rep, repo, lo, hi):
    out = [f"# Proof report: {repo}, {lo:%Y-%m-%d %H:%MZ} to {hi:%Y-%m-%d %H:%MZ}", ""]
    if rep["partial"]:
        out += ["**PARTIAL.** These counts are incomplete:"] + [f"- {r}" for r in rep["partial_reasons"]] + [""]
    out += ["| Event | Runs | Without proof job | Unfinished runs | Unread runs | Proof ran | Passed without proof | No result "
            "| Unfinished jobs | Mac hours |", "|---|---|---|---|---|---|---|---|---|---|"]
    for event, p in rep["proofs"].items():
        out.append(f"| {event} | " + (" | ".join(map(str, p.values())) if p else " | ".join(["not read"] * 9)) + " |")
    wrong = rep["contradicted_reuse"]
    return "\n".join(out + [
        "", "The first four counts are runs, the others are proof jobs. An attempt that created no proof job is not counted.",
        "", "A proof ran when its job took the set minutes on a self-hosted Mac. A job that failed during a long setup counts too.",
        "", f"Reuse contradicted by a red proof of the same commit: {'not read' if wrong is None else len(wrong)}.", ""])


def main(argv=None, now=None, fetch=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--repo", required=True)
    ap.add_argument("--workflow", required=True, help="file name of the workflow that holds the proof job")
    ap.add_argument("--proof-job", required=True)
    ap.add_argument("--since", required=True, type=wc.parse_time, help="UTC time, YYYY-MM-DDTHH:MMZ")
    ap.add_argument("--until", required=True, type=wc.parse_time)
    ap.add_argument("--proof-minutes", type=positive, default=5.0, help="a shorter macOS job is not a proof")
    ap.add_argument("--branch", default="main")
    ap.add_argument("--cache", default=os.path.join(os.path.expanduser("~"), ".cache", "shipyard-workflow-cost"))
    ap.add_argument("--read-cap", type=int, default=DEFAULT_READ_CAP)
    ap.add_argument("--json-out")
    ap.add_argument("--md-out")
    a = ap.parse_args(argv)
    if a.since.tzinfo is None or a.until.tzinfo is None or a.until <= a.since:
        ap.error("--since and --until need a zone, and --until must be later")
    a.since, a.until = a.since.astimezone(wc.UTC), a.until.astimezone(wc.UTC)
    rd = pm.Reader(a.repo, a.cache, a.read_cap, fetch=fetch)
    rep = compute(collect(rd, a.workflow, a.proof_job, a.since, a.until, a.branch, now or dt.datetime.now(wc.UTC)), a.proof_minutes)
    md = render_md(rep, a.repo, a.since, a.until)
    for path, text in ((a.json_out, json.dumps(rep, indent=1)), (a.md_out, md)):
        if path:
            pathlib.Path(path).write_text(text, encoding="utf-8")
    print(md)
    return 0


if __name__ == "__main__":
    sys.exit(main())
