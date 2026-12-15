"""Replay queue snapshots for confirmed merge-conflict removals.

Read one PR's ordered snapshots from JSON on stdin. Each snapshot names the
removal time, candidate head, base commit, and ordered pairs of PR number and
head SHA. The input must describe the queue at admission. Write the receipts
to the metrics cache under OWNER__REPO/merge-conflict-replay/PR.json.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile

OID = re.compile(r"(?:[0-9a-f]{40}|[0-9a-f]{64})")
STAMP = re.compile(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ")


def valid_oid(oid):
    return isinstance(oid, str) and OID.fullmatch(oid) is not None


def replay(repo, snapshot):
    when, base, head, ahead = (snapshot[k] for k in ("removed_at", "base", "head", "ahead"))
    if not isinstance(when, str) or not STAMP.fullmatch(when):
        raise ValueError("invalid removal timestamp")
    if not valid_oid(base) or not valid_oid(head):
        raise ValueError("invalid base or candidate commit")
    seen = set()
    for number, queued in ahead:
        if type(number) is not int or number <= 0 or number in seen or not valid_oid(queued):
            raise ValueError("invalid or duplicate queue entry")
        seen.add(number)

    with tempfile.TemporaryDirectory(prefix="shipyard-conflict-") as objects:
        source = subprocess.check_output(
            ["git", "-C", repo, "rev-parse", "--path-format=absolute", "--git-path", "objects"],
            text=True, timeout=10,
        ).strip()
        env = {**os.environ, "GIT_OBJECT_DIRECTORY": objects, "GIT_ALTERNATE_OBJECT_DIRECTORIES": source,
               "GIT_AUTHOR_NAME": "Shipyard", "GIT_COMMITTER_NAME": "Shipyard",
               "GIT_AUTHOR_EMAIL": "shipyard@example.invalid", "GIT_COMMITTER_EMAIL": "shipyard@example.invalid"}

        def git(*args):
            return subprocess.run(
                ["git", "-C", repo, "--no-replace-objects", *args],
                capture_output=True, text=True, env=env, timeout=30, check=False,
            )

        def merge(left, right):
            result = git("merge-tree", "--write-tree", "--no-messages", left, right)
            tree, _, _ = result.stdout.partition("\n")
            if result.returncode not in (0, 1) or not valid_oid(tree):
                raise ValueError("queue replay could not merge the input revisions")
            return tree if result.returncode == 0 else None

        if merge(base, head) is None:
            return {**snapshot, "cause": "merge_conflict:base"}

        tip = base
        for number, queued in ahead:
            tree = merge(tip, queued)
            if tree is None:
                return None
            commit = git("commit-tree", tree, "-p", tip, "-p", queued, "-m", "Merge queued head")
            tip = commit.stdout.strip()
            if commit.returncode or not valid_oid(tip):
                raise ValueError("queue replay could not write the integration commit")
            if merge(tip, head) is None:
                return {**snapshot, "cause": f"merge_conflict:ahead=#{number}"}
        return None


def attributed_removals(events, receipts):
    """Use a receipt only for the matching GitHub removal and an unambiguous cause."""
    by_time = {}
    for receipt in receipts if isinstance(receipts, list) else []:
        if not isinstance(receipt, dict):
            continue
        when, cause = receipt.get("removed_at"), receipt.get("cause")
        if not isinstance(when, str) or not STAMP.fullmatch(when):
            continue
        if not valid_oid(receipt.get("base")) or not valid_oid(receipt.get("head")):
            continue
        if not isinstance(cause, str) or not re.fullmatch(r"merge_conflict:(?:base|ahead=#[1-9][0-9]*)", cause):
            continue
        signature = (cause, receipt["base"], receipt["head"])
        by_time.setdefault(when, set()).add(signature)
    return [
        (when, next(iter(by_time[when]))[0] if reason == "merge_conflict" and len(by_time.get(when, ())) == 1 else reason)
        for when, reason in events
    ]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("repo", help="local Git repository containing the replay commits")
    args = parser.parse_args()
    snapshots = json.load(sys.stdin)
    json.dump([proof for snapshot in snapshots if (proof := replay(args.repo, snapshot))], sys.stdout)
    print()


if __name__ == "__main__":
    main()
