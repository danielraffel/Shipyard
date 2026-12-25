# Deliberate cancels

A cancelled required check normally means an interruption: the runner went
away, or a newer run took its place. So the steward re-runs it. When someone
cancels a run on purpose, for example to free a Mac for a release, that re-run
undoes the decision.

`shipyard cancel-runs` cancels a run and marks it:

```sh
shipyard cancel-runs acme/app#123 --reason "the release needs a Mac"
shipyard cancel-runs acme/app#123 --run 5171 --run 5172 --for 12 --reason "..."
shipyard cancel-runs acme/app#123 --lift
```

Without `--run` it takes every run of the current head that has a job waiting
and none in progress, except the run of the approval check. A named run with a
job in progress is refused unless `--allow-started` is given. A named run that
is cancelled already is only marked. The command prints what it did to each run
and exits nonzero if any run failed.

## The marker

The marker is a commit status on the head, one per run:

```text
context:     shipyard/deliberate-cancel/<run id>
state:       success
description: active until=2026-12-25T10:00:00Z attempt=1 owner=lead: the release needs a Mac
```

- Only a status written by the fleet App counts. The command checks who GitHub
  recorded as the writer before it cancels anything.
- The state is always `success`, because any other state would hold a pull
  request without a merge queue. The first word of the description says whether
  the marker is `active` or `lifted`.
- The marker is written before the cancel. If the cancel does not go through,
  the marker is lifted again.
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

- **Time.** After 6 hours, or what `--for` says (at most 72), the steward
  re-runs the run and lifts the marker, on any attempt. A pull request with a
  hold label (`shipyard:hold`, `owner-decision`, `superseded`, `PARKED/*`)
  waits: its row says that the time is over, and the first pass without the
  label re-runs the run.
- **`--lift`.** The same, now. It fails while GitHub is still cancelling the
  run.
- **A push.** The new head has no marker and runs its checks.
