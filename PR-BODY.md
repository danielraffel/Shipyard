Adds a reusable per-repository profile schema and moves the three largest repository identity branches behind it. Existing Pulp and Vellum review behavior remains available through compatibility profiles, while a fresh repository gets a generic exact-head profile with no special-case behavior.

The PR includes a portability inventory, onboarding documentation, a source selftest that rejects newly added hardcoded repository or fleet-host literals outside the profile allowlist, and profile tests covering `example-org/widgets`.

Validation:
- `cargo test --locked repo_profile::tests --lib`
- `cargo test --locked merge_steward::tests --lib`
- `cargo test --locked head_approval::tests --lib`
- `python3 scripts/source_selftest_portability.py`
- `python3 ~/.codex/skills/crisp-writing/scripts/check.py --diff origin/main --comments-only`
- `cargo test --all-targets --locked --features ci-test-home` started through `~/bin/leased-build` but sandbox process-supervision tests hung and were interrupted. The host finisher must rerun the configured gate.
