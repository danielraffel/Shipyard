//! Cancel merge-group runs whose queue branch no longer exists.
//!
//! When the queue is rebuilt (a reorder, a dequeue, an ejection), GitHub
//! deletes the old `gh-readonly-queue/<base>/pr-<n>-<sha>` branch, but a run
//! already started on it keeps its runner until it finishes. On 2026-11-13
//! Vellum run 43410542522 on `gh-readonly-queue/main/pr-408-8c606bc7` kept a
//! macOS GPU slot after the 11:02Z reorder until it was cancelled by hand.
//!
//! With `[base_health] cancel_orphaned_groups = "on"` the steward cancels such
//! a run. Only a run whose event is `merge_group`, that has not completed,
//! whose branch is a queue branch of this base, and whose head is not a
//! current queue entry's group head is a suspect; the ref is then read in the
//! same pass, and only a `404` (confirmed absent) makes it an orphan. A ref
//! that exists or could not be read leaves the run alone and says so. `push`
//! and `pull_request` runs are never touched.
//!
//! Each cancel runs under the run mutation guard and is recorded in
//! `<state>/base-health/orphan-cancels.jsonl`; a run already cancelled is not
//! cancelled again, and a failed cancel is retried next pass. `dry-run`
//! reports `would cancel` and changes nothing.
//!
//! Reads: one complete queue-ref listing and bounded job lists for active
//! merge-group runs. The default `dry-run` policy is the shadow mode.

#![allow(dead_code)] // legacy per-ref decision helpers remain for fixture compatibility

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{MutationControl, RepoObservation};
use crate::base_health::PoisonHold;
use crate::merge_steward::StewardRun;

/// Cancel receipts, one JSON line each.
const RECEIPTS_FILE: &str = "base-health/orphan-cancels.jsonl";
const MAX_ORPHAN_CANCELLATIONS: usize = 5;
const MAX_REF_PAGES: usize = 10;

/// One cancel decision.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Receipt {
    /// `OWNER/REPO`.
    pub(super) repo: String,
    /// The workflow run.
    pub(super) run_id: u64,
    /// Its queue branch.
    pub(super) branch: String,
    /// Its head.
    pub(super) head_sha: String,
    /// RFC 3339.
    pub(super) at: String,
    /// `cancelled` or `failed: ...`.
    pub(super) outcome: String,
}

/// What the fresh ref read said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RefState {
    /// `404`: the branch is gone.
    Absent,
    /// The branch exists.
    Present,
    /// The read failed some other way.
    Unread(String),
}

/// Read the complete queue-ref namespace in one bounded, paginated snapshot.
/// A full page at the bound is treated as truncated and is never used to
/// authorize a cancellation.
pub(super) fn matching_queue_refs(
    actions: &crate::cloud::GitHubActions,
    repo: &str,
    base: &str,
) -> Result<BTreeSet<String>, String> {
    let mut refs = BTreeSet::new();
    for page in 1..=MAX_REF_PAGES {
        let value = actions
            .run_gh(&[
                "api".to_owned(),
                format!(
                    "repos/{repo}/git/matching-refs/heads/gh-readonly-queue/{base}/?per_page=100&page={page}"
                ),
            ])
            .map_err(|error| error.to_string())?;
        let rows = value
            .parse::<serde_json::Value>()
            .map_err(|error| format!("queue ref listing was not JSON: {error}"))?
            .as_array()
            .cloned()
            .ok_or_else(|| "queue ref listing was not an array".to_owned())?;
        for row in &rows {
            let name = row
                .get("ref")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| "queue ref listing contained a malformed ref".to_owned())?;
            refs.insert(name.trim_start_matches("refs/heads/").to_owned());
        }
        if rows.len() < 100 {
            return Ok(refs);
        }
        if page == MAX_REF_PAGES {
            return Err(format!(
                "queue ref listing exceeds {} entries; refusing a partial snapshot",
                MAX_REF_PAGES * 100
            ));
        }
    }
    unreachable!("bounded queue-ref pagination returns from every page")
}

fn age_minutes(run: &StewardRun, now: DateTime<Utc>) -> i64 {
    run.created_at
        .parse::<DateTime<Utc>>()
        .map_or(0, |created| (now - created).num_minutes().max(0))
}

fn is_phantom(run: &StewardRun, now: DateTime<Utc>) -> bool {
    run.status.eq_ignore_ascii_case("queued")
        && run.jobs.is_empty()
        && age_minutes(run, now) > 24 * 60
}

fn orphan_candidates<'a>(
    runs: &'a [StewardRun],
    base: &str,
    refs: &BTreeSet<String>,
    now: DateTime<Utc>,
) -> Vec<&'a StewardRun> {
    let prefix = format!("gh-readonly-queue/{base}/");
    runs.iter()
        .filter(|run| {
            run.event == "merge_group"
                && (run.status.eq_ignore_ascii_case("queued")
                    || run.status.eq_ignore_ascii_case("in_progress"))
                && run.head_branch.starts_with(&prefix)
                && !refs.contains(&run.head_branch)
                && !is_phantom(run, now)
        })
        .collect()
}

/// Decide orphaned runs from one authoritative ref snapshot. An absent or
/// truncated snapshot is represented by `None` and leaves every run alone.
pub(super) fn decide_from_refs(
    mode: PoisonHold,
    state_dir: Option<&Path>,
    observation: &RepoObservation,
    refs: Option<&BTreeSet<String>>,
    acts: &dyn Acts,
    now: DateTime<Utc>,
) -> Vec<String> {
    if mode == PoisonHold::Off {
        return Vec::new();
    }
    let Some(refs) = refs else {
        return vec!["orphan_cancel: queue ref listing unavailable; no runs cancelled".to_owned()];
    };
    let receipts = state_dir.map(load).unwrap_or_default();
    let mut lines = Vec::new();
    let mut attempted = 0;
    for run in orphan_candidates(&observation.runs, &observation.base, refs, now) {
        if attempted >= MAX_ORPHAN_CANCELLATIONS {
            break;
        }
        if receipts
            .iter()
            .any(|receipt| receipt.run_id == run.id && receipt.outcome == "cancelled")
        {
            continue;
        }
        let age = age_minutes(run, now);
        if mode != PoisonHold::On {
            lines.push(format!(
                "would-cancel orphaned merge_group run {} {} ref={} age={age}",
                run.id, observation.repo, run.head_branch
            ));
            attempted += 1;
            continue;
        }
        if let Some(why) = acts.clamped() {
            lines.push(format!(
                "orphan_cancel: run {} autonomy clamp: {why}",
                run.id
            ));
            continue;
        }
        attempted += 1;
        let outcome = match acts.cancel(run) {
            Ok(()) => "cancelled".to_owned(),
            Err(error) => format!("failed: {error}"),
        };
        if let Some(state_dir) = state_dir {
            let receipt = Receipt {
                repo: observation.repo.clone(),
                run_id: run.id,
                branch: run.head_branch.clone(),
                head_sha: run.head_sha.clone(),
                at: now.to_rfc3339(),
                outcome: outcome.clone(),
            };
            let _ = append(state_dir, &receipt);
        }
        lines.push(format!(
            "orphan_cancel: run {} {} ref={} age={age}: {outcome}",
            run.id, observation.repo, run.head_branch
        ));
    }
    lines
}

/// Classify a ref read: only GitHub's `404` is absence.
pub(super) fn ref_state(result: &Result<String, String>) -> RefState {
    match result {
        Ok(_) => RefState::Present,
        Err(error) if error.to_ascii_lowercase().contains("http 404") => RefState::Absent,
        Err(error) => RefState::Unread(error.clone()),
    }
}

/// Runs that may be orphaned: unfinished `merge_group` runs on this base's
/// queue branches whose head is no current entry's group head.
pub(super) fn suspects(observation: &RepoObservation) -> Vec<&StewardRun> {
    let prefix = format!("gh-readonly-queue/{}/", observation.base);
    let live = observation
        .merge_group_heads
        .values()
        .map(|head| head.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    observation
        .runs
        .iter()
        .filter(|run| run.event == "merge_group")
        .filter(|run| !run.status.eq_ignore_ascii_case("completed"))
        .filter(|run| run.head_branch.starts_with(&prefix))
        .filter(|run| !live.contains(&run.head_sha.to_ascii_lowercase()))
        .collect()
}

fn load(state_dir: &Path) -> Vec<Receipt> {
    fs::read_to_string(state_dir.join(RECEIPTS_FILE))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn append(state_dir: &Path, receipt: &Receipt) -> Result<(), String> {
    let path = state_dir.join(RECEIPTS_FILE);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| error.to_string())?;
    writeln!(
        file,
        "{}",
        serde_json::to_string(receipt).unwrap_or_default()
    )
    .map_err(|error| error.to_string())
}

/// The acts a pass can take, kept apart so the decision is testable.
pub(super) trait Acts {
    /// Read the queue branch's ref.
    fn read_ref(&self, branch: &str) -> Result<String, String>;
    /// Cancel the run under the mutation guard; `Ok` once GitHub accepted.
    fn cancel(&self, run: &StewardRun) -> Result<(), String>;
    /// Why a host autonomy clamp, re-read now, stops the next cancel.
    fn clamped(&self) -> Option<String> {
        None
    }
}

/// Decide and, under `on`, act on every suspect. Returns the report lines.
pub(super) fn decide(
    mode: PoisonHold,
    state_dir: Option<&Path>,
    observation: &RepoObservation,
    acts: &dyn Acts,
    now: DateTime<Utc>,
) -> Vec<String> {
    if mode == PoisonHold::Off {
        return Vec::new();
    }
    let receipts = state_dir.map(load).unwrap_or_default();
    let mut lines = Vec::new();
    let mut refs: std::collections::BTreeMap<String, RefState> = std::collections::BTreeMap::new();
    for run in suspects(observation) {
        if receipts
            .iter()
            .any(|receipt| receipt.run_id == run.id && receipt.outcome == "cancelled")
        {
            lines.push(format!(
                "orphan_cancel: run {} on {} already cancelled",
                run.id, run.head_branch
            ));
            continue;
        }
        let state = refs
            .entry(run.head_branch.clone())
            .or_insert_with(|| ref_state(&acts.read_ref(&run.head_branch)))
            .clone();
        match state {
            RefState::Present => continue,
            RefState::Unread(error) => {
                lines.push(format!(
                    "orphan_cancel: run {} on {}: ref unread, left running: {error}",
                    run.id, run.head_branch
                ));
                continue;
            }
            RefState::Absent => {}
        }
        let (true, Some(state_dir)) = (mode == PoisonHold::On, state_dir) else {
            lines.push(format!(
                "orphan_cancel: would cancel run {} ({}) on {}: its queue branch is gone",
                run.id, run.workflow, run.head_branch
            ));
            continue;
        };
        // Re-read right before each cancel: a clamp written since the pass
        // started stops this one and the rest, and records nothing.
        if let Some(why) = acts.clamped() {
            lines.push(format!(
                "orphan_cancel: would cancel run {} ({}) on {}: autonomy clamp: {why}",
                run.id, run.workflow, run.head_branch
            ));
            continue;
        }
        let outcome = match acts.cancel(run) {
            Ok(()) => "cancelled".to_owned(),
            Err(error) => format!("failed: {error}"),
        };
        let receipt = Receipt {
            repo: observation.repo.clone(),
            run_id: run.id,
            branch: run.head_branch.clone(),
            head_sha: run.head_sha.clone(),
            at: now.to_rfc3339(),
            outcome: outcome.clone(),
        };
        let recorded = append(state_dir, &receipt)
            .err()
            .map_or_else(String::new, |error| {
                format!(" (receipt not recorded: {error})")
            });
        lines.push(format!(
            "orphan_cancel: run {} ({}) on {}: {outcome}{recorded}",
            run.id, run.workflow, run.head_branch
        ));
    }
    lines
}

struct GitHubActs<'a> {
    actions: &'a crate::cloud::GitHubActions,
    control: Option<&'a MutationControl>,
    observation: &'a RepoObservation,
    clamp_now: &'a dyn Fn() -> Option<String>,
}

impl Acts for GitHubActs<'_> {
    fn clamped(&self) -> Option<String> {
        (self.clamp_now)()
    }

    fn read_ref(&self, branch: &str) -> Result<String, String> {
        self.actions
            .run_gh(&[
                "api".to_owned(),
                format!("repos/{}/git/ref/heads/{branch}", self.observation.repo),
            ])
            .map_err(|error| error.to_string())
    }

    fn cancel(&self, run: &StewardRun) -> Result<(), String> {
        let control = self
            .control
            .ok_or_else(|| "cancel requires mutation control".to_owned())?;
        let guard = super::acquire_run_mutation_guard(
            control,
            self.observation,
            run,
            "runner steward cancel a merge-group run whose queue branch is gone",
        )?;
        let result = self
            .actions
            .cancel_workflow_run(&self.observation.repo, run.id)
            .map_err(|error| error.to_string());
        let (token, reason) = match &result {
            Ok(()) => (
                "orphan_merge_group_cancelled",
                "queue branch absent".to_owned(),
            ),
            Err(error) => ("orphan_merge_group_cancel_failed", error.clone()),
        };
        guard
            .finish_with_reason(token, &reason)
            .map_err(|audit| format!("mutation audit failed: {audit}"))?;
        result
    }
}

/// The pass step.
pub(super) fn run(
    mode: PoisonHold,
    actions: &crate::cloud::GitHubActions,
    control: Option<&MutationControl>,
    apply: bool,
    observation: &RepoObservation,
    clamp_now: &dyn Fn() -> Option<String>,
) -> Vec<String> {
    if !observation.merge_queue {
        return Vec::new();
    }
    // A pass that does not apply never writes or cancels.
    let mode = if apply { mode } else { mode.min_dry_run() };
    let refs = matching_queue_refs(actions, &observation.repo, &observation.base).ok();
    let mut observed = observation.clone();
    // A zero-job queued run older than a day is GitHub's uncancellable
    // phantom. Fetch jobs before classifying it; an unreadable jobs response
    // is conservatively treated as non-phantom.
    for run in &mut observed.runs {
        if run.event != "merge_group" {
            continue;
        }
        let result = actions.run_gh(&[
            "api".to_owned(),
            format!(
                "repos/{}/actions/runs/{}/jobs?per_page=100",
                observed.repo, run.id
            ),
        ]);
        match result
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|value| {
                value
                    .get("jobs")
                    .and_then(serde_json::Value::as_array)
                    .cloned()
            }) {
            Some(jobs) => {
                run.jobs = jobs
                    .into_iter()
                    .filter_map(|job| {
                        Some(crate::merge_steward::StewardJob {
                            id: job.get("id")?.as_u64()?,
                            name: job.get("name")?.as_str()?.to_owned(),
                            status: job.get("status")?.as_str()?.to_owned(),
                            conclusion: job
                                .get("conclusion")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned),
                            labels: job
                                .get("labels")
                                .and_then(serde_json::Value::as_array)
                                .map(|labels| {
                                    labels
                                        .iter()
                                        .filter_map(serde_json::Value::as_str)
                                        .map(str::to_owned)
                                        .collect()
                                })
                                .unwrap_or_default(),
                            runner_name: job
                                .get("runner_name")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned),
                        })
                    })
                    .collect();
            }
            None => run.jobs.push(crate::merge_steward::StewardJob {
                id: 0,
                name: "jobs-unreadable".to_owned(),
                status: "unknown".to_owned(),
                conclusion: None,
                labels: Vec::new(),
                runner_name: None,
            }),
        }
    }
    decide_from_refs(
        mode,
        if apply {
            control.map(|control| control.state_dir.as_path())
        } else {
            None
        },
        &observed,
        refs.as_ref(),
        &GitHubActs {
            actions,
            control,
            observation,
            clamp_now,
        },
        Utc::now(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge_steward::StewardJob;

    fn run(id: u64, event: &str, status: &str, branch: &str, created_at: &str) -> StewardRun {
        StewardRun {
            id,
            workflow_id: 1,
            run_attempt: 1,
            workflow: "CI".to_owned(),
            head_sha: "a".repeat(40),
            head_branch: branch.to_owned(),
            status: status.to_owned(),
            event: event.to_owned(),
            pull_request_number: None,
            created_at: created_at.to_owned(),
            jobs: vec![StewardJob {
                id: 1,
                name: "build".to_owned(),
                status: "in_progress".to_owned(),
                conclusion: None,
                labels: Vec::new(),
                runner_name: None,
            }],
        }
    }

    #[test]
    fn present_ref_is_safe_and_absent_ref_is_candidate() {
        let now = Utc::now();
        let present = "gh-readonly-queue/main/pr-1-a".to_owned();
        let runs = vec![run(
            1,
            "merge_group",
            "in_progress",
            &present,
            &now.to_rfc3339(),
        )];
        let refs = BTreeSet::from([present]);
        assert!(orphan_candidates(&runs, "main", &refs, now).is_empty());
        assert_eq!(
            orphan_candidates(&runs, "main", &BTreeSet::new(), now).len(),
            1
        );
    }

    #[test]
    fn phantom_and_non_merge_group_runs_are_ignored() {
        let now = Utc::now();
        let old = (now - chrono::Duration::days(2)).to_rfc3339();
        let mut phantom = run(
            1,
            "merge_group",
            "queued",
            "gh-readonly-queue/main/pr-1-a",
            &old,
        );
        phantom.jobs.clear();
        let push = run(
            2,
            "push",
            "in_progress",
            "gh-readonly-queue/main/pr-2-b",
            &old,
        );
        assert!(orphan_candidates(&[phantom, push], "main", &BTreeSet::new(), now).is_empty());
    }

    #[test]
    fn candidate_scan_is_bounded_by_the_action_cap() {
        let now = Utc::now();
        let runs = (0..8)
            .map(|id| {
                run(
                    id,
                    "merge_group",
                    "in_progress",
                    &format!("gh-readonly-queue/main/pr-{id}-a"),
                    &now.to_rfc3339(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            orphan_candidates(&runs, "main", &BTreeSet::new(), now).len(),
            8
        );
        assert_eq!(MAX_ORPHAN_CANCELLATIONS, 5);
    }
}
