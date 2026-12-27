# PR flow monitor

The steward updates a durable flow ledger after each `--apply` pass for every
repository given. It reads the same report, so monitoring adds no GitHub reads.
The ledger is `flow-monitor.json` in the Shipyard state directory. Alerts are
appended to `flow-monitor-alerts.jsonl` and sent to the repository's lead
(`[relay.repo."OWNER/REPO"] lead`, with `[relay] mode = "send"`).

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
Each alarm is one message to the lead. Failed sends are retried when a pass
observes the same base and the alarm still holds. The ledger saves a raised
row before the first send and a delivery row after relay success. It retries
log writes from those saved rows. An alarm closes when its state ends, or when
no pass has observed its base for 24 hours while the repository was read. A new queue episode or base commit
can raise another alarm. The owner is the PR's
registered session on the steward host, the configured lead, or `unassigned`.
**See what fired.** `shipyard flow status` on the steward host prints the open
alarms with the owner, since when, and whether the lead was told; `--json`
returns the complete ledger. `flow-monitor-alerts.jsonl` has one line when an
alert is raised and one when it is delivered, for each repeat as well.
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
