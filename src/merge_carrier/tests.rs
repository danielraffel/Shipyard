use chrono::{DateTime, Utc};
use serde_json::json;

use super::*;

const HEAD: &str = "1111111111111111111111111111111111111111";
const GROUP: &str = "2222222222222222222222222222222222222222";

fn at(value: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(value)
        .expect("timestamp")
        .with_timezone(&Utc)
}

fn green(context: &str) -> RequiredFact {
    RequiredFact {
        context: context.to_owned(),
        status: "COMPLETED".to_owned(),
        conclusion: Some("SUCCESS".to_owned()),
        run_id: Some(1),
    }
}

fn required(context: &str, conclusion: &str, run_id: u64) -> RequiredFact {
    RequiredFact {
        context: context.to_owned(),
        status: "COMPLETED".to_owned(),
        conclusion: Some(conclusion.to_owned()),
        run_id: Some(run_id),
    }
}

fn run(id: u64, event: &str, head: &str, status: &str, attempt: u64) -> RunFact {
    RunFact {
        id,
        workflow: "build.yml".to_owned(),
        event: event.to_owned(),
        head_sha: head.to_owned(),
        status: status.to_owned(),
        conclusion: (status == "completed").then(|| "cancelled".to_owned()),
        run_attempt: attempt,
        run_started_at: Some(at("2026-10-09T08:00:00Z")),
        // A completed head run carries the interruption signature unless a
        // test replaces its jobs.
        jobs: if status == "completed" {
            vec![job("macos", "cancelled", None)]
        } else {
            Vec::new()
        },
    }
}

fn job(name: &str, conclusion: &str, runner: Option<&str>) -> JobFact {
    // A no-runner cancellation waited 17 minutes: the starvation signature.
    JobFact {
        name: name.to_owned(),
        status: "completed".to_owned(),
        conclusion: Some(conclusion.to_owned()),
        runner_name: runner.map(str::to_owned),
        created_at: Some(at("2026-10-09T08:02:00Z")),
        completed_at: Some(at("2026-10-09T08:19:00Z")),
        superseded: false,
        cancelled_by_actor: false,
    }
}

fn armed() -> CarrierFacts {
    CarrierFacts {
        repo: "owner/repo".to_owned(),
        number: 7,
        head_sha: HEAD.to_owned(),
        draft: false,
        labels: Vec::new(),
        merge_state: "BLOCKED".to_owned(),
        queue: CarrierQueueFact::ArmedNotQueued,
        approved_head: true,
        approval_evidence: Some("arm_event:2026-10-09T08:00:00+00:00".to_owned()),
        review_marker: None,
        carry_approval: None,
        carry_approval_detail: None,
        carries_last_day: None,
        head_is_carry: false,
        required: vec![green("macos"), green("Enforce")],
        runs: Vec::new(),
        observed_at: at("2026-10-09T10:00:00Z"),
    }
}

fn ejected_with(jobs: Vec<JobFact>) -> CarrierFacts {
    let mut group = run(50, "merge_group", GROUP, "completed", 1);
    group.jobs = jobs;
    CarrierFacts {
        queue: CarrierQueueFact::Ejected {
            reason: "failed_checks".to_owned(),
            new_head_since: false,
            merge_group_commit: Some(GROUP.to_owned()),
        },
        runs: vec![group],
        ..armed()
    }
}

fn starved_macos() -> Vec<JobFact> {
    vec![
        job("classify", "success", Some("hosted-1")),
        job("macos", "cancelled", None),
    ]
}

fn held(plan: &CarrierPlan) -> &CarrierHold {
    match &plan.decision {
        CarrierDecision::Hold { hold } => hold,
        CarrierDecision::Propose { action } => panic!("expected a hold, got {action:?}"),
    }
}

// Negative controls: each of these must never produce an action.

#[test]
fn a_conflicting_pull_request_is_never_acted_on() {
    for state in ["DIRTY", "CONFLICTING", "dirty"] {
        let mut facts = ejected_with(starved_macos());
        facts.merge_state = state.to_owned();
        assert!(matches!(
            held(&plan(&facts)),
            CarrierHold::Conflicting { .. }
        ));
        let mut facts = armed();
        facts.merge_state = state.to_owned();
        facts.required = vec![required("macos", "CANCELLED", 9)];
        facts.runs = vec![run(9, "pull_request", HEAD, "completed", 1)];
        assert!(matches!(
            held(&plan(&facts)),
            CarrierHold::Conflicting { .. }
        ));
    }
}

#[test]
fn a_failed_required_run_is_never_redispatched() {
    for conclusion in ["FAILURE", "TIMED_OUT", "ACTION_REQUIRED"] {
        let mut facts = armed();
        facts.required = vec![required("macos", conclusion, 9)];
        facts.runs = vec![run(9, "pull_request", HEAD, "completed", 1)];
        assert_eq!(
            held(&plan(&facts)),
            &CarrierHold::RequiredFailed {
                contexts: vec!["macos".to_owned()]
            },
            "{conclusion}"
        );
    }
}

#[test]
fn a_cancelled_run_beside_a_failure_is_not_redispatched() {
    let mut facts = armed();
    facts.required = vec![
        required("macos", "CANCELLED", 9),
        required("Enforce", "FAILURE", 10),
    ];
    facts.runs = vec![run(9, "pull_request", HEAD, "completed", 1)];
    assert!(matches!(
        held(&plan(&facts)),
        CarrierHold::RequiredFailed { .. }
    ));
}

#[test]
fn a_head_without_the_approval_record_is_never_rearmed() {
    let mut facts = ejected_with(starved_macos());
    facts.approved_head = false;
    assert_eq!(held(&plan(&facts)), &CarrierHold::HeadNotApproved);
}

#[test]
fn a_head_pushed_after_the_removal_is_never_rearmed() {
    let mut facts = ejected_with(starved_macos());
    facts.queue = CarrierQueueFact::Ejected {
        reason: "failed_checks".to_owned(),
        new_head_since: true,
        merge_group_commit: Some(GROUP.to_owned()),
    };
    assert_eq!(held(&plan(&facts)), &CarrierHold::HeadMovedSinceRemoval);
}

#[test]
fn an_unarmed_pull_request_is_never_acted_on_even_when_approved() {
    let mut facts = armed();
    facts.queue = CarrierQueueFact::NeverArmed;
    facts.required = vec![required("macos", "CANCELLED", 9)];
    facts.runs = vec![run(9, "pull_request", HEAD, "completed", 1)];
    assert_eq!(held(&plan(&facts)), &CarrierHold::Unarmed);
}

#[test]
fn queued_drafts_closed_and_unreadable_pull_requests_are_held() {
    let mut facts = armed();
    facts.queue = CarrierQueueFact::Queued;
    assert_eq!(held(&plan(&facts)), &CarrierHold::Queued);
    facts.queue = CarrierQueueFact::NotOpen;
    assert_eq!(held(&plan(&facts)), &CarrierHold::NotOpen);
    facts.queue = CarrierQueueFact::Unknown {
        detail: "timeline missing".to_owned(),
    };
    assert!(matches!(
        held(&plan(&facts)),
        CarrierHold::QueueStateUnknown { .. }
    ));
    let mut facts = armed();
    facts.draft = true;
    assert_eq!(held(&plan(&facts)), &CarrierHold::Draft);
}

#[test]
fn a_removal_whose_required_job_failed_is_not_an_interruption() {
    // A failing job with an empty runner name still ran somewhere.
    for runner in [Some("m5-pulp-gate-01"), None, Some("")] {
        let facts = ejected_with(vec![job("macos", "failure", runner)]);
        assert_eq!(
            held(&plan(&facts)),
            &CarrierHold::RemovalNotInterruption {
                causes: vec!["gate_failed".to_owned()]
            },
            "{runner:?}"
        );
    }
}

#[test]
fn a_cancellation_after_a_runner_took_the_job_is_not_starvation() {
    let facts = ejected_with(vec![job("macos", "cancelled", Some("m1-pulp-gate-02"))]);
    assert_eq!(
        held(&plan(&facts)),
        &CarrierHold::RemovalNotInterruption {
            causes: vec!["cancelled_after_start".to_owned()]
        }
    );
}

#[test]
fn a_no_runner_cancel_within_seconds_is_not_starvation() {
    // A superseding push or concurrency cancel also leaves runner_name empty.
    let mut quick = job("macos", "cancelled", None);
    quick.completed_at = Some(at("2026-10-09T08:02:20Z"));
    let facts = ejected_with(vec![quick.clone()]);
    assert_eq!(
        held(&plan(&facts)),
        &CarrierHold::RemovalNotInterruption {
            causes: vec!["cancelled_before_wait".to_owned()]
        }
    );
    quick.created_at = None;
    let facts = ejected_with(vec![quick]);
    assert!(matches!(
        held(&plan(&facts)),
        CarrierHold::RemovalNotInterruption { .. }
    ));
}

#[test]
fn conflict_and_manual_removals_are_left_to_people() {
    let mut facts = ejected_with(starved_macos());
    facts.queue = CarrierQueueFact::Ejected {
        reason: "merge_conflict".to_owned(),
        new_head_since: false,
        merge_group_commit: None,
    };
    assert_eq!(held(&plan(&facts)), &CarrierHold::RemovedForConflict);
    for reason in ["manual", "invalid_merge_commit", "branch_protection"] {
        facts.queue = CarrierQueueFact::Ejected {
            reason: reason.to_owned(),
            new_head_since: false,
            merge_group_commit: Some(GROUP.to_owned()),
        };
        assert!(
            matches!(held(&plan(&facts)), CarrierHold::RemovedByPerson { .. }),
            "{reason}"
        );
    }
}

#[test]
fn a_removal_with_no_attributable_job_is_held() {
    let mut facts = ejected_with(Vec::new());
    assert!(matches!(
        held(&plan(&facts)),
        CarrierHold::RemovalUnclassified { .. }
    ));
    facts.runs.clear();
    assert!(matches!(
        held(&plan(&facts)),
        CarrierHold::RemovalUnclassified { .. }
    ));
    let facts = ejected_with(vec![job("macos", "success", Some("m5"))]);
    assert!(matches!(
        held(&plan(&facts)),
        CarrierHold::RemovalUnclassified { .. }
    ));
}

#[test]
fn a_removal_whose_group_run_is_still_live_is_held() {
    let mut facts = ejected_with(starved_macos());
    facts.runs[0].status = "in_progress".to_owned();
    assert!(matches!(
        held(&plan(&facts)),
        CarrierHold::RemovalUnclassified { .. }
    ));
}

// True positives.

/// A hold label stops the re-arm (and every other carrier action) on a
/// removal the carrier would otherwise re-arm, in any spelling.
#[test]
fn a_held_pull_request_is_never_rearmed() {
    for label in [
        "shipyard:hold",
        "Shipyard:Hold",
        "shipyard:no-auto-merge",
        "owner-decision",
        "PARKED/linux",
    ] {
        let mut facts = ejected_with(starved_macos());
        facts.labels = vec!["bug".to_owned(), label.to_owned()];
        assert_eq!(
            held(&plan(&facts)),
            &CarrierHold::ExcludedLabel {
                label: label.to_owned()
            },
            "{label}"
        );
    }
    // Control: an ordinary label still re-arms.
    let mut facts = ejected_with(starved_macos());
    facts.labels = vec!["bug".to_owned()];
    assert!(matches!(
        plan(&facts).action(),
        Some(CarrierAction::Rearm { .. })
    ));
}

/// A hold label stops the merge update (a push to the held branch, the
/// pulp#13127 class) and the re-dispatch as well as the re-arm.
#[test]
fn a_held_pull_request_is_never_updated_or_redispatched() {
    let mut behind = armed();
    behind.merge_state = "BEHIND".to_owned();
    behind.carry_approval = Some("review:shipyard-review[bot] app=1".to_owned());
    behind.carries_last_day = Some(0);
    let mut cancelled = armed();
    cancelled.required = vec![required("macos", "CANCELLED", 9), green("Enforce")];
    cancelled.runs = vec![run(9, "pull_request", HEAD, "completed", 1)];
    for mut facts in [behind, cancelled] {
        assert!(plan(&facts).action().is_some(), "control: unheld acts");
        facts.labels = vec!["shipyard:hold".to_owned()];
        assert_eq!(
            held(&plan(&facts)),
            &CarrierHold::ExcludedLabel {
                label: "shipyard:hold".to_owned()
            }
        );
    }
}

#[test]
fn a_starved_removal_rearms_the_exact_head() {
    let plan = plan(&ejected_with(starved_macos()));
    assert_eq!(
        plan.action(),
        Some(&CarrierAction::Rearm {
            head: HEAD.to_owned()
        })
    );
}

#[test]
fn an_advisory_failure_beside_a_starved_required_job_still_rearms() {
    let facts = ejected_with(vec![
        job("Linux (x64) [github-hosted]", "failure", Some("hosted")),
        job("macos", "cancelled", None),
    ]);
    assert!(matches!(
        plan(&facts).action(),
        Some(CarrierAction::Rearm { .. })
    ));
}

#[test]
fn a_starved_preamble_with_a_skipped_required_job_rearms() {
    let facts = ejected_with(vec![
        job("classify", "cancelled", None),
        job("macos", "skipped", None),
    ]);
    assert!(matches!(
        plan(&facts).action(),
        Some(CarrierAction::Rearm { .. })
    ));
}

#[test]
fn a_starved_removal_whose_head_checks_failed_since_is_not_rearmed() {
    let mut facts = ejected_with(starved_macos());
    facts.required = vec![required("macos", "FAILURE", 3)];
    assert!(matches!(
        held(&plan(&facts)),
        CarrierHold::RequiredFailed { .. }
    ));
}

#[test]
fn a_cancelled_required_run_is_redispatched() {
    let mut facts = armed();
    facts.required = vec![required("macos", "CANCELLED", 9), green("Enforce")];
    facts.runs = vec![run(9, "pull_request", HEAD, "completed", 1)];
    assert_eq!(
        plan(&facts).action(),
        Some(&CarrierAction::Redispatch {
            head: HEAD.to_owned(),
            run_ids: vec![9]
        })
    );
}

#[test]
fn the_rerun_budget_is_read_from_github_attempts() {
    let mut facts = armed();
    facts.required = vec![required("macos", "CANCELLED", 9)];
    facts.runs = vec![run(9, "pull_request", HEAD, "completed", 1)];
    facts.runs[0].run_started_at = Some(at("2026-10-09T07:00:00Z"));
    assert!(plan(&facts).action().is_some(), "the one rerun is left");
    // A second interruption on the same head, after the one rerun.
    facts.runs[0].run_attempt = 2;
    assert_eq!(
        held(&plan(&facts)),
        &CarrierHold::RedispatchBudgetSpent { run_ids: vec![9] }
    );
}

#[test]
fn a_fresh_run_of_a_rerun_check_on_the_same_head_is_not_rerun() {
    let mut facts = armed();
    facts.required = vec![required("macos", "CANCELLED", 12)];
    let mut earlier = run(9, "pull_request", HEAD, "completed", 2);
    earlier.run_started_at = Some(at("2026-10-09T07:00:00Z"));
    facts.runs = vec![earlier, run(12, "pull_request", HEAD, "completed", 1)];
    assert_eq!(
        held(&plan(&facts)),
        &CarrierHold::RedispatchBudgetSpent { run_ids: vec![12] }
    );
}

#[test]
fn a_cancel_without_the_interruption_signature_is_not_redispatched() {
    let cases: [(&str, Option<&str>, &str, bool); 5] = [
        // A person cancelled the run after a runner took it.
        ("cancelled", Some("m3-vm-2"), "2026-10-09T08:19:00Z", false),
        // A supersede or a person ended it within seconds.
        ("cancelled", None, "2026-10-09T08:02:30Z", false),
        // Well past the runner-assignment timeout.
        ("cancelled", None, "2026-10-09T08:40:00Z", false),
        // A concurrency supersede inside the window.
        ("cancelled", None, "2026-10-09T08:19:00Z", true),
        // A job that ran and failed beside the cancelled run's conclusion.
        ("failure", Some("m3-vm-2"), "2026-10-09T08:19:00Z", false),
    ];
    for (conclusion, runner, completed, superseded) in cases {
        let mut facts = armed();
        facts.required = vec![required("macos", "CANCELLED", 9)];
        let mut cancelled = run(9, "pull_request", HEAD, "completed", 1);
        let mut only = job("macos", conclusion, runner);
        only.completed_at = Some(at(completed));
        only.superseded = superseded;
        cancelled.jobs = vec![only];
        facts.runs = vec![cancelled];
        assert!(
            matches!(
                held(&plan(&facts)),
                CarrierHold::NotInterruption { run_id: 9, .. }
            ),
            "{conclusion} {runner:?} {completed} {superseded}"
        );
    }
}

#[test]
fn timed_out_startup_failure_and_stale_are_results_not_interruptions() {
    for conclusion in ["TIMED_OUT", "STARTUP_FAILURE", "STALE"] {
        let mut facts = armed();
        facts.required = vec![required("macos", conclusion, 9)];
        facts.runs = vec![run(9, "pull_request", HEAD, "completed", 1)];
        assert!(
            matches!(held(&plan(&facts)), CarrierHold::RequiredFailed { .. }),
            "{conclusion}"
        );
    }
}

#[test]
fn reruns_are_bounded_per_pull_request_per_hour() {
    let mut facts = armed();
    facts.required = vec![
        required("macos", "CANCELLED", 9),
        required("Enforce", "CANCELLED", 10),
    ];
    let mut recent_a = run(8, "pull_request", HEAD, "completed", 2);
    recent_a.workflow = "drift-slow.yml".to_owned();
    recent_a.conclusion = Some("success".to_owned());
    recent_a.run_started_at = Some(at("2026-10-09T09:30:00Z"));
    let macos = run(9, "pull_request", HEAD, "completed", 1);
    let mut other = run(10, "pull_request", HEAD, "completed", 1);
    other.workflow = "version-skill-check.yml".to_owned();
    facts.runs = vec![recent_a.clone(), macos.clone(), other.clone()];
    // One rerun inside the hour leaves room for one more.
    let plan_one = plan(&facts);
    assert!(
        matches!(plan_one.action(), Some(CarrierAction::Redispatch { run_ids, .. }) if run_ids.len() == 1),
        "{plan_one:?}"
    );
    let mut recent_b = run(11, "pull_request", HEAD, "completed", 2);
    recent_b.workflow = "drift-fast.yml".to_owned();
    recent_b.conclusion = Some("success".to_owned());
    recent_b.run_started_at = Some(at("2026-10-09T09:45:00Z"));
    facts.runs = vec![recent_a, macos, other, recent_b];
    assert!(matches!(
        held(&plan(&facts)),
        CarrierHold::RedispatchBudgetSpent { .. }
    ));
}

#[test]
fn a_live_retry_of_the_same_workflow_holds_the_redispatch() {
    let mut facts = armed();
    facts.required = vec![required("macos", "CANCELLED", 9)];
    facts.runs = vec![
        run(9, "pull_request", HEAD, "completed", 1),
        run(12, "pull_request", HEAD, "in_progress", 1),
    ];
    assert_eq!(
        held(&plan(&facts)),
        &CarrierHold::RunStillLive { run_ids: vec![12] }
    );
}

#[test]
fn a_cancelled_status_with_no_readable_run_is_held() {
    let mut facts = armed();
    facts.required = vec![RequiredFact {
        context: "Vellum freeze".to_owned(),
        status: "COMPLETED".to_owned(),
        conclusion: Some("CANCELLED".to_owned()),
        run_id: None,
    }];
    assert_eq!(
        held(&plan(&facts)),
        &CarrierHold::RunFactMissing {
            contexts: vec!["Vellum freeze".to_owned()]
        }
    );
    facts.required[0].run_id = Some(9);
    facts.runs = vec![run(9, "pull_request", GROUP, "completed", 1)];
    assert!(matches!(
        held(&plan(&facts)),
        CarrierHold::RunFactMissing { .. }
    ));
}

#[test]
fn a_green_behind_head_proposes_a_merge_update_and_a_clean_one_waits() {
    let mut facts = armed();
    facts.merge_state = "BEHIND".to_owned();
    facts.carry_approval = Some("review:shipyard-review[bot] app=1".to_owned());
    facts.carries_last_day = Some(0);
    assert_eq!(
        plan(&facts).action(),
        Some(&CarrierAction::UpdateBranch {
            head: HEAD.to_owned()
        })
    );
    facts.merge_state = "CLEAN".to_owned();
    assert_eq!(held(&plan(&facts)), &CarrierHold::AwaitingQueue);
    facts.required = vec![RequiredFact {
        context: "macos".to_owned(),
        status: "IN_PROGRESS".to_owned(),
        conclusion: None,
        run_id: Some(4),
    }];
    facts.merge_state = "BEHIND".to_owned();
    assert!(matches!(
        held(&plan(&facts)),
        CarrierHold::WaitingRequired { .. }
    ));
}

#[test]
fn a_carry_holds_without_approval_with_a_live_run_or_with_the_budget_spent() {
    let mut facts = armed();
    facts.merge_state = "BEHIND".to_owned();
    facts.carries_last_day = Some(0);
    // The arm record alone is not a carry approval.
    assert!(matches!(
        held(&plan(&facts)),
        CarrierHold::CarryNotApproved { .. }
    ));
    facts.carry_approval = Some("review:shipyard-review[bot] app=1".to_owned());
    facts.runs = vec![run(12, "pull_request", HEAD, "in_progress", 1)];
    assert_eq!(
        held(&plan(&facts)),
        &CarrierHold::RunStillLive { run_ids: vec![12] }
    );
    facts.runs.clear();
    facts.carries_last_day = None;
    assert_eq!(held(&plan(&facts)), &CarrierHold::CarryBudgetUnknown);
    facts.carries_last_day = Some(MAX_CARRIES_PER_DAY);
    assert_eq!(
        held(&plan(&facts)),
        &CarrierHold::CarryBudgetSpent { carries: 2 }
    );
    facts.carries_last_day = Some(1);
    assert!(plan(&facts).action().is_some());
}

#[test]
fn facts_and_plans_round_trip_as_json_for_replay() {
    let facts = ejected_with(starved_macos());
    let encoded = serde_json::to_value(&facts).expect("encode facts");
    let decoded: CarrierFacts = serde_json::from_value(encoded).expect("decode facts");
    assert_eq!(decoded, facts);
    let plan = plan(&decoded);
    assert_eq!(
        serde_json::to_value(&plan).expect("encode plan"),
        json!({"number": 7, "head_sha": HEAD, "decision": "propose", "action": "rearm", "head": HEAD})
    );
    let hold = super::plan(&armed());
    assert_eq!(
        serde_json::to_value(&hold).expect("encode hold"),
        json!({"number": 7, "head_sha": HEAD, "decision": "hold", "hold": "awaiting_queue"})
    );
}

#[test]
fn class_names_parse_both_spellings() {
    assert_eq!(
        CarrierClass::parse("redispatch"),
        Some(CarrierClass::Redispatch)
    );
    assert_eq!(CarrierClass::parse("rearm"), Some(CarrierClass::Rearm));
    assert_eq!(
        CarrierClass::parse("update-branch"),
        Some(CarrierClass::UpdateBranch)
    );
    assert_eq!(CarrierClass::parse("merge"), None);
}

fn timeline(nodes: &serde_json::Value, truncated: bool) -> serde_json::Value {
    json!({"data": {"repository": {"pullRequest": {"timelineItems": {
        "pageInfo": {"hasPreviousPage": truncated}, "nodes": nodes}}}}})
}

#[test]
fn the_head_is_armed_only_by_an_arm_event_after_it_arrived() {
    let pushed = json!({"__typename": "PullRequestCommit", "commit": {"oid": HEAD,
        "checkSuites": {"nodes": [{"createdAt": "2026-10-09T07:00:00Z"}]}}});
    let armed = |at: &str| json!({"__typename": "AutoMergeEnabledEvent", "createdAt": at});
    let after = timeline(&json!([pushed, armed("2026-10-09T08:00:00Z")]), false);
    assert_eq!(
        head_arm_time(&after, HEAD),
        Ok(Some(at("2026-10-09T08:00:00Z")))
    );
    let before = timeline(&json!([armed("2026-10-09T06:00:00Z"), pushed]), false);
    assert_eq!(head_arm_time(&before, HEAD), Ok(None));
    // A later force-push of the same head resets its arrival.
    let force = json!({"__typename": "HeadRefForcePushedEvent", "createdAt": "2026-10-09T09:00:00Z",
        "afterCommit": {"oid": HEAD}});
    let repushed = timeline(
        &json!([pushed, armed("2026-10-09T08:00:00Z"), force]),
        false,
    );
    assert_eq!(head_arm_time(&repushed, HEAD), Ok(None));
}

#[test]
fn an_arrival_the_window_cannot_show_proves_nothing() {
    let armed = json!({"__typename": "AutoMergeEnabledEvent", "createdAt": "2026-10-09T08:00:00Z"});
    assert!(head_arm_time(&timeline(&json!([armed.clone()]), true), HEAD).is_err());
    assert_eq!(
        head_arm_time(&timeline(&json!([armed]), false), HEAD),
        Ok(None)
    );
    assert!(head_arm_time(&json!({}), HEAD).is_err());
}

#[test]
fn another_head_s_force_push_is_never_this_head_s_arrival() {
    // The current head has no check suite yet, so the timeline cannot say when
    // it arrived. A force-push to a different oid before the arm must not
    // stand in for it.
    let pushed = json!({"__typename": "PullRequestCommit", "commit": {"oid": HEAD,
        "checkSuites": {"nodes": []}}});
    let other = json!({"__typename": "HeadRefForcePushedEvent", "createdAt": "2026-10-09T07:00:00Z",
        "afterCommit": {"oid": GROUP}});
    let armed = json!({"__typename": "AutoMergeEnabledEvent", "createdAt": "2026-10-09T08:00:00Z"});
    let complete = timeline(
        &json!([other.clone(), armed.clone(), pushed.clone()]),
        false,
    );
    assert_eq!(head_arm_time(&complete, HEAD), Ok(None));
    let truncated = timeline(&json!([other, armed, pushed]), true);
    assert!(head_arm_time(&truncated, HEAD).is_err());
}
