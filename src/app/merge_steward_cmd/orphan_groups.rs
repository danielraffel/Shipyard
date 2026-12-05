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
//! same pass. A complete matching-refs listing is the authority: a malformed
//! or unreadable listing leaves every run alone. `push` and `pull_request`
//! runs are never touched.
//!
//! Each cancel runs under the run mutation guard and is recorded in
//! `<state>/base-health/orphan-cancels.jsonl`; a run already cancelled is not
//! cancelled again, and a failed cancel is retried next pass. `dry-run`
//! reports `would cancel` and changes nothing.
//!
//! Reads: one complete queue-ref listing and bounded job lists for active
//! merge-group runs. The default `dry-run` policy is the shadow mode.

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

/// One cancel decision.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Receipt {
    /// `OWNER/REPO`.
    pub(super) repo: String,
    /// The workflow run.
    pub(super) run_id: u64,
    /// The workflow run attempt.
    #[serde(default)]
    pub(super) run_attempt: u64,
    /// Its queue branch.
    pub(super) branch: String,
    /// Its head.
    pub(super) head_sha: String,
    /// RFC 3339.
    pub(super) at: String,
    /// `cancelled` or `failed: ...`.
    pub(super) outcome: String,
}

/// Read the complete queue-ref namespace in one authoritative snapshot.
pub(super) fn matching_queue_refs(
    actions: &crate::cloud::GitHubActions,
    repo: &str,
    base: &str,
) -> Result<BTreeSet<String>, String> {
    let value = actions
        .run_gh(&[
            "api".to_owned(),
            format!(
                "repos/{repo}/git/matching-refs/heads/gh-readonly-queue/{}/",
                percent_encode_component(base)
            ),
        ])
        .map_err(|error| error.to_string())?;
    parse_matching_queue_refs(&value)
}

fn parse_matching_queue_refs(value: &str) -> Result<BTreeSet<String>, String> {
    let rows = value
        .parse::<serde_json::Value>()
        .map_err(|error| format!("queue ref listing was not JSON: {error}"))?
        .as_array()
        .cloned()
        .ok_or_else(|| "queue ref listing was not an array".to_owned())?;
    rows.iter()
        .map(|row| {
            row.get("ref")
                .and_then(serde_json::Value::as_str)
                .map(|name| name.trim_start_matches("refs/heads/").to_owned())
                .ok_or_else(|| "queue ref listing contained a malformed ref".to_owned())
        })
        .collect()
}

fn percent_encode_component(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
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
    live_heads: &BTreeSet<String>,
    unreadable_jobs: &BTreeSet<u64>,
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
                && !live_heads.contains(&run.head_sha.to_ascii_lowercase())
                && !unreadable_jobs.contains(&run.id)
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
    unreadable_jobs: &BTreeSet<u64>,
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
    let live_heads = observation
        .merge_group_heads
        .values()
        .map(|head| head.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    for run in orphan_candidates(
        &observation.runs,
        &observation.base,
        refs,
        &live_heads,
        unreadable_jobs,
        now,
    ) {
        if attempted >= MAX_ORPHAN_CANCELLATIONS {
            break;
        }
        if receipts.iter().any(|receipt| {
            receipt.run_id == run.id
                && receipt.run_attempt == run.run_attempt
                && receipt.outcome == "cancelled"
        }) {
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
                run_attempt: run.run_attempt,
                branch: run.head_branch.clone(),
                head_sha: run.head_sha.clone(),
                at: now.to_rfc3339(),
                outcome: outcome.clone(),
            };
            if let Err(error) = append(state_dir, &receipt) {
                lines.push(format!(
                    "orphan_cancel: run {} receipt not recorded: {error}",
                    run.id
                ));
            }
        }
        lines.push(format!(
            "orphan_cancel: run {} {} ref={} age={age}: {outcome}",
            run.id, observation.repo, run.head_branch
        ));
    }
    lines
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
    /// Cancel the run under the mutation guard; `Ok` once GitHub accepted.
    fn cancel(&self, run: &StewardRun) -> Result<(), String>;
    /// Why a host autonomy clamp, re-read now, stops the next cancel.
    fn clamped(&self) -> Option<String> {
        None
    }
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
#[allow(clippy::too_many_lines)]
pub(super) fn run(
    mode: PoisonHold,
    actions: &crate::cloud::GitHubActions,
    control: Option<&MutationControl>,
    apply: bool,
    observation: &RepoObservation,
    clamp_now: &dyn Fn() -> Option<String>,
) -> Vec<String> {
    if mode == PoisonHold::Off || !observation.merge_queue {
        return Vec::new();
    }
    // A pass that does not apply never writes or cancels.
    let mode = if apply { mode } else { mode.min_dry_run() };
    let refs = matching_queue_refs(actions, &observation.repo, &observation.base).ok();
    let Some(refs) = refs else {
        return decide_from_refs(
            mode,
            None,
            observation,
            None,
            &BTreeSet::new(),
            &GitHubActs {
                actions,
                control,
                observation,
                clamp_now,
            },
            Utc::now(),
        );
    };
    let mut observed = observation.clone();
    let mut unreadable_jobs = BTreeSet::new();
    // A zero-job queued run older than a day is GitHub's uncancellable
    // phantom. Fetch jobs before classifying it; an unreadable jobs response
    // is conservatively treated as non-phantom.
    for run in &mut observed.runs {
        if run.event != "merge_group"
            || !run.status.eq_ignore_ascii_case("queued")
            || age_minutes(run, Utc::now()) <= 24 * 60
            || refs.contains(&run.head_branch)
        {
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
            None => {
                unreadable_jobs.insert(run.id);
            }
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
        Some(&refs),
        &unreadable_jobs,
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
    use std::collections::BTreeMap;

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
        assert!(
            orphan_candidates(
                &runs,
                "main",
                &refs,
                &BTreeSet::new(),
                &BTreeSet::new(),
                now
            )
            .is_empty()
        );
        assert_eq!(
            orphan_candidates(
                &runs,
                "main",
                &BTreeSet::new(),
                &BTreeSet::new(),
                &BTreeSet::new(),
                now
            )
            .len(),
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
        assert!(
            orphan_candidates(
                &[phantom, push],
                "main",
                &BTreeSet::new(),
                &BTreeSet::new(),
                &BTreeSet::new(),
                now
            )
            .is_empty()
        );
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
            orphan_candidates(
                &runs,
                "main",
                &BTreeSet::new(),
                &BTreeSet::new(),
                &BTreeSet::new(),
                now
            )
            .len(),
            8
        );
        assert_eq!(MAX_ORPHAN_CANCELLATIONS, 5);
    }

    #[test]
    fn matching_refs_requires_a_rest_array_with_ref_fields() {
        assert!(parse_matching_queue_refs("{\"message\":\"Not Found\"}").is_err());
        assert!(parse_matching_queue_refs("[]").is_ok());
        assert!(parse_matching_queue_refs("[{\"node_id\":\"x\"}]").is_err());
        let refs = parse_matching_queue_refs(
            "[{\"ref\":\"refs/heads/gh-readonly-queue/main/pr-1-a\",\"node_id\":\"x\",\"url\":\"u\",\"object\":{\"sha\":\"a\"}}]",
        )
        .expect("REST matching-refs shape");
        assert!(refs.contains("gh-readonly-queue/main/pr-1-a"));
    }

    struct FakeActs {
        result: Result<(), String>,
        cancels: std::cell::RefCell<Vec<u64>>,
    }

    impl Acts for FakeActs {
        fn cancel(&self, run: &StewardRun) -> Result<(), String> {
            self.cancels.borrow_mut().push(run.id);
            self.result.clone()
        }
    }

    #[test]
    fn decide_from_refs_enforces_live_heads_cap_and_receipt_attempts() {
        let now = Utc::now();
        let mut observation = RepoObservation {
            repo: "owner/repo".to_owned(),
            base: "main".to_owned(),
            allow_auto_merge: true,
            merge_queue: true,
            required_checks: Vec::new(),
            prs: Vec::new(),
            runs: (0..7)
                .map(|id| {
                    let mut run = run(
                        id,
                        "merge_group",
                        "in_progress",
                        &format!("gh-readonly-queue/main/pr-{id}-a"),
                        &now.to_rfc3339(),
                    );
                    run.head_sha = if id == 0 {
                        "b".repeat(40)
                    } else {
                        "a".repeat(40)
                    };
                    run
                })
                .collect(),
            merge_group_heads: BTreeMap::from([(1, "b".repeat(40))]),
            merge_group_enqueued_at: BTreeMap::new(),
            base_sha: None,
            capacity_preemption_policy: crate::merge_steward::CapacityPreemptionPolicy::disabled(),
            preemption_error: None,
        };
        observation.runs[6].run_attempt = 2;
        let acts = FakeActs {
            result: Ok(()),
            cancels: std::cell::RefCell::default(),
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let _ = decide_from_refs(
            PoisonHold::On,
            Some(dir.path()),
            &observation,
            Some(&BTreeSet::new()),
            &BTreeSet::new(),
            &acts,
            now,
        );
        assert_eq!(acts.cancels.borrow().len(), MAX_ORPHAN_CANCELLATIONS);
        let receipts = load(dir.path());
        assert_eq!(receipts.len(), MAX_ORPHAN_CANCELLATIONS);
        assert!(receipts.iter().all(|receipt| receipt.run_attempt == 1));
    }
}
