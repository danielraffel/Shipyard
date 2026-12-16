# The `review-verdict` status

`queue-arm-guard` refuses an unreviewed or held head, but only for landings
sent through `ghapp`. Two kinds of landing never pass through it:

- GitHub-native auto-merge armed before a HOLD: GitHub merges by itself once
  the checks are green, and no one sends a merge request the guard could see.
- A workflow that merges with its own token (Vellum's merge-on-green steward).

The `review-verdict` commit status closes both once a repository makes it a
required check: GitHub then cannot merge a head whose status is not
`success`, whoever asked.

## What it decides

`scripts/review_verdict_status.py` calls the guard's own
`review_gate` with the live head bound, so the status and the guard cannot
disagree:

- a trusted HOLD naming the head always wins, before or after any APPROVE of
  the same head (a held head needs a new push); otherwise the newest trusted
  verdict naming the head decides;
- `success` only for an APPROVE naming the head (a comment ending
  `verdict: APPROVE head:<sha>` or `reviewed: <sha>`, or an `APPROVED`
  review on it), or one the guard's merge-only carry takes to it;
- `pending`, not `failure`, while the head only awaits its reviewer: no
  counted verdict names it, or only approvals that do not count do. The
  description says `awaiting reviewer verdict for head <sha>`, or names why an
  approval was excluded (`awaiting reviewer verdict; 1 approval excluded:
  unlisted_stamp_session`; codes include `unattributed`, `uncounted_signer`,
  `not_exact_head`). Branch protection treats `pending` as unsatisfied exactly
  like `failure`, so nothing merges without an approval; `failure` is kept for a
  counted HOLD, an unreadable review, or a review-items run that failed or
  cannot be read (see Review items). The job (the required check run) still
  fails while awaiting, so that check cannot read as satisfied; it carries a
  notice saying there is nothing for the author to do;
- whose verdict counts is the guard's rule: the base's `reviewer_identities`,
  else an approval only from the fleet App or a human the base lists in
  `[auto_merge] human_reviewers` (a HOLD from any OWNER, MEMBER or
  COLLABORATOR still counts), never a distinguishable author;
- a repository whose base sets `arm_requires_head_approval = false` gets
  `success` with the reason.

The rebase carry is on here, whatever any host's switch says: the status is
the repository-side rule. An approval of an earlier head carries across a
rebase only when the diff keeps its `git patch-id --stable`, the files and
their statuses are the same, the base touched none of them and each keeps its
approved blob and mode, and no required check on the new head was skipped,
neutral or reused a receipt. `shipyard review-verdict --pr N --json` gives the
same answer from the command line (Rust, `crate::review_verdict`), except
for review items, which only this status and the queue-arm guard read (see
Review items).

Signers come only from the base: the status reads no host's
`reviewer-signers.json`. An App APPROVE counts only with a `reviewer: <name>`
line naming one of the base's `[auto_merge] reviewer_signers`, and in a
repository that requires review by default with no list on its base, no App
APPROVE counts at all ("no signer list is configured on the base branch").
Every repository that relies on the status, or on `shipyard review-verdict`,
must set the list on its base branch first.

Repositories that commission more than one provider can bind each signer name
to stamped host and agent identities with
`[auto_merge.reviewer_signer_identities]`, for example
`codex-review = ["Daniels-Mac-Studio-m3 agent:codex-reviewer"]`. The status
refuses a missing or mismatched host/agent stamp; existing signer and reviewer
login settings remain unchanged until this map is configured.

A `reviewer:` line and an `agent:` id are text any lane can write; a reviewer
run's session id is minted for that run. So a base can list the sessions that
may approve, as globs on the stamp's `<session>`:
`[auto_merge] reviewer_stamp_sessions = ["fleet-pass-reviewer-*"]`. With the
list set, an App APPROVE counts only when its stamped session matches one
(`unlisted_stamp_session`); a HOLD from any session still counts. pulp#11407:
the authoring session approved its own head, signed `reviewer: pulp-review`
under its own session stamp, and the status went green; with this list only
the scheduled reviewer run's APPROVE
(`fleet-pass-reviewer-Daniels-Mac-Studio-m3-20261102T033922Z-92868`) counts.
Without the list the rule is off. The steward's own gate reads the same key.

An App APPROVE must also carry the `<!-- session: <host>/<session> -->` stamp
`ghapp` adds, and not an `unattributed` one ("it has no `ghapp` session
stamp"). Every fleet agent posts as the App, and a body posted around the
stamper (stdin, a raw API call, the web UI) names no session at all:
tartci#623's copied APPROVE, with its `unattributed` stamp removed, passed the
status before this rule. Reviewers post through a stamped path (`ghapp api
.../issues/N/comments -f body=...`). A host's own guard does not require the
stamp unless its `reviewer-signers.json` lists `sessions`.

A status belongs to a commit, but a decision belongs to a pull request, and
two open pull requests can share a head (one branch opened into two bases, a
fork pushing an approved commit). The status is `success` only when the guard
allows the head for every open pull request whose head it is
(`commits/{sha}/pulls`).

## Edited and deleted verdicts

A pull request's own workflow can edit or delete any comment in its
repository with `pull-requests: write`, and an edited comment keeps its
author. merge-queue-rehearsal#47 showed both on an App comment (PATCH 200,
DELETE 204; `issues: write` alone and a read-only token got 403). So:

- **An edited APPROVE counts for nothing.** A comment counts as an approval
  only while its REST `updated_at` equals its `created_at` (a reaction does
  not move it; an edit does, and times that cannot be compared count as
  edited), and, for the comment that decides a head, while its GraphQL
  `lastEditedAt` is null. REST times have one-second resolution, so an edit
  made in the second the comment was posted only shows in `lastEditedAt`; a
  `lastEditedAt` that cannot be read refuses the head. The status names the
  exclusion `edited`. The same rule holds in `queue-arm-guard`, `shipyard
  review-verdict`, the steward's gate (any author: the App, a listed human,
  a listed reviewer), `repair-check` (which refuses to judge an edited newest
  verdict) and the relay. A reviewer who changes their mind posts a new
  verdict.
- **An edited HOLD still holds,** since it can only refuse more.
- **A HOLD deleted or edited away still holds, from three records no pull
  request's code can rewrite.** None of them is complete; the durable fix
  takes verdicts from an App-posted status instead of comments.
  - The poster. An edit or a delete made with a `GITHUB_TOKEN` starts no
    workflow run (GitHub creates none for events that token causes), so the
    poster never sees that edit or delete. What it has is the HOLD's own
    `created` run: that event's payload carries the HOLD text even after the
    comment is gone, and a counted HOLD naming the live head posts `failure`
    (`a HOLD naming head <sha> was removed after it was posted (...); it still
    holds`), whether the head was approved or only pending. An edit or delete
    by anyone else does start a run, and its payload (the deleted body, or
    `changes.body.from`) is judged the same way. Later runs read the head's
    status history: a `review-verdict` `failure` starting `a HOLD naming head
    <sha>`, posted by `github-actions[bot]` or by the verdict App the default
    branch's config names (`[auto_merge] review_verdict_app = "<slug>[bot]"`),
    keeps the head held. No host setting names that App.
  - The steward's ledger. A head any steward pass finds held is written to
    the steward's own ledger (`held_heads`, kept 30 days), and the steward's
    gate refuses it from then on, and the native-arm backstop skips it,
    whatever the comments say. A HOLD deleted before any pass judged its head
    is not in it.
  - The host's hold record. `queue-arm-guard` and the steward's gate both
    refuse a head that the hold hook's `holds.jsonl` on their host names as
    held (it records each HOLD posted through `ghapp` there). A HOLD posted
    from another host is not in it; an unreadable file refuses.
  - A held head's approval never carries. Each record is checked for the head
    an approval is carried from as well as the live head, so deleting the
    HOLD and merging the base into the branch does not carry the held head's
    approval to the new head.

Residuals: the HOLD's `created` run can still be lost, either cancelled by a PR
job with `actions: write`, or displaced in the per-PR concurrency group (one
run runs and one waits; a newer waiting run cancels the older waiting one);
a dismissed HOLD review leaves no payload text, so only an earlier failure in
the status history or the steward ledger keeps it held; and until the App
posts, a PR workflow can post a `github-actions` failure that holds any head
in the repository until that head's pull request pushes again. Vellum does not
require `review-verdict` at all.

### What this interim hardening does not close

- **Comments are still the verdict authority.** Every rule above is a
  defence of comment text that any holder of the shared App, and a pull
  request's own token for edits and deletes, can touch. The fix is an
  App-posted status from the reviewer process that the steward reads, in a
  separate change.
- **A HOLD posted from another host and deleted within one steward tick.**
  It is in no host's `holds.jsonl` on the steward's host, no steward pass
  read the gate while it stood (the gate is read only on an admission
  attempt), and if its `created` poster run was cancelled or displaced it is
  in no status history either.
- **A missing steward ledger file loads as empty,** so every held head it
  recorded is forgotten (a file that does not parse is an error). Entries
  also expire after 30 days.
- **While the workflow's App leg posts, keep the Actions-bound rule
  alongside the App rule.** A job that fails because the App could not post
  a refusal does not remove the App's earlier `success`; until the App leg
  has a record of posting refusals, the Actions-bound rule is what keeps such
  a head unsatisfied. With the host poster (below) there is no Actions job
  left: the rebind *replaces* the Actions-bound rule, since a rule nothing
  posts for can never be met.

## The verdict App's stale status

When `REVIEW_VERDICT_APP_ID` is set and the state to post is not `success`
(a refusal), an App post that fails is retried once; if it still fails the
job exits non-zero with an `::error`, because the App's last status (perhaps
an earlier `success`) would otherwise stand on a refused head. A `success`
the App cannot post still fails open.

## Which branch's policy

The policy (`.shipyard/config.toml`) is read from the repository's default
branch, never the pull request's base. A pull request chooses its base, and
only the default branch is protected, so a branch could carry a config that
turns review off or names any reviewer. A pull request whose base is not the
default branch is refused outright (`failure`, "its base ... is not the
default branch"), whatever it carries, so a status judged there cannot be
carried to the default branch by a retarget. `pull_request_target: edited`
re-runs the job when a pull request is retargeted. `queue-arm-guard` reads the
policy from the default branch too; `shipyard review-verdict` refuses another
base the same way.

An approval also counts only for the base it was given against. A child
stacked on a parent's branch is approved for its diff against that parent;
retargeted to the default branch with the same head, that APPROVE would land
the parent's commits. The guard reads the pull request's base changes
(`BaseRefChangedEvent`, and `AutomaticBaseChangeSucceededEvent` for GitHub's
own retarget after a parent merges) and leaves out every APPROVE posted at or
before the latest one. GitHub's own retarget voids too: the parent's branch
may have moved backwards (a force-push, or a delete and recreate) after the
child was approved, and GitHub does not record the base tip the reviewer
diffed against. A sound exception would need that base oid, which the verdict
line could carry later. If that leaves the head unapproved the status is
`pending` (cause `approval_void`, "re-review against the new base"); a new
verdict posted after the change counts as usual. A timeline it cannot read in
full is `failure`, never "no change". So is a timeline whose current base is not the base the guard
checked: the pull request was retargeted while the guard read it. The Rust gate
(`src/head_approval/base_change.rs`) applies the same rule, so the steward
reports `approval_void:base_changed` when a voided APPROVE named the current
head (otherwise the normal awaiting-review token). Guard mode
(`approval_source = "guard"`) does not apply this rule: authorization there
comes from the fleet admission check, which binds the head only, so the
admission App must apply it.

## The verdict App leg

When `REVIEW_VERDICT_APP_ID` is set, the job posts the same status twice:
first with `REVIEW_VERDICT_APP_TOKEN` (a token for the dedicated verdict App),
then with the job's own token. For a `success` the App leg fails open: an
empty token (the mint step failed) or a refused post prints a `::warning`
and never changes the exit code. A refusal is retried and then fails the job
(see "The verdict App's stale status"). Before a ruleset binds the App this keeps a bad key or an
outage from turning every pull request red; after the bind, a missing App
status already leaves the rule unmet. The token is never printed.

Not wired in any workflow: `.github/workflows/review-verdict.yml` sets
only `GH_TOKEN`, so the job posts as GitHub Actions alone and the App leg is
inactive. A repository that wants the App to post without Actions uses the
host poster instead (next section). The planned workflow adds a token mint step with
`continue-on-error: true` and gives the poster step `REVIEW_VERDICT_APP_ID`
and `REVIEW_VERDICT_APP_TOKEN`; until then the script's App leg runs only
where those variables are set by hand. The App leg posts nothing, and exits
1, while the default branch's config names no `review_verdict_app`.

The steward maps a commit status to the App that posted it by its creator.
GitHub Actions maps always. The verdict App maps only when the steward host's
machine-global config names it:

```toml
[merge_steward.review_verdict_app]
id = 1234567                     # the App's id, as the ruleset binds it
bot_login = "fleet-verdict[bot]"
bot_user_id = 7654321            # the bot user's id
```

Login and user id must both match. A setting naming GitHub Actions or
malformed is refused, and `shipyard runner ...` stops instead of silently not
recognizing an App a ruleset may require. Before a ruleset is bound, check
which observation the steward selects: each pull request row in `shipyard
runner steward --repo <repo> --json` carries `required_checks`, one entry per
rule with `required_app_id`, `selected_source` (`check_run` or `status`),
`selected_app_id` and `selected_state`.

## The host poster

`scripts/review_verdict_poster.py --config <toml>` posts `review-verdict` from
a host as the dedicated verdict App, with no workflow. Each pass judges every
open pull request with `evaluate(Request)`, the call `run` makes, passing only
facts (the repository, the head, the pull request, its kept feed events), then:

- posts only where the verdict differs from the App's own newest status or
  check run on the head; a `review-verdict` from any other creator or App,
  a forged `success` included, is never taken as the App's;
- judges a head again when its head or `updated_at` changes, when the event
  feed shows a new HOLD comment on it, or after `rejudge_seconds` (900);
- posts `failure` ("cannot be judged") for a head it cannot judge, retries a
  refusal it cannot post once, and exits 1 so the next pass retries;
- never re-runs a workflow. Its tokens are repository-scoped and narrowed:
  one to the App's reads, one to `statuses`/`checks: write`.

It judges pull request heads only, never a `merge_group` commit, so a
repository whose merge queue requires `review-verdict` keeps the workflow.

`publish` is `status`, `check_run` (default) or `both`. An awaiting head's
check run is `in_progress`, never `neutral` or `skipped`, which satisfy a
required check. GitHub's ruleset docs say required checks "can be checks or
statuses" and that an app can be the expected source, but not that the
binding covers commit statuses; selecting the App also needs `statuses:
write` and a recent check run. A repository binding the App runs `both`.

**A deleted HOLD.** In place of the comment event payload, the poster reads
`repos/{repo}/events`: an `IssueCommentEvent` keeps a deleted comment's body.
Events mentioning a HOLD are kept 30 days and passed to `evaluate` as this
repository's comment events, so they are judged exactly as the workflow's own
event is. The feed omits `author_association`, so it is read as `NONE`: the
fleet App's HOLD counts, a human reviewer's is not recovered. A kept event
`evaluate` cannot read gives the pull request `failure` until it ages out.
GitHub documents feed latency of 30 seconds to 6 hours, so a HOLD deleted
before the feed or a pass sees it is missed; the steward ledger remains.

**The App identity** is the default branch's `[auto_merge] review_verdict_app`.
If it names another App, the poster posts nothing there and exits 1. If unset
(bootstrapping), it posts, but the App's HOLD failures whose comment is gone
do not count until the key lands.

**Refusals at start** (exit 2, nothing posted): `app_id` is GitHub Actions
(15368) or `shipyard-local` (3878000); the key is not a 0600 file owned by
the running user in a directory with no group or other access; `GET /app`
names another App or bot, or the App holds anything beyond metadata,
contents, pull requests, issues and actions read and checks and statuses
write; or any file under `scripts/`, Python, its standard library, `gh`,
`git`, `openssl` or the config, or a directory above one, is owned by another
user or is group- or world-writable.

The config is one `[review_verdict_poster]` table: `app_id`, `bot_login`,
`private_key`, `repos`, `publish`, `state_dir`, `gh` (absolute paths), and
optional `rejudge_seconds`. `--check` verifies the setup; `--dry-run` posts
nothing. A pass reads about ten times per judged head, on the App's budget.
Set `[merge_steward.review_verdict_app]` (above) before the ruleset rebind.

## The job is the check

The job is also the `review-verdict` check run, and it exits non-zero unless
the head is allowed, so a required `review-verdict` check cannot be green on a
refused, held or unapproved head. A read or post error fails the job too (it
never passes by default). The commit status is posted exactly as before.

Only the `pull_request_target` run leaves its check run on the pull request's
head; a comment's (`issue_comment`) or a review's (`workflow_run`) run leaves
its check run on the default branch's tip. Those runs
post the status and then re-run the head's newest `pull_request_target` run
(`actions: write`), so an APPROVE or a HOLD changes the head's check without a
new push. A re-run that cannot be requested fails the job.

Both listings the poster reads are paginated in full: every open pull request
sharing the head is judged, and the head's own run is found on any page. A
listing that is unreadable, malformed, or shorter than its `total_count`
fails the job instead of standing in for the whole one.

### Merge-queue entries

A merge-queue entry's check run sits on the queue's commit, which no review
names, and a `merge_group` payload lists no pull requests. The poster reads the
merge queue for the base branch (GraphQL `mergeQueue.entries`), finds the entry
whose commit is the group's `head_sha`, and judges every entry at or ahead of
it, each at its own head, because a queue commit includes everything ahead of
it. The queue ref (`gh-readonly-queue/<base>/pr-<number>-<parent>`, with or
without `refs/heads/`) must name the matched entry's pull request and the
payload's base branch, and its suffix, the commit the group is built on, must
start the payload's `base_sha`; the entry's head is read from the queue, not the
ref. A queue entry posts no status on the pull request's head: the job's own
check run gates the group, and a status there would outlive it. A HOLD posted after
admission fails the entry rather than letting it merge. No matching entry, a
mismatch or an unreadable queue is retried three times over about 30 seconds,
then fails the job; a read error is never a pass. A closed pull request, a head
other than the queued one, or a ref it cannot read also fails the job. It
re-runs no head check. A repository whose merge-queue `review-verdict` job only
echoes success does not get this: point that job at this script with
`statuses: write`.

## Trust

- `pull_request_target` and `issue_comment` use the default branch's definition;
- a review is different: `pull_request_review` runs the pull request's own
  copy of the workflow file, so a same-repository pull request could rewrite
  a job that holds `statuses: write`. Reviews therefore start
  `review-verdict-trigger.yml`, which does nothing and holds no permissions,
  and its completion starts the poster through `workflow_run`, which runs the
  default branch's definition with the head read from the API.

The poster checks out the default branch, never the pull request's code, and
reads every comment and review from the API, so an APPROVE from an account
the rule does not trust counts for nothing, whoever posts it.

**A `GITHUB_TOKEN` status is not proof of who posted it.** Every workflow in
the repository posts as `github-actions`, and anyone who can push a branch can
add a `pull_request` workflow that posts `review-verdict=success` with its own
token. Report-only, that only misleads a reader; as a required check it would
be forgeable. Stage 2 therefore posts from a dedicated GitHub App and requires
that App as the status's expected source in branch protection, so a
`github-actions` status of the same name does not satisfy it.

Pins: the job runs on `ubuntu-24.04`, uses `actions/checkout` and
`actions/setup-python` by commit SHA, and runs the rule on Python 3.12.12 (the
guard needs `tomllib`, 3.11 or later; an older interpreter would fail every
status closed). It calls only `gh api`, from the image's `gh`.

## Guard mode: authorization from the fleet admission check

A verdict comment is text posted through the shared fleet App, so anyone who
runs an agent can post one, signer line and session stamp included. A base
can instead take authorization from the fleet trust root's admission check
run, posted by an App no agent holds:

```toml
[auto_merge]
approval_source = "guard"            # "comments" (the default) is the fallback
guard_app_id = 1234567               # the admission App's numeric id
guard_admission_check = "fleet-guard/admission"   # the default
```

Then this status, `shipyard review-verdict`, the steward (enqueue, exact-head
merge, native arm, carrier) and the `ghapp` queue-arm guard all read the same
thing: the check runs named `guard_admission_check` on the exact head whose
`app.id` is `guard_app_id`. GitHub sets `app.id`; a run or status of that name
from any other App, including `github-actions` and `shipyard-local`, is
reported and ignored. The newest counting run decides:

| Newest counting run | Result |
|---|---|
| none, queued or in progress | `pending` (waiting for admission) |
| completed `success` whose `external_id` binds this head | `success` |
| completed `success` whose `external_id` is missing, not JSON, names another head, or lacks a full `policy_sha` or a `classification` | `pending`: counts as absent |
| completed with any other conclusion | `failure` |

`external_id` is JSON: `{"base_sha", "head_sha", "policy_sha",
"classification"}`. No comment or review is read for authorization in guard
mode, and no approval carries to a new head (merge-only, rebase, or rollup):
each head needs its own admission. The steward's merge-queue ejection cap
still applies: it is a loop-breaker, not an approval rule, so an admitted
head the queue removed twice is not enqueued again, and a later admission
run does not lift it (the trust root re-posts admission every tick); only a
new head does. `approval_source = "guard"` also turns
`arm_requires_head_approval` on, so leaving that key out cannot switch the
gate off. A guard source with no usable `guard_app_id`, an unknown
`approval_source`, or `guard_app_id = 15368` (GitHub Actions) refuses every
head instead of falling back to comments.

A host can refuse the comment fallback outright: a
`require-guard-admission` file in its guards directory
(`$SHIPYARD_GHAPP_GUARDS_DIR`, else `~/.config/shipyard/guards`) makes every
comment-mode base fail closed on that host, so a later base-config edit
cannot quietly put it back on comments. This file is the host's
machine-global downgrade guard; there is no `config.toml` key for it. Like
every file in that directory it is an accident guard: the agent user can
delete it. The boundary is the ruleset that requires the admission check
bound to the admission App's integration id.

The `check_run` trigger re-judges a head when its admission run completes,
so the status follows admission without a new push. Only runs named
`fleet-guard/admission` start the job; a base that renames the check also
edits that `if:`.

## Review items

A base's own guards can leave exceptions for the reviewer instead of the
author: a regenerated serialized hotspot, a header whose compile fan-out grew
past its ceiling. Each is a review item with a stable id, such as
`hotspot:docs/status/consumption-profiles.json` or
`fanout:core/audio/include/pulp/audio/buffer.hpp:+12`. With two keys on the
default branch's `.shipyard/config.toml`, this status, and the `ghapp`
queue-arm guard, require the reviewer to accept every item:

```toml
[auto_merge]
review_items_check = "review-items"                       # the items job's name
review_items_workflow = ".github/workflows/review-items.yml"
```

Both unset is off, and nothing below is read. Setting one without the other,
an empty name, or a workflow path outside `.github/workflows/` refuses every
head. So does setting them on a base that requires no review
(`arm_requires_head_approval = false`): only a counted exact-head APPROVE
accepts an item, so such a base could never judge one. Every other path that
can allow a head (an exact-head APPROVE, a merge-only or rebase carry, a
rollup, a guard-mode admission) goes through the items check, and only the
exact-head APPROVE comment accepts items. A host that opted out of review
before arm (`review-before-arm` opt-out file) reads nothing at all, items
included; the status pins review on, so it never takes that path.

**Where the items come from.** Only the newest `pull_request_target` run of
exactly `review_items_workflow` on the exact head counts. Its job named
`review_items_check`, taken from that run's own job listing, must have
completed `success`. Its job check run must carry exactly one annotation
titled `review-items`, whose message is one `review-item: <id>` line per item
and one `review-items-count: <n>` line:

```
review-item: hotspot:docs/status/consumption-profiles.json
review-item: fanout:core/audio/include/pulp/audio/buffer.hpp:+12
review-items-count: 2
```

A job prints it with one workflow command, newlines encoded as `%0A`:
`::notice title=review-items::review-item: hotspot:docs/x.json%0Areview-items-count: 1`.
An id is a lowercase kind, a colon, and up to 240 non-space characters.

**The producer's contract.** The reader takes the newest run of the file on
the head sha, from whichever pull request's event started it, and does not
bind that run to the pull request it judges. That is sound only when the
items job keeps three rules:

1. It analyses exactly `github.event.pull_request.head.sha`, never a branch
   or `refs/pull/N/head`. Otherwise another pull request can push the same
   sha, then a clean commit before the job fetches, and leave a newer run on
   that sha that lists no items.
2. The list depends only on that sha and the default branch. It never reads
   the event's base ref or sha, labels, title, body or number. Otherwise a
   second pull request on the same head, into a base its author chose, yields
   a newer run with a shorter list.
3. No step writes head-derived text to its log, stdout or stderr. The list is
   a log line, so a head-controlled line starting
   `::notice title=review-items::` is a second list (refused), and a
   `::stop-commands::` line or the per-job annotation cap could suppress the
   real one. Redirect the step that computes the items, for example
   `review_items.py items ... > "$RUNNER_TEMP/items.log" 2>&1`, and print only
   the list.

Why this chain and not a check run found by name:

- `pull_request_target` always runs the default branch's definition of the
  workflow (on github.com since GitHub's December 2025 change; before it, the
  pull request's base branch copy ran). A `pull_request` run runs the head's
  copy, which the pull request can rewrite to list no items.
- Every Actions check run has the app `github-actions`, so the app alone
  distinguishes nothing. A check run created through the API with a
  workflow's token can carry any name, output and details URL, and GitHub
  may file it in any Actions check suite on the head. Only the run's job
  listing says which check run is that run's job.
- An Actions job's own check run has no `output.title`, `summary` or `text`,
  so the list rides on an annotation. Annotations can only be added to a
  check run, never removed, so another workflow writing to it can add an
  item or a second list, both of which refuse, but cannot shorten the list.

| Items run on the head | Result |
|---|---|
| none from that file and event, or the newest is queued or in progress | `pending` (`awaiting the review items check for head <sha>`) |
| newest completed with any conclusion but `success` | `failure` |
| not exactly one job of that name, or the job did not succeed | `failure` |
| not exactly one `review-items` annotation, or a malformed one (a stray line, a duplicate id, no count or a wrong count) | `failure` |
| any listing unreadable or short of its `total_count` | `failure` |
| a well-formed list | judged against the verdict, below: `success` when every item is accepted, else `pending` naming the unaccepted ids |

**Accepting an item.** The exact-head APPROVE comment that allows the head
under every other rule here (signers, stamp sessions, never edited, newest
wins, no HOLD) must carry a machine-written trailer: one line per id, ending on
the line right before its last `reviewer:` line:

```
accept-review-item: hotspot:docs/status/consumption-profiles.json
accept-review-item: fanout:core/audio/include/pulp/audio/buffer.hpp:+12
reviewer: pulp-review
<!-- session: ... -->   (written by ghapp)
verdict: APPROVE head:<sha>
```

Only that trailer counts: the contiguous run of lines that are exactly
`accept-review-item: <id>` (column 0, one space, nothing else on the line)
directly above the `reviewer:` line. An accept line anywhere else in the body
counts for nothing, whatever Markdown surrounds it: in prose, a quote, a code
block, a list, after a blank line, or indented. So a reviewer quoting a pull
request's text can never accept an item by accident, and no Markdown is
parsed. The fleet's verdict sender writes the trailer from a structured field
of the reviewer's verdict, never from its prose. Extra accepts
are ignored. A missing one keeps the head `pending`, since only the reviewer
can fix it with a new verdict, and the description names what is unaccepted
(`awaiting reviewer acceptance of review items: <id>, ...`). Nothing else accepts an
item: an approval carried from an earlier head (merge-only or rebase), a
rollup, a guard-mode admission, an `APPROVED` review and a `reviewed: <sha>`
marker all accept none, so a head with items needs its own new verdict. A
head with no items needs no accept lines.

The items are read once per head and judged for every open pull request
whose head it is, against that pull request's own deciding APPROVE, on every
path that posts this status, including a backfill that runs the script once
per pull request. A status that is `success` therefore already includes the
items; no later step has to correct it.

**Re-judging.** The items run finishes after the head is pushed, so the
repository's `review-verdict.yml` lists the items workflow under
`workflow_run` (the job's `if:` lets that event through):

```yaml
  workflow_run:
    workflows: [Review verdict trigger, Review items]
    types: [completed]
```

`workflows:` takes the workflow's `name:`, not its file.

**Limits.** The items are computed when the items run ran (the head's push,
or a re-run), against the default branch at that moment. A base change after
that, such as a newly registered hotspot, is not seen until the items run is
re-run. `shipyard review-verdict` (Rust, `crate::review_verdict`) and the
steward's own gate do not read review items yet, so on such a base they can
report a head allowed that this status refuses. The status is the required
check and decides the landing. The fleet's reviewer dispatcher is
fleet-handbook's `scripts/pass-runner/must-review.py` on m3 (`shipyard
reviewer-dispatch observe` has no installed caller). It skips every head with
a counted exact-head APPROVE, so an APPROVE that forgets an accept line would
never go back to a reviewer, and the head would wait with no owner. A
reviewer brief is not a recovery path (docs/autonomy-contract.md, A3 and A12),
so this is a prerequisite: no base sets the keys until the `must-review.py`
change that lists such a head again is deployed on m3. It lists a head whose
newest `review-verdict` status is `pending` reading `awaiting reviewer
acceptance of review items` or `awaiting the review items check for head`, at
most twice per head, and keeps skipping it when the status cannot be read.

**Permissions.** The reader lists Actions runs and jobs and reads check-run
annotations, so the `review-verdict` job needs `actions: read` (or `write`)
and `checks: read`, and the fleet App the same scopes for the host
queue-arm guard. Without them every head on such a base fails closed.

**Rollout order.** A Shipyard script from before review items ignores the two
keys, so setting them first leaves the status unenforced with no error.

1. Land this change, and deploy the `must-review.py` prerequisite above on m3.
2. Bump the repository's pinned Shipyard commit in `review-verdict.yml`, and in
   the same change add `checks: read` and the items workflow's name under
   `workflow_run`.
3. Land the items workflow.
4. Set `review_items_check` and `review_items_workflow` on the default branch.
5. Run the status backfill once: a `success` posted before the keys were set
   stands until its head is judged again.

Only a `pull_request_target` run counts, so a head opened before the items
workflow existed has no run and stays `pending` until it is pushed or the
pull request is reopened. A manually dispatched run of the items job does
not count.

## Rollout

1. Report-only: the status posts but is not required. Compare it with the
   guard's decisions on real pull requests for two or three days.
2. Required, one repository at a time, starting with Vellum: posted by the
   dedicated App, with that App required as the source. A change to branch
   protection is reviewed before it is applied.

## Adding it to another repository

Shipyard runs `.github/workflows/review-verdict.yml` and
`review-verdict-trigger.yml` from its own default branch. Another repository
adds both, the poster running the script from a pinned Shipyard commit:

```yaml
# .github/workflows/review-verdict-trigger.yml
name: Review verdict trigger

on:
  pull_request_review:
    types: [submitted, edited, dismissed]

permissions: {}

jobs:
  trigger:
    runs-on: ubuntu-24.04
    timeout-minutes: 1
    steps:
      - name: Hand the review to Review verdict
        run: 'true'
```

{% raw %}
```yaml
# .github/workflows/review-verdict.yml
name: Review verdict

on:
  pull_request_target:
    types: [opened, reopened, synchronize, ready_for_review, edited]
  issue_comment:
    types: [created, edited, deleted]
  workflow_run:
    workflows: [Review verdict trigger]
    types: [completed]
  check_run:
    types: [completed]

permissions:
  contents: read
  pull-requests: read
  checks: read
  statuses: write
  actions: write

concurrency:
  group: review-verdict-${{ github.event.pull_request.number || github.event.issue.number || github.event.workflow_run.pull_requests[0].number || github.event.check_run.pull_requests[0].number || github.event.workflow_run.head_sha || github.event.check_run.head_sha || github.event.merge_group.head_sha }}
  cancel-in-progress: false

jobs:
  review-verdict:
    if: >-
      (github.event_name != 'issue_comment' || github.event.issue.pull_request)
      && (github.event_name != 'check_run' || github.event.check_run.name == 'fleet-guard/admission')
    runs-on: ubuntu-24.04
    timeout-minutes: 5
    steps:
      - name: Check out the pinned rule
        uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          repository: danielraffel/Shipyard
          ref: <40-hex Shipyard commit on main>
          persist-credentials: false
      - name: Set up Python
        id: python
        uses: actions/setup-python@ece7cb06caefa5fff74198d8649806c4678c61a1 # v6.3.0
        with:
          python-version: '3.12.12'
      - name: Post review-verdict
        env:
          GH_TOKEN: ${{ github.token }}
        run: '"${{ steps.python.outputs.python-path }}" scripts/review_verdict_status.py'
```
{% endraw %}

Bump the pinned commit when the rule changes, like any other pin.
