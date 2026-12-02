use super::*;
use crate::identity::RuntimeMode;
use crate::paths::RuntimePaths;
use fs2::FileExt;
use std::fs::OpenOptions;
use std::sync::mpsc;
use std::time::Duration;

fn now() -> DateTime<Utc> {
    Utc::now()
}

fn pass(state: &Path, repo: &str, epoch: Option<u64>, memory: &mut Memory) -> PassClamp {
    evaluate(state, repo, epoch, memory, &LabelRead::NotRead)
}

#[test]
fn off_writes_the_file_and_one_switch_row() {
    let state = tempfile::tempdir().expect("temp");
    let file = write_off(state.path(), "o/r", Level::Off, "travel", now()).expect("off");
    assert_eq!(
        read_file(state.path(), "o/r"),
        FileRead::Valid(file.clone())
    );
    let rows = read_switch(state.path()).expect("log");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].action.as_str(), rows[0].id.as_str()),
        ("off", file.id.as_str())
    );
    // Atomic: no temp file is left beside it.
    let mut names: Vec<String> = std::fs::read_dir(state_subdir(state.path()))
        .expect("dir")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["o__r.clamp.json", SWITCH_LOG, SWITCH_LOCK],
        "{names:?}"
    );
}

#[test]
fn no_clamp_means_no_clamp() {
    let state = tempfile::tempdir().expect("temp");
    let mut memory = Memory::default();
    let clamp = pass(state.path(), "o/r", Some(0), &mut memory);
    assert!(!clamp.clamped());
    assert!(memory.is_empty());
}

#[test]
fn a_clamp_is_bound_to_the_base_epoch_and_lifted_only_by_a_higher_one() {
    let state = tempfile::tempdir().expect("temp");
    write_off(state.path(), "o/r", Level::Off, "travel", now()).expect("off");
    let mut memory = Memory::default();
    assert_eq!(
        pass(state.path(), "o/r", Some(5), &mut memory).level,
        Some(Level::Off)
    );
    assert_eq!(
        memory.bound.values().next().map(|bound| bound.epoch),
        Some(5)
    );
    // The same epoch keeps it.
    assert!(pass(state.path(), "o/r", Some(5), &mut memory).clamped());
    // A higher epoch on the base (a reviewed pull request) lifts it, and the
    // file left behind does not bind it again.
    assert!(!pass(state.path(), "o/r", Some(6), &mut memory).clamped());
    assert!(!pass(state.path(), "o/r", Some(6), &mut memory).clamped());
    assert_eq!(memory.released.len(), 1);
}

#[test]
fn deleting_the_clamp_file_does_not_lift_it() {
    let state = tempfile::tempdir().expect("temp");
    write_off(state.path(), "o/r", Level::Off, "travel", now()).expect("off");
    let mut memory = Memory::default();
    assert!(pass(state.path(), "o/r", Some(1), &mut memory).clamped());
    std::fs::remove_file(clamp_path(state.path(), "o/r")).expect("rm");
    let after = pass(state.path(), "o/r", Some(1), &mut memory);
    assert!(after.clamped(), "{after:?}");
    assert!(
        after
            .findings
            .iter()
            .any(|finding| finding.starts_with("autonomy_clamp_missing")),
        "{after:?}"
    );
}

#[test]
fn a_clamp_deleted_before_the_steward_read_it_still_binds_from_the_log() {
    let state = tempfile::tempdir().expect("temp");
    write_off(state.path(), "o/r", Level::Off, "travel", now()).expect("off");
    std::fs::remove_file(clamp_path(state.path(), "o/r")).expect("rm");
    let mut memory = Memory::default();
    assert!(pass(state.path(), "o/r", Some(2), &mut memory).clamped());
}

#[test]
fn resume_lifts_a_manual_clamp_through_its_log_row() {
    let state = tempfile::tempdir().expect("temp");
    let file = write_off(state.path(), "o/r", Level::Off, "travel", now()).expect("off");
    let mut memory = Memory::default();
    assert!(pass(state.path(), "o/r", Some(1), &mut memory).clamped());
    assert_eq!(
        resume(state.path(), "o/r", "back", now()).expect("resume"),
        Resumed::Lifted {
            ids: vec![file.id.clone()],
            stop_rule: Vec::new(),
        }
    );
    assert_eq!(read_file(state.path(), "o/r"), FileRead::Absent);
    assert!(!pass(state.path(), "o/r", Some(1), &mut memory).clamped());
    assert!(memory.released.contains(&file.id));
    // Off then resume before any pass: never in force.
    let state = tempfile::tempdir().expect("temp");
    write_off(state.path(), "o/r", Level::Off, "x", now()).expect("off");
    resume(state.path(), "o/r", "y", now()).expect("resume");
    assert!(!pass(state.path(), "o/r", Some(1), &mut Memory::default()).clamped());
}

#[test]
fn resume_waits_for_an_exclusive_writer_domain_holder_before_its_snapshot() {
    // Use a state directory under the test runtime root so the production
    // writer-domain lease is active, just as it is for the real steward.
    let runtime = RuntimePaths::current(RuntimeMode::Shipyard);
    std::fs::create_dir_all(&runtime.state_dir).expect("runtime state");
    let state = tempfile::tempdir_in(&runtime.state_dir).expect("state");
    let first = write_off(state.path(), "o/r", Level::Off, "first", now()).expect("off");

    let lock_path = runtime.state_dir.join(".sandbox-writer-domain.lock");
    let exclusive = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("writer-domain lock");
    exclusive.lock_exclusive().expect("exclusive lock");

    let state_path = state.path().to_owned();
    let (snapshot_tx, snapshot_rx) = mpsc::channel();
    let resume_thread = std::thread::spawn(move || {
        resume_for_test(&state_path, "o/r", "back", now(), || {
            snapshot_tx.send(()).expect("snapshot signal");
        })
        .expect("resume")
    });

    // A correctly ordered resume is blocked before its snapshot. The old
    // ordering signalled here while holding no lease, then could remove the
    // replacement clamp after the lease was released.
    assert!(
        snapshot_rx
            .recv_timeout(Duration::from_millis(100))
            .is_err(),
        "resume read the clamp before acquiring the writer lease"
    );

    let second = ClampFile {
        id: "second".to_owned(),
        repo: "o/r".to_owned(),
        reason: "second".to_owned(),
        at: now(),
        ..first.clone()
    };
    crate::durable_file::replace_json(&clamp_path(state.path(), "o/r"), &second, true)
        .expect("replacement clamp");
    append_row(
        state.path(),
        &SwitchRow {
            at: second.at,
            action: "off".to_owned(),
            repo: second.repo.clone(),
            id: second.id.clone(),
            level: second.level,
            origin: second.origin,
            reason: second.reason.clone(),
            host: second.host.clone(),
            session: second.session.clone(),
        },
    )
    .expect("replacement row");

    exclusive.unlock().expect("unlock writer domain");
    snapshot_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("resume snapshot after lease");
    let outcome = resume_thread.join().expect("resume thread");
    match outcome {
        Resumed::Lifted { ids, .. } => assert!(ids.contains(&second.id), "{ids:?}"),
        other => panic!("{other:?}"),
    }
}

/// `off` and `resume` exclude each other (1847-r3-f1). A real `write_off`
/// started on another thread after `resume` took its snapshot waits until
/// `resume` returns, so `resume` never removes the newer clamp's file.
#[test]
fn a_concurrent_off_waits_for_resume_and_its_clamp_survives() {
    // Under the test runtime root, so the writer-domain lease is live for
    // both sides as it is on the steward host.
    let runtime = RuntimePaths::current(RuntimeMode::Shipyard);
    std::fs::create_dir_all(&runtime.state_dir).expect("runtime state");
    let state = tempfile::tempdir_in(&runtime.state_dir).expect("state");
    let start = now();
    let first = write_off(state.path(), "o/r", Level::Off, "first", start).expect("off");

    let state_path = state.path().to_owned();
    let (done_tx, done_rx) = mpsc::channel();
    let mut off_thread = None;
    let outcome = resume_for_test(state.path(), "o/r", "back", now(), || {
        let state_path = state_path.clone();
        off_thread = Some(std::thread::spawn(move || {
            let second = write_off(
                &state_path,
                "o/r",
                Level::Off,
                "second",
                start + chrono::Duration::seconds(1),
            );
            done_tx.send(()).expect("done signal");
            second
        }));
        assert!(
            done_rx.recv_timeout(Duration::from_millis(750)).is_err(),
            "a concurrent off finished while resume held its snapshot"
        );
    })
    .expect("resume");
    let second = off_thread
        .expect("off thread")
        .join()
        .expect("off thread")
        .expect("second off");
    assert_ne!(first.id, second.id);
    assert_eq!(
        outcome,
        Resumed::Lifted {
            ids: vec![first.id.clone()],
            stop_rule: Vec::new(),
        }
    );
    assert_eq!(
        read_file(state.path(), "o/r"),
        FileRead::Valid(second.clone())
    );
    let mut memory = Memory::default();
    assert!(pass(state.path(), "o/r", Some(1), &mut memory).clamped());
    assert_eq!(
        resume(state.path(), "o/r", "back again", now()).expect("resume"),
        Resumed::Lifted {
            ids: vec![second.id],
            stop_rule: Vec::new(),
        }
    );
    assert!(!pass(state.path(), "o/r", Some(1), &mut memory).clamped());
}

#[test]
fn resume_never_lifts_a_stop_rule_clamp() {
    let state = tempfile::tempdir().expect("temp");
    let mut file = write_off(state.path(), "o/r", Level::Off, "tripped", now()).expect("off");
    file.origin = Origin::StopRule;
    crate::durable_file::replace_json(&clamp_path(state.path(), "o/r"), &file, true)
        .expect("rewrite");
    let mut memory = Memory::default();
    assert!(pass(state.path(), "o/r", Some(1), &mut memory).clamped());
    assert_eq!(
        resume(state.path(), "o/r", "no", now()).expect("resume"),
        Resumed::StopRule {
            ids: vec![file.id.clone()]
        }
    );
    // A forged resume row for it is ignored too.
    append_row(
        state.path(),
        &SwitchRow {
            at: now(),
            action: "resume".to_owned(),
            repo: "o/r".to_owned(),
            id: file.id,
            level: Level::Off,
            origin: Origin::StopRule,
            reason: "forged".to_owned(),
            host: "h".to_owned(),
            session: None,
        },
    )
    .expect("row");
    assert!(pass(state.path(), "o/r", Some(1), &mut memory).clamped());
    assert!(!pass(state.path(), "o/r", Some(2), &mut memory).clamped());
}

#[test]
fn a_malformed_clamp_means_off() {
    for body in [
        "not json",
        r#"{"schema":1}"#,
        r#"{"schema":1,"id":"x","repo":"o/r","level":"yolo","origin":"manual","reason":"r","host":"h","at":"2026-12-01T00:00:00Z"}"#,
        r#"{"schema":2,"id":"x","repo":"o/r","level":"off","origin":"manual","reason":"r","host":"h","at":"2026-12-01T00:00:00Z"}"#,
        r#"{"schema":1,"id":"x","repo":"other/repo","level":"off","origin":"manual","reason":"r","host":"h","at":"2026-12-01T00:00:00Z"}"#,
    ] {
        let state = tempfile::tempdir().expect("temp");
        std::fs::create_dir_all(state_subdir(state.path())).expect("dir");
        std::fs::write(clamp_path(state.path(), "o/r"), body).expect("write");
        let mut memory = Memory::default();
        let clamp = pass(state.path(), "o/r", Some(0), &mut memory);
        assert_eq!(clamp.level, Some(Level::Off), "{body}");
        assert!(
            clamp
                .findings
                .iter()
                .any(|finding| finding.starts_with("autonomy_clamp_malformed")),
            "{body}"
        );
    }
}

#[test]
fn an_unreadable_switch_log_means_off() {
    let state = tempfile::tempdir().expect("temp");
    std::fs::create_dir_all(state_subdir(state.path())).expect("dir");
    std::fs::write(switch_path(state.path()), "garbage\n").expect("write");
    assert!(pass(state.path(), "o/r", Some(0), &mut Memory::default()).clamped());
}

#[test]
fn the_fleet_clamp_covers_every_repository_including_new_ones() {
    let state = tempfile::tempdir().expect("temp");
    write_off(state.path(), FLEET, Level::Off, "travel", now()).expect("off");
    for repo in ["o/one", "o/added-later"] {
        let mut memory = Memory::default();
        assert!(
            pass(state.path(), repo, Some(0), &mut memory).clamped(),
            "{repo}"
        );
    }
    resume(state.path(), FLEET, "back", now()).expect("resume");
    assert!(!pass(state.path(), "o/one", Some(0), &mut Memory::default()).clamped());
}

#[test]
fn an_unknown_base_epoch_keeps_every_candidate_in_force_without_binding() {
    let state = tempfile::tempdir().expect("temp");
    write_off(state.path(), "o/r", Level::Off, "travel", now()).expect("off");
    let mut memory = Memory::default();
    assert!(pass(state.path(), "o/r", None, &mut memory).clamped());
    assert!(memory.bound.is_empty());
    // A bound clamp is not released while the epoch is unknown.
    assert!(pass(state.path(), "o/r", Some(3), &mut memory).clamped());
    assert!(pass(state.path(), "o/r", None, &mut memory).clamped());
    assert_eq!(memory.bound.len(), 1);
}

#[test]
fn the_label_fallback_lowers_to_off_and_a_failed_read_does_too() {
    let state = tempfile::tempdir().expect("temp");
    for (label, clamped) in [
        (LabelRead::NotRead, false),
        (LabelRead::Clear, false),
        (LabelRead::Hit, true),
        (LabelRead::Failed("HTTP 502".to_owned()), true),
    ] {
        let mut memory = Memory::default();
        let clamp = evaluate(state.path(), "o/r", Some(0), &mut memory, &label);
        assert_eq!(clamp.clamped(), clamped, "{label:?}");
        assert_ne!(clamp.level, Some(Level::Halt), "the label never halts");
        assert!(memory.is_empty(), "a label is never remembered");
    }
}

#[test]
fn halt_is_reserved_and_orders_above_off() {
    assert!(Level::Halt > Level::Off);
    let state = tempfile::tempdir().expect("temp");
    write_off(state.path(), "o/r", Level::Halt, "stop", now()).expect("halt");
    write_off(state.path(), FLEET, Level::Off, "travel", now()).expect("off");
    assert_eq!(
        pass(state.path(), "o/r", Some(0), &mut Memory::default()).level,
        Some(Level::Halt)
    );
}

/// A 404 or a malformed `[autonomy]` reads no epoch: the clamp is in force
/// but unbound, and a later pass binds it at the epoch it then reads, so the
/// clamp is not lifted by a read that never saw the epoch.
#[test]
fn a_pass_with_no_epoch_never_binds_a_clamp_low() {
    let state = tempfile::tempdir().expect("temp");
    write_off(state.path(), "o/r", Level::Off, "travel", now()).expect("off");
    let mut memory = Memory::default();
    assert!(pass(state.path(), "o/r", None, &mut memory).clamped());
    assert!(memory.bound.is_empty());
    assert!(pass(state.path(), "o/r", Some(3), &mut memory).clamped());
    assert!(pass(state.path(), "o/r", Some(3), &mut memory).clamped());
    assert!(!pass(state.path(), "o/r", Some(4), &mut memory).clamped());
}

/// A clamp is bound no lower than the highest epoch ever read, so a pass that
/// reads a lower epoch cannot set up an early lift.
#[test]
fn a_clamp_binds_at_the_highest_epoch_ever_read() {
    let state = tempfile::tempdir().expect("temp");
    let mut memory = Memory::default();
    write_off(state.path(), "o/r", Level::Off, "first", now()).expect("off");
    assert!(pass(state.path(), "o/r", Some(5), &mut memory).clamped());
    resume(state.path(), "o/r", "back", now()).expect("resume");
    assert!(!pass(state.path(), "o/r", Some(5), &mut memory).clamped());
    write_off(state.path(), "o/r", Level::Off, "second", now()).expect("off");
    // A stale read of a lower epoch binds at 5, not 2.
    assert!(pass(state.path(), "o/r", Some(2), &mut memory).clamped());
    assert!(pass(state.path(), "o/r", Some(5), &mut memory).clamped());
    assert!(!pass(state.path(), "o/r", Some(6), &mut memory).clamped());
}

#[test]
fn resume_lifts_every_manual_clamp_in_scope() {
    // off, off, resume.
    let state = tempfile::tempdir().expect("temp");
    let mut memory = Memory::default();
    write_off(state.path(), "o/r", Level::Off, "one", now()).expect("off");
    assert!(pass(state.path(), "o/r", Some(1), &mut memory).clamped());
    write_off(state.path(), "o/r", Level::Off, "two", now()).expect("off");
    assert!(pass(state.path(), "o/r", Some(1), &mut memory).clamped());
    match resume(state.path(), "o/r", "back", now()).expect("resume") {
        Resumed::Lifted { ids, .. } => assert_eq!(ids.len(), 2, "{ids:?}"),
        other => panic!("{other:?}"),
    }
    let after = pass(state.path(), "o/r", Some(1), &mut memory);
    assert!(!after.clamped(), "{after:?}");
    assert_eq!(
        resume(state.path(), "o/r", "again", now()).expect("resume"),
        Resumed::NoClamp
    );
    // off --repo, then off --all, then resume --repo and resume --all.
    let state = tempfile::tempdir().expect("temp");
    let mut memory = Memory::default();
    write_off(state.path(), "o/r", Level::Off, "one", now()).expect("off");
    write_off(state.path(), FLEET, Level::Off, "all", now()).expect("off");
    assert!(pass(state.path(), "o/r", Some(1), &mut memory).clamped());
    resume(state.path(), "o/r", "back", now()).expect("resume");
    resume(state.path(), FLEET, "back", now()).expect("resume");
    assert!(!pass(state.path(), "o/r", Some(1), &mut memory).clamped());
}

#[test]
fn a_torn_last_log_line_neither_clamps_everything_nor_sticks() {
    let state = tempfile::tempdir().expect("temp");
    write_off(state.path(), "o/r", Level::Off, "x", now()).expect("off");
    resume(state.path(), "o/r", "y", now()).expect("resume");
    let path = switch_path(state.path());
    let mut text = std::fs::read_to_string(&path).expect("log");
    text.push_str("{\"at\":\"2026-");
    std::fs::write(&path, text).expect("tear");
    assert!(!pass(state.path(), "o/other", Some(0), &mut Memory::default()).clamped());
    write_off(state.path(), "o/r", Level::Off, "z", now()).expect("off after tear");
    let rows = read_switch(state.path()).expect("log heals");
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(pass(state.path(), "o/r", Some(0), &mut Memory::default()).clamped());
}
