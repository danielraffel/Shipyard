#!/usr/bin/env python3
"""Drain and fault watch: catch stalled drains and runner faults without a human reading logs.

Run as `python3 -I tools/metrics/drain_watch.py ...`. Standard library only.
Reads local files only (steward tick JSON, pass-runner claim and attempt files,
fleet-pass logs). The only network use is `ghapp api` to file, update or close
one issue per finding, and only on the second consecutive run in which the
finding persists. See docs/drain-watch.md.

Kinds:
  drain_stall    actionable PRs wait (for 2 h or more) while none of the repository's PRs
                 merged in the last 2 h
  stale_hold     an overdue HOLD, with repair guidance from the steward's report
  merge_group_stalled
                 a queued PR row whose merge group can never finish (the steward's
                 `merge_group_stalled:<context>` token: every run done, a required
                 context absent)
  merge_group_never_started
                 a queued PR row whose merge group's workflows never started (the
                 steward's `merge_group_never_started:<context>` token): an
                 infrastructure fault (runners, the workflow trigger), not the head's
  stuck_approved a PR approved at its exact head with every required check green that the
                 steward has not merged or queued for 60 min or more, whatever holds it
                 (the steward's `approved_stuck` dwell row, which names its blocked_on)
  pr_dirty       a PR the steward's loop reads `dirty` for 60 min or more (DRAIN_WATCH_DIRTY_MIN)
  pr_red         a PR the loop reads `required_red` for 45 min or more (DRAIN_WATCH_RED_MIN)
  review_wait    a green head the loop reads `awaiting_review` for 120 min or more
                 (DRAIN_WATCH_REVIEW_WAIT_MIN); each skipped while a live repair claim holds the PR
  base_held      the steward's base-poison hold (`held_base_poisoned:<context>`) has kept
                 PRs out of the merge queue for 30 min or more (DRAIN_WATCH_BASE_HELD_MIN)
  stuck_claim    a repair claim 30 min or more old whose PR head has not moved
  pass_fault     new log lines matching a fault signature, per signature and lane
  launcher_fallback
                 the steward tick ran directly although ShipyardLauncher.app is
                 activated on the host (new `launcher-fallback ... FINDING` lines
                 in summary.log): the path that raises privacy prompts

  drain_watch.py --tick           # what the steward tick runs: always exits 0
  drain_watch.py --dry-run        # print what would be announced and filed, change nothing
"""
from __future__ import annotations

import argparse
import datetime as dt
import glob
import json
import os
import re
import subprocess
import sys
import time

UTC = dt.timezone.utc
STALL_WINDOW = dt.timedelta(hours=2)
STALE_HOLD = dt.timedelta(minutes=45)
STUCK_CLAIM = dt.timedelta(minutes=30)
CLEAR_RUNS = 3
ISSUE_UPDATE_EVERY = 3600
LABEL = "drain-watch"
ISSUE_REPO = "danielraffel/Shipyard"
SIGNATURES = [
    "PermissionError", "Operation not permitted", "command not found", "getcwd",
    "Unable to read current working directory", "sr status timed out", "Traceback",
]
MERGE_FROM = {"queued", "admitted", "ready"}
# Only the runner's own logs (<lane>.log, <lane>.launchd.log). The *.last-output.txt files
# are agent transcripts that quote these strings in prose and code, so they are not scanned.
LOG_GLOBS = ("*.log",)
LINE_TS = re.compile(r"^\s*(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?)")
CUTOFF_SLACK = dt.timedelta(minutes=15)
FIRST_RUN_LOOKBACK = dt.timedelta(hours=2)
MAX_READ = 8 * 1024 * 1024


STAMP_RE = re.compile(r"-(\d{8}T\d{6}Z)\.json$")
# Same classification as tools/metrics/loss_report.py (a test keeps them equal
# once both are on main). Copied so this file stands alone.
INTENTIONAL = {"draft"}
SYSTEM_WAIT = {
    "queued", "admitted", "ready", "deferred_pass_budget", "revalidating",
    "transient_rerun", "carried_commits_over_cap", "carried_commits_unreadable",
    "capacity_queued", "required_pending",
}
OWNER_STOP = {"excluded_label", "direct_merge_refused", "owner_decision", "deliberate_cancel"}
HOLD_UNOBSERVED = {"deferred_pass_budget", "unknown", "unclassified", "approval_unread"}


def hold_unobserved_token(token):
    """Whether a blocked token cannot prove that a HOLD cleared."""
    family = token.split(":", 1)[0]
    return family in HOLD_UNOBSERVED or (
        family == "required_failed" and "review-verdict" in token_contexts(token)
    )


def classify(token, actor, stop):
    fam = token.split(":", 1)[0]
    if fam in INTENTIONAL:
        return "intentional"
    if stop or actor == "owner" or fam in OWNER_STOP:
        return "human_stop"
    if fam in SYSTEM_WAIT or actor in ("steward", "nobody", "ci", "reviewer", "operator"):
        return "normal_wait"
    return "actionable"


# A page asks an agent to act. Invariant `page_only_on_merge_blocking`: it needs a
# REQUIRED context (the steward's `required_contexts`, read from the repository
# rulesets) or a merge-blocking state, never a queued PR, and never a session whose
# subagents produced output in the last 10 minutes.
NEVER_PAGE_STATES = {"queued", "capacity_queued"}
# A queued PR is not paged about until it has sat queued this long: past it, the
# queue itself is stuck. Minutes, from DRAIN_WATCH_QUEUED_BOUND_MIN.
QUEUED_BOUND = dt.timedelta(minutes=int(os.environ.get("DRAIN_WATCH_QUEUED_BOUND_MIN", "120") or 120))
# How long the base-poison hold may keep PRs out of the queue before it is a
# finding. Minutes, from DRAIN_WATCH_BASE_HELD_MIN.
BASE_HELD = dt.timedelta(minutes=int(os.environ.get("DRAIN_WATCH_BASE_HELD_MIN", "30") or 30))
# Dwell bounds for the PR rows the steward's loop reads as dirty, red or awaiting
# review. Minutes, one table: each from its own DRAIN_WATCH_*_MIN variable.
DWELL_BOUNDS = {
    "pr_dirty": ("dirty", dt.timedelta(minutes=int(os.environ.get("DRAIN_WATCH_DIRTY_MIN", "60") or 60)),
                 "DIRTY (merge main; never rebase)"),
    "pr_red": ("required_red", dt.timedelta(minutes=int(os.environ.get("DRAIN_WATCH_RED_MIN", "45") or 45)),
               "a required check red"),
    "review_wait": ("awaiting_review", dt.timedelta(
        minutes=int(os.environ.get("DRAIN_WATCH_REVIEW_WAIT_MIN", "120") or 120)), "green and awaiting a review verdict"),
}
HELD_PART = re.compile(r"(?:^|,)held_base_poisoned:")
APP_BOUND = re.compile(r"\s*\(app_id=\d+\)\s*$")


def norm_ctx(c):
    """`macos (app_id=15368)` (a RequiredCheck label) and `macos` (a token context) compare equal."""
    return APP_BOUND.sub("", c).strip()


def token_contexts(token):
    """Contexts a `kind:ctx1,ctx2` token names ([] when it names none)."""
    _, _, arg = token.partition(":")
    return [norm_ctx(c) for c in arg.split(",") if c.strip()] if arg else []


def no_page_reason(o, ref):
    """Why this PR row must not be paged about, or None. `ref` is the tick time."""
    # When the tick carries a scheduling-loop state it wins; the token is the fallback.
    state = o.get("loop") or o["token"]
    if state.split(":", 1)[0] in NEVER_PAGE_STATES:
        # Fail closed: an undated queued row cannot be shown to be young, so it pages.
        if o.get("since") is not None and ref - o["since"] < QUEUED_BOUND:
            return "queued"
        return None  # queued past the bound or undated: page
    ctxs = token_contexts(o["token"])
    required = {norm_ctx(c) for c in o.get("required") or []}
    # An unknown (empty) required list cannot prove a context is non-required.
    if ctxs and required and not any(c in required for c in ctxs):
        return "non_required"
    return None


def count_suppressed(sup, key):
    if sup is not None:
        sup.add(key)


def parse_stamp(s):
    return dt.datetime.strptime(s, "%Y%m%dT%H%M%SZ").replace(tzinfo=UTC)


def parse_iso(s):
    if not s:
        return None
    try:
        d = dt.datetime.fromisoformat(str(s).replace("Z", "+00:00"))
    except ValueError:
        return None
    return d if d.tzinfo else d.replace(tzinfo=UTC)


def home(*p):
    return os.path.join(os.path.expanduser("~"), *p)


# ------------------------------------------------------------------ launcher
LAUNCHER_LINE = re.compile(r"^(\d{8}T\d{6}Z) launcher-fallback reason=(\S+) FINDING(?: detail=(.*))?$")
LAUNCHER_LOOKBACK = dt.timedelta(minutes=15)
SUMMARY_TAIL = 1024 * 1024


def check_launcher_fallback(summary, state, now):
    """One launcher_fallback finding when summary.log has `launcher-fallback` lines newer
    than the last run's (15 minutes back on a first run). Each tick's line counts in one
    run only, so a single fallback is announced once and an issue is filed only when the
    next tick falls back too."""
    last = state.get("launcher_fallback_seen")
    since = parse_stamp(last) if last else now - LAUNCHER_LOOKBACK
    try:
        with open(summary, "rb") as fh:
            fh.seek(0, os.SEEK_END)
            fh.seek(max(0, fh.tell() - SUMMARY_TAIL))
            text = fh.read().decode("utf-8", "replace")
    except OSError:
        return []
    hits = []
    for line in text.splitlines():
        m = LAUNCHER_LINE.match(line)
        if not m:
            continue
        t = parse_stamp(m.group(1))
        if since < t <= now:
            hits.append((t, m.group(2), m.group(3) or "", line))
    if not hits:
        return []
    state["launcher_fallback_seen"] = stamp_of(max(h[0] for h in hits))
    t, reason, detail, _ = hits[-1]
    return [dict(kind="launcher_fallback", repo="-", lane="steward-tick", key="launcher_fallback:steward-tick",
                 detail=f"tick ran direct (reason={reason}) {len(hits)} time(s) since last run; latest {detail}"[:200],
                 evidence=[h[3][:200] for h in hits[-5:]])]


def stamp_of(t):
    return t.strftime("%Y%m%dT%H%M%SZ")


# ------------------------------------------------------------------ ticks
FULL_OBJECT_ID = re.compile(r"(?:[0-9a-f]{40}|[0-9a-f]{64})")


def valid_tick_action(value):
    return value is None or (isinstance(value, dict) and all(
        value.get(field) is None or isinstance(value[field], str)
        for field in ("actor", "action")))


def recent_ticks(log_dir, now, span, known_repos=()):
    """{repo: [(t, rows|None)]} from live tick files newer than now-span."""
    start = now - span
    per_repo = {}
    unreadable = {}
    try:
        names = os.listdir(log_dir)
    except OSError:
        return per_repo
    for name in sorted(names):
        m = STAMP_RE.search(name)
        if not m or name.startswith(("fleet-invariants-", "loss-report-")):
            continue
        t = parse_stamp(m.group(1))
        if t < start or t > now:
            continue
        try:
            with open(os.path.join(log_dir, name), "rb") as fh:
                d = json.loads(fh.read())
            repos = d["repos"]
            if not isinstance(repos, list) or not repos:
                raise ValueError("tick must contain repository results")
        except Exception:
            unreadable.setdefault(name[:m.start()].casefold(), []).append((t, None))
            continue
        for r in repos:
            repo = r.get("repo") if isinstance(r, dict) else None
            if not isinstance(repo, str) or not repo:
                unreadable.setdefault(name[:m.start()].casefold(), []).append((t, None))
                continue
            prs = r.get("prs")
            dwell = r.get("dwell") if isinstance(r.get("dwell"), dict) else {}
            overdue = dwell.get("overdue", [])
            if r.get("errors") or not isinstance(prs, list) or not isinstance(overdue, list) or any(
                    not isinstance(p, dict) or type(p.get("number")) is not int
                    or p["number"] <= 0 or not valid_tick_action(p.get("next_action"))
                    or (p.get("blocked_on") is not None and not isinstance(p["blocked_on"], str))
                    for p in prs) or any(
                    not isinstance(o, dict) or not valid_tick_action(o.get("next_action"))
                    for o in overdue):
                per_repo.setdefault(repo, [])
                unreadable.setdefault(repo.replace("/", "_").casefold(), []).append((t, None))
                continue
            stuck = {}
            base_stalled = []
            stale_holds = {}
            for o in overdue:
                if isinstance(o, dict) and o.get("state") == "approved_stuck" and isinstance(o.get("pr"), int):
                    stuck[o["pr"]] = {"head": str(o.get("head") or ""), "blocked_on": str(o.get("blocked_on") or "unknown"),
                                      "age": o.get("age_minutes"), "entered": o.get("entered_at")}
                if isinstance(o, dict) and o.get("state") == "base_stalled":
                    base_stalled.append({"head": str(o.get("base_head") or o.get("head") or "?"),
                                         "pr": o.get("pr"), "age": o.get("age_minutes"),
                                         "failed_job": o.get("failed_job") or "unknown"})
                if (isinstance(o, dict) and o.get("state") == "held"
                        and o.get("stale_hold") is True and isinstance(o.get("pr"), int)):
                    stale_holds[o["pr"]] = o
            rows = {}
            required = r.get("required_contexts")
            if not isinstance(required, list):
                required = []
            for p in prs:
                na = p.get("next_action") or {}
                stale = stale_holds.get(p["number"])
                head = p.get("head_sha")
                if stale and (not isinstance(head, str) or not FULL_OBJECT_ID.fullmatch(head)
                              or stale.get("head") != head
                              or stale.get("blocked_on") != p.get("blocked_on")):
                    stale = None
                rows[p["number"]] = {"head": p.get("head_sha"), "token": p.get("blocked_on") or "unknown",
                                     "actor": na.get("actor"), "stop": bool(na.get("stop")),
                                     "since": parse_iso(p.get("since")), "deferred": read_deferred(p),
                                     "loop": (p.get("loop") or {}).get("state") if isinstance(p.get("loop"), dict) else None,
                                     "loop_since": parse_iso((p.get("loop") or {}).get("since")) if isinstance(p.get("loop"), dict) else None,
                                     "required": [c for c in required if isinstance(c, str)],
                                     "stuck": stuck.get(p["number"]), "stale_hold": stale}
            rows["_base_stalled"] = base_stalled
            rows["_held"] = held_summary(r)
            bo = dwell.get("base_observed")
            rows["_base_observed"] = bo if isinstance(bo, str) and bo else None
            be = dwell.get("base_eligible")
            rows["_base_eligible"] = be if isinstance(be, int) and not isinstance(be, bool) else None
            enabled = dwell.get("base_stalled_enabled")
            rows["_base_enabled"] = enabled if isinstance(enabled, bool) else None
            per_repo.setdefault(r["repo"], []).append((t, rows))
    for repo in known_repos:
        if repo.replace("/", "_").casefold() in unreadable:
            per_repo.setdefault(repo, [])
    for repo, v in per_repo.items():
        v.extend(unreadable.get(repo.replace("/", "_").casefold(), []))
        v.sort(key=lambda x: x[0])
    return per_repo


READ_ERROR_RE = re.compile(r"HTTP 50\d|timed out|unreadable|cannot read|read failed")


def read_deferred(p):
    """A PR the pass could not read this tick (a transient 5xx or timeout): it was
    neither judged nor refused, so it is unobserved, never an event. Mirrors the
    `read_deferred=` split in shipyard-steward-tick.sh."""
    err = p.get("error")
    if err is None:
        return False
    kind = p.get("error_kind")
    return kind == "read" or (kind is None and bool(READ_ERROR_RE.search(str(err))))


def latest_valid(ticks):
    for t, rows in reversed(ticks):
        if rows is not None:
            return t, rows
    return None, None


def check_drain_stall(per_repo, now, sup=None):
    out = []
    for repo, ticks in per_repo.items():
        valid = [(t, r) for t, r in ticks if r is not None]
        if not valid:
            continue
        t_last, rows = valid[-1]
        if now - t_last > dt.timedelta(minutes=30):
            continue  # no fresh observation: not a verdict
        if t_last - valid[0][0] < STALL_WINDOW - dt.timedelta(minutes=15):
            continue  # not enough history to say nothing merged in 2 h
        waiting = []
        for pr, o in rows.items():
            if not isinstance(pr, int):
                continue
            if (o["deferred"] or classify(o["token"], o["actor"], o["stop"]) != "actionable"
                    or (o["since"] or t_last) > t_last - STALL_WINDOW):
                continue
            why = no_page_reason(o, t_last)
            if why:
                count_suppressed(sup, (repo, pr, why))
            else:
                waiting.append(pr)
        if not waiting:
            continue
        merged = 0
        for (t0, r0), (t1, r1) in zip(valid, valid[1:]):
            for pr, o in r0.items():
                if pr not in r1 and o["token"].split(":", 1)[0] in MERGE_FROM and t1 >= now - STALL_WINDOW:
                    merged += 1
        if merged == 0:
            out.append(dict(kind="drain_stall", repo=repo, lane="-", key=f"drain_stall:{repo}",
                            detail=f"{len(waiting)} actionable PR(s) waiting 2h+, none merged in 2h, e.g. "
                                   + ",".join(f"#{n}" for n in sorted(waiting)[:5]),
                            evidence=[f"{repo}#{n} {rows[n]['token']} actor={rows[n]['actor']}" for n in sorted(waiting)[:5]]))
    return out


def check_stale_hold(per_repo, now, sup=None):
    out = []
    for repo, ticks in per_repo.items():
        t_last, rows = latest_valid(ticks)
        if rows is None or now - t_last > TICK_FRESH:
            continue
        latest_tick_readable = ticks[-1][1] is not None
        old = []
        for pr, o in rows.items():
            if not isinstance(pr, int):
                continue
            if o["deferred"] or not (o["token"] == "held" or o["token"].startswith("held:")):
                continue
            if not o["stale_hold"] and (not o["since"] or t_last - o["since"] < STALE_HOLD):
                continue
            why = no_page_reason(o, t_last)
            if why:
                count_suppressed(sup, (repo, pr, why))
            else:
                old.append(pr)
        if old:
            listed = sorted(old, key=lambda pr: (not rows[pr]["stale_hold"], pr))[:5]
            evidence = []
            for pr in listed:
                row = rows[pr]
                stale = row["stale_hold"] or {}
                since = row["since"] or parse_iso(stale.get("entered_at"))
                line = f"{repo}#{pr} {row['token']} since {since.isoformat() if since else 'unknown'}"
                action = (stale.get("next_action") or {}).get("action") if latest_tick_readable else None
                evidence.append(f"{line}. {action}" if action else line)
            out.append(dict(kind="stale_hold", repo=repo, lane="-", key=f"stale_hold:{repo}",
                            detail=f"{len(old)} PR(s) with overdue HOLDs: " + ",".join(f"#{n}" for n in listed),
                            evidence=evidence, latest_tick_readable=latest_tick_readable,
                            hold_prs=old))
    return out


def check_merge_group_stalled(per_repo, now, sup=None):
    """Rows the steward marked `merge_group_stalled:<context>` (can never finish) or
    `merge_group_never_started:<context>` (its workflows never started) in its latest
    tick, one finding kind each."""
    out = []
    kinds = (("merge_group_stalled", "merge group(s) can never finish"),
             ("merge_group_never_started", "merge group(s) whose workflows never started (check runners and the trigger)"))
    for repo, ticks in per_repo.items():
        t_last, rows = latest_valid(ticks)
        if rows is None or now - t_last > dt.timedelta(minutes=30):
            continue
        for kind, what in kinds:
            # Never suppressed: the steward says this merge group will not finish by itself.
            hits = sorted(pr for pr, o in rows.items() if isinstance(pr, int) and o["token"].startswith(f"{kind}:"))
            if hits:
                out.append(dict(kind=kind, repo=repo, lane="-", key=f"{kind}:{repo}",
                                detail=f"{len(hits)} {what}: " + ",".join(f"#{n}" for n in hits[:5]),
                                evidence=[f"{repo}#{n} {rows[n]['token']} since {rows[n]['since'].isoformat() if rows[n]['since'] else 'unknown'}"
                                          for n in hits[:5]]))
    return out


def stuck_key(repo, pr, head):
    return f"stuck_approved:{repo}#{pr}@{(head or '?')[:12]}"


def stuck_open(per_repo, now):
    """(repos with a fresh valid tick, stuck keys of PRs open at that head in it). A
    stuck_approved finding clears only on evidence: its PR gone from a fresh tick (merged
    or closed) or at another head. Row absence alone, or a stale or failed tick, keeps it."""
    repos, keys = set(), set()
    for repo, ticks in per_repo.items():
        t_last, rows = latest_valid(ticks)
        if rows is None or now - t_last > dt.timedelta(minutes=30):
            continue
        repos.add(repo)
        keys.update(stuck_key(repo, pr, o["head"]) for pr, o in rows.items() if isinstance(pr, int))
    return repos, keys


def check_stuck_approved(per_repo, now):
    """PRs the steward's latest tick reports `approved_stuck`: approved at their exact head,
    every required check green, and not merged or queued past its bound. One finding per PR
    and head, naming why the steward has not merged it. Never suppressed: an approved green
    PR that does not merge is always worth a page."""
    out = []
    for repo, ticks in per_repo.items():
        t_last, rows = latest_valid(ticks)
        if rows is None or now - t_last > dt.timedelta(minutes=30):
            continue
        for pr in sorted(k for k in rows if isinstance(k, int)):
            st = rows[pr].get("stuck")
            if not st or (st["head"] and rows[pr]["head"] and st["head"] != rows[pr]["head"]):
                continue
            head = st["head"] or rows[pr]["head"] or "?"
            reason = re.sub(r"[\s;]+", "_", st["blocked_on"])
            out.append(dict(kind="stuck_approved", repo=repo, lane="-", key=stuck_key(repo, pr, head),
                            detail=f"#{pr} approved and required-green, unmerged {st['age']}m, blocked_on={reason}",
                            evidence=[f"{repo}#{pr} head {head} blocked_on {st['blocked_on']} since {st['entered']}"]))
    return out


TICK_FRESH = dt.timedelta(minutes=30)


def check_base_stalled(per_repo, now):
    """One finding per repository and unchanged base head."""
    out = []
    for repo, ticks in per_repo.items():
        t_last, rows = latest_valid(ticks)
        if rows is None or now - t_last > TICK_FRESH:
            continue
        for item in rows.get("_base_stalled", []):
            head = item.get("head") or "?"
            job = item.get("failed_job") or "unknown"
            out.append(dict(kind="base_stalled", repo=repo, lane="-",
                            key=f"base_stalled:{repo}@{head}",
                            detail=f"base {head[:12]} unchanged {item.get('age')}m; oldest eligible PR #{item.get('pr')}; failed_job={job}",
                            evidence=[f"{repo} base {head} oldest eligible PR #{item.get('pr')} age={item.get('age')}m failed_job={job}"]))
    return out


def held_summary(r):
    """The steward's base-poison hold in one repository's tick, or None when it held
    nothing: the PRs it kept out of the queue (a `held_base_poisoned:` mutation part;
    `would_hold_` under dry-run holds nothing), the confirmed contexts, and each
    context's cause text (the failing check's own output title, else its first error
    line, as the steward read it)."""
    prs, from_tokens = [], []
    for p in r.get("prs") or []:
        mut = str(p.get("mutation") or "")
        m = HELD_PART.search(mut)
        if m:
            prs.append(p.get("number"))
            from_tokens.append(mut[m.end():])
    if not prs:
        return None
    bp = r.get("base_poison") if isinstance(r.get("base_poison"), dict) else {}
    confirmed = bp.get("confirmed")
    if isinstance(confirmed, list) and confirmed and all(isinstance(c, str) for c in confirmed):
        contexts = sorted(confirmed)
    else:
        contexts = sorted(set(from_tokens))
    health = bp.get("health") if isinstance(bp.get("health"), dict) else {}
    causes = {}
    health_contexts = health.get("contexts")
    for c in health_contexts if isinstance(health_contexts, list) else []:
        if isinstance(c, dict) and isinstance(c.get("context"), str) and c.get("first_error"):
            causes[c["context"]] = str(c["first_error"])
    return {"prs": sorted(n for n in prs if isinstance(n, int)), "contexts": contexts, "causes": causes}


def held_since(ticks):
    """(newest readable tick time, when its hold began, its hold summary). The hold began at
    the oldest tick of the unbroken held run: an unreadable tick neither breaks nor extends
    it, only a readable tick with nothing held ends it. (t, None, None) when nothing is held."""
    t_last, rows = latest_valid(ticks)
    if rows is None or not rows.get("_held"):
        return t_last, None, None
    start = t_last
    for t, r in reversed(ticks):
        if r is None:
            continue
        if not r.get("_held"):
            break
        start = t
    return t_last, start, rows["_held"]


def cause_text(text):
    """A check's cause text for an issue or a thread comment: one line, quoted, so an
    `@name` in it notifies nobody."""
    one = " ".join(str(text).split()).replace("`", "'")[:160]
    return f"`{one}`" if one else "no first error read"


def check_base_held(per_repo, now):
    """One finding per repository whose base-poison hold has kept approved, green PRs
    out of the merge queue for BASE_HELD or more, in its newest fresh tick. The key has
    no head and no context: one episode is one finding, cleared by a fresh tick that
    holds nothing."""
    out = []
    for repo, ticks in per_repo.items():
        t_last, start, held = held_since(ticks)
        if held is None or now - t_last > TICK_FRESH or t_last - start < BASE_HELD:
            continue
        age = int((t_last - start).total_seconds() // 60)
        ctx = ",".join(held["contexts"]) or "unknown"
        prs = held["prs"]
        # Full references: the alert is posted in another repository, where `#868` links elsewhere.
        shown = ", ".join(f"{repo}#{n}" for n in prs[:8]) + (" ..." if len(prs) > 8 else "")
        causes = [f"{c} cause: {cause_text(held['causes'].get(c, ''))}" for c in held["contexts"]] or [
            "cause: no first error read"]
        out.append(dict(kind="base_held", repo=repo, lane="-", key=f"base_held:{repo}",
                        detail=(f"{repo} base poisoned on {ctx}: merge queue admission held {age}m+ "
                                f"(since {start.isoformat(timespec='minutes')}), {len(prs)} PR(s) held: {shown}; "
                                + "; ".join(causes)),
                        evidence=[f"{repo} held_base_poisoned:{ctx} since {start.isoformat(timespec='minutes')}",
                                  *[f"{repo} {line}" for line in causes]]))
    return out


# ----------------------------------------------------------------- claims
def latest_attempts(runner_dir):
    """{(repo, pr): head} from repair-attempts.log lines `epoch owner/repo#pr head tier`."""
    res = {}
    try:
        with open(os.path.join(runner_dir, "repair-attempts.log")) as fh:
            for line in fh:
                p = line.split()
                if len(p) >= 3 and "#" in p[1]:
                    repo, _, pr = p[1].rpartition("#")
                    if pr.isdigit():
                        res[(repo, int(pr))] = p[2]
    except OSError:
        pass
    return res


def live_claims(runner_dir, now):
    """{(repo-stem, pr)} with a repair claim whose pid file is younger than STUCK_CLAIM.
    An older one is `stuck_claim`'s to report, not a reason to stay quiet here."""
    live = set()
    for d in glob.glob(os.path.join(runner_dir, "repair-claims", "*")):
        stem, _, pr = os.path.basename(d).rpartition("_")
        try:
            claimed = dt.datetime.fromtimestamp(os.path.getmtime(os.path.join(d, "pid")), UTC)
        except OSError:
            continue
        if pr.isdigit() and now - claimed < STUCK_CLAIM:
            live.add((stem, int(pr)))
    return live


def check_dwell(per_repo, runner_dir, now, sup=None):
    """PR rows the steward's own loop (the tick's `loop.state`) has read as dirty, required-red
    or awaiting review past the bound in DWELL_BOUNDS, with no live repair claim. Aged from the
    loop's own `since` (when it entered that state), never the row's `since`, which for a dirty
    row is the head's push time. Reads the tick only, so it adds no GitHub call. One finding per repository and kind."""
    out = []
    claims = live_claims(runner_dir, now)
    for repo, ticks in sorted(per_repo.items()):
        t_last, rows = latest_valid(ticks)
        if rows is None or now - t_last > TICK_FRESH:
            continue
        for kind, (state, bound, what) in DWELL_BOUNDS.items():
            late = []
            for pr, o in sorted((k, v) for k, v in rows.items() if isinstance(k, int)):
                if o["loop"] != state or o["deferred"] or not o["loop_since"] or t_last - o["loop_since"] < bound:
                    continue
                if (repo.replace("/", "_"), pr) in claims:
                    continue
                why = no_page_reason(o, t_last)
                if why:
                    count_suppressed(sup, (repo, pr, why))
                else:
                    late.append(pr)
            if late:
                out.append(dict(kind=kind, repo=repo, lane="-", key=f"{kind}:{repo}",
                                detail=f"{len(late)} PR(s) {what} for {int(bound.total_seconds() // 60)}m or more: "
                                       + ",".join(f"#{n}" for n in late[:5]),
                                evidence=[f"{repo}#{n} head {rows[n]['head']} {state} since {rows[n]['loop_since'].isoformat()}"
                                          for n in late[:5]]))
    return out


def check_stuck_claims(per_repo, runner_dir, now, sup=None):
    out = []
    names = {r.replace("/", "_"): r for r in per_repo}
    attempts = latest_attempts(runner_dir)
    for d in sorted(glob.glob(os.path.join(runner_dir, "repair-claims", "*"))):
        base = os.path.basename(d)
        stem, _, pr = base.rpartition("_")
        repo = names.get(stem)
        pidf = os.path.join(d, "pid")
        if not (repo and pr.isdigit() and os.path.exists(pidf)):
            continue
        t_last, rows = latest_valid(per_repo[repo])
        if rows is None or int(pr) not in rows:
            continue
        claimed = dt.datetime.fromtimestamp(os.path.getmtime(pidf), UTC)
        age = now - claimed
        if age < STUCK_CLAIM:
            continue
        # Drain-watch cannot tell progress from a heartbeat in the claim dir, so a
        # stuck claim keeps paging whatever was written there.
        why = no_page_reason(rows[int(pr)], t_last)
        if why:
            count_suppressed(sup, (repo, int(pr), why))
            continue
        claim_head = attempts.get((repo, int(pr)))
        if claim_head and rows[int(pr)]["head"] == claim_head:
            out.append(dict(kind="stuck_claim", repo=repo, lane="repair", key=f"stuck_claim:{repo}#{pr}",
                            detail=f"#{pr} claimed {int(age.total_seconds() // 60)}m ago, head {claim_head[:8]} unchanged",
                            evidence=[f"{base}/pid mtime {claimed.isoformat()}; head at claim {claim_head}; head now {rows[int(pr)]['head']}"]))
    return out


# ------------------------------------------------------------ pass faults
def scan_logs(fleet_dir, state, from_start, now=None):
    """Count new matching lines since the stored offsets. Mutates state['offsets'].

    A line with a leading ISO timestamp is attributed to that time; a line without
    one to the preceding timestamped line (carried across runs per file). A line
    attributed to a time before the cutoff (last run minus 15 min, or 2 h before
    now on a first run) is old content, not a new fault, and is not counted. A line
    with no timestamp anywhere before it cannot be proven old and is counted.
    """
    now = now or dt.datetime.now(UTC)
    last_run = parse_iso(state.get("last_run"))
    if last_run:
        cutoff = last_run - CUTOFF_SLACK
    elif from_start:
        cutoff = None  # --from-start with no prior run: count everything, however old
    else:
        cutoff = now - FIRST_RUN_LOOKBACK
    state["last_run"] = now.isoformat(timespec="seconds")
    offs = state.setdefault("offsets", {})
    found = {}
    seeded = bool(offs) or from_start
    files = []
    for g in LOG_GLOBS:
        files += glob.glob(os.path.join(fleet_dir, g))
    for f in sorted(set(files)):
        try:
            st = os.stat(f)
        except OSError:
            continue
        rec = offs.get(f)
        if rec is None and not seeded:
            # first ever run: do not count history, but remember its last timestamp so
            # an untimestamped continuation line later is attributed to it
            ts = None
            try:
                with open(f, "rb") as fh:
                    fh.seek(max(0, st.st_size - 65536))
                    for line in fh.read().decode("utf-8", "replace").splitlines():
                        m = LINE_TS.match(line)
                        if m:
                            ts = parse_iso(m.group(1)) or ts
            except OSError:
                pass
            offs[f] = {"inode": st.st_ino, "offset": st.st_size, "ts": ts.isoformat() if ts else None}
            continue
        start = 0
        line_ts = None
        if rec and rec["inode"] == st.st_ino and rec["offset"] <= st.st_size:
            start = rec["offset"]
            line_ts = parse_iso(rec.get("ts"))
        end = st.st_size
        if end - start > MAX_READ:
            start = end - MAX_READ
        try:
            with open(f, "rb") as fh:
                fh.seek(start)
                data = fh.read(end - start)
        except OSError:
            continue
        cut = data.rfind(b"\n")
        if cut < 0:
            consumed = 0
            text = b""
        else:
            consumed = cut + 1
            text = data[:consumed]
        lane = os.path.basename(f).split(".")[0]
        for line in text.decode("utf-8", "replace").splitlines():
            m = LINE_TS.match(line)
            if m:
                line_ts = parse_iso(m.group(1)) or line_ts
            if cutoff is not None and line_ts is not None and line_ts < cutoff:
                continue
            for sig in SIGNATURES:
                if sig in line:
                    e = found.setdefault((lane, sig), {"count": 0, "evidence": []})
                    e["count"] += 1
                    if len(e["evidence"]) < 3:
                        e["evidence"].append(f"{os.path.basename(f)}: {line.strip()[:200]}")
        offs[f] = {"inode": st.st_ino, "offset": start + consumed,
                   "ts": line_ts.isoformat() if line_ts else None}
    out = []
    for (lane, sig), e in sorted(found.items()):
        out.append(dict(kind="pass_fault", repo="-", lane=lane, key=f"pass_fault:{lane}:{sig}",
                        detail=f"{sig} x{e['count']}", evidence=e["evidence"], occurrences=e["count"]))
    return out


# ------------------------------------------------------------------ issues
class Issues:
    def __init__(self, ghapp, repo=ISSUE_REPO):
        self.ghapp, self.repo = ghapp, repo

    def api(self, *args):
        r = subprocess.run([self.ghapp, "api", *args], capture_output=True, text=True, timeout=60)
        if r.returncode != 0:
            raise RuntimeError((r.stderr or r.stdout)[:200])
        return json.loads(r.stdout) if r.stdout.strip() else {}

    @staticmethod
    def marker(key):
        return f"<!-- drain-watch:{key} -->"

    def find(self, key):
        for page in range(1, 101):
            items = self.api(f"repos/{self.repo}/issues?labels={LABEL}&state=all&per_page=100&page={page}")
            if not isinstance(items, list):
                raise RuntimeError("issue list response is not an array")
            for it in items:
                body = it.get("body") or ""
                if "pull_request" not in it and body.partition("\n")[0] == self.marker(key):
                    return it
            if len(items) < 100:
                return None
        raise RuntimeError("issue lookup exceeded 100 pages")

    def body(self, f, st):
        ev = "\n".join(f"- {e}" for e in f["evidence"])
        return (f"{self.marker(f['key'])}\n\nDrain watch finding `{f['key']}`.\n\n"
                f"- kind: {f['kind']}\n- repo: {f['repo']}\n- lane: {f['lane']}\n- detail: {f['detail']}\n"
                f"- first seen: {st['first_seen']}\n- runs seen: {st['runs']}\n- occurrences: {st.get('occurrences', 0)}\n\n"
                f"Evidence:\n{ev}\n\nThis issue is opened and closed by `tools/metrics/drain_watch.py`; "
                "it closes itself after the finding has been absent for 3 runs.\n")

    def upsert(self, f, st):
        n = st.get("issue")
        it = None
        if n and f["kind"] == "stale_hold":
            it = self.api(f"repos/{self.repo}/issues/{n}")
            if (it.get("number") != n or it.get("state") not in ("open", "closed")
                    or (it.get("body") or "").partition("\n")[0] != self.marker(f["key"])):
                raise RuntimeError("retained HOLD issue could not be verified")
        if not n:
            it = self.find(f["key"])
            if it:
                n = it["number"]
        if it and it.get("state") == "closed":
            endpoint = f"repos/{self.repo}/issues/{n}"
            if f["kind"] == "stale_hold":
                if not (f.get("latest_tick_readable") and f["hold_prs"]):
                    return n
                body = self.body(f, st)
                self.api(endpoint, "-X", "PATCH", "-f", "state=open", "-f", f"body={body}")
                reopened = self.api(endpoint)
                if (reopened.get("number") != n or reopened.get("state") != "open"
                        or reopened.get("body") != body):
                    raise RuntimeError("reopened HOLD issue could not be verified")
                return n
            self.api(endpoint, "-X", "PATCH", "-f", "state=open")
        if not n:
            r = self.api(f"repos/{self.repo}/issues", "-f", f"title=drain-watch: {f['key']}",
                         "-f", f"body={self.body(f, st)}", "-f", f"labels[]={LABEL}")
            n = r["number"]
        else:
            self.api(f"repos/{self.repo}/issues/{n}", "-X", "PATCH", "-f", f"body={self.body(f, st)}")
        return n

    def close(self, n, key):
        self.api(f"repos/{self.repo}/issues/{n}/comments", "-f", "body=Cleared: the finding was absent for 3 consecutive runs.")
        self.api(f"repos/{self.repo}/issues/{n}", "-X", "PATCH", "-f", "state=closed")


# --------------------------------------------------------------------- run
def load_state(path):
    try:
        with open(path) as fh:
            s = json.load(fh)
        return s if isinstance(s, dict) else {}
    except Exception:
        return {}


def save_state(path, s):
    tmp = path + ".tmp"
    with open(tmp, "w") as fh:
        json.dump(s, fh, indent=1)
    os.replace(tmp, path)


def collect(a, now, state):
    # Enough history to date a hold past its bound, whatever the bound is set to.
    open_hold_repos = {key.removeprefix("stale_hold:") for key, finding in state.get("findings", {}).items()
                       if key.startswith("stale_hold:") and finding.get("issue")}
    span = max(STALL_WINDOW, BASE_HELD) + dt.timedelta(minutes=30)
    per_repo = recent_ticks(a.log_dir, now, span, open_hold_repos)
    f = []
    sup = set()
    state["_sup_run"] = sup
    f += check_drain_stall(per_repo, now, sup)
    f += check_stale_hold(per_repo, now, sup)
    f += check_merge_group_stalled(per_repo, now, sup)
    f += check_stuck_approved(per_repo, now)
    f += check_dwell(per_repo, a.runner_dir, now, sup)
    f += check_base_stalled(per_repo, now)
    f += check_base_held(per_repo, now)
    state["_stuck_open"] = stuck_open(per_repo, now)
    state["_hold_unobserved_prs"] = {
        repo: {pr for pr, row in rows.items() if isinstance(pr, int)
               and (row["deferred"] or hold_unobserved_token(row["token"]))}
        for repo, ticks in per_repo.items()
        for t_last, rows in ticks[-1:]
        if rows is not None and now - t_last <= TICK_FRESH
    }
    state["_hold_unavailable_repos"] = {
        repo for repo, ticks in per_repo.items() if ticks and ticks[-1][1] is None
    } | open_hold_repos.difference(state["_hold_unobserved_prs"])
    current_base = {finding["key"] for finding in f if finding.get("kind") == "base_stalled"}
    # An absent base finding is authoritative only for a fresh, readable tick.
    # Preserve the prior alarm for repositories whose newest observation is
    # stale or unavailable; otherwise cleanup would close an active incident.
    for key in state.get("findings", {}):
        if not key.startswith("base_stalled:") or key in current_base:
            continue
        repo = key[len("base_stalled:"):].split("@", 1)[0]
        # The NEWEST tick decides: an unreadable or errored newest tick must not
        # fall back to an older valid row.
        ticks = per_repo.get(repo, [])
        t_last, rows = ticks[-1] if ticks else (None, None)
        if rows is None or now - t_last > TICK_FRESH:
            current_base.add(key)
            continue
        # A fresh tick clears the alarm only on affirmative evidence: it observed
        # a base head different from the alarm's (the base moved), or the same
        # head with an explicit empty eligible set. Anything less keeps it.
        observed = rows.get("_base_observed")
        head = key.split("@", 1)[1]
        # A fresh report explicitly records that the detector is disabled. This
        # is affirmative clear evidence even when eligible PRs remain present;
        # without it, the old issue would stay open forever after config=0.
        if rows.get("_base_enabled") is False:
            continue
        moved = observed is not None and observed != head
        none_waiting = observed == head and rows.get("_base_eligible") == 0
        if not (moved or none_waiting):
            current_base.add(key)
    # A base_held finding clears only on a fresh, readable tick of its repository that
    # holds nothing. A stale or unreadable newest tick keeps it, as for base_stalled.
    held_now = {finding["key"] for finding in f if finding.get("kind") == "base_held"}
    for key in state.get("findings", {}):
        if not key.startswith("base_held:") or key in held_now:
            continue
        ticks = per_repo.get(key[len("base_held:"):], [])
        t_last, rows = ticks[-1] if ticks else (None, None)
        if rows is None or now - t_last > TICK_FRESH or rows.get("_held"):
            current_base.add(key)
    state["_base_open"] = current_base
    f += check_stuck_claims(per_repo, a.runner_dir, now, sup)
    f += scan_logs(a.fleet_dir, state, a.from_start, now)
    f += check_launcher_fallback(a.summary, state, now)
    return f


def run(a, now=None, issues=None):
    """One watch run. Returns the lines it announced or would announce."""
    now = now or dt.datetime.now(UTC)
    stamp = now.strftime("%Y%m%dT%H%M%SZ")
    state = load_state(a.state)
    findings_state = state.setdefault("findings", {})
    lines, actions = [], []
    issues = issues or Issues(a.ghapp)
    unresolved_writes = set()
    for key, st in findings_state.items():
        if not key.startswith("stale_hold:") or not st.get("pending") or st.get("issue"):
            continue
        if a.dry_run:
            actions.append(f"would look up pending issue for {key}")
            unresolved_writes.add(key)
            continue
        try:
            existing = issues.find(key)
            if existing is None or existing.get("state") == "closed":
                # A fresh finding must go through upsert to reopen a closed issue.
                st.pop("pending")
            elif existing.get("state") == "open":
                st.update(issue=existing["number"], issue_updated=0)
            else:
                raise RuntimeError("pending HOLD issue state is unreadable")
        except Exception as exc:
            unresolved_writes.add(key)
            lines.append(f"{stamp} drain-watch ERROR issue lookup {key}: {str(exc)[:100]}")
    findings = collect(a, now, state)
    holds = {f["key"]: f for f in findings if f["kind"] == "stale_hold"}
    for repo, unobserved in state["_hold_unobserved_prs"].items():
        key = f"stale_hold:{repo}"
        prior = findings_state.get(key, {})
        unresolved = sorted(unobserved.intersection(prior.get("hold_prs", unobserved)))
        if not unresolved:
            continue
        hold = holds.get(key)
        if hold is None and prior.get("issue"):
            hold = dict(kind="stale_hold", repo=repo, lane="-", key=key, evidence=[],
                        detail="HOLD status could not be verified", latest_tick_readable=True,
                        hold_prs=[], occurrences=0)
            findings.append(hold)
        if hold is not None:
            hold["evidence"].extend(
                f"[{repo}#{pr}](https://github.com/{repo}/pull/{pr}) HOLD status could not be verified."
                for pr in unresolved
            )
    for repo in state.pop("_hold_unavailable_repos"):
        key = f"stale_hold:{repo}"
        prior = findings_state.get(key, {})
        if not prior.get("issue"):
            continue
        hold = holds.get(key)
        if hold is None:
            hold = dict(kind="stale_hold", repo=repo, lane="-", key=key,
                        hold_prs=prior.get("hold_prs", []), occurrences=0)
            findings.append(hold)
        hold.update(detail="HOLD status could not be verified",
                    evidence=["No fresh, readable repository tick. Verify the current head and HOLD before acting."],
                    latest_tick_readable=False)
    seen = {f["key"] for f in findings}
    day = now.strftime("%Y-%m-%d")
    for k in ("pages", "suppressed", "suppressed_seen"):
        for old in sorted(state.get(k, {}))[:-14]:
            del state[k][old]  # keep two weeks of daily counts
    seen_sup = state.setdefault("suppressed_seen", {}).setdefault(day, [])
    for repo_, pr_, reason in sorted(state.pop("_sup_run", set())):
        k = f"{repo_}#{pr_}:{reason}"  # distinct (PR, reason) per day, not per tick
        if k not in seen_sup:
            seen_sup.append(k)
            d = state.setdefault("suppressed", {}).setdefault(day, {})
            d[reason] = d.get(reason, 0) + 1
    for f in findings:
        st = findings_state.get(f["key"])
        new = st is None
        if new:
            st = findings_state[f["key"]] = {"first_seen": now.isoformat(timespec="seconds"), "runs": 0,
                                             "absent": 0, "occurrences": 0, "issue": None, "issue_updated": 0}
        if f["kind"] == "stale_hold" and st.get("absent"):
            st["issue_updated"] = 0
        st["runs"] += 1
        st["absent"] = 0
        st["occurrences"] += f.get("occurrences", 1)
        if new:
            d = state.setdefault("pages", {}).setdefault(day, {})
            d[f["kind"]] = d.get(f["kind"], 0) + 1
            lines.append(f"{stamp} drain-watch kind={f['kind']} repo={f['repo']} lane={f['lane']} "
                         f"detail={f['detail'].replace(' ', '_')} first_seen={st['first_seen']} count={st['runs']}")
        st["detail"] = f["detail"]  # the newest reading; fleet alerts show it first
        current_evidence = f["evidence"]
        if f["kind"] == "stale_hold":
            if st.get("evidence") != current_evidence:
                st["issue_updated"] = 0
            st["evidence"] = current_evidence
            if f["latest_tick_readable"]:
                unobserved = state["_hold_unobserved_prs"].get(f["repo"], set())
                held = unobserved.intersection(st.get("hold_prs", unobserved))
                st["hold_prs"] = sorted(held.union(f["hold_prs"]))
            else:
                if f["hold_prs"]:
                    st.setdefault("hold_prs", f["hold_prs"])
        else:
            previous = st.get("evidence", [])
            st["evidence"] = (previous + [e for e in current_evidence if e not in previous])[:6]
    # File or refresh issues. A finding whose issue call failed stays `pending` in the
    # state with its evidence and is retried on later runs even if its log lines are
    # gone (the log offset has already moved past them).
    current = {f["key"]: f for f in findings}
    for key, st in findings_state.items():
        if st["runs"] < 2 or key in unresolved_writes:
            continue
        pending = st.get("pending")
        f = current.get(key)
        if key.startswith("stale_hold:"):
            if not st.get("issue") and (f is None or not f["latest_tick_readable"]):
                continue
            if f is None:
                repo = key.removeprefix("stale_hold:")
                if repo not in state["_hold_unobserved_prs"]:
                    continue
                detail = "The latest tick reported no overdue HOLDs"
                evidence = ["The previous repair instructions have expired."]
                if st.get("evidence") != evidence:
                    st["issue_updated"] = 0
                st.update(detail=detail, evidence=evidence)
                f = dict(kind="stale_hold", repo=repo, lane="-", key=key,
                         detail=detail, evidence=evidence)
        if f is None and pending is None:
            continue
        f = dict(f or pending, evidence=st.get("evidence") or (pending or f)["evidence"])
        due = pending is not None or not st["issue"] or time.time() - st.get("issue_updated", 0) >= ISSUE_UPDATE_EVERY
        if not due:
            continue
        if a.dry_run:
            actions.append(f"would file/update issue for {key}")
            continue
        if key.startswith("stale_hold:") and not st.get("issue"):
            st["pending"] = f
            # Leave other findings and log offsets for the end-of-run checkpoint.
            durable = load_state(a.state)
            durable.setdefault("findings", {})[key] = st
            save_state(a.state, durable)
        try:
            st["issue"] = issues.upsert(f, st)
            st["issue_updated"] = time.time()
            st.pop("pending", None)
        except Exception as exc:
            st["pending"] = {k: f[k] for k in ("kind", "repo", "lane", "key", "detail", "evidence")}
            lines.append(f"{stamp} drain-watch ERROR issue {key}: {str(exc)[:100]}")
    stuck_repos, stuck_keys = state.pop("_stuck_open", (set(), set()))
    base_open = state.pop("_base_open", set())
    hold_unobserved_prs = state.pop("_hold_unobserved_prs", {})
    for key in list(findings_state):
        if key in seen:
            continue
        st = findings_state[key]
        stuck = key.startswith("stuck_approved:")
        base = key.startswith(("base_stalled:", "base_held:"))
        if key.startswith("stale_hold:"):
            unobserved = hold_unobserved_prs.get(key.removeprefix("stale_hold:"))
            if unobserved is None or not unobserved.isdisjoint(st.get("hold_prs", unobserved)):
                continue
        if stuck:
            # Cleared only on evidence the PR merged, closed or moved: absent from a
            # fresh tick of its repository, or there at another head. A missing row
            # (the steward not judging it eligible this pass) or a stale tick keeps it.
            repo = key[len("stuck_approved:"):].rsplit("#", 1)[0]
            if repo not in stuck_repos or key in stuck_keys:
                continue
        if base and key not in base_open:
            # Base findings clear as soon as a later fresh tick reports a
            # different head or no eligible PR (base_stalled), or nothing held
            # (base_held).
            if st.get("issue"):
                if a.dry_run:
                    actions.append(f"would close issue #{st['issue']} for {key}")
                else:
                    try:
                        issues.close(st["issue"], key)
                    except Exception as exc:
                        lines.append(f"{stamp} drain-watch ERROR close {key}: {str(exc)[:100]}")
                        continue
            del findings_state[key]
            continue
        if base:
            # Still in base_open: a stale or unavailable tick, not evidence the
            # base moved. Keep the alarm without counting it absent, so the
            # generic CLEAR_RUNS path never closes it.
            continue
        st["absent"] = st.get("absent", 0) + 1
        if st.get("pending") and (not st.get("issue") or key.startswith("stale_hold:")):
            continue  # Finish the pending write before closing.
        if stuck or st["absent"] >= CLEAR_RUNS:
            if st.get("issue"):
                if a.dry_run:
                    actions.append(f"would close issue #{st['issue']} for {key}")
                else:
                    try:
                        issues.close(st["issue"], key)
                    except Exception as exc:
                        lines.append(f"{stamp} drain-watch ERROR close {key}: {str(exc)[:100]}")
                        continue
            del findings_state[key]
    if not a.dry_run:
        os.makedirs(os.path.dirname(a.state) or ".", exist_ok=True)
        save_state(a.state, state)
        if lines:
            with open(a.summary, "a") as fh:
                fh.write("\n".join(lines) + "\n")
    return lines, [x for x in actions if x], findings


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--log-dir", default=home("Library", "Logs", "shipyard-steward-tick"))
    ap.add_argument("--fleet-dir", default=home("Library", "Logs", "fleet-pass"))
    ap.add_argument("--runner-dir", default=home(".local", "share", "shipyard-steward", "pass-runner"))
    ap.add_argument("--state")
    ap.add_argument("--summary")
    ap.add_argument("--ghapp", default=os.environ.get("DRAIN_WATCH_GHAPP", "ghapp"))
    ap.add_argument("--now")
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--from-start", action="store_true", help="count log lines from the start on the first run instead of seeding at the end")
    ap.add_argument("--tick", action="store_true", help="always exit 0; take a lock; log failures as one line")
    a = ap.parse_args(argv)
    a.state = a.state or os.path.join(a.log_dir, "drain-watch-state.json")
    a.summary = a.summary or os.path.join(a.log_dir, "summary.log")
    now = parse_iso(a.now) if a.now else None
    if not a.tick:
        lines, actions, findings = run(a, now)
        for line in lines + actions:
            print(line)
        if a.dry_run:
            print(f"dry-run: {len(findings)} finding(s) this run")
        return 0
    lock = os.path.join(a.log_dir, ".drain-watch.lock")
    got = False
    try:
        try:
            os.mkdir(lock)
        except FileExistsError:
            if time.time() - os.path.getmtime(lock) > 600:
                os.rmdir(lock)
                os.mkdir(lock)
            else:
                return 0
        got = True
        run(a, now)
    except BaseException as exc:
        try:
            with open(a.summary, "a") as fh:
                fh.write(f"{dt.datetime.now(UTC):%Y%m%dT%H%M%SZ} drain-watch ERROR {type(exc).__name__}: {str(exc)[:120]}\n")
        except Exception:
            pass
    finally:
        if got:
            try:
                os.rmdir(lock)
            except OSError:
                pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
