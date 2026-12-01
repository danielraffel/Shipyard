//! Withdraw admission from a pull request that carries a fleet hold label.
//!
//! A hold label ([`crate::merge_steward::excluded_admission_label`]:
//! `owner-decision`, `superseded`, `PARKED/<platform>`, `shipyard:hold`,
//! `shipyard:no-auto-merge`) denies new admission. Before this sweep it did
//! nothing to admission GitHub had already granted: a merge-queue entry made
//! before the label stayed and landed with its merge group, and an armed
//! native auto-merge request on an approved head landed it once its checks
//! passed. Generous-Corp/pulp#13207 was labelled `superseded` at 12:27Z on
//! 2026-12-01 while at queue position 1; the 12:34Z pass reported
//! `excluded_label:superseded` and left it, and it merged at 12:38Z.
//!
//! On every pass, for every open pull request on the base that carries a hold
//! label and is queued or armed, the steward withdraws that admission,
//! whoever owns the pull request and whether or not its head is approved:
//!
//! 1. take the PR mutation guard, whose `started` audit record is the durable
//!    write-ahead intent (a crash after it leaves the mutation `uncertain`,
//!    which blocks every later mutation of that pull request until it is
//!    reconciled);
//! 2. read the pull request's live state and labels, uncached, immediately
//!    before writing. Nothing is written when that read fails, when the hold
//!    label is gone, when the pull request already merged or closed, or when
//!    its queue entry is `LOCKED` (GitHub is merging that group now);
//! 3. record a pending comment in the steward ledger, and save it;
//! 4. disarm the request, then remove the entry, on the same guarded internal
//!    path the unapproved-admission sweep uses;
//! 5. read the same state again: the withdrawal counts only when that read
//!    shows the pull request neither queued nor armed. A pull request GitHub
//!    merged in the meantime is reported as `held_merged_before_withdrawal`;
//! 6. post a comment that names the label and the pass, then drop the
//!    pending record. A pending record a crash left behind is posted on a
//!    later pass, once, checked against a marker in the comment body.
//!
//! This is a restriction (autonomy group A): it is not governed by
//! `[merge_steward] unapproved_dequeue`, counts toward no per-pass dequeue
//! cap, and no autonomy mode or clamp lowers it. A dry run reports
//! `would_disarm_held:<label>:<head>` and `would_dequeue_held:<label>:<head>`
//! and changes nothing.
//!
//! The withdrawal runs on the steward's pass, so a label applied between two
//! passes can still lose to a merge group that completes first: the window is
//! the tick interval plus the pass time (about 11 minutes on m3).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{
    GitHubActions, MutationApplyContext, ObservedPr, RepoObservation, StewardLedger, Value,
    acquire_pr_mutation_guard, exact_head_merge::disarm_under_guard,
    unapproved_admission::dequeue_under_guard,
};
use crate::auto_arm::first_graphql_error;

/// The ledger action recorded for each disarm.
const DISARM_AUDIT: &str = "disarm_held_auto_merge";
/// The ledger action recorded for each dequeue.
const DEQUEUE_AUDIT: &str = "dequeue_held_queue_entry";
/// Marker that identifies a withdrawal comment for one head; see
/// [`comment_marker`].
const MARKER_PREFIX: &str = "<!-- shipyard:held-withdrawal ";

/// The live state the withdrawal is decided on, read fresh: GraphQL answers
/// are never pass-cached or admission-cached.
pub(super) const HELD_STATE_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){number state headRefOid isInMergeQueue mergeQueueEntry{state} autoMergeRequest{enabledAt} labels(first:100){pageInfo{hasNextPage} nodes{name}}}}}";

/// A withdrawal whose comment is still owed, keyed `repo#pr:head`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct PendingComment {
    pub(super) label: String,
    pub(super) pass: String,
    /// What the readback proved withdrawn: `disarmed`, `dequeued`.
    #[serde(default)]
    pub(super) withdrawn: Vec<String>,
    /// `intent` before the write, `confirmed` once the readback proves it.
    pub(super) phase: String,
    pub(super) at: String,
}

/// Whether the sweep acts on `pr` this pass, from census facts.
pub(super) fn applies(pr: &ObservedPr) -> bool {
    (pr.fact.queue_position.is_some() || pr.fact.auto_merge_active)
        && crate::merge_steward::excluded_admission_label(&pr.fact.labels).is_some()
}

/// The pass identity a comment names: when it started and the binary.
pub(super) fn pass_name(started: DateTime<Utc>) -> String {
    format!(
        "{} (shipyard {})",
        started.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        env!("CARGO_PKG_VERSION")
    )
}

fn key(repo: &str, number: u64, head: &str) -> String {
    format!("{repo}#{number}:{}", head.to_ascii_lowercase())
}

fn comment_marker(repo: &str, number: u64, head: &str) -> String {
    format!("{MARKER_PREFIX}{} -->", key(repo, number, head))
}

/// The live state of one pull request.
#[derive(Debug)]
struct LiveState {
    state: String,
    head: String,
    queued: bool,
    entry_state: Option<String>,
    armed: bool,
    /// The hold label on the live pull request, or `None` when it has none.
    label: Option<String>,
}

/// Read [`HELD_STATE_QUERY`] for `number`. Any read that does not prove
/// every field is an error, never a default.
fn read_live(
    actions: &GitHubActions,
    observation: &RepoObservation,
    number: u64,
) -> Result<LiveState, String> {
    let (owner, name) = observation
        .repo
        .split_once('/')
        .ok_or_else(|| "invalid repository slug".to_owned())?;
    let raw = actions
        .run_gh(&[
            "api".to_owned(),
            "graphql".to_owned(),
            "-f".to_owned(),
            format!("query={HELD_STATE_QUERY}"),
            "-F".to_owned(),
            format!("owner={owner}"),
            "-F".to_owned(),
            format!("name={name}"),
            "-F".to_owned(),
            format!("number={number}"),
        ])
        .map_err(|error| format!("held pull request state unreadable: {error}"))?;
    parse_live(&raw)
}

fn parse_live(raw: &str) -> Result<LiveState, String> {
    let value = serde_json::from_str::<Value>(raw)
        .map_err(|error| format!("held pull request state unreadable: {error}"))?;
    if value.get("errors").is_some_and(|errors| !errors.is_null()) {
        return Err(format!(
            "held pull request state unreadable: {}",
            first_graphql_error(raw).unwrap_or_else(|| "GraphQL errors".to_owned())
        ));
    }
    let pull = value
        .pointer("/data/repository/pullRequest")
        .filter(|pull| pull.is_object())
        .ok_or("held pull request state unreadable: no pull request in the answer")?;
    let text = |name: &str| pull.get(name).and_then(Value::as_str).map(str::to_owned);
    let unreadable = |what: &str| format!("held pull request state unreadable: no {what}");
    let state = text("state").ok_or_else(|| unreadable("state"))?;
    let head = text("headRefOid").ok_or_else(|| unreadable("head"))?;
    let queued = pull
        .get("isInMergeQueue")
        .and_then(Value::as_bool)
        .ok_or_else(|| unreadable("queue membership"))?;
    let armed = match pull.get("autoMergeRequest") {
        Some(Value::Null) => false,
        Some(request) if request.is_object() => true,
        _ => return Err(unreadable("auto-merge state")),
    };
    let entry_state = pull
        .pointer("/mergeQueueEntry/state")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let labels = pull.get("labels").ok_or_else(|| unreadable("labels"))?;
    let names = labels
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| unreadable("labels"))?
        .iter()
        .map(|node| node.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| unreadable("label names"))?;
    let label = crate::merge_steward::excluded_admission_label(&names);
    let more = labels
        .pointer("/pageInfo/hasNextPage")
        .and_then(Value::as_bool)
        .ok_or_else(|| unreadable("label page info"))?;
    if label.is_none() && more {
        // A hold label could be on a page not read: unknown, not absent.
        return Err(
            "held pull request state unreadable: more than 100 labels, none of the first a hold"
                .to_owned(),
        );
    }
    Ok(LiveState {
        state,
        head,
        queued,
        entry_state,
        armed,
        label,
    })
}

/// Why nothing may be written, from the pre-write read.
enum Refusal {
    /// Reported, not an error: the hold was lifted.
    LabelRemoved,
    /// Reported as the PR's error.
    Error(String),
}

fn refusal(live: &LiveState, number: u64) -> Option<Refusal> {
    let Some(_) = &live.label else {
        return Some(Refusal::LabelRemoved);
    };
    if live.state.eq_ignore_ascii_case("MERGED") {
        return Some(Refusal::Error(format!(
            "PR #{number} carries a hold label but GitHub already merged it at {}",
            live.head
        )));
    }
    if !live.state.eq_ignore_ascii_case("OPEN") {
        return Some(Refusal::Error(format!(
            "PR #{number} carries a hold label and is {}; nothing to withdraw",
            live.state
        )));
    }
    if live.queued
        && live
            .entry_state
            .as_deref()
            .is_some_and(|state| state.eq_ignore_ascii_case("LOCKED"))
    {
        return Some(Refusal::Error(format!(
            "PR #{number} carries a hold label but its merge group is LOCKED (GitHub is \
             merging it); not dequeued"
        )));
    }
    None
}

fn comment_body(repo: &str, number: u64, head: &str, pending: &PendingComment) -> String {
    let what = match (
        pending.withdrawn.iter().any(|done| done == "disarmed"),
        pending.withdrawn.iter().any(|done| done == "dequeued"),
    ) {
        (true, true) => {
            "disabled native auto-merge on this pull request and removed it from the merge queue"
        }
        (true, false) => "disabled native auto-merge on this pull request",
        _ => "removed this pull request from the merge queue",
    };
    format!(
        "{marker}\nThe Shipyard steward pass of {pass} {what} at `{head}` because it carries \
         the hold label `{label}`. A hold label denies admission, so admission granted before \
         the label was added is withdrawn too.\n\nRemove `{label}` to let the steward admit \
         this pull request again.",
        marker = comment_marker(repo, number, head),
        pass = pending.pass,
        label = pending.label,
    )
}

fn post_comment(context: &MutationApplyContext<'_>, number: u64, body: &str) -> Result<(), String> {
    super::handoff::run_steward_write(
        context.actions,
        &[
            "api".to_owned(),
            "-X".to_owned(),
            "POST".to_owned(),
            format!(
                "repos/{}/issues/{number}/comments",
                context.observation.repo
            ),
            "-f".to_owned(),
            format!("body={body}"),
        ],
    )
    .map(|_| ())
    .map_err(|error| format!("PR #{number} withdrawal comment not posted: {error}"))
}

fn save(context: &MutationApplyContext<'_>, ledger: &StewardLedger) -> Result<(), String> {
    super::save_ledger(context.ledger_path, ledger).map_err(|error| error.message().to_owned())
}

/// Post the comments a crash left owed for `context`'s repository: each
/// confirmed record whose marker is not already on the pull request. An
/// `intent` record whose pull request left the census is dropped.
pub(super) fn replay_pending(
    context: &MutationApplyContext<'_>,
    ledger: &mut StewardLedger,
) -> Vec<String> {
    let repo = &context.observation.repo;
    let prefix = format!("{repo}#");
    let owed = ledger
        .held_withdrawal_comments
        .iter()
        .filter(|(key, _)| key.starts_with(&prefix))
        .map(|(key, pending)| (key.clone(), pending.clone()))
        .collect::<Vec<_>>();
    let mut errors = Vec::new();
    for (key, pending) in owed {
        let Some((number, head)) = key
            .strip_prefix(&prefix)
            .and_then(|rest| rest.split_once(':'))
            .and_then(|(number, head)| Some((number.parse::<u64>().ok()?, head.to_owned())))
        else {
            ledger.held_withdrawal_comments.remove(&key);
            continue;
        };
        if pending.phase != "confirmed" {
            if !context
                .observation
                .prs
                .iter()
                .any(|pr| pr.fact.number == number)
            {
                ledger.held_withdrawal_comments.remove(&key);
            }
            continue;
        }
        let marker = comment_marker(repo, number, &head);
        let posted = context
            .actions
            .run_gh(&[
                "api".to_owned(),
                format!(
                    "repos/{repo}/issues/{number}/comments?since={}&per_page=100",
                    pending.at
                ),
            ])
            .map_err(|error| error.to_string())
            .and_then(|raw| {
                serde_json::from_str::<Vec<Value>>(&raw).map_err(|error| error.to_string())
            })
            .map(|comments| {
                comments.iter().any(|comment| {
                    comment
                        .get("body")
                        .and_then(Value::as_str)
                        .is_some_and(|body| body.contains(&marker))
                })
            });
        let result = match posted {
            Ok(true) => Ok(()),
            Ok(false) => post_comment(
                context,
                number,
                &comment_body(repo, number, &head, &pending),
            ),
            Err(error) => Err(format!(
                "PR #{number} owed withdrawal comment not checked: {error}"
            )),
        };
        match result {
            Ok(()) => {
                ledger.held_withdrawal_comments.remove(&key);
            }
            Err(error) => errors.push(error),
        }
    }
    if let Err(error) = save(context, ledger) {
        errors.push(error);
    }
    errors
}

/// Withdraw `pr`'s admission because it carries a hold label.
///
/// Returns the per-PR mutation (comma-joined tokens) and error:
/// * `disarmed_held:<label>:<head>` / `would_disarm_held:<label>:<head>`
/// * `dequeued_held:<label>:<head>` / `would_dequeue_held:<label>:<head>`
/// * `held_withdrawal_skipped_label_removed:<head>`: the fresh read found no
///   hold label; nothing written
/// * `held_withdrawal_deferred_unreadable:<head>`: the fresh read failed;
///   nothing written, and the read error is the PR's error
/// * `held_merged_before_withdrawal:<head>`: GitHub merged it first; error
pub(super) fn withdraw(
    context: Option<&MutationApplyContext<'_>>,
    apply: bool,
    pr: &ObservedPr,
    pass: &str,
    ledger: &mut StewardLedger,
) -> (Option<String>, Option<String>) {
    let census_head = &pr.fact.head_sha;
    let census_label =
        crate::merge_steward::excluded_admission_label(&pr.fact.labels).unwrap_or_default();
    if !apply {
        let planned = [
            pr.fact
                .auto_merge_active
                .then(|| format!("would_disarm_held:{census_label}:{census_head}")),
            pr.fact
                .queue_position
                .map(|_| format!("would_dequeue_held:{census_label}:{census_head}")),
        ];
        let planned = planned.into_iter().flatten().collect::<Vec<_>>();
        return ((!planned.is_empty()).then(|| planned.join(",")), None);
    }
    let Some(context) = context else {
        return (
            None,
            Some("held admission withdrawal requires mutation control".to_owned()),
        );
    };
    let guard = match acquire_pr_mutation_guard(
        context.mutation_control,
        context.observation,
        pr,
        "runner steward withdraw admission of a held pull request",
    ) {
        Ok(guard) => guard,
        Err(error) => return (None, Some(error)),
    };
    let (mutation, error, outcome) = withdraw_under_guard(context, pr, pass, ledger);
    match (guard.finish(outcome), error) {
        (Ok(()), error) => (mutation, error),
        (Err(audit), None) => (mutation, Some(format!("mutation audit failed: {audit}"))),
        (Err(audit), Some(error)) => (
            mutation,
            Some(format!("{error}; mutation audit also failed: {audit}")),
        ),
    }
}

#[allow(clippy::too_many_lines)] // One guarded read, write, readback and comment.
fn withdraw_under_guard(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    pass: &str,
    ledger: &mut StewardLedger,
) -> (Option<String>, Option<String>, &'static str) {
    let number = pr.fact.number;
    let repo = &context.observation.repo;
    // Honour the label at write time: read it again, uncached, now.
    let live = match read_live(context.actions, context.observation, number) {
        Ok(live) => live,
        Err(error) => {
            return (
                Some(format!(
                    "held_withdrawal_deferred_unreadable:{}",
                    pr.fact.head_sha
                )),
                Some(format!(
                    "PR #{number} held withdrawal not attempted: {error}"
                )),
                "held_withdrawal_deferred",
            );
        }
    };
    match refusal(&live, number) {
        Some(Refusal::LabelRemoved) => {
            return (
                Some(format!(
                    "held_withdrawal_skipped_label_removed:{}",
                    live.head
                )),
                None,
                "held_withdrawal_skipped",
            );
        }
        Some(Refusal::Error(error)) => {
            let token = if live.state.eq_ignore_ascii_case("MERGED") {
                format!("held_merged_before_withdrawal:{}", live.head)
            } else {
                format!("held_withdrawal_refused:{}", live.head)
            };
            return (Some(token), Some(error), "held_withdrawal_refused");
        }
        None => {}
    }
    if !live.queued && !live.armed {
        return (None, None, "held_withdrawal_nothing_in_flight");
    }
    let label = live.label.clone().unwrap_or_default();
    let head = live.head.clone();
    let pending_key = key(repo, number, &head);
    let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    ledger.held_withdrawal_comments.insert(
        pending_key.clone(),
        PendingComment {
            label: label.clone(),
            pass: pass.to_owned(),
            withdrawn: Vec::new(),
            phase: "intent".to_owned(),
            at: now,
        },
    );
    if let Err(error) = save(context, ledger) {
        ledger.held_withdrawal_comments.remove(&pending_key);
        return (
            None,
            Some(format!(
                "PR #{number} held withdrawal intent not saved: {error}"
            )),
            "held_withdrawal_failed",
        );
    }
    let mut failure = None;
    // Disarm first, so an arm left behind cannot re-enqueue the head.
    if live.armed
        && let Err(error) = disarm_under_guard(context, pr, ledger, DISARM_AUDIT)
    {
        failure = Some(format!("{error} (disarming because of `{label}`)"));
    }
    if failure.is_none()
        && live.queued
        && let Err(error) = dequeue_under_guard(context, pr, &head, ledger, DEQUEUE_AUDIT)
    {
        failure = Some(format!("{error} (dequeuing because of `{label}`)"));
    }
    // The authoritative readback.
    let after = read_live(context.actions, context.observation, number);
    let mut tokens = Vec::new();
    let mut withdrawn = Vec::new();
    let error = match after {
        Err(error) => Some(format!(
            "PR #{number} held withdrawal not confirmed: {error}{}",
            failure
                .map(|failure| format!("; {failure}"))
                .unwrap_or_default()
        )),
        Ok(after) if after.state.eq_ignore_ascii_case("MERGED") => {
            tokens.push(format!("held_merged_before_withdrawal:{head}"));
            Some(format!(
                "PR #{number} carries `{label}` but GitHub merged it before the withdrawal took \
                 effect"
            ))
        }
        Ok(after) => {
            if live.armed && !after.armed {
                withdrawn.push("disarmed".to_owned());
                tokens.push(format!("disarmed_held:{label}:{head}"));
            }
            if live.queued && !after.queued {
                withdrawn.push("dequeued".to_owned());
                tokens.push(format!("dequeued_held:{label}:{head}"));
            }
            match (failure, after.armed || after.queued) {
                (Some(failure), _) => Some(failure),
                (None, true) => Some(format!(
                    "PR #{number} still {} after the held withdrawal",
                    if after.queued { "queued" } else { "armed" }
                )),
                (None, false) => None,
            }
        }
    };
    if withdrawn.is_empty() {
        ledger.held_withdrawal_comments.remove(&pending_key);
        let _ = save(context, ledger);
        let mutation = (!tokens.is_empty()).then(|| tokens.join(","));
        return (mutation, error, "held_withdrawal_failed");
    }
    let mut pending = ledger
        .held_withdrawal_comments
        .get(&pending_key)
        .cloned()
        .unwrap_or_default();
    pending.withdrawn = withdrawn;
    "confirmed".clone_into(&mut pending.phase);
    ledger
        .held_withdrawal_comments
        .insert(pending_key.clone(), pending.clone());
    let mut error = error;
    let mut append = |next: String| {
        error = Some(match error.take() {
            Some(prior) => format!("{prior}; {next}"),
            None => next,
        });
    };
    if let Err(save_error) = save(context, ledger) {
        append(save_error);
    }
    match post_comment(
        context,
        number,
        &comment_body(repo, number, &head, &pending),
    ) {
        Ok(()) => {
            ledger.held_withdrawal_comments.remove(&pending_key);
            if let Err(save_error) = save(context, ledger) {
                append(save_error);
            }
        }
        // Owed: the next pass posts it (`replay_pending`).
        Err(comment_error) => append(comment_error),
    }
    let outcome = if error.is_some() {
        "held_withdrawal_partial"
    } else {
        "held_admission_withdrawn"
    };
    (Some(tokens.join(",")), error, outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(labels: &str, more: bool) -> String {
        format!(
            r#"{{"data":{{"repository":{{"pullRequest":{{"number":1,"state":"OPEN","headRefOid":"a","isInMergeQueue":true,"mergeQueueEntry":{{"state":"QUEUED"}},"autoMergeRequest":null,"labels":{{"pageInfo":{{"hasNextPage":{more}}},"nodes":[{labels}]}}}}}}}}}}"#
        )
    }

    #[test]
    fn a_label_page_that_may_hide_a_hold_is_unreadable() {
        assert!(parse_live(&answer(r#"{"name":"x"}"#, true)).is_err());
        let found = parse_live(&answer(r#"{"name":"superseded"}"#, true)).expect("read");
        assert_eq!(found.label.as_deref(), Some("superseded"));
        let none = parse_live(&answer(r#"{"name":"x"}"#, false)).expect("read");
        assert_eq!(none.label, None);
    }

    #[test]
    fn a_missing_field_is_unreadable_never_a_default() {
        let raw = answer("", false).replace(r#""autoMergeRequest":null,"#, "");
        assert!(parse_live(&raw).is_err());
        assert!(parse_live(r#"{"errors":[{"message":"x"}],"data":null}"#).is_err());
        assert!(parse_live(r#"{"data":{"repository":{"pullRequest":null}}}"#).is_err());
    }
}
