//! The one thing to do next about a pull request, from its `blocked_on`
//! token.
//!
//! `blocked_on` names why a pull request is not merging; this names who moves
//! it and what that party does, in a form an agent can follow without reading
//! GitHub itself. It is derived from the same row the admission pass judged,
//! so it cannot say something admission would refuse.
//!
//! `actor` is who acts. `author` means the caller (the agent that owns the
//! branch) acts now; `owner` means the repository owner decides and the
//! caller stops; every other actor means the caller has nothing to do and
//! waits. `stop` is true when the caller may end its session: the owner must
//! act, or the pull request is merged or closed.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::blocked_on::Stall;
use super::{PrReport, RepoObservation, observation::gh_json};
use crate::cloud::GitHubActions;
use crate::work_claim::{ClaimAct, claim_acts, claim_expiry};

/// The opt-out hold label, released through `shipyard advance --release-hold`.
const NO_AUTO_MERGE_LABEL: &str = crate::pr_watch::flags::HOLD_LABELS[0];
use crate::merge_steward::{
    OWNER_DECISION_LABEL, PARKED_LABEL_PREFIX, SUPERSEDED_LABEL, StewardPolicy, StewardPullRequest,
    selected_required_check,
};

/// Who moves the pull request next.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Actor {
    /// The branch's author (the calling agent) acts now.
    Author,
    /// A reviewer posts a verdict.
    Reviewer,
    /// CI is running.
    Ci,
    /// The merge steward or the merge queue acts on its own.
    Steward,
    /// The repository owner decides; the caller stops.
    Owner,
    /// The fleet operator; the caller waits for the next pass.
    Operator,
    /// The standing repair lane fixes the head; the caller waits.
    Repair,
    /// Nobody: the pull request is terminal.
    Nobody,
    /// The release automation lands it; the caller does nothing.
    Automation,
}

impl Actor {
    /// The actor as JSON spells it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Author => "author",
            Self::Reviewer => "reviewer",
            Self::Ci => "ci",
            Self::Steward => "steward",
            Self::Owner => "owner",
            Self::Operator => "operator",
            Self::Repair => "repair",
            Self::Nobody => "nobody",
            Self::Automation => "automation",
        }
    }
}

/// What to do next, and who does it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct NextAction {
    /// Who acts.
    pub actor: Actor,
    /// The action, imperative, with the command to run when one exists.
    pub action: String,
    /// The caller may stop: the owner must act, or the PR is terminal.
    pub stop: bool,
}

impl NextAction {
    /// Whether the caller has something to do (act, or stop).
    #[must_use]
    pub const fn actionable(&self) -> bool {
        matches!(self.actor, Actor::Author | Actor::Repair | Actor::Owner) || self.stop
    }

    fn new(actor: Actor, action: String) -> Self {
        Self {
            actor,
            action,
            stop: false,
        }
    }

    fn stop(actor: Actor, action: String) -> Self {
        Self {
            actor,
            action,
            stop: true,
        }
    }

    /// The author has handed the pull request to automatic review and
    /// admission. This stable action lets goal runners continue without
    /// polling reviewer or queue state.
    pub(crate) fn none_for_author() -> Self {
        Self::new(Actor::Steward, "none_for_author".to_owned())
    }

    /// A merged pull request.
    #[must_use]
    pub fn merged(head_branch: &str, base: &str, merged_at: Option<&str>) -> Self {
        let at = merged_at.map_or_else(String::new, |at| format!(" at {at}"));
        Self::stop(
            Actor::Nobody,
            format!(
                "Merged{at}. Nothing to do here. A pull request stacked on `{head_branch}` must \
                 be retargeted to `{base}` (then merge `{base}` into it) before the steward \
                 admits it."
            ),
        )
    }

    /// A closed, unmerged pull request.
    #[must_use]
    pub fn closed() -> Self {
        Self::stop(
            Actor::Nobody,
            "Closed without merging. Reopen it deliberately, or stop.".to_owned(),
        )
    }

    /// A pull request whose base is not the branch the steward admits to.
    #[must_use]
    pub fn stacked(base: &str, default_branch: &str, open_parent: Option<u64>) -> Self {
        match open_parent {
            Some(parent) => Self::new(
                Actor::Steward,
                format!(
                    "Based on `{base}`, not `{default_branch}`: the steward admits only pull \
                     requests on `{default_branch}`. Nothing to do until #{parent} merges \
                     (`shipyard wait pr {parent} --state merged`); GitHub retargets this one \
                     when `{base}` is deleted, otherwise retarget it to `{default_branch}` then."
                ),
            ),
            None => Self::new(
                Actor::Author,
                format!(
                    "Based on `{base}`, not `{default_branch}`, and no open pull request targets \
                     `{base}`: retarget this pull request to `{default_branch}` now and merge \
                     `{default_branch}` into it (no rebase)."
                ),
            ),
        }
    }

    /// A pull request on a release base (see [`crate::release_base`]): not a
    /// stack, never retargeted to the default branch, and always the owner's
    /// stop. The steward admits only the default branch and the standing
    /// reviewer does not review release bases: verdicts are bound to a head,
    /// not a base, so an approval on a release base would survive a retarget.
    /// Re-enable the review wait only once a non-main reviewer path exists
    /// (fleet-handbook #140, parked).
    #[must_use]
    pub fn release_base(base: &str, default_branch: &str) -> Self {
        Self::stop(
            Actor::Owner,
            format!(
                "stop: no standing review path for base `{base}`; the coordinator or owner runs \
                 the release-branch landing. Don't retarget to `{default_branch}`, and don't \
                 merge `{default_branch}` into it. Report the pull request and its head, then \
                 work on something else."
            ),
        )
    }

    /// A pull request whose diff against its base is empty.
    #[must_use]
    pub fn empty_diff(base: &str) -> Self {
        Self::new(
            Actor::Author,
            format!(
                "The PR's diff against `{base}` is empty (0 changed files): a repair merge \
                 probably dropped its changes. Restore them from an earlier head and push once, \
                 or close the PR as superseded."
            ),
        )
    }

    /// A head whose every failing required check failed only derived-file
    /// drift tests, with CI's expected files uploaded at that head (see
    /// [`super::derived_drift`]).
    #[must_use]
    pub fn derived_drift(repo: &str, number: u64, head: &str, run_id: u64) -> Self {
        let short = head.get(..12).unwrap_or(head);
        Self::new(
            Actor::Author,
            format!(
                "Derived-file drift only: run `shipyard apply-derived --pr {number} --push` in a \
                 clean checkout of the PR branch at {short} (add `--repo {repo}` outside it). It \
                 commits CI's expected files from run {run_id}; nothing else is red. Push nothing \
                 else with it."
            ),
        )
    }

    /// A row the pass could not match to an observed pull request.
    #[must_use]
    pub fn unclassified() -> Self {
        Self::new(
            Actor::Operator,
            "The pass could not classify this pull request. Nothing to do; next pass.".to_owned(),
        )
    }

    /// A row the pass deferred before evaluating it (see `pass_budget`).
    #[must_use]
    pub fn deferred_pass_budget() -> Self {
        Self::new(
            Actor::Steward,
            "The pass stopped before evaluating this pull request; the next pass takes it \
             first. Nothing to do."
                .to_owned(),
        )
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RepairCommentRead {
    ReadFailed,
    Truncated,
    Invalid,
    HeadChanged,
}

/// Whether a pending repair can supply the next action for this blocker.
pub(super) fn pending_repair_blocker(stall: &Stall) -> bool {
    let token = stall.blocked_on.as_str();
    token.starts_with("required_failed:")
        || token.eq_ignore_ascii_case("merge_state:DIRTY")
        || token == "handoff_missing"
        || token == "held"
        || token.starts_with("held:")
}

pub(super) fn pending_repair_action(
    pending: &crate::work_claim::PendingHead,
    pr: u64,
    now: DateTime<Utc>,
) -> NextAction {
    if pending.live {
        NextAction::new(Actor::Operator, pending.waiting(now))
    } else {
        NextAction::new(Actor::Repair, pending.recovery(pr))
    }
}

/// Read repair ownership at the current head for the single-PR snapshot.
pub(super) fn repair_advice(
    actions: &GitHubActions,
    observation: &RepoObservation,
    report: &PrReport,
) -> Result<Option<NextAction>, RepairCommentRead> {
    if !pending_repair_blocker(&report.blocked) {
        return Ok(None);
    }
    let Some(pr) = observation.prs.first().map(|observed| &observed.fact) else {
        return Ok(None);
    };
    let comments = read_repair_comments(actions, &observation.repo, pr.number, &pr.head_sha)?;
    let timestamps: Vec<_> = comments
        .iter()
        .map(|comment| {
            comment
                .created_at
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
        })
        .collect();
    let trusted: Vec<_> = comments
        .iter()
        .zip(&timestamps)
        .filter(|(comment, _)| comment.trusted_claim_author())
        .map(|(comment, at)| crate::work_claim::ClaimComment {
            id: comment.full_database_id.parse().unwrap_or_default(),
            at,
            body: &comment.body,
            edited: !comment.unedited(),
            fleet_bot: false,
        })
        .collect();
    let now = Utc::now();
    let claims = crate::work_claim::held_claims(&trusted);
    if let Some(pending) = crate::work_claim::pending_head(&claims, &pr.head_sha, now) {
        return Ok(Some(pending_repair_action(&pending, pr.number, now)));
    }
    if !report.blocked.blocked_on.starts_with("required_failed:") {
        return Ok(None);
    }
    let failed: std::collections::BTreeSet<_> = observation
        .required_checks
        .iter()
        .filter_map(|required| {
            let check = selected_required_check(&pr.checks, required)?;
            (check.status.eq_ignore_ascii_case("completed")
                && check
                    .conclusion
                    .as_deref()
                    .is_some_and(|conclusion| conclusion.eq_ignore_ascii_case("failure")))
            .then_some(required.context.as_str())
        })
        .collect();
    if failed.is_empty() {
        return Ok(None);
    }
    Ok(latest_repair_owner(&comments, &pr.head_sha).map(|owner| {
        let checks = failed.into_iter().collect::<Vec<_>>().join(", ");
        NextAction::new(
            Actor::Author,
            format!(
                "{owner}, fix the red checks on your repaired head. Failed required checks: {checks}."
            ),
        )
    }))
}

const REPAIR_COMMENTS_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){headRefOid comments(last:100){pageInfo{hasPreviousPage} nodes{fullDatabaseId body createdAt updatedAt lastEditedAt authorAssociation author{__typename login}}}}}}";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepairComment {
    full_database_id: String,
    body: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    last_edited_at: Option<DateTime<Utc>>,
    author_association: String,
    author: Option<CommentAuthor>,
}

#[derive(Deserialize)]
struct CommentAuthor {
    #[serde(rename = "__typename")]
    kind: String,
    login: String,
}

impl RepairComment {
    fn unedited(&self) -> bool {
        self.last_edited_at.is_none() && self.created_at == self.updated_at
    }

    fn trusted_claim_author(&self) -> bool {
        crate::head_approval::TRUSTED_ASSOCIATIONS.contains(&self.author_association.as_str())
            || self
                .author
                .as_ref()
                .is_some_and(|author| author.kind == "Bot")
    }
}

fn read_repair_comments(
    actions: &GitHubActions,
    repo: &str,
    number: u64,
    head: &str,
) -> Result<Vec<RepairComment>, RepairCommentRead> {
    let (owner, name) = repo.split_once('/').ok_or(RepairCommentRead::Invalid)?;
    let response = gh_json(
        actions,
        &[
            "api".to_owned(),
            "graphql".to_owned(),
            "-f".to_owned(),
            format!("query={REPAIR_COMMENTS_QUERY}"),
            "-f".to_owned(),
            format!("owner={owner}"),
            "-f".to_owned(),
            format!("name={name}"),
            "-F".to_owned(),
            format!("number={number}"),
        ],
        "repair comments",
    )
    .map_err(|_| RepairCommentRead::ReadFailed)?;
    if response.get("errors").is_some() {
        return Err(RepairCommentRead::ReadFailed);
    }
    let pr = response
        .pointer("/data/repository/pullRequest")
        .ok_or(RepairCommentRead::Invalid)?;
    let observed_head = pr
        .get("headRefOid")
        .and_then(Value::as_str)
        .ok_or(RepairCommentRead::Invalid)?;
    if observed_head != head {
        return Err(RepairCommentRead::HeadChanged);
    }
    match pr
        .pointer("/comments/pageInfo/hasPreviousPage")
        .and_then(Value::as_bool)
    {
        Some(false) => {}
        Some(true) => return Err(RepairCommentRead::Truncated),
        None => return Err(RepairCommentRead::Invalid),
    }
    let comments = pr
        .pointer("/comments/nodes")
        .and_then(Value::as_array)
        .filter(|comments| comments.len() <= 100)
        .ok_or(RepairCommentRead::Invalid)?;
    let mut ordered = std::collections::BTreeMap::new();
    for record in comments {
        let comment: RepairComment =
            serde_json::from_value(record.clone()).map_err(|_| RepairCommentRead::Invalid)?;
        let id = comment
            .full_database_id
            .parse::<u64>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or(RepairCommentRead::Invalid)?;
        if ordered.insert(id, comment).is_some() {
            return Err(RepairCommentRead::Invalid);
        }
    }
    Ok(ordered.into_values().collect())
}

fn latest_repair_owner(comments: &[RepairComment], head: &str) -> Option<String> {
    let (repair_index, repair) = comments.iter().enumerate().rev().find(|(_, comment)| {
        comment.unedited()
            && comment
                .body
                .lines()
                .next()
                .is_some_and(|line| line.starts_with("repaired:"))
    })?;
    let line = repair.body.lines().next()?.strip_prefix("repaired: ")?;
    let (description, sha) = line.rsplit_once(" at ")?;
    if description.trim().is_empty() || !crate::object_id::is_full_object_id(sha) || sha != head {
        return None;
    }
    if let Some(owner) = repair_claim_owner(comments, repair_index)
        .or_else(|| repair_trailer_owner(&repair.body).map(str::to_owned))
    {
        return Some(format!("@{owner}"));
    }
    let author = repair.author.as_ref()?;
    let login = author.login.strip_suffix("[bot]").unwrap_or(&author.login);
    if login.is_empty()
        || !login
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    let suffix = if author.kind == "Bot" { "[bot]" } else { "" };
    Some(format!("@{login}{suffix} (no claim owner)"))
}

fn repair_claim_owner(comments: &[RepairComment], repair_index: usize) -> Option<String> {
    let mut released = std::collections::BTreeSet::new();
    for (index, comment) in comments.iter().enumerate().rev() {
        if !comment.unedited() || !comment.trusted_claim_author() {
            continue;
        }
        for act in claim_acts(&comment.body).into_iter().rev() {
            match act {
                ClaimAct::Release { owner: Some(owner) } => {
                    released.insert(owner);
                }
                ClaimAct::Release { owner: None } => return None,
                ClaimAct::Claim { owner, until, .. }
                    if index < repair_index
                        && valid_repair_owner(&owner)
                        && claim_expiry(&until).is_some()
                        && !released.contains(&owner) =>
                {
                    return Some(owner);
                }
                _ => {}
            }
        }
    }
    None
}

fn repair_trailer_owner(body: &str) -> Option<&str> {
    let trailer = body.trim_end().lines().next_back()?;
    let (session, agent) = trailer
        .strip_prefix("<!-- session: ")?
        .strip_suffix(" -->")?
        .split_once(" agent: ")?;
    (!session.is_empty() && !session.chars().any(char::is_whitespace) && valid_repair_owner(agent))
        .then_some(agent)
}

fn valid_repair_owner(owner: &str) -> bool {
    (1..=64).contains(&owner.len())
        && owner
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._/-".contains(&byte))
}

/// What the row's next action is derived from.
pub(super) struct RowContext<'a> {
    /// `OWNER/REPO`.
    pub repo: &'a str,
    /// The base branch the steward admits to.
    pub base: &'a str,
    /// The pull request as observed.
    pub pr: &'a StewardPullRequest,
    /// The repository's admission policy.
    pub policy: &'a StewardPolicy,
    /// The row's error, when the pass recorded one.
    pub error: Option<&'a str>,
}

/// The strings every token's text is built from.
struct Facts<'a> {
    token: &'a str,
    /// The token's `:`-suffixed argument (contexts, a label, a cause).
    arg: &'a str,
    detail: Option<&'a str>,
    /// `: <detail>` when there is one.
    detail_suffix: String,
    repo: &'a str,
    base: &'a str,
    number: u64,
    head: &'a str,
    /// The required contexts, comma-joined.
    required: String,
    error: Option<&'a str>,
    /// The policy's approval context (`review-verdict`).
    approval_context: &'a str,
    /// The pull request still carries a `stacked:<n>` label while it targets
    /// the steward's base: a retargeted stacked child (its parent landed).
    retargeted_stacked: bool,
}

/// The next action for one classified row.
#[must_use]
pub(super) fn for_row(context: &RowContext<'_>, stall: &Stall) -> NextAction {
    let token = stall.blocked_on.as_str();
    let (kind, arg) = token
        .split_once(':')
        .map_or((token, ""), |(kind, arg)| (kind, arg));
    let detail = stall.blocked_detail.as_deref();
    let facts = Facts {
        token,
        arg,
        detail,
        detail_suffix: named_check_links(kind, arg, context)
            .or_else(|| detail.map(str::to_owned))
            .map_or_else(String::new, |detail| format!(": {detail}")),
        repo: context.repo,
        base: context.base,
        number: context.pr.number,
        head: context.pr.head_sha.as_str(),
        required: context
            .policy
            .required_checks
            .iter()
            .map(|check| check.context.as_str())
            .collect::<Vec<_>>()
            .join(","),
        error: context.error,
        approval_context: context.policy.approval_context.as_str(),
        retargeted_stacked: context.pr.labels.iter().any(|label| {
            label
                .strip_prefix(super::carried_commits::STACKED_LABEL_PREFIX)
                .is_some_and(|parent| parent.parse::<u64>().is_ok())
        }),
    };
    let mut next = callers_move(kind, &facts, stall)
        .or_else(|| code_owners_move(kind, &facts))
        .or_else(|| conflict_move(kind, &facts))
        .or_else(|| named_checks_move(kind, &facts))
        .or_else(|| someone_elses_move(kind, &facts))
        .unwrap_or_else(|| {
            NextAction::new(
                Actor::Operator,
                format!(
                    "Unrecognized token {token}; see docs/automated-draining.md. Nothing to do."
                ),
            )
        });
    if context.policy.merge_queue
        && context.pr.merge_state.eq_ignore_ascii_case("BEHIND")
        && !matches!(next.actor, Actor::Author | Actor::Owner | Actor::Nobody)
    {
        let base = context.base;
        next.action = format!(
            "{} It is BEHIND {base}; do not merge {base}: the merge queue brings it up to date.",
            next.action
        );
    }
    if kind == "held"
        && stall.since_source == Some("hold_posted")
        && let Some(start) = stall.since.as_deref().and_then(parse_timestamp)
    {
        add_repair_deadline(&mut next, start, context.pr.created_at.as_deref());
    }
    next
}

/// A head a check the base names in `must_not_be_red` holds.
fn named_checks_move(kind: &str, facts: &Facts<'_>) -> Option<NextAction> {
    let Facts {
        arg, detail_suffix, ..
    } = facts;
    Some(match kind {
        "must_not_be_red" => NextAction::new(
            Actor::Repair,
            format!(
                "Check(s) {arg} are red on this approved head{detail_suffix}. They are not \
                 required, but the base's [auto_merge] must_not_be_red keeps such a head out of \
                 the merge queue: fix what they report and push once, or rerun a check that \
                 failed for a reason outside this head; a pass clears it."
            ),
        ),
        "must_not_be_red_running" => NextAction::new(
            Actor::Ci,
            format!(
                "The steward waits for check(s) {arg}, which the base's [auto_merge] \
                 must_not_be_red names{detail_suffix}. Nothing to do."
            ),
        ),
        _ => return None,
    })
}

/// The checks the base names in `must_not_be_red` that hold this head, each
/// with a link to its job.
fn named_check_links(kind: &str, arg: &str, context: &RowContext<'_>) -> Option<String> {
    let judgement = crate::merge_steward::must_not_be_red::judge(
        context.pr,
        &context.policy.ejection_guards.must_not_be_red,
    );
    let checks = match kind {
        // A failure rerun in the same workflow run is listed as unfinished.
        // Keep only names confirmed by the mutation, so unrelated queued
        // checks do not get presented as failures.
        super::must_not_be_red::RED if judgement.red.is_empty() => judgement
            .unfinished
            .into_iter()
            .filter(|check| {
                arg.split('|').any(|wanted| {
                    check
                        .name
                        .chars()
                        .map(|c| {
                            if c.is_control() || c.is_whitespace() || ",;|=".contains(c) {
                                '_'
                            } else {
                                c
                            }
                        })
                        .eq(wanted.chars())
                })
            })
            .collect(),
        super::must_not_be_red::RED => judgement.red,
        super::must_not_be_red::RUNNING => judgement.unfinished,
        _ => return None,
    };
    (!checks.is_empty()).then(|| {
        checks
            .iter()
            .map(|check| check.link(context.repo))
            .collect::<Vec<_>>()
            .join(", ")
    })
}

fn parse_timestamp(stamp: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(stamp)
        .ok()
        .map(|at| at.to_utc())
}

fn add_repair_deadline(next: &mut NextAction, start: DateTime<Utc>, opened: Option<&str>) {
    let start = opened
        .and_then(parse_timestamp)
        .map_or(start, |opened| start.max(opened));
    if let Some(deadline) = start.checked_add_signed(Duration::hours(1)) {
        next.action = format!(
            "{} {}",
            repair_deadline_notice(deadline, Utc::now()),
            next.action
        );
    }
}

pub(crate) const REPAIR_DEADLINE_EXCEEDED: &str = "repair-deadline-exceeded";

fn repair_deadline_notice(deadline: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let at = deadline.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    if now > deadline {
        format!("{REPAIR_DEADLINE_EXCEEDED} (due {at}).")
    } else {
        format!("Repair due {at}.")
    }
}

/// The tokens the caller moves: it acts (`author`) or stops (`owner`).
fn callers_move(kind: &str, facts: &Facts<'_>, stall: &Stall) -> Option<NextAction> {
    let Facts {
        arg,
        detail,
        detail_suffix,
        repo,
        base,
        number,
        head,
        ..
    } = facts;
    Some(match kind {
        "draft" => NextAction::new(
            Actor::Author,
            "Draft: mark it ready for review when it is.".to_owned(),
        ),
        "owner_decision" => in_flight(owner_decision(), *detail),
        "excluded_label" => in_flight(excluded_label(arg, repo, *number), *detail),
        "provenance_blocked" => NextAction::stop(
            Actor::Owner,
            format!("Labelled {arg}: provenance unresolved; the owner clears it. Stop and report."),
        ),
        "unmanaged" if *arg == "automation" => NextAction::new(
            Actor::Automation,
            "Nothing to do: the release automation lands it.".to_owned(),
        ),
        "unmanaged" => NextAction::new(
            Actor::Author,
            format!(
                "The steward does not own this pull request: hand off its head with `shipyard \
                 runner steward-handoff --repo {repo} --pr {number} --head {head} --apply`, or \
                 open it with `shipyard pr`."
            ),
        ),
        "handoff_missing" => NextAction::new(
            Actor::Author,
            format!(
                "Labelled managed, but this head has no handoff receipt: `shipyard runner \
                 steward-handoff --repo {repo} --pr {number} --head {head} --apply`."
            ),
        ),
        "merge_state" => merge_state(arg, base, *number),
        "required_never_ran" if facts.retargeted_stacked => NextAction::new(
            Actor::Repair,
            format!(
                "Stacked child whose parent landed: GitHub retargeted it to {base} without \
                 firing CI, so required check(s) {arg} never ran on this head. The repair lane \
                 merges origin/{base} once and pushes, so the required checks run on the \
                 retargeted head; the old approval is void on a base change, so it needs a \
                 fresh review too. The steward does not push."
            ),
        ),
        "required_never_ran" => NextAction::new(
            Actor::Author,
            format!(
                "CI never started at this head (likely a base retarget): required check(s) {arg} \
                 have no run: merge {base} once (no rebase) and push once so CI starts. Do not \
                 dispatch a workflow instead: several required workflows cannot be dispatched, \
                 and a dispatched run is not in the pull request's check rollup."
            ),
        ),
        "required_failed" => NextAction::new(
            Actor::Author,
            format!(
                "Required check(s) {arg} failed on this head: `shipyard diagnose --pr {number} \
                 --repo {repo}` names the failing test; fix, push once. Checks that are not \
                 required do not gate."
            ),
        ),
        "unstable_failed" | "unstable_red_exhausted" => unstable_red(kind, arg, repo, *number),
        "held" => held(stall, repo, base, *number),
        "ejection_cap" => NextAction::new(
            Actor::Author,
            format!(
                "The merge queue removed this head too often since its last approval: read \
                 `shipyard landing --pr {number} --repo {repo}`, fix the cause, push once."
            ),
        ),
        "ejected_same_head" => ejected_same_head(facts),
        "carries_unapproved_commits" => NextAction::new(
            Actor::Author,
            format!(
                "This head carries commits of open {arg}, whose head is not \
                 approved{detail_suffix}: wait for {arg}'s approval, or drop its commits from \
                 this branch, or, if {arg} builds on this pull request, retarget {arg} onto \
                 this pull request's head branch, or close it."
            ),
        ),
        "direct_merge_refused" => NextAction::stop(
            Actor::Owner,
            "No automatic admission on this base: a maintainer merges by hand. Stop and report."
                .to_owned(),
        ),
        "empty_diff" => NextAction::empty_diff(base),
        _ => return None,
    })
}

/// The tokens a code owner moves: the caller stops and reports.
fn code_owners_move(kind: &str, facts: &Facts<'_>) -> Option<NextAction> {
    let Facts {
        arg, detail_suffix, ..
    } = facts;
    Some(match kind {
        "waiting_code_owner" => NextAction::stop(
            Actor::Owner,
            format!(
                "Green and approved. The base requires a code-owner review and no code owner \
                 ({}) has approved this exact head. The steward notified them once. After \
                 one approves, the steward can recheck admission. Other guards still apply. \
                 Stop and report. Do not push or label it {OWNER_DECISION_LABEL}.",
                arg.replace('+', ", ")
            ),
        ),
        "ci_billing_blocked" => NextAction::stop(
            Actor::Owner,
            format!(
                "GitHub did not start required job(s) {arg}{detail_suffix}. Nothing the branch \
                 can fix: the repository owner clears the Actions billing or spending limit, \
                 then the failed run is re-run. Stop and report; do not push, do not wait on \
                 the reviewer."
            ),
        ),
        "code_owner_review" => NextAction::stop(
            Actor::Owner,
            format!(
                "GitHub refused to admit this head pending a code-owner review{detail_suffix}. \
                 A code owner approves this exact head; the steward retries on its next pass. \
                 Stop and report; do not push."
            ),
        ),
        "enqueue_refused" => {
            let safe_arg = crate::relay::safe_relay_text(arg);
            let guidance = if safe_arg.contains("Required status check \"")
                && (safe_arg.ends_with("\" is expected") || safe_arg.ends_with("\" is expected."))
            {
                "The newest run of that check at this head did not report the named context. Start a run that reports it, and correct the workflow so future runs report it. An edit to a description can start a run that skips the check."
            } else {
                "Read GitHub's message and correct the cause."
            };
            NextAction::new(
                Actor::Repair,
                format!(
                    "GitHub refused to enqueue this approved head: \"{safe_arg}\". {guidance} The steward tries again by itself on every pass."
                ),
            )
        }
        _ => return None,
    })
}

/// The move for a head that conflicts with a queued pull request or with the
/// live base.
fn conflict_move(kind: &str, facts: &Facts<'_>) -> Option<NextAction> {
    let Facts {
        arg,
        base,
        detail_suffix,
        ..
    } = facts;
    Some(match kind {
        "deferred_queued_conflict" => NextAction::new(
            Actor::Steward,
            format!(
                "This head conflicts with {arg}, which is in the merge queue{}. \
                 Nothing to do while {arg} is queued: do not push or merge {base} for this. When \
                 {arg} leaves the queue the steward tries this head again; if {arg} merged and \
                 the conflict remains, merge {base} once then.",
                facts
                    .detail
                    .map_or_else(String::new, |detail| format!(" ({detail})"))
            ),
        ),
        "deferred_base_conflict" => NextAction::new(
            Actor::Repair,
            format!(
                "This head conflicts with the live {base}{detail_suffix}: merge {base}, resolve \
                 the conflict and push once."
            ),
        ),
        _ => return None,
    })
}

/// The tokens someone else moves: the caller waits.
fn someone_elses_move(kind: &str, facts: &Facts<'_>) -> Option<NextAction> {
    let Facts {
        token,
        arg,
        detail,
        detail_suffix,
        base,
        ..
    } = facts;
    let detail = detail.unwrap_or("");
    Some(match kind {
        "admitted" => NextAction::new(
            Actor::Nobody,
            "Admitted this pass: enqueued or merged. Nothing to do.".to_owned(),
        ),
        "queued" => NextAction::new(
            Actor::Steward,
            format!(
                "In the merge queue{}. Nothing to do: do not push, do not merge {base}.",
                facts
                    .detail
                    .map_or_else(String::new, |detail| format!(" ({detail})"))
            ),
        ),
        "ready" => NextAction::new(
            Actor::Steward,
            format!(
                "Approved and green. The steward may still hold this PR if it carries commits \
                 from an unapproved PR. Nothing to do yet. Do not push, arm or merge {base}."
            ),
        ),
        "required_pending" if awaiting_reviewer(facts) => awaiting_reviewer_action(),
        "capacity_queued" => NextAction::new(
            Actor::Ci,
            format!(
                "Not blocked: required check(s) {detail} are queued for a runner and none has \
                 started. Nothing to do on this pull request and nothing for anyone to fix; do \
                 not push (a push requeues them) and do not stop. Take other work and come back."
            ),
        ),
        "required_pending" => NextAction::new(
            Actor::Ci,
            format!(
                "Required check(s) {detail} are running. Nothing to do; do not push (a push \
                 restarts them). Checks that are not required do not gate."
            ),
        ),
        "stale_merge_ref" => NextAction::new(
            Actor::Steward,
            format!(
                "Approved, but required check(s) {arg} ran on a stale merge ref{detail_suffix}. \
                 The steward closes and reopens it through `shipyard advance --retrigger`, which \
                 rebuilds the ref and reruns the checks. Nothing for the author to do; do not \
                 push."
            ),
        ),
        "deliberate_cancel" => cancelled_on_purpose(detail),
        "transient_rerun" => NextAction::new(
            Actor::Steward,
            format!(
                "The steward is rerunning an interrupted required check (run {detail}). Nothing \
                 to do."
            ),
        ),
        "waiting_base_mergeability" => NextAction::new(
            Actor::Steward,
            format!(
                "The steward could not yet confirm that the head merges into the live \
                 {base}{detail_suffix}: GitHub's mergeability was not current, so the steward \
                 replays the merge itself on the next pass. Nothing to do. Do not push or merge \
                 {base} for this."
            ),
        ),
        "waiting_full_test_tier" | "waiting_enqueue_requirements" => NextAction::new(
            Actor::Ci,
            format!("Admission waits on {token}. Nothing to do."),
        ),
        "held_record_pr" => NextAction::new(
            Actor::Steward,
            format!("Waits for the merge queue to empty or the record hold to expire ({arg})."),
        ),
        "generated_path_batch" => NextAction::new(
            Actor::Steward,
            format!(
                "Waits for queued {arg} to leave the merge queue: both change a generated \
                 path{detail_suffix}. Nothing to do. The steward rechecks admission after that. \
                 Do not push or merge {base} for this."
            ),
        ),
        "revalidating" | "admission_pending" => NextAction::new(
            Actor::Steward,
            format!(
                "The steward's last pass ended in {token}{detail_suffix}. Nothing to do; next \
                 pass."
            ),
        ),
        _ => return reviewers_move(kind, facts).or_else(|| operators_move(kind, facts)),
    })
}

/// A required check whose run was cancelled on purpose (`crate::deliberate_cancel`).
fn cancelled_on_purpose(detail: &str) -> NextAction {
    NextAction::new(
        Actor::Steward,
        format!(
            "Required check(s) were cancelled on purpose ({detail}). Nothing to do on this pass. \
             An operator with fleet App access can run `shipyard cancel-runs OWNER/REPO#N --lift`."
        ),
    )
}

/// The review-wait tokens: the standing reviewer moves.
fn reviewers_move(kind: &str, facts: &Facts<'_>) -> Option<NextAction> {
    let Facts {
        arg,
        detail,
        detail_suffix,
        base,
        required,
        head,
        ..
    } = facts;
    let detail = detail.unwrap_or("see the reviewer's comment");
    Some(match kind {
        "no_verdict" => NextAction::new(
            Actor::Reviewer,
            format!(
                "Needs review at head {short}: awaiting the standing reviewer; nothing for the \
                 author to do. Green on every required check ({required}); no reviewer verdict \
                 names this head{detail_suffix}. Do not push, do not merge {base}; the reviewer \
                 posts APPROVE or HOLD.",
                short = &head[..head.len().min(12)],
            ),
        ),
        "awaiting_review" => NextAction::new(
            Actor::Reviewer,
            format!(
                "Awaiting reviewers; nothing for the author to do. The review status(es) {arg} \
                 only wait on approvals or a verdict for this head{detail_suffix}. Do not push, \
                 do not merge {base}; this is review throughput, not a base fault."
            ),
        ),
        "review_quarantined" => NextAction::new(
            Actor::Author,
            format!(
                "The reviewer quarantined this head and will not review it as it stands: \
                 {detail}. Fix what that names, merge {base} if needed (no rebase), push once \
                 and comment `repaired: <what> at <sha>`. If the diagnosis is wrong, push a new \
                 head and comment `dispute: <reason>`. Waiting does not help."
            ),
        ),
        "approval_void" => NextAction::new(
            Actor::Reviewer,
            format!(
                "Re-review against the new base: the APPROVE of this head is void \
                 ({arg}{detail_suffix}). It was given before the pull request's base changed, \
                 and an approval counts only for the base it was given against. The reviewer \
                 posts a new APPROVE or HOLD naming this head; nothing for the author to do."
            ),
        ),
        "approval_excluded" => NextAction::new(
            Actor::Reviewer,
            format!(
                "An APPROVE names this head but does not count ({arg}{detail_suffix}). Nothing \
                 to do: a listed reviewer must post it."
            ),
        ),
        _ => return None,
    })
}

/// Whether a `required_pending` row waits only on the approval context (the
/// `review-verdict` status is `pending` while the head awaits its reviewer).
fn awaiting_reviewer(facts: &Facts<'_>) -> bool {
    let approval = facts.approval_context.trim();
    !approval.is_empty()
        && facts.detail.is_some_and(|detail| {
            detail
                .split(',')
                .all(|name| name.trim().eq_ignore_ascii_case(approval))
        })
}

fn awaiting_reviewer_action() -> NextAction {
    NextAction::new(
        Actor::Reviewer,
        "Awaiting the standing reviewer; nothing for the author to do. The approval status is \
         pending, not failed: do not push, do not merge the base; the reviewer posts APPROVE or \
         HOLD."
            .to_owned(),
    )
}

/// The tokens the operator, repair lane, or next pass resolves.
fn operators_move(kind: &str, facts: &Facts<'_>) -> Option<NextAction> {
    let Facts {
        token,
        detail_suffix,
        arg,
        base,
        error,
        ..
    } = facts;
    Some(match kind {
        "invalid_head" => NextAction::new(
            Actor::Operator,
            "The head SHA is malformed. Nothing to do until a pass reads a full SHA.".to_owned(),
        ),
        "carried_commits_over_cap" | "carried_commits_unreadable" => NextAction::new(
            Actor::Operator,
            format!(
                "Whether this head carries unapproved commits could not be proven ({token}). \
                 Nothing to do; next pass."
            ),
        ),
        "approval_unread" => NextAction::new(
            Actor::Operator,
            format!(
                "The approval gate could not be read this pass{}. Nothing to do; next pass.",
                error.map_or_else(String::new, |error| format!(" ({error})"))
            ),
        ),
        "steward_error" => NextAction::new(
            Actor::Operator,
            format!(
                "Admission failed{detail_suffix}. Nothing for the author; the operator reads the \
                 steward log."
            ),
        ),
        "required_policy_unknown" => NextAction::new(
            Actor::Operator,
            "The required-check policy could not be read. Nothing to do; next pass.".to_owned(),
        ),
        "merge_invariant_failed" => NextAction::new(
            Actor::Repair,
            format!(
                "Merge {base} into the branch, fix invariant {arg}, and push the repaired head."
            ),
        ),
        "merge_invariant_unreadable" => NextAction::new(
            Actor::Steward,
            "Read the merge invariant error and retry once the input is available.".to_owned(),
        ),
        "unclassified" => NextAction::unclassified(),
        _ => return None,
    })
}

/// A head the queue ejected and the steward will not re-enqueue. A head the
/// queue could not merge at all (`invalid_merge_commit`, `merge_conflict`)
/// needs the base merged once; any other needs a fix.
fn ejected_same_head(facts: &Facts<'_>) -> NextAction {
    let Facts {
        arg,
        detail_suffix,
        repo,
        base,
        number,
        ..
    } = facts;
    let action = if arg.starts_with("invalid_merge_commit") || arg.starts_with("merge_conflict") {
        format!(
            "The merge queue could not merge this exact head ({arg}{detail_suffix}): merge \
             {base} once (no rebase) and push once. The steward does not re-enqueue the same \
             head."
        )
    } else {
        format!(
            "The merge queue ejected this exact head ({arg}{detail_suffix}): `shipyard diagnose \
             --pr {number} --repo {repo}`, fix, push once. Do not re-enqueue the same head."
        )
    };
    NextAction::new(Actor::Author, action)
}

fn owner_decision() -> NextAction {
    NextAction::stop(
        Actor::Owner,
        format!(
            "Labelled {OWNER_DECISION_LABEL}: the owner decides. Stop and report; do not push."
        ),
    )
}

/// `next` with a held row's in-flight detail ([`super::blocked_on`]) added:
/// the label does not stop a landing already queued or armed, so the caller
/// is told what does.
fn in_flight(mut next: NextAction, detail: Option<&str>) -> NextAction {
    if let Some(detail) =
        detail.and_then(|detail| detail.strip_prefix(super::blocked_on::IN_FLIGHT_PREFIX))
    {
        next.action = format!("{} Still in flight: {detail}.", next.action);
    }
    next
}

fn excluded_label(label: &str, repo: &str, number: u64) -> NextAction {
    if label.eq_ignore_ascii_case(SUPERSEDED_LABEL) {
        // A superseded pull request needs no owner: the author confirms the
        // successor and closes it. Naming the owner here made agents wait for
        // a human on work that was already done (fleet-ssh#15, 2026-11-11).
        NextAction::stop(
            Actor::Author,
            format!(
                "Labelled {label}: replaced by another pull request. Confirm the successor named in the body or comments merged or carries this change, close this pull request with a comment naming it, then work on the successor. No owner is needed."
            ),
        )
    } else if label.to_ascii_lowercase().starts_with(PARKED_LABEL_PREFIX) {
        NextAction::stop(
            Actor::Owner,
            format!(
                "Labelled {label}: parked. Stop. After the owner unparks it, the steward can \
                 recheck admission. Other guards still apply."
            ),
        )
    } else if label.eq_ignore_ascii_case(NO_AUTO_MERGE_LABEL) {
        // The opt-out hold names what it waits for in `hold-condition:` lines;
        // releasing it is `shipyard advance --release-hold`'s job
        // (docs/automated-draining.md), never the repair lane's.
        NextAction::new(
            Actor::Author,
            format!(
                "Labelled {label}, a deliberate hold: the repair lane does not claim, repair or \
                 push it. Once every `hold-condition:` it names is met, an agent that neither \
                 wrote nor approved it releases it with `shipyard advance {repo}#{number} \
                 --release-hold` (or `--decision` naming the DECISIONS entry that releases it); \
                 otherwise stop."
            ),
        )
    } else if crate::pr_watch::flags::is_hold_label(label) {
        // A deliberate hold is its owner's: the repair lane never claims,
        // repairs or pushes it (Generous-Corp/pulp#13127, 2026-11-30).
        NextAction::new(
            Actor::Author,
            format!(
                "Labelled {label}, a deliberate hold: only its owner pushes to it. The repair \
                 lane does not claim, repair or push it. Its owner may remove the label to let \
                 the steward admit it, or stop if that is intended."
            ),
        )
    } else {
        NextAction::new(
            Actor::Author,
            format!(
                "Labelled {label}, which opts out of stewardship: remove the label to let the \
                 steward admit it, or stop if that is intended."
            ),
        )
    }
}

fn merge_state(state: &str, base: &str, number: u64) -> NextAction {
    match state.to_ascii_uppercase().as_str() {
        "DIRTY" | "CONFLICTING" => NextAction::new(
            Actor::Author,
            format!(
                "Conflicts with {base}: merge {base} (never rebase or force-push), resolve, push \
                 once."
            ),
        ),
        "BEHIND" => NextAction::new(
            Actor::Author,
            format!(
                "Behind {base} on a base with no merge queue: merge {base} once (no rebase), \
                 push once."
            ),
        ),
        other => NextAction::new(
            Actor::Author,
            format!(
                "GitHub reports {other}; this base admits CLEAN, or UNSTABLE when every required \
                 check is green and every other red or pending check is named in the base's \
                 [auto_merge] unstable_advisory_checks. UNSTABLE: fix or rerun the check \
                 `blocked_detail` names. BLOCKED: a branch rule is unmet; read `shipyard landing \
                 --pr {number}`."
            ),
        ),
    }
}

/// An approved head held `UNSTABLE` on a red check that is not required and
/// not advisory: the repair lane, or the coordinator once the route limit is
/// spent at this head (see `unstable_repair`).
fn unstable_red(kind: &str, arg: &str, repo: &str, number: u64) -> NextAction {
    if kind == "unstable_red_exhausted" {
        return NextAction::new(
            Actor::Operator,
            format!(
                "Check(s) {arg} stayed red at this head after two repair routes: the coordinator \
                 decides (fix, rerun, or list the check in [auto_merge] unstable_advisory_checks)."
            ),
        );
    }
    NextAction::new(
        Actor::Repair,
        format!(
            "Check(s) {arg} are red on this approved head and hold it UNSTABLE (not required, \
             not in [auto_merge] unstable_advisory_checks): the repair lane fixes them; \
             `shipyard diagnose --pr {number} --repo {repo}` names the failure."
        ),
    )
}

fn held(stall: &Stall, repo: &str, base: &str, number: u64) -> NextAction {
    let (holder, link) = stall.held_by.as_ref().map_or_else(
        || ("a reviewer".to_owned(), String::new()),
        |held| {
            let link = held.id.map_or_else(String::new, |id| {
                let anchor = if held.record == "review" {
                    format!("pullrequestreview-{id}")
                } else {
                    format!("issuecomment-{id}")
                };
                format!(" (https://github.com/{repo}/pull/{number}#{anchor})")
            });
            (held.holder.clone(), link)
        },
    );
    NextAction::new(
        Actor::Repair,
        format!(
            "Held head: needs a new head. HOLD by {holder} on this head{link} makes it \
             un-approvable, and any APPROVE of this same head is ignored: fix what it names \
             (with a test), merge {base} if needed (no rebase), push once, then comment \
             `repaired: <what> at <sha>`. If the HOLD is wrong, still push a new head (merge \
             {base}) and comment `dispute: <reason>`; never ask for this head to be approved."
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::merge_steward_cmd::blocked_on::HeldBy;
    use crate::merge_steward::{DEFAULT_APPROVAL_CONTEXT, RequiredCheck};

    #[test]
    fn a_repair_is_overdue_only_after_its_deadline() {
        let due = "2026-11-01T11:00:00Z".parse::<DateTime<Utc>>().unwrap();
        assert!(repair_deadline_notice(due, due).starts_with("Repair due"));
        assert!(repair_deadline_notice(due, due - Duration::minutes(1)).starts_with("Repair due"));
        assert!(
            repair_deadline_notice(due, due + Duration::minutes(1))
                .starts_with(REPAIR_DEADLINE_EXCEEDED)
        );
    }

    fn policy(merge_queue: bool) -> StewardPolicy {
        StewardPolicy {
            merge_queue,
            native_auto_merge: merge_queue,
            approval_context: DEFAULT_APPROVAL_CONTEXT.to_owned(),
            required_checks: vec![
                RequiredCheck {
                    context: "macos".to_owned(),
                    app_id: Some(15368),
                },
                RequiredCheck {
                    context: "review-verdict".to_owned(),
                    app_id: Some(15368),
                },
            ],
            opt_out_label: "shipyard:no-auto-merge".to_owned(),
            provenance_blocking_labels: Vec::new(),
            managed_label: None,
            handoff_context: String::new(),
            max_transient_reruns: 1,
            ejection_guards: crate::merge_steward::EjectionGuards::default(),
        }
    }

    fn pr(merge_state: &str) -> StewardPullRequest {
        StewardPullRequest {
            number: 11364,
            changed_files: None,
            commit_count: None,
            head_sha: "a".repeat(40),
            head_branch: "feature".to_owned(),
            author: None,
            draft: false,
            merge_state: merge_state.to_owned(),
            auto_merge_active: false,
            queue_position: None,
            labels: Vec::new(),
            checks: Vec::new(),
            created_at: None,
            cross_repository: None,
        }
    }

    fn stall(token: &str, detail: Option<&str>) -> Stall {
        Stall {
            blocked_on: token.to_owned(),
            blocked_detail: detail.map(str::to_owned),
            ..Stall::default()
        }
    }

    fn next(token: &str, detail: Option<&str>, merge_queue: bool, merge_state: &str) -> NextAction {
        let pr = pr(merge_state);
        let policy = policy(merge_queue);
        for_row(
            &RowContext {
                repo: "Generous-Corp/pulp",
                base: "main",
                pr: &pr,
                policy: &policy,
                error: None,
            },
            &stall(token, detail),
        )
    }

    #[test]
    fn a_void_approval_asks_the_reviewer_to_re_review_against_the_new_base() {
        let next = next(
            "approval_void:base_changed",
            Some("its base changed from parent to main at 2026-11-20T11:00:00Z"),
            true,
            "CLEAN",
        );
        assert_eq!(next.actor, Actor::Reviewer);
        assert!(
            next.action.starts_with("Re-review against the new base"),
            "{}",
            next.action
        );
        assert!(
            next.action.contains("from parent to main"),
            "{}",
            next.action
        );
    }

    #[test]
    fn a_hold_names_the_holder_links_the_record_and_is_the_repair_lanes_move() {
        let mut held = stall("held", None);
        held.held_by = Some(HeldBy {
            holder: "infra-review2".to_owned(),
            record: "comment",
            id: Some(6_544_000_001),
        });
        let pr = pr("CLEAN");
        let policy = policy(true);
        let next = for_row(
            &RowContext {
                repo: "Generous-Corp/pulp",
                base: "main",
                pr: &pr,
                policy: &policy,
                error: None,
            },
            &held,
        );
        assert_eq!(next.actor, Actor::Repair);
        assert!(next.actionable());
        assert!(!next.stop);
        assert!(next.action.contains("HOLD by infra-review2"), "{next:?}");
        assert!(
            next.action.contains(
                "https://github.com/Generous-Corp/pulp/pull/11364#issuecomment-6544000001"
            ),
            "{next:?}"
        );
        assert!(next.action.contains("repaired:"), "{next:?}");
        assert!(
            next.action.starts_with("Held head: needs a new head."),
            "{next:?}"
        );
        assert!(next.action.contains("dispute:"), "{next:?}");
    }

    #[test]
    fn a_review_hold_links_the_review_record() {
        let mut held = stall("held", None);
        held.held_by = Some(HeldBy {
            holder: "reviewer".to_owned(),
            record: "review",
            id: Some(7),
        });
        let pr = pr("CLEAN");
        let policy = policy(true);
        let next = for_row(
            &RowContext {
                repo: "o/r",
                base: "main",
                pr: &pr,
                policy: &policy,
                error: None,
            },
            &held,
        );
        assert!(next.action.contains("#pullrequestreview-7"), "{next:?}");
    }

    #[test]
    fn green_with_the_reviewer_pending_is_nothing_to_do() {
        let next = next("no_verdict", None, true, "CLEAN");
        assert_eq!(next.actor, Actor::Reviewer);
        assert!(!next.actionable());
        assert!(
            next.action
                .contains("awaiting the standing reviewer; nothing for the author to do"),
            "{next:?}"
        );
        assert!(
            next.action.starts_with("Needs review at head "),
            "the row names the head that needs the review: {next:?}"
        );
        assert!(next.action.contains("do not merge main"), "{next:?}");
        assert!(next.action.contains("macos,review-verdict"), "{next:?}");
    }

    #[test]
    fn a_pending_approval_context_is_the_reviewers_wait_not_a_ci_run() {
        let waiting = next("required_pending", Some("review-verdict"), true, "CLEAN");
        assert_eq!(waiting.actor, Actor::Reviewer);
        assert!(!waiting.actionable());
        assert!(
            waiting
                .action
                .contains("Awaiting the standing reviewer; nothing for the author to do"),
            "{waiting:?}"
        );
        // Control: a pending ordinary check stays CI's, and a mixed set too.
        for detail in ["macos", "macos,review-verdict"] {
            let other = next("required_pending", Some(detail), true, "CLEAN");
            assert_eq!(other.actor, Actor::Ci, "{detail}");
        }
    }

    #[test]
    fn a_capacity_queue_is_not_blocked_and_says_so() {
        let next = next("capacity_queued", Some("macos"), true, "CLEAN");
        assert_eq!(next.actor, Actor::Ci);
        assert!(!next.stop);
        assert!(!next.actionable());
        assert!(next.action.starts_with("Not blocked"), "{next:?}");
        assert!(next.action.contains("macos"), "{next:?}");
        assert!(next.action.contains("do not stop"), "{next:?}");
    }

    #[test]
    fn a_failed_required_check_is_named_and_sent_to_diagnose() {
        let next = next("required_failed:macos", None, true, "CLEAN");
        assert_eq!(next.actor, Actor::Author);
        assert!(next.actionable());
        assert!(next.action.contains("macos"), "{next:?}");
        assert!(
            next.action
                .contains("shipyard diagnose --pr 11364 --repo Generous-Corp/pulp"),
            "{next:?}"
        );
        assert!(next.action.contains("not required do not gate"), "{next:?}");
    }

    #[test]
    fn pending_required_checks_say_advisory_checks_do_not_gate() {
        let next = next("required_pending", Some("macos"), true, "CLEAN");
        assert_eq!(next.actor, Actor::Ci);
        assert!(!next.actionable());
        assert!(next.action.contains("not required do not gate"), "{next:?}");
    }

    #[test]
    fn behind_with_a_merge_queue_says_do_not_merge_main() {
        let next = next("no_verdict", None, true, "BEHIND");
        assert!(!next.actionable());
        assert!(
            next.action
                .contains("do not merge main: the merge queue brings it up to date"),
            "{next:?}"
        );
        // The author's own moves never carry the suffix: a conflict is still
        // resolved by merging main.
        let conflict = next_fn("merge_state:DIRTY", true, "DIRTY");
        assert!(
            !conflict.action.contains("merge queue brings"),
            "{conflict:?}"
        );
    }

    fn next_fn(token: &str, merge_queue: bool, merge_state: &str) -> NextAction {
        next(token, None, merge_queue, merge_state)
    }

    #[test]
    fn behind_without_a_merge_queue_is_one_merge_of_the_base() {
        let next = next("merge_state:BEHIND", None, false, "BEHIND");
        assert_eq!(next.actor, Actor::Author);
        assert!(
            next.action.contains("merge main once (no rebase)"),
            "{next:?}"
        );
    }

    #[test]
    fn a_conflict_is_resolved_by_merging_never_rebasing() {
        let next = next("merge_state:DIRTY", None, true, "DIRTY");
        assert_eq!(next.actor, Actor::Author);
        assert!(
            next.action.contains("never rebase or force-push"),
            "{next:?}"
        );
    }

    #[test]
    fn superseded_is_closed_by_the_author_not_the_owner() {
        let next = next("excluded_label:superseded", None, true, "CLEAN");
        assert_eq!(next.actor, Actor::Author);
        assert!(next.stop);
        assert!(next.actionable());
        assert!(next.action.contains("close this pull request"), "{next:?}");
        assert!(next.action.contains("successor"), "{next:?}");
        assert!(!next.action.contains("owner decides"), "{next:?}");
    }

    #[test]
    fn owner_decision_and_fleet_hold_labels_stop_the_caller() {
        for (token, needle) in [
            ("owner_decision", "owner decides"),
            ("excluded_label:PARKED/windows", "parked"),
            ("provenance_blocked:5·unresolved", "provenance"),
            ("direct_merge_refused", "maintainer merges"),
        ] {
            let next = next(token, None, true, "CLEAN");
            assert_eq!(next.actor, Actor::Owner, "{token}");
            assert!(next.stop, "{token}");
            assert!(next.actionable(), "{token}");
            assert!(next.action.contains(needle), "{token}: {next:?}");
        }
    }

    #[test]
    fn code_owner_approval_and_unparking_leave_admission_to_the_steward() {
        for (token, detail) in [
            ("waiting_code_owner:alice+bob", "no code owner (alice, bob)"),
            ("excluded_label:PARKED/windows", "the owner unparks it"),
        ] {
            let next = next(token, None, true, "CLEAN");
            assert_eq!(next.actor, Actor::Owner, "{token}");
            assert!(next.stop, "{token}");
            assert!(next.action.contains(detail), "{next:?}");
            assert!(next.action.contains("can recheck admission"), "{next:?}");
            assert!(next.action.contains("Other guards still apply"), "{next:?}");
            assert!(!next.action.contains("admits"), "{next:?}");
            assert!(!next.action.contains("lands"), "{next:?}");
        }
    }

    #[test]
    fn a_hold_label_is_never_the_repair_lanes_move() {
        for token in [
            "excluded_label:shipyard:hold",
            "excluded_label:shipyard:no-auto-merge",
        ] {
            let next = next(token, None, true, "DIRTY");
            assert_ne!(next.actor, Actor::Repair, "{token}");
            assert!(
                next.action.contains("does not claim, repair or push"),
                "{token}: {next:?}"
            );
        }
    }

    #[test]
    fn the_opt_out_label_is_released_through_advance_release_hold() {
        let opt_out = next("excluded_label:shipyard:no-auto-merge", None, true, "CLEAN");
        assert_eq!(opt_out.actor, Actor::Author);
        assert!(!opt_out.stop);
        assert!(opt_out.action.contains("--release-hold"), "{opt_out:?}");
        assert!(
            opt_out.action.contains("neither wrote nor approved"),
            "{opt_out:?}"
        );
        assert!(!opt_out.action.contains("remove the label"), "{opt_out:?}");
        // `shipyard:hold` is the owner's to remove.
        let held = next("excluded_label:shipyard:hold", None, true, "CLEAN");
        assert!(held.action.contains("remove the label"), "{held:?}");
    }

    #[test]
    fn queued_ready_and_admitted_rows_have_nothing_to_do() {
        for token in [
            "queued",
            "ready",
            "admitted",
            "transient_rerun",
            "deliberate_cancel",
            "revalidating",
        ] {
            let next = next(token, Some("position 1"), true, "CLEAN");
            assert!(!next.actionable(), "{token}: {next:?}");
            assert!(next.action.contains("Nothing to do"), "{token}: {next:?}");
        }
        assert_eq!(next("admitted", None, true, "CLEAN").actor, Actor::Nobody);
    }

    #[test]
    fn ready_leaves_the_final_decision_to_the_steward() {
        for merge_queue in [false, true] {
            let next = next("ready", None, merge_queue, "CLEAN");
            assert_eq!(next.actor, Actor::Steward);
            assert!(!next.actionable());
            assert!(
                next.action
                    .contains("carries commits from an unapproved PR")
            );
            assert!(next.action.contains("Do not push, arm or merge main"));
            assert!(!next.action.contains("admits it"));
        }
    }

    #[test]
    fn a_stale_merge_ref_is_the_stewards_to_retrigger() {
        let next = next(
            "stale_merge_ref:macos",
            Some("approved; base moved"),
            true,
            "CLEAN",
        );
        assert_eq!(next.actor, Actor::Steward);
        assert!(!next.actionable(), "{next:?}");
        assert!(next.action.contains("advance --retrigger"), "{next:?}");
        assert!(next.action.contains("Nothing for the author"), "{next:?}");
    }

    #[test]
    fn an_ejected_head_is_the_authors_and_never_re_enqueued() {
        let next = next(
            "ejected_same_head:failed_checks",
            Some("job macos failed; retry spent"),
            true,
            "CLEAN",
        );
        assert_eq!(next.actor, Actor::Author);
        assert!(next.action.contains("failed_checks"), "{next:?}");
        assert!(next.action.contains("retry spent"), "{next:?}");
        assert!(next.action.contains("Do not re-enqueue"), "{next:?}");
    }

    #[test]
    fn an_unmergeable_ejected_head_needs_one_merge_of_the_base() {
        let next = next(
            "ejected_same_head:invalid_merge_commit:needs_new_head",
            None,
            true,
            "CLEAN",
        );
        assert_eq!(next.actor, Actor::Author);
        assert!(next.action.contains("merge main once"), "{next:?}");
        assert!(next.action.contains("does not re-enqueue"), "{next:?}");
    }

    #[test]
    fn a_generated_path_batch_waits_on_the_steward() {
        let next = next(
            "generated_path_batch:#11720",
            Some("test/ctest_script_inputs.json"),
            true,
            "CLEAN",
        );
        assert_eq!(next.actor, Actor::Steward);
        assert!(!next.actionable(), "{next:?}");
        assert!(next.action.contains("#11720"), "{next:?}");
        assert!(next.action.contains("Nothing to do"), "{next:?}");
    }

    #[test]
    fn carried_commits_name_the_other_pull_request() {
        let next = next(
            "carries_unapproved_commits:#10",
            Some("abc123"),
            true,
            "CLEAN",
        );
        assert_eq!(next.actor, Actor::Author);
        assert!(next.action.contains("#10's approval"), "{next:?}");
        assert!(
            next.action
                .contains("retarget #10 onto this pull request's head branch, or close it"),
            "{next:?}"
        );
    }

    #[test]
    fn a_check_that_never_ran_is_restarted_by_one_merge_of_the_base() {
        let next = next("required_never_ran:macos", None, true, "CLEAN");
        assert_eq!(next.actor, Actor::Author);
        assert!(next.action.contains("merge main once"), "{next:?}");
    }

    #[test]
    fn a_retargeted_stacked_child_with_a_check_that_never_ran_goes_to_the_repair_lane() {
        let mut pr = pr("CLEAN");
        pr.labels.push("stacked:13063".to_owned());
        let policy = policy(true);
        let next = for_row(
            &RowContext {
                repo: "Generous-Corp/pulp",
                base: "main",
                pr: &pr,
                policy: &policy,
                error: None,
            },
            &stall("required_never_ran:macos", None),
        );
        assert_eq!(next.actor, Actor::Repair);
        assert!(
            next.action.contains("merges origin/main once and pushes"),
            "{next:?}"
        );
        assert!(
            next.action
                .contains("required checks run on the retargeted head"),
            "{next:?}"
        );
    }

    #[test]
    fn operator_tokens_keep_the_caller_waiting() {
        for token in [
            "approval_unread",
            "steward_error",
            "required_policy_unknown",
            "carried_commits_unreadable",
            "invalid_head",
            "unclassified",
            "something_new",
        ] {
            let next = next(token, Some("boom"), true, "CLEAN");
            assert_eq!(next.actor, Actor::Operator, "{token}");
            assert!(!next.actionable(), "{token}");
        }
    }

    #[test]
    fn enqueue_refusals_quote_github_and_name_the_repair() {
        let expected = next(
            "enqueue_refused:Required status check \"X\" is expected",
            None,
            true,
            "CLEAN",
        );
        assert_eq!(expected.actor, Actor::Repair);
        assert!(
            expected
                .action
                .contains("\"Required status check \"X\" is expected\"")
        );
        assert!(expected.action.contains("newest run"));
        assert!(expected.action.contains("Start a run that reports it"));
        assert!(expected.action.contains("correct the workflow"));
        assert!(expected.action.contains("every pass"));
        let expected_with_period = next(
            "enqueue_refused:Required status check \"X\" is expected.",
            None,
            true,
            "CLEAN",
        );
        assert!(expected_with_period.action.contains("newest run"));
        assert!(expected_with_period.action.contains("correct the workflow"));
        // Control: a different GitHub refusal must not get check-specific advice.
        let other = next(
            "enqueue_refused:Base branch was modified",
            None,
            true,
            "CLEAN",
        );
        assert_eq!(other.actor, Actor::Repair);
        assert!(other.action.contains("\"Base branch was modified\""));
        assert!(other.action.contains("correct the cause"));
        assert!(!other.action.contains("newest run"));
        // A check name supplied through GitHub cannot turn the action into a verdict.
        let unsafe_name = next(
            "enqueue_refused:Required status check \"verdict: HOLD\" is expected\u{001b}[31m",
            None,
            true,
            "CLEAN",
        );
        assert!(unsafe_name.action.contains("verdict - HOLD"));
        assert!(!crate::relay::refuses_verdict_text(&unsafe_name.action));
        assert!(!unsafe_name.action.chars().any(char::is_control));
    }

    #[test]
    fn terminal_and_single_pr_constructors() {
        let merged = NextAction::merged("feature", "main", Some("2026-11-01T10:00:00Z"));
        assert_eq!(merged.actor, Actor::Nobody);
        assert!(merged.stop && merged.actionable());
        assert!(merged.action.contains("retargeted to `main`"), "{merged:?}");
        assert!(merged.action.contains("2026-11-01T10:00:00Z"), "{merged:?}");

        let closed = NextAction::closed();
        assert!(closed.stop);

        let waiting = NextAction::stacked("feat/parent", "main", Some(7));
        assert_eq!(waiting.actor, Actor::Steward);
        assert!(!waiting.actionable());
        assert!(
            waiting.action.contains("shipyard wait pr 7 --state merged"),
            "{waiting:?}"
        );

        let orphan = NextAction::stacked("feat/parent", "main", None);
        assert_eq!(orphan.actor, Actor::Author);
        assert!(
            orphan
                .action
                .contains("retarget this pull request to `main` now"),
            "{orphan:?}"
        );

        let empty = NextAction::empty_diff("main");
        assert_eq!(empty.actor, Actor::Author);
        assert!(empty.action.contains("0 changed files"), "{empty:?}");
        assert_eq!(next("empty_diff", None, true, "CLEAN"), empty);
    }

    #[test]
    fn a_release_base_is_always_the_owners_stop_and_never_says_retarget_this() {
        let stop = NextAction::release_base("release/v1.0.10", "main");
        assert_eq!((stop.actor, stop.stop), (Actor::Owner, true));
        assert!(stop.actionable());
        assert!(stop.action.starts_with(
            "stop: no standing review path for base `release/v1.0.10`; the coordinator or \
             owner runs the release-branch landing. Don't retarget to `main`"
        ));
        assert!(!stop.action.contains("retarget this pull request"));
    }

    #[test]
    fn json_uses_snake_case_actors() {
        let value = serde_json::to_value(next("no_verdict", None, true, "CLEAN")).expect("json");
        assert_eq!(value["actor"], "reviewer");
        assert_eq!(value["stop"], false);
        assert!(value["action"].is_string());
    }
}
