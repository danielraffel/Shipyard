# Host handoff

## Host browser check

Do not run a browser in this lane. On a real macOS host, run the repository's browser acceptance command after checkout and push:

`cargo test --workspace --all-targets -- --include-ignored browser`

## Gate and publication

The lane changed only Rust claim, relay, and CLI code. Run the configured repository gate before pushing:

`tools/scripts/gates.sh origin/main`

The pending-head side ref is intentionally out of scope for this slice. The next step is to push committed repair heads to `refs/heads/shipyard/pending/<pr>/<sha>` and let a host recover them.
