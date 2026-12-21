# Merge carry rollout

Shipyard issue #2512 is approved by the owner in the issue discussion. This lane adds `[auto_merge] merge_carry`, enabled by default for Shipyard's managed review repositories. The review-verdict evaluator carries only an APPROVE, never a HOLD, when the reviewed head is an ancestor, the first-parent merge chain is clean, merged-tree invariants pass, and the byte-exact PR diff has the same SHA-256 digest. The carry receipt records both heads and the digest.

Enable the setting on the protected default branch, then let the normal standing reviewer and steward pick up new exact heads:

| repository | protected-branch change | pickup |
| --- | --- | --- |
| `Generous-Corp/pulp` | Add `[auto_merge] merge_carry = true` to `.shipyard/config.toml` on `main`; keep the existing reviewer signer/session settings. | Standing reviewer posts the exact-head verdict; the steward's next tick runs `review-verdict` and admits a green carried head. |
| `Generous-Corp/vellum` | Add the same key on `main`; preserve the existing review-verdict workflow and required checks. | Standing reviewer and steward require no workflow change; the next merge-from-main push is evaluated automatically. |
| `danielraffel/Shipyard` | Keep the managed default or set the key explicitly in `.shipyard/config.toml` on `main`. | The standing reviewer reviews the new head; the steward consumes the exact-head status. |
| `danielraffel/tartci` | Add the key on `main` and retain the existing signer/session policy. | Existing reviewer workflow and steward tick pick it up. |
| `danielraffel/fleet-handbook` | Add the key on `main`; do not broaden reviewer identities. | Existing standing reviewer and steward pick up the carried verdict. |
| Spectr (`danielraffel/spectr`) | Add the key on `main` if the repository wants an explicit setting; it is already managed by Shipyard's default list. | Existing review-verdict workflow and standing reviewer pick it up. |
| Generous-Corp tone3000 repositories | Add the key to each repository's protected `main` config and keep its existing review-verdict workflow. | Enroll each repository with the existing standing reviewer session; the steward picks up successful exact-head statuses. |

For every repository, the reviewer must continue to judge the exact new head and the steward must continue to require the new head's merged-tree invariants and required checks. No repository outside this list is changed by this lane. If a repository needs the feature off, set `merge_carry = false` explicitly on its protected base.
