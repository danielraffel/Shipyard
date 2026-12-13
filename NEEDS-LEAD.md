# Lead handoff

- Change: durable `shipyard breaker check|list|clear` module and CLI, shadow by default.
- Commit: recorded after commit below.
- Validation: `~/bin/leased-build -- cargo test --manifest-path repo/Cargo.toml breaker --lib` passed (4 tests).
- Crisp checker: `python3 ~/.codex/skills/crisp-writing/scripts/check.py --diff origin/main --comments-only` passed (0 findings).
- Lane lessons applied: fail-closed malformed alert parsing; deterministic replay and negative controls; no free-form parsed output; commit before report; focused diff only.
- Host step: run repository pre-push gates before publication if local hook requires host facilities.

## Publication blocker

The only attempted push was refused by the repository hook with this exact output:

- `Skill-sync check FAILED` for `src/app.rs`, `src/app/breaker_cmd.rs`, `src/app/cli.rs`, `src/breaker.rs`, and `src/lib.rs`; the hook requests a skill update or `Skill-Update: skip`, and this lane does not use bypass trailers.
- `[pre-push] PATH rustc must be the rustup proxy; got /opt/homebrew/bin/rustc.`
- `[pre-push] blocking Rust/source gates failed — push refused.`

Lead action: resolve the skill-sync requirement through the repository's normal process and run the push gates with the rustup proxy on a host environment. Do not bypass the hook.
