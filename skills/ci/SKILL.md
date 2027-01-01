---
name: ci
description: "Cross-platform CI coordination with Shipyard: validates, ships, manages queue, and runs cloud workflows. Also audits which Shipyard features a repository already has (shipyard pr flow, required checks, version/skill gates, merge queue, fast tier, receipt reuse, host classes, runner governance) and adopts the missing ones in dependency order."
---

# CI Operations with Shipyard

## Durable gate tickets

`commands/gate.md` documents `shipyard gate submit`, `status`, `wait`, and
`cancel`. Use these commands when a committed head is waiting for a gate host.

## One page of fleet status: `shipyard fleet-report`

`shipyard fleet-report [--format md|json] [--hosts-file <path>]` renders every open PR the merge steward saw
(blocker, owner, age, next action, who acts), per-repo counts, an Owner actions section, and the Claude pool
state from `sr status --json`. The report starts with an Invariants section grouping ownerless PRs, overdue rows,
empty diffs, approved-stuck rows, and any snapshot-provided overdue kinds (including base and CI stalls or orphans).
It prints `All invariants hold` when that list is empty, and includes the same structured list in JSON. It reads only
the steward's own snapshots, so it costs no GitHub reads. Sources it cannot read print as "(unavailable: reason)" and
never fail it. Read it before polling `gh` for a PR's state.

To replace an issue body with the Markdown report, add `--publish-issue OWNER/REPO#NUMBER`; the command reads the
current body first and skips an unchanged body. `--dry-run` skips the write. The m3 tick leaves publishing disabled
unless `SHIPYARD_FLEET_REPORT_ISSUE` is set, then runs it after the steward pass with a bounded timeout; publication
errors are logged and never fail the tick.

## Durable external work

Agents may register CI preparation, repair, review, or release work through
Shipyard's durable work-item store without being launched or supervised by
Shipyard. Registration is idempotent; checkpoints must be written before a
session hands off or exits. Claims carry a fencing epoch and protocol/capability
version, and stale owners are rejected on checkpoint. A host-loss recovery
must rediscover the item from shared ShipState and obtain a new fenced claim;
local files or conversation history are not recovery state. This contract is
observation-only until the cross-host failure canary proves concurrent
reconcilers cannot duplicate privileged effects. Work-item records fail closed
on corruption or schema drift; idempotency keys, capability versions, lease
expiry, and expected state versions are checked before checkpoint or claim.

`SHIPYARD_OBSERVATIONS=off` (trimmed, case-insensitive) stops automatic queue
shadow/timing, command metric copies, route-shadow receipts, daemon GitHub
imports, and scheduled baseline collection in processes receiving it. Existing
services need environment rollout/restart. It preserves required evidence,
merge receipts, explicit metrics imports/record, and historical reporting;
retention and manual cause/private-corpus collection remain separate.

## Overdue pull requests and what lands next: `shipyard overdue`, `shipyard next`

`shipyard wait pr --state actionable` shows a one-hour repair deadline when its
next action names a dated review HOLD on the current head. After the deadline,
the action starts with `repair-deadline-exceeded`. When opening a PR against the
default branch, `shipyard pr` warns about these overdue HOLDs on open PRs from
the same session. The open-PR advisory shares a 15-second GitHub read budget
across listing, deadline checks and fold suggestions. It reports when either
scan leaves matching PRs unchecked. Follow the existing CI, stack and release guidance for those
cases.

A required check that went red for an infrastructure reason (a lost runner, a
checkout or `Install … dependencies` step, a package-mirror or GitHub 5xx, a
dependency or provenance fetch that timed out) is re-run by the steward on its
own, on any open pull request, even when an advisory job in the same run failed
for real (only the required job is re-run): once, then once more
after 20 minutes, then reported as `INFRA-OUTAGE-SUSPECTED` by the operator
pass. Do not re-run it by hand first; read `infra_rerun` in the steward's tick
JSON. `review-verdict` is never re-run this way.

When nothing in a repository is merging but its pass reads `rc=0` with no
errors, read `repos[].invariants` in the tick JSON (or `invariants=` on the
summary log line) before debugging any single pull request. A failing row
(`required_context_producer`, `approval_admission_config`,
`required_never_ran`, `reviewer_verdicts_counted`, or the tick's fleet-level
`config_clone`) names a set-up fault and carries its own `fix`; pushing to
or re-running CI on the waiting heads will not clear it. See
[`docs/automated-draining.md`](../../docs/automated-draining.md#when-the-set-up-itself-is-wrong-tick-start-invariants).

Before guessing what to work on, read the steward's own answer:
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
retarget a stack whose parent merged from its exact base branch), each after a
live re-read of the pull request, at most three per pass, once per pull
request, state and head, and ships them in `shadow` until the base sets
`act = "apply"`. It never
touches a DIRTY or held head and never arms. Gotcha: stacked pull requests are
seen only through the open-pull-request listing the carried-commit check reads
in the same pass, so a pass with no admission candidate holds stacked entries
(`stack_listing: not_read_this_pass`) rather than reading GitHub again. Full
reference: `docs/automated-draining.md`, "Dwell-time limits".

## Required-check producer identity

Metrics cleanup uses the existing `SHIPYARD_METRICS_RETENTION_DAYS` policy
(default 90; nonpositive disables pruning, not collection). It also expires
queue shadow observations and terminal timing, preserving timing referenced by
retained shadow rows and malformed timestamps. It never prunes merge receipts
or operational queue/recovery state. Run `shipyard cleanup --apply` to apply;
this is not automatic scheduling or a hard database-size cap.

When CI code consumes required-check materialization, preserve producer
identity (`app_id`) when policy distinguishes checks that share a context name.
If the materialized endpoint omits that identity, retain ambiguous skipped
attempts so a success from one producer cannot satisfy another producer.
An app-bound rule is also satisfied by a commit status that app created, as
GitHub's branch protection counts it: a status whose REST `creator` is
`github-actions[bot]` (user id 41898282) carries GitHub Actions' app id 15368.
The PR rollup omits a status's creator, so read the creator over REST; a status
from any other creator never satisfies a bound rule.

That binding cannot tell one Actions workflow from another, so some signals
are also verified by their run before the steward admits a head
(`src/head_approval/trusted_signal.rs`). Vellum's `framework-trusted-verify` is
required that way by default (`TRUSTED_SIGNAL_REPOS`); a base adds more with
`[auto_merge] trusted_signals = [{ name, workflow }]`, and can never remove the
default. The signal is a commit status; a check run of that name, from any App,
is a spoof and refuses. Every status of that name on the head must name, by the
exact URL `https://github.com/<repo>/actions/runs/<id>`, a run of that workflow
file in that repository on `pull_request_target` whose `head_sha` is the head
and whose `head_branch` is the PR's head branch. The workflow's runs decide,
not the statuses: its newest `pull_request_target` run on the head must have
concluded `success` (a newer failed, queued or running run refuses), and the
newest status must be `success` and name exactly that run, so an older success
cannot be replayed. Every PR, open or closed, headed by this commit (found by
its head branch or by the commit) must target `main`, since `pull_request_target` runs the base's
workflow. A `pull_request_target` run's `head_sha` is the PR head it ran for,
so a run for an older push never admits a newer head. It is enforced once the
base branch's current tip (`git/ref/heads/<base.ref>`, never the PR's
`base.sha` snapshot) has the workflow file, read through `git/trees`; a PR
deleting the file is still enforced. Anything else is
`HeadGate::UntrustedSignal`; a read that fails is an error, never an admission.
It is an accident guard, not a defence against someone with push rights.

`metrics repeated-work-cost` is read-only accounting for shadow observations
within its explicit `--since` baseline window. Its `duration_ms` is measured
runtime from authenticated timing for each distinct superseded queue job, with
clean, uncertain, cancelled, and unmatched coverage. It never uses survivor
runtime as savings; never use it to skip validation, alter routing, or authorize
a merge.

## Adopting Shipyard, or checking what a repository already has

Before wiring any CI machinery into a repository (a PR gate, a merge queue, a
test tier, a receipt, a runner router), run the read-only audit from a checkout
of that repository:

```sh
skills/ci/scripts/adoption_audit.sh OWNER/REPO [BASE]
```

It prints, per feature, whether it is configured (present / partial / absent /
n/a / UNKNOWN) and, separately, whether it is proven (a non-zero effect on
recently merged PRs), plus the next feature to adopt. Every probe has a
control, so an unreadable surface reads UNKNOWN rather than absent. Only
features a feature-proof audit showed working are recommended; broken or
unproven ones are listed as "not ready" with the reason, so you can detect
them without rebuilding or relying on them. Per-feature detect, adopt
and verify steps, the dependency order, and which parts are still Pulp-only
live in [references/adoption.md](references/adoption.md). Detect first: the
costly failure is rebuilding something already wired, or adding a queue before
the required checks it depends on.

The auto-merge proof counts `AutoMergeEnabledEvent` nodes from an
`itemTypes`-filtered timeline, never its `totalCount`: that count ignores
`itemTypes` and covers every timeline item, so it once read every merged PR as
auto-merged. A timeline answer without `nodes` is unreadable and leaves the row
unmeasured. The offline suite (`skills/ci/scripts/test_adoption_audit.sh`) runs
in the Python helper CI lane through `scripts/test_graphql_filtered_count.py`.

## Webhook repository identity

Webhook registrar repository keys are canonical lowercase `owner/name` values
(surrounding whitespace is ignored). Mixed-case callers therefore reuse the
same persisted registration and can unregister through any casing. Registrar
changes must be committed and pushed to the same PR branch so Shipyard validates
one exact head; do not create a parallel PR or mutate webhooks manually.

## A live daemon is not a delivering daemon

`shipyard daemon status` reports what the daemon INTENDS — its own tunnel URL —
which stays correct even when the URL GitHub actually holds has gone stale. A
host whose tailnet name changed kept a registration under the old name; every
delivery failed to connect, and because nothing was subscribed to the feed its
failure produced no symptom at all.

The repo list it prints is the same kind of claim. `--repo` on `daemon
start` / `run` / `refresh` sets only what the daemon ADVERTISES from its status
endpoint; it is not the set of repositories the daemon acts on. Status therefore
says `advertises=` rather than `repos=`, and start/refresh say "advertising N
repo(s)" rather than "registering" — a slug that resolves to nothing can sit in
that line indefinitely without costing any capacity. Do not infer from it that a
host is or is not doing work for a repo; read the runner path
(`shipyard runner fleet-status`) for that.

Before calling a daemon healthy, compare the two sides:

```sh
shipyard daemon reconcile            # 0 in sync · 1 warn · 2 alarm · 3 blocked on a human
shipyard daemon reconcile --json     # same verdict, machine-readable findings
shipyard daemon prune-webhooks       # dry run: hooks no live advertising daemon owns
shipyard daemon prune-webhooks --apply   # delete them and drop stale registrations
```

Run `prune-webhooks` on each daemon host: only a host's own running daemon
knows which repositories it advertises.

Exit 3 means a GitHub App permission (`repository_hooks: write`) is missing and
only a human can grant it, in the App's settings. Do not answer it by
refreshing the daemon or clearing token caches: the credential is valid, and
that remedy belongs to a different fault that merely shares the 403 status code.

## Metrics authority

`shipyard metrics gate-cost --scorecard --causes-archive DIR` is a bounded,
read-only historical cause score. It reads JSONL under `DIR/causes/`, requires
the exact repository/run/positive-attempt/job identity, rejects duplicate or
malformed rows, and reports archive provenance plus unjoined coverage. It never
feeds queue, routing, validation, or merge decisions. Live `--causes` remains
the separate GitHub job-log read.
Missing or unreadable `DIR/causes/` fails with `cause archive unavailable` before
GitHub reads or case exports; it never produces a successful zero-count report.
A readable empty archive remains valid and leaves cases unjoined.
The archive scan keeps its 64 MiB / 500,000-line bounds. Invalid UTF-8 counts
as one malformed row and does not discard later rows. Otherwise valid rows
for another repository are excluded as `archive_other_repo`, not malformed;
`archive_rows` still counts all successfully decoded cause records. Attachment
uses the exact-identity index, without changing duplicate or attempt policy.

Metrics verdicts (`shipyard metrics compare|watch|trend|scorecard`) default to
load-independent proxies; wall-clock p50/p90 is load-dependent context. Do not
call a CI change faster or slower from wall time alone; `--basis wall-time`
exists for the duration question only.

GitHub job `created_at` is the provider-authoritative queue timestamp. Metrics
imports may persist queue latency only when both `created_at` and `started_at`
parse successfully; never infer submit-to-receipt, cache reuse, or model-token
counts from wall-clock duration or logs. Those scorecard dimensions must remain
explicitly unavailable until authenticated event fields exist.

The fleet baseline scorecard also reports failed/cancelled compute waste,
authoritative queue-wait coordination minutes, and failed-attempt rework
minutes. Treat these as cost proxies only. A safely-merged-change denominator
requires a durable merge receipt and remains unavailable when the local metrics
store has only PR/job observations; never substitute distinct PR count.

The freshness query classifies jobs through their `github_job` step marker.
Keep the metrics-store `(steps.job_id, steps.step)` lookup index in migrations;
without it, a growing store turns every scorecard into a per-job steps scan.

The optional authenticated merge-receipt handoff uses
`shipyard-merge-receipt-handoff-auth/v1`. Before an importer accepts it, the
producer transport must bind the canonical payload digest to the exact
repository, project, base branch, producer session, route, destination,
known-host authority, executable, freshness window, and replay state. Imports
are atomic and idempotent; legacy `shipyard-merge-receipt/v1` rows remain
visible but do not enter an authenticated denominator. The resulting
`authenticated_safe_merge_summary` is telemetry only and never authorizes a
queue, rerun, arm, enqueue, or merge decision.

`shipyard queue-digest --json` exposes `queue_idle` and deterministic `alerts`.
Treat `merge_queue_idle_with_pending_work` as a supervisor notification for an
armed-but-not-enqueued PR, and
`merge_queue_idle_with_green_unarmed_work` as the separate handoff notification
for a green PR awaiting an arm decision. Neither authorizes enqueue, rerun,
merge, or any other queue mutation.

GitHub Actions can omit `pull_requests` on `pull_request_target` runs. The
metrics importer resolves those rows only through the exact commit's
authoritative pull-request API response, and keeps the identity unknown when
that response is empty or ambiguous.

Authenticated metrics imports must pin the machine-global GitHub App helper
once, bind it to the exact `--repo` target, and mark rows `production` only
when the helper reports `github-app-installation`. Ambient `gh` auth and
fixture callers remain `unknown`; never infer promotion provenance from a
repository, workflow, event, runner label, or token-shaped string.

For a governed receipt transport, `shipyard metrics export merge-receipt
--repo <owner/repo> --stdout` emits only canonical JSONL records. It is
mutually exclusive with `--file` and `--json`; keep health or transport status
on a separate channel so stdout remains machine-readable handoff bytes.

## Version-only release bumps

The CLI version is part of the CI surface map. Even a release-only
`Cargo.toml`/`Cargo.lock` bump must carry a CI skill note (or an explicit
`Skill-Update: skip` trailer), so the version and skill-sync gate remains
truthful on release PRs.

Shipyard coordinates validation across local, SSH, and cloud targets.

## A repository without skill/version gates sets `pr_gates = false`

`shipyard pr` refuses to start when it cannot find `skill_sync_check.py`,
`version_bump_check.py` or `versioning.json`. When adopting Shipyard in a
repository that has none of them on purpose, add `[validation] pr_gates =
false` to that repository's tracked `.shipyard/config.toml` instead of copying
placeholder scripts. Only the boolean `false` opts out; anything else keeps the
gates strict. Never put it in the machine-global config or an untracked
`.shipyard.local` overlay: `shipyard pr` refuses it there (exit 2), and refuses
it in any repository whose gate scripts exist.

`shipyard init` writes the key when neither a skill-sync nor a version-bump
script resolves (default directories or the `SHIPYARD_*_SCRIPT` environment
overrides), and leaves it out beside one. Commit the generated config before
`shipyard pr`; the missing-script error also names the opt-out.

## `shipyard pr` refuses oversize pull requests

After any `--fold` and before it adds trailers or pushes, `shipyard pr` counts changed lines against
`origin/<base>` (lockfiles, vendored paths, fixtures, generated files and `[pr.size] exclude_globs`
do not count; configured globs add to the built-in exclusions and never replace them). A refusal after
a `--fold` puts the branch back at its pre-fold commit. Over 400 counted lines it warns with the measured first-review HOLD rates. Over 1,000
counted lines, or over the reviewer packet's 150 changed files, it exits 2 and opens nothing: the
reviewer withholds a verdict it cannot post. Split into a stack with `--stacked-on <pr>`; each slice
is judged alone. Configure `[pr.size] exempt_repositories`, `warn_threshold` and `refuse_threshold` in
config to adjust the limits; no flag or environment variable bypasses it. The policy is read from the machine-global
config and `.shipyard/config.toml` as committed at `origin/<base>`, never from the branch's own copy or the
local overlay, so a PR cannot loosen the limit it is measured by. `shipyard pr-size` runs the check alone.
`shipyard ship` checks the resolved PR base before preparing targets or claiming work.
An oversized diff returns `needs-split` (exit 2); an unavailable or drifting comparison refuses as `unverified-size`.

Modified files can also qualify for a base-declared `[review] generated_paths`
exemption. The guard reports those lines and proof check names separately.
See the [PR size policy](../../docs/governance.md#pull-request-size) for
eligibility and the reviewer's exact-head proof checks.

## `shipyard pr` suggests folding same-session siblings

Before the skill-sync and version gates, `shipyard pr` names at most one open
pull request that this branch could join, in one line of advice. It must come
from the same agent session (its `whence` stamp or its owner marker), be opened
in the last 6 h, share a directory family (first two path components, minus
gate-forced paths in `pr.fold.noise_paths`) and fit with this branch into the
refusal limit of the size policy. A draft, or an approved, queued, armed or held pull request is never
named, nor one with a fact that was not read. A branch opened without a session
in its environment gets no advice. The state directory's `fold-advice.jsonl`
counts each advice and each later `--fold` of it. It is advisory and reports
when it cannot start or complete the scan. Each separate PR pays its own
PR-head and merge-group gate run.

`shipyard pr --fold <branch>` (repeatable) acts on the suggestion: before any
gate, it cherry-picks each branch's own commits over `origin/<base>` onto the
current branch, skipping merges, `chore: bump versions` commits (this PR
computes its own bump) and patches already present. It needs a clean tracked
tree and is all-or-nothing: a conflict aborts and resets the branch to its
starting commit. Make the folded PRs drafts, and close them once the combined one merges. Do not fold
an urgent fix, an unfinished branch, or one that may need reverting alone.

## `shipyard pr` titles and describes the whole branch

The PR title and body come from the non-merge commits in `origin/<base>..HEAD`,
oldest first, skipping version-bump and changelog commits. The title is the
first commit's subject unless a later commit's conventional type ranks higher
(`feat` over `fix` over the rest). A single commit's body (or its subject)
becomes the body; several commits become one `### <subject>` section each. The
body is never empty. Set `pr.body.attribution` (for example the Claude Code
"Generated with" line) and it closes every composed body once, so the body no
longer needs patching after `shipyard pr`. Before this, 32 of 47 Pulp PRs it
opened were edited afterwards, 30 of them to add that line.

When the PR text is already written, open with `shipyard pr --body
@PR-BODY.md`. Without it the body is composed from the commit messages, and
`--body-append` puts your text below them.

If the branch is already on the remote at your head, `shipyard pr` prints
`origin/<branch> already has this head; nothing to push` and does not run the
`pre-push` hook again. A new commit still goes through the hook.

To add a note to a PR body (a proxy reading, a follow-up), use
`shipyard pr --body-append "<text>"` or `shipyard ship --pr <n> --body-append
@notes.md` instead of hand-patching with `ghapp api -X PATCH`. The text lands
once, after the attribution line and before the `<!-- whence` block; the same
text again is a no-op.

## `shipyard pr --pre-review` is advisory, never a gate

`shipyard pr --pre-review` (and `shipyard pre-review`) predicts what the
standing reviewer would HOLD on, before the push. It runs deterministic checks
on the local `origin/<base>...HEAD` diff (today: leaked agent tool markup on
added lines), then at most one model pass, only when the diff is 400 counted
lines (added plus deleted) or fewer.

- **Same packet as the reviewer.** The model reads the standing reviewer's
  brief (the newest `*standing-reviewer-brief.md` in the pass-runner directory,
  else `fleet-pass.sh`), then the three-dot diff, then the HOLD format
  (`- [blocking] file:line ...` and a closing `verdict:` line). Override the
  source with `--pre-review-prompt` or `pre_review.prompt_path`.
- **Different provider.** With no agent configured, the default is the
  provider other than the standing reviewer's: `claude -p` while the reviewer
  runs on Codex (the assumed value), `sr codex exec -` if
  `pre_review.reviewer_provider` says `claude`. An explicit `--pre-review-agent`
  or `pre_review.agent` (machine-global config only) wins, with a printed note
  when it matches the reviewer's provider.
- **Report mode is the default.** Findings are printed and recorded in the PR
  body footer; they never refuse the PR. A timed-out or crashed agent, a missing
  prompt source and an unwritable prediction log are each a printed skip.
- **Prediction log.** Every run appends one JSON line (`head`, `pr` when known,
  `predicted_hold`, `blocking`, `model_skipped`, provider, base) to
  `<state_dir>/pre-review/predictions.jsonl`, or to `--pre-review-log` /
  `pre_review.log_path`. Join on `head` against the reviewer's
  `verdict: ... head:<sha>` to measure predicted versus actual HOLDs.
- **Reserved refusal.** `--pre-review-enforce` (`--enforce` on the standalone
  command) refuses when blocking findings are predicted, and fails closed on a
  missing prompt. It is off by default and not for agent use yet.

It never posts to GitHub, is not a verdict, and never touches `review-verdict`.

## Defer all validation when opening a PR

When explicit `--skip-target` flags remove every selected target,
`shipyard pr` still pushes and opens or finds the PR. The ship state records
the exact PR head and each skipped target with its `--skip-target` reason.
Shipyard starts no validation, native arm, or steward handoff for that
invocation. When the targets are available, run the printed command from the
PR checkout, for example `shipyard ship --pr 42 --no-arm`. If a ship is already
tracking validation, its state is preserved.

For a background invocation, redirect stdin from `/dev/null` to give
configured hooks that inherit stdin immediate EOF. Shipyard supplies the
generated title, body, base, and head to `gh pr create` and captures the
child's output with closed stdin. Git credentials, SSH, and repository-defined
hooks follow their configured behavior.

## `shipyard pr` arms auto-merge; you no longer do it by hand

`ship` arms GitHub-native auto-merge (merge method **MERGE**) as soon as it
knows the pull request, from the one chokepoint every route into `ship` shares —
so `shipyard pr`, a bare `shipyard ship`, and `shipyard ship --pr <n>` all arm.
Do **not** follow a ship with a hand-rolled `enablePullRequestAutoMerge`
mutation; check the result instead.

Why it exists: Shipyard's own admission path enqueues a head only *after* it has
validated it, which happens only while a Shipyard process is alive. When a ship
lost its merge phase, the pull request was left green, unqueued and unarmed,
with nothing on GitHub's side left to move it — measured at 6 of 12 open pull
requests on one repository. Native auto-merge is server-owned, so it survives
the process that armed it.

What the transcript line means:

| line | meaning |
|------|---------|
| `▸ Auto-merge armed on #N` | GitHub will enqueue it when its required checks pass |
| `▸ Auto-merge left as it is on #N: …` | nothing to do (already armed, already queued, draft, ejected on this head, not yet green) — **not** a failure |
| `▸ Auto-merge armed on #N … at exactly its current head, without a new push: a same-head re-enqueue (…)` | the repo opted in (`[queue.environment_requeue] enabled = true`) and the ejection was a network failure (first ejection only) or an interruption (a starved required job, or `Upload progress stalled` after green; first two ejections), or, on the first ejection only, every failing required check is a runner failure, also failing on the base tip, or passed on the head itself (`not_head_caused`; the merge steward re-enqueues these on its own, but on a merge-queue base its retry discipline keeps only the runner/infra case and refuses `invalid_merge_commit` on the same head: `ejected_same_head:<cause>:needs_new_head`). The arm carries `expectedHeadOid`; nothing to push |
| `⚠︎ Auto-merge not armed on #N: …` | the arm did not happen and the ship continued; re-check with `shipyard landing --pr <n>` |

In `--json` mode that line goes to **stderr**, because stdout carries one
envelope.

`--no-arm` opts out for one invocation; the `shipyard:no-auto-merge` label opts a
pull request out permanently. Neither is something to reach for by default.
`--no-arm` means validate only: nothing that invocation starts arms, enqueues
or merges. `shipyard pr --no-arm` writes no steward handoff (it implies
`--no-steward-handoff`, and refuses `--workstream-id`/`--context-url`), and the
handed-off `ship` skips its post-validation merge phase, reporting
`left unarmed (--no-arm)`, in the foreground and when the daemon owns it.

**`shipyard pr` ends with a "what happens next" block** (three lines under the
queued/final output; `next_steps` in `--json`, with `admission`,
`steward_managed`, `lines`, and the observed `merge_queue`, `allow_auto_merge`,
`required_contexts`). It is read from the base's live merge settings, the same
facts the steward uses: a native merge queue says the fleet steward enqueues the
approved head (do not arm or enqueue); no queue but an app-bound approval
context among the required checks says the steward merges the exact head (do not
merge); neither says no automatic admission exists; unreadable settings claim
no path. Every shape ends "On a HOLD: merge main (no rebase), fix, push once."
It is output only and changes no behaviour; an explicit `--arm` on a
steward-managed repository also prints a warning line.

**Every Shipyard landing passes `queue-arm-guard`.** Before any request that
can arm, enqueue or merge (`enablePullRequestAutoMerge`, `enqueuePullRequest`,
`mergePullRequest`, `gh pr merge`, REST `PUT pulls/<n>/merge`), from `ship`,
`auto-merge`, the merge steward, the carrier or a base-health jump, Shipyard
runs the guard it bundles (the same bytes `shipyard guards install` places)
with `SHIPYARD_QUEUE_ARM_REVIEW_ONLY=1`, against the same `gh` and token. The
guard's review rule decides, exactly as for an agent's `ghapp` request: an
exact-head `verdict: APPROVE head:<sha>` from an allowed signer, bound by
`expectedHeadOid` / `--match-head-commit` / `sha=`; an unverdicted head, a
verdict naming another head, an unlisted `reviewer:` signer, an
`unattributed` stamp or a `session:` line off the host's allowlist refuses,
and nothing reaches GitHub. This holds whether or not `gh` is the `ghapp`
wrapper. Each attempt, allowed or refused, appends a line to
`queue-arms.jsonl` in Shipyard's state directory (`repo`, `pr`, `head`,
`verb`, `verdict`, `verdict_comment_id`, `signer`, `caller`; override the path
with `SHIPYARD_QUEUE_ARMS_LOG`). A guard that cannot run (no `python3` 3.11+)
refuses. The steward reports a refusal as `waiting_head_approval`; its pass
JSON also names the reason per PR in `blocked_on` (`no_verdict`, `held:review-verdict`,
`approval_excluded:<reason>`, ...) with a `since` time, so read that rather
than the mutation when diagnosing a stall. A pass past `--pass-budget-secs` (default 240; 0 disables), or after GitHub reports the API rate limit exceeded, starts no new per-PR work: remaining rows report `deferred_pass_budget`, are never admitted, armed, enqueued or dequeued, and are taken first next pass, oldest deferral first, after queued/armed rows and enqueueable rows (a deferred enqueueable row goes ahead of a fresh one). Keep the budget under the scheduler's timeout so the report still prints. The steward also refuses a head
that carries another open PR's commits whose head is not approved
(`carries_unapproved_commits:#Q`, shared shas in `blocked_detail`): a HOLD
cannot be bypassed by merging the held branch into another one. A PR proven stacked on P, directly or through other open PRs' branches (every parent on the chain, P included, open, not a draft, in this repository, at its listed head, and an ancestor of its child's head; a name chain alone proves nothing), or one that only inherits P's commit (not in its own diff against its own base), never counts as carrying. Nothing else excuses Q: not head ancestry, a `stacked:<n>` label, the opening order, `Supersedes #n`, the clean-replacement marker, or which first-parent chain a shared commit sits on, since the commit graph cannot say whether Q branched off P or P took Q's commits. So a Q that targets the base and carries P's commits (a child opened against main, a PR that merged P's branch, or a rollup that merged P's head) refuses P until Q's current head is approved, and so does a P carrying Q's. A stacked child must target its parent's branch (`shipyard pr --stacked-on <n>`): then it is stacked on P and never blocks its parent, held or not. `shipyard pr` enforces this at open time on a base that requires head approval: a branch against the configured base that carries commits of another open PR, approved or not, refuses unless it passes `--stacked-on <n>` (with that PR's head branch as `--base`) or `--not-stacked`, which never waives a held or unapproved carried commit. It suggests `--stacked-on` only for a parent the steward could prove (open, not a draft, same repository, head in the branch's history), and otherwise says why there is no stack. A shared commit whose change is already on the base tip under other shas does not hold P either: a non-merge commit whose `git patch-id --stable` equals a single-parent tip commit's (candidates: at most 20 tip commits touching its first changed file since its author date), or a merge whose every path differing from its first parent has an identical mode, type and blob on the tip (read tree to tree, not from a file list). The steward proves this against the tip itself and never from PR metadata; every shared commit must qualify, and any doubt, cap or read error keeps the refusal. A PR whose listing is over the 250-commit cap is judged by its own diff against its own base, and an unapproved one whose own diff is still over the cap blocks P only if probing P's commits (at most 50), or for a larger P the roots of P's commits (at most 50), cannot rule out that it carries them (`carried_commits_over_cap:#Q`). A P that is itself over the cap (a mirror-history import) is checked the other way: P's head is probed against the roots of each other open PR's own commits, so it is admitted unless it carries an unapproved PR's commit, or an unapproved PR is too large to settle. There is no
override: `--arm` asks only for an arm the verdict allows, and
`GHAPP_ALLOW_UNREVIEWED_ARM` is refused and audited. The review-only switch
and Shipyard's internal marker count only with the one-shot nonce Shipyard
issues for that call; exported by hand, they are ignored and every rule
applies.

**Head approval.** A repository whose base branch sets
`[auto_merge] arm_requires_head_approval = true` (the default for pulp, vellum,
fleet-handbook, tartci, Shipyard, cmux-capacity-watchdog, fleet-ssh and spectr when their base is silent, on every host unless the host
has a `review-before-arm.opt-out` file, written with a reason by
`shipyard guards install --opt-out-review-before-arm "<reason>"`, and only
that written record counts; there,
with no identity listed, an approval counts only from the fleet App or a
human the base lists in `[auto_merge] human_reviewers`, empty by default; a
HOLD from any OWNER/MEMBER/COLLABORATOR still counts; never the PR author's;
an App APPROVE must be signed with a `reviewer: <name>` line from the base's
`[auto_merge] reviewer_signers`, else the host's `reviewer-signers.json`,
where either exists, and never counts when stamped `unattributed` (the
server-side `review-verdict` status also refuses one with no ghapp stamp, so
post verdicts through `ghapp api .../issues/N/comments -f body=`, and never
edit one: an edited APPROVE counts for nothing anywhere, while an edited or
deleted HOLD still holds); where the
host's `reviewer-signers.json` has a `sessions` list, every `session:` line on
the App APPROVE must be listed and one must be present, since a copied
`reviewer:` line otherwise passes, and its single `ghapp` stamp must come
from a hostname the `session_hosts` map gives for the line's `host <name>`,
since a copied `session:` line otherwise passes; with no list the guard warns
once; and where the base lists `[auto_merge] reviewer_stamp_sessions`
(globs such as `fleet-pass-reviewer-*`), only an App APPROVE whose `ghapp`
stamp session matches one counts, because a `reviewer:` line and an agent id
are text any lane can write while a reviewer run's session id is minted for
that run (pulp#11407: the authoring session approved its own head); a HOLD
from any session still counts)
arms or merges only a
head that carries an
approval of that exact head from an identity listed in
`[auto_merge] reviewer_identities` (empty by default; the older spelling
`reviewer_logins` is still read), for example
`reviewer_identities = ["shipyard-review[bot]", "danielraffel"]`. A listed bot
counts, which is how the review App approves. The fleet author App
`shipyard-local[bot]`, which opens every fleet PR, never counts and is refused
in the list, and no identity can approve a PR it authored.

A carried approval (a clean base merge, or a rebase where switched on) never
reaches a PR touching `[auto_merge] carry_excluded_paths` (by default
workflows, `.agents/contract.toml`, `tools/ci/**`, `.shipyard/**`, the guards
and Shipyard's arm code, and signing and release automation; add with
`carry_excluded_paths_extra`, re-include a default path other than workflows,
`tools/ci/**`, guard, arm or signing paths with `carry_excluded_paths_allow`),
and such a PR never rides a rollup either. It also never reaches one whose
APPROVE has a `carry: no` line, one more than 3 base merges past its verdict,
or one more than 48 hours after it. Those heads need a fresh exact-head
verdict.

To give a verdict as a reviewer, prefer a PR Review from the review App: state
`APPROVE`, or `REQUEST_CHANGES` to hold. GitHub binds the review to the head it
was submitted on. A comment works too, but only its last non-empty line is read,
and it must name the full current head:

```
verdict: APPROVE head:<40- or 64-hex sha>
verdict: HOLD head:<40- or 64-hex sha>
reviewed:<40- or 64-hex sha>
```

`reviewed:` is an alias for APPROVE. The latest verdict on the current head
decides, except that a HOLD is final: once a counting HOLD names a head, no
APPROVE of that head (earlier or later, any signer) counts; push a new head. A HOLD on an older head, a quoted (`>`) line, a line above the last,
and prose that mentions "hold" or "changes requested" never gate. A marker
posted before the head commit existed does not count. Without an approval the line reads
`▸ Auto-merge not armed on #N: head … carries no approval …`, and the same check
holds for the validated arm after a ship passes and for
`runner steward --arm-unqueued`. A head the queue removed twice also needs an
approval newer than its last removal; the line lists each removal's reason.
Removals are counted from the last 100 timeline events only, so a very busy pull
request can under-count them; that errs lenient (an approval is still required),
never strict.
`--arm` has no override: it arms only what the verdict allows. Rebasing
an approved pull request produces a new head with no approval, so it stays
disarmed until it is approved again.

A `ghapp` landing the guard refuses for review prints one
`queue-arm-guard: fix: {json}` line per refusal (`what`, `evidence`, `cause`,
`command`, `safe_to_auto_apply`, `verify`). Act on `cause`: `head_moved` and
`unreadable` are re-reads you may run; `unbound` means repeat the landing bound
to the named head; `unreviewed`, `hold` and `approval_does_not_carry` need a
reviewer's verdict on the head, which an agent landing its own head must
never post itself.

`approval_does_not_carry` naming a file the pull request renames from (for
example "a.py was changed by both the pull request and the base" on a PR that
renames `a.py` to `b.py`) is not a false refusal: the base edited the rename's
source, and a merge that keeps the approved `b.py` drops that edit. Re-review
the merged head.

A rebased head carries its approval only on a host with the rebase carry on
(`SHIPYARD_REBASE_CARRY=1` or a `rebase-carry` guards file), and now in
Shipyard's own arm and steward paths as well as `queue-arm-guard`: the steward
evidence says `via=rebase` and the carry is a line in `carries.jsonl`. A
rebase that changed any PR file, or crossed a base edit to one, still needs a
fresh verdict.

"changes a binary file" means the file's blob has a NUL byte, git's rule; a
large one-line text file GitHub shows no patch for (tartci's JSON fixtures) is
text and does not trip it. "cannot tell whether blob ... is binary" is an
unreadable blob: re-run the landing, it is not a binary finding. The guard reads
only the first 8000 bytes in a public repository; in a private one it reads
the whole blob, since gh sends no credentials to raw.githubusercontent.com, so
a landing there that touches a very large file is slower, not wrong (#831).

Two things not to conclude from it:

- **A refusal is usually the `ghapp` queue-arm guard agreeing there is nothing to
  arm.** These requests deliberately do not carry Shipyard's internal queue
  marker, so the guard judges them. Report it and move on; never retry it, and
  never set `GHAPP_ALLOW_QUEUE_REARM`.
- **A tiered required check is never armed before it proves its full lane.**
  For a check the base lists in `[queue] tiered_required_checks` (Pulp's
  `macos`), the arm is refused while it has not completed, or while its
  `shipyard-test-tier/<check>` record (from the base's `tier_record_app`, never
  `github-actions`) is missing or says `deferred`, or the job's token held
  `checks: write`, or its full lane did not test `refs/pull/<n>/merge` at the
  head: dispatch `build.yml` with `pr_number=<n>` as the
  fleet App and wait for the full lane. The steward's native-arm backstop arms
  it later. See the shipyard skill.
- **Armed is not merged.** GitHub still waits for the repository's required
  checks and refuses drafts itself. But note the converse: once armed, GitHub
  may merge as soon as the *required* set is green, which can be before
  Shipyard's broader target set finishes if the required set is narrower.

The periodic counterpart for pull requests that slipped through anyway — opened
by another route, or ejected and left unarmed — is
`shipyard runner steward --arm-unqueued` (audit-only without `--apply`), with
`scripts/install_arm_unqueued.sh` to run it on a timer (install it only on the
`[merge_queue].mutation_machine` host; each run is bounded by `/usr/bin/timeout`,
and `--status` / `--uninstall` inspect or remove it). It acts only on pull
requests the steward itself declines to own, so it cannot contend with the
enqueue path, and it honours the central HOLD before arming. It reads the base's
reviewer policy strictly (an absent `.shipyard/config.toml` refuses the arm),
matching the steward's sweep that withdraws arms and queue entries on
unapproved heads. It judges green by the base's required checks, so a
cancelled advisory check does not hold an otherwise green `BLOCKED` pull
request. An uncertain merge-queue mutation holds only its own pull request;
the steward settles it each pass from GitHub (merged or queued: accepted;
nothing there: rejected). A typed GitHub refusal of an enqueue is recorded
`rejected` and shows as `code_owner_review` or `enqueue_refused:<message>`,
not `steward_error`. Before any enqueue or exact-head merge on a base whose ruleset requires a code-owner review, the steward judges the head from `CODEOWNERS` at the base and the exact-head reviews (never `reviewDecision`); a head no owner approved is reported `waiting_code_owner:<owners>`, with no mutation and one owner notice per head. See the shipyard skill's
[merge-steward reference](../shipyard/references/merge-steward.md).
Each repository in the steward's JSON report carries `api_calls` (REST and
GraphQL calls, pass-cache hits, per call site): a pass that times out on a busy
repository is diagnosed from a dry run's numbers, not by guessing. Published
failures cost no read in later passes, and the census reads current-head checks
through batched rollup queries (site `graphql query checkRollup0`) instead of
two REST reads per head.

The steward can read GitHub in process instead of through `gh`. This release
ships it off: the default is `[github.reads] transport = "gh"`. m3 opts in as
the canary with `transport = "inproc"` in its machine-global config. The
default flips to `inproc` only after canary passes show `api_calls.fallbacks`
empty and a re-run of `runner steward-read-probe` matches gh on every answer.
A `gh` read runs the
whole `ghapp` chain (about ten processes, 1.4 to 5.5 s, and 15 s timeouts when
the host stalls); in process, Shipyard mints the App installation token itself
from the machine-global `[github.auth] token_command` (same App, key and
per-repository installation the wrapper uses), caches it until five minutes
before expiry, keeps HTTPS connections alive, revalidates repeated REST reads
with their ETag, and retries only transport failures and 5xx with jittered
backoff inside the call's timeout. Only reads move: `gh api repos/...` with no
flags, a read-only `gh api graphql` query, and `gh pr view --json` for the
steward's field set, each printed exactly as `gh` would print it. Every write,
every queue call and every other shape still runs `gh` and the wrapper's
guards. Any landing request (`pr merge`, an arm or enqueue mutation, even a
bare `gh api repos/O/R/pulls/N/merge`) is never answered in process.
`api_calls.latency` gives p50/p90/max and timeouts per transport
(`gh`, `inproc`); `api_calls.api_cost` gives requests, retries, `304` hits,
token mints and the lowest rate-limit remaining per resource;
`api_calls.rollup_batch` gives the adaptive rollup batch size (it grows by two
while batches answer under 2.5 s and halves on a failure or a batch over 5 s,
within 2 to 12, and is kept in `github-read-batch.json` in the state dir).
A credential problem hands the read back to `gh` (and holds that repository
on `gh` for a minute) and shows in `api_calls.fallbacks` as `in-process read ->
gh`. A read whose caller set no timeout gets 60 s in process; a timeout is
reported, never re-spent on `gh`. To force `gh` for every read,
set `[github.reads] transport = "gh"` in the machine-global config (or leave
it unset), or `SHIPYARD_GITHUB_READS=gh` for one process;
`SHIPYARD_GITHUB_READS=inproc` opts one process in. `shipyard runner
steward-read-probe --repo OWNER/REPO --pr N` times the hottest reads through
both transports side by side and checks their output matches.
Job-log reads are budgeted separately by `[github.job_logs]` (per pass, per
minute, and a disk cache of completed jobs' logs under `<state>/job-logs/`);
a pr-watch gap `N failed job log(s) deferred by the [github.job_logs] fetch
budget` is that cap working, and a later pass reads the rest. See
`docs/github-app-quota.md#job-log-reads`.
A repository that makes the pass exit 1 also carries `exit_reasons`, one
entry per cause (`repo_errors:N`, `pr_errors:#A,#B`, `cancellation_errors:<run ids>`,
`rate_limited`, `uncertain_mutations`, or `unclassified`), so a non-zero exit
with an empty `errors` list is explained. The field is absent when the
repository was healthy.

## The unattended carrier: `runner carrier`

`shipyard runner carrier --repo <owner/repo>` plans the mechanical steps an
approved, armed PR needs when nobody is watching, from GitHub facts alone.
It is the command the tartci carrier scheduler drives on its single controller
host; agents read it, they do not run `--apply`.

- **Classes.** `redispatch` reruns a cancelled required run on the current
  head only when every job that did not pass was cancelled with no runner,
  16 to 20 minutes after creation, with no concurrency-supersede annotation
  (`transient_interruption::classify_jobs`); one rerun per head and workflow,
  read from `run_attempt`, and two per PR per hour. `rearm` re-arms the exact head the queue removed with
  `expectedHeadOid` when every required merge-group job that did not pass
  starved: cancelled with no runner after waiting at least ten minutes. A
  no-runner cancel within seconds is a superseding push or a concurrency
  cancel, not starvation. `update_branch` merges the base into a green,
  armed, `BEHIND` PR (merge only, `expected_head_sha`) when a configured
  reviewer identity approved the exact head (`head_approval`, never the arm
  event), no run on the head is live, and GitHub's commits show fewer than
  two merge-only updates in 24 hours. It predicts the merge tree and the
  PR's own lines (`-U0` added/removed lines per file, no index lines or hunk
  headers) in the repository's own clone (`--clone OWNER/REPO=PATH`, else
  the current directory when its origin is that repository) after fetching
  the live refs, refuses before the update on a mismatch, verifies the
  commit GitHub created, and re-arms the new head only when both match.
  GitHub keeps auto-merge armed through an update-branch by a writer, so the
  carrier disarms before the update and a failed verification leaves the PR
  disarmed. A head that is a GitHub branch-update merge was armed by its
  carrier, so no class acts on it until a reviewer approves that exact head.
- **Approval record.** Redispatch and rearm act only on a head GitHub's
  timeline shows armed: an `AutoMergeEnabledEvent` at or after the head
  arrived (its force-push, or its first check suite). Only the arming actor
  arms, after reading the verdict, so the arm of this head is its approval; a
  pushed head carries no arm, and a never-armed head goes to a steward.
  Reviewers also add a line `reviewed:<full 40-hex head>` to every approval
  verdict; the carrier records it as a cross-check but never trusts it alone,
  because every agent posts as the same App and could write one. A carry
  also needs the reviewer approval, because it moves the head to a commit
  nobody reviewed.
- **Holds.** Draft, conflicting, unarmed, queued, or unapproved PRs; a failed
  required check; a carry with no reviewer approval, a live run on the head,
  or two carries already in 24 hours; a removal for a real failure, a conflict, or a person's
  decision; a head pushed after the removal; any unreadable fact.
- **Apply.** `--apply` needs at least one `--class` and an `--intent FILE`
  the controller wrote first; it re-plans and performs only intended actions a
  fresh plan still proposes on the same head, through the merge-queue mutation
  guard (authority, `HOLD`, audit).
- **Replay.** `--replay facts.jsonl` plans recorded facts with no GitHub read;
  every plan prints the facts it used, so any decision can be reproduced.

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

## merge-guard is versioned and tested here

`merge-guard` (refuses `pr merge` on a private repo that cannot enforce
required checks until its configured checks pass, and `--auto` there) used to
exist only as a hand-placed host file with a host-local test script no CI ran.
Its source is `scripts/ghapp_merge_guard.sh`, its test
`scripts/test_ghapp_merge_guard.py` (CI's Python helper tests), and it is a
managed guard, so `shipyard guards install` places the tested copy and
`guards status` reports a drifted one.

## A HOLD now dequeues or disarms its head

`verdict-hold-hook` (managed, `scripts/ghapp_verdict_hold_hook.py`) runs before
every `ghapp` command and never refuses. When a `verdict: HOLD head:<sha>`
comment or a REQUEST_CHANGES review is about to post and that pull request is
queued or armed at exactly that sha, it dequeues or disarms it through the real
`gh` first and logs to `holds.jsonl`. Only on a host with `hold-disarms` in the
guards directory (or `SHIPYARD_HOLD_DISARMS=1`). If it prints "could not take
… out of the landing path", the HOLD still posted: check `autoMergeRequest`
and `headRefOid` yourself and ask the steward to disarm or dequeue.

## Hold a PR with a condition, not a reminder: `shipyard hold`

To keep a pull request out of admission until something happens, run
`shipyard hold OWNER/REPO#N --until <cond> --reason "<text>"` instead of
adding `shipyard:hold` by hand. It adds the label, takes the PR out of the
merge queue and confirms that (a draft conversion does not), and posts a
`shipyard-hold: until=<cond> reason="..." placer=<id>` marker. The steward
lifts the hold once `merged:OWNER/REPO#M` merges, issue `closed:OWNER/REPO#I`
closes or `head-changed[:SHA]` moves (shadow by default: it reports `would_lift` until the base sets
`[auto_merge] structured_holds = "enforce"`). `superseded-by:OWNER/REPO#M`
is report-only (`would_close`); nothing is closed. A bare label stays a manual hold. See
`docs/structured-holds.md`.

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
## Rollout ledger: a failed rollback is recorded once

`fleet-reconcile/attempts.json` in the controller's state dir (the directory
keeps its original name so earlier ledgers stay readable) records a host
quarantined after a failed rollback and the tag that failure made terminal.
Fields written by earlier releases (attempt counts, `last_outcome`, alert
bookkeeping) are ignored on read and dropped on the next write. A change that leaves the ledger as it was writes
nothing.

## A missing key is not an empty list

`validation_signals` reads a merge group's check runs page by page. A page
without a `check_runs` array (an error body, a schema change) used to count as
zero runs, which reported "no receipt decisions" for a group nobody read. It is
now an error and the group reads `unreadable`. When adding a GitHub reader,
treat a missing collection key as an error, never as `unwrap_or_default()`.

## GitHub's caps and timeouts look like partial reads

Three limits met while building `metrics gate-cost --scorecard` against Pulp.
Each one first read as a broken instrument:

- **`statusCheckRollup.contexts(first:100)` holds at most 100 checks.** Pulp
  heads carry up to 103, and a required context (`Vellum trusted freeze`) sat
  on the second page. Compare `totalCount` with the nodes you got, and page
  through the commit's checks when they differ.
- **A page of whole pull requests with their checks times out.** `first:10`
  pull requests times 100 commits times 100 checks answered HTTP 504 on a day
  that held an 85-commit pull request, and kept doing so on retry. Search
  for the numbers alone, then read each pull request's commits 25 to a page.
- **GitHub lists at most 250 commits of a pull request.** #9755 answered 250
  of `totalCount` 300. That is the API's cap, not a short read, so count it
  and name the pull request rather than failing the whole report.

**A HOLD does not stop a head that is already armed or queued.** The
scorecard's merge-head verdict counts merged pull requests whose latest trusted
verdict on the merge head, posted before the merge, was HOLD, and names them.
On 2026-10-12, 6 pulp pull requests merged that way: each was armed before the
HOLD, and review-before-arm judges only the arm. Read `hold` as a merge that
landed against a reviewer, not as a slow review.

**To build a labelled corpus, export the cases, then label them later.**
`--export-cases FILE` writes the scorecard's cases (red required checks on
merged pull requests' commits, failed merge-group gates, queue removals other
than `merged`, each with its merge-head verdict) as JSONL with `label` null,
plus a receipt with the row count and SHA-256. Label a row only after its
`label_not_before` (24 h on), when hindsight says whether it was real. Each red
case with a job also carries `cause` (its `ci.cause/v1` record) and
`evidence`, read from its job log by C2, the rules-only extractor in
`src/diagnose/c2.rs` (the fleet's one cause extractor; EXP-A3's Python copy is a frozen v5 reference, not kept in step); `--causes`
alone prints the "named causes" share without exporting. Each uncached red job
costs two API calls, capped per run by `--causes-max-jobs` (default 200, newest
first); the rest count as unread. A cause is named when its class is not
`unknown` and its confidence is `high` or `medium`; an exit code, a bare
annotation, a bare "The operation was canceled." (nothing says who or why)
or a line outside the failing step is `low` and is not. A make or ninja
line alone is `low` too: it names the target that broke, not why, so a link
or compile error that ninja reported is what gets named.
Fields not read are present, `null` and named in `unread`; do not fill them
by hand. For Pulp, red required checks need `--required-context`, or the
report says "no required contexts" and exports none of them. Read the receipt before
counting: when `unread_kinds` lists `required_check_red`, the required
contexts were unreadable and its zero rows mean unknown, not none
(`required_source` says why). A receipt whose row count or SHA-256 disagrees
with the file is an interrupted export: the receipt is written last.

**Where a routed lane actually runs is a run fact, not a file fact.**
`shipyard inspect --profile` reads every job's `runs-on:`, and for a computed
one (`fromJSON(vars.X)`, a `needs` output, a matrix value) it reads the
runner of the latest completed run instead of guessing from the variable's
name or fallback. On Pulp the required `macos` check comes from the `build`
matrix job, whose `runs-on:` is `fromJSON(matrix.runs_on_json)`, and the run
shows it on `self-hosted [.., pulp-build-vm, pulp-build-pr-head]`. Quote the
observed class when saying where a gate runs.

**The guard stops only landings sent through `ghapp`.** GitHub-native
auto-merge armed before a HOLD (tartci allows it) and Vellum's merge-on-green
steward, which merges with its own token and reads no verdict, never reach
`queue-arm-guard`. The `review-verdict` commit status
(`scripts/review_verdict_status.py`, docs/review-verdict-status.md) is the
guard's own decision posted on the head; its job is also the
`review-verdict` check run and fails unless the head is allowed, so a
required check is red exactly when the guard would refuse. The status is
`pending` while a head only awaits its reviewer (nothing for the author to do;
it is unsatisfied like `failure`, so nothing merges) and `failure` only for a
counted HOLD or an unreadable review; fix the verdict, not the status.

**The `risk-tier` status says how much review a head would need.**
`scripts/risk_tier.py` (`.github/workflows/risk-tier.yml`, docs/risk-tier.md)
classifies a pull request Low, Moderate or High from its paths, dependency
changes, version bump, size and `risk:*` labels, with path lists from the
base's `[review.tiers]`. It is report-only: always `success`, never required.
Run it locally with `python3 scripts/risk_tier.py --repo R --pr N --gh ghapp`.

**Shipyard's own CI names its reds.** When any job in a `ci.yml` run fails,
the advisory `ci-cause` job reads the failed jobs' finished logs and prints one
`ci.cause/v1` record per job as a `::notice title=ci-cause::` annotation
(`scripts/ci_cause_notices.sh`, on the pinned and checksum-verified release).
It never gates. Pulp and tartci run the same script.

**To record a cause when the job fails, not after.** In an `if: failure()`
step, run `shipyard cause extract --log <captured output> --job "<the job's
display name>" --notice || true`. Pass `--job`: the default is the job's key
(`GITHUB_JOB`), and a job with `name:` (or a matrix job) is listed by its
display name, so a record without it never binds. Repeat the job's own
`name:` expression. For Pulp's build.yml test matrix (its `name:` is
`macos` for the macos key on pull_request, workflow_dispatch and merge_group
runs, else `<name> [<provider>]`):

{% raw %}
```yaml
- name: Name the cause
  if: failure()
  env:
    JOB_NAME: ${{ (github.event_name == 'pull_request' || github.event_name == 'workflow_dispatch' || github.event_name == 'merge_group') && matrix.key == 'macos' && 'macos' || format('{0} [{1}]', matrix.name, matrix.provider) }}
  run: shipyard cause extract --log "$RUNNER_TEMP/ctest-evidence/LastTest.full.log" --job "$JOB_NAME" --notice || true
```
{% endraw %}

The scorecard keeps a record only as proof that the cause was named during the
job, and dates it by the jobs API's completion of the step that printed it,
only when that step started after the last failing step completed, never by the
record's own `named_at`.
It prints `::notice title=ci-cause::<record>`, so the job's own log holds its
`ci.cause/v1` record; the scorecard keeps its `named_at` only when the record
is bound to that job (repo, head, run, attempt, job name) and names the cause
the scorecard reads from the log, so a forged line changes nothing. Keep records with
`shipyard cause archive --dir <labels checkout>/data/ci-cause --input <file>`
(append-only, one file per month under `causes/`, ids never duplicated).

**A rollup lands on its members' approvals.** On a base with `[train]
mode = "rollup"`, a `shipyard-train/rollup-*` head with no verdict of its own
lands only when each merge on its first-parent chain merges a member's exact
approved head and changes nothing else (docs/ghapp-guards.md). Rollups are
being removed and no base takes them; never form one.

**"May this head land?" is `shipyard review-verdict --pr N --json`.** It is
the repository-side review rule with no host switch in it: exit 0 when an
approval names the head or carries to it (merge-only, or across a rebase that
kept the patch-id and every file's approved blob), 1 when refused (the JSON
names excluded human approvals and the fix), 2 when unreadable (treat as
refused). Pass `--head <sha>` to judge the head a merge group lands rather
than the pull request's current one. It takes signers only from the base's
`[auto_merge] reviewer_signers`: a repository that requires review and lists
none refuses every App APPROVE, so set the list on the base first. Where the
base also lists `reviewer_stamp_sessions`, only an APPROVE stamped from a
matching session counts (`approval_excluded:unlisted_stamp_session`
otherwise).

Every row a guard appends (`holds.jsonl`, `overrides.jsonl`, `carries.jsonl`,
`switches.jsonl`, `queue-arms.jsonl`, `queue-removals.jsonl`) names its
`session` and, when set, `agent`; grep those fields to see which process wrote
a row.

**To keep a labels archive current as checks go red and green**, run
`shipyard cause record --repo <OWNER/REPO> --workflow <file> --dir
<labels checkout>/data/ci-cause [--since <RFC 3339>]` on a schedule. It is a
read-only observer, never part of `ship`, `pr` or `run`. Each pass writes one
`ci.cause/v1` row per red job not yet archived, to `causes/YYYY-MM.jsonl` by the
job's `completed_at`. It adds `completed_at`, `workflow`, `head_branch`, `owner`
(`pr:N`, else `branch:<name>`, else `sha:<head>`) and `provenance`.
Then, for each red run attempt in the window without a fix-link, it looks for
the earliest later green run on the same pull request branch and appends one row
to `fixlinks.jsonl`: `files_raw` from compare red...fix, and `own_files`, the
files of the non-merge commits on the fix's first-parent chain back to the red
(a merge of main is a merge commit on that chain and is skipped). Never take a
merge base against today's main for this: once the pull request has landed,
both heads are main's ancestors and the subtraction erases every file.
When the red is not an ancestor of the fix, a merge-queue red is walked
back to the pull request head the queue merged (the queue commit's second
parent; `merge_queue_pr_head`), and any other red, within 72 hours, takes the
non-merge commits up to the fix in the pull request's commit list
(`post_force_push`); otherwise `own_files` is null with the reason
(`post_force_push_superseded`, `post_force_push_too_late`, `red_not_ancestor`).
A bare exit C2 cannot name is labelled by the last line the step printed
after its echoed script (`labelled_by: step`; the step stays in
`failed_step`), still `low`; a summary
job whose name prefixes a named job of the same run attempt (`linux` and
`Linux (x64) [github-hosted]`) takes that job's cause (`labelled_by:
summarised_job`, `inherited_from_job_id`), evidence included
(`evidence_job_id`), failing step and `step_failed` included. Each pass counts pending reds as
under 24 h, 24 to 72 h, and over 72 h, which separates young reds from
unfixed or unlinkable ones.
It also writes
`rerun_green` when a rerun of the red head passed.
Cancelled jobs are counted and skipped; they belong to outage windows, not
causes. Strings are scrubbed of local paths, addresses, credentials and private
host names; run and job URLs are kept.
The layout and fields are the 90-day backfill's, so live and backfilled rows
join. Its rows are live: `named_at` is the pass that named the red and
`retrospective` is false, so `named_at - completed_at` is the time to cause.
A red with no green yet stays pending and is retried on the next pass.
A generated-file drift check (`<generator>: N drift problem(s)` or
`<generator>: the <file> no longer matches <source>`) is C2's
`generated_drift`, class `drift`, high confidence. Its `signature` is the
generator. Its `fix_hint` is set only when the command the check printed is
exactly `python3 tools/scripts/<name>.py [--flag [value]]... --write`, with no
shell metacharacters and every value a relative path inside the checkout (no
leading `/`, `~` or `-`, no `..` segment); otherwise it is null. The log is text
the pull request under test controls, so a `fix_hint` is a suggested command
matching the known generator shape: review it before running it, and run it from
a checkout of the main branch, never from the pull request's own checkout, where
`tools/scripts/<name>.py` is the pull request's own script. Nothing in Shipyard
executes a `fix_hint` and nothing auto-applies one. A `detail` is log text and
is never a command.
C2 v8 excludes explicit linker `warning:` diagnostics, including warnings
mentioning duplicate symbols, missing paths, or undefined references, even
when the step later fails or is cancelled. Actual linker errors and fatal
warnings-as-errors diagnostics remain causes; a warning alone is not one.
The cause-cache version also advances to v8 so old warning causes are reread.
It outranks the ctest line that ran the check. Since C2 v7 a CMake error is named
by its call site and its error's first clause (`PulpLinkFloor.cmake:463 string
sub-command JSON failed parsing ...`), not by the bare command in parentheses,
which named every `string(JSON ...)` error "string"; and a bare exit is named by
the last line the step printed, falling back to the step's script line only
when it printed nothing. Every other rule's signatures are pinned against v6
by `tests/fixtures/c2/v6_signatures.json`, so v4-v6 rows stay comparable for
them. Job logs are read through
`gate_cost::fetch_job_log`, which passes `--allow-escape-sequences` (logs carry
ANSI colour, and a current `gh` refuses them without it) and falls back to the
bare read for a `gh` that does not know the flag. The recorder's scrub also
replaces `ghp_`/`gho_`/`ghs_`/`ghu_`/`ghr_` and `github_pat_` tokens.

GitHub Pages runs every tracked markdown file through Liquid, so a GitHub
Actions expression quoted in one must sit inside a Liquid raw block (wrap the
code span or the fenced block); outside one it renders as `$`, or fails the
whole site build. `every_liquid_delimiter_in_tracked_markdown_is_inside_a_raw_block`
enforces it.

**Your pull requests tell you when they change; do not poll them.**
`shipyard pr` and `shipyard ship` register the pushing session (host, cmux
surface, session) as the owner, in the state dir and as a `shipyard-owner:`
marker in the PR body (the session id is `sid=`, never `session=`: ghapp refuses
any body comment containing that word as a possible reviewer stamp). `shipyard relay` (run on the steward host) sends that
surface one line when the PR merges, closes, is ejected, gets a verdict at its
head, goes required-red or green, conflicts after the base moved, gets a
`repair-claim:`, or its stacked base merges, with the next step. After a
restart run `shipyard owner register --all`; to take over a PR run
`shipyard owner register --pr N`; to hand one off, `shipyard owner release --pr N`.
`shipyard who --contact N` shows (and probes) where messages for PR N go. A
plain `git push` does not re-register. See `docs/owner-relay.md`.

**"Who armed it?" is `shipyard who --pr N`, not a timeline read.** Every queue
event shows the fleet App as its actor. `who` joins the arm guard's
`queue-arms.jsonl` and the removal guard's `queue-removals.jsonl` from every
host to the timeline and names host and session (and agent, when
`SHIPYARD_AGENT_ID` was set) per event, with its own time to answer. A
session alone is the whole team's, not one agent's. `unattributed` means no guard saw it (native `gh`, the web UI, or a
host whose ledger was unreachable, which it lists); do not guess from timing.
An arm refused with cause `self_approval` means the approval came from the
arming agent itself (same `SHIPYARD_AGENT_ID`): get a review from another
agent. A same-session warning without a refusal is expected inside one team.

**An ejection is a queue removal, not a failed merge-group run.** Count
`RemovedFromMergeQueueEvent` by `github-merge-queue` with reason
`failed_checks` or `checks_timed_out`, and use `AddedToMergeQueueEvent` as the
denominator. A merge-group run's gate result answers a different question, and
the two disagree in both directions. In Pulp's 2026-W41, of 59 merge-group runs
whose `macos` gate failed or was cancelled, only 24 were followed by a
check-based removal of that pull request: the queue rebuilt the rest and the
pull request stayed queued. Meanwhile 13 of the week's 38 real ejections
happened while `macos` passed, because another of Pulp's six required contexts
failed. With `itemTypes`, `timelineItems.totalCount` counts the whole
timeline; check the read against `filteredCount`.

## Reading CTest out of a job log

`gate_cost::ctest_log` reads a job's `CTest` output; three things in Pulp's
logs first read as a broken reader:

- **Steps share a second.** A step's `started_at`/`completed_at` are whole
  seconds and several steps often start in the same one (on Pulp's `macos` job,
  steps 2, 3 and 4 all at 21:14:13), so a step's lines cannot be cut out by
  timestamps alone. Each `run` step opens with one `##[group]Run` header; map
  headers to steps in order, moving past any step that had ended before the
  header's second. `Set up job`, `Complete job` and `Post` steps write no
  header.
- **A retry has no progress prefix.** `ctest --repeat until-pass:2` prints
  `Test #8: name ...***Failed` again without the `9/22655` in front, so one
  test can read as failed and then passed in one job.
- **A pull request's `macos` check may run no tests.** When no native build is
  needed, Pulp's `macos` job is a stand-in with none of the test steps. Read it
  as having selected nothing, not as an unreadable head; and do not fetch its
  log.

Job logs also disappear (`BlobNotFound`, HTTP 404) for some older attempts;
treat that as unread, never as no failures.

## The same test red on three pull requests is the base's

Before repairing a red required check, look at the steward row. When the row
carries `red_everywhere` (one required check failing the same test on three or
more open pull requests in one pass), read the row's `red_everywhere.base`:
`red` (the base tip fails the same check) or `unknown` (base health could not
be read) means the failure is probably on the base, so do not change code in
this pull request for it: wait for the fix on the base, then merge the base
once and push once. `green` means main passes that check, so each failure is
its own: repair this pull request. The row's `next_action` says which,
and `[auto_merge] red_everywhere = "enforce"` also holds the unchanged head out
of the queue. See `docs/automated-draining.md` "Red everywhere".

## The versioning gates diff from the merge base

A `pull_request` run checks out GitHub's merge of the head into the base, but
main can move on before the run fetches it: a version landed seven seconds
before the check failed a clean pull request (#2671). A `workflow_dispatch` run (App-opened
pull requests need `ci.yml` and `version-skill-check.yml` dispatched) checks
out the branch head itself, and the gate scripts diff two-dot. Against
`origin/main`, every commit main gained since the branch was cut reads as the
branch's own change. Once version-at-land bumped `Cargo.toml` on main, every
such run failed with "Version files are owned by version-at-land" while the
pull request's own run passed (#795, #799). A skill update on main hides a
missing one the same way. Every run diffs from
`git merge-base origin/<base> HEAD` (`scripts/resolve_diff_base.py`), and so
does `shipyard pr` when it runs both gates before it pushes, provided they use the same base ref. Before
calling such a failure the pull request's, diff the branch from its merge base.

## A file existing is not the file written

`echo $$ > file` creates the file empty and writes after. A test that waits
only for `path.exists()` and then hands the file to code under test races the
write; on a loaded CI host the reader finds it empty. The daemon stop tests
did this: `stop_running` read no pid, removed the pid file as stale and
reported nothing stopped, at `assert!(stop_running(...))`, in 0.1 s. Wait with
a deadline for the content the code reads (`read_pid_file(path) == Some(pid)`).
To prove a fix, widen the window rather than loop on luck: delaying the stub's
write by 0.5 s failed the old test on every run.

### Recovering daemon PID evidence

`daemon stop` and `daemon refresh` fail closed when a live PID cannot be
authenticated as Shipyard-owned, or when an empty/invalid `daemon/daemon.pid`
is too new to distinguish from a writer that is still starting. They preserve
the file and endpoint in that case. First confirm that no Shipyard daemon is
running for the state directory. Then remove **only** that exact
`daemon/daemon.pid` (and a non-answering `daemon/daemon.sock` if present) and
retry `shipyard daemon refresh`; never remove a PID file while its process or
IPC endpoint is still attributable to Shipyard. A PID whose process started
after the PID file was last modified, or an invalid file older than five
seconds with no answering endpoint, is recognized as crash/reuse residue and
cleaned automatically.

## A green test job must have printed its summary

`python3 -m unittest discover` exits 0 whenever its process ends with status
0, including mid-suite, with no "Ran N tests" line and every later test
unrun. The "Python helper tests" job once stayed green that way for days: a
module under test left a SIGALRM pending whose handler calls `os._exit(0)`.
The job runs `scripts/run_unittest_strict.py`, which counts the discovered
tests first and passes only when unittest exited 0 and its last "Ran N tests"
line equals that count and ends in OK. A count is needed because a test that
runs a child unittest puts the child's "Ran 1 test ... OK" in the same log.
When a test job's log has no summary, or its count is short of what discovery
finds, treat it as red whatever its conclusion says.

## A unit test must not see the host's GitHub auth

CI runs every test with `SHIPYARD_TEST_HOME` set to the runner's temp
directory, so it never reads a machine-global Shipyard config. A plain local
`cargo test` on a fleet host used to: `GitHubActions::new(temp)` loads
`~/Library/Application Support/shipyard/config.toml`, whose `[github.auth]`
runs `~/.local/bin/ghapp`. Injecting a fake `gh` with
`with_gh_binary_for_tests` did not stop the real helper minting a token and
reaching GitHub, so 31 tests failed on m1 whenever GitHub was unreachable from
it, and passed in CI.

- In a test build, `paths::home_dir()` is a per-process empty directory
  unless `SHIPYARD_TEST_HOME` is set, so the real home is never read.
- Build a test client with `GitHubActions::hermetic_for_tests(cwd, fake_gh)`,
  or `offline_for_tests(cwd)` when the test must not run `gh` at all.
- `with_gh_binary_for_tests` panics, naming the executable, when the client's
  auth config would run a token helper or `gh`/`git` outside the fake `gh`'s
  temp tree, or a bare name that would resolve through `PATH`.

To audit for leaks, put a `ghapp`, `gh` and `tartci` that log and fail first
on `PATH`, and point `SHIPYARD_TEST_HOME` (or `HOME`, with `CARGO_HOME` and
`RUSTUP_HOME` kept) at a config whose token helper is that `ghapp`. Then run
the suite with `--test-threads 1`. The helpers must append to the same log
cargo writes (in append mode), because the code under test captures their
stderr.

A `gh` resolved through `PATH` is refused too. In a unix test build,
`gh::bare_gh_command` (the fallback of a `GhClient` with no binary, of
`gh_supervised(None)`, of an ambient-only client resolving `gh` from `PATH`,
and of doctor's `SystemCommandProbe`) panics with "test is not hermetic".
The injection point is the config's `github.auth.ambient_gh_binary`: the
ship, auto-merge, reconcile and queue observers all build their client from a
config, and doctor now checks the `gh` that key names.
`test_support::refusing_gh_config()` gives a native `gh` that fails every
call, as an unauthenticated one would. A test that only inspects the command
production builds wraps it in `gh::allow_bare_gh_for_test`, as does a child
process whose `PATH` starts with its own fixture.

## Protected-state caches take the writer-domain lease too

`gate_cost::cache::ReadCache` writes under the protected state tree
(`metrics/gate-cost-cache/`), so creating the directory, storing an entry and
pruning each hold `writer_domain_lease::acquire_for_protected_path`. Without it,
a `shipyard metrics gate-cost` run during a Shipyard PR's macOS local lane made
sandbox-e2e report "sandbox wrote outside its isolated HOME/PATH". If the lease
cannot be had the write is skipped and the cache stops writing for that run; a
cold read is always correct. Any new cache in the state tree needs the same.

The one unleased writer the isolation check does not count is the agent
sessions' hand-back inbox: files named exactly `<session-uuid>.jsonl` or
`<session-uuid>.shown.jsonl` directly in `~/.local/state/shipyard/inbox/`.
Each agent session's hook and the production pr-watch hand-back write there
while a sandbox runs on a shared gate host. The sandbox's own processes run
with HOME inside the sandbox, so its own inbox is never the real one. Those
paths are listed as "not counted (agent sessions' inboxes)". Anything else,
including another name or a nested path in that directory, is still
contamination. Do not widen this to other files: a writer under a protected
path takes the lease instead.

## Only the production daemon defaults to the fleet repositories

`daemon run` and `daemon start` without `--repo` watch the fleet repositories
(`FLEET_REPOSITORIES`) only in `--mode shipyard`. An isolated daemon without
`--repo` keeps the old behaviour: the repos of in-flight ship state, which is
nothing for a fresh state directory. Sandbox E2E's guardian requires exactly
that (`configured_repos == []` within 10 s), so if it fails with "candidate
daemon did not become ready" and the candidate's status lists the fleet,
check `requested_daemon_repos` in `src/app/daemon_cmd.rs` first.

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

On a protected default branch the post-tag hook must not push: set
`release.post_tag_hook.push_mode = "handoff"` and `app_client_id`. The hook then
force-pushes one bot branch (`release/changelog-sync`), opens or updates its
single pull request, labels it `shipyard:managed`, posts the exact-head
`shipyard/steward-handoff` status and exits; checks, review and the merge
steward land it. The workflow mints a GitHub App token from
`SHIPYARD_APP_PRIVATE_KEY` (the default token starts no workflows, and no PAT is
used), so a workflow rendered for `handoff` no longer references
`RELEASE_BOT_TOKEN`. Shipyard itself uses this mode.

## Release publication waits for attestation

`release.yml` keeps the release a draft until the macOS DMG is attested:
`release-macos-local.sh --upload --defer-publish`, then three
`actions/attest` attempts (30 s, then 90 s backoff), then `--publish-only`.
v0.245.0 published with no attestation after one transient Sigstore TLS error,
and every host's fleet-update refused it ("no acceptable build-provenance
attestation"). If a release is stuck as a draft, rerun the failed
`sign-and-upload-macos` job; do not publish it by hand without an attestation.
This recovery is automatic: the `release-heal.yml` workflow (every main
push, every 10 minutes, and at once when a tag-push Release run of this
repository fails, via `workflow_run`; a hand-dispatched run does not trigger it) re-runs the failed jobs of the current version's
release run once it has been finished for 20 minutes (no wait in the pass a
failed run triggered; GitHub delivers the schedule only about every 30 minutes,
so v0.461.0, v0.467.0 and v0.480.0 were re-run by hand first), up to 3 attempts
(`scripts/release_draft_heal.py`), and fails with the failing step names when
attempts are exhausted. A run still in progress is cancelled (a normal cancel,
so the keychain restore runs) and re-run, inside the same 3 attempts, when its
current step has run longer than the largest of 20 minutes, 3x that step's
median over the last 10 green release runs, and the step's own
`timeout-minutes` plus 5; it comments on an open `release-blocked` issue.
Cancelling needs the repository variable `RELEASE_HEAL_CANCEL_STALLED=true`;
without it a stall only fails the heal run with the reason. Do not set it
until one cancel has been exercised (RELEASING.md). Step limits are read from
the run's own commit, a step with no known limit and no green history is never
cancelled, and a later pass re-runs a heal cancel whose re-run never happened
only when heal's intent and accepted marker commit comments name that exact
run id, attempt and nonce.
When the current version's run is only waiting for the `release` concurrency group,
heal also judges the in-progress release run of another tag that holds the group, by
the same stall rule. With the variable set it cancels that run and does not re-run it
(a newer release supersedes it); without it the heal run fails naming the blocker.
The signing step refuses binaries whose SHA-256 differs from the build step's.
The macOS release build runs in its own step, "Build release binaries under a
hard time limit" (`scripts/release_build_guard.py`): cargo stops after
`SHIPYARD_RELEASE_BUILD_TIMEOUT_MINUTES` (20), offline (`CARGO_NET_OFFLINE=true`)
because the step before it, "Use vendored crate sources, else fetch with
retries", points cargo at the crates the GitHub-hosted `vendor-crates` job of
the same run vendored (archive checked against that job's SHA-256 output, cargo
config written by the signing job, never taken from the artifact). Only a
missing archive falls back, with a `::warning::`, to `cargo fetch --locked`
with 4 capped attempts; a digest mismatch fails. It runs with closed
stdin, and a stall first writes the process tree, `lsof`, `sample` output, the
last 200 lines and the keychain state to the `release-build-diagnostics-*`
artifact (v0.464.0's build sat at 0% CPU for over an hour). It never publishes by itself and does nothing unless
`CI_MACOS_SIGNING_ENABLED=true`. The Rust install in that job retries 3 times
(a self-hosted runner that cannot reach static.rust-lang.org stranded v0.381.0
and v0.383.0 as drafts).
A release that is published with every asset `release.yml` must attach is
healthy to the heal even when its run exhausted its retries (v0.383.0 was
recovered by hand). The heal walks every page of the releases list to find the
tag: drafts list first, and 34 abandoned drafts once pushed the published
v0.383.0 off a 30-entry page, so the heal reported it stuck for hours.
A `sign-and-upload-macos` failure that ends in `OSError: [Errno 30] Read-only
file system` after "The validate action worked!" is the DMG smoke's detach.
The image was signed and notarized, but `hdiutil detach` was refused while the
volume was busy. `detach_dmg` now retries, forces the last attempt, and names
the refusal. A failed run can still leave the image mounted under
`$TMPDIR/shipyard-dmg-*/mnt` on the runner host; `hdiutil detach` it there.
Rerunning the failed job is safe.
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

**No draft exists until the live smoke passes.** `release.yml`'s `release` job
needs `live-smoke`, which runs `scripts/release_live_smoke.py` on the built
linux-x64 binary: read-only `runner admission-clean` and `runner steward`
dry-run, `--mode isolated` under a throwaway HOME, against real repositories
(`vars.RELEASE_SMOKE_REPOS`, default `Generous-Corp/pulp`; token
`secrets.RELEASE_SMOKE_GH_TOKEN`, else the job token). Keep this token
read-only; never route the write-capable release-bot credential to the binary
under test. Any `error` verdict or
steward repository error fails the release, as does a lock-held `defer`
(`observation_in_progress`) or a verdict that does not name the requested
repository. The job runs with `contents: read` only. v0.302.0-v0.307.0 shipped a census
GitHub refused on every call; a fake-backed unit test cannot see that, one real
read does. Run the same gate by hand with
`python3 scripts/release_live_smoke.py --binary target/release/shipyard`.

## `install.sh` verifies `checksums.sha256` before it signs anything

`install.sh` downloads the release's `checksums.sha256` and checks each asset
(the macOS DMG, or the Linux/Windows CLI and provider binaries) before it
mounts, `chmod`s, ad-hoc signs, or runs them. A digest mismatch, a failed
checksums download, or a checksums file with no entry for the asset exits 1.
A release that publishes no `checksums.sha256` is refused too (every published
release since v0.1.0 ships it); the only escape hatch is
`SHIPYARD_ALLOW_UNVERIFIED_INSTALL=1`, which installs such a release with a
loud warning and never bypasses a mismatch or missing entry. The ad-hoc re-sign fallback for the v0.42/v0.43
notarization SIGKILL is unchanged; it now only ever applies to verified bytes.
`SHIPYARD_SKIP_DOWNLOAD=1` reuses local bytes and is not checksum-verified.
Regression test: `scripts/test_install_checksum.py`.

The plugin's SessionStart hook (`hooks/check-cli.sh`) never runs the
installer. When `shipyard` is missing it prints the `install.sh` command and
exits 0. There is no `PostToolUse` version/skill hint hook; the pre-push hook
and `version-skill-check.yml` are the two enforcement layers.

## Cargo caches: GitHub-hosted restore, main-only save, none for releases

A tag ref can restore only its own cache entries and main's, and main never
writes a release-profile key, so a cargo cache on `release.yml` or
`package-smoke.yml` misses every time and only writes. On 2026-10-13 those
tag entries (~430 MB each) held ~95% of the 10 GB Actions cache and evicted
main's entries, which the PR jobs restore. Release builds therefore carry no
cargo cache. In `ci.yml` and `sandbox-e2e.yml` the cache restores only when
`runner.environment == 'github-hosted'` (self-hosted Macs keep `target/`
locally), and only pushes to main save it. `scripts/test_ci_matrix.py` checks
both. Check the budget with
`gh api repos/danielraffel/Shipyard/actions/cache/usage`. A cache whose `ref`
is a tag or a PR branch is quota nothing else can read.

## Matrix check names carry their workflow

A check run carries the job name, not the workflow. ci.yml, sandbox-e2e.yml
and package-smoke.yml all render their legs from `scripts/ci_matrix.py`, so
they used to emit identical names: two `macOS ARM64 [local]` checks on one
commit. Timing and queue reports then merged a 7-minute unit-test leg with
the M3 sandbox canary. The legs are now `Test ...`, `Sandbox ...` and
`Package ...`. `scripts/test_ci_matrix.py` fails if two workflows render the
same matrix job name. Shipyard's own `main` has no required contexts, so a
rename here needs no protection change.

## Leftover validation TMPDIRs: owner files, sweep, and `cleanup --validation-tmp`

A killed validation run cannot run the Drop that removes its
`shipyard-validation-*` TMPDIR; on m3 57 of them held 37.5 GiB of the boot
volume on 2026-10-01 and broke a release build with ENOSPC. Each TMPDIR now has
a sibling `<dir>.owner` (the run's pid). A new run first deletes dirs older than
6h whose owner is gone; `shipyard cleanup --validation-tmp [--apply]
[--older-than-hours N]` also handles dirs without an owner file, keeping any that
a live process (`ps eww`) still has as TMPDIR. A failed process listing keeps
everything unowned. The cleanup touches nothing but `shipyard-validation-*`.

The scheduled metrics retention pass is fail-closed: raw runs and expired
fleet-capacity samples are deleted in bounded SQLite batches, and an unreadable
metrics store makes the cleanup command fail so its receipt cannot claim a
successful rotation.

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
landing.

Shipyard's own `version-at-land.yml` and `auto-release.yml` mint a
shipyard-local App installation token per run (`actions/create-github-app-token`,
App client ID in the workflow, private key in the `SHIPYARD_APP_PRIVATE_KEY`
secret) instead of a PAT; App-token pushes and pull requests still start
workflows. The bump token requests Contents, Pull requests, Commit statuses and
Workflows write: Workflows because the rebuilt branch is force-pushed, and
GitHub refuses that from an App token without it whenever main changed
`.github/workflows` since the last bump. Never pass `owner:` with a
`repositories:` value read from `github.event.repository` — schedule events
carry none, and an empty list widens the token to every repository of the
owner; omit both to scope to the current repository. A token missing a
permission still force-pushes `release/version-at-land` (the branch looks
healthy) and then fails on `POST /pulls`; no bump pull request opens and main
stops releasing. The run log prints gh's error and names the missing
permission. Consumer repos set up through `shipyard release-bot` still use a
`RELEASE_BOT_TOKEN` PAT with the same permission set.

A stalled release chain opens a `release-stall` issue on its own:
`auto-release-watchdog.yml` tracks a failing `version-at-land.yml` or
`auto-release.yml` run (error lines and fix copied in), and
`release-cadence-check.yml` flags `feat:`/`fix:` merges older than two hours
that are in no tag and no merged bump pull request's history, while no bump
pull request is open (a plugin-only bump is a release without a tag). Both close their issue
on recovery; see `docs/release-watchdog.md`.

The same workflow's `chain` step follows each version to an installable
release. A version is ok once it, or a newer one, is the public
`releases/latest` with every asset (publication follows `release.yml`'s
install.sh `--version` check); 90 minutes after landing it fails and names the
missing link (tag, run, publication, assets, latest). While the current version
is inside its 90 minutes it judges the newest version past them, so
back-to-back bumps cannot hide a broken release. A bump pull request open
longer than 120 minutes fails it at any time. It keeps one `release-blocked`
issue. Every release-chain issue carries that label, and the steward tick on
m3 messages the lead sessions in `tools/metrics/release-notify-targets.txt`
over cmux (by stable id, never `surface:N`) when one opens, changes its failing
step or closes; an unreachable target gets an issue comment instead. Preview it
with `python3 scripts/release_watchdog.py --dry-run chain`.

## Stale ship-state records: `discard --repo` and `prune`

The daemon archives a record when its PR's `pull_request.closed` webhook
arrives, but only on a host whose daemon receives webhooks for that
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

## Quick reference

| Task | Command |
|------|---------|
| Validate current branch | `shipyard run --json` (Unix/macOS: queues to the single-worker daemon and returns after durable acceptance; Windows remains foreground) |
| Validate specific targets | `shipyard run --targets mac,ubuntu --json` |
| Iterate on one platform's CI failure | `shipyard run --skip-target <others>` (see [Iterating on a single-platform failure](#iterating-on-a-single-platform-failure)) |
| Fast smoke check | `shipyard run --smoke --json` |
| Run one target command and store typed evidence/artifacts | `shipyard run command --target <name> --artifact '<glob>' -- <argv...>` |
| Start the live-mode webhook daemon | `shipyard daemon start` |
| Inspect the daemon | `shipyard daemon status --json` |
| Stop the daemon | `shipyard daemon stop` |
| Full ship (PR + validate + merge) | `shipyard ship --json` (Unix/macOS: queues to the single-worker daemon and returns after durable acceptance; Windows remains foreground) |
| Debug validation in this terminal | `shipyard run --foreground` / `shipyard ship --foreground` |
| Ship to develop instead of main | `shipyard ship --base develop --json` |
| Resume an interrupted ship | `shipyard ship --json` (resumes automatically when state exists) |
| Adopt an amended or force-pushed head | `shipyard ship --adopt-head --json` |
| Force-restart a stale ship | `shipyard ship-state discard <pr> --json`, then `shipyard ship --json` |
| List in-flight ship states | `shipyard ship-state list --json` |
| Inspect one PR's ship state | `shipyard ship-state show <pr> --json` |
| Live-tail the active ship | `shipyard watch` (or `shipyard watch --pr <n>`) |
| One-shot snapshot | `shipyard watch --no-follow --json` |
| Watch a long local/SSH VM build | `shipyard watch local --target <name> --command '<cmd>' --milestone-regex '<re>' --terminal-regex '<re>'` |
| Drain a backed-up PR CI queue | `shipyard queue triage --repo OWNER/REPO --apply --json`, then later `shipyard queue resume --repo OWNER/REPO --apply --json` (see [Draining a GitHub CI backlog](#draining-a-github-ci-backlog-triage-prioritize-the-fix-resume)) |
| Move one PR's waiting jobs to the front | `shipyard queue prioritize --pr <n> --repo OWNER/REPO --apply --json` |
| Merge on green (cron-safe one-shot) | `shipyard auto-merge <pr>` (0=merged, 1=fail, 2=not-found, 3=in-flight, 10=automatic classic merge refused) |
| Diagnose RELEASE_BOT_TOKEN | `shipyard release-bot status --json` (App token, no owner `gh` login needed) |
| Push as the App, scoped to one repo | `shipyard auth git-credential` as the github.com credential helper with `useHttpPath = true` and machine-global `git_credential.repositories` (see `docs/git-credential.md`) |
| Scope every App token, or `shipyard pr` pushes, to one repo | machine-global `github.auth.scope_to_repository = true`; `git_credential.shipyard_push = true` |
| A command acts on another repo than the checkout | its `gh` token follows `--repo`/`api repos/OWNER/REPO`; a bare `GhClient` needs `.with_repo_override(repo)` (a hint loses to the cwd checkout) |
| Configure RELEASE_BOT_TOKEN | `shipyard release-bot setup` (guided) |
| Re-paste token after rotation | `shipyard release-bot setup --paste` |
| Opt in to post-release docs sync | `shipyard changelog init` then `shipyard release-bot hook install` |
| Regenerate CHANGELOG.md from tags | `shipyard changelog regenerate` |
| CI drift gate for CHANGELOG.md | `shipyard changelog check` |
| Run the post-tag hook locally | `shipyard release-bot hook run --tag v0.9.0` |
| Audit a generated post-tag hook | The run step must contain literal Bash `tag="${GITHUB_REF#refs/tags/}"`; {% raw %}`${{GITHUB_REF#refs/tags/}}`{% endraw %} is invalid GitHub expression syntax. PR pushes from the detached tag checkout must first attach the deterministic local branch, then use Shipyard's supervised push and target `HEAD:refs/heads/<branch>` so repository hooks see both a branch and `SHIPYARD_PR_RUNNING=1`. Repositories requiring signed bot commits set `release.post_tag_hook.ssh_signing_setup_script`; never hand-edit the owned workflow. Consumer workflows install the exact generating CLI by default; a repository that must avoid racing its own draft release may explicitly set `release.post_tag_hook.workflow_shipyard_version = "latest"`; Shipyard itself uses `checkout` (build the tagged checkout; refused outside the `shipyard` package). Only exact stable optional-`v` semver, `latest`, or `checkout` is accepted, and the CLI override wins lower config. The installer always comes from the pinned tag on `raw.githubusercontent.com` (`main` for `latest`); checkout uses `persist-credentials: false` and only the `hook run` step receives the push token. |
| Live-probe the release chain | `shipyard doctor --release-chain` (dispatches + waits) |
| Show queue and status | `shipyard status --json` |
| Show all queued jobs | `shipyard queue --json` |
| Queue request schema above v4 | No operational command exists. The queue reader accepts schemas 1 through 4 and refuses anything else, with no writer, queue mutation, outcome, backend, execution, or authority. |
| Observe GitHub queue and PR transitions without mutation | `shipyard --json queue-observe --repo <owner/repo> [--follow]` (one bounded GraphQL query per tick; unchanged polls are silent and back off adaptively) |
| Flag stuck open PRs (repeat test failure, red while armed, repeated ejection on the current head, rebase treadmill, green but unarmed for 2 h (skips drafts and `shipyard:hold` / `shipyard:no-auto-merge` holds), red and unarmed for 2 h, and any Shipyard-handed PR no rule accounts for (`unaccounted`, with the reason; counts and gaps in `pr-watch liveness` and `doctor`), ejected for failed_checks then green and never re-armed; split advisory) | `shipyard pr-watch scan --repo <owner/repo> [--post-comments] [--digest]` (read-only dry run by default; `replay --since 7d --expect PR=FLAGS --control merged-clean` simulates a past window; the daemon digest toggle is `[pr_watch.digest] enabled = true`; see `docs/pr-watch.md`) |
| Keep bounded green-unarmed screening responsive | The watcher screens its capped candidate set through the existing bounded worker pool, preserving input order and fail-closed semantics; a slow GitHub read must not serialize the entire pass. |
| Wake a model only when something changed: a READY head nobody reviewed, a head with no READY or verdict, a verdict to route, an armed or queued head nobody approved, a red required check (with its failing tests), a failed merge group, a removed or stuck queue entry, an approved head nobody armed, a HOLD nobody repaired (`--held-after`), a tartci host alarm; PRs labelled `owner-decision`/`superseded`/`PARKED/*` are reported under their own state and skipped by the stall rules (and the merge steward refuses to admit them: `classify_pr` returns `ExcludedLabel` for those labels, so no enqueue, exact-head merge or native arm happens until the label is removed); every event carries `age_secs`/`age`; each once, nothing otherwise | `shipyard pr-watch rules --repo <owner/repo>[@workflow.yml] ... [--alarm-repo danielraffel/tartci] [--input-events FILE]` (JSONL on stdout; the first pass only primes its ledger); `rules-replay --since 2d --tick 5m` replays a window and `scripts/rules_watch_score.py` scores it against labelled turns. Each event's `fix` gives the exact next command; a live pass backs off (exit 75) when the App budget is low. See `docs/pr-watch.md#rules-watcher` |
| Check pr-watch passes are still completing (the scanning host's silence otherwise mutes hand-back, comments and digest) | `shipyard pr-watch liveness [--json]` (exit 1 when stale past `[pr_watch] stale_after_minutes`, default 45); `shipyard doctor` shows a `PR watch` section on a scanning host; `shipyard doctor --fleet` asks every host class and fails `pr-watch:fleet` when none is completing passes |
| Hand a red PR back to its owning session (label + `cmux notify` + inbox note, no input injection; the label is removed on merge/close too; never labels a PR that is no longer open; `pr-watch sweep-labels` lists, and with `--apply` removes, stale labels on closed PRs; no label when no owner resolves; an owner session is live when cmux reports it `running` or `idle` with its process alive; inbox notes name their head and age, and an unread note is retracted when its episode resolves; `pr-watch wakes` measures sent vs seen) | `shipyard pr-watch scan --repo <owner/repo> --handback` (dry run); `--deliver-handback` with `[pr_watch.handback] enabled = true` sends. See `docs/pr-watch.md#hand-back` |
| Remove an exact queue entry | Do not use raw `ghapp pr merge --disable-auto` or `dequeuePullRequest`; use Shipyard's audited exact-head path. The ghapp queue-removal guard refuses unaudited removal, with `GHAPP_ALLOW_QUEUE_REMOVAL=1` reserved for an explicit authority action. |
| Shadow-plan changed-surface tests for an exact PR head | `shipyard --json changed-surface-plan --repo <owner/repo> --pr <n> --target <name>` (base-owned literal tests only; full suite remains authoritative; identity mismatch hard-fails, ambiguity falls back full) |
| Authorize an exact metadata-only PR without a native worker | Configure trusted machine-global `[metadata_authority]` plus one repository entry containing a narrow path allowlist and exact required hosted checks. `shipyard pr` emits an immutable exact base/head/tree/path/check/policy receipt and queues zero native targets only when every observation agrees; unknown paths, stale/pending checks, SHA drift, or policy ambiguity preserve full validation or refuse execution. Project config cannot activate or widen this tier. |
| Read or trip the live test-reuse kill switch | `shipyard reuse switch --variable <VAR>` (live only when it reads exactly `live`; unset, unreadable, any other value or a stale read is shadow); `shipyard reuse trip --variable <VAR> --reason "..." --apply` writes `off` and opens or extends one marker-tracked issue. Trip from the host that saw the problem, never from a PR workflow. |
| Keep a local lane run's reuse record on the host | Set `reuse_record = true` in the target's validation table (needs `[project].repository`). Stages get `SHIPYARD_REUSE_RECORD_DIR`; a parsing `job.json` there is filed under `<state>/reuse-records/OWNER__REPO/`, and the run log's last `=== reuse-record: ... ===` line says kept or why not. Recording never changes the verdict. |
| Read one exact shadow-comparison result | `shipyard --json changed-surface-trial-status --repo <owner/repo> --pr <n> --target <name> --head <sha>` (read-only; exit 3 collecting, 0 ready/safe terminal/`keyed_shadow_recorded`, 1 rejected/invalidated; an activation whose `schema_version` differs from its plan's reads `rejected: invalid_shadow_activation_contract` (Shipyard 0.274.0 and 0.275.0 wrote such activations for schema-3 plans; re-run on a fixed version); stale-base results are typed and permanently shadow-only, and carry the planner's cause in `stale_base_reason`; result receipts and the key manifest are read up to 16 MiB (a keyed full shadow of a large suite exceeds 1 MiB), and an unreadable receipt is reported by its own reason; validates exact receipt identity plus conservative timing/savings and never promotes policy or merge readiness) |
| Measure what executable-keyed reuse would skip, without skipping | Declare `executable_reuse` (derivation_paths, build_dir, platform_probe, rederive, base_record pointers) in the protected base's `changed_surface_selection` and run the target on a `shadow_compare` host with `reuse_record = true`. A build-and-test plan becomes `keyed_full_shadow` / `keyed_bounded_shadow`: the configured build and full tests still run with their own verdict, and trial status reports `would_skip_count` and `false_skips`. No qualifying base record leaves the stages unchanged with an `executable_reuse_*` diagnostic. The host re-derives every keyed result before merge readiness (`shipyard reuse rederive` / `rederive-sweep` by hand); two refusals on a host trip the switch, and one sampled failure, false skip or rebuilt would-skip executable (`unreached_changed`) trips it at once; the receipt's `key_blind_candidates` names the executables for the project's key-blind list. Each keyed payload keeps its evidence in its own `payload-<sha256>/` directory, so re-shipping a head with a new candidate set runs keyed beside the earlier run and trial status names the deciding run in `verdict_source` (newest `recorded_at_unix_ns`) with every run in `keyed_runs`; past 8 payloads, or a changed activation for the same payload, runs unkeyed with an `activation_conflict` diagnostic (`keyed_payload_cap` for the cap), never a failed ship. The binding is written to `executable-reuse-binding.json` in the payload dir and the command carries only its digest (`executable_reuse_sha256`, payload schema 3), so the command no longer grows with the candidate count; Shipyard and the adapter share one 5,632-byte cap on the decoded payload, and a file the adapter cannot use (missing, unreadable, digest mismatch, invalid) makes it run unkeyed with `bound: null` and `derived.status` `error: binding ...`. A runner whose own derivation fails (`derived.status` `error: ...`) reads `not_derived: runner_error: <line>` in re-derivation, is never a refusal, and shows as `keyed.runner_error`. The host passes `derived.build_dir` as `{build_dir}`. A keyed plan binds the newest clean read-audit report (`read-audit.json`, staged beside the binding; `{audit_report}` in the base's commands) or records `audit: none` with a reason, in which case the run keys nothing and trial status says `reuse_observation: false` (a staged report counts only when the runner's `derived.audit.status` is `applied` and the key manifest's `producer.audit_status` is `clean`, otherwise `staged_unconfirmed: <why>`). `shipyard --json reuse records --target <t>` lists what a keyed plan would bind on this host now (0 with the refusal counts when nothing qualifies). Key code is read only from the base; a head edit to it forces the full suite. See `docs/changed-surface-selection.md#executable-keyed-shadow-runs`. |
| Assess a macOS sharding canary | Default-off: `shipyard parallel-proof-canary --request <absolute-private-json>` is a no-execution/no-mutation plan unless `--apply` is explicit. Apply requires trusted machine-global policy pinning a native adapter digest, full invocation-authority digest, bounds, repository/target, and exact builder/worker identities. The controller completes the proof-bound same-host control before distributed work, rechecks session/storage fences, binds actual transfer and interrupted-resume counters, forces avoided-byte claims and model calls to zero, records distributed-started before mutation, and no-overwrite publishes evidence. Core has no Pulp commands or personal host defaults; installed adapter configuration and physical fleet proof remain required. Neither surface authorizes a merge. |
| Show run logs | `shipyard logs <job_id> --json` |
| **Runner watchdog: health check** | `shipyard runner status --repo <r> --runner-id <id>` |
| **Recover an exact Pulp zero-job Actions wedge** | `shipyard runner zero-job-recover --pr <n> --source-run-id <id>` is read-only by default; review the exact candidate, then add `--apply` once. This is independent of coalescing and stale cancellation. |
| **Runner watchdog: list stale queued runs (dry-run)** | `shipyard runner cleanup --dry-run` |
| **Runner watchdog: cancel stale queued runs** | `shipyard runner cleanup --fix` |
| **Runner watchdog: daemon mode** | `shipyard runner watch --fix` |
| **Runner watchdog: auto-kill hung workers (full recovery)** | `shipyard runner watch --kill-hung-workers` (implies `--fix`) |
| **Runner provisioning: set this box's machine tag** | `shipyard runner tag --set <studio\|m1\|m5>` (stored per-box; never hostname-derived) |
| **Runner provisioning: register N runners for a repo** | `shipyard runner register --repo <owner/repo> --count <N> [--ci-root <dir>]` (additive: appends N names `<repo>-<tag>-NN`; separately reconciles existing local runners) |
| **Runner provisioning environment contract** | Registration uses one fleet-pinned Actions runner with auto-update disabled, a system-first `.path`, and runner-private `_toolcache/{rustup,cargo}` homes; never symlink toolchain homes to a shared/external build volume. Discover configured local runners across repositories and old tags, reserve every existing runner's unchanged `.env` allocation, then divide remaining host cores across additive runners; fail closed instead of overcommitting. Parse `.runner` and require exact agent/repo ownership before any mutation. Never auto-stop or upgrade a service-installed runner: retain it when already pinned, otherwise defer it unchanged with exit 3. Upgrade a configured service-less runner only after fresh GitHub evidence proves it offline and idle immediately before clone-staging and again before rename activation, with a final local service-marker check after that network refresh. Pinned upgrades clone-stage and verify before activation, retain the intact old directory until the new service starts, use the runner's single compound `svc.sh uninstall` to stop/remove a partially started replacement before rollback, and never activate a partially extracted replacement. Readiness probes must not leak child output. |
| **Runner provisioning: dry-run the registration plan** | `shipyard runner register --repo <owner/repo> --count <N> --dry-run` |
| **Runner provisioning: live cross-repo pool view** | `shipyard runner list [--repo <owner/repo>]` (groups by machine; flags orphaned local dirs) |
| **Runner provisioning: audit host-class and local PATH drift** | `shipyard runner audit [--repo <owner/repo>]` (paginated; flags non-conforming names + missing `<repo>-build` / `<repo>-build-<class>` labels, fatally rejects advisory/required label overlap, and strictly checks every in-scope local runner's `.path` against Shipyard's canonical system-first value; malformed/unreadable local inventory fails closed; exit 1 on drift). New/service-less registration preserves that PATH through `config.sh`; drain and stop/uninstall a service-installed runner before reconciliation because Shipyard never stops live capacity implicitly. |
| **Runner provisioning: VM-slot-aware free macOS capacity** | `shipyard runner capacity [--json]` (reads `tart list` + `tart get` per `[host_class.*]`, using configured `tart_home` as `TART_HOME`; counts only running macOS/darwin VMs; `free = Σ max(0, cap − running_macos)`; fail-closed, exit 1 if any host/VM OS unreadable) |
| **Runner fleet visibility: exact-head queue/release liveness** | `shipyard runner fleet-status --repo <owner/repo> --target macos [--json]` (bounded pagination plus one shared 30-second GitHub deadline; deadline expiry renders a fail-closed partial assessment instead of hanging; stable auth/rate/truncation reasons; detects optional/superseded capacity owners and cleared enrollment). **Read `routing_confidence` next to `routable_free`.** A failed GitHub read is classified `transient` / `denied` / `unclassified`; only a transient one is retried, and one the controller's own repo-scope census can corroborate is demoted to a named `degraded_observations` entry instead of making healthy capacity unroutable. A denial, or a gap with nothing to corroborate it, still reports zero routable slots. A declared expected host that cannot serve `--target` prints under `other targets` and does not raise the verdict. |
| **Roll one exact Shipyard release across the fleet** | Configure absolute `host_class.<name>.shipyard_bin` and remote `github_cli` paths, explicit `shipyard_mode`/`shipyard_global_dir`/`shipyard_state_dir`, plus self-contained machine-global command auth. Review `shipyard runner fleet-update --to vX.Y.Z --host-class <class> --json`, then add `--apply`; repeat the selector for an ordered subset or use explicit `--all-hosts`. Set `[fleet_update].rollout_order = ["canary", "next", ...]` to make the first host an explicit canary; when unset, host-class declaration order remains the default. Names that are declared but not selected for a run are skipped, an undeclared name is refused, and the local controller still rolls last even when listed first. Before a staged `ghapp` generation publishes its selector, it must pass read-only `api rate_limit` and GraphQL `viewer` probes on that host. Before any host, Shipyard binds the annotated tag's full tag-object/commit/tree OIDs, release ID, exact checksum-manifest and macOS DMG SHA-256, and `release.yml` build-provenance attestations, closes the mint window, and freezes that authority for every selected host. Release assets stream by immutable asset ID into owner-private hard-capped staging; exact declared size and SHA are verified before attestation, while partial files and escaped pipe holders are bounded by the same process-tree deadline. Missing attestations, manifest/source drift, implicit/duplicate hosts, authority/asset receipt mismatch, cross-host pair-hash mismatch, mixed CLI/provider pairs, or a companion retained by legacy rollback fail closed. Receipts preserve complete authority plus before/after paths, versions, double hashes, daemon identity, and configured repositories; rollout stops at the first failure. The release's own install.sh runs against the staged asset through a curl shim that also serves a `checksums.sha256` holding the controller-pinned SHA-256, so an install.sh that refuses a release with no checksums manifest still installs the verified staged bytes. Each applied host is then re-read in a fresh process (installed version, daemon version + refreshed pid, ghapp guards current when the release ships them) and the run ends with a `fleet_summary` naming verified/failed/not-attempted hosts. |
| **Keep the fleet on the latest release** | The local release script's last stage is the verified rollout (exit 6 names lagging hosts; `--no-fleet-rollout` warns). TartCI self-update is the backstop: it rolls each release to the canary host (m5), then to the other hosts after a 2-hour healthy soak (they also wait for the steward host to verify the release; see tartci `fleet/tool-rollout.json`), and `tartci fleet-macos tool-freshness` reports each host (fleet-liveness alerts when self-update is halted, starved or failed). To roll by hand use `shipyard runner fleet-update`; a host quarantined after a failed rollback stays out of every rollout until `shipyard runner fleet-update --clear-host <class>`. `shipyard doctor --fleet` shows each host's version against the latest release. A host without the daemon launcher will not restart its daemon after a reboot; the launcher install needs the host's console. A daemon refuses a slug its credential answers HTTP 404 for (a renamed or transferred repository's old name) and logs `refusing to watch <slug>`; `shipyard daemon refresh --repo <current name>` fixes it. |

The first governed replacement of a deployed pre-release-matched legacy auth
wrapper may consume its repository-routed, single-line `ghs_` token response.
That bootstrap is JSON-first, preserves exact typed credential and repository
binding, accepts only tightly framed opaque ASCII, and exists only to fetch the
frozen release assets that install and prove the current JSON wrapper.
After commit, the typed daemon-refresh receipt is streamed without an
intermediate shell variable; interrupt and termination signals remain nonzero.
| **Supply non-secret machine paths to every fresh worktree** | Track exact `[project].repository` plus `validation.<name>.machine_environment = ["NAME"]`; put each host's absolute path under machine-global `[repository_environment."OWNER/REPO"]`. Names must end in `_DIR`, `_FILE`, `_HOME`, `_PATH`, or `_ROOT`; secret-like names remain rejected even with one of those suffixes. Shipyard binds the case-sensitive GitHub origin, ignores repo/local attempts to supply values, rejects relative values, and snapshots resolved values under owner-protected queue state for session-independent execution. |
| **Maintain Pulp's expiring disposable-Linux route** | `shipyard runner local-linux-lease --repo Generous-Corp/pulp [--apply] [--watch --interval-secs 60] [--json]` (dry-run by default; profile-derived exact labels; queued matching jobs reserve idle slots; renews only for unreserved online idle ephemeral capacity; unhealthy/unreadable clears; 15-minute maximum TTL; no workflow or MQ mutation; each tick reports the lane's `github_variable` as `selector_state` and raises `selector_alarm` when it routes to the pool while the tick clears, or is unreadable or malformed; Pulp's report-only fleet lint lane: `--context merge_group --lane preamble`, docs/pulp-fleet-lint-linux-lane.md) |
| **Gate TartCI JIT registration on an exact stale-run census** | `shipyard runner admission-clean --repo <owner/repo> --base main --labels self-hosted,<exact-labels> --apply --json` (flat versioned TartCI contract: 0=`admit`, 3=`defer`, 1=operational error, 2=invalid configuration; managed queued PR/merge-group runs with superseded immutable heads may be cancelled only when a queued job's labels are a subset of the prospective runner, while the same compatible queued job inside an `in_progress` workflow blocks admission but is never cancelled; every GitHub call under the exact-key observation lock shares one 120-second absolute budget; observation contention returns typed `observation_in_progress` defer; a running steward apply pass defers with `stewardship_in_progress` only when admission must resume a pending cancellation; cancelling a superseded run proceeds under the per-run mutation guard without the steward ledger lock, and its audit line goes to `merge-steward-admission-audit.json` while a steward holds that lock, while read-only verdicts use the atomically published ledger snapshot and a pending cancellation there defers `cancellation_pending`; and timeouts or other non-contention observation/lock failures release the lock and return a typed error with bounded detail; a non-authority host never mutates) |
| **Cross-repo merge-on-green stewardship** | Prefer atomic submission: configure `[merge_steward].auto_handoff = true` on the protected base branch and use `shipyard pr [--workstream-id <id>] [--context-url <url>]` (a PR branch cannot opt itself in); otherwise hand off one immutable head with `shipyard runner steward-handoff --repo <owner/repo> --pr <n> --head <sha> --workstream-id <id> [--context-url <url>] --apply`, then reconcile with `shipyard runner steward --repo <owner/pulp> --repo <owner/forge> --repo <owner/vellum> [--json]` (dry-run by default; only PRs carrying both the `shipyard:managed` label and a successful `shipyard/steward-handoff` status on their current head may be mutated, so apply mode explicitly labels old backlog `shipyard:unmanaged` without adopting it and exact handoff removes that explanatory label; `--apply` requires the trusted machine-global mutation authority, obeys central `HOLD`, serializes and write-ahead audits every GitHub mutation, emits one deduplicated `shipyard:needs-agent` plus `shipyard/steward-recovery` failure signal for semantic blockers, resumes durable exact-run pending cancellations before planning, re-enrolls only the current exact green head, and preserves native queue order unless the separately default-off `--recover-hosted-setup-eviction-priority` flag has a durable pre-removal witness plus exact linked required GitHub-hosted setup-only provider-DNS failure proof for one once-per-removal/run `jump: true`; it refuses mutation without authoritative required-check governance and refuses client-side direct merge when GitHub cannot atomically bind the validated base revision, bounds transient reruns with both write-ahead intent and GitHub's durable `run_attempt`, cancels only queued runs whose immutable PR/merge-group head is provably superseded, and may preempt one exact allow-listed advisory Pulp workflow holding `pulp-preamble` after a 15-minute exact-front pool wait; same-head duplicates, required workflows, pushes, unknown work, and unmanaged PRs are never cancelled; opt out with `shipyard:no-auto-merge` or disable preemption with `--no-preempt-capacity`. Automatic classic direct merge is disabled: `admin=false` cannot prove the authenticated credential is excluded from every admin, custom-role, ruleset, or GitHub App bypass path. Use the native merge queue for automatic merging; a manual maintainer exact-head merge remains outside Shipyard.) |

Fleet GitHub App rollout additionally requires `github_cli` to be the `ghapp`
sibling of `shipyard_bin`. Machine-global command auth must be exactly wrapper
+ `token --app-id VALUE --private-key ABS --repo {repo_slug}`. Direct `ghapp`
resolves only that shape through the sibling Shipyard after grammar and repo
validation; the wrapper pins API, cache, and resolved repo arguments. A
strict 0600 non-symlink wrapper context is mandatory for direct mode and
preserves the exact configured mode/global directory. Fleet creates it for
targets v0.131.0 and newer; manual installs must provision the typed default
context. A post-install resolver probe runs before transaction commit, and
failure rolls back helper, wrapper, context, CLI, and companion. The first
transition from v0.130.x or older requires an ordinary exact-tag update on each
host and migration to the exact machine-global wrapper command before the
governed fleet pass; otherwise it refuses before download or mutation. Older
fleet-update releases v0.100.0-v0.130.x used the compatible four-target
transaction and nine-line journal without that unavailable probe; the current
client does not target them.

Targets v0.134.0 and newer publish machine-global auth as a private,
content-addressed generation containing the release-matched Shipyard binary,
helper, wrapper, and typed context. Starting with v0.137.0, the generation also
contains the mandatory release-matched `pr-close-guard` and uses the mutually
exclusive `auth-selector-v2` contract. Fleet clients from v0.134-v0.136 must
reject that target before publication; upgrade the controlling client through
the supported exact-release path before the governed fleet transaction. The
first v0.137 activation publishes a digest-bound regular-file trampoline only
after legacy readers drain. Later updates leave that public file untouched and
atomically move a separate owner-private generation selector. The trampoline
reads that selector once and executes the immutable selected wrapper, which
resolves every sibling from the same generation. The v4 journal binds the
trampoline, selector, and complete cohort while retaining bounded v2/v3
recovery compatibility. Crash recovery rolls back an unvalidated generation
and rolls forward a validated or committed one. A rollout must not delete a
published generation because an already-open wrapper may still need its
siblings. Record generation count, generation bytes, and free disk for every
host; reader-aware generation garbage collection is a separate dry-run-only
follow-up.

Keep machine-global `token_command[0]` on that stable public `ghapp`
trampoline, never on an immutable generation member. If a v0.137-era install
left the command pointing directly at a generation wrapper, use `shipyard auth
helper-argv --wrapper <public-ghapp> --repo <owner/repo>` for the bounded
repair. It rewrites only that command argument after validating the complete
generation manifest and installed member digests, proving the live selector
still names the configured generation under the writer-domain lease, and
re-reading the configuration before publication. Selector drift, an
unmanifested or tampered member, or an invalid public trampoline refuses with
no mutation. The repaired TOML remains an owner-private regular file at mode
0600.

Native delivery also requires fresh exact-head/base-SHA GitHub App installation
authority and a live terminal checkpoint. cmux workspace moves preserve surface
identity; static labels and HerdR environment metadata do not grant authority.

Terminal reconciliation keeps terminal outcomes typed. A merged PR requires
its exact merge commit and merge timestamp. A PR closed without merging
requires the exact close timestamp and absent merge evidence; Shipyard records
that as `closed_unmerged` and never treats it as successful integration. Both
paths retain the exact head/base check and the second authenticated read under
writer custody before mutation.

| **A ship-state or queue file reads back empty after a reboot** | Every state write now goes through `src/durable_file.rs` (sync the temp file, rename, sync the directory). A new writer that hand-rolls `NamedTempFile` + `persist` skips the syncs; route it through `durable_file::replace_json` instead. |
| **A lane job was running when the host rebooted** | On a host with machine-global `[queue.boot_requeue] enabled = true` (off by default), the first supervisor tick after the reboot returns it to `Pending` once (`shipyard queue` shows `interrupted: host reboot, requeued once at <UTC>`; marker in `queue-workers/boot-requeue/`), because its receipt names an earlier boot. Older receipts without a boot id, or a second reboot of the same job, still complete `UNCERTAIN`. Restart the daemon; never hand-edit `queue.json`. |
| **Triage a steward exception without a resident agent** | `shipyard runner recovery-worker` inspects/revalidates one durable exact-head request without launching a model; add `--apply` for one bounded phase-1 classification attempt, or `--drain --apply` for the bounded current snapshot. Policy is machine-global only; Shipyard constructs a tool-disabled argv, clears the inherited environment, uses a global model lease and overall deadline, and accepts strict JSON that can classify/escalate but cannot authorize repairs, paths, or tests. Provider/quota failures terminalize with distinct authentication or transport classes; unsafe findings escalate; neither blocks unrelated PRs. A future alternate-provider attempt remains bounded and explicit; no implicit provider switch occurs. |
| **Understand daemon shadow observation** | With an existing work ledger, the daemon observes policy-covered native nonterminal exact PR heads even with zero IPC subscribers; inert imported history is never scheduled. Relevant webhooks debounce for 2s with a 10s maximum burst age; overflow is requeued. An 8-target round-robin catch-up runs every 5m; exact-target cooldown, four-read concurrency, and a rolling-hour request ceiling with worst-case page reservation bound cost. Each exact target uses producer-provenanced pagination through exact-repository auth loaded only from trusted machine-global configuration, exhaustive through 1,000 contexts and fail-closed beyond; request evidence counts every page. Token-helper preparation is separately bounded and cached, and pre-command failures do not count as requests. Only changed snapshots and redacted fetch failure/recovery transitions emit `shadow_observation_transition` to IPC and the retained supervised daemon stderr log, including exact-head, API-cost, latency, policy-revision, and zero-model evidence. Repeated failures stay quiet. This phase cannot write GitHub, the ledger, or Linear; publish a wake; activate; or dispatch. |
| **Recognize an assigned-capacity dispatch wedge** | The daemon can publish one durable `dispatch_wedge` actionable wake after two stable observations prove that the exact current merge-queue job remains queued with no assigned runner while a compatible runner is online and idle. Authority binds repository identity, PR/head, merge-group head, run/attempt/job, labels, queue position, policy, and the final authenticated PR/queue reread. Head movement, regenerated/dequeued groups, incomplete pagination, label mismatch, busy/offline capacity, or ambiguous evidence refuses publication. Restart preserves the observation deadline and exact pending publication; a failed or capacity-less observation gets a bounded durable follow-up. This is diagnosis and escalation only: it does not cancel, requeue, mutate selectors or runners, reorder GitHub's queue, or retry work. |
| **Run sandbox E2E beside production Shipyard safely** | Each protected queue/supervisor/ship mutation holds the shared host-global writer-domain lease only for its critical section; streamed logs reacquire per append, while idle daemons and read-only commands own no lease. Sandbox E2E keeps the fair-entry turnstile and data-domain lease exclusive from snapshot through contamination assertion. A production mutation waits boundedly, then exits `75` with `sandbox_writer_domain_overlap` instead of racing evidence. If the guardian refuses before transition because production workers are active, classify the canary as safely deferred only through `scripts/sandbox_admission_deferral.py`; its exact receipt, installed hash, mutation-probe path, lease absence, daemon PID, and live process start identity must all agree at both workflow checkpoints. That admission deferral is INFRA/retryable and does not justify rerunning the production job. The macOS guardian observes only the exact no-holder/contended ambiguity through a bounded stable-idle window while continuously fencing production identity, binary, config, and active workers; any holder or drift still fails closed. If a corrected-path cleanup retains the host lease solely because workers appeared after its mutation proof, the launchd-owned guardian may reconcile it without a model: authenticate the unique prior ready/mutation/final receipts, preserve exact production identity and configuration while workers drain, prove stable idle again immediately before removing the exact device/inode/ctime plus cryptographically random lease generation, and publish a durable pending/terminal receipt. Removal first atomically detaches that generation under a unique tombstone name, then deletes only the revalidated detached identity; crash debris cannot authorize or block a later fixed-name lease and is retained for evidence rather than guessed away. A lease retained by a canary that never wrote its mutation fence is reconcilable the same way only when its receipts prove it never touched production (never quiesced or restored it, never armed or ran its mutation probe, no workers at admission, candidate dead) and the production it snapshotted was replaced out of band (daemon pid/start or installed binary changed, e.g. by a fleet update); the reconciliation then binds to the current production and its receipts say `reconciliation_basis: production-superseded` with `mutation_fence_proved: false`. With production unchanged, a fence-less lease stays fail-closed for an operator. A fenced lease whose production daemon was later replaced (restart or install) binds to the current production the same way (`production-superseded`), and a cleanup whose two writer-domain holder inspections both timed out (`lsof` on a loaded host) is reconcilable like the exhausted-deadline case; when the workflow's final receipt check fails it prints the guardian's `failure`, not a bare `false`. The guardian holds the host's fleet install guard (`fleet-auth-support.guard` in the production state dir) from before lease creation until its terminal receipt, so a fleet rollout defers (exit 75, no attempt spent) instead of replacing production mid-canary; the fleet rollout ledger never rewrites itself when nothing changed and takes the shared writer-domain lease for every real write, so it can never land inside a contamination audit (the audit stays strict; nothing in the ledger directory `fleet-reconcile/` is exempted); a canary that finds an install in flight waits 60s, then fails `FleetUpdateInProgress` (INFRA/retryable). A process that exits while being inspected is reported as `ProcessGone`, not a raw KERN_PROCARGS2 errno. Pre-generation legacy leases require explicit operator reconciliation; ambiguous, unexpectedly populated, live-owner, quiesced, identity-drifted, or foreign-holder cases remain untouched. A pending/deferred retained-lease result is only INFRA/retryable evidence, never physical-canary or release acceptance. After its terminal receipt proves the exact lease generation was removed, rerun only the targeted macOS Sandbox job; do not rerun the whole workflow or rebuild unchanged binaries. After cleanup, confirm daemon IPC liveness through a bounded exact-PID-fenced window and require the receipt's configured repositories rather than treating one status miss as death. The guardian must fsync its terminal receipt before self-unloading its exact launchd label; later runs may recover only a bounded set of inert, receipt-authenticated registrations, and terminal workflow paths must fail closed if a successful full inventory does not prove the current label disappeared. Keep failure artifacts inside explicit canary/runner temp roots. Do not add filename/PID/job-ID exemptions or delete either lock file. Restart v0.108.1 daemons during rollout because they hold the obsolete lifetime lease. |
| **Sandbox E2E times out waiting for `ready.json` and the canary has no `guardian.log`** | launchd never started the guardian. `launchctl print gui/$(id -u)/com.danielraffel.shipyard.sandbox-canary.<run>.<attempt>` shows `runs = 0` and `pended nondemand spawn = speculative`: a RunAtLoad launch is speculative, and a busy host can defer it indefinitely. The workflow kickstarts the guardian right after `launchctl bootstrap` for this reason, so never drop the `launchctl kickstart` line. Its final `if: always()` step boots out the run's label, so a failed run no longer leaves its job loaded. The guardian's `launchd_recovery` reports another run's registration it cannot recover (no or foreign receipt, a guardian that may still be running) under `warnings`, which never fail the run; only this run's own label and a removal it attempted and failed land in `errors`. |
| **Sandbox E2E fails at the host guard (`sandbox-e2e must run on M3`)** | The macOS Sandbox job pins itself to M3 by runner name, machine tag and the tartci fleet identity: `[host] id = "studio"` in `$TARTCI_FLEET_PROFILE` (default `~/.config/tartci/macos-fleet-profile.toml`). It never reads the live hostname, because macOS renames a host on a Bonjour name collision (`Daniels-Mac-Studio-m3` became `Daniels-Mac-Studio-m3-4.local`, which failed the old hostname `case`). The message names the profile, the identity it found and the hostname. If it fires, the job reached a host other than M3 (route it to `Shipyard-studio-02-sandbox`, or `Shipyard-studio-02` before that runner was split), or M3's profile lost its `host.id`; it is host identity, not the PR. |
| **Sandbox E2E fails at "Install pinned pytest" with `needs Python >= 3.10`** | The pinned pytest (`tools/sandbox-e2e/requirements.txt`) does not run on Apple's 3.9. Hosted legs get an interpreter from `actions/setup-python`; self-hosted legs take the first 3.10+ in the step's `PYTHON_CANDIDATES` (Homebrew and `/usr/local` paths, then `python3`). Install one on the runner's host. Do not lower the pytest pin to fit the old interpreter. |
| **Sandbox E2E fails at "Refuse a host with a wedged filesystem mount", or `guardian.log` shows a step `start` with no `done`** | A mount point's `stat` blocks in the kernel: on m3 (2026-10-20) the CoreDevice DeviceFS mount at `~/Library/Developer/CoreDevice/DeviceFS` wedged, and every `lsof` (which stats every mount) hung for good in state U; `timeout` and SIGKILL cannot end such a process, and each adds to the load average. `scripts/wedged_mount_preflight.py` makes a `stat`, a `statvfs` and a one-entry directory read on each mount in a child, names the mount and call that does not answer in 20s, and lists processes in long uninterruptible wait as context. A stat of the mount root alone is not enough: on m3 it returned for all 18 mounts while the DeviceFS server was still stuck, because the kernel can answer a root's attributes itself. A pass means those three calls returned, not that the host is healthy. A long U wait alone is not a wedge: macOS keeps some system extensions in U for days. The fix is on the host (force-unmount the mount, restart CoreDeviceService, or reboot), and it needs the host owner's go; rerunning only repeats the refusal. Do not run `lsof` or a recursive walk over `$HOME` on such a host while diagnosing; each one adds another stuck process. If the guardian meets a child that survives SIGKILL anyway, it abandons it and its receipt's `failure` names the child ("did not exit ... after SIGKILL"). |
| **Sandbox E2E fails at "Verify M3 guardian and production daemon invariants" although the guardian receipt says `completed`** | The production daemon's parent is checked by `scripts/production_daemon_parent.py`, never by a bare `ppid == 1`. On a daemon-launcher host (`shipyard daemon launcher install`) the daemon's parent is the resident `~/.local/libexec/shipyard/shipyard-daemon-launcher --mode shipyard daemon supervise --exec <installed>`, which launchd owns. Both shapes pass; any other parent (a candidate or sandbox supervisor, an `--in-place` hand-off, a launcher not under launchd) fails. If the launcher's argv contract (`launcher_arguments` in `src/daemon_launcher.rs`) changes, update the script and `scripts/test_production_daemon_parent.py` together. |
| **Drain cloud-queued macOS jobs to local when a slot frees** | `shipyard runner reroute-watch [--apply] [--once] [--interval N] [--flap-window N]` (observe-only without `--apply`; logs per-host capacity + candidate list; flap-guard, one-reroute-per-tick, slot/fail-closed) |
| **Runner provisioning: deregister a runner** | `shipyard runner remove --name <repo>-<tag>-NN --yes [--purge-dir]`; removal must use the compound `svc.sh uninstall`, not `stop`, so the LaunchAgent registration is removed before GitHub deregistration |
| **Self-update: check if a new release is available** | `shipyard update --check --json` |
| **Self-update: apply latest stable** | `shipyard update` (governed machine-global auth; downloads the tag-matched installer completely before execution) |
| **Self-update and refresh daemon after verification** | `shipyard update --to vX.Y.Z --refresh-daemon` |
| **Install a released ghapp wrapper fix** | `shipyard update` does NOT install the ghapp wrapper; only `shipyard runner fleet-update --to vX.Y.Z --all-hosts [--apply]` publishes a new auth generation. `shipyard update` and `shipyard doctor` (`ghapp-generation`) warn with that exact command when the live generation lags the CLI |
| **Self-update: pin / rollback to a specific tag** | `shipyard update --to v0.53.0` |
| **Self-update hits "rate limit exceeded"** | v0.68.0+ auto-uses `gh`/`GITHUB_TOKEN` auth; if still rate-limited (60/hr unauth, no `gh` login), run `gh auth login` or export `GITHUB_TOKEN` and retry. Not a missing-`.dmg` error. |
| **Stuck-runner: kill specific worker (with recovery)** | `shipyard runner kill --pid <pid> --reason "..." [--retrigger]` |
| **Stuck-runner: review past kills** | `shipyard runner kill --history` |
| **Stuck-runner: restore quarantined build after a misclick** | `shipyard runner kill --recover <event-id>` |
| Show logs for one target | `shipyard logs <job_id> --target windows` |
| Check merge readiness | `shipyard evidence --json` |
| Show latest command-evidence bundle | `shipyard evidence command --json` |
| Import recent GitHub Actions timing into runner metrics | `shipyard metrics import github --repo <owner/repo> --limit 20 --json` |
| Import tartci VM timing into runner metrics | `tartci runtime export --repo <owner/repo> | shipyard metrics import tartci --json` |
| Summarize runner timing history | `shipyard metrics summary --project <name> --json` |
| Summarize timing per physical host (fold ephemeral runners) | `shipyard metrics summary --project <name> --group-by host --json` |
| Show one bounded stewardship scorecard | `shipyard metrics scorecard --project <name> --since 30d --json` |
| Gate-minutes per merged PR, batch fullness, receipt reuse (live, read-only) | `shipyard metrics gate-cost --repo <owner/repo> --workflow <file> --gate-job <job> --since 48h --json` |
| Ask for agent-readable runner health findings (required gates vs advisory, job denominators, store freshness) | `shipyard metrics watch --project <owner/repo or name> --since 14d [--required <check>] [--fail-on-stale] --json` |
| Ask where a job class runs fastest and healthiest | `shipyard metrics advise --project <name> --json` |
| Compare runner timing before and after a change | `shipyard metrics compare --project <name> --before 7d --after 7d --split-days-ago 7 --json` |
| Bump job priority | `shipyard bump <job_id> high` |
| Cancel a job | `shipyard cancel <job_id>` |
| List cloud workflows | `shipyard cloud workflows --json` |
| Show cloud defaults | `shipyard cloud defaults --json` |
| Dispatch a cloud workflow | `shipyard cloud run build --json` |
| Dispatch only if remote matches HEAD | `shipyard cloud run build --require-sha HEAD --json` |
| Check whether changed-surface reuse is live | `shipyard reuse switch --json` |
| Opt a target into warm-pool reuse | set `warm_keepalive_seconds = 600` under `[targets.<name>]` (see "Warm-pool reuse" below) |
| Inspect warm-pool entries | `shipyard targets warm status --json` (host-pool entries include the selected `member_id` when known) |
| Drain the warm-pool (force cold-start everywhere) | `shipyard targets warm drain --yes` |
| Force cold-start for one ship only | `shipyard ship --no-warm` (or `shipyard run --no-warm`) |
| Global warm-pool kill switch | `SHIPYARD_NO_WARM_POOL=1` in the environment |
| Retarget one lane on an in-flight PR | `shipyard cloud retarget --pr <n> --target macos --provider github-hosted` (dry-run; add `--apply`) |
| Add a new lane to an in-flight PR | `shipyard cloud add-lane --pr <n> --target windows [--provider github-hosted]` (dry-run; add `--apply`) |
| Rescue a PR whose runs are wedged on a self-hosted runner | `shipyard rescue <pr>` (preflights + dispatches a replacement before cancelling the old run; add `--dry-run` to preview, `--rerun-failed` for completed cancelled/failed/timed-out runs, which re-runs a `pull_request` run in place and dispatches a replacement for any other; omit `--to` to re-resolve a replaced leg local-first, or pass `--to <provider>` to force) |
| Rescue every stuck run repo-wide | `shipyard rescue --all-stuck` |
| Reap superseded ("zombie") merge_group runs still holding a runner | `shipyard rescue --superseded-merge-group` (audit-only; add `--apply` to cancel) |
| Same-PR ship refused by a killed worker (`SamePrShipRunning`) | v0.68.0+ auto-reaps the stale `running` queue job after ~180s — just retry `shipyard pr`. See the `shipyard` skill's "Legacy Queue Recovery: killed-worker stale-running reaping". Don't run two `shipyard pr`s for one PR concurrently. |
| PR stuck in-flight forever (never auto-merges after a host reboot / daemon crash) | `shipyard ship-state list` or `shipyard status` flags it `ORPHANED? [<evidence>]` — cross-referencing the queue: `queue_stale` (dead worker heartbeat) / `queue_terminal` (worker ended without finalizing) surface in ~3m; `queue_absent` / `time_fallback` are time-gated (default 45m, `[ship_state] orphan_stale_minutes`). A live or pending worker is never flagged. Re-run `shipyard ship <pr>` to re-validate (this clears any `abandoned` marker), or `shipyard ship-state discard <pr>` if truly dead. Detection is report-only; the daemon can optionally abandon a `queue_stale` orphan (so auto-merge stops waiting) via `[ship_state] auto_resume = true` (default off, fail-closed, never re-dispatches, re-reads the queue live under the per-PR lock so a concurrent re-ship is spared). Records are reconciled against the PR itself before being reported: one whose PR already MERGED or CLOSED prints `RESOLVED [merged|closed]` (no verdict is owed — it blocks nothing, just discard it) rather than `ORPHANED?`, so the flagged list is only PRs that really are waiting on Shipyard. An unreadable PR state fails closed and stays flagged. See the `shipyard` skill's "Orphaned ship-state reporting". |
| Skip a version-bump gate | `shipyard pr --skip-bump sdk --bump-reason "docs only"` |
| Skip a skill-sync gate | `shipyard pr --skip-skill-update ci --skill-reason "mechanical"` |
| Deliberately skip one lane | `shipyard run --skip-target windows` (repeatable; no probe run) |
| Make a lane opt-in (off unless requested) | `[targets.<name>] default = false`; request it with `shipyard pr --target <name>` / `ship --target` / `run --targets`. With every target opt-in, `pr`/`ship` push, open and arm MERGE, queue nothing, and print `validation: delegated` (the required checks decide). See `docs/targets.md` "Opt-in targets". |
| Proceed with unreachable lanes (VALIDATION GAP) | `shipyard run --allow-unreachable-targets` (prints a loud warning; exits 3 without the flag) |
| Inspect tracked cloud runs | `shipyard cloud status --json` |
| Environment check | `shipyard doctor --json` |
| A primary checkout stuck mid cherry-pick / merge / revert / rebase / am, or with a conflicted index, for over an hour | `shipyard doctor` ("Git checkouts": this repo's primary, its pulp/Shipyard/tartci/vellum siblings, `doctor.git_checkouts`). Run its backup commands, then its abort command, and only if nobody is still finishing the operation; doctor itself never aborts |
| Probe SSH runner reachability | `shipyard doctor --runners --json` |
| Inspect GitHub REST + GraphQL rate-limit buckets (both separately) | `shipyard doctor --rate-limit --json` (`--repo OWNER/REPO` when remotes are ambiguous) |
| Inspect effective GitHub auth only | `shipyard auth doctor --json` (`--repo OWNER/REPO` when remotes are ambiguous) |
| Export/import GitHub auth config only | `shipyard auth export --output shipyard-auth.toml` / `shipyard auth import shipyard-auth.toml --scope local` (preserves typed ambient/privileged binary authority; import replaces only the auth table) |
| Explain log/artifact retention without mutation | `shipyard cleanup` (dry-run default; includes action reasons, protected evidence, and byte watermarks) |
| Apply bounded terminal-log retention | `shipyard cleanup --apply` (gzip closed logs; pressure-deletes successful terminal jobs only; honors `.shipyard-retain`) |
| Serialize an indefinite incident/audit pin | `shipyard cleanup --pin <job-id>` (do not raw-`touch` the marker while cleanup can run) |

Cause archives use the separate `shipyard cause prune` command. It is
dry-run by default, age/size bounded, and fail-closed for unmarked or frozen
archives; `--initialize` is an explicit enrollment of a mutable operational
copy. The optional macOS cleanup installer schedules only these local,
read-only/retention passes and records a durable receipt; it never arms,
enqueues, merges, or posts GitHub state.
| Wait for a release to fully upload | `shipyard wait release v0.23.0 --timeout 900 --json` |
| Wait for a PR's required checks to go green | `shipyard wait pr 151 --state green --timeout 1800 --json` |
| Wait for a workflow run to finish | `shipyard wait run 223344 --success --timeout 1200 --json` |
| Wait for a durable Shipyard job to pass | `shipyard wait job sy-20260901-example --success --timeout 1200 --json` |
| Mark a target advisory | `[targets.<n>] advisory = true` in `.shipyard/config.toml` (see "Advisory lanes" below) |
| Flip lane policy for one PR | `Lane-Policy: <target>=required\|advisory` trailer on the tip commit |
| List quarantined targets | `shipyard quarantine list --json` |
| Quarantine a flaky target | `shipyard quarantine add <target> --reason "..."` |
| Remove from quarantine | `shipyard quarantine remove <target>` |

The steward defaults to treating case-insensitive `5·unresolved` as an
unresolved-provenance authority blocker. It reports `provenance_blocked` and
makes no mutation until a current-head revalidation sees the label absent.
Repeat `--provenance-blocking-label <label>` for another explicit vocabulary.
The blocker precedes opt-out, and the final force-cancel boundary revalidates
current PR provenance and management authority even after a restart.

### Pulp zero-job recovery

Use `runner zero-job-recover` only when Pulp's exact `Build and Test`
`pull_request` run remains REST `queued` or `pending` with no conclusion for at least 45 minutes and exhaustive
`filter=all` inspection proves that it materialized zero jobs. Supply the exact
PR and run IDs; dry-run is the default. Apply mode first persists the
non-required `shipyard/zero-job-redispatch` status on the immutable head, then
re-reads the complete selector before its only second write: dispatching
protected-main `.github/workflows/build-macos.yml` with the PR, ref, exact head,
source run/attempt, recovery marker, and `github-hosted` runner input.

Apply is accepted only inside the live serialized protected-main `Shipyard
merge steward` Actions workflow. Shipyard verifies its exact workflow ref,
event, head, run ID, and attempt against GitHub both before the receipt and
immediately before dispatch. The receipt binds that controller run/attempt and
the full candidate fingerprint.

The command is Pulp-only and requires the same-repository open non-draft PR,
the managed label plus successful exact-head steward handoff, main's GitHub
Actions-owned required `macos` context, the exact workflow identity, exactly
one active same-head run, and no existing `macos` check or recovery receipt.
Forks, provenance/opt-out labels, truncated observations, head or governance
drift, and ambiguous writes fail closed. A receipt is spent before dispatch;
if the dispatch response is lost or fails, never retry that head. This command
does not cancel, rerun, enqueue, label, push, merge, coalesce, or mutate TartCI.

## tartci local VM routing profiles

When a repo uses tartci-backed local VM lanes, inspect the profile before
changing GitHub variables or dispatch inputs:

```sh
tartci profile explain normal-local-fast --repo Generous-Corp/pulp --json
tartci profile plan normal-local-fast --repo Generous-Corp/pulp --json
tartci status --json
```

tartci owns host-local facts: Tart/QEMU providers, capacity, golden/cache
state, and target-to-`runs-on` mappings. Shipyard owns fleet routing: read each
host's tartci status, choose one concrete target from the ordered fallback chain,
then apply that selector through repo variables or `workflow_dispatch`.

Do not pass a fallback chain into GitHub Actions. GitHub cannot change `runs-on`
after a job queues. Pulp workflows should receive one concrete selector per run.

For a routing PR whose external proof is incomplete, use the configured
per-PR opt-out label only after explicitly dequeuing the PR or disabling its
already-armed native auto-merge and confirming admission is gone. The label
prevents future steward admission; it does not disarm existing admission. A
repository-wide merge-queue hold is for incidents, not one routing PR.

For Pulp's normal fast profile, local ARM64 PR lanes are fast feedback and
GitHub-hosted nightly Intel Linux/Windows lanes are compatibility surveillance.
Windows QEMU on Apple Silicon is Windows ARM64; x64 MSVC/Prism execution is
smoke/debug until proven and should not replace `windows-latest` authority.
Coverage must use dedicated ephemeral labels, not warm bare-metal build pools.

Keep non-macOS failure work bounded when the active objective is macOS delivery.
Capture the exact head, run/job identity, failing test, and a short causal log
excerpt; allow one focused reproduction or targeted retry. If the result is
unrelated or intermittent, record it in the durable workstream and continue the
macOS-critical path instead of broadening the active PR. Keep the failure and
its repair lane-scoped: it may block only the artifact or release contract that
explicitly depends on that lane. Globally block unrelated lanes only for rare,
proven shared-integrity risks such as artifact corruption, schema
incompatibility, or false-green merge authority. Routine status monitoring is
model-free.

Make platform focus repository-scoped rather than a global Shipyard
assumption. Pulp, Forge, and Vellum currently treat macOS as the primary
delivery lane and Linux/Windows as independently repaired compatibility lanes.
Other repositories may select different primary, artifact-required, advisory,
or globally coupled platforms through trusted repository policy. Do not infer a
cross-lane block when that policy is missing or ambiguous; fail closed only for
the affected artifact contract and surface the configuration gap.

For local x64 Linux, keep selector policy in the checked-in `normal-local-fast`
profile and run the external Shipyard health operator documented in
`docs/pulp-local-linux-lease.md`. The trusted merge-group namespace renews
`PULP_LOCAL_LINUX_LEASE_UNTIL` only while the exact disposable Mac Pro selector
has idle capacity for the full live merge-queue admission burst after queued
reservations; all other observations clear the variable and new jobs fall back
hosted. Its first target must carry `pulp-auto-linux-x64` and its runner prefix
must be exactly `pulp-ci-ephemeral-`.

A future PR route must use the fully separate PR-safe tuple selected with
`--context pr`: `PULP_PR_SAFE_LINUX_LEASE_UNTIL`,
`pulp-pr-safe-ephemeral-`, and `pulp-pr-safe-linux-x64`. Shipyard rejects target
selectors that carry both capability labels. The PR-safe lane must remain
advisory because its declared burst is a reviewed capacity budget, not an
atomic or GitHub-enforced PR admission cap. Broad/near-miss prefixes and mixed
control tuples fail closed. Renewal also refuses any inventory where a
selector-eligible runner sits outside its approved prefix or carries the
opposite capability. Never reuse either lease for secret-bearing or
`pull_request_target` jobs.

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

## Runner Metrics For Agents

Runner metrics are optional and provider-neutral. Use them when an agent needs
historical context before changing CI routing, cache policy, or monitoring
cadence. Shipyard owns the local SQLite store and query surface; tartci, GitHub
Actions, local commands, SSH targets, or other VM managers can feed the store.

For GitHub-hosted history, import recent job timings:

```sh
shipyard metrics import github --repo Generous-Corp/pulp --limit 50 --json
shipyard metrics watch --project pulp --since 14d --json
```

For tartci VM history, export runtime records from tartci and import them into
Shipyard:

```sh
tartci runtime export --repo Generous-Corp/pulp |
  shipyard metrics import tartci --json
shipyard metrics summary --project pulp --json
shipyard metrics scorecard --project pulp --since 30d --json
```

The `summary`, `scorecard`, `watch`, `advise`, and `compare` commands return
structured JSON intended for agents. `scorecard` is the concise project-level
view; it reports telemetry that Shipyard does not collect as `unavailable`
rather than inventing a value. Treat insufficient-sample findings as "keep
collecting", not as proof of a regression. Escalate only when the finding
includes enough samples and a material delta for that repo/lane.

Every `watch` share is over job rows judged by the job's own conclusion, never
the workflow run's (an advisory red job turns a run red while the required
gate is green). Read `denominator` for the per-window job counts and `gate`
for `required` / `advisory` / `unclassified`; the required set comes from
`--required` or `[governance] required_status_checks`. `advise` keys lanes by
resolved job name and physical host, counts only success/failure, and says
`no_healthy_lane` (with per-host failure rates) when a sampled gate is simply
failing too often; `insufficient_healthy_samples` now means fewer than 3
decided jobs. Use `summary --group-by host` when rows came from
`metrics import github`, whose host column is otherwise the ephemeral runner.

Read `freshness` before any verdict. `summary`, `watch`, `advise` and
`scorecard` lead with `STALE: last github import <ts> (<age> ago)` (JSON:
`freshness.status` = `fresh|stale|empty`) when the newest imported sample is
older than `--stale-after` (default 24h, or `[metrics] stale_after`). A stale
store turns every window into "insufficient samples"; that is a missing import,
not a lane problem — run `metrics import github` or have the operator enable
the daemon's `[metrics.import]` job (machine-global config, default off).
GitHub metrics imports skip malformed workflow-run identity records and report
`skipped_runs`; they continue importing valid jobs. Current GitHub production
imports attach no authenticated `production`/`synthetic` provenance, so rows
remain `unknown` and `qualified_jobs: 0` is an unavailable measurement, not a
claim that production had no jobs. Do not infer provenance from event, repo,
workflow, or runner fields. Build provenance reads use `git --no-optional-locks
status` so concurrent Git operations do not contend on `.git/index.lock`.

`--fail-on-stale` exits 3. `--project` accepts `owner/name` or the short name;
both reach the same rows, and `empty` usually means a mistyped key.

`shipyard metrics gate-cost` is the merge-throughput view and reads GitHub
live, not the metrics store. Its headline is required-gate wall minutes (PR-head
and merge-group runs of one workflow/job, every attempt, failures included)
divided by PRs merged into the base branch. It also reports merge-queue batch
fullness against the ruleset's `max_entries_to_merge` and the share of
merge-group runs whose `shipyard-receipt-decision/v1` said `reuse`. Run it from
inside a checkout of the repo (credentials resolve by cwd); a 48h window of a
busy repo is several hundred API reads, and a cold 66h Pulp window took 810 s.
Reads are bounded: `--max-reads N` (default 300; each `--paginate` call counts
once) stops cleanly at N and marks the report `partial` (a `PARTIAL:` line, a
`partial` JSON field and a `read_budget` telemetry gap); the figures then
understate the window. Before reading, it prints an estimate (listing pages,
one jobs read per run, three per merge-group run, ten fixed; the cache is
ignored) and refuses with exit 2 when the estimate exceeds the default cap,
unless `--max-reads` is given. `--cached-only` sends no GitHub reads: it reports
the window of the newest live run of the same length from the local cache
(runs whose jobs are not cached are missing; always partial) and fails if none
exists. Neither flag is a substitute for a narrower `--since`.
Settled answers (jobs of a completed run attempt, annotations of a completed
check run, commit parents) are cached under the state dir, so a repeat run
reads only what is still in flight; the last line (`reads:`, JSON `reads`)
says how many requests went to GitHub and how many the cache served. Use
`--no-cache` to force every read live. A short page is an error, never a
smaller number. A merge-group run with no decision counts as not
reused and appears under `telemetry_gaps`, as does queue-depth history, which
GitHub does not record. The `created=` run listing is cross-checked against the
plain event listing; a `run_listing` gap means GitHub answered the filtered
listing short (seen live: 11 of 624 `pull_request` runs) and the missed runs
were added. A `gate_job_name` gap means some runs had no job named exactly
`--gate-job`: cancelled before the gate started (GitHub leaves every name
unevaluated; counted as one unstarted attempt), ran under an unevaluated name
(counted, but make the workflow's gate `name:` a literal again), or no gate job
at all.
If PR-head numbers collapse without either gap, rerun before acting on them.

When debugging GitHub imports, remember that Shipyard invokes `gh api` with
absolute `/repos/...` paths and forces `-X GET` when query parameters are passed
with `-f`; without `-X GET`, `gh api -f` can POST and produce misleading 404s.

## GitHub Auth Diagnostics

Before blaming ambient `gh auth status`, check whether the machine-global or
untracked `.shipyard.local` config has `[github.auth]`. A tracked layer may not
set github.auth: Shipyard refuses one in `.shipyard/config.toml` (or a committed
`.shipyard.local/config.toml`) and names where to move it. The same refusal
covers `[host_class.*]` (runner capacity, reroute-watch, fleet-status, and
`ship`'s VM-slot admission) and `[pr_watch.digest] command`, `[pr_watch.handback]
cmux_path` and `[pr_watch.handback.hosts]` (every `pr-watch` subcommand): each
names a program this machine runs or a host it reaches. Shipyard can inject env or command-helper tokens into its
built-in `gh` subprocesses as `GH_TOKEN`, including helpers that mint GitHub
App installation tokens. `shipyard doctor --rate-limit --json` reports the
effective source and rate-limit buckets. For GitHub App or fine-grained tokens,
permissions may not be locally inspectable, so verify Actions: Read and write
on the token/App when cloud retarget or handoff fails with auth/scope errors.
That doctor command actively resolves configured auth, so command helpers may
run and GitHub App helpers may mint installation tokens.

The `github-auth` doctor row distinguishes a context-dependent placeholder from
a genuinely broken source (presentation only — operational auth still never
silently falls back). A `token_command` using `{repo_slug}`/`{repo_name}` that
can't resolve in a repo-less context (`doctor`) reads as **green** with a
hint to pin `--repo <owner>/<name>` for account-wide Apps, because it resolves
normally inside a repo. The **daemon** resolves `{repo_slug}` from its served
`--repo` (the registrar hints it), so live-mode webhook registration mints a
token from a repo-less CWD instead of failing on "placeholder requires
remote.origin.url" (which left live mode stuck on "updates paused"). Any other
resolution failure stays **red** and now tells
gh-only users they can simply drop `[github.auth]` to use ambient `gh`. The
`nsc` row is likewise optional: green "not configured (optional)" unless a
Namespace provider is configured (`cloud.provider` or a per-target `provider`).
The `gh-scope` row is green-informational for configured Env/App/helper tokens
(whose scopes can't be inspected locally) — same treatment as a fine-grained/app
token under ambient `gh` — keeping the "verify Actions: Read/write" reminder in
detail rather than showing a red ✗ that only the rare configured-token user sees.

GitHub App installation tokens are the preferred path for high-volume
inspection because Shipyard injects them into its built-in `gh` subprocesses
and REST/GraphQL fallback paths. Do not silently fall back to ambient user auth
for polling, watch, retarget, or diagnostics. Ambient auth is restricted to
documented low-volume mutations after the exact App integration-permission
denial: pull-request creation after both GraphQL and REST fail, and steward
handoff writes. Shipyard removes `GH_TOKEN` and `GITHUB_TOKEN` and selects a
direct native `gh`, skipping script/wrapper shims. If PATH discovery is not
appropriate, configure an absolute native `github.auth.ambient_gh_binary`;
never point it at a `ghapp` wrapper.
PR merge stays on the configured token and native merge queue. A GraphQL probe
failure may use REST for read-only identity recovery, but never as automatic
classic merge authority.

When one App has installations on multiple accounts, require an exact
`{repo_slug}` in the configured token command. The helper must resolve that
repository's installation; a fleet-wide fixed installation id is not valid
routing. Shipyard caches helper results under the expanded repo-specific argv,
and absent repo provenance must fail closed. Preserve an absolute policy-pinned
`ghapp` wrapper as `token_command[0]` and update its implementation in place.
Shipyard's remaining argv must select the wrapper's `token --repo {repo_slug}`
mode; the audited `shipyard-v1` tartci CLI commands and guards remain intact.
The wrapper is not a general `gh` drop-in; use ambient native `gh` for an
operator command outside its explicit command/subcommand/flag grammar. Keep
the App key and cache current-user-owned at `0600` inside current-user-owned
`0700` directories, and keep token material in environment/stdin rather than
process argv. Run live-evidence guards with that exact repo-routed App token,
after mint/cache resolution but before native `gh` executes the command. Bind
their `GHAPP_REAL_GH`/merge probe to the wrapper's selected native binary, and
dispatch the PR-close guard for every command so its REST/GraphQL/issue aliases
cannot bypass inspection.

**`ghapp` identity: bind before you blame permissions.** The App token is
minted for ONE installation, chosen from the command's own target (`--repo`,
a PR URL, `api repos/OWNER/REPO/...`), else `SHIPYARD_GHAPP_REPO`, else its
fleet alias `SHIPYARD_GH_APP_REPO`, else `GH_REPO`, else the current checkout.
From `~/Code/tartci`, `ghapp api orgs/Generous-Corp/...` would use the
danielraffel installation, so ghapp now refuses it before calling and says to
run `GH_REPO=Generous-Corp/<repo> ghapp ...`. A 403 that ends with
"This is an identity mismatch, not proof that a permission is missing" means
rebind and retry; only "the installation for <repo> lacks this permission"
means a permission is actually missing. Details: `docs/github-app-quota.md`.

The bounded App-authenticated publication exception is
`ghapp release upload <tag> <files>... --repo OWNER/REPO`. It accepts only an
existing release, stable private snapshots of non-symlink regular files, and
an explicit repository. `--replace-existing` is the sole bounded overwrite
flag, translated to native `--clobber` only after those checks; native
`--clobber`, lifecycle creation/deletion, and tag retargeting remain outside
the privileged grammar.
The local macOS release script calls `ghapp` for both signed-asset and
checksum uploads; native `gh` rejects the wrapper-only replacement flag.
It resolves the absolute wrapper from the runner process account's home, not
an inherited `HOME` that may point at another user's private checkout.

## Supervised-Push Signal (`SHIPYARD_PR_RUNNING=1`)

Every `git` / `gh` subprocess spawned by `shipyard pr` / `ship` /
`auto-merge` / `overflow` / `wait` runs with `SHIPYARD_PR_RUNNING=1`
in its environment. Consumer-side pre-push hooks (notably
[`danielraffel/pulp#1406`](https://github.com/danielraffel/pulp/pull/1406))
use this to differentiate a Shipyard-orchestrated push (full local
validation, version-bump gate, etc.) from a raw `git push` that
bypasses those gates and turns CI into the discovery channel.

Quick smoke from a checkout that wants to verify the hook side:

```sh
SHIPYARD_PR_RUNNING=1 git push --dry-run    # what shipyard pr looks like to the hook
unset SHIPYARD_PR_RUNNING ; git push --dry-run    # what a raw push looks like
```

The marker is set inside `src/supervised.rs` and routed through
every supervised spawn site. Diagnostic subcommands (`doctor`,
`pin`, `runner`, `cleanup`) intentionally do not set it. See
`skills/shipyard/SKILL.md` → "Supervised Subprocess Marker" for the
helper API.

Supervised pushes also use an OpenSSH server-alive probe when the caller has
not supplied `GIT_SSH_COMMAND`. Git opens its transport before invoking the
consumer's pre-push hook; without keepalive traffic, an hour-long local gate can
finish successfully only to find GitHub closed the idle connection. Preserve a
caller's explicit SSH command rather than replacing its identity/proxy policy.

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

## Runner Provider Defaults

Shipyard's own workflows default to GitHub-hosted runners for Linux, macOS, and
Windows. Namespace is optional and account-dependent; do not assume `nsc` or
Namespace capacity is available. If a workflow or repo variable still points at
Namespace during an outage/account-expired period, set
`DEFAULT_RUNNER_PROVIDER=github-hosted` or pass `-f runner_provider=github-hosted`.

Explicit `*_runner_selector_json` workflow-dispatch inputs can still route
trusted jobs to self-hosted GitHub Actions runners, such as a local Mac or SSH
VM fleet. Do not add hidden repo-variable fallbacks that silently override the
GitHub-hosted default; a trusted self-hosted run should be an explicit per-run
choice. GitHub dispatches by `runs-on` labels; SSH is only the management layer
for those machines.

### The `local` provider (self-hosted Mac)

`scripts/ci_matrix.py` recognizes a third provider, `local`, alongside
`namespace` and `github-hosted`. Set it the same way — repo variable
`DEFAULT_RUNNER_PROVIDER=local` or per-dispatch `-f runner_provider=local`.
It routes the **macOS ARM64** leg to the maintainer's self-hosted Mac via the
built-in label set `["self-hosted","local-mac"]`; Linux and Windows have no
local box, so they transparently degrade to their GitHub-hosted labels (the
resolved `provider` for those rows reports `github-hosted`). Override the macOS
selector with repo var `LOCAL_MACOS_ARM64_RUNS_ON_JSON` if a different label set
is needed. An explicit `*_runner_selector_json` input still wins over the
provider default. This is *not* a hidden fallback — `local` only takes effect
when explicitly requested, and the default remains GitHub-hosted.

**Fork pull requests skip self-hosted legs.** Repository variables reach
fork PRs, so `ci.yml` and `sandbox-e2e.yml` pass
{% raw %}`PR_HEAD_REPO: ${{ github.event.pull_request.head.repo.full_name }}`{% endraw %} to the
resolver. When `GITHUB_EVENT_NAME` is a pull request and that head differs from
`GITHUB_REPOSITORY` (or is missing), any target that would resolve to the
`local` provider or a `self-hosted` selector is dropped from the matrix
(provider `skipped`, empty selector) with a `::notice::`; it is never moved to
GitHub-hosted. That covers the Sandbox M3 canary. To run those legs, a
maintainer pushes the reviewed commits to a branch of this repository.
Same-repo PRs, pushes, and dispatches resolve exactly as before.
This stops repository variables from routing fork code onto the host runners;
a fork that edits the workflow is still stopped only by the fork-PR approval
setting (all external contributors), which must stay on.

**The Sandbox M3 canary runs only for trusted code.** The self-hosted macOS
leg of `sandbox-e2e.yml` runs as the M3 owner, in the owner's GUI session
beside the production daemon (it `launchctl bootstrap`s into `gui/$(id -u)`).
`scripts/ci_matrix.py` (`is_trusted_sandbox_event`) keeps that leg only when
`GITHUB_REF` is `refs/heads/main` and the event is a `push` or a
`workflow_dispatch` (a dispatch can name any branch, so a dispatch of another
ref is untrusted too). Every other event or ref, a same-repo pull request
included, drops it from the matrix with a
`::notice title=Sandbox M3 canary::`; the Linux leg and a GitHub-hosted macOS
leg are unaffected, and `ci.yml` is unaffected. A dropped leg creates no check
run, so nothing waits on a pending `Sandbox macOS ARM64 [local]`; no ruleset or
branch protection on Shipyard's `main` requires it. Branch code reaches the
canary only after it merges; to rerun it on main, dispatch Sandbox E2E on
main (`gh workflow run sandbox-e2e.yml --ref main -f runner_provider=local`).
The local selector is exactly `["self-hosted","shipyard-sandbox-m3"]`; a
`LOCAL_MACOS_ARM64_RUNS_ON_JSON` or dispatch selector does not change it. On
M3 the canary runs on the owner runner `Shipyard-studio-02-sandbox` (labels
`shipyard-sandbox*` only, no `local-mac`); `fleet-move-runner` splits it off
`Shipyard-studio-02`, which moves to the `ci` user without those labels. The
workflow's runner-name guard accepts both names. The workflow-side gate is
not the boundary, since a pull request can edit the workflow: the sandbox
runner's own job-started hook (`ACTIONS_RUNNER_HOOK_JOB_STARTED`, installed
by `fleet-move-runner` in the runner folder) fails any job that is not a push
or dispatch of `danielraffel/Shipyard` `refs/heads/main`.

**The macOS signing job builds with a fixed, pinned toolchain and fresh crates.**
`sign-and-upload-macos` never uses the runner user's `~/.cargo` or `~/.rustup`.
`scripts/ci_macos_release_rust.py` installs rustup (from a `rustup-init` pinned
by version and SHA-256) and the exact toolchain in the job's `env:`
(`SHIPYARD_RELEASE_RUST_TOOLCHAIN`) under `~/.shipyard-release-rust` on the
runner user, holding a `flock` on `.install.lock` so two jobs on one host never
install at once. It verifies `rustc`/`cargo --version`, makes the toolchain
read-only, records its tree digest, and on later runs reuses it only when the
digest still matches. A changed digest on a complete install fails the job with
an `::error::` (remove the toolchain dir and its `toolchain-*.sha256` to
reinstall); only an incomplete install is reinstalled. An installed `rustup` is
reused only when it is byte-identical to the pinned `rustup-init`, and rustup's
download servers are pinned to `static.rust-lang.org`. The build puts
the toolchain's own `bin/` first on `PATH` (no rustup proxies), and `CARGO_HOME`
is a fresh directory under `RUNNER_TEMP`, so crate sources come per run from
the `vendor-crates` artifact of the same run (or a fallback fetch); `target/`
is the clean checkout's.

The path is fixed because the self-hosted Macs run LuLu, an interactive
outbound firewall that approves each executable path. A toolchain under a
per-run `RUNNER_TEMP` directory was a new `rustup` and `cargo` every release,
so the job stalled at "syncing channel updates" until someone clicked Allow
(v0.393.0 and v0.394.0 stayed Linux-only drafts on it). With the fixed path
the owner approves `~/.shipyard-release-rust/cargo/bin/rustup` and the
toolchain's `cargo` once per host. When bumping the toolchain pin, expect one
new prompt for the new toolchain's `cargo`.

**`notarytool --timeout` does not bound the upload.** It caps only the wait
for Apple's verdict. v0.398.0 sat in `notarytool submit --wait --timeout 45m`
for hours, and Apple had no record of the submission. `scripts/package_release.py`
therefore uploads with `notarytool submit` (no `--wait`, 10-minute cap per
attempt, at most two retries) and then polls `notarytool info <id>` (2-minute
cap per read, every 30 s, one 35-minute verdict deadline), each process with
stdin closed and stopped by process group. v0.480.0 spent about 80 minutes on
three 25-minute `submit --wait` attempts that never received an id; the same
stall now fails in about 34. An id is polled, never uploaded again, only after
`Successfully uploaded file` (or a clean submit exit), because the id is
printed before the upload starts. The script logs the id (also to the step
summary) for `xcrun notarytool info|log <id>`, and in CI records it with the
DMG's SHA-256 in `SHIPYARD_NOTARY_SUBMISSION_FILE`, uploaded as the
`notary-submission-<run>-<attempt>` artifact even when the step fails (the
upload step is `continue-on-error` with a 5-minute limit). A call for the same
bytes resumes that id, but in CI no step downloads the record and a re-run job
rebuilds and re-signs, so resume never fires across heal or manual re-runs: the
record is a manual-recovery aid for `notarytool info|log`. The signing step has `timeout-minutes: 105`
and the job has 280; `scripts/test_release_workflow.py` ties those limits to
the script's constants. If a stall recurs, check
whether LuLu is holding an outbound connection from `notarytool` on the
runner, as it did for `rustup`.

Jobs running as the same OS user can still write that directory; the digest
detects a change between runs but is not a boundary. The boundary is that fork
pull requests never reach the self-hosted runners; full isolation would need a
dedicated runner user. Runner selection is unchanged.

To land jobs on the Mac, register a runner carrying the matching labels with
`shipyard runner register --repo <owner/repo> --labels self-hosted,macos,arm64,local-mac`
(see the runner-provisioning rows above). This is the mechanism behind routing
macOS **release** builds to the Mac Studio so they skip GitHub's hosted-macOS
queue — the Studio's keychain already holds the Developer ID signing identity.
Use `local` only on private repos / the owner's own machine, never a public repo
with untrusted PRs.

The tag release's CI signing step may temporarily add an imported Developer ID
keychain. It snapshots and verifies a normal user-domain default keychain and
complete search list without mutating either; a dedicated service account with
no user-domain keychain records an explicit empty baseline instead. In both
cases, all signing queries use the isolated temporary `HOME`, the ephemeral
keychain is passed directly to `codesign`, and `always()` cleanup deletes it.
Never parse `security list-keychains` with line-based quote stripping or make a
CI signing keychain the persistent runner user's default.

`codesign --keychain` still requires that identity keychain to appear in the
calling process's user search list. Configure that list under the release
step's isolated temporary `HOME` and pass the same `HOME` to signing queries
and `codesign`;
never add the ephemeral keychain to the persistent runner user's search list.

For an unattended local macOS release, use
`./scripts/release-macos-local.sh --check-auth` before the real release. It
auto-loads the standard `~/.config/pulp/secrets/{keychain,notary}.env` files,
imports the file-backed P12 into a disposable keychain, applies the full
`apple-tool:,apple:,codesign:` partition list, temporarily places that
keychain first, and proves a hardened-runtime timestamped signing operation.
The normal release runs the same gate automatically and notarizes with the
App Store Connect P8. Never continue to `codesign` after this gate fails, use
a persistent/login keychain as a local fallback, or ask for a keychain
password. Cleanup restores the exact prior search list before deleting the
disposable keychain; if restoration cannot be proven, fail and preserve the
keychain file rather than leave a dangling search-list reference.

Shipyard releases from v0.127.0 onward are a binary pair. Keep the historical
`shipyard-<platform>` asset names, add matching
`shipyard-workstream-provider-<platform>` assets on Linux and Windows, and put
both signed binaries in the single macOS DMG. Packaging and mounted-DMG smoke
must run both `--version` probes before publication.
Publication also requires exact pair-version equality, every Linux/Windows
companion asset and checksum entry, plus a public installer E2E; `--ci-mode`
cannot bypass these closure gates, and failure must re-draft the release.
On Windows the asset filenames retain `.exe`, but version output uses the
logical names `shipyard` and `shipyard-workstream-provider`; pair comparison
must not treat the suffix as part of the semantic-version authority.

### External contribution execution

Never route contributor-controlled revisions through Shipyard's normal local,
SSH, host-pool, cloud/self-hosted, or fallback dispatchers. Those are execution
providers, not isolation boundaries. Use the dedicated external-contribution
review workflow in `skills/review-external-contributions/SKILL.md`; if its
disposable VM lane is unavailable, the request blocks and does not fall back.
Treat Git hooks as execution too: an external-derived branch must not trigger a
maintainer-workstation configure, build, generator, or test hook.

## Live mode (`shipyard daemon`) — when it helps and when to ignore it

Shipyard has a long-running webhook receiver that converts GitHub
Actions events into a push-based event stream. When it's running,
`shipyard watch` can subscribe to the daemon instead of polling —
near-realtime updates with zero GitHub API budget spent on the watch
itself.

| You're here | Does live mode matter? |
|---|---|
| Solo macOS dev with Tailscale + Funnel enabled | **Yes, big win.** The public Funnel is off unless the host opts in with `[daemon] public_ingress = true` in the machine-global config or `SHIPYARD_ENABLE_TUNNEL=1` (the env var wins either way, so `=0` overrides the config). Once opted in, `shipyard daemon start` registers webhooks on tracked repos and streams events; the macOS menu-bar app and any `shipyard watch` invocation in a terminal both consume the same stream. |
| CI / headless server / someone without Tailscale | **Ignore it.** The daemon needs a public tunnel (Tailscale Funnel in v1) to receive webhooks. Without that, `shipyard watch` and everything else fall back to polling — behavior is unchanged from the pre-daemon CLI. |
| Agent running one-shot `shipyard ship` + `watch --follow` | **Probably doesn't matter.** The daemon helps most when multiple sessions or the GUI are tracking the same state concurrently; a single session blocking on `watch --follow` already has its own connection. |

On macOS, keep Shipyard's noninteractive Tailscale subprocess environment intact.
The app-bundle CLI needs `TERM=dumb` when a LaunchAgent or stripped SSH shell
provides neither `TERM` nor `TERM_PROGRAM`; otherwise it can attempt to launch
the GUI and return non-JSON even though Tailscale itself is online. Diagnose the
daemon environment, not an interactive shell that may mask this fleet failure.

**When in doubt, don't start the daemon.** The daemon is an
optimization, not a requirement. Polling is the correct fallback
for everything it doesn't cover and is always safe. The `run` /
`ship` / `watch` / `auto-merge` commands don't require the daemon
to be running.

`shipyard daemon status` is free (no `gh api` calls, just reads
the local socket) and cheap to probe from an agent — use it if
you want to know whether the user has live mode on before
deciding whether to rely on webhook-speed updates vs polling
cadence.

A delivery the daemon refuses (HTTP 400/401/404/405 in the hook's
delivery log) writes one `rejected webhook delivery <guid>` line with
its event kind, reason, and body bytes received against Content-Length to
`daemon/daemon.log`, so a refusal is visible on the host. If every delivery in the hook's log is HTTP 502
while the daemon still shows LISTEN, the listener thread is wedged: run
`sample <daemon pid>` and look for it parked on a lock. A `daemon.log` that
stops growing while a Sandbox E2E job runs on the host is the audit holding
the writer domain, not a hang; lost lines are counted onto the next one. If
GitHub records `500 ... EOF` while the listener answers locally, read
`public ingress:` in `shipyard daemon status`: the public relay, not the
daemon, is refusing the host. `shipyard daemon reconcile` reports those
EOF records as unreachable, not as a rejecting endpoint. `shipyard daemon status --json` reports
`gh_token_cache` mints and hits: mints near the number of repositories, not
the number of API calls, means token reuse is working. Slugs are matched case-insensitively throughout (cache
keys and wait filters), so `owner/Repo` and `owner/repo` are one repository. A `shipyard wait` that
reports `fallback_used: true` with the daemon running means the daemon
dropped its subscription; since daemon subscribers lag rather than being
evicted, the wait should instead see `{"type":"lagged"}` and re-snapshot.

**Idle behavior (v0.56.0+):** when no IPC subscriber is attached
(no `shipyard watch` running, no GUI), the daemon skips the
periodic `gh` reconcile poll. Webhooks still update state in real
time, so correctness is unchanged — the daemon just doesn't burn
GitHub REST budget for ticks no one is watching. The reconcile
resumes the moment a subscriber attaches. Webhook registration
also retries on a 5-minute backoff after failure rather than every
loop iteration.

Reconciliation is transport-scoped: GitHub rollups may update only runs with
numeric GitHub Actions workflow-run IDs. Local and SSH `sy-*` runs keep their
own terminal evidence even when a similarly named hosted check is green. If a
local failure and hosted success disagree, classify the local log; do not
expect daemon reconciliation to turn it green.

Webhook delivery to the daemon is off by default and not ready to
enable; [`docs/live-mode.md`](../../docs/live-mode.md) lists what is
missing. The macOS
menu-bar app (`shipyard-macos-gui`) is a thin subscriber to this
same daemon.


### Unattended hosts on an external volume: install the daemon launcher once

On a Mac whose worktrees live on an external volume (m3's `/Volumes/Workshop`),
a daemon started by an unattended updater inherits a per-release privacy
identity that has never been granted Removable Volumes access, and its first
git probe there waits on a prompt nobody answers. Run once, from a terminal on
that volume, with someone at the desk:

```bash
shipyard daemon launcher install        # approve the one-time prompt if shown
                                        # (a timeout with no prompt on screen: check
                                        #  `launchctl print` for runs = 0 / speculative)
shipyard daemon launcher status
shipyard daemon refresh                 # now started through launchd
```

After that every refresh, including a fleet self-update's, starts the daemon
through the stable launcher, whose consent survives updates. The agent starts
at login and launchd restarts a daemon that exits non-zero; `daemon launcher
status` prints whether the installed plist says so (`survives_kill_and_reboot`).
A host whose plist predates that policy needs one `shipyard daemon refresh`. `daemon launcher
uninstall` returns to direct spawns. Hosts on internal disks need nothing.

## `shipyard verdicts` — the verdict nobody consumed

Every row in the `watch` table below assumes **someone is still there to
read it**. That assumption is the gap this command closes.

A lane that pushes a PR, reports *"pushed and revalidating"*, and ends its
turn leaves a validation running with no reader. When that validation
fails, the failure is recorded correctly and consumed by nobody. It does
**not** appear in `ship-state list`, because a ship that ran to completion
and failed is not orphaned — it finished. The measured consequence on one
live store: 139 failing records present, and no surface that named them.

```sh
shipyard verdicts          # actionable failures + a census of what was scanned
shipyard verdicts --json   # same, machine-readable
shipyard verdicts --limit 800   # widen the per-repository lookup window
```

Exit codes: `0` nothing to act on **and** nothing unresolved · `1` at least
one actionable verdict · `5` the scan was partly blind (see below).

**A verdict alone is not actionable.** A failure on a PR that has since
merged is spent history. Measured on a live store, 41 of 45 resolvable
failure records were already merged — a raw failure list would be ~91%
noise, which is precisely how `ship-state list` earned its habit of being
scrolled past. So `verdicts` pairs each verdict with the PR's current
disposition and reports only *non-passing verdict on a still-open PR*.

**Resolution is batched per repository**: one `gh pr list` invocation per
repo covering every candidate in it (gh paginates at 100 per page, so cost
scales with `--limit`, never with the number of records). The per-record
shape is the documented hazard: `ship-state list` spends one `gh pr view`
per flagged record and caps the loop at 25 to avoid a burst. Measured on a
live store, 142 non-passing records resolved through 4 repo lookups. This
is not a poll — it reads records Shipyard already wrote.

### The census is the control

Every run prints counts, including the quiet run:

```
Census  scanned=221 terminal=197 passed=55 failed=139 cancelled=3 resolved=77 unresolved=65 actionable=3 repos_queried=4
```

`passed + failed + cancelled` must equal `terminal`; if it does not, the
command says the scan is unreliable rather than reporting a result.

**`unresolved` is the part that matters.** A verdict whose PR state could
not be read is counted and named, never folded into "clean". A scan with
`actionable=0` and `unresolved>0` does **not** print the all-clear line —
it prints that it cannot support one, and exits `5`. This is deliberate:
a consumer whose own blindness is invisible reproduces the bug it was built
to close. A high `unresolved` usually means records older than the lookup
window; raise `--limit`.

`cancelled` is reported separately from `failed` because they ask for
different moves — re-run versus investigate — and a cancelled lane is the
one most easily misread as still running.

**What it does not do:** it does not push. Notifying the lane that
dispatched the ship is not possible once that lane has ended, which is the
common case. `verdicts` is a pull whose non-consumption accumulates and
whose blindness is counted — run it at the start of a session, or wire its
exit code into whatever you already check.

## When to use `watch` (agent decision guide)

After dispatching a ship (`shipyard ship`), agents have four ways to
track it to completion. Pick by **session posture**, not by how long you
think the build takes:

| Posture | Command | Why |
|---|---|---|
| You can hold the session open until merge | `shipyard watch --follow --json` | Blocks; exits `0` pass, `1` fail, `130` SIGINT. Zero polling logic needed. |
| You want to release the session, re-check later | `shipyard watch --no-follow --json` + `ScheduleWakeup` | One-shot snapshot is cheap. Re-check on wakeup; exits `3` while in-flight. |
| The agent is stepping away entirely | `shipyard auto-merge <pr>` on cron / GitHub schedule | Idempotent one-shot. Exits `0` merged, `1` fail, `2` not-found, `3` in-flight or natively enqueued. |
| You just want a status peek right now | `shipyard watch --no-follow --json` | Same as a `ship-state show` but uses the live event schema. |

**Rules of thumb for agents:**

- If you just ran `shipyard ship` in the same turn and the user is
  waiting, `shipyard watch --follow --json` is almost always right —
  you already own the session.
- If you'll need more than ~5 minutes and want to yield back to the
  user, prefer `--no-follow` + `ScheduleWakeup`. Don't `sleep` inside
  the session.
- **Never poll with `watch --follow` in a tight loop.** `--follow`
  already blocks; calling it repeatedly is wasted cache and clock.
- `auto-merge` is for out-of-session automation (cron, systemd timer,
  GitHub Actions schedule). Not a substitute for `watch` within a live
  agent session.
- `auto-merge` and `wait pr` use REST for read-only identity when GraphQL is
  rate-limited. `gh pr view --json` may fall back to
  `GET /repos/:r/pulls/:n` + `GET /repos/:r/commits/:sha/check-runs`.
  Shipyard never uses `PUT /pulls/:n/merge` as a classic automatic fallback;
  that path returns `automatic-merge-refused` (exit 10). REST
  has its own 5000/hr bucket, separate from GraphQL. Agents do not
  need to hand-roll `gh api` calls anymore. Check both buckets with
  `shipyard doctor --rate-limit --json`. A green verdict additionally
  requires a successful `gh pr checks --required --json` classification;
  `statusCheckRollup` alone does not expose requiredness. If that
  classification is unavailable, including on the REST snapshot path,
  `wait pr --state green` fails closed with exit 7 rather than guessing.
  Snapshot output carries `_rest_fallback: true` when the fallback path
  served the value.

Example — agent blocks until merge in-session:

```sh
shipyard ship --json
shipyard watch --follow --json   # exits when ship completes
```

Example — agent yields, re-checks later via `ScheduleWakeup`:

```sh
shipyard ship --json
shipyard watch --no-follow --json | jq '.state'
# → "in_flight" → ScheduleWakeup 20m, re-run the same snapshot
# → "passed"    → done
# → "failed"    → inspect logs
```

### Reading rich watch output

`shipyard watch` (human mode) shows per-run elapsed time, heartbeat
age (`last_seen=12s_ago`, tagged `stale` when > `WATCH_STALE_SECS`,
default 90s), a progress summary (`2/3 targets complete`), color +
symbols (`✓`/`✗`/`⋯`), and a timestamp separator between snapshots.
Honors `NO_COLOR=1` (XDG) for piped output. JSON mode adds
`last_heartbeat_at`, `phase`, and `elapsed_seconds` fields to each
dispatched-run emission; existing consumers keep working.

When a runner's durable heartbeat goes stale past the configured threshold,
`FallbackChain` auto-demotes it to UNREACHABLE and continues with the next
provider. A process that remains alive and heartbeating but emits no output is
reported as `quiet`; output silence alone never authorizes failover or an infra
classification.
Use `shipyard doctor --runners` to probe SSH targets without running
a ship.

## Mid-flight runner retargeting

When a provider change would be valuable *during* an in-flight PR drain — e.g., you need to move a lane from an unavailable paid pool back to GitHub-hosted — use `shipyard cloud retarget`:

```sh
# Preview first (dry-run by default):
shipyard cloud retarget --pr 224 --target macos --provider github-hosted

# Apply when the plan looks right:
shipyard cloud retarget --pr 224 --target macos --provider github-hosted --apply
```

What it does:
1. Finds the PR's latest workflow run.
2. Cancels the **one job** matching `--target` on the old provider (substring match on the job name, e.g. `macos` matches `macOS (ARM64) [github-hosted]`). If every active job in the run matches that target, Shipyard can safely fall back to cancelling the whole run.
3. Dispatches a fresh workflow run with the new provider.

Cancellation failures are fail-closed. If GitHub denies or cannot find the
job/run, Shipyard does **not** dispatch a replacement. It reports
`event=cancel_failed`, classifies the failure (`auth`, `scope`, `not_found`,
`unsupported`, `transient`, `unknown`), includes the run/job URLs, and prints
manual recovery steps. Do not treat a standalone `workflow_dispatch` as an
equivalent fallback unless the workflow/check integration is known to satisfy
the same required PR check context.

**Known limitation (read before running):** step 3 starts a new workflow run, so targets other than the one you retargeted will also re-run in that new run. Their *prior* pass/fail statuses persist on the PR's check rollup, and pulp-style `resolve-provider` matrix workflows reuse caches — so the net effect is "flip the lane" without losing ground on the other lanes, even though they technically re-execute.

## Mid-flight lane addition

Sibling to retarget. Use when a ship is already in flight and you realize you want to validate against an *additional* platform without cancelling and re-dispatching the whole matrix — e.g., you started with `[macos, linux]` and want to add `windows`:

```sh
# Preview (dry-run by default):
shipyard cloud add-lane --pr 224 --target windows

# Apply when the plan looks right:
shipyard cloud add-lane --pr 224 --target windows --provider github-hosted --apply
```

What it does:
1. Loads the PR's ShipState. Refuses if absent (no in-flight ship) or terminal (merge already issued).
2. Idempotent: if the target is already in `dispatched_runs`, reports a no-op and does nothing.
3. Dispatches the single workflow for that target/provider.
4. Appends a new `DispatchedRun` to the ShipState so the watch loop joins it into the overall verdict.

See `docs/cloud-retarget.md` for full context; add-lane complements retarget.

### A health verdict needs a control too

A verdict you cannot contradict is an assertion. Before accepting that a host is dead, look for work on it: a runner that is `busy`, or a job that finished there after the claim, refutes the claim. Silence refutes nothing, since an idle host is healthy. `online` is not proof of life, and a stale vitals file is unknown rather than green. Detail: `docs/fleet-health-lessons.md`.

## Before blaming a lane: a runner census needs both scopes and a control

A job stuck `queued` on self-hosted labels has three very different causes that
produce the *same* empty runner census, so read the census correctly before
concluding anything:

- **Query both scopes.** `repos/{owner}/{repo}/actions/runners` omits
  org-registered runners entirely. If a lane's runners register at the org, the
  repo census returns empty whether the lane is healthy or dead — and a session
  has already reported "this lane has no server" from exactly that reading. Pair
  it with `orgs/{org}/actions/runners`.
- **An empty census is not a fault on its own.** A just-in-time pool at rest
  registers nothing. Only queued demand distinguishes *unserved* (aged demand,
  nothing advertises the labels — unschedulable, it will wait forever) from
  *idle* (nothing registered, nothing asking). An issue was filed on this
  confusion and closed as wrong.
- **Pair the absence with a control that must return non-zero.** Run the same
  query against a label you know is served; if the control also comes back
  empty, the instrument is broken and the finding is worthless.

If runners *do* advertise the labels and jobs still sit, that is starvation
(scheduling or capacity), not routing — `shipyard rescue` below, not a variable
edit. Background: `docs/runner-watchdog.md` § Fleet service assertions.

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

## Rescuing wedged runners (`shipyard rescue`)

Use this when a self-hosted runner has wedged — orphaned `Runner.Worker`
process, queued runs sitting >30m, repo PRs all in
`mergeable_state=blocked` — and you need to move the work to a different
provider in one shot:

```sh
# Most common case: one PR is stuck. Rescue it (omit --to → provider is
# resolved per candidate; see below):
shipyard rescue 286

# Preview without acting:
shipyard rescue 286 --dry-run

# Also re-dispatch completed runs that ended cancelled / FAILED / timed-out
# (e.g. a flaky required leg, or a watchdog-cancelled run):
shipyard rescue 286 --rerun-failed

# Repo-wide: rescue every queued run older than 30m:
shipyard rescue --all-stuck

# Force a specific destination provider (e.g. pin a re-run to local):
shipyard rescue 286 --rerun-failed --to local
```

Rescue is fail-closed to `pull_request` and `merge_group` runs, including the
PR-targeted form: branch equality alone is not cancellation authority.
`Release CLI` and `Sign and Release` are protected by workflow name and
filename in both repo-wide and PR-targeted rescue. Use an exact-run release
operation for push, schedule, tag, or `workflow_dispatch` runs.

What it does:
1. Resolves the PR's head branch (skipped under `--all-stuck`).
2. Lists queued workflow runs and filters to (a) the PR's branch and (b) ones older than `--threshold` (default `30m`).
3. With `--rerun-failed`, additionally pulls `status=completed` runs whose conclusion is `cancelled`, `failure`, or `timed_out` on that branch (#345 — previously cancelled-only, so a plain failed leg was never a candidate). A `pull_request` run among them is **re-run in place** (`gh run rerun <id> --failed`, reported `rerun-applied`), never replaced, and only when it is the latest run of its workflow on its branch's current head (`git/ref/heads/<branch>`, one read per branch, so `--all-stuck` works too). Any other `pull_request` candidate (an old head, an older attempt, a branch whose head cannot be read, such as a fork's) is reported `skipped-superseded` with the reason. Re-running it would spend gate capacity on a commit no required check reads. a `workflow_dispatch` replacement checks out the branch tip instead of `refs/pull/N/merge`, so its required checks would prove a different tree than strict protection asks about. A re-run keeps the run's provider choice; `--to` does not move it. Any other terminal run gets a dispatched replacement; once that is accepted, the terminal original remains untouched. Never re-arm a terminal run merely to cancel it: GitHub can accept the rerun before it becomes cancellable, producing HTTP 409 and duplicate work.
4. For each candidate, proves that its workflow declares `workflow_dispatch`, resolves every required dispatch input, and submits the replacement **before** cancelling a still-queued old run. Terminal originals are not mutated. Known PR-number inputs (`pr`, `pr_number`, and `pull_request_number`) are filled from the PR argument. A workflow with no dispatch trigger, an unknown required input, or a rejected dispatch is reported as `skipped-no-plan`/`failed` and its original run is preserved. **Provider resolution is kind-aware when `--to` is omitted (#345):** a wedged *stuck-queued* run falls back to `github-hosted` (move off the stuck local runner), while a re-run *failed* run RE-RESOLVES the provider (config/default — local-first with overflow) so a leg that overflowed to a GPU-less hosted runner can return to a real local runner. An explicit `--to <provider>` forces the destination for any candidate.
5. Emits a per-run summary (`applied`, `replacement-applied`, `rerun-applied`, `planned`, `skipped-completed`, `skipped-no-plan`, `failed`) with a top-level `event=cloud.rescue` JSON envelope under `--json`.

**Do not reach for `runner-watchdog.sh --fix` instead of `shipyard rescue`.**
The watchdog's cancellation registers as required-check `failure` on the PR
without redispatching — it makes the wedge look terminal to branch
protection. `shipyard rescue` is the safe primitive because it fail-closes
before cancellation and uses a replacement-first transaction. A rejected or
unconstructable dispatch leaves the original run untouched; a queued-run
cancellation failure after an accepted replacement can create duplicate work,
but never zero work. Terminal originals are never re-armed. There are no
destructive ops on the runner host itself.

`shipyard rescue` is the discoverable surface for what was previously a
5-step recipe (`gh api` + `cloud handoff list-stuck` + per-run
`cloud handoff run --apply`). Both `cloud handoff list-stuck` and
`cloud handoff run` remain available for cases where you need to operate
on a specific run ID outside the PR-scoped flow.

### Reaping superseded merge_group runs (`rescue --superseded-merge-group`)

When GitHub re-forms a merge-queue batch it deletes the old
`gh-readonly-queue/<base>/pr-<n>-<sha>` ref, but a `merge_group` run already
started on it keeps running and holds a self-hosted runner until it finishes.
Its result can never be used.

```bash
shipyard rescue --superseded-merge-group          # audit: prints every decision + evidence
shipyard rescue --superseded-merge-group --apply  # cancel the proven zombies
```

The detector is the ref, not the queue: a run is superseded only when its head
branch is absent from a *successful* `git ls-remote <remote> HEAD
'refs/heads/gh-readonly-queue/*'`. "Is the PR still in the queue?" is the
wrong test: a superseded batch's PR usually is, in the newer batch. Run it from
inside the target checkout (so `origin` is the repo) or pass `--repo`.

Fail-closed rules:
- Runs are listed first, refs second. GitHub creates the ref before the run, so
  a new batch cannot be misread as superseded.
- The listing must include `HEAD` as a control. A failed or HEAD-less listing
  keeps every run and exits 1.
- A run with zero active jobs is the ghost shape GitHub refuses to cancel (409 on
  cancel and force-cancel) and holds no runner: `skipped-ghost`, never
  escalated. A 409 at cancel time is recorded the same way.
- Only `merge_group` runs on `gh-readonly-queue/*` that pass the bulk-cancel
  policy are considered; release workflows are always protected. It never
  redispatches.
- `--apply` refuses while `shipyard merge-queue hold` is set.

Row statuses: `would-cancel`, `cancelled`, `keep`, `skipped-ghost`, `failed`.

### Preventing wedges: `runner watch --kill-hung-workers`

`shipyard rescue` recovers from a wedge after the fact. The companion
preventive surface is the auto-kill mode of `runner watch`:

With `[host_class.*]` configured, `runner watch` also runs read-only fleet
liveness by default. Consume its stable reason codes: `NORMAL_SERIAL_WAIT`
means a follower is not blocked; cleared enrollment and optional/superseded
capacity theft require attention. Never infer a wedge solely from an unchanged
follower queue position.
Fleet liveness also reports every registered runner, Tart disk admission
headroom, ccache actual versus configured maximum, and merge-group Linux jobs
left on `ubuntu-latest` while compatible self-hosted capacity is idle. Declare
metal or planned machines under `[runner.fleet.expected_host.<name>]` with a
required `labels` array, optional `min_online` (default 1), `active = false`
for visible future inventory that should not alert yet, and
`alert_any_target = true` for a host whose loss must alert whatever lane is
watched (an Intel Mac or Linux pool never serves the default macOS target). Active absent/offline
machines fail visibly as `expected_host_unavailable`, including machines that
have not completed runner registration.
The watcher resolves the repository default branch. For a different merge
target, pass `--fleet-base <branch>` or configure
`runner.watchdog.fleet_base`.

```sh
# Daemon mode that auto-cancels stale queued runs AND auto-kills hung Workers
# whose etime exceeds the watchdog threshold (default 90 min):
shipyard runner watch --kill-hung-workers

# Adjust the threshold (e.g. for long-running iOS builds):
shipyard runner watch --kill-hung-workers --interval 300
```

What it does on every tick (default every 5 min):

1. Calls the same `assess_runner` logic `runner status` uses.
2. If `Symptom::HungWorker` fires, enumerates local `Runner.Worker`
   processes via `ps`, finds those whose etime exceeds the
   `runner.watchdog.max_job_min` threshold, and invokes the same
   recovery sequence as `shipyard runner kill --pid <pid> --yes`:
   snapshot → SIGTERM → grace → SIGKILL → reap children → quarantine
   partial builds → verify `Runner.Listener` → optionally wait for
   GitHub status to flip.
3. `--fix` is implied — stale queued runs are cancelled in the same
   tick so neither the host process nor the Actions side is left
   wedged.
4. Emits `runner.watch` JSON envelopes with `event=auto_kill_worker`
   and per-PID `phase` ∈ {`attempt`, `killed`, `failed`,
   `no-pid-found`} under `--json`.

Run it as a launchd/systemd service for prevention; pair with
`shipyard rescue <pr>` for the after-the-fact PR rescue path. Together
they replace the legacy `runner-watchdog.sh --fix` workflow that today
masks wedges as required-check failures.

### Reaping stale workflow runs: `runner watch --reap-stale-runs`

`--kill-hung-workers` reaps hung *processes* on the runner host.
`--reap-stale-runs` is the **run-level** complement: on every tick it
lists the repo's GitHub Actions runs and cancels genuinely-stale ones
repo-wide — including runs on **GitHub-hosted** runners, which the
process-level reaper cannot see.

Its cancellation authority is limited to `pull_request` and `merge_group`
runs. `Release CLI` and `Sign and Release` are never reaper candidates; push,
schedule, tag, and `workflow_dispatch` runs require an exact-run operation.
They are still emitted as protected `skipped` observations by the stale-run
reaper, including outside dry-run mode.
Protected stale runs remain visible in status/dry-run output even though the
mutating command skips them.
Human output labels their policy state; JSON exposes `cancellation_safe` and
`protected_run_ids` for automation.

```sh
# Auto-cancel stale workflow runs on every tick:
shipyard runner watch --reap-stale-runs

# Preview only — log what would be cancelled, cancel nothing:
shipyard runner watch --reap-stale-runs --dry-run --json

# Override thresholds (minutes):
shipyard runner watch --reap-stale-runs \
  --reap-in-progress-max-min 240 --reap-queued-max-min 360
```

What it cancels on every tick:

1. Runs stuck `in_progress` longer than `--reap-in-progress-max-min`
   (default ~5h) — hung runs squatting until GitHub's 6h timeout.
   Age is measured from `run_started_at` (execution start), **not**
   `created_at`, so a run that sat queued for hours before starting is
   not mistaken for hung; when GitHub omits `run_started_at` the
   computation falls back to `created_at`.
2. Runs stuck `queued` longer than `--reap-queued-max-min` (default
   ~8h) — orphaned runs waiting on a runner label/branch that no longer
   exists, which never hit any `timeout-minutes`. A queued run never
   started, so its age is measured from `created_at`.

Both status queries are paginated (`per_page=100`, up to 5 pages each),
so busy repos with more than one page of `queued` / `in_progress` runs
are fully scanned and the oldest entries are never missed.

Thresholds are deliberately well past any healthy run, so an in-flight
Shipyard validation run is never touched. Configure persistent defaults
in `[runner.watchdog]` (`reap_in_progress_max_min` /
`reap_queued_max_min`). Emits `runner.watch` JSON envelopes with
`event=reap_stale_run` and `phase` ∈ {`attempt`, `cancelled`, `failed`,
`skipped`} (`skipped` only under `--dry-run`).

## Waiting on local gate processes

When a maintenance command must wait for a local gate process to finish, avoid
matching the watcher itself. Use the bracketed pattern `pgrep -f '[g]ates.sh'`
or a pid file written by the process, and give the wait a deadline. For example:

```bash
deadline=$((SECONDS + 1800))
while pgrep -f '[g]ates.sh' >/dev/null; do
  (( SECONDS < deadline )) || { echo "timed out waiting for gates.sh" >&2; exit 1; }
  sleep 5
done
```

A pid-file wait follows the same rule: check that the recorded PID is still the
expected process, and stop with an error when the deadline expires. Prefer
`shipyard wait ... --timeout <seconds>` for GitHub or Shipyard conditions.

## Waiting on conditions (`shipyard wait`)

Whenever you'd otherwise write a polling loop around `gh` — wait for a release to upload, wait for a PR's required checks to go green, wait for a dispatched workflow run to finish — reach for `shipyard wait` instead. It opens a daemon subscription first (if one's running), takes one authoritative `gh` snapshot, and either exits 0 immediately or keeps re-evaluating immediately on relevant webhook events. While the daemon remains connected, it also reconciles an authoritative snapshot on `--poll-interval` so a missed event cannot strand the wait; this remains daemon transport, not fallback. When the daemon isn't running or disconnects, it falls back to polling transparently — safe to use on headless CI too.

The waiter does not drop ownership on a brief token-helper or network
preparation failure. It retries only classified transient failures with bounded
backoff inside the existing `--timeout` and reports the count as
`transient_errors`; permanent credential/configuration failures still exit
immediately.

For `--state green`, Shipyard reads the authoritative required-check policy from
both classic branch protection and evaluated repository rulesets, then uses
`gh pr checks --required` only to observe which policy entries have actually
materialized and their state. A policy-required context that has not appeared
is emitted as `PENDING`; it is never silently omitted. Never infer completeness
from the raw `gh pr view --json statusCheckRollup` payload or from the subset
returned by `gh pr checks --required`. If the policy cannot be read, Shipyard
exits 7 and does not report green.

When every materialized required check for the observed exact head is terminal
and at least one failed, `wait pr --state green` exits 4 immediately with that
head and its check observations. It does not spend the rest of the timeout
waiting for an external rerun. A still-active or unknown required check keeps
the subscription open, and a moved PR head is evaluated only from its fresh
authoritative snapshot.

### Before/after

| Before | After |
|---|---|
| `for i in {1..60}; do status=$(gh run view 22345 --json status -q .status); [ "$status" = "completed" ] && break; sleep 20; done` | `shipyard wait run 22345 --success --timeout 1200 --json` |
| Treating a missing queue-job log or GitHub run as completion | `shipyard wait job sy-20260901-example --success --timeout 1200 --json` |
| `while ! gh release view v0.23.0 --json assets -q '.assets\|length' \| grep -q '^5$'; do sleep 10; done` | `shipyard wait release v0.23.0 --timeout 900 --json` |
| `gh pr checks 151 --watch` (blocking; no structured output) | `shipyard wait pr 151 --state green --timeout 1800 --json` |
| Reading PR state yourself to decide whether you are blocked (stale head, missed HOLD, merged hours ago, advisory checks, merging main for BEHIND) | `shipyard wait pr 151 --state actionable --timeout 1800 --json`: the steward's own `blocked_on` plus `next_action` (`actor`, `action`, `stop`); exit 0 means act or stop, exit 1 means nothing is yours yet. Before declaring yourself blocked, run it; stop only on `stop: true`. `capacity_queued` means a required job is waiting for a runner: not blocked, take other work. A `superseded` PR answers `actor: author`: confirm the successor, close it with a comment naming it, and move on; it never needs the owner. Each tick is a full admission read on the shared App installation budget: run one wait per PR (never a loop of short waits), and expect the tick to back off from 120 to 600 s while nothing changes. `data.github_reads` in `--json` shows what the wait spent. |

When a required check fails, the actionable wait reads one page of the newest
PR comments. Start the repair comment with `repaired: <what> at <full sha>` on
its own line. The newest unedited repair comment by GitHub ID must name the
current head. The advice names the newest unreleased claim owner from before
the repair, or the agent in the repair comment's session trailer. Without
either, it shows the GitHub login with `(no claim owner)`. A stale or malformed
repair marker leaves the usual CI advice in place. If the comment read fails,
is incomplete, or sees another head, the JSON reports `repair_comment_read`
and keeps that same CI advice.

### Detection gate (when to use it vs hand-rolled `gh`)

Only use `shipyard wait` when:

1. `command -v shipyard` succeeds (binary is installed).
2. The project has `.shipyard/config.toml` **or** `tools/shipyard.toml` (i.e. opted in to Shipyard).

If either check fails, fall back to `gh run watch` / `gh pr checks --watch`.

### Exit codes

| Code | Meaning |
|------|---------|
| 0 | condition matched |
| 1 | `--timeout` elapsed |
| 4 | A requested success became impossible: `wait run/job --success` reached a terminal failed conclusion, or `wait pr --state green` observed all exact-head required checks terminal with at least one failure |
| 5 | invalid input (PR/release/run/job not found, bad tag, wrong ID class) |
| 6 | daemon unreachable + snapshot didn't match + `--no-fallback` |
| 7 | unsupported scope — rulesets / merge-queue governance detected; switch lanes or do it manually |
| 130 | SIGINT / SIGTERM |

Transient snapshot retries do not extend `--timeout`: credential preparation
and the `gh` subprocess are bounded by the remaining overall budget, and no new
attempt starts after the deadline. JSON `transient_errors` remains accurate
when a run or PR wait stops early with exit 4 on a terminal failed result.

For a `sy-*` queue identity, use `wait job`, never `wait run`. Durable queue
state is authoritative: pending/running plus a missing run or log observation
remains pending/unknown and must never be summarized as terminal success.
`shipyard --json logs <sy-id>` reports typed lifecycle and availability only;
run `shipyard logs <sy-id>` without `--json` when raw log content is needed.

### JSON shape

```json
{
  "schema_version": 1,
  "command": "wait:pr",
  "matched": true,
  "condition": {"type": "pr_green", "pr": 151, "repo": "owner/repo", "head_sha": "f521fa9b"},
  "observed": {
    "checks": [{"name": "Linux", "conclusion": "SUCCESS", "required": true}],
    "advisory": []
  },
  "transport": "daemon",
  "fallback_used": false,
  "events_received": 3,
  "transient_errors": 1,
  "elapsed_seconds": 12.4
}
```

Branch on `matched` and the condition-specific `observed` fields.
`transport == "daemon"` records that the daemon subscription remained
available; it does not prove an event caused the match. Use
`events_received > 0` only as evidence that at least one relevant event
triggered a refresh. Zero events can still match through the initial or
periodic authoritative snapshot. `transport == "polling"` means the daemon was
unavailable or disconnected and polling fallback was used.

### Always set `--timeout`

Unbounded waits in an agent workflow hang sessions. Pick a realistic ceiling (10–30 minutes for most checks, longer for a full release). The flag is required in practice even though the CLI has a default.

See `docs/waiting.md` for the full reference: subcommand semantics, event sources, fallback contract, and the rulesets-unsupported caveat.

## Ship workflow (the main flow)

1. Work on a feature branch. Commit your changes.
2. Run `shipyard ship --json` — this pushes, creates a PR, validates on all
   platforms, and merges when green.
3. If a target fails, read the logs with `shipyard logs <id> --target <name>`.
   If the failure is confined to one platform (which it usually is), **iterate
   locally against that target instead of re-shipping the full matrix** — see
   [Iterating on a single-platform failure](#iterating-on-a-single-platform-failure)
   below. Once the local lane is green, `shipyard ship --json` again.

Shipyard refuses to merge unless every required platform has passing evidence
for the exact HEAD SHA.

On a base branch whose live queue object or evaluated rules require GitHub's
merge queue, Shipyard does not issue a direct merge. It enqueues with GitHub's
server-atomic `expectedHeadOid` set to the exact validated head SHA, then
`shipyard ship` waits for the queue result.
Formal GitHub stacked pull requests are detected at each merge or enqueue
mutation boundary, including the runner steward, regardless of the protected
base's top-level `stacked_pr_mode = "off" | "observe" | "apply"`. Missing
configuration defaults to `off`, which preserves the existing refusal.
`observe` still refuses mutation but adds a deterministic exact-head
`stacked-pr-plan=<json>` receipt with repository, PR, stack number, size,
position, and stack base. It never changes or suppresses required checks and
does not count as validation evidence. `apply` is a parsed reserved value, not
an enabled mutation path: it returns an explicit `apply_unavailable` NO-GO.
Only `off` is accepted in trusted machine-global config, where it overrides a
repository's broader mode as the conservative fleet switch. Invalid values,
partial metadata, and head drift fail closed. Ordinary unstacked auto-merge is
unchanged in every mode. A read-only REST identity fallback may classify a
classic boundary when GraphQL is exhausted, but it cannot authorize a merge.
For an observe-only pilot, validate every layer and use
`gh stack merge <pr> --merge`; do not add Shipyard mutation support until the
asynchronous request UUID and completion lifecycle are modeled durably.
On private repositories whose plan cannot expose evaluated rules, an
authoritative null `mergeQueue` plus the exact private-free plan-entitlement
403 identifies the classic branch, but Shipyard still refuses automatic direct
merge because it cannot prove the mutation credential lacks every bypass path.
Other authorization failures and malformed responses remain fail-closed.
`shipyard auto-merge` remains a cron-safe one-shot: it returns exit 3 after
arming or observing the queue and leaves ship-state active. A queue supervisor
re-enqueues only after it previously observed the PR (persisted across process
restarts) and GitHub reports `invalid_merge_commit`; `failed_checks`,
manual/unknown removal, head drift, and HTTP 403/rate-limit responses stop
fail-closed. Admission reads the PR's queue timeline too: a head the queue
removed for `failed_checks` / `merge_conflict` with no new head since is refused
even by a fresh ship-state for the same SHA, so re-shipping from another host
does not re-enqueue it. Push a fix. For a `merge_conflict` ejection, a fix that
was committed before it but pushed after it counts as new only on
server-timestamped evidence: a `HeadRefForcePushedEvent` for the current head
after the removal (none before it, complete timeline window), or, for a normal
push, a repository activity row (`repos/{o}/{r}/activity`, read once per PR and
head) whose `after` is the head and whose `timestamp` is later than the
removal (`new_head_basis: activity_push_after_removal`). Commit timeline order
and check-suite creation are not push evidence; a fork head or an unreadable
activity page keeps the removal charged.

### "Validated green but not merged" — read the status before blaming the PR

`shipyard ship` can validate every target green and still not merge. The
reason is not always on the PR, so do not start by inspecting branch
protection. Read the `status` field in `--json` (or the headline of the human
render) first:

| `status` | Exit | What it means | What to do |
|---|---|---|---|
| `merged` | 0 | Landed. | Nothing. |
| `validation_failed` | 1 | A target genuinely failed. | Read `shipyard logs`. |
| `green_not_merged` | 0 | GitHub rejected the merge — usually a required check Shipyard does not supervise still in flight. | Re-run `shipyard ship --pr <n>` once the remaining checks finish. |
| `green_not_merged_flaky_required` | 0 | A required check is RED on the exact SHA Shipyard validated green. | `shipyard rescue` — see [Rescuing wedged runners](#rescuing-wedged-runners-shipyard-rescue). |
| `green_not_merged_head_superseded` | 0 | The head moved after validation; Shipyard refused rather than land an unvalidated commit. GitHub rejected nothing. | `shipyard ship --pr <n> --adopt-head`. If you did not expect the head to move, look for an unpushed local commit first. |
| `green_not_merged_client_defect` | 8 | **Shipyard sent GitHub a malformed request.** Nothing is wrong with the PR. | Report it with the `merge_error` verbatim. The PR is almost certainly mergeable now; `gh pr merge <n> --auto` lands it without bypassing any gate. |

`merge_error` carries the underlying failure verbatim for every non-merged
state, so automation never has to scrape prose out of the human render.

Two things worth knowing about that last row. It is exit **8**, deliberately
distinct from `1`, so a script can tell a *stalled-green* PR from a *red* one —
the pre-existing states keep their historical exit codes. And when you arm the
merge by hand on a merge-queue-governed branch, pass **no strategy flag**: the
queue owns the merge method and `--squash` is refused with `! The merge strategy
for main is set by the merge queue`.

The known instance of this class: Shipyard ≤0.80.1 selected
`autoMergeRequest{id}` in the merge-queue poll query. GitHub's
`AutoMergeRequest` is a plain OBJECT implementing no interfaces — not a `Node`,
so it has no `id` — and GitHub rejected the whole document with `Field 'id'
doesn't exist on type 'AutoMergeRequest'`. Because that query runs at queue
*admission*, before any mutation, merge-queue admission failed outright on every
queue-governed repo. When adding or editing a GraphQL selection set, verify it
against the live schema rather than assuming a field exists:

```sh
gh api graphql -f query='{__type(name:"AutoMergeRequest"){fields{name}}}'
```

On a multi-host fleet, set `[merge_queue].mutation_machine` to one stored
runner tag in every host's trusted machine-global `config.toml` reported by
`shipyard paths`. Project and checkout-local config cannot select authority.
All other hosts may validate but must fail before a queue write.
Use `shipyard merge-queue hold --reason "<incident>"` / `status` / `resume`
on the configured mutation machine for the authority stop; propagate the hold
when consistent fleet status matters. Shipyard serializes mutations
process-wide and records their correlation id, machine, PID, exact head/base,
action, and outcome under machine-global `merge_queue/mutations.jsonl`.

### Iterating on a single-platform failure

When CI goes red on exactly one platform (e.g. only the Windows leg of a
matrix, only the macOS sanitizer), **do not default to push → wait for full
matrix → read one platform's result → repeat**. That burns the dispatch cost
on every platform you didn't touch — typically 15–25 minutes per iteration
re-validating lanes that were already green.

Use `shipyard run` with target selection to validate the fix against the real
target, fast:

```bash
# Iterate on the Windows lane only (skips mac + ubuntu)
shipyard run --skip-target mac --skip-target ubuntu --json

# Or, equivalent inclusive form
shipyard run --targets windows --json
```

`run` validates locally via the configured backend for that target (SSH host,
local VM, or cloud runner — whichever `.shipyard/config.toml` assigns). You
get a real result in ~5–10 minutes per target with no GitHub Actions runner
minutes burned and no re-validation of lanes you didn't change. Once the
local lane passes cleanly, `shipyard ship --json` to kick the final cross-
platform gate.

**When this loop doesn't fit:**

- **Final pre-merge gate.** `shipyard ship` / `shipyard pr` is still the
  only command that produces a merge-eligible evidence record. `shipyard run`
  iteration is for getting-to-green; `ship` is for landing it.
- **Platform-specific to a backend you don't have.** If the failure is
  specific to a GitHub-hosted runner (e.g. the `[github-hosted]` leg of a
  matrix where your local lane is SSH or Namespace), the local lane is a
  good proxy but not identical. Consider `shipyard cloud run build <branch>`
  as the middle ground — dispatches to the same cloud backend CI uses
  without re-running everything.
- **Cross-target behavioral differences you're actually testing.** If the
  bug only manifests when two targets interact (rare but real — e.g.
  shared caches), the single-target loop hides it.

**When `shipyard run` fails for reasons that don't match your change:**

Long-running SSH or VM backends accumulate per-run state — stale build
artifacts, partially-applied branches from interrupted earlier runs,
environment drift. If `run` errors on a lane with messages that look
unrelated to the code you changed (`cmake` complaining about files you
didn't touch, configure steps timing out on line one, paths pointing at
an earlier branch), check the host before assuming your code is wrong.

Typical diagnostic pass on an SSH backend:

```bash
ssh <backend-host>
cd <worktree>
git log -1 && git status             # did we land on the expected SHA?
ls -la .shipyard-stage-*             # old stage dirs still pinning files?
rm -rf .shipyard-stage-*             # nuclear reset; safe — always re-staged
```

Local VM backends usually have their own `reset` path in the project's
`.shipyard/` config. Re-run `shipyard run` after cleanup.

### Recovering an interrupted ship

If a ship was interrupted (laptop closed, session ended, OS restart), just
run `shipyard ship --json` again. Shipyard writes per-PR state to disk on
every dispatch and evidence event; the second invocation auto-resumes from
the same run IDs without re-dispatching. On SHA or merge-policy drift the
resume is refused with a clear message; run `shipyard ship-state discard <pr>`
to archive the stale state, or `shipyard ship --adopt-head` when the head moved
on purpose. Full details in
[`docs/ship-resume.md`](../../docs/ship-resume.md).

### Being right does not discharge the duty

A process that exits fail-closed because it cannot prove a resource is gone made the right call, and must never be "fixed" by making it proceed. But the refusal starts an obligation: bound the retry, give every held resource an owner or an explicit release, and raise the failure somewhere that outlives the host. A clean exit holding nothing owes nothing, and an exit you cannot observe is unknown, not discharged. Detail: `docs/fleet-health-lessons.md`.

## Queue management

When multiple jobs are queued (common with parallel worktrees):

- `shipyard queue --json` — see what's running and pending
- `shipyard bump <id> high` — make a job run next
- `shipyard bump <id> low` — deprioritize a job
- `shipyard cancel <id>` — cancel a pending or running job

Pending ship jobs are pruned when their exact queued head is observed as
already merged. The observation is keyed by `(repository, PR)`, deduplicated
within a drain, cached for 30 seconds, and bounded to 15 seconds including
configured GitHub App token resolution. An unavailable or mismatched
observation leaves the job queued; never replace this with ambient `gh`, a
checkout-relative PR lookup, or an unbounded per-job poll.

For cross-process, read-only observation of GitHub's server merge queue and
open PR heads, use `shipyard queue-observe`. It persists a canonical snapshot,
emits only initial state or semantic deltas, and backs unchanged polling off
through 15/30/60/120/300 seconds. The command also reports local mutation
authority and `HOLD` state, but it never acquires a mutation lease or calls a
GitHub mutation. When a cursor predates the current integrity schema, the live
observer reboots from a fresh authenticated snapshot rather than trusting
legacy timestamps. Its state file, append-only transition log, and exclusive lock
provide a durable handoff boundary for queue-monitor agents. See
[`docs/queue-observer.md`](../../docs/queue-observer.md).

### Draining a GitHub CI backlog: triage, prioritize the fix, resume

When a repository's pull-request runs pile up behind a small self-hosted pool,
do not let runs that cannot land hold slots, and do not let the fix that turns
a red base green wait behind them. The default play is three commands, each a
dry run until `--apply`:

```bash
shipyard queue triage --repo OWNER/REPO --json            # read the plan
shipyard queue triage --repo OWNER/REPO --apply --json    # cancel doomed runs
shipyard queue prioritize --pr N --repo OWNER/REPO --apply --json  # only if triage could not pick the fix
shipyard queue resume --repo OWNER/REPO --apply --json    # later: re-run what is restorable
```

- **triage** marks a `pull_request` run *doomed* when its head is no longer
  the pull request's head, the pull request is `DIRTY`/`CONFLICTING`, or a
  required check (classic protection plus rulesets) already concluded
  `failure`/`action_required` on that head. Transient conclusions
  (`cancelled`, `timed_out`, `startup_failure`, `stale`) and a failure produced
  by the run itself (a queued re-run) never doom a run. Merge-group, push, and
  scheduled runs are never touched. With `--apply` it cancels a superseded or
  conflicting run whether queued or running. A run doomed only by a failed
  required check is cancelled only while it has not started (`cancel: false`
  in the JSON otherwise): a lost runner also reports `failure`, so a running
  gate is left to finish.
- triage also reads the base head's checks. When a required context is red on
  the base, an open pull request that names that context next to a fix word
  (`fix`, `unblock`, `repair`, `restore`, `revert`) in its title or
  description, or that carries the `shipyard:unblock`, `main-red-fix` or `fixes-main` label, is an unblocking
  candidate. With exactly one candidate, triage prioritizes it in the same
  pass. With several, it lists them and you choose with `queue prioritize`.
  `--no-prioritize-unblocking` reports without jumping.
- **prioritize** cancels other pull requests' runs whose waiting jobs queued
  before the target's waiting jobs on a compatible runner label set (one set
  contains the other). A run with **any job in progress is never cancelled**;
  it is reported under `kept`. Each run's jobs are re-read immediately before
  its cancel, so a job that started in the meantime keeps its run. The command
  refuses (exit 2) a draft, conflicting, superseded, or already-failed target,
  or one with nothing waiting.
- Every cancel is written to the restore ledger
  (`<state_dir>/queue-drain.json`) *before* GitHub is asked, and rolled back
  when GitHub refuses. **resume** re-runs an entry's cancelled jobs
  (`rerun-failed-jobs`, so jobs that already passed are kept) when its pull
  request is still open at the same head and no longer doomed, then clears it.
  The ledger is a host-local file, so its contents are claims: the repository
  comes from `--repo` or the checkout (entries naming another repository are
  reported `refused_other_repository` and left alone), and before each re-run
  the live run must be a `pull_request` run off a non-`gh-readonly-queue/`
  branch, at the entry's head, owned by the entry's pull request. Any mismatch
  is reported `refused` with the reason, the entry is kept, and the command
  exits 1.
  Entries whose pull request closed or advanced are cleared without a re-run;
  still-conflicting or still-failed entries stay for a later resume. A re-run
  queues behind the prioritized fix because its jobs get a new queue time.
- **Merge-queue landing always beats PR-head CI.** No subcommand ever
  cancels, re-runs, or yields a `merge_group` run (by event or by a
  `gh-readonly-queue/*` branch), a push run, or any run of a pull request that
  holds a merge-queue entry. Enqueued pull requests are reported as
  `in_merge_queue` (triage), `kept` (prioritize), or `hold_for_merge_queue`
  (resume), and `prioritize` refuses an enqueued target. Membership is
  re-read right before every cancel and re-run, so a pull request enqueued
  mid-pass keeps its runs.
- Mutations hold the same merge-queue mutation guard as the steward:
  `--apply` works only on the configured `merge_queue.mutation_machine`, and
  `shipyard merge-queue hold` stops it. All GitHub reads and writes use the
  configured GitHub App token path, never the personal `gh` login.

### Durable agent handoff boundary

`shipyard pr` and `shipyard runner steward-handoff` persist a private,
crash-consistent route receipt for the exact repository, PR, head, workstream,
and context before publishing the public handoff status. Dry-run remains
read-only. Apply mode uses a stable machine identity, keeps provider/session/
surface details private, and exposes only an opaque public route identifier.
An intentional replacement must use the explicit transfer option with the same
immutable work identity; Shipyard increments the ownership generation and
rejects ambiguous provider context, head drift, or competing route ownership.

The receipt reports `monitoring_transferred`; until it is true, the originating
agent retains the last monitoring obligation. It stops monitor-only children
after transfer and continues independent runnable work.

Status reconciliation is bounded and paginated, selects the newest matching
status, and reconciles uncertain writes before retrying so a restart cannot
blindly duplicate the public handoff.

Terminal provenance is typed rather than inferred from a generic process
environment. A complete HerdR route requires `HERDR_ENV=1` plus workspace,
tab, and pane identity; optional `HERDR_SESSION` defaults to `default`. The
provider session comes from Shipyard's resolved agent provenance because HerdR
does not export one. Partial or conflicting HerdR metadata is rejected. A
complete cmux route keeps the established legacy route identity, and a plain
terminal records no terminal-specific route.
Shipyard stores raw terminal identifiers only in its private ledger and never
publishes them in GitHub status. These records remain inactive while the typed
wake consumer is unavailable; recording a HerdR or cmux route is not proof
that Shipyard can resume it. An exact launch profile and a receipt with
`wake_consumer_available=true` are the proof surface for native continuation
ownership.

## Target configuration

Targets are defined in `.shipyard/config.toml`:

```toml
[targets.mac]
backend = "local"
platform = "macos-arm64"

[targets.ubuntu]
backend = "ssh"
host = "ubuntu"
platform = "linux-x64"

# Optional fallback chain
fallback = [
    { type = "cloud", provider = "namespace", repository = "owner/repo", workflow = "build" },
]
```

Inspect the effective configuration with `shipyard config show --json`, list
targets with `shipyard targets list --json`, and use `shipyard status --json`
for live target state. Target definitions live in `.shipyard/config.toml` and
`.shipyard.local/config.toml`.

Tracked config (`.shipyard/config.toml`, or a `.shipyard.local/config.toml`
the branch committed) may declare targets, but its `ssh_options` are an
allowlist of connection tuning: the flags `-4`, `-6`, `-q`, `-v`, `-C`, `-T`,
`-p <port>`, `-l <user>`, and `-o` with `ConnectTimeout`, `ServerAliveInterval`,
`ServerAliveCountMax`, `TCPKeepAlive`, `Compression`, `BatchMode`, `LogLevel`,
`Port`, `User`, `AddressFamily`, `ConnectionAttempts`, `IdentitiesOnly=yes` or
`StrictHostKeyChecking=yes|accept-new` (any `-o` spelling, case-insensitive,
single plain value). Everything else (`ProxyCommand`, `-I`/`PKCS11Provider`,
`-L`/`-R`/`-D`, `-F`, `-J`, `-A`, `-i`, `-E`, ...) is refused, and tracked config
may not change the backend of a target the machine-global config declares. Move
other options to the machine-global config or an untracked
`.shipyard.local/config.toml`; those layers are unrestricted.
An SSH or Windows `host` may not start with `-`. Shipyard's own SSH probes and
remote commands pass `-o ForwardAgent=no` after the configured options.

### Same-backend transient retry (`[ship] transient_local_retries`)

Off by default (`0`, clamped `0..=2`). When set, a **local** leg that fails with
a transient `INFRA` blip is re-run once (up to the bound) on the same backend
before recording the failure — for a momentary network/runner hiccup, not a real
test failure. Deliberately `INFRA`-only: a local `TIMEOUT` would just re-burn its
wall-clock budget, and `CONTRACT`/`TEST`/`TREE_DRIFT` are authoritative. Remote
legs already have next-backend fallback, so same-leg retry is local-only. With
the default `0`, execution is byte-identical to no retry. Details:
`docs/local-mac-pool.md` § Same-backend transient retry.

```toml
[ship]
transient_local_retries = 1   # 0 = off (default)
```

### Local Mac capacity

For simple two-Mac capacity, use explicit ordered fallback:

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

This makes Mac Studio the first backend tried for macOS work, then falls back
locally only for infrastructure failures. Real test failures remain
authoritative.

For named members and lease visibility, use `backend = "host-pool"` with
explicit `[host_pools]` members, then inspect with
`shipyard targets pool status`. Stale lease records can be pruned with
`shipyard targets pool cleanup --fix`. Host-pool targets can drain multiple
non-conflicting queued jobs across available members under one local drain
owner; jobs still serialize when they claim the same checkout, PR state,
evidence lane, or exhausted pool capacity. Use `shipyard targets test mac` and
then `shipyard run --targets mac` when bringing the Mac Studio online. See
`docs/local-mac-pool.md`.

For Pulp/tartci macOS VM lanes, local queueing is preferred over hosted
overflow. A full local fleet should leave jobs queued on the VM self-hosted
labels until a controller/secondary Mac slot opens. Use GitHub-hosted macOS only
as an explicit operator fallback for local-fleet outage/unhealthiness or for a
workflow that deliberately requests hosted coverage.

### Locality routing (`requires`)

Targets can declare capability constraints with `requires = [...]`; the
fallback chain is then filtered to providers whose profile matches
every required capability. Vocabulary: `gpu`, `arm64`, `x86_64`,
`macos`, `linux`, `windows`, `nested_virt`, `privileged` (plus any
user-defined strings). Missing `requires` = no filter (backward
compatible). When nothing matches, the target errors with
`no provider satisfies requires=[…]: tried [namespace.default, …]`.
Full docs: [`docs/targets.md`](../../docs/targets.md) and
[`docs/profiles.md`](../../docs/profiles.md).

## SSH delivery: incremental bundles

SSH-backed targets deliver code via `git bundle`. On the first run the bundle is full (every object reachable from the target SHA, ~443 MB for Pulp-sized repos). On every subsequent run Shipyard probes the remote for its current HEAD over SSH (`git rev-parse HEAD`), verifies that the local clone has that commit as an ancestor, and emits `git bundle create <bundle> <target> ^<remote_head>` — a delta bundle that is typically kilobytes instead of megabytes. Any failure in the probe, ancestry check, or delta create silently falls back to the full-bundle path so the behavior on cold/corrupt remotes is unchanged. Each run logs a `bundle_mode=delta|full bundle_bytes=<N>` line to the per-target log so operators can confirm the optimisation is active.

Source delivery is not build-artifact delivery. The default-off artifact proof
core uses typed exact-head/toolchain/cache-generation manifests, authenticated
chunk resume through opaque manifest/session-bound plans, same-root atomic
publication, and exact-layout safe extraction that rejects traversal, links,
duplicates, and manifest drift. It has no dispatch or live sharding behavior.
Do not copy a full repository, build tree, Skia/Dawn cache, or other heavyweight
cache to feed a shard; prefer an exact cache-generation reference, basis-aware
Git objects, then a compressed immutable artifact. See
[`docs/artifact-transport.md`](../../docs/artifact-transport.md).

## Exact-head metadata-only authority

This tier is deliberately machine-global because a pull request must never
authorize itself to skip native validation. Configure each repository
explicitly in the machine-global `config.toml` reported by `shipyard paths`:

```toml
[metadata_authority]
mode = "authoritative"

[metadata_authority.repositories."generous-corp/pulp"]
schema_version = 1
repository = "generous-corp/pulp"
base_ref = "main"
allowed_paths = ["docs/**"]
required_checks = ["Docs consistency@app:15368", "CodeQL@app:15368"]
```

Use each exact hosted context name plus its GitHub App or status-creator
database identity (`name@app:<database-id>` or
`name@actor:<actor-type>:<database-id>`). Keep the
path list narrow: repository-wide patterns such as `**` are rejected. If the
PR changes any non-allowed path, either changed-path source is incomplete, the
protected base or merge base moved, a required check is missing/pending/red or
duplicated, or the daemon cannot reproduce the receipt identity, Shipyard does
not spend native capacity under this tier. Submission falls back to the normal
full target set when it can do so safely; stale execution is refused.

An authorized queue envelope has an empty target/resource plan. Its durable
`metadata-authority/<repo>/pr-<n>/<head>/receipt.json` binds the exact base,
head, tree, complete changed paths, successful hosted-check observations, and
trusted policy digest. This is authority only for zero-native validation; it
does not relax protected GitHub checks or merge governance.

## Exact-head changed-surface shadow planning

Use `changed-surface-plan` only for a target that declares
`[targets.<name>.changed_surface_selection]` on the authenticated protected
base. The command has no caller-controlled base, head, regex, or test list. It
hard-fails before writing a receipt when local HEAD/tree does not match the PR;
after that boundary, missing/malformed policy, stale or mismatched base
provenance, incomplete/mismatched diffs, unmapped paths, and head-side
policy/schema/test-topology changes force a full-suite receipt.

Set `families_file = ".shipyard/<name>.toml"` or
`families_dir = ".shipyard/<name>"` to load generated families from the
authenticated base. A directory holds regular TOML shards with only
`[[families]]` tables. Shipyard appends families in shard path order and
rejects duplicate names. Remove the matching legacy file when switching the
selector to a directory. The file path and the recursive directory glob
trigger the full suite when their respective source is active.

A head behind its recorded base (merge base a strict ancestor of `pr_base_sha`)
is planned against that merge base rather than refused with
`base_policy_mismatch`; the receipt carries `planned_base_sha`, and authoritative
promotion requires the merge base's and recorded base's policy digests to match
(`merge_base_policy_diverged` otherwise, shadow only).

A trial is also `ready` with reason `matched_fail` when both legs failed but
the failure sets match: Shipyard recomputes S ⊆ F, every full failure inside
the selection also failed there, and every full failure outside it is on the
receipt's `lane_red_allowlist` with an unexpired entry (a fixed red cannot keep
hiding a new failure under its name); `allowlisted_failure_count` must equal how
many it absorbed. It is never reported as `matched_pass`.

`changed-surface-plan --record <dir>` writes an `origin: shadow_plan_step`
record for CI artifacts instead of state; a failed plan is recorded as
`planner_error` and still exits nonzero, so run it non-blocking.

The command is shadow-only. Its receipt is queryable telemetry, not passing
target evidence, and the configured full validation command must still run.
Every eligible bounded candidate includes the nonempty mandatory baseline and
the complete literal test list of every affected compatible family. A
schema-v2 medium-risk family also includes every reviewed literal
`extended_tests` neighbor; a high-risk family or `full_required_paths` match
selects full. Schema v1 remains affected-only. Unknown paths never become a
bounded success. The receipt's `selection_tier` is shadow telemetry and cannot
authorize a merge. A
build-incompatible family must name a typed, non-advisory secondary target; the
plan stays blocked until evidence from that target proves its own declared
`validation_build_type`, the same exact head, and completion within 24 hours.
Direct and active-profile advisory targets, reused evidence, and older records
do not qualify. The evidence must bind a clean pre-execution checkout at the
authenticated head and tree. Required secondary targets must currently be
concrete local validation contracts, not remote, cloud, or composite wrappers.
Prepared-state reuse must be disabled on the secondary target. Never substitute
resumed or warm-reused stage execution for the full required contract. Never
substitute full Debug for a Release-only installed-SDK
family or treat historical Release evidence as sufficient. See
[`docs/changed-surface-selection.md`](../../docs/changed-surface-selection.md).
The optional POSIX execution canary is independently machine-global and
default-off. For schema v3, `shadow_compare` builds the receipt-bound producer
targets and runs selected tests before the original full build and test suite,
returns the full result, and persists comparison evidence; `authoritative`
requires a separate graduation review. Repository and local overlay config
cannot activate either mode. Authoritative activation also requires the exact
reviewed shadow policy digest for the canonical repository and exact target in
trusted machine-global
`changed_surface_execution.accepted_shadow_policy_digests."<owner/repo>".<target>`.
The legacy scalar remains supported only when the scoped table is absent;
configuring both is ambiguous and fails closed.
The `same_base_canary` posture is a shadow-only one-lane comparison: it pins
one base/tree and requires pass 2 to bind to pass 1's full-shadow record. A
missing or mismatched pass-1 record is inconclusive and never grants merge
authority.
For `--resume-from test`, Shipyard authenticates all eligible target plans in a
read-only preflight and refuses schema-v3 execution before activation
persistence or substitution. It could skip producer builds and test stale warm
artifacts. If every plan is schema v2 or ineligible, it preserves the original
stages and resumes the ordinary test stage without a second observation or
activation. Restart schema v3 from `build` or start a fresh validation.

For a prospective `shipyard pr` push, selected execution is transport-only and
remains machine-global default-off. Shipyard accepts exactly one non-delete
branch update and authenticates the configured `core.hooksPath/pre-push` as a
protected-base-tracked regular file with the platform-valid Git tree mode
(executable on POSIX) whose bytes remain identical before and after the push.
The private result path, nonce, and prospective
receipt identity are supplied by Shipyard; the hook result must bind the exact
head, tree, changed paths, selected tests, and hook digest. Any missing,
ambiguous, changed, symlinked, or mismatched input falls back to the full
authoritative validation contract.

Schema v2 has a default-off test-stage promotion contract; schema v3 extends it
to an atomic build-and-test contract for controlled local POSIX canaries. A
bounded command is eligible only after Shipyard re-derives the
exact receipt from protected-base policy and binds it to the original target
validation digest, workflow digest, clean head/tree identity, proven POSIX
transport, and a trusted machine-global enable bit. Any mismatch, unsupported
transport, unknown/high-risk path, or disabled switch keeps the configured full
build and test stages. The payload is size-limited canonical URL-safe base64 plus SHA-256;
test names are never interpolated into a regex or shell expression. The
library contract alone does not activate selection: the queue/orchestration
layer must still snapshot and substitute the immutable plan before bounded
results can become authoritative.

A provenance fallback (stale base, merge-base mismatch, incomplete diff) still
binds the digest of the base policy whenever that policy validates, so it
promotes to an ordinary full-suite disposition and, under `shadow_compare`,
reaches the stale-base shadow comparison. `promotion_error` with "policy
digest does not match" therefore means a genuinely different policy; "carries
no policy digest" means the base policy itself failed validation. When reading
`changed-surface-results/**/fallback-*` diagnostics, a `full_fallback` line
names the planner reason after the colon (for example
`PlannerSelectedFull: TestTopologyChanged`): that reason, not the planner, is
usually what keeps a repository at zero reduced selections.

## Cross-PR evidence reuse

Skipping a target because a change cannot reach it is done by changed-surface
selection, declared under `[targets.<name>.changed_surface_selection]` in the
protected base commit. See
[`docs/changed-surface-selection.md`](../../docs/changed-surface-selection.md)
for the schema and fail-closed rules. The older per-target
path-glob reuse key from the Python CLI is not read by the current CLI; do not
add it.

Live reuse is gated by a switch that reads `shadow` unless it is exactly
`live`. Inspect it with `shipyard reuse switch --json`, and turn it off with
`shipyard reuse trip` (dry run unless `--apply`).

## Warm-pool runner reuse

Cross-PR evidence reuse (above) skips the whole target when nothing
the target cares about changed. Warm-pool reuse is a narrower
optimisation: even when the diff *did* touch paths the target runs
against, the *runner itself* (SSH host, local workdir) doesn't need
to be re-cloned and re-dep-installed every time. When a PASS landed
within the last few minutes, the next ship on the same SHA can
re-enter the already-populated workdir and skip the pre-stage
(clone / sync / deps install). Validate — configure / build / test —
re-runs in full, so a code change is never silently masked.

Off by default. Opt in per target:

```toml
[targets.ubuntu]
backend = "ssh"
host = "ubuntu"
platform = "linux-x64"
# Hold the workdir open for 10 minutes after a PASS. Same-SHA ships
# within the window skip clone/sync/deps. Default 0 = feature off.
warm_keepalive_seconds = 600
```

### Three disable levels — why all three exist

| Level | Knob | When to reach for it |
|-------|------|----------------------|
| Per-target | `warm_keepalive_seconds = 0` (default) | Targets that rely on a pristine env (release validation, flaky build scripts) stay cold-only. |
| Global kill switch | `SHIPYARD_NO_WARM_POOL=1` env var | A CI that shells out to `shipyard` from inside another workflow — the outer runner is already ephemeral, and warm-pool state on that runner would be per-job noise. One-shot fresh escape hatch. |
| Per-ship CLI flag | `shipyard ship --no-warm` / `shipyard run --no-warm` | An agent deliberately wants a cold-start for this one ship — typically when debugging a pre-stage regression or confirming a clean-room build. |

The three levels compose: any one of them is enough to force a cold
start. Why this isn't simply always-on:

1. **Cloud runners cost money per second.** Silent always-on reuse on
   a paid provider would surprise a monthly bill.
2. **State drift is real.** Tests leave tmp files, build scripts
   assume fresh `~/.cache`, background processes upgrade deps.
   "Cold every time" is a correctness fence some users rely on.
3. **Sometimes the point IS cold.** Release-validation lanes
   deliberately want a pristine env to catch "works on my machine"
   regressions.

### Mechanics (what gets skipped, what still runs)

When a warm-pool hit fires, the dispatcher passes `resume_from=configure`
to the executor — the same machinery that powers `shipyard run
--resume-from <stage>`. The remote:

- Keeps the existing workdir at the recorded SHA — no re-clone, no
  bundle delivery, no `git checkout`.
- Skips the `setup` stage (the conventional home for deps installs).
- Runs `configure`, `build`, `test` as normal.

A validation config that uses a single `command` field (no stage
breakdown) can still benefit — the pre-stage skip still applies, but
the single command always runs in full.

### Eligibility and eviction

| Condition | Behavior |
|---|---|
| Target is on backend `cloud` / `github-hosted` | Silently ineligible. Workflow runs are ephemeral — there's nothing to keep warm. Shipyard warns once per invocation so a misconfigured target surfaces, not silently. |
| Current job SHA differs from the pool entry's SHA | Miss → cold start. The pool is strictly same-SHA; it is not a cross-SHA workdir cache. |
| Pool entry past `expires_at` | Pruned on lookup; cold start. |
| Any non-PASS outcome after a warm reuse was applied | Entry evicted. The pool never serves a dirty workdir twice. |
| `SHIPYARD_NO_WARM_POOL=1` set | Every lookup short-circuits to miss; no entries are recorded either. |

### How it surfaces

- `shipyard targets warm status --json` lists every live entry with
  target, host, backend, workdir, SHA, TTL remaining, expires_at,
  created_at. Expired entries are pruned as a side effect.
- `shipyard targets warm drain [--yes]` empties the pool — use after a
  host reboot, runner-image change, or any event that invalidates
  the tracked workdirs.
- Pool file lives at `<state_dir>/warm_pool.json`. Safe to delete
  manually; worst case, the next ship cold-starts.

### When to enable

- SSH lanes against a long-lived host where `apt install` / `npm
  install` / `cargo fetch` dominates the per-run wall clock.
- Local lanes with expensive first-run setup (e.g. virtualenv
  creation, system framework bootstrap).

### When NOT to enable

- Release-validation lanes — you want pristine every time.
- Flaky targets that sometimes leave lockfiles behind.
- Cloud / GitHub-hosted lanes — the backend is ineligible; the knob
  has no effect and Shipyard warns to reconcile the config.

## Failure classification

Every non-passing `TargetResult` and `EvidenceRecord` carries a `failure_class` (visible in `shipyard run --json`, `shipyard evidence --json`, and `shipyard watch --json`):

| Class | Meaning | Retry policy |
|-------|---------|--------------|
| `INFRA` | Network/SSH/runner availability problem (`Connection refused`, `ssh: connect`, `Network is unreachable`, `RUN_IN_DAYS_DEAD`, etc.) | Auto-retry on the next backend in the fallback chain |
| `TIMEOUT` | Hit the wall-clock cap | Auto-retry once |
| `CONTRACT` | `[validation.contract]` marker missing | Never retry — product bug |
| `TEST` | Non-zero exit with no infra/contract markers | Never retry — authoritative test failure |
| `UNKNOWN` | Fallback when the heuristics can't decide | Surfaced to the agent; not auto-retried |

Agents should read `failure_class` before deciding whether to retry, escalate, or surface to a human.

## Advisory lanes (lane degrade-mode)

Not every lane should block the merge. A matrix with one noisy runner (flaky Windows, experimental macOS-ARM64) still wants to keep shipping when the known-problem lane is red. Mark it advisory:

```toml
[targets.windows]
backend = "cloud"
platform = "windows-arm64"
advisory = true
```

A red advisory lane surfaces in `shipyard watch` and the PR body but does **not** block `shipyard ship` / `shipyard auto-merge`. Required lanes (the default — `advisory = false` or unset) still must be green.

Queue capacity is replenished per completed worker. A fast job finishing beside
a slow job should admit the next eligible queued job immediately instead of
leaving that slot idle until the whole batch ends. Scheduler deferrals retain
their backoff timestamp, and an admission error must not strand another active
worker's durable job in `running`; the coordinator drains and records active
completions before returning the original error.

### Overriding per PR — the `Lane-Policy:` trailer

Sometimes a release candidate needs to treat a normally-advisory lane as must-green (or vice versa). Put a trailer on the **tip commit** (never in the PR body):

```
Lane-Policy: windows=required
```

Multiple pairs, space- or comma-separated, are fine:

```
Lane-Policy: windows=required macos=advisory
```

The trailer overlays the config for this PR only. Unknown target names are ignored silently.

### Advisory vs quarantine — when to reach for which

| Question | Tool |
|---|---|
| "This lane is permanently flaky, I want to suppress TEST/UNKNOWN failures but still block on INFRA/TIMEOUT/CONTRACT." | `.shipyard/quarantine.toml` |
| "This lane is intentionally noisy / experimental / optional; its status is informational at all times." | `advisory = true` |
| "Just this one PR: escalate a normally-advisory lane to required." | `Lane-Policy: <target>=required` trailer |

They compose cleanly: a target can be both quarantined and advisory; the advisory flag is the wider knob.

### What the surfaces look like

- `shipyard watch` (human) dims advisory evidence/runs and tags them `(advisory)`.
- `shipyard watch --json` emits each dispatched run with a `required: bool` field so a downstream agent can filter without re-reading the config.
- The PR body opened by `shipyard ship` lists advisory lanes under an "Advisory lanes" section, calling out any overrides that came from the `Lane-Policy` trailer.

## Flaky-target quarantine

`.shipyard/quarantine.toml` is an opt-in list of targets whose `TEST` or `UNKNOWN` failures should be treated as advisory during the merge decision. `INFRA`, `TIMEOUT`, and `CONTRACT` failures are *never* suppressed — quarantine only hides authentic test flakiness, not infrastructure or contract bugs.

```toml
[[quarantine]]
target = "windows-arm64"
reason = "flaky Windows runner apr-2026 outage"
added_at = "2026-04-18"
```

Manage via `shipyard quarantine {list,add,remove}` (see table above). The merge check surfaces quarantined failures in the `advisory` field of the JSON payload; reviewers still see them but the merge is not blocked.

Remove a target from quarantine the moment the underlying flakiness is fixed — the list is meant to be short-lived.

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
overflows when `RUST_MIN_STACK` is unset. To find a frame like this, read the
prologues: `xcrun objdump -d` the test binary and look for
`sub x9, sp, #N, lsl #12` (a stack-probe loop) at the top of a function.

### All platforms failing identically is USUALLY a lint — read the step name anyway

**Correction to the first version of this note, paid for on one PR.** #583 went
all-platforms-red three times in a row and it was three DIFFERENT causes:
`cargo fmt`, then clippy's `unchecked_time_subtraction`, then a real `cfg`
break where `cargo check` on macOS passed while Windows failed to compile. The
pattern got the first two and would have sent me looking for a lint on the
third.

**The discriminator is the failing STEP NAME, not the platform pattern.** Step 5
`Check formatting` and step 8 `Run clippy` are lints; step 6 `Run tests` failing
with `error[E0425]: cannot find value ... in this scope` is a compile break that
merely shares the shape.

A `cfg(unix)` break is the one a macOS dev cannot see locally, and it hides in
two places, not one: gating a test module is not enough if the **functions** it
exercises are themselves ungated while their siblings carry the attribute. When
a symbol goes missing on Windows, audit **every** reference to it rather than
fixing the one the error names — the second attempt is otherwise identical to
the first. A true cross-check is not available locally either: `cargo check
--target x86_64-pc-windows-msvc` cannot build `libsqlite3-sys` or `zstd-sys`
without a Windows C toolchain, so say what you actually verified.


When Linux, macOS and Windows all go red on the same PR, the reflex is to look
for a portability break. Check the failing *step number* first: a genuine
portability break fails at different steps on different platforms, while a lint
fails at the same early step on all of them because every platform runs it.

`cargo fmt --check` is the common one and it costs a full CI round-trip to
discover. Reproduce it locally before pushing. `cargo fmt` may not be on PATH
even when `rustup component add rustfmt` reports the component is up to date:
`cargo` resolves subcommands by searching PATH for `cargo-fmt`, so invoking
cargo by absolute path finds neither. Put the toolchain's own bin directory on
PATH first:

```sh
export PATH="$(dirname "$(rustup which cargo)"):$PATH"
cargo fmt --check
```

### A handoff that refuses AFTER the push leaves an invisible PR

When `shipyard pr` fails at the handoff rather than at PR creation, the pull
request already exists — but with no `shipyard:managed` label and no local
ship-state, so it is invisible to `shipyard status` and to the queue tick. Do
**not** re-run `shipyard pr`; that risks a duplicate. Find it and adopt it:

```sh
ghapp pr list --repo <owner/repo> --head <branch> --state all
shipyard ship --pr <n>
```

The known cause of this was a slug-canonicalisation bug in the legacy fallback
hatch, fixed by making it canonicalise rather than demand canonical input. If
you see the same symptom again, read the failing step name and check whether the
handoff or the PR creation failed — they leave very different states behind.

### A local queue with `running: 0` and aging pending jobs: sample the daemon

When `shipyard status` shows pending local jobs that never start while the
daemon answers `daemon status`, do not start with leases or the merge-queue
hold. `sample <daemon-pid>` first: if the main thread is parked in a child
process (for example `git rev-parse` inside `observe_merged_ship_jobs`), the
tick is wedged on that child. A known macOS cause is an unanswered
removable-volume privacy prompt after a self-update; see the `shipyard` skill,
"Nothing on the daemon tick may run a child process without a deadline". A
stale lease in `daemon-worker-capacity/leases.json` from a dead owner is taken
over after 30s and is not by itself a wedge.

## Troubleshooting

- `shipyard doctor --json` — checks git, ssh, gh, nsc are installed
- `shipyard status --json` — shows configured targets, queue state, and live target status
- `shipyard logs <id> --target <name>` — full log for a failed target
- A row in the run summary that reads `<target>   error   ssh` prints the underlying backend error on the following indented line (`✗ <target>: Bundle apply failed: …` plus the log path). `shipyard targets test` exercises only `ssh <host> echo ok` — it does *not* run bundle create/upload/apply or the remote validation command, so a probe pass does not imply `run`/`pr` will succeed. When the error line says `Bundle apply failed` / `Bundle upload failed`, inspect the per-target log first; the probe's "reachable" verdict is a prerequisite, not a guarantee.
- If a target is unreachable with no fallback, `run` / `ship` / `pr` exit **3** (distinct from 1 validation-failed and 2 config-error) with a message that names the target, the failure category (`auth`, `host_key`, `network`, `timeout`, `unknown`), and the last ssh error.
- `shipyard run --allow-unreachable-targets --json` — proceed with the lane **SKIPPED, NOT validated**. The warning is loud by design because muscle-memory use of this flag (Pulp pre-2026-04-20) hid real backend outages.
- `shipyard run --skip-target <name>` — **deliberately** skip a lane (no probe run). Use this when you already know you don't want to validate the target — `--allow-unreachable-targets` is for "I want this target, but the backend is down right now."
- `shipyard cloud defaults --json` — inspect the current cloud workflow/provider dispatch plan

## Shipping a PR (the `shipyard pr` path)

When the user says "push a PR", "ship this", "ship it", "we're done", "merge this", or "push it" — run `shipyard pr` (or the `/pr` slash command — see `commands/pr.md`). It wraps `shipyard ship` with the skill-sync and read-only version gates before handing off to the push/PR/validate/merge flow.

After pushing and before opening a new PR, `shipyard pr` warns about changed text files whose GitHub compare entries lack the per-file patch the fleet reviewer needs, and lists them in `--json` as `no_patch_files`.
The fleet reviewer reconciles each file's patch, so an omission usually blocks its verdict.
Use `--refuse-no-patch` to stop PR creation when the check finds such a file. An unavailable, capped, or incomplete Compare response emits a coverage warning.

The same Compare response supplies file counts and additions plus deletions.
`shipyard pr` warns above 4,000 changed lines or 150 changed files.
Split the PR into changes under about 2,500 changed lines each and within the
file limit. Use `--refuse-oversize` to stop before opening an oversized PR;
it also stops when Compare is unavailable, capped, or lacks line counts, since
the limits are then unverified. In `--json`, `review_limits_exceeded` lists the
counts and limits, and `size_check_complete` says whether they were verified.
Compare counts exclude context and diff headers. The check covers only the
line and file limits; it does not measure diff or per-file byte size.

The orchestration, in order:

1. `skill_sync_check.py --mode=report` — hard-fails if a mapped path was touched without a `SKILL.md` update or a `Skill-Update:` trailer on the tip commit.
2. `version_bump_check.py --mode=report` rejects version-file edits (dependency and feature edits in `Cargo.toml` and `Cargo.lock` pass), and version-at-land assigns both surfaces after merge.
   The pre-push hook resolves its diff base with `scripts/resolve_diff_base.py` (the merge-base of `origin/main` and `HEAD`), not two-dot `origin/main`, so commits main gained after the branch was cut are never read as the branch's own edits; `SHIPYARD_PREPUSH_BASE` still overrides it.
3. Push the branch, check GitHub compare for missing patches, then create the PR.
4. If `[pr.provenance]` is configured, run its exact argv with the submitting session's environment. A required hook must succeed before any durable handoff or validation dispatch. The owner is registered before the hook runs, so a failed hook does not leave the pull request without one.
5. With `[merge_steward].auto_handoff = true` on the protected base branch or explicit `--workstream-id`, write the exact-head server receipt and managed label immediately after provenance, before validation begins. The PR branch cannot enable the project default. The fallback workstream is `OWNER/REPO#PR` and the fallback context is the PR URL; `--no-steward-handoff` is an explicit override.
6. On merge, `.github/workflows/auto-release.yml` tags the CLI bump as `v<x.y.z>`. The existing tag-triggered `release.yml` builds the 5-platform binaries and publishes the GitHub Release.

### Atomic PR provenance hook

Use a repo-owned argv hook when PR labels/footer must survive a submitting agent
being interrupted immediately after the server receipt:

```toml
[pr.provenance]
command = ["whence", "--pr", "{pr}", "--auto"]
required = true
```

The command is never shell-evaluated. Shipyard expands `{pr}`, `{repo}`,
`{head}`, `{branch}`, `{base}`, and `{url}` per argument and also exports them as
`SHIPYARD_PR_NUMBER`, `SHIPYARD_PR_REPO`, `SHIPYARD_PR_HEAD`,
`SHIPYARD_PR_BRANCH`, `SHIPYARD_PR_BASE`, and `SHIPYARD_PR_URL`. It inherits the
current agent/cmux/router environment so Whence can record truthful workstream,
launcher, route, and router fields. A configured hook defaults to required and
fails before the exact-head steward receipt, managed label, queue state, or
validation dispatch. `shipyard ship --pr` never invokes it: a recovery session
must not overwrite provenance captured by the original submitter.

`shipyard ship --pr N` is recovery from the exact live PR worktree, not a way
to bind the current checkout to another PR. Before any queue, ship-state, or
validation mutation, Shipyard requires the current GitHub origin, branch, and
full HEAD to equal the authenticated PR repository, head branch, and head SHA.
Switch to the exact PR worktree when this guard rejects a stale, detached,
fork-origin, or unrelated checkout. If that exact worktree intentionally moved
since the previous ship attempt, Shipyard also rejects the stale scoped
ship-state before queue insertion; verify the new head, then acknowledge it
with explicit `--adopt-head`. Never automate that flag. A fast-forward (the
recorded head is an ancestor of the new head on the same base, e.g. after
merging main into the branch) is the exception: Shipyard adopts it itself.

Never run `gh pr create` + release separately. Never run the gate scripts by hand.

`shipyard cancel <job> --reason <why>` is an execution boundary, not only a
ledger mutation. A running local or SSH validation observes the durable
cancellation through its progress callback and terminates the supervised
process tree, including descendants. The returned job remains `cancelled` with
the exact durable reason; it must not consume a runner until the current build
stage exits naturally. Automatic already-merged cancellation is stricter: it
requires typed repository/PR/exact-head proof, durably freezes and proves the
whole process tree dead before releasing capacity, and generation-CAS removes
only the terminating worker's receipt. A restart resumes that transaction; it
does not require the separate receipt after the exact frozen-tree transaction
is durable, but it must preserve and refuse any present replacement generation.
A missing receipt without a durable termination transaction remains fenced for
agent recovery because root absence cannot prove reparented descendants dead.
Once an exact AlreadyMerged cancellation proof is stored, the daemon stops
repeating the remote merged-head observation and proceeds only through local
termination recovery. A deferred transaction follows the same crash phases and
returns the original job to pending exactly once after tree death and lease
release.

### Gate-script path resolution

`shipyard pr` looks up each gate script in this order — the first hit wins:

1. Env var (`SHIPYARD_SKILL_SYNC_SCRIPT`, `SHIPYARD_VERSION_BUMP_SCRIPT`, `SHIPYARD_VERSIONING_CONFIG`).
2. `.shipyard/config.toml` `[validation]` keys (`skill_sync_script`, `version_bump_script`, `versioning_config`).
3. `tools/scripts/<file>` — common CI-tooling layout (used by Pulp).
4. `scripts/<file>` — Shipyard's own default.

Missing-script errors list every probed location and every override knob. Consumer repos that keep their tooling under `tools/scripts/` need no configuration; other layouts should set the env var or the `[validation]` key rather than moving the script.

## Consumer-repo pin bumps (`shipyard pin bump`)

Consumer repos (pulp, spectr, …) pin a specific Shipyard release via `tools/shipyard.toml` and install it through `./tools/install-shipyard.sh`. `shipyard pin bump` is the one-shot: it rewrites the pin, runs the installer, verifies `shipyard --version` matches, and opens the PR.

**Mental model for multi-worktree / multi-project setups:** just run `shipyard pin bump` in whichever consumer worktree is most up-to-date. Don't hand-edit `tools/shipyard.toml` — the command's guards are what keep you out of trouble. Two refuse-by-default guards fire before any side effect:

1. **Downgrade refusal** — if the target is older than the currently-installed `shipyard` binary (the `~/.local/bin/shipyard` that `install-shipyard.sh` will overwrite), the command refuses. The common trigger is running this in a stale worktree that still pins an old version. Remediation: rebase onto main, or pass `--allow-downgrade` if you really do mean to regress the global.
2. **Redundant-branch refusal** — if `origin/main:tools/shipyard.toml` already pins a version >= the target, the command refuses. Trigger: branch is behind main; opening a PR here produces a no-op at merge time or a conflict. Remediation: rebase/merge `origin/main`, or pass `--allow-redundant`.

Both guards are skipped silently when their inputs are unavailable (no `shipyard` on PATH, offline, no `origin/main`) — advisory, not load-bearing.

`shipyard pin show` reports the current pin and the latest upstream release without touching anything — safe to run anywhere.

## Pulp dependency channels (`shipyard dependency pulp`)

This is the opposite pin direction: a plugin/consumer tracks an immutable Pulp
release in `.shipyard/config.toml` and a committed JSON lock. It is opt-in.
Active first-party repositories should adopt the explicit `latest-qualified`
template; production repositories may set `stable` plus a reviewed
`stable_tag`; frozen repositories may set `fixed` plus an exact tag and peeled
commit. Never substitute `main`, a branch, a prerelease, or an inferred “N-1”
stable release. See `docs/dependency-channels.md` for complete repo-level
templates.

Use `shipyard dependency pulp update` to qualify and open the pin PR. The
command requires trusted machine-global Shipyard GitHub App auth and rejects
ambient credentials. It verifies the immutable GitHub Release proof, exact
asset/checksum inventory, and SLSA build provenance before writing a lock with
the exact tag object, commit, asset digests, and provenance statement digests.
Same-version identity swaps, changed assets, missing proof, and non-fixed
downgrades stop fail-closed. A qualification cache may avoid repeated SDK
downloads when reproducing a tracked proof, but its key includes the complete
immutable release identity; untracked candidates are freshly verified. Scan all
GitHub release pages and every candidate's separately paginated asset inventory.
Only deterministic qualification rejection may try an older version; abort on
API, auth, download, token, or I/O failure. The App-authored writer pins the
validated helper token, resolves its bot identity, disables repository
hooks/helpers, requires explicitly configured trusted absolute native
executables for token-bearing `gh`/`git`, verifies an exact lock-only commit,
and rechecks the consumer base before push/PR creation. Build
provenance must bind the tag ref and peeled commit in the GitHub certificate,
not only workflow-authored predicate fields. Branch identity binds both base SHA
and full lock digest; first push is create-only, and reuse requires the exact
commit/tree plus App-authored PR envelope. Never adopt an orphan or foreign
branch. Later valid attestations cannot replace the exact proof already recorded
in a lock.

Make `shipyard dependency pulp verify` a required consumer PR check. It bypasses
the cache and independently reproduces the lock from freshly downloaded and
verified assets. The consumer build must still verify the SDK bytes it uses and
the extracted `sdk-provenance.json` against that lock; Shipyard qualification is
not build authority.

## State-machine lane + doc-sync gate

A dedicated Rust test suite exercises ship-state transitions under `cargo test --all-targets --locked`. Failures show up in the cross-platform test matrix and the coverage gate.

A doc-sync gate enforces that `docs/ship-state-machine.md` moves whenever the mapped Rust ship-state or command modules change. Mechanism is `scripts/doc_sync_check.py` + `scripts/doc_sync_map.json` (mirrors `skill_sync_check.py` but targets free-form docs). Bypass via `Doc-Update: skip doc=<path> reason="..."` trailer.

## Bypass trailers (tip commit)

### Bounded metrics observation

`shipyard metrics import github` is observational and supervises each GitHub CLI
request under a fixed process-tree deadline. A timeout is an incomplete
observation, not a zero-job or failure result; preserve the nonzero refusal and
retry only through a later bounded invocation.

| Gate          | Trailer                                                      |
|---------------|--------------------------------------------------------------|
| Version bump  | `Version-Bump: <surface>=<patch\|minor\|major\|skip> reason="..."` |
| Skill update  | `Skill-Update: skip skill=<name> reason="..."`              |
| Doc-sync      | `Doc-Update: skip doc=<path> reason="..."`                  |
| Auto-release  | `Release: skip reason="..."`                                 |
| Lane policy   | `Lane-Policy: <target>=required\|advisory` (escalate/demote for this PR only) |

**At land, versions come from the change, and only `Release: skip` opts out.** A PR needs no `Version-Bump` trailer: version-at-land assigns versions on main and the gate reports "assigned post-merge". version-at-land ignores `Version-Bump: <surface>=skip` (Shipyard #1393 lost 11.5 h of release to one); `Release: skip reason="..."` is the opt-out.

**`Version-Bump` is authoritative when set.** The override wins against both the path-based heuristic and the conventional-commit subject ceiling. If you want a bug fix to ship as `cli=patch` even though it touches many public-API files, write `Version-Bump: cli=patch reason="bug fix"` — the trailer is the author's explicit accountability, and the reason string is reviewable. Two escape hatches stay in place: `skip` zeroes the level, and an override on a surface that wasn't actually touched is ignored (no rubber-stamping unrelated bumps).

**Gotcha:** anything under `.github/workflows/**`, `.claude-plugin/**`, `commands/**`, `agents/**`, `hooks/**`, `scripts/release.sh`, `scripts/ci_matrix.py`, release packaging scripts, or `src/**` triggers the `ci` skill's path map (`scripts/skill_path_map.json`). Update this SKILL.md in the same PR — or use the `Skill-Update: skip` trailer with a real reason.

Self-hosted CI must not inherit the host's production Shipyard configuration.
Run Rust tests and coverage with {% raw %}`SHIPYARD_TEST_HOME: ${{ runner.temp }}`{% endraw %}; this
override is enabled by the CI-only `ci-test-home` Cargo feature for unit tests
and production-shaped integration binaries, while official release builds
omit the feature. It leaves the runner-managed HOME, Cargo, and Rustup paths
intact. Golden tests for generated text
compare logical LF content after normalizing checkout-only CRLF; do not weaken
any other byte or semantic assertion merely to accommodate Windows checkout
policy.

**Durable resume projections are two-dimensional and inert until activation.**
Keep terminal runtime (`cmux` or optional HerdR) separate from agent/provider
transport (native Codex/Claude plus any router such as Subrouter). A terminal
adapter must not replace or imply the provider route, and missing Subrouter
provenance must never fall back to direct `codex`.
Reconcile resume records even when the authoritative terminal-handoff update is
a no-op so legacy ledgers backfill on restart. Publish or roll back both maps as
one crash-consistent ledger image, and keep `dispatch_enabled=false` until the
outbox, acknowledgment, and physical canary gates are separately complete.

**Pulp macOS cache readiness is exact and default-off.** Generate cache
identities from the complete read-only no-follow tree inventory; a directory
name or `claimed_bytes_avoided` is not evidence. Probe all required M3
generations before M1, require exact policy inventory and freshness on both,
and persist paired zero-model evidence without overwrite. Remote M1 proof must
cross the protected digest-pinned companion transport and bind exact
host/session/route/capability/staging/reserve/terminal/manifest authority plus
carrier-origin byte, digest, and monotonic timing counters. Use only the
explicit pinned strict-SSH carrier: LAN first, independently pinned Tailnet
only after a transport failure, and never ambient SSH/config. Tailnet cache
measurements cannot close the LAN/session gate. The proof supplies no authority
beyond its exact receipt and never authorizes cache mutation or canary execution. See
`docs/pulp-mac-cache-readiness.md`.

**Detached daemon temp roots must not depend on the launching shell.** A daemon
started from launchd or a minimal SSH environment may inherit no `TMPDIR`.
Platform libraries then fall back to `/tmp`, which is a symlink on macOS and is
correctly rejected by hardened consumers that open parent directories with
`O_NOFOLLOW`. `shipyard daemon start` therefore creates an owner-private real
directory under its state-owned daemon root and exports that exact path as
`TMPDIR` before detaching. Preserve the real-directory and mode-0700 checks;
adding a shell-profile export does not fix unattended workers.

**A self-update must refresh through the verified replacement binary.** The
process running `update --refresh-daemon` may predate daemon-spawn fixes in the
release it just installed. After exact version verification, it invokes the
installed binary's `daemon refresh` with explicit mode/global/state paths and
requires the typed refresh receipt. Do not call old in-process refresh code or
accept child exit zero without the exact receipt.

**A spawned daemon always carries its watch set on argv.** fleet-update binds
the refreshed daemon by comparing the launch rendered from its reported
`configured_repos` with the live `ps` argv. A `daemon run` with no `--repo`
picks the fleet default itself, so a refresh on a host whose daemon was not
running produced an argv without the repositories the daemon then reported,
and the update rolled back (m1 at v0.345.0, m5 at v0.394.0, issues #907/#908).
Refresh and execution auto-start now resolve that default before spawning and
pass it explicitly; keep any new spawn site on `explicit_daemon_repos`. The
evidence error names the broken binding (`launch identity: rendered argv
sha256 … != loaded argv sha256 …`).

Daemon-owned validation must not use the daemon's protected `TMPDIR` for test
fixtures. When local validation inherits that state-owned path, Shipyard gives
the validation subprocess a fresh owner-private directory under the platform's
real temporary root and retains it for the run. Keep protected-path checks
unchanged; explicit trusted validation environment remains authoritative.

**Manual release fallback:** `./scripts/release.sh` still exists for emergencies but is no longer the happy path. Normal releases flow through `shipyard pr` → merge → auto-release workflow.

**Local Linux lease liveness:** one `runner local-linux-lease` fleet
observation has a single 20-second budget across auth plus all paginated GitHub
reads. Timeout is a reportable `fleet_unreadable` clear decision, including in
`--json` mode; applied variable mutation has a separate 10-second budget. Do
not wrap this operator in an unbounded `gh` polling loop.

**`RELEASE_BOT_TOKEN` is required for the auto-release chain to fire.** Without it, auto-release silently degrades — tags get created via `GITHUB_TOKEN` but GitHub doesn't trigger workflows on `GITHUB_TOKEN`-pushed tags, so `release.yml` never runs and no binaries ship. Run `shipyard doctor` to check; if the secret is missing, follow the "One-time setup" section in `RELEASING.md`. `shipyard pr` will also print a heads-up before pushing the PR if the secret isn't present.

**Vellum local-runner ownership mismatch:** GitHub `offline + busy` is a
reconciliation signal, not ordinary capacity and not permission to cancel a
job. Correlate `shipyard runner status` with `tartci doctor --reap --json`
twice across a bounded interval; record the exact runner, VM, lease,
supervisor, and job IDs. Preserve protected-queue work while ownership is
live or uncertain. Current TartCI emits `offline_busy_wait_for_github`, not a
machine-checked orphan verdict, so preserve and escalate that state. Do not
invent recovery authority from missing telemetry; a future orphan verdict must
land in TartCI and be pinned before job-specific recovery is permitted.

**Rust CLI tests need executable-sized harness stacks.** Shipyard's top-level
Clap dispatch enum is sized for a normal CLI process, while Rust test-harness
workers default to smaller stacks on Linux and Windows. Keep
`RUST_MIN_STACK=8388608` on both the ordinary CI test step and the coverage test
step. Test parsing itself no longer depends on it: the test-only
`Cli::parse_from` and `Cli::try_parse_from` run Clap on an 8 MiB thread, so the
whole lib suite passes with the default worker stack. A stack overflow that
moves between otherwise unrelated tests is a harness-policy failure: do not
rerun it blindly or keep wrapping individual tests. Focused low-stack controls may still prove a particular test
body, but they do not replace the shared CI worker-stack contract.

**Fence local queue admission before a host-wide CI transition.** Use
`shipyard queue-hold exec --purpose tartci-pool-off --host-id <id> --service
<label> [--repo <owner/repo>] [--runner <name>] -- <transition-command>` so the
child inherits the live `queue.lock` open-file description. Supply every
applicable repository and persistent-runner identity; provider-only hosts may
have neither. Shipyard assigns
the positive monotonic generation and exports it with the other exact hold
identity fields. The transition must call
`shipyard queue-hold verify` under its own transition lock immediately before
each exact service mutation and again before publishing terminal participation
state. Exit `3` is a typed refusal, `124` means bounded lock timeout/no child,
and `125` means setup or observation failure. A static ledger, PID, filename,
or earlier verification is never authority; stale scope/generation, owner
death, close/reopen of the same inode, or revocation must refuse. Revocation
between service batches preserves already completed safe shutdown but forbids
remaining mutations and terminal-state publication. This host-local hold does
not prove GitHub persistent-runner drain, lease/VM idleness, or host capacity;
those independent fail-closed gates remain required.
**Webhook failures are typed.** Registrar 404/not-found and retryable
408/409/429/5xx/timeout outcomes remain distinct from scope/auth failures;
persisted stale bindings are reconciled only after exact remote evidence is
re-read.

### The companion binary is release infrastructure, not a feature

`shipyard-workstream-provider` is named after a feature that no longer exists,
but it is a **release-pairing artifact** and four live paths require it:

- `scripts/package_release.py` — `raise SystemExit("Built companion binary not
  found")`. The release build fails without it, on every platform.
- `install.sh` — `REQUIRE_PROVIDER=1` for every version at or above 0.127.0;
  on macOS the companion ships **inside the DMG** and the installer hard-fails
  if it is absent.
- `src/app/fleet_update_cmd.rs` — `fleet update` verifies presence, adjacency,
  mode 0700, `--version`, and SHA-256 in its auth-generation evidence.
- `hooks/check-cli.sh` — blocks with "Installation is incomplete" if the
  same-directory provider is missing or version-mismatched.

Reading only `release.yml`'s asset globs is what makes this look
Linux/Windows-only; those cover the standalone assets and miss the DMG path
entirely. Any Mac that installed Shipyard has the binary.

### The companion version gate is two-sided; arm it in the same change that stops publishing

`companion_required_for_tag(tag, MIN_PAIRED_BINARY_TARGET, FIRST_TAG_WITHOUT_COMPANION)`
is a **range**, not a floor:

- below the bound the companion must be **present**, owned by the invoking
  user, mode 700, and digest-matched
- at or above it the companion must be **absent**

`FIRST_TAG_WITHOUT_COMPANION` is `None` today, meaning every release from
0.127.0 onward still publishes the companion. Arming it therefore has to land
in the *same* change that stops building, packaging, and installing the
companion. Arm it early and every host verifies an absence the installer just
wrote; arm it late (or never) and the first release that drops the companion
fails verification on every host. Either half alone breaks `fleet update`
fleet-wide, and nothing in the build or the test suite points at the cause.

The regression test is
`app::fleet_update_cmd::tests::companion_pairing_applies_to_a_bounded_tag_range`.
It has been break-confirmed: dropping the upper bound from the predicate makes
exactly that test fail, with the recompile observed rather than assumed.

### The companion rule is re-implemented in five places, three of them two-sided

The `>= 0.127.0 implies companion` rule is not centralised. Changing the companion's
lifecycle means changing all of these together:

| Surface | Gate | Two-sided? |
|---|---|---|
| `src/app/fleet_update_cmd.rs:50` | `MIN_PAIRED_BINARY_TARGET` | yes |
| `install.sh:179-189` | `REQUIRE_PROVIDER`, else `rm -f` the provider | yes |
| `scripts/release_macos_local.py:465` | `_provider_expected_for_tag` | yes |
| `hooks/check-cli.sh:94` | `version_gte "$INSTALLED" "0.127.0"` | no |
| `scripts/package_release.py:649` | unconditional | n/a |

"Two-sided" means the low side does not merely skip the check, it asserts the
**opposite**: `companion_required = 0` makes `fleet update` verify the companion
is ABSENT (`command.rs:359-360`, `auth_support.rs:454`, `auth_cmd.rs:298`), and
`release_macos_local.py:508` raises *"rollback left a newer provider binary
installed"*.

The consequence is that fixing only the Rust gate is worse than useless: the
installer writes the companion and `fleet update` then asserts it must not
exist, failing on every host. Arming `FIRST_TAG_WITHOUT_COMPANION` therefore has
to land in one commit with the changes that stop building, packaging, and
installing the companion.

Within the Rust side there is exactly one producer: all six non-test consumers,
including the journal's `0/1` field and the recovery/republish path, funnel
through `tag_requires_companion` (`fleet_update_cmd.rs:684`, `command.rs:53/73/93`,
`evidence.rs:1864`), so a half-fix stranding a resumed update is not possible
there.

### A contention test that flakes only on a loaded runner: suspect the helper's exit code

When a cross-process contention test fails intermittently on a slow host and the
failure names the *verdict* (`observation_in_progress` vs `admit`), check the
subprocess helper's timeout path before reading anything into the admission
logic. If the helper releases its lock on a deadline and exits with the same code
as a commanded release, the parent cannot detect that its contention assertion
was measured against an already-unlocked state, and the reported failure points
away from the cause. Reproducing it needs the host to be slow, not the code to be
wrong, so a green local rerun is not evidence. The worked example and the
two-direction control are in the `shipyard` skill under "A subprocess helper's
exit code must distinguish \"obeyed\" from \"gave up\"".

---

## The submission preflight now answers "can this PR land", not just "did validation pass"

`shipyard status` reporting `running: 0 / pending: 0` and `mac: local
reachable=true`, with `ship-state list` showing the correct SHA and one attempt,
is fully compatible with **every pull request in the repository being
unmergeable**. On 2026-09-13 that state held in `Generous-Corp/pulp` for about
six hours: a routing variable named a runner label no runner carried, so every
`build.yml` run queued forever at its first job and the required context never
appeared at all — not red, not pending, simply absent from `statusCheckRollup`.

`ship` and `pr` now refuse that submission up front with **exit 7**
(`EXIT_LANE_UNSERVED`). Four API calls cold, zero warm (a 300 s fact cache).

```sh
shipyard landability --repo OWNER/REPO --base main   # the on-demand surface
```

### Before bulk backlog work: `shipyard landing`

`landability` says whether a gate can be scheduled. It does not say how work
**merges** here, and that is the question to settle before touching a backlog.

```sh
shipyard landing --repo OWNER/REPO --base main   # read-only; nothing merges
shipyard --json landing                          # exit 9 when a headline field is UNKNOWN
```

It reports the merge queue (read from **rulesets**, which is the only REST
surface that carries one — `branches/{b}/protection` has no merge-queue field
and its silence is not evidence of absence), strict up-to-date protection, the
exact enqueue command including the merge method the queue itself declares,
where each required check last actually executed (from a completed job's
`runner_name`, not from `runs-on:`), and the open backlog counted by
`mergeStateStatus`.

**Queue present + strict ON means the action is ENQUEUE.** Merging one pull
request at a time is a treadmill: each landing puts every other open pull
request `behind` and forces an individual full-gate revalidation. Hand-rebasing
a backlog in that state is wasted work. The backlog counts separate the two
blockers that call for opposite responses — `dirty` needs conflict resolution
and no queue capacity moves it, while `behind` and `blocked` are exactly what
the queue absorbs.

An unreadable surface reports `UNKNOWN`, never `absent`. Treat an `UNKNOWN`
queue as "determine this before doing bulk work", not as "there is no queue".

**Is the base red? Read `BASE HEALTH` in `shipyard landing`.** Its first line
judges the base tip directly: the `merge_group` run(s) whose `head_sha` is the
tip, and the conclusion of each *required* job there (never the run's
conclusion, which an advisory Linux failure turns red). `HEALTHY`, `RED` (the
failing required job and, when parseable, its tests), `PENDING`, or `UNPROVEN`
(no merge-group run built the tip: a direct push), each with the tip SHA.

### Diagnosing a red check: `shipyard diagnose`

Before reading a job log, run `shipyard diagnose <PR>` (or `--run <ID>`). It
reads about four GitHub calls and prints, per failing required check, the
failing step and tests, at most five evidence groups (the root-cause line is
in the first group in every replayed case), the runner, and a class:

- `infra` (`no_runner` only on GitHub's own "not acquired by Runner" record,
  `needs_starved`, `lost_runner`, `non_content_step`, `fetch_timeout` (a
  dependency or provenance fetch step that ran out of time, no test named),
  `infra_marker`);
- `interrupted` (`superseded`, `timeout`, `unknown`): a cancel is never `real`
  and never `infra` without that record;
- `stale_base` (a configured marker such as Vellum's "not current protected
  main");
- `flake_candidate`: every failing test also failed on another PR in the last
  day (pr-watch shared flags). A hint only; it never exonerates;
- `real`: everything else.

The document never exceeds `--max-bytes` (16 KB). The step window removes
checkout noise such as fetch output. `--annotate post` puts each failing test's
evidence on its file and line in a neutral check run; it is off by default.

**A red base overrides "wait for the queue".** `shipyard landing` also reads
the repository's own `base-poison-signal/v1` annotation (Pulp publishes it from
`main-health-detector.yml`). When it says `poisoned` and names a fix pull
request, the ACTION block leads with `MAIN RED: <test>, FIX PR #n, JUMP IT`
and the exact dequeue + `enqueuePullRequest(jump: true)` commands: every batch
re-formed on a red base inherits the failure, so ejected pull requests are
innocent and should be re-armed, not re-pushed. `shipyard base-health` prints
the same thing alone. Advice needs a fresh signal (under 2 h) and a named fix;
`suspected` is never advice. `base_health.auto_jump` (`off` by default) turns
`shipyard base-health --act` into a recorder (`dry-run`) or an actor (`on`);
switching it to `on` is an owner decision, taken only after dry-run records
show it picks the right pull request. An `on` jump refuses a head without a
trusted reviewer's approval naming it exactly (`HeadGate::Approved`; "not
required" is not enough), and when the jump enqueue fails after the dequeue it
puts the same head back at the end of the queue rather than leave the fix
unqueued.

**A base can be poisoned only in its merge groups.** A context that runs only
on `merge_group`, or one that starts failing on a date, never shows on main, so
the main detector says "no signal" while every batch ejects. The steward reads
the newest merge groups each pass (`[base_health] merge_group_hold`, default
`dry-run` on a merge-queue base): a required context that failed in two or
more consecutive groups carrying different pull requests, none common to all
of them, is poisoned, and `runner steward --json` reports it under
`repos[].base_poison` with the context and its first error line. With
`merge_group_hold = "on"` the steward then enqueues only a named fix (label
`shipyard:unblock`, `main-red-fix` or `fixes-main`, a title or description naming the context next to a fix
word, or the detector's `candidate_fix_pr`) and reports every other approved
green head `held_base_poisoned:<context>`; it puts the fix's review first
(machine-global `base_health.fix_review_priority_file` and
`base_health.fix_review_kick`, once per head) and moves its waiting CI to the
front, excusing only its red approval context. The approval is still required
to enqueue it, with `jump: true` when `auto_jump = "on"` (a refused jump falls
back to a plain enqueue). The hold lifts as soon as a merge group passes the
context; an unreadable merge-group history never holds anything. With
`merge_group_pause = "on"` as well (default `dry-run`, report only) the
steward **pauses** the queue: every entry it admitted that is not a candidate
fix is dequeued (`paused_base_poisoned:<head>`), and once a merge group passes
the context those entries are admitted first, in their old queue order, with
no human step. When no fix is named it opens one tracking issue per poisoned
context and lists it first in the priority file. `repos[].base_poison.shadow`
reports each rule's would-fire episodes and its promotion gate. Undo with
`merge_group_pause = "dry-run"`, or the hold `off` to restore at once. `shipyard
queue prioritize --pr <fix>` applies the same excuse, so a named fix is no
longer refused as doomed while only its review-verdict is red.

**When reporting a PR's state, quote the VERDICT line.** `shipyard landing
--pr <n>` opens with one line, e.g. `VERDICT #8933 head fc399ea6: RED — macos
failed cmake-forge-catalog-install (REPEAT on 2 heads: cc6302b9, fc399ea6);
other required: 4 green; queue: ejected failed_checks at T, same head`. Quote
it rather than paraphrasing check states. **Never call a red required check a
flake, infrastructure, or "not a code failure" while `REPEAT` is shown**: the
same test already failed on another head or merge group of the same PR. Only
`also failing on #a,#b — likely main/shared` supports a not-this-PR reading,
and even then the PR cannot land until it is green. `PENDING` is not "in
progress, probably fine", `UNKNOWN` is not green, and a `RED — merge group run
N ... failed` with a green head means the full suite failed where the head ran
a fast tier. Details: `docs/landing-model.md`.

**Before arming or enqueuing ONE pull request: `shipyard landing --pr <n>`.**
REST `pulls/<n>.auto_merge` is `null` for every queued PR — GitHub consumes
auto-merge on enqueue — so never read that `null` as "unarmed". The command
classifies the PR as `queued`, `armed_not_queued`, `ejected` (with whether a
new head has been pushed since, and how many times an unchanged head was
re-added), `never_armed`, `merged` or `closed`, citing the GraphQL field each
fact came from. Land through `shipyard ship --pr <n>`, not `gh pr merge
--auto`: the `ghapp` queue-arm guard refuses a hand-arm of a queued, armed,
or same-head-ejected PR. When it refuses, do what the refusal says (push a fix,
or confirm a manual dequeue with whoever made it); do not look for a way around
it. Operator overrides are documented for humans in `docs/ghapp-guards.md`.

**Do not refresh a PR the merge queue will validate anyway.** A `BEHIND` PR on a
merge-queue base does not need `update-branch` or a merged-in `origin/main`: the
queue builds the merge result itself, and the refresh push cancels the required
gate running on the old head. Refresh only to resolve a real conflict
(`mergeable: CONFLICTING`), to clear a failing required check, or to give a new
head to a PR the queue removed at its current head (the queue-arm guard refuses
that same head; the branch-refresh guard allows exactly this refresh). A repository
can enforce this with `[merge] refresh_branch = "only-if-conflicting"`, which
makes the `ghapp` branch-refresh guard refuse pointless `update-branch` calls
(default `"always"` changes nothing).

**A green head is not necessarily a fully tested head.** `shipyard landing
--pr <n>` and `shipyard wait pr <n> --state green` print a `VALIDATION` block
read from the `shipyard-test-tier` annotation on the head's required check
runs: "GREEN on the fast tier, NOT full validation" (the full suite runs in
the merge group), "GREEN and fully tested", or "test tier unknown" when no
required check published one. Never read `unknown` as `full`. For a queued or
merged PR the same block reports the merge group's `shipyard-receipt-decision`
annotations ("reused receipt from run N: X selected / Y passed" versus
"validated in full: receipt refused because ..."), which answers "did this
merge actually run tests?" in one command. `queue-observe` shows the same
decisions per queue entry. Contract and emission recipe:
[`docs/validation-signals.md`](../../docs/validation-signals.md).

### Reading the verdict

| verdict | meaning | what to do |
|---|---|---|
| `Served` | an online runner in some scope advertises every label | proceed |
| `Idle` | nothing registered, but a fresh host attestation supervises the lane (a JIT pool between jobs) | proceed |
| `Starved` | an online, not-busy runner **does** carry the labels and work queues anyway | runner-group access, ephemeral consumption, or a `workflows` permission — **not** a runner restore |
| `Unserved` | no runner in either scope, and no fresh attestation declares the lane | restore the runner, or unset the routing variable so the job falls back to the workflow's own literal |
| `Unknown` | the census, the variables, the protection read or the expression could not be understood | warns, never blocks; fix the instrument before believing any verdict from that run |

Only `Unserved` blocks. Everything else is a statement about the *instrument* or
about a problem with a different owner, and an instrument that cannot see must
not be able to stop the fleet — nor fold its own blindness into a pass.

### Non-obvious things it had to get right

- **The `needs` closure is the check, not the producing job.** A required
  context is produced by one job but gated by its whole transitive `needs`
  closure. In the incident the context's own job routed through a healthy
  variable and the two preamble jobs it needed routed through the broken one, so
  a producer-only check returns a clean answer mid-outage. Six lanes gate one
  context there.
- **Both runner scopes, always.** `repos/{owner}/{repo}/actions/runners` omits
  org-registered runners entirely and returns the same empty list whether a lane
  is org-served or dead. A partial census is treated as *unreadable*, never as
  empty.
- **An empty census cannot decide a JIT lane.** Refusing on "zero runners carry
  these labels" would refuse on every ship and be switched off within a week.
  `assess_lane_service` requires aged demand for `Unserved`; at preflight there
  is no demand, so the host attestation supplies the missing input.
- **An unread routing variable is not an unset one.** When the variables call
  fails, every `fromJSON(vars.X || '"ubuntu-latest"')` job looks unset, falls
  back to the hosted literal, and reports `Served`. Observed live on a host
  whose App token was returning 404: five confident `served` verdicts for lanes
  that were never measured. An unread variable is `Unknown`; an unset one still
  resolves to the workflow's literal, because that is genuinely what GitHub
  will use.
- **Detection never dispatches.** The consuming repository's contract row
  `[default] #4` — a runnerless required lane is HELD, never a retry storm. On
  2026-09-13 four blind re-dispatches helped nothing and created a second wedge
  by filling the concurrency group.

### The command checks itself on every run

Two synthetic lanes against the same census and attestation set: one nothing can
serve (must be `Unserved`, or `Unknown` where no host attests) and one GitHub
always serves (must be `Served`). If they stop discriminating, `landability`
exits non-zero rather than reporting a clean result it did not measure. That
fleet had five sensors dead for weeks to months and none reported its own death. Since the trigger work landed it also asserts a **trigger** pair on the host's
own checked-out workflows: a base name no `branches:` filter admits must come
back `base_excluded`, and the configured base must come back `triggered`.

---

## "Will the required context ever be REQUESTED?" — exit 8, and why it is not exit 7

Exit 7 above answers *can the required contexts be scheduled*. That presupposes
a run will be **requested**, and on 2026-09-14 one was not. `danielraffel/spectr`
#120 was opened against a feature base; its gate declares
`on.pull_request.branches: [main]`; GitHub evaluated that trigger exactly as
documented and created no run. The pull request sat `CLEAN` with an **empty**
check rollup for 2 h 48 m. Nothing was red, nothing was queued, nothing was
broken, and no instrument said so. It moved only when a human pushed an empty
commit.

One question, five links, and every link fails independently:

```text
(1) something REQUIRES C  ->  (2) a workflow W PRODUCES C under a PR-shaped event
-> (3) W's `on:` ADMITS this PR  ->  (4) W's jobs are SCHEDULABLE (exit 7)
-> (5) a run EXISTS on the head
```

Links 1-3 and 5 are **exit 8** (`EXIT_TRIGGER_UNREACHABLE`). Separate from 7
because the remedies are disjoint: a 7 is fixed on the fleet by an operator with
SSH access, an 8 is fixed on the pull request or the workflow file by its author,
immediately. `--allow-unserved-lane` therefore does **not** wave an 8 through;
the equally narrow escape is `--allow-unreachable-trigger <workflow>`, for the
one legitimate case — a stacked pull request the author intends to leave
unchecked until its parent lands.

Cost at `shipyard pr`: **zero additional API calls.** The protection read is the
one the lane gate already makes; workflows, base and diff are local. The
post-open path (`landability --pr N`) spends at most three more, the third only
when the first two cannot already answer.

### Reading the verdict

| verdict | meaning | waiting helps? |
|---|---|---|
| `triggered` | nothing in links 1-3 stops it; with `--pr N`, a real run exists on the head | **only** here, and then the lane verdict says whether it terminates |
| `not_required` | Shipyard requires it, branch protection does not — **auto-merge would merge with nothing run** | no, and it merges |
| `no_producer` | no configured workflow renders a job to this name; its trigger was NOT checked | no |
| `wrong_evidence` | the only runs on the head are `workflow_dispatch` / `push` | no |
| `retargeted` | base admitted now, `base_ref_changed` fired, no run since, and the workflow lacks `edited` | no |
| `paths_excluded` | every changed file is filtered out. **Two signs:** protected → the check stays *Pending forever* and blocks; unprotected → an intended skip | no |
| `base_excluded` | `branches:` / `branches-ignore:` does not admit this base | no |
| `event_excluded` | the workflow declares no event that can report on a pull request | no |
| `unknown` | the `on:` block was refused, or the diff could not be read | fix the instrument first |

Only one row is helped by waiting. That is the entire product: the 2 h 48 m was
spent on a state that was never going to change.

### Non-obvious things it had to get right

- **Never key on a run's `pull_requests[]`.** The one genuine `pull_request` run
  on #120 came back with `pull_requests: []`. A detector filtering on that array
  reports *no run* for a pull request whose run exists — the checked-in capture
  in `tests/fixtures/triggers/` is that exact response. Key on `head_sha` +
  `event`, nothing else.
- **A `workflow_dispatch` run is never evidence.** It checks out the branch tip,
  not `refs/pull/N/merge`, so under a strict policy it is the wrong proof even
  where GitHub accepts it — and Shipyard's own cloud backend *is* a dispatch
  source on some repositories, so its own runs must not be read as the gate. The
  remedy for absence is a **push** (`synchronize`); the remedy for a red run is a
  **rerun**. They are not interchangeable.
- **The tool prints the empty-commit command; it never runs it.** An empty commit
  is a dispatch by another name. Contract `[default] #4`.
- **Run evidence outranks every static clause.** A run that exists is a fact; a
  filter verdict is a prediction that one would be created. Classifying `--pr N`
  from a checkout on another branch gives the wrong diff entirely, so the runs
  are consulted first and the checkout mismatch is printed.
- **A run exists is not the same as a run was requested.** `ship-state`'s
  `runs=1` on #120 counted a Shipyard-internal attempt; the workflow-runs API,
  filtered to the head SHA and, as a control, to the branch across all events,
  returned exactly **one** run ever — created 2 h 48 m after the pull request
  opened.
- **`--base` that is not the configured base branch refuses before any side
  effect**, unless `--stacked-on <n>` names the open parent pull request whose
  head branch is `--base` (`--stacked` alone now refuses: no stacking by
  default). Either way the verdict is printed at open time, because the author
  needs to know that the gate fires only after a retarget **and** a push. With
  `--stacked-on <n>` the pull request is labelled `stacked:<n>` and its body
  says it cannot be reviewed yet. Integration bases (`[ship]
  integration_bases`, default `develop/*` and `release/*`) pass unstacked. The
  `stacked:<n>` label is a repair-lane marker only; the steward's carried-commit
  guard judges a labelled stack like any other open PR. The repair and operator
  passes verify the named parent and its head only when deciding whether to
  retarget, reporting mismatches as `STACK-LABEL-MISMATCH` and an unreadable
  parent as `STACK-PARENT-UNREADABLE`. The repair and operator passes
  list it as `STACK-BASE-MERGED parent:#<n>` the moment `<n>` merges (no stall
  wait) to retarget onto main, merge main, push once and comment
  `retargeted: ...`. A parent closed unmerged is `STACK-PARENT-CLOSED`: never
  retargeted.

The steward clears a stale `stacked:<n>` label: when PR `<n>` is merged or closed and the labelled PR targets the steward's base, the pass removes the label and reports `stacked_label_cleared=#<pr>`; an unreadable parent or child keeps it. A retargeted head whose required checks never ran reads `required_never_ran` with actor `repair`: the repair lane merges `origin/<base>` once and pushes so they run (the steward does not push; the base change already voided the approval).

### Where the `on:` reader refuses, and why the list is long on purpose

`workflow.rs` over-approximates: for a *scheduling* question a missed lane is
the dangerous error. `trigger.rs` has the **opposite** safety direction — a
mis-read filter that *admits* is a false pass, which is the failure this whole
thing exists to end. So it is **exact, or `Unknown`. Never a partial filter
list.** It refuses on **any GitHub expression** inside the `on:` block (its
value is not knowable statically), YAML anchors/aliases, tabs,
duplicate keys, multi-document files, unknown activity types, a pattern outside
GitHub's documented subset (`^`/`$` are the tell of a regex), `branches` **and**
`branches-ignore` together, a negated `-ignore` pattern, and a `paths` filter
against a diff over GitHub's 300-file evaluation limit.

Two traps worth stating because both cost time:

- **`?` is a quantifier on the PRECEDING character**, not a single-character
  wildcard. GitHub's own example is `config?.json` matching `config.json` and
  `confi.json`. Implementing it as a traditional glob would admit
  `config1.json`, which GitHub excludes.
- **A `---` is a document separator only at column 0.** Pulp's
  `release-cli.yml` carries a markdown horizontal rule inside a release-body
  block scalar; trimming before that test made the reader refuse the file
  outright. The **whole-directory control** — `parsed + refused` compared
  against a listing of `.github/workflows/`, printed on every run — is what made
  that visible instead of silent. It reads 77 / 77 on Pulp.

### Queue-digest inventory contract

The read-only `queue-digest` command consumes durable `queue-observe` snapshots;
it must validate captured freshness, repository/base/head identity, queue-to-PR
joins, ownership blockers, truncation, corruption, and duplicate rows before
rendering an inventory. An incomplete or stale snapshot is an explicit unknown,
never an empty backlog or all-clear. The command does not contact GitHub or
mutate queue state; merge and product decisions remain outside the digest.

The JSON form is versioned: consumers must inspect `digest_schema_version`
before decoding fields (the current value is `2`). Explicit PR blockers always
override an otherwise green or auto-merge classification. If an observer
directory entry cannot be enumerated, the digest fails closed as incomplete;
readers must never silently drop an enumeration error and report a clean queue.

Observer state schema `3` carries both the semantic `state_hash` and a
`snapshot_integrity_hash` that covers `captured_at`; both hashes and the nested
schema are checked before a state can contribute to an all-clear. The observer
also rejects missing or malformed GraphQL connection `nodes`/`pageInfo`, and
the digest rejects a PR URL whose repository path does not match its census.
Malformed top-level GraphQL errors, required policy values, or label/assignee
nodes are also fatal; they must not be filtered into an empty result.

### Steward check hydration

The merge steward implicitly manages fleet-authored pull requests before the explicit `shipyard:managed` handoff label is copied. Census observation must therefore hydrate required check identities for those exact heads, while ordinary human pull requests remain excluded from per-PR hydration. Keep this predicate shared with steward classification so green fleet work is not stranded as `waiting_required`.

Hydration is also lazy: drafts, queued rows and `DIRTY`/`CONFLICTING` rows are skipped because classification answers them before it weighs a required check, except rows carrying the managed label, whose handoff status lives in the hydrated checks. Candidates are read four at a time, and an unreadable candidate still fails the observation. The REST fallback for the open-PR list reads `mergeable_state` from `pulls/{n}` for non-draft, non-queued candidates, bound to the listed head; a row it cannot read stays `UNKNOWN` and is never armed. Before a mutation, the live single-PR revalidation reads the same fields as the census (including `author`), and exact-head approval is checked before that live read.

### Merge receipt import provenance

The metrics merge-receipt importer is telemetry only. It requires a
`shipyard-merge-receipt/v1` record with the exact validated head, required-check
list, and gate receipt hash; GitHub merged PR counts cannot authorize a safe
merge denominator or replace gate evidence. Wasted compute per safely merged change covers every
failed or cancelled job of the merged pull request, earlier pushes included;
duplicate receipts for one head count once, and an `unavailable` row has no
value. Merge-group runs carry no PR number and are not counted, and the
waste is not limited to the scorecard window.
# Repeated-work cost

`shipyard metrics repeated-work-cost` is read-only shadow accounting. Treat
`duration_ms` as measured superseded-job runtime from the authenticated queue
timing table within the requested `--since` window. It counts each distinct
superseded job once; uncertain, cancelled, and unmatched jobs remain coverage
gaps, and the result never authorizes a queue or merge decision.
The baseline window must be positive: `--since 0d` and `--since=-1d`
exit with invalid-input code 5. Timing joins require the case-sensitive `sy-`
prefix and no slash or backslash, even when an excluded ID has a timing row.
Excluded IDs remain observations with unknown duration, never zero runtime.


At the protected merge boundary, Shipyard may produce that receipt only after
GitHub confirms the exact validated head is merged and supplies a nonzero merge
commit and merge timestamp. Queue admission or auto-merge activation is not a
merge receipt; queue supervision must wait for the later merged observation.

### Durable reviewer claims

Reviewer dispatch is head-bound and lease-like. Shipyard records the exact PR
head, reviewer identity, deadline, and a monotonic claim epoch in durable
ship-state. A reviewer must publish only while its claim is current; after a
heartbeat timeout or explicit revocation, the standby lane receives a new epoch
and the old reviewer cannot make its late verdict count. Agents should use the
repository's configured handoff and native merge mechanism and must not wake or
wait on an interactive team-lead tab.

Acquire a claim with `shipyard reviewer-claim acquire --pr N --repo OWNER/REPO
--head SHA --reviewer NAME`. Acquire first reads the PR base branch's
`.shipyard/config.toml`: `[auto_merge] reviewer_claim_receipt` must be
`reviewer-claim` (the fixed receipt check name and the `--check-name` default)
and `reviewer_claim_app` must name the receipt App by slug or id. An absent or
partial policy, or one naming the shared GitHub Actions App (id 15368,
`github-actions`) or `shipyard-local`, refuses the claim before anything is
persisted. Acquire then persists the claim and publishes the
`shipyard-reviewer-claim/v1` check-run receipt; a created receipt that is not
from the configured App is marked failed and the claim is revoked. When the
protected base enables `[auto_merge] reviewer_claim_receipt` and
`reviewer_claim_app`, the managed `reviewer-claim-guard` calls
`shipyard reviewer-claim validate` immediately before a verdict write; expired,
revoked, replaced, legacy, or wrong-head state is refused. The arm guard
matches the receipt's repository case-insensitively and judges a verdict
comment at the later of its `created_at` and `updated_at`, so a verdict edited
after the claim deadline does not count. The claim fence is effectively per
host and per reviewer name: `validate` compares the local ship-state's epoch
with itself, the client guard keys on `SHIPYARD_AGENT_ID`, and a fresh
ship-state resets the epoch to 0, so two hosts (or two agents sharing a
reviewer name) do not fence each other. `shipyard reviewer-claim revoke` is
intentionally unavailable until authenticated App receipt invalidation is
exposed; claims expire or are superseded by exact-head adoption fencing in the
meantime.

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

# Local Rust gate placement

Shipyard's pre-push hook selects the repository-pinned Rust channel on the
current host. Any fleet host with that channel plus rustfmt and clippy may run
the local formatting and lint gates; m1 is a fallback, not a universal gate.
These checks are a push safeguard only. GitHub CI, branch protection, and the
configured Shipyard mutation machine remain the landing authority.

The hook is fail-closed by default: a missing gate input, a gate that cannot
measure, or a measured failure refuses the push. `SHIPYARD_ENFORCE_PREPUSH=0`
is an explicit diagnostic-only escape; sanctioned `shipyard pr` pushes do not
set it. Shipyard also captures the remote branch head before local preflight
and pushes with `--force-with-lease`, so a duplicate repair cannot overwrite a
newer writer.

## Authenticated wrapper repository provenance

When a Shipyard GitHub client targets a repository outside its checkout, its
explicit repository scope must be exported as `GH_REPO=OWNER/REPO` for the
`ghapp` wrapper. Native `gh api graphql` does not accept a `--repo` argument;
keep provenance in the client environment rather than appending wrapper-only
flags to native CLI invocations.


## Duplicate check recency

When a required context has several observations (reruns), the steward, queue observer, reconcile and landing verdict pick the newest by monotonic id (check-run id, i.e. the Actions job id, or status id), never by timestamp alone: a clock change such as the repeated DST hour can stamp an older attempt later. Ids decide only when both sides have one; otherwise the timestamp does (`cmp_id_then_time`).

### Steward check observation recovery

The steward retries a non-deadline current-head check-run or commit-status GET at most twice
(after 250 ms, then 500 ms) for GitHub HTTP 500, 502, 503, or 504 responses.
Persistent failures still refuse the repository observation. Authentication,
authorization, rate-limit, and malformed payload failures remain fail-closed;
these retries never repeat admission mutations. Deadline-bound reads keep their
existing shared deadline and retry budget.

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

## Release-readiness canary (`shipyard release-canary`)

A repo opts in with `[release.canary]` in `.shipyard/config.toml`; an absent
section is a no-op. The canary rehearses the NEXT version on a clean clone of
`main` every day, so rules that only apply to the real next version (a parity
waiver, a pretag expression, a test that hard-codes a version) fail the day they
break, not on release day.

```toml
[release.canary]
command = "python3 tools/rehearse_tag_pipeline.py --simulate --tag {next_tag}"
timeout_secs = 2400   # default 900, at most 2400
inconclusive_exit_codes = [2]  # exits that mean "could not decide": no issue change, hourly retry
read_token = "ghread"         # opt in: read-only GitHub token for the command (never a write token)
read_repos = ["Generous-Corp/pulp"]  # more repos the command may read
bump = "patch"        # or "minor"; default patch
tag_prefix = "v"      # default v
# enabled = false     # switch off without deleting the section
```

`{next_version}` is bare (`0.2.1`), `{next_tag}` has the prefix (`v0.2.1`); the
command also sees `SHIPYARD_CANARY_NEXT_VERSION`. The next version is the
highest stable `<prefix>X.Y.Z` tag plus the bump. The command runs in the clone
and the clone is deleted; nothing is tagged, pushed or edited. The config is
read from the fresh clone of `main`, not from the steward's local config clone.
The clone has no remote, git's ssh and credential helpers are off, and tokens,
keys, `GH_*`, `GITHUB_*`, `SHIPYARD_*` and `SSH_*` variables are stripped from
the command's environment (a guard, not a sandbox). With `read_token = "ghread"` the command alone gets
tokens minted by `ghread` (the read-only admission-reader App; GET calls only):
`GH_TOKEN` for the repo under test, `SHIPYARD_CANARY_READ_TOKEN_<OWNER>_<NAME>`
for each `read_repos` entry (e.g. for an https clone URL), and a `gh` on PATH
that is `ghread` and also allows `gh run download <id>` (flags -R, -n, -D, -p only; run by the real gh with the named repo's read token, refused if that repo has none). Every other `gh run` subcommand is refused. Tokens are redacted from the issue tail. An exit code listed
in `inconclusive_exit_codes` is not a failure: the issue is left as it is and
the run retries on the hourly error backoff.

`shipyard release-canary run [--repo o/r] [--base main] [--daily] [--apply]`:
on failure or timeout it opens or edits ONE issue per repo, titled
`release canary: vX.Y.Z would fail`, found by a body marker, quoting the output
tail; on a later pass it comments and closes it. Without `--apply` it only
reports. Exit 0 pass/skip, 1 canary failed, 2 infrastructure error (clone,
tags, an unreadable issue list: never opens an issue). `--daily` stamps the UTC
day per repo (errors retry hourly). The steward tick runs it detached for every
fleet repo with `--daily --apply`; `SHIPYARD_RELEASE_CANARY=off` disables that.

## SHA-256 repositories

GitHub can create a repository with SHA-256 object IDs (REST create-repository `hash_algorithm: sha256`), and an existing repository can't be converted. Shipyard accepts a full commit ID of 40 hex characters (SHA-1) or 64 (SHA-256), lowercase in what it writes, everywhere it reads one: verdict and `reviewed:` lines, exact-head approval, ship state, receipts and wait targets. A 41–63 character string is never a full ID. Uppercase input is lowered where the old SHA-1 path lowered it.

## Skill-sync gotcha

Changes to CI-coordinated Rust steward paths must carry this note or a reviewed skill-sync exception so the version-and-skill gate records the operational impact.

### Design A governance onboarding

`shipyard governance onboard --repo OWNER/NAME` is a read-only plan.
`--apply` is not implemented yet and refuses before any read; nothing is
executed or written. The plan renders the two review-verdict workflows (the
poster pinned to the running release's 40-hex Shipyard commit) and edits only
the named `.shipyard/config.toml` keys, keeping every other key. Any failed
GitHub read stops it with exit 9. Use `--gh-binary ghapp` for the reads, and
`--reviewer-signer`/`--stamp-session` when the base lists none.

## `review-verdict` also runs on `merge_group`

The workflow has a `merge_group` trigger, so a HOLD posted after admission
fails the queue entry. GitHub's `merge_group` payload lists no pull requests, so
the poster reads the base's merge queue, finds the entry whose commit is the
group's `head_sha`, and judges every entry at or ahead of it at its own head.
The queue ref must name that entry's pull request and the payload's base. No
match, a mismatch or an unreadable queue is retried three times over about 30
seconds, then fails closed. A merge-group event has no pull request number, so
the concurrency group falls back to `github.event.merge_group.head_sha`.
`shipyard governance onboard` renders the
same trigger and group; keep the three (workflow, template, docs) in step.

## PR size gate in CI and pre-push

The `Test` job runs `shipyard pr-size --base main` on pull requests only, with `fetch-depth: 0` so the three-dot diff has a merge base. The pre-push hook runs the same check when `SHIPYARD_PREPUSH_BASE` is an `origin/<branch>` ref (the default), and only warns when `shipyard` is not on PATH. A stacked child is measured against main by default; set `SHIPYARD_PREPUSH_BASE` to the parent branch to measure its own slice.

The same job then runs `scripts/verify-generated-changelog.sh` on pull requests. It is the proof step a `[review] generated_paths` entry for `CHANGELOG.md` names: when the pull request changes `CHANGELOG.md` it fetches the tags and fails unless `shipyard changelog check --json` exits 0 and reports `drift: false`. The check also reads the repository's GitHub release list so only published releases are linked (the newest version may lack its link, because the file is generated while that release is still a draft), so the step receives `GH_TOKEN` from the job's `github.token`; an unreadable release list fails the step instead of passing it. A pull request that leaves `CHANGELOG.md` alone passes it untouched.

## The macOS build leg of the release is a health check, not a gate

`release.yml`'s `build` matrix has a `macos-arm64` leg that only proves the unsigned binary builds; it uploads nothing. `sign-and-upload-macos` builds, signs, notarizes and verifies the shipped DMG itself. That one leg is `continue-on-error` and capped at 60 minutes, so a lost self-hosted runner ("The self-hosted runner lost communication with the server", no steps, 10 minutes after assignment) no longer fails `build` and withholds the Linux and Windows assets (v0.516.0). Every other leg, `live-smoke` and the `release` gate still fail closed. Do not widen the exemption to another leg, and read a red macOS leg as a runner-health signal, not a code failure.

## PR macOS jobs yield to a waiting Release (`release-priority`)

Release's macOS jobs and CI's `Test macOS ARM64` both request the self-hosted
`local-mac` runners. GitHub gives a freed runner to any queued job whose labels
match; it is not first in, first out, so a stream of PR jobs can starve a
release (v0.517.0: build queued 03:10 to 04:48Z, sign-and-upload queued after
that). A wait step inside the PR job cannot fix this, because the job already
holds the Mac when its first step runs. A shared `concurrency` group cannot
either: it keeps one running and one pending job per group and cancels the
older pending one, so it would drop queued PR jobs and could drop a pending
Release job.

How it is wired in `ci.yml`:

- `ci_matrix.py` splits the CI matrix by event and label. Rows of a pull
  request, or of the push that merges the version pull request, whose selector
  carries `self-hosted` go to `release_pool_matrix_json`; every other row
  (hosted rows, other pushes, manual runs, merge groups) goes to
  `other_matrix_json`.
- `test` runs `other_matrix_json` and needs only `resolve-runners`, so those
  rows never wait. `test-release-pool` runs `release_pool_matrix_json`. Both are
  named `Test <matrix name>` (the matrix row's `name`) and run the same steps (the shared
  `.github/actions/ci-test` action), so the required `Test macOS ARM64` check
  name is unchanged. The matrices are disjoint, so one job reports each name.
- `release-priority` runs on `ubuntu-latest`, only when a pool row exists, and
  `test-release-pool` needs it. The job is `continue-on-error` and the pool job
  runs on `!cancelled()`, so a checkout failure, a timeout or a script error
  never skips or fails the Mac test.
- `scripts/release_priority_gate.py` holds only for demand it can see: a job in
  the latest attempt of a queued or running Release run that is still `queued`
  and asks for labels overlapping a pool row. A Release in a hosted-only stage
  holds nothing. A job queued more than 3 hours (its `started_at`, else
  `created_at`) is treated as abandoned. One monotonic 20-minute deadline covers
  every API read and sleep; no request starts after it, and each request's
  timeout is capped by what is left. Any error fails open.
- The push that merges the version pull request (`HEAD_COMMIT_MESSAGE` names
  `release/version-at-land`) also waits, because its CI run starts seconds before
  its Release run exists. `RELEASE_SHA` makes the gate wait for the Release run
  of that commit until its Mac job starts or the run ends, at most 10 minutes.
  Then the Mac test runs anyway.

PR jobs already queued when the release starts still compete with it until they
drain. A runner label only Release uses would remove that last race; that is a
runner change and is the owner's call.
