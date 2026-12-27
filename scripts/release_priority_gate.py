#!/usr/bin/env python3
"""Hold new PR macOS jobs back while a Release run is waiting for a Mac.

Release's macOS jobs and the PR test leg both request the self-hosted
`local-mac` runners. GitHub hands a freed runner to any queued job that
matches its labels (there is no FIFO or priority), so a steady stream of PR
jobs can starve a release for hours. A step inside the PR job cannot help:
the job already owns a runner by the time its first step runs. This gate runs
as its own job on a GitHub-hosted runner, and the PR test job `needs` it, so
no new PR job asks for a Mac until the release is out of the queue.

Demand is read from the Release workflow's own jobs: the latest attempt of
each queued or running run, counting only jobs that are still `queued` and ask
for a label set that overlaps a PR row's self-hosted labels. A Release that is
running hosted work only does not hold anything back.

The push that merges the version pull request starts before its Release run
exists. With `--release-sha` the gate waits for the Release run of that commit
until its Mac job has started, so "no Release yet" holds instead of passing.

It never blocks for long and never fails: one monotonic deadline covers every
API read and every sleep, and after `--max-wait` seconds, or on any error
(including malformed input or a malformed API reply), it exits 0 and the PR
job proceeds.
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import time
import urllib.request
from datetime import datetime, timezone
from typing import Callable, Iterable

# `waiting` is a run held for an environment approval, not for a runner.
ACTIVE_STATUSES = ("queued", "in_progress")
# A job queued longer than this has no runner coming: stuck or abandoned.
MAX_JOB_QUEUE_SECONDS = 3 * 3600
RELEASE_WORKFLOW = "release.yml"
REQUEST_TIMEOUT = 20.0

# fetch(path, timeout_seconds) -> decoded JSON object
Fetch = Callable[[str, float], dict]
LabelSet = frozenset


class DeadlineExceeded(Exception):
    """The wait budget ran out before a request could start."""


class Budget:
    """One monotonic deadline shared by every API read and every sleep."""

    def __init__(self, max_wait: float, clock: Callable[[], float]) -> None:
        self.clock = clock
        self.deadline = clock() + max_wait

    def remaining(self) -> float:
        return self.deadline - self.clock()

    def request_timeout(self) -> float:
        remaining = self.remaining()
        if remaining <= 0:
            raise DeadlineExceeded()
        return min(REQUEST_TIMEOUT, remaining)


def _parse_time(value: str) -> float:
    return (
        datetime.strptime(value, "%Y-%m-%dT%H:%M:%SZ")
        .replace(tzinfo=timezone.utc)
        .timestamp()
    )


def pool_label_sets(matrix_json: str) -> list[LabelSet]:
    """Self-hosted label sets requested by the PR rows. Never raises."""
    try:
        rows = json.loads(matrix_json or "{}").get("include", [])
        sets = []
        for row in rows:
            selector = json.loads(row.get("runs_on_json", ""))
            labels = [selector] if isinstance(selector, str) else list(selector)
            lowered = frozenset(str(label).lower() for label in labels)
            if "self-hosted" in lowered:
                sets.append(lowered)
        return sets
    except (ValueError, AttributeError, TypeError):
        return []


def _competes(job_labels: Iterable[str], pool: list[LabelSet]) -> bool:
    """A runner that can serve the job can serve a PR row when one label set
    contains the other."""
    labels = frozenset(str(label).lower() for label in job_labels)
    return any(labels <= wanted or wanted <= labels for wanted in pool)


def queued_mac_jobs(run: dict, jobs: list[dict], pool: list[LabelSet], now: float) -> list[dict]:
    """Jobs of this run's current attempt that wait for a pool runner."""
    attempt = run.get("run_attempt")
    waiting = []
    for job in jobs:
        if job.get("status") != "queued":
            continue
        if attempt is not None and job.get("run_attempt") not in (None, attempt):
            continue
        if not _competes(job.get("labels") or [], pool):
            continue
        # `started_at` is when the job entered its queue; `created_at` is
        # when the attempt was created, which is older for a later stage.
        queued_at = job.get("started_at") or job["created_at"]
        if now - _parse_time(queued_at) <= MAX_JOB_QUEUE_SECONDS:
            waiting.append(job)
    return waiting


def release_demand(
    fetch: Fetch, pool: list[LabelSet], budget: Budget, now: Callable[[], float]
) -> list[tuple[int, int]]:
    """(run id, queued Mac job count) for each Release run waiting on a Mac."""
    found: list[tuple[int, int]] = []
    seen: set[int] = set()
    for status in ACTIVE_STATUSES:
        reply = fetch(
            f"actions/workflows/{RELEASE_WORKFLOW}/runs?status={status}&per_page=20",
            budget.request_timeout(),
        )
        for run in reply["workflow_runs"]:
            run_id = int(run["id"])
            if run_id in seen:
                continue
            seen.add(run_id)
            jobs = fetch(
                f"actions/runs/{run_id}/jobs?filter=latest&per_page=100",
                budget.request_timeout(),
            )["jobs"]
            waiting = queued_mac_jobs(run, jobs, pool, now())
            if waiting:
                found.append((run_id, len(waiting)))
    return found


def release_not_started(
    fetch: Fetch, pool: list[LabelSet], budget: Budget, sha: str
) -> str:
    """What the Release run of `sha` still waits for; "" once a Mac job of it
    has started, or the run has ended."""
    runs = fetch(
        f"actions/workflows/{RELEASE_WORKFLOW}/runs?head_sha={sha}&per_page=20",
        budget.request_timeout(),
    )["workflow_runs"]
    if not runs:
        return "its Release run does not exist yet"
    run = max(runs, key=lambda item: int(item["id"]))
    if run["status"] == "completed":
        return ""
    jobs = fetch(
        f"actions/runs/{int(run['id'])}/jobs?filter=latest&per_page=100",
        budget.request_timeout(),
    )["jobs"]
    if any(
        job.get("status") in ("in_progress", "completed")
        and job.get("conclusion") != "skipped"
        and _competes(job.get("labels") or [], pool)
        for job in jobs
    ):
        return ""
    return f"Release run {run['id']} has not started its Mac job"


def wait_for_release(
    fetch: Fetch,
    pool: list[LabelSet],
    *,
    release_sha: str = "",
    max_wait: float,
    interval: float,
    clock: Callable[[], float] = time.monotonic,
    wall: Callable[[], float] = time.time,
    sleep: Callable[[float], None] = time.sleep,
    log: Callable[[str], None] = print,
) -> str:
    """Return `clear`, `timeout` or `error`. Never raises."""
    try:
        budget = Budget(max_wait, clock)
        while True:
            if budget.remaining() <= 0:
                log(
                    "release-priority gate: Release still waiting after "
                    f"{int(max_wait)}s; proceeding"
                )
                return "timeout"
            try:
                if release_sha:
                    reason = release_not_started(fetch, pool, budget, release_sha)
                else:
                    demand = release_demand(fetch, pool, budget, wall)
                    reason = "Release run(s) " + ", ".join(
                        f"{run_id} ({n} job(s))" for run_id, n in demand
                    ) if demand else ""
            except DeadlineExceeded:
                continue  # the top of the loop reports the timeout
            if not reason:
                return "clear"
            remaining = budget.remaining()
            if remaining <= 0:
                continue
            log(f"release-priority gate: yielding the Macs: {reason}")
            sleep(min(interval, remaining))
    except Exception as exc:  # noqa: BLE001 - fail open on any problem
        log(f"release-priority gate: cannot read Release state ({exc!r}); proceeding")
        return "error"


def _github_fetch(repo: str, token: str) -> Fetch:
    def fetch(path: str, timeout: float) -> dict:
        req = urllib.request.Request(
            f"https://api.github.com/repos/{repo}/{path}",
            headers={
                "Authorization": f"Bearer {token}",
                "Accept": "application/vnd.github+json",
                "X-GitHub-Api-Version": "2022-11-28",
            },
        )
        with urllib.request.urlopen(req, timeout=timeout) as resp:  # noqa: S310
            return json.load(resp)

    return fetch


def main(argv: Iterable[str] | None = None) -> int:
    try:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument(
            "--release-sha", default=os.environ.get("RELEASE_SHA", "").strip()
        )
        parser.add_argument("--max-wait", type=float, default=None)
        parser.add_argument("--interval", type=float, default=30)
        parser.add_argument(
            "--pool-matrix-json", default=os.environ.get("POOL_MATRIX_JSON", "")
        )
        args = parser.parse_args(list(argv) if argv is not None else None)

        max_wait = args.max_wait
        if max_wait is None:
            max_wait = (10 if args.release_sha else 20) * 60
        pool = pool_label_sets(args.pool_matrix_json)
        if not pool:
            print("release-priority gate: no self-hosted row; nothing to hold")
            return 0
        repo = os.environ.get("GITHUB_REPOSITORY", "")
        token = os.environ.get("GH_TOKEN", "")
        if not repo or not token:
            print("release-priority gate: no repository or token; proceeding")
            return 0
        result = wait_for_release(
            _github_fetch(repo, token), pool,
            release_sha=args.release_sha,
            max_wait=max_wait, interval=args.interval,
        )
        print(f"release-priority gate: {result}")
    except Exception as exc:  # noqa: BLE001 - advisory: never fail the run
        print(f"release-priority gate: unexpected error ({exc!r}); proceeding")
    return 0


if __name__ == "__main__":
    sys.exit(main())
