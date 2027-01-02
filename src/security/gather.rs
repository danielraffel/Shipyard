//! Read one repository's four sources.

use std::cell::Cell;
use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};

use super::transport::{GitHubRead, OsvQuery};
use super::{
    Advisory, CodeAlert, DependabotAlert, PinResult, PinStatus, RepoReport, RuleGroup, Source,
    clean, scans,
};
use crate::required_check_policy::encode_path_segment;

/// Manifest read from the default branch.
const MANIFEST: &str = "tools/deps/manifest.json";
/// Owners whose repositories are never looked up in OSV.
const FIRST_PARTY: &[&str] = &["generous-corp", "danielraffel"];
/// OSV result pages followed per query.
const MAX_OSV_PAGES: usize = 20;
/// Failed requests in a row after which a repository's lookups stop.
const MAX_OSV_FAILURES: u32 = 3;

/// Stops asking an OSV that keeps failing, so an unreachable one cannot stall
/// the report for every pin.
struct Breaker<'a> {
    osv: &'a dyn OsvQuery,
    failed: Cell<u32>,
}

impl OsvQuery for Breaker<'_> {
    fn query(&self, body: &Value) -> Result<Value, String> {
        if self.failed.get() >= MAX_OSV_FAILURES {
            return Err(format!(
                "not asked: {MAX_OSV_FAILURES} lookups in a row had failed"
            ));
        }
        let answer = self.osv.query(body);
        self.failed.set(match answer {
            Ok(_) => 0,
            Err(_) => self.failed.get() + 1,
        });
        answer
    }
}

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

impl Options {
    /// The command line's defaults.
    #[must_use]
    pub fn standard(now: DateTime<Utc>) -> Self {
        Self {
            now,
            stale_days: 7,
            history_days: 14,
            max_alert_pages: 20,
            max_analysis_pages: 30,
        }
    }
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
            .get(&path, false)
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

fn is_first_party(repository: &str) -> bool {
    let lower = repository.to_ascii_lowercase();
    FIRST_PARTY.iter().any(|owner| {
        lower.contains(&format!("github.com/{owner}/"))
            || lower.contains(&format!("github.com:{owner}/"))
    })
}

fn full_commit(value: Option<&str>) -> Option<&str> {
    value.filter(|sha| sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn safe_url_part(part: &str) -> bool {
    !matches!(part, "" | "." | "..")
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

/// The OSV queries that cover one manifest row, or why there are none.
fn queries(row: &Value) -> Result<Vec<Value>, String> {
    let repository = row
        .get("repository")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let valid = repository
        .strip_prefix("https://")
        .and_then(|url| url.split_once('/'));
    if !valid.is_some_and(|(host, path)| {
        host.contains('.')
            && !host.ends_with('.')
            && safe_url_part(host)
            && path.trim_end_matches('/').contains('/')
            && path.trim_end_matches('/').split('/').all(safe_url_part)
    }) {
        return Err("repository is missing or is not a supported HTTPS repository URL".to_owned());
    }
    let upstream = |key: &str| {
        row.get("upstream")
            .and_then(|upstream| upstream.get(key))
            .and_then(Value::as_str)
    };
    let kind = upstream("kind").unwrap_or("none");
    // A branch pin names the commit it was taken at in `version`. Other kinds
    // may carry an archive digest there, which is not a commit.
    let commit = full_commit(upstream("commit"))
        .or_else(|| {
            (kind == "git-commit")
                .then(|| full_commit(upstream("ref")))
                .flatten()
        })
        .or_else(|| {
            matches!(kind, "git-branch" | "git-commit")
                .then(|| full_commit(row.get("version").and_then(Value::as_str)))
                .flatten()
        });
    let tag = match kind {
        "git-tag" => upstream("ref"),
        "github_release" => upstream("tag"),
        _ => None,
    };
    let mut queries = Vec::new();
    if let Some(commit) = commit {
        queries.push(json!({"commit": commit}));
    }
    if let Some(tag) = tag {
        let name = repository.trim_end_matches('/').trim_end_matches(".git");
        queries.push(json!({
            "version": tag,
            "package": {"name": name, "ecosystem": "GIT"},
        }));
    }
    if queries.is_empty() {
        return Err(format!(
            "upstream kind '{}' gives no full commit or release tag to look up",
            clean(kind)
        ));
    }
    Ok(queries)
}

/// Every vulnerability of one query, following `next_page_token`.
fn osv_all(osv: &dyn OsvQuery, query: &Value, found: &mut Vec<Value>) -> Result<(), String> {
    let mut body = query.clone();
    for _ in 0..MAX_OSV_PAGES {
        let answer = osv.query(&body)?;
        if !answer.is_object() {
            return Err("OSV answer is not an object".to_owned());
        }
        if let Some(vulns) = answer.get("vulns") {
            let vulns = vulns.as_array().ok_or("OSV vulns is not an array")?;
            found.extend(vulns.iter().cloned());
        }
        match answer.get("next_page_token").and_then(Value::as_str) {
            Some(token) if !token.is_empty() => body["page_token"] = json!(token),
            _ => return Ok(()),
        }
    }
    Err(format!("OSV result exceeds {MAX_OSV_PAGES} pages"))
}

fn reviewed_reasons(row: &Value) -> BTreeMap<String, String> {
    row.get("advisories_reviewed")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let id = entry.get("id")?.as_str()?;
            let reason = clean(entry.get("reason")?.as_str()?.trim());
            (!reason.is_empty()).then(|| (id.to_owned(), reason))
        })
        .collect()
}

fn pin(osv: &dyn OsvQuery, row: &Value) -> PinResult {
    let repository = text(row, "/repository");
    let mut result = PinResult {
        name: text(row, "/name"),
        version: text(row, "/version"),
        repository: repository.clone(),
        status: PinStatus::NotChecked,
        note: None,
        open: Vec::new(),
        reviewed: Vec::new(),
    };
    // Decided before any request, so these rows never leave the machine.
    if is_first_party(&repository) {
        result.status = PinStatus::SkippedFirstParty;
        return result;
    }
    let queries = match queries(row) {
        Ok(queries) => queries,
        Err(reason) => {
            result.note = Some(reason);
            return result;
        }
    };
    let mut vulns = Vec::new();
    for query in &queries {
        if let Err(error) = osv_all(osv, query, &mut vulns) {
            result.note = Some(clean(&error));
        }
    }
    let reasons = reviewed_reasons(row);
    let mut seen = std::collections::BTreeSet::new();
    for vuln in &vulns {
        let id = text(vuln, "/id");
        if vuln.get("withdrawn").is_some() || !seen.insert(id.clone()) {
            continue;
        }
        let aliases: Vec<String> = vuln
            .get("aliases")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(clean)
            .collect();
        let reason = std::iter::once(&id)
            .chain(&aliases)
            .find_map(|id| reasons.get(id))
            .cloned();
        let advisory = Advisory {
            id,
            aliases,
            summary: text(vuln, "/summary"),
            reviewed_reason: reason,
        };
        if advisory.reviewed_reason.is_some() {
            result.reviewed.push(advisory);
        } else {
            result.open.push(advisory);
        }
    }
    result.status = if !result.open.is_empty() {
        PinStatus::AdvisoryFound
    } else if result.note.is_some() {
        PinStatus::LookupFailed
    } else if result.reviewed.is_empty() {
        PinStatus::NoAdvisoryFound
    } else {
        PinStatus::ReviewedOnly
    };
    result
}

fn known_vulnerabilities(
    github: &dyn GitHubRead,
    osv: &dyn OsvQuery,
    repo: &str,
    branch: &str,
) -> Source<PinResult> {
    let path = format!(
        "repos/{repo}/contents/{MANIFEST}?ref={}",
        encode_path_segment(branch)
    );
    let page = match github.get(&path, true) {
        Ok(page) => page,
        // The repository itself was already read, so this 404 is the file's.
        Err(error) if error.status == Some(404) => {
            return Source {
                detail: Some(format!(
                    "no {MANIFEST} on {}; no pinned sources to look up",
                    clean(branch)
                )),
                ..Source::read(Vec::new(), None)
            };
        }
        Err(error) => return Source::unavailable(error.to_string()),
    };
    let manifest = match serde_json::from_str::<Value>(&page.body) {
        Ok(manifest) => manifest,
        Err(error) => return Source::unavailable(format!("{MANIFEST} does not parse: {error}")),
    };
    let Some(rows) = manifest.get("dependencies").and_then(Value::as_array) else {
        return Source::unavailable(format!("{MANIFEST} has no dependencies list"));
    };
    let osv = Breaker {
        osv,
        failed: Cell::new(0),
    };
    let pins: Vec<PinResult> = rows.iter().map(|row| pin(&osv, row)).collect();
    let failed = pins
        .iter()
        .filter(|pin| pin.note.is_some() && pin.status != PinStatus::NotChecked);
    let failed = failed.count();
    let incomplete = (failed > 0).then(|| format!("{failed} OSV lookups failed or did not finish"));
    Source::read(pins, incomplete)
}

/// Read every source of `repo`.
pub fn repository(
    github: &dyn GitHubRead,
    osv: &dyn OsvQuery,
    repo: &str,
    options: &Options,
) -> RepoReport {
    let branch = github
        .get(&format!("repos/{repo}"), false)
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
                known_vulnerabilities: Source::unavailable(&reason),
            };
        }
    };
    RepoReport {
        repo: repo.to_owned(),
        dependabot: dependabot(github, repo, options),
        code_scanning: code_scanning(github, repo, options),
        scans: scan_history(github, repo, &branch, options),
        known_vulnerabilities: known_vulnerabilities(github, osv, repo, &branch),
        default_branch: Some(clean(&branch)),
    }
}
