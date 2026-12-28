#!/usr/bin/env python3
"""Queue report: which pull requests broke merge-queue entries, and what landed or was admitted while a check was red.

  queue_report.py --repo OWNER/REPO --workflow build.yml --proof-job NAME --since 2026-01-01T10:00Z --until 2026-01-02T10:00Z
                  [--ignore-check NAME ...] [--branch main] [--cache DIR] [--read-cap N] [--json-out F] [--md-out F]

Run it with `python3 -I`. Standard library only, and every GitHub call is a read. It counts observed events. Anything that
could not be read is listed under `partial` and never counted as zero.
Definitions live in docs/metrics.md ("Queue report").
"""
from __future__ import annotations

import argparse
import collections
import datetime as dt
import json
import os
import pathlib
import re
import sys

SCHEMA = "shipyard-queue-report/v1"
GROUP_RE = re.compile(r"^gh-readonly-queue/(.+)/pr-(\d+)-([0-9a-f]{40})$")
PASSED = {"success", "skipped", "neutral"}
NO_TIME = "~"  # sorts after every timestamp: a failure at an unknown time is not shown to precede a landing
ADMISSION_SKEW = dt.timedelta(seconds=5)  # the commit is dated up to a second before the admission event
LOOKBACK = dt.timedelta(hours=6)  # entries built this long before the window are read to follow a chain into it


def _proof_report():
    """The sibling module. `python3 -I` leaves the script's own directory off sys.path, so add it."""
    here = os.path.dirname(os.path.abspath(__file__))
    if here not in sys.path:
        sys.path.insert(0, here)
    import proof_report
    return proof_report


proof = _proof_report()
wc, pm, RED = proof.wc, proof.pm, proof.RED


def names(path, workflow):
    return (path or "").endswith("/" + workflow)


def failed_step(job):
    """The name of the first failed step, or "" when the job failed with none."""
    return next((s["name"] for s in job.get("steps") or [] if s.get("conclusion") in RED), "")


def stamp(when):
    return f"{when:%Y-%m-%dT%H:%M:%SZ}"


# ------------------------------------------------------------------ reading
def read_attempts(rd, run):
    """Every attempt of a run, oldest first, as {conclusion, ended, jobs}, or None when not read in full. A rerun keeps the
    run's ID and replaces its conclusion, and an attempt can fail without starting a job."""
    last = run.get("run_attempt") or 1
    name = f"{run['id']}-{last}"
    cached = rd.load("queueattempts", name)
    if cached is not None:
        return cached
    try:
        items, complete = rd.pages(f"actions/runs/{run['id']}/jobs?filter=all", key="jobs", max_pages=wc.JOB_PAGES)
        jobs = {n: [] for n in range(1, last + 1)}
        for j in sorted(items, key=lambda j: j["id"]):
            jobs[j.get("run_attempt") or 1].append({k: j.get(k) for k in wc.JOB_FIELDS + ("steps",)})
        out = []
        for n in range(1, last + 1):
            at = {"conclusion": run["conclusion"], "ended": max((j["completed_at"] or "" for j in jobs[n]), default="")}
            if n < last or not jobs[n] or (run["conclusion"] in RED and not any(j["conclusion"] in RED for j in jobs[n])):
                d = rd.get(f"actions/runs/{run['id']}/attempts/{n}")
                at = {"conclusion": d.get("conclusion"), "ended": d.get("updated_at") or ""}
            out.append(dict(at, jobs=jobs[n]))
    except (pm.Truncated, pm.ReadError, KeyError):
        return None
    if not complete:
        return None
    if run["status"] == "completed":
        rd.save("queueattempts", name, out)
    return out


def read_pull(rd, number, group_sha):
    """Queue admission, verdicts and merge time of one pull request, and the head its queue commit merged. GitHub dates a
    queue commit, and every rebuild of it, with the admission, so the workflow's own start time is not needed."""
    timeline, complete = rd.pages(f"issues/{number}/timeline", max_pages=8)
    commit = rd.get(f"git/commits/{group_sha}")
    parents, dated = commit.get("parents") or [], (commit.get("committer") or {}).get("date")
    if not complete or len(parents) < 2 or not dated:
        raise pm.ReadError("incomplete")
    out = {"head": parents[-1]["sha"], "admitted": None, "merged": None, "approved": [], "checks": None}
    added = []
    for e in timeline:
        kind, at = e.get("event"), e.get("created_at") or e.get("submitted_at")
        if kind == "added_to_merge_queue":
            added.append(at)
        elif kind == "merged":
            out["merged"] = at
        elif kind in ("commented", "reviewed"):
            verdict = pm.guard().marker_verdict(e.get("body") or "")
            if verdict and verdict[0].upper() == "APPROVE" and out["head"].startswith(verdict[1].lower()):
                out["approved"].append(at)
    away = {t: abs(wc.parse_time(t) - wc.parse_time(dated)) for t in added}
    out["admitted"] = min((t for t in away if away[t] <= ADMISSION_SKEW), key=away.get, default=None)
    return out


def read_branch(rd, branch, lo, bases):
    """The commits of `branch` since `lo` and those of `bases` that it contains. Returns (shas or None, unread bases)."""
    try:
        commits, complete = rd.pages(f"commits?sha={branch}&since={stamp(lo)}", max_pages=30)
    except (pm.Truncated, pm.ReadError):
        commits, complete = [], False
    if not complete:
        return None, 0
    shas, unread = {c["sha"] for c in commits}, 0
    for base in sorted(bases - shas):
        try:
            if rd.get(f"compare/{base}...{branch}").get("status") in ("ahead", "identical"):
                shas.add(base)
        except (pm.Truncated, pm.ReadError):
            unread += 1
    return shas, unread


def collect(rd, workflow, lo, hi, branch, now):
    """The data `compute` takes. Reasons why something is missing are in data["partial"]."""
    partial = []
    try:  # every workflow: any required one can fail an entry
        got, complete = wc.list_range(rd, "merge_group", lo - LOOKBACK, hi, None)
    except (pm.Truncated, pm.ReadError):
        got, complete = [], False
    if not complete:
        return {"runs": None, "partial": ["queue runs not read in full: nothing is known"], "reads": rd.calls}
    entries = [(r, GROUP_RE.match(r["head_branch"] or "")) for r in got]
    entries = sorted(((r, m) for r, m in entries if m and m[1] == branch), key=lambda e: e[0]["created_at"])
    landed, unread = read_branch(rd, branch, lo - LOOKBACK, {m[3] for _, m in entries} - {r["head_sha"] for r, _ in entries})
    if landed is None:
        partial.append(f"commits of {branch} not read in full: no landing or culprit is known")
    if unread:
        partial.append(f"{unread} commits beneath a queue entry not read")
    attempts, pulls, states = {}, {}, {}
    # a workflow that passed at once on every entry has no failure to follow, so its jobs are not read
    failed = {r["path"] for r, _ in entries if r["conclusion"] in RED or (r.get("run_attempt") or 1) > 1}
    for r, _ in entries:
        if names(r["path"], workflow) or r["path"] in failed:
            attempts[r["id"]] = read_attempts(rd, r)
    for r, m in entries:
        if r["head_sha"] in pulls:
            continue
        try:
            p = pulls[r["head_sha"]] = read_pull(rd, int(m[2]), r["head_sha"])
        except (pm.Truncated, pm.ReadError):
            pulls[r["head_sha"]] = None
            continue
        key = p["head"], p["admitted"]
        if p["admitted"] and key not in states:
            try:
                states[key] = pm.head_states_at(rd, *key)
            except (pm.Truncated, pm.ReadError):
                states[key] = None
        p["checks"] = states.get(key)
    for what, table in (("runs' jobs", attempts), ("queue entries' pull requests", pulls), ("admitted heads' checks", states)):
        missing = sum(v is None for v in table.values())
        if missing:
            partial.append(f"{missing} of {len(table)} {what} not read in full")
    if hi > now:
        partial.append("the window has not ended")
    return {"since": stamp(lo), "runs": [r for r, _ in entries], "landed": landed, "attempts": attempts, "pulls": pulls,
            "partial": partial, "reads": rd.calls}


# ------------------------------------------------------------------ calculation
def compute(data, workflow, proof_job, ignore=()):
    """The report from collected data. Pure: no reads."""
    return {"schema": SCHEMA, "partial": bool(data["partial"]), "partial_reasons": data["partial"], "reads": data["reads"],
            "queue": None if data["runs"] is None else queue_report(data, workflow, proof_job, ignore)}


def settled(result):
    """A cancelled, skipped or unfinished result shows neither a pass nor a failure."""
    return result == "success" or result in RED


def build_entries(data, workflow, proof_job):
    """{sha: entry}. `tries` holds every attempt of a workflow path, oldest first; `unread` the paths whose attempts could
    not be read. A job `counts` when its failure is one of the entry: a job may fail
    without failing its run, but the proof job always counts."""
    entries = {}
    for r in sorted(data["runs"], key=lambda r: r["id"]):
        m = GROUP_RE.match(r["head_branch"] or "")
        if not m:
            continue
        g = entries.setdefault(r["head_sha"], {"pr": int(m[2]), "base": m[3], "at": r["created_at"],
                                               "tries": collections.defaultdict(list), "unread": set()})
        g["at"] = min(g["at"], r["created_at"])
        attempts = data["attempts"].get(r["id"], [])
        if attempts is None:
            g["unread"].add(r["path"])
            attempts = [{"conclusion": r["conclusion"], "ended": NO_TIME, "jobs": []}]
        holds_proof = names(r["path"], workflow)
        g["tries"][r["path"]] += [dict(a, jobs=[dict(j, counts=a["conclusion"] in RED or holds_proof and j["name"] == proof_job)
                                                for j in a["jobs"]]) for a in attempts]
    for g in entries.values():
        g["failures"] = failures_of(g)
    return entries


def failures_of(g):
    """{(workflow, job, step): [when, result_of]} over every attempt. A failed attempt without a failed job has the
    empty job."""
    out = {}
    for path, tries in g["tries"].items():
        for a in tries:
            red = [j for j in a["jobs"] if j["conclusion"] in RED and j["counts"]]
            seen = [((path, j["name"], failed_step(j)), j["completed_at"] or NO_TIME) for j in red]
            if a["conclusion"] in RED and not red:
                seen = [((path, "", ""), a["ended"] or NO_TIME)]
            for failure, when in seen:
                out[failure] = [min(when, out.get(failure, [when])[0]), result_of(g, failure)]
    return out


def newest_rows(attempts, job, done=lambda x: settled(x["conclusion"])):
    """The rows of `job` in the newest attempt that has one or ended without it, oldest first."""
    rows = []
    for a in attempts:
        here = [j for j in a["jobs"] if j["name"] == job and done(j)]
        if here or settled(a["conclusion"]):
            rows = here
    return rows


def result_of(g, failure):
    """"red", "passed" or "open": how an entry's newest settled attempt ended at this failure's step. An attempt that
    settled without the job leaves it open, whatever an older attempt showed."""
    path, job, step = failure
    if path in g["unread"]:
        return "open"
    tries = [a for a in g["tries"].get(path, []) if settled(a["conclusion"])]
    if not job:  # a green attempt that ran no job either shows no more than the failed one did
        end, jobs = (tries[-1]["conclusion"], tries[-1]["jobs"]) if tries else (None, [])
        return "red" if end in RED else "passed" if end and any(j["conclusion"] == "success" for j in jobs) else "open"
    rows = newest_rows(g["tries"].get(path, []), job)
    if not rows:
        return "open"
    ends = [x.get("conclusion") for x in rows[-1].get("steps") or [] if x["name"] == step]
    if "success" in ends or rows[-1]["conclusion"] == "success" and not ends:  # a green job can have skipped the step
        return "passed"
    return "red" if failed_step(rows[-1]) == step and rows[-1]["counts"] else "open"


def as_of(g, when, begun=lambda j: j["completed_at"]):
    """The entry with only the attempts that had ended by `when`, and the jobs whose `begun` time was not later."""
    tries = {}
    for path, attempts in g["tries"].items():
        tries[path] = []
        for a in attempts:
            jobs = [j for j in a["jobs"] if (begun(j) or NO_TIME) <= when]
            tries[path].append(dict(a, jobs=jobs, conclusion=a["conclusion"] if (a["ended"] or NO_TIME) <= when else None))
    return dict(g, tries=tries)


def undated(tries):
    """Whether something ended at an unknown time, so that nobody can say whether it came before the landing."""
    return any(settled(x["conclusion"]) and not end for a in tries for x, end in [(a, a["ended"]), *((j, j["completed_at"]) for j in a["jobs"])])


def own_proof(g, workflow, proof_job, merged):
    """The proof job's result when the entry landed. An attempt started later does not count, and one that ended without the
    job leaves it unknown."""
    if any(names(path, workflow) for path in g["unread"]) or not merged:
        return "unknown"
    then = as_of(g, merged, begun=lambda j: j.get("started_at") or j.get("created_at"))["tries"]
    attempts = [a for path, tries in then.items() if names(path, workflow) for a in tries]
    seen = newest_rows(attempts, proof_job, done=lambda j: True)
    if not seen or any(undated(tries) for path, tries in g["tries"].items() if names(path, workflow)):
        return "unknown"
    j = seen[-1]
    if j["status"] != "completed" or (j.get("completed_at") or "") > merged or j["conclusion"] == "cancelled":
        return "unfinished"
    return "passed" if j["conclusion"] in PASSED else "red"


def queue_report(data, workflow, proof_job, ignore):
    entries, landed_shas = build_entries(data, workflow, proof_job), data["landed"]
    window = {sha: g for sha, g in entries.items() if g["at"] >= data["since"]}

    def pull(sha):
        return data["pulls"].get(sha) or {}

    red_of = collections.defaultdict(set)  # by revision: a repaired head does not inherit the old one's failures
    for sha, g in entries.items():
        if pull(sha):
            red_of[g["pr"], pull(sha)["head"]] |= {f for f, (_, result) in g["failures"].items() if result == "red"}

    def state(sha, failure):
        """The one rule for every entry, wherever it is in a chain."""
        g = entries[sha]
        if not pull(sha):
            return "open"
        seen = result_of(g, failure)
        tries = g["tries"].get(failure[0]) or [{"conclusion": None, "jobs": []}]
        ended = [x["conclusion"] for a in tries for x in [a, *(j for j in a["jobs"] if j["name"] == failure[1])]]
        if tries[-1]["conclusion"] == "cancelled" and not any(map(settled, ended)) and failure[0] not in g["unread"]:
            # GitHub cancels an entry whose fate is settled; another entry of the same revision can still show it
            seen = "red" if failure in red_of.get((g["pr"], pull(sha).get("head")), ()) else "open"
        return "open" if seen == "red" and not failure[1] else seen

    def first_with(sha, failure):
        """The lowest entry of the unbroken chain from `sha` down that failed in this way, or None when an entry on the way
        shows neither a pass nor this failure."""
        if state(sha, failure) != "red":
            return None
        while True:
            below = entries[sha]["base"]
            if below not in entries:
                return sha if below in landed_shas else None
            seen = state(below, failure)
            if seen == "open":
                return None
            if seen == "passed":
                return sha
            sha = below

    def red_checks(sha):
        checks = pull(sha).get("checks")
        return None if checks is None else sorted(k for k, v in checks.items() if v == "red" and k not in ignore)

    def label(failure):
        path, job, step = failure
        return " / ".join(x for x in (job or os.path.basename(path or ""), step) if x)

    failures, culprits = [], {}
    for sha, g in sorted(window.items(), key=lambda kv: kv[1]["at"]):
        if not g["failures"]:
            continue
        results = {result for _, result in g["failures"].values()}
        roots, unresolved = {}, []
        if landed_shas is None:
            kind = "unknown"
        elif sha in landed_shas:
            kind = "landed"
        elif results == {"passed"} and not g["unread"]:
            kind = "passed_on_rerun"
        else:
            roots = {f: first_with(sha, f) for f, (_, result) in g["failures"].items() if result != "passed"}
            unresolved = sorted(label(f) for f, root in roots.items() if not root)
            known = {root for root in roots.values() if root}
            kind = "culprit" if sha in known else "behind" if known else "unknown"
        failures.append({"pr": g["pr"], "sha": sha, "at": g["at"], "kind": kind, "red": sorted(map(label, g["failures"])),
                         "behind": sorted({entries[x]["pr"] for x in roots.values() if x and x != sha}),
                         "unresolved": unresolved + ["pull request"] * (not pull(sha)) + sorted(os.path.basename(p or "") for p in g["unread"])})
        for failure, root in roots.items():
            if root and root not in landed_shas:
                c = culprits.setdefault(entries[root]["pr"], {"entries": set(), "red": set(), "admissions": set()})
                c["entries"].add(sha)
                c["red"].add(label(failure))
                c["admissions"].add(root)
                if g["pr"] == entries[root]["pr"]:
                    c["admissions"].add(sha)
    rows = []
    for number, c in culprits.items():
        seen = [red_checks(sha) for sha in sorted(c["admissions"])]
        flagged = "unknown" if None in seen else "always" if all(seen) else "sometimes" if any(seen) else "never"
        rows.append({"pr": number, "failed_entries": len(c["entries"]), "red": sorted(c["red"]), "flagged": flagged,
                     "red_checks": sorted({x for names in seen for x in names or []})})
    rows.sort(key=lambda c: (-c["failed_entries"], c["pr"]))

    admitted = {(g["pr"], pull(sha)["head"], pull(sha)["admitted"]): red_checks(sha)
                for sha, g in window.items() if pull(sha).get("admitted")}
    red_heads = [{"pr": k[0], "head": k[1], "at": k[2], "checks": v} for k, v in sorted(admitted.items(), key=lambda kv: kv[0][2]) if v]
    out = {"entries_built": len(window), "failed_entries": len(failures), "failures": failures,
           "failed_entries_unknown": sum(f["kind"] == "unknown" or bool(f["unresolved"]) for f in failures),
           "failed_entries_passed_on_rerun": sum(f["kind"] == "passed_on_rerun" for f in failures),
           "entries_unread": sum(bool(g["unread"]) for g in window.values()),
           "admitted_with_red_check": red_heads, "admissions": len(admitted),
           "admissions_unread": sum(v is None for v in admitted.values()),
           "entries_without_admission": sum(not pull(sha).get("admitted") for sha in window)}
    if landed_shas is None:  # nothing below can be told without the branch
        return dict(out, **dict.fromkeys(("merged_pull_requests", "culprits", "culprits_by_flag", "landed_own_proof",
                                          "landed_other_check", "approval_to_merge_minutes")))
    landed = sorted((s for s in window if s in landed_shas), key=lambda s: window[s]["at"])
    own, other, waits = {"red": [], "unfinished": [], "unknown": []}, {"red": [], "unknown": []}, []
    for sha in landed:
        g, merged = window[sha], pull(sha).get("merged")
        row = {"pr": g["pr"], "sha": sha}
        result = own_proof(g, workflow, proof_job, merged)
        if result in own:
            own[result].append(row)
        then = failures_of(as_of(g, merged)) if merged else {}
        results = {result for (path, job, _), (_, result) in then.items() if not (names(path, workflow) and job == proof_job)}
        if not merged or any(map(undated, g["tries"].values())):
            other["unknown"].append(row)
        elif "red" in results:
            other["red"].append(row)
        elif "open" in results or g["unread"]:
            other["unknown"].append(row)
        before = [t for t in pull(sha).get("approved") or [] if merged and t <= merged]
        if before:
            waits.append((wc.parse_time(merged) - wc.parse_time(min(before))).total_seconds() / 60)
    return dict(out, merged_pull_requests=len({window[s]["pr"] for s in landed}), culprits=rows,
                culprits_by_flag={k: sum(c["flagged"] == k for c in rows) for k in ("never", "sometimes", "always", "unknown")},
                landed_own_proof=own, landed_other_check=other,
                approval_to_merge_minutes=wc.stats(waits) if all(pull(s).get("merged") for s in landed) else None)


# ------------------------------------------------------------------ output
def render_md(rep, repo, lo, hi):
    q = rep["queue"]
    out = [f"# Queue report: {repo}, {lo:%Y-%m-%d %H:%MZ} to {hi:%Y-%m-%d %H:%MZ}", ""]
    if rep["partial"]:
        out += ["**PARTIAL.** These counts are incomplete:"] + [f"- {r}" for r in rep["partial_reasons"]] + [""]
    if q is None:
        return "\n".join(out)

    def show(value, pick=lambda v: v):
        return "not read" if value is None else pick(value)

    flags = {k: show(q["culprits_by_flag"], lambda v, k=k: v[k]) for k in ("never", "sometimes", "always", "unknown")}
    own = {k: show(q["landed_own_proof"], lambda v, k=k: len(v[k])) for k in ("red", "unfinished", "unknown")}
    other = {k: show(q["landed_other_check"], lambda v, k=k: len(v[k])) for k in ("red", "unknown")}
    out += ["| Queue | Count |", "|---|---|", f"| Merged pull requests | {show(q['merged_pull_requests'])} |",
            f"| Entries built | {q['entries_built']} |",
            f"| Failed entries | {q['failed_entries']} (passed on rerun: {q['failed_entries_passed_on_rerun']}, "
            f"cause unknown: {q['failed_entries_unknown']}; entries with unread jobs: {q['entries_unread']}) |",
            f"| Culprits | {show(q['culprits'], len)} |",
            f"| Culprits that no check on the head had flagged | {flags['never']} (at some admissions: {flags['sometimes']}, "
            f"unknown: {flags['unknown']}) |",
            f"| Landed with their own proof red | {own['red']} |",
            f"| Landed with their own proof unfinished | {own['unfinished']} (unknown: {own['unknown']}) |",
            f"| Landed with another queue check red | {other['red']} (unknown: {other['unknown']}) |",
            f"| Admissions with a red check | {len(q['admitted_with_red_check'])} of {q['admissions']} (unread: "
            f"{q['admissions_unread']}; entries without a known admission: {q['entries_without_admission']}) |",
            "| Approval to merge, minutes: median, p90 | "
            + show(q["approval_to_merge_minutes"], lambda w: f"{w['median']}, {w['p90']} (n={w['n']})") + " |", ""]
    for title, rows in (("Culprits", [f"#{c['pr']}: {c['failed_entries']} failed entries, {'; '.join(c['red'])}. "
                                      f"Flagged: {c['flagged']} {', '.join(c['red_checks'])}" for c in q["culprits"] or []]),
                        ("Landed with their own proof red",
                         [f"#{x['pr']} {x['sha'][:12]}" for x in (q["landed_own_proof"] or {}).get("red", [])]),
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
    ap.add_argument("--ignore-check", action="append", default=[], help="a head check that may be red at admission")
    ap.add_argument("--branch", default="main")
    ap.add_argument("--cache", default=os.path.join(os.path.expanduser("~"), ".cache", "shipyard-workflow-cost"))
    ap.add_argument("--read-cap", type=int, default=proof.DEFAULT_READ_CAP)
    ap.add_argument("--json-out")
    ap.add_argument("--md-out")
    a = ap.parse_args(argv)
    if a.since.tzinfo is None or a.until.tzinfo is None or a.until <= a.since:
        ap.error("--since and --until need a zone, and --until must be later")
    if a.since.microsecond or a.until.microsecond:
        ap.error("GitHub lists runs by whole seconds, so --since and --until take no fraction")
    a.since, a.until = a.since.astimezone(wc.UTC), a.until.astimezone(wc.UTC)
    rd = pm.Reader(a.repo, a.cache, a.read_cap, fetch=fetch)
    data = collect(rd, a.workflow, a.since, a.until, a.branch, now or dt.datetime.now(wc.UTC))
    rep = compute(data, a.workflow, a.proof_job, set(a.ignore_check))
    md = render_md(rep, a.repo, a.since, a.until)
    for path, text in ((a.json_out, json.dumps(rep, indent=1)), (a.md_out, md)):
        if path:
            pathlib.Path(path).write_text(text, encoding="utf-8")
    print(md)
    return 0


if __name__ == "__main__":
    sys.exit(main())
