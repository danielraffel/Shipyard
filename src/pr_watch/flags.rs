//! The five flag rules, evaluated at one instant.
//!
//! [`evaluate`] is pure: it reads a [`RepoHistory`] and a time and considers
//! only facts that were already true at that time. A live scan passes `now`;
//! a replay passes every tick of a past window.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use super::{
    CheckFact, FailureRecord, HeadFact, PrHistory, QueueEventKind, RepoHistory, failures_by_pr,
    head_at, open_at, outcomes_for, short,
};

/// Which rule raised a flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlagKind {
    /// Flag 1: the same failing test on at least two runs.
    RepeatTestFailure,
    /// Flag 2: armed, out of the queue, a required check red too long.
    RedWhileArmed,
    /// Flag 3: at least two failed merge groups named for the pull request.
    RepeatedEjection,
    /// Flag 4: head replaced repeatedly while the base moved.
    RebaseTreadmill,
    /// Flag 5 (advisory): long-lived or large.
    SplitCandidate,
    /// Flag 6: every required check green, but not armed and not queued.
    GreenUnarmed,
    /// Flag 7: ejected once for `failed_checks`, the same head is green on
    /// every required check, and nothing re-armed it.
    EjectedGreen,
    /// Flag 8: a pull request Shipyard was handed that nothing else accounts
    /// for: not progressing, not held, and no other owner flag holds.
    Unaccounted,
    /// Flag 9: a required check red on a head nobody armed, for longer than
    /// the flag-6 window: flag 2's unarmed twin.
    RedUnarmed,
}

impl FlagKind {
    /// The spec's flag number.
    #[must_use]
    pub fn number(self) -> u8 {
        match self {
            Self::RepeatTestFailure => 1,
            Self::RedWhileArmed => 2,
            Self::RepeatedEjection => 3,
            Self::RebaseTreadmill => 4,
            Self::SplitCandidate => 5,
            Self::GreenUnarmed => 6,
            Self::EjectedGreen => 7,
            Self::Unaccounted => 8,
            Self::RedUnarmed => 9,
        }
    }

    /// Whether this kind calls the owner back (when routed per pull request).
    /// A rebase treadmill (the base moving) and the split advisory do not.
    #[must_use]
    pub fn owner_actionable(self) -> bool {
        matches!(
            self,
            Self::RepeatTestFailure
                | Self::RedWhileArmed
                | Self::RepeatedEjection
                | Self::GreenUnarmed
                | Self::EjectedGreen
                | Self::Unaccounted
                | Self::RedUnarmed
        )
    }

    /// The kind for a spec flag number.
    #[must_use]
    pub fn from_number(number: u8) -> Option<Self> {
        match number {
            1 => Some(Self::RepeatTestFailure),
            2 => Some(Self::RedWhileArmed),
            3 => Some(Self::RepeatedEjection),
            4 => Some(Self::RebaseTreadmill),
            5 => Some(Self::SplitCandidate),
            6 => Some(Self::GreenUnarmed),
            7 => Some(Self::EjectedGreen),
            8 => Some(Self::Unaccounted),
            9 => Some(Self::RedUnarmed),
            _ => None,
        }
    }

    /// Whether a new head addresses this flag (restarts its clock). A new
    /// head is the fix attempt for a failure, but it *is* the symptom of a
    /// rebase treadmill, and it does not change a pull request's size.
    #[must_use]
    pub fn restarts_on_new_head(self) -> bool {
        !matches!(self, Self::RebaseTreadmill | Self::SplitCandidate)
    }

    /// Digest severity: the per-PR digest line names the highest.
    #[must_use]
    pub fn severity(self) -> u8 {
        match self {
            Self::RedWhileArmed => 9,
            Self::RedUnarmed => 8,
            Self::RepeatedEjection => 7,
            Self::EjectedGreen => 6,
            Self::GreenUnarmed => 5,
            Self::Unaccounted => 4,
            Self::RepeatTestFailure => 3,
            Self::RebaseTreadmill => 2,
            Self::SplitCandidate => 1,
        }
    }

    /// Stable snake-case name (the digest contract's `kind`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RepeatTestFailure => "repeat_test_failure",
            Self::RedWhileArmed => "red_while_armed",
            Self::RepeatedEjection => "repeated_ejection",
            Self::RebaseTreadmill => "rebase_treadmill",
            Self::SplitCandidate => "split_candidate",
            Self::GreenUnarmed => "green_unarmed",
            Self::EjectedGreen => "ejected_green",
            Self::Unaccounted => "unaccounted",
            Self::RedUnarmed => "red_unarmed",
        }
    }
}

/// One flag that holds at an instant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Flag {
    /// Pull request.
    pub pr: u64,
    /// Rule.
    pub kind: FlagKind,
    /// Distinguishes flags of one kind on one pull request (the failing test,
    /// the red check). Empty when a kind holds at most once per pull request.
    pub key: String,
    /// Short verdict.
    pub verdict: String,
    /// One-line evidence, the line a comment or digest would carry.
    pub evidence: String,
    /// Head the flag was evaluated against.
    pub head_sha: String,
    /// Where the digest carries it. The sticky comment carries every flag.
    #[serde(default)]
    pub route: DigestRoute,
    /// For [`DigestRoute::Shared`]: the tests failing across pull requests.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_tests: Vec<String>,
    /// For [`DigestRoute::Shared`]: the other pull requests failing them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_prs: Vec<u64>,
}

/// How the digest treats a flag.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DigestRoute {
    /// One line per pull request, owner action.
    #[default]
    PerPr,
    /// A failure shared across pull requests (likely main): at most one
    /// "shared failure" line per test, not an owner action.
    Shared,
    /// Sticky comment only (for example, an ejection the batch attributor
    /// pinned on a neighbour).
    CommentOnly,
}

impl Flag {
    /// Ledger identity: `pr:kind:key`.
    #[must_use]
    pub fn id(&self) -> String {
        format!("{}:{}:{}", self.pr, self.kind.as_str(), self.key)
    }
}

/// Rule thresholds. Defaults are the spec's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thresholds {
    /// Flag 1: runs of the same failing signature.
    pub repeat_failures: usize,
    /// Flag 1: other pull requests failing the same signature within
    /// [`Thresholds::pre_existing_window_hours`] that make it pre-existing.
    pub pre_existing_other_prs: usize,
    /// Flag 1: look-back for the pre-existing check.
    pub pre_existing_window_hours: i64,
    /// Flag 2: minutes a required check must stay red.
    pub red_minutes: i64,
    /// Flag 3: failed merge groups named for the pull request.
    pub failed_groups: usize,
    /// Flag 4: qualifying head replacements.
    pub replacements: usize,
    /// Flag 4: rolling window, hours.
    pub replacement_window_hours: i64,
    /// Flag 5: days open.
    pub split_days: i64,
    /// Flag 5: changed files.
    pub split_files: u64,
    /// Flag 5: commits.
    pub split_commits: u64,
    /// Flag 6: minutes every required check must have been green.
    #[serde(default = "default_green_unarmed_minutes")]
    pub green_unarmed_minutes: i64,
    /// Flag 8: authors whose pull requests Shipyard was handed (GraphQL
    /// logins; a bot's is given without `[bot]`).
    #[serde(default = "default_handed_authors")]
    pub handed_authors: Vec<String>,
}

fn default_handed_authors() -> Vec<String> {
    vec!["shipyard-local".to_owned()]
}

fn default_green_unarmed_minutes() -> i64 {
    120
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            repeat_failures: 2,
            pre_existing_other_prs: 2,
            pre_existing_window_hours: 24,
            red_minutes: 30,
            failed_groups: 2,
            replacements: 3,
            replacement_window_hours: 24,
            split_days: 3,
            split_files: 60,
            split_commits: 30,
            green_unarmed_minutes: default_green_unarmed_minutes(),
            handed_authors: default_handed_authors(),
        }
    }
}

/// Every flag that holds at `at`, for pull requests open at `at`, ordered by
/// pull request then kind.
#[must_use]
pub fn evaluate(history: &RepoHistory, at: DateTime<Utc>, thresholds: &Thresholds) -> Vec<Flag> {
    let failures = failures_by_pr(history);
    let mut flags = Vec::new();
    for pr in history.prs.values() {
        if !open_at(pr, at) {
            continue;
        }
        let head = head_at(pr, at).map_or_else(|| pr.head_sha.clone(), |head| head.sha.clone());
        let mut found = Vec::new();
        found.extend(repeat_test_failure(
            history, &failures, pr, &head, at, thresholds,
        ));
        found.extend(red_while_armed(pr, history, at, thresholds));
        found.extend(repeated_ejection(history, pr, &head, at, thresholds));
        found.extend(rebase_treadmill(pr, &head, at, thresholds));
        found.extend(green_unarmed(pr, history, at, thresholds));
        found.extend(ejected_green(pr, history, at, thresholds));
        found.extend(red_unarmed(pr, history, at, thresholds));
        if let Some(gap) = super::coverage::unaccounted_flag(pr, history, at, thresholds, &found) {
            found.push(gap);
        }
        if !found.is_empty()
            && let Some(split) = split_candidate(pr, &head, at, thresholds)
        {
            found.push(split);
        }
        found.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.key.cmp(&b.key)));
        flags.extend(found);
    }
    flags
}

pub(super) fn completed_by(check: &CheckFact, at: DateTime<Utc>) -> Option<DateTime<Utc>> {
    check.completed_at.filter(|completed| *completed <= at)
}

/// One failing test (or error signature) that repeated on a required check of
/// one pull request: the structured form of flag 1, shared with the landing
/// verdict so both surfaces call the same failure a repeat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepeatFinding {
    /// Required check (job) name.
    pub check: String,
    /// Normalised failing test name or error signature.
    pub signature: String,
    /// Distinct failing runs (check-run ids) that carried it.
    pub runs: usize,
    /// Where it failed: short head SHAs, or `merge group <run id>`, in
    /// first-seen order.
    pub lanes: Vec<String>,
    /// Other pull requests whose same check failed with the same signature
    /// inside the pre-existing window.
    pub other_prs: BTreeSet<u64>,
    /// Whether [`RepeatFinding::other_prs`] reaches the pre-existing
    /// threshold, making this a main/shared failure rather than the pull
    /// request's own.
    pub shared: bool,
}

/// Every repeated failing signature of `pr` at `at`, on required checks whose
/// latest settled outcome is still red, ordered by check then signature.
#[must_use]
pub fn repeat_findings(
    history: &RepoHistory,
    failures: &BTreeMap<u64, Vec<FailureRecord<'_>>>,
    pr: u64,
    at: DateTime<Utc>,
    thresholds: &Thresholds,
) -> Vec<RepeatFinding> {
    let Some(own) = failures.get(&pr) else {
        return Vec::new();
    };
    // check -> signature -> the settled failing runs that carried it.
    let mut by_check: BTreeMap<&str, BTreeMap<&str, Vec<&FailureRecord<'_>>>> = BTreeMap::new();
    for record in own {
        if completed_by(record.check, at).is_none() {
            continue;
        }
        for signature in &record.check.signatures {
            by_check
                .entry(record.check.name.as_str())
                .or_default()
                .entry(signature.as_str())
                .or_default()
                .push(record);
        }
    }
    let mut findings = Vec::new();
    for (name, signatures) in by_check {
        if !still_red(history, pr, name, at) {
            continue;
        }
        for (signature, records) in signatures {
            let runs: BTreeSet<u64> = records.iter().map(|record| record.check.id).collect();
            if runs.len() < thresholds.repeat_failures {
                continue;
            }
            let mut lanes: Vec<String> = Vec::new();
            for record in &records {
                if !lanes.contains(&record.lane) {
                    lanes.push(record.lane.clone());
                }
            }
            let other_prs = other_prs_failing(failures, pr, name, signature, at, thresholds);
            let shared = other_prs.len() >= thresholds.pre_existing_other_prs;
            findings.push(RepeatFinding {
                check: name.to_owned(),
                signature: signature.to_owned(),
                runs: runs.len(),
                lanes,
                other_prs,
                shared,
            });
        }
    }
    findings
}

/// Flag 1: one flag per (pull request, required check), listing every
/// failing test that repeated on that check.
fn repeat_test_failure(
    history: &RepoHistory,
    failures: &BTreeMap<u64, Vec<FailureRecord<'_>>>,
    pr: &PrHistory,
    head: &str,
    at: DateTime<Utc>,
    thresholds: &Thresholds,
) -> Vec<Flag> {
    let findings = repeat_findings(history, failures, pr.number, at, thresholds);
    let mut by_check: BTreeMap<&str, Vec<&RepeatFinding>> = BTreeMap::new();
    for finding in &findings {
        by_check
            .entry(finding.check.as_str())
            .or_default()
            .push(finding);
    }
    let mut flags = Vec::new();
    for (name, found) in by_check {
        let mut lanes: Vec<String> = Vec::new();
        for finding in &found {
            for lane in &finding.lanes {
                if !lanes.contains(lane) {
                    lanes.push(lane.clone());
                }
            }
        }
        let own_code: Vec<&&RepeatFinding> = found.iter().filter(|f| !f.shared).collect();
        let pre_existing: Vec<&&RepeatFinding> = found.iter().filter(|f| f.shared).collect();
        let shared = own_code.is_empty();
        let mut related: BTreeSet<u64> = BTreeSet::new();
        for finding in &pre_existing {
            related.extend(&finding.other_prs);
        }
        let (shared_tests, related_prs): (Vec<String>, Vec<u64>) = if shared {
            (
                pre_existing.iter().map(|f| f.signature.clone()).collect(),
                related.iter().copied().collect(),
            )
        } else {
            (Vec::new(), Vec::new())
        };
        let (verdict, mut evidence) = if shared {
            let tests = pre_existing
                .iter()
                .map(|f| format!("`{}` ({} runs)", f.signature, f.runs))
                .collect();
            (
                "failing on main/pre-existing",
                format!(
                    "`{name}` failed {} repeatedly, but the same test(s) also failed on {} in the last {}h",
                    listed(tests),
                    listed(related.iter().map(|pr| format!("#{pr}")).collect()),
                    thresholds.pre_existing_window_hours
                ),
            )
        } else {
            let tests = own_code
                .iter()
                .map(|f| format!("`{}` ({} runs)", f.signature, f.runs))
                .collect();
            let mut text = format!("`{name}` failed {} repeatedly", listed(tests));
            if !pre_existing.is_empty() {
                let _ = write!(
                    text,
                    "; {} more failing test(s) are also failing on other PRs",
                    pre_existing.len()
                );
            }
            ("code failure, not flake", text)
        };
        let _ = write!(evidence, " on {}", listed(lanes));
        flags.push(Flag {
            pr: pr.number,
            kind: FlagKind::RepeatTestFailure,
            key: name.to_owned(),
            verdict: verdict.to_owned(),
            evidence,
            head_sha: head.to_owned(),
            // A failure shared with other pull requests is a main-health
            // signal, not an owner action: it gets a shared digest line.
            route: if shared {
                DigestRoute::Shared
            } else {
                DigestRoute::PerPr
            },
            shared_tests,
            related_prs,
        });
    }
    flags
}

/// Whether the pull request is still red on `name` at `at`: its latest
/// settled pass-or-fail outcome for the check is a failure.
fn still_red(history: &RepoHistory, pr: u64, name: &str, at: DateTime<Utc>) -> bool {
    outcomes_for(history, pr)
        .iter()
        .filter(|record| record.check.name == name)
        .filter(|record| record.check.failed() || record.check.succeeded())
        .filter_map(|record| completed_by(record.check, at).map(|time| (time, record)))
        .max_by_key(|(time, record)| (*time, record.check.id))
        .is_some_and(|(_, record)| record.check.failed())
}

/// Other pull requests whose required `name` check failed with `signature`
/// inside the pre-existing window before `at`: the flag-1 shared-failure test,
/// for callers that hold a single failure rather than a repeat.
#[must_use]
pub fn prs_failing_signature(
    failures: &BTreeMap<u64, Vec<FailureRecord<'_>>>,
    pr: u64,
    name: &str,
    signature: &str,
    at: DateTime<Utc>,
    thresholds: &Thresholds,
) -> BTreeSet<u64> {
    other_prs_failing(failures, pr, name, signature, at, thresholds)
}

/// Other pull requests whose `name` check failed with `signature` within the
/// pre-existing window before `at`.
fn other_prs_failing(
    failures: &BTreeMap<u64, Vec<FailureRecord<'_>>>,
    pr: u64,
    name: &str,
    signature: &str,
    at: DateTime<Utc>,
    thresholds: &Thresholds,
) -> BTreeSet<u64> {
    let window_start = at - Duration::hours(thresholds.pre_existing_window_hours);
    failures
        .iter()
        .filter(|(number, _)| **number != pr)
        .filter(|(_, records)| {
            records.iter().any(|record| {
                record.check.name == name
                    && record.check.signatures.iter().any(|s| s == signature)
                    && completed_by(record.check, at).is_some_and(|time| time >= window_start)
            })
        })
        .map(|(number, _)| *number)
        .collect()
}

/// The first three items, then "and N more".
fn listed(items: Vec<String>) -> String {
    const SHOWN: usize = 3;
    let more = items.len().saturating_sub(SHOWN);
    let mut text = items.into_iter().take(SHOWN).collect::<Vec<_>>().join(", ");
    if more > 0 {
        let _ = write!(text, " and {more} more");
    }
    text
}

/// Arming state reconstructed from the timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Arming {
    Idle,
    Armed,
    Queued,
    EjectedFailedChecks,
    Done,
}

pub(super) fn arming_at(pr: &PrHistory, at: DateTime<Utc>) -> Arming {
    let mut state = Arming::Idle;
    for event in pr.events.iter().filter(|event| event.at <= at) {
        state = match &event.kind {
            QueueEventKind::Armed => Arming::Armed,
            // GitHub consumes auto-merge on enqueue; a disable after an
            // ejection keeps the ejection (the pull request is still out of
            // the queue for its checks), any other disable unarms.
            QueueEventKind::Disarmed { .. } => match state {
                Arming::EjectedFailedChecks => Arming::EjectedFailedChecks,
                Arming::Done => Arming::Done,
                _ => Arming::Idle,
            },
            QueueEventKind::Enqueued => Arming::Queued,
            QueueEventKind::Removed { reason } => {
                if reason.eq_ignore_ascii_case("failed_checks") {
                    Arming::EjectedFailedChecks
                } else if reason.eq_ignore_ascii_case("merged") {
                    Arming::Done
                } else {
                    Arming::Idle
                }
            }
            QueueEventKind::Merged | QueueEventKind::Closed => Arming::Done,
            QueueEventKind::Reopened => Arming::Idle,
            QueueEventKind::ForcePushed { .. } => state,
        };
    }
    state
}

/// The latest attempt of `name` on `head` that had started by `at`.
pub(super) fn latest_attempt<'a>(
    head: &'a HeadFact,
    name: &str,
    at: DateTime<Utc>,
) -> Option<&'a CheckFact> {
    head.checks
        .iter()
        .filter(|check| check.name == name)
        .filter(|check| {
            check
                .started_at
                .or(check.completed_at)
                .is_some_and(|start| start <= at)
        })
        .max_by_key(|check| (check.started_at.or(check.completed_at), check.id))
}

/// Flag 2.
fn red_while_armed(
    pr: &PrHistory,
    history: &RepoHistory,
    at: DateTime<Utc>,
    thresholds: &Thresholds,
) -> Vec<Flag> {
    let arming = arming_at(pr, at);
    if !matches!(arming, Arming::Armed | Arming::EjectedFailedChecks) {
        return Vec::new();
    }
    let Some(head) = head_at(pr, at) else {
        return Vec::new();
    };
    let mut flags = Vec::new();
    for name in &history.required_checks {
        let Some(check) = latest_attempt(head, name, at) else {
            continue;
        };
        let Some(completed) = completed_by(check, at) else {
            continue;
        };
        if !check.failed() {
            continue;
        }
        let red_for = at - completed;
        if red_for <= Duration::minutes(thresholds.red_minutes) {
            continue;
        }
        let state = if arming == Arming::Armed {
            "auto-merge armed"
        } else {
            "ejected (failed_checks), not re-armed"
        };
        flags.push(Flag {
            pr: pr.number,
            kind: FlagKind::RedWhileArmed,
            key: format!("{}|{name}", short(&head.sha)),
            verdict: "armed but blocked on a red required check".to_owned(),
            evidence: format!(
                "{state}, not queued; required `{name}` on head {} red since {} (> {} min), no push since",
                short(&head.sha),
                completed.format("%Y-%m-%d %H:%MZ"),
                thresholds.red_minutes
            ),
            head_sha: head.sha.clone(),
            route: DigestRoute::PerPr,
            shared_tests: Vec::new(),
            related_prs: Vec::new(),
        });
    }
    flags
}

/// When every required check's latest attempt on `head` had passed by `at`
/// (`success`, or `skipped`/`neutral`, which branch protection accepts), the
/// time the last of them did. `None` while any is missing, pending, or red.
pub(super) fn all_required_green_since(
    history: &RepoHistory,
    head: &HeadFact,
    at: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    if history.required_checks.is_empty() {
        return None;
    }
    let mut since = head.first_seen_at;
    for name in &history.required_checks {
        let check = latest_attempt(head, name, at)?;
        let completed = completed_by(check, at)?;
        let passed =
            check.succeeded() || matches!(check.conclusion.as_deref(), Some("skipped" | "neutral"));
        if !passed {
            return None;
        }
        since = since.max(completed);
    }
    Some(since)
}

/// Labels that say a pull request is deliberately left unarmed.
pub const HOLD_LABELS: [&str; 2] = ["shipyard:no-auto-merge", "shipyard:hold"];

/// Whether `label` is one of [`HOLD_LABELS`] (GitHub label names are
/// case-insensitive).
#[must_use]
pub fn is_hold_label(label: &str) -> bool {
    HOLD_LABELS
        .iter()
        .any(|hold| label.eq_ignore_ascii_case(hold))
}

/// Flag 6: every required check on the current head has been green for longer
/// than the threshold, and nothing will merge it: auto-merge is not armed, it
/// is not queued, and it was not ejected (an ejected head is flag 2's). A pull
/// request labelled with a [`HOLD_LABELS`] label is a deliberate hold. Drafts
/// and holds written in the body or a comment are screened at scan time.
fn green_unarmed(
    pr: &PrHistory,
    history: &RepoHistory,
    at: DateTime<Utc>,
    thresholds: &Thresholds,
) -> Option<Flag> {
    if arming_at(pr, at) != Arming::Idle {
        return None;
    }
    if pr.labels.iter().any(|label| {
        HOLD_LABELS
            .iter()
            .any(|hold| label.eq_ignore_ascii_case(hold))
    }) {
        return None;
    }
    let head = head_at(pr, at)?;
    let since = all_required_green_since(history, head, at)?;
    if at - since <= Duration::minutes(thresholds.green_unarmed_minutes) {
        return None;
    }
    Some(Flag {
        pr: pr.number,
        kind: FlagKind::GreenUnarmed,
        key: short(&head.sha).to_owned(),
        verdict: "green but nobody armed it".to_owned(),
        evidence: format!(
            "every required check green on head {} since {} (> {} min); not armed and not queued, so nothing will merge it",
            short(&head.sha),
            since.format("%Y-%m-%d %H:%MZ"),
            thresholds.green_unarmed_minutes
        ),
        head_sha: head.sha.clone(),
        route: DigestRoute::PerPr,
        shared_tests: Vec::new(),
        related_prs: Vec::new(),
    })
}

/// Flag 7: the queue ejected the pull request for `failed_checks`, its head
/// has not changed since, every required check on that head is green, and
/// nothing has re-armed it for longer than the flag-6 threshold. The queue's
/// arm guard refuses a same-head re-arm after a check failure unless the
/// ejection is certified as environmental, so it waits for its owner: a new
/// head, or a reason the failure was not this head's. Red heads in the same
/// state are flag 2's.
fn ejected_green(
    pr: &PrHistory,
    history: &RepoHistory,
    at: DateTime<Utc>,
    thresholds: &Thresholds,
) -> Option<Flag> {
    if arming_at(pr, at) != Arming::EjectedFailedChecks {
        return None;
    }
    if pr.labels.iter().any(|label| {
        HOLD_LABELS
            .iter()
            .any(|hold| label.eq_ignore_ascii_case(hold))
    }) {
        return None;
    }
    let ejected_at = pr
        .events
        .iter()
        .filter(|event| event.at <= at)
        .filter_map(|event| match &event.kind {
            QueueEventKind::Removed { reason } if reason.eq_ignore_ascii_case("failed_checks") => {
                Some(event.at)
            }
            _ => None,
        })
        .max()?;
    let head = head_at(pr, at)?;
    if head.first_seen_at > ejected_at {
        return None;
    }
    let green_since = all_required_green_since(history, head, at)?;
    let since = green_since.max(ejected_at);
    if at - since <= Duration::minutes(thresholds.green_unarmed_minutes) {
        return None;
    }
    Some(Flag {
        pr: pr.number,
        kind: FlagKind::EjectedGreen,
        key: short(&head.sha).to_owned(),
        verdict: "ejected, green, never re-armed".to_owned(),
        evidence: format!(
            "the queue ejected head {} for failed_checks at {}; every required check on it is green, and nothing re-armed it (> {} min). A same-head re-arm is refused unless the failure is certified environmental: push a new head, or say why the failure was not this head's",
            short(&head.sha),
            ejected_at.format("%Y-%m-%d %H:%MZ"),
            thresholds.green_unarmed_minutes
        ),
        head_sha: head.sha.clone(),
        route: DigestRoute::PerPr,
        shared_tests: Vec::new(),
        related_prs: Vec::new(),
    })
}

/// Flag 9: auto-merge was never armed (or was disarmed), the pull request
/// is not queued or ejected, no hold label is set, and a required check on a
/// head pushed longer ago than the flag-6 window has been red for that long.
/// Flag 2 covers the armed case; without this, an unarmed red pull request
/// waits on nobody.
fn red_unarmed(
    pr: &PrHistory,
    history: &RepoHistory,
    at: DateTime<Utc>,
    thresholds: &Thresholds,
) -> Vec<Flag> {
    if arming_at(pr, at) != Arming::Idle
        || pr.draft
        || pr.labels.iter().any(|label| {
            HOLD_LABELS
                .iter()
                .any(|hold| label.eq_ignore_ascii_case(hold))
        })
    {
        return Vec::new();
    }
    let Some(head) = head_at(pr, at) else {
        return Vec::new();
    };
    let window = Duration::minutes(thresholds.green_unarmed_minutes);
    if at - head.first_seen_at <= window {
        return Vec::new();
    }
    let mut flags = Vec::new();
    for name in &history.required_checks {
        let Some(check) = latest_attempt(head, name, at) else {
            continue;
        };
        let Some(completed) = completed_by(check, at) else {
            continue;
        };
        if !check.failed() || at - completed <= window {
            continue;
        }
        flags.push(Flag {
            pr: pr.number,
            kind: FlagKind::RedUnarmed,
            key: format!("{}|{name}", short(&head.sha)),
            verdict: "red, and nobody armed it".to_owned(),
            evidence: format!(
                "required `{name}` on head {} red since {} (> {} min); not armed, not queued, no push since",
                short(&head.sha),
                completed.format("%Y-%m-%d %H:%MZ"),
                thresholds.green_unarmed_minutes
            ),
            head_sha: head.sha.clone(),
            route: DigestRoute::PerPr,
            shared_tests: Vec::new(),
            related_prs: Vec::new(),
        });
    }
    flags
}

/// Flag 3.
fn repeated_ejection(
    history: &RepoHistory,
    pr: &PrHistory,
    head: &str,
    at: DateTime<Utc>,
    thresholds: &Thresholds,
) -> Option<Flag> {
    // Only groups built from the current head speak to it: a push replaces
    // the code an earlier ejection was about.
    let head_since = pr
        .heads
        .iter()
        .find(|known| known.sha == head)
        .map(|known| known.first_seen_at);
    let mut named: Vec<&super::GroupRun> = history
        .group_runs
        .iter()
        .filter(|run| run.pr == Some(pr.number))
        .filter(|run| head_since.is_none_or(|since| run.created_at >= since))
        .collect();
    named.sort_by_key(|run| (run.created_at, run.id));
    let failed: Vec<&super::GroupRun> = named
        .iter()
        .copied()
        .filter(|run| group_failed(history, run) && run.settled_at() <= at)
        .collect();
    if failed.len() < thresholds.failed_groups {
        return None;
    }
    let last_failure = failed.iter().map(|run| run.settled_at()).max()?;
    // A passing group named for the pull request that finished after the
    // last failure clears it, even one created before that failure settled.
    let passed_since = named.iter().any(|run| {
        let done = run.completed_at.unwrap_or(run.created_at);
        run.gate_passed() && done > last_failure && done <= at
    });
    if passed_since {
        return None;
    }
    let parts: Vec<String> = failed
        .iter()
        .map(|run| {
            let jobs: Vec<&str> = run
                .required_jobs
                .iter()
                .filter(|job| job.failed() && history.required_checks.contains(&job.name))
                .map(|job| job.name.as_str())
                .collect();
            format!(
                "{} `{}` failed ({})",
                run.settled_at().format("%m-%d %H:%MZ"),
                jobs.join("`,`"),
                parent_status(history, run)
            )
        })
        .collect();
    let mut evidence = format!(
        "{} merge groups named for #{} failed a required job (named for, not proved culprit): {}",
        failed.len(),
        pr.number,
        parts.join("; ")
    );
    // The batch attributor, when it ruled on every failed group, can clear
    // the named pull request: the flag stays on the comment, labelled, and
    // leaves the digest.
    let cleared = failed.iter().all(|run| {
        run.attribution
            .as_ref()
            .is_some_and(|attribution| attribution.clears(pr.number))
    });
    let (verdict, route) = if cleared {
        let blamed: BTreeSet<u64> = failed
            .iter()
            .filter_map(|run| run.attribution.as_ref()?.implicated_pr)
            .collect();
        let label = if blamed.is_empty() {
            "neighbour or infrastructure (attributor)".to_owned()
        } else {
            let blamed_list: Vec<String> = blamed.iter().map(|n| format!("#{n}")).collect();
            format!("neighbour of {}", blamed_list.join(", "))
        };
        let _ = write!(evidence, "; attributor: {label}");
        (label, DigestRoute::CommentOnly)
    } else {
        (
            "repeatedly ejected from the merge queue".to_owned(),
            DigestRoute::PerPr,
        )
    };
    Some(Flag {
        pr: pr.number,
        kind: FlagKind::RepeatedEjection,
        key: String::new(),
        verdict,
        evidence,
        head_sha: head.to_owned(),
        route,
        shared_tests: Vec::new(),
        related_prs: Vec::new(),
    })
}

/// Whether a merge group failed a job named in the required checks. An
/// advisory job's failure never counts.
fn group_failed(history: &RepoHistory, run: &super::GroupRun) -> bool {
    run.required_jobs
        .iter()
        .any(|job| job.failed() && history.required_checks.contains(&job.name))
}

fn parent_status(history: &RepoHistory, run: &super::GroupRun) -> String {
    let Some(parent) = run.parent_sha.as_deref() else {
        return "parent unknown".to_owned();
    };
    match history
        .group_runs
        .iter()
        .find(|candidate| candidate.head_sha == parent)
    {
        Some(group) => {
            let who = group
                .pr
                .map_or_else(|| "?".to_owned(), |pr| format!("#{pr}"));
            let status = if group_failed(history, group) {
                "failed"
            } else if group.gate_passed() {
                "passed"
            } else {
                group.conclusion.as_deref().unwrap_or("pending")
            };
            format!("parent group {who} {status}")
        }
        None => format!("parent {} is a base commit", short(parent)),
    }
}

/// Flag 4.
fn rebase_treadmill(
    pr: &PrHistory,
    head: &str,
    at: DateTime<Utc>,
    thresholds: &Thresholds,
) -> Option<Flag> {
    let window_start = at - Duration::hours(thresholds.replacement_window_hours);
    let qualifying = qualifying_replacements(pr)
        .into_iter()
        .filter(|(time, _, _)| *time > window_start && *time <= at)
        .collect::<Vec<_>>();
    if qualifying.len() < thresholds.replacements {
        return None;
    }
    let chain: Vec<String> = qualifying
        .iter()
        .map(|(time, previous, next)| {
            format!(
                "{}→{} at {}",
                short(previous),
                short(next),
                time.format("%H:%MZ")
            )
        })
        .collect();
    Some(Flag {
        pr: pr.number,
        kind: FlagKind::RebaseTreadmill,
        key: String::new(),
        verdict: "hand-rebase treadmill (inferred)".to_owned(),
        evidence: format!(
            "head replaced {} times in {}h, each cancelling the previous head's gate run while the merge base advanced (inferred from merge bases): {}",
            qualifying.len(),
            thresholds.replacement_window_hours,
            chain.join(", ")
        ),
        head_sha: head.to_owned(),
        route: DigestRoute::PerPr,
        shared_tests: Vec::new(),
        related_prs: Vec::new(),
    })
}

/// Head replacements `(when, previous, next)` where the previous head's gate
/// run was cancelled without a settled required outcome and the merge base
/// moved. Used by flag 4 and by the gatherer to decide which merge bases to
/// read.
#[must_use]
pub fn qualifying_replacements(pr: &PrHistory) -> Vec<(DateTime<Utc>, String, String)> {
    let mut out = Vec::new();
    for pair in pr.heads.windows(2) {
        let (previous, next) = (&pair[0], &pair[1]);
        if !gate_cancelled(previous) {
            continue;
        }
        match (&previous.merge_base, &next.merge_base) {
            (Some(before), Some(after)) if before != after => {
                out.push((next.first_seen_at, previous.sha.clone(), next.sha.clone()));
            }
            _ => {}
        }
    }
    out
}

/// Whether a head's gate run was cancelled: its latest gate-workflow run
/// concluded `cancelled`.
#[must_use]
pub fn gate_cancelled(head: &HeadFact) -> bool {
    head.gate_runs
        .iter()
        .max_by_key(|run| (run.created_at, run.id))
        .is_some_and(|run| run.conclusion.as_deref() == Some("cancelled"))
}

/// Flag 5 (only called when another flag holds).
fn split_candidate(
    pr: &PrHistory,
    head: &str,
    at: DateTime<Utc>,
    thresholds: &Thresholds,
) -> Option<Flag> {
    let mut reasons = Vec::new();
    if let Some(created) = pr.created_at {
        let open_for = at - created;
        if open_for > Duration::days(thresholds.split_days) {
            reasons.push(format!("open since {}", created.format("%Y-%m-%d")));
        }
    }
    if pr.changed_files > thresholds.split_files {
        reasons.push(format!("{} files", pr.changed_files));
    }
    if pr.commits > thresholds.split_commits {
        reasons.push(format!("{} commits", pr.commits));
    }
    if reasons.is_empty() {
        return None;
    }
    Some(Flag {
        pr: pr.number,
        kind: FlagKind::SplitCandidate,
        key: String::new(),
        verdict: "split candidate (advisory)".to_owned(),
        evidence: format!(
            "{} (thresholds: > {} days, > {} files, > {} commits)",
            reasons.join(", "),
            thresholds.split_days,
            thresholds.split_files,
            thresholds.split_commits
        ),
        head_sha: head.to_owned(),
        route: DigestRoute::PerPr,
        shared_tests: Vec::new(),
        related_prs: Vec::new(),
    })
}
