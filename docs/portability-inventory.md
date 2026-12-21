# Portability inventory

The source tree contains repository and fleet-host names for three different
reasons. Tests and captured fixtures may keep their original names. Runtime
defaults belong in configuration. Runtime branches on a repository identity
are compatibility policy and belong in a profile.

The inventory below covers non-test source references. Counts include comments
and documentation strings because they are still useful review signals.

| Class | Meaning | Modules and count | Disposition |
| --- | --- | --- | --- |
| a | Runtime defaults that should come from configuration | `app/pr_status_cmd` 1, `app/cli` 2, `metrics/import_schedule` 1 | Existing config keys remain the source. Follow-up work should remove remaining compiled defaults. |
| b | Runtime branches on repository identity | `merge_steward` 1, `stale_pr_wedge` 1, `head_approval` 8 | Centralized in built-in `RepoProfile` compatibility defaults. The config parser is not automatically applied by these paths. |
| c | Fixtures, inline tests, and captured evidence | 600+ references across `app`, `metrics`, `relay`, `ship`, `queue_request`, and related modules | Kept as test evidence. The source guard ignores test modules. |
| d | Legitimate explanatory or provenance text | `pr`, `autonomy`, `environment_requeue`, and metric documentation | Kept where the name explains an external contract or captured incident. |

The remaining class (b) candidates are follow-up work. The largest groups are
runner provisioning, cleanup, metrics imports, and the relay configuration
examples. Each should move to a profile field only when its caller has a
config object available, so the change does not weaken the trusted-base read
boundary.

## Profile schema

The library schema lives under `[repo_profiles."OWNER/REPOSITORY"]` in the
existing layered Shipyard config. The `default` profile is implicit and is
safe for a fresh repo, but the current runtime paths do not consume these
overrides automatically.

```toml
[repo_profiles."example-org/widgets"]
required_checks = ["test", "review-verdict"]
gate_command = "./ci/gate.sh"
merge_strategy = "exact_head" # or "merge_queue"
reviewers = ["release-review"]
receipt_policy = "exact_head"
host_preferences = ["macos"]
review_required = true

[repo_profiles."example-org/widgets".budgets]
max_review_minutes = 45
max_gate_minutes = 30
```

`RepoProfile::from_config` parses this table and falls back to the generic
profile when an explicit caller requests it. Built-in compatibility values
exist only for the repositories that had behavior before profiles were
introduced.
