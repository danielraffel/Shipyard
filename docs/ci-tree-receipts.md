# Exact-tree CI receipts

Shipyard receipts are keyed by the SHA-256 of a canonical object containing the
exact git tree, check name, suite-definition digest, toolchain and runner-image
digest, architecture, and the allowlisted environment values. The policy is
read from `.shipyard/receipt-policy.toml` on the protected base branch. A PR
cannot change the policy used to validate its own receipt.

## Merge-group lookup

A merge-group job passes its tree SHA to `shipyard receipt check` before the
suite. The receipt validator accepts a completed, unexpired pass from the
configured CI App with the exact key and prints its run URL. Exit 0 permits the
job to report success under its required check name. A miss (exit 1) or a lookup
or policy error (exit 2) runs the suite.

Failures are never receipts. The record is stored as the JSON output of an
App-bound GitHub check run (`shipyard-check-receipt/v1`); sandbox lanes and host
finishers have no publishing path.

GitHub lists check runs by commit reference. The current lookup sends the tree
SHA directly and GitHub returns 422 for a tree object. Before enabling reuse,
CI needs a producer and a way to locate the commit-bound receipt by tree.

## Reuse in PR CI

PR CI can call the same command with the PR tree after a re-push or an
empty merge. It may reuse only a completed pass with the same base-owned policy,
suite digest, toolchain digest, architecture, and allowlisted environment. A
new failure is never written over a pass and every lookup error runs CI.

## Host-finisher trust

Host-finisher results are excluded by default. Counting them would
require an owner-approved trust boundary: a host identity, immutable image and
toolchain attestation, exact suite provenance, App-authenticated publication,
and revocation/expiry handling. Options are (a) exclude host results, (b) let a
host publish only through the CI App after attestation, or (c) let hosts publish
signed records whose verification key and host inventory are protected on main.
The owner must choose before host results can satisfy a required check.

## Measuring the gain

Record merge-group job duration and runner minutes before enabling reuse. After
enabling it, compare merge-group Mac-minutes per merged PR, and report the
reuse count and lookup-error count separately. Pulp merges about
27 PRs per day; a group of one that is up to date with `main` has the PR tree as
its merge-group tree and is the expected skip case.
