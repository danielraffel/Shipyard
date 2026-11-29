//! Clear a `stacked:<n>` label that outlived its parent.
//!
//! `shipyard pr --stacked-on <n>` labels a child `stacked:<n>`. When parent
//! `n` lands, GitHub retargets the child to the default branch, but nothing
//! removes the label: the standing reviewer then skips the child, and its
//! required checks never run on the retargeted head, because a base change
//! does not fire `pull_request` `synchronize`.
//!
//! A label is stale when parent `n` is closed (merged or not) and the child's
//! base is the steward's base. The steward removes it with the same
//! label-delete path the management label uses and reports
//! `stacked_label_cleared=#<pr>` as the row's mutation.
//!
//! Fail closed: a parent or child that cannot be read, or a child whose base
//! is not the steward's base, keeps the label. The steward never pushes: a
//! head whose required checks never ran is routed to the repair lane by
//! `next_action` (`required_never_ran` with a stacked label), which merges
//! the base once and pushes.

use serde_json::Value;

use super::carried_commits::stacked_label_parent;
use super::handoff::remove_label;
use super::{
    MutationApplyContext, ObservedPr, StewardLedger, acquire_pr_mutation_guard, record_audit,
};

/// What a pass reports for one cleared label.
pub(super) fn cleared_mutation(pr: u64) -> String {
    format!("stacked_label_cleared=#{pr}")
}

/// The `stacked:<n>` labels on `labels` whose parent is finished while the
/// child targets `steward_base`. `read(n)` returns the JSON of pull request
/// `n` (REST shape), or `None` when it cannot be read. Pure.
pub(super) fn stale_labels(
    labels: &[String],
    child: u64,
    steward_base: &str,
    read: &dyn Fn(u64) -> Option<String>,
) -> Vec<String> {
    let parents: Vec<(&String, u64)> = labels
        .iter()
        .filter_map(|label| Some((label, stacked_label_parent(label)?)))
        .collect();
    if parents.is_empty() {
        return Vec::new();
    }
    let child_on_base = read(child)
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|value| {
            value.pointer("/base/ref").and_then(Value::as_str) == Some(steward_base)
        });
    if !child_on_base {
        return Vec::new();
    }
    parents
        .into_iter()
        .filter(|(_, parent)| *parent != child)
        .filter(|(_, parent)| {
            read(*parent)
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|value| {
                    value
                        .get("state")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .is_some_and(|state| state.eq_ignore_ascii_case("closed"))
        })
        .map(|(label, _)| label.clone())
        .collect()
}

/// Remove every stale `stacked:<n>` label from `pr`. Returns the mutation
/// and error for the row, like the other label reconcilers.
pub(super) fn reconcile_stale_stacked_label(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    ledger: &mut StewardLedger,
) -> (Option<String>, Option<String>) {
    if !pr
        .fact
        .labels
        .iter()
        .any(|label| stacked_label_parent(label).is_some())
    {
        return (None, None);
    }
    let repo = &context.observation.repo;
    let read = |number: u64| {
        context
            .actions
            .run_gh(&["api".to_owned(), format!("repos/{repo}/pulls/{number}")])
            .ok()
    };
    let stale = stale_labels(
        &pr.fact.labels,
        pr.fact.number,
        &context.observation.base,
        &read,
    );
    if stale.is_empty() {
        return (None, None);
    }
    let guard = match acquire_pr_mutation_guard(
        context.mutation_control,
        context.observation,
        pr,
        "runner steward clear stale stacked label",
    ) {
        Ok(guard) => guard,
        Err(error) => return (None, Some(error)),
    };
    let result = stale.iter().try_for_each(|label| {
        remove_label(context.actions, repo, pr.fact.number, label).map_err(|error| error.message)
    });
    match result {
        Ok(()) => {
            let action = cleared_mutation(pr.fact.number);
            record_audit(
                ledger,
                repo,
                &format!("pr:{}:{}", pr.fact.number, pr.fact.head_sha),
                &action,
            );
            match guard.finish(&action) {
                Ok(()) => (Some(action), None),
                Err(error) => (
                    Some(action),
                    Some(format!("stacked label audit failed: {error}")),
                ),
            }
        }
        Err(error) => {
            let audit = guard.finish("stacked_label_clear_failed").err();
            (
                None,
                Some(audit.map_or(error.clone(), |audit| {
                    format!("{error}; mutation audit also failed: {audit}")
                })),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    /// PR 7 targets `base`; PR 5 is in `parent` state; anything else is unreadable.
    fn reader(base: &'static str, parent: Option<&'static str>) -> impl Fn(u64) -> Option<String> {
        move |number| match number {
            7 => Some(format!(r#"{{"state":"open","base":{{"ref":"{base}"}}}}"#)),
            5 => parent.map(|state| format!(r#"{{"state":"{state}","base":{{"ref":"main"}}}}"#)),
            _ => None,
        }
    }

    #[test]
    fn a_merged_parent_with_a_default_base_child_clears_the_label() {
        let stale = stale_labels(
            &labels(&["stacked:5"]),
            7,
            "main",
            &reader("main", Some("closed")),
        );
        assert_eq!(stale, labels(&["stacked:5"]));
        assert_eq!(cleared_mutation(7), "stacked_label_cleared=#7");
    }

    #[test]
    fn a_closed_unmerged_parent_with_a_default_base_child_clears_the_label() {
        // The REST state is `closed` for merged and unmerged alike.
        let stale = stale_labels(
            &labels(&["bug", "stacked:5"]),
            7,
            "main",
            &reader("main", Some("closed")),
        );
        assert_eq!(stale, labels(&["stacked:5"]));
    }

    #[test]
    fn an_open_parent_keeps_the_label() {
        let stale = stale_labels(
            &labels(&["stacked:5"]),
            7,
            "main",
            &reader("main", Some("open")),
        );
        assert!(stale.is_empty());
    }

    #[test]
    fn an_unreadable_parent_keeps_the_label() {
        let stale = stale_labels(&labels(&["stacked:5"]), 7, "main", &reader("main", None));
        assert!(stale.is_empty());
        let garbled = |number: u64| (number == 7).then(|| r#"{"base":{"ref":"main"}}"#.to_owned());
        assert!(stale_labels(&labels(&["stacked:5"]), 7, "main", &garbled).is_empty());
    }

    #[test]
    fn a_child_still_on_the_parents_branch_keeps_the_label() {
        let stale = stale_labels(
            &labels(&["stacked:5"]),
            7,
            "main",
            &reader("feature/parent", Some("closed")),
        );
        assert!(stale.is_empty());
    }

    #[test]
    fn an_unreadable_child_keeps_the_label() {
        let none = |_: u64| None;
        assert!(stale_labels(&labels(&["stacked:5"]), 7, "main", &none).is_empty());
    }

    #[test]
    fn labels_that_are_not_stacked_parents_are_ignored() {
        let stale = stale_labels(
            &labels(&["stacked:", "stacked:abc", "stacked:7"]),
            7,
            "main",
            &reader("main", Some("closed")),
        );
        assert!(stale.is_empty());
    }
}
