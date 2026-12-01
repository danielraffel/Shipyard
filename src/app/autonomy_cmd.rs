//! `shipyard autonomy`: the per-repository autonomy mode, seen from the
//! steward host. See [`crate::autonomy`] and `docs/autonomy-mode.md`.
//!
//! `status` reads what the merge steward's last `--apply` pass recorded and
//! makes no GitHub read, so it answers "what is live" even when GitHub or CI
//! is the problem.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::CliFailure;
use super::cli::AutonomyCommand;
use crate::autonomy::{self, Group, Resolution, Row, Snapshot};
use crate::output::write_json_envelope;

pub(super) fn autonomy_command<W: Write>(
    command: AutonomyCommand,
    state_dir: &Path,
    json: bool,
    now: DateTime<Utc>,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    match command {
        AutonomyCommand::Status {
            repo,
            all: _,
            config_file,
            merge_queue,
        } => {
            let entries = match (repo, config_file) {
                (Some(repo), Some(path)) => vec![offline(&repo, &path, merge_queue)?],
                (Some(repo), None) => vec![snapshot_entry(state_dir, &repo)?],
                (None, _) => every_entry(state_dir)?,
            };
            render_status(stdout, json, &entries, now)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// One repository's line in `status`: a resolution, when one is known.
pub(super) struct Entry {
    repo: String,
    /// When the steward recorded it (`None` for `--config-file`).
    at: Option<DateTime<Utc>>,
    resolution: Option<Resolution>,
    /// Why there is no resolution, or what was resolved instead.
    note: Option<String>,
}

fn offline(repo: &str, path: &Path, merge_queue: bool) -> Result<Entry, CliFailure> {
    let raw = std::fs::read_to_string(path)
        .map_err(|error| CliFailure::new(1, format!("{}: {error}", path.display())))?;
    let table = raw.parse::<toml::Table>().map_err(|error| {
        CliFailure::new(1, format!("{} does not parse: {error}", path.display()))
    })?;
    Ok(Entry {
        repo: repo.to_owned(),
        at: None,
        resolution: Some(autonomy::resolve(
            repo,
            "(local file)",
            Some(&table),
            None,
            merge_queue,
            None,
        )),
        note: Some(format!("resolved from {}", path.display())),
    })
}

fn entry_from(repo: &str, snapshot: Option<Snapshot>) -> Entry {
    match snapshot {
        Some(snapshot) => Entry {
            repo: snapshot.resolution.repo.clone(),
            at: Some(snapshot.at),
            resolution: Some(snapshot.resolution),
            note: None,
        },
        None => Entry {
            repo: repo.to_owned(),
            at: None,
            resolution: None,
            note: Some(
                "no steward snapshot here: run on the steward host after an --apply pass, or \
                 pass --config-file"
                    .to_owned(),
            ),
        },
    }
}

fn snapshot_entry(state_dir: &Path, repo: &str) -> Result<Entry, CliFailure> {
    let snapshot =
        autonomy::read_status(state_dir, repo).map_err(|error| CliFailure::new(1, error))?;
    Ok(entry_from(repo, snapshot))
}

/// Every repository with a snapshot, and every repository in the steward's
/// fleet list (a missing list is not an error here).
fn every_entry(state_dir: &Path) -> Result<Vec<Entry>, CliFailure> {
    let mut repos: BTreeMap<String, String> = BTreeMap::new();
    if let Ok(listed) = super::merge_steward_cmd::ready_event::fleet_repos() {
        for repo in listed {
            repos.insert(autonomy::repo_slug(&repo), repo);
        }
    }
    let directory = autonomy::state_subdir(state_dir);
    if let Ok(read) = std::fs::read_dir(&directory) {
        for entry in read.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(slug) = name.strip_suffix(".status.json") {
                repos
                    .entry(slug.to_owned())
                    .or_insert_with(|| slug.replacen("__", "/", 1));
            }
        }
    }
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    for repo in repos.values() {
        if seen.insert(autonomy::repo_slug(repo)) {
            entries.push(snapshot_entry(state_dir, repo)?);
        }
    }
    Ok(entries)
}

fn age(at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Option<i64> {
    at.map(|at| now.signed_duration_since(at).num_seconds())
}

fn outside_names(group: Group) -> Vec<&'static str> {
    autonomy::outside(group)
        .into_iter()
        .map(|knob| knob.name)
        .collect()
}

fn render_status<W: Write>(
    stdout: &mut W,
    json: bool,
    entries: &[Entry],
    now: DateTime<Utc>,
) -> Result<(), CliFailure> {
    let write_error = |error: std::io::Error| CliFailure::new(1, error.to_string());
    if json {
        let repos = entries
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "repo": entry.repo,
                    "at": entry.at,
                    "age_seconds": age(entry.at, now),
                    "resolution": entry.resolution,
                    "note": entry.note,
                })
            })
            .collect::<Vec<_>>();
        let mut data = BTreeMap::new();
        data.insert("repos".to_owned(), Value::Array(repos));
        data.insert(
            "outside_the_steward".to_owned(),
            serde_json::json!(outside_names(Group::Autonomous)),
        );
        data.insert(
            "knobs".to_owned(),
            Value::Array(
                autonomy::KNOBS
                    .iter()
                    .map(|knob| {
                        serde_json::json!({
                            "name": knob.name,
                            "group": knob.group.letter(),
                            "reach": knob.reach,
                            "location": knob.location,
                        })
                    })
                    .collect(),
            ),
        );
        return write_json_envelope(stdout, "autonomy.status", data)
            .map_err(|error| CliFailure::new(1, error.to_string()));
    }
    if entries.is_empty() {
        writeln!(
            stdout,
            "no repositories: no steward snapshot here and no fleet list"
        )
        .map_err(write_error)?;
    }
    for entry in entries {
        render_entry(stdout, entry, now).map_err(write_error)?;
    }
    writeln!(
        stdout,
        "\nGroups: A safety and restrictions, B landing, C autonomous acts, D signals. The \
         mode never sets A, B or D.\nOutside the steward (a repository switch does not reach \
         these acts): {}",
        outside_names(Group::Autonomous).join(", ")
    )
    .map_err(write_error)?;
    Ok(())
}

fn render_entry<W: Write>(
    stdout: &mut W,
    entry: &Entry,
    now: DateTime<Utc>,
) -> std::io::Result<()> {
    let Some(resolution) = &entry.resolution else {
        return writeln!(
            stdout,
            "{}: {}",
            entry.repo,
            entry.note.as_deref().unwrap_or("unknown")
        );
    };
    let key = &resolution.base_key;
    write!(
        stdout,
        "{} ({})   base mode: {} (epoch {})   effective: {}",
        resolution.repo,
        resolution.base,
        key.mode.label(),
        key.epoch,
        resolution.effective_mode.label(),
    )?;
    if let Some(seconds) = age(entry.at, now) {
        write!(stdout, "   snapshot: {}m old", seconds.max(0) / 60)?;
    }
    writeln!(stdout)?;
    for note in [
        entry.note.as_deref(),
        key.error.as_deref(),
        resolution.config_error.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        writeln!(stdout, "  note: {note}")?;
    }
    writeln!(
        stdout,
        "  {:<28} {:<5} {:<10} {:<8} {:<10} {:<14} why",
        "knob", "group", "explicit", "mode", "effective", "source"
    )?;
    for row in &resolution.rows {
        render_row(stdout, row)?;
    }
    Ok(())
}

fn render_row<W: Write>(stdout: &mut W, row: &Row) -> std::io::Result<()> {
    let dash = |value: &Option<String>| value.clone().unwrap_or_else(|| "-".to_owned());
    let source = serde_json::to_value(row.source)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default();
    writeln!(
        stdout,
        "  {:<28} {:<5} {:<10} {:<8} {:<10} {:<14} {}",
        row.knob,
        row.group,
        dash(&row.explicit),
        dash(&row.mode),
        dash(&row.effective),
        source,
        row.why
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(command: AutonomyCommand, state: &Path, json: bool) -> String {
        let mut out = Vec::new();
        autonomy_command(command, state, json, Utc::now(), &mut out).expect("status");
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn status_reads_the_steward_snapshot_and_makes_no_github_read() {
        let state = tempfile::tempdir().expect("temp");
        let resolved = autonomy::resolve(
            "o/r",
            "main",
            Some(
                &"[autonomy]\nmode = \"shadow\"\nepoch = 2\n"
                    .parse()
                    .expect("toml"),
            ),
            None,
            true,
            None,
        );
        autonomy::write_status(state.path(), &resolved, Utc::now()).expect("write");
        let text = run(
            AutonomyCommand::Status {
                repo: Some("o/r".to_owned()),
                all: false,
                config_file: None,
                merge_queue: false,
            },
            state.path(),
            false,
        );
        assert!(text.contains("base mode: shadow (epoch 2)"), "{text}");
        assert!(text.contains("mq_stall_recover"), "{text}");
        assert!(text.contains("tartci_host_agents"), "{text}");
        assert!(text.contains("release_workflows"), "{text}");
        let json: Value = serde_json::from_str(&run(
            AutonomyCommand::Status {
                repo: Some("o/r".to_owned()),
                all: false,
                config_file: None,
                merge_queue: false,
            },
            state.path(),
            true,
        ))
        .expect("json");
        assert_eq!(
            json.pointer("/repos/0/resolution/effective_mode"),
            Some(&Value::from("shadow")),
            "{json}"
        );
    }

    #[test]
    fn status_resolves_a_local_config_file() {
        let state = tempfile::tempdir().expect("temp");
        let path = state.path().join("config.toml");
        std::fs::write(
            &path,
            "[autonomy]\nmode = \"full\"\n[auto_merge]\nflake_requeue = \"apply\"\n",
        )
        .expect("write");
        let text = run(
            AutonomyCommand::Status {
                repo: Some("o/r".to_owned()),
                all: false,
                config_file: Some(path),
                merge_queue: true,
            },
            state.path(),
            false,
        );
        assert!(text.contains("base mode: full"), "{text}");
        assert!(
            text.lines()
                .any(|line| line.contains("flake_requeue") && line.contains("explicit")),
            "{text}"
        );
    }

    #[test]
    fn status_without_a_snapshot_says_so() {
        let state = tempfile::tempdir().expect("temp");
        let text = run(
            AutonomyCommand::Status {
                repo: Some("o/r".to_owned()),
                all: false,
                config_file: None,
                merge_queue: false,
            },
            state.path(),
            false,
        );
        assert!(text.contains("no steward snapshot"), "{text}");
    }
}
