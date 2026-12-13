//! Durable local session heartbeats used by fleet-report.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use chrono::{DateTime, Utc};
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
        .filter_map(|entry| serde_json::from_str(&std::fs::read_to_string(entry.path()).ok()?).ok())
        .collect::<Vec<_>>();
    rows.sort_by(|a: &SessionRecord, b: &SessionRecord| a.id.cmp(&b.id));
    rows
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
            let bytes = serde_json::to_vec_pretty(&record).expect("session record serialize");
            let temp = path(state, &format!(".{id}.tmp"));
            std::fs::write(&temp, bytes).map_err(|e| CliFailure::new(1, e.to_string()))?;
            std::fs::rename(temp, path(state, &id))
                .map_err(|e| CliFailure::new(1, e.to_string()))?;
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
                if row.last_active < cutoff
                    && row
                        .status
                        .as_deref()
                        .is_none_or(|s| s == "stopped" || s == "ORPHANED")
                    && std::fs::remove_file(path(state, &row.id)).is_ok()
                {
                    removed += 1;
                }
            }
            writeln!(out, "pruned {removed}").unwrap();
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub(super) fn release_orphans<F>(state: &Path, now: DateTime<Utc>, mut release: F) -> usize
where
    F: FnMut(&SessionRecord) -> bool,
{
    let mut count = 0;
    for mut row in read(state) {
        if row.status.as_deref() == Some("ORPHANED")
            || row.last_active > now - chrono::Duration::minutes(45)
            || row.pr.is_none()
        {
            continue;
        }
        if release(&row) {
            row.status = Some("ORPHANED".to_owned());
            let _ = std::fs::write(
                path(state, &row.id),
                serde_json::to_vec_pretty(&row).unwrap(),
            );
            count += 1;
        }
    }
    count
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
                true
            }),
            1
        );
        assert_eq!(
            release_orphans(temp.path(), Utc::now(), |_| {
                calls += 1;
                true
            }),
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
            release_orphans(temp.path(), Utc::now(), |_| panic!("live session released")),
            0
        );
    }
}
