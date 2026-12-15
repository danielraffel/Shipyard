# Shipyard role-routing handoff

Commit `5c103795a2ee88cec178a57c890de08a2b755830` adds the optional generic
`relay.role_resolver` hook, send-time `role:<name>` resolution, validation,
deadline handling, docs, and relay tests. Plain addresses keep the existing
transport path. The file:line map is `src/relay/config.rs` for configuration,
`src/relay/transport.rs` for resolution and delivery, and `src/relay/tests.rs`
for the fake-runner coverage.

The direct focused suite passed with `cargo test relay::tests::a_role_ --lib`,
and the full relay suite passed with 109 tests. The required leased run could
not acquire a TartCI lease. The exact command was
`~/bin/leased-build --wait-secs 5 -- cargo test relay::tests::a_role_ --lib`,
which returned `leased-build: no lease within 5s (cores=8)`. Run the repository
gates from an eligible host before push, including the pre-push checks.

The crisp-writing checker passed with
`python3 ~/.codex/skills/crisp-writing/scripts/check.py --diff origin/main --comments-only`.
The lane lessons applied as follows. Inputs fail closed, resolver output is
validated, targets are resolved per send without cache, and the commit was
made before this handoff. The negative-control revert was not run because the
required leased test host was unavailable.

The restart note could not be edited from this sandbox because it is outside
the writable lane. Append the dated role-routing completion line there when
updating the fleet handoff.

Before pushing, run the repository's documented gates and the required
negative control in a scratch copy. Then open the unarmed PR with
`ghapp pr create -R danielraffel/shipyard --base main --head lane/role-routing-shipyard2`.
