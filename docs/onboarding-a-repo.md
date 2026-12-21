# Repository profile schema

Shipyard has a library parser for a future per-repository profile. Adding this
table to `.shipyard/config.toml` documents the intended schema, but does not
change admission, approval, gate, receipt, or host behavior today:

```toml
[repo_profiles."example-org/widgets"]
required_checks = ["test", "review-verdict"]
gate_command = "./ci/gate.sh"
merge_strategy = "exact_head"
reviewers = ["release-review"]
receipt_policy = "exact_head"
host_preferences = ["macos"]
review_required = true
```

Add budget values only when the repository needs limits:

```toml
[repo_profiles."example-org/widgets".budgets]
max_review_minutes = 45
max_gate_minutes = 30
```

The current admission paths use built-in compatibility profiles and do not
read these overrides automatically. A merge-queue repository therefore cannot
be onboarded by adding this table alone; the runtime caller must explicitly
adopt the profile fields first.

`RepoProfile::from_config` parses the table for such an explicit caller. The
protected-base policy continues to use the existing config re-layering rules.
