//! Durable circuit-breaker evaluation for repeated fleet actions.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

/// Default alerts file name under the state directory.
pub const DEFAULT_ALERTS_FILE: &str = "alerts.jsonl";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
/// One recorded action alert.
pub struct Alert {
    /// Action signature the alert belongs to.
    pub signature: String,
    /// Repository or other scope of the alert.
    #[serde(default)]
    pub scope: String,
    /// When the alert happened.
    pub at: DateTime<Utc>,
    /// Pull request the alert concerned, if any.
    #[serde(default)]
    pub pr: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
/// A breaker opened for one signature and scope.
pub struct BreakerState {
    /// Action signature the breaker covers.
    pub signature: String,
    /// Scope the breaker covers.
    pub scope: String,
    /// Alerts in the last 24 hours.
    pub count_24h: usize,
    /// Alerts in the last 7 days.
    pub count_7d: usize,
    /// Distinct pull requests alerted in the last 7 days.
    pub unrelated_prs: usize,
    /// When this evaluation opened the breaker.
    pub opened_at: DateTime<Utc>,
    /// Operator-supplied reason recorded with the breaker.
    pub reason: String,
    /// Mode the breaker was evaluated in.
    pub mode: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Whether an open breaker only reports or also blocks.
pub enum Mode {
    /// Record and report only.
    Shadow,
    /// Record, report, and signal callers to stop.
    Enforce,
}

impl Mode {
    #[must_use]
    /// Stable lowercase name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shadow => "shadow",
            Self::Enforce => "enforce",
        }
    }
}

fn key(signature: &str, scope: &str) -> String {
    let mut h = Sha256::new();
    h.update(signature.as_bytes());
    h.update([0]);
    h.update(scope.as_bytes());
    hex::encode(h.finalize())
}

/// Directory holding one file per open breaker.
#[must_use]
pub fn state_dir(root: &Path) -> PathBuf {
    root.join("breaker")
}

/// Parse a JSON-lines alerts file; any malformed line fails the whole read.
///
/// # Errors
/// Returns a message when the file cannot be read or a line is malformed.
pub fn parse_alerts(path: &Path) -> Result<Vec<Alert>, String> {
    let text =
        fs::read_to_string(path).map_err(|e| format!("read alerts {}: {e}", path.display()))?;
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, line)| {
            serde_json::from_str(line)
                .map_err(|e| format!("alerts line {}: malformed JSON: {e}", i + 1))
        })
        .collect()
}

/// Open a breaker for every signature and scope over a threshold at `now`.
#[must_use]
pub fn evaluate(
    alerts: &[Alert],
    now: DateTime<Utc>,
    mode: Mode,
    reason: &str,
) -> Vec<BreakerState> {
    let mut out = Vec::new();
    let mut keys = std::collections::BTreeSet::new();
    for a in alerts {
        keys.insert((a.signature.clone(), a.scope.clone()));
    }
    for (signature, scope) in keys {
        let recent_24 = alerts
            .iter()
            .filter(|a| {
                a.signature == signature && a.scope == scope && now - a.at <= Duration::hours(24)
            })
            .count();
        let recent_7 = alerts
            .iter()
            .filter(|a| {
                a.signature == signature && a.scope == scope && now - a.at <= Duration::days(7)
            })
            .count();
        let prs = alerts
            .iter()
            .filter(|a| {
                a.signature == signature && a.scope == scope && now - a.at <= Duration::days(7)
            })
            .filter_map(|a| a.pr.as_deref())
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        if recent_24 >= 3 || recent_7 >= 5 || prs >= 2 {
            out.push(BreakerState {
                signature,
                scope,
                count_24h: recent_24,
                count_7d: recent_7,
                unrelated_prs: prs,
                opened_at: now,
                reason: reason.to_owned(),
                mode: mode.as_str().to_owned(),
            });
        }
    }
    out
}

/// Write one state file per breaker.
///
/// # Errors
/// Returns a message when the directory or a file cannot be written.
pub fn persist(root: &Path, states: &[BreakerState]) -> Result<(), String> {
    let dir = state_dir(root);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    for s in states {
        let path = dir.join(format!("{}.json", key(&s.signature, &s.scope)));
        let data = serde_json::to_vec_pretty(s).map_err(|e| e.to_string())?;
        fs::write(path, data).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// List the open breakers sorted by signature.
///
/// # Errors
/// Returns a message when a state file cannot be read or parsed.
pub fn list(root: &Path) -> Result<Vec<BreakerState>, String> {
    let dir = state_dir(root);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
        out.push(serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?);
    }
    out.sort_by(|a: &BreakerState, b: &BreakerState| a.signature.cmp(&b.signature));
    Ok(out)
}

/// Remove one breaker; returns whether it was open.
///
/// # Errors
/// Returns a message when the state file cannot be removed.
pub fn clear(root: &Path, signature: &str, scope: &str) -> Result<bool, String> {
    let path = state_dir(root).join(format!("{}.json", key(signature, scope)));
    if !path.exists() {
        return Ok(false);
    }
    fs::remove_file(path).map_err(|e| e.to_string())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn alert(n: i64, pr: &str) -> Alert {
        Alert {
            signature: "eject:test".into(),
            scope: "pulp".into(),
            at: DateTime::UNIX_EPOCH + Duration::hours(n),
            pr: Some(pr.into()),
        }
    }
    #[test]
    fn replay_trips_at_three() {
        let now = DateTime::UNIX_EPOCH + Duration::hours(4);
        let a = vec![alert(1, "1"), alert(2, "1"), alert(3, "1")];
        assert_eq!(evaluate(&a, now, Mode::Shadow, "fixture").len(), 1);
    }
    #[test]
    fn first_event_is_negative_control() {
        let now = DateTime::UNIX_EPOCH + Duration::hours(1);
        assert!(evaluate(&[alert(0, "1")], now, Mode::Shadow, "x").is_empty());
    }
    #[test]
    fn unrelated_prs_trip_cross_pr_threshold() {
        let now = DateTime::UNIX_EPOCH + Duration::hours(2);
        let a = vec![alert(1, "1"), alert(2, "2")];
        assert_eq!(evaluate(&a, now, Mode::Shadow, "x").len(), 1);
    }
}
