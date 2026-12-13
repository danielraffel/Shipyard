"""Review throughput metrics for a set of GitHub repositories.

The window selects merged PRs by ``merged_at``. Open PRs are used only for the
queue snapshot. A first-review verdict is the first issue comment from
``shipyard-local[bot]`` or a configured reviewer signer whose body ends with a
``verdict: APPROVE`` or ``verdict: HOLD`` line. A line containing only
``APPROVE`` or ``HOLD`` at the end of a comment is accepted too. Verdicts are
ordered by ``created_at``. Review rounds count all matching verdict comments
through merge. A repair is the first ``repaired:`` comment after each HOLD.
Latency medians and p90 values use the sorted sample at index ``int(n*p)``.
Size buckets use additions plus deletions and are ``<=100``, ``101-400``,
``401-1000`` and ``>1000`` changed lines. Merged-per-day divides merged PRs
by the UTC window length. The queue snapshot counts open PRs with a latest
APPROVE, green head checks, and no observed queue state.

The reader is injectable. The command-line reader uses ``ghread api`` for
``Generous-Corp/*`` and ``ghapp api`` for ``danielraffel/*``.
"""
from __future__ import annotations

import argparse
import datetime as dt
import json
import re
import statistics
import subprocess
import sys
from collections import Counter

UTC = dt.timezone.utc
DEFAULT_SIGNERS = {"shipyard-local[bot]"}
VERDICT_RE = re.compile(r"(?:^|\n)\s*verdict\s*:\s*(APPROVE|HOLD)(?:\s+head:\S+)?\s*$", re.I)
BARE_RE = re.compile(r"(?:^|\n)\s*(APPROVE|HOLD)\s*$", re.I)
_TRAILING_COMMENT_RE = re.compile(r"<!--(?:(?!-->).)*-->\s*\Z", re.S)
REPAIRED_RE = re.compile(r"^\s*repaired\s*:", re.I)
BUCKETS = ((0, 100, "<=100"), (101, 400, "101-400"), (401, 1000, "401-1000"), (1001, None, ">1000"))


class ReadError(Exception):
    """A required GitHub read failed."""


def parse_time(value: str | None) -> dt.datetime | None:
    if not value:
        return None
    try:
        parsed = dt.datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError as exc:
        raise ValueError(f"invalid timestamp: {value}") from exc
    return parsed if parsed.tzinfo else parsed.replace(tzinfo=UTC)


def parse_verdict(body: str, signers: set[str] | None = None, login: str | None = None) -> str | None:
    """Return a signed trailing verdict, or ``None`` for unrelated prose."""
    if login is not None and login not in (signers or DEFAULT_SIGNERS):
        return None
    text = body.rstrip()
    while True:
        stripped = _TRAILING_COMMENT_RE.sub("", text).rstrip()
        if stripped == text:
            break
        text = stripped
    match = VERDICT_RE.search(text) or BARE_RE.search(text)
    return match.group(1).upper() if match else None


class GitHubReader:
    def __init__(self, repo: str):
        self.repo = repo
        self.command = "ghread" if repo.startswith("Generous-Corp/") else "ghapp"

    def get(self, path: str):
        try:
            result = subprocess.run([self.command, "api", f"repos/{self.repo}/{path}"], capture_output=True,
                                    text=True, timeout=30)
        except (OSError, subprocess.TimeoutExpired) as exc:
            raise ReadError(f"{self.command}: {type(exc).__name__}") from exc
        if result.returncode:
            raise ReadError(f"{self.command} exit {result.returncode}: {result.stderr.strip()[:120]}")
        try:
            return json.loads(result.stdout)
        except json.JSONDecodeError as exc:
            raise ReadError(f"{self.command}: invalid JSON") from exc


def _items(reader: GitHubReader, path: str, stop=None, max_pages: int = 10) -> list[dict]:
    """Page a list endpoint. ``stop(item)`` true ends paging after that page.

    Items are returned unfiltered; the caller drops the ones past the stop.
    Hitting ``max_pages`` without a short page or a stop is an error.
    """
    result = []
    for page in range(1, max_pages + 1):
        value = reader.get(path + ("&" if "?" in path else "?") + f"per_page=100&page={page}")
        if not isinstance(value, list):
            raise ReadError("expected a list")
        result.extend(value)
        if len(value) < 100 or (stop is not None and any(stop(item) for item in value)):
            return result
    raise ReadError("pagination limit reached")


def _bucket(lines: int) -> str:
    for low, high, label in BUCKETS:
        if lines >= low and (high is None or lines <= high):
            return label
    raise ValueError(f"negative changed line count: {lines}")


def _percentile(values: list[float], fraction: float) -> float | None:
    if not values:
        return None
    return round(sorted(values)[min(len(values) - 1, int(len(values) * fraction))], 2)


def _summary(values: list[float]) -> dict:
    return {"n": len(values), "median": round(statistics.median(values), 2) if values else None,
            "p90": _percentile(values, 0.9)}


def _duration(a: dt.datetime, b: dt.datetime) -> float:
    return (b - a).total_seconds() / 3600


def _comments(reader: GitHubReader, number: int) -> list[dict]:
    return _items(reader, f"issues/{number}/comments")


def _events(reader: GitHubReader, number: int) -> list[dict]:
    return _items(reader, f"issues/{number}/events")


def _verdicts(comments: list[dict], signers: set[str]) -> list[tuple[dt.datetime, str]]:
    found = []
    for comment in comments:
        user = comment.get("user") or comment.get("author") or {}
        login = user.get("login")
        kind = parse_verdict(comment.get("body", ""), signers, login)
        created = parse_time(comment.get("created_at") or comment.get("createdAt"))
        if kind and created:
            found.append((created, kind))
    return sorted(found)


def _queue_state(pr: dict, events: list[dict]) -> bool:
    for key in ("queued", "is_queued"):
        if key in pr:
            return bool(pr[key])
    if pr.get("queue_state") is not None:
        return str(pr["queue_state"]).lower() in {"queued", "enqueued", "in_queue"}
    queued = False
    for event in sorted(events, key=lambda item: item.get("created_at", "")):
        kind = event.get("event")
        if kind in {"enqueued", "queued"}:
            queued = True
        elif kind in {"dequeued", "unqueued"}:
            queued = False
    return queued


def _green(reader: GitHubReader, sha: str, pr: dict | None = None) -> bool:
    if pr and pr.get("status") == "success":
        return True
    if pr and pr.get("checks"):
        rows = pr["checks"]
    else:
        checks = reader.get(f"commits/{sha}/check-runs")
        rows = checks.get("check_runs", []) if isinstance(checks, dict) else []
    if not rows:
        try:
            status = reader.get(f"commits/{sha}/status")
        except ReadError:
            return False
        return isinstance(status, dict) and status.get("state") == "success"
    return bool(rows) and all(row.get("status") == "completed" and row.get("conclusion") == "success" for row in rows)


def measure(repos: list[str], since: dt.datetime, until: dt.datetime, reader_factory=GitHubReader,
            reviewer_signers: set[str] | None = None) -> dict:
    signers = set(reviewer_signers or set()) | DEFAULT_SIGNERS
    output = {"since": since.isoformat().replace("+00:00", "Z"), "until": until.isoformat().replace("+00:00", "Z"), "repos": {}}
    days = max((until - since).total_seconds() / 86400, 1 / 24)
    for repo in repos:
        reader = reader_factory(repo)
        # Closed PRs sorted by last update: a PR merged in the window was
        # updated at or after its merge, so paging stops once a row predates it.
        closed = _items(reader, "pulls?state=closed&sort=updated&direction=desc",
                        stop=lambda row: (parse_time(row.get("updated_at")) or since) < since, max_pages=30)
        merged = []
        for summary in closed:
            merged_at = parse_time(summary.get("merged_at"))
            if not (merged_at and since <= merged_at < until):
                continue
            detail = reader.get(f"pulls/{summary['number']}")
            detail["_comments"] = _comments(reader, summary["number"])
            merged.append(detail)
        open_rows = _items(reader, "pulls?state=open&sort=created&direction=desc", max_pages=30)
        for row in open_rows:
            row["_comments"] = _comments(reader, row["number"])
        first = Counter()
        by_size = {label: {"total": 0, "approve": 0, "hold": 0, "approve_rate": None, "hold_rate": None} for _, _, label in BUCKETS}
        rounds, latencies = [], {key: [] for key in ("open_to_first_verdict", "hold_to_repaired", "repaired_to_next_verdict", "first_approve_to_merge")}
        merged_days = Counter()
        for pr in merged:
            verdicts = _verdicts(pr["_comments"], signers)
            if not verdicts:
                continue
            first[verdicts[0][1].lower()] += 1
            lines = int(pr.get("additions", 0)) + int(pr.get("deletions", 0))
            label = _bucket(lines)
            row = by_size[label]
            row["total"] += 1
            row[verdicts[0][1].lower()] += 1
            rounds.append(len(verdicts))
            created = parse_time(pr.get("created_at"))
            merged_at = parse_time(pr.get("merged_at"))
            if created:
                latencies["open_to_first_verdict"].append(_duration(created, verdicts[0][0]))
            for index, (when, kind) in enumerate(verdicts):
                if kind == "HOLD":
                    repaired = next((created for c in pr["_comments"]
                                     if REPAIRED_RE.search(c.get("body", ""))
                                     and (created := parse_time(c.get("created_at"))) and created > when), None)
                    if repaired:
                        latencies["hold_to_repaired"].append(_duration(when, repaired))
                        nxt = next((v[0] for v in verdicts if v[0] > repaired), None)
                        if nxt:
                            latencies["repaired_to_next_verdict"].append(_duration(repaired, nxt))
            if merged_at:
                approve = next((when for when, kind in verdicts if kind == "APPROVE"), None)
                if approve:
                    latencies["first_approve_to_merge"].append(_duration(approve, merged_at))
                merged_days[merged_at.astimezone(UTC).date().isoformat()] += 1
        for row in by_size.values():
            row["approve_rate"] = round(row["approve"] / row["total"], 4) if row["total"] else None
            row["hold_rate"] = round(row["hold"] / row["total"], 4) if row["total"] else None
        snapshot = 0
        for pr in open_rows:
            verdicts = _verdicts(pr["_comments"], signers)
            if not (verdicts and verdicts[-1][1] == "APPROVE"):
                continue
            has_state = bool({"queued", "is_queued", "queue_state"} & pr.keys())
            events = [] if has_state else _events(reader, pr["number"])
            if not _queue_state(pr, events) and _green(reader, pr.get("head", {}).get("sha", ""), pr):
                snapshot += 1
        output["repos"][repo] = {"first_review": {"approve": first["approve"], "hold": first["hold"], "by_size": by_size},
                                  "merged_prs": len(merged), "review_rounds": _summary(rounds),
                                  "latency_hours": {key: _summary(values) for key, values in latencies.items()},
                                  "merged_per_day": {"count": sum(merged_days.values()), "rate": round(sum(merged_days.values()) / days, 4), "by_day": dict(merged_days)},
                                  "approved_green_not_queued": snapshot}
    return output


def _table(result: dict) -> str:
    lines = ["repo | merged | first approve/hold | rounds median/p90 | approved+green not queued", "--- | ---: | ---: | ---: | ---:"]
    for repo, row in result["repos"].items():
        rounds = row["review_rounds"]
        first = row["first_review"]
        lines.append(f"{repo} | {row['merged_prs']} | {first['approve']}/{first['hold']} | {rounds['median']}/{rounds['p90']} | {row['approved_green_not_queued']}")
    return "\n".join(lines)


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("repos", nargs="+", help="owner/name repositories")
    parser.add_argument("--since")
    parser.add_argument("--until")
    parser.add_argument("--reviewer-signer", action="append", default=[])
    parser.add_argument("--json", action="store_true", dest="json_only")
    args = parser.parse_args(argv)
    now = dt.datetime.now(UTC)
    try:
        until = parse_time(args.until) or now
        since = parse_time(args.since) or until - dt.timedelta(days=7)
        result = measure(args.repos, since, until, reviewer_signers=set(args.reviewer_signer))
    except (ReadError, ValueError) as exc:
        print(f"read failed: {exc}", file=sys.stderr)
        return 3
    if not args.json_only:
        print(_table(result))
    print(json.dumps(result, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
