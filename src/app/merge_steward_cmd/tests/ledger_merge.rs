//! Passes for different repositories sharing one `merge-steward.json`.

use super::*;
use crate::app::merge_steward_cmd::ledger::{load_ledger, record_audit, save_ledger};

fn ledger_in(temp: &tempfile::TempDir) -> PathBuf {
    temp.path().join("merge-steward.json")
}

/// Two passes load the same ledger, then save in turn: each keeps its own
/// entries and the other's, in a keyed map and in the audit list.
#[test]
fn interleaved_saves_from_two_passes_lose_nothing() {
    let temp = tempfile::tempdir().expect("temp");
    let path = ledger_in(&temp);
    save_ledger(&path, &StewardLedger::default()).expect("seed");
    let mut a = load_ledger(&path).expect("a");
    let mut b = load_ledger(&path).expect("b");
    a.transient_attempts.insert("a/x#1:aaa:1".to_owned(), 1);
    record_audit(&mut a, "a/x", "pr:1", "a_acted");
    b.transient_attempts.insert("b/y#2:bbb:2".to_owned(), 2);
    record_audit(&mut b, "b/y", "pr:2", "b_acted");
    save_ledger(&path, &a).expect("save a");
    save_ledger(&path, &b).expect("save b");
    // A second round after the first: b removes its entry, a adds another.
    b.transient_attempts.remove("b/y#2:bbb:2");
    a.transient_attempts.insert("a/x#3:ccc:3".to_owned(), 3);
    save_ledger(&path, &b).expect("save b again");
    save_ledger(&path, &a).expect("save a again");
    let merged = load_ledger(&path).expect("merged");
    assert_eq!(
        merged
            .transient_attempts
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        vec!["a/x#1:aaa:1".to_owned(), "a/x#3:ccc:3".to_owned()]
    );
    let actions: Vec<&str> = merged.audit.iter().map(|a| a.action.as_str()).collect();
    assert!(
        actions.contains(&"a_acted") && actions.contains(&"b_acted"),
        "{actions:?}"
    );
}

/// Two threads each save their own repository's entries fifty times: every
/// entry is on disk afterwards.
#[test]
fn concurrent_saves_from_two_threads_keep_every_entry() {
    let temp = tempfile::tempdir().expect("temp");
    let path = ledger_in(&temp);
    save_ledger(&path, &StewardLedger::default()).expect("seed");
    let handles: Vec<_> = ["a/x", "b/y"]
        .into_iter()
        .map(|repo| {
            let path = path.clone();
            std::thread::spawn(move || {
                let mut ledger = load_ledger(&path).expect("load");
                for n in 0..50_u32 {
                    ledger
                        .transient_attempts
                        .insert(format!("{repo}#{n}:head:1"), n);
                    record_audit(&mut ledger, repo, &format!("pr:{n}"), "acted");
                    save_ledger(&path, &ledger).expect("save");
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("thread");
    }
    let merged = load_ledger(&path).expect("merged");
    for repo in ["a/x", "b/y"] {
        for n in 0..50_u32 {
            assert_eq!(
                merged.transient_attempts.get(&format!("{repo}#{n}:head:1")),
                Some(&n),
                "{repo} #{n} was lost"
            );
        }
    }
    assert_eq!(merged.audit.len(), 100);
}

/// A save that died after writing its temp file leaves the ledger readable,
/// and the next save replaces the stale temp file.
#[test]
fn a_crash_mid_write_leaves_the_ledger_parseable() {
    let temp = tempfile::tempdir().expect("temp");
    let path = ledger_in(&temp);
    let mut ledger = StewardLedger::default();
    ledger.wake_records.insert("k".to_owned(), "v".to_owned());
    save_ledger(&path, &ledger).expect("seed");
    let partial = path.with_extension("json.tmp");
    fs::write(&partial, b"{\"transient_attempts\": {\"a/x#1:aa").expect("partial");
    let loaded = load_ledger(&path).expect("still parseable");
    assert_eq!(loaded.wake_records.get("k").map(String::as_str), Some("v"));
    let mut next = load_ledger(&path).expect("load");
    next.wake_records.insert("k2".to_owned(), "v2".to_owned());
    save_ledger(&path, &next).expect("save over the stale temp");
    let after = load_ledger(&path).expect("parse");
    assert_eq!(after.wake_records.len(), 2);
    assert!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(&partial).unwrap_or_default())
            .is_ok()
            || !partial.exists(),
        "the stale temp file was not replaced"
    );
}

/// The file's schema is what readers (`who`, admission, drain-watch) already
/// read: the same top-level keys, and nothing the merge adds.
#[test]
fn the_saved_file_has_no_new_fields() {
    let temp = tempfile::tempdir().expect("temp");
    let path = ledger_in(&temp);
    let mut ledger = StewardLedger::default();
    ledger.wake_records.insert("k".to_owned(), "v".to_owned());
    save_ledger(&path, &ledger).expect("legacy save");
    let legacy: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).expect("read")).expect("json");
    let loaded = load_ledger(&path).expect("load");
    save_ledger(&path, &loaded).expect("merged save");
    let merged: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).expect("read")).expect("json");
    assert_eq!(legacy, merged);
    assert!(merged.get("baseline").is_none());
}

/// Scoped passes for different repositories hold the ledger lock together; a
/// second pass for one repository, or a whole-ledger holder, is excluded.
#[test]
fn scoped_pass_locks_share_the_ledger_but_not_a_repository() {
    let temp = tempfile::tempdir().expect("temp");
    let path = ledger_in(&temp);
    let a = ScopedPassLock::acquire(&path, "o/a").expect("a");
    let b = ScopedPassLock::acquire(&path, "o/b").expect("b alongside a");
    assert!(
        try_acquire_ledger_lock(&path).expect("probe").is_none(),
        "a whole-ledger holder must be excluded while scoped passes run"
    );
    drop(b);
    // Same repository again: refused until the first lets go.
    let again = {
        let ledger_lock = path.with_extension("json.lock");
        let repo_lock = path.with_extension("json.o_a.lock");
        let shared = try_lock_file(&ledger_lock, true)
            .expect("shared")
            .expect("held");
        let exclusive = try_lock_file(&repo_lock, false).expect("probe");
        drop(shared);
        exclusive.is_some()
    };
    assert!(!again, "two passes for one repository overlapped");
    drop(a);
    assert!(try_acquire_ledger_lock(&path).expect("probe").is_some());
    // And the other way round: a whole-ledger holder excludes scoped passes.
    let whole = try_acquire_ledger_lock(&path)
        .expect("whole")
        .expect("held");
    assert!(
        try_lock_file(&path.with_extension("json.lock"), true)
            .expect("probe")
            .is_none()
    );
    drop(whole);
}
