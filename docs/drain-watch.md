# Drain watch

`tools/metrics/drain_watch.py` catches stalled drains and runner faults without
anyone reading a log. The steward tick starts it detached (same pattern as the
fleet deploy and the loss report), from the deploy clone at `origin/main`. It
reads local files only, takes its own lock, and exits 0 whatever happens;
`SHIPYARD_DRAIN_WATCH=off` turns it off.

## What it checks

| Kind | Fires when | Reads |
| --- | --- | --- |
| `drain_stall` | A repository has an actionable PR (same classification as the loss report: `required_pending` and other waits are normal) waiting 2 hours or more, and no PR of that repository went from `queued`, `admitted` or `ready` to gone in the last 2 hours. Needs about 1h45m of tick history and a tick in the last 30 minutes, else no verdict. | Live tick JSON |
| `stale_hold` | A `held` / `held:*` row is at least 45 minutes old or has a matching overdue record marked `stale_hold`. The existing repository alert includes the repair instruction from marked rows. | Latest tick (`repos[].prs[]`, `repos[].dwell.overdue[]`) |
| `stuck_approved` | The steward's latest tick (30 minutes old or less) has an `approved_stuck` dwell row for a PR it manages, at its current head: approved at its exact head, every required check green, not merged or queued for 60 minutes or more, whatever holds it. One finding per PR and head, naming the steward's `blocked_on`. Never suppressed. Unlike the other kinds it is not cleared after 3 runs without it: the issue closes only when a fresh tick shows the PR gone (merged or closed) or at another head; a missing row or a stale tick keeps it. | Latest tick (`repos[].dwell.overdue[]`) |
| `pr_dirty`, `pr_red`, `review_wait` | A PR row whose steward `loop.state` is `dirty` (60 minutes or more, `DRAIN_WATCH_DIRTY_MIN`), `required_red` (45, `DRAIN_WATCH_RED_MIN`) or `awaiting_review` (120, `DRAIN_WATCH_REVIEW_WAIT_MIN`), dated from the loop's own `since` (when it entered that state; the row's `since` is the head's push time for a dirty row, and a loop without a `since` is skipped), in a tick 30 minutes old or less. Skipped while a repair claim directory for the PR has a `pid` file younger than 30 minutes (an older one is `stuck_claim`), for a read-deferred row, and by the page filter below. One finding per repository and kind, keyed `<kind>:<repo>`. Only `loop.state` counts, never the token. A HOLD past its bound is `stale_hold` and an approved, green, unmerged PR is `stuck_approved`. Two live claimants on one PR and a repository with open agent PRs missing from the fleet list need GitHub reads (claim comments, a PR list), so they are not detected here. | Latest tick (`repos[].prs[].loop`), claim directories |
| `base_held` | The steward's base-poison hold has kept approved, green PRs out of the merge queue (a `held_base_poisoned:<context>` mutation; a dry-run `would_hold_` holds nothing) in every readable tick for 30 minutes or more (`DRAIN_WATCH_BASE_HELD_MIN`, set in the steward tick's environment). One finding per repository and episode, keyed `base_held:<repo>`, naming the confirmed contexts, how long, how many PRs it holds and each context's cause text from the tick's `base_poison` report (the failing check's output title, else its first error line). An unreadable tick neither starts nor ends the episode; only a readable tick that holds nothing ends it. It clears only on a fresh (30 minutes or less), readable tick that holds nothing: a stale or errored newest tick keeps it, like `base_stalled`. | Live tick JSON (`repos[].prs[].mutation`, `repos[].base_poison`) |
| `merge_group_stalled` | A queued row the steward marked `merge_group_stalled:<context>`: every run on its merge group finished and a required context never reported, or a required context reported failure on its group while every entry ahead passed it. | Latest tick |
| `merge_group_never_started` | A queued row the steward marked `merge_group_never_started:<context>`: no `merge_group` workflow run ever started on its group head (no runner, or a workflow that did not trigger). Never suppressed. | Latest tick |
| `stuck_claim` | A directory under `pass-runner/repair-claims/<owner>_<repo>_<pr>/` whose `pid` file is 30 minutes or more old, while the PR's head in the latest tick still equals the head of the PR's last line in `repair-attempts.log`. It cannot see a comment without a push (no GitHub reads), and it does not check the pid, which is only meaningful on the host that runs the claim. | Claim dirs, `repair-attempts.log`, tick |
| `launcher_fallback` | The steward tick ran directly although ShipyardLauncher.app is activated on the host: a `launcher-fallback reason=<r> FINDING detail=<d>` line in `summary.log` newer than the last run's (15 minutes back on a first run). The tick writes one for every such fallback (the launcher not active after one retry of a `grant_unknown*` answer, a timed-out check, a failed exec, a script the launcher refused, a missing executable, a record a recheck demoted after finding the grant revoked), never when the record was never written or `SHIPYARD_STEWARD_LAUNCHER=off`. Running directly raises a privacy prompt per new Shipyard path, so one fallback is announced and a second consecutive one files the issue. | Tail of `summary.log`, last stamp in the state file |
| `pass_fault` | New lines since the last run in `fleet-pass`, in the runner's own logs (`<lane>.log` and `<lane>.launchd.log`; the `*.last-output.txt` agent transcripts are not scanned) containing `PermissionError`, `Operation not permitted`, `command not found`, `getcwd`, `Unable to read current working directory`, `sr status timed out` or `Traceback`. Counted per signature and lane (the file name before the first dot, such as `repair-2`). | Offsets in the state file; a truncated or replaced file restarts at 0, a partial last line waits for its newline; the first ever run seeds at the end so history is not counted |

For a pending HOLD alert, drain-watch looks up the issue by its marker.
A recurring overdue HOLD reopens the existing issue with current evidence.
Drain-watch reads the issue back before recording the reopen as complete.
If the newest tick is missing or expired, or the affected PR was deferred
or unclassified, an open issue keeps the unresolved status and replaces the
old instructions. A fresh clear tick retires the instructions before the
issue can close.

A line with a leading ISO timestamp is attributed to that time, any other line
to the preceding timestamped line (remembered per file across runs). A line
attributed to a time before the last run (minus 15 minutes; 2 hours before now on a
first run) is old content and is not counted, so a quoted old error never counts as
new. A line with no timestamp before it cannot be proven old and is counted.

## What is a page

A finding that asks an agent to act is a page. Invariant `page_only_on_merge_blocking`:
a PR row is dropped from a finding (and counted as suppressed) when

- its `loop.state` (when the tick has one) or `blocked_on` is `queued` or `capacity_queued`;
- its token names contexts (`required_failed:a,b`, `held:ctx`, `merge_group_stalled:ctx`, `merge_group_never_started:ctx`)
  and none is in the repository's `required_contexts` from the tick (the steward reads
  them from the rulesets, never the classic branch-protection endpoint). An empty list
  means unknown and filters nothing.

A `loop.state` in the tick wins over the token. A queued PR is only suppressed while it has
been queued under 2 hours (`DRAIN_WATCH_QUEUED_BOUND_MIN`); past that the queue is stuck and
it pages. `merge_group_stalled` and `merge_group_never_started` are never suppressed. Token and required names are compared
without a trailing ` (app_id=N)`, which the steward's required list carries for app-bound checks.

`stuck_claim` is never silenced by activity in the claim directory: drain-watch reads local
files only, cannot see a session's subagent transcripts and cannot tell progress from a
heartbeat. A real subagent-activity source is still open.

`shipyard wait pr --state actionable` already answers `capacity_queued` with "Not blocked"
and never matches on it.

Pages (a finding announced for the first time) are counted per kind and day in
`drain-watch-state.json` (`pages`), and suppressed candidates per reason (`suppressed`,
once per PR and reason per day). The daily loss report prints both under "Pages per class".

## Output

- One line in `summary.log` the first time a finding is seen:
  `drain-watch kind=<kind> repo=<r> lane=<l> detail=<...> first_seen=<ts> count=<runs>`.
  After that it is counted in `drain-watch-state.json`, not announced again.
- On the second consecutive run in which the finding persists, one issue in
  `danielraffel/Shipyard` through `ghapp api`, labelled `drain-watch`, carrying
  `<!-- drain-watch:<key> -->` and the evidence. The marker finds the issue again
  if the state is lost, so there are no duplicates. The body is refreshed at most
  hourly.
- After 3 consecutive runs without the finding the issue is commented on and
  closed, and the state entry is dropped.
- A failed issue call is one `drain-watch ERROR` line; the finding is retried next run.

`python3 -I tools/metrics/drain_watch.py --dry-run [--from-start]` prints what
would be announced and filed and changes nothing. `--from-start` counts log
lines from the beginning on a first run.
