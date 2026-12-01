# Autonomy mode

One key on a repository's base branch says how much the merge steward may do
on its own:

```toml
# .shipyard/config.toml on the base branch
[autonomy]
mode  = "shadow"   # "off" (the default when absent), "shadow" or "full"
epoch = 1          # raised by one each time the mode is turned on again
```

The steward reads it from the base config it already fetches each pass, never
from a pull request head, so turning the mode on is a reviewed change to the
base branch.

## What each mode does

- `off`, no `[autonomy]` table, or a table that does not parse: nothing
  changes. The policy parsers see the base config exactly as written.
- `shadow`: each knob with a preset moves to its recording value (`shadow` or
  `dry-run`) when the base config does not set that key itself. It adds no
  GitHub write. Today the only preset is `[auto_merge] mq_stall_recover =
  "shadow"` on a merge-queue base.
- `full`: each graduated knob moves to its acting value, and every other
  preset knob behaves as under `shadow`. Graduation is a code change with its
  own evidence (`GRADUATED` in `src/autonomy.rs`), never a config value. The
  graduated set is empty, so `full` behaves exactly like `shadow`.

An explicit per-knob key in the base config always wins over the mode. The
mode never sets an approval, reviewer, governance or machine-only key, and
never `unstable_advisory_checks` or `adopt_bot_authors`; tests over the
expansion's output enforce that.

## The four groups

`KNOBS` in `src/autonomy.rs` classifies every autonomy knob in the fleet. It
is the one list the mode, `status` and the host off switch work from.

| Group | What is in it | The mode | A host clamp |
|---|---|---|---|
| A. Safety and restrictions | The unapproved-admission sweep and stale-arm disarm, the hold-label withdrawal (a held pull request still queued or armed is dequeued and disarmed), `unapproved_dequeue`, the reviewer, the approval keys, hold labels, guards, `merge_queue/HOLD`, the claim fence, `[base_health] merge_group_hold`, `red_everywhere`, and the admission guards `generated_path_batch_guard`, `red_check_outranks_pending`, `infra_only_same_head_retry` | never sets | never lowers |
| B. Landing | Merge or enqueue of the exact approved green head, `--arm-unqueued`, `solo_entry`, `[base_health] auto_jump` | never sets | `off` leaves it running |
| C. Autonomous acts | The writing dwell acts, `flake_requeue`, `environment_requeue`, `dequeue_doomed_groups`, the `[base_health]` triage acts and `merge_group_pause`, `mq_stall_recover`, `pr_stall_recover`, `adopt_bot_authors`, `--infra-rerun`, `--max-transient-reruns`, capacity preemption and coalescing | presets only | forces to shadow, report, dry-run or off |
| D. Signals | Escalations, `repair_unstable_reds` routing, `notify_fix_pr`, `--wake-owner`, the relay, invariants | never sets | never lowers |

A clamp lowers actions, never restrictions: `merge_group_hold = "on"` and
`red_everywhere = "enforce"` hold heads, so lowering them would let more
through.

Some knobs live outside the steward pass: Shipyard's release workflows, the
tartci host agents (self-update, the reaper), the recovery worker, the fleet
deploy in the m3 tick and the operator commands. A switch on the steward does
not reach them; `status` lists them.

## `shipyard autonomy status`

```
shipyard autonomy status --repo danielraffel/Shipyard [--json]
shipyard autonomy status --all
shipyard autonomy status --repo o/r --config-file .shipyard/config.toml [--merge-queue]
```

Per knob it prints the group, the value the base sets (`explicit`), the value
the mode would set, the effective value, its source (`baseline`, `mode`,
`explicit`, `host`) and why.

It reads `<state>/autonomy/<owner>__<repo>.status.json`, which the steward's
`--apply` pass writes for each repository it observed, so it makes no GitHub
read. Without `--repo` it lists every repository in the steward's fleet list
and every repository with a snapshot. `--config-file` resolves a local copy of
a base config instead (steward flags are then unknown), for checking a change
before it merges.
