# Host verification and publication required

The corrected implementation is committed at `88dc0de9eb8233f8478150c64fe57b0e66497522` on `lane/flake-history`.

Scope follows the Pulp decisions contract rows 34 and 14: corroboration uses only other pull-request head runs, excludes merge-group evidence and test-file-touching PRs, requires a main-tip pass, and does not add a new steward retry path. Merge-group-only evidence remains `real` with the row-34 detail. Root-cause status emits a once-per-UTC-day `INCIDENT flake-signature` payload when three distinct PRs are observed.

Run on a host with process supervision, then push and open the required unarmed draft PR only if all pass:

    PATH="$HOME/.cargo/bin:$PATH" cargo fmt --all --check
    ~/bin/leased-build -- cargo clippy --all-targets --locked -- -D warnings
    ~/bin/leased-build -- cargo test --locked --features ci-test-home
    tools/gates.sh origin/main
    git push origin lane/flake-history
    ghapp pr create -R danielraffel/Shipyard --base main --head lane/flake-history --draft --title "Diagnose flakes from PR-head GitHub history" --body-file /absolute/path/to/pr-body.md

PR body must say this follows contract rows 34 and 14 and include the Vellum evidence (PR-head corroboration only; merge-group-only evidence is real).

Prior sandbox verification reached the full test suite but process-supervision tests were blocked by `/bin/ps` permission denial. Clippy also reports two pre-existing errors outside this change: deprecated `Atomic::fetch_update` in `src/gate_cost/budget.rs:60` and `manual-is-variant-and` in `src/doctor.rs:627`.
