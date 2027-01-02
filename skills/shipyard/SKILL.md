---
name: shipyard
description: Shipyard operations guardrails. Use when working in /Users/danielraffel/Code/shipyard, /Users/danielraffel/Code/shipyard-rust, or /Users/danielraffel/Code/shipyard-macos-gui on parity checks, drift checks, sandbox validation, live Tailscale/GitHub webhook validation, release signing, GUI validation, Pulp/consumer pin cutover, or any go/no-go migration work.
---

# Shipyard

## Durable gate queue

When a committed head cannot run locally, submit it and continue other work.
`shipyard gate submit --repo OWNER/REPO --gate NAME` returns a durable
ticket, publishes a pending ref, and leaves placement to the queue. Read it
with `shipyard gate status TICKET`, wait with `shipyard gate wait TICKET`, or
cancel it with `shipyard gate cancel TICKET`. A queued ticket
is owned work and must not be abandoned because hosts are busy.
If publication fails, repeat submit: it republishes the saved head before
queuing the durable `publishing` ticket.

The daemon ends a silent foreground run or ship only after 24 hours, an empty
related process inventory, and a fresh match of the running job under the queue
state lock. A requested cancel ends as cancelled; unknown validation ends with
an uncertain failure, never a pass.

## Relay stall sentinels are host-qualified

Register a relay sentinel with its fleet host and cmux socket when the agent is
remote. Discovery reads that host's cmux tree over a bounded SSH call. A host
that cannot be reached emits one durable alert and is not treated as an empty
surface list. When a stalled goal names a pull request, re-read that exact head
before deciding whether to notify or record a typed wait for pending checks.

## Gate host admission

Use `shipyard runner gate-admit --repo R --lane L --owner-pid "$$" --json`
from a shell that stays alive until the gate finishes. When admission is enabled
and a slot is granted, run the returned release command from a cleanup trap.

## CI tree receipt lookup

`shipyard receipt check` exits 0 on a matching completed pass. Keep the suite
as the default path in the consumer workflow. Exit 1 means a miss, and exit 2
means the lookup or policy failed. Both cases must run the suite.

## macOS crash reports

`shipyard host-signals install` installs a launchd watcher for
`~/Library/Logs/DiagnosticReports`. Use `shipyard host-signals status` to check
whether the watcher file exists and `shipyard host-signals uninstall` to remove
it. The Pool section of `shipyard fleet-report` shows the local recorded counts
for routed crashes and crashes suppressed by a known fingerprint. Set
`SHIPYARD_HOST_SIGNALS_FALLBACK=host/surface` for an explicit host-wide
destination when a crash cannot be attributed to a live session.

## Detached jobs: `shipyard job`

Start every long script with it, not `nohup` or a bare background command:
`job start NAME [--deadline SECS] [--tell host/surface] -- CMD`, then
`job wait NAME... [--timeout SECS]` or `job status [--json]`. `start` exits 4 when the command could not be started.
`wait` exits 0 when every named job succeeded (`--any`: the first one over), 4 on a failure,
deadline (rc 124) or vanished supervisor, 1 on timeout.
`--tell` messages a cmux surface at the end and starts nothing; it sends in
shadow mode too, but not with `relay.enabled = false`, and another host needs a
`[relay.hosts.<name>]` entry. A killed supervisor or restarted host sends nothing
either; only `wait` and `status` see it. Output is kept and not pruned, so never
pass a secret. Queue jobs (`sy-*`) use `shipyard wait job`.

## File-size ratchet

Use `shipyard gate size-ratchet --base origin/main` as a repository validation
stage when a project wants a hard line-count boundary. Configure it in the
tracked `.shipyard/config.toml` under `[size_ratchet]` with `limit`, `growth`,
`include`, and `exclude`; unknown keys are refused. The gate compares physical
lines in changed text files, ignores binary (judged from content, never
`.gitattributes`) and deleted files, and fails on a new crossing or growth above
the allowance. `--json` prints one document for a completed evaluation,
including `"opted_in": false` when the table is absent (a configuration or
revision error exits 2 on stderr with no document). The base is verified as one
commit, replacement refs and submodule ignore settings are ignored, and a path
that is not valid UTF-8 is refused. Only regular files are measured: a symlink
or submodule is never counted, and one replaced by a file has an empty baseline.

The read-only `shipyard flow owners --alerts PATH --owners PATH` report folds
the alert log by id and checks the `state_since` owner-ledger contract. It
returns exit 1 for ownerless, reopened, or regressed alerts and exit 2 for
unreadable or instrument-blind input. Use `--json` for scoreboard consumers.

Use `shipyard flow status --json` to read the latest PR flow ledger on the
steward host. The command reads local state and makes zero GitHub requests.
See [Flow monitor](../../docs/flow-monitor.md) for budget configuration. An
approved head that is not admitted is reported by the dwell limits instead
(`approved_green_not_queued`, `approved_stuck`).
The same ledger holds the landing alarms, each sent to the repository's lead
once: a PR left the queue without merging (seen on two passes), a draft is still
queued, or nothing merged for 90 minutes with work queued. An ejection
alarm clears when a later pass shows that the removal was intended. `flow status`
shows each one's owner and whether the lead was told. `[flow_monitor] landing_alarms =
false` turns them off, globally or per repository.
An alarm also closes when no pass has observed its base for 24 hours while its
repository was read under another base. The alarms of a repository taken out of
the steward stay open. `flow-monitor-alerts.jsonl` has a line for every repeat of
a repeating alert, so `flow owners` sees that it continues.

`SHIPYARD_OBSERVATIONS=off` (trimmed, case-insensitive) stops automatic queue
shadow/timing, command metric copies, route-shadow receipts, daemon GitHub
imports, and scheduled baseline collection in processes receiving it. Existing
services need environment rollout/restart. It preserves required evidence,
merge receipts, explicit metrics imports/record, and historical reporting;
retention and manual cause/private-corpus collection remain separate.

The gate-cost scorecard can read a bounded historical cause archive with
`--causes-archive DIR`; the report labels that source as archive and keeps
malformed, duplicate, truncated, and unjoined rows visible. This is advisory
measurement only and does not authorize queue or merge actions.
Missing or unreadable `DIR/causes/` exits unsuccessfully with `cause archive
unavailable`; only a readable empty directory can report zero archived rows.
The archive scan keeps its 64 MiB / 500,000-line bounds. Invalid UTF-8 counts
as one malformed row and does not discard later rows. Otherwise valid rows
for another repository are excluded as `archive_other_repo`, not malformed;
`archive_rows` still counts all successfully decoded cause records. Attachment
uses the exact-identity index, without changing duplicate or attempt policy.

## Pre-review predictions are logged, and enforcement is reserved

`shipyard pr --pre-review` and `shipyard pre-review` build the standing
reviewer's packet (its brief plus the three-dot diff), run it through a
provider other than the reviewer's (default `claude -p` while the reviewer runs on Codex), and append one
line per run to `<state_dir>/pre-review/predictions.jsonl`. Report mode is the
default and never refuses: a missing prompt, a crashed agent and an unwritable
log are printed skips. `--pre-review-enforce` exists and stays off. The log is
keyed by `head`, the same key as the reviewer's `verdict:` line. Details:
`skills/ci/SKILL.md`.

Pre-review changes in `src/app/pre_review.rs` are sent in file-boundary chunks
near 400 patch lines. Binary payloads are omitted, files over 200 KiB are
reported as skipped, and all passes share the configured timeout.

## Review pickup is computed, not chosen by the model

Repair lanes can run `shipyard repair-check --pr N --repo OWNER/REPO` before
posting `repaired:`. It reads HOLDs from `shipyard-local[bot]` issue comments, compares
that exact head with the current PR head, and reports each finding as
`ADDRESSED`, `ANSWERED`, or `OPEN`. Use repeatable `--answer ID=REASON` for a
finding that is resolved by an explanation. When verifying a linked HOLD,
pass `--expect-hold-comment ID` to require the check to use that bot issue
comment. GitHub's edit history must show that the verdict is unedited.
The comparison must identify both full object IDs and use the held commit
as its merge base. JSON reports the issue-comment scope, checked comment ID,
and both full object IDs. Check the pushed head separately for formal
reviews. The read-only command exits 1 while any finding remains open, or 2
when the evidence is unreadable or the expected comment is unavailable.

Human-readable `shipyard diagnose` output includes a lane severity line: `STOP-THE-LINE owner=release P0` is reserved for required code failures on jobs that all ran on the configured base branch, including omitted required checks; pull-request, merge-queue, empty-branch, advisory, infrastructure, interrupted, and stale-base cases use `FIX-IN-PARALLEL owner=steward backlog`.

After merging the base into a PR branch, run `shipyard merge-check` (local,
read-only) before pushing: `shipyard merge-check --base origin/main` with
`HEAD` the merge commit. For each file the merge changed relative to the base
that is not one of the PR's own files, it checks that every line the base added
since the merge base is still there as often as in the base (a pre-existing
copy does not count for a new one), that a changed base file or mode was not
reverted, and that a binary file the base changed is kept exactly. Missing base content exits 1 (`base_loss`, with the missing line
count). Extra edits that keep all of the base's lines (`merge_only_edit`) are a
warning, as is a PR file that now equals the base. Exit 2 means it could not
decide (for example a non-merge `HEAD` with no `--pre`).

A scheduled reviewer pass works through the **must-review queue** a script computes before it starts: open,
non-draft, green, and no verdict naming the head, with missed ones first. A 2-minute eligibility tick, which makes
no model call, starts a pass when a pull request becomes reviewable, or queues one follow-up behind a running pass.
Kick a pass by hand only once the checks are green, because the queue skips anything else.
The pass runner lives in fleet-handbook `scripts/pass-runner/` and is installed with its
`scripts/install-pass-runner.sh`. See `docs/automated-draining.md`.

## Unruled tiebreaks

A `TIEBREAK-REQUEST: <ids> | <40-hex head> | <positions>` line on a PR (from the reviewer or the repair
lane) waits for the adversary's ruling, posted as `Tiebreak ruling: <id> | <head> | <disposition>` and
recorded in the adversary ruling ledger. The steward census lists the requests for the PR's current head
that no recorded ruling has answered as `unruled_tiebreaks` (edited comments and rulings without a ledger
row count for nothing; a missing ledger keeps the alert), and `tools/metrics/stall_classifier.py` reports
one older than 2 hours as `tiebreak_unruled` in the `stalls=` summary line and the lead relay, beside any
other stall the PR has. Do not push a fix for that id while the request is open; work the other ids.

## A stalled release build stops itself

The macOS release takes its locked crates from the same run's GitHub-hosted
`vendor-crates` job, digest-checked (`release_build_guard.py seed`; it warns and
falls back to a retried `cargo fetch --locked` only when that archive is
missing), then builds offline, bounded at 20 minutes in
its own step. Notarization uploads once and polls `notarytool info <id>`; the
id is in the job log, the step summary and the `notary-submission-*` artifact.
On a stall
the guard records diagnostics (process tree, `lsof`, `sample`, last output,
keychain state) and then kills cargo; once the guard exits, the next workflow
step uploads them as a `release-build-diagnostics-*` artifact. With
`RELEASE_HEAL_CANCEL_STALLED=true`, `release-heal.yml` also cancels and re-runs
a run whose current step is far past its usual time, and cancels (without a re-run) a
stalled older tag's run that keeps a newer release pending behind the `release` group.
Read that artifact first when a release build hangs.

## The macOS build leg of the release is a health check, not a gate

`release.yml`'s `build` matrix has a `macos-arm64` leg that only proves the unsigned binary builds; it uploads nothing. `sign-and-upload-macos` builds, signs, notarizes and verifies the shipped DMG itself. That one leg is `continue-on-error` and capped at 60 minutes, so a lost self-hosted runner ("The self-hosted runner lost communication with the server", no steps, 10 minutes after assignment) no longer fails `build` and withholds the Linux and Windows assets (v0.516.0). Every other leg, `live-smoke` and the `release` gate still fail closed. Do not widen the exemption to another leg, and read a red macOS leg as a runner-health signal, not a code failure.

## A blocked release messages the lead

A release that is not public, complete and installable 90 minutes after its
version lands, or a bump pull request open longer than 120 minutes, opens one
`release-blocked` issue (`scripts/release_watchdog.py chain`). The steward
tick on m3 runs `tools/metrics/release_notify.py`, which messages the targets
in `tools/metrics/release-notify-targets.txt` over cmux. A host's
`~/.config/shipyard/release-notify-targets` replaces that list. Answer the
message by fixing the step the issue names. The issue closes itself. See
`docs/release-watchdog.md`. A change covered by a merged plugin-only bump
pull request is released; the cadence check expects no tag for it.

## Release bases are not stacks

A pull request on a release base (`[merge_steward] release_bases`, default
`["release/*"]`, or a base a ruleset that names it protects) reads
`blocked_on: release_base:<base>`, never `stacked_on`, and is never told to
retarget to the default branch. Whatever its rules require, the next action
is `owner`, `stop: true`: the coordinator or owner lands the release branch.
The standing reviewer does not review release bases (verdicts are head-bound,
so an approval would survive a retarget); the review wait returns only once a
non-main reviewer path exists (fleet-handbook PR 140, parked).
`shipyard pr --base release/...` prints this before opening and proceeds
without `--stacked-on`.

On a base that requires head approval, a branch opened against the
configured base that carries commits of another open pull request refuses
(exit 2, nothing created) even when that pull request is approved: opened
unstacked, the new pull request would hold the other one at admission
(`carries_unapproved_commits`) until it is approved itself. The refusal offers
`--stacked-on <n> --base <its head branch>` only when the steward could prove
that stack (the parent is open, not a draft, in this repository, and its head
is in the branch's history); otherwise it says why, and the branch drops those
commits or passes `--not-stacked`. `--not-stacked` never waives a held or
unapproved carried commit.

A `ready` snapshot means checks and approval passed for that head. The
steward still checks for commits from other open pull requests at admission.
If it reports `carries_unapproved_commits`, follow the action for the named
pull request. Confirm admission from the queue entry and landing from the
merged commit. On repositories without a queue, verify the merge directly.

`shipyard pr` pushes the branch before it asks `gh pr create` for the PR, so a
failed creation leaves the branch on the remote and no PR. When `gh pr create`
exits non-zero and prints nothing, the error reads `gh pr create failed: process
exited with status N and produced no diagnostic` instead of an empty message
after the colon. A GraphQL rate-limit failure that does print text still takes
the REST fallback. After such an error, check for the pushed branch and open the
PR from it; do not push again. A rerun of
`shipyard pr` at the same head skips the push and the `pre-push` hook by itself.

Before opening, `shipyard pr` warns about any changed text file GitHub gives
no per-file patch for. The fleet reviewer reconciles each file's patch, so an
omission usually blocks its verdict. Generate large files at build time or
split them. `--refuse-no-patch` stops PR creation when the check finds such a
file. An unavailable, capped, or incomplete Compare response warns about coverage.

The same Compare response supplies file counts and additions plus deletions.
`shipyard pr` warns above 4,000 changed lines or 150 changed files.
Split the PR into changes under about 2,500 changed lines each and within the
file limit. Use `--refuse-oversize` to stop before opening an oversized PR;
it also stops when Compare is unavailable, capped, or lacks line counts, since
the limits are then unverified. In `--json`, `review_limits_exceeded` lists the
counts and limits, and `size_check_complete` says whether they were verified.
Compare counts exclude context and diff headers. The check covers only the
line and file limits; it does not measure diff or per-file byte size.

Use `exclude` on a base-declared generated directory to keep hand-written
companion files in the size count and review. A regular file that matches the
pattern can be added beside generated output without voiding the exemption.
See [the generated paths schema](https://github.com/danielraffel/Shipyard/blob/main/docs/generated-paths.md).

## PR stacking and admission

`shipyard pr` requires `--stacked-on <n>` for a non-default base that is not
a release base or an integration base, and the
parent must be an open pull request in the same repository whose head is the
requested base branch. The `stacked:<n>` label is a repair-lane marker only:
the steward's carried-commit guard judges a labelled stack like any other open
PR. Fleet-pass verifies the named parent and head only when deciding whether to
retarget; a forged, stale, closed, or unreadable parent is reported and never
retargeted automatically.

The steward clears a stale `stacked:<n>` label: when PR `<n>` is merged or closed and the labelled PR targets the steward's base, the pass removes the label and reports `stacked_label_cleared=#<pr>`; an unreadable parent or child keeps it. A retargeted head whose required checks never ran reads `required_never_ran` with actor `repair`: the repair lane merges `origin/<base>` once and pushes so they run (the steward does not push; the base change already voided the approval).

## A queue entry may leave its proof to one behind it: `scripts/queue_cover.py`

`queue_cover.decide` is the only place for the rule of when a slow merge-queue proof can wait under `HEADGREEN`. A workflow
that wants it carries the file unchanged and asks it, instead of writing its own waiting rule. "Hold" means that the check stays
pending. Never turn that into a pass by pointing at the covering run: the cover can still leave the queue. Nothing in this
repository calls it. The rules are in `docs/automated-draining.md` ("One proof for a chain of queue entries").

## Autonomy mode: `[autonomy]` and `shipyard autonomy status`

A repository's base `.shipyard/config.toml` may carry `[autonomy] mode = "off" | "shadow" | "full"` and an `epoch`. Absent or malformed means `off`, which changes nothing. `shadow` moves preset knobs left unset to their recording value (today only `mq_stall_recover = "shadow"` on a merge-queue base); `full` acts only for knobs in the compiled `GRADUATED` list, which is empty, so `full` behaves like `shadow`. An explicit key always wins over the mode, and the mode never sets an approval, reviewer, governance or machine-only key.

`KNOBS` in `src/autonomy.rs` classifies every knob into four groups: A safety and restrictions (never lowered), B landing (runs under off), C autonomous acts (a host clamp forces them down), D signals (always run). `shipyard autonomy status --repo OWNER/REPO [--json]` prints, per knob, the group, the explicit value, the mode value, the effective value and its source, from the snapshot the steward's `--apply` pass writes (`<state>/autonomy/<owner>__<repo>.status.json`); it makes no GitHub read. `--all` lists every fleet repository; `--config-file PATH [--merge-queue]` resolves a local config before it merges. Never turn the mode on by hand-editing the base config outside a reviewed pull request. See `docs/autonomy-mode.md`.

The dwell pass pages the configured relay lead for overdue reviewer and
operator states and for author states without an eligible owner route. It
trusts an active local registration with a surface. A PR body marker can
route an author notice when the head branch belongs to the repository and
the configured cmux route answers. Set `page_lead_from_level` in
`[auto_merge.dwell]` to choose the first level to page. The default is 3.
Set it to `0` to disable direct paging. See the
[overdue pull request behavior](#overdue-pull-requests-and-what-lands-next-shipyard-overdue-shipyard-next)
for delivery and retry details.

Before arming or enqueuing, the steward reads the live merge queue and
replays its heads in queue order with `git merge-tree`. The result is checked
against a fresh queue read before admission. A conflict reports the blocking
PR and paths, and the next steward pass reevaluates the candidate. A
`deferred_queued_conflict:#N` row says to wait: do not push or merge the base
while #N is queued. `deferred_base_conflict` says to merge the base once. The replay
uses one bare clone per repository, `<state dir>/merge-replay/<owner>/<repo>.git`.
A damaged clone replaces itself. An empty queue uses GitHub's proposed merge
commit when its parents match the current base and candidate head. GitHub can
leave that commit on an older base for hours after the base moves; the
steward then replays the candidate against the live base itself. A replay
that cannot run keeps the PR at `waiting_base_mergeability`, never admitted on
the stale answer. Its error, `merge replay gave no answer:`, names for each
attempt the git step, its time and git's own words. A timeout at `Receiving
objects` points to the network, one at `Resolving deltas` to a host short of CPU.

The steward checks the native-arm backstop before probing lead routes. It
handles at most five pending pages per repository per pass, giving pages
that have yet to be probed priority over retries. Probes and sends share
the pass deadline. Both senders check the PR head and base branch. A base
stall notice also checks the incident's base commit. The steward persists
the pending page before reserving the send in the shared state directory.
A restart can retry an unreserved page. A lost acknowledgement keeps the
attempt reserved. The relay rebuilds legacy queued notices from a current
steward row and sends dwell notices separately from ordinary events. A
definitive lead route failure lets an author notice use the relay fallback
chain. An owner record sends a notice to the relay only while one runs on the
steward's host; otherwise the lead is paged. The steward appends one row per new escalation and updates its route
in place if an owner takes it.

A relay address of the form `<host>/role:<name>` (name `[a-z0-9_-]+`) is resolved at send time when `relay.role_resolver` names an external command that maps a role to a current delivery target. Shipyard runs `<command> <name>` through the host's route, takes trimmed stdout (stderr is ignored on success, and a target starting with `-` or `role:` is refused), and hands it to the normal delivery path. It never caches the target across passes. A non-zero exit, an unset resolver or an unsafe target is a `page_undelivered` with the reason; there is no fallback to an older address.

A relay error that says "no cmux socket on HOST knows this surface" means every cmux socket there answered `Surface not found`: the session is over. "could not check this surface" means one did not answer (ssh down, cmux restarting, a timeout), so the session may still be running. Check it before you redo its work.

The overdue feed (`dwell/overdue.jsonl`) is append-only, so a crash between the feed write and the ledger save replays the same escalation on the next pass. `append_feed` reads the feed first and skips a row whose repo, PR, state, head, `entered_at` and level already appear (`entered_at` is compared as RFC 3339 so the `Z` and `+00:00` spellings match); a new level, head or dwell episode is a new line.

The off switch is a host clamp, on the steward host: `shipyard autonomy off --repo OWNER/REPO --reason "..."` (or `--all`, which also writes the fleet clamp `_all` so repositories added later start clamped) writes `<state>/autonomy/<owner>__<repo>.clamp.json` and a row in `switch.jsonl`, with no GitHub read. From each repository's next steward pass, every group C act is forced to shadow, report, dry-run or off, explicit base keys included (`flake_requeue = "apply"` reads as shadow, `environment_requeue` as off, `--infra-rerun` as shadow); groups A, B and D are untouched, so the sweep, the disarm, holds, landing and signals keep running. The steward re-reads the clamp before each dwell act and each removal, cancel and re-enqueue write (including the `--arm-unqueued` re-arm of an ejected head); infra and transient re-runs keep the pass-start read, and reads that settle an unknown outcome always run. `off` and `resume` run only on the host `[merge_queue] mutation_machine` names and exit 1 elsewhere. Deleting the file does not lift it (the steward binds it at the highest base epoch it has read, never on a pass that read no epoch, and reports `autonomy_clamp_missing`); `shipyard autonomy resume --repo OWNER/REPO --reason "..."` (`--all --yes`; alias `clear`) lifts every manual clamp in that scope, and a higher base `[autonomy] epoch` lifts any. `off` and `resume` hold an exclusive `switch.lock` in that directory, so they never interleave: an `off` sent during a `resume` waits for it and stays in force. A malformed clamp means off. For a repository whose base mode is not off, an open issue labelled `autonomy:off` clamps the pass too. Never use `fleet-repos.txt`, `merge-queue hold` or booting out the tick as an off switch: they stop the sweep and the reviewer. Release workflows and tartci host agents are outside the clamp.

## Open security findings: `shipyard security`

`shipyard security [--repo O/R]... [--fleet] [--json]` reads open Dependabot and
code-scanning alerts, broken or stale scan configurations, and OSV results for
the pins in `tools/deps/manifest.json` (`docs/security-report.md`).

- `[security.delivery] enabled = true` (machine-global) makes the daemon save
  each host's own result under `<state>/security/`; `--last` prints counts from
  it without any network read. It never exits 0 on a missing, old or partial
  result.
- Only the `[merge_queue] mutation_machine` host sends news to the relay lead,
  counts only; `--deliver --dry-run` shows what it would send and why not.
  Nothing is marked told until the relay takes the message. Findings still open
  `remind_days` (7; 0 off) after the last taken message get one reminder.
- The output is private. Never paste it into a public issue, PR, comment or
  commit message, and do not add a path that posts it to GitHub.
- Exit 10 means something is open, 9 means it could not check everything, 0
  means every source was read and nothing is open.
- `unavailable` is not zero, and an OSV "no advisory found" is not "safe".
- After three failed OSV requests in a row the rest of that repository's pins
  are not asked; they are failed lookups, so the source reads `partial`.
- Scan health covers `--history-days` (14) of analyses; a configuration silent
  for longer is not listed. It is `partial` only when the page limit runs out
  first.

## Overdue pull requests and what lands next: `shipyard overdue`, `shipyard next`

On a base without a required `review-verdict` check, a green head can still
read `held:review-verdict`. Follow the HOLD link in `next_action`.
`no_verdict` means the head is waiting for a reviewer.
`approval_unread` means the wait will retry the verdict read.

`shipyard wait pr --state actionable` shows a one-hour repair deadline when its
next action names a dated review HOLD on the current head. After the deadline,
the action starts with `repair-deadline-exceeded`. When opening a PR against the
default branch, `shipyard pr` warns about these overdue HOLDs on open PRs from
the same session. The open-PR advisory shares a 15-second GitHub read budget
across listing, deadline checks and fold suggestions. It reports when either
scan leaves matching PRs unchecked. Follow the existing CI, stack and release guidance for those
cases.

`shipyard fleet-report [--format md|json] [--hosts-file PATH]` combines the
steward's per-repository snapshots into one read-only page. It lists all PRs
from current snapshots, owner-only actions, and per-repository counts. The
optional hosts file is a JSON array of `{ "host": "...", "status": "..." }`;
host collection stays outside Shipyard. Missing local pool, tick and host
sources are shown as unavailable, without failing the report. Older snapshots
without full fleet rows are marked incomplete.

Before guessing what to work on, read the steward's own answer:
An `enqueue_refused:` next action quotes GitHub's refusal and names the repair; when a required status check is expected, make the newest run report that check and correct the workflow. Two consecutive refusals of an approved, green head raise one lead alert per message through the existing flow monitor relay, up to eight delivered messages per head, even if GitHub names a passing condition. The steward retries on each pass without changing who admits the pull request.
`shipyard next [--repo R] [--json]` lists the five pull requests closest to
mergeable (stack bases first, then approved green, approved pending, green
needing review; a stack base must itself be approved to rank first), each
with the single thing it needs; `shipyard overdue`
lists every pull request past its `[auto_merge.dwell]` limit with its owner
route and any act taken. Both read the snapshot the steward's last `--apply`
pass wrote and print its age; neither costs GitHub API budget. The steward
takes only contract-allowed acts (re-run a stale `review-verdict` after a live
gate read, dispatch a never-ran required check from the base's
`[auto_merge.dwell.dispatch]` map, evaluate an overstayed approved head first,
alert once per (pull request, head) on an approved, required-green pull
request it manages, not parked with a hold label, that it has not merged or
queued 60 minutes after it was first eligible at that head (`approved_stuck`, naming the
`blocked_on`; to the owner or repo lead through the relay, and as a drain-watch
page and issue),
and alert once per unchanged base head when an approved required-green PR is
waiting (`base_stalled`, default 60 minutes; set
`[auto_merge.dwell] base_stalled = 0` to disable), naming the oldest eligible
PR and any failed merge-group job already present in the census,
retarget a stack whose parent merged from its exact base branch), each after a
live re-read of the pull request, at most three per pass, once per pull
request, state and head, and ships them in `shadow` until the base sets
`act = "apply"`. It never
touches a DIRTY or held head and never arms. Gotcha: stacked pull requests are
seen only through the open-pull-request listing the carried-commit check reads
in the same pass, so a pass with no admission candidate holds stacked entries
(`stack_listing: not_read_this_pass`) rather than reading GitHub again. Full
reference: `docs/automated-draining.md`, "Dwell-time limits".

For a `held:review-verdict` row, the dwell snapshot reports the age from the
verified HOLD posting time (`since_source: hold_posted`). A ledger first
sighting uses `hold_first_seen` and does not start the repair clock.
`hold_age_max` and `holds_over_60_no_push` appear on each repository. Fleet
rows carry `hold_age_minutes`, `hold_push_since`, and `stale_hold`.

A different observed head counts as activity. A newer
`repaired: <what> at <sha>` comment naming the held head counts when it comes
from the PR author or a verified direct claimant with readable expiry.
GraphQL edit history must confirm that the marker and any direct claim used
are unedited. Timing-only evidence leaves `hold_push_since` null and excludes
the row from `holds_over_60_no_push`.

After 60 minutes, fleet and overdue views give push instructions only when
the open PR's live head matches a bot issue-comment HOLD with parseable
findings and GraphQL confirms the comment is unedited. For a formal review,
an edited comment, or missing evidence, verify the original HOLD before
deciding what to repair.
Use `shipyard repair-check --expect-hold-comment` when the guidance cites it.
Check the pushed head for newer HOLDs, including formal reviews, before
commenting. After 120 minutes, drain-watch includes the instruction from the
marked overdue row. Snapshot readers retire cached HOLD instructions after
30 minutes or when the timestamp is unreadable or in the future.

### Per-repository CI-health overdue rows

Each steward tick also probes the default branch for a billing-block annotation
(`ci_billing_blocked`) and for queued jobs older than six hours targeting a
self-hosted label with no visible online runner (`ci_queued_forever`). The
probe is bounded and fail-soft: unreadable annotations, jobs, or runner
inventory are logged and produce no alert; a runner inventory 403 is recorded
as unknown. Active conditions are deduplicated by repository and condition,
cleared when the next tick no longer sees them, and newly seen rows are added
to the same steward overdue feed.

## Routine release-movement acts: `shipyard advance`

Do not ask the owner, and do not hand-type `ghapp` writes, to release a hold
or retrigger a stale merge ref. `shipyard advance OWNER/REPO#N
--release-hold [--decision REF]` removes `shipyard:no-auto-merge` only when
every required check is green at the exact head, the steward's own gate
counts an exact-head APPROVE (a review on that commit, or a `ghapp`-stamped
verdict), and every `hold-condition:` line in the comment that added the
label is met (`merged OWNER/REPO#N`, `after <RFC 3339>`, `approved`,
`green`), or `--decision` names a `DECISIONS*` file that names the pull
request. `--retrigger --reason "..."` closes and reopens only an open pull
request that is not queued or armed, has no live `repair-claim:`, and whose
required runs reported at the exact head with none still running. Both
refuse a pull request the caller authored or approved, read everything again
before writing, exit 1 naming the failed condition (2 when a fact is
unreadable), and post one audit comment plus one `advance.jsonl` line per
act. `--dry-run` changes nothing. When writing a hold, name its conditions
as `hold-condition:` lines so it can be released this way. Gotcha:
`pr-close-guard` refuses every retrigger until the guard change proposed in
`docs/advance.md` lands; the refusal changes nothing. Defect dequeues keep
their own path. Full reference: `docs/advance.md`.

Closing a superseded PR needs no owner override when a merged PR names it:
`pr-close-guard` accepts a diverged PR if a merged PR on the same base has a
`Supersedes #N` or `Replaces #N` line in its body, its merge commit is on the
live base, and its tree holds every path the PR head changes. Put that line in
the successor's body before closing; a label or title alone proves nothing.

An approved P refused as `carries_unapproved_commits:#Q` because it replaces Q
is cleared by closing Q. Label Q `superseded`, comment `superseded by #P` on it,
then `ghapp pr close Q`. The guard allows it only while Q's head is in P's
history (compare API), P is open in the same repository with its own head
branch, and `queue-arm-guard` finds an APPROVE naming P's exact head; a carried
approval does not count.

When the change reached the default branch by a direct commit, comment
`Content landed in commit <full 40-character sha>` on a line of its own, then
`ghapp pr close N`. The guard allows it only while that commit is on the live
base, is later than the commit the PR started from, and holds the PR's whole
change: added lines as unbroken blocks, removed lines and deleted files gone. A
PR that different newer text replaced does not pass. Rules:
`docs/superseded-close.md`.

An issue endpoint also aliases pull requests. A PATCH to
`repos/<owner>/<repo>/issues/<number>` with `--input -` is therefore checked
against the pull request endpoint first: plain issues are allowed, while a
pull request alias remains guarded. A PATCH to `pulls/<number>` with stdin is
still refused because its body cannot be inspected before `gh` receives it.

## Cancel a run and keep it cancelled

`shipyard cancel-runs OWNER/REPO#N --reason "<text>" [--run ID]` records
the cancellation on the current head. Omit `--run` to select eligible waiting
runs. The steward leaves marked required checks in `deliberate_cancel`.
Run `shipyard cancel-runs OWNER/REPO#N --lift` to lift the marker and rerun a
matching cancelled attempt. Use the fleet App for these commands. See
`docs/deliberate-cancel.md`.

## Structured holds lift themselves: `shipyard hold`

Do not place a `shipyard:hold` by hand when you know what ends it. `shipyard
hold OWNER/REPO#N --until <cond> --reason "<text>" [--placer ID] [--dry-run]`
adds the label, turns off auto-merge, removes the PR from the merge queue,
confirms it, and posts one marker comment, `shipyard-hold: until=<cond>
reason="<text>" placer=<id>`, through the steward's GitHub client. Use it to
stop a queued PR: converting to draft does not dequeue. It succeeds only after
a new non-merge queue removal with the PR still open; exit 1 with `NOT
stopped` means it may still merge, or did. `--until head-changed` fits a plain
stop; `--until released:<owner/repo>@<tag>` waits for a published release (a
tag or a draft does not count). A row with `check_reason:<cond>` has a met
condition and a reason that names another PR: decide it by hand. A `manual` queue removal while `shipyard:hold` was on is not counted as an
ejection. Hold label events are read in a window of their own, the PR's last
100 label events; a removal with no hold label in that window still counts.
Conditions:
`merged:OWNER/REPO#M` (lift once #M merges into its default branch),
`closed:OWNER/REPO#I` (lift once the fleet App closes issue #I, for work with
no PR yet; a person's close does not count),
`head-changed[:SHA]` (lift once the head moves; no SHA means the live head,
and a SHA that is not the live head is refused) and
`superseded-by:OWNER/REPO#M` (report-only: `would_close`, nothing is
closed). Each steward pass lists the held pull requests once, rereads one
only when its `updatedAt` moved or 30 minutes passed, and records
`structured_hold` on the row (`kind` manual or structured, the condition,
`outcome` such as `would_lift:<cond>`); the m3 summary line adds `holds=`.
`shipyard hold` and its comment say whether anything lifts the hold in that
repository: read that line, since under `shadow` you remove the label by hand.
It refuses a reason that names another PR than `--until`, because only `--until`
is checked; `--only-this-condition` confirms the condition.
`[auto_merge] structured_holds` is `shadow` by default and `enforce` lifts
(audit comment, then label removal, under the mutation guard, at most 5 per
pass, terminal after 3 failed attempts). Only a trusted comment outside a
code block, not minimized, posted no earlier than 15 minutes before the label
was last added and not before it was last removed counts; the newest such
marker decides, and a newer malformed one makes the hold manual. A label with
no marker is a manual hold, as before. Full reference:
`docs/structured-holds.md`.

`held_record_pr:` on a row is no fault: a PR that changes only ledger files waits until no other entry is queued, at most `max_wait_minutes` (`[merge_steward.record_hold]` in `docs/automated-draining.md`). Do not enqueue it by hand; `release-needs-records` lets it through.

## An empty diff is never admitted: `empty_diff`

The steward refuses a pull request that has commits but changes no files against its base (GitHub
changed_files == 0 and commits > 0). It reports `blocked_on: empty_diff` with the next action: a repair merge
probably dropped the PR's changes, so restore them from an earlier head or close the PR as superseded. On
2026-11-18 repair merges emptied four PRs (Pulp #12547 and #12549, skia-builder #63, v8-builder #71) that
would otherwise have merged as no-ops. Unknown counts never block; only an observed 0 with commits does.

## Derived-file drift: `shipyard apply-derived`

When a pull request is red only because a derived file is stale (Pulp's
`script-test-inputs-drift` or `changed-surface-script-families-drift`) and CI
uploaded the expected files, the steward's next action reads "Derived-file
drift only: run `shipyard apply-derived --pr N --push`". Run it in a clean
checkout at the pull request's head. It downloads the artifact from the newest
failed run at that head, accepts only regular files inside the base branch's
`[derived_files] paths` allowlist, commits `chore: apply CI's expected derived
files from run <id>` with the tip's gate trailers carried, and pushes. Without
`--push` it is a dry run that writes nothing. It uses only a failed run of
that pull request (not another PR from the same commit), refuses a moved head,
a dirty tree, a fork, a non-default base, symlinks, `..` and non-ASCII names,
and refuses (exit 1) when the artifact already matches the checkout: that
drift needs a deletion or a regeneration. It runs no repository code. Full
reference and the Pulp gaps: `docs/apply-derived.md`.

## The fleet status page publishes itself

The m3 steward tick runs `shipyard fleet-report --publish-issue "$SHIPYARD_FLEET_REPORT_ISSUE"` after each pass
when that variable is set. The issue body opens with an Invariants section: every violated invariant fleet-wide
(no owner, over SLO, empty diff, approved_stuck, base_stalled, ci_* and any other overdue kind), or "All
invariants hold". Read that issue before polling GitHub for fleet state; it is rewritten only when it changes.

## Stale merge refs: `stale_merge_ref`

An approved pull request whose required checks went red on a test merge
commit that no longer exists reads `stale_merge_ref:<contexts>` (actor
`steward`): each red run is a `pull_request` run of the head whose tested base
is not the base of the current `merge_commit_sha`, and the same contexts are
green on the base tip. A red on the current merge ref never reads it, however
old; BEHIND and DIRTY never do. Do not push to "refresh" it and do not close
and reopen it by hand: the dwell pass runs `shipyard advance --retrigger` for
it, at most once per head ever. An act outcome `retrigger_blocked: guard`
means pr-close-guard refused the close and nothing changed. Full reference:
`docs/automated-draining.md`, "Stale merge refs".

## Durable work-item contract

Shipyard's existing ShipState/lease/receipt primitives are the source of
durable intent for work started by independent Claude or Codex sessions. Each
item has a canonical identity, protocol/capability version, checkpoint, owner,
and fencing epoch. Register before claiming; checkpoint before handoff; after a
process or host failure, rediscover from shared state and claim a new epoch.
The previous owner must be fenced before any conflicting mutation. GitHub
remains authoritative for PR, review, check, merge-queue, and release state;
Shipyard records intent and ownership only. Autonomous cross-host takeover is
not enabled until real concurrent-reconciler and lost-acknowledgment tests
prove idempotent, authorized recovery.

The store rejects corrupt or unsupported records rather than treating them as
absent. Claims and checkpoints use expected state versions, verify the worker
capability, compare idempotency keys on replay, and reject checkpoints after
lease expiry. These are local safety guards; authenticated cross-host identity
and takeover still require a separate reviewed boundary and failure canary.

A work-item record in `running` confirms a store transition. Check the
execution supervisor's live worker receipt before counting it as dispatched.

Metrics imports preserve exact-head safety when GitHub omits a workflow run's
pull-request list: `pull_request` and `pull_request_target` runs may use the
commit-to-pull-requests API, but zero or multiple matches remain unknown.

`metrics repeated-work-cost` exposes read-only superseded-job runtime from the
authenticated queue timing table within its explicit `--since` window. It
counts each distinct superseded job once, reports clean versus
uncertain/cancelled/unmatched coverage, and never treats survivor runtime as
savings. It never turns this evidence into a queue or merge decision.

`metrics review-quality` is a read-only scorecard of reviewer verdict quality (rounds,
repeat findings, HOLD-after-HOLD, size buckets) over merged PRs in a `--days`
window. It counts verdicts only from the trusted bot signers, pages every
comment and PR list, and fails instead of returning a partial read.

The producer-side merge-receipt export supports an explicit `--stdout` stream
mode for a governed transport. It emits canonical JSONL receipt records only;
`--file` remains the atomic handoff mode, and `--stdout` cannot be combined
with `--file` or `--json`.

The failure-learning observer is intentionally independent of baseline
collection. On macOS, use `scripts/install_cause_observer.sh` to render a
per-user launchd job that runs the read-only `shipyard cause record` pass on a
bounded interval. The installer is dry-run by default; use `--install` only
after reviewing the rendered plan. Machine-global auth is used by default; a
checkout with an untracked `.shipyard.local/config.toml` can be selected with
`--cwd`. The observer writes only its append-only local archive and never
arms, enqueues, merges, or posts GitHub state.

The read-only `queue-digest` surface reports `queue_idle` and emits
`merge_queue_idle_with_pending_work` for an armed-but-not-enqueued PR, or the
separate `merge_queue_idle_with_green_unarmed_work` handoff alert for a green
unarmed PR. These are alerts for the queue owner, never mutation permissions.

`shipyard queue triage|prioritize|resume` drains a backed-up pull-request CI
backlog: cancel runs that cannot land at their head, move the fix for a red base
ahead of other pull requests' waiting jobs, and later re-run what was cancelled
from the restore ledger (`<state_dir>/queue-drain.json`). It never touches
merge-group runs, push runs, or any run of an enqueued pull request, never
cancels a run with a job in progress when prioritizing, and mutates only under
the merge-queue mutation guard. The default play is in the `ci` skill under
"Draining a GitHub CI backlog".

## Local execution queue writes

An idle supervisor tick may read `queue.json` without changing its modification
time. The queue's locked mutation helpers save the file only when the serialized
job list changes. An empty pending cancellation request skips the queue read.
A nonempty request can still save the file if it trims terminal jobs, even when
no pending job matches.

The supervisor reads the git state of a waiting job's checkout one minute after
the last look, then after twice that wait, up to ten minutes. When it has no answer
from GitHub about each waiting job, and for a running job, it looks after 30 seconds.
A job that is added, changed or about to start gets a new look at once, so a merged
pull request can stay in the list for ten minutes, and its job still does not start.

A ship job starts only when GitHub answered for that job within the last 45
seconds. Without an answer it is asked again every 30 seconds, and after two
minutes the job starts all the same, so an outage of GitHub delays a start and
does not stop it. A merge that was found while another process held the queue is
kept, and its job does not start. Run jobs do not wait for an answer.

## Local commands that cannot start are deferred

The local executor treats exit 75 (`EX_TEMPFAIL`) as a start deferral, because
the command did not run. The queue retries it after the configured delay and
records the first deferral time. Once `ship.did_not_run_limit_secs` elapses,
the target fails as `INFRA` with the command, deferral count, and elapsed wait.
Any command result clears that limit, while host-pool lease deferrals retain
their existing behavior.

## Webhook repository identity

Webhook registrar repository keys are canonical lowercase `owner/name` values
(surrounding whitespace is ignored). Mixed-case callers therefore reuse the
same persisted registration and can unregister through any casing. Registrar
changes must be committed and pushed to the same PR branch so Shipyard validates
one exact head; do not create a parallel PR or mutate webhooks manually.

When updating a durable friction report, reconcile its landed commit, PR, and
release status in the same change; do not leave historical "local/unpushed"
claims after the implementation has merged.

## Webhook drift: compare, never cache

A successful registration is a statement about the past. Nothing in GitHub
notifies the daemon when the hook it registered stops being correct, so a local
record saying "I registered URL X" can outlive the fact by an unbounded period —
and it did: a host's tailnet name changed (Tailscale re-registers a duplicate
node under a `-N` suffix and the old name stops resolving), the hook kept the
dead name, and every delivery failed to connect for a long time with no symptom,
because nothing consumed the feed.

- `shipyard daemon reconcile [--json]` compares the URL this host intends
  against the URL GitHub holds, plus recent delivery health. Exit codes: 0 in
  sync, 1 warn, 2 alarm, 3 blocked on a human action. Use it before concluding
  a daemon is healthy from `daemon status` alone — status prints what the daemon
  INTENDS, which was correct throughout the outage.
- `daemon status`'s repo line is an ADVERTISEMENT, not a working set. `--repo`
  on `start`/`run`/`refresh` only controls what the status endpoint advertises, so
  status prints `advertises=` and start/refresh say "advertising N repo(s)". An
  unresolvable slug there is cosmetic and can persist across restarts; judge what
  a host actually serves from `shipyard runner fleet-status`, never from this line.
- A registration believed good is re-asserted on a schedule
  (`WEBHOOK_REVERIFY_INTERVAL`). Do not "optimize" that away by suppressing the
  re-check after a success; the suppression is the bug.
- An unreadable identity is never "no drift". The Tailscale CLI is not on a
  non-interactive PATH, so `command -v tailscale` returns empty on a healthy
  host; the binary is resolved from explicit candidate paths and a failure to
  read `.Self.DNSName` is reported as an alarm, not as agreement.

## A webhook 403 has three causes and only one is a credential

`PATCH`/`POST` on repository hooks can return HTTP 403 for three unrelated
reasons, and they need opposite responses:

| GitHub says | Actually means | Who fixes it |
|---|---|---|
| `Resource not accessible by integration` | App installation lacks `repository_hooks` | a human, in the App's settings |
| mentions `admin:repo_hook` | classic token missing a scope | one `gh auth refresh` |
| `Bad credentials` / 401 | the credential is dead or anonymous | rotate or re-auth |

`RegistrarError::AppPermissionDenied` is the first; do not fold it into
`AuthDegraded`. Reporting a permission fault as a credential fault is what drove
the external daemon-health watchdog to clear token caches every five minutes
against a credential that was working fine.

## A webhook 400 is the receiver, and it is logged

The daemon answers a delivery it cannot read with `400 bad request`. An
accepted socket inherits `O_NONBLOCK` from the non-blocking listener on macOS,
so a reader that trusts `set_read_timeout` refuses any delivery the tunnel
forwards in more than one write (headers and body usually arrive separately).
`read_webhook_request` therefore switches the stream back to blocking mode and
reads to the end of the headers, then exactly `Content-Length` bytes, under one
deadline. Every refused delivery writes one `rejected webhook delivery <guid>
(<event>) with HTTP <status>: <reason> [body <received> of <Content-Length>
bytes]` line to `daemon/daemon.log`; match that GUID
against the repository's hook delivery log. A quiet `daemon.log` is normal on a
healthy host: registration failures were the only other routine writer.

## Never take the std stderr lock off the main thread

`app::run` holds `io::stdout().lock()` and `io::stderr().lock()` for the whole
command, so in a long-running command such as `daemon run` any other thread that
locks stderr (including `eprintln!`) blocks forever. A webhook listener that
logged its first refused delivery that way stopped accepting connections, and
GitHub recorded HTTP 502 for every later delivery. `app::run` now passes unlocked
handles, `writer_domain_lease::write_stderr` writes through a duplicate of the
stderr descriptor, and the webhook listener hands refusal lines to a logger
thread with `try_send`, dropping and counting a line rather than ever waiting.
Keep `run_never_holds_the_process_stdio_locks_for_the_command` and the
`webhook_listener_keeps_serving_*` tests passing.

A Sandbox E2E canary with an empty `guardian.log` either was never spawned or
hung in a child: launchd can defer a RunAtLoad (speculative) launch indefinitely
on a busy host, so the workflow kickstarts the guardian after bootstrapping it
and always boots out its label at the end. See the ci skill for the
`launchctl print` signature. The guardian now logs each lifecycle step, flushed,
so an empty log means it never ran. A wedged filesystem (m3, 2026-10-20: a stuck
CoreDevice DeviceFS mount) holds any `lsof` that stats it in uninterruptible
wait; the guardian therefore runs `lsof -b` and matches the writer-domain lock
by device and inode itself, abandons a child that survives SIGKILL
(`_run_bounded`) and still writes its receipt, and the workflow's
`wedged_mount_preflight.py` step refuses a host whose mount-point `stat` does
not answer, before any lease exists.
Another run's leftover canary registration, or a concurrent canary, lands in
the guardian receipt's `launchd_recovery.warnings`, never in `errors`, so it
cannot fail an unrelated run.

The macOS Sandbox E2E job proves it is on M3 by the tartci fleet profile's
`[host] id = "studio"`, never the live hostname, which macOS changes on a
Bonjour name collision (`Daniels-Mac-Studio-m3-4.local`). See the ci skill.
It runs only for a push or workflow_dispatch of `refs/heads/main`, never for
a pull request or another ref (`is_trusted_sandbox_event` in
`scripts/ci_matrix.py`), on runs-on `["self-hosted","shipyard-sandbox-m3"]`:
the owner runner `Shipyard-studio-02-sandbox` (or `Shipyard-studio-02` before
its split), whose job-started hook enforces the same rule on the runner.

A quiet `daemon.log` during a Sandbox E2E run is expected: the sandbox audit
holds the writer-domain lock exclusively, so `write_stderr` waits up to 30s
for its shared lease and then gives up. The webhook listener never waits on
that (lines go to a logger thread), and a line the logger could not write is
counted onto the next one as "earlier refusal lines lost".

## Stale webhooks: `shipyard daemon prune-webhooks`

Hooks outlive their daemon when a host is renamed or retired, when a daemon
stops advertising a repository, or when a clean-shutdown delete fails. Do not
delete them by hand: run `shipyard daemon prune-webhooks` (a dry run by
default; `--apply` deletes and drops matching `registrations.json` records).
It prunes only this host's hooks on repositories its running daemon does not
advertise, and peer hooks whose endpoint has answered nothing but gateway
failures (502/503/504 or no connection) either for 24h, or at least five
times on a host name that is no longer a tailnet node. Only fleet hosts
(this host's tailnet domain) are ever judged: a daemon-shaped receiver
anywhere else is kept however long it fails. A peer answering 400/401/404 is
alive and is never pruned. GitHub's own `500 ... giving up after 1
attempt(s): ... EOF` record means no daemon answered (a relay that will not
hand the connection over) and counts as unreachable, not as a refusal. A pruned host's daemon re-creates its hook at its
next start or reverify pass, because a 404 on the recorded hook drops the
binding and registers afresh. The advertised set is only trusted from a
running daemon on the same Shipyard version as the command. Each host can only judge its own
hooks as unadvertised, so run it on every daemon host.

## Daemon IPC subscribers lag; they are never evicted for being slow

An accepted Unix socket inherits `O_NONBLOCK` from the non-blocking IPC
listener on macOS, exactly as the webhook TCP socket does, so the accept loop
puts every client back in blocking mode. Without that, the per-client writer
hit `WouldBlock` on the first full socket buffer and dropped the subscriber,
and every `shipyard wait` silently fell back to polling. A subscriber whose
queue is full is now marked lagged: its events are dropped, one
`{"type":"lagged"}` frame goes out when there is room, and the wait client
re-snapshots on it. Replies to a client's own requests wait for room rather
than closing it. Keep
`subscriber_survives_a_webhook_burst_while_draining_a_full_replay_slowly` and
`daemon_lagged_notice_triggers_an_immediate_re_snapshot` passing.

## App installation tokens are cached per process, in memory

`token_command` tokens (the `ghapp token` App installation tokens) are cached
in one process-wide map keyed by the expanded helper argv, so a daemon that
builds a fresh `GhClient` per call mints once per repository per hour instead
of once per API call (20 listings: 20 mints became 1 on m3). Nothing is
written to disk and `TokenResolution`'s `Debug` redacts the token. A cached
token is replaced 5 minutes before its `expires_at` (never later), and a
token inside that window is used once but not cached. An HTTP 401 from GitHub
in the registrar and wait paths drops the cache entry and retries once with a
fresh mint; a second 401 surfaces. `daemon status` reports
`gh_token_cache.mints` and `.hits`. Repository slugs are case-insensitive on GitHub:
the cache key lowercases the slug (the helper still receives the caller's
spelling), and `shipyard wait` event filters compare the payload's
`owner/Repo` case-insensitively, so a lowercased remote still wakes on its
webhook events.

## Steward reads mint their own token and never spawn `gh`

Off by default (`[github.reads] transport = "gh"`). m3 canaries it with
`transport = "inproc"` in its machine-global config. The default flips once
canary passes show `api_calls.fallbacks` empty and the read probe matches.
When on, the steward's reads (`src/github_read`) do not spawn `gh`, so the `ghapp`
wrapper never re-mints for them. Shipyard parses the canonical
`[github.auth] token_command` (`[WRAPPER, "token", "--app-id", ID,
"--private-key", PATH, "--repo", "{repo_slug}"]`, optional
`--scope-repository`). Any other shape keeps every read on `gh`. It checks the
key exactly as the helper does: a regular file, mode 0600, owned by the user,
in a 0700 directory. It signs the App JWT in process, looks up
`repos/R/installation`, and mints. The token stays in memory (`Zeroizing`,
with `Debug` redacted) until 5 minutes before it expires. A 401 re-mints once.
A refused credential sends that repository's reads to `gh` for 60 s.
Gotchas:

- Parity is gh's *printed* shape, not GitHub's. For `pr view`, a bot author
  is `app/<login>` and a pending check has conclusion `""` and completedAt
  `0001-01-01T00:00:00Z`. A status context reports `startedAt`, and a head
  with no checks is `[]`. Changing a field set in a steward `pr view` means
  adding it to `PrField`, or that read silently goes back to `gh`.
- A new steward read is in process only if it is a bare `gh api repos/...`, a
  read-only `gh api graphql`, or a supported `pr view`. Adding `--jq`,
  `--paginate` or `-H` sends it back through the wrapper chain. That is
  correct, but it brings back the slow path.
- `runner steward-read-probe --repo R --pr N` is the parity and latency check
  to run after touching any of this.

## The writer-domain lease, for tools outside Shipyard

Any tool that writes under a protected root (`~/.local/bin`, Shipyard's state
and config dirs) while a Sandbox E2E audit may run must take the shared
writer-domain lease, or the audit fails with "sandbox wrote outside its
isolated HOME/PATH". Simplest: wrap the write in
`shipyard writer-domain-exec --path <protected path> -- <command>`; exit 75
means an audit holds the domain, so defer and retry. Natively: in Shipyard's
state dir (`~/Library/Application Support/shipyard/` on macOS), flock
`.sandbox-writer-domain.turnstile.lock` exclusive, flock
`.sandbox-writer-domain.lock` shared, release the turnstile, write, then
release the shared lock; poll non-blocking for at most 30s and skip the write
on timeout. Hold the shared lock only around the write itself. The one
exceptions the audit does not count are the agent sessions' hand-back inbox
(`~/.local/state/shipyard/inbox/<session-uuid>.jsonl` and `.shown.jsonl`),
which session hooks write without the lease, and a pure append of JSON lines
(same inode, old bytes unchanged, no line naming the sandbox) to a production
guard log: `holds.jsonl`, `overrides.jsonl`, `switches.jsonl` and
`carries.jsonl` in the guards directory, and `queue-arms.jsonl` and
`queue-removals.jsonl` in `~/.local/state/shipyard/`. Every row each of those
writers appends names its `session` (and `agent` when set), in the Python
guards and in Rust; a test ties each writer's resolved path to the list. Other agents' HOLDs and arms grow
those on a shared host while the sandbox runs (#837). Every sandbox process
runs with a per-run nonce (`sandbox-<uuid>`) as `SHIPYARD_AGENT_ID` and its
session id, so a guard that leaked out of the sandbox's HOME writes rows
carrying it, and such a row fails the audit. Any other file, or any other
change to those, needs the lease.

## A healthy local funnel is not a reachable daemon

`tailscale funnel status` naming the daemon's port proves only the local half.
The public relays can reset the TLS handshake for one host's name while every
other host works, and GitHub then records each delivery as `500 ... EOF`.
The daemon now requests `GET /ingress-probe/<nonce>` from itself through every
relay address its funnel host resolves to (public DNS over HTTPS), on the
first tunnel verification and every tenth after (about five minutes). A TLS
failure, empty reply, refused connection, or 502-504 counts as failing; DNS,
timeouts, or a missing `curl` are inconclusive and never act. Two failing
probes in a row make the supervisor treat the tunnel as lost and re-apply the
funnel, at most six times per failing episode with backoff (1m, 5m, 15m, then
hourly); after that it only reports. The first reachable probe resets the
budget. The check and any re-apply run on the tunnel supervisor's thread,
never the listener's. `daemon status` prints `public ingress: ok` or
`FAILING (...)`, `shipyard doctor` shows `daemon-public-ingress` as degraded,
`daemon reconcile` raises an `endpoint_unreachable` alarm, and daemon.log
records each transition and re-apply.

## Public webhook ingress is opt-in and touches only Shipyard's mount

The daemon opens no public Funnel unless the host's owner asks:
`[daemon] public_ingress = true` in the machine-global config, or
`SHIPYARD_ENABLE_TUNNEL=1` (the env var wins when set, so `=0` overrides the
config; a tracked project layer cannot turn it on). Start, re-apply and stop
never run `tailscale funnel reset`: they remove only the HTTPS 443 path `/`
handler (`funnel --https=443 --set-path=/ off`), and stop removes it only
while it still points at exactly this daemon's port. Funnel is switched on
per host and port, not per path, so before mounting the daemon reads
`tailscale funnel status --json` and refuses (the daemon stays on the polling
fallback) when port 443 holds any tailnet-only Serve route: enabling Funnel
would publish a route other than `/`, and mounting would replace the owner's
own tailnet-only `/`. Routes on other ports, or on a 443 the owner
already funneled, are left as they are. Move a private 443 route to another
port (or funnel it deliberately) before opting in.

The local listener answers from a pool of eight workers. A connection reaches
a worker only once its whole header block has arrived; headers must arrive
within 3s of the accept or the socket is closed with 400. A request that is not
`POST` to `/webhook` or `/` with both `X-Hub-Signature-256` and
`X-GitHub-Event` (or the ingress self-check) is refused from its headers alone,
before any body is read; an accepted request still faces the constant-time HMAC
check first. The body is read on the worker and must complete within 10s of the
hand-off, so a client that sends plausible headers and then trickles its body
holds a worker for up to 10s. Refusal lines clip and `Debug`-escape attacker-supplied fields,
fold repeats into one counted line per reason per minute, and stop once
daemon.log reaches 64 MiB (it rotates at the next start). The webhook secret is
written to a fresh 0600 file and renamed into place; `daemon.sock` is 0600, and
a connection that has not subscribed is closed after 10s without a request.

A signed delivery only wakes work; it never decides anything
(`src/webhook_intake.rs`). It is dropped when it names a repository the daemon
does not watch (HTTP 202 `repository not watched`, logged like a refusal; an
empty watch list drops everything) or when its delivery ID or its exact body
was seen before. GitHub does not sign the ID, so never dedupe on the ID alone.
Keep new webhook consumers wake-only: read GitHub before changing state.

## A config PATCH replaces; it does not merge

`PATCH /repos/{owner}/{repo}/hooks/{id}` replaces the whole `config` object.
Patching only `config[url]` therefore CLEARS the shared secret, and GitHub
answers 200 with a hook whose every visible field is correct. Always send the
complete config — `url`, `content_type`, `insecure_ssl`, `secret` — and read the
response back to confirm the secret survived. GitHub returns a fixed mask rather
than the value, so presence is the strongest available check; never log the
secret itself.

## Metrics authority

When reviewing stewardship scorecards, treat GitHub `created_at` plus
`started_at` as the only currently supported queue-latency evidence. Missing or
invalid timestamps produce unavailable queue coverage; do not synthesize
submit-to-receipt, cache, or model-token measurements. New providers must bind
those values to authenticated durable events before they are imported.

The GitHub metrics importer has the same provenance boundary: resolve one
machine-global App helper token through `GhClient`, bind it to the exact
repository target, and qualify rows only for `github-app-installation` helper
auth. Ambient `gh` auth and fixtures stay unknown, even when their repository,
workflow, event, or runner labels look production-like.

The freshness query classifies jobs through their `github_job` step marker and
must retain the `(steps.job_id, steps.step)` migration index. Without it, a
large metrics store makes an observational scorecard scan steps once per job.

`metrics scorecard` also reports failed/cancelled compute waste, queue-wait
coordination cost, and failed-attempt rework as observational baseline metrics.

It does not alter routing or queue behavior. The per-safely-merged-change
denominator is unavailable until a durable merge receipt joins the PR head;
distinct PRs are not a safe-merge proxy.

The optional authenticated handoff schema is
`shipyard-merge-receipt-handoff-auth/v1`. Its importer must verify the
canonical payload digest and the authenticated producer fence (repository,
project, base branch, session generation, route, destination, known-host and
executable digests, freshness, and replay) before an atomic/idempotent write.
Legacy v1 receipts stay readable but are excluded from
`authenticated_safe_merge_summary`; this telemetry boundary grants no queue or
merge authority.

## Repository profiles

Shipyard's Rust approval and steward code reads built-in compatibility profiles
for exact-head review defaults, capacity preemption and stale PR workflow
cleanup. The Pulp and Vellum profiles still require exact-head review by
default. Pulp retains its advisory preemption preset and macOS `Build and Test`
cleanup. Unlisted repositories use the generic profile, with exact-head
admission, no built-in review requirement and no stale workflow cleanup.

`RepoProfile::from_config` can parse `[repo_profiles."OWNER/REPO"]` overrides
for an explicit caller. The current approval, preemption and stale-workflow
paths use the built-in profiles above and do not apply those overrides
automatically. See [Repository profile schema](../../docs/onboarding-a-repo.md)
for the fields and the current adoption boundary.

## `inspect --profile`: what checks apply to comes from the repo

`shipyard inspect --profile` reads what a project builds with, pins, runs on
and tests with, with the `path:line` or API row for each fact. Inspect checks
declare which of these facts they apply to; a check whose facts are absent is
listed as not applicable, never as zero findings. Three things that look wrong
and are deliberate:

- A computed `runs-on:` (a routing variable, a job output) is never read as a
  platform. Only the runner a recent run's job actually used says where it
  lands, so the run budget goes first to the workflows producing a required
  check, and every workflow it skips is named.
- A failed read is `unavailable` or `partial` with the error, never "none". A
  protection 404 alone means "unprotected"; a 403 is unreadable. Reading
  another organisation's repository with this checkout's token can 403 on
  branch protection: run it in that repository's clone.
- A fixture's `package.json` or an example's `Cargo.toml` is a fact marked
  `incidental`, and makes no label.

## `doctor`: a git operation left in progress

`shipyard doctor` has a "Git checkouts" section. It reads the primary
checkout of the repository it runs in, its sibling checkouts named pulp,
Shipyard, tartci and vellum when they exist, and every path in
`doctor.git_checkouts`. A cherry-pick, merge, revert, rebase or `git am` whose
state (`CHERRY_PICK_HEAD`, `MERGE_HEAD`, `REVERT_HEAD`, `rebase-merge/`,
`rebase-apply/`), or a conflicted index with no such marker, is older than an
hour is a failing row with the exact commands to back it up (a
`shipyard-backup/...` branch at HEAD, the working-tree patch, the status, a
copy of the operation's state) and then abort it. It only reports: run the
backup commands before the abort, and never abort an operation someone may
still be finishing. A checkout it cannot read is a failing row, never "clean".

## Core Rule

Preserve the user's active Shipyard install and rollback path. Rust Shipyard is
the daily implementation as of `v0.51.0` / `v0.51.1`, but do not replace
`/Users/danielraffel/.local/bin/shipyard`, remove preserved backups, change
Pulp pins, reset Tailscale Funnel, or merge GUI cutover support without a clear
go/no-go for that operation.

`install.sh` fails closed on a `checksums.sha256` mismatch, missing entry, or
missing/undownloadable checksums file (escape hatch for pre-checksum tags:
`SHIPYARD_ALLOW_UNVERIFIED_INSTALL=1`, loud warning),
and the plugin's SessionStart hook only prints the install command when the
CLI is missing; it never downloads or runs the installer itself. Details and
tests: `skills/ci/SKILL.md` ("`install.sh` verifies `checksums.sha256`"),
`scripts/test_install_checksum.py`, `scripts/test_check_cli_hook.py`.

## The gate scripts are shared with Pulp — and defaulted to Pulp's layout

`scripts/version_bump_check.py` and `scripts/skill_sync_check.py` are the same
gates Pulp carries. Pulp keeps its config at `tools/scripts/versioning.json`;
Shipyard keeps its own at `scripts/versioning.json`. The scripts hard-coded
Pulp's path, so a **bare invocation in this repo never found its config**:

```
$ python3 scripts/version_bump_check.py --mode=report --base origin/main
version_bump_check: config not found: .../tools/scripts/versioning.json
```

It was invisible because `.githooks/pre-push` always passes `--config "$CFG"`
explicitly. Anyone running a gate by hand — an agent checking its own work —
got a gate that checked nothing. `resolve_config()` now searches this repo's
layout first and names **every** path it tried when it finds none.

The second half was worse. Each gate's catch-all branch was
`*) echo "[pre-push] <gate>: internal error" >&2 ;;` — it printed and continued
**without setting `fail`**, so a gate that could not run was indistinguishable
from a clean one. The exit-code contract every caller must honour:

| code | meaning | caller must |
|------|---------|-------------|
| 0 | ran, check passed | continue |
| 1 | ran, check FAILED | block |
| 2+ | **could NOT run** (config missing, crash) | **block** |

`gate_could_not_run` in the hook does that, and `$gate_rc` captures the status
before `case` consumes `$?`. Two things follow:

* **Adding a gate means adding its blocking branch** —
  `scripts/test_prepush_cannot_measure.py` fails if any catch-all still falls
  open, and its control counts *both* halves so a drifted regex cannot report
  "nothing falls open" over zero coverage.
* **A pre-versioning checkout refuses**, but loudly: it names the missing
  inputs and says nothing was verified. A missing gate can never be read as a
  clean run.

When asserting a gate "ran", check for `rc in (0, 1)` — not `rc == 0`. Zero is
"ran and passed"; conflating it with "ran" is the same mistake one level up.
`scripts/**` maps to this skill, so a change to either gate needs a note here.

The supervised push also captures the remote branch head before local
preflight and uses `--force-with-lease`; a second repair therefore stops at
the push fence instead of repeating a successful write. The pre-push hook is
hard-fail by default; `SHIPYARD_ENFORCE_PREPUSH=0` is an explicit diagnostic
escape only.

The hook diffs the version and skill gates against the merge-base of `origin/main` and `HEAD` (`scripts/resolve_diff_base.py --event pre_push`), not two-dot `origin/main`; a branch cut before main gained a version-at-land bump would otherwise be blamed for that bump. `shipyard pr` gives both gates one merge base; it matches the hook when both use the same base ref. `SHIPYARD_PREPUSH_BASE` overrides the base, and the PR size gate keeps measuring against `origin/main`.

The Rust pre-push gate resolves `cargo`, `rustc`, and `rustup` together from
`$HOME/.cargo/bin` first, then from the directory containing `cargo` on `PATH`.
It prepends the resolved directory before checking that `rustc` is the rustup
proxy, and fails closed with a toolchain-location error when none is available.


## A repository without the gates opts out of them explicitly

`shipyard pr` resolves `skill_sync_check.py`, `version_bump_check.py` and
`versioning.json` before anything else, so a repository with none of them
(spectr, whence and tartci on this fleet) stopped at `could not find
skill_sync_check.py` and could not use `shipyard pr` at all. Such a repository
sets `[validation] pr_gates = false` in `.shipyard/config.toml`; `shipyard pr`
then says it skipped both gates and hands off to `shipyard ship`.

Only an explicit boolean `false` counts. A missing key, `true` or the string
`"false"` keeps the gates, and a repository that keeps them and has lost a
script still gets the hard error: the opt-out is a declaration, never a
fallback, because a vanished gate script usually means a moved path. The
opt-out does not supply ship targets either; a repository with no `[targets]`
(tartci) still cannot use `shipyard ship`.

The key is read only from layers the repository controls (the tracked project
file, or a committed overlay). Merged config would let the machine-global file
or Pulp's untracked overlay turn off Pulp's gates with nothing changing in
Pulp, so a `pr_gates` set there is refused with exit 2, as is an opt-out in a
repository whose gate scripts resolve.

`shipyard init` declares the opt-out for a new repository: it writes
`pr_gates = false` when `gate_scripts::pr_gates_present` finds no skill-sync or
version-bump script in `tools/scripts/` or `scripts/` and no environment
override for either, and omits the key otherwise. Without that, the documented
`init`, `run`, `pr` path stopped at exit 2 in every repository that is not laid
out like ours.

## Job-log reads

Read an Actions job log with `ReadCache::job_log` (or a
`crate::job_logs::JobLogPass`), never a bare `gh api .../jobs/{id}/logs`, in
any path that can read more than a handful of logs. It serves completed jobs'
logs from `<state>/job-logs/`, sends at most `[github.job_logs]
max_fetches_per_pass` requests per pass and `max_fetches_per_minute` per
process (waiting up to `max_wait_seconds` for a slot), and returns a deferral
(`crate::job_logs::is_deferred`) past either;
report a deferral as a gap, not as an unreadable log. An uncapped walk over a
window's failed jobs has spent hundreds of requests in one pass on the shared
installation. A cache write that cannot take the writer-domain lease skips that
one write only: never latch caching off for the rest of a pass, because every
skipped write is a refetch next pass.

## Crash-safe state writes

Write Shipyard state files (ship state, queue requests, receipts, holds) with
`crate::durable_file::replace` / `replace_json`, never a bare `NamedTempFile`
plus `persist`. A rename is atomic but not durable: without syncing the
temporary file and then its directory, a power loss or reboot right after a
save can read back an empty or old file and drop a PR's episode. Take the
writer-domain lease before calling it; the helper only makes the write
crash-safe. Off Unix only the file is synced, because std has no directory
handle to sync there.

## Stopping a worker's process tree waits on every scan

When the supervisor stops a worker, `freeze_complete_tree` (src/execution_termination.rs) freezes the worker and
then snapshots its process tree. Every scan waits, bounded, for the worker to read as stopped, and a pid counts
as gone only after it is missing from five `ps` reads in a row. A single `ps` sample under load can misread a
stopped process as running or miss its row, and that used to fail the stop with "exact worker identity was not
frozen before tree snapshot" (the old `scheduler_defer_deadline_prevents_immediate_worker_relaunch` flake, #1347).
If that error appears now, it names the last observation it saw; treat a repeat as a real stuck worker.

## A lane job running at reboot is requeued once, not lost

Worker receipts record the host boot (`boot_id`). On a host that opted in
(machine-global `[queue.boot_requeue] enabled = true`; off by default until a
requeue is visible on the pull request), the first supervisor tick after a
reboot takes each `Running` job whose receipt names an earlier boot. It is
returned to `Pending` under its own id and envelope (same PR and exact head),
with `interrupted: host reboot, requeued once at <UTC>` as its deferral reason
(printed by `shipyard queue`), after a write-ahead
marker in `queue-workers/boot-requeue/`. It happens once per job; a receipt
with no boot id, the same boot, or a second reboot keeps the ordinary
`UNCERTAIN`, no-replay path. Do not hand-edit `queue.json` to rescue such a
job; restart the daemon and read `shipyard queue`.

## Durable work handoff

Do not spend an agent session polling a pull request, build, benchmark, release,
or other bounded script after its inputs and completion contract are fixed.
Hand that work to Shipyard when the installed version supports the required
stewardship mode. The handoff must bind immutable inputs (repository and exact
head when applicable), command or controller identity, owner/coordinator,
deadline, heartbeat/stall policy, artifact and log locations, success criteria,
the success continuation, and the failure conditions that require agent
judgment. A handoff with only a success trigger is invalid: terminal failure,
head drift, cancellation, timeout, and ambiguous process loss each need an
explicit disposition or wake owner.

Until the receipt reports `monitoring_transferred=true`, the originating agent
retains the last monitoring obligation. Stop monitor-only children after
transfer, but continue independent runnable work by default.

Shipyard records terminal provenance using explicit terminal contracts. A
HerdR handoff requires `HERDR_ENV=1` plus workspace, tab, and pane identity;
the optional `HERDR_SESSION` name defaults to `default`. The provider session
comes from Shipyard's resolved agent provenance, because HerdR does not export
one. Partial or conflicting metadata fails closed. Existing cmux handoffs
preserve their legacy route hash, while an ordinary terminal remains
terminal-agnostic. Raw terminal
and provider-session identifiers stay in Shipyard's private ledger and are not
published to GitHub. Typed provenance is only a wake address: until a trusted
consumer advertises availability, it does not authorize pausing, resuming, or
transferring monitoring.

After an acknowledged handoff whose receipt proves monitoring is transferred:

- Shipyard owns process lifetime, monitoring, bounded deterministic retries,
  transition-only logs, terminal receipts, and recovery after its own restart.
- The agent stops monitor-only children and continues independent runnable work
  by default. It parks only when the handed-off work is its remaining blocker.
- A swarm child never becomes a permanent monitor. Shipyard wakes the logical
  coordinator, or one explicitly promoted owner, when interpretation or repair
  is required.
- A normal success should flow directly to the next deterministic action. An
  actionable failure should wake exactly one owner with the exact failure,
  inputs, logs, and smallest legal next action; ownership returns to Shipyard
  after a repaired immutable input is published.
- A provider timeout with an uncertain dispatch outcome is recorded and is not
  blindly repeated. Session death, quota exhaustion, host reboot, and
  offline/rejoin must not erase an acknowledged obligation.

This contract applies to bounded jobs as well as PRs: CMake/CTest proofs,
artifact builds, release publication, notarization, benchmark matrices, cache
prewarming, and fleet canaries are examples. Do not hand Shipyard open-ended
design or debugging. A job without a deterministic completion condition,
bounded timeout, durable log/receipt, and safe cancellation rule remains
agent-owned until those are defined.

Shipyard's protected local ledger and live provider/GitHub state are execution
authority. Linear may receive an asynchronous, idempotent projection for human
visibility and planning, but Linear failure must never block execution, wake,
repair routing, queue admission, or merge. Never project provider session IDs,
credentials, private paths, or raw prompts.

## Governance policy comes from the base, and `apply` needs `--yes`

`shipyard governance status|diff|apply` and `shipyard landability` read
`.shipyard/config.toml` from `origin/<base>` (`governance.base_branch`, else
`ship.base_branch`, else `main`), not from the working tree, and print which
ref they used. A stale checkout used to report its own copy: a branch cut
before a required context was added would call live protection "drifted" and
`apply` would have removed the context. A `WARNING: could not read policy
from ...` line means the fallback to the working tree ran; fetch the base
before trusting the answer. `governance apply` without `--yes` prints the plan,
writes nothing and exits 2; status and diff name `apply --yes` only next to
the field list it would write.

## `governance audit` is read-only, and a row is a target until it passes

`shipyard governance audit --repo <owner/repo> [--repo ...]` reports the
supply-chain rows of `docs/governance.md` (`exact-refs`, `lockfile`,
`updates-bot`, `zizmor-report`, `zizmor-enforce`, `workflow-permissions`,
`permissions-empty`, `untrusted-triggers`, `tag-protection`,
`immutable-releases`, `default-token`) as PASS, DRIFT or UNKNOWN, using only
`gh api --method GET`. Pass `--gh-binary` with the App wrapper for the repo
(`ghapp` for `danielraffel/*`; `ghread` reads workflows on Generous-Corp but
gets 403 on `immutable-releases` and the default token, which then print
UNKNOWN, never PASS). Exit 1 means drift, 2 means only unreadable rows. A
row is a **target** for a repository until the audit prints PASS for it;
record which repository meets which row (with the audit date) where the
fleet keeps its status table, never in `docs/governance.md`. The updates bot
is one config value, `[governance.updates].bot` (default `dependabot`, 7-day
cooldown, limit 1); the lockfile mode is `[governance.lockfile].mode`
(`advisory` until promoted). The audit's workflow checks are textual: a
version comment after a SHA must look like `# v1.2.3`.

## A push to a claimed pull request is refused (once switched on)

With `SHIPYARD_CLAIM_FENCE=on` (off by default; owner and incident switch
only, agents never set it, same rule as `GHAPP_ALLOW_*`), `shipyard pr`/`ship`
and any pre-push hook that runs `shipyard claim check-push "$1" "$2"`
(Shipyard's own does) refuse a push when an open pull request for the branch
has another owner's live `repair-claim: <owner> [(<note>)] until <time>`.
To claim a pull request for this session, run `shipyard claim post --pr <n>
--owner <id> --until 2h` (posts the claim plus a private worktree proof and
records that comment in this worktree's own git config); the matching
worktree proof counts for a proof-bearing claim even if the record is missing
or stale, and `shipyard claim release
--pr <n>` ends it.
`ghapp` refuses a comment whose `repair-claim:` line has no owner or time.
A record for another comment, pull request or worktree, or for an expired,
released or taken claim, counts for nothing. The fleet runner's
`SHIPYARD_CLAIM_OWNER` still names its own claims. On a refusal, take the claim:
`shipyard claim take --from <owner> --reason "..."`, with the owner exactly as
written; it posts `repair-claim-taken: <you> from <owner> reason=...` with a
proof and stores the new proof and record in the taker's worktree. A failed
post or take preserves earlier claim files, and one refused before posting stores
no secret. The last confirmed claim's secret is never dropped for newer ones.
When a committed repair waits for a host or receipt, set `SHIPYARD_CLAIM_OWNER`
to the repair claim owner and run `shipyard claim pending --pr <n> --head <sha>
--reason needs-host --gate <gate> --until 3h`. Use `needs-receipt` for a missing
receipt. Run the command again to renew the deadline. The steward reports the
pending commit after expiry so the next repairer can recover it.

Before the lane's worktree goes away, keep the commit itself: `shipyard claim
keep --pr <n> --base-head <PR head it started from> --blocker <push-check|
needs-receipt|needs-host> --gate "<what passed or is missing>"`. Use
`push-check` only when every gate and the receipt passed at that commit.
Check `shipyard claim kept --pr
<n> --repo <r>` before you start a repair or ask an owner: exit 0 means a commit
is kept, and `shipyard claim resume --pr <n>` brings it into your worktree. If it
is listed with `overtaken: true`, it was made on an older head than the PR has now:
start from the PR head, and do not push the commit as it is.
Plain `shipyard claim kept` only reads: it never ends a record, removes its stored
copy, or posts a comment. A commit already on the PR is not counted as kept;
stderr says how many records `shipyard claim kept --apply` would end.
`shipyard claim retry` pushes a `push-check` commit itself if the PR head has not
moved and the repository has no pre-push hook. It does not push when a claim, hold
or check cannot be read. It pushes over an approved head only when another required
check is red; that push voids the approval. It tries four pushes at most, at least
5, 15 and 45 minutes apart; its last comment says that this host has stopped, and
then a repair lane has to `resume` the commit.
On a gate host, `shipyard claim can-finish` says whether that host could test a kept
commit now. It posts and pushes nothing.
It is announced on the PR as `repair-lane/kept`, and released once the PR contains
it; `shipyard claim drop --pr <n>` ends and releases it by hand. See
`docs/claim-fence.md`, "Keeping a repair that cannot be pushed".
`claim keep` works in a partial clone and after a merge of the base branch: it
fetches the files that the clone lacks, and refuses the commit when it cannot.

`repair-claim-released: <owner>` ends a claim (a bare one ends all). An
unreadable time ends 4h after its comment, with a warning. The whole check has
a 15s deadline, then lets the push go and says why. With no hook, check first:
`shipyard claim check-push origin "$(git remote get-url origin)" --branch
"$BRANCH" && git push origin "$BRANCH"`. A hook runs in every worktree of a
clone once the clone sets `git config core.hooksPath .githooks`. The claim
grammar has one parser, `src/work_claim.rs`, used by the relay and `shipyard
advance` too. `repair-claim-taken:` comments get the `ghapp` session stamp.
All issue and pull-request comments written through `ghapp`, including claim
and repair comments, also carry a hidden `shipyard-identity` marker naming the
agent, session, host and provider. A stamp failure refuses the write. The
host comes from the system; the wrapper reads the session, agent and provider
from `SHIPYARD_STAMP_SESSION_ID`, `CLAUDE_CODE_SESSION_ID`, the `CODEX_*`
session ids, `SHIPYARD_AGENT_ID` and `SHIPYARD_PROVIDER`, so a test
that runs it inside an agent session must clear them (`AMBIENT_IDENTITY` in
`scripts/test_ghapp_wrapper.py`) or it stamps that session instead of its fixture. Agent
commits receive the same fields in an `Agent-Identity:` trailer from the
installed commit hook. A claim refusal prints the claimant marker text from
the comment, labelled unverified (REST timestamps cannot rule out an edit in
the second a comment was posted, and only a bot poster counts), and the
push-time note prints the head commit's trailer, which names the session
recorded in commit metadata and is not proof of who pushed.
One check runs even with the switch off: a repair lane (a claim owner whose
signer is `repair-lane` or `drain-operator`, as fleet-pass exports in
`SHIPYARD_CLAIM_OWNER`) is refused `claim post`/`claim take` on, and any push to, a pull
request carrying a fleet hold label (whatever `excluded_admission_label`
matches: `owner-decision`, `superseded`, `PARKED/*`, `shipyard:hold`,
`shipyard:no-auto-merge`), read right before the push, and it fails closed
when the labels cannot be read, the remote is not GitHub, or the hook cannot
run `claim check-push`. The refusal starts `claim-fence: hold-label:`
and names how to release the lane's claim. The owner's own push is unaffected.
A repair lane's live claim binds only other repair lanes: a pusher that is not
a repair lane (no repair signer in `SHIPYARD_CLAIM_OWNER` or in this worktree's
claim records) pushes past it, on `claim check-push` and `shipyard pr`/`ship`,
with `claim-fence: a pusher that is not a repair lane supersedes repair-lane claim
<owner> ...` (plus a do-not-push warning for a lane when `SHIPYARD_CLAIM_OWNER`
is unset).
Nothing is posted for the lane; its next push must start from the moved head.
Claims by any other owner stay exclusive. Pulp's own
`prepush_claim_check.py` needs the same rule separately.
Full reference: `docs/claim-fence.md`.

## An adversarial ruling is stamped like a verdict and counted by nothing

A comment whose last line is exactly `adversarial-ruling: OK|FIX-FIRST|BLOCK
head:<40 lowercase hex>` gets the same `<!-- session: ... -->` stamp a verdict
gets (so the handbook's must-review can trust who ruled), and `ghapp` refuses
to post one the stamper did not answer for, "verdict or ruling NOT posted,
retry". It is not a verdict: `marker_verdict` in `ghapp_queue_arm_guard.py`,
`review_verdict_status.py`, `src/head_approval.rs`, the hold hook, the
contradiction guard and the claim guard all read `verdict:` / `reviewed:`
lines only, so a ruling can neither approve nor hold a head. When adding a
reader of verdict lines, keep it on `marker_verdict` (or the Rust twin); never
match on `head:<sha>` alone, or a ruling would count. Tests:
`AdversarialRulingIsNoVerdict` (arm guard), the `Stamp` ruling cases (stamper),
`an_adversarial_ruling_is_never_a_verdict` (Rust).

## An edited verdict comment counts for nothing

Any token with `pull-requests: write`, a pull request's own workflow token
included, can edit or delete any comment in the repository, and the author
stays who posted it (merge-queue-rehearsal#47). So every verdict reader
judges a comment's text only when it was never edited: REST `updated_at`
equal to `created_at` (`comment_edited` in `ghapp_queue_arm_guard.py` and
`src/head_approval.rs`), and GraphQL `lastEditedAt` null for the comment that
decides a head (REST has one-second resolution). An edited APPROVE never
approves or carries; an edited HOLD still holds. A HOLD that was deleted or
edited away still holds through the poster's `created` payload and status
history, the steward's `held_heads` ledger and the host's `holds.jsonl`;
none is complete (see docs/review-verdict-status.md). A new reader of comment records must carry
`updated_at` (`COMMENT_RECORD_JQ`). A legitimate reviewer posts a new verdict
rather than editing an old one.

The `review-verdict` workflow also runs on `merge_group`. A merge-group head
is a temporary commit no reviewer saw, so the status is judged per member:
`review_verdict_status.py` reads the queue's `mergeQueue.entries`, finds the
entry whose `headCommit.oid` is the group head, and treats every entry at or
below its position as a member, each needing an exact-head APPROVE. It
cross-checks the `gh-readonly-queue/<base>/pr-<N>-<parent>` ref (the parent commit, matched against the payload `base_sha`) and retries for
about 30 seconds before failing closed; a group it cannot resolve is never
reported approved.

`review_verdict_status.evaluate(Request)` is the one decision behind the
status on a pull request head, extracted from `run` with no change to the
decision. A `Request` carries only facts: the repository, the head, optional
pull request numbers and comment event payloads. `evaluate` pins the
repository policy (`pin_repository_policy`: review on, rebase carry on,
signers from the base config, an empty guards directory of its own), so no
caller judges under a host's switches. It binds its own targets
(`review_targets`): every open pull request whose head is the head, and a
given pull request only if it is open at that head; no target is
`NothingToJudge`, an unbound one `TargetsUnresolved`, never `success`. A
comment payload's HOLD counts only for the repository it names, and a
payload naming no readable `OWNER/REPO` is refused. The HOLD records outside
the live comments (the payload, the head's status history, its approvals'
carry sources) are read only when the decisions do not already refuse the
head, as before. A merge group is judged by `run_merge_group`, as before, not
through `evaluate`; the verdict App's identity and the App leg
(`post_as_app`) are unchanged. `run` calls `evaluate` for every other event;
a new poster of the status calls it too rather than repeating any of it.
Tests: `HostCallerParity` (hostile host settings, parity with `run`, and the
fail-closed paths) and `HoldRecordsStayBound`.

## An approval counts only for the base it was given against

A reviewer judges a pull request's diff against its base. A child stacked on
a parent's branch, approved there and then retargeted to `main` with its head
unchanged, would otherwise land the parent's unreviewed commits. Every
verdict reader (the Rust gate in `src/head_approval/base_change.rs`, the
queue-arm guard's `review_gate`, rollup members included, and the
`review-verdict` status through that guard) reads the pull request's
`BaseRefChangedEvent` and `AutomaticBaseChangeSucceededEvent` timeline
(`BASE_CHANGE_QUERY`, byte-equal in both) and leaves out every APPROVE posted
at or before the latest base change. GitHub's own retarget after a stacked
parent merges voids too, since the parent's branch may have moved backwards
after the approval; a sound exception would need the base oid the reviewer
diffed against, which the verdict line could carry later. HOLDs are never dropped. When that leaves the head unapproved
and a voided APPROVE named the current head, the steward reports
`approval_void:base_changed` (otherwise the normal awaiting-review token) with
the next action
"re-review against the new base", and the status reads `pending`. An
incomplete timeline (errors, a further page, a count that does not match its
nodes, or a latest change whose new base is not the current base) is an
error, never "no change". The timeline is read only when some APPROVE exists.

## `shipyard review-verdict --json` carries the status state

The decision `shipyard review-verdict` prints is the repository-side rule, so
a hosted job, a runner or the steward can each compute it. Its `--json`
output carries `status`, the hosted job's mapping: `success` when the head is
allowed; `pending` when the only refusal is that no counted verdict names this
head yet (not approved, or approved against a base that changed) and no HOLD
named it; `failure` for anything else, a pull request into a branch other than
the default included. The rule reads no host guards file
(`require-guard-admission`, reviewer sessions or session hosts) wherever it
runs (`head_approval::without_host_guards`, thread-local and restored on
drop), so its answer matches the hosted job, which runs with an empty guards
directory.

## merge-guard is versioned and tested here

`merge-guard` (refuses `pr merge` on a private repo that cannot enforce
required checks until its configured checks pass, and `--auto` there) used to
exist only as a hand-placed host file with a host-local test script no CI ran.
Its source is `scripts/ghapp_merge_guard.sh`, its test
`scripts/test_ghapp_merge_guard.py` (CI's Python helper tests), and it is a
managed guard, so `shipyard guards install` places the tested copy and
`guards status` reports a drifted one.

## queue-arm-guard retries one wire failure, then fails closed

A `queue-arm-guard` refusal that reads `cannot read live PR state: gh: HTTP
503` (or a timeout, or `RemoteDisconnected`) is a read that failed twice, two
seconds apart: `run_real_gh` retries exactly one transient failure on a request
that can only read (`api`, GET, no `--input`, a GraphQL query and never a
mutation), notes it on stderr as `queue-arm-guard: note: ... retrying once`,
and refuses with `(after one retry)` when the second read fails too. A 4xx is
never retried. Do not add a second retry or a longer backoff in a caller: the
pass already classifies this text as a read failure, not a policy refusal
(Shipyard#1309), and a repeat here would stack on it. Tests:
`TransientReadRetry` in `scripts/test_ghapp_queue_arm_guard.py`.
## The merge path arms native auto-merge; it never enqueues

`shipyard auto-merge` / `ship` admit a PR to a merge queue by arming native
auto-merge on the validated head (`enablePullRequestAutoMerge`, `MERGE`,
`expectedHeadOid`); GitHub enqueues it when required checks pass. The direct
`enqueuePullRequest` path was removed after it went unused: m3's audit ledger
(the only one on the fleet) holds 2,944 direct enqueue attempts, 2,852 of them
rejected, and none after 2026-09-15 once arm-on-open took over. The test
`no_merge_path_enqueues_a_pull_request_directly` fails if a direct enqueue
returns to `auto_merge_cmd`, `ship_cmd` or `pr_cmd`. New audit entries say
`arm native auto-merge`; `merge-queue resolve` still accepts the old
`enqueue pull request` entries.
## A carry extends a reviewer approval, so it proves the merge changed nothing

`runner carrier --apply --class update_branch` merges the base into an armed
`BEHIND` head through `PUT pulls/<n>/update-branch` (merge only, with
`expected_head_sha`). The arm event is never the approval here: the carry
needs a `head_approval` APPROVE of the exact head by a configured reviewer
identity. Own lines are compared semantically (`git diff -U0`, dropping
`index` lines and hunk headers), never as a raw `git diff` digest, which
changes whenever the base touches the same file. Git evidence is read in the
target repository's clone (`--clone OWNER/REPO=PATH`) after fetching
`refs/heads/<base>` and `refs/pull/<n>/head` into carrier-private refs; the
update endpoint answers 202 with no head, so the new head is read back from
the pull request. GitHub does not disable auto-merge when an account with write
access updates the branch, so the carrier disarms before the `PUT` (a refused
`PUT` re-arms the unchanged head). A mismatch before the update refuses it; a
mismatch after it leaves the pull request disarmed with
`carry_verification_failed` in the audit. The carrier's own arm of a carried
head is not approval: a head that is a GitHub `Merge branch '<base>' into`
commit gets no carrier action until a reviewer approves that head.


The merge-only carry lists the PR's files against the base commit the newest
update merged, never the live base branch. Against the live branch the answer
changed with no push: once the base landed a commit the PR also carried (a
stacked or sibling PR), the branch had two merge bases with the head, the
three-dot compare picked the other one, and a carried approval flipped to
`not_exact_head` and drew a full re-review (pulp 13540). Every older merged
parent on the chain must be an ancestor of (or equal to) that newest one, or
the carry refuses: a newest merge of an older base commit would pin both
listings to that old commit and hide a head that dropped newer base content.

Every merged parent, and every merge base of the approved head and that newest
merged parent, must also lie on the base branch's first-parent history, read
from its tip with git from a blob-less mirror (`SHIPYARD_CARRY_MIRROR_DIR`,
`SHIPYARD_CARRY_MIRROR_REMOTE`). Read it from the tip, never from a merged
parent: the head's author picks the merged parents, and a sibling's own tip
carries its own first-parent history. A merge base reached through a merge's
second parent (a sibling or stacked PR landing by a merge commit) moves the
comparison past anything the PR did to that commit, so a PR that reverted an
unlanded sibling would land the revert unreviewed.

A merge queue defeats the first-parent rule on its own: it lands a queued
merge commit by a fast-forward, so a head built on a queued sibling's commit
that reverts it passes once the queue lands. The deciding approval must
therefore carry `review-base: <sha>` (the `merge_base_commit` of the
comparison the reviewer read), and no merge base may be newer than it;
without the line the carry refuses on every base, since a queue turned off
later leaves no sign. The line counts only in the verdict's signature block,
below the last `reviewer:` line (beside `session:`, `verdict:`,
`accept-review-item:` and one-line stamp lines only), exactly once, and must
be an ancestor of the approved head; quoted text above the signature counts
for nothing. Reviewers on Pulp and Vellum must write it below `reviewer:`, or
every carry there needs a new verdict. The
rebase carry runs the same check, since a refused merge carry falls through
to it. The fetched tip must be the one the API reports, and an https fetch
needs a GitHub App token (`ghs_`): run it under `ghapp`. A check that cannot
run refuses the carry; tests point the mirror at their own repository (`land`
in the Python suite, `History::mirrored` in Rust).

When the blob rule refuses (the base also changed a PR file), the guard
tries the merge-tree rule: with every condition above still holding, the
head must change the same files (status and rename sources too) as the
approved head, the approved head and the newest merged parent must have one
merge base, and
`git merge-tree --write-tree` of the two must exit clean with exactly the
head's tree, run in the same mirror with attributes pinned and directory
renames as conflicts. A conflict, a hand edit or a proof that cannot run
refuses. Both the Python guard and Rust `head_approval` log the rule. A
merge-tree carry also records the proved tree and why the blob rule refused.

Three guardrails bound every carry, in the guard and in `head_approval`:
- **Excluded paths:** a PR touching `[auto_merge] carry_excluded_paths` never
  carries, and never joins a rollup. The default list is workflows,
  `.agents/contract.toml`, `tools/ci/**`, `.shipyard/**` (the review and
  carry policy itself), the guards and Shipyard's arm code, and signing
  and release automation. `carry_excluded_paths` replaces that list;
  `carry_excluded_paths_extra` adds to it, and `carry_excluded_paths_allow`
  re-includes default paths, never workflows, `tools/ci/**`, the CI contract,
  `.shipyard/config.toml`, the guards, arm code or signing. A refused entry
  turns every carry off (docs/ghapp-guards.md).
- **`carry: no`:** a `carry: no` line in the APPROVE keeps it to its exact
  head.
- **A cap:** at most 3 base merges or 48 hours since the verdict.

Every merge carry a landing accepts is logged to `carries.jsonl` with its
verdict id and both merge bases. Read-only evaluations (`dry_run`: the
`review-verdict` status) never append a row.

The Rust twin, `head_approval::mirror::merge_base_refusal`, matches the guard's
base-tip anchor and mirror hardening: it reads the base tip's first-parent
history, with the same pins, steering files and exact config keys. It also
requires the fetched tip to be the one the API reports, and reads the review
base from the deciding APPROVE comment's signature block
(`head_approval::review_base`) under the guard's rules: none recorded, one off
the first-parent history, one that is not an ancestor of the approved head, or
a merge base newer than it refuses the carry. Its rebase carry runs the same
check on the approved head and the new merge base, as the guard's does.

## A required check bound to Actions is not bound to a workflow

A ruleset can bind a required context to the GitHub Actions app (15368) but
not to a workflow file, so any workflow in the repository, including one the
PR rewrote, can satisfy it. For a repo listed in
`head_approval::trusted_signal::TRUSTED_SIGNAL_REPOS` (today
`Generous-Corp/vellum` → `framework-trusted-verify`), or opted in with
`trusted_signals = [{ name, workflow }]` in the head-approval config, the
steward checks every same-named commit status on the exact head against its
run (exact same-repo run URL, the named workflow path, `pull_request_target`,
`head_sha` equal to the PR head, `head_branch` equal to the PR's head branch),
then requires the workflow's newest run on that head to have succeeded and the
newest status to be `success` and name that run. A same-named check run is a
spoof, and every PR headed by this commit must target `main`.
Enforcement starts once the base branch's current tip has the workflow file
(never the PR's `base.sha` snapshot); otherwise the PR that adds the workflow
could never land. A refusal or an API error never admits
(`HeadGate::UntrustedSignal`). It guards against accidents, not a pusher;
retargeting after the run and `merge_group` forgery remain open until a
dedicated judge App exists.

## Rollups and the merge train were removed

`shipyard rollup` and `shipyard train` no longer exist, and the steward no
longer plans rollups. `[train]` and `[auto_merge.rollup]` in a base config are
ignored; `shipyard landing` warns when a base still sets them.

## A transient rerun needs the interruption signature, not a conclusion

The steward's bounded rerun and the carrier's `redispatch` both rerun only a
`CANCELLED` required run whose every non-passing job was cancelled with no
runner 16 to 20 minutes after it was created, with no concurrency-supersede
annotation (`transient_interruption::classify_jobs`). `TIMED_OUT`,
`STARTUP_FAILURE` and `STALE` are results. The budget is one rerun per PR,
head and check; `--max-transient-reruns` refuses anything above 1 and the code
clamps it as well. Do not add a second classifier: extend this one.

## A tiered required check must prove its full lane before anything arms

A check the base lists in `[queue] tiered_required_checks` (Pulp: `macos`)
can pass a cheap lane while the full lane waits on a fleet-App dispatch of
its workflow on the head (Pulp: `build.yml`, which no longer runs on
`labeled`). Its
tier is read only from a `shipyard-test-tier/<check>` check run created by the
App the base names in `[queue] tier_record_app` and bound by
`run_id`/`run_attempt` to the check's latest run. Tier annotations are
ignored, since code under test can print them, and so are records from
`github-actions`, which a pull request job with `checks: write` could PATCH. As defence in depth the tiered job's own `GITHUB_TOKEN
Permissions` log group must show `Checks` as `read` or `none`; a missing or
unparseable group refuses. The
`ghapp` arm guard and every Shipyard arm, enqueue and merge path
(`src/deferred_tier.rs`, the twin of `tier_blockers` in
`scripts/ghapp_queue_arm_guard.py`) refuse while that check is missing or not
completed, its record is missing, any bound record says `deferred`, or a full
record did not test this pull request's merge at the current head
(`tested_ref` this PR's `refs/pull/<n>/merge`, `tested_sha` with parents
exactly `[merged_base, head]` in GitHub's order, and `merged_base` on the
base; never the bare branch, a stale merge or the reversed order). The fix: dispatch the record's
`full_lane_workflow` with `pr_number=<n>` as the fleet App and wait for the
full lane. No override lands it, neither
`GHAPP_ALLOW_QUEUE_REARM` nor anything else, and arm-on-open leaves such a head to
the steward's native-arm backstop. Do not dispatch or label it yourself to
get past it. See `docs/ghapp-guards.md`.

## A head that carries another PR's unapproved commits is refused

Before it enqueues or merges a head, the steward refuses one that carries
commits of another open PR whose head is not approved
(`carries_unapproved_commits:#Q`; see `docs/automated-draining.md`). A PR proven stacked on P, directly or through other open PRs' branches (every parent on the chain, P included, open, not a draft, in this repository, at its listed head, and an ancestor of its child's head; a name chain alone proves nothing), or one that only inherits P's commit (not in its own diff against its own base), never counts as carrying. Nothing else excuses Q: not head ancestry, a `stacked:<n>` label, the opening order, `Supersedes #n`, the clean-replacement marker, or which first-parent chain a shared commit sits on, since the commit graph cannot say whether Q branched off P or P took Q's commits. So a Q that targets the base and carries P's commits (a child opened against main, a PR that merged P's branch, or a rollup that merged P's head) refuses P until Q's current head is approved, and so does a P carrying Q's. A stacked child must target its parent's branch (`shipyard pr --stacked-on <n>`): then it is stacked on P and never blocks its parent, held or not. A shared commit whose change is already on the base tip under other shas does not hold P either: a non-merge commit whose `git patch-id --stable` equals a single-parent tip commit's (candidates: at most 20 tip commits touching its first changed file since its author date), or a merge whose every path differing from its first parent has an identical mode, type and blob on the tip (read tree to tree, not from a file list). The steward proves this against the tip itself and never from PR metadata; every shared commit must qualify, and any doubt, cap or read error keeps the refusal. A PR whose listing is over the 250-commit cap is judged by its own diff against its own base, and an unapproved one whose own diff is still over the cap blocks P only if probing P's commits (at most 50), or for a larger P the roots of P's commits (at most 50), cannot rule out that it carries them (`carried_commits_over_cap:#Q`). A P that is itself over the cap (a mirror-history import) is checked the other way: P's head is probed against the roots of each other open PR's own commits, so it is admitted unless it carries an unapproved PR's commit, or an unapproved PR is too large to settle.

## The carrier re-arms with `expectedHeadOid`, through the internal path

`runner carrier --apply --class rearm` arms native auto-merge with
`expectedHeadOid` on a head the queue removed for `failed_checks`. The `ghapp`
arm guard would refuse that as a same-head re-arm after a failed removal,
because it cannot see the jobs, so the carrier uses
`run_gh_internal_queue_mutation`: its plan is the head-scoped verdict, proven
from the removal's merge-group jobs (every required job that did not pass was
cancelled with no runner after waiting at least ten minutes). It still takes
the merge-queue mutation guard, so `HOLD`, `mutation_machine` and the audit
apply. Its starvation rule is `gate_cost::proxy::ejection_cause` plus the
wait bound, shared with the gate-cost metric; do not add a third copy.

## Rollout ledger: a failed rollback is recorded once

`fleet-reconcile/attempts.json` in the controller's state dir (the directory
keeps its original name so earlier ledgers stay readable) records a host
quarantined after a failed rollback and the tag that failure made terminal.
A rollout that skips a quarantined host reports verdict `attention` (never
`verified`) and a `quarantined_hosts` list with each host's tag, reason, since,
age and `clear_command`; a rollout where every selected host is quarantined
exits 10. A canary smoke that fails only on GitHub observation errors (EOF,
timeouts, 5xx) is rerun up to three times with backoff before the canary is
rolled back.
Fields written by earlier releases (attempt counts, `last_outcome`, alert
bookkeeping) are ignored on read and dropped on the next write. A change that leaves the ledger as it was writes
nothing.

## One check-run selector per event

`src/check_selector.rs` (`select_checks(gh, repo, sha, CheckEvent)`) is the
shared reader for "which check run decides this context on this commit, for
this event". It lists `actions/runs?head_sha=<sha>&event=<event>` (re-checking
head and event; up to 5 pages) and the commit's check runs (`filter=all`, up
to 10 pages; numeric `total_count` required on every page; a changed count or
repeated id between pages, a check run without a numeric id, more rows than
the count, or an event run without `check_suite_id`, is an error), counts a GitHub
Actions check run only inside the event's check suites, keeps runs with no
suite or app apart as `unattributed` and other events' as `foreign`, and
`src/check_selector.rs::newest(context, app)` is an event-scoped reader: it
requires numeric check-run IDs and returns the largest one (`cmp_id_then_time`).
It is not the steward's required-check selector, which
uses the grouped fail-closed policy in `latest_observation`. Any unreadable or
incomplete page is an `Err`. Callers
decide what an empty suite set or an unattributed row means:
`base_health::merge_group` treats no suite as unread and an unattributed row
as no verdict; `merge_group_stall` treats an unattributed row named for a required context
as unread, no suite as never started (reported, never doomed), and a foreign
row as present. A new reader that judges a merge group, or the
base tip's `push` verdict, should go through it rather than reading
`commits/<sha>/check-runs` by SHA alone.

## A missing key is not an empty list

`validation_signals` reads a merge group's check runs page by page. A page
without a `check_runs` array (an error body, a schema change) used to count as
zero runs, which reported "no receipt decisions" for a group nobody read. It is
now an error and the group reads `unreadable`. When adding a GitHub reader,
treat a missing collection key as an error, never as `unwrap_or_default()`.

## Protected-state caches take the writer-domain lease too

`gate_cost::cache::ReadCache` writes under the protected state tree
(`metrics/gate-cost-cache/`), so creating the directory, storing an entry and
pruning each hold `writer_domain_lease::acquire_for_protected_path`. Without it,
a `shipyard metrics gate-cost` run during a Shipyard PR's macOS local lane made
sandbox-e2e report "sandbox wrote outside its isolated HOME/PATH". If the lease
cannot be had the write is skipped and the cache stops writing for that run; a
cold read is always correct. Any new cache in the state tree needs the same.

## Local validation TMPDIRs live on the boot volume unless redirected

A daemon-owned local validation gets a fresh `/private/tmp/shipyard-validation-*`
TMPDIR (`src/executor/local.rs`, `ValidationTempDir`). Its drop restores owner
rwx on every directory before removing it, because Pulp tests install packs
read-only and `tempfile::TempDir` silently left those trees behind (one held
28 GiB on m3). A killed run still leaves its directory; tartci's reclaim pass
(`scripts/scratch_dirs.py`) removes those after 12 h idle. On a host whose boot
volume must stay clear, export `SHIPYARD_VALIDATION_TMP_BASE=<absolute dir>` in
the daemon's environment; a relative or protected base is refused, not
resolved. Test fixtures that must outlive their process (a path in a static)
belong beside the test executable, never in a kept TMPDIR directory.

## A foreign writer-domain holder is named in the guardian receipt

Sandbox E2E fails with `foreign process entered the production writer domain:
(<pid>,)` when any process other than the production daemon has
`.sandbox-writer-domain.lock` open during the guardian's idle wait. Only a
process that takes (or probes) the writer lease opens that file, so this is a
leased writer or a manual lock probe running at the wrong moment, not an
unleased write. The pid is usually gone by the time anyone looks, so the
guardian now records each foreign holder's pid, ppid, start time and command
line in the receipt (`foreign_writers`, printed by the workflow on failure)
and on stderr. The failure string itself is unchanged because retained-lease
recovery parses it. Do not run `flock`/`lsof` probes against that lock on a
host while a sandbox canary is running: the probe itself is a foreign holder.

## "Prior retained-lease receipt is not safely reconcilable"

Every later Sandbox macOS run fails this way when an earlier run retained the
host lease with a failure shape the guardian does not recognize. Read that
run's `guardian-receipt.json` under `/tmp/shipyard-sandbox-m3-<run>-<attempt>`:
its `failure` names the cause. Three shapes reconcile on the next run: both
restore-production holder inspections timing out on the production
writer-domain lock (`lsof` on a loaded host); an owner end where one
inspection timed out on that lock and the other saw a short-lived foreign
writer (m3, run 39881545054); and a fenced lease whose production daemon was
replaced afterwards, which binds to the current daemon.
Anything else still needs a guardian change; do not delete the lease by hand.

"Actions owner ended before canary completion" with `sandbox_passed: true` in
the canary's `sandbox-proof.json` and a `done` file present was a race, not a
failure: the step touches `done` as its last command and exits, and the
guardian could see the owner gone before it saw `done`. The guardian now
re-checks `done` when the owner ends. The lease is removed either way, so this
never wedges later runs.
## The signing job runs in the `release` environment

The signing job names the `release` environment (tags `v*` only), so it runs
only for `v*` tags. The Developer ID and notarization secrets stay repository
secrets for now (an environment job also receives them, so releases keep
signing); moving them into the environment is a later owner step. A tag push runs the
tagged commit's own workflow file, so the environment is only as safe as the
`v*` tag rulesets; add the tag policy only after they exist. The job still
builds repository code next to those secrets: the environment limits which
refs reach them, not what merged code can do. Adding a job that reads a secret
means classifying it in `scripts/test_workflow_secret_environments.py`.

`SHIPYARD_APP_PRIVATE_KEY` is a secret of the `app-key` environment, which
admits only `refs/heads/main` and has administrator bypass off. The jobs that
name it are auto-release's `tag`, version-at-land's `assign` and post-tag-sync's
`sync`. A tag push cannot use it, so post-tag-sync starts with `workflow_run`
when auto-release finishes on main: a `resolve` job with no secret checks that
the run's commit is on main and finds its `v*` tag, then `sync` runs for that
tag. `hook install` renders that shape whenever `push_mode = "handoff"`. Never
give `app-key` a tag rule. post-tag-sync's legacy `RELEASE_BOT_TOKEN` path stays
a repository secret.

## Release publication waits for attestation

`release.yml` keeps the release a draft until the macOS DMG is attested:
`release-macos-local.sh --upload --defer-publish`, then three
`actions/attest` attempts (30 s, then 90 s backoff), then `--publish-only`.
v0.245.0 published with no attestation after one transient Sigstore TLS error,
and every host's fleet-update refused it ("no acceptable build-provenance
attestation"). If a release is stuck as a draft, rerun the failed
`sign-and-upload-macos` job; do not publish it by hand without an attestation.
That rerun is automatic: the `release-heal.yml` workflow (main pushes, a
schedule GitHub delivers about every 30 minutes, and at once when a Release run
fails) re-runs the failed jobs of the current version's release run after a
20 minute grace (none in the pass the failure triggered), at most 3 attempts,
then fails naming the failing steps (`scripts/release_draft_heal.py`). The signing job's Rust install retries
3 times because the self-hosted runner has lost `static.rust-lang.org` for
minutes at a time (v0.381.0, v0.383.0).

A signing job stuck at "syncing channel updates" is usually LuLu, not the
network: the release Macs' outbound firewall approves per executable path. The
job therefore installs rustup and the pinned toolchain at a fixed path,
`~/.shipyard-release-rust` on the runner user (`scripts/ci_macos_release_rust.py`),
and the owner approves its `rustup` and toolchain `cargo` once per host
(v0.393.0 and v0.394.0 stayed Linux-only drafts while it used a per-run path).
A job that fails with "changed since it was installed and verified" found a
modified toolchain: inspect it before removing the toolchain directory and its
`toolchain-*.sha256` marker. Rerunning will not clear it.
The identity manifest (`shipyard-release-manifest.json`) names each published
asset once. Each per-target package directory holds its own unpublished
`checksums.sha256`; v0.383.0's manifest listed both Linux copies, and
`--publish-only` refused it ("repeats asset: checksums.sha256") after signing,
notarization and attestation had passed. Generation now drops release
metadata names, collapses identical repeats, and fails listing every entry
when two disagree. A rerun into an existing draft replaces the macOS entry
instead of appending. The rerun executes the tag's scripts, so a draft built
by an older tag must have its manifest corrected on the draft before a rerun
can pass.
The live GitHub smoke uses a dedicated read-only token when configured and
otherwise the Actions job token; never route the write-capable release-bot
credential to the binary under test. The smoke remains fail-closed.
## Leftover validation TMPDIRs: owner files, sweep, and `cleanup --validation-tmp`

A killed validation run cannot run the Drop that removes its
`shipyard-validation-*` TMPDIR; on m3 57 of them held 37.5 GiB of the boot
volume on 2026-10-01 and broke a release build with ENOSPC. Each TMPDIR now has
a sibling `<dir>.owner` (the run's pid). A new run first deletes dirs older than
6h whose owner is gone; `shipyard cleanup --validation-tmp [--apply]
[--older-than-hours N]` also handles dirs without an owner file, keeping any that
a live process (`ps eww`) still has as TMPDIR. A failed process listing keeps
everything unowned. The cleanup touches nothing but `shipyard-validation-*`.

## Version-at-land

A normal PR does not edit the plugin manifests, and in `Cargo.toml` and
`Cargo.lock` it edits only dependencies, features, profiles and lints: the
`[package]` table, the build-target and workspace tables and the version line
itself must not change. The read-only version gate refuses anything else,
including an added, deleted, mode-changed or unparseable version file, unless
the PR carries the explicit release recovery trailer. After merge, `version-at-land.yml` is the
single writer and assigns the next versions. It never pushes to `main` (the
ruleset requires PR-only checks): it rebuilds the bot-owned
`release/version-at-land` branch with one cumulative bump commit, keeps a single
pull request open for it, labels it `shipyard:managed` and posts the exact-head
`shipyard/steward-handoff` status. That pull request still needs green required
checks and a reviewer's exact-head APPROVE; the run on its merge is a no-op.

The bump commit also carries `Skill-Update: skip` (and `Doc-Update: skip`)
trailers, computed from `skill_path_map.json` / `doc_sync_map.json` for the
files it edited, because the skill map claims `Cargo.toml` and
`.claude-plugin/**` and the sync gate otherwise fails on the bump pull
request. A kept bump head that lacks a
currently required trailer is treated as stale and rebuilt on the next run;
dispatch `version-at-land.yml` by hand to force that without waiting for a
landing. The gates diff a pull request from its merge base with the base
branch, so a bump that lands while they start is not read as that pull
request's own edit.

On a base without a merge queue the steward's own failed
`shipyard/steward-recovery` status is itself a red non-required context, so
GitHub reports the head UNSTABLE and the steward waits on
`github-merge-state:CLEAN (current=UNSTABLE)` even after every required check
is green. A pass that clears that signal re-reads the exact head and admits it
in the same pass when it is now ready (CLEAN, or UNSTABLE under the
advisory-list rule below). Do not post a success
`shipyard/steward-recovery` status by hand to hurry it: the steward clears it
under its recovery-clear fence.

A steward PR error ending `timed out after <N>ms` on a live read (the
`live pull-request read`, `current-head check identities`, or the merge-queue
snapshot) usually means the shared revalidation deadline ran out, not that
the one call was slow: `<N>` is whatever was left of the deadline. Each read
inside it is capped per attempt and retried once on a timeout, 5xx or dropped
connection, within the same deadline. The PR is decided again on the next
pass; there is nothing to repair on the PR.

When a steward pass is slow or times out, read its `api_calls` (per repository
in `runner steward --json`: REST, GraphQL, cache hits and a per-call-site
breakdown) from a dry run before changing anything. A pull request whose
failure the steward already published costs no GitHub read in later passes;
the pass cache reuses only base-policy and content-addressed reads, never a
review, comment, check, status, queue or pull-request read. The census reads
current-head checks six heads per GraphQL rollup query and rereads a head's
status history over REST only when the rollup shows a new status. See the
[merge-steward reference](references/merge-steward.md#what-a-pass-costs-github-api_calls).

Each steward JSON PR row includes its draft flag, merge state, labels, creation
time, and last push time when repository activity proves it. Use
`claims_read` to distinguish unread comments from a successful read with
an empty `live_claims` list.

The m3 tick (`tools/steward-tick/shipyard-steward-tick.sh`) runs repositories one
after another. `SHIPYARD_STEWARD_PARALLEL=1` (default off) runs up to
`SHIPYARD_STEWARD_PARALLEL_JOBS` (default 2, cap 3) at once, each pass with
`--scoped-lock`, and only when the installed binary's `runner steward --help`
exits 0 within `SHIPYARD_STEWARD_PROBE_TIMEOUT_S` (default 20) and declares that
exact option; otherwise it logs `parallel=off reason=binary_lacks_scoped_lock`
or `reason=probe_failed` and stays sequential. Passes of one owner (one GitHub
App installation, one REST budget) never overlap, so each reads the budget after
the previous pass of that owner has spent it. A worker that exits nonzero logs
`<repo> worker exited rc=<n>`.

Install the tick's launchd agent with `scripts/install_steward_tick_agent.py`,
never by hand: without `ProcessType` `Interactive` launchd runs the steward below
the priority of the builds on its host, and its git steps time out.

The steward ledger (`merge-steward.json`) can be saved by a three-way merge
of what a pass loaded, what it holds and what is on disk, so passes for
different repositories keep each other's entries. No command enables it yet,
and every save is unchanged until the scoped-lock pass ships. See the
[merge-steward reference](references/merge-steward.md#merging-ledger-saves).

A row dated from its head push (a draft, a head with no check yet) reads the
head's committer date once: the answer is fixed by the sha, so the pass caches
it under `steward-read-cache/` beside the ledger. See the
[merge-steward reference](references/merge-steward.md#what-a-pass-costs-github-api_calls).

When a pass exits 1 but a repository's `errors` is empty, read that
repository's `exit_reasons`: one entry per cause (`repo_errors:N`,
`pr_errors:#A,#B` for pull-request refusals such as an unapproved carried
commit, `cancellation_errors:<run ids>`, `rate_limited`,
`uncertain_mutations`, or `unclassified`). It is omitted for a healthy
repository.

It judges each first-parent change since the last `Version-Bump-Applied` marker
on its own, then takes the highest level per surface. A
`Release: skip reason="..."` trailer skips only the change that carries it;
a `Version-Bump: <surface>=skip` is ignored at land (it suppressed #1393's
release for 11.5 h). Before 2026-10-23 the whole range was judged at once, so one
skipped change merged after the marker silenced every later release. Shipyard
sat at v0.344.1 for six days because of it. If `main` keeps landing src changes
but no tag appears, run
`python3 scripts/version_at_land.py --base <last marker> --head origin/main --json`
and expect a non-empty plan.

## Stale ship-state records: `discard --repo` and `prune`

The daemon archives a record when its PR's `pull_request.closed` webhook
arrives and a fresh GitHub read confirms the PR is merged or closed (an open or
unreadable PR, or a record whose head changed meanwhile, is kept), but only on a host whose daemon receives webhooks for that
repository, so other hosts accumulate merged records. `shipyard ship-state
prune` (dry run; `--apply` to archive) asks GitHub about every active record,
follows a renamed repository (danielraffel/pulp is Generous-Corp/pulp now),
and archives only MERGED or CLOSED ones; unreadable means keep.
`ship-state discard <pr>` now refuses when two repositories share the PR
number (spectr #80 and agent-workstream #80); pass `--repo`.
A kept row says why its rename check failed, e.g. `unreadable (rename check:
HTTP 403: API rate limit exceeded ...)`. The rename is found only by the
anonymous probe, because the App token 404s on the old name, so on a host whose
anonymous budget is spent every record under a renamed repository stays
unreadable until the limit resets. Re-run the dry run then; it is not a sign the
PRs are gone.

## First Steps

The queue request reader accepts schema versions 1 through 4 and refuses
anything else. Never tell an operator or agent to seed, submit, repair, or
execute a record with a schema version above 4.

1. Confirm the active repo and dirty state with `git status --short`.
2. Use RepoPrompt for code analysis across Shipyard, historical shipyard-rust,
   and the macOS GUI before declaring parity or implementation gaps.
3. Read the current planning packet before making release/cutover claims:
   `planning/post-cutover-status.md`, `planning/go-no-go-completion-audit.md`,
   `planning/upstream-drift.md`, `planning/documentation-backlog.md`, and
   `docs/plan/README.md`.
4. Use `--mode isolated`, temporary install directories, and sandbox HOME/PATH
   roots for rehearsals that must not touch the active production state.
5. For contributor-controlled revisions or `/shipyard review`, use
   `skills/review-external-contributions/SKILL.md`. The dedicated disposable-VM
   controller is intentionally separate from normal Shipyard targets and must
   fail closed rather than use local, SSH, host-pool, self-hosted, or fallback
   execution. Its untrusted job VM has no virtual NIC; only the trusted
   controller talks to GitHub. Timer activation remains an operator decision.

## Sandbox writer-domain lease

The sandbox E2E contamination audit and production Shipyard share one
host-global OS lock at `.sandbox-writer-domain.lock` under the production state
directory reported by `shipyard paths`, plus a fair-entry
`.sandbox-writer-domain.turnstile.lock`. Production acquires a shared lease only
around each protected filesystem mutation; streamed logs reacquire per append,
while an external child that can write a protected transaction keeps the lease
for that bounded transaction. Idle daemons, read-only commands, and durable
workers between writes own no lease. Each sandbox fixture keeps both exclusive
locks from before snapshotting through the final contamination assertion. Do
not add filename-, PID-, queue-ID-, log-, or evidence-path exemptions: a
protected write is either fenced by the lease or it remains contamination.

The standalone `scripts/shipyard-github-app-token` helper participates in this
same domain when its optional disk cache is under a real Shipyard protected
root. Cache reads and GitHub requests remain outside the lease; cache directory
creation and the atomic token replacement acquire the fair turnstile and shared
domain lease on Unix/macOS. Contention keeps the cache untouched and exits `75`
with `sandbox_writer_domain_overlap`. Windows disk caching remains fail-closed
until private ACL validation and an equivalent writer-domain implementation
exist.

The audit waits up to five seconds for an active mutation. A production
mutation arriving during an audit waits up to 30 seconds, then propagates exit
`75` with the stable `sandbox_writer_domain_overlap` classification. That result
proves overlap: defer and retry after the other side finishes; do not convert it
into a pass or code/test failure. During rollout, restart every v0.108.1 daemon
because it holds the obsolete process-lifetime lease. Pre-v0.108.1 binaries do
not participate at all; drain them and prove exact-binary fleet convergence
before trusting the audit.

If the guardian refuses before any transition because production workers are
active, the workflow may classify that result as a safe INFRA deferral only by
passing the complete receipt through `scripts/sandbox_admission_deferral.py`.
The resulting marker remains valid only while the installed hash, exact
mutation-probe path, absent lease, daemon PID, and live process start identity
still match at both workflow checkpoints. Never treat the deferral as a test
failure, rerun the production work, or accept a missing/null receipt field.

The check for a relay from an older version names the process that holds
`relay.lock` from `lsof -FpR`. A child that the relay just started has the file open
too, so a process whose parent is also listed is not the holder.

On macOS, advisory-lock contention can briefly appear before `lsof` reports its
holder, and a corrected daemon can briefly be the sole reported holder while it
finishes one mutation-scoped write. The guardian may observe only those exact
no-holder or production-PID-only contended states for a bounded stable-idle
window while continuously fencing the production PID/start identity, binary
hash, configuration, and active-worker set. Stable idle selects the corrected
preserve path. Only uninterrupted exact production-PID ownership through the
bound plus exact IPC-reported running-daemon version `0.108.1` selects the legacy
quiesce/restore path, and the current installed artifact must independently
report that same exact version before a destructive stop so restoration is
possible. The post-observation peer, disk-version, identity, and final-holder
proofs share one aggregate deadline so guardian readiness remains within the
workflow receipt budget. Holder observation has its own bound: every exact
production-identity revalidation receives a fresh bounded budget that a slow
`lsof` call cannot consume, while both holder attempts and that identity proof
remain inside one 30-second composite maximum and any shorter caller deadline.
A retained corrected-path lease from the historical
double-`lsof`/near-zero-`ps` timeout may be reconciled only when the failure has
that exact typed shape and the existing lease generation, dead candidate,
mutation fence, unchanged production identity, stable queue idle, and final
writer-lock fence all revalidate. Do not delete such a lease manually or admit
other timeout shapes. Known-corrected, unknown, or running/disk-mismatched versions fail closed under
persistent contention and are never stopped on duration alone. Any
foreign/additional or missing holder sample, identity drift, new worker,
changing or ambiguous ownership, or deadline that does not prove one of those
two states remains a hard failure. Production stop/control must run from stable
`/` with explicit production state
authority, never from a repository checkout that can be unavailable.
Restore retries must adopt an already-live
exact matching production daemon before spawning, but only after bounded
same-connection macOS `LOCAL_PEERPID`-fenced IPC status response and original
stdio identity proof, with repository, version, and active-worker probes all
bound to the explicit production state root rather than candidate or HOME
defaults, so a
post-spawn verification error cannot launch a duplicate or accept a
hung/misdirected process. Retain a live/uncertain restore child across cleanup
retries, but clear a child only after its exit is authoritative so the next
retry can replace it. Retain the machine-wide canary lease from any production
stop request across partial quiesce or restore failure and in the final failure
receipt; release it only after exact
production identity is verified, so another canary cannot overlap an uncertain
detached restore child. Before adopting a different exact production daemon, terminate and
authoritatively reap Shipyard's own retained restore child so it cannot later
acquire the lifetime lock and replace the verified owner. A restored v0.108.1
daemon must report that exact version over same-peer IPC and additionally prove
stable PID-only kernel contention on its lifetime lock before the guardian
releases the host lease, with repository/worker authority and exact process
identity revalidated after the lock proof. IPC readiness or an open descriptor
alone is not enough. After any stop request, never adopt the original PID/start
generation as restored while it remains alive; wait boundedly for it to exit,
then spawn or adopt only a different exact generation. If the corrected daemon
was never stopped and the canary fails before its mutation-fence audit, recover
by proving the exact unchanged production identity and stable idle state without
misreporting the mutation fence as passed, then release the lease. Sandbox failure
artifacts must stay inside the explicit canary or runner temp root; never glob
protected system temp trees.

After cleanup, treat a single daemon IPC status miss as an observation rather
than proof of death: use a bounded status window that continuously rechecks the
exact production PID and requires the configured repository set from the
guardian receipt before accepting liveness. A PID change, process loss,
repository drift, or deadline still fails closed.

Each macOS sandbox guardian also owns its unique launchd registration. It must
publish an fsynced terminal receipt before unloading its exact canonical label;
an active retained-lease reconciliation remains loaded until it reaches that
terminal state. A later canary may recover at most four inert registrations per
run, and only from a private receipt/plist pair that binds the exact label and
canary root. PID incarnation, receipt identity, and a successful full launchd
inventory must agree. Missing, malformed, live, ambiguous, or over-limit
entries are skipped or deferred, never removed by prefix alone. Terminal paths
poll for label disappearance and fail after bounded fallback cleanup, so an
unload regression cannot silently repopulate Background Items.

Opaque recovery-model HOME/TMP scratch lives outside durable Shipyard state in
an identity-keyed OS temporary directory, so a session-independent model child
cannot contaminate the audit. Only its validated durable receipts are published
under the protected state root.

## Merge-queue ownership

When GitHub's live branch queue or evaluated rules require a merge queue,
Shipyard is a validator and queue supervisor, not a second merge authority. A
passing `shipyard ship` calls GitHub's queue mutation with
`expectedHeadOid=<validated SHA>` and waits for GitHub to merge it. The
one-shot `shipyard auto-merge` returns exit 3 while queued and retains
ship-state for later ticks.

For private-free repositories, GitHub may return an explicit null live queue
and its exact plan-entitlement 403 from evaluated rules. That combination can
classify the branch as non-queue-governed, but Shipyard still refuses automatic
classic direct merge. `admin=false` does not prove the authenticated mutation
credential is excluded from every admin, custom-role, ruleset, or GitHub App
bypass path, so a client-side check snapshot cannot become mechanical merge
authority. Use the native merge queue for automatic merging. A manual
maintainer exact-head merge remains outside Shipyard. Generic 401/403 responses,
malformed authority, and a non-null queue still stop or select the queue path.

Never treat queue absence alone as permission to rearm. The PR must first have
been observed in the queue (durably recorded across restarts), and only an
`invalid_merge_commit` removal may be re-enqueued automatically (except by the
merge steward's own enqueue on a merge-queue base, whose retry discipline
refuses it on the same head; the `--arm-unqueued` backstop does not apply the
discipline; see `docs/automated-draining.md` "Ejection guards"). Admission is
also head-scoped: `auto-merge` and the steward's ordinary enqueue read the PR's
queue timeline and refuse a head removed for `failed_checks` /
`merge_conflict` with no new head since, even from a ship-state created after
the removal (another host, an archived state), so re-shipping the same SHA
cannot re-enqueue it; push a fix. Failed checks,
manual/unknown removal, head drift, malformed authority data, or a
403/rate-limit response stop fail-closed. The sole reviewed exception is the
default-off steward flag `--recover-hosted-setup-eviction-priority`: it may use
one write-ahead-audited `jump: true` enqueue for an absent same-head managed PR
only from a durable queue-front pre-removal queue/base-revision witness whose speculative commit
has that base as a parent, plus an exact `failed_checks` timeline event no more than two hours old
and one linked failed required GitHub Actions CheckRun whose sole failure is a
GitHub-hosted setup-only provider-internal DNS outage. Generic setup failures,
self-hosted jobs, incomplete or ambiguous histories, intervening admissions,
base/governance drift, and prior receipts
never authorize the jump.

Use `shipyard --json queue-observe --repo <owner/repo> [--follow]` when an
agent needs a durable, read-only feed of base SHA, open PR heads/checks,
server-owned queue order and merge-group checks, mutation ownership, and
`HOLD` state. Each live tick is one bounded GraphQL query; unchanged polls emit
nothing and back off through 15/30/60/120/300 seconds. The observer writes an
atomic canonical cursor plus an append-only transition log under the Shipyard
state root and takes an exclusive per-cursor lock. It exposes no mutation flag,
does not acquire a mutation lease, and needs no write credential. If a cursor
uses an older integrity schema, the live observer reboots from a fresh
authenticated snapshot instead of trusting the stale cursor. See
[`docs/queue-observer.md`](../../docs/queue-observer.md).

The read-only `shipyard queue-digest` command renders an inventory from those
durable snapshots without contacting GitHub or mutating queue state. Treat its
JSON as a versioned contract: inspect `digest_schema_version` (currently `2`)
before decoding fields. Explicit PR blockers take precedence over an otherwise
green or auto-merge classification. Observer-directory enumeration errors are
incomplete evidence and fail closed; they must not be discarded as if the
entry were absent.

Observer state schema `3` authenticates capture provenance with a separate
`snapshot_integrity_hash` in addition to the semantic `state_hash`; both hashes
and the nested schema must validate before a snapshot is trusted. Missing or
malformed GraphQL connection `nodes`/`pageInfo` fields fail closed, as does a
pull-request URL whose repository path does not match its census. Malformed
top-level GraphQL errors, required policy values, and label/assignee nodes are
fatal rather than silently filtered.

Use `shipyard pr-watch scan --repo <owner/repo>` for read-only flags on stuck
open PRs: the same required-check test failing on two runs (or
"failing on main/pre-existing" when two other PRs fail it too), armed but red
for over 30 minutes with no push, two or more failed merge groups named for the
PR, and a head replaced three times in 24 hours while the base moved. A split
advisory (open over 3 days, over 60 files or 30 commits) only rides along with
another flag. It is a dry run by default; `--post-comments` edits one sticky
comment (comment endpoints only) and `--digest` sends the hourly digest through
`[pr_watch.digest] command`. `shipyard pr-watch replay --since 7d --expect
PR=FLAGS --control merged-clean` runs the same rules over a past window. The
daemon job is off unless `[pr_watch] enabled = true`; its digest is off unless
`[pr_watch.digest] enabled = true` (never `[pr_watch] digest = true` beside a
`[pr_watch.digest]` table: TOML rejects a key that is both, and a table without
`enabled` stays off with a warning in the `pr_watch_pass` event). The keys that
name what this machine runs or reaches, `[pr_watch.digest] command`,
`[pr_watch.handback] cmux_path` and `[pr_watch.handback.hosts]`, belong in the
machine-global config or an untracked `.shipyard.local/config.toml`: every
`pr-watch` subcommand refuses them in `.shipyard/config.toml` or a committed
`.shipyard.local/config.toml`, naming the file, before anything runs. See
[`docs/pr-watch.md`](../../docs/pr-watch.md).

Green-unarmed screening uses the existing bounded worker pool for its capped
candidate set and keeps deterministic input order. A slow GitHub read therefore
cannot serialize the whole watcher pass, while ambiguous or failed reads still
remain fail-closed.

`shipyard pr-watch rules` is the rules-first watcher: one JSONL event per new
condition (READY or new head unreviewed, verdict to route, armed or queued
without an approval of the head, red required check naming its failing tests,
failed merge group, queue removal or stall, approved but unarmed, a HOLD nobody
repaired (`--held-after`), a PR labelled `owner-decision`/`superseded`/`PARKED/*`
(own state, skipped by the stall rules), tartci host alarm, or a line from `--input-events`), each once per key, so a quiet pass
prints nothing. Its first pass with no ledger only records what already holds.
`rules-replay` runs the same rules over a past window. Failing-test names come
from CTest, Python unittest (`FAIL:`/`ERROR:` with a dotted location) and
`cargo test` lines. Every event carries `age_secs`/`age` and a `fix` (what, evidence URL, cause,
command, safe_to_auto_apply, verify); `--reviewer OWNER/REPO=NAME` names who a
head routes to. A live pass prints its reads, checks the App budget first and
backs off (exit 75) under `--min-rate-remaining`, and re-reads a pull
request's whole trail before emitting a trail-dependent event.
`scripts/watch_inputs.py` (`cmux`, `hosts`, `gate-serving`) supplies its
`--input-events` for Codex tab states and gate-host serving; every line carries
a `fix` object (what, evidence, cause, command, safe_to_auto_apply, verify).
`hosts --replay-log ALIAS=PATH` replays a tartci pool-log (`tartci pool log`)
as host events stamped when each condition began, for scoring the host reader
against a past window; live `pool status` keeps no history.
`scripts/rules_watch_score.py` scores a replay against labelled turns. Read
every variant against `--control-shift-hours N`: a recall that does not beat
the shifted events is density, not detection. For persistent conditions
(hosts, Codex sessions), `kind_episode` groups turns no more than
`--episode-gap-hours` (2) apart into one episode. Its per-turn recall credits a
whole episode to one early event, so judge a host reader by the "episodes
recalled at their opening turn" line, not by per-turn recall.

`shipyard pr-watch liveness` exits 1 when this scanning host's last completed
pass is older than `[pr_watch] stale_after_minutes` (45); `doctor --fleet` asks
every host and fails `pr-watch:fleet` when none is scanning. Never add a second
scanner as a backup: each host's ledger dedupes only its own deliveries.

Coverage: every open PR authored by the Shipyard bot is, each pass,
progressing, flagged, or held. Anything else is a gap: flag 8 (`unaccounted`)
calls its owner with why it fell through, and `pr-watch liveness` / `doctor`
name every gap. `red_unarmed` (flag 9) is a required check red for 2 h on a PR
nobody armed.

`green_unarmed` (flag 6) is a PR green on every required check for 2 h that
nobody armed; it is owner-actionable, quotes any "team-lead arms" promise, and
skips drafts and holds (label `shipyard:hold` or `shipyard:no-auto-merge`, or a
`shipyard:hold` line in the body or a comment). Mark a deliberate hold that way.
`ejected_green` (flag 7) is a PR ejected for `failed_checks` whose same head is
now green and that nothing re-armed: the arm guard refuses that same-head re-arm,
so the owner pushes a new head or explains the failure.

`repeated_ejection` counts only merge groups created since the PR's current head
and clears on any passing named group that finishes after the last failure.

`shipyard pr-watch scan --handback` plans the hand-back (dry run): for a PR
with an owner-actionable flag it resolves the owner (steward handoff record,
else the PR body's `whence` marker), probes the session read-only with
`cmux sessions list` (live = `running` or `idle` with its process alive, so an
agent waiting for input still gets called back), and prints the `shipyard:needs-agent` label change, the
`cmux notify` on the live session's surface, and the inbox line it would write
to `~/.local/state/shipyard/inbox/<session>.jsonl` on the owner's host (the
plugin's SessionStart/UserPromptSubmit hook shows that inbox to the agent once,
naming each note's head and age; an unread note whose episode resolved is
retracted).
Owners not live for `unowned_after_hours` are marked unowned on the digest line.
The label comes off when the flags are addressed and also when the PR merges or
closes; for a terminal PR the DELETE is sent even if the scan's snapshot does not
show the label yet (the snapshot can predate the add), and a 404 counts as gone.
A label add re-reads the PR first and is refused if it is no longer open (or its
state is unreadable), because the scan snapshot can predate a merge.
`shipyard pr-watch sweep-labels` lists closed/merged PRs still carrying the
label (plan by default); `--apply` removes it from those only, never from open PRs
or issues, and does not check who added it, so read the plan before applying.
A PR whose owner does not resolve (no steward record, no whence marker) gets no
label; one whose marker is unreadable this pass keeps the label it has.
Every delivering pass logs `wake.raised`/`sent`/`failed`/`resolved` events (with
rung, channels, session, host) to the ledger's `events.jsonl`;
`shipyard pr-watch wakes --since 24h` reports seen rate, p50/p90 latencies, and
open episodes sent but never seen. `sent` is not receipt; only `seen` is.
`seen` is read back from `~/.local/state/shipyard/inbox/<session>.shown.jsonl`
(stamped `shown_at` by the inbox hook, which also runs after every tool call via
`hooks/handback-inbox-poll.sh`, starting nothing when the inbox is empty).
`--deliver-handback` sends, and needs `[pr_watch.handback] enabled = true`; the
daemon delivers when that is on. It never types into a session (no
`cmux send`), never resumes or starts an agent, and never arms or dequeues.

A target with `default = false` is opt-in: `pr`, `ship` and `run` leave it out
unless `--target <name>` (`--targets` for run) or the active profile names it.
When every target is opt-in, `pr`/`ship` push, open and arm auto-merge but queue
no job and write no ship-state; the JSON reports `validation: "delegated"`,
`verdict_owner: "required-checks"`. Do not read the missing ship-state as a
failure or an orphan: `status`, `ship-state list/show`, `landing` and `doctor`
all print `<name>: opt-in, not run (GitHub required checks decide)` for it, and
it is never probed, counted in landability, or reported as a validation gap
unless requested. See [`docs/targets.md`](../../docs/targets.md).

Use `shipyard --json changed-surface-plan --repo <owner/repo> --pr <n>
--target <name>` for the shadow-only exact-head selector. Policy must come from
the authenticated protected base and may contain only reviewed path globs plus
literal baseline/family tests. Never substitute caller regexes, caller-selected
base/head SHAs, `skip-target`, `resume-from`, or diff-cover selectors. A local
head/tree mismatch hard-fails with no receipt; every later ambiguity selects the
full suite. The receipt is telemetry and cannot replace full target evidence.
Schema v2 classifies bounded candidates as mandatory, affected, or extended;
reviewed high-risk families and `full_required_paths` select full. Medium-risk
families add only protected-base-declared literal integration/co-failure tests.
Schema v1 remains accepted as affected-only. Never infer risk from mutable
head-side policy or use an unknown path to narrow the suite.
Use `families_file` for a generated TOML file or `families_dir` for regular
TOML shards. Shipyard reads either source from the authenticated base. Changes
under the shard directory select the full suite.
Release-only families under a Debug target require fresh, non-reused,
same-exact-head evidence no more than 24 hours old from their base-declared
Release target. The evidence must carry that target's own
`validation_build_type`, and neither direct nor active-profile advisory targets
qualify. The evidence must bind a clean pre-execution checkout at the
authenticated head and tree. Use a concrete local secondary target; remote,
cloud, host-pool, and fallback targets are rejected until their source-tree
provenance is captured, and prepared-state reuse must be disabled. Without a
fresh, non-resumed execution of the full contract the plan is policy-blocked,
not redirected into a known-incompatible full Debug run.
See [`docs/changed-surface-selection.md`](../../docs/changed-surface-selection.md).

Metadata/docs-only authority is a separate trusted machine-global fast path.
It may clear native targets only for a complete exact base/head/tree/path
closure covered by narrow repository globs and exact required contexts bound
to their GitHub App or status-actor database identity. Only terminal
`SUCCESS` counts. Shipyard reobserves the protected base, PR head, and hosted
checks at worker start, carries an immutable crash-consistent receipt, and
runs the controller outside native-worker capacity. Unknown paths, incomplete
pagination, stale or replaced checks, producer/policy/SHA drift, malformed
config, or receipt uncertainty retain ordinary full validation.

The first build-once/shard-many surface is also shadow-only and default-off.
Its pure canary admission accepts only Pulp's exact numeric repository identity
and slug plus its mac target, with an M3 builder and a freshly observed M1 LAN
worker. Preserve the bound exhaustive inventory,
fixtures, dependencies, `RUN_SERIAL` fleet exclusivity, and resource locks;
require exact host-local cache generations and authenticated persistent,
normalized, non-temporary host-declared staging roots.
Reject stale/offline/Tailnet-only observations, mismatched capabilities or
cache identity, timing evidence from another exact manifest or target, savings that do
not meet both 120 seconds and 10 percent, or transfer/dispatch overhead above
15 percent of shard work. M5 remains optional and excluded until roaming
recovery is proven. No v1 canary decision dispatches work or satisfies merge
readiness.

Bounded execution remains machine-global default-off. For a controlled canary,
use `changed_surface_execution.mode = "shadow_compare"` in trusted global
config; the repository cannot enable it, the queued command is exact-bound,
and the repository adapter must keep the full result authoritative while
writing selected-vs-full receipts. A same-base keyed canary may instead use
`changed_surface_execution.mode = "same_base_canary"`; it is shadow-only and
requires the keyed pass to bind to the full-shadow record from the same
invocation and pinned base. Missing or mismatched pass-1 evidence is
inconclusive. Do not use `authoritative` without reviewed
graduation evidence and a machine-global
`changed_surface_execution.accepted_shadow_policy_digests."<owner/repo>".<target>`
entry that exactly matches the protected plan. Repository and target scope are
both authorization boundaries. The legacy scalar remains compatible only by
itself; replace it atomically when migrating because mixed scalar/scoped policy
is ambiguous and fails closed.

The `parallel-proof-canary` command is machine-global default-off and exposes a
one-shot plan/apply seam; apply also requires a trusted digest-pinned native
adapter and complete reviewed invocation-authority digest. Core contains no Pulp
commands or personal host defaults.

Schema v3 also binds nonempty baseline and per-family `CMake` producer-target
lists. It may replace only the exact protected `build` and `test` stages as one
`build_and_test` transaction. In `shadow_compare`, the repository adapter must
build selected targets and run selected tests first, then execute the original
full build and test path as authority. Missing or ambiguous target projection,
or a partial-stage substitution, fails closed.
Do not resume schema-v3 changed-surface execution from `test`; Shipyard first
authenticates every eligible plan in a read-only preflight, then refuses before
persisting activation or substituting any target because the request could
skip producer builds and test stale warm artifacts. If every plan is schema v2
or ineligible, Shipyard preserves the original stages and resumes the ordinary
test stage without a second observation or activation. Restart schema v3 from
`build` or start a fresh validation.

After a shadow comparison completes, use `shipyard --json
changed-surface-trial-status --repo <owner/repo> --pr <n> --target <name>
--head <sha>` to read its immutable activation and single adapter result. The
command reports `collecting` (exit 3), `ready` (exit 0), or `rejected` (exit 1)
and fails closed on ambiguous files, identity/digest drift, nonzero results, or
invalid timing. For schema-v3 build-and-test trials, its selected total includes
receipt verification and it reconstructs the full-build estimate from selected
build plus the warm incremental remainder before reporting savings or speedup.

### Live test reuse is shadow unless one variable reads exactly `live`

Skipping an executable's build and tests because its source key equals the
planned base's is gated by a repository variable whose name comes from the
protected-base configuration. Only the exact value `live`, read fresh, acts;
`off`, unset, `LIVE`, an unreadable variable and a stale or future-stamped read
are all shadow (`changed_surface::live_switch::SwitchReading`). Never create the
variable to "enable shadow": absent already is shadow. `shipyard reuse trip
--apply` writes `off` before touching the issue, so a failed issue call still
leaves reuse off, and an unreadable variable is written `off` rather than
skipped. It refuses when the open issues cannot be listed, since acting then
risks a duplicate. Run it from the host or scheduled job that observed the
failure: a PR workflow can read the repo's secrets, so a trip it performs is
not evidence of anything.

### Reuse records from the local lane stay on the host

`reuse_record = true` on a local validation exports a fresh
`SHIPYARD_REUSE_RECORD_DIR` to the stages and files it afterwards under
`<state>/reuse-records/OWNER__REPO/` only if a parsing `job.json` was written;
the run log's last `=== reuse-record: ... ===` line says kept or why not. A
recorder failure never changes the run's verdict, so read that line rather than
the exit code to know whether a record exists. `select_candidates` checks
platform before anything else (a record from another OS can carry a plausible
toolchain string), refuses an unmerged commit, a record the format marks
unusable, and one that states its platform or toolchain as empty or `unknown`:
unknown is a refusal, never a match. It does not compare toolchains: the lane
picks among the candidates after its configure.

### Keyed shadow runs measure reuse; they never skip

When the protected base declares `executable_reuse`, a `shadow_compare` host
turns a build-and-test plan into `keyed_full_shadow` or `keyed_bounded_shadow`.
The configured build and full tests still run with their own verdict; the
trial reports `keyed_shadow_recorded` with `would_skip_count` and
`false_skips`, never `ready`. A result claiming `graduation_eligible` is
rejected. The key code comes only from the base, byte for byte (never through a
trimming git helper: its digest is over the exact bytes). When no record
qualifies, read the `executable_reuse_*` diagnostic in the trial directory
rather than assuming the run was keyed. A keyed result stays `collecting`
until its `rederivation-<result sha256>.json` exists; both ship completion
paths write it before merge readiness, the daemon sweeps missed ones at start,
and `shipyard reuse rederive --pr N --target T --head SHA` (or
`rederive-sweep`) does it by hand. Never delete `refusals.json` to "reset" a
host: the second refusal there is what turns live reuse off.
Separately, one sampled failure, one false skip or one would-skip executable
rebuilt to different bytes trips the switch at once (`trip_reasons` and
`key_blind_candidates` on the receipt); a null field is no information, not a
pass and not a trip.
A re-ship of a head with a new candidate set runs keyed again in its own
`payload-<sha256>/` directory; trial status says which run decided
(`verdict_source`) and lists them all (`keyed_runs`). Past 8 payloads per
head, or a changed activation for the same payload, the ship runs unkeyed
with an `activation_conflict` diagnostic instead of failing; look for
`activation_conflicts` in trial status before calling such a head's lane
"unkeyed for no reason".
A keyed plan whose result has `executable_reuse.bound: null` and a
`derived.status` starting `error: binding` ran unkeyed because the adapter
could not use the binding file the payload named; its re-derivation is
`not_derived`, not a refusal, whatever reason word follows the prefix. Any
other `error:` status is the runner's own derivation failing. That is
`not_derived: runner_error: <first line>`, shown in trial status as
`keyed.runner_error`, and never counted toward the trip. A refusal an older
Shipyard counted for such a run is withdrawn on the next re-derivation, by
the sweep or by `shipyard reuse rederive`. The host substitutes `{build_dir}`
from the result's `derived.build_dir`, the absolute string the runner used,
falling back to the binding's. A verified run echoes `binding_sha256`. A selection over the 5,632-byte payload
cap falls back with `fallback_reason: "selection_payload_over_cap"` and
`payload_bytes` in its fallback diagnostic; count those before redesigning
the cap.
A keyed plan stages the newest clean `read-audit.json` from the protected
branch's `read-audit-nightly.yml` and binds it as `audit: {status: staged, ...}`;
with none (`audit: {status: none, reason}`) it still runs keyed but keys
nothing, and trial status marks it `reuse_observation: false`. A staged
report counts only when the result's `derived.audit.status` is `applied` and
the hashed key manifest says `producer.audit_status: clean`; otherwise the
audit reads `staged_unconfirmed: <why>`. Count only
`reuse_observation: true` keyed runs as reuse evidence. A keyed full shadow's
result and key manifest list every test and executable (Pulp's: 1.4 MB and
1.8 MB), so trial status reads both up to 16 MiB; small receipts keep 1 MiB.
An unreadable or oversized receipt is reported by its own reason, never as a
missing record time or "no key manifest". `selected_returncode` is optional
only where no selected leg ran (keyed full shadow, `refused_fallback_full`).
`{audit_report}` in a
base command is the staged path; add it to a project's commands only after
every host runs a Shipyard that knows it. The shadow planning
receipt's `authoritative_execution: not_observed_by_shadow_planner` never
changes after a run, so prove execution from the trial result receipt.
An activation receipt's `schema_version` must equal its plan's: the trial
reader rejects any mismatch as `invalid_shadow_activation_contract`. Shipyard
0.274.0 and 0.275.0 wrote 2 for schema-3 `build_and_test` plans, so every
trial those versions activated reads rejected. Re-run it on a fixed version
rather than reading the old evidence.
`shipyard --json reuse records --target <t>` answers "could a keyed plan bind
anything on this host right now?" with the same rules the ship path uses; read
its `no_base` refusal counts before assuming the store is empty. `records[]`
judges every filed record (`bindable`, `candidate`, `reason`) with the same
rules, `--sha <commit>` narrows that list, and `changed_surface_execution_mode`
reports the host's trusted mode.
The command is evidence inspection only: it never changes machine mode,
accepted policy digests, queue state, or merge readiness.

When a PR base is stale in `shadow_compare`, keep `stale_base` as the
authoritative full-suite reason. Shipyard may still compute a shadow-only
selection from the complete old-to-live base delta and an exact conflict-free
integration tree. A bounded result executes selected-versus-full only inside a
content-addressed, fenced checkout of that integration commit; activation,
tracked content, submodules, cleanup intent, restart recovery, and the terminal
receipt must all preserve the same repository/PR/head/tree, old and live base,
merge base, policy/workflow/validation-contract, changed-path, and integration
identity. Reuse is exact-identity only. Any drift, conflict, incomplete
observation, unmapped/full-required path, replay, or semantic disagreement
invalidates or selects full. The result always remains
`blocked_until_current_merge_tree`: it is comparison telemetry, never merge
authority, an automatic rebase, or permission to mutate a runner or PR.
To count why stale-base trials fell back, read `stale_base_reason` from
`changed-surface-trial-status`, not `reason`. `reason` is the trial's
own state token (`stale_base_full_required`). `stale_base_reason` is the
planner's cause (`selector_policy_or_workflow_drift`, `test_topology_drift`,
and so on). The field appears only once the receipt has passed identity
validation, so a status without it is a rejected receipt, not a missing
cause.

Prospective pre-push selection is only a transport optimization and is also
machine-global default-off. Shipyard permits one non-delete branch update and
authenticates the actual `core.hooksPath/pre-push` against the protected base:
it must be a tracked regular file with the platform-valid Git tree mode
(executable on POSIX), not a symlink, and its bytes must remain unchanged
across the push. Shipyard owns the private result directory,
nonce, and receipt identity; the hook must bind the exact head, tree, changed
paths, selected tests, and hook digest. Any ambiguity or identity drift falls
back to the full authoritative validation contract.

The selector library also understands schema-v2/v3 protected-base
`execution` declaration for a future controlled promotion. It remains inert
unless orchestration explicitly supplies the exact planner input again, the
unaltered validation and workflow contract digests, a proven POSIX command
transport, and a trusted machine-global enable bit. Shadow policy, an unset
machine switch, unsupported transports, full/high-risk plans, stale identity,
or any malformed digest retain the ordinary full suite. The bounded command
contains only a size-limited authenticated receipt payload; it never embeds a
regex or caller-selected test expression. Defining this policy is not itself
activation: until the ship/queue path durably snapshots and substitutes the
plan, full validation remains authoritative.

Formal GitHub stacked pull requests are a separate merge lifecycle. Shipyard
reads the protected base's top-level `stacked_pr_mode = "off" | "observe" |
"apply"` together with `PullRequest.headRefOid`, `stack`, and `stackEntry` at
each merge or enqueue mutation boundary, including `shipyard runner steward`.
The default is `off`; detection remains active and refuses the unstacked path.
`observe` emits a deterministic `stacked-pr-plan=<json>` receipt bound to the
full PR head, repository, PR, stack number/size/position, and stack base. The
receipt always says `github_mutation=false` and
`required_checks_suppressed=false`: it is telemetry after normal validation,
not evidence and not a check waiver. `apply` parses so configuration drift is
visible, but is structurally unavailable (NO-GO) until Shipyard durably models
GitHub's asynchronous request UUID and result polling. A trusted machine-global
top-level `stacked_pr_mode = "off"` is the conservative fleet override; global
`observe`/`apply` is rejected so a machine cannot broaden repository policy.
Invalid values, unreadable policy, partial stack metadata, or an observed head
different from the validated head fail closed before GitHub mutation. Ordinary
unstacked PRs retain the existing merge path in all three modes. Validate each
stack layer, then use `gh stack merge <pr> --merge` for the manual pilot. A
classic-boundary GraphQL exhaustion permits read-only REST identity recovery,
but never REST merge mutation; automatic classic merge returns exit 10. GitHub
requires the asynchronous endpoint for formal stacks, and queue admission plus
re-enqueue inspections remain fail-closed.

For fleets, configure exactly one mutation host in the trusted machine-global
`config.toml` reported by `shipyard paths` (never in tracked project config):

```toml
[merge_queue]
mutation_machine = "studio"
```

Each box must have its stable `shipyard runner tag`. Validation can execute on
any host, but a non-authority host must fail before queue mutation. Use
`shipyard merge-queue hold --reason "<incident>"` on the configured mutation
machine as the authority stop and `shipyard merge-queue status` there to verify
it. Propagate the hold to other hosts when consistent fleet status matters. Do
not resume until the incident owner has restored the intended queue order.
Queue writes are serialized process-wide and recorded in machine-global
`merge_queue/mutations.jsonl`.

For release rollout, configure absolute sibling `shipyard_bin` and `github_cli`
paths named `shipyard` and `ghapp`. Machine-global command auth must be exactly
wrapper + `token --app-id VALUE --private-key ABS --repo {repo_slug}`. Direct
`ghapp` resolves only that shape through its sibling Shipyard after grammar and
repo validation; the wrapper pins API, cache, and resolved repo arguments.
The `ghapp` grammar (`GHAPP_COMMAND_GRAMMAR`, pinned by the digest in
`scripts/fixtures/ghapp-native-help-digests.tsv`) is checked row by row against
native `--help` of every fleet gh version; re-run that check on each host before
changing either. Native gh 2.100+ withholds a response containing terminal
escape sequences unless `--allow-escape-sequences` is passed, and 2.94 has no
such flag, so the wrapper owns it: it accepts and drops the flag, adds it only
when the native `--help` lists it, and neutralizes escape sequences in job logs
(`api …/actions/jobs/N/logs`, `run view --log/--log-failed`), `pr diff`, and any
`api` call that asked for them. Binary endpoints (`runs/N/logs` archives) are
never rewritten. `pr diff` and `run download` are read-only and allowed; `pr
edit` stays outside the grammar and prints its exact `ghapp api -X PATCH …`
equivalent. The native-help probe must read the whole help text before
matching: `gh … --help | grep -q` under `pipefail` fails whenever grep exits
first and gh dies of SIGPIPE (exit 141), which silently skipped the flag and
left `api …/logs` refused after release.
`attestation verify` is allowed only with a local `--bundle`, one local
artifact path, exactly one of `--owner` or `--repo` naming `danielraffel` or
`Generous-Corp`, and the policy flags `--signer-repo`, `--signer-workflow`,
`--cert-oidc-issuer`, `--cert-identity`, `--predicate-type`, `--source-ref`,
`--source-digest`, `--deny-self-hosted-runners` and `--format json`. It never
mints an App token: native gh runs with every GitHub token variable unset and
with `HOME` and `GH_CONFIG_DIR` both set to an empty private directory, which
hides `hosts.yml` and the macOS login keychain. `--custom-trusted-root`, `--bundle-from-oci`,
`--hostname`, `--limit`, `-R`, short spellings and the other `attestation`
subcommands stay refused.

On macOS, `install.sh` and `shipyard update` install only the Developer ID
release (identifier `shipyard` / `shipyard-workstream-provider`, team
`95CX6P84C4`, checked with `/usr/bin/codesign --verify --strict -R=...`). A
binary that fails is never executed or installed, and the previous pair
stays. On macOS `shipyard update` refuses a target tag whose installer
predates the check (older installers write in place, so nothing could undo
them), before running it (`src/app/update_cmd/install_identity.rs`).
install.sh always runs `/usr/bin/codesign` (its tests rewrite a copy, never
the environment) and no longer re-signs ad hoc. The owner-only developer mode is documented in docs/install.md; agents
never use it.

`shipyard update` never installs the ghapp wrapper: `~/.local/bin/ghapp` runs
the generation named by `~/.local/bin/ghapp.shipyard-generation`, and only
`shipyard runner fleet-update` publishes a generation and moves that selector.
`src/auth_generation.rs` reads the selected generation's bundled Shipyard
version; `shipyard update` (outside a fleet rollout) and `shipyard doctor`
(`ghapp-generation`, advisory) warn when it differs from the CLI and print the
exact `shipyard runner fleet-update --to vX --all-hosts --apply` to run.
Old generations accumulate (about 42 MB each), so `shipyard auth generations
prune [--dry-run]` deletes them; it also runs after a generation switch and from
`shipyard update` and the fleet update transaction. It keeps the current and
rollback generations, any still referenced, and the five newest others, and
touches only 64-hex directories directly inside the generation root.
Also configure explicit `shipyard_mode`, `shipyard_global_dir`, and `shipyard_state_dir`
on every remote `[host_class.<name>]`. Review `shipyard runner fleet-update
--to vX.Y.Z --host-class <class>` and then use the same command with `--apply`;
do not assemble per-host SSH/install pipelines. Repeat `--host-class` only for
a reviewed ordered subset, or use explicit `--all-hosts`. Missing, unknown, and
duplicate selection fails closed; apply stops before later hosts after the
first failure. The release's install.sh installs the controller-staged asset
through a curl shim that also serves a `checksums.sha256` with the SHA-256 the
controller pinned, so an install.sh that refuses releases without a checksums
manifest still installs over fleet-update.

On macOS, the update runs with the system's per-user temporary directory so
ghapp's private parent stays outside shared `/tmp`. When the command fails, the
`host_result.error` receipt includes bounded, redacted stderr and stdout tails.
The remote command reports which step failed even when a check prints nothing.

Set `[fleet_update] rollout_order = ["canary", "next", ...]` in machine-global
config to choose the canary; unset keeps host-class declaration order. A name
declared but not selected for the run is skipped, an undeclared name is
refused, and the local controller still rolls last. Before a staged `ghapp`
generation publishes its selector it must pass `api rate_limit` and a GraphQL
`viewer` probe on that host, so a broken wrapper never replaces a working one.
`shipyard status` warns when the CLI and the active `ghapp` generation differ.
A failed rollback files one `fleet-reconcile: <tag> could not reach the fleet`
issue per tag. Nothing closes it when the condition clears, so run
`shipyard runner fleet-update --close-stale` (a dry run that lists the open
issues whose tag has no terminal record or quarantine in this controller's
ledger) and add `--apply` to comment with the clearing evidence and close them.
It refuses when this host has no rollout ledger, when the search matches more
issues than one page returns, and on any open issue whose title is not an exact
alert title; each is a fail-closed stop, not a guess.

On macOS the transaction **activates only the Developer ID release**. Right
after the release binary is staged, and before anything public moves, it runs
`/usr/bin/codesign --verify --strict -R=<requirement>` on it. The requirement
is identifier `shipyard`, an Apple-anchored Developer ID Application
certificate, team `95CX6P84C4` (`src/release_identity.rs`). macOS privacy
(TCC) grants follow that identity, so any other binary, such as an
installer's ad-hoc re-sign or a local build, would be a new identity that
raises prompts nobody answers on an unattended host. A binary that fails the
check, or a missing codesign, exits 78 with
`SHIPYARD_FLEET_ACTIVATION_REFUSED=not-developer-id-release`. The receipt says
`refused to activate: ...`, the stage and lock are released, and the active
generation stays selected. There is no override. The install runs with
`SHIPYARD_NO_ADHOC_FALLBACK=1`, so install.sh never strips the release
signature to get a binary to launch. `shipyard doctor` reports the active
`~/.local/bin/shipyard` against the same requirement (`release-identity`,
advisory). `shipyard runner fleet-status` prints one `shipyard:` line per host: the
version, whether it is the Developer ID release, and that host's TartCI
tool-freshness verdict (`current`/`behind` and the latest release). The line
is informational and never makes a host unroutable.

Every applied host is then **independently verified** in a fresh process:
- the installed `shipyard --version` must equal the target;
- `daemon status` must answer as that version from the refreshed pid (the daemon's pid file, alive);
- when the release ships `shipyard guards`, the rollout runs `guards install`, whose exit status and per-guard actions are authoritative, and requires `guards status` current. A differing guard that is replaced is named in the receipt (`guards_replaced`), never overwritten silently.

A host whose transaction may have committed is **rolled back automatically**
when any of these happen:
- it fails verification;
- its evidence is rejected;
- its binary pair disagrees with the first host;
- it times out.

The version it ran before, read by a separate probe before the update, is
reinstalled through the same governed path and verified. The receipt says
"rolled back to vX". If no governed earlier version exists, or the rollback
does not verify, the receipt says "ROLLBACK ... FAILED; the host needs an
operator" and the run exits 7 (`verdict: rollback_failed`). Either way no later
host is attempted.

The **first host that can be smoked is the canary.** After it verifies, the
binary just installed there runs `runner admission-clean` read-only (never
`--apply`) once per repository the host serves (`[fleet_update] smoke_repos`
overrides; `smoke_base` defaults to `main`) with the host class's own `labels`,
against a throwaway `--state-dir`. The production state dir holds the
observation lock every TartCI admission takes, and a contended lock defers
before any GitHub read, so a broken binary could pass on a busy host. `admit`
(exit 0) passes; `defer` (exit 3) passes only with a reason that follows a read
(`observation_in_progress` and `stewardship_in_progress` do not); the verdict
must name the requested repository. Anything else rolls the canary back and
stops the rollout before any later host is touched (receipt event
`canary_smoke`). Version and daemon checks cannot see a release that installs
cleanly and then fails every GitHub read: v0.302.0-v0.307.0 did, and the
rollout carried it to every host. A host with no repository or no labels is
`skipped` and the next host becomes the canary; a target older than v0.94.0
(decided from the tag, not from a probe) is `skipped`. `--skip-canary-smoke` is
for an emergency rollback while GitHub itself cannot be observed.

Fleet-update's remote scripts select a `python3` that actually runs (Homebrew
first). Naming `/usr/bin/python3` made every fleet-update to a Mac whose Xcode
license had lapsed exit 69 -- including a rollback -- while a plain
`shipyard update` on the same host worked. The immediate host fix is
`sudo xcodebuild -license accept`.

A refreshed daemon whose launch argv omits its watch set fails fleet-update's
launch binding (`launch identity: rendered argv sha256 … != loaded argv
sha256 …`) and rolls the host back. That was a refresh on a host with no
running daemon: `daemon run` without `--repo` defaulted to the fleet. Spawn
sites now pass the resolved default explicitly, so the refresh run by the
release being installed binds whether or not a daemon was running.

`--lagging-only` reads each selected host first and skips
hosts already at or ahead of the target. Reinstalling such a host cannot be
rolled back and restarts its daemon. The release stage always uses
it. The controller's own
(`ssh`-less) host class is always updated last, and one controller lock spans
apply, verify and rollback (a second rollout exits 75).

A release is done when the fleet verifies it. `scripts/release-macos-local.sh`
ends with that verified rollout (exit 6 naming lagging hosts; the published
release is never reverted; `--no-fleet-rollout` opts out with a warning). The
stage hands over with a warning when the Mac declares no
`[host_class.*]`.

For releases that reached GitHub another way, TartCI self-update rolls the
release out: first to the canary host (m5), then to the other hosts after a
2-hour healthy soak (they also wait for the steward host to verify the release;
see tartci `fleet/tool-rollout.json`). `tartci fleet-macos tool-freshness` reports each host's
installed version, and fleet-liveness alerts when self-update is halted,
starved or failed. To roll hosts by hand, use `shipyard runner fleet-update`;
`shipyard doctor --fleet` shows each host's version against the latest release.

A host whose install guard (`fleet-auth-support.guard` in its state dir) is
held, by a running Sandbox canary or another install, refuses before any
change with exit 75 and `SHIPYARD_FLEET_HOST_BUSY` on stderr; the rollout stops
there as **deferred** (verdict `deferred`, exit 75) and nothing is rolled back.
The rollout ledger is production persistence in the protected state tree: a
change that leaves it as it was does not rewrite it, and every real write holds
the shared sandbox writer-domain lease, so it waits for (and then defers to,
exit 75) an exclusive Sandbox audit.

A host without the daemon launcher has nothing to restart its daemon after a
reboot. The fix is `shipyard daemon launcher install`, run at that host's
console because it needs a one-time macOS approval, so never run it over SSH.
An active launcher counts as reboot-safe only when `daemon launcher status`
reads `survives_kill_and_reboot: true`; `false` gets `shipyard daemon refresh`,
which rewrites the plist. A daemon that is not running gets `shipyard daemon
refresh`.

A failed rollback, whether it happened in the release stage or an
operator's `fleet-update --apply`, is terminal for that tag immediately and
alerts at once. The host is **quarantined** in the controller's ledger. Every
fleet-update skips it until `shipyard runner fleet-update --clear-host
<class>` is run after the host is fixed; that also makes its tag
eligible again. A host that must stay on a release is declared in the controller's
machine-global config as `[fleet_pin.<class>]` with `tag`, `reason` and `expires`
(all required). fleet-update skips a live-pinned host; `doctor --fleet` shows the
pin and fails once it expires or the host runs another tag, so a pin can never
make a host quietly stale.
When every selected host is quarantined, `fleet-update --apply`
exits 10 (blocked) instead of reporting an empty verified rollout, so an
unattended caller sees the stall at once rather than release after release.
Rollback follows only failures that may have changed the host:
- a timeout of the update command;
- evidence that could not be collected after the command exited 0 (the host runs an unverified build, which is never treated as current);
- rejected evidence, pair-hash drift, or a failed verification.

A failure before the update command started (including a controller-local
probe timing out) touched nothing and is never rolled back. Alerts find their
issue by exact-title search, not by scanning one page of open issues.

**Exactly one controller.** Only one Mac may declare `[host_class.*]` and run
fleet-update. Two controllers would race each other's
rollouts and rollbacks on the same hosts, and each only holds its own lock.
Shipyard can check this only from the controller: every probe reads each remote
host's machine-global config, and a remote host that also declares host classes
is flagged by `shipyard doctor --fleet` as a
second controller. Remove the host classes from any Mac that is not the
controller.

**Adding a machine is adding its `[host_class.<name>]`** (plus its tartci
profile) to the controller's machine-global config. Nothing in Shipyard names a
host. `fleet-update --all-hosts` and `doctor --fleet` enumerate the configured
classes, so the new machine is probed, rolled, verified and rolled back like
the others from the next rollout.

For targets v0.134.0 and newer, the fleet transaction stages the exact
release-matched CLI, helper, wrapper, and typed context in a private,
content-addressed auth generation. Starting with v0.137.0, that generation
also contains the mandatory release-matched `pr-close-guard` and advertises
the mutually exclusive `auth-selector-v2` contract. A v0.134-v0.136 fleet
client must reject that target wrapper before publication; first install a
v0.137-or-newer controller through the supported exact-release path, then run
the governed fleet transaction. The first v0.137 activation publishes a
digest-bound, regular-file public trampoline only after legacy readers drain.
Later updates never replace that public file: they atomically move an
owner-private generation selector instead. The trampoline reads the selector
once and executes the selected immutable wrapper; that wrapper resolves the
CLI, context, helper, and close guard from its own generation. The v4 journal
binds the trampoline, selector, and complete cohort while retaining bounded
v2/v3 recovery compatibility. Crash recovery rolls back before validation and
rolls forward after validation or commit. Do not remove a published generation
during rollout because an already-open reader may still require it. Preserve
generation count, total bytes, and free disk in each host receipt; any future
reader-aware garbage collector remains a separately reviewed, dry-run-only
operation.

A fleet update runs the transaction script of the binary already installed,
while the wrapper and installer in the new generation come from the target
release. So a host updating from a release that predates the sibling stamper
can build a generation with no `verdict-session-stamp` member and no
`stamper_sha256` or `stamper_mode` keys in its manifest. The `ghapp` wrapper
follows the manifest: a generation that declares `stamper_sha256` must carry a
member with that digest, a generation that declares neither key uses the
shared guards stamper, and a stamper member the manifest does not declare, or
a missing manifest, is refused. The installer also writes the `sy` alias as a
relative link, because the update stages into a temporary directory that is
renamed into place.

`ghapp` never puts the App token in an environment variable, so gh's children
and guards do not inherit it and `ps -E` or an environment dump cannot capture
it. Native gh and the guards get `GH_CONFIG_DIR`, a private per-call directory
(0700) whose `hosts.yml` (0600) holds the token and which is removed when the
wrapper exits. A process of the same user can still read that file while the
call runs. A script that needs the raw value asks `"$GHAPP_REAL_GH" auth
token`; do not add an exported `GH_TOKEN` back to the wrapper.

The carry check hands the guard `GHAPP_REAL_GH` as an absolute path: a bare `gh`
is resolved against the guard's trusted `PATH` first, and the variable is unset
when nothing executable is found. `shipyard runner steward-invariants` reports
a `carry_env` row that runs the bundled guard's `--self-test carry-env`
preflight, so a steward whose gh cannot reach the credential mirror shows up as
a failed invariant instead of a silent refusal on every pass.
The probe resolves its `token_command` placeholder from the first repository in
the fleet list, never from the working directory: the tick runs from a directory
with no GitHub remote, where the placeholder has nothing to resolve from.

Machine-global `token_command[0]` must name the stable public `ghapp`
trampoline, not a path inside `auth-generations`. To repair a v0.137-era direct
generation binding, run `shipyard auth helper-argv --wrapper <public-ghapp>
--repo <owner/repo>`. The repair is deliberately narrow: it validates the full
manifest and every installed generation member, acquires the writer-domain
lease, proves the live selector and configured generation still agree, re-reads
the command, then atomically replaces only its first argument while preserving
the owner-private 0600 TOML. Any selector/config disagreement, unmanifested or
tampered member, public-trampoline mismatch, or concurrent command change
refuses without mutation.

Before any host can mutate, Shipyard resolves the exact annotated tag object,
commit, tree, release ID, checksum-manifest asset, and macOS DMG asset. It
streams both assets by immutable ID into owner-private hard-capped staging,
verifies the exact declared byte count, GitHub SHA-256 values, and manifest
entry, and requires DMG `gh attestation verify` proof from
`danielraffel/Shipyard/.github/workflows/release.yml` at the exact tag ref and
source commit. A tag string or locally asserted receipt is never source
authority. A missing DMG attestation keeps the release ineligible. Shipyard
uses one process-tree deadline for the producer and bounded nonblocking capture
so overflow, partial files, noisy diagnostics, or escaped pipe holders cannot
grow disk use or wedge cleanup. Shipyard
closes the authority-mint window by re-reading the tag, release ID, and asset
inventory, then freezes that exact authority for the rollout. Each host must
return the frozen authority and platform-asset digests; Shipyard never remints
authority between hosts, and any receipt or cross-host pair-hash mismatch stops
every later host.

A successful typed host receipt includes the full authority plus before/after
primary and `shipyard-workstream-provider` path, version, and double-observed
SHA-256, CLI/daemon identity, configured runtime paths, and repository
preservation. Pre-install provenance is explicitly unverified; only the
post-install pair is bound to the verified authority digest. Older
fleet-update releases starting at v0.127.0 required both pair members, while
rollback tags from v0.100.0 through v0.126.x required the companion absent;
the current client does not target those releases. Fleet rollout requires a self-contained machine-global command auth
helper because inherited secrets are deliberately stripped. The updater stages
the entire exact-tag installer before execution. The first transition from
v0.130.x or older to a resolver-capable target requires an ordinary exact-tag
update on each host, then migration to the exact machine-global wrapper command;
without that predeployment the governed fleet update refuses before download or
mutation. It refreshes daemons only after
the staged binary passes its smoke, then runs the installed binary's resolver
probe at the exact configured mode/global directory before transaction commit.
During that first replacement only, the resolver also accepts the legacy
repository-routed wrapper's single newline-terminated `ghs_` token shape; it
accepts the token body as opaque ASCII within a hard size bound, and
rejects other prefixes, missing or extra lines, controls, and malformed output.
The accepted token is used only to fetch the exact frozen release assets before
the transaction installs and proves the current JSON wrapper.
The committed transaction streams the typed daemon-refresh receipt directly;
`INT` and `TERM` always remain nonzero, so a refreshed daemon without a complete
receipt cannot be reported as a successful fleet update.
The wrapper's mandatory strict 0600 non-symlink context preserves those runtime
arguments for direct calls; manual installs must provision the typed default
context. The current fleet creates and probes it for targets v0.134.0 and
newer. Probe failure rolls back helper, wrapper, context, CLI, and companion.
Older fleet-update releases v0.100.0-v0.130.x used the compatible four-target
transaction and nine-line journal without the unavailable probe; the current
client does not target them. It terminates any host attempt that exceeds
ten minutes. A minimal non-login PATH that hides
Homebrew is launch-environment drift, not evidence that Tart or Shipyard is
missing.

After changing `mutation_machine` or upgrading the release bot, regenerate the
post-tag workflow with `shipyard release-bot hook install`. Its tag extraction
must remain literal Bash, `tag="${GITHUB_REF#refs/tags/}"`; the double-braced
{% raw %}`${{GITHUB_REF#refs/tags/}}`{% endraw %} form is not a valid GitHub expression. Because the
workflow checks out the release tag in detached-HEAD state, branch pushes must
first attach the deterministic local PR branch and then use Shipyard's
supervised push with the fully qualified `HEAD:refs/heads/<branch>` refspec.

On a protected default branch the post-tag hook must not push: set
`release.post_tag_hook.push_mode = "handoff"` and `app_client_id`. The hook then
force-pushes one bot branch (`release/changelog-sync`), opens or updates its
single pull request, labels it `shipyard:managed`, posts the exact-head
`shipyard/steward-handoff` status and exits; checks, review and the merge
steward land it. The workflow mints a GitHub App token from
`SHIPYARD_APP_PRIVATE_KEY` (the default token starts no workflows, and no PAT is
used), so a workflow rendered for `handoff` no longer references
`RELEASE_BOT_TOKEN`. Shipyard itself uses this mode.
The hook runs while the new release is still a draft, so the changelog's newest
heading has no link yet. `changelog check` accepts that one difference; the next
sync adds the link.
The full refspec alone is insufficient in repositories whose pre-push hook
rejects detached HEAD or requires `SHIPYARD_PR_RUNNING=1`.
Generated consumer workflows install the exact generating CLI by default. A
repository whose post-tag hook runs while its own new release is still draft
may explicitly set `release.post_tag_hook.workflow_shipyard_version =
"latest"` to use the latest already-published CLI. Only exact stable
optional-`v` semver, `latest`, or `checkout` is valid; invalid configuration
must refuse before overwriting the workflow, and an explicit CLI override has
precedence. `checkout` (Shipyard's own repository only; install refuses it
elsewhere) builds the CLI from the tagged checkout. Every variant fetches
`install.sh` from the pinned tag on `raw.githubusercontent.com` (`main` for
`latest`), checks out with `persist-credentials: false`, and hands the push
token only to the `hook run` step.
Repositories that require signed bot commits should set
`release.post_tag_hook.ssh_signing_setup_script` to a safe repository-relative
helper path. Hook installation then regenerates the required secret-backed SSH
signing step instead of relying on edits to the owned workflow.

## Unconsumed terminal verdicts (`shipyard verdicts`)

Shipyard records what every validation concluded. Nothing reads the record
once the dispatching agent has finished its turn, and a finished-and-failed
ship is not orphaned, so `ship-state list` never shows it.

```sh
shipyard verdicts            # 0 clean · 1 actionable · 5 partly blind
shipyard verdicts --json
```

Two rules keep the output worth reading:

- **A verdict is paired with the PR's disposition.** Only a non-passing
  verdict on a still-open PR is actionable. Failures on merged PRs are
  spent — on a live store they were 41 of 45 resolvable rows, and listing
  them is how a diagnostic teaches people to ignore it.
- **Lookups are batched per repository**: one `gh pr list` per repo rather
  than one `gh pr view` per record, so cost scales with the lookup window
  (`--limit`, paginated at 100) and not with how many records are held.
  Reading the durable records costs nothing; this is not a poll, and it
  does not inherit `ship-state list`'s 25-lookup cap.

The census printed on every run (`scanned/terminal/passed/failed/cancelled/
resolved/unresolved/actionable`) is the instrument's own control. Rows the
scan could not resolve are counted as `unresolved` and named; the command
then refuses to print an all-clear and exits `5`. Absence of actionable
work is only reported as good news when `unresolved` is zero.

## Local/SSH VM Watch

Use `shipyard watch local` for long target-backed jobs that are not GitHub
Actions runs, such as following a build inside a Tart Linux VM:

```sh
shipyard watch local \
  --target linux-vm \
  --command './build-v8.py --target linux-x64 --seal --audit' \
  --milestone-regex '\[[0-9]+/[0-9]+\]' \
  --terminal-regex 'AUDIT FAIL|ld\.lld: error'
```

This mode supports `backend = "local"` and POSIX `backend = "ssh"` targets. It
streams target output, emits milestone lines for matching regexes, emits exactly
one terminal line on process exit or terminal-regex match, and exits with the
process status unless a terminal regex stops it early.

## Target Command Evidence

Use `shipyard run command` when a local or POSIX SSH target should run a single
workload-specific command, assert its exit code, pull declared artifact globs
back to the host, and store a typed evidence bundle that is separate from
merge-ready validation evidence:

```sh
shipyard run command \
  --target linux-vm \
  --name v8-linux-x64-seal \
  --expect-code 0 \
  --artifact 'build/linux-x64/lib/libv8.so' \
  --artifact 'logs/v8-audit.log' \
  -- bash -lc './build-v8.py --target linux-x64 --seal --audit'
```

Query the newest bundle with `shipyard evidence command --json` or list stored
bundles with `shipyard evidence command --list`. Artifact globs are relative to
the target working directory (`cwd` for local targets, `repo_path` for SSH
targets, or `--target-cwd` when overridden).

## Runner Metrics

The optional capacity-only observer is `scripts/collect_fleet_capacity.py`;
see `docs/capacity-observer.md` for its private roster and bounded one-shot
policy. It fetches without a database lease, then invokes the existing Rust
capacity importer once. Missing hosts never receive fabricated receipts;
complete unknown producer documents still require importer validation.
Compact attempt history has age/byte bounds, source/roster digests, and explicit
overlap/missing/unconfirmed outcomes. No service installation or scheduling is
implied. Pass provenance includes the resolved local importer path/hash.
`SHIPYARD_OBSERVATIONS=off` returns disabled before reads, processes or storage;
it must not create a successful attempt. Require deployed producer/importer and real timeout/cost evidence
before an owner approves continuous collection.
Output-limit failures terminate only the owned child group while pipe callbacks
continue discarding through EOF; cleanup must preserve the original limit reason
and close subprocess transports before event-loop shutdown.

Use `shipyard metrics` when an agent needs historical runner timing, queue, and
health context before recommending a routing, cache, or monitoring change. The
metrics store is optional and local to Shipyard state; projects do not need
tartci to participate. GitHub-hosted workflows, local commands, SSH targets, and
other VM managers can all record or import rows.

For a continuous organic baseline, use `scripts/install_baseline_collector.sh`
from the observation controller. It installs a dry-run-by-default hourly
launchd job, copies the collector and its pass-history dependency into the
managed Shipyard state directory, and points launchd at that durable copy.
State remains outside the repository, and unavailable merge-receipt and
provenance fields are preserved instead of inferred.

`shipyard run command` writes a best-effort metrics row alongside command
evidence. Import cloud and VM history explicitly when comparing local hardware
with GitHub-hosted runners:

```sh
shipyard metrics import github --repo Generous-Corp/pulp --limit 50 --json
tartci runtime export --repo Generous-Corp/pulp |
  shipyard metrics import tartci --json
shipyard metrics summary --project pulp --json
shipyard metrics summary --project pulp --group-by host --json
shipyard metrics scorecard --project pulp --since 30d --json
shipyard metrics gate-cost --repo Generous-Corp/pulp --workflow build.yml --gate-job macos --since 48h --json
shipyard metrics gate-cost --scorecard --repo Generous-Corp/pulp --workflow build.yml --gate-job macos --from 2026-09-28T00:00:00Z --to 2026-10-12T00:00:00Z --json
shipyard metrics gate-cost --scorecard --flakes --repo Generous-Corp/pulp --workflow build.yml --gate-job macos --since 14d --no-cache --json
shipyard metrics watch --project pulp --since 14d --json   # required gates first; --required <check> overrides config
shipyard metrics advise --project pulp --json
shipyard metrics compare --project pulp --split-days-ago 14 --json
```

`gate-cost --scorecard --flakes` (use `--since 14d`) adds same-SHA flakes to
the success-rate scorecard below: tests whose `CTest` results in the gate
job's logs include both a pass and a failure on one head commit, over the
window's `pull_request`, `merge_group` and `workflow_dispatch` runs. A `retry` is one job showing both
(`ctest --repeat until-pass` passing a failed test on its retry); a `rerun` is
different jobs on the commit disagreeing. The top ten are ranked by the number
of such commits, each with links to its jobs. It is a report: it changes no
label and quarantines nothing. It reads the log of every completed gate job in
the window once (what a log yields is cached), so the first run over fourteen
days of Pulp is long.

`gate-cost --scorecard` is the success-rate scorecard. It reports per ISO
week: open-to-merge median and p90, the merge-queue ejection rate (removals by
`github-merge-queue` for `failed_checks` or `checks_timed_out`, per queue
entry, read from the pull requests' timelines; other removals are listed by
reason and actor), the merge-group failure rate of the `--gate-job` alone, the
red-after-push rate on
required checks (latest run per name; cancelled is not red), check names
red on two or more pull requests, and each merged pull request's merge-head
verdict: the latest trusted `verdict:`/`reviewed:` comment or review naming
its merge head, posted by the merge (`approve`, `hold`, `none`, `unread`).
Read `hold` as "merged anyway": the week names those pull requests.
`--export-cases FILE` also writes one unlabelled JSONL row per case the
scorecard read (a red required check on a merged pull request's commit, a
merge-group gate that did not pass, a queue removal other than `merged`), with
`<FILE>.receipt.json` holding the row count and the file's SHA-256. Label a
row no sooner than its `label_not_before`. A red case with a job also gets
`cause`, its `ci.cause/v1` record, and `evidence` (the record's excerpt).
The record is EXP-A3's `to_ci_cause_v1` mapping of C2's first record:
`repo`, `run_id`, `attempt`, `job_id`, `job`, `head_sha`, `event`, `pr`,
`failed_step`, `failure_class`, `format`, `signature`, `detail`, `evidence`
(`log_line`, `excerpt`), `fix_hint`, `confidence`, `source`, `extractor`,
`named_at`, `supersedes`, plus C2's `kind`, `location` and `step_failed` and
`retrospective`. C2 (`src/diagnose/c2.rs`) is the fleet's one cause
extractor; the fixture set in `tests/fixtures/c2/` is its contract, so a rule
change lands with its fixture and a `c2::VERSION` bump. It began as a port of
EXP-A3's `c2_extract.py`, which is frozen at version 5 as the reference behind
EXP-A3's registered results and is not kept in step: do not port rule changes
to it.
C2 v8 excludes explicit linker `warning:` diagnostics, including warnings
mentioning duplicate symbols, missing paths, or undefined references, even
when the step later fails or is cancelled. Actual linker errors and fatal
warnings-as-errors diagnostics remain causes; a warning alone is not one.
The cause-cache version also advances to v8 so old warning causes are reread.
Records from the step that ended in `##[error]` come first, so a retried
assertion never outranks the runner dying. A make or ninja failure ranks
below every runner and compiler record and is `low`: on its own it names the
target that broke, not why. A cause is named when its class is
not `unknown` and its confidence is `high` or `medium`. A generated-file drift check is `generated_drift`
(class `drift`), named by its generator; (C2 v7 also names a CMake error by its call site and a bare exit by its last
printed line); its `fix_hint` is a suggested
`python3 tools/scripts/<name>.py ... --write` command matching the known
generator shape, to review and run from a main-branch checkout. Shipyard never
executes or auto-applies it. A bare exit is either inherited from the job a summary
job summarises (`labelled_by: summarised_job`, `inherited_from_job_id`, with
that job's evidence, failing step and `evidence_job_id`; count
failures, not jobs, by deduplicating on it) or labelled by its step and the last
line printed after the echoed script (`labelled_by: step`, still `low`). A
fix-link whose red is not an ancestor of the fix recovers `own_files` from the
pull request head a merge queue merged (`merge_queue_pr_head`) or, within 72
hours, from the pull request's commit list (`post_force_push`). `shipyard cause record` is the read-only observer that writes
live cause rows and fix-links into a labels archive in the backfill's layout. Its rows are
live: `named_at` is the pass that named the red and `retrospective` is false. `diagnose` adds only
GitHub's own record (a runner that never came, a supersede, a timeout) when
the log names nothing more certain; a log with no recognized line still gets
a `shell-exit` record, so the miss is counted. A job that named its own cause (`shipyard cause extract --log <captured
output> --notice` in an `if: failure()` step, which logs `##[notice]<record>`)
only shows that its cause was named during the job: the scorecard still
builds the cause from the log, and only when the record is bound to the
payload (repo, head, run, attempt, job name) and names the same cause does it
mark the cause not retrospective (counted as "named in the job itself"), with
`named_at` set to the jobs API's completion of the step that printed the
record, and only for a step that started once the last failing step had completed
(pull-request code runs in earlier steps and could print a matching record
before anything failed). The record's own `named_at` is never used. Pull-request code can print any line, so
a record is never trusted for its content; a forged one is ignored. Records
in the log are blanked before C2 reads it, so their quoted lines are not read
as evidence. On a `pull_request` run the record's head comes from
`GITHUB_EVENT_PATH` (`GITHUB_SHA` is the test merge commit); pass `--job` with
the display name when it differs from the job key. A workflow that wants every red named without editing its jobs adds a job
that needs them and runs `scripts/ci_cause_notices.sh` (a job cannot read its
own log while it runs, so the records come from the finished logs). `shipyard diagnose`
takes the pull request as `shipyard diagnose <n>` or `shipyard diagnose --pr <n>` (the form
the steward's next_action and the relay print). `shipyard diagnose
--annotate plan|post` puts every failing required job's record in the check
run's `output.text`, and `shipyard cause archive --dir <labels
checkout>/data/ci-cause --input <cases.jsonl>` appends records to
`causes/YYYY-MM.jsonl` files, skipping ids already archived (append-only, so a
private corpus never loses a line). A legacy archive with month files directly
under the parent is refused until it is migrated into `causes/`. A job whose
log GitHub no longer holds is still judged from its payload. `--causes` reads the same causes without
exporting and adds "named causes: N/M red cases" with the time to them.
Each uncached red job costs two API calls, so at most `--causes-max-jobs`
(default 200) are fetched per run, newest first; cached jobs are free. The
rest are unreadable with "skipped: over the --causes-max-jobs budget" and the
report shows `budget` and `skipped_for_budget`: an over-budget case is unread,
never a cause.
Causes are retrospective: `named_at` is the job's completion, the earliest an
extractor could have named it, not when anyone did. `rule_verdict`,
`cancel_cause`, `receipt_same_tree` and `outage_window` stay `null` and listed
in `unread`, and so does `evidence` when causes were not read or a job could
not be.
`merge_head_verdict` is `null` on every `merge_group_gate_failed` row (a
batch is not one pull request) and on a `queue_removal` of a pull request that
did not merge in the window; a `required_check_red` row always has one. The
receipt carries `required_source`, and when the required contexts could not be
read it lists `required_check_red` in `unread_kinds`: zero such rows then
means unknown, not none. The receipt is written last and is the commit
marker; a row count or hash that disagrees with the file means the export was
interrupted.
Everything is read from GitHub, so pass
`--from`/`--to` to measure a window from before a change and one from after it.
A repository without branch protection needs `--required-context`. A required
context that no merged commit carries is reported as a gap, because a
misspelled one would otherwise read as a lower red rate. Use `--no-cache` on a
gate host: the run is read-only then.

With `--selection-step` (repeatable; Pulp: `--selection-step "Test fast
deterministic tier (pull request head)" --selection-step "Test what this pull
request reaches (pull request head)"`) each week also reports selector recall,
in observation mode. For every test a failed merge-group gate lists under "The
following tests FAILED", it reads the gate job on the head of each pull request
in that group (runs created before the group only; the group is the entry the
queue branch names plus every entry ahead of it that had not yet merged when
the run was created). A case is `selected` (a selection step on a head ran it,
whatever it did there), `ran_outside` (only another step ran it, such as Pulp's
non-gating full suite; when it failed there the head's check ignored a real
signal, counted as `failed_on_head_ignored`), `missed` (every head selected
tests and none ran it) or `undetermined` (a head unread, a head where no
selection step ran, such as Pulp's stand-in `macos` job, or a group that could
not be read). `recall` is selected over selected plus ran outside plus missed;
`recall_anywhere` counts ran outside as run. Each case not selected is listed
with the group's heads, their selection sizes, and the number of the week's
failed gates naming the same test: one test failing many groups usually means
the base was red. It reads the log of every failed gate and of each head, so a
week of Pulp takes minutes.

The agent-facing commands return conservative JSON findings. Use `scorecard`
for a compact project-level view of outcomes, worker-minutes, queue time,
distinct-PR throughput, and cache reuse. Fields without durable source data are
explicitly `unavailable`; never reinterpret them as zero. Low sample counts are
a collection gap, not a regression. Prefer filing issues or changing profiles
only when `watch`, `advise`, or `compare` reports enough samples and a material
delta relative to that repo's baseline.

Check freshness first: a leading `STALE: last github import …` line (JSON
`freshness.status`) means nothing has imported recently, so a low count is the
missing import, not the lane. Import by hand, or ask the operator to enable the
daemon's `[metrics.import]` job (off by default; never edit the machine-global
config from an agent session). `--project` takes `owner/name` or the short
name interchangeably; `--fail-on-stale` exits 3 on `stale`/`empty`.

Judge CI changes by the proxies, not by wall time. `compare`, `watch`,
`trend`, and `scorecard` verdicts default to load-independent proxies
(failure share, cancelled share, starvation share, attempts per PR, queue wait
per job ahead, cache hit rate); p50/p90 duration is printed only as `context
(load-dependent)` because it mostly tracks host load (1am vs peak). A
`load_dependent_slowdown` watch finding means wall time rose while no proxy
regressed: treat it as load, not a regression. `insufficient_sample` is a
collection gap, never a verdict. Pass `--basis wall-time` only when the
question really is duration. `gate-cost` likewise leads with count-based
proxies (runs per merged PR, starvation, unserved labels, wait per job ahead,
merge-queue attempts and ejections by cause, push cancellations) and keeps
minutes as context. It caches settled GitHub answers between runs and reports
its own cost on the `reads:` line; `--no-cache` reads everything live. Its
`run_listing` gap means the `created=` listing came back short and the event
walk restored the missed runs; `gate_job_name` means some runs had no job
named exactly `--gate-job`. `watch` shares are job-level (each job's own
conclusion, never the run's), carry a `denominator`, and are split into
`required` and `advisory` lanes via `--required` or `[governance]
required_status_checks`. `advise` keys lanes by resolved job name and host and
reports `no_healthy_lane` when a sampled gate fails too often; `summary
--group-by host` folds ephemeral runners into their host. Definitions and floors: `docs/cli-reference.md`
("Proxy-first verdicts").

The GitHub metrics importer skips malformed workflow-run identity records,
counts them as `skipped_runs`, and preserves valid job rows. Real GitHub imports
currently carry no authenticated `production`/`synthetic` provenance, so their
rows are `unknown` and `qualified_jobs: 0` means unavailable evidence, never
that production jobs do not exist; provenance must be attached by a trusted
producer rather than inferred from event, repository, workflow, or runner
identity. Build provenance checks use `git --no-optional-locks status` to avoid
contending for `.git/index.lock` during concurrent Git operations.

When fixing GitHub importer bugs, keep Actions list endpoints absolute
(`/repos/<owner>/<repo>/...`) and force `gh api -X GET` whenever `-f` supplies
query parameters. `gh api -f` defaults to POST, which can turn a valid list
endpoint into a misleading 404.

## Trusted Project Environment

For a non-secret machine path that every fresh worktree of one project needs,
prefer the trusted project-environment contract over a copied
`.shipyard.local` file. The tracked validation declares
`machine_environment = ["NAME"]` plus an exact `[project].repository` slug;
names must end in `_DIR`, `_FILE`, `_HOME`, `_PATH`, or `_ROOT`, and
secret-like names remain rejected even with one of those suffixes. Each host
supplies `[repository_environment."OWNER/REPO"] NAME = "/absolute/host/path"`
in the machine-global `config.toml` reported by `shipyard paths`. Shipyard
rejects missing, malformed, aliased, or case-confused identities before
execution, ignores tracked attempts to supply values, and snapshots resolved
values only under its protected machine state for daemon-owned work. Never use
this table for credentials or signing material.

## A failed `ghapp api` call has an empty stdout

Native `gh api` prints the error body (`{"message":"Not Found",...}`) on stdout
and exits non-zero, so `n=$(ghapp api ... --jq ...)` in a script that does not
check the exit code counted a 404 as one row of data. The wrapper now captures
`api` stdout and, on a non-zero exit, writes it to stderr instead: a failed
call's stdout is always empty, a successful call's is unchanged. Check the exit
code anyway; read the error body from stderr, never from stdout. The fallback
when the caller closed stderr (`2>&-`) still execs native gh unchanged.

## GitHub Auth And Quota

Shipyard's operational GitHub calls can be configured with `[github.auth]`.
Default behavior is ambient `gh` auth. Configured env or command-helper tokens
are injected only into child `gh` commands as `GH_TOKEN`; Shipyard must never
write raw tokens, GitHub App private keys, Keychain items, 1Password sessions,
or token caches to config, state, logs, or release artifacts.

Agent git over HTTPS uses `shipyard auth git-credential` as the github.com
credential helper (`useHttpPath = true`). Each `get` mints a fresh App token
limited to that one repository and to `git_credential.permissions` (default
`contents=write`; add `workflows=write` to push workflow files). It serves only
the repositories listed in the machine-global `git_credential.repositories`,
and on refusal it prints `quit=1`, so git never falls through to a personal
helper. `shipyard-github-app-token --scope-repository --permission NAME=LEVEL`
does the mint, refuses any broader token, and never caches it. Setup, checks and
rollback: `docs/git-credential.md`.
Two machine-global switches extend the same scoping. `github.auth.scope_to_repository = true` makes every
`ghapp` and Shipyard App token cover only its routed repository; organisation
endpoints keep working, and a cross-repository private call gets a 404.
`git_credential.shipyard_push = true` makes `shipyard pr` and `ship` push over
HTTPS through the scoped helper, whatever the host's git credentials are.
A `GitHubActions` command routes its App token to the repository it names
(`--repo`/`-R`, or an `api repos/OWNER/REPO/...` endpoint) unless the client has an
explicit `with_repo_override` or a pinned token. A bare `GhClient` built for
another repository must call `.with_repo_override(repo)` itself, because a
`with_repo_hint` loses to the cwd checkout.
`release-bot status`, `setup` and `hook install` use the configured client (the
App token on fleet hosts), routed to each repository they read or write, never
the owner's `gh` login. `setup` stores the secret with `gh secret set`, which
needs the App's `secrets: write`. Only the post-tag hook's PR route, which runs
inside the release workflow, keeps the ambient `gh`.

`shipyard update` reads public release metadata, so it works with no auth — but
unauthenticated GitHub API calls are capped at 60/hr. As of v0.68.0 `update`
opportunistically authenticates: it uses `SHIPYARD_GITHUB_TOKEN` / `GH_TOKEN` /
`GITHUB_TOKEN` if set, else falls back to `gh auth token`, and threads that token
into both its own `releases/latest` query and the `install.sh` it invokes. No
token is ever required (the repo is public). If you see *"GitHub API rate limit
exceeded"* from `update`/`install.sh`, that is the 60/hr unauthenticated cap, not
a missing macOS `.dmg` — run `gh auth login` (or export `GITHUB_TOKEN`) and retry.

To raise the quota above the ambient `gh` user token's 5,000/hr, point
`[github.auth]` at a GitHub App installation token helper
(`scripts/shipyard-github-app-token`) for the 12,500/hr installation bucket.
The helper retries a dropped connection (`RemoteDisconnected`, `ConnectionResetError`, `IncompleteRead`, a read timeout) with the same bounded delays as a 502/503/504, then fails with a plain `GitHub API request failed` error, not a traceback.
Put the block in the **global** config dir (find it with `shipyard paths`;
macOS `~/Library/Application Support/shipyard/config.toml`) to cover every repo
on the machine — not the tracked project config. A tracked layer may not set
github.auth: `.shipyard/config.toml`, or a `.shipyard.local/config.toml` the
branch committed, containing `[github.auth]` fails closed with an error naming
the file; move the table to the global config or an untracked
`.shipyard.local/config.toml`. Shipyard asks git whether the overlay is
committed with `safe.bareRepository=explicit`, so a branch that commits a bare
repository layout (`HEAD`, `objects/`, `refs/`, `config`) as `.shipyard.local`
cannot make that inner repository answer "untracked"; git refuses and the overlay
is not trusted. The same rule covers `host_class` and the `pr_watch` keys that
name a program or host (see "Capacity (VM-slot accounting)"). The same App private key works
across multiple Macs (M1/Studio/M5). Full setup, permissions, and the
additional-client steps: [`docs/github-app-quota.md`](../../docs/github-app-quota.md).

For multi-account App installations, `{repo_slug}` is the authority boundary:
the helper must look up that repository's installation and must not let a fixed
environment installation id override it. Shipyard partitions its in-memory
token cache by the fully expanded command, preserving separate repo/installation
entries. Keep the fleet's absolute `ghapp` wrapper as `token_command[0]` when
tartci policy pins it; use its reviewed `token --repo {repo_slug}` mode for
Shipyard while the audited `shipyard-v1` CLI surface remains available to
tartci. Remove the old fixed installation id. Missing repo provenance fails
closed. The privileged wrapper is not a
general native-`gh` drop-in, and unknown commands or flags fail before minting.
`ghapp` mints its token for the installation covering one bound repository:
the command's own target (`--repo`, PR URL, `api repos/OWNER/REPO/...`) first,
then `SHIPYARD_GHAPP_REPO`, its tartci-fleet alias `SHIPYARD_GH_APP_REPO`
(the two must agree when both are set), `GH_REPO`, and finally the current
checkout. `api orgs/<org>/...` bound only by a checkout owned by another account
is refused before minting. On `Resource not accessible by integration` (or a
404 on a `repos/`/`orgs/` path) ghapp appends one line naming the installation
and its binding source: "identity mismatch, not proof that a permission is
missing" when the token belongs to another installation, "the installation for
<repo> lacks this permission" only when it is the target's own. Never request a
GitHub permission change from a mismatch line. See `docs/github-app-quota.md`.

The one bounded asset-publication exception is `ghapp release upload`: require
an explicit exact repository, tag, and existing non-symlink regular files. It
does not admit native `--clobber`, release creation/deletion, or tag
retargeting. Its explicit `--replace-existing` flag is translated to native
`--clobber` only after those checks, for workflows that replace a staged
checksum or signed asset in an existing draft release.
`scripts/release_macos_local.py` must invoke the installed `ghapp` wrapper for
those uploads; native `gh` rejects the wrapper-only replacement flag.
The script binds that path to the process account's home so a CI runner cannot
accidentally select a maintainer's mode-0700 wrapper through inherited `PATH`.
The wrapper snapshots each operand through no-follow descriptors into a private
staging directory before token mint; native `gh` must never reopen the original
workspace path.
The wrapper/helper must resolve trusted Python, `openssl`, and native `gh` through
absolute paths, preserve the installed merge/queue/close guards, and never put
the token in process argv. Guards that query GitHub must receive the same
repo-routed token and exact native binary as the guarded command and still run
before native `gh`; the PR-close guard inspects every command shape itself.

The standalone App helper must remain usable from stripped SSH/daemon
environments without weakening TLS. It first uses Python's default trust store.
Only after a real certificate-verification failure and proof that there is no
explicit, loaded, or on-disk default CA source may it augment that same context
with known platform CA files. Never broaden pinned, directory-backed, or private
enterprise roots. It fails closed when neither source works. Do not disable
certificate verification; set `SSL_CERT_FILE`, repair that interpreter, or use
the helper's verified platform fallback.

When debugging GitHub behavior:

- Run `shipyard doctor --rate-limit --json` to see the effective auth source
  and REST/GraphQL buckets. This actively resolves configured auth, so command
  helpers may run and GitHub App helpers may mint installation tokens.
- When checkout remotes are ambiguous, pass `--repo OWNER/REPO` to
  `shipyard doctor --rate-limit` or `shipyard auth doctor`. The canonical slug
  is an exact token-helper repository override; malformed slugs fail closed,
  and omitting it preserves the default ambiguity refusal.
- Optional-provider rows stay green when unused: `nsc` reads "not configured
  (optional)" unless a Namespace provider is configured, and a `{repo_slug}`
  `token_command` that can't resolve in a repo-less context (doctor) is
  green with a "pin `--repo`" hint rather than a red "misconfigured". The
  **daemon** no longer hits this: webhook registration passes the served
  `--repo` as a `{repo_slug}` hint (`GhClient::with_repo_hint`), so a
  `{repo_slug}` `token_command` mints a token from the daemon's repo-less CWD
  instead of looping on "placeholder requires remote.origin.url" with live mode
  stuck on "updates paused". The
  `gh-scope` row is also green-informational for App/Env/helper tokens (scopes
  not inspectable locally), keeping the "verify Actions: Read/write" reminder.
- Check `.shipyard/config.toml`, `.shipyard.local/config.toml`, and global
  config for `[github.auth]` before assuming ambient `gh auth status` explains
  the operation.
- Treat GitHub App installation tokens and fine-grained tokens as permissions
  that may not be locally inspectable through `gh auth status`; verify App or
  token permissions in GitHub when cloud retarget/handoff needs Actions: Read
  and write.
- Keep workflow and runner permissions distinct. `Actions: Read-only` covers
  workflow/run/job inspection; repository `/actions/runners` inventory needs
  `Administration: Read-only`, and organization runner-group verification
  separately needs organization `Self-hosted runners: Read-only`. Add write
  access only for explicit cancel/dispatch, registration mint/reclaim, or group
  configuration operations. An unreadable runner inventory is unknown/defer,
  never proof that capacity is idle or safe to reset.
- Keep `RELEASE_BOT_TOKEN` separate. `shipyard release-bot setup/status` are
  operator actions and intentionally use ambient `gh` auth. Shipyard's own
  release workflows no longer read it: they mint a repository-scoped
  shipyard-local App token from the `SHIPYARD_APP_PRIVATE_KEY` secret, so
  `release-bot status` reporting the PAT missing on Shipyard itself is expected.
- Keep high-volume GitHub inspection on the configured Shipyard auth source.
  Ambient auth is permitted only for documented low-volume mutations after an
  exact App integration-permission denial (PR creation after both GraphQL and
  REST fail, and steward handoff writes). Shipyard removes both GitHub token
  variables and selects a direct native `gh`, skipping script/wrapper shims.
  Set `github.auth.ambient_gh_binary` to an absolute native GitHub CLI path when
  PATH discovery is not appropriate; never point it at a `ghapp` wrapper.
  `shipyard doctor` checks that binary (`gh --version`, `gh auth status`)
  when the key is set, since it is the `gh` Shipyard runs; otherwise it
  checks `gh` on PATH.
- Mac-to-Mac portability is config-only. Reprovision env vars, Keychain items,
  1Password sign-in, or App private keys outside Shipyard on the destination
  Mac.
- Use `shipyard auth export` and `shipyard auth import --scope local` only for
  sanitized config movement. The bundle must not contain tokens, private keys,
  Keychain exports, 1Password sessions, queue state, daemon sockets, or token
  caches. Export/import preserves the complete typed GitHub auth table,
  including absolute `ambient_gh_binary`, `privileged_gh_binary`, and
  `privileged_git_binary` authority. Import replaces that auth table while
  preserving unrelated configuration, so review the bundle before applying it
  at machine-global scope.

## Drift And Parity

Run drift checks whenever Python Shipyard may have changed:

```sh
python3 scripts/update_drift_tracker.py
```

Only advance the baseline with `--mark-reviewed` after the new upstream changes
have been audited and reflected in Rust or explicitly risk-accepted.

Compare command surfaces safely:

```sh
python3 scripts/compare_cli_surface.py \
  --python-bin /Users/danielraffel/Code/shipyard/.venv/bin/shipyard \
  --rust-bin target/release/shipyard \
  --allow-rust-only paths
```

Run the finish-line credential gate before signing or release claims:

```sh
python3 scripts/finish_line_status.py \
  --env-file /Users/danielraffel/Code/PlunderTube/.env \
  --json
```

### Being right does not discharge the duty

A process that exits fail-closed because it cannot prove a resource is gone made the right call, and must never be "fixed" by making it proceed. But the refusal starts an obligation: bound the retry, give every held resource an owner or an explicit release, and raise the failure somewhere that outlives the host. A clean exit holding nothing owes nothing, and an exit you cannot observe is unknown, not discharged. Detail: `docs/fleet-health-lessons.md`.

## Zero runners fleet-wide: suspect the admission gate's own observation cost

`runner admission-clean` is the gate TartCI calls immediately before registering
a just-in-time runner, and it fails closed: any verdict other than a typed
`admit` discards the already-booted VM. A gate that cannot *observe* therefore
looks exactly like a fleet with no capacity — VMs mint, boot, are refused and are
torn down, on every host at once, while the backlog that caused it keeps growing.

The shape to watch for: **the gate's observation must never depend on a snapshot
whose cost scales with the backlog it exists to drain.** A per-PR field attached
to a whole-open-PR query is the classic instance. `statusCheckRollup` costs
roughly 19 KB per pull request, so past roughly thirty open pull requests a
single GraphQL call exceeds GitHub's budget and fails wholesale.

Reading that failure correctly:

- **The error is not stable.** Near the threshold GitHub returns HTTP 504 or a
  truncated body (`unexpected end of JSON input`) roughly interchangeably. Never
  key handling, a log line, or a test on the string `504`; classify by outcome
  (could not observe). The verdict already does this — both land on `error` /
  `observation_failed`.
- **It is stochastic, so a single run proves nothing.** Sample at least six times
  before calling such a query healthy or broken.
- **`gh pr list --limit` is a total cap, not a page size.** Lowering it makes the
  query pass because it returns fewer pull requests, not because it got cheaper
  per row. A census that silently drops half its rows is a wrong answer, not a
  fast one.
- **A cheap pre-filter beats a cheaper census.** Every consumer of a pull
  request's checks is gated behind the managed label, so the expensive per-head
  work belongs behind that label rather than spread across every open PR.
- **Admission never reads a merge state.** It compares heads, labels and the
  handoff of labelled heads, so its list leaves out `mergeStateStatus`
  (`ADMISSION_PR_LIST_FIELDS`), and its REST fallback makes no `GET pulls/{n}`
  per open PR. Every row it sees is `UNKNOWN`; a steward decision needs
  `PrCensus::Steward`.
- **A nested connection on the list is refused outright, not slowly.** `gh pr
  list --json commits` expands to `commits` times each commit's `authors`, so a
  100-PR page requests over 1,000,000 possible nodes and GitHub answers
  `By the time this query traverses to the authors connection ... exceeds the
  maximum limit of 500,000` on every call, whatever the backlog. v0.302.0 to
  v0.307.0 added `commits` to the census for the owner-wake fallback and no
  admission call succeeded fleet-wide. The census field set is pinned as
  `OPEN_PR_LIST_FIELDS` (scalar and flat fields only, enforced by a test); a
  field that needs nested data is read per pull request, only for the pull
  request that needs it (`hydrate_owner`).

Because TartCI invokes `shipyard` by name from `PATH`, a gate fix ships by
replacing that binary. No TartCI generation, supervisor restart or `pool off` is
involved — each admission call is a fresh process.

- **Its REST cost lands on the installation everyone else spends.** A clean
  `--apply` verdict reads each managed head's check runs and statuses once for
  the observation, once for its fence, and again for the revalidation and its
  fence. On Pulp with 14 managed heads that was 125 REST reads per verdict,
  twice per VM, on the same installation the steward, reviewers and agents
  use, so a busy hour starved the gate (`API rate limit exceeded for
  installation`). Admission reuses argv-determined reads for three minutes
  (`SHIPYARD_ADMISSION_READ_CACHE_SECS`, `0` disables) and, when the machine
  config names `[github.admission_auth]`, reads with that credential instead
  (see `docs/github-app-quota.md`). Do not "fix" this by putting
  `statusCheckRollup` back on the census: that is the backlog-scaled snapshot
  above.

## Runner Watchdog (self-hosted runner recovery)

Shipyard ships a `runner` subcommand family for detecting and recovering from
stuck self-hosted GitHub Actions runner state. Built after the 2026-05-12
incident where a UBSan job from a closed branch wedged Pulp's local runner for
>75 min while 17 stale queued runs piled up behind it, blocking PR #1859 for
hours.

### When to reach for it

- Runner reports `busy=true` to GitHub but no Worker process running locally
- Worker process running >90 min on a job that should take ~20-30 min
- Queue depth growing while runner appears stalled
- Stale queued runs from closed/rebased branches monopolizing the runner

### Safe commands (read-only or advisory)

- `shipyard runner status` — one-shot health check, exit 0/1/2, `--json` supported
- `shipyard runner cleanup --dry-run` — list stale queued runs without cancelling
- `shipyard runner watch` — advisory daemon mode, polls every 5 min
- `shipyard runner zero-job-recover --pr <n> --source-run-id <id>` — exact
  Pulp zero-job selector for a REST `queued` or `pending` run, dry-run by
  default. It is not the stale-run reaper or merge-steward coalescing path.

### Mutating commands (require explicit flags)

- `shipyard runner cleanup --fix` — cancel stale queued PR/merge-group runs;
  release, push, schedule, tag, and dispatch runs are protected
- `shipyard runner watch --fix` — auto-recovery loop (cron-friendly)
- `shipyard runner zero-job-recover --pr <n> --source-run-id <id> --apply` —
  persist one remote at-most-once receipt, re-read every selector fact, then
  dispatch only protected-main `build-macos.yml`. It never cancels, reruns,
  enqueues, labels, pushes, merges, coalesces, or changes TartCI state. Any
  receipt on the exact head suppresses every later attempt; a lost dispatch
  response is terminal for that head. Apply is authorized only from Pulp's
  live serialized protected-main `Shipyard merge steward` workflow; its exact
  workflow ref, event, SHA, run, and attempt are re-read from GitHub and bound
  with the candidate fingerprint in the remote receipt.
- `shipyard runner admission-clean --repo <owner/repo> --base main --labels self-hosted,<exact-labels> --apply --json` — TartCI's last pre-JIT correctness gate. It emits a flat schema-v1 verdict with exit 0 `admit`, 3 `defer`, 1 operational error, or 2 invalid configuration. It inspects only managed PR/merge-group runs: a compatible queued job inside a superseded queued workflow may authorize cancellation, while one inside an `in_progress` workflow blocks admission but is never cancelled. Every GitHub call made while holding the exact-key observation lock shares one 120-second absolute budget. Observation contention returns typed `observation_in_progress` defer. A running steward apply pass returns `stewardship_in_progress` only when admission must resume a pending cancellation; cancelling a superseded run proceeds under the per-run mutation guard without waiting on the steward ledger lock, with its audit line written to `merge-steward-admission-audit.json` while a steward holds that lock, and a merge-queue control lock held by another process for its own mutation defers `mutation_in_progress`; read-only verdicts read the atomically published ledger snapshot instead of waiting on the steward's lock, and a pending cancellation there still defers `cancellation_pending`; a timeout or other non-contention observation or lock failure releases the lock and returns a typed error with bounded underlying detail. A non-authority machine returns `mutation_authority_required` instead of mutating. TartCI must treat every result except typed `admit` as fail-closed and discard the still-unregistered VM.
- `shipyard runner kill --pid X --reason "..."` — kill a specific Worker; requires typed `KILL` confirmation

### `runner kill` recovery sequence

10 steps, all reversible. **Nothing is destroyed.**

1. Snapshot kill event to `~/.shipyard/kill-recovery.jsonl`
2. Typed `KILL` confirmation (skip with `--yes`)
3. SIGTERM with 10s grace (configurable via `--grace-secs`)
4. SIGKILL only if still alive
5. Reap orphaned children (`cmake|ninja|make|ctest|build`)
6. **Move** (not delete) partial `build*` dirs to `/tmp/shipyard-killed-builds/<event-id>/`
7. Verify `Runner.Listener` health via `pgrep`
8. Poll GitHub for status flip to `completed`/`failure`
9. Optional `--retrigger` re-queues the killed PR's CI
10. Print recovery summary with `--recover` invocation hint

A misclick costs ~2 min of cmake re-configure. To recover:
`shipyard runner kill --recover <event-id>` walks the quarantined `build*` dir
back to `_work/<repo>/` and re-queues the killed run.

### Gotchas

- The watchdog's `busy=true but no Worker process` check has a brief 1-5 min
  false-positive window after `cleanup --fix` cancels a run — the runner needs
  time to gracefully exit. Don't double-cancel.
- `runner kill --pid` REFUSES non-Runner.Worker PIDs as a safety check. Override
  via `--runner-dir` only if your install path is non-standard.
- The `concurrency: cancel-in-progress: true` workflow setting SHOULD auto-cancel
  on force-push but doesn't always (Pulp issue #1884). The watchdog's stale-queue
  detection catches the consequences.

### Config

Per-machine overrides in `.shipyard.local/config.toml`:

```toml
[runner.watchdog]
runner_id = 1763
runner_dir = "/Users/me/actions-runner"
max_job_min = 90
max_queue_age_hours = 2
watch_interval_seconds = 300
auto_fix = false
# Stale-run reaper thresholds (minutes) for `runner watch --reap-stale-runs`:
reap_in_progress_max_min = 300
reap_queued_max_min = 480
```

### A health verdict needs a control too

A verdict you cannot contradict is an assertion. Before accepting that a host is dead, look for work on it: a runner that is `busy`, or a job that finished there after the claim, refutes the claim. Silence refutes nothing, since an idle host is healthy. `online` is not proof of life, and a stale vitals file is unknown rather than green. Detail: `docs/fleet-health-lessons.md`.

## Fleet Service Assertions (assert service, never liveness)

When asked whether a host or lane is healthy, **do not answer from uptime, from
`systemctl status`, or from the required gate being green.** All three read
healthy while a lane is dead. A Linux lane once went unserved for ~19 days with
the pool unit reporting `active (running)` throughout (it was running — and
failing every 30 seconds, 36,088 times), the required gate merging normally, and
a GitHub-hosted fallback quietly absorbing the work.

`src/fleet_service.rs` holds the pure verdict logic. Two rules to carry into any
fleet diagnosis, whether or not you use the module:

1. **Query both runner scopes.** `repos/{owner}/{repo}/actions/runners` omits
   org-registered runners entirely. A lane served only at the org scope reads
   *unserved* from the repo census — the same empty result you get when the host
   is genuinely dead. Always pair it with `orgs/{org}/actions/runners`.
2. **An absence needs demand before it means anything.** An idle just-in-time
   pool registers no runners. `Unserved` (aged queued demand, nothing online
   advertises the labels) and `Idle` (nothing registered, nothing asking) look
   identical in a census and mean opposite things. `Starved` — demand plus an
   online server that is not reaching it — is a third, and its remedy is
   capacity, not routing.

`Unknown` is a verdict, not a pass: when the census cannot be read, say so and
name the `Boundary` (`grammar` / `scope` / `identity` / `permission` / `parse` /
`transport`). Only `permission` means "cannot"; the rest have an equivalent path
and `Boundary::next_action` names it. A `transport` failure is explicitly **not**
an auth fault — do not re-authenticate in response to a timeout.

Two more rules when the thing being judged is a **supervisor**:

3. **Never judge scan blindness from a sample.** `SCAN BLIND (gh queue scan
   failed) N/9` flickers. One supervisor measured here was blind on 1598 of its
   last 2000 log lines while its final ~70 lines read healthy — `tail` it at the
   wrong moment and it is green. Count blind vs sighted cycles over a window and
   report the ratio, alongside the supervisor's own consecutive counter.
4. **Do not believe a supervisor's own diagnosis.** It logs `self-restarting the
   supervisor for fresh gh auth` for what is a *timeout*, then performs an auth
   restart that cannot help. Treat a timeout as `transport`; require real
   credential evidence (`HTTP 401`, `bad credentials`) before calling anything an
   auth fault. A rate limit is a completed call, not a credential failure.

Related trap when a host **refuses** work: `priority_demand=1` /
`priority lane 'X' has the slot` is printed for at least four different causes —
genuine queued demand, an `in_progress` job that can never take a self-hosted
slot, a scan that failed and fell closed to `1`, and a legitimate
`host_health_yield` on memory saturation. Free VM slots + queued demand + a
yielding supervisor is neither "unserved" nor "starved"; establish which cause
applies before touching routing.

A third case, distinct from both: a host that **refuses work it could do**.
`priority_demand=1` / `priority lane 'X' has the slot` is printed for four
causes with non-overlapping remedies — genuine queued demand (correct), an
already-assigned or hosted-only job that can never take a self-hosted slot
(a defect), a scan that failed and fell closed to `1` (invisible), and a
legitimate `host_health_yield` on memory saturation (correct). Free VM slots +
aged demand + a yielding supervisor is neither `unserved` nor `starved`;
establish which cause applies before touching routing. Two of the four are
correct behaviour and must not raise — raising on correct behaviour is what
teaches an operator to ignore the raise.

When two supervisors on the same host scan the same repo and contradict each
other, that disagreement is itself proof one is wrong, with no external oracle
needed. Differing `queued=` alone is not a contradiction (they watch different
label sets); the sharp case is lane A yielding *citing* lane B while every
supervisor serving B reports zero.

For a relay, **"does the proxy answer?" is the wrong question.** Assert each
declared hop against a connect budget, in order. A dead first hop keeps the
relay working via fallback while taxing every connection — 18s vs 2s in the
incident — and that tax lands on whatever downstream timeout is smallest, so it
surfaces as an unrelated subsystem failing. Report connect time as a ratio
against budget, never as a boolean. When reproducing a proxy fault, do NOT use
`env -i`: it strips the `*_proxy` variables, so the control is cleaner than the
thing it controls for and passes every time.

When judging whether a host's guards are in place, two rules that have each
already cost real time:

- **`enabled` is not armed.** A timer enabled with no next elapse fires never.
  And a script present on disk with no unit to invoke it is not a guard at all —
  that exact combination cost ~19 days of a dead Linux lane.
- **Never threshold `NRestarts` on its level.** It is monotonic and survives the
  repair; a healthy host here still reads 36089. Assert the *delta* against a
  recorded baseline over a known interval. No baseline is `unknown`, not a pass.

**Before measuring drift at all, prove the path is what executes.** On this
fleet `~/.local/share/tartci` is inert: the supervisors exec a content-addressed
generation under `~/.local/share/tartci-generations/<commit>-<manifest16>/`, and
the gate LaunchAgent names that path directly. A drift number computed against
the wrong directory is confident and meaningless — it happened here, and the
running code turned out byte-identical to its source commit. Read the
LaunchAgent's `ProgramArguments`, follow the launcher, and compare that.

Such a host is changed by a PR plus a newly cut generation
(`tartci support-manifest write` then `tartci fleet-macos install --apply`),
never by editing a file in place. A file edited under `~/.local/share/tartci` is
not deployed and never runs.

When you do compare, the answer is three-valued: in sync / behind (deploy) /
**ahead** (upstream the delta, do NOT redeploy) — collapsing the third into the
second licenses a redeploy that destroys whatever the host was carrying.

When a fleet fault needs to reach a human, do not leave it in a log on the
broken host — nobody reads that host. Open a tracking issue and auto-close it on
recovery, and give
it hysteresis: raise only after a subject has been failing *continuously*, clear
only after it has been healthy *continuously*, and clear more slowly than you
raise. Everything here flickers, and a flapping alarm gets ignored along with
the one real occurrence. Never a single roll-up issue for the fleet — that hides
the second instance of a fault behind the first.

Before any automated repair: **prove the target is idle, or escalate instead of
acting.** Only three self-heals are authorized — reap an outlived clone, restart
a supervisor blind for N cycles *while jobs queue on its labels*, and drop or
reorder a relay hop failing its budget — and three targets are never touched
whatever the proof says: a running release build, a required-gate VM, and a
clone whose provenance cannot be read. Reaping means **destroy, not stop**: an
orphan holds its VMID whether it runs or not, so merely stopping it converts an
out-of-memory failure into `no free clone id`.

**A live object whose subject already ended is a defect**, and handing work to
Shipyard is only safe if it hands back. Judge anything long-running against
that: absence is never success (a vanished state, an empty probe and a
not-found subject are all INDETERMINATE, never exit 0 — a false success for a
PR closed *without* merging is worse than never exiting); the authority decides
terminality in both directions, so local evidence being complete never ends an
open subject; and the losing signal is always recorded, because a rule that
drops it makes a false terminal impossible to debug later.

Details: `docs/runner-watchdog.md` and
`planning/2026-09-04-fleet-service-assertions.md`.

## flock locks: release with `unlock`, never by closing

`flock` belongs to the open file description, not the descriptor. A child
forked by *any* thread in the process (Shipyard spawns `gh`, `git` and `ssh`
constantly, and tests spawn fake ones) shares that description until its
`exec` closes the close-on-exec descriptor. So a lock released only by closing
its own descriptor stays held for a moment by that child, and the next
acquisition in the same process reads a free lock as contended ("already
running", "busy"). That was Shipyard#609's intermittent Linux failure, and
#607's controller-lock flake.

Wrap every lock whose release matters in `crate::file_lock::LockedFile`
(explicit `unlock` on drop), or give the owning type a `Drop` that calls
`FileExt::unlock`. The exception is a lock deliberately handed to a child
through the inherited description (the recovery worker's `GlobalModelLease`),
which must not be unlocked while that child runs. A regression test for a lock
holds `file.try_clone()` (what a forked child holds) across the release and
requires the lock to be free.

## PR title and body composition (`src/pr_text.rs`)

`create_current_branch_pr` composes from `git log --reverse --no-merges
origin/<base>..HEAD`, minus mechanical subjects. The old tip-only walk opened a
branch of subject-only commits with an EMPTY body and its last subject as the
title, and a branch that had merged its base at the tip as "Merge
remote-tracking branch …". When the base ref is unreachable the tip walk is the
fallback, and it skips `Merge ` subjects. `pr.body.attribution` appends a
closing line once (not if a commit body already carries it).
`shipyard pr --body` reaches `create_pr` as `PrBody::Given`, which is sent as it
is. Only `PrBody::Composed` gets the size note. Keep new automatic lines on the
composed side: a caller that passes `--body` counts on its text being exact.

`--body-append` (on `pr` and `ship`) reads the live body after the provenance
hook and writes it back once with the text inserted before `<!-- whence `,
through `pr_text::apply_body_append`; an `@file` is read at dispatch, before
any side effect, and a failed append is a warning, not a failed ship.

## Tests that spawn a daemon look-alike must reap it on every exit path

A test that spawns an `sh … daemon run` stub (so `process_looks_like_shipyard_daemon`
recognises it) must use `daemon_runtime`'s `DaemonStub` fixture, not a bare
`Command::spawn`. A `std::process::Child` is not killed on drop, so any
assertion that fails before the test's own cleanup leaves the stub looping
under init forever; seven accumulated on one CI host before this was caught.
`DaemonStub` leads its own process group and kills it on drop (panics), and
the stub exits once the test process is gone (a harness timeout skips drop).
Check a host with `ps -Ao pid,ppid,command | grep shipyard-daemon-run`.
Every wait in those tests polls a condition with a generous deadline (15 s):
a loaded CI host can take seconds to start the stub shell or to finish tearing
a killed one down. `terminate_daemon_pid` likewise polls up to
`DAEMON_KILL_SETTLE` (10 s) after `SIGKILL` before reporting failure, because a
killed process is not a zombie until the kernel finishes its exit.

## cfg-gated tests: gate the helpers identically

A `#[cfg(unix)]` test module must gate its **helpers** with the same cfg, not
just its `#[test]` functions. A helper used only by gated tests is *dead code*
on the platform that skips them, and `-D warnings` turns that into a **build
failure** — so the break lands on the one platform that never runs the code, and
no amount of local testing on a Mac can see it.

This is not hypothetical: `open_action` in the escalation I/O tests was left
ungated while its three siblings were gated, and it took `main` red on Windows.
`cargo clippy --all-targets` on macOS compiles the unix branch, where the
function is used, so the local gate passes.

**Prefer one gate on the module over many on its items.** If every test in a
module needs the platform, write `#[cfg(all(test, unix))] mod tests;` at the
declaration and none inside. Per-item gating is what fails: it leaves helpers
and imports visible to the platform that skips the tests, each one a separate
dead-code or unused-import error, and fixing one reveals the next. Three
consecutive CI failures on one PR were that exact loop; collapsing 18 gates to
1 ended it. A single gate cannot be applied inconsistently.

If you must gate per item, check every helper **and every import** in the
module, not just the one you touched — gating an item orphans its imports,
which fail the same way.

**Verify it instead of reasoning about it.** The skipping platform's view is
simply "the gated branch does not exist", and you can reproduce that natively:

```sh
sed -i '' 's/#\[cfg(unix)\]/#[cfg(any())]/g' <file>   # always-false cfg
cargo clippy --all-targets --locked -- -D warnings
git checkout -- <file>                                  # restore
```

Anything that lint reports is what the other platform will report. This is much
cheaper than a CI round trip, and unlike `--target x86_64-pc-windows-msvc` it
needs no cross toolchain — that target cannot even build this tree's native
dependencies (`libsqlite3-sys`, `zstd-sys`) without MSVC.

## Watch exit codes: absence is not success

`shipyard watch` exits **4** when the ship state is archived, because "archived"
covers merged, discarded and pruned alike and the archive does not record which.
Do **not** read 4 as failure — read it as *ask the authority*
(`gh pr view <n> --json state,mergedAt`). It previously exited 0 there, which
reported a PR closed **without** merging as a success.

**Exit codes do not mean the same thing across commands.** `wait` numbers its
outcomes independently: its `1` is *"`--timeout` elapsed"*, where `watch`'s `1`
is *"it failed"*. `wait` has no `3`; `watch` uses `3` for still-in-flight. Both
tables are internally coherent, so this is a difference to know rather than a
bug to fix — but a caller that branches on a bare `$?` without tracking which
command produced it will read one of them backwards. Branch per command, or read
the `--json` envelope, which names the outcome instead of encoding it.

### Survivability: will the lane still be there after an ordinary exit?

A lane being served now does not mean it survives a cancel signal. A LaunchAgent with `RunAtLoad` and no `KeepAlive` is not supervised, and it takes the lane out for good after one exit. Check with `launchctl print gui/$(id -u)/<label>`, never `launchctl list` over SSH, and run it first against a job you know is loaded. An empty runner census is a scope error until proven otherwise. Detail: `docs/fleet-health-lessons.md`.

### A queued job that nobody will ever pick up

The lane assertions ask *is a runner serving this lane*. None of them asks
*is this specific job going anywhere*, and a repository can answer the first
question cleanly while the second is stuck.

The shape: every registered runner is `online`, at least one is idle, and a
queued job carrying labels none of them advertise sits in the queue for hours.
`fleet_service` reports the lane `Served` — correctly, because it is — and
`fleet status` exits 0. Nothing in the output mentions the job.

`fleet_slot::assess_queued_job` classifies one queued job against the census:
`Waiting`, `NoCapableRunner`, `Wedged`, `Unclearable`. `fleet_status` now
sweeps the queued jobs it observed through it and reports
`wedged_queued_jobs` on both the text and JSON surfaces, raising the exit code
when a verdict raises.

Four guards, each one a way the sweep could manufacture a finding or hide one:

- **An unreadable census is not an empty census.** `RunnerInventory.readable`
  is checked before anything else; a census that could not be read reports
  nothing rather than concluding no runner is capable. This is the same
  scope-error trap that has already misled this fleet — the failure mode is a
  confident `Wedged` on a repository whose runners were simply not visible.
- **An unlabelled job matches everything.** `advertises_all(&[])` is vacuously
  true, so a job with no labels would count every online runner as capable and
  could be reported wedged the moment they are all busy. Jobs with an empty
  label set are skipped.
- **A run's `created_at` is not a job's queue time.** A run that started an
  hour ago does not lend that hour to a job queued inside it a minute ago. Only
  runs still `queued` contribute their timestamp; a started run's jobs are not
  aged against it.
- **Busy is saturation, not a wedge.** `capable_runner_idle` is what separates
  "the fleet is full" from "nothing here will ever take this job". A capable
  runner that is merely busy must not raise.

**The sweep reports what it examined, not only what it found.** An empty
findings list means either no queued job is wedged or no queued job was looked
at, and nothing else in the output separates them — so `examined` is printed
even on a clean pass. A silent instrument and a healthy fleet read identically
otherwise, which is the failure this whole workstream exists to catch.

Two limits worth knowing before trusting a verdict. The census is repo-scope
only, so an org-level runner that would serve the job is invisible; that case
fails safe, because `NoCapableRunner` maps to `Served` and defers to the lane
assertion rather than raising on its own. And `Unclearable` — a cancellation
requested and not honoured — is unreachable from this caller: nothing in the
observation model carries a cancellation-request timestamp, so it is passed as
`None` rather than inferred from something that is not it.

### A host that answers every probe while nothing is serving on it

Capacity, the doctor digest and storage all describe the *host*. A host can
answer all three cleanly while the process that actually takes work has been
dead for hours — which is what happened in every incident this workstream
exists for. The host was up. The runner was not.

`fleet status` now reads the attestation artifact each host's attester writes
every 300s to `$HOME/.tartci/state/host-attestation.json`, and turns it into
two kinds of finding: a persistent runner that is **loaded and crash-looping**,
and an attestation that **could not be read at all**. Both fold into
`problem_count`, reach the text and JSON surfaces, and clear `routable`.

**The raise predicate is `loaded && crash_loop`, never `verdict == "broken"`.**
Measured across the fleet at the time of writing: one host reports 2 broken
runners, another 8, a third 0 — and exactly one entry fleet-wide is `loaded`.
A broken verdict on an unloaded runner is history, not a fault: the plist is
not running, so nothing is failing to serve. Raising on the verdict alone would
report ten faults where one exists, and an operator who sees ten false faults
stops reading the check.

Three things the probe refuses to flatten:

- **An unreadable attestation is a finding, named by boundary.** `Scope`,
  `Transport` and `Parse` are different facts. `Boundary` carries no "absent"
  variant — a missing artifact is `Transport`, not a fourth thing. A LaunchAgent
  lives in the per-user GUI domain, so `launchctl list` over a non-interactive
  ssh session enumerates nothing *for a perfectly healthy job* — the attester
  reports whether it could read that domain, and a false there is `Scope`. Read
  that as an empty census instead and every healthy host looks like it has no
  runners; a document omitting the field altogether is refused as `Parse` for
  the same reason, since silence is not a claim that the domain was readable.
- **A stale artifact is not a current reading.** A file older than twice its
  own declared cadence is `Transport`-unreadable. Staleness is checked before
  any field inside the document is believed, because a stale artifact repeats
  its last word with total confidence. Age is a *signed* difference, so a
  timestamp ahead of our clock is refused as `Parse` — left one-sided, a host
  that stamps local time as UTC reads as fresh forever, and the gate quietly
  stops existing on exactly the host that needs it.
- **A document that does not parse is not a host with no runners.** A truncated
  or half-written artifact refuses as `Parse`. That is the exact shape of the
  failure this check exists to catch, so it must never read as a clean census
  of zero.

**`routable` deliberately does not name `attestation.readable`.** It was
written that way first, and the break-confirm loop proved the term
unfalsifiable: an unreadable attestation always raises exactly one problem, so
`problem_count == 0` had already cleared `routable` before that conjunct was
consulted. No inversion of it could turn any test red. A guard nothing can
break implies a protection that is not there, so it was removed and the real
coupling — the unreadable arm of `attestation_problems` — is pinned by a test
that *does* go red, carrying a readable-host control so its assertion cannot
pass for an unrelated reason.

Limits worth knowing before trusting a verdict. The probe trusts the attester's
own declared cadence and only bounds it with a default when the artifact omits
one, so a writer that lies about its interval widens its own staleness ceiling.
Crash-loop detection is the attester's verdict, not a rate computed here; this
code decides only whether that verdict should raise. And a host whose attester
was never installed reads as `Transport`-unreadable, indistinguishable from one
whose attester died — both are findings, so nothing hides, but the two are not
separated.

## Host-Health Pre-Dispatch Gate (optional)

For self-hosted runners *co-located with heavy interactive work*: read a shared
`host_vitals` signal during ship/run preflight and surface — or, opt-in,
hard-stop on — a saturated host before a ship runs into a jetsam/reboot failure
that reds the required gate for an *infra* reason.

**Off by default, fails open.** No `[host_health]` block or no signal file → no
read, no change. Missing/unreadable signal → treated as "no opinion", the ship
proceeds. (Inverse of backend-reachability preflight, which fails closed:
reachability gates correctness, host-health gates only crash-avoidance.)

```toml
[host_health]
gate = true                     # master opt-in (pre-dispatch gate)
block_on_critical = false       # true → `critical` hard-stops preflight (exit 4); default warns
classify_local_failures = false # true → relabel a local TEST failure as INFRA when a host
                                #        jetsam/WindowServer crash overlapped the leg window
# file = "/custom/host_vitals.json"   # default: ~/.local/state/pulp/host_vitals.json
```

`classify_local_failures` is an independent opt-in: it relabels a **local** leg's
`TEST` failure to `INFRA` (with an honest note) when the signal shows a host
incident during the leg. Conservative — only `TEST` is eligible, only local legs,
and it's a pure label (never flips `TargetStatus`, so a failed leg still blocks
merge). Fails open. Full behavior: `docs/local-mac-pool.md` § Infra-vs-code
failure labelling.

Signal contract: JSON with numeric `code` (0/10/20) and/or string `level`
(green/warn/critical) + optional `reason`; `code` wins. Shipyard ships no
producer — bring your own (Pulp's `tools/scripts/host_vitals.sh` + its launchd
sensor writes the default path). `SHIPYARD_HOST_VITALS_FILE` overrides the path.
Behavior when `gate=true`: green/absent → silent; warn → warn + proceed;
critical → warn + proceed, or fail (exit 4) when `block_on_critical`. Full table:
`docs/local-mac-pool.md` § Host-Health Pre-Dispatch Gate.

**Same-backend transient retry (`[ship] transient_local_retries`).** Off by
default (`0`, clamped `0..=2`). When set, a **local** leg that fails with a
transient `INFRA` blip is re-run once (or up to the bound) on the same backend
before the failure is recorded. Deliberately stricter than the global
`is_retryable` taxonomy: **`INFRA` only** — a local `TIMEOUT` would just re-burn
its wall-clock budget, and `CONTRACT`/`TEST`/`TREE_DRIFT` are authoritative.
Remote legs already have next-backend failover, so same-leg retry is local-only.
Each retry uses a distinct `<log>.retry<N>` path (attempt-0 evidence preserved);
a recovered leg is noted in `phase`, an exhausted one in its error message. With
the default `0`, execution is byte-identical to no retry. Composes with
`classify_local_failures` (a relabelled-`INFRA` failure becomes retry-eligible).
Full behavior: `docs/local-mac-pool.md` § Same-backend transient retry.

## The fleet default is production-only

A daemon started without `--repo` watches the fleet repositories only in
`--mode shipyard`. An isolated daemon is a sandbox or a test; watching the
fleet from it would poll the real repositories, and with a tunnel enabled it
would register webhooks on them. Keep any new default list behind
`requested_daemon_repos`, which applies it per mode.

## Durable Queue: daemon-owned execution

For an ownership-preserving reliability audit, use
[`docs/queue-reliability-control.md`](../../docs/queue-reliability-control.md).
It maps the foreground control, restart/orphan scenario battery, and existing
kill switches. The older P2b concurrency plan is historical; never use its
future-daemon wording as authority to change current request ownership.

The detached daemon must own a trusted temporary root independent of the
launching shell. `shipyard daemon start` creates a real owner-private
`<state>/daemon/tmp` directory, rejects a symlink at that path, sets mode 0700
on Unix, and exports it as `TMPDIR` before detaching. Preserve that invariant:
launchd and minimal SSH environments may omit `TMPDIR`, while macOS `/tmp` is a
symlink that hardened consumers correctly reject under `O_NOFOLLOW`. A shell
profile export is not a durable fix for daemon-owned work.

Self-update crosses a process boundary before daemon refresh: after verifying
the exact installed version, the old updater invokes that installed binary's
`daemon refresh` with explicit mode/global/state paths and requires its typed
refresh receipt. This ensures a newly shipped daemon-spawn invariant (including
the private `TMPDIR`) takes effect during the same rollout even when the command
began in an older Shipyard process.

The daemon keeps that protected `TMPDIR` for its own runtime files. A local
validation subprocess that merely inherited it receives a separate
owner-private ephemeral root outside the production writer domain, so test
fixtures cannot become protected writes accidentally. Do not relax the writer
domain predicate to accommodate fixtures, and do not replace an explicitly
configured trusted validation `TMPDIR`.

`src/pr_fold.rs` owns the one line of fold advice `shipyard pr` prints
before its gates: the current session comes from `WHENCE_SESSION_ID`, then
`CLAUDE_CODE_SESSION_ID`, `CODEX_THREAD_ID`, `CODEX_SESSION_ID`,
`CODEX_ROLLOUT_ID` (a blank value is skipped), a sibling's session from the
`prov.session` of its `<!-- whence {...} -->` body block, else from its owner
marker, and relatedness from shared first-two-component directory families with `pr.fold.noise_paths`
removed (default `.claude-plugin`, `.agents/skills`, `skills`, `planning`,
because the version and skill gates force every change to touch them). Both
changes must fit the size policy together. A draft, or an approved, queued,
armed or held sibling is never named, nor one with a fact that was not read.
`Ledger` counts the advice and each later `--fold` of it. It is advisory and
reports when it cannot start or complete the scan.
`src/app/pr_cmd/fold.rs` owns `shipyard pr --fold <branch>`: it runs before
trailers and gates, requires a clean tracked tree, resolves a local branch or
fetches `origin/<branch>`, and cherry-picks (`-x`) the non-merge commits of
`origin/<base>..<branch>` that `git cherry HEAD <branch> origin/<base>` marks
`+` (so a repeated fold is a no-op), skipping `chore: bump versions` /
`chore(versions): bump` subjects. Any failure aborts the pick and resets to the
starting commit.

When local validation is required, normal `shipyard run`, `shipyard ship`, and
`shipyard pr` records `deferred_targets` in repository-scoped ship state when
`--skip-target` removes every selected target. This state has no dispatched
runs and supplies no validation verdict. `shipyard ship --pr <n> --no-arm`
from the PR checkout dispatches the eligible targets and replaces the deferred
marker when execution begins. Use `shipyard ship-state show <n>` to read the
stored skip reasons.

`shipyard pr` submissions persist their resolved request and exact
checkout/configuration provenance, ensure the matching-version daemon is live,
and return after the daemon accepts durable ownership. (`shipyard pr` may
instead complete an enabled terminal steward handoff before local validation.)
Ending the submitting terminal, agent session, or model allocation must not
terminate the validation worker. Use `--foreground` only for explicit
interactive debugging where terminal lifetime should own execution.
This first replacement is deliberately Unix-only (macOS and Unix hosts) and
single-worker. On Windows and other platforms where the Unix process-group
contract is unavailable, these commands retain foreground execution instead of
pretending the job has durable daemon ownership. Parallel proof, sharding, and
multi-worker admission are separate work and are not implied by this feature.

The separate artifact transport proof is also default-off. It validates typed
manifests, exact source/toolchain/cache generations, authenticated chunk-prefix
resume with opaque manifest/session-bound plans, space watermarks, same-root
atomic publication, and safe exact-layout `tar.zst` extraction. Archive
consumption rejects traversal, links, duplicates, undeclared/missing members,
case-insensitive/Windows path aliases, unbounded decoder or layout metadata,
and type/mode/size/digest drift before atomically exposing an extracted tree.
Extraction reserves allocation overhead, rechecks live space around every
directory/file allocation, and reports a distinct published-but-parent-sync-
pending outcome after the atomic commit point; never blindly retry that outcome
as though no destination exists.
The proof does not select a host or dispatch a shard. A roaming/offline worker
is additive only and must be excluded or reassigned without blocking the
minimum completion set.
The `parallel_proof_canary_receipt` schema records exact proof/artifact,
exact admitted host observations/session generations, route, transfer/resume/
object-reuse bytes, exact cache-generation use, worker-minutes, wall-time evidence,
and a separately validated same-proof control-receipt digest. It requires zero model calls,
reports the measured speed/overhead gate, and never authorizes a merge. A
receipt digest alone is not durable publication. Use the default-off
`parallel_proof_canary_driver` to run the control strictly before distributed
work, recheck exact authenticated M3/M1 session and storage fences, bind actual
transport/resume counters and prefix digests, force avoided-cache-byte claims
and model calls to zero, and publish exact bytes through its crash-durable
immutable evidence store. Retain the complete fence observations, and durably
record distributed-started before mutation plus terminal failure on every
post-start error; never retry an unreconciled correlation. No production host adapter exists yet: do not use
ad-hoc SSH/rsync or treat policy enablement as authority to mutate hosts.
Follow [`docs/artifact-transport.md`](../../docs/artifact-transport.md) before
integrating it with a scheduler.

Each worker runs in a separate process group with an unpredictable generation
receipt. A restarted daemon adopts only a live process whose PID, job id, and
generation all match the durable receipt. A `Running` job without that exact
live identity becomes terminal `UNCERTAIN`; Shipyard never blindly replays work
that may already have produced side effects. Pending work is replay-safe only
when its canonical cwd, repository root/origin, HEAD, tree signature, and
resolved layered configuration still match. Legacy or malformed pending
requests are cancelled with an explicit reason and cannot block unrelated
valid jobs. `shipyard cancel` terminates the complete daemon-owned process
group, including descendants. A terminal worker receipt continues to reserve
the single execution slot until process-group death is proven; a failed kill
cannot release capacity into overlapping side effects.

The daemon also observes queued and running ship PRs. It cancels only when the
authoritative PR state is merged and GitHub reports the exact head SHA stored in
the durable request. For running work, the authenticated repository/PR/head
proof drives a durable, restart-idempotent termination transaction: freeze the
recursive process tree, prove it dead, then release leases and publish the typed
terminal outcome. Deferred work returns to pending only after the same proof.
Worker-receipt cleanup is generation-CAS fenced by job id, worker generation,
and root PID, so recovery cannot delete a replacement worker's receipt. Open
PRs, a different merged head, auth failure, timeout, legacy reason strings, and
malformed or ambiguous responses are no-ops. Terminal queue records are
immutable against stale worker progress, and a later daemon tick repairs a
missing typed outcome from the winning terminal record.

Daemon-owned GitHub work requires `[github.auth] source = "command"`, so an
existing daemon can refresh credentials independently of the submitting shell;
`env` and ambient interactive `gh` auth are intentionally rejected. A
running daemon from another Shipyard version must be refreshed before a new
job is persisted. Adding a new repository to a same-version daemon refreshes
its registration set while exact live workers remain independently owned.

Daemon shutdown is fail-closed when runtime ownership is ambiguous. If
`daemon stop` or `daemon refresh` reports an unconfirmed live PID or a fresh
empty/invalid `daemon/daemon.pid`, it preserves the PID file and socket rather
than guessing. Confirm that no Shipyard daemon is running for that state
directory, remove only the exact `daemon/daemon.pid` (and a non-answering
`daemon/daemon.sock` if present), then retry `shipyard daemon refresh`. A live
PID whose process started after the PID file was modified, or an invalid PID
file older than five seconds with no answering endpoint, is recognized as
reused/crash residue and removed automatically. Never delete the evidence
while its process or IPC endpoint is attributable to Shipyard.

A renamed or transferred repository keeps answering ordinary API reads at its
old slug (a 301), but the GitHub App installation lookup for the old name is a
plain 404, so a daemon watching the old slug fails webhook registration on
every retry while everything else looks healthy. Daemon start and `daemon
refresh` resolve each watched slug (anonymous read, then the configured
credential) and watch the name GitHub reports, logging the rename to the daemon
log. A private repository's new name is invisible to the anonymous read, and
the configured credential only answers 404 for the old one, so a slug that
credential answers HTTP 404 for is refused: dropped from the watch list with a
`refusing to watch <slug>` line in the daemon log, whatever the anonymous read
said (m1 watched the pre-transfer `danielraffel/pulp` for a day this way, with
6494 registration failures, because a rate-limited anonymous read made the
verdict "unknown"). A slug the credential could not answer for is kept.
`shipyard doctor` reports `daemon-repos` not ok for a watched repo that was
renamed or returns 404 to both probes; the fix is `shipyard daemon refresh
--repo <current name>`.

## Legacy Queue Recovery: killed-worker stale-running reaping

A `shipyard ship` / `shipyard pr` worker that is killed (SIGTERM, crash,
`kill <pid>`) leaves its job `status: running` in the durable queue
(`queue.json`). Before v0.68.0 this wedged the PR: every later same-PR ship was
refused with `SamePrShipRunning`, and there was no clean way out — `shipyard
cancel <id>` only handled pending jobs, `shipyard ship-state discard <pr>` left
the queue job intact, and the startup reaper
(`recover_stale_running_jobs_for_drain`) only fires on daemon restart, so a
long-lived daemon never recovered. The only fix was hand-editing `queue.json`.

For foreground and pre-daemon-owned jobs, the v0.68.0 queue recovery remains:
a `Running` job whose freshest heartbeat
is older than `DEFAULT_RUNNING_JOB_STALE_SECONDS` (180s) is treated as a dead
worker and reaped to `Cancelled` — at ship-submit time
(`refuse_same_pr_running_ship` reaps the stale job, then proceeds) and on every
drain admission pass (`apply_admit_pass_for_drain`). The reap re-checks
staleness under the queue lock, so a worker merely between heartbeats is never
killed; a "stale" job that revived between plan and apply defers conflicting
starts to the next pass rather than double-running the PR.

Pending and running ship jobs whose PR merged are cancelled only when GitHub
reports the same exact head SHA recorded in the durable request. The observer
batches by `(repository, PR)`, reuses one result for duplicate jobs, and
throttles re-observation for 30 seconds. GitHub reads must use the effective
`GhClient`, an explicit `--repo`, and the shared 15-second credential-plus-child
budget; auth, timeout, malformed JSON, and head drift all fail closed.

### Gotchas

- Recovery is heartbeat-age based, so a retry waits up to ~180s after the
  worker dies before it goes through. That is intentional — it must not reap a
  slow-but-live worker. Don't shorten it below the ~15s heartbeat interval's
  safety margin.
- Streamed output silence is not a dead-worker signal. A live subprocess may
  remain output-quiet well past 90 seconds while its durable heartbeat stays
  fresh; report that state as `quiet` and never promote it to `stuck`, infra,
  or fallback eligibility without a stale heartbeat or dead ownership proof.
- Do NOT launch a second `shipyard pr` for the same PR while the first is still
  alive. That is what strands a `running` job in the first place — one ship per
  PR at a time.
- On a pre-0.68.0 binary the manual recovery is still: `shipyard ship-state
  discard <pr>`, then mark the stuck `queue.json` job terminal (or restart the
  daemon to trigger startup recovery).

## Orphaned ship-state reporting

The queue reaper above recovers the *queue* `Job` when a worker dies. The
durable *ship-state* (`<state>/ship/<pr>.json`) is a separate store with no
orphan lifecycle: when the owning process dies mid-validation (host reboot from
a jetsam kill, daemon crash, `cmux` relaunch), the ship-state freezes in an
in-flight verdict forever. `ship_terminal_verdict` returns `None`, so auto-merge
reports `InFlight` and refuses to merge — the PR silently stalls with no signal.

Both `shipyard ship-state list` and `shipyard status` flag these. A state is
reported orphaned when it is still in flight (the same `ship_terminal_verdict`
predicate the auto-merge gate uses, so the two never drift) **and** the queue
confirms — or fails to disprove — a dead worker. The signal is **source-aware**,
established by cross-referencing a single queue snapshot (module
`src/ship_liveness.rs`), strongest to weakest:

| Evidence | Meaning | When flagged |
|----------|---------|--------------|
| `queue_stale` | matching *running* job whose heartbeat is dead past the reaper's 180s window (`is_stale_running`) — a provably gone worker | immediately (no time gate) |
| `queue_terminal` | matching job already terminal while the ship-state never finalized | immediately |
| `queue_absent` | queue consulted, no matching job (ship-state stores no job id → absence is *inferred*) | time-gated |
| `time_fallback` | queue unavailable — pure `updated_at` staleness | time-gated |

A live worker (running with a fresh heartbeat) or a *pending* (queued,
not-yet-started) job is never flagged, however old `updated_at` looks. The
`queue_stale`/`queue_terminal` signals surface a genuinely dead ship in ~3
minutes; the weak (`queue_absent`/`time_fallback`) signals require the staleness
threshold. Human output prints `ORPHANED? [<evidence>]: ...`; JSON gains
`orphaned: [{pr, stalled_minutes, evidence, pr_lifecycle}]` (`ship-state list`)
/ `orphaned_ship_states: [...]` (`status`).

**Queue evidence alone cannot tell you a verdict is still owed.** Every signal
above answers "did the worker die?" — none answers "is anyone still waiting?"
A PR can leave `OPEN` without Shipyard ever reaching a verdict: GitHub-native
auto-merge lands it on its own required checks, or a human closes it. The
record then sits in flight forever with nothing left to wait for. Measured on a
live store: 157 active records, 8 flagged, **5 of the 8 already merged**. The
detector was 62% stale, so the 3 real stalls were camouflaged — and the note it
printed, "auto-merge will not fire until it reaches a verdict", was false for
the majority of them.

So `ship-state list` resolves each **flagged** record's PR lifecycle
(`gh::pr_lifecycle_state`) and reconciles it before rendering:

| PR lifecycle | Line | What it means |
|---|---|---|
| `MERGED` / `CLOSED` | `RESOLVED [merged\|closed]` | terminal → no verdict is owed; blocks nothing, and the line names the exact `shipyard ship-state discard <pr>` to clear it |
| `OPEN` | `ORPHANED? [<evidence>]` | really is waiting on Shipyard; re-run `shipyard ship <pr>` |
| unreadable | `ORPHANED? [<evidence>]` | **fails closed** — says the PR state could not be read, so the record may already be resolved |

JSON gains a sibling `resolved: [...]` array with the same fields, so a consumer
counting `orphaned` counts only records that can still be waiting on Shipyard.

The threshold defaults to 45 minutes and is configurable:

```toml
[ship_state]
orphan_stale_minutes = 45    # clamped to [1, 525600]
auto_resume = false          # opt-in daemon abandon sweep (default off)
```

Detection (`shipyard ship-state list` / `status`) is **report-only** — it never
mutates anything, including the lifecycle reconciliation above (it reclassifies,
it never deletes). It cannot affect merge readiness: a flagged state is in
flight, which *Shipyard's* auto-merge gate already refuses. Note that this is
not the same as the PR being unable to merge — GitHub-native auto-merge lands
PRs on their required checks regardless — which is exactly why the record needs
reconciling against the PR rather than trusting the queue alone.

**Opt-in abandon sweep (`auto_resume`, default off).** When enabled, the daemon's
periodic reconcile pass runs `ship_resume::sweep_orphaned_ship_states`: for a
strongly-orphaned in-flight state it sets a terminal `abandoned` marker
(`ship_terminal_verdict` → `Some(false)`), so the wait/auto-merge path stops
blocking and a human re-ships. Deliberately conservative — marking a *live* ship
failed is the one catastrophic error, so it abandons **only** on `queue_stale`
evidence (a provably dead owning worker) and fails **closed** (an unavailable
queue never abandons). The sweep snapshot only *selects candidates*; the abandon
decision is re-made per PR under the per-PR lock, re-checking in-flight status
**and re-reading the queue live** — never the sweep snapshot — so a worker that
starts or resumes during the sweep (e.g. an operator re-shipping the moment they
see the orphan) shows live and is spared. It never auto-re-dispatches (no
resume→die→resume loop), and abandonment is idempotent (an abandoned state is
terminal). Emits a `ship_state_abandoned` daemon IPC event. With the default
`false`, the sweep opens no queue and mutates nothing.

**Recovery clears the marker.** Re-shipping an abandoned PR (`shipyard ship
<pr>`) clears `abandoned` when the ship execution begins — on both the
reuse-existing-state and the archive-and-replace fresh-attempt paths — so the
re-validated PR is no longer short-circuited to failure. `shipyard ship-state
discard <pr>` remains the manual alternative. The config load is scoped to the
daemon's own runtime mode, so an isolated daemon reads its own overlay.

### Gotchas

- Only the strong signals (`queue_stale`/`queue_terminal`) are proof of a dead
  worker; the weak ones are staleness heuristics. The time threshold only gates
  the weak signals, so don't shorten it toward normal leg durations — a false
  positive is harmless (it just invites an operator to look; it cannot merge or
  cancel anything), but the weak signals are the noisy ones.
- Classification is lazy and read-only: computed at `ship-state list` / `status`
  time from one queue snapshot, with no daemon startup sweep and no write-back.
  The module opens the queue/ship stores only when they already exist, so
  running a diagnostic in a fresh directory materializes nothing.
- A state stops being reported the moment a live worker touches it or it reaches
  a verdict.
- The PR lifecycle lookup is **bounded twice**: it runs only for records the
  queue evidence already flagged, and no more than `MAX_PR_LIFECYCLE_LOOKUPS`
  (25) times per invocation. A healthy store issues zero GitHub calls. Do not
  move it above `classify`, or `ship-state list` becomes one API call per
  active record (157 on a real store, versus 8); and do not lift the cap — a
  mass-orphan event is exactly the burst GitHub throttles independently of the
  core quota. Records past the cap keep `Unknown` and stay flagged.
- `Unknown` is a lifecycle value, not an error to swallow. Any unreadable PR
  state — auth failure, rate limit, network — must keep the orphan verdict, so
  a GitHub outage can never make real stalls disappear from the list.

### `RunAtLoad` is not supervision

`svc.sh install` — the GitHub runner's own installer, which `shipyard runner
register` delegates to — writes a LaunchAgent with `RunAtLoad` and **no**
`KeepAlive`. It starts the job once and says nothing about what happens when it
stops. A freshly installed runner is running, so this looks supervised and is
not.

The consequence is that an ordinary, correct developer action removes a lane.
A force-push trips `cancel-in-progress`; the cancel reaches the runner as a
signal (`Runner will be shutdown for UserCancelled`); it exits; nothing brings
it back. On 2026-09-05 that took out the only macOS runner for
`danielraffel/Shipyard`, and a read-only sweep afterwards found **four** runners
in the same shape across two hosts — one already offline on a repository whose
only runner it was, quietly unserved with no queued work to make it visible.

`shipyard runner register` now patches the definition between `install` and
`start`, so the job is loaded with the policy in place. Three rules worth
knowing if you touch it:

- **Never on an ephemeral runner.** It is *supposed* to exit after one job;
  restarting it in place would respawn it forever and defeat the isolation it
  exists for. The fix would become a new bug.
- **Refuse rather than guess.** If the installer's template changes shape, it
  errors instead of returning the definition unpatched — a silent pass-through
  would recreate the original bug invisibly on every runner from then on.
- **Idempotent.** A duplicate key makes a plist malformed, which would turn a
  merely-unsupervised runner into an unloadable one.

**Existing runners predate this and are not retrofitted.** To audit one by hand,
read its plist — and query the *right* launchd domain, since a LaunchAgent is
invisible from another session:

```sh
launchctl print gui/$(id -u)/<label>          # run against a known-loaded job first
grep -c KeepAlive ~/Library/LaunchAgents/<label>.plist
```

## Runner Provisioning (register / list / remove / tag)

The `runner` family also *provisions* self-hosted GitHub Actions runners, not
just recovers them. This is the generic, repo-agnostic path for bringing a Mac
into a repo's CI fleet — used to stand up the Mac Studio's pulp runners. Pure
naming/index/label/table logic lives in `src/runner_provision.rs`; the shell
side (gh, `config.sh`, `svc.sh`, local `~/actions-runner-*` dirs) is
`src/app/runner_provision_cmd.rs`. See `docs/runner-provisioning.md`.

Pinned runner upgrades are fail-closed: never automatically stop or upgrade a
service-installed runner. Retain it unchanged when it already matches the pin;
otherwise report it deferred with exit 3 and leave its job eligibility
unchanged. Upgrade a configured service-less runner only after a
fresh GitHub observation proves it offline and idle, then repeat that check at
the final rename boundary after staging. Clone-stage and verify the replacement
before activation, keep the intact original until the new service starts, and
use the runner's compound `svc.sh uninstall` to stop/remove a partially started
replacement before restoring the original directory. Never re-run fresh
`config.sh` over a configured upgrade.
Toolchain readiness checks are silent probes; never let their stdout/stderr
contaminate normal or JSON output.

### Machine tag (load-bearing for multi-Mac fleets)

Runners are named `<repo>-<machine-tag>-NN` (e.g. `pulp-studio-01`). The tag is
an explicit per-box value stored at `<state_dir>/machine-tag`, **never derived
from the hostname** — two MacBook Pros can share a hostname, so a
hostname-derived tag would collide. Set it once per machine:

```bash
shipyard runner tag --set studio   # or m1, m5, …
shipyard runner tag                # prints the stored tag
```

### Register

```bash
# Host must already have the toolchain/caches (repo-specific bootstrap).
# This step only registers runners and points their .env at the shared caches.
shipyard runner register --repo Generous-Corp/pulp --count 3 \
  --ci-root /Volumes/Workshop/ci/pulp [--dry-run]
```

- Names continue from the highest existing `<repo>-<tag>-NN` (any machine), so
  re-running appends exactly `--count` capacity without collisions. Existing
  configured runners are reconciled separately. Reserve every existing
  runner's unchanged `.env` allocation, including other repos and old tags on
  the same host, before dividing remaining cores across
  additive runners; fail closed rather than let a late activation overcommit
  the host.
- Default labels: `self-hosted,macos,arm64,<repo>-build,<repo>-build-<tag>`.
  `<repo>-build` is what a repo's workflow selects for normal routing;
  `<repo>-build-<tag>` pins work to one machine. Override with `--labels`.
- Per-runner `_work` is `<ci-root>/work/<name>`; the `.env` points ccache and
  FetchContent at `<ci-root>/cache/*`. Cache *size* is owned by the host's
  `ccache.conf`, not this command.
- Runner registration is deliberately fleet-pinned and uses `--disableupdate`.
  Its `.path` is system-first so `/usr/bin/tar` resolves before Homebrew, and
  Rust lives under that runner's own `_toolcache/{rustup,cargo}` on local disk.
  Never point those homes through a symlink to a shared/external build volume;
  an offline filesystem can otherwise wedge `Runner.Worker` inside native
  `open` before Shipyard receives a useful failure.
- Existing-runner reconciliation parses `.runner` and requires its `agentName`
  and repository URL to match the requested runner before any mutation.
  Service-installed runners are never auto-stopped or upgraded; matching pins
  are retained, while outdated services are deferred unchanged (exit 3). A service-less runner is eligible only after a
  fresh GitHub observation proves it offline and idle, with a second check at
  the final rename boundary after staging. Eligible upgrades clone-stage and
  verify the full replacement before activation, retain the intact original
  until the replacement service starts, and uninstall failed service setup
  before rollback. Never activate a partial extraction.
  If an existing runner becomes busy, online, or service-managed during
  staging, defer that reconciliation and continue the additive registrations.

### List and remove

```bash
shipyard runner list --repo Generous-Corp/pulp   # live pool, grouped by machine
shipyard runner remove --name pulp-studio-03 --yes [--purge-dir]
```

Removal uses the runner's compound `svc.sh uninstall` before GitHub
deregistration. Do not replace it with `svc.sh stop`: stopping alone preserves
the LaunchAgent plist and leaves a stale `runsvc.sh` Background Item after the
runner directory disappears. If uninstall fails, removal fails closed before
requesting or consuming a GitHub removal token.

`list` aggregates across machines straight from GitHub (no controller needed)
and reconciles local `~/actions-runner-*` dirs against GitHub to flag orphans.

### Audit (host-class drift)

```bash
shipyard runner audit --repo danielraffel/Shipyard   # exit 1 on any drift
```

`audit` checks every runner against the host-class scheme — a conforming
`<repo>-<class>-NN` name, the shared `<repo>-build` routing label, the
`<repo>-build-<class>` pin label, and agreement between the class in the name
and the class in the labels. It flags non-conforming names (e.g. a hand-named
`daniels-macbook-shipyard`) and missing labels (e.g. a runner registered with a
bespoke `--labels` that dropped `<repo>-build-<class>`), exiting non-zero so CI
or a cron can gate on a clean fleet. For configured runners on the current
machine, it also requires `.path` to match Shipyard's generated system-first
value exactly. This rejects interactive/session PATH capture before a missing
or ephemeral executable directory can wedge `Runner.Worker`. New and
service-less registration runs `config.sh` under that canonical PATH and
rewrites `.path` before service start. A service-installed runner remains
fail-closed until it is drained, stopped/uninstalled with its own `svc.sh`, and
reconciled by `runner register`; Shipyard never stops a live runner implicitly.
This is the foundation for M5 joining
by class with zero bespoke setup. Pure naming/label logic; physically
confirming a `*-studio-*` runner is on the Studio is `runner capacity`'s job
(reads the host machine tag over SSH). Full design:
`planning/2026-06-01-multi-mac-controller.md` (Shipyard #316).

### Capacity (VM-slot accounting)

```bash
shipyard runner capacity --json   # exit 1 if any host unreadable
```

macOS caps **2 running VMs per host** (XNU kernel quota; Pulp plan Appendix D).
`runner capacity` reads each `[host_class.<name>]`'s running Tart VMs (locally
for the controller's own box, over SSH otherwise), enriches each running VM with
`tart get <name> --format json`, and counts only macOS/darwin VMs as consuming
the macOS quota. Set `tart_home` when launchd supervisors use a non-default Tart
store; the probe then runs with `TART_HOME=<absolute-path>` and reads the same
store. Linux/Windows Tart VMs do not reduce this free-slot count.
**Fail-closed:** an unreadable host or VM OS counts the host as 0 free and the
command exits non-zero — a silent host must never read as spare capacity.
Configure host classes in the machine-global config (`shipyard paths`) or an
untracked `.shipyard.local/config.toml`. A host class names programs the
controller spawns (`tart_bin`, `tartci_bin`, `github_cli`, ...) and the SSH
destination it reaches, so a tracked layer may not set `host_class`: `runner
capacity`, `runner reroute-watch`, `runner fleet-status`, `runner watch` and
`ship`'s macOS VM-slot admission refuse one in `.shipyard/config.toml` or a
committed `.shipyard.local/config.toml`, naming the file, before probing
anything. (`who` and `fleet-update` already read only the machine-global config.)

```toml
[host_class.studio]
# ssh omitted → the controller's own box, read locally
cap = 2                                    # Studio may raise via Appendix-D override
tart_bin = "/opt/homebrew/bin/tart"        # if tart isn't on the SSH PATH
tartci_bin = "/Users/ci/.local/bin/tartci" # for fleet-status doctor probes
tart_home = "/Users/ci/VMs"                # absolute path; no shell/tilde expansion
labels = ["self-hosted", "macos", "arm64", "shipyard-build-studio"]

[host_class.m1]
ssh = "m1-ci.local"
cap = 2
tart_bin = "/opt/homebrew/bin/tart"
tartci_bin = "/Users/ci/.local/bin/tartci"
tart_home = "/Users/ci/VMs"

# [host_class.m5] arrives later — same shape, inherits cap = 2.
```

This free-slot count is what the cloud→local reroute watcher (#316 Part C)
gates on: drain a still-queued cloud macOS job to local only when `free > 0`.

Use `shipyard runner fleet-status --repo <owner/repo> --target macos --json`
for the operator view that answers "can queued jobs actually drain?" It combines
capacity with host-local `tartci doctor --reap --json`, supervisor heartbeat
freshness, Tart storage admission headroom, ccache size versus its configured
maximum, the repository's complete registered-runner inventory, per-host
routability, and oldest queued macOS age. Registered-runner labels make metal
pools such as MacPro Linux and Mac Mini Intel visible without adding them as
Tart host classes. Declare machines that should exist even before registration
under `[runner.fleet.expected_host.<name>]`; matching is an extensible,
case-insensitive required-label subset rather than hard-coded machine names:

```toml
[runner.fleet.expected_host.macpro]
labels = ["self-hosted", "Linux", "X64", "pulp-host-macpro"]
min_online = 2

[runner.fleet.expected_host.macmini]
labels = ["self-hosted", "macOS", "X64", "pulp-host-macmini"]

[runner.fleet.expected_host.macbook_air]
active = false # planned inventory: visible, but does not alert yet
labels = ["self-hosted", "Linux", "ARM64", "pulp-host-macbook-air"]
```

Active expected hosts default to `min_online = 1`; absent or offline matches are
reported as `expected_host_unavailable`. Inactive hosts remain visible without
making the command unhealthy. A declared host whose labels cannot serve
`--target` carries `serves_target: false`, prints under an `other targets`
heading, and does not raise the top-level verdict — a Linux or Intel-Mac
shortfall is inventory news, not a fault in the macOS lane you asked about.
`alert_any_target = true` on an entry counts its problem whatever `--target`
is (and prints it with the lane hosts). No target names an Intel Mac, so
without it an offline one never raises anything; a non-boolean value is a
config error.
It is read-only and exits non-zero when a host is
unreadable/unhealthy, a merge-group Linux build requests `ubuntu-latest` while
an online idle self-hosted Linux x64 runner exists, or queued macOS work is older
than `--queued-age-threshold-secs` while routable capacity exists. Use
`--queue-run-limit N` to keep live debugging snappy on a large queued backlog.
That limit does not cover merge-queue, enrollment, or release calls, so every
GitHub read in one fleet tick also shares a 30-second absolute deadline. An
expired tick renders a fail-closed partial assessment; do not wrap the command
in a longer retry loop or treat missing observations as idle capacity.

**`routable=false` is not always a capacity fact — read `routing_confidence`.**
A host reports its own GitHub reads, and those share an IP rate limit and the
host's network, so a read that merely did not complete used to make otherwise
healthy capacity unroutable: one org-scope timeout produced `routable_free=0`
against `free=4` while the repo scope read fine seconds later. A failed read is
now classified `transient` (timeout, 5xx, rate limit), `denied` (401/403, bad
credentials), or `unclassified`. Only a transient one is retried, so a 403 never
burns quota on a retry that cannot help. Transient markers are matched *before*
status codes on purpose: GitHub serves a rate limit as HTTP 403, so a
status-first reading calls the commonest recoverable failure permanent. When the
controller's own repo-scope census answered and found online lane runners, a
host's non-denied read failure is demoted to a named `degraded_observations`
entry and the report carries `routing_confidence=degraded` plus
`routing_degraded_reasons` — the gap is never dropped, because "I could not read
X" and "X says no" must not look alike. A denial keeps its host unroutable, and
so does any gap with nothing to corroborate it: a tick where nothing was
readable still reports zero routable slots. `runners.attempts` and
`runners.boundary` say how the central census itself fared.

The report retains optional workflows, finds queued jobs inside `in_progress`
workflows, and compares exact merge-group SHAs. A tick spends at most two
active-run list requests plus 50 per-run job requests; larger observations
fail visibly with `OBSERVATION_TRUNCATED` instead of exhausting the monitor's
own API budget. Its local snapshot detects cleared auto-merge enrollment with
a separate 25-PR reconciliation cap and the same truncation signal.
Release staleness uses the oldest releasable commit when available and
conservatively falls back to the release publication age when a bounded commit
scan proves releasable work exists but cannot recover that timestamp.
Consume the stable reason codes rather than chat-turn counts. With host classes
configured, `runner watch` invokes this observer by default. This path never
uses Orchard and never mutates GitHub.
The watcher resolves the repository default branch; use `--fleet-base` or
`runner.watchdog.fleet_base` for a different merge target.

Use `shipyard runner steward` for agent-neutral merge-on-green reconciliation.
It observes by default; `--apply` enables exact-head guarded queue admission,
reruns, and narrowly policy-scoped capacity-preemption mutations. `--infra-rerun`
(default `enforce` under `--apply`) re-runs a required check that failed for an
infra reason (per `shipyard diagnose`, including a dependency or provenance
fetch step that timed out, rule `fetch_timeout`) on any open pull request, never
`review-verdict`, at most twice per head and check with a 20-minute backoff, and
reports "infra outage suspected" in `infra_rerun.findings`. It re-runs only that
job (`POST /actions/jobs/{id}/rerun`), so an advisory job that failed for real in
the same run no longer blocks it; see
[references/merge-steward.md](references/merge-steward.md#infra-reruns---infra-rerun-every-open-pull-request).
Every pass also reports tick-start invariants in `repos[].invariants`
(`{id, ok, detail, fix}`: `required_context_producer`,
`approval_admission_config`, `required_never_ran`, `reviewer_verdicts_counted`, and
`recovery_consumer` when recovery publication is on: it fails whenever no `shipyard runner
recovery-worker --apply` ran in the last 3 hours (whatever the backlog), and while that holds the steward defers new requests as
`recovery_request_deferred:no_consumer`);
they only read and report, and `--no-invariants` turns them off. `shipyard runner
steward-invariants --fleet-repos F --clones D [--heal]` checks, once per tick,
that every fleet repository has a steward config clone, and with `--heal` clones a
missing one; see
[references/merge-steward.md](references/merge-steward.md#tick-start-invariants). Client-side
REST direct merge is refused because GitHub cannot atomically bind both complete
check materialization and the validated base revision; use a server-owned merge
queue or the server-enforced exact-head merge below. A base with no merge queue (GitHub offers
queues only to organization-owned repositories) reports
`merge_path: server_enforced_exact_head_merge` when GitHub requires a check set
that includes the approval context (`--approval-context`, default
`review-verdict`) and that rule is bound to an app (`integration_id`); an
unbound rule leaves the base `direct_merge_refused_server_enforcement_required`.
There the steward merges an owned head with `mergePullRequest`
(`expectedHeadOid` = that head, `MERGE`) through the ordinary `gh`/`ghapp` path,
only when every required check (from the live ruleset) is green at that head,
the exact-head approval gate returns `Approved` (`NotRequired` is refused), and
GitHub reports it `CLEAN`, or `UNSTABLE` under an advisory list. The steward
runs any [configured merged-tree invariants](references/merge-steward.md#merged-tree-invariants)
before admitting the approved head.
`UNSTABLE` means every required rule is met and some other check is red or
pending (an unmet required rule is `BLOCKED`). The steward merges such a head only when
the base's `.shipyard/config.toml` sets `[auto_merge] unstable_advisory_checks
= ["zizmor (report only)"]` and that list names (exact, case-sensitive
name) every check on the head that no required rule selects and that is red
or pending. Every check-run observation counts on its own (a green run of the
same name never hides a red one); a commit status counts by its newest status
per context. An unlisted, renamed or new check
holds the head, and so do the steward's own `shipyard/steward-recovery` status
(never advisory) and an `UNSTABLE` state with no visible non-green check.
With the key unset, a list that is not an array of check names, an
`auto_merge` that is not a table, or a base config that cannot be read, only
`CLEAN` is admitted (the default). A held head reports `merge_state:UNSTABLE`;
the decision's contexts name each check that holds it (`<name> (not in
unstable_advisory_checks)`) and each list entry that matches no check on the
head (`unstable_advisory_checks entry matches no check: <entry>`), so a typo
shows. With `[auto_merge] repair_unstable_reds = true` (default off), an
approved held head whose holding check is red (not only pending) reads
`unstable_failed:<checks>` instead, for the repair lane, and
`unstable_red_exhausted:<checks>` (the coordinator) once one check has gone
red on more than two runs at that head. It routes; it never admits. Per-PR mutations are `merged_exact_head:<sha>` (followed by
`,advisory_not_green:<a>|<b>` when advisory checks were red or pending; the
tick summary line shows them as `advisory_not_green=#<n>:<a>|<b>`),
`waiting_head_approval`, and
`waiting_required`. It never arms native auto-merge on such a base, because an
armed request survives a later push by anyone with write access; any armed
request on an owned PR is disarmed (`auto_merge_disabled:<sha>`) on every
`--apply` pass, approved or not. The org-queue path never takes this merge.
For the base given with `--base`, whatever its `merge_path` (including
`direct_merge_refused_server_enforcement_required`, where a surviving arm
merges directly), the steward, as that base's single admission writer, also
sweeps every open PR, owned or not, and withdraws what the exact-head gate does
not admit. Other branches are covered only by running the steward per base.

A pass past `--pass-budget-secs` (default 240; 0 disables), or after GitHub reports the API rate limit exceeded, starts no new per-PR work: remaining rows report `deferred_pass_budget`, are never admitted, armed, enqueued or dequeued, and are taken first next pass. Keep the budget under the scheduler's timeout so the report still prints.

Every row of a steward pass also names why that pull request is not merging:
`blocked_on` (one token, such as `no_verdict`, `held:review-verdict`,
`approval_excluded:unattributed`, `required_never_ran:<contexts>`,
`merge_state:DIRTY` or `owner_decision`) and `since` (when that state began,
UTC), and each repository carries `blocked_summary` (counts per token and the
three oldest blocked rows with `age_minutes`). Read those instead of inferring
the state from `mutation`: `waiting_head_approval` alone does not say whether
nobody reviewed the head, a reviewer holds it, or its approval is excluded.
A row with an `error` also carries `error_kind`: `read` (a 5xx, timeout, dropped connection or rate limit while reading; the next pass retries it, so treat the row as unobserved, not refused) or `policy` (a decision or a failed action). The steward tick logs the first as `read_deferred=` and the second as `pr_refused=`, except a policy row whose blocker is `no_verdict` or `awaiting_review`, which is included only in `waiting_approval=`. A head the approval gate admits but the queue-arm guard refuses for want of a counting verdict (for example a carried approval the guard will not carry, while the `review-verdict` check is green) reads `no_verdict` with the guard's reason in `blocked_detail`, its next action reads "Needs review at head <sha>", and it never ranks `approved_green`: the guard decides at admission, so a green approval check never stands in for a verdict. A tick with only reviewer waits has exit code 0. HOLDs, failed required checks and unverifiable verdicts remain `pr_refused=` and retain the failure exit code.
The full token list is in `docs/automated-draining.md`. Each row also carries
`next_action` (`actor`, `action`, `stop`), and `shipyard wait pr <n> --state
actionable --timeout <s> --json` gives one pull request that answer live and
returns only when the caller must act or may stop (exit 1 on timeout: nothing
to do yet). Agents run it before declaring themselves blocked.
When the actionable wait attributes a failed required check to a repair owner,
it keeps `actor: author` and names the owner in `action`. See the
[CI skill](../ci/SKILL.md) for the comment format and fallback behavior.

A required context bound to an app counts that app's check run or its commit
status (newest wins), as GitHub does: a status created by
`github-actions[bot]` satisfies a rule bound to GitHub Actions (15368), and a
status of that name from anyone else never does. So a repository whose job
posting the context was renamed still admits on the status alone, instead of
reporting `required_never_ran:<context>` while GitHub shows the rule green.
`required_never_ran` counts only the newest commit status of a context (from
the same creator) as running, and on a head older than 10 minutes ignores a
pending status no required rule names. A head with no check older than 5
minutes reads `required_pending` for 5 minutes from its `since`, the later of
the pull request's creation and the head's committer date (never a future
one), and a never-ran row's `since` is null unless both are known. Its next action is to merge the base once
and push; dispatching the workflow is not offered.

- **Disarm (always live).** An armed native auto-merge request on such a head
  is disabled (`disarmed_stale_auto_merge:<sha>`, audit
  `disarm_stale_auto_merge`). It fails closed: an approval that cannot be read,
  a live head that moved since the census, or a head at the ejection cap
  disarms. An armed request on an owned PR is disarmed unconditionally
  (`auto_merge_disabled:<sha>`, audit `disable_auto_merge_owned_pr`).
- **Dequeue (gated).** GitHub consumes the arm when it enqueues, so a head it
  enqueued past approval is withdrawn by removing its queue entry
  (`dequeuePullRequest`). The machine-global switch
  `[merge_steward] unapproved_dequeue = "report" | "apply"` gates it and
  defaults to `"report"`: the sweep computes and reports
  `would_dequeue_unapproved:<sha>` / `would_dequeue_unreadable_streak:<sha>`
  (and every deferral and streak) but never calls the mutation. Under
  `"apply"` it reports `dequeued_unapproved:<sha>` or
  `dequeued_unreadable_streak:<sha>` (audit `dequeue_unapproved_queue_entry`).
- **What counts as evidence.** Only a successful read of the queued head's
  judgement: a HOLD at that head, an approval only for another head, no
  approval where one is required, or a confirmed absent base config. A config
  404 is `PolicyReadError::Absent` only when `gh`'s own stderr says
  `gh: Not Found (HTTP 404)` (never the command's arguments, never a token or
  installation failure) and a second read agrees: the base branch reads back
  and `.shipyard` is absent or lists no `config.toml`. An approved head at the
  ejection cap is never dequeued for the cap alone; the disarm side applies the
  same classified-interruption excuse as the arming paths.
- **Unreadable defers, visibly.** An unreadable judgement reports
  `dequeue_deferred_unreadable:<sha>` and returns its read error as the PR's
  error, so the pass is unhealthy and the tick summary shows `errors>0`. Only a
  PR-specific failure (a GraphQL answer with `errors` or `pullRequest: null`, a
  4xx on that PR's records) advances the consecutive-unreadable streak
  (`dequeue_unreadable`, keyed `repo#pr:head`); the third consecutive one
  dequeues. A base-wide or transport failure (the policy, 5xx, 401/403/429,
  rate limits, timeouts, credentials) never advances it, so an outage cannot
  drain the queue. Any successful judgement clears the streak, and each
  applying pass prunes it once the PR is unqueued or its head changes. A dry
  run never changes it.
- **Bounds.** At most two entries leave the queue per repository and base per
  pass; the rest report `dequeue_deferred_cap:<sha>`. The steward records when
  it removed each head (`steward_removals`), and exactly those removals (each
  matched to a timeline removal within three minutes) are not counted toward
  `EJECTION_CAP` on the steward's own gate. `queue-arm-guard` has no ejection
  cap of its own.
- **Superseded is the author's to close.** `next_action` for a `superseded`
  PR is `actor: author, stop: true`: confirm the successor named in the body
  or comments merged or carries the change, close the PR with a comment
  naming it, and move on. It no longer names the owner, so no agent waits for
  Daniel on work that already landed.
- **A queued required job is not a blocker.** When every pending required check
  is a check run still queued for a runner, `blocked_on` is `capacity_queued`
  and `next_action` (`actor: ci`, `stop: false`) begins "Not blocked": take
  other work, do not push, do not stop. Dwell limits treat it like
  `required_pending`.
- **A job GitHub refused to start for billing is the owner's blocker.** When a
  failed required check run carries "The job was not started because recent
  account payments have failed or your spending limit needs to be increased",
  `blocked_on` is `ci_billing_blocked:<contexts>` (`actor: owner`, stop), not
  `required_pending`. Do not push, re-run or wait on the reviewer: the owner
  clears the Actions billing limit, then the failed run is re-run.
- **Unparking.** A parked PR (`PARKED/*`, `shipyard:hold`) carries a comment line
  `parked-on: <owner>/<repo>#<n>[, ...] [label=<name>]`. When every referenced PR is
  merged or issue closed, the steward removes the governed label, comments
  `unparked: ...` and reports `unparked=#<pr>`; a ref closed unmerged gets one
  `unpark_needs_look=#<pr>` comment and keeps the label. Only an unedited marker
  counts, written by a trusted non-author (`OWNER`, `MEMBER`, `COLLABORATOR`, or
  the fleet App on a PR it did not open) or by whoever applied the governed
  label, per its newest `labeled` event (no readable event, no unpark). So a
  fleet agent may release a hold the App placed, even on an App-opened PR, but
  never a hold a human placed, and a PR author never escapes someone else's hold.
  `owner-decision` is never removed (a later `repaired:` comment reports
  `owner_decision_maybe_stale=#<pr>`). Write the marker when you park a PR on
  another PR.
- **Labels.** `owner-decision`, `superseded` and `PARKED/<platform>` PRs are not
  exempt: they should never be queued, so on positive evidence they are
  dequeued like any other. Those three labels and the deliberate holds in
  `HOLD_LABELS` (`shipyard:hold`, `shipyard:no-auto-merge`) deny admission:
  `classify_pr` returns `ExcludedLabel` (after the opt-out label, before queue
  position) so no enqueue, exact-head merge, native arm or backstop arm happens
  while one is attached. After label removal, the steward can recheck admission.
  Other guards still apply.
  The set lives in `excluded_admission_label` in `src/merge_steward.rs`, which
  the `blocked_on` report reads too. A held PR reads `excluded_label:<label>`,
  never `merge_state:DIRTY` or `required_failed`, so the steward never routes
  it to the repair lane. The label also withdraws admission already granted: on
  every pass `held_withdrawal` disarms an armed request and dequeues a queue
  entry on a PR carrying any of these labels, approved or not. It settles an
  `uncertain` withdrawal from a fresh read first, re-reads the labels and
  state uncached and bound to the node ID (an unreadable read, a removed
  label or a merged PR writes nothing), dequeues whenever the PR is queued
  (even after a failed disarm, an arm consumed into the queue, or a `LOCKED`
  entry), counts only writes GitHub accepted that a second read confirms, and
  comments once per head and label naming the label and the pass. An
  unconfirmed write stays as `intent` and the next pass settles it
  (Generous-Corp/pulp#13207 merged 11 minutes after `superseded` because a
  label used to stop only new admission). It is group A: the host clamp and
  `unapproved_dequeue = "report"` do not lower it; `merge_queue/HOLD` does
  stop it. The window is about 12 minutes on m3 (one tick plus one pass).
  A queued PR cannot be withdrawn by hand: GitHub refuses a push to its
  branch (`GH006`) and the `ghapp` pr-close guard refuses closing it; it
  leaves the queue only through a steward dequeue, a reviewer HOLD at that
  head, or its group's ejection. The infra re-run sweep reads the same function, so a held
  PR gets no infra re-runs. The base-fix `jump` enqueue and the `runner
  carrier` planner (`ExcludedLabel` hold: no re-arm, re-dispatch or branch
  update) read it too, and the `ghapp` queue-arm guard refuses the same labels
  on any arm, enqueue or merge with no override (`docs/ghapp-guards.md`).

The reviewer policy is read once per pass, strictly (`read_policy_required`).
Every withdrawal runs under the PR mutation guard on Shipyard's internal
queue-mutation path, whose one-shot nonce the `ghapp` `queue-removal-guard`
accepts; a plain `gh` disarm or dequeue is refused as an unaudited queue
removal. A dry run (no `--apply`) changes nothing. The `--arm-unqueued`
backstop reads the policy just as strictly, so it never arms what the sweep
would withdraw.
The bound rule is satisfied only by a check run carrying that app id (the
canonical `review-verdict` job, github-actions 15368); an app-less status of
the same name never satisfies it. The canonical job fails unless the head is
allowed, and the steward also requires the newest same-named commit status to
be `success` when one exists: a refusing status makes the head `required_failed`
(`review-verdict (commit status)`). `--arm-unqueued` reports `not applicable`
on any base without a merge queue and arms nothing there.
Apply mode is restricted by central mutation
authority, durable write-ahead intent, and live revalidation immediately before
every GitHub write. Transient retry limits are also fenced against GitHub's
durable `run_attempt`, so losing a controller cache after an accepted rerun
cannot reset the budget. The built-in capacity preemption preset applies only to
explicitly advisory Pulp workflows; required workflows and unknown repositories
are disabled because GitHub cannot bind a cancellation to an atomic job-state
snapshot.

The case-insensitive `5·unresolved` label is a fail-closed provenance blocker
by default. A matching current PR reports `provenance_blocked` and receives no
mutation. Repeat `--provenance-blocking-label <label>` for another repository
vocabulary; live revalidation must observe the blocker absent before authority
returns. This decision precedes opt-out, and both same-process and restarted
force-cancel terminalization re-read the current PR's blocker, opt-out, and
exact-head management authority before making the final POST.

Stewardship is opt-in per immutable head. Prefer making the receipt atomic with
PR creation: set `[merge_steward].auto_handoff = true` on the protected base
branch and run `shipyard pr`, optionally adding `--workstream-id ID
--context-url URL`. Shipyard never trusts the PR branch to enable that
default.
Immediately after the PR exists and before validation starts, Shipyard writes
the receipt; without explicit values it uses `OWNER/REPO#PR` and the PR URL.
Use `--no-steward-handoff` only as an explicit project-default override.

When submitter provenance must survive the invoking agent disappearing after
GitHub accepts the PR, configure an argv-only hook in project config:

```toml
[pr.provenance]
command = ["whence", "--pr", "{pr}", "--auto"]
required = true
```

`shipyard pr` expands `{pr}`, `{repo}`, `{head}`, `{branch}`, `{base}`, and
`{url}`, exports the same facts as `SHIPYARD_PR_*`, and runs the hook before the
steward status/label receipt or validation dispatch. It inherits the submitting
session's Whence/cmux/router environment. A configured hook defaults to
required and fails closed; the pushing session is already registered as the
pull request's owner by then, so the relay can still reach it. Explicit recovery through `shipyard ship --pr`
never invokes the hook, because a later recovery agent must not overwrite the
original submitter's provenance.

Run that recovery command only from the exact live PR worktree. Shipyard
compares the current GitHub origin, branch, and full HEAD with the authenticated
PR repository, head branch, and head SHA before it writes queue, ship-state, or
validation state. A detached, stale, fork-origin, or unrelated checkout is
rejected; switch to the exact PR worktree instead of using `--pr` as a retarget
override. A verified intentional head/base change still requires explicit
`--adopt-head`, and known drift is rejected before queue insertion so it cannot
wait behind unrelated work only to fail at worker start. The one automatic
case is a fast-forward: when the recorded head is an ancestor of the current
head on the same base (a follow-up commit, or merging main into the branch),
Shipyard adopts it itself, prints `Adopting fast-forwarded head <old> -> <new>`,
and re-validates from scratch. Never automate `--adopt-head` for anything else.
`--allow-fleet-epoch-drift` is unrelated: it waives the fleet-epoch preflight
and never touches ship-state SHA drift.

When `shipyard pr` or `ship` refuses with fleet-epoch drift, the message names
the manifest entry and the missing or stale receipt
(`planning/fleet/receipts/<host>.json`). Converging the host with
`tools/fleet/apply.sh` belongs to the fleet owner or the orchestrator, and
`--allow-fleet-epoch-drift` is for the fleet owner only. An agent runs the
repo's pre-push gates (`tools/scripts/gates.sh origin/main` where it exists),
opens the PR with `ghapp pr create --base <base>`, and reports the drift.

For an already-created PR, the submitting agent must run
`shipyard runner steward-handoff --repo OWNER/REPO --pr N --head SHA
--workstream-id ID [--context-url URL] --apply`.
That command writes a
successful `shipyard/steward-handoff` status on the expected head, re-reads the
PR, and only then adds `shipyard:managed` and removes `shipyard:unmanaged`.
On macOS, Shipyard requires an absolute cmux socket path without `..`, a
trailing slash or a final `/.`. It resolves trusted ancestor symlinks such as
`/tmp` and `/var`. Each ancestor must be owned by root or the effective user.
Group- or other-writable ancestors must be root-owned and sticky. Symlinks
must belong to root or the effective user. Ownership-ignoring mounts and
extended ACLs are refused. The final socket must belong to the effective user
and cannot be a symlink. A group- or other-writable socket, including a cmux
Nightly socket with mode `0666`, requires a sticky parent.
Shipyard uses one connected socket for PID resolution, native session
binding, and the surface census. It checks the connected peer's effective
user and verifies its running Apple Developer ID signature using the
kernel's peer audit token. The signing requirement accepts the official cmux
and cmux Nightly app identities. Shipyard rechecks the peer and the path
before accepting evidence.

Shipyard persists a stable private machine identity on first use; later host
renames, launcher environments, or machine-tag changes cannot strand replay.
If the original provider session expires, a replacement agent must explicitly
take the same immutable work item with `--transfer-agent-owner` plus explicit
`--agent-provider` and `--agent-session-id`. The transfer cannot change the
head, workstream, context, or disposition and increments the durable ownership
generation; ordinary invocations never adopt another session implicitly.

On a managed PR, the apply-mode steward carries forward an existing receipt
when GitHub confirms that the current head descends from the recorded head on
the same PR branch. It preserves the workstream, repair route, and origin.
If it cannot establish that lineage, `handoff_missing` stays in effect and the
relay pages the owner or lead once for that head. Review and CI still apply
to the current head.

The apply-mode steward inventories all other open PRs as `unmanaged`, adds the
explanatory `shipyard:unmanaged` label, but never enqueues, reruns, cancels, or
signals recovery for them.

A bot's pull request (Dependabot, Renovate) has no agent session to hand it
off. A base can let the steward adopt named bots itself by setting, in the
base branch's `.shipyard/config.toml`:

```toml
[auto_merge]
adopt_bot_authors = ["dependabot"]   # default: none
```

The steward then admits an unlabeled pull request whose GitHub author is that
App (`app/dependabot`; a person's login never matches) only at a head that is
admissible now: the approval context (`review-verdict`) is a required check
bound to an app, no newer approval status disagrees, every required check is
green at that exact head, and the exact-head approval gate returns `Approved`
(an adopted head is never admitted on `NotRequired`, on either the enqueue or
the direct-merge path, so a `review-verdict` job in the head's own workflow is
never enough). It merges (or enqueues) that head through the same live
revalidation as any other. Any other state stays `unmanaged`: no rerun,
recovery signal or wake for a bot's pull request. Holds, `shipyard:no-auto-merge`
and provenance labels still win.

Adoption is keyed on who **opened** the pull request, not on who wrote the
head commit. A person who pushes onto a Dependabot branch leaves it adoptable;
the reviewer's verdict for that exact head is then the only guard, so review
it as the code it is. List only an App that nothing else can author as: never
a shared identity such as `github-actions`, which any workflow with
`pull-requests: write` can open pull requests as.

Adoption writes no handoff record, but it does change the pull request: when
the decision stops being `unmanaged` the steward removes `shipyard:unmanaged`,
and like any head it owns it disarms a native auto-merge request armed on an
adopted head before admitting it. The list is read only from the base ref,
once per pass. The extra check reads are bounded: only a listed bot's pull
request that could still be adopted on its census facts (not a draft, not
conflicting, no opt-out, hold or provenance label) is read, nothing is read
once the pass deadline has passed, and the first rate-limited answer stops the
rest. A list that is not an array of bot logins adopts nothing, and it and any
failed check read are reported in the pass's `errors` and mark it unhealthy.

A managed semantic blocker receives one deduplicated
`shipyard:needs-agent` label plus failed `shipyard/steward-recovery` status;
healthy deterministic progress clears the signal. This lets a cheap recovery
agent handle exceptions without spending model tokens on polling.

`--wake-owner` (with `--apply`) adds one owner wake comment on that
transition. The comment names the actionable reason and the owner: the whence
session, else the last committer with a GitHub login, else team-lead. It is
recorded per repository, PR, exact head and decision state, so a re-run never
posts it twice. The wake escalates once to team-lead after two hours with no
movement. The clock starts at the wake and restarts at a later non-steward
check change or a reply on the thread. The steward's own wake comments and
`shipyard/steward-*` statuses do not count as movement. A new head or a new
decision state starts a fresh record. Escalation runs on later passes, after
the needs-agent signal has already converged.

For phase-1 automated triage, run `shipyard runner recovery-worker` to inspect
and revalidate one durable pending request's target base, exact head, and
complete failed-required-check set or recorded merge state, or add `--apply` to launch its single
bounded worker attempt. `--drain --apply` handles only a bounded initial
snapshot. Apply-mode pre-claim failures preserve the unused attempt but
durably rotate behind untouched pending work, so one unavailable repository
cannot starve the queue. The policy comes exclusively from trusted
machine-global `[merge_steward.recovery_worker]`; Shipyard constructs the exact
fail-closed `codex exec` read-only/ephemeral argv, defaults to
`gpt-5.3-codex-spark`, disables tool surfaces, receives request JSON on stdin,
and runs from scratch with an empty, minimal allow-listed environment.
Alternate runtime modes and global/state path overrides are rejected so the
policy and one-attempt ledger cannot split.
The worker also defers a request, leaving it pending with no attempt spent, when
`max_attempts_per_hour` (default 4) or `max_attempts_per_pr_per_day` (default 2) is
spent (`deferred_attempt_cap`) or another request holds an active claim on the same
pull request (`skipped_active_claim`); a closed, merged, draft, retargeted or moved
pull request is superseded, and a failed live read defers. A missing attempt ledger
resets the caps; a corrupt one defers.
Outputs are strict JSON and remain advisory. Phase 1 rejects repair and
`no_change` verdicts, evidence, paths, and test suggestions; every accepted
result explicitly escalates, with classification used only for routing. A
global lease, overall deadline, and pre/post policy-evidence witnesses prevent
parallel calls and stale authorization. This phase cannot edit, rerun, enqueue,
merge, or release; quota/provider failures become typed terminal failures
rather than blocking unrelated stewardship. Provider authentication and
transport failures are recorded with distinct `provider_auth_failure` or
`provider_transport_failure` classes; they remain fail-closed and are eligible
for one future bounded alternate-provider attempt, but this phase never selects
an alternate provider implicitly.
See [references/merge-steward.md](references/merge-steward.md) for the config,
schema, limits, and exact authority boundary.

The daemon runs a subscriber-independent **read-only shadow observer** over
policy-covered native nonterminal exact PR heads; inert `shadow_imported`
history is never scheduled. Relevant webhooks debounce for two
seconds with a ten-second maximum burst age; overflow is requeued. A missed-
event catch-up samples at most eight exact targets every five minutes in
deterministic round-robin order. The same target has a 30-second webhook
cooldown, no more than four reads run concurrently, and a rolling-hour
240-request ceiling reserves worst-case pagination before target selection.
Worst-case cost is reserved durably before a pass and reconciled to actual cost
afterward; in-flight and recent usage is conservatively restored on restart. A
shared one-minute deadline covers auth preparation and reads so a slow endpoint
cannot starve later triggers.
Multiple ledger records for one
exact `(repo, PR, head)` cost one bounded paginated observation. Provenance is
exhaustive through 1,000 contexts and fails closed beyond that bound; API cost
counts every GraphQL page.
The daemon loads only its trusted machine-global configuration, selects exact-
repository App auth, and bounds token-helper preparation separately; repository
and local overlays cannot replace unattended auth. Non-App command credentials
fail closed, and one repository-scoped App installation token is pinned per
target observation. The token reaches only the
configured validated native privileged `gh` under a cleared child environment;
a preparation failure
does not count as a GitHub request. Baselines and unchanged snapshots stay
silent; a changed snapshot publishes `shadow_observation_transition` to IPC and
the retained supervised daemon stderr log with the
exact-head fence, policy revision, API-request count, elapsed milliseconds, and
`model_calls=0`. This path has no GitHub write, ledger write, outbox wake,
Linear projection, model, activation, or dispatch capability. Fetch failure and
recovery emit once per state change with a stable redacted class; repeated
failures do not spam logs or expose command output.
With trusted stewardship activation, a separate durable detector can escalate
an assigned-capacity `dispatch_wedge`: two stable observations must prove the
exact current merge-queue job is still queued without a runner while a
compatible runner is online and idle. The receipt and final authority reread
bind repository identity, PR/head, merge-group head, run attempt, job, labels,
queue position, and policy. Restart preserves the first-seen deadline and any
pending publication; transient or capacity-less observations schedule one
bounded follow-up instead of being forgotten. Head movement, queue regeneration
or removal, incomplete pagination, label mismatch, busy/offline capacity, and
ambiguous evidence refuse. The resulting actionable wake is diagnosis only:
it never cancels or requeues work, changes selectors or runners, reorders the
GitHub queue, or authorizes a retry. The wake consumer must revalidate live
state before recommending recovery.
Treat `failed_checks` as observation only, never as permission to use
`gh run rerun --failed`. Active rerun planning must first carry exact failed job
IDs, preview the dependency closure, estimate worker-minutes against a
revision-fenced per-repository ceiling, and refuse when closure is unknown or
exceeds the classified failed-job set. Shadow observation must not invent that
graph or cost evidence from check names.
The transactional wake API derives a deterministic wake ID from the
complete work/owner generation and delivery fence; a caller-supplied identity
that does not match that derivation is rejected before commit.
The route must also resolve to a protected, integrity-valid record for the same
exact head and generations. Terminal runtime (cmux or opted-in HerdR), agent
session, and provider routing (explicit Direct, Subrouter, or CLIProxyAPI) are
separate. Missing provenance fails closed without direct-provider or fresh-agent
fallback. Protected session-header material has both a resolvable opaque
reference and a digest. Registered future terminal/provider adapters preserve
the same versioned lifecycle boundary and require an active protected adapter
record with exact generation, revision, and implementation/configuration/
capability digests. Imported records remain inert until both continuation outcomes exist
and a legal typed transition records its audit event transactionally.

The preferred unattended credential has Commit statuses and Issues read/write.
A local read-oriented GitHub App that receives the exact integration-permission
403 falls back, with a visible warning, to ambient `gh` for these low-volume
steward status/label writes only; normal observation remains on configured auth.

Read [references/merge-steward.md](references/merge-steward.md) before operating
the steward, changing its policy, or recovering a pending cancellation.
Runner admission's `admission authority changed during active-run inspection`
is usually unrelated repository activity (a push or merge-group run elsewhere)
landing mid-inspection; the plan is remade from fresh reads up to three times
before it is reported. See "Runner admission" in that reference before touching
the fence.

### Pulp disposable Linux health lease

Each tick also reports the lane's `github_variable` as `selector_state`, and
sets `selector_alarm` (an `ALARM:` line in text) when that selector can only
be served by a self-hosted runner (any label that is not a GitHub image such as
`ubuntu-*`, `windows-*` or `macos-*`) while the tick clears, is unreadable while it clears, or is not JSON.
That is the only protection for a selector read directly in `runs-on`, which
no lease can gate. See docs/fleet-lease.md, "The selector alarm". Pulp's fleet Linux lint lane
(docs/pulp-fleet-lint-linux-lane.md) is report-only: `ci profile apply` can
never write its selector, and its disposable `pulp-lint-ephemeral-*` runners
draw missing-label notes from `runner audit`, never drift.
Use `shipyard runner local-linux-lease --repo Generous-Corp/pulp` to inspect the
checked-in `normal-local-fast` Linux lane and decide whether its disposable Mac
Pro pool may serve new unprivileged jobs. Dry-run is the default. `--apply`
renews `PULP_LOCAL_LINUX_LEASE_UNTIL` only when the exact profile-derived labels
have enough unreserved online idle runners in the exact controller-owned
`pulp-ci-ephemeral-` name namespace after matching queued jobs reserve their
slots. It reads `main`'s live merge-queue rule and
requires idle capacity for the full declared `max_entries_to_build` admission
burst; otherwise it deletes the variable. With Pulp's five-entry queue and
two-runner fleet, automatic routing intentionally remains disarmed.
`--apply --watch --interval-secs 60` is the durable controller form.
The profile TTL must be 60–900 seconds, so a dead controller expires safely.
The default accepted namespace is exactly `merge_group`, and the first target
must include `pulp-auto-linux-x64`.

An independently provisioned PR-safe pool is selected explicitly with
`--context pr --lane linux`. It must use the complete tuple
`PULP_PR_SAFE_LINUX_LEASE_UNTIL`, `pull_request`,
`pulp-pr-safe-ephemeral-`, and target label `pulp-pr-safe-linux-x64`.
The trusted and PR-safe capability labels are mutually exclusive in a target;
mixed tuples or selectors fail closed. The live inventory must also show that
every selector-eligible registration uses the approved prefix and lacks the
opposite capability. The PR-safe admission burst is a
reviewed capacity budget because GitHub exposes no repository-wide PR
materialization cap, so this lane must remain advisory and cannot promise
hosted fallback after assignment.

This is a routing lease, not merge or runner mutation authority. It never
changes the selector variable, dispatches or cancels a workflow, or touches the
protected queue. Never use the generic lease for `pull_request_target`, Vellum
trusted, WebCLAP/deploy, signing, release, or other secret-bearing work. See
[`docs/pulp-local-linux-lease.md`](../../docs/pulp-local-linux-lease.md).
Each fleet observation has one 20-second total budget across credential
resolution and all GitHub pages. A slow read must emit a fail-closed
`fleet_unreadable` decision instead of leaving the invoking controller silent;
applied lease mutation has a separate 10-second total budget.

### Reroute watcher (cloud→local drain)

```bash
shipyard runner reroute-watch --repo danielraffel/Shipyard            # observe
shipyard runner reroute-watch --apply --interval 30 --flap-window 300 # act
```

Ports Pulp's `macos_reroute_watcher.py` (task #22), generalized to multi-host
VM-slot accounting. Each tick: read free slots (`runner capacity`), list the
repo's cloud-queued macOS jobs (`gh` runs+jobs, cloud markers `macos-15` /
`nscloud-` / `namespace-profile-`), and — when `free > 0` and a job is still
waiting on cloud — drain **one** PR back to local. Safety properties (pure logic
in `src/reroute.rs`): **slot-safe/fail-closed** (unreadable hosts count as 0
free, so an all-unreadable fleet does nothing), **flap-guard** (skip a PR
rerouted within `--flap-window`), **one reroute per tick** (natural pacing), and
**deterministic** oldest-run-first choice. **Observe by default** — without
`--apply` it logs each decision, per-host capacity, and the candidate list but
acts on nothing. `--apply` shells `shipyard
cloud retarget … --provider local --apply`, which works for PRs Shipyard is
shipping (ship-state-backed). `cloud retarget` has no `--repo` flag — it
resolves the repo from the current checkout — so run `reroute-watch --apply`
inside the target repo's checkout (its `--repo` only scopes which queued runs
are listed, not where the reroute acts). To prevent retargeting the wrong repo,
`--apply` **fails fast** unless the monitored `--repo` matches the repo
`cloud retarget` will dispatch to — the `[cloud].repository` override if set,
otherwise the checkout (so a configured cross-repo controller setup is allowed);
observe mode may monitor any repo. **Follow-up (Part C.2):** rerouting a PR with no
ship-state, and spinning an ephemeral JIT VM runner on a free-slot host (drive
Pulp's `tart-run-job.sh` equivalent) — until then a persistent host-class runner
handles pickup. Full design: `planning/2026-06-01-multi-mac-controller.md`.

### Gotchas

- These four subcommands are newer than the watchdog set; an older installed
  binary will not have them. Verify with `shipyard runner register --help`.
- `register` does **not** provision the host toolchain (Xcode, Homebrew deps,
  Skia, ccache sizing). Run the repo's own host bootstrap first; this command
  assumes a buildable host and only wires up runners + caches.
- A fresh python.org Python with no CA certs breaks asset downloads in repo
  bootstraps (`SSL: CERTIFICATE_VERIFY_FAILED`) — run the bundled
  `Install Certificates.command`.

### Routing Shipyard CI to a registered Mac (the `local` provider)

Registering a runner only stands up the machine; it does not move any job
onto it. Shipyard's own workflows pick a runner via `scripts/ci_matrix.py`,
which now understands a `local` provider in addition to `github-hosted` and
`namespace`. Set repo variable `DEFAULT_RUNNER_PROVIDER=local` (or dispatch
with `-f runner_provider=local`) and the **macOS ARM64** leg resolves to the
label set `["self-hosted","local-mac"]`; Linux/Windows have no local box and
fall back to GitHub-hosted. On these Macs a pull request's test, and the test of
the push that merges the version pull request, waits for a Release that needs
one (the job "Yield to Release"; limits in the `ci` skill). So to send Shipyard's macOS **release** build to
the Mac Studio, register a Studio runner that carries those labels —

```bash
shipyard runner tag --set studio
shipyard runner register --repo danielraffel/Shipyard --count 1 \
  --labels self-hosted,macos,arm64,local-mac \
  --ci-root /Volumes/Workshop/ci/shipyard
```

— then flip `DEFAULT_RUNNER_PROVIDER=local`. The signing identity already
lives in the Studio keychain, so the signed/notarized dmg build skips
GitHub's hosted-macOS queue. Full provider semantics:
`skills/ci/SKILL.md` → "Runner Provider Defaults" → "The `local` provider".

When the release workflow imports an ephemeral signing identity, preserve the
runner owner's exact user keychain default and search-list order by never
mutating either: pass the ephemeral keychain explicitly to `codesign`.
The keychain snapshot helper resolves the runner account's home from its
login identity rather than trusting a stale launchd `HOME`; keep that explicit
binding when changing the signing path. A dedicated service account with no
user-domain keychain records an explicit empty baseline and signs only through
the isolated signing home and explicit ephemeral keychain. If setup fails
before creating the ephemeral keychain, cleanup reports the setup failure
without inventing a second deletion failure, while any recorded creation is
deleted fail-closed.
Cleanup must run under `always()`, verify both settings stayed unchanged, and
delete the ephemeral keychain even when signing setup fails.
Because `codesign --keychain` does not bypass its search-list eligibility
requirement, the workflow gives signing an isolated temporary `HOME` whose
search list contains only the ephemeral keychain.

Local M5 releases use a separate fail-closed contract. Run
`./scripts/release-macos-local.sh --check-auth`; it auto-discovers the standard
file-backed P12 and App Store Connect P8 environment under
`~/.config/pulp/secrets`, creates a disposable signing keychain, installs the
full `apple-tool:,apple:,codesign:` partition list, temporarily makes it first
in the user search list, and performs a real timestamped hardened-runtime
signing probe. A full local release repeats that probe and uses P8 API-key
notarization. Do not use a persistent or login keychain when this preparation
fails, do not continue after a failed probe, and never ask for a password.
Restore the exact search-list snapshot before deleting the disposable
keychain; preserve it and fail if restoration cannot be proven.

The v0.127.0+ installer manages `shipyard` and
`shipyard-workstream-provider` as one version-matched pair. A partial install
must be reported without an implicit plugin upgrade, and rollback to an older
tag must remove the provider introduced by the newer release.
The pair is valid only when both launch from the same install directory and
report the exact same parsed semantic version. Installer replacement and
pre-provider rollback are transactions: preserve and restore both old binaries
and the alias on any move, remove, or post-move smoke failure.
If automatic restoration itself fails, never delete its backup. Preserve the
pair/alias backups and `.shipyard-install-recovery.*` journal, print their exact
source and destination paths, and fail for manual recovery.

### CI routing profiles

Use `shipyard ci profile show <name>` and
`shipyard ci profile plan <name> --repo owner/repo` to inspect repo-owned CI
routing profiles without requiring Tart or any provider-specific CLI. The
planner reads `.tartci/<name>.toml`, `.shipyard/ci-profiles/<name>.toml`, or
`ci-profiles/<name>.toml`, then prints the ordered target chain and the GitHub
variables that would route each lane. It is intentionally read-only; live
capacity resolution and variable writes happen outside this command.

When one routing PR needs an admission hold, first remove any existing queue
entry or native auto-merge request and confirm that removal, then add the
configured opt-out label. The label prevents the steward from re-admitting the
PR but does not disarm admission that was already active. Do not serialize
unrelated PRs with a repository-wide hold for this case.

## Supervised Subprocess Marker (issue #266)

Every `git` / `gh` child process spawned by the supervised
`pr` / `ship` / `auto-merge` / `overflow` / `wait` flows is launched
with `SHIPYARD_PR_RUNNING=1` in its environment. Downstream tooling
(notably Pulp's pre-push hook in `danielraffel/pulp#1406`) uses this
to distinguish a Shipyard-orchestrated push from a raw `git push`.

When adding a new subprocess spawn site inside one of those flows,
route through the helpers in `src/supervised.rs`:

- `crate::supervised::gh_supervised(gh_command)` instead of
  `Command::new("gh")` (mirrors the existing `gh(gh_command)`
  helper in `src/pr.rs`).
- `crate::supervised::git_supervised()` instead of
  `Command::new("git")`.
- `crate::supervised::git_push_supervised()` for a supervised push. It adds
  OpenSSH server-alive probes when `GIT_SSH_COMMAND` is unset, preventing a
  long pre-push gate from losing an otherwise idle GitHub SSH connection while
  preserving caller-supplied SSH identity/proxy commands.
- `crate::supervised::supervised(cmd)` when wrapping an
  injection-style `git_command.map_or_else(..., Command::new)`
  pattern (see `src/branch.rs` for the precedent).

Diagnostic subcommands (`doctor`, `pin`, `runner`, `cleanup`,
`cloud`, `governance`, `release_bot`, `reconcile`) deliberately
skip the marker — they are not "supervised pushes" per the
audit-log use case. If you add a brand new orchestrated flow,
extend the scope deliberately rather than blanket-supervising
everything.

### Log retention operations

The bounded cause archive has an explicit `shipyard cause prune` path. It is
dry-run by default and refuses to mutate an archive until an operator has
enrolled that mutable operational copy with `--initialize`; frozen or
unavailable archives remain readable and are never guessed at. On macOS,
`scripts/install_cleanup.sh` can install the per-user launchd schedule for the
existing dry-run/apply cleanup passes. Review the rendered plan before using
`--install`; each run writes a bounded receipt and a failed pass remains
visible to `shipyard doctor` until a later pass succeeds. This schedule never
changes queue or GitHub state.

Metrics cleanup uses the existing `SHIPYARD_METRICS_RETENTION_DAYS` policy
(default 90; nonpositive disables pruning, not collection). It also expires
queue shadow observations and terminal timing, preserving timing referenced by
retained shadow rows and malformed timestamps. It never prunes merge receipts
or operational queue/recovery state. Run `shipyard cleanup --apply` to apply;
this is not automatic scheduling or a hard database-size cap.

Run `shipyard cleanup` first: dry-run is the default and reports each planned
`compress`/`delete`, every protected active/failure/audit directory, and the
high/low byte-watermark projection. Apply with `shipyard cleanup --apply` only
after reviewing that receipt. Use `shipyard cleanup --pin <job-id>` to create
the indefinite `.shipyard-retain` incident/audit pin under the cleanup lock;
do not raw-`touch` it while cleanup may run. Failure and unclassified legacy
evidence is never pressure-deleted. Current Phase 1 rotation is lossless at
writer reopen boundaries; do not use external `copytruncate` against active
Shipyard writers. Full continuously-active writer rotation remains Phase 2.

Metrics retention is bounded as well: raw runs and expired fleet-capacity
samples are deleted in small SQLite transactions, and a metrics-store failure
fails `cleanup` closed so scheduled receipts cannot report a false success.

## GraphQL And GitHub App Fallback Behaviour

Raw queue removal is not a queue-steward operation. Install
`scripts/ghapp_queue_removal_guard.py` at the App-authenticated `ghapp`
chokepoint and run it against the wrapper argv before invoking the real `gh`.
It refuses `pr merge --disable-auto`, `dequeuePullRequest`, and
`disablePullRequestAutoMerge` unless the call comes from Shipyard's
machine-authorized, exact-head, write-ahead-audited mutation path, and it
honours Shipyard's internal marker only with the one-shot nonce Shipyard
issues for that exact call (a 0600 record named by the nonce's hash, consumed
once; `docs/ghapp-guards.md`, Environment switches), so an exported marker is
judged in full. A deliberate manual authority action uses the operator
override in `docs/ghapp-guards.md`, which must state a reason: a rebase or a
reorder is always refused (a queued PR does not need a rebase; the queue merges
it on top of current main), and a defect fix is allowed and recorded. Long-running or pending advisory/self-hosted checks are never queue
removal authority.

The opposite mistake is guarded too. `scripts/ghapp_queue_arm_guard.py`
(installed as `queue-arm-guard`, run after the removal guard) intercepts
`pr merge --auto`, a plain `pr merge` whose base has a merge queue, and GraphQL
`enablePullRequestAutoMerge` / `enqueuePullRequest` (inline, `query=@file`,
`--input file`; a stdin body is refused as ambiguous). It reads the PR's live
`isInMergeQueue` / `mergeQueueEntry` / `autoMergeRequest` / timeline and refuses
a PR that is already queued (REST `auto_merge` is `null` for every queued PR:
GitHub consumes it on enqueue), already armed, merged/closed, unreadable
(including a truncated timeline window that shows no removal and no new head),
or removed from the queue with no new head since. "New head" is decided by SHA
(`headRefOid` against the removed head, the second parent of the removal's
`beforeCommit` merge-group commit), never by commit date or timeline position:
GitHub sorts a fix committed before an ejection but pushed after it *before* the
removal. Only a removal that names no head (`merge_conflict`) falls back to
server-timestamped push time: a later `HeadRefForcePushedEvent` for the current
head after the removal, none before it, in a complete timeline window
(`hasPreviousPage: false`), or, for a normal push, a repository activity row
(`repos/{o}/{r}/activity?ref=refs/heads/<head_ref>`, one page per PR and head)
whose `after` is the head and whose `timestamp` is strictly later than the
removal, on a page that reaches back past it with no earlier row naming the
head (`activity_push_after_removal`). `PullRequestCommit` timeline order is
author-controlled, and check-suite creation is not push evidence because it
can lag the push. Without that signal (including a fork head or an unreadable
activity page), it refuses. A same-head
removal for `failed_checks`/`merge_conflict` is the ALLGREEN cascade (push a
fix first); any other reason except `invalid_merge_commit` is refused with
"confirm with whoever dequeued it". Shipyard's own enqueue is recognised

A same-head `failed_checks` refusal can be lifted, but only by the repository,
never by inference. If the repo declares `[queue.attribution] command = [...]`
(argv list; a shell string is rejected) in `.shipyard/config.toml`, the guard
resolves the ejecting `merge_group` run (searched by creation time around the
removal, `created=<removal-6h>..<removal+5m>`, at most 3 pages of 100 -- never
"the newest N failed runs", which on a busy queue stopped reaching the ejector
after about an hour), collects its failing jobs and steps,
and runs that command with `--repo/--pr/--run-id`. Certifying requires exit 0, a
JSON object, a `run_id` equal to the run the guard resolved, `implicates_head`
exactly `false`, and `verdict` of `infrastructure` or `other_pull_request` with
an `implicated_pr` other than this PR. With nothing declared the guard makes zero
extra API reads, which is why installing it on a fleet host changes nothing for
repos that have not opted in.

**The gotcha that shaped this: "the batch failure was not a test failure" is NOT
evidence that the head is innocent, and an attributor that only reports that
cannot certify.** A compile error is the most common way a head breaks a batch
and produces no ctest/JUnit block at all, so reading absent test-failure evidence
as innocence allows re-enqueuing a head that cannot pass. `pulp#8811`'s ejecting
batch (run 36093055057) failed `macos` at `Install ccache (macOS)` and
`Linux (x64)` at `Build`; Pulp's attributor said "no ctest failure block", which
is true and says nothing about attribution. A `(job, failing step)` signature is
not a fingerprint either: the neighbouring batch for `#8807` failed the same job
at the same step for an unrelated-to-either-PR cause already on the base. Only a
verdict that positively names infrastructure or another PR counts, and
`merge_conflict` is never attributable because a conflict is a property of the
head against its base.

**The attributor runs on the wrapper's trusted PATH, which has no `ghapp`.**
`ghapp` starts guards with `PATH=/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:…`
and the guard's subprocess inherits it, so an attributor that shells out to
`ghapp` (in `~/.local/bin`) dies with `FileNotFoundError` and exits 1. From the
guard that reads only as "the attributor exited 1, so it did not rule": a correct
flake verdict is silently discarded. Read the API through `$GHAPP_REAL_GH` with
the exported `GH_TOKEN`/`GH_REPO`, and reproduce under
`env -i HOME=$HOME PATH=<trusted path>`, never in an interactive shell. The
refusal quotes the attributor's stderr tail.

**An INTERRUPTION ejection is re-armed at the same head, unattended.** A
required job cancelled with no runner after 10+ minutes queued (starved; the
`ejection_cause()` label in `gate_cost/proxy.rs`), or a failing step whose
`##[error]` line is `Upload progress stalled` after the test step passed, is an
interruption: `src/environment_requeue.rs` allows a same-head re-enqueue on the
head's first two ejections and leaves it out of the head-approval ejection cap,
and the steward's `--arm-unqueued` backstop re-arms it with `expectedHeadOid`
(outcome `rearmed_same_head`), but only for a head somebody armed after it arrived (`merge_carrier::head_arm_time`). Under the same opt-in as below. Do not dequeue,
rebase or push a no-op commit for these; read `shipyard landing --pr <n>`.

**A head ejected once for a failure that is not its own is re-enqueued by the
steward, unattended.** Under the same opt-in, when no signature explains a
same-head `failed_checks` ejection, `src/environment_requeue.rs` attributes each
failing required check on the merge-group commit: a `timed_out` /
`startup_failure` / `stale` conclusion or a lost-runner annotation (infra), the
same check failing on the base tip, or the same check having passed on the head
clears it; passing on the base tip but not on the head is head-caused, and an
unreadable or unplaceable check is unknown. All cleared on the head's **first**
ejection gives `class: not_head_caused`, and the steward's own enqueue (after
the live approval gate, so a HOLD still blocks) re-enqueues that exact head
once. Anything else, or a second ejection, stays
`blocked_on=ejected_same_head:<cause>` with the reason (failing job, whether the
retry is spent) in `blocked_detail`: that is the repair lane's cue. `cancelled`
alone is not infra; a cancelled check is placed by comparison.

**On a merge-queue base the steward's retry discipline narrows that retry**
(`[auto_merge] infra_only_same_head_retry`, default on with a merge queue): only
infra clears a check (a runner conclusion or `cancelled`, a lost-runner
annotation, a network/interruption signature, or a step-timeout / HTTP 5xx /
rate-limit / CMake failed-download diagnostic with an exact 500, 502, 503 or
504 status in the same diagnostic / runner-shutdown line at the failing step,
`INFRA_STEP_SIGNATURES`; the widened readings and `cancelled` also need the same
check passed on the head; an upload that found no file after an earlier failed
step does not count); "passed on the head" alone and "fails on the base"
no longer do (except a listed `[auto_merge] known_flaky_tests` name, when the
ctest FAILED block names only listed tests and the check passed on the head),
and `invalid_merge_commit` is never re-enqueued on the same head. Refusals
read `ejected_same_head:<cause>:needs_new_head`: push a fix, or for
`invalid_merge_commit`/`merge_conflict` merge the base once and push once. The
same `[auto_merge]` table holds `generated_paths` (globs) and
`generated_path_batch_guard`. If a head and queued entry `#<n>` change the same
generated path, the head waits as `generated_path_batch:#<n>` (no error, nothing to do).
After `#<n>` leaves the queue, the steward can recheck admission. Other guards
still apply. With `[auto_merge] red_check_outranks_pending`, a red required check
reports `blocked_on=required_failed` while others still run (admission and
recovery still wait for a settled head).
`[auto_merge] must_not_be_red` (check names, default none): an approved head on
which a named check that is not required is red is not enqueued. It reads
`must_not_be_red:<checks>` for the repair lane, with the job's link in
`next_action`; fix it, or rerun it, since a pass clears it. An unfinished one
reads `must_not_be_red_running:<checks>` for at most
`must_not_be_red_wait_minutes` (default 30) per run. Once all unfinished named
checks reach the limit, the steward can recheck admission. Other guards still apply.
If the steward enqueues the head despite those unfinished checks, it reports
`unfinished_not_waited_for:<checks>`. A failure stands until a rerun has
passed, however long the rerun is pending. An absent check has no effect.
The pass's JSON report shows the setting it read as `repos[].must_not_be_red`.
See `docs/automated-draining.md` "Ejection guards". The `ghapp`
Python guard does not mirror this class, so do not expect a manual `ghapp` arm
of such a head to pass.

**A solo branch merges alone during a release window.** The steward host's
`[merge_steward.solo_entry."<owner/name>"]` (`branches`, `version_file`,
optional `tag_prefix` and `window_minutes`, default 120) names head branches
whose pull request must merge alone while the base's version is unreleased
(untagged, or its GitHub release missing or a draft). A hold engages when such
a pull request (opened by the fleet App, from this repository) is ready, and
continues until it merges or closes, for at most `window_minutes` from the
engage (longer only while its entry is in the merge queue) and 3 attempts per
version, which go to the first 3 reconciles after a bump. Only the tick
enqueues it: `steward-admit-ready` reports `solo_entry_candidate`. During it every other row reports `held_solo_entry:#<n>`
(`held_for_solo_attempt:#<n>` while the solo pull request is being rebuilt or
reviewed), the backstop arms nothing and the steward disables auto-merge
requests it armed itself. The solo pull request is enqueued only into an empty
queue with a head that contains the base tip; otherwise it waits as
`solo_entry_waiting:<k>_ahead` or `solo_entry_waiting:behind_base` (its owner
rebuilds it; do not push to it). When an entry lands ahead of it the steward
removes only its own entry (`dequeued_solo_entry:<k>_ahead`); an entry behind
it is reported as `solo_entry_shared_batch_risk` and never touched. Nothing to
do for a held row. Once the solo pull request merges or the hold otherwise
ends, the steward can recheck admission. Other guards still apply. If the
queue ejects the solo entry, the hold ends on the next pass. The `solo_entry`
line reports `HOLD RELEASED` or `RELEASE WINDOW EXPIRED`. The named fix for a
confirmed red base is not held. See `docs/automated-draining.md` "Solo entry".

**A flake that ejected several approved pull requests is re-enqueued once.**
When the same failing test signature (each failing required check with the
ctest tests it named, read by the same-head retry classifier) ejects heads of
two or more different pull requests from different merge groups within
`[auto_merge] flake_window_hours` (24), the ejection is `flake:<signature>`.
Under `[auto_merge] flake_requeue = "apply"` (default `shadow`, or `apply` when
`[auto_merge.dwell] act = "apply"`) each such head is re-enqueued once,
unchanged, through the steward's normal enqueue path (live exact-head approval
first; the flake class never approves). It refuses a `defect-fix`-removed head
(`defect_fix_removed`), a base confirmed red on a signature check (`base_red`),
a base this pass did not read green (`base_unknown`: the base tip's newest
completed run of each signature check must be a `success`), a signature whose
re-enqueued head was ejected again (`signature_tripped`; a sweep before
admissions reads each re-enqueued head's timeline, `breaker_unread` while it
cannot), a
signature past `flake_max_requeues` (3) in the window (`signature_capped`), and
a second re-enqueue of the same head. The receipt is saved `pending` before the
enqueue and `done` after GitHub accepts it; a deferred one is retried once a
tick later. The repository report's `flake_requeue` section carries
`decisions` and one `flake_root_cause` record per signature, and under apply
one issue per signature (marker on the last line, updated by comment, closed
issues left alone, test names sanitised). Do not push a no-op head for such a
row; fix or list the flaky test. See `docs/automated-draining.md` "Flakes".
The classifier reads coloured job logs (it asks `gh` for escape sequences).
Only `ghapp` neutralises them; with native `gh` the raw bytes reach the
parser, which rejects any test name containing a control character. It also
reads a ctest block whose `Errors while running CTest` line lands before or
between entries, so GPU-log ejections now get a signature
where they used to be refused unread.

**The failure breaker counts repeated ejections, in shadow only.** Every
same-head ejection the steward reads is counted under its failure signature
(the tests or printed environment signature of each failing required check),
once per failure: the same merge group, or stacked groups whose member pull
requests overlap within an hour, count once. A signature's breaker opens at 3
ejections in 24 hours, 5 in 7 days, or 3 pull requests in 7 days, and lives in
the flake class's `tripped` map under a `repo|ejection|digest` key. When the
steward is about to re-enqueue a head whose breaker is open it reports
`would_block` (`would_block_unread` when the ejection could not be counted) in
the report's `flake_requeue.breaker` section and blocks nothing. An open
breaker closes itself (`cleared`) once its rule stops holding. It follows
`[auto_merge] flake_requeue`: `off` is the kill switch, counting nothing and
leaving the section out of the report. An ejection with no readable evidence is
reported `uncounted`, never dropped silently.

**A queue-head job GitHub never gives a runner is reported, never cancelled.**
On a merge-queue base the steward reports the queue head's merge-group job
that sits `queued` with no runner for `[auto_merge] mq_stall_minutes` (20)
while a job created at least 5 minutes after it, with the same or more labels,
started on a runner (`mq_stall=#<pr>:run:<id>:job:<id>:<age>m`). A batch
sibling taking the one free runner is a short label, not a stall. With
`pr_stall_recover = "shadow"` it also reports approved pull request heads'
required jobs (`pr_stall=`). `shadow` on either knob adds
`stall_act=would_cancel:...`; `apply` reads as `shadow` with a
`config_error`. Every job listing is validated (unique ids, the count matches
`total_count`, each job names its run, closed status and conclusion sets, no
future or reversed times) and an invalid one is `stall_error=unread`, a
repository error. A cancel ejects the head and rebuilds every group behind
it, so the recovery that acts is a follow-up built from at least 48 hours of
shadow data. Treat a `would_cancel` as evidence for the operator, not a
reason to cancel by hand. See `docs/automated-draining.md` "Jobs GitHub
never gives a runner".

**A row marked `red_everywhere` is a base-level failure only when the base is red on that check.**
When one required check fails the same test on three or more open pull requests,
the steward reports the episode in the repository's `red_everywhere` section and
marks each member row (`red_everywhere: {check, test, prs, base, repair_skip}`).
`base` is the base tip's newest verdict on that check. When it is `red` or
`unknown`, the row's `next_action` reads "Failing on N PRs with the same test ...
do not repair this PR, wait for the base fix or merge main once main is green":
wait for the fix on the base, then merge the base once and push once. When it is
`green`, the `next_action` reads "Repair this PR: ..." and names the failing test:
main passes that check, so the failure is this pull request's own and `repair_skip`
is false. `[auto_merge]
red_everywhere` is `shadow` by default; under `enforce` an unchanged member head
is not enqueued (`held_red_everywhere:<check>`) and `repair_skip` is true. See
`docs/automated-draining.md` "Red everywhere".

**Each applying steward pass retires dead recovery requests and reports the store's fill.**
Pending, unattempted recovery requests whose pull request merged, closed or moved to
a new head are superseded (so is any older than 7 days); the next pass republishes a
request that is still needed. The repository report carries `recovery_store:
{active, limit, retired_dead, retired_aged, unreadable}` and `summary.log` shows
`recovery_store=<active>/<limit>`, with `!FULL` when the store cannot accept a request
(`ERROR` when the prune failed, `off` when recovery publication is disabled). See
`docs/automated-draining.md`.

**One same-head re-enqueue after an ENVIRONMENT ejection needs no new push**
when the repo sets `[queue.environment_requeue] enabled = true`: every failing
required check on the removal's merge-group commit must be an Actions job whose
every failing step printed a network signature (`Could not resolve host`,
`ENOTFOUND`, `ECONNRESET`, `Tunnel connection failed`, `curl: (6)`/`(56)`, ...)
within 60 output lines of its first `##[error]`, and it must be the head's first
`failed_checks`/`merge_conflict` ejection. Read `shipyard landing --pr <n>`'s
`ENVIRONMENT RE-ENQUEUE` block before pushing a no-op commit: when it says
`ALLOWED`, run `shipyard ship --pr <n>` on the same head. Two gotchas the reader
handles and a hand-rolled grep will not: a `run:` step's script is echoed into
the log inside `##[group]Run ... ##[endgroup]` and can itself quote the
signature (Pulp's pip step comment quotes the relay 403, which put a signature
in `#8933`'s test-failure log), and the first `##[error]` in a log can belong to
a later `if: always()` step rather than the failing one. A second ejection of
the same head is always refused: the retry is spent.

**"Un-implicated by the ejecting batch" is weaker than "will pass next time".**
In the same incident `#8811`'s head was broken anyway, by the same defect class
in its own file (a grouped member spec whose only case compiles on macOS, so
Linux and Windows discovery matched nothing). The build aborted on the base's
failure before reaching it, so that defect appears nowhere in the ejecting run
and the PR needed a real fix three hours later. When judging a batch failure,
ask whether the build even got to the parts the diff touches before concluding
the head is clean.
without re-judging. When the guard refuses, follow its stated path; the
operator override is documented for humans in `docs/ghapp-guards.md`, not for
agents. `shipyard landing --pr <n>` prints the same classification with the
source field of every fact. Actor identity is never consulted: every queue
mutation is attributed to the same App actor.

Shipyard arms native auto-merge itself, and is judged by that guard. `ship`
arms `enablePullRequestAutoMerge` (merge method **MERGE**, never squash: a
squash subject folds the `chore: bump versions` marker commit in and trips
release automation) from `resolve_pr_context`, the one chokepoint every route
into `ship` passes through — so `shipyard pr`, a bare `ship`, and
`ship --pr <n>` all arm, and no later route can quietly skip it. The arm names
the head it judged (`expectedHeadOid`). `--no-arm`
opts out of every landing that invocation would make: no arm, no steward
handoff (`shipyard pr --no-arm` writes none), and no post-validation merge
phase, in the foreground or daemon-owned (`ShipExecutionRequest.leave_unarmed`,
persisted in the queue envelope). `shipyard pr` also prints a read-only
"what happens next" block (`crate::pr_next_steps`, `next_steps` in `--json`)
derived from the base's live merge settings through `StewardPolicy`: native
queue, app-bound-approval exact-head merge, no automatic admission, or unknown
when the settings cannot be read. An explicit `--arm` on a steward-managed base
prints a warning; the default arming behaviour is unchanged. Every arm, enqueue or merge Shipyard does
make first runs the bundled `queue-arm-guard` with
`SHIPYARD_QUEUE_ARM_REVIEW_ONLY=1` (`crate::queue_arm_gate`, called from the
`GitHubActions` transports and `auto_merge`'s arm and merge commands), so the
guard's review rule, not only the `head_approval` twin, decides, and each
attempt is a line in `queue-arms.jsonl` in the state directory. That guard run
and every marked mutation carry a fresh one-shot nonce, and a Shipyard process
that inherits the marker, the review-only switch, a nonce variable or a
`GHAPP_ALLOW_*` override re-executes itself without them, so nothing it
spawns carries them. A repository whose base sets `[auto_merge]
arm_requires_head_approval = true` (the default for pulp, vellum, fleet-handbook, tartci,
Shipyard, cmux-capacity-watchdog, fleet-ssh and spectr when their base is silent, on every host unless it has a
`review-before-arm.opt-out` file, written with a reason by
`guards install --opt-out-review-before-arm "<reason>"` and logged to
`switches.jsonl`, and only that written record counts; `guards status` shows
a host that is off and fails on anything else at the path) arms
and classic-merges only an approved head on every path (`ship`, the validated
arm, the classic merge, the steward backstop), with no override: `--arm` only
asks for an arm the verdict allows. An approval comment stamped (by `ghapp`) with the arming agent id
(`SHIPYARD_AGENT_ID`) is `SelfApproved`: an agent cannot approve its own
landing; a shared session alone never refuses, and unstamped verdicts count
as before. `shipyard who --contact N` names and probes the cmux address of the session
that owns PR N (`shipyard owner register|release`; `shipyard relay` delivers
PR events to it, docs/owner-relay.md; `relay::derive_events` never emits a red `required_check` while the PR is `in_queue`, and an ejection at the same head names the red instead). `shipyard who --pr N` names the host and session (and agent, when
recorded) behind each
queue and merge event from the guards' ledgers on every host (each at
`$SHIPYARD_QUEUE_ARMS_LOG` / `$GHAPP_QUEUE_REMOVAL_LOG` when set, as the
guards write them; a host whose answer lacks the end marker counts as
unreachable). `shipyard
review-verdict --pr N [--head SHA] --json` gives the same decision with the
host taken out (`read_policy_repository_side`: review on for the default
repositories whatever a host's opt-out says, the rebase carry on unless
`--no-rebase-carry`, and signers only from the base's `[auto_merge]
reviewer_signers`, never a host, refusing every App APPROVE where a
review-required repository lists none); exit 0 allowed, 1 refused, 2
unreadable, and a caller treats 2 as refused. The review-verdict status pins the rebase carry on for
the same reason. When the protected base enables `reviewer_claim_receipt` and
`reviewer_claim_app`, acquire a claim with `shipyard reviewer-claim acquire`
before the verdict; acquire takes the receipt App from that base policy and
refuses an absent, partial or shared-App policy (GitHub Actions id 15368)
before claiming. The managed `reviewer-claim-guard` validates the exact
head, reviewer, epoch and deadline immediately before the ghapp write. The
fence is effectively per host and per reviewer name (`validate` compares the
local ship-state's epoch with itself, the client guard keys on
`SHIPYARD_AGENT_ID`, and a fresh ship-state resets the epoch to 0).
`shipyard reviewer-claim revoke` is intentionally unavailable until
authenticated App receipt invalidation is exposed; claims expire or are
superseded by exact-head adoption fencing in the meantime. A merge-only update carries the approval only when every file the PR
changes keeps its approved blob and mode (the compare API lists no mode, so
both twins read the files' directory trees), the base changed none of them
(a rename counts under both names, so a base edit to a file the PR renames
from refuses, and a rename must keep its approved source),
and no binary changed (binary by the blob's NUL bytes, not by GitHub omitting
a large text file's patch; the guard reads just the first 8000 bytes in a
public repository and the whole blob in a private one, #831); with the host switch off, the guard reads nothing for
this rule, while Shipyard's own paths still honour a repository's explicit
`arm_requires_head_approval = true`. A rebase carries in `queue-arm-guard`
and in Shipyard's own arm paths (`head_approval::rebase_carry`, the Rust
twin), only on a host with a `rebase-carry` guards file (or
`SHIPYARD_REBASE_CARRY=1`), and only when the diff's `git patch-id --stable`,
the file set, a base that touched (changed, renamed or deleted) none of the
PR's files with every file keeping its approved blob and mode, and the
absence of a skipped, neutral or receipt-reused required check all agree;
each carry is a line in `carries.jsonl` (Shipyard's own carries say
`"by": "shipyard"`).
Shipyard's own merge-only carry (`head_approval`, with the mirror in
`src/head_approval/mirror.rs`) also refuses unless every merged parent on the
chain, and every merge base of the approved head and the newest merged parent,
lies on the base branch's first-parent history. That history is read from the
base branch's tip, fetched into the blob-less carry mirror on every check,
never from a merged parent the head's author chose. A check that cannot run
(fetch error, timeout, an untrusted mirror, an unknown mirror directory, or
`off` in `SHIPYARD_CARRY_MIRROR_DIR` / `SHIPYARD_CARRY_MIRROR_REMOTE`) refuses
the carry.
`queue-arm-guard` refuses an unreviewed arm or direct merge through
`ghapp` the same way, requires the request to bind the approved head
(`--match-head-commit`, `expectedHeadOid`, REST `sha=`), and counts an
approval only from the fleet App or a login the base lists in `[auto_merge]
human_reviewers` (each ignored human approval is printed and recorded;
Shipyard's own base config lists none, because agents act under the owner's
login, so only signed fleet reviewer verdicts count there); the
App counts only as a `Bot` (a user account named `shipyard-local` counts for
nothing), an App APPROVE stamped `unattributed` never counts (nor, under the
server-side `review-verdict` status, one with no ghapp stamp), where the base
lists `[auto_merge] reviewer_stamp_sessions` (globs such as
`fleet-pass-reviewer-*`) an App APPROVE counts only when its `ghapp` stamp
session matches one, since a `reviewer:` line and an agent id are text any
lane can write while a reviewer run's session id is minted for that run
(pulp#11407: the authoring session approved its own head, and a HOLD from any
session still counts), and on a host
with `reviewer-signers.json` (or a base that sets `[auto_merge]
reviewer_signers`, which wins and is what the server-side status applies) it
needs a `reviewer: <name>` line naming an allowed signer; a host whose
`reviewer-signers.json` lists `sessions` also requires every `session:` line
on the APPROVE to be listed, and at least one (a `reviewer:` line can be
copied; `ghapp`'s `<!-- session: -->` stamp is not such a line; an empty or
malformed list admits nobody; no list warns once and keeps the old rule; with
the list, the APPROVE also needs exactly one `ghapp` stamp from a hostname
that `session_hosts` maps the line's `host <name>` to, because a `session:`
line can be copied too, and `ghapp` now removes every stamp already in any
comment body, to a fixed point, and stamps `--body-file`, `-F body=@file` and
stdin bodies, deciding what is a verdict with the arm guard's own
`marker_verdict` so a `\r\n` ending cannot hide one; `ghapp` waits 30 s
for the stamper and refuses a verdict it did not answer for ("verdict NOT
posted, retry") rather than post it unstamped; when the stamper fails or
times out, or for GraphQL and review requests it does not parse, `ghapp`
refuses any body carrying stamp text, `\u`-escaped and Unicode-spaced forms
included; the guards count only the exact ASCII stamp and refuse an APPROVE
with any non-canonical variant); it has no override:
`GHAPP_ALLOW_UNREVIEWED_ARM=1` is refused and recorded in `overrides.jsonl` (see
`docs/ghapp-guards.md`, Review before arm). A HOLD acts too: on a host with
`hold-disarms`, `verdict-hold-hook` dequeues or disarms a pull request queued
or armed at exactly the head a HOLD names, before the HOLD posts, and never
blocks the HOLD (`docs/ghapp-guards.md`, A HOLD takes its head out of the
landing path). A HOLD is also final for its head: no APPROVE of that head
counts, from any signer, before or after it (pulp#11117 merged on a held head
when a second reviewer session approved it later), and no approval carries
from a held head; the only escape is a new push. Each APPROVE excluded this
way is reported as `excluded_approval:head held by <signer> at <id>`. See
`crate::head_approval`. Its count of queue removals per
head reads only the last 100 timeline events, so a very busy pull request can
under-count; that errs lenient (an approval is still required), never strict. This matters because Shipyard's own admission path enqueues only
after it has validated a head, which happens only while a Shipyard process is
alive; native auto-merge is server-owned, so a pull request whose ship lost its
merge phase still lands instead of sitting green, unqueued and unarmed. Arming
never fails the ship: a refusal is normally the guard agreeing there is nothing
to arm. The `review-verdict`
commit status (`scripts/review_verdict_status.py`) posts that same decision
on every pull request's head from a workflow, so a repository can require it
and stop landings that never pass through `ghapp`
(docs/review-verdict-status.md). It is `pending` while a head awaits its
reviewer (the steward reads that as waiting, not `required_failed`; nothing for
the author to do) and `failure` only for a counted HOLD, an unreadable review,
or a failed or unreadable review-items run.

The onboarded `review-verdict.yml` template (`shipyard governance onboard`)
gives an `issue_comment` run a runner only when the comment is on a pull
request and is a deletion, carries a `verdict:` or `reviewed:` marker, or was
edited from one, since only those can change a verdict. Any other comment run
is skipped and bills nothing, and takes its own `noop-<run id>` concurrency
group so it cannot cancel a pending run that carries a verdict. The job `if:`
and that group must keep the same predicate (a test checks it). Such a comment
no longer heals a failed run; a push, a marker comment, a review or
`ready_for_review` still recomputes the status.

A base can make review items part of that decision: `[auto_merge]
review_items_check = "<job name>"` with `review_items_workflow =
".github/workflows/<file>.yml"` (both or neither; half a setting refuses every
head). The items come only from the newest `pull_request_target` run of that
file on the exact head, from its job of that name in the run's own job
listing, in that job check run's one `review-items` annotation (`review-item:
<id>` lines and one `review-items-count: <n>`). The counting exact-head APPROVE
comment must carry `accept-review-item: <id>` for every id in its trailer (the
contiguous run of exactly such lines, from column 0, right above its last
`reviewer:` line; an accept line anywhere else never counts); a carried approval, a rollup, an admission, an `APPROVED` review or
a `reviewed:` marker accepts none. A missing or running items run is
`pending`, and so is an unaccepted id (`awaiting reviewer acceptance of review
items: <ids>`: only the reviewer can fix it); a failed, ambiguous, malformed or
unreadable items run is `failure`. The status and the queue-arm
guard apply it to every pull request on the head; `shipyard review-verdict`
does not read items yet (docs/review-verdict-status.md, Review items).

A HOLD makes its head un-approvable, so posting an APPROVE of a held head
only makes the pull request look approved. The managed
`verdict-contradiction-guard` refuses that APPROVE before it posts (same
counting rule as the gate, from any signer) and names the HOLD's signer and
URL; the author pushes a new head (merging the base) and the reviewer
reviews that. It also refuses a verdict that contradicts the same session's
opposite verdict on the same head within ten minutes; a deliberate
retraction of one's own APPROVE posts with `SHIPYARD_VERDICT_RETRACT=1`. The
steward reports such a row as `held:review-verdict` with `blocked_detail` "held head: needs
a new head", which `shipyard wait pr --state actionable` prints.

`wait pr --state actionable` spends a full admission read per tick on the
shared App installation budget. It backs off from 120 to 600 s while the
classification is unchanged, shares the host's admission read cache, and
reports its spend as `data.github_reads` in `--json`. Concurrent agent waits
drained that budget before the backoff; keep to one wait per PR.

Every rule above judges comments posted through the shared fleet App, which
every agent can use, so none of it is proof of who reviewed. A base with
`[auto_merge] approval_source = "guard"` and `guard_app_id = <id>` takes
authorization from the fleet trust root's `fleet-guard/admission` check run
instead: only a run of that name on the exact head whose GitHub-set `app.id`
is `guard_app_id`, newest first, completed `success`, with an `external_id`
binding that head. The steward, `shipyard review-verdict`, the
`review-verdict` status and the `ghapp` queue-arm guard all switch together;
no comment or review counts and no approval carries to a new head. The
ejection cap still holds: an admitted head the queue removed twice is not
re-enqueued, and only a new head lifts it. A removal is the head's when the
head is the removal's `beforeCommit` or a parent of that two-parent
merge-group commit. One the timeline cannot attribute (no `beforeCommit`, as
for every `merge_conflict` removal, parents unread, or any parent count but
two) counts against the head unless a later server-timestamped
`HeadRefForcePushedEvent` identifies the current head, no earlier force-push
or `PullRequestCommit` of it does,
and the timeline window is complete (`hasPreviousPage: false`), or a
repository activity row shows a push of the current head after the removal
(the normal-push repair; same rule as the queue-arm guard above). In a
truncated or unmeasured window an earlier push of the same head may be on an
unread page, and a fork head or unreadable activity page proves nothing, so
the removal stays charged. A
malformed guard setting refuses every head rather than falling back to
comments, and a `require-guard-admission` file in a host's guards directory
refuses comment mode on that host. Do not post a verdict comment to unblock
a guard-mode head; only the trust root's admission does
(`docs/review-verdict-status.md`, "Guard mode").

The report-only `risk-tier` status (`scripts/risk_tier.py`,
docs/risk-tier.md) posts the review tier a pull request would need: Low (CI
only), Moderate (one review-App approval) or High (two, plus the owner for
workflows, credentials, signing and new dependencies).

Unlike Shipyard's validated enqueue, these requests deliberately do **not**
carry `SHIPYARD_INTERNAL_QUEUE_MUTATION`, so the arm guard judges them — an
arm-on-open request is not bound to a validated head, so its live read is the
only thing between it and re-arming a queued or ejected head. `src/auto_arm.rs`
refuses every state the guard refuses (a unit test asserts that agreement), and
`GHAPP_ALLOW_QUEUE_REARM` is never set by Shipyard. The periodic counterpart is
`shipyard runner steward --arm-unqueued`, which arms only pull requests the
steward declines to own, and only on a base with a merge queue (on any other
base it reports `not applicable`: an armed request there survives a later
push). Under `--apply` it takes the central HOLD,
`mutation_machine` authority and control lock before arming (a HOLD is reported,
not a failure), and each `--repo` mints its own token, so it runs from launchd's
`$HOME`. It counts only base-required checks as green, so a cancelled advisory
check does not hold a `BLOCKED` pull request whose required checks passed. An
uncertain mutation holds only its own pull request. Each `--apply` pass first
re-reads every uncertain enqueue and resolves it in the mutations ledger:
merged or queued at the recorded head is `accepted`, nothing on GitHub is
`rejected`, and an unreadable state stays uncertain and marks the pass
unhealthy. A typed GitHub refusal of an enqueue is recorded `rejected` with its
message and reported as `code_owner_review` or `enqueue_refused:<message>`. Before any enqueue or exact-head merge on a base whose ruleset requires a code-owner review, the steward judges the head from `CODEOWNERS` at the base and the exact-head reviews (never `reviewDecision`); a head no owner approved is reported `waiting_code_owner:<owners>`, with no mutation and one owner notice per head. See
[references/merge-steward.md](references/merge-steward.md).

Branch refreshes are the third guarded mutation, and the only one whose
guard is off by default. `scripts/ghapp_branch_refresh_guard.py` (installed as
`branch-refresh-guard`) intercepts `pr update-branch`, REST
`repos/<o>/<r>/pulls/<n>/update-branch`, and GraphQL `updatePullRequestBranch`.
It reads `[merge] refresh_branch` from `.shipyard/config.toml` **on the PR's
base branch** (a PR branch cannot relax it for itself):

- `"always"` (default; also what an absent key, file, or unrecognized value
  means) allows every refresh, exactly as before.
- `"only-if-conflicting"` refuses a refresh only when all three are proven:
  the base has a merge queue, the PR is `MERGEABLE`, and no required check on
  its head is failing. A conflicting PR, a red required check (the queue would
  reject it; a fresh merge ref also clears a failure at a step the current
  workflow no longer runs), a base without a queue (strict protection may need
  the up-to-date head), or anything the guard cannot read is allowed. So is a
  PR the merge queue removed at its current head (`failed_checks`,
  `merge_conflict`, `manual`): its head checks are usually green because the
  failure was in the `merge_group` run, yet `queue-arm-guard` refuses to
  re-enqueue that head and demands a new one. The refresh guard reads the queue
  state with the arm guard's own classifier and allows exactly that refresh, so
  an infrastructure ejection is recovered with `gh pr update-branch <n>` then
  `shipyard ship --pr <n>`. The full two-guard matrix is in
  `docs/ghapp-guards.md`.

Why: on a repository whose workflow concurrency is keyed on the PR ref with
`cancel-in-progress`, every refresh push cancels the required gate already
running on the old head and restarts it, while the merge queue re-validates
the merged result anyway. Pulp measured 663 of 1175 cancelled gate-minutes in
48h on runs cancelled by a merge-main/rebase push. When the guard refuses,
leave the head alone and land it with `shipyard ship --pr <n>`. The same rule
applies to a local `git merge origin/main` + `git push`, which no guard sees:
under a merge queue, merge the base into a PR only to resolve a real conflict.

A missing `queue-arm-guard` or `queue-removal-guard` makes `ghapp` refuse
every request that guard judges ("not installed; run `shipyard guards
install`"); a symlink to an executable guard counts as installed. The
branch-refresh guard is optional (absent means skipped). A stale copy still
leaves newer protection off: after a release, every host needs `shipyard
update` (new `ghapp` auth generation) and `shipyard guards install`
(`docs/ghapp-guards.md`, Upgrading a host). `shipyard guards
install` places this build's exact copies (atomic rename; never overwrites a
symlink), `shipyard guards status` exits 1 when any is missing or differs by
content hash, `shipyard doctor` reports them under "ghapp guards" on any host
with a guards directory or `~/.local/bin/ghapp`, and `shipyard update` refreshes
them with the newly verified binary when the guards directory exists. The
guards directory is shared by every Shipyard binary on the host, including
older ones; see `docs/ghapp-guards.md` for what that means before installing
on a fleet host.

Raw PR closure is protected at the same chokepoint by
`scripts/ghapp_pr_close_guard.py`. The guard resolves the live base commit and
always calls GitHub compare as `current-base...PR-head`; in that direction,
`ahead` means the PR still owns unique commits and must remain open, while
`behind` or `identical` proves ancestry containment. Diverged or ahead history
may close only when every changed path's exact blob (including rename/delete
semantics) is already present on the pinned base. Missing, contradictory, or
truncated compare evidence fails closed. A deliberate abandonment or temporary
sequence lock requires the loud `GHAPP_ALLOW_UNINTEGRATED_PR_CLOSE=1` override.
Never infer integration from `ahead_by=0` obtained from the reversed
`PR-head...current-base` endpoint.

The installed `ghapp` wrapper requires an executable `pr-close-guard` for every
non-token command and refuses before native `gh` when it is missing. Install or
update the guard before publishing the wrapper at the same guards directory
(`~/.config/shipyard/guards` by default); `token --repo` remains available for
credential bootstrap without invoking guards.

Five operations detect `is_graphql_rate_limited` in `gh` stderr and
fall through to a REST equivalent: PR list, PR create, PR view, PR
snapshot (in `wait_transport`), and PR merge (in
`app/auto_merge_cmd`). When that happens, `pr::report_rate_limit_fallback(operation, cwd)`
prints a one-line user-visible notice on stderr, including the
GraphQL reset time when a best-effort `gh api rate_limit` probe
succeeds. Add this call to any new REST-fallback dispatch site so
the operator-visible signal stays consistent.

The PR snapshot's raw `statusCheckRollup` does not carry `isRequired`, and
`gh pr checks --required --json` returns only required checks that have already
materialized. `wait pr --state green` must therefore read the complete policy
from classic branch protection plus evaluated repository rulesets, then use
the `gh pr checks` result only for state and producer-aware classification.
Materialize every policy-required context absent from that result as
`PENDING`. A failed policy lookup is not permission to use `mergeable` as a
green proxy: mark the snapshot unknown and make the evaluator fail closed.
State-only waits such as `--state merged` remain usable from the same snapshot.

Long-lived `shipyard wait` ownership reconciles authoritative snapshots on
`--poll-interval` while the daemon remains connected, so a missed webhook
cannot strand the wait or force polling fallback. It must also survive brief
token-helper and network preparation outages. Snapshot preparation retries only
errors that are classified as transient, uses bounded backoff within the
caller's existing overall timeout, and reports the retry count as
`transient_errors`. Permanent credential, helper-output, and configuration
failures still fail immediately; do not paper them over with an outer unbounded
polling loop.

The overall timeout also bounds credential preparation and each `gh` snapshot
subprocess; no retry begins after the deadline. `wait run --success` preserves
the accumulated retry count and transport metadata when a recovered snapshot
ends in a terminal non-success conclusion (exit 4).

`wait pr --state green` likewise exits 4 once every required check for the
observed exact head is terminal and at least one failed. Before that terminal
decision, re-read the live PR head through REST and retry the bounded snapshot
when it moved or cannot be revalidated; never combine one head's identity with
another head's check observations. Keep this extra exact-head fence scoped to
the green/check path: `--state merged` and `--state closed` already have their
answer in the authoritative PR snapshot and must not depend on another REST
request. Human output names the failed head and checks; JSON retains the full
observation with `matched:false`.

Durable queue jobs use `shipyard wait job <sy-id> [--success]`, backed only by
the machine-global queue state. Never pass a `sy-*` ID to `wait run`; the CLI
rejects that class before GitHub lookup. A pending/running queue job plus a
missing run or log observation is still pending/unknown, never success.
`shipyard --json logs <sy-id>` emits typed job lifecycle and log-availability
metadata without raw log content; nonterminal observations exit 3.

GitHub App installation tokens can also be rejected by GitHub's GraphQL
`createPullRequest` / `mergePullRequest` mutations even when the App token is
otherwise the right auth source for inspection. PR creation first tries the
existing GraphQL path, then REST with the same configured token. If both are
blocked with `Resource not accessible by integration`, Shipyard prints a second
explicit notice and falls back to ambient `gh` auth for PR creation only.
Automatic PR merge uses the native merge queue; classic direct merge and its
former REST mutation fallback are disabled with `automatic-merge-refused`
(exit 10). Do not apply ambient-auth fallback to polling, watch,
retarget, diagnostics, merge, or other high-volume operations.

`GitHubActions::pr_head_ref` also falls back from `gh pr view` to
`GET /repos/:owner/:repo/pulls/:number` when GraphQL is rate-limited; both
attempts must use the same configured `GhClient` so GitHub App quota is
preserved.

The legacy REST merge implementation remains non-authoritative code;
automatic classic direct merge never reaches it. A classic branch returns the
typed nonretryable `automatic-merge-refused` outcome (exit 10), retains ship
state, and directs the operator to a native merge queue or manual maintainer
exact-head merge.

Before that merge ever runs, `execute_auto_merge` does a **client-side
superseded-SHA preflight** (#321): it fetches the live PR head via
`fetch_live_head_sha` (which accepts either `headRefOid` or `head.sha`
from a snapshot or a fresh `gh`/REST read) and compares it with
`shas_match` against the `state.head_sha` Shipyard actually validated.
If they differ, it returns `AutoMergeOutcome::SupersededSha { validated,
current }` and **refuses to merge** rather than landing a SHA whose
green evidence is stale — `ship_cmd::post_validation::post_run_merge_state` maps that
outcome to `GreenNotMerged`. This is fail-closed: if the live head
cannot be read, the preflight does not assume safety. It is a belt-and-
suspenders layer in front of the server-side `--match-head-commit`/`sha=`
guard above, because GraphQL auto-merge can otherwise land a commit
pushed *after* validation completed (the bug that merged pulp #3128 at a
pre-fix SHA).

### GraphQL selection sets are unverified until something runs them

`gh api graphql` failures arrive as prose on stderr with no machine-readable
code, and a malformed *document* is indistinguishable at the call site from a
legitimate rejection. Two rules follow.

**Verify a new or edited selection set against the live schema.** Nothing in
`cargo build` checks that a field exists; a wrong guess fails only when the
query runs, in front of an operator. Shipyard ≤0.80.1 selected
`autoMergeRequest{id}` in the merge-queue poll query — `AutoMergeRequest` is a
plain OBJECT implementing no interfaces, so it is not a `Node` and has never had
an `id`. GitHub rejected the entire document. Since `queue_admission` issues that
query *before* any mutation, merge-queue admission failed outright for every
queue-governed repository: PRs validated green and were never enqueued.

```sh
gh api graphql -f query='{__type(name:"AutoMergeRequest"){fields{name}}}'
```

The poll query is now built by `queue_poll_query()` from a named probe constant,
with the type's real field list pinned in `AUTO_MERGE_REQUEST_FIELDS` and
asserted by tests — so a stale selection fails in `cargo test`, not at merge
time. Follow that shape for any query whose selection set could drift: build it
from constants and assert the shape, rather than inlining a string literal. Note
that GraphQL forbids an empty selection set, so a mere presence probe still has
to name one real field.

**Never let a client defect render as a PR problem.**
`is_graphql_malformed_query_error` classifies malformed-document stderr, and
`ship_cmd::post_validation::post_run_merge_state` routes it to
`ShipRenderState::GreenNotMergedClientDefect`
*before* any PR-inspecting classification runs. That state renders a diagnostic
naming Shipyard as the fault, reports `status:"green_not_merged_client_defect"`
in `--json`, and exits `8` — distinct from `1` (validation genuinely failed) and
from the `0` the other green-but-unmerged states keep. The classifier fails
closed: unrecognized stderr stays an ordinary merge rejection, so genuine blocks
never lose their branch-protection guidance. Extend
`GRAPHQL_MALFORMED_QUERY_SIGNATURES` when GitHub adds a phrasing, and keep the
"must NOT match" test cases — a false positive would tell an operator to report a
Shipyard bug when their PR really was blocked.

**Never convert passed validation into failed merge readiness.** Once the
queued validation job is complete and passed, a later `InFlight` or
`TargetFailed` merge-readiness observation is `green_pending_merge_readiness`,
not a worker failure. The completed target
results remain immutable pass evidence, deterministic stewardship owns the
readiness transition, and the operator should use
`shipyard wait pr <N> --state green` rather than rerun validation.
`PrNotFound` instead means the durable scoped ship state is missing: report
`green_validation_state_missing` with exit `9`, preserve the validation proof,
forbid an automatic rerun, and recover state before waiting or merging.

The inverse boundary is equally strict: GitHub's check-rollup reconciler may
heal only dispatched runs carrying a numeric GitHub Actions workflow-run ID.
Local and SSH targets retain Shipyard `sy-*` job IDs, and their terminal
evidence is authoritative. Never fuzzy-match a local target such as `mac` to a
hosted check and replace a local failure with that check's green conclusion.

### Superseded merge_group runs → `rescue --superseded-merge-group`

A `merge_group` run whose `gh-readonly-queue/*` ref GitHub deleted (the batch
re-formed) keeps running and holds a runner. `shipyard rescue
--superseded-merge-group` lists in-flight merge_group runs, then reads the
queue refs with `git ls-remote` (HEAD must be present as a control), and marks a
run for cancellation only when its ref is confirmed absent and it still has
active jobs. Audit-only unless `--apply`; uncertainty (ls-remote failure, jobs
read failure) always keeps the run; zero-job ghosts and cancel 409s are
skipped, never force-cancelled; `--apply` honours the merge-queue hold. Do not
substitute "is the PR still queued?" for the ref test: it reads live for a
superseded batch. The implementation is `src/app/rescue_cmd/superseded.rs`.

### Flaky-required-leg wedge → rescue hand-off (`auto_rescue`)

When Shipyard validated every target green but `gh pr merge` is *rejected*
(`post_run_merge_state` sees `AutoMergeOutcome::MergeFailed`), the usual cause
is a GitHub branch-protection **required check that is RED on the exact SHA
Shipyard just validated** — a *flaky* required leg, not a real regression.
`classify_merge_failure` (`src/app/ship_cmd/post_validation.rs`, backed by the pure
`auto_rescue::classify_wedge`) decides whether that's the case and, if so,
renders `GreenNotMergedFlakyRequired` — a hand-back that hands the operator the
one-liner `shipyard rescue <PR> --rerun-failed` instead of the generic message.
That command re-runs a terminal `pull_request` run's failed jobs in place
(`rerun-applied`), keeping its `refs/pull/N/merge` checkout, and only the
latest run of each workflow on the branch's current head (others are
`skipped-superseded`); only runs of other
events get a dispatched replacement, which would check out the branch tip.
It never mutates the merge path (only guidance text + one additive JSON field,
`flaky_required_recovery`).

It is deliberately fail-closed — it falls back to the plain `GreenNotMerged`
hand-back on **any** ambiguity:
- a red *or pending* check with absent `isRequired` (ruleset / merge-queue
  governance, older `gh`, REST-synthesized rollup that lacks requiredness);
- a red required check whose name doesn't map to a Shipyard-validated-green
  target;
- an unreadable ship-state, a failed rollup fetch, or a live `headRefOid` that
  no longer matches the validated `head_sha` (same head-advance guard as the
  superseded-SHA preflight above).

**Mapping is exact or explicitly configured — never fuzzy.** A red required
check maps to a validated-green target only when the check context name equals
the target name (case-insensitive) *or* the target declares
`required_check_context = "<check name>"` in `[targets.<t>]`. This bridges the
common case where the Shipyard target is `mac` but the GitHub required check is
`macos`: without the config line the classifier fail-closes to a no-op, so a
consuming repo must add `required_check_context` to activate the hint. Do NOT
reach for the fuzzy reconcile matcher here — a wrong mapping would tell the
operator to "just rerun" a genuinely-failing required check.

The destructive counterpart (actually invoking `rescue --rerun-failed` + arming
auto-merge automatically, behind a default-off flag) is a planned follow-up; the
current behavior is diagnostic-only.

The standalone `shipyard rescue` operator is replacement-first. Before it can
cancel a queued PR/merge-group run, local workflow discovery must prove that the
workflow declares `workflow_dispatch` and that every required input is either
resolved by the dispatch plan or safely synthesized from the PR number
(`pr`, `pr_number`, or `pull_request_number`). Shipyard submits the replacement
first and cancels only after GitHub accepts that dispatch. A workflow without a
dispatch trigger, an unknown required input, or a rejected dispatch leaves the
original run untouched. If the later cancellation fails, report the duplicate
work as an error; never roll back by cancelling the accepted replacement.
For a completed cancelled/failed/timed-out candidate selected by
`--rerun-failed`, the accepted replacement is the entire transaction: leave the
terminal original untouched. Re-arming it merely to cancel it races GitHub's
queued transition, can return HTTP 409, and can create duplicate work.

Manual `shipyard cancel <job> --reason <why>` records the supplied reason on
the durable job. If omitted, Shipyard still records command source, host, agent,
and PID; a reasonless terminal cancellation is never valid evidence.
When an active local or SSH validation observes that durable cancellation, its
progress callback returns a termination action and Shipyard kills the supervised
process tree, including descendants. Preserve the process-tree and integration
regressions; changing the ledger without stopping active work is not cancellation.

Dry-run must use the same static dispatchability/input checks as apply. Preserve
the negative control that a rejected dispatch produces no cancel call and the
positive control that the Vellum-style PR input is sent before cancellation.

## Validation Gates

**Before `shipyard pr` / `shipyard ship`, run the *exact* chain the `mac`
target enforces** (`.shipyard/config.toml` `[targets.mac]`). `--lib`-scoped
checks are NOT enough — `--all-targets -- -D warnings` and `cargo fmt` catch
things the lib build won't, and a miss costs a full ship round-trip (the
2026-06-01 runner-provisioning PR failed mac validation twice this way):

```sh
cargo fmt --all --check \
  && cargo clippy --all-targets --locked -- -D warnings \
  && cargo test --all-targets --locked
```

**`Cargo.lock` after a version bump — now automatic.**
`version_bump_check.py` no longer rewrites version files; the post-merge writer updates
`Cargo.lock` on the old version, so the `--locked` steps above failed with

```
error: cannot update the lock file … because --locked was passed
```

before compiling anything. Every self-ship that bumped the version hit it. The
apply step now rewrites the lockfile's workspace-member entry and stages it with
the bump (`refresh_cargo_lock`), so no manual step is needed.

It is deliberately narrow, and stays silent when it cannot be sure: it rewrites
only the `[[package]]` block whose `name` matches and which has **no** `source`
key, because a registry crate sharing the name does have one. Zero matches or
more than one means it writes nothing and the `--locked` failure returns — that
is the intended behaviour, not a regression to patch over. If you see that error
after a bump, check `Cargo.lock` actually contains a source-less entry for the
crate rather than reaching for `cargo update`. The rewrite is textual, so it
works in the Python-only version-skill-check job where no `cargo` exists, and it
is idempotent across a re-applied bump.

(`cargo fmt --all` on new modules is the other easy miss.)

**Ship-state SHA drift recovery (`--adopt-head`, #346):** if you amend or
force-push a PR's tip after Shipyard recorded ship-state (e.g. adding a
required `Version-Bump: skip` trailer), the next `shipyard ship`/`pr` aborts
with `ship state SHA drift: existing <old>, current <new>`. Re-run with
`--adopt-head` (`shipyard ship --adopt-head` / `shipyard pr --adopt-head`): it
adopts the current head and **clears the recorded remote runs + evidence** so
the new head re-validates from scratch — it never blesses stale validation for
a possibly-different tree. The policy-signature guard still applies (a changed
merge policy is still refused). Without the flag the old dead-end (manual `gh pr
merge`) stands. A pure fast-forward (the recorded head is an ancestor of the
current head, base unchanged) needs no flag: it is adopted the same way,
automatically.

Other non-mutating checks:

```sh
cargo test --all-targets --locked
python3 scripts/run_unittest_strict.py -s scripts -p 'test_*.py'  # fails unless unittest summarised OK
python3 scripts/update_drift_tracker.py
python3 scripts/compare_cli_surface.py --allow-rust-only paths
scripts/validate_webhook_tunnel_live.py --json
```

A bare `unittest discover` exits 0 whenever its process ends with status 0,
even mid-suite: a module that leaves a SIGALRM pending with an `os._exit(0)`
handler once ended the helper suite about 380 tests in, green, with every
later test unrun. Never leave a signal handler or alarm installed after a
function returns (cancel it in a `finally`), and run the suite through
`scripts/run_unittest_strict.py`, which requires the last "Ran N tests" line
to count every discovered test and to end in "OK".

The live webhook gate is intentionally dangerous because the validator's own
cleanup resets the local Funnel config (the daemon itself never does):

```sh
scripts/validate_webhook_tunnel_live.py \
  --repo danielraffel/Shipyard \
  --binary "$(command -v shipyard)" \
  --apply \
  --allow-funnel-reset \
  --json
```

Run that only in an approved window where briefly taking over the
machine-global Tailscale Serve/Funnel route is acceptable. The validator knows
about the App Store Tailscale binary at
`/Applications/Tailscale.app/Contents/MacOS/Tailscale`; do not assume a
`tailscale` PATH shim exists.

Shipyard itself launches every noninteractive Tailscale status, Serve, and
Funnel command with `TERM=dumb`. Preserve that environment override: the macOS
app-bundle CLI can otherwise attempt to start its GUI and emit non-JSON under a
stripped LaunchAgent or SSH environment even while Tailscale is healthy. An
interactive-shell success is not sufficient fleet proof.

### A filtered `timelineItems` `totalCount` counts every timeline item

`timelineItems(itemTypes:[...]){totalCount}` ignores `itemTypes`: GitHub
returns the count of ALL timeline items, while `filteredCount` and `nodes`
honour the filter. `adoption_audit.sh` read every merged PR as auto-merged this
way, and the same shape made Pulp's version-at-land close never-queued bump PRs
as "ejected". Select `nodes{__typename}` and count the matching type.
`scripts/test_graphql_filtered_count.py` (Python helper CI lane) fails on the
bad shape anywhere in the tree and also runs the adoption-audit shell suite.

## macOS GUI

The GUI lives at `/Users/danielraffel/Code/shipyard-macos-gui`. Validate it
against a sandboxed or signed rehearsal artifact before replacing the active
production `shipyard`. Update GUI docs during migration/release work, not
after the fact.

## Platform Notes

Read `references/platforms.md` when work touches Tailscale, live mode,
signing, packaging, Namespace/GitHub Actions runners, Windows SSH/PowerShell,
or cross-platform sandbox E2E behavior.

Namespace is optional and account-dependent. When Namespace is unavailable,
Shipyard should default to GitHub-hosted Linux/macOS/Windows runners or explicit
self-hosted GitHub Actions labels. Do not assume `nsc` access, and do not route
new Shipyard CI to Namespace unless the user explicitly confirms active access.

exe.dev VMs are currently supported through ordinary POSIX SSH targets. Use
them for disposable or persistent Linux experiments with `shipyard watch local`
or `shipyard run command`; exe.dev owns VM lifecycle and account capacity in
this mode. Do not treat an exe.dev VM as a macOS, Windows, GPU, signing, or
physical-device gate. A first-class lifecycle provider requires explicit
ownership, TTL, readiness, capacity, and teardown evidence and remains a
follow-on to a measured SSH pilot.

Do not add hidden repo-variable fallbacks to local/self-hosted macOS runners:
local runner use should be explicit via workflow-dispatch selector inputs so
default GitHub-hosted runs cannot be stolen by stale local runner variables.

For local capacity, keep GitHub Actions as the dispatch layer and use SSH only
to manage the runner hosts. Stable labels such as `shipyard-macos-arm64`,
`shipyard-linux-arm64`, and `shipyard-windows-x64` are preferable to raw host
names in workflow `runs-on` selectors.

For a simple Mac Studio setup, use explicit Shipyard fallback config rather
than hidden self-hosted runner state:

```toml
[targets.mac]
backend = "ssh"
host = "mac-studio"
platform = "macos-arm64"
repo_path = "/Users/shipyard/work/shipyard"
warm_keepalive_seconds = 1800

fallback = [
  { type = "local", cwd = "/Users/danielraffel/Code/shipyard" },
]
```

For named members and lease visibility, use `backend = "host-pool"`:

```toml
[host_pools.local_macs]
strategy = "ordered"

[[host_pools.local_macs.members]]
id = "mac-studio"
type = "ssh"
host = "mac-studio"
repo_path = "/Users/shipyard/work/shipyard"
capabilities = ["macos", "arm64"]

[[host_pools.local_macs.members]]
id = "local"
type = "local"
cwd = "/Users/danielraffel/Code/shipyard"
capabilities = ["macos", "arm64"]

[targets.mac]
backend = "host-pool"
pool = "local_macs"
platform = "macos-arm64"
requires = ["macos", "arm64"]
```

Host-pool targets acquire/release local leases, show state through
`shipyard targets pool status`, and prune stale lease records with
`shipyard targets pool cleanup --fix`. They can drain multiple
non-conflicting queued jobs across available members under one local drain
owner, but they still do not interrupt running GitHub-hosted macOS jobs. Jobs
serialize when they claim the same checkout, PR state, evidence lane, or
exhausted pool capacity. See `docs/local-mac-pool.md` before claiming
multi-Mac throughput.

The durable drain refills capacity per worker completion, not per admitted
batch: when one worker finishes, Shipyard replans immediately and may start the
next eligible job while slower siblings continue. A scheduler-deferred job must
respect `scheduler_defer_until` and wait for a later paced pass; it must never
hot-loop back into the slot it just released. If refill admission itself fails,
Shipyard preserves that error but still drains active worker completions and
durably requeues any deferred jobs before returning.

Durable agent resume has independent terminal and provider-routing axes. cmux
is the current default terminal; HerdR is an optional terminal adapter, while
Subrouter is provider-routing provenance carried by the exact launch/resume
profile. Preserve both dimensions concurrently. Never infer one from the other
or silently translate a missing Subrouter route into direct `codex`. During the
inert projection phase, reconcile legacy terminal handoffs even on a no-op
transition, atomically publish/roll back terminal and resume maps together, and
verify that every record keeps dispatch disabled. Activation additionally
requires a generation-fenced transactional outbox, durable acknowledgment,
uncertain-delivery refusal, and physical original/fresh-owner canaries.

For Pulp/tartci macOS VM work, prefer local queueing over hosted overflow: a
full local fleet should leave jobs queued on the self-hosted VM labels until a
controller/secondary Mac slot opens. Add GitHub-hosted macOS only as an
explicit operator fallback when fleet status says the local Macs are
offline/unhealthy, or when the workflow intentionally asks for hosted coverage.

For a host-wide CI transition, wrap the exact transition command with
`shipyard queue-hold exec` and bind the normalized host, service, repository,
and runner scope. Include every applicable identity; a provider-only host may
have no repository-scoped persistent runner. Shipyard assigns and exports the
positive monotonic generation; it is never a caller-selected `exec` argument. The live child
inherits the held queue-lock open-file description; `queue-hold verify` accepts
only that exact owner PID/start identity, FD, lock inode, scope digest, generation, ledger
revision, non-revoked state, and independent contention proof. Re-verify under
the downstream transition lock before every exact service mutation and before
final participation-state publication. Never treat `queue-hold.json`, a PID,
an inode name, or a prior successful read as authority. Exit `3` is refusal,
`124` is bounded contention/no child, and `125` is setup/observation failure.
If authority is revoked between batches, preserve completed safe shutdown,
refuse the remaining services, and keep the transition nonterminal. The hold
fences only Shipyard's local pending-to-running queue admission; it does not
drain GitHub persistent runners, prove zero leases/VMs, or override the host
resource governor.

For the default-off Pulp M3/M1 performance canary, cache readiness requires an
immutable content manifest produced by the read-only no-follow tree observer.
Observe every required M3 generation before probing M1, preserve exact policy
generation and freshness fences, record `model_calls=0`, and publish only
crash-durable no-overwrite paired receipts. M1 observation must use the strict
digest-pinned companion protocol over `StrictSshRemoteM1CacheTransport`:
explicit pinned identity and known-host authority only, with cleared ambient
SSH configuration. Probe direct LAN first; an independently pinned Tailnet
target may carry diagnostic cache observation only after a transport-class
failure and can never close the LAN/session gate. Bind the exact host receipt,
session generation, route, capabilities, persistent staging reserve, verified
terminal instance, companion executable, immutable manifest, request/response
digests and bytes, route RTTs, fallback class, and exchange RTT. Never reroute
after the request crosses the companion boundary. This can close only the exact
remote M1 gates it proves; M3 and execution authority remain separate. See
`docs/pulp-mac-cache-readiness.md`.

For Vellum's repository-scoped disposable lanes, treat an `offline + busy`
runner as an ownership mismatch until TartCI proves otherwise. Run the bounded
two-snapshot check, correlate the exact VM/lease/supervisor and in-progress job,
and preserve the protected queue while the result is live or uncertain. The
current `offline_busy_wait_for_github` result never authorizes recovery; preserve
and escalate until a future pinned TartCI version supplies a machine-checked
orphan verdict. Never bulk-cancel busy runners, reset shared names, broaden a
trusted group, or use a fresh worktree as a reason to register another runner.

## Cloud Retargeting

`shipyard cloud retarget --apply` is intentionally fail-closed. It cancels
matching GitHub Actions jobs first, uses whole-run cancellation only when every
active job in the run matches the target, and does not dispatch a replacement
if cancellation cannot be proven complete. When handling `event=cancel_failed`,
preserve the classification (`auth`, `scope`, `not_found`, `unsupported`,
`transient`, `unknown`), run/job URLs, manual recovery steps, and
branch-protection warning; do not collapse HTTP 404/not-found into an
`actions:write` scope hint unless the raw error also indicates auth or
permission trouble.

## Immutable Pulp dependency pins

Repositories opt in through a reviewed `[dependencies.pulp]` table; there is no
implicit channel for unrelated users. Use the `latest-qualified` template for
active first-party repositories, an explicit reviewed `stable_tag` for
production, or an exact `fixed_tag` plus peeled `fixed_commit` for frozen or
reviewed downgrade cases. Floating refs such as `main` are never valid. Full
templates and the lock schema are in `docs/dependency-channels.md`.

Run `shipyard dependency pulp update` to select and qualify a release. It must
use trusted machine-global GitHub App command auth for GitHub reads, the HTTPS
push, and REST PR creation. Do not bypass its draft/prerelease, complete asset
set, checksum manifest, immutable-release attestation, SLSA workflow/tag/commit,
same-version rewrite, or downgrade guards. Cached qualification receipts are
only a large-download optimization and are keyed by the complete immutable
release identity. Reuse them only to reproduce an existing tracked proof;
untracked candidates require fresh verification, and latest-qualified scans
every GitHub release page plus every candidate's paginated asset inventory.
Only deterministic rejection may advance to an older release; operational
failures abort. Build qualification binds the exact source tag ref and peeled
commit in the GitHub-issued certificate, not only in workflow-authored predicate
fields. The writer pins the exact validated App-helper token.
It also resolves the exact App bot identity. Privileged commit/push operations
require the machine-global trusted absolute `privileged_gh_binary` and
`privileged_git_binary`. Token-bearing Git runs only in a Shipyard-initialized
isolated repository, ignores inherited/system/global Git configuration, and
releases its credential only to exact HTTPS `github.com`; hooks and other
helpers remain disabled. Privileged `gh` and Git children use a minimal
allowlisted environment, excluding inherited loader, proxy, CA, trace, and
tool-routing overrides. App-authenticated `--delete-branch` must preflight its
trusted Git path before any merge mutation. Verify the exact lock-only commit and recheck the
consumer base SHA before publication. Branch
identity includes the base SHA and complete lock digest; first push uses an
absence lease, and reuse
requires the exact commit/tree and App-authored PR envelope. Never adopt an
orphan or foreign branch. Verification retains the exact recorded attestation
when multiple valid proofs exist.

Consumer CI must independently run `shipyard dependency pulp verify`, which
bypasses the cache. The consumer build remains responsible for verifying the
exact SDK bytes it consumes and matching extracted `sdk-provenance.json` source
and distribution eligibility to the lock.

### A wall of reds is usually one red

Before triaging N failures in a leg, check whether N-1 of them are cascades of
one. Two mechanisms in this repo manufacture them, and both name healthy tests
as the culprit:

- **A poisoned shared lock.** `std::sync::Mutex` poisons when a holder panics,
  and `lock().expect(..)` re-panics for *every later caller in the binary*. One
  real assertion failure in `merge_steward_cmd` once produced sixteen
  `PoisonError` reds behind it. A lock that guards `()` — pure mutual exclusion,
  no state — cannot have a broken invariant, so poisoning carries no
  information and must be recovered with `PoisonError::into_inner`. Take the
  process-tree lock via `test_support::lock_process_tree_for_test()`, never
  `PROCESS_TREE_TEST_LOCK.lock().expect(..)`.
- **A `SIGABRT`.** A stack overflow or abort kills the whole test binary, so
  every test that had not yet run is reported as not-passed regardless of its
  own health.

The tell is the panic *site*: cascades all panic at the same shared line, and
the real failure is the one panicking somewhere of its own.

**Fix a flake by forcing it, never by re-running it.** A fix you cannot make
fail on demand is a hope. Force the mechanism (poison the lock deliberately;
hold the executable open to force `ETXTBSY`), plant a control that proves the
precondition really happened so the test cannot pass vacuously, then mutate the
fix away and confirm that exact test goes red. If a test is non-deterministic
by construction, say so and propose making it deterministic rather than
quarantining it.

### Three ways a test lies about its environment

Each of these was a real red on a healthy change, and each was fixed by forcing
the mechanism rather than re-running it.

**A deadline that decides a verdict.** `RefillOrderingDispatcher` waited 2s for
an event and recorded "timed out" and "never happened" as the same `false`.
That value was read by two tests with *opposite* expectations, so the negative
one passed harder as the host slowed while the positive one went red. When a
bounded wait feeds an assertion, ask which outcome the deadline produces: if it
is the failing one, the clock is the test. Wait unbounded where the event is
expected — waking is then the proof — and keep the bound only where "nothing
happened" is the expected result.

**Write-then-exec (`ETXTBSY`, errno 26).** A fixture written and immediately
executed can fail with `ETXTBSY` while *any* process holds a writing fd on that
inode, and it need not be your own. `O_CLOEXEC` closes at exec, not at fork, so
a sibling test thread that spawns a child during your `fs::write` leaves that
child holding an inherited duplicate of your write fd until it execs, and your
own exec is what fails. Neither a per-test `tempdir` nor a rename into place
helps, because the fd refers to the inode and not to the path. Write the fixture
from a child process instead: `crate::test_support::write_executable_script`
(and `write_executable_script_with_mode` when the mode is not `0o755`) pipes the
body to a `/bin/sh` writer and waits for it, so no thread of the test process
ever holds a writable fd on the script and a sibling fork has nothing to
inherit. The handful of sites predating that helper absorb the race instead, by
probing the binary until it runs (`--probe` short-circuit so the probe stays out
of the call log); prefer the helper in new code. Linux enforces this and macOS
does not, so it is invisible locally and usually surfaces first on the coverage
lane, whose instrumentation widens the window.

**Fork-inherited locks (advisory-lock "released" assertions).** The same
fork-before-exec window keeps a `flock`/`try_lock_exclusive` lease held after
the test drops it: a sibling's forked child holds a duplicate of the locked open
file description until its exec. So an in-binary assertion that a lock is
acquirable again right after release is racy no matter how the lock is written
(`global_model_lease` failed ~1 in 10 at `--test-threads=16`). Run such a body
as an `#[ignore]`d test in a re-exec of the test binary (`--exact <name>
--ignored --test-threads=1`, and assert the child printed `1 passed` so a
filter typo cannot pass vacuously); `lease_tests.rs` has the helper. Do not
"fix" it with a poll-until-acquirable loop, which hides a real leak too.

**Running a different command than CI does.** Before concluding the repo is
broken, read the workflow's own command and env: every lane sets
`RUST_MIN_STACK: 8388608`, so a stack overflow can abort a plain local
`cargo test --lib` that CI never sees. A control proves your instrument works;
it does not prove you aimed it at the right thing.

**Tests parse the CLI through `Cli::parse_from` / `Cli::try_parse_from`.** In a
debug build the derived Clap builder for the top-level `Command` enum takes
about 1.5 MiB of stack in one frame and calls `RunnerCommand`'s, which takes
about 1 MiB more, so a parse needs more than a 2 MiB test worker. The test-only
inherent `Cli::parse_from` and `Cli::try_parse_from` parse on an 8 MiB thread;
calling `<Cli as Parser>::parse_from` directly in a test bypasses that and
overflows when `RUST_MIN_STACK` is unset. Both wrappers must stay `pub(super)`: a
private one is skipped, without an error, by a caller in another module that
also imports `clap::Parser`, which then runs clap's own method on the test
worker. To find a frame like this, read the
prologues: `xcrun objdump -d` the test binary and look for
`sub x9, sp, #N, lsl #12` (a stack-probe loop) at the top of a function.

### A daemon background loop must not inherit the reconciler's gating

`should_start_reconcile` gates the reconciler on `subscriber_count() > 0`. That
is correct for the reconciler and wrong for anything else, because **`shipyard
watch` never subscribes** — it reads the ship-state file directly. So on a host
where nothing else is attached, the subscriber count is zero and any loop
sharing that predicate is dormant while looking configured. A live daemon
reporting `subscribers=0` is the normal case, not an anomaly.

When adding a background loop, give it its own start predicate. The local
orphan sweep is purely local (no GitHub, no HTTP), so it has no reason to wait
for a subscriber at all.

**And give it a real startup delay.** A sweep that runs immediately at boot is
hazardous in a way its own tests will not show: a host restart destroys the
in-memory `protected_request_job_ids`, so on the first pass every in-flight job
looks unprotected and queue-absent, which is exactly the "abandon it" shape.
The sweep must wait a full interval on startup so that state can be rebuilt.

The trap underneath is a shared constant whose value differs by build: an
initial delay that is ZERO under `cfg(test)` and a full interval in production
is safe in every test and hazardous only in the field — a startup bug hidden
from the suite meant to catch it. Assert the production value unconditionally,
not the one the test build happens to see.

### Nothing on the daemon tick may run a child process without a deadline

The supervisor tick runs on the daemon's main thread, and it validates every
queued ship job's checkout provenance before anything is dispatched. One
subprocess there that never returns stops the whole queue: `running: 0`,
pending jobs aging, IPC still answering `daemon status` (it is a separate
thread), and no log line at all. Go through `process::run_output_until`, not
`Command::output()`.

A child can hang with no fault of its own. On macOS the first access to an
external volume by a process whose TCC-responsible binary has no
removable-volume grant parks `getcwd` inside `open` until a privacy prompt is
answered. A daemon inherits responsibility from whatever spawned it, so a
self-update run by the previous generation's binary (a fresh
`auth-generations/<hash>` path, never granted) can raise that prompt on an
unattended host. To diagnose: `sample <daemon-pid>` shows the main thread in
`observe_merged_ship_jobs`/`git_output`, and `/usr/bin/log show` with a tccd
filter shows `AUTHREQ_PROMPTING ... SystemPolicyRemovableVolumes` with no
`AUTHREQ_RESULT`. To recover: `shipyard daemon refresh` from an interactive
shell, whose responsible app already holds the grant, then kill the orphaned
`git` child.

The durable fix is the daemon launcher (`shipyard daemon launcher install`,
macOS, opt-in per host). Facts it rests on, all measured with
`responsibility_get_pid_responsible_for_pid` and tccd's `AUTHREQ_SUBJECT`:

- The TCC subject of a command-line binary is its **real path**. A launchd
  program given as the `~/.local/bin/shipyard` symlink is attributed to the
  resolved `auth-generations/<id>/shipyard`, so pointing a LaunchAgent at the
  symlink does not stabilize anything.
- A launchd job is its own responsible process; its children inherit it.
  Once the responsible pid is gone the kernel reports the process itself, so
  a daemon orphaned by a short-lived spawner falls back to its own
  per-generation path.
- `exec` keeps the pid, so a launcher that execs the generation binary is
  attributed to the generation path. The launcher must stay resident.

So the launcher is a copy of the signed binary at
`~/.local/libexec/shipyard/shipyard-daemon-launcher`, run by a per-state-root
LaunchAgent as `daemon supervise --exec <binary>`, staying the daemon's parent.
launchd is the only restart authority: the agent plist sets `RunAtLoad` (it
starts at login, so after a reboot), `KeepAlive {SuccessfulExit = false}` and
a 30 s `ThrottleInterval`. `supervise` is one-shot and exits with the daemon's
code, so a killed daemon (128 + signal) or a dead launcher brings a new pid,
while `shipyard daemon stop` (an IPC stop, exit 0) and `launchctl bootout`
leave it down. A daemon beside another one that holds the state root exits 2
and is retried every 30 s until it can take over. A plist written before this
policy keeps both keys false until the next `shipyard daemon refresh`
rewrites it.
The launcher only spawns `<release> daemon supervise --in-place`, which runs
the release's own daemon preparation and then `exec`s `daemon run` under the
same pid. So the daemon runs the generation binary with the direct-spawn argv
(fleet-update launch evidence is unchanged), and spawn invariants are never
frozen in the launcher copy, which only an operator reinstall replaces. `install` runs one
consent probe from launchd (the one-time prompt appears while an operator is
there) and only then writes `<state>/daemon/launcher.json`; `spawn_detached`
uses launchd only when that record's SHA-256 still matches the launcher file,
and falls back to a direct spawn (loudly) on any launchctl failure. Two traps
met building it: std passes the parent's **signal mask** to children, so the
supervisor must spawn the daemon before blocking SIGTERM for its forwarding
thread; and a RunAtLoad probe plist must never be written into
`~/Library/LaunchAgents`, where it would rerun at every login. Both the probe
and the daemon start kickstart right after `launchctl bootstrap`: a RunAtLoad
launch is speculative, and a busy host can defer it indefinitely (`runs = 0`,
`pended nondemand spawn = speculative`), which the probe wait would otherwise
misreport as an unanswered privacy prompt.

The daemon launcher covers only the daemon, and it is a bare binary, so its
grant is tied to its path. `ShipyardLauncher.app` (`tools/shipyard-launcher`,
`src/launcher_app.rs`) is one bundle identity (`com.danielraffel.shipyard.launcher`
plus the Developer ID team) for every Shipyard launchd job, which survives
rebuilds. It verifies the release `~/.local/bin/shipyard` resolves to
(Developer ID, its own team, identifier `shipyard`; checked again on the
suspended child) and spawns it, never execs it. Routing is gated on the
launcher's own `--launcher-active` verdict, never on the activation file: the
record (written by `shipyard-launcher-check --activate`, which fleet-deploy
runs once the owner granted Full Disk Access) must name this exact bundle
(path, identifier, team, cdhash), and the grant must be confirmed within an
hour or reconfirmed without a prompt; a revoked grant demotes the record.
While active: a launchd job whose program is the release binary (parent 1,
`XPC_SERVICE_NAME` set, same file as the pointer) `exec`s the bundle with the
same argv at startup (the check is bounded at 45 s, and a failed `exec` falls
back to running directly), and the installed steward tick `exec`s `shipyard-launcher --launcher-script
steward-tick`. `exec` *into* the bundle is what moves the identity: the pid
stays the job's responsible process and now runs the bundle. When the
launcher is missing or not active, everything runs directly as before, so an
ungranted launcher never prompts.
Routing decisions go to `~/Library/Logs/shipyard-launcher.log` and the tick's
`launcher=app|direct` summary token. The daemon and its supervisor are never
routed: the daemon agent keeps its stable launcher copy as its program, so a
missing or refusing launcher can never keep a KeepAlive restart down. The
team is pinned (`95CX6P84C4`) in both the launcher and the check tool, never
read from `~/.local/bin/shipyard`; fleet-deploy refuses to install or
activate a bundle older (CFBundleVersion) than the highest it installed.

A launcher host changes the daemon's parent: it is the resident launcher, not
launchd (1). Any check that the production daemon "is still launchd-owned"
must accept both shapes and nothing else. The Sandbox E2E M3 invariant does
this through `scripts/production_daemon_parent.py`: parent pid 1, or a parent
whose command is exactly `<~/.local/libexec/shipyard/shipyard-daemon-launcher>
--mode shipyard daemon supervise --exec <installed> [--repo …]` (no
`--in-place`) and whose own parent is pid 1. A bare `ppid == 1` assertion fails
every run on a launcher host even though the sandbox passed.

### A reader that shares a writer's lock inherits the writer's lifetime

The per-PR ship-state lock is held by a ship worker for its **entire run**. Any
reader that takes the same lock with an unbounded wait therefore does not get a
wrong answer when a worker hangs — it gets **no answer**, for as long as the
worker holds it. That is the shape behind a watcher that polled GitHub for three
days: the reader was not looping on bad data, it was parked on a lock.

So a read path needs a deadline and a distinguishable outcome.
`get_scoped_bounded` returns `ErrorKind::WouldBlock` on expiry, because "another
process holds this" and "no such ship state" demand opposite responses — wait or
investigate, versus the work is done. A read that collapses both into `None`
reports a hung worker as a finished PR.

When adding one, assert both halves and include the control: prove the same call
returns the state when the lock is **free**, or a `WouldBlock` under contention
could just be a missing file.

**Do not write the "it blocks" half as an ordinary assertion** — it will hang the
suite rather than fail it, and a hung test looks like an infrastructure problem.
Drive it from a thread and assert `recv_timeout` **errors**, i.e. that no answer
arrived, then leave the thread stranded rather than joining it: by construction
it cannot return while the lock is held.

**Commit before you break-confirm.** `git checkout --` is how you restore the
mutation, and it destroys an uncommitted fix along with it — so the break must be
planted on top of a commit, never on a working tree that holds the only copy of
the work.

### Canonicalise an identifier; do not demand it arrive canonical

The steward's legacy PR fallback hatch canonicalised a repo slug to lowercase
and then required `normalized == repository` — i.e. that the caller had *already*
lowercased it. Any repository whose owner or name carries a capital
(`Generous-Corp/pulp`, and most repos) therefore could never take the fallback.
`shipyard pr` pushed the branch, then the handoff refused with
`--workstream-id must be a canonical GEN-style handle`, leaving a real PR with no
`shipyard:managed` label and no ship-state — invisible to `shipyard status` and
to the queue tick. Deterministic, and it looked like a flake.

**Canonicalise the input, then compare** — never make canonical form a
precondition on the caller. But keep the *comparison* exact once canonicalised:
matching the id case-insensitively is too loose in the other direction, and
would accept `OWNER/repo#7` for `owner/repo`, which a separate test pins as
invalid. The two halves are different decisions and it is worth being explicit
about which is which.

**And do not infer an agent route from the ambient shell.** A plain handoff
carries no launch profile and no explicit route, so binding it to one because
`CLAUDE_CODE_SESSION_ID` or `CODEX_THREAD_ID` happens to be exported — which
every agent shell does — refuses exactly the case the fallback exists to serve.
Resolve the fallback shape against `AgentEnvironment::default()` and keep the
ambient fence for explicit routes, where it belongs.

## Cutover Discipline

### Bounded metrics observation

`shipyard metrics import github` is observational and supervises each GitHub CLI
request under a fixed process-tree deadline. A timeout is an incomplete
observation, not a zero-job or failure result; preserve the nonzero refusal and
retry only through a later bounded invocation.

For native continuation delivery, require fresh exact PR head/base SHA and the
numeric repository-scoped GitHub App installation identity. Treat cmux labels
as provenance only: delivery authority is a unique local process/surface plus
the exact live native checkpoint, rechecked immediately before provider I/O.
HerdR remains typed-refused until it exposes equivalent independent evidence.
Never replace a refused Subrouter route with direct provider execution.

Release/cutover is a human decision, not an implementation side effect. Before
asking for go/no-go, ensure:

- Drift tracker has no untriaged upstream changes.
- CLI surface comparison is clean.
- CI, coverage, sandbox E2E, and GUI validation are green on the current Rust
  commit.
- Tailscale/GitHub live delivery is either passed in an approved reset window
  or explicitly risk-accepted.
- Signing/notarization and rollback paths are validated.
- Documentation changes for Shipyard, GUI, and Pulp/consumer pins are tracked.
**Webhook failures are typed.** Registrar 404/not-found and retryable
408/409/429/5xx/timeout outcomes remain distinct from scope/auth failures;
persisted stale bindings are reconciled only after exact remote evidence is
re-read.

### A shared noun is not a shared subsystem

Removing the Linear-backed agent-workstream layer produced four separate
near-misses where a name matched the feature and the code did not. Each would
have deleted something load-bearing:

| Looked removable | What it actually is |
|---|---|
| `worker_process_custody.rs` | generic OS process custody, zero references to any workstream code. Only the word "custody" matched. |
| `verify_current_companion_digest` | the parallel-proof canary's trust boundary (NOFOLLOW open, uid, `nlink == 1`, mode bits, TOCTOU dev/ino recheck). It merely *lived* in the deleted provider module. |
| `runner steward --ledger` | the merge steward's retry/audit JSON file, not the work ledger. Pulp CI passes it on every run, so cutting it breaks Pulp. Superseded-run cancellations that `runner admission-clean` makes while a steward pass holds that ledger's lock are audited in `merge-steward-admission-audit.json` beside it instead; the durable per-mutation record for every cancellation is still the ship-state merge-queue guard audit (`guard.finish`). |
| `shipyard-workstream-provider` | a release-pairing artifact. `package_release.py` fails the build without it, `install.sh` requires it, `fleet update` verifies its digest. Only one *entry point* was dead. |

So when scoping a removal here, never decide by name match. Read the
definition and enumerate its live consumers. The rule that caught all four:
for every "nothing uses this" finding, run a control query on the same
instrument that must return non-zero, and compare the counts.

Two related traps in the same work:

- **`cargo check --lib` is blind to `[[bin]]` targets.** A deleted `src/bin/*.rs`
  whose `[[bin]]` block still stands compiles green on `--lib` and fails the
  *release*, not the build. Run `cargo check --bins` when touching binaries.
- **Staged-but-inactive is not dead.** The remote M1 cache observer's controller
  half has zero production constructors, all of them in tests, and the source
  says why: "Remote observation requires a separately owned authenticated
  companion/transport adapter and is intentionally absent." Infrastructure
  landed ahead of its activation reads exactly like abandoned code. Check for a
  stated intent before deleting an unreferenced subsystem.

### Removing a field from a persisted record: check serde AND the digest

Two structs in this repo lost fields during the workstream removal, and they
needed opposite treatment. The deciding factors are `deny_unknown_fields` and
whether a digest covers the serialized bytes:

- `DurableStewardHandoff` (the steward receipt on disk for every managed PR) has
  **no** `deny_unknown_fields` and **no** digest over its bytes, so receipts
  written by older builds still load and ignore the stale keys. Safe to remove
  fields.
- The canary job envelope has `deny_unknown_fields` **and** a digest
  `sha256(domain ‖ serde_json::to_vec(job))` that every receipt stores as
  `job_sha256`. Tolerant deserialization would have been *worse* than a clean
  break: an old record would load, re-serialize without the removed field, and
  produce a digest mismatching its own receipts, i.e. a misleading
  `AuthenticationFailed` deep in the lifecycle instead of an honest format
  error. It took a schema bump instead.

The digest domain string is usually selected by `schema_version`, so reusing a
version number after changing a shape makes one domain name two shapes. Retire
the number.

### Deleting a line can orphan the attribute above it

A large removal broke the Windows build in a way that is invisible on macOS and
Linux. In `merge_steward_cmd.rs` the source read:

```rust
#[cfg(unix)]
pub(crate) use handoff::verify_native_repository_identity;   // removed
pub(crate) use handoff::{ StewardHandoffArgs, steward_handoff_command, … };
```

Deleting the middle line left `#[cfg(unix)]` attached to the **next** item, so
three symbols that `ship_cmd` and `runner_cmd` use on every platform silently
became unix-only. On unix the gate is true, so every local check, clippy run and
test pass stayed green. Windows failed to compile, and cascaded into a pile of
unrelated-looking `cannot find type` errors in the consuming module.

When removing an item, delete its attributes with it, and grep the diff for
surviving `#[cfg(...)]` lines whose following item changed. The specific shape
worth sweeping for after any removal is a platform-gated **re-export** consumed
by ungated code:

```sh
grep -rn -A1 '#\[cfg(unix)\]\|#\[cfg(windows)\]' src/ | grep 'pub(crate) use\|pub use'
```

Cross-compiling to check is not always available here: `cargo check --target
x86_64-pc-windows-msvc` fails on `libsqlite3-sys`, which needs a Windows C
toolchain. So the grep, plus the Windows CI leg, is the real defence.

### A subprocess helper's exit code must distinguish "obeyed" from "gave up"

Cross-process tests here spawn the test binary as its own lock holder, hand it a
release marker path, and assert its exit code. `admission_observation_lock_child`
waited five seconds for that marker and then exited `87` **whether or not the
marker ever appeared**, so one code meant two opposite things:

```rust
let deadline = Instant::now() + Duration::from_secs(5);
while !release.exists() && Instant::now() < deadline { … }
std::process::exit(87);            // released on command, or gave up — same code
```

That makes the parent's `assert_eq!(code, Some(87))` unfalsifiable, and it is
worse than a merely weak assertion: when the holder gives up early it also
**drops the lock**, so the parent's earlier "a contender must defer" verdict was
measured against an unlocked state. The test then fails at the verdict, pointing
at admission logic that is fine, and it only does so on a host slow enough to
exceed the window — which is why it reads as an unreproducible flake
(`cross_process_contender_defers_and_owner_death_forces_fresh_observation`
passes in ~2.8s locally against a 5s budget).

Write the two outcomes as two codes, and size the bound as an orphan guard
rather than as a guess at how long the parent takes:

```rust
std::process::exit(if release.exists() { RELEASED_EXIT } else { TIMED_OUT_EXIT });
```

Confirm it in both directions by running the helper directly — `--exact <name>
--ignored`, with the three `SHIPYARD_ADMISSION_LOCK_CHILD_*` variables set —
once with a marker written and once with none. Before this change the no-marker
run exited 87 after 5s; a fix is only real when that run reports the timeout
code.

---

## `src/landability/` — the schedulability classifier and its one production caller

`src/fleet_service.rs` shipped fully tested with **zero production callers**, and
a classifier nothing calls is indistinguishable from one that does not exist.
`src/landability/` is the wire, plus the parts `fleet_service` deliberately does
not own.

| module | owns |
|---|---|
| `workflow.rs` | a deliberately small reader for `jobs:` — id, `name`, `needs`, `runs-on`, and every `vars.*` reference. **Not a YAML parser and must not become one.** |
| `trigger.rs` | the `on:` reader. A **sibling** of `workflow.rs`, not an extension, because its safety direction is the opposite one (below). |
| `reach.rs` | links (1)-(3) and (5): will the required context ever be *requested*? Eight verdicts, exit 8. |
| `assess.rs` | required context → producing jobs → transitive `needs` closure → one lane verdict per job |
| `attestation.rs` | reads the tartci-written host attestation; decides whether a record is evidence |
| `gather.rs` | the four API calls and the 300 s cache |
| `gate.rs` | the submission gate; the only thing that turns a verdict into a refusal |

Which workflow files the gate reads: `[landability] workflows` if set, else `.github/workflows/build.yml`. When neither names a file that exists (a repo with no `build.yml`), the gate falls back to only the workflow files whose jobs produce a required context, warns once naming them, and suggests pinning them with `[landability] workflows`. If no file produces any required context the loud "measured nothing" warning stays.

Required contexts are the union of classic branch protection and repository rulesets (`rules/branches/{base}`), deduped by context; an unreadable ruleset read warns loudly instead of passing silently. A job whose `name:` contains an unresolved expression (for example `Test` followed by a matrix name) matches a context as a pattern and is reported `producer: templated (unverified)`; such a match is never a refusal.

### Things that will bite a future change

- **`trigger.rs` and `workflow.rs` err in OPPOSITE directions, deliberately.**
  The jobs reader over-approximates: for a *scheduling* question a missed lane
  is the dangerous error, so more jobs are pulled into a closure than strictly
  run. The `on:` reader must never do that — a mis-read filter that *admits* a
  pull request the real filter excludes is a false pass, and a false pass there
  is the exact failure the module exists to end. It is **exact, or `Unknown`.
  Never a partial filter list.** If you find yourself adding a "best effort"
  path to `trigger.rs`, you are writing the bug.
- **Job-level `if:` is not evaluated, and must not be.** A job skipped by `if:`
  reports **Success** to branch protection; a workflow skipped by a `branches`
  or `paths` filter leaves the required check *Pending forever*. Only the second
  is an absence risk. Evaluating `if:` needs the whole expression language and
  the run context and buys nothing.
- **Run evidence is consulted before every static clause.** A run that exists is
  a fact; a filter verdict is a prediction that one would be created. This
  matters concretely: `landability --pr N` from a checkout on another branch
  produces a diff that is not the pull request's, so a path-filter verdict there
  is about the checkout. The mismatch is printed.
- **`[merge] require_platforms` x `[targets.*].workflow` is a THIRD context
  source, and it is narrow on purpose.** It exists for a repository where
  neither branch protection nor `[governance] required_status_checks` names
  anything — spectr, whose `main` is unprotected, is the case. A single-job
  workflow yields that job's rendered name; a multi-job workflow is narrowed to
  jobs matching the platform or target and yields nothing otherwise. An earlier
  version enumerated every job name in the file, which on Pulp's `build.yml`
  produced a dozen confident claims about requirements nobody declared.
- **`fold_attestation` refines only `Idle`.** Every other verdict was already
  decided by the census. Widening it would make a census result depend on a host
  file, which is the wrong direction.
- **A refusal requires a *fresh* attestation.** With none readable the verdict is
  `Unknown`, because a dead sensor must not be able to block every ship on the
  fleet — and equally must not be able to vouch for anything.
- **Freshness is not sufficient.** A record whose writer could not read the host
  profile or the launchd domain is disqualified even when it is seconds old. The
  first deployment of the writer ran under macOS's `/usr/bin/python3` (3.9, no
  `tomllib`), so the profile parsed as empty and the record declared zero lanes
  without saying it had failed to look.
- **The `name:` over-approximation errs permissively on purpose.** A job's name
  is often an expression; every string literal in it is treated as a name the
  job may render to. That pulls *more* lanes into a closure, never fewer, which
  is the safe direction for a check whose false positive is a refused ship.
- **`resolve_runs_on_expr` recognises four forms and nothing else.** Anything
  unrecognised is `Unparsable` → `Unknown`, and the job is listed by id so a
  workflow author can see their expression escaped the analysis. Do not add
  guessing.

### Testing

Every test in `src/landability/tests.rs` is a negative control built on data
captured from the 2026-09-13 incident, and each sits beside a control that must
*not* refuse. Before believing a change is safe, break it and watch the right
tests fail: breaking the `needs` walk, the org-scope census, the staleness
check, the attestation fold, or the unread-variable guard each fails a specific
test while `e1_control_hosted_routing_does_not_block` keeps passing.

The trigger half follows the same rule in `src/landability/{trigger,reach}/tests.rs`,
against captures rather than invented YAML: the `on:` blocks of the five Pulp
workflows that produce its five required contexts, spectr's single gate, and the
runs-on-head response for the pull request that motivated the work — which
carries `pull_requests: []` on a genuine `pull_request` run, and is checked in
precisely so nobody keys a detector on that array again. Each failing fixture
sits beside a control that must flip: the same gate on its admitted base, the
same diff with a source file in it, the same head with the real run present.

Two reader traps that cost time:

- **`?` is a quantifier on the PRECEDING character.** GitHub's example is
  `config?.json` matching `config.json` and `confi.json`. The traditional glob
  reading admits `config1.json`, which GitHub excludes.
- **`---` is a document separator only at column 0.** An indented one is content
  — Pulp's `release-cli.yml` has a markdown rule inside a release-body block
  scalar. The whole-directory control (`parsed + refused` against a listing of
  `.github/workflows/`, printed every run) is what surfaced that; without it the
  file was silently unchecked.

---

## `src/landing/` — the repository's landing model

`landability` answers "can this pull request's required contexts be
*scheduled*". `landing` answers the other half: **what happens to a pull
request whose contexts are green.** Same discipline, different question, and
they are siblings rather than one inside the other.

| module | owns |
|---|---|
| `queue.rs` | merge-queue determination across the surfaces that can express one, plus strict protection and the enqueue guidance derived from it |
| `placement.rs` | required context → the runner identity that actually picked its job up |
| `backlog.rs` | open pull requests counted by `mergeStateStatus` |
| `gather.rs` | the reads; nothing here mutates |
| `render.rs` | human and `--json` forms |
| `pr_state.rs` | `--pr <n>`: the verdict line first, then queue class plus the `VALIDATION` block (test tier of the head's required checks, merge-group receipt decisions) from `crate::validation_signals` |
| `verdict.rs` | pure: `VerdictFacts` → `LandingVerdict` (RED / PENDING / GREEN / UNKNOWN, repeat and shared evidence, failed merge group on this head, queue suffix) |
| `verdict_gather.rs` | the bounded reads behind the verdict, through an argv reader so tests replay inline bodies |

**The verdict line is the one line agents quote** (`shipyard landing --pr
<n>`, first line; JSON `verdict`). When reporting PR state, quote it; never
call a red required check a flake, infrastructure, or "not a code failure"
while `REPEAT` is shown. `REPEAT` is PR watch's flag-1 rule, not a second
definition: `crate::pr_watch::repeat_findings` returns the structured findings
both surfaces render, and `prs_failing_signature` answers the shared-failure
test for a single failure. Keep them one rule. Invariants worth protecting:
required means branch protection's contexts, filtered in the pure layer as
well as at the read (a failed merge-group run that failed only an advisory job
is not red); a required-checks response with neither `contexts` nor `checks`
is UNKNOWN, not "no required checks"; merge groups are found through the PR's
queue residency windows (an unfiltered `merge_group` listing covers only a few
hours on a busy repo, because every workflow of a group is its own run); a
`pull_request` run's `pull_requests` array is often empty, so other PRs'
runs are attributed through the open-PR head-branch map from the same GraphQL
read, and the rest are counted as a gap rather than dropped silently.

`src/validation_signals.rs` owns the `shipyard-test-tier` /
`shipyard-receipt-decision` annotation contract (`docs/validation-signals.md`)
for `landing --pr`, `wait pr --state green`, and `queue-observe`. Its rules are
fail-honest: no tier annotation is `unknown` (never `full`), unknown tier or
verdict values are shown verbatim, malformed or wrong-schema messages are
reported as unparseable rather than dropped, and the weakest reported tier is
the head's headline. Merge-group reads are restricted to check runs of
`merge_group` workflow runs, because a merged commit also carries the base
branch's push runs.

`src/base_health/tip.rs` is the primary base-health reading in `landing`: base
tip SHA → `actions/runs?head_sha=<tip>&event=merge_group` (re-filtered on
`head_sha`) → each run's jobs, judged only on the jobs named by the required
contexts (`HEALTHY` / `RED` / `PENDING` / `UNPROVEN` / `UNKNOWN`). Never judge
from a run conclusion: advisory jobs fail runs. A missing required job on a
finished run, or one only skipped, is `UNPROVEN`, not `HEALTHY`. Failing test
names come from `diagnostics::AutoParser` over at most two failing required
jobs' logs.

`src/base_health.rs` reads a repository's `base-poison-signal/v1` annotation
(title `base-poison-signal`) from the newest completed `success`/`failure` run
of the detector workflow (`base_health.workflow`, default
`main-health-detector.yml`); cancelled runs are skipped, and an older run is
never consulted once the newest evidence run published nothing. Jump advice
needs `status == "poisoned"`, a `candidate_fix_pr`, and a signal under two
hours old. `landing` renders it; `shipyard base-health --act` applies
`base_health.auto_jump` (`off` default and reads nothing; `dry-run` appends one
`would_jump` line per (repo, base run, PR) episode to
`<state>/base-health/jump-decisions.jsonl`; `on` dequeues and re-enqueues the
exact head with `jump: true`, and a `failed` attempt may retry). An unknown
config value is an error, never a silent `off`. The `on` jump first requires
`head_approval::evaluate` to return `HeadGate::Approved` for the exact head,
and after a dequeue a failed jump is followed by a plain enqueue of the same
head (`PLAIN_ENQUEUE_MUTATION`), reported `failed: jump: ...; re-enqueued at
the back` or `... is NOT queued`.

`src/base_health/merge_group.rs` judges the base from merge groups rather
than from main or its tip: `actions/runs?event=merge_group` (one page,
distinct `gh-readonly-queue/<base>/` heads, at most six), each head's
`actions/runs?head_sha=<head>&event=merge_group` check suites and all of its
check runs, read per required context by name
(`check_selector::commit_check_runs_named`, `filter=all`, paged to
`total_count`, at most ten pages, else `Unknown`; a row of another name or
more rows than the count is `Unknown`; a merged head's own group runs are the
oldest rows) (stopping once every
required context passed in its newest verdict),
`compare/<base>...<head>` merge-commit subjects for the pull-request sets of
groups in a failing streak only, and the poisoned check's first failure
annotation that is not GitHub's generic `Process completed with exit code`
line. Poisoned = at least two consecutive failures of one required context
(cancelled or running checks neither break nor extend a streak) whose
pull-request sets differ and share no pull request; stale after two hours;
cleared by the next pass. A GitHub Actions check run counts only when its
`check_suite.id` is one of that head's merge-group suites: a merged group's
head becomes the base tip, and a later `push` run on it (Vellum's
`provenance-verify` fails on push while its ledger budget is over) is no
verdict for the group, passing or failing. An unreadable, truncated or
suiteless association read is `Unknown`; other integrations' check runs keep
the name-and-app rule. `[base_health] merge_group_hold` (`off` / `dry-run`
default on a merge-queue base / `on`) and `auto_jump` are read with the
ejection guards from the base's `.shipyard/config.toml`
(`EjectionGuards::base_poison`); a typo falls back to dry-run and off.
`src/app/merge_steward_cmd/base_poison.rs` holds admission at the top of
`enqueue_pull_request_with_recovery` and runs the fast-track (review hooks
read from the machine-global layer only, both keys in `MACHINE_ONLY_KEYS`;
receipts in `<state>/base-health/fast-track.jsonl`; CI via
`queue_drain::prioritize_named_fix` with the approval context excused). The
fast-track mutates only under `merge_group_hold = "on"`. Exactly one fix is fast-tracked per pass (`choose_fix`: label, then
detector, then text, lowest number on a tie; a PR that rode a failing group is
never chosen), its CI is prioritized only while a non-approval required check
has not completed, and a dry-run hold never jumps. `base-health --act` is the
manual path; leave `auto_jump` driving the steward alone so one writer jumps.
Review statuses (`merge_steward::REVIEW_GATES` plus the approval context,
`is_review_gate`) are per PR: `red_everywhere::reds` drops only a
`StatusContext` whose description passes `review_waiting` at the head and
whose rule binds an app the status came from (`waiting_review_status`); a
failing review check run, an unknown description, or an unbound rule still
groups. `unread_gate_from_status` likewise reads the approval status only
under a bound rule, else the row stays `required_failed`. Merge-group poison judges every required context
(it reads check runs only, one `check_name` listing per required context, so
unrelated runs arriving on a busy tip do not shift the reading). `blocked_on` reads a `RequiredFailed` whose
contexts are all review statuses as the approval gate's own token when it
refuses (a HOLD stays `held`), else `awaiting_review:<contexts>` (actor
reviewer, dwell `needs_review`, loop `awaiting_review`) when every
description, from a status bound to its rule's app (an unbound rule never
qualifies), passes `merge_steward::review_waiting` ("needs N counted
APPROVEs of head <head>", "awaiting reviewer verdict for head <head>",
bound to this head; no `hold`/`held by` in any case), else `required_failed`.
A non-approval review status (`release-path-review`) whose bound status says
`a HOLD names head <head>` (`merge_steward::review_hold`; `(comment <id>)`
gives `held_by`) is `held:<context>` (repair lane), and `waiting_review_status`
drops it from the red-everywhere count too: a HOLD is that PR's own review
outcome. `review_quarantine::annotate` (run in `apply_repo_plan` before the
dwell pass) turns a reviewer-waiting row (`no_verdict`, `awaiting_review`,
`waiting_head_approval`, or `required_pending` on the approval context alone)
whose exact head the pass-runner quarantine file lists
(`scheduling_loop::read_quarantine`; path from `SHIPYARD_REVIEW_QUARANTINE`, then `[loop] review_quarantine_file`, then `~/.local/share/shipyard-steward/pass-runner/review-quarantine.txt`; a missing file is no quarantine) into `review_quarantined`, actor author,
with the first line of the newest `Review quarantine diagnosis:` comment since
the quarantine as its detail (one comments read per quarantined head only;
the comment is untrusted text and only fills the detail). The loop state is
still `quarantined`.
`blocked_on::waiting_required` reads an absent required context as `required_never_ran` unless a non-review check of its app is still in flight. Review statuses (`is_review_gate`, e.g. a `pending` `review-verdict`) do not count as in flight once the head is more than 10 minutes old (`NEVER_RAN_AFTER`, dated by the oldest check `observed_at` on the head, since the PR fact carries no push time); a younger head keeps them as pending so a fresh push is not told its CI never started. Shipyard #1457 read "checks running, do not push" for 4 h with no CI run at all. Its next_action opens "CI never started at this head (likely a base retarget)".

`src/app/merge_steward_cmd/scheduling_loop.rs`: the loop contract
(docs/scheduling-loop.md). `state_for` maps a row to one `LoopState` (precedence
`merge_group_stalled` (`StuckGroup`) or `merge_group_never_started`
(`GroupNeverStarted`, repair-lane action: check runners and the trigger and
report what blocks them; the steward re-admits the same head; never a
defect-fix dequeue) > `Queued` decision or `queued`/`admitted` > quarantined at
the head > the `blocked_on` table; drafts, unowned and skip-labelled rows get
none; unknown tokens are `tooling`). `classify` applies `TABLE` (start level,
first actor, first deadline, then two more; L1 repair or adversary, L2
`stronger_model`, L3 `coordinator`). `since` = earliest of the
`loop_seen` record at the same state and head, the dwell entry at the head
with the same token kind, the row's `since` (or `merge_group_enqueued_at`,
or the quarantine line's `since=`), else now. Quarantine file: env
`SHIPYARD_REVIEW_QUARANTINE` or machine-global `loop.review_quarantine_file`.
No GitHub reads; `loop_seen` is kept only by applying passes. A head change restarts escalation: `for_row` filters first-sight evidence to times at or after the prior record's `observed_at`, so a stale head-commit date cannot carry level 3 onto a new head.
`src/app/merge_steward_cmd/ready_event.rs`: ready on event
(docs/scheduling-loop.md, "Ready on event"). `runner steward-admit-ready
--repo R --pr N --head SHA [--apply]`, or `shipyard relay` with
`[relay] admit_ready = "apply"` when a verdict or green-check event finds the
PR open, approved at its head, green and unqueued (`relay::pass::became_ready`;
a shadow relay only reports), runs the tick's `mutate_pr_with_recovery` for
that one PR: live gate, final revalidation, `expectedHeadOid`. `--apply` is for
the steward host and its relay only: agents never run it, as they never arm or
enqueue. Only fleet-list repos (`not_fleet_repo`); a ledger rate-limit cooldown
or REST under 300 is `rate_limited` before any read; one attempt per head per
60 s, at least 30 (`merge-steward.ready-events.json`); a report reads the live
gate as a report (`read_head_gate_for_report`, `dry_run`) before `would_admit`,
so it has no side effect: no lock, no attempt record, no `carries.jsonl` line.
A moved head, a non-ready classification, a
non-clear base poison, a paused entry or a pending cancellation is skipped; the ledger lock is tried, never waited on
(`steward_busy`). Under the lock the base's merge groups are read again (a
non-clear reading is `base_poison_not_clear`), and while any flake re-enqueue
receipt in the repository that the tick's breaker sweep has not judged is
stored, whatever its age (the sweep judges every stored receipt; only a prune
removes one), every head is skipped as
`flake_requeue_unswept`: the tick sweeps first
(`flake_requeue::unswept_requeue`). The sweep marks a receipt swept when its
pull request is closed or no longer at the receipted head, so a closed pull
request does not hold the repository for the retention. The tick's own lock now waits up to 30 s
(`acquire_ledger_lock_within`).
`src/app/merge_steward_cmd/merge_group_stall.rs`: for each queue entry
whose `merge_group_heads` sha has no active run of any event in the census,
reads `check_selector::select_checks(.., MergeGroup)`
(`actions/runs?head_sha=&event=merge_group`, then `commits/<sha>/check-runs`
with `filter=all`, up to 10 pages) and `commits/<sha>/statuses`. Runs are the group's own
`merge_group` runs; presence counts owned and foreign check runs (GitHub's
rule is commit, context and app). A failed or incomplete read, a full
statuses page, or an unattributed check run (no suite id or app) named for a
required context makes it unread; no `merge_group` suite sets
`no_group_runs`, which `judge` reports as `NeverStarted` (own token
`merge_group_never_started:<contexts>`, line `merge-group-never-started ...`,
drain-watch kind `merge_group_never_started`, never dequeued) once
`STALL_MINUTES` pass since `enqueued_at`; any check run still
going sets `pending_checks`. `judge`: any run not completed, or
`pending_checks`, is `Running`; required contexts absent (check run or status
from the rule's app) are `Stalled` at once with `doomed` when a failed run
produces one (unless a newer run of the same workflow file concluded
`success`; a cancelled one does not count)
(normalized workflow name or file stem equals the context, or
`[base_health.control_workflows]` names its file), else after
`STALL_MINUTES` (30) since the last run completed. Rows get
`merge_group_stalled:<contexts>`; report `merge_group_stalled.lines` carry
`merge-group-stalled ...` (drain watch kind `merge_group_stalled`).
A required context that reported failure decides first, even while runs are
going (`judge_failed`): a queued group head with an active run gets the light
`read_results` (commit check runs plus statuses, two reads; none under `off`),
a completed one reuses `read_group`'s `results`. When the newest result of a
required context (ruleset and classic protection alike, from the rule's app)
has a failing conclusion (`failure`, `timed_out`, `startup_failure`, status
`error`; not `cancelled` or `action_required`) and none passes, the verdict is
`Failed`. `vet_failed` then keeps it waiting unless the queue groups
`ALLGREEN` (`RepoObservation::merge_queue_grouping`) and
`environment_requeue::live_failure_environment` finds no environment
signature in the failing job's log (a status or an unread log waits). It is doomed (`waits_on: None`, row
`merge_group_stalled:<context>`, dequeued like a stalled doomed group, comment
says the check concluded failing) only when the same context passed on the
group of every entry ahead (positions 1..n-1 all visible and read; the front
entry is never doomed this way); otherwise
`waits_on` names the earliest entry ahead that failed it, has not passed it,
or could not be read, the row keeps its token and gets a next action that is
not "Nothing to do", and the line reads `merge-group-failed ...`. In a
`HEADGREEN` queue `queue_culprit::find` names a possible culprit at the end of
the pass, report only, under `dry-run` and `on`
(`merge-group-suspect ...`, `possible_culprits`): the
entry built on it failed the same context at the same step, the step succeeded
on every entry ahead (a skipped step does not count), no entry further back
satisfied the context or got past it, neither log shows a known outage, and
every entry and answer was read. Do not act on it: its module names the gaps to close first. Doomed and
stalled rows' next action names who removes the entry in this mode (the
steward only under `on`) and never says to push while it is queued (GH006).
A doomed reported failure reads `merge_group_failed:<context>` (loop state
`Queued`) unless the mode is `on`. `decide` re-reads it (`rejudge`, through
`Acts::read_results`) before the act, caps it at one per context per repo in
`REPORTED_FAILURE_WINDOW_MINUTES` (`doomed_group_capped`), and saves an
`intent` receipt (`Acts::save`) and the `queue-removals.jsonl` line before
the dequeue. An ambiguous dispatch remains pending until evidence identifies
its effect; queue absence or a matching manual removal by the shared App does
not attribute it. A directly accepted mutation confirms the dequeue and its
comment is retried until posted. Reconciliation runs before new acts.
`live_failure_environment` returns `Err` when a failing step reads
`NotLocated` (truncated log). `rejudge` refuses unless the newest failing
result's id is `failed.run_id`. The cap counts recent confirmed dequeues
and every unresolved intent. It applies to each context independently and
leaves a missing context eligible when the check suite and workflow evidence
identify a different producer from each reported required failure. An
unresolved intent also fences the same queue entry across group rebuilds. A cap
hit with no other eligible context or an autonomy clamp is reported as
`merge_group_failed:<context>` with a "left to GitHub's ejection" next
action. `settle_intents` releases an ambiguous dispatch only when a complete
timeline and a fresh queue read show the exact entry ID and PR head still
queued at least 30 seconds after durable transport completion. A missing or
unreadable completion time keeps the intent pending. The group SHA may change.
Queue absence, replacement, or unreadable evidence leaves the intent reserved.
`append_void_intent` writes a correlated `defect-fix-void`, which releases
only its own provisional line. On restart, `settle_intents` can release the
reservation from the durable void even if the refusal receipt was never saved.
A saved dequeue receipt produces a correlated `defect-fix-confirmed` row
in the shared removal ledger. The steward retries an unpublished confirmation
on restart. Admission and `shipyard who` honor a later confirmation for the
same repository, PR, head, and intent, including with `--ledger` and
`--state-dir` overrides. A later correlated void still retracts the intent.
A local spawn failure is definitive when the transport knows the command did
not start.
`[merge_queue] dequeue_doomed_groups` (`EjectionGuards::dequeue_doomed_groups`,
default dry-run with a merge queue, typo keeps dry-run in
`dequeue_doomed_groups_error`): `decide` dequeues doomed entries only, after a
guarded read verifies the PR head, queue entry, and current required check
and App binding. An absent context requires the same full set of required
check and App bindings used to decide whether its producer was independent.
The guard rereads the group's checks, statuses, and workflow runs without
caches. The context must remain absent, with the same independent failed
producer and run attempt. The guard also checks for active workflow runs
across all events on the group SHA before its final queue read.
A reported failure also requires live `ALLGREEN` grouping,
a fresh result, and the same queue prefix. Each path checks the entry identity
again after its policy and result reads, then calls the shared guarded dequeue
writer (audit `defect-fix`). GitHub
takes the PR node ID, so a replacement can still be removed after the final
read. The returned entry ID must match before the steward saves a confirmed
receipt. A saved receipt is shown as confirmation for the current queue row
only when a fresh read matches the receipt's entry ID, PR head, and group.
`retry_comments` works from the saved receipt after restart. See the
[operator guide](../../docs/automated-draining.md) for the retry rules.
`defect_fix_removals.rs`: reads the ghapp queue-removal guard's ledger
(`$GHAPP_QUEUE_REMOVAL_LOG`, else `$XDG_STATE_HOME/shipyard/queue-removals.jsonl`;
`targets[{repo,pr,head}]`) once per pass into `StallPass.defect_fix`, from
this host and from every `ssh` host in the machine host table (`read_fleet`,
hosts in parallel with `shipyard who`'s reader, 20 s each), since the guard
writes on the host that dequeued while the steward may run elsewhere. A
remote answer must carry its marker lines and end marker, or it is an error,
never "no removals". Each row's `host` is set to the source that served it
(`local` or the ssh target). A `defect-fix` removal of the exact head
refuses `mutate_pr_with_recovery` for `ArmMergeQueue` (census head before any
read, live head after revalidation) and drops the row from the native-arm
backstop's reports; confirmed rows read `defect_fix_removed:<reason>`, actor repair. An
unresolved intent reads `defect_fix_removal_pending` and keeps admission
held for the steward. `shipyard who` also accepts a matching receipt from
that host's default steward ledger, read in the same ssh answer. Both
appenders lock the removal log and repair a torn final line before writing
the next record.
Rows never expire; a new head clears one, and a mistaken row is cleared by
deleting its line on the host the refusal names (`from <host>`).
A missing local file retains cached local removals as an unreadable source;
an explicitly readable empty file clears them. Directories and dangling
symlinks are unreadable, never empty ledgers. Applying ready events persist
the removal cache and per-source read times just as ticks do.
A source that cannot be read keeps its own cached
rows in `StewardLedger.removal_ledger` (per source; the others' rows are this
pass's), keeps `error` set and does not advance `last_good_at`; for as long
as the error lasts (no time limit), a head with a non-merge queue removal
after the oldest last good read of an unread source, or any such removal
when that source was never read, is held (`defect_fix_ledger_unjudged`, one
queue-state read). The doomed-group dequeue appends its own line.
`src/app/merge_steward_cmd/poison_pause.rs` adds a queue pause behind its
own key, `[base_health] merge_group_pause` (default `dry-run`: reports
`would_pause` and removes nothing; it removes entries only when it and the
hold are both `on`). A paused entry is one the steward admitted (`Queued`)
and that is not a candidate fix; it is dequeued on the audited internal path
(`PAUSE_AUDIT`, a steward removal, so it never counts toward the ejection
cap) and its place is kept in the ledger's `poison_paused`. Entries are
admitted first, in queue order, through `pass_budget::processing_order` only
after a merge group passes that context (`MergeGroupHealth::Clear.passed`) or
the hold is `off`; until then normal admission skips them too
(`paused_awaiting_pass`), so a stale streak or an unread history never
refills a still-broken base. A head that passes the context after the newest failing
group while two or more open heads fail it (`passing_head_fixes`) is a
measured candidate (never one that rode a failing group): exempt from the
pause and admitted plainly, never fast-tracked or jumped. With no fix named, `route_root_cause` opens one
marker-keyed tracking issue per context (`<!-- shipyard-base-poison: `,
receipts in `<state>/base-health/poison-issues.jsonl`, failures back off 30
min) and lists it first in the reviewer priority file. Every rule is
measured in `shadow_ledger.rs` (`<state>/base-health/shadow-open.json` and
`shadow-ended.jsonl`; reported under `repos[].base_poison.shadow`): episodes
per rule (`streak`, and `strict` = the two newest groups failed with the same
first error line), each labelled by a PR-free control: when a context starts
failing, the workflow named for it in `[base_health.control_workflows]`
(context = "workflow.yml", cheap checks only) is dispatched once on the base
branch, and that run's verdict for the context on the base tip makes the
episode true (failed without any pull request) or false (passed). No control,
or none within 6 h, leaves it unlabelled and out of the gate. The promotion
`gate` per rule needs >= 10 control-labelled episodes and >= 14 days,
precision >= 0.9 and false-fire PR-minutes below savings. In shadow
(`merge_group_hold` not `on`) the root-cause route only reports what it
would open. Replayed over 2026-11-04..11
the `streak` rule was right in 2 of 12 Pulp episodes and 0-1 of 10 Vellum
ones, which is why every act here starts in shadow.

Fix-first (`src/base_health/fix_first.rs`): the streak alone no longer holds,
pauses, fast-tracks or jumps. `observe` reads the base tip's own runs of each
poisoned context (`commits/<base>/check-runs?check_name=...&filter=all`, one
`GET` per poisoned context, only while the streak fires; app pin honoured);
`RepoPoison::confirmed_contexts` keeps those whose newest tip verdict failed
(`judge_tip`; `red_since` = completion of the first failure after the last
passing verdict). Only a confirmed context yields `Hold`, `Pause`, a jump, or the
review/root-cause fast-track; an unread tip confirms nothing, and a green tip
lifts holds and restores paused entries in the same pass
(`RepoPoison::tip_green_for`). With nothing confirmed, admission returns
`Proceed` for every PR, named fix or not. Under a confirmed context, admission exempts
only `RepoPoison::covering`: heads that passed every confirmed context after
`red_since` (`fix_first::passed_after`, intersected across contexts; a
confirmed context with no `red_since` empties it). A named fix outside it is
held. The pause keeps only `covering` while a context is confirmed
(`candidates` and named fixes exempt only when nothing is confirmed, where
nothing is paused). Coverage reads each context through its required rule's
app id. `base-health --act`'s merge-group advice also requires every
poisoned context red on the tip, read with the required app id. A pass with
an unread tip keeps open `tip_red` episodes open and marks them `partial`;
the gate and `fix_first_score` count partial episodes but never use them as
evidence. `green_head_fix` names the fix from the census
with no read: not draft, approval status successful at the head, every
confirmed context's selected check green with `observed_at > red_since`, never a PR
that rode a failing group. `fix_first::pick` names it only when it is the
sole candidate or the sole one labelled `main-red-fix`/`fixes-main`; the
base-poison and drain paths also name any PR carrying `shipyard:unblock`,
`main-red-fix` or `fixes-main` as a fix (`queue_drain::fix_evidence`);
otherwise `GreenHead::Ambiguous`: none jumped or held, all added to
`candidates` (admitted plainly, never paused), `fix_ambiguity` reported.
`RepoPoison::partial` reports an unread tip or fix listing and the shadow
ledger marks the episode `partial`. Its evidence starts `green head` and `choose_fix` ranks it
label 0, detector 1, green head 2, text 3. The shadow ledger adds rule
`tip_red`, records `fix_picks` per pass and `fixed_by` from
`MergeGroupHealth::Clear.passed_by` (the newest passing group's PRs) when an
episode ends, and reports `fix_first_score`. `shipyard base-health --replay
FILE` replays `ReplayEpisode` facts offline; the 2026-11-13 Vellum and Pulp
episodes are fixtures under `tests/fixtures/base_health/`.

Red-base triage acts (`BasePoisonPolicy.acts`, `TriageActs`: `reorder_fix`,
`cancel_orphaned_groups`, `reenqueue_red_base_ejections`; each `off |
dry-run | on`, default dry-run with a merge queue; a typo falls back to
dry-run). Confirmation also accepts red everywhere
(`fix_first::confirmed_since`: tip red, or a `red_everywhere` episode on the
check that began strictly after the tip's newest verdict, which must be known;
unread tip or no verdict never; a red tip without `red_since` reads
`MAX_UTC`, never the episode start), so
`base_poison::observe` now runs after `red_everywhere::observe` and takes
`Pass::checks_first_seen`. `fix_reorder.rs`: queued fix at position > 1, in `covering`, on a pass
with no `partial()`,
`base_health_cmd::jump(.., Some(census head))` under the PR mutation guard,
`JumpDecision` per episode (`<context>@<red_since>`) in
`base-health/fix-reorders.jsonl`, failures retried. `orphan_groups.rs`:
suspects = unfinished `merge_group` runs on `gh-readonly-queue/<base>/`
whose head is no `merge_group_heads` value; `git/ref/heads/<branch>` read
per suspect branch, only `HTTP 404` cancels (run mutation guard), receipts
in `base-health/orphan-cancels.jsonl`. `red_base_ejections.rs`: ledger
`red_base_ejections` (`repo@base`) records group PRs at their census head
while confirmed (window from `red_since - 2h`), closes the window when
`tip_green_for` or a passing group, on a pass with no `partial()` and no
confirmed context, then `excused_queue` (called in
`evaluate_head_gate_with` after `without_steward_removals`) drops the head's
in-window `failed_checks` removals when the latest removal is one; dropped
on re-enqueue, head move, close or 48 h.

### The endpoint that lies by omission

`GET /repos/{o}/{r}/branches/{b}/protection` has **no merge-queue field at
all**. A repository with an actively enforcing queue answers that call with a
clean `200 OK` whose every field is accurate and whose omission is total. It
does not return `false`; it is silent, and silence reads as `false` to anybody
who only asks there. The cost of that reading is concrete: an agent
hand-rebased a 38-pull-request backlog one at a time on a repository whose
`ALLGREEN` queue had been batching five at a time all along.

So branch protection is modelled as a surface that **cannot vote**:
`SurfaceOutcome::Inexpressible`, printed as `cannot-say`. The queue comes from
`GET /repos/{o}/{r}/rulesets` plus a **per-ruleset detail call** — the list
carries no `rules` array, so the list alone can never find a queue however
carefully you read it — corroborated against GraphQL
`repository.mergeQueue(branch:)`.

Three traps in that read:

- **A failed detail call unreads the whole surface.** The rule that matters may
  be in exactly the ruleset that 502'd, so a partial ruleset read is `Unknown`,
  not `Absent`.
- **`~DEFAULT_BRANCH` needs the default branch to resolve**, which is why the
  GraphQL query fetches `defaultBranchRef` alongside the queue. An unresolvable
  alias is treated as covering: over-including reports a queue that may not
  apply to an unusual base, under-including hides a live one, and only the
  second costs a session.
- **GraphQL reports `checkResponseTimeout` in seconds** while the rulesets API
  and the web UI use minutes. It is normalized to minutes rather than printed
  in a unit the reader has to convert.

### Combination is fail-closed

Any voting surface finds a queue → `Present`, with the disagreement printed
rather than resolved silently. Otherwise any voting surface unreadable →
`Unknown`. Otherwise, and only otherwise, `Absent`. **One readable surface
finding nothing does not license absence while another is blind** — that
asymmetry is the whole design, because the expensive error here is the false
negative, not the false positive.

### Placement comes from the job, never from `runs-on:`

`runs-on:` is a request. It is routinely `fromJSON(vars.X_RUNS_ON_JSON)`, whose
value is not in the workflow file, and even a literal only says what was asked
for. `runner_name` / `runner_group_name` on a completed job say what answered.

- A hosted runner is `GitHub Actions <n>` in group `GitHub Actions`. Everything
  else with a runner identity is self-hosted — including hosted *larger*
  runners' custom groups, which is why the name prefix is checked as well as
  the group.
- **A skipped job carries `runner_name: null`**, and on a conditional-heavy
  workflow most jobs in any run are skipped. Those are `no_evidence`, never a
  placement — and "a job with this name was found but never executed" is
  reported distinctly from "no job with this name", because only the first
  tells you the context name is right.
- A required `pull_request` context posts on a **pull request head**, not on the
  base branch head, which carries `push`-event checks instead. So the run that
  produced a context is found from open pull-request heads'
  `commits/{sha}/check-runs`, up to three candidate runs per context
  (interleaved, so every context gets a first attempt before any gets a
  second), with the recent-completed-runs sweep as a bounded fallback. More
  than one candidate is needed because a context is routinely *satisfied* by a
  skipped job, and one candidate would report such a gate as unplaceable even
  though it runs on every other pull request in the backlog.
- The run id is taken from the `/actions/runs/<id>/` segment of a check run's
  `html_url` and the trailing `/job/<id>` is deliberately ignored: handing the
  jobs endpoint something that is not an Actions job id returns a coherent,
  wrong answer rather than an error.

### Tests are paired, and the negative cell is the load-bearing one

`src/landing/tests.rs` carries a `protection_only_queue_verdict` reference
implementation — the shortcut that ships by default, because branch protection
is the endpoint everybody reaches for first. The real-world fixture asserts
both that `determine_queue` reports the queue **and** that the shortcut,
handed the identical payload, answers `absent`. A test that has never been run
against a wrong implementation has not been shown to be capable of failing.

### Durable safe-merge accounting

`metrics import merge-receipt` accepts only `shipyard-merge-receipt/v1` records
with an exact validated head, non-empty required-check provenance, and a
format-validated gate-receipt SHA-256. Scorecards derive safe-merge counts and wasted
compute from those receipts and exact repo/PR joins; PR counts and GitHub
`merged_at` fields are not substitutes. Missing joined job evidence is
`partial` or `unavailable`, never a zero-cost merge, and an `unavailable` row
has no value. Wasted compute per change counts every failed or cancelled job of
the merged pull request, earlier pushes included; duplicate receipts for one
head count once. Waste is matched by PR number, so
merge-group runs are not counted, and it is not limited to the scorecard window.
The producer handoff reader matches the legacy `project` key case-insensitively,
because older metrics rows may preserve repository casing while current export
normalizes it.

### Repeated-work cost

`shipyard metrics repeated-work-cost` is read-only shadow accounting. Its
`duration_ms` is measured superseded-job runtime from the authenticated queue
timing table, bounded by `--since`, counted once per distinct superseded job
with excluded and unmatched coverage visible. It never changes queue or merge
authority.
The baseline window must be positive: `--since 0d` and `--since=-1d`
exit with invalid-input code 5. Timing joins require the case-sensitive `sy-`
prefix and no slash or backslash, even when an excluded ID has a timing row.
Excluded IDs remain observations with unknown duration, never zero runtime.

### Prospective baseline pass history

`collect_baseline.py` records controller-observed pass attempts in a locked,
atomic sidecar. Readiness requires observed continuity; historical activity
counts and status-only runs must not be used to manufacture prospective
coverage. Sidecars are keyed by repository, source identity, cadence, and
configuration so changing collection policy cannot mix incompatible history.
Provider reads retry only recognized transport failures with bounded backoff
(default: two retries, three attempts). stderr takes precedence over stdout;
configuration fields such as `timeout_seconds` and `deadline` in structured
output are not transport errors. With no stderr, a recognized stdout transport
diagnostic remains retryable;
authentication, schema, malformed-data, and receipt-handoff failures stay
terminal. Use `--provider-retries` and
`--provider-retry-delay-seconds` only to tune that explicit bounded policy.

The separate baseline status file retains at most 14 days and 1,024 diagnostic
observations by default. `--state-retention-days` and
`--state-max-observations` accept positive integers to change those limits;
raise both when retaining a longer, frequent collection history. Every status
write trims expired/oldest observations after validating existing timestamps,
including status-only writes. Malformed state refuses replacement. State
identity and project/repository scope are checked before any provider
import or pass-history write in either mode. Provider failures after valid
preflight still record failed prospective passes. The legacy
activity/collection counters describe retained observations, as labeled by
`observation_retention.counter_scope`; they never establish readiness.
Retention leaves the baseline start and authoritative pass history unchanged.
Omitting `--collect` skips this collector's provider imports, not all built-in
Shipyard telemetry.
# Local Rust gate placement

## Pull request size norm

`shipyard ship` checks size before target preparation and claim fencing. It uses
the existing PR's actual base, fetches missing refs and pins all reads to commits.
Unavailable comparisons or identity drift refuse as `unverified-size`. JSON
`needs-split` (exit 2) reports `changed_lines` and either `refusal_threshold` or
`changed_files` plus `file_limit`; the line result wins when both limits trip.

`shipyard pr` counts substantive changed lines against the base, excluding generated files, lockfiles, vendored paths, fixtures, and version files, plus any `[pr.size] exclude_globs` in `.shipyard/config.toml` (configured globs add to the built-in exclusions and never replace them). Over 400 counted lines it warns with the measured first-review HOLD rates and suggests a stack. Over 1,000 counted lines, or over the reviewer packet's 150 changed files, it refuses to open the pull request (exit 2) unless the repository is listed in `[pr.size] exempt_repositories`; a stack slice opened with `--stacked-on` names its parent's head branch as `--base`, so only the slice's own lines count against the same limit. Thresholds come from `[pr.size] warn_threshold` and `refuse_threshold` only; no flag or environment variable bypasses the refusal. The policy comes from the machine-global config and `.shipyard/config.toml` at `origin/<base>`; the branch's own copy and the local overlay are ignored (a differing `[pr.size]` prints a warning). `shipyard pr-size [--base <b>] [--stack-base <pr>]` runs the same check alone. A refusal after `--fold` puts the branch back at its pre-fold commit, and a diff that cannot be counted refuses rather than opening the pull request. The count and the active thresholds are printed in the pull request body. The guard also reports the lines it excludes under base-declared `[review] generated_paths`, which name one exact `path` or a whole `dir`; an index listed in `[review] generated_index_inputs` may gain new JSON entries without voiding them. See [Generated paths](../../docs/generated-paths.md) for the schema and voiding rules.

The `Verify generated changelog` step of `Test macOS ARM64` checks a changed
`CHANGELOG.md` against the tag history and the published GitHub releases.
This repository declares `CHANGELOG.md` as generated, so pull request size
counts the release bot's non-generated lines.

The pre-push hook selects the repository-pinned Rust channel on the current
host. Any fleet host with that channel plus rustfmt and clippy may run local
formatting and lint gates; m1 is a fallback, not a universal gate. Local gates
do not grant merge authority: GitHub CI, branch protection, and the configured
Shipyard mutation machine remain authoritative.



### Durable reviewer handoff

Shipyard's reviewer handoff is generic across repository landing models. Each
claim names the exact PR head and a monotonic epoch; only the current unexpired
claim can publish a counted verdict. The standby reviewer is failover capacity,
not a second approval. A changed head, revoked claim, or expired deadline
requires a fresh claim. Landing still follows the repository adapter: native
merge queues are admitted through their queue, while serial repositories keep
their guarded path.

## Pulp feeder provenance recovery

When the steward reports `ghapp: exact repository provenance is required`, this is a
Shipyard invocation defect, not an empty queue or a GitHub authorization verdict.
The steward must scope its GitHub client to the explicit repository so the
authenticated `ghapp` wrapper receives `GH_REPO=OWNER/REPO`; do not add a
`--repo` flag to native `gh api graphql`, which does not support that flag.
Verify with a bounded
`shipyard --json runner steward --repo OWNER/REPO --base main --arm-unqueued` dry run;
an empty `prs` list with a repository error is failure, not a healthy idle feeder.
The collector is report-only by default; callers that gate an optimization may
pass `--require-ready`, which writes the same state and status first and then
returns exit 3 unless `optimization_eligible` is true. Keep the scheduled
collector without that flag so collection continues while the baseline grows.
In JSON, `baseline.exit` is the existing report-completeness field and
`baseline.gate_exit` is the opt-in process exit.

## Duplicate check recency

When a required context has several observations (reruns), same-surface selectors order identified terminal observations by monotonic ID and order ID-less observations by timestamp. For a cancellation paired with a success, the steward uses the observation timestamp so a later successful rerun can replace an interrupted one; a terminal failure always outranks cancellation. The steward keeps identified and ID-less groups separate so an ID-less pending or failure cannot let a lower-ID success hide a higher-ID failure. Cross-surface winners fail closed: any non-green evidence outranks green evidence. Other selectors must document any different interruption policy at their own seam.

## Transient check observation failures

Current-head check-run and commit-status GETs without a caller deadline get
three attempts total for HTTP 500/502/503/504, with 250 ms and 500 ms backoff.
A persistent outage still refuses admission; auth, rate-limit and payload
validation failures are not retried. Deadline-bound observations retain their
existing deadline. An enqueue mutation returning HTTP 502 has an unknown
outcome: read back the live queue before reconciliation; these read retries do
not authorize repeating an enqueue.

The PR owner marker (`<!-- shipyard-owner: ... sid=<id> ... -->`) writes the
session id as `sid=`, never `session=`: the ghapp stamp guard refuses any body
comment containing the word "session" as a possible reviewer stamp. Readers
still accept the legacy `session=` key.

### Push keeps the SSH connection alive during the pre-push hook

`shipyard pr` and `shipyard ship` push with `ServerAliveInterval=30` and
`ServerAliveCountMax=10` appended to `GIT_SSH_COMMAND` or `core.sshCommand`
(extended, never replaced), so a long pre-push hook does not drop the
connection. HTTPS remotes are unaffected.

### Carried-commit overlap is judged by verdict, never by ancestry

When two PRs share commits, the steward clears the earlier PR's overlap only
while the later PR's listed head is approved with no HOLD, or once the shared
commits are on the base. A later PR whose head merely contains the earlier
head gets no shortcut: ancestry cannot say which PR introduced a shared commit.

## Work-item status

`shipyard supervise status` reads the local work-item store and lists each
item's repository, owner, state, age since registration, and next action.
Use `shipyard supervise status --json` for the stored records, including the
committed head and lease timestamps. Both forms leave work items and leases
untouched.

## Release-readiness canary

`[release.canary]` in a repo's `.shipyard/config.toml` opts it into a daily,
read-only rehearsal of the next release (`shipyard release-canary run`): the
configured `command` (`{next_version}` / `{next_tag}` placeholders) runs on a
clean clone of `main`; a failure opens or edits one `release canary: vX.Y.Z
would fail` issue and a later pass closes it. The steward tick runs it daily per
fleet repo. Full config and exit codes are in the `ci` skill.

## SHA-256 repositories

New repositories may use SHA-256 object IDs (64 hex characters); existing ones stay SHA-1. Every Shipyard command that takes or prints a commit ID accepts both lengths, and the helper scripts it installs (`git_object_id.py`) are copied next to every script that imports them. Pass full IDs; a 41–63 character value is rejected rather than treated as an abbreviation of a 64-character ID.

## Skill-sync gotcha

Changes to Shipyard steward behavior must carry this note or a reviewed skill-sync exception so the version-and-skill gate records the operational impact.

Landing alarms persist their alert receipts before relay delivery and record successful delivery in the flow-monitor ledger. The evaluator requires the `landing` section so queue ejections, queued drafts, and unmoved bases remain visible across passes.

Kept-repair tests build a real repository and store through one helper before
calling repair logic, so each test exercises the same persistence and remote
setup.

Solo-entry holds keep a queued merge-group entry while required checks are
pending or successful. The steward may dequeue it at the hold limit only after
a required check is red, and it stops re-enqueueing after the configured
attempt cap.

The pre-gate PR size command reports `needs-split` for an over-limit diff and
returns a refusal exit code. Relay sentinel classification keeps approved PRs
with failed, cancelled, timed-out, or action-required checks in the repair
queue so a stale approval cannot hide a red check.

The durable owner-request work queue is exposed through `shipyard work add`,
`list`, `claim`, and `done`. Keep its records in the supervisor's durable
store, require requester, repository, acceptance, owner, next action, and
deadline fields, and retain the no-owner-after-30-minutes check when changing
the intake surface.

The relay stall sentinel identifies candidate surfaces from `cmux tree`, then
reads each candidate's current `cmux read-screen` output before classifying a
stall. Keep per-host read budgets bounded so a slow SSH route cannot starve
other configured hosts, and resolve a bare `PR N` only when the surface has one
configured repository.

The steward's duplicate selector uses ID order for identified same-surface rows, timestamp groups for ID-less rows, and fail-closed cross-surface outcomes.

The opt-in target tests in `src/app/ship_cmd/opt_in_target_tests.rs` assert the
CI stack size supplied by `.cargo/config.toml`. Keep the assertion and the
`RUST_MIN_STACK` value aligned when changing either file; `force = true` keeps
an exported environment value from overriding the CI setting.

Since 2026-11-13 a generic `src/` change needs a note in this skill only (not
also in `ci`), while generic `docs/` and `planning/` changes need no skill
note. Path matches are additive: the explicit `src/changelog.rs` and
`src/app/changelog_cmd.rs` paths remain mapped to `changelog` as well, and
explicit paths mapped to another skill, such as the external-contributor
review documents, remain governed by that mapping. `scripts/skill_path_map.json`
is the map.

### Review event trigger integrity

Repositories using the permissionless review trigger can pin the trusted
Git blob with `REVIEW_VERDICT_TRIGGER_BLOB` in the default branch's verdict
step. This blocks approval if the head removes or changes the trigger,
including when approval arrives through a comment. Use the exact reviewed
100644 file from the default branch. Hold admission through activation
and rotation until all open heads have fresh pinned verdicts. See the [activation and rotation
procedure](../../docs/review-verdict-status.md#pin-the-review-trigger).

### `governance onboard`

On an unprotected bootstrap branch, the expected GitHub `Branch not protected`
404 response is treated as an absent check configuration; other 404 and
credential responses remain errors.

The rendered review-verdict workflow includes the reviewed trigger blob
identifier so a generated onboarding PR cannot silently drop trigger-integrity
protection.

`shipyard governance onboard --repo OWNER/NAME` prints a read-only plan and
exits 9 if a GitHub read fails.
An absent contents file is accepted when `ghapp` returns GitHub's exact
not-found response; credential failures and other unreadable responses still
stop the plan.

Add `--apply --through preflight` to check an owned fleet repo before writing.
Apply uses `ghapp`, also checks `ghread` access for Generous-Corp, and takes the
steward lock under a 30-minute deadline. The stop is required. Use `pr` to open
or reuse the unarmed PR with the two review-verdict workflows and the Shipyard
config changes. Use `approved` to wait for an independent stamped approval on
that head, or `green` to also verify the rendered bytes, required checks, and
mergeability. `merged` can merge that exact head. Enrollment is a separate step.

A working required `review-verdict` workflow uses ordinary steward admission.
Bootstrap can set aside only the Actions-bound `review-verdict` check when the
workflow is missing or cannot start. All other required checks still apply.

## In-process steward reads (`src/github_read`)

With `[github.reads] transport = "inproc"`, the steward answers `gh api` reads
in the Shipyard process. Besides plain `api repos/...` reads this covers
`--paginate --jq`, `--jq` on one page, and `--paginate --slurp`, with output
byte-identical to `gh`: pages follow `Link: rel="next"` (a URL outside the API
root is never followed), `--paginate` adds `per_page=100` when the query names
no size, and a page revalidated as 304 with no next link is re-read in full. Only the
steward's own `--jq` projections are evaluated (`ALLOWED_FILTERS` in
`jq.rs`); any other filter, a bare `--paginate`, `-H`, an error page, or output
that cannot be matched exactly (floats, integers above 2^53, an error inside
`//`) runs through `gh` unchanged. A new filter needs an entry in the list and
a recorded `gh` comparison in `fixtures/gh_paged_commits.json`, or in
`fixtures/gh_trusted_signal.json` for the approval readers, whose tests refuse a
`--jq` string that is not in the list.

Reads the in-process reader does not answer still go through the `ghapp`
wrapper, which costs about 1.8 s a call against about 0.27 s for native `gh`.
The runner pass pins one App installation token once and sends reads that
`github_read::argv::classify` accepts (GET REST, GraphQL without a mutation or
subscription) to the trusted native `gh` with that token in `GH_TOKEN`. Writes,
mutations and anything unclassified stay on `ghapp`, and a failed token pin
leaves the whole pass on the wrapper. A read whose native `gh` then fails is
not retried through `ghapp`. The pass summary reports wrapper and native read
and write counts with elapsed seconds; the native count comes from
classification, so a read that fell back to the wrapper before spawning is
counted as native.
# Silent PR stall classifier

The steward tick includes a shadow-first `stall_classifier` pass. It reads the
tick JSON and local ledgers only, reports one row per stalled PR, and adds a
`stalls=<class>:<count>,...` field to the tick summary. The supported classes are
quarantine false positives and long quarantines, abandoned or unnoticed HOLDs,
unowned red CI, HOLD loops, merged stack bases, and unruled tiebreaks (`tiebreak_unruled`:
relay-only, reported beside the PR's own stall and never a repair dispatch). Actions default to `shadow`;
an explicit `SHIPYARD_STALL_CLASSIFIER_<CLASS>=apply` records a repair dispatch
locally. The classifier never runs PR code or performs admission, review, queue,
merge or verdict writes. See `docs/stall-classifier.md`.

# The verdict session stamp uses the system host name

`ghapp` and `ghapp_verdict_session_stamp.py` always read the posting host from
the system host name and shorten it at the first dot. No environment variable
can select the host used for approval validation; tests mock the hostname
lookup in process when they need a portable value.

# Unit tests never touch the machine's state or guards directory

A unit test resolves the guards directory and the protected state directory
under the test home (`SHIPYARD_TEST_HOME`, or the `HOME` of a probe it spawns),
never the machine's real `~/.config/shipyard`. The writer-domain lease reads the
state directory a test injects with `with_test_state_dir`, so a test that takes
a lease does not wait on the real queue lock. A test that spawns a probe sets
both `HOME` and `SHIPYARD_TEST_HOME`, because the guards directory follows the
test home when one is set.

## `cargo run` in CI needs `--bin shipyard`

The package builds two binaries (`shipyard` and `shipyard-workstream-provider`) and sets no
`default-run`, so a bare `cargo run -- <args>` exits 101 with "could not determine which binary
to run". The pull-request size step in `.github/workflows/ci.yml` therefore runs
`cargo run --quiet --locked --bin shipyard -- pr-size --base main`; any new CI step that runs the
CLI through cargo must name the binary the same way.

# Fleet sessions: `shipyard session` and `fleet-report --sessions`

`shipyard session beat|list|prune` keeps one heartbeat file per agent session
under `sessions/` in the state directory; `beat` takes an id of letters, digits,
`.`, `_` and `-` because the id becomes the file name. `fleet-report --sessions`
adds a Sessions table, merging local records with those read over `ssh` from the
hosts file; a host that does not answer within 5 seconds is listed as
`UNREACHABLE`, never omitted. `fleet-report --release-orphans` runs
`shipyard owner release` for a session that holds a PR and has been silent for
45 minutes, then marks it `ORPHANED`, so a second pass releases nothing. `prune`
removes only records that are stopped or orphaned, or that carry no status.

# Optional local model: `shipyard consult`

`shipyard consult --use <name> --prompt ...` asks an OpenAI-compatible endpoint for advisory JSON. A use is on only when `[local_model.uses]` sets it to `shadow`; any other value, including a typo, is off. The endpoint must be a plain `http://` loopback address, so a repository config cannot send prompts off the machine. Every failure abstains with a logged reason, and the answer never gates, merges, retries or posts. Details: `docs/local-model.md`.

Testing it: a fake loopback server must read each whole request before it replies (`read_request` in `src/local_model.rs`); replying after one `read()` can close the connection while the client is still sending, which the client reports as a failed request and abstains. Tests that use `fake_openai_server` give the client `FAKE_SERVER_TIMEOUT` (30 s), not a production-sized timeout, so a stalled CI host does not read as an abstain.

# The failure breaker counts a signatureless step per pull request

An ejection whose failing step names no test and prints no environment signature is counted under `check: step <name>` with the pull request in the breaker key, so a recurring compile or lint break on one pull request trips the count rules. Unrelated pull requests failing the same step never share a key, so the 3-PR rule cannot open on them. An ejection that mixes signed and signatureless steps stays uncounted.

# Post-tag docs sync scopes its GitHub token to API calls

The post-tag release-bot hook routes its handoff pull-request lookup through the configured GitHub client. The client sets `GH_TOKEN` only on the `gh api` child process, so the docs command and Git commands do not inherit the release App token.

# Baseline provider retries are bounded

The baseline collector retries recognized GitHub and TartCI transport failures
with a finite exponential backoff. Authentication helper timeouts count as
transport failures only when the helper reports a timeout. Empty merge-receipt
stores produce an `empty` health record and a zero exit, so a fresh producer
does not create a recurring launchd failure.

# Test-cache result store and `test record`

`shipyard test record <unit> --result pass|fail --attempts N --context branch|merge-group|pull-request` files one `shipyard-test-result/v1` record under `keys/<digest>/` in the store, keyed by the same digest `test explain` prints. The record carries a derived `flaky` flag (more than one attempt), the commit, `tree_clean` and `fork`, because a later judge decides reuse from those fields and never from the file's age or name. A unit that must run has no key and records nothing. The store is append-only; `--prune-days` removes only old records. Nothing reads the store to skip work yet. Details: `docs/test-cache.md`.

# Test-cache trust judge and `test plan`

`shipyard test plan` judges each unit's recorded results with `test_cache::trust::judge`: only a single-attempt pass from a clean tree, outside forks and pull-request runs, whose commit is an ancestor of `origin/main` and is under 24 hours old, counts. Flaky or conflicting history under one key refuses reuse. The command is shadow only (`decision` is always `run`); a class set to `enforce` is reported as `withheld`. Details: `docs/test-cache.md`.

## Release priority on the local Macs

CI splits its test matrix. Pull request rows that target a self-hosted runner run
in `test-release-pool`, which `needs` an advisory hosted `release-priority` job;
every other row runs in `test` and never waits. The job waits (at most 20
minutes, fail-open) while the current attempt of a Release run has a Mac job
still queued, so new PR jobs stop taking the runners a release is waiting for.
A failed or skipped gate never skips the test. Details are in
`skills/ci/SKILL.md` ("PR macOS jobs yield to a waiting Release").

# Worktree classifier (`src/worktree_reap`)

`worktree_reap::decide` classifies one checkout from facts a caller gathered; it runs no process and reads no repository. Any fact that is missing or malformed (an unreadable remote, a status row that does not parse, a worktree-list record that is truncated or duplicated) keeps the tree `Active`. A landed tree needs only 6 hours idle; orphaned work needs 2 days. A clone is landed only with no unpushed branches, no stash and no borrowers. Nothing removes a tree yet.

# Test-cache `test backtest`

`shipyard test backtest` replays a result store through the trust judge, judging each record against only earlier ones, and counts failed runs the judge would have hidden (`would_skip_failed`). It is a simulation against present-day `origin/main`, pooled across classes, so it reports counts and the 3/n bound (clamped to 1) as advisory and always withholds graduation. Unknown ancestry or a missing protected ref is an error, never "nothing landed". Details: `docs/test-cache.md`.

### Park a goal on a dependency

Use `shipyard wait-for --pr OWNER/REPO#NUMBER --state merged --resume "Continue the release" --notify SURFACE`
and keep the returned wait ID. Use `--state actionable` for a PR that needs
attention, `--state closed` for either PR closure or merge, `--issue OWNER/REPO#NUMBER
--state closed` for issue closure, or `--release OWNER/REPO@TAG` for publication.
`--state left-queue` ends when a queued PR merges, closes or is ejected, and says
which. `--checks OWNER/REPO#NUMBER@FULL_SHA` ends when no check on that head is
running, and names the failed ones; a pending review gate does not hold it.
`--run OWNER/REPO@RUN_ID` ends when that workflow run completes.
Run `shipyard waits --surface SURFACE` to see open waits. They are kept in
`wait-registry-v2.json`. "The waits are now in wait-registry-v2.json" means that this
binary or relay is older than the installed one: restart it.

Run `shipyard agent register --surface SURFACE --goal "TEXT"` when starting a
goal. Before ending a blocked turn, name a gate ticket, wait ID, or the issue
holding the owner-decision ask. Keep working on independent items. The Shipyard
daemon on the registering host checks open waits every 2 minutes, with no relay needed,
and sends resume or blocker guidance through cmux. A wake that
could not be sent is retried, and the repository's lead gets it when the session is
gone. After its budget, 24 hours by default, a wait ends and the session is told so.
When this host's `wait-registry-v2.json` cannot be read or written, no wait fires: the
error is on the daemon's stderr, and in `wait-watch.json` next to it when that can be
written. Every lead on the host is told after 10 minutes.

# Merge-only approval carry

`head_approval` may carry an APPROVE verdict across a base merge when the reviewed
head is an ancestor, the PR diffs have the same `git patch-id --stable`, and
the blob or clean merge-tree proof passes. The carry receipt records both heads
and the SHA-256 digest of each PR diff for audit. A HOLD or excluded path
prevents carry.
`auto_merge.merge_carry` is enabled by default. A repository can set it to `false`.

# Repair push ownership

Repair and drain-operator lanes always check live claims before pushing, even
with the optional claim fence off. Unreadable claims refuse a repair push.
The pre-push hook reads again after the caller's preflight; an unchanged local
head is not evidence that the remote claim stayed unchanged.

# Durable lane intake

Run `shipyard work submit-lane --lane /absolute/lane` after committing the clone
in that directory. Intake validates `lane-result.json`, stores the exact head,
tree, base and PR body, and retains the commit under a local pending ref.
`shipyard work list --json` shows the durable record. Retrying the same input
returns the same record; conflicting metadata is refused.

Lane custody has no expiring agent lease. Generic claim and completion commands
cannot release it. Intake does not run gates, push, open a PR, or establish a
remote repair claim. The existing host finisher remains required for publication.
The recorded gate command is untrusted metadata and must not be executed as policy.

Kept-repair tests pass the explicit retry count to `keep_and_announce`. Replacement tests expect the release comment for the prior owner before the new pending-head announcement.
