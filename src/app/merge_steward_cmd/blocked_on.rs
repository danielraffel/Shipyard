//! Name why every open pull request is not merging, and since when.
//!
//! The steward's decision and mutation say what it did; they do not say, in
//! one token, what the pull request is waiting on. `waiting_head_approval`
//! alone covered a head nobody reviewed, a held head, a head whose approval
//! the gate excludes (an `unattributed` stamp, a signer no list counts) and a
//! head an owner must decide. Each report row therefore carries `blocked_on`,
//! one stable token, and `since`, when that state began, both derived from the
//! reads the pass already made. Only a state no read dated (a draft, a merge
//! conflict, a check that never ran) costs one more read: the head commit's
//! time, or the time a skip label was added. A check that never ran is also
//! floored by the pull request's creation time, which the census listing
//! already carries, so its wait never starts before it.
//!
//! The token vocabulary is documented in `docs/automated-draining.md`.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

use super::record_hold::HELD_PREFIX;
use super::{
    ApprovalBlockers, GitHubActions, ObservedPr, PrReport, RepoObservation, StewardDecision,
    StewardLedger, StewardPolicy, gh_json,
};
use crate::head_approval::{ApprovalBlocker, HoldEvidence};
use crate::merge_steward::{StewardPullRequest, selected_required_check};

// The hold labels live beside admission so both read one definition.
use crate::merge_steward::OWNER_DECISION_LABEL;

/// Tokens that are not blocked: the summary leaves them out of its oldest
/// list.
const NOT_BLOCKED: [&str; 4] = ["admitted", "queued", "ready", "draft"];

/// The approval status description for a counted HOLD on the head:
/// `a HOLD naming head <sha> makes it un-approvable (held by <signer> at
/// <comment|review> <id>, posted <time>)`.
const HOLD_STATUS_PREFIX: &str = "a HOLD naming head ";
/// The approval status description for a head no verdict names yet:
/// `no reviewer verdict names head <sha>; it needs ...`.
const NO_VERDICT_STATUS_PREFIX: &str = crate::merge_steward::AWAITING_VERDICT_FAILURE_PREFIX;
/// The older approval script's description for the same wait.
const AWAITING_STATUS_PREFIX: &str = "awaiting reviewer verdict for head ";

/// `blocked_detail` of a `held` row: the one move that unblocks it.
pub(super) const HELD_DETAIL: &str = "held head: needs a new head";

/// How many blocked pull requests the summary lists, oldest first.
const OLDEST_LISTED: usize = 3;

/// Why one pull request is not merging, and since when.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub(super) struct Stall {
    #[serde(flatten)]
    pub(super) ownerless: super::ownerless_facts::Row,
    /// One stable machine token (see the module documentation).
    pub blocked_on: String,
    /// UTC time the state began, best effort; `null` when nothing dates it.
    pub since: Option<String>,
    /// The source of `since`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_source: Option<&'static str>,
    /// Contexts, reason text or other detail behind the token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_detail: Option<String>,
    /// The HOLD behind a `held` token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held_by: Option<HeldBy>,
    /// Report-only evidence from the gate's HOLD record.
    #[serde(skip)]
    pub hold_activity: Option<HoldActivity>,
    /// Who moves the pull request next, and what they do
    /// ([`super::next_action`]). Filled by [`annotate`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<super::next_action::NextAction>,
    /// Shadow: deterministic evidence that this change already landed
    /// another way ([`super::superseded`]). Never changes `blocked_on`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded: Option<super::superseded::Evidence>,
    /// The scheduling loop's state, act, actor, deadline and level for this
    /// pull request ([`super::scheduling_loop`], `docs/scheduling-loop.md`).
    #[serde(rename = "loop", skip_serializing_if = "Option::is_none")]
    pub loop_state: Option<super::scheduling_loop::Loop>,
    /// This head fails a required check the same way as other open pull
    /// requests: a base-level episode ([`super::red_everywhere`]). Never
    /// changes `blocked_on`; `repair_skip` is set under enforce.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub red_everywhere: Option<super::red_everywhere::RowMark>,
    /// A `shipyard:hold` label's kind (manual or structured), its condition
    /// and what the pass did or would do about it
    /// ([`super::structured_holds`]). Never changes `blocked_on`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured_hold: Option<super::structured_holds::Row>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct HoldActivity {
    pub head: String,
    pub repair_commented: Option<bool>,
    pub repair_check_comment: Option<u64>,
    pub live_head: Option<String>,
}

/// The HOLD behind a `held` token.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct HeldBy {
    /// The HOLD's `reviewer:` signer, else its login.
    pub holder: String,
    /// `comment` or `review`.
    pub record: &'static str,
    /// The comment or review id.
    pub id: Option<u64>,
}

/// Per-repository roll-up of the `blocked_on` tokens in one pass.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub(super) struct BlockedSummary {
    /// Pull requests per token.
    pub counts: BTreeMap<String, usize>,
    /// The oldest blocked pull requests, oldest first. Every pull request
    /// the base-poison hold kept back this pass is listed too, whatever its
    /// age, as `held_base_poisoned:<context>`.
    pub oldest: Vec<OldestBlocked>,
    /// Pull requests the base-poison hold kept back this pass.
    pub held: usize,
}

/// One entry in [`BlockedSummary::oldest`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct OldestBlocked {
    /// Pull request number.
    pub number: u64,
    /// Its token.
    pub blocked_on: String,
    /// Minutes since `since`.
    pub age_minutes: i64,
}

/// Where `since` must still come from once classification is done.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum SinceHint {
    /// `since` is already set (or nothing can date it).
    Known,
    /// The head commit's committer date: a best-effort stand-in for the push
    /// time, from the author's clock, so it can predate the push and the
    /// state.
    HeadPushed,
    /// The time this label was last added.
    Labeled(String),
}

/// The approval gate's verdict for one exact head, as this pass read it.
#[derive(Clone, Copy, Debug)]
pub(super) enum GateRead<'a> {
    /// Not read this pass, or the read failed.
    Unread,
    /// The gate admits the head.
    Admits,
    /// The gate refuses the head, for this reason.
    Refused(&'a ApprovalBlocker),
}

/// One exact-head gate read this pass made: the head it judged, why the gate
/// refuses it (`None` admits), and whether the merge queue already ejected
/// that same head, read from the same queue-state answer the admission path
/// judges ([`crate::pr_queue_state::internal_enqueue_verdict`]).
#[derive(Clone, Debug)]
pub(super) struct GateRecord {
    /// The head the gate judged.
    pub head: String,
    /// The live head of an open pull request.
    pub observed_head: Option<String>,
    /// Why the gate refuses the head; `None` when it admits it.
    pub blocker: Option<ApprovalBlocker>,
    hold: Option<HoldEvidence>,
    /// The queue removed this exact head and no new head followed.
    pub ejection: Option<SameHeadEjection>,
    /// A dry run's `waiting_code_owner:<owners>` token for a head the gate
    /// admits but a required code-owner review still holds.
    pub code_owner_wait: Option<String>,
}

impl GateRecord {
    /// Record one gate read of `head` with the queue state it read.
    #[must_use]
    pub fn new(
        number: u64,
        head: &str,
        blocker: Option<ApprovalBlocker>,
        queue: &serde_json::Value,
        retry_discipline: bool,
    ) -> Self {
        let report = crate::pr_queue_state::explain_pr_queue_state(queue);
        let ejection = match crate::pr_queue_state::internal_enqueue_verdict_with(
            &report,
            head,
            retry_discipline,
        ) {
            crate::pr_queue_state::InternalEnqueueVerdict::RefuseEjectedSameHead { reason, at } => {
                Some(SameHeadEjection {
                    reason,
                    at,
                    retry: None,
                    needs_new_head: retry_discipline,
                })
            }
            _ => None,
        };
        Self {
            head: head.to_owned(),
            observed_head: queue
                .pointer("/data/repository/pullRequest")
                .filter(|_| queue.get("errors").is_none_or(serde_json::Value::is_null))
                .filter(|pr| pr.get("number").and_then(serde_json::Value::as_u64) == Some(number))
                .filter(|pr| pr.get("state").and_then(serde_json::Value::as_str) == Some("OPEN"))
                .and_then(|pr| pr.get("headRefOid"))
                .and_then(serde_json::Value::as_str)
                .filter(|head| crate::object_id::is_full_object_id(head))
                .map(str::to_owned),
            blocker,
            hold: None,
            ejection,
            code_owner_wait: None,
        }
    }

    pub fn with_hold(mut self, hold: Option<HoldEvidence>) -> Self {
        self.hold = hold;
        self
    }

    pub(super) fn annotate_hold(&self, stall: &mut Stall) {
        let Some(hold) = &self.hold else { return };
        if stall.blocked_detail.as_deref() != Some(HELD_DETAIL) {
            return;
        }
        if let Some(posted_at) = &hold.ledger_posted_at {
            stall.since = Some(posted_at.clone());
            stall.since_source = Some("hold_posted");
        }
        stall.hold_activity = Some(HoldActivity {
            head: hold.head.clone(),
            repair_commented: hold.repair_commented,
            repair_check_comment: hold.repair_check_comment,
            live_head: self.observed_head.clone(),
        });
    }

    fn approval(&self) -> GateRead<'_> {
        self.blocker
            .as_ref()
            .map_or(GateRead::Admits, GateRead::Refused)
    }
}

/// The merge queue removed this exact head and will not take it back.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SameHeadEjection {
    /// GitHub's removal reason.
    pub reason: String,
    /// When the removal happened.
    pub at: Option<String>,
    /// The one not-head's-fault retry verdict, when it was assessed
    /// ([`crate::environment_requeue::assess`]).
    pub retry: Option<SameHeadRetry>,
    /// Read under the retry discipline: a refused head is reported
    /// `ejected_same_head:<reason>:needs_new_head`.
    pub needs_new_head: bool,
}

impl SameHeadEjection {
    /// The `ejected_same_head:` argument: the reason, and under the retry
    /// discipline the `needs_new_head` suffix.
    #[must_use]
    pub fn cause(&self) -> String {
        if self.needs_new_head {
            format!("{}:{}", self.reason, super::pr_mutations::NEEDS_NEW_HEAD)
        } else {
            self.reason.clone()
        }
    }
}

/// Whether an ejected head gets its one automatic re-enqueue, and why.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct SameHeadRetry {
    /// The re-enqueue is allowed.
    pub allowed: bool,
    /// The classifier's reason: the failing job, its attribution, and
    /// whether the head's retry has been spent.
    pub detail: String,
}

impl SameHeadRetry {
    /// The steward's reading of one classifier verdict.
    #[must_use]
    pub fn from_verdict(verdict: &crate::environment_requeue::EnvironmentRequeue) -> Self {
        Self {
            allowed: verdict.allowed,
            detail: verdict.reason.clone(),
        }
    }
}

/// Token for an unmanaged pull request that the release automation owns.
pub(super) const UNMANAGED_AUTOMATION_TOKEN: &str = "unmanaged:automation";

/// Head branches the release automation opens its bot pull requests from:
/// the bump PR of the Pulp fleet and Shipyard's own version-at-land branch.
const RELEASE_AUTOMATION_BRANCHES: [&str; 2] = ["release/version-bump", "release/version-at-land"];

/// Label the release automation puts on its pull requests.
const AUTOMATION_LABEL: &str = "automation";

/// The token for a pull request the steward does not own.
fn unmanaged(pr: &StewardPullRequest) -> (Stall, SinceHint) {
    let token = if is_release_automation(pr) {
        UNMANAGED_AUTOMATION_TOKEN
    } else {
        "unmanaged"
    };
    undated(token.to_owned(), None, SinceHint::HeadPushed)
}

/// Whether this pull request is a release-automation PR that is unmanaged on
/// purpose: it carries both `shipyard:unmanaged` and `automation` and comes
/// from one of the exact bot head branches. The automation lands it itself.
fn is_release_automation(pr: &StewardPullRequest) -> bool {
    let has = |wanted: &str| pr.labels.iter().any(|l| l.eq_ignore_ascii_case(wanted));
    has(super::UNMANAGED_LABEL)
        && has(AUTOMATION_LABEL)
        && RELEASE_AUTOMATION_BRANCHES.contains(&pr.head_branch.as_str())
}

/// What the pass knows about one row.
pub(super) struct RowFacts<'a> {
    /// The pull request as observed.
    pub pr: &'a StewardPullRequest,
    /// The steward's decision.
    pub decision: &'a StewardDecision,
    /// The mutation outcome, comma-joined.
    pub mutation: Option<&'a str>,
    /// The row's error.
    pub error: Option<&'a str>,
    /// The approval gate's verdict for this exact head.
    pub approval: GateRead<'a>,
    /// When the merge queue took this head, when it is queued.
    pub enqueued_at: Option<&'a str>,
    /// The queue's same-head ejection, when the gate read saw one.
    pub ejection: Option<&'a SameHeadEjection>,
}

/// Classify one row. Pure: `since` may still need a [`SinceHint`] read.
///
/// A HOLD stays visible in `held_by` even when a label or another state
/// outranks it in `blocked_on`.
#[must_use]
pub(super) fn classify(facts: &RowFacts<'_>, policy: &StewardPolicy) -> (Stall, SinceHint) {
    let (mut stall, hint) = classify_token(facts, policy);
    // A HOLD is the approval context's refusal: name it, as the status-read
    // path does, so every held row reads `held:<context>`. Consumers that key
    // on the token's kind (before `:`) still read `held`.
    if stall.blocked_on == "held" {
        let context = policy.approval_context.trim();
        if !context.is_empty() {
            stall.blocked_on = format!("held:{context}");
        }
    }
    if stall.held_by.is_none()
        && let GateRead::Refused(ApprovalBlocker::Held {
            holder, record, id, ..
        }) = facts.approval
    {
        stall.held_by = Some(HeldBy {
            holder: holder.clone(),
            record,
            id: *id,
        });
    }
    (stall, hint)
}

fn classify_token(facts: &RowFacts<'_>, policy: &StewardPolicy) -> (Stall, SinceHint) {
    let pr = facts.pr;
    // What the steward did this pass outranks every label: a labelled PR that
    // was nonetheless admitted must read `admitted`, never its label.
    if admitted(facts.mutation) {
        return (
            Stall {
                blocked_on: "admitted".to_owned(),
                ..Stall::default()
            },
            SinceHint::Known,
        );
    }
    if let StewardDecision::Queued { position } = facts.decision {
        return dated(
            "queued".to_owned(),
            facts.enqueued_at.map(str::to_owned),
            "merge_queue_enqueued",
            Some(format!("position {position}")),
        );
    }
    if pr.draft || matches!(facts.decision, StewardDecision::Draft) {
        return undated("draft".to_owned(), None, SinceHint::HeadPushed);
    }
    if let Some(held) = held_row(pr) {
        return held;
    }
    match facts.decision {
        // Both answered above; kept total without a panic.
        StewardDecision::Queued { .. } => undated("queued".to_owned(), None, SinceHint::Known),
        StewardDecision::Draft => undated("draft".to_owned(), None, SinceHint::HeadPushed),
        StewardDecision::EmptyDiff => undated("empty_diff".to_owned(), None, SinceHint::HeadPushed),
        StewardDecision::OptedOut => undated(
            format!("excluded_label:{}", policy.opt_out_label),
            None,
            SinceHint::Labeled(policy.opt_out_label.clone()),
        ),
        StewardDecision::ExcludedLabel { label } => undated(
            format!("excluded_label:{label}"),
            None,
            SinceHint::Labeled(label.clone()),
        ),
        StewardDecision::ProvenanceBlocked { labels } => undated(
            format!("provenance_blocked:{}", labels.join(",")),
            None,
            labels.first().map_or(SinceHint::HeadPushed, |label| {
                SinceHint::Labeled(label.clone())
            }),
        ),
        StewardDecision::Unmanaged => unmanaged(pr),
        StewardDecision::HandoffMissing => {
            undated("handoff_missing".to_owned(), None, SinceHint::HeadPushed)
        }
        StewardDecision::InvalidHead => undated("invalid_head".to_owned(), None, SinceHint::Known),
        StewardDecision::NeedsUpdate { merge_state } => undated(
            format!("merge_state:{}", merge_state.to_ascii_uppercase()),
            None,
            SinceHint::HeadPushed,
        ),
        StewardDecision::WaitingRequired { contexts } => red_while_pending(pr, policy, contexts)
            .or_else(|| cancelled_on_purpose(pr, policy, contexts))
            .or_else(|| approval_context_only(facts, policy, contexts, false))
            .or_else(|| unstable_red_for_repair(facts, policy, contexts))
            .unwrap_or_else(|| waiting_required(pr, policy, contexts)),
        StewardDecision::RequiredFailed { contexts } => {
            approval_context_only(facts, policy, contexts, true)
                .or_else(|| review_gates_waiting(facts, policy, contexts))
                .unwrap_or_else(|| {
                    let since = latest_check_time(pr, policy, contexts);
                    dated(
                        format!("required_failed:{}", context_names(policy, contexts)),
                        since,
                        "check_completed",
                        None,
                    )
                })
        }
        StewardDecision::RerunTransient { run_ids } => undated(
            "transient_rerun".to_owned(),
            Some(
                run_ids
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            ),
            SinceHint::HeadPushed,
        ),
        StewardDecision::DirectMergeRefused { .. } => undated(
            "direct_merge_refused".to_owned(),
            None,
            SinceHint::HeadPushed,
        ),
        StewardDecision::ArmMergeQueue => arm_candidate(facts, policy),
    }
}

/// Under [`crate::merge_steward::EjectionGuards::red_outranks_pending`], a
/// head that waits on running checks but already has a red required check
/// reads `required_failed:<red>`, with the still-running contexts in
/// `blocked_detail`. The approval context alone is left to its own token.
fn red_while_pending(
    pr: &StewardPullRequest,
    policy: &StewardPolicy,
    pending: &[String],
) -> Option<(Stall, SinceHint)> {
    if !policy.ejection_guards.red_outranks_pending {
        return None;
    }
    let red = crate::merge_steward::failed_required_contexts(pr, policy);
    if red.is_empty()
        || only_approval_contexts(policy, &red)
        || review_statuses_waiting(pr, policy, &red).is_some()
    {
        return None;
    }
    Some(dated(
        format!("required_failed:{}", context_names(policy, &red)),
        latest_check_time(pr, policy, &red),
        "check_completed",
        Some(format!(
            "red while {} still run(s); never admitted red",
            context_names(policy, pending)
        )),
    ))
}

/// A required check whose run was cancelled on purpose: the head waits until
/// the marker is lifted, whatever else still runs. The detail names each run,
/// who cancelled it, until when and why.
fn cancelled_on_purpose(
    pr: &StewardPullRequest,
    policy: &StewardPolicy,
    contexts: &[String],
) -> Option<(Stall, SinceHint)> {
    let markers = crate::deliberate_cancel::markers(&pr.checks);
    let waiting: Vec<_> = policy
        .required_checks
        .iter()
        .filter(|required| contexts.contains(&required.label()))
        .filter_map(|required| selected_required_check(&pr.checks, required))
        .filter(|check| {
            check
                .conclusion
                .as_deref()
                .is_some_and(|conclusion| conclusion.eq_ignore_ascii_case("cancelled"))
                && crate::deliberate_cancel::holds(&markers, check.run_id)
        })
        .collect();
    let since = waiting
        .iter()
        .filter_map(|check| check.observed_at.clone())
        .max();
    let runs: std::collections::BTreeSet<u64> =
        waiting.iter().filter_map(|check| check.run_id).collect();
    if runs.is_empty() {
        return None;
    }
    let detail = runs
        .iter()
        .filter_map(|run_id| Some((run_id, markers.get(run_id)?)))
        .map(|(run_id, marker)| match marker {
            Ok(marker) => marker.describe(*run_id),
            Err(error) => format!("run {run_id}: {error}"),
        })
        .collect::<Vec<_>>()
        .join("; ");
    Some(dated(
        "deliberate_cancel".to_owned(),
        since,
        "check_completed",
        Some(detail),
    ))
}

/// An approved head GitHub holds `UNSTABLE` on a red check that is neither
/// required nor advisory, with `[auto_merge] repair_unstable_reds` on: the
/// repair lane's `unstable_failed:<checks>` instead of `merge_state:UNSTABLE`.
/// Approved means the exact-head gate admits it, or, unread, that the base
/// requires its approval context (an `UNSTABLE` head has every required check
/// green). The route limit is applied later, against the ledger
/// ([`super::unstable_repair`]).
fn unstable_red_for_repair(
    facts: &RowFacts<'_>,
    policy: &StewardPolicy,
    contexts: &[String],
) -> Option<(Stall, SinceHint)> {
    if contexts.first().map(String::as_str) != Some("github-merge-state:CLEAN (current=UNSTABLE)") {
        return None;
    }
    let approval = policy.approval_context.trim();
    let approved = match facts.approval {
        GateRead::Admits => true,
        GateRead::Refused(_) => false,
        GateRead::Unread => {
            !approval.is_empty()
                && policy
                    .required_checks
                    .iter()
                    .any(|required| required.context.trim().eq_ignore_ascii_case(approval))
        }
    };
    if !approved {
        return None;
    }
    let reds = crate::merge_steward::unstable_reds(facts.pr, policy);
    if reds.is_empty() {
        return None;
    }
    let (token, detail) = super::unstable_repair::token(&reds, None, &facts.pr.head_sha);
    let since = facts
        .pr
        .checks
        .iter()
        .filter(|check| reds.iter().any(|red| red.name == check.name.trim()))
        .filter_map(|check| check.observed_at.clone())
        .max();
    Some(dated(token, since, "check_completed", Some(detail)))
}

/// The arm guard's refusal of a head the approval gate admitted, when it is
/// for want of a counting verdict on that head: the row reads `no_verdict`
/// (the reviewer's move) and carries the guard's own reason. Green checks,
/// the approval check included, never stand in for a verdict the guard
/// cannot find (a carried approval the guard refuses leaves the check green
/// on a head nobody reviewed).
fn guard_missing_verdict(
    facts: &RowFacts<'_>,
    green_since: Option<String>,
) -> Option<(Stall, SinceHint)> {
    let error = facts
        .error
        .filter(|error| crate::queue_arm_gate::is_missing_verdict_refusal(error))?;
    let reason = error.lines().next().unwrap_or(error);
    Some(green(
        "no_verdict".to_owned(),
        green_since,
        Some(reason.to_owned()),
    ))
}

/// A head every required check passed: what the admission attempt found.
fn arm_candidate(facts: &RowFacts<'_>, policy: &StewardPolicy) -> (Stall, SinceHint) {
    let green_since = || latest_check_time(facts.pr, policy, &required_labels(policy));
    let parts: Vec<&str> = facts
        .mutation
        .map(|mutation| mutation.split(',').collect())
        .unwrap_or_default();
    if let Some(part) = parts.iter().find(|part| part.starts_with(HELD_PREFIX)) {
        return undated((*part).to_owned(), None, SinceHint::Known);
    }
    if let Some(row) = ejection_row(facts, &parts, green_since)
        .or_else(|| named_check_row(facts, policy, &parts, green_since))
        .or_else(|| generated_path_wait(&parts, green_since))
    {
        return row;
    }
    if let Some(part) = parts.iter().find(|part| {
        part.starts_with("carries_unapproved_commits")
            || part.starts_with("carried_commits_over_cap")
            || part.starts_with("carried_commits_unreadable")
            || part.starts_with("merge_invariant_failed:")
            || **part == "merge_invariant_unreadable"
    }) {
        return green(
            (*part).to_owned(),
            green_since(),
            facts.error.map(str::to_owned),
        );
    }
    if parts.contains(&"waiting_head_approval")
        || (facts.mutation.is_none() && facts.error.is_none())
    {
        return match facts.approval {
            GateRead::Refused(blocker) => approval_blocked(blocker, green_since()),
            // The gate admits the head, but the arm guard, which decides at
            // admission, refused it for want of a verdict: it is not ready.
            GateRead::Admits => guard_missing_verdict(facts, green_since())
                .unwrap_or_else(|| green("ready".to_owned(), green_since(), None)),
            // The gate was never read for this head (or the read failed):
            // whether it is approved is unknown, never assumed.
            GateRead::Unread => green(
                "approval_unread".to_owned(),
                green_since(),
                facts.error.map(str::to_owned),
            ),
        };
    }
    if let Some(part) = parts
        .iter()
        .find(|part| super::code_owner_wait::is_wait_token(part))
    {
        return green((*part).to_owned(), green_since(), None);
    }
    if let Some(part) = parts
        .iter()
        .find(|part| super::mutation_outcome::is_refusal_token(part))
    {
        return green(
            (*part).to_owned(),
            green_since(),
            facts.error.map(str::to_owned),
        );
    }
    if let Some(part) = parts.iter().find(|part| {
        part.starts_with("deferred_queued_conflict:")
            || matches!(
                **part,
                "waiting_full_test_tier"
                    | "waiting_enqueue_requirements"
                    | "waiting_base_mergeability"
                    | "deferred_base_conflict"
            )
    }) {
        return green(
            (*part).to_owned(),
            green_since(),
            facts.error.map(str::to_owned),
        );
    }
    if parts.iter().any(|part| part.starts_with("skipped_after")) {
        return green(
            "revalidating".to_owned(),
            green_since(),
            facts.mutation.map(str::to_owned),
        );
    }
    if let Some(error) = facts.error {
        // The steward re-reads GitHub for an uncertain admission every pass;
        // one still here is GitHub's state being unreadable for this PR only.
        if error.contains("is uncertain; reconcile GitHub") {
            return green(
                "uncertain_mutation".to_owned(),
                green_since(),
                Some(error.to_owned()),
            );
        }
        return green(
            "steward_error".to_owned(),
            green_since(),
            Some(error.to_owned()),
        );
    }
    green(
        "admission_pending".to_owned(),
        green_since(),
        facts.mutation.map(str::to_owned),
    )
}

/// An approved head held by a check the base names in `[auto_merge]
/// must_not_be_red`: `must_not_be_red:<checks>` for the repair lane while one
/// is red, or `must_not_be_red_running:<checks>` while the steward waits for
/// one. A red one is read from the row's own checks, so a dry run reports it
/// too; the wait is known only to an apply pass. The names in the token are
/// those of the mutation part; the detail carries the real names and links.
fn named_check_row(
    facts: &RowFacts<'_>,
    policy: &StewardPolicy,
    parts: &[&str],
    green_since: impl Fn() -> Option<String>,
) -> Option<(Stall, SinceHint)> {
    use super::must_not_be_red::{RED, RUNNING, part};
    let setting = &policy.ejection_guards.must_not_be_red;
    let judgement = crate::merge_steward::must_not_be_red::judge(facts.pr, setting);
    let held_as = |kind: &str| {
        parts
            .iter()
            .find(|part| part.split_once(':').is_some_and(|(found, _)| found == kind))
    };
    let names = |checks: &[crate::merge_steward::must_not_be_red::NamedCheck]| {
        checks
            .iter()
            .map(crate::merge_steward::must_not_be_red::NamedCheck::describe)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let unread = facts.mutation.is_none()
        && facts.error.is_none()
        && matches!(facts.approval, GateRead::Admits)
        && !judgement.red.is_empty();
    if let Some(token) = held_as(RED)
        .map(|part| (*part).to_owned())
        .or_else(|| unread.then(|| part(RED, &judgement.red)))
    {
        let since = judgement
            .red
            .iter()
            .filter_map(|check| check.observed_at.clone())
            .max();
        return Some(dated(
            token,
            since,
            "check_completed",
            // When the attempt lookup found a historical failure, the current
            // unfinished observations may name unrelated jobs. Keep the
            // mutation's confirmed check names, but do not claim those jobs
            // are failures in the detail or next action.
            (!judgement.red.is_empty()).then(|| names(&judgement.red)),
        ));
    }
    let token = held_as(RUNNING)?;
    Some(green(
        (*token).to_owned(),
        green_since(),
        (!judgement.unfinished.is_empty()).then(|| {
            format!(
                "{}; enqueued anyway once unfinished for {} minutes",
                names(&judgement.unfinished),
                setting.wait_minutes
            )
        }),
    ))
}

/// The queue's own verdict on this exact head outranks the approval: a dry
/// run and an apply pass both read it from the gate's queue state. A head the
/// classifier clears for its one retry is an ordinary admission candidate;
/// every other ejection names the classifier's reason (the failing job, and
/// whether the retry is spent).
fn ejection_row(
    facts: &RowFacts<'_>,
    parts: &[&str],
    green_since: impl Fn() -> Option<String>,
) -> Option<(Stall, SinceHint)> {
    if let Some(ejection) = facts
        .ejection
        .filter(|ejection| !ejection.retry.as_ref().is_some_and(|retry| retry.allowed))
    {
        return Some(ejected(
            &ejection.cause(),
            ejection.at.clone(),
            green_since(),
            ejection.retry.as_ref().map(|retry| retry.detail.clone()),
        ));
    }
    parts
        .iter()
        .find_map(|part| part.strip_prefix("skipped_ejected_same_head:"))
        .map(|cause| ejected(cause, None, green_since(), None))
}

/// A `generated_path_batch:#<n>` deferral among the mutation parts: the
/// token and the detail naming the shared paths.
fn generated_path_wait(
    parts: &[&str],
    green_since: impl Fn() -> Option<String>,
) -> Option<(Stall, SinceHint)> {
    let (token, shared) = parts
        .iter()
        .find_map(|part| super::generated_paths::parse_token(part))?;
    let detail = shared.map(|shared| {
        format!(
            "shares generated path(s) {shared} with that queued entry; admitted on the first \
             pass after it leaves the queue"
        )
    });
    Some(green(token, green_since(), detail))
}

fn admitted(mutation: Option<&str>) -> bool {
    mutation.is_some_and(|mutation| {
        mutation
            .split(',')
            .any(|part| part.starts_with("enqueued") || part.starts_with("merged_exact_head"))
    })
}

fn ejected(
    cause: &str,
    at: Option<String>,
    green_since: Option<String>,
    detail: Option<String>,
) -> (Stall, SinceHint) {
    let token = format!("ejected_same_head:{cause}");
    match at {
        Some(at) => dated(token, Some(at), "queue_removed", detail),
        None => green(token, green_since, detail),
    }
}

/// When every failing or pending required context is the approval context
/// (`review-verdict`), the approval is the blocker: name it. Without a gate
/// read for this head, keep the check token and say so (`failed` is true only
/// for a `RequiredFailed` decision).
fn approval_context_only(
    facts: &RowFacts<'_>,
    policy: &StewardPolicy,
    contexts: &[String],
    failed: bool,
) -> Option<(Stall, SinceHint)> {
    if !only_approval_contexts(policy, contexts) {
        return None;
    }
    let since = latest_check_time(facts.pr, policy, contexts);
    match facts.approval {
        GateRead::Refused(blocker) => Some(approval_blocked(blocker, since)),
        GateRead::Admits => None,
        // A verdict job still running is pending, not failed: keep the check
        // token (`required_pending`) rather than synthesizing a failure.
        GateRead::Unread if !failed => None,
        GateRead::Unread => Some(
            unread_gate_from_status(facts, policy, since.clone()).unwrap_or_else(|| {
                // Unread evidence, not a failure: whether a HOLD is behind the red
                // context is unknown, so the drain watcher must not read this row
                // as a cleared HOLD.
                dated(
                    format!("approval_unread:{}", context_names(policy, contexts)),
                    since,
                    "check_completed",
                    Some(
                        "only the approval context is not green; this pass did not read the \
                         approval gate for this head, so a dry run (without --apply) names the \
                         reason"
                            .to_owned(),
                    ),
                )
            }),
        ),
    }
}

/// Every failing context is a review status (`release-path-review`,
/// `post-review-verdict`, the approval context) whose own description says it
/// only waits on reviewers: `awaiting_review:<contexts>`, the reviewer's
/// move. The approval context keeps its own reading first, so a HOLD on the
/// head stays `held`. `None` when any failing context is not a review status
/// or any description reads otherwise (it stays `required_failed`).
fn review_gates_waiting(
    facts: &RowFacts<'_>,
    policy: &StewardPolicy,
    contexts: &[String],
) -> Option<(Stall, SinceHint)> {
    if contexts.is_empty()
        || !contexts.iter().all(|label| {
            crate::merge_steward::is_review_gate(
                context_name(policy, label),
                &policy.approval_context,
            )
        })
    {
        return None;
    }
    let approval = contexts
        .iter()
        .filter(|label| {
            super::infra_rerun::is_approval_context(
                context_name(policy, label),
                &policy.approval_context,
            )
        })
        .cloned()
        .collect::<Vec<_>>();
    // A HOLD (or any other refusal the approval gate names) outranks
    // approvals missing elsewhere.
    if !approval.is_empty()
        && let Some(stall) = approval_context_only(facts, policy, &approval, true)
            .filter(|(stall, _)| !stall.blocked_on.starts_with("no_verdict"))
    {
        return Some(stall);
    }
    // A HOLD naming this head on a path-scoped review status
    // (`release-path-review`) is the same repair-lane move as a HOLD on the
    // approval context: `held:<context>`, never `required_failed`.
    if let Some(held) = contexts
        .iter()
        .find_map(|label| review_status_hold(facts.pr, policy, label))
    {
        let since = held.at;
        let (mut stall, hint) = dated(
            format!("held:{}", held.context),
            since,
            "check_completed",
            Some(held.description),
        );
        stall.held_by = held.held_by;
        return Some((stall, hint));
    }
    let detail = review_statuses_waiting(facts.pr, policy, contexts)?;
    let since = latest_check_time(facts.pr, policy, contexts);
    Some(dated(
        format!("awaiting_review:{}", context_names(policy, contexts)),
        since,
        "check_completed",
        Some(detail),
    ))
}

/// A HOLD a non-approval review status names at the current head.
struct StatusHold {
    context: String,
    at: Option<String>,
    description: String,
    held_by: Option<HeldBy>,
}

/// The HOLD that review status `label` names at this head, when its newest
/// status (from the app its rule binds, with no same-named check run beside
/// it) says `a HOLD names head <head>`. Same trust rules as
/// [`review_statuses_waiting`]: an unbound rule or a foreign status never
/// reads, so the row stays `required_failed` (fail closed).
fn review_status_hold(
    pr: &StewardPullRequest,
    policy: &StewardPolicy,
    label: &str,
) -> Option<StatusHold> {
    let context = context_name(policy, label);
    if !crate::merge_steward::is_review_gate(context, &policy.approval_context)
        || super::infra_rerun::is_approval_context(context, &policy.approval_context)
    {
        return None;
    }
    let required = policy
        .required_checks
        .iter()
        .find(|required| required.label() == label)?;
    let app_id = required.app_id?;
    if pr.checks.iter().any(|check| {
        check.source == crate::merge_steward::StewardCheckSource::CheckRun
            && check.name.eq_ignore_ascii_case(context)
    }) {
        return None;
    }
    let description =
        crate::merge_steward::approval_status_description(&pr.checks, context, Some(app_id))?
            .trim();
    let rest = crate::merge_steward::review_hold(description, &pr.head_sha)?;
    let held_by = held_by_from_status(rest).or_else(|| {
        // `(comment <id>)` / `(review <id>)`: the record without a signer.
        let clause = rest.split_once('(')?.1;
        let (record, id) = clause.split_once(' ')?;
        let record = match record {
            "comment" => "comment",
            "review" => "review",
            _ => return None,
        };
        let id = id
            .split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()?;
        Some(HeldBy {
            holder: "a reviewer".to_owned(),
            record,
            id: Some(id),
        })
    });
    Some(StatusHold {
        context: context.to_owned(),
        at: selected_required_check(&pr.checks, required)
            .and_then(|check| check.observed_at.clone()),
        description: description.to_owned(),
        held_by,
    })
}

/// The detail when every one of `contexts` is a review status whose newest
/// status description (from the app its rule names) says it only waits on
/// reviewers at this head; `None` otherwise.
fn review_statuses_waiting(
    pr: &StewardPullRequest,
    policy: &StewardPolicy,
    contexts: &[String],
) -> Option<String> {
    if contexts.is_empty() {
        return None;
    }
    let mut details = Vec::new();
    for label in contexts {
        let context = context_name(policy, label);
        if !crate::merge_steward::is_review_gate(context, &policy.approval_context) {
            return None;
        }
        // Only a status bound to the app its rule names is trusted: a rule
        // with no app binding would accept a status any writer posted, so it
        // never reads as waiting (the row stays `required_failed`).
        let app_id = policy
            .required_checks
            .iter()
            .find(|required| required.context.eq_ignore_ascii_case(context))
            .and_then(|required| required.app_id)?;
        // The red must come from that status alone: a check run of the same
        // name (any app, any state) could be the failing observation, and a
        // waiting status beside it must not hide a crashing workflow.
        if pr.checks.iter().any(|check| {
            check.source == crate::merge_steward::StewardCheckSource::CheckRun
                && check.name.eq_ignore_ascii_case(context)
        }) {
            return None;
        }
        let description =
            crate::merge_steward::approval_status_description(&pr.checks, context, Some(app_id))?;
        let why = crate::merge_steward::review_waiting(description, &pr.head_sha)?;
        details.push(format!("{context}: {why} ({})", description.trim()));
    }
    Some(details.join("; "))
}

/// With the gate unread, the approval status's own description still says
/// why it is red: a HOLD on this head (`held`, named `held:<context>` by
/// [`classify`]; the repair lane's
/// move) or no verdict yet (`no_verdict`, the reviewer's). `None` when the
/// description is absent, names another head, or reads otherwise.
fn unread_gate_from_status(
    facts: &RowFacts<'_>,
    policy: &StewardPolicy,
    since: Option<String>,
) -> Option<(Stall, SinceHint)> {
    // Only a status bound to the app the approval rule names is trusted. An
    // unbound rule would accept a status any writer posted, so the row stays
    // `required_failed` (the caller's fallback).
    let app_id = policy
        .required_checks
        .iter()
        .find(|required| {
            required
                .context
                .eq_ignore_ascii_case(policy.approval_context.trim())
        })
        .and_then(|required| required.app_id)?;
    let description = crate::merge_steward::approval_status_description(
        &facts.pr.checks,
        &policy.approval_context,
        Some(app_id),
    )?
    .trim();
    let names_head = |rest: &str| {
        let short = rest
            .split(|c: char| !c.is_ascii_hexdigit())
            .next()
            .unwrap_or_default();
        short.len() >= 7
            && facts
                .pr
                .head_sha
                .to_ascii_lowercase()
                .starts_with(&short.to_ascii_lowercase())
    };
    if let Some(rest) = description.strip_prefix(HOLD_STATUS_PREFIX) {
        if !names_head(rest) {
            return None;
        }
        let held_by = held_by_from_status(rest);
        let posted = held_by.as_ref().and_then(|held| {
            let id = held.id.filter(|id| *id > 0)?;
            let prefix = format!("(held by {} at {} {id}, posted ", held.holder, held.record);
            let clause = rest.split_once(" makes it un-approvable ")?.1;
            let (posted, _) = clause.strip_prefix(&prefix)?.split_once(')')?;
            DateTime::parse_from_rfc3339(posted).ok()?;
            Some(posted.to_owned())
        });
        let (since, source) = posted.map_or((since, "check_completed"), |posted| {
            (Some(posted), "hold_posted")
        });
        let (mut stall, hint) = dated(
            "held".to_owned(),
            since,
            source,
            Some(description.to_owned()),
        );
        stall.held_by = held_by;
        return Some((stall, hint));
    }
    if let Some(rest) = description.strip_prefix(NO_VERDICT_STATUS_PREFIX) {
        if !names_head(rest) {
            return None;
        }
    } else {
        let rest = description.strip_prefix(AWAITING_STATUS_PREFIX)?;
        if !names_head(rest) {
            return None;
        }
    }
    Some(dated(
        "no_verdict".to_owned(),
        since,
        "check_completed",
        Some(description.to_owned()),
    ))
}

/// The holder and record from a HOLD status description's
/// `(held by <signer> at <comment|review> <id>, ...)` clause.
fn held_by_from_status(rest: &str) -> Option<HeldBy> {
    let clause = rest.split_once("(held by ")?.1;
    let (holder, rest) = clause.split_once(" at ")?;
    let (record, rest) = rest.split_once(' ')?;
    let record = match record {
        "comment" => "comment",
        "review" => "review",
        _ => return None,
    };
    let id = rest
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .and_then(|id| id.parse().ok());
    let holder = holder.trim();
    (!holder.is_empty()).then(|| HeldBy {
        holder: holder.to_owned(),
        record,
        id,
    })
}

/// Whether `contexts` (required-check labels) are all the approval context.
pub(super) fn only_approval_contexts(policy: &StewardPolicy, contexts: &[String]) -> bool {
    let approval = policy.approval_context.trim();
    !approval.is_empty()
        && !contexts.is_empty()
        && contexts
            .iter()
            .all(|label| context_name(policy, label).eq_ignore_ascii_case(approval))
}

/// The bare context name behind a required-check label.
fn context_name<'a>(policy: &'a StewardPolicy, label: &'a str) -> &'a str {
    policy
        .required_checks
        .iter()
        .find(|required| required.label() == label)
        .map_or_else(
            || {
                label
                    .strip_suffix(" (commit status)")
                    .unwrap_or(label)
                    .split(" (app_id=")
                    .next()
                    .unwrap_or(label)
            },
            |required| required.context.as_str(),
        )
}

fn context_names(policy: &StewardPolicy, labels: &[String]) -> String {
    let mut names: Vec<&str> = labels
        .iter()
        .map(|label| context_name(policy, label))
        .collect();
    names.dedup();
    names.join(",")
}

fn approval_blocked(blocker: &ApprovalBlocker, green_since: Option<String>) -> (Stall, SinceHint) {
    let (since, source) = match blocker.since() {
        // A stale-head approval dates the earlier head, not this state.
        Some(at) if !matches!(blocker, ApprovalBlocker::StaleHead { .. }) => {
            (Some(at.to_owned()), approval_since_source(blocker))
        }
        _ => (green_since, "checks_green"),
    };
    let detail = match blocker {
        ApprovalBlocker::Excluded { detail, id, .. } => {
            Some(id.map_or_else(|| detail.clone(), |id| format!("{detail} (record {id})")))
        }
        ApprovalBlocker::StaleHead { approved_head, .. } => {
            Some(format!("the newest approval names {approved_head}"))
        }
        ApprovalBlocker::SelfApproved { agent } => Some(format!("approved and armed by {agent}")),
        ApprovalBlocker::Void { detail, .. }
        | ApprovalBlocker::AdmissionMissing { detail }
        | ApprovalBlocker::AdmissionRefused { detail, .. } => Some(detail.clone()),
        // A HOLD makes its head un-approvable, so no verdict on this head can
        // move it, however approved it looks: say so where the token is read.
        ApprovalBlocker::Held { .. } => Some(HELD_DETAIL.to_owned()),
        _ => None,
    };
    let held_by = match blocker {
        ApprovalBlocker::Held {
            holder, record, id, ..
        } => Some(HeldBy {
            holder: holder.clone(),
            record,
            id: *id,
        }),
        _ => None,
    };
    let hint = if since.is_some() {
        SinceHint::Known
    } else {
        SinceHint::HeadPushed
    };
    (
        Stall {
            blocked_on: blocker.token(),
            since_source: since.as_ref().map(|_| source),
            since,
            blocked_detail: detail,
            held_by,
            hold_activity: None,
            next_action: None,
            superseded: None,
            red_everywhere: None,
            loop_state: None,
            structured_hold: None,
            ..Stall::default()
        },
        hint,
    )
}

fn approval_since_source(blocker: &ApprovalBlocker) -> &'static str {
    match blocker {
        ApprovalBlocker::Held {
            record: "ledger", ..
        } => "hold_first_seen",
        ApprovalBlocker::Held { .. } => "hold_posted",
        ApprovalBlocker::EjectionCap { .. } => "queue_removed",
        ApprovalBlocker::Void { .. } => "base_changed",
        _ => "approval_posted",
    }
}

/// How old a head must be before a required context with no run at all reads
/// `required_never_ran` even though a review status is pending: CI normally
/// starts within minutes of a push.
const NEVER_RAN_AFTER: Duration = Duration::minutes(10);

/// Whether the head has existed longer than `age`, judged by its oldest dated
/// check (every check at the head was created after the push). A head with no
/// dated check is not known to be old.
fn head_older_than(pr: &StewardPullRequest, now: DateTime<Utc>, age: Duration) -> bool {
    pr.checks
        .iter()
        .filter_map(|check| check.observed_at.as_deref())
        .filter_map(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc))
        .min()
        .is_some_and(|oldest| now - oldest > age)
}

/// Split missing contexts (never ran on this head) from pending ones.
fn waiting_required(
    pr: &StewardPullRequest,
    policy: &StewardPolicy,
    contexts: &[String],
) -> (Stall, SinceHint) {
    if contexts.len() == 1 && contexts[0] == "authoritative-required-check-policy" {
        return undated("required_policy_unknown".to_owned(), None, SinceHint::Known);
    }
    if let Some(state) = contexts
        .iter()
        .find_map(|context| context.strip_prefix("github-merge-state:CLEAN (current="))
    {
        // An UNSTABLE hold names the checks that are not advisory, and any
        // advisory-list entry that matches nothing, after the state.
        let detail = contexts
            .iter()
            .filter(|context| !context.starts_with("github-merge-state:"))
            .cloned()
            .collect::<Vec<_>>();
        return undated(
            format!("merge_state:{}", state.trim_end_matches(')')),
            (!detail.is_empty()).then(|| detail.join("; ")),
            SinceHint::HeadPushed,
        );
    }
    let absent: Vec<&crate::merge_steward::RequiredCheck> = policy
        .required_checks
        .iter()
        .filter(|required| contexts.contains(&required.label()))
        .filter(|required| selected_required_check(&pr.checks, required).is_none())
        .collect();
    // A context that has not appeared yet while runs from the same source are
    // still queued or running is pending (a job that `needs:` another has not
    // started); only an absent context with nothing in flight never ran.
    //
    // On a head older than `NEVER_RAN_AFTER`, a review status (`review-verdict`
    // is `pending` while the head awaits its reviewer) is produced by another
    // workflow and says nothing about whether this context's workflow started:
    // counting it kept a head whose CI never
    // started at all (a base retarget with no `edited` trigger) reading "checks
    // running, do not push".
    //
    // Only a commit status that still decides its context counts. The REST
    // status history keeps every row a context ever posted, and GitHub judges
    // a context by its newest row, so an older `pending` row a later
    // `success` replaced says nothing is running (Generous-Corp/pulp#13064:
    // a superseded `Vellum trusted freeze` pending row kept a retargeted head
    // whose `drift-fast` and `macos` never ran reading `required_pending` for
    // five and a half hours). On an old head a commit status that no required
    // rule names is another tool's wait, like the review status, and does not
    // count either. Check runs keep counting whatever their name: a
    // not-yet-created job `needs:` a running one.
    let head_is_old = head_older_than(pr, Utc::now(), NEVER_RAN_AFTER);
    let in_flight = |required: &crate::merge_steward::RequiredCheck| {
        pr.checks.iter().any(|check| {
            !check.status.eq_ignore_ascii_case("COMPLETED")
                && !superseded_status(&pr.checks, check)
                && (!head_is_old
                    || (!crate::merge_steward::is_review_gate(
                        &check.name,
                        &policy.approval_context,
                    ) && !unrequired_status(policy, check)))
                && required
                    .app_id
                    .is_none_or(|app_id| check.app_id == Some(app_id))
        })
    };
    let never_ran: Vec<&str> = absent
        .iter()
        .filter(|required| !in_flight(required))
        .map(|required| required.context.as_str())
        .collect();
    if !never_ran.is_empty() {
        return undated(
            format!("required_never_ran:{}", never_ran.join(",")),
            Some(context_names(policy, contexts)),
            SinceHint::HeadPushed,
        );
    }
    let since = policy
        .required_checks
        .iter()
        .filter(|required| contexts.contains(&required.label()))
        .filter_map(|required| selected_required_check(&pr.checks, required))
        .filter_map(|check| check.observed_at.clone())
        .min();
    let since = since.or_else(|| {
        pr.checks
            .iter()
            .filter(|check| !check.status.eq_ignore_ascii_case("COMPLETED"))
            .filter_map(|check| check.observed_at.clone())
            .min()
    });
    // Every pending required check is a check run that is still queued, and
    // none has started: the head waits for a runner, not for code or a person.
    // Agents read a long queue as "blocked" and stopped (2026-11-12, all macOS
    // slots busy), so this wait gets its own token and plain next action.
    let token = if waiting_for_capacity(pr, policy, contexts) {
        "capacity_queued"
    } else {
        "required_pending"
    };
    dated(
        token.to_owned(),
        since,
        "check_started",
        Some(context_names(policy, contexts)),
    )
}

/// A commit status a later row of the same context and the same app replaces.
/// GitHub decides a status context by its newest row; the REST history the
/// census reads keeps the older ones. A row from another creator does not
/// replace it, since [`selected_required_check`] would still select the bound
/// app's row.
fn superseded_status(
    checks: &[crate::merge_steward::StewardCheck],
    check: &crate::merge_steward::StewardCheck,
) -> bool {
    use crate::merge_steward::StewardCheckSource::StatusContext;
    check.source == StatusContext
        && checks.iter().any(|other| {
            other.source == StatusContext
                && other.name.eq_ignore_ascii_case(&check.name)
                && other.app_id == check.app_id
                && crate::merge_steward::cmp_recency(other, check) == std::cmp::Ordering::Greater
        })
}

/// A commit status whose context no required rule names.
fn unrequired_status(policy: &StewardPolicy, check: &crate::merge_steward::StewardCheck) -> bool {
    check.source == crate::merge_steward::StewardCheckSource::StatusContext
        && !policy
            .required_checks
            .iter()
            .any(|required| required.context.eq_ignore_ascii_case(&check.name))
}

/// A check run GitHub has accepted but no runner has started.
fn not_started(check: &crate::merge_steward::StewardCheck) -> bool {
    check.source == crate::merge_steward::StewardCheckSource::CheckRun
        && ["QUEUED", "WAITING", "PENDING", "REQUESTED"]
            .iter()
            .any(|state| check.status.eq_ignore_ascii_case(state))
}

/// Whether every pending required check is a queued check run and none is
/// running. A pending commit status (such as `review-verdict`) or any running
/// job makes the answer no.
fn waiting_for_capacity(
    pr: &StewardPullRequest,
    policy: &StewardPolicy,
    contexts: &[String],
) -> bool {
    let mut pending = 0_usize;
    for required in policy
        .required_checks
        .iter()
        .filter(|required| contexts.contains(&required.label()))
    {
        match selected_required_check(&pr.checks, required) {
            Some(check) if check.status.eq_ignore_ascii_case("COMPLETED") => {}
            Some(check) => {
                if !not_started(check) {
                    return false;
                }
                pending += 1;
            }
            None => {
                // Not reported yet: it waits behind jobs from the same source,
                // all of which must be queued too.
                let mut behind = pr.checks.iter().filter(|check| {
                    !check.status.eq_ignore_ascii_case("COMPLETED")
                        && required
                            .app_id
                            .is_none_or(|app_id| check.app_id == Some(app_id))
                });
                let mut any = false;
                if !behind.all(|check| {
                    any = true;
                    not_started(check)
                }) || !any
                {
                    return false;
                }
                pending += 1;
            }
        }
    }
    pending > 0
}

/// The newest observed time among the checks satisfying `labels`.
fn latest_check_time(
    pr: &StewardPullRequest,
    policy: &StewardPolicy,
    labels: &[String],
) -> Option<String> {
    policy
        .required_checks
        .iter()
        .filter(|required| labels.contains(&required.label()))
        .filter_map(|required| selected_required_check(&pr.checks, required))
        .filter_map(|check| check.observed_at.clone())
        .max()
}

fn required_labels(policy: &StewardPolicy) -> Vec<String> {
    policy
        .required_checks
        .iter()
        .map(crate::merge_steward::RequiredCheck::label)
        .collect()
}

fn find_label(pr: &StewardPullRequest, predicate: impl Fn(&str) -> bool) -> Option<String> {
    pr.labels.iter().find(|label| predicate(label)).cloned()
}

fn dated(
    token: String,
    since: Option<String>,
    source: &'static str,
    detail: Option<String>,
) -> (Stall, SinceHint) {
    let hint = if since.is_some() {
        SinceHint::Known
    } else {
        SinceHint::HeadPushed
    };
    (
        Stall {
            blocked_on: token,
            since_source: since.as_ref().map(|_| source),
            since,
            blocked_detail: detail,
            held_by: None,
            hold_activity: None,
            next_action: None,
            superseded: None,
            red_everywhere: None,
            loop_state: None,
            structured_hold: None,
            ..Stall::default()
        },
        hint,
    )
}

fn green(token: String, since: Option<String>, detail: Option<String>) -> (Stall, SinceHint) {
    dated(token, since, "checks_green", detail)
}

/// The row of a pull request an admission label holds: `owner_decision`
/// first, then every other hold (`superseded`, `PARKED/<platform>`,
/// `shipyard:hold`, `shipyard:no-auto-merge`) from the one definition
/// admission itself reads, with its in-flight detail.
fn held_row(pr: &StewardPullRequest) -> Option<(Stall, SinceHint)> {
    if let Some(label) = find_label(pr, |label| label.eq_ignore_ascii_case(OWNER_DECISION_LABEL)) {
        let detail = in_flight(pr);
        return Some(undated(
            "owner_decision".to_owned(),
            detail,
            SinceHint::Labeled(label),
        ));
    }
    let label = crate::merge_steward::excluded_admission_label(&pr.labels)?;
    Some(undated(
        format!("excluded_label:{label}"),
        in_flight(pr),
        SinceHint::Labeled(label),
    ))
}

/// Prefix of a held row's detail when the pull request can still land.
pub(super) const IN_FLIGHT_PREFIX: &str = "in flight: ";

/// Why a pull request held by `label` can still land, or `None`.
///
/// The steward withdraws admission granted before a hold label on its next
/// pass (`held_withdrawal`): it removes the merge-queue entry and disarms an
/// armed native auto-merge request. Until that pass runs, the entry can still
/// land with its merge group, so the row says so rather than reading as
/// safely held.
fn in_flight(pr: &StewardPullRequest) -> Option<String> {
    if let Some(position) = pr.queue_position {
        return Some(format!(
            "{IN_FLIGHT_PREFIX}in the merge queue at position {position}; the steward dequeues \
             a held pull request on its next pass, and until then it can still land with its \
             merge group"
        ));
    }
    if !pr.auto_merge_active {
        return None;
    }
    Some(format!(
        "{IN_FLIGHT_PREFIX}native auto-merge is armed; the steward disarms an armed request on \
         a held pull request on its next pass"
    ))
}

fn undated(token: String, detail: Option<String>, hint: SinceHint) -> (Stall, SinceHint) {
    (
        Stall {
            blocked_on: token,
            blocked_detail: detail,
            ..Stall::default()
        },
        hint,
    )
}

/// The mutation part that marks a pull request the base-poison hold kept
/// back this pass (`held_base_poisoned:<contexts>`).
const HELD_BASE_POISONED: &str = "held_base_poisoned:";

/// The `held_base_poisoned:<contexts>` token of a row the hold kept back.
fn held_by_base_poison(report: &PrReport) -> Option<&str> {
    report
        .mutation
        .as_deref()?
        .split(',')
        .find(|part| part.starts_with(HELD_BASE_POISONED))
}

/// Roll the rows up: counts by token and the oldest blocked rows.
///
/// A row the base-poison hold kept back is always listed (with its reason in
/// place of its token) and counted in `held`: it is approved and green, so
/// it would otherwise rank below older rows and vanish from the list.
#[must_use]
pub(super) fn summarize(reports: &[PrReport], now: DateTime<Utc>) -> BlockedSummary {
    let mut counts = BTreeMap::new();
    let mut aged = Vec::new();
    let mut held = Vec::new();
    for report in reports {
        let token = &report.blocked.blocked_on;
        *counts.entry(token.clone()).or_insert(0) += 1;
        let age = report
            .blocked
            .since
            .as_deref()
            .and_then(|since| DateTime::parse_from_rfc3339(since).ok())
            .map(|since| (now - since.with_timezone(&Utc)).num_minutes());
        if let Some(reason) = held_by_base_poison(report) {
            held.push(OldestBlocked {
                number: report.number,
                blocked_on: reason.to_owned(),
                // An undated row still shows, at age 0, rather than vanish.
                age_minutes: age.unwrap_or(0),
            });
            continue;
        }
        if NOT_BLOCKED.contains(&token.as_str()) {
            continue;
        }
        if let Some(age_minutes) = age {
            aged.push(OldestBlocked {
                number: report.number,
                blocked_on: token.clone(),
                age_minutes,
            });
        }
    }
    let by_age = |left: &OldestBlocked, right: &OldestBlocked| {
        right
            .age_minutes
            .cmp(&left.age_minutes)
            .then(left.number.cmp(&right.number))
    };
    aged.sort_by(by_age);
    aged.truncate(OLDEST_LISTED);
    let held_count = held.len();
    aged.extend(held);
    aged.sort_by(by_age);
    BlockedSummary {
        counts,
        oldest: aged,
        held: held_count,
    }
}

/// Fill `blocked` on every row of one pass. A dry run reads the approval
/// gate itself for heads the pass would admit; an apply pass reuses the
/// verdicts its admission attempts read. A failed dating read leaves `since`
/// null and never fails the pass.
#[cfg(test)]
pub(super) fn annotate(
    actions: &GitHubActions,
    observation: &RepoObservation,
    policy: &StewardPolicy,
    ledger: &StewardLedger,
    blockers: &ApprovalBlockers,
    read_gate: bool,
    reports: &mut [PrReport],
) {
    annotate_cached(
        actions,
        observation,
        policy,
        ledger,
        blockers,
        read_gate,
        false,
        reports,
        &crate::gate_cost::ReadCache::disabled(),
    );
}

/// [`annotate`] with a disk cache for the head-commit dating read. A commit's
/// committer date is fixed by its hash, so one read per head serves every
/// later pass; without it each pass re-read the date of every head whose row
/// is dated from its push (every draft, every waiting row), about a second
/// each, and that was the largest read cost of a pass.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) fn annotate_cached(
    actions: &GitHubActions,
    observation: &RepoObservation,
    policy: &StewardPolicy,
    ledger: &StewardLedger,
    blockers: &ApprovalBlockers,
    read_gate: bool,
    inspect_optional_review: bool,
    reports: &mut [PrReport],
    commit_dates: &crate::gate_cost::ReadCache,
) {
    let mut dry_run_blockers = ApprovalBlockers::new();
    for report in reports.iter_mut() {
        // A deferred row already names why it waits, and reading GitHub to
        // date it would spend the budget it was deferred to save.
        if super::pass_budget::is_deferred(report) {
            continue;
        }
        let Some(pr) = observation
            .prs
            .iter()
            .find(|pr| pr.fact.number == report.number)
        else {
            "unclassified".clone_into(&mut report.blocked.blocked_on);
            report.blocked.next_action = Some(super::next_action::NextAction::unclassified());
            continue;
        };
        let inspect_optional_review =
            inspect_optional_review && matches!(report.decision, StewardDecision::ArmMergeQueue);
        if read_gate
            && dry_run_reads_gate(&report.decision, policy)
            && !blockers.contains_key(&report.number)
            && let Ok((_, queue, blocker, hold)) = super::pr_mutations::read_report_gate(
                actions,
                observation,
                pr,
                ledger,
                inspect_optional_review,
            )
        {
            let number = pr.fact.number;
            let head = &pr.fact.head_sha;
            let discipline = policy.ejection_guards.infra_only_retry;
            let mut record =
                GateRecord::new(number, head, blocker, &queue, discipline).with_hold(hold);
            if let Some(ejection) = record.ejection.as_mut() {
                ejection.retry = super::pr_mutations::same_head_retry_verdict(
                    actions,
                    observation,
                    &crate::pr_queue_state::explain_pr_queue_state(&queue),
                    &policy.ejection_guards,
                )
                .as_ref()
                .map(SameHeadRetry::from_verdict);
            }
            // What an apply pass would find before its mutation: a head the
            // gate admits may still wait on a code-owner review.
            if record.blocker.is_none()
                && record.ejection.is_none()
                && matches!(report.decision, StewardDecision::ArmMergeQueue)
                && let Ok(crate::code_owners::CodeOwnerStatus::Missing { owners, .. }) =
                    super::code_owner_wait::read_status(
                        actions,
                        &observation.repo,
                        &observation.base,
                        pr,
                    )
            {
                record.code_owner_wait = Some(super::code_owner_wait::token(&owners));
            }
            dry_run_blockers.insert(report.number, record);
        }
        let record = blockers
            .get(&report.number)
            .or_else(|| dry_run_blockers.get(&report.number))
            .filter(|record| record.head.eq_ignore_ascii_case(&pr.fact.head_sha));
        let enqueued_at = observation.merge_group_enqueued_at.get(&report.number);
        let (mut blocked, hint) = classify(
            &RowFacts {
                pr: &pr.fact,
                decision: &report.decision,
                mutation: report.mutation.as_deref(),
                error: report.error.as_deref(),
                approval: record.map_or(GateRead::Unread, GateRecord::approval),
                enqueued_at: enqueued_at.map(String::as_str),
                ejection: record.and_then(|record| record.ejection.as_ref()),
            },
            policy,
        );
        if inspect_optional_review && blocked.blocked_on == "approval_excluded:stale_head" {
            "no_verdict".clone_into(&mut blocked.blocked_on);
        }
        if let Some(record) = record {
            record.annotate_hold(&mut blocked);
        }
        if blocked.blocked_on == "ready"
            && let Some(waiting) = record.and_then(|record| record.code_owner_wait.as_ref())
        {
            blocked.blocked_on.clone_from(waiting);
        }
        fill_since(
            actions,
            commit_dates,
            &observation.repo,
            pr,
            &hint,
            &mut blocked,
            !inspect_optional_review,
        );
        settle_fresh_head(&mut blocked, &pr.fact, Utc::now());
        super::billing_blocked::refine_row(actions, observation, pr, policy, &mut blocked);
        blocked.next_action = Some(super::next_action::for_row(
            &super::next_action::RowContext {
                repo: &observation.repo,
                base: &observation.base,
                pr: &pr.fact,
                policy,
                error: report.error.as_deref(),
            },
            &blocked,
        ));
        let read = |args: &[String]| actions.run_gh(args).map_err(|error| error.to_string());
        if let Some(advice) = super::derived_drift::advice(
            &read,
            &observation.repo,
            &pr.fact,
            policy,
            &blocked.blocked_on,
        ) {
            blocked.next_action = Some(advice);
        }
        report.blocked = blocked;
    }
}

/// Which rows a dry run reads the approval gate for: the heads an apply pass
/// would try to admit, and the heads whose only red required context is the
/// approval context. An apply pass reads no more than its admission does.
fn dry_run_reads_gate(decision: &StewardDecision, policy: &StewardPolicy) -> bool {
    match decision {
        StewardDecision::ArmMergeQueue => true,
        StewardDecision::RequiredFailed { contexts }
        | StewardDecision::WaitingRequired { contexts } => only_approval_contexts(policy, contexts),
        _ => false,
    }
}

fn counted_hold_time(
    actions: &GitHubActions,
    repo: &str,
    pr: &ObservedPr,
    hold: &HeldBy,
) -> Option<String> {
    let number = pr.fact.number;
    let id = hold.id?;
    let path = match hold.record {
        "comment" => format!("repos/{repo}/issues/comments/{id}"),
        "review" => format!("repos/{repo}/pulls/{number}/reviews/{id}"),
        _ => return None,
    };
    let record = super::gh_json(actions, &["api".to_owned(), path], "counted HOLD record").ok()?;
    if record.get("id")?.as_u64()? != id {
        return None;
    }
    let field = if hold.record == "comment" {
        let issue = format!("https://api.github.com/repos/{repo}/issues/{number}");
        if !record
            .get("issue_url")?
            .as_str()?
            .eq_ignore_ascii_case(&issue)
        {
            return None;
        }
        "created_at"
    } else {
        if !record
            .get("commit_id")?
            .as_str()?
            .eq_ignore_ascii_case(&pr.fact.head_sha)
        {
            return None;
        }
        "submitted_at"
    };
    let at = record.get(field)?.as_str()?;
    DateTime::parse_from_rfc3339(at).ok()?;
    Some(at.to_owned())
}

fn fill_since(
    actions: &GitHubActions,
    commit_dates: &crate::gate_cost::ReadCache,
    repo: &str,
    pr: &ObservedPr,
    hint: &SinceHint,
    blocked: &mut Stall,
    read_hold_time: bool,
) {
    if read_hold_time
        && blocked.blocked_on.starts_with("held:")
        && blocked.since_source != Some("hold_posted")
        && let Some(at) = blocked
            .held_by
            .as_ref()
            .and_then(|hold| counted_hold_time(actions, repo, pr, hold))
    {
        blocked.since_source = Some("hold_posted");
        blocked.since = Some(at);
    }
    if blocked.since.is_some() {
        return;
    }
    let (since, source) = match hint {
        SinceHint::Known => return,
        SinceHint::HeadPushed if is_never_ran(&blocked.blocked_on) => {
            // The committer date is the author's clock: a pull request opened
            // on an hour-old commit read as an hour overdue before GitHub had
            // created its first check (Generous-Corp/pulp#12799). The clock
            // starts no earlier than the pull request was opened (`createdAt`,
            // from the census listing), and stays unset unless both times are
            // known, so the dwell clock starts at the steward's first sighting
            // instead.
            let opened = pr.fact.created_at.clone();
            let pushed = head_commit_time(actions, commit_dates, repo, &pr.fact.head_sha);
            match never_ran_since(pushed.as_deref(), opened.as_deref()) {
                Some((since, source)) => (Some(since), source),
                None => (None, "head_commit"),
            }
        }
        SinceHint::HeadPushed => (
            head_commit_time(actions, commit_dates, repo, &pr.fact.head_sha),
            "head_commit",
        ),
        SinceHint::Labeled(label) => (
            label_time(actions, repo, pr.fact.number, label),
            "label_added",
        ),
    };
    if since.is_some() {
        blocked.since = since;
        blocked.since_source = Some(source);
    }
}

fn is_never_ran(token: &str) -> bool {
    token.split(':').next() == Some("required_never_ran")
}

/// When a never-ran head's wait began: the later of its committer date and the
/// pull request's creation, since a check can only be expected once both the
/// commit and the pull request exist, with its `since_source`. `None` unless
/// both were read: either alone can predate the wait by weeks (an old pull
/// request with a new head, or an old commit in a new pull request).
pub(super) fn never_ran_since(
    pushed: Option<&str>,
    opened: Option<&str>,
) -> Option<(String, &'static str)> {
    let parse = |at: &str| {
        DateTime::parse_from_rfc3339(at)
            .ok()
            .map(|at| at.with_timezone(&Utc))
    };
    let opened_at = parse(opened?)?;
    let pushed_at = parse(pushed?)?;
    let (since, source) = if pushed_at > opened_at {
        (pushed_at, "head_commit")
    } else {
        (opened_at, "pr_opened")
    };
    Some((
        since.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        source,
    ))
}

/// How long a never-ran head with no check or status older than this reads
/// `required_pending` rather than `required_never_ran`, measured from its
/// `since` (the later of the pull request's creation and the head's committer
/// date; GitHub gives no push time). GitHub created the first run 4 to 11 seconds after the
/// pull request on Generous-Corp/pulp#12799, #12856 and #12951, each of which
/// the steward first saw before any check existed and called never-ran; five
/// minutes covers a slow event delivery and still names a head whose CI never
/// started on the next pass.
pub(super) const FRESH_HEAD_GRACE: Duration = Duration::minutes(5);

/// A head whose wait began less than [`FRESH_HEAD_GRACE`] ago, and that has
/// no check older than that, has not been given time to start CI: it reads
/// `required_pending`. An unrelated app's status posted a second before
/// GitHub Actions created its first run does not end the grace; a retargeted
/// head keeps its old checks and is judged by them. A `since` in the future
/// (an author clock or `GIT_COMMITTER_DATE` ahead of now) is not fresh: its
/// age is unknown, and a head whose CI never starts must not read "checks
/// running" until that date.
pub(super) fn settle_fresh_head(blocked: &mut Stall, pr: &StewardPullRequest, now: DateTime<Utc>) {
    if !is_never_ran(&blocked.blocked_on) || head_older_than(pr, now, FRESH_HEAD_GRACE) {
        return;
    }
    let fresh = blocked
        .since
        .as_deref()
        .and_then(|since| DateTime::parse_from_rfc3339(since).ok())
        .map(|since| now - since.with_timezone(&Utc))
        .is_some_and(|age| Duration::zero() <= age && age < FRESH_HEAD_GRACE);
    if fresh {
        "required_pending".clone_into(&mut blocked.blocked_on);
    }
}

pub(super) fn head_commit_time(
    actions: &GitHubActions,
    commit_dates: &crate::gate_cost::ReadCache,
    repo: &str,
    head: &str,
) -> Option<String> {
    if !crate::merge_steward::is_full_sha(head) {
        return None;
    }
    // Keyed by the full hash, which fixes the committer date: never stale.
    let key = format!("head-commit-date:{repo}:{}", head.to_ascii_lowercase());
    if let Some(date) = commit_dates
        .get(&key)
        .and_then(|v| v.as_str().map(str::to_owned))
    {
        return Some(date);
    }
    let date = gh_json(
        actions,
        &["api".to_owned(), format!("repos/{repo}/commits/{head}")],
        "head commit time",
    )
    .ok()?
    .pointer("/commit/committer/date")
    .and_then(serde_json::Value::as_str)
    .map(str::to_owned)?;
    commit_dates.put(&key, &serde_json::Value::String(date.clone()));
    Some(date)
}

fn label_time(actions: &GitHubActions, repo: &str, number: u64, label: &str) -> Option<String> {
    let lines = actions
        .run_gh(&[
            "api".to_owned(),
            "--paginate".to_owned(),
            format!("repos/{repo}/issues/{number}/events?per_page=100"),
            "--jq".to_owned(),
            r#".[] | select(.event == "labeled") | [.label.name, .created_at] | @tsv"#.to_owned(),
        ])
        .ok()?;
    latest_label_time(&lines, label)
}

/// The newest `created_at` of a `labeled` event for `label` in tab-separated
/// `name<TAB>created_at` lines.
fn latest_label_time(lines: &str, label: &str) -> Option<String> {
    lines
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(name, _)| name.eq_ignore_ascii_case(label))
        .map(|(_, at)| at.trim().to_owned())
        .max()
}
