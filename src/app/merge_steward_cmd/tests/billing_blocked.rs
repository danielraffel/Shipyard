//! A required job GitHub refused to start for billing is the owner's blocker.
use super::*;
use crate::app::merge_steward_cmd::billing_blocked::refine;
use crate::app::merge_steward_cmd::blocked_on::Stall;
use crate::app::merge_steward_cmd::next_action::{Actor, RowContext, for_row};
use crate::merge_steward::{StewardCheck, StewardCheckSource, StewardPullRequest};

/// The annotation GitHub writes on a job it refused to start.
const ANNOTATION: &str = "The job was not started because recent account payments have \
     failed or your spending limit needs to be increased. Please check the 'Billing & \
     plans' section in your settings";

fn check(
    name: &str,
    source: StewardCheckSource,
    status: &str,
    conclusion: Option<&str>,
    id: u64,
) -> StewardCheck {
    StewardCheck {
        name: name.to_owned(),
        source,
        app_id: None,
        status: status.to_owned(),
        conclusion: conclusion.map(str::to_owned),
        run_id: None,
        observed_at: None,
        check_id: Some(id),
        description: None,
    }
}

fn pr(checks: Vec<StewardCheck>) -> StewardPullRequest {
    StewardPullRequest {
        number: 640,
        changed_files: None,
        commit_count: None,
        head_sha: "f".repeat(40),
        head_branch: "feature".to_owned(),
        author: None,
        draft: false,
        merge_state: "BLOCKED".to_owned(),
        auto_merge_active: false,
        queue_position: None,
        labels: Vec::new(),
        checks,
        created_at: None,
        cross_repository: None,
    }
}

fn policy() -> StewardPolicy {
    let mut policy = queue_policy();
    policy.required_checks = ["ci-required", "review-verdict"]
        .iter()
        .map(|context| RequiredCheck {
            context: (*context).to_owned(),
            app_id: None,
        })
        .collect();
    policy
}

fn stall(token: &str) -> Stall {
    Stall {
        blocked_on: token.to_owned(),
        ..Stall::default()
    }
}

/// The fleet-handbook shape: ci green, the verdict job refused to start, and
/// a pending verdict status beside it.
fn refused_head() -> StewardPullRequest {
    pr(vec![
        check(
            "ci-required",
            StewardCheckSource::CheckRun,
            "COMPLETED",
            Some("SUCCESS"),
            1,
        ),
        check(
            "review-verdict",
            StewardCheckSource::CheckRun,
            "COMPLETED",
            Some("FAILURE"),
            151_739_724_442,
        ),
        check(
            "review-verdict",
            StewardCheckSource::StatusContext,
            "PENDING",
            None,
            9,
        ),
    ])
}

#[test]
fn a_job_github_refused_to_start_for_billing_is_the_owners_blocker() {
    let head = refused_head();
    let policy = policy();
    let mut blocked = stall("required_pending");
    let reads = std::cell::RefCell::new(Vec::new());
    refine(&head, &policy, &mut blocked, &|id| {
        reads.borrow_mut().push(id);
        Some(json!([{ "message": ANNOTATION }]))
    });
    assert_eq!(blocked.blocked_on, "ci_billing_blocked:review-verdict");
    assert!(
        blocked
            .blocked_detail
            .as_deref()
            .unwrap()
            .contains("spending limit")
    );
    assert_eq!(*reads.borrow(), vec![151_739_724_442]);
    let next = for_row(
        &RowContext {
            repo: "acme/repo",
            base: "main",
            pr: &head,
            policy: &policy,
            error: None,
        },
        &blocked,
    );
    assert_eq!(next.actor, Actor::Owner);
    assert!(next.stop);
    assert!(next.action.contains("spending limit"), "{}", next.action);
}

#[test]
fn an_ordinary_failure_annotation_keeps_the_token() {
    let mut blocked = stall("required_pending");
    refine(&refused_head(), &policy(), &mut blocked, &|_| {
        Some(json!([{ "message": "Process completed with exit code 1." }]))
    });
    assert_eq!(blocked.blocked_on, "required_pending");
}

#[test]
fn a_failed_read_or_another_token_changes_nothing() {
    let mut blocked = stall("required_pending");
    refine(&refused_head(), &policy(), &mut blocked, &|_| None);
    assert_eq!(blocked.blocked_on, "required_pending");
    let mut ready = stall("ready");
    refine(&refused_head(), &policy(), &mut ready, &|_| {
        Some(json!([{ "message": ANNOTATION }]))
    });
    assert_eq!(ready.blocked_on, "ready");
}

#[test]
fn a_head_with_no_failed_required_run_costs_no_read() {
    let head = pr(vec![check(
        "review-verdict",
        StewardCheckSource::StatusContext,
        "PENDING",
        None,
        9,
    )]);
    let mut blocked = stall("required_pending");
    refine(&head, &policy(), &mut blocked, &|_| {
        panic!("no read expected")
    });
    assert_eq!(blocked.blocked_on, "required_pending");
}
