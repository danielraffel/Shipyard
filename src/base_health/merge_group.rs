//! Base poison read from merge groups.
//!
//! A base can be broken in a way the default branch's own CI never shows: a
//! time-based check that starts failing on a date, or a required context that
//! only runs on `merge_group` events. Then every batch the queue forms fails
//! the same required context, each costs a full gate, and each ejects pull
//! requests that did nothing wrong. The main-branch detector
//! ([`super::read_latest`]) sees nothing, because nothing ran on the base.
//!
//! This module reads the merge groups themselves. A required context is
//! **poisoned** when it failed in at least [`MIN_STREAK`] consecutive merge
//! groups (newest first, skipping groups where the context produced no
//! verdict) and those groups carried different pull requests with none common
//! to all of them, so no single pull request riding along explains the
//! failure. The poison **clears** as soon as a newer merge group passes the
//! context: the streak is counted from the newest verdict, so one pass ends
//! it. A streak whose newest failure is older than [`super::MAX_SIGNAL_AGE`]
//! is reported as stale and not acted on, so a base the queue has stopped
//! testing is re-tested by the next admission rather than held forever.
//!
//! Decisions are made here from already-read facts ([`detect`]); [`read`]
//! is the GitHub adapter and stays bounded: at most [`GROUP_SAMPLE`] merge
//! groups, and it stops reading groups as soon as every required context has
//! passed in the newest group that reported it.
//!
//! A group's verdict is its own merge-group runs' verdict. A merged group's
//! head becomes the base tip, and a later `push` run on that same commit posts
//! a second check run under the same name. That run judges the base, not the
//! group: Vellum's `provenance-verify` deliberately fails on pushes to `main`
//! while its ledger-wide budget is over and passes on `merge_group`. So a
//! GitHub Actions check run counts only when its check suite belongs to a
//! `merge_group` workflow run for that head; a check run from any other run
//! on the commit, passing or failing, is no verdict for the group.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use crate::merge_steward::RequiredCheck;
use crate::validation_signals::GhReader;

/// Merge groups examined, newest first.
pub const GROUP_SAMPLE: usize = 6;
/// Consecutive failing merge groups that make a context poisoned.
pub const MIN_STREAK: usize = 2;
/// Merge-group workflow runs listed to find [`GROUP_SAMPLE`] distinct heads.
const RUN_LIST_PAGE: u32 = 40;
/// Merge-group workflow runs read per head to find its check suites.
const HEAD_RUN_PAGE: u32 = 100;
/// Check runs read per page of one head's listing.
const CHECK_RUN_PAGE: u32 = 100;
/// Pages of one head's check runs read before the read is called incomplete.
/// A merged head carries its push and default-branch runs too (175 rows on a
/// Vellum tip, 144 on a Pulp one), and its group's own runs are the oldest.
const MAX_CHECK_RUN_PAGES: u32 = 5;
/// GitHub Actions' integration id: its check runs belong to a workflow run,
/// which has an event.
const ACTIONS_APP_ID: u64 = crate::reviewer_receipt::SHARED_ACTIONS_APP_ID;

/// One required context's newest check on a merge-group head.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct GroupCheck {
    /// Check-run name, which is the required context.
    pub context: String,
    /// GitHub conclusion, lowercased; empty while the check runs.
    pub conclusion: String,
    /// Check-run id, for reading its annotations.
    pub check_id: Option<u64>,
    /// When the check completed.
    pub completed_at: Option<DateTime<Utc>>,
    /// The check's own output title, a fallback first error line.
    pub title: Option<String>,
}

/// One merge group: its head and the pull requests it carried.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MergeGroup {
    /// Merge-group head commit.
    pub head_sha: String,
    /// Pull requests in the group. At least the one GitHub names in the
    /// `gh-readonly-queue/<base>/pr-<n>-<sha>` branch.
    pub prs: BTreeSet<u64>,
    /// Checks on the head, one per context.
    pub checks: Vec<GroupCheck>,
}

/// How one check bears on a context's health.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Outcome {
    Pass,
    Fail,
    /// Running, cancelled, missing: says nothing about the base.
    NoVerdict,
}

fn outcome(check: Option<&GroupCheck>) -> Outcome {
    match check.map(|check| check.conclusion.as_str()) {
        Some("success" | "neutral" | "skipped") => Outcome::Pass,
        Some("failure" | "action_required" | "timed_out") => Outcome::Fail,
        _ => Outcome::NoVerdict,
    }
}

impl MergeGroup {
    fn check(&self, context: &str) -> Option<&GroupCheck> {
        self.checks.iter().find(|check| check.context == context)
    }
}

/// A merge group named in a poison finding.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct GroupRef {
    /// Merge-group head commit.
    pub head_sha: String,
    /// Pull requests it carried.
    pub prs: Vec<u64>,
}

/// One poisoned required context.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PoisonedContext {
    /// The required context that keeps failing.
    pub context: String,
    /// First line of its newest failure, when one could be read.
    pub first_error: Option<String>,
    /// The consecutive failing groups, newest first.
    pub groups: Vec<GroupRef>,
    /// When the newest failure completed.
    pub latest_failure_at: Option<DateTime<Utc>>,
    /// Check run of the newest failure.
    pub check_id: Option<u64>,
    /// Shadow only: whether every group in the streak failed with the same
    /// first error line (a stricter predicate under measurement; it changes
    /// no decision). `None` when it was not read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub same_first_error: Option<bool>,
}

/// What the merge groups say about the base.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MergeGroupHealth {
    /// At least one required context is poisoned.
    Poisoned {
        /// Every poisoned context, sorted by name.
        contexts: Vec<PoisonedContext>,
    },
    /// No required context is poisoned.
    Clear {
        /// Why, for a person.
        detail: String,
        /// The required contexts whose newest verdict in the sample is a
        /// pass: the only evidence that the base is healthy again for them.
        /// A stale streak or an empty sample passes nothing.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        passed: Vec<String>,
        /// For each context in `passed`, the pull requests of the newest
        /// group that passed it: what actually repaired the base, for
        /// scoring a fix pick. A group outside a failing streak is known by
        /// the one pull request its queue branch names.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        passed_by: BTreeMap<String, Vec<u64>>,
    },
    /// The merge groups could not be read. Callers keep their normal
    /// behaviour: an unread base is never treated as poisoned.
    Unknown {
        /// What failed.
        detail: String,
    },
}

impl MergeGroupHealth {
    /// The poisoned contexts, empty unless [`Self::Poisoned`].
    #[must_use]
    pub fn poisoned(&self) -> &[PoisonedContext] {
        match self {
            Self::Poisoned { contexts } => contexts,
            _ => &[],
        }
    }

    /// Names of the poisoned contexts.
    #[must_use]
    pub fn poisoned_contexts(&self) -> Vec<String> {
        self.poisoned()
            .iter()
            .map(|poison| poison.context.clone())
            .collect()
    }

    /// One line for a person.
    #[must_use]
    pub fn summary(&self) -> String {
        match self {
            Self::Poisoned { contexts } => contexts
                .iter()
                .map(|poison| {
                    format!(
                        "base poisoned: `{}` failed in {} consecutive merge groups{}",
                        poison.context,
                        poison.groups.len(),
                        poison
                            .first_error
                            .as_ref()
                            .map_or_else(String::new, |error| format!(": {error}"))
                    )
                })
                .collect::<Vec<_>>()
                .join("; "),
            Self::Clear { detail, .. } => format!("merge groups clear: {detail}"),
            Self::Unknown { detail } => format!("merge groups unread: {detail}"),
        }
    }
}

/// The newest consecutive failures of `context`, newest first, skipping
/// groups with no verdict and stopping at the first pass.
fn streak<'a>(groups: &'a [MergeGroup], context: &str) -> Vec<&'a MergeGroup> {
    let mut out = Vec::new();
    for group in groups {
        match outcome(group.check(context)) {
            Outcome::Pass => break,
            Outcome::Fail => out.push(group),
            Outcome::NoVerdict => {}
        }
    }
    out
}

/// Indices of the groups in any streak of [`MIN_STREAK`] or more: the only
/// groups whose pull-request sets the verdict needs, so the adapter reads
/// those and no others.
#[must_use]
pub fn groups_needing_members(groups: &[MergeGroup], required: &[String]) -> BTreeSet<usize> {
    let mut out = BTreeSet::new();
    for context in required {
        let failing = streak(groups, context);
        if failing.len() >= MIN_STREAK {
            for group in failing {
                if let Some(index) = groups
                    .iter()
                    .position(|candidate| candidate.head_sha == group.head_sha)
                {
                    out.insert(index);
                }
            }
        }
    }
    out
}

/// Judge the base from merge groups ordered newest first.
#[must_use]
pub fn detect(groups: &[MergeGroup], required: &[String], now: DateTime<Utc>) -> MergeGroupHealth {
    if groups.is_empty() {
        return MergeGroupHealth::Clear {
            detail: "no recent merge group".to_owned(),
            passed: Vec::new(),
            passed_by: BTreeMap::new(),
        };
    }
    let mut poisoned = Vec::new();
    let mut notes = Vec::new();
    let mut contexts = required.to_vec();
    contexts.sort();
    contexts.dedup();
    for context in &contexts {
        let failing = streak(groups, context);
        if failing.len() < MIN_STREAK {
            continue;
        }
        let distinct = failing
            .iter()
            .map(|group| &group.prs)
            .collect::<BTreeSet<_>>();
        let common = failing
            .iter()
            .skip(1)
            .fold(failing[0].prs.clone(), |common, group| {
                common.intersection(&group.prs).copied().collect()
            });
        if distinct.len() < 2 || !common.is_empty() {
            notes.push(format!(
                "`{context}` failed in {} groups that all carried PR {}",
                failing.len(),
                common
                    .iter()
                    .map(|pr| format!("#{pr}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            continue;
        }
        let newest = failing[0];
        let newest_check = newest.check(context);
        let latest_failure_at = newest_check.and_then(|check| check.completed_at);
        if latest_failure_at.is_some_and(|at| now - at > super::MAX_SIGNAL_AGE) {
            notes.push(format!(
                "`{context}` streak is stale (newest failure older than {} h)",
                super::MAX_SIGNAL_AGE.num_hours()
            ));
            continue;
        }
        poisoned.push(PoisonedContext {
            context: context.clone(),
            first_error: newest_check.and_then(|check| check.title.clone()),
            groups: failing
                .iter()
                .map(|group| GroupRef {
                    head_sha: group.head_sha.clone(),
                    prs: group.prs.iter().copied().collect(),
                })
                .collect(),
            latest_failure_at,
            check_id: newest_check.and_then(|check| check.check_id),
            same_first_error: None,
        });
    }
    if poisoned.is_empty() {
        let newest_verdict = |context: &str| {
            groups
                .iter()
                .find(|group| outcome(group.check(context)) != Outcome::NoVerdict)
                .filter(|group| outcome(group.check(context)) == Outcome::Pass)
        };
        let passed_by = contexts
            .iter()
            .filter_map(|context| {
                newest_verdict(context)
                    .map(|group| (context.clone(), group.prs.iter().copied().collect()))
            })
            .collect::<BTreeMap<_, _>>();
        MergeGroupHealth::Clear {
            detail: if notes.is_empty() {
                "no required context failed in two consecutive merge groups".to_owned()
            } else {
                notes.join("; ")
            },
            passed: passed_by.keys().cloned().collect(),
            passed_by,
        }
    } else {
        MergeGroupHealth::Poisoned { contexts: poisoned }
    }
}

/// Whether reading more groups can change the verdict: false once every
/// required context has passed in the newest group that reported it.
fn undecided(groups: &[MergeGroup], required: &[String]) -> bool {
    required.iter().any(|context| {
        groups
            .iter()
            .map(|group| outcome(group.check(context)))
            .find(|outcome| *outcome != Outcome::NoVerdict)
            != Some(Outcome::Pass)
    })
}

fn read_json(gh: &GhReader<'_>, path: &str) -> Result<Value, String> {
    let raw = gh(&["api".to_owned(), path.to_owned()])?;
    serde_json::from_str(&raw).map_err(|error| format!("malformed JSON from `{path}`: {error}"))
}

fn parse_time(value: Option<&Value>) -> Option<DateTime<Utc>> {
    value
        .and_then(Value::as_str)
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|time| time.with_timezone(&Utc))
}

/// The stricter predicate under shadow measurement: every failing group in
/// the streak carries a readable first error line, and they are all equal.
#[must_use]
pub fn same_first_error(errors: &[Option<String>]) -> bool {
    let Some(Some(first)) = errors.first() else {
        return false;
    };
    errors.len() >= MIN_STREAK && errors.iter().all(|error| error.as_ref() == Some(first))
}

/// Pull requests named by `Merge pull request #<n>` commit subjects.
#[must_use]
pub fn merged_prs(messages: &[&str]) -> BTreeSet<u64> {
    const PREFIX: &str = "Merge pull request #";
    messages
        .iter()
        .filter_map(|message| {
            let rest = message.lines().next()?.strip_prefix(PREFIX)?;
            let digits = rest
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>();
            digits.parse().ok()
        })
        .collect()
}

/// The check suites of the `merge_group` workflow runs on `sha`.
///
/// Fails closed: an unreadable answer, a truncated listing, or a head with no
/// merge-group suite is an error, so the caller reports the base unread
/// rather than judging the group from runs that are not its own.
fn merge_group_suites(gh: &GhReader<'_>, repo: &str, sha: &str) -> Result<BTreeSet<u64>, String> {
    let path = format!(
        "repos/{repo}/actions/runs?head_sha={sha}&event=merge_group&per_page={HEAD_RUN_PAGE}"
    );
    let value = read_json(gh, &path)?;
    let runs = value
        .get("workflow_runs")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("merge-group runs of {sha} had no workflow_runs array"))?;
    if value.get("total_count").and_then(Value::as_u64) != Some(runs.len() as u64) {
        return Err(format!(
            "{sha} has more merge-group runs than one page returned; refusing a partial reading"
        ));
    }
    let suites = runs
        .iter()
        // The filters are GitHub's; re-check them so another commit's or
        // another event's run never speaks for this group.
        .filter(|run| {
            run.get("head_sha")
                .and_then(Value::as_str)
                .is_some_and(|head| head.eq_ignore_ascii_case(sha))
                && run.get("event").and_then(Value::as_str) == Some("merge_group")
        })
        .filter_map(|run| run.get("check_suite_id").and_then(Value::as_u64))
        .collect::<BTreeSet<_>>();
    if suites.is_empty() {
        return Err(format!(
            "no merge-group check suite could be read for {sha}"
        ));
    }
    Ok(suites)
}

/// Whether a check run is the merge group's own: a GitHub Actions run must
/// sit in one of the group's `suites`. Another integration's check run has no
/// workflow event to tell a group's run from a push's, so it keeps the rule
/// it always had. A run whose integration cannot be read never counts.
fn group_owns(run: &Value, suites: &BTreeSet<u64>) -> bool {
    let app_id = run.pointer("/app/id").and_then(Value::as_u64);
    let slug = run.pointer("/app/slug").and_then(Value::as_str);
    let actions = app_id == Some(ACTIONS_APP_ID) || slug == Some("github-actions");
    if actions {
        return run
            .pointer("/check_suite/id")
            .and_then(Value::as_u64)
            .is_some_and(|suite| suites.contains(&suite));
    }
    app_id.is_some() || slug.is_some()
}

/// The newest check per required context on one head, counting only the
/// check runs the merge group owns (see [`group_owns`]).
fn checks_for_head(
    value: &Value,
    required: &[RequiredCheck],
    suites: &BTreeSet<u64>,
) -> Vec<GroupCheck> {
    let mut out: Vec<GroupCheck> = Vec::new();
    for run in value
        .get("check_runs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(name) = run.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(rule) = required.iter().find(|rule| rule.context == name) else {
            continue;
        };
        if rule
            .app_id
            .is_some_and(|app_id| run.pointer("/app/id").and_then(Value::as_u64) != Some(app_id))
        {
            continue;
        }
        if !group_owns(run, suites) {
            continue;
        }
        let id = run.get("id").and_then(Value::as_u64);
        let check = GroupCheck {
            context: name.to_owned(),
            conclusion: run
                .get("conclusion")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase(),
            check_id: id,
            completed_at: parse_time(run.get("completed_at")),
            title: run
                .pointer("/output/title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_owned),
        };
        // A re-run, or a later merge-group attempt on the same head, is a new
        // check run with a larger id: keep the newest.
        match out.iter_mut().find(|existing| existing.context == name) {
            Some(existing) if existing.check_id < id => *existing = check,
            Some(_) => {}
            None => out.push(check),
        }
    }
    out
}

/// First line of the first failure annotation on a check run.
fn first_error_line(gh: &GhReader<'_>, repo: &str, check_id: u64) -> Option<String> {
    let annotations = read_json(
        gh,
        &format!("repos/{repo}/check-runs/{check_id}/annotations"),
    )
    .ok()?;
    annotations
        .as_array()?
        .iter()
        .filter(|annotation| {
            annotation.get("annotation_level").and_then(Value::as_str) == Some("failure")
                && !annotation
                    .get("message")
                    .and_then(Value::as_str)
                    .is_some_and(|message| message.starts_with("Process completed with exit code"))
        })
        .find_map(|annotation| {
            annotation
                .get("message")
                .and_then(Value::as_str)?
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_owned)
        })
}

/// Every check run on `sha`, as one `check_runs` listing.
///
/// The listing is newest first, and on a merged head the group's own runs
/// are the oldest, so the first page alone can miss them. Reads until
/// `total_count` rows are in hand, at most [`MAX_CHECK_RUN_PAGES`] pages; a
/// page without its array or count, a short listing, or the page cap is an
/// error, never a partial verdict.
fn head_check_runs(gh: &GhReader<'_>, repo: &str, sha: &str) -> Result<Value, String> {
    let mut rows: Vec<Value> = Vec::new();
    for page in 1..=MAX_CHECK_RUN_PAGES {
        let body = read_json(
            gh,
            &format!("repos/{repo}/commits/{sha}/check-runs?per_page={CHECK_RUN_PAGE}&page={page}"),
        )?;
        let listed = body
            .get("check_runs")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("check runs of {sha} page {page} had no check_runs array"))?;
        let total = body
            .get("total_count")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("check runs of {sha} page {page} had no total_count"))?;
        if listed.is_empty() && (rows.len() as u64) < total {
            return Err(format!(
                "check runs of {sha} ended at {} of {total} rows",
                rows.len()
            ));
        }
        rows.extend(listed.iter().cloned());
        if rows.len() as u64 >= total {
            return Ok(serde_json::json!({ "check_runs": rows }));
        }
    }
    Err(format!(
        "{sha} has more than {} check runs; refusing a partial reading",
        u64::from(MAX_CHECK_RUN_PAGES) * u64::from(CHECK_RUN_PAGE)
    ))
}

/// One merge group's own checks: its merge-group check suites, then the
/// head's check runs that belong to them.
fn read_group(
    gh: &GhReader<'_>,
    repo: &str,
    sha: String,
    top: Option<u64>,
    required: &[RequiredCheck],
) -> Result<MergeGroup, String> {
    let suites = merge_group_suites(gh, repo, &sha)?;
    let value = head_check_runs(gh, repo, &sha)?;
    Ok(MergeGroup {
        checks: checks_for_head(&value, required, &suites),
        head_sha: sha,
        prs: top.into_iter().collect(),
    })
}

/// Read the newest merge groups on `base` and judge them.
///
/// Reads one page of `merge_group` workflow runs, then for each distinct head
/// (newest first, stopping once the verdict is settled) its merge-group check
/// suites and its check runs, then the
/// commits of only those groups that sit in a failing streak, and finally the
/// failure annotations of a poisoned context's newest check.
#[must_use]
pub fn read(
    gh: &GhReader<'_>,
    repo: &str,
    base: &str,
    required: &[RequiredCheck],
    now: DateTime<Utc>,
) -> MergeGroupHealth {
    if required.is_empty() {
        return MergeGroupHealth::Unknown {
            detail: "no required contexts to judge".to_owned(),
        };
    }
    let contexts = required
        .iter()
        .map(|rule| rule.context.clone())
        .collect::<Vec<_>>();
    let runs = match read_json(
        gh,
        &format!("repos/{repo}/actions/runs?event=merge_group&per_page={RUN_LIST_PAGE}"),
    ) {
        Ok(value) => value,
        Err(detail) => return MergeGroupHealth::Unknown { detail },
    };
    let prefix = format!("gh-readonly-queue/{base}/");
    let mut heads: Vec<(String, Option<u64>)> = Vec::new();
    for run in runs
        .get("workflow_runs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let branch = run.get("head_branch").and_then(Value::as_str).unwrap_or("");
        let Some(sha) = run.get("head_sha").and_then(Value::as_str) else {
            continue;
        };
        if !branch.starts_with(&prefix) || heads.iter().any(|(head, _)| head == sha) {
            continue;
        }
        heads.push((sha.to_owned(), crate::merge_steward::merge_group_pr(branch)));
        if heads.len() == GROUP_SAMPLE {
            break;
        }
    }
    let mut groups = Vec::new();
    for (sha, top) in heads {
        match read_group(gh, repo, sha, top, required) {
            Ok(group) => groups.push(group),
            Err(detail) => return MergeGroupHealth::Unknown { detail },
        }
        if !undecided(&groups, &contexts) {
            break;
        }
    }
    for index in groups_needing_members(&groups, &contexts) {
        let group = &mut groups[index];
        // A group's own merge commits name every pull request it carried;
        // without them the branch's one named pull request stands alone.
        let compare = match read_json(
            gh,
            &format!("repos/{repo}/compare/{base}...{}", group.head_sha),
        ) {
            Ok(compare) => compare,
            Err(detail) => return MergeGroupHealth::Unknown { detail },
        };
        let Some(commits) = compare.get("commits").and_then(Value::as_array) else {
            return MergeGroupHealth::Unknown {
                detail: format!(
                    "merge-group membership compare for {} had no commits array",
                    group.head_sha
                ),
            };
        };
        let messages = commits
            .iter()
            .filter_map(|commit| commit.pointer("/commit/message").and_then(Value::as_str))
            .collect::<Vec<_>>();
        group.prs.extend(merged_prs(&messages));
    }
    let mut health = detect(&groups, &contexts, now);
    if let MergeGroupHealth::Poisoned { contexts } = &mut health {
        for poison in contexts {
            // The two newest groups of the streak only: one annotation read
            // more than before, and only while poisoned.
            let errors = poison
                .groups
                .iter()
                .take(MIN_STREAK)
                .map(|member| {
                    groups
                        .iter()
                        .find(|group| group.head_sha == member.head_sha)
                        .and_then(|group| group.check(&poison.context))
                        .and_then(|check| check.check_id)
                        .and_then(|check_id| first_error_line(gh, repo, check_id))
                })
                .collect::<Vec<_>>();
            if let Some(Some(line)) = errors.first() {
                poison.first_error = Some(line.clone());
            }
            poison.same_first_error = Some(same_first_error(&errors));
        }
    }
    health
}

#[cfg(test)]
mod tests;
