# Deliberate cancels

A cancelled required check normally means an interruption: the runner went
away, or a newer run took its place. So the steward re-runs it. When someone
cancels a run on purpose, for example to free a Mac for a release, that re-run
undoes the decision.

`shipyard cancel-runs` cancels and marks runs of the current pull request head.

```sh
shipyard cancel-runs OWNER/REPO#N --reason "the release needs a Mac"
shipyard cancel-runs OWNER/REPO#N --run 5171 --run 5172 --reason "the release needs a Mac"
shipyard cancel-runs OWNER/REPO#N --lift
```

Without `--run`, the command selects runs with a queued job and no jobs in
progress. Bulk selection excludes approval workflows and
`pull_request_target` runs. For a named run, `--allow-started` permits
cancellation while a job is in progress. An already cancelled run only
needs a marker. The command reports each result and exits nonzero if any
run failed. Use `--dry-run` to preview the action and `--for` to set the
marker deadline.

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
- The marker is written before the cancel. If GitHub has not confirmed the
  outcome, the marker stays active. Use `--lift` once the run settles.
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

- **`--lift`.** Reruns a cancelled attempt that matches the marker. A newer
  attempt or a completed run with another conclusion only needs the marker
  lifted. Preview and execution both refuse an in-flight matching attempt.
- **A push.** The new head has no marker and runs its checks.
