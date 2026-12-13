use std::cell::RefCell;

use chrono::{DateTime, Duration, Utc};

use super::*;
use crate::environment_requeue::{SignatureHit, StepEvidence};

const REPO: &str = "owner/repo";
const SIG: &str = "macos: MidiTest";

fn k() -> String {
    key(REPO, EJECTION, SIG)
}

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
        key: k(),
        signature: SIG.to_owned(),
        pr,
        head: head.to_owned(),
        at: at.to_owned(),
    }
}

/// Record one alert per `(pr, seconds ago)` (each on its own head) and
/// return the rule the breaker opened with, if any.
fn opened(alerts: &[(u64, i64)]) -> Option<String> {
    let mut state = State::default();
    for (index, (pr, secs)) in alerts.iter().enumerate() {
        let at = (now() - Duration::seconds(*secs)).to_rfc3339();
        record(&mut state, alert(*pr, &format!("h{index}"), &at), now()).expect("counted");
    }
    let trip = state.tripped.get(&k());
    trip.and_then(|trip| trip.rule.clone())
}

const H: i64 = 3600;
const D: i64 = 24 * H;

/// Each rule at n-1 (closed), at n (open), and with its oldest alert just
/// inside and just outside its window. One pull request isolates the count
/// rules from the distinct-PR rule; alerts 16 hours apart keep any 24 hours
/// under three.
#[test]
fn each_rule_opens_at_its_threshold_and_window_edge_only() {
    let short = Some("3_in_24h".to_owned());
    assert_eq!(opened(&[(1, 60), (1, 120)]), None);
    assert_eq!(opened(&[(1, 60), (1, 120), (1, D)]), short);
    assert_eq!(opened(&[(1, 60), (1, 120), (1, D + 1)]), None);
    let spread = [(1, 60), (1, 16 * H), (1, 32 * H), (1, 48 * H)];
    let long = Some("5_in_7d".to_owned());
    assert_eq!(opened(&spread), None);
    assert_eq!(opened(&[&spread[..], &[(1, 64 * H)]].concat()), long);
    assert_eq!(opened(&[&spread[..], &[(1, 7 * D)]].concat()), long);
    assert_eq!(opened(&[&spread[..], &[(1, 7 * D + 1)]].concat()), None);
    let prs = Some("3_prs_in_7d".to_owned());
    assert_eq!(opened(&[(1, 60), (2, 3 * D)]), None);
    assert_eq!(opened(&[(1, 60), (2, 3 * D), (3, 7 * D)]), prs);
    assert_eq!(opened(&[(1, 60), (2, 3 * D), (3, 7 * D + 1)]), None);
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
    assert_eq!(rule(&state, &k(), now()), None);
    prune(&mut state, now());
    assert_eq!(state.alerts.len(), 1);
}

#[test]
fn a_repeat_read_counts_once_and_an_open_breaker_keeps_its_opened_time() {
    let mut state = State::default();
    for head in ["a", "a", "a", "b", "c"] {
        record(&mut state, alert(1, head, &ago(10)), now()).expect("counted");
    }
    assert_eq!(state.alerts.len(), 3);
    let opened = state.tripped[&k()].at.clone();
    let later = now() + Duration::hours(1);
    record(&mut state, alert(1, "d", &ago(0)), later).expect("counted");
    assert_eq!(state.tripped[&k()].at, opened);
}

#[test]
fn keys_cannot_collide_with_flake_keys_and_markers_need_the_breaker_shape() {
    let flake = super::super::issue_key(REPO, SIG);
    let breaker = k();
    assert_eq!(flake.split('|').count(), 2);
    assert_eq!(breaker.split('|').count(), 3);
    assert!(breaker.ends_with(flake.rsplit('|').next().expect("digest")));
    let body = |key: &str| format!("text\n\n{ISSUE_MARKER}{key} -->");
    assert_eq!(marker_on_last_line(&body(&breaker)), Some(breaker.as_str()));
    assert_eq!(marker_on_last_line(&body(&flake)), None);
    assert_eq!(marker_on_last_line(&body(&format!("{breaker}|x"))), None);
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
        Some("linux: printed ECONNRESET + macos: A, B".to_owned())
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
    let counted = record_ejection(
        &mut state,
        REPO,
        1,
        "AA",
        Some(&ago(1)),
        Some(&tests),
        now(),
    );
    assert_eq!(counted, Ok(k()));
    assert_eq!(state.alerts[0].head, "aa");
    // No signature: not counted, not reported here (the consumer reports it).
    let none = verdict(vec![step("macos", &[], StepReading::NoSignature)]);
    assert!(record_ejection(&mut state, REPO, 2, "b", Some(&ago(1)), Some(&none), now()).is_err());
    assert_eq!(state.breaker_pass.len(), 1);
}

#[test]
fn the_shadow_consumer_reports_open_and_unread_breakers_only() {
    let mut state = State::default();
    let breaker = k();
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

fn fake(issue: &str, open: &str) -> FakeGh {
    FakeGh {
        calls: RefCell::default(),
        issue: issue.to_owned(),
        open: open.to_owned(),
    }
}

fn finish_with(gh: &FakeGh, state: &mut State, apply: bool) -> Status {
    finish(&|argv: &[String]| gh.run(argv), REPO, state, apply, now())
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
    let gh = fake(r#"{"state":"open"}"#, "");
    // Not applying: reported, nothing filed.
    let status = finish_with(&gh, &mut state, false);
    assert_eq!(status.open[0].issue_action, "would_file");
    assert_eq!(status.open[0].rule, "3_in_24h");
    assert!(gh.calls.borrow().is_empty());
    let status = finish_with(&gh, &mut state, true);
    assert_eq!(status.open[0].issue_action, "opened");
    let body = gh.calls.borrow().last().cloned().expect("filed");
    assert!(body.ends_with(&format!("{ISSUE_MARKER}{} -->", k())));
    // Filed once, and not read again within the hour.
    let calls = gh.calls.borrow().len();
    let status = finish_with(&gh, &mut state, true);
    assert_eq!(status.open[0].issue_action, "open");
    assert_eq!(gh.calls.borrow().len(), calls);
    // An hour on, an issue that cannot be read keeps the breaker open.
    let hour = now() + Duration::minutes(CLOSE_READ_MINUTES);
    let unread = fake("not json", "");
    let status = finish(
        &|argv: &[String]| unread.run(argv),
        REPO,
        &mut state,
        true,
        hour,
    );
    assert_eq!(status.open[0].issue_action, "unread");
    // Old trips with a rule survive the flake prune; only a close clears them.
    super::super::prune(&mut state, now() + Duration::days(40));
    assert!(state.tripped.contains_key(&k()));
    state.issues.get_mut(&k()).expect("issue").at = ago(CLOSE_READ_MINUTES);
    // Closed: cleared, with its reason, and the old ejections stop counting.
    let closed = fake(
        r#"{"state":"closed","closed_at":"2026-12-01T11:30:00Z","state_reason":"completed","closed_by":{"login":"owner"}}"#,
        "",
    );
    let status = finish_with(&closed, &mut state, true);
    assert!(status.open.is_empty());
    assert_eq!(
        status.cleared,
        [format!("{}: issue #7 closed by owner as completed", k())]
    );
    assert!(state.tripped.is_empty());
    record(&mut state, alert(1, "a", &ago(60)), now()).expect("counted");
    assert!(
        state.tripped.is_empty(),
        "an ejection before the clear reopened it"
    );
    // Three ejections after the clear reopen it.
    for head in ["d", "e", "f"] {
        record(&mut state, alert(1, head, &ago(10)), now()).expect("counted");
    }
    assert!(state.tripped.contains_key(&k()));
}

#[test]
fn an_issue_the_ledger_lost_is_found_by_its_marker_and_a_failed_write_waits() {
    let mut state = tripped();
    let marker = format!(r#"{{"number":5,"body":"x\n\n{ISSUE_MARKER}{} -->"}}"#, k());
    let status = finish_with(&fake("", &marker), &mut state, true);
    assert_eq!(status.open[0].issue_action, "found");
    assert_eq!(status.open[0].issue, Some(5));
    let mut state = tripped();
    let refuse = |_: &[String]| -> Result<String, String> { Err("refused".to_owned()) };
    let status = finish(&refuse, REPO, &mut state, true, now());
    assert_eq!(status.open[0].issue_action, "failed");
    let status = finish(&refuse, REPO, &mut state, true, now() + Duration::hours(1));
    assert_eq!(status.open[0].issue_action, "retry_later");
}
