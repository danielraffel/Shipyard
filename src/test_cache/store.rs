//! Results of keyed test runs, filed by action-key digest.
//!
//! A [`Record`] states what one run of a unit produced for one key: its
//! outcome, how many attempts it took, the commit that produced it, the
//! context it ran in and whether the checkout was clean. The store only files
//! and lists records. Whether one may stand in for a later run is decided
//! elsewhere, from these fields, and never from the store's own contents.
//!
//! The layout is `<root>/keys/<digest>/<recorded-at>-<record-digest>.json`.
//! Each record is its own file, written with a temporary name and renamed into
//! place, so a reader never sees a partial record and concurrent writers never
//! share a path. A record that fails to parse is skipped and counted, never
//! trusted.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

pub(crate) const RESULT_SCHEMA: &str = "shipyard-test-result/v1";
/// Larger files are not records.
const MAX_RECORD_BYTES: u64 = 64 * 1024;
/// A key's history beyond this many files is ignored (newest kept).
/// Newest records read per key; a run's history window.
pub(crate) const MAX_RECORDS_PER_KEY: usize = 256;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Outcome {
    Pass,
    Fail,
}

/// Where a run happened. Only the producing commit's ancestry, not this
/// field, can make a result trusted; this field can only withhold trust.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Context {
    /// A merge-queue entry or any run of a not-yet-landed commit set.
    MergeGroup,
    /// A run on the protected branch itself.
    Branch,
    /// A pull-request run. Never written to a trusted tier.
    PullRequest,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    pub schema: String,
    /// SHA-256 digest of the action key.
    pub key: String,
    pub unit: String,
    pub outcome: Outcome,
    pub attempts: u32,
    /// True when more than one attempt was needed. Derived, never trusted
    /// from a writer: [`Record::new`] sets it and [`Record::valid`] checks it.
    pub flaky: bool,
    /// The commit whose checkout produced the result.
    pub commit: String,
    pub context: Context,
    /// The run came from a fork (or could not be shown not to).
    pub fork: bool,
    /// The checkout had no modified, staged or untracked files.
    pub tree_clean: bool,
    pub recorded_at: DateTime<Utc>,
    pub duration_seconds: Option<f64>,
}

/// What a writer states about a run.
pub(crate) struct Observation {
    pub key: String,
    pub unit: String,
    pub outcome: Outcome,
    pub attempts: u32,
    pub commit: String,
    pub context: Context,
    pub fork: bool,
    pub tree_clean: bool,
    pub duration_seconds: Option<f64>,
}

impl Record {
    pub(crate) fn new(observation: Observation, now: DateTime<Utc>) -> Result<Self, String> {
        let Observation {
            key,
            unit,
            outcome,
            attempts,
            commit,
            context,
            fork,
            tree_clean,
            duration_seconds,
        } = observation;
        let record = Self {
            schema: RESULT_SCHEMA.to_owned(),
            key,
            unit,
            outcome,
            attempts,
            flaky: attempts > 1,
            commit,
            context,
            fork,
            tree_clean,
            recorded_at: now,
            duration_seconds,
        };
        record.valid()?;
        Ok(record)
    }

    /// Whether the record is well formed; the reason when it is not.
    pub(crate) fn valid(&self) -> Result<(), String> {
        if self.schema != RESULT_SCHEMA {
            return Err(format!("unsupported result schema {:?}", self.schema));
        }
        if !is_hex(&self.key, 64) {
            return Err("key is not a SHA-256 digest".into());
        }
        if !(is_hex(&self.commit, 40) || is_hex(&self.commit, 64)) {
            return Err("commit is not a full object id".into());
        }
        if self.unit.trim().is_empty() {
            return Err("unit is empty".into());
        }
        if self.attempts == 0 {
            return Err("attempts must be at least 1".into());
        }
        if self.flaky != (self.attempts > 1) {
            return Err("flaky disagrees with attempts".into());
        }
        if self
            .duration_seconds
            .is_some_and(|seconds| !seconds.is_finite() || seconds < 0.0)
        {
            return Err("duration is not a non-negative number".into());
        }
        Ok(())
    }
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Records for one key, and how many files could not be used.
#[derive(Debug, Default)]
pub(crate) struct Listing {
    /// Oldest first.
    pub records: Vec<Record>,
    pub unreadable: usize,
}

/// Where results are kept. A second backend (a remote content-addressed
/// service) implements the same two operations.
pub(crate) trait ResultStore {
    fn put(&self, record: &Record) -> Result<PathBuf, String>;
    fn records(&self, key: &str) -> Result<Listing, String>;
}

/// A directory on this host.
pub(crate) struct LocalStore {
    root: PathBuf,
    lister: Lister,
}

/// Lists a directory as full paths, one result per entry, so a failing entry
/// is a value a test can supply.
type Lister = fn(&Path) -> std::io::Result<Vec<std::io::Result<PathBuf>>>;

fn list_dir(dir: &Path) -> std::io::Result<Vec<std::io::Result<PathBuf>>> {
    Ok(fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect())
}

impl LocalStore {
    pub(crate) fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            lister: list_dir,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_lister(mut self, lister: Lister) -> Self {
        self.lister = lister;
        self
    }

    /// Every key with a directory in the store, in sorted order.
    pub(crate) fn keys(&self) -> Result<Vec<String>, String> {
        let dirs = match (self.lister)(&self.root.join("keys")) {
            Ok(dirs) => dirs,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("cannot list the result store: {error}")),
        };
        let (dirs, broken) = split_entries(dirs);
        if broken > 0 {
            return Err(format!(
                "cannot list the result store: {broken} directory entries could not be read"
            ));
        }
        let mut keys: Vec<String> = dirs
            .into_iter()
            .filter_map(|dir| dir.file_name().and_then(|n| n.to_str()).map(str::to_owned))
            .filter(|name| is_hex(name, 64))
            .collect();
        keys.sort();
        Ok(keys)
    }

    fn key_dir(&self, key: &str) -> Result<PathBuf, String> {
        if !is_hex(key, 64) {
            return Err("key is not a SHA-256 digest".into());
        }
        Ok(self.root.join("keys").join(key))
    }

    /// Remove records written before `cutoff`, and files that are not records.
    /// Returns how many files were removed.
    pub(crate) fn prune(&self, cutoff: DateTime<Utc>) -> Result<usize, String> {
        let Ok(dirs) = fs::read_dir(self.root.join("keys")) else {
            return Ok(0);
        };
        let mut removed = 0;
        for dir in dirs.flatten() {
            let Some(key) = dir.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            for file in fs::read_dir(dir.path())
                .map_err(|e| e.to_string())?
                .flatten()
            {
                let keep = read_record(&file.path(), &key)
                    .is_some_and(|record| record.recorded_at >= cutoff);
                if !keep && fs::remove_file(file.path()).is_ok() {
                    removed += 1;
                }
            }
            let _ = fs::remove_dir(dir.path());
        }
        Ok(removed)
    }
}

impl ResultStore for LocalStore {
    fn put(&self, record: &Record) -> Result<PathBuf, String> {
        record.valid()?;
        let dir = self.key_dir(&record.key)?;
        fs::create_dir_all(&dir).map_err(|e| format!("create store directory: {e}"))?;
        let bytes = serde_json::to_vec(record).map_err(|e| e.to_string())?;
        let name = format!(
            "{}-{}.json",
            record
                .recorded_at
                .to_rfc3339_opts(SecondsFormat::Nanos, true),
            &crate::dependency::sha256_hex(&bytes)[..16]
        );
        let mut staged =
            tempfile::NamedTempFile::new_in(&dir).map_err(|e| format!("stage record: {e}"))?;
        staged
            .write_all(&bytes)
            .and_then(|()| staged.as_file().sync_all())
            .map_err(|e| format!("write record: {e}"))?;
        let path = dir.join(name);
        match staged.persist_noclobber(&path) {
            Ok(_) => Ok(path),
            // The name carries the record's digest, so the same file is the same record.
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(path),
            Err(error) => Err(format!("file record: {}", error.error)),
        }
    }

    fn records(&self, key: &str) -> Result<Listing, String> {
        self.read_key(key, MAX_RECORDS_PER_KEY)
    }
}

impl LocalStore {
    /// Every record for `key`, with no history window.
    pub(crate) fn all_records(&self, key: &str) -> Result<Listing, String> {
        self.read_key(key, usize::MAX)
    }

    fn read_key(&self, key: &str, cap: usize) -> Result<Listing, String> {
        let dir = self.key_dir(key)?;
        let entries = match (self.lister)(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Listing::default());
            }
            Err(error) => return Err(format!("cannot read {}: {error}", dir.display())),
        };
        let (entries, broken) = split_entries(entries);
        let mut files: Vec<_> = entries
            .into_iter()
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        files.sort();
        let skipped = files.len().saturating_sub(cap);
        let mut listing = Listing {
            unreadable: skipped + broken,
            ..Listing::default()
        };
        for path in files.into_iter().skip(skipped) {
            match read_record(&path, key) {
                Some(record) => listing.records.push(record),
                None => listing.unreadable += 1,
            }
        }
        listing.records.sort_by_key(|record| record.recorded_at);
        Ok(listing)
    }
}

/// Directory entries that could be read, and how many could not. A scan that
/// drops the second number would report an incomplete store as whole.
fn split_entries<T>(entries: impl IntoIterator<Item = std::io::Result<T>>) -> (Vec<T>, usize) {
    let mut usable = Vec::new();
    let mut broken = 0;
    for entry in entries {
        match entry {
            Ok(entry) => usable.push(entry),
            Err(_) => broken += 1,
        }
    }
    (usable, broken)
}

fn read_record(path: &Path, key: &str) -> Option<Record> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_RECORD_BYTES {
        return None;
    }
    let record: Record = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    (record.valid().is_ok() && record.key == key).then_some(record)
}

#[cfg(test)]
mod tests;
