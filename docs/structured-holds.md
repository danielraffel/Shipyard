# Structured holds

A `shipyard:hold` label keeps a pull request out of admission until someone
removes it. A hold placed by hand depends on someone remembering to lift it,
and a forgotten one stalls the pull request with nothing on the steward row to
say why. On 2026-12-06 the Pulp lead placed and lifted about 14 of them by
hand.

A structured hold is the same label plus one marker line that names the
condition that ends it. The merge steward reads the marker on every pass and,
once the condition is true, lifts the hold itself.

## Placing one

```sh
shipyard hold acme/app#123 --until merged:acme/app#120 --reason "needs the base fix first"
shipyard hold acme/app#123 --until superseded-by:acme/app#130 --reason "replaced by #130"
shipyard hold acme/app#7 --until closed:acme/app#8 --reason "waits for work with no pull request yet"
shipyard hold acme/app#123 --until released:acme/app@v1.2.0 --reason "must not be in that release"
shipyard hold acme/app#123 --until head-changed --reason "wait for the fix push"
shipyard hold ... --dry-run
```

`shipyard hold` reads the pull request, refuses one that is not open, adds
`shipyard:hold` unless it is already there, stops the pull request (below),
and posts one comment carrying the marker. The writes go through the same
GitHub client the steward uses (the machine-global config's App). The label
goes on first, so the steward does not admit the pull request again, and a
failed comment leaves a manual hold, which is the safe side. `head-changed` with no
SHA is filled in with the live head; a SHA that does not prefix the live head
is refused, since the steward would lift that hold on its next pass. `--placer` defaults to
`$SHIPYARD_CLAIM_OWNER`, else `<user>@<host>`. `--dry-run` reads the pull
request and prints what it would do; `--json` prints the report.

The command also says how the hold ends. When the base branch is in `shadow`
or `off`, the output and the comment say that nothing lifts the hold by
itself. A hold has one condition, and nobody checks the rest of the reason. So the command
refuses a reason that names another pull request or issue than `--until` does:
the hold would end without it. Name the one that must land last, or add
`--only-this-condition` when the condition is right as it is; the marker then
carries `only=yes`. If the other pull request replaces this
one, use `superseded-by:`. A `merged:` lift lets this one merge as well.

Labelling a pull request that already carries the label adds no label event,
so the marker then describes the existing hold.

## Stopping a queued pull request

Converting a queued pull request to a draft does not take it out of GitHub's
merge queue: it still merges. `shipyard hold` does take it out. After the label
it turns off auto-merge, removes the queue entry, and reads the state back
every 5 seconds for about 40 seconds. It reports `stopped` only when two reads
in a row show the pull request open, not armed and not queued and, if it had
been queued, a `removed_from_merge_queue` event that is newer than the hold and
whose reason is not `merged`. GitHub emits that event for a merge too, so the
event alone is not proof.

| `outcome` | Meaning | Exit |
|---|---|---|
| `dequeued` | it was queued; the removal event is in the report | 0 |
| `disarmed` | it was armed but not queued | 0 |
| `not_queued` | it was neither | 0 |
| `not_stopped` | it merged, its entry would not leave the queue, or the state could not be read | 1 |

On `not_stopped` the label stays on, and the steward removes a held pull
request from the queue on its next pass. A failed marker comment also exits 1,
with the outcome still reported.

The command does not take the merge-queue mutation lease, so it works from any
host and while a steward pass runs. The steward rereads labels just before it
enqueues, so it does not put a held pull request back. The removal does not
count toward the head's ejection cap: a `manual` removal while `shipyard:hold`
is on says nothing against the head, and once the hold is lifted the same head
is admitted without a new approval.

## The marker

One line in a pull-request comment:

```text
shipyard-hold: until=<cond> reason="<text>" placer=<id>
```

- `until`, `reason` and `placer` are all required, each given once, in any
  order. `only=yes` is optional: the condition alone ends the hold although the
  reason names another pull request. Any other field makes the line malformed.
  A steward from before `released:` and `only=yes` reads such a line as
  malformed, so the hold stays until someone lifts it.
- `reason` is quoted, at most 300 characters, with no `"` and no line break.
- `placer` is 1 to 100 letters, digits or `._-/@`.

| Condition | Met when | The steward then |
|---|---|---|
| `merged:<owner/repo>#<n>` | that pull request merged into its repository's default branch | removes `shipyard:hold` |
| `superseded-by:<owner/repo>#<n>` | that pull request merged into its repository's default branch | reports `would_close` only |
| `closed:<owner/repo>#<n>` | that issue is closed | removes `shipyard:hold` |
| `released:<owner/repo>@<tag>` | the release for exactly that tag is published | removes `shipyard:hold` |
| `head-changed:<sha>` | the head is no longer `<sha>` (7 to 40 hex digits, a prefix match) | removes `shipyard:hold` |

A pull request closed without merging, or merged into a stack parent rather
than the default branch, meets nothing. `closed:` takes an issue: name one that
the fleet App closes when the work lands; a close by a person, for example in
the browser, keeps the hold and the row says so. If it names a pull request,
the hold stays too. `released:` takes the exact tag, upper and lower case
included. A tag without a release, a draft release, and a release that cannot
be read keep the hold; a published prerelease counts.

`superseded-by` is report-only in this slice, in every mode: the row says
`would_close:<cond>` and nothing is closed or labelled. Closing waits on the
superseded-close policy (`docs/superseded-close.md`): owner-approved closes,
tree evidence rather than text, a per-pass cap, and never re-closing a pull
request a person reopened.

### Which marker counts

- Only a comment by a repository owner, member or collaborator, or by the
  fleet's own App (`shipyard-local[bot]`, the login the steward already
  treats as a fleet author), counts. Any other bot's marker is ignored and
  named on the row.
- A marker in a fenced code block (```` ``` ```` or `~~~`) is an example, not
  a marker. A minimized comment's markers do not count.
- Only a marker posted no earlier than 15 minutes before the label was last
  added, and not before it was last removed, counts. A marker written for an
  earlier hold never lifts a later one: if someone removes the label by hand
  and adds it again, the old marker is ignored and the new hold is manual. A
  marker the steward already lifted (the fleet App's audit comment predates
  the latest label event) is spent, even inside the window.
- The newest marker that counts decides. A valid one makes the hold
  structured; a malformed one makes it manual, so a botched correction never
  brings an older marker back. Order is by time, then comment id, then line
  order.
- Malformed markers are named on the row (`malformed`). Markers that do not
  count are named too (`ignored`).
- A label with no marker that counts is a manual hold: nothing changes from
  how holds behaved before.

## What the steward does

`[auto_merge] structured_holds` in the base branch's `.shipyard/config.toml`
picks the mode:

```toml
[auto_merge]
structured_holds = "shadow"   # off | shadow (default) | enforce
```

- `off` reads nothing.
- `shadow`, the default, reads each held pull request and records
  `would_lift:<cond>` or `would_close:<cond>`. It writes nothing.
- `enforce` lifts, on an `--apply` pass with mutation control and no
  autonomy clamp in force. The autonomy clamp lowers `enforce` to `shadow`
  (`structured_holds` is a group C knob in `shipyard autonomy status`), and
  a dry run never writes. A row that could have been lifted but was not says
  why in its `evidence` (`not acted on: ...`).

Reads, per repository per pass:

- One GraphQL read lists the open pull requests labelled `shipyard:hold`
  with their `updatedAt`.
- A held pull request whose last outcome was `manual` or `holding` is not
  read again until its `updatedAt` moves or 30 minutes pass (`cached: true`
  on the row). A `merged:` hold therefore lifts within about 30 minutes of
  its target merging.
- Otherwise, one uncached read of the pull request (at most 30 per pass):
  state, head, labels, the last 100 comments and the last 100 label events
  (added and removed). A malformed node in the answer is an error, never a
  dropped comment.
- A `merged:` or `superseded-by:` condition reads its target once per pass,
  cached across rows, through a client scoped to the target's own
  repository, along with that repository's default branch.
- A `closed:` condition reads its issue through the same scoped client. The
  steward revalidates a closed issue under the mutation guard before lifting,
  so an issue closure can take up to the existing 30-minute recheck interval
  to be noticed. An open or unreadable issue keeps the hold.
- A `released:` condition reads its release once per pass through the same
  scoped client, and again under the mutation guard before the lift.
- A marker whose reason names another pull request or issue, without
  `only=yes`, is not lifted when its condition is met. The row says
  `check_reason:<cond>` and names the other one: remove the label by hand, or
  place the hold again.
- Unread facts (a failed read, no label event found, a target that cannot be
  read) keep the hold and record `unread`. A rate-limited read stops the
  pass and goes into the repository's `errors`, so the steward's rate-limit
  cooldown starts.

Under `enforce`, inside the steward's PR mutation guard, a lift posts one
audit comment and then removes `shipyard:hold`. At most 5 lifts run per
repository per pass; the rest wait for the next pass. The audit comment
names the condition, the evidence, the placer and the reason, and carries a
hidden tag (`<!-- shipyard:structured-hold act=lift marker=<comment id>
-->`). A pass that finds the tag in a fleet App comment does not post the
comment again; a tag anyone else copies proves nothing.

A guard refusal (a central `merge_queue/HOLD`, an uncertain mutation,
another machine's authority) writes nothing and is not an attempt. A failed
write stops the lift and is reported (`lift_failed:<cond>`, with the error
in the row's `error`). Nothing is retried within the pass. The ledger counts
failed attempts per pull request, marker and act; after 3 the lift is
terminal: the row keeps `lift_failed:<cond>` with "gave up after 3 failed
attempts" and no error, and nothing is written for that marker again.
Remove the label by hand or post a new marker.

A lift admits nothing in the same pass. The row keeps its census decision,
and the next pass judges the pull request from a fresh read like any other,
so admission still needs the exact-head approval and green checks it always
did.

## Where to see it

Each held row in `shipyard runner steward --json` carries `structured_hold`:

```json
"structured_hold": {
  "kind": "structured",
  "condition": "merged:acme/app#120",
  "reason": "needs the base fix first",
  "placer": "app-lead",
  "marker_comment": 4410000000,
  "outcome": "would_lift:merged:acme/app#120",
  "evidence": "acme/app#120 merged",
  "mode": "shadow"
}
```

`kind` is `manual`, `structured`, or `unknown` when the hold could not be
read. `outcome` is one of `manual`, `holding`, `unread`, `label_gone`,
`not_open`, `check_reason:<cond>`, `would_lift:<cond>`, `would_close:<cond>`,
`lifted:<cond>` or `lift_failed:<cond>`. `blocked_on` is unchanged
(`excluded_label:shipyard:hold`).

The m3 tick's summary line adds `holds=#<n>:<kind>[:<cond>]:<outcome>` per
held row, printed only when there is one.

## Not in this slice

Closing a `superseded-by` pull request (it waits on the superseded-close
policy), `at:` conditions, `event:` triggers, reading `Supersedes:` from
pull-request bodies, predict-merge placing holds, and expiry reporting for
manual holds. `shipyard:no-auto-merge` keeps its own `hold-condition:` lines
and `shipyard advance --release-hold` (`docs/advance.md`).
