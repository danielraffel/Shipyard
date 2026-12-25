use std::process::ExitCode;

#[cfg(unix)]
use super::test_support::git;
#[cfg(unix)]
use super::test_support::{fake_gh, seed_repo_with_local_origin};
use super::test_support::{
    git_capture, loaded_config, local_and_unreachable_config, seed_repo, unreachable_ssh_config,
};
use super::{
    SHIP_EXIT_VALIDATION_STATE_MISSING, ShipCommandArgs, ShipInvocation, finish_background_ship,
    ship_command,
};
use crate::app::cli::MergeResult;
use crate::config::LoadedConfig;
use crate::identity::RuntimeMode;
use crate::job::{Job, JobKind, Priority, TargetResult, TargetStatus, ValidationMode};
use crate::paths::RuntimePaths;
use crate::queue_request::{
    ExecutionProvenance, QueueRequestStore, QueuedExecutionEnvelope, QueuedExecutionOwner,
    QueuedShipDispositionKind,
};
use crate::ship::ShipExecutionRequest;
use crate::ship_state::{ShipState, ShipStateStore};

#[test]
fn auto_create_base_default_matches_python_patterns() {
    assert!(super::should_auto_create_base("develop/next", None));
    assert!(super::should_auto_create_base("release/1.2", None));
    assert!(!super::should_auto_create_base("develop", None));
    assert!(!super::should_auto_create_base("main", None));
    assert!(super::should_auto_create_base("main", Some(true)));
    assert!(!super::should_auto_create_base("develop/next", Some(false)));
}

#[test]
fn explicit_pr_checkout_identity_accepts_only_the_exact_worktree() {
    let head = "a".repeat(40);
    super::validate_explicit_pr_checkout(
        42,
        super::CheckoutIdentity {
            repo: "Generous-Corp/pulp",
            branch: "feature/exact",
            head: &head,
        },
        Some("generous-corp/PULP"),
        "feature/exact",
        &head.to_ascii_uppercase(),
    )
    .expect("GitHub repository and SHA comparisons are case insensitive");

    for (repo, branch, local_head) in [
        ("Generous-Corp/forge", "feature/exact", head.as_str()),
        ("Generous-Corp/pulp", "feature/unrelated", head.as_str()),
        (
            "Generous-Corp/pulp",
            "feature/exact",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        ),
    ] {
        let error = super::validate_explicit_pr_checkout(
            42,
            super::CheckoutIdentity {
                repo,
                branch,
                head: local_head,
            },
            Some("Generous-Corp/pulp"),
            "feature/exact",
            &head,
        )
        .expect_err("repository, branch, and head are independent fail-closed gates");
        assert_eq!(error.code, 2);
        assert!(error.message.contains("refusing ship --pr 42"));
    }
}

#[test]
fn pull_request_url_parser_requires_an_exact_github_pr_url() {
    assert_eq!(
        super::pull_request_repo_slug("https://github.com/Generous-Corp/pulp/pull/7823"),
        Some("Generous-Corp/pulp".to_owned())
    );
    for malformed in [
        "https://example.com/Generous-Corp/pulp/pull/7823",
        "https://github.com/Generous-Corp/pulp/issues/7823",
        "https://github.com/Generous-Corp/pulp/pull/not-a-number",
        "https://github.com/Generous-Corp/pulp/pull/7823/files",
    ] {
        assert_eq!(super::pull_request_repo_slug(malformed), None);
    }
}

#[test]
fn daemon_ship_rejects_env_auth_before_remote_resolution() {
    let error = super::validate_daemon_ship_submission(true, false, Some("env"))
        .expect_err("env auth must be rejected");
    assert_eq!(error.code, 2);
    assert!(error.message().contains("source = command"));
    assert!(super::validate_daemon_ship_submission(true, false, Some("command")).is_ok());
}

#[test]
fn ship_command_runs_local_target_merges_and_archives_state() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    // The issue #321 merge preflight verifies the live PR head matches
    // the validated SHA. Pin the live head to the seeded repo's real HEAD
    // so the happy-path merge proceeds.
    let head = git_capture(&["rev-parse", "HEAD"], &repo);
    let snapshot = temp.path().join("pr.json");
    std::fs::write(
        &snapshot,
        format!(r#"{{"headRefName":"feature/test","headRefOid":"{head}"}}"#),
    )
    .expect("write snapshot");
    let mut stdout = Vec::new();

    let code = ship_command(
        ShipCommandArgs {
            allow_unserved_lanes: Vec::new(),
            allow_unreachable_triggers: Vec::new(),
            skip_landability: true,
            pr: Some(42),
            base: "main".to_owned(),
            auto_create_base: None,
            no_warm: true,
            resume_from: None,
            merge_command: None,
            merge_result: Some(MergeResult::Success),
            gh_command: None,
            pr_snapshot_file: Some(snapshot),
            allow_unreachable_targets: false,
            allow_fleet_epoch_drift: false,
            skip_targets: Vec::new(),
            targets: Vec::new(),
            adopt_head: false,
            steward_handoff: None,
            invocation: ShipInvocation::Direct,
            foreground: true,
            arm_auto_merge: crate::app::cli::ArmRequest::Off,
            leave_unarmed: false,
            body: None,
            body_append: None,
            stacked_on: None,
            not_stacked: false,
            next_steps: None,
        },
        &loaded_config(temp.path()),
        &repo,
        &paths,
        true,
        &mut stdout,
    )
    .expect("ship command");

    assert_eq!(
        code,
        ExitCode::SUCCESS,
        "{}",
        String::from_utf8_lossy(&stdout)
    );
    let output: serde_json::Value = serde_json::from_slice(&stdout).expect("json");
    assert_eq!(output["command"], "ship");
    assert_eq!(output["pr"], 42);
    assert_eq!(output["merged"], true);
    assert_eq!(output["run"]["overall"], "pass");
    assert_eq!(output["ship_state"]["repo"], "danielraffel/pulp");
    assert_eq!(output["ship_state"]["evidence_snapshot"]["mac"], "pass");
    assert!(!paths.state_dir.join("ship").join("42.json").exists());
    assert_eq!(
        std::fs::read_dir(paths.state_dir.join("ship").join("archive"))
            .expect("archive")
            .count(),
        1
    );
}

// Regression coverage for Shipyard issue #296. The synthetic
// `MergeResult::Failure` injects `Err("simulated merge failure")` in
// `merge_pr`. `execute_auto_merge` then evaluates
// `merge_error_confirms_merged(error) || pr_is_merged(...)` as a
// "did the merge actually succeed despite the error?" escape hatch.
// `pr_is_merged` shells out to `gh pr view <pr> --json state` against
// the temp repo's `origin` remote (https://github.com/danielraffel/pulp).
// PR #43 *is* merged in that upstream repo, so on hosts with a fresh
// GraphQL budget `pr_is_merged` returns true and the failure path
// archives the state and returns `Merged` — producing the observed
// `merged: true`. Pinning `--pr-snapshot-file` (via the new
// `pr_snapshot_file` field on `ShipCommandArgs`) keeps `pr_is_merged`
// offline and deterministic.
#[test]
fn ship_command_green_merge_failure_keeps_active_state_and_exits_success() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    // `state:OPEN` keeps the failure-path `pr_is_merged` escape hatch
    // closed; `headRefOid` matching the seeded HEAD lets the issue #321
    // preflight pass so the injected `MergeResult::Failure` is the thing
    // under test.
    let head = git_capture(&["rev-parse", "HEAD"], &repo);
    let snapshot = temp.path().join("pr.json");
    std::fs::write(
        &snapshot,
        format!(r#"{{"state":"OPEN","headRefName":"feature/test","headRefOid":"{head}"}}"#),
    )
    .expect("write snapshot");
    let mut stdout = Vec::new();

    let code = ship_command(
        ShipCommandArgs {
            allow_unserved_lanes: Vec::new(),
            allow_unreachable_triggers: Vec::new(),
            skip_landability: true,
            pr: Some(43),
            base: "main".to_owned(),
            auto_create_base: None,
            no_warm: true,
            resume_from: None,
            merge_command: None,
            merge_result: Some(MergeResult::Failure),
            gh_command: None,
            pr_snapshot_file: Some(snapshot),
            allow_unreachable_targets: false,
            allow_fleet_epoch_drift: false,
            skip_targets: Vec::new(),
            targets: Vec::new(),
            adopt_head: false,
            steward_handoff: None,
            invocation: ShipInvocation::Direct,
            foreground: true,
            arm_auto_merge: crate::app::cli::ArmRequest::Off,
            leave_unarmed: false,
            body: None,
            body_append: None,
            stacked_on: None,
            not_stacked: false,
            next_steps: None,
        },
        &loaded_config(temp.path()),
        &repo,
        &paths,
        true,
        &mut stdout,
    )
    .expect("ship command");

    assert_eq!(
        code,
        ExitCode::SUCCESS,
        "{}",
        String::from_utf8_lossy(&stdout)
    );
    let output: serde_json::Value = serde_json::from_slice(&stdout).expect("json");
    assert_eq!(output["merged"], false);
    assert_eq!(output["run"]["overall"], "pass");
    assert!(
        crate::ship_state::ShipStateStore::new(paths.state_dir.join("ship"))
            .expect("ship-state store")
            .get(43)
            .is_some()
    );
    assert_eq!(
        std::fs::read_dir(paths.state_dir.join("ship").join("archive"))
            .expect("archive")
            .count(),
        0
    );
}

#[test]
fn daemon_finish_selects_repository_when_pr_numbers_collide() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let global_dir = temp.path().join("global");
    let state_dir = temp.path().join("state");
    let config = LoadedConfig::load_from_cwd_with_global_dir(
        RuntimeMode::Isolated,
        &repo,
        global_dir.clone(),
    )
    .expect("load config");
    let head = git_capture(&["rev-parse", "HEAD"], &repo);
    let request = ShipExecutionRequest {
        pr: 42,
        repo: "danielraffel/pulp".to_owned(),
        branch: "feature/test".to_owned(),
        base_branch: "main".to_owned(),
        sha: head.clone(),
        commit_subject: "test collision".to_owned(),
        pr_url: None,
        pr_title: None,
        mode: ValidationMode::Full,
        priority: Priority::Normal,
        warm_disabled: true,
        fail_fast: false,
        resume_from: None,
        advisory_targets: std::collections::BTreeSet::new(),
        adopt_head: false,
        pr_snapshot_file: None,
        metadata_authority_receipt: None,
        leave_unarmed: false,
        targets: Vec::new(),
    };
    let job = Job::create(
        &head,
        &request.branch,
        vec!["mac".to_owned()],
        ValidationMode::Full,
        Priority::Normal,
    )
    .with_kind(JobKind::Ship)
    .start()
    .expect("start job")
    .with_result(TargetResult::new(
        "mac",
        "macos-arm64",
        TargetStatus::Fail,
        "local",
    ))
    .complete()
    .expect("complete job");
    let mut envelope = QueuedExecutionEnvelope::from_ship_request(&job.id, &repo, &request);
    envelope.execution_owner = QueuedExecutionOwner::Daemon;
    envelope.provenance =
        ExecutionProvenance::capture_with_config(&repo, Some(&request.repo), &head, &config);
    QueueRequestStore::new(&state_dir)
        .expect("request store")
        .save(&envelope)
        .expect("save request");

    let store = ShipStateStore::new(state_dir.join("ship")).expect("ship-state store");
    store
        .save(&ShipState::new(
            42,
            "danielraffel/pulp",
            "feature/test",
            "main",
            &head,
            "policy-pulp",
        ))
        .expect("save Pulp state");
    store
        .save(&ShipState::new(
            42,
            "Generous-Corp/forge",
            "feature/modular",
            "main",
            "forge-head",
            "policy-forge",
        ))
        .expect("save Forge state");
    assert!(store.get(42).is_none(), "unscoped lookup must be ambiguous");

    let (code, terminal_state, disposition) = finish_background_ship(
        &request,
        &job,
        RuntimeMode::Isolated,
        &global_dir,
        &state_dir,
    )
    .expect("finish Pulp ship despite colliding Forge PR number");

    assert_eq!(code, ExitCode::from(1));
    assert_eq!(
        disposition.kind,
        QueuedShipDispositionKind::ValidationFailed
    );
    let terminal_state = terminal_state.expect("captured Pulp ship state");
    assert_eq!(terminal_state.repo, "danielraffel/pulp");
    assert_eq!(terminal_state.head_sha, head);
    assert!(store.get_scoped("Generous-Corp/forge", 42).is_some());
}

#[test]
fn daemon_finish_preserves_green_validation_when_ship_state_is_missing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let global_dir = temp.path().join("global");
    let state_dir = temp.path().join("state");
    let config = LoadedConfig::load_from_cwd_with_global_dir(
        RuntimeMode::Isolated,
        &repo,
        global_dir.clone(),
    )
    .expect("load config");
    let head = git_capture(&["rev-parse", "HEAD"], &repo);
    let snapshot = temp.path().join("pr-open.json");
    std::fs::write(&snapshot, r#"{"state":"OPEN"}"#).expect("write PR snapshot");
    let request = ShipExecutionRequest {
        pr: 7751,
        repo: "danielraffel/pulp".to_owned(),
        branch: "feature/validated".to_owned(),
        base_branch: "main".to_owned(),
        sha: head.clone(),
        commit_subject: "validated locally".to_owned(),
        pr_url: None,
        pr_title: None,
        mode: ValidationMode::Full,
        priority: Priority::Normal,
        warm_disabled: true,
        fail_fast: false,
        resume_from: None,
        advisory_targets: std::collections::BTreeSet::new(),
        adopt_head: false,
        pr_snapshot_file: Some(snapshot),
        metadata_authority_receipt: None,
        leave_unarmed: false,
        targets: Vec::new(),
    };
    let job = Job::create(
        &head,
        &request.branch,
        vec!["mac".to_owned()],
        ValidationMode::Full,
        Priority::Normal,
    )
    .with_kind(JobKind::Ship)
    .start()
    .expect("start job")
    .with_result(TargetResult::new(
        "mac",
        "macos-arm64",
        TargetStatus::Pass,
        "local",
    ))
    .complete()
    .expect("complete job");
    let mut envelope = QueuedExecutionEnvelope::from_ship_request(&job.id, &repo, &request);
    envelope.execution_owner = QueuedExecutionOwner::Daemon;
    envelope.provenance =
        ExecutionProvenance::capture_with_config(&repo, Some(&request.repo), &head, &config);
    QueueRequestStore::new(&state_dir)
        .expect("request store")
        .save(&envelope)
        .expect("save request");

    let (code, terminal_state, disposition) = finish_background_ship(
        &request,
        &job,
        RuntimeMode::Isolated,
        &global_dir,
        &state_dir,
    )
    .expect("missing state is a typed post-validation result");

    assert_eq!(code, ExitCode::from(SHIP_EXIT_VALIDATION_STATE_MISSING));
    assert_eq!(
        disposition.kind,
        QueuedShipDispositionKind::GreenValidationStateMissing
    );
    assert_eq!(disposition.exit_code, SHIP_EXIT_VALIDATION_STATE_MISSING);
    assert!(
        disposition
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("state is missing"))
    );
    assert!(terminal_state.is_none());
    assert!(job.passed(), "local validation proof must remain green");
}

#[test]
fn daemon_finish_refuses_same_head_replacement_validation_identity() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let global_dir = temp.path().join("global");
    let state_dir = temp.path().join("state");
    let config = LoadedConfig::load_from_cwd_with_global_dir(
        RuntimeMode::Isolated,
        &repo,
        global_dir.clone(),
    )
    .expect("load config");
    let head = git_capture(&["rev-parse", "HEAD"], &repo);
    let request = ShipExecutionRequest {
        pr: 7751,
        repo: "danielraffel/pulp".to_owned(),
        branch: "feature/validated".to_owned(),
        base_branch: "main".to_owned(),
        sha: head.clone(),
        commit_subject: "validated locally".to_owned(),
        pr_url: None,
        pr_title: None,
        mode: ValidationMode::Full,
        priority: Priority::Normal,
        warm_disabled: true,
        fail_fast: false,
        resume_from: None,
        advisory_targets: std::collections::BTreeSet::new(),
        adopt_head: false,
        pr_snapshot_file: None,
        metadata_authority_receipt: None,
        leave_unarmed: false,
        targets: Vec::new(),
    };
    let job = Job::create(
        &head,
        &request.branch,
        vec!["mac".to_owned()],
        ValidationMode::Full,
        Priority::Normal,
    )
    .with_kind(JobKind::Ship)
    .start()
    .expect("start job")
    .with_result(TargetResult::new(
        "mac",
        "macos-arm64",
        TargetStatus::Pass,
        "local",
    ))
    .complete()
    .expect("complete job A");
    let mut envelope = QueuedExecutionEnvelope::from_ship_request(&job.id, &repo, &request);
    envelope.execution_owner = QueuedExecutionOwner::Daemon;
    envelope.provenance =
        ExecutionProvenance::capture_with_config(&repo, Some(&request.repo), &head, &config);
    QueueRequestStore::new(&state_dir)
        .expect("request store")
        .save(&envelope)
        .expect("save request");

    // Job B reactivated the same PR/head under a different validation policy
    // before job A entered post-validation handling.
    let store = ShipStateStore::new(state_dir.join("ship")).expect("ship-state store");
    let mut replacement = ShipState::new(
        request.pr,
        &request.repo,
        &request.branch,
        &request.base_branch,
        &request.sha,
        "replacement-policy",
    );
    replacement.update_evidence("replacement", "pass");
    store.save(&replacement).expect("replacement state");

    let (code, terminal_state, disposition) = finish_background_ship(
        &request,
        &job,
        RuntimeMode::Isolated,
        &global_dir,
        &state_dir,
    )
    .expect("stale merge phase is a typed green outcome");

    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(disposition.kind, QueuedShipDispositionKind::GreenNotMerged);
    assert!(
        disposition
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("validation policy"))
    );
    assert_eq!(
        terminal_state
            .expect("captured replacement")
            .policy_signature,
        "replacement-policy"
    );
    assert_eq!(
        store
            .get_scoped(&request.repo, request.pr)
            .expect("replacement remains active")
            .policy_signature,
        "replacement-policy"
    );
    assert!(store.list_archived().is_empty());
}

#[test]
fn ship_command_preflight_failure_happens_before_state_mutation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    let snapshot = temp.path().join("pr.json");
    let head = git_capture(&["rev-parse", "HEAD"], &repo);
    std::fs::write(
        &snapshot,
        serde_json::json!({"headRefName":"feature/test", "headRefOid":head,"baseRefName":"main"})
            .to_string(),
    )
    .unwrap();
    let mut stdout = Vec::new();

    let error = ship_command(
        ShipCommandArgs {
            allow_unserved_lanes: Vec::new(),
            allow_unreachable_triggers: Vec::new(),
            skip_landability: true,
            pr: Some(44),
            base: "main".to_owned(),
            auto_create_base: None,
            no_warm: true,
            resume_from: None,
            merge_command: None,
            merge_result: Some(MergeResult::Success),
            gh_command: None,
            pr_snapshot_file: Some(snapshot),
            allow_unreachable_targets: false,
            allow_fleet_epoch_drift: false,
            skip_targets: Vec::new(),
            targets: Vec::new(),
            adopt_head: false,
            steward_handoff: None,
            invocation: ShipInvocation::Direct,
            foreground: true,
            arm_auto_merge: crate::app::cli::ArmRequest::Off,
            leave_unarmed: false,
            body: None,
            body_append: None,
            stacked_on: None,
            not_stacked: false,
            next_steps: None,
        },
        &unreachable_ssh_config(temp.path()),
        &repo,
        &paths,
        true,
        &mut stdout,
    )
    .expect_err("preflight should fail");

    assert_eq!(error.code, crate::preflight::EXIT_BACKEND_UNREACHABLE);
    assert!(
        error
            .message
            .contains("Target 'linux' (ssh) is unreachable.")
    );
    assert!(error.message.contains("target has no host configured"));
    assert!(stdout.is_empty());
    assert!(!paths.state_dir.join("queue.json").exists());
    assert!(!paths.state_dir.join("ship").exists());
}

#[test]
#[cfg(unix)]
fn ship_command_explicit_pr_rejects_unrelated_checkout_before_state_mutation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    let local_head = git_capture(&["rev-parse", "HEAD"], &repo);
    let pr_head = "b".repeat(40);
    assert_ne!(
        local_head, pr_head,
        "fixture must model a different PR head"
    );
    let gh = temp.path().join("gh");
    fake_gh(
        &gh,
        &format!(
            r#"
if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  echo '{{"number":7823,"url":"https://github.com/danielraffel/pulp/pull/7823","title":"SIMD bank","state":"OPEN","headRefName":"feature/simd-bank","headRefOid":"{pr_head}","baseRefName":"main"}}'
  exit 0
fi
echo "unexpected gh args: $@" >&2
exit 2
"#,
        ),
    );
    let mut stdout = Vec::new();

    let error = ship_command(
        ShipCommandArgs {
            allow_unserved_lanes: Vec::new(),
            allow_unreachable_triggers: Vec::new(),
            skip_landability: true,
            pr: Some(7823),
            base: "main".to_owned(),
            auto_create_base: None,
            no_warm: true,
            resume_from: None,
            merge_command: None,
            merge_result: Some(MergeResult::Success),
            gh_command: Some(gh),
            pr_snapshot_file: None,
            allow_unreachable_targets: false,
            allow_fleet_epoch_drift: false,
            skip_targets: Vec::new(),
            targets: Vec::new(),
            adopt_head: false,
            steward_handoff: None,
            invocation: ShipInvocation::Direct,
            foreground: true,
            arm_auto_merge: crate::app::cli::ArmRequest::Off,
            leave_unarmed: false,
            body: None,
            body_append: None,
            stacked_on: None,
            not_stacked: false,
            next_steps: None,
        },
        &loaded_config(temp.path()),
        &repo,
        &paths,
        true,
        &mut stdout,
    )
    .expect_err("an unrelated checkout must not bind work to an explicit PR");

    assert_eq!(error.code, 2);
    assert!(error.message.contains("refusing ship --pr 7823"));
    assert!(error.message.contains("local branch feature/test"));
    assert!(error.message.contains("PR head branch feature/simd-bank"));
    assert!(error.message.contains(&format!("local HEAD {local_head}")));
    assert!(error.message.contains(&format!("PR head {pr_head}")));
    assert!(stdout.is_empty());
    assert!(!paths.state_dir.join("queue.json").exists());
    assert!(!paths.state_dir.join("ship").exists());
}

#[test]
#[cfg(unix)]
fn explicit_pr_context_accepts_exact_live_pr_worktree() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let head = git_capture(&["rev-parse", "HEAD"], &repo);
    let gh = temp.path().join("gh");
    fake_gh(
        &gh,
        &format!(
            r#"
if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  echo '{{"number":7823,"url":"https://github.com/danielraffel/pulp/pull/7823","title":"SIMD bank","state":"OPEN","headRefName":"feature/test","headRefOid":"{head}","baseRefName":"main"}}'
  exit 0
fi
echo "unexpected gh args: $@" >&2
exit 2
"#,
        ),
    );
    let config = loaded_config(temp.path());
    let args = ShipCommandArgs {
        allow_unserved_lanes: Vec::new(),
        allow_unreachable_triggers: Vec::new(),
        skip_landability: true,
        pr: Some(7823),
        base: "main".to_owned(),
        auto_create_base: None,
        no_warm: true,
        resume_from: None,
        merge_command: None,
        merge_result: Some(MergeResult::Success),
        gh_command: Some(gh),
        pr_snapshot_file: None,
        allow_unreachable_targets: false,
        allow_fleet_epoch_drift: false,
        skip_targets: Vec::new(),
        targets: Vec::new(),
        adopt_head: false,
        steward_handoff: None,
        invocation: ShipInvocation::Direct,
        foreground: true,
        arm_auto_merge: crate::app::cli::ArmRequest::Off,
        leave_unarmed: false,
        body: None,
        body_append: None,
        stacked_on: None,
        not_stacked: false,
        next_steps: None,
    };

    let context = super::read_pr_context(
        &config,
        &args,
        &repo,
        super::CheckoutIdentity {
            repo: "danielraffel/pulp",
            branch: "feature/test",
            head: &head,
        },
    )
    .expect("exact live PR worktree")
    .expect("explicit PR exists");

    assert_eq!(context.number, 7823);
    assert_eq!(context.base_branch, "main");
    assert_eq!(
        context.pr_url.as_deref(),
        Some("https://github.com/danielraffel/pulp/pull/7823")
    );
}

#[test]
fn ship_command_skip_target_excludes_unreachable_target_before_preflight() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    let head = git_capture(&["rev-parse", "HEAD"], &repo);
    let snapshot = temp.path().join("pr.json");
    std::fs::write(
        &snapshot,
        format!(r#"{{"headRefName":"feature/test","headRefOid":"{head}","baseRefName":"main"}}"#),
    )
    .expect("write snapshot");
    let mut stdout = Vec::new();

    let code = ship_command(
        ShipCommandArgs {
            allow_unserved_lanes: Vec::new(),
            allow_unreachable_triggers: Vec::new(),
            skip_landability: true,
            pr: Some(45),
            base: "main".to_owned(),
            auto_create_base: None,
            no_warm: true,
            resume_from: None,
            merge_command: None,
            merge_result: Some(MergeResult::Success),
            gh_command: None,
            pr_snapshot_file: Some(snapshot),
            allow_unreachable_targets: false,
            allow_fleet_epoch_drift: false,
            skip_targets: vec!["linux".to_owned()],
            targets: Vec::new(),
            adopt_head: false,
            steward_handoff: None,
            invocation: ShipInvocation::Direct,
            foreground: true,
            arm_auto_merge: crate::app::cli::ArmRequest::Off,
            leave_unarmed: false,
            body: None,
            body_append: None,
            stacked_on: None,
            not_stacked: false,
            next_steps: None,
        },
        &local_and_unreachable_config(temp.path()),
        &repo,
        &paths,
        true,
        &mut stdout,
    )
    .expect("ship command");

    assert_eq!(
        code,
        ExitCode::SUCCESS,
        "{}",
        String::from_utf8_lossy(&stdout)
    );
    let output: serde_json::Value = serde_json::from_slice(&stdout).expect("json");
    let evidence = output["ship_state"]["evidence_snapshot"]
        .as_object()
        .expect("evidence");
    assert_eq!(evidence["mac"], "pass");
    assert!(!evidence.contains_key("linux"));
}

#[test]
#[cfg(unix)]
fn ship_command_without_pr_finds_existing_pr_after_preflight_and_push() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let remote = temp.path().join("remote.git");
    seed_repo_with_local_origin(&repo, &remote);
    super::opt_in_target_tests::fake_pr_origin(&repo, &remote, &temp.path().join("ssh"));
    let gh = temp.path().join("gh");
    let gh_log = temp.path().join("gh.log");
    fake_gh(
        &gh,
        &format!(
            r#"
echo "$@" >> "{}"
if [ "$1" = "pr" ] && [ "$2" = "list" ]; then
  head=$(git -C "{}" rev-parse HEAD)
  echo '[{{"number":88,"url":"https://github.com/o/r/pull/88","title":"Existing PR","state":"OPEN","headRefName":"feature/test","headRefOid":"'"$head"'","baseRefName":"main"}}]'
  exit 0
fi
echo "unexpected gh args: $@" >&2
exit 2
"#,
            gh_log.display(),
            repo.display()
        ),
    );
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    let mut stdout = Vec::new();

    let code = ship_command(
        ShipCommandArgs {
            allow_unserved_lanes: Vec::new(),
            allow_unreachable_triggers: Vec::new(),
            skip_landability: true,
            pr: None,
            base: "main".to_owned(),
            auto_create_base: None,
            no_warm: true,
            resume_from: None,
            merge_command: None,
            merge_result: Some(MergeResult::Success),
            gh_command: Some(gh),
            pr_snapshot_file: None,
            allow_unreachable_targets: false,
            allow_fleet_epoch_drift: false,
            skip_targets: Vec::new(),
            targets: Vec::new(),
            adopt_head: false,
            steward_handoff: None,
            invocation: ShipInvocation::Direct,
            foreground: true,
            arm_auto_merge: crate::app::cli::ArmRequest::Off,
            leave_unarmed: false,
            body: None,
            body_append: None,
            stacked_on: None,
            not_stacked: false,
            next_steps: None,
        },
        &loaded_config(temp.path()),
        &repo,
        &paths,
        true,
        &mut stdout,
    )
    .expect("ship command");

    assert_eq!(code, ExitCode::SUCCESS);
    let output: serde_json::Value = serde_json::from_slice(&stdout).expect("json");
    assert_eq!(output["pr"], 88);
    assert_eq!(
        output["ship_state"]["pr_url"],
        "https://github.com/o/r/pull/88"
    );
    assert_eq!(output["ship_state"]["pr_title"], "Existing PR");
    assert!(
        String::from_utf8_lossy(
            &crate::supervised::git_supervised()
                .args(["show-ref", "refs/heads/feature/test"])
                .current_dir(&remote)
                .output()
                .expect("show-ref")
                .stdout
        )
        .contains("refs/heads/feature/test")
    );
    assert!(
        std::fs::read_to_string(gh_log)
            .expect("gh log")
            .contains("pr list")
    );
}

/// The text a new pull request opens with, given `--body` or not.
#[cfg(unix)]
fn opened_body(body: Option<&str>) -> String {
    let temp = tempfile::tempdir().expect("tempdir");
    let (repo, remote) = (temp.path().join("repo"), temp.path().join("remote.git"));
    seed_repo_with_local_origin(&repo, &remote);
    for name in ["one", "two"] {
        std::fs::write(repo.join(name), "x\n").expect("file");
        git(&["add", "."], &repo);
        git(&["commit", "-q", "-m", &format!("Add {name}")], &repo);
    }
    let sent = temp.path().join("sent.md");
    let gh = temp.path().join("gh");
    fake_gh(
        &gh,
        &format!(
            r#"
if [ "$2" = "create" ]; then
  while [ "$1" != "--body" ]; do shift; done
  printf '%s' "$2" > "{}"
  echo 'https://github.com/o/r/pull/89'
else
  echo '{{"number":89,"url":"https://github.com/o/r/pull/89","title":"t","state":"OPEN","headRefName":"feature/test","headRefOid":"abc","baseRefName":"main"}}'
fi
"#,
            sent.display()
        ),
    );
    let policy = crate::lane_policy::LanePolicy {
        advisory_targets: std::iter::once("mac".to_owned()).collect(),
        ..Default::default()
    };
    super::create_current_branch_pr(
        &loaded_config(temp.path()),
        &repo,
        Some(&gh),
        "feature/test",
        "main",
        &policy,
        body,
    )
    .expect("pull request");
    std::fs::read_to_string(sent).expect("body")
}

#[test]
#[cfg(unix)]
fn a_given_body_opens_the_pull_request_without_the_commit_messages() {
    let given = "Why it matters.\n\nTests: 3.\n";
    assert_eq!(opened_body(Some(given)), given);
    let composed = opened_body(None);
    assert!(
        composed.contains("### Add one")
            && composed.contains("Advisory lanes")
            && composed.contains("## PR size"),
        "{composed}"
    );
}

#[test]
#[cfg(unix)]
// Two lines over the limit purely from the landability fields added to the
// args literal; the test itself did not get more complex.
#[allow(clippy::too_many_lines)]
fn ship_command_without_pr_creates_pr_when_none_exists() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let remote = temp.path().join("remote.git");
    seed_repo_with_local_origin(&repo, &remote);
    std::fs::write(repo.join("feature.txt"), "feature\n").expect("feature");
    git(&["add", "."], &repo);
    git(
        &[
            "commit",
            "-q",
            "-m",
            "Add autopilot",
            "-m",
            "Context\n\nLane-Policy: mac=advisory",
        ],
        &repo,
    );
    let gh = temp.path().join("gh");
    let gh_log = temp.path().join("gh.log");
    fake_gh(
        &gh,
        &format!(
            r#"
echo "$@" >> "{}"
if [ "$1" = "pr" ] && [ "$2" = "list" ]; then
  echo '[]'
  exit 0
fi
if [ "$1" = "pr" ] && [ "$2" = "create" ]; then
  echo 'https://github.com/o/r/pull/89'
  exit 0
fi
if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  head=$(git -C "{}" rev-parse HEAD)
  echo '{{"number":89,"url":"https://github.com/o/r/pull/89","title":"Add autopilot","state":"OPEN","headRefName":"feature/test","headRefOid":"'"$head"'","baseRefName":"develop/test"}}'
  exit 0
fi
echo "unexpected gh args: $@" >&2
exit 2
"#,
            gh_log.display(),
            repo.display()
        ),
    );
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    let mut stdout = Vec::new();

    let code = ship_command(
        ShipCommandArgs {
            allow_unserved_lanes: Vec::new(),
            allow_unreachable_triggers: Vec::new(),
            skip_landability: true,
            pr: None,
            base: "develop/test".to_owned(),
            auto_create_base: None,
            no_warm: true,
            resume_from: None,
            merge_command: None,
            merge_result: Some(MergeResult::Success),
            gh_command: Some(gh),
            pr_snapshot_file: None,
            allow_unreachable_targets: false,
            allow_fleet_epoch_drift: false,
            skip_targets: Vec::new(),
            targets: Vec::new(),
            adopt_head: false,
            steward_handoff: None,
            invocation: ShipInvocation::Direct,
            foreground: true,
            arm_auto_merge: crate::app::cli::ArmRequest::Off,
            leave_unarmed: false,
            body: None,
            body_append: None,
            stacked_on: None,
            not_stacked: false,
            next_steps: None,
        },
        &loaded_config(temp.path()),
        &repo,
        &paths,
        true,
        &mut stdout,
    )
    .expect("ship command");

    assert_eq!(code, ExitCode::SUCCESS);
    let output: serde_json::Value = serde_json::from_slice(&stdout).expect("json");
    assert_eq!(output["pr"], 89);
    assert_eq!(output["ship_state"]["base_branch"], "develop/test");
    assert_eq!(output["ship_state"]["pr_title"], "Add autopilot");
    assert!(
        String::from_utf8_lossy(
            &crate::supervised::git_supervised()
                .args(["show-ref", "refs/heads/develop/test"])
                .current_dir(&remote)
                .output()
                .expect("show-ref")
                .stdout
        )
        .contains("refs/heads/develop/test")
    );
    let log = std::fs::read_to_string(gh_log).expect("gh log");
    assert!(log.contains("pr list"));
    assert!(log.contains("pr create"));
    assert!(log.contains("pr view"));
    assert!(log.contains("Lane-Policy: mac=advisory"));
    assert!(log.contains("## Advisory lanes"));
    assert!(log.contains("`mac` (overridden via Lane-Policy trailer)"));
}

/// Run a foreground ship of PR 44 against `repo`'s current HEAD with a merge
/// that fails, so the ship-state stays active for a second run to drift from.
#[cfg(unix)]
fn ship_pr_44_keeping_state(
    temp: &std::path::Path,
    repo: &std::path::Path,
    paths: &RuntimePaths,
) -> Result<(ExitCode, String), String> {
    let head = git_capture(&["rev-parse", "HEAD"], repo);
    let snapshot = temp.join("pr-44.json");
    std::fs::write(
        &snapshot,
        format!(r#"{{"state":"OPEN","headRefName":"feature/test","headRefOid":"{head}"}}"#),
    )
    .expect("write snapshot");
    let mut stdout = Vec::new();
    ship_command(
        ShipCommandArgs {
            allow_unserved_lanes: Vec::new(),
            allow_unreachable_triggers: Vec::new(),
            skip_landability: true,
            pr: Some(44),
            base: "main".to_owned(),
            auto_create_base: None,
            no_warm: true,
            resume_from: None,
            merge_command: None,
            merge_result: Some(MergeResult::Failure),
            gh_command: None,
            pr_snapshot_file: Some(snapshot),
            allow_unreachable_targets: false,
            allow_fleet_epoch_drift: false,
            skip_targets: Vec::new(),
            targets: Vec::new(),
            adopt_head: false,
            steward_handoff: None,
            invocation: ShipInvocation::Direct,
            foreground: true,
            arm_auto_merge: crate::app::cli::ArmRequest::Off,
            leave_unarmed: false,
            body: None,
            body_append: None,
            stacked_on: None,
            not_stacked: false,
            next_steps: None,
        },
        &loaded_config(temp),
        repo,
        paths,
        true,
        &mut stdout,
    )
    .map(|code| (code, String::from_utf8_lossy(&stdout).into_owned()))
    .map_err(|failure| format!("{failure:?}"))
}

#[cfg(unix)]
#[test]
fn ship_command_adopts_a_fast_forwarded_head_without_the_flag() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    let (code, output) = ship_pr_44_keeping_state(temp.path(), &repo, &paths).expect("first ship");
    assert_eq!(code, ExitCode::SUCCESS, "{output}");
    let store = ShipStateStore::new(paths.state_dir.join("ship")).expect("store");
    let old = store.get(44).expect("state kept").head_sha;

    // The branch moves forward with a normal commit: no amend, no force-push.
    git(&["commit", "-q", "--allow-empty", "-m", "follow-up"], &repo);
    let new = git_capture(&["rev-parse", "HEAD"], &repo);
    assert_ne!(old, new);

    let (code, output) = ship_pr_44_keeping_state(temp.path(), &repo, &paths)
        .expect("a fast-forward must be adopted, not refused as SHA drift");
    assert_eq!(code, ExitCode::SUCCESS, "{output}");
    assert_eq!(store.get(44).expect("state").head_sha, new);
}

#[cfg(unix)]
#[test]
fn ship_command_still_refuses_rewritten_history_without_the_flag() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    git(&["commit", "-q", "--allow-empty", "-m", "pr work"], &repo);
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    let (code, output) = ship_pr_44_keeping_state(temp.path(), &repo, &paths).expect("first ship");
    assert_eq!(code, ExitCode::SUCCESS, "{output}");

    git(
        &[
            "commit",
            "-q",
            "--allow-empty",
            "--amend",
            "-m",
            "rewritten",
        ],
        &repo,
    );
    let error = ship_pr_44_keeping_state(temp.path(), &repo, &paths)
        .expect_err("rewritten history still requires explicit --adopt-head");
    assert!(error.contains("SHA drift"), "{error}");
    assert!(error.contains("--adopt-head"), "{error}");
}

#[test]
#[cfg(unix)]
fn ship_command_refuses_to_push_a_branch_another_session_has_claimed() {
    crate::app::claim_cmd::TEST_FENCE_ON.with(|on| on.set(true));
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let gh = temp.path().join("gh");
    let gh_log = temp.path().join("gh.log");
    fake_gh(
        &gh,
        &format!(
            r#"
echo "$@" >> "{}"
if [ "$1 $2" = "pr list" ]; then echo '[]'; exit 0; fi
case "$2" in
  repos/danielraffel/pulp/pulls\?state=open\&head=danielraffel:feature/test) echo 88; exit 0 ;;
esac
if [ "$3" = "repos/danielraffel/pulp/issues/88/comments" ]; then
  echo '{{"id":1,"type":"Bot","association":"NONE","at":"2026-11-16T18:17:00Z","body":"repair-claim: team-lead (repair-88) until 2999-01-01T00:00Z"}}'
  exit 0
fi
echo "unexpected gh args: $@" >&2
exit 2
"#,
            gh_log.display()
        ),
    );
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    let mut stdout = Vec::new();

    let failure = ship_command(
        ShipCommandArgs {
            allow_unserved_lanes: Vec::new(),
            allow_unreachable_triggers: Vec::new(),
            skip_landability: true,
            pr: None,
            base: "main".to_owned(),
            auto_create_base: None,
            no_warm: true,
            resume_from: None,
            merge_command: None,
            merge_result: Some(MergeResult::Success),
            gh_command: Some(gh),
            pr_snapshot_file: None,
            allow_unreachable_targets: false,
            allow_fleet_epoch_drift: false,
            skip_targets: Vec::new(),
            targets: Vec::new(),
            adopt_head: false,
            steward_handoff: None,
            invocation: ShipInvocation::Direct,
            foreground: true,
            arm_auto_merge: crate::app::cli::ArmRequest::Off,
            leave_unarmed: false,
            body: None,
            body_append: None,
            stacked_on: None,
            not_stacked: false,
            next_steps: None,
        },
        &loaded_config(temp.path()),
        &repo,
        &paths,
        true,
        &mut stdout,
    )
    .expect_err("a foreign live claim refuses the push");
    crate::app::claim_cmd::TEST_FENCE_ON.with(|on| on.set(false));

    assert!(
        failure
            .message
            .contains("claim-fence: refusing push to danielraffel/pulp feature/test"),
        "{}",
        failure.message
    );
    assert!(
        failure.message.contains("by team-lead"),
        "{}",
        failure.message
    );
}
