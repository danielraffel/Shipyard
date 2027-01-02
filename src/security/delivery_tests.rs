//! What is told to a lead, and when. Everything here is invented.

use std::path::Path;

use chrono::{DateTime, Duration, Utc};

use super::delivery::{DeliveryState, Held, Route, preview, send_due};
use super::last;
use super::saved;
use super::saved_tests::{config, report, start};
use super::scans::{ScanConfig, ScanStatus};
use super::schedule::gather_due;
use super::{Advisory, CodeAlert, PinResult, PinStatus, RepoReport, RuleGroup, Source};
use crate::relay::config::RelayConfig;

const REPO: &str = "Example/Widget";

fn relay(extra: &str) -> RelayConfig {
    let text =
        format!("[relay]\n{extra}\n[relay.repo.\"example/widget\"]\nlead = \"host-b/surface:1\"\n");
    crate::relay::config::parse(&text.parse().expect("toml")).expect("relay")
}

fn sending() -> RelayConfig {
    relay("mode = \"send\"")
}

fn broken() -> RepoReport {
    RepoReport {
        scans: Source::unavailable("HTTP 502: Bad Gateway"),
        ..report(0)
    }
}

/// Alerts were read, but not to the end.
fn partly(open: u64) -> RepoReport {
    let mut answer = report(open);
    answer.dependabot = Source::read(
        answer.dependabot.items.clone().unwrap_or_default(),
        Some("page limit".to_owned()),
    );
    answer
}

fn scans(status: Option<ScanStatus>) -> RepoReport {
    let scan = status.map(|status| ScanConfig {
        tool: "CodeQL".to_owned(),
        analysis_key: "a.yml:analyze".to_owned(),
        category: "cpp".to_owned(),
        environment: "{}".to_owned(),
        status,
        last_result_at: start(),
        commit_sha: String::new(),
        error: None,
        warning: None,
        identity: "leg".to_owned(),
    });
    RepoReport {
        scans: Source::read(scan.into_iter().collect(), None),
        ..report(0)
    }
}

/// One host: a relay that takes or refuses, and what it was given.
struct Host {
    dir: tempfile::TempDir,
    relay: RelayConfig,
    owner: bool,
    remind: Duration,
    refuse: bool,
    said: Vec<(String, String)>,
    tries: usize,
    now: DateTime<Utc>,
}

impl Host {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("dir"),
            relay: sending(),
            owner: true,
            remind: Duration::days(7),
            refuse: false,
            said: Vec::new(),
            tries: 0,
            now: start(),
        }
    }

    /// Gather `answer` a day later and send what is pending.
    fn day(&mut self, answer: &RepoReport) -> Option<String> {
        self.now += Duration::hours(25);
        let mut reads = 0;
        gather_due(
            self.dir.path(),
            &config(true),
            &[],
            "host-a",
            self.now,
            &mut |_| {
                reads += 1;
                answer.clone()
            },
        );
        assert_eq!(reads, 1);
        self.send()
    }

    /// A send pass alone, as between gathers.
    fn send(&mut self) -> Option<String> {
        let route = Route {
            relay: &self.relay,
            owner: self.owner,
            remind: self.remind,
        };
        let before = self.said.len();
        send_due(
            self.dir.path(),
            &[REPO.to_owned()],
            &route,
            self.now,
            &mut |lead, message| {
                self.tries += 1;
                if self.refuse {
                    return Err("no route".to_owned());
                }
                self.said.push((
                    format!("{}/{}", lead.host, lead.surface),
                    message.to_owned(),
                ));
                Ok(())
            },
        );
        self.said.get(before).map(|(_, message)| message.clone())
    }

    fn state(&self) -> DeliveryState {
        saved::load(self.dir.path(), REPO)
            .expect("load")
            .expect("saved")
            .delivery
    }
}

#[test]
fn a_finding_is_told_once_without_naming_it() {
    let mut host = Host::new();
    assert_eq!(host.day(&report(0)), None);
    let message = host.day(&report(2)).expect("message");
    assert_eq!(
        message,
        "shipyard-relay: security: Example/Widget: new open findings: Dependabot 2. \
         Run `shipyard security --repo Example/Widget`."
    );
    assert!(!crate::relay::refuses_verdict_text(&message));
    assert_eq!(host.said[0].0, "host-b/surface:1");
    assert_eq!(host.day(&report(2)), None);
    let message = host.day(&report(3)).expect("message");
    assert!(message.contains("Dependabot 1."), "{message}");
}

#[test]
fn a_source_is_reported_on_its_second_failed_read_and_again_after_recovery() {
    let mut host = Host::new();
    // The first gather ever, and the source never worked.
    assert_eq!(host.day(&broken()), None);
    let message = host.day(&broken()).expect("message");
    assert!(message.contains("not readable: scans."), "{message}");
    assert_eq!(host.day(&broken()), None);
    assert_eq!(host.day(&report(0)), None);
    assert_eq!(host.day(&broken()), None);
    assert!(host.day(&broken()).is_some());
}

#[test]
fn failures_are_counted_per_source_and_partial_is_unavailable() {
    let mut host = Host::new();
    assert_eq!(host.day(&broken()), None);
    // Another source failing once does not confirm the first.
    assert_eq!(host.day(&partly(0)), None);
    let message = host.day(&partly(0)).expect("message");
    assert!(message.contains("not readable: Dependabot."), "{message}");
    let unavailable = RepoReport {
        dependabot: Source::unavailable("HTTP 502: Bad Gateway"),
        ..report(0)
    };
    assert_eq!(host.day(&unavailable), None);
}

#[test]
fn a_partial_read_tells_new_findings_and_clears_none() {
    let mut host = Host::new();
    assert!(host.day(&report(2)).is_some());
    // Alert 2 is missing from a read that did not finish.
    assert_eq!(host.day(&partly(1)), None);
    assert!(
        host.day(&partly(3))
            .is_some_and(|m| m.contains("Dependabot 1"))
    );
    assert_eq!(host.day(&report(2)), None);
    // A full read showed alert 3 gone, so its return is news.
    assert!(
        host.day(&report(3))
            .is_some_and(|m| m.contains("Dependabot 1"))
    );
}

#[test]
fn a_scan_is_forgotten_only_when_seen_healthy() {
    let mut host = Host::new();
    let stale = scans(Some(ScanStatus::Stale));
    assert!(host.day(&stale).is_some_and(|m| m.contains("scans 1")));
    // Silent long enough to leave the history window.
    assert_eq!(host.day(&scans(None)), None);
    assert_eq!(host.day(&stale), None);
    assert!(host.day(&scans(Some(ScanStatus::Broken))).is_some());
    assert_eq!(host.day(&scans(Some(ScanStatus::Ok))), None);
    assert!(host.day(&stale).is_some());
}

#[test]
fn a_feature_that_is_off_is_told_once_at_once() {
    let mut host = Host::new();
    let off = RepoReport {
        code_scanning: Source::unavailable("HTTP 404: no analysis found"),
        ..report(0)
    };
    let message = host.day(&off).expect("message");
    assert!(message.contains("not set up: code scanning."), "{message}");
    assert_eq!(host.day(&off), None);
}

#[test]
fn only_the_owner_with_a_sending_relay_marks_anything_told() {
    let mut host = Host::new();
    let held = [
        (relay("mode = \"send\""), false, Held::NotOwner),
        (relay("mode = \"shadow\""), true, Held::Shadow),
        (relay("enabled = false"), true, Held::RelayOff),
    ];
    for (config, owner, reason) in held {
        (host.relay, host.owner) = (config, owner);
        assert_eq!(host.day(&report(1)), None);
        assert_eq!(host.tries, 0);
        let route = Route {
            relay: &host.relay,
            owner,
            remind: host.remind,
        };
        assert_eq!(route.lead(REPO).err(), Some(reason));
    }
    (host.relay, host.owner) = (sending(), true);
    assert!(host.send().is_some());
}

#[test]
fn a_missing_lead_is_saved_as_the_error() {
    let mut host = Host::new();
    host.relay = crate::relay::config::parse(&"[relay]\nmode = \"send\"".parse().expect("toml"))
        .expect("relay");
    assert_eq!(host.day(&report(1)), None);
    assert_eq!(
        host.state().last_error.as_deref(),
        Some(Held::NoLead.reason())
    );
    host.relay = sending();
    assert!(host.send().is_some());
    assert_eq!(host.state().last_error, None);
}

#[test]
fn a_failed_send_waits_an_hour_and_reads_nothing() {
    let mut host = Host::new();
    host.refuse = true;
    assert_eq!(host.day(&report(1)), None);
    assert_eq!(host.tries, 1);
    let seen = last::read(host.dir.path(), &config(true), &[], host.now);
    let mut out = Vec::new();
    seen.write_human(&mut out).expect("write");
    let text = String::from_utf8(out).expect("utf8");
    assert!(text.contains("last message not sent: no route"), "{text}");

    let failed = host.now;
    host.now = failed + Duration::minutes(59);
    host.send();
    assert_eq!(host.tries, 1);
    host.now = failed + Duration::minutes(60);
    host.refuse = false;
    assert!(host.send().is_some());
    assert_eq!(host.tries, 2);
    assert_eq!(host.send(), None);
}

#[test]
fn an_unusable_saved_file_sends_nothing() {
    let mut host = Host::new();
    let path = saved::path(host.dir.path(), REPO).expect("path");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    std::fs::write(&path, "{").expect("write");
    assert_eq!(host.send(), None);
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "{");
}

#[test]
fn a_preview_says_what_would_happen_and_writes_nothing() {
    let dir = tempfile::tempdir().expect("dir");
    let shadow = relay("mode = \"shadow\"");
    let say = |dir: &Path, answer: &RepoReport| {
        let route = Route {
            relay: &shadow,
            owner: true,
            remind: Duration::zero(),
        };
        preview(dir, &route, answer, start()).expect("preview")
    };
    let mut answer = report(1);
    answer.scans = broken().scans;
    let text = say(dir.path(), &answer);
    assert!(
        text.contains("would not send: the relay is in shadow mode"),
        "{text}"
    );
    assert!(
        text.contains("scans not read; told only if the next read fails too"),
        "{text}"
    );
    assert!(!text.contains("left-pad"), "{text}");
    assert_eq!(
        say(dir.path(), &report(0)),
        "Example/Widget: nothing to send"
    );
    assert!(!dir.path().join("security").exists());
}

/// Gather daily and collect what was sent over `days`.
fn days(host: &mut Host, answer: &RepoReport, days: usize) -> Vec<(usize, String)> {
    (1..=days)
        .filter_map(|day| host.day(answer).map(|message| (day, message)))
        .collect()
}

/// A host whose lead was told of two findings and has heard nothing since.
fn told() -> Host {
    let mut host = Host::new();
    assert!(host.day(&report(2)).is_some());
    host
}

#[test]
fn findings_still_open_are_mentioned_again_each_week() {
    let mut host = told();
    // Days here are 25 hours, so the seventh is the first past a week.
    let said = days(&mut host, &report(2), 14);
    assert_eq!(
        said.iter().map(|(day, _)| *day).collect::<Vec<_>>(),
        [7, 14]
    );
    assert_eq!(
        said[0].1,
        "shipyard-relay: security: Example/Widget: reminder, still open: Dependabot 2. \
         Run `shipyard security --repo Example/Widget`."
    );
    assert!(!crate::relay::refuses_verdict_text(&said[0].1));
}

#[test]
fn a_normal_message_restarts_the_week() {
    let mut host = told();
    assert!(days(&mut host, &report(2), 5).is_empty());
    assert!(host.day(&report(3)).is_some());
    assert!(days(&mut host, &report(3), 6).is_empty());
    assert!(
        host.day(&report(3))
            .is_some_and(|m| m.contains("still open: Dependabot 3."))
    );
}

#[test]
fn only_findings_in_the_latest_read_are_counted() {
    let mut host = told();
    assert!(
        days(&mut host, &report(1), 7)[0]
            .1
            .contains("still open: Dependabot 1.")
    );
    assert!(days(&mut host, &report(0), 21).is_empty());
}

#[test]
fn an_old_saved_result_reminds_of_nothing() {
    let mut host = told();
    let gathered = host.now;
    // The gathers stop; only send passes run.
    host.now = gathered + Duration::days(8);
    assert_eq!(host.send(), None);
    host.remind = Duration::days(1);
    host.now = gathered + Duration::days(3) + Duration::minutes(1);
    assert_eq!(host.send(), None);
    host.now = gathered + Duration::days(3);
    assert!(host.send().is_some());
}

#[test]
fn a_source_not_fully_read_is_not_counted_as_complete() {
    let mut host = told();
    // The second partial read is itself news; the week starts over from it.
    let said = days(&mut host, &partly(1), 9);
    assert_eq!(said.len(), 2, "{said:?}");
    let reminder = &said.last().expect("reminder").1;
    assert!(
        reminder.contains("still open: Dependabot at least 1; not fully read: Dependabot."),
        "{reminder}"
    );
    let gone = RepoReport {
        dependabot: Source::unavailable("HTTP 502: Bad Gateway"),
        ..report(0)
    };
    let said = days(&mut host, &gone, 7);
    let reminder = &said.last().expect("reminder").1;
    assert!(
        reminder.contains("reminder, not fully read: Dependabot."),
        "{reminder}"
    );
}

#[test]
fn zero_turns_reminders_off() {
    let mut host = told();
    host.remind = Duration::zero();
    assert!(days(&mut host, &report(2), 30).is_empty());
}

#[test]
fn a_failed_reminder_keeps_the_hourly_backoff() {
    let mut host = told();
    host.refuse = true;
    assert!(days(&mut host, &report(2), 7).is_empty());
    let (tries, failed) = (host.tries, host.now);
    host.now = failed + Duration::minutes(59);
    host.send();
    assert_eq!(host.tries, tries);
    host.now = failed + Duration::minutes(60);
    host.refuse = false;
    assert!(host.send().is_some_and(|m| m.contains("reminder")));
}

#[test]
fn remind_days_is_read_from_config_and_defaults_to_seven() {
    let dir = tempfile::tempdir().expect("dir");
    let read = |text: &str| {
        std::fs::write(dir.path().join("config.toml"), text).expect("write");
        let config =
            crate::config::LoadedConfig::load_machine_global_from_dir(dir.path().to_path_buf())
                .expect("config");
        super::schedule::DeliveryConfig::from_config(&config).remind
    };
    assert_eq!(read(""), Duration::days(7));
    assert_eq!(
        read("[security.delivery]\nremind_days = 0\n"),
        Duration::zero()
    );
    assert_eq!(
        read("[security.delivery]\nremind_days = 2\n"),
        Duration::days(2)
    );
}

#[test]
fn a_healthy_leg_does_not_clear_a_broken_one_it_looks_like() {
    let leg = |name: &str, error: &str| {
        serde_json::json!({
            "tool": {"name": "CodeQL"},
            "environment": format!("{}{name}", "x".repeat(400)),
            "created_at": "2030-07-01T10:00:00Z",
            "error": error,
        })
    };
    let records = [leg("linux", ""), leg("macos", "build failed")];
    let (configs, _) = super::scans::classify(&records, start(), 7);
    let answer = RepoReport {
        scans: Source::read(configs, None),
        ..report(0)
    };
    let mut host = Host::new();
    assert!(host.day(&answer).is_some_and(|m| m.contains("scans 1")));
    assert_eq!(host.day(&answer), None);
    let path = saved::path(host.dir.path(), REPO).expect("path");
    let kept = std::fs::read_to_string(path).expect("saved");
    assert!(!kept.contains("macos"), "a raw value was saved");
}

#[test]
fn code_alerts_and_advisories_are_counted_and_told_once() {
    let alert = |number| CodeAlert {
        number,
        path: "a.rs:1".to_owned(),
        age_days: None,
        url: String::new(),
    };
    let advisory = |id: &str| Advisory {
        id: id.to_owned(),
        aliases: Vec::new(),
        summary: String::new(),
        reviewed_reason: None,
    };
    let answer = |numbers: &[u64], ids: &[&str]| RepoReport {
        code_scanning: Source::read(
            vec![RuleGroup {
                tool: "CodeQL".to_owned(),
                rule: "r".to_owned(),
                severity: "high".to_owned(),
                alerts: numbers.iter().copied().map(alert).collect(),
            }],
            None,
        ),
        known_vulnerabilities: Source::read(
            vec![PinResult {
                name: "zed".to_owned(),
                version: "1".to_owned(),
                repository: String::new(),
                status: PinStatus::AdvisoryFound,
                note: None,
                open: ids.iter().map(|id| advisory(id)).collect(),
                reviewed: Vec::new(),
            }],
            None,
        ),
        ..report(0)
    };
    let mut host = Host::new();
    let message = host.day(&answer(&[1, 2], &["X-1"])).expect("message");
    assert!(
        message.contains("new open findings: code scanning 2, pinned sources 1."),
        "{message}"
    );
    assert_eq!(host.day(&answer(&[1, 2], &["X-1"])), None);
    let message = host.day(&answer(&[1, 3], &["X-1"])).expect("message");
    assert!(message.contains("code scanning 1."), "{message}");
    let message = host
        .day(&answer(&[1, 3], &["X-1", "X-2"]))
        .expect("message");
    assert!(message.contains("pinned sources 1."), "{message}");
}

#[test]
fn an_old_send_error_is_dropped_when_nothing_is_waiting() {
    let mut host = Host::new();
    host.refuse = true;
    assert_eq!(host.day(&report(1)), None);
    assert_eq!(host.state().last_error.as_deref(), Some("no route"));
    assert_eq!(host.day(&report(0)), None);
    assert_eq!(host.state().last_error, None);
}

#[test]
fn a_preview_names_the_lead_or_why_nothing_goes() {
    let dir = tempfile::tempdir().expect("dir");
    let say = |config: &RelayConfig, owner| {
        let route = Route {
            relay: config,
            owner,
            remind: Duration::zero(),
        };
        let text = preview(dir.path(), &route, &report(1), start()).expect("preview");
        text.lines().next().expect("line").to_owned()
    };
    let no_lead = crate::relay::config::parse(&"[relay]\nmode = \"send\"".parse().expect("toml"))
        .expect("relay");
    assert_eq!(
        say(&sending(), true),
        "Example/Widget: would send to host-b/surface:1"
    );
    for (config, owner, reason) in [
        (
            sending(),
            false,
            "this host is not [merge_queue] mutation_machine",
        ),
        (relay("enabled = false"), true, "the relay is disabled"),
        (no_lead, true, "no [relay.repo] lead is configured"),
    ] {
        assert_eq!(
            say(&config, owner),
            format!("Example/Widget: would not send: {reason}")
        );
    }
}

#[test]
fn a_preview_shows_a_reminder_that_is_due() {
    let host = told();
    let config = sending();
    let route = Route {
        relay: &config,
        owner: true,
        remind: Duration::days(7),
    };
    let later = host.now + Duration::days(7);
    let text = preview(host.dir.path(), &route, &report(2), later).expect("preview");
    assert!(
        text.contains("reminder, still open: Dependabot 2."),
        "{text}"
    );
}

#[test]
fn news_is_sent_instead_of_a_reminder_that_is_also_due() {
    let mut host = told();
    assert!(days(&mut host, &report(2), 6).is_empty());
    let message = host.day(&report(3)).expect("message");
    assert!(
        message.contains("new open findings: Dependabot 1."),
        "{message}"
    );
}
