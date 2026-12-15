use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use serde_json::Value;

use super::{GitHubActions, PrReport, RepoObservation, StewardPullRequest};

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub(super) struct Row {
    draft: bool,
    merge_state: String,
    labels: Vec<String>,
    created_at: Option<String>,
    last_push_at: Option<String>,
    claims_read: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    live_claims: Option<Vec<Claim>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct Claim {
    owner: String,
    until: String,
}

fn comment_path(repo: &str, number: u64) -> String {
    format!("repos/{repo}/issues/{number}/comments")
}

pub(super) fn read_comments(
    actions: &GitHubActions,
    repo: &str,
    number: u64,
) -> Result<Vec<Value>, String> {
    actions
        .run_gh(&[
            "api".to_owned(),
            "--paginate".to_owned(),
            format!("{}?per_page=100", comment_path(repo, number)),
            "--jq".to_owned(),
            crate::head_approval::COMMENT_RECORD_JQ.to_owned(),
        ])
        .map_err(|error| error.to_string())
        .and_then(|raw| parse_comments(&raw))
}

fn parse_comments(raw: &str) -> Result<Vec<Value>, String> {
    raw.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).map_err(|error| error.to_string()))
        .collect()
}

fn time(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value).ok().map(Into::into)
}

fn iso_z(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

fn live_claims(mut records: Vec<Value>, now: DateTime<Utc>) -> Option<Vec<Claim>> {
    for record in &mut records {
        record.get("id")?.as_u64()?;
        record.get("body")?.as_str()?;
        record.get("association")?.as_str()?;
        record.get("login")?.as_str()?;
        record.get("type")?.as_str()?;
        let (posted, updated) = crate::head_approval::comment_edit_stamps(record).ok()??;
        record["edited"] = Value::Bool(posted != updated);
    }
    crate::work_claim::live_claims_in_records(&records, now)
        .into_iter()
        .map(|claim| {
            Some(Claim {
                owner: claim.owner,
                until: iso_z(crate::work_claim::claim_expiry(&claim.until)?),
            })
        })
        .collect()
}

/// The newest server event for the observed branch must still name its head.
fn last_push_at(activity: &[Value], pr: &StewardPullRequest, now: DateTime<Utc>) -> Option<String> {
    if pr.cross_repository != Some(false) || pr.head_branch.is_empty() {
        return None;
    }
    let head_ref = format!("refs/heads/{}", pr.head_branch);
    let mut events = activity
        .iter()
        .filter(|row| row.get("ref").and_then(Value::as_str) == Some(head_ref.as_str()));
    let latest = events.next()?;
    let at = time(latest.get("timestamp")?.as_str()?)?;
    if at > now
        || !latest
            .get("after")?
            .as_str()?
            .eq_ignore_ascii_case(&pr.head_sha)
        || !matches!(
            latest.get("activity_type")?.as_str()?,
            "push" | "force_push" | "branch_creation" | "pr_merge" | "merge_queue_merge"
        )
    {
        return None;
    }
    for event in events {
        let earlier = time(event.get("timestamp")?.as_str()?)?;
        if earlier > at
            || (earlier == at
                && (event.get("after") != latest.get("after")
                    || event.get("activity_type") != latest.get("activity_type")))
        {
            return None;
        }
    }
    Some(iso_z(at))
}

/// One activity page per repository. Older events leave the time unknown.
fn read_activity(actions: &GitHubActions, repo: &str) -> Result<Vec<Value>, String> {
    let raw = actions
        .run_gh(&[
            "api".to_owned(),
            format!("repos/{repo}/activity?per_page=100&direction=desc"),
        ])
        .map_err(|error| error.to_string())?;
    serde_json::from_str(&raw).map_err(|error| error.to_string())
}

pub(super) fn annotate(
    actions: &GitHubActions,
    observation: &RepoObservation,
    deadline: Option<Instant>,
    reports: &mut [PrReport],
) {
    if let Some(pass) = actions.gh_pass() {
        pass.set_phase("ownerless_facts");
    }
    let can_start =
        |rate_limited: bool| !rate_limited && !super::pass_budget::deadline_passed(deadline);
    let mut rate_limited = reports.iter().any(|report| {
        report
            .error
            .as_deref()
            .is_some_and(super::pass_budget::is_rate_limited)
    });
    let bounded = || {
        let limit = Instant::now() + Duration::from_secs(10);
        actions
            .clone()
            .with_absolute_deadline(deadline.map_or(limit, |end| end.min(limit)))
    };
    let activity = if can_start(rate_limited)
        && observation
            .prs
            .iter()
            .any(|pr| pr.fact.cross_repository == Some(false))
    {
        read_activity(&bounded(), &observation.repo)
            .map_err(|error| {
                rate_limited = super::pass_budget::is_rate_limited(&error);
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let now = Utc::now();
    for report in reports {
        let Some(observed) = observation
            .prs
            .iter()
            .find(|pr| pr.fact.number == report.number)
        else {
            continue;
        };
        let pr = &observed.fact;
        let same_head = report.head_sha.eq_ignore_ascii_case(&pr.head_sha);
        let mut row = Row {
            draft: pr.draft,
            merge_state: if same_head {
                pr.merge_state.to_ascii_uppercase()
            } else {
                "UNKNOWN".to_owned()
            },
            labels: pr.labels.clone(),
            created_at: pr.created_at.as_deref().and_then(time).map(iso_z),
            last_push_at: same_head
                .then(|| last_push_at(&activity, pr, now))
                .flatten(),
            ..Row::default()
        };
        let deferred = super::pass_budget::is_deferred(report);
        // The REST list can omit mergeable_state for a draft. Resolve it only
        // for reporting, after the steward has made its decisions.
        if same_head
            && pr.draft
            && row.merge_state == "UNKNOWN"
            && crate::merge_steward::is_full_sha(&pr.head_sha)
            && !deferred
            && can_start(rate_limited)
        {
            match super::observation::rest_merge_state(
                &bounded(),
                &observation.repo,
                pr.number,
                &pr.head_sha,
            ) {
                Ok(Some(state)) => row.merge_state = state,
                Err(error) => rate_limited |= super::pass_budget::is_rate_limited(&error),
                Ok(None) => {}
            }
        }
        let routine_read = !pr.draft || row.merge_state == "DIRTY";
        if same_head {
            let path = comment_path(&observation.repo, pr.number);
            let cached = actions
                .gh_pass()
                .and_then(|pass| pass.observed_comments(&path));
            let records = match cached {
                Some(raw) => Some(raw.and_then(|raw| parse_comments(&raw))),
                None if routine_read && !deferred && can_start(rate_limited) => {
                    Some(read_comments(&bounded(), &observation.repo, pr.number))
                }
                None => None,
            };
            match records {
                Some(Ok(records)) => row.live_claims = live_claims(records, now),
                Some(Err(error)) => rate_limited |= super::pass_budget::is_rate_limited(&error),
                None => {}
            }
            row.claims_read = row.live_claims.is_some();
        }
        report.blocked.ownerless = row;
    }
}
