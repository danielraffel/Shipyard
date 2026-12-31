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
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_head: Option<crate::work_claim::PendingHead>,
    /// Whether the comments were read, so an empty `unruled_tiebreaks` means none and not unknown.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    tiebreaks_read: bool,
    /// TIEBREAK-REQUESTs no adversary ruling has answered, oldest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unruled_tiebreaks: Vec<Tiebreak>,
}

impl Row {
    fn apply(self, report: &mut PrReport, now: DateTime<Utc>) {
        if let Some(pending) = &self.pending_head
            && super::next_action::pending_repair_blocker(&report.blocked)
        {
            report.blocked.next_action = Some(super::next_action::pending_repair_action(
                pending,
                report.number,
                now,
            ));
        }
        report.blocked.ownerless = self;
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct Tiebreak {
    pub(super) ids: Vec<String>,
    pub(super) posted_at: String,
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

const FLEET_BOT: &str = "shipyard-local[bot]";
const ADVERSARY_SIGNER: &str = "infra-review2";

fn fleet_bot(record: &Value) -> bool {
    record.get("login").and_then(Value::as_str) == Some(FLEET_BOT)
        && record.get("type").and_then(Value::as_str) == Some("Bot")
}

/// The adversary's recorded rulings, by comment id: the ledger send-review-verdicts.py appends to
/// right after it posts one (`FLEET_PASS_ADVERSARY_LEDGER`, default under the steward's
/// pass-runner state). A ruling comment alone proves nothing: a bot's comment keeps its identity
/// through an edit and its text can carry any session string. An unreadable ledger is empty, so an
/// unrecorded ruling closes nothing and the alert stays.
#[derive(Clone, Debug, Default)]
pub(super) struct Ledger(std::collections::HashMap<u64, LedgerRow>);

#[derive(Clone, Debug)]
struct LedgerRow {
    reference: String,
    head: String,
    ruling: String,
    session: String,
}

impl Ledger {
    pub(super) fn read() -> Self {
        let path = std::env::var_os("FLEET_PASS_ADVERSARY_LEDGER")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| {
                    std::path::PathBuf::from(home)
                        .join(".local/share/shipyard-steward/pass-runner/adversary-rulings.jsonl")
                })
            });
        let Some(path) = path.filter(|path| path != std::path::Path::new("off")) else {
            return Self::default();
        };
        Self::parse(&std::fs::read_to_string(path).unwrap_or_default())
    }

    pub(super) fn parse(text: &str) -> Self {
        let mut rows = std::collections::HashMap::new();
        for line in text.lines() {
            let Ok(row) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let field = |name: &str| row.get(name).and_then(Value::as_str).map(str::to_owned);
            if let (Some(id), Some(reference), Some(head), Some(ruling), Some(session)) = (
                row.get("id").and_then(Value::as_u64),
                field("ref"),
                field("head"),
                field("ruling"),
                field("session"),
            ) {
                rows.insert(
                    id,
                    LedgerRow {
                        reference,
                        head,
                        ruling,
                        session,
                    },
                );
            }
        }
        Self(rows)
    }

    #[cfg(test)]
    pub(super) fn with(id: u64, reference: &str, head: &str, ruling: &str) -> Self {
        let mut rows = std::collections::HashMap::new();
        rows.insert(
            id,
            LedgerRow {
                reference: reference.to_owned(),
                head: head.to_owned(),
                ruling: ruling.to_owned(),
                session: "fleet-pass-reviewer-adversarial-m3-1".to_owned(),
            },
        );
        Self(rows)
    }
}

fn is_full_sha(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The record lines of a comment: every line of its own, outside code fences and quotes.
fn record_lines(body: &str) -> Vec<&str> {
    let mut fenced = false;
    let mut lines = Vec::new();
    for line in body.lines() {
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
        } else if !fenced {
            lines.push(line);
        }
    }
    lines
}

/// `TIEBREAK-REQUEST: <ids> | <40-hex head> | ...` lines, every one in the comment, as (ids, head).
fn request_records(body: &str) -> Vec<(Vec<String>, String)> {
    static IDS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = IDS.get_or_init(|| regex::Regex::new(r"\d+-r\d+-f\d+").expect("finding id pattern"));
    record_lines(body)
        .into_iter()
        .filter_map(|line| line.strip_prefix("TIEBREAK-REQUEST:"))
        .filter_map(|rest| {
            let mut parts = rest.split('|');
            let ids_text = parts.next()?;
            let head = parts.next()?.trim().to_owned();
            if !is_full_sha(&head) {
                return None;
            }
            let mut ids: Vec<String> = Vec::new();
            for found in re.find_iter(ids_text) {
                if !ids.iter().any(|id| id == found.as_str()) {
                    ids.push(found.as_str().to_owned());
                }
            }
            (!ids.is_empty()).then_some((ids, head))
        })
        .collect()
}

/// A ruling comment's `(id, head, disposition)`: first line `Tiebreak ruling: <id> | <head> |
/// <fixed|dispute upheld|unfixed>`, and exactly one reviewer line, naming the adversary.
fn ruling_record(body: &str) -> Option<(String, String, String)> {
    let first = body.trim_start().lines().next()?;
    let mut parts = first.strip_prefix("Tiebreak ruling: ")?.split(" | ");
    let (id, head, disposition) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some()
        || !is_full_sha(head)
        || !matches!(disposition, "fixed" | "dispute upheld" | "unfixed")
    {
        return None;
    }
    let signers: Vec<&str> = body
        .lines()
        .filter_map(|line| line.strip_prefix("reviewer: "))
        .map(str::trim)
        .collect();
    (signers == [ADVERSARY_SIGNER])
        .then(|| (id.to_owned(), head.to_owned(), disposition.to_owned()))
}

/// TIEBREAK-REQUESTs at the PR's current head that no recorded adversary ruling has answered.
/// Either the reviewer or the repair lane posts a request; an edited comment keeps its bot identity
/// and counts for nothing here, in either direction. A ruling closes an id only for the request's
/// own head and only with a ledger row for that comment, PR, head and disposition from an adversary
/// session. A request for an older head is stale (the head moved), and nothing carries forward.
/// Mirrors `open_tiebreaks` in the fleet-pass `must-review.py`, which hands the open ones to the
/// adversary, so the queue and this census agree on what is open.
pub(super) fn unruled_tiebreaks(
    records: &[Value],
    repo: &str,
    number: u64,
    head_sha: &str,
    ledger: &Ledger,
) -> Vec<Tiebreak> {
    let reference = format!("{repo}#{number}");
    let mut order: Vec<(DateTime<Utc>, &Value)> = records
        .iter()
        .filter(|record| !crate::head_approval::comment_edited(record))
        .filter_map(|record| {
            let (posted, _) = crate::head_approval::comment_edit_stamps(record).ok()??;
            Some((posted, record))
        })
        .collect();
    order.sort_by_key(|(posted, _)| *posted);
    let mut open: Vec<Tiebreak> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for (index, (posted, record)) in order.iter().enumerate() {
        if !fleet_bot(record) {
            continue;
        }
        let body = record
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or_default();
        for (named, head) in request_records(body) {
            if !head.eq_ignore_ascii_case(head_sha) {
                continue;
            }
            let mut ruled: Vec<String> = Vec::new();
            for (later_at, later) in &order[index + 1..] {
                let (Some(id), true) = (later.get("id").and_then(Value::as_u64), fleet_bot(later))
                else {
                    continue;
                };
                let later_body = later
                    .get("body")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let Some((ruled_id, ruled_head, disposition)) = ruling_record(later_body) else {
                    continue;
                };
                let recorded = ledger.0.get(&id).is_some_and(|row| {
                    row.reference == reference
                        && row.head == ruled_head
                        && row.ruling == format!("TIEBREAK:{ruled_id}:{disposition}")
                        && row.session.starts_with("fleet-pass-reviewer-adversarial-")
                });
                if later_at >= posted && ruled_head == head && recorded && named.contains(&ruled_id)
                {
                    ruled.push(ruled_id);
                }
            }
            let ids: Vec<String> = named
                .into_iter()
                .filter(|id| !ruled.contains(id) && !seen.contains(id))
                .collect();
            seen.extend(ids.iter().cloned());
            if !ids.is_empty() {
                open.push(Tiebreak {
                    ids,
                    posted_at: iso_z(*posted),
                });
            }
        }
    }
    open
}

/// Fold one PR's comments into its row: the unruled tiebreaks at its head and its live claims.
fn read_comments_into(
    row: &mut Row,
    records: Vec<Value>,
    (repo, pr): (&str, &StewardPullRequest),
    ledger: &Ledger,
    now: DateTime<Utc>,
) {
    row.unruled_tiebreaks = unruled_tiebreaks(&records, repo, pr.number, &pr.head_sha, ledger);
    row.tiebreaks_read = true;
    let Some(claims) = held_claims(records) else {
        return;
    };
    row.pending_head = crate::work_claim::pending_head(&claims, &pr.head_sha, now);
    row.live_claims = claims
        .into_iter()
        .filter(|claim| claim.live_at(now, None))
        .filter(|claim| {
            claim
                .pending_head
                .as_ref()
                .is_none_or(|head| !head.eq_ignore_ascii_case(&pr.head_sha))
        })
        .map(|claim| {
            Some(Claim {
                owner: claim.owner,
                until: iso_z(crate::work_claim::claim_expiry(&claim.until)?),
            })
        })
        .collect();
}

fn time(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value).ok().map(Into::into)
}

fn iso_z(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

fn held_claims(mut records: Vec<Value>) -> Option<Vec<crate::work_claim::HeldClaim>> {
    for record in &mut records {
        record.get("id")?.as_u64()?;
        record.get("body")?.as_str()?;
        record.get("association")?.as_str()?;
        record.get("login")?.as_str()?;
        record.get("type")?.as_str()?;
        let (posted, updated) = crate::head_approval::comment_edit_stamps(record).ok()??;
        record["edited"] = Value::Bool(posted != updated);
    }
    Some(crate::work_claim::held_claims_in_records(&records))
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
    let ledger = Ledger::read();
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
                Some(Ok(records)) => {
                    read_comments_into(&mut row, records, (&observation.repo, pr), &ledger, now);
                }
                Some(Err(error)) => rate_limited |= super::pass_budget::is_rate_limited(&error),
                None => {}
            }
            row.claims_read = row.live_claims.is_some();
        }
        row.apply(report, now);
    }
}
