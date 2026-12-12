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
| C. Autonomous acts | The writing dwell acts, `flake_requeue`, `environment_requeue`, `dequeue_doomed_groups`, the `[base_health]` triage acts and `merge_group_pause`, `mq_stall_recover`, `pr_stall_recover`, `adopt_bot_authors`, `structured_holds`, `--infra-rerun`, `--max-transient-reruns`, capacity preemption and coalescing | presets only | forces to shadow, report, dry-run or off |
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
the mode would set, what a host clamp forces (`clamp`: the value for group C,
`never` for A and D, `runs` for B), the effective value, its source
(`baseline`, `mode`, `explicit`, `host`, `clamp`) and why. It also shows the
clamp in force, its findings and the clamp files on this host now.

It reads `<state>/autonomy/<owner>__<repo>.status.json`, which the steward's
`--apply` pass writes for each repository it observed, so it makes no GitHub
read. Without `--repo` it lists every repository in the steward's fleet list
and every repository with a snapshot. `--config-file` resolves a local copy of
a base config instead (steward flags are then unknown), for checking a change
before it merges.

## The off switch: `shipyard autonomy off`

```
shipyard autonomy off --repo danielraffel/Shipyard --reason "travel: saw a bad merge"
shipyard autonomy off --all --reason "travel"
shipyard autonomy resume --repo danielraffel/Shipyard --reason "back"
shipyard autonomy resume --all --yes --reason "back"
```

`off` writes `<state>/autonomy/<owner>__<repo>.clamp.json` on the steward host
(temp file and rename), then appends a row to `<state>/autonomy/switch.jsonl`.
It makes no GitHub read and needs no CI or merge path. It runs only on the
steward host, the one `[merge_queue] mutation_machine` names: on any other
host `off` and `resume` exit 1, write nothing and name the steward host,
because the steward reads clamps only from its own state directory. It prints what changes for each repository, from the last steward
snapshot, for example `flake_requeue apply -> shadow (explicit)`.

`--all` clamps every repository in the steward's fleet list and also writes
the fleet clamp `_all.clamp.json`, which every repository reads, so a
repository added later starts clamped.

Under a clamp, from the start of each repository's next steward pass:

- every group C act is forced to shadow, report, dry-run or off, even where
  the base config sets it explicitly. Examples: `flake_requeue = "apply"`
  reads as `shadow`, `queue.environment_requeue` as off, `--infra-rerun
  enforce` as `shadow`, and `--max-transient-reruns` as 0. The
  `--arm-unqueued` backstop does not re-arm a head the queue ejected, since
  that is the same environment re-enqueue;
- the mode's presets are dropped (the effective mode is `off`);
- groups A, B and D are untouched. The unapproved-admission sweep, the
  stale-arm disarm, the reviewer, `merge_group_hold`, `red_everywhere` and
  the admission guards keep refusing. Landing keeps merging approved green
  heads, and signals keep reporting;
- nothing in flight is undone. A re-run already started keeps running, and a
  read that settles an intent with an unknown outcome (a wedge cancel
  receipt, an uncertain mutation) still runs.

The steward re-reads the clamp right before each dwell act and each removal,
cancel and re-enqueue it writes (the run cancels, the same-head and flake
re-enqueues, the backstop's re-arm, the doomed-group dequeue, and the
base-health pause, reorder and orphan cancel), so a clamp written while a pass
is running stops them for the rest of that pass. The infra and transient
re-runs keep the pass-start read.

The clamp is read only by the steward's act paths: each tick pass, and the
ready-on-event admission, whose enqueue path can reach the same-head
re-enqueue. The unapproved-admission sweep, `MergeQueueMutationGuard` and its
`merge_queue/HOLD`, and the fleet list never read it.

### What keeps it lower-only

- The steward binds each clamp it sees to the highest base `[autonomy] epoch`
  it has read, and remembers it in its ledger (`autonomy_clamps`). A pass
  that read no epoch (no base config, which a misrouted read can also look
  like, or a malformed `[autonomy]` table) keeps the clamp in force but binds
  and lifts nothing. Deleting the file does not
  lift it: the clamp stays in force and status shows
  `autonomy_clamp_missing`. An `off` row in `switch.jsonl` whose file was
  deleted before the steward read it binds the same way.
- A clamp is lifted by `shipyard autonomy resume` (manual clamps only), or by
  a higher `epoch` on the base branch, which takes a reviewed pull request.
  `resume` logs a row for every manual clamp in the scope that has none yet
  (a second `off` replaced the file, but its first `off` is still lifted),
  then removes the file. It restores what the base config holds, never more.
  `clear` is an alias. `resume --repo` says so when the fleet clamp still
  holds the repository.
- `off` and `resume` never overlap. Each holds an exclusive lock on
  `<state>/autonomy/switch.lock` from its first read to its last write, so an
  `off` issued while a `resume` runs waits for it, and its clamp stays in
  force. Either waits up to 30 seconds, then exits with an error before it
  writes a clamp or a row. The steward pass only reads these files and never takes the lock.
- A clamp written by a stop rule (`origin = "stop_rule"`) is lifted only by a
  higher epoch.
- A clamp file that does not parse, or names a level or origin this build
  does not know, means off. So does an unreadable `switch.jsonl`.
- A crash in the middle of a log append leaves a torn last line. It is
  skipped when read and dropped by the next append.
- The record of an off lives on the steward host only, so an agent that
  edits the clamp file, the log and the steward ledger together can undo it
  without a trace. An off-host copy (a comment on a tracking issue) comes
  with the audit view.
- `halt` is reserved in the schema (`level = "halt"` orders above `off`).
  Until its own change lands it acts as `off`, and landing keeps running.

### The phone fallback: the `autonomy:off` label

For a repository whose base mode is not `off`, the steward reads
`issues?labels=autonomy:off&state=open&per_page=1` once per pass. An open
issue with the label clamps the repository to off for that pass, and so does
a failed read. The label is never remembered, and it never halts. A
repository whose base mode is `off` makes no such read, so the label does
not reach its explicit keys. Use `shipyard autonomy off` on the host for
those.

### What a clamp does not reach

These are not steward knobs, and `off` leaves them running. `status` lists
them as outside the steward:

- Shipyard's release workflows: version-at-land, auto-release, release-heal
  and the cadence check;
- the tartci host agents: self-update, the tart pin, tool freshness, the
  queue tick and the superseded-group reaper;
- the recovery worker (its own command, disabled on m3), the tartci carrier
  scheduler, `queue.boot_requeue`, and the fleet deploy in the m3 tick;
- operator commands such as `shipyard rescue` and `cloud retarget --apply`.
