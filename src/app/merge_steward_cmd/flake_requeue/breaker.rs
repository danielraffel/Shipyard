//! The failure breaker: a failure the merge queue keeps repeating opens a
//! breaker in the flake class's `tripped` map, keyed `repo|kind|digest`
//! ([`key`]) so it never reads as a flake `repo|digest` key. See
//! `docs/automated-draining.md`, "Failure breaker".

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ISSUE_RETRY_HOURS, IssueRecord, RunGh, State, Trip, clean, issue_key, short, time};
use crate::environment_requeue::{EnvironmentRequeue, StepReading};
use crate::merge_steward::flake_requeue::FlakeMode;

/// How far ahead of the steward's clock a removal time may be.
pub(super) const SKEW_MINUTES: i64 = 10;
/// A breaker opens at `SHORT_COUNT` ejections within `SHORT_WINDOW_HOURS`,
/// `LONG_COUNT` within `LONG_WINDOW_DAYS`, or `DISTINCT_PRS` pull requests
/// within `LONG_WINDOW_DAYS`.
pub(super) const SHORT_WINDOW_HOURS: i64 = 24;
pub(super) const SHORT_COUNT: usize = 3;
pub(super) const LONG_WINDOW_DAYS: i64 = 7;
pub(super) const LONG_COUNT: usize = 5;
pub(super) const DISTINCT_PRS: usize = 3;
/// How long a clear is kept, and how often an open breaker's issue is read.
const ACK_DAYS: i64 = 30;
pub(super) const CLOSE_READ_MINUTES: i64 = 60;
/// Ejections of overlapping merge groups this close together are one failure.
pub(super) const STACK_MINUTES: i64 = 60;
/// The marker that finds a breaker issue again: the last line of its body.
pub(super) const ISSUE_MARKER: &str = "<!-- shipyard-breaker-signature: ";
/// The alert kind of a same-head merge-queue ejection.
pub(in crate::app::merge_steward_cmd) const EJECTION: &str = "ejection";

/// One counted failure.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(in crate::app::merge_steward_cmd) struct Alert {
    /// [`key`]: the repository and kind are in it.
    pub(in crate::app::merge_steward_cmd) key: String,
    pub(in crate::app::merge_steward_cmd) signature: String,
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

/// A breaker cleared by closing its issue.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(in crate::app::merge_steward_cmd) struct Ack {
    /// When it was cleared (RFC 3339): only alerts after it count.
    pub(in crate::app::merge_steward_cmd) at: String,
    pub(in crate::app::merge_steward_cmd) reason: String,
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
    /// `would_file`, `opened`, `found`, `open`, `retry_later`, `failed` or
    /// `unread`.
    pub(in crate::app::merge_steward_cmd) issue_action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::app::merge_steward_cmd) issue: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::app::merge_steward_cmd) issue_error: Option<String>,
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
    /// Breakers cleared this pass: `key: reason`.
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

/// The failure signature of an ejection: each failing required check with
/// the tests, or the environment or interruption signatures, its failing
/// steps printed. `None` when there is no evidence or a step printed
/// neither.
pub(super) fn signature(verdict: &EnvironmentRequeue) -> Option<String> {
    let mut by_check: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for step in &verdict.evidence {
        let part = match (&step.reading, &step.infra) {
            _ if !step.failed_tests.is_empty() => step.failed_tests.clone(),
            (StepReading::Environment(hit) | StepReading::Interruption(hit), _)
            | (_, Some(hit)) => {
                vec![format!("printed {}", hit.signature)]
            }
            _ => return None,
        };
        by_check.entry(&step.check).or_default().extend(part);
    }
    (!by_check.is_empty()).then(|| {
        by_check
            .iter()
            .map(|(check, parts)| {
                format!(
                    "{check}: {}",
                    parts.iter().cloned().collect::<Vec<_>>().join(", ")
                )
            })
            .collect::<Vec<_>>()
            .join(" + ")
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
        .and_then(signature)
        .ok_or_else(|| "the ejection's failure signature could not be read".to_owned())
        .and_then(|signature| {
            let alert = Alert {
                key: key(repo, EJECTION, &signature),
                signature,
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
    let ahead = time(&alert.at).map(|at| at > now + Duration::minutes(SKEW_MINUTES));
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
/// before `now` (plus [`SKEW_MINUTES`]) and after the key's last clear.
pub(super) fn rule(state: &State, key: &str, now: DateTime<Utc>) -> Option<String> {
    let cleared = state.acks.get(key).and_then(|ack| time(&ack.at));
    let counted = state
        .alerts
        .iter()
        .filter(|alert| alert.key == key)
        .filter_map(|alert| Some((time(&alert.at)?, alert.pr)))
        .filter(|(at, _)| *at <= now + Duration::minutes(SKEW_MINUTES))
        .filter(|(at, _)| cleared.is_none_or(|cleared| *at > cleared))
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

/// Drop alerts past the long window or dated in the future, and old clears.
pub(super) fn prune(state: &mut State, now: DateTime<Utc>) {
    let floor = now - Duration::days(LONG_WINDOW_DAYS);
    let ceiling = now + Duration::minutes(SKEW_MINUTES);
    state
        .alerts
        .retain(|alert| time(&alert.at).is_some_and(|at| at >= floor && at <= ceiling));
    let ack_floor = now - Duration::days(ACK_DAYS);
    state
        .acks
        .retain(|_, ack| time(&ack.at).is_some_and(|at| at >= ack_floor));
}

/// Open issues carrying [`ISSUE_MARKER`] on their last line, listed at most
/// once per pass.
type OpenIssues = Option<Result<Vec<crate::marked_issue::MarkedIssue>, String>>;

/// The end of a pass for `repo`: clear each breaker whose issue was closed,
/// file an issue for each other open breaker on an applying pass, and
/// report the open breakers and this pass's would-blocks.
pub(super) fn finish(
    run_gh: RunGh<'_>,
    mode: &str,
    repo: &str,
    state: &mut State,
    apply: bool,
    now: DateTime<Utc>,
) -> Status {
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
    let lower = repo.to_ascii_lowercase();
    let prefix = format!("{lower}|");
    let keys = state
        .tripped
        .iter()
        .filter(|(key, trip)| key.starts_with(&prefix) && trip.rule.is_some())
        .map(|(key, _)| key.clone())
        .collect::<Vec<_>>();
    let mut open_issues: OpenIssues = None;
    for key in keys {
        let trip = state.tripped[&key].clone();
        let mut open = Open {
            key: key.clone(),
            signature: clean(&trip.signature),
            rule: format!("{}@{}", trip.rule.as_deref().unwrap_or_default(), trip.at),
            prs: state
                .alerts
                .iter()
                .filter(|a| a.key == key)
                .map(|a| a.pr)
                .collect(),
            issue_action: "would_file",
            issue: None,
            issue_error: None,
        };
        let recorded = state.issues.get(&key).cloned();
        if let Some(record) = recorded.as_ref().filter(|record| record.number > 0) {
            open.issue = Some(record.number);
            let read_at = time(&record.at);
            // A dry run reads nothing, so it cannot consume a close.
            if !apply || read_at.is_some_and(|at| now - at < Duration::minutes(CLOSE_READ_MINUTES))
            {
                open.issue_action = "open";
                status.open.push(open);
                continue;
            }
            if let Some(record) = state.issues.get_mut(&key) {
                record.at = now.to_rfc3339();
            }
            match closed(run_gh, repo, record.number, now) {
                Ok(Some(ack)) => {
                    status.cleared.push(format!("{key}: {}", ack.reason));
                    state.acks.insert(key.clone(), ack);
                    state.tripped.remove(&key);
                    state.issues.remove(&key);
                    continue;
                }
                Ok(None) => open.issue_action = "open",
                // A deleted or transferred issue is filed again next pass.
                Err(error) if error.contains("HTTP 404") || error.contains("HTTP 410") => {
                    state.issues.remove(&key);
                    open.issue_action = "gone";
                    open.issue_error = Some(error);
                }
                Err(error) => {
                    open.issue_action = "unread";
                    open.issue_error = Some(error);
                }
            }
        } else if apply {
            let at = recorded.as_ref().and_then(|record| time(&record.at));
            if at.is_some_and(|at| now - at < Duration::hours(ISSUE_RETRY_HOURS)) {
                open.issue_action = "retry_later";
            } else {
                let filed = file_issue(run_gh, &mut open_issues, repo, &key, &trip, &open);
                (open.issue, open.issue_action, open.issue_error) = match filed {
                    Ok((number, action)) => (Some(number), action, None),
                    Err(error) => (None, "failed", Some(error)),
                };
                let record = IssueRecord {
                    number: open.issue.unwrap_or(0),
                    prs: open.prs.iter().copied().collect(),
                    tripped: true,
                    closed: false,
                    at: now.to_rfc3339(),
                    error: open.issue_error.clone(),
                };
                state.issues.insert(key.clone(), record);
            }
        }
        status.open.push(open);
    }
    status
}

/// The breaker's issue read live: an [`Ack`] when it is closed, `None` when
/// it is open.
fn closed(
    run_gh: RunGh<'_>,
    repo: &str,
    number: u64,
    now: DateTime<Utc>,
) -> Result<Option<Ack>, String> {
    let raw = run_gh(&["api".to_owned(), format!("repos/{repo}/issues/{number}")])?;
    let value = serde_json::from_str::<Value>(&raw)
        .map_err(|error| format!("issue #{number} was not JSON: {error}"))?;
    match value.get("state").and_then(Value::as_str) {
        Some("open") => Ok(None),
        Some("closed") => {
            let at = value
                .get("closed_at")
                .and_then(Value::as_str)
                .filter(|at| time(at).is_some())
                .map_or_else(|| now.to_rfc3339(), str::to_owned);
            let field = |path: &str, word: &str| {
                let text = value.pointer(path).and_then(Value::as_str);
                text.map_or_else(String::new, |text| format!(" {word} {}", clean(text)))
            };
            let (by, why) = (
                field("/closed_by/login", "by"),
                field("/state_reason", "as"),
            );
            let reason = format!("issue #{number} closed{by}{why}");
            Ok(Some(Ack { at, reason }))
        }
        _ => Err(format!("issue #{number} state unreadable")),
    }
}

/// File the breaker's issue, or find one an open issue's last-line marker
/// names. Returns the number and `opened` or `found`.
fn file_issue(
    run_gh: RunGh<'_>,
    open_issues: &mut OpenIssues,
    repo: &str,
    key: &str,
    trip: &Trip,
    open: &Open,
) -> Result<(u64, &'static str), String> {
    let listed = open_issues
        .get_or_insert_with(|| {
            let raw = run_gh(&crate::marked_issue::list_open_args(repo));
            raw.map(|raw| crate::marked_issue::parse(&raw, ISSUE_MARKER))
        })
        .as_ref()
        .map_err(|error| format!("open issues could not be listed: {error}"))?;
    if let Some(issue) = listed.iter().find(|issue| marks(issue, key)) {
        return Ok((issue.number, "found"));
    }
    // `open.signature` is cleaned, so at most 120 characters.
    let sig = &open.signature;
    let title = format!("Breaker open: one failure keeps ejecting PRs: {sig}");
    let prs = open
        .prs
        .iter()
        .map(|pr| format!("#{pr}"))
        .collect::<Vec<_>>()
        .join(", ");
    let body = format!(
        "The Shipyard steward opened a breaker on {repo} ({rule}, opened after #{pr} at {head}): \
the merge queue keeps ejecting heads with the same failure, and retrying repeats it.\n\n\
**Signature:** {sig}\n\n**Pull requests:** {prs}\n\nFix the cause, then close this \
issue: that clears the breaker, and only later ejections count.\n\n{ISSUE_MARKER}{key} -->",
        repo = clean(repo),
        rule = open.rule,
        pr = trip.pr,
        head = clean(short(&trip.head)),
    );
    let raw = run_gh(&[
        "api".to_owned(),
        "--method".to_owned(),
        "POST".to_owned(),
        format!("repos/{repo}/issues"),
        "-f".to_owned(),
        format!("title={title}"),
        "-f".to_owned(),
        format!("body={body}"),
    ])?;
    serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|value| value.get("number").and_then(Value::as_u64))
        .map(|number| (number, "opened"))
        .ok_or_else(|| "the new issue's number was not returned".to_owned())
}

/// Whether `issue` is the breaker `key`'s: its marker, on its last line.
fn marks(issue: &crate::marked_issue::MarkedIssue, key: &str) -> bool {
    let last = format!("{ISSUE_MARKER}{key} -->");
    issue.key == key && issue.body.trim_end().lines().last().map(str::trim) == Some(last.as_str())
}

#[cfg(test)]
mod tests;
