use std::cell::RefCell;
use std::path::Path;
use std::time::Instant;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::json;

use super::super::landing_alarms::{self, Lead};
use crate::flow_monitor::landing::{Facts, PrFacts};
use crate::flow_monitor::{self, Ledger, PassResult};
use crate::relay::config::HostRoute;
use crate::relay::transport::{CmuxResult, CmuxRunner};

const REPO: &str = "owner/repo";
const LEAD: &str = "surface:101";

struct RelayRunner {
    delivered: bool,
    sends: RefCell<Vec<String>>,
}

impl RelayRunner {
    fn new(delivered: bool) -> Self {
        Self {
            delivered,
            sends: RefCell::default(),
        }
    }
}

impl CmuxRunner for RelayRunner {
    fn run(
        &self,
        route: &HostRoute,
        args: &[String],
        stdin: Option<&str>,
        _deadline: Option<Instant>,
    ) -> CmuxResult {
        assert_eq!(route.name, "test-host");
        assert!(args.iter().any(|arg| arg == LEAD), "{args:?}");
        let output = if let Some(text) = stdin {
            self.sends.borrow_mut().push(text.to_owned());
            "message"
        } else {
            assert!(args.iter().any(|arg| arg == "read-screen"), "{args:?}");
            "screen"
        };
        CmuxResult {
            ok: stdin.is_none() || self.delivered,
            deadline_before_launch: false,
            failed_before_launch: false,
            output: output.to_owned(),
        }
    }
}

fn config() -> toml::Table {
    toml::from_str(
        r#"
[relay]
enabled = true
mode = "send"
host_name = "test-host"
sockets = [""]
[relay.hosts.test-host]
[relay.repo."owner/repo"]
lead = "test-host/surface:101"
"#,
    )
    .expect("relay config")
}

fn persist_flow_monitor(
    state: &Path,
    config: &toml::Table,
    result: PassResult,
    runner: &dyn CmuxRunner,
) -> Result<(), String> {
    let relay = crate::relay::config::parse(config).expect("relay config");
    let now = result
        .alerts
        .first()
        .map_or_else(Utc::now, |alert| alert.at);
    let lead = Lead::new(Some(&relay), runner, None);
    landing_alarms::persist_flow_monitor(state, result, now, lead)
}

/// A relay that kills the pass in its first send.
struct DyingRunner;

impl CmuxRunner for DyingRunner {
    fn run(
        &self,
        _: &HostRoute,
        _: &[String],
        stdin: Option<&str>,
        _: Option<Instant>,
    ) -> CmuxResult {
        assert!(stdin.is_none(), "killed in the send");
        CmuxResult {
            ok: true,
            deadline_before_launch: false,
            failed_before_launch: false,
            output: "screen".to_owned(),
        }
    }
}

fn at(minutes: i64) -> DateTime<Utc> {
    DateTime::UNIX_EPOCH + TimeDelta::minutes(minutes)
}

fn observe(config: &toml::Table, ledger: Ledger, minutes: i64) -> PassResult {
    let landing = Facts {
        base: "main".to_owned(),
        base_sha: Some("base".to_owned()),
        merge_queue: true,
        prs: vec![
            PrFacts {
                number: 1,
                head: "head1".to_owned(),
                queued: minutes == 0,
                ..PrFacts::default()
            },
            PrFacts {
                number: 2,
                head: "head2".to_owned(),
                queued: true,
                draft: minutes >= 90,
                ..PrFacts::default()
            },
        ],
    };
    flow_monitor::run_pass(
        config,
        &[REPO.to_owned()],
        &json!([{"repo": REPO, "base": "main", "prs": [], "landing": landing}]),
        ledger,
        at(minutes),
        &|_, _| "lead".to_owned(),
    )
}

fn landing_alarms(config: &toml::Table) -> PassResult {
    let queued = observe(config, Ledger::default(), 0);
    let first_missing = observe(config, queued.ledger, 85);
    observe(config, first_missing.ledger, 90)
}

fn load(state: &Path) -> Ledger {
    flow_monitor::load(&state.join("flow-monitor.json")).expect("load ledger")
}

fn refusal_row(number: u64, message: &str) -> serde_json::Value {
    json!({"number": number, "head_sha": format!("head{number}"),
        "blocked_on": format!("enqueue_refused:{message}"),
        "mutation": format!("enqueue_refused:{message}")})
}

/// With the facts of the landing alarms, as in a real report: they share the ledger's conditions.
fn refusal_pass(base: &str, prs: &[serde_json::Value], ledger: Ledger) -> PassResult {
    let facts = |row: &serde_json::Value| PrFacts {
        number: row["number"].as_u64().expect("number"),
        head: row["head_sha"].as_str().expect("head").to_owned(),
        ..PrFacts::default()
    };
    let landing = Facts {
        base: base.to_owned(),
        base_sha: Some("base".to_owned()),
        merge_queue: true,
        prs: prs.iter().map(facts).collect(),
    };
    flow_monitor::run_pass(
        &config(),
        &[REPO.to_owned()],
        &json!([{"repo": REPO, "base": base, "prs": prs, "landing": landing}]),
        ledger,
        at(10),
        &|_, _| "lead".to_owned(),
    )
}

#[test]
fn refusal_cleanup_only_touches_the_observed_base() {
    let main = refusal_row(7, "A");
    let first = refusal_pass("main", std::slice::from_ref(&main), Ledger::default());
    let delivered = refusal_pass("main", &[main], first.ledger);
    let mut ledger = delivered.ledger;
    ledger.attempted(&delivered.alerts[0].key, true, at(10));
    let pending = refusal_pass("main", &[refusal_row(7, "B")], ledger);
    assert_eq!(pending.alerts.len(), 1);
    let release = refusal_pass("release", &[refusal_row(8, "C")], pending.ledger);
    let untouched = refusal_pass("release", &[], release.ledger);
    assert!(untouched.alerts.is_empty());
    assert!(
        untouched
            .ledger
            .enqueue_refusals
            .contains_key("owner/repo#7")
    );
    assert_eq!(untouched.ledger.enqueue_refusals["owner/repo#7"].passes, 3);
    assert_eq!(
        untouched.ledger.enqueue_refusals["owner/repo#7"].delivered_texts,
        ["A"]
    );
    assert!(
        untouched
            .ledger
            .conditions
            .contains_key("enqueue_refused:owner/repo#7")
    );
    assert!(
        !untouched
            .ledger
            .enqueue_refusals
            .contains_key("owner/repo#8")
    );
    let cleared = refusal_pass("main", &[], untouched.ledger);
    assert!(!cleared.ledger.enqueue_refusals.contains_key("owner/repo#7"));
    assert!(
        !cleared
            .ledger
            .conditions
            .contains_key("enqueue_refused:owner/repo#7")
    );
}

#[test]
fn refusal_follows_a_pull_request_to_its_new_base() {
    let first = refusal_pass("release", &[refusal_row(8, "C")], Ledger::default());
    let moved = refusal_pass("main", &[refusal_row(8, "C")], first.ledger);
    let old_base = refusal_pass("release", &[], moved.ledger);
    assert_eq!(
        old_base.ledger.enqueue_refusals["owner/repo#8"].base,
        "main"
    );
    assert!(
        old_base
            .ledger
            .conditions
            .contains_key("enqueue_refused:owner/repo#8")
    );
    assert_eq!(old_base.ledger.enqueue_refusals["owner/repo#8"].passes, 2);
}

#[test]
fn deferred_budget_row_keeps_the_refusal_streak() {
    let first = refusal_pass("main", &[refusal_row(7, "A")], Ledger::default());
    let deferred = refusal_pass(
        "main",
        &[json!({"number": 7, "head_sha": "head7", "blocked_on": "deferred_pass_budget"})],
        first.ledger,
    );
    assert_eq!(deferred.ledger.enqueue_refusals["owner/repo#7"].passes, 1);
    let second = refusal_pass("main", &[refusal_row(7, "A")], deferred.ledger);
    assert_eq!(second.alerts.len(), 1);
}

#[test]
fn pending_refusal_waits_for_its_own_message_again() {
    let first = refusal_pass("main", &[refusal_row(7, "A")], Ledger::default());
    let delivered = refusal_pass("main", &[refusal_row(7, "A")], first.ledger);
    let mut ledger = delivered.ledger;
    ledger.attempted(&delivered.alerts[0].key, true, at(10));
    let pending = refusal_pass("main", &[refusal_row(7, "B")], ledger);
    assert_eq!(pending.alerts.len(), 1);
    let mut ledger = pending.ledger;
    ledger.attempted(&pending.alerts[0].key, false, at(10));
    let repeated = refusal_pass("main", &[refusal_row(7, "A")], ledger);
    assert!(repeated.alerts.is_empty());
    assert!(
        repeated.ledger.conditions["enqueue_refused:owner/repo#7"]
            .reason
            .contains('B')
    );
    let again = refusal_pass("main", &[refusal_row(7, "B")], repeated.ledger);
    assert_eq!(again.alerts.len(), 1);
    assert!(again.alerts[0].reason.contains('B'));
}

#[test]
fn an_undelivered_refusal_is_sent_again() {
    let first = refusal_pass("main", &[refusal_row(7, "A")], Ledger::default());
    let mut pass = refusal_pass("main", &[refusal_row(7, "A")], first.ledger);
    for _ in 0..2 {
        assert_eq!(pass.alerts.len(), 1);
        pass.ledger.attempted(&pass.alerts[0].key, false, at(10));
        pass = refusal_pass("main", &[refusal_row(7, "A")], pass.ledger);
    }
}

#[test]
fn pending_refusal_waits_for_a_readable_observation() {
    let first = refusal_pass("main", &[refusal_row(7, "A")], Ledger::default());
    let pending = refusal_pass("main", &[refusal_row(7, "B")], first.ledger);
    assert_eq!(pending.alerts.len(), 1);
    let unobserved = flow_monitor::run_pass(
        &config(),
        &[REPO.to_owned()],
        &json!([]),
        pending.ledger,
        at(10),
        &|_, _| "lead".to_owned(),
    );
    assert!(unobserved.alerts.is_empty());
    assert!(
        unobserved
            .ledger
            .conditions
            .contains_key("enqueue_refused:owner/repo#7")
    );
    assert_eq!(
        refusal_pass("main", &[refusal_row(7, "B")], unobserved.ledger)
            .alerts
            .len(),
        1
    );
}

#[test]
fn repeated_enqueue_refusal_reaches_the_existing_lead_relay_once() {
    let state = tempfile::tempdir().expect("state directory");
    let config = config();
    let runner = RelayRunner::new(true);
    let refused = json!({"number": 9, "head_sha": "head9",
        "blocked_on": "enqueue_refused:Required status check \"verdict: HOLD\" is expected\u{001b}[31m",
        "mutation": "enqueue_refused:Required status check \"verdict: HOLD\" is expected\u{001b}[31m"});
    let observe = |pr: &serde_json::Value, ledger| {
        flow_monitor::run_pass(
            &config,
            &[REPO.to_owned()],
            &json!([{"repo": REPO, "base": "main", "prs": [pr]}]),
            ledger,
            at(10),
            &|_, _| "lead".to_owned(),
        )
    };
    let first = observe(&refused, Ledger::default());
    assert!(first.alerts.is_empty());
    persist_flow_monitor(state.path(), &config, first, &runner).expect("first pass");
    assert!(runner.sends.borrow().is_empty());
    let second = observe(&refused, load(state.path()));
    assert_eq!(second.alerts.len(), 1);
    persist_flow_monitor(state.path(), &config, second, &runner).expect("second pass");
    let sends = runner.sends.borrow();
    assert_eq!(sends.len(), 1);
    assert!(sends[0].contains("owner/repo PR #9 head head9"));
    assert!(sends[0].contains("verdict - HOLD"));
    assert!(!crate::relay::refuses_verdict_text(&sends[0]));
    assert!(
        !sends[0]
            .chars()
            .any(|character| character.is_control() && character != '\n')
    );
    drop(sends);
    let third = observe(&refused, load(state.path()));
    assert!(third.alerts.is_empty());
    // Control: a different state cannot produce a second refusal page.
    let other = json!({"number": 9, "head_sha": "head9", "blocked_on": "required_pending"});
    assert!(observe(&other, third.ledger).alerts.is_empty());
}

/// The steward joins mutation tokens with commas, and the monitor splits them there. The
/// builder of the token takes the commas out of GitHub's message, so both agree.
#[test]
fn a_refusal_message_with_a_comma_is_counted_and_alerted() {
    let answer = r#"{"data":{"enqueuePullRequest":null},"errors":[{"type":"UNPROCESSABLE","message":"Required status check \"build, test\" is expected."}]}"#;
    let message = super::super::mutation_outcome::definitive_refusal(answer).expect("refused");
    assert!(message.contains("build, test"));
    let token = super::super::mutation_outcome::refusal_token(&message);
    let refused = json!({"number": 9, "head_sha": "head9", "blocked_on": token,
        "mutation": format!("other,{token}")});
    let observe = |ledger| {
        flow_monitor::run_pass(
            &config(),
            &[REPO.to_owned()],
            &json!([{"repo": REPO, "base": "main", "prs": [refused]}]),
            ledger,
            at(10),
            &|_, _| "lead".to_owned(),
        )
    };
    let first = observe(Ledger::default());
    assert!(first.alerts.is_empty());
    let second = observe(first.ledger);
    assert_eq!(second.alerts.len(), 1);
    assert!(second.alerts[0].reason.contains("build; test"));
}

#[test]
fn landing_alerts_route_all_key_formats_to_the_repository_lead() {
    let state = tempfile::tempdir().expect("state directory");
    let config = config();
    let runner = RelayRunner::new(true);
    persist_flow_monitor(state.path(), &config, landing_alarms(&config), &runner)
        .expect("persist alarms");

    let sends = runner.sends.borrow();
    assert_eq!(sends.len(), 3, "{sends:?}");
    for name in [
        "draft_in_merge_queue",
        "left_queue_without_merging",
        "queued_work_not_merging",
    ] {
        assert!(
            sends
                .iter()
                .any(|message| message.starts_with(&format!("flow alert {name}:"))),
            "{name}: {sends:?}"
        );
    }
}

#[test]
fn landing_alerts_record_success_and_retry_failed_delivery_after_reload() {
    let state = tempfile::tempdir().expect("state directory");
    let config = config();
    let failed = RelayRunner::new(false);
    persist_flow_monitor(state.path(), &config, landing_alarms(&config), &failed)
        .expect("persist failed delivery");
    // A lead that did not take one message is not tried again in the same pass.
    assert_eq!(failed.sends.borrow().len(), 1);

    let ledger = load(state.path());
    assert_eq!(ledger.conditions.len(), 3);
    assert!(ledger.conditions.values().all(|c| c.alerted_at.is_none()));
    let retry = observe(&config, ledger, 95);
    assert_eq!(retry.alerts.len(), 3);

    let succeeded = RelayRunner::new(true);
    persist_flow_monitor(state.path(), &config, retry, &succeeded).expect("persist delivery");
    assert_eq!(succeeded.sends.borrow().len(), 3);
    let ledger = load(state.path());
    assert_eq!(ledger.conditions.len(), 3);
    assert!(
        ledger
            .conditions
            .values()
            .all(|c| c.alerted_at == Some(at(95)))
    );
    assert!(observe(&config, ledger, 100).alerts.is_empty());
}

fn log(state: &Path) -> Vec<(String, bool)> {
    std::fs::read_to_string(state.join("flow-monitor-alerts.jsonl"))
        .expect("log")
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json"))
        .map(|line| (line["key"].to_string(), line["delivered"] == true))
        .collect()
}

/// The next pass raises an alarm again only while its state holds, so the log
/// is the one trace of an alarm whose pass died.
#[test]
fn a_pass_killed_in_a_send_has_logged_every_alarm() {
    let state = tempfile::tempdir().expect("state directory");
    let config = config();
    let alarms = landing_alarms(&config);
    let raised: Vec<_> = alarms
        .alerts
        .iter()
        .map(|alert| (json!(alert.key).to_string(), false))
        .collect();
    let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        persist_flow_monitor(state.path(), &config, alarms, &DyingRunner)
    }));
    assert!(killed.is_err());
    assert_eq!(raised.len(), 3);
    assert_eq!(log(state.path()), raised);
}

#[test]
fn a_raised_row_is_not_replayed_after_a_pass_dies_in_its_first_send() {
    let state = tempfile::tempdir().expect("state directory");
    let config = config();
    let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        persist_flow_monitor(state.path(), &config, landing_alarms(&config), &DyingRunner)
    }));
    assert!(killed.is_err());
    let raised = log(state.path());
    assert_eq!(raised.len(), 3);

    let up = RelayRunner::new(true);
    let next = observe(&config, load(state.path()), 95);
    persist_flow_monitor(state.path(), &config, next, &up).expect("recover");
    let rows = log(state.path());
    assert_eq!(rows.len(), 6, "{rows:?}");
    assert_eq!(&rows[..3], raised);
    assert!(rows[3..].iter().all(|(_, delivered)| *delivered));
}

#[test]
fn failed_log_appends_are_retried_without_resending_a_delivered_alarm() {
    let state = tempfile::tempdir().expect("state directory");
    let config = config();
    let path = state.path().join("flow-monitor-alerts.jsonl");
    std::fs::create_dir(&path).expect("block log writes");
    let up = RelayRunner::new(true);
    assert!(persist_flow_monitor(state.path(), &config, landing_alarms(&config), &up).is_err());
    assert_eq!(up.sends.borrow().len(), 3);
    assert_eq!(load(state.path()).pending_log.len(), 6);
    std::fs::remove_dir(&path).expect("restore log path");
    let next = observe(&config, load(state.path()), 95);
    assert!(next.alerts.is_empty());
    persist_flow_monitor(state.path(), &config, next, &up).expect("replay log");
    assert_eq!(up.sends.borrow().len(), 3);
    let rows = log(state.path());
    for delivered in [false, true] {
        assert_eq!(rows.iter().filter(|row| row.1 == delivered).count(), 3);
    }
}

#[test]
fn a_logged_delivery_is_not_replayed_if_clearing_its_receipt_fails() {
    use super::super::landing_alarms::{Sent, send_alerts};

    let state = tempfile::tempdir().expect("state directory");
    let config = config();
    let ledger_path = state.path().join("flow-monitor.json");
    let log_path = state.path().join("flow-monitor-alerts.jsonl");
    let mut result = landing_alarms(&config);
    let failed = send_alerts(
        &mut result,
        &log_path,
        at(90),
        &mut |_, _| Sent::Delivered,
        &mut |ledger| {
            if ledger.pending_log.is_empty()
                && ledger
                    .conditions
                    .values()
                    .any(|alarm| alarm.alerted_at.is_some())
            {
                return Err("interrupted after appending delivery rows".to_owned());
            }
            flow_monitor::save(&ledger_path, ledger)
        },
    );
    assert!(failed.is_err());
    let before = log(state.path());
    assert_eq!(before.len(), 6);
    let ledger = load(state.path());
    assert_eq!(ledger.pending_log.len(), 3);
    let next = observe(&config, ledger, 95);
    assert!(next.alerts.is_empty());
    persist_flow_monitor(state.path(), &config, next, &DyingRunner).expect("recover");
    assert_eq!(log(state.path()), before);
    assert!(load(state.path()).pending_log.is_empty());
}

/// A repeating alert that waits because its lead already failed in this pass
/// must not wait for its whole interval too.
#[test]
fn a_repeating_alert_that_was_skipped_is_due_on_the_next_pass() {
    let state = tempfile::tempdir().expect("state directory");
    let config = config();
    let see = |ledger: Ledger, minutes: i64| {
        let rows = [1, 2]
            .map(|number| json!({"number": number, "head_sha": "h", "blocked_on": "no_verdict"}));
        flow_monitor::run_pass(
            &config,
            &[REPO.to_owned()],
            &json!([{"repo": REPO, "prs": rows}]),
            ledger,
            at(minutes),
            &|_, _| "lead".to_owned(),
        )
    };
    let first = see(see(Ledger::default(), 0).ledger, 45);
    assert_eq!(first.alerts.len(), 2);
    let down = RelayRunner::new(false);
    persist_flow_monitor(state.path(), &config, first, &down).expect("persist");
    assert_eq!(down.sends.borrow().len(), 1);

    // Only the one that was not tried, and it is logged once more: delivered.
    let second = see(load(state.path()), 50);
    let keys: Vec<_> = second.alerts.iter().map(|alert| &alert.key).collect();
    assert_eq!(keys, ["owner/repo#2@h"]);
    let up = RelayRunner::new(true);
    persist_flow_monitor(state.path(), &config, second, &up).expect("persist");
    let delivered: Vec<_> = log(state.path()).into_iter().map(|line| line.1).collect();
    assert_eq!(delivered, [false, false, true]);
    assert!(see(load(state.path()), 55).alerts.is_empty());
    assert_eq!(see(load(state.path()), 90).alerts.len(), 1);
    assert_eq!(see(load(state.path()), 95).alerts.len(), 2);
}

fn overdue_review(config: &toml::Table, ledger: Ledger, minutes: i64) -> PassResult {
    flow_monitor::run_pass(
        config,
        &[REPO.to_owned()],
        &json!([{"repo": REPO, "prs": [
            {"number": 1, "head_sha": "h", "blocked_on": "no_verdict"}]}]),
        ledger,
        at(minutes),
        &|_, _| "lead".to_owned(),
    )
}

/// `shipyard flow owners` reads `last_seen` from the log to see that an alert
/// goes on after its row was closed.
#[test]
fn every_repeat_of_an_alert_is_logged() {
    let state = tempfile::tempdir().expect("state directory");
    let config = config();
    let up = RelayRunner::new(true);
    let mut ledger = overdue_review(&config, Ledger::default(), 0).ledger;
    for minutes in [45, 50, 90] {
        let pass = overdue_review(&config, ledger, minutes);
        persist_flow_monitor(state.path(), &config, pass, &up).expect("persist");
        ledger = load(state.path());
    }
    let down = RelayRunner::new(false);
    let pass = overdue_review(&config, ledger, 135);
    persist_flow_monitor(state.path(), &config, pass, &down).expect("persist");

    let text = std::fs::read_to_string(state.path().join("flow-monitor-alerts.jsonl"));
    let rows: Vec<_> = text
        .expect("log")
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json"))
        .map(|row| (row["last_seen"].clone(), row["delivered"] == true))
        .collect();
    let row = |minutes: i64, delivered| (json!(at(minutes).to_rfc3339()), delivered);
    assert_eq!(
        rows,
        [
            row(45, false),
            row(45, true),
            row(90, false),
            row(90, true),
            row(135, false)
        ]
    );
}

/// The version before this one kept the flag of an alert it had sent.
#[test]
fn a_repeat_is_logged_after_an_upgrade() {
    let state = tempfile::tempdir().expect("state directory");
    let config = config();
    let up = RelayRunner::new(true);
    let first = overdue_review(&config, Ledger::default(), 0).ledger;
    let pass = overdue_review(&config, first, 45);
    persist_flow_monitor(state.path(), &config, pass, &up).expect("persist");
    let mut ledger = load(state.path());
    for item in ledger.items.values_mut() {
        item.raised_logged = true;
        item.delivery_logged = true;
    }
    let pass = overdue_review(&config, ledger, 90);
    persist_flow_monitor(state.path(), &config, pass, &up).expect("persist");
    let delivered: Vec<_> = log(state.path()).into_iter().map(|row| row.1).collect();
    assert_eq!(delivered, [false, true, false, true]);
}

/// A ledger that cannot be saved makes the digest due again on every pass.
#[test]
fn a_digest_is_not_written_before_the_ledger_is_saved() {
    let state = tempfile::tempdir().expect("state directory");
    let config = config();
    std::fs::create_dir(state.path().join("flow-monitor.json")).expect("block the ledger");
    let pass = overdue_review(&config, Ledger::default(), 0);
    assert!(pass.digest.is_some());
    let up = RelayRunner::new(true);
    assert!(persist_flow_monitor(state.path(), &config, pass, &up).is_err());
    assert!(!state.path().join("flow-monitor-digests.jsonl").exists());
}

/// The hourly digest is marked as made in the ledger, so a log that cannot be
/// written must not lose its row.
#[test]
fn a_digest_survives_a_failed_log_write() {
    for blocked in ["flow-monitor-alerts.jsonl", "flow-monitor-digests.jsonl"] {
        let state = tempfile::tempdir().expect("state directory");
        let config = config();
        let up = RelayRunner::new(true);
        let mut first = overdue_review(&config, Ledger::default(), 0).ledger;
        first.last_digest_at = None;
        let pass = overdue_review(&config, first, 45);
        assert!(pass.digest.is_some() && pass.alerts.len() == 1);
        std::fs::create_dir(state.path().join(blocked)).expect("block log writes");
        assert!(persist_flow_monitor(state.path(), &config, pass, &up).is_err());
        std::fs::remove_dir(state.path().join(blocked)).expect("restore log path");

        let next = overdue_review(&config, load(state.path()), 50);
        assert!(next.digest.is_none());
        persist_flow_monitor(state.path(), &config, next, &up).expect("persist");
        let digests = std::fs::read_to_string(state.path().join("flow-monitor-digests.jsonl"));
        let digests = digests.unwrap_or_default();
        assert_eq!(digests.lines().count(), 1, "{blocked}: {digests}");
        assert!(digests.contains("awaiting_verdict"), "{digests}");
    }
}

#[test]
fn flow_status_labels_failed_attempts() {
    let state = tempfile::tempdir().expect("state directory");
    let config = config();
    let down = RelayRunner::new(false);
    persist_flow_monitor(state.path(), &config, landing_alarms(&config), &down)
        .expect("persist failed attempt");
    let mut status = Vec::new();
    super::super::super::flow_status_cmd::status_command(state.path(), false, &mut status)
        .expect("flow status");
    let status = String::from_utf8(status).expect("status");
    assert!(status.contains("no (1 failed attempts)"), "{status}");
    assert!(status.contains("no (0 failed attempts)"), "{status}");
}

#[cfg(unix)]
fn queued_draft_gh(temp: &tempfile::TempDir) -> super::GitHubActions {
    super::fake_gh(
        temp,
        r#"
case "$*" in
  "api repos/owner/repo") printf '%s' '{"full_name":"owner/repo","allow_auto_merge":true}' ;;
  *"rules/branches/main --paginate --slurp"*) printf '%s' '[[]]' ;;
  *"branches/main/protection/required_status_checks"*) printf '%s' '{"contexts":[],"checks":[]}' ;;
  *"mergeQueue(branch:"*)
    printf '%s' '{"data":{"repository":{"ref":{"target":{"oid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}},"mergeQueue":{"entries":{"nodes":[{"position":1,"enqueuedAt":"2026-12-24T12:03:00Z","headCommit":{"oid":"cccccccccccccccccccccccccccccccccccccccc"},"pullRequest":{"number":42}}],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}}}' ;;
  "pr list "*)
    printf '%s' '[{"id":"PR_draft","number":42,"isDraft":true,"baseRefName":"main","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","headRefName":"draft","mergeStateStatus":"CLEAN","autoMergeRequest":null,"labels":[{"name":"shipyard:unmanaged"}],"changedFiles":1}]' ;;
  *"isInMergeQueue"*)
    printf '%s' '{"data":{"repository":{"pullRequest":{"number":42,"state":"OPEN","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","headRefName":"draft","isCrossRepository":false,"isInMergeQueue":true,"mergeQueueEntry":{"id":"MQE_42","state":"QUEUED","position":1,"headCommit":{"oid":"cccccccccccccccccccccccccccccccccccccccc"}},"autoMergeRequest":null,"timelineItems":{"pageInfo":{"hasPreviousPage":false},"nodes":[]},"holdLabels":{"nodes":[]}}}}}' ;;
  "pr view 42 "*)
    printf '%s' '{"id":"PR_draft","number":42,"state":"OPEN","isDraft":true,"baseRefName":"main","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","headRefName":"draft","mergeStateStatus":"CLEAN","autoMergeRequest":null,"labels":[{"name":"shipyard:unmanaged"}],"changedFiles":1,"statusCheckRollup":[]}' ;;
  *"actions/runs?head_sha="*|*"actions/runs?status="*) printf '%s' '{"total_count":0,"workflow_runs":[]}' ;;
  *"actions/runners?"*|*"actions/runners/"*) printf '%s' '{"runners":[]}' ;;
  *"issues?labels=autonomy:off"*) printf '%s' '[]' ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#,
    )
}

#[cfg(unix)]
#[test]
fn steward_apply_sends_a_queued_draft_and_flow_status_shows_its_owner() {
    use crate::identity::RuntimeMode;
    use crate::owner_registry::{self, SessionIdentity, Source};
    use crate::paths::RuntimePaths;
    use std::process::{Command, ExitCode};

    let temp = tempfile::tempdir().expect("temp");
    let dir = temp.path();
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Shipyard,
        Some(dir.join("global")),
        Some(dir.join("state")),
    );
    super::mutation_control(&temp, "test-host", "test-host");
    let mut config = config();
    config.insert(
        "merge_queue".to_owned(),
        toml::Value::Table(toml::toml! { mutation_machine = "test-host" }),
    );
    std::fs::write(
        paths.global_dir.join("config.toml"),
        toml::to_string(&config).expect("config TOML"),
    )
    .expect("write relay config");
    let owner = SessionIdentity {
        host: "owner-host".to_owned(),
        surface: Some("surface:42".to_owned()),
        ..SessionIdentity::default()
    }
    .record(REPO, 42, Source::Manual, Utc::now());
    owner_registry::save(&paths.state_dir, &owner).expect("register owner");

    for args in [
        &["init", "--quiet"][..],
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/owner/repo.git",
        ][..],
    ] {
        let result = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("git");
        assert!(result.status.success(), "{result:?}");
    }
    let actions = queued_draft_gh(&temp);
    let mut args = super::autonomy::args();
    args.repos.clear();
    args.preempt_capacity = false;
    let runner = RelayRunner::new(true);
    let mut report = Vec::new();
    let status = super::super::steward_with_relay(
        &args,
        dir,
        RuntimeMode::Shipyard,
        &paths,
        &actions,
        true,
        &mut report,
        &runner,
    )
    .expect("steward apply");
    let report = String::from_utf8(report).expect("report");
    assert_eq!(status, ExitCode::SUCCESS, "{report}");
    let sends = runner.sends.borrow();
    assert_eq!(sends.len(), 1, "{report}");
    assert!(sends[0].starts_with("flow alert draft_in_merge_queue: owner/repo#42"));
    assert!(sends[0].contains("\nOwner: owner-host/surface:42\n"));

    let mut status = Vec::new();
    super::super::super::flow_status_cmd::status_command(&paths.state_dir, false, &mut status)
        .expect("flow status");
    let status = String::from_utf8(status).expect("status");
    assert!(
        status.contains("draft_in_merge_queue\towner/repo\t42\towner-host/surface:42\t"),
        "{status}"
    );
    assert!(
        load(&paths.state_dir)
            .conditions
            .values()
            .all(|alarm| alarm.alerted_at.is_some())
    );
}
