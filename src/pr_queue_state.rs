//! Classify one pull request's merge-queue state from GitHub's GraphQL facts.
//!
//! ## Why this is not read from `auto_merge`
//!
//! GitHub **consumes** a pull request's auto-merge request when the merge
//! queue admits it, and emits no `AutoMergeDisabledEvent` when it does. So
//! REST `pulls/<n>.auto_merge` and GraphQL `autoMergeRequest` are `null` for
//! every queued pull request. A reader that treats that `null` as "unarmed"
//! re-arms a queued pull request, and under `ALLGREEN` grouping a re-enqueue
//! of a head that already failed its checks fails every batch-mate with it.
//! Queue membership is `isInMergeQueue` / `mergeQueueEntry`, nothing else.
//!
//! ## How "a new head since the ejection" is decided
//!
//! By SHA, never by date and never by timeline position alone. GitHub orders
//! `PullRequestCommit` timeline items by the commit's own (author-controlled)
//! date, not by when it was pushed: a fix committed before an ejection and
//! pushed after it sits *before* the removal in the timeline. So the removed
//! head is read from the removal itself and compared with `headRefOid`.
//!
//! `RemovedFromMergeQueueEvent.beforeCommit` is the merge-group commit the
//! queue built, not the pull request's head: its second parent is the head the
//! queue removed. That parent is trusted only when it is a commit this pull
//! request is seen to have had (a `PullRequestCommit`, a force-push
//! `afterCommit`, or `headRefOid`). A removal GitHub never built a merge group
//! for (`merge_conflict`) has no `beforeCommit`; there, and whenever the
//! removed head cannot be established, the classifier falls back only to a
//! later `HeadRefForcePushedEvent` whose server timestamp and oid identify the
//! current head. A commit timeline item is author-controlled and is not push
//! evidence; a check suite's creation time can lag the push and is not evidence
//! either. With no authoritative push event, the answer is "no new head", which
//! refuses a re-arm (fail closed).
//!
//! A normal (non-force) push leaves no server-timestamped timeline item, so
//! the caller may attach the branch's repository activity page (see
//! [`attach_push_activity`]) under [`PUSH_ACTIVITY_KEY`]. A `push` or
//! `force_push` row whose `after` is the current head, on the pull request's
//! own head ref in the base repository, with a server `timestamp` strictly
//! later than the removal, is then accepted as that push. The classifier only
//! reads the attached rows; it never fetches. A missing, failed or malformed
//! attachment, a fork head, or a page that does not reach back past the
//! removal gives no credit.
//!
//! ## Limits
//!
//! The query reads `timelineItems(last: 100)`. That is a window: when
//! `pageInfo.hasPreviousPage` is `true`, [`PrQueueReport::requeues_without_new_head`]
//! is a lower bound and [`PrQueueReport::timeline_complete`] says so. A
//! capture that did not request `pageInfo` reports `None` (unmeasured), never
//! `Some(true)`.
//!
//! Actor identity is deliberately not consulted: every queue mutation in the
//! observed repositories is attributed to the same App actor whether Shipyard
//! or an agent driving `ghapp` issued it, so it cannot separate the two.
//!
//! The real-response corpus that pins this behaviour lives in
//! `tests/fixtures/github/`; `scripts/ghapp_queue_arm_guard.py` carries a
//! Python twin of this classifier asserted against the same expectations.

use serde::Serialize;
use serde_json::Value;

/// GraphQL document whose response [`classify_pr_queue_state`] consumes.
///
/// Variables: `owner`, `name`, `number`.
pub const PR_QUEUE_STATE_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){number state headRefOid headRefName isCrossRepository isInMergeQueue mergeQueueEntry{id state position headCommit{oid}} autoMergeRequest{enabledAt} timelineItems(last:100,itemTypes:[PULL_REQUEST_COMMIT,HEAD_REF_FORCE_PUSHED_EVENT,ADDED_TO_MERGE_QUEUE_EVENT,REMOVED_FROM_MERGE_QUEUE_EVENT,AUTO_MERGE_ENABLED_EVENT,AUTO_MERGE_DISABLED_EVENT,MERGED_EVENT]){pageInfo{hasPreviousPage} nodes{__typename ... on PullRequestCommit{commit{oid checkSuites(first:1){nodes{createdAt}}}} ... on HeadRefForcePushedEvent{createdAt afterCommit{oid}} ... on AddedToMergeQueueEvent{createdAt actor{login}} ... on RemovedFromMergeQueueEvent{createdAt reason actor{login} beforeCommit{oid parents(first:3){nodes{oid}}}} ... on AutoMergeEnabledEvent{createdAt actor{login}} ... on AutoMergeDisabledEvent{createdAt reason actor{login}} ... on MergedEvent{createdAt}}} holdLabels:timelineItems(last:100,itemTypes:[LABELED_EVENT,UNLABELED_EVENT]){nodes{__typename ... on LabeledEvent{createdAt label{name}} ... on UnlabeledEvent{createdAt label{name}}}}}}}";

/// Fixed preface printed ahead of every classification a human or agent reads.
pub const REST_AUTO_MERGE_PREFACE: &str = "REST pulls/<n>.auto_merge is null for every queued PR \
     (GitHub consumes auto-merge on enqueue) — never read it as 'unarmed'.";

/// Removal reasons after which re-adding the *same* head is a known failure:
/// the head's checks already failed, or it already conflicted. Under `ALLGREEN`
/// grouping such a re-add fails every batch-mate with it.
const RETRY_HAZARD_REASONS: &[&str] = &["failed_checks", "merge_conflict"];

/// Whether re-enqueuing the unchanged head after a removal for `reason` is the
/// `ALLGREEN` cascade (`failed_checks`, `merge_conflict`).
#[must_use]
pub fn same_head_requeue_cascades(reason: &str) -> bool {
    RETRY_HAZARD_REASONS
        .iter()
        .any(|hazard| reason.eq_ignore_ascii_case(hazard))
}

/// Whether the unchanged head may be re-enqueued after a removal for `reason`.
///
/// Only `invalid_merge_commit`: GitHub failed to build the merge commit, which
/// says nothing against the head, and it is the one removal Shipyard's own
/// admission policy re-arms after. Every other reason needs either a new head
/// or a person who knows why it was removed.
#[must_use]
pub fn same_head_requeue_allowed(reason: &str) -> bool {
    reason.eq_ignore_ascii_case("invalid_merge_commit")
}

/// Whether one of Shipyard's own enqueue paths may enqueue `head` now.
///
/// Shipyard's internal enqueues (`shipyard auto-merge` admission, the merge
/// steward) set `SHIPYARD_INTERNAL_QUEUE_MUTATION`, so the `ghapp` arm guard
/// steps aside for them. This is the head-scoped verdict those paths apply in
/// its place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum InternalEnqueueVerdict {
    /// Nothing on the timeline speaks against enqueuing this head.
    Admit,
    /// The queue removed this exact head for a reason that re-adding it
    /// repeats ([`same_head_requeue_cascades`]), and no new head followed.
    RefuseEjectedSameHead {
        /// `RemovedFromMergeQueueEvent.reason`.
        reason: String,
        /// `RemovedFromMergeQueueEvent.createdAt`.
        at: Option<String>,
    },
    /// The state could not be read. Never treated as permission.
    Unknown {
        /// What was missing or malformed.
        detail: String,
    },
}

impl InternalEnqueueVerdict {
    /// One line naming why the head is refused, for a refusal message.
    #[must_use]
    pub fn refusal(&self, pr: u64, head: &str) -> Option<String> {
        match self {
            Self::Admit => None,
            Self::RefuseEjectedSameHead { reason, at } => Some(format!(
                "merge queue removed PR #{pr} at head {head} for {reason}{} and no new head has \
                 been pushed since; refusing to re-enqueue the same head (a fresh ship-state \
                 does not change the head that failed). Push a fix, or have an operator \
                 re-enqueue it deliberately",
                at.as_deref()
                    .map_or_else(String::new, |at| format!(" at {at}"))
            )),
            Self::Unknown { detail } => Some(format!(
                "merge-queue state of PR #{pr} could not be determined ({detail}); refusing to \
                 enqueue head {head} blind"
            )),
        }
    }
}

/// Decide whether an internal enqueue of `head` is allowed, by head rather
/// than by when the caller's own attempt started.
///
/// Refuses only an unchanged head removed for `failed_checks` or
/// `merge_conflict`: re-adding it re-runs a known failure and, under
/// `ALLGREEN` grouping, fails its batch-mates. `invalid_merge_commit` says
/// nothing against the head, and `manual` (or any other reason) is a person's
/// or tool's decision that the attempt-scoped admission rules already handle,
/// so both admit here. A head that differs from the live head is left to the
/// caller's own head-drift check.
#[must_use]
pub fn internal_enqueue_verdict(report: &PrQueueReport, head: &str) -> InternalEnqueueVerdict {
    internal_enqueue_verdict_with(report, head, false)
}

/// Whether the steward's retry discipline refuses re-enqueuing the unchanged
/// head after a removal for `reason`: [`same_head_requeue_cascades`], plus
/// `invalid_merge_commit`.
///
/// GitHub removes an `invalid_merge_commit` head at once, and on the same
/// head it does so again: Generous-Corp/pulp#11698 was re-enqueued three times
/// in 21 minutes and removed each time, and the one re-enqueue that did build
/// a merge group failed its checks. Under the discipline the head needs a new
/// commit (merge the base once), like a `merge_conflict`.
#[must_use]
pub fn same_head_requeue_refused_by_discipline(reason: &str) -> bool {
    same_head_requeue_cascades(reason) || reason.eq_ignore_ascii_case("invalid_merge_commit")
}

/// [`internal_enqueue_verdict`], with `retry_discipline` also refusing an
/// unchanged head the queue removed for `invalid_merge_commit`
/// ([`same_head_requeue_refused_by_discipline`]).
#[must_use]
pub fn internal_enqueue_verdict_with(
    report: &PrQueueReport,
    head: &str,
    retry_discipline: bool,
) -> InternalEnqueueVerdict {
    let refused = |reason: &str| {
        if retry_discipline {
            same_head_requeue_refused_by_discipline(reason)
        } else {
            same_head_requeue_cascades(reason)
        }
    };
    match &report.state {
        PrQueueState::Unknown { detail } => InternalEnqueueVerdict::Unknown {
            detail: detail.clone(),
        },
        PrQueueState::Ejected {
            reason,
            at,
            new_head_since_removal: false,
            ..
        } if refused(reason)
            && report
                .head_oid
                .as_deref()
                .is_some_and(|live| live.eq_ignore_ascii_case(head)) =>
        {
            InternalEnqueueVerdict::RefuseEjectedSameHead {
                reason: reason.clone(),
                at: at.clone(),
            }
        }
        _ => InternalEnqueueVerdict::Admit,
    }
}

/// The merge-queue state of one pull request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "class", rename_all = "snake_case")]
pub enum PrQueueState {
    /// `state == MERGED`.
    Merged,
    /// `state == CLOSED`.
    Closed,
    /// In the merge queue now.
    Queued {
        /// `mergeQueueEntry.state`.
        entry_state: Option<String>,
        /// `mergeQueueEntry.position`.
        position: Option<u64>,
        /// Re-adds of an unchanged head after a failing removal, over the
        /// visible timeline.
        requeues_without_new_head: u32,
    },
    /// Auto-merge is armed and the queue has not admitted the PR yet.
    ArmedNotQueued {
        /// `autoMergeRequest.enabledAt`.
        enabled_at: Option<String>,
        /// Re-adds of an unchanged head after a failing removal.
        requeues_without_new_head: u32,
    },
    /// Open, not armed, and no queue removal is visible in the timeline
    /// window.
    NeverArmed,
    /// The last queue removal was not a merge and the PR is neither queued nor
    /// armed.
    Ejected {
        /// `RemovedFromMergeQueueEvent.reason` of the last removal.
        reason: String,
        /// `RemovedFromMergeQueueEvent.createdAt` of the last removal.
        at: Option<String>,
        /// Whether a commit or force-push follows the last removal.
        new_head_since_removal: bool,
        /// Re-adds of an unchanged head after a failing removal.
        requeues_without_new_head: u32,
    },
    /// The response could not be classified. Never treated as absence.
    Unknown {
        /// What was missing or malformed.
        detail: String,
    },
}

/// One fact the classification rests on, with the field it was read from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct QueueFact {
    /// Short fact name.
    pub name: String,
    /// The value read.
    pub value: Value,
    /// Field path inside the GraphQL response.
    pub source: String,
}

/// The last non-merge removal from the queue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Ejection {
    /// Removal reason, as GitHub spells it.
    pub reason: String,
    /// When the removal happened.
    pub at: Option<String>,
    /// Whether the current head differs from the head the queue removed.
    pub new_head_since: bool,
    /// The head the queue removed, when the removal names it.
    pub removed_head: Option<String>,
    /// How [`Ejection::new_head_since`] was decided.
    pub new_head_basis: NewHeadBasis,
    /// Timeline index of the removal item.
    pub timeline_index: usize,
    /// `beforeCommit.oid`: the merge-group commit the queue built and ran the
    /// required checks on, when the removal names one (`merge_conflict`
    /// removals do not).
    pub merge_group_commit: Option<String>,
}

/// How "a new head since the ejection" was decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NewHeadBasis {
    /// `headRefOid` compared with the head the removal names.
    RemovedHeadSha,
    /// The removal names no head; a later server-timestamped force-push event
    /// put `headRefOid` on the branch.
    PushAfterRemoval,
    /// The removal names no head; a repository activity row (attached under
    /// [`PUSH_ACTIVITY_KEY`]) shows a push of `headRefOid` to the pull
    /// request's head ref strictly after the removal.
    ActivityPushAfterRemoval,
    /// Neither: no evidence of a new head, so none is assumed.
    NoEvidence,
}

/// A classification plus every fact that produced it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PrQueueReport {
    /// PR number, when present in the response.
    pub pr: Option<u64>,
    /// `headRefOid`.
    pub head_oid: Option<String>,
    /// The classification.
    pub state: PrQueueState,
    /// The last queue removal, when it was not a merge.
    pub last_ejection: Option<Ejection>,
    /// Re-adds of an unchanged head after a failing removal.
    pub requeues_without_new_head: u32,
    /// `failed_checks` / `merge_conflict` removals of the *current* head over
    /// the visible timeline: the removals a same-head re-enqueue would repeat.
    /// A `manual` or `invalid_merge_commit` removal says nothing against the
    /// head and is not counted. A removal that names its head counts when that head is
    /// `headRefOid`; one that names none counts unless a later
    /// server-timestamped force-push event proves it predates the current head
    /// (or when no such event is visible), so an unattributable removal is
    /// charged to the current head rather than assumed away.
    pub ejections_of_current_head: u32,
    /// `Some(true)` when the timeline window reached the start of history,
    /// `Some(false)` when older items were cut off, `None` when unmeasured.
    pub timeline_complete: Option<bool>,
    /// Every fact consulted, with its source field.
    pub facts: Vec<QueueFact>,
}

/// Classify the pull request in a GraphQL response.
#[must_use]
pub fn classify_pr_queue_state(response: &Value) -> PrQueueState {
    explain_pr_queue_state(response).state
}

fn pull_request_node(response: &Value) -> Option<(&Value, &'static str)> {
    if let Some(node) = response
        .pointer("/data/repository/pullRequest")
        .filter(|node| node.is_object())
    {
        return Some((node, "data.repository.pullRequest"));
    }
    if let Some(node) = response
        .pointer("/data/node")
        .filter(|node| node.is_object())
    {
        return Some((node, "data.node"));
    }
    (response.is_object() && response.get("state").is_some()).then_some((response, "pullRequest"))
}

fn unknown(detail: impl Into<String>, facts: Vec<QueueFact>) -> PrQueueReport {
    PrQueueReport {
        pr: None,
        head_oid: None,
        state: PrQueueState::Unknown {
            detail: detail.into(),
        },
        last_ejection: None,
        requeues_without_new_head: 0,
        ejections_of_current_head: 0,
        timeline_complete: None,
        facts,
    }
}

fn is_new_head(typename: &str) -> bool {
    matches!(typename, "PullRequestCommit" | "HeadRefForcePushedEvent")
}

/// The commit a new-head timeline item put on the branch.
fn pushed_oid(node: &Value) -> Option<&str> {
    match node.get("__typename").and_then(Value::as_str)? {
        "PullRequestCommit" => node.pointer("/commit/oid").and_then(Value::as_str),
        "HeadRefForcePushedEvent" => node.pointer("/afterCommit/oid").and_then(Value::as_str),
        _ => None,
    }
}

/// The head a `RemovedFromMergeQueueEvent` removed: the second parent of its
/// `beforeCommit` merge-group commit, accepted only when it is one of `known`
/// (commits this pull request is seen to have had). `beforeCommit` itself is
/// accepted when it is already one of them.
fn removed_head(node: &Value, known: &[&str]) -> Option<String> {
    let before = node.get("beforeCommit").filter(|value| value.is_object())?;
    let is_known = |oid: &str| known.iter().any(|seen| seen.eq_ignore_ascii_case(oid));
    if let Some(oid) = before.get("oid").and_then(Value::as_str)
        && is_known(oid)
    {
        return Some(oid.to_owned());
    }
    match merge_group_parents(before)?.as_slice() {
        [_, head] if is_known(head) => Some((*head).to_owned()),
        _ => None,
    }
}

/// The parent oids of a removal's `beforeCommit` merge-group commit, or
/// `None` when the response does not carry them all (`parents` not selected,
/// a parent without an oid).
fn merge_group_parents(before: &Value) -> Option<Vec<&str>> {
    before
        .pointer("/parents/nodes")
        .and_then(Value::as_array)?
        .iter()
        .map(|parent| parent.get("oid").and_then(Value::as_str))
        .collect()
}

/// Whose removal one `RemovedFromMergeQueueEvent` was, judged against one
/// head. See [`removal_of`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemovalOf {
    /// The removal names the head: `beforeCommit` is the head, or the head is
    /// a parent of the `beforeCommit` merge-group commit.
    Head,
    /// The removal names another commit: `beforeCommit` is a two-parent
    /// merge-group commit, and neither it nor either parent is the head.
    OtherHead,
    /// The response cannot say: no `beforeCommit` (a `merge_conflict`
    /// removal, for which GitHub built no group), its parents not read or
    /// unreadable, or any count of parents other than two.
    Unattributable,
}

impl RemovalOf {
    /// Whether the removal must be charged to the head: it names the head,
    /// or it cannot be shown to name another one.
    #[must_use]
    pub const fn charges_head(self) -> bool {
        !matches!(self, Self::OtherHead)
    }
}

/// Whether the `RemovedFromMergeQueueEvent` `removal` is a hold taking the
/// pull request out: a `manual` removal while `shipyard:hold` was on it.
///
/// `shipyard hold` can run on any host, so its removals are in no steward's
/// ledger. The label events are the evidence every host reads. `queue` holds
/// them in a window of their own (`holdLabels`), so a pull request whose
/// labels change often does not push its queue events out of `timelineItems`.
/// With none in that window the removal is not excused.
#[must_use]
pub fn removal_was_a_hold(queue: &Value, removal: &Value) -> bool {
    let at = |node: &Value| {
        node.get("createdAt")
            .and_then(Value::as_str)
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
    };
    let manual = removal
        .get("reason")
        .and_then(Value::as_str)
        .is_some_and(|reason| reason.eq_ignore_ascii_case("manual"));
    let Some(removed_at) = at(removal).filter(|_| manual) else {
        return false;
    };
    queue
        .pointer("/data/repository/pullRequest/holdLabels/nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|node| {
            node.pointer("/label/name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.eq_ignore_ascii_case(crate::structured_hold::HOLD_LABEL))
        })
        .filter_map(|node| Some((at(node)?, node.get("__typename")?.as_str()?)))
        .filter(|(when, _)| *when <= removed_at)
        .max_by_key(|(when, _)| *when)
        .is_some_and(|(_, kind)| kind == "LabeledEvent")
}

/// Whose removal the `RemovedFromMergeQueueEvent` `node` was, judged against
/// `head`, by the same reading of `beforeCommit` this module's classifier
/// uses: `beforeCommit` is the merge-group commit the queue built, and the
/// head it removed is one of that commit's parents (the second, as GitHub
/// builds it). A `beforeCommit` equal to the head is also the head's.
///
/// Unlike [`removed_head`], this does not need the head to be a commit the
/// pull request was seen to have: the caller names it, so the question is
/// only whether this removal involved it.
#[must_use]
pub fn removal_of(node: &Value, head: &str) -> RemovalOf {
    let Some(before) = node.get("beforeCommit").filter(|value| value.is_object()) else {
        return RemovalOf::Unattributable;
    };
    let Some(oid) = before.get("oid").and_then(Value::as_str) else {
        return RemovalOf::Unattributable;
    };
    if oid.eq_ignore_ascii_case(head) {
        return RemovalOf::Head;
    }
    let Some(parents) = merge_group_parents(before) else {
        return RemovalOf::Unattributable;
    };
    if parents
        .iter()
        .any(|parent| parent.eq_ignore_ascii_case(head))
    {
        RemovalOf::Head
    } else if parents.len() == 2 {
        RemovalOf::OtherHead
    } else {
        // Only a two-parent merge group names its head. One parent (a squash
        // or rebase queue), none, or a full `parents(first:3)` page that may
        // be cut cannot rule the head out.
        RemovalOf::Unattributable
    }
}

/// The normal-push evidence a caller attached to a queue response: the pull
/// request node (for `headRefName` / `isCrossRepository`) and the activity
/// attachment under [`PUSH_ACTIVITY_KEY`]. With no attachment only a
/// timeline force-push can clear an unattributable removal.
#[derive(Clone, Copy, Debug, Default)]
pub struct PushEvidence<'a> {
    pr: Option<&'a Value>,
    activity: Option<&'a Value>,
}

impl<'a> PushEvidence<'a> {
    /// The evidence attached to `response` (a [`PR_QUEUE_STATE_QUERY`]
    /// answer), if any.
    #[must_use]
    pub fn of(response: &'a Value) -> Self {
        Self {
            pr: pull_request_node(response).map(|(node, _)| node),
            activity: response.get(PUSH_ACTIVITY_KEY),
        }
    }
}

/// Whether the removal at `nodes[index]` is charged to `head`: it names the
/// head ([`RemovalOf::Head`]), or it names no head ([`RemovalOf::Unattributable`]).
///
/// An unattributable removal is charged unless authoritative evidence shows
/// the current head arrived after it:
///
/// - a later, server-timestamped `HeadRefForcePushedEvent` identifies the
///   current head, no earlier force-push or `PullRequestCommit` of it does,
///   and `timeline_complete` is `Some(true)` (`hasPreviousPage: false`). In a
///   truncated or unmeasured window an earlier push of the same head can sit
///   on a page that was never read, so a later push proves nothing; or
/// - the attached repository activity page (`evidence`) has a `push` or
///   `force_push` row of the current head strictly after the removal, and no
///   row at or before it names that head (see [`activity_push_after_removal`]).
///
/// Commit timeline items are author-controlled and cannot prove push order;
/// check-suite creation is also deliberately ignored because it can lag the
/// push. Without authoritative evidence the removal counts: counting costs at
/// most one approval newer than the removal, while dropping it could let a
/// head that keeps failing in the queue be re-armed without a fresh review.
/// Only a removal that names another head ([`RemovalOf::OtherHead`]) or
/// demonstrably predates the current head's arrival is left out.
#[must_use]
pub fn removal_charges_head(
    nodes: &[Value],
    index: usize,
    head: &str,
    timeline_complete: Option<bool>,
    evidence: PushEvidence<'_>,
) -> bool {
    let Some(node) = nodes.get(index) else {
        return true;
    };
    match removal_of(node, head) {
        RemovalOf::OtherHead => false,
        RemovalOf::Head => true,
        RemovalOf::Unattributable => {
            !(timeline_settles(nodes, index, head, timeline_complete)
                || activity_push_after_removal(evidence, nodes, index, head))
        }
    }
}

/// The timeline-only rule: a later force-push of `head`, none earlier, in a
/// complete window.
fn timeline_settles(
    nodes: &[Value],
    index: usize,
    head: &str,
    timeline_complete: Option<bool>,
) -> bool {
    timeline_complete == Some(true) && push_after_removal(nodes, index, head)
}

/// Whether the first re-add (at `add`) after the hazard removal at `removal`
/// re-added the head that removal removed, decided by SHA: against the next
/// removal's head, or against `queued_head` (`headRefOid` while the pull
/// request is still queued) when no removal follows. `None` when the SHAs
/// cannot say, and the caller falls back to timeline order.
fn same_head_re_add(
    nodes: &[Value],
    removed_heads: &[Option<String>],
    removal: usize,
    add: usize,
    queued_head: Option<&str>,
) -> Option<bool> {
    let removed = removed_heads.get(removal)?.as_deref()?;
    let next_removal = nodes.iter().enumerate().skip(add + 1).find(|(_, node)| {
        node.get("__typename").and_then(Value::as_str) == Some("RemovedFromMergeQueueEvent")
    });
    let re_added = match next_removal {
        Some((index, _)) => removed_heads.get(index)?.as_deref()?,
        None => queued_head?,
    };
    Some(re_added.eq_ignore_ascii_case(removed))
}

/// Whether `head` is a new head since the removal at `index`, and on what basis.
///
/// A removal that names no head credits a later push only under the same
/// rules as [`removal_charges_head`]: a later `HeadRefForcePushedEvent` of
/// `head` with no earlier force-push or `PullRequestCommit` of it in a complete
/// window ([`NewHeadBasis::PushAfterRemoval`]), or an attached activity row
/// ([`NewHeadBasis::ActivityPushAfterRemoval`]). Anything else is no credit,
/// so the re-arm or requeue fails closed.
fn new_head_since(
    nodes: &[Value],
    index: usize,
    removed: Option<&str>,
    head: Option<&str>,
    timeline_complete: Option<bool>,
    evidence: PushEvidence<'_>,
) -> (bool, NewHeadBasis) {
    let Some(head) = head else {
        return (false, NewHeadBasis::NoEvidence);
    };
    if let Some(removed) = removed {
        return (
            !removed.eq_ignore_ascii_case(head),
            NewHeadBasis::RemovedHeadSha,
        );
    }
    if timeline_settles(nodes, index, head, timeline_complete) {
        return (true, NewHeadBasis::PushAfterRemoval);
    }
    if activity_push_after_removal(evidence, nodes, index, head) {
        return (true, NewHeadBasis::ActivityPushAfterRemoval);
    }
    (false, NewHeadBasis::NoEvidence)
}

fn push_after_removal(nodes: &[Value], index: usize, head: &str) -> bool {
    // A force-push back to a head already visible before this removal (by an
    // earlier force-push or an earlier `PullRequestCommit`) is not a new
    // arrival; it only proves the branch was rewritten to the same SHA. A
    // `PullRequestCommit`'s placement is author-controlled, but here it can
    // only keep the removal charged, so trusting it fails closed.
    if nodes[..index]
        .iter()
        .filter_map(pushed_oid)
        .any(|oid| oid.eq_ignore_ascii_case(head))
    {
        return false;
    }
    nodes
        .iter()
        .skip(index + 1)
        .filter_map(authoritative_push_oid)
        .any(|oid| oid.eq_ignore_ascii_case(head))
}

/// The only timeline item with authoritative server push timing.
fn authoritative_push_oid(node: &Value) -> Option<&str> {
    (node.get("__typename").and_then(Value::as_str) == Some("HeadRefForcePushedEvent"))
        .then(|| node.pointer("/afterCommit/oid").and_then(Value::as_str))
        .flatten()
}

/// Top-level key, beside `data`, under which a caller attaches the head
/// branch's repository activity page to a [`PR_QUEUE_STATE_QUERY`] response.
///
/// Shape: `{"headRef": <name>, "crossRepository": false, "rows": [...]}` for a
/// page that was read, `{"error": <detail>}` for one that was not. GitHub's
/// GraphQL responses carry only `data`, `errors` and `extensions`, so the key
/// can only come from the caller.
pub const PUSH_ACTIVITY_KEY: &str = "pushActivity";

/// The one activity page read per pull request and head.
pub const PUSH_ACTIVITY_PAGE: usize = 100;

/// One validated activity row.
struct ActivityRow<'a> {
    before: &'a str,
    after: &'a str,
    kind: &'a str,
    at: chrono::DateTime<chrono::Utc>,
}

fn parse_time(value: Option<&Value>) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(value?.as_str()?)
        .ok()
        .map(|at| at.with_timezone(&chrono::Utc))
}

/// The attached activity rows, newest first, or `None` when there is no
/// usable page: nothing attached, a fetch error, a fork or unknown head
/// repository, a head ref that differs from the pull request's, more rows
/// than one page holds, rows out of order, or any row that is not a
/// well-formed activity on `refs/heads/<headRef>`. One bad row voids the page.
fn activity_rows(evidence: PushEvidence<'_>) -> Option<Vec<ActivityRow<'_>>> {
    let activity = evidence.activity?.as_object()?;
    if activity.contains_key("error") {
        return None;
    }
    if activity.get("crossRepository") != Some(&Value::Bool(false)) {
        return None;
    }
    let head_ref = activity
        .get("headRef")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())?;
    if let Some(pr) = evidence.pr {
        if pr.get("isCrossRepository").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        if let Some(name) = pr.get("headRefName").and_then(Value::as_str)
            && name != head_ref
        {
            return None;
        }
    }
    let rows = activity.get("rows")?.as_array()?;
    if rows.len() > PUSH_ACTIVITY_PAGE {
        return None;
    }
    let full_ref = format!("refs/heads/{head_ref}");
    let mut parsed = Vec::with_capacity(rows.len());
    for row in rows {
        let after = row
            .get("after")
            .and_then(Value::as_str)
            .filter(|oid| !oid.is_empty())?;
        let before = row
            .get("before")
            .and_then(Value::as_str)
            .filter(|oid| !oid.is_empty())?;
        let kind = row.get("activity_type").and_then(Value::as_str)?;
        if row.get("ref").and_then(Value::as_str) != Some(full_ref.as_str()) {
            return None;
        }
        let at = parse_time(row.get("timestamp"))?;
        if parsed
            .last()
            .is_some_and(|newer: &ActivityRow<'_>| newer.at < at)
        {
            return None;
        }
        parsed.push(ActivityRow {
            before,
            after,
            kind,
            at,
        });
    }
    Some(parsed)
}

/// Whether the attached activity page proves `head` was pushed to the pull
/// request's head ref after the removal at `nodes[index]`, which names no head.
///
/// Credit needs all of:
///
/// - a usable page ([`activity_rows`]) that reaches back past the removal: a
///   row strictly older than the removal's `createdAt`, so every push between
///   that row and now is on the page;
/// - no row at or before the removal whose `after` is `head`, and no
///   `HeadRefForcePushedEvent` of `head` before the removal in the timeline:
///   a head already on the branch then is not a new arrival;
/// - a page that is not full (fewer than [`PUSH_ACTIVITY_PAGE`] rows), or
///   whose oldest row is the branch's `branch_creation`: otherwise an earlier
///   push of `head` may be on a page that was never read;
/// - the oldest row strictly after the removal has a `before` other than
///   `head`;
/// - a `push` or `force_push` row whose `after` is `head`, with a server
///   `timestamp` strictly later than the removal.
///
/// A `PullRequestCommit`'s timeline position is not consulted here: GitHub
/// sorts it by the author-controlled commit date, so a fix committed before
/// the removal and pushed after it sits before the removal (the real 9653
/// capture). The activity rows are server-timestamped and say when it arrived.
#[must_use]
pub fn activity_push_after_removal(
    evidence: PushEvidence<'_>,
    nodes: &[Value],
    index: usize,
    head: &str,
) -> bool {
    let Some(rows) = activity_rows(evidence) else {
        return false;
    };
    let Some(removed_at) = nodes
        .get(index)
        .and_then(|node| parse_time(node.get("createdAt")))
    else {
        return false;
    };
    let names_head = |row: &ActivityRow<'_>| row.after.eq_ignore_ascii_case(head);
    if !rows.iter().any(|row| row.at < removed_at) {
        return false;
    }
    // A full page proves nothing about older pushes: an earlier push of the
    // head can sit on the next page, out of the veto's sight. Only a page
    // whose oldest row is the branch's creation is the whole history.
    if rows.len() >= PUSH_ACTIVITY_PAGE
        && rows.last().is_none_or(|row| row.kind != "branch_creation")
    {
        return false;
    }
    // The first push after the removal must move the branch off some other
    // commit: one whose `before` is the head says the head was already the
    // tip when it was pushed.
    if rows
        .iter()
        .rev()
        .find(|row| row.at > removed_at)
        .is_some_and(|first| first.before.eq_ignore_ascii_case(head))
    {
        return false;
    }
    if rows
        .iter()
        .any(|row| row.at <= removed_at && names_head(row))
    {
        return false;
    }
    if nodes[..index]
        .iter()
        .filter_map(authoritative_push_oid)
        .any(|oid| oid.eq_ignore_ascii_case(head))
    {
        return false;
    }
    rows.iter().any(|row| {
        row.at > removed_at && names_head(row) && matches!(row.kind, "push" | "force_push")
    })
}

/// Whether `response` has a non-merge removal that names no head (or whose
/// removed head cannot be established) and that the timeline's own force-push
/// rule does not settle: the only case in which the activity page can change
/// the classification, so the only case worth a fetch.
#[must_use]
pub fn push_activity_wanted(response: &Value) -> bool {
    let Some((pr, _)) = pull_request_node(response) else {
        return false;
    };
    if !pr
        .get("state")
        .and_then(Value::as_str)
        .is_some_and(|state| state.eq_ignore_ascii_case("OPEN"))
    {
        return false;
    }
    let Some(head) = pr.get("headRefOid").and_then(Value::as_str) else {
        return false;
    };
    let Some(nodes) = pr.pointer("/timelineItems/nodes").and_then(Value::as_array) else {
        return false;
    };
    let timeline_complete = pr
        .pointer("/timelineItems/pageInfo/hasPreviousPage")
        .and_then(Value::as_bool)
        .map(|has_previous| !has_previous);
    let known = nodes
        .iter()
        .filter_map(pushed_oid)
        .chain(Some(head))
        .collect::<Vec<_>>();
    nodes.iter().enumerate().any(|(index, node)| {
        node.get("__typename").and_then(Value::as_str) == Some("RemovedFromMergeQueueEvent")
            && !node
                .get("reason")
                .and_then(Value::as_str)
                .is_some_and(|reason| reason.eq_ignore_ascii_case("merged"))
            && (removal_of(node, head) == RemovalOf::Unattributable
                || removed_head(node, &known).is_none())
            && !timeline_settles(nodes, index, head, timeline_complete)
    })
}

/// The REST path of the one activity page read for `head_ref` in `repo`, or
/// `None` when the ref name has a character that would need escaping in a
/// query string (then no page is read and the removal stays charged).
#[must_use]
pub fn push_activity_path(repo: &str, head_ref: &str) -> Option<String> {
    let plain = |text: &str| {
        !text.is_empty()
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
    };
    (plain(repo) && plain(head_ref)).then(|| {
        format!("repos/{repo}/activity?ref=refs/heads/{head_ref}&per_page={PUSH_ACTIVITY_PAGE}")
    })
}

type ActivityCacheKey = (String, u64, String, String);

/// Activity pages already read, by (repository, pull request, head, head ref).
/// An entry lives [`ACTIVITY_CACHE_TTL`], about one steward pass.
static ACTIVITY_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<ActivityCacheKey, (std::time::Instant, Value)>>,
> = std::sync::LazyLock::new(Default::default);

const ACTIVITY_CACHE_TTL: std::time::Duration = std::time::Duration::from_mins(4);

/// Attach the head branch's activity page to `response` (a
/// [`PR_QUEUE_STATE_QUERY`] answer for a pull request in `repo`) under
/// [`PUSH_ACTIVITY_KEY`], when [`push_activity_wanted`] says it can matter.
///
/// `fetch` is the caller's App-authenticated REST read (`gh api <path>`
/// through its existing client); it returns the body or an error for a failed
/// or non-2xx read. One page is read per (pull request, head) and reused for
/// [`ACTIVITY_CACHE_TTL`]. A fork head, an unreadable head ref, a fetch error
/// or a body that is not a JSON array attaches `{"error": ...}`, which the
/// classifier reads as no evidence. A response that already carries the key is
/// left alone.
pub fn attach_push_activity<F>(response: &mut Value, repo: &str, fetch: F)
where
    F: FnOnce(&str) -> Result<String, String>,
{
    if response.get(PUSH_ACTIVITY_KEY).is_some() || !push_activity_wanted(response) {
        return;
    }
    let attachment = read_push_activity(response, repo, fetch);
    if let Some(object) = response.as_object_mut() {
        object.insert(PUSH_ACTIVITY_KEY.to_owned(), attachment);
    }
}

fn read_push_activity<F>(response: &Value, repo: &str, fetch: F) -> Value
where
    F: FnOnce(&str) -> Result<String, String>,
{
    let error = |detail: &str| serde_json::json!({ "error": detail });
    let Some((pr, _)) = pull_request_node(response) else {
        return error("no pull request in the response");
    };
    if pr.get("isCrossRepository").and_then(Value::as_bool) != Some(false) {
        return error("the head is not proven to be in the base repository (fork or unread)");
    }
    let Some(head_ref) = pr.get("headRefName").and_then(Value::as_str) else {
        return error("headRefName is missing");
    };
    let (Some(number), Some(head)) = (
        pr.get("number").and_then(Value::as_u64),
        pr.get("headRefOid").and_then(Value::as_str),
    ) else {
        return error("number or headRefOid is missing");
    };
    let Some(path) = push_activity_path(repo, head_ref) else {
        return error("the repository or head ref name cannot be put in a query string");
    };
    let key = (
        repo.to_ascii_lowercase(),
        number,
        head.to_ascii_lowercase(),
        head_ref.to_owned(),
    );
    if let Ok(cache) = ACTIVITY_CACHE.lock()
        && let Some((at, value)) = cache.get(&key)
        && at.elapsed() < ACTIVITY_CACHE_TTL
    {
        return value.clone();
    }
    let attachment = match fetch(&path) {
        Ok(body) => match serde_json::from_str::<Value>(&body) {
            Ok(Value::Array(rows)) => serde_json::json!({
                "headRef": head_ref,
                "crossRepository": false,
                "rows": rows,
            }),
            Ok(_) => error("the activity page is not a JSON array"),
            Err(parse) => error(&format!("the activity page is not JSON: {parse}")),
        },
        Err(detail) => error(&format!("the activity page is unreadable: {detail}")),
    };
    if let Ok(mut cache) = ACTIVITY_CACHE.lock() {
        cache.retain(|_, (at, _)| at.elapsed() < ACTIVITY_CACHE_TTL);
        cache.insert(key, (std::time::Instant::now(), attachment.clone()));
    }
    attachment
}

/// Classify and report every fact, with the field path it came from.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn explain_pr_queue_state(response: &Value) -> PrQueueReport {
    let mut facts = Vec::new();
    if let Some(errors) = response.get("errors").and_then(Value::as_array)
        && !errors.is_empty()
    {
        let messages = errors
            .iter()
            .filter_map(|error| error.get("message").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("; ");
        return unknown(format!("GraphQL errors: {messages}"), facts);
    }
    let Some((pr, root)) = pull_request_node(response) else {
        return unknown("response carries no pull request object", facts);
    };
    let evidence = PushEvidence::of(response);
    let fact = |facts: &mut Vec<QueueFact>, name: &str, value: Value, field: &str| {
        facts.push(QueueFact {
            name: name.to_owned(),
            value,
            source: format!("{root}.{field}"),
        });
    };

    let number = pr.get("number").and_then(Value::as_u64);
    let head_oid = pr
        .get("headRefOid")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let Some(state) = pr.get("state").and_then(Value::as_str) else {
        return unknown(format!("{root}.state is missing"), facts);
    };
    fact(&mut facts, "state", Value::from(state), "state");
    let Some(in_queue) = pr.get("isInMergeQueue").and_then(Value::as_bool) else {
        return unknown(format!("{root}.isInMergeQueue is missing"), facts);
    };
    fact(
        &mut facts,
        "is_in_merge_queue",
        Value::from(in_queue),
        "isInMergeQueue",
    );
    let entry = pr.get("mergeQueueEntry").filter(|entry| !entry.is_null());
    fact(
        &mut facts,
        "merge_queue_entry",
        entry.cloned().unwrap_or(Value::Null),
        "mergeQueueEntry",
    );
    let auto_merge = pr.get("autoMergeRequest").filter(|value| !value.is_null());
    fact(
        &mut facts,
        "auto_merge_request",
        auto_merge.cloned().unwrap_or(Value::Null),
        "autoMergeRequest",
    );
    let Some(nodes) = pr.pointer("/timelineItems/nodes").and_then(Value::as_array) else {
        return unknown(format!("{root}.timelineItems.nodes is missing"), facts);
    };
    let timeline_complete = pr
        .pointer("/timelineItems/pageInfo/hasPreviousPage")
        .and_then(Value::as_bool)
        .map(|has_previous| !has_previous);
    fact(
        &mut facts,
        "timeline_complete",
        timeline_complete.map_or(Value::Null, Value::from),
        "timelineItems.pageInfo.hasPreviousPage",
    );
    if let Some(activity) = evidence.activity {
        facts.push(QueueFact {
            name: "push_activity".to_owned(),
            value: match activity.get("rows").and_then(Value::as_array) {
                Some(rows) => serde_json::json!({ "rows": rows.len() }),
                None => serde_json::json!({ "error": activity.get("error").cloned() }),
            },
            source: PUSH_ACTIVITY_KEY.to_owned(),
        });
    }

    // Every commit this pull request is seen to have had: a removed head read
    // off a merge-group commit is trusted only when it is one of these.
    let known_heads = nodes
        .iter()
        .filter_map(pushed_oid)
        .chain(head_oid.as_deref())
        .collect::<Vec<_>>();
    let removed_heads = nodes
        .iter()
        .map(|node| {
            (node.get("__typename").and_then(Value::as_str) == Some("RemovedFromMergeQueueEvent"))
                .then(|| removed_head(node, &known_heads))
                .flatten()
        })
        .collect::<Vec<_>>();

    // Walk the timeline once, in its own order.
    let mut requeues = 0_u32;
    let mut requeue_indices = Vec::new();
    // The hazard removal awaiting its first re-add, and whether an authoritative
    // server-timestamped push has followed it (the fallback when SHAs cannot
    // decide).
    let mut hazard_pending: Option<(usize, bool)> = None;
    let mut last_removal: Option<(usize, String, Option<String>)> = None;
    let mut last_new_head: Option<usize> = None;
    for (index, node) in nodes.iter().enumerate() {
        let typename = node.get("__typename").and_then(Value::as_str).unwrap_or("");
        if is_new_head(typename) {
            if authoritative_push_oid(node).is_some()
                && let Some((_, pushed)) = hazard_pending.as_mut()
            {
                *pushed = true;
            }
            last_new_head = Some(index);
            continue;
        }
        match typename {
            "RemovedFromMergeQueueEvent" => {
                let reason = node
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("UNKNOWN")
                    .to_owned();
                hazard_pending = same_head_requeue_cascades(&reason).then_some((index, false));
                let at = node
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                last_removal = Some((index, reason, at));
            }
            "AddedToMergeQueueEvent" => {
                if let Some((removal, pushed)) = hazard_pending
                    && same_head_re_add(
                        nodes,
                        &removed_heads,
                        removal,
                        index,
                        in_queue.then_some(head_oid.as_deref()).flatten(),
                    )
                    .unwrap_or(!pushed)
                {
                    requeues += 1;
                    requeue_indices.push(index);
                }
                hazard_pending = None;
            }
            _ => {}
        }
    }
    fact(
        &mut facts,
        "requeues_without_new_head",
        Value::from(requeues),
        &format!(
            "timelineItems.nodes{requeue_indices:?} (AddedToMergeQueueEvent directly after a \
             failed_checks/merge_conflict RemovedFromMergeQueueEvent of the same head: the \
             removed heads' SHAs when both removals name one, else no commit or force-push \
             between in timeline order)"
        ),
    );

    let last_removal_seen = last_removal.as_ref().map(|(index, _, _)| *index);
    let last_ejection = last_removal
        .filter(|(_, reason, _)| !reason.eq_ignore_ascii_case("merged"))
        .map(|(index, reason, at)| {
            let removed_head = removed_heads[index].clone();
            let (new_head_since, new_head_basis) = new_head_since(
                nodes,
                index,
                removed_head.as_deref(),
                head_oid.as_deref(),
                timeline_complete,
                evidence,
            );
            Ejection {
                new_head_since,
                removed_head,
                new_head_basis,
                reason,
                at,
                timeline_index: index,
                merge_group_commit: nodes[index]
                    .pointer("/beforeCommit/oid")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
            }
        });
    let ejections_of_current_head =
        count_ejections_of_head(nodes, head_oid.as_deref(), timeline_complete, evidence);
    fact(
        &mut facts,
        "ejections_of_current_head",
        Value::from(ejections_of_current_head),
        "timelineItems.nodes[] (failed_checks/merge_conflict RemovedFromMergeQueueEvent whose \
         removed head is headRefOid; a removal naming no head counts unless a later \
         server-timestamped force-push event or an attached repository activity push row \
         identifies headRefOid)",
    );
    if let Some(ejection) = &last_ejection {
        fact(
            &mut facts,
            "last_ejection",
            serde_json::json!({
                "reason": ejection.reason,
                "at": ejection.at,
                "new_head_since": ejection.new_head_since,
                "removed_head": ejection.removed_head,
                "head": head_oid,
                "basis": ejection.new_head_basis,
            }),
            &format!(
                "timelineItems.nodes[{}] (RemovedFromMergeQueueEvent; {})",
                ejection.timeline_index,
                match ejection.new_head_basis {
                    NewHeadBasis::RemovedHeadSha =>
                        "new head = headRefOid differs from beforeCommit's second parent",
                    NewHeadBasis::PushAfterRemoval =>
                        "no removed head named; new head = a later server-timestamped \
                         force-push event whose oid is headRefOid",
                    NewHeadBasis::ActivityPushAfterRemoval =>
                        "no removed head named; new head = a repository activity push row \
                         (pushActivity) whose after is headRefOid, later than the removal",
                    NewHeadBasis::NoEvidence =>
                        "no removed head named and no later push of headRefOid; no new head \
                         assumed",
                }
            ),
        );
    }

    let state = match state.to_ascii_uppercase().as_str() {
        "MERGED" => PrQueueState::Merged,
        "CLOSED" => PrQueueState::Closed,
        "OPEN" if in_queue => PrQueueState::Queued {
            entry_state: entry
                .and_then(|entry| entry.get("state"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            position: entry
                .and_then(|entry| entry.get("position"))
                .and_then(Value::as_u64),
            requeues_without_new_head: requeues,
        },
        "OPEN" if auto_merge.is_some() => PrQueueState::ArmedNotQueued {
            enabled_at: auto_merge
                .and_then(|request| request.get("enabledAt"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            requeues_without_new_head: requeues,
        },
        "OPEN" => match &last_ejection {
            Some(ejection) => PrQueueState::Ejected {
                reason: ejection.reason.clone(),
                at: ejection.at.clone(),
                new_head_since_removal: ejection.new_head_since,
                requeues_without_new_head: requeues,
            },
            // A truncated window with no removal and no new head in it could
            // be hiding an older same-head ejection; that is not "never armed".
            None if timeline_complete == Some(false)
                && last_removal_seen.is_none()
                && last_new_head.is_none() =>
            {
                PrQueueState::Unknown {
                    detail: "timelineItems window is truncated and contains no queue removal and \
                             no new head, so an older ejection of this head cannot be ruled out"
                        .to_owned(),
                }
            }
            None => PrQueueState::NeverArmed,
        },
        other => {
            return PrQueueReport {
                pr: number,
                head_oid,
                state: PrQueueState::Unknown {
                    detail: format!("unrecognized pull request state `{other}`"),
                },
                last_ejection,
                requeues_without_new_head: requeues,
                ejections_of_current_head,
                timeline_complete,
                facts,
            };
        }
    };
    PrQueueReport {
        pr: number,
        head_oid,
        state,
        last_ejection,
        requeues_without_new_head: requeues,
        ejections_of_current_head,
        timeline_complete,
        facts,
    }
}

/// `failed_checks` / `merge_conflict` removals of `head`; see
/// [`PrQueueReport::ejections_of_current_head`].
fn count_ejections_of_head(
    nodes: &[Value],
    head: Option<&str>,
    timeline_complete: Option<bool>,
    evidence: PushEvidence<'_>,
) -> u32 {
    let Some(head) = head else {
        return 0;
    };
    let mut count = 0_u32;
    for (index, node) in nodes.iter().enumerate() {
        if node.get("__typename").and_then(Value::as_str) != Some("RemovedFromMergeQueueEvent") {
            continue;
        }
        let reason = node.get("reason").and_then(Value::as_str).unwrap_or("");
        if !same_head_requeue_cascades(reason) {
            continue;
        }
        if removal_charges_head(nodes, index, head, timeline_complete, evidence) {
            count += 1;
        }
    }
    count
}

impl PrQueueState {
    /// Stable snake-case class name, identical to the serialized tag.
    #[must_use]
    pub const fn class(&self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::Closed => "closed",
            Self::Queued { .. } => "queued",
            Self::ArmedNotQueued { .. } => "armed_not_queued",
            Self::NeverArmed => "never_armed",
            Self::Ejected { .. } => "ejected",
            Self::Unknown { .. } => "unknown",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/github");

    fn fixture(name: &str) -> Value {
        let raw = std::fs::read_to_string(format!("{FIXTURES}/{name}")).expect("fixture");
        serde_json::from_str(&raw).expect("fixture JSON")
    }

    fn expected() -> Value {
        fixture("expected_classifications.json")
    }

    /// Fixture `name` with the activity page its expectation names under
    /// `push_activity` attached, as [`attach_push_activity`] would.
    fn with_fixture_activity(name: &str, want: &Value) -> Value {
        let mut response = fixture(name);
        if let Some(activity) = want.get("push_activity").and_then(Value::as_str) {
            let page = fixture(activity);
            response[PUSH_ACTIVITY_KEY] = serde_json::json!({
                "headRef": page["head_ref"],
                "crossRepository": false,
                "rows": page["rows"],
            });
        }
        response
    }

    /// The #8811 capture with its removal reason replaced.
    fn same_head_ejection(reason: &str) -> Value {
        let mut response = fixture("pr_real_8811_same_head_ejected.json");
        let nodes = response
            .pointer_mut("/data/repository/pullRequest/timelineItems/nodes")
            .and_then(Value::as_array_mut)
            .expect("timeline nodes");
        let removal = nodes.last_mut().expect("removal node");
        removal["reason"] = Value::from(reason);
        response
    }

    const HEAD_8811: &str = "e147f2d09972babcc9977e82a46470e17f9de538";

    /// Across every real capture, [`removal_of`] (the ejection cap's reading)
    /// charges each removal to the head [`removed_head`] (the classifier's
    /// reading) names, and to no other commit the pull request had.
    #[test]
    fn removal_of_agrees_with_removed_head_on_every_real_capture() {
        let mut checked = 0;
        for entry in std::fs::read_dir(FIXTURES).expect("fixtures") {
            let path = entry.expect("entry").path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !name.starts_with("pr_real_")
                || path.extension().and_then(|ext| ext.to_str()) != Some("json")
            {
                continue;
            }
            let value = fixture(name);
            let Some(nodes) = value
                .pointer("/data/repository/pullRequest/timelineItems/nodes")
                .and_then(Value::as_array)
            else {
                continue;
            };
            let known = nodes.iter().filter_map(pushed_oid).collect::<Vec<_>>();
            for node in nodes.iter().filter(|node| {
                node.get("__typename").and_then(Value::as_str) == Some("RemovedFromMergeQueueEvent")
            }) {
                match removed_head(node, &known) {
                    Some(head) => {
                        assert_eq!(removal_of(node, &head), RemovalOf::Head, "{name}");
                        for other in known.iter().filter(|oid| !oid.eq_ignore_ascii_case(&head)) {
                            assert_eq!(removal_of(node, other), RemovalOf::OtherHead, "{name}");
                        }
                        checked += 1;
                    }
                    // No `beforeCommit` (`merge_conflict`, some `manual`):
                    // charged to every head.
                    None if node.get("beforeCommit").is_none_or(Value::is_null) => {
                        for oid in &known {
                            assert!(removal_of(node, oid).charges_head(), "{name}");
                        }
                    }
                    // A group whose head is outside this window's commits.
                    None => {}
                }
            }
        }
        assert!(checked >= 4, "only {checked} attributed removals checked");
    }

    #[test]
    fn internal_enqueue_refuses_the_same_head_after_failed_checks() {
        let report = explain_pr_queue_state(&fixture("pr_real_8811_same_head_ejected.json"));
        let verdict = internal_enqueue_verdict(&report, HEAD_8811);
        assert_eq!(
            verdict,
            InternalEnqueueVerdict::RefuseEjectedSameHead {
                reason: "failed_checks".to_owned(),
                at: Some("2026-09-25T04:12:51Z".to_owned()),
            }
        );
        let message = verdict.refusal(8811, HEAD_8811).expect("refusal message");
        assert!(message.contains("failed_checks"), "{message}");
        assert!(message.contains(HEAD_8811), "{message}");
        let conflict = explain_pr_queue_state(&same_head_ejection("merge_conflict"));
        assert!(matches!(
            internal_enqueue_verdict(&conflict, HEAD_8811),
            InternalEnqueueVerdict::RefuseEjectedSameHead { .. }
        ));
    }

    #[test]
    fn internal_enqueue_admits_a_new_head_and_non_cascading_reasons() {
        let new_head = explain_pr_queue_state(&fixture("pr_ejected_new_head.json"));
        let head = new_head.head_oid.clone().expect("head");
        assert_eq!(
            internal_enqueue_verdict(&new_head, &head),
            InternalEnqueueVerdict::Admit
        );
        for reason in ["invalid_merge_commit", "manual"] {
            let report = explain_pr_queue_state(&same_head_ejection(reason));
            assert_eq!(
                internal_enqueue_verdict(&report, HEAD_8811),
                InternalEnqueueVerdict::Admit,
                "{reason}"
            );
        }
        assert_eq!(
            internal_enqueue_verdict(
                &explain_pr_queue_state(&fixture("pr_never_armed.json")),
                HEAD_8811
            ),
            InternalEnqueueVerdict::Admit
        );
    }

    #[test]
    fn internal_enqueue_never_reads_an_unreadable_state_as_permission() {
        let report = explain_pr_queue_state(&serde_json::json!({"errors":[{"message":"boom"}]}));
        let verdict = internal_enqueue_verdict(&report, HEAD_8811);
        assert!(matches!(verdict, InternalEnqueueVerdict::Unknown { .. }));
        assert!(verdict.refusal(1, HEAD_8811).is_some());
    }

    #[test]
    fn queued_pr_with_null_auto_merge_is_queued_not_unarmed() {
        let report = explain_pr_queue_state(&fixture("pr_queued.json"));
        assert_eq!(report.pr, Some(8669));
        assert_eq!(
            report.state,
            PrQueueState::Queued {
                entry_state: Some("AWAITING_CHECKS".to_owned()),
                position: Some(1),
                requeues_without_new_head: 0,
            }
        );
        assert!(report.last_ejection.is_none());
        let auto_merge = report
            .facts
            .iter()
            .find(|fact| fact.name == "auto_merge_request")
            .expect("auto-merge fact");
        assert!(auto_merge.value.is_null());
        assert_eq!(
            auto_merge.source,
            "data.repository.pullRequest.autoMergeRequest"
        );
    }

    #[test]
    fn never_armed_pr_is_never_armed() {
        assert_eq!(
            classify_pr_queue_state(&fixture("pr_never_armed.json")),
            PrQueueState::NeverArmed
        );
    }

    #[test]
    fn armed_pr_outside_the_queue_is_armed_not_queued() {
        assert_eq!(
            classify_pr_queue_state(&fixture("pr_armed_not_queued.json")),
            PrQueueState::ArmedNotQueued {
                enabled_at: Some("2026-09-21T23:10:04Z".to_owned()),
                requeues_without_new_head: 0,
            }
        );
    }

    #[test]
    fn re_enqueue_without_new_head_is_counted_on_a_queued_pr() {
        let report = explain_pr_queue_state(&fixture("pr_ejected_requeued.json"));
        assert_eq!(
            report.state,
            PrQueueState::Queued {
                entry_state: Some("AWAITING_CHECKS".to_owned()),
                position: Some(3),
                requeues_without_new_head: 1,
            }
        );
        let ejection = report.last_ejection.expect("ejection history");
        assert_eq!(ejection.reason, "failed_checks");
        assert!(!ejection.new_head_since);
    }

    #[test]
    fn ejection_history_counts_same_head_requeues_without_unproven_push_timing() {
        let report = explain_pr_queue_state(&fixture("pr_ejected_history.json"));
        // The merge_conflict removal is followed only by an author-controlled
        // commit timeline item, so it remains charged; the four failed_checks
        // re-adds are charged too.
        assert_eq!(report.requeues_without_new_head, 5);
        assert_eq!(
            report.state,
            PrQueueState::ArmedNotQueued {
                enabled_at: Some("2026-09-22T18:57:52Z".to_owned()),
                requeues_without_new_head: 5,
            }
        );
        let ejection = report.last_ejection.expect("ejection history");
        assert_eq!(ejection.reason, "failed_checks");
        assert!(!ejection.new_head_since);
    }

    #[test]
    fn merged_removal_is_not_an_ejection() {
        let report = explain_pr_queue_state(&fixture("pr_merged.json"));
        assert_eq!(report.state, PrQueueState::Merged);
        assert!(report.last_ejection.is_none());
        let mut open = fixture("pr_merged.json");
        open["data"]["repository"]["pullRequest"]["state"] = Value::from("OPEN");
        // Even with the state forced open, a `merged` removal never reads as
        // an ejection.
        assert_eq!(classify_pr_queue_state(&open), PrQueueState::NeverArmed);
    }

    #[test]
    fn every_fixture_matches_the_shared_expectations() {
        let expected = expected();
        let mut checked = 0;
        for (name, want) in expected.as_object().expect("object") {
            if name.starts_with('_') {
                continue;
            }
            let report = explain_pr_queue_state(&with_fixture_activity(name, want));
            assert_eq!(report.state.class(), want["class"], "{name}");
            assert_eq!(report.pr, want["pr"].as_u64(), "{name}");
            assert_eq!(
                u64::from(report.requeues_without_new_head),
                want["requeues_without_new_head"].as_u64().expect("count"),
                "{name}"
            );
            assert_eq!(
                report
                    .last_ejection
                    .as_ref()
                    .map_or(Value::Null, |ejection| Value::from(ejection.reason.clone())),
                want["last_ejection_reason"],
                "{name}"
            );
            if let Some(new_head) = want.get("last_ejection_new_head_since") {
                assert_eq!(
                    report
                        .last_ejection
                        .as_ref()
                        .map(|ejection| ejection.new_head_since),
                    new_head.as_bool(),
                    "{name}"
                );
            }
            if let Some(count) = want.get("ejections_of_current_head") {
                assert_eq!(
                    Some(u64::from(report.ejections_of_current_head)),
                    count.as_u64(),
                    "{name}"
                );
            }
            if let Some(commit) = want.get("merge_group_commit") {
                assert_eq!(
                    report
                        .last_ejection
                        .as_ref()
                        .and_then(|ejection| ejection.merge_group_commit.as_deref()),
                    commit.as_str(),
                    "{name}"
                );
            }
            match &report.state {
                PrQueueState::Queued {
                    entry_state,
                    position,
                    ..
                } => {
                    assert_eq!(entry_state.as_deref(), want["entry_state"].as_str());
                    assert_eq!(*position, want["position"].as_u64());
                }
                PrQueueState::ArmedNotQueued { enabled_at, .. } => {
                    assert_eq!(enabled_at.as_deref(), want["enabled_at"].as_str());
                }
                PrQueueState::Ejected {
                    reason,
                    new_head_since_removal,
                    ..
                } => {
                    assert_eq!(Some(reason.as_str()), want["reason"].as_str(), "{name}");
                    assert_eq!(
                        Some(*new_head_since_removal),
                        want["new_head_since_removal"].as_bool(),
                        "{name}"
                    );
                }
                _ => {}
            }
            checked += 1;
        }
        // Control: the loop must actually have visited the whole corpus,
        // including the real ejected captures and the labelled synthetic ones.
        assert_eq!(checked, 16);
    }

    #[test]
    fn ejected_pr_reports_whether_a_new_head_followed() {
        // Derived from the real 8702 capture: drop the final re-add and mark
        // it out of the queue, which is the state an agent sees between the
        // ejection and its re-enqueue.
        let mut value = fixture("pr_ejected_requeued.json");
        let pr = &mut value["data"]["repository"]["pullRequest"];
        pr["isInMergeQueue"] = Value::from(false);
        pr["mergeQueueEntry"] = Value::Null;
        pr["timelineItems"]["nodes"]
            .as_array_mut()
            .expect("nodes")
            .pop();
        assert_eq!(
            classify_pr_queue_state(&value),
            PrQueueState::Ejected {
                reason: "failed_checks".to_owned(),
                at: Some("2026-09-22T20:29:00Z".to_owned()),
                new_head_since_removal: false,
                requeues_without_new_head: 0,
            }
        );
        // A force-push that names no commit is not evidence of a new head.
        value["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"]
            .as_array_mut()
            .expect("nodes")
            .push(serde_json::json!({"__typename": "HeadRefForcePushedEvent"}));
        assert!(matches!(
            classify_pr_queue_state(&value),
            PrQueueState::Ejected {
                new_head_since_removal: false,
                ..
            }
        ));
        // One that put the current head on the branch is.
        value["data"]["repository"]["pullRequest"]["headRefOid"] = Value::from(PUSHED_HEAD);
        value["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"]
            .as_array_mut()
            .expect("nodes")
            .push(serde_json::json!({
                "__typename": "HeadRefForcePushedEvent",
                "afterCommit": {"oid": PUSHED_HEAD},
            }));
        // This fixture carries no pageInfo, so an earlier push of the head may
        // be unread and the later push is no proof yet.
        assert!(matches!(
            classify_pr_queue_state(&value),
            PrQueueState::Ejected {
                new_head_since_removal: false,
                ..
            }
        ));
        value["data"]["repository"]["pullRequest"]["timelineItems"]["pageInfo"] =
            serde_json::json!({"hasPreviousPage": false});
        assert!(matches!(
            classify_pr_queue_state(&value),
            PrQueueState::Ejected {
                new_head_since_removal: true,
                ..
            }
        ));
    }

    #[test]
    fn unreadable_responses_are_unknown_never_never_armed() {
        for value in [
            serde_json::json!({}),
            serde_json::json!({"errors": [{"message": "rate limited"}]}),
            serde_json::json!({"data": {"repository": {"pullRequest": {"state": "OPEN"}}}}),
            serde_json::json!({"data": {"repository": {"pullRequest": {
                "state": "OPEN", "isInMergeQueue": false}}}}),
        ] {
            assert!(
                matches!(
                    classify_pr_queue_state(&value),
                    PrQueueState::Unknown { .. }
                ),
                "{value}"
            );
        }
    }

    #[test]
    fn real_truncated_same_head_ejection_is_ejected_without_new_head() {
        // 8638's real timeline cut right after a failed_checks removal that was
        // followed, live, by a same-head re-enqueue.
        let value = fixture("pr_real_truncated_same_head_ejected.json");
        assert_eq!(value["_provenance"]["source_pr"], "Generous-Corp/pulp#8638");
        assert_eq!(
            classify_pr_queue_state(&value),
            PrQueueState::Ejected {
                reason: "failed_checks".to_owned(),
                at: Some("2026-09-22T10:26:42Z".to_owned()),
                new_head_since_removal: false,
                requeues_without_new_head: 4,
            }
        );
    }

    #[test]
    fn truncated_window_without_removal_or_new_head_is_unknown() {
        let value = fixture("pr_synthetic_truncated_window.json");
        assert!(matches!(
            classify_pr_queue_state(&value),
            PrQueueState::Unknown { .. }
        ));
        // Control: the same window marked complete is an ordinary never-armed PR.
        let mut complete = value;
        complete["data"]["repository"]["pullRequest"]["timelineItems"]["pageInfo"]["hasPreviousPage"] =
            Value::from(false);
        assert_eq!(classify_pr_queue_state(&complete), PrQueueState::NeverArmed);
    }

    #[test]
    fn truncated_timeline_is_reported_not_hidden() {
        let mut value = fixture("pr_never_armed.json");
        value["data"]["repository"]["pullRequest"]["timelineItems"]["pageInfo"] =
            serde_json::json!({"hasPreviousPage": true});
        assert_eq!(
            explain_pr_queue_state(&value).timeline_complete,
            Some(false)
        );
        assert_eq!(
            explain_pr_queue_state(&fixture("pr_never_armed.json")).timeline_complete,
            None
        );
    }

    const PUSHED_HEAD: &str = "1111111111111111111111111111111111111111";
    const BACKDATED_FIXTURE: &str = "pr_real_8912_backdated_fix_after_ejection.json";
    /// The head the queue removed from 8912: `beforeCommit`'s second parent.
    const REMOVED_8912: &str = "f4b97cb8e4458072e2ff10429c2361ec3b446b5e";
    /// The back-dated fix pushed after the ejection.
    const FIX_8912: &str = "c246e05b54069e800a8d1e5f8f4c9d5e841818d7";

    fn pr_mut(value: &mut Value) -> &mut Value {
        &mut value["data"]["repository"]["pullRequest"]
    }

    fn nodes_mut(value: &mut Value) -> &mut Vec<Value> {
        pr_mut(value)["timelineItems"]["nodes"]
            .as_array_mut()
            .expect("nodes")
    }

    fn removal_index(value: &Value) -> usize {
        value["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"]
            .as_array()
            .expect("nodes")
            .iter()
            .rposition(|node| node["__typename"] == "RemovedFromMergeQueueEvent")
            .expect("removal")
    }

    #[test]
    fn backdated_fix_pushed_after_the_ejection_is_a_new_head() {
        let value = fixture(BACKDATED_FIXTURE);
        assert_eq!(value["_provenance"]["source_pr"], "Generous-Corp/pulp#8912");
        // Control: GitHub really does sort the back-dated fix BEFORE the
        // removal, so timeline position alone would say "no new head".
        let nodes = value["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"]
            .as_array()
            .expect("nodes");
        let fix_index = nodes
            .iter()
            .position(|node| node["commit"]["oid"] == FIX_8912)
            .expect("fix commit");
        assert!(fix_index < removal_index(&value));
        let report = explain_pr_queue_state(&value);
        let ejection = report.last_ejection.expect("ejection");
        assert_eq!(ejection.removed_head.as_deref(), Some(REMOVED_8912));
        assert_eq!(ejection.new_head_basis, NewHeadBasis::RemovedHeadSha);
        assert!(ejection.new_head_since);
        assert_eq!(
            report.state,
            PrQueueState::Ejected {
                reason: "failed_checks".to_owned(),
                at: Some("2026-09-27T05:52:04Z".to_owned()),
                new_head_since_removal: true,
                requeues_without_new_head: 0,
            }
        );
    }

    #[test]
    fn the_head_the_queue_removed_is_still_the_same_head() {
        let mut value = fixture(BACKDATED_FIXTURE);
        pr_mut(&mut value)["headRefOid"] = Value::from(REMOVED_8912);
        let ejection = explain_pr_queue_state(&value)
            .last_ejection
            .expect("ejection");
        assert_eq!(ejection.new_head_basis, NewHeadBasis::RemovedHeadSha);
        assert!(!ejection.new_head_since);
        // Even with a push of that same head after the removal: equal SHAs
        // are the same head whatever the timeline says.
        nodes_mut(&mut value).push(serde_json::json!({
            "__typename": "HeadRefForcePushedEvent",
            "afterCommit": {"oid": REMOVED_8912},
        }));
        assert!(matches!(
            classify_pr_queue_state(&value),
            PrQueueState::Ejected {
                new_head_since_removal: false,
                ..
            }
        ));
    }

    #[test]
    fn force_push_to_an_older_sha_is_a_new_head() {
        let mut value = fixture(BACKDATED_FIXTURE);
        let older = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
        pr_mut(&mut value)["headRefOid"] = Value::from(older);
        nodes_mut(&mut value).push(serde_json::json!({
            "__typename": "HeadRefForcePushedEvent",
            "afterCommit": {"oid": older},
        }));
        let ejection = explain_pr_queue_state(&value)
            .last_ejection
            .expect("ejection");
        assert_eq!(ejection.removed_head.as_deref(), Some(REMOVED_8912));
        assert!(ejection.new_head_since);
    }

    #[test]
    fn missing_before_commit_falls_back_to_pushes_and_fails_closed() {
        let mut value = fixture(BACKDATED_FIXTURE);
        let index = removal_index(&value);
        nodes_mut(&mut value)[index]
            .as_object_mut()
            .expect("removal")
            .remove("beforeCommit");
        // No removed head, and the back-dated fix sorts before the removal:
        // no evidence of a new head, so none is assumed and a re-arm is refused.
        let ejection = explain_pr_queue_state(&value)
            .last_ejection
            .expect("ejection");
        assert_eq!(ejection.removed_head, None);
        assert_eq!(ejection.new_head_basis, NewHeadBasis::NoEvidence);
        assert!(!ejection.new_head_since);
        // A later push of some other commit is still not the current head.
        nodes_mut(&mut value).push(serde_json::json!({
            "__typename": "PullRequestCommit",
            "commit": {"oid": PUSHED_HEAD},
        }));
        assert!(
            !explain_pr_queue_state(&value)
                .last_ejection
                .expect("ejection")
                .new_head_since
        );
        // A later server-timestamped force-push of the current head is.
        pr_mut(&mut value)["headRefOid"] = Value::from(PUSHED_HEAD);
        assert!(
            !explain_pr_queue_state(&value)
                .last_ejection
                .expect("ejection")
                .new_head_since,
            "a later PullRequestCommit is not authoritative push evidence"
        );
        nodes_mut(&mut value).push(serde_json::json!({
            "__typename": "HeadRefForcePushedEvent",
            "createdAt": "2026-09-27T06:00:00Z",
            "afterCommit": {"oid": PUSHED_HEAD},
        }));
        let ejection = explain_pr_queue_state(&value)
            .last_ejection
            .expect("ejection");
        assert_eq!(ejection.new_head_basis, NewHeadBasis::PushAfterRemoval);
        assert!(ejection.new_head_since);
    }

    #[test]
    fn a_merge_group_parent_this_pr_never_had_is_not_trusted() {
        let mut value = fixture(BACKDATED_FIXTURE);
        let index = removal_index(&value);
        nodes_mut(&mut value)[index]["beforeCommit"]["parents"]["nodes"][1]["oid"] =
            Value::from(PUSHED_HEAD);
        let ejection = explain_pr_queue_state(&value)
            .last_ejection
            .expect("ejection");
        assert_eq!(ejection.removed_head, None);
        assert_eq!(ejection.new_head_basis, NewHeadBasis::NoEvidence);
        assert!(!ejection.new_head_since);
    }

    #[test]
    fn requeue_count_compares_removed_heads_not_timeline_position() {
        // A failed_checks removal of A, a back-dated fix B that sorts before
        // it, a re-add, and a second removal naming B: the re-add enqueued a
        // new head, which timeline order alone would count as a same-head
        // re-enqueue.
        let a = REMOVED_8912;
        let b = FIX_8912;
        let removal = |head: &str| {
            serde_json::json!({
                "__typename": "RemovedFromMergeQueueEvent",
                "reason": "failed_checks",
                "createdAt": "2026-09-27T05:52:04Z",
                "beforeCommit": {"oid": "ffff", "parents": {"nodes": [{"oid": "base"}, {"oid": head}]}},
            })
        };
        let build = |second: &str| {
            serde_json::json!({"data": {"repository": {"pullRequest": {
                "number": 1, "state": "OPEN", "headRefOid": b,
                "isInMergeQueue": false, "mergeQueueEntry": null, "autoMergeRequest": null,
                "timelineItems": {"pageInfo": {"hasPreviousPage": false}, "nodes": [
                    {"__typename": "PullRequestCommit", "commit": {"oid": a}},
                    {"__typename": "AddedToMergeQueueEvent", "createdAt": "t0"},
                    {"__typename": "PullRequestCommit", "commit": {"oid": b}},
                    removal(a),
                    {"__typename": "AddedToMergeQueueEvent", "createdAt": "t1"},
                    removal(second),
                ]},
            }}}})
        };
        assert_eq!(
            explain_pr_queue_state(&build(b)).requeues_without_new_head,
            0
        );
        // Control: the same shape with the second removal naming A again is a
        // same-head re-enqueue.
        assert_eq!(
            explain_pr_queue_state(&build(a)).requeues_without_new_head,
            1
        );
    }

    #[test]
    fn node_lookup_shape_is_accepted() {
        let value = fixture("pr_queued.json");
        let node =
            serde_json::json!({"data": {"node": value["data"]["repository"]["pullRequest"]}});
        assert_eq!(classify_pr_queue_state(&node).class(), "queued");
    }

    /// #11698's timeline (head 28d1ad64): one `failed_checks`, then three
    /// immediate `invalid_merge_commit` removals of the unchanged head, each
    /// re-enqueued by the steward because the last removal "said nothing
    /// against the head".
    fn pulp_11698(new_head_after: bool) -> Value {
        let head = "28d1ad64d883cbf89852906b9096ac7f75fdb65f";
        let group = "7cea025de6dc8ed1d2dd4de6bb0b8408c9440c71";
        let base = "a09d5269eda655aaa12726a8fa6808daa47a375a";
        let mut nodes =
            vec![serde_json::json!({"__typename":"PullRequestCommit","commit":{"oid":head}})];
        nodes.push(serde_json::json!({"__typename":"AddedToMergeQueueEvent","createdAt":"2026-11-07T01:06:43Z"}));
        nodes.push(serde_json::json!({"__typename":"RemovedFromMergeQueueEvent","createdAt":"2026-11-07T02:25:14Z","reason":"failed_checks","beforeCommit":{"oid":group,"parents":{"nodes":[{"oid":base},{"oid":head}]}}}));
        for (added, removed) in [
            ("02:33:12", "02:33:27"),
            ("02:44:30", "02:44:45"),
            ("02:54:49", "02:55:05"),
        ] {
            nodes.push(serde_json::json!({"__typename":"AddedToMergeQueueEvent","createdAt":format!("2026-11-07T{added}Z")}));
            nodes.push(serde_json::json!({"__typename":"RemovedFromMergeQueueEvent","createdAt":format!("2026-11-07T{removed}Z"),"reason":"invalid_merge_commit","beforeCommit":null}));
        }
        let live = if new_head_after {
            let fix = "b644622a4395220429eeaf5aa1ace84566a37765";
            nodes.push(serde_json::json!({"__typename":"HeadRefForcePushedEvent","createdAt":"2026-11-07T03:54:57Z","afterCommit":{"oid":fix}}));
            fix
        } else {
            head
        };
        serde_json::json!({"data":{"repository":{"pullRequest":{
            "number":11698,"state":"OPEN","headRefOid":live,"isInMergeQueue":false,
            "mergeQueueEntry":null,"autoMergeRequest":null,
            "timelineItems":{"pageInfo":{"hasPreviousPage":false},"nodes":nodes}}}}})
    }

    #[test]
    fn the_retry_discipline_refuses_an_invalid_merge_commit_head() {
        let head = "28d1ad64d883cbf89852906b9096ac7f75fdb65f";
        let report = explain_pr_queue_state(&pulp_11698(false));
        // Without the discipline the last removal admits the same head again.
        assert_eq!(
            internal_enqueue_verdict(&report, head),
            InternalEnqueueVerdict::Admit
        );
        assert!(matches!(
            internal_enqueue_verdict_with(&report, head, true),
            InternalEnqueueVerdict::RefuseEjectedSameHead { reason, .. }
                if reason == "invalid_merge_commit"
        ));
        // A new head is a different head.
        let fixed = explain_pr_queue_state(&pulp_11698(true));
        assert_eq!(
            internal_enqueue_verdict_with(&fixed, "b644622a4395220429eeaf5aa1ace84566a37765", true),
            InternalEnqueueVerdict::Admit
        );
        assert!(same_head_requeue_refused_by_discipline("merge_conflict"));
        assert!(!same_head_requeue_refused_by_discipline("manual"));
    }

    /// A hidden earlier push of the head in a truncated or unmeasured window
    /// means a visible later push is no proof of a new arrival, so the
    /// unattributable removal stays in `ejections_of_current_head`.
    #[test]
    fn a_later_push_clears_an_unattributable_ejection_only_in_a_complete_window() {
        let head = "1111111111111111111111111111111111111111";
        let other = "2222222222222222222222222222222222222222";
        let response = |page_info: Value| {
            serde_json::json!({"data":{"repository":{"pullRequest":{
                "number":1,"state":"OPEN","headRefOid":head,"isInMergeQueue":false,
                "mergeQueueEntry":null,"autoMergeRequest":null,
                "timelineItems":{"pageInfo":page_info,"nodes":[
                    {"__typename":"RemovedFromMergeQueueEvent","createdAt":"2026-10-04T01:00:00Z",
                     "reason":"merge_conflict","beforeCommit":null},
                    {"__typename":"HeadRefForcePushedEvent","createdAt":"2026-10-04T02:00:00Z",
                     "afterCommit":{"oid":other}},
                    {"__typename":"HeadRefForcePushedEvent","createdAt":"2026-10-04T03:00:00Z",
                     "afterCommit":{"oid":head}}]}}}}})
        };
        let complete =
            explain_pr_queue_state(&response(serde_json::json!({"hasPreviousPage": false})));
        assert_eq!(complete.ejections_of_current_head, 0);
        for page_info in [
            serde_json::json!({"hasPreviousPage": true}),
            serde_json::json!({}),
            Value::Null,
        ] {
            let report = explain_pr_queue_state(&response(page_info.clone()));
            assert_eq!(report.ejections_of_current_head, 1, "{page_info}");
        }
    }

    /// The last removal names no head, so a new head needs a later push of
    /// it, no earlier one, and a complete window; otherwise the classifier
    /// reports no new head and a re-arm or requeue is refused.
    #[test]
    fn a_later_push_is_a_new_head_only_in_a_complete_window() {
        let head = "1111111111111111111111111111111111111111";
        let other = "2222222222222222222222222222222222222222";
        let push = |at: &str, oid: &str| {
            serde_json::json!({"__typename":"HeadRefForcePushedEvent","createdAt":at,
                               "afterCommit":{"oid":oid}})
        };
        let response = |page_info: Value, earlier_push: bool| {
            let mut nodes = Vec::new();
            if earlier_push {
                nodes.push(push("2026-10-04T00:30:00Z", head));
            }
            nodes.push(
                serde_json::json!({"__typename":"RemovedFromMergeQueueEvent",
                "createdAt":"2026-10-04T01:00:00Z","reason":"merge_conflict","beforeCommit":null}),
            );
            nodes.push(push("2026-10-04T02:00:00Z", other));
            nodes.push(push("2026-10-04T03:00:00Z", head));
            serde_json::json!({"data":{"repository":{"pullRequest":{
                "number":1,"state":"OPEN","headRefOid":head,"isInMergeQueue":false,
                "mergeQueueEntry":null,"autoMergeRequest":null,
                "timelineItems":{"pageInfo":page_info,"nodes":nodes}}}}})
        };
        let ejection = |value: &Value| {
            explain_pr_queue_state(value)
                .last_ejection
                .expect("ejection")
        };
        let complete = ejection(&response(
            serde_json::json!({"hasPreviousPage": false}),
            false,
        ));
        assert!(complete.new_head_since);
        assert_eq!(complete.new_head_basis, NewHeadBasis::PushAfterRemoval);
        for page_info in [
            serde_json::json!({"hasPreviousPage": true}),
            serde_json::json!({}),
            Value::Null,
        ] {
            let truncated = ejection(&response(page_info.clone(), false));
            assert!(!truncated.new_head_since, "{page_info}");
            assert_eq!(truncated.new_head_basis, NewHeadBasis::NoEvidence);
        }
        // A force-push back to a head already pushed before the removal is
        // not a new arrival, even in a complete window.
        let back = ejection(&response(
            serde_json::json!({"hasPreviousPage": false}),
            true,
        ));
        assert!(!back.new_head_since);
        assert_eq!(back.new_head_basis, NewHeadBasis::NoEvidence);
    }

    /// A head that arrived by a normal push (`PullRequestCommit`) before an
    /// unattributable removal, then was force-pushed away and back, is the
    /// same head: the removal stays charged and there is no new-head credit.
    #[test]
    fn a_force_push_back_to_a_normally_pushed_head_is_not_new() {
        let head = "1111111111111111111111111111111111111111";
        let other = "2222222222222222222222222222222222222222";
        let response = |earlier_commit: bool| {
            let mut nodes = Vec::new();
            if earlier_commit {
                nodes.push(
                    serde_json::json!({"__typename":"PullRequestCommit","commit":{"oid":head}}),
                );
            }
            nodes.extend([
                serde_json::json!({"__typename":"RemovedFromMergeQueueEvent",
                    "createdAt":"2026-10-04T01:00:00Z","reason":"merge_conflict","beforeCommit":null}),
                serde_json::json!({"__typename":"HeadRefForcePushedEvent",
                    "createdAt":"2026-10-04T02:00:00Z","afterCommit":{"oid":other}}),
                serde_json::json!({"__typename":"HeadRefForcePushedEvent",
                    "createdAt":"2026-10-04T03:00:00Z","afterCommit":{"oid":head}}),
            ]);
            serde_json::json!({"data":{"repository":{"pullRequest":{
                "number":1,"state":"OPEN","headRefOid":head,"isInMergeQueue":false,
                "mergeQueueEntry":null,"autoMergeRequest":null,
                "timelineItems":{"pageInfo":{"hasPreviousPage":false},"nodes":nodes}}}}})
        };
        // Control: without the earlier commit the later force-push is a new head.
        let control = explain_pr_queue_state(&response(false));
        assert_eq!(control.ejections_of_current_head, 0);
        assert!(control.last_ejection.expect("ejection").new_head_since);

        let report = explain_pr_queue_state(&response(true));
        assert_eq!(report.ejections_of_current_head, 1);
        let ejection = report.last_ejection.expect("ejection");
        assert!(!ejection.new_head_since);
        assert_eq!(ejection.new_head_basis, NewHeadBasis::NoEvidence);
    }

    const ACT_HEAD: &str = "1111111111111111111111111111111111111111";
    const ACT_FIRST: &str = "3333333333333333333333333333333333333333";
    const ACT_SECOND: &str = "4444444444444444444444444444444444444444";
    const ACT_OTHER: &str = "2222222222222222222222222222222222222222";

    fn activity_row(at: &str, kind: &str, after: &str) -> Value {
        serde_json::json!({"activity_type": kind, "after": after,
                           "before": "9999999999999999999999999999999999999999",
                           "ref": "refs/heads/feature", "timestamp": at})
    }

    /// Two `merge_conflict` removals (no `beforeCommit`), then the mandated
    /// repair: merge main and push normally, which leaves only a
    /// `PullRequestCommit` of the new head in the timeline.
    fn two_conflicts_then_normal_push() -> Value {
        serde_json::json!({"data":{"repository":{"pullRequest":{
            "number":7,"state":"OPEN","headRefOid":ACT_HEAD,"headRefName":"feature",
            "isCrossRepository":false,"isInMergeQueue":false,
            "mergeQueueEntry":null,"autoMergeRequest":null,
            "timelineItems":{"pageInfo":{"hasPreviousPage":false},"nodes":[
                {"__typename":"PullRequestCommit","commit":{"oid":ACT_FIRST}},
                {"__typename":"RemovedFromMergeQueueEvent","createdAt":"2026-10-04T01:00:00Z",
                 "reason":"merge_conflict","beforeCommit":null},
                {"__typename":"PullRequestCommit","commit":{"oid":ACT_SECOND}},
                {"__typename":"RemovedFromMergeQueueEvent","createdAt":"2026-10-04T02:00:00Z",
                 "reason":"merge_conflict","beforeCommit":null},
                {"__typename":"PullRequestCommit","commit":{"oid":ACT_HEAD}}]}}}}})
    }

    fn matching_rows() -> Vec<Value> {
        vec![
            activity_row("2026-10-04T03:00:00Z", "push", ACT_HEAD),
            activity_row("2026-10-04T01:30:00Z", "push", ACT_SECOND),
            activity_row("2026-10-04T00:30:00Z", "push", ACT_FIRST),
            activity_row(
                "2026-10-04T00:10:00Z",
                "branch_creation",
                "5555555555555555555555555555555555555555",
            ),
        ]
    }

    fn with_rows(rows: Vec<Value>) -> Value {
        let mut response = two_conflicts_then_normal_push();
        response[PUSH_ACTIVITY_KEY] = serde_json::json!({"headRef":"feature","crossRepository":false,"rows":Value::Array(rows)});
        response
    }

    fn charged(response: &Value) -> (u32, bool, NewHeadBasis) {
        let report = explain_pr_queue_state(response);
        let ejection = report.last_ejection.expect("ejection");
        (
            report.ejections_of_current_head,
            ejection.new_head_since,
            ejection.new_head_basis,
        )
    }

    #[test]
    fn a_normal_push_after_conflict_removals_clears_them_on_matching_activity() {
        assert_eq!(
            charged(&with_rows(matching_rows())),
            (0, true, NewHeadBasis::ActivityPushAfterRemoval)
        );
        // A force_push row is a push too.
        let mut rows = matching_rows();
        rows[0]["activity_type"] = Value::from("force_push");
        assert_eq!(charged(&with_rows(rows)).0, 0);
    }

    #[test]
    fn without_usable_activity_conflict_removals_stay_charged() {
        let none = (2, false, NewHeadBasis::NoEvidence);
        assert_eq!(
            charged(&two_conflicts_then_normal_push()),
            none,
            "no activity"
        );
        let mut error = two_conflicts_then_normal_push();
        error[PUSH_ACTIVITY_KEY] = serde_json::json!({"error": "HTTP 502"});
        assert_eq!(charged(&error), none, "fetch error");
        assert_eq!(charged(&with_rows(Vec::new())), none, "empty page");

        let mut mismatch = matching_rows();
        mismatch[0]["after"] = Value::from(ACT_OTHER);
        assert_eq!(charged(&with_rows(mismatch)), none, "after mismatch");

        // The head's push is timestamped before the first removal, so it was
        // already on the branch: not a new arrival for either removal.
        let mut early = matching_rows();
        early.remove(0);
        early.push(activity_row("2026-10-04T00:05:00Z", "push", ACT_HEAD));
        assert_eq!(charged(&with_rows(early)), none, "push before the removal");

        // A push at the second removal's own second is not strictly later
        // than it (and is a sighting at it), so only the first one clears.
        let mut same_second = matching_rows();
        same_second[0]["timestamp"] = Value::from("2026-10-04T02:00:00Z");
        assert_eq!(
            charged(&with_rows(same_second)),
            (1, false, NewHeadBasis::NoEvidence),
            "same second"
        );
    }

    #[test]
    fn a_fork_head_or_another_ref_gives_no_activity_credit() {
        let none = (2, false, NewHeadBasis::NoEvidence);
        let mut fork = with_rows(matching_rows());
        fork["data"]["repository"]["pullRequest"]["isCrossRepository"] = Value::Bool(true);
        assert_eq!(charged(&fork), none, "fork pull request");
        let mut unproven = with_rows(matching_rows());
        unproven[PUSH_ACTIVITY_KEY]["crossRepository"] = Value::Null;
        assert_eq!(charged(&unproven), none, "head repository unproven");
        let mut renamed = with_rows(matching_rows());
        renamed["data"]["repository"]["pullRequest"]["headRefName"] = Value::from("other");
        assert_eq!(charged(&renamed), none, "activity for another head ref");
        let mut rows = matching_rows();
        rows[0]["ref"] = Value::from("refs/heads/other");
        assert_eq!(charged(&with_rows(rows)), none, "a row on another ref");
    }

    #[test]
    fn a_malformed_or_short_activity_page_gives_no_credit() {
        let none = (2, false, NewHeadBasis::NoEvidence);
        let mut missing = matching_rows();
        missing[2].as_object_mut().expect("row").remove("timestamp");
        assert_eq!(
            charged(&with_rows(missing)),
            none,
            "row without a timestamp"
        );
        let mut unordered = matching_rows();
        unordered.swap(0, 1);
        assert_eq!(charged(&with_rows(unordered)), none, "rows out of order");
        let mut not_rows = with_rows(matching_rows());
        not_rows[PUSH_ACTIVITY_KEY]["rows"] = serde_json::json!({"0": {}});
        assert_eq!(charged(&not_rows), none, "rows not a list");
        let mut too_many = matching_rows();
        too_many.extend(
            (0..PUSH_ACTIVITY_PAGE)
                .map(|_| activity_row("2026-10-04T00:00:00Z", "push", ACT_OTHER)),
        );
        assert_eq!(charged(&with_rows(too_many)), none, "more than one page");

        // A page that does not reach back past the first removal leaves that
        // removal charged; the second, which the page does reach, clears.
        let short = matching_rows()[..2].to_vec();
        let (count, new_head, basis) = charged(&with_rows(short));
        assert_eq!(count, 1);
        assert!(new_head);
        assert_eq!(basis, NewHeadBasis::ActivityPushAfterRemoval);
        let shorter = matching_rows()[..1].to_vec();
        assert_eq!(
            charged(&with_rows(shorter)),
            none,
            "page reaches neither removal"
        );
    }

    /// Away and back: the head was on the branch before the removal (an
    /// earlier activity row or timeline force-push names it), so a later
    /// push of it is not a new arrival.
    #[test]
    fn activity_keeps_the_earlier_visibility_veto() {
        let mut rows = matching_rows();
        rows.insert(
            1,
            activity_row("2026-10-04T02:30:00Z", "force_push", ACT_OTHER),
        );
        rows.insert(2, activity_row("2026-10-04T01:45:00Z", "push", ACT_HEAD));
        let (count, new_head, _) = charged(&with_rows(rows));
        // The first removal predates every sighting of the head and clears;
        // the second followed one and stays charged.
        assert_eq!(count, 1);
        assert!(!new_head);

        let mut forced = with_rows(matching_rows());
        forced["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"]
            .as_array_mut()
            .expect("nodes")
            .insert(
                0,
                serde_json::json!({"__typename":"HeadRefForcePushedEvent",
                    "createdAt":"2026-10-04T00:20:00Z","afterCommit":{"oid":ACT_HEAD}}),
            );
        assert_eq!(charged(&forced), (2, false, NewHeadBasis::NoEvidence));
    }

    #[test]
    fn real_9653_and_8722_without_activity_still_refuse() {
        for name in [
            "pr_real_9653_merge_conflict_backdated_push.json",
            "pr_ejected_new_head.json",
        ] {
            let ejection = explain_pr_queue_state(&fixture(name))
                .last_ejection
                .expect("ejection");
            assert!(!ejection.new_head_since, "{name}");
            assert_eq!(ejection.new_head_basis, NewHeadBasis::NoEvidence, "{name}");
        }
    }

    fn wanting_activity() -> Value {
        two_conflicts_then_normal_push()
    }

    #[test]
    fn activity_is_read_only_when_an_unsettled_unattributable_removal_exists() {
        assert!(push_activity_wanted(&wanting_activity()));
        // Settled by a timeline force-push in a complete window: no read.
        let mut settled = wanting_activity();
        let nodes = settled["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"]
            .as_array_mut()
            .expect("nodes");
        nodes.pop();
        nodes.push(serde_json::json!({"__typename":"HeadRefForcePushedEvent",
            "createdAt":"2026-10-04T03:00:00Z","afterCommit":{"oid":ACT_HEAD}}));
        assert!(!push_activity_wanted(&settled));
        let mut never = wanting_activity();
        never["data"]["repository"]["pullRequest"]["timelineItems"]["nodes"] =
            serde_json::json!([]);
        assert!(!push_activity_wanted(&never));
        let fetched = std::cell::Cell::new(0);
        let mut response = never.clone();
        attach_push_activity(&mut response, "owner/repo", |_| {
            fetched.set(fetched.get() + 1);
            Ok("[]".to_owned())
        });
        assert_eq!(fetched.get(), 0);
        assert!(response.get(PUSH_ACTIVITY_KEY).is_none());
    }

    #[test]
    fn attach_reads_one_page_and_fails_closed() {
        let rows = Value::Array(matching_rows()).to_string();
        let mut response = wanting_activity();
        // A distinct PR number keeps this test's cache entries its own.
        response["data"]["repository"]["pullRequest"]["number"] = Value::from(970_001);
        let paths = std::cell::RefCell::new(Vec::new());
        attach_push_activity(&mut response, "owner/repo", |path| {
            paths.borrow_mut().push(path.to_owned());
            Ok(rows.clone())
        });
        assert_eq!(
            *paths.borrow(),
            ["repos/owner/repo/activity?ref=refs/heads/feature&per_page=100"]
        );
        assert_eq!(charged(&response).0, 0);
        // Same PR and head: the cached page, no second read.
        let mut again = wanting_activity();
        again["data"]["repository"]["pullRequest"]["number"] = Value::from(970_001);
        attach_push_activity(&mut again, "owner/repo", |_| panic!("read twice"));
        assert_eq!(charged(&again).0, 0);

        let mut failed = wanting_activity();
        failed["data"]["repository"]["pullRequest"]["number"] = Value::from(970_002);
        attach_push_activity(&mut failed, "owner/repo", |_| Err("HTTP 404".to_owned()));
        assert!(failed[PUSH_ACTIVITY_KEY]["error"].is_string());
        assert_eq!(charged(&failed).0, 2);

        let mut odd = wanting_activity();
        odd["data"]["repository"]["pullRequest"]["number"] = Value::from(970_003);
        attach_push_activity(&mut odd, "owner/repo", |_| {
            Ok("{\"message\":\"x\"}".to_owned())
        });
        assert!(odd[PUSH_ACTIVITY_KEY]["error"].is_string());
        assert_eq!(charged(&odd).0, 2);

        // A fork head, or one whose repository the response does not prove,
        // is never read.
        for cross in [Value::Bool(true), Value::Null] {
            let mut fork = wanting_activity();
            fork["data"]["repository"]["pullRequest"]["number"] = Value::from(970_004);
            fork["data"]["repository"]["pullRequest"]["isCrossRepository"] = cross.clone();
            attach_push_activity(&mut fork, "owner/repo", |_| panic!("fork read"));
            assert!(fork[PUSH_ACTIVITY_KEY]["error"].is_string(), "{cross}");
            assert_eq!(charged(&fork).0, 2);
        }
        // A ref name that would need escaping is never put in a query string.
        assert_eq!(push_activity_path("owner/repo", "a&b"), None);
        assert_eq!(push_activity_path("owner/repo", "a b"), None);
    }

    /// The audit's scenario: H was pushed long ago and replaced by X; X is
    /// conflict-removed; many more pushes follow; then a force-push back to
    /// H. A full page shows an older row (X's) but not H's first push, so it
    /// cannot prove H is new.
    #[test]
    fn a_full_activity_page_cannot_prove_a_head_is_new() {
        let x = "6666666666666666666666666666666666666666";
        let page = |later_pushes: usize, oldest_creation: bool| {
            let mut response = serde_json::json!({"data":{"repository":{"pullRequest":{
                "number":8,"state":"OPEN","headRefOid":ACT_HEAD,"headRefName":"feature",
                "isCrossRepository":false,"isInMergeQueue":false,
                "mergeQueueEntry":null,"autoMergeRequest":null,
                "timelineItems":{"pageInfo":{"hasPreviousPage":true},"nodes":[
                    {"__typename":"PullRequestCommit","commit":{"oid":x}},
                    {"__typename":"RemovedFromMergeQueueEvent","createdAt":"2026-10-04T01:00:00Z",
                     "reason":"merge_conflict","beforeCommit":null},
                    {"__typename":"HeadRefForcePushedEvent","createdAt":"2026-10-05T00:00:00Z",
                     "afterCommit":{"oid":ACT_HEAD}}]}}}}});
            let mut rows = vec![activity_row("2026-10-05T00:00:00Z", "force_push", ACT_HEAD)];
            rows.extend((0..later_pushes).map(|n| {
                activity_row(
                    &format!("2026-10-04T{:02}:{:02}:00Z", 2 + n / 60, n % 60),
                    "push",
                    &format!("{n:040x}"),
                )
            }));
            rows[1..].reverse();
            rows.push(activity_row(
                "2026-10-04T00:30:00Z",
                if oldest_creation {
                    "branch_creation"
                } else {
                    "push"
                },
                x,
            ));
            response[PUSH_ACTIVITY_KEY] = serde_json::json!(
                {"headRef":"feature","crossRepository":false,"rows":Value::Array(rows)});
            response
        };
        // 1 + 98 + 1 rows: a full page whose oldest row is a push.
        let full = page(PUSH_ACTIVITY_PAGE - 2, false);
        assert_eq!(
            full[PUSH_ACTIVITY_KEY]["rows"].as_array().map(Vec::len),
            Some(PUSH_ACTIVITY_PAGE)
        );
        assert_eq!(charged(&full), (1, false, NewHeadBasis::NoEvidence));
        // A full page that reaches the branch's creation is the whole history.
        assert_eq!(
            charged(&page(PUSH_ACTIVITY_PAGE - 2, true)),
            (0, true, NewHeadBasis::ActivityPushAfterRemoval)
        );
        // One row short of full: the page is the whole history.
        assert_eq!(
            charged(&page(PUSH_ACTIVITY_PAGE - 3, false)),
            (0, true, NewHeadBasis::ActivityPushAfterRemoval)
        );
    }

    /// The first push after a removal moving the branch off the head means
    /// the head was already the tip: no credit for that removal.
    #[test]
    fn a_first_push_off_the_head_after_the_removal_gives_no_credit() {
        let mut second = matching_rows();
        second[0]["before"] = Value::from(ACT_HEAD);
        assert_eq!(
            charged(&with_rows(second)),
            (1, false, NewHeadBasis::NoEvidence)
        );
        let mut first = matching_rows();
        first[1]["before"] = Value::from(ACT_HEAD);
        assert_eq!(
            charged(&with_rows(first)),
            (1, true, NewHeadBasis::ActivityPushAfterRemoval)
        );
        // `before` is required: a row without it voids the page.
        let mut missing = matching_rows();
        missing[0].as_object_mut().expect("row").remove("before");
        assert_eq!(
            charged(&with_rows(missing)),
            (2, false, NewHeadBasis::NoEvidence)
        );
    }

    #[test]
    fn a_closed_or_merged_pull_request_never_reads_activity() {
        for state in ["MERGED", "CLOSED", ""] {
            let mut response = two_conflicts_then_normal_push();
            response["data"]["repository"]["pullRequest"]["state"] = Value::from(state);
            assert!(!push_activity_wanted(&response), "{state}");
        }
        let mut missing = two_conflicts_then_normal_push();
        missing["data"]["repository"]["pullRequest"]
            .as_object_mut()
            .expect("pr")
            .remove("state");
        assert!(!push_activity_wanted(&missing));
    }
}
