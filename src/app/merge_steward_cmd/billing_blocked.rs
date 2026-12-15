//! Name a required check that GitHub refused to start because of billing.
//!
//! A job GitHub never starts because "recent account payments have failed or
//! your spending limit needs to be increased" ends `failure` after seconds with
//! no steps. If the required context it produces also has a pending commit
//! status (the review-verdict workflow posts one first), the head reads
//! `required_pending` and callers wait for a run that cannot start. This reads
//! the failed check run's annotations and, on the billing refusal, replaces the
//! token with `ci_billing_blocked:<contexts>`, whose actor is the owner.
//!
//! One annotation read per failed required check run on a row that waits or
//! failed on a required context, at most [`MAX_READS_PER_ROW`] per row.

use serde_json::Value;

use super::blocked_on::Stall;
use super::ci_health::annotation_is_billing_blocked;
use super::{GitHubActions, ObservedPr, RepoObservation, StewardPolicy};
use crate::merge_steward::{StewardCheck, StewardCheckSource, StewardPullRequest};

/// The `blocked_on` kind this module produces.
pub(super) const TOKEN: &str = "ci_billing_blocked";
/// Annotation reads one row may cost.
const MAX_READS_PER_ROW: usize = 2;

/// Whether `blocked_on` is a state this refinement may replace: the head waits
/// on, or failed, a required context.
fn replaceable(blocked_on: &str) -> bool {
    blocked_on == "required_pending"
        || blocked_on.starts_with("required_failed:")
        || blocked_on.starts_with("awaiting_review:")
}

/// The newest failed check run of each required (or approval) context, with an
/// id to read annotations from.
fn failed_required_runs<'a>(
    pr: &'a StewardPullRequest,
    policy: &StewardPolicy,
) -> Vec<&'a StewardCheck> {
    let approval = policy.approval_context.trim();
    let mut newest: Vec<&StewardCheck> = Vec::new();
    for check in &pr.checks {
        let required = policy
            .required_checks
            .iter()
            .any(|required| required.context.eq_ignore_ascii_case(&check.name))
            || (!approval.is_empty() && check.name.eq_ignore_ascii_case(approval));
        if !required
            || check.source != StewardCheckSource::CheckRun
            || !check.status.eq_ignore_ascii_case("COMPLETED")
            || !check
                .conclusion
                .as_deref()
                .is_some_and(|conclusion| conclusion.eq_ignore_ascii_case("FAILURE"))
            || check.check_id.is_none()
        {
            continue;
        }
        match newest
            .iter_mut()
            .find(|seen| seen.name.eq_ignore_ascii_case(&check.name))
        {
            Some(seen) if seen.check_id < check.check_id => *seen = check,
            Some(_) => {}
            None => newest.push(check),
        }
    }
    newest
}

/// Replace a waiting or failed required-check token with the billing blocker
/// when a failed required check run carries the billing annotation. `read`
/// returns the annotations of one check run.
pub(super) fn refine(
    pr: &StewardPullRequest,
    policy: &StewardPolicy,
    blocked: &mut Stall,
    read: &dyn Fn(u64) -> Option<Value>,
) {
    if !replaceable(&blocked.blocked_on) {
        return;
    }
    let refused: Vec<&str> = failed_required_runs(pr, policy)
        .into_iter()
        .take(MAX_READS_PER_ROW)
        .filter(|check| {
            check
                .check_id
                .and_then(read)
                .and_then(|annotations| annotations.as_array().cloned())
                .is_some_and(|annotations| annotations.iter().any(annotation_is_billing_blocked))
        })
        .map(|check| check.name.as_str())
        .collect();
    if refused.is_empty() {
        return;
    }
    blocked.blocked_on = format!("{TOKEN}:{}", refused.join(","));
    blocked.blocked_detail = Some(format!(
        "GitHub did not start the job producing {}: recent account payments have failed or the \
         spending limit needs to be increased",
        refused.join(",")
    ));
}

/// [`refine`] reading annotations through `actions`.
pub(super) fn refine_row(
    actions: &GitHubActions,
    observation: &RepoObservation,
    pr: &ObservedPr,
    policy: &StewardPolicy,
    blocked: &mut Stall,
) {
    refine(&pr.fact, policy, blocked, &|check_run_id| {
        actions
            .check_run_annotations_raw(&observation.repo, check_run_id)
            .ok()
    });
}
