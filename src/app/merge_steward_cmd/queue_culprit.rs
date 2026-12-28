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
//! * no entry further back is green or got past the step;
//! * neither log shows a known environment failure, service outage or step
//!   timeout, which can hit two groups in a row.
//!
//! It needs every group of the queue, each built on the one ahead of it and the
//! front one on the branch as observed. An answer that was not read, or not
//! understood, names nobody and is reported.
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
use super::{ObservedPr, RepoObservation};
use crate::merge_steward::RequiredCheck;

/// The groups of a queue from the front.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Queue {
    groups: Vec<Group>,
    /// Whether every group of the queue is among them. An entry that GitHub has
    /// not built a group for yet, at the end of a long queue, shows nothing.
    complete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Group {
    pr: u64,
    sha: String,
    results: Vec<ContextResult>,
}

impl Queue {
    /// `queued` is sorted by position. The readings move out of `results`.
    pub(super) fn new(
        observation: &RepoObservation,
        queued: &[(u64, &ObservedPr)],
        results: &mut BTreeMap<u64, Vec<ContextResult>>,
    ) -> Self {
        let heads = &observation.merge_group_heads;
        let groups = queued
            .iter()
            .zip(1..)
            .map_while(|((position, pr), slot)| {
                let pr = (*position == slot).then_some(pr.fact.number)?;
                Some(Group {
                    pr,
                    sha: heads.get(&pr)?.clone(),
                    results: results.remove(&pr)?,
                })
            })
            .collect::<Vec<_>>();
        let complete = groups.len() == heads.len();
        Self { groups, complete }
    }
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

/// At most one suspect per required context, and why a search ended early.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct Report {
    pub(super) suspects: Vec<Suspect>,
    pub(super) errors: Vec<String>,
}

impl Report {
    pub(super) fn lines(&self) -> Vec<String> {
        let suspects = self.suspects.iter().map(|suspect| {
            format!(
                "merge-group-suspect #{} group {:.12}: possible culprit, not confirmed: `{}` failed at \"{}\" (job {}), #{} built on it failed there too (job {}), and the step passed ahead of it; reported only",
                suspect.pr, suspect.group_sha, suspect.context, suspect.step, suspect.job, suspect.next_pr, suspect.next_job
            )
        });
        let errors = self.errors.iter();
        let errors = errors.map(|error| format!("merge-group-suspect: nobody named for {error}"));
        suspects.chain(errors).collect()
    }
}

type RunGh<'a> = &'a dyn Fn(&[String]) -> Result<String, String>;

/// The possible culprit of each required context. Nothing is read until two
/// neighbours failed the same context, and nothing after `out_of_time`. One
/// answer is read once.
pub(super) fn find(
    run_gh: RunGh<'_>,
    out_of_time: &dyn Fn() -> bool,
    observation: &RepoObservation,
    queue: &Queue,
) -> Report {
    let answers = RefCell::new(BTreeMap::new());
    let read = |argv: &[String]| {
        if let Some(answer) = answers.borrow().get(argv) {
            return Clone::clone(answer);
        }
        let answer = if out_of_time() {
            Err("the pass is out of time".to_owned())
        } else {
            run_gh(argv)
        };
        answers.borrow_mut().insert(argv.to_vec(), answer.clone());
        answer
    };
    let search = Search {
        run_gh: &read,
        observation,
        queue: &queue.groups,
        complete: queue.complete,
    };
    let mut report = Report::default();
    for rule in &observation.required_checks {
        match search.suspect(rule) {
            Ok(suspect) => report.suspects.extend(suspect),
            Err(error) => report.errors.push(format!("`{}`: {error}", rule.context)),
        }
    }
    report
}

/// A step of a job: its name, and which of the steps with that name it is.
type Step = (String, usize);

struct Search<'a> {
    run_gh: RunGh<'a>,
    observation: &'a RepoObservation,
    queue: &'a [Group],
    complete: bool,
}

impl Search<'_> {
    fn suspect(&self, rule: &RequiredCheck) -> Result<Option<Suspect>, String> {
        let failed = |index: usize| failed_job(&self.queue[index].results, rule);
        let pairs = (1..self.queue.len())
            .filter_map(|next| Some((next - 1, failed(next - 1)?, failed(next)?)))
            .collect::<Vec<_>>();
        if pairs.is_empty() {
            return Ok(None);
        }
        if !self.complete {
            return Err("the queue was not read in full".to_owned());
        }
        let base = self.observation.base_sha.as_deref();
        let base = base.ok_or("the branch commit was not read")?;
        if !self.stacked_on(base)? {
            return Ok(None);
        }
        // An entry whose neighbour failed elsewhere is no suspect, so the
        // search goes on behind it.
        'pairs: for (index, job, next_job) in pairs {
            let Some(step) = failed_step(&self.steps(job)?) else {
                continue;
            };
            if failed_step(&self.steps(next_job)?).as_ref() != Some(&step) {
                continue;
            }
            if index == 0 {
                let repo = &self.observation.repo;
                let required = &self.observation.required_checks;
                let below = merge_group_stall::read_results(self.run_gh, repo, base, required)?;
                if !self.got_past(&below, rule, &step)? {
                    continue;
                }
            }
            for ahead in &self.queue[..index] {
                if !self.got_past(&ahead.results, rule, &step)? {
                    continue 'pairs;
                }
            }
            for behind in &self.queue[index + 2..] {
                if satisfied(&behind.results, rule)
                    || self.got_past(&behind.results, rule, &step)?
                {
                    continue 'pairs;
                }
            }
            for job in [job, next_job] {
                if self.outside_change(rule, job)? {
                    continue 'pairs;
                }
            }
            return Ok(Some(Suspect {
                pr: self.queue[index].pr,
                group_sha: self.queue[index].sha.clone(),
                context: rule.context.clone(),
                step: step.0,
                job,
                next_pr: self.queue[index + 1].pr,
                next_job,
            }));
        }
        Ok(None)
    }

    fn outside_change(&self, rule: &RequiredCheck, job: u64) -> Result<bool, String> {
        let (repo, check) = (&self.observation.repo, &rule.context);
        crate::environment_requeue::live_failure_outside_change(
            self.run_gh,
            repo,
            check,
            job,
            "failure",
        )
    }

    /// Whether every group is built on the one ahead of it and the front one
    /// on `base`. During a rebuild that does not hold.
    fn stacked_on(&self, base: &str) -> Result<bool, String> {
        let mut below = base;
        for group in self.queue {
            let commit = self.read(&format!("git/commits/{}", group.sha))?;
            let parent = commit.pointer("/parents/0/sha").and_then(Value::as_str);
            if parent.ok_or("malformed commit")? != below {
                return Ok(false);
            }
            below = &group.sha;
        }
        Ok(true)
    }

    /// Whether the newest job of `rule`, finished or not, completed `step`.
    fn got_past(
        &self,
        results: &[ContextResult],
        rule: &RequiredCheck,
        step: &Step,
    ) -> Result<bool, String> {
        let newest = merge_group_stall::newest_result(results, rule);
        let Some(result) = newest.filter(|result| !result.status) else {
            return Ok(false);
        };
        let steps = self.steps(result.id)?;
        let passed = |(seen, ended): &(Step, String)| seen == step && ended == "success";
        Ok(steps.iter().any(passed))
    }

    /// A job's steps in order, with an empty conclusion while one still runs.
    fn steps(&self, job: u64) -> Result<Vec<(Step, String)>, String> {
        let answer = self.read(&format!("actions/jobs/{job}"))?;
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        let mut parse = |step: &Value| {
            let name = step.get("name")?.as_str()?.to_owned();
            let nth = seen.entry(name.clone()).or_default();
            *nth += 1;
            let conclusion = match step.get("conclusion") {
                None | Some(Value::Null) => "",
                Some(conclusion) => conclusion.as_str()?,
            };
            Some(((name, *nth), conclusion.to_owned()))
        };
        answer
            .get("steps")
            .and_then(Value::as_array)
            .and_then(|steps| steps.iter().map(&mut parse).collect())
            .ok_or_else(|| format!("malformed steps of job {job}"))
    }

    fn read(&self, path: &str) -> Result<Value, String> {
        let argv = [
            "api".to_owned(),
            format!("repos/{}/{path}", self.observation.repo),
        ];
        serde_json::from_str(&(self.run_gh)(&argv)?).map_err(|error| format!("{path}: {error}"))
    }
}

/// Whether the newest result lets the group land: a skipped or neutral job
/// satisfies a required context too.
fn satisfied(results: &[ContextResult], rule: &RequiredCheck) -> bool {
    merge_group_stall::newest_result(results, rule).is_some_and(|result| {
        let ended = result.conclusion.as_deref().filter(|_| result.completed);
        ended.is_some_and(|ended| {
            ["success", "skipped", "neutral"]
                .iter()
                .any(|passing| ended.eq_ignore_ascii_case(passing))
        })
    })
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
