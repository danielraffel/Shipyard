// Everything that drives a fake `gh` is unix-only, because the stand-in is a
// shell script. Under `-D warnings` an ungated helper that only unix tests call
// is a dead-code error on Windows, so the gating has to match the tests exactly.
#[cfg(unix)]
use std::collections::BTreeMap;

#[cfg(unix)]
use super::apply_native_arm_backstop;
use super::steward_declines_ownership;
#[cfg(unix)]
use crate::app::merge_steward_cmd::{ObservedPr, PrReport, RepoObservation, parse_pr};
#[cfg(unix)]
use crate::cloud::GitHubActions;
use crate::merge_steward::StewardDecision;
#[cfg(unix)]
use crate::merge_steward::{CapacityPreemptionPolicy, RequiredCheck};

/// The authority stand-in for tests that do not exercise the HOLD gate.
#[cfg(unix)]
#[allow(clippy::unnecessary_wraps)] // Matches the gate's signature.
fn no_authority_needed() -> Result<(), super::ArmAuthorityRefusal> {
    Ok(())
}

/// A `gh` stand-in: one shell script that answers the queue-state read and the
/// arm mutation by matching on its own argv, and appends every call to a log.
#[cfg(unix)]
fn fake_gh(temp: &tempfile::TempDir, body: &str) -> GitHubActions {
    let path = temp.path().join("gh");
    // The carried-commit guard's compare: by default the candidate carries no
    // commit. `# CARRIED_COMMITS` lets a fixture answer it itself.
    let carried_shim = if body.contains("# CARRIED_COMMITS") {
        ""
    } else {
        "case \"$*\" in *\"/compare/\"*\"total_commits\"*) printf '%s' '{\"total\":0,\"shas\":[]}'; exit 0;; esac\n"
    };
    let head = if body.contains("pulls/8678") {
        "f0fb2fb38ef5c900efad7ea0630906f081db53a9"
    } else {
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    };
    let base_shim = super::super::tests::base_mergeability_shim(body, head);
    crate::test_support::write_executable_script(
        &path,
        &format!("#!/bin/sh\nset -eu\n{carried_shim}{base_shim}{body}\n"),
    );
    let config = crate::config::LoadedConfig {
        data: toml::Table::new(),
        global_dir: temp.path().join("global"),
        project_dir: None,
        local_dir: None,
        local_overlay_source: crate::config::LocalOverlaySource::None,
    };
    GitHubActions::from_loaded_config(temp.path(), &config).with_gh_binary_for_tests(path)
}

/// Script that logs argv, then answers a never-armed state and an accepted arm.
#[cfg(unix)]
fn never_armed_then_arms(log: &str) -> String {
    format!(
        r#"printf '%s\n' "$*" >> '{log}'
case "$*" in
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"baseRefName":"main","timelineItems":{{"filteredCount":0,"pageInfo":{{"hasNextPage":false}},"nodes":[]}}}}}}}}}}'; exit 0 ;;
  *enablePullRequestAutoMerge*)
    printf '%s' '{{"data":{{"enablePullRequestAutoMerge":{{"pullRequest":{{"number":42}}}}}}}}' ;;
  *isInMergeQueue*)
    printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"number":42,"state":"OPEN","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","isInMergeQueue":false,"mergeQueueEntry":null,"autoMergeRequest":null,"timelineItems":{{"pageInfo":{{"hasPreviousPage":false}},"nodes":[]}}}}}}}}}}' ;;
  *contents/.shipyard/config.toml*)
    printf '[auto_merge]\narm_requires_head_approval = false\n' ;;
  *) printf '%s' '{{}}' ;;
esac"#
    )
}

/// Script whose queue-state read reports the PR as ejected on this exact head.
#[cfg(unix)]
fn ejected_same_head(log: &str) -> String {
    format!(
        r#"printf '%s\n' "$*" >> '{log}'
case "$*" in
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"baseRefName":"main","timelineItems":{{"filteredCount":0,"pageInfo":{{"hasNextPage":false}},"nodes":[]}}}}}}}}}}'; exit 0 ;;
  *isInMergeQueue*)
    printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"number":42,"state":"OPEN","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","isInMergeQueue":false,"mergeQueueEntry":null,"autoMergeRequest":null,"timelineItems":{{"pageInfo":{{"hasPreviousPage":false}},"nodes":[{{"__typename":"AddedToMergeQueueEvent","createdAt":"2026-09-01T00:00:00Z","actor":{{"login":"a"}}}},{{"__typename":"RemovedFromMergeQueueEvent","createdAt":"2026-09-02T00:00:00Z","reason":"failed_checks","actor":{{"login":"a"}}}}]}}}}}}}}}}' ;;
  *contents/.shipyard/config.toml*)
    printf '%s\n' 'gh: Not Found (HTTP 404)' >&2; exit 1 ;;
  *) printf '%s' '{{}}' ;;
esac"#
    )
}

#[cfg(unix)]
fn pr_row(overrides: &serde_json::Value) -> ObservedPr {
    let mut row = serde_json::json!({
        "id": "PR_node42",
        "number": 42,
        "state": "OPEN",
        "isDraft": false,
        "baseRefName": "main",
        "headRefOid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "headRefName": "feature",
        "mergeStateStatus": "CLEAN",
        "autoMergeRequest": null,
        "labels": [],
    });
    if let (Some(base), Some(extra)) = (row.as_object_mut(), overrides.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    parse_pr(&row, &BTreeMap::new()).expect("PR row")
}

#[cfg(unix)]
fn observation(pr: ObservedPr, allow_auto_merge: bool) -> RepoObservation {
    RepoObservation {
        repo: "owner/repo".to_owned(),
        base: "main".to_owned(),
        allow_auto_merge,
        merge_queue: true,
        required_checks: vec![RequiredCheck {
            context: "macos".to_owned(),
            app_id: None,
        }],
        prs: vec![pr],
        runs: Vec::new(),
        merge_group_heads: BTreeMap::new(),
        merge_group_enqueued_at: BTreeMap::new(),
        base_sha: None,
        capacity_preemption_policy: CapacityPreemptionPolicy::pulp(),
        preemption_error: None,
        merge_queue_grouping: None,
    }
}

#[cfg(unix)]
fn report(decision: StewardDecision) -> Vec<PrReport> {
    vec![PrReport {
        number: 42,
        head_sha: "a".repeat(40),
        decision,
        mutation: None,
        error: None,
        blocked: crate::app::merge_steward_cmd::blocked_on::Stall::default(),
        required_checks: Vec::new(),
    }]
}

// ---------------------------------------------------------------------------
// Ownership split — the backstop must never contend with the enqueue path
// ---------------------------------------------------------------------------

#[test]
fn only_unmanaged_and_handoff_missing_are_the_backstops_business() {
    assert!(steward_declines_ownership(&StewardDecision::Unmanaged));
    assert!(steward_declines_ownership(&StewardDecision::HandoffMissing));
    // Everything else means the managed path owns the PR: it is acting now, or
    // deliberately waiting. Arming underneath it would contend with it.
    for owned in [
        StewardDecision::ArmMergeQueue,
        StewardDecision::Queued { position: 0 },
        StewardDecision::OptedOut,
        StewardDecision::Draft,
        StewardDecision::InvalidHead,
        StewardDecision::WaitingRequired {
            contexts: vec!["macos".to_owned()],
        },
        StewardDecision::RequiredFailed {
            contexts: vec!["macos".to_owned()],
        },
        StewardDecision::RerunTransient { run_ids: vec![1] },
        StewardDecision::ProvenanceBlocked {
            labels: vec!["5·unresolved".to_owned()],
        },
        StewardDecision::NeedsUpdate {
            merge_state: "DIRTY".to_owned(),
        },
    ] {
        assert!(
            !steward_declines_ownership(&owned),
            "{owned:?} is owned by the managed path"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_pr_the_steward_will_enqueue_is_never_armed_by_the_backstop() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
    let observation = observation(pr_row(&serde_json::json!({})), true);
    let (status, unhealthy) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::ArmMergeQueue),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(!unhealthy);
    assert!(status.results.is_empty(), "{status:?}");
    assert!(status.policy.contains("no candidates"));
    // Not one GitHub call: the candidate filter is free.
    assert!(!log.exists(), "the backstop read GitHub for a managed PR");
}

// ---------------------------------------------------------------------------
// The happy path
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn an_unmanaged_green_unarmed_pr_is_armed_with_merge() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
    let observation = observation(pr_row(&serde_json::json!({})), true);
    let (status, unhealthy) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(!unhealthy, "{status:?}");
    assert_eq!(status.results.len(), 1);
    assert_eq!(status.results[0].outcome, "armed");
    assert_eq!(status.results[0].number, 42);
    let calls = std::fs::read_to_string(&log).expect("log");
    assert!(calls.contains("mergeMethod:MERGE"), "{calls}");
    assert!(calls.contains("id=PR_node42"), "{calls}");
    // A first arm is bound to the observed head, or the arm guard refuses it.
    assert!(calls.contains("expectedHeadOid:$head"), "{calls}");
    assert!(
        calls.contains("head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        "{calls}"
    );
    // Never a squash: it folds the version-bump marker commit in.
    assert!(!calls.to_ascii_lowercase().contains("squash"), "{calls}");
}

/// A green candidate whose tiered `macos` check ran only its deferred tier is
/// skipped with the fix, and nothing is armed.
#[cfg(unix)]
#[test]
fn the_backstop_defers_when_the_live_head_conflicts_with_base() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let script = never_armed_then_arms(&log.display().to_string()).replacen(
        "case \"$*\" in",
        r#"case "$*" in
        *potentialMergeCommit*) printf '%s' '{"data":{"repository":{"mergeQueue":{"entries":{"pageInfo":{"hasNextPage":false},"nodes":[]}},"ref":{"target":{"oid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}},"pullRequest":{"number":42,"state":"OPEN","isDraft":false,"baseRefName":"main","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","mergeable":"CONFLICTING","mergeStateStatus":"DIRTY","potentialMergeCommit":null}}}}' ;;"#,
        1,
    );
    let actions = fake_gh(&temp, &script);
    let observation = observation(pr_row(&serde_json::json!({})), true);
    let (status, unhealthy) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(!unhealthy, "{status:?}");
    assert_eq!(status.results[0].outcome, "skipped");
    assert_eq!(
        status.results[0].skip,
        Some(crate::auto_arm::ArmSkip::NotArmReady {
            merge_state: "CONFLICTING".to_owned(),
        })
    );
    assert!(
        !std::fs::read_to_string(log)
            .unwrap()
            .contains("enablePullRequestAutoMerge")
    );
}

#[cfg(unix)]
#[test]
fn the_backstop_never_arms_a_deferred_head() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let summary = r#"{\"schema\":\"shipyard-test-tier/v1\",\"check\":\"macos\",\"tier\":\"deferred\",\"run_id\":700,\"run_attempt\":1,\"trigger\":\"pull_request\",\"actor\":\"author\",\"full_lane_workflow\":\"build.yml\"}"#;
    let script = never_armed_then_arms(&log.display().to_string()).replacen(
        "case \"$*\" in\n",
        &format!(
            r#"case "$*" in
  *contents/.shipyard/config.toml*) printf '%s\n' '[queue]' 'tiered_required_checks = ["macos"]' 'tier_record_app = "pulp-tier-records"' ;;
  *"commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/check-runs"*) printf '%s' '[{{"total_count":2,"check_runs":[{{"id":9,"name":"macos","status":"completed","app":{{"slug":"github-actions"}}}},{{"id":750,"name":"shipyard-test-tier/macos","status":"completed","app":{{"slug":"pulp-tier-records"}},"output":{{"summary":"{summary}"}}}}]}}]' ;;
  *actions/jobs/9*) printf '%s' '{{"id":9,"run_id":700,"run_attempt":1}}' ;;
"#
        ),
        1,
    );
    let actions = fake_gh(&temp, &script);
    let observation = observation(pr_row(&serde_json::json!({})), true);
    let (status, unhealthy) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(!unhealthy, "{status:?}");
    assert_eq!(status.results[0].outcome, "skipped");
    match &status.results[0].skip {
        Some(crate::auto_arm::ArmSkip::DeferredTier { detail }) => assert!(
            detail.contains("dispatch `build.yml` with `pr_number=42` as the fleet App and wait for the full lane"),
            "{detail}"
        ),
        other => panic!("expected a deferred-tier skip, got {other:?}"),
    }
    let calls = std::fs::read_to_string(&log).expect("log");
    assert!(!calls.contains("enablePullRequestAutoMerge"), "{calls}");
}

/// Audit mode is the default for the steward, and it must mutate nothing.
#[cfg(unix)]
#[test]
fn without_apply_the_backstop_reports_would_arm_and_mutates_nothing() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
    let observation = observation(pr_row(&serde_json::json!({})), true);
    let (status, unhealthy) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        false,
        no_authority_needed,
    );
    assert!(!unhealthy);
    assert_eq!(status.results[0].outcome, "would_arm");
    let calls = std::fs::read_to_string(&log).expect("log");
    assert!(
        !calls.contains("enablePullRequestAutoMerge"),
        "audit mode issued a mutation: {calls}"
    );
}

// ---------------------------------------------------------------------------
// Refusals
// ---------------------------------------------------------------------------

/// The reason the cheap row is not enough: it carries no timeline, so it cannot
/// tell never-armed from ejected-on-this-head. Re-arming the latter re-enqueues
/// it, and under ALLGREEN that fails every batch-mate with it.
#[cfg(unix)]
#[test]
fn a_candidate_the_queue_ejected_on_this_head_is_confirmed_and_refused() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &ejected_same_head(&log.display().to_string()));
    let observation = observation(pr_row(&serde_json::json!({})), true);
    let (status, unhealthy) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(!unhealthy, "an ejection is a normal outcome: {status:?}");
    assert_eq!(status.results[0].outcome, "skipped");
    let calls = std::fs::read_to_string(&log).expect("log");
    assert!(
        !calls.contains("enablePullRequestAutoMerge"),
        "re-armed an ejected head: {calls}"
    );
}

#[cfg(unix)]
#[test]
fn a_draft_is_filtered_before_any_github_read() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
    let observation = observation(pr_row(&serde_json::json!({"isDraft": true})), true);
    let (status, _) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(status.results.is_empty());
    assert!(!log.exists(), "read GitHub for a draft");
}

#[cfg(unix)]
#[test]
fn a_pr_whose_required_checks_are_failing_is_filtered_before_any_github_read() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
    // BLOCKED is GitHub's own verdict for a failing/missing required check.
    let observation = observation(
        pr_row(&serde_json::json!({"mergeStateStatus": "BLOCKED"})),
        true,
    );
    let (status, _) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(status.results.is_empty(), "{status:?}");
    assert!(!log.exists(), "read GitHub for a BLOCKED PR");
}

#[cfg(unix)]
#[test]
fn an_already_armed_pr_is_filtered_so_repeated_passes_are_idempotent() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
    let observation = observation(
        pr_row(&serde_json::json!({"autoMergeRequest": {"enabledAt": "2026-09-25T00:00:00Z"}})),
        true,
    );
    let (status, _) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(status.results.is_empty(), "{status:?}");
    assert!(!log.exists(), "read GitHub for an already-armed PR");
}

#[cfg(unix)]
#[test]
fn the_opt_out_label_excludes_a_pr_from_the_backstop() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
    let observation = observation(
        pr_row(&serde_json::json!({"labels": [{"name": "shipyard:no-auto-merge"}]})),
        true,
    );
    let (status, _) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(status.results.is_empty(), "{status:?}");
    assert!(!log.exists());
}

/// A `shipyard:hold` pull request is never armed by the backstop, whatever
/// the opt-out label is; without the label the same row arms.
#[cfg(unix)]
#[test]
fn a_shipyard_hold_label_excludes_a_pr_from_the_backstop() {
    for (labels, arms) in [
        (serde_json::json!([]), true),
        (serde_json::json!([{"name": "shipyard:hold"}]), false),
        (serde_json::json!([{"name": "Shipyard:Hold"}]), false),
    ] {
        let temp = tempfile::tempdir().expect("temp");
        let log = temp.path().join("calls.log");
        let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
        let observation = observation(pr_row(&serde_json::json!({ "labels": labels })), true);
        let (status, _) = apply_native_arm_backstop(
            &actions,
            &observation,
            &report(StewardDecision::Unmanaged),
            "steward:skip",
            true,
            no_authority_needed,
        );
        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(
            calls.contains("enablePullRequestAutoMerge"),
            arms,
            "{labels}: {status:?}\n{calls}"
        );
        if !arms {
            assert!(status.results.is_empty(), "{labels}: {status:?}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_repo_without_native_auto_merge_declines_the_whole_pass() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
    let observation = observation(pr_row(&serde_json::json!({})), false);
    let (status, unhealthy) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(!unhealthy);
    assert!(status.policy.contains("does not allow native auto-merge"));
    assert!(status.results.is_empty());
    assert!(!log.exists());
}

/// A no-queue base is never armed, whether or not GitHub would allow it and
/// whether or not the steward could merge it itself.
#[cfg(unix)]
#[test]
fn a_no_queue_base_is_not_applicable_and_arms_nothing() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
    let mut observation = observation(pr_row(&serde_json::json!({})), true);
    observation.merge_queue = false;
    observation.required_checks.push(RequiredCheck {
        context: "review-verdict".to_owned(),
        app_id: Some(15368),
    });
    for apply in [false, true] {
        let (status, unhealthy) = apply_native_arm_backstop(
            &actions,
            &observation,
            &report(StewardDecision::Unmanaged),
            "shipyard:no-auto-merge",
            apply,
            no_authority_needed,
        );
        assert!(!unhealthy, "{status:?}");
        assert!(status.policy.starts_with("not applicable:"), "{status:?}");
        assert!(status.results.is_empty(), "{status:?}");
    }
    assert!(!log.exists(), "no GitHub call at all");
}

/// An unreadable state is not an unarmed state, and it is worth a nonzero exit:
/// the pass could not do its job.
#[cfg(unix)]
#[test]
fn an_unreadable_queue_state_arms_nothing_and_is_reported_unhealthy() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(
        &temp,
        &format!(
            r#"printf '%s\n' "$*" >> '{}'
case "$*" in
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"baseRefName":"main","timelineItems":{{"filteredCount":0,"pageInfo":{{"hasNextPage":false}},"nodes":[]}}}}}}}}}}'; exit 0 ;;
  *isInMergeQueue*) echo 'HTTP 502' >&2; exit 1 ;;
  *contents/.shipyard/config.toml*)
    printf '%s\n' 'gh: Not Found (HTTP 404)' >&2; exit 1 ;;
  *) printf '%s' '{{}}' ;;
esac"#,
            log.display()
        ),
    );
    let observation = observation(pr_row(&serde_json::json!({})), true);
    let (status, unhealthy) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(unhealthy, "{status:?}");
    assert_eq!(status.results[0].outcome, "skipped");
    assert!(
        status.results[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("refusing to arm blind")),
        "{status:?}"
    );
    let calls = std::fs::read_to_string(&log).expect("log");
    assert!(!calls.contains("enablePullRequestAutoMerge"), "{calls}");
}

/// The guard refuses exactly the states this pass refuses, so its refusal is
/// agreement — reported, not a failure, and never overridden.
#[cfg(unix)]
#[test]
fn a_queue_arm_guard_refusal_is_agreement_not_a_failure() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(
        &temp,
        &format!(
            r#"printf '%s\n' "$*" >> '{}'
case "$*" in
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"baseRefName":"main","timelineItems":{{"filteredCount":0,"pageInfo":{{"hasNextPage":false}},"nodes":[]}}}}}}}}}}'; exit 0 ;;
  *enablePullRequestAutoMerge*)
    echo 'queue-arm-guard: refusing: PR #42 is already in the merge queue' >&2; exit 1 ;;
  *isInMergeQueue*)
    printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"number":42,"state":"OPEN","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","isInMergeQueue":false,"mergeQueueEntry":null,"autoMergeRequest":null,"timelineItems":{{"pageInfo":{{"hasPreviousPage":false}},"nodes":[]}}}}}}}}}}' ;;
  *contents/.shipyard/config.toml*)
    printf '[auto_merge]\narm_requires_head_approval = false\n' ;;
  *) printf '%s' '{{}}' ;;
esac"#,
            log.display()
        ),
    );
    let observation = observation(pr_row(&serde_json::json!({})), true);
    let (status, unhealthy) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(
        !unhealthy,
        "a guard refusal must not fail the pass: {status:?}"
    );
    assert_eq!(status.results[0].outcome, "skipped");
    assert!(status.results[0].error.is_none(), "{status:?}");
    // Exactly one attempt: no retry, and no override.
    let calls = std::fs::read_to_string(&log).expect("log");
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.contains("enablePullRequestAutoMerge"))
            .count(),
        1,
        "{calls}"
    );
    assert!(!calls.contains("GHAPP_ALLOW_QUEUE_REARM"), "{calls}");
}

// ---------------------------------------------------------------------------
// Head approval
// ---------------------------------------------------------------------------

/// Script for a never-armed PR on a repository whose base requires head
/// approval, with `reviews` as the flattened review records `gh` would print.
#[cfg(unix)]
fn approval_required(log: &str, reviews: &str) -> String {
    format!(
        r#"printf '%s\n' "$*" >> '{log}'
case "$*" in
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"baseRefName":"main","timelineItems":{{"filteredCount":0,"pageInfo":{{"hasNextPage":false}},"nodes":[]}}}}}}}}}}'; exit 0 ;;
  *enablePullRequestAutoMerge*)
    printf '%s' '{{"data":{{"enablePullRequestAutoMerge":{{"pullRequest":{{"number":42}}}}}}}}' ;;
  *isInMergeQueue*)
    printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"number":42,"state":"OPEN","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","isInMergeQueue":false,"mergeQueueEntry":null,"autoMergeRequest":null,"timelineItems":{{"pageInfo":{{"hasPreviousPage":false}},"nodes":[]}}}}}}}}}}' ;;
  *contents/.shipyard/config.toml*)
    printf '[auto_merge]\narm_requires_head_approval = true\nreviewer_identities = ["someone"]\n' ;;
  *pulls/42/reviews*)
    printf '%s' '{reviews}' ;;
  *issues/42/comments*)
    printf '' ;;
  *) printf '%s' '{{}}' ;;
esac"#
    )
}

/// The backstop arms green, unarmed pull requests nobody handed to the
/// steward, so it is exactly where a rebased, unreviewed head would be
/// re-armed. On a repository that arms only approved heads it must not.
#[cfg(unix)]
#[test]
fn the_backstop_leaves_an_unapproved_head_disarmed() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &approval_required(&log.display().to_string(), ""));
    let observation = observation(pr_row(&serde_json::json!({})), true);
    let (status, unhealthy) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(!unhealthy, "{status:?}");
    assert_eq!(status.results[0].outcome, "skipped");
    assert!(
        matches!(
            status.results[0].skip,
            Some(crate::auto_arm::ArmSkip::HeadNotApproved { .. })
        ),
        "{status:?}"
    );
    let calls = std::fs::read_to_string(&log).expect("log");
    assert!(
        calls.contains("contents/.shipyard/config.toml?ref=main"),
        "{calls}"
    );
    assert!(!calls.contains("enablePullRequestAutoMerge"), "{calls}");
}

/// The backstop reads the base policy as strictly as the steward's enqueue and
/// its unapproved-admission sweep: an absent config is not "approval not
/// required", so nothing is armed and the pass reports the error. (Before, the
/// backstop armed here and the sweep, failing closed, disarmed it again.)
#[cfg(unix)]
#[test]
fn an_absent_base_policy_arms_nothing() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(
        &temp,
        &never_armed_then_arms(&log.display().to_string()).replace(
            "printf '[auto_merge]\\narm_requires_head_approval = false\\n' ;;",
            "printf '%s\\n' 'gh: Not Found (HTTP 404)' >&2; exit 1 ;;",
        ),
    );
    let observation = observation(pr_row(&serde_json::json!({})), true);
    let (status, unhealthy) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(unhealthy, "{status:?}");
    assert_eq!(status.results[0].outcome, "skipped", "{status:?}");
    assert!(
        status.results[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("approval policy is required")),
        "{status:?}"
    );
    let calls = std::fs::read_to_string(&log).expect("log");
    assert!(calls.contains("contents/.shipyard/config.toml"), "{calls}");
    assert!(!calls.contains("enablePullRequestAutoMerge"), "{calls}");
}

/// Control on the same instrument: an approving review of this head arms it.
#[cfg(unix)]
#[test]
fn the_backstop_arms_a_head_with_an_approving_review() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let review = r#"{"login":"someone","type":"User","at":"2026-10-04T01:00:00Z","state":"APPROVED","commit_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#;
    let actions = fake_gh(
        &temp,
        &approval_required(&log.display().to_string(), review),
    );
    let observation = observation(pr_row(&serde_json::json!({})), true);
    let (status, unhealthy) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(!unhealthy, "{status:?}");
    assert_eq!(status.results[0].outcome, "armed", "{status:?}");
    let calls = std::fs::read_to_string(&log).expect("log");
    assert_eq!(
        calls.matches("enablePullRequestAutoMerge").count(),
        1,
        "{calls}"
    );
}

/// A fake `gh` for #8678's real `failed_checks` ejection, whose merge group's
/// required `macos` check concluded `cancelled` on Actions job 7 described by
/// `job`. The repository opts in to same-head re-enqueues on its base.
#[cfg(unix)]
fn ejected_with_cancelled_macos(
    temp: &tempfile::TempDir,
    job: &serde_json::Value,
) -> GitHubActions {
    ejected_with_timeline(temp, job, &timeline_8678(Some("2026-09-22T23:20:00Z"), &[]))
}

/// #8678's real queue-state response, with the current head's first check
/// suite at `arrived` (the capture carries none) and `extra` timeline nodes
/// appended.
#[cfg(unix)]
fn timeline_8678(arrived: Option<&str>, extra: &[serde_json::Value]) -> serde_json::Value {
    let raw = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/github/pr_real_8678_first_environment_ejection.json"
    ))
    .expect("fixture");
    let mut value: serde_json::Value = serde_json::from_str(&raw).expect("fixture JSON");
    let nodes = value
        .pointer_mut("/data/repository/pullRequest/timelineItems/nodes")
        .and_then(serde_json::Value::as_array_mut)
        .expect("nodes");
    for node in nodes.iter_mut() {
        if let Some(at) = arrived
            && node
                .pointer("/commit/oid")
                .and_then(serde_json::Value::as_str)
                == Some("f0fb2fb38ef5c900efad7ea0630906f081db53a9")
        {
            node["commit"]["checkSuites"] = serde_json::json!({"nodes": [{"createdAt": at}]});
        }
    }
    nodes.extend(extra.iter().cloned());
    value
}

#[cfg(unix)]
fn ejected_with_timeline(
    temp: &tempfile::TempDir,
    job: &serde_json::Value,
    timeline: &serde_json::Value,
) -> GitHubActions {
    let dir = temp.path();
    let fixture_path = dir.join("queue_state.json");
    std::fs::write(&fixture_path, timeline.to_string()).expect("timeline");
    let fixture = fixture_path.display().to_string();
    let group = "2410ca497342cfc0264bf5b72713de0b56099a0f";
    let files = [
        ("config", "[queue.environment_requeue]\nenabled = true\n".to_owned()),
        ("rules", "[]".to_owned()),
        ("classic", r#"{"contexts":["macos"]}"#.to_owned()),
        ("pull", r#"{"base":{"ref":"main"}}"#.to_owned()),
        (
            "runs",
            r#"{"total_count":1,"check_runs":[{"id":7,"name":"macos","status":"completed","conclusion":"cancelled","app":{"slug":"github-actions"}}]}"#
                .to_owned(),
        ),
        ("status", r#"{"statuses":[]}"#.to_owned()),
        ("job", job.to_string()),
        (
            "armed",
            r#"{"data":{"enablePullRequestAutoMerge":{"pullRequest":{"number":8678}}}}"#.to_owned(),
        ),
    ];
    for (name, body) in &files {
        std::fs::write(dir.join(name), body).expect("answer");
    }
    let log = dir.join("calls.log");
    let d = dir.display();
    fake_gh(
        temp,
        &format!(
            r#"printf '%s\n' "$*" >> '{log}'
case "$*" in
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"baseRefName":"main","timelineItems":{{"filteredCount":0,"pageInfo":{{"hasNextPage":false}},"nodes":[]}}}}}}}}}}'; exit 0 ;;
  *enablePullRequestAutoMerge*) cat '{d}/armed' ;;
  *isInMergeQueue*) cat '{fixture}' ;;
  *contents/.shipyard/config.toml*) cat '{d}/config' ;;
  *rules/branches/main*) cat '{d}/rules' ;;
  *protection/required_status_checks*) cat '{d}/classic' ;;
  *pulls/8678*) cat '{d}/pull' ;;
  *commits/{group}/check-runs*) cat '{d}/runs' ;;
  *commits/{group}/status*) cat '{d}/status' ;;
  *check-runs/7/annotations*) printf '%s' '[]' ;;
  *actions/jobs/7*) cat '{d}/job' ;;
  *) printf '%s' '{{}}' ;;
esac"#,
            log = log.display()
        ),
    )
}

#[cfg(unix)]
fn run_backstop_on_8678(actions: &GitHubActions) -> super::NativeArmResult {
    let head = "f0fb2fb38ef5c900efad7ea0630906f081db53a9";
    let observation = observation(pr_row(&serde_json::json!({"headRefOid": head})), true);
    let (status, unhealthy) = apply_native_arm_backstop(
        actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(!unhealthy, "{status:?}");
    status.results[0].clone()
}

/// The unattended path for #9650/#9657/#9658: a required job cancelled after
/// 16 minutes with no runner ejected the head. The backstop re-arms that exact
/// head, bound to it with `expectedHeadOid`.
#[cfg(unix)]
#[test]
fn the_backstop_rearms_a_head_ejected_by_a_starved_required_job_at_that_head() {
    let temp = tempfile::tempdir().expect("temp");
    let job = serde_json::json!({"id": 7, "status": "completed", "conclusion": "cancelled",
        "created_at": "2026-09-23T03:30:00Z", "completed_at": "2026-09-23T03:46:00Z",
        "runner_name": "", "steps": []});
    let actions = ejected_with_cancelled_macos(&temp, &job);
    let result = run_backstop_on_8678(&actions);
    assert_eq!(result.outcome, "rearmed_same_head", "{result:?}");
    let calls = std::fs::read_to_string(temp.path().join("calls.log")).expect("log");
    let arm = calls
        .lines()
        .find(|call| call.contains("enablePullRequestAutoMerge"))
        .expect("an arm mutation");
    assert!(arm.contains("expectedHeadOid:$head"), "{arm}");
    assert!(
        arm.contains("head=f0fb2fb38ef5c900efad7ea0630906f081db53a9"),
        "{arm}"
    );
}

/// Negative control: the same ejection, but a runner took the job before it
/// was cancelled. That is not starvation, so the head stays disarmed.
#[cfg(unix)]
#[test]
fn the_backstop_leaves_a_head_disarmed_when_the_cancelled_job_had_a_runner() {
    let temp = tempfile::tempdir().expect("temp");
    let job = serde_json::json!({"id": 7, "status": "completed", "conclusion": "cancelled",
        "created_at": "2026-09-23T03:30:00Z", "completed_at": "2026-09-23T03:46:00Z",
        "runner_name": "studio-pulp-gate-01", "steps": []});
    let actions = ejected_with_cancelled_macos(&temp, &job);
    let result = run_backstop_on_8678(&actions);
    assert_eq!(result.outcome, "skipped", "{result:?}");
    let calls = std::fs::read_to_string(temp.path().join("calls.log")).expect("log");
    assert!(
        calls.contains("actions/jobs/7"),
        "the job was read: {calls}"
    );
    assert!(!calls.contains("enablePullRequestAutoMerge"), "{calls}");
}

#[cfg(unix)]
fn starved_job() -> serde_json::Value {
    serde_json::json!({"id": 7, "status": "completed", "conclusion": "cancelled",
        "created_at": "2026-09-23T03:30:00Z", "completed_at": "2026-09-23T03:46:00Z",
        "runner_name": "", "steps": []})
}

/// The same starved ejection is re-armed only when someone armed the current
/// head after it arrived. Each control removes that one fact.
#[cfg(unix)]
#[test]
fn the_backstop_rearms_only_a_head_someone_armed_after_it_arrived() {
    let without_arms = {
        let mut value = timeline_8678(Some("2026-09-22T23:20:00Z"), &[]);
        value["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"]
            .as_array_mut()
            .expect("nodes")
            .retain(|node| node["__typename"] != "AutoMergeEnabledEvent");
        value
    };
    let mut truncated = timeline_8678(None, &[]);
    truncated["data"]["repository"]["pullRequest"]["timelineItems"]["pageInfo"]["hasPreviousPage"] =
        serde_json::json!(true);
    let controls = [
        (
            "the arms were for earlier heads; the current head was force-pushed after them",
            timeline_8678(
                None,
                &[serde_json::json!({"__typename": "HeadRefForcePushedEvent",
                    "createdAt": "2026-09-23T00:00:00Z",
                    "afterCommit": {"oid": "f0fb2fb38ef5c900efad7ea0630906f081db53a9"}})],
            ),
        ),
        ("no arm event at all", without_arms),
        (
            "the head's first check suite came after the last arm",
            timeline_8678(Some("2026-09-23T00:00:00Z"), &[]),
        ),
        (
            "a truncated window: refused by the classifier before the arrival check",
            truncated,
        ),
    ];
    for (why, timeline) in controls {
        let temp = tempfile::tempdir().expect("temp");
        let actions = ejected_with_timeline(&temp, &starved_job(), &timeline);
        let result = run_backstop_on_8678(&actions);
        assert_eq!(result.outcome, "skipped", "{why}: {result:?}");
        let calls = std::fs::read_to_string(temp.path().join("calls.log")).expect("log");
        assert!(
            !calls.contains("enablePullRequestAutoMerge"),
            "{why}: {calls}"
        );
    }
    // Positive control on the same instrument: arrival at 23:20, armed 23:42.
    let temp = tempfile::tempdir().expect("temp");
    let actions = ejected_with_timeline(
        &temp,
        &starved_job(),
        &timeline_8678(Some("2026-09-22T23:20:00Z"), &[]),
    );
    assert_eq!(run_backstop_on_8678(&actions).outcome, "rearmed_same_head");
}

/// The arrival check fails closed on its own. Through the backstop a
/// truncated window is refused earlier, by the classifier's complete-timeline
/// rule, so this branch is exercised directly.
#[cfg(unix)]
#[test]
fn an_arrival_the_window_cannot_place_refuses_the_rearm() {
    let allowed = crate::environment_requeue::EnvironmentRequeue {
        allowed: true,
        class: Some(crate::environment_requeue::RequeueClass::Interruption),
        attribution: Vec::new(),
        reason: "starved".to_owned(),
        merge_group_commit: None,
        evidence: Vec::new(),
    };
    let head = "f0fb2fb38ef5c900efad7ea0630906f081db53a9";
    let mut truncated = timeline_8678(None, &[]);
    truncated["data"]["repository"]["pullRequest"]["timelineItems"]["pageInfo"]["hasPreviousPage"] =
        serde_json::json!(true);
    let refused = super::armed_since_arrival(allowed.clone(), &truncated, head);
    assert!(!refused.allowed);
    assert!(
        refused.reason.contains("cannot be read"),
        "{}",
        refused.reason
    );
    // Control: the same verdict with the arrival placed before the last arm.
    let placed = timeline_8678(Some("2026-09-22T23:20:00Z"), &[]);
    assert!(super::armed_since_arrival(allowed, &placed, head).allowed);
}

// ---------------------------------------------------------------------------
// Arming is a merge-queue mutation: HOLD and machine authority stop it
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn a_refused_authority_arms_nothing_and_reads_nothing_more() {
    for failed in [false, true] {
        let temp = tempfile::tempdir().expect("temp");
        let log = temp.path().join("calls.log");
        let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
        let observation = observation(pr_row(&serde_json::json!({})), true);
        let (status, unhealthy) = apply_native_arm_backstop(
            &actions,
            &observation,
            &report(StewardDecision::Unmanaged),
            "shipyard:no-auto-merge",
            true,
            || {
                Err::<(), _>(super::ArmAuthorityRefusal {
                    reason: "held: test".to_owned(),
                    failed,
                })
            },
        );
        // A deliberate HOLD is healthy; a missing authority is not.
        assert_eq!(unhealthy, failed, "{status:?}");
        assert_eq!(status.policy, "held: test");
        assert!(status.results.is_empty(), "{status:?}");
        assert!(!log.exists(), "the backstop reached GitHub past a refusal");
    }
}

#[cfg(unix)]
#[test]
fn audit_mode_and_an_empty_pass_never_take_the_authority() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
    let observation = observation(pr_row(&serde_json::json!({})), true);
    let mut asked = false;
    let (status, _) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        false,
        || {
            asked = true;
            no_authority_needed()
        },
    );
    assert_eq!(status.results[0].outcome, "would_arm", "{status:?}");
    let (status, _) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::ArmMergeQueue),
        "shipyard:no-auto-merge",
        true,
        || {
            asked = true;
            no_authority_needed()
        },
    );
    assert!(status.policy.contains("no candidates"), "{status:?}");
    assert!(!asked, "the control lock was taken with nothing to arm");
}

#[test]
fn the_central_hold_refuses_arming_without_failing_the_pass() {
    let temp = tempfile::tempdir().expect("temp");
    let control = crate::app::merge_steward_cmd::tests::mutation_control(&temp, "studio", "studio");
    crate::merge_queue_control::hold(&control.state_dir, "operator pause").expect("hold");
    let refusal =
        super::arming_authority(&control, "owner/repo", "main").expect_err("a HOLD refuses arming");
    assert!(!refusal.failed, "{refusal:?}");
    assert!(refusal.reason.starts_with("held:"), "{refusal:?}");
    // Control on the same instrument: released, the authority is granted.
    crate::merge_queue_control::resume(&control.state_dir).expect("resume");
    assert!(super::arming_authority(&control, "owner/repo", "main").is_ok());
}

#[test]
fn a_host_without_mutation_authority_fails_the_pass() {
    let temp = tempfile::tempdir().expect("temp");
    let control = crate::app::merge_steward_cmd::tests::mutation_control(&temp, "studio", "m5");
    let refusal = super::arming_authority(&control, "owner/repo", "main")
        .expect_err("a non-authority host refuses arming");
    assert!(refusal.failed, "{refusal:?}");
    assert!(
        refusal.reason.contains("no merge-queue mutation authority"),
        "{refusal:?}"
    );
}

#[cfg(unix)]
#[test]
fn an_unreadable_machine_policy_refuses_at_the_production_arm_call_site() {
    let temp = tempfile::tempdir().expect("temp");
    let control = crate::app::merge_steward_cmd::tests::mutation_control(&temp, "studio", "studio");
    // Keep the path present but unreadable as a regular config file. This
    // exercises the same `arming_authority` closure passed by the steward's
    // production arm path, rather than testing the preflight helper in
    // isolation.
    std::fs::remove_file(control.global_dir.join("config.toml")).expect("remove policy");
    std::fs::create_dir(control.global_dir.join("config.toml"))
        .expect("replace policy with directory");

    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
    let observation = observation(pr_row(&serde_json::json!({})), true);
    let (status, unhealthy) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        || super::arming_authority(&control, "owner/repo", "main"),
    );

    assert!(
        unhealthy,
        "an unreadable policy is a real failure: {status:?}"
    );
    assert!(
        status.results.is_empty(),
        "the refusal must precede candidate mutation: {status:?}"
    );
    assert!(
        status
            .policy
            .contains("failed to load merge-queue mutation policy"),
        "{status:?}"
    );
    assert!(
        !log.exists(),
        "the backstop reached GitHub past the policy refusal"
    );
}

/// An observed head that is not a full sha cannot be bound, so nothing is armed.
#[cfg(unix)]
#[test]
fn a_head_that_is_not_a_full_sha_is_skipped_not_armed_unbound() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
    for head in ["abc123", ""] {
        let result = super::arm(&actions, 42, head.to_owned(), "PR_node42", false);
        assert_eq!(result.outcome, "skipped", "{result:?}");
        assert!(result.skip.is_some(), "{result:?}");
    }
    assert!(
        !log.exists(),
        "no gh call may be made: {:?}",
        std::fs::read_to_string(&log)
    );
}

/// `approval_required` with this head approved, where the head also carries
/// `CARRIED`, a commit of open pull request #11361 whose head `HELD_HEAD`
/// carries `q_reviews` and `q_comments`.
#[cfg(unix)]
fn carrying_a_commit_of_11361(log: &str, q_reviews: &str, q_comments: &str) -> String {
    carrying_a_commit_of_11361_live_at(
        log,
        q_reviews,
        q_comments,
        "883bb3f600000000000000000000000000000000",
    )
}

/// [`carrying_a_commit_of_11361`], where the live queue-state read reports
/// #11361 at `live_head` (a push after the open-PR listing when it differs).
#[cfg(unix)]
fn carrying_a_commit_of_11361_live_at(
    log: &str,
    q_reviews: &str,
    q_comments: &str,
    live_head: &str,
) -> String {
    const HELD_HEAD: &str = "883bb3f600000000000000000000000000000000";
    const CARRIED: &str = "c26a23be00000000000000000000000000000000";
    let review = r#"{"login":"someone","type":"User","at":"2026-10-04T01:00:00Z","state":"APPROVED","commit_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#;
    let listing = format!(
        r#"{{"data":{{"repository":{{"pullRequests":{{"pageInfo":{{"hasNextPage":false,"endCursor":null}},"nodes":[{{"number":11361,"headRefName":"feat/real-world-inputs-t2","baseRefName":"main","headRefOid":"{HELD_HEAD}","isCrossRepository":false,"author":{{"login":"author"}},"carriedCommits":{{"totalCount":2,"nodes":[{{"commit":{{"oid":"{CARRIED}"}}}},{{"commit":{{"oid":"{HELD_HEAD}"}}}}]}}}}]}}}}}}}}"#
    );
    format!(
        r#"# CARRIED_COMMITS
printf '%s\n' "$*" >> '{log}'
case "$*" in
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"baseRefName":"main","timelineItems":{{"filteredCount":0,"pageInfo":{{"hasNextPage":false}},"nodes":[]}}}}}}}}}}'; exit 0 ;;
  *"/compare/main..."*"total_commits"*) printf '%s' '{{"total":2,"shas":["{CARRIED}","aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]}}'; exit 0 ;;
  *carriedCommits*) printf '%s' '{listing}'; exit 0 ;;
  *pulls/11361/reviews*) printf '%s' '{q_reviews}'; exit 0 ;;
  *issues/11361/comments*) printf '%s\n' '{q_comments}'; exit 0 ;;
  *commits/{HELD_HEAD}*) printf '%s' '2026-10-03T00:00:00Z'; exit 0 ;;
  *isInMergeQueue*number=11361*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"number":11361,"state":"OPEN","headRefOid":"{live_head}","isInMergeQueue":false,"mergeQueueEntry":null,"autoMergeRequest":null,"timelineItems":{{"pageInfo":{{"hasPreviousPage":false}},"nodes":[]}}}}}}}}}}'; exit 0 ;;
esac
{}"#,
        approval_required(log, review)
    )
}

/// The 2026-11-01 shape on the live `--arm-unqueued` path: this head is green
/// and approved, but it carries a commit of #11361, whose head is held. The
/// backstop neither arms nor merges, and the PR row names the same
/// `blocked_on` token the steward's own admission uses. With #11361 approved,
/// the same head is armed (the control).
#[cfg(unix)]
#[test]
fn the_backstop_never_arms_a_head_carrying_another_prs_held_commit() {
    let held_head = "883bb3f600000000000000000000000000000000";
    let hold = format!(
        r#"{{"id":777,"login":"someone","type":"User","at":"2026-10-04T02:00:00Z","body":"verdict: HOLD head:{held_head}"}}"#
    );
    let approve = format!(
        r#"{{"login":"someone","type":"User","at":"2026-10-04T02:00:00Z","state":"APPROVED","commit_id":"{held_head}"}}"#
    );
    for (q_reviews, q_comments, armed) in [("", hold.as_str(), false), (approve.as_str(), "", true)]
    {
        let temp = tempfile::tempdir().expect("temp");
        let log = temp.path().join("calls.log");
        let actions = fake_gh(
            &temp,
            &carrying_a_commit_of_11361(&log.display().to_string(), q_reviews, q_comments),
        );
        let observation = observation(pr_row(&serde_json::json!({})), true);
        let mut reports = report(StewardDecision::Unmanaged);
        let (status, _) = apply_native_arm_backstop(
            &actions,
            &observation,
            &reports,
            "shipyard:no-auto-merge",
            true,
            no_authority_needed,
        );
        let calls = std::fs::read_to_string(&log).expect("log");
        assert!(calls.contains("carriedCommits"), "{calls}");
        if armed {
            assert_eq!(status.results[0].outcome, "armed", "{status:?}");
            // Both script halves log each call.
            assert!(calls.contains("enablePullRequestAutoMerge"), "{calls}");
            continue;
        }
        assert_eq!(status.results[0].outcome, "skipped", "{status:?}");
        let Some(crate::auto_arm::ArmSkip::CarriedCommits { blocked_on, detail }) =
            &status.results[0].skip
        else {
            panic!("{status:?}");
        };
        assert_eq!(blocked_on, "carries_unapproved_commits:#11361");
        assert!(detail.contains("c26a23be"), "{detail}");
        assert!(!calls.contains("enablePullRequestAutoMerge"), "{calls}");
        assert!(!calls.contains("mergePullRequest"), "{calls}");
        assert!(!calls.contains("enqueuePullRequest"), "{calls}");
        super::annotate_carried_refusals(&status, &mut reports);
        assert_eq!(
            reports[0].blocked.blocked_on,
            "carries_unapproved_commits:#11361"
        );
    }
}

/// Review of #1112: #11361 is listed at an approved head, then pushed to a
/// new, unapproved head before its approval is read. The guard must not call
/// the listed head's approval current: nothing is armed, and the row fails
/// closed with `carried_commits_unreadable:#11361`.
#[cfg(unix)]
#[test]
fn the_backstop_never_arms_when_the_carried_pr_moved_after_the_listing() {
    let listed = "883bb3f600000000000000000000000000000000";
    let pushed = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    let approve_listed = format!(
        r#"{{"login":"someone","type":"User","at":"2026-10-04T02:00:00Z","state":"APPROVED","commit_id":"{listed}"}}"#
    );
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(
        &temp,
        &carrying_a_commit_of_11361_live_at(
            &log.display().to_string(),
            &approve_listed,
            "",
            pushed,
        ),
    );
    let observation = observation(pr_row(&serde_json::json!({})), true);
    let mut reports = report(StewardDecision::Unmanaged);
    let (status, _) = apply_native_arm_backstop(
        &actions,
        &observation,
        &reports,
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    let calls = std::fs::read_to_string(&log).expect("log");
    assert!(!calls.contains("enablePullRequestAutoMerge"), "{calls}");
    assert!(!calls.contains("mergePullRequest"), "{calls}");
    let Some(crate::auto_arm::ArmSkip::CarriedCommits { blocked_on, detail }) =
        &status.results[0].skip
    else {
        panic!("{status:?}");
    };
    assert_eq!(blocked_on, "carried_commits_unreadable:#11361");
    assert!(detail.contains(pushed), "{detail}");
    super::annotate_carried_refusals(&status, &mut reports);
    assert_eq!(
        reports[0].blocked.blocked_on,
        "carried_commits_unreadable:#11361"
    );
}

// ---------------------------------------------------------------------------
// Uncertain mutations are contained to their own pull request
// ---------------------------------------------------------------------------

/// Leave an uncertain admission for `pr` in the mutations ledger, the way a
/// guard dropped without a finish leaves one.
#[cfg(unix)]
fn leave_uncertain_admission(control: &crate::app::merge_steward_cmd::MutationControl, pr: u64) {
    let state = crate::ship_state::ShipState::new(
        pr,
        "owner/repo",
        "feature",
        "main",
        "b".repeat(40),
        "runner-steward",
    );
    let guard = crate::merge_queue_control::MergeQueueMutationGuard::acquire_in_mode(
        &control.store,
        &control.cwd,
        control.mode,
        &control.global_dir,
        &state,
        "runner steward enqueue pull request",
    )
    .expect("guard");
    drop(guard);
    assert_eq!(
        crate::merge_queue_control::uncertain_mutations(&control.state_dir)
            .expect("uncertain")
            .len(),
        1
    );
}

#[cfg(unix)]
#[test]
fn an_uncertain_mutation_for_one_pr_does_not_stop_arming_another() {
    let temp = tempfile::tempdir().expect("temp");
    let control = crate::app::merge_steward_cmd::tests::mutation_control(&temp, "studio", "studio");
    leave_uncertain_admission(&control, 7);
    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
    let mut observation = observation(pr_row(&serde_json::json!({})), true);
    observation.prs.push(pr_row(&serde_json::json!({
        "id": "PR_node7",
        "number": 7,
        "headRefOid": "b".repeat(40),
    })));
    let mut reports = report(StewardDecision::Unmanaged);
    reports.push(PrReport {
        number: 7,
        head_sha: "b".repeat(40),
        decision: StewardDecision::Unmanaged,
        mutation: None,
        error: None,
        blocked: crate::app::merge_steward_cmd::blocked_on::Stall::default(),
        required_checks: Vec::new(),
    });

    let (status, unhealthy) = apply_native_arm_backstop(
        &actions,
        &observation,
        &reports,
        "shipyard:no-auto-merge",
        true,
        || super::arming_authority(&control, "owner/repo", "main"),
    );

    assert!(!unhealthy, "{status:?}");
    let by_number = |number: u64| {
        status
            .results
            .iter()
            .find(|result| result.number == number)
            .unwrap_or_else(|| panic!("PR #{number} missing: {status:?}"))
    };
    assert_eq!(by_number(42).outcome, "armed", "{status:?}");
    let held = by_number(7);
    assert_eq!(held.outcome, "skipped", "{status:?}");
    assert!(
        matches!(&held.skip, Some(crate::auto_arm::ArmSkip::Unknown { detail }) if detail.contains("still uncertain")),
        "{held:?}"
    );
    let calls = std::fs::read_to_string(&log).expect("calls");
    assert_eq!(
        calls.matches("enablePullRequestAutoMerge").count(),
        1,
        "{calls}"
    );
    assert!(!calls.contains("number=7"), "PR #7 was read: {calls}");
}

#[cfg(unix)]
#[test]
fn the_steward_enqueue_guard_for_another_pr_is_not_blocked_by_an_uncertain_one() {
    let temp = tempfile::tempdir().expect("temp");
    let control = crate::app::merge_steward_cmd::tests::mutation_control(&temp, "studio", "studio");
    leave_uncertain_admission(&control, 7);
    let other = crate::ship_state::ShipState::new(
        42,
        "owner/repo",
        "feature",
        "main",
        "a".repeat(40),
        "runner-steward",
    );
    let guard = crate::merge_queue_control::MergeQueueMutationGuard::acquire_in_mode(
        &control.store,
        &control.cwd,
        control.mode,
        &control.global_dir,
        &other,
        "runner steward enqueue pull request",
    )
    .expect("PR #42 is not held behind PR #7");
    guard.finish("enqueued").expect("finish");
    // Control: the uncertain PR itself is still held.
    let same = crate::ship_state::ShipState::new(
        7,
        "owner/repo",
        "feature",
        "main",
        "b".repeat(40),
        "runner-steward",
    );
    let refusal = crate::merge_queue_control::MergeQueueMutationGuard::acquire_in_mode(
        &control.store,
        &control.cwd,
        control.mode,
        &control.global_dir,
        &same,
        "runner steward enqueue pull request",
    )
    .expect_err("PR #7 stays held");
    assert!(refusal.contains("is uncertain"), "{refusal}");
}

// ---------------------------------------------------------------------------
// Green means the base's required checks, not every check on the head
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn blocked_with(rollup: &serde_json::Value) -> ObservedPr {
    pr_row(&serde_json::json!({
        "mergeStateStatus": "BLOCKED",
        "statusCheckRollup": rollup,
    }))
}

#[cfg(unix)]
#[test]
fn a_cancelled_advisory_check_does_not_stop_the_backstop() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
    // Pulp #11406: every required check green, one advisory check cancelled by
    // concurrency, and GitHub reporting the row BLOCKED.
    let observation = observation(
        blocked_with(&serde_json::json!([
            {"__typename": "CheckRun", "name": "macos", "status": "COMPLETED",
             "conclusion": "SUCCESS", "completedAt": "2026-11-02T02:00:00Z"},
            {"__typename": "CheckRun", "name": "yamllint + actionlint + structural parse",
             "status": "COMPLETED", "conclusion": "CANCELLED",
             "completedAt": "2026-11-02T02:20:25Z"},
        ])),
        true,
    );
    let (status, unhealthy) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(!unhealthy, "{status:?}");
    assert_eq!(status.results.len(), 1, "{status:?}");
    assert_eq!(status.results[0].outcome, "armed", "{status:?}");
}

#[cfg(unix)]
#[test]
fn a_failed_required_check_still_stops_the_backstop() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(&temp, &never_armed_then_arms(&log.display().to_string()));
    for required in ["FAILURE", "CANCELLED"] {
        let observation = observation(
            blocked_with(&serde_json::json!([
                {"__typename": "CheckRun", "name": "macos", "status": "COMPLETED",
                 "conclusion": required, "completedAt": "2026-11-02T02:00:00Z"},
                {"__typename": "CheckRun", "name": "yamllint + actionlint + structural parse",
                 "status": "COMPLETED", "conclusion": "SUCCESS",
                 "completedAt": "2026-11-02T02:20:25Z"},
            ])),
            true,
        );
        let (status, _) = apply_native_arm_backstop(
            &actions,
            &observation,
            &report(StewardDecision::Unmanaged),
            "shipyard:no-auto-merge",
            true,
            no_authority_needed,
        );
        assert!(status.results.is_empty(), "{required}: {status:?}");
        assert!(status.policy.contains("no candidates"), "{status:?}");
    }
    // A missing required check is not green either.
    let observation = observation(blocked_with(&serde_json::json!([])), true);
    let (status, _) = apply_native_arm_backstop(
        &actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
    );
    assert!(status.results.is_empty(), "{status:?}");
    assert!(!log.exists(), "nothing may be read or armed for a red head");
}

#[cfg(unix)]
fn run_backstop_on_8678_under(
    actions: &GitHubActions,
    autonomy: &crate::app::merge_steward_cmd::autonomy_pass::Control,
) -> super::NativeArmResult {
    let head = "f0fb2fb38ef5c900efad7ea0630906f081db53a9";
    let observation = observation(pr_row(&serde_json::json!({"headRefOid": head})), true);
    let (status, _) = super::apply_native_arm_backstop_under(
        actions,
        &observation,
        &report(StewardDecision::Unmanaged),
        "shipyard:no-auto-merge",
        true,
        no_authority_needed,
        Some(autonomy),
    );
    status.results[0].clone()
}

/// Re-arming a head the queue ejected is the environment re-enqueue, a
/// group C act: under a host clamp the backstop leaves the same starved
/// ejection disarmed.
#[cfg(unix)]
#[test]
fn a_clamp_stops_the_backstop_re_arming_an_ejected_head() {
    let temp = tempfile::tempdir().expect("temp");
    let actions = ejected_with_cancelled_macos(&temp, &starved_job());
    let clamped = crate::app::merge_steward_cmd::autonomy_pass::Control {
        clamp: crate::autonomy::clamp::PassClamp {
            level: Some(crate::autonomy::clamp::Level::Off),
            ..crate::autonomy::clamp::PassClamp::default()
        },
        ..crate::app::merge_steward_cmd::autonomy_pass::Control::default()
    };
    let result = run_backstop_on_8678_under(&actions, &clamped);
    assert_eq!(result.outcome, "skipped", "{result:?}");
    let calls = std::fs::read_to_string(temp.path().join("calls.log")).expect("log");
    assert!(!calls.contains("enablePullRequestAutoMerge"), "{calls}");
}

/// A clamp written after the pass started stops the re-arm at the write.
#[cfg(unix)]
#[test]
fn a_clamp_written_mid_pass_stops_the_backstop_re_arm() {
    let temp = tempfile::tempdir().expect("temp");
    let actions = ejected_with_cancelled_macos(&temp, &starved_job());
    let state = temp.path().join("state");
    crate::autonomy::clamp::write_off(
        &state,
        "owner/repo",
        crate::autonomy::clamp::Level::Off,
        "travel",
        chrono::Utc::now(),
    )
    .expect("off");
    let control = crate::app::merge_steward_cmd::autonomy_pass::Control {
        state_dir: Some(state),
        repo: "owner/repo".to_owned(),
        base_epoch: Some(0),
        ..crate::app::merge_steward_cmd::autonomy_pass::Control::default()
    };
    let result = run_backstop_on_8678_under(&actions, &control);
    assert_eq!(result.outcome, "skipped", "{result:?}");
    let calls = std::fs::read_to_string(temp.path().join("calls.log")).expect("log");
    assert!(!calls.contains("enablePullRequestAutoMerge"), "{calls}");
}

/// The implicit-stack guard `shipyard pr` runs once its head is pushed. The
/// head carries a commit of #11361, whose head is held or approved.
#[cfg(unix)]
mod implicit_stack_guard {
    use super::*;
    use crate::app::pr_cmd::refuse_implicit_stack;

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HELD_HEAD: &str = "883bb3f600000000000000000000000000000000";

    fn held() -> String {
        format!(
            r#"{{"id":777,"login":"someone","type":"User","at":"2026-10-04T02:00:00Z","body":"verdict: HOLD head:{HELD_HEAD}"}}"#
        )
    }

    fn approved() -> String {
        format!(
            r#"{{"login":"someone","type":"User","at":"2026-10-04T02:00:00Z","state":"APPROVED","commit_id":"{HELD_HEAD}"}}"#
        )
    }

    fn guard(
        actions: &GitHubActions,
        base: &str,
        stacked_on: Option<u64>,
    ) -> Result<(), crate::app::CliFailure> {
        guard_with(actions, base, stacked_on, false)
    }

    fn guard_with(
        actions: &GitHubActions,
        base: &str,
        stacked_on: Option<u64>,
        not_stacked: bool,
    ) -> Result<(), crate::app::CliFailure> {
        refuse_implicit_stack(
            actions,
            "owner/repo",
            base,
            "main",
            stacked_on,
            not_stacked,
            "feature",
            HEAD,
        )
    }

    #[test]
    fn a_branch_carrying_a_held_commit_is_refused_even_when_not_stacked() {
        for (reviews, comments, refused) in [
            (String::new(), held(), true),
            (approved(), String::new(), false),
        ] {
            let temp = tempfile::tempdir().expect("temp");
            let log = temp.path().join("calls.log");
            let actions = fake_gh(
                &temp,
                &carrying_a_commit_of_11361(&log.display().to_string(), &reviews, &comments),
            );
            // `--not-stacked` never waives a held carried commit.
            let result = guard_with(&actions, "main", None, true);
            if refused {
                let error = result.expect_err("a held carried commit refuses");
                assert_eq!(error.code, 2);
                assert!(
                    error.message.contains("carries_unapproved_commits:#11361"),
                    "{}",
                    error.message
                );
                assert!(error.message.contains("next_action"), "{}", error.message);
                assert!(
                    error.message.contains("No pull request was created"),
                    "{}",
                    error.message
                );
            } else {
                result.expect("an approved carried commit admits with --not-stacked");
            }
        }
    }

    /// vellum #1178 and #1209 (2026-12-15): #1209 was built on approved
    /// #1178 but opened against main, so the steward held #1178 until #1209
    /// was approved too. A branch carrying an open pull request's commits,
    /// approved or not, must say which way the stack goes.
    #[test]
    fn a_branch_built_on_an_approved_open_pr_must_say_whether_it_is_stacked() {
        let temp = tempfile::tempdir().expect("temp");
        let log = temp.path().join("calls.log");
        let actions = fake_gh(
            &temp,
            &carrying_a_commit_of_11361(&log.display().to_string(), &approved(), ""),
        );
        let error = guard(&actions, "main", None).expect_err("an unstated stack refuses");
        assert_eq!(error.code, 2);
        assert!(error.message.contains("open #11361"), "{}", error.message);
        assert!(
            error.message.contains("--stacked-on 11361"),
            "{}",
            error.message
        );
        assert!(error.message.contains("--not-stacked"), "{}", error.message);
        assert!(
            error.message.contains("No pull request was created"),
            "{}",
            error.message
        );
        guard_with(&actions, "main", None, true).expect("--not-stacked opens it");
        guard(&actions, "main", Some(11361)).expect("--stacked-on opens it");
    }

    #[test]
    fn an_explicit_stack_or_another_base_skips_the_guard_without_reading_github() {
        let temp = tempfile::tempdir().expect("temp");
        let log = temp.path().join("calls.log");
        let actions = fake_gh(
            &temp,
            &carrying_a_commit_of_11361(&log.display().to_string(), "", &held()),
        );
        guard(&actions, "main", Some(11361)).expect("--stacked-on skips");
        guard(&actions, "release/1.0", None).expect("a non-configured base skips");
        assert!(!log.exists(), "no GitHub read for a skipped guard");
    }

    #[test]
    fn an_unreadable_compare_or_policy_refuses_instead_of_admitting() {
        let temp = tempfile::tempdir().expect("temp");
        let actions = fake_gh(&temp, "exit 1");
        let error = guard(&actions, "main", None).expect_err("unreadable refuses");
        assert_eq!(error.code, 2);
        assert!(error.message.contains("unreadable"), "{}", error.message);
    }

    #[test]
    fn a_repository_that_does_not_require_approval_admits_and_no_origin_refuses() {
        let temp = tempfile::tempdir().expect("temp");
        let log = temp.path().join("calls.log");
        let script = format!(
            "printf '%s\\n' \"$*\" >> '{}'\ncase \"$*\" in\n  *contents/.shipyard/config.toml*) printf '' ;;\n  *) printf '%s' '{{}}' ;;\nesac",
            log.display()
        );
        let actions = fake_gh(&temp, &script);
        guard(&actions, "main", None).expect("approval not required admits");
        assert!(log.exists(), "the policy was read");
        let error =
            refuse_implicit_stack(&actions, "", "main", "main", None, false, "feature", HEAD)
                .expect_err("no GitHub origin refuses");
        assert!(
            error.message.contains("no GitHub origin"),
            "{}",
            error.message
        );
    }
}
