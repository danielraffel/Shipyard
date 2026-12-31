# Push claim fence

A repair lane announces work on a pull request with a comment line:

```text
repair-claim: <owner> [(<note>)] until <UTC time>
```

The fence refuses a push to that pull request's branch while another owner's
claim is live, so two sessions do not repair the same pull request at once. A
repair lane's claim binds only other repair lanes: the pull request's owner
pushes past it ([below](#a-repair-lanes-claim-gives-way-to-the-owner)).

## Off by default

Ordinary pushes opt in with `SHIPYARD_CLAIM_FENCE=on`. Repair lanes always check
live claims and [hold labels](#held-pull-requests), and refuse a push when either
read fails. Other sessions read nothing when the switch is unset or off.
Turn on the optional fence in this order:

1. The lanes export `SHIPYARD_CLAIM_OWNER` set to the name they write in their
   own `repair-claim:` lines (fleet-pass posts `repair-claim: $SIGNER/$TAG`).
   Without it (and with no worktree claim record), a repair lane ranks as a
   pusher that is not a repair lane: it passes every repair lane's claim, its
   own included, with a warning that its owner export is missing. A lane under
   any other signer is refused by its own claim.
2. The lanes post a `repair-claim-taken:` (`shipyard claim take`) before they
   repair a STEWARD-ESCALATED or OWNER-EXCLUSION-LAPSED entry, which the brief
   tells them to repair over an owner's live claim.
3. Hosts set `SHIPYARD_CLAIM_FENCE=on`.

`SHIPYARD_CLAIM_FENCE` is an owner and incident switch. Agents never set it,
the same rule as `GHAPP_ALLOW_*`; a refused agent takes the claim instead.
The refusal text names no switch.

## Held pull requests

Repair lanes check claims and hold labels whether or not the switch is on.
A repair lane never claims or
pushes a pull request that carries a fleet hold label: any label
`excluded_admission_label` in `src/merge_steward.rs` matches, the same set that
denies admission (`owner-decision`, `superseded`, `PARKED/<platform>`, and the
`HOLD_LABELS` in `src/pr_watch/flags.rs`: `shipyard:hold` and
`shipyard:no-auto-merge`; any case). A session is a repair lane when its claim owner
(`SHIPYARD_CLAIM_OWNER`, or `shipyard claim post --owner`) names a signer in
`REPAIR_LANE_SIGNERS`: `repair-lane` or `drain-operator`, the signers
fleet-pass runs those passes as.

- `shipyard claim post` and `shipyard claim take` refuse a repair lane's claim
  on a held pull request.
- `shipyard claim check-push` (the hook, or the explicit call) and the
  `shipyard pr`/`ship` push read the labels of each pushed branch's open pull
  request right before the push. A label added after the lane claimed the pull
  request still stops it:

  ```text
  claim-fence: hold-label: refusing repair-lane push by repair-lane/repair to <repo> <branch>: pull request #<n> carries `shipyard:hold`, a deliberate hold only its owner pushes to.
  claim-fence: hold-label: do not push; release this lane's claim (...) with the reason `shipyard:hold`, and take the next entry.
  ```

  The hook posts nothing. The text names `shipyard claim release` when this
  worktree recorded the claim, or `repair-claim-released: <owner>` otherwise;
  a claim left alone expires at its own time.
- It fails closed for a repair lane. Each of these refuses its push:
  - the pull request or its labels cannot be read;
  - the remote URL is not recognised as GitHub (an SSH host alias, say): a
    repair lane only pushes to GitHub, so it pushes to the GitHub URL instead;
  - in Shipyard's `.githooks/pre-push`, `shipyard` is not on PATH, or `claim
    check-push` exits with anything but 0 or 1 (an older CLI, a usage error).

  Repair pushes fail closed on both claims and deliberate holds. While the
  shared App read budget is drained, repair and operator lanes retain their
  work and wait for an authoritative read.

This is a convention check, not a boundary. It keys on the owner name the lane
exports, so an unset `SHIPYARD_CLAIM_OWNER`, another signer, or `git push
--no-verify` skips it. It also has no notion of who owns the pull request: a
`repair-lane` or `drain-operator` session is refused on a held pull request
even when it wrote that pull request.

Every other session (the pull request's owner included) is not checked for
labels, and with the switch off reads nothing; a remote that is not GitHub
prints `claim-fence: <url> is not a GitHub remote; not checked` (for `shipyard
pr`/`ship` too) and the push goes ahead. The steward also refuses a held
pull request admission and reports it as `excluded_label:<label>`, never as a
repair-lane token ([automated draining](automated-draining.md)).

## A repair lane's claim gives way to the owner

A repair lane helps a pull request and never outranks its owner. When the live
claim belongs to a repair lane (its owner names a signer in
`REPAIR_LANE_SIGNERS`, `repair-lane` or `drain-operator`) and the pusher is not
a repair lane, the push goes ahead with a note:

```text
claim-fence: a pusher that is not a repair lane supersedes repair-lane claim repair-lane/repair on <repo>#<n> until <time> (comment <id>): a repair lane never outranks a pull request's owner, so the push goes ahead. The claim stays until the lane releases it or it expires; the lane's next push must start from the moved head.
```

The pusher is never checked to be the owner, only not to be a repair lane.
When `SHIPYARD_CLAIM_OWNER` is unset, the note adds:

```text
claim-fence: SHIPYARD_CLAIM_OWNER is unset. If you are a repair lane, your owner export is missing: do not push.
```

This applies to `claim check-push` and to the `shipyard pr`/`ship` push, which
share one decision. Before it, the owner lanes of Generous-Corp/pulp#13127 and
#13146 were refused their own pushes, could not take the claim under their
permission policy, and waited about 45 minutes for the claim to expire.

The pusher ranks as a repair lane when `SHIPYARD_CLAIM_OWNER` names a repair
signer, or when this worktree holds a claim record (`shipyard claim post`)
under one; every other pusher is not. So:

| Live claim by | Pusher | Push |
|---|---|---|
| a repair lane | not a repair lane (owner lane, human, `SHIPYARD_CLAIM_OWNER` unset) | allowed, with the note |
| a repair lane | another repair lane | refused, as before |
| anyone else | anyone but that owner | refused, as before |

A claim a repair lane took from an owner (`repair-claim-taken:`, the
STEWARD-ESCALATED case) is the lane's claim, so it gives way too. With a
repair-lane claim and another owner's claim both live, the other claim still
refuses, and no note is printed. The hold-label check above is unchanged: a
repair lane is refused on a held pull request whoever holds the claim.

Nothing is posted for the lane. The fence runs before the push lands, so a
release posted then could end a claim for a push that never happens, and the
only release that cannot end another session's claim of the same name is the
one `shipyard claim release` posts from the lane's own worktree. The still-live
claim also keeps other repair lanes off the pull request while the owner
pushes. The lane finds out from git: its next push from the old head is
rejected as non-fast-forward until it fetches the owner's head. Its claim ends
at its own time or when it releases it.

That rejection is a safe failure only while the lane does not force-push, and
posting no release relies on it. Not force-pushing is a brief rule, not an
enforced one: fleet-pass's deny list blocks `git push --no-verify` and `git
push -n` but not `--force`, `-f`, `--force-with-lease` or a `+refspec`.

### Why not match the pull request's owner marker

Matching the `<!-- shipyard-owner: ... -->` body marker to this session would
let only the recorded owner through. It is not used:

- the marker is an address for notifications, not an authority
  (`src/owner_registry.rs`), and a later `shipyard pr` push rewrites it, so a
  repair lane's own push can move the marker to the lane and lock the owner
  out again;
- a pull request opened with `ghapp pr create` has no marker;
- a Claude session id is shared by every teammate of one team;
- it costs one more GraphQL read inside the 15-second deadline.

### What this trusts

Any session that is not a repair lane, not only the pull request's true owner,
can now push past a repair lane's claim. That relaxes only a lock an automated
helper holds; it grants no admission, approval or merge, and claims by any
other owner stay exclusive. It keys on the owner name a session exports, like
the rest of the fence, so it is coordination, not a boundary.

An unset `SHIPYARD_CLAIM_OWNER` used to be the least privileged identity, refused
by every live claim. It now outranks a repair lane. Exclusion between repair
lanes therefore rests on fleet-pass exporting `SHIPYARD_CLAIM_OWNER`
(`$SIGNER/$TAG`): fleet-pass posts its claims as raw comments, so its lanes
have no worktree claim record to fall back on. A lane that drops the export
passes another lane's claim where it was refused before; the note's warning is
the only trace.

Pulp's pre-push hook reads claims with its own `tools/scripts/prepush_claim_check.py`,
not `shipyard claim check-push`, so it needs the same rule in its own pull
request before Pulp owner pushes pass a repair-lane claim.

## What is fenced

| Path | Fenced | How |
|---|---|---|
| `shipyard pr` / `shipyard ship` push | yes | checked in process before the push |
| `git push` in a repository whose pre-push hook calls `shipyard claim check-push "$1" "$2"` with the hook's stdin, and whose clone sets `core.hooksPath` | yes | the hook exits 1 on a refusal ([every worktree](#making-a-repositorys-hook-run-in-every-worktree)) |
| `shipyard claim check-push origin <url> --branch <b> && git push ...` | yes | [without a hook](#checking-before-a-push-without-a-hook) |
| Shipyard's own `.githooks/pre-push` | yes | it carries the hook line |
| `git push` in a repository whose hook does not (Pulp and Vellum until their own PRs add it) | no | |
| `git push --no-verify` | no | git skips the hook |

Agent git pushes over SSH with the owner's key, never through the fleet App, so
no `ghapp` guard or server-side rule sees a push. The fence is a client-side
coordination check, not a security boundary: every claim comment posts as the
same App, so an owner is only a name.

`shipyard pr` checks before starting the push. The repository's pre-push hook
reads claims again, even when the local head has not changed. A remote claim
can change while gates run. The old `SHIPYARD_CLAIM_FENCE_DONE` marker is ignored.

## Making a repository's hook run, in every worktree

A pre-push hook fences a push only when git runs it. For a repository that
opts in (Vellum and Pulp in their own pull requests):

1. Its `.githooks/pre-push` calls the fence before its other gates, passing the
   hook's stdin through:

   ```sh
   push_refs=""
   [ -t 0 ] || push_refs="$(cat)"
   case "$(printf '%s' "${SHIPYARD_CLAIM_OWNER:-}" | cut -d/ -f1 | tr -d '[:space:]' | tr '[:upper:]' '[:lower:]')" in
       repair-lane|drain-operator) repair_lane=1 ;; *) repair_lane=0 ;;
   esac
   if command -v shipyard >/dev/null 2>&1; then
       printf '%s\n' "$push_refs" | shipyard claim check-push "${1:-}" "${2:-}"
       status=$?
       case $status in
           0) ;;
           1) exit 1 ;;
           *) [ "$repair_lane" != 1 ] || { echo "claim-fence: hold-label: check-push could not run (exit $status); a repair lane does not push" >&2; exit 1; }
              [ "${SHIPYARD_CLAIM_FENCE:-}" != on ] || echo "claim-fence: could not run; pushing without the check" >&2 ;;
       esac
   elif [ "$repair_lane" = 1 ]; then
       echo "claim-fence: hold-label: shipyard is not on PATH; a repair lane does not push" >&2; exit 1
   elif [ "${SHIPYARD_CLAIM_FENCE:-}" = on ]; then
       echo "claim-fence: shipyard is not on PATH; pushing without the check" >&2
   fi
   ```

   A hook that reads stdin for its own purposes must use `$push_refs`
   afterwards, since stdin can be read once.
2. The clone sets `core.hooksPath` to the relative path `.githooks`, once:
   `git config core.hooksPath .githooks` (Shipyard's `scripts/install-githooks.sh`
   does exactly this). It is stored in the clone's shared `.git/config`, so every
   worktree of that clone, including a lane worktree added later with
   `git worktree add`, runs the hook from its own checkout's `.githooks/`. Git
   resolves a relative `core.hooksPath` against the worktree being pushed from.

It does not cover:

- a branch checked out from before the hook gained the fence line (the hook
  runs from the worktree's own checkout);
- a clone where `core.hooksPath` was never set (git's default `.git/hooks` has
  no such hook), or where a worktree's own `config.worktree` sets a different
  `core.hooksPath` (`shipyard claim post` turns on `extensions.worktreeConfig`
  but writes only its claim record there);
- `git push --no-verify`.

Check a worktree with `git config core.hooksPath` (expect `.githooks`) and
`test -x .githooks/pre-push`.

## Checking before a push, without a hook

A lane that pushes with raw `git push` can call the fence itself first:

```sh
shipyard claim check-push origin "$(git remote get-url origin)" --branch "$BRANCH" && git push origin "$BRANCH"
```

`--branch` (repeatable) replaces the hook's stdin. Exit 1 is a refusal; exit 0
covers allowed, off, and GitHub unreadable (the last prints why).

## What passes without a check

With the fence on, each of these lets the push through and prints why:
GitHub unreadable within the deadline, a remote URL that is not GitHub
(`claim-fence: <url> is not a GitHub remote; not checked`; an SSH host alias
or a typo lands here), a
`shipyard` that predates `claim check-push`, and no `shipyard` on PATH (the
hook prints that one). With the optional fence off, ordinary pushes are silent. Repair pushes still read claims.

## How a claim is read

The comments on each open pull request whose head is the pushed branch are read
oldest first. Only a trusted author counts (repository owner, member,
collaborator, or a bot). Per line:

- `repair-claim: <owner> [(<note>)] until <time>` claims for `<owner>`.
- `repair-claim-released: <owner>` ends that owner's earlier claim; a bare
  `repair-claim-released:` ends every earlier claim (as fleet-handbook's
  `repair_preclaim.py` reads it).
- `repair-claim-taken: <new> from <old> reason=...` moves the old owner's
  earlier claim, with its expiry, to the new owner.

A claim posted after a release or a take is live again.

The time is read in every spelling `repair_preclaim.py` reads, plus a few:
`2026-11-16T22:00Z`, a space instead of the `T`, optional seconds, a `Z`,
` UTC` or `+HH:MM` suffix or none (read as UTC), and a trailing period. One
difference remains on preclaim's side: it does not read a claim with a
`(<note>)`, which this does (the Generous-Corp/vellum#462 claim had one).

A time that reads as none of these does not block forever: for the fence it
ends four hours after its comment was posted, and the fence prints a warning
naming the comment. `shipyard advance` keeps its earlier rule, live with no
end, because a retrigger over a live claim is the riskier mistake there.

`ghapp` refuses to post a comment with a `repair-claim:` line that has no
owner or no readable time, such as `repair-claim: 60 min for findings 1 and 2`,
and prints the form to use. Nothing would read that claim, and a second repair
would start. A line inside a code block is left alone.

This grammar has one parser, `crate::work_claim`. The relay, `shipyard
advance` and the fence all read claims through it, and all three honour
releases and takes.

## Who you are

A session normally proves a claim is its own with the claim proof held by its
worktree. The legacy name-only exceptions below apply only to claims without
a proof.

### Post the claim with `shipyard claim post` (any session)

```sh
shipyard claim post --pr 462 --owner lane-a --until 2h      # or --until 2026-11-27T22:00Z
# ... repair, then push as usual; the fence counts that claim as yours
shipyard claim release --pr 462
```

`post` makes a fresh 32-byte secret, posts the claim and its SHA-256 proof line
through `ghapp`, checks the posted body, and writes the secret with mode 0600
under this worktree's own git directory. The claim record remains in this
worktree's `config.worktree`:

```text
<!-- repair-claim-proof: sha256:<64 hex> -->
```

```text
shipyard.claim.<owner>/<repo>#<pr>.record = <owner> <until> <comment-id>
```

The slug is lowercase. Git splits a config name at its first and last dot, so
the trailing `.record` is what makes it a valid name; a repository name with
dots still reads back.

`post` refuses while another owner holds a live claim on the pull request
(take it instead), refuses an `--until` in the past or more than 24h away, and
takes `--owner` only as `name` or `name/tag` of letters, digits and `._-`, the
grammar Pulp's `prepush_claim_check.py` reads. The time is always written with
seconds and a `Z`, which both checkers read; Pulp reads `+00:00` as an
unreadable time, which it counts as live for ever. Posting again under the
same owner renews the claim and replaces the proof and record together. The
secret is never printed or put in shared config. It is stored before the
comment is posted, beside any earlier secret, so a post whose answer is lost can
still be proven. `post` refuses while another worktree holds a claim with a
proof, also under the same owner name.

For a proof-bearing claim, the fence counts it as yours when:

- the pull request is the open one whose head is the pushed branch;
- a trusted comment holds a live claim: not expired, released, or taken by
  another owner since; and
- the proof file for this repository and pull request in this worktree hashes
  to the comment's 64-hex digest. A missing or outdated record does not
  invalidate that proof. A missing, malformed or duplicated proof line never
  matches, and an exported owner name cannot replace it.

A later claim, pending claim, or take by the same owner without a proof keeps
the earlier proof while the earlier claim is live at that comment's time. A
release, take by another owner, or expiry ends that inheritance.

Claims without a proof remain compatible with older clients and the fleet
runner. Until `2027-01-11T00:00:00Z`, an exported owner name can match such a
claim and the fence prints that it should be posted with `shipyard claim post`.
After that time, only repair-lane signers retain the exported-name behavior;
an exact worktree record still matches a legacy claim without a proof.

Every other live claim on the pull request still refuses the push (a repair
lane's gives way to a pusher that is not one). A record that matches no live
claim prints a note and counts for nothing. A legacy claim may also be matched
by a record in this worktree's `config.worktree` naming that exact live comment;
records from shared or global config do not count.

`release` reads the pull request first. It posts `repair-claim-released:
<owner>` only while the record's comment still holds the claim; a stale record
(expired, released, taken, or the name claimed again by another session) posts
nothing, since a release by name would end that other session's claim. Either
way it removes the record and the proof file. A successful take writes a fresh
proof file and record in the taker's worktree. A failed take preserves earlier
local claim files.

A record lives as long as the worktree. A later session reusing the same
worktree inherits it until the claim expires (24h at most), so release a claim
when the work is done.

The proof is local coordination state. It does not change claim precedence,
hold labels, or the rule for sessions that are not repair lanes.

### Name the owner with `SHIPYARD_CLAIM_OWNER` (the fleet runner)

`SHIPYARD_CLAIM_OWNER` is the owner name used by the fleet runner. Before
`2027-01-11T00:00:00Z`, a live claim without a proof by that name does not
block the runner and the fence prints a reminder to post it with
`shipyard claim post`. After the cutoff, only repair-lane signers retain this
legacy name-only behavior. A live proof-bearing claim always needs the matching
worktree proof, regardless of the exported name. A live claim by another owner
who is not a repair lane refuses the push, and a repair lane's claim gives way
with a note ([above](#a-repair-lanes-claim-gives-way-to-the-owner)). The fleet
runner exports it; other sessions post their claim instead.

The owner is not inferred from the session: no environment variable carries an
agent's team name or cmux tab title (cmux exports only UUIDs, and its title
needs a socket call), and the Claude session id is shared by every teammate of
one team, so matching it would let a teammate pass its lead's claim.

## Taking a claim

The refusal gives these choices in order:

```text
claim-fence: comment on the pull request and wait for the holder; or push again after <end time>; if the holder is gone, take it over with `shipyard claim take --repo <repo> --pr <n> --from <owner> --reason "..."`, then push again (owner names can collide).
```

`shipyard claim take` needs `SHIPYARD_CLAIM_OWNER`, checks that `<owner>` holds
a live claim, posts `repair-claim-taken: <you> from <owner> reason=...` and a
SHA-256 proof line through `ghapp`, checks the posted body, and stores the
secret and record in the taker's worktree. Push again afterwards; the fence
then reads the claim as yours even after the legacy cutoff.

## When GitHub cannot be read

The whole check has one 15-second deadline. Each read gets what is left of it;
a failed read is retried once, two seconds later, if time remains. A `ghread`
timeout is not retried through `ghapp`. Past the deadline, or after the retry
fails, an ordinary push prints `claim-fence: could not read claims (<reason>);
pushing without the check` and proceeds. A repair push refuses with
`claim-fence: cannot verify live repair claims (<reason>); repair push refused`.
The repair lane must retain its commit until GitHub can establish ownership.

Reads go through `ghapp` for `danielraffel/*` and `ghread` elsewhere (`ghapp`
when `ghread` is missing or does not serve the repository). A branch with no
open pull request is not fenced, so the first push of a new branch is one read.

## Keeping a repair that cannot be pushed

A lane that has a committed repair and cannot push it keeps the commit instead
of dropping it with its worktree:

```sh
# in the worktree that holds the commit
shipyard claim keep --repo OWNER/REPO --pr 929 --base-head <PR head the repair started from> \
  --blocker push-check --gate "97 tests and autoreview passed"
```

`keep` writes a git bundle and a record under `<state-dir>/kept-repairs/`, both
synced to disk, and only then comments on the pull request. A failed comment
does not lose the commit. It refuses a commit that does not descend from
`--base-head`, and keeps nothing when `HEAD` is that head.

The bundle holds the pull request's own commits and what the repair merged; `keep`
fetches the files that the clone lacks. It leaves out what the pull request's head
already shared with the default branch, and `resume` and `retry` fetch that from there:
that branch must refuse force pushes and deletion. When GitHub does not answer it leaves
out nothing. A clone that lacks files is then refused: keep the worktree and try later.

| `--blocker` | Means | What happens next |
|---|---|---|
| `push-check` | every gate and the review receipt passed at this commit, and only a check before the push could not be read | `shipyard claim retry` pushes it, or a lane resumes it |
| `needs-receipt`, `needs-host` | a gate is still missing | the next repair lane resumes it |

`shipyard claim retry` pushes a `push-check` commit when all of these hold, and
otherwise keeps it and tries again after 5 minutes, then up to an hour:

- the pull request is open, is not a draft, its branch is in this repository,
  and its head is still `--base-head`. The push is a fast-forward from a fresh
  repository. It carries a lease on that head, so git refuses it if the branch
  moved or was deleted in the meantime;
- the repository tracks no `.githooks/pre-push` or `.husky/pre-push`. A push
  from the host would not run that hook, so a commit in such a repository
  (Shipyard, Vellum, Pulp) waits for a lane;
- the head is not approved, or a required check other than `review-verdict` is
  red. A push would void the approval. A green `review-verdict` approves it, and
  so does the newest exact-head verdict in a comment or review of a trusted
  author, which is all a repository without that job has. There, a head that is
  a merge on top of an approved commit is left alone too: the approval may have
  carried over. So is one approved by a reviewer the fleet does not know. The
  author's own verdict is ignored, unless it is the shared App. When an approval follows a HOLD on the same head, the merge gate
  refuses the head, so the pull request gets a comment that it needs a new one.
  Each check counts by
  its newest result over check runs and statuses. If any of this cannot be read
  or told, nothing is pushed. It is checked again right before the push;
- the claim fence allows it, judged as a repair lane: a live claim by anyone
  else, a hold label or an unreadable answer stops it.

Only then does it claim the pull request, for 10 minutes, and push. When git
reports an error it reads the branch: if the commit is there, the push counts as
done; if not, the claim is released; if the branch cannot be read, it says
nothing and the next pass looks again. Every push is claimed anew. They are
5, 15 and 45 minutes apart. After four that did not land, the comment
says that this host has stopped trying, and the commit waits for a repair lane.

GitHub's `Branch not protected` 404 is an answer: the branch has no classic
protection, and its rulesets are the whole list of required checks. Any other
error, another 404 included, is a failed read.

When the pull request head has moved, nothing is pushed. The repair has to be
merged and tested again by a lane. The comment `keep` posted already says how to
recover it, so `retry` adds none.

The comment names the owner `repair-lane/kept`, which no lane uses, so the
release a lane or its runner posts after the pass does not end it. It holds a
pending head for 5 minutes and no claim. It quotes at most 200 characters of
`--gate`, as code; the record has the whole text. It names the head the repair
was made on: when the pull request has another head, the repair is based on an
older one and cannot be pushed as it is.

The steward's `next_action`, `shipyard wait pr` and the relay read that comment.
At the head the repair was made on they name the commit, its blocker and
`shipyard claim resume`. At another head they say that the commit was overtaken
and that the next repair starts from the current head.

```sh
shipyard claim kept --repo OWNER/REPO --pr 929   # JSON; exit 0 kept, 1 nothing kept, 2 a record is unreadable
shipyard claim kept --repo OWNER/REPO --pr 929 --apply   # end records the pull request no longer needs
shipyard claim resume --pr 929                   # in the new lane's worktree: fast-forward to the kept commit
shipyard claim drop --pr 929                     # nobody wants it: release repair-lane/kept, delete the bundles
```

A plain `claim kept` only reads. It does not change records, stored copies,
comments, or files. A commit the pull request already contains is not counted
as kept; stderr gives the number of records that could be ended and says that
`--apply` ends them. The JSON fields and exit codes are the same with or without
`--apply`.

A record ends when `claim kept --apply` or `claim retry` finds that the pull request
contains the commit, has merged, or has been closed for 30 days: it posts
`repair-claim-released: repair-lane/kept`, deletes the bundle and stops listing
it. A pull request that GitHub cannot answer for still counts as kept. Each listed
row has `pull_request_head`, and `overtaken`, which is true when that is not the
record's `base_head`; both are missing when GitHub did not answer. The mark
deletes nothing. `claim keep`
ends the earlier commits that the new one contains, when its bundle needs no more from
GitHub. Only the one started last is announced and retried; the next follows it.

What the runner that owns the lanes has to do:

1. Run `claim keep` in each lane worktree before it deletes the lane's
   directory. The runner does this, not the lane: a sandboxed lane cannot write
   the state directory. It passes `push-check` only when the lane's receipt
   exists for that commit and the late check is what failed.
2. Give `claim resume` to the next lane when `claim kept` finds a commit.
3. Not mark a pull request `owner needed` unless `claim kept` exits 1.

### Finishing a kept repair on a gate host

Most kept commits need only the gates, on a host that can run them. `claim can-finish`
says whether a gate host may do that for one commit now. Copy one row of `shipyard claim
kept` and the bundle it names to the gate host, then:

```sh
shipyard claim can-finish --policy finish.toml --record row.json --bundle repair.bundle
```

```toml
repository = "OWNER/REPO"
clone_dir = "/path/to/a/clone/only/this/command/uses"   # made when it is missing
gate = ["/path/to/run-the-gates", "origin/main"]
review = ["/path/to/run-the-review"]    # for needs-receipt; exits 0 without a finding
sensitive_paths = ["tools/gates*"]
review_minutes = 60
gate_minutes = 180
push_minutes = 60
```

It posts and pushes nothing. It exits 0 when the commit is checked out in the clone, on
the pull request's branch name, ready for its gates.

The clone is reused, and every run first gives it the git settings of a new clone. Do not
keep settings or files there.

It exits 3 when it cannot begin now:

- the bundle does not match the record's checksum, or the commit is not on top of
  the recorded head;
- the pull request is not open, is a draft, has another head than the recorded one,
  has an approved head, a hold label or somebody else's live claim, or one of these
  cannot be read;
- the tracked pre-push hook is not executable, because git would skip it;
- another run uses the clone.

It exits 1 when the commit is for a repair lane. The JSON line on stdout has the code
and the detail:

| Code | Reason |
|---|---|
| `sensitive` | the repair changes a hook, a workflow or one of `sensitive_paths`; what it merged from the base branch does not count |
| `too-large` | the whole pull request is over `[pr.size]` |
| `no-review` | the commit needs a review, and the policy has no command for one |

## Naming the session

`ghapp`'s `verdict-session-stamp` guard stamps a comment with a
`repair-claim-taken:` line with this session, above its last non-blank line, so
a take names who took the claim.

Every issue and pull-request comment written through `ghapp`, including
`repair-claim:`, `repair-claim-released:`, `repair-claim-taken:` and
`repaired:` comments, carries this hidden marker:

```text
<!-- shipyard-identity: agent=<name> session=<id> host=<host> provider=<claude|codex> -->
```

Missing or failed stamping refuses the comment write. The marker uses
`SHIPYARD_AGENT_ID`, `SHIPYARD_STAMP_SESSION_ID` (then the client session
variables), the short hostname and the inferred client provider. Missing agent
identity is recorded as `unknown`, and missing session identity as
`unattributed`.

Agent-created commits carry an `Agent-Identity:` trailer from the installed
`.githooks/prepare-commit-msg` hook. The hook leaves human commits without an
identity environment unchanged. The trailer names the session that prepared
the commit, not who pushed it: another session can push the same commit. The
fence therefore reports the head commit's trailer only as "head commit
metadata", read from the final trailer paragraph in the canonical form, and
only after every claim decision for the push is made, so those optional reads
never spend the time a later ref's check needs.

The fence displays a claim's identity marker when it appears once in
canonical form on its own line, GitHub reports equal creation and update
timestamps, and the author has type `Bot` and login `shipyard-local[bot]` or
`shipyard-review[bot]`. GitHub timestamps have one-second resolution, so
the display labels the marker as unverified comment text. Other markers
are treated as unknown. Comment writes require a versioned (`V3`)
stamper response carrying the marker.

## Rollback

Unset `SHIPYARD_CLAIM_FENCE` to disable the optional fence for ordinary pushes.
Repair lanes still require readable claims and hold labels.
