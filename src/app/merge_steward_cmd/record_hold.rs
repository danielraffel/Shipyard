//! Delay ledger-only pull requests while another pull request occupies the
//! merge queue.

use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::Value;

use super::{GitHubActions, ObservedPr, RepoObservation, StewardLedger, gh_json};

const CONFIG_KEY: &str = "merge_steward.record_hold";
const STATE_PREFIX: &str = "record_hold|";
const MAX_PAGES: u32 = 30;
pub(super) const HELD_PREFIX: &str = "held_record_pr:";

#[derive(Deserialize)]
struct RepoSetting {
    branches: Vec<String>,
    paths: Vec<String>,
    release_branches: Vec<String>,
    #[serde(default = "default_wait")]
    max_wait_minutes: i64,
}

const fn default_wait() -> i64 {
    360
}

fn read_setting(global_dir: &Path, repo: &str) -> Result<Option<RepoSetting>, ()> {
    let config =
        crate::config::LoadedConfig::load_machine_global_from_dir(global_dir.to_path_buf())
            .map_err(|_| ())?;
    let Some(value) = config.get(CONFIG_KEY) else {
        return Ok(None);
    };
    let mut matches = value
        .as_table()
        .ok_or(())?
        .iter()
        .filter(|(slug, _)| slug.eq_ignore_ascii_case(repo));
    let Some((_, value)) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err(());
    }
    match value.get("enabled").and_then(toml::Value::as_bool) {
        Some(false) => return Ok(None),
        Some(true) => {}
        None => return Err(()),
    }
    let mut setting: RepoSetting = value.clone().try_into().map_err(|_| ())?;
    let valid_list = |list: &[String]| {
        !list.is_empty()
            && list
                .iter()
                .all(|text| !text.is_empty() && text.trim() == text)
    };
    if !valid_list(&setting.branches)
        || !valid_list(&setting.paths)
        || !valid_list(&setting.release_branches)
        || !(1..=360).contains(&setting.max_wait_minutes)
    {
        return Err(());
    }
    for path in &mut setting.paths {
        if !safe_path(path.strip_suffix('/').unwrap_or(path)) {
            return Err(());
        }
        if !path.ends_with('/') {
            path.push('/');
        }
    }
    Ok(Some(setting))
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Outcome {
    Admit(Option<String>),
    Hold(String),
}

pub(super) fn with_notice(result: Option<String>, notice: String) -> String {
    match result {
        Some(result) => format!("{result},{notice}"),
        None => notice,
    }
}

fn unreadable(input: &str) -> Outcome {
    Outcome::Admit(Some(format!("record_hold_unreadable:{input}")))
}

/// A missing ledger path denotes a dry run. It can show the proposed hold.
pub(super) fn check(
    actions: &GitHubActions,
    observation: &RepoObservation,
    pr: &ObservedPr,
    ledger: &mut StewardLedger,
    global_dir: &Path,
    ledger_path: Option<&Path>,
    now: DateTime<Utc>,
) -> Outcome {
    if !observation.merge_queue {
        return Outcome::Admit(None);
    }
    let setting = match read_setting(global_dir, &observation.repo) {
        Ok(None) => return Outcome::Admit(None),
        Ok(Some(setting)) => setting,
        Err(()) => return unreadable("config"),
    };
    if pr.fact.head_branch.is_empty() {
        return unreadable("head_branch");
    }
    if !setting.branches.contains(&pr.fact.head_branch) {
        return Outcome::Admit(None);
    }
    match pr.fact.cross_repository {
        Some(false) => {}
        Some(true) => return Outcome::Admit(None),
        None => return unreadable("head_repository"),
    }
    let number = pr.fact.number;
    let repo = &observation.repo;
    let actions = &actions.clone().with_repo_override(repo);
    let detail = match pull_detail(actions, repo, number, &pr.fact.head_sha) {
        Ok(detail) => detail,
        Err(input) => return unreadable(input),
    };
    match ledger_only(actions, repo, number, detail.changed_files, &setting.paths) {
        Ok(true) => {}
        Ok(false) => return Outcome::Admit(None),
        Err(()) => return unreadable("files"),
    }
    let Ok((true, positions, _, _)) = super::merge_queue_snapshot(actions, repo, &observation.base)
    else {
        return unreadable("queue");
    };
    let Some((&other, _)) = positions
        .iter()
        .filter(|(other, _)| **other != number)
        .min_by_key(|(_, position)| *position)
    else {
        return Outcome::Admit(None);
    };
    if detail.release_label {
        return Outcome::Admit(Some("record_hold_release".to_owned()));
    }
    match open_release(actions, repo, &observation.base, &setting.release_branches) {
        Ok(true) => return Outcome::Admit(Some("record_hold_release".to_owned())),
        Ok(false) => {}
        Err(()) => return unreadable("releases"),
    }
    let key = format!("{STATE_PREFIX}{}#{number}", repo.to_ascii_lowercase());
    let first = match ledger.wake_records.get(&key) {
        Some(value) => match value.parse::<DateTime<Utc>>() {
            Ok(first) if first <= now => first,
            _ => return unreadable("state"),
        },
        None => now,
    };
    let until = first + Duration::minutes(setting.max_wait_minutes);
    if now >= until {
        return Outcome::Admit(Some("record_hold_max_wait".to_owned()));
    }
    if let Some(path) = ledger_path {
        let new = !ledger.wake_records.contains_key(&key);
        if new {
            ledger.wake_records.insert(key.clone(), first.to_rfc3339());
        }
        if super::save_ledger(path, ledger).is_err() {
            if new {
                ledger.wake_records.remove(&key);
            }
            return unreadable("state");
        }
    }
    Outcome::Hold(format!(
        "{HELD_PREFIX}queue_has:#{other}:until:{}",
        until.to_rfc3339()
    ))
}

pub(super) fn prune(
    actions: &GitHubActions,
    observation: &RepoObservation,
    ledger: &mut StewardLedger,
    deadline: Option<std::time::Instant>,
) {
    let repo = &observation.repo;
    let prefix = format!("{STATE_PREFIX}{}#", repo.to_ascii_lowercase());
    let actions = &actions.clone().with_repo_override(repo);
    ledger.wake_records.retain(|key, _| {
        if super::pass_budget::deadline_passed(deadline) {
            return true;
        }
        let Some(number) = key
            .strip_prefix(&prefix)
            .and_then(|n| n.parse::<u64>().ok())
        else {
            return true;
        };
        observation.prs.iter().any(|pr| pr.fact.number == number)
            || !matches!(
                gh_json(
                    actions,
                    &["api".to_owned(), format!("repos/{repo}/pulls/{number}")],
                    "record pull request state",
                )
                .ok()
                .as_ref()
                .and_then(|row| row.get("state"))
                .and_then(Value::as_str),
                Some("closed")
            )
    });
}

fn safe_path(path: &str) -> bool {
    !path.split('/').any(|part| matches!(part, "" | "." | ".."))
}

struct PullDetail {
    changed_files: u64,
    release_label: bool,
}

fn pull_detail(
    actions: &GitHubActions,
    repo: &str,
    number: u64,
    head: &str,
) -> Result<PullDetail, &'static str> {
    let row = gh_json(
        actions,
        &["api".to_owned(), format!("repos/{repo}/pulls/{number}")],
        "record pull request",
    )
    .map_err(|_| "pull_request")?;
    if row.pointer("/head/sha").and_then(Value::as_str) != Some(head)
        || row.get("state").and_then(Value::as_str) != Some("open")
    {
        return Err("pull_request");
    }
    let changed_files = row
        .get("changed_files")
        .and_then(Value::as_u64)
        .ok_or("files")?;
    let labels = row
        .get("labels")
        .and_then(Value::as_array)
        .ok_or("labels")?;
    let mut release_label = false;
    for label in labels {
        let name = label.get("name").and_then(Value::as_str).ok_or("labels")?;
        release_label |= name.eq_ignore_ascii_case("release-needs-records");
    }
    Ok(PullDetail {
        changed_files,
        release_label,
    })
}

fn ledger_only(
    actions: &GitHubActions,
    repo: &str,
    number: u64,
    expected: u64,
    paths: &[String],
) -> Result<bool, ()> {
    if expected == 0 {
        return Ok(false);
    }
    if expected > u64::from(MAX_PAGES) * 100 {
        return Err(());
    }
    let below = |path: &str| safe_path(path) && paths.iter().any(|root| path.starts_with(root));
    let mut seen = std::collections::BTreeSet::new();
    for page in 1..=MAX_PAGES {
        let value = gh_json(
            actions,
            &[
                "api".to_owned(),
                format!("repos/{repo}/pulls/{number}/files?per_page=100&page={page}"),
            ],
            "record pull request files",
        )
        .map_err(|_| ())?;
        let rows = value.as_array().ok_or(())?;
        for row in rows {
            let name = row.get("filename").and_then(Value::as_str).ok_or(())?;
            if !seen.insert(name.to_owned()) {
                return Err(());
            }
            let status = row.get("status").and_then(Value::as_str).ok_or(())?;
            let old = match row.get("previous_filename") {
                Some(value) => Some(value.as_str().ok_or(())?),
                None if status == "renamed" => return Err(()),
                None => None,
            };
            if !below(name) || old.is_some_and(|old| !below(old)) {
                return Ok(false);
            }
        }
        let read = seen.len() as u64;
        if read > expected || rows.len() > 100 {
            return Err(());
        }
        if read == expected {
            return Ok(true);
        }
        if rows.len() < 100 {
            return Err(());
        }
    }
    Err(())
}

fn open_release(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
    branches: &[String],
) -> Result<bool, ()> {
    for page in 1..=MAX_PAGES {
        let value = gh_json(
            actions,
            &[
                "api".to_owned(),
                format!("repos/{repo}/pulls?state=open&per_page=100&page={page}"),
            ],
            "open release pull requests",
        )
        .map_err(|_| ())?;
        let rows = value.as_array().ok_or(())?;
        for row in rows {
            let head_repo = match row.pointer("/head/repo/full_name").and_then(Value::as_str) {
                Some(repo) => repo,
                None if row.pointer("/head/repo").is_some_and(Value::is_null) => continue,
                None => return Err(()),
            };
            let branch = row.pointer("/head/ref").and_then(Value::as_str).ok_or(())?;
            let row_base = row.pointer("/base/ref").and_then(Value::as_str).ok_or(())?;
            if head_repo == repo
                && row_base == base
                && branches.iter().any(|release| release == branch)
            {
                return Ok(true);
            }
        }
        if rows.len() < 100 {
            return Ok(false);
        }
    }
    Err(())
}
