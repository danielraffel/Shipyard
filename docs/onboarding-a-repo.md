# Onboarding a repository

Shipyard can manage a new repository with one short profile. Add this to the
repository's `.shipyard/config.toml`:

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

Then add the repository to the steward's existing fleet list and run the
repository gate. A merge-queue repository changes `merge_strategy` to
`merge_queue`. The generic profile otherwise uses exact-head receipts and has
no repository-specific behavior.

The profile is read through Shipyard's normal global, tracked project, and
untracked local configuration layers. Protected-base policy continues to use
the existing config re-layering rules.
