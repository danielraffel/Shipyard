# Shipyard scorecard: end-to-end metrics per eligible PR

Scorecard definition version: `2026-11-18.12` (`SCORECARD_VERSION` in `tools/metrics/pr_metrics.py`,
printed in every report header). A change to any definition below bumps it, so a definition change
cannot pose as an improvement. The daily loss report ([below](#daily-loss-report))
counts blocked episodes; this scorecard measures outcomes per PR. `pr_metrics.py` computes it, and
it is on only when the tick passes `--e2e-cache DIR` (the daily run does, unless
`SHIPYARD_PR_METRICS=off`).

## Cohort

- **Eligible PR.** A PR that was non-draft at some point, whose base is the repo's managed base (the
  tick's `base`, else `main`) or an integration base (`develop/*`, `release/*`), and that does not
  carry `automation` (bot release and version-bump PRs), `shipyard:unmanaged` or `superseded`. A PR
  that is still a draft is `never_ready`. The report lists how many PRs each exclusion removed.
- **Cohort day.** The UTC day the PR first became ready for review (opened non-draft, or its first
  `ready_for_review` event), not the day it merged. The cohort is every eligible PR ready that day,
  merged or not.
- **Horizon.** Every per-PR metric uses the same 48 hours from ready. A cohort day is reported only
  after its horizon closes (end of the day plus 48 hours); an open day prints as "48h horizon open:
  not reported". A day 11-18 is therefore judged on the same time as the baseline.
- Limit: the cohort lists PRs created in the window. A PR opened as a draft before the window and
  made ready inside it is not counted.

## The four metrics

| Metric | Definition |
| --- | --- |
| **North Star: autonomous merge rate** | Eligible PRs ready in the window that merged within 48h of ready with no owner action between ready and merge, over ALL eligible PRs ready in the window (a PR that never merged stays in the denominator). An owner action is a timeline event by the owner's personal account (`--owner`, default danielraffel): review, label, comment, UI merge, close. App and bot identities, and `ghapp` comments as `shipyard-local[bot]`, are not. |
| North Star outcomes | `autonomous`, `owner_action`, `unknown`, `not_merged_in_48h`. **Unknown**: an owner-identity commit with no agent trailer (`Co-Authored-By: Claude`/`Codex`, `Version-Bump:`, `Skill-Update:`, `Release:`), because agents commit under the owner's git identity; or a timeline or commit list not read in full. The unknown share is always shown; above 20% the rate prints as a range (autonomous over all, to autonomous plus unknown over all). `gh-only` is the same rate ignoring commits. |
| **Verdict proxies (mechanism, per ready PR)** | **Review rounds**: HOLD verdicts per ready PR (comments or reviews that start with `HOLD` or `verdict: HOLD`); **re-HOLD rate**: PRs with a HOLD after a repair push or `repaired:` comment over PRs with a HOLD, per PR and by size bucket (<200, 200-800, >800 changed lines). **Agent pushes**: commits after the first ready moment, one per distinct minute, split into `merge_main` (a `Merge branch 'main'` commit), `repair` (after the first HOLD or `repaired:`) and `author` (before). **Merge-queue attempts** per ready PR (`added_to_merge_queue` events) and **ejections by cause** (`removed_from_merge_queue` reasons other than `merged`). **DIRTY per 100 PRs**: PRs whose tick token held `merge_state:DIRTY`. |
| Handoff-to-merge time | Median and p90 minutes from first ready to `merged_at`. **Load-dependent context, not the verdict.** |
| **Compute per merged PR** | Verdict: gate **runs** per merged PR, and repeat runs (a run of a workflow on a sha that workflow already ran on, including a push to the base on a merge-group sha, since the queue fast-forwards the base). Runs counted: those whose `head_sha` is one of the PR's heads (its commits and force-push SHAs), its `merge_group` runs (`gh-readonly-queue/<base>/pr-<n>-...`), and pushes on its merge-group shas. `gate-cost` has no repeat-of-merge-group-sha counter; the scorecard's repeat runs come from `tools/metrics/pr_metrics.py`. Job minutes (`completed_at` minus `started_at`, split by the `self-hosted` label) are context. |
| **Correctness** | Of merged eligible PRs: a revert (a commit `Revert ...` naming the merge sha or `#<n>`) within 7 days, or a required check red on the base at the merge commit or the next push (a `base_poison` red-everywhere episode in the ticks if one began then, else check runs against the required contexts; `cancelled` is not red). Provisional while the PR is under 7 days old. **Escaped defect** (best effort): a later PR merged within 14 days whose title or body names this PR as the cause on one line (`fix ... #N`, `regression`, `broke`, `caused`, `introduced`); the detection floor is titles and bodies naming the PR only, so it is never complete. |

## Controls

**Synthetic control (every report).** `tools/metrics/synthetic_control.py` holds fifteen invented PRs, each
built to have one known outcome (autonomous, owner label, steward merge, unbound owner merge, unsigned owner
PR, never merged, reverted, red base, escaped, twice held with repair and merge-main pushes, ejected from the
queue, a gate-run fixture with repeats). `expected()` derives 67 numbers from that table with plain arithmetic
and never calls the scorecard; the real `pr_metrics.build` then runs over the same PRs, served from memory (no
GitHub read, a throwaway cache), and every number must match. The report prints one line, `CONTROL PASS` with the
count and the largest delta, or `CONTROL FAIL` with each missed number, its expected value, its value and the delta.
On a failure the report withholds every outcome number (the per-day tables, the window and baseline pooled rows,
and the per-PR rows in the JSON) and says so: an instrument that cannot reproduce numbers built into it says
nothing about live data. The live positive controls below stay as a second check on real PRs.

A zero is printed with its positive control's count. Built-in controls: fleet-handbook #124 reverted
#119 (the revert detector must find it) and #126's title names #116 (the escape detector must find
it). Pulp has two escape controls, both checked by hand against main-red traces: #12375 fixed
#12219 (Workflow lint) and #12384 fixed #12338 (the WAM link). Neither fix names the PR it fixes, so
the escape detector misses them and Pulp's escaped metric reads `withheld` until it can find them.
`DEFAULT_CONTROLS` can also pin `"owner": [pr, ...]`, PRs with a hand-verified owner action that
must read `owner_action`. PRs the ticks show as `direct_merge_refused` are counted for context only:
that stop is a ruleset config gap, not an owner action, so they can legitimately read autonomous.
A control whose PR is outside the window is "not in window" and unchecked. A control in the window
that is missed withholds only its own metric (revert: correctness; escape: escaped; owner: North
Star); every other number is still reported.

**Read everything or withhold.** PRs are read oldest cohort day first, whole days at a time, and cached. A repo
with any unread PR in its window, or a listing cut short, prints no row at all (the per-day tables, the pooled
window and baseline rows, and the per-PR rows in the JSON are empty) and says how many PRs were unread; the next
run resumes from the oldest unread day. A repo fully read is reported normally even when another repo was cut.
A repo whose read cap ran out only on later reads (compute, checks) is still labelled `partial`.

## Proofs, macOS minutes, queue wait and the acceptance check

The compute block keeps, per merged PR, runs by workflow and level (the PR's own heads, its merge group,
pushes to the base), and the minutes on jobs labelled macOS. `PROOF_WORKFLOWS` names the gate-proof workflow per
repo (Vellum: `Locked macOS GPU proof`); a repo without one shows its busiest workflows. Enqueue to merge is the
minutes from the last `added_to_merge_queue` before the merge to `merged_at`. The run list is read in slices:
the Actions API serves at most 1000 runs for one `created` range, so a busy range is halved until each part fits
(before this, Pulp and Vellum compute reads were never complete and the block was always empty).

`tools/metrics/acceptance.py --from 2026-11-14 --to 2026-11-16 --cache DIR` reads the PRs merged in a window and
compares six numbers measured by hand on 2026-11-15 (Vellum and Pulp ready-to-merge medians, Vellum PR-level and
merge-group GPU proofs per merged PR, Pulp macOS minutes per merged PR, Vellum enqueue-to-merge median) with the
scorecard's own values, within 15%. The synthetic control covers these fields too.

## Clean and slow paths

An ejection is a removal from the merge queue other than the merge itself. GitHub records a removal when a PR merges
and the REST timeline names no reason, so a removal within two minutes before `merged_at` (or one that says
`merged`) is the merge, not an ejection (the rule the m3 fleet-metrics parser uses). Without it every merged PR
read as ejected and as slow.

Each merged PR is `slow` when it had any HOLD, a failed run on one of its heads, an ejection from the merge queue
or a DIRTY tick; `clean` when none of these and its compute was read in full; otherwise `unknown` (a failed run
cannot be ruled out without the run list, and a successful rerun does not settle an earlier attempt), and unknown PRs are in neither path. The report gives the slow share
(slow over slow plus clean), the clean median and the slow median and p90 lead time (first ready to merge), each
with its n, and the minutes per merged PR that each cause held the slow PRs up: HOLD (each HOLD to the next push
or the merge), red (each failed head run to the next observed head update or the merge), queue (each enqueue to its removal or the
merge), runner (queued job time from the jobs' `created_at` to `started_at`) and DIRTY (not measured: the ticks
record a state, not a duration, so its cell is empty and never zero). Push endpoints come from GitHub timeline head-update events, not commit timestamps. With the timeline and commits read in full, a HOLD or failed run that no commit or push event follows ran to the merge, so its interval ends at `merged_at`. A commit event has no observation time: one listed after a HOLD, or dated after a failed run (or with no date), means the head moved at an unknown time, so that cause is unknown. A cached compute entry records each run's attempt and update time and is used only when the current run list still matches (same runs, same attempts and update times; if the run list cannot be read the entry's numbers are kept but a clean verdict is reported unknown) (a rerun keeps its run id and can turn a success into a failure), and cached job minutes are per attempt. A run whose latest update is after the merge never counts as red (a rerun after the merge cannot have delayed it), and a rerun after the merge leaves the PR's earlier outcome unknown. Job minutes of a rerun are those of its latest attempt only. Runner wait counts only runs that can precede the merge (not pushes to the base on a merge-group sha). A failed run on a PR head classifies it slow even when job timing is missing or a jobs read fails (those withhold only the job minutes). Any run with an attempt above one, failed or successful, makes the red duration and the runner wait unknown, because the list and the jobs read show only the latest attempt and earlier failures and waits are missing; a failed one still classifies the PR slow. The causes overlap and are not additive. A cause aggregate is withheld when any slow PR lacks a measured value, so an unread value is never treated as zero. The per-run jobs reads are most of a compute read; a measurement run can set `pr_metrics.READ_JOB_MINUTES = False` to classify paths from the run list alone (the runner cause is then empty and nothing is cached).
The top cause is the largest of the measured ones.

## Main-red episodes (change failure)

The detector reads the checks of every push to the base in the window (each context's latest run decides it; a push
with unfinished runs or an unread page says nothing and is skipped; an episode still open there ends `end unknown`, with no fixer and no duration, since the base may have gone green and red again unseen). Each context's latest run decides a push, so a red that a rerun on the same commit turned green is a flake, not an episode. A direct push's time is its commit date (no push time is recorded), floored at the push before it, so a fix by direct push can read as a shorter time to green. An episode starts at the first push where a
context is red that was not red before and is attributed to the PR whose merge commit that push is (a direct push,
or a first usable push that is already red, has no PR). It ends at the push where its last context turns green; that
push's PR is the fixer. `base_red` is true only when a complete, settled read of the merge commit or the next push shows a required context red; a partial read or an unfinished run leaves it unknown (excluded from the correctness rate), never red and never green. The check-run list of a push or head is read every time; its cached state is reused only while a fingerprint of that list (each run's id, state, conclusion and times) is unchanged, so a rerun or a late workflow after the first read is seen. A run still queued or running three hours after its push is stuck (GitHub keeps phantom queued runs for days): it is neither red nor green and does not hold the push open. It also says nothing about its context: an open episode in that context ends there with no fixer and no minutes to green, and the next push has no baseline. The stuck check uses the report's clock, so a replay gives the same result. A context seen on one push only (a per-version or per-event name) can never turn green again and is not tracked, unless that push is the newest one: a check new on the latest push is followed until a later push shows whether it recurs. The head's runs are read with `filter=all`, so a rerun after the merge cannot hide the run that decided it. A context that turns red (from green or absent) on a tenth or more of the pushes it appears on (judged over at least 20 pushes) is a PR gate that flaps on a merge-queue base (`review-verdict`, the reviewer `judge`), not a check a merge breaks, and is not tracked either; one sustained break that stays red for many pushes turns red once and is still followed. The report lists both kinds. A context's newest run is the one with the highest id, so a queued rerun holds its push open. Pushes are the base's first-parent chain from its tip (when the listing stops short of the tip, from the newest merged PR's merge commit in it, since a cut listing can hold a feature commit whose merge fell outside it), ordered by those links, not commit dates (a merge queue fast-forwards the base, so each commit keeps its own older date; listing a base that takes merge commits also returns every merged branch's own commits, which were never base pushes), and a PR's push time is its `merged_at`. The listing is read up to 40 pages (Pulp's main lists about 2,900 commits over 8 days, its merged branches' commits included) and starts a day before the first merge in the window, so a queue's merge commit written before its `merged_at` is still read and the first PR has a push before it. A PR is attributed only when its merge commit is a settled push right after another settled push: a merge the listing misses, an unsettled one, or one right after a skipped push has `unknown` attribution (an episode that starts right after a skipped push has no PR), never a known zero. Limits: in a cut listing (a historical window), pushes after the newest listed PR merge are not read, so an episode open there reads unresolved; a rerun on a base push more than a day old is not seen once that push's state is cached. A push's state is cached only when all its runs finished and the push is a day old, and a run counts as stuck only when both the push and the run itself are three hours old (a run with no start time yet is pending), so a rerun queued minutes ago on an old push is pending. `head red` takes each context's newest run started by `merged_at` (pending if it had not finished by then, or if a run of that context has not started at all: it may have been queued before the merge), so a rerun after the merge does not change it; an episode whose head was not red in any of its contexts and not green in all of them (pending, absent or unread) is `head unknown`, neither a change failure nor other post-merge red. The report prints counts and the raw minutes to green, with no rate and no median, plus
`head red`: episodes whose PR's own final head was red in the same context when it merged. A known-incident control
(`DEFAULT_CONTROLS[repo]["incident"] = [(escaped PR, fixer PR[, head red at merge])]`; Shipyard pins #1459, #1462 and a green head, verified against their check runs) must be found, with the head verdict when one is pinned: the report prints recall k/n, and a
miss fails the control and withholds the change-failure cells only. `base_red` and the text-matched escape stay as
they were and will be retired once the episodes are audited by hand.

## Merge-queue ejections and their cause

The REST timeline's `removed_from_merge_queue` event names no reason, so every removal read as `unknown`, including
the removal that happens when a PR merges (781 of 781 in the 2026-11-09 to 11-15 cache). For a PR with such a removal
the scorecard now asks GraphQL once (`RemovedFromMergeQueueEvent.reason`, lowercased, matched to the REST event by
time; ported from the m3 fleet-metrics parser). A reason of `merged` or `already_merged` is the merge, not an
ejection. A PR whose cause could not be read, or whose GraphQL removal names no reason, keeps `unknown`, is not cached and is read again next run. Facts cached before causes were read (version 11) are read again. The report
prints ejections, ejections per merged PR, the top cause and the unknown-cause count. GraphQL goes through `ghapp`
(the read-only reader has no GraphQL route) and counts against the read cap like any read.

`merge_queue.merge_conflict_ejections_by_day` counts observed removals by
UTC removal date. The `ahead`, `base`, and `untriaged` counts add up to the
total for the selected PR cohort.

Use `python3 tools/metrics/queue_conflict_replay.py /path/to/clone` with a JSON
array of proven admission snapshots on stdin. Each snapshot has `removed_at`,
`base`, `head`, and an ordered `ahead` array of `[PR number, head SHA]` pairs.
Place the resulting array in the metrics cache at
`OWNER__REPO/merge-conflict-replay/PR.json`. The report joins the receipt to
GitHub's `merge_conflict` removal for that PR and timestamp. The cause becomes
`merge_conflict:ahead=#N` or `merge_conflict:base`. A removal without usable
replay evidence keeps `merge_conflict`.


## HOLDs and repair rounds

A repair round is a push strictly after a HOLD and strictly before the next HOLD or the merge. The report prints, over the HOLDs of
merged PRs posted before their merge, the mean repair pushes per HOLD and the HOLDs with no push at all, next to the re-HOLD rate over the same merged PRs and HOLDs (a HOLD after a HOLD that got a repair push). A PR whose timeline or commits were not read in full has no rounds and is left out (`prs_unread`). A push's time is its commit's committer date, as for the agent-push counts (the timeline records no time for a plain push), so a fix committed before a HOLD and pushed after it counts as a push before the HOLD. When no
PR's compute was read, runs per merged PR prints `withheld (compute not read)` instead of an empty cell.

## Sample and comparison

Every rate carries a 95% Wilson interval and n. A sample is **insufficient** below 50 PRs, when the
window's interval overlaps the baseline's, or when that repo was not fully read (cap hit, read error, unread PRs or a cut-short listing; it is then labelled `partial`). Sufficiency is per repository: a fully read repo is unaffected by another repo's truncation. The report prints the
pooled window cohort beside the pooled Baseline cohort (default 2026-11-12 to 2026-11-14, closed
days only) and the baseline's day-against-day North Star rates and spread as the noise floor: a
later change smaller than that spread is no change. It makes no per-change attribution. Medians and
p90 carry only n.

## Cost

Merged PRs do not change, so a closed PR's timeline and commits, a completed run's jobs, a PR's
compute and a settled commit's check runs are each read once and kept under
`DIR/<owner>__<repo>/`; open PRs are read again each run. Generous-Corp repos read through `ghread
api`, others through `ghapp api`. `--read-cap` (default 3000) is the most reads per run across repos. Each repo is promised 100 reads and the rest
is split by how many PRs each lists in the window (the listings are read first and counted; a listing that cannot be read in full, or that hits the eight-page planning cap, counts as the median of the other repos), so a busy repo is not
starved by an equal split; a share a repo does not use flows to the repos after it. A repo that hits its share is
`truncated` and the next run resumes from the cache. Cost: Pulp's 7-day window is about 316 PRs and needs about 900 reads
on a warm cache (about 1,200 cold), and a warm Pulp read takes about 25 minutes of wall time through `ghread`, so the
daily run is slow by design. The default of 1500 split equally gave Pulp 300 reads and withheld its numbers every run. Each
report prints the read count and the `truncated` flag. A read that fails leaves a PR unread or a
field null, never zero. `--baseline FROM:TO` (default `2026-11-12:2026-11-14`, `none` to drop it).

## Baseline cohort

The baseline cohort is the PRs ready 2026-11-12 to 2026-11-14. A day closes 48 hours after it ends
(11-12 at 11-15 00:00 UTC, 11-14 at 11-17 00:00 UTC), so the first comparable later cohort day
closes 48 hours after that day. The frozen baseline is recomputed after 2026-11-17 00:05 UTC from
the cache.

The Vellum positive control for repeat runs is `tools/metrics/fixtures/vellum-gpu-runs-20261113-15.json`:
of 44 push runs of the GPU proof, 42 are on a sha a merge-group run already ran.

## Daily loss report

`tools/metrics/loss_report.py` turns the steward's per-tick JSON into a daily
account of what blocked pull requests cost. It is the one definitions table for
the loss numbers: the plan, the scorecard and the summary line use these terms.

The steward tick keeps each tick's JSON live for three days, then bundles it by
UTC day under `archive/ticks-YYYYMMDD.tar.gz` for 180 days. The report reads
both, once per file, for a window (`--since`, default `7d`). It reads no
GitHub data unless `--github DIR` names a directory of cached REST answers, and
then it still reads only that directory.

Once per UTC day the tick starts it detached (same pattern as fleet-deploy), from
the deploy clone at `origin/main`. It writes
`~/Library/Logs/shipyard-steward-tick/loss-report-YYYYMMDD.{json,md}` and one
`loss-report` line to `summary.log`. It takes its own lock, marks the day when it
starts, and exits 0 whatever happens; a failure is one `loss-report ERROR` line
and a retry the next UTC day. `SHIPYARD_LOSS_REPORT=off` turns it off.

```
python3 -I tools/metrics/loss_report.py --log-dir DIR [--since 7d] [--github CACHE] [--json-out F] [--md-out F]
```

| Term | Definition |
| --- | --- |
| Episode | One contiguous interval in which one PR head carried one `blocked_on` token. Repeated tick observations count once. A change of head or token ends it; so does a gap of more than 120 minutes between a repository's ticks (the episode is then neither cleared nor counted resolved). A repository tick that reports errors or no PR list is an unobserved interval, not an empty one: open episodes stay open across it and the window coverage drops to `partial`. |
| Class | `actionable`: `next_action.actor` is author or repair (the actors `next_action` treats as having something to do), or the actor is missing, unless the token is a wait. `normal_wait`: actor `ci`, `reviewer`, `steward`, `operator` or `nobody`, or a waiting token (`queued`, `capacity_queued`, `required_pending`, and the other steward-side waits), whatever the actor. `human_stop`: `next_action.stop`, or `excluded_label`, `direct_merge_refused`, `owner_decision`. `intentional`: `draft`. `closed_unmerged`: the PR was later closed unmerged (needs `--github`). |
| Resolved | An actionable episode that ended by a push, a same-head token change, or the PR leaving the list. |
| Agent-free resolution, upper | Resolved episodes that cleared on the same head with no `repaired:` or `dispute:` comment inside the episode, over resolved episodes. An upper bound: a rerun or label with no comment still counts. |
| Agent-free resolution, strict | The same, and the next token is a normal wait (the system moved it along). |
| Owner stops per 100 PRs | PRs with a `human_stop` episode over PRs seen, excluding closed-unmerged ones when known. Stops raised, not answered. |
| Fix push | An episode of a token that ended with a new head. |
| `review_verdict_same_head_no_push` | Actionable `required_failed` episodes naming `review-verdict` that cleared on the same head with no push. |
| `capacity_queued`, superseded | Episodes with that token; superseded counts the `excluded_label:superseded` label and, apart, rows carrying the steward's `superseded` detection. |
| `red_everywhere` | Episodes whose token, detail or decision names it. `unavailable` when it never appears in the window, since silence cannot tell "none occurred" from "not emitted". |
| Per-day series | Counted on the UTC day an episode was first seen. A day with no tick files is `null`, never `0`. |

Coverage is `available`, `partial` or `unavailable` for the window (days with
ticks, gaps, unreadable files), GitHub reads, agent work, CI compute and owner
stops answered. CI compute per episode and owner stops answered are always
`unavailable` today: tick JSON does not carry them. Elapsed time appears only as
context in the JSON; no number in the summary is a duration.

The four end-to-end per-merged-PR metrics (autonomous merge rate, handoff-to-merge time, compute, correctness) are the scorecard above.

## Selection recall report

`tools/metrics/selection_recall.py` aggregates what a repo's merge-group gate already says about test selection, so
the window number that decides whether narrowing may go live, or must be rolled back, is read rather than assembled
by hand. It is read-only and nothing calls it.

```
python3 -I tools/metrics/selection_recall.py --repo Generous-Corp/pulp --since 2026-11-11 --until 2026-11-17 \
  --workflow .github/workflows/build.yml --job macos --cache ~/.cache/shipyard-selection-recall \
  --json-out recall.json --md-out recall.md
```

Reads use the scorecard's `Reader` (cache, per-repo read cap `--read-cap`, `ghread` for Generous-Corp). It lists the
workflow's `merge_group` runs one UTC day at a time, reads each completed run's jobs (latest attempt), and for every
completed gate job reads `check-runs/{job_id}/annotations`. Annotations of a finished job are cached for good; a run's
cached jobs are read again when the run's attempt number moved.

A gate job is a completed (success or failure) job named `--job` on `--runner-class` runners (default `fleet`). The
same job name can also run on a hosted runner as the bootstrap and reuse stub, which runs no suite and emits no
notice; those, cancelled jobs and runs not yet completed are counted under `excluded`, never as unread.

Notices parsed (JSON in `message`): `affected-tests-shadow` or `shipyard-selection-shadow` (same fields:
`total`, `selected`, `select_all`, `reason`, `failed`, `failed_outside_selection`, `failed_outside_names`),
`test-receipts-shadow` (`would_skip`, `selected`, `would_skip_failed`, `would_skip_failed_names`) and
`flake-exoneration` (`tests.<name>.excused` and `reason`; the `flake-exoneration-shadow` title with
`would_exonerate` is read as well).

| Figure | Definition |
| --- | --- |
| Select-all share | Read jobs with `select_all`, over read jobs. Reasons are ranked; a leading count is folded so "1 changed file(s) no edge reads" and "2 changed file(s) ..." are one row. |
| Narrowed share, selected fraction | Read jobs without `select_all`. Selected fraction is `selected / total` per narrowed job: median and p90 (linear interpolation). |
| Failing tests in narrowed jobs | Sum of `failed` over narrowed jobs. Failures in select-all jobs are reported apart and are never misses. |
| Miss | A failing test outside the selection (`failed_outside_selection`) in a narrowed job. Listed with job id, test name and the exoneration verdict: `exonerated`, `not excused: <reason>`, or `no verdict` when the job has no exoneration notice. |
| Misses per 100 narrowed jobs | Misses over narrowed jobs, times 100. The promotion rule is 0 unexplained misses over at least 300 narrowed jobs. |
| Unexplained misses | Misses minus those whose verdict is `exonerated`, and the same per 100 narrowed jobs. This is the figure the promotion rule reads. |
| Receipts | Jobs with the notice, median `would_skip / selected`, and `would_skip_failed` (with names). |

Each notice is checked against a schema table (`SELECTION_SCHEMA`, `RECEIPTS_SCHEMA`, `EXONERATION_SCHEMAS`, which nests
`TEST_SCHEMAS` for the per-test objects: a boolean `excused` or `would_exonerate`, a string `reason`, a list of counts
`other_prs`; verdicts compare with `is True`, never truthiness): every
field is required with its exact JSON type (`select_all` a boolean, counts non-negative integers, names lists of
strings, no defaults), with `selected <= total`, `failed_outside_selection <= failed`,
`0 <= would_skip_failed <= would_skip <= selected` and no more names than their count. A failing notice is unread.

A gate job whose selection notice is missing, unparseable or invalid, whose annotations could not be read, or whose run's
jobs could not be read is unread: it is listed, and the result prints `PARTIAL`, as it does when under 95% of gate
jobs carried a selection notice, a listing was truncated or the read cap was reached.

Reproduced for Pulp, 2026-11-11 to 2026-11-17: 310 gate jobs, 309 read (one failed in `Fetch pulp-rs crates` before
the shadow ran); 195 select-all (157 "cmake changed"), 114 narrowed, selected fraction median 3.2% and p90 36.3%;
28 gate jobs with a failing test and 30 failing tests; 12 failing tests in narrowed jobs, 6 misses, 5.3 per 100
narrowed jobs, all 6 unexplained (every verdict "not excused: main evidence unread"); receipts would skip a median 0.87% of tests and one
skipped test failed.

## Billed Actions minutes

`tools/metrics/actions_cost.py` counts the hosted Actions minutes GitHub bills: only jobs on a GitHub-hosted runner in a private repository, each rounded up to a whole minute, with the OS multiplier (Linux x1, Windows x2, macOS x10) shown beside the raw figure. Self-hosted jobs, public repos, skipped and zero-second jobs are 0. `--by day|week` buckets a window, `--compare A:B C:D [--like-for-like]` prints two windows with totals, per-day rates and deltas, and `--json` writes a file to diff later. `--all-private OWNER` adds every private repo of OWNER with runs in the window (skipping `ops-quota-NNN`), `--billing-org ORG` reads GitHub's own billing report as ground truth and checks the estimate against it. Reads run at most 3 at a time, are cached per completed run, and stop with a partial marker when API headroom drops under `--floor` (default 1,000). Rerun: `python3 -I tools/metrics/actions_cost.py --repo OWNER/NAME --since 2026-11-01 --until 2026-12-01 --by week --json out.json`.

## Workflow cost report

`tools/metrics/workflow_cost.py` answers, for one repository and window, where the runner time goes and how long
jobs wait for it. It is read-only and nothing calls it; run it by hand or from a loop that wants a baseline.

```
python3 -I tools/metrics/workflow_cost.py --repo Generous-Corp/vellum --since 2026-11-11 --until 2026-11-17 \
  --events push,merge_group,pull_request --workflow "Locked macOS GPU proof" \
  --cache ~/.cache/shipyard-workflow-cost --json-out cost.json --md-out cost.md
```

Reads use the scorecard's `Reader` (`ghread` for Generous-Corp, `ghapp` otherwise), so they share its cache format
and a hard cap on calls (`--read-cap`, default 8000). Runs are listed one UTC day at a time; a day whose search
total is over the 1,000-result cap is split by time until each part fits. The jobs of a completed run are fetched
with `filter=all` (every attempt) and cached; a cache entry that has not seen a run's latest attempt is read
again. Day listings of days two or more days old are cached for 24 hours, then read again so a later re-run
shows up. A second run over the same window reads almost nothing. `--workflow` limits the report to those
workflows; the same-SHA and landing lookups still read every workflow's runs, so a filtered figure is the same
number the unfiltered report gives that workflow.

| Figure | Definition |
| --- | --- |
| Job minutes | `started_at` to `completed_at`. A skipped job, or one that never got a runner, is zero. A job is fleet when `self-hosted` is among its labels, grouped by the first label that is not generic (`macOS`, `ARM64`, `linux`, ...); otherwise hosted. |
| Queue minutes | `created_at` to `started_at` of jobs that got a runner: median, p90 (linear interpolation) and sum, per workflow and event. |
| Duplicate | A push run on `--branch` (default `main`) whose `head_sha` has a successful `merge_group` run of the same workflow path. The merge group is listed from one day before the window. |
| Short-job wait | Per fleet label: jobs that ran under 3 minutes, their count and their queue hours, next to all fleet jobs and queue hours for that label. |
| Never landed | Fleet minutes of completed `merge_group` runs whose `head_sha` is not the `head_sha` of any push to the branch. Pushes are listed for 7 days after the window (or until today), so "never" means not landed within that horizon; a run still in flight is counted separately and left out. Until the horizon has passed the figure is provisional and the report says `partial`. |

`partial` is printed, with the reason, when a listing could not be read in full, a run's jobs were not read (read
cap or error), the cap was reached or a run had not finished (its unfinished jobs count zero minutes). A partial row is never zero: it shows how many runs went unread. Re-run with
the same `--cache` to finish the missing reads.

Reproduced for 2026-11-11 to 2026-11-17 (full counts, no sampling): Pulp push is 4,518 runs, 70,515 hosted minutes
and 0 fleet minutes; Vellum push is 1,096 runs, 2,952 fleet and 4,803 hosted minutes; Pulp merge-group `macos`
is 7,881 fleet minutes, 2,080 of them in groups that never landed; Vellum pull-request `sterile-consumer` is 86.9
queue hours over 2026-11-15 to 2026-11-17. The Vellum `Locked macOS GPU proof` read was partial for two runs that
were still queued.

## Proof report

`tools/metrics/proof_report.py` counts, for one repository and any UTC window, the proof jobs that ran a full
proof and those that passed without one. It is read-only and nothing calls it. It counts jobs and runs and never
estimates a saving.

```
python3 -I tools/metrics/proof_report.py --repo acme/app --workflow build.yml --proof-job macos \
  --since 2026-01-01T10:00Z --until 2026-01-02T10:00Z --json-out proof.json --md-out proof.md
```

| Figure | Definition |
| --- | --- |
| Runs | Runs of `--workflow` created in the window: pull requests for any base branch, pushes to `--branch` (default `main`) and queue entries for `--branch`. |
| Without proof job | Runs in which no attempt created the proof job. |
| Unfinished runs | Runs that had not completed. One of them can be a rerun that has yet to create its proof job. |
| Proof ran | Proof jobs that spent at least `--proof-minutes` (default 5) on a self-hosted macOS runner, whatever their result. This is a proxy: a job that failed during a long setup counts too. |
| Passed without proof | Proof jobs that succeeded in less: the job reused an earlier proof, found the change unaffected, or left the proof to the queue. |
| No result | Proof jobs that failed or were skipped or cancelled in less. |
| Contradicted reuse | One commit both passed without a proof and failed a proof that ran. Most reused results are never proved again, so zero does not show that every reuse was right. |

The report counts the proof jobs it can see, reruns included, so one run can add several. It does not read attempt
records: an attempt that created no proof job, because it failed at startup or has not started, is not counted.
`partial` lists what was not read in full. A run with unread jobs counts as unread, and its Mac hours are missing. An
unread run listing leaves all figures of its event out: `null` in the JSON and "not read" in the table. Either one
leaves contradicted reuse out.

## Queue report

`tools/metrics/queue_report.py` says, for one repository and any UTC window, what the merge queue did with failed
entries, and what landed or was admitted while a check was red. It is read-only and nothing calls it.

```
python3 -I tools/metrics/queue_report.py --repo acme/app --workflow build.yml --proof-job macos \
  --since 2026-01-01T10:00Z --until 2026-01-02T10:00Z --json-out queue.json --md-out queue.md
```

| Figure | Definition |
| --- | --- |
| Failed entry | A merge-group commit for `--branch` on which a run of any workflow failed, in any attempt. |
| Culprit | The lowest pull request in an unbroken chain of queue entries that failed at the same workflow, job and step. An entry that got past the step, at once or on a rerun, ends the chain; a green job that skipped the step did not. A cancelled entry belongs to it when another entry of the same revision failed that way. An entry that landed is not a culprit. Entries built up to 6 hours before the window are read, so that the start of the window does not move the culprit. |
| Cause unknown | A failed entry with unread jobs or an unread pull request, one whose workflow failed without starting a job and was not followed by an attempt with a green job, one whose newest attempt ended without the job that had failed, or one above an entry that is unread or shows neither a pass nor the same failure. It names no culprit for that failure. An entry that landed or passed on a rerun keeps that outcome, and counts here only when its jobs or its pull request were not read. |
| Flagged | A check run on the culprit's own head was red when it entered the queue: at all, some or none of its admissions that led to a failed entry. Checks that finished later do not count. `--ignore-check` leaves a check out. An unread head is unknown, not unflagged. |
| Landed with own proof red or unfinished | The entry's commit is on the branch, and when it merged its own proof job had failed, or was cancelled or still running. Unknown when the workflow had been rerun without that job. Another queue check counts in the same way: only when it was red by then. The report does not check which later entry landed it. |
| Approval to merge | First approval marker for the merged head to the merge. The report reads the marker and does not check who signed it. Not read when a landed pull request could not be read. |

`--branch` (default `main`) picks the queue. Commit statuses are not read, only check runs. `partial` lists everything
that was not read in full. Those counts are incomplete, never zero, and a figure that needs an unread listing is
`null` in the JSON and "not read" in the table.
