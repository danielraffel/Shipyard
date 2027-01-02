//! Which code-scanning configurations are broken or have stopped reporting.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::clean;

/// State of one configuration, judged from its newest analysis.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanStatus {
    /// Newest analysis is recent and reported no error.
    Ok,
    /// Newest analysis carries an error.
    Broken,
    /// No analysis for longer than the stale window.
    Stale,
    /// Stale while another configuration of the same tool still reports:
    /// either it was retired or this one leg stopped.
    RetiredOrStale,
}

/// One `(tool, analysis_key, category, environment)` configuration.
#[derive(Clone, Debug, Serialize)]
pub struct ScanConfig {
    /// Tool name.
    pub tool: String,
    /// Workflow and job that uploads.
    pub analysis_key: String,
    /// Analysis category.
    pub category: String,
    /// Matrix environment, as GitHub reports it.
    pub environment: String,
    /// Judgment.
    pub status: ScanStatus,
    /// When the newest analysis was created.
    pub last_result_at: DateTime<Utc>,
    /// Commit it analysed.
    pub commit_sha: String,
    /// Its error, when any.
    pub error: Option<String>,
    /// Its warning, when any.
    pub warning: Option<String>,
    /// Hash of the configuration's values as GitHub sent them. The strings
    /// above are cut and redacted for display, so they cannot tell two long
    /// configurations apart. Not printed.
    #[serde(skip)]
    pub identity: String,
}

/// A fixed-length name for one configuration.
fn identity(values: [&str; 4]) -> String {
    let mut digest = Sha256::new();
    for value in values {
        digest.update(value.len().to_le_bytes());
        digest.update(value);
    }
    hex::encode(digest.finalize())
}

/// Judge the analyses of one branch. Returns the configurations and the number
/// of records that could not be understood.
#[must_use]
pub fn classify(
    records: &[Value],
    now: DateTime<Utc>,
    stale_days: u32,
) -> (Vec<ScanConfig>, usize) {
    let text = |record: &Value, key: &str| {
        record
            .get(key)
            .and_then(Value::as_str)
            .map(clean)
            .unwrap_or_default()
    };
    let mut newest: BTreeMap<[&str; 4], ScanConfig> = BTreeMap::new();
    let mut unreadable = 0;
    for record in records {
        let created = record
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok());
        let tool = record.pointer("/tool/name").and_then(Value::as_str);
        let (Some(created), Some(tool)) = (created, tool) else {
            unreadable += 1;
            continue;
        };
        let raw = |key: &str| record.get(key).and_then(Value::as_str).unwrap_or_default();
        let key = [
            tool,
            raw("analysis_key"),
            raw("category"),
            raw("environment"),
        ];
        let scan = ScanConfig {
            tool: clean(tool),
            analysis_key: text(record, "analysis_key"),
            category: text(record, "category"),
            environment: text(record, "environment"),
            status: ScanStatus::Ok,
            last_result_at: created.with_timezone(&Utc),
            commit_sha: text(record, "commit_sha"),
            error: Some(text(record, "error")).filter(|value| !value.is_empty()),
            warning: Some(text(record, "warning")).filter(|value| !value.is_empty()),
            identity: identity(key),
        };
        match newest.get(&key) {
            Some(kept) if kept.last_result_at >= scan.last_result_at => {}
            _ => {
                newest.insert(key, scan);
            }
        }
    }

    let cutoff = now - Duration::days(i64::from(stale_days));
    let mut latest_per_tool: BTreeMap<String, DateTime<Utc>> = BTreeMap::new();
    for scan in newest.values() {
        let latest = latest_per_tool
            .entry(scan.tool.clone())
            .or_insert(scan.last_result_at);
        *latest = (*latest).max(scan.last_result_at);
    }
    let configs = newest
        .into_values()
        .map(|mut scan| {
            let stale = scan.last_result_at < cutoff;
            // A sibling that is merely minutes newer (another matrix leg of
            // one run) retires nothing: this record must itself be stale and
            // the sibling inside the window.
            let sibling_reports = latest_per_tool
                .get(&scan.tool)
                .is_some_and(|latest| *latest >= cutoff);
            scan.status = if stale && sibling_reports {
                ScanStatus::RetiredOrStale
            } else if scan.error.is_some() {
                ScanStatus::Broken
            } else if stale {
                ScanStatus::Stale
            } else {
                ScanStatus::Ok
            };
            scan
        })
        .collect();
    (configs, unreadable)
}
