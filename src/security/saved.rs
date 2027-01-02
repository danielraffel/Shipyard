//! The result this host last gathered, one private file per repository under
//! `<state>/security/`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::delivery::{self, DeliveryState, FindingId, ScanKey};
use super::{RepoReport, Source, SourceState};

/// Versioned name of the saved document.
pub const SAVED_SCHEMA: &str = "shipyard-security-saved/v1";

/// One of the report's four sources.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// Dependabot alerts.
    Dependabot,
    /// Code-scanning alerts.
    CodeScanning,
    /// Scan health.
    Scans,
    /// Pinned sources.
    Pins,
}

impl SourceKind {
    /// Name used in human output.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Dependabot => "Dependabot",
            Self::CodeScanning => "code scanning",
            Self::Scans => "scans",
            Self::Pins => "pinned sources",
        }
    }
}

/// How much of a source the gather read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedState {
    /// Read to the end.
    Ok,
    /// Some of it was read.
    Partial,
    /// Nothing was read.
    Unavailable,
    /// The repository does not have this feature turned on.
    NotSetUp,
}

impl SavedState {
    /// Whether reading again soon could help.
    #[must_use]
    pub fn worth_retrying(self) -> bool {
        matches!(self, Self::Partial | Self::Unavailable)
    }
}

/// GitHub's answers, status and message, that mean a feature is not on. A
/// plain "Not Found" or a refused permission is an outage, not this.
const NOT_SET_UP: &[(&str, &str)] = &[
    ("HTTP 403:", "Dependabot alerts are disabled"),
    ("HTTP 403:", "Code scanning is not enabled"),
    ("HTTP 403:", "Code Security must be enabled"),
    ("HTTP 403:", "Advanced Security must be enabled"),
    ("HTTP 404:", "no analysis found"),
    ("no analysis recorded for ", ""),
];

/// One source's saved answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSnapshot {
    /// How much was read.
    pub state: SavedState,
    /// Open findings among what was read.
    pub open: usize,
}

fn snapshot<T>(source: &Source<T>, open: usize) -> SourceSnapshot {
    let detail = source.detail.as_deref().unwrap_or_default();
    let state = match source.state {
        SourceState::Ok => SavedState::Ok,
        SourceState::Partial => SavedState::Partial,
        SourceState::Unavailable
            if NOT_SET_UP
                .iter()
                .any(|(start, part)| detail.starts_with(start) && detail.contains(part)) =>
        {
            SavedState::NotSetUp
        }
        SourceState::Unavailable => SavedState::Unavailable,
    };
    SourceSnapshot { state, open }
}

/// What one gather saw.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    /// When the reads were made.
    pub gathered_at: DateTime<Utc>,
    /// Each source.
    pub sources: BTreeMap<SourceKind, SourceSnapshot>,
    /// Open findings among what was read.
    #[serde(default)]
    pub open_ids: BTreeSet<FindingId>,
    /// Scan configurations seen healthy.
    #[serde(default)]
    pub healthy_scans: BTreeSet<ScanKey>,
}

impl Observation {
    /// Reduce a report to states and counts.
    #[must_use]
    pub fn of(report: &RepoReport, gathered_at: DateTime<Utc>) -> Self {
        let [dependabot, code, scans, pins] = report.open_by_source();
        let sources = [
            (
                SourceKind::Dependabot,
                snapshot(&report.dependabot, dependabot),
            ),
            (
                SourceKind::CodeScanning,
                snapshot(&report.code_scanning, code),
            ),
            (SourceKind::Scans, snapshot(&report.scans, scans)),
            (
                SourceKind::Pins,
                snapshot(&report.known_vulnerabilities, pins),
            ),
        ];
        let (open_ids, healthy_scans) = delivery::findings(report);
        Self {
            gathered_at,
            sources: sources.into(),
            open_ids,
            healthy_scans,
        }
    }

    /// Open findings across sources.
    #[must_use]
    pub fn open(&self) -> usize {
        self.sources.values().map(|source| source.open).sum()
    }
}

/// A saved result older than this cannot be relied on.
const MAX_AGE_DAYS: i64 = 3;

/// Whether a result gathered then is too old, or dated in the future, to use.
#[must_use]
pub fn too_old(gathered_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    let age = now - gathered_at;
    age > Duration::days(MAX_AGE_DAYS) || age < -Duration::minutes(5)
}

/// The saved document of one repository.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    /// [`SAVED_SCHEMA`].
    pub schema: String,
    /// `OWNER/REPO`.
    pub repo: String,
    /// Interval number of the last attempt.
    pub cycle: i64,
    /// Attempts made in that interval.
    pub attempts: u32,
    /// When the last attempt started.
    pub last_attempt_at: DateTime<Utc>,
    /// `None` until an attempt finishes.
    pub observation: Option<Observation>,
    /// The full report of that gather.
    pub report: Value,
    /// What was told to the repository's lead.
    #[serde(default)]
    pub delivery: DeliveryState,
}

/// Where `repo`'s document lives. Repository names ignore case.
///
/// # Errors
///
/// When `repo` is not an `OWNER/REPO` slug.
pub fn path(state_dir: &Path, repo: &str) -> Result<PathBuf, String> {
    crate::gh::validate_repo_slug(repo).map_err(|error| error.to_string())?;
    let name = repo.to_ascii_lowercase().replace('/', "__");
    Ok(state_dir.join("security").join(format!("{name}.json")))
}

/// `Ok(None)` when nothing was saved.
///
/// # Errors
///
/// When a document is there and cannot be used.
pub fn load(state_dir: &Path, repo: &str) -> Result<Option<Saved>, String> {
    let bytes = match std::fs::read(path(state_dir, repo)?) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let saved: Saved = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    if saved.schema != SAVED_SCHEMA {
        return Err("unknown saved schema".to_owned());
    }
    Ok(Some(saved))
}

/// Replace `repo`'s document. The file is readable by its owner only.
///
/// # Errors
///
/// When the slug is invalid or the write fails.
pub fn store(state_dir: &Path, saved: &Saved) -> Result<(), String> {
    let path = path(state_dir, &saved.repo)?;
    crate::durable_file::replace_json(&path, saved, true).map_err(|error| error.to_string())
}

/// Repositories that have a document.
#[must_use]
pub fn listed(state_dir: &Path) -> Vec<String> {
    let mut repos: Vec<String> = std::fs::read_dir(state_dir.join("security"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            Some(name.strip_suffix(".json")?.replacen("__", "/", 1))
        })
        .collect();
    repos.sort();
    repos
}
