//! Every open pull request names why it is not merging, and since when.
use super::*;
use crate::app::merge_steward_cmd::blocked_on::{
    self, GateRead, RowFacts, SinceHint, Stall, classify, summarize,
};
use crate::head_approval::ApprovalBlocker;
use crate::merge_steward::StewardCheckSource;

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CHECKS_GREEN_AT: &str = "2026-07-26T00:00:00Z";

/// A pull request with `labels`, `merge_state` and the given rollup.
fn pr_with(number: u64, labels: &[&str], merge_state: &str, rollup: &Value) -> ObservedPr {
    parse_pr(
        &json!({
            "id": format!("PR_{number}"),
            "number": number,
            "isDraft": false,
            "baseRefName": "main",
            "headRefOid": HEAD,
            "headRefName": "feature",
            "mergeStateStatus": merge_state,
            "autoMergeRequest": null,
            "author": {"login": "app/shipyard-local"},
            "labels": labels.iter().map(|name| json!({"name": name})).collect::<Vec<_>>(),
            "statusCheckRollup": rollup,
        }),
        &BTreeMap::new(),
    )
    .expect("PR")
}

fn green_rollup() -> Value {
    json!([{"__typename": "CheckRun", "name": "macos", "status": "COMPLETED",
            "conclusion": "SUCCESS", "completedAt": CHECKS_GREEN_AT,
            "detailsUrl": "https://github.com/owner/repo/actions/runs/100"}])
}

fn row(pr: &ObservedPr, mutation: Option<&str>, approval: GateRead<'_>) -> (Stall, SinceHint) {
    let policy = queue_policy();
    let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
    classify(
        &RowFacts {
            pr: &pr.fact,
            decision: &decision,
            mutation,
            error: None,
            approval,
            enqueued_at: None,
            ejection: None,
        },
        &policy,
    )
}

fn token(pr: &ObservedPr, mutation: Option<&str>) -> String {
    row(pr, mutation, GateRead::Unread).0.blocked_on
}

#[test]
fn a_green_head_nobody_reviewed_is_no_verdict_since_its_checks_went_green() {
    let pr = pr_with(1, &[], "CLEAN", &green_rollup());
    let (blocked, hint) = row(
        &pr,
        Some("waiting_head_approval"),
        GateRead::Refused(&ApprovalBlocker::NoVerdict),
    );
    assert_eq!(blocked.blocked_on, "no_verdict");
    assert_eq!(blocked.since.as_deref(), Some(CHECKS_GREEN_AT));
    assert_eq!(blocked.since_source, Some("checks_green"));
    assert_eq!(hint, SinceHint::Known);
}

/// What the arm guard prints for a head whose only approval, of an earlier
/// head, does not carry (the pulp#13731 shape).
const GUARD_NO_VERDICT: &str = "queue-arm-guard: refusing to arm or merge an unreviewed head: \
    PR #13731 (Generous-Corp/pulp): no reviewer verdict names head aaaaaaaaaaaa; it needs a \
    comment whose last line is `verdict: APPROVE head:aaaaaaaaaaaa`. The approval of \
    bbbbbbbbbbbb does not carry: the approval records no review base.\nqueue-arm-guard: fix: {}";

fn row_with_error(pr: &ObservedPr, error: &str, approval: GateRead<'_>) -> (Stall, SinceHint) {
    let policy = queue_policy();
    let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
    classify(
        &RowFacts {
            pr: &pr.fact,
            decision: &decision,
            mutation: Some("waiting_head_approval"),
            error: Some(error),
            approval,
            enqueued_at: None,
            ejection: None,
        },
        &policy,
    )
}

/// pulp#13731: the `review-verdict` check was green on a carried approval the
/// guard refuses, the gate read admitted the head, and the row read `ready`
/// ("nothing to do") while the guard refused every pass.
#[test]
fn a_head_the_gate_admits_but_the_guard_finds_no_verdict_for_needs_review() {
    let pr = pr_with(13731, &[], "CLEAN", &green_rollup());
    let (blocked, _) = row_with_error(&pr, GUARD_NO_VERDICT, GateRead::Admits);
    assert_eq!(blocked.blocked_on, "no_verdict");
    assert_eq!(
        crate::merge_steward::dwell::state_for_token(&blocked.blocked_on, "review-verdict"),
        Some(crate::merge_steward::dwell::DwellState::NeedsReview)
    );
    assert!(
        blocked
            .blocked_detail
            .as_deref()
            .is_some_and(|detail| detail.contains("no reviewer verdict names head aaaaaaaaaaaa")),
        "{blocked:?}"
    );
}

/// A guard refusal that is not about a missing verdict leaves the admitted
/// head's reading alone.
#[test]
fn an_admitted_head_with_another_guard_refusal_is_not_read_as_unreviewed() {
    let pr = pr_with(13732, &[], "CLEAN", &green_rollup());
    let other = "queue-arm-guard: refusing the queue mutation: cannot read the queue";
    let (blocked, _) = row_with_error(&pr, other, GateRead::Admits);
    assert_eq!(blocked.blocked_on, "ready");
}

#[test]
fn a_held_head_names_holder_and_comment() {
    let pr = pr_with(2, &[], "CLEAN", &green_rollup());
    let hold = ApprovalBlocker::Held {
        holder: "infra-review2".to_owned(),
        record: "comment",
        id: Some(6_544_000_001),
        at: Some("2026-10-31T15:00:00Z".to_owned()),
    };
    let (blocked, _) = row(&pr, Some("waiting_head_approval"), GateRead::Refused(&hold));
    assert_eq!(blocked.blocked_on, "held:review-verdict");
    assert_eq!(blocked.since.as_deref(), Some("2026-10-31T15:00:00Z"));
    assert_eq!(blocked.since_source, Some("hold_posted"));
    assert_eq!(
        blocked.blocked_detail.as_deref(),
        Some("held head: needs a new head")
    );
    let held_by = blocked.held_by.expect("holder");
    assert_eq!(
        (held_by.holder.as_str(), held_by.record, held_by.id),
        ("infra-review2", "comment", Some(6_544_000_001))
    );
}

/// The #11175 shape at the report layer: a refused head whose approval was
/// excluded reads as the exclusion, dated by the approval, never `no_verdict`.
#[test]
fn an_excluded_approval_never_reads_as_no_verdict() {
    let pr = pr_with(11175, &[], "CLEAN", &green_rollup());
    let excluded = ApprovalBlocker::Excluded {
        reason: "unattributed",
        detail: "its session stamp is unattributed".to_owned(),
        id: Some(6_544_869_514),
        at: Some("2026-10-31T14:43:31Z".to_owned()),
    };
    let (blocked, _) = row(
        &pr,
        Some("waiting_head_approval"),
        GateRead::Refused(&excluded),
    );
    assert_eq!(blocked.blocked_on, "approval_excluded:unattributed");
    assert_ne!(blocked.blocked_on, "no_verdict");
    assert_eq!(blocked.since.as_deref(), Some("2026-10-31T14:43:31Z"));
    assert!(
        blocked
            .blocked_detail
            .as_deref()
            .is_some_and(|detail| detail.contains("6544869514")),
        "{blocked:?}"
    );
}

#[test]
fn a_stale_head_approval_is_dated_by_this_heads_green_checks() {
    let pr = pr_with(3, &[], "CLEAN", &green_rollup());
    let stale = ApprovalBlocker::StaleHead {
        approved_head: "b".repeat(40),
        at: Some("2026-01-01T00:00:00Z".to_owned()),
    };
    let (blocked, _) = row(
        &pr,
        Some("waiting_head_approval"),
        GateRead::Refused(&stale),
    );
    assert_eq!(blocked.blocked_on, "approval_excluded:stale_head");
    assert_eq!(blocked.since.as_deref(), Some(CHECKS_GREEN_AT));
}

#[test]
fn a_refusal_whose_gate_could_not_be_read_says_so() {
    let pr = pr_with(4, &[], "CLEAN", &green_rollup());
    assert_eq!(token(&pr, Some("waiting_head_approval")), "approval_unread");
}

#[test]
fn owner_decision_and_skip_labels_win_over_the_pipeline_state() {
    let owner = pr_with(5, &["owner-decision"], "CLEAN", &green_rollup());
    let (blocked, hint) = row(&owner, Some("waiting_head_approval"), GateRead::Unread);
    assert_eq!(blocked.blocked_on, "owner_decision");
    assert_eq!(hint, SinceHint::Labeled("owner-decision".to_owned()));
    let superseded = pr_with(6, &["superseded"], "DIRTY", &green_rollup());
    assert_eq!(token(&superseded, None), "excluded_label:superseded");
    let parked = pr_with(7, &["PARKED/linux"], "CLEAN", &green_rollup());
    assert_eq!(token(&parked, None), "excluded_label:PARKED/linux");
    let opted_out = pr_with(8, &["steward:skip"], "CLEAN", &green_rollup());
    assert_eq!(token(&opted_out, None), "excluded_label:steward:skip");
}

/// A held PR that is still queued or armed says it can still land, and
/// `next_action` carries it; a held PR that is neither does not.
#[test]
fn a_held_pr_still_queued_or_armed_says_it_is_in_flight() {
    let mut queued = pr_with(9, &["shipyard:hold"], "CLEAN", &green_rollup());
    queued.fact.queue_position = Some(2);
    let (blocked, _) = row(&queued, None, GateRead::Unread);
    assert_eq!(blocked.blocked_on, "excluded_label:shipyard:hold");
    let detail = blocked.blocked_detail.clone().expect("in-flight detail");
    assert!(
        detail.contains("in the merge queue at position 2"),
        "{detail}"
    );
    assert!(
        detail.contains("the steward dequeues a held pull request"),
        "{detail}"
    );
    let next = crate::app::merge_steward_cmd::next_action::for_row(
        &crate::app::merge_steward_cmd::next_action::RowContext {
            repo: "owner/repo",
            base: "main",
            pr: &queued.fact,
            policy: &queue_policy(),
            error: None,
        },
        &blocked,
    );
    assert!(
        next.action.contains("Still in flight: in the merge queue"),
        "{next:?}"
    );

    let mut armed = pr_with(10, &["shipyard:hold"], "CLEAN", &green_rollup());
    armed.fact.auto_merge_active = true;
    let (blocked, _) = row(&armed, None, GateRead::Unread);
    let detail = blocked.blocked_detail.expect("in-flight detail");
    assert!(detail.contains("the steward disarms"), "{detail}");

    let mut owner = pr_with(11, &["owner-decision"], "CLEAN", &green_rollup());
    owner.fact.auto_merge_active = true;
    let (blocked, _) = row(&owner, None, GateRead::Unread);
    assert_eq!(blocked.blocked_on, "owner_decision");
    assert!(
        blocked
            .blocked_detail
            .as_deref()
            .is_some_and(|detail| detail.contains("the steward disarms")),
        "{blocked:?}"
    );

    let idle = pr_with(12, &["shipyard:hold"], "CLEAN", &green_rollup());
    assert_eq!(row(&idle, None, GateRead::Unread).0.blocked_detail, None);
}

#[test]
fn shipyard_hold_labels_report_why_the_pr_is_held() {
    for held in ["shipyard:hold", "Shipyard:Hold", "shipyard:no-auto-merge"] {
        let pr = pr_with(9, &[held], "CLEAN", &green_rollup());
        let (blocked, hint) = row(&pr, Some("waiting_head_approval"), GateRead::Unread);
        assert_eq!(blocked.blocked_on, format!("excluded_label:{held}"));
        assert_eq!(hint, SinceHint::Labeled(held.to_owned()));
    }
}

#[test]
fn merge_state_draft_and_queue_are_named() {
    let dirty = pr_with(9, &[], "DIRTY", &green_rollup());
    let (blocked, hint) = row(&dirty, None, GateRead::Unread);
    assert_eq!(blocked.blocked_on, "merge_state:DIRTY");
    assert_eq!(hint, SinceHint::HeadPushed);

    let mut draft = pr_with(10, &[], "CLEAN", &green_rollup());
    draft.fact.draft = true;
    assert_eq!(token(&draft, None), "draft");

    let mut queued = pr_with(11, &[], "CLEAN", &green_rollup());
    queued.fact.queue_position = Some(2);
    let policy = queue_policy();
    let decision = classify_pr(&queued.fact, &policy, &BTreeMap::new());
    let (blocked, _) = classify(
        &RowFacts {
            pr: &queued.fact,
            decision: &decision,
            mutation: None,
            error: None,
            approval: GateRead::Unread,
            enqueued_at: Some("2026-10-31T16:00:00Z"),
            ejection: None,
        },
        &policy,
    );
    assert_eq!(blocked.blocked_on, "queued");
    assert_eq!(blocked.since.as_deref(), Some("2026-10-31T16:00:00Z"));
    assert_eq!(blocked.since_source, Some("merge_queue_enqueued"));
}

/// danielraffel/Shipyard#1082: a head whose required context never ran
/// under its current name (only the old `[local]` name ran) is reported as
/// `required_never_ran`, naming the context, not left out or called pending.
#[test]
fn shipyard_1082_a_required_check_that_never_ran_is_named() {
    let rollup = json!([{"__typename": "CheckRun", "name": "macos [local]",
        "status": "COMPLETED", "conclusion": "SUCCESS", "completedAt": CHECKS_GREEN_AT}]);
    let pr = pr_with(973, &[], "CLEAN", &rollup);
    let (blocked, hint) = row(&pr, None, GateRead::Unread);
    assert_eq!(blocked.blocked_on, "required_never_ran:macos");
    assert_eq!(hint, SinceHint::HeadPushed);
}

/// 2026-11-12: an agent read "required macOS job queued, all slots busy" as an
/// external blocker and stopped four times. A required check run that is only
/// queued is `capacity_queued`, with a next action that says it is not blocked.
#[test]
fn a_queued_required_job_is_capacity_queued_and_not_blocked() {
    let queued = pr_with(
        14,
        &[],
        "CLEAN",
        &json!([{"__typename": "CheckRun", "name": "macos", "status": "QUEUED",
                "startedAt": "2026-11-12T17:00:00Z"}]),
    );
    let (blocked, _) = row(&queued, None, GateRead::Unread);
    assert_eq!(blocked.blocked_on, "capacity_queued");
    assert_eq!(blocked.since.as_deref(), Some("2026-11-12T17:00:00Z"));
    // Control: the same required job once a runner has started it.
    let running = pr_with(
        15,
        &[],
        "CLEAN",
        &json!([{"__typename": "CheckRun", "name": "macos", "status": "IN_PROGRESS",
                "startedAt": "2026-11-12T17:00:00Z"}]),
    );
    assert_eq!(token(&running, None), "required_pending");
}

#[test]
fn a_run_cancelled_on_purpose_names_who_until_when_and_why() {
    let mut pr = pr_with(
        14,
        &[],
        "CLEAN",
        &json!([{"__typename": "CheckRun", "name": "macos", "status": "COMPLETED",
                "conclusion": "CANCELLED", "completedAt": "2026-12-25T04:12:00Z",
                "detailsUrl": "https://github.com/owner/repo/actions/runs/100"}]),
    );
    pr.fact
        .checks
        .extend(crate::app::merge_steward_cmd::parse_rest_status(&json!({
            "id": 1, "context": crate::deliberate_cancel::context(100), "state": "success",
            "creator": {"login": crate::deliberate_cancel::WRITER, "id": 9},
            "description": "active until=2026-12-25T10:00:00Z attempt=1 owner=lead: the release",
        })));
    let (blocked, _) = row(&pr, None, GateRead::Unread);
    assert_eq!(blocked.blocked_on, "deliberate_cancel");
    assert_eq!(blocked.since.as_deref(), Some("2026-12-25T04:12:00Z"));
    assert_eq!(
        blocked.blocked_detail.as_deref(),
        Some("run 100 cancelled on purpose by lead until 2026-12-25T10:00:00Z: the release")
    );
}

#[test]
fn pending_and_failed_required_checks_are_told_apart_and_dated() {
    let pending = pr_with(
        12,
        &[],
        "CLEAN",
        &json!([{"__typename": "CheckRun", "name": "macos", "status": "IN_PROGRESS",
                "startedAt": "2026-10-31T17:00:00Z"}]),
    );
    let (blocked, _) = row(&pending, None, GateRead::Unread);
    assert_eq!(blocked.blocked_on, "required_pending");
    assert_eq!(blocked.since.as_deref(), Some("2026-10-31T17:00:00Z"));
    assert_eq!(blocked.since_source, Some("check_started"));

    let failed = pr_with(
        13,
        &[],
        "CLEAN",
        &json!([{"__typename": "CheckRun", "name": "macos", "status": "COMPLETED",
                "conclusion": "FAILURE", "completedAt": "2026-10-31T18:00:00Z"}]),
    );
    let (blocked, _) = row(&failed, None, GateRead::Unread);
    assert_eq!(blocked.blocked_on, "required_failed:macos");
    assert_eq!(blocked.since.as_deref(), Some("2026-10-31T18:00:00Z"));
}

#[test]
fn admission_outcomes_are_named() {
    let pr = pr_with(14, &[], "CLEAN", &green_rollup());
    assert_eq!(
        token(&pr, Some("skipped_ejected_same_head:failed_checks")),
        "ejected_same_head:failed_checks"
    );
    assert_eq!(token(&pr, Some("enqueued")), "admitted");
    assert_eq!(
        token(&pr, Some(&format!("merged_exact_head:{HEAD}"))),
        "admitted"
    );
    assert_eq!(
        token(&pr, Some("waiting_full_test_tier")),
        "waiting_full_test_tier"
    );
    assert_eq!(
        token(&pr, Some("skipped_after_live_revalidation")),
        "revalidating"
    );
    let (ready, _) = row(&pr, None, GateRead::Admits);
    assert_eq!(ready.blocked_on, "ready");
    // A definitive GitHub refusal names itself, never `steward_error`.
    assert_eq!(token(&pr, Some("code_owner_review")), "code_owner_review");
    assert_eq!(
        token(&pr, Some("enqueue_refused:Base branch was modified")),
        "enqueue_refused:Base branch was modified"
    );
}

#[test]
fn the_summary_counts_tokens_and_lists_the_three_oldest_blocked() {
    let report = |number: u64, token: &str, since: Option<&str>| PrReport {
        number,
        head_sha: HEAD.to_owned(),
        decision: StewardDecision::ArmMergeQueue,
        mutation: None,
        error: None,
        blocked: Stall {
            blocked_on: token.to_owned(),
            since: since.map(str::to_owned),
            ..Stall::default()
        },
        required_checks: Vec::new(),
    };
    let reports = [
        report(1, "no_verdict", Some("2026-10-31T10:00:00Z")),
        report(2, "no_verdict", Some("2026-10-31T11:00:00Z")),
        report(3, "held", Some("2026-10-31T08:00:00Z")),
        report(4, "queued", Some("2026-10-30T00:00:00Z")),
        report(
            5,
            "approval_excluded:unattributed",
            Some("2026-10-31T09:00:00Z"),
        ),
        report(6, "merge_state:DIRTY", None),
    ];
    let now = DateTime::parse_from_rfc3339("2026-10-31T12:00:00Z")
        .expect("now")
        .with_timezone(&Utc);
    let summary = summarize(&reports, now);
    assert_eq!(summary.counts.get("no_verdict"), Some(&2));
    assert_eq!(summary.counts.get("queued"), Some(&1));
    assert_eq!(summary.counts.values().sum::<usize>(), reports.len());
    let oldest: Vec<(u64, &str, i64)> = summary
        .oldest
        .iter()
        .map(|entry| (entry.number, entry.blocked_on.as_str(), entry.age_minutes))
        .collect();
    assert_eq!(
        oldest,
        vec![
            (3, "held", 240),
            (5, "approval_excluded:unattributed", 180),
            (1, "no_verdict", 120),
        ],
        "queued is not blocked; an undated row is counted but not aged"
    );
}

#[test]
fn the_summary_lists_and_counts_every_pull_request_the_base_poison_hold_kept_back() {
    let report = |number: u64, token: &str, since: &str, mutation: Option<&str>| PrReport {
        number,
        head_sha: HEAD.to_owned(),
        decision: StewardDecision::ArmMergeQueue,
        mutation: mutation.map(str::to_owned),
        error: None,
        blocked: Stall {
            blocked_on: token.to_owned(),
            since: Some(since.to_owned()),
            ..Stall::default()
        },
        required_checks: Vec::new(),
    };
    // Three older blocked rows fill the three-row list; the held rows are
    // younger than all of them and used to be dropped.
    let reports = [
        report(1, "no_verdict", "2026-10-31T06:00:00Z", None),
        report(2, "no_verdict", "2026-10-31T07:00:00Z", None),
        report(3, "no_verdict", "2026-10-31T08:00:00Z", None),
        report(
            715,
            "admission_pending",
            "2026-10-31T10:42:00Z",
            Some("held_base_poisoned:provenance-verify"),
        ),
        report(
            716,
            "admission_pending",
            "2026-10-31T11:00:00Z",
            Some("would_hold_base_poisoned:provenance-verify"),
        ),
    ];
    let now = DateTime::parse_from_rfc3339("2026-10-31T12:00:00Z")
        .expect("now")
        .with_timezone(&Utc);
    let summary = summarize(&reports, now);
    assert_eq!(summary.held, 1, "a would-hold under dry-run is not held");
    let oldest: Vec<(u64, &str, i64)> = summary
        .oldest
        .iter()
        .map(|entry| (entry.number, entry.blocked_on.as_str(), entry.age_minutes))
        .collect();
    assert!(
        oldest.contains(&(715, "held_base_poisoned:provenance-verify", 78)),
        "{oldest:?}"
    );
    assert_eq!(summary.oldest.len(), 4, "three oldest plus the held row");
    // No held row: nothing changes.
    assert_eq!(summarize(&reports[..3], now).held, 0);
}

/// The apply pass's admission attempt reads the gate once; the report reuses
/// that read instead of asking GitHub again, and names the exclusion.
#[cfg(unix)]
#[test]
fn the_admission_gate_read_carries_its_diagnosis_into_the_report() {
    let temp = tempfile::tempdir().expect("temp");
    let comment = r#"{"id":6544869514,"login":"shipyard-local[bot]","type":"Bot","association":"CONTRIBUTOR","at":"2026-10-31T14:43:31Z","body":"reviewer: pulp-review\n<!-- session: Daniels-Mac-Studio-m3/unattributed agent: pulp-review -->\nverdict: APPROVE head:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#;
    let actions = fake_gh(
        &temp,
        &format!(
            r#"
# CONFIG_ERROR: this fixture serves its own policy file
case "$*" in
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"baseRefName":"main","timelineItems":{{"filteredCount":0,"pageInfo":{{"hasNextPage":false}},"nodes":[]}}}}}}}}}}'; exit 0 ;;
  *"contents/.shipyard/config.toml"*) printf '%s\n' '[auto_merge]' 'reviewer_signers = ["pulp-review"]' ;;
  *"pulls/42/reviews"*) ;;
  *"issues/42/comments"*) printf '%s\n' '{comment}' ;;
  *"commits/{HEAD}"*"--jq"*) printf '%s\n' '2026-10-31T14:00:00Z' ;;
  *"pulls/42"*"--jq"*) printf '%s\n' 'shipyard-local[bot]' ;;
  *"isInMergeQueue"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"number":42,"state":"OPEN","headRefOid":"{HEAD}","isInMergeQueue":false,"mergeQueueEntry":null,"autoMergeRequest":null,"timelineItems":{{"pageInfo":{{"hasPreviousPage":false}},"nodes":[]}}}}}}}}}}' ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#
        ),
    );
    let pr = ready_pr();
    let mut observation = observation_for(pr.clone(), true);
    observation.repo = "Generous-Corp/pulp".to_owned();
    let control = mutation_control(&temp, "studio", "studio");
    let ledger_path = temp.path().join("ledger.json");
    let context = mutation_apply_context(&actions, &observation, &ledger_path, &control);
    let ledger = StewardLedger::default();
    let (gate, _, _) = crate::head_approval::with_host_review_default(true, || {
        crate::app::merge_steward_cmd::pr_mutations::read_head_gate_with_queue_state(
            &context, &pr, &ledger,
        )
    })
    .expect("gate read");
    assert!(!gate.allows(), "{gate:?}");
    let blockers = context.approval_blockers.borrow();
    let record = blockers.get(&42).expect("the read was recorded");
    assert_eq!(record.head, HEAD);
    assert_eq!(record.ejection, None);
    let diagnosis = record.blocker.as_ref().expect("a refusal is diagnosed");
    let policy = queue_policy();
    let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
    let explain = gate.explain();
    let (blocked, _) = classify(
        &RowFacts {
            pr: &pr.fact,
            decision: &decision,
            mutation: Some("waiting_head_approval"),
            error: Some(explain.as_str()),
            approval: GateRead::Refused(diagnosis),
            enqueued_at: None,
            ejection: None,
        },
        &policy,
    );
    assert_eq!(blocked.blocked_on, "approval_excluded:unattributed");
    assert_eq!(blocked.since.as_deref(), Some("2026-10-31T14:43:31Z"));
}

/// One dry-run steward pass over `prs` with `actions` as GitHub.
#[cfg(unix)]
fn dry_run_pass(
    actions: &GitHubActions,
    temp: &tempfile::TempDir,
    prs: Vec<ObservedPr>,
) -> RepoReport {
    let mut observation = observation_for(prs[0].clone(), true);
    observation.prs = prs;
    let args = StewardCommandArgs {
        autonomy: crate::app::merge_steward_cmd::autonomy_pass::Control::default(),
        repos: vec!["owner/repo".to_owned()],
        base: "main".to_owned(),
        opt_out_label: "steward:skip".to_owned(),
        provenance_blocking_labels: default_provenance_blocking_labels(),
        managed_label: MANAGED_LABEL.to_owned(),
        handoff_context: HANDOFF_CONTEXT.to_owned(),
        max_transient_reruns: 1,
        recover_hosted_setup_eviction_priority: false,
        coalesce: false,
        preempt_capacity: false,
        max_preemptions_per_head: 1,
        arm_unqueued: false,
        approval_context: crate::merge_steward::DEFAULT_APPROVAL_CONTEXT.to_owned(),
        wake_owner: false,
        unapproved_dequeue: crate::app::merge_steward_cmd::DequeueMode::Report,
        solo_entry: crate::app::merge_steward_cmd::solo_entry::Settings::default(),
        infra_rerun: crate::app::merge_steward_cmd::InfraRerunMode::Off,
        pass_budget: None,
        pass_deadline: None,
        invariants: None,
        apply: false,
        ledger: None,
    };
    let mut ledger = StewardLedger::default();
    let (report, _, _) = apply_repo_plan(
        actions,
        &args,
        &observation,
        &temp.path().join("ledger.json"),
        &mut ledger,
        0,
        None,
        None,
    );
    report
}

/// No open pull request is left out of the pass, and each carries a token,
/// whatever its state. Dating reads that fail leave `since` null.
#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn every_open_pull_request_in_a_pass_carries_a_token() {
    let temp = tempfile::tempdir().expect("temp");
    let actions = fake_gh(
        &temp,
        r#"
case "$*" in
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{"data":{"repository":{"pullRequest":{"baseRefName":"main","timelineItems":{"filteredCount":0,"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}'; exit 0 ;;
  *"commits/"*) printf '%s' '{"commit":{"committer":{"date":"2026-10-31T01:00:00Z"}}}' ;;
  *"issues/5/events"*) printf 'owner-decision\t2026-10-31T05:00:00Z\n' ;;
  *) echo "unreadable" >&2; exit 2 ;;
esac
"#,
    );
    let never_ran = json!([{"__typename": "CheckRun", "name": "macos [local]",
        "status": "COMPLETED", "conclusion": "SUCCESS", "completedAt": CHECKS_GREEN_AT}]);
    let mut draft = pr_with(4, &[], "CLEAN", &green_rollup());
    draft.fact.draft = true;
    let mut unmanaged = pr_with(6, &[], "CLEAN", &green_rollup());
    unmanaged.fact.author = Some("someone".to_owned());
    let mut opened_late = pr_with(1, &[], "CLEAN", &never_ran);
    opened_late.fact.created_at = Some("2026-10-31T02:30:00Z".to_owned());
    let prs = vec![
        opened_late,
        pr_with(2, &[], "DIRTY", &green_rollup()),
        pr_with(3, &[], "CLEAN", &green_rollup()),
        draft,
        pr_with(5, &["owner-decision"], "CLEAN", &green_rollup()),
        unmanaged,
    ];
    let report = dry_run_pass(&actions, &temp, prs);
    let tokens: Vec<(u64, &str, Option<&str>)> = report
        .prs
        .iter()
        .map(|pr| {
            (
                pr.number,
                pr.blocked.blocked_on.as_str(),
                pr.blocked.since.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        tokens,
        vec![
            (1, "required_never_ran:macos", Some("2026-10-31T02:30:00Z")),
            (2, "merge_state:DIRTY", Some("2026-10-31T01:00:00Z")),
            (3, "approval_unread", Some(CHECKS_GREEN_AT)),
            (4, "draft", Some("2026-10-31T01:00:00Z")),
            (5, "owner_decision", Some("2026-10-31T05:00:00Z")),
            (6, "unmanaged", Some("2026-10-31T01:00:00Z")),
        ]
    );
    assert_eq!(
        report.blocked_summary.counts.values().sum::<usize>(),
        report.prs.len()
    );
    let rendered = serde_json::to_value(&report).expect("json");
    let first = &rendered["prs"][0];
    assert_eq!(first["blocked_on"], json!("required_never_ran:macos"));
    assert_eq!(first["since"], json!("2026-10-31T02:30:00Z"));
    assert_eq!(first["since_source"], json!("pr_opened"));
    assert!(rendered["blocked_summary"]["oldest"].is_array());
    // Each row names what the steward selected for every required rule, so a
    // rollout can see it pick the verdict App's status before a bind.
    let macos = first["required_checks"]
        .as_array()
        .and_then(|rules| rules.iter().find(|rule| rule["context"] == json!("macos")))
        .unwrap_or_else(|| panic!("a required_checks row for macos: {first:#}"));
    assert_eq!(macos["selected_source"], Value::Null, "{macos:#}");
}

/// The real `RemovedFromMergeQueueEvent` timeline of PR 8811: the queue
/// removed head `e147f2d0` for `failed_checks` and no new head followed.
const HEAD_8811: &str = "e147f2d09972babcc9977e82a46470e17f9de538";

fn queue_8811() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/github/pr_real_8811_same_head_ejected.json");
    serde_json::from_str(&fs::read_to_string(path).expect("fixture")).expect("json")
}

/// Generous-Corp/pulp#11308 read `ready` in a dry run while the apply tick
/// skipped it as `skipped_ejected_same_head:failed_checks`. Both now read the
/// ejection from the same queue-state answer, dated by the removal.
#[test]
fn an_ejected_head_reads_the_same_in_a_dry_run_and_an_apply_pass() {
    let mut pr = pr_with(11308, &[], "CLEAN", &green_rollup());
    pr.fact.head_sha = HEAD_8811.to_owned();
    let record = blocked_on::GateRecord::new(8811, HEAD_8811, None, &queue_8811(), false);
    let ejection = record.ejection.as_ref().expect("same-head ejection");
    assert_eq!(ejection.reason, "failed_checks");
    let policy = queue_policy();
    let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
    let facts = |mutation: Option<&'static str>| RowFacts {
        pr: &pr.fact,
        decision: &decision,
        mutation,
        error: None,
        approval: GateRead::Admits,
        enqueued_at: None,
        ejection: Some(ejection),
    };
    let (dry_run, _) = classify(&facts(None), &policy);
    let (apply, _) = classify(
        &facts(Some("skipped_ejected_same_head:failed_checks")),
        &policy,
    );
    assert_eq!(dry_run, apply);
    assert_eq!(dry_run.blocked_on, "ejected_same_head:failed_checks");
    assert_eq!(dry_run.since.as_deref(), Some("2026-09-25T04:12:51Z"));
    assert_eq!(dry_run.since_source, Some("queue_removed"));
    // An unapproved ejected head: the apply path stops at the approval, but
    // the queue's refusal still names it, so both modes agree.
    let unapproved = ApprovalBlocker::NoVerdict;
    let (refused, _) = classify(
        &RowFacts {
            mutation: Some("waiting_head_approval"),
            approval: GateRead::Refused(&unapproved),
            ..facts(None)
        },
        &policy,
    );
    assert_eq!(refused.blocked_on, "ejected_same_head:failed_checks");
    // Control: the same queue answer for a different head is no ejection.
    let other = blocked_on::GateRecord::new(8811, HEAD, None, &queue_8811(), false);
    assert_eq!(other.ejection, None);
}

/// The retry classifier's reason rides on the ejection token, so a repair
/// lane reads the failing job and whether the retry is spent; a head it
/// clears for its one retry is an ordinary admission candidate instead.
#[test]
fn an_ejection_carries_the_retry_verdict_as_its_detail() {
    let mut pr = pr_with(11308, &[], "CLEAN", &green_rollup());
    pr.fact.head_sha = HEAD_8811.to_owned();
    let record = blocked_on::GateRecord::new(8811, HEAD_8811, None, &queue_8811(), false);
    let mut ejection = record.ejection.clone().expect("same-head ejection");
    let policy = queue_policy();
    let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
    let classify_with = |ejection: &blocked_on::SameHeadEjection| {
        classify(
            &RowFacts {
                pr: &pr.fact,
                decision: &decision,
                mutation: None,
                error: None,
                approval: GateRead::Admits,
                enqueued_at: None,
                ejection: Some(ejection),
            },
            &policy,
        )
        .0
    };
    ejection.retry = Some(blocked_on::SameHeadRetry {
        allowed: false,
        detail: "required check `macos` concluded `failure`; the one not-head-caused retry \
                 this head is allowed has been spent"
            .to_owned(),
    });
    let spent = classify_with(&ejection);
    assert_eq!(spent.blocked_on, "ejected_same_head:failed_checks");
    assert!(
        spent
            .blocked_detail
            .as_deref()
            .is_some_and(|detail| detail.contains("`macos`") && detail.contains("spent")),
        "{spent:?}"
    );
    ejection.retry = Some(blocked_on::SameHeadRetry {
        allowed: true,
        detail: "passed on head".to_owned(),
    });
    assert_eq!(classify_with(&ejection).blocked_on, "ready");
    // Control: no verdict keeps the bare ejection token.
    ejection.retry = None;
    let bare = classify_with(&ejection);
    assert_eq!(bare.blocked_on, "ejected_same_head:failed_checks");
    assert_eq!(bare.blocked_detail, None);
}

fn app_bound_policy(contexts: &[&str]) -> StewardPolicy {
    let mut policy = queue_policy();
    policy.required_checks = contexts
        .iter()
        .map(|context| RequiredCheck {
            context: (*context).to_owned(),
            app_id: Some(15368),
        })
        .collect();
    policy
}

fn app_check(name: &str, status: &str, conclusion: Option<&str>, at: &str) -> Value {
    json!({"__typename": "CheckRun", "name": name, "status": status, "conclusion": conclusion,
           "startedAt": at, "completedAt": if status == "COMPLETED" { Some(at) } else { None },
           "checkSuite": {"app": {"databaseId": 15368}}})
}

fn review_status(description: Option<&str>) -> StewardCheck {
    StewardCheck {
        name: "review-verdict".to_owned(),
        source: StewardCheckSource::StatusContext,
        app_id: Some(15368),
        status: "COMPLETED".to_owned(),
        conclusion: Some("FAILURE".to_owned()),
        run_id: None,
        observed_at: Some("2026-11-11T11:25:01Z".to_owned()),
        check_id: Some(7),
        description: description.map(str::to_owned),
    }
}

/// Generous-Corp/vellum#126: `sterile-consumer` `needs:` `gpu-macos-arm64`,
/// which is still running, so the context has not appeared yet. That is
/// pending; only an absent context with nothing in flight never ran.
#[test]
fn an_absent_context_behind_a_running_job_is_pending_not_never_ran() {
    let policy = app_bound_policy(&["gpu-macos-arm64", "sterile-consumer"]);
    let running = pr_with(
        126,
        &[],
        "CLEAN",
        &json!([app_check(
            "gpu-macos-arm64",
            "IN_PROGRESS",
            None,
            "2026-10-31T19:05:00Z"
        )]),
    );
    let classify_row = |pr: &ObservedPr| {
        let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
        classify(
            &RowFacts {
                pr: &pr.fact,
                decision: &decision,
                mutation: None,
                error: None,
                approval: GateRead::Unread,
                enqueued_at: None,
                ejection: None,
            },
            &policy,
        )
        .0
    };
    let stall = classify_row(&running);
    assert_eq!(stall.blocked_on, "required_pending");
    assert_eq!(stall.since.as_deref(), Some("2026-10-31T19:05:00Z"));
    // Control: the producer finished and the context still never appeared.
    let finished = pr_with(
        126,
        &[],
        "CLEAN",
        &json!([app_check(
            "gpu-macos-arm64",
            "COMPLETED",
            Some("SUCCESS"),
            "2026-10-31T19:30:00Z"
        )]),
    );
    assert_eq!(
        classify_row(&finished).blocked_on,
        "required_never_ran:sterile-consumer"
    );
}

/// A review-verdict job that is still running is pending, not failed: with
/// no gate read the check token (`required_pending`) must stand instead of a
/// synthesized `required_failed:review-verdict`.
#[test]
fn a_running_review_verdict_stays_pending_without_a_gate_read() {
    let policy = app_bound_policy(&["macos", "review-verdict"]);
    let pr = pr_with(
        1092,
        &[],
        "CLEAN",
        &json!([
            app_check(
                "macos",
                "COMPLETED",
                Some("SUCCESS"),
                "2026-10-31T18:00:00Z"
            ),
            app_check(
                "review-verdict",
                "IN_PROGRESS",
                None,
                "2026-10-31T18:40:16Z"
            ),
        ]),
    );
    let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
    assert!(matches!(decision, StewardDecision::WaitingRequired { .. }));
    let facts = RowFacts {
        pr: &pr.fact,
        decision: &decision,
        mutation: None,
        error: None,
        approval: GateRead::Unread,
        enqueued_at: None,
        ejection: None,
    };
    let (stall, _) = classify(&facts, &policy);
    assert_eq!(stall.blocked_on, "required_pending");
}

/// The approval job fails its check run while a head only awaits a verdict,
/// after posting a `pending` status. That is waiting on the reviewer: not
/// `required_failed`, no needs-agent recovery, and the author has nothing to do.
#[test]
fn a_pending_review_verdict_under_a_failed_check_run_waits_on_the_reviewer() {
    let policy = app_bound_policy(&["macos", "review-verdict"]);
    let mut pr = pr_with(
        1100,
        &[],
        "CLEAN",
        &json!([
            app_check(
                "macos",
                "COMPLETED",
                Some("SUCCESS"),
                "2026-11-03T09:00:00Z"
            ),
            app_check(
                "review-verdict",
                "COMPLETED",
                Some("FAILURE"),
                "2026-11-03T10:00:05Z"
            ),
        ]),
    );
    pr.fact.checks.push(crate::merge_steward::StewardCheck {
        name: "review-verdict".to_owned(),
        source: crate::merge_steward::StewardCheckSource::StatusContext,
        app_id: Some(15368),
        status: "IN_PROGRESS".to_owned(),
        conclusion: None,
        run_id: None,
        observed_at: Some("2026-11-03T10:00:00Z".to_owned()),
        check_id: Some(5),
        description: None,
    });
    let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
    assert!(
        matches!(decision, StewardDecision::WaitingRequired { .. }),
        "{decision:?}"
    );
    let facts = RowFacts {
        pr: &pr.fact,
        decision: &decision,
        mutation: None,
        error: None,
        approval: GateRead::Unread,
        enqueued_at: None,
        ejection: None,
    };
    let (stall, _) = classify(&facts, &policy);
    assert_eq!(stall.blocked_on, "required_pending");
    let next = crate::app::merge_steward_cmd::next_action::for_row(
        &crate::app::merge_steward_cmd::next_action::RowContext {
            repo: "o/r",
            base: "main",
            pr: &pr.fact,
            policy: &policy,
            error: None,
        },
        &stall,
    );
    assert!(!next.actionable(), "{next:?}");
    assert!(
        next.action.contains("nothing for the author to do"),
        "{next:?}"
    );
    // Control: the same failed check run with a `failure` status is a real
    // failure, named as the approval failing.
    let pr_failed = {
        let mut failed = pr.clone();
        failed.fact.checks.last_mut().expect("status").status = "COMPLETED".to_owned();
        failed.fact.checks.last_mut().expect("status").conclusion = Some("FAILURE".to_owned());
        failed
    };
    let failed = classify_pr(&pr_failed.fact, &policy, &BTreeMap::new());
    assert!(
        matches!(failed, StewardDecision::RequiredFailed { .. }),
        "{failed:?}"
    );
}

/// A failed ordinary check stays actionable when the approval status is
/// pending: the failure is named and recovery still sees `RequiredFailed`.
#[test]
fn a_failed_macos_check_is_not_hidden_by_a_pending_review_verdict() {
    let policy = app_bound_policy(&["macos", "review-verdict"]);
    let mut pr = pr_with(
        1101,
        &[],
        "CLEAN",
        &json!([
            app_check(
                "macos",
                "COMPLETED",
                Some("FAILURE"),
                "2026-11-03T09:00:00Z"
            ),
            app_check(
                "review-verdict",
                "COMPLETED",
                Some("FAILURE"),
                "2026-11-03T10:00:05Z"
            ),
        ]),
    );
    pr.fact.checks.push(crate::merge_steward::StewardCheck {
        name: "review-verdict".to_owned(),
        source: crate::merge_steward::StewardCheckSource::StatusContext,
        app_id: Some(15368),
        status: "IN_PROGRESS".to_owned(),
        conclusion: None,
        run_id: None,
        observed_at: Some("2026-11-03T10:00:00Z".to_owned()),
        check_id: Some(5),
        description: None,
    });
    let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
    let StewardDecision::RequiredFailed { contexts } = &decision else {
        panic!("expected RequiredFailed, got {decision:?}");
    };
    assert!(
        contexts.iter().all(|c| c.starts_with("macos")),
        "{contexts:?}"
    );
    let facts = RowFacts {
        pr: &pr.fact,
        decision: &decision,
        mutation: None,
        error: None,
        approval: GateRead::Unread,
        enqueued_at: None,
        ejection: None,
    };
    let (stall, _) = classify(&facts, &policy);
    assert!(
        stall.blocked_on.starts_with("required_failed:macos"),
        "{}",
        stall.blocked_on
    );
}

/// danielraffel/Shipyard#969 read `required_failed:review-verdict` while
/// the real cause was its APPROVE's signer, which the base does not count.
/// When the approval context is the only red required context, the approval
/// diagnosis is the token; without a gate read the check token stays and
/// says why.
#[test]
fn a_red_review_verdict_names_the_approval_not_the_check() {
    let policy = app_bound_policy(&["macos", "review-verdict"]);
    let pr = pr_with(
        969,
        &[],
        "CLEAN",
        &json!([
            app_check(
                "macos",
                "COMPLETED",
                Some("SUCCESS"),
                "2026-10-31T18:00:00Z"
            ),
            app_check(
                "review-verdict",
                "COMPLETED",
                Some("FAILURE"),
                "2026-10-31T18:40:16Z"
            ),
        ]),
    );
    let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
    assert!(matches!(decision, StewardDecision::RequiredFailed { .. }));
    let uncounted = ApprovalBlocker::Excluded {
        reason: "uncounted_signer",
        detail: "its signer pulp-review2 is not one of infra-review2".to_owned(),
        id: Some(6_550_000_000),
        at: Some("2026-10-31T18:30:00Z".to_owned()),
    };
    let facts = |approval| RowFacts {
        pr: &pr.fact,
        decision: &decision,
        mutation: None,
        error: None,
        approval,
        enqueued_at: None,
        ejection: None,
    };
    let (named, _) = classify(&facts(GateRead::Refused(&uncounted)), &policy);
    assert_eq!(named.blocked_on, "approval_excluded:uncounted_signer");
    assert_eq!(named.since.as_deref(), Some("2026-10-31T18:30:00Z"));
    let (unread, _) = classify(&facts(GateRead::Unread), &policy);
    assert_eq!(unread.blocked_on, "approval_unread:review-verdict");
    assert!(unread.blocked_detail.is_some());
    // Control: another red context besides the approval keeps the check token.
    let both = pr_with(
        969,
        &[],
        "CLEAN",
        &json!([
            app_check(
                "macos",
                "COMPLETED",
                Some("FAILURE"),
                "2026-10-31T18:00:00Z"
            ),
            app_check(
                "review-verdict",
                "COMPLETED",
                Some("FAILURE"),
                "2026-10-31T18:40:16Z"
            ),
        ]),
    );
    let decision = classify_pr(&both.fact, &policy, &BTreeMap::new());
    let (red, _) = classify(
        &RowFacts {
            pr: &both.fact,
            decision: &decision,
            ..facts(GateRead::Refused(&uncounted))
        },
        &policy,
    );
    assert_eq!(red.blocked_on, "required_failed:macos,review-verdict");
}

#[test]
fn a_hold_status_routes_to_the_repair_lane() {
    let policy = app_bound_policy(&["macos", "review-verdict"]);
    let mut pr = pr_with(
        12035,
        &[],
        "CLEAN",
        &json!([app_check(
            "macos",
            "COMPLETED",
            Some("SUCCESS"),
            "2026-11-11T11:20:00Z"
        )]),
    );
    pr.fact.checks.push(review_status(Some(
        "a HOLD naming head aaaaaaaaaaaa makes it un-approvable (held by pulp-review at comment \
         6788738268, posted 2026-11-11T06:40:00Z)",
    )));
    let decision = StewardDecision::RequiredFailed {
        contexts: vec!["review-verdict (app_id=15368)".to_owned()],
    };
    let (blocked, _) = classify(
        &RowFacts {
            pr: &pr.fact,
            decision: &decision,
            mutation: None,
            error: None,
            approval: GateRead::Unread,
            enqueued_at: None,
            ejection: None,
        },
        &policy,
    );
    assert_eq!(blocked.blocked_on, "held:review-verdict");
    assert!(
        blocked
            .blocked_detail
            .as_deref()
            .is_some_and(|detail| detail.contains("makes it un-approvable"))
    );
    let held_by = blocked
        .held_by
        .as_ref()
        .expect("holder parsed from the status");
    assert_eq!(held_by.holder, "pulp-review");
    assert_eq!(held_by.record, "comment");
    assert_eq!(held_by.id, Some(6_788_738_268));
    let next = crate::app::merge_steward_cmd::next_action::for_row(
        &crate::app::merge_steward_cmd::next_action::RowContext {
            repo: "owner/repo",
            base: "main",
            pr: &pr.fact,
            policy: &policy,
            error: None,
        },
        &blocked,
    );
    assert_eq!(
        next.actor,
        crate::app::merge_steward_cmd::next_action::Actor::Repair
    );
    assert!(next.actionable());
    assert!(next.action.contains("HOLD by pulp-review"), "{next:?}");
    assert!(next.action.contains("issuecomment-6788738268"), "{next:?}");
    assert!(next.action.contains("fix what it names"), "{next:?}");
    assert!(next.action.contains("push once"), "{next:?}");
}

#[cfg(unix)]
#[test]
fn unread_gate_dates_status_hold_from_posting_time() {
    use crate::app::merge_steward_cmd::dwell_pass::hold_age_minutes;

    let temp = tempfile::tempdir().unwrap();
    let actions = fake_gh(&temp, "# CONFIG_ERROR\nexit 1");
    let policy = app_bound_policy(&["macos", "review-verdict"]);
    let now = "2026-11-11T11:30:00Z".parse().unwrap();
    for (posted, source, time, age) in [
        (
            ", posted 2026-11-11T06:40:00Z); push a new head t…",
            "hold_posted",
            "2026-11-11T06:40:00Z",
            Some(290),
        ),
        (")", "check_completed", "2026-11-11T11:25:01Z", None),
        (
            ", posted 2026-11-11T06:…",
            "check_completed",
            "2026-11-11T11:25:01Z",
            None,
        ),
    ] {
        let mut pr = pr_with(
            969,
            &[],
            "CLEAN",
            &json!([app_check(
                "macos",
                "COMPLETED",
                Some("SUCCESS"),
                "2026-11-11T11:20:00Z"
            ),]),
        );
        pr.fact.checks.push(review_status(Some(&format!(
            "a HOLD naming head aaaaaaaaaaaa makes it un-approvable (held by infra-review2 at comment 7{posted}"
        ))));
        let mut reports = [PrReport {
            number: 969,
            head_sha: HEAD.to_owned(),
            decision: classify_pr(&pr.fact, &policy, &BTreeMap::new()),
            mutation: None,
            error: None,
            blocked: Stall::default(),
            required_checks: Vec::new(),
        }];
        blocked_on::annotate(
            &actions,
            &observation_for(pr, true),
            &policy,
            &StewardLedger::default(),
            &BTreeMap::new(),
            false,
            &mut reports,
        );
        let blocked = &reports[0].blocked;
        assert_eq!(blocked.blocked_on, "held:review-verdict");
        assert_eq!(blocked.since_source, Some(source));
        assert_eq!(blocked.since.as_deref(), Some(time));
        assert_eq!(hold_age_minutes(blocked, now), age);
        assert!(blocked.hold_activity.is_none());
    }
}

#[test]
fn awaiting_verdict_statuses_route_to_the_reviewer() {
    let policy = app_bound_policy(&["macos", "review-verdict"]);
    for description in [
        "awaiting reviewer verdict for head aaaaaaaaaaaa",
        "no reviewer verdict names head aaaaaaaaaaaa; it needs a verdict",
    ] {
        let mut pr = pr_with(
            12036,
            &[],
            "CLEAN",
            &json!([app_check(
                "macos",
                "COMPLETED",
                Some("SUCCESS"),
                "2026-11-11T11:20:00Z"
            )]),
        );
        pr.fact.checks.push(review_status(Some(description)));
        let decision = StewardDecision::RequiredFailed {
            contexts: vec!["review-verdict (app_id=15368)".to_owned()],
        };
        let (blocked, _) = classify(
            &RowFacts {
                pr: &pr.fact,
                decision: &decision,
                mutation: None,
                error: None,
                approval: GateRead::Unread,
                enqueued_at: None,
                ejection: None,
            },
            &policy,
        );
        assert_eq!(blocked.blocked_on, "no_verdict", "{description}");
        let next = crate::app::merge_steward_cmd::next_action::for_row(
            &crate::app::merge_steward_cmd::next_action::RowContext {
                repo: "owner/repo",
                base: "main",
                pr: &pr.fact,
                policy: &policy,
                error: None,
            },
            &blocked,
        );
        assert_eq!(
            next.actor,
            crate::app::merge_steward_cmd::next_action::Actor::Reviewer
        );
        assert!(!next.actionable());
    }
}

#[test]
fn legacy_awaiting_verdict_status_must_name_the_current_head() {
    let policy = app_bound_policy(&["macos", "review-verdict"]);
    for (description, expected) in [
        (
            "awaiting reviewer verdict for head bbbbbbbbbbbb",
            "approval_unread:review-verdict",
        ),
        (
            "awaiting reviewer verdict for head bbbbbbbbbbbb; current head aaaaaaa",
            "approval_unread:review-verdict",
        ),
        (
            "awaiting reviewer verdict for head aaaaaaaaaaaa",
            "no_verdict",
        ),
    ] {
        let mut pr = pr_with(
            12038,
            &[],
            "CLEAN",
            &json!([app_check(
                "macos",
                "COMPLETED",
                Some("SUCCESS"),
                "2026-11-11T11:20:00Z"
            )]),
        );
        pr.fact.checks.push(review_status(Some(description)));
        let decision = StewardDecision::RequiredFailed {
            contexts: vec!["review-verdict (app_id=15368)".to_owned()],
        };
        let (blocked, _) = classify(
            &RowFacts {
                pr: &pr.fact,
                decision: &decision,
                mutation: None,
                error: None,
                approval: GateRead::Unread,
                enqueued_at: None,
                ejection: None,
            },
            &policy,
        );
        assert_eq!(blocked.blocked_on, expected, "{description}");
    }
}

#[test]
fn an_unreadable_review_verdict_description_keeps_the_failed_fallback() {
    let policy = app_bound_policy(&["macos", "review-verdict"]);
    let mut pr = pr_with(
        12037,
        &[],
        "CLEAN",
        &json!([app_check(
            "macos",
            "COMPLETED",
            Some("SUCCESS"),
            "2026-11-11T11:20:00Z"
        )]),
    );
    let base_checks = pr.fact.checks.clone();
    for description in [
        None,
        Some("Needs agent: review-verdict (app_id=15368)"),
        // A HOLD that names another head says nothing about this one.
        Some(
            "a HOLD naming head bbbbbbbbbbbb makes it un-approvable (held by pulp-review at \
             comment 1, posted 2026-11-11T06:40:00Z)",
        ),
        Some("no reviewer verdict names head bbbbbbbbbbbb; it needs a verdict"),
    ] {
        pr.fact.checks.clone_from(&base_checks);
        pr.fact.checks.push(review_status(description));
        let decision = StewardDecision::RequiredFailed {
            contexts: vec!["review-verdict (app_id=15368)".to_owned()],
        };
        let (blocked, _) = classify(
            &RowFacts {
                pr: &pr.fact,
                decision: &decision,
                mutation: None,
                error: None,
                approval: GateRead::Unread,
                enqueued_at: None,
                ejection: None,
            },
            &policy,
        );
        assert_eq!(
            blocked.blocked_on, "approval_unread:review-verdict",
            "{description:?}"
        );
        assert!(blocked.held_by.is_none(), "{description:?}");
    }
}

/// A gate read outranks the status description: the gate saw the record.
#[test]
fn a_gate_read_outranks_the_status_description() {
    let policy = app_bound_policy(&["macos", "review-verdict"]);
    let mut pr = pr_with(
        12038,
        &[],
        "CLEAN",
        &json!([app_check(
            "macos",
            "COMPLETED",
            Some("SUCCESS"),
            "2026-11-11T11:20:00Z"
        )]),
    );
    pr.fact.checks.push(review_status(Some(
        "a HOLD naming head aaaaaaaaaaaa makes it un-approvable (held by pulp-review at comment \
         1, posted 2026-11-11T06:40:00Z)",
    )));
    let decision = StewardDecision::RequiredFailed {
        contexts: vec!["review-verdict (app_id=15368)".to_owned()],
    };
    let stale = ApprovalBlocker::StaleHead {
        approved_head: "bbbbbbbbbbbb".to_owned(),
        at: None,
    };
    let (blocked, _) = classify(
        &RowFacts {
            pr: &pr.fact,
            decision: &decision,
            mutation: None,
            error: None,
            approval: GateRead::Refused(&stale),
            enqueued_at: None,
            ejection: None,
        },
        &policy,
    );
    assert_eq!(blocked.blocked_on, "approval_excluded:stale_head");
}

/// The dry run reads the gate for a review-verdict-red head and names the
/// uncounted signer from a real APPROVE body.
#[cfg(unix)]
#[test]
fn a_dry_run_names_an_uncounted_signer_on_a_review_verdict_red_head() {
    let temp = tempfile::tempdir().expect("temp");
    let comment = r#"{"id":6550000000,"login":"shipyard-local[bot]","type":"Bot","association":"CONTRIBUTOR","at":"2026-10-31T18:30:00Z","body":"reviewer: pulp-review2\n<!-- session: Daniels-Mac-Studio-m3/08fb81d8 agent: pulp-review2 -->\nverdict: APPROVE head:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#;
    let actions = fake_gh(
        &temp,
        &format!(
            r#"
# CONFIG_ERROR: this fixture serves its own policy file
case "$*" in
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"baseRefName":"main","timelineItems":{{"filteredCount":0,"pageInfo":{{"hasNextPage":false}},"nodes":[]}}}}}}}}}}'; exit 0 ;;
  *"contents/.shipyard/config.toml"*) printf '%s\n' '[auto_merge]' 'reviewer_signers = ["pulp-review"]' ;;
  *"pulls/969/reviews"*) ;;
  *"issues/969/comments"*) printf '%s\n' '{comment}' ;;
  *"commits/{HEAD}"*"--jq"*) printf '%s\n' '2026-10-31T17:00:00Z' ;;
  *"isInMergeQueue"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"number":969,"state":"OPEN","headRefOid":"{HEAD}","isInMergeQueue":false,"mergeQueueEntry":null,"autoMergeRequest":null,"timelineItems":{{"pageInfo":{{"hasPreviousPage":false}},"nodes":[]}}}}}}}}}}' ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#
        ),
    );
    let policy = app_bound_policy(&["macos", "review-verdict"]);
    let pr = pr_with(
        969,
        &[],
        "CLEAN",
        &json!([
            app_check(
                "macos",
                "COMPLETED",
                Some("SUCCESS"),
                "2026-10-31T18:00:00Z"
            ),
            app_check(
                "review-verdict",
                "COMPLETED",
                Some("FAILURE"),
                "2026-10-31T18:40:16Z"
            ),
        ]),
    );
    let mut observation = observation_for(pr.clone(), true);
    observation.repo = "Generous-Corp/pulp".to_owned();
    observation
        .required_checks
        .clone_from(&policy.required_checks);
    let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
    let mut reports = vec![PrReport {
        number: 969,
        head_sha: HEAD.to_owned(),
        decision,
        mutation: None,
        error: None,
        blocked: Stall::default(),
        required_checks: Vec::new(),
    }];
    crate::head_approval::with_host_review_default(true, || {
        blocked_on::annotate(
            &actions,
            &observation,
            &policy,
            &StewardLedger::default(),
            &BTreeMap::new(),
            true,
            &mut reports,
        );
    });
    assert_eq!(
        reports[0].blocked.blocked_on,
        "approval_excluded:uncounted_signer"
    );
    assert_eq!(
        reports[0].blocked.since.as_deref(),
        Some("2026-10-31T18:30:00Z")
    );
}

/// A label that outranks a held head keeps the HOLD visible.
#[test]
fn a_label_outranking_a_hold_keeps_held_by() {
    let pr = pr_with(15, &["owner-decision"], "CLEAN", &green_rollup());
    let hold = ApprovalBlocker::Held {
        holder: "infra-review2".to_owned(),
        record: "comment",
        id: Some(1),
        at: Some("2026-10-31T15:00:00Z".to_owned()),
    };
    let (stall, _) = row(&pr, Some("waiting_head_approval"), GateRead::Refused(&hold));
    assert_eq!(stall.blocked_on, "owner_decision");
    assert_eq!(
        stall.held_by.map(|held| held.holder),
        Some("infra-review2".to_owned())
    );
}

/// A report's gate read never writes the carry log: a head whose approval
/// carries across a rebase is judged carried, and `carries.jsonl` stays
/// byte-identical. Control: the admission evaluation of the same head does
/// log the carry, so the fixture reaches the carry path.
#[test]
fn a_reports_gate_read_writes_no_carry_log() {
    use crate::head_approval::tests::{History, by_default};
    let history = History::new(false);
    let head = history.rebase(|history| history.write("more.txt", b"more base\n"), |_| {});
    let guards = tempfile::tempdir().expect("guards");
    let log = guards.path().join("carries.jsonl");
    fs::write(&log, "{\"kind\":\"rebase\",\"earlier\":true}\n").expect("seed");
    let before = fs::read(&log).expect("log");
    let run_gh = |args: &[String]| history.gh(args);
    let mut pr = ready_pr();
    pr.fact.head_sha.clone_from(&head);
    pr.fact.number = 7;
    let mut observation = observation_for(pr.clone(), true);
    observation.repo = "danielraffel/tartci".to_owned();
    let mut policy = by_default("danielraffel/tartci");
    policy.rebase_carry = true;
    let queue = json!({"data": {"repository": {"pullRequest": {
        "number": 7, "state": "OPEN", "headRefOid": head, "isInMergeQueue": false,
        "mergeQueueEntry": null, "autoMergeRequest": null,
        "timelineItems": {"pageInfo": {"hasPreviousPage": false}, "nodes": []}}}}});
    let ledger = StewardLedger::default();
    let (gate, blocker, _) = crate::head_approval::with_guards_dir(guards.path(), || {
        history.mirrored(|| {
            crate::head_approval::with_host_review_default(true, || {
                crate::app::merge_steward_cmd::pr_mutations::report_gate_with(
                    &run_gh,
                    &observation,
                    &pr,
                    &policy,
                    &queue,
                    &ledger,
                )
            })
        })
    })
    .expect("gate");
    assert!(gate.allows(), "{gate:?}");
    assert_eq!(blocker, None);
    assert_eq!(
        fs::read(&log).expect("log"),
        before,
        "a report wrote a carry"
    );
    crate::head_approval::with_guards_dir(guards.path(), || {
        history.mirrored(|| {
            crate::head_approval::with_host_review_default(true, || {
                crate::app::merge_steward_cmd::pr_mutations::evaluate_head_gate_with(
                    &run_gh,
                    &observation,
                    &pr,
                    &head,
                    &policy,
                    &queue,
                    &ledger,
                )
            })
        })
    })
    .expect("gate");
    assert_ne!(
        fs::read(&log).expect("log"),
        before,
        "control: admission logs the carry"
    );
}

/// An admitted PR reads `admitted` even when it carries a skip label.
#[test]
fn an_admission_outranks_every_label() {
    let pr = pr_with(16, &["owner-decision"], "CLEAN", &green_rollup());
    assert_eq!(token(&pr, Some("enqueued")), "admitted");
}

#[test]
fn generated_path_wait_names_the_path_without_promising_admission() {
    use crate::app::merge_steward_cmd::next_action::{Actor, RowContext, for_row};

    let pr = pr_with(11721, &[], "CLEAN", &green_rollup());
    let (stall, _) = row(
        &pr,
        Some("generated_path_batch:#11720@test/ctest_script_inputs.json"),
        GateRead::Admits,
    );
    assert_eq!(stall.blocked_on, "generated_path_batch:#11720");
    let next = for_row(
        &RowContext {
            repo: "owner/repo",
            base: "main",
            pr: &pr.fact,
            policy: &queue_policy(),
            error: None,
        },
        &stall,
    );
    assert_eq!(next.actor, Actor::Steward);
    assert!(!next.actionable());
    assert!(next.action.contains("#11720"));
    assert!(next.action.contains("test/ctest_script_inputs.json"));
    assert!(next.action.contains("rechecks admission"));
    assert!(!next.action.contains("admitted on the first"), "{next:?}");
}

#[test]
fn a_head_carrying_held_commits_names_the_held_pull_request_and_the_commits() {
    let pr = pr_with(11369, &[], "CLEAN", &green_rollup());
    let policy = queue_policy();
    let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
    let detail = "carries 2 commit(s) of #11361 not on main (c26a23be, a0148424)";
    let (stall, _) = classify(
        &RowFacts {
            pr: &pr.fact,
            decision: &decision,
            mutation: Some("carries_unapproved_commits:#11361"),
            error: Some(detail),
            approval: GateRead::Admits,
            enqueued_at: None,
            ejection: None,
        },
        &policy,
    );
    assert_eq!(stall.blocked_on, "carries_unapproved_commits:#11361");
    assert_eq!(stall.blocked_detail.as_deref(), Some(detail));
    let next = crate::app::merge_steward_cmd::next_action::for_row(
        &crate::app::merge_steward_cmd::next_action::RowContext {
            repo: "owner/repo",
            base: "main",
            pr: &pr.fact,
            policy: &policy,
            error: Some(detail),
        },
        &stall,
    );
    assert_eq!(
        next.actor,
        crate::app::merge_steward_cmd::next_action::Actor::Author
    );
    assert!(next.action.contains("#11361's approval"), "{}", next.action);
    assert!(!next.action.contains("may still hold"), "{}", next.action);
}

#[test]
fn a_pr_refusal_with_no_repo_error_is_named_in_exit_reasons() {
    let pr = |number: u64, error: Option<&str>| PrReport {
        number,
        head_sha: HEAD.to_owned(),
        decision: StewardDecision::ArmMergeQueue,
        mutation: None,
        error: error.map(str::to_owned),
        blocked: Stall::default(),
        required_checks: Vec::new(),
    };
    let mut report =
        unreadable_repo_report("o/r", "main", &StewardLedger::default(), "boom".to_owned());
    report.errors.clear();
    report.prs = vec![
        pr(1, None),
        pr(7, Some("carries 1 commit(s) of #6 not on main")),
        pr(9, Some("dequeue deferred")),
    ];
    assert_eq!(exit_reasons(&report), vec!["pr_errors:#7,#9".to_owned()]);

    // Negative control: a repository with no failing field is unclassified,
    // never silently empty, and a healthy report serializes no field.
    report.prs = vec![pr(1, None)];
    assert_eq!(exit_reasons(&report), vec!["unclassified".to_owned()]);
    assert!(
        serde_json::to_value(&report)
            .expect("serializes")
            .get("exit_reasons")
            .is_none()
    );
}

/// #11698 at 03:24: `Enforce version & skill sync` red while `macos` still
/// ran. Under the guard the row reads failed, not pending; the decision still
/// waits (and never admits), so recovery waits for a settled head.
#[test]
fn a_red_required_check_outranks_a_pending_one_in_the_report() {
    let pr = pr_with(
        11698,
        &[],
        "CLEAN",
        &json!([
            {"__typename": "CheckRun", "name": "macos", "status": "IN_PROGRESS",
             "startedAt": "2026-11-07T03:20:00Z"},
            {"__typename": "CheckRun", "name": "Enforce version & skill sync",
             "status": "COMPLETED", "conclusion": "FAILURE",
             "completedAt": "2026-11-07T03:24:29Z"}
        ]),
    );
    let mut policy = queue_policy();
    policy.required_checks = ["macos", "Enforce version & skill sync"]
        .into_iter()
        .map(|context| RequiredCheck {
            context: context.to_owned(),
            app_id: None,
        })
        .collect();
    let read = |policy: &StewardPolicy| {
        let decision = classify_pr(&pr.fact, policy, &BTreeMap::new());
        assert!(matches!(decision, StewardDecision::WaitingRequired { .. }));
        classify(
            &RowFacts {
                pr: &pr.fact,
                decision: &decision,
                mutation: None,
                error: None,
                approval: GateRead::Unread,
                enqueued_at: None,
                ejection: None,
            },
            policy,
        )
        .0
    };
    policy.ejection_guards = crate::merge_steward::EjectionGuards::for_base(true);
    let guarded = read(&policy);
    assert_eq!(
        guarded.blocked_on,
        "required_failed:Enforce version & skill sync"
    );
    assert_eq!(guarded.since.as_deref(), Some("2026-11-07T03:24:29Z"));
    assert!(
        guarded
            .blocked_detail
            .as_deref()
            .is_some_and(|detail| detail.contains("macos")),
        "{guarded:?}"
    );
    // Control: without the guard the same head reads pending.
    policy.ejection_guards = crate::merge_steward::EjectionGuards::default();
    assert_eq!(read(&policy).blocked_on, "required_pending");
}

#[test]
fn a_pr_error_is_serialized_with_its_kind() {
    let pr = |error: Option<&str>| PrReport {
        number: 1,
        head_sha: HEAD.to_owned(),
        decision: StewardDecision::ArmMergeQueue,
        mutation: None,
        error: error.map(str::to_owned),
        blocked: Stall::default(),
        required_checks: Vec::new(),
    };
    let kind = |error: Option<&str>| {
        let value = serde_json::to_value(pr(error)).expect("serialize");
        // The wire shape keeps every existing field.
        assert_eq!(value["number"], 1);
        assert!(value.get("blocked_on").is_some());
        value["error_kind"].clone()
    };
    for read in [
        "queue-arm-guard: cannot read live PR state: gh: HTTP 503 refusing to land it unreviewed",
        "pull-request handoff preflight failed: gh api repos/o/r/pulls/1 failed: gh: HTTP 503",
        "current-head check identities failed after one retry: gh api x timed out after 15000ms",
        "queue entry not judged, dequeue deferred: head approval unreadable: gh api y",
        "gh api failed: Remote end closed connection without response",
        "gh: HTTP 429 secondary rate limit",
    ] {
        assert_eq!(kind(Some(read)), "read", "{read}");
    }
    for policy in [
        "needs an exact-head approval",
        "carries 1 commit(s) of #6 not on main",
        "dequeue deferred",
    ] {
        assert_eq!(kind(Some(policy)), "policy", "{policy}");
    }
    // No error, no kind.
    assert!(kind(None).is_null());
    assert_eq!(classify_pr_error("HTTP 404 not found"), ErrorKind::Policy);
}

fn status(name: &str, description: &str) -> StewardCheck {
    StewardCheck {
        name: name.to_owned(),
        description: Some(description.to_owned()),
        ..review_status(None)
    }
}

fn classify_failed(pr: &ObservedPr, policy: &StewardPolicy, contexts: &[&str]) -> Stall {
    let decision = StewardDecision::RequiredFailed {
        contexts: contexts
            .iter()
            .map(|context| (*context).to_owned())
            .collect(),
    };
    classify(
        &RowFacts {
            pr: &pr.fact,
            decision: &decision,
            mutation: None,
            error: None,
            approval: GateRead::Unread,
            enqueued_at: None,
            ejection: None,
        },
        policy,
    )
    .0
}

/// Vellum #415 and #418: `release-path-review` fails only because counted
/// APPROVEs are missing. That is reviewer throughput: `awaiting_review`,
/// the reviewer's move, never `required_failed` (which a base-level episode
/// would reword as "wait for the base fix").
#[test]
fn approvals_missing_on_release_path_review_is_awaiting_review() {
    let policy = app_bound_policy(&["macos", "release-path-review", "review-verdict"]);
    let mut pr = pr_with(
        415,
        &[],
        "BLOCKED",
        &json!([app_check(
            "macos",
            "COMPLETED",
            Some("SUCCESS"),
            "2026-11-13T20:00:00Z"
        )]),
    );
    pr.fact.checks.push(status(
        "release-path-review",
        ".github/workflows/x.yml and 1 more: needs 2 counted APPROVEs of head aaaaaaaaaaaa from different signers and sessions; has 0",
    ));
    let stall = classify_failed(&pr, &policy, &["release-path-review (app_id=15368)"]);
    assert_eq!(stall.blocked_on, "awaiting_review:release-path-review");
    assert!(
        stall
            .blocked_detail
            .as_deref()
            .is_some_and(|detail| detail.contains("approvals_missing"))
    );
    let next = crate::app::merge_steward_cmd::next_action::for_row(
        &crate::app::merge_steward_cmd::next_action::RowContext {
            repo: "Generous-Corp/vellum",
            base: "main",
            pr: &pr.fact,
            policy: &policy,
            error: None,
        },
        &stall,
    );
    assert_eq!(
        next.actor,
        crate::app::merge_steward_cmd::next_action::Actor::Reviewer
    );
    assert!(next.action.contains("not a base fault"), "{}", next.action);
    // An unknown description stays red (fail closed), just not base-level.
    let mut unknown = pr.clone();
    unknown.fact.checks.pop();
    unknown.fact.checks.push(status(
        "release-path-review",
        "workflow file outside the allow-list",
    ));
    assert_eq!(
        classify_failed(&unknown, &policy, &["release-path-review (app_id=15368)"]).blocked_on,
        "required_failed:release-path-review"
    );
    // A real red beside it keeps the row red.
    assert_eq!(
        classify_failed(
            &pr,
            &policy,
            &["macos (app_id=15368)", "release-path-review (app_id=15368)"]
        )
        .blocked_on,
        "required_failed:macos,release-path-review"
    );
}

/// A HOLD on the head stays a HOLD, even beside approvals missing elsewhere.
#[test]
fn a_hold_stays_a_hold_beside_approvals_missing() {
    let policy = app_bound_policy(&["macos", "release-path-review", "review-verdict"]);
    let mut pr = pr_with(
        418,
        &[],
        "BLOCKED",
        &json!([app_check(
            "macos",
            "COMPLETED",
            Some("SUCCESS"),
            "2026-11-13T20:00:00Z"
        )]),
    );
    pr.fact.checks.push(review_status(Some(
        "a HOLD naming head aaaaaaaaaaaa makes it un-approvable (held by pulp-review at comment 1, posted 2026-11-13T20:00:00Z)",
    )));
    pr.fact.checks.push(status(
        "release-path-review",
        "x: needs 2 counted APPROVEs of head aaaaaaaaaaaa from different signers and sessions; has 1 (pulp-review)",
    ));
    let stall = classify_failed(
        &pr,
        &policy,
        &[
            "release-path-review (app_id=15368)",
            "review-verdict (app_id=15368)",
        ],
    );
    assert_eq!(stall.blocked_on, "held:review-verdict");
}

/// A HOLD in a review status's own description (here release-path-review and
/// post-review-verdict, in any case) is never a wait: the row stays red.
#[test]
fn a_hold_in_a_review_status_description_stays_red() {
    let policy = app_bound_policy(&["release-path-review", "post-review-verdict"]);
    for (context, description) in [
        (
            "release-path-review",
            "x: needs 2 counted APPROVEs of head aaaaaaaaaaaa; HOLD by pulp-review",
        ),
        (
            "post-review-verdict",
            "x: needs 2 counted APPROVEs of head aaaaaaaaaaaa; held by infra-review2",
        ),
    ] {
        let mut pr = pr_with(9, &[], "BLOCKED", &json!([]));
        pr.fact.checks.push(status(context, description));
        let label = format!("{context} (app_id=15368)");
        assert_eq!(
            classify_failed(&pr, &policy, &[label.as_str()]).blocked_on,
            format!("required_failed:{context}"),
            "{description}"
        );
    }
}

/// A failing check run of the same name beside an older waiting status is
/// the real red: the waiting status must not hide it as reviewer throughput.
#[test]
fn a_failing_check_run_beside_a_waiting_status_stays_required_failed() {
    let policy = app_bound_policy(&["release-path-review"]);
    let mut pr = pr_with(
        415,
        &[],
        "BLOCKED",
        &json!([app_check(
            "release-path-review",
            "COMPLETED",
            Some("FAILURE"),
            "2026-11-14T10:00:00Z"
        )]),
    );
    pr.fact.checks.push(status(
        "release-path-review",
        "x: needs 2 counted APPROVEs of head aaaaaaaaaaaa from different signers and sessions; has 0",
    ));
    assert_eq!(
        classify_failed(&pr, &policy, &["release-path-review (app_id=15368)"]).blocked_on,
        "required_failed:release-path-review"
    );
}

/// A rule with no app binding accepts a status any writer could post, so a
/// waiting-shaped description there is never trusted: `required_failed`.
#[test]
fn an_unbound_review_rule_never_reads_as_awaiting_review() {
    let mut policy = app_bound_policy(&["release-path-review"]);
    policy.required_checks[0].app_id = None;
    let mut pr = pr_with(415, &[], "BLOCKED", &json!([]));
    let mut forged = status(
        "release-path-review",
        "x: needs 2 counted APPROVEs of head aaaaaaaaaaaa from different signers and sessions; has 0",
    );
    forged.app_id = None;
    pr.fact.checks.push(forged);
    assert_eq!(
        classify_failed(&pr, &policy, &["release-path-review"]).blocked_on,
        "required_failed:release-path-review"
    );
}

/// With the approval gate unread and the approval rule unbound (no app id),
/// a matching review-verdict status could have been posted by anyone: it is
/// never read as `no_verdict` or `held`, the row stays `required_failed`.
#[test]
fn an_unbound_approval_rule_never_trusts_its_status() {
    let mut policy = app_bound_policy(&["macos", "review-verdict"]);
    for rule in &mut policy.required_checks {
        if rule.context == "review-verdict" {
            rule.app_id = None;
        }
    }
    for description in [
        "no reviewer verdict names head aaaaaaaaaaaa; it needs a review",
        "a HOLD naming head aaaaaaaaaaaa makes it un-approvable (held by x at comment 1, posted 2026-11-14T00:00:00Z)",
    ] {
        let mut pr = pr_with(
            7,
            &[],
            "BLOCKED",
            &json!([app_check(
                "macos",
                "COMPLETED",
                Some("SUCCESS"),
                "2026-11-14T00:00:00Z"
            )]),
        );
        let mut forged = review_status(Some(description));
        forged.app_id = None;
        pr.fact.checks.push(forged);
        assert_eq!(
            classify_failed(&pr, &policy, &["review-verdict"]).blocked_on,
            "approval_unread:review-verdict",
            "{description}"
        );
    }
}

/// A release-automation bot pull request: unmanaged on purpose.
fn unmanaged_pr(branch: &str, labels: &[&str]) -> ObservedPr {
    let mut pr = pr_with(7, labels, "CLEAN", &green_rollup());
    pr.fact.author = Some("danielraffel".to_owned());
    pr.fact.head_branch = branch.to_owned();
    pr
}

fn managed_policy() -> StewardPolicy {
    let mut policy = queue_policy();
    policy.managed_label = Some("shipyard:managed".to_owned());
    policy
}

fn action_stall(pr: &ObservedPr) -> Stall {
    let policy = managed_policy();
    let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
    classify(
        &RowFacts {
            pr: &pr.fact,
            decision: &decision,
            mutation: None,
            error: None,
            approval: GateRead::Unread,
            enqueued_at: None,
            ejection: None,
        },
        &policy,
    )
    .0
}

fn action_for(pr: &ObservedPr) -> crate::app::merge_steward_cmd::next_action::NextAction {
    let policy = managed_policy();
    let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
    let (stall, _) = classify(
        &RowFacts {
            pr: &pr.fact,
            decision: &decision,
            mutation: None,
            error: None,
            approval: GateRead::Unread,
            enqueued_at: None,
            ejection: None,
        },
        &policy,
    );
    crate::app::merge_steward_cmd::next_action::for_row(
        &crate::app::merge_steward_cmd::next_action::RowContext {
            repo: "owner/repo",
            base: "main",
            pr: &pr.fact,
            policy: &policy,
            error: None,
        },
        &stall,
    )
}

#[test]
fn an_automation_release_pr_is_unmanaged_on_purpose_and_needs_nobody() {
    for branch in ["release/version-bump", "release/version-at-land"] {
        let pr = unmanaged_pr(branch, &["automation", "shipyard:unmanaged"]);
        assert_eq!(action_stall(&pr).blocked_on, "unmanaged:automation");
        let next = action_for(&pr);
        assert_eq!(
            serde_json::to_value(&next).expect("json")["actor"],
            json!("automation")
        );
        assert_eq!(
            next.action,
            "Nothing to do: the release automation lands it."
        );
        assert!(!next.actionable());
    }
}

#[test]
fn a_human_unmanaged_pr_or_a_loose_lookalike_keeps_the_handoff_advice() {
    for (branch, labels) in [
        ("feature", &["automation", "shipyard:unmanaged"][..]),
        ("release/version-bump", &["shipyard:unmanaged"][..]),
        ("release/version-bump", &["automation"][..]),
        (
            "release/version-bump-x",
            &["automation", "shipyard:unmanaged"][..],
        ),
        ("feature", &[][..]),
    ] {
        let pr = unmanaged_pr(branch, labels);
        assert_eq!(
            action_stall(&pr).blocked_on,
            "unmanaged",
            "{branch} {labels:?}"
        );
        let next = action_for(&pr);
        assert!(next.actionable());
        assert!(next.action.contains("steward-handoff"));
    }
}

#[cfg(unix)]
#[test]
fn republishing_a_path_scoped_hold_preserves_the_original_deadline() {
    let temp = tempfile::tempdir().expect("temp");
    let actions = fake_gh(
        &temp,
        r#"
case "$*" in
  *"issues/comments/6926025881"*)
    printf '%s' '{"id":6926025881,"issue_url":"https://api.github.com/repos/owner/repo/issues/462","created_at":"2026-11-16T19:10:00Z"}' ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#,
    );
    assert_path_hold_record_age(
        &actions,
        Some("2026-11-16T19:50:00Z"),
        "2026-11-16T19:10:00Z",
        true,
    );
    assert_path_hold_record_age(&actions, None, "2026-11-16T19:10:00Z", true);
}

#[cfg(unix)]
#[test]
fn an_unreadable_path_hold_record_keeps_the_observed_age() {
    let temp = tempfile::tempdir().expect("temp");
    let actions = fake_gh(&temp, "echo 'HTTP 404: Not Found' >&2; exit 1");
    assert_path_hold_record_age(
        &actions,
        Some("2026-11-16T19:50:00Z"),
        "2026-11-16T19:50:00Z",
        false,
    );
}

#[cfg(unix)]
fn assert_path_hold_record_age(
    actions: &GitHubActions,
    observed_at: Option<&str>,
    since: &str,
    overdue: bool,
) {
    let policy = app_bound_policy(&["release-path-review"]);
    let mut pr = pr_with(462, &[], "BLOCKED", &json!([]));
    let mut hold = status(
        "release-path-review",
        "a HOLD names head aaaaaaaaaaaa (comment 6926025881)",
    );
    hold.observed_at = observed_at.map(str::to_owned);
    pr.fact.checks.push(hold);
    let observation = observation_for(pr.clone(), true);
    let mut reports = vec![PrReport {
        number: 462,
        head_sha: pr.fact.head_sha.clone(),
        decision: StewardDecision::RequiredFailed {
            contexts: vec!["release-path-review (app_id=15368)".to_owned()],
        },
        mutation: None,
        error: None,
        blocked: Stall::default(),
        required_checks: Vec::new(),
    }];
    blocked_on::annotate(
        actions,
        &observation,
        &policy,
        &StewardLedger::default(),
        &BTreeMap::new(),
        false,
        &mut reports,
    );
    let blocked = &reports[0].blocked;
    assert_eq!(blocked.since.as_deref(), Some(since));
    let action = &blocked.next_action.as_ref().expect("repair action").action;
    assert_eq!(
        action.starts_with("repair-deadline-exceeded"),
        overdue,
        "{action}"
    );
    if !overdue {
        assert_eq!(blocked.since_source, Some("check_completed"));
        assert!(!action.starts_with("Repair due "), "{action}");
    }
}

/// Vellum #462, #506, #508: `release-path-review` red with "a HOLD names head
/// <sha> (comment <id>)" is the PR's own HOLD (`held:release-path-review`,
/// the repair lane's move), never `required_failed` (which a base-level
/// episode rewords as "do not repair this PR").
#[test]
fn a_hold_on_release_path_review_is_held_not_required_failed() {
    let policy = app_bound_policy(&["macos", "release-path-review", "review-verdict"]);
    let mut pr = pr_with(
        462,
        &[],
        "BLOCKED",
        &json!([app_check(
            "macos",
            "COMPLETED",
            Some("SUCCESS"),
            "2026-11-13T20:00:00Z"
        )]),
    );
    pr.fact.created_at = Some("2026-11-16T19:00:00Z".to_owned());
    pr.fact.checks.push(status(
        "release-path-review",
        ".github/workflows/release-path-review-trigger.yml and 6 more: a HOLD names head aaaaaaaaaaaa (comment 6926025881)",
    ));
    let stall = classify_failed(&pr, &policy, &["release-path-review (app_id=15368)"]);
    assert_eq!(stall.blocked_on, "held:release-path-review");
    assert_eq!(stall.since_source, Some("check_completed"));
    let held_by = stall.held_by.clone().expect("held_by");
    assert_eq!(
        (held_by.record, held_by.id),
        ("comment", Some(6_926_025_881))
    );
    let next = crate::app::merge_steward_cmd::next_action::for_row(
        &crate::app::merge_steward_cmd::next_action::RowContext {
            repo: "Generous-Corp/vellum",
            base: "main",
            pr: &pr.fact,
            policy: &policy,
            error: None,
        },
        &stall,
    );
    assert_eq!(
        next.actor,
        crate::app::merge_steward_cmd::next_action::Actor::Repair
    );
    assert!(
        !next.action.contains("repair-deadline-exceeded"),
        "{next:?}"
    );
    assert!(next.action.contains("fix what it names"), "{}", next.action);
    // A HOLD naming another head is not this head's HOLD (fail closed).
    let mut other = pr.clone();
    other.fact.checks.pop();
    other.fact.checks.push(status(
        "release-path-review",
        "x: a HOLD names head bbbbbbbbbbbb (comment 1)",
    ));
    assert_eq!(
        classify_failed(&other, &policy, &["release-path-review (app_id=15368)"]).blocked_on,
        "required_failed:release-path-review"
    );
}

/// Shipyard #1434: the reviewer quarantined the head and said why. A row
/// waiting on a reviewer whose head the quarantine file lists reads
/// `review_quarantined`, the author's move, with the diagnosis's first line;
/// a row at another head, or not waiting on a reviewer, is left alone.
#[test]
fn a_quarantined_head_waiting_on_a_reviewer_names_the_diagnosis() {
    let temp = tempfile::tempdir().expect("temp");
    let actions = fake_gh(
        &temp,
        r#"
case "$*" in
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{"data":{"repository":{"pullRequest":{"baseRefName":"main","timelineItems":{"filteredCount":0,"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}'; exit 0 ;;
  *"issues/1434/comments"*) printf '%s\n' '{"at":"2026-11-17T03:06:22Z","body":"Review quarantine diagnosis: this head bundles unrelated removals. Please split.\nmore"}' ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#,
    );
    let policy = app_bound_policy(&["macos", "review-verdict"]);
    let pr = pr_with(1434, &[], "BLOCKED", &green_rollup());
    let mut observation = observation_for(pr.clone(), true);
    observation.repo = "danielraffel/Shipyard".to_owned();
    let mk = |token: &str, head: &str| PrReport {
        number: 1434,
        head_sha: head.to_owned(),
        decision: StewardDecision::Draft,
        mutation: None,
        error: None,
        blocked: Stall {
            blocked_on: token.to_owned(),
            ..Stall::default()
        },
        required_checks: Vec::new(),
    };
    let quarantine = crate::app::merge_steward_cmd::scheduling_loop::parse_quarantine(&format!(
        "danielraffel/Shipyard#1434 {HEAD} reviewer_unverified_exhausted since=1794020000\n"
    ));
    let mut reports = vec![mk("no_verdict", HEAD)];
    crate::app::merge_steward_cmd::review_quarantine::annotate(
        &actions,
        &observation,
        &policy,
        &quarantine,
        &mut reports,
    );
    let blocked = &reports[0].blocked;
    assert_eq!(blocked.blocked_on, "review_quarantined");
    assert_eq!(
        blocked.blocked_detail.as_deref(),
        Some("this head bundles unrelated removals. Please split.")
    );
    let next = blocked.next_action.as_ref().expect("next action");
    assert_eq!(
        next.actor,
        crate::app::merge_steward_cmd::next_action::Actor::Author
    );
    assert!(next.action.contains("Please split"), "{}", next.action);
    // Another head, or an approved and green row, keeps its own token.
    for (token, head) in [
        ("no_verdict", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
        ("ready", HEAD),
        ("held", HEAD),
    ] {
        let mut reports = vec![mk(token, head)];
        crate::app::merge_steward_cmd::review_quarantine::annotate(
            &actions,
            &observation,
            &policy,
            &quarantine,
            &mut reports,
        );
        assert_eq!(reports[0].blocked.blocked_on, token);
    }
}

/// Shipyard #1457 at 577d982b: a base retarget started no `Test macOS ARM64`
/// run, and the only thing in flight was the `review-verdict` status, pending
/// while the head awaits its reviewer. That is another workflow's wait, so the
/// row is `required_never_ran`, not `required_pending` ("checks running, do
/// not push"). A required job that really is still running keeps it pending.
#[test]
fn a_pending_review_status_does_not_hide_a_required_check_that_never_ran() {
    let policy = app_bound_policy(&["macos", "review-verdict"]);
    let mut pr = pr_with(1457, &[], "BLOCKED", &json!([]));
    pr.fact.checks.push(StewardCheck {
        status: "PENDING".to_owned(),
        conclusion: None,
        observed_at: Some("2026-11-17T08:25:29Z".to_owned()),
        ..review_status(Some("no reviewer verdict names head aaaaaaaaaaaa"))
    });
    let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
    let classify_row = |pr: &ObservedPr| {
        classify(
            &RowFacts {
                pr: &pr.fact,
                decision: &decision,
                mutation: None,
                error: None,
                approval: GateRead::Unread,
                enqueued_at: None,
                ejection: None,
            },
            &policy,
        )
        .0
    };
    let stall = classify_row(&pr);
    assert_eq!(stall.blocked_on, "required_never_ran:macos", "{stall:?}");
    let next = crate::app::merge_steward_cmd::next_action::for_row(
        &crate::app::merge_steward_cmd::next_action::RowContext {
            repo: "danielraffel/Shipyard",
            base: "main",
            pr: &pr.fact,
            policy: &policy,
            error: None,
        },
        &stall,
    );
    assert!(next.action.contains("CI never started"), "{}", next.action);
    // Pushing is the move that works. Dispatching is not offered:
    // Generous-Corp/pulp's `drift-fast` and `workflow-lint` have no
    // `workflow_dispatch`, and the `build.yml` run dispatched on pulp#13064
    // never reached the pull request's rollup.
    assert!(next.action.contains("push once"), "{}", next.action);
    assert!(!next.action.contains("or dispatch"), "{}", next.action);
    // A head pushed moments ago has not been given time: the pending review
    // status keeps it pending, so a fresh push is not told its CI never ran.
    let mut fresh = pr.clone();
    fresh.fact.checks[0].observed_at = Some(Utc::now().to_rfc3339());
    let decision_fresh = classify_pr(&fresh.fact, &policy, &BTreeMap::new());
    let young = classify(
        &RowFacts {
            pr: &fresh.fact,
            decision: &decision_fresh,
            mutation: None,
            error: None,
            approval: GateRead::Unread,
            enqueued_at: None,
            ejection: None,
        },
        &policy,
    )
    .0;
    assert_eq!(young.blocked_on, "required_pending", "{young:?}");
    // Control: a non-review job still running keeps it pending.
    let mut running = pr.clone();
    running.fact.checks.push(StewardCheck {
        name: "some-upstream-job".to_owned(),
        source: StewardCheckSource::CheckRun,
        status: "IN_PROGRESS".to_owned(),
        conclusion: None,
        ..review_status(None)
    });
    let decision_running = classify_pr(&running.fact, &policy, &BTreeMap::new());
    let pending = classify(
        &RowFacts {
            pr: &running.fact,
            decision: &decision_running,
            mutation: None,
            error: None,
            approval: GateRead::Unread,
            enqueued_at: None,
            ejection: None,
        },
        &policy,
    )
    .0;
    assert_eq!(pending.blocked_on, "required_pending", "{pending:?}");
}

/// An UNSTABLE head held on a base with no merge queue reads
/// `merge_state:UNSTABLE`, and its detail names the check that is not
/// advisory and any advisory entry that matches no check.
#[test]
fn an_unstable_hold_names_the_check_that_holds_it() {
    let rollup = json!([
        {"__typename": "CheckRun", "name": "macos", "status": "COMPLETED",
         "conclusion": "SUCCESS", "completedAt": CHECKS_GREEN_AT,
         "detailsUrl": "https://github.com/owner/repo/actions/runs/100"},
        {"__typename": "CheckRun", "name": "risk-tier", "status": "COMPLETED",
         "conclusion": "FAILURE", "completedAt": CHECKS_GREEN_AT,
         "detailsUrl": "https://github.com/owner/repo/actions/runs/101"}
    ]);
    let pr = pr_with(12, &[], "UNSTABLE", &rollup);
    let mut policy = queue_policy();
    policy.merge_queue = false;
    policy.ejection_guards.unstable_advisory_checks = Some(vec!["zizmor".to_owned()]);
    let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
    let (blocked, _) = classify(
        &RowFacts {
            pr: &pr.fact,
            decision: &decision,
            mutation: None,
            error: None,
            approval: GateRead::Unread,
            enqueued_at: None,
            ejection: None,
        },
        &policy,
    );
    assert_eq!(blocked.blocked_on, "merge_state:UNSTABLE");
    assert_eq!(
        blocked.blocked_detail.as_deref(),
        Some(
            "risk-tier (not in unstable_advisory_checks); \
             unstable_advisory_checks entry matches no check: zizmor"
        )
    );
}

/// A head a pass once found held stays refused through the steward's own
/// gate read after the HOLD comment is gone (a pull request's token can
/// delete it). Control: the same read with an empty ledger admits the head.
#[test]
fn the_gate_restores_verified_hold_time_and_accepts_legacy_ledger_rows() {
    use crate::head_approval::tests::{History, by_default};
    let history = History::new(false);
    let head = history.rebase(|history| history.write("more.txt", b"more base\n"), |_| {});
    let guards = tempfile::tempdir().expect("guards");
    let run_gh = |args: &[String]| history.gh(args);
    let mut pr = ready_pr();
    pr.fact.head_sha.clone_from(&head);
    pr.fact.number = 7;
    let mut observation = observation_for(pr.clone(), true);
    observation.repo = "danielraffel/tartci".to_owned();
    let mut policy = by_default("danielraffel/tartci");
    policy.rebase_carry = true;
    let queue = json!({"data": {"repository": {"pullRequest": {
        "number": 7, "state": "OPEN", "headRefOid": head, "isInMergeQueue": false,
        "mergeQueueEntry": null, "autoMergeRequest": null,
        "timelineItems": {"pageInfo": {"hasPreviousPage": false}, "nodes": []}}}}});
    let gate = |ledger: &StewardLedger| {
        crate::head_approval::with_guards_dir(guards.path(), || {
            history.mirrored(|| {
                crate::head_approval::with_host_review_default(true, || {
                    crate::app::merge_steward_cmd::pr_mutations::report_gate_with(
                        &run_gh,
                        &observation,
                        &pr,
                        &policy,
                        &queue,
                        ledger,
                    )
                })
            })
        })
        .expect("gate")
    };
    let mut ledger = StewardLedger::default();
    assert!(gate(&ledger).0.allows(), "control: the comments admit it");
    let posted = "2026-11-24T01:00:00Z";
    let seen = "2026-11-24T03:00:00+00:00";
    let now = "2026-11-24T04:00:00Z".parse().unwrap();
    let hold_read = blocked_on::GateRecord::new(
        7,
        &head,
        Some(ApprovalBlocker::Held {
            holder: "infra-review2".to_owned(),
            record: "comment",
            id: Some(1),
            at: Some(posted.to_owned()),
        }),
        &Value::Null,
        false,
    );
    super::super::held_ledger::record(
        &mut ledger,
        "danielraffel/tartci",
        &BTreeMap::from([(7, hold_read)]),
        seen.parse().unwrap(),
    );
    let path = guards.path().join("steward.json");
    save_ledger(&path, &ledger).unwrap();
    let restarted = load_ledger(&path).unwrap();
    let legacy: StewardLedger = serde_json::from_value(json!({
        "held_heads": {"danielraffel/tartci#7": {(&head): seen}}
    }))
    .unwrap();
    for (ledger, source, timestamp, age) in [
        (restarted, "hold_posted", posted, Some(180)),
        (legacy, "hold_first_seen", seen, None),
    ] {
        let (refused, blocker, hold) = gate(&ledger);
        assert!(!refused.allows(), "{refused:?}");
        assert!(
            matches!(&blocker, Some(ApprovalBlocker::Held { .. })),
            "{blocker:?}"
        );
        let (mut stalled, _) = row(
            &pr,
            Some("waiting_head_approval"),
            GateRead::Refused(blocker.as_ref().unwrap()),
        );
        let mut observed_queue = queue.clone();
        let observed_activity = (source == "hold_posted").then_some(true);
        if observed_activity.is_some() {
            observed_queue["data"]["repository"]["pullRequest"]["headRefOid"] =
                json!("b".repeat(40));
        }
        blocked_on::GateRecord::new(7, &head, blocker, &observed_queue, false)
            .with_hold(hold)
            .annotate_hold(&mut stalled);
        assert_eq!(stalled.since.as_deref(), Some(timestamp));
        assert_eq!(stalled.since_source, Some(source));
        let activity = stalled.hold_activity.as_ref().unwrap();
        assert_eq!(activity.repair_commented, None);
        assert_eq!(
            super::super::dwell_pass::hold_push_since(&stalled),
            observed_activity
        );
        assert_eq!(
            super::super::dwell_pass::hold_age_minutes(&stalled, now),
            age
        );
    }
}

#[test]
fn a_partial_queue_reply_cannot_verify_the_hold_head() {
    let head = "a".repeat(40);
    let queue = json!({
        "data": {"repository": {"pullRequest": {"number": 7, "state": "OPEN", "headRefOid": head}}},
        "errors": [{"message": "queue state unavailable"}],
    });
    assert!(
        blocked_on::GateRecord::new(7, &head, None, &queue, false)
            .observed_head
            .is_none()
    );
    assert_eq!(
        blocked_on::GateRecord::new(7, &head, None, &json!({"data": queue["data"]}), false)
            .observed_head
            .as_deref(),
        Some(head.as_str())
    );
}

/// The steward's own rows carry the apply-derived advice: `annotate` swaps a
/// drift-only `required_failed` row's next action, keeps its token, and
/// leaves a red with no expected-files artifact on the ordinary advice.
#[cfg(unix)]
#[test]
fn annotate_names_apply_derived_for_a_drift_only_red() {
    let run = |artifact: &str| {
        let temp = tempfile::tempdir().expect("temp");
        let actions = fake_gh(
            &temp,
            &format!(
                r#"
case "$*" in
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"baseRefName":"main","timelineItems":{{"filteredCount":0,"pageInfo":{{"hasNextPage":false}},"nodes":[]}}}}}}}}}}'; exit 0 ;;
  *"actions/runs?head_sha={HEAD}"*) printf '%s' '{{"workflow_runs":[{{"id":500,"event":"pull_request","conclusion":"failure","head_sha":"{HEAD}","head_branch":"feature","head_repository":{{"full_name":"owner/repo"}},"pull_requests":[{{"number":77}}]}}]}}' ;;
  *"actions/runs/500/artifacts"*) printf '%s' '{{"artifacts":[{{"id":1,"name":"{artifact}","expired":false,"workflow_run":{{"head_sha":"{HEAD}"}}}}]}}' ;;
  *"commits/{HEAD}"*) printf '%s' '{{"commit":{{"message":"feat: change a script"}}}}' ;;
  *"actions/jobs/11/logs"*) printf '%s\n' '2026-11-26T17:13:10.0000000Z ##[group]Run ctest' '2026-11-26T17:13:10.0000000Z ##[endgroup]' '2026-11-26T17:13:18.1510910Z The following tests FAILED:' '2026-11-26T17:13:18.1511600Z 	2380 - script-test-inputs-drift (Failed)                 gate-inventory pr-fast' '2026-11-26T17:13:18.1518220Z Errors while running CTest' '2026-11-26T17:13:18.1569700Z ##[error]Process completed with exit code 8.' ;;
  *"actions/jobs/11"*) printf '%s' '{{"steps":[{{"name":"drift","conclusion":"failure","started_at":"2026-11-26T17:13:10Z"}}]}}' ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#
            ),
        );
        let mut policy = queue_policy();
        let table: toml::Table = r#"
[derived_files]
paths = ["test/ctest_script_inputs/"]
drift_tests = ["script-test-inputs-drift"]
[[derived_files.artifacts]]
name = "script-inputs-expected"
root = "test/ctest_script_inputs"
"#
        .parse()
        .expect("toml");
        policy.ejection_guards = crate::merge_steward::EjectionGuards::from_table(&table, true);
        let pr = pr_with(
            77,
            &[],
            "BLOCKED",
            &json!([{"__typename": "CheckRun", "name": "macos", "status": "COMPLETED",
                     "conclusion": "FAILURE", "completedAt": CHECKS_GREEN_AT,
                     "detailsUrl": "https://github.com/owner/repo/actions/runs/500/job/11"}]),
        );
        let observation = observation_for(pr.clone(), true);
        let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
        let mut reports = vec![PrReport {
            number: 77,
            head_sha: HEAD.to_owned(),
            decision,
            mutation: None,
            error: None,
            blocked: Stall::default(),
            required_checks: Vec::new(),
        }];
        blocked_on::annotate(
            &actions,
            &observation,
            &policy,
            &StewardLedger::default(),
            &BTreeMap::new(),
            false,
            &mut reports,
        );
        reports.remove(0).blocked
    };
    let drift = run("script-inputs-expected");
    assert_eq!(drift.blocked_on, "required_failed:macos");
    let action = drift.next_action.expect("next action").action;
    assert!(
        action.starts_with("Derived-file drift only: run `shipyard apply-derived --pr 77 --push`"),
        "{action}"
    );
    let other = run("ctest-logs-macos");
    assert_eq!(other.blocked_on, "required_failed:macos");
    let action = other.next_action.expect("next action").action;
    assert!(!action.contains("apply-derived"), "{action}");
}

/// Commit-status history rows as `repos/{repo}/commits/{sha}/statuses` lists
/// them: `(id, context, state, created_at)`, posted by `github-actions[bot]`.
fn rest_statuses(rows: &[(u64, &str, &str, &str)]) -> Vec<StewardCheck> {
    rows.iter()
        .filter_map(|(id, context, state, at)| {
            crate::app::merge_steward_cmd::parse_rest_status(&json!({
                "id": id, "context": context, "state": state,
                "created_at": at, "updated_at": at,
                "description": match (*context, *state) {
                    ("Vellum trusted freeze", "pending") => "Validating with base-branch controls",
                    ("Vellum trusted freeze", _) => "Trusted Vellum authority validation passed",
                    _ => "awaiting reviewer verdict for head 64a8250eada9",
                },
                "creator": {"login": "github-actions[bot]", "id": 41_898_282},
            }))
        })
        .collect()
}

fn waiting_token(pr: &ObservedPr, policy: &StewardPolicy) -> String {
    let decision = classify_pr(&pr.fact, policy, &BTreeMap::new());
    classify(
        &RowFacts {
            pr: &pr.fact,
            decision: &decision,
            mutation: None,
            error: None,
            approval: GateRead::Unread,
            enqueued_at: None,
            ejection: None,
        },
        policy,
    )
    .0
    .blocked_on
}

/// Generous-Corp/pulp#13064 at head 64a8250e: its required rules, a reduced
/// copy of its check runs (every one a required rule selects, plus a few
/// others) and its full commit-status history, as REST listed them on
/// 2026-11-30. REST's latest-only check-run list shows a later `review-verdict`
/// attempt; the 04:09:20Z one is the time the 04:30Z tick reported as `since`.
#[allow(clippy::too_many_lines)]
fn pulp_13064_head() -> (StewardPolicy, ObservedPr) {
    let mut policy = app_bound_policy(&[
        "Build + prove + (owner-gated) deploy",
        "Enforce version & skill sync",
        "Vellum freeze",
        "Vellum trusted freeze",
        "drift-fast",
        "macos",
        "review-verdict",
        "workflow-lint",
    ]);
    policy.approval_context = "review-verdict".to_owned();
    let rollup = json!([
        app_check(
            "Build + prove + (owner-gated) deploy",
            "COMPLETED",
            Some("SUCCESS"),
            "2026-11-29T01:54:42Z"
        ),
        app_check(
            "Vellum freeze",
            "COMPLETED",
            Some("SUCCESS"),
            "2026-11-29T01:43:42Z"
        ),
        app_check(
            "workflow-lint",
            "COMPLETED",
            Some("SUCCESS"),
            "2026-11-29T01:47:57Z"
        ),
        app_check(
            "workflow-lint scope",
            "COMPLETED",
            Some("SUCCESS"),
            "2026-11-29T01:42:11Z"
        ),
        app_check(
            "build",
            "COMPLETED",
            Some("SUCCESS"),
            "2026-11-29T01:58:45Z"
        ),
        app_check(
            "Vellum trusted freeze",
            "COMPLETED",
            Some("SKIPPED"),
            "2026-11-29T03:01:41Z"
        ),
        app_check(
            "Trusted base executor",
            "COMPLETED",
            Some("SUCCESS"),
            "2026-11-29T03:03:07Z"
        ),
        app_check(
            "Version & skill sync checks",
            "COMPLETED",
            Some("SUCCESS"),
            "2026-11-29T03:10:18Z"
        ),
        app_check(
            "Enforce version & skill sync",
            "COMPLETED",
            Some("SUCCESS"),
            "2026-11-29T03:10:22Z"
        ),
        app_check(
            "review-verdict",
            "COMPLETED",
            Some("FAILURE"),
            "2026-11-29T04:09:20Z"
        ),
    ]);
    let mut pr = pr_with(13064, &[], "BLOCKED", &rollup);
    pr.fact.checks.extend(rest_statuses(&[
        (
            60_138_492_376,
            "review-verdict",
            "pending",
            "2026-11-29T08:33:20Z",
        ),
        (
            60_138_481_313,
            "review-verdict",
            "pending",
            "2026-11-29T08:32:54Z",
        ),
        (
            60_135_392_694,
            "review-verdict",
            "pending",
            "2026-11-29T06:28:28Z",
        ),
        (
            60_135_381_648,
            "review-verdict",
            "pending",
            "2026-11-29T06:28:01Z",
        ),
        (
            60_135_024_194,
            "review-verdict",
            "pending",
            "2026-11-29T06:13:14Z",
        ),
        (
            60_135_015_893,
            "review-verdict",
            "pending",
            "2026-11-29T06:12:54Z",
        ),
        (
            60_132_084_912,
            "review-verdict",
            "pending",
            "2026-11-29T04:09:17Z",
        ),
        (
            60_132_075_607,
            "review-verdict",
            "pending",
            "2026-11-29T04:08:54Z",
        ),
        (
            60_131_000_711,
            "review-verdict",
            "pending",
            "2026-11-29T03:24:09Z",
        ),
        (
            60_130_991_448,
            "review-verdict",
            "pending",
            "2026-11-29T03:23:47Z",
        ),
        (
            60_130_629_443,
            "review-verdict",
            "pending",
            "2026-11-29T03:09:03Z",
        ),
        (
            60_130_620_577,
            "review-verdict",
            "pending",
            "2026-11-29T03:08:41Z",
        ),
        (
            60_130_480_407,
            "Vellum trusted freeze",
            "success",
            "2026-11-29T03:03:04Z",
        ),
        (
            60_130_477_722,
            "Vellum trusted freeze",
            "pending",
            "2026-11-29T03:02:58Z",
        ),
        (
            60_128_478_713,
            "review-verdict",
            "pending",
            "2026-11-29T01:42:22Z",
        ),
    ]));
    (policy, pr)
}

/// Generous-Corp/pulp#13064, head 64a8250e, 2026-11-29: GitHub retargeted the
/// stacked child to `main` when its parent merged, and only the workflows that
/// also trigger on `edited` ran. `drift-fast` and `macos` had no run, yet the
/// steward read `required_pending` ("checks running, do not push") on 32 ticks
/// from 03:03Z to 08:30Z. Every check run was complete. The REST status
/// history still held the `pending` row `Vellum trusted freeze` posted six
/// seconds before its `success` row, and that superseded row counted as work
/// in flight. The thirteen pending `review-verdict` rows were already set
/// aside on an old head.
#[test]
fn pulp_13064_a_superseded_pending_status_does_not_hide_checks_that_never_ran() {
    let (policy, pr) = pulp_13064_head();
    assert_eq!(
        waiting_token(&pr, &policy),
        "required_never_ran:drift-fast,macos"
    );
    // Control: while `Vellum trusted freeze` is still only pending (its
    // newest row), its own workflow is running and the head stays pending.
    let mut validating = pr.clone();
    validating
        .fact
        .checks
        .retain(|check| check.check_id != Some(60_130_480_407));
    assert_eq!(waiting_token(&validating, &policy), "required_pending");
}

/// On an old head, a pending commit status that no required rule names is
/// another tool's wait and does not keep a required context that never ran
/// reading pending. A pending check run still does (a job `needs:` it), and
/// on a fresh head the status still counts while CI starts.
#[test]
fn a_pending_status_no_rule_requires_does_not_hide_a_check_that_never_ran() {
    let policy = app_bound_policy(&["macos", "lint"]);
    let rollup = json!([app_check(
        "lint",
        "COMPLETED",
        Some("SUCCESS"),
        "2026-11-29T01:00:00Z"
    )]);
    let mut pr = pr_with(1, &[], "BLOCKED", &rollup);
    pr.fact.checks.extend(rest_statuses(&[(
        9,
        "ci-cause",
        "pending",
        "2026-11-29T01:05:00Z",
    )]));
    assert_eq!(waiting_token(&pr, &policy), "required_never_ran:macos");
    // Control: a non-required check run still in flight keeps it pending.
    let mut running = pr.clone();
    running.fact.checks.push(StewardCheck {
        name: "classify".to_owned(),
        source: StewardCheckSource::CheckRun,
        app_id: Some(15368),
        status: "IN_PROGRESS".to_owned(),
        conclusion: None,
        run_id: None,
        observed_at: Some("2026-11-29T01:06:00Z".to_owned()),
        check_id: Some(10),
        description: None,
    });
    assert_eq!(waiting_token(&running, &policy), "required_pending");
    // Control: on a head pushed moments ago the status still counts.
    let mut fresh = pr.clone();
    let now = Utc::now().to_rfc3339();
    for check in &mut fresh.fact.checks {
        check.observed_at = Some(now.clone());
    }
    assert_eq!(waiting_token(&fresh, &policy), "required_pending");
}

/// Generous-Corp/pulp#12799: the pull request was opened at 00:13:28Z on a
/// commit dated 23:15:34Z the day before. Dated by the commit, its never-ran
/// row was 58 minutes old, past the 30-minute dwell limit, at the steward's
/// first sight, eleven seconds before GitHub created its first run. The wait
/// starts no earlier than the pull request was opened.
#[test]
fn pulp_12799_a_never_ran_wait_starts_no_earlier_than_the_pull_request() {
    assert_eq!(
        blocked_on::never_ran_since(Some("2026-11-23T23:15:34Z"), Some("2026-11-24T00:13:28Z")),
        Some(("2026-11-24T00:13:28Z".to_owned(), "pr_opened"))
    );
    // A head pushed after the pull request was opened (a rebase) dates from
    // its own commit.
    assert_eq!(
        blocked_on::never_ran_since(Some("2026-11-24T02:00:00Z"), Some("2026-11-24T00:13:28Z")),
        Some(("2026-11-24T02:00:00Z".to_owned(), "head_commit"))
    );
    assert_eq!(
        blocked_on::never_ran_since(None, Some("2026-11-24T00:13:28Z")),
        None,
        "an unreadable commit leaves since unset, not the (possibly weeks old) creation"
    );
    // Without the creation time nothing bounds the committer date from
    // below, so `since` stays unset and the dwell clock starts at the
    // steward's first sighting.
    assert_eq!(
        blocked_on::never_ran_since(Some("2026-11-23T23:15:34Z"), None),
        None
    );
}

/// Generous-Corp/pulp#12799, #12856 and #12951 were each first seen seconds
/// after they were opened, before GitHub had created any check, and read
/// `required_never_ran`; each read pending on the next pass. A head with no
/// check at all reads `required_pending` for [`blocked_on::FRESH_HEAD_GRACE`].
#[test]
fn pulp_12799_a_head_with_no_checks_yet_is_pending_while_ci_starts() {
    let opened: DateTime<Utc> = "2026-11-24T00:13:28Z".parse().expect("time");
    let pr = pr_with(12799, &[], "BLOCKED", &json!([]));
    assert!(pr.fact.checks.is_empty());
    let never_ran = || Stall {
        blocked_on: "required_never_ran:drift-fast,macos".to_owned(),
        since: Some("2026-11-24T00:13:28Z".to_owned()),
        since_source: Some("pr_opened"),
        ..Stall::default()
    };
    let settle = |stall: &mut Stall, pr: &ObservedPr, now: DateTime<Utc>| {
        blocked_on::settle_fresh_head(stall, &pr.fact, now);
    };
    let mut seen = never_ran();
    settle(&mut seen, &pr, opened + chrono::Duration::seconds(11));
    assert_eq!(seen.blocked_on, "required_pending");
    assert_eq!(seen.since.as_deref(), Some("2026-11-24T00:13:28Z"));
    // Control: past the grace a head with no check never ran.
    let mut late = never_ran();
    settle(
        &mut late,
        &pr,
        opened + blocked_on::FRESH_HEAD_GRACE + chrono::Duration::seconds(1),
    );
    assert_eq!(late.blocked_on, "required_never_ran:drift-fast,macos");
    // Control: a head with checks is judged by them (a retarget leaves the
    // old head's checks, and its age comes from those).
    let with_checks = pr_with(12799, &[], "BLOCKED", &green_rollup());
    let mut retargeted = never_ran();
    settle(
        &mut retargeted,
        &with_checks,
        opened + chrono::Duration::seconds(11),
    );
    assert_eq!(retargeted.blocked_on, "required_never_ran:drift-fast,macos");
    // Control: an undated head is not known to be fresh.
    let mut undated = never_ran();
    undated.since = None;
    settle(&mut undated, &pr, opened + chrono::Duration::seconds(11));
    assert_eq!(undated.blocked_on, "required_never_ran:drift-fast,macos");
    // Control: a committer date two days ahead of now (an author clock or a
    // set `GIT_COMMITTER_DATE`) is not fresh; a head whose CI never starts
    // must not read "checks running" until that date.
    let mut future = never_ran();
    future.since = Some("2026-11-26T00:13:28Z".to_owned());
    settle(&mut future, &pr, opened + chrono::Duration::seconds(11));
    assert_eq!(future.blocked_on, "required_never_ran:drift-fast,macos");
    // Another app's status posted a second before GitHub Actions created its
    // first run does not end the grace.
    let mut bot_first = pr.clone();
    bot_first.fact.checks.extend(rest_statuses(&[(
        1,
        "cubic",
        "pending",
        "2026-11-24T00:13:30Z",
    )]));
    let mut early = never_ran();
    settle(
        &mut early,
        &bot_first,
        opened + chrono::Duration::seconds(11),
    );
    assert_eq!(early.blocked_on, "required_pending");
}

/// The grace is applied by a steward pass, not only by its helper: a head
/// opened seconds ago, with no check yet and an hour-old commit, reads
/// `required_pending` in the pass report.
#[cfg(unix)]
#[test]
fn a_pass_reads_a_just_opened_head_with_no_checks_as_pending() {
    let temp = tempfile::tempdir().expect("temp");
    let actions = fake_gh(
        &temp,
        r#"
case "$*" in
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{"data":{"repository":{"pullRequest":{"baseRefName":"main","timelineItems":{"filteredCount":0,"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}'; exit 0 ;;
  *"commits/"*) printf '%s' '{"commit":{"committer":{"date":"2026-10-31T01:00:00Z"}}}' ;;
  *) echo "unreadable" >&2; exit 2 ;;
esac
"#,
    );
    let opened = (Utc::now() - chrono::Duration::seconds(11))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut fresh = pr_with(1, &[], "BLOCKED", &json!([]));
    fresh.fact.created_at = Some(opened.clone());
    let mut stale = pr_with(2, &[], "BLOCKED", &json!([]));
    stale.fact.created_at = Some("2026-10-31T02:30:00Z".to_owned());
    let report = dry_run_pass(&actions, &temp, vec![fresh, stale]);
    let tokens: Vec<(u64, &str, Option<&str>)> = report
        .prs
        .iter()
        .map(|pr| {
            (
                pr.number,
                pr.blocked.blocked_on.as_str(),
                pr.blocked.since.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        tokens,
        vec![
            (1, "required_pending", Some(opened.as_str())),
            (2, "required_never_ran:macos", Some("2026-10-31T02:30:00Z")),
        ]
    );
}

/// A status from another creator does not replace the bound app's pending
/// row of the same context: the required-rule selection still picks the
/// app's row, so the head is still running that check.
#[test]
fn a_later_status_from_another_creator_does_not_supersede_the_apps_pending_row() {
    let policy = app_bound_policy(&["macos", "lint", "gate"]);
    let rollup = json!([app_check(
        "lint",
        "COMPLETED",
        Some("SUCCESS"),
        "2026-11-29T01:00:00Z"
    )]);
    let mut pr = pr_with(1, &[], "BLOCKED", &rollup);
    pr.fact.checks.extend(rest_statuses(&[(
        5,
        "gate",
        "pending",
        "2026-11-29T01:05:00Z",
    )]));
    assert_eq!(waiting_token(&pr, &policy), "required_pending");
    pr.fact.checks.extend(
        [json!({"id": 6, "context": "gate", "state": "success",
                "created_at": "2026-11-29T01:06:00Z", "updated_at": "2026-11-29T01:06:00Z",
                "creator": {"login": "alice", "id": 1}})]
        .iter()
        .filter_map(crate::app::merge_steward_cmd::parse_rest_status),
    );
    assert_eq!(waiting_token(&pr, &policy), "required_pending");
}

/// A head's committer date is fixed by its hash, so a pass reads it once and
/// later passes are served from the disk cache; a disabled cache reads every
/// time.
#[cfg(unix)]
#[test]
fn a_head_commit_date_is_read_once_across_passes() {
    use crate::app::merge_steward_cmd::blocked_on::head_commit_time;
    use crate::gate_cost::ReadCache;
    let temp = tempfile::tempdir().expect("temp");
    let calls = temp.path().join("calls");
    let actions = fake_gh(
        &temp,
        &format!(
            r#"
case "$*" in
  *"commits/"*) echo read >> '{}'; printf '%s' '{{"commit":{{"committer":{{"date":"2026-10-31T01:00:00Z"}}}}}}' ;;
  *) echo "unreadable" >&2; exit 2 ;;
esac
"#,
            calls.display()
        ),
    );
    let head = "b".repeat(40);
    let reads = || std::fs::read_to_string(&calls).map_or(0, |text| text.lines().count());
    let dir = temp.path().join("read-cache");
    let now = std::time::SystemTime::now();
    for _ in 0..3 {
        // A new cache handle each time stands for a new pass.
        let cache = ReadCache::open(&dir, now);
        assert_eq!(
            head_commit_time(&actions, &cache, "o/r", &head).as_deref(),
            Some("2026-10-31T01:00:00Z")
        );
    }
    assert_eq!(reads(), 1);
    let off = ReadCache::disabled();
    head_commit_time(&actions, &off, "o/r", &head);
    head_commit_time(&actions, &off, "o/r", &head);
    assert_eq!(reads(), 3);
    // A different head is a different answer.
    let other = "c".repeat(40);
    head_commit_time(&actions, &ReadCache::open(&dir, now), "o/r", &other);
    assert_eq!(reads(), 4);
}

/// A head the steward defers because it conflicts with a queued one is
/// waiting correctly, and its row says so.
#[test]
fn a_queued_conflict_deferral_says_what_it_waits_for() {
    use crate::app::merge_steward_cmd::next_action::Actor;
    let policy = app_bound_policy(&["macos"]);
    let pr = pr_with(1520, &[], "CLEAN", &json!([]));
    let next = |token: &str| {
        crate::app::merge_steward_cmd::next_action::for_row(
            &crate::app::merge_steward_cmd::next_action::RowContext {
                repo: "Generous-Corp/vellum",
                base: "main",
                pr: &pr.fact,
                policy: &policy,
                error: None,
            },
            &Stall {
                blocked_on: token.to_owned(),
                ..Stall::default()
            },
        )
    };
    let waiting = next("deferred_queued_conflict:#1534");
    assert_eq!(waiting.actor, Actor::Steward);
    assert!(
        waiting
            .action
            .starts_with("This head conflicts with #1534, which is in the merge queue."),
        "{}",
        waiting.action
    );
    let conflict = next("deferred_base_conflict");
    assert_eq!(conflict.actor, Actor::Repair);
    assert!(!conflict.action.contains("Unrecognized"));
}

/// Pulp #13800 (2026-12-16): an approved head waiting on the live base
/// mergeability read gets a real next action, not "Unrecognized token".
#[test]
fn waiting_base_mergeability_has_a_steward_next_action() {
    let policy = app_bound_policy(&["macos"]);
    let pr = pr_with(13800, &[], "CLEAN", &json!([]));
    let stall = Stall {
        blocked_on: "waiting_base_mergeability".to_owned(),
        ..Stall::default()
    };
    let next = crate::app::merge_steward_cmd::next_action::for_row(
        &crate::app::merge_steward_cmd::next_action::RowContext {
            repo: "Generous-Corp/pulp",
            base: "main",
            pr: &pr.fact,
            policy: &policy,
            error: None,
        },
        &stall,
    );
    assert_eq!(
        next.actor,
        crate::app::merge_steward_cmd::next_action::Actor::Steward
    );
    assert!(
        !next.action.contains("Unrecognized token"),
        "{}",
        next.action
    );
    assert!(next.action.contains("live main"), "{}", next.action);
}
