//! The carried-commit refusal `shipyard pr` makes once its head is pushed.

use crate::app::CliFailure;
use crate::app::merge_steward_cmd::{PassCache, Preflight, Refusal, preflight};

/// Refuse an implicit stack before a pull request is created.
///
/// On a base that requires head approval, a branch that carries another open
/// pull request's unapproved commits, opened against the configured base
/// without `--stacked-on`, would be reviewed and merged as if it stood alone;
/// it refuses, `--not-stacked` or not. A branch that carries an approved open
/// pull request's commits would hold that pull request at admission until it
/// is approved too, so it refuses unless it says which way the stack goes:
/// `--stacked-on` when the steward could prove that parent, `--not-stacked`
/// otherwise. The guard reads the pushed head through GitHub, so it runs once
/// the head is final and on origin (see `ship_cmd`), and it fails closed: an
/// unreadable policy, compare or listing refuses. An explicit `--stacked-on`
/// or a base other than the configured one is the supported retarget flow and
/// skips it.
#[allow(clippy::too_many_arguments)]
pub(in crate::app) fn refuse_implicit_stack(
    actions: &crate::cloud::GitHubActions,
    repo: &str,
    base: &str,
    configured_base: &str,
    stacked_on: Option<u64>,
    not_stacked: bool,
    head_ref: &str,
    head_sha: &str,
) -> Result<(), CliFailure> {
    if base != configured_base || stacked_on.is_some() {
        return Ok(());
    }
    if repo.is_empty() {
        return Err(CliFailure::new(
            2,
            "cannot check carried commits: no GitHub origin remote",
        ));
    }
    let mut cache = PassCache::default();
    let found = preflight(actions, repo, base, head_ref, head_sha, &mut cache);
    let held = |number: u64| {
        format!(
            "this branch carries commits of open #{number}, so opened against `{base}` it would \
             hold #{number} at admission until this pull request is approved too"
        )
    };
    let message = match found {
        Preflight::Clear => return Ok(()),
        Preflight::Refused(refusal) => {
            format!(
                "{}; {}",
                refusal.token,
                implicit_stack_next_action(&refusal)
            )
        }
        Preflight::Stackable { .. } | Preflight::Unstackable { .. } | Preflight::MayCarry(_)
            if not_stacked =>
        {
            return Ok(());
        }
        Preflight::Stackable { number, head_ref } => format!(
            "{}. Pass `--stacked-on {number} --base {head_ref}` to stack it on #{number}, or \
             `--not-stacked` if it deliberately carries #{number}'s commits",
            held(number)
        ),
        Preflight::Unstackable { number, reason } => format!(
            "{}, and #{number} cannot be its stack parent: {reason}. Drop #{number}'s commits \
             from this branch, or pass `--not-stacked` if it deliberately carries them",
            held(number)
        ),
        Preflight::MayCarry(number) => format!(
            "whether this branch carries commits of open #{number} could not be settled within \
             the read limits; if it does, opened against `{base}` it would hold #{number} at \
             admission until this pull request is approved too. Pass `--not-stacked` if it is \
             not built on #{number}"
        ),
    };
    Err(CliFailure::new(
        2,
        format!("{message}. No pull request was created."),
    ))
}

pub(super) fn implicit_stack_next_action(refusal: &Refusal) -> String {
    if let Some(number) = refusal.token.strip_prefix("carries_unapproved_commits:#") {
        let count = refusal
            .detail
            .strip_prefix("carries ")
            .and_then(|detail| detail.split_once(" commit(s) of #"))
            .and_then(|(count, _)| count.parse::<usize>().ok())
            .map_or_else(|| "some".to_owned(), |count| count.to_string());
        format!(
            "next_action: this branch carries {count} commits of #{number}; target #{number}'s branch, wait for #{number} to land, or drop those commits"
        )
    } else {
        format!("next_action: {}", refusal.detail)
    }
}
