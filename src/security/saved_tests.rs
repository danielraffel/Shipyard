//! Saving, the gather schedule and `--last`. Everything here is invented.

use chrono::{DateTime, Duration, Utc};

use super::last::{self, LastStatus};
use super::saved::{self, SavedState};
use super::schedule::{DeliveryConfig, GatherPass, due, gather_due, host_offset};
use super::{DependabotAlert, RepoReport, Source};

const REPO: &str = "Example/Widget";

pub(super) fn at(time: &str) -> DateTime<Utc> {
    time.parse().expect("timestamp")
}

pub(super) fn start() -> DateTime<Utc> {
    at("2030-06-30T12:00:00Z")
}

pub(super) fn report(open: u64) -> RepoReport {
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

pub(super) fn config(enabled: bool) -> DeliveryConfig {
    DeliveryConfig {
        enabled,
        repos: vec![REPO.to_owned()],
        interval: Duration::hours(24),
        remind: Duration::days(7),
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

fn answer(state: &std::path::Path, now: DateTime<Utc>) -> (u8, LastStatus, String) {
    let last = last::read(state, &config(true), &[], now);
    let mut out = Vec::new();
    last.write_human(&mut out).expect("write");
    let text = String::from_utf8(out).expect("utf8");
    (last.exit_code(), last.repos[0].status, text)
}

#[test]
fn last_never_calls_a_missing_old_or_partial_result_clear() {
    let state = tempfile::tempdir().expect("dir");
    let dir = state.path();
    let (code, status, text) = answer(dir, start());
    assert_eq!((code, status), (9, LastStatus::Missing), "{text}");

    pass(dir, start(), &report(0));
    let later = |hours| start() + Duration::hours(hours);
    assert_eq!(answer(dir, later(5)).1, LastStatus::Clear);
    assert_eq!(answer(dir, later(5)).0, 0);
    for now in [later(73), later(-1)] {
        let (code, status, text) = answer(dir, now);
        assert_eq!((code, status), (9, LastStatus::Stale), "{text}");
    }

    pass(dir, later(48), &unreadable());
    let (code, status, text) = answer(dir, later(49));
    assert_eq!((code, status), (9, LastStatus::Incomplete), "{text}");
    assert!(text.contains("scans not readable"), "{text}");

    std::fs::write(saved::path(dir, REPO).expect("path"), "{").expect("write");
    let (code, status, _) = answer(dir, start());
    assert_eq!((code, status), (9, LastStatus::Unreadable));
}

#[test]
fn last_reports_what_was_open_even_when_old() {
    let state = tempfile::tempdir().expect("dir");
    pass(state.path(), start(), &report(3));
    let (code, status, text) = answer(state.path(), start() + Duration::hours(2));
    assert_eq!((code, status), (10, LastStatus::Open));
    assert!(
        text.contains("3 open (Dependabot 3), checked 2h ago"),
        "{text}"
    );
    assert!(!text.contains("left-pad"), "{text}");
    let (code, status, _) = answer(state.path(), start() + Duration::days(9));
    assert_eq!((code, status), (10, LastStatus::Stale));
}

#[test]
fn last_says_when_the_host_or_repository_is_not_gathered() {
    let state = tempfile::tempdir().expect("dir");
    let off = last::read(state.path(), &config(false), &[], start());
    assert_eq!(
        (off.exit_code(), off.opted_in, off.repos.len()),
        (9, false, 0)
    );
    let mut out = Vec::new();
    off.write_human(&mut out).expect("write");
    assert_eq!(String::from_utf8_lossy(&out).lines().count(), 1);

    let named = ["other/repo".to_owned()];
    let other = last::read(state.path(), &config(true), &named, start());
    assert_eq!(other.repos[0].status, LastStatus::NotListed);
    assert_eq!(other.exit_code(), 9);
}
