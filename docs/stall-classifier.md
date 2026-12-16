# Stall classifier

The steward tick runs `tools/metrics/stall_classifier.py` after each repository
observation. It reads the exact tick JSON and optional local repair ledgers, so it
never checks out or executes pull request code and never writes GitHub. It emits
one JSON row per stalled open non-draft pull request with its class, owner, start
time, age and next action, and appends a compact `stalls=<class>:<count>,...`
census to `summary.log`.

The classes are `quarantine_probe_false_positive`, `quarantine_long`,
`repair_abandoned`, `hold_unnoticed`, `red_ci_unowned`, `hold_loop`,
`stack_base_merged`, `ownerless`, `awaiting_land`, `draft_stale` and `tiebreak_unruled`. A
`tiebreak_unruled` row is a TIEBREAK-REQUEST (posted by the fleet bot, reviewer or repair lane) that no adversary
recorded adversary ruling has answered for 2 hours (relay-only: it never writes a repair dispatch, and it is reported in addition to the PR's own stall class); the steward census supplies it as `unruled_tiebreaks`, the row names the
ids and the wait, and its relay message is throttled like the ownerless one. An ownerless row is a non-draft
with no live repair claim and no usable recent owner activity. When the steward's
`next_action.actor` is `ci`, `steward` or `nobody` and no `review-verdict` is pending,
the PR is waiting on the system (checks running, admitted or queued), so it is
`awaiting_land`: counted in the census, never paged. A draft that meets
the same test after 72 hours is `draft_stale`: counted in the census, never paged.
Other rows use six hours and require two hours without a push, verdict or claim
transition. `superseded`, `owner-decision`, `parked`, `PARKED/*` and `shipyard:hold`
labels are excluded. Every action is shadow by default. Set the corresponding
`SHIPYARD_STALL_CLASSIFIER_<CLASS>=apply` key only when the local repair lane is
ready; apply mode records a structured dispatch in the classifier state ledger.
An unreadable push, verdict or claim timestamp suppresses the row instead of
reading as stale. Ownerless notices use the existing cmux relay target path and
are throttled to one message per pull request every six hours (a new head does
not reset it); the throttle clock starts only after a delivered notice. The pass never arms, enqueues,
merges, approves, comments on a pull request or posts a verdict.

Run the replay and negative-control suite with:

```sh
python3 tools/metrics/test_stall_classifier.py
```
