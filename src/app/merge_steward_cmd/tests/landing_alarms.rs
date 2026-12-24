//! The steward's facts for the landing alarms, and how alerts are sent.
use super::admission::managed_pr;
use super::*;
use crate::app::merge_steward_cmd::landing_alarms::{
    Sent, facts, facts_after, send_alerts, send_deadline,
};
use crate::flow_monitor::{Alert, Ledger, PassResult, landing};

const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[test]
fn facts_carry_the_queue_the_hold_and_the_stewards_own_removal() {
    let mut pr = managed_pr(HEAD);
    pr.fact.draft = true;
    pr.fact.queue_position = Some(2);
    pr.fact.labels.push("PARKED/linux".to_owned());
    let mut observation = observation_for(pr, true);
    observation.base_sha = Some("c".repeat(40));
    let mut ledger = StewardLedger::default();
    ledger.steward_removals.insert(
        format!("{}#42:{HEAD}", observation.repo),
        vec!["2026-12-24T04:00:00Z".to_owned()],
    );
    let seen = facts(&observation, &ledger);
    assert_eq!(seen.base_sha.as_deref(), Some("c".repeat(40).as_str()));
    let pr = &seen.prs[0];
    assert!(seen.merge_queue && pr.queued && pr.draft);
    assert_eq!(pr.held.as_deref(), Some("PARKED/linux"));
    let time = |at: &str| at.parse::<chrono::DateTime<chrono::Utc>>().ok();
    assert_eq!(pr.steward_removed_at, time("2026-12-24T04:00:00Z"));
}

#[test]
fn confirmed_enqueue_replaces_the_pre_mutation_queue_census() {
    let pr = managed_pr(HEAD);
    let observation = observation_for(pr, true);
    let mut report = super::PrReport {
        number: 42,
        head_sha: HEAD.to_owned(),
        decision: crate::merge_steward::StewardDecision::Unmanaged,
        mutation: Some("enqueued".to_owned()),
        error: None,
        blocked: crate::app::merge_steward_cmd::blocked_on::Stall::default(),
        required_checks: Vec::new(),
    };
    let seen = facts_after(&observation, &StewardLedger::default(), &[report.clone()]);
    assert!(seen.prs[0].queued);
    report.mutation = Some("dequeued".to_owned());
    let seen = facts_after(&observation, &StewardLedger::default(), &[report]);
    assert!(!seen.prs[0].queued);
}

#[test]
fn queue_facts_use_the_last_confirmed_write_for_the_exact_head() {
    let mut pr = managed_pr(HEAD);
    pr.fact.queue_position = Some(1);
    let observation = observation_for(pr, true);
    let mut report = super::PrReport {
        number: 42,
        head_sha: HEAD.to_owned(),
        decision: crate::merge_steward::StewardDecision::Unmanaged,
        mutation: Some("enqueued,dequeued".to_owned()),
        error: None,
        blocked: crate::app::merge_steward_cmd::blocked_on::Stall::default(),
        required_checks: Vec::new(),
    };
    let ledger = StewardLedger::default();
    assert!(!facts_after(&observation, &ledger, &[report.clone()]).prs[0].queued);
    report.mutation = Some("dequeued,queued_diagnostic,enqueued".to_owned());
    let queued = facts_after(&observation, &ledger, &[report.clone()]);
    assert!(queued.prs[0].queued);
    assert_eq!(
        queued.prs[0].queue_entry,
        Some(landing::QueueEntry::EnqueuedThisPass)
    );

    report.mutation = Some("dequeued_diagnostic".to_owned());
    assert!(facts_after(&observation, &ledger, &[report.clone()]).prs[0].queued);
    report.mutation = Some("dequeued".to_owned());
    report.head_sha = "a".repeat(40);
    assert!(facts_after(&observation, &ledger, &[report]).prs[0].queued);
}

/// A lead that cannot be reached gets the alarm on a later pass, and the log
/// has one line for raising it and one for delivering it.
#[test]
fn an_alarm_is_logged_when_raised_and_when_delivered() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("alerts.jsonl");
    let now = chrono::Utc::now();
    let condition: landing::Condition = serde_json::from_value(json!({
        "key": "k", "repo": "o/r", "state": "draft_in_merge_queue", "reason": "r",
        "evidence": "e", "next_action": "n", "owner": "m5/s", "first_seen": now,
        "last_seen": now, "open": true
    }))
    .expect("condition");
    let mut ledger = Ledger::default();
    ledger.conditions.insert("k".to_owned(), condition);
    let alert = Alert {
        key: "k".to_owned(),
        state: "draft_in_merge_queue".to_owned(),
        reason: "r".to_owned(),
        evidence: "e".to_owned(),
        next_action: "n".to_owned(),
        at: now,
        repo: "o/r".to_owned(),
        owner: "m5/s".to_owned(),
        first_seen: Some(now),
    };
    let mut result = PassResult {
        ledger,
        ..PassResult::default()
    };
    let mut texts = Vec::new();
    let mut saved = Vec::new();
    for sent in [Sent::Failed, Sent::NotTried, Sent::Delivered] {
        result.alerts = vec![alert.clone()];
        send_alerts(
            &mut result,
            &log,
            now,
            &mut |repo, text| {
                assert_eq!(repo, "o/r");
                texts.push(text.to_owned());
                sent
            },
            &mut |ledger| {
                saved.push(ledger.conditions["k"].alerted_at);
                Ok(())
            },
        )
        .expect("logged");
        assert_eq!(
            result.ledger.conditions["k"].alerted_at.is_some(),
            sent == Sent::Delivered
        );
    }
    assert_eq!(saved.first(), Some(&None));
    assert_eq!(saved.last(), Some(&Some(now)));
    assert_eq!(
        saved.iter().filter(|at| at.is_some()).count(),
        2,
        "save delivery with its pending log row, then save the drained log"
    );
    assert!(texts[0].contains("Owner: m5/s"), "{}", texts[0]);
    let lines: Vec<Value> = fs::read_to_string(&log)
        .expect("log")
        .lines()
        .map(|line| serde_json::from_str(line).expect("json"))
        .collect();
    let delivered: Vec<_> = lines.iter().map(|line| line["delivered"].clone()).collect();
    assert_eq!(delivered, [json!(false), json!(true)]);
}

fn alert(key: &str) -> Alert {
    Alert {
        key: key.to_owned(),
        state: "s".to_owned(),
        reason: String::new(),
        evidence: String::new(),
        next_action: String::new(),
        at: chrono::Utc::now(),
        repo: "o/r".to_owned(),
        owner: "unassigned".to_owned(),
        first_seen: None,
    }
}

/// A pass killed after the first of two sends must not send it again, so the
/// ledger is on disk before the second starts. An alert log that cannot be
/// written does not stop either.
#[test]
fn each_delivery_is_saved_before_the_next_send() {
    let temp = tempfile::tempdir().expect("temp");
    let mut result = PassResult {
        alerts: vec![alert("a"), alert("b")],
        ..PassResult::default()
    };
    let events = std::cell::RefCell::new(Vec::new());
    let logged = send_alerts(
        &mut result,
        &temp.path().join("missing/alerts.jsonl"),
        chrono::Utc::now(),
        &mut |_, _| {
            events.borrow_mut().push("send");
            Sent::Delivered
        },
        &mut |_| {
            events.borrow_mut().push("save");
            Ok(())
        },
    );
    assert!(logged.is_err());
    assert_eq!(*events.borrow(), ["save", "send", "save", "send", "save"]);
    assert_eq!(result.ledger.pending_log.len(), 4);
}

#[test]
fn sends_stop_at_the_pass_budget_and_always_get_a_little_time() {
    use std::time::{Duration, Instant};
    let started = Instant::now();
    let at = |secs| started + Duration::from_secs(secs);
    let budget = Some(Duration::from_secs(300));
    assert_eq!(send_deadline(started, budget, at(100)), Some(at(300)));
    assert_eq!(send_deadline(started, budget, at(400)), Some(at(420)));
    assert_eq!(send_deadline(started, None, at(400)), None);
}
