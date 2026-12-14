//! Durable local session heartbeats used by fleet-report.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use atomicwrites::{AtomicFile, OverwriteBehavior::AllowOverwrite};
use chrono::{DateTime, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{CliFailure, cli::SessionCommand};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct SessionRecord {
    pub id: String,
    pub host: String,
    pub client: String,
    pub agent: String,
    pub lead: String,
    pub repo: Option<String>,
    pub pr: Option<u64>,
    pub task: Option<String>,
    pub stage: String,
    pub waiting_on: Option<String>,
    pub last_active: DateTime<Utc>,
    pub pid: Option<u32>,
    pub surface: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
}

fn dir(state: &Path) -> PathBuf {
    state.join("sessions")
}
fn path(state: &Path, id: &str) -> PathBuf {
    dir(state).join(format!("{id}.json"))
}
fn lock_path(state: &Path, id: &str) -> PathBuf {
    dir(state).join(format!(".{id}.lock"))
}

/// A session id becomes a file name, so it must not carry a path separator.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub(super) fn read(state: &Path) -> Vec<SessionRecord> {
    let Ok(entries) = std::fs::read_dir(dir(state)) else {
        return Vec::new();
    };
    let mut rows = entries
        .flatten()
        .filter(|entry| {
            entry.file_type().is_ok_and(|kind| kind.is_file())
                && entry.path().extension().is_some_and(|ext| ext == "json")
        })
        .filter_map(|entry| serde_json::from_str(&std::fs::read_to_string(entry.path()).ok()?).ok())
        .collect::<Vec<_>>();
    rows.sort_by(|a: &SessionRecord, b: &SessionRecord| a.id.cmp(&b.id));
    rows
}

fn with_lock<T>(
    state: &Path,
    id: &str,
    action: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path(state, id))
        .map_err(|error| error.to_string())?;
    lock.lock_exclusive().map_err(|error| error.to_string())?;
    let result = action();
    let _ = lock.unlock();
    result
}

fn write_record(state: &Path, record: &SessionRecord) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(record).map_err(|error| error.to_string())?;
    AtomicFile::new(path(state, &record.id), AllowOverwrite)
        .write(|file| file.write_all(&bytes).map_err(|error| error.to_string()))
        .map_err(|error| error.to_string())
}

pub(super) fn records_json(state: &Path) -> Value {
    serde_json::to_value(read(state)).expect("session records serialize")
}

pub(super) fn run<W: Write>(
    state: &Path,
    command: SessionCommand,
    out: &mut W,
) -> Result<ExitCode, CliFailure> {
    match command {
        SessionCommand::Beat {
            id,
            host,
            client,
            agent,
            lead,
            repo,
            pr,
            task,
            stage,
            waiting_on,
            pid,
            surface,
        } => {
            if !valid_id(&id) {
                return Err(CliFailure::new(
                    2,
                    format!("invalid session id '{id}': use letters, digits, '.', '_' or '-'"),
                ));
            }
            std::fs::create_dir_all(dir(state)).map_err(|e| CliFailure::new(1, e.to_string()))?;
            let record = SessionRecord {
                id: id.clone(),
                host,
                client,
                agent,
                lead,
                repo,
                pr,
                task,
                stage,
                waiting_on,
                last_active: Utc::now(),
                pid,
                surface,
                status: None,
            };
            with_lock(state, &id, || write_record(state, &record))
                .map_err(|error| CliFailure::new(1, error))?;
            writeln!(out, "{}", serde_json::to_string(&record).unwrap())
                .map_err(|e| CliFailure::new(1, e.to_string()))?;
        }
        SessionCommand::List { json } => {
            if json {
                writeln!(
                    out,
                    "{}",
                    serde_json::to_string_pretty(&records_json(state)).unwrap()
                )
                .unwrap();
            } else {
                for row in read(state) {
                    writeln!(out, "{} {} {}", row.host, row.id, row.stage).unwrap();
                }
            }
        }
        SessionCommand::Prune { older_than_hours } => {
            let cutoff = Utc::now()
                - chrono::Duration::hours(i64::try_from(older_than_hours).unwrap_or(i64::MAX / 4));
            let mut removed = 0;
            for row in read(state) {
                let id = row.id.clone();
                let did_remove = with_lock(state, &id, || {
                    let Some(current) = read(state).into_iter().find(|current| current.id == id)
                    else {
                        return Ok(false);
                    };
                    if current.last_active < cutoff
                        && current
                            .status
                            .as_deref()
                            .is_none_or(|s| s == "stopped" || s == "ORPHANED")
                    {
                        std::fs::remove_file(path(state, &id))
                            .map_err(|error| error.to_string())?;
                        return Ok(true);
                    }
                    Ok(false)
                })
                .map_err(|error| CliFailure::new(1, error))?;
                if did_remove {
                    removed += 1;
                }
            }
            writeln!(out, "pruned {removed}").unwrap();
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Sessions released by one orphan pass and the ones that could not be, as
/// `id: reason`. A failed row stays `RELEASING` and is retried next pass; it
/// never stops the rows after it.
pub(super) struct OrphanPass {
    pub(super) released: usize,
    pub(super) failed: Vec<String>,
}

pub(super) fn release_orphans<F>(state: &Path, now: DateTime<Utc>, mut release: F) -> OrphanPass
where
    F: FnMut(&SessionRecord) -> Result<(), String>,
{
    let mut count = 0;
    let mut failed = Vec::new();
    for candidate in read(state) {
        let id = candidate.id.clone();
        let outcome = with_lock(state, &id, || {
            let Some(mut row) = read(state).into_iter().find(|row| row.id == id) else {
                return Ok(());
            };
            if row.status.as_deref() == Some("ORPHANED")
                || row.last_active > now - chrono::Duration::minutes(45)
                || row.pr.is_none()
            {
                return Ok(());
            }
            row.status = Some("RELEASING".to_owned());
            write_record(state, &row)?;
            release(&row)?;
            row.status = Some("ORPHANED".to_owned());
            write_record(state, &row)?;
            count += 1;
            Ok(())
        });
        if let Err(error) = outcome {
            failed.push(format!("{id}: {error}"));
        }
    }
    OrphanPass {
        released: count,
        failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stale(state: &Path) {
        std::fs::create_dir_all(dir(state)).unwrap();
        let row = SessionRecord {
            id: "s1".into(),
            host: "m5s".into(),
            client: "codex".into(),
            agent: "lane".into(),
            lead: "lead".into(),
            repo: Some("o/r".into()),
            pr: Some(7),
            task: None,
            stage: "build".into(),
            waiting_on: None,
            last_active: Utc::now() - chrono::Duration::hours(2),
            pid: None,
            surface: None,
            status: None,
        };
        std::fs::write(path(state, "s1"), serde_json::to_vec(&row).unwrap()).unwrap();
    }

    #[test]
    fn session_ids_cannot_escape_the_sessions_directory() {
        assert!(valid_id("lane-1.codex_2"));
        for bad in ["", "../x", "a/b", ".hidden", "a b"] {
            assert!(!valid_id(bad), "{bad:?} must be refused");
        }
    }

    #[test]
    fn stale_release_is_exactly_once_and_negative_control_is_live() {
        let temp = tempfile::tempdir().unwrap();
        stale(temp.path());
        let mut calls = 0;
        assert_eq!(
            release_orphans(temp.path(), Utc::now(), |_| {
                calls += 1;
                Ok(())
            })
            .released,
            1
        );
        assert_eq!(
            release_orphans(temp.path(), Utc::now(), |_| {
                calls += 1;
                Ok(())
            })
            .released,
            0
        );
        assert_eq!(calls, 1);
        let current = read(temp.path());
        assert_eq!(current[0].status.as_deref(), Some("ORPHANED"));

        let live = SessionRecord {
            last_active: Utc::now(),
            ..current[0].clone()
        };
        std::fs::write(path(temp.path(), "s1"), serde_json::to_vec(&live).unwrap()).unwrap();
        assert_eq!(
            release_orphans(temp.path(), Utc::now(), |_| panic!("live session released")).released,
            0
        );
    }

    #[test]
    fn temporary_files_are_not_sessions_and_releasing_is_durable() {
        let temp = tempfile::tempdir().unwrap();
        stale(temp.path());
        std::fs::write(dir(temp.path()).join(".s1.tmp"), b"not a finalized record").unwrap();
        assert_eq!(read(temp.path()).len(), 1);
        let failed = release_orphans(temp.path(), Utc::now(), |_| Err("release failed".into()));
        assert_eq!(
            (failed.released, failed.failed),
            (0, vec!["s1: release failed".to_owned()])
        );
        assert_eq!(read(temp.path())[0].status.as_deref(), Some("RELEASING"));
        assert_eq!(
            release_orphans(temp.path(), Utc::now(), |_| Ok(())).released,
            1
        );
        assert_eq!(read(temp.path())[0].status.as_deref(), Some("ORPHANED"));
    }

    #[test]
    fn one_unreleasable_session_does_not_stop_the_rest_of_the_pass() {
        let temp = tempfile::tempdir().unwrap();
        stale(temp.path());
        let first = read(temp.path())[0].clone();
        let second = SessionRecord {
            id: "s2".into(),
            ..first
        };
        std::fs::write(
            path(temp.path(), "s2"),
            serde_json::to_vec(&second).unwrap(),
        )
        .unwrap();
        // s1 sorts first and always fails; s2 must still be released.
        let pass = release_orphans(temp.path(), Utc::now(), |row| {
            if row.id == "s1" {
                Err("no pull request".into())
            } else {
                Ok(())
            }
        });
        assert_eq!(pass.released, 1);
        assert_eq!(pass.failed, vec!["s1: no pull request".to_owned()]);
        let rows = read(temp.path());
        let status = |id: &str| rows.iter().find(|r| r.id == id).unwrap().status.clone();
        assert_eq!(status("s1").as_deref(), Some("RELEASING"));
        assert_eq!(status("s2").as_deref(), Some("ORPHANED"));
    }
}
