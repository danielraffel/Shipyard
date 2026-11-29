//! Jobs GitHub never gives a runner: the queue head's merge-group jobs and,
//! report only, the required-check jobs of approved pull request heads.
//!
//! Under an `ALLGREEN` merge queue every entry behind the head is built on
//! the head's group, so a head job that stays `queued` with no runner holds
//! the whole queue until the ruleset's check timeout. On 2026-11-28 Vellum
//! run 46104476461 (#825) had job `gpu-macos-arm64` 140854026289 queued with
//! runner id 0 for 69 minutes while job 140859201898 (run 46106139411, #791,
//! same labels, created 04:08:34) started on a runner at 04:11:24. It was
//! cancelled by hand. A head cancel is not free: #825 was ejected, the groups
//! behind it were rebuilt (discarding #769's finished 58-minute GPU job), and
//! #825 was re-enqueued 37 minutes later.
//!
//! A runner going to a job created in the same batch proves only that there
//! were fewer runners than jobs. At 07:38Z the same day the head job
//! 140908713155 (created 07:38:19) waited while its batch sibling 140908717862
//! (#816, created 07:38:21) started at 07:44:01; the head got a runner at
//! 08:10:19 and #825 merged at 09:03:46 unaided. A witness must therefore be
//! created at least [`WITNESS_MARGIN_SECS`] after the stalled job.
//!
//! **Detect** (report only; [`detect`]). Targets:
//!
//! * every merge-queue base: the queue head entry only, each unfinished
//!   `merge_group` run on its current group head;
//! * only when `pr_stall_recover` is not `off`: each open, non-draft pull
//!   request whose head the approval context (`review-verdict`) reports
//!   green, each `pull_request` run on its exact head still `queued` as a
//!   whole. Pull request stalls are never acted on: the seven Vellum PR jobs
//!   queued from 05:12Z on 2026-11-28 were a backlog on their label served
//!   out of order, and a cancel and re-run only resets a job's place.
//!
//! A target run is read only once it is older than the threshold, at most
//! [`MAX_TARGET_READS`] per pass. A job is stalled when it is `queued`, has
//! no runner (runner id absent or 0 and no runner name), names labels, has
//! waited at least `[auto_merge] mq_stall_minutes` (default 20) since it was
//! created and no other job of its run is `in_progress`. A pull request job
//! must also produce a required check. A stalled job counts only with a
//! witness: a job of the same repository created at least
//! [`WITNESS_MARGIN_SECS`] after it, whose labels include all of the stalled
//! job's, that started on a runner. The witness scan lists the stalled
//! workflow's runs created since the oldest stalled job (one read; completed
//! runs count) and joins the pass's run census; it reads the stalled runs'
//! own jobs first, then the same workflow, then other merge groups, then the
//! rest, skipping runs still `queued`, at most [`MAX_WITNESS_READS`] job
//! reads, and stops once every stall has a witness. Jobs are read once per
//! pass. Any failed or partial read decides nothing and is reported as
//! unread. The summary tokens are `mq_stall=#<pr>:run:<id>:job:<id>:<age>m`
//! and `pr_stall=...`.
//!
//! **Report** (`[auto_merge] mq_stall_recover` and `pr_stall_recover`, each
//! `off | shadow`, default off). `shadow` adds `would_cancel` for each stall
//! of its kind; nothing is ever cancelled. `apply` is read as `shadow` with a
//! `config_error`: a recovery that acts is a follow-up, built from at least
//! 48 hours of shadow data compared with what actually happened.
//!
//! **Evidence.** Every job listing is validated before it decides anything
//! ([`read_jobs`]): unique positive job ids, as many distinct jobs as
//! `total_count`, each `run_id` equal to the run read, every deciding field
//! of its type, status and conclusion from GitHub's closed sets, and sane
//! times (none more than [`CLOCK_SKEW_SECS`] in the future, `started_at`
//! never before `created_at`). A listing that fails any of these is unread.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use super::RepoObservation;
use crate::merge_steward::StewardRun;
use crate::merge_steward::mq_stall::{MqStallMode, MqStallPolicy};

/// The most target-run job reads one pass spends.
pub(super) const MAX_TARGET_READS: usize = 15;
/// The most job reads one pass spends looking for witnesses.
pub(super) const MAX_WITNESS_READS: usize = 10;
/// A witness must be created at least this long after the stalled job, so a
/// batch sibling taking the one free runner never counts.
pub(super) const WITNESS_MARGIN_SECS: i64 = 300;
/// How far in the future a job time may be before the listing is refused:
/// GitHub's clock and ours differ by seconds, never minutes.
pub(super) const CLOCK_SKEW_SECS: i64 = 120;

/// Which stall.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    /// The queue head's merge-group run.
    #[default]
    MergeQueue,
    /// An approved pull request head's required-check run.
    PullRequest,
}

impl Kind {
    fn mode(self, policy: &MqStallPolicy) -> MqStallMode {
        match self {
            Self::MergeQueue => policy.mode,
            Self::PullRequest => policy.pr_mode,
        }
    }
}

/// One workflow job, as much as the stall needs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Job {
    pub(super) id: u64,
    pub(super) run_id: u64,
    pub(super) name: String,
    pub(super) status: String,
    pub(super) created_at: Option<DateTime<Utc>>,
    pub(super) started_at: Option<DateTime<Utc>>,
    pub(super) runner_id: Option<u64>,
    pub(super) runner_name: Option<String>,
    pub(super) labels: Vec<String>,
    /// The check run this job reports as, from `check_run_url`; absent when
    /// the row has none.
    pub(super) check_run: Option<u64>,
}

impl Job {
    /// The check-run id this job reports as: `check_run_url`'s, or the job
    /// id, which GitHub gives a job's check run.
    pub(super) fn check_run_id(&self) -> u64 {
        self.check_run.unwrap_or(self.id)
    }

    /// GitHub gave the job a runner.
    pub(super) fn has_runner(&self) -> bool {
        self.runner_id.is_some_and(|id| id > 0)
            || self
                .runner_name
                .as_deref()
                .is_some_and(|name| !name.trim().is_empty())
    }

    /// Queued and waiting for a runner.
    pub(super) fn waiting(&self) -> bool {
        self.status.eq_ignore_ascii_case("queued") && !self.has_runner()
    }

    /// Whether this job's labels include every one of `wanted`'s.
    fn covers(&self, wanted: &[String]) -> bool {
        wanted.iter().all(|label| {
            self.labels
                .iter()
                .any(|have| have.eq_ignore_ascii_case(label))
        })
    }

    /// Whether this job proves runners for `stalled`'s labels were handed
    /// out after `stalled` was queued: created at least
    /// [`WITNESS_MARGIN_SECS`] later (not a batch sibling), with every one of
    /// its labels, and started on a runner.
    fn witnesses(&self, stalled: &Job) -> bool {
        let Some(created) = stalled.created_at else {
            return false;
        };
        let margin = created + chrono::Duration::seconds(WITNESS_MARGIN_SECS);
        self.id != stalled.id
            && !stalled.labels.is_empty()
            && self.has_runner()
            && self.created_at.is_some_and(|at| at >= margin)
            && self.started_at.is_some_and(|at| at > created)
            && self.covers(&stalled.labels)
    }
}

/// A field that is absent or `null`, or of its type; any other type makes the
/// whole row unreadable, never a default.
fn optional<'a, T>(
    row: &'a Value,
    key: &str,
    read: impl Fn(&'a Value) -> Option<T>,
) -> Result<Option<T>, String> {
    match row.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => read(value)
            .map(Some)
            .ok_or_else(|| format!("a workflow job's `{key}` has the wrong type")),
    }
}

/// Job statuses GitHub documents; anything else is unreadable.
pub(super) const JOB_STATUSES: [&str; 6] = [
    "queued",
    "in_progress",
    "completed",
    "waiting",
    "pending",
    "requested",
];
/// Job conclusions GitHub documents; anything else is unreadable.
pub(super) const JOB_CONCLUSIONS: [&str; 9] = [
    "success",
    "failure",
    "neutral",
    "cancelled",
    "skipped",
    "timed_out",
    "action_required",
    "stale",
    "startup_failure",
];

/// A timestamp that is absent or `null`, or RFC 3339; anything else is
/// unreadable, never "no time".
fn optional_time(row: &Value, key: &str) -> Result<Option<DateTime<Utc>>, String> {
    match row.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
            .map(|at| Some(at.with_timezone(&Utc)))
            .ok_or_else(|| format!("a workflow job's `{key}` is not an RFC 3339 time")),
    }
}

/// A value from a closed set, or unreadable.
fn closed<'a>(value: Option<&'a str>, allowed: &[&str], what: &str) -> Result<&'a str, String> {
    value
        .filter(|value| allowed.contains(value))
        .ok_or_else(|| format!("a workflow job's {what} {value:?} is not one GitHub documents"))
}

/// One job row. A malformed runner field, label, status, conclusion or time
/// is unreadable: it must never read as "no runner", narrow the labels, or
/// pass for a state the steward knows.
pub(super) fn parse_job(row: &Value) -> Result<Job, String> {
    let text = |key: &str| row.get(key).and_then(Value::as_str).map(str::to_owned);
    match row.get("conclusion") {
        None | Some(Value::Null) => {}
        Some(value) => {
            closed(value.as_str(), &JOB_CONCLUSIONS, "conclusion")?;
        }
    }
    let labels = match row.get("labels") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(labels)) => labels
            .iter()
            .map(|label| {
                label
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "a workflow job has a label that is not a string".to_owned())
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err("a workflow job's `labels` is not a list".to_owned()),
    };
    Ok(Job {
        id: row
            .get("id")
            .and_then(Value::as_u64)
            .filter(|id| *id > 0)
            .ok_or_else(|| "a workflow job had no id".to_owned())?,
        run_id: row
            .get("run_id")
            .and_then(Value::as_u64)
            .filter(|id| *id > 0)
            .ok_or_else(|| "a workflow job had no positive run_id".to_owned())?,
        name: text("name")
            .filter(|name| !name.is_empty())
            .ok_or_else(|| "a workflow job had no name".to_owned())?,
        status: closed(
            row.get("status").and_then(Value::as_str),
            &JOB_STATUSES,
            "status",
        )?
        .to_owned(),
        created_at: optional_time(row, "created_at")?,
        started_at: optional_time(row, "started_at")?,
        runner_id: optional(row, "runner_id", Value::as_u64)?,
        runner_name: optional(row, "runner_name", |value| {
            value.as_str().map(str::to_owned)
        })?,
        labels,
        check_run: optional(row, "check_run_url", Value::as_str)?
            .map(|url| {
                url.rsplit('/')
                    .next()
                    .and_then(|id| id.parse::<u64>().ok())
                    .filter(|id| *id > 0)
                    .ok_or_else(|| "a workflow job's `check_run_url` names no check run".to_owned())
            })
            .transpose()?,
    })
}

fn read_value(
    run_gh: &dyn Fn(&[String]) -> Result<String, String>,
    path: &str,
) -> Result<Value, String> {
    let raw = run_gh(&["api".to_owned(), path.to_owned()])?;
    serde_json::from_str(&raw).map_err(|error| format!("malformed JSON from `{path}`: {error}"))
}

/// The jobs of one run's latest attempt, one page, validated: every row
/// parses ([`parse_job`]), names this run, has a unique id, the distinct
/// count equals `total_count`, and its times are sane at `now`.
pub(super) fn read_jobs(
    run_gh: &dyn Fn(&[String]) -> Result<String, String>,
    repo: &str,
    run_id: u64,
    now: DateTime<Utc>,
) -> Result<Vec<Job>, String> {
    let value = read_value(
        run_gh,
        &format!("repos/{repo}/actions/runs/{run_id}/jobs?filter=latest&per_page=100"),
    )?;
    let rows = value
        .get("jobs")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("run {run_id} jobs answer had no jobs"))?;
    let jobs = rows.iter().map(parse_job).collect::<Result<Vec<_>, _>>()?;
    validate_listing(&value, &jobs, run_id, now)?;
    Ok(jobs)
}

/// The listing checks [`read_jobs`] applies after parsing.
pub(super) fn validate_listing(
    answer: &Value,
    jobs: &[Job],
    run_id: u64,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let total = answer
        .get("total_count")
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("run {run_id} jobs answer had no numeric total_count"))?;
    let mut ids = std::collections::BTreeSet::new();
    for job in jobs {
        if job.run_id != run_id {
            return Err(format!(
                "job {} names run {}, not run {run_id}",
                job.id, job.run_id
            ));
        }
        if !ids.insert(job.id) {
            return Err(format!("run {run_id} lists job {} twice", job.id));
        }
    }
    if ids.len() as u64 != total {
        return Err(format!(
            "run {run_id} lists {} distinct jobs, total_count says {total}",
            ids.len()
        ));
    }
    let latest = now + chrono::Duration::seconds(CLOCK_SKEW_SECS);
    for job in jobs {
        for (what, at) in [
            ("created_at", job.created_at),
            ("started_at", job.started_at),
        ] {
            if at.is_some_and(|at| at > latest) {
                return Err(format!("job {}'s {what} is in the future", job.id));
            }
        }
        if let (Some(created), Some(started)) = (job.created_at, job.started_at)
            && started < created
        {
            return Err(format!("job {} started before it was created", job.id));
        }
    }
    Ok(())
}

/// The most pages of a workflow's runs one listing reads.
pub(super) const MAX_RUN_PAGES: u64 = 5;

/// A workflow's runs created at or after `since`, every page, validated: a
/// numeric `total_count` the same on every page, every row parses, names
/// this workflow, has a status from the closed set and a unique id, and the
/// distinct count equals `total_count`. More than [`MAX_RUN_PAGES`] pages,
/// or anything else, is unread.
pub(super) fn read_workflow_runs(
    run_gh: &dyn Fn(&[String]) -> Result<String, String>,
    repo: &str,
    workflow_id: u64,
    since: DateTime<Utc>,
) -> Result<Vec<StewardRun>, String> {
    let created = since.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut runs: Vec<StewardRun> = Vec::new();
    let mut ids = std::collections::BTreeSet::new();
    let mut total: Option<u64> = None;
    for page in 1..=MAX_RUN_PAGES {
        let value = read_value(
            run_gh,
            &format!(
                "repos/{repo}/actions/workflows/{workflow_id}/runs?created=%3E%3D{created}&per_page=100&page={page}"
            ),
        )?;
        let count = value
            .get("total_count")
            .and_then(Value::as_u64)
            .ok_or_else(|| "workflow runs answer had no numeric total_count".to_owned())?;
        if total.is_some_and(|total| total != count) {
            return Err("workflow runs changed between pages; refusing the listing".to_owned());
        }
        total = Some(count);
        if count > MAX_RUN_PAGES * 100 {
            return Err(format!(
                "workflow {workflow_id} has {count} runs since {created}, over {MAX_RUN_PAGES} pages"
            ));
        }
        let rows = value
            .get("workflow_runs")
            .and_then(Value::as_array)
            .ok_or_else(|| "workflow runs answer had no workflow_runs".to_owned())?;
        for row in rows {
            let run = super::observation::parse_run(row)
                .ok_or_else(|| "workflow runs answer held a malformed run".to_owned())?;
            if run.workflow_id != workflow_id {
                return Err(format!(
                    "run {} is of workflow {}, not {workflow_id}",
                    run.id, run.workflow_id
                ));
            }
            closed(Some(run.status.as_str()), &JOB_STATUSES, "run status")?;
            if !ids.insert(run.id) {
                return Err(format!("workflow runs list run {} twice", run.id));
            }
            runs.push(run);
        }
        if rows.is_empty() || ids.len() as u64 >= count {
            break;
        }
    }
    let total = total.unwrap_or(0);
    if ids.len() as u64 != total {
        return Err(format!(
            "workflow runs listed {} distinct runs, total_count says {total}",
            ids.len()
        ));
    }
    Ok(runs)
}

/// The job that waits, and the job that proves runners were being handed out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Stall {
    pub(super) kind: Kind,
    pub(super) pr: u64,
    /// The queue position read this pass (merge queue only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) position: Option<u64>,
    /// The group head (merge queue) or the pull request head.
    pub(super) head_sha: String,
    pub(super) run_id: u64,
    pub(super) job_id: u64,
    pub(super) job_name: String,
    pub(super) labels: Vec<String>,
    pub(super) created_at: DateTime<Utc>,
    pub(super) age_minutes: i64,
    pub(super) witness_run_id: u64,
    pub(super) witness_job_id: u64,
    pub(super) witness_runner: Option<String>,
    pub(super) witness_started_at: DateTime<Utc>,
}

impl Stall {
    /// `#<pr>:run:<id>:job:<id>:<age>m`.
    pub(super) fn token(&self) -> String {
        format!(
            "#{}:run:{}:job:{}:{}m",
            self.pr, self.run_id, self.job_id, self.age_minutes
        )
    }
}

/// This pass's reading.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct Detection {
    /// The queue head's stall first, then pull requests, oldest job first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) stalls: Vec<Stall>,
    /// A read failed or was partial: nothing was decided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) unread: Option<String>,
    /// Why a waiting job did not count, when one did not.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) notes: Vec<String>,
    /// Job and run-list reads spent.
    pub(super) reads: usize,
}

fn run_created(run: &StewardRun) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&run.created_at)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

/// The queue head: the entry with the lowest position.
fn queue_head(observation: &RepoObservation) -> Option<(u64, u64)> {
    observation
        .prs
        .iter()
        .filter_map(|pr| pr.fact.queue_position.map(|at| (at, pr.fact.number)))
        .min()
        .map(|(position, pr)| (pr, position))
}

/// One run to read: whose it is, and what a stall in it would be.
struct Target<'a> {
    kind: Kind,
    pr: u64,
    position: Option<u64>,
    head_sha: String,
    run: &'a StewardRun,
    /// Pull request only: the check-run ids of the head's required checks.
    /// A job is required when its check run is one of these, or its name is
    /// a required context; never because a required check names its run.
    required_check_ids: Vec<u64>,
}

fn targets<'a>(
    observation: &'a RepoObservation,
    approval_context: Option<&str>,
    threshold: chrono::Duration,
    now: DateTime<Utc>,
) -> Vec<Target<'a>> {
    let old = |run: &StewardRun| run_created(run).is_some_and(|at| now - at >= threshold);
    let mut out = Vec::new();
    if let Some((pr, position)) = queue_head(observation)
        && let Some(group) = observation.merge_group_heads.get(&pr)
    {
        let mut runs = observation
            .runs
            .iter()
            .filter(|run| {
                run.event == "merge_group"
                    && !run.status.eq_ignore_ascii_case("completed")
                    && run.head_sha.eq_ignore_ascii_case(group)
                    && super::merge_group_pr_number(run) == Some(pr)
                    && old(run)
            })
            .collect::<Vec<_>>();
        runs.sort_by_key(|run| run.id);
        out.extend(runs.into_iter().map(|run| Target {
            kind: Kind::MergeQueue,
            pr,
            position: Some(position),
            head_sha: group.clone(),
            run,
            required_check_ids: Vec::new(),
        }));
    }
    // Pull request targets cost reads; only a base that asks for them pays.
    let Some(approval_context) = approval_context else {
        return out;
    };
    let required = observation
        .required_checks
        .iter()
        .map(|rule| rule.context.as_str())
        .collect::<Vec<_>>();
    let mut prs = observation
        .prs
        .iter()
        .filter(|pr| pr.fact.queue_position.is_none() && !pr.fact.draft)
        .filter(|pr| {
            pr.fact.checks.iter().any(|check| {
                check.name.eq_ignore_ascii_case(approval_context.trim())
                    && check
                        .conclusion
                        .as_deref()
                        .is_some_and(|conclusion| conclusion.eq_ignore_ascii_case("success"))
            })
        })
        .collect::<Vec<_>>();
    prs.sort_by_key(|pr| pr.fact.number);
    for pr in prs {
        let required_check_ids = pr
            .fact
            .checks
            .iter()
            .filter(|check| required.contains(&check.name.as_str()))
            .filter_map(|check| check.check_id)
            .collect::<Vec<_>>();
        let mut runs = observation
            .runs
            .iter()
            .filter(|run| {
                run.event == "pull_request"
                    && run.status.eq_ignore_ascii_case("queued")
                    && run.head_sha.eq_ignore_ascii_case(&pr.fact.head_sha)
                    && run
                        .pull_request_number
                        .is_none_or(|number| number == pr.fact.number)
                    && old(run)
            })
            .collect::<Vec<_>>();
        runs.sort_by_key(|run| run.id);
        out.extend(runs.into_iter().map(|run| Target {
            kind: Kind::PullRequest,
            pr: pr.fact.number,
            position: None,
            head_sha: pr.fact.head_sha.clone(),
            run,
            required_check_ids: required_check_ids.clone(),
        }));
    }
    out
}

struct Reader<'a> {
    run_gh: &'a dyn Fn(&[String]) -> Result<String, String>,
    repo: &'a str,
    now: DateTime<Utc>,
    cache: BTreeMap<u64, Vec<Job>>,
    reads: usize,
}

impl Reader<'_> {
    fn jobs(&mut self, run_id: u64) -> Result<Vec<Job>, String> {
        if let Some(jobs) = self.cache.get(&run_id) {
            return Ok(jobs.clone());
        }
        self.reads += 1;
        let jobs = read_jobs(self.run_gh, self.repo, run_id, self.now)?;
        self.cache.insert(run_id, jobs.clone());
        Ok(jobs)
    }
}

/// Read the targets' jobs and, when one waits, look for witnesses. Reads
/// nothing unless a target run is older than the threshold. `approval_context`
/// is `None` when pull request targets are off.
#[allow(clippy::too_many_lines)] // Targets, candidates and the witness scan read in one order.
pub(super) fn detect(
    run_gh: &dyn Fn(&[String]) -> Result<String, String>,
    observation: &RepoObservation,
    approval_context: Option<&str>,
    minutes: u32,
    now: DateTime<Utc>,
) -> Detection {
    let mut detection = Detection::default();
    if !observation.merge_queue {
        return detection;
    }
    let threshold = chrono::Duration::minutes(i64::from(minutes));
    let targets = targets(observation, approval_context, threshold, now);
    if targets.is_empty() {
        return detection;
    }
    let mut reader = Reader {
        run_gh,
        repo: &observation.repo,
        now,
        cache: BTreeMap::new(),
        reads: 0,
    };
    let mut waiting: Vec<(&Target<'_>, Job)> = Vec::new();
    for (index, target) in targets.iter().enumerate() {
        if index >= MAX_TARGET_READS {
            detection.notes.push(format!(
                "{} target runs; read the first {MAX_TARGET_READS}",
                targets.len()
            ));
            break;
        }
        let jobs = match reader.jobs(target.run.id) {
            Ok(jobs) => jobs,
            Err(error) => {
                detection.unread = Some(format!("run {} jobs: {error}", target.run.id));
                detection.reads = reader.reads;
                return detection;
            }
        };
        let sibling_running = jobs
            .iter()
            .any(|job| job.status.eq_ignore_ascii_case("in_progress"));
        for job in jobs.iter().filter(|job| job.waiting()) {
            let Some(created) = job.created_at else {
                continue;
            };
            if now - created < threshold || job.labels.is_empty() {
                continue;
            }
            if sibling_running {
                detection.notes.push(format!(
                    "job {} waits, but another job of run {} is in progress",
                    job.id, target.run.id
                ));
                continue;
            }
            if target.kind == Kind::PullRequest
                && !target.required_check_ids.contains(&job.check_run_id())
                && !observation
                    .required_checks
                    .iter()
                    .any(|rule| rule.context.eq_ignore_ascii_case(&job.name))
            {
                detection.notes.push(format!(
                    "job {} waits, but produces no required check of #{}",
                    job.id, target.pr
                ));
                continue;
            }
            waiting.push((target, job.clone()));
        }
    }
    if waiting.is_empty() {
        detection.reads = reader.reads;
        return detection;
    }
    // Oldest stalled job decides how far back witnesses can come from.
    let Some(oldest) = waiting.iter().filter_map(|(_, job)| job.created_at).min() else {
        detection.reads = reader.reads;
        return detection;
    };
    let mut runs: Vec<StewardRun> = observation.runs.clone();
    let mut workflows = waiting
        .iter()
        .map(|(target, _)| target.run.workflow_id)
        .collect::<Vec<_>>();
    workflows.sort_unstable();
    workflows.dedup();
    for workflow in &workflows {
        reader.reads += 1;
        match read_workflow_runs(run_gh, &observation.repo, *workflow, oldest) {
            Ok(listed) => {
                for run in listed {
                    if !runs.iter().any(|known| known.id == run.id) {
                        runs.push(run);
                    }
                }
            }
            Err(error) => {
                detection.unread = Some(format!("workflow {workflow} runs: {error}"));
                detection.reads = reader.reads;
                return detection;
            }
        }
    }
    let stalled_runs = waiting
        .iter()
        .map(|(target, _)| target.run.id)
        .collect::<Vec<_>>();
    let oldest_run = waiting
        .iter()
        .filter_map(|(target, _)| run_created(target.run))
        .min();
    let mut candidates = runs
        .iter()
        .filter(|run| {
            stalled_runs.contains(&run.id)
                || (!run.status.eq_ignore_ascii_case("queued") && run_created(run) >= oldest_run)
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|run| {
        let rank = if stalled_runs.contains(&run.id) {
            0
        } else if workflows.contains(&run.workflow_id) {
            1
        } else if run.event == "merge_group" {
            2
        } else {
            3
        };
        (rank, run.created_at.clone(), run.id)
    });
    let mut found: BTreeMap<u64, (u64, Job)> = BTreeMap::new();
    let mut spent = 0usize;
    for run in candidates {
        if found.len() == waiting.len() {
            break;
        }
        if !reader.cache.contains_key(&run.id) {
            if spent >= MAX_WITNESS_READS {
                detection.notes.push(format!(
                    "no witness for every waiting job in the first {MAX_WITNESS_READS} runs read"
                ));
                break;
            }
            spent += 1;
        }
        let jobs = match reader.jobs(run.id) {
            Ok(jobs) => jobs,
            Err(error) => {
                detection.unread = Some(format!("witness run {} jobs: {error}", run.id));
                detection.reads = reader.reads;
                return detection;
            }
        };
        for (_, stalled) in &waiting {
            if found.contains_key(&stalled.id) {
                continue;
            }
            if let Some(witness) = jobs.iter().find(|job| job.witnesses(stalled)) {
                found.insert(stalled.id, (run.id, witness.clone()));
            }
        }
    }
    detection.reads = reader.reads;
    let mut stalls = Vec::new();
    for (target, stalled) in &waiting {
        let Some(created) = stalled.created_at else {
            continue;
        };
        let Some((witness_run, witness)) = found.get(&stalled.id) else {
            detection.notes.push(format!(
                "job {} waits, but no newer job with its labels has started on a runner",
                stalled.id
            ));
            continue;
        };
        stalls.push(Stall {
            kind: target.kind,
            pr: target.pr,
            position: target.position,
            head_sha: target.head_sha.clone(),
            run_id: target.run.id,
            job_id: stalled.id,
            job_name: stalled.name.clone(),
            labels: stalled.labels.clone(),
            created_at: created,
            age_minutes: (now - created).num_minutes(),
            witness_run_id: *witness_run,
            witness_job_id: witness.id,
            witness_runner: witness.runner_name.clone(),
            witness_started_at: witness.started_at.unwrap_or(created),
        });
    }
    // One stall per run: its oldest job.
    stalls.sort_by_key(|stall| {
        (
            stall.kind != Kind::MergeQueue,
            stall.created_at,
            stall.job_id,
        )
    });
    let mut seen = Vec::new();
    stalls.retain(|stall| {
        let fresh = !seen.contains(&stall.run_id);
        seen.push(stall.run_id);
        fresh
    });
    detection.stalls = stalls;
    detection
}

/// What the report says for one stall.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Action {
    pub(super) kind: Kind,
    pub(super) pr: u64,
    pub(super) run_id: u64,
    /// `would_cancel`; nothing is ever cancelled.
    pub(super) outcome: String,
}

/// The summary tokens the tick prints.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct Summary {
    /// Queue head stalls: `#<pr>:run:<id>:job:<id>:<age>m`.
    pub(super) mq_stall: Vec<String>,
    /// Pull request stalls, the same shape.
    pub(super) pr_stall: Vec<String>,
    /// `would_cancel:#<pr>:run:<id>` per stall whose kind is in shadow.
    pub(super) act: Vec<String>,
    /// `unread` when detection could not read.
    pub(super) errors: Vec<String>,
}

/// The repository report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct RepoStatus {
    pub(super) mode: MqStallMode,
    pub(super) pr_mode: MqStallMode,
    pub(super) threshold_minutes: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) config_error: Option<String>,
    pub(super) detection: Detection,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) actions: Vec<Action>,
    pub(super) summary: Summary,
}

/// Build the report: the stalls, `would_cancel` for each one whose kind is in
/// shadow, and the summary tokens. Reports only; nothing acts on it.
pub(super) fn status(policy: &MqStallPolicy, detection: Detection) -> RepoStatus {
    let mut summary = Summary::default();
    let mut actions = Vec::new();
    for stall in &detection.stalls {
        match stall.kind {
            Kind::MergeQueue => summary.mq_stall.push(stall.token()),
            Kind::PullRequest => summary.pr_stall.push(stall.token()),
        }
        if detection.unread.is_none() && stall.kind.mode(policy) == MqStallMode::Shadow {
            summary
                .act
                .push(format!("would_cancel:#{}:run:{}", stall.pr, stall.run_id));
            actions.push(Action {
                kind: stall.kind,
                pr: stall.pr,
                run_id: stall.run_id,
                outcome: "would_cancel".to_owned(),
            });
        }
    }
    if detection.unread.is_some() {
        summary.errors.push("unread".to_owned());
    }
    RepoStatus {
        mode: policy.mode,
        pr_mode: policy.pr_mode,
        threshold_minutes: policy.minutes,
        config_error: policy.error.clone(),
        detection,
        actions,
        summary,
    }
}

impl RepoStatus {
    /// The repository errors this step adds to the pass: a detection that
    /// could not read.
    pub(super) fn errors(&self) -> Vec<String> {
        self.detection
            .unread
            .iter()
            .map(|unread| format!("mq_stall: detection unread, nothing decided: {unread}"))
            .collect()
    }
}
