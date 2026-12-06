# Structured holds

A `shipyard:hold` label keeps a pull request out of admission until someone
removes it. A hold placed by hand depends on someone remembering to lift it,
and a forgotten one stalls the pull request with nothing on the steward row to
say why. On 2026-12-06 the Pulp lead placed and lifted about 14 of them by
hand.

A structured hold is the same label plus one marker line that names the
condition that ends it. The merge steward reads the marker on every pass and,
once the condition is true, lifts the hold or closes the pull request itself.

## Placing one

```sh
shipyard hold acme/app#123 --until merged:acme/app#120 --reason "needs the base fix first"
shipyard hold acme/app#123 --until superseded-by:acme/app#130 --reason "replaced by #130"
shipyard hold acme/app#123 --until head-changed --reason "wait for the fix push"
shipyard hold ... --dry-run
```

`shipyard hold` reads the pull request, refuses one that is not open, adds
`shipyard:hold` unless it is already there, and posts one comment carrying
the marker. Both writes go through the same GitHub client the steward uses
(the machine-global config's App). The label goes on first, so a failed
comment leaves a manual hold, which is the safe side. `head-changed` with no
SHA is filled in with the current head. `--placer` defaults to
`$SHIPYARD_CLAIM_OWNER`, else `<user>@<host>`. `--dry-run` reads the pull
request and prints what it would do; `--json` prints the report.

Labelling a pull request that already carries the label adds no label event,
so the marker then describes the existing hold.

## The marker

One line in a pull-request comment:

```text
shipyard-hold: until=<cond> reason="<text>" placer=<id>
```

- `until`, `reason` and `placer` are all required, each given once, in any
  order. Any other field makes the line malformed.
- `reason` is quoted, at most 300 characters, with no `"` and no line break.
- `placer` is 1 to 100 letters, digits or `._-/@`.

| Condition | Met when | The steward then |
|---|---|---|
| `merged:<owner/repo>#<n>` | that pull request merged | removes `shipyard:hold` |
| `superseded-by:<owner/repo>#<n>` | that pull request merged | adds `superseded` and closes this pull request |
| `head-changed:<sha>` | the head is no longer `<sha>` (7 to 40 hex digits, a prefix match) | removes `shipyard:hold` |

A target closed without merging meets nothing: `superseded-by` never closes a
pull request because its successor was abandoned.

### Which marker counts

- Only a comment by a repository owner, member or collaborator, or by the
  fleet's own App (`shipyard-local`, the login the steward already treats as
  a fleet author), counts. Any other bot's marker is ignored and named on
  the row.
- Only a marker posted no earlier than 15 minutes before the label was last
  added counts. A marker written for an earlier hold never lifts a later one:
  if the steward lifted a hold and someone labels the pull request again by
  hand, the old marker is ignored and the new hold is manual. A marker the
  steward already acted on (its audit comment predates the latest label
  event) is spent, even inside the window.
- Of the markers that count, the newest wins (by time, then comment id, then
  line order).
- A malformed marker is skipped and named on the row (`malformed`). Markers
  that do not count are named too (`ignored`).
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
- `enforce` acts, on an `--apply` pass with no autonomy clamp in force. The
  autonomy clamp lowers `enforce` to `shadow` (`structured_holds` is a group
  C knob in `shipyard autonomy status`), and a dry run never writes.

For every open pull request on the base labelled `shipyard:hold` (at most 30
per repository per pass), the pass makes one uncached GraphQL read: state,
head, labels, the last 100 comments and the last 100 label events. A
`merged:` or `superseded-by:` condition reads its target once per pass,
cached across rows, through a client scoped to the target's own repository.
Unread facts (a failed read, no label event found, a target that cannot be
read) keep the hold and record `unread`.

Under `enforce`, inside the steward's PR mutation guard:

- **Lift**: post one audit comment, then remove `shipyard:hold`.
- **Close**: post one audit comment, add `superseded`, then close the pull
  request. A close is refused, and reported, while `owner-decision` is on the
  pull request. `pr-close-guard` may refuse the close; that is reported as
  `close_failed` and never routed around.

Each audit comment names the condition, the evidence, the placer and the
reason, and carries a hidden tag (`<!-- shipyard:structured-hold act=lift
marker=<comment id> -->`). A pass that finds the tag does not post the
comment again. The first failed write stops the act, and the row reports it
(`lift_failed:<cond>` or `close_failed:<cond>`, with the error in the row's
`error`). Nothing is retried within the pass; the next pass reads again and
resumes from what is already done.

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
`not_open`, `would_lift:<cond>`, `would_close:<cond>`, `lifted:<cond>`,
`closed:<cond>`, `lift_failed:<cond>`, `close_failed:<cond>` or
`close_refused:<cond>`. `blocked_on` is unchanged
(`excluded_label:shipyard:hold`).

The m3 tick's summary line adds `holds=#<n>:<kind>[:<cond>]:<outcome>` per
held row, printed only when there is one.

## Not in this slice

`at:` and `closed:` conditions, `event:` triggers, reading `Supersedes:` from
pull-request bodies, predict-merge placing holds, and expiry reporting for
manual holds. `shipyard:no-auto-merge` keeps its own `hold-condition:` lines
and `shipyard advance --release-hold` (`docs/advance.md`).
