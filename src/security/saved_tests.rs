//! Saving and the gather schedule. Everything here is invented.

use chrono::{DateTime, Duration, Utc};

use super::saved::{self, SavedState, SourceKind};
use super::scans::{ScanConfig, ScanStatus};
use super::schedule::{DeliveryConfig, GatherPass, due, gather_due, host_offset, pass_with};
use super::{
    Advisory, CodeAlert, DependabotAlert, PinResult, PinStatus, RepoReport, RuleGroup, Source,
};

const REPO: &str = "Example/Widget";

fn at(time: &str) -> DateTime<Utc> {
    time.parse().expect("timestamp")
}

fn start() -> DateTime<Utc> {
    at("2030-06-30T12:00:00Z")
}

fn report(open: u64) -> RepoReport {
    let alerts = (1..=open)
        .map(|number| DependabotAlert {
            number,
            package: "left-pad".to_owned(),
            manifest: "Cargo.lock".to_owned(),
            severity: "high".to_owned(),
            first_patched_version: None,
            url: String::new(),
        })
        .collect();
    RepoReport {
        repo: REPO.to_owned(),
        default_branch: Some("main".to_owned()),
        dependabot: Source::read(alerts, None),
        code_scanning: Source::read(Vec::new(), None),
        scans: Source::read(Vec::new(), None),
        known_vulnerabilities: Source::read(Vec::new(), None),
    }
}

fn unreadable() -> RepoReport {
    RepoReport {
        scans: Source::unavailable("HTTP 502: Bad Gateway"),
        ..report(0)
    }
}

fn config(enabled: bool) -> DeliveryConfig {
    DeliveryConfig {
        enabled,
        repos: vec![REPO.to_owned()],
        interval: Duration::hours(24),
    }
}

/// Run one pass and say how many reads it made.
fn pass(state: &std::path::Path, now: DateTime<Utc>, answer: &RepoReport) -> usize {
    let mut reads = 0;
    gather_due(state, &config(true), &[], "host-a", now, &mut |_| {
        reads += 1;
        answer.clone()
    });
    reads
}

#[test]
fn a_host_that_has_not_opted_in_reads_and_writes_nothing() {
    let state = tempfile::tempdir().expect("dir");
    let repos = [REPO.to_owned()];
    let done = gather_due(
        state.path(),
        &config(false),
        &repos,
        "host-a",
        start(),
        &mut |_| panic!("read"),
    );
    assert_eq!(done, GatherPass::default());
    assert!(!state.path().join("security").exists());
}

#[test]
fn the_saved_file_is_private_and_named_without_case() {
    let state = tempfile::tempdir().expect("dir");
    let path = saved::path(state.path(), REPO).expect("path");
    assert!(path.ends_with("security/example__widget.json"));
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    std::fs::write(&path, "not json").expect("write");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("mode");
    }
    assert!(saved::load(state.path(), REPO).is_err());
    assert_eq!(pass(state.path(), start(), &report(2)), 1);
    let saved = saved::load(state.path(), REPO)
        .expect("load")
        .expect("saved");
    assert_eq!(saved.observation.expect("observation").open(), 2);
    assert_eq!(saved.report["dependabot"]["items"][0]["number"], 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).expect("file").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    assert!(saved::path(state.path(), "../x").is_err());
}

#[test]
fn a_full_read_waits_for_the_next_interval() {
    let state = tempfile::tempdir().expect("dir");
    let offset = host_offset("host-a", Duration::hours(24));
    // Just after one of this host's boundaries.
    let begin = at("2030-06-30T00:00:00Z") + Duration::seconds(offset + 60);
    assert_eq!(pass(state.path(), begin, &report(0)), 1);
    assert_eq!(
        pass(state.path(), begin + Duration::hours(23), &report(0)),
        0
    );
    assert_eq!(
        pass(state.path(), begin + Duration::hours(24), &report(0)),
        1
    );
}

#[test]
fn an_unread_source_is_retried_hourly_three_times_at_most() {
    let state = tempfile::tempdir().expect("dir");
    let offset = host_offset("host-a", Duration::hours(24));
    let begin = at("2030-06-30T00:00:00Z") + Duration::seconds(offset + 60);
    let after = |minutes| begin + Duration::minutes(minutes);
    assert_eq!(pass(state.path(), begin, &unreadable()), 1);
    assert_eq!(pass(state.path(), after(59), &unreadable()), 0);
    assert_eq!(pass(state.path(), after(60), &unreadable()), 1);
    assert_eq!(pass(state.path(), after(120), &unreadable()), 1);
    assert_eq!(pass(state.path(), after(600), &unreadable()), 0);
    assert_eq!(pass(state.path(), after(24 * 60), &unreadable()), 1);
}

#[test]
fn an_attempt_is_counted_before_it_reads() {
    let state = tempfile::tempdir().expect("dir");
    gather_due(
        state.path(),
        &config(true),
        &[],
        "host-a",
        start(),
        &mut |_| {
            let saved = saved::load(state.path(), REPO)
                .expect("load")
                .expect("saved");
            assert_eq!((saved.attempts, saved.observation), (1, None));
            report(0)
        },
    );
    // A read that never finished is tried again, after the hour.
    let mut saved = saved::load(state.path(), REPO)
        .expect("load")
        .expect("saved");
    saved.observation = None;
    let interval = Duration::hours(24);
    let offset = host_offset("host-a", interval);
    let soon = start() + Duration::minutes(1);
    assert_eq!(due(Some(&saved), soon, interval, offset), None);
}

#[test]
fn a_feature_that_is_off_is_not_an_outage() {
    for (reason, expected) in [
        (
            "HTTP 403: Dependabot alerts are disabled for this repository.",
            SavedState::NotSetUp,
        ),
        ("HTTP 404: no analysis found", SavedState::NotSetUp),
        ("no analysis recorded for main", SavedState::NotSetUp),
        (
            "HTTP 403: Advanced Security must be enabled for this repository",
            SavedState::NotSetUp,
        ),
        ("HTTP 404: Not Found", SavedState::Unavailable),
        (
            "HTTP 403: Resource not accessible by integration",
            SavedState::Unavailable,
        ),
        (
            "repository unreadable: HTTP 404: no analysis found",
            SavedState::Unavailable,
        ),
    ] {
        let seen = saved::Observation::of(
            &RepoReport {
                dependabot: Source::unavailable(reason),
                ..report(0)
            },
            start(),
        );
        let state = seen.sources[&saved::SourceKind::Dependabot].state;
        assert_eq!(state, expected, "{reason}");
        assert_eq!(state.worth_retrying(), expected == SavedState::Unavailable);
    }
}

#[test]
fn hosts_start_at_different_points_in_the_interval() {
    let day = Duration::hours(24);
    let offsets = ["m1", "m3", "m5", "studio"].map(|host| host_offset(host, day));
    let distinct: std::collections::BTreeSet<_> = offsets.iter().collect();
    assert_eq!(distinct.len(), offsets.len());
    assert!(offsets.iter().all(|offset| (0..86_400).contains(offset)));
}

#[test]
fn delivery_config_is_off_daily_and_daemon_wide_unless_said() {
    let dir = tempfile::tempdir().expect("dir");
    let read = |text: &str| {
        std::fs::write(dir.path().join("config.toml"), text).expect("write");
        let config =
            crate::config::LoadedConfig::load_machine_global_from_dir(dir.path().to_path_buf())
                .expect("config");
        DeliveryConfig::from_config(&config)
    };
    let unsaid = read("");
    assert!(!unsaid.enabled && unsaid.repos.is_empty());
    assert_eq!(unsaid.interval, Duration::hours(24));
    let said = read("[security.delivery]\nenabled = true\nrepos = [\"a/b\"]\ninterval_hours = 6\n");
    assert!(said.enabled);
    assert_eq!(said.repos, ["a/b"]);
    assert_eq!(said.interval, Duration::hours(6));
    for (hours, kept) in [("0", 1), ("1000", 168)] {
        let text = format!("[security.delivery]\ninterval_hours = {hours}\n");
        assert_eq!(read(&text).interval, Duration::hours(kept));
    }
}

/// One Dependabot alert, two code alerts, three unhealthy scans of four and
/// four unreviewed advisories.
fn every_source() -> RepoReport {
    let alert = |number| CodeAlert {
        number,
        path: "a.c:1".to_owned(),
        age_days: None,
        url: String::new(),
    };
    let scan = |category: &str, status| ScanConfig {
        tool: "T".to_owned(),
        analysis_key: "k".to_owned(),
        category: category.to_owned(),
        environment: "{}".to_owned(),
        status,
        last_result_at: start(),
        commit_sha: String::new(),
        error: None,
        warning: None,
        identity: category.to_owned(),
    };
    let advisory = |n: u32| Advisory {
        id: format!("OSV-{n}"),
        aliases: Vec::new(),
        summary: String::new(),
        reviewed_reason: None,
    };
    RepoReport {
        code_scanning: Source::read(
            vec![RuleGroup {
                tool: "T".to_owned(),
                rule: "r".to_owned(),
                severity: "high".to_owned(),
                alerts: vec![alert(7), alert(8)],
            }],
            None,
        ),
        scans: Source::read(
            vec![
                scan("a", ScanStatus::Broken),
                scan("b", ScanStatus::Stale),
                scan("c", ScanStatus::RetiredOrStale),
                scan("d", ScanStatus::Ok),
            ],
            None,
        ),
        known_vulnerabilities: Source::read(
            vec![PinResult {
                name: "lib".to_owned(),
                version: "1".to_owned(),
                repository: String::new(),
                status: PinStatus::AdvisoryFound,
                note: None,
                open: (1..=4).map(advisory).collect(),
                reviewed: vec![advisory(9)],
            }],
            None,
        ),
        ..report(1)
    }
}

#[test]
fn each_source_is_counted_under_its_own_name() {
    let seen = saved::Observation::of(&every_source(), start());
    let counts: Vec<(SourceKind, usize)> = seen
        .sources
        .iter()
        .map(|(kind, source)| (*kind, source.open))
        .collect();
    assert_eq!(
        counts,
        [
            (SourceKind::Dependabot, 1),
            (SourceKind::CodeScanning, 2),
            (SourceKind::Scans, 3),
            (SourceKind::Pins, 4),
        ]
    );
    assert_eq!(seen.gathered_at, start());
}

#[test]
fn the_other_ways_of_saying_a_feature_is_off_are_known() {
    for reason in [
        "HTTP 403: Code scanning is not enabled for this repository.",
        "HTTP 403: Code Security must be enabled for this repository",
    ] {
        let mut answer = report(0);
        answer.code_scanning = Source::unavailable(reason);
        let seen = saved::Observation::of(&answer, start());
        assert_eq!(
            seen.sources[&SourceKind::CodeScanning].state,
            SavedState::NotSetUp,
            "{reason}"
        );
    }
}

#[test]
fn a_saved_file_of_another_schema_is_not_used() {
    let state = tempfile::tempdir().expect("dir");
    pass(state.path(), start(), &report(0));
    let path = saved::path(state.path(), REPO).expect("path");
    let text = std::fs::read_to_string(&path).expect("read");
    std::fs::write(&path, text.replace("saved/v1", "saved/v0")).expect("write");
    assert!(saved::load(state.path(), REPO).is_err());
}

#[test]
fn a_pass_falls_back_to_the_daemons_repositories_and_counts_failures() {
    let state = tempfile::tempdir().expect("dir");
    let mut unlisted = config(true);
    unlisted.repos = Vec::new();
    let repos = [REPO.to_owned(), "not a repository".to_owned()];
    let done = gather_due(
        state.path(),
        &unlisted,
        &repos,
        "host-a",
        start(),
        &mut |_| report(0),
    );
    assert_eq!(
        done,
        GatherPass {
            gathered: 1,
            failed: 1
        }
    );
    assert!(saved::load(state.path(), REPO).expect("load").is_some());
}

#[test]
fn the_daemon_pass_reads_machine_config_and_starts_where_the_host_name_says() {
    let global = tempfile::tempdir().expect("dir");
    let write = |text: &str| {
        std::fs::write(global.path().join("config.toml"), text).expect("write");
    };
    let repos = [REPO.to_owned()];
    let run = |state: &std::path::Path, now| {
        pass_with(global.path(), state, &repos, now, &mut |_, _| report(0))
    };

    write("");
    let state = tempfile::tempdir().expect("dir");
    assert_eq!(run(state.path(), start()), GatherPass::default());

    write("[security.delivery]\nenabled = true\n[relay]\nhost_name = \"host-a\"\n");
    let offset = host_offset("host-a", Duration::hours(24));
    let boundary = at("2030-06-30T00:00:00Z") + Duration::seconds(offset);
    let day = boundary.timestamp() - offset;
    // Either side of this host's boundary, which no other offset satisfies.
    for (now, cycle) in [
        (boundary - Duration::seconds(1), day / 86_400 - 1),
        (boundary, day / 86_400),
    ] {
        let state = tempfile::tempdir().expect("dir");
        assert_eq!(run(state.path(), now).gathered, 1);
        let saved = saved::load(state.path(), REPO)
            .expect("load")
            .expect("saved");
        assert_eq!(saved.cycle, cycle);
    }

    write("not toml [");
    assert_eq!(run(state.path(), start()).failed, 1);
}
