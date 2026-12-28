//! Which entry broke a `HEADGREEN` merge queue.
//!
//! Under `HEADGREEN` GitHub removes a failed entry only after every entry
//! behind it has failed too. Each of those is built on the broken one, so
//! each runs its checks for nothing. [`super::merge_group_stall`] names no
//! culprit there: a failed group alone does not show that its entry can
//! never land, because a later green group that contains it lands it.
//!
//! This module names the culprit from two results instead of all of them. An
//! entry is the culprit when a job of a required context failed on its group,
//! the group directly behind it, which contains it, failed at the same step,
//! and every entry ahead got past that step. For the front entry the branch
//! commit beneath it must have passed the context. Neither failure may read as
//! an environment failure, a service outage or a step timeout, which can hit
//! two groups in a row.
//!
//! **Report only.** Nothing here removes an entry, in any mode. Whatever
//! could not be read, and a queue whose groups are not built on each other
//! (a rebuild in progress), names nobody.

use serde::Serialize;
use serde_json::Value;

use super::merge_group_stall::{self, ContextResult};
use crate::merge_steward::RequiredCheck;

/// One queue entry from the front, with its group's results.
pub(super) struct Group<'a> {
    pub(super) pr: u64,
    pub(super) sha: &'a str,
    pub(super) results: &'a [ContextResult],
}

/// The entry that broke the queue, and the entry behind it that confirms it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Culprit {
    pub(super) pr: u64,
    pub(super) group_sha: String,
    pub(super) context: String,
    pub(super) step: String,
    pub(super) job: u64,
    pub(super) confirmed_by: u64,
    pub(super) confirming_job: u64,
}

impl Culprit {
    pub(super) fn describe(&self) -> String {
        format!(
            "`{}` failed at \"{}\" (job {}); #{}, built on it, failed there too (job {}), and every entry ahead got past that step; reported only",
            self.context, self.step, self.job, self.confirmed_by, self.confirming_job
        )
    }
}

type RunGh<'a> = &'a dyn Fn(&[String]) -> Result<String, String>;

/// The culprit of each required context, at most one per context. `queue`
/// starts at the front and has no gap. Reads nothing until two neighbours
/// failed the same context.
pub(super) fn find(
    run_gh: RunGh<'_>,
    repo: &str,
    required: &[RequiredCheck],
    queue: &[Group<'_>],
) -> Vec<Culprit> {
    required
        .iter()
        .filter_map(|rule| find_for(run_gh, repo, required, queue, rule))
        .collect()
}

fn find_for(
    run_gh: RunGh<'_>,
    repo: &str,
    required: &[RequiredCheck],
    queue: &[Group<'_>],
    rule: &RequiredCheck,
) -> Option<Culprit> {
    let failed = |group: &Group<'_>| failed_job(group.results, rule);
    let first = queue
        .windows(2)
        .position(|pair| failed(&pair[0]).is_some() && failed(&pair[1]).is_some())?;
    let chain = Chain::read(run_gh, repo, queue)?;
    // A failed entry with a neighbour that failed elsewhere is no culprit, so
    // the search goes on behind it.
    for index in first..queue.len() - 1 {
        let (own, behind) = (&queue[index], &queue[index + 1]);
        let (Some(job), Some(confirming_job)) = (failed(own), failed(behind)) else {
            continue;
        };
        let Some(step) = failed_step(&steps(run_gh, repo, job)?) else {
            continue;
        };
        if failed_step(&steps(run_gh, repo, confirming_job)?).as_ref() != Some(&step) {
            continue;
        }
        let clear = if index == 0 {
            let base = merge_group_stall::read_results(run_gh, repo, &chain.base, required).ok()?;
            merge_group_stall::passed_context(&base, rule)
        } else {
            queue[..index]
                .iter()
                .all(|ahead| got_past(run_gh, repo, ahead.results, rule, &step))
        };
        let real = |job| {
            crate::environment_requeue::live_failure_outside_change(
                run_gh,
                repo,
                &rule.context,
                job,
                "failure",
            ) == Ok(false)
        };
        if clear && real(job) && real(confirming_job) {
            return Some(Culprit {
                pr: own.pr,
                group_sha: own.sha.to_owned(),
                context: rule.context.clone(),
                step,
                job,
                confirmed_by: behind.pr,
                confirming_job,
            });
        }
    }
    None
}

/// A queue whose every group is built on the one ahead of it.
struct Chain {
    /// The branch commit beneath the front entry.
    base: String,
}

impl Chain {
    fn read(run_gh: RunGh<'_>, repo: &str, queue: &[Group<'_>]) -> Option<Self> {
        let mut front = None;
        for (index, group) in queue.iter().enumerate() {
            let commit = read(run_gh, &format!("repos/{repo}/git/commits/{}", group.sha))?;
            let below = commit.pointer("/parents/0/sha")?.as_str()?.to_owned();
            match index.checked_sub(1) {
                None => front = Some(below),
                Some(ahead) if queue[ahead].sha == below => {}
                Some(_) => return None,
            }
        }
        front.map(|base| Self { base })
    }
}

/// The Actions job behind a plain `failure` of `rule`. A timeout or a commit
/// status says nothing about a step.
fn failed_job(results: &[ContextResult], rule: &RequiredCheck) -> Option<u64> {
    merge_group_stall::failed_required(results, std::slice::from_ref(rule))
        .filter(|failed| !failed.status && failed.conclusion == "failure")
        .map(|failed| failed.run_id)
}

/// Whether an entry shows that `step` does not fail on it: its context passed,
/// or its job, finished or not, completed that step.
fn got_past(
    run_gh: RunGh<'_>,
    repo: &str,
    results: &[ContextResult],
    rule: &RequiredCheck,
    step: &str,
) -> bool {
    if merge_group_stall::passed_context(results, rule) {
        return true;
    }
    let Some(job) = merge_group_stall::newest_result(results, rule).filter(|job| !job.status)
    else {
        return false;
    };
    // One job can hold two steps of one name.
    steps(run_gh, repo, job.id).is_some_and(|steps| {
        let ended = |want: &str| {
            steps
                .iter()
                .any(|(name, conclusion)| name == step && conclusion == want)
        };
        ended("success") && !ended("failure")
    })
}

fn failed_step(steps: &[(String, String)]) -> Option<String> {
    steps
        .iter()
        .find(|(_, conclusion)| conclusion == "failure")
        .map(|(name, _)| name.clone())
}

/// A job's steps in order: name and conclusion, empty while one still runs.
fn steps(run_gh: RunGh<'_>, repo: &str, job: u64) -> Option<Vec<(String, String)>> {
    let job = read(run_gh, &format!("repos/{repo}/actions/jobs/{job}"))?;
    job.get("steps")?
        .as_array()?
        .iter()
        .map(|step| {
            let conclusion = step.get("conclusion").and_then(Value::as_str);
            Some((
                step.get("name")?.as_str()?.to_owned(),
                conclusion.unwrap_or_default().to_owned(),
            ))
        })
        .collect()
}

fn read(run_gh: RunGh<'_>, path: &str) -> Option<Value> {
    let raw = run_gh(&["api".to_owned(), path.to_owned()]).ok()?;
    serde_json::from_str(&raw).ok()
}
