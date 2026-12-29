//! Durable PR flow monitoring driven by the steward's per-pass report.
//!
//! The monitor deliberately consumes the steward report instead of making a
//! second GitHub census. This keeps one read pass per repository and gives the
//! lead a stable state age and repeatable next action. [`landing`] adds the
//! alarms that are sent once each.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod landing;

const AWAITING_VERDICT: &str = "awaiting_verdict";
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
    /// The last alert was logged but not tried: it is due on the next pass.
    #[serde(default)]
    pub skipped: bool,
    #[serde(default)]
    pub raised_logged: bool,
    #[serde(default)]
    pub delivery_logged: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Ledger {
    pub items: BTreeMap<String, Item>,
    pub last_digest_at: Option<DateTime<Utc>>,
    pub last_digest_items: BTreeMap<String, String>,
    pub last_api_calls: u64,
    /// The landing alarms, by key.
    #[serde(default)]
    pub conditions: BTreeMap<String, landing::Condition>,
    /// What the previous passes saw of each repository, for those alarms.
    #[serde(default)]
    pub landing: BTreeMap<String, landing::RepoState>,
    /// Consecutive definitive enqueue refusals, keyed by repository and pull request.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub enqueue_refusals: BTreeMap<String, EnqueueRefusal>,
    /// Alert rows saved before being copied to the append-only log.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pending_log: BTreeMap<String, Value>,
    /// The same for the digest log.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pending_digests: BTreeMap<String, Value>,
}

/// One head alerts for this many different refusal texts and then stays silent,
/// so no text is ever sent twice and the ledger stays small.
const MAX_DELIVERED_TEXTS: usize = 8;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EnqueueRefusal {
    /// When a report last listed the pull request.
    pub listed_at: DateTime<Utc>,
    pub head: String,
    pub message: String,
    pub passes: u8,
    /// Messages already delivered for this head, at most [`MAX_DELIVERED_TEXTS`].
    #[serde(default)]
    pub delivered_texts: Vec<String>,
}

fn readable_report(report: &Value) -> bool {
    report.get("prs").and_then(Value::as_array).is_some()
        && report.get("rate_limit_deferred").is_none_or(Value::is_null)
        && report
            .get("errors")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
}

fn refusal_message_from_reason(reason: &str) -> Option<&str> {
    reason
        .strip_prefix("GitHub refused to enqueue: \"")
        .and_then(|message| message.strip_suffix('"'))
}

impl Ledger {
    /// Record one pass's outcome for the alarm `key`. A repeating per-PR alert
    /// that was tried waits for its next interval, delivered or not, and is
    /// logged again then.
    pub fn attempted(&mut self, key: &str, delivered: bool, now: DateTime<Utc>) {
        if let Some(item) = self.items.get_mut(key) {
            item.skipped = false;
            item.last_alert_at = Some(now);
        }
        if let Some(condition) = self.conditions.get_mut(key) {
            if delivered {
                condition.alerted_at = Some(now);
            } else {
                condition.undelivered_passes = condition.undelivered_passes.saturating_add(1);
            }
        }
        if delivered
            && let Some(pr_key) = key.strip_prefix("enqueue_refused:")
            && let Some(message) = self
                .conditions
                .get(key)
                .and_then(|condition| refusal_message_from_reason(&condition.reason))
        {
            let Some(streak) = self.enqueue_refusals.get_mut(pr_key) else {
                return;
            };
            if !streak.delivered_texts.iter().any(|text| text == message) {
                streak.delivered_texts.push(message.to_owned());
            }
        }
    }

    /// The pass did not try to send the alarm `key`. A landing alarm comes back
    /// by itself; this brings a repeating per-PR alert back on the next pass.
    pub fn skipped(&mut self, key: &str) {
        if let Some(item) = self.items.get_mut(key) {
            item.skipped = true;
        }
    }

    /// Whether the raised row was queued for the log.
    #[must_use]
    pub fn logged(&self, key: &str) -> bool {
        self.conditions
            .get(key)
            .is_some_and(|condition| condition.raised_logged)
            || self.items.get(key).is_some_and(|item| item.raised_logged)
    }
    pub fn delivery_logged(&self, key: &str) -> bool {
        self.conditions
            .get(key)
            .is_some_and(|condition| condition.delivery_logged)
            || self.items.get(key).is_some_and(|item| item.delivery_logged)
    }

    pub fn queue_log(&mut self, alert: &Alert, delivered: bool) {
        let receipt = serde_json::json!([alert.key, alert.state, alert.at, delivered]).to_string();
        let mut row = alert.log_record(delivered);
        row["receipt"] = Value::String(receipt.clone());
        self.pending_log.entry(receipt).or_insert(row);
        if let Some(condition) = self.conditions.get_mut(&alert.key) {
            if delivered {
                condition.delivery_logged = true;
            } else {
                condition.raised_logged = true;
            }
        }
        if let Some(item) = self.items.get_mut(&alert.key) {
            if delivered {
                item.delivery_logged = true;
            } else {
                item.raised_logged = true;
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Alert {
    pub key: String,
    pub state: String,
    pub reason: String,
    pub evidence: String,
    pub next_action: String,
    pub at: DateTime<Utc>,
    /// The repository it is about.
    #[serde(default)]
    pub repo: String,
    /// Who answers for it.
    #[serde(default)]
    pub owner: String,
    /// When the state began.
    #[serde(default)]
    pub first_seen: Option<DateTime<Utc>>,
}

impl Alert {
    /// The log line: the alert, plus the fields `shipyard flow owners` reads.
    #[must_use]
    pub fn log_record(&self, delivered: bool) -> Value {
        let mut record = serde_json::to_value(self).unwrap_or_default();
        if let Some(record) = record.as_object_mut() {
            for (name, value) in [
                ("id", Value::from(self.key.clone())),
                ("event", Value::from(self.state.clone())),
                ("signature", Value::from(self.key.clone())),
                (
                    "first_seen",
                    Value::from(self.first_seen.unwrap_or(self.at).to_rfc3339()),
                ),
                ("last_seen", Value::from(self.at.to_rfc3339())),
                ("delivered", Value::from(delivered)),
            ] {
                record.insert(name.to_owned(), value);
            }
        }
        record
    }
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
    let (key, default) = match state {
        AWAITING_VERDICT => ("awaiting_verdict_secs", 2700),
        MERGE_GROUP_STALLED => ("merge_group_runner_stalled_secs", 1800),
        _ => return 600,
    };
    setting(config, repo, key, default)
}

/// `[flow_monitor] <key>`, or the repository's own value.
fn value<'a>(config: &'a toml::Table, repo: &str, key: &str) -> Option<&'a toml::Value> {
    let table = config.get("flow_monitor")?.as_table()?;
    let repo_table = table
        .get("repo")
        .and_then(|repos| repos.get(repo))
        .and_then(toml::Value::as_table);
    repo_table
        .and_then(|repo| repo.get(key))
        .or_else(|| table.get(key))
}

/// The same, in seconds.
fn setting(config: &toml::Table, repo: &str, key: &str, default: i64) -> i64 {
    value(config, repo, key)
        .and_then(toml::Value::as_integer)
        .filter(|v| *v >= 0)
        .unwrap_or(default)
}

fn report_of<'a>(reports: &'a Value, repo: &str) -> Option<&'a Value> {
    reports
        .as_array()?
        .iter()
        .find(|report| report.get("repo").and_then(Value::as_str) == Some(repo))
}

/// The landing facts of `repo`'s report, present only when the pass observed
/// the repository.
fn facts_of(reports: &Value, repo: &str) -> Option<landing::Facts> {
    let facts = report_of(reports, repo)?.get("landing")?;
    serde_json::from_value(facts.clone()).ok()
}

/// Raise and close the landing alarms of every repository this pass observed.
/// What is known of the others is kept as it was.
fn landing_pass(
    config: &toml::Table,
    repos: &[String],
    reports: &Value,
    ledger: &mut Ledger,
    owner_of: landing::OwnerOf<'_>,
    now: DateTime<Utc>,
) -> std::collections::BTreeSet<(String, String)> {
    let mut observed = std::collections::BTreeSet::new();
    for repo in repos {
        if value(config, repo, "landing_alarms").and_then(toml::Value::as_bool) == Some(false) {
            // Forgotten, so turning them on again starts from what holds then.
            ledger
                .landing
                .retain(|key, _| !key.starts_with(&format!("{repo}:")));
            ledger.conditions.retain(|_, condition| {
                condition.repo != *repo || condition.state == "enqueue_refused"
            });
            continue;
        }
        let Some(facts) = facts_of(reports, repo) else {
            continue;
        };
        observed.insert((repo.clone(), facts.base.clone()));
        let rows = report_of(reports, repo)
            .and_then(|report| report.get("prs"))
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        landing::Pass {
            repo,
            facts: &facts,
            rows,
            no_merges_secs: setting(config, repo, "queued_work_not_merging_secs", 5400),
            owner_of,
            now,
        }
        .observe(
            ledger
                .landing
                .entry(format!("{repo}:{}", facts.base))
                .or_default(),
            &mut ledger.conditions,
        );
    }
    forget_unserved_bases(ledger, &observed, now);
    observed
}

/// Forget the alarms of a base no pass has observed for a day while this pass
/// observed its repository under another base: the steward no longer serves it,
/// so nothing else would close them. A repository this pass did not observe may
/// be unreadable, or belong to another invocation, so its alarms stay.
fn forget_unserved_bases(
    ledger: &mut Ledger,
    observed: &std::collections::BTreeSet<(String, String)>,
    now: DateTime<Utc>,
) {
    let readable = |repo: &str| observed.iter().any(|(seen, _)| seen == repo);
    let recent = |seen: DateTime<Utc>| now - seen < Duration::hours(24);
    let landing = &ledger.landing;
    ledger.conditions.retain(|_, condition| {
        condition.state == "enqueue_refused"
            || !readable(&condition.repo)
            || recent(
                landing
                    .get(&format!("{}:{}", condition.repo, condition.base))
                    .and_then(landing::RepoState::observed_at)
                    .unwrap_or(condition.last_seen),
            )
    });
    ledger.landing.retain(|key, state| {
        let repo = key.split_once(':').map_or(key.as_str(), |(repo, _)| repo);
        !readable(repo) || state.observed_at().is_none_or(recent)
    });
}

fn string(v: &Value, path: &str) -> Option<String> {
    v.pointer(path).and_then(Value::as_str).map(str::to_owned)
}

/// Classify the PR-level states represented by the steward report. Unknown or
/// incomplete rows are ignored so a partial read never creates a false alert.
/// An approved head that is not admitted is the dwell pass's to report.
fn classify(repo: &str, pr: &Value) -> Option<(String, String, String, String)> {
    let number = pr.get("number")?.as_u64()?;
    let head = string(pr, "/head_sha")?;
    let key = format!("{repo}#{number}@{head}");
    let blocked = string(pr, "/blocked_on").unwrap_or_default();
    // These are the fields emitted by the steward's serialized `PrReport`.
    // Do not infer state from repair comments or other fields that only exist
    // in the monitor's synthetic tests: the monitor must work on real ticks.
    if blocked == "no_verdict" {
        return Some((
            key,
            AWAITING_VERDICT.to_owned(),
            "exact-head reviewer verdict is still missing".to_owned(),
            "re-request review on this exact head".to_owned(),
        ));
    }
    if blocked.starts_with("merge_group_stalled:")
        || blocked.starts_with("merge_group_never_started:")
    {
        let reason = crate::relay::quotable(blocked.trim());
        return Some((
            key,
            MERGE_GROUP_STALLED.to_owned(),
            reason
                .unwrap_or("merge-group job has no runner or exceeded p90")
                .to_owned(),
            "inspect runner and capacity evidence".to_owned(),
        ));
    }
    None
}

/// Use only definitive mutation results from this pass. Readability follows
/// the same predicate as the rest of the monitor: failed or deferred reports
/// neither count nor clear. Text history belongs to the head, while the
/// consecutive count starts again after another state.
#[allow(clippy::too_many_lines)]
fn enqueue_refusal_pass(
    repos: &[String],
    reports: &Value,
    ledger: &mut Ledger,
    now: DateTime<Utc>,
    owner_of: landing::OwnerOf<'_>,
) -> std::collections::BTreeSet<String> {
    let mut fresh = std::collections::BTreeSet::new();
    for repo in repos {
        let Some(report) = report_of(reports, repo) else {
            continue;
        };
        if !readable_report(report) {
            continue;
        }
        for pr in report
            .get("prs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(number) = pr.get("number").and_then(Value::as_u64) else {
                continue;
            };
            let key = format!("{repo}#{number}");
            if let Some(streak) = ledger.enqueue_refusals.get_mut(&key) {
                streak.listed_at = now;
            }
            let head = pr.get("head_sha").and_then(Value::as_str);
            if pr.get("blocked_on").and_then(Value::as_str) == Some("deferred_pass_budget") {
                continue;
            }
            let raw_message = pr
                .get("blocked_on")
                .and_then(Value::as_str)
                .and_then(|token| token.strip_prefix("enqueue_refused:"))
                .filter(|message| !message.is_empty());
            let mutation = pr
                .get("mutation")
                .and_then(Value::as_str)
                .unwrap_or_default();
            // `refusal_token` builds both values and replaces every comma in GitHub's
            // message, so splitting at commas never cuts a message.
            let Some(raw_message) = raw_message.filter(|message| {
                mutation
                    .split(',')
                    .any(|part| part == format!("enqueue_refused:{message}"))
            }) else {
                if let Some(streak) = ledger.enqueue_refusals.get_mut(&key) {
                    if head == Some(streak.head.as_str()) {
                        streak.passes = 0;
                        streak.message.clear();
                    } else {
                        ledger.enqueue_refusals.remove(&key);
                    }
                }
                ledger.conditions.remove(&format!("enqueue_refused:{key}"));
                continue;
            };
            let Some(head) = head else {
                ledger.enqueue_refusals.remove(&key);
                ledger.conditions.remove(&format!("enqueue_refused:{key}"));
                continue;
            };
            let message = crate::relay::safe_relay_text(raw_message);
            let streak = ledger
                .enqueue_refusals
                .entry(key.clone())
                .or_insert_with(|| EnqueueRefusal {
                    listed_at: now,
                    head: head.to_owned(),
                    message: String::new(),
                    passes: 0,
                    delivered_texts: Vec::new(),
                });
            if streak.head != head {
                *streak = EnqueueRefusal {
                    listed_at: now,
                    head: head.to_owned(),
                    message: String::new(),
                    passes: 0,
                    delivered_texts: Vec::new(),
                };
                ledger.conditions.remove(&format!("enqueue_refused:{key}"));
            }
            streak.message.clone_from(&message);
            streak.passes = streak.passes.saturating_add(1);
            if streak.passes >= 2
                && streak.delivered_texts.len() < MAX_DELIVERED_TEXTS
                && !streak.delivered_texts.iter().any(|text| text == &message)
            {
                let alert_key = format!("enqueue_refused:{key}");
                fresh.insert(alert_key.clone());
                let reason = format!("GitHub refused to enqueue: \"{message}\"");
                let next_action = pr
                    .pointer("/next_action/action")
                    .and_then(Value::as_str)
                    .map_or_else(
                        || {
                            "Read GitHub's message and correct the cause; the steward retries on every pass."
                                .to_owned()
                        },
                        crate::relay::safe_relay_text,
                    );
                match ledger.conditions.get_mut(&alert_key) {
                    Some(condition) if condition.reason == reason => condition.last_seen = now,
                    Some(condition) => {
                        condition.reason = reason;
                        condition.next_action = next_action;
                        condition.last_seen = now;
                        condition.alerted_at = None;
                        condition.raised_logged = false;
                        condition.delivery_logged = false;
                    }
                    None => {
                        ledger.conditions.insert(
                            alert_key.clone(),
                            landing::Condition {
                                key: alert_key,
                                repo: repo.clone(),
                                // Empty: the landing alarms close every condition of a base
                                // that they do not raise themselves.
                                base: String::new(),
                                pr: Some(number),
                                head: Some(head.to_owned()),
                                state: "enqueue_refused".to_owned(),
                                reason,
                                evidence: format!("{repo} PR #{number} head {head}"),
                                next_action,
                                owner: owner_of(repo, Some(number)),
                                first_seen: now,
                                last_seen: now,
                                open: true,
                                alerted_at: None,
                                undelivered_passes: 0,
                                raised_logged: false,
                                delivery_logged: false,
                            },
                        );
                    }
                }
            }
        }
        // One report lists the pull requests of one base. One that it does not list may be open
        // on another base, or on its way there, so it is forgotten only after a day.
        ledger.enqueue_refusals.retain(|key, refusal| {
            !key.starts_with(&format!("{repo}#")) || now - refusal.listed_at < Duration::hours(24)
        });
        let refusals = &ledger.enqueue_refusals;
        ledger.conditions.retain(|key, _| {
            key.strip_prefix("enqueue_refused:")
                .is_none_or(|key| refusals.contains_key(key))
        });
    }
    fresh
}

#[allow(clippy::too_many_lines)]
pub fn run_pass(
    config: &toml::Table,
    repos: &[String],
    reports: &Value,
    mut ledger: Ledger,
    now: DateTime<Utc>,
    owner_of: landing::OwnerOf<'_>,
) -> PassResult {
    let observed_bases = landing_pass(config, repos, reports, &mut ledger, owner_of, now);
    let fresh_refusals = enqueue_refusal_pass(repos, reports, &mut ledger, now, owner_of);
    let prior_items = ledger.items.clone();
    let observed_repos: std::collections::BTreeSet<&str> = reports
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|report| report.get("repo").and_then(Value::as_str))
        .filter(|repo| repos.iter().any(|allowed| allowed == repo))
        .filter(|repo| {
            reports
                .as_array()
                .into_iter()
                .flatten()
                .find(|report| report.get("repo").and_then(Value::as_str) == Some(*repo))
                .is_some_and(readable_report)
        })
        .collect();
    // A scheduled tick may invoke the steward once per repository while all
    // invocations share this ledger. Retain other repositories' rows, while
    // replacing every row for repositories represented by this report so PRs
    // that left the report are removed.
    ledger
        .items
        .retain(|_, item| !observed_repos.contains(item.repo.as_str()));
    let mut active = ledger.items;
    let mut alerts: Vec<Alert> = ledger
        .conditions
        .values()
        .filter(|condition| condition.open && condition.alerted_at.is_none())
        .filter(|condition| {
            if condition.state == "enqueue_refused" {
                fresh_refusals.contains(&condition.key)
            } else {
                observed_bases.contains(&(condition.repo.clone(), condition.base.clone()))
            }
        })
        .map(|condition| Alert {
            key: condition.key.clone(),
            state: condition.state.clone(),
            reason: condition.reason.clone(),
            evidence: condition.evidence.clone(),
            next_action: condition.next_action.clone(),
            at: now,
            repo: condition.repo.clone(),
            owner: condition.owner.clone(),
            first_seen: Some(condition.first_seen),
        })
        .collect();
    // Let alarms skipped behind a slow lead go before alarms already tried.
    alerts.sort_by_key(|alert| ledger.conditions[&alert.key].undelivered_passes);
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
            let prior = prior_items.get(&key);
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
                skipped: prior.is_some_and(|i| i.state == state && i.skipped),
                // Only an alert that was not tried yet is already logged; the
                // next repeat gets its own lines.
                raised_logged: prior.is_some_and(|i| {
                    i.state == state && i.last_alert_at.is_none() && i.raised_logged
                }),
                delivery_logged: false,
            };
            if prior.is_some_and(|i| i.state != state) {
                moved.push(key.clone());
                item.last_alert_at = None;
            }
            let budget = Duration::seconds(budget_seconds(config, repo, &state));
            let overdue = now - item.entered_at >= budget;
            let repeat = item.skipped || item.last_alert_at.is_none_or(|at| now - at >= budget);
            if overdue && repeat {
                alerts.push(Alert {
                    key: key.clone(),
                    state: state.clone(),
                    reason: reason.clone(),
                    evidence: format!("{repo} PR #{} head {}", item.pr, item.head),
                    next_action: next_action.clone(),
                    at: now,
                    repo: repo.to_owned(),
                    owner: owner_of(repo, Some(item.pr)),
                    first_seen: Some(item.entered_at),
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
    let temp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let write_result = (|| {
        let mut file = fs::File::create(&temp).map_err(|e| e.to_string())?;
        file.write_all(&text).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        fs::rename(&temp, path).map_err(|e| e.to_string())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    write_result
}

#[cfg(test)]
mod landing_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// A pass with no owner registry.
    fn run_pass(
        config: &toml::Table,
        repos: &[String],
        reports: &Value,
        ledger: Ledger,
        now: DateTime<Utc>,
    ) -> PassResult {
        super::run_pass(config, repos, reports, ledger, now, &|_, _| {
            "unassigned".to_owned()
        })
    }

    /// Main reported each of these as approved, green and not enqueued. The
    /// decision alone does not say a head is approved.
    #[test]
    fn a_head_the_steward_would_arm_is_not_an_alert_here() {
        for blocked in [
            "admitted",
            "review_quarantined",
            "held_base_poisoned:macos",
            "admission_pending",
        ] {
            let pr = serde_json::json!({"number":483,"head_sha":"abc",
                "decision":{"action":"arm_merge_queue"},"blocked_on":blocked});
            assert_eq!(classify("o/r", &pr), None, "{blocked}");
        }
    }
    fn report(pr: &Value) -> Value {
        serde_json::json!([{"repo":"o/r","prs":[pr],"api_calls":{"rest":2,"graphql":3}}])
    }
    #[test]
    fn two_consecutive_refusals_alert_once_and_interruption_resets_the_count() {
        let now: DateTime<Utc> = "2026-12-20T00:00:00Z".parse().unwrap();
        let refused = serde_json::json!({"number":7,"head_sha":"abc",
            "blocked_on":"enqueue_refused:Base branch was modified",
            "mutation":"enqueue_refused:Base branch was modified",
            "next_action":{"action":"Read the refusal"}});
        let run = |pr: &Value, ledger| {
            run_pass(
                &toml::Table::new(),
                &["o/r".into()],
                &report(pr),
                ledger,
                now,
            )
        };
        let first = run(&refused, Ledger::default());
        assert!(first.alerts.is_empty());
        let restored: Ledger =
            serde_json::from_str(&serde_json::to_string(&first.ledger).unwrap()).unwrap();
        let second = run(&refused, restored);
        assert_eq!(second.alerts.len(), 1);
        assert!(second.alerts[0].reason.contains("Base branch was modified"));
        assert!(second.alerts[0].evidence.contains("o/r PR #7 head abc"));
        let mut delivered = second.ledger;
        delivered.attempted(&second.alerts[0].key, true, now);
        assert!(run(&refused, delivered.clone()).alerts.is_empty());
        let other =
            serde_json::json!({"number":7,"head_sha":"abc","blocked_on":"required_pending"});
        let reset = run(&other, delivered.clone());
        assert!(run(&refused, reset.ledger).alerts.is_empty());
        let changed_head = serde_json::json!({"number":7,"head_sha":"def",
            "blocked_on":"enqueue_refused:Base branch was modified",
            "mutation":"enqueue_refused:Base branch was modified"});
        let new_head_first = run(&changed_head, delivered);
        assert!(new_head_first.alerts.is_empty());
        assert_eq!(run(&changed_head, new_head_first.ledger).alerts.len(), 1);
        let changed_message = serde_json::json!({"number":7,"head_sha":"abc",
            "blocked_on":"enqueue_refused:Required status check \"X\" is expected",
            "mutation":"enqueue_refused:Required status check \"X\" is expected"});
        let new_text_first = run(&changed_message, first.ledger);
        assert_eq!(new_text_first.alerts.len(), 1);
        assert!(new_text_first.alerts[0].reason.contains("check \"X\""));
    }

    fn refusal(head: &str, message: &str) -> Value {
        serde_json::json!({"number":7,"head_sha":head,
            "blocked_on":format!("enqueue_refused:{message}"),
            "mutation":format!("enqueue_refused:{message}")})
    }

    #[test]
    fn wording_changes_count_for_the_same_head_and_quote_the_newest_text() {
        let now = Utc::now();
        let repos = &["o/r".to_owned()];
        let first = run_pass(
            &toml::Table::new(),
            repos,
            &report(&refusal("a", "First wording")),
            Ledger::default(),
            now,
        );
        let second = run_pass(
            &toml::Table::new(),
            repos,
            &report(&refusal("a", "Newest wording")),
            first.ledger,
            now,
        );
        assert_eq!(second.alerts.len(), 1);
        assert!(second.alerts[0].reason.contains("Newest wording"));
        assert!(!second.alerts[0].reason.contains("First wording"));
        // Negative control: a new head cannot inherit the first head's count.
        let changed = run_pass(
            &toml::Table::new(),
            repos,
            &report(&refusal("b", "Newest wording")),
            second.ledger,
            now,
        );
        assert!(changed.alerts.is_empty());
    }

    #[test]
    fn delivered_texts_survive_state_changes_and_are_bounded_per_head() {
        let now = Utc::now();
        let repos = &["o/r".to_owned()];
        let run =
            |row: &Value, ledger| run_pass(&toml::Table::new(), repos, &report(row), ledger, now);
        let mut ledger = Ledger::default();
        for message in ["A", "B"] {
            ledger = run(&refusal("a", message), ledger).ledger;
            let result = run(&refusal("a", message), ledger);
            assert_eq!(result.alerts.len(), 1, "{message}");
            ledger = result.ledger;
            ledger.attempted(&result.alerts[0].key, true, now);
        }
        let other = serde_json::json!({"number":7,"head_sha":"a","blocked_on":"admitted"});
        ledger = run(&other, ledger).ledger;
        // Negative control: a single refusal after success cannot alert.
        let first_again = run(&refusal("a", "A"), ledger);
        assert!(first_again.alerts.is_empty());
        let second_again = run(&refusal("a", "A"), first_again.ledger);
        assert!(second_again.alerts.is_empty(), "A was already delivered");
        ledger = second_again.ledger;
        for index in 0..9 {
            let message = format!("text {index}");
            ledger = run(&refusal("a", &message), ledger).ledger;
            let result = run(&refusal("a", &message), ledger);
            // A and B were the first two of the eight.
            assert_eq!(result.alerts.len(), usize::from(index < 6), "{message}");
            ledger = result.ledger;
            if let Some(alert) = result.alerts.first() {
                ledger.attempted(&alert.key, true, now);
            }
        }
        assert_eq!(ledger.enqueue_refusals["o/r#7"].delivered_texts.len(), 8);
        ledger = run(&refusal("a", "A"), ledger).ledger;
        let repeated = run(&refusal("a", "A"), ledger);
        assert!(repeated.alerts.is_empty(), "A is never sent twice");
        ledger = repeated.ledger;
        let fresh = run(&refusal("b", "B"), ledger);
        assert!(fresh.alerts.is_empty());
        assert!(
            fresh.ledger.enqueue_refusals["o/r#7"]
                .delivered_texts
                .is_empty()
        );
    }

    #[test]
    fn unreadable_reports_neither_count_nor_clear_refusals() {
        let now = Utc::now();
        let repos = &["o/r".to_owned()];
        let row = refusal("a", "Message");
        let first = run_pass(
            &toml::Table::new(),
            repos,
            &report(&row),
            Ledger::default(),
            now,
        );
        let admitted = serde_json::json!({"number":7,"head_sha":"a","blocked_on":"admitted"});
        let mut ledger = first.ledger.clone();
        for unreadable in [
            // A row in another state would end the count if the report were read.
            serde_json::json!([{"repo":"o/r","prs":[admitted],"errors":["failed"]}]),
            serde_json::json!([{"repo":"o/r","prs":[admitted],"rate_limit_deferred":{"until":1}}]),
            serde_json::json!([{"repo":"o/r"}]),
        ] {
            let result = run_pass(&toml::Table::new(), repos, &unreadable, ledger, now);
            assert!(result.alerts.is_empty());
            assert_eq!(result.ledger.enqueue_refusals["o/r#7"].passes, 1);
            ledger = result.ledger;
        }
        let second = run_pass(&toml::Table::new(), repos, &report(&row), ledger, now);
        assert_eq!(second.alerts.len(), 1);
        // Negative controls: readable other state clears, and so does a day without the row.
        let other = serde_json::json!({"number":7,"head_sha":"b","blocked_on":"admitted"});
        let cleared = run_pass(
            &toml::Table::new(),
            repos,
            &report(&other),
            second.ledger,
            now,
        );
        assert!(!cleared.ledger.enqueue_refusals.contains_key("o/r#7"));
        let absent = run_pass(
            &toml::Table::new(),
            repos,
            &serde_json::json!([{"repo":"o/r","prs":[]}]),
            first.ledger,
            now + Duration::hours(24),
        );
        assert!(!absent.ledger.enqueue_refusals.contains_key("o/r#7"));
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
        let pr = serde_json::json!({"number":1,"head_sha":"abc","blocked_on":"merge_group_stalled:macos"});
        let first = run_pass(
            &toml::Table::new(),
            &["o/r".into()],
            &report(&pr),
            Ledger::default(),
            now,
        );
        assert!(first.alerts.is_empty());
        let later = now + Duration::seconds(1800);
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
            later + Duration::seconds(1799),
        );
        assert!(before_repeat.alerts.is_empty());
        let repeat = run_pass(
            &toml::Table::new(),
            &["o/r".into()],
            &report(&pr),
            before_repeat.ledger,
            later + Duration::seconds(1800),
        );
        assert_eq!(repeat.alerts.len(), 1);
        let third = run_pass(
            &toml::Table::new(),
            &["o/r".into()],
            &serde_json::json!([]),
            repeat.ledger,
            later + Duration::seconds(1860),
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
        let first_pr = serde_json::json!({"number":3,"head_sha":"abc","blocked_on":"merge_group_stalled:macos"});
        let first = run_pass(
            &toml::Table::new(),
            &["o/r".into()],
            &report(&first_pr),
            Ledger::default(),
            now,
        );
        let repaired = serde_json::json!({"number":3,"head_sha":"abc","blocked_on":"no_verdict"});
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

    #[test]
    fn per_repository_pass_preserves_other_repositories() {
        let now: DateTime<Utc> = "2026-12-20T00:00:00Z".parse().unwrap();
        let other = Item {
            key: "o/other#9@old".to_owned(),
            repo: "o/other".to_owned(),
            pr: 9,
            head: "old".to_owned(),
            state: AWAITING_VERDICT.to_owned(),
            entered_at: now,
            last_alert_at: None,
            reason: "waiting".to_owned(),
            next_action: "review".to_owned(),
            skipped: false,
            raised_logged: false,
            delivery_logged: false,
        };
        let mut ledger = Ledger::default();
        ledger.items.insert(other.key.clone(), other);
        let current = serde_json::json!({
            "repo": "o/current",
            "prs": [{"number": 1, "head_sha": "new", "blocked_on": "no_verdict"}],
            "api_calls": {"rest": 1, "graphql": 0}
        });
        let result = run_pass(
            &toml::Table::new(),
            &["o/current".to_owned()],
            &serde_json::json!([current]),
            ledger,
            now + Duration::seconds(1),
        );
        assert!(result.ledger.items.contains_key("o/other#9@old"));
        assert!(result.ledger.items.contains_key("o/current#1@new"));
    }

    #[test]
    fn classifies_emitted_blocked_tokens_without_synthetic_fields() {
        let now: DateTime<Utc> = "2026-12-20T00:00:00Z".parse().unwrap();
        let reports = serde_json::json!([{
            "repo": "o/r",
            "prs": [
                {"number": 1, "head_sha": "a", "blocked_on": "no_verdict", "repaired": true},
                {"number": 2, "head_sha": "b", "blocked_on": "merge_group_stalled:macos", "merge_group_stalled": true},
                {"number": 3, "head_sha": "c", "repair_claim": {"released": true, "question": "unsupported"}}
            ]
        }]);
        let result = run_pass(
            &toml::Table::new(),
            &["o/r".to_owned()],
            &reports,
            Ledger::default(),
            now,
        );
        assert_eq!(result.ledger.items.len(), 2);
        assert_eq!(result.ledger.items["o/r#1@a"].state, AWAITING_VERDICT);
        assert_eq!(result.ledger.items["o/r#2@b"].state, MERGE_GROUP_STALLED);
    }

    #[test]
    fn deferred_repository_pass_preserves_existing_age() {
        let now: DateTime<Utc> = "2026-12-20T00:00:00Z".parse().unwrap();
        let report = |blocked_on: &str| {
            serde_json::json!([{
                "repo": "o/r",
                "prs": [{"number": 1, "head_sha": "a", "blocked_on": blocked_on}],
                "errors": []
            }])
        };
        let first = run_pass(
            &toml::Table::new(),
            &["o/r".to_owned()],
            &report("no_verdict"),
            Ledger::default(),
            now,
        );
        let deferred = run_pass(
            &toml::Table::new(),
            &["o/r".to_owned()],
            &serde_json::json!([{
                "repo": "o/r",
                "prs": [],
                "errors": [],
                "rate_limit_deferred": {"until": 1}
            }]),
            first.ledger,
            now + Duration::hours(1),
        );
        let later = run_pass(
            &toml::Table::new(),
            &["o/r".to_owned()],
            &report("no_verdict"),
            deferred.ledger,
            now + Duration::hours(2),
        );
        assert_eq!(
            later.ledger.items["o/r#1@a"].entered_at, now,
            "a deferred census must not reset the item's age"
        );
    }
}
