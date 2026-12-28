#!/usr/bin/env python3
"""Daily proof report: full proofs run, reused and avoided, and what the merge queue did, for one repository.

  proof_report.py --repo OWNER/REPO --workflow build.yml --proof-job NAME --since 2026-01-01T10:00Z --until 2026-01-02T10:00Z
                  [--ignore-check NAME ...] [--proof-minutes 5] [--branch main] [--cache DIR] [--read-cap N]
                  [--json-out F] [--md-out F]

Run it with `python3 -I`. Standard library only, and every GitHub call is a read. It counts observed events and never
estimates a saving. Anything that could not be read is listed under `partial` and never counted as zero.
Definitions live in docs/metrics.md ("Proof report").
"""
from __future__ import annotations

import argparse
import collections
import datetime as dt
import json
import os
import re
import sys

SCHEMA = "shipyard-proof-report/v1"
EVENTS = ("pull_request", "merge_group", "push")
GROUP_RE = re.compile(r"/pr-(\d+)-([0-9a-f]{40})$")
RED = {"failure", "timed_out", "startup_failure"}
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


def mac_minutes(job):
    """Minutes of a job on a self-hosted macOS runner, else 0."""
    labels = [str(x).lower() for x in job.get("labels") or []]
    return wc.job_cost(job)[0] if "self-hosted" in labels and any("macos" in x for x in labels) else 0.0


def signatures(jobs):
    """{(job, step)} of the failed jobs. A job that failed with no failed step names the job alone."""
    out = set()
    for j in jobs:
        if j.get("conclusion") in RED:
            steps = [s["name"] for s in j.get("steps") or [] if s.get("conclusion") in RED]
            out.add((j["name"], steps[0] if steps else ""))
    return out


# ------------------------------------------------------------------ reading
def read_jobs(rd, run):
    """The jobs of a run's latest attempt with their steps, or None when not read in full."""
    name = f"{run['id']}-{run.get('run_attempt') or 1}"
    cached = rd.load("proofjobs", name)
    if cached is not None:
        return cached
    try:
        items, complete = rd.pages(f"actions/runs/{run['id']}/jobs?filter=latest", key="jobs", max_pages=wc.JOB_PAGES)
    except (pm.Truncated, pm.ReadError):
        return None
    if not complete:
        return None
    keep = wc.JOB_FIELDS + ("steps",)
    jobs = [{k: j.get(k) for k in keep} for j in items]
    if run["status"] == "completed":
        rd.save("proofjobs", name, jobs)
    return jobs


def read_pull(rd, number, group_sha):
    """Queue entries, verdicts and merge time of one pull request, and the head its queue commit merged."""
    timeline, complete = rd.pages(f"issues/{number}/timeline", max_pages=8)
    parents = rd.get(f"git/commits/{group_sha}").get("parents") or []
    if not complete or len(parents) < 2:
        raise pm.ReadError("incomplete")
    out = {"head": parents[-1]["sha"], "added": [], "removed": [], "merged": None, "approved": []}
    for e in timeline:
        kind, at = e.get("event"), e.get("created_at") or e.get("submitted_at")
        if kind == "added_to_merge_queue":
            out["added"].append(at)
        elif kind == "removed_from_merge_queue":
            out["removed"].append(at)
        elif kind == "merged":
            out["merged"] = at
        elif kind in ("commented", "reviewed"):
            verdict = pm.guard().marker_verdict(e.get("body") or "")
            if verdict and verdict[0].upper() == "APPROVE" and out["head"].startswith(verdict[1].lower()):
                out["approved"].append(at)
    return out


def collect(rd, workflow, lo, hi, branch, now):
    """The data `compute` takes. Reasons why something is missing are in data["partial"]."""
    partial, runs = [], {}
    span = f"{lo:%Y-%m-%dT%H:%M:%SZ}..{hi:%Y-%m-%dT%H:%M:%SZ}"
    for event in EVENTS:
        try:
            if event == "merge_group":  # every workflow: any required one can fail an entry
                got, complete = wc.list_range(rd, event, lo, hi, None)
            else:
                got, complete = rd.pages(f"actions/workflows/{workflow}/runs?event={event}&created={span}",
                                         key="workflow_runs", max_pages=wc.LIST_PAGES)
        except (pm.Truncated, pm.ReadError) as e:
            got, complete = [], False
            partial.append(f"{event} runs not read ({type(e).__name__})")
        if not complete:
            partial.append(f"{event} listing incomplete")
        runs[event] = [r for r in got if event != "push" or r["head_branch"] == branch]
    try:
        commits, complete = rd.pages(f"commits?sha={branch}&since={lo:%Y-%m-%dT%H:%M:%SZ}", max_pages=30)
    except (pm.Truncated, pm.ReadError):
        commits, complete = [], False
    if not complete:
        partial.append(f"commits of {branch} not read in full: landed counts are too low")
    jobs, pulls, states = {}, {}, {}
    for event in EVENTS:
        for r in runs[event]:
            if (r["path"] or "").endswith("/" + workflow) or r["conclusion"] in RED:
                jobs[r["id"]] = read_jobs(rd, r)
    for r in sorted(runs["merge_group"], key=lambda r: r["created_at"]):
        m = GROUP_RE.search(r["head_branch"] or "")
        if not m or r["head_sha"] in pulls:
            continue
        try:
            p = read_pull(rd, int(m[1]), r["head_sha"])
            at = max((t for t in p["added"] if t <= r["created_at"]), default=None)
            p["admitted"] = at
            if at and (p["head"], at) not in states:
                states[p["head"], at] = pm.head_states_at(rd, p["head"], at)
            p["checks"] = states.get((p["head"], at))
        except (pm.Truncated, pm.ReadError):
            p = None
        pulls[r["head_sha"]] = p
    for what, table in (("runs' jobs", jobs), ("queue entries' pull requests", pulls)):
        missing = sum(v is None for v in table.values())
        if missing:
            partial.append(f"{missing} of {len(table)} {what} not read in full")
    if hi > now:
        partial.append("the window has not ended")
    return {"runs": runs, "landed": {c["sha"] for c in commits}, "jobs": jobs, "pulls": pulls, "partial": partial,
            "reads": rd.calls}


# ------------------------------------------------------------------ calculation
def compute(data, workflow, proof_job, proof_minutes=5.0, ignore=()):
    """The report from collected data. Pure: no reads."""
    def is_proof(r):
        return (r["path"] or "").endswith("/" + workflow)

    proofs, outcome = {}, {}
    for event in EVENTS:
        n = collections.Counter()
        minutes = 0.0
        for r in filter(is_proof, data["runs"][event]):
            n["runs"] += 1
            jobs = data["jobs"].get(r["id"])
            if jobs is None:
                n["unread"] += 1
                continue
            mine = [j for j in jobs if j["name"] == proof_job]
            mac = sum(map(mac_minutes, mine))
            minutes += mac
            if r["status"] != "completed":
                kind = "unfinished"
            elif mac >= proof_minutes:
                kind = "proof_ran"
            elif any(j["conclusion"] == "success" for j in mine):
                kind = "passed_without_proof"
            else:
                kind = "no_result"
            n[kind] += 1
            red = any(j["conclusion"] in RED for j in mine)
            outcome.setdefault(r["head_sha"], []).append((kind, red))
        proofs[event] = {k: n[k] for k in ("runs", "proof_ran", "passed_without_proof", "no_result", "unfinished", "unread")}
        proofs[event]["proof_job_mac_hours"] = round(minutes / 60, 1)
    wrong = sorted(sha for sha, seen in outcome.items()
                   if any(k == "passed_without_proof" for k, _ in seen) and any(k == "proof_ran" and red for k, red in seen))

    groups = {}
    for r in data["runs"]["merge_group"]:
        m = GROUP_RE.search(r["head_branch"] or "")
        if not m:
            continue
        g = groups.setdefault(r["head_sha"], {"pr": int(m[1]), "base": m[2], "at": r["created_at"], "red": set(),
                                              "proof": None, "failed": False, "unread": False, "other_red": False})
        g["at"] = min(g["at"], r["created_at"])
        if is_proof(r):
            g["proof"] = r["conclusion"] or r["status"]
        if r["conclusion"] in RED:
            g["failed"] = True
            g["other_red"] |= not is_proof(r)
            jobs = data["jobs"].get(r["id"])
            g["unread"] |= jobs is None
            g["red"] |= signatures(jobs or [])

    red_of = collections.defaultdict(set)
    for g in groups.values():
        red_of[g["pr"]] |= g["red"]

    def first_of_chain(sha):
        """The lowest entry beneath `sha` whose pull request failed in the same way. GitHub cancels the runs of an
        entry whose fate is settled, so a cancelled entry counts when another group of its pull request failed so."""
        root, below = sha, groups[sha]["base"]
        while below in groups and groups[below]["proof"] != "success":
            if red_of[groups[below]["pr"]] & groups[sha]["red"]:
                root = below
            below = groups[below]["base"]
        return root

    def red_checks(sha):
        p = data["pulls"].get(sha)
        if not p or p.get("checks") is None:
            return None
        return sorted(k for k, v in p["checks"].items() if v == "red" and k not in ignore)

    landed = {s for s in groups if s in data["landed"]}
    failures, culprits = [], {}
    for sha, g in sorted(groups.items(), key=lambda kv: kv[1]["at"]):
        if not g["failed"]:
            continue
        root = first_of_chain(sha)
        kind = "landed" if sha in landed else "culprit" if root == sha else "behind"
        failures.append({"pr": g["pr"], "sha": sha, "at": g["at"], "kind": kind, "behind_pr": groups[root]["pr"],
                         "red": [" / ".join(x for x in s if x) for s in sorted(g["red"])], "unread": g["unread"]})
        if root not in landed:
            c = culprits.setdefault(groups[root]["pr"], {"pr": groups[root]["pr"], "failed_groups": 0, "red": set(),
                                                         "red_checks_at_admission": []})
            c["failed_groups"] += 1
            c["red"] |= {" / ".join(x for x in s if x) for s in g["red"] & red_of[groups[root]["pr"]]}
            if root == sha or groups[sha]["pr"] == groups[root]["pr"]:  # every admission of this pull request counts; one unknown makes the answer unknown
                c["red_checks_at_admission"].append(red_checks(sha))
    for c in culprits.values():
        seen = c.pop("red_checks_at_admission")
        c["flagged"] = True if seen and all(seen) else None if None in seen or not seen else False
        c["red_checks"] = sorted({x for names in seen for x in names or []})
        c["red"] = sorted(c["red"])

    admitted = {}
    for sha, g in groups.items():
        p = data["pulls"].get(sha)
        if p and p.get("admitted"):
            admitted[g["pr"], p["head"], p["admitted"]] = red_checks(sha)
    own = [{"pr": groups[s]["pr"], "sha": s, "own_proof": groups[s]["proof"]} for s in sorted(landed, key=lambda s: groups[s]["at"])
           if groups[s]["proof"] != "success"]
    waits, merged = [], set()
    for sha in landed:
        p = data["pulls"].get(sha)
        merged.add(groups[sha]["pr"])
        if p and p["merged"]:
            before = [t for t in p["approved"] if t <= p["merged"]]
            if before:
                waits.append((wc.parse_time(p["merged"]) - wc.parse_time(min(before))).total_seconds() / 60)
    return {
        "schema": SCHEMA, "partial": bool(data["partial"]), "partial_reasons": data["partial"], "reads": data["reads"],
        "proofs": proofs, "wrong_reuse": wrong,
        "queue": {"entries_built": len(groups), "merged_pull_requests": len(merged), "failed_groups": len(failures),
                  "culprits": sorted(culprits.values(), key=lambda c: -c["failed_groups"]),
                  "culprits_not_flagged": sum(c["flagged"] is False for c in culprits.values()),
                  "culprits_unknown": sum(c["flagged"] is None for c in culprits.values()),
                  "failures": failures,
                  "landed_own_proof_red": [x for x in own if x["own_proof"] in RED],
                  "landed_own_proof_unfinished": [x for x in own if x["own_proof"] not in RED],
                  "landed_other_check_red": [{"pr": groups[s]["pr"], "sha": s} for s in sorted(landed) if groups[s]["other_red"]],
                  "admitted_with_red_check": [{"pr": k[0], "head": k[1], "at": k[2], "checks": v}
                                              for k, v in sorted(admitted.items(), key=lambda kv: kv[0][2]) if v],
                  "admissions": len(admitted), "admissions_unread": sum(v is None for v in admitted.values()),
                  "approval_to_merge_minutes": wc.stats(waits)},
    }


# ------------------------------------------------------------------ output
def render_md(rep, repo, lo, hi):
    q = rep["queue"]
    out = [f"# Proof report: {repo}, {lo:%Y-%m-%d %H:%MZ} to {hi:%Y-%m-%d %H:%MZ}", ""]
    if rep["partial"]:
        out += ["**PARTIAL.** These counts are incomplete:"] + [f"- {r}" for r in rep["partial_reasons"]] + [""]
    out += ["| Event | Runs | Proof ran | Passed without proof | No result | Unfinished | Unread | Mac hours |",
            "|---|---|---|---|---|---|---|---|"]
    for event, p in rep["proofs"].items():
        out.append(f"| {event} | {p['runs']} | {p['proof_ran']} | {p['passed_without_proof']} | {p['no_result']} | "
                   f"{p['unfinished']} | {p['unread']} | {p['proof_job_mac_hours']} |")
    w = q["approval_to_merge_minutes"]
    out += ["", "| Queue | Count |", "|---|---|", f"| Merged pull requests | {q['merged_pull_requests']} |",
            f"| Entries built | {q['entries_built']} |", f"| Failed entries | {q['failed_groups']} |",
            f"| Culprits | {len(q['culprits'])} |",
            f"| Culprits that no check on the head had flagged | {q['culprits_not_flagged']} (unknown: {q['culprits_unknown']}) |",
            f"| Landed with their own proof red | {len(q['landed_own_proof_red'])} |",
            f"| Landed with their own proof unfinished | {len(q['landed_own_proof_unfinished'])} |",
            f"| Landed with another queue check red | {len(q['landed_other_check_red'])} |",
            f"| Admissions with a red check | {len(q['admitted_with_red_check'])} of {q['admissions']} (unread: {q['admissions_unread']}) |",
            f"| Reuse contradicted by a red proof of the same commit | {len(rep['wrong_reuse'])} |",
            f"| Approval to merge, minutes: median, p90 | {w['median']}, {w['p90']} (n={w['n']}) |", ""]
    for title, rows in (("Culprits", [f"#{c['pr']}: {c['failed_groups']} failed entries, {'; '.join(c['red'])}. "
                                      f"Flagged: {c['flagged']} {', '.join(c['red_checks'])}" for c in q["culprits"]]),
                        ("Landed with their own proof red", [f"#{x['pr']} {x['sha'][:12]}" for x in q["landed_own_proof_red"]]),
                        ("Admitted with a red check", [f"#{x['pr']} at {x['at']}: {', '.join(x['checks'])}"
                                                       for x in q["admitted_with_red_check"]])):
        if rows:
            out += [f"## {title}", ""] + [f"- {r}" for r in rows] + [""]
    return "\n".join(out)


def main(argv=None, now=None, fetch=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--repo", required=True)
    ap.add_argument("--workflow", required=True, help="file name of the workflow that holds the proof job")
    ap.add_argument("--proof-job", required=True)
    ap.add_argument("--since", required=True, type=wc.parse_time, help="UTC time, YYYY-MM-DDTHH:MMZ")
    ap.add_argument("--until", required=True, type=wc.parse_time)
    ap.add_argument("--proof-minutes", type=float, default=5.0, help="a shorter macOS job is not a proof")
    ap.add_argument("--ignore-check", action="append", default=[], help="a head check that may be red at admission")
    ap.add_argument("--branch", default="main")
    ap.add_argument("--cache", default=os.path.join(os.path.expanduser("~"), ".cache", "shipyard-workflow-cost"))
    ap.add_argument("--read-cap", type=int, default=DEFAULT_READ_CAP)
    ap.add_argument("--json-out")
    ap.add_argument("--md-out")
    a = ap.parse_args(argv)
    if a.since.tzinfo is None or a.until.tzinfo is None or a.until <= a.since:
        ap.error("--since and --until need a zone, and --until must be later")
    rd = pm.Reader(a.repo, a.cache, a.read_cap, fetch=fetch)
    data = collect(rd, a.workflow, a.since, a.until, a.branch, now or dt.datetime.now(wc.UTC))
    rep = compute(data, a.workflow, a.proof_job, a.proof_minutes, set(a.ignore_check))
    md = render_md(rep, a.repo, a.since, a.until)
    for path, text in ((a.json_out, json.dumps(rep, indent=1)), (a.md_out, md)):
        if path:
            with open(path, "w") as fh:
                fh.write(text)
    print(md)
    return 0


if __name__ == "__main__":
    sys.exit(main())
