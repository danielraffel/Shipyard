//! Defect-fix removals are honoured: the 2026-11-13 Generous-Corp/vellum#406
//! sequence. The coordinator removed head `ef8a1db2` with reason `defect-fix`
//! at 17:05:03Z; 40 seconds later the steward enqueued the same head again.
use std::path::Path;

use chrono::{DateTime, Utc};

use super::*;
use crate::app::merge_steward_cmd::defect_fix_removals::{self, Cache, Reading};
use crate::app::merge_steward_cmd::pr_mutations::{
    defect_fix_refusal_live, mutate_pr_with_recovery,
};

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("time")
        .with_timezone(&Utc)
}

/// The guard's real line shape (keys as the queue-removal guard writes them).
const GUARD_LINES: &str = concat!(
    r#"{"argv": ["api", "graphql"], "at": "2026-10-24T19:49:26+00:00", "fix_pr": null, "host": "Daniels-M5-Studio", "note": "queued head is unreviewed", "reason": "defect-fix", "session": "s", "targets": [{"head": "197059FB3F00B59C5ED3279A89112F2B3924768F", "pr": 10920, "queue_state": "UNMERGEABLE", "repo": "Generous-Corp/pulp"}]}"#,
    "\n",
    r#"{"at": "2026-10-25T10:00:00+00:00", "reason": "superseded", "targets": [{"head": "aaaa", "pr": 1, "repo": "o/r"}]}"#,
    "\n",
    "not json\n",
    r#"{"at": "2026-10-25T10:00:00+00:00", "reason": "defect-fix", "targets": [{"pr": 2, "repo": "o/r"}]}"#,
    "\n",
);

#[test]
fn the_guard_ledger_is_parsed_defect_fix_only_and_malformed_lines_counted() {
    let (removals, skipped) = defect_fix_removals::parse(GUARD_LINES);
    assert_eq!(removals.len(), 1);
    assert_eq!(removals[0].pr, 10920);
    assert_eq!(removals[0].head, "197059fb3f00b59c5ed3279a89112f2b3924768f");
    assert_eq!(skipped, 2, "the non-JSON line and the target with no head");
}

/// No remote hosts: only the local ledger is read.
fn read_local_only(path: &Path, cache: &mut Cache, now: DateTime<Utc>) -> Reading {
    defect_fix_removals::read_fleet_with(&Ok(Vec::new()), path, cache, now, &|_: &str| {
        Err("no remote host expected".to_owned())
    })
}

/// One guard line removing `head` of `owner/repo#pr` for a defect.
fn removal_line(pr: u64, head: &str, at: &str, host: &str) -> String {
    format!(
        r#"{{"at": "{at}", "reason": "defect-fix", "host": "{host}", "targets": [{{"repo": "owner/repo", "pr": {pr}, "head": "{head}"}}]}}"#
    ) + "\n"
}

#[test]
fn a_correlated_void_preserves_an_independent_removal() {
    let temp = tempfile::tempdir().expect("temp");
    let path = temp.path().join("queue-removals.jsonl");
    let head = "a".repeat(40);
    defect_fix_removals::append_intent(
        &path,
        "o/r",
        7,
        &head,
        "provisional",
        at("2026-12-06T05:10:30Z"),
        "intent-7",
    )
    .expect("provisional");
    defect_fix_removals::append(
        &path,
        "o/r",
        7,
        &head,
        "independent",
        at("2026-12-06T05:10:31Z"),
    )
    .expect("independent");
    defect_fix_removals::append_void_intent(
        &path,
        "o/r",
        7,
        &head,
        "survived",
        at("2026-12-06T05:10:32Z"),
        "intent-7",
    )
    .expect("void");
    let mut cache = Cache::default();
    let reading = defect_fix_removals::read(&path, &mut cache, at("2026-12-06T05:10:33Z"));
    assert_eq!(
        reading
            .blocking("o/r", 7, &head)
            .and_then(|removal| removal.note.as_deref()),
        Some("independent")
    );
    assert_eq!(reading.removals.len(), 3);
}

#[test]
fn malformed_and_uncorrelated_voids_cannot_release_an_independent_removal() {
    let head = "a".repeat(40);
    let removal = serde_json::json!({"at":"2026-12-06T05:10:31Z", "reason":"defect-fix", "targets":[{"repo":"o/r","pr":7,"head":head}]}).to_string();
    for intent in [
        serde_json::Value::Null,
        serde_json::json!(""),
        serde_json::json!("  "),
        serde_json::json!(7),
    ] {
        let mut void = serde_json::json!({"at":"2026-12-06T05:10:32Z", "reason":"defect-fix-void", "targets":[{"repo":"o/r","pr":7,"head":head}]});
        void["intent"] = intent;
        let (removals, skipped) = defect_fix_removals::parse(&format!("{removal}\n{void}\n"));
        assert_eq!(skipped, 1);
        assert_eq!(removals.len(), 1);
        assert!(
            Reading {
                removals,
                ..Reading::default()
            }
            .blocking("o/r", 7, &head)
            .is_some()
        );
    }
}

#[test]
fn admission_and_who_agree_on_ordered_confirmation_and_voids() {
    let head = "a".repeat(40);
    let other_head = "c".repeat(40);
    let intent = format!("o/r#7@{}:1", "b".repeat(40));
    let other_intent = format!("o/r#7@{}:2", "b".repeat(40));
    let row = |reason, repo, pr, head: &str, intent: &str| {
        serde_json::json!({
            "at": "2026-12-06T05:10:30Z",
            "reason": reason,
            "intent": intent,
            "targets": [{"repo": repo, "pr": pr, "head": head}],
        })
        .to_string()
    };
    let provisional = row("defect-fix", "o/r", 7, &head, &intent);
    let confirmed = row("defect-fix-confirmed", "O/R", 7, &head, &intent);
    let voided = row("defect-fix-void", "O/R", 7, &head, &intent);
    let verify = |rows: &[String], token, attributed| {
        let text = rows.join("\n");
        let reading = Reading {
            removals: defect_fix_removals::parse(&text).0,
            ..Reading::default()
        };
        let refusal = reading.refusal("o/r", 7, &head, &StewardLedger::default());
        assert_eq!(refusal.as_ref().map(|(token, _)| token.as_str()), token);
        assert_eq!(
            crate::who::parse_ledgers("host", "", &text).0.len(),
            attributed
        );
    };
    let pending = Some(defect_fix_removals::PENDING);
    let uppercase_head = head.to_ascii_uppercase();
    verify(&[confirmed.clone(), provisional.clone()], pending, 0);
    for mismatch in [
        row("defect-fix-confirmed", "o/other", 7, &head, &intent),
        row("defect-fix-confirmed", "o/r", 8, &head, &intent),
        row("defect-fix-confirmed", "o/r", 7, &other_head, &intent),
        row("defect-fix-confirmed", "o/r", 7, &head, &other_intent),
        row("defect-fix-confirmed", "o/r", 7, &uppercase_head, &intent),
    ] {
        verify(&[provisional.clone(), mismatch], pending, 0);
    }
    verify(
        &[provisional.clone(), confirmed.clone()],
        Some("defect_fix_removed:defect-fix"),
        1,
    );
    verify(
        &[
            provisional.clone(),
            confirmed.clone(),
            row("defect-fix-void", "o/r", 7, &uppercase_head, &intent),
        ],
        Some("defect_fix_removed:defect-fix"),
        1,
    );
    verify(&[provisional, voided, confirmed], None, 0);
}

#[test]
fn concurrent_removal_appends_preserve_a_legacy_row_without_a_newline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("removals.jsonl");
    let alias = dir.path().join("alias.jsonl");
    let first = GUARD_LINES.lines().next().unwrap();
    fs::write(&path, first).unwrap();
    fs::hard_link(&path, &alias).unwrap();
    let now = at("2026-12-06T05:10:30Z");
    let head = "a".repeat(40);
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for pr in 1..=8 {
            let log = if pr % 2 == 0 { &path } else { &alias };
            let (barrier, head) = (&barrier, &head);
            scope.spawn(move || {
                barrier.wait();
                defect_fix_removals::append(log, "o/r", pr, head, "defect", now).unwrap();
            });
        }
    });
    let raw = fs::read_to_string(path).unwrap();
    assert_eq!(raw.lines().next(), Some(first));
    let (rows, skipped) = defect_fix_removals::parse(&raw);
    assert_eq!(skipped, 0);
    assert_eq!(rows.len(), 9);
    for pr in 1..=8 {
        assert!(rows.iter().any(|row| row.repo == "o/r" && row.pr == pr));
    }
}

#[test]
fn a_missing_ledger_is_no_record_and_an_unreadable_one_keeps_the_last_good_read() {
    let temp = tempfile::tempdir().expect("temp");
    let mut cache = Cache::default();
    let missing = read_local_only(
        &temp.path().join("absent.jsonl"),
        &mut cache,
        at("2026-11-13T17:00:00Z"),
    );
    assert_eq!(missing.error, None);
    assert!(missing.removals.is_empty());
    let good = temp.path().join("queue-removals.jsonl");
    fs::write(&good, GUARD_LINES).expect("ledger");
    let read = read_local_only(&good, &mut cache, at("2026-11-13T17:00:00Z"));
    assert_eq!(read.removals.len(), 1);
    assert_eq!(
        read.removals[0].host.as_deref(),
        Some("local"),
        "the source, not the line's own host"
    );
    // A directory cannot be read as a file: the last good read is honoured,
    // and the error never lapses into "no removals".
    let unreadable = temp.path().join("dir.jsonl");
    fs::create_dir_all(&unreadable).expect("dir");
    let later = read_local_only(&unreadable, &mut cache, at("2026-11-13T18:00:00Z"));
    assert!(later.error.is_some());
    assert_eq!(later.last_good_at, Some(at("2026-11-13T17:00:00Z")));
    assert_eq!(
        later.removals.len(),
        1,
        "the cached removal is still honoured"
    );
    assert!(later.lines()[0].starts_with("queue-removals ledger unreadable"));
}

/// A removal recorded on another host blocks its head here, tagged with the
/// ssh target that served it.
#[test]
fn a_remote_hosts_removal_blocks_its_head() {
    let temp = tempfile::tempdir().expect("temp");
    let head = "a".repeat(40);
    let line = removal_line(7, &head, "2026-12-06T10:00:00Z", "Some-Other-Name");
    let mut cache = Cache::default();
    let reading = defect_fix_removals::read_fleet_with(
        &Ok(vec!["m3".to_owned()]),
        &temp.path().join("absent.jsonl"),
        &mut cache,
        at("2026-12-06T10:01:00Z"),
        &|target: &str| {
            assert_eq!(target, "m3");
            Ok(line.clone())
        },
    );
    assert_eq!(reading.error, None);
    let removal = reading.blocking("owner/repo", 7, &head).expect("blocked");
    assert_eq!(removal.host.as_deref(), Some("m3"));
    assert!(reading.blocking("owner/repo", 7, &"b".repeat(40)).is_none());
}

/// One dead host: the local ledger and the hosts that answered are still
/// honoured, the dead host keeps only its own cached rows, `error` stays set
/// and the last good read does not move.
#[test]
fn a_partial_failure_keeps_the_rows_read_and_the_dead_hosts_cached_rows() {
    let temp = tempfile::tempdir().expect("temp");
    let local = temp.path().join("queue-removals.jsonl");
    let (local_head, m3_head, m5_head, m5_new) = (
        "1".repeat(40),
        "3".repeat(40),
        "5".repeat(40),
        "6".repeat(40),
    );
    let targets = || Ok(vec!["m3".to_owned(), "m5".to_owned()]);
    let mut cache = Cache::default();
    // A full good read at 10:00: m5 holds one row.
    let first = defect_fix_removals::read_fleet_with(
        &targets(),
        &local,
        &mut cache,
        at("2026-12-06T10:00:00Z"),
        &|target: &str| match target {
            "m5" => Ok(removal_line(5, &m5_head, "2026-12-06T09:00:00Z", "m5")),
            _ => Ok(String::new()),
        },
    );
    assert_eq!(first.error, None);
    // At 11:00 m5 is down; the local ledger and m3 have new rows.
    fs::write(
        &local,
        removal_line(1, &local_head, "2026-12-06T10:30:00Z", "x"),
    )
    .expect("local");
    let second = defect_fix_removals::read_fleet_with(
        &targets(),
        &local,
        &mut cache,
        at("2026-12-06T11:00:00Z"),
        &|target: &str| match target {
            "m3" => Ok(removal_line(3, &m3_head, "2026-12-06T10:40:00Z", "m3")),
            _ => Err("ssh: connect to host m5 port 22: Operation timed out".to_owned()),
        },
    );
    assert!(
        second
            .error
            .as_deref()
            .is_some_and(|e| e.contains("host m5"))
    );
    assert!(
        second.blocking("owner/repo", 1, &local_head).is_some(),
        "local row"
    );
    assert!(
        second.blocking("owner/repo", 3, &m3_head).is_some(),
        "m3 row"
    );
    assert!(
        second.blocking("owner/repo", 5, &m5_head).is_some(),
        "m5 cached row"
    );
    assert_eq!(second.last_good_at, Some(at("2026-12-06T10:00:00Z")));
    assert_eq!(
        cache.last_good_at.as_deref(),
        Some("2026-12-06T10:00:00+00:00")
    );
    // m3 then loses its row (the line was deleted) while m5 is still down:
    // m3's row goes, m5's cached row stays.
    let third = defect_fix_removals::read_fleet_with(
        &targets(),
        &local,
        &mut cache,
        at("2026-12-06T11:05:00Z"),
        &|target: &str| match target {
            "m3" => Ok(String::new()),
            _ => Err("down".to_owned()),
        },
    );
    assert!(third.blocking("owner/repo", 3, &m3_head).is_none());
    assert!(third.blocking("owner/repo", 5, &m5_head).is_some());
    // m5 answers again with a new row: its old row is replaced.
    let fourth = defect_fix_removals::read_fleet_with(
        &targets(),
        &local,
        &mut cache,
        at("2026-12-06T11:10:00Z"),
        &|target: &str| match target {
            "m5" => Ok(removal_line(5, &m5_new, "2026-12-06T11:01:00Z", "m5")),
            _ => Ok(String::new()),
        },
    );
    assert_eq!(fourth.error, None);
    assert!(fourth.blocking("owner/repo", 5, &m5_head).is_none());
    assert!(fourth.blocking("owner/repo", 5, &m5_new).is_some());
    assert_eq!(
        cache.last_good_at.as_deref(),
        Some("2026-12-06T11:10:00+00:00")
    );
}

/// An unreadable host table still reads the local ledger, and keeps every
/// cached remote row.
#[test]
fn an_unreadable_host_table_still_honours_the_local_ledger_and_the_cache() {
    let temp = tempfile::tempdir().expect("temp");
    let local = temp.path().join("queue-removals.jsonl");
    let (local_head, m5_head) = ("1".repeat(40), "5".repeat(40));
    let mut cache = Cache::default();
    defect_fix_removals::read_fleet_with(
        &Ok(vec!["m5".to_owned()]),
        &local,
        &mut cache,
        at("2026-12-06T10:00:00Z"),
        &|_: &str| Ok(removal_line(5, &m5_head, "2026-12-06T09:00:00Z", "m5")),
    );
    fs::write(
        &local,
        removal_line(1, &local_head, "2026-12-06T10:30:00Z", "x"),
    )
    .expect("local");
    let reading = defect_fix_removals::read_fleet_with(
        &Err("machine host config: bad toml".to_owned()),
        &local,
        &mut cache,
        at("2026-12-06T11:00:00Z"),
        &|_: &str| panic!("no host is read without a host table"),
    );
    assert!(reading.error.is_some());
    assert!(reading.blocking("owner/repo", 1, &local_head).is_some());
    assert!(reading.blocking("owner/repo", 5, &m5_head).is_some());
    assert_eq!(reading.last_good_at, Some(at("2026-12-06T10:00:00Z")));
}

/// The same ledger read twice (as `local` and over ssh, when this host is in
/// the host table) yields one row per removal; rows from different hosts
/// are joined.
#[test]
fn rows_from_every_host_are_joined_and_duplicates_dropped() {
    let temp = tempfile::tempdir().expect("temp");
    let local = temp.path().join("queue-removals.jsonl");
    let shared = removal_line(1, &"1".repeat(40), "2026-12-06T10:00:00Z", "m3");
    fs::write(&local, &shared).expect("local");
    let mut cache = Cache::default();
    let reading = defect_fix_removals::read_fleet_with(
        &Ok(vec!["m3".to_owned(), "m5".to_owned()]),
        &local,
        &mut cache,
        at("2026-12-06T10:01:00Z"),
        &|target: &str| match target {
            "m3" => Ok(shared.clone()),
            _ => Ok(removal_line(
                2,
                &"2".repeat(40),
                "2026-12-06T10:00:00Z",
                "m5",
            )),
        },
    );
    assert_eq!(reading.error, None);
    assert_eq!(reading.removals.len(), 2, "{:?}", reading.removals);
}

/// A steward ledger written before per-source times still loads, and its
/// last good read stands in for every source's.
#[test]
fn a_cache_from_before_per_source_times_still_loads() {
    let cache: Cache = serde_json::from_str(
        r#"{"last_good_at": "2026-12-06T10:00:00+00:00", "removals": [{"repo": "owner/repo", "pr": 5, "head": "5555", "reason": "defect-fix", "at": "2026-12-06T09:00:00Z", "host": "Daniels-M5-Studio"}]}"#,
    )
    .expect("old cache shape");
    assert!(cache.host_last_good_at.is_empty());
    let temp = tempfile::tempdir().expect("temp");
    let mut cache = cache;
    let reading = defect_fix_removals::read_fleet_with(
        &Ok(vec!["m5".to_owned()]),
        &temp.path().join("absent.jsonl"),
        &mut cache,
        at("2026-12-06T11:00:00Z"),
        &|_: &str| Err("down".to_owned()),
    );
    assert!(reading.blocking("owner/repo", 5, "5555").is_some());
    assert_eq!(reading.last_good_at, Some(at("2026-12-06T10:00:00Z")));
    // A later pass keeps that time for m5; a host added since, never read,
    // has no last good read.
    let later = defect_fix_removals::read_fleet_with(
        &Ok(vec!["m1".to_owned(), "m5".to_owned()]),
        &temp.path().join("absent.jsonl"),
        &mut cache,
        at("2026-12-06T11:05:00Z"),
        &|target: &str| match target {
            "m1" => Ok(String::new()),
            _ => Err("down".to_owned()),
        },
    );
    assert_eq!(later.last_good_at, Some(at("2026-12-06T10:00:00Z")));
    let added = defect_fix_removals::read_fleet_with(
        &Ok(vec!["m5".to_owned(), "m9".to_owned()]),
        &temp.path().join("absent.jsonl"),
        &mut cache,
        at("2026-12-06T11:10:00Z"),
        &|target: &str| match target {
            "m5" => Ok(String::new()),
            _ => Err("down".to_owned()),
        },
    );
    assert!(added.error.is_some());
    assert_eq!(added.last_good_at, None, "m9 was never read");
}

/// The ledger path is resolved as the guard resolves it.
#[test]
fn the_ledger_path_follows_the_guards_variables() {
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |key: &str| {
            pairs
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| std::ffi::OsString::from(value))
        }
    };
    let path = |pairs| defect_fix_removals::ledger_path_from(env(pairs));
    assert_eq!(
        path(&[("HOME", "/h")]),
        Path::new("/h/.local/state/shipyard/queue-removals.jsonl")
    );
    assert_eq!(
        path(&[("HOME", "/h"), ("XDG_STATE_HOME", "")]),
        Path::new("/h/.local/state/shipyard/queue-removals.jsonl")
    );
    assert_eq!(
        path(&[("HOME", "/h"), ("XDG_STATE_HOME", "/s")]),
        Path::new("/s/shipyard/queue-removals.jsonl")
    );
    assert_eq!(
        path(&[
            ("HOME", "/h"),
            ("XDG_STATE_HOME", "/s"),
            ("GHAPP_QUEUE_REMOVAL_LOG", "/x/removals.jsonl")
        ]),
        Path::new("/x/removals.jsonl")
    );
    assert_eq!(
        path(&[("HOME", "/h"), ("GHAPP_QUEUE_REMOVAL_LOG", "")]),
        Path::new("/h/.local/state/shipyard/queue-removals.jsonl")
    );
}

#[test]
fn a_fresh_error_holds_only_a_head_removed_since_the_last_good_read() {
    let reading = Reading {
        error: Some("EIO".to_owned()),
        last_good_at: Some(at("2026-11-13T17:00:00Z")),
        ..Reading::default()
    };
    let head = "e".repeat(40);
    let queue = |removed_at: &str| {
        serde_json::json!({"data": {"repository": {"pullRequest": {"timelineItems": {"nodes": [
            {"__typename": "RemovedFromMergeQueueEvent", "reason": "manual",
             "createdAt": removed_at, "beforeCommit": {"oid": head}}
        ]}}}}})
    };
    assert!(defect_fix_removals::unjudgeable(
        &reading,
        &queue("2026-11-13T17:05:03Z"),
        &head
    ));
    assert!(!defect_fix_removals::unjudgeable(
        &reading,
        &queue("2026-11-13T16:00:00Z"),
        &head
    ));
}

#[test]
fn an_unreadable_configured_host_fails_closed_without_a_prior_good_read() {
    let reading = Reading {
        error: Some("host m5studio: unreachable".to_owned()),
        ..Reading::default()
    };
    let head = "e".repeat(40);
    let queue = serde_json::json!({"data": {"repository": {"pullRequest": {
        "timelineItems": {"nodes": [{
            "__typename": "RemovedFromMergeQueueEvent",
            "createdAt": "2026-12-06T14:55:49Z",
            "beforeCommit": {"oid": head}
        }]}
    }}}});
    assert!(defect_fix_removals::unjudgeable(&reading, &queue, &head));
    // A head never removed from the queue is judged: one dead host with no
    // prior good read does not hold every admission.
    let never_removed = serde_json::json!({"data": {"repository": {"pullRequest": {
        "timelineItems": {"nodes": []}
    }}}});
    assert!(!defect_fix_removals::unjudgeable(
        &reading,
        &never_removed,
        &head
    ));
}

/// The same hold for a removal in GitHub's real shape: `beforeCommit` is the
/// merge-group commit, with the head as its second parent. A removal of
/// another head's group does not hold this one.
#[test]
fn a_fresh_error_holds_a_head_removed_from_a_merge_group() {
    let reading = Reading {
        error: Some("EIO".to_owned()),
        last_good_at: Some(at("2026-11-13T17:00:00Z")),
        ..Reading::default()
    };
    let head = "e".repeat(40);
    let queue = |removed: &str| {
        serde_json::json!({"data": {"repository": {"pullRequest": {"timelineItems": {"nodes": [
            {"__typename": "RemovedFromMergeQueueEvent", "reason": "failed_checks",
             "createdAt": "2026-11-13T17:05:03Z",
             "beforeCommit": {"oid": "1".repeat(40), "parents": {"nodes": [
                 {"oid": "c".repeat(40)}, {"oid": removed}]}}}
        ]}}}}})
    };
    assert!(defect_fix_removals::unjudgeable(
        &reading,
        &queue(&head),
        &head
    ));
    assert!(!defect_fix_removals::unjudgeable(
        &reading,
        &queue(&"f".repeat(40)),
        &head
    ));
}

/// The #406 sequence through the steward's admission: the removal is
/// recorded at 17:05:03Z, the pass at 17:05:43Z reads it and refuses to put
/// the same head back, before reading anything from GitHub. A new head goes
/// on to the usual admission.
#[cfg(unix)]
#[test]
fn a_defect_fix_removal_refuses_re_enqueue_of_that_head_and_a_new_head_proceeds() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let actions = fake_gh(
        &temp,
        &format!(
            "printf '%s\\n' \"$*\" >> '{}'\necho 'no read expected' >&2\nexit 2",
            log.display()
        ),
    );
    let pr = ready_pr();
    let mut observation = observation_for(pr.clone(), true);
    observation.repo = "Generous-Corp/vellum".to_owned();
    let ledger_file = temp.path().join("queue-removals.jsonl");
    let syncs = crate::durable_file::syncs_on_this_thread();
    defect_fix_removals::append(
        &ledger_file,
        "Generous-Corp/vellum",
        pr.fact.number,
        &pr.fact.head_sha,
        "framework-trusted-judge failed before framework-trusted-verify was posted",
        at("2026-11-13T17:05:03Z"),
    )
    .expect("append");
    assert_eq!(crate::durable_file::syncs_on_this_thread() - syncs, 2);
    let mut cache = Cache::default();
    let reading = read_local_only(&ledger_file, &mut cache, at("2026-11-13T17:05:43Z"));
    let control = mutation_control(&temp, "studio", "studio");
    let ledger_path = temp.path().join("ledger.json");
    let mut context = mutation_apply_context(&actions, &observation, &ledger_path, &control);
    context.defect_fix = Some(&reading);
    let mut ledger = StewardLedger::default();
    let (mutation, error) = mutate_pr_with_recovery(
        &context,
        &pr,
        &queue_policy(),
        &StewardDecision::ArmMergeQueue,
        &mut ledger,
        false,
    );
    assert_eq!(mutation.as_deref(), Some("defect_fix_removed:defect-fix"));
    assert_eq!(error, None);
    assert!(
        fs::read_to_string(&log).unwrap_or_default().is_empty(),
        "refused before any read or mutation"
    );
    // A new head of the same pull request is not blocked: it goes on to the
    // usual admission (here, the fake's first read fails).
    let mut moved = pr.clone();
    moved.fact.head_sha = "f".repeat(40);
    let (mutation, _error) = mutate_pr_with_recovery(
        &context,
        &moved,
        &queue_policy(),
        &StewardDecision::ArmMergeQueue,
        &mut ledger,
        false,
    );
    assert_ne!(mutation.as_deref(), Some("defect_fix_removed:defect-fix"));
    assert!(
        !fs::read_to_string(&log).unwrap_or_default().is_empty(),
        "the new head reached the usual admission reads"
    );
}

#[test]
fn a_refused_row_reads_defect_fix_removed_with_the_repair_lane_next() {
    let pr = ready_pr();
    let reading = Reading {
        removals: defect_fix_removals::parse(&format!(
            r#"{{"at": "2026-11-13T17:05:03Z", "reason": "defect-fix", "host": "m3", "note": "doomed group", "targets": [{{"repo": "owner/repo", "pr": {}, "head": "{}"}}]}}"#,
            pr.fact.number, pr.fact.head_sha
        ))
        .0,
        ..Reading::default()
    };
    let mut reports = vec![PrReport {
        number: pr.fact.number,
        head_sha: pr.fact.head_sha.clone(),
        decision: StewardDecision::ArmMergeQueue,
        mutation: None,
        error: None,
        blocked: crate::app::merge_steward_cmd::blocked_on::Stall::default(),
        required_checks: Vec::new(),
    }];
    crate::app::merge_steward_cmd::merge_group_stall::annotate_defect_fix(
        &reading,
        "owner/repo",
        &StewardLedger::default(),
        &mut reports,
    );
    assert_eq!(
        reports[0].blocked.blocked_on,
        "defect_fix_removed:defect-fix"
    );
    assert_eq!(
        reports[0]
            .blocked
            .next_action
            .as_ref()
            .map(|next| next.actor),
        Some(crate::app::merge_steward_cmd::next_action::Actor::Repair)
    );
    assert!(
        reports[0]
            .blocked
            .blocked_detail
            .as_deref()
            .is_some_and(|detail| detail.contains("from m3: doomed group"))
    );
}

/// While a host stays unreadable the live check keeps holding a head
/// removed from the queue after the last good read, an hour later as much as
/// a minute later: the hold does not lapse after 30 minutes.
#[cfg(unix)]
#[test]
fn the_unjudged_hold_persists_past_thirty_minutes() {
    let temp = tempfile::tempdir().expect("temp");
    let pr = ready_pr();
    let removed_at = (Utc::now() - chrono::Duration::minutes(50)).to_rfc3339();
    let queue = serde_json::json!({"data": {"repository": {"pullRequest": {"timelineItems": {"nodes": [
        {"__typename": "RemovedFromMergeQueueEvent", "reason": "manual",
         "createdAt": removed_at, "beforeCommit": {"oid": pr.fact.head_sha}}
    ]}}}}});
    let actions = fake_gh(
        &temp,
        &format!(
            "case \"$*\" in *graphql*) printf '%s' '{queue}'; exit 0;; esac\necho unexpected >&2\nexit 2"
        ),
    );
    let observation = observation_for(pr.clone(), true);
    let reading = Reading {
        error: Some("host m5: ssh: connect timed out".to_owned()),
        last_good_at: Some(Utc::now() - chrono::Duration::minutes(90)),
        ..Reading::default()
    };
    let control = mutation_control(&temp, "studio", "studio");
    let ledger_path = temp.path().join("ledger.json");
    let mut context = mutation_apply_context(&actions, &observation, &ledger_path, &control);
    context.defect_fix = Some(&reading);
    let refused = defect_fix_refusal_live(&context, &pr, &StewardLedger::default());
    assert_eq!(
        refused.and_then(|(token, _)| token).as_deref(),
        Some("defect_fix_ledger_unjudged")
    );
}

#[test]
fn a_disappeared_local_ledger_keeps_known_removals_until_an_explicit_empty_read() {
    let temp = tempfile::tempdir().expect("temp");
    let path = temp.path().join("removals");
    let mut cache = Cache::default();
    let now = at("2026-12-06T10:00:00Z");
    fs::write(
        &path,
        removal_line(7, &"a".repeat(40), &now.to_rfc3339(), "local"),
    )
    .expect("row");
    read_local_only(&path, &mut cache, now);
    let saved = cache.clone();
    fs::remove_file(&path).expect("remove");
    let missing = read_local_only(&path, &mut cache, now + chrono::Duration::minutes(1));
    assert!(missing.error.is_some());
    assert_eq!(cache, saved);
    assert!(missing.blocking("owner/repo", 7, &"a".repeat(40)).is_some());
    fs::write(&path, "").expect("explicit clear");
    let cleared = read_local_only(&path, &mut cache, now + chrono::Duration::minutes(2));
    assert!(cleared.error.is_none());
    assert!(cleared.removals.is_empty());
}

#[cfg(unix)]
#[test]
fn a_dangling_local_ledger_is_unreadable_even_without_cached_rows() {
    let temp = tempfile::tempdir().expect("temp");
    let path = temp.path().join("removals");
    std::os::unix::fs::symlink(temp.path().join("missing"), &path).expect("symlink");
    let reading = read_local_only(&path, &mut Cache::default(), Utc::now());
    assert!(reading.error.is_some());
}
