//! The failure breaker: a failure the merge queue keeps repeating is raised
//! as an alert to fix, and the steward stops feeding heads into it.
//!
//! ## Why
//!
//! The steward retries a same-head ejection when its classifier says the
//! failure is not the head's fault, and the flake class re-enqueues a head
//! once when the same test ejected another pull request too. Each decision
//! is sound alone. When one failure (a broken runner image, an expired
//! certificate, a test that fails every batch) ejects head after head, the
//! retries repeat the same failing action and nobody is told. This module
//! counts the repeats and opens a breaker.
//!
//! ## One store
//!
//! It shares the flake class's ledger section ([`super::State`]): breakers
//! live in its `tripped` map beside the flake breaker's, with the same
//! [`super::Trip`] record, issue records and fail-closed reading. A flake
//! breaker keeps its two-part `repo|digest` key ([`super::issue_key`]), so
//! the issues it filed are still found by their markers; a breaker opened
//! here has a three-part `repo|kind|digest` key ([`key`]) and names the
//! [`Trip::rule`](super::Trip) that opened it. Neither key can be read as
//! the other, and a repository name cannot contain `|`.
//!
//! ## Alerts
//!
//! Each same-head ejection the steward reads is one alert, once per pull
//! request, head and removal time, under its failure signature
//! ([`signature`]): every failing required check with the tests its failing
//! steps named, or the environment or interruption signature a step printed.
//! A step that names neither gives no signature. A removal dated more than
//! [`SKEW_MINUTES`] after the steward's clock is refused, so a bad clock
//! cannot hold a breaker open.
//!
//! ## Rules
//!
//! A signature's breaker opens when, counting only alerts after its last
//! clear: [`SHORT_COUNT`] ejections within [`SHORT_WINDOW_HOURS`], or
//! [`LONG_COUNT`] within [`LONG_WINDOW_DAYS`] days, or ejections of
//! [`DISTINCT_PRS`] different pull requests within [`LONG_WINDOW_DAYS`]
//! days. Two pull requests is the flake class's own corroboration, so the
//! breaker opens one pull request later. Its `opened` time is kept, not
//! rewritten.
//!
//! ## Alert and clear
//!
//! Each open breaker is in the pass report (`flake_requeue.breaker.open`)
//! and on the tick's `summary.log` line (`breaker=`). On an applying pass
//! the steward files one issue per breaker, found again by a marker on its
//! last line. Closing that issue clears the breaker: the steward records the
//! close time and reason as an ack, and only ejections after it count again.
//! The steward is the only writer of the ledger, so a clear cannot race it.
//!
//! ## Consumer (shadow)
//!
//! When the steward is about to re-enqueue an ejected head (the classifier's
//! retry or the flake re-enqueue) and the head's signature has an open
//! breaker, the pass reports `would_block`. When the signature could not be
//! read or the alert could not be counted, it reports `would_block_unread`:
//! an enforcing breaker will refuse on what it cannot read. Nothing is
//! blocked yet.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{IssueRecord, ISSUE_RETRY_HOURS, RunGh, State, Trip, clean, digest, short, time};
use crate::environment_requeue::{EnvironmentRequeue, StepReading};

/// How far ahead of the steward's clock a removal time may be.
pub(in crate::app::merge_steward_cmd) const SKEW_MINUTES: i64 = 10;
/// The short window and the ejections within it that open a breaker.
pub(in crate::app::merge_steward_cmd) const SHORT_WINDOW_HOURS: i64 = 24;
pub(in crate::app::merge_steward_cmd) const SHORT_COUNT: usize = 3;
/// The long window and the ejections within it that open a breaker.
pub(in crate::app::merge_steward_cmd) const LONG_WINDOW_DAYS: i64 = 7;
pub(in crate::app::merge_steward_cmd) const LONG_COUNT: usize = 5;
/// Distinct pull requests ejected within the long window that open one.
pub(in crate::app::merge_steward_cmd) const DISTINCT_PRS: usize = 3;
/// How long a clear is kept.
const ACK_DAYS: i64 = 30;
/// The marker that finds a breaker issue again: the last line of its body.
pub(in crate::app::merge_steward_cmd) const ISSUE_MARKER: &str = "<!-- shipyard-breaker-signature: ";
/// The alert kind of a same-head merge-queue ejection.
pub(in crate::app::merge_steward_cmd) const EJECTION: &str = "ejection";

/// One counted failure.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(in crate::app::merge_steward_cmd) struct Alert {
    /// [`key`].
    pub(in crate::app::merge_steward_cmd) key: String,
    pub(in crate::app::merge_steward_cmd) repo: String,
    pub(in crate::app::merge_steward_cmd) kind: String,
    pub(in crate::app::merge_steward_cmd) signature: String,
    pub(in crate::app::merge_steward_cmd) pr: u64,
    /// Lowercase head.
    pub(in crate::app::merge_steward_cmd) head: String,
    /// When the failure happened (RFC 3339).
    pub(in crate::app::merge_steward_cmd) at: String,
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
    /// `would_block`, `would_block_unread` or `uncounted`.
    pub(in crate::app::merge_steward_cmd) outcome: &'static str,
    pub(in crate::app::merge_steward_cmd) detail: String,
}

/// One open breaker, as the pass reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(in crate::app::merge_steward_cmd) struct Open {
    pub(in crate::app::merge_steward_cmd) key: String,
    pub(in crate::app::merge_steward_cmd) signature: String,
    pub(in crate::app::merge_steward_cmd) rule: String,
    pub(in crate::app::merge_steward_cmd) opened: String,
    pub(in crate::app::merge_steward_cmd) prs: Vec<u64>,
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
    /// `shadow`: reported, nothing blocked.
    pub(in crate::app::merge_steward_cmd) mode: String,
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
    format!("{}|{kind}|{}", repo.to_ascii_lowercase(), digest(signature))
}

/// The failure signature of an ejection: each failing required check with
/// the tests, or the environment or interruption signatures, its failing
/// steps printed. `None` when there is no evidence or a step printed
/// neither.
pub(in crate::app::merge_steward_cmd) fn signature(verdict: &EnvironmentRequeue) -> Option<String> {
    let mut by_check: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for step in &verdict.evidence {
        let part = if step.failed_tests.is_empty() {
            match (&step.reading, &step.infra) {
                (StepReading::Environment(hit), _) => vec![format!("environment {}", hit.signature)],
                (StepReading::Interruption(hit), _) => {
                    vec![format!("interruption {}", hit.signature)]
                }
                (_, Some(hit)) => vec![format!("environment {}", hit.signature)],
                _ => return None,
            }
        } else {
            step.failed_tests.clone()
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

/// Count one same-head ejection and open its breaker when a rule holds.
/// Returns the breaker key, or why the ejection was not counted. An
/// ejection with a signature that cannot be counted (no removal time, or one
/// ahead of the clock) is also reported `uncounted`.
pub(in crate::app::merge_steward_cmd) fn record_ejection(
    state: &mut State,
    repo: &str,
    pr: u64,
    head: &str,
    at: Option<&str>,
    verdict: Option<&EnvironmentRequeue>,
    now: DateTime<Utc>,
) -> Result<String, String> {
    let signature = verdict
        .and_then(signature)
        .ok_or_else(|| "the ejection's failure signature could not be read".to_owned())?;
    let alert = Alert {
        key: key(repo, EJECTION, &signature),
        repo: repo.to_ascii_lowercase(),
        kind: EJECTION.to_owned(),
        signature,
        pr,
        head: head.to_ascii_lowercase(),
        at: at.unwrap_or_default().to_owned(),
    };
    record(state, alert, now).inspect_err(|why| {
        state.breaker_pass.push(Block {
            repo: repo.to_owned(),
            pr,
            head: head.to_ascii_lowercase(),
            outcome: "uncounted",
            detail: why.clone(),
        });
    })
}

/// Count one alert (once per key, pull request, head and time) and open
/// its breaker when a rule holds. An open breaker is never rewritten.
pub(in crate::app::merge_steward_cmd) fn record(state: &mut State, alert: Alert, now: DateTime<Utc>) -> Result<String, String> {
    let at = time(&alert.at)
        .ok_or_else(|| format!("removal time `{}` is not RFC 3339", clean(&alert.at)))?;
    if at > now + Duration::minutes(SKEW_MINUTES) {
        return Err(format!(
            "removal time {} is ahead of the steward's clock; not counted",
            clean(&alert.at)
        ));
    }
    let key = alert.key.clone();
    if !state.alerts.iter().any(|seen| {
        seen.key == alert.key && seen.pr == alert.pr && seen.head == alert.head && seen.at == alert.at
    }) {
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
pub(in crate::app::merge_steward_cmd) fn rule(state: &State, key: &str, now: DateTime<Utc>) -> Option<String> {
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
                format!(
                    "breaker {key} is open ({}, since {}): {}",
                    trip.rule.as_deref().unwrap_or("flake"),
                    trip.at,
                    clean(&trip.signature)
                ),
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
pub(in crate::app::merge_steward_cmd) fn prune(state: &mut State, now: DateTime<Utc>) {
    let floor = now - Duration::days(LONG_WINDOW_DAYS);
    let ceiling = now + Duration::minutes(SKEW_MINUTES);
    state.alerts.retain(|alert| {
        time(&alert.at).is_some_and(|at| at >= floor && at <= ceiling)
    });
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
pub(in crate::app::merge_steward_cmd) fn finish(
    run_gh: RunGh<'_>,
    repo: &str,
    state: &mut State,
    apply: bool,
    now: DateTime<Utc>,
) -> Status {
    let (would_block, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut state.breaker_pass)
        .into_iter()
        .partition(|block| block.repo.eq_ignore_ascii_case(repo));
    state.breaker_pass = rest;
    let mut status = Status {
        mode: "shadow".to_owned(),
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
    let mut open_issues: OpenIssues = None;
    for key in keys {
        let trip = state.tripped[&key].clone();
        let mut open = Open {
            key: key.clone(),
            signature: clean(&trip.signature),
            rule: trip.rule.clone().unwrap_or_default(),
            opened: trip.at.clone(),
            prs: state
                .alerts
                .iter()
                .filter(|alert| alert.key == key)
                .map(|alert| alert.pr)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            issue_action: "would_file",
            issue: None,
            issue_error: None,
        };
        let recorded = state.issues.get(&key).cloned();
        if let Some(record) = recorded.as_ref().filter(|record| record.number > 0) {
            open.issue = Some(record.number);
            match closed(run_gh, repo, record.number, now) {
                Ok(Some(ack)) => {
                    status.cleared.push(format!("{key}: {}", ack.reason));
                    state.acks.insert(key.clone(), ack);
                    state.tripped.remove(&key);
                    state.issues.remove(&key);
                    continue;
                }
                Ok(None) => open.issue_action = "open",
                Err(error) => {
                    open.issue_action = "unread";
                    open.issue_error = Some(error);
                }
            }
        } else if apply {
            let waiting = recorded.as_ref().is_some_and(|record| {
                time(&record.at).is_some_and(|at| now - at < Duration::hours(ISSUE_RETRY_HOURS))
            });
            if waiting {
                open.issue_action = "retry_later";
                open.issue_error = recorded.and_then(|record| record.error);
            } else {
                let filed = file_issue(run_gh, &mut open_issues, repo, &key, &trip, &open);
                let record = IssueRecord {
                    number: filed.as_ref().map_or(0, |(number, _)| *number),
                    prs: open.prs.clone(),
                    tripped: true,
                    closed: false,
                    at: now.to_rfc3339(),
                    error: filed.as_ref().err().cloned(),
                };
                match filed {
                    Ok((number, action)) => {
                        open.issue = Some(number);
                        open.issue_action = action;
                    }
                    Err(error) => {
                        open.issue_action = "failed";
                        open.issue_error = Some(error);
                    }
                }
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
            let by = value
                .pointer("/closed_by/login")
                .and_then(Value::as_str)
                .map_or_else(String::new, |login| format!(" by {}", clean(login)));
            let why = value
                .get("state_reason")
                .and_then(Value::as_str)
                .map_or_else(String::new, |reason| format!(" as {}", clean(reason)));
            Ok(Some(Ack {
                at,
                reason: format!("issue #{number} closed{by}{why}"),
            }))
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
            run_gh(&crate::marked_issue::list_open_args(repo)).map(|raw| {
                crate::marked_issue::parse(&raw, ISSUE_MARKER)
                    .into_iter()
                    .filter(|issue| marker_on_last_line(&issue.body) == Some(issue.key.as_str()))
                    .collect()
            })
        })
        .as_ref()
        .map_err(|error| format!("open issues could not be listed: {error}"))?;
    if let Some(issue) = listed.iter().find(|issue| issue.key == key) {
        return Ok((issue.number, "found"));
    }
    let title = format!("Breaker open: the same failure keeps ejecting PRs: {}", open.signature);
    let title = if title.chars().count() > 200 {
        title.chars().take(197).collect::<String>() + "..."
    } else {
        title
    };
    let prs = open
        .prs
        .iter()
        .map(|pr| format!("#{pr}"))
        .collect::<Vec<_>>()
        .join(", ");
    let body = format!(
        "The Shipyard steward opened a breaker on {repo}: the merge queue ejected heads with \
the same failure ({rule}), and retrying them repeats the same failing action.\n\n\
**Signature:** {signature}\n\n**Pull requests:** {prs}\n\n**Opened:** {opened}, after \
#{pr} at head {head}.\n\nFix the cause, then close this issue: closing it clears the \
breaker, and only ejections after the close count again. The breaker runs in shadow: the \
pass report lists each re-enqueue it would block.\n\n{ISSUE_MARKER}{key} -->",
        repo = clean(repo),
        rule = open.rule,
        signature = open.signature,
        opened = clean(&trip.at),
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

/// The key of a body whose breaker marker is its last line and appears
/// once, in the [`key`] shape.
fn marker_on_last_line(body: &str) -> Option<&str> {
    if body.matches(ISSUE_MARKER).count() != 1 {
        return None;
    }
    let key = body
        .trim_end()
        .lines()
        .last()?
        .trim()
        .strip_prefix(ISSUE_MARKER)?
        .strip_suffix("-->")?
        .trim();
    let mut parts = key.split('|');
    let (repo, kind, hex) = (parts.next()?, parts.next()?, parts.next()?);
    (parts.next().is_none()
        && !repo.is_empty()
        && !repo.contains(char::is_whitespace)
        && !kind.is_empty()
        && kind.chars().all(|c| c.is_ascii_lowercase() || c == '_')
        && hex.len() == 16
        && hex.chars().all(|c| c.is_ascii_hexdigit()))
    .then_some(key)
}

#[cfg(test)]
mod tests;
