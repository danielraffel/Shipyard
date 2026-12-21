## Summary

Adds opt-in `shipyard runner gate-admit`, `gate-release`, and `gate-classify` commands. Admission uses per-host file locks and persisted slots, reclaims dead PIDs, routes compiled work away from refusing hosts, reports over-budget load, and identifies an explicit no-eligible-host result. Classification fail-closes unknown and dirty-tree failures to code while recognizing overloaded timeouts and SSH session loss as host-caused.

## Validation

- `cargo fmt --all --check`
- `cargo clippy --all-targets --locked -- -D warnings`
- Focused admission tests pass, including concurrency and dead-PID reclamation.
- Full locked tests require a host run because this sandbox denies `/bin/ps` and supervisor tests cannot complete here.
