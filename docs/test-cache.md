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
