# Lead handoff

- Change: durable `shipyard breaker check|list|clear` module and CLI, shadow by default.
- Commit: recorded after commit below.
- Validation: `~/bin/leased-build -- cargo test --manifest-path repo/Cargo.toml breaker --lib` passed (4 tests).
- Crisp checker: `python3 ~/.codex/skills/crisp-writing/scripts/check.py --diff origin/main --comments-only` passed (0 findings).
- Lane lessons applied: fail-closed malformed alert parsing; deterministic replay and negative controls; no free-form parsed output; commit before report; focused diff only.
- Host step: run repository pre-push gates before publication if local hook requires host facilities.
