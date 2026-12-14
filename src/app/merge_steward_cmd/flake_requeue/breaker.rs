//! The failure breaker: a failure the merge queue keeps repeating opens a
//! breaker in the flake class's `tripped` map, keyed `repo|kind|digest`
//! ([`key`]) so it never reads as a flake `repo|digest` key. Shadow only:
//! it reports what it would block and blocks nothing.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use super::{State, Trip, clean, issue_key, time};
use crate::environment_requeue::{EnvironmentRequeue, StepReading};
use crate::merge_steward::flake_requeue::FlakeMode;

/// A breaker opens at `SHORT_COUNT` ejections within `SHORT_WINDOW_HOURS`,
/// `LONG_COUNT` within `LONG_WINDOW_DAYS`, or `DISTINCT_PRS` pull requests
/// within `LONG_WINDOW_DAYS`.
pub(super) const SHORT_WINDOW_HOURS: i64 = 24;
pub(super) const SHORT_COUNT: usize = 3;
pub(super) const LONG_WINDOW_DAYS: i64 = 7;
pub(super) const LONG_COUNT: usize = 5;
pub(super) const DISTINCT_PRS: usize = 3;
/// Ejections of overlapping merge groups this close together are one failure.
pub(super) const STACK_MINUTES: i64 = 60;
/// The alert kind of a same-head merge-queue ejection.
pub(in crate::app::merge_steward_cmd) const EJECTION: &str = "ejection";

/// One counted failure.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(in crate::app::merge_steward_cmd) struct Alert {
    /// [`key`]: the repository and kind are in it.
    pub(in crate::app::merge_steward_cmd) key: String,
    pub(in crate::app::merge_steward_cmd) signature: String,
    /// A step-only fallback is counted only against this pull request.
    #[serde(default)]
    pub(in crate::app::merge_steward_cmd) pr_scoped: bool,
    pub(in crate::app::merge_steward_cmd) pr: u64,
    /// Lowercase head.
    pub(in crate::app::merge_steward_cmd) head: String,
    /// When the failure happened (RFC 3339).
    pub(in crate::app::merge_steward_cmd) at: String,
    /// The ejecting merge group, lowercase; empty when unknown.
    #[serde(default)]
    pub(in crate::app::merge_steward_cmd) group: String,
    /// The group's pull requests, when the flake class read them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(in crate::app::merge_steward_cmd) members: Vec<u64>,
}

/// What the breaker would have done with one re-enqueue, or a failure it
/// could not count. Reported for one pass, never persisted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(in crate::app::merge_steward_cmd) struct Block {
    #[serde(skip)]
    pub(in crate::app::merge_steward_cmd) repo: String,
    pub(in crate::app::merge_steward_cmd) pr: u64,
    pub(in crate::app::merge_steward_cmd) head: String,
    /// `counted` (not reported), `uncounted`, `would_block` or
    /// `would_block_unread`.
    pub(in crate::app::merge_steward_cmd) outcome: &'static str,
    pub(in crate::app::merge_steward_cmd) detail: String,
}

/// One open breaker, as the pass reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(in crate::app::merge_steward_cmd) struct Open {
    pub(in crate::app::merge_steward_cmd) key: String,
    pub(in crate::app::merge_steward_cmd) signature: String,
    /// The rule that opened it and when: `3_in_24h@<RFC 3339>`.
    pub(in crate::app::merge_steward_cmd) rule: String,
    pub(in crate::app::merge_steward_cmd) prs: BTreeSet<u64>,
}

/// The repository report section.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Status {
    /// The `[auto_merge] flake_requeue` mode it follows.
    pub(in crate::app::merge_steward_cmd) mode: String,
    /// Ejections counted this pass: the canary that the producer runs.
    pub(in crate::app::merge_steward_cmd) counted: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(in crate::app::merge_steward_cmd) open: Vec<Open>,
    /// Breakers whose rule stopped holding this pass, now closed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(in crate::app::merge_steward_cmd) cleared: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(in crate::app::merge_steward_cmd) would_block: Vec<Block>,
}

/// The key of one breaker: repository, kind and a digest of the signature.
pub(in crate::app::merge_steward_cmd) fn key(repo: &str, kind: &str, signature: &str) -> String {
    let flake = issue_key(repo, signature);
    let (repo, digest) = flake.split_once('|').unwrap_or_default();
    format!("{repo}|{kind}|{digest}")
}

/// A step-only fallback key carries its pull request, so its trip, dedupe and
/// would-block lookups are all per pull request.
fn scoped_key(key: &str, pr: Option<u64>) -> String {
    pr.map_or(key.to_owned(), |pr| format!("{key}|pr={pr}"))
}

/// The failure signature of an ejection: each failing required check with
/// the tests, or the environment or interruption signatures, its failing
/// steps printed. A step with no test or environment signature falls back to
/// its check and step name, scoped to the pull request.
#[cfg(test)]
pub(super) fn signature(verdict: &EnvironmentRequeue) -> Option<String> {
    signature_with_scope(verdict).map(|(signature, _)| signature)
}

fn signature_with_scope(verdict: &EnvironmentRequeue) -> Option<(String, bool)> {
    let mut by_check: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    let mut fallback = false;
    let mut known = false;
    for step in &verdict.evidence {
        let (part, step_fallback) = match (&step.reading, &step.infra) {
            _ if !step.failed_tests.is_empty() => (step.failed_tests.clone(), false),
            (StepReading::Environment(hit) | StepReading::Interruption(hit), _)
            | (_, Some(hit)) => (vec![format!("printed {}", hit.signature)], false),
            _ => (vec![format!("step {}", step.step)], true),
        };
        fallback |= step_fallback;
        known |= !step_fallback;
        by_check.entry(&step.check).or_default().extend(part);
    }
    (!(by_check.is_empty() || fallback && known)).then(|| {
        let signature = by_check
            .iter()
            .map(|(check, parts)| {
                format!(
                    "{check}: {}",
                    parts.iter().cloned().collect::<Vec<_>>().join(", ")
                )
            })
            .collect::<Vec<_>>()
            .join(" + ");
        (signature, fallback && !known)
    })
}

/// Count one same-head ejection: its breaker key, or why it was not
/// counted (also reported `uncounted`); `None` when the flake class is off.
#[allow(clippy::too_many_arguments)]
pub(in crate::app::merge_steward_cmd) fn record_ejection(
    mode: FlakeMode,
    state: &mut State,
    repo: &str,
    pr: u64,
    head: &str,
    at: Option<&str>,
    verdict: Option<&EnvironmentRequeue>,
    read: super::GroupMembers<'_>,
    now: DateTime<Utc>,
) -> Option<Result<String, String>> {
    if mode == FlakeMode::Off {
        return None;
    }
    let counted = verdict
        .and_then(signature_with_scope)
        .ok_or_else(|| "the ejection's failure signature could not be read".to_owned())
        .and_then(|(signature, pr_scoped)| {
            let alert = Alert {
                key: scoped_key(&key(repo, EJECTION, &signature), pr_scoped.then_some(pr)),
                signature,
                pr_scoped,
                pr,
                head: head.to_ascii_lowercase(),
                at: at.unwrap_or_default().to_owned(),
                group: verdict
                    .and_then(|verdict| verdict.merge_group_commit.as_deref())
                    .unwrap_or_default()
                    .to_ascii_lowercase(),
                members: Vec::new(),
            };
            let alert = Alert {
                members: members(state, repo, &alert, read),
                ..alert
            };
            record(state, alert, now)
        });
    let (outcome, detail) = match &counted {
        Ok(key) => ("counted", key.clone()),
        Err(why) => ("uncounted", why.clone()),
    };
    let head = head.to_ascii_lowercase();
    let repo = repo.to_owned();
    state.breaker_pass.push(Block {
        repo,
        pr,
        head,
        outcome,
        detail,
    });
    Some(counted)
}

/// This ejection's merge-group members: as the flake class or an earlier
/// pass read them, else read once now (empty when unreadable).
fn members(state: &State, repo: &str, alert: &Alert, read: super::GroupMembers<'_>) -> Vec<u64> {
    let same = |pr: u64, head: &str, group: &str| {
        (pr, head) == (alert.pr, alert.head.as_str()) && group.eq_ignore_ascii_case(&alert.group)
    };
    let sighting = state.sightings.iter().find(|seen| {
        seen.repo.eq_ignore_ascii_case(repo) && same(seen.pr, &seen.head, &seen.merge_group)
    });
    let earlier = state
        .alerts
        .iter()
        .find(|seen| !seen.members.is_empty() && same(seen.pr, &seen.head, &seen.group));
    sighting
        .and_then(|seen| seen.members.clone())
        .or_else(|| earlier.map(|seen| seen.members.clone()))
        .or_else(|| {
            (!alert.group.is_empty())
                .then(|| read(&alert.group).ok())
                .flatten()
        })
        .unwrap_or_default()
}

/// Whether `seen` and `alert` are one failure: the same read, the same merge
/// group, or stacked groups (another pull request's group overlapping this
/// one, within `STACK_MINUTES`).
fn one_failure(seen: &Alert, alert: &Alert) -> bool {
    let near = time(&seen.at)
        .zip(time(&alert.at))
        .is_some_and(|(a, b)| (a - b).abs() <= Duration::minutes(STACK_MINUTES));
    seen.key == alert.key
        && ((seen.pr, &seen.head, &seen.at) == (alert.pr, &alert.head, &alert.at)
            || (!alert.group.is_empty() && seen.group == alert.group)
            || (seen.pr != alert.pr
                && near
                && seen.members.iter().any(|m| alert.members.contains(m))))
}

/// Count one alert, once per failure ([`one_failure`]), and open its breaker
/// when a rule holds. An open breaker is never rewritten.
pub(super) fn record(
    state: &mut State,
    alert: Alert,
    now: DateTime<Utc>,
) -> Result<String, String> {
    // No allowance for clock skew: an ejection dated after the steward's
    // clock is refused (reported `would_block_unread`), never counted early.
    let ahead = time(&alert.at).map(|at| at > now);
    if ahead != Some(false) {
        return Err(format!(
            "removal time `{}` unread or ahead",
            clean(&alert.at)
        ));
    }
    let key = alert.key.clone();
    if !state.alerts.iter().any(|seen| one_failure(seen, &alert)) {
        state.alerts.push(alert.clone());
    }
    if let Some(rule) = rule(state, &key, now) {
        state.tripped.entry(key.clone()).or_insert_with(|| Trip {
            signature: alert.signature,
            pr: alert.pr,
            head: alert.head,
            at: now.to_rfc3339(),
            unread: false,
            rule: Some(rule),
        });
    }
    Ok(key)
}

/// The rule an alert key's counted alerts meet, if any. Counted: at or
/// before `now`.
pub(super) fn rule(state: &State, key: &str, now: DateTime<Utc>) -> Option<String> {
    let counted = state
        .alerts
        .iter()
        .filter(|alert| alert.key == key)
        .filter_map(|alert| Some((time(&alert.at)?, alert.pr)))
        .filter(|(at, _)| *at <= now)
        .collect::<Vec<_>>();
    let within = |window: Duration| {
        counted
            .iter()
            .filter(move |(at, _)| now - *at <= window)
            .collect::<Vec<_>>()
    };
    let short = within(Duration::hours(SHORT_WINDOW_HOURS));
    if short.len() >= SHORT_COUNT {
        return Some(format!("{SHORT_COUNT}_in_{SHORT_WINDOW_HOURS}h"));
    }
    let long = within(Duration::days(LONG_WINDOW_DAYS));
    if long.len() >= LONG_COUNT {
        return Some(format!("{LONG_COUNT}_in_{LONG_WINDOW_DAYS}d"));
    }
    let prs = long.iter().map(|(_, pr)| *pr).collect::<BTreeSet<_>>();
    (prs.len() >= DISTINCT_PRS).then(|| format!("{DISTINCT_PRS}_prs_in_{LONG_WINDOW_DAYS}d"))
}

/// The consumer, in shadow: the steward is about to re-enqueue this
/// ejected head. `counted` is what [`record_ejection`] returned for it.
/// Reports `would_block` when its breaker is open and `would_block_unread`
/// when the ejection could not be counted. Blocks nothing.
pub(in crate::app::merge_steward_cmd) fn shadow_requeue(
    state: &mut State,
    repo: &str,
    pr: u64,
    head: &str,
    counted: &Result<String, String>,
) {
    let (outcome, detail) = match counted {
        Ok(key) => match state.tripped.get(key) {
            Some(trip) => (
                "would_block",
                format!("breaker {key} open since {}", trip.at),
            ),
            None => return,
        },
        Err(why) => ("would_block_unread", why.clone()),
    };
    state.breaker_pass.push(Block {
        repo: repo.to_owned(),
        pr,
        head: head.to_ascii_lowercase(),
        outcome,
        detail,
    });
}

/// Drop alerts past the long window or dated in the future.
pub(super) fn prune(state: &mut State, now: DateTime<Utc>) {
    let floor = now - Duration::days(LONG_WINDOW_DAYS);
    state
        .alerts
        .retain(|alert| time(&alert.at).is_some_and(|at| at >= floor && at <= now));
}

/// The end of a pass for `repo`: close each breaker whose rule no longer
/// holds, and report the open breakers and this pass's would-blocks.
pub(super) fn finish(mode: &str, repo: &str, state: &mut State, now: DateTime<Utc>) -> Status {
    let (mut would_block, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut state.breaker_pass)
        .into_iter()
        .partition(|block| block.repo.eq_ignore_ascii_case(repo));
    state.breaker_pass = rest;
    let before = would_block.len();
    would_block.retain(|block| block.outcome != "counted");
    let mut status = Status {
        mode: mode.to_owned(),
        counted: before - would_block.len(),
        would_block,
        ..Status::default()
    };
    let prefix = format!("{}|", repo.to_ascii_lowercase());
    let keys = state
        .tripped
        .iter()
        .filter(|(key, trip)| key.starts_with(&prefix) && trip.rule.is_some())
        .map(|(key, _)| key.clone())
        .collect::<Vec<_>>();
    for key in keys {
        if rule(state, &key, now).is_none() {
            state.tripped.remove(&key);
            status.cleared.push(key);
            continue;
        }
        let trip = &state.tripped[&key];
        status.open.push(Open {
            rule: format!("{}@{}", trip.rule.as_deref().unwrap_or_default(), trip.at),
            signature: clean(&trip.signature),
            prs: state
                .alerts
                .iter()
                .filter(|a| a.key == key)
                .map(|a| a.pr)
                .collect(),
            key,
        });
    }
    status
}

#[cfg(test)]
mod tests;
