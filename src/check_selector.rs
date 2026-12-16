//! One reader for "which check run decides this context on this commit".
//!
//! A commit can carry check runs from several workflow events. A merge
//! group's head becomes the base tip once the group merges, and a later
//! `push` run on that same commit posts a second check run under the same
//! name. That run judges the base, not the group. A pull request head can
//! likewise carry a `push` run from a branch push next to its `pull_request`
//! run. Reading a commit's check runs by SHA alone lets whichever event ran
//! last speak for all of them.
//!
//! So every reader that judges a commit's checks for one event goes through
//! [`select_checks`], or, for one required context, reads that context's
//! runs by name ([`commit_check_runs_named`]) and attributes them the same
//! way. Check runs are always read with `filter=all`
//! ([`CHECK_RUN_FILTER`]): every candidate, not only the latest per name.
//!
//! A [`select_checks`] read:
//!
//! 1. It lists the commit's workflow runs for that one event
//!    (`actions/runs?head_sha=<sha>&event=<event>`), page by page, and keeps
//!    their check-suite ids.
//! 2. It lists the commit's check runs page by page, up to
//!    [`MAX_CHECK_RUN_PAGES`].
//! 3. It sorts each check run into one of three sets ([`attribute`]): owned
//!    (a GitHub Actions run inside one of the event's suites, or a run from
//!    another integration, which has no workflow event to tell apart),
//!    foreign (a GitHub Actions run in another event's suite), or
//!    unattributed (an Actions run without a suite id, or a run whose
//!    integration cannot be read).
//!
//! [`SelectedChecks::newest`] then returns, per context and optional app, the
//! newest owned check run: the largest check-run id, by the one recency rule
//! ([`crate::merge_steward::cmp_id_then_time`]). A cancelled duplicate does
//! not hide a later success, and a re-run supersedes its first attempt.
//!
//! Every read fails closed: an unreadable page, a page without its array or
//! `total_count`, a listing that ends short of its count, or a listing past
//! the page cap is an error, never a partial answer, and so is a listing that
//! moved between pages (a changed `total_count` or a repeated row id), a
//! row without a numeric id, more rows than `total_count`, a by-name listing
//! with a row of another name, or a run of the event without a
//! `check_suite_id`. What an empty suite set, an
//! unattributed row or a foreign row means is the caller's decision, because
//! it differs: the poison reader treats an empty suite set as unread and the
//! others as "no verdict"; the stall reader, whose "absent" can dequeue,
//! treats an empty suite set or an unattributed row named for a required
//! context as unread and a foreign row as present.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::validation_signals::GhReader;

/// Workflow runs read per page of one commit's listing.
pub const RUN_PAGE: u32 = 100;
/// Pages of one commit's workflow runs read before the read is called
/// incomplete.
pub const MAX_RUN_PAGES: u32 = 5;
/// Check runs read per page of one commit's listing.
pub const CHECK_RUN_PAGE: u32 = 100;
/// Pages of one commit's check runs read before the read is called
/// incomplete. A merged head carries its push and default-branch runs too
/// (175 rows on a Vellum tip, 144 on a Pulp one), and its group's own runs
/// are the oldest, so the first page alone can miss them. A Pulp tip carried
/// 452 on 2026-12-16, so the cap leaves room for twice that.
pub const MAX_CHECK_RUN_PAGES: u32 = 10;
/// GitHub's check-run `filter`. Its default, `latest`, keeps only the most
/// recent run of each name, so a later `push` run on a merged group's head
/// would hide the group's own run of the same name. Every candidate is read
/// and [`attribute`] decides which event owns it.
pub const CHECK_RUN_FILTER: &str = "all";
/// GitHub Actions' integration id: its check runs belong to a workflow run,
/// which has an event.
pub const ACTIONS_APP_ID: u64 = crate::reviewer_receipt::SHARED_ACTIONS_APP_ID;

/// The workflow event whose runs may speak for a commit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckEvent {
    /// A pull request head's own runs.
    PullRequest,
    /// The base branch tip's own runs.
    Push,
    /// A merge group head's own runs.
    MergeGroup,
}

impl CheckEvent {
    /// GitHub's name for the event.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PullRequest => "pull_request",
            Self::Push => "push",
            Self::MergeGroup => "merge_group",
        }
    }
}

/// The workflow runs of one event on one commit.
#[derive(Clone, Debug, Default)]
pub struct EventRuns {
    /// Each run, as GitHub returned it, re-checked for commit and event.
    pub runs: Vec<Value>,
    /// The check suites of those runs.
    pub suites: BTreeSet<u64>,
}

/// Where a check run belongs relative to one event's suites.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Attribution {
    /// The event's own run, or another integration's run.
    Owned,
    /// A GitHub Actions run from another event's suite.
    Foreign,
    /// An Actions run without a suite id, or a run with no readable
    /// integration: it cannot be placed.
    Unattributed,
}

/// A commit's check runs, sorted by whether `event` owns them.
#[derive(Clone, Debug)]
pub struct SelectedChecks {
    /// The event the selection was made for.
    pub event: CheckEvent,
    /// The event's workflow runs and suites.
    pub event_runs: EventRuns,
    /// Check runs the event owns.
    pub owned: Vec<Value>,
    /// Check runs that could not be placed.
    pub unattributed: Vec<Value>,
    /// GitHub Actions check runs from another event's suite. They are no
    /// verdict for the event, but GitHub's required-check rule matches by
    /// commit, context and app, not by event, so a reader that must not read
    /// absence (a stall detector) still sees them here.
    pub foreign: Vec<Value>,
}

impl SelectedChecks {
    /// The newest owned check run named `context`, restricted to `app_id`
    /// when given.
    #[must_use]
    pub fn newest(&self, context: &str, app_id: Option<u64>) -> Option<&Value> {
        newest(&self.owned, context, app_id)
    }

    /// Whether an unattributed check run is named `context` (from `app_id`
    /// when given). A reader that must not read absence from a row it could
    /// not place uses this to refuse the reading.
    #[must_use]
    pub fn unattributed_named(&self, context: &str, app_id: Option<u64>) -> bool {
        self.unattributed
            .iter()
            .any(|run| named(run, context, app_id))
    }
}

fn read_json(gh: &GhReader<'_>, path: &str) -> Result<Value, String> {
    let raw = gh(&["api".to_owned(), path.to_owned()])?;
    serde_json::from_str(&raw).map_err(|error| format!("malformed JSON from `{path}`: {error}"))
}

/// Read every row of a paged listing whose rows sit under `key`, at most
/// `max_pages` pages, page `n` at `path_of(n)`. Every page must carry the
/// array and a numeric `total_count`; a listing that ends short of its count
/// or passes the cap is an error.
fn read_all(
    gh: &GhReader<'_>,
    path_of: &dyn Fn(u32) -> String,
    key: &str,
    max_pages: u32,
    per_page: u32,
    what: &str,
) -> Result<Vec<Value>, String> {
    let mut rows: Vec<Value> = Vec::new();
    let mut ids: BTreeSet<u64> = BTreeSet::new();
    let mut first_total: Option<u64> = None;
    for page in 1..=max_pages {
        let body = read_json(gh, &path_of(page))?;
        let listed = body
            .get(key)
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{what} page {page} had no {key} array"))?;
        let total = body.get("total_count").and_then(Value::as_u64).ok_or_else(|| {
            format!(
                "{what} page {page} had no numeric total_count; refusing a reading that cannot be shown complete"
            )
        })?;
        // The listing moved under the read (a row was created or removed
        // between pages): rows shifted across the page boundary, so the
        // reading may repeat one row and miss another.
        if *first_total.get_or_insert(total) != total {
            return Err(format!(
                "{what} changed between pages (total_count {} then {total}); refusing a shifted reading",
                first_total.unwrap_or(total)
            ));
        }
        // A check-run row must carry its id: one without cannot be checked
        // for repeats, so the listing cannot be shown complete. (A workflow
        // run's identity is its check suite, which `event_runs` requires.)
        for row in listed {
            let Some(id) = row.get("id").and_then(Value::as_u64) else {
                if key == "check_runs" {
                    return Err(format!(
                        "{what} page {page} had a row without a numeric id; refusing an unreadable listing"
                    ));
                }
                continue;
            };
            if !ids.insert(id) {
                return Err(format!(
                    "{what} page {page} repeated row {id}; refusing a shifted reading"
                ));
            }
        }
        if listed.is_empty() && (rows.len() as u64) < total {
            return Err(format!(
                "{what} ended at {} of {total} rows; refusing a partial reading",
                rows.len()
            ));
        }
        rows.extend(listed.iter().cloned());
        if rows.len() as u64 > total {
            return Err(format!(
                "{what} listed {} rows against a total_count of {total}; refusing an inconsistent listing",
                rows.len()
            ));
        }
        if rows.len() as u64 == total {
            return Ok(rows);
        }
    }
    Err(format!(
        "more than {} {what}; refusing a partial reading",
        u64::from(max_pages) * u64::from(per_page)
    ))
}

pub(crate) fn workflow_is_active_on(sha: &str, head: &str, status: &str) -> bool {
    head.eq_ignore_ascii_case(sha) && !status.eq_ignore_ascii_case("completed")
}

/// Read workflow runs on this commit across all events.
pub(crate) fn workflow_runs_on_head(
    gh: &GhReader<'_>,
    repo: &str,
    sha: &str,
) -> Result<Vec<Value>, String> {
    let path = format!("repos/{repo}/actions/runs?head_sha={sha}&per_page={RUN_PAGE}");
    let rows = read_all(
        gh,
        &|page| {
            if page == 1 {
                path.clone()
            } else {
                format!("{path}&page={page}")
            }
        },
        "workflow_runs",
        MAX_RUN_PAGES,
        RUN_PAGE,
        &format!("workflow runs of {sha}"),
    )?;
    let mut exact = Vec::new();
    for row in rows {
        let head = row
            .get("head_sha")
            .and_then(Value::as_str)
            .filter(|head| crate::object_id::is_full_object_id(&head.to_ascii_lowercase()))
            .ok_or_else(|| "workflow run has an unreadable head SHA".to_owned())?;
        if head.eq_ignore_ascii_case(sha) {
            if !row["event"].as_str().is_some_and(|event| {
                !event.is_empty()
                    && event
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
            }) {
                return Err("workflow run has an unreadable event".to_owned());
            }
            exact.push(row);
        }
    }
    Ok(exact)
}

/// The workflow runs of `event` on `sha`, with their check suites.
///
/// GitHub's filters are re-checked, so another commit's or another event's
/// run never speaks for this one. No run at all is not an error here: the
/// caller decides whether a commit without the event's runs is unread or
/// merely not started.
///
/// # Errors
///
/// Any unreadable or incomplete page, or a kept run without a `check_suite_id`.
pub fn event_runs(
    gh: &GhReader<'_>,
    repo: &str,
    sha: &str,
    event: CheckEvent,
) -> Result<EventRuns, String> {
    let path = format!(
        "repos/{repo}/actions/runs?head_sha={sha}&event={}&per_page={RUN_PAGE}",
        event.as_str()
    );
    // Page 1 keeps the bare path, so a cache key or canned reply for the
    // single-page read stays valid.
    let path_of = |page: u32| {
        if page == 1 {
            path.clone()
        } else {
            format!("{path}&page={page}")
        }
    };
    let what = format!("{} workflow runs of {sha}", event.as_str());
    let rows = read_all(
        gh,
        &path_of,
        "workflow_runs",
        MAX_RUN_PAGES,
        RUN_PAGE,
        &what,
    )?;
    let mut out = EventRuns::default();
    for run in rows {
        let ours = run
            .get("head_sha")
            .and_then(Value::as_str)
            .is_some_and(|head| head.eq_ignore_ascii_case(sha))
            && run.get("event").and_then(Value::as_str) == Some(event.as_str());
        if !ours {
            continue;
        }
        // A run of the event whose suite cannot be read would turn its own
        // check runs into another event's: refuse the reading instead.
        let suite = run
            .get("check_suite_id")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                format!(
                    "a {} workflow run on {sha} has no check_suite_id; refusing to read its check runs as another event's",
                    event.as_str()
                )
            })?;
        out.suites.insert(suite);
        out.runs.push(run);
    }
    Ok(out)
}

/// Every check run on `sha`, newest first as GitHub lists them.
///
/// # Errors
///
/// Any unreadable or incomplete page, or more than [`MAX_CHECK_RUN_PAGES`]
/// pages.
pub fn commit_check_runs(gh: &GhReader<'_>, repo: &str, sha: &str) -> Result<Vec<Value>, String> {
    let path_of = |page: u32| {
        format!(
            "repos/{repo}/commits/{sha}/check-runs?per_page={CHECK_RUN_PAGE}&page={page}&filter={CHECK_RUN_FILTER}"
        )
    };
    read_all(
        gh,
        &path_of,
        "check_runs",
        MAX_CHECK_RUN_PAGES,
        CHECK_RUN_PAGE,
        &format!("check runs of {sha}"),
    )
}

/// The check runs on `sha` named `name`, newest first as GitHub lists them.
///
/// A listing filtered by name moves only when a run of that name is created
/// or removed, so runs of other names added during the read (a busy base tip
/// gains them all the time) cannot shift it.
///
/// # Errors
///
/// As [`commit_check_runs`].
pub fn commit_check_runs_named(
    gh: &GhReader<'_>,
    repo: &str,
    sha: &str,
    name: &str,
) -> Result<Vec<Value>, String> {
    let encoded = crate::pr::url_encode(name);
    let path_of = |page: u32| {
        format!(
            "repos/{repo}/commits/{sha}/check-runs?check_name={encoded}&per_page={CHECK_RUN_PAGE}&page={page}&filter={CHECK_RUN_FILTER}"
        )
    };
    let rows = read_all(
        gh,
        &path_of,
        "check_runs",
        MAX_CHECK_RUN_PAGES,
        CHECK_RUN_PAGE,
        &format!("check runs named {name} of {sha}"),
    )?;
    // GitHub's filter is re-checked. Every counted row must be the asked-for
    // name: a row of another name, or without one, means the listing is not
    // what was asked, and dropping it would count it toward completeness
    // while hiding it, so the whole reading is refused.
    if let Some(row) = rows
        .iter()
        .find(|row| row.get("name").and_then(Value::as_str) != Some(name))
    {
        return Err(format!(
            "check runs named {name} of {sha} listed a row named {}; refusing an inconsistent listing",
            row.get("name")
                .map_or_else(|| "nothing".to_owned(), Value::to_string)
        ));
    }
    Ok(rows)
}

/// Place one check run relative to an event's `suites`. A GitHub Actions run
/// must sit in one of them. Another integration's check run has no workflow
/// event to tell one event's run from another's, so it counts as owned.
#[must_use]
pub fn attribute(run: &Value, suites: &BTreeSet<u64>) -> Attribution {
    let app_id = run.pointer("/app/id").and_then(Value::as_u64);
    let slug = run.pointer("/app/slug").and_then(Value::as_str);
    let actions = app_id == Some(ACTIONS_APP_ID) || slug == Some("github-actions");
    if actions {
        return match run.pointer("/check_suite/id").and_then(Value::as_u64) {
            Some(suite) if suites.contains(&suite) => Attribution::Owned,
            Some(_) => Attribution::Foreign,
            None => Attribution::Unattributed,
        };
    }
    if app_id.is_some() || slug.is_some() {
        Attribution::Owned
    } else {
        Attribution::Unattributed
    }
}

fn named(run: &Value, context: &str, app_id: Option<u64>) -> bool {
    run.get("name").and_then(Value::as_str) == Some(context)
        && app_id.is_none_or(|want| run.pointer("/app/id").and_then(Value::as_u64) == Some(want))
}

fn started(run: &Value) -> Option<DateTime<Utc>> {
    ["started_at", "completed_at"].iter().find_map(|key| {
        run.get(*key)
            .and_then(Value::as_str)
            .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
            .map(|at| at.with_timezone(&Utc))
    })
}

/// The newest of `runs` named `context` (from `app_id` when given): the
/// largest check-run id, else the latest start, by
/// [`crate::merge_steward::cmp_id_then_time`]. On a tie the first listed
/// stays, which on GitHub's newest-first listing is the newer row.
#[must_use]
pub fn newest<'a>(runs: &'a [Value], context: &str, app_id: Option<u64>) -> Option<&'a Value> {
    runs.iter()
        .filter(|run| named(run, context, app_id))
        .fold(None, |best: Option<&Value>, run| match best {
            Some(best)
                if crate::merge_steward::cmp_id_then_time(
                    run.get("id").and_then(Value::as_u64),
                    best.get("id").and_then(Value::as_u64),
                    &started(run),
                    &started(best),
                ) != Ordering::Greater =>
            {
                Some(best)
            }
            _ => Some(run),
        })
}

/// The check runs on `sha` that `event`'s own workflow runs posted, sorted
/// from those it did not.
///
/// # Errors
///
/// Any unreadable or incomplete read of the workflow runs or check runs.
pub fn select_checks(
    gh: &GhReader<'_>,
    repo: &str,
    sha: &str,
    event: CheckEvent,
) -> Result<SelectedChecks, String> {
    let event_runs = event_runs(gh, repo, sha, event)?;
    let rows = commit_check_runs(gh, repo, sha)?;
    let mut owned = Vec::new();
    let mut unattributed = Vec::new();
    let mut foreign = Vec::new();
    for run in rows {
        match attribute(&run, &event_runs.suites) {
            Attribution::Owned => owned.push(run),
            Attribution::Unattributed => unattributed.push(run),
            Attribution::Foreign => foreign.push(run),
        }
    }
    Ok(SelectedChecks {
        event,
        event_runs,
        owned,
        unattributed,
        foreign,
    })
}

/// [`select_checks`] over only the check runs named in `names`: one filtered
/// listing per distinct name instead of the commit's whole listing. A reader
/// that judges only those contexts uses it, so unrelated check runs added
/// while it reads neither shift the reading nor count against the page cap.
/// A listing of one of `names` that moves under the read still fails closed.
///
/// # Errors
///
/// Any unreadable or incomplete read of the workflow runs or a named listing.
pub fn select_checks_named(
    gh: &GhReader<'_>,
    repo: &str,
    sha: &str,
    event: CheckEvent,
    names: &[&str],
) -> Result<SelectedChecks, String> {
    let event_runs = event_runs(gh, repo, sha, event)?;
    let mut owned = Vec::new();
    let mut unattributed = Vec::new();
    let mut foreign = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for name in names {
        if !seen.insert(name) {
            continue;
        }
        for run in commit_check_runs_named(gh, repo, sha, name)? {
            match attribute(&run, &event_runs.suites) {
                Attribution::Owned => owned.push(run),
                Attribution::Unattributed => unattributed.push(run),
                Attribution::Foreign => foreign.push(run),
            }
        }
    }
    Ok(SelectedChecks {
        event,
        event_runs,
        owned,
        unattributed,
        foreign,
    })
}

#[cfg(test)]
mod tests;
