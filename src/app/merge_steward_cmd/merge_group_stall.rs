//! Merge groups that can never finish.
//!
//! A merge group waits until every required context reports on its head.
//! When the workflow that should post one fails before posting it, nothing
//! will ever post it: the entry sits `AWAITING_CHECKS` until the ruleset's
//! `check_response_timeout` (six hours on Generous-Corp/vellum) and blocks
//! every entry behind it. On 2026-11-13 Vellum #406's group `df1ddd39` had
//! its "Framework trusted verify" workflow fail at 13:50Z in the
//! `framework-trusted-judge` job, the required `framework-trusted-verify`
//! status was never posted, and #411 and #398 waited 3 h 15 min until the
//! entry was dequeued by hand.
//!
//! **Detection** (always on, report only). For each queue entry with a merge
//! group head ([`RepoObservation::merge_group_heads`]) and no active run of
//! any event on that head in the pass's run census, the group is read: its
//! `merge_group` workflow runs, its check runs and its commit statuses
//! ([`read_group`], three reads when each listing fits one page), through
//! [`crate::check_selector`]. Only the group's own `merge_group` runs can be a
//! failed producer, so a merged group's later `push` run never dooms it. A
//! required context is present when a check run of any event, or a status, of
//! that name exists from the app its rule names ([`present`]), as GitHub's own
//! rule reads it: here "absent" can dequeue, so doubt never reads as absent.
//! A check run named for a required context that cannot be placed makes the
//! group unread; a check run of any event still going makes it `Running`.
//! When no `merge_group` run ever started on the head and a context is
//! absent, the entry is **never started** once [`STALL_MINUTES`] have passed
//! since it was enqueued: reported with its own token, never doomed or dequeued.
//! When every run has completed and a required context is still absent
//! ([`judge`]):
//!
//! * the entry is **doomed** at once when a completed run that produces the
//!   context failed. A run produces a context when its workflow name or file
//!   name, normalized, is the context, or when `[base_health.control_workflows]`
//!   names its file for the context. A failed run is not the producer's
//!   answer when a newer run of the same workflow file concluded `success`;
//! * otherwise it is **stalled** once [`STALL_MINUTES`] have passed since the
//!   last run completed.
//!
//! A doomed or stalled row's `blocked_on` becomes
//! `merge_group_stalled:<context>` (counted in the pass summary) and the
//! repository report gets a `merge-group-stalled ...` line. A never-started
//! row gets its own token, `merge_group_never_started:<context>`, and a
//! `merge-group-never-started ...` line: the scheduling loop maps it to an
//! infrastructure act (check runners and the trigger and report; the steward
//! re-admits the same head), never to the defect-fix dequeue a stall gets. A run still going, or any read that
//! failed, decides nothing; a failed read is reported as unread.
//!
//! **A required context that reported failure** ([`judge_failed`]). A
//! group can also be doomed while other runs on it are still going: when the
//! newest result of a required context (a check run or a status, from the app
//! its rule names; ruleset and classic branch protection alike) on the group
//! head has a failing conclusion, the queue can never merge that group. It
//! is doomed at once when that same context passed on the group of every
//! entry ahead of it, so the failure is this entry's own; when an entry ahead
//! failed it too, or has not passed it yet, the blame goes to the earliest
//! such entry and this one only waits (`waits_on`). Groups with a run still
//! going get a light reading for this ([`read_results`], two reads: the
//! commit's check runs and statuses) unless the mode is `off`. On
//! 2026-12-06 Vellum #1031's group `ab8626df` failed the required
//! `product-quality` at 05:10:27Z while its GPU job had not yet started; the
//! group ahead (#1022) had passed it at 05:08:58Z, and the GPU job then held
//! a runner from 05:41Z for a group that could never merge.
//!
//! **`HEADGREEN` queues.** A failed group dooms nothing there, so the entry is
//! only reported. [`super::queue_culprit`] names the entry that may have broken
//! the queue as soon as the entry behind it failed at the same step.
//!
//! **Act** (`[merge_queue] dequeue_doomed_groups`, `off | dry-run | on`,
//! default `dry-run`). A doomed entry only is removed from the queue through
//! the guarded steward dequeue (audit `defect-fix`; a steward removal never
//! counts toward the head's ejection cap), and one comment on the pull
//! request names the context, the failed run and its conclusion. Right before
//! the dequeue the entry is read again: a different PR head, a different group
//! head, or no entry at all refuses the act. Once per (pull request, group
//! head): the decision is kept in the steward ledger. Dequeue only, never
//! close. A saved intent remains pending after an uncertain response until a
//! live read proves the exact entry survived the dispatch window. Survival
//! voids only that intent's provisional ledger line. `dry-run` reports
//! `would_dequeue_doomed_group`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{MutationApplyContext, ObservedPr, PrReport, RepoObservation, StewardLedger};
use crate::base_health::PoisonHold;
use crate::check_selector::{self, CheckEvent};
use crate::merge_steward::{RequiredCheck, StewardDecision};

/// Minutes after the last run completed before an absent context with no
/// failed producer is reported.
pub(super) const STALL_MINUTES: i64 = 30;
/// The audit action, and the reason the comment gives.
pub(super) const DEQUEUE_AUDIT: &str = "defect-fix";
/// Conclusions that fail a run.
const FAILED: [&str; 4] = ["failure", "timed_out", "startup_failure", "action_required"];
/// Conclusions (check runs) and states (statuses) that fail a required
/// context. `cancelled` is left out: a group torn down by the queue cancels
/// its own jobs.
/// `action_required` is left out too: it waits for a person, it is not a
/// verdict on the group.
const CONTEXT_FAILED: [&str; 4] = ["failure", "timed_out", "startup_failure", "error"];
/// At most one reported-failure dequeue per required context per repository
/// in this many minutes. An outage (a package relay answering 403) fails the
/// same context on every group it touches, and each rebuilt group would be
/// dequeued and its head barred in turn; one per context per window caps that
/// at one wrong dequeue. 240 minutes is Vellum's `check_response_timeout`: a
/// second culprit inside the window is left to GitHub, which ejects it within
/// that timeout anyway, so the cap costs at most the runner time the old
/// behaviour cost.
pub(super) const REPORTED_FAILURE_WINDOW_MINUTES: i64 = 240;

/// One reported result of a context on a group head: a check run or a
/// commit status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ContextResult {
    /// Check run name or status context.
    pub(super) name: String,
    /// The app that posted it.
    pub(super) app: Option<u64>,
    /// Check run or status id; the larger id is the newer result.
    pub(super) id: u64,
    /// A status rather than a check run.
    pub(super) status: bool,
    pub(super) suite_id: Option<u64>,
    /// Whether it has finished (a check run `completed`, a status not
    /// `pending`).
    pub(super) completed: bool,
    /// Check run conclusion, or status state.
    pub(super) conclusion: Option<String>,
    pub(super) at: Option<DateTime<Utc>>,
    /// When the result was last reported, finished or not: a check run's
    /// completion, else its start; a status's update. Orders results of
    /// different kinds, which `at` cannot do for a rerun still in progress.
    pub(super) reported_at: Option<DateTime<Utc>>,
    pub(super) url: Option<String>,
}

/// One workflow run on a group head.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct GroupRun {
    pub(super) id: u64,
    pub(super) attempt: Option<u64>,
    pub(super) suite_id: Option<u64>,
    pub(super) workflow_id: Option<u64>,
    /// Workflow name.
    pub(super) name: String,
    /// Workflow file path.
    pub(super) path: String,
    pub(super) status: String,
    pub(super) conclusion: Option<String>,
    pub(super) updated_at: Option<DateTime<Utc>>,
    pub(super) url: Option<String>,
}

/// What a group head carries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct GroupFacts {
    pub(super) runs: Vec<GroupRun>,
    /// Check runs: name and producing app.
    pub(super) checks: Vec<(String, Option<u64>)>,
    /// Commit statuses: context and the app its creator acts for.
    pub(super) statuses: Vec<(String, Option<u64>)>,
    /// A check run of any event on the head has not completed: some run is
    /// still going, so nothing is decided yet.
    pub(super) pending_checks: bool,
    /// No `merge_group` workflow run was listed on the head: its workflows
    /// never started, or have not started yet.
    pub(super) no_group_runs: bool,
    /// Every check run and status on the head with its result, for
    /// [`judge_failed`].
    pub(super) results: Vec<ContextResult>,
}

/// The run that should have produced a missing context, and failed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct FailedProducer {
    pub(super) context: String,
    pub(super) run_id: u64,
    pub(super) workflow: String,
    pub(super) conclusion: String,
    pub(super) url: Option<String>,
    /// The context itself reported this failing conclusion (the producer is
    /// then the check run or status, not a workflow run that never posted).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) reported: bool,
    /// The app the failing context's rule names, for the re-read before an
    /// act.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) app_id: Option<u64>,
    /// The failing result is a commit status, not a check run (no job log).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) status: bool,
    #[serde(skip)]
    producer_run: Option<Box<GroupRun>>,
}

/// The verdict on one group head.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(super) enum Verdict {
    /// A run is still going: nothing to say.
    Running,
    /// Every required context is present.
    Complete,
    /// A context is absent but the wait is still short.
    Watching {
        missing: Vec<String>,
        since: Option<DateTime<Utc>>,
    },
    /// Every run completed and a context is still absent.
    Stalled {
        missing: Vec<String>,
        since: Option<DateTime<Utc>>,
        /// Set when the run that produces a missing context failed.
        #[serde(skip_serializing_if = "Option::is_none")]
        doomed: Option<FailedProducer>,
    },
    /// No `merge_group` workflow run ever started on the head, a context is
    /// absent, and [`STALL_MINUTES`] have passed since the entry was enqueued.
    /// Reported, never dequeued: with no run of the group, nothing proves a
    /// producer failed.
    NeverStarted {
        missing: Vec<String>,
        since: Option<DateTime<Utc>>,
    },
    /// A required context reported a failing conclusion on the group head,
    /// whether or not other runs are still going ([`judge_failed`]).
    Failed {
        failed: FailedProducer,
        /// When the failing result was reported.
        since: Option<DateTime<Utc>>,
        /// Why this entry is not the one to blame: an entry ahead failed the
        /// same context too, or has not passed it. `None`: every entry ahead
        /// passed it, so the group is doomed.
        #[serde(skip_serializing_if = "Option::is_none")]
        waits_on: Option<String>,
    },
}

/// The newest result of `rule`'s context of each kind (check run, status).
fn newest_results<'a>(
    results: &'a [ContextResult],
    rule: &RequiredCheck,
) -> [Option<&'a ContextResult>; 2] {
    let newest = |status: bool| {
        results
            .iter()
            .filter(|result| {
                result.status == status
                    && result.name == rule.context
                    && rule.app_id.is_none_or(|want| result.app == Some(want))
            })
            .max_by_key(|result| result.id)
    };
    [newest(false), newest(true)]
}

/// The single newest result of `rule`'s context across check runs and
/// statuses. A result with a report time is newer than one reported earlier;
/// otherwise the larger id is (a status over a check run when reported
/// together). A newer pending result therefore hides an older failure or
/// success: the context is being rerun.
pub(super) fn newest_result<'a>(
    results: &'a [ContextResult],
    rule: &RequiredCheck,
) -> Option<&'a ContextResult> {
    newest_results(results, rule)
        .into_iter()
        .flatten()
        .max_by(|left, right| match (left.reported_at, right.reported_at) {
            (Some(l), Some(r)) if l != r => l.cmp(&r),
            // A result with no report time is one that has not started
            // (a queued rerun): it is pending, so it is the newest, never
            // an older finished result of the other kind.
            (None, Some(_)) if !left.completed => std::cmp::Ordering::Greater,
            (Some(_), None) if !right.completed => std::cmp::Ordering::Less,
            // Ids of a check run and a status are separate id spaces, so
            // they only order results of one kind. Reported together, the
            // status wins: it has no job log to rule out an environment
            // failure, so the caller must see it.
            _ if left.status != right.status => left.status.cmp(&right.status),
            _ => left.id.cmp(&right.id),
        })
}

fn result_failed(result: &ContextResult) -> bool {
    result.completed
        && result
            .conclusion
            .as_deref()
            .is_some_and(|conclusion| CONTEXT_FAILED.contains(&conclusion))
}

fn result_passed(result: &ContextResult) -> bool {
    result.completed
        && result
            .conclusion
            .as_deref()
            .is_some_and(|conclusion| conclusion.eq_ignore_ascii_case("success"))
}

/// The first required context whose single newest result on the head (check
/// run or status) failed. Only required contexts
/// count: a failing check the rules do not require never fails the group.
pub(super) fn failed_required(
    results: &[ContextResult],
    required: &[RequiredCheck],
) -> Option<FailedProducer> {
    required.iter().find_map(|rule| {
        // One newest result across both kinds: a newer pending result of
        // either kind means the context is rerunning, not failed.
        let failed = newest_result(results, rule).filter(|result| result_failed(result))?;
        Some(FailedProducer {
            producer_run: None,
            context: rule.context.clone(),
            run_id: failed.id,
            workflow: failed.name.clone(),
            conclusion: failed.conclusion.clone().unwrap_or_default(),
            url: failed.url.clone(),
            reported: true,
            app_id: rule.app_id,
            status: failed.status,
        })
    })
}

/// Whether `context` (from `app`) passed on a group head: its newest result
/// succeeded and none failed.
pub(super) fn passed_context(results: &[ContextResult], rule: &RequiredCheck) -> bool {
    newest_result(results, rule).is_some_and(result_passed)
}

/// One entry ahead in the queue, as the pass read it.
pub(super) struct Ahead<'a> {
    pub(super) pr: u64,
    /// Its group's results, `None` when it has no group head or its reading
    /// failed.
    pub(super) results: Option<&'a [ContextResult]>,
}

/// Judge a group head for a required context that reported failure.
/// `ahead` is every entry ahead of this one, front first, and must be
/// complete: `None` when the pass could not show it. `None` when no required
/// context failed.
pub(super) fn judge_failed(
    results: &[ContextResult],
    required: &[RequiredCheck],
    ahead: Option<&[Ahead<'_>]>,
) -> Option<Verdict> {
    let failed = failed_required(results, required)?;
    let rule = required
        .iter()
        .find(|rule| rule.context == failed.context && rule.app_id == failed.app_id)?;
    let since = results
        .iter()
        .find(|result| {
            result.id == failed.run_id
                && result.name == failed.context
                && rule.app_id.is_none_or(|app| result.app == Some(app))
        })
        .and_then(|result| result.at);
    let waits_on = match ahead {
        None => Some("the entries ahead could not all be read".to_owned()),
        // At the front nothing ahead shows the failure is this entry's own
        // rather than the base's or a flake's; the base-health rules own a
        // red base, and GitHub settles a failed front entry itself.
        Some([]) => {
            Some("it is at the front of the queue, with no entry ahead to compare".to_owned())
        }
        Some(ahead) => ahead.iter().find_map(|entry| match entry.results {
            None => Some(format!("#{} ahead has no readable merge group", entry.pr)),
            Some(results) if failed_required(results, std::slice::from_ref(rule)).is_some() => {
                Some(format!(
                    "#{} ahead also failed `{}`",
                    entry.pr, rule.context
                ))
            }
            Some(results) if !passed_context(results, rule) => Some(format!(
                "#{} ahead has not passed `{}` yet",
                entry.pr, rule.context
            )),
            Some(_) => None,
        }),
    };
    Some(Verdict::Failed {
        failed,
        since,
        waits_on,
    })
}

/// Lowercase, every run of non-alphanumerics one `-`.
fn normalize(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_owned()
}

/// Whether `run` produces `context`: its workflow name or file stem,
/// normalized, is the context, or the policy names its file for it.
pub(super) fn produces(
    run: &GroupRun,
    context: &str,
    producers: &BTreeMap<String, String>,
) -> bool {
    let file = run.path.rsplit('/').next().unwrap_or(&run.path);
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    let want = normalize(context);
    normalize(&run.name) == want
        || normalize(stem) == want
        || producers.get(context).is_some_and(|named| named == file)
}

/// Whether `rule`'s context is present on the head, from its app.
pub(super) fn present(facts: &GroupFacts, rule: &RequiredCheck) -> bool {
    let matches = |(name, app): &(String, Option<u64>)| {
        name == &rule.context && rule.app_id.is_none_or(|want| *app == Some(want))
    };
    facts.checks.iter().any(matches) || facts.statuses.iter().any(matches)
}

/// Whether a newer run of the same workflow on the head that concluded
/// `success` replaced `run`. A newer run that was cancelled or skipped
/// replaces nothing: it posts no context either. Workflows are told apart by
/// file path, else by name; a run with neither is never superseded.
fn superseded(run: &GroupRun, runs: &[GroupRun]) -> bool {
    let key = |run: &GroupRun| {
        if run.path.is_empty() {
            run.name.clone()
        } else {
            run.path.clone()
        }
    };
    let own = key(run);
    !own.is_empty()
        && runs.iter().any(|other| {
            other.id > run.id
                && key(other) == own
                && other
                    .conclusion
                    .as_deref()
                    .is_some_and(|conclusion| conclusion.eq_ignore_ascii_case("success"))
        })
}

fn producer_failure_is_current(attempt: &GroupRun, runs: &[GroupRun]) -> bool {
    runs.contains(attempt)
        && !superseded(attempt, runs)
        && runs.iter().filter(|run| run.id > attempt.id).all(|run| {
            // A newer run must be a different workflow to leave this failure current.
            matches!((attempt.workflow_id, run.workflow_id), (Some(expected), Some(actual)) if expected != actual)
        })
}

/// An absent context can bypass a reported failure's cap only if its
/// producer is independent of every required failure on this group.
pub(super) fn independent_producer(
    run: &GroupRun,
    facts: &GroupFacts,
    required: &[RequiredCheck],
) -> bool {
    required.iter().all(|rule| {
        match newest_result(&facts.results, rule) {
            // No result for a required context leaves no observed producer
            // relationship to the failed suite, so retain the existing
            // independent-producer interpretation.
            None => true,
            Some(result) if result_passed(result) => true,
            Some(result) if result_failed(result) => {
                let Some(suite) = result.suite_id else {
                    return false;
                };
                if run.suite_id == Some(suite) {
                    return false;
                }
                let mut producers = facts
                    .runs
                    .iter()
                    .filter(|other| other.suite_id == Some(suite));
                let different_workflow =
                    |other: &GroupRun| match (run.workflow_id, other.workflow_id) {
                        (Some(left), Some(right)) => left != right,
                        _ => {
                            !run.path.is_empty() && !other.path.is_empty() && run.path != other.path
                        }
                    };
                producers.next().is_some_and(different_workflow)
                    && producers.all(different_workflow)
            }
            _ => false,
        }
    })
}

/// Judge one group head from facts read this pass.
pub(super) fn judge(
    facts: &GroupFacts,
    required: &[RequiredCheck],
    producers: &BTreeMap<String, String>,
    enqueued_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Verdict {
    if facts.pending_checks
        || facts
            .runs
            .iter()
            .any(|run| !run.status.eq_ignore_ascii_case("completed"))
    {
        return Verdict::Running;
    }
    let missing = required
        .iter()
        .filter(|rule| !present(facts, rule))
        .map(|rule| rule.context.clone())
        .collect::<Vec<_>>();
    if missing.is_empty() {
        return Verdict::Complete;
    }
    let waited_since =
        |since: DateTime<Utc>| now - since >= chrono::Duration::minutes(STALL_MINUTES);
    if facts.no_group_runs {
        // Nothing of the group's ran, so nothing can be doomed; after the
        // usual wait the entry is still reported, so it is not invisible.
        return if enqueued_at.is_some_and(waited_since) {
            Verdict::NeverStarted {
                missing,
                since: enqueued_at,
            }
        } else {
            Verdict::Watching {
                missing,
                since: enqueued_at,
            }
        };
    }
    let since = facts
        .runs
        .iter()
        .filter_map(|run| run.updated_at)
        .max()
        .or(enqueued_at);
    let doomed = required
        .iter()
        .filter(|rule| !present(facts, rule))
        .find_map(|rule| {
            facts
                .runs
                .iter()
                .filter(|run| {
                    run.conclusion
                        .as_deref()
                        .is_some_and(|conclusion| FAILED.contains(&conclusion))
                        && !superseded(run, &facts.runs)
                })
                .find(|run| {
                    produces(run, &rule.context, producers)
                        && independent_producer(run, facts, required)
                })
                .map(|run| FailedProducer {
                    producer_run: Some(Box::new(run.clone())),
                    context: rule.context.clone(),
                    run_id: run.id,
                    workflow: run.name.clone(),
                    conclusion: run.conclusion.clone().unwrap_or_default(),
                    url: run.url.clone(),
                    reported: false,
                    app_id: rule.app_id,
                    status: false,
                })
        });
    let waited = since.is_some_and(waited_since);
    if doomed.is_some() || waited {
        Verdict::Stalled {
            missing,
            since,
            doomed,
        }
    } else {
        Verdict::Watching { missing, since }
    }
}

fn read_json(
    run_gh: &dyn Fn(&[String]) -> Result<String, String>,
    path: &str,
) -> Result<Value, String> {
    let raw = run_gh(&["api".to_owned(), path.to_owned()])?;
    serde_json::from_str(&raw).map_err(|error| format!("malformed JSON from `{path}`: {error}"))
}

fn time(value: Option<&Value>) -> Option<DateTime<Utc>> {
    value
        .and_then(Value::as_str)
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|at| at.with_timezone(&Utc))
}

fn group_run(row: &Value) -> Result<GroupRun, String> {
    let text = |key: &str| row.get(key).and_then(Value::as_str).map(str::to_owned);
    Ok(GroupRun {
        id: row
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| "a workflow run had no id".to_owned())?,
        attempt: row
            .get("run_attempt")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0),
        suite_id: row
            .get("check_suite_id")
            .and_then(Value::as_u64)
            .filter(|id| *id > 0),
        workflow_id: row
            .get("workflow_id")
            .and_then(Value::as_u64)
            .filter(|id| *id > 0),
        name: text("name").unwrap_or_default(),
        path: text("path").unwrap_or_default(),
        status: text("status").unwrap_or_default(),
        conclusion: text("conclusion"),
        updated_at: time(row.get("updated_at")),
        url: text("html_url"),
    })
}

/// The three reads for one group head: its `merge_group` workflow runs, its
/// check runs and its commit statuses. Runs and check runs go through
/// [`crate::check_selector`] and are read page by page; only the group's own
/// runs are kept as runs, so another event's failed run is never a failed
/// producer, while a check run of any event counts toward presence (see the
/// module doc). A head with no `merge_group` run is read with
/// [`GroupFacts::no_group_runs`] set. Any failure, a listing that cannot be
/// shown complete, or a check run named for a required context that cannot
/// be placed fails the whole reading: a partial reading decides nothing.
pub(super) fn read_group(
    run_gh: &dyn Fn(&[String]) -> Result<String, String>,
    repo: &str,
    sha: &str,
    required: &[RequiredCheck],
) -> Result<GroupFacts, String> {
    let selected = check_selector::select_checks(run_gh, repo, sha, CheckEvent::MergeGroup)?;
    if let Some(rule) = required.iter().find(|rule| {
        selected.unattributed_named(&rule.context, rule.app_id)
            || (rule.app_id.is_some()
                && selected.unattributed.iter().any(|row| {
                    row.get("name").and_then(Value::as_str) == Some(&rule.context)
                        && check_app(row).is_none()
                }))
    }) {
        return Err(format!(
            "a `{}` check run on {sha} has no readable check suite or integration; refusing to read the context as absent",
            rule.context
        ));
    }
    // No merge-group run at all: no producer can be blamed, so the group is
    // never doomed; `judge` reports it as never started after the wait.
    let mut facts = GroupFacts {
        no_group_runs: selected.event_runs.suites.is_empty(),
        ..GroupFacts::default()
    };
    facts.runs = selected
        .event_runs
        .runs
        .iter()
        .map(group_run)
        .collect::<Result<_, _>>()?;
    // GitHub's required-check rule matches a check run by commit, context and
    // app, not by event: on a queued head another event's check run of that
    // name satisfies it. So for presence, which here can lead to a dequeue,
    // a foreign check run counts. Only which runs failed or are still going
    // is scoped to the group's own `merge_group` runs.
    facts.pending_checks = selected
        .owned
        .iter()
        .chain(&selected.foreign)
        .chain(&selected.unattributed)
        .any(|row| {
            row.get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| !status.eq_ignore_ascii_case("completed"))
        });
    facts.results = selected
        .owned
        .iter()
        .chain(&selected.foreign)
        .map(|row| check_result(row).ok_or_else(|| "malformed check result".to_owned()))
        .collect::<Result<Vec<_>, _>>()?;
    facts.checks = selected
        .owned
        .iter()
        .chain(&selected.foreign)
        .filter_map(|row| {
            Some((
                row.get("name")?.as_str()?.to_owned(),
                row.pointer("/app/id").and_then(Value::as_u64),
            ))
        })
        .collect();
    let rows = read_statuses(run_gh, repo, sha)?;
    facts.results.extend(
        rows.iter()
            .map(|row| status_result(row).ok_or_else(|| "malformed status result".to_owned()))
            .collect::<Result<Vec<_>, _>>()?,
    );
    facts.statuses = rows
        .iter()
        .filter_map(|row| {
            Some((
                row.get("context")?.as_str()?.to_owned(),
                crate::merge_steward::status_creator_app_id(
                    row.pointer("/creator/login").and_then(Value::as_str),
                    row.pointer("/creator/id").and_then(Value::as_u64),
                ),
            ))
        })
        .collect();
    validate_producers(&facts.results, required)?;
    Ok(facts)
}

/// The commit statuses on `sha`, one page; a full page is refused.
fn read_statuses(
    run_gh: &dyn Fn(&[String]) -> Result<String, String>,
    repo: &str,
    sha: &str,
) -> Result<Vec<Value>, String> {
    let statuses = read_json(
        run_gh,
        &format!("repos/{repo}/commits/{sha}/statuses?per_page=100"),
    )?;
    let rows = statuses
        .as_array()
        .ok_or_else(|| "statuses answer was not a list".to_owned())?;
    if rows.len() >= 100 {
        return Err("a full page of statuses; refusing a partial reading".to_owned());
    }
    Ok(rows.clone())
}

fn validate_producers(results: &[ContextResult], required: &[RequiredCheck]) -> Result<(), String> {
    if let Some(row) = results.iter().find(|row| {
        row.app.is_none()
            && required
                .iter()
                .any(|rule| rule.app_id.is_some() && rule.context == row.name)
    }) {
        return Err(format!(
            "required context `{}` has unreadable producer identity",
            row.name
        ));
    }
    Ok(())
}

fn check_app(row: &Value) -> Option<u64> {
    row.pointer("/app/id")
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
}

fn check_result(row: &Value) -> Option<ContextResult> {
    let text = |key: &str| row.get(key).and_then(Value::as_str).map(str::to_owned);
    Some(ContextResult {
        name: text("name")?,
        app: check_app(row),
        id: row.get("id")?.as_u64()?,
        status: false,
        suite_id: row
            .pointer("/check_suite/id")
            .and_then(Value::as_u64)
            .filter(|id| *id > 0),
        completed: text("status").is_some_and(|status| status.eq_ignore_ascii_case("completed")),
        conclusion: text("conclusion"),
        at: time(row.get("completed_at")),
        reported_at: time(row.get("completed_at")).or_else(|| time(row.get("started_at"))),
        url: text("html_url"),
    })
}

fn status_result(row: &Value) -> Option<ContextResult> {
    let text = |key: &str| row.get(key).and_then(Value::as_str).map(str::to_owned);
    let state = text("state")?;
    Some(ContextResult {
        name: text("context")?,
        app: crate::merge_steward::status_creator_app_id(
            row.pointer("/creator/login").and_then(Value::as_str),
            row.pointer("/creator/id").and_then(Value::as_u64),
        ),
        id: row.get("id")?.as_u64()?,
        status: true,
        suite_id: None,
        completed: !state.eq_ignore_ascii_case("pending"),
        conclusion: Some(state),
        at: time(row.get("updated_at")),
        reported_at: time(row.get("updated_at")),
        url: text("target_url"),
    })
}

/// The light reading of a group head whose runs are still going: every check
/// run on the commit (any event, as GitHub's required-check rule reads them)
/// and its statuses, with their results. Two reads when each fits one page.
/// Any failure or partial listing fails the reading.
pub(super) fn read_results(
    run_gh: &dyn Fn(&[String]) -> Result<String, String>,
    repo: &str,
    sha: &str,
    required: &[RequiredCheck],
) -> Result<Vec<ContextResult>, String> {
    let checks = check_selector::commit_check_runs(run_gh, repo, sha)?;
    let mut results = checks
        .iter()
        .map(|row| check_result(row).ok_or_else(|| "malformed check result".to_owned()))
        .collect::<Result<Vec<_>, _>>()?;
    results.extend(
        read_statuses(run_gh, repo, sha)?
            .iter()
            .map(|row| status_result(row).ok_or_else(|| "malformed status result".to_owned()))
            .collect::<Result<Vec<_>, _>>()?,
    );
    validate_producers(&results, required)?;
    Ok(results)
}

/// One queue entry the pass judged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Entry {
    pub(super) pr: u64,
    /// The pull request's head when judged.
    pub(super) pr_head: String,
    /// The merge group head judged.
    pub(super) group_sha: String,
    pub(super) verdict: Verdict,
    /// The entries ahead and their group heads when a reported failure was
    /// judged, front first, so the act can read them again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) ahead: Vec<AheadGroup>,
}

/// One entry ahead: its pull request and merge group head.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct AheadGroup {
    pub(super) pr: u64,
    pub(super) group_sha: String,
}

/// This pass's readings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct StallPass {
    pub(super) mode: PoisonHold,
    #[serde(skip)]
    pub(super) observed_required: Vec<RequiredCheck>,
    #[serde(skip)]
    pub(super) producers: BTreeMap<String, String>,
    pub(super) entries: BTreeMap<u64, Entry>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) other_doomed: BTreeMap<u64, Vec<FailedProducer>>,
    /// Entries whose group could not be read, with why.
    pub(super) unread: BTreeMap<u64, String>,
    /// Who may have broken a `HEADGREEN` queue ([`super::queue_culprit`]):
    /// reported, never removed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) possible_culprits: Vec<super::queue_culprit::Suspect>,
    /// Why that search could not read everything.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) culprit_error: Option<String>,
    /// The queue-removals ledger after reconciliation
    /// ([`super::defect_fix_removals`]).
    pub(super) defect_fix: super::defect_fix_removals::Reading,
}

impl StallPass {
    /// The stalled entry for `pr`, if any.
    pub(super) fn stalled(&self, pr: u64) -> Option<&Entry> {
        self.entries
            .get(&pr)
            .filter(|entry| matches!(entry.verdict, Verdict::Stalled { .. }))
    }

    /// The doomed entry for `pr` and the failure that dooms it: a stalled
    /// entry with a failed producer, or a required context that failed with
    /// every entry ahead passing it.
    pub(super) fn doomed(&self, pr: u64) -> Option<(&Entry, &FailedProducer)> {
        let entry = self.entries.get(&pr)?;
        match &entry.verdict {
            Verdict::Stalled {
                doomed: Some(failed),
                ..
            }
            | Verdict::Failed {
                failed,
                waits_on: None,
                ..
            } => Some((entry, failed)),
            _ => None,
        }
    }

    fn failures<'a>(
        &'a self,
        entry: &Entry,
        first: &'a FailedProducer,
    ) -> impl Iterator<Item = &'a FailedProducer> {
        std::iter::once(first).chain(self.other_doomed.get(&entry.pr).into_iter().flatten())
    }

    /// The report lines: one `merge-group-stalled` line per stalled or
    /// doomed entry, one `merge-group-failed` line per entry that waits on
    /// an entry ahead, one per unread entry.
    pub(super) fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for entry in self.entries.values() {
            if let Verdict::Failed {
                failed,
                since,
                waits_on,
            } = &entry.verdict
            {
                let at = since.map_or_else(|| "unknown".to_owned(), |at| at.to_rfc3339());
                lines.push(match waits_on {
                    None => format!(
                        "merge-group-stalled #{} group {} failed {} since {at}; doomed: {} {} {}, every entry ahead passed it",
                        entry.pr,
                        short(&entry.group_sha),
                        failed.context,
                        if failed.reported { "result" } else { "run" },
                        failed.run_id,
                        failed.conclusion
                    ),
                    Some(reason) => format!(
                        "merge-group-failed #{} group {} failed {} since {at}; not blamed: {reason}",
                        entry.pr,
                        short(&entry.group_sha),
                        failed.context,
                    ),
                });
            }
            if let Verdict::Stalled {
                missing,
                since,
                doomed,
            } = &entry.verdict
            {
                lines.push(format!(
                    "merge-group-stalled #{} group {} missing {} since {}{}",
                    entry.pr,
                    short(&entry.group_sha),
                    missing.join(","),
                    since.map_or_else(|| "unknown".to_owned(), |at| at.to_rfc3339()),
                    doomed.as_ref().map_or_else(String::new, |failed| format!(
                        "; doomed: run {} ({}) {}",
                        failed.run_id, failed.workflow, failed.conclusion
                    ))
                ));
            }
            if let Verdict::NeverStarted { missing, since } = &entry.verdict {
                lines.push(format!(
                    "merge-group-never-started #{} group {} missing {} since {}",
                    entry.pr,
                    short(&entry.group_sha),
                    missing.join(","),
                    since.map_or_else(|| "unknown".to_owned(), |at| at.to_rfc3339()),
                ));
            }
        }
        lines.extend(self.possible_culprits.iter().map(|suspect| {
            format!(
                "merge-group-suspect #{} group {}: {}",
                suspect.pr,
                short(&suspect.group_sha),
                suspect.describe()
            )
        }));
        lines.extend(
            self.culprit_error
                .iter()
                .map(|error| format!("merge-group-suspect: not every answer was read: {error}")),
        );
        for (pr, error) in &self.unread {
            lines.push(format!(
                "merge-group-stalled #{pr}: group unread, nothing decided: {error}"
            ));
        }
        lines
    }
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// The readings of every queued entry with a group head: the full facts
/// (no active run) and the light results (a run still going, unless `off`).
/// A reading that failed is recorded in `pass.unread`.
#[allow(clippy::type_complexity)] // Two maps keyed by pull request.
fn read_queue(
    run_gh: &dyn Fn(&[String]) -> Result<String, String>,
    observation: &RepoObservation,
    mode: PoisonHold,
    queued: &[(u64, &ObservedPr)],
    pass: &mut StallPass,
) -> (BTreeMap<u64, GroupFacts>, BTreeMap<u64, Vec<ContextResult>>) {
    // Each entry's reading: the full facts (no active run), or the light
    // results (a run still going), or why it could not be read.
    let mut full: BTreeMap<u64, GroupFacts> = BTreeMap::new();
    let mut results: BTreeMap<u64, Vec<ContextResult>> = BTreeMap::new();
    for (_, pr) in queued {
        let number = pr.fact.number;
        let Some(group_sha) = observation.merge_group_heads.get(&number) else {
            continue;
        };
        // Only a run still going means the group is still building; a
        // completed run in the census must not suppress the reading. A run of
        // any event still going defers the absent-context rules: a `push` or
        // dispatched run on the queue branch can still post a required
        // context. A context that already failed is read either way.
        let active = observation.runs.iter().any(|run| {
            check_selector::workflow_is_active_on(group_sha, &run.head_sha, &run.status)
        });
        if active {
            if mode == PoisonHold::Off {
                continue;
            }
            match read_results(
                run_gh,
                &observation.repo,
                group_sha,
                &observation.required_checks,
            ) {
                Ok(read) => {
                    results.insert(number, read);
                }
                Err(error) => {
                    pass.unread.insert(number, error);
                }
            }
            continue;
        }
        match read_group(
            run_gh,
            &observation.repo,
            group_sha,
            &observation.required_checks,
        ) {
            Ok(facts) => {
                results.insert(number, facts.results.clone());
                full.insert(number, facts);
            }
            Err(error) => {
                pass.unread.insert(number, error);
            }
        }
    }
    (full, results)
}

/// [`observe_until`] without a deadline.
#[cfg(test)]
pub(super) fn observe(
    run_gh: &dyn Fn(&[String]) -> Result<String, String>,
    observation: &RepoObservation,
    mode: PoisonHold,
    producers: &BTreeMap<String, String>,
    now: DateTime<Utc>,
) -> StallPass {
    observe_until(run_gh, observation, mode, producers, now, None)
}

/// Judge every queued entry with a merge group head. A head with no active
/// run in the census gets the full reading (three reads) and [`judge`]; a
/// head with a run still going gets the light reading for [`judge_failed`]
/// (two reads), unless the mode is `off`. A required context that reported
/// failure decides first, then the absent-context rules.
#[allow(clippy::too_many_lines)] // Queue order and the group reads determine eligibility together.
/// `deadline` ends the pass: the search for a possible culprit then reads
/// nothing more.
pub(super) fn observe_until(
    run_gh: &dyn Fn(&[String]) -> Result<String, String>,
    observation: &RepoObservation,
    mode: PoisonHold,
    producers: &BTreeMap<String, String>,
    now: DateTime<Utc>,
    deadline: Option<std::time::Instant>,
) -> StallPass {
    let mut pass = StallPass {
        mode,
        observed_required: observation.required_checks.clone(),
        producers: producers.clone(),
        ..StallPass::default()
    };
    if !observation.merge_queue {
        return pass;
    }
    let mut queued = observation
        .prs
        .iter()
        .filter_map(|pr| Some((pr.fact.queue_position?, pr)))
        .collect::<Vec<_>>();
    queued.sort_by_key(|(position, _)| *position);
    let (full, results) = read_queue(run_gh, observation, mode, &queued, &mut pass);
    for (index, (position, pr)) in queued.iter().enumerate() {
        let number = pr.fact.number;
        let Some(group_sha) = observation.merge_group_heads.get(&number) else {
            continue;
        };
        let entry = |verdict, ahead| Entry {
            pr: number,
            pr_head: pr.fact.head_sha.clone(),
            group_sha: group_sha.clone(),
            verdict,
            ahead,
        };
        let absent = full.get(&number).map(|facts| {
            let enqueued_at = observation
                .merge_group_enqueued_at
                .get(&number)
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                .map(|at| at.with_timezone(&Utc));
            judge(
                facts,
                &observation.required_checks,
                producers,
                enqueued_at,
                now,
            )
        });
        if let Some(read) = results.get(&number) {
            // Every entry ahead must be visible: positions 1..position-1,
            // one pull request each.
            let ahead = &queued[..index];
            let complete = ahead
                .iter()
                .enumerate()
                .all(|(slot, (at, _))| usize::try_from(*at).ok() == Some(slot + 1))
                && usize::try_from(*position).ok() == Some(index + 1);
            let ahead = complete.then(|| {
                ahead
                    .iter()
                    .map(|(_, ahead)| Ahead {
                        pr: ahead.fact.number,
                        results: results.get(&ahead.fact.number).map(Vec::as_slice),
                    })
                    .collect::<Vec<_>>()
            });
            let mut waiting = None;
            let mut candidate = None;
            for rule in &observation.required_checks {
                let Some(verdict) =
                    judge_failed(read, std::slice::from_ref(rule), ahead.as_deref())
                else {
                    continue;
                };
                let verdict = vet_failed(run_gh, observation, mode, group_sha, verdict);
                if let Verdict::Failed {
                    failed,
                    waits_on: None,
                    ..
                } = &verdict
                {
                    if candidate.is_some() {
                        pass.other_doomed
                            .entry(number)
                            .or_default()
                            .push(failed.clone());
                    } else {
                        candidate = Some(verdict);
                        if mode == PoisonHold::Off {
                            break;
                        }
                    }
                } else {
                    waiting.get_or_insert(verdict);
                }
            }
            let verdict = match (candidate, absent) {
                (
                    Some(candidate),
                    Some(Verdict::Stalled {
                        doomed: Some(failed),
                        ..
                    }),
                ) => {
                    pass.other_doomed.entry(number).or_default().push(failed);
                    Some(candidate)
                }
                (Some(candidate), _) => Some(candidate),
                (
                    None,
                    Some(
                        doomed @ Verdict::Stalled {
                            doomed: Some(_), ..
                        },
                    ),
                ) => Some(doomed),
                (None, absent) => waiting.or(absent),
            };
            if let Some(verdict) = verdict {
                let ahead = queued[..index]
                    .iter()
                    .filter_map(|(_, ahead)| {
                        Some(AheadGroup {
                            pr: ahead.fact.number,
                            group_sha: observation
                                .merge_group_heads
                                .get(&ahead.fact.number)?
                                .clone(),
                        })
                    })
                    .collect();
                pass.entries.insert(number, entry(verdict, ahead));
            }
        }
    }
    // An unread group could clear the pair ahead of it.
    if pass.unread.is_empty() {
        (pass.possible_culprits, pass.culprit_error) =
            possible_culprits(run_gh, observation, mode, &queued, &results, deadline);
    }
    pass
}

/// The entries that may have broken a `HEADGREEN` queue. Only the gapless
/// front of the queue whose groups were read is judged; nothing is read under
/// `off`.
fn possible_culprits(
    run_gh: &dyn Fn(&[String]) -> Result<String, String>,
    observation: &RepoObservation,
    mode: PoisonHold,
    queued: &[(u64, &ObservedPr)],
    results: &BTreeMap<u64, Vec<ContextResult>>,
    deadline: Option<std::time::Instant>,
) -> (Vec<super::queue_culprit::Suspect>, Option<String>) {
    if mode == PoisonHold::Off
        || !observation
            .merge_queue_grouping
            .as_deref()
            .is_some_and(|grouping| grouping.eq_ignore_ascii_case("HEADGREEN"))
    {
        return (Vec::new(), None);
    }
    let front = queued
        .iter()
        .zip(1..)
        .map_while(|((position, pr), slot)| {
            let pr = (*position == slot).then_some(pr.fact.number)?;
            Some(super::queue_culprit::Group {
                pr,
                sha: observation.merge_group_heads.get(&pr)?,
                results: results.get(&pr)?,
            })
        })
        .collect::<Vec<_>>();
    super::queue_culprit::find(
        run_gh,
        &|| super::pass_budget::deadline_passed(deadline),
        &observation.repo,
        &observation.required_checks,
        &front,
    )
}

/// The checks a reported failure must pass before it dooms a group, on top
/// of [`judge_failed`]: the queue groups `ALLGREEN` (under `HEADGREEN` a
/// failing group does not stop the entries behind it, so nothing is doomed),
/// and the failing job's log shows no environment failure
/// ([`crate::environment_requeue::live_failure_environment`]). Anything that
/// cannot be shown keeps the entry waiting, never doomed. Under `off` the
/// log is not read.
fn vet_failed(
    run_gh: &dyn Fn(&[String]) -> Result<String, String>,
    observation: &RepoObservation,
    mode: PoisonHold,
    group_sha: &str,
    verdict: Verdict,
) -> Verdict {
    let Verdict::Failed {
        failed,
        since,
        waits_on: None,
    } = verdict
    else {
        return verdict;
    };
    let waits_on = if !failed.reported {
        None
    } else if !observation
        .merge_queue_grouping
        .as_deref()
        .is_some_and(|grouping| grouping.eq_ignore_ascii_case("ALLGREEN"))
    {
        Some(format!(
            "the merge queue groups {}, not ALLGREEN, so a failing group does not doom it; reported only",
            observation
                .merge_queue_grouping
                .as_deref()
                .map_or_else(|| "unknown".to_owned(), |grouping| format!("`{grouping}`"))
        ))
    } else if mode == PoisonHold::Off {
        None
    } else if failed.status {
        Some(format!(
            "`{}` is a commit status, which has no job log to rule out an environment failure",
            failed.context
        ))
    } else if failed.conclusion != "failure" {
        // A job log can only explain a plain `failure`. A timeout or a
        // workflow that never started is as likely a runner or platform
        // fault as a defect of the group, and no log rules that out, so the
        // entry waits (reported only) instead of reading a log that cannot
        // be classified.
        Some(format!(
            "`{}` concluded `{}`, which no job log can show to be a defect rather than an environment failure; reported only",
            failed.context, failed.conclusion
        ))
    } else {
        match crate::environment_requeue::live_failure_environment(
            run_gh,
            &observation.repo,
            group_sha,
            &failed.context,
            failed.run_id,
            &failed.conclusion,
        ) {
            Ok(None) => None,
            Ok(Some(reason)) => Some(format!(
                "its `{}` failure reads as an environment failure: {reason}",
                failed.context
            )),
            Err(error) => Some(format!(
                "the failing `{}` job could not be read to rule out an environment failure: {error}",
                failed.context
            )),
        }
    };
    Verdict::Failed {
        failed,
        since,
        waits_on,
    }
}

/// Mark rows the steward refused because a `defect-fix` removal blocks their
/// head: `blocked_on` `defect_fix_removed:<reason>`, repair lane next.
pub(super) fn annotate_defect_fix(
    reading: &super::defect_fix_removals::Reading,
    repo: &str,
    ledger: &StewardLedger,
    reports: &mut [PrReport],
) {
    use super::defect_fix_removals::PENDING;

    for report in reports.iter_mut() {
        let mut tokens = report.mutation.as_deref().unwrap_or_default().split(',');
        let explicitly_pending = tokens.clone().any(|part| part == PENDING);
        let refused = explicitly_pending
            || tokens.any(|part| {
                part.starts_with("defect_fix_removed:") || part == "defect_fix_ledger_unjudged"
            });
        let refusal = reading.refusal(repo, report.number, &report.head_sha, ledger);
        let would_refuse =
            matches!(report.decision, StewardDecision::ArmMergeQueue) && refusal.is_some();
        if !refused && !would_refuse {
            continue;
        }
        let (token, detail) = match refusal {
            Some(refusal) => refusal,
            None if explicitly_pending => (
                PENDING.to_owned(),
                "Dequeue outcome unresolved. Admission is held pending reconciliation.".to_owned(),
            ),
            None => (
                "defect_fix_removed:unjudged".to_owned(),
                "the queue-removals ledger could not be read, and this head left the queue after its last good read: held until the ledger reads again".to_owned(),
            ),
        };
        if token == PENDING {
            report.blocked.blocked_on = token;
            report.blocked.blocked_detail = Some(detail);
            report.blocked.next_action = Some(super::next_action::NextAction {
                actor: super::next_action::Actor::Steward,
                action: "Reconcile the saved dequeue intent against the exact queue entry."
                    .to_owned(),
                stop: false,
            });
            continue;
        }
        report.blocked.blocked_on = token;
        report.blocked.blocked_detail = Some(detail);
        report.blocked.next_action = Some(super::next_action::NextAction {
            actor: super::next_action::Actor::Repair,
            action:
                "fix the defect and push a new head; this head is not put back in the merge queue"
                    .to_owned(),
            stop: false,
        });
    }
}

/// Mark stalled rows: `blocked_on` `merge_group_stalled:<context>`.
#[allow(clippy::too_many_lines)] // Each queue verdict has its own row detail and next action.
pub(super) fn annotate(pass: &StallPass, reports: &mut [PrReport]) {
    for report in reports.iter_mut() {
        let effect = pass.doomed(report.number).and_then(|(entry, first)| {
            let mutation = report.mutation.as_deref()?;
            let group = short(&entry.group_sha);
            pass.failures(entry, first).find_map(|failed| {
                let context = &failed.context;
                mutation.split(',').find_map(|part| {
                    if part == format!("doomed_group_dequeued:{context}:{group}") {
                        Some((true, failed))
                    } else if part == format!("would_dequeue_doomed_group:{context}:{group}") {
                        Some((false, failed))
                    } else {
                        None
                    }
                })
            })
        });
        if let Some((removed, failed)) = effect {
            let (token, detail, actor, action) = if removed {
                (
                    "defect_fix_removed:defect-fix".to_owned(),
                    "Confirmed defect-fix dequeue",
                    super::next_action::Actor::Repair,
                    format!(
                        "The steward removed this entry. Fix `{}` and push the repaired head.",
                        failed.context
                    ),
                )
            } else {
                (
                    format!("merge_group_failed:{}", failed.context),
                    "Report-only decision for a doomed entry",
                    super::next_action::Actor::Operator,
                    "The steward reported a doomed entry. Wait for it to leave the queue before pushing a fix.".to_owned(),
                )
            };
            report.blocked.blocked_on = token;
            report.blocked.blocked_detail = Some(detail.to_owned());
            report.blocked.next_action = Some(super::next_action::NextAction {
                actor,
                action,
                stop: false,
            });
            continue;
        }
        if report.mutation.as_deref().is_some_and(|mutation| {
            mutation
                .split(',')
                .any(|part| part.starts_with("doomed_group_not_dequeued:"))
        }) {
            "queued".clone_into(&mut report.blocked.blocked_on);
            report.blocked.blocked_detail = Some(format!(
                "dequeue not confirmed: {}; the queue entry remains under observation",
                report.error.as_deref().unwrap_or("intent unresolved")
            ));
            report.blocked.next_action = Some(super::next_action::NextAction {
                actor: super::next_action::Actor::Steward,
                action: "Re-read the exact queue entry and required result before deciding again; an unresolved intent remains reserved. Do not push while queued.".to_owned(),
                stop: false,
            });
            continue;
        }
        if let Some(Entry {
            verdict: Verdict::NeverStarted { missing, since },
            group_sha,
            ..
        }) = pass.entries.get(&report.number)
        {
            // Its own token: the scheduling loop maps `merge_group_stalled`
            // to a defect-fix dequeue, and a group whose workflows never
            // started says nothing against the head. Drain watch and the
            // release watchdog read this token as its own kind.
            report.blocked.blocked_on = format!("merge_group_never_started:{}", missing.join(","));
            report.blocked.since = since.map(|at| at.to_rfc3339());
            report.blocked.since_source = Some("merge_group_enqueued");
            report.blocked.blocked_detail = Some(format!(
                "no merge_group workflow run started on group {} and `{}` never reported; check runners and the workflow trigger and report what blocks them; the steward re-admits the same head",
                short(group_sha),
                missing.join(",")
            ));
            continue;
        }
        if let Some(Entry {
            verdict:
                Verdict::Failed {
                    failed,
                    since,
                    waits_on,
                },
            group_sha,
            ..
        }) = pass.entries.get(&report.number)
        {
            annotate_failed(
                pass.mode,
                report,
                failed,
                *since,
                waits_on.as_deref(),
                group_sha,
            );
            annotate_suspects(pass, report);
            continue;
        }
        let Some(entry) = pass.stalled(report.number) else {
            continue;
        };
        let Verdict::Stalled {
            missing,
            since,
            doomed,
        } = &entry.verdict
        else {
            continue;
        };
        report.blocked.blocked_on = format!("merge_group_stalled:{}", missing.join(","));
        report.blocked.since = since.map(|at| at.to_rfc3339());
        report.blocked.since_source = Some("merge_group_runs_completed");
        report.blocked.blocked_detail = Some(match doomed {
            Some(failed) => format!(
                "doomed: run {} ({}) concluded {} and never posted `{}` on group {}",
                failed.run_id,
                failed.workflow,
                failed.conclusion,
                failed.context,
                short(&entry.group_sha)
            ),
            None => format!(
                "every run on group {} completed and `{}` never reported",
                short(&entry.group_sha),
                missing.join(",")
            ),
        });
        // The row read `queued` ("nothing to do") before this pass found the
        // group can never finish.
        report.blocked.next_action = Some(leave_queue(
            pass.mode,
            doomed.is_some(),
            &format!(
                "The merge group {} can never finish: `{}` will never report.",
                short(&entry.group_sha),
                missing.join(",")
            ),
            "the failing workflow",
        ));
    }
}

/// Add what makes a failed entry a possible culprit to its row. The row keeps
/// its state and its actor.
fn annotate_suspects(pass: &StallPass, report: &mut PrReport) {
    for suspect in pass
        .possible_culprits
        .iter()
        .filter(|suspect| suspect.pr == report.number)
    {
        let detail = report.blocked.blocked_detail.get_or_insert_default();
        let _ = write!(detail, "; {}", suspect.describe());
        if let Some(next) = &mut report.blocked.next_action {
            next.action = format!(
                "Compare the failed jobs {} and {} of `{}`: #{} was built on this entry and failed at the same step. Do not push while queued.",
                suspect.job, suspect.next_job, suspect.context, suspect.next_pr
            );
        }
    }
}

/// The next action of a row whose group can never finish: who takes it out
/// of the queue in this mode, and never a push while it is queued (GitHub
/// refuses one with GH006).
fn leave_queue(
    mode: PoisonHold,
    doomed: bool,
    what: &str,
    fix: &str,
) -> super::next_action::NextAction {
    let (actor, how) = if doomed && mode == PoisonHold::On {
        (
            super::next_action::Actor::Steward,
            "The steward removes this entry from the queue on its next pass (`dequeue_doomed_groups = \"on\"`).",
        )
    } else {
        (
            super::next_action::Actor::Operator,
            "The steward only reports this here (it dequeues only a doomed group, under `dequeue_doomed_groups = \"on\"`): the entry leaves the queue when GitHub ejects its group or a reviewer posts a HOLD at this head.",
        )
    };
    super::next_action::NextAction {
        actor,
        action: format!(
            "{what} {how} Once it has left the queue, fix {fix} and push once; do not push while it is queued: GitHub refuses the push."
        ),
        stop: false,
    }
}

/// A row whose group head failed a required context. Doomed: the row reads
/// `merge_group_stalled:<context>` (the scheduling loop's stuck group).
/// Waiting on an entry ahead: the row keeps its token, and its next action
/// no longer says there is nothing to do.
fn annotate_failed(
    mode: PoisonHold,
    report: &mut PrReport,
    failed: &FailedProducer,
    since: Option<DateTime<Utc>>,
    waits_on: Option<&str>,
    group_sha: &str,
) {
    let url = failed
        .url
        .as_deref()
        .map_or_else(String::new, |url| format!(" ({url})"));
    if let Some(reason) = waits_on {
        report.blocked.blocked_detail = Some(format!(
            "merge group {} failed required `{}` ({}){url}; not blamed on this entry: {reason}",
            short(group_sha),
            failed.context,
            failed.conclusion
        ));
        let action = if reason.contains("ahead") {
            format!(
                "The merge group {} failed `{}`; {reason}. Re-read that entry and this group before acting. Do not push while queued.",
                short(group_sha),
                failed.context
            )
        } else {
            format!(
                "The merge group {} failed `{}`; {reason}. Re-read the required result and queue state before acting. Do not push while queued.",
                short(group_sha),
                failed.context
            )
        };
        report.blocked.next_action = Some(super::next_action::NextAction {
            actor: super::next_action::Actor::Steward,
            action,
            stop: false,
        });
        return;
    }
    // A doomed entry the act held back this pass (the per-context cap, or a
    // host autonomy clamp) is not dequeued: it reads its own token, the loop
    // keeps it queued, and GitHub's ejection removes it.
    let held = report.mutation.as_deref().and_then(|mutation| {
        mutation.split(',').find_map(|part| {
            if part.starts_with("doomed_group_capped:") {
                Some(format!(
                    "capped: a `{}` reported-failure dequeue or unresolved dispatch reserves this repository's {REPORTED_FAILURE_WINDOW_MINUTES}-minute window",
                    failed.context
                ))
            } else if part.starts_with("would_dequeue_doomed_group:")
                && part.ends_with(":autonomy_clamp")
            {
                Some("held: a host autonomy clamp stops the steward's dequeue".to_owned())
            } else {
                None
            }
        })
    });
    if let Some(why) = held {
        report.blocked.blocked_on = format!("merge_group_failed:{}", failed.context);
        report.blocked.since = since.map(|at| at.to_rfc3339());
        report.blocked.since_source = Some("merge_group_context_failed");
        report.blocked.blocked_detail = Some(format!(
            "doomed: required `{}` concluded {} on group {}{url}; {why}",
            failed.context,
            failed.conclusion,
            short(group_sha)
        ));
        report.blocked.next_action = Some(super::next_action::NextAction {
            actor: super::next_action::Actor::Operator,
            action: format!(
                "The merge group {} failed the required check `{}` and can never merge, but the steward does not dequeue it ({why}); left to GitHub's ejection or a reviewer HOLD at this head. Do not push while it is queued: GitHub refuses the push.",
                short(group_sha),
                failed.context
            ),
            stop: false,
        });
        return;
    }
    // Only under `on` is the row the scheduling loop's stuck group (whose act
    // is the defect-fix dequeue); otherwise it reads its own token and the
    // loop keeps it queued.
    report.blocked.blocked_on = if mode == PoisonHold::On {
        format!("merge_group_stalled:{}", failed.context)
    } else {
        format!("merge_group_failed:{}", failed.context)
    };
    report.blocked.since = since.map(|at| at.to_rfc3339());
    report.blocked.since_source = Some("merge_group_context_failed");
    report.blocked.blocked_detail = Some(format!(
        "doomed: required `{}` concluded {} on group {}{url} and every entry ahead passed it",
        failed.context,
        failed.conclusion,
        short(group_sha)
    ));
    report.blocked.next_action = Some(leave_queue(
        mode,
        true,
        &format!(
            "The merge group {} failed the required check `{}` and every entry ahead passed it, so this entry can never merge.",
            short(group_sha),
            failed.context
        ),
        &format!("`{}` against the current base", failed.context),
    ));
}

/// One dequeue decision, kept so it happens once per (PR, group head).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Receipt {
    /// RFC 3339.
    pub(super) at: String,
    /// The local dequeue transport had returned by this time (RFC 3339).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) dispatch_completed_at: Option<String>,
    /// `intent` (saved before the dequeue), `void_pending` (refused with
    /// provisional cleanup due), `dequeued`,
    /// `refused: ...` or `failed: ...`.
    pub(super) outcome: String,
    /// Whether the comment was posted.
    #[serde(default)]
    pub(super) commented: bool,
    /// The exact comment for a dequeue (context, failed run, conclusion),
    /// kept so a retry posts the same detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) comment: Option<String>,
    /// The required context, for the per-context window
    /// ([`REPORTED_FAILURE_WINDOW_MINUTES`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) context: Option<String>,
    /// The context reported a failing conclusion (not a missing context).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) reported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) intent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) entry_id: Option<String>,
}

/// The unresolved dispatch or recent confirmed dequeue for this context.
fn recent_reported_dequeue<'a>(
    ledger: &'a StewardLedger,
    repo: &str,
    context: &str,
    now: DateTime<Utc>,
) -> Option<(&'a String, &'a Receipt)> {
    let prefix = format!("{}#", repo.to_ascii_lowercase());
    ledger.doomed_dequeues.iter().find(|(key, receipt)| {
        key.starts_with(&prefix)
            && receipt.reported
            && receipt.context.as_deref() == Some(context)
            && (matches!(receipt.outcome.as_str(), "intent" | "void_pending")
                || (receipt.outcome == "dequeued"
                    && DateTime::parse_from_rfc3339(&receipt.at).is_ok_and(|at| {
                        now - at.with_timezone(&Utc)
                            < chrono::Duration::minutes(REPORTED_FAILURE_WINDOW_MINUTES)
                    })))
    })
}

/// Read the failing context and every entry ahead again, right before the
/// act, and judge once more: `None` when the group is still doomed, else why
/// not. A re-run that passed, or is still going, since the pass read the
/// group refuses the act.
fn rejudge(
    acts: &dyn Acts,
    entry: &Entry,
    failed: &FailedProducer,
    entry_id: &str,
) -> Option<String> {
    let rule = RequiredCheck {
        context: failed.context.clone(),
        app_id: failed.app_id,
    };
    let own = match acts.read_results(&entry.group_sha) {
        Ok(own) => own,
        Err(error) => return Some(format!("group re-read failed: {error}")),
    };
    let mut ahead_results = Vec::new();
    for ahead in &entry.ahead {
        ahead_results.push((ahead.pr, acts.read_results(&ahead.group_sha).ok()));
    }
    let ahead = ahead_results
        .iter()
        .map(|(pr, results)| Ahead {
            pr: *pr,
            results: results.as_deref(),
        })
        .collect::<Vec<_>>();
    match judge_failed(&own, std::slice::from_ref(&rule), Some(&ahead)) {
        // The same failing result the pass judged: a newer failing re-run is
        // a different result, judged by a later pass, not acted on here.
        Some(Verdict::Failed {
            waits_on: None,
            failed: now,
            ..
        }) if now.run_id == failed.run_id
            && now.status == failed.status
            && now.conclusion == failed.conclusion =>
        {
            (!acts.queue_prefix_matches(entry, entry_id))
                .then(|| "queue entries changed or could not be read".to_owned())
        }
        Some(Verdict::Failed {
            waits_on: None,
            failed: now,
            ..
        }) => Some(format!(
            "the failing `{}` result changed from {} ({}) to {} ({})",
            failed.context, failed.run_id, failed.conclusion, now.run_id, now.conclusion
        )),
        Some(Verdict::Failed {
            waits_on: Some(why),
            ..
        }) => Some(why),
        _ => Some(format!("`{}` no longer reads failed", failed.context)),
    }
}

/// The ledger key for one decision.
pub(super) fn receipt_key(repo: &str, pr: u64, group_sha: &str) -> String {
    format!(
        "{}#{pr}@{}",
        repo.to_ascii_lowercase(),
        group_sha.to_ascii_lowercase()
    )
}

/// The comment posted on a dequeued pull request.
pub(super) fn comment_body(entry: &Entry, failed: &FailedProducer) -> String {
    if failed.reported {
        return format!(
            "Shipyard removed this pull request from the merge queue (`{DEQUEUE_AUDIT}`): its merge group `{group}` can never merge.\n\n\
The required check `{context}` concluded `{conclusion}` on the group{url}, and it passed on the group of every entry ahead of this one, so the failure comes from this pull request combined with the base. Its other runs would have held runners until they finished, and the entry would have blocked every entry behind it.\n\n\
Nothing else changed: the pull request is still open and its head `{head}` is unchanged. Fix `{context}` against the current base and push; the new head is admitted again as usual.",
            group = short(&entry.group_sha),
            context = failed.context,
            conclusion = failed.conclusion,
            url = failed
                .url
                .as_deref()
                .map_or_else(String::new, |url| format!(" ({url})")),
            head = short(&entry.pr_head),
        );
    }
    format!(
        "Shipyard removed this pull request from the merge queue (`{DEQUEUE_AUDIT}`): its merge group `{group}` can never finish.\n\n\
The required context `{context}` was never reported on the group, and the workflow that produces it, `{workflow}`, concluded `{conclusion}`{url}. Every other run on the group had completed, so the entry would have waited until the ruleset's check timeout and blocked every entry behind it.\n\n\
Nothing else changed: the pull request is still open and its head `{head}` is unchanged. Fix the failing workflow (or re-run it) and the pull request is admitted again as usual.",
        group = short(&entry.group_sha),
        context = failed.context,
        workflow = failed.workflow,
        conclusion = failed.conclusion,
        url = failed
            .url
            .as_deref()
            .map_or_else(String::new, |url| format!(" ({url})")),
        head = short(&entry.pr_head),
    )
}

pub(super) struct DequeueTarget<'a> {
    pub(super) entry_id: &'a str,
    pub(super) entry: &'a Entry,
    pub(super) failed: &'a FailedProducer,
    observed_required: &'a [RequiredCheck],
    producers: &'a BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub(super) enum DequeueError {
    Refused(String),
    RefusedWithRemoval(String),
    Ambiguous {
        error: String,
        dispatch_completed_at: Option<DateTime<Utc>>,
    },
}

/// The acts the dequeue needs, kept apart so the decision is testable.
pub(super) trait Acts {
    /// Re-read the PR head and the queue entry's stable ID and group head.
    fn reread(&self, pr: &ObservedPr) -> Result<(String, Option<(String, String)>), String>;
    /// Dequeue under the mutation guard, with the audit; `reason` is the
    /// queue-removals ledger note. `Ok(Some(..))`
    /// when the dequeue landed but something after it (the audit) failed.
    fn dequeue(
        &self,
        pr: &ObservedPr,
        target: DequeueTarget<'_>,
        reason: &str,
        intent_id: &str,
        ledger: &mut StewardLedger,
    ) -> Result<Option<String>, DequeueError>;
    fn void_removal(&self, _pr: &ObservedPr, _intent_id: &str) -> Result<(), String> {
        Err("no removal ledger path".to_owned())
    }
    fn confirm_removal(&self, _pr: &ObservedPr, _intent_id: &str) -> Result<(), String> {
        Ok(())
    }
    /// Post the comment.
    fn comment(&self, pr: u64, body: &str) -> Result<(), String>;
    /// Why a host autonomy clamp, re-read now, stops the dequeue.
    fn clamped(&self) -> Option<String> {
        None
    }
    fn read_dequeue_policy(&self) -> Result<(Option<String>, Vec<RequiredCheck>), String> {
        Err("no policy reader".to_owned())
    }
    /// Read a group head's check runs and statuses again ([`read_results`]).
    fn read_results(&self, _sha: &str) -> Result<Vec<ContextResult>, String> {
        Err("no reader".to_owned())
    }
    fn read_group(&self, _sha: &str, _required: &[RequiredCheck]) -> Result<GroupFacts, String> {
        Err("no group reader".to_owned())
    }
    fn read_workflows(&self, _sha: &str) -> Result<Vec<Value>, String> {
        Err("no workflow reader".to_owned())
    }
    fn queue_prefix_matches(&self, _entry: &Entry, _entry_id: &str) -> bool {
        false
    }
    fn save(&self, _ledger: &StewardLedger) -> Result<(), String> {
        Err("no ledger path".to_owned())
    }
}

/// Decide and, under `on`, dequeue a doomed entry. `None` when the act does
/// not apply to `pr` (so the pass evaluates it as usual).
#[allow(clippy::too_many_arguments, clippy::too_many_lines)] // One entry's facts, the mode and its one actor, decided in order.
pub(super) fn decide(
    pass: &StallPass,
    apply: bool,
    repo: &str,
    pr: &ObservedPr,
    decision: &StewardDecision,
    ledger: &mut StewardLedger,
    acts: &dyn Acts,
    now: DateTime<Utc>,
) -> Option<PrReport> {
    if !matches!(decision, StewardDecision::Queued { .. }) || pass.mode == PoisonHold::Off {
        return None;
    }
    let (entry, failed) = pass.doomed(pr.fact.number)?;
    let report = |mutation: Option<String>, error: Option<String>| PrReport {
        number: pr.fact.number,
        head_sha: pr.fact.head_sha.clone(),
        decision: decision.clone(),
        mutation,
        error,
        blocked: super::blocked_on::Stall::default(),
        required_checks: Vec::new(),
    };
    let key = receipt_key(repo, pr.fact.number, &entry.group_sha);
    // A saved intent needs its own live timeline reconciliation.
    let resumed = ledger
        .doomed_dequeues
        .get(&key)
        .is_some_and(|done| matches!(done.outcome.as_str(), "intent" | "void_pending"));
    if resumed {
        return Some(not_dequeued_report(
            pr,
            decision,
            failed,
            entry,
            "saved dequeue intent awaits timeline reconciliation",
        ));
    }
    if let Some(done) = ledger.doomed_dequeues.get(&key)
        && !done.outcome.starts_with("failed")
    {
        if done.outcome == "dequeued" {
            let same_entry = done.entry_id.as_deref().is_some_and(|id| {
                done.head
                    .as_ref()
                    .is_some_and(|head| head.eq_ignore_ascii_case(&entry.pr_head))
                    && matches_guarded_entry(
                        &acts.reread(pr),
                        &entry.pr_head,
                        (id, &entry.group_sha),
                    )
            });
            if !same_entry {
                return Some(not_dequeued_report(
                    pr,
                    decision,
                    failed,
                    entry,
                    "saved dequeue receipt does not identify the current queue entry",
                ));
            }
            return Some(report(
                Some(format!(
                    "doomed_group_dequeued:{}:{}",
                    done.context.as_deref().unwrap_or(&failed.context),
                    short(&entry.group_sha)
                )),
                None,
            ));
        }
        return Some(report(
            Some(format!("doomed_group_already_decided:{}", done.outcome)),
            None,
        ));
    }
    // A reservation for one context does not cap another context on this entry.
    let Some(failed_candidate) = pass.failures(entry, failed).find(|candidate| {
        !candidate.reported
            || recent_reported_dequeue(ledger, repo, &candidate.context, now).is_none()
    }) else {
        return Some(report(
            Some(format!(
                "doomed_group_capped:{}:{}",
                failed.context,
                short(&entry.group_sha)
            )),
            None,
        ));
    };
    let failed = failed_candidate;
    if pass.mode != PoisonHold::On || !apply {
        return Some(report(
            Some(format!(
                "would_dequeue_doomed_group:{}:{}",
                failed.context,
                short(&entry.group_sha)
            )),
            None,
        ));
    }
    // A clamp written since the pass started stops the dequeue; nothing is
    // recorded, so a later pass decides again.
    if acts.clamped().is_some() {
        return Some(report(
            Some(format!(
                "would_dequeue_doomed_group:{}:{}:autonomy_clamp",
                failed.context,
                short(&entry.group_sha)
            )),
            None,
        ));
    }
    let not_dequeued = |why: String| {
        Some(report(
            Some(format!(
                "doomed_group_not_dequeued:{}:{}",
                failed.context,
                short(&entry.group_sha)
            )),
            Some(why),
        ))
    };
    // Bound to the exact PR head and group head this pass judged.
    let reread = acts.reread(pr);
    let (outcome, error) = match reread {
        Err(error) => (format!("failed: re-read: {error}"), Some(error)),
        Ok((head, _)) if !head.eq_ignore_ascii_case(&entry.pr_head) => {
            (format!("refused: head moved to {}", short(&head)), None)
        }
        Ok((_, ref live))
            if !live
                .as_ref()
                .is_some_and(|(_, group)| group.eq_ignore_ascii_case(&entry.group_sha)) =>
        {
            (
                format!(
                    "refused: merge group is now {}",
                    live.as_ref().map_or("absent", |(_, group)| short(group))
                ),
                None,
            )
        }
        Ok((_, Some((entry_id, _)))) => {
            // A reported failure is read again: a re-run since the pass read
            // the group, or an entry ahead that changed, refuses the act and
            // records nothing, so a later pass decides again.
            if failed.reported
                && let Some(why) = rejudge(acts, entry, failed, &entry_id)
            {
                return not_dequeued(format!("re-read before the dequeue: {why}"));
            }
            // Write-ahead (contract A1): the intent is saved before the
            // dequeue, so a pass that stops after it settles it next time.
            let intent_id = format!("{key}:{}", now.timestamp_nanos_opt().unwrap_or_default());
            ledger.doomed_dequeues.insert(
                key.clone(),
                Receipt {
                    at: now.to_rfc3339(),
                    dispatch_completed_at: None,
                    outcome: "intent".to_owned(),
                    commented: false,
                    comment: Some(comment_body(entry, failed)),
                    context: Some(failed.context.clone()),
                    reported: failed.reported,
                    head: Some(entry.pr_head.clone()),
                    intent_id: Some(intent_id.clone()),
                    entry_id: Some(entry_id.clone()),
                },
            );
            if let Err(save) = acts.save(ledger) {
                ledger.doomed_dequeues.remove(&key);
                return not_dequeued(format!("intent not saved, nothing dequeued: {save}"));
            }
            match acts.dequeue(
                pr,
                DequeueTarget {
                    entry_id: &entry_id,
                    entry,
                    failed,
                    observed_required: &pass.observed_required,
                    producers: &pass.producers,
                },
                removal_reason(failed),
                &intent_id,
                ledger,
            ) {
                Ok(warning) => ("dequeued".to_owned(), warning),
                Err(DequeueError::Ambiguous {
                    mut error,
                    dispatch_completed_at,
                }) => {
                    if let Some(completed) = dispatch_completed_at
                        && let Err(save) = save_dispatch_completion(acts, ledger, &key, completed)
                    {
                        let _ = write!(error, "; dispatch completion not saved: {save}");
                    }
                    return not_dequeued(error);
                }
                Err(refusal) => {
                    let (error, pending_void) = match refusal {
                        DequeueError::Refused(error) => (error, false),
                        DequeueError::RefusedWithRemoval(error) => match acts
                            .void_removal(pr, &intent_id)
                        {
                            Ok(()) => (error, false),
                            Err(void) => (
                                format!("{error}; provisional removal could not be voided: {void}"),
                                true,
                            ),
                        },
                        DequeueError::Ambiguous { .. } => {
                            unreachable!("ambiguous dequeue handled above")
                        }
                    };
                    let receipt = ledger.doomed_dequeues.get_mut(&key).expect("saved intent");
                    receipt.outcome = if pending_void {
                        "void_pending".to_owned()
                    } else {
                        "failed: dequeue refused before dispatch".to_owned()
                    };
                    if let Err(save) = acts.save(ledger) {
                        "intent".clone_into(
                            &mut ledger
                                .doomed_dequeues
                                .get_mut(&key)
                                .expect("saved intent")
                                .outcome,
                        );
                        return not_dequeued(format!("{error}; refusal not saved: {save}"));
                    }
                    return not_dequeued(error);
                }
            }
        }
        Ok((_, None)) => ("refused: merge group is now absent".to_owned(), None),
    };
    let body = comment_body(entry, failed);
    let mut receipt = Receipt {
        at: ledger
            .doomed_dequeues
            .get(&key)
            .filter(|done| done.outcome == "intent")
            .map_or_else(|| now.to_rfc3339(), |done| done.at.clone()),
        dispatch_completed_at: None,
        outcome: outcome.clone(),
        commented: false,
        comment: (outcome == "dequeued").then(|| body.clone()),
        context: Some(failed.context.clone()),
        reported: failed.reported,
        head: Some(entry.pr_head.clone()),
        intent_id: ledger
            .doomed_dequeues
            .get(&key)
            .and_then(|done| done.intent_id.clone()),
        entry_id: ledger
            .doomed_dequeues
            .get(&key)
            .and_then(|done| done.entry_id.clone()),
    };
    let mut error = error;
    if outcome == "dequeued" {
        let intent = ledger.doomed_dequeues.insert(key.clone(), receipt.clone());
        if let Err(save) = acts.save(ledger) {
            if let Some(intent) = intent {
                ledger.doomed_dequeues.insert(key, intent);
            }
            return not_dequeued(format!(
                "dequeue accepted, but its receipt could not be saved: {save}"
            ));
        }
        if let Some(intent_id) = receipt.intent_id.as_deref()
            && let Err(publish) = acts.confirm_removal(pr, intent_id)
        {
            let line = format!(
                "dequeued; confirmation could not be published (retried next pass): {publish}"
            );
            error = Some(error.map_or(line.clone(), |earlier| format!("{earlier}; {line}")));
        }
        match acts.comment(pr.fact.number, &body) {
            Ok(()) => receipt.commented = true,
            Err(comment_error) => {
                let line =
                    format!("dequeued; comment not posted (retried next pass): {comment_error}");
                error = Some(error.map_or(line.clone(), |earlier| format!("{earlier}; {line}")));
            }
        }
    }
    ledger.doomed_dequeues.insert(key, receipt);
    Some(report(
        Some(format!(
            "doomed_group_{}:{}:{}",
            if outcome == "dequeued" {
                "dequeued"
            } else {
                "not_dequeued"
            },
            failed.context,
            short(&entry.group_sha)
        )),
        error.or_else(|| (outcome != "dequeued").then_some(outcome)),
    ))
}

fn not_dequeued_report(
    pr: &ObservedPr,
    decision: &StewardDecision,
    failed: &FailedProducer,
    entry: &Entry,
    why: &str,
) -> PrReport {
    PrReport {
        number: pr.fact.number,
        head_sha: pr.fact.head_sha.clone(),
        decision: decision.clone(),
        mutation: Some(format!(
            "doomed_group_not_dequeued:{}:{}",
            failed.context,
            short(&entry.group_sha)
        )),
        error: Some(why.to_owned()),
        blocked: super::blocked_on::Stall::default(),
        required_checks: Vec::new(),
    }
}

/// The queue-removals ledger note for a doomed dequeue, which the repair
/// lane reads in `defect_fix_removed` details.
pub(super) fn removal_reason(failed: &FailedProducer) -> &'static str {
    if failed.reported {
        "merge group can never merge: a required context concluded failing and every entry ahead passed it"
    } else {
        "merge group can never finish: a required context's producing run failed"
    }
}

fn save_dispatch_completion(
    acts: &dyn Acts,
    ledger: &mut StewardLedger,
    key: &str,
    completed: DateTime<Utc>,
) -> Result<(), String> {
    let receipt = ledger.doomed_dequeues.get_mut(key).expect("saved intent");
    receipt.dispatch_completed_at = Some(completed.to_rfc3339());
    if let Err(error) = acts.save(ledger) {
        ledger
            .doomed_dequeues
            .get_mut(key)
            .expect("saved intent")
            .dispatch_completed_at = None;
        return Err(error);
    }
    Ok(())
}

/// Reconcile a saved intent against a bounded live timeline read. An old
/// receipt without a head or correlation stays pending for manual recovery.
pub(super) fn settle_intents(
    ledger: &mut StewardLedger,
    observation: &RepoObservation,
    read: &dyn Fn(u64) -> Result<Value, String>,
    removals: &super::defect_fix_removals::Reading,
    void: &dyn Fn(u64, &str, &str) -> Result<(), String>,
    now: DateTime<Utc>,
) -> Vec<String> {
    if !observation.merge_queue {
        return Vec::new();
    }
    let prefix = format!("{}#", observation.repo.to_ascii_lowercase());
    let mut lines = Vec::new();
    for (key, receipt) in ledger.doomed_dequeues.iter_mut().filter(|(key, receipt)| {
        key.starts_with(&prefix) && matches!(receipt.outcome.as_str(), "intent" | "void_pending")
    }) {
        let Some(pr) = key
            .strip_prefix(&prefix)
            .and_then(|rest| rest.split_once('@'))
            .and_then(|(pr, _)| pr.parse::<u64>().ok())
        else {
            continue;
        };
        let (Some(head), Some(intent_id), Some(entry_id)) = (
            receipt.head.as_deref(),
            receipt.intent_id.as_deref(),
            receipt.entry_id.as_deref(),
        ) else {
            lines.push(format!(
                "merge-group-stalled #{pr}: saved intent lacks exact recovery identity"
            ));
            continue;
        };
        if removals.has_void(&observation.repo, pr, head, intent_id) {
            "failed: correlated removal voided".clone_into(&mut receipt.outcome);
            lines.push(format!(
                "merge-group-stalled #{pr}: saved removal void reconciled"
            ));
            continue;
        }
        if receipt.outcome == "void_pending" {
            match void(pr, head, intent_id) {
                Ok(()) => {
                    "failed: dequeue refused before dispatch".clone_into(&mut receipt.outcome);
                }
                Err(error) => lines.push(format!(
                    "merge-group-stalled #{pr}: provisional removal could not be voided: {error}"
                )),
            }
            continue;
        }
        let queue = match read(pr) {
            Ok(queue) => queue,
            Err(error) => {
                lines.push(format!(
                    "merge-group-stalled #{pr}: intent pending, queue read failed: {error}"
                ));
                continue;
            }
        };
        let result = classify_intent(&queue, head, entry_id, receipt, now);
        match result {
            IntentEvidence::Survived => match void(pr, head, intent_id) {
                Ok(()) => {
                    "failed: exact entry survived dequeue".clone_into(&mut receipt.outcome);
                    lines.push(format!("merge-group-stalled #{pr}: exact entry survived; provisional removal voided"));
                }
                Err(error) => lines.push(format!("merge-group-stalled #{pr}: intent pending, provisional removal could not be voided: {error}")),
            },
            IntentEvidence::Unknown(why) => lines.push(format!("merge-group-stalled #{pr}: intent pending: {why}")),
        }
    }
    lines
}

enum IntentEvidence {
    Survived,
    Unknown(String),
}

fn classify_intent(
    queue: &Value,
    head: &str,
    entry_id: &str,
    receipt: &Receipt,
    now: DateTime<Utc>,
) -> IntentEvidence {
    let Some(pr) = queue.pointer("/data/repository/pullRequest") else {
        return IntentEvidence::Unknown("pull request missing from queue read".to_owned());
    };
    if queue.get("errors").is_some() {
        return IntentEvidence::Unknown("queue read has errors".to_owned());
    }
    let Some(_nodes) = pr.pointer("/timelineItems/nodes").and_then(Value::as_array) else {
        return IntentEvidence::Unknown("removal timeline unreadable".to_owned());
    };
    let Some(truncated) = pr
        .pointer("/timelineItems/pageInfo/hasPreviousPage")
        .and_then(Value::as_bool)
    else {
        return IntentEvidence::Unknown("removal timeline completeness unreadable".to_owned());
    };
    let Some(prepared) = DateTime::parse_from_rfc3339(&receipt.at)
        .ok()
        .map(|at| at.with_timezone(&Utc))
    else {
        return IntentEvidence::Unknown("intent timestamp unreadable".to_owned());
    };
    // The shared App also performs independent removals. Its actor, group,
    // head and timestamp do not identify this dispatch or its queue entry.
    if truncated {
        return IntentEvidence::Unknown("removal timeline is truncated".to_owned());
    }
    if !pr
        .get("headRefOid")
        .and_then(Value::as_str)
        .is_some_and(|oid| oid.eq_ignore_ascii_case(head))
    {
        return IntentEvidence::Unknown("PR head changed without a matching removal".to_owned());
    }
    let queued = pr.get("isInMergeQueue").and_then(Value::as_bool);
    let current = pr.pointer("/mergeQueueEntry/id").and_then(Value::as_str);
    let Some(completed) = receipt
        .dispatch_completed_at
        .as_deref()
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc))
        .filter(|completed| *completed >= prepared && *completed <= now)
    else {
        return IntentEvidence::Unknown("dispatch completion time is unknown".to_owned());
    };
    if queued == Some(true)
        && current == Some(entry_id)
        && now - completed >= chrono::Duration::seconds(30)
    {
        IntentEvidence::Survived
    } else {
        IntentEvidence::Unknown(
            "no matching removal; current queue state does not prove the exact entry survived"
                .to_owned(),
        )
    }
}

/// Retry the comment of a dequeue whose comment failed, once per pass, with
/// the exact text recorded at the dequeue.
/// Returns report lines.
pub(super) fn retry_comments(
    ledger: &mut StewardLedger,
    repo: &str,
    comment: &dyn Fn(u64, &str) -> Result<(), String>,
) -> Vec<String> {
    let prefix = format!("{}#", repo.to_ascii_lowercase());
    let mut lines = Vec::new();
    for (key, receipt) in ledger.doomed_dequeues.iter_mut().filter(|(key, receipt)| {
        key.starts_with(&prefix) && receipt.outcome == "dequeued" && !receipt.commented
    }) {
        let Some(pr) = key
            .strip_prefix(&prefix)
            .and_then(|rest| rest.split_once('@'))
            .and_then(|(pr, _)| pr.parse::<u64>().ok())
        else {
            continue;
        };
        // The exact comment recorded at the dequeue; without it nothing is
        // posted, never a comment missing the context and the run.
        let Some(body) = receipt.comment.clone() else {
            lines.push(format!(
                "merge-group-stalled #{pr}: comment not posted and its text was not recorded; not retried"
            ));
            continue;
        };
        match comment(pr, &body) {
            Ok(()) => {
                receipt.commented = true;
                lines.push(format!(
                    "merge-group-stalled #{pr}: comment posted on retry"
                ));
            }
            Err(error) => lines.push(format!(
                "merge-group-stalled #{pr}: comment still not posted: {error}"
            )),
        }
    }
    lines
}

/// No acts: a pass without mutation control decides, never acts.
pub(super) struct NoActs;

impl Acts for NoActs {
    fn reread(&self, _pr: &ObservedPr) -> Result<(String, Option<(String, String)>), String> {
        Err("no mutation control".to_owned())
    }
    fn dequeue(
        &self,
        _pr: &ObservedPr,
        _target: DequeueTarget<'_>,
        _reason: &str,
        _intent_id: &str,
        _ledger: &mut StewardLedger,
    ) -> Result<Option<String>, DequeueError> {
        Err(DequeueError::Refused("no mutation control".to_owned()))
    }
    fn comment(&self, _pr: u64, _body: &str) -> Result<(), String> {
        Err("no mutation control".to_owned())
    }
}

pub(super) fn live_queue_group(node: &Value) -> Result<Option<String>, String> {
    match node.get("mergeQueueEntry") {
        Some(Value::Null) => Ok(None),
        Some(entry) => entry
            .pointer("/headCommit/oid")
            .and_then(Value::as_str)
            .filter(|oid| crate::object_id::is_full_object_id(oid))
            .map(|oid| Some(oid.to_owned()))
            .ok_or_else(|| "queued entry has no valid group head".to_owned()),
        None => Err("mergeQueueEntry missing from the reply".to_owned()),
    }
}

fn live_queue_entry(node: &Value) -> Result<Option<(String, String)>, String> {
    let Some(group) = live_queue_group(node)? else {
        return Ok(None);
    };
    let id = node
        .pointer("/mergeQueueEntry/id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "queued entry has no stable ID".to_owned())?;
    Ok(Some((id.to_owned(), group)))
}

pub(super) fn live_queue_identity(
    value: &Value,
) -> Result<(String, Option<(String, String)>), String> {
    if let Some(errors) = value.get("errors").filter(|errors| !errors.is_null()) {
        return Err(format!("queue re-read has GraphQL errors: {errors}"));
    }
    let node = value
        .pointer("/data/repository/pullRequest")
        .filter(|node| node.is_object())
        .ok_or_else(|| "pull request not in the answer".to_owned())?;
    let head = node
        .get("headRefOid")
        .and_then(Value::as_str)
        .filter(|oid| crate::object_id::is_full_object_id(oid))
        .ok_or_else(|| "no valid headRefOid".to_owned())?
        .to_owned();
    Ok((head, live_queue_entry(node)?))
}

type QueueRead = Result<(String, Option<(String, String)>), String>;

fn matches_guarded_entry(live: &QueueRead, head: &str, expected_entry: (&str, &str)) -> bool {
    live.as_ref().is_ok_and(|(current_head, entry)| {
        current_head.eq_ignore_ascii_case(head)
            && entry.as_ref().is_some_and(|(id, group)| {
                id == expected_entry.0 && group.eq_ignore_ascii_case(expected_entry.1)
            })
    })
}

pub(super) fn guarded_dequeue_refusal(
    acts: &dyn Acts,
    pr: &ObservedPr,
    target: &DequeueTarget<'_>,
    ledger: &StewardLedger,
    repo: &str,
) -> Option<String> {
    let live = acts.reread(pr);
    let expected = (target.entry_id, target.entry.group_sha.as_str());
    if !matches_guarded_entry(&live, &target.entry.pr_head, expected) {
        return Some(format!(
            "guarded queue identity changed or could not be read: {live:?}"
        ));
    }
    let prefix = format!("{}#{}@", repo.to_ascii_lowercase(), pr.fact.number);
    let current = receipt_key(repo, pr.fact.number, &target.entry.group_sha);
    if ledger.doomed_dequeues.iter().any(|(key, receipt)| {
        *key != current
            && key.starts_with(&prefix)
            && matches!(receipt.outcome.as_str(), "intent" | "void_pending")
    }) {
        // The dequeue mutation is issued by pull request, not by queue entry,
        // so a delayed request recorded for an earlier entry can still remove
        // this one; every unresolved intent of the pull request blocks.
        return Some(
            "saved dequeue intent awaits timeline reconciliation for this pull request".to_owned(),
        );
    }
    let (grouping, required) = match acts.read_dequeue_policy() {
        Ok(policy) => policy,
        Err(error) => return Some(format!("guarded policy read failed: {error}")),
    };
    if !required
        .iter()
        .any(|rule| rule.context == target.failed.context && rule.app_id == target.failed.app_id)
    {
        return Some(format!(
            "guarded required check binding changed for `{}`",
            target.failed.context
        ));
    }
    if !target.failed.reported
        && required.iter().collect::<BTreeSet<_>>()
            != target.observed_required.iter().collect::<BTreeSet<_>>()
    {
        return Some("guarded required check inventory changed for the absent context".to_owned());
    }
    if target.failed.reported
        && !grouping
            .as_deref()
            .is_some_and(|grouping| grouping.eq_ignore_ascii_case("ALLGREEN"))
    {
        return Some(format!(
            "guarded queue grouping is {grouping:?}, expected ALLGREEN"
        ));
    }
    if target.failed.reported {
        return rejudge(acts, target.entry, target.failed, target.entry_id)
            .map(|error| format!("guarded check re-read before the dequeue: {error}"));
    }
    let facts = match acts.read_group(&target.entry.group_sha, target.observed_required) {
        Ok(facts) => facts,
        Err(error) => return Some(format!("guarded group re-read failed: {error}")),
    };
    // GitHub keeps the workflow run ID across reruns.
    let Some(attempt) = target
        .failed
        .producer_run
        .as_deref()
        .filter(|run| run.id > 0 && run.suite_id.is_some() && run.attempt.is_some())
    else {
        return Some("guarded failed producer attempt could not be verified".to_owned());
    };
    if !matches!(
        judge(&facts, target.observed_required, target.producers, None, Utc::now()),
        Verdict::Stalled { doomed: Some(ref failed), .. } if failed == target.failed
    ) {
        return Some(format!(
            "guarded absent context or its failed producer changed or could not be verified for `{}`",
            target.failed.context
        ));
    }
    let workflows = match acts.read_workflows(&target.entry.group_sha) {
        Ok(workflows) => workflows,
        Err(error) => return Some(format!("guarded active workflow read failed: {error}")),
    };
    if workflows.iter().any(|run| {
        !run["status"]
            .as_str()
            .is_some_and(|status| status.eq_ignore_ascii_case("completed"))
    }) {
        return Some("guarded group still has an active workflow run".to_owned());
    }
    let group_runs = workflows
        .iter()
        .filter(|run| run["event"].as_str() == Some(CheckEvent::MergeGroup.as_str()))
        .map(group_run)
        .collect::<Result<Vec<_>, _>>();
    if !group_runs.is_ok_and(|runs| producer_failure_is_current(attempt, &runs)) {
        return Some("failed producer changed in the guarded workflow listing".to_owned());
    }
    // Entries ahead must still be the recorded prefix: if one left since the
    // pass, this entry may now be at the front, and a front entry is never
    // doomed.
    if !acts.queue_prefix_matches(target.entry, target.entry_id) {
        return Some("queue entries changed or could not be read".to_owned());
    }
    let live = acts.reread(pr);
    (!matches_guarded_entry(&live, &target.entry.pr_head, expected))
        .then(|| format!("final guarded queue identity changed or could not be read: {live:?}"))
}

pub(super) fn matches_prefix_target(
    entry: &Entry,
    expected_id: &str,
    live: Option<&(String, String)>,
) -> bool {
    live.is_some_and(|(id, head)| id == expected_id && head == &entry.pr_head)
}

/// The steward's GitHub acts.
pub(super) struct GitHubActs<'a, 'b> {
    pub(super) context: &'a MutationApplyContext<'b>,
}

pub(super) fn read_live_results(
    actions: &crate::cloud::GitHubActions,
    observation: &RepoObservation,
    sha: &str,
) -> Result<Vec<ContextResult>, String> {
    let actions = actions.clone().without_read_caches();
    read_results(
        &|argv| actions.run_gh(argv).map_err(|error| error.to_string()),
        &observation.repo,
        sha,
        &observation.required_checks,
    )
}

impl Acts for GitHubActs<'_, '_> {
    fn read_dequeue_policy(&self) -> Result<(Option<String>, Vec<RequiredCheck>), String> {
        let actions = self.context.actions.clone().without_read_caches();
        let observation = self.context.observation;
        let rules = super::observation::evaluated_branch_rules(
            &actions,
            &observation.repo,
            &observation.base,
        )?;
        let checks = super::observation::required_checks_with_evaluated_rules(
            &actions,
            &observation.repo,
            &observation.base,
            &rules,
        )?;
        Ok((super::observation::merge_queue_grouping(&rules), checks))
    }

    fn read_results(&self, sha: &str) -> Result<Vec<ContextResult>, String> {
        read_live_results(self.context.actions, self.context.observation, sha)
    }

    fn read_group(&self, sha: &str, required: &[RequiredCheck]) -> Result<GroupFacts, String> {
        let actions = self.context.actions.clone().without_read_caches();
        read_group(
            &|argv| actions.run_gh(argv).map_err(|error| error.to_string()),
            &self.context.observation.repo,
            sha,
            required,
        )
    }

    fn read_workflows(&self, sha: &str) -> Result<Vec<Value>, String> {
        let actions = self.context.actions.clone().without_read_caches();
        check_selector::workflow_runs_on_head(
            &|argv| actions.run_gh(argv).map_err(|error| error.to_string()),
            &self.context.observation.repo,
            sha,
        )
    }

    fn queue_prefix_matches(&self, entry: &Entry, entry_id: &str) -> bool {
        let observation = self.context.observation;
        let Ok(((true, positions, heads, _), identities)) =
            super::observation::merge_queue_snapshot_with_identity(
                &self.context.actions.clone().without_read_caches(),
                &observation.repo,
                &observation.base,
            )
        else {
            return false;
        };
        let matches = |pr, position, head: &String| {
            positions.get(&pr) == Some(&position) && heads.get(&pr) == Some(head)
        };
        let position = entry.ahead.len() as u64 + 1;
        matches(entry.pr, position, &entry.group_sha)
            && matches_prefix_target(entry, entry_id, identities.get(&entry.pr))
            && positions.values().filter(|p| **p <= position).count() == entry.ahead.len() + 1
            && (1..)
                .zip(&entry.ahead)
                .all(|(position, ahead)| matches(ahead.pr, position, &ahead.group_sha))
    }

    fn save(&self, ledger: &StewardLedger) -> Result<(), String> {
        super::save_ledger(self.context.ledger_path, ledger)
            .map_err(|error| error.message().to_owned())
    }

    fn clamped(&self) -> Option<String> {
        self.context
            .autonomy
            .and_then(super::autonomy_pass::Control::clamped_now)
    }

    fn reread(&self, pr: &ObservedPr) -> Result<(String, Option<(String, String)>), String> {
        let repo = &self.context.observation.repo;
        let (owner, name) = repo
            .split_once('/')
            .ok_or_else(|| format!("repository `{repo}` is not OWNER/REPO"))?;
        let query = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){headRefOid mergeQueueEntry{id headCommit{oid}}}}}";
        let raw = self
            .context
            .actions
            .clone()
            .without_read_caches()
            .run_gh(&[
                "api".to_owned(),
                "graphql".to_owned(),
                "-f".to_owned(),
                format!("query={query}"),
                "-f".to_owned(),
                format!("owner={owner}"),
                "-f".to_owned(),
                format!("name={name}"),
                "-F".to_owned(),
                format!("number={}", pr.fact.number),
            ])
            .map_err(|error| error.to_string())?;
        let value: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
        live_queue_identity(&value)
    }

    fn dequeue(
        &self,
        pr: &ObservedPr,
        target: DequeueTarget<'_>,
        reason: &str,
        intent_id: &str,
        ledger: &mut StewardLedger,
    ) -> Result<Option<String>, DequeueError> {
        let guard = super::acquire_pr_mutation_guard(
            self.context.mutation_control,
            self.context.observation,
            pr,
            "runner steward dequeue a merge group that can never finish",
        )
        .map_err(DequeueError::Refused)?;
        if pr.node_id.is_empty() {
            let mut refused = format!("PR #{} node ID unavailable", pr.fact.number);
            if let Err(audit) = guard.finish("doomed_group_dequeue_failed") {
                let _ = write!(refused, "; mutation audit also failed: {audit}");
            }
            return Err(DequeueError::Refused(refused));
        }
        // The provisional removal holds admission if the steward stops
        // before it can save the dequeue outcome.
        if let Err(error) = super::defect_fix_removals::append_intent(
            &super::defect_fix_removals::ledger_path(),
            &self.context.observation.repo,
            pr.fact.number,
            &pr.fact.head_sha,
            reason,
            Utc::now(),
            intent_id,
        ) {
            let refused = format!("queue-removals ledger not written, nothing dequeued: {error}");
            return Err(DequeueError::RefusedWithRemoval(
                match guard.finish("doomed_group_dequeue_failed") {
                    Ok(()) => refused,
                    Err(audit) => format!("{refused}; mutation audit also failed: {audit}"),
                },
            ));
        }
        if let Some(mut refused) =
            guarded_dequeue_refusal(self, pr, &target, ledger, &self.context.observation.repo)
        {
            if let Err(audit) = guard.finish("doomed_group_dequeue_failed") {
                let _ = write!(refused, "; mutation audit also failed: {audit}");
            }
            return Err(DequeueError::RefusedWithRemoval(refused));
        }
        let result = super::unapproved_admission::dequeue_with_receipt(
            self.context,
            pr,
            &pr.fact.head_sha,
            ledger,
            DEQUEUE_AUDIT,
            Some(target.entry_id),
        );
        let outcome = if result.is_ok() {
            "doomed_group_dequeued"
        } else {
            "doomed_group_dequeue_failed"
        };
        dequeue_dispatch_result(result, guard.finish(outcome))
    }

    fn confirm_removal(&self, pr: &ObservedPr, intent_id: &str) -> Result<(), String> {
        super::defect_fix_removals::append_confirmation(
            &super::defect_fix_removals::ledger_path(),
            &self.context.observation.repo,
            pr.fact.number,
            &pr.fact.head_sha,
            Utc::now(),
            intent_id,
        )
    }

    fn void_removal(&self, pr: &ObservedPr, intent_id: &str) -> Result<(), String> {
        super::defect_fix_removals::append_void_intent(
            &super::defect_fix_removals::ledger_path(),
            &self.context.observation.repo,
            pr.fact.number,
            &pr.fact.head_sha,
            "dequeue refused before dispatch",
            Utc::now(),
            intent_id,
        )
    }

    fn comment(&self, pr: u64, body: &str) -> Result<(), String> {
        post_comment(
            self.context.actions,
            &self.context.observation.repo,
            pr,
            body,
        )
    }
}

pub(super) fn dequeue_dispatch_result(
    result: Result<(), super::unapproved_admission::DequeueWriteError>,
    audit: Result<(), String>,
) -> Result<Option<String>, DequeueError> {
    use super::unapproved_admission::DequeueWriteError;
    let detail = |mut error: String| {
        if let Err(audit) = &audit {
            let _ = write!(error, "; mutation audit also failed: {audit}");
        }
        error
    };
    match result {
        Ok(()) => Ok(audit
            .err()
            .map(|audit| format!("dequeued, but the mutation audit failed: {audit}"))),
        Err(DequeueWriteError::BeforeSpawn(error)) => {
            Err(DequeueError::RefusedWithRemoval(detail(error)))
        }
        Err(DequeueWriteError::OutcomeUnknown {
            detail: error,
            transport_completed,
        }) => Err(DequeueError::Ambiguous {
            error: detail(error),
            // A transport that may still be running gives no bound on dispatch.
            dispatch_completed_at: transport_completed.then(Utc::now),
        }),
    }
}

/// Post one comment.
pub(super) fn post_comment(
    actions: &crate::cloud::GitHubActions,
    repo: &str,
    pr: u64,
    body: &str,
) -> Result<(), String> {
    actions
        .run_gh(&[
            "api".to_owned(),
            "--method".to_owned(),
            "POST".to_owned(),
            format!("repos/{repo}/issues/{pr}/comments"),
            "-f".to_owned(),
            format!("body={body}"),
        ])
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod safety_tests {
    use super::*;

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const GROUP: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn result(app: u64, id: u64, conclusion: &str) -> ContextResult {
        ContextResult {
            name: "required".to_owned(),
            app: Some(app),
            id,
            status: false,
            suite_id: None,
            completed: true,
            conclusion: Some(conclusion.to_owned()),
            at: None,
            reported_at: None,
            url: None,
        }
    }

    #[test]
    fn same_name_rule_from_another_app_cannot_clear_a_failed_entry() {
        let rules = [
            RequiredCheck {
                context: "required".to_owned(),
                app_id: Some(1),
            },
            RequiredCheck {
                context: "required".to_owned(),
                app_id: Some(2),
            },
        ];
        let ahead_results = [result(1, 1, "success"), result(2, 2, "failure")];
        let ahead = [Ahead {
            pr: 1,
            results: Some(&ahead_results),
        }];
        let verdict = judge_failed(&[result(2, 3, "failure")], &rules, Some(&ahead));
        assert!(
            matches!(
                &verdict,
                Some(Verdict::Failed {
                    waits_on: Some(_),
                    ..
                })
            ),
            "{verdict:?}"
        );
    }

    #[test]
    fn a_shared_app_manual_removal_cannot_confirm_an_ambiguous_dispatch() {
        let now = Utc::now();
        let queue = serde_json::json!({"data":{"repository":{"pullRequest":{
            "headRefOid":HEAD,"isInMergeQueue":false,"mergeQueueEntry":null,
            "timelineItems":{"pageInfo":{"hasPreviousPage":false},"nodes":[{
                "__typename":"RemovedFromMergeQueueEvent","reason":"manual",
                "actor":{"login":"shipyard-local[bot]"},"createdAt":now.to_rfc3339(),
                "beforeCommit":{"oid":GROUP,"parents":{"nodes":[{}, {"oid":HEAD}]}}
            }]}
        }}}});
        assert!(matches!(
            classify_intent(&queue, HEAD, "entry-a", &intent_receipt(now), now),
            IntentEvidence::Unknown(_)
        ));
    }

    fn intent_receipt(now: DateTime<Utc>) -> Receipt {
        Receipt {
            at: now.to_rfc3339(),
            dispatch_completed_at: None,
            outcome: "intent".to_owned(),
            commented: false,
            comment: None,
            context: Some("required".to_owned()),
            reported: true,
            head: Some(HEAD.to_owned()),
            intent_id: Some("intent-a".to_owned()),
            entry_id: Some("entry-a".to_owned()),
        }
    }

    #[test]
    fn an_unresolved_dispatch_reserves_the_context_window_after_restart() {
        let now = Utc::now();
        let mut ledger = StewardLedger::default();
        ledger
            .doomed_dequeues
            .insert(receipt_key("o/r", 1, GROUP), intent_receipt(now));
        let restarted: StewardLedger =
            serde_json::from_value(serde_json::to_value(&ledger).expect("save")).expect("restart");
        assert!(recent_reported_dequeue(&restarted, "o/r", "required", now).is_some());
        assert!(recent_reported_dequeue(&restarted, "o/r", "other", now).is_none());
    }

    #[test]
    fn newer_required_result_with_missing_id_refuses_the_read() {
        let reader = |argv: &[String]| -> Result<String, String> {
            let call = argv.join(" ");
            if call.contains("/check-runs") {
                Ok(serde_json::json!({"total_count":2,"check_runs":[
                    {"name":"required","app":{"id":2},"status":"completed","conclusion":"success"},
                    {"id":1,"name":"required","app":{"id":2},"status":"completed","conclusion":"failure"}
                ]}).to_string())
            } else if call.contains("/statuses") {
                Ok("[]".to_owned())
            } else {
                Err(call)
            }
        };
        assert!(read_results(&reader, "o/r", GROUP, &[]).is_err());
    }

    #[test]
    fn same_head_replaced_queue_entry_fails_guarded_identity() {
        let before = Ok((
            HEAD.to_owned(),
            Some(("entry-a".to_owned(), GROUP.to_owned())),
        ));
        let after = Ok((
            HEAD.to_owned(),
            Some(("entry-b".to_owned(), GROUP.to_owned())),
        ));
        assert!(matches_guarded_entry(&before, HEAD, ("entry-a", GROUP)));
        assert!(!matches_guarded_entry(&after, HEAD, ("entry-a", GROUP)));
    }
}
