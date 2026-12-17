//! Release a pull request parked on work that has since landed.
//!
//! A pull request carrying `PARKED/<x>`, `shipyard:hold` or `owner-decision`
//! is skipped on purpose: it stops the repair lanes spending passes on a
//! blocked head. Nothing used to look again when the blocker cleared, so a
//! pull request parked on another repository's change sat for hours after
//! that change merged.
//!
//! The parking agent leaves a marker in a pull request comment:
//!
//! ```text
//! parked-on: <owner>/<repo>#<n>[, <owner>/<repo>#<n> ...] [label=<name>]
//! ```
//!
//! The newest unedited comment from a trusted repository author or the fleet
//! App holding a valid marker line wins. A PR author cannot unpark its own
//! head. `label=` names the label the line governs, `PARKED/*` or
//! `shipyard:hold`; without it the line governs every such label on the pull
//! request. A line with any malformed reference, an unknown `label=` or a
//! reference to the pull request itself is ignored whole.
//!
//! Each pass, for a pull request with a skip label, the steward reads its
//! comments once (and only then). When every referenced item is merged (a
//! pull request) or closed (an issue), it removes the governed labels and
//! posts one `unparked:` comment; the pull request re-enters review on its
//! own. A reference to a pull request closed without merging posts one
//! comment asking for a human look and keeps the label. An open or unreadable
//! reference keeps the label.
//!
//! `owner-decision` is never removed here: it records the owner's call. When
//! a `repaired:` comment is newer than the label, the row reports
//! `owner_decision_maybe_stale=#<pr>` so a lead can check it.
//!
//! Referenced states are cached for the pass, so a blocker shared by many
//! parked pull requests costs one read.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::handoff::remove_label;
use super::{
    MutationApplyContext, ObservedPr, StewardLedger, acquire_pr_mutation_guard, record_audit,
};

const OWNER_DECISION: &str = "owner-decision";
const HOLD_LABEL: &str = "shipyard:hold";
const PARKED_PREFIX: &str = "parked/";
const MARKER: &str = "parked-on:";
const LOOK_MARKER_PREFIX: &str = "<!-- shipyard-unpark:look:";

/// One `owner/repo#n` reference.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Ref {
    repo: String,
    number: u64,
}

impl Ref {
    fn text(&self) -> String {
        format!("{}#{}", self.repo, self.number)
    }
}

/// One valid marker line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Group {
    refs: Vec<Ref>,
    label: Option<String>,
    posted_at: Option<DateTime<Utc>>,
}

/// What a referenced item is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RefState {
    Open,
    /// A merged pull request or a closed issue.
    Done {
        issue: bool,
    },
    /// A pull request closed without merging.
    ClosedUnmerged,
}

/// Referenced states already read this pass; `None` is an unreadable one.
pub(super) type PassCache = BTreeMap<Ref, Option<RefState>>;

fn is_governable(label: &str) -> bool {
    let lower = label.to_ascii_lowercase();
    lower.starts_with(PARKED_PREFIX) || lower == HOLD_LABEL
}

fn is_skip_label(label: &str) -> bool {
    is_governable(label) || label.eq_ignore_ascii_case(OWNER_DECISION)
}

fn parse_ref(token: &str) -> Option<Ref> {
    let (repo, number) = token.trim().split_once('#')?;
    let (owner, name) = repo.split_once('/')?;
    let valid = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !valid(owner) || !valid(name) || number.is_empty() {
        return None;
    }
    if !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(Ref {
        repo: repo.to_owned(),
        number: number.parse().ok().filter(|n| *n > 0)?,
    })
}

fn parse_line(line: &str) -> Option<Group> {
    let line = line.trim();
    let prefix = line.get(..MARKER.len())?;
    if !prefix.eq_ignore_ascii_case(MARKER) {
        return None;
    }
    let rest = line[MARKER.len()..].trim();
    let (refs, label) = match rest.split_once("label=") {
        Some((refs, label)) => {
            let label = label.trim();
            if label.is_empty() || label.contains(char::is_whitespace) || !is_governable(label) {
                return None;
            }
            (refs, Some(label.to_owned()))
        }
        None => (rest, None),
    };
    let refs = refs.split(',').map(parse_ref).collect::<Option<Vec<_>>>()?;
    (!refs.is_empty()).then_some(Group {
        refs,
        label,
        posted_at: None,
    })
}

/// The valid marker lines of one comment body.
pub(super) fn parse_markers(body: &str) -> Vec<Group> {
    body.lines().filter_map(parse_line).collect()
}

fn comment_time(comment: &Value) -> Option<DateTime<Utc>> {
    comment
        .get("created_at")
        .and_then(Value::as_str)
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc))
}

fn body(comment: &Value) -> &str {
    comment.get("body").and_then(Value::as_str).unwrap_or("")
}

/// Whether a comment may control the parked labels on `author`'s pull request.
///
/// A comment body is mutable by principals with pull-request write access, so
/// an edited comment cannot preserve the authority of its original author.
fn trusted_marker_comment(comment: &Value, author: Option<&str>) -> bool {
    if marker_comment_edited(comment) {
        return false;
    }
    let Some(author) = author else {
        return false;
    };
    let Some(login) = comment.pointer("/user/login").and_then(Value::as_str) else {
        return false;
    };
    let association = comment.get("author_association").and_then(Value::as_str);
    let fleet_bot = comment.pointer("/user/type").and_then(Value::as_str) == Some("Bot")
        && crate::head_approval::is_fleet_author(login);
    if !fleet_bot
        && !association
            .is_some_and(|value| crate::head_approval::TRUSTED_ASSOCIATIONS.contains(&value))
    {
        return false;
    }
    if normalized_login(author) == normalized_login(login) {
        return false;
    }
    crate::head_approval::trusted_reviewer(login, association, Some(author))
}

fn normalized_login(value: &str) -> String {
    let value = value.strip_prefix("app/").unwrap_or(value);
    value
        .strip_suffix("[bot]")
        .unwrap_or(value)
        .to_ascii_lowercase()
}

/// REST issue comments use `created_at`, while the approval reader's compact
/// records call that field `at`; keep this reader fail-closed on either shape.
fn marker_comment_edited(comment: &Value) -> bool {
    let Some(created) = comment.get("created_at").and_then(Value::as_str) else {
        return true;
    };
    let Some(updated) = comment.get("updated_at").and_then(Value::as_str) else {
        return true;
    };
    match (
        DateTime::parse_from_rfc3339(created),
        DateTime::parse_from_rfc3339(updated),
    ) {
        (Ok(created), Ok(updated)) => created != updated,
        _ => true,
    }
}

/// The marker lines of the newest trusted comment that holds a valid one.
pub(super) fn newest_markers(comments: &[Value], author: Option<&str>) -> Vec<Group> {
    comments
        .iter()
        .filter(|comment| trusted_marker_comment(comment, author))
        .filter_map(|comment| {
            let posted_at = comment_time(comment);
            let groups = parse_markers(body(comment))
                .into_iter()
                .map(|mut group| {
                    group.posted_at = posted_at;
                    group
                })
                .collect::<Vec<_>>();
            (!groups.is_empty()).then(|| (comment_time(comment), groups))
        })
        .max_by_key(|(at, _)| *at)
        .map(|(_, groups)| groups)
        .unwrap_or_default()
}

/// The newest trusted marker comment, ignoring lines that point back to this
/// pull request before the comment can win over an older valid marker.
fn newest_markers_for_pr(
    comments: &[Value],
    author: Option<&str>,
    repo: &str,
    number: u64,
) -> Vec<Group> {
    comments
        .iter()
        .filter(|comment| trusted_marker_comment(comment, author))
        .filter_map(|comment| {
            let posted_at = comment_time(comment);
            let groups = parse_markers(body(comment))
                .into_iter()
                .filter(|group| {
                    !group.refs.iter().any(|reference| {
                        reference.number == number && reference.repo.eq_ignore_ascii_case(repo)
                    })
                })
                .map(|mut group| {
                    group.posted_at = posted_at;
                    group
                })
                .collect::<Vec<_>>();
            (!groups.is_empty()).then(|| (posted_at, groups))
        })
        .max_by_key(|(at, _)| *at)
        .map(|(_, groups)| groups)
        .unwrap_or_default()
}

/// Whether a `ref` state read (REST issue shape) is done, open or unmerged.
pub(super) fn parse_state(raw: &str) -> Option<RefState> {
    let value = serde_json::from_str::<Value>(raw).ok()?;
    let state = value.get("state")?.as_str()?;
    let pull = value.get("pull_request");
    match (state, pull) {
        ("open", _) => Some(RefState::Open),
        ("closed", None | Some(Value::Null)) => Some(RefState::Done { issue: true }),
        ("closed", Some(pull)) => {
            if pull.get("merged_at").is_some_and(|at| !at.is_null()) {
                Some(RefState::Done { issue: false })
            } else {
                Some(RefState::ClosedUnmerged)
            }
        }
        _ => None,
    }
}

/// What to do about one marker line.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Every reference is done: remove `labels`.
    Unpark {
        labels: Vec<String>,
        refs: Vec<Ref>,
        all_prs: bool,
    },
    /// A referenced pull request closed unmerged: ask for a human look.
    NeedsLook {
        refs: Vec<Ref>,
    },
    Wait,
}

fn governed_labels(group: &Group, labels: &[String]) -> Vec<String> {
    labels
        .iter()
        .filter(|label| is_governable(label))
        .filter(|label| {
            group
                .label
                .as_ref()
                .is_none_or(|named| named.eq_ignore_ascii_case(label))
        })
        .cloned()
        .collect()
}

/// Judge `group` against the pull request's `labels`. `read` returns the
/// state of a reference (`None` when unreadable). Pure.
pub(super) fn judge(
    group: &Group,
    labels: &[String],
    read: &mut dyn FnMut(&Ref) -> Option<RefState>,
) -> Verdict {
    let governed = governed_labels(group, labels);
    if governed.is_empty() {
        return Verdict::Wait;
    }
    let mut unmerged = Vec::new();
    let mut all_done = true;
    let mut all_prs = true;
    for reference in &group.refs {
        match read(reference) {
            Some(RefState::Done { issue }) => all_prs &= !issue,
            Some(RefState::ClosedUnmerged) => unmerged.push(reference.clone()),
            Some(RefState::Open) | None => all_done = false,
        }
    }
    if !unmerged.is_empty() {
        Verdict::NeedsLook { refs: unmerged }
    } else if all_done {
        Verdict::Unpark {
            labels: governed,
            refs: group.refs.clone(),
            all_prs,
        }
    } else {
        Verdict::Wait
    }
}

fn last_governed_label_at(events: &[Value], label: &str) -> Option<DateTime<Utc>> {
    events
        .iter()
        .filter(|event| event.get("event").and_then(Value::as_str) == Some("labeled"))
        .filter(|event| {
            event
                .pointer("/label/name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.eq_ignore_ascii_case(label))
        })
        .filter_map(comment_time)
        .max()
}

/// A marker only applies to labels that were present when it was posted. This
/// prevents an old marker from releasing a newly applied hold.
fn marker_is_current(group: &Group, labels: &[String], events: &[Value]) -> bool {
    let Some(posted_at) = group.posted_at else {
        return false;
    };
    let governed = governed_labels(group, labels);
    !governed.is_empty()
        && governed.iter().all(|label| {
            last_governed_label_at(events, label).is_none_or(|labeled_at| posted_at > labeled_at)
        })
}

/// Ambiguous marker lines fail closed before any label mutation. This covers
/// both two unscoped lines and an unscoped line overlapping a label-specific
/// line.
fn markers_overlap(groups: &[Group], labels: &[String]) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    groups
        .iter()
        .flat_map(|group| governed_labels(group, labels))
        .any(|label| !seen.insert(label.to_ascii_lowercase()))
}

/// Whether a `repaired:` comment is newer than the moment `owner-decision`
/// was last applied (`labeled_at`). Pure.
pub(super) fn owner_decision_maybe_stale(comments: &[Value], labeled_at: DateTime<Utc>) -> bool {
    comments.iter().any(|comment| {
        body(comment)
            .lines()
            .any(|line| line.trim().to_ascii_lowercase().starts_with("repaired:"))
            && comment_time(comment).is_some_and(|at| at > labeled_at)
    })
}

/// When `owner-decision` was last applied, from issue events. Pure.
pub(super) fn last_labeled_at(events: &[Value]) -> Option<DateTime<Utc>> {
    events
        .iter()
        .filter(|event| event.get("event").and_then(Value::as_str) == Some("labeled"))
        .filter(|event| {
            event
                .pointer("/label/name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.eq_ignore_ascii_case(OWNER_DECISION))
        })
        .filter_map(comment_time)
        .max()
}

fn unparked_comment(refs: &[Ref], all_prs: bool, labels: &[String]) -> String {
    let refs = refs.iter().map(Ref::text).collect::<Vec<_>>().join(", ");
    format!(
        "unparked: {refs} {}; {} removed, PR re-enters the pipeline",
        if all_prs {
            "merged"
        } else {
            "merged or closed"
        },
        labels.join(", "),
    )
}

fn look_marker(refs: &[Ref]) -> String {
    let refs = refs.iter().map(Ref::text).collect::<Vec<_>>().join(",");
    format!("{LOOK_MARKER_PREFIX}{refs} -->")
}

fn look_comment(refs: &[Ref]) -> String {
    let list = refs.iter().map(Ref::text).collect::<Vec<_>>().join(", ");
    format!(
        "{}\nparked-on: {list} closed without merging. The steward left the label on this PR; \
         a human look is needed to decide whether it still applies.",
        look_marker(refs)
    )
}

fn read_all(context: &MutationApplyContext<'_>, path: &str) -> Result<Vec<Value>, String> {
    let raw = context
        .actions
        .run_gh(&[
            "api".to_owned(),
            "--paginate".to_owned(),
            "--slurp".to_owned(),
            "-X".to_owned(),
            "GET".to_owned(),
            path.to_owned(),
        ])
        .map_err(|error| error.to_string())?;
    let pages = serde_json::from_str::<Vec<Value>>(&raw).map_err(|error| error.to_string())?;
    Ok(pages
        .into_iter()
        .flat_map(|page| match page {
            Value::Array(items) => items,
            other => vec![other],
        })
        .collect())
}

fn read_ref(context: &MutationApplyContext<'_>, reference: &Ref) -> Option<RefState> {
    if let Some(cached) = context.unpark.borrow().get(reference) {
        return *cached;
    }
    let path = format!("repos/{}/issues/{}", reference.repo, reference.number);
    let args = ["api".to_owned(), path];
    let raw = if reference.repo == context.observation.repo {
        context.actions.run_gh(&args)
    } else {
        context
            .actions
            .clone()
            .with_repo_override(&reference.repo)
            .run_gh(&args)
    };
    let state = raw.ok().and_then(|raw| parse_state(&raw));
    context.unpark.borrow_mut().insert(reference.clone(), state);
    state
}

/// Whether `pr` carries `owner-decision` and a later `repaired:` comment.
fn owner_decision_flag(pr: &ObservedPr, comments: &[Value], events: &[Value]) -> bool {
    let has_repaired = comments.iter().any(|comment| {
        body(comment)
            .lines()
            .any(|line| line.trim().to_ascii_lowercase().starts_with("repaired:"))
    });
    pr.fact
        .labels
        .iter()
        .any(|label| label.eq_ignore_ascii_case(OWNER_DECISION))
        && has_repaired
        && last_labeled_at(events)
            .is_some_and(|labeled_at| owner_decision_maybe_stale(comments, labeled_at))
}

/// Post the once-only "needs a look" comment for `refs`.
fn post_look(
    context: &MutationApplyContext<'_>,
    number: u64,
    refs: &[Ref],
    comments: &[Value],
) -> (Option<String>, Option<String>) {
    let marker = look_marker(refs);
    if comments
        .iter()
        .any(|comment| body(comment).contains(&marker))
    {
        return (None, None);
    }
    match super::merge_group_stall::post_comment(
        context.actions,
        &context.observation.repo,
        number,
        &look_comment(refs),
    ) {
        Ok(()) => (Some(format!("unpark_needs_look=#{number}")), None),
        Err(error) => (None, Some(format!("PR #{number} look comment: {error}"))),
    }
}

/// Remove `labels` from `pr` and say so.
fn unpark_now(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    ledger: &mut StewardLedger,
    labels: &[String],
    comment: &str,
) -> (Option<String>, Option<String>) {
    let repo = &context.observation.repo;
    let number = pr.fact.number;
    let guard = match acquire_pr_mutation_guard(
        context.mutation_control,
        context.observation,
        pr,
        "runner steward unpark",
    ) {
        Ok(guard) => guard,
        Err(error) => return (None, Some(error)),
    };
    let removed = labels
        .iter()
        .try_for_each(|label| remove_label(context.actions, repo, number, label))
        .map_err(|error| error.message);
    if let Err(error) = removed {
        let _ = guard.finish("unpark_failed");
        return (None, Some(error));
    }
    let action = format!("unparked=#{number}");
    record_audit(
        ledger,
        repo,
        &format!("pr:{number}:{}", pr.fact.head_sha),
        &action,
    );
    let mut errors = Vec::new();
    if let Err(error) = guard.finish(&action) {
        errors.push(format!("unpark audit failed: {error}"));
    }
    if let Err(error) =
        super::merge_group_stall::post_comment(context.actions, repo, number, comment)
    {
        errors.push(format!("PR #{number} unparked comment: {error}"));
    }
    (
        Some(action),
        (!errors.is_empty()).then(|| errors.join("; ")),
    )
}

/// Run the detector for `pr`. Returns the row's mutation and error, like the
/// other label reconcilers.
pub(super) fn reconcile_unpark(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    ledger: &mut StewardLedger,
) -> (Option<String>, Option<String>) {
    if !pr.fact.labels.iter().any(|label| is_skip_label(label)) {
        return (None, None);
    }
    let repo = &context.observation.repo;
    let number = pr.fact.number;
    let comments = match read_all(
        context,
        &format!("repos/{repo}/issues/{number}/comments?per_page=100"),
    ) {
        Ok(comments) => comments,
        Err(error) => {
            return (
                None,
                Some(format!("PR #{number} comments unreadable: {error}")),
            );
        }
    };
    let candidate_markers =
        newest_markers_for_pr(&comments, pr.fact.author.as_deref(), repo, number);
    let owner_events_needed = pr
        .fact
        .labels
        .iter()
        .any(|label| label.eq_ignore_ascii_case(OWNER_DECISION))
        && comments.iter().any(|comment| {
            body(comment)
                .lines()
                .any(|line| line.trim().to_ascii_lowercase().starts_with("repaired:"))
        });
    let events = if candidate_markers.is_empty() && !owner_events_needed {
        Vec::new()
    } else {
        match read_all(
            context,
            &format!("repos/{repo}/issues/{number}/events?per_page=100"),
        ) {
            Ok(events) => events,
            Err(error) => {
                return (
                    None,
                    Some(format!("PR #{number} label events unreadable: {error}")),
                );
            }
        }
    };
    let mut mutations = Vec::new();
    let mut errors = Vec::new();
    if owner_decision_flag(pr, &comments, &events) {
        mutations.push(format!("owner_decision_maybe_stale=#{number}"));
    }
    let current_markers: Vec<Group> = candidate_markers
        .into_iter()
        .filter(|group| marker_is_current(group, &pr.fact.labels, &events))
        .collect();
    let overlap = markers_overlap(&current_markers, &pr.fact.labels);
    if overlap {
        errors.push(format!(
            "PR #{number} has overlapping parked-on markers; leaving labels unchanged"
        ));
    }
    if !overlap {
        for group in current_markers {
            let verdict = judge(&group, &pr.fact.labels, &mut |reference| {
                read_ref(context, reference)
            });
            let (mutation, error) = match verdict {
                Verdict::Wait => (None, None),
                Verdict::NeedsLook { refs } => post_look(context, number, &refs, &comments),
                Verdict::Unpark {
                    labels,
                    refs,
                    all_prs,
                } => unpark_now(
                    context,
                    pr,
                    ledger,
                    &labels,
                    &unparked_comment(&refs, all_prs, &labels),
                ),
            };
            mutations.extend(mutation);
            errors.extend(error);
        }
    }
    (
        (!mutations.is_empty()).then(|| mutations.join(",")),
        (!errors.is_empty()).then(|| errors.join("; ")),
    )
}

#[cfg(test)]
mod tests;
