//! Which entry probably broke a `HEADGREEN` merge queue.
//!
//! Under `HEADGREEN` GitHub removes a failed entry only after every entry
//! behind it has failed too. Each of those is built on the broken one, so
//! each runs its checks for nothing. [`super::merge_group_stall`] blames
//! nobody there: a failed group alone does not show that its entry can never
//! land, because a later green group that contains it lands it.
//!
//! This module names a possible culprit from two results instead of all of
//! them: an entry whose group failed a required context, when
//!
//! * the group directly behind it, which contains it, failed at the same step;
//! * that step succeeded on every entry ahead, or on the branch commit beneath
//!   the front entry. A green job that skipped the step shows nothing;
//! * no entry further back is green or got past the step, and each was read;
//! * neither log shows a known environment failure, service outage or step
//!   timeout, which can hit two groups in a row.
//!
//! **Report only.** Nothing here removes an entry, in any mode, and the name
//! is not proof. Before anything acts on it, three gaps must close: two
//! different failures of one step look alike, an outage with an unknown log
//! line looks like a defect, and a rerun that started after the reading is
//! missed.

use std::cell::RefCell;
use std::collections::BTreeMap;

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

/// The entry that may have broken the queue, and the entry behind it that
/// failed at the same step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Suspect {
    pub(super) pr: u64,
    pub(super) group_sha: String,
    pub(super) context: String,
    pub(super) step: String,
    pub(super) job: u64,
    pub(super) next_pr: u64,
    pub(super) next_job: u64,
}

impl Suspect {
    pub(super) fn describe(&self) -> String {
        format!(
            "possible culprit, not confirmed: `{}` failed at \"{}\" (job {}), #{} built on it failed there too (job {}), and the step passed ahead of it; reported only",
            self.context, self.step, self.job, self.next_pr, self.next_job
        )
    }
}

type RunGh<'a> = &'a dyn Fn(&[String]) -> Result<String, String>;

/// The possible culprit of each required context, and why the search ended
/// early, if it did. `queue` starts at the front and has no gap. Nothing is
/// read until two neighbours failed the same context, and nothing after
/// `out_of_time`. One answer is read once.
pub(super) fn find(
    run_gh: RunGh<'_>,
    out_of_time: &dyn Fn() -> bool,
    repo: &str,
    required: &[RequiredCheck],
    queue: &[Group<'_>],
) -> (Vec<Suspect>, Option<String>) {
    let answers = RefCell::new(BTreeMap::new());
    let error = RefCell::new(None);
    let read = |argv: &[String]| {
        if let Some(answer) = answers.borrow().get(argv) {
            return Clone::clone(answer);
        }
        let answer = if out_of_time() {
            Err("the pass is out of time".to_owned())
        } else {
            run_gh(argv)
        };
        if let Err(why) = &answer {
            error.borrow_mut().get_or_insert_with(|| why.clone());
        }
        answers.borrow_mut().insert(argv.to_vec(), answer.clone());
        answer
    };
    let search = Search {
        run_gh: &read,
        repo,
        required,
        queue,
    };
    let suspects = required
        .iter()
        .filter_map(|rule| search.suspect(rule))
        .collect();
    (suspects, error.into_inner())
}

/// A step of a job: its name, and which of the steps with that name it is.
type Step = (String, usize);

struct Search<'a> {
    run_gh: RunGh<'a>,
    repo: &'a str,
    required: &'a [RequiredCheck],
    queue: &'a [Group<'a>],
}

impl Search<'_> {
    fn suspect(&self, rule: &RequiredCheck) -> Option<Suspect> {
        let failed = |index: usize| failed_job(self.queue[index].results, rule);
        let pairs = (1..self.queue.len())
            .filter_map(|next| Some((next - 1, failed(next - 1)?, failed(next)?)))
            .collect::<Vec<_>>();
        if pairs.is_empty() {
            return None;
        }
        let base = self.stacked_on()?;
        // An entry whose neighbour failed elsewhere is no suspect, so the
        // search goes on behind it.
        for (index, job, next_job) in pairs {
            let Some(step) = failed_step(&self.steps(job)?) else {
                continue;
            };
            if failed_step(&self.steps(next_job)?).as_ref() != Some(&step) {
                continue;
            }
            let passed_ahead = if index == 0 {
                let results =
                    merge_group_stall::read_results(self.run_gh, self.repo, &base, self.required)
                        .ok()?;
                self.got_past(&results, rule, &step) == Some(true)
            } else {
                self.queue[..index]
                    .iter()
                    .all(|ahead| self.got_past(ahead.results, rule, &step) == Some(true))
            };
            // An unread job behind the pair could clear it.
            let green_behind = self.queue[index + 2..].iter().any(|behind| {
                merge_group_stall::passed_context(behind.results, rule)
                    || self.got_past(behind.results, rule, &step) != Some(false)
            });
            let own_failure = |job| {
                crate::environment_requeue::live_failure_outside_change(
                    self.run_gh,
                    self.repo,
                    &rule.context,
                    job,
                    "failure",
                ) == Ok(false)
            };
            if passed_ahead && !green_behind && own_failure(job) && own_failure(next_job) {
                return Some(Suspect {
                    pr: self.queue[index].pr,
                    group_sha: self.queue[index].sha.to_owned(),
                    context: rule.context.clone(),
                    step: step.0,
                    job,
                    next_pr: self.queue[index + 1].pr,
                    next_job,
                });
            }
        }
        None
    }

    /// The branch commit beneath the front entry, when every group is built
    /// on the one ahead of it. During a rebuild that does not hold.
    fn stacked_on(&self) -> Option<String> {
        let mut base = None;
        let mut ahead: Option<&str> = None;
        for group in self.queue {
            let commit = self.read(&format!("git/commits/{}", group.sha))?;
            let below = commit.pointer("/parents/0/sha")?.as_str()?;
            if ahead.is_some_and(|ahead| ahead != below) {
                return None;
            }
            base.get_or_insert_with(|| below.to_owned());
            ahead = Some(group.sha);
        }
        base
    }

    /// Whether the newest job of `rule`, finished or not, completed `step`.
    /// `None` when that job could not be read.
    fn got_past(
        &self,
        results: &[ContextResult],
        rule: &RequiredCheck,
        step: &Step,
    ) -> Option<bool> {
        let newest =
            merge_group_stall::newest_result(results, rule).filter(|result| !result.status);
        let Some(result) = newest else {
            return Some(false);
        };
        let steps = self.steps(result.id)?;
        Some(
            steps
                .iter()
                .any(|(seen, conclusion)| seen == step && conclusion == "success"),
        )
    }

    /// A job's steps in order, with an empty conclusion while one still runs.
    fn steps(&self, job: u64) -> Option<Vec<(Step, String)>> {
        let job = self.read(&format!("actions/jobs/{job}"))?;
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        job.get("steps")?
            .as_array()?
            .iter()
            .map(|step| {
                let name = step.get("name")?.as_str()?.to_owned();
                let nth = seen.entry(name.clone()).or_default();
                *nth += 1;
                let conclusion = step.get("conclusion").and_then(Value::as_str);
                Some(((name, *nth), conclusion.unwrap_or_default().to_owned()))
            })
            .collect()
    }

    fn read(&self, path: &str) -> Option<Value> {
        let path = format!("repos/{}/{path}", self.repo);
        let raw = (self.run_gh)(&["api".to_owned(), path]).ok()?;
        serde_json::from_str(&raw).ok()
    }
}

/// The Actions job behind a plain `failure` of `rule`. A timeout or a commit
/// status says nothing about a step.
fn failed_job(results: &[ContextResult], rule: &RequiredCheck) -> Option<u64> {
    merge_group_stall::failed_required(results, std::slice::from_ref(rule))
        .filter(|failed| !failed.status && failed.conclusion == "failure")
        .map(|failed| failed.run_id)
}

fn failed_step(steps: &[(Step, String)]) -> Option<Step> {
    steps
        .iter()
        .find(|(_, conclusion)| conclusion == "failure")
        .map(|(step, _)| step.clone())
}
