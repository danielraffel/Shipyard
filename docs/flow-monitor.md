# PR flow monitor

The steward updates a durable flow ledger after each pass. It reads the same
per-repository report, so monitoring adds no GitHub census. The ledger is in the
Shipyard state directory as `flow-monitor.json`; alerts are appended to
`flow-monitor-alerts.jsonl` for the configured lead relay to consume.

The first slice monitors these PR-level states emitted by each steward report:

| State | Default budget | Next action |
|---|---:|---|
| `awaiting_verdict` | 45 minutes | obtain a verdict on the exact head |
| `approved_green_not_enqueued` | one steward pass (5 minutes default) | run the next steward admission pass; for `carries_unapproved_commits:#Q`, name #Q and how to clear it |
| `merge_group_runner_stalled` | 30 minutes (p90 placeholder) | inspect runner and capacity evidence |

An item records `entered_at`. Once overdue it alerts, then alerts again every
budget interval until the state changes or the PR leaves the report. A state
change resets the repeat timer. `shipyard flow status` prints the current table;
`--json` returns the complete ledger.

The monitor uses `blocked_on` and `decision.action` from the serialized report;
repair comment history is not part of that report and is therefore not
classified here. Budgets can be overridden in the existing Shipyard config,
globally or per repository:

```toml
[flow_monitor]
awaiting_verdict_secs = 2700
approved_green_not_enqueued_secs = 300

[flow_monitor.repo."OWNER/REPO"]
merge_group_runner_stalled_secs = 1800
```

The pass reports the steward's already-counted REST and GraphQL reads. Lane
holds, unpublished lane results, launcher failures, and host-capacity episodes
remain a follow-up slice.
