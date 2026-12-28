//! Merge groups that can never finish, on the 2026-11-13 Vellum #406 shape:
//! group `df1ddd39`, "Framework trusted verify" failed at 13:50:16Z in its
//! `framework-trusted-judge` job, the required `framework-trusted-verify`
//! status (GitHub Actions app 15368) was never posted, every other run had
//! completed by 14:54:21Z.
use std::cell::RefCell;
use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

use super::*;
use crate::app::merge_steward_cmd::merge_group_stall::{
    self, Acts, Entry, GroupFacts, GroupRun, StallPass, Verdict,
};
use crate::base_health::PoisonHold;
use crate::merge_steward::RequiredCheck;

const GROUP: &str = "df1ddd39202e6544885d2d596d4f2b1159c753cf";
const REPO: &str = "Generous-Corp/vellum";
const ACTIONS: u64 = 15_368;
/// The check suite of the group's own merge-group runs.
const GROUP_SUITE: u64 = 500;
/// The check suite of a `push` run on the same commit after the group merged.
const PUSH_SUITE: u64 = 900;

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("time")
        .with_timezone(&Utc)
}

fn required() -> Vec<RequiredCheck> {
    [
        "release-policy",
        "release-path-review",
        "framework-trusted-verify",
    ]
    .iter()
    .map(|context| RequiredCheck {
        context: (*context).to_owned(),
        app_id: Some(ACTIONS),
    })
    .collect()
}

fn run(
    id: u64,
    name: &str,
    path: &str,
    status: &str,
    conclusion: Option<&str>,
    done: &str,
) -> GroupRun {
    GroupRun {
        id,
        attempt: Some(1),
        suite_id: None,
        workflow_id: None,
        name: name.to_owned(),
        path: format!(".github/workflows/{path}"),
        status: status.to_owned(),
        conclusion: conclusion.map(str::to_owned),
        updated_at: Some(at(done)),
        url: Some(format!("https://github.com/{REPO}/actions/runs/{id}")),
    }
}

/// The real group facts.
fn vellum_406() -> GroupFacts {
    GroupFacts {
        runs: vec![
            run(
                43_437_128_575,
                "Release policy",
                "release-policy.yml",
                "completed",
                Some("success"),
                "2026-11-13T13:51:39Z",
            ),
            run(
                43_437_128_609,
                "Framework trusted verify",
                "framework-trusted-verify.yml",
                "completed",
                Some("failure"),
                "2026-11-13T13:50:16Z",
            ),
            run(
                43_437_128_696,
                "Locked macOS GPU proof",
                "gpu-macos.yml",
                "completed",
                Some("success"),
                "2026-11-13T14:54:21Z",
            ),
        ],
        checks: vec![
            ("release-policy".to_owned(), Some(ACTIONS)),
            ("framework-trusted-judge".to_owned(), Some(ACTIONS)),
        ],
        statuses: vec![("release-path-review".to_owned(), Some(ACTIONS))],
        pending_checks: false,
        no_group_runs: false,
        results: Vec::new(),
    }
}

#[test]
fn the_vellum_406_group_is_doomed_as_soon_as_every_run_is_done() {
    let verdict = merge_group_stall::judge(
        &vellum_406(),
        &required(),
        &BTreeMap::new(),
        None,
        at("2026-11-13T14:55:00Z"),
    );
    let Verdict::Stalled {
        missing, doomed, ..
    } = verdict
    else {
        panic!("{verdict:?}");
    };
    assert_eq!(missing, vec!["framework-trusted-verify"]);
    let doomed = doomed.expect("its producer failed");
    assert_eq!(doomed.run_id, 43_437_128_609);
    assert_eq!(doomed.conclusion, "failure");
}

#[test]
fn a_run_still_in_progress_decides_nothing() {
    let mut facts = vellum_406();
    facts.runs[2].status = "in_progress".to_owned();
    assert_eq!(
        merge_group_stall::judge(
            &facts,
            &required(),
            &BTreeMap::new(),
            None,
            at("2026-11-13T18:00:00Z")
        ),
        Verdict::Running
    );
}

#[test]
fn an_absent_context_with_no_failed_producer_reports_only_after_thirty_minutes() {
    let mut facts = vellum_406();
    facts.runs[1].conclusion = Some("success".to_owned());
    let watching = merge_group_stall::judge(
        &facts,
        &required(),
        &BTreeMap::new(),
        None,
        at("2026-11-13T15:20:00Z"),
    );
    assert!(matches!(watching, Verdict::Watching { .. }), "{watching:?}");
    let stalled = merge_group_stall::judge(
        &facts,
        &required(),
        &BTreeMap::new(),
        None,
        at("2026-11-13T15:25:00Z"),
    );
    assert!(
        matches!(stalled, Verdict::Stalled { doomed: None, .. }),
        "{stalled:?}"
    );
}

#[test]
fn a_context_from_another_app_is_not_present_and_a_producer_can_be_named_by_policy() {
    let mut facts = vellum_406();
    facts
        .statuses
        .push(("framework-trusted-verify".to_owned(), None));
    let verdict = merge_group_stall::judge(
        &facts,
        &required(),
        &BTreeMap::new(),
        None,
        at("2026-11-13T14:55:00Z"),
    );
    assert!(
        matches!(verdict, Verdict::Stalled { .. }),
        "a status from no known app does not count"
    );
    // A producer whose names do not match is found through the policy.
    let mut renamed = vellum_406();
    renamed.runs[1].name = "Judge".to_owned();
    renamed.runs[1].path = ".github/workflows/judge.yml".to_owned();
    let unnamed = merge_group_stall::judge(
        &renamed,
        &required(),
        &BTreeMap::new(),
        None,
        at("2026-11-13T14:55:00Z"),
    );
    assert!(matches!(unnamed, Verdict::Watching { .. }), "{unnamed:?}");
    let producers = BTreeMap::from([(
        "framework-trusted-verify".to_owned(),
        "judge.yml".to_owned(),
    )]);
    let named = merge_group_stall::judge(
        &renamed,
        &required(),
        &producers,
        None,
        at("2026-11-13T14:55:00Z"),
    );
    assert!(
        matches!(
            named,
            Verdict::Stalled {
                doomed: Some(_),
                ..
            }
        ),
        "{named:?}"
    );
}

#[test]
fn a_partial_read_is_unread_and_decides_nothing() {
    let more_pages = |argv: &[String]| -> Result<String, String> {
        let line = argv.join(" ");
        if line.contains("actions/runs?head_sha=") {
            return Ok(r#"{"total_count":150,"workflow_runs":[]}"#.to_owned());
        }
        Err(format!("unexpected {line}"))
    };
    assert!(merge_group_stall::read_group(&more_pages, REPO, GROUP, &required()).is_err());
    let failing_statuses = |argv: &[String]| -> Result<String, String> {
        let line = argv.join(" ");
        if line.contains("actions/runs?head_sha=") {
            return Ok(r#"{"total_count":1,"workflow_runs":[{"id":1,"head_sha":"df1ddd39202e6544885d2d596d4f2b1159c753cf","event":"merge_group","check_suite_id":500,"status":"completed"}]}"#.to_owned());
        }
        if line.contains("/check-runs") {
            return Ok(r#"{"total_count":0,"check_runs":[]}"#.to_owned());
        }
        Err("HTTP 502".to_owned())
    };
    let error = merge_group_stall::read_group(&failing_statuses, REPO, GROUP, &required())
        .expect_err("partial");
    assert!(error.contains("502"), "{error}");
}

fn queued_pr() -> ObservedPr {
    let mut pr = ready_pr();
    pr.fact.number = 406;
    pr.fact.queue_position = Some(1);
    pr
}

fn doomed_pass(mode: PoisonHold) -> StallPass {
    let pr = queued_pr();
    let verdict = merge_group_stall::judge(
        &vellum_406(),
        &required(),
        &BTreeMap::new(),
        None,
        at("2026-11-13T14:55:00Z"),
    );
    StallPass {
        mode,
        observed_required: required(),
        producers: BTreeMap::new(),
        entries: BTreeMap::from([(
            406,
            Entry {
                pr: 406,
                pr_head: pr.fact.head_sha.clone(),
                group_sha: GROUP.to_owned(),
                verdict,
                ahead: Vec::new(),
            },
        )]),
        other_doomed: BTreeMap::new(),
        unread: BTreeMap::new(),
        possible_culprits: Vec::new(),
        culprit_error: None,
        defect_fix: crate::app::merge_steward_cmd::defect_fix_removals::Reading::default(),
    }
}

struct FakeActs {
    reread: Result<(String, Option<(String, String)>), String>,
    dequeue: Result<Option<String>, merge_group_stall::DequeueError>,
    comment: Result<(), String>,
    dequeued: RefCell<u32>,
    comments: RefCell<Vec<String>>,
}

impl FakeActs {
    fn ok(head: &str) -> Self {
        Self {
            reread: Ok((
                head.to_owned(),
                Some(("entry-406".to_owned(), GROUP.to_owned())),
            )),
            dequeue: Ok(None),
            comment: Ok(()),
            dequeued: RefCell::new(0),
            comments: RefCell::default(),
        }
    }
}

impl Acts for FakeActs {
    fn reread(&self, _pr: &ObservedPr) -> Result<(String, Option<(String, String)>), String> {
        self.reread.clone()
    }
    fn save(&self, _ledger: &StewardLedger) -> Result<(), String> {
        Ok(())
    }
    fn dequeue(
        &self,
        _pr: &ObservedPr,
        _target: merge_group_stall::DequeueTarget<'_>,
        _reason: &str,
        _intent_id: &str,
        _ledger: &mut StewardLedger,
    ) -> Result<Option<String>, merge_group_stall::DequeueError> {
        *self.dequeued.borrow_mut() += 1;
        self.dequeue.clone()
    }
    fn comment(&self, _pr: u64, body: &str) -> Result<(), String> {
        self.comments.borrow_mut().push(body.to_owned());
        self.comment.clone()
    }
}

fn queued() -> StewardDecision {
    StewardDecision::Queued { position: 1 }
}

#[test]
fn under_on_the_doomed_entry_is_dequeued_once_with_one_comment() {
    let pr = queued_pr();
    let acts = FakeActs::ok(&pr.fact.head_sha);
    let mut ledger = StewardLedger::default();
    let pass = doomed_pass(PoisonHold::On);
    let report = merge_group_stall::decide(
        &pass,
        true,
        REPO,
        &pr,
        &queued(),
        &mut ledger,
        &acts,
        Utc::now(),
    )
    .expect("acts");
    assert_eq!(
        report.mutation.as_deref(),
        Some("doomed_group_dequeued:framework-trusted-verify:df1ddd39202e")
    );
    assert_eq!(report.error, None);
    assert_eq!(*acts.dequeued.borrow(), 1);
    let comments = acts.comments.borrow();
    assert_eq!(comments.len(), 1);
    assert!(
        comments[0].contains("`framework-trusted-verify`"),
        "{}",
        comments[0]
    );
    assert!(
        comments[0].contains("actions/runs/43437128609"),
        "{}",
        comments[0]
    );
    assert!(
        comments[0].contains("concluded `failure`"),
        "{}",
        comments[0]
    );
    drop(comments);
    // Once per (PR, group head).
    let again = merge_group_stall::decide(
        &pass,
        true,
        REPO,
        &pr,
        &queued(),
        &mut ledger,
        &acts,
        Utc::now(),
    )
    .expect("reports");
    assert!(
        again
            .mutation
            .as_deref()
            .is_some_and(|m| m.starts_with("doomed_group_dequeued:"))
    );
    assert_eq!(*acts.dequeued.borrow(), 1);
}

#[test]
fn under_dry_run_the_doomed_entry_is_reported_and_nothing_changes() {
    let pr = queued_pr();
    let acts = FakeActs::ok(&pr.fact.head_sha);
    let mut ledger = StewardLedger::default();
    let report = merge_group_stall::decide(
        &doomed_pass(PoisonHold::DryRun),
        true,
        REPO,
        &pr,
        &queued(),
        &mut ledger,
        &acts,
        Utc::now(),
    )
    .expect("reports");
    assert_eq!(
        report.mutation.as_deref(),
        Some("would_dequeue_doomed_group:framework-trusted-verify:df1ddd39202e")
    );
    assert_eq!(*acts.dequeued.borrow(), 0);
    assert!(acts.comments.borrow().is_empty());
    assert!(ledger.doomed_dequeues.is_empty());
    assert!(
        merge_group_stall::decide(
            &doomed_pass(PoisonHold::Off),
            true,
            REPO,
            &pr,
            &queued(),
            &mut ledger,
            &acts,
            Utc::now()
        )
        .is_none()
    );
}

#[test]
fn a_moved_head_or_group_or_a_failed_reread_never_dequeues_and_a_failure_retries() {
    let pr = queued_pr();
    let pass = doomed_pass(PoisonHold::On);
    let mut moved = FakeActs::ok(&"b".repeat(40));
    let mut ledger = StewardLedger::default();
    let report = merge_group_stall::decide(
        &pass,
        true,
        REPO,
        &pr,
        &queued(),
        &mut ledger,
        &moved,
        Utc::now(),
    )
    .expect("r");
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|e| e.starts_with("refused: head moved")),
        "{report:?}"
    );
    assert_eq!(*moved.dequeued.borrow(), 0);
    let mut ledger = StewardLedger::default();
    moved.reread = Ok((
        pr.fact.head_sha.clone(),
        Some(("entry-406".to_owned(), "c".repeat(40))),
    ));
    let report = merge_group_stall::decide(
        &pass,
        true,
        REPO,
        &pr,
        &queued(),
        &mut ledger,
        &moved,
        Utc::now(),
    )
    .expect("r");
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|e| e.starts_with("refused: merge group is now")),
        "{report:?}"
    );
    assert_eq!(*moved.dequeued.borrow(), 0);
    // A failed re-read is recorded as failed and the next pass tries again.
    let mut ledger = StewardLedger::default();
    let mut failing = FakeActs::ok(&pr.fact.head_sha);
    failing.reread = Err("HTTP 502".to_owned());
    merge_group_stall::decide(
        &pass,
        true,
        REPO,
        &pr,
        &queued(),
        &mut ledger,
        &failing,
        Utc::now(),
    )
    .expect("r");
    assert_eq!(*failing.dequeued.borrow(), 0);
    let ok = FakeActs::ok(&pr.fact.head_sha);
    let report = merge_group_stall::decide(
        &pass,
        true,
        REPO,
        &pr,
        &queued(),
        &mut ledger,
        &ok,
        Utc::now(),
    )
    .expect("r");
    assert!(
        report
            .mutation
            .as_deref()
            .is_some_and(|m| m.starts_with("doomed_group_dequeued")),
        "{report:?}"
    );
}

#[test]
fn a_failed_comment_is_reported_and_retried_once_posted() {
    let pr = queued_pr();
    let mut acts = FakeActs::ok(&pr.fact.head_sha);
    acts.comment = Err("HTTP 500".to_owned());
    let mut ledger = StewardLedger::default();
    let report = merge_group_stall::decide(
        &doomed_pass(PoisonHold::On),
        true,
        REPO,
        &pr,
        &queued(),
        &mut ledger,
        &acts,
        Utc::now(),
    )
    .expect("r");
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|e| e.contains("comment not posted")),
        "{report:?}"
    );
    let posted = RefCell::new(Vec::new());
    let lines = merge_group_stall::retry_comments(&mut ledger, REPO, &|pr, body| {
        posted.borrow_mut().push((pr, body.to_owned()));
        Ok(())
    });
    let posted = posted.into_inner();
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0].0, 406);
    // The retry posts the same detail as the first attempt: the context,
    // the failed run and its conclusion.
    assert_eq!(
        posted[0].1,
        acts.comments.borrow()[0],
        "the exact first comment"
    );
    assert!(
        posted[0].1.contains("`framework-trusted-verify`"),
        "{}",
        posted[0].1
    );
    assert!(
        posted[0].1.contains("actions/runs/43437128609"),
        "{}",
        posted[0].1
    );
    assert!(
        posted[0].1.contains("concluded `failure`"),
        "{}",
        posted[0].1
    );
    assert!(lines[0].contains("comment posted on retry"), "{lines:?}");
    assert!(
        merge_group_stall::retry_comments(&mut ledger, REPO, &|_, _| panic!("once")).is_empty()
    );
}

#[test]
fn a_stalled_row_reads_merge_group_stalled_and_reports_a_line() {
    let pass = doomed_pass(PoisonHold::DryRun);
    let mut reports = vec![PrReport {
        number: 406,
        head_sha: queued_pr().fact.head_sha,
        decision: queued(),
        mutation: None,
        error: None,
        blocked: crate::app::merge_steward_cmd::blocked_on::Stall {
            blocked_on: "queued".to_owned(),
            ..Default::default()
        },
        required_checks: Vec::new(),
    }];
    merge_group_stall::annotate(&pass, &mut reports);
    assert_eq!(
        reports[0].blocked.blocked_on,
        "merge_group_stalled:framework-trusted-verify"
    );
    assert!(
        reports[0]
            .blocked
            .blocked_detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("doomed: run 43437128609"))
    );
    let lines = pass.lines();
    assert!(
        lines[0].starts_with(
            "merge-group-stalled #406 group df1ddd39202e missing framework-trusted-verify"
        ),
        "{lines:?}"
    );
}

/// A queue entry whose group head has an active run gets only the light
/// reading (check runs and statuses, for a required context that already
/// failed), never the workflow-run listing the absent-context rules need;
/// under `off` it is not read at all.
#[test]
fn an_entry_with_an_active_run_gets_only_the_light_reading() {
    let mut observation = observation_for(queued_pr(), true);
    observation.merge_group_heads = BTreeMap::from([(406, GROUP.to_owned())]);
    observation.runs = vec![crate::merge_steward::StewardRun {
        id: 1,
        workflow_id: 1,
        run_attempt: 1,
        workflow: "Locked macOS GPU proof".to_owned(),
        head_sha: GROUP.to_owned(),
        head_branch: "gh-readonly-queue/main/pr-406-x".to_owned(),
        status: "in_progress".to_owned(),
        event: "merge_group".to_owned(),
        pull_request_number: None,
        created_at: "2026-11-13T13:49:00Z".to_owned(),
        jobs: Vec::new(),
    }];
    let pass = merge_group_stall::observe(
        &|argv: &[String]| Err(format!("no read expected: {}", argv.join(" "))),
        &observation,
        PoisonHold::Off,
        &BTreeMap::new(),
        Utc::now(),
    );
    assert!(
        pass.entries.is_empty() && pass.unread.is_empty(),
        "{pass:?}"
    );
    let lines = RefCell::new(Vec::new());
    let pass = merge_group_stall::observe(
        &|argv: &[String]| {
            let line = argv.join(" ");
            lines.borrow_mut().push(line.clone());
            if line.contains("/check-runs") {
                return Ok(serde_json::json!({"total_count": 1, "check_runs": [
                    {"id": 1, "name": "macos", "status": "in_progress", "conclusion": null, "app": {"id": ACTIONS}},
                ]})
                .to_string());
            }
            if line.contains("/statuses") {
                return Ok("[]".to_owned());
            }
            Err(format!("unexpected {line}"))
        },
        &observation,
        PoisonHold::On,
        &BTreeMap::new(),
        Utc::now(),
    );
    assert!(
        pass.entries.is_empty() && pass.unread.is_empty(),
        "{pass:?}"
    );
    let lines = lines.into_inner();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        !lines.iter().any(|line| line.contains("actions/runs")),
        "{lines:?}"
    );
}

/// `[merge_queue] dequeue_doomed_groups` defaults to dry-run on a merge-queue
/// base, `off` without one, and a typo never turns it on.
#[test]
fn the_mode_defaults_to_dry_run_and_a_typo_never_turns_it_on() {
    use crate::merge_steward::EjectionGuards;
    let none: toml::Table = toml::from_str("").expect("toml");
    assert_eq!(
        EjectionGuards::from_table(&none, true).dequeue_doomed_groups,
        PoisonHold::DryRun
    );
    assert_eq!(
        EjectionGuards::from_table(&none, false).dequeue_doomed_groups,
        PoisonHold::Off
    );
    let on: toml::Table =
        toml::from_str("[merge_queue]\ndequeue_doomed_groups = \"on\"\n").expect("toml");
    assert_eq!(
        EjectionGuards::from_table(&on, true).dequeue_doomed_groups,
        PoisonHold::On
    );
    let typo: toml::Table =
        toml::from_str("[merge_queue]\ndequeue_doomed_groups = \"onn\"\n").expect("toml");
    let guards = EjectionGuards::from_table(&typo, true);
    assert_eq!(guards.dequeue_doomed_groups, PoisonHold::DryRun);
    assert!(
        guards
            .dequeue_doomed_groups_error
            .as_deref()
            .is_some_and(|error| error.contains("merge_queue.dequeue_doomed_groups")),
        "{:?}",
        guards.dequeue_doomed_groups_error
    );
    assert_eq!(
        guards.read_error, None,
        "a typo here never degrades the other guards"
    );
}

/// A receipt with no recorded comment text is never retried with a generic
/// comment that would omit the context and the run.
#[test]
fn a_receipt_without_its_comment_text_is_not_retried_generically() {
    let mut ledger = StewardLedger::default();
    ledger.doomed_dequeues.insert(
        merge_group_stall::receipt_key(REPO, 406, GROUP),
        merge_group_stall::Receipt {
            dispatch_completed_at: None,
            at: "2026-11-13T17:05:03Z".to_owned(),
            outcome: "dequeued".to_owned(),
            commented: false,
            comment: None,
            context: None,
            reported: false,
            head: None,
            intent_id: None,
            entry_id: None,
        },
    );
    let lines = merge_group_stall::retry_comments(&mut ledger, REPO, &|_, _| {
        panic!("no generic comment is posted")
    });
    assert!(lines[0].contains("not recorded; not retried"), "{lines:?}");
}

/// A completed run on the group head in the census does not suppress the
/// reading: the doomed group is still found.
#[test]
fn a_completed_run_in_the_census_does_not_suppress_the_reading() {
    let mut observation = observation_for(queued_pr(), true);
    observation.repo = REPO.to_owned();
    observation.required_checks = required();
    observation.merge_group_heads = BTreeMap::from([(406, GROUP.to_owned())]);
    observation.runs = vec![crate::merge_steward::StewardRun {
        id: 43_437_128_609,
        workflow_id: 1,
        run_attempt: 1,
        workflow: "Framework trusted verify".to_owned(),
        head_sha: GROUP.to_owned(),
        head_branch: "gh-readonly-queue/main/pr-406-x".to_owned(),
        status: "completed".to_owned(),
        event: "merge_group".to_owned(),
        pull_request_number: None,
        created_at: "2026-11-13T13:49:00Z".to_owned(),
        jobs: Vec::new(),
    }];
    let reads = RefCell::new(0);
    let run_gh = |argv: &[String]| -> Result<String, String> {
        *reads.borrow_mut() += 1;
        let line = argv.join(" ");
        if line.contains("actions/runs?head_sha=") {
            return Ok(serde_json::json!({"total_count": 2, "workflow_runs": [
                {"id": 43_437_128_575_u64, "name": "Release policy", "path": ".github/workflows/release-policy.yml",
                 "status": "completed", "conclusion": "success", "updated_at": "2026-11-13T13:51:39Z", "head_sha": GROUP,
                 "event": "merge_group", "check_suite_id": GROUP_SUITE},
                {"id": 43_437_128_609_u64, "name": "Framework trusted verify", "path": ".github/workflows/framework-trusted-verify.yml",
                 "status": "completed", "conclusion": "failure", "updated_at": "2026-11-13T13:50:16Z", "head_sha": GROUP,
                 "event": "merge_group", "check_suite_id": GROUP_SUITE + 1,
                 "html_url": "https://github.com/Generous-Corp/vellum/actions/runs/43437128609"},
            ]}).to_string());
        }
        if line.contains("/check-runs") {
            return Ok(serde_json::json!({"total_count": 1, "check_runs": [
                {"id": 1, "name": "release-policy", "app": {"id": ACTIONS}, "check_suite": {"id": GROUP_SUITE},
                 "status": "completed", "conclusion": "success", "completed_at": "2026-11-13T13:51:39Z"},
            ]})
            .to_string());
        }
        if line.contains("/statuses") {
            return Ok(serde_json::json!([
                {"id": 1, "context": "release-path-review", "state": "success", "creator": {"login": "github-actions[bot]", "id": 41_898_282}},
            ]).to_string());
        }
        Err(format!("unexpected {line}"))
    };
    let pass = merge_group_stall::observe(
        &run_gh,
        &observation,
        PoisonHold::On,
        &BTreeMap::new(),
        at("2026-11-13T14:00:00Z"),
    );
    assert_eq!(*reads.borrow(), 3, "the group is read");
    let entry = pass.stalled(406).expect("found");
    assert!(
        matches!(&entry.verdict, Verdict::Stalled { doomed: Some(failed), .. } if failed.context == "framework-trusted-verify"),
        "{:?}",
        entry.verdict
    );
}

/// A `push` run still going on the queue head in the census can still post a
/// required context: the reading is deferred and nothing is decided, even
/// though the group's own producer failed.
#[test]
fn another_events_active_run_in_the_census_defers_the_reading() {
    let mut observation = observation_for(queued_pr(), true);
    observation.repo = REPO.to_owned();
    observation.required_checks = required();
    observation.merge_group_heads = BTreeMap::from([(406, GROUP.to_owned())]);
    observation.runs = vec![crate::merge_steward::StewardRun {
        id: 43_437_128_609,
        workflow_id: 1,
        run_attempt: 1,
        workflow: "Framework trusted verify".to_owned(),
        head_sha: GROUP.to_owned(),
        head_branch: "gh-readonly-queue/main/pr-406-x".to_owned(),
        status: "in_progress".to_owned(),
        event: "push".to_owned(),
        pull_request_number: None,
        created_at: "2026-11-13T13:49:00Z".to_owned(),
        jobs: Vec::new(),
    }];
    let reads = RefCell::new(0);
    let run_gh = |argv: &[String]| -> Result<String, String> {
        *reads.borrow_mut() += 1;
        let line = argv.join(" ");
        if line.contains("actions/runs?head_sha=") {
            return Ok(serde_json::json!({"total_count": 2, "workflow_runs": [
                {"id": 43_437_128_575_u64, "name": "Release policy", "path": ".github/workflows/release-policy.yml",
                 "status": "completed", "conclusion": "success", "updated_at": "2026-11-13T13:51:39Z", "head_sha": GROUP,
                 "event": "merge_group", "check_suite_id": GROUP_SUITE},
                {"id": 43_437_128_609_u64, "name": "Framework trusted verify", "path": ".github/workflows/framework-trusted-verify.yml",
                 "status": "completed", "conclusion": "failure", "updated_at": "2026-11-13T13:50:16Z", "head_sha": GROUP,
                 "event": "merge_group", "check_suite_id": GROUP_SUITE + 1,
                 "html_url": "https://github.com/Generous-Corp/vellum/actions/runs/43437128609"},
            ]}).to_string());
        }
        if line.contains("/check-runs") {
            return Ok(serde_json::json!({"total_count": 1, "check_runs": [
                {"id": 1, "name": "release-policy", "app": {"id": ACTIONS}, "check_suite": {"id": GROUP_SUITE}},
            ]})
            .to_string());
        }
        if line.contains("/statuses") {
            return Ok(serde_json::json!([
                {"id": 1, "context": "release-path-review", "state": "success", "creator": {"login": "github-actions[bot]", "id": 41_898_282}},
            ]).to_string());
        }
        Err(format!("unexpected {line}"))
    };
    let pass = merge_group_stall::observe(
        &run_gh,
        &observation,
        PoisonHold::On,
        &BTreeMap::new(),
        at("2026-11-13T14:00:00Z"),
    );
    assert_eq!(
        *reads.borrow(),
        2,
        "only the light reading: the absent-context rules are deferred"
    );
    assert!(pass.stalled(406).is_none(), "{:?}", pass.entries);
}

/// Pagination metadata must prove the page is complete: a missing or
/// non-numeric `total_count` refuses the reading for runs and check runs.
#[test]
fn missing_or_malformed_pagination_metadata_refuses_the_reading() {
    for runs_total in ["", r#""total_count": "2","#, r#""total_count": null,"#] {
        let runs = format!(r#"{{{runs_total} "workflow_runs": []}}"#);
        let reader = |argv: &[String]| -> Result<String, String> {
            let line = argv.join(" ");
            if line.contains("actions/runs?head_sha=") {
                return Ok(runs.clone());
            }
            Err(format!("unexpected {line}"))
        };
        let error =
            merge_group_stall::read_group(&reader, REPO, GROUP, &required()).expect_err("refused");
        assert!(error.contains("total_count"), "{runs_total}: {error}");
    }
    for checks_total in ["", r#""total_count": "1","#] {
        let checks = format!(r#"{{{checks_total} "check_runs": []}}"#);
        let reader = |argv: &[String]| -> Result<String, String> {
            let line = argv.join(" ");
            if line.contains("actions/runs?head_sha=") {
                return Ok(r#"{"total_count": 0, "workflow_runs": []}"#.to_owned());
            }
            if line.contains("/check-runs") {
                return Ok(checks.clone());
            }
            Err(format!("unexpected {line}"))
        };
        let error =
            merge_group_stall::read_group(&reader, REPO, GROUP, &required()).expect_err("refused");
        assert!(error.contains("total_count"), "{checks_total}: {error}");
    }
}

/// A group head's reads: workflow runs, check-run pages (by page number),
/// and statuses. A page missing from `check_pages` answers HTTP 502.
fn group_reader(
    runs: serde_json::Value,
    check_pages: Vec<serde_json::Value>,
) -> impl Fn(&[String]) -> Result<String, String> {
    move |argv: &[String]| -> Result<String, String> {
        let line = argv.join(" ");
        if line.contains("actions/runs?head_sha=") {
            return Ok(runs.to_string());
        }
        if line.contains("/check-runs") {
            let page = line
                .split(['?', '&'])
                .find_map(|part| part.strip_prefix("page="))
                .and_then(|page| page.parse::<usize>().ok())
                .unwrap_or(1);
            return check_pages
                .get(page - 1)
                .map(ToString::to_string)
                .ok_or_else(|| format!("HTTP 502 {line}"));
        }
        if line.contains("/statuses") {
            return Ok(serde_json::json!([
                {"id": 1, "context": "release-path-review", "state": "success", "creator": {"login": "github-actions[bot]", "id": 41_898_282}},
            ])
            .to_string());
        }
        Err(format!("unexpected {line}"))
    }
}

fn workflow_run(
    id: u64,
    name: &str,
    file: &str,
    event: &str,
    suite: u64,
    conclusion: &str,
) -> serde_json::Value {
    serde_json::json!({
        "id": id, "name": name, "path": format!(".github/workflows/{file}"),
        "status": "completed", "conclusion": conclusion, "updated_at": "2026-11-13T13:51:39Z",
        "head_sha": GROUP, "event": event, "check_suite_id": suite,
        "html_url": format!("https://github.com/{REPO}/actions/runs/{id}"),
    })
}

fn check_run(id: u64, name: &str, suite: u64) -> serde_json::Value {
    serde_json::json!({
        "id": id, "name": name, "status": "completed", "conclusion": "success",
        "app": {"id": ACTIONS, "slug": "github-actions"}, "check_suite": {"id": suite},
    })
}

fn judge_read(reader: &dyn Fn(&[String]) -> Result<String, String>) -> Verdict {
    let facts = merge_group_stall::read_group(reader, REPO, GROUP, &required()).expect("read");
    merge_group_stall::judge(
        &facts,
        &required(),
        &BTreeMap::new(),
        None,
        at("2026-11-13T14:00:00Z"),
    )
}

/// After the group merged, its head is the base tip and a `push` run on it
/// fails "Framework trusted verify". That run is not the group's: it must
/// not doom the group (and so dequeue a good entry).
#[test]
fn a_merged_heads_failing_push_run_does_not_doom_the_group() {
    let runs = serde_json::json!({"total_count": 2, "workflow_runs": [
        workflow_run(10, "Release policy", "release-policy.yml", "merge_group", GROUP_SUITE, "success"),
        workflow_run(20, "Framework trusted verify", "framework-trusted-verify.yml", "push", PUSH_SUITE, "failure"),
    ]});
    let checks = serde_json::json!({"total_count": 1, "check_runs": [
        check_run(1, "release-policy", GROUP_SUITE),
    ]});
    let verdict = judge_read(&group_reader(runs, vec![checks]));
    assert!(
        matches!(
            &verdict,
            Verdict::Stalled { doomed: None, .. } | Verdict::Watching { .. }
        ),
        "{verdict:?}"
    );
}

/// GitHub satisfies a required check by commit, context and app, not by
/// event. A `push` run's check run of the required name, from the rule's app,
/// on the queue head makes the context present: the group is not doomed
/// even though its own `merge_group` producer failed.
#[test]
fn another_events_check_run_of_the_required_name_makes_the_context_present() {
    let runs = serde_json::json!({"total_count": 3, "workflow_runs": [
        workflow_run(10, "Release policy", "release-policy.yml", "merge_group", GROUP_SUITE, "success"),
        workflow_run(11, "Framework trusted verify", "framework-trusted-verify.yml", "merge_group", GROUP_SUITE + 1, "failure"),
        workflow_run(20, "Framework trusted verify", "framework-trusted-verify.yml", "push", PUSH_SUITE, "success"),
    ]});
    let checks = serde_json::json!({"total_count": 2, "check_runs": [
        check_run(30, "framework-trusted-verify", PUSH_SUITE),
        check_run(1, "release-policy", GROUP_SUITE),
    ]});
    let verdict = judge_read(&group_reader(runs, vec![checks]));
    assert_eq!(verdict, Verdict::Complete);
}

/// A failed attempt of a workflow followed by a newer run of the same
/// workflow is not the workflow's answer: the group is not doomed by it.
#[test]
fn a_failed_run_superseded_by_a_newer_run_of_the_same_workflow_does_not_doom() {
    let runs = serde_json::json!({"total_count": 3, "workflow_runs": [
        workflow_run(10, "Release policy", "release-policy.yml", "merge_group", GROUP_SUITE, "success"),
        workflow_run(11, "Framework trusted verify", "framework-trusted-verify.yml", "merge_group", GROUP_SUITE + 1, "failure"),
        workflow_run(12, "Framework trusted verify", "framework-trusted-verify.yml", "merge_group", GROUP_SUITE + 2, "success"),
    ]});
    let checks = serde_json::json!({"total_count": 1, "check_runs": [
        check_run(1, "release-policy", GROUP_SUITE),
    ]});
    let verdict = judge_read(&group_reader(runs, vec![checks]));
    assert!(
        matches!(
            &verdict,
            Verdict::Stalled { doomed: None, .. } | Verdict::Watching { .. }
        ),
        "{verdict:?}"
    );
}

/// A merged head carries more than 100 check runs; the group's own run on
/// page two is still read, and the context is present.
#[test]
fn check_runs_past_the_first_page_of_100_are_read() {
    let runs = serde_json::json!({"total_count": 2, "workflow_runs": [
        workflow_run(10, "Release policy", "release-policy.yml", "merge_group", GROUP_SUITE, "success"),
        workflow_run(11, "Framework trusted verify", "framework-trusted-verify.yml", "merge_group", GROUP_SUITE + 1, "success"),
    ]});
    let mut first = (0..99_u64)
        .map(|index| check_run(1_000 + index, "push-only", PUSH_SUITE))
        .collect::<Vec<_>>();
    first.push(check_run(1, "release-policy", GROUP_SUITE));
    let page_one = serde_json::json!({"total_count": 101, "check_runs": first});
    let page_two = serde_json::json!({"total_count": 101, "check_runs": [
        check_run(2, "framework-trusted-verify", GROUP_SUITE + 1),
    ]});
    let verdict = judge_read(&group_reader(runs, vec![page_one, page_two]));
    assert_eq!(verdict, Verdict::Complete);
}

/// An unreadable second page, or a required-context check run that cannot
/// be placed in a suite, leaves the group unread: nothing is decided.
#[test]
fn an_unreadable_page_or_unplaceable_row_leaves_the_group_unread() {
    let runs = serde_json::json!({"total_count": 1, "workflow_runs": [
        workflow_run(10, "Release policy", "release-policy.yml", "merge_group", GROUP_SUITE, "success"),
    ]});
    let full = (0..100_u64)
        .map(|index| check_run(1_000 + index, "push-only", PUSH_SUITE))
        .collect::<Vec<_>>();
    let page_one = serde_json::json!({"total_count": 101, "check_runs": full});
    let reader = group_reader(runs.clone(), vec![page_one]);
    let error =
        merge_group_stall::read_group(&reader, REPO, GROUP, &required()).expect_err("unread");
    assert!(error.contains("502"), "{error}");

    let suiteless = serde_json::json!({"total_count": 1, "check_runs": [
        {"id": 5, "name": "framework-trusted-verify", "app": {"id": ACTIONS}},
    ]});
    let reader = group_reader(runs, vec![suiteless]);
    let error =
        merge_group_stall::read_group(&reader, REPO, GROUP, &required()).expect_err("unread");
    assert!(error.contains("framework-trusted-verify"), "{error}");
}

/// A failed producer followed by a newer run of the same workflow that was
/// cancelled: the cancelled run posts nothing, so the group is still doomed.
#[test]
fn a_failed_run_followed_by_a_cancelled_run_still_dooms() {
    let runs = serde_json::json!({"total_count": 3, "workflow_runs": [
        workflow_run(10, "Release policy", "release-policy.yml", "merge_group", GROUP_SUITE, "success"),
        workflow_run(11, "Framework trusted verify", "framework-trusted-verify.yml", "merge_group", GROUP_SUITE + 1, "failure"),
        workflow_run(12, "Framework trusted verify", "framework-trusted-verify.yml", "merge_group", GROUP_SUITE + 2, "cancelled"),
    ]});
    let checks = serde_json::json!({"total_count": 1, "check_runs": [
        check_run(1, "release-policy", GROUP_SUITE),
    ]});
    let verdict = judge_read(&group_reader(runs, vec![checks]));
    assert!(
        matches!(&verdict, Verdict::Stalled { doomed: Some(failed), .. } if failed.run_id == 11),
        "{verdict:?}"
    );
}

/// A check run of another event still going on the head (its workflow run
/// not in the census yet) can still post a required context: `Running`.
#[test]
fn another_events_check_run_still_going_is_running_not_doomed() {
    let runs = serde_json::json!({"total_count": 2, "workflow_runs": [
        workflow_run(10, "Release policy", "release-policy.yml", "merge_group", GROUP_SUITE, "success"),
        workflow_run(11, "Framework trusted verify", "framework-trusted-verify.yml", "merge_group", GROUP_SUITE + 1, "failure"),
    ]});
    let mut going = check_run(30, "build", PUSH_SUITE);
    going["status"] = serde_json::json!("in_progress");
    going["conclusion"] = serde_json::Value::Null;
    let checks = serde_json::json!({"total_count": 2, "check_runs": [
        going,
        check_run(1, "release-policy", GROUP_SUITE),
    ]});
    let verdict = judge_read(&group_reader(runs, vec![checks]));
    assert_eq!(verdict, Verdict::Running);
}

/// A run of the group without a readable check suite leaves the group
/// unread: the reading cannot tell the group's check runs from anything
/// else's.
#[test]
fn a_group_run_without_a_check_suite_leaves_the_group_unread() {
    let checks = serde_json::json!({"total_count": 1, "check_runs": [
        check_run(1, "release-policy", GROUP_SUITE),
    ]});
    let mut suiteless = workflow_run(
        11,
        "Framework trusted verify",
        "framework-trusted-verify.yml",
        "merge_group",
        GROUP_SUITE,
        "failure",
    );
    suiteless
        .as_object_mut()
        .expect("object")
        .remove("check_suite_id");
    let runs = serde_json::json!({"total_count": 2, "workflow_runs": [
        workflow_run(10, "Release policy", "release-policy.yml", "merge_group", GROUP_SUITE, "success"),
        suiteless,
    ]});
    let reader = group_reader(runs, vec![checks]);
    let error =
        merge_group_stall::read_group(&reader, REPO, GROUP, &required()).expect_err("unread");
    assert!(error.contains("check_suite_id"), "{error}");
}

/// A group whose workflows never started: no `merge_group` run on the head.
/// Nothing can be doomed (no producer ran), but once the entry has waited
/// [`merge_group_stall::STALL_MINUTES`] since it was enqueued it is reported
/// with the stall token, so the scheduling loop and drain watch still see it.
#[test]
fn a_group_whose_workflows_never_started_is_reported_after_the_wait_and_never_doomed() {
    let checks = serde_json::json!({"total_count": 1, "check_runs": [
        check_run(1, "release-policy", PUSH_SUITE),
    ]});
    let none = serde_json::json!({"total_count": 0, "workflow_runs": []});
    let reader = group_reader(none, vec![checks]);
    let facts = merge_group_stall::read_group(&reader, REPO, GROUP, &required()).expect("read");
    let enqueued = at("2026-11-13T13:00:00Z");
    let early = merge_group_stall::judge(
        &facts,
        &required(),
        &BTreeMap::new(),
        Some(enqueued),
        at("2026-11-13T13:20:00Z"),
    );
    assert!(matches!(early, Verdict::Watching { .. }), "{early:?}");
    let late = merge_group_stall::judge(
        &facts,
        &required(),
        &BTreeMap::new(),
        Some(enqueued),
        at("2026-11-13T13:31:00Z"),
    );
    assert_eq!(
        late,
        Verdict::NeverStarted {
            missing: vec!["framework-trusted-verify".to_owned()],
            since: Some(enqueued),
        }
    );
    let mut pass = StallPass {
        mode: PoisonHold::On,
        ..StallPass::default()
    };
    pass.entries.insert(
        406,
        Entry {
            pr: 406,
            pr_head: queued_pr().fact.head_sha,
            group_sha: GROUP.to_owned(),
            verdict: late,
            ahead: Vec::new(),
        },
    );
    assert!(pass.stalled(406).is_none(), "never doomed, never dequeued");
    let mut reports = vec![PrReport {
        number: 406,
        head_sha: queued_pr().fact.head_sha,
        decision: queued(),
        mutation: None,
        error: None,
        blocked: crate::app::merge_steward_cmd::blocked_on::Stall {
            blocked_on: "queued".to_owned(),
            ..Default::default()
        },
        required_checks: Vec::new(),
    }];
    merge_group_stall::annotate(&pass, &mut reports);
    // Its own token, never the stall token: the scheduling loop turns a
    // stall into a defect-fix dequeue, and this group's head did nothing.
    assert_eq!(
        reports[0].blocked.blocked_on,
        "merge_group_never_started:framework-trusted-verify"
    );
    let state = crate::app::merge_steward_cmd::scheduling_loop::state_for(
        &reports[0].blocked.blocked_on,
        &queued(),
        false,
    )
    .expect("covered by the loop");
    assert_eq!(
        state,
        crate::app::merge_steward_cmd::scheduling_loop::LoopState::GroupNeverStarted
    );
    let action = crate::app::merge_steward_cmd::scheduling_loop::row(state).action;
    assert!(
        action.starts_with("check runners and the workflow trigger"),
        "{action}"
    );
    assert!(!action.starts_with("dequeue"), "{action}");
    let lines = pass.lines();
    assert!(
        lines[0].starts_with("merge-group-never-started #406 group df1ddd39202e"),
        "{lines:?}"
    );
}

/// A run with neither a workflow path nor a name has no key, so no newer run
/// can supersede it, even one that succeeded.
#[test]
fn a_run_without_a_workflow_key_is_never_superseded() {
    let keyless = |id: u64, conclusion: &str| GroupRun {
        id,
        attempt: Some(1),
        suite_id: None,
        workflow_id: None,
        name: String::new(),
        path: String::new(),
        status: "completed".to_owned(),
        conclusion: Some(conclusion.to_owned()),
        updated_at: Some(at("2026-11-13T13:50:00Z")),
        url: None,
    };
    let facts = GroupFacts {
        runs: vec![keyless(11, "failure"), keyless(12, "success")],
        ..GroupFacts::default()
    };
    // Policy names the (empty) file as the context's producer, so the
    // keyless failed run is the failed producer.
    let producers = BTreeMap::from([("framework-trusted-verify".to_owned(), String::new())]);
    let verdict = merge_group_stall::judge(
        &facts,
        &required(),
        &producers,
        None,
        at("2026-11-13T14:00:00Z"),
    );
    assert!(
        matches!(&verdict, Verdict::Stalled { doomed: Some(failed), .. } if failed.run_id == 11),
        "{verdict:?}"
    );
}

/// [`FakeActs`] on a host where a clamp was written after the pass started.
struct ClampedActs(FakeActs);

impl Acts for ClampedActs {
    fn reread(&self, pr: &ObservedPr) -> Result<(String, Option<(String, String)>), String> {
        self.0.reread(pr)
    }
    fn save(&self, ledger: &StewardLedger) -> Result<(), String> {
        self.0.save(ledger)
    }
    fn dequeue(
        &self,
        pr: &ObservedPr,
        target: merge_group_stall::DequeueTarget<'_>,
        reason: &str,
        intent_id: &str,
        ledger: &mut StewardLedger,
    ) -> Result<Option<String>, merge_group_stall::DequeueError> {
        self.0.dequeue(pr, target, reason, intent_id, ledger)
    }
    fn comment(&self, pr: u64, body: &str) -> Result<(), String> {
        self.0.comment(pr, body)
    }
    fn clamped(&self) -> Option<String> {
        Some("off clamp written mid-pass".to_owned())
    }
}

/// A clamp re-read right before the dequeue stops it, and records nothing,
/// so a later pass decides again.
#[test]
fn a_clamp_re_read_before_the_dequeue_stops_it() {
    let pr = queued_pr();
    let acts = ClampedActs(FakeActs::ok(&pr.fact.head_sha));
    let mut ledger = StewardLedger::default();
    let report = merge_group_stall::decide(
        &doomed_pass(PoisonHold::On),
        true,
        REPO,
        &pr,
        &queued(),
        &mut ledger,
        &acts,
        Utc::now(),
    )
    .expect("report");
    assert_eq!(*acts.0.dequeued.borrow(), 0);
    assert!(
        report
            .mutation
            .as_deref()
            .is_some_and(|mutation| mutation.ends_with(":autonomy_clamp")),
        "{report:?}"
    );
    assert!(ledger.doomed_dequeues.is_empty());
}
