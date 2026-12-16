# Test action keys

Run `shipyard test explain UNIT --units units.json` to inspect a shadow key.
`--json` emits compact JSON. Pass that output to a later run with `--against`
to see which command fields, files, or platform properties changed.

Shipyard reads `.shipyard/test.toml` and its `derivation_paths` from the locally
fetched protected `origin/main` commit. Keep the ref current before comparing.
A changed policy or derivation file reports `run` with `policy-changed`.
The `[[units]]` tables declare `id`, `runner` (`ctest` or `command`), tracked
`inputs` globs, `build_inputs` globs, `executables`, `spawns`, `environment`
names, `platform` requirements, and `cacheable`. Set `cacheable_reason` for
units with `cacheable = false`. Use `source/` and `build/` prefixes for
executable and spawn paths. `--build-root` defaults to `build`.
Missing declared files make a unit unkeyable.

The TOML and neutral JSON manifest both use `schema = "shipyard-test-config/v1"`.
Write the JSON by hand or generate it with repository code pinned to the base.
Its `units` array supplies `id`, `argv` and `working_directory`, and can include
`timeout_seconds`, `fixtures` and `scheduling`. Shipyard runs the base-declared
`platform_probe` from a temporary copy of the base files. It takes the form
`["python3", "-I", "probe.py"]`. Its JSON reports `os`, `os_build`, `arch`,
`toolchain`, optional `device`, `simulator`, `gpu`, `runner_image_digest`, and
a `properties` map. Requirements match these fields or `properties.NAME`.

`shipyard-test-key/v1` hashes compact UTF-8 JSON in struct field order, with
maps sorted by key and lowercase hexadecimal SHA-256. The Merkle root hashes
a sorted map from logical paths to SHA-256 digests of working-tree bytes.
This composes the action with each declared dependency's content digest.
The command replaces source and build roots in whole argv paths and
`--option=PATH` arguments, uses a root-relative working directory, and records
allow-listed environment values as SHA-256 or null for absent values.
Scheduling metadata stays outside the key. Renaming a checkout checks
source-key determinism. Embedded paths in built artifacts can cause misses.

Path-only selection, mtimes and environment-blind keys can miss changed
inputs. Copying a verdict across trees does not establish the action that
ran. An undeclared file is invisible to this key, so a matching key alone
does not prove hermeticity. This command leaves execution, environment and
verdicts untouched. The store contract maps action digests to results and
content digests to bytes. The key is REAPI-shaped. Wire compatibility
requires real `ActionResult` protobufs.

## Result store and `record`

`shipyard test record UNIT --units units.json --store DIR --result pass|fail
--context merge-group|branch|pull-request [--attempts N] [--fork] [--duration S]`
files what one run produced, under the unit's action-key digest. It uses the
same protected-base policy and key as `explain`, so a unit that must run (a
changed policy, `cacheable = false`) files nothing and the output says why.
`record` never skips or changes a test.

Each record (`shipyard-test-result/v1`) holds the key, unit, outcome,
attempts, the producing commit (`HEAD`), the context, `fork`, `tree_clean`,
the time and the duration. The store keeps one file per record at
`DIR/keys/<digest>/<time>-<record digest>.json`, written to a temporary name
and renamed into place. A file that does not parse, is too large, names
another key or carries unknown fields is skipped and counted.

- More than one attempt stores `flaky = true`. The flag is derived from
  `attempts`, and a record whose flag disagrees is refused.
- `tree_clean` is false when `git status` shows any modified, staged or
  untracked file. Keys hash working-tree bytes, so an unclean tree could key
  bytes that are in no commit.
- The store files and lists records. It decides nothing about reuse: a later
  stage judges a record from its fields, and never from where it was found.

## Trust judge and `test plan`

`shipyard test plan --units <json> --store <dir>` reads the result store and reports, per unit, whether a recorded result could have been reused. It is shadow only: every entry has `decision: "run"`, and nothing is skipped. A unit can be marked `would_skip` only when the newest record for its key:

- passed on a single attempt, with no flaky or conflicting record under the same key;
- was filed from a clean tree, outside a fork and outside a pull-request run;
- names a commit that is an ancestor of `origin/main`;
- is no older than `--max-age-hours` (default 24) and is not dated more than five minutes ahead.

Otherwise the entry carries the first refusal reason (`no-record`, `divergent-outcomes`, `flaky`, `failed`, `dirty-tree`, `fork`, `pull-request`, `not-landed`, `expired`, `future-dated`). A unit may declare a `class` (declared under `[classes.<name>]` with `mode = 'shadow'` or `'enforce'`) and `never_skip = true`. An enforce class is reported as `enforcement: "withheld"` because this command never enforces.

## `test backtest`

`shipyard test backtest --store <dir>` replays every record in the store, with no per-key history cap. Each record is judged against only the records filed strictly before it (the newest 256 per key, as in production), with the same judge and age limit as `test plan`. A failed run that the judge would have answered with a reusable result is a would-skip failure: a failure a graduated class would have hidden.

The report gives `failed_keyed`, `would_skip_failed`, `recall`, and, only when no failure was hidden, `miss_rate_upper_95` as 3/n over the failed keyed runs, clamped to 1. The 3/n rule assumes independent failures drawn from the population that will be judged, so read it as advisory. The report is a simulation, not a measurement of past decisions, for three reasons:

- every record is judged against present-day `origin/main`, pinned at the reported `protected_tip`, not the branch as it stood then;
- counts pool every key and class and do not apply `never_skip`;
- `complete` is false when any file or directory entry in the store could not be read. Replay selects its history window from parsed records and `test plan` selects it from files, so the two can differ only when unreadable files exist, which is exactly when `complete` is false.

So the command withholds graduation (`graduation: "withheld"`) and prints the 30-failure figure only as a `reference`. If git cannot answer an ancestry question, or the protected ref is missing, the command fails instead of reporting no history. The control sample, positive control and nightly are separate conditions.
