//! `shipyard autonomy`: the per-repository autonomy mode, seen from the
//! steward host. See [`crate::autonomy`] and `docs/autonomy-mode.md`.
//!
//! `status` reads what the merge steward's last `--apply` pass recorded and
//! makes no GitHub read, so it answers "what is live" even when GitHub or CI
//! is the problem. `off` and `resume` write the host clamp
//! ([`crate::autonomy::clamp`]) and likewise need no GitHub, CI or merge
//! path.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::CliFailure;
use super::cli::AutonomyCommand;
use crate::autonomy::{self, Group, Resolution, Row, Snapshot, clamp};
use crate::output::write_json_envelope;

/// The steward's fleet list.
pub(super) type FleetList<'a> = &'a dyn Fn() -> Result<Vec<String>, String>;

pub(super) fn autonomy_command<W: Write>(
    command: AutonomyCommand,
    state_dir: &Path,
    global_dir: &Path,
    fleet: FleetList<'_>,
    json: bool,
    now: DateTime<Utc>,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    match command {
        AutonomyCommand::Off { repo, all, reason } => {
            require_steward_host(state_dir, global_dir)?;
            off_command(state_dir, fleet, repo, all, &reason, json, now, stdout)?;
        }
        AutonomyCommand::Resume {
            repo,
            all,
            yes: _,
            reason,
        } => {
            require_steward_host(state_dir, global_dir)?;
            resume_command(state_dir, fleet, repo, all, &reason, json, now, stdout)?;
        }
        AutonomyCommand::Status {
            repo,
            all: _,
            config_file,
            merge_queue,
        } => {
            let entries = match (repo, config_file) {
                (Some(repo), Some(path)) => vec![offline(&repo, &path, merge_queue)?],
                (Some(repo), None) => vec![snapshot_entry(state_dir, &repo)?],
                (None, _) => every_entry(state_dir, fleet)?,
            };
            render_status(stdout, json, &entries, now)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Refuse `off` and `resume` on any host but the steward host (the one
/// `[merge_queue] mutation_machine` names): the steward reads clamps only
/// from its own state directory, so a clamp written elsewhere clamps nothing.
fn require_steward_host(state_dir: &Path, global_dir: &Path) -> Result<(), CliFailure> {
    let authority = crate::merge_queue_control::authority_status(
        state_dir,
        Path::new("."),
        crate::identity::RuntimeMode::Shipyard,
        global_dir,
    )
    .map_err(|error| CliFailure::new(1, error))?;
    if authority["authority_matches"].as_bool() == Some(true) {
        return Ok(());
    }
    let machine = authority["machine"].as_str().unwrap_or("unconfigured");
    let message = match authority["mutation_machine"].as_str() {
        Some(steward) => format!(
            "refused: this host's machine tag is `{machine}`, but the steward host is `{steward}` \
             ([merge_queue] mutation_machine). The steward reads clamps only from its own state \
             directory, so nothing was written. Run this command on `{steward}`."
        ),
        None => format!(
            "refused: [merge_queue] mutation_machine is not configured on this host (machine tag \
             `{machine}`), so it is not the steward host and nothing was written. Run this \
             command on the steward host."
        ),
    };
    Err(CliFailure::new(1, message))
}

/// One repository's line in `status`: a resolution, when one is known.
pub(super) struct Entry {
    repo: String,
    /// When the steward recorded it (`None` for `--config-file`).
    at: Option<DateTime<Utc>>,
    resolution: Option<Resolution>,
    /// Why there is no resolution, or what was resolved instead.
    note: Option<String>,
    /// The clamp files on this host now (the repository's and the fleet's).
    clamp_files: Vec<String>,
}

/// The clamp files on this host for `repo`, described.
fn live_clamps(state_dir: &Path, repo: &str) -> Vec<String> {
    [repo, clamp::FLEET]
        .into_iter()
        .filter_map(|scope| match clamp::read_file(state_dir, scope) {
            clamp::FileRead::Absent => None,
            clamp::FileRead::Valid(file) => Some(format!(
                "{} {} ({:?}, {}, \"{}\")",
                file.level.label(),
                file.id,
                file.origin,
                file.at.format("%Y-%m-%dT%H:%MZ"),
                file.reason
            )),
            clamp::FileRead::Malformed(detail) => {
                Some(format!("malformed, reads as off: {detail}"))
            }
        })
        .collect()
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
            &crate::autonomy::clamp::PassClamp::default(),
        )),
        note: Some(format!("resolved from {}", path.display())),
        clamp_files: Vec::new(),
    })
}

fn entry_from(state_dir: &Path, repo: &str, snapshot: Option<Snapshot>) -> Entry {
    let clamp_files = live_clamps(state_dir, repo);
    match snapshot {
        Some(snapshot) => Entry {
            repo: snapshot.resolution.repo.clone(),
            at: Some(snapshot.at),
            resolution: Some(snapshot.resolution),
            note: None,
            clamp_files,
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
            clamp_files,
        },
    }
}

fn snapshot_entry(state_dir: &Path, repo: &str) -> Result<Entry, CliFailure> {
    let snapshot =
        autonomy::read_status(state_dir, repo).map_err(|error| CliFailure::new(1, error))?;
    Ok(entry_from(state_dir, repo, snapshot))
}

/// Every repository with a snapshot, and every repository in the steward's
/// fleet list (a missing list is not an error here).
fn every_entry(state_dir: &Path, fleet: FleetList<'_>) -> Result<Vec<Entry>, CliFailure> {
    let mut repos: BTreeMap<String, String> = BTreeMap::new();
    if let Ok(listed) = fleet() {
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
                    "clamp_files": entry.clamp_files,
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
        writeln!(
            stdout,
            "{}: {}",
            entry.repo,
            entry.note.as_deref().unwrap_or("unknown")
        )?;
        for file in &entry.clamp_files {
            writeln!(stdout, "  clamp file now: {file}")?;
        }
        return Ok(());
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
    write!(
        stdout,
        "   clamp: {}   landing: {}",
        resolution.clamp.level.map_or("none", |level| level.label()),
        if resolution.clamp.level == Some(clamp::Level::Halt) {
            "running (halt is reserved and acts as off)"
        } else {
            "running"
        }
    )?;
    if let Some(seconds) = age(entry.at, now) {
        write!(stdout, "   snapshot: {}m old", seconds.max(0) / 60)?;
    }
    writeln!(stdout)?;
    for why in &resolution.clamp.why {
        writeln!(stdout, "  clamp: {why}")?;
    }
    for finding in &resolution.clamp.findings {
        writeln!(stdout, "  finding: {finding}")?;
    }
    for file in &entry.clamp_files {
        writeln!(stdout, "  clamp file now: {file}")?;
    }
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
        "  {:<28} {:<5} {:<10} {:<8} {:<8} {:<10} {:<14} why",
        "knob", "group", "explicit", "mode", "clamp", "effective", "source"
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
        "  {:<28} {:<5} {:<10} {:<8} {:<8} {:<10} {:<14} {}",
        row.knob,
        row.group,
        dash(&row.explicit),
        dash(&row.mode),
        dash(&row.clamp),
        dash(&row.effective),
        source,
        row.why
    )
}

/// The changes a clamp makes to `repo`, from its last steward snapshot: one
/// line per group C knob whose value it lowers.
fn clamp_changes(state_dir: &Path, repo: &str) -> Vec<String> {
    let Ok(Some(snapshot)) = autonomy::read_status(state_dir, repo) else {
        return vec![
            "no steward snapshot here: every group C act is forced down from the next pass"
                .to_owned(),
        ];
    };
    let changes = snapshot
        .resolution
        .rows
        .iter()
        .filter(|row| row.group == Group::Autonomous.letter())
        .filter_map(|row| match (&row.effective, &row.if_clamped) {
            (Some(now), Some(clamped)) if now != clamped => {
                let source = serde_json::to_value(row.source)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default();
                Some(format!("{} {now} -> {clamped} ({source})", row.knob))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    if changes.is_empty() {
        vec!["no group C act is live, so nothing changes now".to_owned()]
    } else {
        changes
    }
}

/// The repositories `--all` names, and why the list could not be read.
fn targets(
    fleet: FleetList<'_>,
    repo: Option<String>,
    all: bool,
) -> Result<(Vec<String>, Option<String>), CliFailure> {
    match (repo, all) {
        (Some(repo), false) => Ok((vec![repo.trim().to_owned()], None)),
        (None, true) => match fleet() {
            Ok(repos) => Ok((repos, None)),
            Err(error) => Ok((Vec::new(), Some(error))),
        },
        _ => Err(CliFailure::new(2, "pass exactly one of --repo or --all")),
    }
}

fn require_reason(reason: &str) -> Result<&str, CliFailure> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(CliFailure::new(2, "--reason must not be empty"));
    }
    Ok(reason)
}

#[allow(clippy::too_many_arguments)]
fn off_command<W: Write>(
    state_dir: &Path,
    fleet: FleetList<'_>,
    repo: Option<String>,
    all: bool,
    reason: &str,
    json: bool,
    now: DateTime<Utc>,
    stdout: &mut W,
) -> Result<(), CliFailure> {
    let reason = require_reason(reason)?;
    let (mut repos, fleet_error) = targets(fleet, repo, all)?;
    if all {
        repos.push(clamp::FLEET.to_owned());
    }
    let mut written = Vec::new();
    for repo in &repos {
        let file = clamp::write_off(state_dir, repo, clamp::Level::Off, reason, now)
            .map_err(|error| CliFailure::new(1, error))?;
        let changes = if repo == clamp::FLEET {
            vec![
                "fleet clamp: every repository the steward passes, including ones added later"
                    .to_owned(),
            ]
        } else {
            clamp_changes(state_dir, repo)
        };
        written.push((repo.clone(), file, changes));
    }
    let write_error = |error: std::io::Error| CliFailure::new(1, error.to_string());
    if json {
        let mut data = BTreeMap::new();
        data.insert(
            "clamps".to_owned(),
            Value::Array(
                written
                    .iter()
                    .map(|(repo, file, changes)| {
                        serde_json::json!({
                            "repo": repo,
                            "id": file.id,
                            "level": file.level,
                            "path": clamp::clamp_path(state_dir, repo),
                            "changes": changes,
                        })
                    })
                    .collect(),
            ),
        );
        if let Some(error) = &fleet_error {
            data.insert("fleet_list_error".to_owned(), Value::from(error.clone()));
        }
        return write_json_envelope(stdout, "autonomy.off", data)
            .map_err(|error| CliFailure::new(1, error.to_string()));
    }
    for (repo, file, changes) in &written {
        writeln!(
            stdout,
            "{repo}: clamped off ({}): {}",
            file.id,
            changes.join(", ")
        )
        .map_err(write_error)?;
    }
    if let Some(error) = &fleet_error {
        writeln!(
            stdout,
            "fleet list unreadable ({error}); the fleet clamp still covers every repository the \
             steward passes"
        )
        .map_err(write_error)?;
    }
    writeln!(
        stdout,
        "Landing, safety and signals keep running. Takes effect at each repository's next \
         steward pass; a pass in flight takes no further dwell act, removal, cancel or \
         re-enqueue. Lift with: shipyard autonomy \
         resume {} --reason \"...\"",
        if all {
            "--all --yes".to_owned()
        } else {
            format!("--repo {}", repos[0])
        }
    )
    .map_err(write_error)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn resume_command<W: Write>(
    state_dir: &Path,
    fleet: FleetList<'_>,
    repo: Option<String>,
    all: bool,
    reason: &str,
    json: bool,
    now: DateTime<Utc>,
    stdout: &mut W,
) -> Result<(), CliFailure> {
    let reason = require_reason(reason)?;
    let (mut repos, fleet_error) = targets(fleet, repo, all)?;
    if all {
        repos.push(clamp::FLEET.to_owned());
    }
    let mut outcomes = Vec::new();
    for repo in &repos {
        let outcome = clamp::resume(state_dir, repo, reason, now)
            .map_err(|error| CliFailure::new(1, error))?;
        outcomes.push((repo.clone(), outcome));
    }
    let fleet_clamp_stays = !all
        && matches!(
            clamp::read_file(state_dir, clamp::FLEET),
            clamp::FileRead::Valid(_) | clamp::FileRead::Malformed(_)
        );
    let write_error = |error: std::io::Error| CliFailure::new(1, error.to_string());
    if json {
        let mut data = BTreeMap::new();
        data.insert(
            "resumed".to_owned(),
            Value::Array(
                outcomes
                    .iter()
                    .map(|(repo, outcome)| serde_json::json!({"repo": repo, "result": outcome}))
                    .collect(),
            ),
        );
        if let Some(error) = &fleet_error {
            data.insert("fleet_list_error".to_owned(), Value::from(error.clone()));
        }
        return write_json_envelope(stdout, "autonomy.resume", data)
            .map_err(|error| CliFailure::new(1, error.to_string()));
    }
    for (repo, outcome) in &outcomes {
        let line = match outcome {
            clamp::Resumed::Lifted { ids, stop_rule } => {
                let mut line = format!(
                    "lifted {}; the steward restores the base config's values at its next pass",
                    ids.join(", ")
                );
                if !stop_rule.is_empty() {
                    line.push_str("; stop-rule clamp ");
                    line.push_str(&stop_rule.join(", "));
                    line.push_str(" stays until a higher [autonomy] epoch");
                }
                line
            }
            clamp::Resumed::NoClamp => "no clamp".to_owned(),
            clamp::Resumed::StopRule { ids } => format!(
                "{} was written by a stop rule; only a higher [autonomy] epoch on the base lifts it",
                ids.join(", ")
            ),
            clamp::Resumed::Malformed { detail, ids } => format!(
                "lifted {} from the log, but the clamp file does not parse, so it still reads as \
                 off; remove it by hand once its cause is known: {detail}",
                if ids.is_empty() {
                    "nothing".to_owned()
                } else {
                    ids.join(", ")
                }
            ),
        };
        let line = if fleet_clamp_stays && repo != clamp::FLEET {
            format!(
                "{line}. The fleet clamp (_all) is still in force, so it stays clamped until \
                 `shipyard autonomy resume --all --yes`"
            )
        } else {
            line
        };
        writeln!(stdout, "{repo}: {line}").map_err(write_error)?;
    }
    if let Some(error) = &fleet_error {
        writeln!(stdout, "fleet list unreadable: {error}").map_err(write_error)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(command: AutonomyCommand, state: &Path, json: bool) -> String {
        let mut out = Vec::new();
        let fleet = || Ok(vec!["o/r".to_owned()]);
        autonomy_command(command, state, state, &fleet, json, Utc::now(), &mut out)
            .expect("status");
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
            &autonomy::clamp::PassClamp::default(),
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

    fn run_with(command: AutonomyCommand, state: &Path, fleet: FleetList<'_>) -> String {
        let mut out = Vec::new();
        steward_host(state);
        autonomy_command(
            command,
            state,
            &state.join("global"),
            fleet,
            false,
            Utc::now(),
            &mut out,
        )
        .expect("command");
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn off_all_clamps_every_listed_repository_and_the_fleet() {
        let state = tempfile::tempdir().expect("temp");
        let fleet = || Ok(vec!["o/one".to_owned(), "o/two".to_owned()]);
        let text = run_with(
            AutonomyCommand::Off {
                repo: None,
                all: true,
                reason: "travel".to_owned(),
            },
            state.path(),
            &fleet,
        );
        for repo in ["o/one", "o/two", clamp::FLEET] {
            assert!(
                matches!(
                    clamp::read_file(state.path(), repo),
                    clamp::FileRead::Valid(_)
                ),
                "{repo}: {text}"
            );
            assert!(text.contains(&format!("{repo}: clamped off")), "{text}");
        }
        // A repository added to the fleet later is clamped by the fleet file.
        let mut memory = clamp::Memory::default();
        assert!(
            clamp::evaluate(
                state.path(),
                "o/added-later",
                Some(0),
                &mut memory,
                &clamp::LabelRead::NotRead
            )
            .clamped()
        );
        let rows = clamp::read_switch(state.path()).expect("log");
        assert_eq!(rows.len(), 3);
        // Resume --all lifts every one of them.
        run_with(
            AutonomyCommand::Resume {
                repo: None,
                all: true,
                yes: true,
                reason: "back".to_owned(),
            },
            state.path(),
            &fleet,
        );
        for repo in ["o/one", "o/two", clamp::FLEET] {
            assert_eq!(
                clamp::read_file(state.path(), repo),
                clamp::FileRead::Absent
            );
        }
    }

    #[test]
    fn off_names_what_it_lowers_from_the_snapshot() {
        let state = tempfile::tempdir().expect("temp");
        let resolved = autonomy::resolve(
            "o/r",
            "main",
            Some(
                &"[auto_merge]\nflake_requeue = \"apply\"\n"
                    .parse()
                    .expect("toml"),
            ),
            None,
            true,
            Some(&autonomy::StewardFlags {
                infra_rerun: "enforce".to_owned(),
                ..autonomy::StewardFlags::default()
            }),
            &clamp::PassClamp::default(),
        );
        autonomy::write_status(state.path(), &resolved, Utc::now()).expect("write");
        let fleet = || Ok(Vec::new());
        let text = run_with(
            AutonomyCommand::Off {
                repo: Some("o/r".to_owned()),
                all: false,
                reason: "travel".to_owned(),
            },
            state.path(),
            &fleet,
        );
        assert!(
            text.contains("flake_requeue apply -> shadow (explicit)"),
            "{text}"
        );
        assert!(
            text.contains("infra_rerun enforce -> shadow (host)"),
            "{text}"
        );
        assert!(
            text.contains("Landing, safety and signals keep running"),
            "{text}"
        );
        let status = run(
            AutonomyCommand::Status {
                repo: Some("o/r".to_owned()),
                all: false,
                config_file: None,
                merge_queue: false,
            },
            state.path(),
            false,
        );
        assert!(status.contains("clamp file now: off"), "{status}");
    }

    #[test]
    fn off_needs_a_reason() {
        let state = tempfile::tempdir().expect("temp");
        let fleet = || Ok(Vec::new());
        let mut out = Vec::new();
        let error = autonomy_command(
            AutonomyCommand::Off {
                repo: Some("o/r".to_owned()),
                all: false,
                reason: "  ".to_owned(),
            },
            state.path(),
            &steward_host(state.path()),
            &fleet,
            false,
            Utc::now(),
            &mut out,
        )
        .expect_err("refused");
        assert_eq!(error.code, 2);
        assert_eq!(
            clamp::read_file(state.path(), "o/r"),
            clamp::FileRead::Absent
        );
    }

    /// Make `state` this host's state directory on the steward host: a
    /// machine tag that `[merge_queue] mutation_machine` names. Returns the
    /// global config directory.
    fn steward_host(state: &Path) -> std::path::PathBuf {
        let global = state.join("global");
        std::fs::create_dir_all(&global).expect("global");
        std::fs::write(
            global.join("config.toml"),
            "[merge_queue]\nmutation_machine = \"studio\"\n",
        )
        .expect("config");
        std::fs::write(state.join("machine-tag"), "studio\n").expect("tag");
        global
    }

    /// On any other host `off` writes nothing and says where to run it.
    #[test]
    fn off_and_resume_refuse_on_a_host_that_is_not_the_steward_host() {
        let state = tempfile::tempdir().expect("temp");
        let global = steward_host(state.path());
        std::fs::write(state.path().join("machine-tag"), "m5studio\n").expect("tag");
        let fleet = || Ok(vec!["o/r".to_owned()]);
        for command in [
            AutonomyCommand::Off {
                repo: None,
                all: true,
                reason: "travel".to_owned(),
            },
            AutonomyCommand::Resume {
                repo: Some("o/r".to_owned()),
                all: false,
                yes: false,
                reason: "back".to_owned(),
            },
        ] {
            let mut out = Vec::new();
            let error = autonomy_command(
                command,
                state.path(),
                &global,
                &fleet,
                false,
                Utc::now(),
                &mut out,
            )
            .expect_err("refused");
            assert_eq!(error.code, 1);
            assert!(
                error.message().contains("the steward host is `studio`"),
                "{}",
                error.message()
            );
            let text = String::from_utf8(out).expect("utf8");
            assert!(!text.contains("clamped off"), "{text}");
        }
        for repo in ["o/r", clamp::FLEET] {
            assert_eq!(
                clamp::read_file(state.path(), repo),
                clamp::FileRead::Absent
            );
        }
        assert!(clamp::read_switch(state.path()).expect("log").is_empty());
    }

    #[test]
    fn resume_of_one_repository_says_the_fleet_clamp_stays() {
        let state = tempfile::tempdir().expect("temp");
        let fleet = || Ok(vec!["o/r".to_owned()]);
        run_with(
            AutonomyCommand::Off {
                repo: None,
                all: true,
                reason: "travel".to_owned(),
            },
            state.path(),
            &fleet,
        );
        let text = run_with(
            AutonomyCommand::Resume {
                repo: Some("o/r".to_owned()),
                all: false,
                yes: false,
                reason: "back".to_owned(),
            },
            state.path(),
            &fleet,
        );
        assert!(
            text.contains("The fleet clamp (_all) is still in force"),
            "{text}"
        );
    }
}
