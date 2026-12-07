# Stall classifier

The steward tick runs `tools/metrics/stall_classifier.py` after each repository
observation. It reads the exact tick JSON and optional local repair ledgers, so it
never checks out or executes pull request code and never writes GitHub. It emits
one JSON row per stalled open non-draft pull request with its class, owner, start
time, age and next action, and appends a compact `stalls=<class>:<count>,...`
census to `summary.log`.

The classes are `quarantine_probe_false_positive`, `quarantine_long`,
`repair_abandoned`, `hold_unnoticed`, `red_ci_unowned`, `hold_loop` and
`stack_base_merged`. Every action is shadow by default. Set the corresponding
`SHIPYARD_STALL_CLASSIFIER_<CLASS>=apply` key only when the local repair lane is
ready; apply mode records a structured dispatch in the classifier state ledger.
The pass never arms, enqueues, merges, approves or posts a verdict.

Run the replay and negative-control suite with:

```sh
python3 -I tools/metrics/test_stall_classifier.py
```
