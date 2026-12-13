# Shipyard PR 2103 repair report

Remote branch verification passed before editing. `feat/sy-stack-refusal` was at `b4c68c108379566d9f3a491c409268f1ce0092b8`.

The repair retries `gh pr close` three times through the existing GH client. It re-reads the PR state after failed closure attempts. If the PR remains open, it applies `gh pr ready --undo` and returns an error containing the PR URL and an explicit hand-closure instruction.

Validation

- `cargo fmt --check` passed.
- `cargo clippy --all-targets -- -D warnings` passed with the repository's existing unknown-lint warning.
- The focused repair test passed with the test harness's 8 MiB stack wrapper.
- The mutation check failed when the closure fence was replaced with immediate success, proving the regression test detects the missing repair.
- Full `cargo test` was attempted through `~/bin/leased-build -- cargo test`. It was not publishable in this sandbox because fleet-update tests hit `/bin/ps: Operation not permitted`, and large existing ship command tests hit stack overflow on the default test stack. See `NEEDS-LEAD.md` for the host command.

Local commit SHA is `f328e086ab6b3c9166db7876e79010f0af944a8d`.
