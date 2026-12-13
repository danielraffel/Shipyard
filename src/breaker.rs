//! Durable circuit-breaker evaluation for repeated fleet actions.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_ALERTS_FILE: &str = "alerts.jsonl";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Alert {
    pub signature: String,
    #[serde(default)]
    pub scope: String,
    pub at: DateTime<Utc>,
    #[serde(default)]
    pub pr: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BreakerState {
    pub signature: String,
    pub scope: String,
    pub count_24h: usize,
    pub count_7d: usize,
    pub unrelated_prs: usize,
    pub opened_at: DateTime<Utc>,
    pub reason: String,
    pub mode: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Shadow,
    Enforce,
}

impl Mode {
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

pub fn state_dir(root: &Path) -> PathBuf {
    root.join("breaker")
}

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
