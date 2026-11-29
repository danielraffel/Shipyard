//! The merge-queue culprit hold: a pull request that failed several merge
//! groups is not admitted again until its own diff changes.
//!
//! ## Why
//!
//! A merge-queue entry is built on every entry ahead of it. On 2026-11-29
//! Generous-Corp/vellum#792 sat at the bottom of the queue and every group
//! stacked on it (#843, #852, #846) failed the same test,
//! `vellum.mirror-install-consumer`, from 06:14 to 09:08Z. After the queue
//! ejected it, the repair lane merged `origin/main`, the new head was
//! re-approved, and it would have re-entered and failed again: the same-head
//! re-enqueue refusal compares head SHAs, and a merge of the base is a new
//! SHA. Nothing tied the failures to the pull request that caused them.
//!
//! ## Attribution
//!
//! Each failed merge group is read once and kept: its members and the tests
//! its failing jobs named.
//!
//! * **Failed groups** are the `merge_group` workflow runs that concluded
//!   `failure` within [`WINDOW_HOURS`], read once per pass.
//! * **Members** come from the group commit's first-parent chain down to its
//!   merge base with the base branch. Each step must be a
//!   `Merge pull request #N` commit, and its second parent is the head that
//!   entry was queued at. Anything else (a squash queue, a chain the compare
//!   cut short) is unread, never a partial set: a partial set would clear
//!   every entry it missed.
//! * **Failing tests** come from each failing Actions job's own ctest
//!   `The following tests FAILED:` block, read exactly as the same-head retry
//!   classifier reads it ([`crate::environment_requeue::read_job`]). A step
//!   that carried an infrastructure, network or interruption signature names
//!   no culprit test, and neither does a failure that names no test (a
//!   compile error, a crashed step): the network can produce those too.
//!
//! A pull request `P` is the culprit for test `T` when every one of these
//! holds:
//!
//! * `P` is alone in a failed group that failed `T`, or `P` is the only
//!   common member of two or more failed groups that failed `T`;
//! * no failed group in the window failed `T` without `P` in it (the
//!   flake-class rule: a test failing across unrelated pull requests is the
//!   base or a flake, never this pull request);
//! * `T` is not in `known_flaky_tests`, and no check that failed `T` is
//!   confirmed red on the base by this pass's base-poison reading;
//! * every failed group in the window was read. One that cannot be read
//!   could hold the evidence that clears `P`, so the pass attributes nothing
//!   and reports `attribution_unread` instead (fail closed: no attribution,
//!   no hold).
//!
//! ## The hold
//!
//! A culprit is held only while its current head carries the same change as
//! the head it failed with. The change is the diff fingerprint
//! ([`fingerprint`]): for each file the head changes against its merge base
//! with the base branch, its name, status, previous name and the `+`/`-`
//! lines of its patch, hashed like `git patch-id`. A merge of the base moves
//! the merge base and the line numbers and leaves the fingerprint alone; any
//! real edit changes it. The hold is recorded in the ledger and outlives the
//! window: a merge-only head is still held days later, and the first head
//! whose own diff changed clears it (`cleared`).
//!
//! A held head reads `held_mq_culprit:<test>:<groups>`, and its next action
//! goes to the author: fix the failing test; merging the base alone will not
//! clear it. A recorded hold whose new head's diff cannot be read stays held
//! (`diff_unread`): a blocked record is cleared only by a positive read.
//!
//! ## Cost
//!
//! Off makes no reads. Otherwise, per pass: one listing of failed
//! merge-group runs (at most [`MAX_RUN_PAGES`] pages), and for each failed
//! group not read before one compare, one check-run listing and one job and
//! log read per failing job (at most [`MAX_NEW_GROUPS`] new groups a pass;
//! the rest wait, and the pass reports `attribution_unread`). A head's
//! fingerprint is one compare, kept per head.
//!
//! Mode: `[auto_merge] mq_culprit_hold` ([`crate::merge_steward::mq_culprit`]).

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::StewardLedger;
use crate::environment_requeue::{StepReading, known_flaky_match, read_job};
use crate::merge_steward::mq_culprit::{MqCulpritMode, MqCulpritPolicy, WINDOW_HOURS};

/// How long a group reading or a fingerprint is kept after it was last used.
pub(super) const READING_DAYS: i64 = 7;
/// How long a hold is kept: longer than any head waits.
pub(super) const HOLD_DAYS: i64 = 30;
/// The most failed groups one pass reads for the first time.
pub(super) const MAX_NEW_GROUPS: usize = 20;
/// The most pages of failed merge-group runs one pass lists.
pub(super) const MAX_RUN_PAGES: u32 = 3;
/// The most failing jobs one group's reading follows.
const MAX_FAILING_JOBS: usize = 10;
/// Heads remembered per hold as carrying the culprit's change.
const SAME_HEADS: usize = 20;
/// The longest test name a token carries.
const TOKEN_CHARS: usize = 80;
/// The refusal token's prefix.
pub(super) const TOKEN_PREFIX: &str = "held_mq_culprit:";

/// What the steward ledger keeps between passes.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct State {
    /// Failed merge groups read, keyed [`group_key`]. Only complete readings
    /// are kept.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) groups: BTreeMap<String, GroupReading>,
    /// Culprit holds, keyed [`hold_key`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) holds: BTreeMap<String, Hold>,
    /// Diff fingerprints, keyed [`group_key`] of the head.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) fingerprints: BTreeMap<String, Fingerprint>,
    /// This pass only: the failed groups listed per repository. Never
    /// persisted.
    #[serde(skip)]
    pub(super) catalogue: BTreeMap<String, Result<Vec<GroupRef>, String>>,
    /// This pass only: first-time group reads spent per repository.
    #[serde(skip)]
    pub(super) new_reads: BTreeMap<String, usize>,
    /// This pass only: what the steward decided. Never persisted.
    #[serde(skip)]
    pub(super) pass: Vec<Decision>,
    /// This pass only: pull requests whose attribution could not be read.
    #[serde(skip)]
    pub(super) unread: Vec<Unread>,
}

impl State {
    /// Whether there is nothing to persist.
    pub(super) fn is_empty(&self) -> bool {
        self.groups.is_empty() && self.holds.is_empty() && self.fingerprints.is_empty()
    }
}

/// One failed merge group, as listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct GroupRef {
    /// The group commit (lowercase).
    pub(super) sha: String,
    /// When its first failed run was created (RFC 3339).
    pub(super) at: String,
}

/// What one failed merge group says.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct GroupReading {
    /// When the group's first failed run was created (RFC 3339).
    #[serde(default)]
    pub(super) at: String,
    /// Member pull request -> the head it was queued at (lowercase).
    pub(super) members: BTreeMap<u64, String>,
    /// Failing test -> the checks that named it.
    pub(super) tests: BTreeMap<String, BTreeSet<String>>,
    /// Every check run had completed when it was read. Only a complete
    /// reading is kept.
    #[serde(default)]
    pub(super) complete: bool,
    /// When the steward last used it (epoch seconds).
    #[serde(default)]
    pub(super) seen_epoch: i64,
}

/// One culprit hold.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Hold {
    pub(super) pr: u64,
    /// The failing test.
    pub(super) test: String,
    /// The checks that named it.
    pub(super) checks: Vec<String>,
    /// The failed groups it failed (group commits, oldest first).
    pub(super) groups: Vec<String>,
    /// The head the culprit failed with.
    pub(super) culprit_head: String,
    /// That head's diff fingerprint.
    pub(super) fingerprint: String,
    /// When it was attributed (RFC 3339).
    pub(super) attributed_at: String,
    /// Later heads read as carrying the same change.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) same_heads: Vec<String>,
}

impl Hold {
    fn token(&self) -> String {
        format!(
            "{TOKEN_PREFIX}{}:{}",
            token_test(&self.test),
            self.groups.len()
        )
    }
}

/// A head's diff fingerprint, kept per head.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Fingerprint {
    pub(super) digest: String,
    pub(super) seen_epoch: i64,
}

/// What the steward did with one candidate this pass.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Decision {
    #[serde(skip)]
    pub(super) repo: String,
    pub(super) pr: u64,
    pub(super) head: String,
    pub(super) test: String,
    /// Failed groups it failed.
    pub(super) groups: usize,
    /// `held` (apply), `would_hold` (shadow), `diff_unread` (a recorded hold
    /// whose new head could not be read; held under apply) or `cleared` (the
    /// head's own diff changed).
    pub(super) outcome: &'static str,
    pub(super) detail: String,
}

/// A candidate whose attribution could not be read this pass.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Unread {
    #[serde(skip)]
    pub(super) repo: String,
    pub(super) pr: u64,
    pub(super) detail: String,
}

/// The repository report section.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct RepoStatus {
    pub(super) mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) decisions: Vec<Decision>,
    /// `#<pr>:<test>:<groups>` per held (or, in shadow, would-be held) pull
    /// request: the tick's `mq_culprit=` field.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) summary: Vec<String>,
    /// Candidates whose attribution could not be read: nothing was
    /// attributed or held for them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) attribution_unread: Vec<Unread>,
}

/// The reads attribution makes. [`GhReads`] is the GitHub one.
pub(super) trait Reads {
    /// The failed merge groups created at or after `since`.
    fn failed_groups(&self, since: DateTime<Utc>) -> Result<Vec<GroupRef>, String>;
    /// One failed group's members and failing tests.
    fn group(&self, sha: &str) -> Result<GroupReading, String>;
    /// One head's diff fingerprint ([`fingerprint`]).
    fn fingerprint(&self, head: &str) -> Result<String, String>;
}

/// One admission candidate.
pub(super) struct Candidate<'a> {
    pub(super) mode: MqCulpritMode,
    pub(super) repo: &'a str,
    pub(super) pr: u64,
    pub(super) head: &'a str,
    /// `[auto_merge] known_flaky_tests`.
    pub(super) known_flaky: &'a [String],
    /// Checks this pass confirmed red on the base.
    pub(super) base_red: &'a [String],
}

pub(super) fn group_key(repo: &str, sha: &str) -> String {
    format!("{}@{}", repo.to_ascii_lowercase(), sha.to_ascii_lowercase())
}

pub(super) fn hold_key(repo: &str, pr: u64) -> String {
    format!("{}#{pr}", repo.to_ascii_lowercase())
}

/// A test name as a token carries it: no `,`, `:`, `;`, `=` or whitespace.
pub(super) fn token_test(test: &str) -> String {
    test.chars()
        .take(TOKEN_CHARS)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '/' | '+' | '#') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// The token's test and group count: `held_mq_culprit:<test>:<groups>`.
pub(super) fn parse_token(part: &str) -> Option<(&str, &str)> {
    part.strip_prefix(TOKEN_PREFIX)?.rsplit_once(':')
}

fn time(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// The admission verdict for one candidate: `Some(token)` refuses it (apply
/// only). Records this pass's decision or unread attribution in `state`.
/// Off reads nothing.
pub(super) fn evaluate(
    candidate: &Candidate<'_>,
    reads: &dyn Reads,
    state: &mut State,
    now: DateTime<Utc>,
) -> Option<String> {
    if candidate.mode == MqCulpritMode::Off {
        return None;
    }
    let key = hold_key(candidate.repo, candidate.pr);
    if let Some(hold) = state.holds.get(&key).cloned() {
        match same_change(&hold, candidate, reads, state, now) {
            Ok(true) => return held(candidate, &hold, state, "held"),
            Ok(false) => {
                state.holds.remove(&key);
                state.pass.push(Decision {
                    repo: candidate.repo.to_owned(),
                    pr: candidate.pr,
                    head: candidate.head.to_ascii_lowercase(),
                    test: hold.test.clone(),
                    groups: hold.groups.len(),
                    outcome: "cleared",
                    detail: format!(
                        "head {} changes the pull request's own diff since it failed {} merge \
                         group(s) on `{}`; the hold is cleared",
                        short(candidate.head),
                        hold.groups.len(),
                        hold.test
                    ),
                });
            }
            Err(error) => {
                // A blocked record is cleared only by a positive read.
                let token = held(candidate, &hold, state, "diff_unread");
                if let Some(decision) = state.pass.last_mut() {
                    decision.detail = format!("{}; {error}", decision.detail);
                }
                return token;
            }
        }
    }
    let culprit = match attribute(candidate, reads, state, now) {
        Ok(Some(culprit)) => culprit,
        Ok(None) => return None,
        Err(detail) => {
            state.unread.push(Unread {
                repo: candidate.repo.to_owned(),
                pr: candidate.pr,
                detail,
            });
            return None;
        }
    };
    let culprit_print = match cached_fingerprint(reads, state, candidate.repo, &culprit.head, now) {
        Ok(print) => print,
        Err(error) => {
            state.unread.push(Unread {
                repo: candidate.repo.to_owned(),
                pr: candidate.pr,
                detail: format!(
                    "the diff of culprit head {} could not be read: {error}",
                    short(&culprit.head)
                ),
            });
            return None;
        }
    };
    let same = if candidate.head.eq_ignore_ascii_case(&culprit.head) {
        true
    } else {
        match cached_fingerprint(reads, state, candidate.repo, candidate.head, now) {
            Ok(print) => print == culprit_print,
            Err(error) => {
                state.unread.push(Unread {
                    repo: candidate.repo.to_owned(),
                    pr: candidate.pr,
                    detail: format!(
                        "the diff of head {} could not be read: {error}",
                        short(candidate.head)
                    ),
                });
                return None;
            }
        }
    };
    if !same {
        // The head already changes what failed: nothing to hold.
        return None;
    }
    let hold = Hold {
        pr: candidate.pr,
        test: culprit.test,
        checks: culprit.checks,
        groups: culprit.groups,
        culprit_head: culprit.head,
        fingerprint: culprit_print,
        attributed_at: now.to_rfc3339(),
        same_heads: Vec::new(),
    };
    state.holds.insert(key, hold.clone());
    held(candidate, &hold, state, "held")
}

/// Record a hold decision; the token under apply.
fn held(
    candidate: &Candidate<'_>,
    hold: &Hold,
    state: &mut State,
    outcome: &'static str,
) -> Option<String> {
    let apply = candidate.mode == MqCulpritMode::Apply;
    let outcome = match (outcome, apply) {
        ("held", false) => "would_hold",
        (outcome, _) => outcome,
    };
    state.pass.push(Decision {
        repo: candidate.repo.to_owned(),
        pr: candidate.pr,
        head: candidate.head.to_ascii_lowercase(),
        test: hold.test.clone(),
        groups: hold.groups.len(),
        outcome,
        detail: format!(
            "failed {} merge group(s) ({}) on `{}` ({}); head {} carries the same change as \
             culprit head {}",
            hold.groups.len(),
            hold.groups
                .iter()
                .map(|sha| short(sha))
                .collect::<Vec<_>>()
                .join(", "),
            hold.test,
            hold.checks.join(", "),
            short(candidate.head),
            short(&hold.culprit_head)
        ),
    });
    apply.then(|| hold.token())
}

/// Whether `candidate.head` carries the hold's change.
fn same_change(
    hold: &Hold,
    candidate: &Candidate<'_>,
    reads: &dyn Reads,
    state: &mut State,
    now: DateTime<Utc>,
) -> Result<bool, String> {
    let head = candidate.head.to_ascii_lowercase();
    if head == hold.culprit_head || hold.same_heads.contains(&head) {
        return Ok(true);
    }
    let print = cached_fingerprint(reads, state, candidate.repo, &head, now).map_err(|error| {
        format!(
            "the diff of head {} could not be read, so the hold stays: {error}",
            short(&head)
        )
    })?;
    if print != hold.fingerprint {
        return Ok(false);
    }
    if let Some(stored) = state.holds.get_mut(&hold_key(candidate.repo, candidate.pr)) {
        stored.same_heads.push(head);
        if stored.same_heads.len() > SAME_HEADS {
            stored.same_heads.remove(0);
        }
    }
    Ok(true)
}

fn cached_fingerprint(
    reads: &dyn Reads,
    state: &mut State,
    repo: &str,
    head: &str,
    now: DateTime<Utc>,
) -> Result<String, String> {
    let key = group_key(repo, head);
    if let Some(print) = state.fingerprints.get_mut(&key) {
        print.seen_epoch = now.timestamp();
        return Ok(print.digest.clone());
    }
    let digest = reads.fingerprint(head)?;
    state.fingerprints.insert(
        key,
        Fingerprint {
            digest: digest.clone(),
            seen_epoch: now.timestamp(),
        },
    );
    Ok(digest)
}

/// One attributed culprit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Culprit {
    pub(super) test: String,
    pub(super) checks: Vec<String>,
    /// Group commits, oldest first.
    pub(super) groups: Vec<String>,
    /// The head the pull request had in its newest failed group.
    pub(super) head: String,
}

/// The culprit attribution for `candidate`: `Ok(None)` when it is not the
/// culprit of anything, `Err` when a failed group could not be read.
pub(super) fn attribute(
    candidate: &Candidate<'_>,
    reads: &dyn Reads,
    state: &mut State,
    now: DateTime<Utc>,
) -> Result<Option<Culprit>, String> {
    let since = now - Duration::hours(i64::from(WINDOW_HOURS));
    let repo = candidate.repo.to_ascii_lowercase();
    let listed = state
        .catalogue
        .entry(repo.clone())
        .or_insert_with(|| reads.failed_groups(since))
        .clone()
        .map_err(|error| format!("the failed merge groups could not be listed: {error}"))?;
    let mut readings = Vec::new();
    let mut unread = Vec::new();
    for group in listed
        .iter()
        .filter(|group| time(&group.at).is_some_and(|at| at >= since))
    {
        let key = group_key(&repo, &group.sha);
        if let Some(reading) = state.groups.get_mut(&key) {
            reading.seen_epoch = now.timestamp();
            readings.push((group.sha.clone(), reading.clone()));
            continue;
        }
        let spent = state.new_reads.entry(repo.clone()).or_default();
        if *spent >= MAX_NEW_GROUPS {
            unread.push(format!(
                "{}: over this pass's {MAX_NEW_GROUPS} new group reads",
                short(&group.sha)
            ));
            continue;
        }
        *spent += 1;
        match reads.group(&group.sha) {
            Ok(mut reading) => {
                reading.at.clone_from(&group.at);
                reading.seen_epoch = now.timestamp();
                if reading.complete {
                    state.groups.insert(key, reading.clone());
                }
                readings.push((group.sha.clone(), reading));
            }
            Err(error) => unread.push(format!("{}: {error}", short(&group.sha))),
        }
    }
    if !unread.is_empty() {
        // An unread group could hold the evidence that clears this pull
        // request, or name it; either way nothing is attributed.
        return Err(format!(
            "{} failed merge group(s) could not be read: {}",
            unread.len(),
            unread.join("; ")
        ));
    }
    Ok(judge(candidate, &readings))
}

/// The culprit the window's failed-group readings name, if any.
fn judge(candidate: &Candidate<'_>, readings: &[(String, GroupReading)]) -> Option<Culprit> {
    let mine = readings
        .iter()
        .filter(|(_, reading)| reading.members.contains_key(&candidate.pr))
        .collect::<Vec<_>>();
    if mine.is_empty() {
        return None;
    }
    let tests = mine
        .iter()
        .flat_map(|(_, reading)| reading.tests.keys())
        .collect::<BTreeSet<_>>();
    let mut best: Option<Culprit> = None;
    for test in tests {
        if candidate
            .known_flaky
            .iter()
            .any(|pattern| known_flaky_match(pattern, test))
        {
            continue;
        }
        let mut failing = mine
            .iter()
            .filter(|(_, reading)| reading.tests.contains_key(test))
            .collect::<Vec<_>>();
        failing.sort_by(|(a_sha, a), (b_sha, b)| (&a.at, a_sha).cmp(&(&b.at, b_sha)));
        let checks = failing
            .iter()
            .flat_map(|(_, reading)| reading.tests.get(test).into_iter().flatten())
            .cloned()
            .collect::<BTreeSet<_>>();
        if checks
            .iter()
            .any(|check| candidate.base_red.contains(check))
        {
            continue;
        }
        // The flake-class rule: the same test failing a group this pull
        // request is not in says the base or a flake, not this pull request.
        if readings.iter().any(|(_, reading)| {
            reading.tests.contains_key(test) && !reading.members.contains_key(&candidate.pr)
        }) {
            continue;
        }
        let alone = failing
            .iter()
            .any(|(_, reading)| reading.members.len() == 1);
        let common = failing
            .iter()
            .map(|(_, reading)| reading.members.keys().copied().collect::<BTreeSet<_>>())
            .reduce(|left, right| left.intersection(&right).copied().collect())
            .unwrap_or_default();
        let only_common = failing.len() >= 2 && common.len() == 1;
        if !alone && !only_common {
            continue;
        }
        let Some(head) = failing
            .last()
            .and_then(|(_, reading)| reading.members.get(&candidate.pr))
            .cloned()
        else {
            continue;
        };
        let culprit = Culprit {
            test: test.clone(),
            checks: checks.into_iter().collect(),
            groups: failing.iter().map(|(sha, _)| sha.clone()).collect(),
            head,
        };
        if best
            .as_ref()
            .is_none_or(|best| culprit.groups.len() > best.groups.len())
        {
            best = Some(culprit);
        }
    }
    best
}

/// The report section for `repo`, with this pass's decisions; prunes old
/// readings and holds.
pub(super) fn finish(
    policy: &MqCulpritPolicy,
    repo: &str,
    ledger: &mut StewardLedger,
    now: DateTime<Utc>,
) -> RepoStatus {
    let state = &mut ledger.mq_culprit;
    let lower = repo.to_ascii_lowercase();
    let (decisions, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut state.pass)
        .into_iter()
        .partition(|decision| decision.repo.eq_ignore_ascii_case(repo));
    state.pass = rest;
    let (unread, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut state.unread)
        .into_iter()
        .partition(|unread| unread.repo.eq_ignore_ascii_case(repo));
    state.unread = rest;
    state.catalogue.remove(&lower);
    state.new_reads.remove(&lower);
    prune(state, now);
    let summary = decisions
        .iter()
        .filter(|decision| decision.outcome != "cleared")
        .map(|decision| {
            format!(
                "#{}:{}:{}",
                decision.pr,
                token_test(&decision.test),
                decision.groups
            )
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    RepoStatus {
        mode: policy.mode.label().to_owned(),
        error: policy.error.clone(),
        decisions,
        summary,
        attribution_unread: unread,
    }
}

fn prune(state: &mut State, now: DateTime<Utc>) {
    let reading_cutoff = (now - Duration::days(READING_DAYS)).timestamp();
    state
        .groups
        .retain(|_, reading| reading.seen_epoch >= reading_cutoff);
    state
        .fingerprints
        .retain(|_, print| print.seen_epoch >= reading_cutoff);
    let hold_cutoff = now - Duration::days(HOLD_DAYS);
    state
        .holds
        .retain(|_, hold| time(&hold.attributed_at).is_some_and(|at| at >= hold_cutoff));
}

// ── GitHub reads ─────────────────────────────────────────────────────────

/// A `gh` transport: stdout, or a message that includes stderr.
pub(super) type RunGh<'a> = &'a dyn Fn(&[String]) -> Result<String, String>;

/// The GitHub reads, through `run_gh`.
pub(super) struct GhReads<'a> {
    pub(super) run_gh: RunGh<'a>,
    pub(super) repo: &'a str,
    pub(super) base: &'a str,
}

impl GhReads<'_> {
    fn json(&self, path: &str) -> Result<Value, String> {
        let raw = (self.run_gh)(&["api".to_owned(), path.to_owned()])?;
        serde_json::from_str(&raw).map_err(|error| format!("{path} was not JSON: {error}"))
    }
}

impl Reads for GhReads<'_> {
    fn failed_groups(&self, since: DateTime<Utc>) -> Result<Vec<GroupRef>, String> {
        let mut pages = Vec::new();
        for page in 1..=MAX_RUN_PAGES {
            let value = self.json(&format!(
                "repos/{}/actions/runs?event=merge_group&status=failure&created=%3E%3D{}\
                 &per_page=100&page={page}",
                self.repo,
                since.format("%Y-%m-%dT%H:%M:%SZ")
            ))?;
            let done = value
                .get("workflow_runs")
                .and_then(Value::as_array)
                .is_none_or(|runs| runs.len() < 100);
            pages.push(value);
            if done {
                break;
            }
        }
        failed_groups_from(&pages, self.base)
    }

    fn group(&self, sha: &str) -> Result<GroupReading, String> {
        let compare = self.json(&format!(
            "repos/{}/compare/{}...{sha}",
            self.repo, self.base
        ))?;
        let members = members_from_compare(&compare, sha)?;
        let runs = self.json(&format!(
            "repos/{}/commits/{sha}/check-runs?per_page=100",
            self.repo
        ))?;
        let (failing, complete) = failing_jobs(&runs)?;
        let mut tests: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (check, job_id) in failing {
            for step in read_job(self.run_gh, self.repo, &check, job_id)? {
                if step.infra.is_some()
                    || matches!(
                        step.reading,
                        StepReading::Environment(_) | StepReading::Interruption(_)
                    )
                {
                    continue;
                }
                for test in step.failed_tests {
                    tests.entry(test).or_default().insert(check.clone());
                }
            }
        }
        Ok(GroupReading {
            at: String::new(),
            members,
            tests,
            complete,
            seen_epoch: 0,
        })
    }

    fn fingerprint(&self, head: &str) -> Result<String, String> {
        let compare = self.json(&format!(
            "repos/{}/compare/{}...{head}",
            self.repo, self.base
        ))?;
        fingerprint(&compare)
    }
}

/// The failed groups in pages of `actions/runs?event=merge_group&status=failure`
/// answers: one per group commit on `base`'s queue refs, at its first failed
/// run. A listing that did not reach its end is an error, never a partial
/// list.
pub(super) fn failed_groups_from(pages: &[Value], base: &str) -> Result<Vec<GroupRef>, String> {
    let prefix = format!("gh-readonly-queue/{base}/pr-");
    let mut total = None;
    let mut seen = 0_u64;
    let mut groups: BTreeMap<String, String> = BTreeMap::new();
    for page in pages {
        let runs = page
            .get("workflow_runs")
            .and_then(Value::as_array)
            .ok_or_else(|| "a runs page carried no workflow_runs".to_owned())?;
        total = total.or_else(|| page.get("total_count").and_then(Value::as_u64));
        seen += runs.len() as u64;
        for run in runs {
            let branch = run.get("head_branch").and_then(Value::as_str).unwrap_or("");
            if !branch.starts_with(&prefix) {
                continue;
            }
            let (Some(sha), Some(at)) = (
                run.get("head_sha").and_then(Value::as_str),
                run.get("created_at").and_then(Value::as_str),
            ) else {
                return Err("a failed merge-group run carried no head_sha or created_at".to_owned());
            };
            let entry = groups
                .entry(sha.to_ascii_lowercase())
                .or_insert_with(|| at.to_owned());
            if at < entry.as_str() {
                at.clone_into(entry);
            }
        }
    }
    match total {
        Some(total) if total <= seen => {}
        Some(total) => {
            return Err(format!(
                "{total} failed merge-group runs, more than the {seen} listed"
            ));
        }
        None => return Err("the runs listing carried no total_count".to_owned()),
    }
    Ok(groups
        .into_iter()
        .map(|(sha, at)| GroupRef { sha, at })
        .collect())
}

/// The members of a merge group, from `compare/<base>...<group>`: the
/// first-parent chain from the group commit down to the merge base, each step
/// a `Merge pull request #N` commit whose second parent is the head entry `N`
/// was queued at. Anything that is not such a chain is an error.
pub(super) fn members_from_compare(
    compare: &Value,
    group: &str,
) -> Result<BTreeMap<u64, String>, String> {
    let base = compare
        .pointer("/merge_base_commit/sha")
        .and_then(Value::as_str)
        .ok_or_else(|| "the compare carried no merge base".to_owned())?
        .to_ascii_lowercase();
    let commits = compare
        .get("commits")
        .and_then(Value::as_array)
        .ok_or_else(|| "the compare carried no commits".to_owned())?;
    let by_sha = commits
        .iter()
        .filter_map(|commit| {
            Some((
                commit
                    .get("sha")
                    .and_then(Value::as_str)?
                    .to_ascii_lowercase(),
                commit,
            ))
        })
        .collect::<BTreeMap<_, _>>();
    let mut members = BTreeMap::new();
    let mut current = group.to_ascii_lowercase();
    if current == base {
        return Err("the group commit is on the base already".to_owned());
    }
    for _ in 0..=commits.len() {
        if current == base {
            return if members.is_empty() {
                Err("the group has no queue merge above its merge base".to_owned())
            } else {
                Ok(members)
            };
        }
        let commit = by_sha.get(&current).ok_or_else(|| {
            format!(
                "commit {} of the group's chain is not in the compare (it lists {} of {} \
                 commits)",
                short(&current),
                commits.len(),
                compare
                    .get("total_commits")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
            )
        })?;
        let subject = commit
            .pointer("/commit/message")
            .and_then(Value::as_str)
            .and_then(|message| message.lines().next())
            .unwrap_or("");
        let number = subject
            .strip_prefix("Merge pull request #")
            .and_then(|rest| {
                let digits = rest
                    .split(|ch: char| !ch.is_ascii_digit())
                    .next()
                    .unwrap_or("");
                digits.parse::<u64>().ok()
            })
            .ok_or_else(|| {
                format!(
                    "commit {} of the group's chain is not a queue merge (`{subject}`)",
                    short(&current)
                )
            })?;
        let parents = commit
            .get("parents")
            .and_then(Value::as_array)
            .map(|parents| {
                parents
                    .iter()
                    .filter_map(|parent| parent.get("sha").and_then(Value::as_str))
                    .map(str::to_ascii_lowercase)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let [first, second] = parents.as_slice() else {
            return Err(format!(
                "queue merge {} does not have two parents",
                short(&current)
            ));
        };
        if members.insert(number, second.clone()).is_some() {
            return Err(format!("#{number} appears twice in the group's chain"));
        }
        current.clone_from(first);
    }
    Err("the group's chain did not reach its merge base".to_owned())
}

/// The failing Actions jobs of a check-run listing (newest run per name,
/// completed with `failure`), and whether every newest run had completed.
pub(super) fn failing_jobs(runs: &Value) -> Result<(Vec<(String, u64)>, bool), String> {
    let list = runs
        .get("check_runs")
        .and_then(Value::as_array)
        .ok_or_else(|| "the check runs carried no check_runs".to_owned())?;
    if runs.get("total_count").and_then(Value::as_u64) != Some(list.len() as u64) {
        return Err("more check runs than one page returned".to_owned());
    }
    let mut newest: BTreeMap<&str, &Value> = BTreeMap::new();
    for run in list {
        let Some(name) = run.get("name").and_then(Value::as_str) else {
            continue;
        };
        let id = run.get("id").and_then(Value::as_u64).unwrap_or(0);
        let keep = newest
            .get(name)
            .is_none_or(|kept| kept.get("id").and_then(Value::as_u64).unwrap_or(0) < id);
        if keep {
            newest.insert(name, run);
        }
    }
    let complete = newest
        .values()
        .all(|run| run.get("status").and_then(Value::as_str) == Some("completed"));
    let failing = newest
        .into_iter()
        .filter(|(_, run)| {
            run.get("status").and_then(Value::as_str) == Some("completed")
                && run.get("conclusion").and_then(Value::as_str) == Some("failure")
                && run.pointer("/app/slug").and_then(Value::as_str) == Some("github-actions")
        })
        .filter_map(|(name, run)| Some((name.to_owned(), run.get("id").and_then(Value::as_u64)?)))
        .collect::<Vec<_>>();
    if failing.len() > MAX_FAILING_JOBS {
        return Err(format!(
            "{} failing jobs, more than the {MAX_FAILING_JOBS} a reading follows",
            failing.len()
        ));
    }
    Ok((failing, complete))
}

/// A head's diff fingerprint from `compare/<base>...<head>`: per changed
/// file, sorted by name, its name, status and previous name, and the `+`/`-`
/// lines of its patch (or its blob when GitHub gives no patch), hashed. Hunk
/// headers and context lines are left out, so a merge of the base that moves
/// the merge base and the line numbers keeps the fingerprint, and any edit
/// of the pull request's own lines changes it.
pub(super) fn fingerprint(compare: &Value) -> Result<String, String> {
    let files = compare
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| "the compare carried no files".to_owned())?;
    if files.len() >= 300 {
        return Err(format!(
            "the compare lists {} files, GitHub's cap, so the diff may be cut short",
            files.len()
        ));
    }
    let mut entries = files
        .iter()
        .map(|file| {
            let name = file.get("filename").and_then(Value::as_str).unwrap_or("");
            let status = file.get("status").and_then(Value::as_str).unwrap_or("");
            let previous = file
                .get("previous_filename")
                .and_then(Value::as_str)
                .unwrap_or("");
            let mut entry = format!("{name}\t{status}\t{previous}\n");
            if let Some(patch) = file.get("patch").and_then(Value::as_str) {
                for line in patch.lines() {
                    if line.starts_with('+') || line.starts_with('-') {
                        entry.push_str(line);
                        entry.push('\n');
                    }
                }
            } else {
                entry.push_str("blob ");
                entry.push_str(file.get("sha").and_then(Value::as_str).unwrap_or(""));
                entry.push('\n');
            }
            (name.to_owned(), entry)
        })
        .collect::<Vec<_>>();
    entries.sort();
    let mut hasher = Sha256::new();
    for (_, entry) in &entries {
        hasher.update(entry.as_bytes());
    }
    Ok(hasher
        .finalize()
        .iter()
        .fold(String::new(), |mut hex, byte| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        }))
}

#[cfg(test)]
#[path = "mq_culprit/tests.rs"]
mod tests;
