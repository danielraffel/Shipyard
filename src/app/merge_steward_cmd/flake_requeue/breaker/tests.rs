use std::cell::RefCell;

use chrono::{DateTime, Duration, Utc};

use super::*;
use crate::environment_requeue::{SignatureHit, StepEvidence};

const REPO: &str = "owner/repo";
const SIG: &str = "macos: MidiTest";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-01T12:00:00Z")
        .expect("now")
        .with_timezone(&Utc)
}

fn ago(minutes: i64) -> String {
    (now() - Duration::minutes(minutes)).to_rfc3339()
}

fn alert(pr: u64, head: &str, at: &str) -> Alert {
    Alert {
        key: key(REPO, EJECTION, SIG),
        repo: REPO.to_owned(),
        kind: EJECTION.to_owned(),
        signature: SIG.to_owned(),
        pr,
        head: head.to_owned(),
        at: at.to_owned(),
    }
}

/// Record `alerts` and return the rule the breaker opened with, if any.
fn opened(alerts: &[Alert]) -> Option<String> {
    let mut state = State::default();
    for one in alerts {
        record(&mut state, one.clone(), now()).expect("counted");
    }
    state.tripped.get(&key(REPO, EJECTION, SIG)).and_then(|trip| trip.rule.clone())
}

const DAY: i64 = 24 * 60;

#[test]
fn three_ejections_within_24_hours_open_it_and_two_do_not() {
    // One pull request, so the distinct-PR rule cannot open it.
    assert_eq!(opened(&[alert(1, "a", &ago(10)), alert(1, "b", &ago(20))]), None);
    assert_eq!(
        opened(&[alert(1, "a", &ago(10)), alert(1, "b", &ago(20)), alert(1, "c", &ago(DAY))]),
        Some("3_in_24h".to_owned())
    );
    // One second past the window is outside it.
    assert_eq!(
        opened(&[
            alert(1, "a", &ago(10)),
            alert(1, "b", &ago(20)),
            alert(1, "c", &(now() - Duration::hours(24) - Duration::seconds(1)).to_rfc3339()),
        ]),
        None
    );
}

#[test]
fn five_ejections_within_7_days_open_it_and_four_do_not() {
    // Two days apart, so no 24 hours holds three.
    let spread = |count: i64| {
        (0..count)
            .map(|index| alert(1, &format!("h{index}"), &ago(index * 2 * DAY / 3 + 1)))
            .collect::<Vec<_>>()
    };
    // 2/3 of a day apart: any 24 hours holds at most two.
    assert_eq!(opened(&spread(4)), None);
    assert_eq!(opened(&spread(5)), Some("5_in_7d".to_owned()));
    let mut edge = spread(4);
    edge.push(alert(1, "edge", &ago(7 * DAY)));
    assert_eq!(opened(&edge), Some("5_in_7d".to_owned()));
    let mut outside = spread(4);
    outside.push(alert(
        1,
        "old",
        &(now() - Duration::days(7) - Duration::seconds(1)).to_rfc3339(),
    ));
    assert_eq!(opened(&outside), None);
}

#[test]
fn three_distinct_prs_within_7_days_open_it_and_two_do_not() {
    assert_eq!(opened(&[alert(1, "a", &ago(1)), alert(2, "b", &ago(3 * DAY))]), None);
    assert_eq!(
        opened(&[
            alert(1, "a", &ago(1)),
            alert(2, "b", &ago(3 * DAY)),
            alert(3, "c", &ago(6 * DAY)),
        ]),
        Some("3_prs_in_7d".to_owned())
    );
    assert_eq!(
        opened(&[
            alert(1, "a", &ago(1)),
            alert(2, "b", &ago(3 * DAY)),
            alert(3, "c", &(now() - Duration::days(7) - Duration::seconds(1)).to_rfc3339()),
        ]),
        None
    );
}

#[test]
fn the_same_ejection_read_on_every_pass_counts_once() {
    let one = alert(1, "a", &ago(10));
    assert_eq!(opened(&[one.clone(), one.clone(), one]), None);
}

#[test]
fn a_future_dated_ejection_is_refused_and_cannot_pin_it_open() {
    let mut state = State::default();
    let ahead = (now() + Duration::hours(1)).to_rfc3339();
    assert!(record(&mut state, alert(1, "a", &ahead), now()).is_err());
    assert!(state.alerts.is_empty());
    // Within the skew it counts, and prune keeps it.
    let near = (now() + Duration::minutes(SKEW_MINUTES - 1)).to_rfc3339();
    record(&mut state, alert(1, "b", &near), now()).expect("counted");
    prune(&mut state, now());
    assert_eq!(state.alerts.len(), 1);
    // A stored future alert (from an older binary) is pruned and not counted.
    state.alerts.push(alert(2, "c", &ahead));
    state.alerts.push(alert(3, "d", &ahead));
    assert_eq!(rule(&state, &key(REPO, EJECTION, SIG), now()), None);
    prune(&mut state, now());
    assert_eq!(state.alerts.len(), 1);
}

#[test]
fn an_open_breaker_keeps_its_opened_time() {
    let mut state = State::default();
    for (index, head) in ["a", "b", "c"].iter().enumerate() {
        record(&mut state, alert(1, head, &ago(index as i64 * 10 + 1)), now()).expect("counted");
    }
    let opened = state.tripped[&key(REPO, EJECTION, SIG)].at.clone();
    record(&mut state, alert(1, "d", &ago(0)), now() + Duration::hours(1)).expect("counted");
    assert_eq!(state.tripped[&key(REPO, EJECTION, SIG)].at, opened);
}

#[test]
fn keys_cannot_collide_with_flake_keys_and_markers_need_the_breaker_shape() {
    let flake = super::super::issue_key(REPO, SIG);
    let breaker = key(REPO, EJECTION, SIG);
    assert_eq!(flake.split('|').count(), 2);
    assert_eq!(breaker.split('|').count(), 3);
    assert!(breaker.ends_with(flake.rsplit('|').next().expect("digest")));
    let body = |key: &str| format!("text\n\n{ISSUE_MARKER}{key} -->");
    assert_eq!(marker_on_last_line(&body(&breaker)), Some(breaker.as_str()));
    assert_eq!(marker_on_last_line(&body(&flake)), None);
    assert_eq!(
        marker_on_last_line(&format!("{ISSUE_MARKER}{breaker} -->\nquoted later")),
        None
    );
}

fn step(check: &str, tests: &[&str], reading: StepReading) -> StepEvidence {
    StepEvidence {
        check: check.to_owned(),
        job_id: 1,
        step: "Test".to_owned(),
        reading,
        infra: None,
        failed_tests: tests.iter().map(|test| (*test).to_owned()).collect(),
    }
}

fn verdict(evidence: Vec<StepEvidence>) -> EnvironmentRequeue {
    EnvironmentRequeue {
        allowed: true,
        reason: "r".to_owned(),
        class: None,
        merge_group_commit: Some("g".to_owned()),
        evidence,
        attribution: Vec::new(),
    }
}

#[test]
fn the_signature_names_tests_or_the_printed_environment_signature() {
    let hit = SignatureHit {
        signature: "ECONNRESET".to_owned(),
        line: "x".to_owned(),
    };
    assert_eq!(
        signature(&verdict(vec![
            step("macos", &["B", "A"], StepReading::NoSignature),
            step("linux", &[], StepReading::Environment(hit.clone())),
        ])),
        Some("linux: environment ECONNRESET + macos: A, B".to_owned())
    );
    assert_eq!(
        signature(&verdict(vec![step("macos", &[], StepReading::NoSignature)])),
        None
    );
    assert_eq!(signature(&verdict(Vec::new())), None);
}

#[test]
fn record_ejection_reports_what_it_cannot_count() {
    let mut state = State::default();
    let tests = verdict(vec![step("macos", &["MidiTest"], StepReading::NoSignature)]);
    let counted = record_ejection(&mut state, REPO, 1, "AA", None, Some(&tests), now());
    assert!(counted.is_err());
    assert_eq!(state.breaker_pass[0].outcome, "uncounted");
    let counted = record_ejection(&mut state, REPO, 1, "AA", Some(&ago(1)), Some(&tests), now());
    assert_eq!(counted, Ok(key(REPO, EJECTION, SIG)));
    assert_eq!(state.alerts[0].head, "aa");
    // No signature: not counted, not reported here (the consumer reports it).
    let none = verdict(vec![step("macos", &[], StepReading::NoSignature)]);
    assert!(record_ejection(&mut state, REPO, 2, "b", Some(&ago(1)), Some(&none), now()).is_err());
    assert_eq!(state.breaker_pass.len(), 1);
}

#[test]
fn the_shadow_consumer_reports_open_and_unread_breakers_only() {
    let mut state = State::default();
    let breaker = key(REPO, EJECTION, SIG);
    shadow_requeue(&mut state, REPO, 1, "a", &Ok(breaker.clone()));
    assert!(state.breaker_pass.is_empty());
    for head in ["a", "b", "c"] {
        record(&mut state, alert(1, head, &ago(1)), now()).expect("counted");
    }
    shadow_requeue(&mut state, REPO, 1, "c", &Ok(breaker));
    shadow_requeue(&mut state, REPO, 2, "d", &Err("unread".to_owned()));
    let outcomes = state
        .breaker_pass
        .iter()
        .map(|block| block.outcome)
        .collect::<Vec<_>>();
    assert_eq!(outcomes, ["would_block", "would_block_unread"]);
}

/// A fake `gh` for the breaker's issue.
struct FakeGh {
    calls: RefCell<Vec<String>>,
    issue: String,
    open: String,
}

impl FakeGh {
    fn run(&self, argv: &[String]) -> Result<String, String> {
        let line = argv.join(" ");
        self.calls.borrow_mut().push(line.clone());
        if line.contains("issues?state=open") {
            Ok(self.open.clone())
        } else if line == "api repos/owner/repo/issues/7" {
            Ok(self.issue.clone())
        } else if line.contains("--method POST") {
            Ok(r#"{"number":7}"#.to_owned())
        } else {
            Err(format!("unexpected: {line}"))
        }
    }
}

fn tripped() -> State {
    let mut state = State::default();
    for head in ["a", "b", "c"] {
        record(&mut state, alert(1, head, &ago(60)), now()).expect("counted");
    }
    state
}

#[test]
fn an_open_breaker_files_one_issue_and_closing_it_clears_the_breaker() {
    let mut state = tripped();
    let gh = FakeGh {
        calls: RefCell::default(),
        issue: r#"{"state":"open"}"#.to_owned(),
        open: String::new(),
    };
    let run = |argv: &[String]| gh.run(argv);
    // Not applying: reported, nothing filed.
    let status = finish(&run, REPO, &mut state, false, now());
    assert_eq!(status.open[0].issue_action, "would_file");
    assert_eq!(status.open[0].rule, "3_in_24h");
    assert!(gh.calls.borrow().is_empty());
    let status = finish(&run, REPO, &mut state, true, now());
    assert_eq!(status.open[0].issue_action, "opened");
    let body = gh.calls.borrow().last().cloned().expect("filed");
    assert!(body.ends_with(&format!("{ISSUE_MARKER}{} -->", key(REPO, EJECTION, SIG))));
    // Filed once: the next pass reads it.
    let status = finish(&run, REPO, &mut state, true, now());
    assert_eq!(status.open[0].issue_action, "open");
    let posts = gh
        .calls
        .borrow()
        .iter()
        .filter(|call| call.contains("--method POST"))
        .count();
    assert_eq!(posts, 1);
    // Closed: cleared, with its reason, and the old ejections stop counting.
    let closed = FakeGh {
        calls: RefCell::default(),
        issue: r#"{"state":"closed","closed_at":"2026-12-01T11:30:00Z","state_reason":"completed","closed_by":{"login":"owner"}}"#
            .to_owned(),
        open: String::new(),
    };
    let status = finish(&|argv: &[String]| closed.run(argv), REPO, &mut state, true, now());
    assert!(status.open.is_empty());
    assert_eq!(
        status.cleared,
        [format!(
            "{}: issue #7 closed by owner as completed",
            key(REPO, EJECTION, SIG)
        )]
    );
    assert!(state.tripped.is_empty());
    record(&mut state, alert(1, "a", &ago(60)), now()).expect("counted");
    assert!(state.tripped.is_empty(), "an ejection before the clear reopened it");
    // Three ejections after the clear reopen it.
    for head in ["d", "e", "f"] {
        record(&mut state, alert(1, head, &ago(10)), now()).expect("counted");
    }
    assert!(state.tripped.contains_key(&key(REPO, EJECTION, SIG)));
}

#[test]
fn an_issue_the_ledger_lost_is_found_by_its_marker_and_a_failed_write_waits() {
    let mut state = tripped();
    let marker = format!(
        r#"{{"number":5,"body":"x\n\n{ISSUE_MARKER}{} -->"}}"#,
        key(REPO, EJECTION, SIG)
    );
    let found = FakeGh {
        calls: RefCell::default(),
        issue: String::new(),
        open: marker,
    };
    let status = finish(&|argv: &[String]| found.run(argv), REPO, &mut state, true, now());
    assert_eq!(status.open[0].issue_action, "found");
    assert_eq!(status.open[0].issue, Some(5));
    let mut state = tripped();
    let refuse = |_: &[String]| -> Result<String, String> { Err("refused".to_owned()) };
    let status = finish(&refuse, REPO, &mut state, true, now());
    assert_eq!(status.open[0].issue_action, "failed");
    let status = finish(&refuse, REPO, &mut state, true, now() + Duration::hours(1));
    assert_eq!(status.open[0].issue_action, "retry_later");
}

#[test]
fn an_unreadable_issue_keeps_the_breaker_open() {
    let mut state = tripped();
    state.issues.insert(
        key(REPO, EJECTION, SIG),
        IssueRecord {
            number: 7,
            prs: vec![1],
            tripped: true,
            closed: false,
            at: ago(5),
            error: None,
        },
    );
    let gh = FakeGh {
        calls: RefCell::default(),
        issue: "not json".to_owned(),
        open: String::new(),
    };
    let status = finish(&|argv: &[String]| gh.run(argv), REPO, &mut state, true, now());
    assert_eq!(status.open[0].issue_action, "unread");
    assert!(state.tripped.contains_key(&key(REPO, EJECTION, SIG)));
}
