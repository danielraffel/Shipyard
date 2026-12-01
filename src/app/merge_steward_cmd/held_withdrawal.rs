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
//! 1. settle an `uncertain` withdrawal a killed pass left for this pull
//!    request from a fresh read (a withdrawal is idempotent: neither queued
//!    nor armed is `accepted`, anything else `rejected` and retried now), so
//!    a crash never blocks the retry;
//! 2. take the PR mutation guard, whose `started` audit record is the durable
//!    write-ahead intent;
//! 3. read the pull request's live state and labels, uncached, bound to the
//!    census node ID. Nothing is written when that read fails, when the hold
//!    label is gone (the unapproved-admission sweep then judges the pull
//!    request as usual), or when the pull request already merged or closed;
//! 4. record the planned writes in the steward ledger (`intent`), and save;
//! 5. disarm the request, then read again and remove the entry whenever the
//!    pull request is queued (including an arm GitHub consumed into a queue
//!    entry meanwhile, and whether or not the disarm succeeded). A `LOCKED`
//!    entry is attempted too: GitHub decides whether it can still leave;
//! 6. read the same state again. A write counts only when GitHub accepted it
//!    and that read shows its effect. An unreadable readback after an
//!    accepted write keeps the `intent` record; a pull request GitHub merged
//!    anyway is recorded durably (`held_merged_despite_label` in the ledger
//!    audit) and reported;
//! 7. release the guard, then post one comment naming the label and the pass,
//!    at most once per head and label.
//!
//! At the start of the next pass, [`replay_pending`] settles what a crash or
//! a failed read left: an `intent` record is decided from one live read
//! (neither queued nor armed with the label present posts the comment; still
//! queued or armed drops it, and the withdrawal runs again; unreadable keeps
//! it), and a `confirmed` one whose comment did not post is posted after a
//! marker check.
//!
//! This is a restriction (autonomy group A): it is not governed by
//! `[merge_steward] unapproved_dequeue`, counts toward no per-pass dequeue
//! cap, and the host clamp does not lower it. A central `merge_queue/HOLD`
//! does stop it, as it stops every guarded mutation. A dry run reports
//! `would_disarm_held:<label>:<head>` and `would_dequeue_held:<label>:<head>`
//! and changes nothing.
//!
//! The withdrawal runs on the steward's pass, so a label applied between two
//! passes can still lose to a merge group that completes first: the window
//! is one tick plus one pass, about 12 minutes on m3.

use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};

use super::{
    GitHubActions, MutationApplyContext, ObservedPr, RepoObservation, StewardLedger, Value,
    acquire_pr_mutation_guard, exact_head_merge::disarm_under_guard, record_audit,
    unapproved_admission::dequeue_under_guard,
};
use crate::auto_arm::first_graphql_error;
use crate::merge_queue_control::UncertainVerdict;

/// The guard action of a withdrawal; [`settle_uncertain`] settles only it.
pub(super) const GUARD_ACTION: &str = "runner steward withdraw admission of a held pull request";
/// The ledger action recorded for each disarm.
const DISARM_AUDIT: &str = "disarm_held_auto_merge";
/// The ledger action recorded for each dequeue.
const DEQUEUE_AUDIT: &str = "dequeue_held_queue_entry";
/// The ledger action recorded when a held pull request merged anyway.
pub(super) const MERGED_AUDIT: &str = "held_merged_despite_label";
/// Marker that identifies a withdrawal comment for one head and label.
const MARKER_PREFIX: &str = "<!-- shipyard:held-withdrawal ";
/// How far before its recorded time a replay looks for an earlier comment,
/// so a steward clock ahead of GitHub's never hides one.
const SINCE_MARGIN_MINUTES: i64 = 10;
/// Ledger phase before the writes are proven.
const INTENT: &str = "intent";
/// Ledger phase once a readback proved the writes; the comment is owed.
const CONFIRMED: &str = "confirmed";

/// The live state the withdrawal is decided on, read fresh: GraphQL answers
/// are never pass-cached or admission-cached.
pub(super) const HELD_STATE_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){id number state headRefOid isInMergeQueue mergeQueueEntry{state} autoMergeRequest{enabledAt} labels(first:100){pageInfo{hasNextPage} nodes{name}}}}}";

/// A withdrawal not yet settled, keyed `repo#pr:head`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct PendingComment {
    pub(super) label: String,
    pub(super) pass: String,
    /// What the writes withdraw: `disarmed`, `dequeued`. Planned under
    /// [`INTENT`], proven under [`CONFIRMED`].
    #[serde(default)]
    pub(super) withdrawn: Vec<String>,
    /// [`INTENT`] or [`CONFIRMED`].
    pub(super) phase: String,
    /// RFC 3339, the steward's clock.
    pub(super) at: String,
}

/// What [`withdraw`] did for one pull request.
#[derive(Debug, Default)]
pub(super) struct Withdrawal {
    pub(super) mutation: Option<String>,
    pub(super) error: Option<String>,
    /// The fresh read found no hold label: nothing was written, and the
    /// pull request should be judged as if it had none.
    pub(super) label_removed: bool,
}

/// Whether the sweep acts on `pr` this pass, from census facts.
pub(super) fn applies(pr: &ObservedPr) -> bool {
    (pr.fact.queue_position.is_some() || pr.fact.auto_merge_active)
        && crate::merge_steward::excluded_admission_label(&pr.fact.labels).is_some()
}

/// The pass identity a comment names: when it started and the binary.
pub(super) fn pass_name(started: chrono::DateTime<Utc>) -> String {
    format!(
        "{} (shipyard {})",
        started.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        env!("CARGO_PKG_VERSION")
    )
}

fn key(repo: &str, number: u64, head: &str) -> String {
    format!("{repo}#{number}:{}", head.to_ascii_lowercase())
}

fn commented_key(repo: &str, number: u64, head: &str, label: &str) -> String {
    format!("{}|{}", key(repo, number, head), label.to_ascii_lowercase())
}

fn comment_marker(repo: &str, number: u64, head: &str, label: &str) -> String {
    format!(
        "{MARKER_PREFIX}{} -->",
        commented_key(repo, number, head, label)
    )
}

/// The live state of one pull request.
#[derive(Debug)]
struct LiveState {
    state: String,
    head: String,
    queued: bool,
    armed: bool,
    /// The hold label on the live pull request, or `None` when it has none.
    label: Option<String>,
}

impl LiveState {
    fn merged(&self) -> bool {
        self.state.eq_ignore_ascii_case("MERGED")
    }
}

/// Read [`HELD_STATE_QUERY`] for `pr`. Any read that does not prove every
/// field, or that names another pull request than the census node, is an
/// error, never a default.
fn read_live(
    actions: &GitHubActions,
    observation: &RepoObservation,
    pr: &ObservedPr,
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
            format!("number={}", pr.fact.number),
        ])
        .map_err(|error| format!("held pull request state unreadable: {error}"))?;
    parse_live(&raw, pr.fact.number, &pr.node_id)
}

fn parse_live(raw: &str, number: u64, node_id: &str) -> Result<LiveState, String> {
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
    // Bind the read to the node every write targets.
    if pull.get("number").and_then(Value::as_u64) != Some(number)
        || node_id.is_empty()
        || text("id").as_deref() != Some(node_id)
    {
        return Err(format!(
            "held pull request state unreadable: the answer is not PR #{number} (node {node_id})"
        ));
    }
    let state = text("state").ok_or_else(|| unreadable("state"))?;
    let head = text("headRefOid").ok_or_else(|| unreadable("head"))?;
    let queued = pull
        .get("isInMergeQueue")
        .and_then(Value::as_bool)
        .ok_or_else(|| unreadable("queue membership"))?;
    if queued
        && pull
            .pointer("/mergeQueueEntry/state")
            .and_then(Value::as_str)
            .is_none()
    {
        return Err(unreadable("queue entry state"));
    }
    let armed = match pull.get("autoMergeRequest") {
        Some(Value::Null) => false,
        Some(request) if request.is_object() => true,
        _ => return Err(unreadable("auto-merge state")),
    };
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
        armed,
        label,
    })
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
        marker = comment_marker(repo, number, head, &pending.label),
        pass = pending.pass,
        label = pending.label,
    )
}

fn save(context: &MutationApplyContext<'_>, ledger: &StewardLedger) -> Result<(), String> {
    super::save_ledger(context.ledger_path, ledger).map_err(|error| error.message().to_owned())
}

/// Record durably that `pr` merged while it carried `label`.
fn record_merged(
    context: &MutationApplyContext<'_>,
    ledger: &mut StewardLedger,
    number: u64,
    head: &str,
    label: &str,
) -> String {
    record_audit(
        ledger,
        &context.observation.repo,
        &format!("pr:{number}:{head}"),
        &format!("{MERGED_AUDIT}:{label}"),
    );
    let saved = save(context, ledger)
        .err()
        .map(|error| format!("; the record was not saved: {error}"))
        .unwrap_or_default();
    format!(
        "PR #{number} carries `{label}` but GitHub merged it at {head} before the withdrawal \
         took effect{saved}"
    )
}

/// Whether a comment with `marker` exists on PR `number` since `at` minus
/// [`SINCE_MARGIN_MINUTES`].
fn already_commented(
    context: &MutationApplyContext<'_>,
    number: u64,
    at: &str,
    marker: &str,
) -> Result<bool, String> {
    let since = chrono::DateTime::parse_from_rfc3339(at)
        .map_or_else(|_| Utc::now(), |at| at.with_timezone(&Utc))
        - Duration::minutes(SINCE_MARGIN_MINUTES);
    let raw = context
        .actions
        .run_gh(&[
            "api".to_owned(),
            format!(
                "repos/{}/issues/{number}/comments?since={}&per_page=100",
                context.observation.repo,
                since.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            ),
        ])
        .map_err(|error| format!("PR #{number} owed withdrawal comment not checked: {error}"))?;
    let comments = serde_json::from_str::<Vec<Value>>(&raw)
        .map_err(|error| format!("PR #{number} owed withdrawal comment not checked: {error}"))?;
    Ok(comments.iter().any(|comment| {
        comment
            .get("body")
            .and_then(Value::as_str)
            .is_some_and(|body| body.contains(marker))
    }))
}

/// Post the comment the confirmed record `pending_key` owes, at most once
/// per head and label; `check_marker` reads the thread first (a replay).
fn post_owed(
    context: &MutationApplyContext<'_>,
    ledger: &mut StewardLedger,
    pending_key: &str,
    number: u64,
    head: &str,
    check_marker: bool,
) -> Result<(), String> {
    let repo = &context.observation.repo;
    let Some(pending) = ledger.held_withdrawal_comments.get(pending_key).cloned() else {
        return Ok(());
    };
    let once = commented_key(repo, number, head, &pending.label);
    let posted = ledger.held_withdrawal_commented.contains_key(&once)
        || (check_marker
            && already_commented(
                context,
                number,
                &pending.at,
                &comment_marker(repo, number, head, &pending.label),
            )?);
    if !posted {
        super::handoff::run_steward_write(
            context.actions,
            &[
                "api".to_owned(),
                "-X".to_owned(),
                "POST".to_owned(),
                format!("repos/{repo}/issues/{number}/comments"),
                "-f".to_owned(),
                format!("body={}", comment_body(repo, number, head, &pending)),
            ],
        )
        .map_err(|error| format!("PR #{number} withdrawal comment not posted: {error}"))?;
    }
    ledger.held_withdrawal_comments.remove(pending_key);
    ledger
        .held_withdrawal_commented
        .insert(once, Utc::now().to_rfc3339());
    save(context, ledger)
}

/// Drop the once-per-head-and-label comment records of pull requests that
/// left the census or moved to another head.
pub(super) fn prune(ledger: &mut StewardLedger, observation: &RepoObservation) {
    let prefix = format!("{}#", observation.repo);
    ledger.held_withdrawal_commented.retain(|key, _| {
        let Some(rest) = key.strip_prefix(&prefix) else {
            return true;
        };
        let Some((number, rest)) = rest.split_once(':') else {
            return false;
        };
        let head = rest.split('|').next().unwrap_or_default();
        observation.prs.iter().any(|pr| {
            pr.fact.number.to_string() == number && pr.fact.head_sha.eq_ignore_ascii_case(head)
        })
    });
}

/// Settle what an earlier pass left for `context`'s repository: decide each
/// `intent` record from one live read, and post each owed comment.
pub(super) fn replay_pending(
    context: &MutationApplyContext<'_>,
    ledger: &mut StewardLedger,
) -> Vec<String> {
    let repo = context.observation.repo.clone();
    let prefix = format!("{repo}#");
    let owed = ledger
        .held_withdrawal_comments
        .iter()
        .filter(|(key, _)| key.starts_with(&prefix))
        .map(|(key, pending)| (key.clone(), pending.clone()))
        .collect::<Vec<_>>();
    let mut errors = Vec::new();
    for (pending_key, pending) in owed {
        let Some((number, head)) = pending_key
            .strip_prefix(&prefix)
            .and_then(|rest| rest.split_once(':'))
            .and_then(|(number, head)| Some((number.parse::<u64>().ok()?, head.to_owned())))
        else {
            ledger.held_withdrawal_comments.remove(&pending_key);
            continue;
        };
        if pending.phase != CONFIRMED {
            let Some(pr) = context
                .observation
                .prs
                .iter()
                .find(|pr| pr.fact.number == number)
            else {
                // Merged or closed since: nothing left to settle here.
                ledger.held_withdrawal_comments.remove(&pending_key);
                continue;
            };
            match read_live(context.actions, context.observation, pr) {
                Err(error) => {
                    errors.push(format!("PR #{number} withdrawal not settled: {error}"));
                    continue;
                }
                Ok(live)
                    if live.label.is_some()
                        && !live.queued
                        && !live.armed
                        && !live.merged()
                        && !pending.withdrawn.is_empty() =>
                {
                    if let Some(record) = ledger.held_withdrawal_comments.get_mut(&pending_key) {
                        CONFIRMED.clone_into(&mut record.phase);
                    }
                }
                Ok(_) => {
                    // Still queued or armed (the withdrawal runs again this
                    // pass), the label is gone, or nothing was planned.
                    ledger.held_withdrawal_comments.remove(&pending_key);
                    continue;
                }
            }
        }
        if let Err(error) = post_owed(context, ledger, &pending_key, number, &head, true) {
            errors.push(error);
        }
    }
    if let Err(error) = save(context, ledger) {
        errors.push(error);
    }
    errors
}

/// Settle an `uncertain` withdrawal a killed pass left, from a fresh read of
/// the pull request it names, so it never blocks that pull request's guard.
///
/// `only` limits it to one pull request (the guard about to be taken);
/// `None` settles every such entry for the repository, including those on a
/// pull request no longer queued or armed, which [`withdraw`] never reaches.
fn settle_uncertain_for(
    context: &MutationApplyContext<'_>,
    only: Option<&ObservedPr>,
) -> Result<(), String> {
    let control = context.mutation_control;
    crate::merge_queue_control::reconcile_uncertain_actions(
        &control.state_dir,
        &control.global_dir,
        &context.observation.repo,
        &context.observation.base,
        |action| action == GUARD_ACTION,
        |entry| {
            let Some(number) = entry.get("pr").and_then(Value::as_u64) else {
                return UncertainVerdict::Unresolved("no pull request recorded".to_owned());
            };
            if only.is_some_and(|pr| pr.fact.number != number) {
                return UncertainVerdict::Unresolved("another pull request".to_owned());
            }
            let Some(pr) = context
                .observation
                .prs
                .iter()
                .find(|pr| pr.fact.number == number)
            else {
                return UncertainVerdict::Unresolved(format!(
                    "PR #{number} is not in this pass's census"
                ));
            };
            match read_live(context.actions, context.observation, pr) {
                Err(error) => UncertainVerdict::Unresolved(error),
                Ok(live) if !live.queued && !live.armed => UncertainVerdict::Accepted(
                    "held withdrawal: live read shows neither queued nor armed".to_owned(),
                ),
                Ok(_) => UncertainVerdict::Rejected(
                    "held withdrawal: live read shows it still queued or armed; retried".to_owned(),
                ),
            }
        },
    )
    .map(|_| ())
}

fn settle_uncertain(context: &MutationApplyContext<'_>, pr: &ObservedPr) -> Result<(), String> {
    settle_uncertain_for(context, Some(pr))
}

/// Settle every uncertain withdrawal of this repository, once per pass, before
/// any pull request is judged. A pass killed after its dequeue or disarm
/// landed leaves the pull request neither queued nor armed, so [`applies`] is
/// false for it and [`withdraw`] never settles the entry; without this the
/// control lock refuses every later mutation of that pull request.
pub(super) fn settle_all_uncertain(context: &MutationApplyContext<'_>) -> Result<(), String> {
    settle_uncertain_for(context, None)
}

/// Withdraw `pr`'s admission because it carries a hold label.
///
/// Mutation tokens (comma-joined):
/// * `disarmed_held:<label>:<head>` / `would_disarm_held:<label>:<head>`
/// * `dequeued_held:<label>:<head>` / `would_dequeue_held:<label>:<head>`
/// * `held_withdrawal_skipped_label_removed:<head>`: no hold label on the
///   fresh read; nothing written ([`Withdrawal::label_removed`])
/// * `held_withdrawal_deferred_unreadable:<head>`: the fresh read failed;
///   nothing written, and the read error is the PR's error
/// * `held_merged_before_withdrawal:<head>`: GitHub merged it first; error
pub(super) fn withdraw(
    context: Option<&MutationApplyContext<'_>>,
    apply: bool,
    pr: &ObservedPr,
    pass: &str,
    ledger: &mut StewardLedger,
) -> Withdrawal {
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
        return Withdrawal {
            mutation: (!planned.is_empty()).then(|| planned.join(",")),
            ..Withdrawal::default()
        };
    }
    let Some(context) = context else {
        return Withdrawal {
            error: Some("held admission withdrawal requires mutation control".to_owned()),
            ..Withdrawal::default()
        };
    };
    let settle_error = settle_uncertain(context, pr).err();
    let guard = match acquire_pr_mutation_guard(
        context.mutation_control,
        context.observation,
        pr,
        GUARD_ACTION,
    ) {
        Ok(guard) => guard,
        Err(error) => {
            return Withdrawal {
                error: Some(match settle_error {
                    Some(settle) => format!("{error}; {settle}"),
                    None => error,
                }),
                ..Withdrawal::default()
            };
        }
    };
    let (mut result, outcome, owed) = withdraw_under_guard(context, pr, pass, ledger);
    let append = |result: &mut Withdrawal, next: String| {
        result.error = Some(match result.error.take() {
            Some(prior) => format!("{prior}; {next}"),
            None => next,
        });
    };
    if let Err(audit) = guard.finish(outcome) {
        append(&mut result, format!("mutation audit failed: {audit}"));
    }
    // The comment is a GitHub write the guard does not need to cover.
    if let Some((pending_key, head)) = owed
        && let Err(error) = post_owed(context, ledger, &pending_key, pr.fact.number, &head, false)
    {
        append(&mut result, error);
    }
    result
}

#[allow(clippy::too_many_lines)] // One guarded read, write and readback.
fn withdraw_under_guard(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    pass: &str,
    ledger: &mut StewardLedger,
) -> (Withdrawal, &'static str, Option<(String, String)>) {
    let number = pr.fact.number;
    let repo = &context.observation.repo;
    // Honour the label at write time: read it again, uncached, now.
    let live = match read_live(context.actions, context.observation, pr) {
        Ok(live) => live,
        Err(error) => {
            return (
                Withdrawal {
                    mutation: Some(format!(
                        "held_withdrawal_deferred_unreadable:{}",
                        pr.fact.head_sha
                    )),
                    error: Some(format!(
                        "PR #{number} held withdrawal not attempted: {error}"
                    )),
                    label_removed: false,
                },
                "held_withdrawal_deferred",
                None,
            );
        }
    };
    let Some(label) = live.label.clone() else {
        return (
            Withdrawal {
                mutation: Some(format!(
                    "held_withdrawal_skipped_label_removed:{}",
                    live.head
                )),
                error: None,
                label_removed: true,
            },
            "held_withdrawal_skipped",
            None,
        );
    };
    let head = live.head.clone();
    if live.merged() {
        let error = record_merged(context, ledger, number, &head, &label);
        return (
            Withdrawal {
                mutation: Some(format!("held_merged_before_withdrawal:{head}")),
                error: Some(error),
                label_removed: false,
            },
            "held_withdrawal_refused",
            None,
        );
    }
    if !live.state.eq_ignore_ascii_case("OPEN") {
        return (
            Withdrawal {
                mutation: Some(format!("held_withdrawal_refused:{head}")),
                error: Some(format!(
                    "PR #{number} carries a hold label and is {}; nothing to withdraw",
                    live.state
                )),
                label_removed: false,
            },
            "held_withdrawal_refused",
            None,
        );
    }
    if !live.queued && !live.armed {
        return (
            Withdrawal::default(),
            "held_withdrawal_nothing_in_flight",
            None,
        );
    }
    let pending_key = key(repo, number, &head);
    let plan = |armed: bool, queued: bool| {
        [
            armed.then(|| "disarmed".to_owned()),
            queued.then(|| "dequeued".to_owned()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
    };
    ledger.held_withdrawal_comments.insert(
        pending_key.clone(),
        PendingComment {
            label: label.clone(),
            pass: pass.to_owned(),
            withdrawn: plan(live.armed, live.queued),
            phase: INTENT.to_owned(),
            at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        },
    );
    if let Err(error) = save(context, ledger) {
        ledger.held_withdrawal_comments.remove(&pending_key);
        return (
            Withdrawal {
                error: Some(format!(
                    "PR #{number} held withdrawal intent not saved: {error}"
                )),
                ..Withdrawal::default()
            },
            "held_withdrawal_failed",
            None,
        );
    }
    let mut failures = Vec::new();
    let mut tokens = Vec::new();
    // Disarm first, so an arm left behind cannot re-enqueue the head.
    let disarm_accepted = live.armed
        && match disarm_under_guard(context, pr, ledger, DISARM_AUDIT) {
            Ok(()) => true,
            Err(error) => {
                failures.push(format!("{error} (disarming because of `{label}`)"));
                false
            }
        };
    // Queued now? The pre-read, or an arm GitHub consumed into an entry
    // between that read and the disarm.
    let mut queued = live.queued;
    if live.armed && !queued {
        match read_live(context.actions, context.observation, pr) {
            Ok(mid) if mid.merged() => {
                failures.push(record_merged(context, ledger, number, &head, &label));
                tokens.push(format!("held_merged_before_withdrawal:{head}"));
                ledger.held_withdrawal_comments.remove(&pending_key);
                let _ = save(context, ledger);
                return (
                    Withdrawal {
                        mutation: Some(tokens.join(",")),
                        error: Some(failures.join("; ")),
                        label_removed: false,
                    },
                    "held_withdrawal_failed",
                    None,
                );
            }
            Ok(mid) => queued = mid.queued,
            Err(error) => failures.push(format!("PR #{number} queue state not re-read: {error}")),
        }
        if queued && let Some(record) = ledger.held_withdrawal_comments.get_mut(&pending_key) {
            record.withdrawn = plan(true, true);
            if let Err(error) = save(context, ledger) {
                failures.push(error);
            }
        }
    }
    // The urgent half: never gated on the disarm. A LOCKED entry is
    // attempted too, and GitHub decides.
    let dequeue_accepted = queued
        && match dequeue_under_guard(context, pr, &head, ledger, DEQUEUE_AUDIT) {
            Ok(()) => true,
            Err(error) => {
                failures.push(format!("{error} (dequeuing because of `{label}`)"));
                false
            }
        };
    // The authoritative readback.
    let mut withdrawn = Vec::new();
    match read_live(context.actions, context.observation, pr) {
        Err(error) => {
            failures.push(format!(
                "PR #{number} held withdrawal not confirmed: {error}"
            ));
            if disarm_accepted || dequeue_accepted {
                // Keep the intent: the next pass settles it from one read.
                if let Err(error) = save(context, ledger) {
                    failures.push(error);
                }
                tokens.push(format!("held_withdrawal_unconfirmed:{head}"));
            } else {
                ledger.held_withdrawal_comments.remove(&pending_key);
                let _ = save(context, ledger);
            }
        }
        Ok(after) if after.merged() => {
            failures.push(record_merged(context, ledger, number, &head, &label));
            tokens.push(format!("held_merged_before_withdrawal:{head}"));
            ledger.held_withdrawal_comments.remove(&pending_key);
            let _ = save(context, ledger);
        }
        Ok(after) => {
            if disarm_accepted && !after.armed {
                withdrawn.push("disarmed".to_owned());
                tokens.push(format!("disarmed_held:{label}:{head}"));
            }
            if dequeue_accepted && !after.queued {
                withdrawn.push("dequeued".to_owned());
                tokens.push(format!("dequeued_held:{label}:{head}"));
            }
            if after.queued || after.armed {
                failures.push(format!(
                    "PR #{number} still {} after the held withdrawal",
                    if after.queued { "queued" } else { "armed" }
                ));
            }
            if withdrawn.is_empty() {
                ledger.held_withdrawal_comments.remove(&pending_key);
            } else if let Some(record) = ledger.held_withdrawal_comments.get_mut(&pending_key) {
                record.withdrawn.clone_from(&withdrawn);
                CONFIRMED.clone_into(&mut record.phase);
            }
            if let Err(error) = save(context, ledger) {
                failures.push(error);
            }
        }
    }
    let outcome = match (withdrawn.is_empty(), failures.is_empty()) {
        (false, true) => "held_admission_withdrawn",
        (false, false) => "held_withdrawal_partial",
        (true, _) => "held_withdrawal_failed",
    };
    (
        Withdrawal {
            mutation: (!tokens.is_empty()).then(|| tokens.join(",")),
            error: (!failures.is_empty()).then(|| failures.join("; ")),
            label_removed: false,
        },
        outcome,
        (!withdrawn.is_empty()).then_some((pending_key, head)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const NODE: &str = "PR_kw1";

    fn answer(labels: &str, more: bool) -> String {
        format!(
            r#"{{"data":{{"repository":{{"pullRequest":{{"id":"{NODE}","number":1,"state":"OPEN","headRefOid":"a","isInMergeQueue":true,"mergeQueueEntry":{{"state":"QUEUED"}},"autoMergeRequest":null,"labels":{{"pageInfo":{{"hasNextPage":{more}}},"nodes":[{labels}]}}}}}}}}}}"#
        )
    }

    #[test]
    fn a_label_page_that_may_hide_a_hold_is_unreadable() {
        assert!(parse_live(&answer(r#"{"name":"x"}"#, true), 1, NODE).is_err());
        let found = parse_live(&answer(r#"{"name":"superseded"}"#, true), 1, NODE).expect("read");
        assert_eq!(found.label.as_deref(), Some("superseded"));
        let none = parse_live(&answer(r#"{"name":"x"}"#, false), 1, NODE).expect("read");
        assert_eq!(none.label, None);
    }

    #[test]
    fn a_missing_field_is_unreadable_never_a_default() {
        let raw = answer("", false).replace(r#""autoMergeRequest":null,"#, "");
        assert!(parse_live(&raw, 1, NODE).is_err());
        assert!(parse_live(r#"{"errors":[{"message":"x"}],"data":null}"#, 1, NODE).is_err());
        assert!(parse_live(r#"{"data":{"repository":{"pullRequest":null}}}"#, 1, NODE).is_err());
    }

    /// Queued with no entry state is unknown, never "not locked".
    #[test]
    fn a_queued_answer_without_an_entry_state_is_unreadable() {
        let raw = answer("", false).replace(r#"{"state":"QUEUED"}"#, "null");
        assert!(parse_live(&raw, 1, NODE).is_err());
    }

    /// The read must name the node the writes target.
    #[test]
    fn an_answer_for_another_node_or_number_is_unreadable() {
        let raw = answer(r#"{"name":"superseded"}"#, false);
        assert!(parse_live(&raw, 1, NODE).is_ok());
        assert!(parse_live(&raw, 2, NODE).is_err());
        assert!(parse_live(&raw, 1, "PR_other").is_err());
        assert!(parse_live(&raw, 1, "").is_err());
    }
}
