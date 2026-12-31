use chrono::{DateTime, Duration, Utc};

use super::*;
use crate::environment_requeue::{SignatureHit, StepEvidence};

const REPO: &str = "owner/repo";
const SIG: &str = "macos: MidiTest";

fn k() -> String {
    key(REPO, EJECTION, SIG)
}

fn now() -> DateTime<Utc> {
    "2026-12-01T12:00:00Z".parse().expect("now")
}

fn ago(minutes: i64) -> String {
    (now() - Duration::minutes(minutes)).to_rfc3339()
}

fn alert(pr: u64, head: &str, at: &str) -> Alert {
    Alert {
        key: k(),
        signature: SIG.to_owned(),
        pr_scoped: false,
        pr,
        head: head.to_owned(),
        at: at.to_owned(),
        group: String::new(),
        members: Vec::new(),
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
    // At `now` it counts, and prune keeps it.
    record(&mut state, alert(1, "b", &ago(0)), now()).expect("counted");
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
fn an_ejection_dated_even_a_minute_ahead_cannot_open_a_breaker() {
    // Two real ejections, then a third dated one minute after `now`: it is
    // refused, and the breaker stays shut until a real third ejection.
    let mut state = State::default();
    for (pr, head) in [(1, "a"), (2, "b")] {
        record(&mut state, alert(pr, head, &ago(30)), now()).expect("counted");
    }
    let soon = (now() + Duration::minutes(1)).to_rfc3339();
    assert!(record(&mut state, alert(3, "c", &soon), now()).is_err());
    assert!(state.tripped.is_empty());
    // A stored one, if any, is not counted either.
    state.alerts.push(alert(3, "c", &soon));
    assert_eq!(rule(&state, &k(), now()), None);
    state.alerts.pop();
    record(&mut state, alert(3, "c", &ago(0)), now()).expect("counted");
    assert!(state.tripped.contains_key(&k()));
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
fn keys_cannot_collide_with_flake_keys() {
    let flake = super::super::issue_key(REPO, SIG);
    let breaker = k();
    assert!(breaker.ends_with(flake.rsplit('|').next().expect("digest")));
    assert_eq!(breaker.split('|').count(), 3, "owner/repo|ejection|digest");
    assert_eq!(flake.split('|').count(), 2);
}

fn step(check: &str, tests: &[&str], reading: StepReading) -> StepEvidence {
    StepEvidence {
        check: check.to_owned(),
        job_id: 1,
        step: "Test".to_owned(),
        reading,
        infra: None,
        failed_tests: tests.iter().map(|test| (*test).to_owned()).collect(),
        follow_on: false,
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
        Some("macos: step Test".to_owned())
    );
    assert_eq!(signature(&verdict(Vec::new())), None);
}

#[test]
fn a_signatureless_step_fallback_is_scoped_to_one_pull_request() {
    let fallback = EnvironmentRequeue {
        merge_group_commit: None,
        ..verdict(vec![step("macos", &[], StepReading::NoSignature)])
    };
    assert_eq!(signature(&fallback), Some("macos: step Test".to_owned()));

    let mut state = State::default();
    for head in ["a", "b", "c"] {
        eject(&mut state, FlakeMode::Shadow, 7, head, Some(1), &fallback)
            .expect("on")
            .expect("counted");
    }
    assert_eq!(state.tripped.len(), 1);

    let mut unrelated = State::default();
    for (pr, head) in [(1, "a"), (2, "b"), (3, "c")] {
        eject(
            &mut unrelated,
            FlakeMode::Shadow,
            pr,
            head,
            Some(1),
            &fallback,
        )
        .expect("on")
        .expect("counted");
    }
    assert!(unrelated.tripped.is_empty());

    // A tripped PR does not block another PR with the same fallback step, and
    // finish keeps the trip open.
    let mut shared = State::default();
    eject(&mut shared, FlakeMode::Shadow, 1, "z", Some(1), &fallback)
        .expect("on")
        .expect("counted");
    for head in ["a", "b", "c"] {
        eject(&mut shared, FlakeMode::Shadow, 7, head, Some(1), &fallback)
            .expect("on")
            .expect("counted");
    }
    assert_eq!(shared.tripped.len(), 1);
    assert!(shared.tripped.keys().all(|key| key.ends_with("|pr=7")));
    assert_eq!(finish("shadow", REPO, &mut shared, now()).cleared.len(), 0);
}

/// One ejection of `head` read at `at` (minutes ago) by the producer.
fn eject(
    state: &mut State,
    mode: FlakeMode,
    pr: u64,
    head: &str,
    at: Option<i64>,
    v: &EnvironmentRequeue,
) -> Option<Result<String, String>> {
    let at = at.map(ago);
    let unread = |_: &str| -> Result<Vec<u64>, String> { Err("unread".to_owned()) };
    record_ejection(
        mode,
        state,
        REPO,
        pr,
        head,
        at.as_deref(),
        Some(v),
        &unread,
        now(),
    )
}

#[test]
fn record_ejection_reports_what_it_cannot_count() {
    use FlakeMode::{Off, Shadow};
    let mut state = State::default();
    let tests = verdict(vec![step("macos", &["MidiTest"], StepReading::NoSignature)]);
    assert!(eject(&mut state, Shadow, 1, "AA", None, &tests).is_some_and(|c| c.is_err()));
    assert_eq!(state.breaker_pass[0].outcome, "uncounted");
    // Off counts and reports nothing.
    assert!(eject(&mut state, Off, 9, "f", Some(1), &tests).is_none());
    assert!(state.alerts.is_empty() && state.breaker_pass.len() == 1);
    assert_eq!(
        eject(&mut state, Shadow, 1, "AA", Some(1), &tests),
        Some(Ok(k()))
    );
    assert_eq!(state.alerts[0].head, "aa");
    // No test or environment signature: count the PR-scoped fallback.
    let none = verdict(vec![step("macos", &[], StepReading::NoSignature)]);
    assert!(eject(&mut state, Shadow, 2, "b", Some(1), &none).is_some_and(|c| c.is_ok()));
    assert_eq!(state.breaker_pass.len(), 3);
    // One merge group ejecting three heads is one alert; the canary counts
    // each ejection read.
    for (pr, head) in [(3, "c"), (4, "d"), (5, "e")] {
        eject(&mut state, Shadow, pr, head, Some(1), &tests)
            .expect("on")
            .expect("counted");
    }
    assert_eq!(state.alerts.len(), 2);
    assert!(state.tripped.is_empty());
    assert_eq!(finish("shadow", REPO, &mut state, now()).counted, 5);
}

/// Stacked groups P, P+Q and P+Q+R fail together: one failure. P's members
/// come from the flake class's sighting; Q and R (classifier-allowed, so the
/// flake class wrote none) are read by the breaker itself. A disjoint group,
/// the same pull request again, or the chain an hour apart, is another.
#[test]
fn stacked_merge_groups_count_once_and_disjoint_ones_apart() {
    let mut state = State::default();
    let tests = verdict(vec![step("macos", &["MidiTest"], StepReading::NoSignature)]);
    let mut eject_in = |pr: u64, members: &[u64], minutes: i64, sighted: bool| {
        let group = format!("g{pr}{minutes}");
        if sighted {
            state.sightings.push(super::super::Sighting {
                repo: REPO.to_owned(),
                pr,
                head: "h".to_owned(),
                signature: super::super::Signature {
                    text: SIG.to_owned(),
                    checks: vec![],
                    tests: vec![],
                },
                merge_group: group.clone(),
                at: ago(minutes),
                seen_epoch: 0,
                members: Some(members.to_vec()),
            });
        }
        let v = EnvironmentRequeue {
            merge_group_commit: Some(group.clone()),
            ..tests.clone()
        };
        let read = |asked: &str| -> Result<Vec<u64>, String> {
            assert!(!sighted && asked == group, "read {asked} needlessly");
            Ok(members.to_vec())
        };
        let at = ago(minutes);
        let mode = FlakeMode::Shadow;
        record_ejection(
            mode,
            &mut state,
            REPO,
            pr,
            "h",
            Some(&at),
            Some(&v),
            &read,
            now(),
        )
        .expect("on")
        .expect("counted");
        state.alerts.len()
    };
    assert_eq!(
        [
            eject_in(1, &[1], 5, true),
            eject_in(2, &[1, 2], 6, false),
            eject_in(3, &[1, 2, 3], 7, false)
        ],
        [1, 1, 1]
    );
    assert_eq!(eject_in(4, &[4], 5, false), 2);
    // The same pull request again is a new failure, even inside the hour.
    assert_eq!(eject_in(1, &[1], 30, true), 3);
    assert_eq!(eject_in(2, &[1, 2], 30 + STACK_MINUTES + 1, false), 4);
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

/// An open breaker is reported until its rule stops holding, then closed:
/// it can never stay open on old ejections.
#[test]
fn an_open_breaker_is_reported_until_its_rule_lapses() {
    let mut state = State::default();
    for head in ["a", "b", "c"] {
        record(&mut state, alert(1, head, &ago(60)), now()).expect("counted");
    }
    let status = finish("shadow", REPO, &mut state, now());
    assert_eq!(status.open.len(), 1);
    assert!(status.open[0].rule.starts_with("3_in_24h@"));
    assert_eq!(status.open[0].prs, [1].into());
    assert!(status.cleared.is_empty());
    // A day on, three ejections from one pull request meet no rule.
    let day = now() + Duration::hours(SHORT_WINDOW_HOURS);
    let status = finish("shadow", REPO, &mut state, day);
    assert!(status.open.is_empty());
    assert_eq!(status.cleared, [k()]);
    assert!(state.tripped.is_empty());
    // Other repositories' breakers are left alone.
    for head in ["a", "b", "c"] {
        record(&mut state, alert(1, head, &ago(60)), now()).expect("counted");
    }
    assert!(
        finish("shadow", "other/repo", &mut state, day)
            .cleared
            .is_empty()
    );
    assert!(state.tripped.contains_key(&k()));
}

/// A breaker whose rule still holds survives the flake class's 30-day prune
/// with its opened time; a lapsed one no pass closes (another repository's)
/// ages out with it.
#[test]
fn a_long_open_breaker_survives_the_flake_prune() {
    let mut state = State::default();
    for (pr, head) in [(1, "a"), (2, "b"), (3, "c")] {
        record(&mut state, alert(pr, head, &ago(60)), now()).expect("counted");
    }
    let opened = ago(40 * 24 * 60);
    state
        .tripped
        .get_mut(&k())
        .expect("open")
        .at
        .clone_from(&opened);
    let gone = key("other/repo", EJECTION, SIG);
    let mut trip = state.tripped[&k()].clone();
    trip.at.clone_from(&opened);
    state.tripped.insert(gone.clone(), trip);
    super::super::prune(&mut state, now());
    assert_eq!(state.tripped.get(&k()).map(|trip| &trip.at), Some(&opened));
    assert!(!state.tripped.contains_key(&gone), "a lapsed breaker stuck");
}
