//! Durable PR flow monitoring driven by the steward's per-pass report.
//!
//! The monitor deliberately consumes the steward report instead of making a
//! second GitHub census. This keeps one read pass per repository and gives the
//! lead a stable state age and repeatable next action.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const RELEASED_QUESTION: &str = "repair_claim_released_question";
const REPAIRED_NO_VERDICT: &str = "repaired_no_verdict";
const APPROVED_NOT_ENQUEUED: &str = "approved_green_not_enqueued";
const MERGE_GROUP_STALLED: &str = "merge_group_runner_stalled";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Item {
    pub key: String,
    pub repo: String,
    pub pr: u64,
    pub head: String,
    pub state: String,
    pub entered_at: DateTime<Utc>,
    pub last_alert_at: Option<DateTime<Utc>>,
    pub reason: String,
    pub next_action: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Ledger {
    pub items: BTreeMap<String, Item>,
    pub last_digest_at: Option<DateTime<Utc>>,
    pub last_digest_items: BTreeMap<String, String>,
    pub last_api_calls: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Alert {
    pub key: String,
    pub state: String,
    pub reason: String,
    pub evidence: String,
    pub next_action: String,
    pub at: DateTime<Utc>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PassResult {
    pub ledger: Ledger,
    pub alerts: Vec<Alert>,
    pub moved: Vec<String>,
    pub api_calls: u64,
    pub digest: Option<Value>,
}

fn budget_seconds(config: &toml::Table, repo: &str, state: &str) -> i64 {
    let table = config.get("flow_monitor").and_then(toml::Value::as_table);
    let repo_table = table
        .and_then(|t| t.get("repo"))
        .and_then(toml::Value::as_table)
        .and_then(|t| t.get(repo))
        .and_then(toml::Value::as_table);
    let (key, default) = match state {
        RELEASED_QUESTION => ("repair_claim_released_question_secs", 600),
        REPAIRED_NO_VERDICT => ("repaired_no_verdict_secs", 2700),
        APPROVED_NOT_ENQUEUED => ("approved_green_not_enqueued_secs", 300),
        MERGE_GROUP_STALLED => ("merge_group_runner_stalled_secs", 1800),
        _ => return 600,
    };
    repo_table
        .and_then(|t| t.get(key))
        .or_else(|| table.and_then(|t| t.get(key)))
        .and_then(toml::Value::as_integer)
        .filter(|v| *v >= 0)
        .unwrap_or(default)
}

fn string(v: &Value, path: &str) -> Option<String> {
    v.pointer(path).and_then(Value::as_str).map(str::to_owned)
}

/// Classify the PR-level states represented by the steward report. Unknown or
/// incomplete rows are ignored so a partial read never creates a false alert.
fn classify(repo: &str, pr: &Value) -> Option<(String, String, String, String)> {
    let number = pr.get("number")?.as_u64()?;
    let head = string(pr, "/head_sha")?;
    let key = format!("{repo}#{number}@{head}");
    let blocked = string(pr, "/blocked_on").unwrap_or_default();
    let decision = string(pr, "/decision/action").unwrap_or_default();
    if let Some(claim) = pr.get("repair_claim").and_then(Value::as_object)
        && claim.get("released").and_then(Value::as_bool) == Some(true)
        && claim.get("question").and_then(Value::as_str).is_some()
    {
        let reason = claim
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("decision needed")
            .to_owned();
        return Some((
            key,
            RELEASED_QUESTION.to_owned(),
            reason,
            "answer the repair decision question".to_owned(),
        ));
    }
    if pr.get("repaired").and_then(Value::as_bool) == Some(true)
        && (blocked.contains("review") || blocked.contains("verdict") || blocked == "no_verdict")
    {
        return Some((
            key,
            REPAIRED_NO_VERDICT.to_owned(),
            "repaired: marker has no exact-head verdict".to_owned(),
            "re-request review on this exact head".to_owned(),
        ));
    }
    if decision == "arm_merge_queue" && !matches!(blocked.as_str(), "queued" | "merge_queue") {
        return Some((
            key,
            APPROVED_NOT_ENQUEUED.to_owned(),
            blocked.clone(),
            "run the next steward admission pass".to_owned(),
        ));
    }
    if pr.get("merge_group_stalled").is_some()
        || blocked.starts_with("merge_group_")
        || blocked.starts_with("merge_group_runner")
    {
        let reason = blocked.trim().to_owned();
        return Some((
            key,
            MERGE_GROUP_STALLED.to_owned(),
            if reason.is_empty() {
                "merge-group job has no runner or exceeded p90".to_owned()
            } else {
                reason
            },
            "inspect runner and capacity evidence".to_owned(),
        ));
    }
    None
}

pub fn run_pass(
    config: &toml::Table,
    repos: &[String],
    reports: &Value,
    mut ledger: Ledger,
    now: DateTime<Utc>,
) -> PassResult {
    let mut active = BTreeMap::new();
    let mut alerts = Vec::new();
    let mut moved = Vec::new();
    let mut api_calls = 0u64;
    for repo_report in reports.as_array().into_iter().flatten() {
        let repo = repo_report
            .get("repo")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !repos.iter().any(|r| r == repo) {
            continue;
        }
        for path in ["/api_calls/rest", "/api_calls/graphql"] {
            let calls = repo_report
                .pointer(path)
                .and_then(Value::as_u64)
                .unwrap_or(0);
            api_calls = api_calls.saturating_add(calls);
        }
        for pr in repo_report
            .get("prs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some((key, state, reason, next_action)) = classify(repo, pr) else {
                continue;
            };
            let head = string(pr, "/head_sha").unwrap_or_default();
            let prior = ledger.items.get(&key);
            let entered_at = prior
                .filter(|i| i.state == state)
                .map_or(now, |i| i.entered_at);
            let mut item = Item {
                key: key.clone(),
                repo: repo.to_owned(),
                pr: pr.get("number").and_then(Value::as_u64).unwrap_or_default(),
                head,
                state: state.clone(),
                entered_at,
                last_alert_at: prior.and_then(|i| i.last_alert_at),
                reason: reason.clone(),
                next_action: next_action.clone(),
            };
            if prior.is_some_and(|i| i.state != state) {
                moved.push(key.clone());
                item.last_alert_at = None;
            }
            let budget = Duration::seconds(budget_seconds(config, repo, &state));
            let overdue = now - item.entered_at >= budget;
            let repeat = item.last_alert_at.is_none_or(|at| now - at >= budget);
            if overdue && repeat {
                alerts.push(Alert {
                    key: key.clone(),
                    state: state.clone(),
                    reason: reason.clone(),
                    evidence: format!("{repo} PR #{} head {}", item.pr, item.head),
                    next_action: next_action.clone(),
                    at: now,
                });
                item.last_alert_at = Some(now);
            }
            active.insert(key, item);
        }
    }
    ledger.items = active;
    let digest = if ledger
        .last_digest_at
        .is_none_or(|at| now - at >= Duration::hours(1))
    {
        let mut counts = BTreeMap::<String, usize>::new();
        let mut oldest = BTreeMap::<String, String>::new();
        for item in ledger.items.values() {
            *counts.entry(item.state.clone()).or_default() += 1;
            oldest
                .entry(item.state.clone())
                .and_modify(|value| {
                    if item.entered_at.to_rfc3339() < *value {
                        *value = item.entered_at.to_rfc3339();
                    }
                })
                .or_insert_with(|| item.entered_at.to_rfc3339());
        }
        let value = serde_json::json!({"counts": counts, "oldest": oldest, "moved": moved.clone()});
        ledger.last_digest_at = Some(now);
        Some(value)
    } else {
        None
    };
    ledger.last_api_calls = api_calls;
    PassResult {
        ledger,
        alerts,
        moved,
        api_calls,
        digest,
    }
}

pub fn load(path: &Path) -> Result<Ledger, String> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Ledger::default()),
        Err(e) => Err(e.to_string()),
    }
}

pub fn save(path: &Path, ledger: &Ledger) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_vec_pretty(ledger).map_err(|e| e.to_string())?;
    let mut file = fs::File::create(path).map_err(|e| e.to_string())?;
    file.write_all(&text).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn report(pr: &Value) -> Value {
        serde_json::json!([{"repo":"o/r","prs":[pr],"api_calls":{"rest":2,"graphql":3}}])
    }
    #[test]
    fn request_totals_saturate_without_aborting_the_pass() {
        let reports = serde_json::json!([
            {"repo": "o/r", "api_calls": {"rest": u64::MAX, "graphql": 1}},
            {"repo": "o/other", "api_calls": {"rest": 1}}
        ]);
        let result = run_pass(
            &toml::Table::new(),
            &["o/r".into(), "o/other".into()],
            &reports,
            Ledger::default(),
            Utc::now(),
        );
        assert_eq!(
            serde_json::to_value(result.ledger).unwrap()["last_api_calls"],
            u64::MAX
        );
    }

    #[test]
    fn transition_records_entry_and_alert_repeats() {
        let now: DateTime<Utc> = "2026-12-20T00:00:00Z".parse().unwrap();
        let pr = serde_json::json!({"number":1,"head_sha":"abc","decision":{"action":"arm_merge_queue"},"blocked_on":"handoff_missing"});
        let first = run_pass(
            &toml::Table::new(),
            &["o/r".into()],
            &report(&pr),
            Ledger::default(),
            now,
        );
        assert!(first.alerts.is_empty());
        let later = now + Duration::seconds(300);
        let second = run_pass(
            &toml::Table::new(),
            &["o/r".into()],
            &report(&pr),
            first.ledger,
            later,
        );
        assert_eq!(second.alerts.len(), 1);
        let before_repeat = run_pass(
            &toml::Table::new(),
            &["o/r".into()],
            &report(&pr),
            second.ledger,
            later + Duration::seconds(299),
        );
        assert!(before_repeat.alerts.is_empty());
        let repeat = run_pass(
            &toml::Table::new(),
            &["o/r".into()],
            &report(&pr),
            before_repeat.ledger,
            later + Duration::seconds(300),
        );
        assert_eq!(repeat.alerts.len(), 1);
        let third = run_pass(
            &toml::Table::new(),
            &["o/r".into()],
            &serde_json::json!([]),
            repeat.ledger,
            later + Duration::seconds(600),
        );
        assert!(third.alerts.is_empty());
    }
    #[test]
    fn negative_control_does_not_alert_unrelated_pr() {
        let now: DateTime<Utc> = "2026-12-20T00:00:00Z".parse().unwrap();
        let pr = serde_json::json!({"number":2,"head_sha":"abc","decision":{"action":"waiting_required"},"blocked_on":"required_pending"});
        let result = run_pass(
            &toml::Table::new(),
            &["o/r".into()],
            &report(&pr),
            Ledger::default(),
            now + Duration::hours(2),
        );
        assert!(result.ledger.items.is_empty());
    }

    #[test]
    fn state_change_resets_age_and_repeat_timer() {
        let now: DateTime<Utc> = "2026-12-20T00:00:00Z".parse().unwrap();
        let first_pr = serde_json::json!({"number":3,"head_sha":"abc","decision":{"action":"arm_merge_queue"},"blocked_on":"handoff_missing"});
        let first = run_pass(
            &toml::Table::new(),
            &["o/r".into()],
            &report(&first_pr),
            Ledger::default(),
            now,
        );
        let repaired = serde_json::json!({"number":3,"head_sha":"abc","repaired":true,"blocked_on":"no_verdict"});
        let second = run_pass(
            &toml::Table::new(),
            &["o/r".into()],
            &report(&repaired),
            first.ledger,
            now + Duration::hours(2),
        );
        assert_eq!(second.moved.len(), 1);
        assert!(second.alerts.is_empty());
        assert_eq!(
            second.ledger.items.values().next().unwrap().entered_at,
            now + Duration::hours(2)
        );
    }
}
