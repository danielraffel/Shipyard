#!/usr/bin/env python3
"""Whether a merge-queue entry may leave its own slow proof to an entry behind it.

Under `HEADGREEN` GitHub lands an entry as soon as a later group that contains it is green. While such a group runs its own
proof, the proof of the entry ahead repeats part of the same work. `decide` says whether that proof can wait.

It only ever answers "hold" or "release". A held check stays pending: only GitHub's merge ends it without a proof. It never
turns green by pointing at another run, because the covering entry can still be removed for another reason, and the held one
would then land alone. Everything unknown, malformed or late releases.

This is a pure function. It reads nothing, waits for nothing, and nothing calls it yet. It needs only the standard library,
so that a repository can carry this one file and run it with `python3 -I`. Its rules are in docs/automated-draining.md
("One proof for a chain of queue entries").
"""
from __future__ import annotations

import dataclasses
import datetime as dt
import re

SHA = re.compile(r"[0-9a-f]{40}")
#: Where an entry's own proof stands.
UNDECIDED = "undecided"  # nobody knows yet whether it needs the proof
REPORTS = "reports"  # it needs none, or reuses one: it proves nothing about the entries ahead
HELD = "held"  # it waits for a cover itself, so it is none
QUEUED, RUNNING, PASSED = "queued", "running", "passed"
ENDED = "ended"  # failed, timed out or cancelled
PROOFS = {UNDECIDED, REPORTS, HELD, QUEUED, RUNNING, PASSED, ENDED}


@dataclasses.dataclass(frozen=True)
class Entry:
    """One entry of the queue as it is now."""
    pr: int
    head: str  # the group's commit
    base: str  # the commit the group is built on
    proof: str  # one of PROOFS
    admitted: dt.datetime | None = None  # added_to_merge_queue in UTC, which a rebuild does not move
    attempt: int | None = None  # of the run that holds the proof
    red: bool | None = None  # another required check failed on the group


@dataclasses.dataclass(frozen=True)
class Decision:
    hold: bool
    reason: str
    cover: int | None = None  # the pull request whose proof is waited for


def well_formed(e, now):
    """Every field, also of the entries behind: a field that reads as "no trouble" by accident must not keep a hold."""
    return (type(e.pr) is int and e.pr > 0 and all(type(x) is str and SHA.fullmatch(x) for x in (e.head, e.base))
            and type(e.proof) is str and e.proof in PROOFS and type(e.attempt) is int and e.attempt > 0 and type(e.red) is bool
            and (e.admitted is None or (type(e.admitted) is dt.datetime and e.admitted.tzinfo is dt.timezone.utc
                                       and e.admitted <= now)))


def release(reason):
    return Decision(False, reason)


def decide(queue, head, now, limit):
    """Hold or release the proof of the group `head`. `queue` is the whole queue from the front, `limit` the longest time
    since the admission. The caller asks again until the answer is "release", and then starts the proof for good."""
    try:
        return _decide(list(queue), head, now, limit)
    except Exception as error:  # a proof is never kept waiting by something this file did not expect
        return release(f"unreadable: {type(error).__name__}")


def _decide(queue, head, now, limit):
    if not all(well_formed(e, now) for e in queue) or any(len({pick(e) for e in queue}) != len(queue) for pick in (lambda e: e.head, lambda e: e.pr)):
        return release("malformed queue")
    place = next((i for i, e in enumerate(queue) if e.head == head), None)
    if place is None:
        return release("not in the queue")  # a group from before a rebuild
    own = queue[place]
    if own.admitted is None:
        return release("admission unknown")
    if now - own.admitted >= limit:
        return release("time limit")
    if own.red:
        return release("own check failed")
    if any(entry.base != previous.head for previous, entry in zip(queue, queue[1:])):
        return release("chain broken")  # the queue is being rebuilt
    behind, below = [], head
    for entry in queue[place + 1:]:
        if entry.base != below:
            return release("chain broken")  # the queue is being rebuilt
        behind.append(entry)
        below = entry.head
    # Every entry that waits for one behind it sees the same trouble, so all of them start at once.
    trouble = next((e for e in behind if e.red or e.proof == ENDED or e.attempt != 1), None)
    if trouble:
        return release(f"#{trouble.pr} behind failed, ended or was rerun")
    cover = next((e for e in behind if e.proof in (QUEUED, RUNNING, PASSED)), None)
    if cover:
        return Decision(True, "covered", cover.pr)
    if any(e.proof == UNDECIDED for e in behind):
        return release("entries behind undecided")
    return release("no proof behind")
