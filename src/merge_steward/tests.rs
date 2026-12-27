use super::*;

fn sha(byte: char) -> String {
    std::iter::repeat_n(byte, 40).collect()
}

fn green_pr() -> StewardPullRequest {
    StewardPullRequest {
        number: 7,
        changed_files: None,
        commit_count: None,
        head_sha: sha('a'),
        author: None,
        head_branch: "feature".to_owned(),
        draft: false,
        merge_state: "CLEAN".to_owned(),
        auto_merge_active: false,
        queue_position: None,
        labels: Vec::new(),
        checks: vec![StewardCheck {
            name: "required".to_owned(),
            source: StewardCheckSource::CheckRun,
            app_id: None,
            status: "COMPLETED".to_owned(),
            conclusion: Some("SUCCESS".to_owned()),
            run_id: Some(10),
            observed_at: Some("2026-07-26T00:00:00Z".to_owned()),
            check_id: None,
            description: None,
        }],
        created_at: None,
        cross_repository: None,
    }
}

fn queue_policy() -> StewardPolicy {
    StewardPolicy {
        merge_queue: true,
        native_auto_merge: true,
        approval_context: crate::merge_steward::DEFAULT_APPROVAL_CONTEXT.to_owned(),
        required_checks: vec![RequiredCheck {
            context: "required".to_owned(),
            app_id: None,
        }],
        opt_out_label: "shipyard:no-auto-merge".to_owned(),
        provenance_blocking_labels: vec!["5·unresolved".to_owned()],
        managed_label: None,
        handoff_context: "shipyard/steward-handoff".to_owned(),
        max_transient_reruns: 1,
        ejection_guards: crate::merge_steward::EjectionGuards::default(),
    }
}

#[test]
fn empty_diff_with_commits_blocks_admission() {
    let mut pr = green_pr();
    pr.changed_files = Some(0);
    pr.commit_count = Some(2);
    for position in [None, Some(0)] {
        pr.queue_position = position;
        assert_eq!(
            classify_pr(&pr, &queue_policy(), &BTreeMap::new()),
            StewardDecision::EmptyDiff
        );
    }
}

#[test]
fn changed_files_with_commits_are_admitted() {
    let mut pr = green_pr();
    pr.changed_files = Some(1);
    pr.commit_count = Some(2);
    assert_eq!(
        classify_pr(&pr, &queue_policy(), &BTreeMap::new()),
        StewardDecision::ArmMergeQueue
    );
}

#[test]
fn unknown_diff_or_commit_count_does_not_block_admission() {
    for (files, commits) in [(None, Some(2)), (Some(0), None), (None, None)] {
        let mut pr = green_pr();
        pr.changed_files = files;
        pr.commit_count = commits;
        assert_eq!(
            classify_pr(&pr, &queue_policy(), &BTreeMap::new()),
            StewardDecision::ArmMergeQueue
        );
    }
}

#[test]
fn explicit_management_requires_label_and_current_head_receipt() {
    let mut policy = queue_policy();
    policy.managed_label = Some("shipyard:managed".to_owned());
    let mut pr = green_pr();
    assert_eq!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::Unmanaged
    );

    pr.labels.push("shipyard:managed".to_owned());
    assert_eq!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::HandoffMissing
    );

    pr.checks.push(StewardCheck {
        name: "shipyard/steward-handoff".to_owned(),
        source: StewardCheckSource::StatusContext,
        app_id: None,
        status: "COMPLETED".to_owned(),
        conclusion: Some("SUCCESS".to_owned()),
        run_id: None,
        observed_at: Some("2026-08-13T00:00:00Z".to_owned()),
        check_id: None,
        description: None,
    });
    assert_eq!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::ArmMergeQueue
    );
}

#[test]
fn fleet_management_uses_author_and_branch_quadrants() {
    let mut policy = queue_policy();
    policy.managed_label = Some("shipyard:managed".to_owned());
    for prefix in ["codex/", "feature/", "fix/"] {
        let mut fleet = green_pr();
        fleet.head_branch = format!("{prefix}work");
        fleet.author = Some("app/shipyard-local".to_owned());
        assert!(matches!(
            classify_pr(&fleet, &policy, &BTreeMap::new()),
            StewardDecision::ArmMergeQueue
        ));
        let mut human = fleet.clone();
        human.author = Some("alice".to_owned());
        assert_eq!(
            classify_pr(&human, &policy, &BTreeMap::new()),
            StewardDecision::Unmanaged
        );
    }
    let mut app_other_branch = green_pr();
    app_other_branch.head_branch = "topic/custom".to_owned();
    app_other_branch.author = Some("app/shipyard-local".to_owned());
    assert!(matches!(
        classify_pr(&app_other_branch, &policy, &BTreeMap::new()),
        StewardDecision::ArmMergeQueue
    ));
    let mut dependabot = app_other_branch;
    dependabot.author = Some("dependabot[bot]".to_owned());
    assert_eq!(
        classify_pr(&dependabot, &policy, &BTreeMap::new()),
        StewardDecision::Unmanaged
    );
    dependabot.author = Some("app/dependabot".to_owned());
    assert_eq!(
        classify_pr(&dependabot, &policy, &BTreeMap::new()),
        StewardDecision::Unmanaged
    );

    let mut foreign_app = green_pr();
    foreign_app.head_branch = "feature/fleet".to_owned();
    foreign_app.author = Some("app/other-automation".to_owned());
    assert_eq!(
        classify_pr(&foreign_app, &policy, &BTreeMap::new()),
        StewardDecision::Unmanaged
    );

    let mut foreign_bot = foreign_app;
    foreign_bot.author = Some("other-automation[bot]".to_owned());
    assert_eq!(
        classify_pr(&foreign_bot, &policy, &BTreeMap::new()),
        StewardDecision::Unmanaged
    );
}

#[test]
fn fleet_branch_is_managed_by_default_and_opt_out_still_wins() {
    let mut policy = queue_policy();
    policy.managed_label = Some("shipyard:managed".to_owned());
    let mut pr = green_pr();
    pr.head_branch = "codex/fleet-close".to_owned();
    pr.author = Some("app/shipyard-local".to_owned());
    assert_eq!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::ArmMergeQueue
    );
    pr.labels.push("shipyard:no-auto-merge".to_owned());
    assert_eq!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::OptedOut
    );
}

#[test]
fn check_run_cannot_impersonate_handoff_status_context() {
    let mut policy = queue_policy();
    policy.managed_label = Some("shipyard:managed".to_owned());
    let mut pr = green_pr();
    pr.labels.push("shipyard:managed".to_owned());
    pr.checks.push(StewardCheck {
        name: "shipyard/steward-handoff".to_owned(),
        source: StewardCheckSource::CheckRun,
        app_id: Some(1),
        status: "COMPLETED".to_owned(),
        conclusion: Some("SUCCESS".to_owned()),
        run_id: Some(99),
        observed_at: Some("2026-08-13T00:00:00Z".to_owned()),
        check_id: None,
        description: None,
    });
    assert_eq!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::HandoffMissing
    );
}

#[test]
fn queued_entry_is_authority_even_when_auto_merge_request_is_null() {
    let mut pr = green_pr();
    pr.queue_position = Some(11);
    assert_eq!(
        classify_pr(&pr, &queue_policy(), &BTreeMap::new()),
        StewardDecision::Queued { position: 11 }
    );
}

#[test]
fn provenance_blocker_is_case_insensitive_and_precedes_queue_authority() {
    let mut pr = green_pr();
    pr.queue_position = Some(11);
    pr.labels.push("5·UnReSoLvEd".to_owned());
    let decision = classify_pr(&pr, &queue_policy(), &BTreeMap::new());
    assert_eq!(
        decision,
        StewardDecision::ProvenanceBlocked {
            labels: vec!["5·unresolved".to_owned()],
        }
    );
    assert_eq!(
        serde_json::to_value(&decision).expect("serialize"),
        serde_json::json!({
            "action": "provenance_blocked",
            "labels": ["5·unresolved"]
        })
    );
}

#[test]
fn provenance_blocker_precedes_opt_out_with_exact_json() {
    let mut pr = green_pr();
    pr.labels
        .extend(["STEWARD:SKIP".to_owned(), "5·Unresolved".to_owned()]);
    let decision = classify_pr(&pr, &queue_policy(), &BTreeMap::new());
    assert_eq!(
        serde_json::to_value(decision).expect("serialize"),
        serde_json::json!({
            "action": "provenance_blocked",
            "labels": ["5·unresolved"]
        })
    );
}

#[test]
fn only_a_current_observation_without_the_blocker_regains_authority() {
    let policy = queue_policy();
    let mut pr = green_pr();
    pr.labels.push("5·unresolved".to_owned());
    assert!(matches!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::ProvenanceBlocked { .. }
    ));

    pr.labels.clear();
    assert_eq!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::ArmMergeQueue
    );

    pr.head_sha = sha('b');
    pr.labels.push("5·UNRESOLVED".to_owned());
    assert!(matches!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::ProvenanceBlocked { .. }
    ));
}

#[test]
fn ignores_advisory_failure_when_required_context_is_green() {
    let mut pr = green_pr();
    pr.checks.push(StewardCheck {
        name: "advisory".to_owned(),
        source: StewardCheckSource::CheckRun,
        app_id: None,
        status: "COMPLETED".to_owned(),
        conclusion: Some("FAILURE".to_owned()),
        run_id: Some(11),
        observed_at: Some("2026-07-26T00:00:00Z".to_owned()),
        check_id: None,
        description: None,
    });
    assert_eq!(
        classify_pr(&pr, &queue_policy(), &BTreeMap::new()),
        StewardDecision::ArmMergeQueue
    );
}

#[test]
fn newest_duplicate_required_context_is_authoritative() {
    let mut pr = green_pr();
    pr.checks[0].conclusion = Some("FAILURE".to_owned());
    pr.checks[0].observed_at = Some("2026-07-25T00:00:00Z".to_owned());
    pr.checks.push(StewardCheck {
        name: "required".to_owned(),
        source: StewardCheckSource::CheckRun,
        app_id: None,
        status: "COMPLETED".to_owned(),
        conclusion: Some("SUCCESS".to_owned()),
        run_id: Some(12),
        observed_at: Some("2026-07-26T00:00:00Z".to_owned()),
        check_id: None,
        description: None,
    });
    assert_eq!(
        classify_pr(&pr, &queue_policy(), &BTreeMap::new()),
        StewardDecision::ArmMergeQueue
    );
}

#[test]
fn undated_pending_duplicate_blocks_older_success() {
    let mut pr = green_pr();
    pr.checks[0].observed_at = Some("2026-07-26T00:00:00Z".to_owned());
    pr.checks.push(StewardCheck {
        name: "required".to_owned(),
        source: StewardCheckSource::CheckRun,
        app_id: None,
        status: "QUEUED".to_owned(),
        conclusion: None,
        run_id: Some(12),
        observed_at: None,
        check_id: None,
        description: None,
    });
    assert!(matches!(
        classify_pr(&pr, &queue_policy(), &BTreeMap::new()),
        StewardDecision::WaitingRequired { .. }
    ));
}

#[test]
fn app_bound_requirement_accepts_only_the_matching_check_producer() {
    let mut policy = queue_policy();
    policy.required_checks[0].app_id = Some(42);
    let mut pr = green_pr();
    pr.checks[0].app_id = Some(42);
    assert_eq!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::ArmMergeQueue
    );

    pr.checks[0].app_id = Some(7);
    assert!(matches!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::WaitingRequired { contexts }
            if contexts == vec!["required (app_id=42)"]
    ));
}

#[test]
fn app_bound_requirement_fails_closed_when_producer_identity_is_unavailable() {
    let mut policy = queue_policy();
    policy.required_checks[0].app_id = Some(42);
    let pr = green_pr();
    assert!(matches!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::WaitingRequired { contexts }
            if contexts == vec!["required (app_id=42)"]
    ));
}

#[test]
fn direct_merge_refuses_partially_materialized_checks_without_authoritative_policy() {
    let mut policy = queue_policy();
    policy.merge_queue = false;
    policy.native_auto_merge = false;
    policy.required_checks.clear();
    assert_eq!(
        classify_pr(&green_pr(), &policy, &BTreeMap::new()),
        StewardDecision::DirectMergeRefused {
            reasons: vec![
                DirectMergeRefusal::RequiredCheckMaterializationNotAuthoritative,
                DirectMergeRefusal::ValidatedBaseRevisionNotAtomic,
            ]
        }
    );
    let mut red = green_pr();
    red.checks[0].conclusion = Some("FAILURE".to_owned());
    assert_eq!(
        classify_pr(&red, &policy, &BTreeMap::new()),
        StewardDecision::DirectMergeRefused {
            reasons: vec![
                DirectMergeRefusal::RequiredCheckMaterializationNotAuthoritative,
                DirectMergeRefusal::ValidatedBaseRevisionNotAtomic,
            ]
        }
    );
}

#[test]
fn merge_queue_refuses_partially_materialized_checks_without_authoritative_policy() {
    let mut policy = queue_policy();
    policy.required_checks.clear();
    let expected = StewardDecision::WaitingRequired {
        contexts: vec!["authoritative-required-check-policy".to_owned()],
    };
    let mut no_checks = green_pr();
    no_checks.checks.clear();
    let green = green_pr();
    let mut failed = green_pr();
    failed.checks[0].conclusion = Some("FAILURE".to_owned());
    let mut transient = green_pr();
    transient.checks[0].conclusion = Some("TIMED_OUT".to_owned());
    for pr in [no_checks, green, failed, transient] {
        assert_eq!(classify_pr(&pr, &policy, &BTreeMap::new()), expected);
    }
}

#[test]
fn direct_merge_refuses_unvalidated_base_advance_even_with_authoritative_checks() {
    let mut policy = queue_policy();
    policy.merge_queue = false;
    policy.native_auto_merge = false;
    let mut pr = green_pr();
    pr.checks[0].name = "Required".to_owned();
    pr.checks[0].conclusion = Some("FAILURE".to_owned());
    pr.checks[0].observed_at = Some("2026-07-25T00:00:00Z".to_owned());
    pr.checks.push(StewardCheck {
        name: "required".to_owned(),
        source: StewardCheckSource::CheckRun,
        app_id: None,
        status: "COMPLETED".to_owned(),
        conclusion: Some("SUCCESS".to_owned()),
        run_id: Some(12),
        observed_at: Some("2026-07-26T00:00:00Z".to_owned()),
        check_id: None,
        description: None,
    });

    assert_eq!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::DirectMergeRefused {
            reasons: vec![DirectMergeRefusal::ValidatedBaseRevisionNotAtomic]
        }
    );
}

#[test]
fn only_a_cancellation_is_a_rerun_candidate_and_the_budget_is_one() {
    let mut pr = green_pr();
    pr.checks[0].conclusion = Some("CANCELLED".to_owned());
    assert_eq!(
        classify_pr(&pr, &queue_policy(), &BTreeMap::new()),
        StewardDecision::RerunTransient { run_ids: vec![10] }
    );
    let attempts = BTreeMap::from([(10, 1)]);
    assert!(matches!(
        classify_pr(&pr, &queue_policy(), &attempts),
        StewardDecision::RequiredFailed { .. }
    ));
    // A configured budget above one is clamped to one.
    let mut wide = queue_policy();
    wide.max_transient_reruns = 5;
    assert!(matches!(
        classify_pr(&pr, &wide, &attempts),
        StewardDecision::RequiredFailed { .. }
    ));
    pr.checks[0].run_id = None;
    assert!(matches!(
        classify_pr(&pr, &queue_policy(), &BTreeMap::new()),
        StewardDecision::RequiredFailed { .. }
    ));
    pr.checks[0].run_id = Some(10);
    for conclusion in ["FAILURE", "TIMED_OUT", "STARTUP_FAILURE", "STALE"] {
        pr.checks[0].conclusion = Some(conclusion.to_owned());
        assert!(
            matches!(
                classify_pr(&pr, &queue_policy(), &BTreeMap::new()),
                StewardDecision::RequiredFailed { .. }
            ),
            "{conclusion}"
        );
    }
}

#[test]
fn a_run_cancelled_on_purpose_waits_and_masks_no_real_failure() {
    let marker = |run_id: u64, word: &str| StewardCheck {
        name: crate::deliberate_cancel::context(run_id),
        source: StewardCheckSource::StatusContext,
        description: Some(format!(
            "{word} until=2026-12-25T10:00:00Z attempt=1 owner=lead: the release"
        )),
        ..check("marker", "COMPLETED", Some("SUCCESS"))
    };
    let decide = |pr: &StewardPullRequest, attempts: &BTreeMap<u64, u32>| {
        classify_pr(pr, &queue_policy(), attempts)
    };
    let mut pr = green_pr();
    pr.checks[0].conclusion = Some("CANCELLED".to_owned());
    pr.checks.push(marker(10, "active"));
    // Nor is it red once its one re-run is spent.
    for attempts in [BTreeMap::new(), BTreeMap::from([(10, 1)])] {
        assert!(matches!(
            decide(&pr, &attempts),
            StewardDecision::WaitingRequired { .. }
        ));
    }
    // A lifted marker, or one of another run, changes nothing.
    for other in [marker(10, "lifted"), marker(9, "active")] {
        pr.checks[1] = other;
        assert_eq!(
            decide(&pr, &BTreeMap::new()),
            StewardDecision::RerunTransient { run_ids: vec![10] }
        );
    }
    // A run that failed for real is red, marked or not.
    pr.checks[1] = marker(10, "active");
    pr.checks[0].conclusion = Some("FAILURE".to_owned());
    assert!(matches!(
        decide(&pr, &BTreeMap::new()),
        StewardDecision::RequiredFailed { .. }
    ));
    // So is another required check beside a cancelled one.
    pr.checks[0].conclusion = Some("CANCELLED".to_owned());
    pr.checks.push(StewardCheck {
        run_id: Some(12),
        ..check("lint", "COMPLETED", Some("FAILURE"))
    });
    let mut policy = queue_policy();
    policy.required_checks.push(RequiredCheck {
        context: "lint".to_owned(),
        app_id: None,
    });
    assert!(matches!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::RequiredFailed { contexts } if contexts == ["lint"]
    ));
}

#[test]
fn never_direct_merges_a_behind_private_pr() {
    let mut pr = green_pr();
    pr.merge_state = "BEHIND".to_owned();
    let mut policy = queue_policy();
    policy.merge_queue = false;
    policy.required_checks.clear();
    assert!(matches!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::NeedsUpdate { .. }
    ));
}

#[test]
fn private_exact_head_merge_never_bypasses_blocked_ruleset_state() {
    let mut pr = green_pr();
    pr.merge_state = "BLOCKED".to_owned();
    let mut policy = queue_policy();
    policy.merge_queue = false;
    assert!(matches!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::WaitingRequired { contexts }
            if contexts == vec!["github-merge-state:CLEAN (current=BLOCKED)"]
    ));
}

#[test]
fn coalesces_only_queued_superseded_pr_runs() {
    let runs = vec![
        StewardRun {
            id: 1,
            workflow_id: 8,
            run_attempt: 1,
            workflow: "Build and Test".to_owned(),
            head_sha: sha('a'),
            head_branch: "feature".to_owned(),
            status: "in_progress".to_owned(),
            event: "pull_request".to_owned(),
            pull_request_number: Some(1),
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            jobs: Vec::new(),
        },
        StewardRun {
            id: 2,
            workflow_id: 8,
            run_attempt: 1,
            workflow: "Build and Test".to_owned(),
            head_sha: sha('a'),
            head_branch: "feature".to_owned(),
            status: "queued".to_owned(),
            event: "pull_request".to_owned(),
            pull_request_number: Some(1),
            created_at: "2026-01-01T00:01:00Z".to_owned(),
            jobs: Vec::new(),
        },
        StewardRun {
            id: 3,
            workflow_id: 9,
            run_attempt: 1,
            workflow: "Build and Test".to_owned(),
            head_sha: sha('b'),
            head_branch: "feature".to_owned(),
            status: "queued".to_owned(),
            event: "pull_request".to_owned(),
            pull_request_number: Some(1),
            created_at: "2026-01-01T00:02:00Z".to_owned(),
            jobs: Vec::new(),
        },
    ];
    let plan = plan_run_coalescing(
        &runs,
        &BTreeMap::from([(1, sha('a'))]),
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert_eq!(
        plan,
        vec![RunCancellation {
            run_id: 3,
            reason: RunCancellationReason::SupersededPullRequestHead,
        }]
    );
}

#[test]
fn same_head_runs_never_authorize_cancellation() {
    let run = StewardRun {
        id: 1,
        workflow_id: 8,
        run_attempt: 1,
        workflow: "Build and Test".to_owned(),
        head_sha: sha('a'),
        head_branch: "feature".to_owned(),
        status: "queued".to_owned(),
        event: "pull_request".to_owned(),
        pull_request_number: Some(1),
        created_at: "2026-01-01T00:00:00Z".to_owned(),
        jobs: Vec::new(),
    };
    let mut later = run.clone();
    later.id = 2;
    later.created_at = "2026-01-01T00:01:00Z".to_owned();
    assert!(
        plan_run_coalescing(
            &[run, later],
            &BTreeMap::from([(1, sha('a'))]),
            &BTreeMap::new(),
            &BTreeSet::new(),
        )
        .is_empty()
    );
    assert!(!coalescing_reason_authorizes(
        RunCancellationReason::DuplicateImmutableHead
    ));
    assert!(coalescing_reason_authorizes(
        RunCancellationReason::SupersededPullRequestHead
    ));
    assert!(coalescing_reason_authorizes(
        RunCancellationReason::SupersededMergeGroupHead
    ));
}

#[test]
fn never_cancels_in_progress_or_non_pr_runs() {
    let runs = vec![
        StewardRun {
            id: 1,
            workflow_id: 1,
            run_attempt: 1,
            workflow: "Build and Test".to_owned(),
            head_sha: sha('a'),
            head_branch: "feature".to_owned(),
            status: "in_progress".to_owned(),
            event: "pull_request".to_owned(),
            pull_request_number: Some(1),
            created_at: String::new(),
            jobs: Vec::new(),
        },
        StewardRun {
            id: 2,
            workflow_id: 2,
            run_attempt: 1,
            workflow: "Build and Test".to_owned(),
            head_sha: sha('b'),
            head_branch: "main".to_owned(),
            status: "queued".to_owned(),
            event: "push".to_owned(),
            pull_request_number: None,
            created_at: String::new(),
            jobs: Vec::new(),
        },
    ];
    assert!(
        plan_run_coalescing(
            &runs,
            &BTreeMap::from([(1, sha('c'))]),
            &BTreeMap::new(),
            &BTreeSet::new(),
        )
        .is_empty()
    );
}

#[test]
fn coalescing_uses_pr_identity_and_honors_opt_out() {
    let runs = vec![
        StewardRun {
            id: 10,
            workflow_id: 8,
            run_attempt: 1,
            workflow: "Build and Test".to_owned(),
            head_sha: sha('a'),
            head_branch: "same-name".to_owned(),
            status: "queued".to_owned(),
            event: "pull_request".to_owned(),
            pull_request_number: Some(1),
            created_at: String::new(),
            jobs: Vec::new(),
        },
        StewardRun {
            id: 11,
            workflow_id: 8,
            run_attempt: 1,
            workflow: "Build and Test".to_owned(),
            head_sha: sha('b'),
            head_branch: "same-name".to_owned(),
            status: "queued".to_owned(),
            event: "pull_request".to_owned(),
            pull_request_number: Some(2),
            created_at: String::new(),
            jobs: Vec::new(),
        },
    ];
    assert!(
        plan_run_coalescing(
            &runs,
            &BTreeMap::from([(1, sha('a')), (2, sha('c'))]),
            &BTreeMap::new(),
            &BTreeSet::from([2]),
        )
        .is_empty()
    );
}

#[test]
fn head_move_a_to_b_to_a_does_not_leave_cached_superseded_proof() {
    let run = StewardRun {
        id: 12,
        workflow_id: 8,
        run_attempt: 1,
        workflow: "Build and Test".to_owned(),
        head_sha: sha('a'),
        head_branch: "feature".to_owned(),
        status: "queued".to_owned(),
        event: "pull_request".to_owned(),
        pull_request_number: Some(1),
        created_at: String::new(),
        jobs: Vec::new(),
    };
    assert!(
        plan_run_coalescing(
            &[run],
            &BTreeMap::from([(1, sha('a'))]),
            &BTreeMap::new(),
            &BTreeSet::new(),
        )
        .is_empty()
    );
}

fn job(name: &str, status: &str, labels: &[&str]) -> StewardJob {
    StewardJob {
        id: 1,
        name: name.to_owned(),
        status: status.to_owned(),
        conclusion: (status == "skipped").then(|| "skipped".to_owned()),
        labels: labels.iter().map(|label| (*label).to_owned()).collect(),
        runner_name: None,
    }
}

fn pressure_runs() -> Vec<StewardRun> {
    vec![
        StewardRun {
            id: 100,
            workflow_id: 1,
            run_attempt: 1,
            workflow: "Build and Test".to_owned(),
            head_sha: sha('f'),
            head_branch: "gh-readonly-queue/main/pr-7-deadbeef".to_owned(),
            status: "queued".to_owned(),
            event: "merge_group".to_owned(),
            pull_request_number: None,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            jobs: vec![job(
                "macOS (ARM64) [local]",
                "queued",
                &["self-hosted", "pulp-build", "pulp-build-vm"],
            )],
        },
        StewardRun {
            id: 200,
            workflow_id: 2,
            run_attempt: 1,
            workflow: "Example validation".to_owned(),
            head_sha: sha('a'),
            head_branch: "feature-a".to_owned(),
            status: "in_progress".to_owned(),
            event: "pull_request".to_owned(),
            pull_request_number: Some(8),
            created_at: "2026-01-01T00:01:00Z".to_owned(),
            jobs: vec![
                job(
                    "Detect example changes",
                    "in_progress",
                    &["self-hosted", "pulp-preamble"],
                ),
                job(
                    "Validate examples (macOS)",
                    "queued",
                    &["self-hosted", "pulp-build", "pulp-build-vm"],
                ),
            ],
        },
        StewardRun {
            id: 300,
            workflow_id: 3,
            run_attempt: 1,
            workflow: "Build and Test".to_owned(),
            head_sha: sha('b'),
            head_branch: "feature-b".to_owned(),
            status: "in_progress".to_owned(),
            event: "pull_request".to_owned(),
            pull_request_number: Some(9),
            created_at: "2026-01-01T00:02:00Z".to_owned(),
            jobs: vec![
                job("macos", "in_progress", &["self-hosted", "pulp-preamble"]),
                job(
                    "macOS (ARM64) [local]",
                    "queued",
                    &["self-hosted", "pulp-build", "pulp-build-vm"],
                ),
                job("Windows", "in_progress", &["windows-latest"]),
            ],
        },
    ]
}

#[test]
fn preempts_one_explicitly_advisory_workflow() {
    let plan = plan_capacity_preemptions(
        &pressure_runs(),
        &BTreeSet::new(),
        &CapacityPreemptionPolicy::pulp(),
        &QueueFrontPressure {
            head_sha: sha('f'),
            old_enough: true,
        },
        &BTreeSet::new(),
        usize::MAX,
    );
    assert_eq!(
        plan,
        vec![RunCancellation {
            run_id: 200,
            reason: RunCancellationReason::AdvisoryPreambleCapacityTheft,
        }]
    );
}

#[test]
fn gpu_web_plugins_is_exact_advisory_capacity_work_not_cached_supersedence() {
    let mut runs = pressure_runs();
    runs[1].workflow = "GPU Web Plugins".to_owned();
    let plan = plan_capacity_preemptions(
        &runs,
        &BTreeSet::new(),
        &CapacityPreemptionPolicy::pulp(),
        &QueueFrontPressure {
            head_sha: sha('f'),
            old_enough: true,
        },
        &BTreeSet::new(),
        1,
    );
    assert_eq!(
        plan,
        vec![RunCancellation {
            run_id: 200,
            reason: RunCancellationReason::AdvisoryPreambleCapacityTheft,
        }]
    );
}

#[test]
fn never_preempts_started_expensive_push_or_unknown_work() {
    let mut cases = Vec::new();
    let mut expensive = pressure_runs();
    expensive[1].jobs[1].status = "in_progress".to_owned();
    cases.push(expensive);
    let mut completed_linux = pressure_runs();
    completed_linux[1].jobs.push(job(
        "Linux (x64) [local]",
        "completed",
        &["self-hosted", "pulp-build-linux"],
    ));
    cases.push(completed_linux);
    let mut push = pressure_runs();
    push[1].event = "push".to_owned();
    cases.push(push);
    let mut unknown = pressure_runs();
    unknown[1].jobs.push(job(
        "mystery",
        "in_progress",
        &["self-hosted", "custom-pool"],
    ));
    cases.push(unknown);
    let mut unknown_workflow = pressure_runs();
    unknown_workflow[1].workflow = "Unclassified advisory validation".to_owned();
    cases.push(unknown_workflow);
    let mut wrong_case_workflow = pressure_runs();
    wrong_case_workflow[1].workflow = "EXAMPLE VALIDATION".to_owned();
    cases.push(wrong_case_workflow);
    let mut fake_hosted = pressure_runs();
    fake_hosted[1].jobs.push(job(
        "custom",
        "in_progress",
        &["self-hosted", "custom-latest"],
    ));
    cases.push(fake_hosted);
    let mut requested_unknown = pressure_runs();
    requested_unknown[1]
        .jobs
        .push(job("requested custom", "requested", &["custom-pool"]));
    cases.push(requested_unknown);
    let mut missing_pr_identity = pressure_runs();
    missing_pr_identity[1].pull_request_number = None;
    cases.push(missing_pr_identity);
    for runs in cases {
        let plan = plan_capacity_preemptions(
            &runs,
            &BTreeSet::new(),
            &CapacityPreemptionPolicy::pulp(),
            &QueueFrontPressure {
                head_sha: sha('f'),
                old_enough: true,
            },
            &BTreeSet::new(),
            1,
        );
        assert!(
            plan.iter().all(|cancellation| cancellation.run_id != 200),
            "unsafe run was selected: {plan:?}"
        );
    }
}

#[test]
fn requires_aged_exact_front_and_never_falls_back_to_required_work() {
    let runs = pressure_runs();
    let attempted = BTreeSet::from([preemption_key(&runs[1])]);
    let plan = plan_capacity_preemptions(
        &runs,
        &BTreeSet::new(),
        &CapacityPreemptionPolicy::pulp(),
        &QueueFrontPressure {
            head_sha: sha('f'),
            old_enough: true,
        },
        &attempted,
        1,
    );
    assert!(
        plan.is_empty(),
        "an exhausted advisory candidate must not fall back to required work"
    );
    assert!(
        plan_capacity_preemptions(
            &runs,
            &BTreeSet::new(),
            &CapacityPreemptionPolicy::pulp(),
            &QueueFrontPressure {
                head_sha: sha('f'),
                old_enough: false,
            },
            &BTreeSet::new(),
            1
        )
        .is_empty()
    );
    assert!(
        plan_capacity_preemptions(
            &runs,
            &BTreeSet::new(),
            &CapacityPreemptionPolicy::pulp(),
            &QueueFrontPressure {
                head_sha: sha('e'),
                old_enough: true,
            },
            &BTreeSet::new(),
            1
        )
        .is_empty()
    );

    let mut running_front = runs;
    running_front[0].jobs[0].status = "in_progress".to_owned();
    assert!(
        plan_capacity_preemptions(
            &running_front,
            &BTreeSet::new(),
            &CapacityPreemptionPolicy::pulp(),
            &QueueFrontPressure {
                head_sha: sha('f'),
                old_enough: true,
            },
            &BTreeSet::new(),
            1
        )
        .is_empty(),
        "an already-running queue front is not waiting for pool capacity"
    );
}

#[test]
fn queued_front_preamble_models_global_scheduler_cap_pressure() {
    let mut runs = pressure_runs();
    runs[0].jobs = vec![job(
        "resolve-provider",
        "queued",
        &["self-hosted", "pulp-preamble"],
    )];
    assert_eq!(
        plan_capacity_preemptions(
            &runs,
            &BTreeSet::new(),
            &CapacityPreemptionPolicy::pulp(),
            &QueueFrontPressure {
                head_sha: sha('f'),
                old_enough: true,
            },
            &BTreeSet::new(),
            1,
        ),
        vec![RunCancellation {
            run_id: 200,
            reason: RunCancellationReason::AdvisoryPreambleCapacityTheft,
        }]
    );
    runs[0].jobs[0].status = "requested".to_owned();
    assert_eq!(
        plan_capacity_preemptions(
            &runs,
            &BTreeSet::new(),
            &CapacityPreemptionPolicy::pulp(),
            &QueueFrontPressure {
                head_sha: sha('f'),
                old_enough: true,
            },
            &BTreeSet::new(),
            1,
        )[0]
        .run_id,
        200
    );
}

#[test]
fn completed_skipped_expensive_leg_remains_unstarted() {
    let mut runs = pressure_runs();
    runs[1].jobs[1].status = "completed".to_owned();
    runs[1].jobs[1].conclusion = Some("skipped".to_owned());
    assert_eq!(
        plan_capacity_preemptions(
            &runs,
            &BTreeSet::new(),
            &CapacityPreemptionPolicy::pulp(),
            &QueueFrontPressure {
                head_sha: sha('f'),
                old_enough: true,
            },
            &BTreeSet::new(),
            1,
        )[0]
        .run_id,
        200
    );
}

#[test]
fn opted_out_pull_request_is_never_preempted() {
    let runs = pressure_runs();
    let pressure = QueueFrontPressure {
        head_sha: sha('f'),
        old_enough: true,
    };
    let plan = plan_capacity_preemptions(
        &runs,
        &BTreeSet::from([8]),
        &CapacityPreemptionPolicy::pulp(),
        &pressure,
        &BTreeSet::new(),
        1,
    );
    assert!(
        plan.is_empty(),
        "an opted-out advisory candidate must not fall back to required work"
    );
    assert!(
        plan_capacity_preemptions(
            &runs,
            &BTreeSet::from([8, 9]),
            &CapacityPreemptionPolicy::pulp(),
            &pressure,
            &BTreeSet::new(),
            1,
        )
        .is_empty()
    );
}

#[test]
fn capacity_preemption_policy_is_explicitly_pulp_only() {
    assert_eq!(
        CapacityPreemptionPolicy::for_repository("Generous-Corp/pulp"),
        CapacityPreemptionPolicy::pulp()
    );
    assert_eq!(
        CapacityPreemptionPolicy::for_repository("Generous-Corp/forge"),
        CapacityPreemptionPolicy::disabled()
    );
    assert_eq!(
        CapacityPreemptionPolicy::for_repository("another-owner/pulp"),
        CapacityPreemptionPolicy::disabled()
    );
    assert!(
        plan_capacity_preemptions(
            &pressure_runs(),
            &BTreeSet::new(),
            &CapacityPreemptionPolicy::disabled(),
            &QueueFrontPressure {
                head_sha: sha('f'),
                old_enough: true,
            },
            &BTreeSet::new(),
            1,
        )
        .is_empty()
    );
}

fn wedge_runs() -> (StewardPullRequest, Vec<StewardRun>) {
    let mut pr = green_pr();
    pr.number = 7895;
    pr.head_sha = sha('b');
    pr.head_branch = "feature/wedge".to_owned();
    let old = StewardRun {
        id: 100,
        workflow_id: 77,
        run_attempt: 1,
        workflow: "Build and Test".to_owned(),
        head_sha: sha('a'),
        head_branch: pr.head_branch.clone(),
        status: "in_progress".to_owned(),
        event: "pull_request".to_owned(),
        pull_request_number: Some(pr.number),
        created_at: "2026-08-29T08:55:28Z".to_owned(),
        jobs: vec![StewardJob {
            id: 900,
            name: "macos".to_owned(),
            status: "in_progress".to_owned(),
            conclusion: None,
            labels: [
                "self-hosted",
                "macOS",
                "ARM64",
                "pulp-build",
                "pulp-build-vm",
                "pulp-build-pr-head",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            runner_name: Some("pulp-macos-gate-slot2".to_owned()),
        }],
    };
    let current = StewardRun {
        id: 200,
        workflow_id: old.workflow_id,
        run_attempt: 1,
        workflow: old.workflow.clone(),
        head_sha: pr.head_sha.clone(),
        head_branch: pr.head_branch.clone(),
        status: "pending".to_owned(),
        event: "pull_request".to_owned(),
        pull_request_number: Some(pr.number),
        created_at: "2026-08-29T09:00:57Z".to_owned(),
        jobs: Vec::new(),
    };
    (pr, vec![old, current])
}

fn wedge_required_checks() -> Vec<RequiredCheck> {
    vec![RequiredCheck {
        context: "macos".to_owned(),
        app_id: Some(15_368),
    }]
}

#[test]
fn stale_pr_wedge_requires_pending_zero_job_successor_and_preserves_current_head() {
    let (pr, runs) = wedge_runs();
    let plan = plan_stale_pr_run_wedges(
        "Generous-Corp/pulp",
        &runs,
        std::slice::from_ref(&pr),
        &wedge_required_checks(),
    );
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].old_run_id, 100);
    assert_eq!(plan[0].new_run_id, 200);
    assert_eq!(plan[0].new_head_sha, pr.head_sha);
    assert_eq!(plan[0].local_required_job.id, 900);

    let mut materialized = runs.clone();
    let materialized_job = materialized[0].jobs[0].clone();
    materialized[1].jobs.push(materialized_job);
    assert!(
        plan_stale_pr_run_wedges(
            "Generous-Corp/pulp",
            &materialized,
            &[pr],
            &wedge_required_checks(),
        )
        .is_empty(),
        "a successor with any materialized job is not the proven scheduler wedge"
    );
}

#[test]
fn stale_pr_wedge_rejects_head_change_push_and_merge_group() {
    let (mut pr, runs) = wedge_runs();
    pr.head_sha = sha('c');
    assert!(
        plan_stale_pr_run_wedges("Generous-Corp/pulp", &runs, &[pr], &wedge_required_checks(),)
            .is_empty()
    );

    let (pr, mut push) = wedge_runs();
    push[0].event = "push".to_owned();
    assert!(
        plan_stale_pr_run_wedges(
            "Generous-Corp/pulp",
            &push,
            std::slice::from_ref(&pr),
            &wedge_required_checks(),
        )
        .is_empty()
    );

    let (_, mut merge_group) = wedge_runs();
    merge_group[0].event = "merge_group".to_owned();
    merge_group[0].head_branch = "gh-readonly-queue/main/pr-7895-deadbeef".to_owned();
    assert!(
        plan_stale_pr_run_wedges(
            "Generous-Corp/pulp",
            &merge_group,
            &[pr],
            &wedge_required_checks(),
        )
        .is_empty(),
        "merge-group cleanup remains a separate fully-paginated queue-absence rule"
    );
}

#[test]
fn stale_pr_wedge_is_pulp_macos_policy_only() {
    let (pr, runs) = wedge_runs();
    assert!(
        plan_stale_pr_run_wedges(
            "another-owner/pulp",
            &runs,
            std::slice::from_ref(&pr),
            &wedge_required_checks(),
        )
        .is_empty()
    );
    assert!(
        plan_stale_pr_run_wedges(
            "Generous-Corp/pulp",
            &runs,
            &[pr],
            &[RequiredCheck {
                context: "linux".to_owned(),
                app_id: None,
            }],
        )
        .is_empty()
    );
}

fn queue_state_fixture(name: &str) -> serde_json::Value {
    let path = format!(
        "{}/tests/fixtures/github/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).expect("fixture")).expect("json")
}

#[test]
fn green_head_checks_do_not_arm_a_head_the_queue_ejected_for_failed_checks() {
    // #8811: the merge group failed, so the queue ejected the head, but the
    // head's own required checks stayed green.
    let mut pr = green_pr();
    pr.head_sha = "e147f2d09972babcc9977e82a46470e17f9de538".to_owned();
    let decision = classify_pr(&pr, &queue_policy(), &BTreeMap::new());
    assert_eq!(decision, StewardDecision::ArmMergeQueue);
    let report = crate::pr_queue_state::explain_pr_queue_state(&queue_state_fixture(
        "pr_real_8811_same_head_ejected.json",
    ));
    let verdict = crate::pr_queue_state::internal_enqueue_verdict(&report, &pr.head_sha);
    assert!(!arm_survives_queue_state(&decision, &verdict));

    let new_head = crate::pr_queue_state::explain_pr_queue_state(&queue_state_fixture(
        "pr_ejected_new_head.json",
    ));
    let head = new_head.head_oid.clone().expect("head");
    let verdict = crate::pr_queue_state::internal_enqueue_verdict(&new_head, &head);
    assert!(arm_survives_queue_state(&decision, &verdict));
}

#[test]
fn fleet_hold_labels_deny_admission_and_removal_readmits() {
    let policy = queue_policy();
    for held in [
        "owner-decision",
        "Owner-Decision",
        "superseded",
        "PARKED/linux",
    ] {
        let mut pr = green_pr();
        assert_eq!(
            classify_pr(&pr, &policy, &BTreeMap::new()),
            StewardDecision::ArmMergeQueue,
            "control: the unlabelled PR is admitted"
        );
        pr.labels.push(held.to_owned());
        assert_eq!(
            classify_pr(&pr, &policy, &BTreeMap::new()),
            StewardDecision::ExcludedLabel {
                label: held.to_owned()
            },
            "{held}"
        );
        pr.labels.clear();
        assert_eq!(
            classify_pr(&pr, &policy, &BTreeMap::new()),
            StewardDecision::ArmMergeQueue
        );
    }
}

/// Generous-Corp/pulp#13127 (2026-11-30): a `shipyard:hold` security fix
/// that was DIRTY read `merge_state:DIRTY`, a repair-lane row, and the repair
/// lane pushed a base merge over the owner's reviewed fix. A held pull request
/// reads its label, never a state the repair lane is routed to.
#[test]
fn a_shipyard_hold_label_keeps_a_dirty_or_red_pr_off_the_repair_route() {
    let policy = queue_policy();
    for held in ["shipyard:hold", "Shipyard:Hold"] {
        let mut dirty = green_pr();
        dirty.merge_state = "DIRTY".to_owned();
        assert!(
            matches!(
                classify_pr(&dirty, &policy, &BTreeMap::new()),
                StewardDecision::NeedsUpdate { .. }
            ),
            "control: an unheld DIRTY PR still goes to the repair route"
        );
        dirty.labels.push(held.to_owned());
        assert_eq!(
            classify_pr(&dirty, &policy, &BTreeMap::new()),
            StewardDecision::ExcludedLabel {
                label: held.to_owned()
            },
            "{held} on a DIRTY head"
        );
    }
    assert_eq!(
        crate::merge_steward::excluded_admission_label(&["shipyard:no-auto-merge".to_owned()]),
        Some("shipyard:no-auto-merge".to_owned()),
        "every HOLD_LABELS label is a fleet hold"
    );
    assert_eq!(
        crate::merge_steward::excluded_admission_label(&["shipyard:holder".to_owned()]),
        None
    );
}

/// Every `HOLD_LABELS` entry denies admission, in any case, and removing it
/// readmits. The opt-out label is set to something else here, so
/// `shipyard:no-auto-merge` is judged as a hold label, not as the opt-out.
#[test]
fn every_hold_labels_entry_denies_admission_and_removal_readmits() {
    let mut policy = queue_policy();
    policy.opt_out_label = "repo:opt-out".to_owned();
    for held in [
        "shipyard:hold",
        "SHIPYARD:HOLD",
        "shipyard:no-auto-merge",
        "Shipyard:No-Auto-Merge",
    ] {
        let mut pr = green_pr();
        assert_eq!(
            classify_pr(&pr, &policy, &BTreeMap::new()),
            StewardDecision::ArmMergeQueue,
            "control: the unlabelled PR is admitted"
        );
        pr.labels.push(held.to_owned());
        assert_eq!(
            classify_pr(&pr, &policy, &BTreeMap::new()),
            StewardDecision::ExcludedLabel {
                label: held.to_owned()
            },
            "{held}"
        );
        pr.labels.clear();
        assert_eq!(
            classify_pr(&pr, &policy, &BTreeMap::new()),
            StewardDecision::ArmMergeQueue,
            "{held} removed"
        );
    }
}

/// Under the default policy `shipyard:no-auto-merge` is the opt-out label and
/// still reads `OptedOut`; `shipyard:hold` is excluded either way.
#[test]
fn default_policy_keeps_the_opt_out_and_excludes_shipyard_hold() {
    let policy = queue_policy();
    let mut pr = green_pr();
    pr.labels.push("shipyard:no-auto-merge".to_owned());
    assert_eq!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::OptedOut
    );
    pr.labels = vec!["shipyard:hold".to_owned()];
    assert_eq!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::ExcludedLabel {
            label: "shipyard:hold".to_owned()
        }
    );
}

/// On a base with no merge queue, a held PR never reaches the exact-head
/// merge decision.
#[test]
fn shipyard_hold_denies_the_exact_head_merge_path_too() {
    let mut policy = queue_policy();
    policy.merge_queue = false;
    let mut pr = green_pr();
    pr.labels.push("shipyard:hold".to_owned());
    assert_eq!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::ExcludedLabel {
            label: "shipyard:hold".to_owned()
        }
    );
}

#[test]
fn a_hold_label_denies_the_exact_head_merge_path_too() {
    let mut policy = queue_policy();
    policy.merge_queue = false;
    let mut pr = green_pr();
    pr.labels.push("owner-decision".to_owned());
    assert!(matches!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::ExcludedLabel { .. }
    ));
}

#[test]
fn a_hold_label_outranks_queue_position() {
    let mut pr = green_pr();
    pr.queue_position = Some(0);
    pr.labels.push("owner-decision".to_owned());
    assert!(matches!(
        classify_pr(&pr, &queue_policy(), &BTreeMap::new()),
        StewardDecision::ExcludedLabel { .. }
    ));
}

fn run_check(conclusion: &str, observed_at: &str, check_id: Option<u64>) -> StewardCheck {
    StewardCheck {
        name: "required".to_owned(),
        source: StewardCheckSource::CheckRun,
        app_id: None,
        status: "COMPLETED".to_owned(),
        conclusion: Some(conclusion.to_owned()),
        run_id: Some(10),
        observed_at: Some(observed_at.to_owned()),
        check_id,
        description: None,
    }
}

fn decision_for(checks: Vec<StewardCheck>) -> StewardDecision {
    let mut pr = green_pr();
    pr.checks = checks;
    classify_pr(&pr, &queue_policy(), &BTreeMap::new())
}

#[test]
fn rerun_success_with_earlier_timestamp_but_higher_id_is_green() {
    // The stale failed attempt carries the later timestamp (a repeated DST
    // hour); the rerun that passed has the higher check-run id.
    let failure = run_check("FAILURE", "2026-11-01T09:42:22Z", Some(124_798_936_965));
    let success = run_check("SUCCESS", "2026-11-01T09:23:21Z", Some(124_807_721_073));
    for checks in [
        vec![failure.clone(), success.clone()],
        vec![success.clone(), failure.clone()],
    ] {
        assert_eq!(decision_for(checks), StewardDecision::ArmMergeQueue);
    }
}

#[test]
fn newer_failure_with_earlier_timestamp_but_higher_id_is_red() {
    let success = run_check("SUCCESS", "2026-11-01T09:42:22Z", Some(100));
    let failure = run_check("FAILURE", "2026-11-01T09:23:21Z", Some(200));
    for checks in [
        vec![success.clone(), failure.clone()],
        vec![failure.clone(), success.clone()],
    ] {
        assert!(matches!(
            decision_for(checks),
            StewardDecision::RequiredFailed { .. }
        ));
    }
}

/// A cancelled duplicate followed by a later success decides as success in
/// either listing order: the reviewer-side "required checks green at head"
/// selection takes the newest run per name, never the first listed
/// (Generous-Corp/vellum#866 sat about two hours on a cancelled duplicate).
#[test]
fn a_cancelled_duplicate_followed_by_a_later_success_selects_the_success() {
    let rule = RequiredCheck {
        context: "required".to_owned(),
        app_id: None,
    };
    let cancelled = run_check("CANCELLED", "2026-11-01T08:32:18Z", Some(156_621_170_097));
    let success = run_check("SUCCESS", "2026-11-01T08:51:20Z", Some(156_619_697_364));
    for checks in [
        vec![cancelled.clone(), success.clone()],
        vec![success.clone(), cancelled.clone()],
    ] {
        let selected = selected_required_check(&checks, &rule).expect("selected");
        assert_eq!(selected.conclusion.as_deref(), Some("SUCCESS"));
        assert_eq!(decision_for(checks), StewardDecision::ArmMergeQueue);
    }
}

#[test]
fn a_newer_cancelled_duplicate_beats_an_older_success() {
    let success = run_check("SUCCESS", "2026-11-01T09:00:00Z", Some(100));
    let cancelled = run_check("CANCELLED", "2026-11-01T09:10:00Z", Some(101));
    for checks in [
        vec![success.clone(), cancelled.clone()],
        vec![cancelled, success],
    ] {
        assert!(matches!(
            decision_for(checks),
            StewardDecision::RerunTransient { .. }
        ));
    }
}

#[test]
fn a_cancelled_duplicate_without_id_yields_to_success() {
    let cancelled = run_check("CANCELLED", "2026-11-01T09:42:22Z", None);
    let success = run_check("SUCCESS", "2026-11-01T09:23:21Z", Some(101));
    assert_eq!(
        decision_for(vec![cancelled, success]),
        StewardDecision::ArmMergeQueue
    );
}

#[test]
fn newer_cancelled_check_run_beats_an_older_success_status() {
    let mut success = run_check("SUCCESS", "2026-11-01T09:00:00Z", Some(100));
    success.source = StewardCheckSource::StatusContext;
    let cancelled = run_check("CANCELLED", "2026-11-01T09:02:00Z", Some(102));
    for checks in [
        vec![success.clone(), cancelled.clone()],
        vec![cancelled, success],
    ] {
        assert!(matches!(
            decision_for(checks),
            StewardDecision::RerunTransient { .. }
        ));
    }
}

#[test]
fn mixed_surface_failure_beats_a_newer_cancelled_run() {
    let mut failure = run_check("FAILURE", "2026-11-01T09:00:00Z", Some(101));
    failure.source = StewardCheckSource::StatusContext;
    let cancelled = run_check("CANCELLED", "2026-11-01T09:02:00Z", Some(102));
    for checks in [
        vec![failure.clone(), cancelled.clone()],
        vec![cancelled, failure],
    ] {
        assert!(matches!(
            decision_for(checks),
            StewardDecision::RequiredFailed { .. }
        ));
    }
}

#[test]
fn an_idless_pending_row_cannot_hide_a_higher_id_failure() {
    let failure = run_check("FAILURE", "2026-11-01T09:00:00Z", Some(101));
    let pending = run_check("", "2026-11-01T09:01:00Z", None);
    let success = run_check("SUCCESS", "2026-11-01T09:02:00Z", Some(100));
    let permutations = [
        vec![failure.clone(), pending.clone(), success.clone()],
        vec![failure.clone(), success.clone(), pending.clone()],
        vec![pending.clone(), failure.clone(), success.clone()],
        vec![pending.clone(), success.clone(), failure.clone()],
        vec![success.clone(), failure.clone(), pending.clone()],
        vec![success, pending, failure],
    ];
    for checks in permutations {
        assert!(!matches!(
            decision_for(checks),
            StewardDecision::ArmMergeQueue
        ));
    }
}

#[test]
fn newer_identified_failure_beats_an_older_idless_success() {
    let failure = run_check("FAILURE", "2026-11-01T09:02:00Z", Some(101));
    let success = run_check("SUCCESS", "2026-11-01T09:00:00Z", None);
    for checks in [
        vec![failure.clone(), success.clone()],
        vec![success, failure],
    ] {
        assert!(matches!(
            decision_for(checks),
            StewardDecision::RequiredFailed { .. }
        ));
    }
}

#[test]
fn identical_check_ids_keep_the_non_green_observation() {
    let success = run_check("SUCCESS", "2026-11-01T09:02:00Z", Some(100));
    let failure = run_check("FAILURE", "2026-11-01T09:00:00Z", Some(100));
    for checks in [
        vec![success.clone(), failure.clone()],
        vec![failure, success],
    ] {
        assert!(matches!(
            decision_for(checks),
            StewardDecision::RequiredFailed { .. }
        ));
    }
}

#[test]
fn missing_ids_fall_back_to_timestamp_order() {
    let old_failure = run_check("FAILURE", "2026-11-01T01:00:00Z", None);
    let new_success = run_check("SUCCESS", "2026-11-01T02:00:00Z", None);
    assert_eq!(
        decision_for(vec![new_success, old_failure]),
        StewardDecision::ArmMergeQueue
    );
}

#[test]
fn status_context_uses_status_id_over_skewed_timestamp() {
    let policy = queue_policy();
    let context = crate::merge_steward::DEFAULT_APPROVAL_CONTEXT;
    let status = |conclusion: &str, at: &str, id: u64| StewardCheck {
        name: context.to_owned(),
        source: StewardCheckSource::StatusContext,
        app_id: None,
        status: "COMPLETED".to_owned(),
        conclusion: Some(conclusion.to_owned()),
        run_id: None,
        observed_at: Some(at.to_owned()),
        check_id: Some(id),
        description: None,
    };
    let mut pr = green_pr();
    pr.checks = vec![
        status("FAILURE", "2026-11-01T09:42:00Z", 5),
        status("SUCCESS", "2026-11-01T09:23:00Z", 9),
    ];
    assert!(approval_status_agrees(&pr, &policy));
    pr.checks.reverse();
    assert!(approval_status_agrees(&pr, &policy));
    pr.checks[0] = status("FAILURE", "2026-11-01T09:00:00Z", 12);
    assert!(!approval_status_agrees(&pr, &policy));
}

#[test]
fn equal_check_timestamps_use_the_larger_id() {
    let older_id_failure = run_check("FAILURE", "2026-11-01T09:00:00Z", Some(100));
    let newer_id_success = run_check("SUCCESS", "2026-11-01T09:00:00Z", Some(101));
    assert_eq!(
        decision_for(vec![older_id_failure, newer_id_success]),
        StewardDecision::ArmMergeQueue
    );
}

#[test]
fn job_id_is_parsed_from_details_url() {
    assert_eq!(
        job_id_from_url("https://github.com/o/r/actions/runs/41289906175/job/124807721073"),
        Some(124_807_721_073)
    );
    assert_eq!(
        job_id_from_url("https://github.com/o/r/actions/runs/1"),
        None
    );
}

#[test]
fn id_less_success_cannot_hide_an_identified_failure() {
    let older_with_id = run_check("FAILURE", "2026-11-01T01:00:00Z", Some(999));
    let newer_without_id = run_check("SUCCESS", "2026-11-01T02:00:00Z", None);
    for checks in [
        vec![older_with_id.clone(), newer_without_id.clone()],
        vec![newer_without_id.clone(), older_with_id.clone()],
    ] {
        assert!(matches!(
            decision_for(checks),
            StewardDecision::RequiredFailed { .. }
        ));
    }
}

#[test]
fn ids_of_different_surfaces_are_not_compared() {
    let mut status = run_check("SUCCESS", "2026-11-01T02:00:00Z", Some(1));
    status.source = StewardCheckSource::StatusContext;
    let run = run_check("FAILURE", "2026-11-01T01:00:00Z", Some(9_999));
    assert_eq!(cmp_recency(&status, &run), std::cmp::Ordering::Greater);
}

/// A pull request whose approval job has failed its check run while the head
/// only awaits a verdict: the `review-verdict` status is `pending`.
fn awaiting_verdict_pr(status_state: &str, status_conclusion: Option<&str>) -> StewardPullRequest {
    let context = crate::merge_steward::DEFAULT_APPROVAL_CONTEXT;
    let mut pr = green_pr();
    pr.checks.push(StewardCheck {
        name: context.to_owned(),
        source: StewardCheckSource::StatusContext,
        app_id: Some(15368),
        status: status_state.to_owned(),
        conclusion: status_conclusion.map(str::to_owned),
        run_id: None,
        observed_at: Some("2026-11-03T10:00:00Z".to_owned()),
        check_id: Some(7),
        description: None,
    });
    pr.checks.push(StewardCheck {
        name: context.to_owned(),
        source: StewardCheckSource::CheckRun,
        app_id: Some(15368),
        status: "COMPLETED".to_owned(),
        conclusion: Some("FAILURE".to_owned()),
        run_id: Some(11),
        observed_at: Some("2026-11-03T10:00:05Z".to_owned()),
        check_id: Some(99),
        description: None,
    });
    pr
}

fn approval_policy() -> StewardPolicy {
    let mut policy = queue_policy();
    policy.required_checks.push(RequiredCheck {
        context: crate::merge_steward::DEFAULT_APPROVAL_CONTEXT.to_owned(),
        app_id: Some(15368),
    });
    policy
}

#[test]
fn a_pending_approval_status_reads_as_waiting_even_under_a_failed_check_run() {
    let pr = awaiting_verdict_pr("IN_PROGRESS", None);
    assert!(approval_status_pending(&pr, &approval_policy()));
    assert_eq!(
        classify_pr(&pr, &approval_policy(), &BTreeMap::new()),
        StewardDecision::WaitingRequired {
            contexts: vec!["review-verdict (app_id=15368)".to_owned()]
        }
    );
}

#[test]
fn a_failed_approval_status_stays_required_failed() {
    // Control: the same failed check run under a `failure` status is a real
    // refusal, never waiting.
    let pr = awaiting_verdict_pr("COMPLETED", Some("FAILURE"));
    assert!(!approval_status_pending(&pr, &approval_policy()));
    assert!(matches!(
        classify_pr(&pr, &approval_policy(), &BTreeMap::new()),
        StewardDecision::RequiredFailed { .. }
    ));
}

#[test]
fn a_pending_approval_status_never_agrees_or_arms() {
    let mut pr = awaiting_verdict_pr("IN_PROGRESS", None);
    pr.checks.retain(|check| {
        check.source == StewardCheckSource::StatusContext || check.name == "required"
    });
    assert!(!approval_status_agrees(&pr, &approval_policy()));
    // Even with every other required check green and a passing approval check
    // run, the pending status keeps the head from being admitted.
    pr.checks.push(StewardCheck {
        name: "review-verdict".to_owned(),
        source: StewardCheckSource::CheckRun,
        app_id: Some(15368),
        status: "COMPLETED".to_owned(),
        conclusion: Some("SUCCESS".to_owned()),
        run_id: Some(12),
        observed_at: Some("2026-11-03T10:00:01Z".to_owned()),
        check_id: Some(100),
        description: None,
    });
    assert_ne!(
        classify_pr(&pr, &approval_policy(), &BTreeMap::new()),
        StewardDecision::ArmMergeQueue
    );
}

#[test]
fn a_pending_approval_status_on_an_exact_head_base_is_waiting_not_failed() {
    let mut policy = approval_policy();
    policy.merge_queue = false;
    let mut pr = awaiting_verdict_pr("IN_PROGRESS", None);
    // Only the status is observed: the app-bound rule is satisfied by a green
    // check run, but the pending status still refuses.
    pr.checks.retain(|check| {
        check.source == StewardCheckSource::StatusContext || check.name == "required"
    });
    pr.checks.push(StewardCheck {
        name: "review-verdict".to_owned(),
        source: StewardCheckSource::CheckRun,
        app_id: Some(15368),
        status: "COMPLETED".to_owned(),
        conclusion: Some("SUCCESS".to_owned()),
        run_id: Some(12),
        observed_at: Some("2026-11-03T10:00:01Z".to_owned()),
        check_id: Some(100),
        description: None,
    });
    assert!(policy.server_enforced_exact_head_merge());
    assert!(matches!(
        approval_status_refusal(&pr, &policy),
        Some(StewardDecision::WaitingRequired { .. })
    ));
    pr.checks[1].status = "COMPLETED".to_owned();
    pr.checks[1].conclusion = Some("FAILURE".to_owned());
    assert!(matches!(
        approval_status_refusal(&pr, &policy),
        Some(StewardDecision::RequiredFailed { .. })
    ));
}

#[test]
fn a_failed_ordinary_check_outranks_a_pending_approval_status() {
    let mut pr = awaiting_verdict_pr("IN_PROGRESS", None);
    pr.checks[0].conclusion = Some("FAILURE".to_owned());
    let decision = classify_pr(&pr, &approval_policy(), &BTreeMap::new());
    assert_eq!(
        decision,
        StewardDecision::RequiredFailed {
            contexts: vec!["required".to_owned()]
        }
    );
    // Control: with the ordinary check green only the reviewer remains, and
    // admission still refuses.
    let waiting = awaiting_verdict_pr("IN_PROGRESS", None);
    assert!(matches!(
        classify_pr(&waiting, &approval_policy(), &BTreeMap::new()),
        StewardDecision::WaitingRequired { .. }
    ));
}

fn check(name: &str, status: &str, conclusion: Option<&str>) -> StewardCheck {
    StewardCheck {
        name: name.to_owned(),
        source: StewardCheckSource::CheckRun,
        app_id: None,
        status: status.to_owned(),
        conclusion: conclusion.map(str::to_owned),
        run_id: Some(11),
        observed_at: Some("2026-11-07T03:24:29Z".to_owned()),
        check_id: None,
        description: None,
    }
}

/// #11698's head at 03:24: `Enforce version & skill sync` red while the
/// `macos` gate was still running. A red required check must read failed,
/// never pending, and must never arm.
fn pulp_11698_head() -> (StewardPullRequest, StewardPolicy) {
    let mut pr = green_pr();
    pr.checks = vec![
        check("macos", "IN_PROGRESS", None),
        check("Enforce version & skill sync", "COMPLETED", Some("FAILURE")),
    ];
    let mut policy = queue_policy();
    policy.required_checks = ["macos", "Enforce version & skill sync"]
        .into_iter()
        .map(|context| RequiredCheck {
            context: context.to_owned(),
            app_id: None,
        })
        .collect();
    (pr, policy)
}

#[test]
fn a_red_required_check_beside_a_pending_one_is_listed_and_never_arms() {
    let (pr, mut policy) = pulp_11698_head();
    for guards in [EjectionGuards::default(), EjectionGuards::for_base(true)] {
        policy.ejection_guards = guards;
        // Admission still waits for a settled head (recovery depends on it),
        // and never arms.
        assert_eq!(
            classify_pr(&pr, &policy, &BTreeMap::new()),
            StewardDecision::WaitingRequired {
                contexts: vec!["macos".to_owned()]
            }
        );
        assert_eq!(
            failed_required_contexts(&pr, &policy),
            vec!["Enforce version & skill sync".to_owned()]
        );
    }
}

#[test]
fn a_red_required_check_never_arms_whatever_the_guards() {
    let (mut pr, mut policy) = pulp_11698_head();
    pr.checks[0] = check("macos", "COMPLETED", Some("SUCCESS"));
    for guards in [EjectionGuards::default(), EjectionGuards::for_base(true)] {
        policy.ejection_guards = guards;
        assert!(matches!(
            classify_pr(&pr, &policy, &BTreeMap::new()),
            StewardDecision::RequiredFailed { .. }
        ));
    }
    // A rerun of the red check in progress is pending again, not failed: the
    // newest observation decides.
    pr.checks.push(StewardCheck {
        observed_at: Some("2026-11-07T03:40:00Z".to_owned()),
        ..check("Enforce version & skill sync", "IN_PROGRESS", None)
    });
    assert!(failed_required_contexts(&pr, &policy).is_empty());
    assert!(matches!(
        classify_pr(&pr, &policy, &BTreeMap::new()),
        StewardDecision::WaitingRequired { .. }
    ));
}

/// The awaiting reading counts only the bound app's statuses, and prefers the
/// REST history over a description-less rollup copy of the same status.
#[test]
fn approval_awaiting_ignores_other_creators_and_rollup_copies() {
    let status =
        |state: &str, conclusion: Option<&str>, app: Option<u64>, id: Option<u64>| StewardCheck {
            name: "review-verdict".to_owned(),
            source: StewardCheckSource::StatusContext,
            app_id: app,
            status: state.to_owned(),
            conclusion: conclusion.map(str::to_owned),
            run_id: None,
            observed_at: Some("2026-11-11T11:25:01Z".to_owned()),
            check_id: id,
            description: None,
        };
    let held = status("COMPLETED", Some("FAILURE"), Some(15368), Some(1));
    // Someone else's newer pending status cannot mask the bound app's HOLD.
    let mut spoof = status("IN_PROGRESS", None, None, Some(2));
    spoof.observed_at = Some("2026-11-11T12:00:00Z".to_owned());
    assert!(!approval_awaiting(
        &[held.clone(), spoof.clone()],
        "review-verdict",
        Some(15368)
    ));
    // Control: an unbound rule does read it.
    assert!(approval_awaiting(&[held, spoof], "review-verdict", None));
    // A rollup copy (no id, read as failure) at the same time as the REST row
    // the parser read as pending: the REST row decides.
    let rollup_copy = status("COMPLETED", Some("FAILURE"), Some(15368), None);
    let rest_pending = status("IN_PROGRESS", None, Some(15368), Some(3));
    assert!(approval_awaiting(
        &[rollup_copy.clone(), rest_pending],
        "review-verdict",
        Some(15368)
    ));
    // Only the rollup copy: it is what we have, and it reads red.
    assert!(!approval_awaiting(
        &[rollup_copy],
        "review-verdict",
        Some(15368)
    ));
}

/// The real Vellum descriptions (#415, #418, 2026-11-13) read as waiting on
/// reviewers; a HOLD, another head, or any other text stays red.
#[test]
fn review_status_descriptions_that_only_wait_on_reviewers() {
    let head = "bc24e3defdf4ea3e888977df308992d64d3f9ef0";
    assert_eq!(
        review_waiting(
            ".github/workflows/observatory-overdue-issue.yml and 1 more: needs 2 counted APPROVEs of head bc24e3defdf4 from different signers and sessio…",
            head
        ),
        Some("approvals_missing")
    );
    assert_eq!(
        review_waiting(
            ".shipyard/config.toml and 1 more: needs 2 counted APPROVEs of head bc24e3defdf4 from different signers and sessions; has 1 (pulp-review)",
            head
        ),
        Some("approvals_missing")
    );
    assert_eq!(
        review_waiting("awaiting reviewer verdict for head bc24e3defdf4", head),
        Some("no_verdict")
    );
    assert_eq!(
        review_waiting(
            "no reviewer verdict names head bc24e3defdf4; it needs a review",
            head
        ),
        Some("no_verdict")
    );
    for red in [
        "a HOLD naming head bc24e3defdf4 makes it un-approvable",
        "x: needs 2 counted APPROVEs of head bc24e3defdf4; on hold until the owner decides",
        "x: needs 2 counted APPROVEs of head bc24e3defdf4; held by pulp-review",
        "awaiting reviewer verdict for head bc24e3defdf4 (Hold requested)",
        "x: needs 2 counted APPROVEs of head 0000000aaaaa from different signers; has 0",
        "release-path files changed without CODEOWNERS",
        "",
    ] {
        assert_eq!(review_waiting(red, head), None, "{red:?}");
    }
    // A word that merely contains "hold" is not a HOLD.
    assert_eq!(
        review_waiting(
            "x: needs 2 counted APPROVEs of head bc24e3defdf4; threshold 2",
            head
        ),
        Some("approvals_missing")
    );
    assert!(is_review_gate("release-path-review", "review-verdict"));
    assert!(is_review_gate("post-review-verdict", ""));
    assert!(is_review_gate("custom-approval", "custom-approval"));
    assert!(!is_review_gate("macos", "review-verdict"));
}

/// The dedicated `review-verdict` App's bot, as a rollout would configure it.
fn verdict_app() -> StatusApp {
    StatusApp {
        id: 4_242_424,
        bot_login: "fleet-verdict[bot]".to_owned(),
        bot_user_id: 9_191_919,
    }
}

/// The App's `review-verdict` status as the steward reads one.
fn app_status(app_id: Option<u64>) -> StewardCheck {
    StewardCheck {
        name: "review-verdict".to_owned(),
        source: StewardCheckSource::StatusContext,
        app_id,
        status: "COMPLETED".to_owned(),
        conclusion: Some("SUCCESS".to_owned()),
        run_id: None,
        observed_at: Some("2026-11-24T00:00:00Z".to_owned()),
        check_id: Some(1),
        description: None,
    }
}

#[test]
fn the_verdict_apps_status_maps_to_its_app_only_when_configured() {
    let login = Some("fleet-verdict[bot]");
    let user = Some(9_191_919);
    with_status_app(None, || {
        assert_eq!(status_creator_app_id(login, user), None);
        // GitHub Actions maps whatever is configured.
        assert_eq!(
            status_creator_app_id(
                Some("github-actions[bot]"),
                Some(GITHUB_ACTIONS_BOT_USER_ID)
            ),
            Some(GITHUB_ACTIONS_APP_ID)
        );
    });
    with_status_app(Some(verdict_app()), || {
        assert_eq!(status_creator_app_id(login, user), Some(4_242_424));
        // Login and user id must both match.
        assert_eq!(status_creator_app_id(login, Some(1)), None);
        assert_eq!(status_creator_app_id(Some("someone[bot]"), user), None);
        assert_eq!(
            status_creator_app_id(
                Some("github-actions[bot]"),
                Some(GITHUB_ACTIONS_BOT_USER_ID)
            ),
            Some(GITHUB_ACTIONS_APP_ID)
        );
    });
}

#[test]
fn a_rule_bound_to_the_verdict_app_selects_its_status_only_when_configured() {
    let mut policy = queue_policy();
    policy.required_checks = vec![RequiredCheck {
        context: "review-verdict".to_owned(),
        app_id: Some(4_242_424),
    }];
    let selection = |pr: &StewardPullRequest| required_selections(pr, &policy);
    with_status_app(None, || {
        let mut pr = green_pr();
        pr.checks = vec![app_status(status_creator_app_id(
            Some("fleet-verdict[bot]"),
            Some(9_191_919),
        ))];
        let selected = selection(&pr);
        assert_eq!(selected[0].selected_source, None, "{selected:?}");
    });
    with_status_app(Some(verdict_app()), || {
        let mut pr = green_pr();
        pr.checks = vec![app_status(status_creator_app_id(
            Some("fleet-verdict[bot]"),
            Some(9_191_919),
        ))];
        let selected = selection(&pr);
        assert_eq!(
            selected,
            vec![RequiredSelection {
                context: "review-verdict".to_owned(),
                required_app_id: Some(4_242_424),
                selected_source: Some("status"),
                selected_app_id: Some(4_242_424),
                selected_state: Some("SUCCESS".to_owned()),
            }]
        );
    });
}

#[test]
fn the_status_app_setting_refuses_github_actions_and_malformed_tables() {
    let parse = |text: &str| {
        let table: toml::Table = text.parse().expect("toml");
        StatusApp::from_value(table.get("app"))
    };
    assert_eq!(StatusApp::from_value(None), Ok(None));
    assert_eq!(
        parse("app = { id = 4242424, bot_login = \"fleet-verdict[bot]\", bot_user_id = 9191919 }"),
        Ok(Some(verdict_app()))
    );
    for bad in [
        "app = { id = 15368, bot_login = \"fleet-verdict[bot]\", bot_user_id = 9191919 }",
        "app = { id = 1, bot_login = \"github-actions[bot]\", bot_user_id = 9191919 }",
        "app = { id = 1, bot_login = \"fleet-verdict[bot]\", bot_user_id = 41898282 }",
        "app = { id = 1, bot_login = \"fleet-verdict\", bot_user_id = 2 }",
        "app = { id = 0, bot_login = \"fleet-verdict[bot]\", bot_user_id = 2 }",
        "app = { id = 1, bot_login = \"fleet-verdict[bot]\", bot_user_id = 2, extra = 1 }",
        "app = 5",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
}

mod bot_adoption {
    //! `[auto_merge] adopt_bot_authors`: an unlabeled bot pull request is
    //! adopted only at a head that is admissible now.
    use super::*;

    const ACTIONS_APP: u64 = 15368;

    fn bound(name: &str, conclusion: Option<&str>) -> StewardCheck {
        StewardCheck {
            app_id: Some(ACTIONS_APP),
            ..check(
                name,
                if conclusion.is_some() {
                    "COMPLETED"
                } else {
                    "IN_PROGRESS"
                },
                conclusion,
            )
        }
    }

    /// v8-builder's shape: no merge queue, `review-verdict` and the CI
    /// checks required and bound to GitHub Actions, the managed-label policy
    /// the CLI always runs, and the bot list from the base config.
    fn policy(adopt: &[&str]) -> StewardPolicy {
        let ejection_guards = EjectionGuards {
            adopt_bot_authors: adopt.iter().map(|bot| (*bot).to_owned()).collect(),
            ..EjectionGuards::default()
        };
        StewardPolicy {
            merge_queue: false,
            managed_label: Some("shipyard:managed".to_owned()),
            required_checks: ["review-verdict", "unit-tests"]
                .into_iter()
                .map(|context| RequiredCheck {
                    context: context.to_owned(),
                    app_id: Some(ACTIONS_APP),
                })
                .collect(),
            ejection_guards,
            ..queue_policy()
        }
    }

    fn dependabot_pr() -> StewardPullRequest {
        StewardPullRequest {
            author: Some("app/dependabot".to_owned()),
            head_branch: "dependabot/github_actions/github-actions-1".to_owned(),
            labels: vec!["dependencies".to_owned(), "shipyard:unmanaged".to_owned()],
            checks: vec![
                bound("review-verdict", Some("SUCCESS")),
                bound("unit-tests", Some("SUCCESS")),
            ],
            ..green_pr()
        }
    }

    fn decide(pr: &StewardPullRequest, policy: &StewardPolicy) -> StewardDecision {
        classify_pr(pr, policy, &BTreeMap::new())
    }

    #[test]
    fn an_approved_green_bot_head_is_admitted_when_the_base_adopts_the_bot() {
        assert_eq!(
            decide(&dependabot_pr(), &policy(&["dependabot"])),
            StewardDecision::ArmMergeQueue
        );
    }

    #[test]
    fn a_bot_the_base_does_not_list_stays_unmanaged() {
        for adopt in [&[][..], &["renovate"][..]] {
            assert_eq!(
                decide(&dependabot_pr(), &policy(adopt)),
                StewardDecision::Unmanaged,
                "{adopt:?}"
            );
        }
    }

    #[test]
    fn a_person_or_unknown_author_named_like_the_bot_stays_unmanaged() {
        for author in [
            Some("dependabot"),
            Some("dependabot[bot]"),
            Some("app/dependabot-fork"),
            Some("app/"),
            None,
        ] {
            let pr = StewardPullRequest {
                author: author.map(str::to_owned),
                ..dependabot_pr()
            };
            assert_eq!(
                decide(&pr, &policy(&["dependabot"])),
                StewardDecision::Unmanaged,
                "{author:?}"
            );
        }
    }

    #[test]
    fn a_bot_head_that_is_not_admissible_stays_unmanaged() {
        let adopt = policy(&["dependabot"]);
        let cases: Vec<(&str, StewardPullRequest)> = vec![
            (
                "verdict pending",
                StewardPullRequest {
                    checks: vec![
                        bound("review-verdict", None),
                        bound("unit-tests", Some("SUCCESS")),
                    ],
                    ..dependabot_pr()
                },
            ),
            (
                "verdict HOLD",
                StewardPullRequest {
                    checks: vec![
                        bound("review-verdict", Some("FAILURE")),
                        bound("unit-tests", Some("SUCCESS")),
                    ],
                    ..dependabot_pr()
                },
            ),
            (
                "verdict from another producer",
                StewardPullRequest {
                    checks: vec![
                        StewardCheck {
                            app_id: Some(1),
                            ..bound("review-verdict", Some("SUCCESS"))
                        },
                        bound("unit-tests", Some("SUCCESS")),
                    ],
                    ..dependabot_pr()
                },
            ),
            (
                "required check red",
                StewardPullRequest {
                    checks: vec![
                        bound("review-verdict", Some("SUCCESS")),
                        bound("unit-tests", Some("FAILURE")),
                    ],
                    ..dependabot_pr()
                },
            ),
            (
                "checks never read",
                StewardPullRequest {
                    checks: Vec::new(),
                    ..dependabot_pr()
                },
            ),
            (
                "draft",
                StewardPullRequest {
                    draft: true,
                    ..dependabot_pr()
                },
            ),
            (
                "conflicting",
                StewardPullRequest {
                    merge_state: "DIRTY".to_owned(),
                    ..dependabot_pr()
                },
            ),
        ];
        for (name, pr) in cases {
            assert_eq!(decide(&pr, &adopt), StewardDecision::Unmanaged, "{name}");
        }
    }

    #[test]
    fn a_disagreeing_approval_status_keeps_the_bot_unmanaged() {
        let mut pr = dependabot_pr();
        // A newer HOLD status from a producer the bound rule does not select:
        // the required check stays green, but the verdict disagrees.
        pr.checks.push(StewardCheck {
            source: StewardCheckSource::StatusContext,
            app_id: Some(1),
            observed_at: Some("2026-11-08T00:00:00Z".to_owned()),
            ..check("review-verdict", "COMPLETED", Some("FAILURE"))
        });
        let mut no_adoption = policy(&[]);
        no_adoption.managed_label = None;
        assert_eq!(
            decide(&pr, &no_adoption),
            StewardDecision::RequiredFailed {
                contexts: vec!["review-verdict (commit status)".to_owned()]
            },
            "the fixture must leave the bound required check green"
        );
        // On either merge path: a merge-queue base has no exact-head merge
        // refusal of its own, so adoption must read the verdict itself.
        for merge_queue in [false, true] {
            let mut adopt = policy(&["dependabot"]);
            adopt.merge_queue = merge_queue;
            assert_eq!(
                decide(&pr, &adopt),
                StewardDecision::Unmanaged,
                "merge_queue={merge_queue}"
            );
        }
    }

    #[test]
    fn an_approval_rule_not_bound_to_an_app_never_adopts() {
        for merge_queue in [false, true] {
            let mut adopt = policy(&["dependabot"]);
            adopt.merge_queue = merge_queue;
            for rule in &mut adopt.required_checks {
                if rule.context == "review-verdict" {
                    rule.app_id = None;
                }
            }
            assert_eq!(
                decide(&dependabot_pr(), &adopt),
                StewardDecision::Unmanaged,
                "merge_queue={merge_queue}"
            );
            // And with no approval rule at all.
            adopt
                .required_checks
                .retain(|rule| rule.context != "review-verdict");
            assert_eq!(
                decide(&dependabot_pr(), &adopt),
                StewardDecision::Unmanaged,
                "merge_queue={merge_queue}, no approval rule"
            );
        }
    }

    #[test]
    fn a_merge_queue_base_adopts_an_approved_head_and_keeps_it_queued() {
        let mut adopt = policy(&["dependabot"]);
        adopt.merge_queue = true;
        assert_eq!(
            decide(&dependabot_pr(), &adopt),
            StewardDecision::ArmMergeQueue
        );
        let queued = StewardPullRequest {
            queue_position: Some(0),
            ..dependabot_pr()
        };
        assert_eq!(
            decide(&queued, &adopt),
            StewardDecision::Queued { position: 0 }
        );
        // A queued head whose approval is gone is not adopted.
        let unapproved = StewardPullRequest {
            checks: vec![
                bound("review-verdict", None),
                bound("unit-tests", Some("SUCCESS")),
            ],
            ..queued
        };
        assert_eq!(decide(&unapproved, &adopt), StewardDecision::Unmanaged);
    }

    #[test]
    fn holds_and_opt_outs_outrank_adoption() {
        let adopt = policy(&["dependabot"]);
        for (label, expected) in [
            ("shipyard:no-auto-merge", StewardDecision::OptedOut),
            (
                "owner-decision",
                StewardDecision::ExcludedLabel {
                    label: "owner-decision".to_owned(),
                },
            ),
            (
                "5·unresolved",
                StewardDecision::ProvenanceBlocked {
                    labels: vec!["5·unresolved".to_owned()],
                },
            ),
        ] {
            let mut pr = dependabot_pr();
            pr.labels.push(label.to_owned());
            assert_eq!(decide(&pr, &adopt), expected, "{label}");
        }
    }
}

/// The `ghapp` queue-arm guard refuses the same hold labels admission does:
/// its `ADMISSION_HOLD_LABELS` / `ADMISSION_HOLD_PREFIX` name every label
/// `excluded_admission_label` matches.
#[test]
fn the_queue_arm_guard_refuses_the_same_hold_labels() {
    let guard = crate::ghapp_guards::MANAGED_GUARDS
        .iter()
        .find(|guard| guard.name == "queue-arm-guard")
        .expect("queue-arm-guard is bundled");
    let source = std::str::from_utf8(guard.contents).expect("utf-8");
    let start = source
        .find("ADMISSION_HOLD_LABELS = (")
        .expect("ADMISSION_HOLD_LABELS");
    let block = &source[start..start + source[start..].find(')').expect("tuple end")];
    let mut exact = vec![OWNER_DECISION_LABEL, SUPERSEDED_LABEL];
    exact.extend(crate::pr_watch::flags::HOLD_LABELS);
    let listed = block.matches('"').count() / 2;
    assert_eq!(listed, exact.len(), "{block}");
    for label in exact {
        assert!(block.contains(&format!("\"{label}\"")), "{label}: {block}");
        assert!(excluded_admission_label(&[label.to_owned()]).is_some());
    }
    assert!(
        source.contains(&format!(
            "ADMISSION_HOLD_PREFIX = \"{PARKED_LABEL_PREFIX}\""
        )),
        "parked prefix"
    );
}

#[test]
fn full_object_id_validator_accepts_sha1_and_sha256_only() {
    assert!(super::is_full_sha(&"a".repeat(40)));
    assert!(super::is_full_sha(&"b".repeat(64)));
    assert!(super::is_full_sha(&"b".repeat(40)));
    assert!(!super::is_full_sha(&"a".repeat(39)));
    assert!(!super::is_full_sha(&"a".repeat(65)));
}
