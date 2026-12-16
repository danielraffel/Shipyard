#!/usr/bin/env python3
"""Hold new PR macOS jobs back while a Release run is waiting for a Mac.

Release's macOS jobs and the PR test leg both request the self-hosted
`local-mac` runners. GitHub hands a freed runner to any queued job that
matches its labels (there is no FIFO or priority), so a steady stream of PR
jobs can starve a release for hours. A step inside the PR job cannot help:
the job already owns a runner by the time its first step runs. This gate runs
as its own job on a GitHub-hosted runner, and the PR test job `needs` it, so
no new PR job asks for a Mac until the release is out of the queue.

It never blocks for long and never fails: after `--max-wait` seconds, or on
any API error, it exits 0 and the PR job proceeds.
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone
from typing import Callable, Iterable

# `waiting` is a run held for an environment approval, not for a runner.
ACTIVE_STATUSES = ("queued", "in_progress")
# A run older than this is stuck or abandoned, not a release we should yield to.
MAX_RUN_AGE_SECONDS = 3 * 3600
RELEASE_WORKFLOW = "release.yml"


def _age_seconds(created_at: str, now: float) -> float:
    created = datetime.strptime(created_at, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc)
    return now - created.timestamp()


def active_release_runs(
    fetch: Callable[[str], list[dict]], now: float
) -> list[dict]:
    """Release runs that are queued or running and young enough to matter."""
    runs: list[dict] = []
    for status in ACTIVE_STATUSES:
        for run in fetch(status):
            if _age_seconds(run["created_at"], now) <= MAX_RUN_AGE_SECONDS:
                runs.append(run)
    return runs


def wait_for_release(
    fetch: Callable[[str], list[dict]],
    *,
    max_wait: float,
    interval: float,
    clock: Callable[[], float] = time.time,
    sleep: Callable[[float], None] = time.sleep,
    log: Callable[[str], None] = print,
) -> str:
    """Return `clear`, `timeout` or `error`. Never raises."""
    deadline = clock() + max_wait
    while True:
        try:
            runs = active_release_runs(fetch, clock())
        except Exception as exc:  # noqa: BLE001 - fail open on any API problem
            log(f"release-priority gate: cannot read Release runs ({exc}); proceeding")
            return "error"
        if not runs:
            return "clear"
        if clock() + interval > deadline:
            log(
                "release-priority gate: Release still active after "
                f"{int(max_wait)}s; proceeding"
            )
            return "timeout"
        ids = ", ".join(str(r["id"]) for r in runs)
        log(f"release-priority gate: yielding the Macs to Release run(s) {ids}")
        sleep(interval)


def needs_local_mac(matrix_json: str) -> bool:
    """True when any matrix row runs on a self-hosted label set."""
    try:
        rows = json.loads(matrix_json or "{}").get("include", [])
    except (ValueError, AttributeError):
        return False
    return any("self-hosted" in str(row.get("runs_on_json", "")) for row in rows)


def _github_fetch(repo: str, token: str) -> Callable[[str], list[dict]]:
    def fetch(status: str) -> list[dict]:
        url = (
            f"https://api.github.com/repos/{repo}/actions/workflows/"
            f"{RELEASE_WORKFLOW}/runs?status={status}&per_page=20"
        )
        req = urllib.request.Request(
            url,
            headers={
                "Authorization": f"Bearer {token}",
                "Accept": "application/vnd.github+json",
                "X-GitHub-Api-Version": "2022-11-28",
            },
        )
        with urllib.request.urlopen(req, timeout=20) as resp:  # noqa: S310
            return json.load(resp).get("workflow_runs", [])

    return fetch


def main(argv: Iterable[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--max-wait", type=float, default=20 * 60)
    parser.add_argument("--interval", type=float, default=30)
    parser.add_argument("--matrix-json", default=os.environ.get("MATRIX_JSON", ""))
    args = parser.parse_args(list(argv) if argv is not None else None)

    if not needs_local_mac(args.matrix_json):
        print("release-priority gate: no self-hosted leg in this run; nothing to hold")
        return 0
    repo = os.environ.get("GITHUB_REPOSITORY", "")
    token = os.environ.get("GH_TOKEN", "")
    if not repo or not token:
        print("release-priority gate: no repository or token; proceeding")
        return 0
    result = wait_for_release(
        _github_fetch(repo, token), max_wait=args.max_wait, interval=args.interval
    )
    print(f"release-priority gate: {result}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
