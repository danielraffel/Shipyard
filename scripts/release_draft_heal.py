#!/usr/bin/env python3
"""Recover a release that stayed a draft because its release run failed.

`release.yml` keeps a release a draft until the macOS DMG is signed, attested
and published by the final job. If that run ends in failure (a runner that
cannot reach the Rust distribution servers, a Sigstore blip) nothing retries
it and the draft sits forever. This script runs from `release-heal.yml` on a
schedule and on every main push. For the release of the current Cargo version
it either does nothing (the release is published with every expected asset, even
when its run failed and the release was recovered by hand), re-runs the failed jobs of the release run (bounded by
MAX_ATTEMPTS), or exits non-zero with the exact reason. A run still in progress whose
current step has run past its stall threshold (see STALL_FLOOR_MINUTES) is
cancelled and re-run, within the same attempt cap. The attempt cap means an exhausted run fails every scheduled pass until a
newer release run exists; that is deliberate, a stuck draft stays visible.
It never edits the
release itself: publication stays inside the pipeline that attests the DMG.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import secrets
import subprocess
import sys
import time
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path

GRACE_MINUTES = 20
# release-heal.yml sets this to 0 for the pass a failed release run triggers
# (workflow_run): GitHub has already reported the run completed, so there is
# nothing to wait for, and a scheduled pass alone re-ran nothing for 30 to 50
# minutes (v0.461.0, v0.467.0 and v0.480.0 were all re-run by hand first).
GRACE_ENV = "RELEASE_HEAL_GRACE_MINUTES"
MAX_ATTEMPTS = 3
RELEASE_PAGE_SIZE = 100
# Drafts list ahead of published releases, so a backlog of abandoned drafts can
# push the current release past the first page; scan until the tag is found.
MAX_RELEASE_PAGES = 20
FAILED = {"failure", "timed_out", "startup_failure"}
# A run still in progress is cancelled and re-run when the step it is on has
# run longer than the largest of: STALL_FLOOR_MINUTES; STALL_MEDIAN_FACTOR times
# that step's median over the last STALL_HISTORY_RUNS green release runs; and
# the step's own timeout-minutes plus STALL_TIMEOUT_GRACE_MINUTES. The last term
# keeps heal from cutting short a step that bounds itself (a notarization retry
# can legitimately run 25 minutes), so heal only backs up a runner that failed
# to enforce a limit, or a step that has none. Step-level started_at is the
# progress signal: a run moving through its steps is never cancelled.
STALL_FLOOR_MINUTES = 20
STALL_MEDIAN_FACTOR = 3
STALL_TIMEOUT_GRACE_MINUTES = 5
STALL_HISTORY_RUNS = 10
CANCEL_SETTLE_SECS = 8 * 60
CANCEL_POLL_SECS = 20
RERUN_CONFIRM_SECS = 90
BLOCKED_LABEL = "release-blocked"
# Repository variable (passed as env) that lets heal cancel a stalled run.
CANCEL_STALLED_ENV = "RELEASE_HEAL_CANCEL_STALLED"


@dataclass(frozen=True)
class Decision:
    action: str  # "noop" | "rerun" | "cancel-rerun" | "cancel-blocker" | "resume-rerun" | "fail"
    reason: str
    run_id: int | None = None


def _parse(ts: str) -> datetime:
    return datetime.fromisoformat(ts.replace("Z", "+00:00"))


def decide(
    release: dict | None,
    run: dict | None,
    *,
    now: datetime,
    signing_enabled: bool,
    grace_minutes: int = GRACE_MINUTES,
    max_attempts: int = MAX_ATTEMPTS,
    failed_steps: str = "",
    expected_assets: tuple[str, ...] = (),
) -> Decision:
    """Pure decision over the release and the latest release run for its tag.

    A published release is healthy when it carries every expected asset,
    whatever its release run concluded: a release recovered by hand after its
    run exhausted its retries is done, not stuck.
    """
    if release is not None and not release.get("draft"):
        present = {a.get("name") for a in release.get("assets") or [] if isinstance(a, dict)}
        missing = [name for name in expected_assets if name not in present]
        if missing:
            return Decision(
                "fail",
                f"release is published but missing {len(missing)} expected asset(s): {', '.join(missing)}",
                run["id"] if run else None,
            )
        return Decision("noop", f"release is published with all {len(expected_assets)} expected assets"
                        if expected_assets else "release is already published")
    if not signing_enabled:
        return Decision("noop", "CI_MACOS_SIGNING_ENABLED is not 'true'; the draft is published by hand by design")
    if run is None:
        if release is None:
            return Decision("noop", "no release and no release run yet; auto-release tags first")
        return Decision("fail", "draft release exists but no release.yml run was found for its tag")
    if run.get("status") != "completed":
        return Decision("noop", f"release run {run['id']} is still {run.get('status')}")
    age = now - _parse(run["updated_at"])
    if age.total_seconds() < grace_minutes * 60:
        return Decision("noop", f"release run {run['id']} finished {int(age.total_seconds() // 60)} min ago; inside the grace window")
    conclusion = run.get("conclusion")
    if conclusion == "success":
        if release is None:
            return Decision("noop", "release run succeeded and no draft is visible")
        return Decision(
            "fail",
            f"release run {run['id']} succeeded but the release is still a draft; "
            "the publish step did not publish it (check the 'Publish the attested release' step)",
            run["id"],
        )
    if conclusion == "cancelled":
        # A maintainer may have cancelled on purpose, and a run superseded by
        # the release concurrency group is cancelled too; neither is resumed.
        return Decision(
            "fail",
            f"release run {run['id']} was cancelled; re-run it by hand or delete the draft",
            run["id"],
        )
    if conclusion in FAILED:
        attempt = int(run.get("run_attempt") or 1)
        if attempt >= max_attempts:
            return Decision(
                "fail",
                f"release run {run['id']} {conclusion} after {attempt} attempts; not retrying. "
                f"Failed: {failed_steps or 'see run logs'}",
                run["id"],
            )
        return Decision(
            "rerun",
            f"release run {run['id']} {conclusion} (attempt {attempt}/{max_attempts}): {failed_steps or 'see run logs'}",
            run["id"],
        )
    return Decision("noop", f"release run {run['id']} concluded {conclusion}")


@dataclass(frozen=True)
class Stall:
    job_id: int
    job_name: str
    step_name: str
    elapsed_secs: float
    threshold_secs: float


_ITEM_RE = re.compile(r"^(\s*)-\s+(.*)$")
_KEY_RE = re.compile(r"^(\s*)(name|timeout-minutes):\s*(.+?)\s*$")


def _scalar(value: str) -> str:
    value = re.sub(r"\s+#.*$", "", value).strip()
    if len(value) >= 2 and value[0] == value[-1] and value[0] in "'\"":
        value = value[1:-1]
    return value


def step_timeouts(workflow_text: str) -> dict[str, int]:
    """Step name -> timeout-minutes for every named step that sets one.

    A line scan, so heal needs no YAML library on the runner; a test checks it
    against PyYAML for release.yml. A name used by several jobs keeps its
    largest timeout, which only ever raises the stall threshold.
    """
    result: dict[str, int] = {}
    item: dict[str, str] | None = None
    item_indent = -1

    def close() -> None:
        if item and "name" in item and "timeout-minutes" in item:
            try:
                minutes = int(item["timeout-minutes"])
            except ValueError:
                return
            result[item["name"]] = max(minutes, result.get(item["name"], 0))

    for line in workflow_text.splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        indent = len(line) - len(line.lstrip())
        start = _ITEM_RE.match(line)
        if item is not None and indent <= item_indent:
            close()
            item = None
        if start and item is None:
            item = {}
            item_indent = len(start.group(1))
            first = _KEY_RE.match(" " * (item_indent + 2) + start.group(2))
            if first:
                item[first.group(2)] = _scalar(first.group(3))
            continue
        if start:
            continue  # a list nested inside the current item
        if item is not None and indent == item_indent + 2:
            key = _KEY_RE.match(line)
            if key:
                item[key.group(2)] = _scalar(key.group(3))
    close()
    return result


def _median(values: list[float]) -> float:
    ordered = sorted(values)
    mid = len(ordered) // 2
    return ordered[mid] if len(ordered) % 2 else (ordered[mid - 1] + ordered[mid]) / 2


def stall_threshold_secs(
    history_secs: list[float],
    step_timeout_minutes: int | None,
    *,
    floor_minutes: int = STALL_FLOOR_MINUTES,
    factor: int = STALL_MEDIAN_FACTOR,
    timeout_grace_minutes: int = STALL_TIMEOUT_GRACE_MINUTES,
) -> float:
    terms = [floor_minutes * 60.0]
    if history_secs:
        terms.append(factor * _median(history_secs))
    if step_timeout_minutes:
        terms.append((step_timeout_minutes + timeout_grace_minutes) * 60.0)
    return max(terms)


def find_stall(
    jobs: list[dict],
    *,
    now: datetime,
    history,
    timeouts: dict[str, int],
    floor_minutes: int = STALL_FLOOR_MINUTES,
) -> Stall | None:
    """The first in-progress step that has run past its stall threshold.

    ``history(job_name, step_name)`` returns that step's durations in recent
    green runs; it is called only for a step already past the floor. A job
    with no step reported in progress is skipped (fail closed): without a
    step start there is no evidence it stopped moving.
    """
    for job in jobs:
        if job.get("status") != "in_progress":
            continue
        current = [s for s in job.get("steps") or [] if s.get("status") == "in_progress" and s.get("started_at")]
        if len(current) != 1:
            continue
        step = current[0]
        elapsed = (now - _parse(step["started_at"])).total_seconds()
        stall = _over_threshold(job, step, elapsed, history, timeouts, floor_minutes)
        if stall:
            return stall
    return None


def _over_threshold(job, step, elapsed, history, timeouts, floor_minutes) -> Stall | None:
    """A Stall when ``step`` ran past its threshold; None otherwise.

    Fail closed: a step with neither a known timeout-minutes nor any green
    history (renamed since the tag, say) is never selected; the job timeout
    still bounds it.
    """
    if elapsed <= floor_minutes * 60:
        return None
    durations = history(job["name"], step["name"])
    timeout = timeouts.get(step["name"])
    if not durations and not timeout:
        return None
    threshold = stall_threshold_secs(durations, timeout, floor_minutes=floor_minutes)
    if elapsed > threshold:
        return Stall(int(job["id"]), job["name"], step["name"], elapsed, threshold)
    return None


def find_cancelled_stall(
    jobs: list[dict],
    *,
    history,
    timeouts: dict[str, int],
    floor_minutes: int = STALL_FLOOR_MINUTES,
) -> Stall | None:
    """In a cancelled run, a cancelled step that had run past its stall threshold.

    That is the trace of a heal cancel whose re-run never happened (the pass
    died, or the run settled after the pass gave up), so a later pass can
    finish it. A run cancelled while its steps were moving shows no such step.
    """
    for job in jobs:
        if job.get("conclusion") != "cancelled":
            continue
        for step in job.get("steps") or []:
            if step.get("conclusion") != "cancelled" or not step.get("started_at") or not step.get("completed_at"):
                continue
            elapsed = (_parse(step["completed_at"]) - _parse(step["started_at"])).total_seconds()
            stall = _over_threshold(job, step, elapsed, history, timeouts, floor_minutes)
            if stall:
                return stall
    return None


def decide_resume(run: dict, stall: Stall | None, *, max_attempts: int = MAX_ATTEMPTS) -> Decision | None:
    """Re-run decision for a run a heal pass cancelled as stalled but never re-ran."""
    if stall is None or run.get("status") != "completed" or run.get("conclusion") != "cancelled":
        return None
    attempt = int(run.get("run_attempt") or 1)
    where = (f"job {stall.job_name!r} step {stall.step_name!r} ran "
             f"{int(stall.elapsed_secs // 60)} min before it was cancelled "
             f"(threshold {int(stall.threshold_secs // 60)} min)")
    if attempt >= max_attempts:
        return Decision("fail", f"release run {run['id']} was cancelled as stalled after {attempt} attempts; "
                        f"not retrying: {where}", run["id"])
    return Decision("resume-rerun", f"release run {run['id']} was cancelled as stalled and not re-run "
                    f"(attempt {attempt}/{max_attempts}): {where}", run["id"])


def decide_stall(run: dict, stall: Stall | None, *, max_attempts: int = MAX_ATTEMPTS) -> Decision | None:
    """Cancel-and-re-run decision for an in-progress run, or None to leave it."""
    if stall is None or run.get("status") != "in_progress":
        return None
    attempt = int(run.get("run_attempt") or 1)
    where = (f"job {stall.job_name!r} step {stall.step_name!r} in progress "
             f"{int(stall.elapsed_secs // 60)} min (threshold {int(stall.threshold_secs // 60)} min)")
    if attempt >= max_attempts:
        return Decision(
            "fail",
            f"release run {run['id']} stalled after {attempt} attempts; not cancelling: {where}",
            run["id"],
        )
    return Decision(
        "cancel-rerun",
        f"release run {run['id']} stalled (attempt {attempt}/{max_attempts}): {where}",
        run["id"],
    )


def grace_minutes_from_env(environ: dict[str, str] | None = None) -> int:
    """The grace window in minutes: ``RELEASE_HEAL_GRACE_MINUTES`` or GRACE_MINUTES."""
    environ = os.environ if environ is None else environ
    raw = (environ.get(GRACE_ENV) or "").strip()
    if not raw:
        return GRACE_MINUTES
    try:
        minutes = int(raw)
    except ValueError as error:
        raise SystemExit(f"{GRACE_ENV} must be a whole number of minutes, got {raw!r}") from error
    if minutes < 0:
        raise SystemExit(f"{GRACE_ENV} must not be negative, got {raw!r}")
    return minutes


def cargo_version(cargo_toml: Path) -> str:
    text = cargo_toml.read_text(encoding="utf-8")
    m = re.search(r'(?ms)^\[package\].*?^\s*version\s*=\s*"([^"]+)"', text)
    if not m:
        raise SystemExit("cannot read [package] version from Cargo.toml")
    return m.group(1)


GH_TIMEOUT_SECS = 120


def _gh(*args: str) -> str:
    out = subprocess.run(["gh", *args], check=True, capture_output=True, text=True, timeout=GH_TIMEOUT_SECS)
    return out.stdout


# Every way a `gh` call can fail without returning: a non-zero exit, the
# timeout above, or the process not starting at all.
GH_ERRORS = (subprocess.CalledProcessError, subprocess.TimeoutExpired, OSError)

ACCEPTED = "accepted"
REFUSED = "refused"
UNKNOWN = "unknown"
# 4xx statuses GitHub documents as rejecting the request without acting on it.
NON_MUTATING_STATUSES = frozenset({403, 404, 409, 422})


def classify_mutation_error(exc: BaseException) -> tuple[str, str]:
    """(REFUSED or UNKNOWN, detail) for a failed mutating ``gh api`` call.

    Only a documented non-mutating 4xx with a parseable GitHub error body
    (JSON with a ``message``) is a definitive refusal. A transport error, a
    timeout, a 5xx, any other status, or an unparseable body leaves the
    request's effect unknown: GitHub may have acted on it.
    """
    if not isinstance(exc, subprocess.CalledProcessError):
        return UNKNOWN, f"{type(exc).__name__}: {exc}"
    stderr = (exc.stderr or "").strip()
    m = re.search(r"\(HTTP (\d{3})\)", stderr)
    status = int(m.group(1)) if m else None
    try:
        body = json.loads(exc.stdout or "")
    except (json.JSONDecodeError, TypeError):
        body = None
    message = body.get("message") if isinstance(body, dict) else None
    detail = stderr or (f"HTTP {status}: {message}" if status else "no detail")
    if status in NON_MUTATING_STATUSES and isinstance(message, str) and message:
        return REFUSED, detail
    return UNKNOWN, detail


def mutate(endpoint: str, *fields: str) -> tuple[str, str]:
    """POST ``endpoint`` (with ``-f`` ``fields``): (ACCEPTED | REFUSED | UNKNOWN, detail).

    Every write heal makes goes through here. Only REFUSED may lead to another
    mutating call; UNKNOWN must stop the pass.
    """
    args = ["api", "-X", "POST", endpoint]
    for field in fields:
        args += ["-f", field]
    try:
        _gh(*args)
    except GH_ERRORS as exc:
        outcome, detail = classify_mutation_error(exc)
        print(f"POST {endpoint}: {outcome}: {detail}", file=sys.stderr)
        return outcome, detail
    return ACCEPTED, ""


ALREADY_RUNNING = re.compile(r"already (running|in progress|queued)|currently running|in progress", re.I)


def rerun_refusal_is_benign(stderr: str) -> bool:
    """True only for GitHub refusing because the run is already running or queued.

    `gh api` prints the message and `(HTTP <status>)` on stderr. Only that
    refusal means another heal pass won the race; any other status (401, 403
    scope or permission errors, 404, 5xx) means heal cannot recover anything.
    """
    m = re.search(r"\(HTTP (\d{3})\)", stderr)
    status = int(m.group(1)) if m else None
    if status not in (403, 409, 422):
        return False
    if status == 403 and not re.search(r"already running", stderr, re.I):
        return False
    return bool(ALREADY_RUNNING.search(stderr))


def find_release(repo: str, tag: str) -> dict | None:
    """The release for `tag`, draft or published, scanning every listing page.

    The tag-lookup endpoint cannot see drafts, so this walks the list instead.
    """
    for page in range(1, MAX_RELEASE_PAGES + 1):
        releases = json.loads(_gh(
            "api", f"repos/{repo}/releases?per_page={RELEASE_PAGE_SIZE}&page={page}"))
        for release in releases:
            if release.get("tag_name") == tag:
                return release
        if len(releases) < RELEASE_PAGE_SIZE:
            return None
    raise SystemExit(f"{tag}: release not found in the first "
                     f"{MAX_RELEASE_PAGES * RELEASE_PAGE_SIZE} releases; refusing to guess")


def expected_assets(artifact_prefix: str = "shipyard") -> tuple[str, ...]:
    """The asset set release.yml must attach before it publishes, per CI_PLATFORM_FOCUS."""
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    from release_macos_local import expected_release_assets

    return expected_release_assets(artifact_prefix)


def _failed_steps(repo: str, run_id: int) -> str:
    jobs = json.loads(_gh("api", f"repos/{repo}/actions/runs/{run_id}/jobs?per_page=100"))
    parts = []
    for job in jobs.get("jobs", []):
        if job.get("conclusion") in FAILED | {"cancelled"}:
            steps = [s["name"] for s in job.get("steps", []) if s.get("conclusion") in FAILED]
            parts.append(f"{job['name']} -> {', '.join(steps) or job['conclusion']}")
    return "; ".join(parts)


def _green_step_history(repo: str):
    """``history(job_name, step_name)`` over the last green release runs, fetched once."""
    cache: list[list[dict]] = []

    def history(job_name: str, step_name: str) -> list[float]:
        if not cache:
            runs = json.loads(_gh(
                "api", f"repos/{repo}/actions/workflows/release.yml/runs"
                f"?status=success&per_page={STALL_HISTORY_RUNS}")).get("workflow_runs", [])
            cache.append([
                job
                for green in runs[:STALL_HISTORY_RUNS]
                for job in json.loads(_gh(
                    "api", f"repos/{repo}/actions/runs/{green['id']}/jobs?per_page=100")).get("jobs", [])
            ])
        durations = []
        for job in cache[0]:
            if job.get("name") != job_name:
                continue
            for step in job.get("steps") or []:
                if (step.get("name") == step_name and step.get("conclusion") == "success"
                        and step.get("started_at") and step.get("completed_at")):
                    durations.append((_parse(step["completed_at"]) - _parse(step["started_at"])).total_seconds())
        return durations

    return history


def _run(repo: str, run_id: int) -> dict:
    return json.loads(_gh("api", f"repos/{repo}/actions/runs/{run_id}"))


def _wait_for(predicate, *, timeout: float, poll: float, sleep=None, clock=None) -> bool:
    # Resolved at call time, so a patched time.sleep reaches every caller.
    sleep = sleep or time.sleep
    clock = clock or time.monotonic
    deadline = clock() + timeout
    while True:
        if predicate():
            return True
        if clock() >= deadline:
            return False
        sleep(poll)


def _comment_on_blocked_issue(repo: str, body: str) -> None:
    """Best effort: a heal action must not fail because the comment could not post."""
    try:
        issues = json.loads(_gh("api", f"repos/{repo}/issues?labels={BLOCKED_LABEL}&state=open&per_page=5"))
        issues = [i for i in issues if "pull_request" not in i]
        if not issues:
            return
        outcome, detail = mutate(f"repos/{repo}/issues/{issues[0]['number']}/comments", f"body={body}")
        if outcome != ACCEPTED:
            print(f"::warning::the {BLOCKED_LABEL} comment was {outcome}: {detail}")
            return
        print(f"commented on {BLOCKED_LABEL} issue #{issues[0]['number']}")
    except (*GH_ERRORS, json.JSONDecodeError, KeyError, TypeError) as exc:
        print(f"::warning::could not comment on the {BLOCKED_LABEL} issue: {exc}")


def _try_run(repo: str, run_id: int) -> dict | None:
    """The run, or None when the read fails; a poll must not abort the pass."""
    try:
        return _run(repo, run_id)
    except (*GH_ERRORS, json.JSONDecodeError) as exc:
        print(f"::warning::could not read run {run_id}: {exc}")
        return None


def _attempt_of(run: dict | None) -> int | None:
    """``run_attempt`` when it is a positive integer, else None (unknown).

    A missing, null, zero or non-integer value proves nothing about whether a
    re-run started, so it must never read as "still the same attempt".
    """
    if run is None:
        return None
    value = run.get("run_attempt")
    if isinstance(value, bool) or not isinstance(value, int) or value < 1:
        return None
    return value


def rerun_and_confirm(repo: str, tag: str, run_id: int, attempt: int, stall: Stall, *, what: str,
                      sleep=None) -> int:
    """Re-run a cancelled stalled run and confirm from the API that a new attempt exists.

    Re-run failed jobs first; GitHub does not document whether that endpoint
    includes cancelled jobs, so if no new attempt appears, re-run the stalled
    job and its dependents directly. An increased run_attempt alone is the
    proof: a new attempt that already failed fast is still a restart.

    The fallback is a second mutating request, so it fails closed: it is sent
    only after a successful fresh read shows the same attempt, the run
    finished, and the attempt under MAX_ATTEMPTS. An unreadable run is an
    unknown outcome, never "not restarted".
    """
    def restarted() -> bool:
        latest = _try_run(repo, run_id)
        current = _attempt_of(latest)
        return current is not None and current > attempt

    def stop(reason: str) -> int:
        print(f"::error title=Release {tag} heal could not confirm a restart of run {run_id}::{reason}; "
              "the next heal pass judges the run again")
        return 1

    first = f"repos/{repo}/actions/runs/{run_id}/rerun-failed-jobs"
    outcome, detail = mutate(first)
    if outcome == UNKNOWN:
        return stop(f"the re-run request's outcome is unknown ({detail})")
    confirmed = False
    if outcome == ACCEPTED:
        if not _wait_for(restarted, timeout=RERUN_CONFIRM_SECS, poll=10, sleep=sleep):
            # Accepted but not seen: a second request could start another attempt.
            return stop("GitHub accepted the re-run request but no new attempt was confirmed")
        confirmed = True
    if not confirmed:
        # Only a definitive refusal reaches the fallback.
        latest = _try_run(repo, run_id)
        if latest is None:
            return stop("the run could not be read after the re-run request, so its outcome is unknown")
        current = _attempt_of(latest)
        if current is None or current < attempt:
            return stop(f"the run reports run_attempt {latest.get('run_attempt', '<missing>')!r} "
                        f"after attempt {attempt}, so its outcome is unknown")
        if current > attempt:
            confirmed = True
        elif latest.get("status") != "completed":
            return stop(f"attempt {current} is {latest.get('status')} without a new attempt")
        elif current >= MAX_ATTEMPTS:
            return stop(f"attempt {current} reached the cap of {MAX_ATTEMPTS}")
    if not confirmed:
        fallback = f"repos/{repo}/actions/jobs/{stall.job_id}/rerun"
        outcome, detail = mutate(fallback)
        if outcome != ACCEPTED:
            return stop(f"the job re-run request was {outcome} ({detail})")
        if not _wait_for(restarted, timeout=RERUN_CONFIRM_SECS, poll=10, sleep=sleep):
            return stop("GitHub accepted the job re-run request but no new attempt was confirmed")
    message = (f"release-heal: {what} release run {run_id} ({tag}): job "
               f"`{stall.job_name}` step `{stall.step_name}` had run "
               f"{int(stall.elapsed_secs // 60)} min, over its {int(stall.threshold_secs // 60)} min "
               f"threshold. Re-ran it as attempt {attempt + 1}/{MAX_ATTEMPTS}.")
    print(message)
    _comment_on_blocked_issue(repo, message)
    return 0


# Durable proof that heal itself cancelled a run, in two phases, as commit
# comments on the run's head commit written by the workflow token:
# - intent, before POST /cancel;
# - accepted, after GitHub accepted that POST, with the same nonce.
# A later pass resumes a cancelled run only with an accepted marker whose
# nonce matches an intent marker for that exact run id and attempt. An intent
# alone (the cancel was refused, or the pass died before or after the POST)
# proves nothing about who cancelled, so that run is left for a human, as is a
# run a maintainer or the concurrency group cancelled.
INTENT_KIND = "release-heal-cancel"
ACCEPTED_KIND = "release-heal-cancel-accepted"
MARKER_RE = re.compile(
    r"<!-- (release-heal-cancel(?:-accepted)?) run=(\d+) attempt=(\d+) nonce=([0-9a-f]{16}) -->")
MARKER_AUTHOR = "github-actions[bot]"
MARKER_PAGES = 10


def marker_line(kind: str, run_id: int, attempt: int, nonce: str) -> str:
    return f"<!-- {kind} run={run_id} attempt={attempt} nonce={nonce} -->"


def write_cancel_marker(repo: str, run: dict, kind: str, text: str, nonce: str) -> bool:
    """Post one marker comment on the run's head commit; False when it could not be written."""
    sha = run.get("head_sha")
    if not sha:
        return False
    attempt = int(run.get("run_attempt") or 1)
    body = f"{text}\n\n{marker_line(kind, run['id'], attempt, nonce)}"
    outcome, detail = mutate(f"repos/{repo}/commits/{sha}/comments", f"body={body}")
    if outcome != ACCEPTED:
        # An unknown intent write stops the cancel (a stray intent alone proves
        # nothing); an unknown accepted write leaves the run for a human.
        print(f"::warning::{kind} for run {run['id']} was {outcome}: {detail}")
        return False
    print(f"recorded {kind} for run {run['id']} attempt {attempt} (nonce {nonce})")
    return True


def has_cancel_marker(repo: str, run: dict) -> bool | None:
    """True when heal recorded an accepted cancel of this exact run id and attempt.

    Needs an accepted marker whose nonce matches an intent marker, both for
    this run id and attempt and both from the workflow token. None when the
    markers cannot be read.
    """
    sha = run.get("head_sha")
    if not sha:
        return None
    want = (str(run["id"]), str(run.get("run_attempt")))
    nonces: dict[str, set[str]] = {INTENT_KIND: set(), ACCEPTED_KIND: set()}
    try:
        for page in range(1, MARKER_PAGES + 1):
            comments = json.loads(_gh("api", f"repos/{repo}/commits/{sha}/comments?per_page=100&page={page}"))
            for comment in comments:
                if (comment.get("user") or {}).get("login") != MARKER_AUTHOR:
                    continue
                for match in MARKER_RE.finditer(comment.get("body") or ""):
                    if (match.group(2), match.group(3)) == want:
                        nonces[match.group(1)].add(match.group(4))
            if len(comments) < 100:
                return bool(nonces[INTENT_KIND] & nonces[ACCEPTED_KIND])
    except (*GH_ERRORS, json.JSONDecodeError, AttributeError, TypeError) as exc:
        print(f"::warning::could not read the cancel markers on {sha}: {exc}")
        return None
    return None


def cancel_and_rerun(repo: str, tag: str, run: dict, stall: Stall, *, sleep=None, rerun: bool = True) -> int:
    """Cancel a stalled run, wait for it to settle, then re-run it (unless ``rerun`` is False,
    for an older version's run that a newer tag has superseded).

    A normal cancel, never force-cancel: force-cancel skips the job's
    ``if: always()`` keychain restore. The intent marker is written first (no
    marker, no cancel) and the accepted marker only after GitHub accepted the
    cancel. If this pass dies or gives up after that, the next pass finds both
    markers and the cancelled stalled step (find_cancelled_stall) and re-runs
    the run.
    """
    run_id = run["id"]
    attempt = int(run.get("run_attempt") or 1)
    nonce = secrets.token_hex(8)
    summary = (f"`{stall.job_name}` step `{stall.step_name}` ran {int(stall.elapsed_secs // 60)} min, "
               f"over its {int(stall.threshold_secs // 60)} min threshold")
    if not write_cancel_marker(repo, run, INTENT_KIND,
                               f"release-heal is about to cancel stalled release run {run_id} "
                               f"(attempt {attempt}): job {summary}.", nonce):
        print(f"::error title=Release {tag} heal did not cancel stalled run {run_id}::"
              "could not record the cancel intent on the run's commit")
        return 1
    outcome, detail = mutate(f"repos/{repo}/actions/runs/{run_id}/cancel")
    if outcome != ACCEPTED:
        # Refused (409 included: already stopping, not by heal) or unknown:
        # heal cannot show it cancelled the run, so it writes no accepted
        # marker and re-runs nothing.
        print(f"::error title=Release {tag} heal could not cancel stalled run {run_id}::"
              f"cancel {outcome}: {detail or 'no detail'}; left for a human")
        return 1
    print(f"cancel accepted for run {run_id}")
    if not write_cancel_marker(repo, run, ACCEPTED_KIND,
                               f"GitHub accepted release-heal's cancel of run {run_id} (attempt {attempt}). "
                               "A later heal pass may re-run it.", nonce):
        print(f"::warning::the cancel of run {run_id} is not recorded as accepted; "
              "if this pass stops before the re-run, a human must re-run it")

    def settled() -> bool:
        latest = _try_run(repo, run_id)
        return latest is not None and latest.get("status") == "completed"

    if not _wait_for(settled, timeout=CANCEL_SETTLE_SECS, poll=CANCEL_POLL_SECS, sleep=sleep):
        print(f"::error title=Release {tag} heal cancelled a stalled run that has not stopped::"
              f"run {run_id} is not completed {CANCEL_SETTLE_SECS // 60} min after the cancel; "
              "the next heal pass re-runs it once it stops")
        return 1
    latest = _try_run(repo, run_id)
    if latest is None:
        print(f"::error title=Release {tag} heal cannot read run {run_id} after its cancel::"
              "outcome unknown; the next heal pass judges it")
        return 1
    if latest.get("conclusion") != "cancelled":
        print(f"run {run_id} finished {latest.get('conclusion')} before the cancel took effect; "
              "the next heal pass judges it")
        return 0
    if not rerun:
        print(f"run {run_id} ({tag}) was cancelled as stalled and is not re-run: a newer release is waiting")
        return 0
    return rerun_and_confirm(repo, tag, run_id, attempt, stall, what="cancelled stalled", sleep=sleep)


# Run states of a release run that is waiting its turn in the `release` concurrency group.
WAITING_STATES = frozenset({"pending", "queued", "waiting", "requested"})


def find_blocking_stall(repo: str, waiting: dict, *, now: datetime) -> tuple[dict, Stall] | None:
    """The stalled in-progress release run of another tag that holds the `release` group.

    release.yml runs one release at a time (one concurrency group, no cancel-in-progress), so
    a wedged older run keeps the current version's run pending for good and the heal pass
    that only judges the current tag sees "pending" and does nothing. Only a run that is
    past its own stall threshold counts, judged exactly as the current tag's run is.
    """
    runs = json.loads(_gh(
        "api", f"repos/{repo}/actions/workflows/release.yml/runs?status=in_progress&per_page=10"
    )).get("workflow_runs", [])
    history = None
    for other in runs:
        if other.get("id") == waiting.get("id") or other.get("head_branch") == waiting.get("head_branch"):
            continue
        if other.get("status") != "in_progress":
            continue
        timeouts = workflow_timeouts_at(repo, other.get("head_sha"))
        if timeouts is None:
            continue  # unreadable limits: judge nothing, the next pass retries
        jobs = json.loads(_gh("api", f"repos/{repo}/actions/runs/{other['id']}/jobs?per_page=100")).get("jobs", [])
        if history is None:
            history = _green_step_history(repo)
        stall = find_stall(jobs, now=now, history=history, timeouts=timeouts)
        if stall:
            return other, stall
    return None


def workflow_timeouts_at(repo: str, ref: str | None) -> dict[str, int] | None:
    """Step timeouts from release.yml at the run's own commit, or None if unreadable.

    A tag runs its own commit's workflow, so main's copy can name steps or
    limits the run does not have. None is not "no timeouts": without the
    limits a self-bounded step (a 25-minute notarization attempt) would be
    judged on the 20-minute floor alone, so the caller skips stall judgement.
    """
    if not ref:
        print("::warning::release run has no head_sha; skipping stall judgement this pass")
        return None
    try:
        text = _gh("api", f"repos/{repo}/contents/.github/workflows/release.yml?ref={ref}",
                   "-H", "Accept: application/vnd.github.raw+json")
    except GH_ERRORS as exc:
        print(f"::warning::could not read release.yml at {ref}; skipping stall judgement this pass: "
              f"{getattr(exc, 'stderr', '') or exc}")
        return None
    return step_timeouts(text)


def main() -> int:
    """One heal pass. A GitHub read that fails decides nothing: the pass exits 1."""
    try:
        return _main()
    except (*GH_ERRORS, json.JSONDecodeError) as exc:
        detail = getattr(exc, "stderr", "") or exc
        print(f"::error title=Release heal could not read GitHub::{type(exc).__name__}: {detail}; "
              "outcome unknown, nothing further was done this pass")
        return 1


def _main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", ""))
    ap.add_argument("--cargo-toml", default="Cargo.toml")
    ap.add_argument("--dry-run", action="store_true")
    args = ap.parse_args()
    tag = f"v{cargo_version(Path(args.cargo_toml))}"
    repo = args.repo
    signing = os.environ.get("CI_MACOS_SIGNING_ENABLED", "") == "true"

    release = find_release(repo, tag)
    runs = json.loads(_gh(
        "api", f"repos/{repo}/actions/workflows/release.yml/runs?branch={tag}&event=push&per_page=5"
    )).get("workflow_runs", [])
    run = runs[0] if runs else None
    unpublished = release is None or release.get("draft")
    steps = (_failed_steps(repo, run["id"])
             if unpublished and run and run.get("conclusion") in FAILED else "")
    decision = decide(release, run, now=datetime.now(timezone.utc), signing_enabled=signing,
                      grace_minutes=grace_minutes_from_env(),
                      failed_steps=steps, expected_assets=expected_assets())
    stall = None
    cancel_enabled = os.environ.get(CANCEL_STALLED_ENV, "") == "true"
    in_flight = run is not None and run.get("status") == "in_progress" and decision.action == "noop"
    # Only a heal pass cancels as stalled, and only with the variable on.
    cancelled = (run is not None and cancel_enabled and run.get("status") == "completed"
                 and run.get("conclusion") == "cancelled")
    if signing and unpublished and (in_flight or cancelled):
        assert run is not None
        jobs = json.loads(_gh("api", f"repos/{repo}/actions/runs/{run['id']}/jobs?per_page=100")).get("jobs", [])
        timeouts = workflow_timeouts_at(repo, run.get("head_sha"))
        history = _green_step_history(repo)
        if timeouts is None:
            pass  # unreadable limits: judge nothing, the next pass retries
        elif in_flight:
            stall = find_stall(jobs, now=datetime.now(timezone.utc), history=history, timeouts=timeouts)
            decision = decide_stall(run, stall) or decision
        else:
            stall = find_cancelled_stall(jobs, history=history, timeouts=timeouts)
            resume = decide_resume(run, stall)
            if resume is not None and resume.action == "resume-rerun":
                marker = has_cancel_marker(repo, run)
                if marker is None:
                    print(f"::warning::cancel markers for run {run['id']} are unreadable; not resuming this pass")
                    resume = None
                elif not marker:
                    print(f"run {run['id']} attempt {run.get('run_attempt')} has no release-heal cancel marker; "
                          "it was not cancelled by heal, so it is left for a human")
                    resume = None
            decision = resume or decision
    blocker: dict | None = None
    blocker_stall: Stall | None = None
    if signing and unpublished and run is not None and decision.action == "noop" \
            and run.get("status") in WAITING_STATES:
        found = find_blocking_stall(repo, run, now=datetime.now(timezone.utc))
        if found:
            blocker, blocker_stall = found
            decision = Decision(
                "cancel-blocker",
                f"release run {run['id']} is {run.get('status')} behind run {blocker['id']} "
                f"({blocker.get('head_branch')}), which holds the release group: job "
                f"{blocker_stall.job_name!r} step {blocker_stall.step_name!r} has run "
                f"{int(blocker_stall.elapsed_secs // 60)} min "
                f"(threshold {int(blocker_stall.threshold_secs // 60)} min)", blocker["id"])
    print(f"{tag}: {decision.action}: {decision.reason}")
    if decision.action == "cancel-blocker" and not args.dry_run:
        assert blocker is not None and blocker_stall is not None
        if not cancel_enabled:
            print(f"::error title=Release {tag} is blocked by a stalled run::{decision.reason}. "
                  f"Not cancelling: repository variable {CANCEL_STALLED_ENV} is not 'true'")
            return 1
        return cancel_and_rerun(repo, str(blocker.get("head_branch") or tag), blocker, blocker_stall,
                                rerun=False)
    if decision.action == "resume-rerun" and not args.dry_run:
        assert stall is not None and run is not None
        return rerun_and_confirm(repo, tag, run["id"], int(run.get("run_attempt") or 1), stall,
                                 what="re-ran the cancelled stalled")
    if decision.action == "cancel-rerun" and not args.dry_run:
        assert stall is not None and run is not None
        if not cancel_enabled:
            # Default off until the cancel path has run against the real
            # repository (docs/autonomy-contract.md); the stall is still loud.
            print(f"::error title=Release {tag} run stalled::{decision.reason}. "
                  f"Not cancelling: repository variable {CANCEL_STALLED_ENV} is not 'true'")
            return 1
        return cancel_and_rerun(repo, tag, run, stall)
    if decision.action == "rerun" and not args.dry_run:
        outcome, detail = mutate(f"repos/{repo}/actions/runs/{decision.run_id}/rerun-failed-jobs")
        if outcome != ACCEPTED:
            if rerun_refusal_is_benign(detail):
                print(f"rerun request was refused, the run is already running: {detail}", file=sys.stderr)
                return 0
            m = re.search(r"\(HTTP (\d{3})\)", detail)
            status = m.group(1) if m else "unknown"
            print(f"::error title=Release {tag} heal could not re-run run {decision.run_id}::"
                  f"{outcome}, HTTP {status}: {detail}")
            print(f"rerun request {outcome} (HTTP {status}): {detail}", file=sys.stderr)
            return 1
        print(f"re-ran failed jobs of run {decision.run_id}")
    if decision.action == "fail":
        print(f"::error title=Release {tag} stuck as draft::{decision.reason}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
