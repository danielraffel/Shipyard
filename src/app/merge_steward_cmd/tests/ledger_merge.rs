//! Passes for different repositories sharing one `merge-steward.json`.

use super::*;
use crate::app::merge_steward_cmd::ledger::{
    enable_scoped_saves, load_ledger, record_audit, save_ledger,
};

fn ledger_in(temp: &tempfile::TempDir) -> PathBuf {
    temp.path().join("merge-steward.json")
}

/// Two passes load the same ledger, then save in turn: each keeps its own
/// entries and the other's, in a keyed map and in the audit list.
#[test]
fn interleaved_saves_from_two_passes_lose_nothing() {
    let temp = tempfile::tempdir().expect("temp");
    let path = ledger_in(&temp);
    let _scoped = enable_scoped_saves(&path);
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
    let _scoped = enable_scoped_saves(&path);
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
    let _scoped = enable_scoped_saves(&path);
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
    let _scoped = enable_scoped_saves(&path);
    let loaded = load_ledger(&path).expect("load");
    save_ledger(&path, &loaded).expect("merged save");
    let merged: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).expect("read")).expect("json");
    assert_eq!(legacy, merged);
    assert!(merged.get("baseline").is_none());
}

/// 2288-r2-f1: an unverifiable reload refuses the save; the disk stays.
#[test]
fn an_unverifiable_reload_refuses_the_save_and_keeps_the_disk() {
    let temp = tempfile::tempdir().expect("temp");
    let path = ledger_in(&temp);
    let _scoped = enable_scoped_saves(&path);
    save_ledger(&path, &StewardLedger::default()).expect("seed");
    let mut loaded = load_ledger(&path).expect("load");
    fs::write(&path, b"{not valid json").expect("corrupt");
    loaded.wake_records.insert("new".to_owned(), String::new());
    let error = save_ledger(&path, &loaded).expect_err("refuse").message;
    assert!(error.contains("refusing to save the ledger"), "{error}");
    assert_eq!(fs::read(&path).expect("read"), b"{not valid json");
}

/// 2288-r2-f1: a save with no baseline merges instead of overwriting.
#[test]
fn a_save_without_a_baseline_merges_instead_of_overwriting() {
    let temp = tempfile::tempdir().expect("temp");
    let path = ledger_in(&temp);
    let _scoped = enable_scoped_saves(&path);
    let mut other = load_ledger(&path).expect("other");
    other
        .wake_records
        .insert("theirs".to_owned(), String::new());
    save_ledger(&path, &other).expect("other saves");
    let mut fresh = StewardLedger::default();
    fresh.wake_records.insert("ours".to_owned(), String::new());
    save_ledger(&path, &fresh).expect("baseline-less save");
    let keys: Vec<_> = load_ledger(&path)
        .expect("merged")
        .wake_records
        .into_keys()
        .collect();
    assert_eq!(keys, ["ours", "theirs"]);
}

/// 2288-r2-f2: a duplicated field is rejected on load and on reload.
#[test]
fn a_duplicated_ledger_field_is_rejected_on_load_and_on_reload() {
    let temp = tempfile::tempdir().expect("temp");
    let path = ledger_in(&temp);
    let _scoped = enable_scoped_saves(&path);
    save_ledger(&path, &StewardLedger::default()).expect("seed");
    let loaded = load_ledger(&path).expect("load");
    let body = fs::read_to_string(&path).expect("read");
    let duplicated = body.replacen('{', "{\"pending_cancellations\":{},", 1);
    fs::write(&path, &duplicated).expect("write duplicated");
    for error in [
        load_ledger(&path).err().expect("load").message,
        save_ledger(&path, &loaded).expect_err("reload").message,
    ] {
        assert!(error.contains("duplicate field"), "{error}");
    }
    assert_eq!(fs::read_to_string(&path).expect("read"), duplicated);
}

/// 2288-r2-f3: updating a pending record another pass removed or replaced
/// (even with the same correlation and kind) is a conflict; disk is kept.
#[cfg(unix)]
fn assert_concurrent_pending_change_conflicts(change: impl FnOnce(&mut StewardLedger)) {
    let temp = tempfile::tempdir().expect("temp");
    let path = ledger_in(&temp);
    let _scoped = enable_scoped_saves(&path);
    let mut seed = StewardLedger::default();
    seed.pending_cancellations
        .insert("run:100".to_owned(), pending_cancellation_record());
    save_ledger(&path, &seed).expect("seed");
    let mut ours = load_ledger(&path).expect("ours");
    let mut other = load_ledger(&path).expect("other");
    change(&mut other);
    save_ledger(&path, &other).expect("other changes the record");
    let before = fs::read_to_string(&path).expect("read");
    let error = crate::app::merge_steward_cmd::ledger::persist_pending_mutation_correlation(
        &mut ours,
        &path,
        "run:100",
        "new-correlation",
        PendingMutationKind::ForceCancel,
        "capacity_cancel_correlated",
    )
    .expect_err("a dropped correlation must not report success");
    assert!(error.contains("removed or replaced"), "{error}");
    assert_eq!(fs::read_to_string(&path).expect("read"), before);
}

#[cfg(unix)]
#[test]
fn an_update_to_a_concurrently_removed_pending_record_is_a_conflict() {
    assert_concurrent_pending_change_conflicts(|other| {
        other.pending_cancellations.remove("run:100");
    });
}

#[cfg(unix)]
#[test]
fn an_update_to_a_concurrently_replaced_pending_record_is_a_conflict() {
    assert_concurrent_pending_change_conflicts(|other| {
        let replaced = other
            .pending_cancellations
            .get_mut("run:100")
            .expect("record");
        "new-correlation".clone_into(&mut replaced.mutation_correlation_id);
        replaced.mutation_kind = PendingMutationKind::ForceCancel;
        replaced.head_sha = "c".repeat(40);
        replaced.phase = PendingCancellationPhase::Skipped;
    });
}

/// Outside a scoped pass a save writes the ledger exactly as it always did:
/// the struct's own bytes, in its own field order, with no extra lock file.
#[test]
fn an_unscoped_save_is_byte_identical_to_the_struct_serialization() {
    let temp = tempfile::tempdir().expect("temp");
    let path = ledger_in(&temp);
    let mut ledger = StewardLedger::default();
    ledger.wake_records.insert("k".to_owned(), "v".to_owned());
    ledger.transient_attempts.insert("a/x#1:aa:1".to_owned(), 1);
    record_audit(&mut ledger, "a/x", "pr:1", "acted");
    save_ledger(&path, &ledger).expect("save");
    assert_eq!(
        fs::read(&path).expect("read"),
        serde_json::to_vec_pretty(&ledger).expect("bytes")
    );
    let loaded = load_ledger(&path).expect("load");
    save_ledger(&path, &loaded).expect("save again");
    assert_eq!(
        fs::read(&path).expect("read"),
        serde_json::to_vec_pretty(&ledger).expect("bytes")
    );
    assert!(!path.with_extension("json.write.lock").exists());
}

/// An entry another pass removed is not brought back by a pass that changed
/// it, but a map the file omits for being empty still takes the pass's entries.
#[test]
fn a_removed_entry_stays_removed_and_an_omitted_empty_map_is_not_a_removal() {
    let temp = tempfile::tempdir().expect("temp");
    let path = ledger_in(&temp);
    let _scoped = enable_scoped_saves(&path);
    let mut seed = StewardLedger::default();
    seed.transient_attempts.insert("shared".to_owned(), 1);
    save_ledger(&path, &seed).expect("seed");
    let mut a = load_ledger(&path).expect("a");
    let mut b = load_ledger(&path).expect("b");
    b.transient_attempts.clear();
    save_ledger(&path, &b).expect("b removes it");
    a.transient_attempts.insert("shared".to_owned(), 2);
    a.wake_records.insert("mine".to_owned(), "v".to_owned());
    save_ledger(&path, &a).expect("a changes what b removed");
    let merged = load_ledger(&path).expect("merged");
    assert!(
        merged.transient_attempts.is_empty(),
        "the removed entry came back"
    );
    assert_eq!(
        merged.wake_records.get("mine").map(String::as_str),
        Some("v")
    );
}

/// Two passes' audit entries end up in time order, and the cap keeps the
/// newest rather than whoever wrote last.
#[test]
fn merged_audit_is_in_time_order_and_the_cap_keeps_the_newest() {
    let temp = tempfile::tempdir().expect("temp");
    let path = ledger_in(&temp);
    let _scoped = enable_scoped_saves(&path);
    save_ledger(&path, &StewardLedger::default()).expect("seed");
    let entry = |n: u32, repo: &str| LedgerAudit {
        at: format!("2026-12-15T10:{:02}:{:02}+00:00", n / 60, n % 60),
        repo: repo.to_owned(),
        subject: format!("s{n}"),
        action: "acted".to_owned(),
    };
    let mut a = load_ledger(&path).expect("a");
    let mut b = load_ledger(&path).expect("b");
    // a holds the even seconds, b the odd ones: 1,200 entries in all.
    a.audit = (0..1_200).step_by(2).map(|n| entry(n, "a/x")).collect();
    b.audit = (1..1_200).step_by(2).map(|n| entry(n, "b/y")).collect();
    save_ledger(&path, &b).expect("b");
    save_ledger(&path, &a).expect("a");
    let merged = load_ledger(&path).expect("merged");
    assert_eq!(merged.audit.len(), 1_000);
    let times: Vec<&str> = merged.audit.iter().map(|e| e.at.as_str()).collect();
    assert!(times.windows(2).all(|w| w[0] <= w[1]), "not in time order");
    assert_eq!(merged.audit[0].subject, "s200");
    assert_eq!(merged.audit[999].subject, "s1199");
}

/// Two separate processes, each a scoped pass for its own repository, save
/// fifty times into one ledger: nothing is lost.
#[test]
fn two_processes_saving_into_one_ledger_lose_nothing() {
    const CHILD: &str = "SHIPYARD_TEST_LEDGER_CHILD";
    const PATH: &str = "SHIPYARD_TEST_LEDGER_PATH";
    if let Ok(repo) = std::env::var(CHILD) {
        let path = PathBuf::from(std::env::var(PATH).expect("path"));
        let _scoped = enable_scoped_saves(&path);
        let mut ledger = load_ledger(&path).expect("load");
        for n in 0..50_u32 {
            ledger
                .transient_attempts
                .insert(format!("{repo}#{n}:head:1"), n);
            record_audit(&mut ledger, &repo, &format!("pr:{n}"), "acted");
            save_ledger(&path, &ledger).expect("save");
        }
        return;
    }
    let temp = tempfile::tempdir().expect("temp");
    let path = ledger_in(&temp);
    save_ledger(&path, &StewardLedger::default()).expect("seed");
    let exe = std::env::current_exe().expect("exe");
    let started: Vec<_> = ["a/x", "b/y"]
        .into_iter()
        .map(|repo| {
            std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "app::merge_steward_cmd::tests::ledger_merge::two_processes_saving_into_one_ledger_lose_nothing",
                    "--test-threads=1",
                ])
                .env(CHILD, repo)
                .env(PATH, &path)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("spawn")
        })
        .collect();
    for child in started {
        let out = child.wait_with_output().expect("wait");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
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

/// 2266-r1-f1: two first scoped passes on a host with no ledger yet. Each
/// loads the absent file as an empty ledger and must still merge on save, so
/// the later save keeps the earlier pass's entries.
#[test]
fn two_first_passes_without_a_ledger_keep_each_others_entries() {
    let temp = tempfile::tempdir().expect("temp");
    let path = ledger_in(&temp);
    let _scoped = enable_scoped_saves(&path);
    assert!(!path.exists());
    let mut a = load_ledger(&path).expect("a");
    let mut b = load_ledger(&path).expect("b");
    a.transient_attempts.insert("a/x#1:aaa:1".to_owned(), 1);
    b.transient_attempts.insert("b/y#2:bbb:2".to_owned(), 2);
    save_ledger(&path, &a).expect("save a");
    save_ledger(&path, &b).expect("save b");
    let merged = load_ledger(&path).expect("merged");
    assert_eq!(
        merged.transient_attempts.get("a/x#1:aaa:1"),
        Some(&1),
        "a's entry was erased"
    );
    assert_eq!(merged.transient_attempts.get("b/y#2:bbb:2"), Some(&2));
}

/// 2266-r1-f2: audit entries that are equal in every field are still distinct
/// events. A concurrent save keeps each occurrence a pass added.
#[test]
fn identical_audit_entries_from_concurrent_passes_are_all_kept() {
    let temp = tempfile::tempdir().expect("temp");
    let path = ledger_in(&temp);
    let _scoped = enable_scoped_saves(&path);
    let event = LedgerAudit {
        at: "2026-12-15T10:00:00+00:00".to_owned(),
        repo: "a/x".to_owned(),
        subject: "pr:1".to_owned(),
        action: "rerun_requested".to_owned(),
    };
    let mut seed = StewardLedger::default();
    seed.audit.push(event.clone());
    save_ledger(&path, &seed).expect("seed");
    let mut a = load_ledger(&path).expect("a");
    let mut b = load_ledger(&path).expect("b");
    b.audit.push(event.clone());
    save_ledger(&path, &b).expect("save b");
    a.audit.push(event.clone());
    a.audit.push(event.clone());
    save_ledger(&path, &a).expect("save a");
    let merged = load_ledger(&path).expect("merged");
    assert_eq!(merged.audit.len(), 4, "seed, one from b and two from a");
}
