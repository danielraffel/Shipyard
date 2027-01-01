//! `shipyard security --last`: what this host last saved. Reads state files
//! only.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

use super::saved::{self, SavedState, SourceKind, SourceSnapshot};
use super::schedule::DeliveryConfig;
use super::{EXIT_SECURITY_OPEN, EXIT_SECURITY_UNKNOWN};

/// A saved result older than this cannot be relied on.
const MAX_AGE_DAYS: i64 = 3;

/// What can be said about one repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LastStatus {
    /// Fresh and something is open.
    Open,
    /// Fresh, every source read, nothing open.
    Clear,
    /// Fresh, nothing open in what was read, and something was not read.
    Incomplete,
    /// Too old, or dated in the future.
    Stale,
    /// Nothing saved.
    Missing,
    /// A saved file that cannot be used.
    Unreadable,
    /// Not one of the repositories this host gathers.
    NotListed,
}

/// One repository's saved counts.
#[derive(Clone, Debug, Serialize)]
pub struct LastRepo {
    /// `OWNER/REPO`.
    pub repo: String,
    /// Judgment.
    pub status: LastStatus,
    /// Whole hours since the gather.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_hours: Option<i64>,
    /// Open findings in what was read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open: Option<usize>,
    /// Per source.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub sources: BTreeMap<SourceKind, SourceSnapshot>,
    /// Why the last message to the lead did not go out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send_error: Option<String>,
}

/// The `--last` answer.
#[derive(Clone, Debug, Serialize)]
pub struct Last {
    /// `shipyard-security-last/v1`.
    pub schema: &'static str,
    /// Whether `[security.delivery]` is enabled on this host.
    pub opted_in: bool,
    /// One entry per repository.
    pub repos: Vec<LastRepo>,
}

fn one(state_dir: &Path, config: &DeliveryConfig, repo: &str, now: DateTime<Utc>) -> LastRepo {
    let mut entry = LastRepo {
        repo: repo.to_owned(),
        status: LastStatus::Missing,
        age_hours: None,
        open: None,
        sources: BTreeMap::new(),
        send_error: None,
    };
    let listed = config.repos.is_empty()
        || config
            .repos
            .iter()
            .any(|known| known.eq_ignore_ascii_case(repo));
    if !listed {
        entry.status = LastStatus::NotListed;
        return entry;
    }
    let Ok(saved) = saved::load(state_dir, repo) else {
        entry.status = LastStatus::Unreadable;
        return entry;
    };
    entry.send_error = saved
        .as_ref()
        .and_then(|saved| saved.delivery.last_error.clone());
    let observation = saved.and_then(|saved| saved.observation);
    let Some(observation) = observation else {
        return entry;
    };
    let age = now - observation.gathered_at;
    entry.age_hours = Some(age.num_hours());
    entry.open = Some(observation.open());
    let complete = observation.sources.len() == 4
        && observation
            .sources
            .values()
            .all(|source| source.state == SavedState::Ok);
    entry.status = if age > Duration::days(MAX_AGE_DAYS) || age < -Duration::minutes(5) {
        LastStatus::Stale
    } else if observation.open() > 0 {
        LastStatus::Open
    } else if complete {
        LastStatus::Clear
    } else {
        LastStatus::Incomplete
    };
    entry.sources = observation.sources;
    entry
}

/// `named` repositories, else the configured ones, else every saved one.
#[must_use]
pub fn read(
    state_dir: &Path,
    config: &DeliveryConfig,
    named: &[String],
    now: DateTime<Utc>,
) -> Last {
    let repos = if !config.enabled {
        Vec::new()
    } else if !named.is_empty() {
        named.to_vec()
    } else if !config.repos.is_empty() {
        config.repos.clone()
    } else {
        saved::listed(state_dir)
    };
    Last {
        schema: "shipyard-security-last/v1",
        opted_in: config.enabled,
        repos: repos
            .iter()
            .map(|repo| one(state_dir, config, repo, now))
            .collect(),
    }
}

impl Last {
    /// 10 something was open at the last gather, 0 every repository is fresh,
    /// fully read and clear, 9 otherwise.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        if self
            .repos
            .iter()
            .any(|repo| repo.open.is_some_and(|n| n > 0))
        {
            EXIT_SECURITY_OPEN
        } else if !self.repos.is_empty()
            && self
                .repos
                .iter()
                .all(|repo| repo.status == LastStatus::Clear)
        {
            0
        } else {
            EXIT_SECURITY_UNKNOWN
        }
    }

    /// One line per repository.
    ///
    /// # Errors
    ///
    /// When `out` cannot be written.
    pub fn write_human(&self, out: &mut dyn Write) -> std::io::Result<()> {
        if !self.opted_in {
            return writeln!(
                out,
                "security: this host does not gather ([security.delivery] enabled is not set)"
            );
        }
        if self.repos.is_empty() {
            return writeln!(out, "security: no saved result on this host yet");
        }
        for repo in &self.repos {
            let error = repo.send_error.as_ref().map_or_else(String::new, |error| {
                format!("; last message not sent: {error}")
            });
            writeln!(out, "security: {}: {}{error}", repo.repo, line(repo))?;
        }
        Ok(())
    }
}

fn line(repo: &LastRepo) -> String {
    let age = repo.age_hours.unwrap_or_default();
    let open = repo.open.unwrap_or_default();
    let counts: Vec<String> = repo
        .sources
        .iter()
        .filter_map(|(kind, source)| {
            let label = kind.label();
            match source.state {
                SavedState::Ok => (source.open > 0).then(|| format!("{label} {}", source.open)),
                SavedState::Partial => Some(format!("{label} {} (partly read)", source.open)),
                SavedState::Unavailable => Some(format!("{label} not readable")),
                SavedState::NotSetUp => Some(format!("{label} not set up")),
            }
        })
        .collect();
    let counts = if counts.is_empty() {
        String::new()
    } else {
        format!(" ({})", counts.join(", "))
    };
    match repo.status {
        LastStatus::Open => format!("{open} open{counts}, checked {age}h ago"),
        LastStatus::Clear => format!("nothing open, checked {age}h ago"),
        LastStatus::Incomplete => {
            format!("could not check everything{counts}, checked {age}h ago")
        }
        LastStatus::Stale => {
            format!("last check {age}h ago is too old to rely on; it saw {open} open{counts}")
        }
        LastStatus::Missing => "no saved result on this host".to_owned(),
        LastStatus::Unreadable => "saved result cannot be read".to_owned(),
        LastStatus::NotListed => "this host does not gather this repository".to_owned(),
    }
}
