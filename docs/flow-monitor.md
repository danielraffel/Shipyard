# PR flow monitor

The steward updates a durable flow ledger after each `--apply` pass, for every
repository the pass was given. It reads the same per-repository report, so
monitoring adds no GitHub reads. The ledger is `flow-monitor.json` in the
Shipyard state directory. Alerts are appended to `flow-monitor-alerts.jsonl` and
sent to the repository's lead (`[relay.repo."OWNER/REPO"] lead`, with `[relay]
mode = "send"`).

## States that repeat

| State | Default budget | Next action |
|---|---:|---|
| `awaiting_verdict` | 45 minutes | obtain a verdict on the exact head |
| `merge_group_runner_stalled` | 30 minutes (p90 placeholder) | inspect runner and capacity evidence |

An item records `entered_at`. Once overdue it alerts, then alerts again every
budget interval until the state changes or the PR leaves the report. A state
change resets the repeat timer. An approved head that is not admitted is not
here: the [dwell limits](automated-draining.md) report it.

## Landing alarms: sent once each

| Alarm | Raised when | Default |
|---|---|---:|
| `left_queue_without_merging` | a queued PR is open, at the same head, and out of the queue on two passes in a row | second pass |
| `draft_in_merge_queue` | a draft PR is in the queue; GitHub will still merge it | at once |
| `queued_work_not_merging` | the queue is not empty and the base has not moved | 90 minutes |

Each alarm is one message to the lead. If the send fails, or no lead is
configured, it is tried again on every pass until one send works. The log gets
one line before it is first sent and one when it is delivered. It closes when its
state ends. The same head going in and out of a state does not page twice; a new
queue episode or base commit does. Each records an `owner`: the session
registered for the PR on this host, else `lead <host>/<surface>`, else
`unassigned`.

A PR has not "left the queue" after a merge, a push (the new head starts a new
review), a fleet hold label, native auto-merge armed again, or the steward's own
removal.

Sends share the pass's time budget, and always get at least 20 seconds. The
ledger is saved after each delivery.

**See what fired.** `shipyard flow status` on the steward host prints the open
alarms with the owner, since when, and whether the lead was told; `--json`
returns the complete ledger. `flow-monitor-alerts.jsonl` keeps every line.

**Turn them off** with `landing_alarms = false` (below). The next pass forgets
the open alarms and what it knew of the queue, and the steward is otherwise
unaffected.

The monitor uses `blocked_on` and `decision.action` from the serialized report;
repair comment history is not part of that report and is therefore not
classified here.

## Settings

Each can be set globally or per repository in the steward host's machine config:

```toml
[flow_monitor]
awaiting_verdict_secs = 2700
queued_work_not_merging_secs = 5400
landing_alarms = true

[flow_monitor.repo."OWNER/REPO"]
merge_group_runner_stalled_secs = 1800
```

The pass reports the steward's already-counted REST and GraphQL reads. Lane
holds, unpublished lane results, launcher failures, and host-capacity episodes
remain a follow-up slice.
