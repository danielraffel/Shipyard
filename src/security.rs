//! `shipyard security`: one read-only page of a repository's open security
//! findings.
//!
//! Three sources are read per repository: open Dependabot alerts, open
//! code-scanning alerts, and the newest code-scanning analysis of each
//! configuration on the default branch (a scan that errors or stops reporting
//! raises no alert of its own). Pinned sources are not read ([`NOT_COVERED`]).
//!
//! Every source carries its own [`SourceState`]. A source that could not be
//! read has no item list at all, so it cannot be mistaken for an empty one.
//!
//! The results describe unfixed problems and some repositories are public, so
//! the report goes to standard output and nowhere else. Nothing here writes to
//! GitHub.

use chrono::{DateTime, Utc};
use serde::Serialize;

pub mod gather;
pub mod render;
pub mod scans;
pub mod transport;

#[cfg(test)]
mod tests;

/// Versioned name of the `--json` document.
pub const SCHEMA: &str = "shipyard-security-report/v1";

/// Exit code when at least one finding is open, whether or not every source
/// could be read (`complete` in the report carries that).
pub const EXIT_SECURITY_OPEN: u8 = 10;

/// Exit code when nothing open was found but a source was not fully read.
pub const EXIT_SECURITY_UNKNOWN: u8 = 9;

/// Printed with every report.
pub const PRIVACY_NOTICE: &str = "PRIVATE: these are unfixed problems. Do not paste them into a \
                                  public issue, pull request, comment or commit message.";

/// Sources this version reads.
pub const COVERS: &[&str] = &["code-scanning alerts", "scan health", "Dependabot alerts"];

/// Sources this version does not read at all.
pub const NOT_COVERED: &[&str] = &["pinned sources"];

/// Longest remote string kept in the report.
const MAX_TEXT: usize = 300;

/// How much of one source was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceState {
    /// Read to the end.
    Ok,
    /// Some of it was read; what is listed is not everything.
    Partial,
    /// Nothing was read.
    Unavailable,
}

/// One source's answer for one repository.
#[derive(Clone, Debug, Serialize)]
pub struct Source<T> {
    /// How much was read.
    pub state: SourceState,
    /// Why it was not fully read, or a note on what the items cover.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// `None` (JSON `null`) when unavailable.
    pub items: Option<Vec<T>>,
}

impl<T> Source<T> {
    pub(crate) fn unavailable(reason: impl AsRef<str>) -> Self {
        Self {
            state: SourceState::Unavailable,
            detail: Some(clean(reason.as_ref())),
            items: None,
        }
    }

    /// A source that was read; `incomplete` names why it was not read fully.
    pub(crate) fn read(items: Vec<T>, incomplete: Option<String>) -> Self {
        Self {
            state: if incomplete.is_some() {
                SourceState::Partial
            } else {
                SourceState::Ok
            },
            detail: incomplete.map(|reason| clean(&reason)),
            items: Some(items),
        }
    }

    fn items(&self) -> &[T] {
        self.items.as_deref().unwrap_or_default()
    }
}

/// One open Dependabot alert.
#[derive(Clone, Debug, Serialize)]
pub struct DependabotAlert {
    /// Alert number.
    pub number: u64,
    /// Package name.
    pub package: String,
    /// Manifest that names the package.
    pub manifest: String,
    /// Advisory severity.
    pub severity: String,
    /// First version with the fix, when one exists.
    pub first_patched_version: Option<String>,
    /// Alert page.
    pub url: String,
}

/// One open code-scanning alert.
#[derive(Clone, Debug, Serialize)]
pub struct CodeAlert {
    /// Alert number.
    pub number: u64,
    /// `path:line` of the most recent instance.
    pub path: String,
    /// Whole days since the alert was created.
    pub age_days: Option<i64>,
    /// Alert page.
    pub url: String,
}

/// Open code-scanning alerts of one rule.
#[derive(Clone, Debug, Serialize)]
pub struct RuleGroup {
    /// Tool that raised them.
    pub tool: String,
    /// Rule id.
    pub rule: String,
    /// Security severity, or the rule's own severity.
    pub severity: String,
    /// The alerts.
    pub alerts: Vec<CodeAlert>,
}

/// One repository's three sources.
#[derive(Clone, Debug, Serialize)]
pub struct RepoReport {
    /// `OWNER/REPO`.
    pub repo: String,
    /// Default branch, when the repository could be read.
    pub default_branch: Option<String>,
    /// Open Dependabot alerts.
    pub dependabot: Source<DependabotAlert>,
    /// Open code-scanning alerts, grouped by rule.
    pub code_scanning: Source<RuleGroup>,
    /// Newest analysis per code-scanning configuration.
    pub scans: Source<scans::ScanConfig>,
}

impl RepoReport {
    /// Findings that are open: alerts and scans that are not healthy.
    #[must_use]
    pub fn open_count(&self) -> usize {
        self.dependabot.items().len()
            + self
                .code_scanning
                .items()
                .iter()
                .map(|group| group.alerts.len())
                .sum::<usize>()
            + self
                .scans
                .items()
                .iter()
                .filter(|scan| scan.status != scans::ScanStatus::Ok)
                .count()
    }

    /// Whether every source was read to the end.
    #[must_use]
    pub fn complete(&self) -> bool {
        [
            self.dependabot.state,
            self.code_scanning.state,
            self.scans.state,
        ]
        .iter()
        .all(|state| *state == SourceState::Ok)
    }
}

/// The whole report.
#[derive(Clone, Debug, Serialize)]
pub struct Report {
    /// [`SCHEMA`].
    pub schema: &'static str,
    /// When the reads were made.
    pub generated_at: DateTime<Utc>,
    /// Age past which a scan configuration is stale.
    pub stale_days: u32,
    /// [`PRIVACY_NOTICE`].
    pub notice: &'static str,
    /// [`COVERS`]; `open`, `complete` and the exit code speak only of these.
    pub covers: &'static [&'static str],
    /// [`NOT_COVERED`].
    pub not_covered: &'static [&'static str],
    /// Open findings across all repositories, counting only what was read.
    pub open: usize,
    /// False when any covered source was partial or unavailable.
    pub complete: bool,
    /// One entry per repository.
    pub repos: Vec<RepoReport>,
}

impl Report {
    /// Assemble the totals.
    #[must_use]
    pub fn new(generated_at: DateTime<Utc>, stale_days: u32, repos: Vec<RepoReport>) -> Self {
        Self {
            schema: SCHEMA,
            generated_at,
            stale_days,
            notice: PRIVACY_NOTICE,
            covers: COVERS,
            not_covered: NOT_COVERED,
            open: repos.iter().map(RepoReport::open_count).sum(),
            complete: !repos.is_empty() && repos.iter().all(RepoReport::complete),
            repos,
        }
    }

    /// 0 nothing open and everything read, [`EXIT_SECURITY_OPEN`] something
    /// open, [`EXIT_SECURITY_UNKNOWN`] could not check.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        if self.open > 0 {
            EXIT_SECURITY_OPEN
        } else if self.complete {
            0
        } else {
            EXIT_SECURITY_UNKNOWN
        }
    }
}

/// Make a remote string safe to print: no credentials, control or
/// bidirectional-override characters, bounded length.
pub(crate) fn clean(text: &str) -> String {
    crate::gh::redact_token_like_text(text)
        .chars()
        .map(|c| {
            let bidi = matches!(
                c,
                '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            );
            if c.is_control() || bidi {
                ' '
            } else {
                c
            }
        })
        .take(MAX_TEXT)
        .collect()
}
