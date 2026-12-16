//! The carried-commit checks `shipyard pr` makes of a branch before its pull
//! request exists: the admission guard, then which way a stack goes.
//!
//! Both answers come from one read of the base's approval policy and one
//! judged overlap list, so they cannot disagree. A base that does not require
//! head approval skips both, as admission does.

use super::{
    AncestryCache, Carried, Judged, Judgement, OpenPr, PassCache, Refusal, RunGh, decide,
    is_ancestor, judged_for, unreadable, with_retarget,
};

/// What the checks found for a branch opened against the configured base.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) enum Preflight {
    /// The base does not require head approval, or the branch carries no
    /// other open pull request's commits.
    Clear,
    /// The admission guard refuses the branch.
    Refused(Refusal),
    /// The branch carries commits of approved open `number`, which the
    /// steward could prove as its stack parent on branch `head_ref`.
    Stackable { number: u64, head_ref: String },
    /// The branch carries commits of approved open `number`, which cannot be
    /// a provable stack parent, for `reason`.
    Unstackable { number: u64, reason: String },
    /// Whether the branch carries commits of approved open `number` could not
    /// be settled within the read limits.
    MayCarry(u64),
}

/// Run the admission guard and the stack question on a branch before its
/// pull request exists.
///
/// The candidate is intentionally absent from the open-PR census. That keeps
/// the same commit, stack, landed-content, and approval rules as admission
/// while checking a local branch at `shipyard pr` time.
pub(in crate::app) fn preflight(
    actions: &super::super::GitHubActions,
    repo: &str,
    base: &str,
    head_ref: &str,
    head_sha: &str,
    cache: &mut PassCache,
) -> Preflight {
    let run_gh = |argv: &[String]| actions.run_gh(argv).map_err(|error| error.to_string());
    let policy = match crate::head_approval::read_policy_required(&run_gh, repo, base) {
        Ok(policy) => policy,
        Err(error) => {
            return Preflight::Refused(unreadable(format!(
                "head approval policy unreadable: {error}"
            )));
        }
    };
    let candidate = crate::merge_steward::StewardPullRequest {
        number: 0,
        changed_files: None,
        commit_count: None,
        head_sha: head_sha.to_owned(),
        head_branch: head_ref.to_owned(),
        author: None,
        draft: false,
        merge_state: "UNKNOWN".to_owned(),
        auto_merge_active: false,
        queue_position: None,
        labels: Vec::new(),
        checks: Vec::new(),
        created_at: None,
        cross_repository: None,
    };
    let judged = match judged_for(actions, repo, base, &policy, &candidate, None, cache) {
        None => return Preflight::Clear,
        Some(Err(refusal)) => return Preflight::Refused(refusal),
        Some(Ok(judged)) => judged,
    };
    if let Some(refusal) = decide(base, &judged) {
        return Preflight::Refused(with_retarget(refusal, head_ref));
    }
    stack_question(&run_gh, repo, head_sha, &judged, cache)
}

/// Which way the stack goes, from a judged list `decide` admitted: every
/// carrier in it is approved.
fn stack_question(
    run_gh: RunGh<'_>,
    repo: &str,
    head_sha: &str,
    judged: &Judged,
    cache: &mut PassCache,
) -> Preflight {
    let carriers: Vec<u64> = judged
        .iter()
        .filter(|(_, judgement)| *judgement == Judgement::Approved)
        .filter_map(|(carried, _)| match carried {
            Carried::Shares { number, .. } => Some(*number),
            Carried::Unbounded { .. } => None,
        })
        .collect();
    let Some(Ok(others)) = cache.open.clone() else {
        // Nothing carried needs the listing; a carrier implies it was read.
        return unsettled(judged);
    };
    let rows: Vec<&OpenPr> = others
        .iter()
        .filter(|row| carriers.contains(&row.number))
        .collect();
    if rows.is_empty() {
        return unsettled(judged);
    }
    // The nearest carrier: the one whose head contains every other's.
    let nearest = rows.iter().find(|q| {
        rows.iter().all(|r| {
            r.head_sha == q.head_sha || ancestor(run_gh, repo, &r.head_sha, &q.head_sha, cache)
        })
    });
    let Some(parent) = nearest else {
        let named: Vec<String> = rows.iter().map(|row| format!("#{}", row.number)).collect();
        return Preflight::Unstackable {
            number: rows[0].number,
            reason: format!(
                "this branch carries commits of {}, whose heads diverge, so no one of them can \
                 be its stack parent",
                named.join(", ")
            ),
        };
    };
    match link_refusal(run_gh, repo, parent, head_sha, &mut cache.ancestry) {
        None => Preflight::Stackable {
            number: parent.number,
            head_ref: parent.head_ref.clone(),
        },
        Some(reason) => Preflight::Unstackable {
            number: parent.number,
            reason,
        },
    }
}

/// An approved carrier whose overlap the read limits could not settle, if any.
fn unsettled(judged: &Judged) -> Preflight {
    judged
        .iter()
        .find_map(|(carried, judgement)| match (carried, judgement) {
            (Carried::Unbounded { number, .. }, Judgement::Approved) => Some(*number),
            _ => None,
        })
        .map_or(Preflight::Clear, Preflight::MayCarry)
}

/// Whether `ancestor` is in `of`'s history, through this pass's compare cache.
fn ancestor(
    run_gh: RunGh<'_>,
    repo: &str,
    ancestor: &str,
    of: &str,
    cache: &mut PassCache,
) -> bool {
    *cache
        .ancestry
        .entry((ancestor.to_owned(), of.to_owned()))
        .or_insert_with(|| is_ancestor(run_gh, repo, ancestor, of).unwrap_or(false))
}

/// Why `parent` cannot be the stack parent of a pull request at `child_head`,
/// or `None` when the link holds: `parent` is an open, non-draft,
/// same-repository pull request, fully listed, whose listed head is
/// `child_head` or an ancestor of it (one compare, cached). The steward's
/// stack proof ([`proven_stacked`]) and `shipyard pr`'s stack guidance both
/// read this one rule.
pub(super) fn link_refusal(
    run_gh: RunGh<'_>,
    repo: &str,
    parent: &OpenPr,
    child_head: &str,
    ancestry: &mut AncestryCache,
) -> Option<String> {
    let number = parent.number;
    if parent.cross_repository {
        return Some(format!(
            "#{number}'s head is in a fork, and a stack needs a same-repository parent"
        ));
    }
    if !parent.provable || parent.draft != Some(false) {
        return Some(format!(
            "#{number} is a draft, or its listing does not show it open and ready for review"
        ));
    }
    let linked = parent.head_sha == child_head
        || *ancestry
            .entry((parent.head_sha.clone(), child_head.to_owned()))
            .or_insert_with(|| {
                is_ancestor(run_gh, repo, &parent.head_sha, child_head).unwrap_or(false)
            });
    (!linked).then(|| {
        format!(
            "#{number}'s head {} is not in this branch's history; merge #{number}'s head branch \
             `{}` into this branch first",
            parent.head_sha, parent.head_ref
        )
    })
}
