## Problem

A PR that merges `main` without changing its own diff currently restarts exact-head review. Shipyard issue #2512, with owner approval recorded in the issue, asks to carry the APPROVE in that case. Decision (2) in Shipyard issue #838 authorizes the server-side carry; Shipyard issue #2500 merged-tree invariants remain required.

## Change

- Add repository setting `[auto_merge] merge_carry`; it defaults ON for managed review repositories and can be disabled explicitly.
- Require the reviewed head to be an ancestor through the existing clean merge-only and merged-tree checks.
- Hash the byte-exact PR diff with SHA-256 at both heads and refuse carry if the digest differs.
- Keep existing HOLD, non-ancestor, excluded-path, self-approval and reviewer guards.
- Include both heads and `diff_sha256` in the carry receipt for auditability.
- Add unit and temp-git integration coverage, including a modified-head refusal and disabled carry control.

Predicted gain: Vellum open-to-merged median 5.16h -> under 2.5h, as measured in Shipyard issue #2512.

## Validation

Targeted Rust tests cover managed defaults, clean merge carry, digest recording, modified-head refusal, and the carry-disabled control. The full repository gates are recorded as a host step when the sandbox cannot complete them.

Applied lane lessons: fail closed on unknown comparisons and digests; use real temp-git histories and API-shaped fixtures; keep the change reviewable and commit before handoff.
