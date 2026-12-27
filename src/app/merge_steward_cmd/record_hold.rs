//! Delay ledger-only pull requests while another pull request occupies the
//! merge queue.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::Value;

use super::{GitHubActions, ObservedPr, RepoObservation, StewardLedger, gh_json};

pub(super) const CONFIG_KEY: &str = "merge_steward.record_hold";
const STATE_PREFIX: &str = "record_hold|";
const NOTICE_PREFIX: &str = "record_hold_notice|";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct Settings {
    repos: BTreeMap<String, Result<RepoSetting, String>>,
    error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub(super) struct RepoSetting {
    pub(super) enabled: bool,
    pub(super) branches: Vec<String>,
    pub(super) paths: Vec<String>,
    pub(super) release_branches: Vec<String>,
    pub(super) max_wait_minutes: i64,
}

impl Settings {
    pub(super) fn from_machine_global(global_dir: &Path) -> Self {
        match crate::config::LoadedConfig::load_machine_global_from_dir(global_dir.to_path_buf()) {
            Ok(config) => Self::from_value(config.get(CONFIG_KEY)),
            Err(error) => Self {
                error: Some(format!("{CONFIG_KEY} unreadable: {error}")),
                ..Self::default()
            },
        }
    }

    pub(super) fn from_value(value: Option<&toml::Value>) -> Self {
        let Some(value) = value else {
            return Self::default();
        };
        let Some(table) = value.as_table() else {
            return Self {
                error: Some(format!("{CONFIG_KEY} must be a table keyed by owner/name")),
                ..Self::default()
            };
        };
        Self {
            repos: table
                .iter()
                .map(|(repo, value)| (repo.to_ascii_lowercase(), parse_repo(repo, value)))
                .collect(),
            error: None,
        }
    }

    fn for_repo(&self, repo: &str) -> Option<Result<&RepoSetting, String>> {
        if let Some(error) = &self.error {
            return Some(Err(error.clone()));
        }
        self.repos
            .get(&repo.to_ascii_lowercase())
            .map(|v| v.as_ref().map_err(Clone::clone))
    }
}

fn parse_repo(repo: &str, value: &toml::Value) -> Result<RepoSetting, String> {
    let at = format!("{CONFIG_KEY}.\"{repo}\"");
    let table = value
        .as_table()
        .ok_or_else(|| format!("{at} must be a table"))?;
    let enabled = table
        .get("enabled")
        .and_then(toml::Value::as_bool)
        .unwrap_or(false);
    if !enabled {
        return Ok(RepoSetting {
            enabled,
            branches: Vec::new(),
            paths: Vec::new(),
            release_branches: Vec::new(),
            max_wait_minutes: 360,
        });
    }
    let list = |name: &str| -> Result<Vec<String>, String> {
        let Some(items) = table.get(name).and_then(toml::Value::as_array) else {
            return Err(format!("{at}.{name} must be a list"));
        };
        let mut result = Vec::new();
        for item in items {
            let Some(text) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return Err(format!("{at}.{name} must contain strings"));
            };
            result.push(if text.ends_with('/') {
                text.to_owned()
            } else {
                format!("{text}/")
            });
        }
        if result.is_empty() {
            return Err(format!("{at}.{name} must not be empty"));
        }
        Ok(result)
    };
    let branches = list("branches")?;
    let paths = list("paths")?;
    let release_branches = list("release_branches")?;
    let max_wait_minutes = table
        .get("max_wait_minutes")
        .and_then(toml::Value::as_integer)
        .unwrap_or(360);
    if !(1..=7 * 24 * 60).contains(&max_wait_minutes) {
        return Err(format!("{at}.max_wait_minutes must be 1 to 10080"));
    }
    for path in &paths {
        if path.starts_with('/')
            || path
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..")
        {
            return Err(format!("{at}.paths contains an unsafe folder"));
        }
    }
    Ok(RepoSetting {
        enabled,
        branches,
        paths,
        release_branches,
        max_wait_minutes,
    })
}

pub(super) enum Outcome {
    Admit(Option<String>),
    Hold(String),
}

pub(super) fn take_notice(ledger: &mut StewardLedger, repo: &str, number: u64) -> Option<String> {
    ledger.wake_records.remove(&format!(
        "{NOTICE_PREFIX}{}#{number}",
        repo.to_ascii_lowercase()
    ))
}

/// Apply the record hold immediately before enqueueing an otherwise admitted PR.
pub(super) fn check(
    actions: &GitHubActions,
    observation: &RepoObservation,
    pr: &ObservedPr,
    ledger: &mut StewardLedger,
    global_dir: &Path,
    now: DateTime<Utc>,
) -> Outcome {
    let settings = Settings::from_machine_global(global_dir);
    let setting = match settings.for_repo(&observation.repo) {
        None => return Outcome::Admit(None),
        Some(Err(error)) => {
            return admit_notice(
                ledger,
                observation,
                pr,
                format!("record_hold_unreadable:{error}"),
            );
        }
        Some(Ok(setting)) if !setting.enabled => return Outcome::Admit(None),
        Some(Ok(setting)) => setting,
    };
    if pr.fact.cross_repository != Some(false)
        || !setting.branches.iter().any(|b| b == &pr.fact.head_branch)
    {
        return Outcome::Admit(None);
    }
    let files = match changed_files(actions, &observation.repo, pr.fact.number) {
        Ok(files)
            if !files.is_empty()
                && files
                    .iter()
                    .all(|p| setting.paths.iter().any(|root| below(p, root))) =>
        {
            files
        }
        Ok(_) => return Outcome::Admit(None),
        Err(error) => {
            return admit_notice(
                ledger,
                observation,
                pr,
                format!("record_hold_unreadable:files:{error}"),
            );
        }
    };
    let (_, positions, _, _) =
        match super::merge_queue_snapshot(actions, &observation.repo, &observation.base) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                return admit_notice(
                    ledger,
                    observation,
                    pr,
                    format!("record_hold_unreadable:queue:{error}"),
                );
            }
        };
    let Some(ahead) = positions
        .keys()
        .copied()
        .find(|number| *number != pr.fact.number)
    else {
        return Outcome::Admit(None);
    };
    if observation.prs.iter().any(|other| {
        setting
            .release_branches
            .iter()
            .any(|branch| branch == &other.fact.head_branch)
            && other.fact.cross_repository == Some(false)
    }) {
        return admit_notice(ledger, observation, pr, "record_hold_release".to_owned());
    }
    if pr
        .fact
        .labels
        .iter()
        .any(|label| label.eq_ignore_ascii_case("release-needs-records"))
    {
        return admit_notice(ledger, observation, pr, "record_hold_release".to_owned());
    }
    let key = format!(
        "{STATE_PREFIX}{}#{}",
        observation.repo.to_ascii_lowercase(),
        pr.fact.number
    );
    let first = ledger
        .wake_records
        .get(&key)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc));
    let first = first.unwrap_or_else(|| {
        let value = now.to_rfc3339();
        ledger.wake_records.insert(key.clone(), value);
        now
    });
    let until = first + Duration::minutes(setting.max_wait_minutes);
    if now >= until {
        ledger.wake_records.remove(&key);
        return admit_notice(ledger, observation, pr, "record_hold_max_wait".to_owned());
    }
    let _ = files;
    Outcome::Hold(format!(
        "held_record_pr:queue_has:#{ahead}:until:{}",
        until.to_rfc3339()
    ))
}

fn admit_notice(
    ledger: &mut StewardLedger,
    observation: &RepoObservation,
    pr: &ObservedPr,
    notice: String,
) -> Outcome {
    ledger.wake_records.insert(
        format!(
            "{NOTICE_PREFIX}{}#{}",
            observation.repo.to_ascii_lowercase(),
            pr.fact.number
        ),
        notice.clone(),
    );
    Outcome::Admit(Some(notice))
}

fn below(path: &str, root: &str) -> bool {
    if path.split('/').any(|part| part == "." || part == "..") {
        return false;
    }
    path.starts_with(root)
        && path.len() > root.len()
        && path.as_bytes().get(root.len() - 1) == Some(&b'/')
}

fn changed_files(actions: &GitHubActions, repo: &str, number: u64) -> Result<Vec<String>, String> {
    let mut result = Vec::new();
    for page in 1..=10 {
        let value = gh_json(
            actions,
            &[
                "api".to_owned(),
                format!("repos/{repo}/pulls/{number}/files?per_page=100&page={page}"),
            ],
            "record pull request files",
        )?;
        let Some(rows) = value.as_array() else {
            return Err("file list was not an array".to_owned());
        };
        for row in rows {
            let Some(name) = row.get("filename").and_then(Value::as_str) else {
                return Err("file row missing filename".to_owned());
            };
            result.push(name.to_owned());
            if let Some(old) = row.get("previous_filename").and_then(Value::as_str) {
                result.push(old.to_owned());
            }
        }
        if rows.len() < 100 {
            return Ok(result);
        }
    }
    Err("file list was truncated".to_owned())
}

#[cfg(test)]
mod tests {
    use super::{Settings, below};
    #[test]
    fn paths_are_component_bounded() {
        assert!(below("records/ledger/x", "records/ledger/"));
        assert!(!below("records/ledger-old/x", "records/ledger/"));
        assert!(!below("records/ledger/../x", "records/ledger/"));
    }

    #[test]
    fn absent_and_disabled_settings_are_inert() {
        assert_eq!(Settings::from_value(None), Settings::default());
        let value: toml::Value = toml::from_str(
            "[\"acme/app\"]\nenabled = false\nbranches = [\"automation/ledger\"]\npaths = [\"records/ledger/\"]\nrelease_branches = [\"automation/version-bump\"]\n",
        )
        .unwrap();
        let settings = Settings::from_value(Some(&value));
        assert!(settings.for_repo("acme/app").unwrap().unwrap().enabled == false);
    }

    #[test]
    fn malformed_configuration_is_represented_as_an_error() {
        let value: toml::Value = toml::from_str("[\"acme/app\"]\nenabled = true\n").unwrap();
        assert!(settings_error(&value));
    }

    fn settings_error(value: &toml::Value) -> bool {
        Settings::from_value(Some(value))
            .for_repo("acme/app")
            .unwrap()
            .is_err()
    }
}
