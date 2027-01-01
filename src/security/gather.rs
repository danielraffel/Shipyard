//! Read one repository's sources.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde_json::Value;

use super::transport::GitHubRead;
use super::{CodeAlert, DependabotAlert, RepoReport, RuleGroup, Source, clean, scans};
use crate::required_check_policy::encode_path_segment;

/// Bounds and clock of one pass.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Reference time for ages.
    pub now: DateTime<Utc>,
    /// Age past which a scan configuration is stale.
    pub stale_days: u32,
    /// Pages of 100 read per alert list.
    pub max_alert_pages: usize,
    /// Days of analysis history to cover; longer than `stale_days`.
    pub history_days: u32,
    /// Pages of 100 read of analysis history at most.
    pub max_analysis_pages: usize,
}

/// The records of a paginated list, and why it was cut short if it was.
struct Listing {
    records: Vec<Value>,
    incomplete: Option<String>,
    /// `enough` ended the read while more pages existed.
    stopped: bool,
}

/// Follow `Link: next` from `path` until the last page, `max_pages`, or a page
/// that satisfies `enough`. An error means nothing was read.
fn list(
    github: &dyn GitHubRead,
    path: String,
    max_pages: usize,
    enough: &dyn Fn(&[Value]) -> bool,
) -> Result<Listing, String> {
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
                stopped: false,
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
                let done = enough(&batch);
                records.extend(batch);
                next = link;
                pages += 1;
                if done && next.is_some() {
                    return Ok(Listing {
                        records,
                        incomplete: None,
                        stopped: true,
                    });
                }
            }
            Err(error) if pages == 0 => return Err(error),
            Err(error) => {
                return Ok(Listing {
                    records,
                    incomplete: Some(format!("stopped after {pages} pages: {error}")),
                    stopped: false,
                });
            }
        }
    }
    Ok(Listing {
        records,
        incomplete: None,
        stopped: false,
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

fn dependabot(github: &dyn GitHubRead, repo: &str, options: &Options) -> Source<DependabotAlert> {
    let path = format!("repos/{repo}/dependabot/alerts?state=open&per_page=100");
    let listing = match list(github, path, options.max_alert_pages, &|_| false) {
        Ok(listing) => listing,
        Err(error) => return Source::unavailable(error),
    };
    let mut unreadable = 0;
    let alerts = listing
        .records
        .iter()
        .filter_map(|record| {
            let Some(number) = record.get("number").and_then(Value::as_u64) else {
                unreadable += 1;
                return None;
            };
            Some(DependabotAlert {
                number,
                package: text(record, "/dependency/package/name"),
                manifest: text(record, "/dependency/manifest_path"),
                severity: text(record, "/security_advisory/severity"),
                first_patched_version: Some(text(
                    record,
                    "/security_vulnerability/first_patched_version/identifier",
                ))
                .filter(|version| !version.is_empty()),
                url: text(record, "/html_url"),
            })
        })
        .collect();
    Source::read(alerts, with_unreadable(listing.incomplete, unreadable))
}

fn code_scanning(github: &dyn GitHubRead, repo: &str, options: &Options) -> Source<RuleGroup> {
    let path = format!("repos/{repo}/code-scanning/alerts?state=open&per_page=100");
    let listing = match list(github, path, options.max_alert_pages, &|_| false) {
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

fn scan_history(
    github: &dyn GitHubRead,
    repo: &str,
    branch: &str,
    options: &Options,
) -> Source<scans::ScanConfig> {
    let path = format!(
        "repos/{repo}/code-scanning/analyses?ref={}&sort=created&direction=desc&per_page=100",
        encode_path_segment(&format!("refs/heads/{branch}"))
    );
    // Newest first, so one record past the window means the window is covered.
    let cutoff = options.now - Duration::days(i64::from(options.history_days));
    let past_window = |page: &[Value]| {
        page.iter().any(|record| {
            record
                .get("created_at")
                .and_then(Value::as_str)
                .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
                .is_some_and(|created| created < cutoff)
        })
    };
    let listing = match list(github, path, options.max_analysis_pages, &past_window) {
        Ok(listing) => listing,
        Err(error) => return Source::unavailable(error),
    };
    if listing.records.is_empty() && listing.incomplete.is_none() {
        return Source::unavailable(format!("no analysis recorded for {branch}"));
    }
    let (configs, unreadable) = scans::classify(&listing.records, options.now, options.stale_days);
    let incomplete = listing.incomplete.map(|reason| {
        let oldest = listing
            .records
            .iter()
            .filter_map(|record| record.get("created_at")?.as_str())
            .min()
            .map(clean)
            .unwrap_or_default();
        format!(
            "{reason}. History was read back to {oldest}; a configuration last seen before that \
             is not listed"
        )
    });
    let mut source = Source::read(configs, with_unreadable(incomplete, unreadable));
    if listing.stopped && source.detail.is_none() {
        source.detail = Some(format!(
            "configurations silent for longer than {} days are not listed",
            options.history_days
        ));
    }
    source
}

/// Read every source of `repo`.
pub fn repository(github: &dyn GitHubRead, repo: &str, options: &Options) -> RepoReport {
    let branch = github
        .get(&format!("repos/{repo}"))
        .map_err(|error| error.to_string())
        .and_then(|page| {
            serde_json::from_str::<Value>(&page.body)
                .ok()
                .and_then(|value| value.get("default_branch")?.as_str().map(str::to_owned))
                .ok_or_else(|| "response names no default branch".to_owned())
        });
    let branch = match branch {
        Ok(branch) => branch,
        Err(error) => {
            let reason = format!("repository unreadable: {error}");
            return RepoReport {
                repo: repo.to_owned(),
                default_branch: None,
                dependabot: Source::unavailable(&reason),
                code_scanning: Source::unavailable(&reason),
                scans: Source::unavailable(&reason),
            };
        }
    };
    RepoReport {
        repo: repo.to_owned(),
        dependabot: dependabot(github, repo, options),
        code_scanning: code_scanning(github, repo, options),
        scans: scan_history(github, repo, &branch, options),
        default_branch: Some(clean(&branch)),
    }
}
