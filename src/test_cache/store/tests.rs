use super::*;
use chrono::TimeZone;

const KEY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const COMMIT: &str = "1111111111111111111111111111111111111111";

fn at(hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 15, hour, 0, 0).unwrap()
}

fn observation(outcome: Outcome, attempts: u32) -> Observation {
    Observation {
        key: KEY.into(),
        unit: "unit".into(),
        outcome,
        attempts,
        commit: COMMIT.into(),
        context: Context::Branch,
        fork: false,
        tree_clean: true,
        duration_seconds: Some(1.5),
    }
}

#[test]
fn records_round_trip_oldest_first_and_files_never_collide() {
    let dir = tempfile::tempdir().unwrap();
    let store = LocalStore::new(dir.path());
    for (hour, outcome) in [(3, Outcome::Pass), (1, Outcome::Fail), (2, Outcome::Pass)] {
        store
            .put(&Record::new(observation(outcome, 1), at(hour)).unwrap())
            .unwrap();
    }
    // The same record twice is one file: filing is idempotent.
    let same = Record::new(observation(Outcome::Pass, 1), at(3)).unwrap();
    assert_eq!(store.put(&same).unwrap(), store.put(&same).unwrap());
    let listing = store.records(KEY).unwrap();
    assert_eq!(listing.unreadable, 0);
    let hours: Vec<_> = listing.records.iter().map(|r| r.recorded_at).collect();
    assert_eq!(hours, [at(1), at(2), at(3)]);
}

#[test]
fn more_than_one_attempt_is_stored_as_flaky_and_a_forged_flag_is_refused() {
    let record = Record::new(observation(Outcome::Pass, 2), at(1)).unwrap();
    assert!(record.flaky);
    assert!(
        !Record::new(observation(Outcome::Pass, 1), at(1))
            .unwrap()
            .flaky
    );
    let mut forged = record.clone();
    forged.flaky = false;
    assert!(forged.valid().is_err());
    assert!(Record::new(observation(Outcome::Pass, 0), at(1)).is_err());
}

#[test]
fn malformed_oversized_foreign_and_misfiled_files_are_skipped_and_counted() {
    let dir = tempfile::tempdir().unwrap();
    let store = LocalStore::new(dir.path());
    store
        .put(&Record::new(observation(Outcome::Pass, 1), at(1)).unwrap())
        .unwrap();
    let key_dir = dir.path().join("keys").join(KEY);
    fs::write(key_dir.join("a.json"), "not json").unwrap();
    fs::write(key_dir.join("b.json"), vec![b' '; 70_000]).unwrap();
    let other = "b".repeat(64);
    let mut misfiled = Record::new(observation(Outcome::Pass, 1), at(2)).unwrap();
    misfiled.key = other;
    fs::write(
        key_dir.join("c.json"),
        serde_json::to_vec(&misfiled).unwrap(),
    )
    .unwrap();
    let mut extra =
        serde_json::to_value(Record::new(observation(Outcome::Pass, 1), at(3)).unwrap()).unwrap();
    extra["trusted"] = true.into();
    fs::write(key_dir.join("d.json"), extra.to_string()).unwrap();
    let listing = store.records(KEY).unwrap();
    assert_eq!(listing.records.len(), 1);
    assert_eq!(listing.unreadable, 4);
}

#[test]
fn a_key_that_is_not_a_digest_never_reaches_the_filesystem() {
    let dir = tempfile::tempdir().unwrap();
    let store = LocalStore::new(dir.path());
    assert!(store.records("../escape").is_err());
    let mut record = Record::new(observation(Outcome::Pass, 1), at(1)).unwrap();
    record.key = "../escape".into();
    assert!(store.put(&record).is_err());
    assert!(!dir.path().join("keys").exists());
}

#[test]
fn prune_removes_old_records_and_files_that_are_not_records() {
    let dir = tempfile::tempdir().unwrap();
    let store = LocalStore::new(dir.path());
    for hour in [1, 5] {
        store
            .put(&Record::new(observation(Outcome::Pass, 1), at(hour)).unwrap())
            .unwrap();
    }
    fs::write(dir.path().join("keys").join(KEY).join("junk.json"), "x").unwrap();
    assert_eq!(store.prune(at(3)).unwrap(), 2);
    let listing = store.records(KEY).unwrap();
    assert_eq!(listing.records.len(), 1);
    assert_eq!(listing.records[0].recorded_at, at(5));
    assert_eq!(store.prune(at(23)).unwrap(), 1);
    assert!(!dir.path().join("keys").join(KEY).exists());
}

#[test]
fn directory_entries_that_cannot_be_read_are_counted_not_dropped() {
    let entries: Vec<std::io::Result<u8>> =
        vec![Ok(1), Err(std::io::Error::other("unreadable")), Ok(2)];
    let (usable, broken) = super::split_entries(entries);
    assert_eq!((usable, broken), (vec![1, 2], 1));
}

/// The real listing plus one entry that fails, as a directory read can.
fn with_a_failing_entry(dir: &Path) -> std::io::Result<Vec<std::io::Result<PathBuf>>> {
    let mut entries = list_dir(dir)?;
    entries.push(Err(std::io::Error::other("entry unreadable")));
    Ok(entries)
}

/// Fails only inside a key directory, so key listing still succeeds.
fn failing_inside_key_directories(dir: &Path) -> std::io::Result<Vec<std::io::Result<PathBuf>>> {
    let in_key = dir
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "keys");
    if in_key {
        with_a_failing_entry(dir)
    } else {
        list_dir(dir)
    }
}

fn store_with_one_record(lister: Option<Lister>) -> (tempfile::TempDir, LocalStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = LocalStore::new(dir.path());
    store
        .put(&Record::new(observation(Outcome::Pass, 1), at(1)).unwrap())
        .unwrap();
    let store = match lister {
        Some(lister) => store.with_lister(lister),
        None => store,
    };
    (dir, store)
}

#[test]
fn key_listing_fails_when_a_directory_entry_cannot_be_read() {
    let (_dir, healthy) = store_with_one_record(None);
    assert_eq!(healthy.keys().unwrap(), vec![KEY.to_string()]);
    let (_dir, broken) = store_with_one_record(Some(with_a_failing_entry));
    let error = broken.keys().unwrap_err();
    assert!(error.contains("could not be read"), "{error}");
}

#[test]
fn a_failing_entry_inside_a_key_directory_is_counted_unreadable() {
    let (_dir, healthy) = store_with_one_record(None);
    assert_eq!(healthy.all_records(KEY).unwrap().unreadable, 0);
    let (_dir, broken) = store_with_one_record(Some(failing_inside_key_directories));
    let listing = broken.all_records(KEY).unwrap();
    assert_eq!((listing.records.len(), listing.unreadable), (1, 1));
}
