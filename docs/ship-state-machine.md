# Ship state machine (audit — Phase A)

This document is the [#101](https://github.com/danielraffel/Shipyard/issues/101)
Phase A deliverable: a hand-written map of every state, every transition,
and every external dependency in the `shipyard ship` / `shipyard watch` /
`shipyard auto-merge` flow, written by reading the code end-to-end and
reviewed by a second pass (Codex via RepoPrompt MCP) that cross-checked
each claim against the Shipyard implementation at exact line numbers.

Keep this doc in step with `src/ship_state.rs`, `src/ship.rs`,
`src/app/ship_state_cmd.rs`, `src/app/ship_cmd.rs`,
`src/app/watch_cmd.rs`, `src/app/auto_merge_cmd.rs`, and
`src/app/cloud_cmd.rs`.

## External durable work items

ShipState also persists externally initiated work items under the same durable
state root (`work-items/`). A work item is identified by its canonical
repository, pull request, work kind, and release identity. Registration is
idempotent and records the protocol/capability version and durable intent
before an agent claims it. Claims advance a fencing epoch; checkpoints include
the owner and epoch, so a stale session cannot write after another host has
reclaimed the item. Checkpoints contain resumable context and remain usable
after the original process, session, or host disappears. This is a persistence
and fencing primitive, not autonomous takeover: cross-host reconciliation and
privileged recovery remain default-off until shared fencing and failure
injection evidence land.

Work-item reads fail closed on corrupt or unsupported records. Registration
compares the idempotency key, claims and checkpoints require an expected
`state_version` and matching capability, and an expired owner cannot checkpoint
until a fenced reclaim occurs. These checks protect intent from silent
replacement and lost acknowledgements; they still do not authenticate a host
or session by themselves.

**Phase B** (transition tests, see below) and **Phase C** (pre-merge
doc-sync hook, dedicated CI lane) land in follow-up PRs.

## Queue request schema boundary

The queue request reader accepts schema versions 1 through 4 and refuses any
other version, including a newer one, with an unsupported-schema error before
the record becomes a `QueuedExecutionEnvelope`. A refused record fails the
whole scan closed. Shipyard has no writer, outcome schema, state transition,
recovery record, dispatcher, or executor path for any schema above 4.

## Vocabulary note: the state labels are derived

The labels in the diagram below (`STATE_FRESH`, `STATE_IN_FLIGHT`,
`STATE_VERDICT_PASS`, etc.) are **not persisted**. `ShipState.to_dict()`
does not carry a state enum. Every label is a predicate over the tuple
`(evidence_snapshot, dispatched_runs, state file present?, archive file
present?)`. The names exist so Phase B tests can reference edges
unambiguously — they are test vocabulary, not runtime observables.

## The core persisted object: `ShipState`

`ShipState` lives at
`<state_dir>/ship/scoped/<repository-key>/<pr>.json` during the active ship.
The repository key is a filesystem-safe encoding of the canonical owner/name.
Older `<state_dir>/ship/<pr>.json` records are compatibility mirrors that a
scoped operation migrates without allowing one repository to claim another
repository's matching PR number. When two repositories share a PR number, a
durable `<pr>.scoped-collision` fence makes newer binaries ignore any legacy
mirror recreated by an older process until the number is unambiguous again.
The active file is archived to
`<state_dir>/ship/archive/<repository-key>/<pr>-<utc>.json` on one of:

- `shipyard ship` success (`merge_pr` returned a merged PR)
- `shipyard auto-merge` success (same)
- `shipyard ship-state discard <pr>` (manual tombstone — works on any
  active state, not only MERGED)

Failed verdicts (`STATE_VERDICT_FAIL`), refused merges, and merge
attempts that hit a GhError all leave the active file in place for
inspection. `shipyard cleanup --ship-state` ages these out (see T12).

### Review size check before PR creation

After pushing a branch for a new PR, `shipyard pr` reads GitHub Compare for
the pushed head and target base. If `--refuse-oversize` is set and the
reported line or file count exceeds the reviewer limit, the command exits
2 before creating the PR or saving its ship state. It also exits 2 when the
Compare response is unavailable or lacks counts, since the limits are then
unverified. With the default warning,
PR creation and validation continue.

Before target preparation, validation, or claim fencing, `shipyard ship` runs
the same local counted-line implementation used by `shipyard pr-size` and the
pre-push hook. A head above the configured refusal threshold exits 2 with
`needs-split` and spends no gate run. Existing PRs use their authenticated base,
including implicit reuse; new PRs use the requested base. Missing refs are fetched,
and unavailable comparisons or identity drift refuse as `unverified-size` before
preparation. Supported base creation measures `origin/main` and verifies the
created branch before pushing. All policy, proof and count reads use captured commits.
JSON line refusals include `changed_lines` and `refusal_threshold`, even when both
limits trip. File-only refusals include `changed_lines`, `changed_files` and
`file_limit`, with the same `needs-split` status and exit 2.

### Deferred validation

When `shipyard pr --skip-target` removes every selected target, it verifies
the open PR's repository, branch, base, and head, then saves the skipped
targets and reasons under the scoped PR lock. The state has no queue owner,
dispatched runs, evidence, or validation policy yet. Repeat runs reuse the
same PR and deferred record. A state already tracking validation takes
precedence over a later all-skips invocation.

Deferred state is visible through `ship-state show`. `watch` reports
`validation-deferred` and exits 3, and the orphan sweep excludes the state
from in-flight work. To dispatch validation, run the printed
`shipyard ship --pr <n> --no-arm` from the matching checkout. When a worker
begins validation, it binds the selected policy and clears the deferred
marker under the scoped lock.

### Durable saves

Every ship-state save, including the legacy `<pr>.json` mirror, goes through
`src/durable_file.rs`: the temporary file is synced before it is renamed over
the state file, and the directory is synced after. A rename alone is atomic
but not durable, so a host that loses power or reboots right after a save
could read back an empty or old state file and drop the PR's episode. Queue
requests, execution receipts and queue-hold records use the same helper.

Cleanup of aged active ship state is compare-and-delete: after the cleanup
scan identifies a closed, stale `(repo, PR)` record, it reacquires that
record's scoped lock and compares the complete state to the scanned snapshot.
If a worker updated the record while the scan was in progress, the comparison
fails and the newer evidence remains in place.

### Writer-domain audit boundary

The per-PR `ShipStatePrLock` remains the semantic concurrency boundary for
ship-state transitions. When the store lives beneath a Sandbox-audited real
home, directory creation, atomic saves, archive/delete operations, legacy
mirror reconciliation, and coordination-lock-file creation additionally join
the machine-wide writer domain. That lease is bounded and mutation-scoped.
State-file mutations acquire it after any required per-PR lock is held,
immediately before the filesystem mutation, and release it when that mutation
completes. Directory and coordination-lock-file creation use a short creation
guard, which is dropped before waiting on the coordination lock; this avoids a
writer-domain/application-lock inversion. Read-only operations on an
initialized store do not join the writer domain; first-use directory creation
is itself a mutation and is fenced. This audit boundary changes neither the
persisted schema nor any state transition; it allows an idle daemon to coexist
with an exclusive Sandbox snapshot-to-contamination audit while preventing a
real ship-state write from overlapping that audit.

`ShipState` carries:

| Field               | Purpose                                                                             |
|---------------------|-------------------------------------------------------------------------------------|
| `pr`                | GitHub PR number — unique only within `repo`; `(repo, pr)` is the durable identity. |
| `repo`              | Owner/name (`danielraffel/pulp`) captured at dispatch and used for scoped persistence, lookup, cleanup, and GitHub routing. |
| `branch`            | PR head branch.                                                                     |
| `base_branch`       | Merge target.                                                                       |
| `head_sha`          | PR head SHA at dispatch. Drift vs this value refuses resume.                        |
| `policy_signature`  | SHA-256[:16] of (required_platforms, target_names, mode) at dispatch. Drift refuses resume. |
| `dispatched_runs`   | List of `DispatchedRun`. Upsert key is `(target, run_id)`, not just `target` — a single target can hold multiple rows if a new run id was issued (e.g. from a peer dispatch under the same state). Phase B should either add deduplication logic or document the multi-row invariant. |
| `deferred_targets`  | Map of target names to skip reasons while an opened PR waits for explicit validation dispatch. Older records default to an empty map. |
| `evidence_snapshot` | `{target: "pass" | "fail"}` written by `_update_ship_state_from_job` (cli.py:4576). No other values are ever written by the normal path — `"pending"` is accepted by `_ship_terminal_verdict` but never produced. |
| `attempt`           | Monotonic attempt counter bumped on `--no-resume`; the value is carried into the replacement state so old attempts do not reattach. |
| `reviewer_claim_epoch` | Monotonic fence for reviewer ownership claims. It advances on claim and revocation, and also when an attempt is replaced, so a late verdict cannot reuse an older claim epoch. Defaults to `0` for legacy state. The fence is effectively per host and per reviewer name: `shipyard reviewer-claim validate` compares this state's epoch with itself, the client guard keys on `SHIPYARD_AGENT_ID`, and a fresh ship-state resets the epoch to `0`, so claims on different hosts do not fence each other. |
| `active_reviewer_claim` | Optional exact-head `ReviewerClaim` (`head_sha`, `epoch`, `reviewer`, `claimed_at`, `deadline_at`). An unexpired claim remains exclusive; an expired claim may be reclaimed with a new epoch. `ReviewerClaim::receipt_id(repo, pr)` deterministically identifies the external handoff so a restarted dispatcher reconciles an existing check run instead of creating a duplicate. Verdict acceptance requires the current head, matching epoch and reviewer, and an unexpired deadline. Defaults to absent for legacy state. |
| `pr_url`, `pr_title`, `commit_subject` | Human context. Refreshed by the `ship` resume path (cli.py:2679) on each invocation; NOT refreshed by add-lane's `save` (cli.py:2359) or by `_update_ship_state_from_job`. Test coverage: `ship-state show` after a force-push + `shipyard ship` resume should see updated fields; after a `cloud add-lane` against the same state, should not. |
| `created_at`        | Attempt-scoped: stable for the life of an attempt.                                  |
| `updated_at`        | Last `touch()` — bumped after every mutation helper.                                |
| `schema_version`    | `SCHEMA_VERSION` (currently 2). v1 files remain readable for non-claim state; claim checks require v2 and a consistent epoch. `from_dict` defaults to `SCHEMA_VERSION` when reading files that omit it. |

`DispatchedRun` is the per-dispatch record (not strictly per-target — see
`dispatched_runs` note above):

| Field                | Purpose                                                                            |
|----------------------|------------------------------------------------------------------------------------|
| `target`             | Lane name (`macos`, `ubuntu`, …) — matches `[targets.<name>]` in `.shipyard/config.toml`. |
| `provider`           | Dispatch channel or backend label: `namespace`, `github-hosted`, `ssh`, `ssh-windows`, `local`, `host_pool`, etc. |
| `run_id`             | GH Actions run ID for cloud, Shipyard job id for local/SSH/host-pool work, or `pending-<target>` when `cloud add-lane` couldn't discover the real run id. **No code backfills this sentinel today** — `watch` is read-only with respect to ship state (cli.py:3497). |
| `status`             | Last observed lifecycle string. `cloud add-lane` records `queued`; the Rust ship worker mirrors terminal target results as `completed` or `failed`. `reused` is **not** a valid `DispatchedRun.status` — cross-PR evidence reuse synthesizes a `TargetStatus.PASS` with `backend="reused"` (cli.py:4510) and persists it as `status="completed"` (cli.py:4586). |
| `attempt`            | `ShipState.attempt` at dispatch time. Survives resume and increments for each `--no-resume` replacement so old attempts do not reattach. |
| `last_heartbeat_at`  | Additive liveness signal (default `None`) — written by the poller via `_update_ship_state_from_job`, used by `watch` to mark `stale` runs. |
| `phase`              | Additive validation-phase tag (setup/configure/build/test, default `None`), same source as `last_heartbeat_at`. |
| `required`           | Lane policy **at dispatch time**, snapshotted in `DispatchedRun.required` by add-lane (cli.py:2357) and by `_update_ship_state_from_job` (cli.py:4593). `from_dict` defaults to `True` for legacy files written before #87. `_ship_terminal_verdict` reads this persisted value (cli.py:3809) to decide which failures tolerate. |

### Warm-pool member attribution

When a successful host-pool run is retained for warm reuse, the pool entry
records the selected member from the dispatch result's structural
`host_pool_member_id` field. The backend display label may carry `-failover` or
`-exhausted` suffixes and is not parsed for attribution. The optional
`member_id` is preserved for older entries and is reported by
`shipyard targets warm status --json` when known; it does not alter warm-pool
eligibility or routing.

## State diagram (textual)

```
                          ┌─────────────────────────────────────────┐
                          │   No state file exists for this PR      │
                          └───────────────────┬─────────────────────┘
                                              │
                                              ▼  shipyard ship (first run — state saved BEFORE preflight)
                                   ┌──────────────────────┐
                                   │   STATE_FRESH        │
                                   │   evidence_snapshot  │
                                   │   is empty; may have │
                                   │   zero or more       │
                                   │   DispatchedRuns     │
                                   │   if add-lane hit    │
                                   │   this PR before     │
                                   │   ship completed     │
                                   └───────────┬──────────┘
                                               │  _execute_job ends;
                                               │  _update_ship_state_from_job writes
                                               │  one evidence row per terminal target
                                               │  IN A SINGLE save (not per-target)
                                               ▼
                                   ┌──────────────────────┐
                                   │   STATE_IN_FLIGHT    │◀────┐
                                   │   some evidence      │     │ cloud add-lane
                                   │   rows written       │─────┘   (appends DispatchedRun)
                                   │   but not a full     │
                                   │   verdict            │         cloud retarget
                                   │                      │         (dispatches, does NOT
                                   │                      │◀─────── write ShipState — see T9)
                                   └───────────┬──────────┘
                                               │
                       ┌───────────────────────┼───────────────────────┐
                       │                       │                       │
                       ▼                       ▼                       ▼
              ┌────────────────┐      ┌────────────────┐      ┌────────────────┐
              │ STATE_VERDICT  │      │ STATE_VERDICT  │      │ STATE_STALE    │
              │ _PASS          │      │ _FAIL          │      │ (session died; │
              │                │      │                │      │  --no-resume   │
              │ every required │      │ any required   │      │  or drift      │
              │ target has     │      │ target has     │      │  refuses       │
              │ "pass" in      │      │ "fail" in      │      │  resume)       │
              │ evidence AND   │      │ evidence       │      └──────┬─────────┘
              │ every present  │      │                │             │
              │ value is       │      │                │             │ archive_and_replace
              │ terminal       │      │                │             │ (replacement carries
              │                │      │                │             │  the incremented
              │ ⚠ see Bug B1:  │      │                │             │  attempt counter;
              │  partial       │      │                │             │  state is persisted)
              │  be false-PASS │      │                │             ▼
              └──────┬─────────┘      └──────┬─────────┘      ┌────────────────┐
                     │                       │                 │ STATE_FRESH    │
          ship       │                       │                 │  (attempt=1)   │
          end-of-    │                       │                 └────────────────┘
          flow or    │                       │
          auto-merge │                       │
                     │                       │
                     ▼                       ▼
              ┌────────────────┐      ┌────────────────┐
              │ STATE_MERGE    │      │ STATE_MERGE_   │
              │  _ATTEMPTING   │      │  REFUSED       │
              │ (no local try/ │      │ (auto-merge    │
              │  catch in      │      │  only; active  │
              │  `ship`; auto- │      │  state file is │
              │  merge catches │      │  retained for  │
              │  GhError)      │      │  inspection)   │
              └──────┬─────────┘      └──────┬─────────┘
                     │                       │
          ┌──────────┴──────────┐             │
          ▼                     ▼             │
  ┌────────────────┐  ┌────────────────┐      │
  │ STATE_MERGED   │  │ STATE_MERGE_   │      │
  │                │  │  FAILED        │      │
  │ merge_pr ok,   │  │ ship: exits 1  │      │
  │ archive call   │  │  on GhError,   │      │
  │ then follows   │  │  no archive;   │      │
  │                │  │ auto-merge:    │      │
  │                │  │  same, also    │      │
  │                │  │  no _pr_is_    │      │
  │                │  │  merged probe  │      │
  │                │  │  (that only    │      │
  │                │  │  fires when    │      │
  │                │  │  the state     │      │
  │                │  │  file is       │      │
  │                │  │  absent)       │      │
  └──────┬─────────┘  └──────┬─────────┘      │
         │                   │                │
         │ archive()         │ (no archive —  │ (no archive —
         │                   │  state lives   │  final verdict
         ▼                   │  for retry)    │  retained)
  ┌────────────────┐         ▼                ▼
  │ STATE_ARCHIVED │  [stays STATE_    [stays STATE_
  └────────────────┘   VERDICT_PASS     VERDICT_FAIL]
                       until archive
                       succeeds on
                       next attempt]
```

## A pull request whose head was never checked is fenced, not left open

`shipyard pr` checks a branch for carried commits, pushes it, creates the pull
request, and checks the created head again. If the branch moved in between, the
created head was never checked. Shipyard then tries to close the pull request
up to three times. If every close fails it rereads the pull request, and a
pull request that is no longer open counts as closed. A pull request that is
still open is converted to a draft, and the command fails naming the pull
request URL, so a person can close it by hand. A pull request in that state is
never left open and ready for review.

The carried-commit check runs only when the pull request is about to be
created, and only on a configured base that requires head approval; the
steward skips the same gate on any other base. There it refuses a branch that
carries an open pull request's held or unapproved commits. It also refuses one
that carries an approved open pull request's commits unless the author passes
`--stacked-on <n>` or `--not-stacked`: opened unstacked, such a branch would
hold its parent at admission until it was approved too. It offers
`--stacked-on <n> --base <head branch>` only when the steward could prove that
stack: the parent is open, not a draft, in this repository, and its head is in
the branch's history. Otherwise it names why, and the branch drops those
commits or passes `--not-stacked`.

## Preflight refusals happen before any state is written

`ship --pr` runs `run_ship_preflight` before durable ship state mutates, so a
preflight refusal leaves **no** `ShipState` behind: there is nothing to
reconcile, nothing to orphan, and re-running the command after the cause is
fixed starts from a clean sheet rather than resuming a half-written record.

Five refusals, each with its own exit code so the remedy is unambiguous:

| exit | error | what is wrong |
|---|---|---|
| 1 | `RootMismatch` | the command is running in a different checkout than the one the config owns |
| 3 | `BackendUnreachable` | a validation target did not answer its probe |
| 4 | `HostUnhealthy` | the opt-in host-health gate hard-stopped a saturated self-hosted host |
| 5 | `FleetEpochDrift` | this host never applied the declared fleet manifest |
| 7 | `LaneUnserved` | a **required status context** cannot be scheduled onto any runner that exists |

Exit 7 is the odd one out, and worth stating plainly in a document about ship
state: **nothing about this host is wrong.** The submission would be accepted,
a run would be created, and its first job would queue forever on a label no
runner carries. The resulting `ShipState` would be entirely well-formed — the
right SHA, one attempt, not orphaned — while the pull request could never
merge. That combination held for about six hours on 2026-09-13 and is precisely
what the state machine cannot represent, because the failure is outside it.

The gate never dispatches, cancels, or retries in response. See
`skills/shipyard/SKILL.md` for the classifier and `src/landability/` for the
implementation.

## Opt-in targets: a ship that validates nothing locally writes no state

A target with `default = false` is left out of the ship's target set unless
`--target <name>` or the active profile names it (see `docs/targets.md`). When
that leaves the set empty, `ship` still pushes, resolves or opens the pull
request and arms native auto-merge, then returns exit 0 with
`validation: "delegated"` and `verdict_owner: "required-checks"`. It queues no
job and writes **no** `ShipState`.

That remains deliberate for ordinary `ShipState`: a state with no dispatched
runs and no evidence has no terminal verdict (`ship_terminal_verdict` returns
`None`), so `watch` would report it in flight forever and the resume sweep
would eventually classify it as an orphan and mark it abandoned, which reads
as a failure that never happened. The delegated path therefore writes a
separate exact-head witness under `delegated-validation/` before arming native
auto-merge. The witness is not validation evidence and cannot authorize a
receipt; it only lets a post-merge observer bind a later GitHub confirmation to
the exact repository, PR, head, base, and arm time; an approval identity is
optional in the witness and a future consumer must refuse when it is absent.
If that witness cannot be written, Shipyard refuses to arm. Emptying a non-empty
default set with `--skip-target` is still refused (exit 2) before any state is
written, as it always was.

`ship-state list` and `ship-state show` name each opt-in target
(`mac: opt-in, not run (GitHub required checks decide)`), so a PR with no
record reads as delegated rather than as a lane that never started.

## The "what happens next" block is output only

`shipyard pr` derives a "what happens next" block (`pr_next_steps::NextSteps`)
from the same repository facts the merge steward reads (merge queue,
`allow_auto_merge`, required contexts, approval context) and hands it to
`ship_command` through `ShipCommandArgs.next_steps`. `src/app/ship_cmd.rs`
prints it on every output path a pull request can leave through: the queued
job, the required-checks delegation, and the final human or `--json` render
(JSON carries it as `next_steps`, `null` for plain `shipyard ship`). It is
rendering only. It is not persisted in `ShipState`, adds no state or
transition, and never changes what `ship` does; when the settings cannot be
read it claims no admission path rather than guessing one.

`shipyard pr` also guards the pull request's base before any PR is created. A
non-default base requires `--stacked-on <n>`, naming an open parent whose head
branch is that base; the retired `--stacked` flag is insufficient. Configured
integration bases may proceed unstacked. The command labels an accepted stack
as `stacked:<n>` so fleet-pass can verify its parent when deciding whether to
list it for retargeting.

## Arming auto-merge is outside the state machine

Once `resolve_pr_context` has a pull-request number — for `shipyard pr`, a bare
`shipyard ship`, and `shipyard ship --pr <n>` alike — `ship` arms GitHub-native
auto-merge on it. This deliberately sits **outside** every state in this
document:

* It writes no `ShipState` and reads none. It happens before any durable ship
  state exists on the create path, and it is skipped entirely by `--no-arm`.
* It cannot fail a ship. Every outcome, including a refusal, is one reported
  line; the ship proceeds to submission either way.
* It is idempotent, so a resumed or re-run ship re-issues nothing: an
  already-armed or already-queued pull request is left alone.
* On a host that turns it on (`SHIPYARD_REVIEW_BEFORE_ARM=1`, or a
  `review-before-arm` file in the guards directory), `Generous-Corp/pulp`,
  `Generous-Corp/vellum`, `danielraffel/fleet-handbook`, `danielraffel/tartci`,
  `danielraffel/Shipyard`, `danielraffel/cmux-capacity-watchdog`, `danielraffel/fleet-ssh` and `danielraffel/spectr` require an approval when their base does not set the key. With no identity
  listed, a verdict counts from the fleet App or an `OWNER`, `MEMBER` or
  `COLLABORATOR`, never from the PR's distinguishable author. A merge-only
  update carries the approval only when every file the PR changes keeps its
  approved blob and mode, the base changed none of them and no binary changed, and the
  classic merge is gated like an arm (see `docs/ghapp-guards.md`, Review
  before arm or merge).
* A repository that sets `[auto_merge] arm_requires_head_approval = true` on
  its base branch arms only a head carrying an approval of that exact head,
  from an identity listed in `[auto_merge] reviewer_identities` (the older
  spelling `reviewer_logins` is still read). The listed identity may be a bot,
  such as the `shipyard-review[bot]` review App; it may not be the PR's author
  or the fleet author App `shipyard-local[bot]`, and listing that App is
  refused when the policy is read. An approval is an `APPROVED` review whose
  `commit_id` is the head, or a comment whose last non-empty line is
  `verdict: APPROVE head:<sha>` or `reviewed:<sha>` (a full 40- or 64-hex commit ID) naming the head and
  posted after the head commit. Only verdicts naming the current head count,
  and the latest of them decides: `verdict: HOLD head:<sha>` or a
  `CHANGES_REQUESTED` review on the head blocks an earlier approval, while a
  HOLD naming another head, a quoted (`>`) line, a line above the last, and
  prose that merely mentions "hold" never gate (the enqueue receipt records
  the first as `stale_hold` and prose as `unstructured_hold_mention`). The
  steward's enqueue records the approving comment id and the
  `performed_via_github_app` id in its intent and receipt. A head the queue
  removed twice needs an approval newer than its last removal.
  Removals are counted from the pull request's last 100 timeline events (the
  merge-queue query's `timelineItems(last:100)` window), so on a head with more
  than 100 later events older removals fall outside it and the count can be
  low. That errs lenient: an approval is still required either way, only the
  newer-than-the-last-removal requirement can be missed.
  The same check guards T5's validated arm and the steward's `--arm-unqueued`
  backstop. `--arm` arms past it and names who did.
* A check the base lists in `[queue] tiered_required_checks` must prove its
  full lane before the head is armed, here, at T5's validated arm and classic
  merge, and in every steward path: its latest run on the head must have
  completed and carry a `shipyard-test-tier/<check>` record that is not
  `deferred` and that tested this pull request's merge at the current head
  (never the bare branch or a stale merge), and its job's token may not have
  held `checks: write` (see `docs/ghapp-guards.md`, A tiered required check
  must prove its full lane). Arm-on-open usually runs before that check completes, so
  on such a repository it reports the refusal and the `--arm-unqueued`
  backstop arms the head later. At T5 the refusal fails the merge phase the
  same way an unapproved head does. Nothing overrides it.

* The validated head-approval reads used by `shipyard auto-merge` attach the
  same bounded repository-activity evidence used by the queue-state reader
  before evaluating ejection history. This keeps the approval verdict and the
  later arm decision on one view of an unattributable merge-queue removal. The
  activity request is made only for an open PR when such evidence is needed;
  failures, malformed rows, fork heads, and incomplete pages remain charged
  fail-closed. The approval path therefore cannot silently clear the
  `EJECTION_CAP` that the normal queue-state path would retain.

The reason it exists is a gap this state machine cannot close by itself. T5
(merge on PASS) is the only thing that enqueues a validated head, so a ship that
never reaches T5 — orphaned, abandoned, or killed before its merge phase —
leaves a pull request that is green, unqueued, and unarmed, with nothing on
GitHub's side left to move it. A `ShipState` can be well-formed and terminal in
every respect while that is true, which makes it the same shape of failure as
exit 7 above: outside the machine, therefore invisible to it.

Native auto-merge is server-owned, so arming it early survives the process
dying. It grants GitHub no authority the repository's branch protection does not
already hold: GitHub re-checks required checks itself and refuses drafts itself.
Note the converse, which *is* a behaviour change — once armed, GitHub may merge
as soon as the **required** contexts are green, which can precede the completion
of a broader Shipyard target set.

A pull request the queue ejected on its current head is normally left unarmed.
The one exception is a repository that opted in with
`[queue.environment_requeue] enabled = true`: when the head's first
`failed_checks` ejection is proven a network failure
(`src/environment_requeue.rs`), arm-on-open arms that same head once and says so
(`... without a new head: its one environment re-enqueue`). The `ghapp`
queue-arm guard re-reads the same evidence before the mutation lands. The
periodic steward backstop does not take this path.

Policy and refusals live in `src/auto_arm.rs`; the ship-side transport is
`src/app/ship_cmd/auto_arm.rs`; the periodic counterpart for pull requests that
slipped through anyway is `shipyard runner steward --arm-unqueued`.

## Entry points and which states they read/write

| CLI command                 | Reads                                               | Writes                                                  |
|-----------------------------|-----------------------------------------------------|---------------------------------------------------------|
| `shipyard ship --pr <n>` explicit recovery | Authenticated live PR repository, head branch, and full head SHA; canonical GitHub origin plus the current local branch and full `HEAD` | None until all checkout facts match. A wrong repository, fork origin, branch, detached checkout, abbreviated/different SHA, or unreadable fact rejects before queue, ship-state, evidence, or dispatch mutation. |
| `shipyard pr` prospective changed-surface push | Trusted machine-global `changed_surface_execution`; protected-base selector policy; clean local head/tree; configured repository-relative `core.hooksPath/pre-push` | Before PR discovery, prepares a private nonce-bound prospective receipt only for one non-delete branch update. The hook must be a protected-base-tracked regular file with the platform-valid Git tree mode (executable on POSIX) and byte-identical content before and after the supervised push. Shipyard marks push success in the parent process, then verifies the hook result against the exact head, tree, changed paths, selected tests, and hook digest. No `ShipState` pass evidence is written: missing or drifting identity merely declines the optimization so ordinary full validation remains authoritative. |
| `shipyard ship` schema-v3 selected execution | Protected-base build/test policy plus trusted machine-global activation | Replaces `build` and `test` atomically. `--resume-from test` first authenticates every eligible target read-only, then hard-refuses any schema-v3 transaction before activation persistence or substitution because it could skip producer builds and test stale warm artifacts. If all plans are schema v2 or ineligible, Shipyard preserves the original stages, performs no second observation or activation, and resumes the ordinary test stage. Restart schema v3 from `build` or start fresh. A missing canonical build stage follows the full-preserving fallback. |
| `shipyard ship` stale-base shadow comparison | Exact PR head SHA; old and live protected bases; complete base delta; conflict-free synthesized integration commit/tree; trusted machine-global `shadow_compare` policy | Keeps stale base as the authoritative full-suite disposition. A bounded shadow assessment may materialize a content-addressed integration checkout and run selected-versus-full there. Activation, result, checkout custody, cleanup intent, and restart recovery remain exact-identity fenced. Any ambiguity preserves ordinary full validation; the shadow receipt is always blocked from merge authority and cannot mutate the PR, queue, or runner. |
| `shipyard pr` metadata-only authority | Trusted machine-global `[metadata_authority]` repository policy; exact protected base/head/tree/merge base and complete changed-path closure; configured hosted checks terminal green at the exact head | Replaces native targets with an immutable metadata receipt, so the scheduler allocates no local worker, VM, configure, build, or test capacity. The daemon reloads trusted policy and rechecks the local head/tree plus live GitHub head/check state before accepting the zero-target job. Unknown paths, incomplete observations, stale or duplicate checks, SHA drift, malformed policy, or missing provenance preserve ordinary full validation at submission or refuse stale execution. Tracked project and checkout-local config cannot activate or widen this authority. |
| `shipyard pr` with provenance and/or steward handoff | Project `[pr.provenance]` argv plus the submitting process environment; protected `origin/<base>:.shipyard/config.toml`, or explicit `--workstream-id` / `--context-url` | After the exact PR and head are resolved, runs the configured provenance hook before any durable receipt or validation dispatch. The pushing session is registered as the pull request's owner before the hook runs. A required hook failure exits with no steward status/label or queued validation. On success, the handoff first persists private crash-consistent intent, writes `shipyard/steward-handoff`, revalidates the open PR and exact head, adds `shipyard:managed`, and advances the private receipt to ready/managed. Public status exposes only an opaque route id. Replay is idempotent. Explicit `shipyard ship --pr` recovery does not rerun submitter provenance. |
| `shipyard ship` (fresh)     | `ShipStateStore.get_scoped(repo, pr)` (auto-resume decision; returns None) | Saves fresh state BEFORE preflight (cli.py:2675). Calls `_update_ship_state_from_job` once after `_execute_job` ends. `archive_scoped(repo, pr)` on MERGED. |
| `shipyard ship --no-resume` | Same                                                | `ShipStateStore.archive_and_replace(state)` archives the prior attempt and returns a replacement carrying the incremented attempt counter; the CLI persists that replacement. |
| `shipyard ship --resume`    | Refuses on SHA/policy drift via `_detect_ship_state_drift` | Refreshes `pr_url` / `pr_title` / `commit_subject` on the existing state and saves (cli.py:2679–2689). |
| `shipyard cloud add-lane`   | `ShipStateStore.get_scoped(repo, pr)`; verdict check; idempotent `has_target` | `append_run` + `save`. Does NOT refresh human-context fields. |
| `shipyard cloud retarget`   | None (the command operates on the live GH Actions run; it does not load `ShipState` at all) | **None** — cancels old job, dispatches new workflow; never writes `ShipState`. See T9 + Bug B3. |
| `shipyard watch`            | `ShipStateStore.get_scoped(repo, pr)` loop          | Never mutates; signature-based change detection emits NDJSON. |
| `shipyard auto-merge`       | `ShipStateStore.get_scoped(repo, pr)` + `gh pr view` fallback when state is absent | `archive_scoped(repo, pr)` on success; no writes on failure. `_pr_is_merged` only runs on the no-state branch. |
| `shipyard ship-state list`  | `list_active()` across all repository namespaces; human output includes `repo` beside each PR | None |
| `shipyard ship-state show`  | `get_scoped(checkout_repo, pr)`; unscoped fallback only when the PR number is unambiguous | None |
| `shipyard ship-state discard` | `get_scoped(--repo, pr)`, or the only record with that PR number; refuses when several repositories share it (accepts any state, not only MERGED) | `archive_scoped(repo, pr)` (manual tombstone) |
| `shipyard ship-state prune` | `list_active()`, then each record's PR lifecycle from GitHub, retried under the repository's current name when it was renamed | With `--apply`, `archive_scoped(repo, pr)` for MERGED or CLOSED only; open or unreadable records are kept, and an unreadable row carries the rename check's failure reason |
| `shipyard cleanup --ship-state` | `prune(active_days=14, archive_days=30, closed_prs=...)` | Queries each active state's recorded repository and compare-and-deletes aged-out active state only for the matching closed `(repo, PR)` while holding that record's scoped lock; a changed snapshot is kept. Also removes aged archives. Unlinks are unguarded — a failure raises. |
| `shipyard runner recovery-worker` | Durable steward recovery requests plus the live exact PR head; trusted machine-global `[merge_steward.recovery_worker]` only | Without `--apply`, no writes and no model launch. With `--apply`, claims at most one request by default and persists a bounded terminal escalation/failure receipt; it never writes ship state or GitHub/queue/merge/release state. |

The daemon's GitHub check-rollup reconciler may heal only dispatched runs whose
`run_id` is a numeric GitHub Actions workflow-run database id. Local and SSH
runs retain Shipyard-generated `sy-*` ids, so their terminal evidence remains
authoritative even when an unrelated hosted check has a similar target name.

## Transitions — preconditions, postconditions, failure modes

### T1 — Create a fresh ship state

- **From:** no state file exists for `(repo, pr)`
- **To:** `STATE_FRESH`
- **Trigger:** `shipyard ship` on a branch
- **Writes:** `ShipStateStore.save(ShipState(..., dispatched_runs=[], evidence_snapshot={}))` at cli.py:2675 — **before** preflight runs at cli.py:2679
- **Externals:** `git push -u origin <branch>` at cli.py:2602 (return code ignored — see "External matrix" below), `gh pr list` / `gh pr create` for PR number. The Rust implementation falls back to REST `gh api repos/<owner>/<repo>/pulls` when GitHub GraphQL is rate-limited, so PR creation can still produce a tracked ship-state record. A PR Shipyard creates is titled and described from the non-merge commits in `origin/<base>..HEAD` (`src/pr_text.rs`): the body is never empty, and `pr.body.attribution` closes it with a configured line. `shipyard pr --body TEXT|@FILE` replaces that composed text for a pull request this run opens: the text is read and refused when blank before any side effect, and an open pull request keeps its body. `--body-append` adds text to the live body once, before the provenance block, after the provenance hook and before arming; a failed append only warns. Before the provenance hook runs, so that a failed required hook cannot cost it, a run that pushed (no `--pr`) on a host with a `[relay]` table registers the pushing session as the pull request's owner (`docs/owner-relay.md`): a record in `<state_dir>/owners/` and a `shipyard-owner:` body marker written over GraphQL only when the address changed. It writes no `ShipState`, never fails the ship, and `SHIPYARD_OWNER_REGISTER=0` turns it off.
- **Push transport:** before local preflight, Shipyard records the remote head
  for the branch. The supervised `git push` appends SSH keepalive options to
  the operator's `GIT_SSH_COMMAND`, repository `core.sshCommand`, or the
  default `ssh` command for the duration of the push, and carries
  `--force-with-lease` for that exact head. HTTPS remotes are unaffected, and
  an existing `ServerAliveInterval` is preserved. A concurrent writer is
  refused at the push boundary, so a duplicate repair does not overwrite the
  first writer.
- **A push with nothing to send is skipped.** Git runs `pre-push` even when no
  ref changes, so a branch the author has already pushed would run the
  repository's hook a second time over the same head. Right before the push,
  Shipyard asks the remote with `git push --dry-run --porcelain`. When every ref
  that push would send is already there, it prints `origin/<branch> already has
  this head; nothing to push`, sets the upstream, and goes on. A failed or
  unclear answer, a new commit, or a tag or submodule commit still to send
  leads to the ordinary push. A run that carries a changed-surface receipt
  always pushes, because the receipt is verified against the hook's result.
- **Per-file patch check:** after a successful branch push and before creating
  a new PR, `shipyard pr` compares the requested base with the pushed SHA using
  GitHub's file inventory. Missing patches for changed text files warn by
  default. With `--refuse-no-patch`, a finding stops PR creation before any
  ship state is recorded. A compare error or the 300-file cap warns about
  incomplete coverage. JSON reports findings in `no_patch_files` and marks
  coverage with `no_patch_check_complete`.
- **Claim fence:** with `SHIPYARD_CLAIM_FENCE=on` (off by default), before
  that push (not on `--pr`), Shipyard refuses when an open pull request for the
  branch carries another owner's live `repair-claim:`, and fails open with a
  note when GitHub cannot be read within 15 seconds (`docs/claim-fence.md`).
  The push carries `SHIPYARD_CLAIM_FENCE_DONE=<head>` so the repository's
  pre-push hook does not check it again. It writes no `ShipState`.
- **Failure modes**
  - Explicit `shipyard ship --pr <n>` runs from a checkout whose canonical
    GitHub repository, local branch, or full `HEAD` differs from the
    authenticated live PR → Shipyard rejects before creating or resuming queue,
    ship-state, evidence, or validation work. *Recovery: switch to the exact
    lineage-classified PR worktree and rerun; never adopt the unrelated
    checkout as the PR head.*
  - The exact checkout matches the live PR, but existing scoped ship-state
    records a different head or base → Shipyard rejects synchronously before
    queue insertion, with one exception: when the recorded head is an ancestor
    of the current head and the base is unchanged (a follow-up commit or a
    merge of the base into the PR branch), the command adopts the new head
    itself and re-validates it from scratch, exactly as `--adopt-head` would.
    That adds no trust: the exact-checkout guard above already proved the new
    head IS the live PR head, and adoption clears every run and evidence entry
    recorded for the old head. *Recovery for rewritten history (amend /
    force-push) or a base change: first prove the head change is intentional,
    then rerun with explicit `--adopt-head`; never automate that flag.*
  - Configured PR provenance is malformed, cannot start, or exits nonzero while required → `shipyard pr` exits before the steward status/label or queue/validation state is created. The argv is executed directly, exact PR facts are expanded and exported as `SHIPYARD_PR_*`, and the submitting process environment supplies agent/router context. *Recovery: repair provenance and rerun `shipyard pr`; do not use a recovery agent to overwrite submitter attribution.*
  - Requested steward handoff fails (invalid workstream/context, GitHub write denial, closed PR, exact-head mismatch, conflicting route ownership, or ambiguous provider identity) → `shipyard pr` exits before queue or validation state is created. Private intent is crash-consistent before the first GitHub mutation; status is written before the label and the head is re-read between them, so a concurrent head move can leave only a harmless stale-head status, never a managed label authorized by that stale receipt. Replay paginates status observations and uses the newest matching status to reconcile an uncertain write. Intentional owner replacement requires an explicit transfer with the same immutable work identity. *Recovery: resolve the failure and resubmit the current exact head; do not infer a transfer from an existing receipt.*
  - `git push` fails or loses its expected-head lease → PR discovery and state
    submission stop before a stale head is recorded. *Recovery: refresh the
    branch, reclaim the exact work claim if it expired, rerun the repository
    gates, and retry the current head.*
  - `gh pr create` fails after the REST fallback also fails → `create_pr` raises `GhError`; `ship` exits without saving state because the save at cli.py:2675 runs only after the PR has been found or created. *Recovery: retry or create the PR through REST and run `shipyard ship --pr <n>` to track it.*
  - `save` fails (disk, permission) → `save` raises; tmp file is cleaned up by the `except` branch in `core/ship_state.py`. *Recovery: resolve disk issue, retry.*

### T2 — Dispatch targets within `_execute_job`

- **From:** `STATE_FRESH` or `STATE_IN_FLIGHT`
- **To:** `STATE_IN_FLIGHT`
- **Trigger:** `_execute_job` per-target loop; or `shipyard cloud add-lane --apply`; or `shipyard cloud retarget --apply` (see T9 — retarget does NOT advance ship state)
- **Writes for the `ship` path:** `_execute_job` does NOT save `ShipState` at each target boundary. It only calls `_update_ship_state_from_job` **once** after `job.complete()` (cli.py:4345), which performs one `save()` for the whole batch (cli.py:4595). Within the loop, only the per-job `queue.update(job)` is written.
- **Writes for `cloud add-lane --apply`:** `append_run(DispatchedRun(..., run_id=discovered or f"pending-{target}"))` then `save`.
- **Queue scheduler note:** The Rust queue path persists a durable
  `QueuedExecutionRequest` next to each queued job. A drain owner may move
  admitted jobs from `Pending` to `Running` before a worker process observes
  them. Workers now accept a job already transitioned to `Running` by the
  drain owner and execute it, instead of trying to start it again. If the
  scheduler starts a job only to defer it for host-pool capacity or an
  unavailable local lease, the drain owner requeues that transient `Running`
  job with a retry timestamp; admission ignores it until that timestamp expires.
  A local validation command or stage that exits 75 (`EX_TEMPFAIL`) says it did
  not run, for example because no gate slot on the host came free. Its job is
  deferred the same way and tried again after 60 seconds; no result or failure
  class is recorded. After 3 hours of such deferrals (`[ship]
  did_not_run_limit_secs`) the target fails as `INFRA`, with the command, the
  number of deferrals and the time waited in its message. The job file holds the
  time of the first deferral, so a daemon restart does not extend the limit; a
  run of the command that gives a result clears it. `shipyard queue` shows the
  reason and the next try. A command must not exit 75 for a failure it found.
  On Unix and macOS, normal `run`, `ship`, and `pr` submission instead hands the
  durable request to the same-version Shipyard daemon and returns after the
  daemon accepts it. The daemon runs one worker at a time in a separate process
  group and records an execution generation plus canonical checkout, origin,
  HEAD, tree, and configuration provenance. After a daemon restart, it adopts
  only an exactly matching live receipt. A `Running` job without that proof is
  terminalized as `UNCERTAIN` and is never replayed. Windows remains explicitly
  foreground-only for this bounded durability slice.
  Before admission, the owner also groups pending ship requests by
  `(repository, PR)` and observes each distinct PR at most once per 30 seconds.
  If GitHub reports `MERGED` and the reported head exactly matches the durable
  queued SHA, every matching pending job is cancelled as already complete.
  Ship validation claims and evidence records use the same `(repository, PR)`
  identity, so same-branch Forge Modular and Forge Sequencer ships can run
  concurrently without replacing one another's target evidence. Repository
  evidence display aggregates those PR namespaces newest-per-target. The
  daemon applies the same exact-head observation to a running ship job only
  with typed `CancellationProof::AlreadyMerged` authority containing the exact
  repository, pull request, and merged head SHA. It first requests cancellation,
  then freezes the exact receipt generation and durably snapshots the complete
  process tree. Termination advances monotonically through `Frozen`, `TreeDead`,
  and `LeasesReleased`; only after tree death and lease release are durable may
  the queue become terminal and the typed outcome be committed. Cleanup removes
  the old receipt and transaction with a generation comparison, so it cannot
  erase a replacement worker receipt. If a restart loses the separate receipt
  after the `Frozen` transaction is durable, the transaction's exact process
  snapshot remains sufficient to finish tree-death proof and release capacity.
  A missing receipt without that transaction, or a present receipt for another
  generation, remains fenced for agent review because detached descendants
  cannot otherwise be proven dead. An open PR, a different merged head, an auth
  or network failure, or a malformed response is a no-op. Stale worker progress
  cannot overwrite the winning terminal record, and a live or unresolved worker
  continues to reserve the sole execution slot until process-tree death is
  proven. Each daemon tick also repairs a missing typed outcome from terminal
  queue state, so a restart after a transient outcome-write failure preserves a
  durable disposition.
  These reads use a refreshable command-sourced GitHub credential, explicit repository scope,
  and one 15-second credential-plus-command budget. An unavailable observation,
  malformed response, or different merged head leaves the job pending.
  A durable `shipyard cancel` observed by a running worker is also an execution
  transition, not merely a queue-state update. The worker's progress callback
  returns `ProgressAction::Terminate`; local and SSH streaming validation then
  terminates its supervised process tree (including descendants) and preserves
  the durable cancellation reason. A cancellation that lands during a silent
  command is observed by the next idle heartbeat.
  A running PR validation also re-reads `headRefOid` through the delayed
  worker's proven command-auth configuration at most once per minute. A
  different valid full head (40 or 64 hex) durably requests cancellation and terminates the
  process tree through the same callback path. Auth/network errors, missing
  fields, and malformed SHAs do not manufacture cancellation; the final merge
  boundary still performs its independent exact-head check.
  The drain owner starts a replacement as each worker completes instead of
  waiting for the whole admitted batch, so an independent idle slot is refilled
  while slower siblings continue. If refill admission itself fails, the owner
  retains that first error but still consumes every active worker completion and
  durably applies any scheduler deferral before returning the error. Completed
  worker threads are joined as each completion arrives, keeping retained thread
  resources bounded by active concurrency. Once the
  job awaited by the invoking command becomes terminal, the owner stops admitting
  replacements but drains workers it already started, allowing the command to
  return without consuming an unbounded stream of unrelated queued work. If the
  admission pass itself cancels the awaited job, its cancellation is applied but
  planned replacement starts are suppressed. Refill
  host-pool accounting counts an active worker once only when its lease member
  is eligible for that `Running` job's matching pool reservation; fallback
  leases outside the reserved capability set remain visible. macOS VM admission remains
  conservative because the live Tart probe cannot identify which VMs correspond
  to queue reservations; treating every reservation as already live can exceed
  the fleet cap while a mixed-target job has not reached its macOS target.
- **Externals:** `workflow_dispatch` (cloud), `find_dispatched_run` (best-effort run id discovery), `ExecutorDispatcher.{probe,diagnose,validate}`.
- **Failure modes**
  - `workflow_dispatch` fails in add-lane → `sys.exit(1)` at cli.py:2328 before any DispatchedRun is appended. *Recovery: retry.*
  - `workflow_dispatch` succeeds but `find_dispatched_run` times out → DispatchedRun is still appended with `run_id="pending-<target>"` (cli.py:2351). **No code backfills this sentinel** — `watch` emits state but never writes it, and `_update_ship_state_from_job` keys its upsert on `(target, run_id)` so a later real dispatch would *append a second row* for the same target rather than overwrite. Phase B test: assert the watcher does not silently drop the pending lane's verdict.
  - Preflight raises `BackendUnreachableError` / `ValueError` → `ship` exits (3 / 1) with the fresh state already on disk from T1. *Recovery: fix backend or use `--skip-target` / `--allow-unreachable-targets`; resume picks up the existing state.*

### T3 — Record terminal target outcomes

- **From:** `STATE_IN_FLIGHT`
- **To:** `STATE_IN_FLIGHT` (with `evidence_snapshot` grown) or `STATE_VERDICT_*` (when `_ship_terminal_verdict` flips; but see Bug B1)
- **Trigger:** `_update_ship_state_from_job` at the end of `_execute_job`.
- **Writes:** The loop at cli.py:4572 mutates `update_evidence(target, "pass"|"fail")` and `upsert_run(...)` for every terminal result, and a single `ctx.ship_state.save(ship_state)` runs after the loop (cli.py:4595). **If the process dies mid-loop, the whole batch is lost** — not just the last record.
- **Externals:** `_cloud_runs_by_platform(ctx, sha)` maps platform → cloud run_id from `CloudRecordStore.list_recent`. See Bug B4: the `sha` parameter is accepted but unused; the map is keyed only by platform, so repeat ships on the same machine can mis-attribute a run_id to a later SHA's DispatchedRun.
- **Failure modes**
  - `save` fails → exception propagates; previous state file is byte-identical thanks to tmp+replace (core/ship_state.py:342–357). *Recovery: retry (the job is terminal in the queue, but the evidence mirror is missing until a future save succeeds).*
  - Advisory lane (`required=False`) failing → evidence records `"fail"` but the verdict computer tolerates it via the persisted `DispatchedRun.required` flag at cli.py:3809.

### T4 — Compute the terminal verdict

- **From:** `STATE_IN_FLIGHT` with at least one row in `evidence_snapshot`
- **To:** `STATE_VERDICT_PASS`, `STATE_VERDICT_FAIL`, or still in flight (`None`)
- **Computation:** `_ship_terminal_verdict(state)` at cli.py:3790
- **Externals:** none
- **Bug B1 is fixed.** `ship_terminal_verdict` in `src/watch.rs:131-177` first requires an evidence row for every required dispatched target. A ship that dispatched targets `[macos, ubuntu, windows]` and only persisted evidence for `[macos]` remains in flight (`None`); it cannot reach `STATE_VERDICT_PASS` or the merge path. The exact regression is `verdict_requires_terminal_evidence_for_all_required_targets` in `src/watch.rs`, covered by the current Rust library test suite. The older Python-era line references in this historical audit are retained elsewhere only as provenance; they are not current source locations.
- **Other failure modes:** none — pure function.

### T5 — Merge on PASS

- **From:** `STATE_VERDICT_PASS`
- **To:** `STATE_MERGED` → `STATE_ARCHIVED`
- **Trigger:** end of `shipyard ship` or `shipyard auto-merge <pr>`
- **Writes:** `merge_pr(...)` (gh); on success, `ctx.ship_state.archive(pr)`
- **Externals:** GitHub merge-queue APIs. Automatic classic direct merge is disabled; a manual maintainer exact-head merge is outside Shipyard.
- **Failure-handling split:**
  - Ordinary downstream merge failure is "green but not merged". Deterministic classic-policy refusal is instead `green_automatic_merge_refused`, exit 10, retains state, and is not retryable.
  - `shipyard auto-merge` returns `merge-failed` only when the PR is still unmerged. If `gh pr merge --delete-branch` exits nonzero after GitHub has already merged the PR (for example, local branch deletion failed because another worktree has it checked out), Shipyard archives state and exits 0 with a `cleanup_warning`.
- **Gate-bound merge receipt:** after GitHub confirms the exact validated head is merged, Shipyard records a `shipyard-merge-receipt/v1` metrics receipt containing the required green checks, a hash of the immutable gate evidence, the nonzero merge commit SHA, and the merge timestamp. The receipt binds local gate evidence to the observed merge but is not cryptographically signed or independently tamper-evident. Queue admission or auto-merge activation never emits this receipt; queue supervision waits for the later merged observation. Receipt persistence is observational and cannot authorize or block the merge.
- **App-authenticated branch cleanup:** after governance selects the native merge queue, `--delete-branch` preflights the machine-global trusted native Git path before queue mutation. Classic-policy refusal happens first, so missing cleanup configuration cannot mask typed exit 10. Cleanup runs the exact-SHA deletion lease from a newly initialized isolated bare repository. Before creating that temporary repository, Shipyard acquires the machine-wide writer-domain lease for the selected temporary root and keeps it until the repository has been removed; this prevents post-merge cleanup from mutating a Sandbox-audited production tree during its exclusive audit window. Lease acquisition or isolated-repository setup failure is explicit, and the remote branch is not deleted.
- **Classic direct-merge refusal:** when governance discovery identifies a classic branch, Shipyard refuses automatic merge before any merge command. `admin=false` cannot prove the authenticated user or App is excluded from every admin, custom-role, ruleset, or App bypass. Use GitHub's native merge queue for automatic merging; a manual maintainer exact-head merge remains outside Shipyard.
- **Private-free rules entitlement:** merge-governance discovery first requires an authoritative `repository.mergeQueue(branch:)` response. When that response is explicitly `null` and the evaluated-rules endpoint returns GitHub's exact `Upgrade to GitHub Pro or make this repository public to enable this feature. (HTTP 403)` plan-entitlement error, Shipyard classifies the branch as classic and applies the refusal above. Generic 401/403 responses, malformed payloads, command failures, and non-null queue authority remain fail-closed.
- **Superseded-SHA preflight (#321).** Before `merge_pr` runs, `execute_auto_merge` reads the live PR head via `fetch_live_head_sha` (snapshot or fresh `gh`/REST; accepts either `headRefOid` or `head.sha`) and compares it with `shas_match` against `state.head_sha` (the SHA Shipyard actually validated). If they differ, it returns `AutoMergeOutcome::SupersededSha { validated, current }` and does **not** merge — `ship_cmd::post_validation::post_run_merge_state` records this as `GreenNotMergedHeadSuperseded { validated, current }` (state file stays active for a re-validated retry, not `STATE_MERGED`). Fail-closed: an unreadable live head does not assume safety. This client-side guard sits in front of the server-side `--match-head-commit` / `-f sha=<oid>` race-guard on the PUT, because GraphQL auto-merge can otherwise land a commit pushed *after* validation completed (the regression that merged pulp #3128 at a pre-fix SHA).
- **Malformed-GraphQL-query classification of a `MergeFailed`.** Before any PR-inspecting classification, `classify_merge_failure` runs `is_graphql_malformed_query_error` over the error. GitHub rejects an invalid GraphQL *document* with prose on `gh`'s stderr and no machine-readable code, so the phrases in `GRAPHQL_MALFORMED_QUERY_SIGNATURES` are the only signal. A match records `GreenNotMergedClientDefect` (still not `STATE_MERGED`; state stays active), which renders a hand-back naming Shipyard as the fault rather than branch protection, and is the one non-merged state with a distinct nonzero exit code (`SHIP_EXIT_MERGE_CLIENT_DEFECT` = 8). Fail-closed: unrecognized stderr stays plain `GreenNotMerged`, so a genuine block never loses its branch-protection guidance. Diagnostic only — it changes the hand-back, exit code, and `status`/`merge_error` JSON fields, never the merge action. The known instance: the merge-queue poll query selected `autoMergeRequest{id}`, which GitHub's schema does not expose, so queue *admission* (T15) failed before any mutation on every queue-governed repo.
- **Keyed shadow runs are re-derived before merge readiness.** Both completion paths (the in-process drain and the daemon's merge handoff) call `rederive_keyed_runs` immediately before `post_run_merge_state`. For each target it judges the trial directory's top level and every keyed payload directory (`payload-<sha256>/`) separately, and for each that holds a keyed shadow activation and one result it writes `rederivation-<result sha256>.json` once (see `docs/changed-surface-selection.md`, *Host re-derivation*). It reads and writes only the trial directory and the host's refusal ledger, never `ShipState`, and its verdict does not change the merge action: a failure to re-derive is printed to stderr and left for the daemon's startup sweep or `shipyard reuse rederive`. The call sits before merge readiness so a later live mode can make the merge wait on it without moving it.
- **Post-validation readiness never rewrites validation proof.** After the queued validation job has passed, `InFlight` and `TargetFailed` observations from the separate merge-readiness phase return `GreenPendingMergeReadiness` with exit `0`. The completed target results and evidence remain passed; deterministic stewardship owns the readiness wait, and the hand-back directs callers to `shipyard wait pr <N> --state green` instead of rerunning validation. `PrNotFound` is different: it means the durable scoped ship state is missing, so it returns `GreenValidationStateMissing` with exit `9`. That operational failure still preserves the validation proof, explicitly forbids an automatic rerun, and requires state recovery before stewardship can own readiness. Daemon-owned queue outcomes persist this separately as a typed `post_validation` disposition; `load_ship_outcome` exposes it through `ShipExecutionOutcome`, and JSON rendering reports it without changing the completed job or its evidence.
- **Every non-merged terminal render reports `status` + `merge_error`.** `merged:false` alone cannot distinguish a failed validation from a passed validation whose merge call broke, so the `--json` envelope carries a stable `status` tag (`validation_failed`, `green_not_merged`, `green_pending_merge_readiness`, `green_validation_state_missing`, `green_not_merged_flaky_required`, `green_not_merged_head_superseded`, `green_not_merged_client_defect`, `green_automatic_merge_refused`, `merged`) plus the reason verbatim. `validation_failed` stays exit `1`; ordinary green-but-unmerged/readiness states stay `0`; malformed merge-client requests use exit `8`; missing durable validation state uses exit `9`; and deterministic automatic-merge policy refusal uses exit `10`.
- **Archive failure remains a store error.** If `archive(pr)` itself fails after GitHub merge succeeds, the active state file remains and the command exits nonzero. A later retry can still recover if `gh pr merge` reports "already merged" or PR-state lookup confirms `MERGED`.
- **Flaky-required-leg classification of a `MergeFailed` (`auto_rescue`).** When `execute_auto_merge` returns `AutoMergeOutcome::MergeFailed`, `ship_cmd::post_validation::classify_merge_failure` inspects whether the block is a *flaky required leg*: it fetches the live `headRefOid` + `statusCheckRollup` in one `gh pr view`, and only if the head still matches `state.head_sha` runs the pure `auto_rescue::classify_wedge`. If a required check is RED and **every** red required check maps (exactly, or via `[targets.<t>].required_check_context`) to a target Shipyard validated green, `post_run_merge_state` records `GreenNotMergedFlakyRequired` (still not `STATE_MERGED`; state stays active) and the hand-back prints the `shipyard rescue <pr> --rerun-failed` recovery. Fail-closed to plain `GreenNotMerged` on any ambiguity — a red/pending check with absent `isRequired`, an unmapped red required check, an unreadable ship-state, a failed rollup fetch, or a head that advanced past the validated SHA. Runs only after the malformed-query check below, since a malformed document says nothing about mergeability. This is diagnostic only: it changes the hand-back text and adds a `flaky_required_recovery` JSON field, never the merge action. The printed `shipyard rescue <pr> --rerun-failed` re-runs a terminal `pull_request` run's failed jobs in place (`gh run rerun <id> --failed`, reported `rerun-applied`), keeping its `refs/pull/N/merge` checkout, and only the latest run of each workflow on the branch's current head; superseded runs are reported `skipped-superseded`, and runs of other events still get a dispatched replacement. `QueuedRun` carries the run's `head_sha` for that check.

### T6 — Refuse to merge on FAIL

- **From:** `STATE_VERDICT_FAIL`
- **To:** `STATE_MERGE_REFUSED` (test vocabulary; the state file is unchanged)
- **Trigger:** `shipyard ship` or `shipyard auto-merge <pr>`
- **Writes:** none — the file is retained for inspection. Aged out by T12.
- **Externals:** none

### T7 — Resume an interrupted ship

- **From:** state file exists + no drift
- **To:** `STATE_IN_FLIGHT` — but note that **every lane is revalidated**, even ones with existing `"pass"` evidence.
- **Trigger:** `shipyard ship` (auto-resume when state exists) or `shipyard ship --resume`
- **Writes:** refreshes `pr_url` / `pr_title` / `commit_subject`; then runs `_execute_job` which iterates **every** `job.target_names` at cli.py:4219 regardless of the existing `evidence_snapshot`.
- **Externals:** `git rev-parse HEAD` (drift check) — the check only runs after `ship` has already confirmed branch/SHA exist (cli.py:2582); a missing HEAD aborts before drift detection, not after.
- **Failure modes**
  - SHA drift (`is_sha_drift`): ship refuses to resume unless the current head fast-forwards the recorded one on the same base, which is adopted automatically (`src/app/ship_cmd/fast_forward.rs`). *Recovery: `--no-resume`, or `--adopt-head` (#346) to adopt the current head when you amended/force-pushed the tip (e.g. added a required trailer). `--adopt-head` updates `head_sha` to the live SHA and **clears `dispatched_runs` + `evidence_snapshot`** so the new head re-validates from scratch — it never preserves evidence across a possibly-different tree, and the policy-signature guard below still applies. The Rust path implements this in `load_or_create_state` (`ship.rs`), gated by the flag plumbed through `ShipExecutionRequest`/`QueuedShipRequest`.*
  - Policy drift: required-platforms / target-list / mode changed. *Recovery: same.*
  - State file is corrupt → `ShipStateStore.get` catches `JSONDecodeError`/`KeyError`/`ValueError` and returns None; the caller creates a fresh state and overwrites the corrupt file.
- **Observation for Phase B:** resume does NOT skip a lane that already passed. A Phase B test that asserts lane-skip-on-resume would be asserting behavior that doesn't exist today. That may itself be a bug (double-work on resume) — if so, file it as a Phase B-adjacent issue rather than codifying the wrong expectation.

### T8 — Force-restart via `--no-resume`

- **From:** any existing state for `<pr>` (FRESH / IN_FLIGHT / VERDICT_*)
- **To:** prior state archived; new `STATE_FRESH` created with the incremented attempt counter.
- **Trigger:** `shipyard ship --no-resume`
- **Writes:**
  1. `ship_state_store.archive_and_replace(existing_state)` archives the prior state and returns a new `ShipState` with `attempt+1`.
  2. The CLI persists that returned replacement as the fresh state, preserving the monotonic counter.
The former reset-to-one behavior was Bug B2; it is fixed and covered by the
`TestB2_NoResumeAttemptCounter` regression.
- **Failure modes**
  - `archive` succeeds but the subsequent `save(fresh_state)` at cli.py:2675 fails → the prior attempt is archived and no active state file exists for the PR, effectively the "no state" branch. *Recovery: a fresh `shipyard ship` creates a new state.*
  - `archive` fails (disk) → the prior state file remains active; no new attempt started.

### T9 — `cloud retarget` mid-flight

- **From:** `STATE_IN_FLIGHT`
- **To:** `STATE_IN_FLIGHT` with the existing target's `DispatchedRun`
  replaced after successful cancellation + redispatch.
- **Trigger:** `shipyard cloud retarget --pr <n> --target <lane> --provider <prov> --apply`
- **Writes:** Cancels matching live job(s) through the GitHub Actions job-cancel
  endpoint. If every active job in the run matches the target, Shipyard may
  safely fall back to cancelling the whole run. After cancellation is proven,
  it dispatches the new workflow and saves the updated `ShipState` with the
  target row replaced.
- **Bug B3 fixed.** Retarget no longer leaves stale `DispatchedRun` rows after
  a successful dispatch; the saved row carries the new provider and run id.
- **Failure modes**
  - Cancel partial success: retarget aborts **before** dispatch, reports
    `event=cancel_failed`, includes any `cancelled_job_ids`, and leaves
    `stale_old_blocker_status="unknown_cancel_failed"`.
  - Cancel total failure: retarget aborts **before** dispatch and classifies the
    failure (`auth`, `scope`, `not_found`, `unsupported`, `transient`,
    `unknown`) with manual recovery steps.
  - Whole-run fallback succeeds: retarget proceeds to dispatch and reports
    `run_cancel_fallback_used=true`; `stale_old_blocker_status="cleared"`.
  - Dispatch failure after cancel success: old job/run is cancelled, but no new
    lane is persisted; retry after inspecting GitHub Actions state.

### T10 — `cloud add-lane` mid-flight

- **From:** `STATE_IN_FLIGHT` (refuses if `_ship_terminal_verdict` is not None)
- **To:** `STATE_IN_FLIGHT` with one more `DispatchedRun` appended
- **Trigger:** `shipyard cloud add-lane --pr <n> --target <name> --apply`
- **Writes:** `workflow_dispatch`, then `append_run(DispatchedRun(..., run_id=real or f"pending-{target}"))` → `save()`. Does not refresh `pr_url` / `pr_title` / `commit_subject`.
- **Externals:** `gh api`, `gh run list`, `workflow_dispatch`
- **Failure modes**
  - `workflow_dispatch` fails → exits 1 before any `append_run`. No state change. *Recovery: retry.*
  - `find_dispatched_run` times out → `DispatchedRun` saved with sentinel `run_id="pending-<target>"` (see T2 — no backfill exists).

### T11 — Terminal archive

- **From:** `STATE_MERGED` (from T5) or **any active state** (via `shipyard ship-state discard`)
- **To:** `STATE_ARCHIVED`
- **Trigger:** `ship` end-of-flow merge-success branch; `auto-merge` merge-success branch; `ship-state discard` (works on any active state, regardless of verdict)
- **Writes:** `os.replace(<pr>.json, archive/<pr>-<timestamp>.json)` at core/ship_state.py:377. The rename is atomic inside the same filesystem store path — the source lives at `self.path / f"{pr}.json"` and the destination at `self._archive_dir / f"{pr}-<ts>.json"` (core/ship_state.py:376). Same filesystem, different subdirectory.
- **Externals:** filesystem atomic rename
- **Failure modes:** rename fails (permission, disk) → the active state file remains. Next `shipyard ship` / `shipyard auto-merge` tick recomputes the verdict — which means merge is re-attempted and hits `GhError` (see T5's archive-failure-is-not-auto-recoverable note).

### T12 — Aging prune

The default cleanup scope also manages queue-job logs independently of
`ShipState`. When a ship job reaches a structurally complete terminal state,
the queue path durably writes `logs/<job-id>/.retention.json` before queue
trimming can remove its pass/failure classification. Malformed or
timestamp-less completions remain failure/unclassified evidence. Default
cleanup retains active writers and audit pins, compresses closed logs, and
pressure-deletes only manifest-proven successful terminal directories; the
`--ship-state` flag adds the state-file pruning below. See
[`log-retention.md`](log-retention.md) for the bounded Phase 1 policy and its
continuously-active-writer Phase 2 boundary.

- **From:** any old active state (gated by the PR being closed) or any old archive
- **To:** deleted
- **Trigger:** `shipyard cleanup --ship-state --apply`
- **Rules (per `ShipStateStore.prune` at core/ship_state.py:399–446)**
  - Active state is deleted only if the PR is in the supplied `closed_prs` set AND `updated_at` is older than `active_days` (default 14). Without a `closed_prs` set, active files are never deleted.
  - Archived files are deleted when mtime is older than `archive_days` (default 30).
- **Externals:** `gh pr list --state closed` (the caller feeds the `closed_prs` set; `prune` itself doesn't call gh)
- **Failure modes:** `Path.unlink` is unguarded (both `delete` at core/ship_state.py:423 and the direct `archive_path.unlink()` at core/ship_state.py:431). A permission or I/O error interrupts the prune mid-sweep; earlier deletions remain applied, later ones are skipped. Phase B test: inject an `OSError` on the second active deletion; assert the `PruneReport` is accurate for the files that were actually removed.

### T13 — Cross-PR evidence reuse (synthesized PASS)

- **From:** `STATE_FRESH` or `STATE_IN_FLIGHT` with a target configured for `reuse_if_paths_unchanged`
- **To:** `STATE_IN_FLIGHT` with an extra passing target row, no dispatch
- **Trigger:** `_maybe_reuse_evidence` inside `_execute_job` (cli.py:4245)
- **Writes:** Returns a synthesized `TargetResult` with `backend="reused"` (cli.py:4510). `_update_ship_state_from_job` mirrors it as `evidence_snapshot[target]="pass"` and a `DispatchedRun` with `status="completed"` and `provider` = the ancestor's provider. `DispatchedRun.status="reused"` is NOT persisted — that string only appears in `watch`/`--json` envelopes as a display label.
- **Externals:** git diff vs ancestor SHA (`shipyard.ship.reuse.check_reuse_eligible`)
- **Failure modes**
  - Ancestor SHA unknown or diff check fails → falls through to normal dispatch. No false-PASS risk from the reuse path itself.
  - Stage-list drift or validation-contract drift → reuse is refused by `reuse.py`; normal dispatch runs.

### T14 — Abandon an orphaned in-flight state (opt-in, daemon)

- **From:** `STATE_IN_FLIGHT` (verdict `None`) whose owning worker is provably dead
- **To:** terminal **abandoned** — `ShipState.abandoned` is set, so
  `ship_terminal_verdict` short-circuits to `Some(false)`
- **Trigger:** the daemon's periodic reconcile pass runs an opt-in abandon sweep
  (`src/ship_resume.rs::sweep_orphaned_ship_states`), gated by
  `[ship_state] auto_resume` (default **off**). No-op — and opens no queue — when
  disabled.
- **Quantification (deliberately conservative — a *false* abandon of a live ship
  is the one catastrophic error):** abandons **only** on `queue_stale` evidence
  (a matching running job whose heartbeat is dead past the reaper's ~180s window —
  a provably dead worker). `queue_terminal` / `queue_absent` / `time_fallback`
  stay report-only (T-diagnostic below): a terminal-but-unfinalized job may be a
  success mid-write, and the weaker signals are inferences. Fail-**closed**: an
  unavailable/absent queue never abandons.
- **Writes:** the sweep snapshot only *selects candidates*; the destructive
  decision is re-made per PR under the per-PR lock. There it re-checks the state
  is still in flight (`ship_terminal_verdict` still `None`) and re-classifies it
  as a `queue_stale` orphan against a **fresh queue read** (never the sweep-wide
  snapshot), then `mark_abandoned(AbandonRecord { reason, evidence,
  stalled_minutes, job_id, abandoned_at })`. Emits a `ship_state_abandoned`
  daemon IPC event.
- **Effect:** the wait/auto-merge path sees a terminal failure and stops blocking;
  the state is **never merged**. Recovery stays operator-driven — a human
  re-ships (`shipyard ship <pr>`), which clears the `abandoned` marker (both the
  reuse and archive-and-replace paths) so the re-validated PR is no longer
  short-circuited to failure. The sweep does **not** auto-re-dispatch, so there
  is no resume→die→resume loop.
- **Idempotent:** an abandoned state is terminal, so the next sweep's
  `classify_orphan` returns `None` — it is never re-abandoned.
- **Failure modes**
  - A verdict lands between candidate selection and the per-PR lock → the
    under-lock `ship_terminal_verdict` re-check skips it (counted as `raced`).
  - A re-ship's worker starts (or a job resumes) during the sweep → the
    under-lock **fresh** queue read sees the owner live, so the live re-ship is
    never abandoned (counted as `raced`).
  - Config load fails in the daemon worker → the sweep no-ops for that pass.

### T15 — Native merge-queue handoff

- **From:** terminal passing ship-state for an OPEN PR on a base branch whose
  live merge-queue object or evaluated repository rules require `merge_queue`
- **To:** active ship-state plus a GitHub-native merge-queue entry; ultimately
  archived ship-state only after GitHub reports the PR merged
- **Trigger:** `shipyard ship` or the one-shot `shipyard auto-merge <pr>`
- **Stack boundary:** at each merge or enqueue mutation boundary, Shipyard
  queries the protected base's top-level `stacked_pr_mode` together with formal
  `PullRequest.headRefOid`, `stack`, and `stackEntry` metadata. Accepted values
  are `off`, `observe`, and the reserved `apply`; missing means `off`. Detection
  runs in every mode. `off` preserves the existing refusal. `observe` refuses
  the same mutation and emits deterministic `stacked-pr-plan=<json>` telemetry
  bound to the full head SHA plus repository, PR, stack number/size/position,
  and stack base. Its receipt explicitly records `github_mutation=false` and
  `required_checks_suppressed=false`; it is not merge evidence. `apply` is
  structurally rejected as `apply_unavailable` (NO-GO) until the asynchronous
  request UUID/lifecycle is durably modeled. A trusted machine-global top-level
  `stacked_pr_mode = "off"` forces the conservative behavior; other global
  values are invalid because fleet policy may not broaden repository policy.
  Invalid policy, incomplete metadata, or a stack observation whose head does
  not match the exact validated head fails before mutation. Unstacked PRs retain
  T15 unchanged in every mode. If classic-boundary inspection exhausts GraphQL,
  a read-only REST fallback may still classify identity, but it cannot authorize
  a merge. Observe-only pilots validate each layer and merge with
  `gh stack merge <pr> --merge`; T15 remains the unstacked merge-queue state
  machine until that lifecycle is modeled.
- **Externals:** the configured `GhClient` reads the live branch merge-queue
  object plus evaluated rules, then performs sparse GraphQL queue/PR polls and
  arms native auto-merge with `enablePullRequestAutoMerge(mergeMethod: MERGE,
  expectedHeadOid: <validated-sha>)`; GitHub enqueues the PR when its required
  checks pass. The merge path never calls `enqueuePullRequest` itself
  (`no_merge_path_enqueues_a_pull_request_directly` pins that). Audit entries
  use the action `arm native auto-merge`; older `enqueue pull request` entries
  still resolve.
- **Rules:** classic branches refuse automatic merge. Queue branches never use
  the REST direct-merge fallback. The exact live head must equal the
  validated SHA atomically on GitHub. `auto-merge` returns exit 3 while queued
  and keeps state active; `ship` supervises until merge or a terminal queue
  outcome.
- **Eviction safety:** absence is actionable only after the PR was observed in
  the queue and the enqueue settle window elapsed. Re-enqueue is allowed only
  for `invalid_merge_commit`. `failed_checks`, manual/unknown removal, a
  never-observed arm, malformed/truncated authority data, and head drift are
  terminal without mutation. Observed membership and attempt timestamps are
  durable across process restarts. HTTP 403/rate-limit responses are never
  retried.
- **Idempotency:** a later one-shot first polls the queue. An already queued PR
  is not armed again; a terminal removal newer than the current ship-state is
  not rearmed. A new validated head creates newer ship-state and may be armed.
- **Head-scoped admission:** before arming, admission also reads the PR's
  queue timeline (`PR_QUEUE_STATE_QUERY`) and refuses a head the queue removed
  for `failed_checks` or `merge_conflict` with no new head since, however new
  the ship-state is. Ship-state is host-local, so a re-ship from another host
  or after the original state was archived creates a fresh state for the same
  SHA; the attempt-scoped rule above cannot see a removal that predates it.
  `invalid_merge_commit` and `manual` removals that predate the attempt still
  admit, and an unreadable timeline refuses. The merge steward's ordinary
  enqueue applies the same verdict (its hosted-setup recovery, which carries
  its own infrastructure evidence, does not).
- **Guard marker:** every queue-mutating `gh` command Shipyard issues itself
  (the exact-head native auto-merge arm, the classic `gh pr merge`, the audited
  disable/dequeue revocations, and the merge steward's enqueue) sets
  `SHIPYARD_INTERNAL_QUEUE_MUTATION=1` with a fresh one-shot nonce for that
  call (`crate::queue_arm_gate::mark_internal_queue_mutation`). When `gh`
  resolves to the `ghapp` wrapper, its queue-removal and queue-arm guards
  honour that marker, once, instead of re-judging a call Shipyard's own
  admission rules above already made; without a valid nonce they judge it in
  full. Reads never carry it, and Shipyard strips it, with every `GHAPP_ALLOW_*`
  override, from every other child.
- **Review verdict before every landing:** before the exact-head arm, a
  re-enqueue, the classic merge or the REST merge fallback (`auto-merge`), the
  arm on open (`ship`), and the steward's enqueue, Shipyard runs the bundled
  `queue-arm-guard` with `SHIPYARD_QUEUE_ARM_REVIEW_ONLY=1` and that run's own
  nonce (`crate::queue_arm_gate::check`). It lands only a head carrying an
  exact-head `verdict: APPROVE head:<sha>` from an allowed signer, bound to the
  request (`expectedHeadOid`, `--match-head-commit`, `sha=`); there is no
  override. A refusal, or a guard that cannot run, stops the mutation before it
  reaches GitHub: `auto-merge` returns the refusal as an error rather than an
  enqueued disposition, `ship`'s arm on open reports `Auto-merge not armed`
  and the ship continues, and the steward records `waiting_head_approval`.
  Every attempt, allowed or refused, appends a line to `queue-arms.jsonl` in
  the state directory.
- **`--no-arm`:** a ship requested with `--no-arm` (also through `shipyard pr
  --no-arm`, which writes no steward handoff) validates only. After green
  validation it skips this merge phase and reports `GreenNotMerged` with
  `left unarmed (--no-arm)`, foreground or daemon-owned
  (`QueuedShipRequest.leave_unarmed`). An ad-hoc arm without it is classified live and refused for a
  queued, armed, merged/closed, unreadable, or same-head-ejected PR.
- **Revocation authority:** an active ship-state owns native auto-merge and
  queue authority only while its validated `head_sha` still equals the live PR
  head. A same-head base retarget may revoke that authority through the audited
  mutation path. A stale state must not disable or dequeue the newer head;
  pending required, advisory, or self-hosted checks do not create revocation
  authority, regardless of their age.
- **Closure authority:** an open PR may be described as already integrated only
  from a `current-base...PR-head` GitHub comparison. `behind` or `identical`
  with `ahead_by == 0` proves commit containment. `ahead` and `diverged` do not;
  they require exact changed-path blob containment before closure. The ghapp
  close guard fails closed on missing, contradictory, or truncated evidence and
  requires `GHAPP_ALLOW_UNINTEGRATED_PR_CLOSE=1` for an explicit abandonment or
  temporary sequence lock. Reversing the compare operands reverses the meaning
  of `ahead_by` and is never valid closure evidence.
- **Fleet authority:** `[merge_queue].mutation_machine` is required in the
  trusted machine-global `config.toml` reported by `shipyard paths`; tracked
  project and checkout-local overlays are ignored. The machine-global runner
  tag must match before any GraphQL mutation is started.
  Queue writes are serialized with a machine-global lock shared by hold/resume,
  so a successful hold waits out any admitted writer and no later writer can
  pass the sentinel. Resume removes only the hold, not the authority policy.
- **Provenance:** every mutation writes `started` and `finished` JSONL records
  under `merge_queue/mutations.jsonl`, including correlation id, machine tag,
  PID, repo, base, PR, validated head, action, and outcome. A normal unwind or
  ambiguous transport result records `outcome=uncertain`; after hard
  termination, `merge-queue status` classifies an unmatched `started` row as
  uncertain. It is never silently converted into permission to retry.

## Reboot recovery: a boot-id-proven interruption is requeued once

A worker that a host reboot ended leaves its job `Running` in `queue.json`.
Ordinarily a daemon-owned job with no live worker is completed `UNCERTAIN` and
never replayed, because a lost worker may have had effects nobody can see. A
reboot is the one case with proof: every worker receipt records the host boot
it started under (`boot_id`, from `kern.boottime` on macOS and
`/proc/sys/kernel/random/boot_id` on Linux), and a process from another boot
cannot be alive.

The pass is **opt-in per host**: `[queue.boot_requeue] enabled = true` in
the machine-global `config.toml` in Shipyard's global directory
(`~/Library/Application Support/shipyard/config.toml` on macOS), default off.
A repository's tracked config cannot turn it on.
A pull request cannot yet show that its lane was requeued (Shipyard posts no
lane verdict comment or check-run), so a host requeues only once its operator
chooses to; making the requeue visible on the pull request is the follow-up
that comes before enabling it fleet-wide.

On its first tick, before any receipt sweep, the execution supervisor finds
each `Running` job whose receipt names a different boot than the daemon's own.
For each one, in this order, every step idempotent:

1. it writes a write-ahead marker `queue-workers/boot-requeue/<job>@<boot>.json`
   keyed by the job id and the dead boot;
2. it releases the job's host-pool leases and worker-capacity claim;
3. it removes the stale receipt;
4. it returns the same job, with its own request envelope (so the same
   repository, pull request and exact head), to `Pending`, recording
   `interrupted: host reboot, requeued once at <UTC>` as its deferral reason,
   which `shipyard queue` prints on the pending line;
5. it marks the marker `requeued`.

A daemon killed between steps finds the `intent` marker on its next start and
finishes the remaining steps once, from the marker rather than the receipt:
after step 3 the receipt is gone, and only the marker still proves the reboot. Shipyard posts no GitHub check-run for lane
jobs, so the interruption is recorded on the job and in the marker.

Nothing else is requeued, and those jobs keep the ordinary lost-worker path:

- a host that has not opted in;
- a receipt with no `boot_id` (written by an older Shipyard) or with the current boot;
- an unreadable current boot;
- a job with a cancel requested;
- a job with a termination transaction in progress;
- a job already requeued once after an earlier reboot (one marker per job).

## Diagnostic: orphan reporting (no transition)

`STATE_IN_FLIGHT` has no self-healing exit when the owning process dies
mid-validation (host reboot from a jetsam kill, daemon crash, `cmux` relaunch):
nothing advances the state, `ship_terminal_verdict` stays `None`, and auto-merge
reports `InFlight` forever without merging. The queue's killed-worker reaper
(#351) recovers the sibling `queue.json` `Job`, but the ship-state store has no
equivalent lifecycle.

`shipyard ship-state list` and `shipyard status` surface these as a **read-only**
diagnostic (no state transition, no write; `src/ship_liveness.rs`). A state is
reported orphaned when `ship_terminal_verdict` is `None` (in flight — the exact
predicate the auto-merge gate uses) **and** a single queue snapshot confirms — or
cannot disprove — a dead worker. The signal is source-labeled, strongest to
weakest: `queue_stale` (a matching running job whose heartbeat is dead past the
reaper's 180s window — flagged immediately), `queue_terminal` (a matching job
already terminal while the ship-state never finalized — immediate), `queue_absent`
(queue consulted, no matching job — the ship-state has no job id, so this is
time-gated), and `time_fallback` (queue unavailable — pure `updated_at`
staleness, time-gated). A live-running (fresh heartbeat) or pending job is never
flagged. The time threshold gates only the weak signals, defaults to 45 minutes,
and is configurable via `[ship_state] orphan_stale_minutes`. Human output adds an
`ORPHANED? [<evidence>]:` line; JSON adds `orphaned: [{pr, stalled_minutes,
evidence}]` (`ship-state list`) / `orphaned_ship_states` (`status`). It cannot
affect merge readiness — a flagged state is in flight, which Shipyard's own
auto-merge gate already refuses. Recovery stays operator-driven (`shipyard ship <pr>` to re-validate, or
`ship-state discard`) unless the opt-in daemon abandon sweep is enabled — see T14,
which acts on the strongest (`queue_stale`) evidence this diagnostic surfaces. The
`QueueMatch` the classifier returns carries the owning `Job` so the sweep records
the dead worker's id.

### The queue is not the pull request: terminal-PR reconciliation

Queue evidence answers "did the worker die?". It cannot answer "is a verdict
still owed?", because a PR can leave `OPEN` without Shipyard ever reaching one —
GitHub-native auto-merge lands a PR on its own required checks, and a PR can be
closed by hand. The record then stays in flight forever with nothing left to
wait for.

Measured on a live store: of 157 active records, 8 were flagged, and 5 of those
8 belonged to PRs that had **already merged**. So the diagnostic was 62% stale,
and the 3 genuinely stalled PRs were camouflaged by the dead ones. That is the
failure mode — not the stalling. A detector an operator has learned to ignore
is worse than no detector, and the note it printed ("auto-merge will not fire
until it reaches a verdict") was empirically false in the majority of cases.

So `ship-state list` reconciles each flagged record against its PR's real
lifecycle (`gh::pr_lifecycle_state` → `PrLifecycle`, then
`ship_liveness::reconcile_finding`) before rendering:

| PR lifecycle | Reported as | Note |
|---|---|---|
| `MERGED` / `CLOSED` | `RESOLVED [merged\|closed]` | terminal, so no verdict is owed; the record blocks nothing and names its `ship-state discard` command |
| `OPEN` | `ORPHANED? [<evidence>]` | says the PR is open and Shipyard will not reach a verdict on its own |
| unreadable (`Unknown`) | `ORPHANED? [<evidence>]` | **fails closed** — says the PR state could not be read, so the record may already be resolved |

Three properties this contract depends on:

- **Fail closed.** An auth error, a rate limit, or a network failure yields
  `Unknown`, never `Merged`, so a GitHub outage can never quietly suppress a
  real stall.
- **Bounded cost.** The lifecycle lookup runs only for records the queue
  evidence already flagged, and is additionally capped at
  `MAX_PR_LIFECYCLE_LOOKUPS` (25) per invocation. A healthy store issues zero
  GitHub calls; the store above issues 8, not 157; and a mass-orphan event
  cannot fan out into the burst GitHub throttles separately from the core
  quota. Records past the cap keep `Unknown`, so the ceiling degrades to
  fail-closed rather than to a guess.
- **Read-only.** Reconciliation reclassifies; it never deletes. Reaping stays
  operator-driven (`ship-state discard`) or age-driven (T12), so an operator
  reading the list still sees that the record existed and how long it stalled.

JSON gains a sibling `resolved: [{repo, pr, stalled_minutes, evidence,
pr_lifecycle}]` array and each `orphaned` entry gains `pr_lifecycle`. A consumer
counting `orphaned` therefore counts only records that can still be waiting on
Shipyard.

Exact `queue_absent` recovery is a separate, machine-global opt-in. It is off by
default and requires both the kill switch and an explicit checkout registry:

```toml
[ship_state]
queue_absent_recovery = true

[ship_state.repo_paths]
"Generous-Corp/pulp" = "/Volumes/Workshop/Code/pulp"
```

Age is never recovery authority. Under the repository-scoped PR lock the daemon
requires the exact preserved daemon work envelope whose queue job ID is stored
on the current ship attempt. Repo/PR/SHA equality alone is insufficient because
a fresh attempt may deliberately reuse all three. The registered path identifies
the repository root; a preserved canonical submission cwd may be a proven
subdirectory beneath it. Recovery validates checkout/tree/config provenance
from that cwd, confirms the live PR is still OPEN at the stored head branch,
head SHA, and base branch, and proves that no pending/running queue owner, newer
owner, or worker receipt exists. It persists a fresh fenced generation before
an idempotent queue insert, so a crash after either commit resumes the same
generation. Legacy state without an owning queue job keeps its envelope during
retention but cannot replay it automatically. Missing auth, configuration,
checkout, provenance, ownership identity, or GitHub evidence fails closed and
emits a durable `needs_agent` receipt; absence never abandons or merges the ship
state.

### Watch handback: an archived state is UNDETERMINED, not success

`shipyard watch` is a consumer of this machine, and the one transition it cannot
observe is the state simply being gone. `ShipStateStore::get` returning `None`
after the watcher has already seen a state means the record was **archived**,
and archiving covers *merged*, *discarded* and *pruned* alike — the store
records **that** a state ended, never **how**.

That path previously returned `ExitCode::SUCCESS`. Three outcomes with opposite
consequences shared one exit code, and that code asserts the work landed, so a
pull request closed **without** merging reported success to anything branching
on it.

It now exits **4 — undetermined**:

| Exit | Meaning for `watch` |
|---|---|
| 0 | terminal verdict observed, and it passed |
| 1 | terminal verdict observed, and it failed |
| 2 | no ship state for this branch / PR (typo, wrong repo, never shipped) |
| 3 | still in flight when a bounded watch ended |
| **4** | **state archived — outcome not observable from the store** |
| 130 | interrupted |

Read `4` as *ask the authority*, not as failure: the handback names
`gh pr view <n> --json state,mergedAt`, scoped to that PR. Sending a reader to
look up a different subject would be a wrong terminal rather than no terminal.

This is the consumer-side half of the orphan problem above. The store having no
lifecycle that marks a state terminal when its subject ended by a path Shipyard
never observed is the producer-side half, and it is unchanged here.

### Reading a state: contention is not absence

The per-PR lock is held by a ship worker for its **entire run**, so any reader
that takes it shares the worker's lifetime. `get_scoped` waits on that lock
unbounded, which means a reader of a PR whose worker is **hung** does not get a
wrong answer — it gets **no answer**, for as long as the worker holds it. That is
the shape behind a watcher found polling GitHub for 3 days 13 hours: it was not
looping on stale data, it was parked on a lock.

`get_scoped_bounded(repository, pr, timeout)` takes a deadline and returns
`io::ErrorKind::WouldBlock` when it expires. The distinction is the point:

| Result | Meaning | Correct response |
|---|---|---|
| `Ok(Some(state))` | the state exists and was read | proceed |
| `Ok(None)` | no such ship state | the work is done, or was never shipped |
| `Err(WouldBlock)` | another process holds the lock | a ship worker is running — or hung |

A caller that collapses the last two into "not found" reports a **hung worker as
a finished PR**, which is the same class of false terminal as the archived-state
exit code above. `PR_LOCK_READ_TIMEOUT` is the default deadline (10s).

Note that the unbounded path does not merely answer slowly — it does not answer
at all while the lock is held, so a test asserting that behaviour must drive it
from a thread and assert that no answer arrives, never call it directly.

## Separate recovery-worker lifecycle (not `ShipState`)

The merge steward's semantic exception worker deliberately does not add a
transition to the `ShipState` graph. Its atomically persisted records use a
separate lifecycle:

```text
pending -> running -> escalated
                   -> failed
                   -> triaged     (reserved for a future diagnostics-enabled phase)
pending/running -> superseded  (a newer exact head replaces stale work)
```

The durable identity binds repository, PR, target base, exact head,
deterministic failure fingerprint, and steward policy signature. The receipt
additionally binds the trusted machine-global worker-config signature and
allows exactly one attempt per head in phase 1. The default command only
inspects and revalidates one pending record's live base, head, and complete
failed-required-check set or recorded merge state. Each request carries the
complete structured required-check policy, so a newly failed required check
supersedes same-head work without treating advisory failures as required.
`--apply` may launch the configured read-only
triager and persist its strict JSON result; `--drain --apply` processes at most
the bounded initial snapshot, never an open-ended poll loop.
Pre-claim repository or GitHub failures preserve the unused attempt and write
a bounded deferral timestamp, rotating that request behind untouched pending
work instead of permanently blocking later repositories.
Before the steward publishes a request, its merge-queue, PR, and required-check
revalidation shares one 20-second absolute deadline with bounded output
capture. The deadline starts before the final publication lease is acquired,
so a stalled GitHub process cannot retain that lease indefinitely.

This lifecycle is advisory and cannot advance, merge, discard, or otherwise
mutate `ShipState`. It also cannot write GitHub statuses/labels, rerun checks,
change native queue state, push commits, sign, publish, or release. Timeout,
invalid output, policy/config drift, and quota/provider exhaustion terminalize
as typed failure evidence; valid classifications always terminalize as escalation so
other repositories and PRs continue through deterministic stewardship.

## External dependency matrix

| External                               | Transitions         | Failure class               | Symptom + audit note                                                                                                 |
|----------------------------------------|---------------------|------------------------------|----------------------------------------------------------------------------------------------------------------------|
| `ShipStateStore.save` / `archive`      | T1, T2, T3, T5, T7, T8, T10, T11 | disk full / permission / race | Uses tmp+`os.replace` (core/ship_state.py:342–357). Torn writes prevented. Orphan tmp cleaned on exception path.     |
| `EvidenceStore.record`                 | T3 (via `_record_evidence` at cli.py:4343) | disk full / race | **Does NOT use tmp+replace** — `core/evidence.py:226` writes directly. Phase B: inject disk-full; assert behavior (crash vs. half-written row). Tracked separately from #102. |
| `queue.json` writes                    | T2, T3              | disk full / kill mid-write   | On `main` today, `Queue._save` writes `queue.json` directly (core/queue.py:119). Fixed in PR #105 (`fix/102-atomic-queue-writes`). Phase B should run against main OR the fix/102 branch depending on test timing. |
| `git push`                             | T1                  | auth / network               | Return code is ignored. State can be saved for a branch whose tip isn't pushed — drift check on next resume catches it, but the first run proceeds. |
| `gh pr create` / `gh pr list`          | T1                  | auth / network / rate-limit  | GraphQL rate-limit errors fall back to REST `gh api repos/<owner>/<repo>/pulls`; only auth/network errors or REST fallback failures abort before T1 save. |
| `gh pr view` (idempotency for `auto-merge`) | T5 (no-state branch only) | auth / network | On failure the command falls through to `pr-not-found`. Not reached when the state file is present.                |
| `workflow_dispatch`                    | T2, T9, T10         | 404 / 5xx / rate-limit       | Add-lane: exits before mutation. Retarget: if dispatch fails after cancel succeeded, the old lane is gone and no new lane exists. `ship` path goes through `CloudExecutor` inside `_execute_job`. |
| `find_dispatched_run`                  | T2, T10             | timeout                      | DispatchedRun persisted with `pending-<target>` sentinel. **No backfill path exists.**                              |
| GitHub Actions cancel (retarget)       | T9                  | race / auth / scope / unsupported / not-found | If cancellation is not proven complete, retarget aborts before dispatch with `event=cancel_failed`. Partial cancellation no longer dispatches additively. Whole-run fallback is used only when every active job matches the target. |
| automatic merge governance             | T5                  | native queue unavailable / mutation-identity bypass cannot be disproved / synthetic hook requested in production | Queue-governed branches retain native admission. Classic branches and production uses of hidden synthetic merge hooks return typed `automatic-merge-refused` / `green_automatic_merge_refused`, exit 10, retain state, and perform no merge mutation. REST remains read-only identity fallback only; use a native queue or manual maintainer exact-head merge. |
| SSH backend probe                      | T2 (preflight)      | network / auth / host_key     | Pre-#100: silent hang. Post-#100: exit 3 with classified error inside 10s.                                           |
| `git rev-parse HEAD` (branch/SHA)      | T1, T7              | worktree gone                 | `ship` aborts at cli.py:2582 before drift detection if branch or SHA is unavailable.                                 |

## Bugs discovered by this audit

The Codex review pass turned up four real bugs, independent of the doc's
accuracy. All four have been fixed — regression tests live in
`tests/test_ship_state_machine.py` and run on the dedicated
`state-machine` CI lane.

| ID | Issue | Summary | Status |
|----|-------|---------|--------|
| B1 | [#108](https://github.com/danielraffel/Shipyard/issues/108) | `_ship_terminal_verdict` required coverage check — partial evidence with all-pass values no longer declares a premature verdict. | **Fixed** — `cli.py:_ship_terminal_verdict`. Test: `TestB1_PartialEvidenceCoverage`. |
| B2 | [#109](https://github.com/danielraffel/Shipyard/issues/109) | `--no-resume` now carries forward the attempt counter from `archive_and_replace` instead of resetting to 1. | **Fixed** — `cli.py` ship command `carried_attempt` thread. Test: `TestB2_NoResumeAttemptCounter`. |
| B3 | [#110](https://github.com/danielraffel/Shipyard/issues/110) | `cloud retarget --apply` now replaces the target's `DispatchedRun` row after a successful dispatch. | **Fixed** — `cli.py` `cloud_retarget`. Test: `TestB3_RetargetUpdatesState`. |
| B4 | [#111](https://github.com/danielraffel/Shipyard/issues/111) | `_cloud_runs_by_platform` filters by `requested_ref == sha`. | **Fixed** — `cli.py:_cloud_runs_by_platform`. Test: `TestB4_CloudRunsByPlatformScopesToSha`. |

The `xfail(strict=True)` markers used during Phase B have been flipped
to plain assertions. Any regression that reverts one of these fixes
will fail the `state-machine` CI lane immediately.

## Silent-failure regression tests

1. **Merge success hidden behind cleanup failure.** If `gh pr merge --delete-branch` merges on GitHub but fails while deleting a local branch checked out in another worktree, `auto-merge` must archive ship-state and exit 0 with a cleanup warning, not report `merge-failed`. Covered by `auto_merge_archives_when_merge_error_reports_already_merged`.
2. **Partial evidence PASS (Bug B1).** Dispatch 3 targets, write evidence for only 1 (all "pass"), and compute the verdict. The current Rust implementation returns `None`, not `Some(true)`: `ship_terminal_verdict` requires evidence for every required `DispatchedRun.target`. The regression is covered by `verdict_requires_terminal_evidence_for_all_required_targets` in `src/watch.rs`; keep it as a negative control against premature merge readiness.
3. **Ship-state tmp-write durability.** `ShipStateStore.save` already uses tmp+`os.replace` (core/ship_state.py:342). *Test:* inject an `os.replace` failure; assert the prior file is byte-identical. (Do NOT couple this test to `queue.json` — `Queue._save` uses a different write pattern on `main`; atomicity for that file lands in PR #105.)

## Phase B test plan

For each transition T1–T13, Phase B should land at least:

1. A happy-path test that writes the expected fields.
2. A failure-injection test for every external-dependency row the
   transition touches, asserting the documented recovery behavior.
3. A `touch()` / `updated_at` assertion: writes must move it forward;
   read-only helpers must not.

Plus the four bug regression tests from the table above, and the three
silent-failure regression tests from the list above. Every test should
name the transition it exercises (`test_T5_merge_on_pass_archives_state`
etc.) so failure output maps directly to this doc.

## Phase C — doc-sync hook + dedicated CI lane

Both landed in a follow-up PR:

1. **Doc-sync hook.** `scripts/doc_sync_check.py` + `scripts/doc_sync_map.json`
   enforce that changes to mapped Rust ship-state or command modules
   include an update to this doc. Runs in
   `.githooks/pre-push` (hard fail by default; an explicit
   `SHIPYARD_ENFORCE_PREPUSH=0` is diagnostic-only) and in
   `.github/workflows/version-skill-check.yml`
   as a hard CI gate. Bypass via a `Doc-Update: skip doc=<path>
   reason="..."` trailer on any commit in the diff range.
2. **Dedicated state-machine coverage.** Rust unit tests exercise the
   state-machine transitions as part of `cargo test --all-targets --locked`.
   A failure shows up in the PR status list, so an operator can tell a
   state-machine regression from a cross-platform
   infra blip at a glance.

When you touch ship-state transition code, either update this doc in
the same PR, or record why the update is unnecessary on the tip commit
with `Doc-Update: skip doc=docs/ship-state-machine.md reason="..."`.
