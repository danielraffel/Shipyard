# Deliberate cancels

A cancelled required check normally means an interruption: the runner went
away, or a newer run took its place. So the steward re-runs it. When someone
cancels a run on purpose, for example to free a Mac for a release, that re-run
undoes the decision.

A marker on the head tells the steward to leave such a run alone.

## The marker

The marker is a commit status on the head, one per run:

```text
context:     shipyard/deliberate-cancel/<run id>
state:       success
description: active until=2026-12-25T10:00:00Z attempt=1 owner=lead: the release needs a Mac
```

- Only a status written by the fleet App counts.
- The state is always `success`, because any other state would hold a pull
  request without a merge queue. The first word of the description says whether
  the marker is `active` or `lifted`.
- A status belongs to one commit, so a push ends it.

## While it is active

The steward does not re-run the run and does not count its cancelled checks as
red, so no repair pass starts. The row reads `deliberate_cancel` and names the
run, who cancelled it, until when and why. The pull request cannot merge,
because the required checks have not passed. A check that failed for real still
reads `required_failed`.

A marker that does not parse still holds, and is an error on the row. When
GitHub does not answer for the statuses, the whole repository read fails, and
nothing is re-run on that pass.

## How it ends

- **A newer marker** of the same run that says `lifted`.
- **A push.** The new head has no marker and runs its checks.
