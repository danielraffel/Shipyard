# Draining pull requests automatically

If coding agents open more pull requests than you can shepherd by hand, this is
how to get them reviewed, tested, and merged without anyone babysitting the
queue. GitHub still decides what merges. Shipyard decides *when a pull request
is ready to be handed to GitHub*. TartCI supplies the machines the tests run on.

## The idea in one picture

```text
  agent opens a PR ──► CI runs on the exact head ──► reviewer posts APPROVE or HOLD
                         │                                  │
                         │ (TartCI VMs on your Macs,        │ HOLD: an agent fixes it,
                         │  or GitHub-hosted runners)        │ pushes, and it goes round again
                         ▼                                  ▼
              Shipyard steward, every few minutes: "approved at this exact head
              and green?"  ── yes ──► hands it to GitHub to merge
                                          │
                                          ├─ repo has a merge queue: enqueue it,
                                          │  GitHub tests and merges in batches
                                          └─ no merge queue: merge that exact head,
                                             GitHub still enforces the required checks
```

Nobody arms, enqueues, or merges by hand. Each step has one owner, and each
owner only acts on evidence about the exact commit in front of it.

## Who does what

- **GitHub** owns pull requests, required checks, the merge queue, and the
  merge itself. Nothing here works around it.
- **Shipyard's steward** (`shipyard runner steward --apply`) is the only
  thing that admits work. It reads every open pull request. For each one
  that has been handed to it (or was opened by the fleet App) and whose
  current head has an approving verdict and green required checks, it either
  adds it to the merge queue or merges that exact head. It checks the approval
  first, then re-reads the pull request live immediately before acting, and
  does nothing if anything is unclear.
- **TartCI** turns Apple Silicon Macs into GitHub Actions capacity. Each job
  gets a fresh macOS, Linux, or Windows VM that is thrown away afterwards, with
  build caches kept warm on the host and a budget so CI doesn't starve the
  machine. [Tart](https://github.com/openai/tart) provides the VMs; TartCI schedules them.
- **GitHub-hosted runners** cover whatever you'd rather not run yourself, or
  run when your Macs are busy. Shipyard doesn't care where a check ran, only
  that it passed on the exact head.
- **Agents** write code, open pull requests, and fix the ones that get held.
  A *reviewer* agent posts verdicts. A *repair* agent picks up holds. Neither
  one merges anything.

## What runs, and when

Four timed jobs on one machine. Nothing else has to be running.

| Job | How often | What it does |
|---|---|---|
| **Steward** (Shipyard CLI, no AI) | every 5 to 10 minutes | Admits approved, green exact heads (queue or exact-head merge). Writes one summary line per repository, with the oldest stuck pull requests and why. |
| **Reviewer pass** | every 15 minutes or so, and on demand | A script computes the must-review queue (see below) and starts a one-shot AI session, through a pooled router such as Subrouter that falls back to another provider when one runs out. It gives the session the written reviewer brief and that queue. The session posts APPROVE or HOLD on each queued pull request in order, then exits. |
| **Eligibility tick** (no AI) | every 2 minutes | Recomputes the must-review queue. When a pull request has just become reviewable, it starts a reviewer pass now. If a pass is already running, it queues exactly one follow-up, which re-checks the queue and is skipped when nothing is left. |
| **Repair pass** | every 15 minutes or so | The same pattern: fixes one held or failing pull request, pushes once, exits. |

**The reviewer never picks its own work.** Before each pass, a script lists
every open, non-draft, unlabelled pull request whose required checks are green
and which has no verdict naming its current head. That list is the must-review
queue. The pass works through it in order. Anything still without a verdict
afterwards is logged as missed and goes first next time. A pull request
therefore keeps coming back until a verdict names its exact head; a new push
resets that. The 2-minute tick cuts pickup to about 2 minutes from the moment
checks go green, and the 15-minute timer remains as the backstop.

**No agent session needs to stay open.** Shipyard and TartCI never start AI
sessions themselves; the timer script does. GitHub runs CI (on TartCI VMs or
hosted runners) and does the merge. If the machine is off, draining pauses and
picks up again when it returns; nothing unsafe merges in the meantime.

## How a pull request moves

1. An agent opens a pull request (`shipyard pr --no-arm`, or any normal way)
   and stops.
2. CI runs on the pull request's head: on TartCI VMs, GitHub-hosted runners,
   or both.
3. Once the required checks are green, a reviewer reads the change and posts
   a verdict naming the exact commit: APPROVE, or HOLD with what to fix.
4. On a HOLD, a repair agent fixes what was named, adds a test, merges the
   base branch in (never a rebase), and pushes once. A new head means a fresh
   review. A HOLD locks its exact head: once a counted reviewer holds it, no
   approval of that head counts, from anyone, before or after. Only a new push
   can be approved. (A second reviewer session once approved a held head and it
   merged; Shipyard now refuses that.)
5. On the next steward pass (every five minutes is plenty), the approved head
   is handed to GitHub. A merge queue tests it with up to four others and
   merges the batch. Without a queue, Shipyard merges that exact head, and
   GitHub refuses unless the required checks pass.

A HOLD is only as strong as nobody stacking on it, so the steward also refuses
a head that carries another open pull request's unapproved commits. Before it
enqueues or merges pull request P, it reads P's commits that are not on the
base (the compare API `base...head`) and, once per pass, the commits of every
other open pull request in the repository. If P carries any commit of a pull
request Q whose current head is not approved (a counted HOLD, or no counted
APPROVE), P is refused with `blocked_on=carries_unapproved_commits:#Q`, and
`blocked_detail` names the shared commits and why Q is not approved. Commits
already on the base never count, nor does a shared commit whose change the base tip
already has under other shas (a non-merge commit with the patch-id of a
single-parent tip commit, where both that commit's and the carried commit's own
changed entries still have an identical mode, type and blob on the pinned tip, or a merge whose every path differing
from its first parent has an identical mode, type and blob on the tip; proven
by the steward against the tip, all shared commits must qualify, any doubt or
read error, including a diff at GitHub's file cap, keeps the refusal), nor does
Q when it is P's own base-branch
pull request, is stacked on P (following its base branch through other open
pull requests' head branches reaches P's head branch), only inherits the
commit (a commit counts as Q's only if it is in Q's own diff against Q's own
base branch). Nothing else excuses Q: not head ancestry, a `stacked:<n>`
label, the opening order, `Supersedes #n`, the clean-replacement marker, or
which first-parent chain a shared commit sits on, since the commit graph
cannot say whether Q branched off P or P took Q's commits. So a Q that
targets the base and carries P's commits (a child opened against main, a
pull request that merged P's branch, or a rollup that merged P's head)
refuses P until Q's current head is approved, and so does a P carrying Q's.
A stacked child must target its parent's branch (`shipyard pr --stacked-on
<n>`): then it is stacked on P, and never blocks its parent, held or not. A
stack is proven, never read from names alone: every parent on the chain from
Q to P (P included) must be an open, non-draft, same-repository pull request
at its listed head, and each parent's head an ancestor of its child's head
(one compare per link). A reused or reset branch, a closed or draft parent,
a fork, or an unreadable compare leaves Q judged like any other pull
request. Every listed field the proof reads must be well formed (state
`OPEN`, `isCrossRepository` and `isDraft` booleans, non-empty branch names,
a 40-hex head); a malformed row never proves a stack, and an unknown
`isCrossRepository` counts as a fork. Only the stacks of pull requests that
share commits with P are walked, and each compare is made once per pass.
Named residual: a held Q retargeted onto P's branch is stacked on P and
clears; P's own exact-head approval, over a diff containing those commits, is
then the only control. The refusal names the move: retarget Q onto P's head
branch if Q builds on P, or close it. The stacked-on-P exclusion applies only
when P's head branch is in this repository, never for a fork's. Land or
approve Q first, or drop its commits from P; a branch built on another pull
request should target that pull request's branch. At most 250 commits are read
per pull request. A Q whose listing is larger (for example a stacked pull
request whose listing reaches back past its base) is not refused on that count:
the steward reads Q's own diff against Q's own base (`Q.base...Q.head`, paged),
and the cap applies to that. If Q's own diff is still over 250 commits, an
approved Q is ignored, and for an unapproved Q each of P's commits (at most 50)
is probed: it counts only if Q's head reaches it and Q's base does not. So an
over-cap Q that carries none of P's commits never blocks P. When P has more
than 50 commits to probe, the steward reads P's own commits not on the base
with their parents (`base...P.head`) and probes whether Q's head reaches each
root of that set (at most 50 roots). Every commit of P's set has its parents
in the set or on the base, so a Q head that reaches any of P's commits reaches
one of those roots; a Q head that reaches none of them shares no commit off the
base with P and does not block it. This is the same as "every merge base of P
and Q is on the base", without relying on the single merge base the compare API
reports, which a criss-cross history can have several of. Only when that
cannot be settled either (Q's head reaches a root of P's, P's graph is
incomplete or has more than 50 roots) does P fail closed
(`carried_commits_over_cap:#Q`); a failed read there fails closed as
`carried_commits_unreadable:#Q`. A P that is itself over the cap (for example a
mirror-history import of thousands of commits) cannot list its own commits, so
the check runs the other way: for every other open Q (the same exclusions
apply), the steward reads Q's own commits not on the base with their parents
(`base...Q.head`, narrowed to `Q.base...Q.head` for a Q on another branch) and
probes whether P's head reaches each root of that set (a commit none of whose
parents is in it). P carries some commit of Q's exactly when it reaches a root,
so a P that reaches none of an unapproved Q's roots is not held by Q, and one
that does is refused with `carries_unapproved_commits:#Q` naming the roots it
reaches. An unapproved Q whose own commits are over 250, with more than 50
roots, or past the 100 probes one over-cap P may make in a pass, refuses P as
`carried_commits_over_cap:#Q`. Each Q's roots are read once per pass and
reused across candidates. A paged compare whose total or merge base changes
between pages (the base moved mid-read) fails closed until the next pass.
There is no label or override that skips the check. An unreadable listing, compare, probe or
approval, or a Q pushed after the pass listed it, also fails closed
(`carried_commits_unreadable`;
the next pass re-reads it). The check applies only where the base
requires head approval. It guards every admission the steward makes: its own
enqueue (including a same-head retry or priority re-enqueue), the exact-head
merge on a base without a queue, and the `--arm-unqueued` backstop, which then
declines to arm (`skip: carried_commits`) and gives the row the same token. (On 2026-11-01 a branch
merged another branch that carried a held pull request's commits; its own
diff was approved and the held code reached main. On 2026-11-05 one
unapproved stacked pull request whose listing was over the cap refused every
approved pull request on main, though it carried none of their commits; the
own-diff read and the per-commit probe end that. On 2026-11-07 an approved
re-export carrying a 2,724-commit mirror-history import was refused only for
its own size; the reverse root probe ends that. On 2026-11-08 three ready
pull requests on main were each held by a stacked pull request that had merged
their branch; every shared commit was on the held pull request's own
first-parent chain, and the stacked pull request, whose base is not main, was
never going to be reviewed. Retargeting such a pull request onto the branch
it builds on clears it; a first-parent rule that cleared it in place was
removed, because it also cleared commits the held pull request introduced.)

No stacking by default: `shipyard pr` refuses a base other than the
configured one unless `--stacked-on <n>` names the open parent pull request,
and then labels the new pull request `stacked:<n>`. Long-lived integration
bases are not stacks and pass unstacked: `[ship] integration_bases` lists them
as patterns (`*` within one path segment, `**` across segments), defaulting to
`["develop/*", "release/*"]`; an explicit list replaces the defaults and `[]`
allows none.

```toml
[ship]
integration_bases = ["develop/*", "release/*"]
```

The `stacked:<n>` label records the parent of a stacked pull request and keeps
that head out of review and admission until it is retargeted. It does not waive
the carried-commit guard: an unrelated candidate is still held when it carries
commits introduced by a labelled Q whose current head has no APPROVE (or has a
HOLD). A label anyone added by hand, naming a pull request that is not the
stack's parent, has no effect on that guard. When `<n>` merges, the repair and operator passes
list the stack immediately as `STACK-BASE-MERGED parent:#<n>`; they retarget it
onto main, merge main, push once and comment `retargeted: ...`. A parent closed
without merging is `STACK-PARENT-CLOSED`, a label whose pull request's head is
not the stack's base is `STACK-LABEL-MISMATCH`, and a parent that cannot be
read (a bogus number) is `STACK-PARENT-UNREADABLE`, reported without aborting
the rest of the listing. None of those three is retargeted.

A `stacked:<n>` label whose parent is finished is stale, and the steward clears
it. When PR `<n>` is merged or closed and the labelled pull request targets the
steward's base (GitHub retargets a child when its parent merges, but leaves the
label), the pass removes the label and reports `stacked_label_cleared=#<pr>` as
the row's mutation. It reads the parent and the child's base first; if either
cannot be read, or the child still targets another branch, the label stays. The
retarget does not fire `synchronize`, so the required checks may never have run
on the head: that row reads `required_never_ran` with actor `repair`, and the
repair lane merges `origin/<base>` once and pushes so the required checks run
on the retargeted head. The steward does not push, and a base change already
voids the old approval, so the head needs a fresh review.

Labels keep a pull request out of admission, and the steward refuses it:
`owner-decision`, `superseded`, `PARKED/<platform>`, and the deliberate holds
`shipyard:hold` and `shipyard:no-auto-merge` (`HOLD_LABELS`). A held pull
request is its owner's: its row reads `excluded_label:<label>` whatever its
merge state or checks, so the steward never routes it to the repair lane, and a
repair lane is refused a claim on it and a push to it
([claim fence](claim-fence.md#held-pull-requests)). Labels are compared
case-insensitively, and one function, `excluded_admission_label` in
`src/merge_steward.rs`, decides the set: the merge-queue enqueue, the
exact-head merge on a base without a queue, the final live re-read before
either, the native auto-merge backstop, the `blocked_on` report, recovery
signals, the dwell pass, the infra re-run sweep, the base-fix `jump` enqueue
and the `runner carrier` planner (no re-arm, re-dispatch or branch update) all
read it. The `ghapp` queue-arm guard refuses the same labels on every arm,
enqueue or merge, with no override, including the review-only run before
Shipyard's own landings; a Rust test checks its list against the function. A
label stops new admission.

A label also withdraws a landing already in flight, on the steward's next pass
(`held_withdrawal` in `src/app/merge_steward_cmd/`):

- A pull request carrying any hold label that is armed for native auto-merge
  is disarmed, and one in the merge queue is dequeued, whoever owns it and
  whether or not its head is approved. Generous-Corp/pulp#13207 shows why: it
  was labelled `superseded` at position 1 in the queue, and merged 11 minutes
  later, because the label only stopped new admission.
- The withdrawal first settles an `uncertain` withdrawal a killed pass left
  for that pull request, from a fresh read (a withdrawal is idempotent), so a
  crash never blocks the retry. It then takes the PR mutation guard (its
  `started` audit record is the write-ahead intent) and reads the pull
  request's state and labels fresh, bound to the census node ID. It writes
  nothing when that read fails (the row reads
  `held_withdrawal_deferred_unreadable:<head>` and the pass is unhealthy),
  when the hold label is gone (`held_withdrawal_skipped_label_removed`; the
  unapproved-admission sweep then judges the pull request as usual), or when
  GitHub already merged it (`held_merged_before_withdrawal`, an error).
- It records the planned writes in the steward ledger (`intent`), disarms,
  then dequeues whenever the pull request is queued: also when GitHub consumed
  the arm into a queue entry meanwhile, also when the disarm failed, and also
  when the entry is `LOCKED` (GitHub decides whether it can still leave). It
  reads the state again: a write counts only when GitHub accepted it and that
  read shows its effect (`disarmed_held:<label>:<head>`,
  `dequeued_held:<label>:<head>`). A held pull request that merged anyway is
  recorded in the steward ledger audit as
  `held_merged_despite_label:<label>`.
- After the guard is released it posts one comment naming the label and the
  pass, at most once per head and label. At the start of the next pass an
  `intent` record (a crash, or an unreadable readback after an accepted
  write) is settled from one read: neither queued nor armed with the label
  still on posts the comment, still queued or armed drops it and the
  withdrawal runs again, unreadable keeps it. A `confirmed` record whose
  comment did not post is posted after a marker check.
- It is a restriction (autonomy group A, `hold_label_withdrawal`): it ignores
  `[merge_steward] unapproved_dequeue`, counts toward no per-pass dequeue cap,
  and the host clamp does not lower it. A central `merge_queue/HOLD` does stop
  it, as it stops every guarded mutation. Held rows that are still queued or
  armed are evaluated first in a pass, but a pass whose budget is already
  spent (by the census, or after a rate-limit refusal) defers them like any
  other row. A dry run reports `would_disarm_held` and `would_dequeue_held`.
- **The window.** The withdrawal runs on the steward's tick, so a merge group
  that completes within about 12 minutes of the label (one tick plus one pass
  on m3) can still land: no label event triggers the withdrawal
  (`shipyard pr-watch rules` reports a labelled pull request but writes
  nothing). Neither the owner nor the author can withdraw a queued pull
  request by hand: GitHub locks a queued pull request's head branch, and a
  push is refused with `GH006` ("Branches that are queued for merging cannot
  be updated"); closing it is refused by the `ghapp` pr-close guard. A queued
  pull request leaves the queue only through a steward dequeue (this
  withdrawal, or a doomed group's `defect-fix` dequeue), a reviewer's HOLD
  verdict at that exact head (the verdict hook dequeues it at once; an author
  cannot post a verdict on its own pull request), or its merge group's
  ejection by GitHub. When a hold cannot wait, ask the reviewer for a HOLD at
  that head.

The row reads `excluded_label:<label>` with an `in flight:` detail while the
entry or arm is still there, and `next_action` repeats it.
`PARKED/<platform>`
excuses only that platform's CI, never a HOLD that names a code defect. If only
the owner can fix it (secrets, environments), close it with a tracking issue
rather than leaving it open.

### Unparking: a parked pull request whose blocker cleared

The skip is deliberate, but nothing else re-examines a parked pull request, so
the steward does. Whoever parks a pull request leaves a marker in a comment:

```text
parked-on: <owner>/<repo>#<n>[, <owner>/<repo>#<n> ...] [label=<name>]
```

The newest unedited comment with a valid marker line wins when its writer is a
trusted non-author (`OWNER`, `MEMBER`, `COLLABORATOR`, or the fleet App on a
pull request the App did not open) or applied every label the line governs, per
the newest `labeled` issue event (a missing event or actor fails closed). A
pull request author cannot escape a hold someone else placed. Every fleet agent
comments as the one fleet App, so any agent may release a hold the App placed,
which the App could already do by removing the label. `label=` names the label the
line governs (`PARKED/<platform>` or `shipyard:hold`); without it the line
governs every such label on the pull request. A line with a malformed
reference, any other `label=` (including `owner-decision`) or a reference to
the pull request itself is ignored.

Each apply pass, for a pull request that carries `PARKED/*`, `shipyard:hold`
or `owner-decision`, the steward reads its comments once (nothing is read for
other pull requests) and judges the newest marker:

- Every referenced pull request is merged and every issue closed: it removes
  the governed labels, posts `unparked: <refs> merged; <label> removed, PR
  re-enters the pipeline`, and the row reports `unparked=#<pr>`. The pull
  request then goes through review like any other.
- A referenced pull request is closed unmerged: it posts one comment asking
  for a human look (row token `unpark_needs_look=#<pr>`) and leaves the label.
- Anything is still open or unreadable: nothing happens.

`owner-decision` is never removed, since it records the owner's call. When a
`repaired:` comment is newer than the label, the row reports
`owner_decision_maybe_stale=#<pr>` so a lead can check whether the decision was
already applied. A `stacked:<n>` label whose parent landed is cleared by the
steward already (`stacked_label_cleared=#<pr>`); the base is never retargeted
by hand. Referenced states are read once per pass and reused.

That's the whole loop. When it stalls, the reason shows up in one place: the
steward's per-pass summary (how many PRs it admitted, how many are waiting for
approval, and any errors). In the m3 tick's `summary.log`, `waiting_approval`
includes `waiting_head_approval` and rows blocked on `no_verdict` or
`awaiting_review`; those reviewer waits do not count as `pr_refused` and do not
make the tick fail. `pr_refused` names policy refusals such as HOLDs, failed
required checks and unverifiable verdicts. `read_deferred` names pull requests
whose required read was transiently unavailable.

## With or without a merge queue

GitHub only offers merge queues on **organisation-owned** repositories. That
decides which path a repo takes:

| | Merge queue (org repo) | No merge queue (personal repo) |
|---|---|---|
| What the steward does | enqueues the approved head | merges the approved head with `expectedHeadOid` |
| What tests the merge | the queue's merge-group run | the PR's own required checks |
| What guarantees review | the steward's exact-head check | the same, plus a required `review-verdict` check |
| Batching | up to five per run | none; keep CI per PR small |

For the no-queue path to be safe, the branch ruleset has to require your CI and
a `review-verdict` check, and **both must be bound to the app that produces
them** (for GitHub Actions, integration id `15368`). Otherwise anyone who can
post a commit status could satisfy the requirement. The `review-verdict` job
fails unless the head is allowed, so a held or unapproved head cannot be green.
While a head only awaits its reviewer, the `review-verdict` status is
`pending` (not `failure`; a HOLD or an unreadable review is the `failure`), and
the steward reads it as waiting on the reviewer: nothing for the author to do.
`pending` is unsatisfied exactly like `failure`, so nothing merges unapproved.
The steward reports this path as `server_enforced_exact_head_merge`. It merges
only a head that GitHub reports `CLEAN`, with every required check green and an
approval it has itself confirmed. On any base that has no queue and no
app-bound approval rule, the steward refuses to merge at all
(`direct_merge_refused_server_enforcement_required`). It never arms GitHub's
native auto-merge on a base without a queue, because an armed request survives
a later push, and it turns off any such request it finds on a pull request it
owns. The approval check name is `--approval-context` (default
`review-verdict`).

## Setting it up

1. **Protect the default branch.** Use a merge-queue ruleset if the repo is
   owned by an organisation. Otherwise use a required-checks ruleset with CI
   plus `review-verdict`, both bound to the GitHub Actions app.
2. **Pick one machine to run the steward on a timer.** It needs only the
   repository's `.shipyard/` config, so a sparse clone is enough:
   `shipyard runner steward --repo OWNER/REPO --base main --apply`. Leave out
   `--arm-unqueued`: it arms native auto-merge for pull requests the steward
   does not own, only on a base with a merge queue, and reports "not applicable"
   on a base without one. Run one writer per repository, never two.
3. **Give CI somewhere to run.** Install TartCI on the Macs you want in the
   pool, label your jobs for it, and keep GitHub-hosted runners as overflow or
   for platforms you don't host.
4. **Run the reviewer and repair as scheduled one-shot passes.** Each is a
   timer job plus a small runner script that picks an available provider, sets
   a unique session id, takes a lock so passes never overlap, and caps run
   time. Each pass gets a written brief scoped by a list of repositories, not
   by repo-specific instructions, so adding a repo is a one-line change. Keep
   exactly one reviewer process. Interactive reviewer sessions are optional and
   must skip heads that already carry a verdict. Compute the reviewer's
   candidates with a script (the must-review queue), never by the model. Add
   the 2-minute eligibility tick so a pull request is reviewed shortly after its
   checks go green:
   - it never interrupts a running pass;
   - at most one follow-up is pending;
   - it kicks at most once per head.
5. **Tell every agent the rules** (next section).

## Accounts and identities

Keep each job on its own identity, so a retry or a compromised piece can't
quietly take on another's authority.

| Identity | What it's for | Notes |
|---|---|---|
| A **GitHub App** installed on the repos | The steward reads pull requests and checks, enqueues or merges, and posts statuses | Grant only what it uses: contents, pull requests, merge queues and statuses (write); checks and actions (read). Its installation token is short-lived; don't use a personal token for admission. |
| **Reviewer signers** | The names a verdict is signed with, such as `repo-review` | List them in Shipyard's reviewer allowlist and pin them to the machine they run on. Use a different signer from the agent that wrote or repaired the change. |
| A **release bot token** (only if a bot opens version-bump PRs) | Lets the bump PR trigger workflows | A pull request created with the default `GITHUB_TOKEN` doesn't trigger CI. Keep this token out of the admission path. |
| **Model accounts** for the agents | The reviewer, repair and authoring sessions | Any provider works. A pooled router such as Subrouter (`sr claude`, `sr codex`) lets sessions fall over to another account or provider when one runs out. |

None of these can bypass a branch rule. If a step needs a bypass actor on the
default branch, change the workflow instead; a bypass applies to every path,
not just the one you meant.

## Telling your agents

Agents follow what's in the repository's `AGENTS.md` (Codex) and `CLAUDE.md`
(Claude Code), plus any global versions in their home directory. A short,
explicit section stops them improvising: arming their own pull requests,
rebasing over someone's approved fix, or waiting forever for a merge that
someone else owns. Something like this is enough:

```markdown
## How a PR lands here
- Open the PR (`shipyard pr --no-arm`) and stop. Never arm, enqueue, or merge.
- A reviewer posts an exact-head APPROVE or HOLD once required checks are green.
- The Shipyard steward admits approved heads on its own every few minutes.
- On a HOLD: fix what it names with a test, merge main (never rebase), push once.
- A HOLD sticks to its head: fix it and push; don't ask for a re-approval of the same head.
- Before declaring yourself blocked, run `shipyard wait pr <n> --state actionable --timeout 1800 --json`
  and do what `next_action` says. You may stop only when it says `stop: true`.
- Platform-only failures you can't fix now: open an issue labelled
  `PARKED/<platform>` with evidence and a next step; don't block the merge.
- Use the smallest model that does the job; escalate only on a named blocker.
```

Put the rules in the repo so they travel with the code. Put machine-specific
details (which host runs the steward, local paths) in the global file on each
machine.

## Changing how reviewers review

Reviewer instructions decide how many rounds a pull request takes, so a change to them deserves the same evidence as a code change. We test one by replaying our own history before it goes live:

- **Cases:** merged pull requests, with the round-1 diff the reviewer saw, and the blocking findings that later rounds raised. Those later findings are the answer key.
- **The measure:** how many of those findings the changed instructions catch in round 1, and how often they hold pull requests that later merged clean.
- **Isolation:** the replayed reviewer runs with no shell or file tools. When we first allowed a shell, it read the answer key in 4 of 10 runs.
- **Bars fixed before the run:** tune on one set of cases, score a held-out set once.

One result shows why this is worth doing. Adding finding ids to reviews kept round-1 recall of blocking findings the same, and cut holds on clean pull requests by 17 points. Live, the share of repaired pull requests held again fell from 51% to 33%. A stricter "what counts as blocking" bar looked better on false holds, but it halved the blocking findings caught, so it never shipped.

### Optional: a local model for judging work

Scoring a replay takes thousands of "is this the same defect?" calls. We ran that job on a local model, Inkling 2 Mini under Ollama on an Apple silicon Mac, at about 49 calls a minute with no per-call cost. On our hand-checked pairs it was right 52 times out of 52, where the paid model was right 47 times. It generates about 60 tokens a second with thinking off. A replay runs when we evaluate a change to the reviewers, not on a schedule, so the local model is used only then.

It is optional and advisory: it feeds measurement, never a merge or a verdict. Before each use it is scored against a small hand-checked set, and the job falls back to the paid model below the bar. A local model did not do well enough as a first-pass code reviewer (about half the blocking findings caught), so reviews stay with the frontier models.

## When not to use it

- **You want a human to read every change before it lands.** Keep the review
  step human; the rest still helps.
- **Your required checks don't test what matters.** Automated draining merges
  exactly what your checks allow, faster. Fix the checks first.
- **One repository, a handful of pull requests a week.** A person clicking
  merge is simpler.
- **Two things are already admitting work.** Turn one off before starting the
  steward, or they will race each other.

## Why a pull request is not merging

Every steward pass (`shipyard runner steward --json`) gives each open pull
request on the base one `blocked_on` token and a `since` time, so a stall has
a name and an age. Nothing is left out of the pass: a draft, an unmanaged pull
request and one whose checks never ran each get a row.

Per row, beside `decision`, `mutation` and `error`:

- `blocked_on`: one stable token (below).
- `since`: when that state began, UTC, or `null` when nothing dates it.
- `since_source` identifies the clock behind `since`. Sources include
  `checks_green` (the newest required check finished), `check_started`,
  `check_completed`, `approval_posted`, `hold_posted`, `base_changed`,
  `queue_removed`, `merge_queue_enqueued`, `label_added` and `head_commit`.
  A ledger-backed HOLD without a verified posting time uses `hold_first_seen`.
  `head_commit` is the head commit's committer date. It can predate the push
  or a base move that makes the head `BEHIND` or `DIRTY`, so the reported
  age is an upper bound.
- `blocked_detail`: the contexts, reason or record id behind the token.
- `held_by`: `{holder, record, id}` whenever a HOLD names the head, even when a
  label or another state outranks it in `blocked_on`.
- `loop`: the scheduling loop's `{state, since, action, actor, deadline_at,
  level}` for the row, derived from the fields above with no further read
  (see [scheduling-loop.md](scheduling-loop.md)).

Per repository, `blocked_summary` holds `counts` (rows per token) and
`oldest`: the three longest-blocked rows as `{number, blocked_on,
age_minutes}`. `admitted`, `queued`, `ready` and `draft` rows are counted but
not listed as blocked.

A row may also carry `superseded` (shadow mode): deterministic evidence that
its change already landed another way (`contained`, `tree_equal`, `named_by`
or `label_successor`), with the successor, the base SHA, the paths and
blobs, and `closeable`. Merged and queue-landing pull requests are never
judged. It never changes `blocked_on` or `next_action`, and Shipyard does not
close anything. See [superseded-close.md](superseded-close.md).

| Token | Meaning | Who moves it |
|---|---|---|
| `no_verdict` | Green, and no reviewer verdict names this head: "Needs review at head <sha>: awaiting the standing reviewer; nothing for the author to do". Also the row of a head the approval gate admits but the queue-arm guard refuses for want of a counting verdict (a carried approval it will not carry): the guard decides at admission, so `blocked_detail` carries its reason and a green `review-verdict` check never makes the head `approved_green` | reviewer |
| `awaiting_review:<contexts>` | Every failing required context is a review status (`release-path-review`, `post-review-verdict`, the approval context) and each one's own status description, at this head, says it only waits on reviewers: "needs N counted APPROVEs of head ..." or "awaiting reviewer verdict". Reviewer throughput, never a base fault; any other description stays `required_failed`, and a HOLD on the head stays `held` | reviewer |
| `held:<context>` (a review status other than the approval context) | A bound review status such as `release-path-review` says `a HOLD names head <sha> (comment <id>)` at this head. Same move as `held:review-verdict`; the PR is never counted in a red-everywhere episode for it | repair lane: address the HOLD's named items, then push a new head |
| `review_quarantined` | The pass-runner's quarantine file lists this exact head while the row waits on a reviewer, so nothing will review it as it stands. `blocked_detail` is the first line of the reviewer's `Review quarantine diagnosis:` comment. Fix what it names and push once, or `dispute: <reason>` | author |
| `held:review-verdict` | A counting HOLD names this head, so it is un-approvable and any APPROVE of it is ignored. `blocked_detail` reads "held head: needs a new head" when the pass read the gate, or the review-verdict status's own description (`a HOLD naming head <sha> makes it un-approvable (held by ...)`) when it did not. Consumers that key on the token's kind (before `:`) still read `held` | repair lane: address the HOLD's named items, then push a new head (if the HOLD is wrong, push a new head anyway and comment `dispute: <reason>`) |
| `approval_excluded:<reason>` | An APPROVE names this head but does not count. Reasons: `unattributed`, `no_stamp`, `noncanonical_stamp`, `session_not_allowed`, `unlisted_stamp_session`, `no_signer_list`, `no_signer_line`, `uncounted_signer`, `unbound_identity`, `pr_author`, `impersonated_app`, `untrusted_reviewer`, `unlisted_reviewer`, `unlisted_human`, `predates_head` (posted before the head commit), `stale_head` (only an earlier head is approved), `self_approved` | reviewer or fleet config |
| `approval_void:base_changed` | Every APPROVE of this head was posted at or before the pull request's latest base change (a retarget by hand, or GitHub's own retarget after a stacked parent merged): an approval counts only for the base it was given against. Next action: re-review against the new base. `since` is the base change (`since_source: base_changed`) | reviewer |
| `ejection_cap` | The queue removed this head too often since its last approval | reviewer, or a new push |
| `approval_unread` | The approval gate could not be read this pass | next pass |
| `owner_decision` | Labelled `owner-decision` | owner |
| `excluded_label:<label>` | `superseded`, `PARKED/<platform>`, `shipyard:hold` or the opt-out label (a `parked-on:` marker releases `PARKED/*` and `shipyard:hold` when its blockers land: see Unparking). It outranks a DIRTY or red head, so a held pull request never reads a repair-lane token | whoever owns the label; never the repair lane |
| `excluded_label:shipyard:no-auto-merge` | A hold: the opt-out label, with a comment naming what it waits for (`hold-condition:` lines) | any agent that neither wrote nor approved it: `shipyard advance OWNER/REPO#N --release-hold` once every named condition is met, or with `--decision` naming the DECISIONS entry that releases it. It checks green required checks and the steward's exact-head approval itself, writes through `ghapp`, and audits the act ([advance](advance.md)) |
| `provenance_blocked:<labels>` | A provenance-blocking label | owner |
| `stale_merge_ref:<contexts>` | Approved (the gate approves this exact head), and every red required context went red on a test merge commit that no longer exists: its failing run is a `pull_request` run of this head whose tested base is not the base of the pull request's current `merge_commit_sha`, and the same context is green on the base tip. A red on the current merge ref never reads this, however old. See [Stale merge refs](#stale-merge-refs) | steward: retriggers it through `shipyard advance --retrigger` |
| `required_never_ran:<contexts>` | A required context has no run on this head and nothing from its source is still queued or running (often a renamed check or a base retarget: merge the base once and push to re-run CI; do not dispatch the workflow, since several required workflows cannot be dispatched and a dispatched run is not in the pull request's check rollup). Only the newest commit status of a context from the same creator counts as running, and on a head older than 10 minutes a pending commit status no required rule names does not count, just as the review status does not; a check run still counts, since a job can `needs:` it. A head with no check or status older than 5 minutes reads `required_pending` for 5 minutes from its `since` (the later of the pull request's creation and the head's committer date; GitHub reports no push time), the time GitHub takes to create the first run. A `since` in the future is not fresh | repair lane |
| `required_pending` | Required checks are queued or running, or have not appeared yet behind a running job, and none has failed. A `pending` `review-verdict` status (head awaiting its reviewer) also reads here, with the reviewer as actor, never as `required_failed` | CI, or the reviewer |
| `ci_billing_blocked:<contexts>` | A required check run failed with GitHub's refusal annotation ("The job was not started because recent account payments have failed or your spending limit needs to be increased"), so the context can never turn green; it replaces `required_pending`, `required_failed:*` and `awaiting_review:*` for that row. Costs one annotation read per failed required check run (at most two per row). The same condition on the base branch is the repository-level `ci_billing_blocked` overdue row; its probe skips skipped runs, which would otherwise fill its inspection window | owner (stop and report) |
| `capacity_queued` | Every pending required check is a check run still queued for a runner, and none has started. The pull request is not blocked: `next_action` is `ci` with `stop: false` and says to take other work. Dwell limits treat it like `required_pending`. |
| `required_failed:<contexts>` | A required check failed. On a merge-queue base (`red_check_outranks_pending`, see [Ejection guards](#ejection-guards)) this outranks `required_pending`: a red head reads failed while its other checks still run. No red required check is ever admitted, whichever token it reads. When the only red context is the approval context (`review-verdict`), the row names the approval token instead; an apply pass that did not read the gate for that head reads the approval status's own description instead: a HOLD naming this head reads `held:<context>` (repair lane), "no reviewer verdict names head" reads `no_verdict` (reviewer), and only an absent or unrecognised description keeps this token and says so in `blocked_detail` When every failing required check failed only the base's `[derived_files] drift_tests` and a failed run at the head uploaded the expected files, the next action names `shipyard apply-derived --pr N --push` instead (see `docs/apply-derived.md`); the token is unchanged | author or repair lane |
| `transient_rerun` | The steward is rerunning an interrupted check | steward |
| `deliberate_cancel` | A required check's run was cancelled on purpose (`shipyard cancel-runs`), and no other required check failed. `blocked_detail` names the run, who cancelled it, until when and why. Not red, never handed to the repair lane. See [Deliberate cancels](deliberate-cancel.md) | whoever cancelled it: `shipyard cancel-runs OWNER/REPO#N --lift` |
| `merge_state:<STATE>` | GitHub says `DIRTY`, `BEHIND`, `BLOCKED`, `UNSTABLE`, ... On a base with no merge queue, `UNSTABLE` with every required check green is admitted only when each other red or pending check is named in the base's `[auto_merge] unstable_advisory_checks`; `blocked_detail` names the check that holds it | repair lane: merge the base; for `UNSTABLE`, fix or rerun the named check, or list it advisory in the base config if it is report-only |
| `unstable_failed:<checks>` | `[auto_merge] repair_unstable_reds = true` only (no-queue base): an approved head GitHub holds `UNSTABLE` on red check(s) that are neither required nor in `unstable_advisory_checks` | repair lane: fix the named check(s) like a required red; after two red runs of one check at one head it reads `unstable_red_exhausted:<checks>`, for the coordinator |
| `ejected_same_head:<cause>` | The queue ejected this exact head and the steward will not re-enqueue it: the failure is the head's, could not be placed, or the head's one retry is spent. `blocked_detail` carries the classifier's reason (the failing job and whether the retry was spent). Read from the same queue state in a dry run and an apply pass; `since` is the removal | repair lane |
| `ejected_same_head:<cause>:needs_new_head` | The same, under the retry discipline ([Ejection guards](#ejection-guards)): `<cause>` is `failed_checks` with no infrastructure signature, `merge_conflict`, or `invalid_merge_commit`. Only a new head moves it; for `invalid_merge_commit` or `merge_conflict`, merge the base once and push once | author or repair lane |
| `must_not_be_red:<checks>` | Approved, but a check the base names in `[auto_merge] must_not_be_red` is red on this head. It is not required, yet it keeps the head out of the merge queue. `blocked_detail` names it and its run, `next_action` links the job. See [Named checks](#named-checks-that-are-not-required) | repair lane: fix it and push once, or rerun it; a pass clears it |
| `must_not_be_red_running:<checks>` | Approved, and a named check has not finished and has no uncleared failure. Once each unfinished named check reaches `must_not_be_red_wait_minutes` (default 30 per run), the steward can recheck admission. Other guards still apply | CI (nothing to do) |
| `generated_path_batch:#<n>` | Approved and green, but this head changes a generated path (`[auto_merge] generated_paths`) that queued entry `#<n>` also changes; `blocked_detail` names the shared paths. Not an error: the steward rechecks it after `#<n>` leaves the queue and admits it only if all guards pass | steward (nothing to do) |
| `waiting_full_test_tier`, `waiting_enqueue_requirements` | Admission waits on a deferred check tier or a GitHub requirement | CI |
| `carries_unapproved_commits:#Q` | Approved and green, but carries commits of open pull request #Q, whose head is not approved; `blocked_detail` names the commits | Q's reviewer, or the author: drop Q's commits, or, when this head replaces Q, [close Q into it](superseded-close.md#closing-into-an-approved-open-successor-shipped-guard-only) |
| `carried_commits_over_cap:#N`, `carried_commits_unreadable` | Whether the head carries unapproved commits could not be proven (an unapproved #N whose own diff is over 250 commits while P has more than 50 commits to probe and #N's head reaches a root of P's commits, or P's commits have more than 50 roots; for a P over 250 commits, an unapproved #N whose own commits are over 250, have more than 50 roots, or exceed P's 100 probes; or a failed read) | author, or next pass |
| `revalidating` | The head or queue changed during the pass | next pass |
| `waiting_code_owner:<owners>` | Approved and green, but the base's ruleset requires a code-owner review and no owner `CODEOWNERS` (at the base) assigns to a changed file has approved this exact head. The steward asks GitHub nothing and records no mutation; it posts one comment per head mentioning the owners (`+`-joined in the token). It never reads `reviewDecision`, which is `null` on a base that requires zero approvals even after the owner approves. A team or e-mail owner, or a file the PR author owns, is left to GitHub | code owner |
| `code_owner_review` | GitHub refused the enqueue: a code-owner review is outstanding. Recorded `rejected` with GitHub's message, never left uncertain | code owner |
| `enqueue_refused:<message>` | GitHub definitively refused the enqueue; the next action quotes its message. If GitHub says `Required status check "X" is expected`, the newest run at this head did not report X: start a run that reports it and correct the workflow (a description edit can start a run that skips the check). For any other message, read it and correct the cause. The steward retries on every pass. Two consecutive refusals at the same head alert the lead, even when GitHub's wording changes; each text alerts once per head, with the newest text quoted, up to eight delivered texts per head. A successful enqueue or intervening state starts the count again while retaining delivered text history for that head; a new head starts empty, and so does a pull request that no report has listed for a day. Failed or deferred reports neither count nor clear. The flow monitor uses its existing lead relay; a failed state read or write is reported without stopping the pass. | repair lane |
| `uncertain_mutation` | An earlier enqueue of this pull request is still uncertain because GitHub's state could not be read; only this pull request waits | next pass, or operator |
| `steward_error` | Admission failed; see `error` | operator |
| `deferred_pass_budget` | The pass spent its time budget (or hit the API rate limit) before this row and did nothing for it; the next pass takes it first. See "Things that bite" | next pass |
| `admission_pending` | Admission returned an outcome with no token of its own; see `blocked_detail` | next pass |
| `queued` | In the merge queue | queue |
| `merge_group_stalled:<contexts>` | In the merge queue, but its merge group can never finish: every workflow run on the group head completed and a required context (from the app its rule names) never reported. Reported at once when the run that produces the context failed (`blocked_detail` starts `doomed:` and names the run), otherwise after 30 minutes. See [Merge groups that can never finish](#merge-groups-that-can-never-finish) | steward under `dequeue_doomed_groups = "on"`, else operator |
| `merge_group_failed:<context>` | In the merge queue, and a required context reported a failing conclusion on its merge group while every entry ahead passed it, but `dequeue_doomed_groups` is not `on`: reported only (`would_dequeue_doomed_group` in the mutation). The scheduling loop keeps it queued. See [Merge groups that can never finish](#merge-groups-that-can-never-finish) | operator; GitHub's ejection or a reviewer HOLD at that head removes it |
| `merge_group_never_started:<contexts>` | In the merge queue, but no `merge_group` workflow run ever started on its group head and a required context is still absent 30 minutes after it was enqueued: no runner, or a workflow that did not trigger. Never doomed or dequeued as a defect. See [Merge groups that can never finish](#merge-groups-that-can-never-finish) | repair lane checks runners and the workflow trigger and reports; the steward re-admits the same head |
| `defect_fix_removed:<reason>` | This exact head was removed from the merge queue for a defect (a `defect-fix` line in the queue-removals ledger, written by the ghapp queue-removal guard or backed by a confirmed steward receipt), so the steward does not enqueue or arm it again; `blocked_detail` names when, from which host, and the note. `defect_fix_removed:unjudged` means the ledger could not be read and this head left the queue after its last good read. A new head is admitted as usual | repair lane: fix the defect and push a new head |
| `defect_fix_removal_pending` | A saved dequeue intent holds this exact head. The outcome is unresolved | steward reconciles the exact entry |
| `admitted` | Enqueued or merged this pass (outranks any label) | nobody |
| `ready` | Required checks are green and the dry-run approval gate admits the head. For `wait pr --state actionable` on a base without a required verdict check, this also requires a counting approval for the current head | steward |
| `draft`, `unmanaged`, `handoff_missing`, `invalid_head`, `direct_merge_refused`, `required_policy_unknown` | The steward does not own or cannot admit it yet | author or config |
| `unmanaged` on a bot's pull request | A Dependabot or Renovate pull request on a base that does not list the bot in `[auto_merge] adopt_bot_authors`, or whose head is not yet approved and green. A listed bot is adopted, keyed on who opened the pull request, only at a head the exact-head gate returns `Approved` for, with every required check green; never list a shared identity such as `github-actions` | config (opt the base in), else the reviewer |
| `unmanaged:automation` | A release-automation PR (`release/version-bump` or `release/version-at-land`, labels `automation` and `shipyard:unmanaged`): the release automation lands it | nobody (actor `automation`; the loss report counts it `intentional`) |

The approval tokens come from the same review and comment reads the gate made
to refuse the head, so naming them costs nothing extra. Only an undated state
(a conflict, a draft, a check that never ran) reads the head commit's time,
and a skip label reads its `labeled` event; a failed read leaves `since` null
and never fails the pass. A check that never ran is also floored
by the pull request's creation time (`createdAt`, from the open-PR listing, so
no extra read), and its `since` is the later of the two (`since_source`
`pr_opened` or `head_commit`): the committer date comes from the author's clock,
and a pull request opened on an hour-old commit must not read an hour overdue
at first sight. When either time is unknown, `since` stays null and the dwell
clock starts at the steward's first sighting.

## What to do next, for one pull request

`shipyard wait pr <n> --state actionable --timeout <seconds> [--json]` runs the
same dry-run classification as a steward pass over that one pull request and
returns the moment the answer is yours: exit 0 with `blocked_on` and
`next_action` (`actor`, `action`, `stop`), or exit 1 on timeout, which means
nothing is yours to do yet. A merged, closed, release-base, stacked or
empty-diff pull request is answered before any admission read.

When the base has no required `review-verdict` check and required checks are
green, the wait also checks for a trusted verdict on the current head. A HOLD
returns `held:review-verdict` with a link to the verdict. With no current
verdict, including when the only approval names an older head, `no_verdict`
means the PR is waiting for the standing reviewer. If the verdict read fails
or the comment history is incomplete, the wait reports `approval_unread` and
retries on its next poll.

A base other than the default is a release base, read
`release_base:<base>`, when it matches `[merge_steward] release_bases`
(default `["release/*"]`) or when a ruleset that names it (not a `~ALL`
ruleset) protects it with a pull-request or required-checks rule. A release
refresh is not a stack and is never told to retarget to the default branch.
A release base is always `owner` with `stop: true`, whatever its rules
require: the coordinator or owner runs the release-branch landing. The
steward admits only the default branch, and the standing reviewer does not
review release bases, because verdicts are bound to a head, not a base, so an
approval on a release base would survive a retarget. The review wait comes
back only once a non-main reviewer path exists (fleet-handbook PR 140,
parked). A pattern costs no read; a base no pattern names has its rules read
only when no open pull request heads it, and if they cannot be read the
answer is an error, never the retarget advice.
Anything else on a non-default base reads `stacked_on:<base>`.
`shipyard pr` prints the same classification before it opens a pull request
on a base `release_bases` names.
Every steward pass row carries the same `next_action`.

| `actor` | Meaning |
|---|---|
| `author` | Act now: the action names the failed required check, the conflict, or the dropped change. A `superseded` pull request also answers `author` with `stop: true`: confirm the successor, close this one with a comment naming it, and move on. No owner is needed. |
| `repair` | Act now (the repair lane, or the author doing its job): a HOLD names this head; the action links it. Address the HOLD's named items, then push a new head. |
| `owner` | `stop: true`: `owner-decision`, `PARKED/*`, a release base with no standing review path, or no automatic admission. Report and stop. |
| `nobody` | `stop: true`: merged or closed. A merged answer says to retarget stacked children to the base. |
| `reviewer`, `ci`, `steward`, `operator` | Nothing to do; keep waiting. Includes green-with-no-verdict, checks running, queued, and BEHIND on a merge-queue base (never merge main for that). |

Reads are a full admission pass, so the default `--poll-interval` is 120
seconds for this state. The ledger used for transient-rerun budgets is the
local one; on the steward host it is the steward's own.

## When the set-up itself is wrong: tick-start invariants

A steward pass can finish cleanly (`rc=0`, no errors) while a repository
admits nothing, because what is broken is the set-up around it rather than any
one pull request. On 2026-11-11 and 2026-11-12 the fleet lost hours that way:
a fleet repository with no config clone was skipped on every tick, a required
check had no workflow to post it, and approvals were posted but never counted.
So each pass checks its own preconditions first and reports them in
`repos[].invariants`, one `{id, ok, detail, fix}` row per check:

| id | Holds when | What it caught |
|---|---|---|
| `config_clone` (fleet level, once per tick) | every repository in the fleet list has a steward config clone with a readable `.shipyard/config.toml`. With `--heal` a missing clone is created, idempotently, and logged as `healed` | fleet-ssh listed in the fleet with no clone, skipped silently |
| `required_context_producer` | every required context on the base is produced by a workflow on the base, an open head, another app, or a declared external producer | a watchdog `review-verdict` required with no workflow on main |
| `approval_admission_config` | a repository that needs exact-head approval has `[auto_merge] reviewer_signers` and `reviewer_stamp_sessions`, has the approval rule apply (`REVIEW_REQUIRED_REPOS` or `arm_requires_head_approval`) wherever its ruleset requires the approval context, and has a path to automatic admission | fleet-ssh #18 and #19; the watchdog missing from `REVIEW_REQUIRED_REPOS` |
| `required_never_ran` | no required context has waited unrun on every open head for an hour | watchdog #7 and #8 waiting 10+ hours |
| `reviewer_verdicts_counted` | the approval gate counted at least one verdict, or none has been excluded for an hour | a pass-runner install made verdicts comment-only |
| `recovery_consumer` (only when recovery publication is on) | a worker ran `--apply` in the last 3 hours (its `worker-last-run` marker in the recovery store; it proves a worker started, not that it drained anything). It fails whatever the backlog, since the steward refuses every request while no worker has run | m3's store held 1024 requests for weeks with no worker run. While no worker has run in 3 hours the steward stops accepting requests and reports `recovery_request_deferred:no_consumer`, without a live read of the failing PR after the first pass |

The checks only read and report: a failing invariant never changes the exit
code or what the pass admits. A standing incident is dated once (`since`) and
appears as one `invariants=FAIL:<id>` token per tick in the summary log, not
as a new event each pass. Filing a `fleet-followup` issue for it is off by
default; turn it on with `[merge_steward.invariants] followup_issues = true`
in the steward host's machine-global config. `--no-invariants` (or
`SHIPYARD_STEWARD_INVARIANTS=0` for the reference tick script in
`tools/steward-tick/`) turns all of it off. Full detail, costs and the heal
rules: the [merge-steward reference](../skills/shipyard/references/merge-steward.md#tick-start-invariants).

## Tick cadence tiers

The reference tick (`tools/steward-tick/`) visits its repositories one after
another, because every apply pass holds the one steward state lock, and a
repository's interval is therefore the sum of every pass in the tick. A
fleet of thirteen repositories, five of which land work, was visited every
9.2 minutes on average, the idle ones costing about a quarter of the tick.

Listing a repository in `fleet-repos-cold.txt`, next to `fleet-repos.txt`
(same one-per-line form, `#` comments allowed), makes it a cold repository.
`fleet-repos.txt` still decides what is admitted and reviewed. Every other
repository is visited on every tick. A cold repository is due when
`SHIPYARD_STEWARD_COLD_INTERVAL_S` (default 1200) seconds have passed since its
last visit. The tick records the visit in `cold-visits/<owner>_<repo>`.

Run `tools/steward-tick/request-cold-wake.sh <owner/repo>` when approved work
is ready. It touches `cold-wake/<owner>_<repo>`. The tick and the script use
`SHIPYARD_STEWARD_CLONES_DIR` (default `$HOME/.local/share/shipyard-steward`).
A marker newer than the last visit makes the repository due on the next tick.
Wake requests take priority over interval visits. Within each group, the
oldest visits come first. Both groups share the
`SHIPYARD_STEWARD_COLD_PER_TICK` cap (default 2). The visit stamp consumes
the wake. It carries the time the visit started, so a wake that arrives while the
pass runs is due on the next tick.

The tick also wakes a cold repository by itself. An approval requests a wake,
but the last required check can turn green after that wake was consumed. At its
start the tick asks GitHub, with one GraphQL request per account, for the open
pull requests of all cold repositories, and wakes a repository when a pull
request can merge that could not at the previous tick (same head included, if it
was blocked in between or was waiting on an optional check). It keeps that list in `cold-ready/<owner>_<repo>`. A
repository it cannot read is not woken and stays on its interval.
`SHIPYARD_STEWARD_COLD_PROBE=off` turns the question off.

The cadence line logs `hot=N cold_visited=N cold_deferred=N cold_woken=N
probe_requests=N probe_woke=N probe_unread=N`. `probe_requests` is what the
question cost, `probe_woke` the repositories it woke and `probe_unread` those
it could not read.
`cold_woken` counts wake requests selected within the cap. Without
`fleet-repos-cold.txt`, or with `SHIPYARD_STEWARD_COLD=off`, every
repository is visited on every tick.

## Ejection guards

An ejected pull request costs the batch it broke a rebuild and costs itself
hours: on Generous-Corp/pulp over one week (2026-11-02..09) an ejected pull
request took a median of 231 minutes from first entry to merge, against 31
minutes for one that merged first time. Of 59 ejections, 19 were two batch-mates
changing the same generated file, 18 were flakes or infrastructure, and 4 were
`invalid_merge_commit` (one head re-enqueued three times in 21 minutes). The
steward runs three guards against what it can see coming. Each is a key in the
**base** branch's `.shipyard/config.toml` `[auto_merge]` table (never read from a
head) and each defaults **on** for a base with a merge queue, off otherwise:

```toml
[auto_merge]
generated_paths = [                       # globs: `**` whole segments, `*` within one
  "test/ctest_script_inputs.json",
  "test/ctest_script_inputs/**",
]
generated_path_batch_guard = true         # default: on with a merge queue
red_check_outranks_pending = true         # default: on with a merge queue
infra_only_same_head_retry = true         # default: on with a merge queue
known_flaky_tests = []                    # names or `*` globs; empty by default
```

- **Generated-path batch guard.** Before an enqueue the steward re-reads the
  queue live; when another entry is queued it reads the candidate's changed
  files (one GraphQL `files(first:100)` page, cached for the pass; paged to
  GitHub's 3000-file limit only for a larger pull request). When the candidate
  changes a generated path it reads each queued entry's files; the first entry that changes the same path defers
  the candidate as `generated_path_batch:#<n>`, with no mutation and no error.
  After `#<n>` leaves the queue, the steward rechecks the candidate and
  admits it only if all guards pass. A file list that cannot be read
  never admits (`steward_error`); one that is still
  incomplete after paging is compared by the other side's generated paths, so
  it can only defer. Two different files under one glob (two shards) do not
  collide; only the same path does. With no `generated_paths` the guard never
  defers. What it prevents: the two heads sharing one batch, so a textual
  conflict or drift no longer ejects the batch-mate, and the deferred head
  meets the other's change as a `DIRTY` merge state (merge the base) instead
  of in the queue. A deferred head that merges textually but whose generated
  file drifts against the merged tree can still be ejected once; it then
  needs a regenerate commit either way. A deferred head gets no priority over
  a fresh one in the next pass.
- **A red required check outranks a pending one.** A head with a failed
  required check reports `blocked_on=required_failed:<contexts>` (the running
  contexts in `blocked_detail`) even while another required check is still
  running, instead of `required_pending`. Only the report changes: admission
  still waits, and the recovery worker still waits for a settled head before
  it asks an agent. Every enqueue already re-reads the head's
  checks live and refuses any red required check; Generous-Corp/pulp#11698's
  red version check (cited as "armed red") went red at 03:21, after its last
  enqueue at 03:05. What re-enqueued it was the next guard's gap.
- **Retry discipline.** The one free same-head re-enqueue after a
  `failed_checks` ejection is spent only on an infrastructure signature: a
  runner conclusion (`timed_out`, `startup_failure`, `stale`) or `cancelled`, a
  lost-runner annotation, a network or interruption signature, or, at the
  failing step's own error, GitHub's step-timeout line (`has timed out after`),
  an HTTP 5xx or `rate limit exceeded` download answer, or a CMake failed-
  download diagnostic ending in `HTTP response code said error` paired with an
  exact 500, 502, 503 or 504 status in the same diagnostic, or the runner's own
  shutdown lines (`INFRA_STEP_SIGNATURES` in `src/environment_requeue.rs`).
  The CMake header, server response, failed-download line and status line must
  be consecutive. An ambiguous CMake failure cannot use an earlier HTTP error. A
  check that merely passed on the head, or also fails on the base tip, is not
  retried: on Pulp every merge-group-only failure passed on its head; of 23
  same-head retries 12 merged and 9 failed again the same way. The discipline
  trades some of those 12 flake recoveries (which now need a new head) for
  the 9 wasted group builds; turn it off per base if flakes dominate. The
  widened readings (a step-timeout, HTTP 5xx or rate-limit line, a
  `cancelled` conclusion) clear the head only when the same check passed on
  the head itself. When several steps of a job failed, each needs a signature.
  An upload that found no file (`No files were found with the provided path`)
  after an earlier failed step does not count. A ctest-level `***Timeout` is
  not an infrastructure line; a step or job timeout is, deliberately, so a hang
  only the merged tree exercises can still spend the head's one retry.

  **Known flakes** (`known_flaky_tests`): under the discipline, a failing
  required check also earns the one same-head retry when its name is listed,
  or when every failing step's ctest `The following tests FAILED:` block names
  only listed tests. The same check must have passed on the head, the retry is
  still one per head, and `invalid_merge_commit` / `merge_conflict` are never
  retried. A step that names no test (a compile error, a crash before the
  summary) is never a known flake. Every FAILED block in the step counts (a
  rerun's block cannot hide the first run's failure), each must end on a blank
  line, `Errors while running CTest` or the step's `##[error]`, and the last
  must sit within 60 lines of the error. Entries are exact test names or globs
  where `*` matches anything; matching is case-sensitive, so copy names from
  the ctest output. A check name is listed only by its exact name, never by a
  glob, and a bare `*` lists nothing. A listed test that failed by `(Timeout)`
  is accepted on purpose: flakes often time out, and listing a test is a
  deliberate, issue-tracked decision. Keep the list to tests with a tracking issue, and remove
  an entry when its issue closes. Pulp's tracked flakes at the time of
  writing, as a starting list:

  ```toml
  known_flaky_tests = [
    "ui-script-plugin-editor-au",          # #11861; the evidence suggests a real crash, review before listing
    "a public WaveNet node runs its GPU path*",  # #11862
    "AsyncBlockWorker: a fast pull without an offline flag waits in Auto mode",  # #11863
    "WakeSignal: racing publish and park never lose a wakeup",  # #11864
    "Staged GpuConvolver*",                # #11865
    "inject-worktree-lineage-hook",        # #11866
  ]
  ``` `invalid_merge_commit` is never re-enqueued on the same
  head (before, it reset the refusal: #11698 went `failed_checks`, then three
  immediate `invalid_merge_commit` removals, each re-enqueued). Every refusal
  reads `ejected_same_head:<cause>:needs_new_head`.

Turn one off by setting its key to `false` in the base's config. If the
pass-start config read fails, the guards keep their merge-queue defaults and
the batch guard re-reads the config live before each enqueue; a second failure
refuses the enqueue (`steward_error`) rather than admitting unguarded.

Scope: the guards apply to the steward's own enqueue and its `blocked_on`
report. The `--arm-unqueued` native-auto-merge backstop (for pull requests the
steward does not own), `shipyard auto-merge`, `shipyard ship` and the `ghapp`
arm guard keep their earlier same-head rules, including re-arming after
`invalid_merge_commit`.

### Named checks that are not required

A check with a path filter cannot be required: on a pull request its filter
does not match it never reports, and GitHub then blocks that pull request for
good. So it stays optional, and an optional red is easy to overlook. The head
enters the queue, fails there, and takes the entries built on it along. Name
such checks on the base branch instead:

```toml
[auto_merge]
must_not_be_red = ["web-library", "ios-simulator"]   # default: none
must_not_be_red_wait_minutes = 30                    # default 30, 1 to 1440
```

After the approval read, and again on the final live read, the steward looks at
the newest run of each named check on the exact head:

- **Failed:** the head is not enqueued. It reads `must_not_be_red:<checks>` and
  goes to the repair lane. A failure stands until a rerun has passed.
- **Queued, running or cancelled, with no such failure before it:** the head waits as
  `must_not_be_red_running:<checks>`. Once every such check reaches its wait
  limit, the steward can recheck admission. Other guards still apply.
  If the steward enqueues the head with those checks unfinished, the mutation reads
  `enqueued,unfinished_not_waited_for:<checks>`, which the tick's summary line
  repeats. The time counts from the first apply pass that found the approved
  head waiting, per run, so a rerun starts a new wait. GitHub lists only the
  latest attempt of a job, so a failure rerun in the same workflow run first
  reads as running. Before it stops waiting, the steward checks the run's
  earlier attempts. An uncleared failure reads `must_not_be_red:<checks>`.
- **Passed, neutral, skipped or absent:** no effect. A rerun that passes clears
  a red; one that is queued, running or cancelled does not.

Names compare exactly, and only the newest run of a name counts, so give the
jobs unique names. The setting is read from the base branch, never from the
pull request. The pass's JSON report shows what it read as
`repos[].must_not_be_red`. A value that does not parse is also in the pass's
errors. A bad limit keeps 30 minutes. With a bad list, or a base config that cannot be
read, the steward enqueues nothing, the pull request that corrects the list
included: an operator enqueues that one.

It covers every enqueue the steward makes, the flake and infrastructure
re-enqueues and base-fix pull requests included. The `--arm-unqueued` backstop
offers no head with a red named check, but does not wait for a running one. On
a base with no merge queue, `unstable_advisory_checks` already holds a head
over any check it does not list.

### Flakes: one test ejecting several pull requests

A flaky test that fails one merge group in several ejects a different,
innocent pull request each time. Under the retry discipline none of them earns
the one free same-head retry (no infrastructure signature, and the test is not
yet in `known_flaky_tests`), so each approved head waits at
`ejected_same_head:failed_checks:needs_new_head` for a push that changes
nothing. On 2026-11-13 one flaky CoreMIDI test did this to three approved Pulp
pull requests.

```toml
[auto_merge]
flake_requeue = "shadow"    # off | shadow | apply
flake_window_hours = 24     # 1..=168
flake_max_requeues = 3      # 1..=50 re-enqueues per signature per window
```

Without `flake_requeue` a merge-queue base runs `shadow`, or `apply` when its
dwell acts already apply (`[auto_merge.dwell] act = "apply"`).

- **Signature.** No new log reads. When the steward meets an ejected head it
  already runs the same-head retry classifier, which reads each failing
  required check of the ejecting merge group and each failing step's ctest
  `The following tests FAILED:` block. The signature is that reading: each
  failing required check with the tests it named
  (`macos: CoreMIDI virtual port delivers SysEx`). A failure that names no
  test (a compile error, a crashed step), or that the classifier attributed to
  the head, has no signature and is never a flake.
- **Classification.** An ejection is `flake:<signature>` when another pull
  request's head was ejected with the same signature by a different merge group
  within the window. One group ejecting several of its own members is one
  failure, not two; a single ejection is never a flake.
- **Re-enqueue.** Under `apply`, each flake-ejected head is re-enqueued once,
  unchanged, and only through the steward's own enqueue path: the exact-head
  approval and the head's required checks are re-read live first, and a HOLD,
  a missing approval, a moved head, a draft or an excluded label stops it
  there. The flake class never approves anything. It also refuses:
  - `defect_fix_removed`: a `defect-fix` removal names the head;
  - `base_red`: the base is confirmed red on a signature check (base poison);
  - `base_unknown`: this pass did not read the base green for every signature
    check. Green means the merge-group reading has no gaps and the check's
    newest completed run on the base tip, read live, is a `success` (not
    `neutral` or `skipped`). Base poison off, an unread or partial reading,
    or a tip with no completed run (pending, cancelled, never run on a push)
    all refuse; a failed newest run is `base_red`;
  - `signature_tripped`: the breaker. A head this class re-enqueued that the
    queue ejected again with the same signature says it is not a flake (a
    break the base has not shown red yet: a runner image, a certificate, a
    date), and the signature re-enqueues nothing more. That head has two
    removals, so the approval gate stops it at the ejection cap; the steward
    therefore sweeps every re-enqueued head's timeline at the start of each
    pass. A second removal whose signature cannot be read trips too; a
    timeline that cannot be read holds the signature for that pass
    (`breaker_unread`). A head that moved is not followed: a new head has
    its own signature;
  - `signature_capped`: the signature spent `flake_max_requeues` within the
    window;
  - `already_requeued`: this head had its re-enqueue.
- **Receipts.** The receipt (`repo#pr@head`) is saved `pending` before the
  enqueue and marked `done` once GitHub accepts it, so a crash never buys a
  second one. A head the enqueue path then deferred (a generated-path batch, a
  refusal from GitHub) stays `pending` (`requeue_pending`); a tick later
  (5 minutes) it is retried once (`requeue_retried`), never again. The
  head-approval ejection cap (two removals) still applies, so a head ejected
  again after its flake re-enqueue is left for repair. Under `shadow` the row
  keeps its refusal and `blocked_detail` says it would re-enqueue.
- **Root cause.** The repository report's `flake_requeue` section lists this
  pass's `decisions` and one `flake_root_cause` record per signature:
  `signature`, `checks`, `tests`, `prs`, `first_ejection`, `last_ejection`,
  `state` (`active` or `signature_tripped`), `tripped_by`, `requeues`,
  `issue`, `issue_action`, `issue_error`. Under `apply` the steward files one
  issue per signature, found again only by a
  `<!-- shipyard-flake-signature: ... -->` marker on the body's last line.
  New pull requests on the signature, or the breaker tripping, add one comment
  to that issue; an issue found closed is recorded and left alone. Test names
  are sanitised before they reach an issue (no mentions, backticks, HTML
  comments or brackets; long names and long lists are cut). A failed or
  refused issue write is reported (`issue_action = "failed"`, then
  `"retry_later"` for six hours) and never routed around; the
  `flake_root_cause` record is the coordinator's copy either way.

## When the base itself is red: land the fix first

When a required check is broken on the base, every merge group formed on top
of it fails, costs a full gate, and ejects pull requests that did nothing
wrong. The steward then has two jobs, in order: stop forming groups that are
certain to fail, and land the fix ahead of everything else. Both are keys in
the base's `.shipyard/config.toml`:

```toml
[base_health]
merge_group_hold = "on"   # off | dry-run | on (dry-run: report, change nothing)
auto_jump = "on"          # off | dry-run | on: enqueue the fix with jump: true
```

The steward acts only when two independent readings agree on one required
context: the context failed in at least two consecutive merge groups that
carried different pull requests, and the base tip's own newest run of that
context failed too. A red-everywhere episode on the same check (three or
more open pull requests failing it the same way) stands in for the tip when
the tip has a completed verdict and it is strictly older than the episode, as
when a date-dependent test breaks and nothing re-runs the tip. A tip with no
completed verdict, or a red tip with no known red time, never takes its
timing from the episode. A single flaky failure, or a streak the tip does not
show, holds nothing. The tip reading is one `GET` per poisoned context, made
only while the streak is firing.

While both hold:

- **The fix is found without a repository-specific detector.** It is an open
  pull request whose current head is approved and whose own run of every
  failing context passed after the base tip went red: the checks are green
  on the pull request while red on the base. A head that passes one red
  context but not another is not a fix. A pull request whose green run
  predates the break never ran against the broken base and does not count.
  When more than one pull request qualifies, the one carrying a
  `main-red-fix` or `fixes-main` label is the fix; if no single label
  separates them, none is jumped or held, all are admitted plainly, and the
  pass reports `fix ambiguous: ...`. Any of the three labels `shipyard:unblock`,
  `main-red-fix` and `fixes-main` marks a fix for the base-poison pass and
  the drain path alike. The
  repository's own detector still takes priority where it names one. There
  is never more than one fix.
- **The fix goes first.** It is enqueued with `jump: true` and is never
  held.
- **Every other approved pull request waits** (`held_base_poisoned:<context>`)
  instead of being enqueued into a group that cannot pass. The only
  exemption is a head that passed every confirmed context after the break;
  a label, the detector or a measured pass on one context never exempts a
  head from another. Nothing already
  queued is removed unless `merge_group_pause = "on"` as well.
- **The episode ends as soon as the base tip reads green.** Holds lift in
  the same pass.
- **An unread tip confirms nothing.** The pass reports `partial` with the
  failed read and tries again next pass. The shadow ledger keeps the episode
  open, marks it `partial`, and never counts a partial episode as evidence
  for promotion.
- **Checks are read by app.** A check is matched to the app its required
  rule names, so a same-named check from another app neither confirms the
  base red nor makes a pull request the fix.

A tip that only ever ran the context in its own merge group (for example a
test that starts failing on a date) never shows red on its own. Name a
cheap workflow that produces the context under
`[base_health.control_workflows]` and the steward dispatches it once on the
base when the streak starts; that run is the tip's own verdict.

Three further acts each have their own key under `[base_health]`
(`off | dry-run | on`, default `dry-run` on a merge-queue base), write one
`<act>: ...` line in the pass report's `base_poison.acts`, and record what
they did:

- `reorder_fix`: a fix that is already queued behind other entries is
  moved to the front (dequeue, then its exact head enqueued with
  `jump: true`), once per episode. Only the fix admission would jump is
  moved: it must have passed every confirmed check after the break, and the
  pass must have read everything. A fix at position 1 is left alone: its
  group is already building. A head that moved since the steward read it is
  refused. Decisions: `<state>/base-health/fix-reorders.jsonl`.
- `cancel_orphaned_groups`: a `merge_group` run still going on a
  `gh-readonly-queue/<base>/pr-<n>-<sha>` branch that no longer exists (the
  queue was rebuilt) is cancelled. This act does not wait for a red base:
  an orphaned run is waste whatever the base's state, and its own evidence
  is the missing branch. The ref is read in the same pass, and only a `404`
  counts; `push` and `pull_request` runs are never touched. Receipts:
  `<state>/base-health/orphan-cancels.jsonl`.
- `reenqueue_red_base_ejections`: a pull request that rode a failing group
  while the base was red is recorded at its head. Once a fully read pass
  finds no check confirmed red,
  its `failed_checks` ejections from the episode stop counting toward the
  ejection cap, if its latest removal was one of them, and the steward
  enqueues it as usual: exact head, approval and checks still required,
  once per head.
- `notify_fix_pr`: once per poison episode, one comment on the pull request
  picked as the fix. It names the failing check, the red base tip and how
  many approved, green pull requests are held, and says what the fix still
  needs: a required check that is red on the fix (for example
  `release-path-review`) is named and its review is asked for. The comment is
  recorded in `<state>/base-health/fast-track.jsonl` (`action = "fix_notice"`)
  under a key of the base, each confirmed context and when it went red, plus
  the fix number, so a later pass posts nothing; a new episode or a new fix
  pick posts again, and a failed post is retried after 30 minutes. No fix
  pick means no comment (the pass report's `fix_notice` says so). Unlike the
  other acts it defaults to `on` on a merge-queue base, because the steward
  already comments and files a tracking issue under the same hold, and it
  acts only while `merge_group_hold = "on"`; `dry-run` reports the comment
  it would post, and `off` is the rollback.

Held pull requests stay visible. The per-repository `blocked_summary` carries
`held` (pull requests the hold kept back this pass) and lists each of them in
`oldest` as `held_base_poisoned:<context>` with its age, whatever their rank,
so a green, approved pull request waiting on the base no longer disappears
behind older rows. The `summary.log` line is written by the m3 steward tick
script, outside this repository: it should print `held=<blocked_summary.held>`
and format the `oldest` entries as it does today.

`shipyard base-health --replay FILE` runs recorded episodes through the same
rule and scores each pick against the pull request that repaired the base.
The steward's shadow ledger records the same thing live under the `tip_red`
rule (`fix_picks`, `fixed_by`, and the `fix_first` score in the pass report).

## Merge groups that can never finish

A merge group waits until every required context reports on its head. When
the workflow that should post one fails before posting it, nothing ever will:
the entry sits `AWAITING_CHECKS` until the ruleset's check timeout (six hours
on some bases) and blocks every entry behind it.

Each pass, for every queue entry whose group head has no workflow run of any
event still active, the steward reads the group's runs, check runs and
statuses (three reads per such entry when each listing fits one page; an
entry whose group is still building gets only the two reads of the failed
required context rule below, none under `off`) through the shared check-run selector
(see [One check-run selector](#one-check-run-selector)), up to five pages
each. Only the group's own `event=merge_group` workflow runs can be a failed
producer, so a later `push` run on the same commit never dooms the group.
Presence follows GitHub's own rule (commit, context and app, any event): here
"absent" can dequeue, so a check run of another event counts as present. A
check run of any event still going makes the group `Running`. A group whose
workflows never started (no `merge_group` run on the head) is never doomed,
but once it has been enqueued 30 minutes with a context absent the row reads
`merge_group_never_started:<context>` and the report has a
`merge-group-never-started` line. That is an infrastructure fault (no runner,
a workflow that did not trigger), so its scheduling-loop state is
`group_never_started` (the repair lane checks runners and the trigger and
reports what blocks them; the steward re-admits the same head), never the
defect-fix dequeue a stall gets; drain watch files it
as `merge_group_never_started`. When every run completed and a required context is still absent, the row reads
`merge_group_stalled:<context>` and the repository report has a
`merge-group-stalled` line (drain watch files it as `merge_group_stalled`).
It is `doomed` when a completed run that produces the context failed: its
workflow name or file name is the context, or
`[base_health.control_workflows]` names its file for it. Without a failed
producer the row is reported once the last run has been done 30 minutes. A
failed run is not a failed producer once a newer run of the same workflow file
concluded `success`; a newer cancelled or skipped run replaces nothing. A run still going, any read that failed or came back partial, or a
check run named for a required context that cannot be placed in a check suite
decides nothing.

A group is also doomed, even while its other runs are still going, when a
required context reported a failing conclusion on its head and that same
context passed on the group of every entry ahead of it. Required means the
steward's full set: the base's rulesets and its classic branch protection
(on Vellum that is 9 contexts, 6 of them from classic protection, such as
`product-quality`). The newest check run or status of the context, from the
app its rule names, must conclude `failure`, `timed_out`, `startup_failure`
or (a status) `error`, with nothing of that name passing; `cancelled` and
`action_required` do not count, and a newer re-run still going or passed
replaces an older failure. A group with a run still going gets a light
reading for this, two reads (its check runs and its statuses), none under
`off`.

It is doomed only when all of this holds as well:

- the queue groups `ALLGREEN` (read from the evaluated branch rules). Under
  `HEADGREEN`, or when the grouping could not be read, it is reported only;
- it is not at the front of the queue: with nothing ahead to compare, a red
  base or a flake would read as its own failure;
- the failing job's log shows no environment failure: the signature layer of
  the environment re-enqueue (`environment_requeue::live_failure_environment`,
  two more reads, the job and its log) finds no network or interruption
  signature near the failing step's `##[error]`. Its widened attribution
  ("passed on the pull request's own head") is not used: a head combined with
  the base fails exactly that way. A status (no job log), a log that cannot
  be read, or a failing step that cannot be located in its log (a truncated
  log) keeps the entry waiting. A pull request whose own output prints an
  environment signature near its failure only keeps its entry waiting, so
  the worst a faked signature buys is GitHub's own ejection, as before this
  rule.

When an entry ahead failed the same context too, has not passed it yet, or
could not be read, the blame goes to that earlier entry: the later one is not
dequeued, its row keeps its token with a `blocked_detail` naming the earlier
entry, and the line reads `merge-group-failed`. A failing check the rules do
not require never dooms a group. A doomed row reads
`merge_group_stalled:<context>` only under `on`; under `dry-run` or `off` it
reads `merge_group_failed:<context>`, which the scheduling loop keeps queued,
so a shadow pass never escalates it to the repair lane.

On 2026-12-06 Vellum #1031's group `ab8626df` failed the required
`product-quality` at 05:10:27Z while #1022's group ahead had passed it at
05:08:58Z; GitHub kept the entry `UNMERGEABLE` behind #1022 and its GPU job
held a runner from 05:41Z. Under this rule it is doomed at 05:10:27Z, and
#1037 behind it (which carried #1031 and failed the same check) waits on
#1031.

Under `HEADGREEN` a failed group dooms nothing, because a later green group that
contains the entry still lands it. GitHub removes a failed entry only after
every entry behind it failed too. The steward names a possible culprit earlier,
in a `merge-group-suspect` line and in `possible_culprits`. All of these must
hold:

- A job of a required context failed on its group.
- The group directly behind it is built on it and failed at the same step.
- That step succeeded on every entry ahead. For the front entry it succeeded on
  the branch commit beneath it. A green job that skipped the step does not
  count.
- No entry further back got past the step or satisfied the context. A skipped or
  neutral job satisfies it.
- Neither log shows a known environment failure, service outage or step
  timeout.

This is a report under `dry-run` and `on`; `off` skips it. It removes nothing and
is read last in the pass. A queue that is being rebuilt or was not read in full
names nobody, and an answer that is missing or malformed is reported. The name is
not proof: two different failures of one step look alike, and an outage with
an unknown log line looks like a defect.

```toml
[merge_queue]
dequeue_doomed_groups = "dry-run"   # off | dry-run (default) | on
```

Under `on` a doomed entry, and only a doomed one, is removed from the queue
through the steward's guarded dequeue (audit `defect-fix`; it never counts
toward the head's ejection cap). The steward verifies the pull request head,
group head, and stable queue entry ID after its guarded policy reads. For a
reported failure, the final queue-prefix read also verifies the entries ahead
after the required-result reads. GitHub's
`DequeuePullRequestInput.id` accepts the pull request node ID and exposes no
entry, head or group precondition. A replacement can still be removed between
the final read and dispatch. The steward requires the returned queue entry ID
to match before confirming the removal. A mismatch leaves the dispatch
unresolved. See [GitHub's GraphQL input reference](https://docs.github.com/en/graphql/reference/input-objects#dequeuepullrequestinput).

The steward saves the confirmed receipt before posting a comment with the
failed context, run and conclusion. It retries an unposted comment from that
receipt. The pull request stays open. `dry-run` reports `would_dequeue_doomed_group:<context>:<group>`.

Under the guard, the steward re-reads the required check and App binding.
A missing context also requires a fresh workflow listing across all events on
the group SHA. Any active run defers the dequeue even before it posts checks.
A reported failure also requires live `ALLGREEN` grouping. The steward
re-reads the failing context and every entry ahead, then verifies the queue
prefix. A policy change, a rerun, or a changed entry produces
`doomed_group_not_dequeued`. At most
one confirmed reported-failure dequeue reserves the context per repository for
240 minutes (Vellum's `check_response_timeout`). An unresolved dispatch
reserves the context until it is reconciled. It also blocks another dispatch
against the same queue entry across group rebuilds. A cap on a reported
context leaves other eligible contexts available, including a missing context
whose producer failed. The check suite and workflow evidence must identify a
different producer from each reported required failure. An outage that fails
the same context on every rebuilt group dequeues one at most, and the rest read
`doomed_group_capped:<context>:<group>` (not an error) with the row
`merge_group_failed:<context>` and a next action that leaves them to GitHub's
ejection. A host autonomy clamp that holds the dequeue reads the same way. Before the
dequeue the steward saves an `intent` receipt in its ledger and appends the
`defect-fix` line to `queue-removals.jsonl` (write-ahead); a pass that stops
after dispatch checks the saved intent on the next pass before considering another dequeue.
A refusal before the dequeue process starts releases the reservation once
any provisional removal is voided and the refusal is saved. If the steward
stops after saving the void, `settle_intents` releases the reservation from
that exact correlation on restart. For an ambiguous dispatch without a void,
`settle_intents` looks for the same stable entry ID and PR head still queued
at least 30 seconds after the recorded transport completion, with a readable,
complete timeline. A legacy intent or an interrupted dispatch without a
durable completion time stays pending. The group SHA can change while the
entry survives. Once survival is proved,
`append_void_intent` writes a correlated `defect-fix-void`. Queue absence,
a replacement entry, unreadable evidence, or a manual removal by the shared
App leaves the dispatch reserved. An uncorrelated or
malformed void is ignored. A correlated void releases only its own intent.
On restart, a saved receipt describes the current queue row only when a
fresh read still matches the receipt's entry ID, PR head, and group.

A head removed for a defect stays out. The ghapp queue-removal guard records
every removal it allows in `$XDG_STATE_HOME/shipyard/queue-removals.jsonl`
(default `~/.local/state/shipyard/`), and the steward's own doomed-group
dequeue appends there too. Each apply pass reads it before and after intent
reconciliation. A `defect-fix` removal of head X blocks the steward's
enqueue, exact-head merge and native-arm backstop for X until the head changes
(`defect_fix_removed:<reason>`, repair lane next). A provisional line holds
admission as `defect_fix_removal_pending` until a matching confirmation or
correlated void is available. For a steward dequeue, `shipyard who` requires
a matching `defect-fix-confirmed` row in the shared removal ledger or a
legacy receipt in the host's default steward ledger. A correlated void
excludes the attempt. The steward publishes confirmation after saving the
accepted receipt and retries publication on restart. Both `--ledger` and
`--state-dir` overrides use the shared removal ledger. If the file cannot be read, the steward honours the last
good read from its ledger. For 30 minutes after that read, it also holds heads
that have since left the queue
(`defect_fix_removed:unjudged`); after that the error is only logged.


## One check-run selector

A commit can carry check runs from several workflow events, and the newest
same-named run is not always the one that judges what a reader is asking
about. A merged group's head becomes the base tip, and a later `push` run on
it posts a second check run under the same name: it judges the base, not the
group. `src/check_selector.rs` is the one place that picks the check run that
decides a context for one event:

- it lists the commit's workflow runs for that event
  (`actions/runs?head_sha=<sha>&event=<event>`) and keeps their check suites;
- it lists the commit's check runs, up to five pages of 100;
- a GitHub Actions check run counts only inside one of the event's suites;
  another integration's check run counts (it has no event to tell apart); a
  run with no suite id or no readable integration is kept apart as
  unattributed;
- per context and optional app, the newest counted run decides (largest
  check-run id), so a cancelled duplicate never hides a later success;
- an unreadable page, a page without its array or numeric `total_count`, a
  listing that ends short of its count, one past the page cap, one that moved
  between pages (a changed `total_count` or a repeated row id), or a run of
  the event without a `check_suite_id` is an error, and the reader reports
  the commit unread.

Base poison from merge groups (`base_health::merge_group`) and the merge-group
stall detector (`merge_group_stall`) read through it with the `merge_group`
event. They use the answer differently: for poison, another event's check run
is no verdict; for the stall detector, whose "absent" can dequeue, it still
counts as present. Readers of a pull request head do not use it yet: a head's required
checks can come from `pull_request`, `pull_request_target`, `workflow_run` or
another app, so no single event scopes them, and those readers already take
the newest run per name.

## Jobs GitHub never gives a runner

Sometimes the queue head's merge-group job stays `queued` with no runner
while later jobs with the same labels get runners. Under an `ALLGREEN` merge
queue that holds every entry behind it until the ruleset's check timeout (360
minutes on Vellum). On 2026-11-28 Vellum run 46104476461 (#825) waited 69
minutes while a job created 11 minutes after it (#791's, 04:08:34) started
at 04:11:24, and it was cancelled by hand.

Most long waits are not this. A runner label with more jobs than runners is
served out of order, and a job created in the same batch as the waiting one
getting the free runner proves only that runners were short. At 07:38Z the
same day #825's head job waited 32 minutes while its batch sibling (#816,
created two seconds later) ran, then got a runner and #825 merged by itself.
The seven Vellum pull request GPU jobs queued from 05:12Z were the same kind
of backlog on their label.

The steward detects and reports these; it never cancels anything. A head
cancel is not free: the cancelled required check ejects the entry, every
group behind it is rebuilt (after the 04:56 hand cancel #769's finished
58-minute GPU job was discarded), and the head comes back only when the
normal admission path re-enqueues it (#825, 37 minutes later). A recovery
that acts is a follow-up, built from at least 48 hours of shadow data: every
`would_cancel` compared with what happened, how many of those jobs later got
a runner unaided and how many of those heads merged without help.

Each pass on a merge-queue base the steward reads the queue head entry only:
its unfinished `merge_group` runs on its current group head. With
`pr_stall_recover` not `off` it also reads open, non-draft pull requests
whose head the approval context (`review-verdict`) reports green, and their
`pull_request` runs on that exact head that are still `queued`.

A target run is read only once it is older than the threshold (at most 15 per
pass). A job is stalled when it is `queued`, has no runner (runner id absent
or 0 and no runner name), has labels, has waited `mq_stall_minutes` (20) since
it was created, and no other job of its run is `in_progress`. A pull request
job must itself produce a required check: its name is a required context, or
its check run is the one a required check names. A required check that names
the run does not make every job in it required. It counts only with a witness: a job of
the same repository created at least 5 minutes after it, whose labels include
all of the stalled job's, that started on a runner. Witnesses come from the
pass's run census and one listing of the stalled workflow's runs since the
stalled job, so a witness run that already completed counts; at most 10 job
reads, and the scan stops once every stall has one. Jobs are read once per
pass.

Every job listing is validated before it decides anything, and a listing
that fails is unread (`detection.unread`), so nothing is reported from it:

- unique, positive job ids, and as many distinct jobs as `total_count`;
- every job's `run_id` is the run that was read;
- runner id, runner name, labels and times of their types, `status` one of
  queued, in_progress, completed, waiting, pending or requested, and
  `conclusion` null or one of GitHub's documented values;
- no time more than two minutes in the future, and no `started_at` before its
  `created_at`.
- a job's name is a non-empty string.

The witness listing of the stalled workflow's runs is read page by page
(at most 5 pages of 100). It needs a numeric `total_count` that is the same on
every page and as many distinct runs as it says, each of that workflow, with
a status from the same closed set. A listing over 5 pages is unread at once.

```toml
[auto_merge]
mq_stall_recover = "off"   # off (default) | shadow: the queue head
pr_stall_recover = "off"   # off (default) | shadow: approved PR heads (off skips the reads)
mq_stall_minutes = 20      # 5..=360
```

Read from the base branch's config. `shadow` adds `would_cancel` for each
stall of its kind. `apply` is read as `shadow` and reported as
`config_error`; any other value keeps `off` and is reported the same way.

The tick's summary line names each stall as
`mq_stall=#<pr>:run:<id>:job:<id>:<age>m` (queue head) or `pr_stall=...`
(pull request), shadow's reports as `stall_act=would_cancel:#<pr>:run:<id>`,
and an unread detection as `stall_error=unread`, which also goes to the
repository's `errors` and makes the pass unhealthy. Each field is printed
only when it has a value. The repository report's `mq_stall` section carries
the detection and the `would_cancel` reports.

## Red everywhere: one cause on the base

When one required check fails the same way on three or more open pull requests
at once, the cause is almost always on the base, not in those pull requests (for
example, a test that depends on today's date and was fixed on `main`). Each pass
groups the open pull requests whose current head fails a required check by
(check, failing test name). The test names are the ones the infra re-run sweep
already read when it diagnosed that head's red run; a head whose run was not
diagnosed groups by the check alone, and never joins a named test's group. A
group of three or more distinct pull requests is an episode. The approval check
(`review-verdict`) never groups. It adds no GitHub reads.

A review status (`review-verdict`, `post-review-verdict`,
`release-path-review`, or the configured approval context, posted as a
commit status by the app its rule names) whose own description says it only
waits on reviewers at this head ("needs N counted APPROVEs", "awaiting
reviewer verdict") never counts: many of them red at once is reviewer
throughput, not the base. A failing review check run (a crashing review
workflow), or a review status with any other description, still counts.
Merge-group poison is read from check runs only, so a waiting review status
never poisons a group while a crashing review check run still does.

```toml
[auto_merge]
red_everywhere = "shadow"   # off | shadow (default) | enforce
```

| Where | What it shows |
|---|---|
| repository report `red_everywhere` | `mode`, and one entry per episode: `check`, `test` (or `null` for the check alone), `prs`, `first_seen`, `new` |
| row `red_everywhere` | `check`, `test`, `prs` (members), `base` (`red`, `green` or `unknown`: the base tip's newest verdict on that check), `repair_skip` (true only under enforce, and never when `base` is `green`); `blocked_on` is unchanged |
| row `next_action.action`, base tip red on the check | "Failing on N PRs with the same test: <check> (<test>). The base tip is also failing <check>: likely a base-level cause; do not repair this PR, wait for the base fix or merge main once main is green." |
| row `next_action.action`, base tip green on the check | "Repair this PR: <check> (<test>) failed here and on N PRs with the same test, but the base tip is green on <check>, so each failure is its own. Fix the failing test in this PR." The failures are each PR's own, not a base-level cause |
| row `next_action.action`, base tip unreadable | The cautious text: "Failing on N PRs with the same test: ... Likely a base-level cause; do not repair this PR, wait for the base fix or merge main once main is green. Base health could not be read, so this is the cautious reading." |
| `summary.log` | `red_everywhere=<episodes>` on each repository line |
| `summary.log` | `recovery_store=<active>/<limit>` on each repository line: the recovery store's fill after the pass retired requests for pull requests that closed, merged or moved head (or aged past 7 days). `!FULL` means it cannot take another request; `ERROR` means the prune failed; `off` means recovery publication is disabled |
| `summary.log` | `mq_stall=`, `pr_stall=`, `stall_act=` and `stall_error=` on a repository line only when set: jobs GitHub never gave a runner, shadow's `would_cancel`, and an unread detection. See [Jobs GitHub never gives a runner](#jobs-github-never-gives-a-runner) |
| enqueue (enforce only) | a member whose head has not changed since the episode began is not enqueued: `held_red_everywhere:<check>`. Nothing is dequeued or closed |

A member that pushes a new head leaves the episode; the episode ends (and is
forgotten) when fewer than three members remain. Not yet built: filing an
issue when an episode lasts a second pass.

## Solo entry: a pull request that must merge alone

Some repositories tag a release only on a commit whose tail is all evidence.
Vellum's release-tag gate is one: the coalesced observatory reconcile has to
merge with no product pull request ahead of it, and the merge queue batches
up to five entries, always merging the earlier ones first. Solo-entry
admission makes the steward admit such a pull request alone, during a release
window only.

It is set per repository in the steward host's machine-global config, not in
the repository, so removing it is a file edit on that host and never waits on
the queue it holds:

```toml
[merge_steward.solo_entry."Generous-Corp/vellum"]
branches = ["automation/pulp-observatory-coalesced"]
version_file = "CMakeLists.txt"   # project(... VERSION x.y.z); any other file: its first x.y.z
tag_prefix = "v"                  # default
window_minutes = 120              # default; 1 to 1440
```

Absent, the steward reads nothing extra and behaves exactly as before.
Removing it also forgets everything the mode recorded, on the next applying
pass.

Before installing an older binary, remove the setting and run one applying
pass. The window this version keeps in the steward ledger has a different
shape, and an older binary that finds one refuses the whole ledger
(`invalid steward ledger`) for every repository.

- **Release window.** Open while the base's version is newer than every other
  `<tag_prefix>x.y.z` tag, and its own tag is missing or its GitHub release is
  missing or still a draft. A window holds nothing by itself and has no time
  limit; it closes when the release is published.
- **Solo pull request.** Its head branch is listed, it is open and not a
  draft, it was opened by the fleet App, and its head branch is in this
  repository. A branch of the same name from a fork or another author is an
  ordinary pull request.
- **A hold engages** on the first pass that sees a solo pull request that is
  admission-ready: queued, or one the steward would enqueue with an approved
  exact head. Before that, a solo pull request that is red, held or unapproved
  changes nothing.
- **Once engaged, the hold continues** while a solo pull request is open,
  ready or not. A reconcile is rebuilt on the new base tip and reviewed again;
  the backlog must not be admitted in that gap. Other rows report
  `held_solo_entry:#<n>`, or `held_for_solo_attempt:#<n>` while the solo pull
  request is not ready. The native-arm backstop arms nothing and the red-base
  fix reorder does not jump a fix. `runner steward-admit-ready` skips the
  repository while a hold is engaged (`solo_entry_hold_engaged`), not for the
  whole window.
- **Only the tick enqueues a solo pull request.** `runner
  steward-admit-ready` never admits one (`solo_entry_candidate`), hold or no
  hold: the approval that makes it ready arrives there before any tick has
  engaged a hold, and that path does not read the queue as empty or the head
  as up to date.
- **The hold is for one pull request and ends when it merges or closes**
  (read from GitHub, so a census that misses it for a pass does not end the
  hold). The next reconcile, even if it is already open, starts its own
  attempt. It also ends after `window_minutes` of holding. The clock starts
  when the hold engages, not when the window opens. The expiry logs `solo
  entry: RELEASE WINDOW EXPIRED for <tag>` once and normal admission resumes.
- **Past its window with the solo entry still in the merge queue, the hold
  stays** (`HOLD EXTENDED`), because letting go would admit the backlog into
  its push. The steward waits for the merge group's required checks to finish.
  It removes the entry only after a required check is red. A pending or
  successful check leaves the entry to the queue, and a queue removal ends the
  attempt.
- **The hold lets go of a head that cannot be enqueued**: the queue removed
  it (on the next pass, also when its merge group failed before any pass saw
  the entry queued), the enqueue path refused it by name on 3 passes after the gate admitted
  it, or the steward removed its own entry 3 times. A pass stopped by the
  central HOLD, the wrong mutation machine or a failed read is not a refusal
  and counts nothing.
- **A hold that ended on a head does not engage for that head again.** A new
  head, or another solo pull request, starts the next attempt. A version gets
  at most 3 attempts. After the third attempt, the steward records the cap,
  logs it once, ends the hold and admits later reconciles like any other pull
  request.
- **A failed release read keeps the last known window** for up to 3 passes in
  a row, so one 5xx does not drop a hold. After that the mode fails open:
  the hold is released and normal admission runs. With no window on record a
  failed read holds nothing.
- **It is enqueued only into an empty queue, and only when its head contains
  the base tip** (`behind_by` 0 from the compare API). Otherwise it reports
  `solo_entry_waiting:<k>_ahead` or `solo_entry_waiting:behind_base`. A stale
  head would merge alone and still be refused by the tag gate, so it is never
  enqueued; the steward never pushes to it, its owner rebuilds it. Both are
  read again under the mutation guard just before the enqueue. An entry
  another path put in the queue (a person, a native arm) is compared with the
  base too, and a stale one is removed as the steward's own entry.
- **Nothing lands ahead of it.** Right after the enqueue, and on every pass
  while it is queued, the queue is read again. When any entry is ahead of it
  (an already-armed pull request GitHub enqueued in the gap), the steward
  dequeues only its own solo entry (`dequeued_solo_entry:<k>_ahead`; recorded
  as the steward's own removal, so it never counts toward the ejection cap)
  and retries next pass. The ledger records the removal before the dequeue
  is sent, so a crash right after it is not read as the queue removing the
  entry.
- **Nothing the steward controls lands behind it.** A merge-queue batch is one
  push, and a tag gate that reads only the pushed tip never sees a reconcile
  that shares its push. While the hold is engaged the steward enqueues and
  arms nothing else, and it disables the auto-merge requests its own backstop
  armed (it records them in the ledger when it arms, for a repository with
  this setting), after reading each again under the guard: same head, still
  armed, not queued. A disabled request is no longer on record, so one a
  person arms on that head later is left alone. The backstop arms them
  again, under its usual checks, once the hold ends. An entry that still appears behind the solo entry (armed by
  a person, `runner carrier`, or `shipyard pr` without `--no-arm`) is reported
  as `solo_entry_shared_batch_risk` with its number. The steward never
  dequeues or disarms a pull request it did not arm.
- **A red base comes first.** The pull request the base-poison path
  fast-tracks as the fix for a confirmed red base passes the hold, and the fix
  reorder still moves it to the front; the line says
  `solo_entry_exempt_base_fix`. Without this the base hold (which stops the
  solo pull request) and the solo hold (which would stop the fix) block each
  other.
- Every mutation goes through the merge-queue mutation guard, so the central
  HOLD, `[merge_queue] mutation_machine` and the pass budget apply.

The repository report carries one `solo_entry` line saying which pull request
holds admission and why, or why the mode is inactive. It names every engage
(`HOLD ENGAGED`), release (`HOLD RELEASED`) and expiry.

## Stale merge refs

GitHub runs a `pull_request` workflow on `refs/pull/<n>/merge`, the head
merged into the base as it stood then. GitHub rebuilds that ref when the base
moves, but nothing reruns the checks, so a red measured on the old merge
commit stays red. Age and base movement are not evidence of that, since a
real failure is often old too. The evidence is the run itself. After every
row has its token, the steward re-reads a `required_failed:<contexts>` row as
`stale_merge_ref:<contexts>` only when all of these hold:

- each red context's failing run is a GitHub Actions `pull_request` run of
  this pull request at its current head;
- the base each run was tested on (the run's recorded pull-request base sha)
  is not the first parent of the pull request's current `merge_commit_sha`:
  the red was measured on a merge commit that no longer exists;
- each of those contexts is green on the base tip (the read red-main triage
  makes); red, unread or never run there leaves the row alone;
- the approval gate approves the exact head.

A red on the current merge ref is never stale, however old. A plain BEHIND
pull request never reads this token (it is not red; the merge queue tests it
on top of the base), and neither does a DIRTY one (`merge_state:DIRTY` has no
act). Reads happen only for red rows with an Actions run behind each red
context: one pull-request read, one commit read and one run read per red run,
at most five pull requests per pass, and the verdict is kept in the steward
ledger, so the same red is not read again until the head or the runs change
(a "not stale" verdict is re-read after six hours, since GitHub may rebuild the
ref). A failed read leaves the row's token as it was.

The dwell pass then retriggers it (`stale_merge_ref` below) through `shipyard
advance --retrigger`, which closes and reopens the pull request after its own
checks and audits the act. Before that, the steward re-reads the pull request
and its merge-queue state and refuses a moved head, a fork, a draft, a DIRTY
head, a queued entry and an armed one. At most one retrigger succeeds per
head, ever, and at most three are attempted per head: these marks outlive the
14-day act-record TTL, because a reopen keeps the head. A `done` act is final,
a `failed` one (it started and did not finish, its answer was unreadable, or it
timed out) is never retried, and a `blocked` one (a guard refused the close,
reported as `retrigger_blocked: guard`, or this build has no `advance`
command, `retrigger_blocked: advance_unavailable`) changed nothing and is
retried only after a day, then two. `pr-close-guard` refuses every such close
until it learns the nonce-bound allowance proposed in [advance](advance.md);
until then each stale pull request reads `retrigger_blocked: guard` in its act
outcome and escalates to the feed.

## Dwell-time limits and the next-to-admit ranking

A pull request should never sit in one state for hours with nobody told. Each
pass, after every row has its `blocked_on`, the steward maps the token to a
dwell state, remembers in its ledger (`dwell`) when the pull request entered it,
and acts once the state outlives its limit. The limits are the **base** branch's
`.shipyard/config.toml` `[auto_merge.dwell]` table (minutes; `0` stops tracking
that state):

```toml
[auto_merge.dwell]
needs_review = 20               # no_verdict, approval_excluded:stale_head|predates_head, approval_void:*
review_quarantined = 120        # exhausted review attempts on this head: escalate only
required_pending = 60
required_failed_infra = 10      # transient_rerun: an interruption the steward is re-running
required_failed = 45
stale_verdict_check = 10        # only review-verdict red: re-run once if the gate admits the head
dirty = 30                      # merge_state:DIRTY: escalate only, never touched
held = 30                       # a HOLD names the head: escalate only
required_never_ran = 30         # dispatch the mapped workflow once
approved_green_not_queued = 5   # ready / admission_pending: evaluated first next pass
carries_unapproved = 60         # escalate only
stacked_base_merged = 10        # stacked on a merged base: retarget once
stale_merge_ref = 10            # approved, red on a stale merge ref: retrigger once
approved_stuck = 60             # approved and required-green but not merged or queued: alert once per head
act = "shadow"                  # "apply" runs the GitHub-writing acts; "off" runs none
max_acts_per_pass = 3           # GitHub-writing acts per repository per pass
max_escalations_per_pass = 25
max_level = 4
page_lead_from_level = 3       # first level that pages the lead for an unowned PR; 0 disables

[auto_merge.dwell.dispatch]     # required context -> workflow file, for required_never_ran
macos = "build.yml"
```

Past its limit a pull request is **overdue**. The steward then takes the one
mechanical act its state allows, once per pull request, state and head, with the
intent saved to the ledger before the side effect so a crash cannot repeat it.
Every GitHub-writing act first re-reads the pull request live (still open, same
head, head branch in the base repository, never a fork):

| State | Act | Revalidation before it |
|---|---|---|
| `stale_verdict_check` | re-run the `review-verdict` run the required rule selects | that run is completed and red with none newer or running, and the approval gate, read live, returns an exact-head approval (`NotRequired` or any refusal, a HOLD above all, refuses) |
| `required_never_ran` | `gh workflow run <file> --ref <head branch>` for each mapped context | the live head is the one observed |
| `approved_green_not_queued` | evaluate it first in the next pass's admission (after the deferral carry) | none: it only reorders the steward's own admission, which keeps every gate |
| `stale_merge_ref` | run this binary's `shipyard advance OWNER/REPO#N --retrigger --head <sha> --json` as agent `shipyard-merge-steward`, at most once per head ever | open at the observed head, not a fork, not a draft, not DIRTY, not queued, not armed, and the approval gate, read live, approves it; then every refusal `advance` applies, and its writes go through `ghapp` and its guards |
| `stacked_base_merged` | retarget it to the steward's base | the pull request is unchanged; its `stacked:<n>` parent merged into the steward's base from exactly the branch it is based on; and that branch still points at the parent's merged head, so nothing unlanded is carried |

`done` and `failed` are final at that head (a `failed` act was attempted and
may have reached GitHub: one of several dispatched workflows, or a call that
timed out after GitHub took it, so it is never sent again). An act refused by
a live revalidation, or deferred because a precondition could not be read,
attempted nothing and is retried at most three times with a backoff (15, 30
minutes); every act that did not happen escalates at once, within the per-pass
cap. Act records outlive a pull request dropping out of a
pass (kept 14 days), so a census gap or a close and reopen never repeats one.
At most `max_acts_per_pass` GitHub-writing acts run per repository per pass,
none past the pass time budget, and none on a row the pass budget deferred or
a stacked pull request the pass could not list (those wait, `act_later`).
Dwell state is keyed by repository and base, so a steward run for another base
never touches it. The first pass that tracks a repository seeds its existing
backlog as already escalated at its current level, so turning this on does not
flood the feed.

Everything else escalates: DIRTY (contract row 2: never touched unattended),
held, carried-unapproved, needs-review, pending and failed checks. An act that
did not clear the state escalates at the next level. Levels fire at the limit,
then twice, four and eight times it; each level is emitted once, worst first,
at most `max_escalations_per_pass` per repository per pass (the rest wait for
the next pass). An escalation goes to the overdue feed
(`<state>/steward-dwell/overdue.jsonl`, rotated past 4 MiB) for fleet-loop or a
model pass. The author's own states (failed checks, DIRTY, HOLD, review
quarantine, a stack to retarget), when an owner record names the pull request (`shipyard owner
register`), also go to the owning session through `shipyard relay` (event
`overdue`, once per state, head and level the steward has emitted, inside the
relay's per-pull-request rate limit; a notice for a head that has since moved is
dropped). Review, CI and steward states also go to the feed. Rows the steward
is acting on this pass are omitted from the ordinary owner relay.

The steward pages the machine's `[relay.repo."OWNER/REPO"].lead` at level 3
and higher by default. An author escalation with an active local registration
and a surface goes to the relay, while one runs on this host: its last sending
pass finished within three intervals (at least 10 minutes) and
`relay.steward_tick_dir` is set. Without one the lead gets the page, including
an alert the relay took and never sent. A PR body marker can take the same route
when the head branch belongs to the repository and the configured cmux route
answers. Reviewer and operator escalations stay eligible for lead paging.
Before paging, the steward checks that the PR is open at the observed head
and base, including the listed base branch of a stacked PR.

The steward and relay share delivery receipts under the same state directory.
An attempted send stays reserved when the acknowledgement is lost. If an
owner removes or releases a marker, the steward can page levels that have no
send attempt. A definitive lead route failure before send lets an author
notice use the relay's repair lane or comment fallback. A page deferred by
the cap or deadline stays pending. Each escalation has one feed row, and a
later transfer to an owner updates that row in place. The tick snapshot
reports delivery outcomes.

The GitHub-writing acts ship in `shadow`: they are reported as
`would_act` and escalate until the base sets `act = "apply"`.

**Approved but stuck** (`approved_stuck`). Beside the token states, every pass
judges each pull request the steward manages (the managed label or the
`shipyard-local` App's own pull requests): it is *eligible* when it is approved
at its exact head (its newest `review-verdict` check run or status is
`SUCCESS`, with no newer refusing status), every required check is green, and
it is neither merged nor queued by that pass, whatever its `blocked_on`
(`merge_state:UNSTABLE`, an unknown merge state, ...). Out of scope: an
unmanaged pull request (not the steward's to merge; the census does not read
its checks), a conflicting one without the managed label (the `dirty` state
escalates it), drafts, queued pull requests (the queue owns them), and ones
deliberately parked with a hold label the pipeline skips (`owner-decision`,
`superseded`, `PARKED/<platform>`, `shipyard:hold`, `shipyard:no-auto-merge`). A row the pass budget deferred is judged
from the census facts it carries.

Everything is keyed on (pull request, head). The first pass that judges it
eligible at a head records `first_eligible_at`, which is never reset while it
stays open at that head: a verdict re-run, a deferred row, a missing tick or a
stretch queued or held changes nothing. While it waits on
`deferred_queued_conflict:#N` and #N is queued it does not alert. It is dropped only on a new head or
once the pull request is no longer open. A pass that judges it eligible
`approved_stuck` minutes (60; `0` turns it off) or more after
`first_eligible_at` reports one overdue row naming the `blocked_on`, routed to
the author; it escalates exactly **once per (pull request, head)**, so a second
stuck episode at the same head does not alert again. Only an `--apply` pass
marks it, within the per-pass escalation cap, so a dry run (`shipyard wait`)
never uses it up. Later eligible passes keep reporting it without escalating.
When no other dwell state covers its `blocked_on` (`revalidating`,
`merge_state:UNSTABLE`, a conflict with a pull request that has left the queue),
the steward pages the lead at that one alert, unless a session on this host is
registered for it and a relay runs here. `page_lead_from_level = 0` turns that off too. An
`ejected_same_head` token does not page here.
It reaches people three ways: the overdue feed (once); `shipyard relay` to the
owning session, or to the repository's lead for an unowned pull request (event
`overdue`, naming the reason, which is not part of the dedup key); and drain
watch (`stuck_approved`, see `docs/drain-watch.md`), which writes one
`summary.log` line, files one issue, and closes it only when the pull request
merges, closes or moves to a new head.

No act arms, enqueues, merges, updates a branch or approves; the act interface
has no method that could.

Reviewer HOLDs also carry a report-only repair clock. Rows with
`blocked_on = held:review-verdict` reuse `since` when its `since_source` is
`hold_posted` and expose `hold_age_minutes`, `hold_push_since`, and
`stale_hold` in `dwell.fleet_rows`. The per-repository summary prints
`hold_age_max=#<pr>:<minutes>` and `holds_over_60_no_push`. A different
observed head or a newer, unedited `repaired: <what> at <sha>` comment from
the PR author or a verified direct claimant naming the held head counts as
activity. The claim must have a readable expiry and predate the marker. When the gate supplies only HOLD timing,
`hold_push_since` is null and the row is excluded from `holds_over_60_no_push`.
The age is rounded down to whole minutes, so the strict `>60` and `>120`
routes begin at 61 and 121 displayed minutes. Fleet and overdue rows give push
instructions only for the exact open PR at the held head with an unchanged bot
issue-comment HOLD and parseable findings. A moved head calls for inspecting
the current head and review status. A formal review, edited comment, or missing
evidence calls for verifying the original HOLD before deciding what to repair.

The `shipyard repair-check --expect-hold-comment` diagnostic checks diff
coverage near each finding. Its result identifies the checked issue comment
and both full object IDs. Validate each fix independently and check for newer
HOLDs, including formal reviews, before posting `repaired:`.

After 120 minutes, matching overdue rows carry `stale_hold` and drain-watch
includes the instruction in its HOLD alert. The `shipyard overdue` and
`shipyard fleet-report` readers retire saved HOLD guidance after 30 minutes
and when the snapshot time is unreadable or in the future.

**Ranking.** The same pass ranks every open pull request by closeness to
mergeable: stack bases (pull requests others are stacked on or carry) that are
themselves approved, then approved and green, approved with checks
running, green but needing an exact-head review, then the rest. Within a tier,
more unblocked pull requests first, then the longest in its state. A stack base
still waiting on a review stays in its own tier, first within it, so it never
spends admission work ahead of an admittable head. The next pass evaluates
admission candidates in that order (after rows the pass budget deferred, then
overstayed approved heads). The report lists the top five as
`dwell.next_to_admit`, each with `needs` (the single thing it waits on) and the
row's `next_action`.

**Cost.** Nothing here polls. Ranking and tracking read only the rows and
checks the pass already has; stacked pull requests are seen through the
open-pull-request listing the carried-commit check read in the same pass
(`dwell.stack_listing` says `reused`, or `not_read_this_pass`, when stacked
entries simply hold). The base config read is the one the pass caches. The only
extra calls are an act's own revalidation and mutation: at most
`max_acts_per_pass` per repository per pass, each once per pull request, state
and head (plus at most three retries). The tick JSON's top-level `api_cost` sums each repository's
`api_calls` (REST, GraphQL, cache hits).

**Read it.** `shipyard overdue [--repo R] [--json]` and `shipyard next [--repo
R] [--json]` read the snapshot the last `--apply` pass wrote
(`<state>/steward-dwell/<repo>@<base>.json`) and print its age; neither reads
GitHub, and an unreadable snapshot is skipped with a warning.

## Things that bite

These came from running it for real:

- **Long steward passes can block VM boots.** The steward holds a state lock
  while it works, and TartCI's VM admission takes the same lock. Keep passes
  short (Shipyard hydrates only pull requests that could actually be
  admitted), and run repositories one after another, not in parallel.
- **A pass that is killed reports nothing.** A pass reads GitHub per open
  pull request, so a deep backlog on a slow token path can outrun a
  scheduler's timeout, and a killed pass prints no report. Past
  `--pass-budget-secs` (default 240; 0 disables) an apply pass starts no new
  per-PR work, and it does the same once GitHub reports the token's API rate
  limit exceeded. The budget is per repository: each repository's clock starts
  when its observation starts, so an earlier repository never starves a later
  one. A rate limit while observing a repository leaves the remaining
  repositories of the invocation unread rather than erroring through them. Each remaining row is reported `deferred_pass_budget` with
  its census decision, is never admitted, armed, enqueued or dequeued that
  pass, and is evaluated first on the next pass, after admission candidates
  and queued or armed rows. Deferred rows are taken oldest deferral first (a
  deferred admission candidate also goes ahead of a fresh one), so a row
  evaluated last pass goes to the back instead of re-taking the newest rows
  every pass and starving the oldest. Keep the budget a few minutes under the
  scheduler's timeout so the in-flight pull request and the report fit.
- **A timer job that touches an external volume can hang.** On macOS a
  background job opening a path on `/Volumes` can wait forever on a privacy
  prompt nobody sees. Run the steward from the internal disk.
- **A flaky or broken runner ejects good heads.** A merge-group failure that
  is not the head's fault used to strand an approved head until someone
  pushed. With `[queue.environment_requeue] enabled = true` the steward now
  re-enqueues the same head once, through its exact-head path with the
  approval read live, when every failing required check on the ejecting merge
  group is a runner failure (`timed_out`, `startup_failure`, `stale`, a
  lost-runner annotation, or a network signature). On a base without the retry
  discipline it also retries a check that is failing on the base tip or passed
  on the head itself; on a merge-queue base the discipline is on by default and
  those stay `ejected_same_head:failed_checks:needs_new_head` (see
  [Ejection guards](#ejection-guards)). A check that passed on the base tip and
  not on the head, an unplaceable one, or a second ejection of the same head
  (counted from GitHub's own removal events) stays `ejected_same_head:<cause>`
  for repair.
- **A refused enqueue is not an uncertain one.** When GitHub answers an
  enqueue with a typed refusal (for example "Waiting on code owner review"),
  the steward records it `rejected` with GitHub's message and reports its own
  token. Only a timeout or transport failure is recorded as uncertain.
- **Uncertain enqueues settle themselves.** Each pass re-reads any pull
  request with an uncertain enqueue. Merged, or queued at the recorded head,
  resolves it `accepted`; no queue entry, no auto-merge and not merged
  resolves it `rejected`. Each settlement is written to the mutations ledger
  with `resolver: steward-auto-reconcile`. An unreadable state stays uncertain,
  marks the pass unhealthy, and holds only that pull request: other admissions
  and `--arm-unqueued` carry on.
- **Advisory checks do not hold the backstop.** `--arm-unqueued` judges green
  by the base's required checks, like admission. A `BLOCKED` pull request
  whose required checks all passed is still armed when the only red is a
  cancelled, skipped or neutral advisory check. A failed or missing required
  check still stops it.
- **Rebasing loses approved work.** A rebase once silently dropped hardening
  that a reviewer had already approved. Merge the base branch in instead.
- **One burst of merges can queue a release per merge.** Give the release
  workflow a single concurrency group, so a newer tag replaces any release
  still waiting.
- **Version-bump pull requests are cheap to make expensive.** If a bot opens
  one per merge, each costs a full CI run. Hold bumps while the queue is busy,
  and fast-path a bump whose diff touches only version files. Shipyard itself
  keeps exactly one: `version-at-land.yml` force-updates the bot-owned
  `release/version-at-land` branch with the cumulative bump after each landing
  and hands that one pull request to the steward (`shipyard:managed` plus an
  exact-head `shipyard/steward-handoff` status); it still needs green required
  checks and an exact-head approval.
- **A rule in an agent's brief is not a gate.** A scheduled reviewer was told
  to review only heads with no verdict, ignored it, and approved held heads.
  Anything that posts verdicts needs a mechanical check before it goes live;
  Shipyard now enforces held heads itself.
- **One reviewer process per signer, with an attributed session.**
  Approvals from an unattributed session don't count (a HOLD still does), and
  two processes sharing a signer can't be told apart. Scheduled (headless) runs
  must set a session id explicitly.
- **Only a reviewer run's session approves.** A `reviewer:` line and an
  agent id are text any lane can write; a reviewer run's session id is minted
  for that run. List those sessions on the base as globs on the `ghapp` stamp,
  `[auto_merge] reviewer_stamp_sessions = ["fleet-pass-reviewer-*"]`, and an
  APPROVE from any other session is excluded (`unlisted_stamp_session`); a
  HOLD from any session still counts. Example: on pulp#11407 the authoring
  session approved its own head, signed `reviewer: pulp-review`, and the
  `review-verdict` status went green; with the list, only the scheduled
  reviewer's APPROVE (session `fleet-pass-reviewer-<host>-<stamp>-<pid>`)
  counts.
- **A model choosing its own candidates skips work.** Given only a brief, a
  reviewer pass reviewed other pull requests and twice passed over a repaired,
  green one. Compute the candidate list mechanically and hand it to the pass.
  Log anything it leaves unreviewed, and put that first next time.
- **A timer alone adds up to a full interval of latency, and a pass can just
  miss a head.** A pass builds its queue when it starts. A pull request whose
  last check turns green seconds later waits for the next pass. A cheap
  eligibility tick that starts a pass when a pull request becomes reviewable
  removes that wait. Run it with an explicit `PATH`: under a timer job the
  login profile may not load, and a helper such as `ghapp` silently goes
  missing.
- **Fail over between providers.** A headless review pass should retry on
  another provider when one returns auth or quota errors, and remember a recent
  failure instead of paying for it on every run.
- **Version bumps on a protected branch.** If required checks block direct
  pushes, route bumps through one coalesced bump pull request that the writer
  keeps updating. Don't add a ruleset bypass: it applies to every path, and a
  token readable by branch workflows could use it. Give the bump commit the
  skip trailers its own sync checks need, and give the bot token permission to
  open and update pull requests, add labels and post statuses, not just push.
- **Keep release-signing keys off the machines agents run on.** If a fast path
  trusts "signed by the release bot", the key should live only in CI secrets,
  with an offline backup for recovery. The verifier should pin the key's
  fingerprint from the protected branch rather than trust author names.

## Related

- [`shipyard landing`](landing-model.md) shows how a repository actually lands
  pull requests, measured rather than read from config.
- [TartCI](https://github.com/danielraffel/tartci) covers VM pools, images,
  leases and runner lifecycle.
- The scheduled reviewer, repair and operator pass-runner lives in fleet-handbook `scripts/pass-runner/` and is installed on a host with fleet-handbook's `scripts/install-pass-runner.sh`.

## One proof for a chain of queue entries

Under `HEADGREEN` GitHub lands an entry as soon as a later group that contains it is green. A slow proof on every entry then
repeats much of the same work. `scripts/queue_cover.py` holds the rule for leaving an entry's own proof to one behind it.
`decide(queue, head, now, limit)` is a pure function that answers `hold` or `release`. Nothing calls it yet.

It holds only while an entry behind, built on this one through an unbroken chain, has its own proof queued, running or
green. It releases when:

- no entry behind has such a proof: it left the queue, only reports, has not decided yet, or waits itself;
- any entry behind failed a required check, or its proof failed, ended without a result or was rerun. Every entry ahead sees
  this at the same time, so all of them start together;
- the limit is reached, counted from the admission to the queue, so that a rebuilt group does not start it again;
- the queue is being rebuilt, or something is missing or malformed.

There is no answer that passes a check. A held check stays pending until GitHub lands the entry: a green cover can still be
removed for another reason, and the held entry would then land without any proof.

## Record pull requests wait for an empty queue

`[merge_steward.record_hold."acme/app"]` in the steward host's machine-global config: `enabled = true` and the lists `branches`, `paths` and `release_branches`.
A same-repository PR from a listed branch that changes only files under `paths` waits while another entry is queued, for at most `max_wait_minutes` (1 to 360, default 360).
An open release PR or the label `release-needs-records` lets it through. The row says `held_record_pr:` with the reason and the time.
