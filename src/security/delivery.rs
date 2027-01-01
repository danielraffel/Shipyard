//! Telling a repository's lead, over the relay, that `shipyard security` has
//! something new. A message carries counts and source names, never a finding.
//!
//! A taken message does not show the lead read it, so findings that stay open
//! are mentioned again every `remind_days`.
//!
//! Only the host `[merge_queue] mutation_machine` names sends. What was told is
//! remembered only after the relay takes the message, so a shadow, disabled or
//! failed send is still pending later.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use super::saved::{self, Observation, SavedState, SourceKind};
use super::scans::ScanStatus;
use super::{RepoReport, clean};
use crate::relay::config::{Address, Mode, RelayConfig};

/// A code-scanning configuration.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ScanKey {
    tool: String,
    analysis_key: String,
    category: String,
    environment: String,
}

/// What makes one finding the same finding on the next read.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FindingId {
    /// A Dependabot alert number.
    Dependabot {
        /// Alert number.
        number: u64,
    },
    /// A code-scanning alert number.
    Code {
        /// Alert number.
        number: u64,
    },
    /// A scan configuration in one unhealthy state.
    Scan {
        /// Which configuration.
        key: ScanKey,
        /// How it is unhealthy.
        status: ScanStatus,
    },
    /// An advisory on one pin.
    Advisory {
        /// Dependency name.
        name: String,
        /// Pinned version.
        version: String,
        /// OSV id.
        id: String,
    },
}

impl FindingId {
    fn source(&self) -> SourceKind {
        match self {
            Self::Dependabot { .. } => SourceKind::Dependabot,
            Self::Code { .. } => SourceKind::CodeScanning,
            Self::Scan { .. } => SourceKind::Scans,
            Self::Advisory { .. } => SourceKind::Pins,
        }
    }
}

/// The open findings of a report, and the scan configurations seen healthy.
pub(crate) fn findings(report: &RepoReport) -> (BTreeSet<FindingId>, BTreeSet<ScanKey>) {
    let mut open = BTreeSet::new();
    let mut healthy = BTreeSet::new();
    for alert in report.dependabot.items() {
        open.insert(FindingId::Dependabot {
            number: alert.number,
        });
    }
    for group in report.code_scanning.items() {
        for alert in &group.alerts {
            open.insert(FindingId::Code {
                number: alert.number,
            });
        }
    }
    for scan in report.scans.items() {
        let key = ScanKey {
            tool: scan.tool.clone(),
            analysis_key: scan.analysis_key.clone(),
            category: scan.category.clone(),
            environment: scan.environment.clone(),
        };
        if scan.status == ScanStatus::Ok {
            healthy.insert(key);
        } else {
            open.insert(FindingId::Scan {
                key,
                status: scan.status,
            });
        }
    }
    for pin in report.known_vulnerabilities.items() {
        for advisory in &pin.open {
            open.insert(FindingId::Advisory {
                name: pin.name.clone(),
                version: pin.version.clone(),
                id: advisory.id.clone(),
            });
        }
    }
    (open, healthy)
}

/// A source's condition as a message tells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    /// Read to the end.
    Readable,
    /// Partial and unavailable are one condition: moving between them is not
    /// news.
    NotReadable,
    /// The feature is off.
    NotSetUp,
}

fn condition(state: SavedState) -> Condition {
    match state {
        SavedState::Ok => Condition::Readable,
        SavedState::Partial | SavedState::Unavailable => Condition::NotReadable,
        SavedState::NotSetUp => Condition::NotSetUp,
    }
}

/// What this host has told, and what it still has to.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryState {
    delivered: BTreeSet<FindingId>,
    announced: BTreeMap<SourceKind, Condition>,
    /// Reads in a row that did not finish, per source.
    not_read: BTreeMap<SourceKind, u32>,
    last_send_at: Option<DateTime<Utc>>,
    /// When the relay last took a message; reminders count from here.
    #[serde(default)]
    last_taken_at: Option<DateTime<Utc>>,
    /// Why the last message did not go out.
    pub last_error: Option<String>,
}

impl DeliveryState {
    /// Take in one gather. Call once per gather: failed reads are counted.
    pub(crate) fn observe(&mut self, seen: &Observation) {
        for (&kind, source) in &seen.sources {
            let count = self.not_read.entry(kind).or_default();
            if condition(source.state) == Condition::NotReadable {
                *count += 1;
                continue;
            }
            *count = 0;
            if source.state == SavedState::Ok {
                self.announced.insert(kind, Condition::Readable);
                // Only a full read shows that an alert has gone. A scan goes
                // only when its configuration is seen healthy, because a
                // silent one drops out of the history window.
                if kind != SourceKind::Scans {
                    self.delivered
                        .retain(|id| id.source() != kind || seen.open_ids.contains(id));
                }
            }
        }
        self.delivered.retain(
            |id| !matches!(id, FindingId::Scan { key, .. } if seen.healthy_scans.contains(key)),
        );
    }

    /// What has not been told yet.
    pub(crate) fn pending(&self, seen: &Observation) -> Pending {
        let ids: BTreeSet<FindingId> = seen.open_ids.difference(&self.delivered).cloned().collect();
        let mut sources = BTreeMap::new();
        let mut unconfirmed = Vec::new();
        for (&kind, source) in &seen.sources {
            let now = condition(source.state);
            if now == Condition::Readable || self.announced.get(&kind) == Some(&now) {
                continue;
            }
            // One failed read may be a blip; wait for a second.
            if now == Condition::NotReadable && self.not_read.get(&kind).copied().unwrap_or(0) < 2 {
                unconfirmed.push(kind);
            } else {
                sources.insert(kind, now);
            }
        }
        Pending {
            ids,
            sources,
            unconfirmed,
        }
    }

    /// A message about findings already told and still open, once `every` has
    /// passed since the last message the relay took. Zero turns it off.
    pub(crate) fn reminder(
        &self,
        seen: &Observation,
        repo: &str,
        now: DateTime<Utc>,
        every: Duration,
    ) -> Option<String> {
        let due = !every.is_zero() && self.last_taken_at.is_some_and(|last| now - last >= every);
        if !due || saved::too_old(seen.gathered_at, now) {
            return None;
        }
        let mut counts = Vec::new();
        let mut unread = Vec::new();
        for (&kind, source) in &seen.sources {
            let told = self.delivered.iter().filter(|id| id.source() == kind);
            let open = told.clone().filter(|id| seen.open_ids.contains(id)).count();
            let read = condition(source.state) != Condition::NotReadable;
            // A read that did not finish cannot show that a finding has gone.
            if !read && told.count() > 0 {
                unread.push(kind.label());
            }
            if open > 0 {
                let floor = if read { "" } else { "at least " };
                counts.push(format!("{} {floor}{open}", kind.label()));
            }
        }
        let mut parts = Vec::new();
        if !counts.is_empty() {
            parts.push(format!("still open: {}", counts.join(", ")));
        }
        if !unread.is_empty() {
            parts.push(format!("not fully read: {}", unread.join(", ")));
        }
        (!parts.is_empty()).then(|| message(repo, &format!("reminder, {}", parts.join("; "))))
    }

    fn announce(&mut self, pending: Pending) {
        self.delivered.extend(pending.ids);
        self.announced.extend(pending.sources);
    }
}

fn message(repo: &str, news: &str) -> String {
    format!("shipyard-relay: security: {repo}: {news}. Run `shipyard security --repo {repo}`.")
}

/// News for one repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pending {
    ids: BTreeSet<FindingId>,
    sources: BTreeMap<SourceKind, Condition>,
    /// Failed once; told only if the next read fails too.
    pub(crate) unconfirmed: Vec<SourceKind>,
}

impl Pending {
    /// The message, or `None` with nothing to tell.
    pub(crate) fn message(&self, repo: &str) -> Option<String> {
        if self.ids.is_empty() && self.sources.is_empty() {
            return None;
        }
        let mut counts: BTreeMap<SourceKind, usize> = BTreeMap::new();
        for id in &self.ids {
            *counts.entry(id.source()).or_default() += 1;
        }
        let mut parts = Vec::new();
        if !counts.is_empty() {
            let counts: Vec<String> = counts
                .iter()
                .map(|(kind, count)| format!("{} {count}", kind.label()))
                .collect();
            parts.push(format!("new open findings: {}", counts.join(", ")));
        }
        for (told, words) in [
            (Condition::NotReadable, "not readable"),
            (Condition::NotSetUp, "not set up"),
        ] {
            let named: Vec<&str> = self
                .sources
                .iter()
                .filter(|(_, condition)| **condition == told)
                .map(|(kind, _)| kind.label())
                .collect();
            if !named.is_empty() {
                parts.push(format!("{words}: {}", named.join(", ")));
            }
        }
        Some(message(repo, &parts.join("; ")))
    }
}

/// Where this host would send `repo`'s message.
pub(crate) struct Route<'a> {
    pub(crate) relay: &'a RelayConfig,
    /// This host is `[merge_queue] mutation_machine`.
    pub(crate) owner: bool,
    /// How long before findings still open are mentioned again; zero never.
    pub(crate) remind: Duration,
}

/// Why nothing goes out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Held {
    NotOwner,
    RelayOff,
    Shadow,
    NoLead,
}

impl Held {
    pub(crate) fn reason(&self) -> &'static str {
        match self {
            Self::NotOwner => "this host is not [merge_queue] mutation_machine",
            Self::RelayOff => "the relay is disabled",
            Self::Shadow => "the relay is in shadow mode",
            Self::NoLead => "no [relay.repo] lead is configured",
        }
    }
}

impl Route<'_> {
    pub(crate) fn lead(&self, repo: &str) -> Result<Address, Held> {
        if !self.owner {
            return Err(Held::NotOwner);
        }
        if !self.relay.enabled {
            return Err(Held::RelayOff);
        }
        if self.relay.mode == Mode::Shadow {
            return Err(Held::Shadow);
        }
        // Repository names ignore case; the daemon's list is lower-cased.
        self.relay
            .repo
            .iter()
            .find(|(known, _)| known.eq_ignore_ascii_case(repo))
            .and_then(|(_, fallbacks)| fallbacks.lead.clone())
            .ok_or(Held::NoLead)
    }
}

/// Send what is pending for each repository from its saved result; GitHub is
/// not read. A failed send waits an hour before the next one.
pub(crate) fn send_due(
    state_dir: &Path,
    repos: &[String],
    route: &Route<'_>,
    now: DateTime<Utc>,
    send: &mut dyn FnMut(&Address, &str) -> Result<(), String>,
) -> usize {
    let mut taken = 0;
    for repo in repos {
        let Ok(Some(mut document)) = saved::load(state_dir, repo) else {
            continue;
        };
        let Some(seen) = &document.observation else {
            continue;
        };
        let pending = document.delivery.pending(seen);
        // News comes first; a reminder only when there is none.
        let message = pending
            .message(repo)
            .or_else(|| document.delivery.reminder(seen, repo, now, route.remind));
        let state = &mut document.delivery;
        let Some(message) = message else {
            // Nothing is waiting, so an old failure no longer matters.
            if state.last_error.take().is_some()
                && let Err(error) = saved::store(state_dir, &document)
            {
                eprintln!("security: send state not saved: {error}");
            }
            continue;
        };
        match route.lead(repo) {
            Err(Held::NoLead) => state.last_error = Some(Held::NoLead.reason().to_owned()),
            Err(_) => continue,
            Ok(lead) => {
                let waiting = state.last_error.is_some()
                    && state
                        .last_send_at
                        .is_some_and(|last| now >= last && now - last < Duration::hours(1));
                if waiting {
                    continue;
                }
                state.last_send_at = Some(now);
                match send(&lead, &message) {
                    Ok(()) => {
                        state.announce(pending);
                        state.last_taken_at = Some(now);
                        state.last_error = None;
                        taken += 1;
                    }
                    Err(error) => state.last_error = Some(clean(&error)),
                }
            }
        }
        if let Err(error) = saved::store(state_dir, &document) {
            eprintln!("security: send state not saved: {error}");
        }
    }
    taken
}

/// What the daemon would do with a report read now. Writes nothing.
///
/// # Errors
///
/// When the saved result cannot be used.
pub(crate) fn preview(
    state_dir: &Path,
    route: &Route<'_>,
    report: &RepoReport,
    now: DateTime<Utc>,
) -> Result<String, String> {
    let repo = &report.repo;
    let mut state = saved::load(state_dir, repo)?
        .map(|document| document.delivery)
        .unwrap_or_default();
    let seen = Observation::of(report, now);
    state.observe(&seen);
    let pending = state.pending(&seen);
    let message = pending
        .message(repo)
        .or_else(|| state.reminder(&seen, repo, now, route.remind));
    let mut lines = match message {
        None => vec![format!("{repo}: nothing to send")],
        Some(message) => {
            let to = match route.lead(repo) {
                Ok(lead) => format!("would send to {}/{}", lead.host, lead.surface),
                Err(held) => format!("would not send: {}", held.reason()),
            };
            vec![format!("{repo}: {to}"), format!("  {message}")]
        }
    };
    for kind in &pending.unconfirmed {
        lines.push(format!(
            "  {} not read; told only if the next read fails too",
            kind.label()
        ));
    }
    Ok(lines.join("\n"))
}
