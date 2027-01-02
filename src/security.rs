//! `shipyard security`: one read-only page of a repository's open security
//! findings.
//!
//! Four sources are read per repository: open Dependabot alerts, open
//! code-scanning alerts, the newest code-scanning analysis of each
//! configuration on the default branch (a scan that errors or stops reporting
//! raises no alert of its own), and OSV lookups for the pinned third-party
//! sources in `tools/deps/manifest.json`.
//!
//! Every source carries its own [`SourceState`]. A source that could not be
//! read has no item list at all, so it cannot be mistaken for an empty one.
//!
//! The results describe unfixed problems and some repositories are public, so
//! the report goes to standard output, or to a file only its owner can read
//! when the host gathers on a schedule. Nothing here writes to GitHub.

use chrono::{DateTime, Utc};
use serde::Serialize;

pub mod delivery;
pub mod gather;
pub mod last;
pub mod render;
pub mod saved;
pub mod scans;
pub mod schedule;
pub mod transport;

#[cfg(test)]
mod delivery_tests;
#[cfg(test)]
mod saved_tests;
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

/// Sources the report reads.
pub const COVERS: &[&str] = &[
    "code-scanning alerts",
    "scan health",
    "Dependabot alerts",
    "pinned sources",
];

/// Sources it does not read. Empty, and kept so the schema's fields stay.
pub const NOT_COVERED: &[&str] = &[];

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

/// What OSV said about one manifest pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PinStatus {
    /// At least one advisory has not been reviewed.
    AdvisoryFound,
    /// Every advisory found is listed as reviewed.
    ReviewedOnly,
    /// OSV returned nothing. Its coverage is incomplete, so this is not a
    /// statement that the pin is free of vulnerabilities.
    NoAdvisoryFound,
    /// No lookup was possible for this kind of pin.
    NotChecked,
    /// A repository of one of the fleet's own owners; never sent to OSV.
    SkippedFirstParty,
    /// The lookup failed or did not finish.
    LookupFailed,
}

/// One advisory OSV matched.
#[derive(Clone, Debug, Serialize)]
pub struct Advisory {
    /// OSV id.
    pub id: String,
    /// Other ids of the same advisory.
    pub aliases: Vec<String>,
    /// One-line summary.
    pub summary: String,
    /// The manifest's reason, for a reviewed advisory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewed_reason: Option<String>,
}

/// One manifest pin.
#[derive(Clone, Debug, Serialize)]
pub struct PinResult {
    /// Dependency name.
    pub name: String,
    /// Pinned version as the manifest spells it.
    pub version: String,
    /// Upstream repository.
    pub repository: String,
    /// Outcome.
    pub status: PinStatus,
    /// Why it was not checked, or why the lookup failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Advisories with no review.
    pub open: Vec<Advisory>,
    /// Advisories the manifest lists in `advisories_reviewed`.
    pub reviewed: Vec<Advisory>,
}

/// One repository's four sources.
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
    /// OSV results per manifest pin.
    pub known_vulnerabilities: Source<PinResult>,
}

impl RepoReport {
    /// Findings that are open: alerts, scans that are not healthy, and
    /// unreviewed advisories.
    #[must_use]
    pub fn open_count(&self) -> usize {
        self.open_by_source().iter().sum()
    }

    /// [`Self::open_count`] for Dependabot, code scanning, scan health and
    /// pinned sources, in that order.
    #[must_use]
    pub fn open_by_source(&self) -> [usize; 4] {
        let alerts = |group: &RuleGroup| group.alerts.len();
        let unhealthy = |scan: &&scans::ScanConfig| scan.status != scans::ScanStatus::Ok;
        [
            self.dependabot.items().len(),
            self.code_scanning.items().iter().map(alerts).sum(),
            self.scans.items().iter().filter(unhealthy).count(),
            self.known_vulnerabilities
                .items()
                .iter()
                .map(|pin| pin.open.len())
                .sum(),
        ]
    }

    /// Whether every source was read to the end.
    #[must_use]
    pub fn complete(&self) -> bool {
        [
            self.dependabot.state,
            self.code_scanning.state,
            self.scans.state,
            self.known_vulnerabilities.state,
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
    /// False when any source was partial or unavailable.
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
