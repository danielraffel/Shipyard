# Host finisher handoff

Commit locally and keep the exact head. The full locked test suite was started with `~/bin/leased-build -- cargo test --all-targets --locked` and could not finish in this sandbox because process-table access is denied (`/bin/ps: Operation not permitted`) and several existing supervisor tests exceeded the lane timeout. Re-run it on a real host, then run the repository gates:

```bash
cd /Volumes/Atelier/Code/agent-worktrees/lanes/shipyard-gate-admission/repo
~/bin/leased-build -- cargo fmt --all --check
~/bin/leased-build -- cargo clippy --all-targets --locked -- -D warnings
~/bin/leased-build -- cargo test --all-targets --locked
python3 ~/.codex/skills/crisp-writing/scripts/check.py --diff origin/main --comments-only
```

If those pass, push once and open the unarmed PR with `ghapp pr create -R danielraffel/Shipyard --base main --head lane/shipyard-gate-admission`.

## Host browser check

Run the browser test on a real host only, never in this lane. The exact command is:

```bash
cd /Volumes/Atelier/Code/agent-worktrees/lanes/shipyard-gate-admission/repo && cargo test --all-targets --locked --test docs_cli_examples gate_admission -- --nocapture
```

Lane lessons applied: fail-closed unknown classification, atomic per-host state updates, dead-PID reclamation, focused tests before reporting, exact commit handoff, and no browser or GUI launch in the sandbox.

Known gap to resolve before publication: this first lane reads optional `load5` and `max_load` values from the gate policy. It does not yet invoke `tartci governor explain --json` over SSH for TartCI hosts. Add that probe behind the same opt-in policy, preserve slot-before-remote-work ordering, and add a fixture test for its JSON and text responses before the host finisher pushes.
