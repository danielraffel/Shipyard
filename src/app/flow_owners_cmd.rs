//! Read-only ownership checks for the flow alert log.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::CliFailure;

#[derive(Debug, Deserialize)]
struct AlertRecord {
    id: String,
    event: String,
    signature: String,
    at: DateTime<Utc>,
    last_seen: DateTime<Utc>,
    first_seen: Option<DateTime<Utc>>,
    examples: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
struct Alert {
    id: String,
    event: String,
    signature: String,
    at: DateTime<Utc>,
    last_seen: DateTime<Utc>,
    first_seen: DateTime<Utc>,
    examples: Vec<String>,
}

#[derive(Debug)]
struct OwnerRow {
    owner: String,
    state: String,
    state_since: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
struct Finding {
    id: String,
    signature: String,
    state: Option<String>,
    owner: Option<String>,
    first_seen: String,
    last_seen: String,
    age_min: i64,
    recurrence_signature: String,
}

#[allow(clippy::too_many_lines)]
pub(super) fn owners_command<W: Write>(
    alerts_path: &Path,
    owners_path: &Path,
    now_text: Option<&str>,
    max_unowned_min: i64,
    json_mode: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    if max_unowned_min < 0 {
        return Err(CliFailure::new(2, "--max-unowned-min must be non-negative"));
    }
    let now = now_text
        .map(|text| parse_time(text, "--now"))
        .transpose()
        .map_err(|error| CliFailure::new(2, error))?
        .unwrap_or_else(Utc::now);
    let (alerts, malformed) =
        read_alerts(alerts_path).map_err(|error| CliFailure::new(2, error))?;
    if malformed > 0 && alerts.is_empty() {
        return Err(CliFailure::new(
            2,
            format!("instrument blind: all alert records were malformed ({malformed} lines)"),
        ));
    }
    let owners = read_owners(owners_path).map_err(|error| CliFailure::new(2, error))?;
    let mut ownerless = Vec::new();
    let mut reopened = Vec::new();
    let mut regressed = Vec::new();
    let threshold = Duration::minutes(max_unowned_min);
    for alert in &alerts {
        let Some(row) = owners.get(&alert.id) else {
            if alert.event != "retracted"
                && alert.event != "cleared"
                && now - alert.first_seen > threshold
            {
                ownerless.push(finding(alert, None, None, now));
            }
            continue;
        };
        if alert.event == "retracted" || alert.event == "cleared" {
            continue;
        }
        if now - alert.first_seen > threshold
            && !row.state.eq_ignore_ascii_case("closed")
            && !row.state.eq_ignore_ascii_case("fixed-verify")
            && (row.owner.trim().is_empty()
                || row.owner.eq_ignore_ascii_case("unassigned")
                || row.owner.eq_ignore_ascii_case("none")
                || row.state.eq_ignore_ascii_case("needs-triage"))
        {
            ownerless.push(finding(alert, Some(row), None, now));
        }
        if row.state.eq_ignore_ascii_case("closed") && alert.last_seen > row.state_since {
            reopened.push(finding(alert, Some(row), Some("reopened"), now));
        }
        if row.state.eq_ignore_ascii_case("fixed-verify") && alert.last_seen > row.state_since {
            regressed.push(finding(alert, Some(row), Some("regressed"), now));
        }
    }
    let open_ids = alerts
        .iter()
        .filter(|alert| alert.event != "retracted" && alert.event != "cleared")
        .count();
    let pr_counts = alerts
        .iter()
        .filter(|alert| {
            alert.signature.starts_with("guard:") || alert.signature.starts_with("blocker:")
        })
        .map(|alert| (alert.signature.clone(), count_distinct_prs(&alert.examples)))
        .collect::<BTreeMap<_, _>>();
    let counts = json!({
        "ownerless": ownerless.len(),
        "reopened": reopened.len(),
        "regressed": regressed.len(),
    });
    let control = json!({
        "open_ids": open_ids,
        "malformed_lines": malformed,
        "pr_counts": pr_counts,
        "max_unowned_min": max_unowned_min,
    });
    if json_mode {
        let payload = json!({"ownerless": ownerless, "reopened": reopened, "regressed": regressed, "counts": counts, "control": control});
        serde_json::to_writer_pretty(&mut *stdout, &payload)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        writeln!(stdout).map_err(|error| CliFailure::new(1, error.to_string()))?;
    } else {
        writeln!(stdout, "open ids: {open_ids}; malformed lines: {malformed}")
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        writeln!(stdout, "ownerless: {}", ownerless.len())
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        for finding in ownerless.iter().chain(&reopened).chain(&regressed) {
            writeln!(
                stdout,
                "{} {} {}",
                finding.id,
                finding.signature,
                finding.state.as_deref().unwrap_or("ownerless")
            )
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        }
        writeln!(
            stdout,
            "reopened: {}; regressed: {}",
            reopened.len(),
            regressed.len()
        )
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    if ownerless.is_empty() && reopened.is_empty() && regressed.is_empty() {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::from(1))
    }
}

fn parse_time(text: &str, label: &str) -> Result<DateTime<Utc>, String> {
    text.parse::<DateTime<Utc>>()
        .map_err(|error| format!("invalid {label} timestamp: {error}"))
}

fn read_alerts(path: &Path) -> Result<(Vec<Alert>, usize), String> {
    let text = fs::read_to_string(path).map_err(|error| format!("read alerts: {error}"))?;
    let mut newest = BTreeMap::<String, Alert>::new();
    let mut first_seen = BTreeMap::<String, DateTime<Utc>>::new();
    let mut malformed = 0;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let record = match serde_json::from_str::<AlertRecord>(line) {
            Ok(record) if !record.id.trim().is_empty() => record,
            _ => {
                malformed += 1;
                continue;
            }
        };
        let seen = record.first_seen.unwrap_or(record.at);
        first_seen
            .entry(record.id.clone())
            .and_modify(|value| *value = (*value).min(seen))
            .or_insert(seen);
        let alert = Alert {
            id: record.id.clone(),
            event: record.event,
            signature: record.signature,
            at: record.at,
            last_seen: record.last_seen,
            first_seen: seen,
            examples: record.examples.unwrap_or_default(),
        };
        if newest.get(&record.id).is_none_or(|old| alert.at >= old.at) {
            newest.insert(record.id, alert);
        }
    }
    let mut alerts = newest.into_values().collect::<Vec<_>>();
    for alert in &mut alerts {
        if let Some(first) = first_seen.get(&alert.id) {
            alert.first_seen = *first;
        }
    }
    Ok((alerts, malformed))
}

fn read_owners(path: &Path) -> Result<BTreeMap<String, OwnerRow>, String> {
    let text = fs::read_to_string(path).map_err(|error| format!("read owners: {error}"))?;
    let mut lines = text.lines();
    let header = lines
        .next()
        .ok_or_else(|| "owner ledger is empty".to_owned())?;
    let columns = header.split('\t').collect::<Vec<_>>();
    let index = |name: &str| {
        columns
            .iter()
            .position(|column| *column == name)
            .ok_or_else(|| format!("owner ledger missing {name} column"))
    };
    let id_i = index("alert-id")?;
    let owner_i = index("owner")?;
    let state_i = index("state")?;
    let since_i = index("state_since")?;
    let mut rows = BTreeMap::new();
    for (line_no, line) in lines.enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let fields = line.split('\t').collect::<Vec<_>>();
        let get = |index: usize| fields.get(index).copied().unwrap_or("");
        let id = get(id_i).trim();
        if id.is_empty() {
            return Err(format!("owner ledger line {} has no alert-id", line_no + 2));
        }
        let state_since = parse_time(get(since_i).trim(), "state_since")?;
        if rows.contains_key(id) {
            return Err(format!(
                "owner ledger line {} duplicates alert-id {id}",
                line_no + 2
            ));
        }
        rows.insert(
            id.to_owned(),
            OwnerRow {
                owner: get(owner_i).to_owned(),
                state: get(state_i).to_owned(),
                state_since,
            },
        );
    }
    Ok(rows)
}

fn finding(
    alert: &Alert,
    row: Option<&OwnerRow>,
    state: Option<&str>,
    now: DateTime<Utc>,
) -> Finding {
    Finding {
        id: alert.id.clone(),
        signature: alert.signature.clone(),
        state: state
            .map(str::to_owned)
            .or_else(|| row.map(|row| row.state.clone())),
        owner: row.map(|row| row.owner.clone()),
        first_seen: alert.first_seen.to_rfc3339(),
        last_seen: alert.last_seen.to_rfc3339(),
        age_min: (now - alert.first_seen).num_minutes(),
        recurrence_signature: format!("ownerless-alert:{}", alert.id),
    }
}

/// Count distinct repository/PR pairs in recurrence examples.
pub(super) fn count_distinct_prs(examples: &[String]) -> usize {
    let pattern = Regex::new(r"https?://github\.com/([^/\s]+/[^/\s]+)/pull/(\d+)")
        .expect("static PR URL pattern");
    examples
        .iter()
        .filter_map(|example| pattern.captures(example))
        .map(|capture| format!("{}#{}", &capture[1], &capture[2]))
        .collect::<BTreeSet<_>>()
        .len()
}

#[cfg(test)]
mod tests {
    use std::process::ExitCode;

    use serde_json::Value;
    use tempfile::tempdir;

    use super::{count_distinct_prs, owners_command};

    #[test]
    fn recurrence_examples_count_distinct_prs() {
        assert_eq!(
            count_distinct_prs(&[
                "https://github.com/o/a/pull/1".to_owned(),
                "https://github.com/o/a/pull/1".to_owned(),
                "https://github.com/o/a/pull/2".to_owned(),
                "https://github.com/o/b/pull/1".to_owned(),
            ]),
            3
        );
    }

    fn run(alerts: &str, owners: &str, now: &str) -> (ExitCode, Value) {
        let temp = tempdir().expect("temporary fixture");
        let alerts_path = temp.path().join("alerts.jsonl");
        let owners_path = temp.path().join("owners.tsv");
        std::fs::write(&alerts_path, alerts).expect("alerts fixture");
        std::fs::write(&owners_path, owners).expect("owners fixture");
        let mut output = Vec::new();
        let code = owners_command(&alerts_path, &owners_path, Some(now), 60, true, &mut output)
            .expect("owner report");
        (code, serde_json::from_slice(&output).expect("JSON report"))
    }

    const HEADER: &str = "alert-id\tclass\towner\tstate\tstate_since\tevidence\n";

    #[test]
    fn age_threshold_and_retracted_controls() {
        let alerts = r#"{"id":"old","event":"raised","signature":"guard:x","at":"2026-12-15T00:00:00Z","first_seen":"2026-12-15T00:00:00Z","last_seen":"2026-12-15T00:00:00Z"}
{"id":"new","event":"raised","signature":"guard:x","at":"2026-12-15T00:02:00Z","first_seen":"2026-12-15T00:02:00Z","last_seen":"2026-12-15T00:02:00Z"}
{"id":"gone","event":"raised","signature":"guard:x","at":"2026-12-15T00:00:00Z","first_seen":"2026-12-15T00:00:00Z","last_seen":"2026-12-15T00:00:00Z"}
{"id":"gone","event":"retracted","signature":"guard:x","at":"2026-12-15T02:00:00Z","first_seen":"2026-12-15T00:00:00Z","last_seen":"2026-12-15T00:00:00Z"}
"#;
        let (code, report) = run(alerts, HEADER, "2026-12-15T01:01:00Z");
        assert_eq!(code, ExitCode::from(1));
        assert_eq!(report["ownerless"].as_array().expect("ownerless").len(), 1);
        assert_eq!(report["ownerless"][0]["id"], "old");
        assert_eq!(report["control"]["open_ids"], 2);
    }

    #[test]
    fn last_seen_controls_reopen_and_regression() {
        let alerts = r#"{"id":"closed","event":"updated","signature":"blocker:x","at":"2026-12-15T02:00:00Z","first_seen":"2026-12-15T00:00:00Z","last_seen":"2026-12-15T00:30:00Z"}
{"id":"regressed","event":"updated","signature":"blocker:y","at":"2026-12-15T02:00:00Z","first_seen":"2026-12-15T00:00:00Z","last_seen":"2026-12-15T01:00:00Z"}
"#;
        let owners = format!(
            "{HEADER}closed\tC\towner\tclosed\t2026-12-15T00:45:00Z\te\nregressed\tC\towner\tfixed-verify\t2026-12-15T00:45:00Z\te\n"
        );
        let (code, report) = run(alerts, &owners, "2026-12-15T02:01:00Z");
        assert_eq!(code, ExitCode::from(1));
        assert!(report["reopened"].as_array().expect("reopened").is_empty());
        assert_eq!(report["regressed"][0]["id"], "regressed");
    }

    fn raised(id: &str, last_seen: &str) -> String {
        format!(
            "{{\"id\":\"{id}\",\"event\":\"raised\",\"signature\":\"x\",\"at\":\"2026-12-15T00:00:00Z\",\"first_seen\":\"2026-12-15T00:00:00Z\",\"last_seen\":\"{last_seen}\"}}\n"
        )
    }

    fn ended(event: &str) -> String {
        format!(
            "{{\"id\":\"{event}\",\"event\":\"{event}\",\"signature\":\"x\",\"at\":\"2026-12-15T00:00:00Z\",\"first_seen\":\"2026-12-15T00:00:00Z\",\"last_seen\":\"2026-12-15T02:00:00Z\"}}\n"
        )
    }

    fn ids(report: &Value, key: &str) -> Vec<String> {
        report[key]
            .as_array()
            .expect("finding list")
            .iter()
            .map(|finding| finding["id"].as_str().expect("id").to_owned())
            .collect()
    }

    #[test]
    fn a_closed_row_seen_after_its_state_since_is_reopened() {
        let alerts =
            raised("again", "2026-12-15T01:00:00Z") + &raised("quiet", "2026-12-15T00:30:00Z");
        let owners = format!(
            "{HEADER}again\tC\towner\tclosed\t2026-12-15T00:45:00Z\te\nquiet\tC\towner\tclosed\t2026-12-15T00:45:00Z\te\n"
        );
        let (code, report) = run(&alerts, &owners, "2026-12-15T01:30:00Z");
        assert_eq!(code, ExitCode::from(1));
        assert_eq!(ids(&report, "reopened"), ["again"]);
        assert_eq!(report["reopened"][0]["state"], "reopened");
    }

    #[test]
    fn a_row_without_a_real_owner_or_needing_triage_is_ownerless() {
        let alerts = ["blank", "unassigned", "none", "triage", "owned", "shut"]
            .iter()
            .map(|id| raised(id, "2026-12-15T00:00:00Z"))
            .collect::<String>();
        let owners = format!(
            "{HEADER}blank\tC\t\topen\t2026-12-15T00:00:00Z\te\n\
             unassigned\tC\tUnassigned\topen\t2026-12-15T00:00:00Z\te\n\
             none\tC\tNONE\topen\t2026-12-15T00:00:00Z\te\n\
             triage\tC\tsomeone\tneeds-triage\t2026-12-15T00:00:00Z\te\n\
             owned\tC\tsomeone\topen\t2026-12-15T00:00:00Z\te\n\
             shut\tC\t\tclosed\t2026-12-15T00:00:00Z\te\n"
        );
        let (code, report) = run(&alerts, &owners, "2026-12-15T03:00:00Z");
        assert_eq!(code, ExitCode::from(1));
        assert_eq!(
            ids(&report, "ownerless"),
            ["blank", "none", "triage", "unassigned"]
        );
        assert!(ids(&report, "reopened").is_empty());
    }

    #[test]
    fn a_cleared_or_retracted_alert_with_a_ledger_row_is_skipped() {
        let alerts = ended("cleared") + &ended("retracted");
        let owners = format!(
            "{HEADER}cleared\tC\t\tclosed\t2026-12-15T00:30:00Z\te\nretracted\tC\t\topen\t2026-12-15T00:30:00Z\te\n"
        );
        let (code, report) = run(&alerts, &owners, "2026-12-15T03:00:00Z");
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(ids(&report, "ownerless").is_empty());
        assert!(ids(&report, "reopened").is_empty());
    }

    fn owner_ledger_error(owners: &str) -> String {
        let temp = tempdir().expect("temporary fixture");
        let alerts_path = temp.path().join("alerts.jsonl");
        let owners_path = temp.path().join("owners.tsv");
        std::fs::write(&alerts_path, raised("a", "2026-12-15T00:00:00Z")).expect("alerts fixture");
        std::fs::write(&owners_path, owners).expect("owners fixture");
        let mut output = Vec::new();
        owners_command(
            &alerts_path,
            &owners_path,
            Some("2026-12-15T01:00:00Z"),
            60,
            true,
            &mut output,
        )
        .expect_err("a bad owner ledger must fail")
        .message()
        .to_owned()
    }

    #[test]
    fn a_ledger_without_state_since_is_refused() {
        let error =
            owner_ledger_error("alert-id\tclass\towner\tstate\tevidence\na\tC\to\topen\te\n");
        assert_eq!(error, "owner ledger missing state_since column");
    }

    #[test]
    fn a_bad_state_since_timestamp_is_refused() {
        let error = owner_ledger_error(&format!("{HEADER}a\tC\to\topen\tyesterday\te\n"));
        assert!(
            error.starts_with("invalid state_since timestamp"),
            "{error}"
        );
    }

    #[test]
    fn a_duplicate_ledger_id_is_refused() {
        let error = owner_ledger_error(&format!(
            "{HEADER}a\tC\to\topen\t2026-12-15T00:00:00Z\te\na\tC\to\topen\t2026-12-15T00:00:00Z\te\n"
        ));
        assert_eq!(error, "owner ledger line 3 duplicates alert-id a");
    }

    #[test]
    fn malformed_input_is_reported() {
        let (code, report) = run(
            "not json\n{\"id\":\"ok\",\"event\":\"raised\",\"signature\":\"x\",\"at\":\"2026-12-15T00:00:00Z\",\"last_seen\":\"2026-12-15T00:00:00Z\"}\n",
            HEADER,
            "2026-12-15T00:01:00Z",
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(report["control"]["malformed_lines"], 1);
    }

    #[test]
    fn all_malformed_input_is_instrument_blind() {
        let temp = tempdir().expect("temporary fixture");
        let alerts_path = temp.path().join("alerts.jsonl");
        let owners_path = temp.path().join("owners.tsv");
        std::fs::write(&alerts_path, "not json\n").expect("alerts fixture");
        std::fs::write(&owners_path, HEADER).expect("owners fixture");
        let mut output = Vec::new();
        let error = owners_command(
            &alerts_path,
            &owners_path,
            Some("2026-12-15T00:01:00Z"),
            60,
            true,
            &mut output,
        )
        .expect_err("all malformed input must fail");
        assert_eq!(
            error.message(),
            "instrument blind: all alert records were malformed (1 lines)"
        );
    }
}
