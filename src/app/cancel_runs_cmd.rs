//! Cancel workflow runs deliberately, or lift a deliberate cancellation.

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
use crate::head_approval::{read_policy_repository_side, trusted_signal};
use crate::identity::RuntimeMode;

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
    pub path: String,
    pub event: String,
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
    fn jobs(&self, run: &Run) -> Result<Vec<Job>, String>;
    fn approval_paths(&self, number: u64) -> Result<Vec<String>, String>;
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
    /// `skipped`, `failed`, or a `would_*` action in a dry run.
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

fn wait_eligibility(jobs: &[Job], named: bool, allow_started: bool) -> Result<(), String> {
    if named && allow_started {
        return Ok(());
    }
    if let Some(job) = jobs.iter().find(|job| job.status == "in_progress") {
        let override_help = if named {
            "; --allow-started cancels it anyway"
        } else {
            ""
        };
        return Err(format!("job {} is in progress{override_help}", job.name));
    }
    // A new attempt has no jobs for a moment.
    if named && jobs.is_empty() {
        return Err("no job is listed; pass --allow-started to cancel anyway".to_owned());
    }
    if named || jobs.iter().any(|job| job.status == "queued") {
        Ok(())
    } else {
        Err("no queued job".to_owned())
    }
}

pub(super) fn cancel(
    github: &dyn RunsGitHub,
    number: u64,
    args: &CancelRunsArgs,
    marker: &Marker,
) -> Result<Vec<Row>, String> {
    let head = github.open_head(number)?;
    let named = !args.runs.is_empty();
    let (runs, protected) = if named {
        (
            args.runs.iter().map(|&id| (id, github.run(id))).collect(),
            Vec::new(),
        )
    } else {
        let protected = github.approval_paths(number)?;
        let runs = github
            .runs(&head)?
            .into_iter()
            .filter(|run| !run.completed())
            .map(|run| (run.id, Ok(run)))
            .collect::<Vec<_>>();
        (runs, protected)
    };
    Ok(runs
        .into_iter()
        .map(|(id, run)| {
            run.and_then(|run| {
                if run.id != id || run.head != head {
                    return Err("workflow run does not match the requested ID and head".to_owned());
                }
                if !named && (run.event == "pull_request_target" || protected.contains(&run.path)) {
                    return Ok(Row::new(id, "skipped", "protected workflow"));
                }
                cancel_one(github, number, &run, args, marker)
            })
            .unwrap_or_else(|error| Row::new(id, "failed", error))
        })
        .collect())
}

fn exact_run(github: &dyn RunsGitHub, head: &str, id: u64) -> Result<Run, String> {
    let current = github.run(id)?;
    if current.id != id || current.head != head {
        return Err("workflow run no longer matches the requested ID and head".to_owned());
    }
    Ok(current)
}

fn write_marker(github: &dyn RunsGitHub, run: &Run, marker: &Marker) -> Result<(), String> {
    github.mark(&run.head, run.id, marker).or_else(|error| {
        let observed = github.markers(&run.head)?;
        if matches!(observed.get(&run.id), Some(Ok(found)) if found.render() == marker.render()) {
            Ok(())
        } else {
            Err(format!("marker write unconfirmed: {error}"))
        }
    })
}

fn cancel_one(
    github: &dyn RunsGitHub,
    number: u64,
    run: &Run,
    args: &CancelRunsArgs,
    marker: &Marker,
) -> Result<Row, String> {
    let named = !args.runs.is_empty();
    let marker = Marker {
        attempt: run.attempt,
        ..marker.clone()
    };
    let check_jobs = |jobs: &[Job]| wait_eligibility(jobs, named, args.allow_started);
    if run.completed() && !run.cancelled() {
        return Err(format!("the run has already ended: {}", run.conclusion));
    }
    if !run.completed()
        && let Err(error) = check_jobs(&github.jobs(run)?)
    {
        return if named {
            Err(error)
        } else {
            Ok(Row::new(run.id, "skipped", error))
        };
    }
    if args.dry_run {
        return Ok(Row::new(
            run.id,
            if run.cancelled() {
                "would_mark"
            } else {
                "would_cancel"
            },
            &run.name,
        ));
    }
    let refresh = || {
        if github.open_head(number)? != run.head {
            return Err("pull request head changed".to_owned());
        }
        exact_run(github, &run.head, run.id)
    };
    if !run.cancelled() && marker::holds(&github.markers(&run.head)?, Some(run.id)) {
        return Err("an active marker already exists; reconcile it with --lift".to_owned());
    }
    let current = refresh()?;
    if current != *run {
        return Err("workflow run changed before marking".to_owned());
    }
    write_marker(github, run, &marker)?;
    if run.cancelled() {
        return Ok(Row::new(run.id, "marked", &run.name));
    }

    let recheck = (|| {
        let current = refresh()?;
        if current.attempt != run.attempt
            || current.path != run.path
            || current.event != run.event
            || current.completed()
        {
            return Err("workflow run changed before cancellation".to_owned());
        }
        // Read last: a job may have started during the calls above.
        if !named || !args.allow_started {
            check_jobs(&github.jobs(run)?)?;
        }
        Ok(())
    })();
    let sent = recheck.is_ok();
    let cancelled = Row::new(run.id, "cancelled", &run.name);
    let Err(error) = recheck.and_then(|()| github.cancel(run.id)) else {
        return Ok(cancelled);
    };
    let current = exact_run(github, &run.head, run.id);
    if matches!(&current, Ok(current) if current.attempt == run.attempt && current.cancelled()) {
        return Ok(cancelled);
    }
    if !matches!(current, Ok(current) if (current.attempt > run.attempt && !sent)
        || (current.attempt == run.attempt && (current.completed() || !sent)))
    {
        return Err(format!("cancel unconfirmed; marker retained: {error}"));
    }
    lift_marker(github, run, &marker)
        .map_err(|second| format!("cancel failed: {error}; marker lift unconfirmed: {second}"))?;
    Err(error)
}

fn same_marker(github: &dyn RunsGitHub, run: &Run, marker: &Marker) -> Result<(), String> {
    let found = github.markers(&run.head)?;
    if !matches!(found.get(&run.id), Some(Ok(found)) if found.render() == marker.render()) {
        return Err("active marker changed".to_owned());
    }
    Ok(())
}

fn lift_marker(github: &dyn RunsGitHub, run: &Run, marker: &Marker) -> Result<(), String> {
    same_marker(github, run, marker)?;
    write_marker(
        github,
        run,
        &Marker {
            active: false,
            ..marker.clone()
        },
    )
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
        let row = found
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|marker| lift(github, number, &head, *run_id, marker, args.dry_run));
        rows.push(row.unwrap_or_else(|error| Row::new(*run_id, "failed", error)));
    }
    Ok(rows)
}

fn lift(
    github: &dyn RunsGitHub,
    number: u64,
    head: &str,
    run_id: u64,
    marker: &Marker,
    dry_run: bool,
) -> Result<Row, String> {
    let run = exact_run(github, head, run_id)?;
    if run.attempt < marker.attempt {
        return Err("run attempt precedes the marker".to_owned());
    }
    let same_attempt = run.attempt == marker.attempt;
    if same_attempt && !run.completed() {
        return Err("GitHub is still cancelling the run; try again in a minute".to_owned());
    }
    let rerun = same_attempt && run.cancelled();
    if dry_run {
        return Ok(Row::new(
            run_id,
            if rerun { "would_rerun" } else { "would_lift" },
            run.name,
        ));
    }
    if rerun {
        same_marker(github, &run, marker)?;
        if github.open_head(number)? != head {
            return Err("pull request head changed".to_owned());
        }
    }
    if rerun
        && let Err(error) = github.rerun(run_id)
        && !exact_run(github, head, run_id).is_ok_and(|current| current.attempt > run.attempt)
    {
        return Err(format!("rerun unconfirmed; marker retained: {error}"));
    }
    lift_marker(github, &run, marker)?;
    Ok(Row::new(
        run_id,
        if rerun { "rerun" } else { "lifted" },
        run.name,
    ))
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
            path: text("path")
                .filter(|path| path.starts_with(".github/workflows/"))?
                .to_owned(),
            event: text("event").filter(|event| !event.is_empty())?.to_owned(),
            status: text("status")?.to_owned(),
            conclusion: text("conclusion").unwrap_or_default().to_owned(),
            attempt: value
                .get("run_attempt")?
                .as_u64()
                .filter(|attempt| *attempt > 0)?,
        })
    };
    run().ok_or_else(|| "a workflow run with incomplete identity or status".to_owned())
}

/// The latest attempt's jobs, which must not be newer than `attempt`: a
/// cancel names only the run, so it would stop the newer attempt.
fn parse_jobs(value: &Value, attempt: u64) -> Result<Vec<Job>, String> {
    let mut jobs = Vec::new();
    for job in listed(value, "jobs")? {
        let text = |key: &str| job.get(key).and_then(Value::as_str).map(str::to_owned);
        let parsed = || {
            Some((
                job.get("run_attempt")?.as_u64()?,
                Job {
                    name: text("name")?,
                    status: text("status")?,
                },
            ))
        };
        let (found, job) = parsed().ok_or("a job without name, status or attempt")?;
        if found > attempt {
            return Err(format!("the run moved on to attempt {found}"));
        }
        jobs.push(job);
    }
    Ok(jobs)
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

    fn approval_paths(&self, number: u64) -> Result<Vec<String>, String> {
        let pull = self.get(&format!("pulls/{number}"))?;
        let base = pull
            .pointer("/base/sha")
            .and_then(Value::as_str)
            .filter(|sha| {
                matches!(sha.len(), 40 | 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            .ok_or("no base commit in the pull request")?;
        let policy = read_policy_repository_side(
            &|args| self.actions.run_gh(args).map_err(|error| error.to_string()),
            self.repo,
            base,
        )?;
        let mut paths = vec![".github/workflows/review-verdict.yml".to_owned()];
        for signal in trusted_signal::required(self.repo, &policy.trusted_signals) {
            if !signal.workflow.starts_with(".github/workflows/") {
                return Err("invalid trusted approval workflow in base policy".to_owned());
            }
            paths.push(signal.workflow);
        }
        Ok(paths)
    }

    fn jobs(&self, run: &Run) -> Result<Vec<Job>, String> {
        let value = self.get(&format!(
            "actions/runs/{}/jobs?filter=latest&per_page=100",
            run.id
        ))?;
        parse_jobs(&value, run.attempt)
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
            .run_gh(&[
                "api".to_owned(),
                "-X".to_owned(),
                "POST".to_owned(),
                format!("repos/{}/actions/runs/{run_id}/rerun", self.repo),
            ])
            .map(|_| ())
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
