//! `shipyard cancel-runs <owner/repo>#<n>`: cancel workflow runs of a pull
//! request's head on purpose, or (`--lift`) take that back.
//!
//! Every run gets its marker ([`crate::deliberate_cancel`]) before it is
//! cancelled, so no pass can read the cancel as an interruption in between.
//! A run with a job in progress is refused unless `--allow-started` is given:
//! the cancel is meant to free a runner that has not started yet, not to throw
//! work away. When a cancel does not go through, its marker is lifted again.
//!
//! A lift re-runs the run's cancelled jobs, then writes the lifted marker. The
//! steward calls the same [`lift`] when a marker's time is over.

use std::collections::BTreeMap;
use std::io::Write;

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::Value;

use super::CliFailure;
use crate::advance::Target;
use crate::cloud::GitHubActions;
use crate::config::LoadedConfig;
use crate::deliberate_cancel::{self as marker, MAX_HOURS, Marker, WRITER};
use crate::identity::RuntimeMode;
use crate::merge_steward::DEFAULT_APPROVAL_CONTEXT;

/// The arguments of `shipyard cancel-runs`.
#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)] // Independent flags.
pub(super) struct CancelRunsArgs {
    pub target: String,
    pub runs: Vec<u64>,
    pub reason: Option<String>,
    pub owner: Option<String>,
    pub hours: u32,
    pub allow_started: bool,
    pub lift: bool,
    pub dry_run: bool,
    pub json: bool,
}

/// A workflow run, as far as a cancel or a lift needs it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Run {
    pub id: u64,
    pub name: String,
    pub head: String,
    pub status: String,
    pub conclusion: String,
    pub attempt: u64,
}

impl Run {
    fn completed(&self) -> bool {
        self.status.eq_ignore_ascii_case("completed")
    }

    fn cancelled(&self) -> bool {
        self.completed() && self.conclusion.eq_ignore_ascii_case("cancelled")
    }
}

/// A job of a run's latest attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Job {
    pub name: String,
    pub status: String,
}

/// The markers of a head, by run.
pub(super) type Markers = BTreeMap<u64, Result<Marker, String>>;

/// The reads and writes a cancel and a lift make on one repository.
pub(super) trait RunsGitHub {
    /// The pull request's head, or an error when it is not open.
    fn open_head(&self, number: u64) -> Result<String, String>;
    fn runs(&self, head: &str) -> Result<Vec<Run>, String>;
    fn run(&self, run_id: u64) -> Result<Run, String>;
    fn jobs(&self, run_id: u64) -> Result<Vec<Job>, String>;
    fn markers(&self, head: &str) -> Result<Markers, String>;
    /// Write a marker, and confirm that it counts.
    fn mark(&self, head: &str, run_id: u64, marker: &Marker) -> Result<(), String>;
    fn cancel(&self, run_id: u64) -> Result<(), String>;
    fn rerun(&self, run_id: u64) -> Result<(), String>;
}

/// What was done to one run.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct Row {
    pub run_id: u64,
    /// `cancelled`, `marked` (it was cancelled already), `lifted`, `rerun`,
    /// `skipped`, `failed`, or `would_cancel`, `would_mark` and `would_lift`
    /// in a dry run.
    pub action: &'static str,
    pub detail: String,
}

impl Row {
    fn new(run_id: u64, action: &'static str, detail: impl Into<String>) -> Self {
        Self {
            run_id,
            action,
            detail: detail.into(),
        }
    }
}

fn unfinished(jobs: &[Job]) -> bool {
    jobs.iter()
        .any(|job| !job.status.eq_ignore_ascii_case("completed"))
}

/// The error or skip reason when a job is in progress.
fn busy(jobs: &[Job]) -> Option<String> {
    jobs.iter()
        .find(|job| job.status.eq_ignore_ascii_case("in_progress"))
        .map(|job| format!("job {} is in progress", job.name))
}

/// Cancel `args.runs`, or without any every run of the head that waits for a
/// runner and has no job in progress.
pub(super) fn cancel(
    github: &dyn RunsGitHub,
    number: u64,
    args: &CancelRunsArgs,
    marker: &Marker,
) -> Result<Vec<Row>, String> {
    let head = github.open_head(number)?;
    let named = !args.runs.is_empty();
    let runs = if named {
        args.runs
            .iter()
            .map(|run_id| github.run(*run_id))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        github
            .runs(&head)?
            .into_iter()
            .filter(|run| !run.completed())
            .collect()
    };
    Ok(runs
        .iter()
        .map(|run| {
            cancel_one(github, &head, run, named, args, marker)
                .unwrap_or_else(|error| Row::new(run.id, "failed", error))
        })
        .collect())
}

fn cancel_one(
    github: &dyn RunsGitHub,
    head: &str,
    run: &Run,
    named: bool,
    args: &CancelRunsArgs,
    marker: &Marker,
) -> Result<Row, String> {
    if !run.head.eq_ignore_ascii_case(head) {
        return Err(format!(
            "the run is of {}, not of the head {head}",
            run.head
        ));
    }
    let marker = Marker {
        attempt: run.attempt,
        ..marker.clone()
    };
    if run.completed() {
        if !run.cancelled() {
            return Err(format!("the run has already ended: {}", run.conclusion));
        }
        if args.dry_run {
            return Ok(Row::new(run.id, "would_mark", &run.name));
        }
        github.mark(head, run.id, &marker)?;
        return Ok(Row::new(
            run.id,
            "marked",
            format!("{} was already cancelled", run.name),
        ));
    }
    let jobs = github.jobs(run.id)?;
    if !named {
        if jobs.iter().any(|job| job.name == DEFAULT_APPROVAL_CONTEXT) {
            return Ok(Row::new(run.id, "skipped", "it runs the approval check"));
        }
        if !unfinished(&jobs) {
            return Ok(Row::new(run.id, "skipped", "no job is waiting"));
        }
    }
    if !args.allow_started
        && let Some(busy) = busy(&jobs)
    {
        return if named {
            Err(format!("{busy}; --allow-started cancels it anyway"))
        } else {
            Ok(Row::new(run.id, "skipped", busy))
        };
    }
    if args.dry_run {
        return Ok(Row::new(run.id, "would_cancel", &run.name));
    }
    github.mark(head, run.id, &marker)?;
    // The marker took a moment: look again right before the cancel.
    let still_waiting = if args.allow_started {
        Ok(())
    } else {
        github
            .jobs(run.id)
            .and_then(|jobs| busy(&jobs).map_or(Ok(()), Err))
    };
    let Err(error) = still_waiting.and_then(|()| github.cancel(run.id)) else {
        return Ok(Row::new(run.id, "cancelled", &run.name));
    };
    // Cancelled by someone else meanwhile is what was wanted.
    if github.run(run.id).is_ok_and(|run| run.cancelled()) {
        return Ok(Row::new(run.id, "cancelled", &run.name));
    }
    let lifted = Marker {
        active: false,
        ..marker
    };
    Err(match github.mark(head, run.id, &lifted) {
        Ok(()) => format!("not cancelled: {error}"),
        Err(second) => {
            format!("not cancelled: {error}; its marker could not be lifted either: {second}")
        }
    })
}

/// Lift every active marker of the head, or those of `args.runs`.
pub(super) fn lift_all(
    github: &dyn RunsGitHub,
    number: u64,
    args: &CancelRunsArgs,
) -> Result<Vec<Row>, String> {
    let head = github.open_head(number)?;
    let markers = github.markers(&head)?;
    let mut rows: Vec<Row> = args
        .runs
        .iter()
        .filter(|run_id| !marker::holds(&markers, Some(**run_id)))
        .map(|run_id| Row::new(*run_id, "failed", format!("no active marker at {head}")))
        .collect();
    for (run_id, found) in &markers {
        if !marker::holds(&markers, Some(*run_id))
            || !(args.runs.is_empty() || args.runs.contains(run_id))
        {
            continue;
        }
        rows.push(if args.dry_run {
            let detail = match found {
                Ok(marker) => marker.describe(*run_id),
                Err(error) => error.clone(),
            };
            Row::new(*run_id, "would_lift", detail)
        } else {
            lift(github, &head, *run_id, found.as_ref().ok())
                .unwrap_or_else(|error| Row::new(*run_id, "failed", error))
        });
    }
    Ok(rows)
}

/// End one cancel: re-run the run's cancelled jobs, then write the lifted
/// marker. A run that was re-run since, or that did not end cancelled, only
/// has its marker lifted. The lifted marker comes last, so a failure in
/// between leaves a marker the next lift finishes.
pub(super) fn lift(
    github: &dyn RunsGitHub,
    head: &str,
    run_id: u64,
    found: Option<&Marker>,
) -> Result<Row, String> {
    let run = github.run(run_id)?;
    let attempt = found.map_or(run.attempt, |marker| marker.attempt);
    let same_attempt = run.attempt <= attempt;
    if same_attempt && !run.completed() {
        return Err("GitHub is still cancelling the run; try again in a minute".to_owned());
    }
    let rerun = same_attempt && run.cancelled();
    if rerun {
        github.rerun(run_id)?;
    }
    let lifted = found.map_or_else(
        || Marker {
            active: false,
            until: Utc::now(),
            attempt,
            owner: "shipyard".to_owned(),
            reason: "the marker could not be read".to_owned(),
        },
        |marker| Marker {
            active: false,
            ..marker.clone()
        },
    );
    github.mark(head, run_id, &lifted).map_err(|error| {
        let done = if rerun { "re-run, but " } else { "" };
        format!("{done}its marker is still active: {error}")
    })?;
    Ok(if rerun {
        Row::new(run_id, "rerun", run.name)
    } else {
        Row::new(
            run_id,
            "lifted",
            format!("{}: nothing to re-run, attempt {}", run.name, run.attempt),
        )
    })
}

/// [`RunsGitHub`] over the configured GitHub client.
pub(super) struct LiveRuns<'a> {
    pub(super) actions: &'a GitHubActions,
    pub(super) repo: &'a str,
}

impl LiveRuns<'_> {
    fn get(&self, path: &str) -> Result<Value, String> {
        let raw = self
            .actions
            .run_gh(&["api".to_owned(), format!("repos/{}/{path}", self.repo)])
            .map_err(|error| format!("{path}: {error}"))?;
        serde_json::from_str(&raw).map_err(|error| format!("{path}: unreadable answer: {error}"))
    }
}

fn parse_run(value: &Value) -> Result<Run, String> {
    let text = |key: &str| value.get(key).and_then(Value::as_str);
    let run = || {
        Some(Run {
            id: value.get("id")?.as_u64()?,
            name: text("name").unwrap_or_default().to_owned(),
            head: text("head_sha")?.to_owned(),
            status: text("status")?.to_owned(),
            conclusion: text("conclusion").unwrap_or_default().to_owned(),
            attempt: value.get("run_attempt")?.as_u64()?,
        })
    };
    run().ok_or_else(|| "a workflow run without id, head, status or attempt".to_owned())
}

/// The rows of a listing, which must be complete.
fn listed<'a>(value: &'a Value, key: &str) -> Result<&'a Vec<Value>, String> {
    let rows = value
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("no {key} in the answer"))?;
    if value.get("total_count").and_then(Value::as_u64) != Some(rows.len() as u64) {
        return Err(format!("{key} not listed in full"));
    }
    Ok(rows)
}

/// Whether the status GitHub created is the fleet App's, so that it counts.
fn confirm_writer(answer: &str) -> Result<(), String> {
    let creator = serde_json::from_str::<Value>(answer)
        .ok()
        .and_then(|value| Some(value.pointer("/creator/login")?.as_str()?.to_owned()));
    if creator.as_deref() == Some(WRITER) {
        return Ok(());
    }
    Err(format!(
        "the marker was written by {}, and only {WRITER}'s count: run this where Shipyard uses \
         the fleet App",
        creator.as_deref().unwrap_or("an unnamed account")
    ))
}

impl RunsGitHub for LiveRuns<'_> {
    fn open_head(&self, number: u64) -> Result<String, String> {
        let pull = self.get(&format!("pulls/{number}"))?;
        if pull.get("state").and_then(Value::as_str) != Some("open") {
            return Err(format!("{}#{number} is not open", self.repo));
        }
        pull.pointer("/head/sha")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| "no head in the answer".to_owned())
    }

    fn runs(&self, head: &str) -> Result<Vec<Run>, String> {
        let value = self.get(&format!("actions/runs?head_sha={head}&per_page=100"))?;
        listed(&value, "workflow_runs")?
            .iter()
            .map(parse_run)
            .collect()
    }

    fn run(&self, run_id: u64) -> Result<Run, String> {
        parse_run(&self.get(&format!("actions/runs/{run_id}"))?)
    }

    fn jobs(&self, run_id: u64) -> Result<Vec<Job>, String> {
        let value = self.get(&format!("actions/runs/{run_id}/jobs?per_page=100"))?;
        listed(&value, "jobs")?
            .iter()
            .map(|job| {
                let text = |key: &str| job.get(key).and_then(Value::as_str).map(str::to_owned);
                Some(Job {
                    name: text("name")?,
                    status: text("status")?,
                })
            })
            .collect::<Option<_>>()
            .ok_or_else(|| "a job without name or status".to_owned())
    }

    fn markers(&self, head: &str) -> Result<Markers, String> {
        super::merge_steward_cmd::commit_statuses(self.actions, self.repo, head)
            .map(|checks| marker::markers(&checks))
    }

    fn mark(&self, head: &str, run_id: u64, marker: &Marker) -> Result<(), String> {
        let answer = self
            .actions
            .run_gh(&[
                "api".to_owned(),
                "-X".to_owned(),
                "POST".to_owned(),
                format!("repos/{}/statuses/{head}", self.repo),
                "-f".to_owned(),
                "state=success".to_owned(),
                "-f".to_owned(),
                format!("context={}", marker::context(run_id)),
                "-f".to_owned(),
                format!("description={}", marker.render()),
                "-f".to_owned(),
                format!(
                    "target_url=https://github.com/{}/actions/runs/{run_id}",
                    self.repo
                ),
            ])
            .map_err(|error| format!("the marker could not be written: {error}"))?;
        confirm_writer(&answer)
    }

    fn cancel(&self, run_id: u64) -> Result<(), String> {
        self.actions
            .cancel_workflow_run(self.repo, run_id)
            .map_err(|error| error.to_string())
    }

    fn rerun(&self, run_id: u64) -> Result<(), String> {
        self.actions
            .rerun_failed_jobs(self.repo, run_id)
            .map_err(|error| error.to_string())
    }
}

/// The marker the arguments ask for; each run fills in its own attempt.
fn wanted(args: &CancelRunsArgs, now: DateTime<Utc>) -> Result<Marker, String> {
    if args.hours == 0 || args.hours > MAX_HOURS {
        return Err(format!("--for takes 1 to {MAX_HOURS} hours"));
    }
    let reason = args.reason.clone().unwrap_or_default();
    crate::structured_hold::validate_reason(&reason)?;
    let owner = super::hold_cmd::placer(args.owner.as_deref(), &|name| std::env::var(name).ok())?;
    marker::validate_owner(&owner)?;
    Ok(Marker {
        active: true,
        until: now + Duration::hours(i64::from(args.hours)),
        attempt: 1,
        owner,
        reason,
    })
}

/// `shipyard cancel-runs`.
pub(super) fn cancel_runs_command<W: Write>(
    args: &CancelRunsArgs,
    mode: RuntimeMode,
    stdout: &mut W,
) -> Result<std::process::ExitCode, CliFailure> {
    let usage = |error: String| CliFailure::new(2, format!("cancel-runs refused: {error}"));
    let target = Target::parse(&args.target).map_err(usage)?;
    let marker = if args.lift {
        None
    } else {
        Some(wanted(args, Utc::now()).map_err(usage)?)
    };
    // Machine-global config only, as `shipyard hold` reads it.
    let config = LoadedConfig::load_machine_global(mode)
        .map_err(|error| CliFailure::new(2, format!("config error: {error}")))?;
    let actions = GitHubActions::from_loaded_config(std::env::temp_dir(), &config)
        .with_repo_override(&target.repo);
    let github = LiveRuns {
        actions: &actions,
        repo: &target.repo,
    };
    let rows = match &marker {
        Some(marker) => cancel(&github, target.pr, args, marker),
        None => lift_all(&github, target.pr, args),
    }
    .map_err(|error| CliFailure::new(1, format!("cancel-runs refused: {error}")))?;
    render(&target.label(), &rows, args.json, stdout)
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    Ok(if rows.iter().any(|row| row.action == "failed") {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    })
}

fn render<W: Write>(label: &str, rows: &[Row], json: bool, stdout: &mut W) -> std::io::Result<()> {
    if json {
        let text = serde_json::to_string_pretty(&serde_json::json!({"pr": label, "runs": rows}))
            .map_err(std::io::Error::other)?;
        return writeln!(stdout, "{text}");
    }
    writeln!(stdout, "cancel-runs {label}")?;
    if rows.is_empty() {
        writeln!(stdout, "  no run to act on")?;
    }
    for row in rows {
        writeln!(stdout, "  {} {}: {}", row.run_id, row.action, row.detail)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "cancel_runs_cmd/tests.rs"]
mod tests;
