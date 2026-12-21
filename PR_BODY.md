Implement the first pending-head slice from Shipyard issue 2449.

A trusted `pending-head:` comment now uses the shared work-claim parser and expiry model, so relay and steward ownership remain visible while a committed repair waits for host capacity or a receipt. Relay messaging reports the owner, age/deadline, and pending SHA. `shipyard claim pending --pr N --head SHA --reason needs-host --gate <text> --until 3h` posts through the existing ghapp comment path and receives the normal identity footer.

Tests cover valid, malformed, and expired markers plus relay claim projection. Side refs under `refs/heads/shipyard/pending/<pr>/<sha>` remain the next slice.

Lane lessons applied: fail closed on SHA, reason, gate, and owner input; reuse the real comment posting path; commit before handoff; keep the diff focused.
