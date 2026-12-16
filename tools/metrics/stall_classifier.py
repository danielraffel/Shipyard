#!/usr/bin/env python3
"""Classify silent open-PR stalls from a steward tick.

This pass is deliberately provider-free: it consumes the steward's JSON tick and
local pass-runner evidence, never checks out or executes pull-request code, and
never writes GitHub.  Actions are shadow by default; apply mode only records a
structured dispatch in the local steward state for the repair lane.
"""
from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import re
import sys
from pathlib import Path
from typing import Any

UTC = dt.timezone.utc
CLASSES = (
    "quarantine_probe_false_positive", "quarantine_long", "repair_abandoned",
    "hold_unnoticed", "red_ci_unowned", "hold_loop", "stack_base_merged", "ownerless", "awaiting_land", "draft_stale",
    "tiebreak_unruled",
)
THRESHOLD = dt.timedelta(minutes=60)
QUARANTINE_LONG = dt.timedelta(hours=6)
# A TIEBREAK-REQUEST waits on the adversary; past this it is a stall, not routine latency.
TIEBREAK_UNRULED = dt.timedelta(hours=2)
OWNER_MARKER = re.compile(r"<!--\s*shipyard-owner:\s*(.*?)\s*-->", re.I)
OWNERLESS_ACTIVITY = dt.timedelta(hours=2)
OWNERLESS_REPEAT = dt.timedelta(hours=6)


def _duration(name: str, default: dt.timedelta) -> dt.timedelta:
    raw = os.environ.get(name)
    if raw is None:
        return default
    try:
        return dt.timedelta(hours=float(raw))
    except ValueError:
        return default


def parse_time(value: Any) -> dt.datetime | None:
    if not value:
        return None
    try:
        parsed = dt.datetime.fromisoformat(str(value).replace("Z", "+00:00"))
    except ValueError:
        return None
    return parsed if parsed.tzinfo else parsed.replace(tzinfo=UTC)


def _age(row: dict[str, Any], now: dt.datetime) -> tuple[dt.datetime | None, int]:
    since = parse_time(row.get("since") or row.get("loop", {}).get("since"))
    if since is None:
        return None, 0
    return since, max(0, int((now - since).total_seconds() // 60))


def _claim_live(row: dict[str, Any], claims: set[tuple[int, str]]) -> bool:
    return (int(row.get("number", 0)), str(row.get("head_sha", "")).lower()) in claims


def _owner(row: dict[str, Any]) -> str:
    action = row.get("next_action") or {}
    return str(action.get("owner") or action.get("author") or row.get("author") or action.get("actor") or "repair")


def _marker(row: dict[str, Any]) -> tuple[dt.datetime | None, bool]:
    match = OWNER_MARKER.search(str(row.get("body") or ""))
    if not match:
        return None, False
    fields = dict(re.findall(r"([A-Za-z][A-Za-z0-9_-]*)=([^\s]+)", match.group(1)))
    at = parse_time(fields.get("at"))
    return at, bool(fields.get("host") and (fields.get("sid") or fields.get("session")))


def _last_activity(row: dict[str, Any]) -> tuple[dt.datetime | None, bool]:
    """Latest owner transition (push, verdict, claim) and whether any supplied value was unreadable."""
    values = [row.get(key) for key in ("last_push_at", "last_verdict_at", "last_claim_transition_at", "pushed_at")]
    activity = row.get("activity")
    if isinstance(activity, dict):
        values.extend(activity.get(key) for key in ("push", "verdict", "claim_transition"))
    supplied = [v for v in values if v not in (None, "")]
    parsed = [value for value in (parse_time(v) for v in supplied) if value is not None]
    malformed = activity not in (None, "") and not isinstance(activity, dict)
    return (max(parsed) if parsed else None), malformed or len(parsed) != len(supplied)


def _excluded(row: dict[str, Any]) -> bool:
    labels = row.get("labels") or []
    names = [label.get("name", "") if isinstance(label, dict) else str(label) for label in labels]
    return any(name.lower() in {"superseded", "owner-decision", "shipyard:hold", "parked"}
               or name.lower().startswith("parked/") for name in names)


# The steward names who must act next. These actors are systems, not an agent that could
# claim the PR: CI is running, the steward will land it, or the merge queue holds it.
SYSTEM_ACTORS = frozenset({"ci", "steward", "nobody"})


def _awaiting_land(row: dict[str, Any]) -> bool:
    """True when the steward says nothing is left for an owner to do but wait for the system.

    A PR on the landing path (checks running, admitted, queued) has no live claim and no
    recent push because none is needed. Paging the lead for it is noise. A pending
    `review-verdict` is excluded: that head is still waiting for a review, not for a land.
    """
    actor = str((row.get("next_action") or {}).get("actor") or "").lower()
    if actor not in SYSTEM_ACTORS:
        return False
    pending = " ".join([str(row.get("blocked_detail") or ""),
                        " ".join(map(str, (row.get("decision") or {}).get("contexts") or []))])
    return "review-verdict" not in pending


def _ownerless_state(row: dict[str, Any]) -> str:
    if row.get("draft") or (row.get("blocked_on") or "") == "draft":
        return "draft"
    token = str(row.get("blocked_on") or "").lower()
    if token.startswith("held") or row.get("held_by") is not None:
        return "HOLD"
    if token.startswith("required_failed") or token in {"required_red", "red_ci"}:
        return "red"
    return "awaiting review"


def _oldest_unruled_tiebreak(row: dict[str, Any], now: dt.datetime) -> tuple[dt.datetime, list[str]] | None:
    """The oldest unruled TIEBREAK-REQUEST on the row that has waited past TIEBREAK_UNRULED, with the ids it names.

    The steward census lists them as `unruled_tiebreaks: [{ids, posted_at}]`. An entry whose time
    cannot be read is skipped, never counted as old."""
    oldest: tuple[dt.datetime, list[str]] | None = None
    for item in row.get("unruled_tiebreaks") or []:
        posted = parse_time(item.get("posted_at")) if isinstance(item, dict) else None
        if posted is None or now - posted < TIEBREAK_UNRULED:
            continue
        if oldest is None or posted < oldest[0]:
            oldest = (posted, [str(i) for i in item.get("ids") or []])
    return oldest


def _notify_ownerless(item: dict[str, Any]) -> bool:
    """Send the lead notice through the existing cmux relay transport only; True when it was handed off."""
    return _relay(f"Ownerless PR {item['repo']}#{item['pr']} ({item['state']}); "
                  f"owner activity is absent or stale ({item['age_minutes']}m). "
                  "Claim or repair it.")


def _notify_tiebreak(item: dict[str, Any]) -> bool:
    return _relay(f"Unruled tiebreak on {item['repo']}#{item['pr']} ({', '.join(item['tiebreak_ids'])}); "
                  f"waiting {item['age_minutes']}m for the adversary. Route it to the adversary pass.")


def _relay(message: str) -> bool:
    try:
        # Keep the classifier provider-free. The shared target parser and send
        # path are the same ones used by release-notify and never call GitHub.
        sys.path.insert(0, str(Path(__file__).resolve().parent))
        from release_notify import read_targets, send
        targets, _, _ = read_targets(os.environ.get("SHIPYARD_STALL_CLASSIFIER_TARGETS"))
        if not targets:
            return False
        delivered, _ = send({"to": targets[0], "text": message}, os.environ.get("SHIPYARD_STALL_CLASSIFIER_CMUX", "cmux"))
        return bool(delivered)
    except (ImportError, OSError, ValueError):
        return False


def classify(rows: list[dict[str, Any]], now: dt.datetime, claims: set[tuple[int, str]] = set()) -> list[dict[str, Any]]:
    """Return deterministic stall rows, including stale drafts as `draft_stale`."""
    output: list[dict[str, Any]] = []
    for row in rows:
        if _excluded(row):
            continue
        token = str(row.get("blocked_on") or "")
        detail = str(row.get("blocked_detail") or "")
        loop = row.get("loop") or {}
        state = str(loop.get("state") or "")
        since, age = _age(row, now)
        marker_at, marker_known = _marker(row)
        marker_age = max(0, int((now - marker_at).total_seconds() // 60)) if marker_at else None
        activity, activity_unreadable = _last_activity(row)
        stale_activity = not activity_unreadable and (activity is None or now - activity >= OWNERLESS_ACTIVITY)
        owner_threshold = _duration("SHIPYARD_OWNERLESS_HOURS", dt.timedelta(hours=6))
        draft_threshold = _duration("SHIPYARD_OWNERLESS_DRAFT_HOURS", dt.timedelta(hours=72))
        row_age = parse_time(row.get("created_at") or row.get("createdAt") or row.get("since"))
        owner_age = max(0, int((now - (marker_at or row_age)).total_seconds() // 60)) if (marker_at or row_age) else 0
        held = token == "held" or token.startswith("held:") or state == "hold" or row.get("held_by") is not None
        quarantine = token == "review_quarantined" or state == "quarantined"
        draft = row.get("draft") or token == "draft"
        ownerless_age = (owner_age >= int(draft_threshold.total_seconds() // 60) if draft else
                         ((not marker_known and owner_age >= int(owner_threshold.total_seconds() // 60))
                          or (marker_at is not None and marker_age is not None
                              and marker_age >= int(owner_threshold.total_seconds() // 60))))
        ownerless = (not quarantine and not _claim_live(row, claims) and not row.get("repair_claim")
                     and stale_activity and ownerless_age)
        # Probe false positives require affirmative reviewer text and no blocking finding.
        lower = detail.lower()
        approve = "approve" in lower or "safe" in lower
        blocking = ("no blocking" not in lower) and any(word in lower for word in ("blocking", "hold", "fail", "must-fix", "must fix", "changes requested"))
        tiebreak_wait = _oldest_unruled_tiebreak(row, now)
        if ownerless and draft:
            # A stale draft is a backlog to sweep, not a PR waiting on an owner: it is counted
            # separately and never pages, so `ownerless` keeps meaning a non-draft with no live claim.
            kind, action = "draft_stale", "report"
        elif ownerless and _awaiting_land(row):
            # Counted so the backlog stays visible, but never paged: no owner can speed it up.
            kind, action = "awaiting_land", "report"
        elif ownerless:
            kind, action = "ownerless", "page lead"
        elif quarantine and approve and not blocking and age >= 0:
            kind = "quarantine_probe_false_positive"
            action = "review_unverified clear" if age >= 0 else "report"
        elif quarantine and age >= int(QUARANTINE_LONG.total_seconds() // 60):
            kind, action = "quarantine_long", "page review owner"
        elif held and int(loop.get("level", 0) or 0) >= 2:
            kind, action = "hold_loop", "strong-model repair with reviewer preflight"
        elif held and age >= 60 and not _claim_live(row, claims) and not row.get("repair_claim"):
            # A repair claim is not inferred from prose: the local ledger is the fence.
            kind = "repair_abandoned" if row.get("repair_claim_expired") or row.get("repair_claim") else "hold_unnoticed"
            action = "repair dispatch"
        elif (token.startswith("required_failed") or token in {"required_red", "red_ci"}) and age >= 60 and not _claim_live(row, claims) and not row.get("repair_claim"):
            kind, action = "red_ci_unowned", "repair dispatch"
        elif token.startswith("stack_base_merged") or token == "stale_stack_base" or (token == "merge_state:BEHIND" and row.get("base_pr_merged")):
            kind, action = "stack_base_merged", "repair dispatch (merge main)"
        else:
            kind, action = None, ""
        if tiebreak_wait is not None and not draft:
            # Reported beside the PR's own stall, never instead of it: an unruled tiebreak must not
            # hide a red required check or an unowned HOLD that still needs its repair dispatch.
            output.append({
                "class": "tiebreak_unruled", "pr": int(row.get("number", 0)), "head": row.get("head_sha"),
                "owner": _owner(row), "since": tiebreak_wait[0].isoformat().replace("+00:00", "Z"),
                "age_minutes": max(0, int((now - tiebreak_wait[0]).total_seconds() // 60)),
                "action": "route to the adversary", "tiebreak_ids": tiebreak_wait[1],
                "state": None, "owner_age_minutes": None,
                "mode": os.environ.get("SHIPYARD_STALL_CLASSIFIER_TIEBREAK_UNRULED", "shadow").lower(),
            })
        if kind is None:
            continue
        output.append({
            "class": kind, "pr": int(row.get("number", 0)), "head": row.get("head_sha"),
            "owner": _owner(row), "since": since.isoformat().replace("+00:00", "Z") if since else None,
            "age_minutes": age, "action": action,
            "tiebreak_ids": None,
            "state": _ownerless_state(row) if kind in ("ownerless", "awaiting_land", "draft_stale") else None,
            "owner_age_minutes": owner_age if kind in ("ownerless", "awaiting_land", "draft_stale") else None,
            "mode": os.environ.get("SHIPYARD_STALL_CLASSIFIER_" + kind.upper(), "shadow").lower(),
        })
    return output


def _claims(path: Path) -> set[tuple[int, str]]:
    """Read optional JSON claim rows; malformed files fail closed."""
    try:
        value = json.loads(path.read_text())
    except (OSError, ValueError):
        return set()
    if isinstance(value, dict):
        value = value.get("claims", [])
    if not isinstance(value, list):
        return set()
    out = set()
    for item in value:
        try:
            out.add((int(item["pr"]), str(item["head"]).lower()))
        except (KeyError, TypeError, ValueError):
            continue
    return out


def run(tick_path: Path, summary_path: Path, state_dir: Path, now: dt.datetime | None = None, claims_path: Path | None = None) -> list[dict[str, Any]]:
    now = now or dt.datetime.now(UTC)
    try:
        payload = json.loads(tick_path.read_text())
    except (OSError, ValueError):
        return []
    all_rows: list[dict[str, Any]] = []
    for repo in payload.get("repos", []):
        repo_name = repo.get("repo", "")
        claims = _claims(claims_path) if claims_path else set()
        rows = classify(repo.get("prs", []), now, claims)
        for item in rows:
            item["repo"] = repo_name
        all_rows.extend(rows)
    if all_rows:
        state_dir.mkdir(parents=True, exist_ok=True)
        stamp = now.strftime("%Y%m%dT%H%M%SZ")
        (state_dir / f"{tick_path.stem}-{stamp}.json").write_text(json.dumps({"stalls": all_rows}, sort_keys=True) + "\n")
        actions_path = state_dir / "actions.json"
        try:
            actions = json.loads(actions_path.read_text())
        except (OSError, ValueError):
            actions = {}
        counts: dict[str, int] = {}
        ownerless = [item for item in all_rows if item["class"] == "ownerless"]
        for item in ownerless:
            key = f"ownerless:{item['repo']}#{item['pr']}"
            previous = parse_time(actions.get(key))
            if (previous is None or now - previous >= OWNERLESS_REPEAT) and _notify_ownerless(item):
                actions[key] = now.isoformat()
        for item in (i for i in all_rows if i["class"] == "tiebreak_unruled"):
            key = f"tiebreak:{item['repo']}#{item['pr']}"
            previous = parse_time(actions.get(key))
            if (previous is None or now - previous >= OWNERLESS_REPEAT) and _notify_tiebreak(item):
                actions[key] = now.isoformat()
        for item in all_rows:
            counts[item["class"]] = counts.get(item["class"], 0) + 1
        census = ",".join(f"{kind}:{counts[kind]}" for kind in CLASSES if kind in counts)
        oldest = max((item["owner_age_minutes"] for item in ownerless), default=None)
        with summary_path.open("a") as handle:
            suffix = f" oldest=ownerless:{oldest}m" if oldest is not None else ""
            handle.write(f"{now.strftime('%Y%m%dT%H%M%SZ')} stalls={census}{suffix}\n")
        for item in all_rows:
            # tiebreak_unruled is relay-only: the adversary's queue reads the request itself, and no
            # consumer acts on a dispatch record addressed to it.
            if item["mode"] != "apply" or item["action"] == "page review owner" or item["class"] == "tiebreak_unruled":
                continue
            key = f"{item['repo']}#{item['pr']}@{item.get('head')}:{item['class']}"
            previous = parse_time(actions.get(key))
            if item["class"] == "quarantine_probe_false_positive" and previous and now - previous < dt.timedelta(hours=6):
                continue
            actions[key] = now.isoformat()
            dispatch = state_dir / "repair-dispatches.jsonl"
            with dispatch.open("a") as handle:
                handle.write(json.dumps({"at": now.isoformat(), **item}, sort_keys=True) + "\n")
        actions_path.write_text(json.dumps(actions, sort_keys=True) + "\n")
    return all_rows


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--tick", required=True, type=Path)
    parser.add_argument("--summary", required=True, type=Path)
    parser.add_argument("--state-dir", required=True, type=Path)
    parser.add_argument("--claims", type=Path)
    args = parser.parse_args()
    print(json.dumps(run(args.tick, args.summary, args.state_dir, claims_path=args.claims), sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
