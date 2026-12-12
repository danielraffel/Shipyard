//! Why a head the approval gate refuses is refused.
//!
//! [`super::HeadGate::NotApproved`] covers several different states: no
//! reviewer has spoken, a reviewer holds the head, an approval exists but does
//! not count (an `unattributed` session stamp, a signer no list names, the
//! PR's own author), an approval predates the head, or the only approval names
//! an older head. Each needs a different fix by a different party, so the
//! steward reports them apart. The diagnosis uses the gate's records and
//! checks edit history for eligible repair evidence.

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use super::{
    ApprovalPolicy, EDITED_REFUSAL, HeadGate, Verdict, app_approval_refusal_reason,
    approver_allowed, at, comment_edited, head_hold, hold_signer, is_fleet_author, login,
    marker_verdict, normalized_login, reviewer_allowed,
};

/// Why the approval gate refuses a head.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApprovalBlocker {
    /// No verdict of any kind names this head.
    NoVerdict,
    /// A counting reviewer holds this head; only a new push can be approved.
    Held {
        /// The `reviewer:` signer of the HOLD, else its login.
        holder: String,
        /// `comment` or `review`.
        record: &'static str,
        /// The comment or review id carrying the HOLD.
        id: Option<u64>,
        /// When the HOLD was posted.
        at: Option<String>,
    },
    /// An approval names this head but does not count.
    Excluded {
        /// Stable machine token for the reason (`unattributed`,
        /// `uncounted_signer`, `pr_author`, `predates_head`, ...).
        reason: &'static str,
        /// The reason in words.
        detail: String,
        /// The excluded record's id.
        id: Option<u64>,
        /// When the excluded approval was posted.
        at: Option<String>,
    },
    /// A counting approval exists, but for an earlier head.
    StaleHead {
        /// The head the newest counting approval names.
        approved_head: String,
        /// When that approval was posted.
        at: Option<String>,
    },
    /// The merge queue removed this head too often and no approval followed.
    EjectionCap {
        /// When the last removal happened.
        at: Option<String>,
    },
    /// The deciding approval was posted by the agent now arming it.
    SelfApproved {
        /// The agent that both approved and armed.
        agent: String,
    },
    /// The fleet admission check has not admitted this head yet (none, not
    /// complete, unbound) or the guard policy is unusable.
    AdmissionMissing {
        /// Why.
        detail: String,
    },
    /// An approval named this head but is void: it was given before the
    /// pull request's base changed ([`super::base_change`]).
    Void {
        /// Stable machine token for the reason (`base_changed`).
        reason: &'static str,
        /// The reason in words.
        detail: String,
        /// When the base changed.
        at: Option<String>,
    },
    /// The fleet admission check refused this head.
    AdmissionRefused {
        /// The refusing check run.
        check_run_id: u64,
        /// Why.
        detail: String,
    },
}

impl ApprovalBlocker {
    /// One stable machine token: `no_verdict`, `held`,
    /// `approval_excluded:<reason>`, `approval_void:<reason>`, or
    /// `ejection_cap`.
    #[must_use]
    pub fn token(&self) -> String {
        match self {
            Self::NoVerdict => "no_verdict".to_owned(),
            Self::Held { .. } => "held".to_owned(),
            Self::Excluded { reason, .. } => format!("approval_excluded:{reason}"),
            Self::StaleHead { .. } => "approval_excluded:stale_head".to_owned(),
            Self::EjectionCap { .. } => "ejection_cap".to_owned(),
            Self::SelfApproved { .. } => "approval_excluded:self_approved".to_owned(),
            Self::Void { reason, .. } => format!("approval_void:{reason}"),
            Self::AdmissionMissing { .. } => "admission_missing".to_owned(),
            Self::AdmissionRefused { .. } => "admission_refused".to_owned(),
        }
    }

    /// When the blocking state began, when a record says so.
    #[must_use]
    pub fn since(&self) -> Option<&str> {
        match self {
            Self::Held { at, .. }
            | Self::Excluded { at, .. }
            | Self::StaleHead { at, .. }
            | Self::Void { at, .. }
            | Self::EjectionCap { at } => at.as_deref(),
            Self::NoVerdict
            | Self::SelfApproved { .. }
            | Self::AdmissionMissing { .. }
            | Self::AdmissionRefused { .. } => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct HoldEvidence {
    pub head: String,
    /// Whether a repair comment was verified. Absent when evidence is unreadable
    /// or the HOLD comes only from the ledger.
    pub repair_commented: Option<bool>,
    pub repair_check_comment: Option<u64>,
    pub ledger_posted_at: Option<String>,
}

/// The review and comment records the gate judged.
pub(super) struct Records<'a> {
    /// The head being judged.
    pub head: &'a str,
    /// Reviews as the gate read them.
    pub reviews: &'a [Value],
    /// Comments the gate judged: those naming this head that predate its
    /// commit are already dropped.
    pub comments: &'a [Value],
    /// Every comment, before that drop.
    pub all_comments: &'a [Value],
    pub run_gh: super::RunGh<'a>,
}

/// Why `gate` refuses the head, or `None` when it allows it.
pub(super) fn diagnose(
    gate: &HeadGate,
    records: &Records<'_>,
    policy: &ApprovalPolicy,
    author: Option<&str>,
    hold_evidence: &mut Option<HoldEvidence>,
) -> Option<ApprovalBlocker> {
    match gate {
        HeadGate::NotRequired | HeadGate::Approved { .. } => None,
        HeadGate::SelfApproved { agent, .. } => Some(ApprovalBlocker::SelfApproved {
            agent: agent.clone(),
        }),
        HeadGate::EjectionCap { ejections, .. } => Some(ApprovalBlocker::EjectionCap {
            at: ejections.last().and_then(|ejection| ejection.at.clone()),
        }),
        HeadGate::NotApproved { .. } => Some(not_approved(records, policy, author, hold_evidence)),
        HeadGate::BaseChanged { change, .. } => Some(ApprovalBlocker::Void {
            reason: super::base_change::BASE_CHANGED,
            detail: format!(
                "every approval of this head predates the latest base change: {}; \
                 re-review against the new base",
                change.describe()
            ),
            at: Some(change.at.clone()),
        }),
        HeadGate::NotAdmitted { detail, .. } | HeadGate::UntrustedSignal { detail, .. } => {
            Some(ApprovalBlocker::AdmissionMissing {
                detail: detail.clone(),
            })
        }
    }
}

/// Why a head with no counting approval has none, from the gate's records.
#[must_use]
pub(super) fn not_approved(
    records: &Records<'_>,
    policy: &ApprovalPolicy,
    author: Option<&str>,
    hold_evidence: &mut Option<HoldEvidence>,
) -> ApprovalBlocker {
    let head = records.head;
    if let Some(hold) = head_hold(head, records.reviews, records.comments, policy, author) {
        let id = hold.get("id").and_then(Value::as_u64);
        let is_review = hold.get("state").is_some();
        let repair_check_comment = id.filter(|id| {
            *id > 0
                && !is_review
                && login(hold) == Some(crate::repair_check::VERDICT_BOT)
                && matches!(super::comment_edit_stamps(hold), Ok(Some((created, updated)))
                    if created == updated)
                && hold
                    .get("body")
                    .and_then(Value::as_str)
                    .is_some_and(|body| {
                        crate::repair_check::verdict_trailer(body)
                            .is_some_and(|(verdict, named)| verdict == "HOLD" && named == head)
                            && !crate::repair_check::parse_findings(body).is_empty()
                    })
                && matches!(super::comment_was_edited(records.run_gh, hold), Ok(false))
        });
        *hold_evidence = Some(HoldEvidence {
            head: head.to_owned(),
            repair_commented: repair_comment_activity(
                head,
                hold,
                records.all_comments,
                author,
                records.run_gh,
            ),
            repair_check_comment,
            ledger_posted_at: None,
        });
        return ApprovalBlocker::Held {
            holder: hold_signer(hold),
            record: if is_review { "review" } else { "comment" },
            id,
            at: at_text(hold),
        };
    }
    let judged = newest_first(records.reviews.iter().chain(records.comments));
    if let Some((record, (reason, detail))) = judged.iter().find_map(|record| {
        (approval_head(record).is_some_and(|named| named.eq_ignore_ascii_case(head)))
            .then(|| exclusion(record, policy, author).map(|why| (*record, why)))
            .flatten()
    }) {
        return ApprovalBlocker::Excluded {
            reason,
            detail,
            id: record.get("id").and_then(Value::as_u64),
            at: at_text(record),
        };
    }
    let judged_ids: Vec<Option<u64>> = records
        .comments
        .iter()
        .map(|comment| comment.get("id").and_then(Value::as_u64))
        .collect();
    if let Some(early) = newest_first(records.all_comments.iter())
        .into_iter()
        .find(|comment| {
            approval_head(comment).is_some_and(|named| named.eq_ignore_ascii_case(head))
                && !judged_ids.contains(&comment.get("id").and_then(Value::as_u64))
        })
    {
        return ApprovalBlocker::Excluded {
            reason: "predates_head",
            detail: "the approval naming this head was posted before the head's commit".to_owned(),
            id: early.get("id").and_then(Value::as_u64),
            at: at_text(early),
        };
    }
    // An approval of an earlier head from someone whose verdicts count at
    // all: whether it would also have passed the approver rule does not
    // matter, this head needs its own.
    if let Some((record, approved_head)) = judged.iter().find_map(|record| {
        let named = approval_head(record)?;
        (!named.eq_ignore_ascii_case(head) && reviewer_allowed(record, policy, author))
            .then_some((*record, named))
    }) {
        return ApprovalBlocker::StaleHead {
            approved_head,
            at: at_text(record),
        };
    }
    ApprovalBlocker::NoVerdict
}

fn repair_comment_activity(
    head: &str,
    hold: &Value,
    comments: &[Value],
    author: Option<&str>,
    run_gh: super::RunGh<'_>,
) -> Option<bool> {
    let Some(posted) = at(hold) else {
        return Some(false);
    };
    any_verified_activity(comments.iter().map(|comment| {
        let marker_matches = comment
            .get("body")
            .and_then(Value::as_str)
            .and_then(repair_comment_head)
            .is_some_and(|named| named.eq_ignore_ascii_case(head));
        if !marker_matches {
            return Some(false);
        }
        let Some(who) = login(comment).filter(|who| !who.is_empty()) else {
            return Some(false);
        };
        let Some(marked_at) = at(comment) else {
            return Some(false);
        };
        if marked_at <= posted
            || !matches!(super::comment_edit_stamps(comment), Ok(Some((created, updated)))
            if created == updated && created > posted)
        {
            return Some(false);
        }
        let is_author = !is_fleet_author(who)
            && author.is_some_and(|author| normalized_login(author) == normalized_login(who));
        let attribution = if is_author {
            Some(true)
        } else {
            repair_claim_activity(comments, comment, who, marked_at, run_gh)
        };
        if attribution == Some(false) {
            return Some(false);
        }
        match super::comment_was_edited(run_gh, comment) {
            Ok(true) => Some(false),
            Ok(false) => attribution,
            Err(_) => None,
        }
    }))
}

fn repair_claim_activity(
    comments: &[Value],
    marker: &Value,
    who: &str,
    marked_at: DateTime<Utc>,
    run_gh: super::RunGh<'_>,
) -> Option<bool> {
    let prior: Vec<Value> = comments
        .iter()
        .filter(|record| at(record).is_some_and(|time| time <= marked_at))
        .cloned()
        .collect();
    let claims = crate::work_claim::held_claims_in_records(&prior);
    let eligible = claims
        .iter()
        .filter(|claim| claim.direct && claim.comment_id > 0)
        .filter(|claim| claim.expires(None).is_some_and(|until| until > marked_at))
        .flat_map(|claim| {
            prior.iter().filter(move |record| {
                record.get("id").and_then(Value::as_u64) == Some(claim.comment_id)
                    && at(record).is_some_and(|claimed_at| claimed_at < marked_at)
                    && same_repair_claimant(record, marker, who)
            })
        });
    any_verified_activity(eligible.map(|record| {
        super::comment_was_edited(run_gh, record)
            .ok()
            .map(|edited| !edited)
    }))
}

fn any_verified_activity(evidence: impl Iterator<Item = Option<bool>>) -> Option<bool> {
    let mut activity = Some(false);
    for observed in evidence {
        match observed {
            Some(true) => return Some(true),
            Some(false) => (),
            None => activity = None,
        }
    }
    activity
}

fn same_repair_claimant(claim: &Value, comment: &Value, who: &str) -> bool {
    if !matches!(super::comment_edit_stamps(claim), Ok(Some((created, updated))) if created == updated)
    {
        return false;
    }
    if login(claim).is_none_or(|login| normalized_login(login) != normalized_login(who)) {
        return false;
    }
    if !is_fleet_author(who) {
        return claim
            .get("association")
            .and_then(Value::as_str)
            .is_some_and(|association| super::TRUSTED_ASSOCIATIONS.contains(&association));
    }
    // The App login is shared by the lanes. Require the same stamped agent and session.
    let identity = |record: &Value| {
        let body = record.get("body")?.as_str()?;
        super::stamped_identity(body).zip(super::stamped_session(body))
    };
    [claim, comment]
        .iter()
        .all(|record| record.get("type").and_then(Value::as_str) == Some("Bot"))
        && identity(claim).is_some_and(|claimed| identity(comment) == Some(claimed))
}

fn repair_comment_head(body: &str) -> Option<&str> {
    let (marker, repair) = body.trim_start().lines().next()?.split_once(':')?;
    let (description, head) = repair.trim().rsplit_once(" at ")?;
    (marker.trim_end().eq_ignore_ascii_case("repaired")
        && !description.trim().is_empty()
        && crate::object_id::is_full_object_id(head))
    .then_some(head)
}

/// Why an approval record does not count, with a stable token.
fn exclusion(
    record: &Value,
    policy: &ApprovalPolicy,
    author: Option<&str>,
) -> Option<(&'static str, String)> {
    let who = login(record).unwrap_or_default();
    if !reviewer_allowed(record, policy, author) {
        let reason = if is_fleet_author(who)
            && record.get("type").and_then(Value::as_str) != Some("Bot")
        {
            (
                "impersonated_app",
                format!("{who} is a user account, not the fleet App"),
            )
        } else if author.is_some_and(|author| normalized_login(author) == normalized_login(who)) {
            ("pr_author", format!("{who} wrote the pull request"))
        } else if policy.reviewer_logins.is_empty() {
            (
                "untrusted_reviewer",
                format!("{who} is neither the fleet App nor a trusted collaborator"),
            )
        } else {
            (
                "unlisted_reviewer",
                format!("{who} is not a listed reviewer"),
            )
        };
        return Some(reason);
    }
    if approver_allowed(record, policy) {
        return None;
    }
    if comment_edited(record) {
        return Some(("edited", EDITED_REFUSAL.to_owned()));
    }
    if is_fleet_author(who) {
        return app_approval_refusal_reason(record, policy);
    }
    Some((
        "unlisted_human",
        format!("{who} is not a listed human reviewer"),
    ))
}

/// The head an approval record names: an APPROVED review's commit, or an
/// APPROVE marker's head.
fn approval_head(record: &Value) -> Option<String> {
    if let Some(state) = record.get("state").and_then(Value::as_str) {
        return state
            .eq_ignore_ascii_case("APPROVED")
            .then(|| record.get("commit_id").and_then(Value::as_str))
            .flatten()
            .map(str::to_ascii_lowercase);
    }
    let (verdict, head) = marker_verdict(record.get("body").and_then(Value::as_str)?)?;
    (verdict == Verdict::Approve).then_some(head)
}

fn newest_first<'a>(records: impl Iterator<Item = &'a Value>) -> Vec<&'a Value> {
    let mut records: Vec<&Value> = records.collect();
    // Stable: records without a time keep their relative (oldest-first) order
    // and sort after every timed record.
    records.sort_by_key(|record| std::cmp::Reverse(at_text(record)));
    records
}

fn at_text(record: &Value) -> Option<String> {
    record.get("at").and_then(Value::as_str).map(str::to_owned)
}

#[cfg(test)]
#[path = "blocker_tests.rs"]
mod tests;
