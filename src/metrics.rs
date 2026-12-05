#![allow(missing_docs)]

pub mod fleet_capacity;
pub mod freshness;
pub mod github_import;
pub mod github_merge_receipts;
pub mod import_schedule;
pub mod job_name;
pub mod merge_receipt;
pub mod merge_receipt_handoff;
pub mod project_key;
pub mod proxy;
mod proxy_store;

// Total receipts, joined receipts, wasted milliseconds, measured samples,
// and samples with missing or invalid durations, respectively.
type SafeMergeSummary = (usize, usize, i64, usize, usize);

/// The baseline throughput stream is the protected default branch. The
/// collector's merge-receipt health gate is bound to this same branch.
const SCORECARD_BASE_BRANCH: &str = "main";

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use project_key::ProjectKey;

/// Reserved provider identity for authenticated local queue timing rows.
pub const QUEUE_PROVIDER: &str = "shipyard-queue";
pub(crate) const QUEUE_AUTHORITY_TOKEN: &str = "shipyard-queue-terminal-v1";

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct QueueTerminalTiming {
    pub queue_job_id: String,
    pub queue_identity: String,
    pub disposition: String,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub total_ms: Option<i64>,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct QueueTimingRow {
    pub queue_job_id: String,
    pub queue_identity: String,
    pub queue_disposition: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub total_ms: Option<i64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RepeatedWorkSupersededTiming {
    pub shadow_rows: usize,
    pub distinct_superseded_jobs: usize,
    pub matched_clean: usize,
    pub excluded_uncertain: usize,
    pub excluded_cancelled: usize,
    pub unmatched: usize,
    pub superseded_runtime_ms: Option<i64>,
    pub final_attempt_only: bool,
}

/// Durable Shipyard metrics store backed by `SQLite`.
#[derive(Debug)]
pub struct MetricsStore {
    path: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
struct ExistingMergeReceipt {
    schema: String,
    repo: String,
    project: String,
    base_branch: String,
    pr: i64,
    head_sha: String,
    validated_head_sha: String,
    merge_commit_sha: String,
    merged_at: String,
    source: String,
    required_checks_json: String,
    gate_receipt_sha256: String,
    evidence: String,
}

#[derive(Debug, PartialEq, Eq)]
#[allow(dead_code)] // The durable handoff row is consumed by the staged authenticated importer surface.
struct ExistingMergeReceiptHandoff {
    schema: String,
    repo: String,
    project: String,
    base_branch: String,
    payload_sha256: String,
    producer_host_id: String,
    producer_session_generation: i64,
    route: String,
    destination: String,
    known_hosts_sha256: String,
    executable_sha256: String,
    issued_at: String,
    expires_at: String,
}

/// Input for a low-friction `shipyard metrics record` call.
#[derive(Clone, Debug, Default)]
pub struct MetricRecordInput {
    pub project: String,
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub sha: Option<String>,
    pub pr: Option<i64>,
    pub workflow: Option<String>,
    pub profile: Option<String>,
    pub routing_decision: Option<String>,
    pub job: String,
    pub target: Option<String>,
    pub platform: Option<String>,
    pub backend: Option<String>,
    pub provider: Option<String>,
    pub runner: Option<String>,
    pub host: Option<String>,
    pub step: Option<String>,
    pub duration_ms: i64,
    pub status: String,
    pub exit_code: Option<i64>,
    pub failure_class: Option<String>,
    pub external_id: Option<String>,
    /// Stable identity shared by all observations and phase rows for one job.
    /// When omitted, a provider/external-id pair supplies a deterministic
    /// fallback; observations without either identity remain uncorrelated.
    pub correlation_id: Option<String>,
    /// Time the provider placed the job in its queue, when authoritative.
    pub queued_at: Option<DateTime<Utc>>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    /// Authoritative cache reuse observation for this step, when supplied.
    pub cache_hit: Option<bool>,
    /// Whether a runner was ever assigned to the job; `None` when unknown.
    /// Starvation (cancelled before any runner) is measured from this.
    pub runner_assigned: Option<bool>,
    /// Runner labels the job requested, when known.
    pub labels: Option<Vec<String>>,
    /// GitHub workflow event that produced the run, when authoritative.
    pub event: Option<String>,
    /// Provider-owned workflow run identity, distinct from the local `SQLite`
    /// run row id.
    pub provider_run_id: Option<i64>,
    /// Provider-owned attempt number for the workflow run.
    pub run_attempt: Option<i64>,
    /// Authoritative commit built by the provider. This is kept separately
    /// from the caller's generic `sha` so a missing provider field stays
    /// unknown rather than being guessed from a branch or PR.
    pub head_sha: Option<String>,
    /// Authenticated provenance label. Absent means unknown and is excluded
    /// from promotion-oriented scorecard populations.
    pub provenance: Option<String>,
    /// Internal qualification bit; caller-provided provenance text is never
    /// eligible for scorecard promotion unless an authenticated importer sets
    /// this explicitly.
    pub provenance_verified: bool,
}

/// Shadow-only classification for queue work that the current enqueue policy
/// would supersede or repeat.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RepeatedWorkKind {
    /// A pending job for the same queue scope has an older exact head.
    SupersededExactHead,
    /// A pending job already has the same exact head and queue scope.
    DuplicateExactHeadConfig,
}

impl RepeatedWorkKind {
    /// Stable storage label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SupersededExactHead => "superseded_exact_head",
            Self::DuplicateExactHeadConfig => "duplicate_exact_head_config",
        }
    }
}

/// One queue repeated-work observation. This is accounting only; it does not
/// authorize skipping or alter queue state transitions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RepeatedWorkShadowInput {
    pub kind: RepeatedWorkKind,
    pub branch: String,
    pub sha: String,
    pub target_config: String,
    pub mode: String,
    pub job_id: String,
    pub superseded_job_id: String,
    pub superseded_sha: String,
}

/// Persisted repeated-work observation returned by the read-side query.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RepeatedWorkShadowRow {
    pub observed_at: String,
    pub kind: String,
    pub branch: String,
    pub sha: String,
    pub target_config: String,
    pub mode: String,
    pub job_id: String,
    pub superseded_job_id: String,
    pub superseded_sha: String,
}

/// Read-only repeated-work accounting from shadow observations and
/// authoritative timing for the superseded queue jobs. `duration_ms` is the
/// measured runtime of superseded jobs only; it is never inferred from the
/// surviving job or presented as savings when the superseded job is unmatched.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RepeatedWorkCostSummary {
    pub cost_basis: &'static str,
    pub observations: usize,
    pub superseded_exact_head: usize,
    pub duplicate_exact_head_config: usize,
    pub joined_durations: usize,
    pub unknown_durations: usize,
    pub duration_ms: Option<i64>,
    pub shadow_rows: usize,
    pub distinct_superseded_jobs: usize,
    pub matched_clean: usize,
    pub excluded_uncertain: usize,
    pub excluded_cancelled: usize,
    pub unmatched: usize,
    pub timing_basis: &'static str,
    pub since_days: i64,
    pub final_attempt_only: bool,
}

/// One grouped timing summary row.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MetricsSummaryRow {
    pub project: String,
    pub target: String,
    pub backend: String,
    pub host: String,
    pub provider: String,
    pub count: usize,
    pub failures: usize,
    pub failure_rate: f64,
    pub min_ms: Option<i64>,
    pub p50_ms: Option<i64>,
    pub p90_ms: Option<i64>,
    pub max_ms: Option<i64>,
    pub avg_ms: Option<i64>,
}

/// One recent job row for `metrics list`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MetricsJobRow {
    pub project: String,
    pub repo: Option<String>,
    pub workflow: Option<String>,
    pub job: String,
    pub target: Option<String>,
    pub backend: Option<String>,
    pub provider: Option<String>,
    pub host: Option<String>,
    pub status: String,
    pub total_ms: Option<i64>,
    pub completed_at: Option<String>,
    pub external_id: Option<String>,
    pub correlation_id: Option<String>,
}

/// One persisted phase measurement for a correlated job.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MetricPhaseRow {
    pub correlation_id: Option<String>,
    pub phase: String,
    pub status: String,
    pub duration_ms: i64,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
}

/// Agent-facing finding emitted by watch/advise.
#[derive(Clone, Debug, Serialize)]
pub struct MetricsFinding {
    pub severity: String,
    pub lane: String,
    pub signal: String,
    pub message: String,
    pub sample_count: usize,
    pub suggested_poll_interval_secs: u64,
    pub recommended_actions: Vec<String>,
    /// Basis of this finding's verdict: `proxy` (load-independent counts) or
    /// `wall_time` (load-dependent durations).
    pub basis: &'static str,
    /// Full before/after comparison, when the finding came from one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparison: Option<proxy::Comparison>,
    /// What the finding's sample counts count, when it states shares.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub denominator: Option<Denominator>,
    /// Whether the lane holds a required status check.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateClass>,
}

/// The denominator behind a lane's shares. Every share is over job rows, each
/// judged by that job's own conclusion; a workflow run's conclusion (which an
/// advisory job elsewhere in the run can turn red) is never used.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Denominator {
    /// Always `jobs`.
    pub unit: &'static str,
    /// Job rows in the earlier window.
    pub previous_jobs: usize,
    /// Job rows in the later window.
    pub current_jobs: usize,
    /// Earlier-window jobs that finished success or failure: the
    /// `failure_share` denominator.
    pub previous_decided: usize,
    /// Later-window jobs that finished success or failure.
    pub current_decided: usize,
    /// Distinct job (check) names in the lane.
    pub job_names: Vec<String>,
}

/// Whether a lane gates merges.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GateClass {
    /// Holds a required status check.
    Required,
    /// Holds only jobs that are not required checks.
    Advisory,
    /// No required-check set was supplied.
    Unclassified,
}

/// How `metrics summary` groups rows by machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SummaryGroupBy {
    /// The recorded machine name: an ephemeral runner name when a job was
    /// imported from GitHub.
    #[default]
    Runner,
    /// The physical host behind the runner (see [`host_group`]).
    Host,
}

/// Compact, bounded stewardship scorecard. Fields that the metrics store does
/// not yet capture are reported explicitly instead of inferred.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StewardshipScorecard {
    pub project: String,
    pub since_days: i64,
    pub job_samples: usize,
    pub successful_jobs: usize,
    pub failed_jobs: usize,
    pub other_jobs: usize,
    pub failure_rate: Option<f64>,
    pub worker_minutes: f64,
    pub duration_samples: usize,
    pub worker_minutes_coverage: ScorecardCoverage,
    pub duration_p50_ms: Option<i64>,
    pub duration_p90_ms: Option<i64>,
    pub queue_samples: usize,
    pub queue_p50_ms: Option<i64>,
    pub queue_p90_ms: Option<i64>,
    /// Wall-clock compute minutes spent on failed or cancelled jobs. This is a
    /// cost proxy: a cancelled or failed attempt may be retried.
    pub wasted_compute_minutes: f64,
    /// Number of failed or cancelled jobs contributing to
    /// [`Self::wasted_compute_minutes`].
    pub wasted_compute_samples: usize,
    /// Coverage of measured duration across failed or cancelled jobs.
    pub wasted_compute_coverage: ScorecardCoverage,
    /// Queue wait minutes with an authoritative queued timestamp.
    /// This is the coordination-cost proxy.
    pub coordination_minutes: f64,
    /// Number of jobs contributing to [`Self::coordination_minutes`].
    pub coordination_samples: usize,
    /// Coverage of authoritative queue timing across completed job samples.
    /// This keeps a queue-wait total from being mistaken for a complete
    /// coordination-cost measurement when some jobs have no queued timestamp.
    pub coordination_coverage: ScorecardCoverage,
    /// Failed-attempt compute minutes. Cancellations are kept in
    /// `wasted_compute_minutes` but are not called rework without evidence
    /// that a replacement attempt ran.
    pub rework_compute_minutes: f64,
    /// Number of failed attempts contributing to rework compute.
    pub rework_compute_samples: usize,
    /// Coverage of measured duration across failed attempts. Failed attempts
    /// without a valid duration remain visible in the denominator and keep
    /// this metric partial or unavailable.
    pub rework_compute_coverage: ScorecardCoverage,
    /// Sum of measured queue and failed-attempt compute minutes.
    pub coordination_rework_minutes: f64,
    /// Combined coverage for the queue-wait and failed-attempt components.
    /// The aggregate is partial when either component is incomplete.
    pub coordination_rework_coverage: ScorecardCoverage,
    /// Merge receipts are not currently part of the local metrics schema.
    /// Keep this explicit instead of dividing by distinct PRs and calling
    /// those changes safely merged.
    pub safely_merged_changes: ScorecardCoverage,
    /// Wasted compute per safely merged change; unavailable until merge
    /// receipts are imported.
    pub wasted_compute_per_safely_merged_change: ScorecardCoverage,
    pub distinct_pull_requests: usize,
    pub pull_requests_per_day: f64,
    pub pull_request_throughput: ScorecardCoverage,
    pub cache_samples: usize,
    pub cache_hits: usize,
    pub cache_hit_rate: Option<f64>,
    pub submit_to_receipt: ScorecardCoverage,
    pub model_token_use: ScorecardCoverage,
    /// Observation-only eligible `TartCI` slot-hours in this window. Unknown
    /// samples remain visible and make the denominator partial.
    pub fleet_capacity: FleetCapacityDenominator,
    /// Safely merged changes per eligible fleet-hour. This is unavailable
    /// without both durable safe-merge receipts and measured capacity.
    pub safely_merged_changes_per_eligible_slot_hour: ScorecardCoverage,
    /// Basis of `comparison.verdict`.
    pub basis: &'static str,
    /// Load-independent proxies over this window (project-wide).
    pub proxies: Vec<proxy::ProxyValue>,
    /// This window against the equal-length window before it. Duration
    /// fields above are wall-clock and load-dependent; they are context.
    pub comparison: proxy::Comparison,
    /// Counts of completed samples by authenticated provenance. Unknown rows
    /// are retained for audit but never promoted into a provenance-qualified
    /// population.
    pub provenance: ScorecardProvenance,
    #[serde(skip_serializing)]
    pub strata: ScorecardStrata,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FleetCapacityDenominator {
    pub status: String,
    pub reason: String,
    /// Currentness of the newest producer validity interval. This is separate
    /// from `status`, which describes historical window coverage.
    pub freshness_status: String,
    pub latest_valid_until: Option<DateTime<Utc>>,
    pub freshness_reason: String,
    pub sample_count: usize,
    pub verified_samples: usize,
    pub unknown_samples: usize,
    pub host_target_count: usize,
    pub eligible_slot_hours: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ScorecardProvenance {
    pub production: usize,
    pub synthetic: usize,
    pub unknown: usize,
    pub eligible_samples: usize,
    pub status: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ScorecardStrata {
    pub normal_pr: usize,
    pub merge_group: usize,
    pub rerun: usize,
    pub unclassified: usize,
    pub status: String,
}

/// Authenticated producer receipt for the CI strata contract. Counts are
/// jobs, never runs; consumers own any minimum-sample policy.
pub const AUTHENTICATED_STRATA_SCHEMA: &str = "shipyard-metrics-strata/v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AuthenticatedStratum {
    pub observed_jobs: usize,
    pub qualified_jobs: usize,
    pub provenance: String,
    pub coverage: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AuthenticatedStrataAggregate {
    pub observed_jobs: usize,
    pub qualified_jobs: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AuthenticatedStrataReceipt {
    pub schema: String,
    pub repo: String,
    pub window_since: String,
    pub window_until: String,
    pub source_head: String,
    pub generated_at: String,
    pub unit: String,
    pub strata: AuthenticatedStrata,
    pub aggregate: AuthenticatedStrataAggregate,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AuthenticatedStrata {
    pub normal_pr: AuthenticatedStratum,
    pub merge_group: AuthenticatedStratum,
    pub rerun: AuthenticatedStratum,
    pub unclassified: AuthenticatedStratum,
}

#[derive(Clone, Copy, Debug, Default)]
struct StratumAccumulator {
    observed_jobs: usize,
    qualified_jobs: usize,
    authenticated: usize,
    unverified: usize,
    unknown: usize,
    invalid_identity: usize,
    verified_nonproduction: usize,
}

impl From<StratumAccumulator> for AuthenticatedStratum {
    fn from(value: StratumAccumulator) -> Self {
        let (provenance, reason) = if value.observed_jobs == 0 {
            (
                "unknown",
                "no completed jobs observed in this stratum".to_owned(),
            )
        } else if value.unknown > 0 {
            (
                "unknown",
                format!(
                    "{} of {} jobs lack authenticated provenance",
                    value.unknown, value.observed_jobs
                ),
            )
        } else if value.verified_nonproduction > 0 {
            (
                "authenticated",
                format!(
                    "{} jobs have verified non-production provenance; excluded from production qualification",
                    value.verified_nonproduction
                ),
            )
        } else if value.unverified > 0 {
            (
                "unverified",
                format!(
                    "{} of {} jobs have unverified provenance",
                    value.unverified, value.observed_jobs
                ),
            )
        } else if value.invalid_identity > 0 {
            (
                "authenticated",
                format!(
                    "{} jobs lack a valid provider/run/head/attempt identity or required pull-request identity",
                    value.invalid_identity
                ),
            )
        } else {
            (
                "authenticated",
                "all observed jobs have authenticated identity".to_owned(),
            )
        };
        let coverage = if value.observed_jobs == 0 {
            "unavailable"
        } else {
            // The current importer does not publish a window-completeness
            // receipt; this is an observed recent-N workflow-run window.
            "partial"
        };
        let qualified_jobs = if provenance == "authenticated" && value.verified_nonproduction == 0 {
            value.qualified_jobs
        } else {
            // Mixed or unverified provenance may remain visible as observed,
            // but cannot contribute any qualified population.
            0
        };
        let reason = if value.observed_jobs > 0 {
            format!(
                "{reason}; workflow-run import window completeness unproven; recent-N runs only"
            )
        } else {
            reason
        };
        AuthenticatedStratum {
            observed_jobs: value.observed_jobs,
            qualified_jobs,
            provenance: provenance.to_owned(),
            coverage: coverage.to_owned(),
            reason,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ScorecardCoverage {
    pub status: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
}

type ScorecardSample = (
    String,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<i64>,
);

fn queue_timing_rank(s: &str) -> u8 {
    match s {
        "clean" => 0,
        "cancelled_mid_run" => 1,
        "uncertain" => 2,
        _ => 3,
    }
}

fn repeated_work_cutoff(since_days: i64) -> Result<String, Box<dyn std::error::Error>> {
    if since_days <= 0 {
        return Err("repeated-work baseline window must be positive".into());
    }
    let window = Duration::try_days(since_days)
        .ok_or("repeated-work baseline window is outside the timestamp range")?;
    Utc::now()
        .checked_sub_signed(window)
        .ok_or_else(|| "repeated-work baseline cutoff is outside the timestamp range".into())
        .map(|cutoff| cutoff.to_rfc3339())
}

impl MetricsStore {
    pub(crate) fn record_queue_terminal(
        &self,
        token: &str,
        timing: &QueueTerminalTiming,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if token != QUEUE_AUTHORITY_TOKEN
            || timing.queue_job_id.is_empty()
            || timing.queue_identity.is_empty()
        {
            return Err("unauthorized queue timing writer".into());
        }
        let disposition = match timing.disposition.as_str() {
            "clean" | "cancelled_mid_run" | "uncertain" => timing.disposition.as_str(),
            _ => return Err("invalid queue timing disposition".into()),
        };
        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&self.path)?;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT queue_identity, disposition FROM queue_timing WHERE queue_job_id=?1",
                params![timing.queue_job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((identity, old)) = existing {
            if identity != timing.queue_identity {
                return Err("queue identity mismatch".into());
            }
            if queue_timing_rank(&old) >= queue_timing_rank(disposition) {
                tx.commit()?;
                return Ok(());
            }
            tx.execute(
                "UPDATE queue_timing SET disposition=?2, started_at=?3, completed_at=?4, total_ms=?5, recorded_at=?6 WHERE queue_job_id=?1",
                params![timing.queue_job_id, disposition, timing.started_at.map(|v| v.to_rfc3339()), timing.completed_at.map(|v| v.to_rfc3339()), (disposition == "clean").then_some(timing.total_ms).flatten().filter(|v| *v >= 0), Utc::now().to_rfc3339()],
            )?;
            tx.commit()?;
            return Ok(());
        }
        tx.execute(
            "INSERT INTO queue_timing (queue_job_id, queue_identity, disposition, started_at, completed_at, total_ms, recorded_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![timing.queue_job_id, timing.queue_identity, disposition, timing.started_at.map(|v| v.to_rfc3339()), timing.completed_at.map(|v| v.to_rfc3339()), (disposition == "clean").then_some(timing.total_ms).flatten().filter(|v| *v >= 0), Utc::now().to_rfc3339()],
        )?;
        tx.commit()?;
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn read_queue_timing(
        &self,
        queue_job_id: &str,
    ) -> Result<Option<QueueTimingRow>, Box<dyn std::error::Error>> {
        let conn = self.connect()?;
        Ok(conn.query_row("SELECT queue_job_id, queue_identity, disposition, started_at, completed_at, total_ms FROM queue_timing WHERE queue_job_id=?1", params![queue_job_id], |r| Ok(QueueTimingRow { queue_job_id: r.get(0)?, queue_identity: r.get(1)?, queue_disposition: r.get(2)?, started_at: r.get(3)?, completed_at: r.get(4)?, total_ms: r.get(5)? })).optional()?)
    }

    pub fn repeated_work_superseded_timing(
        &self,
        limit: usize,
        since_days: i64,
    ) -> Result<RepeatedWorkSupersededTiming, Box<dyn std::error::Error>> {
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        let cutoff = repeated_work_cutoff(since_days)?;
        let timing = Self::repeated_work_superseded_timing_with_conn(&tx, limit, &cutoff)?;
        tx.commit()?;
        Ok(timing)
    }

    fn repeated_work_superseded_timing_with_conn(
        conn: &Connection,
        limit: usize,
        cutoff: &str,
    ) -> Result<RepeatedWorkSupersededTiming, Box<dyn std::error::Error>> {
        // GLOB preserves the canonical prefix's case; SQLite LIKE folds ASCII.
        let mut stmt = conn.prepare("WITH recent AS (SELECT superseded_job_id FROM repeated_work_shadow WHERE observed_at >= ?2 ORDER BY observed_at DESC, id DESC LIMIT ?1), superseded AS (SELECT DISTINCT superseded_job_id FROM recent) SELECT (SELECT COUNT(*) FROM recent), s.superseded_job_id, t.disposition, t.total_ms FROM superseded s LEFT JOIN queue_timing t ON t.queue_job_id=s.superseded_job_id AND s.superseded_job_id GLOB 'sy-*' AND instr(s.superseded_job_id, '/') = 0 AND instr(s.superseded_job_id, char(92)) = 0")?;
        let mut out = RepeatedWorkSupersededTiming {
            shadow_rows: 0,
            distinct_superseded_jobs: 0,
            matched_clean: 0,
            excluded_uncertain: 0,
            excluded_cancelled: 0,
            unmatched: 0,
            superseded_runtime_ms: None,
            final_attempt_only: true,
        };
        let rows = stmt.query_map(
            params![i64::try_from(limit).unwrap_or(i64::MAX), cutoff],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            },
        )?;
        for row in rows {
            let (count, _, disposition, total) = row?;
            out.shadow_rows = usize::try_from(count).unwrap_or(usize::MAX);
            out.distinct_superseded_jobs += 1;
            match disposition.as_deref() {
                Some("clean") if total.is_some_and(|v| v >= 0) => {
                    out.matched_clean += 1;
                    out.superseded_runtime_ms = Some(
                        out.superseded_runtime_ms
                            .unwrap_or(0)
                            .saturating_add(total.unwrap()),
                    );
                }
                Some("uncertain") => out.excluded_uncertain += 1,
                Some("cancelled_mid_run") => out.excluded_cancelled += 1,
                _ => out.unmatched += 1,
            }
        }
        Ok(out)
    }

    /// Return repeated-work accounting for a positive baseline window.
    pub fn repeated_work_cost(
        &self,
        limit: usize,
        since_days: i64,
    ) -> Result<RepeatedWorkCostSummary, Box<dyn std::error::Error>> {
        let cutoff = repeated_work_cutoff(since_days)?;
        let conn = self.connect()?;
        let tx = conn.unchecked_transaction()?;
        let mut stmt = tx.prepare("SELECT kind, job_id FROM repeated_work_shadow WHERE observed_at >= ?2 ORDER BY observed_at DESC, id DESC LIMIT ?1")?;
        let ids = stmt.query_map(
            params![i64::try_from(limit).unwrap_or(i64::MAX), &cutoff],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;
        let mut out = RepeatedWorkCostSummary {
            cost_basis: "superseded_repeated_work",
            observations: 0,
            superseded_exact_head: 0,
            duplicate_exact_head_config: 0,
            joined_durations: 0,
            unknown_durations: 0,
            duration_ms: None,
            shadow_rows: 0,
            distinct_superseded_jobs: 0,
            matched_clean: 0,
            excluded_uncertain: 0,
            excluded_cancelled: 0,
            unmatched: 0,
            timing_basis: "superseded_queue_job_runtime",
            since_days,
            final_attempt_only: true,
        };
        for item in ids {
            let (kind, _job_id) = item?;
            out.observations += 1;
            match kind.as_str() {
                "superseded_exact_head" => out.superseded_exact_head += 1,
                "duplicate_exact_head_config" => out.duplicate_exact_head_config += 1,
                _ => {}
            }
        }
        let timing = Self::repeated_work_superseded_timing_with_conn(&tx, limit, &cutoff)?;
        out.shadow_rows = timing.shadow_rows;
        out.distinct_superseded_jobs = timing.distinct_superseded_jobs;
        out.matched_clean = timing.matched_clean;
        out.excluded_uncertain = timing.excluded_uncertain;
        out.excluded_cancelled = timing.excluded_cancelled;
        out.unmatched = timing.unmatched;
        out.joined_durations = timing.matched_clean;
        out.unknown_durations = timing
            .distinct_superseded_jobs
            .saturating_sub(timing.matched_clean);
        out.duration_ms = timing.superseded_runtime_ms;
        out.final_attempt_only = timing.final_attempt_only;
        drop(stmt);
        tx.commit()?;
        Ok(out)
    }

    /// Open a metrics store under the selected Shipyard state directory.
    pub fn open(state_dir: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let dir = state_dir.join("metrics");
        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&dir)?;
        fs::create_dir_all(&dir)?;
        let store = Self {
            path: dir.join("metrics.db"),
        };
        store.migrate()?;
        Ok(store)
    }

    /// Return the `SQLite` database path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Validate an existing metrics database without migrating or writing it.
    /// Cleanup uses this for dry-run validation so an unreadable store cannot
    /// be reported as a successful rotation plan.
    pub fn validate_existing(state_dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
        let path = state_dir.join("metrics").join("metrics.db");
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let result: String = conn.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        if result != "ok" {
            return Err(format!("metrics database integrity check failed: {result}").into());
        }
        for (table, columns) in [
            ("runs", &["id", "ts"][..]),
            ("jobs", &["id", "run_id"][..]),
            ("steps", &["job_id"][..]),
            (
                "fleet_capacity_samples",
                &["sample_id", "valid_until", "repo", "observed_at"][..],
            ),
        ] {
            let present: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [table],
                |row| row.get(0),
            )?;
            if !present {
                return Err(format!("metrics database missing required table: {table}").into());
            }
            for column in columns {
                let present: bool = conn.query_row(
                    &format!(
                        "SELECT COUNT(*) > 0 FROM pragma_table_info('{table}') WHERE name = ?1"
                    ),
                    [column],
                    |row| row.get(0),
                )?;
                if !present {
                    return Err(format!(
                        "metrics database table {table} missing required column: {column}"
                    )
                    .into());
                }
            }
        }
        Ok(())
    }

    /// Delete expired raw runs (including jobs/steps), fleet-capacity samples,
    /// and queue observations. Return the number of runs, capacity samples,
    /// shadow observations, and timing rows removed, excluding child jobs/steps.
    /// Retained shadow observations keep their timing joins; merge receipts and
    /// operational queue/recovery state are not pruned.
    pub fn prune_older_than(
        &self,
        retention_days: i64,
    ) -> Result<usize, Box<dyn std::error::Error>> {
        if retention_days <= 0 {
            return Ok(0);
        }
        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&self.path)?;
        let window = Duration::try_days(retention_days)
            .ok_or("metrics retention is outside the timestamp range")?;
        let cutoff_time = Utc::now()
            .checked_sub_signed(window)
            .ok_or("metrics retention cutoff is outside the timestamp range")?;
        let cutoff = cutoff_time.to_rfc3339();
        let mut deleted = 0;
        loop {
            let mut conn = self.connect()?;
            conn.busy_timeout(std::time::Duration::from_millis(250))?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let ids = {
                let mut statement =
                    tx.prepare("SELECT id FROM runs WHERE ts < ?1 ORDER BY ts, id LIMIT 250")?;
                statement
                    .query_map([&cutoff], |row| row.get::<_, i64>(0))?
                    .collect::<Result<Vec<_>, _>>()?
            };
            if ids.is_empty() {
                tx.commit()?;
                break;
            }
            for run_id in &ids {
                tx.execute(
                    "DELETE FROM steps WHERE job_id IN (SELECT id FROM jobs WHERE run_id = ?1)",
                    [run_id],
                )?;
                tx.execute("DELETE FROM jobs WHERE run_id = ?1", [run_id])?;
                tx.execute("DELETE FROM runs WHERE id = ?1", [run_id])?;
            }
            tx.commit()?;
            deleted += ids.len();
        }
        loop {
            let mut conn = self.connect()?;
            conn.busy_timeout(std::time::Duration::from_millis(250))?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let removed = tx.execute(
                "DELETE FROM fleet_capacity_samples
                 WHERE sample_id IN (
                   SELECT sample_id FROM fleet_capacity_samples
                   WHERE valid_until < ?1
                   ORDER BY valid_until, sample_id
                   LIMIT 250
                 )",
                [&cutoff],
            )?;
            tx.commit()?;
            deleted += removed;
            if removed == 0 {
                break;
            }
        }
        deleted += self.prune_queue_observations(cutoff_time)?;
        Ok(deleted)
    }

    fn prune_queue_observations(
        &self,
        cutoff: DateTime<Utc>,
    ) -> Result<usize, Box<dyn std::error::Error>> {
        let mut conn = self.connect()?;
        conn.busy_timeout(StdDuration::from_millis(250))?;
        let mut deleted = 0;
        // These are observation tables, never the queue/recovery authority.
        // Expire shadow rows first so all remaining references protect timing.
        for (table, timestamp, guard) in [
            ("repeated_work_shadow", "observed_at", ""),
            (
                "queue_timing",
                "recorded_at",
                " AND NOT EXISTS (SELECT 1 FROM repeated_work_shadow s
                    WHERE s.superseded_job_id = queue_timing.queue_job_id)",
            ),
        ] {
            let last: i64 = conn.query_row(
                &format!("SELECT COALESCE(MAX(rowid), 0) FROM {table}"),
                [],
                |row| row.get(0),
            )?;
            let mut cursor = 0_i64;
            while cursor < last {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let rows = {
                    let mut statement = tx.prepare(&format!(
                        "SELECT rowid, {timestamp} FROM {table}
                         WHERE rowid > ?1 AND rowid <= ?2 ORDER BY rowid LIMIT 250"
                    ))?;
                    statement
                        .query_map(params![cursor, last], |row| {
                            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                        })?
                        .collect::<Result<Vec<_>, _>>()?
                };
                if rows.is_empty() {
                    break;
                }
                for (id, timestamp) in rows {
                    cursor = id;
                    // Strict parsing preserves malformed values and compares
                    // RFC3339 offsets correctly. Rowid paging bounds each lock
                    // and the initial high-water mark bounds concurrent growth.
                    if DateTime::parse_from_rfc3339(&timestamp)
                        .is_ok_and(|observed| observed < cutoff)
                    {
                        deleted += tx.execute(
                            &format!("DELETE FROM {table} WHERE rowid = ?1{guard}"),
                            [id],
                        )?;
                    }
                }
                tx.commit()?;
            }
        }
        Ok(deleted)
    }

    fn connect(&self) -> Result<Connection, rusqlite::Error> {
        Connection::open(&self.path)
    }

    #[allow(clippy::too_many_lines)]
    fn migrate(&self) -> Result<(), Box<dyn std::error::Error>> {
        let conn = self.connect()?;
        conn.execute_batch(
            "
            PRAGMA foreign_keys = ON;
            CREATE TABLE IF NOT EXISTS machines (
              id INTEGER PRIMARY KEY,
              name TEXT NOT NULL,
              kind TEXT NOT NULL,
              os TEXT,
              arch TEXT,
              cpu_count INTEGER,
              ram_mb INTEGER,
              labels_json TEXT,
              UNIQUE(name, kind, os, arch)
            );
            CREATE TABLE IF NOT EXISTS runs (
              id INTEGER PRIMARY KEY,
              ts TEXT NOT NULL,
              project TEXT NOT NULL,
              repo TEXT,
              branch TEXT,
              sha TEXT,
              pr INTEGER,
              workflow TEXT,
              profile TEXT,
              routing_decision TEXT,
              status TEXT NOT NULL,
              event TEXT,
              provider_run_id INTEGER,
              run_attempt INTEGER,
              head_sha TEXT,
              provenance TEXT,
              provenance_verified INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS jobs (
              id INTEGER PRIMARY KEY,
              run_id INTEGER NOT NULL REFERENCES runs(id),
              machine_id INTEGER REFERENCES machines(id),
              job TEXT NOT NULL,
              target TEXT,
              platform TEXT,
              backend TEXT,
              provider TEXT,
              queued_at TEXT,
              started_at TEXT,
              completed_at TEXT,
              queue_ms INTEGER,
              boot_ms INTEGER,
              setup_ms INTEGER,
              run_ms INTEGER,
              total_ms INTEGER,
              status TEXT NOT NULL,
              exit_code INTEGER,
              failure_class TEXT,
              external_id TEXT,
              correlation_id TEXT,
              UNIQUE(provider, external_id)
            );
            CREATE TABLE IF NOT EXISTS queue_timing (
              queue_job_id TEXT PRIMARY KEY,
              queue_identity TEXT NOT NULL,
              disposition TEXT NOT NULL CHECK(disposition IN ('clean','cancelled_mid_run','uncertain')),
              started_at TEXT,
              completed_at TEXT,
              total_ms INTEGER,
              recorded_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS steps (
              id INTEGER PRIMARY KEY,
              job_id INTEGER NOT NULL REFERENCES jobs(id),
              step TEXT NOT NULL,
              started_at TEXT,
              completed_at TEXT,
              duration_ms INTEGER NOT NULL,
              status TEXT NOT NULL,
              cache_key TEXT,
              cache_hit INTEGER,
              artifact_path TEXT
            );
            CREATE INDEX IF NOT EXISTS metrics_runs_retention
              ON runs(ts, id);
            CREATE INDEX IF NOT EXISTS metrics_jobs_run_id
              ON jobs(run_id);
            CREATE INDEX IF NOT EXISTS metrics_steps_job_id
              ON steps(job_id);
            -- Freshness classifies each job by whether it has a github_job
            -- step. Keep that existence probe bounded as the metrics store
            -- grows; without this index a scorecard scans steps once per job.
            CREATE INDEX IF NOT EXISTS steps_job_step
              ON steps(job_id, step);
            CREATE TABLE IF NOT EXISTS merge_receipts (
              receipt_id TEXT PRIMARY KEY,
              schema TEXT NOT NULL,
              repo TEXT NOT NULL,
              project TEXT NOT NULL,
              base_branch TEXT NOT NULL,
              pr INTEGER NOT NULL,
              head_sha TEXT NOT NULL,
              validated_head_sha TEXT NOT NULL,
              merge_commit_sha TEXT NOT NULL,
              merged_at TEXT NOT NULL,
              safe_merge INTEGER NOT NULL,
              source TEXT NOT NULL,
              required_checks_json TEXT NOT NULL,
              gate_receipt_sha256 TEXT NOT NULL,
              evidence TEXT NOT NULL,
              imported_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS merge_receipts_project_merged
              ON merge_receipts(project, merged_at);
            CREATE TABLE IF NOT EXISTS merge_receipt_handoffs (
              envelope_id TEXT PRIMARY KEY,
              schema TEXT NOT NULL,
              repo TEXT NOT NULL,
              project TEXT NOT NULL,
              base_branch TEXT NOT NULL,
              payload_sha256 TEXT NOT NULL,
              producer_host_id TEXT NOT NULL,
              producer_session_generation INTEGER NOT NULL,
              route TEXT NOT NULL,
              destination TEXT NOT NULL,
              known_hosts_sha256 TEXT NOT NULL,
              executable_sha256 TEXT NOT NULL,
              issued_at TEXT NOT NULL,
              expires_at TEXT NOT NULL,
              imported_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS merge_receipt_handoff_receipts (
              envelope_id TEXT NOT NULL REFERENCES merge_receipt_handoffs(envelope_id),
              receipt_id TEXT NOT NULL,
              receipt_sha256 TEXT NOT NULL,
              PRIMARY KEY(envelope_id, receipt_id)
            );
            CREATE INDEX IF NOT EXISTS merge_receipt_handoff_receipts_receipt
              ON merge_receipt_handoff_receipts(receipt_id);
            CREATE TRIGGER IF NOT EXISTS merge_receipt_authenticated_immutable
              BEFORE UPDATE ON merge_receipts
              WHEN EXISTS (
                SELECT 1 FROM merge_receipt_handoff_receipts
                WHERE receipt_id = OLD.receipt_id
              )
            BEGIN
              SELECT RAISE(ABORT, 'authenticated merge receipt is immutable');
            END;
            CREATE TABLE IF NOT EXISTS fleet_capacity_samples (
              sample_id TEXT PRIMARY KEY,
              schema TEXT NOT NULL,
              observed_at TEXT NOT NULL,
              valid_until TEXT NOT NULL,
              host_id TEXT NOT NULL,
              host_boot_id TEXT NOT NULL,
              generation TEXT NOT NULL,
              repo TEXT NOT NULL,
              target TEXT NOT NULL,
              profile_sha256 TEXT NOT NULL,
              configured_slots INTEGER NOT NULL,
              eligible_slots INTEGER,
              free_slots INTEGER,
              occupied_slots INTEGER,
              in_flight_slots INTEGER,
              unknown_slots INTEGER NOT NULL,
              pool_state TEXT NOT NULL,
              source TEXT NOT NULL,
              auth_method TEXT NOT NULL,
              verification TEXT NOT NULL,
              evidence_json TEXT NOT NULL,
              evidence_sha256 TEXT NOT NULL,
              census_sha256 TEXT NOT NULL,
              reason TEXT,
              imported_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS fleet_capacity_repo_observed
              ON fleet_capacity_samples(repo, observed_at);
            CREATE INDEX IF NOT EXISTS fleet_capacity_valid_until
              ON fleet_capacity_samples(valid_until);
            CREATE TABLE IF NOT EXISTS repeated_work_shadow (
              id INTEGER PRIMARY KEY,
              observed_at TEXT NOT NULL,
              kind TEXT NOT NULL,
              branch TEXT NOT NULL,
              sha TEXT NOT NULL,
              target_config TEXT NOT NULL,
              mode TEXT NOT NULL,
              job_id TEXT NOT NULL,
              superseded_job_id TEXT NOT NULL,
              superseded_sha TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS repeated_work_shadow_observed_at
              ON repeated_work_shadow(observed_at DESC);
            CREATE INDEX IF NOT EXISTS repeated_work_shadow_superseded_job
              ON repeated_work_shadow(superseded_job_id);
            ",
        )?;
        add_column_if_missing(&conn, "jobs", "runner_assigned", "INTEGER")?;
        add_column_if_missing(&conn, "jobs", "labels_json", "TEXT")?;
        add_column_if_missing(&conn, "jobs", "correlation_id", "TEXT")?;
        add_column_if_missing(&conn, "runs", "event", "TEXT")?;
        add_column_if_missing(&conn, "fleet_capacity_samples", "evidence_json", "TEXT")?;
        add_column_if_missing(&conn, "runs", "provider_run_id", "INTEGER")?;
        add_column_if_missing(&conn, "runs", "run_attempt", "INTEGER")?;
        add_column_if_missing(&conn, "runs", "head_sha", "TEXT")?;
        add_column_if_missing(&conn, "runs", "provenance", "TEXT")?;
        add_column_if_missing(
            &conn,
            "runs",
            "provenance_verified",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        add_column_if_missing(
            &conn,
            "merge_receipts",
            "required_checks_json",
            "TEXT NOT NULL DEFAULT '[]'",
        )?;
        add_column_if_missing(
            &conn,
            "merge_receipts",
            "gate_receipt_sha256",
            "TEXT NOT NULL DEFAULT ''",
        )?;
        // Older stores only had the provider/external-id identity. Backfill
        // the new stable correlation key without changing any row identity.
        conn.execute(
            "UPDATE jobs
                SET correlation_id = provider || ':' || external_id
              WHERE correlation_id IS NULL
                AND provider IS NOT NULL AND external_id IS NOT NULL
                AND provider <> '' AND external_id <> ''",
            [],
        )?;
        Ok(())
    }

    /// Import validated merge receipts atomically. Duplicate receipt IDs are
    /// idempotent when the payload is equivalent after ownership-key
    /// canonicalization, preserving compatibility with legacy mixed-case rows.
    fn insert_merge_receipt_tx(
        tx: &rusqlite::Transaction<'_>,
        receipt: &crate::metrics::merge_receipt::MergeReceipt,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        receipt
            .validate()
            .map_err(|e| format!("invalid merge receipt: {e}"))?;
        // Repository and project are durable ownership keys. Normalize them
        // before both conflict checks and storage so case/outer whitespace
        // cannot create a second identity for one PR.
        let repo = crate::evidence::canonical_repository(&receipt.repo);
        let project_input = crate::evidence::canonical_repository(&receipt.project);
        let (project, _) =
            crate::metrics::project_key::normalize_for_write(&project_input, Some(&repo));
        let existing: Option<ExistingMergeReceipt> = tx.query_row(
            "SELECT schema,repo,project,base_branch,pr,head_sha,validated_head_sha,merge_commit_sha,merged_at,source,required_checks_json,gate_receipt_sha256,evidence FROM merge_receipts WHERE receipt_id = ?1",
            [&receipt.receipt_id],
            |row| {
                let existing_repo: String = row.get(1)?;
                let existing_repo = crate::evidence::canonical_repository(&existing_repo);
                let existing_project_raw: String = row.get(2)?;
                let (existing_project, _) = crate::metrics::project_key::normalize_for_write(
                    &existing_project_raw,
                    Some(&existing_repo),
                );
                Ok(ExistingMergeReceipt {
                    schema: row.get(0)?,
                    repo: existing_repo,
                    project: existing_project,
                    base_branch: row.get(3)?,
                    pr: row.get(4)?,
                    head_sha: row.get(5)?,
                    validated_head_sha: row.get(6)?,
                    merge_commit_sha: row.get(7)?,
                    merged_at: row.get(8)?,
                    source: row.get(9)?,
                    required_checks_json: row.get(10)?,
                    gate_receipt_sha256: row.get(11)?,
                    evidence: row.get(12)?,
                })
            },
        ).optional()?;
        if let Some(existing) = existing {
            let incoming = ExistingMergeReceipt {
                schema: receipt.schema.clone(),
                repo: repo.clone(),
                project: project.clone(),
                base_branch: receipt.base_branch.clone(),
                pr: receipt.pr,
                head_sha: receipt.head_sha.clone(),
                validated_head_sha: receipt.validated_head_sha.clone(),
                merge_commit_sha: receipt.merge_commit_sha.clone(),
                merged_at: receipt.merged_at.to_rfc3339(),
                source: receipt.source.clone(),
                required_checks_json: serde_json::to_string(&receipt.required_checks)?,
                gate_receipt_sha256: receipt.gate_receipt_sha256.clone(),
                evidence: receipt.evidence.clone(),
            };
            if existing != incoming {
                return Err(format!(
                    "merge receipt {} conflicts with existing payload",
                    receipt.receipt_id
                )
                .into());
            }
            return Ok(false);
        }
        let semantic_conflict: Option<String> = tx.query_row(
            "SELECT receipt_id FROM merge_receipts WHERE lower(trim(repo)) = ?1 AND pr = ?2 AND receipt_id <> ?3 AND (lower(trim(project)) <> ?4 OR base_branch <> ?5 OR head_sha <> ?6 OR merge_commit_sha <> ?7)",
            rusqlite::params![repo, receipt.pr, receipt.receipt_id, project, receipt.base_branch, receipt.head_sha, receipt.merge_commit_sha],
            |row| row.get(0),
        ).optional()?;
        if let Some(other) = semantic_conflict {
            return Err(format!(
                "merge receipt {} conflicts with semantic receipt {other}",
                receipt.receipt_id
            )
            .into());
        }
        tx.execute("INSERT INTO merge_receipts (receipt_id,schema,repo,project,base_branch,pr,head_sha,validated_head_sha,merge_commit_sha,merged_at,safe_merge,source,required_checks_json,gate_receipt_sha256,evidence,imported_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,1,?11,?12,?13,?14,?15)", rusqlite::params![receipt.receipt_id, receipt.schema, repo, project, receipt.base_branch, receipt.pr, receipt.head_sha, receipt.validated_head_sha, receipt.merge_commit_sha, receipt.merged_at.to_rfc3339(), receipt.source, serde_json::to_string(&receipt.required_checks)?, receipt.gate_receipt_sha256, receipt.evidence, Utc::now().to_rfc3339()])?;
        Ok(true)
    }

    pub fn import_merge_receipts(
        &self,
        receipts: &[crate::metrics::merge_receipt::MergeReceipt],
    ) -> Result<usize, Box<dyn std::error::Error>> {
        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&self.path)?;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut imported = 0;
        for receipt in receipts {
            imported += usize::from(Self::insert_merge_receipt_tx(&tx, receipt)?);
        }
        tx.commit()?;
        Ok(imported)
    }

    /// Import one authenticated handoff atomically with its provenance links.
    /// Legacy v1 imports remain valid but do not acquire provenance merely by
    /// being present in `merge_receipts`.
    #[allow(dead_code)] // Transport/CLI wiring lands separately; keep this atomic persistence API ready.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn import_authenticated_merge_receipt_handoff(
        &self,
        envelope: &crate::metrics::merge_receipt_handoff::AuthenticatedHandoffEnvelope,
        context: &crate::metrics::merge_receipt_handoff::AuthenticatedProducerContext,
    ) -> Result<usize, Box<dyn std::error::Error>> {
        use crate::metrics::merge_receipt_handoff::{HandoffError, digest_receipt};

        // Validate all envelope-level invariants and the trusted transport
        // fence before taking the writer lease or opening a write transaction.
        envelope
            .validate()
            .map_err(|error| format!("invalid authenticated handoff: {error}"))?;
        // A fresh envelope must pass the full trusted-fence check before any
        // write. An exact envelope already persisted may be replayed after its
        // expiry so periodic exports remain idempotent; the durable identity
        // comparison below is the only freshness exception.
        let verification_error = envelope.verify(context).err();
        let stale_replay = matches!(verification_error.as_ref(), Some(HandoffError::Stale));
        if let Some(error) = verification_error
            && !stale_replay
        {
            return Err(format!("authenticated handoff verification failed: {error}").into());
        }

        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&self.path)?;
        let mut conn = self.connect()?;
        let repository = crate::evidence::canonical_repository(&envelope.repository);
        let project_input = crate::evidence::canonical_repository(&envelope.project);
        if project_input.contains('/') && project_input != repository {
            return Err("authenticated handoff project is not bound to repository".into());
        }
        let (project, _) =
            crate::metrics::project_key::normalize_for_write(&project_input, Some(&repository));
        let route = serde_json::to_string(&envelope.route)?;
        let incoming = ExistingMergeReceiptHandoff {
            schema: envelope.schema.clone(),
            repo: repository.clone(),
            project: project.clone(),
            base_branch: envelope.base_branch.clone(),
            payload_sha256: envelope.payload_sha256.as_str().to_owned(),
            producer_host_id: envelope.producer_host_id.clone(),
            producer_session_generation: i64::try_from(envelope.producer_session_generation)
                .map_err(|_| HandoffError::Invalid("session generation"))?,
            route: route.clone(),
            destination: envelope.destination.clone(),
            known_hosts_sha256: envelope.known_hosts_sha256.as_str().to_owned(),
            executable_sha256: envelope.executable_sha256.as_str().to_owned(),
            issued_at: envelope.issued_at.to_rfc3339(),
            expires_at: envelope.expires_at.to_rfc3339(),
        };
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<ExistingMergeReceiptHandoff> = tx
            .query_row(
                "SELECT schema,repo,project,base_branch,payload_sha256,producer_host_id,producer_session_generation,route,destination,known_hosts_sha256,executable_sha256,issued_at,expires_at FROM merge_receipt_handoffs WHERE envelope_id=?1",
                [&envelope.envelope_id],
                |row| Ok(ExistingMergeReceiptHandoff {
                    schema: row.get(0)?, repo: row.get(1)?, project: row.get(2)?, base_branch: row.get(3)?,
                    payload_sha256: row.get(4)?, producer_host_id: row.get(5)?, producer_session_generation: row.get(6)?,
                    route: row.get(7)?, destination: row.get(8)?, known_hosts_sha256: row.get(9)?, executable_sha256: row.get(10)?,
                    issued_at: row.get(11)?, expires_at: row.get(12)?,
                }),
            )
            .optional()?;
        let had_existing = existing.is_some();
        if let Some(existing) = existing.as_ref()
            && existing != &incoming
        {
            return Err(format!(
                "authenticated handoff {} conflicts with existing envelope",
                envelope.envelope_id
            )
            .into());
        }
        if stale_replay && existing.as_ref() != Some(&incoming) {
            return Err(format!(
                "authenticated handoff verification failed: {}",
                HandoffError::Stale
            )
            .into());
        }

        if !had_existing {
            tx.execute(
                "INSERT INTO merge_receipt_handoffs (envelope_id,schema,repo,project,base_branch,payload_sha256,producer_host_id,producer_session_generation,route,destination,known_hosts_sha256,executable_sha256,issued_at,expires_at,imported_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
                params![
                    envelope.envelope_id,
                    envelope.schema,
                    repository,
                    project,
                    envelope.base_branch,
                    envelope.payload_sha256.as_str(),
                    envelope.producer_host_id,
                    incoming.producer_session_generation,
                    route,
                    envelope.destination,
                    envelope.known_hosts_sha256.as_str(),
                    envelope.executable_sha256.as_str(),
                    envelope.issued_at.to_rfc3339(),
                    envelope.expires_at.to_rfc3339(),
                    Utc::now().to_rfc3339(),
                ],
            )?;
        }
        let mut imported = 0;
        for receipt in &envelope.receipts {
            imported += usize::from(Self::insert_merge_receipt_tx(&tx, receipt)?);
            let receipt_sha256 = digest_receipt(receipt)
                .map_err(|error| format!("authenticated receipt digest failed: {error}"))?;
            tx.execute(
                "INSERT OR IGNORE INTO merge_receipt_handoff_receipts (envelope_id,receipt_id,receipt_sha256) VALUES (?1,?2,?3)",
                params![envelope.envelope_id, receipt.receipt_id, receipt_sha256.as_str()],
            )?;
            let stored: String = tx.query_row(
                "SELECT receipt_sha256 FROM merge_receipt_handoff_receipts WHERE envelope_id=?1 AND receipt_id=?2",
                params![envelope.envelope_id, receipt.receipt_id],
                |row| row.get(0),
            )?;
            if stored != receipt_sha256.as_str() {
                return Err(format!(
                    "authenticated handoff {} conflicts with receipt provenance",
                    envelope.envelope_id
                )
                .into());
            }
        }
        tx.commit()?;
        Ok(imported)
    }

    /// Export validated producer receipts for one exact repository. The
    /// caller owns the handoff destination; this method never infers receipts
    /// from GitHub or creates new records.
    pub fn export_merge_receipts(
        &self,
        repo: &str,
    ) -> Result<Vec<crate::metrics::merge_receipt::MergeReceipt>, Box<dyn std::error::Error>> {
        self.export_merge_receipts_for_branch(repo, SCORECARD_BASE_BRANCH)
    }

    /// Export validated producer receipts for one exact repository and base
    /// branch. The default export above is deliberately bound to the branch
    /// used by the scorecard and handoff contract.
    pub fn export_merge_receipts_for_branch(
        &self,
        repo: &str,
        base_branch: &str,
    ) -> Result<Vec<crate::metrics::merge_receipt::MergeReceipt>, Box<dyn std::error::Error>> {
        if base_branch.trim().is_empty() {
            return Err("merge receipt export base branch must not be empty".into());
        }
        let repo = crate::evidence::canonical_repository(repo);
        let conn = self.connect()?;
        let mut statement = conn.prepare(
            "SELECT schema,receipt_id,repo,project,base_branch,pr,head_sha,validated_head_sha,merge_commit_sha,merged_at,safe_merge,source,required_checks_json,gate_receipt_sha256,evidence
             FROM merge_receipts WHERE lower(trim(repo)) = lower(trim(?1)) AND base_branch = ?2 ORDER BY merged_at, receipt_id",
        )?;
        let rows = statement.query_map(rusqlite::params![repo, base_branch], |row| {
            let required_checks_json: String = row.get(12)?;
            let required_checks = serde_json::from_str(&required_checks_json).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    12,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
            let merged_at_text: String = row.get(9)?;
            let merged_at = DateTime::parse_from_rfc3339(&merged_at_text)
                .map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        9,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?
                .with_timezone(&Utc);
            Ok(crate::metrics::merge_receipt::MergeReceipt {
                schema: row.get(0)?,
                receipt_id: row.get(1)?,
                repo: row.get(2)?,
                project: row.get(3)?,
                base_branch: row.get(4)?,
                pr: row.get(5)?,
                head_sha: row.get(6)?,
                validated_head_sha: row.get(7)?,
                merge_commit_sha: row.get(8)?,
                merged_at,
                safe_merge: row.get::<_, i64>(10)? == 1,
                source: row.get(11)?,
                required_checks,
                gate_receipt_sha256: row.get(13)?,
                evidence: row.get(14)?,
            })
        })?;
        let mut receipts = Vec::new();
        for row in rows {
            let receipt = row?;
            receipt
                .validate()
                .map_err(|error| format!("stored merge receipt is invalid: {error}"))?;
            receipts.push(receipt);
        }
        Ok(receipts)
    }

    /// Count safe merged heads on the measured protected branch and the
    /// failed/cancelled compute attached to those exact PR identities in the
    /// scorecard window.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn safe_merge_summary(
        &self,
        project: &str,
        cutoff: &str,
    ) -> Result<SafeMergeSummary, Box<dyn std::error::Error>> {
        self.safe_merge_summary_filtered(project, cutoff, false)
    }

    /// Count only safe merges joined to an authenticated handoff envelope.
    /// Legacy v1 rows remain queryable through `safe_merge_summary` but are
    /// excluded from this opt-in denominator until provenance is attached.
    #[allow(dead_code)] // Callers opt into authenticated denominators when transport wiring is enabled.
    pub(crate) fn authenticated_safe_merge_summary(
        &self,
        project: &str,
        cutoff: &str,
    ) -> Result<SafeMergeSummary, Box<dyn std::error::Error>> {
        self.safe_merge_summary_filtered(project, cutoff, true)
    }

    #[allow(clippy::too_many_lines)]
    fn safe_merge_summary_filtered(
        &self,
        project: &str,
        cutoff: &str,
        authenticated_only: bool,
    ) -> Result<SafeMergeSummary, Box<dyn std::error::Error>> {
        let conn = self.connect()?;
        let key = crate::metrics::project_key::ProjectKey::parse(project);
        let (any, short, full) = crate::metrics::project_key::sql_params(key.as_ref());
        let project_filter = crate::metrics::project_key::sql_filter("project", "repo");
        let cutoff = DateTime::parse_from_rfc3339(cutoff)?.with_timezone(&Utc);
        let now = Utc::now();
        let auth_filter = if authenticated_only {
            " AND EXISTS (
                SELECT 1
                FROM merge_receipt_handoff_receipts hhr
                JOIN merge_receipt_handoffs h ON h.envelope_id = hhr.envelope_id
                WHERE hhr.receipt_id = merge_receipts.receipt_id
                  AND h.repo = merge_receipts.repo
                  AND h.project = merge_receipts.project
                  AND h.base_branch = merge_receipts.base_branch
            )"
        } else {
            ""
        };
        let mut q = conn.prepare(&format!(
            "SELECT schema, receipt_id, repo, project, base_branch, pr, head_sha,
                    validated_head_sha, merge_commit_sha, merged_at, safe_merge,
                    source, required_checks_json, gate_receipt_sha256, evidence
               FROM merge_receipts
              WHERE {project_filter}{auth_filter}"
        ))?;
        let rows = q.query_map(rusqlite::params![any, short, full], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, i64>(10)? == 1,
                row.get::<_, String>(11)?,
                row.get::<_, String>(12)?,
                row.get::<_, String>(13)?,
                row.get::<_, String>(14)?,
            ))
        })?;
        let mut safe = Vec::new();
        for row in rows {
            let (
                schema,
                receipt_id,
                repo,
                project,
                base_branch,
                pr,
                head_sha,
                validated_head_sha,
                merge_commit_sha,
                merged_at,
                safe_merge,
                source,
                required_checks_json,
                gate_receipt_sha256,
                evidence,
            ) = row?;
            let required_checks = serde_json::from_str(&required_checks_json).map_err(|error| {
                format!("stored merge receipt {receipt_id} has invalid required checks: {error}")
            })?;
            let merged_at = DateTime::parse_from_rfc3339(&merged_at)?.with_timezone(&Utc);
            let receipt = crate::metrics::merge_receipt::MergeReceipt {
                schema,
                receipt_id: receipt_id.clone(),
                repo: repo.clone(),
                project,
                base_branch,
                pr,
                head_sha,
                validated_head_sha,
                merge_commit_sha,
                merged_at,
                safe_merge,
                source,
                required_checks,
                gate_receipt_sha256,
                evidence,
            };
            receipt.validate().map_err(|error| {
                format!("stored merge receipt {receipt_id} is invalid: {error}")
            })?;
            if receipt.base_branch == SCORECARD_BASE_BRANCH
                && receipt.merged_at >= cutoff
                && receipt.merged_at < now
            {
                safe.push((repo, receipt.head_sha, pr));
            }
        }
        let mut unique =
            std::collections::BTreeMap::<(String, String), std::collections::BTreeSet<i64>>::new();
        for (repo, head, pr) in safe {
            unique.entry((repo, head)).or_default().insert(pr);
        }
        let total = unique.len();
        let mut joined = 0_usize;
        let mut wasted = 0_i64;
        let mut samples = 0_usize;
        let mut duration_gaps = 0_usize;
        for ((repo, head), prs) in unique {
            let mut q = conn.prepare("SELECT job.status, job.total_ms FROM jobs job JOIN runs run ON run.id = job.run_id WHERE lower(trim(run.repo)) = ?1 AND (run.head_sha = ?2 OR run.sha = ?2) AND run.pr = ?3 AND run.provenance = 'production' AND run.provenance_verified = 1 AND job.completed_at IS NOT NULL")?;
            let mut matched_pr = None;
            for pr in prs {
                let mut pr_matched = false;
                let mut pr_invalid_duration = false;
                for row in q.query_map(rusqlite::params![repo, head, pr], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
                })? {
                    let (status, ms) = row?;
                    if status == "skipped" {
                        continue;
                    }
                    if ms.is_none_or(|v| v < 0) {
                        // A completed row with NULL/negative duration cannot
                        // substantiate a cost join. Keep the merge unjoined so
                        // the scorecard cannot report a zero-cost claim.
                        pr_invalid_duration = true;
                        continue;
                    }
                    pr_matched = true;
                }
                if pr_matched && !pr_invalid_duration {
                    matched_pr = Some(pr);
                    break;
                }
            }
            if let Some(pr) = matched_pr {
                // The merged head proved the join; the change's waste is every
                // failed or cancelled job of its pull request, earlier pushes
                // included, not only the jobs on the head that merged.
                let (pr_wasted, pr_samples, pr_duration_gaps) =
                    pull_request_waste(&conn, &repo, pr)?;
                joined += 1;
                wasted = wasted.saturating_add(pr_wasted);
                samples += pr_samples;
                duration_gaps = duration_gaps.saturating_add(pr_duration_gaps);
            }
        }
        Ok((total, joined, wasted, samples, duration_gaps))
    }

    #[allow(clippy::too_many_lines, clippy::type_complexity)]
    fn fleet_capacity_denominator(
        &self,
        project: &str,
        cutoff: &str,
        check_time: &str,
    ) -> Result<FleetCapacityDenominator, Box<dyn std::error::Error>> {
        let conn = self.connect()?;
        let key = crate::metrics::project_key::ProjectKey::parse(project);
        let (any, short, full) = crate::metrics::project_key::sql_params(key.as_ref());
        let project_filter = crate::metrics::project_key::sql_filter("repo", "repo");
        let mut statement = conn.prepare(&format!(
            "SELECT repo, observed_at, valid_until, sample_id, host_id, target, verification, eligible_slots
               FROM fleet_capacity_samples
              WHERE {project_filter} AND valid_until > ?4 AND observed_at < ?5
              ORDER BY repo, host_id, target, observed_at"
        ))?;
        let rows = statement.query_map(params![any, short, full, cutoff, check_time], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<i64>>(7)?,
            ))
        })?;
        let mut samples = Vec::new();
        for row in rows {
            let (repo, observed, valid_until, sample_id, host, target, verification, eligible) =
                row?;
            let observed = DateTime::parse_from_rfc3339(&observed)?.with_timezone(&Utc);
            let valid_until = DateTime::parse_from_rfc3339(&valid_until)?.with_timezone(&Utc);
            samples.push((
                repo,
                observed,
                valid_until,
                sample_id,
                host,
                target,
                verification,
                eligible,
            ));
        }
        let sample_count = samples.len();
        let check_time = DateTime::parse_from_rfc3339(check_time)?.with_timezone(&Utc);
        // Freshness is about the evidence that is current at the scorecard
        // boundary, not the longest validity interval anywhere in the
        // historical window.  Keep a per host/target latest observation so a
        // current unknown result cannot inherit an older verified interval.
        let mut current_observations: BTreeMap<
            (String, String, String),
            (DateTime<Utc>, DateTime<Utc>, String, Option<i64>),
        > = BTreeMap::new();
        for (repo, observed, valid_until, _, host, target, verification, eligible) in &samples {
            if *observed > check_time || *valid_until <= check_time {
                continue;
            }
            let key = (repo.clone(), host.clone(), target.clone());
            let candidate = (*observed, *valid_until, verification.clone(), *eligible);
            let replace = current_observations.get(&key).is_none_or(|existing| {
                candidate.0 > existing.0
                    || (candidate.0 == existing.0
                        && (candidate.2 == "unknown")
                        && (existing.2 != "unknown"))
            });
            if replace {
                current_observations.insert(key, candidate);
            }
        }
        let current_verified_positive =
            current_observations
                .values()
                .any(|(_, _, verification, eligible)| {
                    verification == "verified" && eligible.is_some_and(|slots| slots > 0)
                });
        let current_latest_valid_until = current_observations
            .values()
            .filter(|(_, _, verification, eligible)| {
                verification == "verified" && eligible.is_some_and(|slots| slots > 0)
            })
            .map(|(_, valid_until, _, _)| *valid_until)
            .max();
        let latest_verified_valid_until = samples
            .iter()
            .filter(|(_, _, _, _, _, _, verification, eligible)| {
                verification == "verified" && eligible.is_some_and(|slots| slots > 0)
            })
            .map(|(_, _, valid_until, _, _, _, _, _)| *valid_until)
            .max();
        let verified_samples = samples
            .iter()
            .filter(|(_, _, _, _, _, _, verification, _)| verification == "verified")
            .count();
        let unknown_samples = sample_count.saturating_sub(verified_samples);
        let mut groups: BTreeMap<
            (String, String, String),
            Vec<(
                DateTime<Utc>,
                DateTime<Utc>,
                DateTime<Utc>,
                String,
                String,
                Option<i64>,
            )>,
        > = BTreeMap::new();
        let window_start = DateTime::parse_from_rfc3339(cutoff)?.with_timezone(&Utc);
        let mut hosts = BTreeSet::new();
        for (repo, observed, valid_until, sample_id, host, target, verification, eligible) in
            samples
        {
            hosts.insert((repo.clone(), host.clone(), target.clone()));
            let start = observed.max(window_start);
            let end = valid_until.min(check_time);
            if end > start {
                groups.entry((repo, host, target)).or_default().push((
                    start,
                    end,
                    observed,
                    sample_id,
                    verification,
                    eligible,
                ));
            }
        }
        let mut eligible_slot_seconds = 0_i64;
        let mut coverage_gap = false;
        for intervals in groups.values() {
            // Sweep interval boundaries once instead of scanning every interval
            // for every segment. Unknown observations win equal-timestamp ties.
            let mut events: BTreeMap<DateTime<Utc>, Vec<(bool, usize)>> = BTreeMap::new();
            let mut keys = Vec::with_capacity(intervals.len());
            for (index, (start, end, observed, sample_id, verification, _)) in
                intervals.iter().enumerate()
            {
                events.entry(*start).or_default().push((true, index));
                events.entry(*end).or_default().push((false, index));
                keys.push((
                    *observed,
                    *verification == "unknown",
                    sample_id.clone(),
                    index,
                ));
            }
            let mut active = std::collections::BTreeSet::new();
            let mut previous = None;
            let mut covered_until = window_start;
            for (time, changes) in events {
                if let Some(start) = previous
                    && time > start
                    && let Some((_, _, _, index)) = active.iter().next_back()
                {
                    let (_, _, _, _, verification, slots) = &intervals[*index];
                    let slots: i64 = (verification == "verified")
                        .then_some(*slots)
                        .flatten()
                        .filter(|slots| *slots >= 0)
                        .unwrap_or(0);
                    eligible_slot_seconds = eligible_slot_seconds
                        .saturating_add(slots.saturating_mul((time - start).num_seconds().max(0)));
                    if start > covered_until {
                        coverage_gap = true;
                    }
                    covered_until = time;
                }
                for (is_start, index) in changes {
                    if is_start {
                        active.insert(keys[index].clone());
                    } else {
                        active.remove(&keys[index]);
                    }
                }
                previous = Some(time);
            }
            if covered_until < check_time {
                coverage_gap = true;
            }
        }
        let status = if sample_count == 0 {
            "unavailable"
        } else if unknown_samples > 0 || coverage_gap {
            "partial"
        } else {
            "available"
        };
        let reason = if sample_count == 0 {
            "no fleet-capacity samples overlap the scorecard window".to_owned()
        } else if unknown_samples > 0 || coverage_gap {
            let mut reasons = Vec::new();
            if unknown_samples > 0 {
                reasons.push(format!(
                    "{verified_samples} verified and {unknown_samples} unknown fleet-capacity samples; denominator is a lower bound"
                ));
            }
            if coverage_gap {
                reasons.push("capacity coverage has gaps in the scorecard window".to_owned());
            }
            reasons.join("; ")
        } else {
            format!("{verified_samples} verified fleet-capacity samples")
        };
        let usable_verified_capacity = verified_samples > 0 && eligible_slot_seconds > 0;
        let (freshness_status, freshness_reason, latest_valid_until) = if current_observations
            .is_empty()
        {
            // No current observation means historical coverage may still
            // be measurable, but it cannot be fresh.  Preserve the
            // verified interval for an honest stale explanation.
            let (status, reason) = fleet_capacity_freshness(
                latest_verified_valid_until,
                check_time,
                usable_verified_capacity,
            );
            (status, reason, latest_verified_valid_until)
        } else {
            let freshness_valid_until = current_latest_valid_until.or(latest_verified_valid_until);
            let (status, reason) = fleet_capacity_freshness(
                freshness_valid_until,
                check_time,
                current_verified_positive,
            );
            (status, reason, freshness_valid_until)
        };
        Ok(FleetCapacityDenominator {
            status: status.to_owned(),
            reason,
            freshness_status: freshness_status.to_owned(),
            latest_valid_until,
            freshness_reason,
            sample_count,
            verified_samples,
            unknown_samples,
            host_target_count: hosts.len(),
            #[allow(clippy::cast_precision_loss)]
            eligible_slot_hours: (verified_samples > 0)
                .then_some(eligible_slot_seconds as f64 / 3600.0),
        })
    }

    /// Record a queue repeated-work observation without affecting queue
    /// admission, dispatch, or required-check authority.
    pub fn record_repeated_work_shadow(
        &self,
        input: &RepeatedWorkShadowInput,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&self.path)?;
        let conn = self.connect()?;
        Ok(Self::insert_repeated_work_shadow(&conn, input)?)
    }

    /// Record one shadow observation without waiting for a sandbox writer
    /// lease. Returns `false` when `SQLite` reports a busy/locked database;
    /// writer-domain lease contention is returned as an error, which callers
    /// may also safely drop for this advisory observation.
    pub(crate) fn record_repeated_work_shadow_best_effort(
        state_dir: &Path,
        input: &RepeatedWorkShadowInput,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let dir = state_dir.join("metrics");
        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path_with_timeout(
            &dir,
            StdDuration::ZERO,
        )?;
        fs::create_dir_all(&dir)?;
        let conn = Connection::open(dir.join("metrics.db"))?;
        conn.busy_timeout(StdDuration::ZERO)?;
        if let Err(error) = migrate_repeated_work_shadow(&conn) {
            if sqlite_is_busy(&error) {
                return Ok(false);
            }
            return Err(error.into());
        }
        if let Err(error) = Self::insert_repeated_work_shadow(&conn, input) {
            if sqlite_is_busy(&error) {
                return Ok(false);
            }
            return Err(error.into());
        }
        Ok(true)
    }

    /// Insert one observation on an already-fenced connection.
    fn insert_repeated_work_shadow(
        conn: &Connection,
        input: &RepeatedWorkShadowInput,
    ) -> Result<(), rusqlite::Error> {
        conn.execute(
            "INSERT INTO repeated_work_shadow
             (observed_at, kind, branch, sha, target_config, mode, job_id,
              superseded_job_id, superseded_sha)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                Utc::now().to_rfc3339(),
                input.kind.as_str(),
                input.branch,
                input.sha,
                input.target_config,
                input.mode,
                input.job_id,
                input.superseded_job_id,
                input.superseded_sha,
            ],
        )?;
        Ok(())
    }

    /// Return recent shadow repeated-work observations, newest first.
    pub fn repeated_work_shadow(
        &self,
        limit: usize,
    ) -> Result<Vec<RepeatedWorkShadowRow>, Box<dyn std::error::Error>> {
        let conn = self.connect()?;
        let mut statement = conn.prepare(
            "SELECT observed_at, kind, branch, sha, target_config, mode, job_id,
                    superseded_job_id, superseded_sha
             FROM repeated_work_shadow
             ORDER BY observed_at DESC, id DESC
             LIMIT ?1",
        )?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = statement.query_map(params![limit], |row| {
            Ok(RepeatedWorkShadowRow {
                observed_at: row.get(0)?,
                kind: row.get(1)?,
                branch: row.get(2)?,
                sha: row.get(3)?,
                target_config: row.get(4)?,
                mode: row.get(5)?,
                job_id: row.get(6)?,
                superseded_job_id: row.get(7)?,
                superseded_sha: row.get(8)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Record one low-friction timing row.
    pub fn record(&self, input: &MetricRecordInput) -> Result<i64, Box<dyn std::error::Error>> {
        self.record_with_refresh(input, false)
    }

    /// Record a terminal external observation, refreshing a prior partial row
    /// with the same provider identity when necessary.
    #[allow(dead_code)]
    pub(crate) fn record_terminal_observation(
        &self,
        input: &MetricRecordInput,
    ) -> Result<i64, Box<dyn std::error::Error>> {
        if input.completed_at.is_none() {
            return Err("terminal metrics observation requires completed_at".into());
        }
        self.record_with_refresh(input, true)
    }

    pub(crate) fn record_terminal_observations(
        &self,
        inputs: &[MetricRecordInput],
    ) -> Result<usize, Box<dyn std::error::Error>> {
        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&self.path)?;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for input in inputs {
            if input.completed_at.is_none() {
                return Err("terminal metrics observation requires completed_at".into());
            }
            Self::record_with_conn(&tx, input, true)?;
        }
        tx.commit()?;
        Ok(inputs.len())
    }

    #[allow(clippy::too_many_lines)]
    fn record_with_refresh(
        &self,
        input: &MetricRecordInput,
        refresh_existing: bool,
    ) -> Result<i64, Box<dyn std::error::Error>> {
        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&self.path)?;
        let conn = self.connect()?;
        Self::record_with_conn(&conn, input, refresh_existing)
    }

    #[allow(clippy::too_many_lines)]
    fn record_with_conn(
        conn: &Connection,
        input: &MetricRecordInput,
        refresh_existing: bool,
    ) -> Result<i64, Box<dyn std::error::Error>> {
        if input
            .provider
            .as_deref()
            .is_some_and(|p| p.trim().eq_ignore_ascii_case(QUEUE_PROVIDER))
        {
            return Err("reserved queue provider requires authenticated queue writer".into());
        }
        let (project, repo) =
            project_key::normalize_for_write(&input.project, input.repo.as_deref());
        let normalized = MetricRecordInput {
            project,
            repo,
            ..input.clone()
        };
        let input = &normalized;
        let correlation_id = correlation_id_for(input);
        let completed_at = input.completed_at.unwrap_or_else(Utc::now);
        let started_at = input
            .started_at
            .unwrap_or_else(|| completed_at - Duration::milliseconds(input.duration_ms.max(0)));
        let measured_total_ms = measured_total_ms(input);
        let queued_at = input.queued_at.map(|value| value.to_rfc3339());
        let queue_ms = input
            .queued_at
            .zip(input.started_at)
            .map(|(queued, started)| (started - queued).num_milliseconds())
            .filter(|value| *value >= 0);
        if input.provenance_verified && input.provenance.as_deref() == Some("production") {
            ensure_authenticated_identity_complete(input)?;
        }
        if let Some(provider) = input.provider.as_deref()
            && let Some(existing) =
                existing_job_id(conn, provider, input.external_id.as_deref())?.or(
                    existing_unknown_attempt_id(conn, provider, input.external_id.as_deref())?,
                )
        {
            if refresh_existing {
                ensure_refresh_identity_compatible(conn, existing, input)?;
                let machine_id = upsert_machine(
                    conn,
                    input
                        .host
                        .as_deref()
                        .or(input.runner.as_deref())
                        .unwrap_or("unknown"),
                    input.backend.as_deref().unwrap_or("unknown"),
                    input.platform.as_deref(),
                    None,
                    input.runner.as_deref(),
                )?;
                refresh_existing_job(
                    conn,
                    existing,
                    machine_id,
                    input,
                    started_at,
                    completed_at,
                    measured_total_ms,
                    queued_at.as_deref(),
                    queue_ms,
                    input.correlation_id.as_deref(),
                )?;
            }
            return Ok(existing);
        }
        let machine_id = upsert_machine(
            conn,
            input
                .host
                .as_deref()
                .or(input.runner.as_deref())
                .unwrap_or("unknown"),
            input.backend.as_deref().unwrap_or("unknown"),
            input.platform.as_deref(),
            None,
            input.runner.as_deref(),
        )?;
        let run_id = insert_run(
            conn,
            &RunInsert {
                ts: completed_at.to_rfc3339(),
                project: input.project.clone(),
                repo: input.repo.clone(),
                branch: input.branch.clone(),
                sha: input.sha.clone(),
                pr: input.pr,
                workflow: input.workflow.clone(),
                profile: input.profile.clone(),
                routing_decision: input.routing_decision.clone(),
                status: input.status.clone(),
                event: input.event.clone(),
                provider_run_id: input.provider_run_id,
                run_attempt: input.run_attempt,
                head_sha: input.head_sha.clone(),
                provenance: input.provenance.clone(),
                provenance_verified: input.provenance_verified,
            },
        )?;
        let job_id = insert_job(
            conn,
            &JobInsert {
                run_id,
                machine_id: Some(machine_id),
                job: input.job.clone(),
                target: input.target.clone(),
                platform: input.platform.clone(),
                backend: input.backend.clone(),
                provider: input.provider.clone(),
                queued_at,
                started_at: Some(started_at.to_rfc3339()),
                completed_at: Some(completed_at.to_rfc3339()),
                queue_ms,
                boot_ms: None,
                setup_ms: None,
                run_ms: measured_total_ms,
                total_ms: measured_total_ms,
                status: input.status.clone(),
                exit_code: input.exit_code,
                failure_class: input.failure_class.clone(),
                external_id: nonempty(input.external_id.clone()),
                correlation_id,
                runner_assigned: input.runner_assigned,
                labels_json: labels_json(input),
            },
        )?;
        let started_at_text = started_at.to_rfc3339();
        let completed_at_text = completed_at.to_rfc3339();
        insert_step(
            conn,
            job_id,
            input.step.as_deref().unwrap_or("total"),
            Some(&started_at_text),
            Some(&completed_at_text),
            input.duration_ms,
            &input.status,
            input.cache_hit,
        )?;
        Ok(job_id)
    }

    /// Import tartci runtime export records from JSONL or JSON array text.
    pub fn import_tartci(&self, text: &str) -> Result<usize, Box<dyn std::error::Error>> {
        let values = parse_json_records(text)?;
        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&self.path)?;
        let mut imported = 0;
        for value in values {
            if self.import_tartci_value(&value)? {
                imported += 1;
            }
        }
        Ok(imported)
    }

    /// Import validated `TartCI` fleet-capacity observations atomically.
    pub fn import_fleet_capacity(&self, text: &str) -> Result<usize, Box<dyn std::error::Error>> {
        let samples = crate::metrics::fleet_capacity::parse_reader(text.as_bytes())?;
        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&self.path)?;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut imported = 0;
        for sample in samples {
            let changed = tx.execute(
                "INSERT OR IGNORE INTO fleet_capacity_samples
                 (sample_id,schema,observed_at,valid_until,host_id,host_boot_id,generation,
                  repo,target,profile_sha256,configured_slots,eligible_slots,free_slots,
                  occupied_slots,in_flight_slots,unknown_slots,pool_state,source,auth_method,
                 verification,evidence_json,evidence_sha256,census_sha256,reason,imported_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25)",
                params![
                    sample.sample_id,
                    sample.schema,
                    sample.observed_at.to_rfc3339(),
                    sample.valid_until.to_rfc3339(),
                    sample.host_id,
                    sample.host_boot_id,
                    sample.generation,
                    sample.repo,
                    sample.target,
                    sample.profile_sha256,
                    sample.configured_slots,
                    sample.eligible_slots,
                    sample.free_slots,
                    sample.occupied_slots,
                    sample.in_flight_slots,
                    sample.unknown_slots,
                    sample.pool_state,
                    sample.source,
                    sample.auth_method,
                    sample.verification,
                    serde_json::to_string(&sample.evidence)?,
                    sample.evidence_sha256,
                    sample.census_sha256,
                    sample.reason,
                    Utc::now().to_rfc3339(),
                ],
            )?;
            imported += changed;
        }
        tx.commit()?;
        Ok(imported)
    }

    fn import_tartci_value(&self, value: &Value) -> Result<bool, Box<dyn std::error::Error>> {
        if value_str(value, "provider")
            .is_some_and(|p| p.trim().eq_ignore_ascii_case(QUEUE_PROVIDER))
        {
            return Err("reserved queue provider is not accepted from tartci import".into());
        }
        let conn = self.connect()?;
        let provider = value_str(value, "provider").unwrap_or("tartci").to_owned();
        let external_id = nonempty(value_str(value, "external_id").map(str::to_owned));
        if let Some(existing) = existing_job_id(&conn, &provider, external_id.as_deref())? {
            import_phases(&conn, existing, value)?;
            return Ok(false);
        }

        let host = value_str(value, "host")
            .or_else(|| value_str(value, "runner_name"))
            .unwrap_or("unknown");
        let machine_id = upsert_machine(
            &conn,
            host,
            value_str(value, "backend").unwrap_or("vm"),
            value_str(value, "platform"),
            value_str(value, "arch"),
            value.get("labels").map(Value::to_string).as_deref(),
        )?;
        let status = value_str(value, "status").unwrap_or("unknown").to_owned();
        let correlation_id = value_str(value, "correlation_id")
            .map(str::to_owned)
            .or_else(|| correlation_id_for_parts(Some(&provider), external_id.as_deref()));
        let ts = value_str(value, "completed_at")
            .or_else(|| value_str(value, "started_at"))
            .map_or_else(|| Utc::now().to_rfc3339(), str::to_owned);
        let (project, repo) = project_key::normalize_for_write(
            value_str(value, "project").unwrap_or("unknown"),
            value_str(value, "repo"),
        );
        let run_id = insert_run(
            &conn,
            &RunInsert {
                ts,
                project,
                repo,
                branch: value_str(value, "branch").map(str::to_owned),
                sha: value_str(value, "sha").map(str::to_owned),
                pr: value_i64(value, "pr"),
                workflow: value_str(value, "workflow").map(str::to_owned),
                profile: value_str(value, "profile").map(str::to_owned),
                routing_decision: value_str(value, "routing_decision").map(str::to_owned),
                status: status.clone(),
                event: value_str(value, "event").map(str::to_owned),
                provider_run_id: value_i64(value, "provider_run_id"),
                run_attempt: value_i64(value, "run_attempt"),
                head_sha: value_str(value, "head_sha").map(str::to_owned),
                provenance: value_str(value, "provenance").map(str::to_owned),
                provenance_verified: false,
            },
        )?;
        let job_id = insert_job(
            &conn,
            &JobInsert {
                run_id,
                machine_id: Some(machine_id),
                job: value_str(value, "job").unwrap_or("unknown").to_owned(),
                target: value_str(value, "target").map(str::to_owned),
                platform: value_str(value, "platform").map(str::to_owned),
                backend: value_str(value, "backend").map(str::to_owned),
                provider: Some(provider),
                queued_at: value_str(value, "queued_at").map(str::to_owned),
                started_at: value_str(value, "started_at").map(str::to_owned),
                completed_at: value_str(value, "completed_at").map(str::to_owned),
                queue_ms: value_i64(value, "queue_ms"),
                boot_ms: value_i64(value, "boot_ms"),
                setup_ms: value_i64(value, "setup_ms"),
                run_ms: value_i64(value, "run_ms"),
                total_ms: value_i64(value, "total_ms"),
                status,
                exit_code: value_i64(value, "exit_code"),
                failure_class: value_str(value, "failure_class").map(str::to_owned),
                external_id,
                correlation_id,
                runner_assigned: value.get("runner_assigned").and_then(Value::as_bool),
                labels_json: value.get("labels").map(Value::to_string),
            },
        )?;
        import_phases(&conn, job_id, value)?;
        Ok(true)
    }

    /// Return recent job rows.
    pub fn list(
        &self,
        project: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MetricsJobRow>, Box<dyn std::error::Error>> {
        let conn = self.connect()?;
        let mut rows = load_jobs(&conn, project)?;
        rows.sort_by(|a, b| b.completed_at.cmp(&a.completed_at));
        rows.truncate(limit);
        Ok(rows)
    }

    /// Return persisted phase rows, optionally scoped to one stable
    /// correlation id. A phase is a row in the steps table; no phase is
    /// inferred from the job's total duration.
    pub fn phase_rows(
        &self,
        correlation_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MetricPhaseRow>, Box<dyn std::error::Error>> {
        let conn = self.connect()?;
        let mut statement = conn.prepare(
            "SELECT jobs.correlation_id, steps.step, steps.status, steps.duration_ms,
                    steps.started_at, steps.completed_at
               FROM steps
               JOIN jobs ON jobs.id = steps.job_id
              WHERE (?1 IS NULL OR jobs.correlation_id = ?1)
              ORDER BY steps.id
              LIMIT ?2",
        )?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = statement.query_map(params![correlation_id, limit], |row| {
            Ok(MetricPhaseRow {
                correlation_id: row.get(0)?,
                phase: row.get(1)?,
                status: row.get(2)?,
                duration_ms: row.get(3)?,
                started_at: row.get(4)?,
                completed_at: row.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Group by project/target/backend/host/provider and compute basic stats.
    pub fn summary(
        &self,
        project: Option<&str>,
    ) -> Result<Vec<MetricsSummaryRow>, Box<dyn std::error::Error>> {
        self.summary_grouped(project, SummaryGroupBy::Runner)
    }

    /// [`Self::summary`], grouping machines by `group_by`.
    pub fn summary_grouped(
        &self,
        project: Option<&str>,
        group_by: SummaryGroupBy,
    ) -> Result<Vec<MetricsSummaryRow>, Box<dyn std::error::Error>> {
        let conn = self.connect()?;
        let mut rows = load_summary_inputs(&conn, project)?;
        if group_by == SummaryGroupBy::Host {
            for row in &mut rows {
                row.host = host_group(&row.host, &row.labels, row.repo.as_deref());
            }
        }
        Ok(group_summary(rows))
    }

    /// Slowest successful jobs.
    pub fn slowest(
        &self,
        project: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MetricsJobRow>, Box<dyn std::error::Error>> {
        let mut rows = self.list(project, usize::MAX)?;
        rows.retain(|row| row.status == "pass" || row.status == "success");
        rows.sort_by_key(|row| std::cmp::Reverse(row.total_ms.unwrap_or_default()));
        rows.truncate(limit);
        Ok(rows)
    }

    /// Agent-oriented watch findings for material regressions. The verdict
    /// uses `basis`: load-independent proxies by default, or wall-clock p90.
    pub fn watch(
        &self,
        project: &str,
        since_days: i64,
        basis: proxy::Basis,
    ) -> Result<Vec<MetricsFinding>, Box<dyn std::error::Error>> {
        self.watch_with_required(project, since_days, basis, &[])
    }

    /// [`Self::watch`], classifying each lane as a required gate or advisory
    /// against `required` (status-check names). An empty `required` leaves
    /// every lane `unclassified`.
    pub fn watch_with_required(
        &self,
        project: &str,
        since_days: i64,
        basis: proxy::Basis,
        required: &[String],
    ) -> Result<Vec<MetricsFinding>, Box<dyn std::error::Error>> {
        let conn = self.connect()?;
        let rows = load_summary_inputs(&conn, Some(project))?;
        let wall = watch_findings(rows, since_days);
        if basis == proxy::Basis::WallTime {
            return Ok(wall);
        }
        let samples = proxy_store::load_samples(&conn, Some(project))?;
        Ok(proxy_store::watch_findings(
            &samples,
            since_days,
            Utc::now(),
            required,
        ))
    }

    /// Every lane's earlier-half vs later-half comparison over `since_days`.
    pub fn trend(
        &self,
        project: Option<&str>,
        since_days: i64,
        basis: proxy::Basis,
    ) -> Result<Vec<MetricsFinding>, Box<dyn std::error::Error>> {
        let conn = self.connect()?;
        let samples = proxy_store::load_samples(&conn, project)?;
        Ok(proxy_store::trend_findings(
            &samples,
            since_days,
            Utc::now(),
            basis,
        ))
    }

    /// Recommend the fastest healthy lane for each target.
    ///
    /// Lanes are keyed by the job's resolved name (an unevaluated `${{ }}`
    /// name joins the job it evaluates to) and by physical host, not by the
    /// ephemeral runner, so a gate served by throwaway runners still
    /// accumulates samples. Only success and failure count; skipped,
    /// cancelled and unfinished jobs say nothing about a lane's health.
    pub fn advise(&self, project: &str) -> Result<Vec<MetricsFinding>, Box<dyn std::error::Error>> {
        let conn = self.connect()?;
        let rows = load_summary_inputs(&conn, Some(project))?;
        Ok(advise_findings(rows))
    }

    /// Compare before/after windows split at `split_days_ago`. The verdict
    /// uses `basis`: load-independent proxies by default, or wall-clock p50.
    pub fn compare(
        &self,
        project: &str,
        split_days_ago: i64,
        basis: proxy::Basis,
    ) -> Result<Vec<MetricsFinding>, Box<dyn std::error::Error>> {
        self.compare_with_windows(project, split_days_ago, None, None, basis)
    }

    /// Compare before/after windows with optional bounded sides.
    pub fn compare_with_windows(
        &self,
        project: &str,
        split_days_ago: i64,
        before_days: Option<i64>,
        after_days: Option<i64>,
        basis: proxy::Basis,
    ) -> Result<Vec<MetricsFinding>, Box<dyn std::error::Error>> {
        let conn = self.connect()?;
        let now = Utc::now();
        if basis == proxy::Basis::WallTime {
            let rows = load_summary_inputs(&conn, Some(project))?;
            return Ok(compare_findings(
                rows,
                split_days_ago,
                before_days,
                after_days,
                now,
            ));
        }
        let samples = proxy_store::load_samples(&conn, Some(project))?;
        Ok(proxy_store::compare_findings(
            &samples,
            split_days_ago,
            before_days,
            after_days,
            now,
        ))
    }

    /// Return one compact historical scorecard without producing per-lane
    /// findings or pretending absent telemetry was measured. The comparison
    /// verdict uses load-independent proxies.
    pub fn stewardship_scorecard(
        &self,
        project: &str,
        since_days: i64,
    ) -> Result<StewardshipScorecard, Box<dyn std::error::Error>> {
        self.stewardship_scorecard_with_basis(project, since_days, proxy::Basis::Proxy)
    }

    /// [`Self::stewardship_scorecard`] with an explicit verdict basis.
    #[allow(clippy::too_many_lines)]
    pub fn stewardship_scorecard_with_basis(
        &self,
        project: &str,
        since_days: i64,
        basis: proxy::Basis,
    ) -> Result<StewardshipScorecard, Box<dyn std::error::Error>> {
        validate_scorecard_scope(project, since_days)?;
        let conn = self.connect()?;
        let window = Duration::try_days(since_days).ok_or("scorecard day window is too large")?;
        let cutoff = Utc::now()
            .checked_sub_signed(window)
            .ok_or("scorecard day window is outside the timestamp range")?
            .to_rfc3339();
        let samples = load_scorecard_samples(&conn, project, &cutoff)?;
        let provenance = scorecard_provenance(&conn, project, &cutoff)?;
        let strata = scorecard_strata(&conn, project, &cutoff)?;
        let successful_jobs = samples
            .iter()
            .filter(|(status, _, _, _, _)| is_success_status(status))
            .count();
        let failed_jobs = samples
            .iter()
            .filter(|(status, _, _, _, _)| is_failure_status(status))
            .count();
        let classified_jobs = successful_jobs + failed_jobs;
        let other_jobs = samples.len().saturating_sub(classified_jobs);
        let mut durations = samples
            .iter()
            .filter_map(|(_, duration, _, _, _)| *duration)
            .filter(|value| *value >= 0)
            .collect::<Vec<_>>();
        durations.sort_unstable();
        let worker_minutes_coverage = coverage_for_samples(
            durations.len(),
            samples.len(),
            "completed job samples include measured duration",
        );
        let mut queues = samples
            .iter()
            .filter_map(|(_, _, queue, _, _)| *queue)
            .filter(|value| *value >= 0)
            .collect::<Vec<_>>();
        queues.sort_unstable();
        let wasted_samples = samples
            .iter()
            .filter(|(status, duration, _, _, _)| {
                duration.is_some_and(|value| value >= 0)
                    && (proxy::is_failure(status) || proxy::is_cancelled(status))
            })
            .count();
        let wasted_candidates = samples
            .iter()
            .filter(|(status, _, _, _, _)| proxy::is_failure(status) || proxy::is_cancelled(status))
            .count();
        let wasted_compute_ms = samples
            .iter()
            .filter(|(status, _, _, _, _)| proxy::is_failure(status) || proxy::is_cancelled(status))
            .filter_map(|(_, duration, _, _, _)| *duration)
            .filter(|value| *value >= 0)
            .fold(0_i64, i64::saturating_add);
        let rework_samples = samples
            .iter()
            .filter(|(status, duration, _, _, _)| {
                duration.is_some_and(|value| value >= 0) && is_failure_status(status)
            })
            .count();
        let rework_compute_ms = samples
            .iter()
            .filter(|(status, _, _, _, _)| is_failure_status(status))
            .filter_map(|(_, duration, _, _, _)| *duration)
            .filter(|value| *value >= 0)
            .fold(0_i64, i64::saturating_add);
        let coordination_ms = samples
            .iter()
            .filter_map(|(_, _, queue, _, _)| *queue)
            .filter(|value| *value >= 0)
            .fold(0_i64, i64::saturating_add);
        let coordination_coverage = coverage_for_samples(
            queues.len(),
            samples.len(),
            "completed job samples include authoritative queue timing",
        );
        let rework_coverage = coverage_for_failures(
            rework_samples,
            failed_jobs,
            samples.len(),
            "failed attempts include measured duration",
        );
        let wasted_coverage = coverage_for_failures(
            wasted_samples,
            wasted_candidates,
            samples.len(),
            "failed/cancelled jobs include measured duration",
        );
        let coordination_rework_coverage =
            combine_cost_coverage(&coordination_coverage, &rework_coverage);
        let distinct_pull_requests = samples
            .iter()
            .filter_map(|(_, _, _, repo, pr)| Some((repo.as_deref()?, (*pr)?)))
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        let identified_pull_request_samples = samples
            .iter()
            .filter(|(_, _, _, repo, pr)| repo.is_some() && pr.is_some())
            .count();
        let pull_request_throughput = if samples.is_empty() || identified_pull_request_samples == 0
        {
            ScorecardCoverage {
                status: "unavailable".to_owned(),
                reason: "no completed job samples include pull-request identity".to_owned(),
                value: None,
            }
        } else if identified_pull_request_samples == samples.len() {
            ScorecardCoverage {
                status: "available".to_owned(),
                reason: "every completed job sample includes pull-request identity".to_owned(),
                value: None,
            }
        } else {
            ScorecardCoverage {
                status: "partial".to_owned(),
                reason: format!(
                    "{identified_pull_request_samples} of {} completed job samples include pull-request identity",
                    samples.len()
                ),
                value: None,
            }
        };
        let cache = load_scorecard_cache_samples(&conn, project, &cutoff)?;
        let cache_hits = cache.iter().filter(|hit| **hit).count();
        let (
            safe_merge_count,
            joined_merge_count,
            wasted_merge_ms,
            wasted_merge_samples,
            wasted_duration_gaps,
        ) = self.safe_merge_summary(project, &cutoff)?;
        let now = Utc::now();
        let fleet_capacity =
            self.fleet_capacity_denominator(project, &cutoff, &now.to_rfc3339())?;
        let safely_merged_changes_per_eligible_slot_hour =
            safe_merge_rate(safe_merge_count, &fleet_capacity);
        let (proxies, comparison) = proxy_store::scorecard_window(
            &proxy_store::load_samples(&conn, Some(project))?,
            now,
            window,
            basis,
        )
        .ok_or("scorecard day window is outside the timestamp range")?;
        let job_samples = samples.len();
        Ok(StewardshipScorecard {
            project: project.to_owned(),
            since_days,
            job_samples,
            successful_jobs,
            failed_jobs,
            other_jobs,
            failure_rate: ratio(failed_jobs, classified_jobs),
            worker_minutes: worker_minutes(&durations),
            duration_samples: durations.len(),
            worker_minutes_coverage,
            duration_p50_ms: percentile(&durations, 50),
            duration_p90_ms: percentile(&durations, 90),
            queue_samples: queues.len(),
            queue_p50_ms: percentile(&queues, 50),
            queue_p90_ms: percentile(&queues, 90),
            wasted_compute_minutes: millis_to_minutes(wasted_compute_ms),
            wasted_compute_samples: wasted_samples,
            wasted_compute_coverage: wasted_coverage,
            coordination_minutes: millis_to_minutes(coordination_ms),
            coordination_samples: queues.len(),
            coordination_coverage,
            rework_compute_minutes: millis_to_minutes(rework_compute_ms),
            rework_compute_samples: rework_samples,
            rework_compute_coverage: rework_coverage,
            coordination_rework_minutes: millis_to_minutes(
                rework_compute_ms.saturating_add(coordination_ms),
            ),
            coordination_rework_coverage,
            safely_merged_changes: ScorecardCoverage {
                status: if joined_merge_count == 0 {
                    "unavailable"
                } else if joined_merge_count < safe_merge_count {
                    "partial"
                } else {
                    "available"
                }
                .to_owned(),
                reason: format!(
                    "{safe_merge_count} distinct safe receipt heads; {joined_merge_count} have matched completed job evidence"
                ),
                // No value under "unavailable": a count with no joined job
                // evidence is not a measured safely merged change.
                #[allow(clippy::cast_precision_loss)]
                value: (joined_merge_count > 0).then_some(safe_merge_count as f64),
            },
            wasted_compute_per_safely_merged_change: if joined_merge_count == 0 {
                unavailable_merge_coverage()
            } else {
                ScorecardCoverage {
                    reason: if wasted_duration_gaps > 0 {
                        format!(
                            "{:.6} lower-bound wasted compute minutes among joined changes from {} failed/cancelled job samples; {wasted_duration_gaps} job durations were unavailable",
                            wasted_merge_per_change(wasted_merge_ms, joined_merge_count),
                            wasted_merge_samples
                        )
                    } else {
                        format!(
                            "{:.6} wasted compute minutes per safely merged change among joined changes from {} failed/cancelled job samples",
                            wasted_merge_per_change(wasted_merge_ms, joined_merge_count),
                            wasted_merge_samples
                        )
                    },
                    // An observed valid duration is a lower bound among the
                    // joined changes when any job attached to the same PR has
                    // a missing/negative duration. Keep the value for the
                    // measured rows, but do not present it as a complete cost
                    // claim for the whole receipt population.
                    status: if wasted_duration_gaps > 0 || joined_merge_count < safe_merge_count {
                        "partial".to_owned()
                    } else {
                        "available".to_owned()
                    },
                    value: Some(wasted_merge_per_change(wasted_merge_ms, joined_merge_count)),
                }
            },
            distinct_pull_requests,
            pull_requests_per_day: pull_requests_per_day(distinct_pull_requests, since_days),
            pull_request_throughput,
            cache_samples: cache.len(),
            cache_hits,
            cache_hit_rate: ratio(cache_hits, cache.len()),
            submit_to_receipt: ScorecardCoverage {
                status: "unavailable".to_owned(),
                reason: "job metrics do not store durable submission and receipt timestamps"
                    .to_owned(),
                value: None,
            },
            model_token_use: ScorecardCoverage {
                status: "unavailable".to_owned(),
                reason: "job metrics do not store model call or token counters".to_owned(),
                value: None,
            },
            fleet_capacity,
            safely_merged_changes_per_eligible_slot_hour,
            basis: basis.as_str(),
            proxies,
            comparison,
            provenance,
            strata,
        })
    }

    /// Export authenticated CI strata observations for consumers that apply a
    /// preregistered sufficiency policy. The producer emits job units and
    /// never invents a minimum sample threshold.
    pub fn authenticated_strata_receipt(
        &self,
        project: &str,
        since_days: i64,
        source_head: &str,
    ) -> Result<AuthenticatedStrataReceipt, Box<dyn std::error::Error>> {
        validate_scorecard_scope(project, since_days)?;
        if source_head != "unavailable" && !is_exact_sha(source_head) {
            return Err("authenticated strata source_head must be a 40-character SHA".into());
        }
        let conn = self.connect()?;
        let window = Duration::try_days(since_days).ok_or("strata day window is too large")?;
        let generated_at = Utc::now();
        let window_since = generated_at
            .checked_sub_signed(window)
            .ok_or("strata day window is outside the timestamp range")?;
        let cutoff = window_since.to_rfc3339();
        let window_until = generated_at.to_rfc3339();
        let repo = unique_scorecard_repo(&conn, project, &cutoff, &window_until)?;
        let mut accumulators = [StratumAccumulator::default(); 4];
        let mut statement = conn.prepare(&format!(
            "SELECT run.event, run.run_attempt, run.pr, run.provider_run_id,
                    run.head_sha, job.provider, run.provenance, run.provenance_verified
               FROM jobs job JOIN runs run ON run.id = job.run_id
              WHERE {} AND job.completed_at IS NOT NULL
                AND lower(trim(run.repo)) = ?6
                AND julianday(job.completed_at) >= julianday(?4)
                AND julianday(job.completed_at) <= julianday(?5)",
            project_key::sql_filter("run.project", "run.repo")
        ))?;
        let key = ProjectKey::parse(project);
        let (any, short, full) = project_key::sql_params(key.as_ref());
        for row in statement.query_map(
            params![any, short, full, cutoff, window_until, repo],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, bool>(7)?,
                ))
            },
        )? {
            let (event, attempt, pr, provider_run_id, head_sha, provider, provenance, verified) =
                row?;
            let index = strata_index(event.as_deref(), attempt);
            let accumulator = &mut accumulators[index];
            accumulator.observed_jobs += 1;
            let identity_valid = provider
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
                && attempt.is_some_and(|value| value > 0)
                && provider_run_id.is_some_and(|value| value > 0)
                && head_sha.as_deref().is_some_and(is_exact_sha);
            match (provenance.as_deref(), verified) {
                (Some("production"), true) => accumulator.authenticated += 1,
                (Some("synthetic"), true) => accumulator.verified_nonproduction += 1,
                (Some(_), _) => accumulator.unverified += 1,
                (None, _) => accumulator.unknown += 1,
            }
            let event_identity_valid = match event.as_deref() {
                Some("merge_group") => true,
                Some("pull_request") => pr.is_some_and(|value| value > 0),
                _ => false,
            };
            if identity_valid
                && event_identity_valid
                && matches!(
                    (provenance.as_deref(), verified),
                    (Some("production"), true)
                )
            {
                accumulator.qualified_jobs += 1;
            } else if !(identity_valid && event_identity_valid) {
                accumulator.invalid_identity += 1;
            }
        }
        let strata = accumulators.map(AuthenticatedStratum::from);
        let aggregate = AuthenticatedStrataAggregate {
            observed_jobs: strata.iter().map(|stratum| stratum.observed_jobs).sum(),
            qualified_jobs: strata.iter().map(|stratum| stratum.qualified_jobs).sum(),
        };
        Ok(AuthenticatedStrataReceipt {
            schema: AUTHENTICATED_STRATA_SCHEMA.to_owned(),
            repo,
            window_since: window_since.to_rfc3339(),
            window_until,
            source_head: source_head.to_owned(),
            generated_at: generated_at.to_rfc3339(),
            unit: "job".to_owned(),
            strata: AuthenticatedStrata {
                normal_pr: strata[0].clone(),
                merge_group: strata[1].clone(),
                rerun: strata[2].clone(),
                unclassified: strata[3].clone(),
            },
            aggregate,
        })
    }

    /// Export strata using the executing binary's build metadata. A binary
    /// without an embedded source head remains explicitly unauthenticated.
    pub fn authenticated_strata_receipt_from_metadata(
        &self,
        project: &str,
        since_days: i64,
    ) -> Result<AuthenticatedStrataReceipt, Box<dyn std::error::Error>> {
        let source_head = option_env!("SHIPYARD_SOURCE_HEAD")
            .filter(|value| is_exact_sha(value))
            .unwrap_or("unavailable");
        self.authenticated_strata_receipt(project, since_days, source_head)
    }

    /// Produce an explicit unavailable envelope when a scorecard cannot bind
    /// its window to one repository, rather than silently omitting the field.
    pub fn unavailable_authenticated_strata_receipt(
        project: &str,
        since_days: i64,
        reason: impl Into<String>,
    ) -> Result<AuthenticatedStrataReceipt, Box<dyn std::error::Error>> {
        validate_scorecard_scope(project, since_days)?;
        let until = Utc::now();
        let since = until
            .checked_sub_signed(
                Duration::try_days(since_days).ok_or("strata day window is too large")?,
            )
            .ok_or("strata day window is outside the timestamp range")?;
        let reason = reason.into();
        let unavailable = || AuthenticatedStratum {
            observed_jobs: 0,
            qualified_jobs: 0,
            provenance: "unknown".to_owned(),
            coverage: "unavailable".to_owned(),
            reason: reason.clone(),
        };
        Ok(AuthenticatedStrataReceipt {
            schema: AUTHENTICATED_STRATA_SCHEMA.to_owned(),
            repo: "unavailable".to_owned(),
            window_since: since.to_rfc3339(),
            window_until: until.to_rfc3339(),
            source_head: "unavailable".to_owned(),
            generated_at: until.to_rfc3339(),
            unit: "job".to_owned(),
            strata: AuthenticatedStrata {
                normal_pr: unavailable(),
                merge_group: unavailable(),
                rerun: unavailable(),
                unclassified: unavailable(),
            },
            aggregate: AuthenticatedStrataAggregate {
                observed_jobs: 0,
                qualified_jobs: 0,
            },
        })
    }
}

#[allow(clippy::type_complexity)]
fn ensure_refresh_identity_compatible(
    conn: &Connection,
    job_id: i64,
    input: &MetricRecordInput,
) -> Result<(), Box<dyn std::error::Error>> {
    let stored: (
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
    ) = conn.query_row(
        "SELECT event, run_attempt, provider_run_id, head_sha, sha, repo, branch, pr
           FROM runs WHERE id = (SELECT run_id FROM jobs WHERE id = ?1)",
        [job_id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
            ))
        },
    )?;
    for (name, old, new) in [
        ("event", stored.0, input.event.clone()),
        (
            "run_attempt",
            stored.1.map(|v| v.to_string()),
            input.run_attempt.map(|v| v.to_string()),
        ),
        (
            "provider_run_id",
            stored.2.map(|v| v.to_string()),
            input.provider_run_id.map(|v| v.to_string()),
        ),
        ("head_sha", stored.3, input.head_sha.clone()),
        ("sha", stored.4, input.sha.clone()),
        ("repo", stored.5, input.repo.clone()),
        ("branch", stored.6, input.branch.clone()),
        (
            "pr",
            stored.7.map(|v| v.to_string()),
            input.pr.map(|v| v.to_string()),
        ),
    ] {
        if let (Some(old), Some(new)) = (old, new) {
            let equal = if name == "repo" {
                old.trim().eq_ignore_ascii_case(new.trim())
            } else {
                old == new
            };
            if !equal {
                return Err(format!("existing job identity conflict in {name}").into());
            }
        }
    }
    Ok(())
}

fn ensure_authenticated_identity_complete(
    input: &MetricRecordInput,
) -> Result<(), Box<dyn std::error::Error>> {
    let provenance = input.provenance.as_deref();
    if !matches!(provenance, Some("production" | "synthetic")) {
        return Err("verified metrics provenance requires production or synthetic label".into());
    }
    if input
        .external_id
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
    {
        return Err("verified metrics provenance requires provider external identity".into());
    }
    if input
        .provider
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
    {
        return Err("verified metrics provenance requires provider identity".into());
    }
    if input
        .repo
        .as_deref()
        .is_none_or(|value| value.trim().is_empty())
    {
        return Err("verified metrics provenance requires repository identity".into());
    }
    if input.event.as_deref().is_none_or(str::is_empty)
        || input.run_attempt.is_none_or(|value| value <= 0)
        || input.provider_run_id.is_none_or(|value| value <= 0)
        || input
            .head_sha
            .as_deref()
            .is_none_or(|value| !is_exact_sha(value))
    {
        return Err("verified metrics provenance requires complete run identity".into());
    }
    Ok(())
}

fn existing_unknown_attempt_id(
    conn: &Connection,
    provider: &str,
    external_id: Option<&str>,
) -> Result<Option<i64>, rusqlite::Error> {
    if !matches!(provider, "github" | "self-hosted" | "github-hosted") {
        return Ok(None);
    }
    let Some(value) = external_id else {
        return Ok(None);
    };
    let parts = value.split('/').collect::<Vec<_>>();
    if parts.len() != 3 || !parts[0].starts_with("github:") {
        return Ok(None);
    }
    let prefix = format!("{}/{}/", parts[0], parts[1]);
    conn.query_row(
        "SELECT id FROM jobs
           WHERE provider IN ('github', 'self-hosted', 'github-hosted')
             AND external_id LIKE ?1 || '%'
           ORDER BY id DESC LIMIT 1",
        params![prefix],
        |row| row.get(0),
    )
    .optional()
}

fn validate_scorecard_scope(
    project: &str,
    since_days: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    if project.trim().is_empty() || since_days <= 0 {
        return Err("scorecard requires a project and positive day window".into());
    }
    Ok(())
}

fn is_exact_sha(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn strata_index(event: Option<&str>, attempt: Option<i64>) -> usize {
    match (event, attempt) {
        (Some("pull_request"), Some(1)) => 0,
        (Some("merge_group"), _) => 1,
        (Some("pull_request"), Some(value)) if value > 1 => 2,
        _ => 3,
    }
}

fn unique_scorecard_repo(
    conn: &Connection,
    project: &str,
    cutoff: &str,
    window_until: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut statement = conn.prepare(&format!(
        "SELECT DISTINCT lower(trim(run.repo))
           FROM jobs job JOIN runs run ON run.id = job.run_id
          WHERE {} AND run.repo IS NOT NULL
            AND trim(run.repo) <> '' AND job.completed_at IS NOT NULL
            AND julianday(job.completed_at) >= julianday(?4)
            AND julianday(job.completed_at) <= julianday(?5)",
        project_key::sql_filter("run.project", "run.repo")
    ))?;
    let key = ProjectKey::parse(project);
    let (any, short, full) = project_key::sql_params(key.as_ref());
    let repos = statement
        .query_map(params![any, short, full, cutoff, window_until], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    match repos.as_slice() {
        [repo] => Ok(repo.clone()),
        [] => Err("authenticated strata requires one observed repository".into()),
        _ => Err("authenticated strata window spans multiple repositories".into()),
    }
}

fn is_success_status(status: &str) -> bool {
    matches!(status, "pass" | "success")
}

fn is_failure_status(status: &str) -> bool {
    proxy::is_failure(status)
}

fn load_scorecard_samples(
    conn: &Connection,
    project: &str,
    cutoff: &str,
) -> Result<Vec<ScorecardSample>, rusqlite::Error> {
    let mut statement = conn.prepare(&format!(
        "SELECT job.status, job.total_ms, job.queue_ms, run.repo, run.pr
           FROM jobs job JOIN runs run ON run.id = job.run_id
          WHERE {} AND job.completed_at IS NOT NULL
            AND julianday(job.completed_at) >= julianday(?4)
          ORDER BY job.id",
        project_key::sql_filter("run.project", "run.repo")
    ))?;
    let key = ProjectKey::parse(project);
    let (any, short, full) = project_key::sql_params(key.as_ref());
    statement
        .query_map(params![any, short, full, cutoff], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect()
}

fn scorecard_provenance(
    conn: &Connection,
    project: &str,
    cutoff: &str,
) -> Result<ScorecardProvenance, rusqlite::Error> {
    let mut statement = conn.prepare(&format!(
        "SELECT run.provenance, run.provenance_verified FROM jobs job JOIN runs run ON run.id = job.run_id
          WHERE {} AND job.completed_at IS NOT NULL
            AND julianday(job.completed_at) >= julianday(?4)",
        project_key::sql_filter("run.project", "run.repo")
    ))?;
    let key = ProjectKey::parse(project);
    let (any, short, full) = project_key::sql_params(key.as_ref());
    let mut counts = ScorecardProvenance::default();
    for row in statement.query_map(params![any, short, full, cutoff], |row| {
        Ok((row.get::<_, Option<String>>(0)?, row.get::<_, bool>(1)?))
    })? {
        let (provenance, verified) = row?;
        match (provenance.as_deref(), verified) {
            (Some("production"), true) => counts.production += 1,
            (Some("synthetic"), true) => counts.synthetic += 1,
            _ => counts.unknown += 1,
        }
    }
    // Promotion baselines use authenticated production rows only. Synthetic
    // rows remain a separate control population and unknown rows remain
    // visible, but neither can increase the production denominator.
    counts.eligible_samples = counts.production;
    counts.status = if counts.production == 0 {
        "unavailable".to_owned()
    } else if counts.synthetic == 0 && counts.unknown == 0 {
        "production_authenticated".to_owned()
    } else {
        "partial".to_owned()
    };
    Ok(counts)
}

fn scorecard_strata(
    conn: &Connection,
    project: &str,
    cutoff: &str,
) -> Result<ScorecardStrata, rusqlite::Error> {
    let mut statement = conn.prepare(&format!(
        "SELECT run.event, run.run_attempt, run.pr, run.provider_run_id, run.head_sha
           FROM jobs job JOIN runs run ON run.id = job.run_id
          WHERE {} AND job.completed_at IS NOT NULL
            AND julianday(job.completed_at) >= julianday(?4)",
        project_key::sql_filter("run.project", "run.repo")
    ))?;
    let key = ProjectKey::parse(project);
    let (any, short, full) = project_key::sql_params(key.as_ref());
    let mut strata = ScorecardStrata::default();
    for row in statement.query_map(params![any, short, full, cutoff], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<i64>>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, Option<i64>>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })? {
        let (event, attempt, pr, run_id, head_sha) = row?;
        match (event.as_deref(), attempt, pr, run_id, head_sha.as_deref()) {
            (Some("pull_request"), Some(1), Some(_), _, _) => strata.normal_pr += 1,
            (Some("pull_request"), Some(attempt), Some(_), _, _) if attempt > 1 => {
                strata.rerun += 1;
            }
            (Some("merge_group"), _, _, Some(_), Some(head)) if !head.is_empty() => {
                strata.merge_group += 1;
            }
            _ => strata.unclassified += 1,
        }
    }
    strata.status = if strata.normal_pr + strata.merge_group + strata.rerun == 0 {
        "unavailable".to_owned()
    } else if strata.unclassified == 0 {
        "observed".to_owned()
    } else {
        "partial".to_owned()
    };
    Ok(strata)
}

fn load_scorecard_cache_samples(
    conn: &Connection,
    project: &str,
    cutoff: &str,
) -> Result<Vec<bool>, rusqlite::Error> {
    let mut statement = conn.prepare(&format!(
        "SELECT step.cache_hit
           FROM steps step
           JOIN jobs job ON job.id = step.job_id
           JOIN runs run ON run.id = job.run_id
          WHERE {} AND job.completed_at IS NOT NULL
            AND julianday(job.completed_at) >= julianday(?4)
            AND step.cache_hit IS NOT NULL",
        project_key::sql_filter("run.project", "run.repo")
    ))?;
    let key = ProjectKey::parse(project);
    let (any, short, full) = project_key::sql_params(key.as_ref());
    statement
        .query_map(params![any, short, full, cutoff], |row| row.get(0))?
        .collect()
}

#[allow(clippy::cast_precision_loss)]
fn worker_minutes(durations: &[i64]) -> f64 {
    durations
        .iter()
        .map(|duration| *duration as f64)
        .sum::<f64>()
        / 60_000.0
}

#[allow(clippy::cast_precision_loss)]
fn millis_to_minutes(milliseconds: i64) -> f64 {
    milliseconds as f64 / 60_000.0
}

#[allow(clippy::cast_precision_loss)]
fn wasted_merge_per_change(milliseconds: i64, changes: usize) -> f64 {
    milliseconds as f64 / 60_000.0 / changes as f64
}

#[allow(clippy::cast_precision_loss)]
/// Failed and cancelled compute across every head of `repo`'s pull request
/// `pr`: (milliseconds, job samples). A row with no or a negative duration
/// is not counted. Runs are matched by PR number, so merge-group runs, which
/// carry none, are not counted. The query is not limited to the scorecard's
/// window: a change counted in the window brings all of its PR's waste.
fn pull_request_waste(
    conn: &rusqlite::Connection,
    repo: &str,
    pr: i64,
) -> Result<(i64, usize, usize), rusqlite::Error> {
    let mut q = conn.prepare(
        "SELECT job.status, job.total_ms FROM jobs job JOIN runs run ON run.id = job.run_id \
         WHERE lower(trim(run.repo)) = ?1 AND run.pr = ?2 \
           AND run.provenance = 'production' AND run.provenance_verified = 1
           AND job.completed_at IS NOT NULL",
    )?;
    let mut wasted = 0_i64;
    let mut samples = 0_usize;
    let mut duration_gaps = 0_usize;
    for row in q.query_map(rusqlite::params![repo, pr], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
    })? {
        let (status, ms) = row?;
        let Some(ms) = ms.filter(|value| *value >= 0) else {
            duration_gaps += 1;
            continue;
        };
        if crate::metrics::proxy::is_failure(&status)
            || crate::metrics::proxy::is_cancelled(&status)
        {
            wasted = wasted.saturating_add(ms);
            samples += 1;
        }
    }
    Ok((wasted, samples, duration_gaps))
}

fn unavailable_merge_coverage() -> ScorecardCoverage {
    ScorecardCoverage {
        status: "unavailable".to_owned(),
        reason: "no durable merge receipt joins a PR head to a safely merged change".to_owned(),
        value: None,
    }
}

fn fleet_capacity_freshness(
    latest_valid_until: Option<DateTime<Utc>>,
    check_time: DateTime<Utc>,
    usable_verified_capacity: bool,
) -> (&'static str, String) {
    let Some(valid_until) = latest_valid_until else {
        return (
            "unavailable",
            "no fleet-capacity validity interval is available".to_owned(),
        );
    };
    if !usable_verified_capacity {
        return (
            "unavailable",
            "current fleet-capacity evidence has no verified eligible slot-hours".to_owned(),
        );
    }
    if valid_until > check_time {
        (
            "fresh",
            format!("latest fleet-capacity evidence is valid until {valid_until}"),
        )
    } else {
        (
            "stale",
            format!("latest fleet-capacity evidence expired at {valid_until}"),
        )
    }
}

#[allow(clippy::cast_precision_loss)]
fn safe_merge_rate(
    safe_merge_count: usize,
    capacity: &FleetCapacityDenominator,
) -> ScorecardCoverage {
    let Some(hours) = capacity.eligible_slot_hours.filter(|value| *value > 0.0) else {
        let reason = if safe_merge_count == 0 {
            "no durable safe-merge receipt heads or positive eligible fleet-hours"
        } else if capacity.eligible_slot_hours == Some(0.0) {
            "eligible fleet-hours are zero; safely merged changes per eligible fleet-hour is undefined"
        } else {
            "eligible fleet-hours are unavailable; safely merged changes per eligible fleet-hour is unavailable"
        };
        return ScorecardCoverage {
            status: "unavailable".to_owned(),
            reason: reason.to_owned(),
            value: None,
        };
    };
    if safe_merge_count == 0 {
        return ScorecardCoverage {
            status: "unavailable".to_owned(),
            reason: "no durable safe-merge receipt heads in the scorecard window".to_owned(),
            value: None,
        };
    }

    let rate = safe_merge_count as f64 / hours;
    let partial = capacity.status != "available";
    let reason = if partial {
        format!(
            "{safe_merge_count} distinct safe merge receipt heads / {hours:.6} eligible fleet-hours; denominator is a verified lower bound, so the reported rate may be overstated"
        )
    } else {
        format!(
            "{safe_merge_count} distinct safe merge receipt heads / {hours:.6} eligible fleet-hours"
        )
    };
    ScorecardCoverage {
        status: if partial { "partial" } else { "available" }.to_owned(),
        reason,
        value: Some(rate),
    }
}

#[allow(clippy::cast_precision_loss)]
fn pull_requests_per_day(distinct_pull_requests: usize, since_days: i64) -> f64 {
    distinct_pull_requests as f64 / since_days as f64
}

#[allow(clippy::cast_precision_loss)]
fn ratio(numerator: usize, denominator: usize) -> Option<f64> {
    (denominator != 0).then(|| numerator as f64 / denominator as f64)
}

fn coverage_for_samples(measured: usize, total: usize, description: &str) -> ScorecardCoverage {
    let status = if measured == 0 {
        "unavailable"
    } else if measured == total {
        "available"
    } else {
        "partial"
    };
    ScorecardCoverage {
        status: status.to_owned(),
        reason: format!("{measured} of {total} {description}"),
        value: None,
    }
}

/// Coverage of a measurement taken over failed attempts only. When the window
/// holds completed samples but none failed, the zero-cost proxy is a complete
/// measurement rather than a missing one; with no samples at all it stays
/// unavailable.
fn coverage_for_failures(
    measured: usize,
    failures: usize,
    completed_samples: usize,
    description: &str,
) -> ScorecardCoverage {
    if failures == 0 && completed_samples > 0 {
        return ScorecardCoverage {
            status: "available".to_owned(),
            reason: format!("no failed attempts among {completed_samples} completed job samples"),
            value: None,
        };
    }
    coverage_for_samples(measured, failures, description)
}

fn combine_cost_coverage(
    coordination: &ScorecardCoverage,
    rework: &ScorecardCoverage,
) -> ScorecardCoverage {
    let status = if coordination.status == "available" && rework.status == "available" {
        "available"
    } else if coordination.status == "unavailable" && rework.status == "unavailable" {
        "unavailable"
    } else {
        "partial"
    };
    ScorecardCoverage {
        status: status.to_owned(),
        reason: format!(
            "coordination timing: {}; rework timing: {}",
            coordination.reason, rework.reason
        ),
        value: None,
    }
}

fn migrate_repeated_work_shadow(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS repeated_work_shadow (
           id INTEGER PRIMARY KEY,
           observed_at TEXT NOT NULL,
           kind TEXT NOT NULL,
           branch TEXT NOT NULL,
           sha TEXT NOT NULL,
           target_config TEXT NOT NULL,
           mode TEXT NOT NULL,
           job_id TEXT NOT NULL,
           superseded_job_id TEXT NOT NULL,
           superseded_sha TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS repeated_work_shadow_observed_at
           ON repeated_work_shadow(observed_at DESC);
         CREATE INDEX IF NOT EXISTS repeated_work_shadow_superseded_job
           ON repeated_work_shadow(superseded_job_id);",
    )
}

fn sqlite_is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(inner, _)
            if matches!(inner.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

#[derive(Debug)]
struct RunInsert {
    ts: String,
    project: String,
    repo: Option<String>,
    branch: Option<String>,
    sha: Option<String>,
    pr: Option<i64>,
    workflow: Option<String>,
    profile: Option<String>,
    routing_decision: Option<String>,
    status: String,
    event: Option<String>,
    provider_run_id: Option<i64>,
    run_attempt: Option<i64>,
    head_sha: Option<String>,
    provenance: Option<String>,
    provenance_verified: bool,
}

#[derive(Debug)]
struct JobInsert {
    run_id: i64,
    machine_id: Option<i64>,
    job: String,
    target: Option<String>,
    platform: Option<String>,
    backend: Option<String>,
    provider: Option<String>,
    queued_at: Option<String>,
    started_at: Option<String>,
    completed_at: Option<String>,
    queue_ms: Option<i64>,
    boot_ms: Option<i64>,
    setup_ms: Option<i64>,
    run_ms: Option<i64>,
    total_ms: Option<i64>,
    status: String,
    exit_code: Option<i64>,
    failure_class: Option<String>,
    external_id: Option<String>,
    correlation_id: Option<String>,
    runner_assigned: Option<bool>,
    labels_json: Option<String>,
}

#[derive(Clone, Debug)]
struct SummaryInput {
    project: String,
    target: String,
    backend: String,
    host: String,
    provider: String,
    status: String,
    total_ms: Option<i64>,
    completed_at: Option<DateTime<Utc>>,
    repo: Option<String>,
    labels: Vec<String>,
}

fn upsert_machine(
    conn: &Connection,
    name: &str,
    kind: &str,
    os: Option<&str>,
    arch: Option<&str>,
    labels_json: Option<&str>,
) -> Result<i64, rusqlite::Error> {
    conn.execute(
        "INSERT OR IGNORE INTO machines (name, kind, os, arch, labels_json) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![name, kind, os, arch, labels_json],
    )?;
    conn.query_row(
        "SELECT id FROM machines WHERE name = ?1 AND kind = ?2 AND os IS ?3 AND arch IS ?4",
        params![name, kind, os, arch],
        |row| row.get(0),
    )
}

fn insert_run(conn: &Connection, run: &RunInsert) -> Result<i64, rusqlite::Error> {
    conn.execute(
        "INSERT INTO runs (ts, project, repo, branch, sha, pr, workflow, profile, routing_decision, status, event, provider_run_id, run_attempt, head_sha, provenance, provenance_verified)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            run.ts,
            run.project,
            run.repo,
            run.branch,
            run.sha,
            run.pr,
            run.workflow,
            run.profile,
            run.routing_decision,
            run.status,
            run.event,
            run.provider_run_id,
            run.run_attempt,
            run.head_sha,
            run.provenance,
            run.provenance_verified,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

fn is_reserved_queue_label(value: &str) -> bool {
    value.trim().eq_ignore_ascii_case(QUEUE_PROVIDER)
}

fn insert_job(conn: &Connection, job: &JobInsert) -> Result<i64, rusqlite::Error> {
    if job.provider.as_deref().is_some_and(is_reserved_queue_label) {
        return Err(rusqlite::Error::InvalidParameterName(
            "reserved queue provider".to_owned(),
        ));
    }
    conn.execute(
        "INSERT OR IGNORE INTO jobs (
          run_id, machine_id, job, target, platform, backend, provider,
          queued_at, started_at, completed_at, queue_ms, boot_ms, setup_ms,
          run_ms, total_ms, status, exit_code, failure_class, external_id,
          correlation_id, runner_assigned, labels_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
        params![
            job.run_id,
            job.machine_id,
            job.job,
            job.target,
            job.platform,
            job.backend,
            job.provider,
            job.queued_at,
            job.started_at,
            job.completed_at,
            job.queue_ms,
            job.boot_ms,
            job.setup_ms,
            job.run_ms,
            job.total_ms,
            job.status,
            job.exit_code,
            job.failure_class,
            job.external_id,
            job.correlation_id,
            job.runner_assigned,
            job.labels_json
        ],
    )?;
    if conn.changes() == 0
        && let Some(id) = existing_job_id(
            conn,
            job.provider.as_deref().unwrap_or(""),
            job.external_id.as_deref(),
        )?
    {
        return Ok(id);
    }
    Ok(conn.last_insert_rowid())
}

#[allow(clippy::too_many_arguments)]
fn insert_step(
    conn: &Connection,
    job_id: i64,
    step: &str,
    started_at: Option<&str>,
    completed_at: Option<&str>,
    duration_ms: i64,
    status: &str,
    cache_hit: Option<bool>,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "INSERT INTO steps (job_id, step, started_at, completed_at, duration_ms, status, cache_hit)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            job_id,
            step,
            started_at,
            completed_at,
            duration_ms,
            status,
            cache_hit
        ],
    )?;
    Ok(())
}

fn existing_job_id(
    conn: &Connection,
    provider: &str,
    external_id: Option<&str>,
) -> Result<Option<i64>, rusqlite::Error> {
    let Some(external_id) = external_id.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    conn.query_row(
        "SELECT id FROM jobs WHERE provider = ?1 AND external_id = ?2",
        params![provider, external_id],
        |row| row.get(0),
    )
    .optional()
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn refresh_existing_job(
    conn: &Connection,
    job_id: i64,
    machine_id: i64,
    input: &MetricRecordInput,
    started_at: DateTime<Utc>,
    completed_at: DateTime<Utc>,
    measured_total_ms: Option<i64>,
    queued_at: Option<&str>,
    queue_ms: Option<i64>,
    correlation_id: Option<&str>,
) -> Result<(), rusqlite::Error> {
    let started_at = started_at.to_rfc3339();
    let completed_at = completed_at.to_rfc3339();
    let step = input.step.as_deref().unwrap_or("total");
    let authenticated_rebind = input.provenance_verified
        && input.provenance.as_deref() == Some("production")
        && input.provider.is_some();
    conn.execute(
        "UPDATE jobs
            SET queued_at = COALESCE(?2, queued_at), started_at = ?3, completed_at = ?4, run_ms = ?5, total_ms = ?5,
                queue_ms = COALESCE(?6, queue_ms), status = ?7, exit_code = COALESCE(?8, exit_code),
                failure_class = COALESCE(?9, failure_class), machine_id = ?10,
                target = COALESCE(?11, target), platform = COALESCE(?12, platform),
                backend = COALESCE(?13, backend), provider = COALESCE(?14, provider),
                correlation_id = COALESCE(?15, correlation_id),
                runner_assigned = COALESCE(?16, runner_assigned),
                labels_json = COALESCE(?17, labels_json)
          WHERE id = ?1",
        params![
            job_id,
            queued_at,
            started_at,
            completed_at,
            measured_total_ms,
            queue_ms,
            input.status,
            input.exit_code,
            input.failure_class,
            machine_id,
            input.target,
            input.platform,
            input.backend,
            input.provider,
            correlation_id,
            input.runner_assigned,
            labels_json(input),
        ],
    )?;
    conn.execute(
        "UPDATE runs
            SET ts = ?2, project = ?3,
                repo = CASE WHEN ?18 THEN ?4 ELSE COALESCE(?4, repo) END,
                branch = COALESCE(?5, branch),
                sha = CASE WHEN ?18 THEN ?6 ELSE COALESCE(?6, sha) END,
                pr = COALESCE(?7, pr), workflow = COALESCE(?8, workflow),
                profile = COALESCE(?9, profile),
                routing_decision = COALESCE(?10, routing_decision), status = ?11,
                event = CASE WHEN ?18 THEN ?12 ELSE COALESCE(event, ?12) END,
                provider_run_id = CASE WHEN ?18 THEN ?13 ELSE COALESCE(provider_run_id, ?13) END,
                run_attempt = CASE WHEN ?18 THEN ?14 ELSE COALESCE(run_attempt, ?14) END,
                head_sha = CASE WHEN ?18 THEN ?15 ELSE COALESCE(head_sha, ?15) END,
                provenance = CASE WHEN ?17 AND ?16 IS NOT NULL THEN ?16 ELSE provenance END,
                provenance_verified = MAX(provenance_verified, (?17 AND ?16 IS NOT NULL))
          WHERE id = (SELECT run_id FROM jobs WHERE id = ?1)",
        params![
            job_id,
            completed_at,
            input.project,
            input.repo,
            input.branch,
            input.sha,
            input.pr,
            input.workflow,
            input.profile,
            input.routing_decision,
            input.status,
            input.event,
            input.provider_run_id,
            input.run_attempt,
            input.head_sha,
            input.provenance,
            input.provenance_verified,
            authenticated_rebind,
        ],
    )?;
    let updated_steps = conn.execute(
        "UPDATE steps
            SET step = ?2, started_at = ?3, completed_at = ?4,
                duration_ms = ?5, status = ?6
          WHERE job_id = ?1 AND step = ?2",
        params![
            job_id,
            step,
            started_at,
            completed_at,
            input.duration_ms,
            input.status,
        ],
    )?;
    let updated_steps = if updated_steps == 0 && step != "total" {
        conn.execute(
            "UPDATE steps
                SET step = ?2, started_at = ?3, completed_at = ?4,
                    duration_ms = ?5, status = ?6
              WHERE job_id = ?1 AND step = 'total'",
            params![
                job_id,
                step,
                started_at,
                completed_at,
                input.duration_ms,
                input.status,
            ],
        )?
    } else {
        updated_steps
    };
    if updated_steps == 0 {
        insert_step(
            conn,
            job_id,
            step,
            Some(&started_at),
            Some(&completed_at),
            input.duration_ms,
            &input.status,
            input.cache_hit,
        )?;
    }
    Ok(())
}

fn labels_json(input: &MetricRecordInput) -> Option<String> {
    input
        .labels
        .as_ref()
        .and_then(|labels| serde_json::to_string(labels).ok())
}

fn correlation_id_for(input: &MetricRecordInput) -> Option<String> {
    nonempty(input.correlation_id.clone()).or_else(|| {
        correlation_id_for_parts(input.provider.as_deref(), input.external_id.as_deref())
    })
}

fn correlation_id_for_parts(provider: Option<&str>, external_id: Option<&str>) -> Option<String> {
    nonempty(
        provider
            .zip(external_id)
            .map(|(provider, external_id)| format!("{provider}:{external_id}")),
    )
}

fn add_column_if_missing(
    conn: &Connection,
    table: &str,
    column: &str,
    kind: &str,
) -> Result<(), rusqlite::Error> {
    let present: bool = conn.query_row(
        &format!("SELECT COUNT(*) > 0 FROM pragma_table_info('{table}') WHERE name = ?1"),
        params![column],
        |row| row.get(0),
    )?;
    if !present {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"))?;
    }
    Ok(())
}

fn measured_total_ms(input: &MetricRecordInput) -> Option<i64> {
    if input.step.as_deref() == Some("github_job")
        && (input.started_at.is_none() || input.completed_at.is_none())
    {
        None
    } else {
        Some(input.duration_ms)
    }
}

fn import_phases(
    conn: &Connection,
    job_id: i64,
    value: &Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(phases) = value.get("phases_ms").and_then(Value::as_object) else {
        return Ok(());
    };
    for (phase, duration) in phases {
        if let Some(ms) = duration.as_i64() {
            let status = value_str(value, "status").unwrap_or("unknown");
            let updated = conn.execute(
                "UPDATE steps
                    SET duration_ms = ?3, status = ?4, cache_hit = ?5
                  WHERE job_id = ?1 AND step = ?2",
                params![
                    job_id,
                    phase,
                    ms,
                    status,
                    value.get("cache_hit").and_then(Value::as_bool),
                ],
            )?;
            if updated == 0 {
                insert_step(
                    conn,
                    job_id,
                    phase,
                    None,
                    None,
                    ms,
                    status,
                    value.get("cache_hit").and_then(Value::as_bool),
                )?;
            }
        }
    }
    Ok(())
}

fn parse_json_records(text: &str) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') {
        return Ok(serde_json::from_str(trimmed)?);
    }
    let mut values = Vec::new();
    for line in trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        values.push(serde_json::from_str(line)?);
    }
    Ok(values)
}

fn load_jobs(
    conn: &Connection,
    project: Option<&str>,
) -> Result<Vec<MetricsJobRow>, Box<dyn std::error::Error>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT runs.project, runs.repo, runs.workflow, jobs.job, jobs.target, jobs.backend,
                jobs.provider, machines.name, jobs.status, jobs.total_ms, jobs.completed_at,
                jobs.external_id, jobs.correlation_id
         FROM jobs
         JOIN runs ON runs.id = jobs.run_id
         LEFT JOIN machines ON machines.id = jobs.machine_id
         WHERE {}",
        project_key::sql_filter("runs.project", "runs.repo")
    ))?;
    let key = project.and_then(ProjectKey::parse);
    let (any, short, full) = project_key::sql_params(key.as_ref());
    let rows = stmt.query_map(params![any, short, full], |row| {
        Ok(MetricsJobRow {
            project: row.get(0)?,
            repo: row.get(1)?,
            workflow: row.get(2)?,
            job: row.get(3)?,
            target: row.get(4)?,
            backend: row.get(5)?,
            provider: row.get(6)?,
            host: row.get(7)?,
            status: row.get(8)?,
            total_ms: row.get(9)?,
            completed_at: row.get(10)?,
            external_id: row.get(11)?,
            correlation_id: row.get(12)?,
        })
    })?;
    Ok(rows.filter_map(Result::ok).collect())
}

fn load_summary_inputs(
    conn: &Connection,
    project: Option<&str>,
) -> Result<Vec<SummaryInput>, Box<dyn std::error::Error>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT runs.project,
                COALESCE(jobs.target, jobs.job, 'unknown'),
                COALESCE(jobs.backend, 'unknown'),
                COALESCE(machines.name, 'unknown'),
                COALESCE(jobs.provider, 'unknown'),
                jobs.status,
                jobs.total_ms,
                jobs.completed_at,
                runs.repo,
                jobs.labels_json
         FROM jobs
         JOIN runs ON runs.id = jobs.run_id
         LEFT JOIN machines ON machines.id = jobs.machine_id
         WHERE {}",
        project_key::sql_filter("runs.project", "runs.repo")
    ))?;
    let key = project.and_then(ProjectKey::parse);
    let (any, short, full) = project_key::sql_params(key.as_ref());
    let rows = stmt.query_map(params![any, short, full], |row| {
        let completed_raw: Option<String> = row.get(7)?;
        let labels_raw: Option<String> = row.get(9)?;
        Ok(SummaryInput {
            project: row.get(0)?,
            target: row.get(1)?,
            backend: row.get(2)?,
            host: row.get(3)?,
            provider: row.get(4)?,
            status: row.get(5)?,
            total_ms: row.get(6)?,
            completed_at: completed_raw
                .as_deref()
                .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
                .map(|value| value.with_timezone(&Utc)),
            repo: row.get(8)?,
            labels: labels_raw
                .as_deref()
                .and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
                .unwrap_or_default(),
        })
    })?;
    Ok(rows.filter_map(Result::ok).collect())
}

/// Physical host behind a recorded machine name, for grouping. In order:
///
/// 1. a `<anything>-host-<id>` runner label names the host (`<id>`);
/// 2. a GitHub-hosted runner (`GitHub Actions 1000…`) is `github-hosted`;
/// 3. a just-in-time runner named `<tag>-<repo>-…` (`m5studio-pulp-gate-01-42746-25`)
///    is `<tag>`, the machine's `shipyard runner tag`;
/// 4. a registered runner named `<repo>-<tag>-NN` is `<tag>`;
/// 5. otherwise the name with trailing numeric and `slotN` segments removed,
///    which leaves a name that is already a host (`m3`) unchanged.
#[must_use]
pub fn host_group(machine: &str, labels: &[String], repo: Option<&str>) -> String {
    if let Some(id) = labels.iter().find_map(|label| {
        label
            .to_ascii_lowercase()
            .split_once("-host-")
            .map(|(_, id)| id.to_owned())
            .filter(|id| !id.is_empty())
    }) {
        return id;
    }
    let name = machine.trim();
    if name.is_empty() {
        return "unknown".to_owned();
    }
    if name.starts_with("GitHub Actions") {
        return "github-hosted".to_owned();
    }
    let lower = name.to_ascii_lowercase();
    if let Some(short) = repo
        .and_then(|repo| repo.rsplit('/').next())
        .map(str::to_ascii_lowercase)
        .filter(|short| !short.is_empty())
    {
        if let Some(index) = lower.find(&format!("-{short}-"))
            && index > 0
        {
            return lower[..index].to_owned();
        }
        if let Some(rest) = lower.strip_prefix(&format!("{short}-")) {
            let tag = strip_runner_index(rest);
            if !tag.is_empty() && tag != rest {
                return tag;
            }
        }
    }
    let stripped = strip_runner_index(&lower);
    if stripped.is_empty() {
        name.to_owned()
    } else {
        stripped
    }
}

/// Drop trailing all-digit and `slotN` segments from a runner name.
fn strip_runner_index(name: &str) -> String {
    let mut segments: Vec<&str> = name.split('-').collect();
    while let Some(last) = segments.last() {
        let slot = last
            .strip_prefix("slot")
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()));
        if slot || (!last.is_empty() && last.chars().all(|c| c.is_ascii_digit())) {
            segments.pop();
        } else {
            break;
        }
    }
    segments.join("-")
}

fn group_summary(rows: Vec<SummaryInput>) -> Vec<MetricsSummaryRow> {
    let mut groups: BTreeMap<(String, String, String, String, String), Vec<SummaryInput>> =
        BTreeMap::new();
    for row in rows {
        groups
            .entry((
                row.project.clone(),
                row.target.clone(),
                row.backend.clone(),
                row.host.clone(),
                row.provider.clone(),
            ))
            .or_default()
            .push(row);
    }
    groups
        .into_iter()
        .map(|((project, target, backend, host, provider), rows)| {
            let mut successful = rows
                .iter()
                .filter(|row| row.status == "pass" || row.status == "success")
                .filter_map(|row| row.total_ms)
                .collect::<Vec<_>>();
            successful.sort_unstable();
            let failures = rows
                .iter()
                .filter(|row| row.status != "pass" && row.status != "success")
                .count();
            let count = rows.len();
            MetricsSummaryRow {
                project,
                target,
                backend,
                host,
                provider,
                count,
                failures,
                failure_rate: failure_rate(failures, count),
                min_ms: successful.first().copied(),
                p50_ms: percentile(&successful, 50),
                p90_ms: percentile(&successful, 90),
                max_ms: successful.last().copied(),
                avg_ms: average(&successful),
            }
        })
        .collect()
}

fn watch_findings(rows: Vec<SummaryInput>, since_days: i64) -> Vec<MetricsFinding> {
    let now = Utc::now();
    let current_start = now - Duration::days(since_days.max(1));
    let previous_start = current_start - Duration::days(since_days.max(1));
    let mut groups: BTreeMap<String, (Vec<i64>, Vec<i64>)> = BTreeMap::new();
    for row in rows {
        if !(row.status == "pass" || row.status == "success") {
            continue;
        }
        let Some(completed_at) = row.completed_at else {
            continue;
        };
        let Some(total_ms) = row.total_ms else {
            continue;
        };
        let lane = format!("{}/{}/{}", row.target, row.backend, row.host);
        if completed_at >= current_start {
            groups.entry(lane).or_default().1.push(total_ms);
        } else if completed_at >= previous_start {
            groups.entry(lane).or_default().0.push(total_ms);
        }
    }
    let mut findings = Vec::new();
    for (lane, (mut previous, mut current)) in groups {
        previous.sort_unstable();
        current.sort_unstable();
        if previous.len() < 3 || current.len() < 3 {
            findings.push(MetricsFinding {
                severity: "info".to_owned(),
                lane,
                signal: "insufficient_samples".to_owned(),
                message: "Not enough historical samples for material drift detection.".to_owned(),
                sample_count: previous.len() + current.len(),
                suggested_poll_interval_secs: 600,
                recommended_actions: vec!["Keep collecting runner timing samples.".to_owned()],
                basis: proxy::Basis::WallTime.as_str(),
                comparison: None,
                denominator: None,
                gate: None,
            });
            continue;
        }
        let previous_p90 = percentile(&previous, 90).unwrap_or_default();
        let current_p90 = percentile(&current, 90).unwrap_or_default();
        if previous_p90 > 0 && current_p90 * 100 >= previous_p90 * 125 {
            findings.push(MetricsFinding {
                severity: "investigate".to_owned(),
                lane,
                signal: "p90_total_ms_regression".to_owned(),
                message: format!(
                    "p90 total runtime increased from {previous_p90}ms to {current_p90}ms."
                ),
                sample_count: current.len(),
                suggested_poll_interval_secs: 300,
                recommended_actions: vec![
                    "Check queue, boot, setup, and run-time splits.".to_owned(),
                    "Compare recent cache/golden/image labels against the previous window."
                        .to_owned(),
                ],
                basis: proxy::Basis::WallTime.as_str(),
                comparison: None,
                denominator: None,
                gate: None,
            });
        }
    }
    findings
}

/// Minimum decided (success or failure) jobs before a lane is advisable.
const ADVISE_MIN_DECIDED: usize = 3;
/// Failure ceiling for a lane to count as healthy.
const ADVISE_MAX_FAILURE_RATE: f64 = 0.10;

/// `(backend, host, provider)` of one advise lane.
type AdviseKey = (String, String, String);
/// One scored advise lane: key, failure rate, success p50, decided jobs.
type ScoredLane<'a> = (&'a AdviseKey, f64, Option<i64>, usize);

/// One advise lane: a resolved job name on one physical host.
#[derive(Debug, Default)]
struct AdviseLane {
    successes: usize,
    failures: usize,
    success_ms: Vec<i64>,
}

impl AdviseLane {
    const fn decided(&self) -> usize {
        self.successes + self.failures
    }
}

#[allow(clippy::too_many_lines)]
fn advise_findings(rows: Vec<SummaryInput>) -> Vec<MetricsFinding> {
    let mut by_target: BTreeMap<String, BTreeMap<AdviseKey, AdviseLane>> = BTreeMap::new();
    for row in rows {
        let success = proxy::is_success(&row.status);
        if !success && !proxy::is_failure(&row.status) {
            continue;
        }
        let target = job_name::canonical(&row.target);
        let host = host_group(&row.host, &row.labels, row.repo.as_deref());
        let lane = by_target
            .entry(target)
            .or_default()
            .entry((row.backend, host, row.provider))
            .or_default();
        if success {
            lane.successes += 1;
            lane.success_ms.extend(row.total_ms);
        } else {
            lane.failures += 1;
        }
    }
    let mut findings = Vec::new();
    for (target, lanes) in by_target {
        let total: usize = lanes.values().map(AdviseLane::decided).sum();
        let mut scored: Vec<ScoredLane<'_>> = lanes
            .iter()
            .map(|(key, lane)| {
                let mut timed = lane.success_ms.clone();
                timed.sort_unstable();
                (
                    key,
                    failure_rate(lane.failures, lane.decided()),
                    percentile(&timed, 50),
                    lane.decided(),
                )
            })
            .collect();
        scored.sort_by_key(|(_, _, p50, _)| p50.unwrap_or(i64::MAX));
        let viable = scored.iter().find(|(_, rate, p50, decided)| {
            *decided >= ADVISE_MIN_DECIDED && *rate <= ADVISE_MAX_FAILURE_RATE && p50.is_some()
        });
        if let Some(((backend, host, _), rate, p50, decided)) = viable {
            findings.push(MetricsFinding {
                severity: "info".to_owned(),
                lane: target.clone(),
                signal: "preferred_lane".to_owned(),
                message: format!(
                    "Prefer {backend} on {host} for {target}: fastest healthy p50 is {}ms over \
                     {decided} decided jobs (failure rate {rate:.2}).",
                    p50.unwrap_or_default(),
                ),
                sample_count: *decided,
                suggested_poll_interval_secs: 600,
                recommended_actions: vec![
                    "Keep the profile unchanged unless capacity or fidelity requirements disagree."
                        .to_owned(),
                ],
                basis: proxy::Basis::WallTime.as_str(),
                comparison: None,
                denominator: None,
                gate: None,
            });
            continue;
        }
        let sampled: Vec<String> = scored
            .iter()
            .filter(|(_, _, _, decided)| *decided >= ADVISE_MIN_DECIDED)
            .map(|((backend, host, _), rate, _, decided)| {
                format!("{backend}/{host} {:.0}% of {decided}", rate * 100.0)
            })
            .collect();
        if sampled.is_empty() {
            findings.push(MetricsFinding {
                severity: "watch".to_owned(),
                lane: target,
                signal: "insufficient_healthy_samples".to_owned(),
                message: format!(
                    "No lane has {ADVISE_MIN_DECIDED} finished (success or failure) jobs yet; \
                     {total} decided across {} lane(s).",
                    lanes.len()
                ),
                sample_count: total,
                suggested_poll_interval_secs: 600,
                recommended_actions: vec![
                    "Keep collecting metrics before changing profiles.".to_owned(),
                ],
                basis: proxy::Basis::WallTime.as_str(),
                comparison: None,
                denominator: None,
                gate: None,
            });
        } else {
            findings.push(MetricsFinding {
                severity: "watch".to_owned(),
                lane: target,
                signal: "no_healthy_lane".to_owned(),
                message: format!(
                    "Every sampled lane fails more than {:.0}% of decided jobs ({}); \
                     {total} decided jobs in all.",
                    ADVISE_MAX_FAILURE_RATE * 100.0,
                    sampled.join(", ")
                ),
                sample_count: total,
                suggested_poll_interval_secs: 600,
                recommended_actions: vec![
                    "Placement is not the lever: fix the failures before moving the job."
                        .to_owned(),
                ],
                basis: proxy::Basis::WallTime.as_str(),
                comparison: None,
                denominator: None,
                gate: None,
            });
        }
    }
    findings
}

fn compare_findings(
    rows: Vec<SummaryInput>,
    split_days_ago: i64,
    before_days: Option<i64>,
    after_days: Option<i64>,
    now: DateTime<Utc>,
) -> Vec<MetricsFinding> {
    let Some((before_start, split, after_end)) =
        compare_window_bounds(split_days_ago, before_days, after_days, now)
    else {
        return Vec::new();
    };
    let mut groups: BTreeMap<String, (Vec<i64>, Vec<i64>)> = BTreeMap::new();
    for row in rows {
        if !(row.status == "pass" || row.status == "success") {
            continue;
        }
        let Some(completed_at) = row.completed_at else {
            continue;
        };
        let Some(total_ms) = row.total_ms else {
            continue;
        };
        let lane = format!("{}/{}/{}", row.target, row.backend, row.host);
        if completed_at >= before_start && completed_at < split {
            groups.entry(lane).or_default().0.push(total_ms);
        } else if completed_at >= split && completed_at < after_end {
            groups.entry(lane).or_default().1.push(total_ms);
        }
    }
    let mut findings = Vec::new();
    for (lane, (mut before, mut after)) in groups {
        before.sort_unstable();
        after.sort_unstable();
        if before.is_empty() || after.is_empty() {
            continue;
        }
        let before_p50 = percentile(&before, 50).unwrap_or_default();
        let after_p50 = percentile(&after, 50).unwrap_or_default();
        let severity = if before_p50 > 0 && after_p50 * 100 <= before_p50 * 80 {
            "optimize"
        } else if before_p50 > 0 && after_p50 * 100 >= before_p50 * 125 {
            "investigate"
        } else {
            "info"
        };
        findings.push(MetricsFinding {
            severity: severity.to_owned(),
            lane,
            signal: "p50_total_ms_compare".to_owned(),
            message: format!(
                "p50 changed from {before_p50}ms before split to {after_p50}ms after split."
            ),
            sample_count: before.len() + after.len(),
            suggested_poll_interval_secs: 600,
            recommended_actions: vec![
                "Inspect profile, cache, and runner image changes near the split.".to_owned(),
            ],
            basis: proxy::Basis::WallTime.as_str(),
            comparison: None,
            denominator: None,
            gate: None,
        });
    }
    findings
}

/// Return the half-open bounds used by both proxy and wall-time comparisons.
///
/// Extremely large public-API windows must not panic while constructing a
/// `chrono::Duration` or moving a timestamp. Saturating the optional side
/// keeps a valid split useful; an unrepresentable split yields no findings.
pub(super) fn compare_window_bounds(
    split_days_ago: i64,
    before_days: Option<i64>,
    after_days: Option<i64>,
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, DateTime<Utc>, DateTime<Utc>)> {
    let split = now.checked_sub_signed(Duration::try_days(split_days_ago.max(1))?)?;
    let before_start = match before_days {
        Some(days) => Duration::try_days(days.max(1))
            .and_then(|duration| split.checked_sub_signed(duration))
            .unwrap_or(DateTime::<Utc>::MIN_UTC),
        None => DateTime::<Utc>::MIN_UTC,
    };
    let after_end = match after_days {
        Some(days) => Duration::try_days(days.max(1))
            .and_then(|duration| split.checked_add_signed(duration))
            .unwrap_or(DateTime::<Utc>::MAX_UTC),
        None => now
            .checked_add_signed(Duration::seconds(1))
            .unwrap_or(DateTime::<Utc>::MAX_UTC),
    };
    Some((before_start, split, after_end))
}

#[allow(clippy::cast_precision_loss)]
fn failure_rate(failures: usize, count: usize) -> f64 {
    if count == 0 {
        0.0
    } else {
        failures as f64 / count as f64
    }
}

fn percentile(values: &[i64], percentile: usize) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    let span = values.len() - 1;
    let index = (span * percentile).div_ceil(100);
    values.get(index).copied()
}

fn average(values: &[i64]) -> Option<i64> {
    if values.is_empty() {
        return None;
    }
    Some(values.iter().sum::<i64>() / i64::try_from(values.len()).ok()?)
}

fn value_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

fn value_i64(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(Value::as_i64)
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.is_empty())
}

/// Parse duration flags accepted by `shipyard metrics record`.
#[allow(clippy::cast_possible_truncation)]
pub fn parse_duration_ms(value: &str) -> Result<i64, String> {
    let trimmed = value.trim();
    if let Some(ms) = trimmed.strip_suffix("ms") {
        return ms
            .parse::<i64>()
            .map_err(|_| format!("invalid millisecond duration: {value}"));
    }
    if let Some(secs) = trimmed.strip_suffix('s') {
        let parsed = secs
            .parse::<f64>()
            .map_err(|_| format!("invalid second duration: {value}"))?;
        return Ok((parsed * 1000.0).round() as i64);
    }
    trimmed
        .parse::<i64>()
        .map_err(|_| format!("invalid duration: {value}"))
}

#[derive(Debug, Deserialize)]
pub struct GitHubRunJob {
    pub id: i64,
    pub run_id: Option<i64>,
    pub run_attempt: Option<i64>,
    pub name: String,
    pub status: Option<String>,
    pub conclusion: Option<String>,
    pub runner_name: Option<String>,
    pub runner_group_name: Option<String>,
    pub labels: Option<Vec<String>>,
    pub created_at: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub head_sha: Option<String>,
}

/// Provider-owned workflow run identity returned by GitHub's runs endpoint.
/// Missing fields remain unknown; callers must not infer them from event names
/// or pull-request shape.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct GithubRunMetadata {
    pub id: Option<i64>,
    pub run_attempt: Option<i64>,
    pub event: Option<String>,
    pub head_sha: Option<String>,
    pub head_branch: Option<String>,
}

/// Import one GitHub Actions job object as returned by `/actions/runs/{id}/jobs`.
#[must_use]
pub fn github_job_to_record(
    repo: &str,
    workflow: Option<&str>,
    project: &str,
    pr: Option<i64>,
    job: &GitHubRunJob,
) -> MetricRecordInput {
    let metadata = GithubRunMetadata {
        id: job.run_id,
        run_attempt: job.run_attempt,
        ..GithubRunMetadata::default()
    };
    github_job_to_record_with_run(repo, workflow, project, pr, job, &metadata)
}

/// Convert a GitHub job while retaining the authoritative workflow-run
/// identity that the jobs endpoint alone does not carry.
pub fn github_job_to_record_with_run(
    repo: &str,
    workflow: Option<&str>,
    project: &str,
    pr: Option<i64>,
    job: &GitHubRunJob,
    run: &GithubRunMetadata,
) -> MetricRecordInput {
    let started_at = job
        .started_at
        .as_deref()
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc));
    let queued_at = job
        .created_at
        .as_deref()
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc));
    let completed_at = job
        .completed_at
        .as_deref()
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.with_timezone(&Utc));
    let duration_ms = started_at
        .zip(completed_at)
        .map(|(started, completed)| (completed - started).num_milliseconds())
        .unwrap_or_default();
    let provider = if job
        .labels
        .as_ref()
        .is_some_and(|labels| labels.iter().any(|label| label == "self-hosted"))
    {
        "self-hosted"
    } else {
        "github-hosted"
    };
    MetricRecordInput {
        project: project.to_owned(),
        repo: Some(repo.to_owned()),
        sha: run.head_sha.clone(),
        branch: run.head_branch.clone(),
        pr,
        workflow: workflow.map(str::to_owned),
        job: job.name.clone(),
        target: Some(job.name.clone()),
        backend: Some(
            if provider == "self-hosted" {
                "local"
            } else {
                "cloud"
            }
            .to_owned(),
        ),
        provider: Some(provider.to_owned()),
        runner: job.runner_name.clone(),
        host: job.runner_name.clone().or(job.runner_group_name.clone()),
        step: Some("github_job".to_owned()),
        duration_ms,
        status: job
            .conclusion
            .clone()
            .or(job.status.clone())
            .unwrap_or_else(|| "unknown".to_owned()),
        external_id: Some(format!(
            "github:{}/{}/{}",
            job.run_id.unwrap_or_default(),
            job.id,
            job.run_attempt
                .map_or_else(|| "unknown".to_owned(), |attempt| attempt.to_string())
        )),
        started_at,
        queued_at,
        completed_at,
        runner_assigned: Some(
            job.runner_name
                .as_deref()
                .is_some_and(|name| !name.trim().is_empty()),
        ),
        labels: job.labels.clone(),
        event: run.event.clone(),
        provider_run_id: run.id.or(job.run_id),
        run_attempt: job.run_attempt,
        head_sha: run.head_sha.clone(),
        // GitHub's event field is descriptive identity only. Organic or
        // synthetic provenance requires an authenticated producer label.
        provenance: None,
        ..MetricRecordInput::default()
    }
}

#[cfg(test)]
mod instrument_tests;

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn metrics_migration_indexes_freshness_step_probe() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let conn = Connection::open(store.path()).unwrap();
        let present: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master
                 WHERE type = 'index' AND name = 'steps_job_step'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(present, 1);
        let mut plan = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT 1 FROM jobs
                 WHERE EXISTS (SELECT 1 FROM steps
                               WHERE steps.job_id = jobs.id
                                 AND steps.step = 'github_job')",
            )
            .unwrap();
        let details: Vec<String> = plan
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("steps_job_step")),
            "freshness probe plan did not use steps_job_step: {details:?}"
        );
    }

    fn insert_scorecard_sample(
        store: &MetricsStore,
        project: &str,
        pr: i64,
        status: &str,
        total_ms: i64,
        queue_ms: i64,
        cache_hit: bool,
    ) {
        insert_scorecard_sample_at(
            store,
            project,
            pr,
            status,
            total_ms,
            queue_ms,
            cache_hit,
            Utc::now().to_rfc3339(),
        );
    }

    fn test_receipt(
        id: &str,
        repo: &str,
        project: &str,
        pr: i64,
        head: char,
    ) -> crate::metrics::merge_receipt::MergeReceipt {
        crate::metrics::merge_receipt::MergeReceipt {
            schema: crate::metrics::merge_receipt::SCHEMA.to_owned(),
            receipt_id: id.to_owned(),
            repo: repo.to_owned(),
            project: project.to_owned(),
            base_branch: "main".to_owned(),
            pr,
            head_sha: head.to_string().repeat(40),
            validated_head_sha: head.to_string().repeat(40),
            merge_commit_sha: "b".repeat(40),
            merged_at: Utc::now(),
            safe_merge: true,
            source: "shipyard".to_owned(),
            required_checks: vec!["macos".to_owned()],
            gate_receipt_sha256: "c".repeat(64),
            evidence: format!("sha256:{id}"),
        }
    }

    /// Marks a PR's runs as verified production without touching `sha` or
    /// `head_sha`, for tests whose point is how the two heads differ.
    fn mark_production_runs_keeping_heads(store: &MetricsStore, pr: i64) {
        store
            .connect()
            .unwrap()
            .execute(
                "UPDATE runs SET provenance='production', provenance_verified=1,
                    event='pull_request', provider_run_id=?1, run_attempt=1
                 WHERE pr=?1",
                [pr],
            )
            .unwrap();
    }

    fn mark_production_runs(store: &MetricsStore, pr: i64) {
        store
            .connect()
            .unwrap()
            .execute(
                "UPDATE runs SET provenance='production', provenance_verified=1,
                    event='pull_request', provider_run_id=?1, run_attempt=1, head_sha=sha
                 WHERE pr=?1",
                [pr],
            )
            .unwrap();
    }

    fn test_authenticated_envelope(
        envelope_id: &str,
        repository: &str,
        project: &str,
        receipts: Vec<crate::metrics::merge_receipt::MergeReceipt>,
    ) -> crate::metrics::merge_receipt_handoff::AuthenticatedHandoffEnvelope {
        let payload_sha256 =
            crate::metrics::merge_receipt_handoff::digest_receipts(&receipts).unwrap();
        crate::metrics::merge_receipt_handoff::AuthenticatedHandoffEnvelope {
            schema: crate::metrics::merge_receipt_handoff::SCHEMA.to_owned(),
            envelope_id: envelope_id.to_owned(),
            repository: repository.to_owned(),
            project: project.to_owned(),
            base_branch: "main".to_owned(),
            payload_sha256,
            receipts,
            producer_host_id: "m1".to_owned(),
            producer_session_generation: 7,
            route: crate::parallel_proof_canary::CanaryRoute::Lan,
            destination: "shipyard@m1.local".to_owned(),
            known_hosts_sha256: crate::parallel_proof::Sha256Digest::of_bytes(b"known-hosts"),
            executable_sha256: crate::parallel_proof::Sha256Digest::of_bytes(b"shipyard"),
            issued_at: "2026-10-28T00:00:00Z".parse().unwrap(),
            expires_at: "2026-10-28T00:10:00Z".parse().unwrap(),
        }
    }

    fn test_authenticated_context(
        repository: &str,
        project: &str,
    ) -> crate::metrics::merge_receipt_handoff::AuthenticatedProducerContext {
        crate::metrics::merge_receipt_handoff::AuthenticatedProducerContext {
            repository: repository.to_owned(),
            project: project.to_owned(),
            base_branch: "main".to_owned(),
            producer_host_id: "m1".to_owned(),
            producer_session_generation: 7,
            route: crate::parallel_proof_canary::CanaryRoute::Lan,
            destination: "shipyard@m1.local".to_owned(),
            known_hosts_sha256: crate::parallel_proof::Sha256Digest::of_bytes(b"known-hosts"),
            executable_sha256: crate::parallel_proof::Sha256Digest::of_bytes(b"shipyard"),
            now: "2026-10-28T00:05:00Z".parse().unwrap(),
            max_age: Duration::minutes(15),
            max_future_skew: Duration::minutes(2),
        }
    }

    fn test_capacity_sample(
        observed_at: DateTime<Utc>,
        host: &str,
        verification: &str,
    ) -> crate::metrics::fleet_capacity::FleetCapacitySample {
        let mut sample = crate::metrics::fleet_capacity::FleetCapacitySample {
            schema: crate::metrics::fleet_capacity::SCHEMA.to_owned(),
            sample_id: String::new(),
            observed_at,
            valid_until: observed_at + Duration::minutes(2),
            host_id: host.to_owned(),
            host_boot_id: format!("boot-{host}"),
            generation: "gen-1".to_owned(),
            repo: "danielraffel/Shipyard".to_owned(),
            target: "macos".to_owned(),
            profile_sha256: "a".repeat(64),
            configured_slots: 3,
            eligible_slots: (verification == "verified").then_some(3),
            free_slots: (verification == "verified").then_some(1),
            occupied_slots: (verification == "verified").then_some(1),
            in_flight_slots: (verification == "verified").then_some(1),
            unknown_slots: if verification == "verified" { 0 } else { 3 },
            pool_state: "on".to_owned(),
            source: "tartci".to_owned(),
            auth_method: "untrusted_local".to_owned(),
            verification: verification.to_owned(),
            evidence: serde_json::json!({
                "schema": "tartci.gate-supply/v1",
                "host": host,
                "repo": "danielraffel/Shipyard",
                "class": "macos",
                "profile_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "verdict": "ok",
                "pool": "on",
                "free": 1,
                "occupied": 1,
                "in_flight": 1,
                "lanes": [{"state": "free"}, {"state": "occupied"}, {"state": "occupied"}]
            }),
            evidence_sha256: String::new(),
            census_sha256: String::new(),
            reason: (verification == "unknown").then(|| "stale".to_owned()),
        };
        sample.evidence_sha256 = crate::metrics::fleet_capacity::digest_value(&sample.evidence)
            .expect("capacity evidence digest");
        let evidence = sample.evidence.as_object().unwrap();
        let census = [
            "schema", "host", "repo", "class", "verdict", "pool", "lanes",
        ]
        .into_iter()
        .map(|key| {
            (
                key.to_owned(),
                evidence.get(key).cloned().unwrap_or(Value::Null),
            )
        })
        .collect();
        sample.census_sha256 = crate::metrics::fleet_capacity::digest_value(&Value::Object(census))
            .expect("capacity census digest");
        sample.sample_id = crate::metrics::fleet_capacity::canonical_digest(&sample, true)
            .expect("capacity sample digest");
        sample
    }

    #[test]
    fn wall_time_compare_uses_the_same_half_open_windows() {
        let now = Utc::now();
        let row = |days_ago: i64| SummaryInput {
            project: "p".to_owned(),
            target: "macos".to_owned(),
            backend: "local".to_owned(),
            host: "m3".to_owned(),
            provider: "tart".to_owned(),
            status: "success".to_owned(),
            total_ms: Some(60_000),
            completed_at: Some(now - Duration::days(days_ago)),
            repo: None,
            labels: Vec::new(),
        };
        let findings = compare_findings(vec![row(9), row(7), row(5)], 7, Some(2), Some(2), now);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].sample_count, 2);
    }

    #[test]
    fn wall_time_compare_rejects_unrepresentable_public_window_without_panicking() {
        assert!(
            compare_findings(
                Vec::new(),
                i64::MAX,
                Some(i64::MAX),
                Some(i64::MAX),
                Utc::now(),
            )
            .is_empty()
        );
        let (before_start, split, after_end) =
            compare_window_bounds(1, Some(i64::MAX), Some(i64::MAX), Utc::now())
                .expect("representable split");
        assert_eq!(before_start, DateTime::<Utc>::MIN_UTC);
        assert_eq!(after_end, DateTime::<Utc>::MAX_UTC);
        assert!(before_start < split && split < after_end);
    }

    #[test]
    fn fleet_capacity_import_is_idempotent_and_scorecard_denominator_is_explicit() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        insert_scorecard_sample(&store, "Shipyard", 1, "success", 1000, 0, true);
        let observed = Utc::now() - Duration::minutes(1);
        let verified = test_capacity_sample(observed, "m3", "verified");
        let unknown = test_capacity_sample(observed, "m5", "unknown");
        let text = format!(
            "{}\n{}\n",
            serde_json::to_string(&verified).unwrap(),
            serde_json::to_string(&unknown).unwrap()
        );
        assert_eq!(store.import_fleet_capacity(&text).unwrap(), 2);
        assert_eq!(store.import_fleet_capacity(&text).unwrap(), 0);
        let scorecard = store.stewardship_scorecard("Shipyard", 1).unwrap();
        assert_eq!(scorecard.fleet_capacity.status, "partial");
        assert_eq!(scorecard.fleet_capacity.sample_count, 2);
        assert_eq!(scorecard.fleet_capacity.verified_samples, 1);
        assert_eq!(scorecard.fleet_capacity.unknown_samples, 1);
        assert_eq!(scorecard.fleet_capacity.freshness_status, "fresh");
        assert!(scorecard.fleet_capacity.latest_valid_until.is_some());
        assert!(scorecard.fleet_capacity.eligible_slot_hours.is_some());
    }

    fn test_capacity_denominator(
        status: &str,
        eligible_slot_hours: Option<f64>,
    ) -> FleetCapacityDenominator {
        FleetCapacityDenominator {
            status: status.to_owned(),
            reason: String::new(),
            sample_count: 1,
            verified_samples: usize::from(status == "available"),
            unknown_samples: usize::from(status == "partial"),
            host_target_count: 1,
            eligible_slot_hours,
            freshness_status: "fresh".to_owned(),
            freshness_reason: String::new(),
            latest_valid_until: None,
        }
    }

    #[test]
    fn safe_merge_rate_is_fail_closed_without_capacity_or_receipts() {
        let no_capacity = safe_merge_rate(2, &test_capacity_denominator("unavailable", None));
        assert_eq!(no_capacity.status, "unavailable");
        assert_eq!(no_capacity.value, None);

        let no_receipts = safe_merge_rate(0, &test_capacity_denominator("available", Some(4.0)));
        assert_eq!(no_receipts.status, "unavailable");
        assert!(no_receipts.reason.contains("no durable safe-merge"));
    }

    #[test]
    fn safe_merge_rate_marks_partial_capacity_as_upper_bound() {
        let result = safe_merge_rate(3, &test_capacity_denominator("partial", Some(6.0)));
        assert_eq!(result.status, "partial");
        assert_eq!(result.value, Some(0.5));
        assert!(result.reason.contains("lower bound"));
        assert!(result.reason.contains("may be overstated"));
    }

    #[test]
    fn safe_merge_rate_reports_fully_verified_capacity() {
        let result = safe_merge_rate(3, &test_capacity_denominator("available", Some(6.0)));
        assert_eq!(result.status, "available");
        assert_eq!(result.value, Some(0.5));
        assert!(!result.reason.contains("upper-bound"));
    }

    #[test]
    fn safe_merge_rate_rejects_zero_eligible_hours() {
        let result = safe_merge_rate(3, &test_capacity_denominator("partial", Some(0.0)));
        assert_eq!(result.status, "unavailable");
        assert_eq!(result.value, None);
        assert!(result.reason.contains("zero"));
    }

    #[test]
    fn scorecard_reports_safe_merge_rate_from_receipts_and_capacity() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        insert_scorecard_sample(&store, "Shipyard", 41, "success", 1_000, 0, false);
        let conn = store.connect().unwrap();
        conn.execute(
            "UPDATE runs SET repo = 'danielraffel/Shipyard', sha = ?1 WHERE pr = 41",
            [&"a".repeat(40)],
        )
        .unwrap();
        let observed = Utc::now() - Duration::minutes(1);
        let capacity = test_capacity_sample(observed, "m3", "verified");
        store
            .import_fleet_capacity(&serde_json::to_string(&capacity).unwrap())
            .unwrap();
        store
            .import_merge_receipts(&[test_receipt(
                "rate-41",
                "danielraffel/Shipyard",
                "shipyard",
                41,
                'a',
            )])
            .unwrap();

        let scorecard = store.stewardship_scorecard("Shipyard", 1).unwrap();
        let rate = &scorecard.safely_merged_changes_per_eligible_slot_hour;
        assert_eq!(rate.status, "partial");
        assert!(rate.value.is_some_and(|value| value > 0.0));
        assert!(rate.reason.contains("eligible fleet-hours"));
        assert!(rate.reason.contains("may be overstated"));
        let json = serde_json::to_value(&scorecard).unwrap();
        assert!(
            json.get("safely_merged_changes_per_eligible_slot_hour")
                .and_then(|value| value.get("value"))
                .and_then(serde_json::Value::as_f64)
                .is_some()
        );
    }

    #[test]
    fn expired_capacity_evidence_is_marked_stale_without_erasing_history() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        insert_scorecard_sample(&store, "Shipyard", 1, "success", 1000, 0, true);
        let expired = test_capacity_sample(Utc::now() - Duration::hours(2), "m3", "verified");
        store
            .import_fleet_capacity(&serde_json::to_string(&expired).unwrap())
            .unwrap();
        let scorecard = store.stewardship_scorecard("Shipyard", 1).unwrap();
        assert_eq!(scorecard.fleet_capacity.freshness_status, "stale");
        assert!(
            scorecard
                .fleet_capacity
                .freshness_reason
                .contains("expired at")
        );
        assert_eq!(scorecard.fleet_capacity.sample_count, 1);
    }

    #[test]
    fn no_capacity_evidence_is_explicitly_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        insert_scorecard_sample(&store, "Shipyard", 1, "success", 1000, 0, true);
        let scorecard = store.stewardship_scorecard("Shipyard", 1).unwrap();
        assert_eq!(scorecard.fleet_capacity.freshness_status, "unavailable");
        assert_eq!(scorecard.fleet_capacity.latest_valid_until, None);
    }

    #[test]
    fn fleet_capacity_freshness_requires_usable_verified_capacity_and_strictly_future_validity() {
        let check_time: DateTime<Utc> = "2026-10-27T12:00:00Z".parse().unwrap();
        let equal: DateTime<Utc> = "2026-10-27T12:00:00Z".parse().unwrap();
        let future: DateTime<Utc> = "2026-10-27T12:00:01Z".parse().unwrap();

        let (status, reason) = fleet_capacity_freshness(Some(equal), check_time, true);
        assert_eq!(status, "stale");
        assert!(reason.contains("expired at"));

        let (status, _) = fleet_capacity_freshness(Some(future), check_time, true);
        assert_eq!(status, "fresh");

        let (status, reason) = fleet_capacity_freshness(Some(future), check_time, false);
        assert_eq!(status, "unavailable");
        assert!(reason.contains("no verified eligible slot-hours"));
    }

    #[test]
    fn unknown_latest_capacity_observation_suppresses_overlapping_verified_capacity() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        insert_scorecard_sample(&store, "Shipyard", 1, "success", 1000, 0, true);
        let now = Utc::now();
        let verified = test_capacity_sample(now - Duration::minutes(2), "m3", "verified");
        let unknown = test_capacity_sample(now - Duration::seconds(10), "m3", "unknown");
        store
            .import_fleet_capacity(&format!(
                "{}\n{}\n",
                serde_json::to_string(&verified).unwrap(),
                serde_json::to_string(&unknown).unwrap()
            ))
            .unwrap();
        let scorecard = store.stewardship_scorecard("Shipyard", 1).unwrap();
        assert_eq!(scorecard.fleet_capacity.status, "partial");
        assert_eq!(scorecard.fleet_capacity.freshness_status, "unavailable");
        assert!(
            scorecard
                .fleet_capacity
                .freshness_reason
                .contains("no verified eligible slot-hours"),
            "{}",
            scorecard.fleet_capacity.freshness_reason
        );
        let hours = scorecard
            .fleet_capacity
            .eligible_slot_hours
            .expect("verified interval before unknown interval remains measurable");
        assert!((hours - (5.5 / 60.0)).abs() < 0.000_001);
    }

    #[test]
    fn current_unknown_capacity_cannot_inherit_expired_verified_freshness() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        insert_scorecard_sample(&store, "Shipyard", 1, "success", 1000, 0, true);
        let now = Utc::now();
        let expired = test_capacity_sample(now - Duration::hours(2), "m3", "verified");
        let unknown = test_capacity_sample(now - Duration::seconds(10), "m3", "unknown");
        store
            .import_fleet_capacity(&format!(
                "{}\n{}\n",
                serde_json::to_string(&expired).unwrap(),
                serde_json::to_string(&unknown).unwrap()
            ))
            .unwrap();
        let scorecard = store.stewardship_scorecard("Shipyard", 1).unwrap();
        assert_eq!(scorecard.fleet_capacity.freshness_status, "unavailable");
        assert!(
            scorecard
                .fleet_capacity
                .freshness_reason
                .contains("no verified eligible slot-hours"),
            "{}",
            scorecard.fleet_capacity.freshness_reason
        );
    }

    #[test]
    fn unknown_equal_timestamp_wins_capacity_reduction_tie() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        insert_scorecard_sample(&store, "Shipyard", 1, "success", 1000, 0, true);
        let observed = Utc::now() - Duration::minutes(1);
        let verified = test_capacity_sample(observed, "m3", "verified");
        let unknown = test_capacity_sample(observed, "m3", "unknown");
        store
            .import_fleet_capacity(&format!(
                "{}\n{}\n",
                serde_json::to_string(&verified).unwrap(),
                serde_json::to_string(&unknown).unwrap()
            ))
            .unwrap();
        let scorecard = store.stewardship_scorecard("Shipyard", 1).unwrap();
        assert_eq!(scorecard.fleet_capacity.status, "partial");
        assert_eq!(scorecard.fleet_capacity.eligible_slot_hours, Some(0.0));
    }

    #[test]
    fn merge_receipt_import_is_atomic_and_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        let first = test_receipt("atomic-1", "owner/repo", "repo", 1, 'a');
        let mut bad = test_receipt("atomic-2", "owner/repo", "repo", 2, 'd');
        bad.head_sha = "BAD".into();
        assert!(store.import_merge_receipts(&[first.clone(), bad]).is_err());
        let count: i64 = store
            .connect()
            .unwrap()
            .query_row("SELECT count(*) FROM merge_receipts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
        assert_eq!(
            store
                .import_merge_receipts(std::slice::from_ref(&first))
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .import_merge_receipts(std::slice::from_ref(&first))
                .unwrap(),
            0
        );
        let mut changed = first;
        changed.evidence = "sha256:changed".into();
        assert!(store.import_merge_receipts(&[changed]).is_err());
    }

    #[test]
    fn merge_receipt_reimport_accepts_legacy_mixed_case_project() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        let receipt = test_receipt("legacy-project-case", "owner/repo", "repo", 1, 'a');
        assert_eq!(
            store
                .import_merge_receipts(std::slice::from_ref(&receipt))
                .unwrap(),
            1
        );
        store
            .connect()
            .unwrap()
            .execute(
                "UPDATE merge_receipts SET repo = 'OWNER/REPO', project = 'REPO' WHERE receipt_id = 'legacy-project-case'",
                [],
            )
            .unwrap();
        assert_eq!(
            store
                .import_merge_receipts(std::slice::from_ref(&receipt))
                .unwrap(),
            0
        );
    }

    #[test]
    fn authenticated_handoff_persists_fence_and_is_replay_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        let repository = "owner/repo";
        let receipts = vec![
            test_receipt("auth-1", repository, "owner/repo", 1, 'a'),
            test_receipt("auth-2", repository, "owner/repo", 2, 'b'),
        ];
        let envelope =
            test_authenticated_envelope("auth-envelope-1", repository, "owner/repo", receipts);
        let context = test_authenticated_context(repository, "owner/repo");
        assert_eq!(
            store
                .authenticated_safe_merge_summary("repo", "1970-01-01T00:00:00Z")
                .unwrap()
                .0,
            0
        );
        assert_eq!(
            store
                .import_authenticated_merge_receipt_handoff(&envelope, &context)
                .unwrap(),
            2
        );
        assert_eq!(
            store
                .import_authenticated_merge_receipt_handoff(&envelope, &context)
                .unwrap(),
            0
        );
        let mut expired_context = context.clone();
        expired_context.now = "2026-10-28T01:00:00Z".parse().unwrap();
        assert_eq!(
            store
                .import_authenticated_merge_receipt_handoff(&envelope, &expired_context)
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .authenticated_safe_merge_summary("repo", "1970-01-01T00:00:00Z")
                .unwrap()
                .0,
            2
        );
        let conn = store.connect().unwrap();
        let counts: (i64, i64, i64, String) = conn
            .query_row(
                "SELECT (SELECT count(*) FROM merge_receipt_handoffs), (SELECT count(*) FROM merge_receipt_handoff_receipts), (SELECT count(*) FROM merge_receipts), (SELECT project FROM merge_receipt_handoffs WHERE envelope_id='auth-envelope-1')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(counts, (1, 2, 2, "repo".to_owned()));
        assert!(
            conn.execute(
                "UPDATE merge_receipts SET safe_merge=0 WHERE receipt_id='auth-1'",
                [],
            )
            .is_err()
        );
        conn.execute(
            "UPDATE merge_receipt_handoffs SET project='other' WHERE envelope_id='auth-envelope-1'",
            [],
        )
        .unwrap();
        assert_eq!(
            store
                .authenticated_safe_merge_summary("repo", "1970-01-01T00:00:00Z")
                .unwrap()
                .0,
            0
        );
        conn.execute(
            "UPDATE merge_receipt_handoffs SET project='repo' WHERE envelope_id='auth-envelope-1'",
            [],
        )
        .unwrap();
    }

    #[test]
    fn authenticated_handoff_attaches_to_legacy_rows_and_rejects_conflicts_atomically() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        let repository = "owner/repo";
        let receipt = test_receipt("auth-legacy", repository, "repo", 1, 'a');
        store
            .import_merge_receipts(std::slice::from_ref(&receipt))
            .unwrap();
        let envelope = test_authenticated_envelope(
            "auth-envelope-legacy",
            repository,
            "repo",
            vec![receipt.clone()],
        );
        let context = test_authenticated_context(repository, "repo");
        assert_eq!(
            store
                .import_authenticated_merge_receipt_handoff(&envelope, &context)
                .unwrap(),
            0
        );
        let mut conflicting = envelope.clone();
        conflicting.envelope_id = "auth-envelope-conflict".to_owned();
        conflicting.receipts[0].evidence = "sha256:changed".to_owned();
        conflicting.payload_sha256 =
            crate::metrics::merge_receipt_handoff::digest_receipts(&conflicting.receipts).unwrap();
        assert!(
            store
                .import_authenticated_merge_receipt_handoff(&conflicting, &context)
                .is_err()
        );
        let conn = store.connect().unwrap();
        let counts: (i64, i64) = conn
            .query_row(
                "SELECT (SELECT count(*) FROM merge_receipt_handoffs), (SELECT count(*) FROM merge_receipt_handoff_receipts)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(counts, (1, 1));
    }

    #[test]
    fn merge_receipt_export_filters_exact_repository_and_round_trips() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        let first = test_receipt("export-1", "OWNER/REPO", "repo", 1, 'a');
        let mut release = test_receipt("export-release", "owner/repo", "repo", 3, 'c');
        release.base_branch = "release".to_owned();
        let other = test_receipt("export-2", "other/repo", "repo", 2, 'd');
        store
            .import_merge_receipts(&[first.clone(), release, other])
            .unwrap();

        let exported = store.export_merge_receipts("owner/repo").unwrap();
        assert_eq!(exported.len(), 1);
        assert_eq!(exported[0].receipt_id, first.receipt_id);
        assert_eq!(exported[0].repo, "owner/repo");
        assert_eq!(exported[0].project, "repo");
        store
            .connect()
            .unwrap()
            .execute(
                "UPDATE merge_receipts SET safe_merge = 2 WHERE receipt_id = 'export-1'",
                [],
            )
            .unwrap();
        assert!(store.export_merge_receipts("owner/repo").is_err());
        assert!(
            store
                .export_merge_receipts("missing/repo")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn merge_receipt_semantic_conflicts_cover_base_head_and_merge() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        let base = test_receipt("semantic-1", "owner/repo", "repo", 7, 'a');
        store
            .import_merge_receipts(std::slice::from_ref(&base))
            .unwrap();
        for (id, mutate) in [
            ("semantic-base", 0),
            ("semantic-head", 1),
            ("semantic-merge", 2),
        ] {
            let mut r = base.clone();
            r.receipt_id = id.into();
            if mutate == 0 {
                r.base_branch = "release".into();
            }
            if mutate == 1 {
                r.head_sha = "d".repeat(40);
                r.validated_head_sha = r.head_sha.clone();
            }
            if mutate == 2 {
                r.merge_commit_sha = "e".repeat(40);
            }
            assert!(store.import_merge_receipts(&[r]).is_err(), "{id}");
        }
    }

    #[test]
    fn safe_merge_summary_is_windowed_and_join_isolated() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        insert_scorecard_sample(&store, "repo", 10, "failure", 1000, 0, false);
        let conn = store.connect().unwrap();
        conn.execute(
            "UPDATE runs SET repo='owner/repo', sha=?1 WHERE pr=10",
            [&"a".repeat(40)],
        )
        .unwrap();
        mark_production_runs(&store, 10);
        let mut inside = test_receipt("window-in", "OWNER/REPO", "repo", 10, 'a');
        inside.merged_at = Utc::now();
        let mut old = test_receipt("window-old", "owner/repo", "repo", 11, 'd');
        old.merged_at = Utc::now() - Duration::days(10);
        store.import_merge_receipts(&[inside, old]).unwrap();
        let (total, joined, wasted, samples, gaps) = store
            .safe_merge_summary(
                "repo",
                (Utc::now() - Duration::days(2)).to_rfc3339().as_str(),
            )
            .unwrap();
        assert_eq!((total, joined, wasted, samples, gaps), (1, 1, 1000, 1, 0));
        let mut wrong_pr = test_receipt("wrong-pr", "owner/repo", "repo", 99, 'a');
        store.import_merge_receipts(&[wrong_pr.clone()]).unwrap();
        assert_eq!(
            store
                .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
                .unwrap()
                .1,
            1
        );
        wrong_pr.repo = "other/repo".into();
        wrong_pr.receipt_id = "wrong-repo".into();
        assert!(
            store.import_merge_receipts(&[wrong_pr]).is_err()
                || store
                    .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
                    .unwrap()
                    .1
                    == 1
        );
    }

    #[test]
    fn safe_merge_summary_joins_authoritative_head_sha_when_legacy_sha_is_null() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        insert_scorecard_sample(&store, "repo", 12, "failure", 1000, 0, false);
        let conn = store.connect().unwrap();
        conn.execute(
            "UPDATE runs SET repo='owner/repo', sha=NULL, head_sha=?1 WHERE pr=12",
            [&"b".repeat(40)],
        )
        .unwrap();
        mark_production_runs_keeping_heads(&store, 12);
        let receipt = test_receipt("head-only", "owner/repo", "repo", 12, 'b');
        store.import_merge_receipts(&[receipt]).unwrap();
        let (total, joined, _, samples, gaps) = store
            .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
            .unwrap();
        assert_eq!((total, joined, samples, gaps), (1, 1, 1, 0));
    }

    #[test]
    fn safe_merge_summary_keeps_legacy_sha_matches_when_both_heads_differ() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        insert_scorecard_sample(&store, "repo", 13, "failure", 1000, 0, false);
        let conn = store.connect().unwrap();
        conn.execute(
            "UPDATE runs SET repo='owner/repo', sha=?1, head_sha=?2 WHERE pr=13",
            [&"c".repeat(40), &"d".repeat(40)],
        )
        .unwrap();
        mark_production_runs_keeping_heads(&store, 13);
        let receipt = test_receipt("legacy-head", "owner/repo", "repo", 13, 'c');
        store.import_merge_receipts(&[receipt]).unwrap();
        let (_, joined, _, samples, gaps) = store
            .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
            .unwrap();
        assert_eq!((joined, samples, gaps), (1, 1, 0));
    }

    #[test]
    fn duplicate_receipts_for_one_head_count_once() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        insert_scorecard_sample(&store, "repo", 30, "success", 1000, 0, false);
        store
            .connect()
            .unwrap()
            .execute(
                "UPDATE runs SET repo='owner/repo', sha=?1 WHERE pr=30",
                [&"a".repeat(40)],
            )
            .unwrap();
        mark_production_runs(&store, 30);
        let first = test_receipt("dup-1", "owner/repo", "repo", 30, 'a');
        let mut second = first.clone();
        second.receipt_id = "dup-2".into();
        assert_eq!(store.import_merge_receipts(&[first, second]).unwrap(), 2);
        let (total, joined, _, _, _) = store
            .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
            .unwrap();
        assert_eq!(
            (total, joined),
            (1, 1),
            "two receipt ids, one head, one change"
        );
        let scorecard = store.stewardship_scorecard("repo", 2).unwrap();
        assert_eq!(scorecard.safely_merged_changes.value, Some(1.0));
    }

    #[test]
    fn safe_merge_rate_deduplicates_one_head_across_pr_ids() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        insert_scorecard_sample(&store, "repo", 30, "success", 1_000, 0, false);
        store
            .connect()
            .unwrap()
            .execute(
                "UPDATE runs SET repo='owner/repo', sha=?1 WHERE pr=30",
                [&"a".repeat(40)],
            )
            .unwrap();
        mark_production_runs(&store, 30);
        let first = test_receipt("head-pr-30", "owner/repo", "repo", 30, 'a');
        let mut second = first.clone();
        second.receipt_id = "head-pr-31".into();
        second.pr = 31;
        store.import_merge_receipts(&[first, second]).unwrap();
        let (total, joined, _, _, _) = store
            .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
            .unwrap();
        assert_eq!((total, joined), (1, 1));
    }

    #[test]
    fn safe_merge_summary_excludes_future_receipts() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        let mut future = test_receipt("future-merge", "owner/repo", "repo", 1, 'a');
        future.merged_at = Utc::now() + Duration::hours(1);
        store.import_merge_receipts(&[future]).unwrap();
        assert_eq!(
            store
                .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
                .unwrap()
                .0,
            0
        );
    }

    #[test]
    fn safe_merge_summary_counts_only_the_measured_main_branch() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        let main = test_receipt("main-merge", "owner/repo", "repo", 1, 'a');
        let mut release = test_receipt("release-merge", "owner/repo", "repo", 2, 'd');
        release.base_branch = "release".to_owned();
        store.import_merge_receipts(&[main, release]).unwrap();

        let (total, joined, _, _, _) = store
            .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
            .unwrap();
        assert_eq!((total, joined), (1, 0));
    }

    #[test]
    fn safe_merge_summary_rejects_malformed_stored_receipts() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        store
            .import_merge_receipts(&[test_receipt(
                "malformed-merge",
                "owner/repo",
                "repo",
                1,
                'a',
            )])
            .unwrap();
        store
            .connect()
            .unwrap()
            .execute(
                "UPDATE merge_receipts SET validated_head_sha = ?1 WHERE receipt_id = ?2",
                rusqlite::params![&"b".repeat(40), "malformed-merge"],
            )
            .unwrap();

        let error = store
            .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
            .expect_err("malformed stored receipts must fail closed");
        assert!(error.to_string().contains("validated_head_sha"));
    }

    #[test]
    fn waste_per_change_counts_every_head_of_the_pull_request() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        // An earlier push failed for 5 s; the merged head passed in 1 s.
        insert_scorecard_sample(&store, "repo", 31, "failure", 5000, 0, false);
        insert_scorecard_sample(&store, "repo", 31, "success", 1000, 0, false);
        let conn = store.connect().unwrap();
        conn.execute("UPDATE runs SET repo='owner/repo' WHERE pr=31", [])
            .unwrap();
        conn.execute(
            "UPDATE runs SET sha=?1 WHERE pr=31 AND status='failure'",
            [&"e".repeat(40)],
        )
        .unwrap();
        conn.execute(
            "UPDATE runs SET sha=?1 WHERE pr=31 AND status='success'",
            [&"a".repeat(40)],
        )
        .unwrap();
        mark_production_runs(&store, 31);
        // Control: another pull request's failure never counts.
        insert_scorecard_sample(&store, "repo", 32, "failure", 9000, 0, false);
        conn.execute("UPDATE runs SET repo='owner/repo' WHERE pr=32", [])
            .unwrap();
        store
            .import_merge_receipts(&[test_receipt("pr-31", "owner/repo", "repo", 31, 'a')])
            .unwrap();
        let summary = store
            .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
            .unwrap();
        assert_eq!(summary, (1, 1, 5000, 1, 0));
        let scorecard = store.stewardship_scorecard("repo", 2).unwrap();
        assert_eq!(
            scorecard.wasted_compute_per_safely_merged_change.status,
            "available"
        );
        assert!(
            !scorecard
                .wasted_compute_per_safely_merged_change
                .reason
                .contains("lower-bound")
        );
        assert_eq!(
            scorecard.wasted_compute_per_safely_merged_change.value,
            Some(5000.0 / 60_000.0)
        );
    }

    #[test]
    fn earlier_invalid_duration_keeps_waste_per_change_as_a_lower_bound() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        insert_scorecard_sample(&store, "repo", 34, "failure", 5000, 0, false);
        insert_scorecard_sample(&store, "repo", 34, "success", 1000, 0, false);
        let conn = store.connect().unwrap();
        conn.execute("UPDATE runs SET repo='owner/repo' WHERE pr=34", [])
            .unwrap();
        conn.execute(
            "UPDATE runs SET sha=?1 WHERE pr=34 AND status='failure'",
            [&"e".repeat(40)],
        )
        .unwrap();
        conn.execute(
            "UPDATE runs SET sha=?1 WHERE pr=34 AND status='success'",
            [&"a".repeat(40)],
        )
        .unwrap();
        mark_production_runs(&store, 34);
        conn.execute(
            "UPDATE jobs SET total_ms = NULL WHERE job = 'job-34-5000'",
            [],
        )
        .unwrap();
        store
            .import_merge_receipts(&[test_receipt("pr-34", "owner/repo", "repo", 34, 'a')])
            .unwrap();

        let summary = store
            .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
            .unwrap();
        assert_eq!(summary, (1, 1, 0, 0, 1));
        let scorecard = store.stewardship_scorecard("repo", 2).unwrap();
        assert_eq!(
            scorecard.wasted_compute_per_safely_merged_change.status,
            "partial"
        );
        assert!(
            scorecard
                .wasted_compute_per_safely_merged_change
                .reason
                .contains("lower-bound")
        );
        assert_eq!(
            scorecard.wasted_compute_per_safely_merged_change.value,
            Some(0.0)
        );

        conn.execute(
            "UPDATE jobs SET total_ms = -1 WHERE job = 'job-34-5000'",
            [],
        )
        .unwrap();
        assert_eq!(
            store
                .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
                .unwrap(),
            (1, 1, 0, 0, 1)
        );
    }

    #[test]
    fn a_negative_duration_on_an_earlier_push_adds_no_waste() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        // The earlier push's failed job has a negative duration; the merged
        // head passed. The change still joins, and the bad row adds nothing.
        insert_scorecard_sample(&store, "repo", 34, "failure", -1, 0, false);
        insert_scorecard_sample(&store, "repo", 34, "success", 1000, 0, false);
        let conn = store.connect().unwrap();
        conn.execute("UPDATE runs SET repo='owner/repo' WHERE pr=34", [])
            .unwrap();
        conn.execute(
            "UPDATE runs SET sha=?1 WHERE pr=34 AND status='failure'",
            [&"e".repeat(40)],
        )
        .unwrap();
        conn.execute(
            "UPDATE runs SET sha=?1 WHERE pr=34 AND status='success'",
            [&"a".repeat(40)],
        )
        .unwrap();
        mark_production_runs(&store, 34);
        store
            .import_merge_receipts(&[test_receipt("pr-34", "owner/repo", "repo", 34, 'a')])
            .unwrap();
        let summary = store
            .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
            .unwrap();
        assert_eq!(summary, (1, 1, 0, 0, 1));
    }

    #[test]
    fn an_unjoined_safe_merge_count_carries_no_value() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        store
            .import_merge_receipts(&[test_receipt("unjoined", "owner/repo", "repo", 33, 'a')])
            .unwrap();
        let scorecard = store.stewardship_scorecard("repo", 2).unwrap();
        assert_eq!(scorecard.safely_merged_changes.status, "unavailable");
        assert_eq!(scorecard.safely_merged_changes.value, None);
        assert!(
            scorecard
                .safely_merged_changes
                .reason
                .contains("1 distinct safe receipt heads")
        );
    }

    #[test]
    fn safe_merge_summary_accepts_owner_and_short_project_aliases() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        let receipt = test_receipt("alias-1", "owner/repo", "repo", 2, 'a');
        store.import_merge_receipts(&[receipt]).unwrap();
        assert_eq!(
            store
                .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            store
                .safe_merge_summary("owner/repo", "1970-01-01T00:00:00Z")
                .unwrap()
                .0,
            1
        );
    }

    #[test]
    fn safe_merge_summary_rejects_wrong_repo_pr_and_sha_joins() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        insert_scorecard_sample(&store, "repo", 20, "failure", 1000, 0, false);
        let conn = store.connect().unwrap();
        conn.execute(
            "UPDATE runs SET repo='owner/repo', sha=?1 WHERE pr=20",
            [&"a".repeat(40)],
        )
        .unwrap();
        let mut wrong_sha = test_receipt("isolation-sha", "owner/repo", "repo", 20, 'd');
        wrong_sha.merged_at = Utc::now();
        let wrong_pr = test_receipt("isolation-pr", "owner/repo", "repo", 21, 'a');
        let wrong_repo = test_receipt("isolation-repo", "other/repo", "repo", 20, 'a');
        store
            .import_merge_receipts(&[wrong_sha, wrong_pr, wrong_repo])
            .unwrap();
        let summary = store
            .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
            .unwrap();
        assert_eq!(summary.0, 3);
        assert_eq!(summary.1, 0);
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_scorecard_sample_at(
        store: &MetricsStore,
        project: &str,
        pr: i64,
        status: &str,
        total_ms: i64,
        queue_ms: i64,
        cache_hit: bool,
        completed_at: String,
    ) {
        let conn = store.connect().expect("metrics connection");
        let run_id = insert_run(
            &conn,
            &RunInsert {
                ts: completed_at.clone(),
                project: project.to_owned(),
                repo: Some("danielraffel/Shipyard".to_owned()),
                branch: Some("main".to_owned()),
                sha: Some(format!("head-{pr}")),
                pr: Some(pr),
                workflow: Some("Build and Test".to_owned()),
                profile: None,
                routing_decision: None,
                status: status.to_owned(),
                event: None,
                provider_run_id: None,
                run_attempt: None,
                head_sha: None,
                provenance: None,
                provenance_verified: false,
            },
        )
        .expect("insert run");
        let job_id = insert_job(
            &conn,
            &JobInsert {
                run_id,
                machine_id: None,
                job: format!("job-{pr}-{total_ms}"),
                target: Some("test".to_owned()),
                platform: Some("macos".to_owned()),
                backend: Some("vm".to_owned()),
                provider: Some("tart-macos".to_owned()),
                queued_at: None,
                started_at: None,
                completed_at: Some(completed_at),
                queue_ms: Some(queue_ms),
                boot_ms: None,
                setup_ms: None,
                run_ms: Some(total_ms),
                total_ms: Some(total_ms),
                status: status.to_owned(),
                exit_code: None,
                failure_class: None,
                external_id: None,
                correlation_id: None,
                runner_assigned: None,
                labels_json: None,
            },
        )
        .expect("insert job");
        conn.execute(
            "INSERT INTO steps (job_id, step, duration_ms, status, cache_hit) VALUES (?1, 'build', ?2, ?3, ?4)",
            params![job_id, total_ms, status, cache_hit],
        )
        .expect("insert cache sample");
    }

    #[test]
    fn record_and_summary_round_trip() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        store
            .record(&MetricRecordInput {
                project: "pulp".to_owned(),
                job: "linux-arm64".to_owned(),
                target: Some("linux-arm64".to_owned()),
                backend: Some("local".to_owned()),
                provider: Some("tart-linux".to_owned()),
                host: Some("macstudio".to_owned()),
                step: Some("compile".to_owned()),
                duration_ms: 1200,
                status: "pass".to_owned(),
                ..MetricRecordInput::default()
            })
            .expect("record");
        let summary = store.summary(Some("pulp")).expect("summary");
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0].p50_ms, Some(1200));
        assert_eq!(summary[0].host, "macstudio");
    }

    #[test]
    fn imports_tartci_jsonl_and_deduplicates_external_id() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        let row = r#"{"project":"pulp","repo":"danielraffel/pulp","provider":"tart-macos","backend":"vm","host":"macstudio","platform":"macos","arch":"arm64","job":"Coverage report (macOS, Clang)","target":"coverage-macos","status":"pass","total_ms":180000,"completed_at":"2026-06-12T10:00:00Z","external_id":"github:1/2/1","phases_ms":{"boot_to_ssh":10000,"runner_process":170000}}"#;
        assert_eq!(store.import_tartci(row).expect("import"), 1);
        assert_eq!(store.import_tartci(row).expect("dedupe"), 0);
        let rows = store.list(Some("pulp"), 10).expect("list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].provider.as_deref(), Some("tart-macos"));
        assert_eq!(
            rows[0].correlation_id.as_deref(),
            Some("tart-macos:github:1/2/1")
        );
        assert_eq!(
            store
                .phase_rows(Some("tart-macos:github:1/2/1"), 10)
                .expect("phase rows")
                .iter()
                .map(|row| row.phase.as_str())
                .collect::<Vec<_>>(),
            vec!["boot_to_ssh", "runner_process"]
        );
    }

    #[test]
    fn explicit_correlation_id_survives_terminal_refresh_and_scopes_phases() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        let external_id = Some("github:9/4/1".to_owned());
        let correlation_id = Some("pulp-run-9-4".to_owned());
        store
            .record(&MetricRecordInput {
                project: "pulp".to_owned(),
                job: "Build".to_owned(),
                provider: Some("github-hosted".to_owned()),
                external_id: external_id.clone(),
                correlation_id: correlation_id.clone(),
                step: Some("queue".to_owned()),
                duration_ms: 12,
                status: "in_progress".to_owned(),
                ..MetricRecordInput::default()
            })
            .expect("initial observation");
        store
            .record_terminal_observation(&MetricRecordInput {
                project: "pulp".to_owned(),
                job: "Build".to_owned(),
                provider: Some("github-hosted".to_owned()),
                external_id,
                correlation_id: None,
                step: Some("run".to_owned()),
                duration_ms: 34,
                status: "success".to_owned(),
                completed_at: Some(Utc::now()),
                ..MetricRecordInput::default()
            })
            .expect("terminal observation");
        let rows = store.list(Some("pulp"), 10).expect("list");
        assert_eq!(rows[0].correlation_id, correlation_id);
        let phases = store
            .phase_rows(Some("pulp-run-9-4"), 10)
            .expect("phase rows");
        assert_eq!(phases.len(), 2);
        assert_eq!(phases[0].phase, "queue");
        assert_eq!(phases[0].status, "in_progress");
        assert_eq!(phases[1].phase, "run");
        assert_eq!(phases[1].status, "success");
    }

    #[test]
    fn a_slug_project_is_stored_as_the_short_key_plus_repo() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        store
            .record(&MetricRecordInput {
                project: "Generous-Corp/pulp".to_owned(),
                job: "macos".to_owned(),
                duration_ms: 1,
                status: "success".to_owned(),
                ..MetricRecordInput::default()
            })
            .unwrap();
        let rows = store.list(None, 10).unwrap();
        assert_eq!(rows[0].project, "pulp");
        assert_eq!(rows[0].repo.as_deref(), Some("Generous-Corp/pulp"));
        assert_eq!(store.list(Some("pulp"), 10).unwrap().len(), 1);
        assert_eq!(store.list(Some("generous-corp/pulp"), 10).unwrap().len(), 1);
        assert!(
            store
                .list(Some("someone-else/pulp"), 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn parses_duration_units() {
        assert_eq!(parse_duration_ms("42"), Ok(42));
        assert_eq!(parse_duration_ms("42ms"), Ok(42));
        assert_eq!(parse_duration_ms("1.5s"), Ok(1500));
    }

    #[test]
    fn stewardship_scorecard_reports_empty_store_without_invented_telemetry() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");

        let scorecard = store
            .stewardship_scorecard("shipyard", 14)
            .expect("scorecard");

        assert_eq!(scorecard.job_samples, 0);
        assert_eq!(scorecard.failure_rate, None);
        assert!(scorecard.worker_minutes.abs() < f64::EPSILON);
        assert_eq!(scorecard.duration_samples, 0);
        assert_eq!(scorecard.worker_minutes_coverage.status, "unavailable");
        assert_eq!(scorecard.duration_p50_ms, None);
        assert_eq!(scorecard.queue_p90_ms, None);
        assert_eq!(scorecard.cache_hit_rate, None);
        assert_eq!(scorecard.pull_request_throughput.status, "unavailable");
        assert_eq!(scorecard.submit_to_receipt.status, "unavailable");
        assert_eq!(scorecard.model_token_use.status, "unavailable");
        assert_eq!(scorecard.provenance.status, "unavailable");
    }

    #[test]
    fn scorecard_reports_authenticated_and_unknown_provenance_separately() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        for (id, provenance) in [
            ("production", Some("production")),
            ("synthetic", Some("synthetic")),
            ("unknown", None),
        ] {
            store
                .record_terminal_observation(&MetricRecordInput {
                    project: "shipyard".to_owned(),
                    job: id.to_owned(),
                    status: "success".to_owned(),
                    duration_ms: 100,
                    completed_at: Some(Utc::now()),
                    external_id: Some(format!("test:{id}")),
                    provenance: provenance.map(str::to_owned),
                    provenance_verified: false,
                    ..MetricRecordInput::default()
                })
                .unwrap();
        }
        let scorecard = store.stewardship_scorecard("shipyard", 1).unwrap();
        assert_eq!(scorecard.provenance.production, 0);
        assert_eq!(scorecard.provenance.synthetic, 0);
        assert_eq!(scorecard.provenance.unknown, 3);
        assert_eq!(scorecard.provenance.eligible_samples, 0);
        assert_eq!(scorecard.provenance.status, "unavailable");

        store
            .record_terminal_observation(&MetricRecordInput {
                project: "shipyard".to_owned(),
                job: "verified".to_owned(),
                status: "success".to_owned(),
                duration_ms: 100,
                completed_at: Some(Utc::now()),
                external_id: Some("test:verified".to_owned()),
                provider: Some("github".to_owned()),
                event: Some("pull_request".to_owned()),
                run_attempt: Some(1),
                provider_run_id: Some(1),
                head_sha: Some("a".repeat(40)),
                sha: Some("a".repeat(40)),
                repo: Some("owner/shipyard".to_owned()),
                provenance: Some("production".to_owned()),
                provenance_verified: true,
                ..MetricRecordInput::default()
            })
            .unwrap();
        let verified = store.stewardship_scorecard("shipyard", 1).unwrap();
        assert_eq!(verified.provenance.production, 1);
        assert_eq!(verified.provenance.eligible_samples, 1);
    }

    #[test]
    fn verified_production_requires_provider_identity() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let input = MetricRecordInput {
            project: "shipyard".to_owned(),
            job: "macos".to_owned(),
            status: "success".to_owned(),
            duration_ms: 100,
            completed_at: Some(Utc::now()),
            external_id: Some("test:verified".to_owned()),
            provenance: Some("production".to_owned()),
            provenance_verified: true,
            ..MetricRecordInput::default()
        };
        let error = store.record_terminal_observation(&input).unwrap_err();
        assert!(error.to_string().contains("provider identity"));
    }

    #[test]
    fn scorecard_classifies_event_attempt_and_excludes_unknown_event() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let rows = [
            (
                "pr",
                Some("pull_request"),
                Some(1),
                Some(9),
                None,
                Some("h1"),
            ),
            (
                "rerun",
                Some("pull_request"),
                Some(2),
                Some(9),
                None,
                Some("h1"),
            ),
            (
                "merge",
                Some("merge_group"),
                Some(1),
                None,
                Some(77),
                Some("h2"),
            ),
            (
                "manual",
                Some("workflow_dispatch"),
                Some(1),
                Some(9),
                None,
                Some("h3"),
            ),
        ];
        for (id, event, attempt, pr, provider_run_id, head_sha) in rows {
            store
                .record_terminal_observation(&MetricRecordInput {
                    project: "shipyard".to_owned(),
                    job: id.to_owned(),
                    status: "success".to_owned(),
                    duration_ms: 100,
                    completed_at: Some(Utc::now()),
                    external_id: Some(format!("test:{id}")),
                    event: event.map(str::to_owned),
                    run_attempt: attempt,
                    pr,
                    provider_run_id,
                    head_sha: head_sha.map(str::to_owned),
                    ..MetricRecordInput::default()
                })
                .unwrap();
        }
        let scorecard = store.stewardship_scorecard("shipyard", 1).unwrap();
        assert_eq!(scorecard.strata.normal_pr, 1);
        assert_eq!(scorecard.strata.rerun, 1);
        assert_eq!(scorecard.strata.merge_group, 1);
        assert_eq!(scorecard.strata.unclassified, 1);
        assert_eq!(scorecard.strata.status, "partial");
    }

    #[test]
    fn authenticated_strata_receipt_is_job_scoped_and_provenance_bound() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let production = MetricRecordInput {
            project: "shipyard".to_owned(),
            repo: Some("Owner/Shipyard".to_owned()),
            job: "linux".to_owned(),
            status: "success".to_owned(),
            provider: Some("github-hosted".to_owned()),
            duration_ms: 100,
            completed_at: Some(Utc::now()),
            external_id: Some("github:9/1/1".to_owned()),
            event: Some("pull_request".to_owned()),
            run_attempt: Some(1),
            pr: Some(9),
            provider_run_id: Some(1),
            head_sha: Some("a".repeat(40)),
            provenance: Some("production".to_owned()),
            provenance_verified: true,
            ..MetricRecordInput::default()
        };
        store.record_terminal_observation(&production).unwrap();
        store
            .record_terminal_observation(&MetricRecordInput {
                job: "future".to_owned(),
                completed_at: Some(Utc::now() + Duration::days(1)),
                external_id: Some("github:9/2/1".to_owned()),
                event: Some("pull_request".to_owned()),
                pr: Some(10),
                provider_run_id: Some(2),
                head_sha: Some("c".repeat(40)),
                ..production.clone()
            })
            .unwrap();
        store
            .record_terminal_observation(&MetricRecordInput {
                job: "merge-group".to_owned(),
                completed_at: Some(Utc::now()),
                external_id: Some("github:9/3/1".to_owned()),
                event: Some("merge_group".to_owned()),
                pr: None,
                provider_run_id: Some(3),
                head_sha: Some("d".repeat(40)),
                ..production.clone()
            })
            .unwrap();
        store
            .record_terminal_observation(&MetricRecordInput {
                job: "unverified".to_owned(),
                completed_at: Some(Utc::now()),
                external_id: Some("github:9/4/1".to_owned()),
                event: Some("pull_request".to_owned()),
                pr: Some(11),
                provider_run_id: Some(4),
                head_sha: Some("e".repeat(40)),
                provenance: None,
                provenance_verified: false,
                ..production.clone()
            })
            .unwrap();
        let receipt = store
            .authenticated_strata_receipt("shipyard", 1, &"b".repeat(40))
            .unwrap();
        assert_eq!(receipt.schema, AUTHENTICATED_STRATA_SCHEMA);
        assert_eq!(receipt.unit, "job");
        assert_eq!(receipt.repo, "owner/shipyard");
        assert_eq!(receipt.strata.normal_pr.observed_jobs, 2);
        assert_eq!(receipt.strata.normal_pr.qualified_jobs, 0);
        assert_eq!(receipt.strata.normal_pr.provenance, "unknown");
        assert_eq!(receipt.strata.normal_pr.coverage, "partial");
        assert_eq!(receipt.strata.merge_group.qualified_jobs, 1);
        assert!(
            receipt
                .strata
                .normal_pr
                .reason
                .contains("recent-N runs only")
        );
        assert_eq!(receipt.aggregate.observed_jobs, 3);
        assert_eq!(receipt.aggregate.qualified_jobs, 1);
    }

    #[test]
    fn authenticated_strata_receipt_excludes_jobs_without_repository_binding() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let bound = MetricRecordInput {
            project: "shipyard".to_owned(),
            repo: Some("Owner/Shipyard".to_owned()),
            job: "linux".to_owned(),
            status: "success".to_owned(),
            provider: Some("github-hosted".to_owned()),
            duration_ms: 100,
            completed_at: Some(Utc::now()),
            external_id: Some("github:9/1/1".to_owned()),
            event: Some("pull_request".to_owned()),
            run_attempt: Some(1),
            pr: Some(9),
            provider_run_id: Some(1),
            head_sha: Some("a".repeat(40)),
            provenance: Some("production".to_owned()),
            provenance_verified: true,
            ..MetricRecordInput::default()
        };
        store.record_terminal_observation(&bound).unwrap();
        store
            .record_terminal_observation(&MetricRecordInput {
                repo: None,
                job: "unbound".to_owned(),
                external_id: Some("github:9/2/1".to_owned()),
                pr: Some(10),
                provider_run_id: Some(2),
                head_sha: Some("b".repeat(40)),
                provenance: None,
                provenance_verified: false,
                ..bound
            })
            .unwrap();

        let receipt = store
            .authenticated_strata_receipt("shipyard", 1, &"c".repeat(40))
            .unwrap();
        assert_eq!(receipt.repo, "owner/shipyard");
        assert_eq!(receipt.aggregate.observed_jobs, 1);
        assert_eq!(receipt.aggregate.qualified_jobs, 1);
        assert_eq!(receipt.strata.normal_pr.observed_jobs, 1);
    }

    #[test]
    fn strata_nonproduction_and_unverified_populations_never_qualify() {
        for (label, verified, expected) in [
            (Some("synthetic"), true, "authenticated"),
            (Some("production"), false, "unverified"),
            (None, true, "unknown"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = MetricsStore::open(dir.path()).unwrap();
            store
                .record_terminal_observation(&MetricRecordInput {
                    project: "shipyard".into(),
                    repo: Some("owner/shipyard".into()),
                    job: "control".into(),
                    provider: Some("github-hosted".into()),
                    status: "success".into(),
                    completed_at: Some(Utc::now()),
                    duration_ms: 100,
                    event: Some("pull_request".into()),
                    run_attempt: Some(1),
                    provider_run_id: Some(1),
                    pr: Some(1),
                    head_sha: Some("a".repeat(40)),
                    provenance: label.map(str::to_owned),
                    provenance_verified: verified,
                    ..MetricRecordInput::default()
                })
                .unwrap();
            let receipt = store
                .authenticated_strata_receipt("shipyard", 1, &"b".repeat(40))
                .unwrap();
            assert_eq!(receipt.strata.normal_pr.provenance, expected);
            assert_eq!(receipt.strata.normal_pr.observed_jobs, 1);
            assert_eq!(receipt.strata.normal_pr.qualified_jobs, 0);
        }
    }

    #[test]
    fn strata_missing_pr_is_invalid_and_unavailable_repo_is_not_a_project_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        store
            .record_terminal_observation(&MetricRecordInput {
                project: "shipyard".into(),
                repo: Some("owner/shipyard".into()),
                job: "control".into(),
                provider: Some("github-hosted".into()),
                status: "success".into(),
                completed_at: Some(Utc::now()),
                duration_ms: 100,
                external_id: Some("github:1/1/1".into()),
                event: Some("pull_request".into()),
                run_attempt: Some(1),
                provider_run_id: Some(1),
                head_sha: Some("a".repeat(40)),
                provenance: Some("production".into()),
                provenance_verified: true,
                ..MetricRecordInput::default()
            })
            .unwrap();
        let receipt = store
            .authenticated_strata_receipt("shipyard", 1, &"b".repeat(40))
            .unwrap();
        assert_eq!(receipt.strata.normal_pr.qualified_jobs, 0);
        assert!(
            receipt
                .strata
                .normal_pr
                .reason
                .contains("required pull-request identity")
        );
        let unavailable = MetricsStore::unavailable_authenticated_strata_receipt(
            "shipyard",
            1,
            "missing repository",
        )
        .unwrap();
        assert_eq!(unavailable.repo, "unavailable");
        assert_eq!(unavailable.strata.normal_pr.coverage, "unavailable");
        assert_eq!(unavailable.strata.normal_pr.reason, "missing repository");
    }

    #[allow(clippy::type_complexity)]
    #[test]
    fn duplicate_job_does_not_relabel_first_seen_run_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let mut input = MetricRecordInput {
            project: "shipyard".to_owned(),
            job: "macos".to_owned(),
            status: "success".to_owned(),
            duration_ms: 100,
            completed_at: Some(Utc::now()),
            provider: Some("github".to_owned()),
            external_id: Some("github:7/1/1".to_owned()),
            event: Some("pull_request".to_owned()),
            run_attempt: Some(1),
            pr: Some(9),
            provider_run_id: Some(7),
            head_sha: Some("first".to_owned()),
            ..MetricRecordInput::default()
        };
        store.record_terminal_observation(&input).unwrap();
        input.event = Some("merge_group".to_owned());
        input.run_attempt = Some(2);
        input.pr = None;
        input.head_sha = Some("second".to_owned());
        assert!(store.record_terminal_observation(&input).is_err());
        let conn = rusqlite::Connection::open(store.path()).unwrap();
        let identity: (
            Option<String>,
            Option<i64>,
            Option<i64>,
            Option<String>,
            Option<i64>,
        ) = conn
            .query_row(
                "SELECT event, run_attempt, pr, head_sha, provider_run_id FROM runs",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            identity,
            (
                Some("pull_request".to_owned()),
                Some(1),
                Some(9),
                Some("first".to_owned()),
                Some(7)
            )
        );
        let count: i64 = conn
            .query_row("SELECT count(*) FROM jobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn unknown_attempt_identity_refreshes_without_duplicate_row() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let mut input = MetricRecordInput {
            project: "shipyard".to_owned(),
            job: "macos".to_owned(),
            status: "success".to_owned(),
            duration_ms: 100,
            completed_at: Some(Utc::now()),
            provider: Some("github-hosted".to_owned()),
            external_id: Some("github:7/1/unknown".to_owned()),
            event: Some("pull_request".to_owned()),
            ..MetricRecordInput::default()
        };
        store.record_terminal_observation(&input).unwrap();
        input.external_id = Some("github:7/1/2".to_owned());
        input.run_attempt = Some(2);
        assert!(store.record_terminal_observation(&input).is_ok());
        let conn = rusqlite::Connection::open(store.path()).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM jobs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn unknown_attempt_alias_does_not_cross_provider_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let base = MetricRecordInput {
            project: "shipyard".to_owned(),
            job: "macos".to_owned(),
            status: "success".to_owned(),
            duration_ms: 100,
            completed_at: Some(Utc::now()),
            provider: Some("github-hosted".to_owned()),
            external_id: Some("github:7/1/unknown".to_owned()),
            event: Some("pull_request".to_owned()),
            ..MetricRecordInput::default()
        };
        store.record_terminal_observation(&base).unwrap();
        let mut other = base.clone();
        other.provider = Some("tart-macos".to_owned());
        other.external_id = Some("github:7/1/2".to_owned());
        store.record_terminal_observation(&other).unwrap();
        let conn = rusqlite::Connection::open(store.path()).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM jobs", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn unverified_label_cannot_be_promoted_by_verified_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let mut input = MetricRecordInput {
            project: "shipyard".to_owned(),
            repo: Some("owner/shipyard".to_owned()),
            job: "macos".to_owned(),
            status: "success".to_owned(),
            duration_ms: 100,
            completed_at: Some(Utc::now()),
            external_id: Some("github:8/1/1".to_owned()),
            provider: Some("github".to_owned()),
            event: Some("pull_request".to_owned()),
            run_attempt: Some(1),
            pr: Some(8),
            provider_run_id: Some(1),
            sha: Some("a".repeat(40)),
            head_sha: Some("a".repeat(40)),
            provenance: Some("production".to_owned()),
            ..MetricRecordInput::default()
        };
        store.record_terminal_observation(&input).unwrap();
        input.provenance = Some("synthetic".to_owned());
        input.provenance_verified = true;
        store.record_terminal_observation(&input).unwrap();
        input.external_id = Some("github:8/2/1".to_owned());
        input.provider_run_id = Some(2);
        input.sha = Some("b".repeat(40));
        input.head_sha = Some("b".repeat(40));
        input.provenance = Some("production".to_owned());
        input.provenance_verified = false;
        store.record_terminal_observation(&input).unwrap();
        input.provenance = None;
        input.provenance_verified = true;
        assert!(store.record_terminal_observation(&input).is_ok());
        let scorecard = store.stewardship_scorecard("shipyard", 1).unwrap();
        assert_eq!(scorecard.provenance.production, 0);
        assert_eq!(scorecard.provenance.synthetic, 1);
        assert_eq!(scorecard.provenance.unknown, 1);
        assert_eq!(scorecard.provenance.eligible_samples, 0);
    }

    #[test]
    #[allow(clippy::type_complexity)]
    fn verified_refresh_requires_complete_identity_and_rejects_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let base = MetricRecordInput {
            project: "shipyard".to_owned(),
            repo: Some("owner/shipyard".to_owned()),
            job: "macos".to_owned(),
            status: "success".to_owned(),
            duration_ms: 100,
            completed_at: Some(Utc::now()),
            provider: Some("github".to_owned()),
            external_id: Some("github:9/1/1".to_owned()),
            event: Some("pull_request".to_owned()),
            run_attempt: Some(1),
            pr: Some(9),
            provider_run_id: Some(1),
            sha: Some("a".repeat(40)),
            head_sha: Some("a".repeat(40)),
            provenance: Some("production".to_owned()),
            provenance_verified: true,
            ..MetricRecordInput::default()
        };
        let mut legacy = base.clone();
        legacy.provenance = None;
        legacy.provenance_verified = false;
        store.record_terminal_observation(&legacy).unwrap();

        let mut conflicting = base.clone();
        conflicting.sha = Some("b".repeat(40));
        conflicting.head_sha = Some("b".repeat(40));
        assert!(store.record_terminal_observation(&conflicting).is_err());

        let mut incomplete_legacy = base.clone();
        incomplete_legacy.external_id = Some("github:9/2/1".to_owned());
        incomplete_legacy.event = None;
        incomplete_legacy.run_attempt = None;
        incomplete_legacy.provider_run_id = None;
        incomplete_legacy.head_sha = None;
        incomplete_legacy.sha = None;
        incomplete_legacy.provenance = None;
        incomplete_legacy.provenance_verified = false;
        store
            .record_terminal_observation(&incomplete_legacy)
            .unwrap();
        let mut rebound = incomplete_legacy;
        rebound.event = Some("pull_request".to_owned());
        rebound.run_attempt = Some(1);
        rebound.provider_run_id = Some(2);
        rebound.head_sha = Some("c".repeat(40));
        rebound.sha = Some("c".repeat(40));
        rebound.provenance = Some("production".to_owned());
        rebound.provenance_verified = true;
        store.record_terminal_observation(&rebound).unwrap();
        let conn = store.connect().unwrap();
        let identity: (Option<String>, Option<i64>, Option<i64>, Option<String>, Option<String>) =
            conn.query_row(
                "SELECT event, run_attempt, provider_run_id, head_sha, provenance
                   FROM runs WHERE id = (SELECT run_id FROM jobs WHERE external_id = 'github:9/2/1')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            identity,
            (
                Some("pull_request".to_owned()),
                Some(1),
                Some(2),
                Some("c".repeat(40)),
                Some("production".to_owned()),
            )
        );

        // GitHub repository slugs are case-insensitive. A legacy row written
        // with mixed casing must still be refresh-compatible with canonical
        // authenticated input.
        let mut mixed_case = base.clone();
        mixed_case.external_id = Some("github:9/3/1".to_owned());
        mixed_case.provenance = None;
        mixed_case.provenance_verified = false;
        mixed_case.repo = Some("OWNER/SHIPYARD".to_owned());
        store.record_terminal_observation(&mixed_case).unwrap();
        mixed_case.repo = Some("owner/shipyard".to_owned());
        mixed_case.provenance = Some("production".to_owned());
        mixed_case.provenance_verified = true;
        store.record_terminal_observation(&mixed_case).unwrap();

        let mut incomplete = base;
        incomplete.external_id = Some("github:9/2/1".to_owned());
        incomplete.head_sha = None;
        assert!(store.record_terminal_observation(&incomplete).is_err());
    }

    #[test]
    fn safe_merge_summary_excludes_unverified_compute() {
        let temp = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(temp.path()).unwrap();
        insert_scorecard_sample(&store, "repo", 35, "success", 1000, 0, false);
        let conn = store.connect().unwrap();
        conn.execute(
            "UPDATE runs SET repo='owner/repo', sha=?1 WHERE pr=35",
            [&"a".repeat(40)],
        )
        .unwrap();
        store
            .import_merge_receipts(&[test_receipt("pr-35", "owner/repo", "repo", 35, 'a')])
            .unwrap();
        assert_eq!(
            store
                .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
                .unwrap()
                .1,
            0
        );
        mark_production_runs(&store, 35);
        assert_eq!(
            store
                .safe_merge_summary("repo", "1970-01-01T00:00:00Z")
                .unwrap()
                .1,
            1
        );
    }

    #[test]
    fn stewardship_scorecard_aggregates_work_queue_pr_and_cache_history() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        // Insert out of duration and queue order: percentile calculation must
        // not depend on row or completion order.
        insert_scorecard_sample(&store, "shipyard", 41, "pass", 180_000, 1_000, true);
        insert_scorecard_sample(&store, "shipyard", 41, "success", 60_000, 3_000, true);
        insert_scorecard_sample(&store, "shipyard", 42, "failure", 120_000, 2_000, false);
        insert_scorecard_sample(&store, "other", 99, "failure", 9_000_000, 90_000, false);

        let scorecard = store
            .stewardship_scorecard("shipyard", 2)
            .expect("scorecard");

        assert_eq!(scorecard.job_samples, 3);
        assert_eq!(scorecard.successful_jobs, 2);
        assert_eq!(scorecard.failed_jobs, 1);
        assert_eq!(scorecard.other_jobs, 0);
        assert_eq!(scorecard.failure_rate, Some(1.0 / 3.0));
        assert!((scorecard.worker_minutes - 6.0).abs() < f64::EPSILON);
        assert_eq!(scorecard.duration_samples, 3);
        assert_eq!(scorecard.worker_minutes_coverage.status, "available");
        assert_eq!(scorecard.duration_p50_ms, Some(120_000));
        assert_eq!(scorecard.duration_p90_ms, Some(180_000));
        assert_eq!(scorecard.queue_samples, 3);
        assert_eq!(scorecard.queue_p50_ms, Some(2_000));
        assert_eq!(scorecard.queue_p90_ms, Some(3_000));
        assert!((scorecard.wasted_compute_minutes - 2.0).abs() < f64::EPSILON);
        assert_eq!(scorecard.wasted_compute_samples, 1);
        assert!((scorecard.coordination_minutes - 0.1).abs() < f64::EPSILON);
        assert_eq!(scorecard.coordination_samples, 3);
        assert_eq!(scorecard.coordination_coverage.status, "available");
        assert!((scorecard.rework_compute_minutes - 2.0).abs() < f64::EPSILON);
        assert_eq!(scorecard.rework_compute_samples, 1);
        assert_eq!(scorecard.rework_compute_coverage.status, "available");
        assert!((scorecard.coordination_rework_minutes - 2.1).abs() < f64::EPSILON);
        assert_eq!(scorecard.safely_merged_changes.status, "unavailable");
        assert_eq!(
            scorecard.wasted_compute_per_safely_merged_change.status,
            "unavailable"
        );
        assert_eq!(scorecard.distinct_pull_requests, 2);
        assert!((scorecard.pull_requests_per_day - 1.0).abs() < f64::EPSILON);
        assert_eq!(scorecard.pull_request_throughput.status, "available");
        assert_eq!(scorecard.cache_samples, 3);
        assert_eq!(scorecard.cache_hits, 2);
        assert_eq!(scorecard.cache_hit_rate, Some(2.0 / 3.0));
    }

    #[test]
    fn stewardship_scorecard_uses_only_imported_safe_merge_receipts() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        insert_scorecard_sample(&store, "shipyard", 41, "failure", 60_000, 1_000, false);
        let conn = store.connect().expect("metrics connection");
        conn.execute(
            "UPDATE runs SET repo = 'generous-corp/shipyard' WHERE pr = 41",
            [],
        )
        .expect("repo identity");
        conn.execute("UPDATE runs SET sha = ?1 WHERE pr = 41", [&"a".repeat(40)])
            .expect("head identity");
        mark_production_runs(&store, 41);
        let receipt = crate::metrics::merge_receipt::MergeReceipt {
            schema: crate::metrics::merge_receipt::SCHEMA.to_owned(),
            receipt_id: "merge-41".to_owned(),
            repo: "Generous-Corp/Shipyard".to_owned(),
            project: "shipyard".to_owned(),
            base_branch: "main".to_owned(),
            pr: 41,
            head_sha: "a".repeat(40),
            validated_head_sha: "a".repeat(40),
            merge_commit_sha: "b".repeat(40),
            merged_at: Utc::now(),
            safe_merge: true,
            source: "shipyard".to_owned(),
            required_checks: vec!["macos".to_owned()],
            gate_receipt_sha256: "c".repeat(64),
            evidence: "sha256:test".to_owned(),
        };
        let mut unmatched = receipt.clone();
        unmatched.receipt_id = "merge-42".to_owned();
        unmatched.pr = 42;
        unmatched.head_sha = "d".repeat(40);
        unmatched.validated_head_sha = unmatched.head_sha.clone();
        assert_eq!(
            store
                .import_merge_receipts(&[receipt, unmatched])
                .expect("import"),
            2
        );
        let scorecard = store
            .stewardship_scorecard("shipyard", 2)
            .expect("scorecard");
        assert_eq!(scorecard.safely_merged_changes.status, "partial");
        assert_eq!(scorecard.safely_merged_changes.value, Some(2.0));
        assert!(
            scorecard
                .wasted_compute_per_safely_merged_change
                .reason
                .contains("1.000000")
        );
    }

    #[test]
    fn merge_receipts_normalize_keys_and_reject_semantic_project_conflicts() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        let receipt = crate::metrics::merge_receipt::MergeReceipt {
            schema: crate::metrics::merge_receipt::SCHEMA.to_owned(),
            receipt_id: "merge-canonical-1".to_owned(),
            repo: " Generous-Corp/Shipyard ".to_owned(),
            project: " SHIPYARD ".to_owned(),
            base_branch: "main".to_owned(),
            pr: 41,
            head_sha: "a".repeat(40),
            validated_head_sha: "a".repeat(40),
            merge_commit_sha: "b".repeat(40),
            merged_at: Utc::now(),
            safe_merge: true,
            source: "shipyard".to_owned(),
            required_checks: vec!["macos".to_owned()],
            gate_receipt_sha256: "c".repeat(64),
            evidence: "sha256:canonical".to_owned(),
        };
        assert_eq!(
            store
                .import_merge_receipts(std::slice::from_ref(&receipt))
                .unwrap(),
            1
        );
        let conn = store.connect().unwrap();
        let keys: (String, String) = conn
            .query_row("SELECT repo, project FROM merge_receipts", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(
            keys,
            ("generous-corp/shipyard".to_owned(), "shipyard".to_owned())
        );

        let mut conflicting = receipt;
        conflicting.receipt_id = "merge-canonical-2".to_owned();
        conflicting.project = "other-project".to_owned();
        assert!(store.import_merge_receipts(&[conflicting]).is_err());
    }

    #[test]
    fn safe_merge_summary_rejects_null_or_negative_durations() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        insert_scorecard_sample(&store, "shipyard", 41, "failure", 60_000, 1_000, false);
        let conn = store.connect().unwrap();
        conn.execute(
            "UPDATE runs SET repo = 'generous-corp/shipyard', sha = ?1 WHERE pr = 41",
            [&"a".repeat(40)],
        )
        .unwrap();
        conn.execute(
            "UPDATE jobs SET total_ms = NULL WHERE job = 'job-41-60000'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs (run_id, job, completed_at, total_ms, status) SELECT run_id, 'job-41-valid', completed_at, 500, 'failure' FROM jobs WHERE job = 'job-41-60000'",
            [],
        ).unwrap();
        let receipt = crate::metrics::merge_receipt::MergeReceipt {
            schema: crate::metrics::merge_receipt::SCHEMA.to_owned(),
            receipt_id: "merge-duration-1".to_owned(),
            repo: "GENEROUS-CORP/SHIPYARD".to_owned(),
            project: "shipyard".to_owned(),
            base_branch: "main".to_owned(),
            pr: 41,
            head_sha: "a".repeat(40),
            validated_head_sha: "a".repeat(40),
            merge_commit_sha: "b".repeat(40),
            merged_at: Utc::now(),
            safe_merge: true,
            source: "shipyard".to_owned(),
            required_checks: vec!["macos".to_owned()],
            gate_receipt_sha256: "c".repeat(64),
            evidence: "sha256:duration".to_owned(),
        };
        store.import_merge_receipts(&[receipt]).unwrap();
        let summary = store
            .safe_merge_summary("shipyard", "1970-01-01T00:00:00Z")
            .unwrap();
        assert_eq!(summary.0, 1);
        assert_eq!(summary.1, 0);
        conn.execute(
            "UPDATE jobs SET total_ms = -1 WHERE job = 'job-41-60000'",
            [],
        )
        .unwrap();
        assert_eq!(
            store
                .safe_merge_summary("shipyard", "1970-01-01T00:00:00Z")
                .unwrap()
                .1,
            0
        );
    }

    #[test]
    fn stewardship_scorecard_separates_nonfailure_outcomes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        insert_scorecard_sample(&store, "shipyard", 41, "success", 60_000, 1_000, true);
        insert_scorecard_sample(&store, "shipyard", 42, "failure", 60_000, 1_000, false);
        insert_scorecard_sample(&store, "shipyard", 43, "cancelled", 60_000, 1_000, false);
        insert_scorecard_sample(&store, "shipyard", 44, "skipped", 60_000, 1_000, false);
        insert_scorecard_sample(&store, "shipyard", 45, "neutral", 60_000, 1_000, false);
        insert_scorecard_sample(&store, "shipyard", 46, "fail", 60_000, 1_000, false);

        let scorecard = store
            .stewardship_scorecard("shipyard", 2)
            .expect("scorecard");

        assert_eq!(scorecard.job_samples, 6);
        assert_eq!(scorecard.successful_jobs, 1);
        assert_eq!(scorecard.failed_jobs, 2);
        assert_eq!(scorecard.other_jobs, 3);
        assert_eq!(scorecard.failure_rate, Some(2.0 / 3.0));
        assert_eq!(scorecard.wasted_compute_samples, 3);
        assert_eq!(scorecard.wasted_compute_coverage.status, "available");
        assert_eq!(scorecard.rework_compute_samples, 2);
        assert_eq!(scorecard.coordination_coverage.status, "available");
        assert_eq!(scorecard.rework_compute_coverage.status, "available");
        assert_eq!(scorecard.coordination_rework_coverage.status, "available");
    }

    #[test]
    fn stewardship_scorecard_marks_cost_proxy_gaps_explicitly() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        insert_scorecard_sample(&store, "shipyard", 41, "failure", 60_000, 1_000, false);
        let conn = store.connect().expect("metrics connection");
        conn.execute(
            "UPDATE jobs SET total_ms = NULL, queue_ms = NULL WHERE run_id = (SELECT id FROM runs WHERE pr = 41)",
            [],
        )
        .expect("remove timing evidence");

        let scorecard = store
            .stewardship_scorecard("shipyard", 2)
            .expect("scorecard");

        assert_eq!(scorecard.coordination_samples, 0);
        assert_eq!(scorecard.coordination_coverage.status, "unavailable");
        assert_eq!(scorecard.wasted_compute_coverage.status, "unavailable");
        assert_eq!(scorecard.rework_compute_samples, 0);
        assert_eq!(scorecard.rework_compute_coverage.status, "unavailable");
        assert_eq!(scorecard.coordination_rework_coverage.status, "unavailable");
        let json = serde_json::to_value(&scorecard).expect("scorecard JSON");
        for field in [
            "wasted_compute_coverage",
            "coordination_coverage",
            "rework_compute_coverage",
            "coordination_rework_coverage",
        ] {
            assert_eq!(json[field]["status"], "unavailable", "{field}");
        }
        assert!(scorecard.coordination_coverage.reason.contains("0 of 1"));
        assert!(scorecard.rework_compute_coverage.reason.contains("0 of 1"));
    }

    #[test]
    fn stewardship_scorecard_marks_partial_cost_proxy_coverage_and_serializes_it() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        insert_scorecard_sample(&store, "shipyard", 41, "failure", 60_000, 1_000, false);
        insert_scorecard_sample(&store, "shipyard", 42, "cancelled", 60_000, 1_000, false);
        let conn = store.connect().expect("metrics connection");
        conn.execute(
            "UPDATE jobs SET total_ms = NULL, queue_ms = NULL WHERE run_id = (SELECT id FROM runs WHERE pr = 42)",
            [],
        )
        .expect("remove one timing sample");

        let scorecard = store
            .stewardship_scorecard("shipyard", 2)
            .expect("scorecard");

        assert_eq!(scorecard.wasted_compute_coverage.status, "partial");
        assert_eq!(scorecard.coordination_coverage.status, "partial");
        assert_eq!(scorecard.rework_compute_coverage.status, "available");
        assert_eq!(scorecard.coordination_rework_coverage.status, "partial");
        let json = serde_json::to_value(&scorecard).expect("scorecard JSON");
        assert_eq!(json["wasted_compute_coverage"]["status"], "partial");
        assert_eq!(json["coordination_rework_coverage"]["status"], "partial");
    }

    #[test]
    fn stewardship_scorecard_reports_complete_cost_proxy_coverage_without_failures() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        insert_scorecard_sample(&store, "shipyard", 41, "success", 60_000, 1_000, true);
        insert_scorecard_sample(&store, "shipyard", 42, "success", 90_000, 2_000, false);

        let scorecard = store
            .stewardship_scorecard("shipyard", 2)
            .expect("scorecard");

        assert_eq!(scorecard.failed_jobs, 0);
        // No failed or cancelled attempt means the 0-minute proxies are
        // complete measurements, not missing ones.
        assert_eq!(scorecard.wasted_compute_coverage.status, "available");
        assert_eq!(scorecard.rework_compute_coverage.status, "available");
        assert_eq!(scorecard.coordination_coverage.status, "available");
        assert_eq!(scorecard.coordination_rework_coverage.status, "available");
        assert!(
            scorecard
                .rework_compute_coverage
                .reason
                .contains("no failed attempts"),
            "{}",
            scorecard.rework_compute_coverage.reason
        );
    }

    #[test]
    fn stewardship_scorecard_keeps_cost_proxy_coverage_unavailable_without_samples() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");

        let scorecard = store
            .stewardship_scorecard("shipyard", 2)
            .expect("scorecard");

        assert_eq!(scorecard.job_samples, 0);
        assert_eq!(scorecard.wasted_compute_coverage.status, "unavailable");
        assert_eq!(scorecard.rework_compute_coverage.status, "unavailable");
        assert_eq!(scorecard.coordination_coverage.status, "unavailable");
        assert_eq!(scorecard.coordination_rework_coverage.status, "unavailable");
    }

    #[test]
    fn stewardship_scorecard_compares_offset_timestamps_chronologically() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        let within_window = Utc::now() - Duration::hours(23);
        let pacific = chrono::FixedOffset::west_opt(7 * 60 * 60).expect("fixed offset");
        insert_scorecard_sample_at(
            &store,
            "shipyard",
            41,
            "success",
            60_000,
            1_000,
            true,
            within_window.with_timezone(&pacific).to_rfc3339(),
        );

        let scorecard = store
            .stewardship_scorecard("shipyard", 1)
            .expect("scorecard");

        assert_eq!(scorecard.job_samples, 1);
        assert_eq!(scorecard.cache_samples, 1);
    }

    #[test]
    fn stewardship_scorecard_rejects_ambiguous_scope() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");

        assert!(store.stewardship_scorecard("", 14).is_err());
        assert!(store.stewardship_scorecard("shipyard", 0).is_err());
        assert!(store.stewardship_scorecard("shipyard", -1).is_err());
        assert!(store.stewardship_scorecard("shipyard", i64::MAX).is_err());
    }

    #[test]
    fn stewardship_scorecard_marks_incomplete_pr_identity_coverage() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        insert_scorecard_sample(&store, "shipyard", 41, "success", 60_000, 1_000, true);
        insert_scorecard_sample(&store, "shipyard", 42, "success", 60_000, 1_000, true);
        let conn = store.connect().expect("metrics connection");
        conn.execute("UPDATE runs SET pr = NULL WHERE pr = 42", [])
            .expect("remove one PR identity");

        let scorecard = store
            .stewardship_scorecard("shipyard", 2)
            .expect("scorecard");

        assert_eq!(scorecard.distinct_pull_requests, 1);
        assert_eq!(scorecard.pull_request_throughput.status, "partial");
        assert!(
            scorecard
                .pull_request_throughput
                .reason
                .starts_with("1 of 2")
        );
    }

    #[test]
    fn github_job_record_preserves_workflow_run_pr_identity() {
        let job = GitHubRunJob {
            id: 7,
            run_id: Some(8),
            run_attempt: Some(1),
            name: "Build".to_owned(),
            status: Some("completed".to_owned()),
            conclusion: Some("success".to_owned()),
            runner_name: None,
            runner_group_name: None,
            labels: None,
            created_at: Some("2026-09-01T11:59:30Z".to_owned()),
            started_at: Some("2026-09-01T12:00:00Z".to_owned()),
            completed_at: Some("2026-09-01T12:01:00Z".to_owned()),
            head_sha: None,
        };

        let record = github_job_to_record(
            "danielraffel/Shipyard",
            Some("build.yml"),
            "Shipyard",
            Some(538),
            &job,
        );

        assert_eq!(record.pr, Some(538));
        assert_eq!(
            record.queued_at,
            Some(
                DateTime::parse_from_rfc3339("2026-09-01T11:59:30Z")
                    .unwrap()
                    .with_timezone(&Utc),
            )
        );
    }

    #[test]
    fn github_job_queue_timing_is_persisted_only_from_authoritative_timestamps() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        let job = GitHubRunJob {
            id: 9,
            run_id: Some(10),
            run_attempt: Some(1),
            name: "Build".to_owned(),
            status: Some("completed".to_owned()),
            conclusion: Some("success".to_owned()),
            runner_name: None,
            runner_group_name: None,
            labels: None,
            created_at: Some("2026-09-01T11:59:30Z".to_owned()),
            started_at: Some("2026-09-01T12:00:00Z".to_owned()),
            completed_at: Some("2026-09-01T12:01:00Z".to_owned()),
            head_sha: None,
        };
        let record = github_job_to_record("owner/repo", None, "repo", None, &job);
        store.record(&record).expect("record");
        let conn = store.connect().expect("connection");
        let (queued_at, queue_ms): (String, i64) = conn
            .query_row("SELECT queued_at, queue_ms FROM jobs", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("queue timing");
        assert_eq!(queued_at, "2026-09-01T11:59:30+00:00");
        assert_eq!(queue_ms, 30_000);
    }

    #[test]
    fn duplicate_external_job_refreshes_terminal_state_and_pr_identity() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        let external_id = Some("github:8/7/1".to_owned());
        let first_id = store
            .record(&MetricRecordInput {
                project: "placeholder".to_owned(),
                job: "Build".to_owned(),
                provider: Some("github-hosted".to_owned()),
                status: "in_progress".to_owned(),
                external_id: external_id.clone(),
                ..MetricRecordInput::default()
            })
            .expect("initial job");
        let refreshed_id = store
            .record_terminal_observation(&MetricRecordInput {
                project: "shipyard".to_owned(),
                repo: Some("danielraffel/Shipyard".to_owned()),
                pr: Some(538),
                job: "Build".to_owned(),
                provider: Some("github-hosted".to_owned()),
                runner: Some("mac-runner".to_owned()),
                host: Some("mac-runner".to_owned()),
                step: Some("github_job".to_owned()),
                duration_ms: 60_000,
                status: "success".to_owned(),
                external_id,
                queued_at: Some(
                    DateTime::parse_from_rfc3339("2026-09-01T11:59:30Z")
                        .unwrap()
                        .with_timezone(&Utc),
                ),
                started_at: Some(
                    DateTime::parse_from_rfc3339("2026-09-01T12:00:00Z")
                        .unwrap()
                        .with_timezone(&Utc),
                ),
                completed_at: Some(Utc::now()),
                ..MetricRecordInput::default()
            })
            .expect("refreshed job");

        assert_eq!(refreshed_id, first_id);
        let scorecard = store
            .stewardship_scorecard("shipyard", 1)
            .expect("scorecard");
        assert_eq!(scorecard.job_samples, 1);
        assert_eq!(scorecard.successful_jobs, 1);
        assert_eq!(scorecard.distinct_pull_requests, 1);
        assert_eq!(scorecard.pull_request_throughput.status, "available");
        let conn = store.connect().expect("metrics connection");
        let machine: String = conn
            .query_row(
                "SELECT machine.name FROM jobs job JOIN machines machine ON machine.id = job.machine_id WHERE job.id = ?1",
                params![refreshed_id],
                |row| row.get(0),
            )
            .expect("refreshed machine");
        assert_eq!(machine, "mac-runner");
        let queue_ms: i64 = conn
            .query_row(
                "SELECT queue_ms FROM jobs WHERE id = ?1",
                params![refreshed_id],
                |row| row.get(0),
            )
            .expect("refreshed queue timing");
        assert_eq!(queue_ms, 30_000);
        let step: (String, String, i64) = conn
            .query_row(
                "SELECT step, status, duration_ms FROM steps WHERE job_id = ?1",
                params![refreshed_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("refreshed step");
        assert_eq!(
            step,
            ("github_job".to_owned(), "success".to_owned(), 60_000)
        );
    }

    #[test]
    fn ordinary_duplicate_record_does_not_rewrite_terminal_history() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        let external_id = Some("github:8/7/1".to_owned());
        let completed_at = Utc::now() - Duration::days(30);
        let first_id = store
            .record(&MetricRecordInput {
                project: "shipyard".to_owned(),
                job: "Build".to_owned(),
                provider: Some("github-hosted".to_owned()),
                duration_ms: 60_000,
                status: "success".to_owned(),
                external_id: external_id.clone(),
                completed_at: Some(completed_at),
                ..MetricRecordInput::default()
            })
            .expect("initial job");
        let duplicate_id = store
            .record(&MetricRecordInput {
                project: "shipyard".to_owned(),
                job: "Build".to_owned(),
                provider: Some("github-hosted".to_owned()),
                status: "in_progress".to_owned(),
                external_id,
                ..MetricRecordInput::default()
            })
            .expect("duplicate job");

        assert_eq!(duplicate_id, first_id);
        assert_eq!(
            store
                .stewardship_scorecard("shipyard", 1)
                .expect("scorecard")
                .job_samples,
            0
        );
    }

    #[test]
    fn scorecard_marks_worker_minutes_partial_when_a_duration_is_unmeasured() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        store
            .record_terminal_observation(&MetricRecordInput {
                project: "shipyard".to_owned(),
                repo: Some("danielraffel/Shipyard".to_owned()),
                pr: Some(538),
                job: "Conditional job".to_owned(),
                provider: Some("github-hosted".to_owned()),
                step: Some("github_job".to_owned()),
                status: "skipped".to_owned(),
                completed_at: Some(Utc::now()),
                external_id: Some("github:8/9/1".to_owned()),
                ..MetricRecordInput::default()
            })
            .expect("terminal job");
        insert_scorecard_sample(&store, "shipyard", 539, "success", 60_000, 1_000, true);

        let scorecard = store
            .stewardship_scorecard("shipyard", 1)
            .expect("scorecard");

        assert_eq!(scorecard.job_samples, 2);
        assert_eq!(scorecard.other_jobs, 1);
        assert!((scorecard.worker_minutes - 1.0).abs() < f64::EPSILON);
        assert_eq!(scorecard.duration_samples, 1);
        assert_eq!(scorecard.duration_p50_ms, Some(60_000));
        assert_eq!(scorecard.worker_minutes_coverage.status, "partial");
    }

    #[test]
    fn stewardship_scorecard_scopes_pr_identity_by_repository() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        insert_scorecard_sample(&store, "shipyard", 42, "success", 60_000, 1_000, true);
        insert_scorecard_sample(&store, "shipyard", 42, "success", 60_000, 1_000, true);
        let conn = store.connect().expect("metrics connection");
        conn.execute(
            "UPDATE runs SET repo = 'another/repo' WHERE id = (SELECT MAX(id) FROM runs)",
            [],
        )
        .expect("change second repository");

        let scorecard = store
            .stewardship_scorecard("shipyard", 1)
            .expect("scorecard");

        assert_eq!(scorecard.distinct_pull_requests, 2);
        assert_eq!(scorecard.pull_request_throughput.status, "available");
    }

    #[test]
    fn stewardship_scorecard_worker_minutes_cannot_overflow_i64() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        insert_scorecard_sample(&store, "shipyard", 41, "success", i64::MAX, 1_000, true);
        insert_scorecard_sample(&store, "shipyard", 42, "success", i64::MAX, 1_000, true);

        let scorecard = store
            .stewardship_scorecard("shipyard", 1)
            .expect("scorecard");

        assert!(scorecard.worker_minutes.is_finite());
        assert!(scorecard.worker_minutes > worker_minutes(&[i64::MAX]));
    }

    #[test]
    fn best_effort_shadow_write_drops_busy_sqlite_without_waiting() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = MetricsStore::open(temp.path()).expect("store");
        let lock = Connection::open(store.path()).expect("lock connection");
        lock.execute_batch("BEGIN EXCLUSIVE")
            .expect("exclusive lock");
        let input = RepeatedWorkShadowInput {
            kind: RepeatedWorkKind::DuplicateExactHeadConfig,
            branch: "main".to_owned(),
            sha: "head".to_owned(),
            target_config: "{}".to_owned(),
            mode: "full".to_owned(),
            job_id: "new".to_owned(),
            superseded_job_id: "old".to_owned(),
            superseded_sha: "head".to_owned(),
        };

        let started = Instant::now();
        assert!(
            !MetricsStore::record_repeated_work_shadow_best_effort(temp.path(), &input,)
                .expect("busy shadow write should be classified as dropped")
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        lock.execute_batch("ROLLBACK").expect("release lock");
    }

    #[test]
    fn terminal_batch_rolls_back_when_later_identity_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let base = MetricRecordInput {
            project: "shipyard".to_owned(),
            job: "macos".to_owned(),
            provider: Some("github-hosted".to_owned()),
            external_id: Some("github:9/1/1".to_owned()),
            status: "success".to_owned(),
            duration_ms: 1,
            completed_at: Some(Utc::now()),
            event: Some("pull_request".to_owned()),
            run_attempt: Some(1),
            provider_run_id: Some(9),
            head_sha: Some("head".to_owned()),
            ..Default::default()
        };
        store.record_terminal_observation(&base).unwrap();
        let mut unknown = base.clone();
        unknown.external_id = Some("github:9/3/unknown".to_owned());
        store.record_terminal_observation(&unknown).unwrap();
        let mut fresh = base.clone();
        fresh.external_id = Some("github:9/2/1".to_owned());
        let mut conflict = base.clone();
        conflict.external_id = Some("github:9/3/2".to_owned());
        conflict.event = Some("merge_group".to_owned());
        assert!(
            store
                .record_terminal_observations(&[fresh, conflict])
                .is_err()
        );
        let conn = Connection::open(store.path()).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM jobs", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        let event: String = conn
            .query_row(
                "SELECT event FROM runs WHERE provider_run_id = 9 ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(event, "pull_request");
    }

    #[test]
    fn repeated_work_cost_rejects_nonpositive_windows() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        for since_days in [0, -1] {
            for limit in [0, 100] {
                let error = store.repeated_work_cost(limit, since_days).unwrap_err();
                assert_eq!(
                    error.to_string(),
                    "repeated-work baseline window must be positive"
                );
            }
        }
        let valid = store.repeated_work_cost(100, 1).unwrap();
        assert_eq!(valid.observations, 0);
        assert_eq!(valid.duration_ms, None);
    }

    #[test]
    fn repeated_work_cost_only_joins_case_sensitive_queue_ids_without_separators() {
        // Matching clean timing rows make each rejection exercise the ID guard,
        // rather than pass because timing was absent.
        for (id, joins) in [
            ("sy-a-b", true),
            ("sy-a/b", false),
            ("sy-a\\b", false),
            ("SY-a-b", false),
            ("Sy-a-b", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = MetricsStore::open(dir.path()).unwrap();
            store
                .record_queue_terminal(
                    QUEUE_AUTHORITY_TOKEN,
                    &QueueTerminalTiming {
                        queue_job_id: id.into(),
                        queue_identity: format!("identity-{id}"),
                        disposition: "clean".into(),
                        started_at: Some(Utc::now()),
                        completed_at: Some(Utc::now()),
                        total_ms: Some(99),
                    },
                )
                .unwrap();
            store
                .record_repeated_work_shadow(&RepeatedWorkShadowInput {
                    kind: RepeatedWorkKind::SupersededExactHead,
                    branch: "main".into(),
                    sha: "head".into(),
                    target_config: "cfg".into(),
                    mode: "normal".into(),
                    job_id: "sy-survivor".into(),
                    superseded_job_id: id.into(),
                    superseded_sha: "old".into(),
                })
                .unwrap();
            let summary = store.repeated_work_cost(100, 14).unwrap();
            assert_eq!(summary.observations, 1, "{id}");
            assert_eq!(summary.shadow_rows, 1, "{id}");
            assert_eq!(summary.distinct_superseded_jobs, 1, "{id}");
            assert_eq!(summary.joined_durations, usize::from(joins), "{id}");
            assert_eq!(summary.matched_clean, usize::from(joins), "{id}");
            assert_eq!(summary.unknown_durations, usize::from(!joins), "{id}");
            assert_eq!(summary.unmatched, usize::from(!joins), "{id}");
            assert_eq!(summary.duration_ms, joins.then_some(99), "{id}");
            assert_eq!(summary.timing_basis, "superseded_queue_job_runtime");
            assert!(summary.final_attempt_only);
        }
    }

    #[test]
    fn repeated_work_cost_keeps_all_unlinked_ids_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        for (kind, id) in [
            (RepeatedWorkKind::SupersededExactHead, "sy-abc"),
            (RepeatedWorkKind::DuplicateExactHeadConfig, "42"),
        ] {
            let input = RepeatedWorkShadowInput {
                kind,
                branch: "main".into(),
                sha: "sha".into(),
                target_config: "cfg".into(),
                mode: "normal".into(),
                job_id: "sy-survivor".into(),
                superseded_job_id: id.into(),
                superseded_sha: "oldsha".into(),
            };
            store.record_repeated_work_shadow(&input).unwrap();
        }
        let conn = Connection::open(store.path()).unwrap();
        conn.execute("INSERT INTO repeated_work_shadow (observed_at,kind,branch,sha,target_config,mode,job_id,superseded_job_id,superseded_sha) VALUES ('now','future_kind','main','sha','cfg','normal','7','old','oldsha')", []).unwrap();
        store
            .record_queue_terminal(
                QUEUE_AUTHORITY_TOKEN,
                &QueueTerminalTiming {
                    queue_job_id: "42".into(),
                    queue_identity: "numeric-test".into(),
                    disposition: "clean".into(),
                    started_at: Some(Utc::now()),
                    completed_at: Some(Utc::now()),
                    total_ms: Some(99),
                },
            )
            .unwrap();
        let summary = store.repeated_work_cost(100, 14).unwrap();
        assert_eq!(summary.duration_ms, None);
        assert_eq!(summary.joined_durations, 0);
        assert_eq!(summary.unknown_durations, 3);
        assert_eq!(summary.superseded_exact_head, 1);
        assert_eq!(summary.duplicate_exact_head_config, 1);
        assert_eq!(store.repeated_work_cost(0, 14).unwrap().observations, 0);
        assert_eq!(
            serde_json::to_value(summary).unwrap()["duration_ms"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn terminal_batch_rolls_back_when_sql_fails_after_first_write() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let base = MetricRecordInput {
            project: "shipyard".to_owned(),
            job: "macos".to_owned(),
            provider: Some("github".to_owned()),
            external_id: Some("github:11/1/1".to_owned()),
            status: "success".to_owned(),
            duration_ms: 10,
            completed_at: Some(Utc::now()),
            event: Some("pull_request".to_owned()),
            run_attempt: Some(1),
            provider_run_id: Some(11),
            head_sha: Some("original-head".to_owned()),
            ..Default::default()
        };
        store.record_terminal_observation(&base).unwrap();

        // Force the second insert to fail after the first batch item has
        // already written its run/job/step rows. This exercises the actual
        // SQLite transaction boundary rather than only prevalidation errors.
        let conn = Connection::open(store.path()).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_metrics_batch_after_first_write
             BEFORE INSERT ON jobs
             WHEN NEW.job = 'trigger-sql-failure'
             BEGIN
               SELECT RAISE(ABORT, 'injected metrics write failure');
             END;",
        )
        .unwrap();

        let mut first = base.clone();
        first.external_id = Some("github:11/2/1".to_owned());
        first.job = "linux".to_owned();
        first.head_sha = Some("new-head".to_owned());
        let mut second = base.clone();
        second.external_id = Some("github:11/3/1".to_owned());
        second.job = "trigger-sql-failure".to_owned();
        second.head_sha = Some("failed-head".to_owned());

        let error = store
            .record_terminal_observations(&[first, second])
            .expect_err("the trigger must abort the second write");
        assert!(
            error.to_string().contains("injected metrics write failure"),
            "unexpected injected failure: {error}"
        );

        let conn = Connection::open(store.path()).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM jobs", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1,
            "the first batch row must be rolled back"
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM runs", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1,
            "the first batch run must be rolled back"
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM steps", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1,
            "the first batch step must be rolled back"
        );
        let (external_id, head_sha): (String, String) = conn
            .query_row(
                "SELECT jobs.external_id, runs.head_sha
                 FROM jobs JOIN runs ON runs.id = jobs.run_id
                 WHERE jobs.external_id = 'github:11/1/1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(external_id, "github:11/1/1");
        assert_eq!(head_sha, "original-head");
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM jobs WHERE external_id IN ('github:11/2/1', 'github:11/3/1')",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
            0,
            "neither new row may survive the failed batch"
        );
    }
    #[test]
    fn superseded_timing_counts_distinct_and_excluded_rows_in_window() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let mk = |id: &str, d: &str, ms| QueueTerminalTiming {
            queue_job_id: id.into(),
            queue_identity: format!("i-{id}"),
            disposition: d.into(),
            started_at: Some(Utc::now()),
            completed_at: Some(Utc::now()),
            total_ms: ms,
        };
        store
            .record_queue_terminal(QUEUE_AUTHORITY_TOKEN, &mk("sy-clean", "clean", Some(10)))
            .unwrap();
        store
            .record_queue_terminal(
                QUEUE_AUTHORITY_TOKEN,
                &mk("sy-uncertain", "uncertain", Some(20)),
            )
            .unwrap();
        store
            .record_queue_terminal(
                QUEUE_AUTHORITY_TOKEN,
                &mk("sy-cancel", "cancelled_mid_run", Some(30)),
            )
            .unwrap();
        for (index, id) in [
            "sy-clean",
            "sy-clean",
            "sy-uncertain",
            "sy-cancel",
            "sy-missing",
        ]
        .into_iter()
        .enumerate()
        {
            store
                .record_repeated_work_shadow(&RepeatedWorkShadowInput {
                    kind: RepeatedWorkKind::SupersededExactHead,
                    branch: "b".into(),
                    sha: "s".into(),
                    target_config: "t".into(),
                    mode: "m".into(),
                    job_id: "sy-survivor".into(),
                    superseded_job_id: id.into(),
                    superseded_sha: "o".into(),
                })
                .unwrap();
            if index == 4 {
                let conn = Connection::open(store.path()).unwrap();
                conn.execute(
                    "UPDATE repeated_work_shadow SET observed_at='2000-01-01T00:00:00Z' WHERE id=(SELECT max(id) FROM repeated_work_shadow)",
                    [],
                )
                .unwrap();
            }
        }
        let r = store.repeated_work_superseded_timing(100, 14).unwrap();
        assert_eq!(r.shadow_rows, 4);
        assert_eq!(r.distinct_superseded_jobs, 3);
        assert_eq!(r.matched_clean, 1);
        assert_eq!(r.superseded_runtime_ms, Some(10));
        assert_eq!(r.excluded_uncertain, 1);
        assert_eq!(r.excluded_cancelled, 1);
        assert_eq!(r.unmatched, 0);
        let cost = store.repeated_work_cost(100, 14).unwrap();
        assert_eq!(cost.observations, 4);
        assert_eq!(cost.shadow_rows, 4);
        assert_eq!(cost.distinct_superseded_jobs, 3);
        assert_eq!(cost.joined_durations, 1);
        assert_eq!(cost.unknown_durations, 2);
        assert_eq!(cost.duration_ms, Some(10));
        assert_eq!(cost.excluded_uncertain, 1);
        assert_eq!(cost.excluded_cancelled, 1);
        assert_eq!(cost.unmatched, 0);
    }
    #[test]
    fn queue_timing_contract_rejects_identity_and_downgrades() {
        let d = tempfile::tempdir().unwrap();
        let st = MetricsStore::open(d.path()).unwrap();
        let mk = |id: &str, ident: &str, disp: &str, ms: Option<i64>| QueueTerminalTiming {
            queue_job_id: id.into(),
            queue_identity: ident.into(),
            disposition: disp.into(),
            started_at: None,
            completed_at: None,
            total_ms: ms,
        };
        st.record_queue_terminal(QUEUE_AUTHORITY_TOKEN, &mk("x", "a", "clean", Some(9)))
            .unwrap();
        st.record_queue_terminal(QUEUE_AUTHORITY_TOKEN, &mk("x", "a", "clean", Some(4)))
            .unwrap();
        assert_eq!(
            st.read_queue_timing("x").unwrap().unwrap().total_ms,
            Some(9)
        );
        st.record_queue_terminal(QUEUE_AUTHORITY_TOKEN, &mk("x", "a", "uncertain", Some(1)))
            .unwrap();
        st.record_queue_terminal(QUEUE_AUTHORITY_TOKEN, &mk("x", "a", "clean", Some(2)))
            .unwrap();
        assert_eq!(
            st.read_queue_timing("x")
                .unwrap()
                .unwrap()
                .queue_disposition,
            "uncertain"
        );
        assert_eq!(
            st.read_queue_timing("x").unwrap().unwrap().total_ms,
            None,
            "non-clean terminal rows must never retain a duration"
        );
        assert!(
            st.record_queue_terminal(QUEUE_AUTHORITY_TOKEN, &mk("x", "b", "clean", Some(2)))
                .is_err()
        );
    }

    fn retention_shadow(conn: &Connection, timestamp: &str, superseded: &str) {
        conn.execute(
            "INSERT INTO repeated_work_shadow
             (observed_at, kind, branch, sha, target_config, mode, job_id,
              superseded_job_id, superseded_sha)
             VALUES (?1, 'superseded_exact_head', 'main', 'new', 'cfg', 'normal',
                     'sy-new', ?2, 'old')",
            params![timestamp, superseded],
        )
        .unwrap();
    }

    fn retention_timing(conn: &Connection, id: &str, timestamp: &str, disposition: &str) {
        conn.execute(
            "INSERT INTO queue_timing
             (queue_job_id, queue_identity, disposition, recorded_at, total_ms)
             VALUES (?1, 'identity', ?2, ?3, ?4)",
            params![
                id,
                disposition,
                timestamp,
                (disposition == "clean").then_some(10)
            ],
        )
        .unwrap();
    }

    #[test]
    fn metrics_retention_prunes_observations_across_batches_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let conn = store.connect().unwrap();
        for i in 0..501 {
            let id = format!("sy-old-{i}");
            retention_shadow(&conn, "2000-01-01T00:00:00Z", &id);
            retention_timing(
                &conn,
                &id,
                "2000-01-01T00:00:00Z",
                ["clean", "cancelled_mid_run", "uncertain"][i % 3],
            );
        }
        retention_shadow(&conn, &Utc::now().to_rfc3339(), "sy-fresh");
        retention_timing(&conn, "sy-fresh", &Utc::now().to_rfc3339(), "clean");
        retention_timing(
            &conn,
            "sy-fresh-unreferenced",
            &Utc::now().to_rfc3339(),
            "uncertain",
        );
        assert_eq!(store.prune_older_than(90).unwrap(), 1002);
        assert_eq!(store.repeated_work_shadow(1000).unwrap().len(), 1);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM queue_timing", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(store.prune_older_than(90).unwrap(), 0);
    }

    #[test]
    fn metrics_retention_preserves_recent_shadow_timing_join_until_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let conn = store.connect().unwrap();
        retention_timing(&conn, "sy-old", "2000-01-01T00:00:00Z", "clean");
        retention_shadow(&conn, &Utc::now().to_rfc3339(), "sy-old");
        let before = store.repeated_work_superseded_timing(10, 90).unwrap();
        assert_eq!(before.matched_clean, 1);
        assert_eq!(before.superseded_runtime_ms, Some(10));
        assert_eq!(store.prune_older_than(90).unwrap(), 0);
        assert_eq!(
            store.repeated_work_superseded_timing(10, 90).unwrap(),
            before
        );
        conn.execute(
            "UPDATE repeated_work_shadow SET observed_at='2000-01-01T00:00:00Z'",
            [],
        )
        .unwrap();
        assert_eq!(store.prune_older_than(90).unwrap(), 2);
        assert_eq!(store.prune_older_than(90).unwrap(), 0);
    }

    #[test]
    fn metrics_retention_preserves_malformed_dates_and_compares_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let conn = store.connect().unwrap();
        let cutoff = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        for timestamp in ["invalid", "2000", "2000-02-30T00:00:00Z"] {
            retention_shadow(&conn, timestamp, "sy-protected");
            retention_timing(&conn, timestamp, timestamp, "uncertain");
        }
        retention_timing(&conn, "sy-protected", "2000-01-01T00:00:00Z", "clean");
        for (id, timestamp) in [
            ("sy-equal", "2025-12-31T19:00:00-05:00"),
            ("sy-future", "2025-12-31T23:00:00-02:00"),
            ("sy-expired", "2026-01-01T01:00:00+02:00"),
        ] {
            retention_shadow(&conn, timestamp, id);
            retention_timing(&conn, id, timestamp, "clean");
        }
        assert_eq!(store.prune_queue_observations(cutoff).unwrap(), 2);
        assert_eq!(store.repeated_work_shadow(20).unwrap().len(), 5);
        for id in [
            "sy-equal",
            "sy-future",
            "sy-protected",
            "invalid",
            "2000",
            "2000-02-30T00:00:00Z",
        ] {
            assert!(store.read_queue_timing(id).unwrap().is_some(), "{id}");
        }
        assert_eq!(store.prune_queue_observations(cutoff).unwrap(), 0);
    }

    #[test]
    fn metrics_retention_migrates_shadow_only_store() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("metrics")).unwrap();
        let conn = Connection::open(dir.path().join("metrics/metrics.db")).unwrap();
        migrate_repeated_work_shadow(&conn).unwrap();
        retention_shadow(&conn, "2000-01-01T00:00:00Z", "sy-old");
        for reopen in [false, true] {
            if reopen {
                MetricsStore::open(dir.path()).unwrap();
            }
            assert_eq!(
                conn.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index'
                     AND name='repeated_work_shadow_superseded_job'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
                1
            );
        }
        let store = MetricsStore::open(dir.path()).unwrap();
        assert_eq!(store.prune_older_than(90).unwrap(), 1);
    }

    #[test]
    fn metrics_retention_disabled_or_extreme_window_does_not_delete() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        retention_shadow(&store.connect().unwrap(), "2000-01-01T00:00:00Z", "sy-old");
        assert_eq!(store.prune_older_than(0).unwrap(), 0);
        assert_eq!(store.prune_older_than(-1).unwrap(), 0);
        assert!(store.prune_older_than(i64::MAX).is_err());
        assert_eq!(store.repeated_work_shadow(10).unwrap().len(), 1);
    }

    #[test]
    fn retention_indexes_are_idempotent_and_drive_cleanup_plans() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let expected = [
            "metrics_jobs_run_id",
            "metrics_runs_retention",
            "metrics_steps_job_id",
        ];
        let index_names = |store: &MetricsStore| {
            let conn = store.connect().unwrap();
            let mut statement = conn
                .prepare(
                    "SELECT name FROM sqlite_master
                     WHERE type = 'index' AND name LIKE 'metrics_%'
                     ORDER BY name",
                )
                .unwrap();
            statement
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(index_names(&store), expected);

        {
            let conn = store.connect().unwrap();
            conn.execute("DROP INDEX metrics_runs_retention", [])
                .unwrap();
            conn.execute("DROP INDEX metrics_jobs_run_id", []).unwrap();
            conn.execute("DROP INDEX metrics_steps_job_id", []).unwrap();
        }
        store.migrate().unwrap();
        assert_eq!(index_names(&store), expected);

        let mut conn = store.connect().unwrap();
        let transaction = conn.transaction().unwrap();
        for id in 1..=4_000_i64 {
            let timestamp = if id <= 2_000 {
                "2020-01-01T00:00:00Z"
            } else {
                "2030-01-01T00:00:00Z"
            };
            transaction
                .execute(
                    "INSERT INTO runs (id, ts, project, status)
                     VALUES (?1, ?2, 'pulp', 'success')",
                    params![id, timestamp],
                )
                .unwrap();
            transaction
                .execute(
                    "INSERT INTO jobs (id, run_id, job, status)
                     VALUES (?1, ?1, 'job', 'success')",
                    params![id],
                )
                .unwrap();
            transaction
                .execute(
                    "INSERT INTO steps (id, job_id, step, duration_ms, status)
                     VALUES (?1, ?1, 'build', 1, 'success')",
                    params![id],
                )
                .unwrap();
        }
        transaction.commit().unwrap();

        let plan_detail = |query: &str, parameter: &str| {
            conn.query_row(&format!("EXPLAIN QUERY PLAN {query}"), [parameter], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
        };
        let runs_plan = plan_detail(
            "SELECT id FROM runs WHERE ts < ?1 ORDER BY ts, id LIMIT 250",
            "2025-01-01T00:00:00Z",
        );
        let jobs_plan = plan_detail("SELECT id FROM jobs WHERE run_id = ?1", "1");
        let steps_plan = plan_detail("SELECT id FROM steps WHERE job_id = ?1", "1");
        assert!(
            runs_plan.contains("SEARCH runs USING COVERING INDEX metrics_runs_retention"),
            "unexpected runs plan: {runs_plan}"
        );
        assert!(
            jobs_plan.contains("SEARCH jobs USING COVERING INDEX metrics_jobs_run_id"),
            "unexpected jobs plan: {jobs_plan}"
        );
        assert!(
            steps_plan.contains("SEARCH steps USING COVERING INDEX metrics_steps_job_id"),
            "unexpected steps plan: {steps_plan}"
        );
    }

    #[test]
    fn metrics_retention_prunes_raw_samples_but_keeps_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let old = Utc::now() - Duration::days(120);
        let mut receipt = test_receipt("retained", "o/pulp", "pulp", 42, 'a');
        receipt.merged_at = old;
        store
            .import_merge_receipts(std::slice::from_ref(&receipt))
            .unwrap();
        let ships = crate::ship_state::ShipStateStore::new(dir.path().join("ship")).unwrap();
        let mut open =
            crate::ship_state::ShipState::new(43, "o/pulp", "feature", "main", "head", "policy");
        open.updated_at = old;
        ships.save(&open).unwrap();
        let mut queue = crate::queue::Queue::new(dir.path()).unwrap();
        let mut pending = crate::job::Job::create(
            "head",
            "feature",
            vec!["test".into()],
            crate::job::ValidationMode::Full,
            crate::job::Priority::Normal,
        );
        pending.created_at = old;
        queue.enqueue(pending.clone()).unwrap();
        let recovery = dir.path().join("queue/recovery/retained.json");
        fs::create_dir_all(recovery.parent().unwrap()).unwrap();
        let recovery_bytes = b"opaque recovery authority must remain byte-identical";
        fs::write(&recovery, recovery_bytes).unwrap();
        retention_shadow(&store.connect().unwrap(), "2000-01-01T00:00:00Z", "sy-old");
        store
            .record(&MetricRecordInput {
                project: "pulp".into(),
                job: "old".into(),
                duration_ms: 10,
                status: "success".into(),
                completed_at: Some(old),
                ..MetricRecordInput::default()
            })
            .unwrap();
        assert_eq!(store.prune_older_than(90).unwrap(), 2);
        assert_eq!(
            store.export_merge_receipts("o/pulp").unwrap(),
            vec![receipt]
        );
        assert_eq!(ships.get_scoped("o/pulp", 43).unwrap().updated_at, old);
        assert_eq!(queue.get(&pending.id).unwrap(), Some(pending));
        assert_eq!(fs::read(&recovery).unwrap(), recovery_bytes);
        assert_eq!(store.prune_older_than(90).unwrap(), 0);
        let conn = store.connect().unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM runs", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn metrics_retention_prunes_multiple_batches_and_preserves_live_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let old = Utc::now() - Duration::days(120);
        for pr in 1..=300 {
            insert_scorecard_sample_at(
                &store,
                "pulp",
                pr,
                "success",
                10,
                0,
                false,
                old.to_rfc3339(),
            );
        }
        insert_scorecard_sample(&store, "pulp", 301, "success", 10, 0, false);

        let old_capacity = test_capacity_sample(old, "m3", "verified");
        store
            .import_fleet_capacity(&serde_json::to_string(&old_capacity).unwrap())
            .unwrap();
        let cutoff = Utc::now() - Duration::days(90);
        let overlapping_capacity =
            test_capacity_sample(cutoff - Duration::minutes(1), "m5", "verified");
        store
            .import_fleet_capacity(&serde_json::to_string(&overlapping_capacity).unwrap())
            .unwrap();
        store
            .import_merge_receipts(&[test_receipt(
                "retention-kept",
                "owner/repo",
                "repo",
                301,
                'a',
            )])
            .unwrap();

        assert_eq!(store.prune_older_than(90).unwrap(), 301);
        let conn = store.connect().unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM runs", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM jobs", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM steps", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM fleet_capacity_samples", [], |row| row
                .get::<_, i64>(0),)
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM merge_receipts", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            1
        );
    }

    #[test]
    fn metrics_retention_rejects_period_outside_date_range() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let error = store
            .prune_older_than(100_000_000)
            .expect_err("out-of-range retention must fail closed");
        assert!(error.to_string().contains("outside the timestamp range"));
    }

    #[test]
    fn metrics_retention_prunes_old_fleet_capacity_samples() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let old = Utc::now() - Duration::days(120);
        let sample = test_capacity_sample(old, "m3", "verified");
        store
            .import_fleet_capacity(&serde_json::to_string(&sample).unwrap())
            .unwrap();
        assert_eq!(store.prune_older_than(90).unwrap(), 1);
        let conn = store.connect().unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM fleet_capacity_samples", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn metrics_retention_prunes_capacity_samples_in_bounded_batches() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        let old = Utc::now() - Duration::days(120);
        let records = (0..501)
            .map(|index| {
                serde_json::to_string(&test_capacity_sample(
                    old - Duration::seconds(i64::from(index)),
                    &format!("m{index}"),
                    "verified",
                ))
                .unwrap()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(store.import_fleet_capacity(&records).unwrap(), 501);
        assert_eq!(store.prune_older_than(90).unwrap(), 501);
        let conn = store.connect().unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM fleet_capacity_samples", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            0
        );
    }

    #[test]
    fn metrics_retention_keeps_capacity_interval_overlapping_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        let store = MetricsStore::open(dir.path()).unwrap();
        insert_scorecard_sample(&store, "Shipyard", 1, "success", 1000, 0, true);
        let cutoff = Utc::now() - Duration::days(90);
        let sample = test_capacity_sample(cutoff - Duration::minutes(1), "m3", "verified");
        store
            .import_fleet_capacity(&serde_json::to_string(&sample).unwrap())
            .unwrap();
        assert_eq!(store.prune_older_than(90).unwrap(), 0);
        let conn = store.connect().unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM fleet_capacity_samples", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        let scorecard = store.stewardship_scorecard("Shipyard", 90).unwrap();
        assert_eq!(scorecard.fleet_capacity.sample_count, 1);
        assert!(scorecard.fleet_capacity.eligible_slot_hours.is_some());
    }
}
