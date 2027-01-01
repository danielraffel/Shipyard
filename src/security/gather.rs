//! Read one repository's sources.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::transport::GitHubRead;
use super::{CodeAlert, RepoReport, RuleGroup, Source, clean};

/// Bounds and clock of one pass.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Reference time for ages.
    pub now: DateTime<Utc>,
    /// Pages of 100 read per alert list.
    pub max_alert_pages: usize,
}

/// The records of a paginated list, and why it was cut short if it was.
struct Listing {
    records: Vec<Value>,
    incomplete: Option<String>,
}

/// Follow `Link: next` from `path` until the last page or `max_pages`. An
/// error means nothing was read.
fn list(github: &dyn GitHubRead, path: String, max_pages: usize) -> Result<Listing, String> {
    let mut records = Vec::new();
    let mut next = Some(path);
    let mut pages = 0;
    while let Some(path) = next.take() {
        if pages >= max_pages {
            return Ok(Listing {
                records,
                incomplete: Some(format!(
                    "page limit reached after {pages} pages; more records exist"
                )),
            });
        }
        let answer = github
            .get(&path)
            .map_err(|error| error.to_string())
            .and_then(|page| {
                serde_json::from_str::<Vec<Value>>(&page.body)
                    .map(|batch| (batch, page.next))
                    .map_err(|error| format!("response is not a JSON list: {error}"))
            });
        match answer {
            Ok((batch, link)) => {
                records.extend(batch);
                next = link;
                pages += 1;
            }
            Err(error) if pages == 0 => return Err(error),
            Err(error) => {
                return Ok(Listing {
                    records,
                    incomplete: Some(format!("stopped after {pages} pages: {error}")),
                });
            }
        }
    }
    Ok(Listing {
        records,
        incomplete: None,
    })
}

fn text(value: &Value, pointer: &str) -> String {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(clean)
        .unwrap_or_default()
}

/// Add the count of records that could not be understood to `incomplete`.
fn with_unreadable(incomplete: Option<String>, unreadable: usize) -> Option<String> {
    if unreadable == 0 {
        return incomplete;
    }
    let note = format!("{unreadable} records could not be understood");
    Some(incomplete.map_or_else(|| note.clone(), |reason| format!("{reason}; {note}")))
}

fn code_scanning(github: &dyn GitHubRead, repo: &str, options: &Options) -> Source<RuleGroup> {
    let path = format!("repos/{repo}/code-scanning/alerts?state=open&per_page=100");
    let listing = match list(github, path, options.max_alert_pages) {
        Ok(listing) => listing,
        Err(error) => return Source::unavailable(error),
    };
    let mut unreadable = 0;
    let mut groups: BTreeMap<(String, String), RuleGroup> = BTreeMap::new();
    for record in &listing.records {
        let Some(number) = record.get("number").and_then(Value::as_u64) else {
            unreadable += 1;
            continue;
        };
        let tool = text(record, "/tool/name");
        let rule = text(record, "/rule/id");
        let security = text(record, "/rule/security_severity_level");
        let severity = if security.is_empty() {
            text(record, "/rule/severity")
        } else {
            security
        };
        let path = text(record, "/most_recent_instance/location/path");
        let line = record
            .pointer("/most_recent_instance/location/start_line")
            .and_then(Value::as_u64);
        let created = DateTime::parse_from_rfc3339(&text(record, "/created_at")).ok();
        groups
            .entry((tool.clone(), rule.clone()))
            .or_insert_with(|| RuleGroup {
                tool,
                rule,
                severity,
                alerts: Vec::new(),
            })
            .alerts
            .push(CodeAlert {
                number,
                path: line.map_or_else(|| path.clone(), |line| format!("{path}:{line}")),
                age_days: created
                    .map(|created| (options.now - created.with_timezone(&Utc)).num_days()),
                url: text(record, "/html_url"),
            });
    }
    Source::read(
        groups.into_values().collect(),
        with_unreadable(listing.incomplete, unreadable),
    )
}

/// Read every covered source of `repo`.
pub fn repository(github: &dyn GitHubRead, repo: &str, options: &Options) -> RepoReport {
    RepoReport {
        repo: repo.to_owned(),
        code_scanning: code_scanning(github, repo, options),
    }
}
