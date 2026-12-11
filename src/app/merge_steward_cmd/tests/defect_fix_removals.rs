//! Defect-fix removals are honoured: the 2026-11-13 Generous-Corp/vellum#406
//! sequence. The coordinator removed head `ef8a1db2` with reason `defect-fix`
//! at 17:05:03Z; 40 seconds later the steward enqueued the same head again.
use chrono::{DateTime, Utc};

use super::*;
use crate::app::merge_steward_cmd::defect_fix_removals::{self, Cache, Reading};
use crate::app::merge_steward_cmd::pr_mutations::mutate_pr_with_recovery;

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
    let missing = defect_fix_removals::read(
        &temp.path().join("absent.jsonl"),
        &mut cache,
        at("2026-11-13T17:00:00Z"),
    );
    assert_eq!(missing.error, None);
    assert!(missing.removals.is_empty());
    let good = temp.path().join("queue-removals.jsonl");
    fs::write(&good, GUARD_LINES).expect("ledger");
    let read = defect_fix_removals::read(&good, &mut cache, at("2026-11-13T17:00:00Z"));
    assert_eq!(read.removals.len(), 1);
    // A directory cannot be read as a file: the last good read is honoured.
    let unreadable = temp.path().join("dir.jsonl");
    fs::create_dir_all(&unreadable).expect("dir");
    let fresh = defect_fix_removals::read(&unreadable, &mut cache, at("2026-11-13T17:10:00Z"));
    assert!(fresh.error.is_some());
    assert!(fresh.fresh_error, "ten minutes after the last good read");
    assert_eq!(
        fresh.removals.len(),
        1,
        "the cached removal is still honoured"
    );
    let stale = defect_fix_removals::read(&unreadable, &mut cache, at("2026-11-13T18:00:00Z"));
    assert!(!stale.fresh_error, "an old error is only logged");
    assert_eq!(stale.removals.len(), 1);
    assert!(stale.lines()[0].starts_with("queue-removals ledger unreadable"));
}

#[test]
fn a_fresh_error_holds_only_a_head_removed_since_the_last_good_read() {
    let reading = Reading {
        error: Some("EIO".to_owned()),
        last_good_at: Some(at("2026-11-13T17:00:00Z")),
        fresh_error: true,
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
    let stale = Reading {
        fresh_error: false,
        ..reading
    };
    assert!(!defect_fix_removals::unjudgeable(
        &stale,
        &queue("2026-11-13T17:05:03Z"),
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
        fresh_error: true,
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
    let reading = defect_fix_removals::read(&ledger_file, &mut cache, at("2026-11-13T17:05:43Z"));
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
