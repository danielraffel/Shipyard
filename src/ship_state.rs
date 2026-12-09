use std::collections::BTreeMap;
use std::fmt::Display;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use fs2::FileExt;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use crate::evidence::canonical_repository;
use crate::record_identity::is_valid_repository_slug;

/// Schema version for durable ship-state files.
pub const SHIP_STATE_SCHEMA_VERSION: u32 = 2;

/// A single dispatched run tracked as part of an in-flight ship.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DispatchedRun {
    /// Target name associated with the run.
    pub target: String,
    /// Provider or backend label.
    pub provider: String,
    /// Provider-specific run identifier.
    #[serde(deserialize_with = "deserialize_run_id")]
    pub run_id: String,
    /// Latest observed status.
    pub status: String,
    /// Timestamp when the run started.
    pub started_at: DateTime<Utc>,
    /// Timestamp when the run was last updated.
    pub updated_at: DateTime<Utc>,
    /// Attempt number for reruns.
    #[serde(default = "default_attempt")]
    pub attempt: u32,
    /// Optional last heartbeat timestamp for stale-run detection.
    #[serde(default)]
    pub last_heartbeat_at: Option<DateTime<Utc>>,
    /// Optional current phase name.
    #[serde(default)]
    pub phase: Option<String>,
    /// Whether this lane is merge-blocking.
    #[serde(default = "default_true")]
    pub required: bool,
}

impl DispatchedRun {
    /// Convert this run into the JSON shape emitted by the Python CLI.
    #[must_use]
    pub fn to_json_value(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("DispatchedRun must serialize")
    }
}

/// Terminal marker recorded when the daemon's opt-in resume sweep abandons an
/// orphaned in-flight ship-state — its owning ship worker died and never wrote a
/// verdict, so the state would otherwise block the wait/auto-merge path forever.
/// Setting it makes the state terminally failed (never merged); the PR must be
/// re-shipped by hand. Surfaced by `ship-state list` and a daemon IPC event.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AbandonRecord {
    /// Human-readable reason the state was abandoned.
    pub reason: String,
    /// The orphan-evidence class that justified abandonment (e.g. `queue_stale`).
    pub evidence: String,
    /// Minutes the state had been idle (`updated_at` age) when abandoned.
    pub stalled_minutes: i64,
    /// The dead owning queue job's id, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// When the abandonment was recorded.
    pub abandoned_at: DateTime<Utc>,
}

/// Durable ownership claim held by a reviewer for one exact ship head.
///
/// The epoch is monotonic within a ship-state record. A reviewer that loses
/// the claim (or whose deadline expires) cannot publish a late verdict by
/// reusing an older epoch, even when the PR head itself has not changed.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReviewerClaim {
    /// Exact PR head this reviewer inspected.
    pub head_sha: String,
    /// Monotonic claim epoch within the ship-state record.
    pub epoch: u64,
    /// Stable reviewer identity.
    pub reviewer: String,
    /// Time at which the claim was acquired.
    pub claimed_at: DateTime<Utc>,
    /// Exclusive deadline for accepting a verdict from this claim.
    pub deadline_at: DateTime<Utc>,
}

impl ReviewerClaim {
    /// Return the deterministic external identity for this handoff.
    ///
    /// A restarted dispatcher uses this key to reconcile an already-created
    /// check run instead of publishing a duplicate. The key includes the
    /// canonical repository, PR, exact head, reviewer, and claim epoch; any
    /// ownership or head change therefore gets a new identity.
    #[must_use]
    pub fn receipt_id(&self, repository: &str, pr: u64) -> String {
        let material = format!(
            "shipyard-reviewer-claim/v1:{}:{pr}:{}:{}:{}",
            canonical_repository(repository),
            self.head_sha,
            self.epoch,
            self.reviewer.trim().to_ascii_lowercase(),
        );
        format!(
            "shipyard-reviewer-claim/v1/{:x}",
            Sha256::digest(material.as_bytes())
        )
    }
}

/// Inputs for an atomic reviewer claim and external receipt publication.
#[derive(Clone, Copy, Debug)]
pub struct ReviewerClaimRequest<'a> {
    /// Repository slug owning the pull request.
    pub repository: &'a str,
    /// Pull request number.
    pub pr: u64,
    /// Exact current pull request head.
    pub head_sha: &'a str,
    /// Stable reviewer identity.
    pub reviewer: &'a str,
    /// Claim acquisition time.
    pub claimed_at: DateTime<Utc>,
    /// Exclusive claim deadline.
    pub deadline_at: DateTime<Utc>,
    /// Trusted current observation time.
    pub now: DateTime<Utc>,
}

/// Stable identity for work initiated by an external agent.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Ord, PartialOrd, Serialize)]
pub struct WorkItemKey {
    /// Canonical owner/repository slug.
    pub repository: String,
    /// Protected base branch.
    pub base: String,
    /// Work category, such as repair or review.
    pub work_kind: String,
    /// Stable PR, release, or task identifier.
    pub external_id: String,
}

/// Fenced owner of a work item. Expiry is a reconciliation signal only;
/// takeover must advance `epoch` while holding the work-item lock.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkItemOwner {
    /// Host currently holding the claim.
    pub host: String,
    /// Independent agent session identifier.
    pub session: String,
    /// Fencing epoch for this claim.
    pub epoch: u64,
    /// Lease expiry; expiry alone never authorizes takeover.
    pub expires_at: DateTime<Utc>,
    /// Capability contract used by the worker.
    pub capability_version: String,
}

/// Context another agent needs to continue without the original filesystem.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkItemCheckpoint {
    /// Work-item generation this checkpoint describes.
    pub generation: u64,
    /// Exact source head or input digest.
    pub head_or_input_digest: String,
    /// Steps completed durably.
    pub completed_steps: Vec<String>,
    /// Next action for a replacement worker.
    pub next_action: String,
    /// Known blockers and dependencies.
    pub blockers: Vec<String>,
    /// Remote commit or artifact receipt, when one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_receipt: Option<String>,
}

/// Minimal durable work record stored beside existing `ShipState` files.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkItem {
    /// Work-item schema revision.
    pub schema_version: u32,
    /// Stable work identity.
    pub key: WorkItemKey,
    /// Generation invalidating stale checkpoints and claims.
    pub generation: u64,
    /// CAS version for serialized updates.
    pub state_version: u64,
    /// Lifecycle state.
    pub state: String,
    /// Protocol revision required by the worker.
    pub protocol_version: String,
    /// Fleet capability revision required by the worker.
    pub capability_version: String,
    /// Idempotency key for external effects.
    pub idempotency_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Current fenced owner, if claimed.
    pub owner: Option<WorkItemOwner>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Last durable continuation context.
    pub checkpoint: Option<WorkItemCheckpoint>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last durable update timestamp.
    pub updated_at: DateTime<Utc>,
}

/// Schema revision for work-item records.
pub const WORK_ITEM_SCHEMA_VERSION: u32 = 1;

/// Durable state for a single in-flight PR ship.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ShipState {
    /// Schema version for this state file.
    #[serde(default = "default_ship_state_schema_version")]
    pub schema_version: u32,
    /// Pull request number.
    pub pr: u64,
    /// Repository slug.
    pub repo: String,
    /// Head branch name.
    pub branch: String,
    /// Base branch name.
    pub base_branch: String,
    /// Recorded head SHA.
    pub head_sha: String,
    /// Merge-policy signature captured at dispatch time.
    #[serde(default)]
    pub policy_signature: String,
    /// Optional PR URL for self-describing state output.
    #[serde(default)]
    pub pr_url: String,
    /// Optional PR title for self-describing state output.
    #[serde(default)]
    pub pr_title: String,
    /// Optional commit subject for self-describing state output.
    #[serde(default)]
    pub commit_subject: String,
    /// Recorded remote runs.
    #[serde(default)]
    pub dispatched_runs: Vec<DispatchedRun>,
    /// Targets explicitly skipped when opening a PR before validation could run.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub deferred_targets: BTreeMap<String, String>,
    /// Snapshot of evidence statuses by target.
    #[serde(default)]
    pub evidence_snapshot: BTreeMap<String, String>,
    /// Attempt number for this PR ship.
    #[serde(default = "default_attempt")]
    pub attempt: u32,
    /// Queue job that owns the current ship attempt.
    ///
    /// Queue-absence recovery requires this exact identity; older state files
    /// without it fail closed instead of adopting a same-head envelope from a
    /// prior attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_job_id: Option<String>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
    /// When Shipyard most recently observed this PR in GitHub's merge queue.
    ///
    /// Persisting this across process restarts is the authority required to
    /// distinguish a recoverable eviction from a PR that was never queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_queue_observed_at: Option<DateTime<Utc>>,
    /// Start of the current native queue admission attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_queue_attempt_started_at: Option<DateTime<Utc>>,
    /// When GitHub accepted the current exact-head enqueue mutation.
    ///
    /// An absent PR after this point but before observed membership is
    /// terminal: Shipyard must not undo a manual dequeue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_queue_enqueue_succeeded_at: Option<DateTime<Utc>>,
    /// Durable marker written before issuing an enqueue mutation.
    ///
    /// A process exit after GitHub accepts the mutation but before the success
    /// marker is saved leaves this set, preventing a later invocation from
    /// treating queue absence as proof that no admission was attempted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_queue_enqueue_started_at: Option<DateTime<Utc>>,
    /// Terminal abandonment marker set by the daemon's opt-in orphan resume
    /// sweep. `None` for a normal in-flight or evidence-terminal state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abandoned: Option<AbandonRecord>,
    /// Monotonic reviewer-claim fence for this PR state.
    #[serde(default)]
    pub reviewer_claim_epoch: u64,
    /// Active reviewer claim, if one currently owns this exact head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_reviewer_claim: Option<ReviewerClaim>,
}

impl ShipState {
    /// Construct a new in-flight ship state.
    #[must_use]
    pub fn new(
        pr: u64,
        repo: impl Into<String>,
        branch: impl Into<String>,
        base_branch: impl Into<String>,
        head_sha: impl Into<String>,
        policy_signature: impl Into<String>,
    ) -> Self {
        let now = Utc::now();
        Self {
            schema_version: SHIP_STATE_SCHEMA_VERSION,
            pr,
            repo: repo.into(),
            branch: branch.into(),
            base_branch: base_branch.into(),
            head_sha: head_sha.into(),
            policy_signature: policy_signature.into(),
            pr_url: String::new(),
            pr_title: String::new(),
            commit_subject: String::new(),
            dispatched_runs: Vec::new(),
            deferred_targets: BTreeMap::new(),
            evidence_snapshot: BTreeMap::new(),
            attempt: default_attempt(),
            source_job_id: None,
            created_at: now,
            updated_at: now,
            merge_queue_observed_at: None,
            merge_queue_attempt_started_at: None,
            merge_queue_enqueue_succeeded_at: None,
            merge_queue_enqueue_started_at: None,
            abandoned: None,
            reviewer_claim_epoch: 0,
            active_reviewer_claim: None,
        }
    }

    /// Whether validation is waiting for an explicit ship invocation.
    #[must_use]
    pub fn is_deferred(&self) -> bool {
        !self.deferred_targets.is_empty()
    }

    /// Whether this state has been terminally abandoned by the resume sweep.
    #[must_use]
    pub fn is_abandoned(&self) -> bool {
        self.abandoned.is_some()
    }

    /// Record a terminal abandonment marker and bump `updated_at`.
    pub fn mark_abandoned(&mut self, record: AbandonRecord) {
        self.abandoned = Some(record);
        self.touch();
    }

    /// Update the `updated_at` timestamp.
    pub fn touch(&mut self) {
        self.updated_at = Utc::now();
    }

    /// Insert or replace a run by `(target, run_id)`.
    pub fn upsert_run(&mut self, run: DispatchedRun) {
        if let Some(existing) = self
            .dispatched_runs
            .iter_mut()
            .find(|existing| existing.target == run.target && existing.run_id == run.run_id)
        {
            *existing = run;
        } else {
            self.dispatched_runs.push(run);
        }
        self.touch();
    }

    /// Return the most recently updated run for a target.
    #[must_use]
    pub fn get_run(&self, target: &str) -> Option<&DispatchedRun> {
        self.dispatched_runs
            .iter()
            .filter(|run| run.target == target)
            .max_by_key(|run| run.updated_at)
    }

    /// Return whether any run already exists for a target.
    #[must_use]
    pub fn has_target(&self, target: &str) -> bool {
        self.dispatched_runs.iter().any(|run| run.target == target)
    }

    /// Append a new run without deduplication.
    pub fn append_run(&mut self, run: DispatchedRun) {
        self.dispatched_runs.push(run);
        self.touch();
    }

    /// Update the saved evidence status for a target.
    pub fn update_evidence(&mut self, target: impl Into<String>, status: impl Into<String>) {
        self.evidence_snapshot.insert(target.into(), status.into());
        self.touch();
    }

    /// Return whether the recorded head SHA differs from the current SHA.
    #[must_use]
    pub fn is_sha_drift(&self, current_sha: &str) -> bool {
        current_sha != self.head_sha
    }

    /// Claim the current exact head for a reviewer.
    ///
    /// Callers must hold the repository-scoped ship-state lock while invoking
    /// this method and persisting the returned state. A claim for another head
    /// or a non-forward deadline is rejected without mutation. An unexpired
    /// active claim remains exclusive; an expired claim is reclaimed with a
    /// new epoch. `now` is the caller's observation time and prevents a
    /// future-dated `claimed_at` from bypassing an unexpired claim.
    pub fn claim_reviewer(
        &mut self,
        head_sha: &str,
        reviewer: impl Into<String>,
        claimed_at: DateTime<Utc>,
        deadline_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Option<ReviewerClaim> {
        if head_sha != self.head_sha || deadline_at <= claimed_at || claimed_at > now {
            return None;
        }
        match self.active_reviewer_claim.as_ref() {
            Some(active)
                if self.schema_version < SHIP_STATE_SCHEMA_VERSION
                    || active.epoch == 0
                    || self.reviewer_claim_epoch != active.epoch
                    || now < active.deadline_at =>
            {
                return None;
            }
            _ => {}
        }
        let epoch = self.reviewer_claim_epoch.checked_add(1)?;
        let claim = ReviewerClaim {
            head_sha: head_sha.to_owned(),
            epoch,
            reviewer: reviewer.into(),
            claimed_at,
            deadline_at,
        };
        self.schema_version = SHIP_STATE_SCHEMA_VERSION;
        self.reviewer_claim_epoch = epoch;
        self.active_reviewer_claim = Some(claim.clone());
        self.touch();
        Some(claim)
    }

    /// Revoke an active reviewer claim when its exact head, epoch, and
    /// reviewer identity match.
    ///
    /// Revocation advances the epoch even though it clears the active claim,
    /// fencing a late verdict from the revoked reviewer.
    pub fn revoke_reviewer_claim(&mut self, head_sha: &str, epoch: u64, reviewer: &str) -> bool {
        if self.schema_version < SHIP_STATE_SCHEMA_VERSION
            || epoch == 0
            || self.reviewer_claim_epoch != epoch
        {
            return false;
        }
        let matches = self.active_reviewer_claim.as_ref().is_some_and(|claim| {
            claim.head_sha == head_sha
                && claim.epoch == epoch
                && claim.reviewer == reviewer
                && self.head_sha == head_sha
        });
        if !matches {
            return false;
        }
        let Some(next_epoch) = self.reviewer_claim_epoch.checked_add(1) else {
            return false;
        };
        self.reviewer_claim_epoch = next_epoch;
        self.active_reviewer_claim = None;
        self.touch();
        true
    }

    /// Fence all reviewer claims when the validation identity changes.
    ///
    /// This is used by explicit head/base adoption. The epoch still advances
    /// when no claim is active so every validation identity gets a distinct
    /// authority generation. Returns `false` only after the monotonic fence is
    /// exhausted, in which case callers must fail closed.
    pub fn fence_reviewer_claim(&mut self) -> bool {
        let Some(next_epoch) = self.reviewer_claim_epoch.checked_add(1) else {
            return false;
        };
        self.schema_version = SHIP_STATE_SCHEMA_VERSION;
        self.reviewer_claim_epoch = next_epoch;
        self.active_reviewer_claim = None;
        self.touch();
        true
    }

    /// Return whether a reviewer claim may still publish a verdict now.
    ///
    /// The claim must name the current exact head, match the active epoch, and
    /// be observed between its acquisition time and exclusive deadline.
    #[must_use]
    pub fn reviewer_claim_is_current(
        &self,
        head_sha: &str,
        epoch: u64,
        reviewer: &str,
        now: DateTime<Utc>,
    ) -> bool {
        if self.schema_version < SHIP_STATE_SCHEMA_VERSION || epoch == 0 {
            return false;
        }
        self.active_reviewer_claim.as_ref().is_some_and(|claim| {
            self.head_sha == head_sha
                && claim.head_sha == head_sha
                && claim.epoch == epoch
                && claim.reviewer == reviewer
                && self.reviewer_claim_epoch == epoch
                && claim.claimed_at <= now
                && now < claim.deadline_at
        })
    }
}

/// Report describing what a prune operation removed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PruneReport {
    /// Deleted active PR numbers.
    pub deleted_active: Vec<u64>,
    /// Deleted archived filenames.
    pub deleted_archived: Vec<String>,
}

impl PruneReport {
    /// Total number of deleted entries.
    #[must_use]
    pub fn total(&self) -> usize {
        self.deleted_active.len() + self.deleted_archived.len()
    }
}

/// Persistent store for active and archived ship-state files.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShipStateStore {
    path: PathBuf,
}

impl ShipStateStore {
    /// Open a state store at the given path.
    pub fn new(path: PathBuf) -> Result<Self, std::io::Error> {
        crate::writer_domain_lease::ensure_protected_dir_all(&path)?;
        crate::writer_domain_lease::ensure_protected_dir_all(&path.join("archive"))?;
        crate::writer_domain_lease::ensure_protected_dir_all(&path.join("scoped"))?;
        Ok(Self { path })
    }

    /// Backing path of the store.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Register an external-agent work item idempotently in the same durable
    /// state root used by ships. This is observation/intent state only; it
    /// does not authorize a GitHub mutation.
    pub fn register_work_item(
        &self,
        key: WorkItemKey,
        protocol_version: impl Into<String>,
        capability_version: impl Into<String>,
        idempotency_key: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<WorkItem, Box<dyn std::error::Error>> {
        validate_work_item_key(&key)?;
        let protocol_version = protocol_version.into();
        let capability_version = capability_version.into();
        let idempotency_key = idempotency_key.into();
        let path = self.work_item_path(&key);
        let lock = self.lock_work_item(&key)?;
        if let Some(existing) = Self::get_unlocked_work_item(&path)? {
            if existing.key != key
                || existing.protocol_version != protocol_version
                || existing.capability_version != capability_version
                || existing.idempotency_key != idempotency_key
            {
                return Err("work item identity or protocol mismatch".into());
            }
            drop(lock);
            return Ok(existing);
        }
        let item = WorkItem {
            schema_version: WORK_ITEM_SCHEMA_VERSION,
            key,
            generation: 1,
            state_version: 1,
            state: "planned".to_owned(),
            protocol_version,
            capability_version,
            idempotency_key,
            owner: None,
            checkpoint: None,
            created_at: now,
            updated_at: now,
        };
        Self::persist_work_item_at(&item, &path)?;
        drop(lock);
        Ok(item)
    }

    /// Read a registered work item without treating lock contention as absence.
    pub fn get_work_item(&self, key: &WorkItemKey) -> io::Result<Option<WorkItem>> {
        validate_work_item_key(key)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
        let _lock = self.lock_work_item(key)?;
        Self::get_unlocked_work_item(&self.work_item_path(key))
    }

    /// Claim a registered item, advancing its fencing epoch on every new
    /// owner. A live owner cannot be replaced by lease expiry alone.
    pub fn claim_work_item(
        &self,
        key: &WorkItemKey,
        mut owner: WorkItemOwner,
        expected_state_version: u64,
        now: DateTime<Utc>,
    ) -> Result<WorkItem, Box<dyn std::error::Error>> {
        validate_work_item_key(key)?;
        let path = self.work_item_path(key);
        let _lock = self.lock_work_item(key)?;
        let mut item = Self::get_unlocked_work_item(&path)?.ok_or("work item is not registered")?;
        if item.key != *key {
            return Err("work item identity mismatch".into());
        }
        validate_work_item_schema(&item)?;
        if item.state_version != expected_state_version {
            return Err("work item state version conflict".into());
        }
        if owner.capability_version != item.capability_version {
            return Err("work item owner capability mismatch".into());
        }
        if let Some(current) = &item.owner {
            if current.expires_at > now {
                return Err("work item is already claimed".into());
            }
            owner.epoch = current.epoch.saturating_add(1);
        } else {
            owner.epoch = item.generation;
        }
        item.owner = Some(owner);
        "claimed".clone_into(&mut item.state);
        item.state_version = item.state_version.saturating_add(1);
        item.updated_at = now;
        Self::persist_work_item_at(&item, &path)?;
        Ok(item)
    }

    /// Persist a continuation checkpoint only for the current fenced owner.
    pub fn checkpoint_work_item(
        &self,
        key: &WorkItemKey,
        epoch: u64,
        checkpoint: WorkItemCheckpoint,
        expected_state_version: u64,
        now: DateTime<Utc>,
    ) -> Result<WorkItem, Box<dyn std::error::Error>> {
        validate_work_item_key(key)?;
        let path = self.work_item_path(key);
        let _lock = self.lock_work_item(key)?;
        let mut item = Self::get_unlocked_work_item(&path)?.ok_or("work item is not registered")?;
        if item.key != *key || item.owner.as_ref().is_none_or(|owner| owner.epoch != epoch) {
            return Err("stale or missing work-item owner epoch".into());
        }
        validate_work_item_schema(&item)?;
        if item.state_version != expected_state_version {
            return Err("work item state version conflict".into());
        }
        if item
            .owner
            .as_ref()
            .is_some_and(|owner| now >= owner.expires_at)
        {
            return Err("work item owner lease has expired".into());
        }
        if checkpoint.generation != item.generation {
            return Err("checkpoint generation is stale".into());
        }
        item.checkpoint = Some(checkpoint);
        "checkpointed".clone_into(&mut item.state);
        item.state_version = item.state_version.saturating_add(1);
        item.updated_at = now;
        Self::persist_work_item_at(&item, &path)?;
        Ok(item)
    }

    fn work_item_path(&self, key: &WorkItemKey) -> PathBuf {
        self.path
            .join("work-items")
            .join(format!("{}.json", work_item_digest(key)))
    }

    fn lock_work_item(&self, key: &WorkItemKey) -> io::Result<ShipStatePrLock> {
        ShipStatePrLock::acquire(
            self.path
                .join("work-items")
                .join(format!("{}.lock", work_item_digest(key))),
        )
    }

    /// Return the active state path for a PR.
    #[must_use]
    pub fn state_path(&self, pr: u64) -> PathBuf {
        self.path.join(format!("{pr}.json"))
    }

    /// Return the repository-scoped active state path for a PR.
    #[must_use]
    pub fn state_path_scoped(&self, repository: &str, pr: u64) -> PathBuf {
        self.path
            .join("scoped")
            .join(repository_key(repository))
            .join(format!("{pr}.json"))
    }

    /// Return the archive directory path.
    #[must_use]
    pub fn archive_dir(&self) -> PathBuf {
        self.path.join("archive")
    }

    /// Load an active state for a PR.
    #[must_use]
    pub fn get(&self, pr: u64) -> Option<ShipState> {
        let mut states = self.states_for_pr(pr);
        (states.len() == 1).then(|| states.pop()).flatten()
    }

    /// Load one repository-scoped state with a bounded wait on the per-PR lock.
    ///
    /// `Ok(None)` means the state does not exist. `Err(WouldBlock)` means another
    /// process holds the lock — almost always a running or hung ship worker.
    /// Callers MUST keep these apart: `get_scoped` collapses every failure into
    /// `None`, and a caller that reads `None` as absence will report a hung
    /// worker as "no ship state found" or as an archived, finished PR. Both are
    /// confident and wrong, and both are worse than saying the lock is held.
    pub fn get_scoped_bounded(
        &self,
        repository: &str,
        pr: u64,
        timeout: Duration,
    ) -> io::Result<Option<ShipState>> {
        self.migrate_unrepresented_legacy(pr)?;
        let lock = ShipStatePrLock::acquire_bounded(&self.lock_path(pr), timeout)?;
        Ok(self.get_locked_scoped(repository, pr, &lock))
    }

    /// Load one repository-scoped state, migrating a matching legacy state on
    /// the next scoped save.
    #[must_use]
    pub fn get_scoped(&self, repository: &str, pr: u64) -> Option<ShipState> {
        let lock = self.lock_pr_scoped(repository, pr).ok()?;
        self.get_locked_scoped(repository, pr, &lock)
    }

    /// Acquire the per-PR ship-state lock.
    pub fn lock_pr(&self, pr: u64) -> io::Result<ShipStatePrLock> {
        ShipStatePrLock::acquire(self.lock_path(pr))
    }

    /// Acquire the legacy fence followed by the repository-scoped PR lock.
    ///
    /// Holding the legacy fence while taking the scoped lock makes migration
    /// safe against an older Shipyard binary that still writes `<pr>.json`.
    pub fn lock_pr_scoped(&self, repository: &str, pr: u64) -> io::Result<ShipStatePrLock> {
        // Preserve an authoritative legacy record before a different
        // repository with the same PR number can create scoped state. The
        // optimistic check keeps already-migrated repositories concurrent;
        // only a real migration takes the exclusive legacy fence.
        self.migrate_unrepresented_legacy(pr)?;
        // Older binaries take this fence exclusively. New binaries share it,
        // which blocks legacy writers for the full operation while allowing
        // different repository-scoped locks for Pulp #42 and Forge #42 to run
        // concurrently.
        let legacy_lock = ShipStatePrLock::acquire_shared(self.lock_path(pr))?;
        let scoped_lock = ShipStatePrLock::acquire(self.lock_path_scoped(repository, pr))?;
        self.migrate_matching_legacy_locked(repository, pr)?;
        Ok(legacy_lock.combine(scoped_lock))
    }

    /// Load an active state while the caller holds the per-PR lock.
    #[must_use]
    pub fn get_locked(&self, pr: u64, _lock: &ShipStatePrLock) -> Option<ShipState> {
        self.get(pr)
    }

    /// Load a scoped state while holding its migration-safe lock.
    #[must_use]
    pub fn get_locked_scoped(
        &self,
        repository: &str,
        pr: u64,
        _lock: &ShipStatePrLock,
    ) -> Option<ShipState> {
        if let Some(state) = Self::get_unlocked_path(&self.state_path_scoped(repository, pr)) {
            return (same_repository(&state.repo, repository) && state.pr == pr).then_some(state);
        }
        if self.collision_marker_path(pr).exists() {
            return None;
        }
        let legacy = self.get_unlocked(pr)?;
        (same_repository(&legacy.repo, repository) && legacy.pr == pr).then_some(legacy)
    }

    /// Mutate one repository-scoped PR state under its migration-safe lock.
    pub fn with_pr_state_scoped_locked<T>(
        &self,
        repository: &str,
        pr: u64,
        f: impl FnOnce(&mut Option<ShipState>) -> Result<T, Box<dyn std::error::Error>>,
    ) -> Result<T, Box<dyn std::error::Error>> {
        let lock = self.lock_pr_scoped(repository, pr)?;
        let mut state = self.get_locked_scoped(repository, pr, &lock);
        let output = f(&mut state)?;
        if let Some(state) = state {
            self.save_scoped_locked(&state, &lock)?;
        } else {
            self.delete_scoped_locked(repository, pr)?;
        }
        Ok(output)
    }

    /// Mutate one PR's state while holding that PR's lock.
    pub fn with_pr_state_locked<T>(
        &self,
        pr: u64,
        f: impl FnOnce(&mut Option<ShipState>) -> Result<T, Box<dyn std::error::Error>>,
    ) -> Result<T, Box<dyn std::error::Error>> {
        let states = self.states_for_pr(pr);
        if let [state] = states.as_slice() {
            return self.with_pr_state_scoped_locked(&state.repo, pr, f);
        }
        if states.len() > 1 {
            return Err(format!(
                "PR #{pr} is ambiguous across repositories; repository is required"
            )
            .into());
        }
        let lock = self.lock_pr(pr)?;
        let mut state = self.get_unlocked(pr);
        let output = f(&mut state)?;
        if let Some(state) = state {
            self.save_locked(&state, &lock)?;
        } else {
            let path = self.state_path(pr);
            if path.exists() {
                let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&path)?;
                fs::remove_file(path)?;
            }
        }
        Ok(output)
    }

    fn get_unlocked(&self, pr: u64) -> Option<ShipState> {
        Self::get_unlocked_path(&self.state_path(pr))
    }

    fn get_unlocked_path(path: &Path) -> Option<ShipState> {
        let contents = fs::read_to_string(path).ok()?;
        serde_json::from_str(&contents).ok()
    }

    /// Save a state atomically.
    pub fn save(&self, state: &ShipState) -> Result<(), Box<dyn std::error::Error>> {
        let lock = self.lock_pr_scoped(&state.repo, state.pr)?;
        self.save_scoped_locked(state, &lock)
    }

    /// Save a state atomically while the caller holds the per-PR lock.
    pub fn save_locked(
        &self,
        state: &ShipState,
        _lock: &ShipStatePrLock,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&self.path)?;
        crate::durable_file::replace_json(&self.state_path(state.pr), state, true)?;
        Ok(())
    }

    /// Save a state under its repository namespace while holding the matching
    /// migration-safe scoped lock.
    pub fn save_scoped_locked(
        &self,
        state: &ShipState,
        _lock: &ShipStatePrLock,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.ensure_legacy_is_preserved(state.pr)?;
        let path = self.state_path_scoped(&state.repo, state.pr);
        Self::persist_state_at(state, &path)?;
        self.sync_legacy_mirror_for_pr(state.pr)?;
        Ok(())
    }

    /// Claim an exact reviewer head, persist that claim, and invoke a
    /// publisher while the repository-scoped lock remains held.
    ///
    /// The publisher is expected to create the authenticated external receipt
    /// using the supplied claim. A claim is persisted before publication so a
    /// process crash cannot lose ownership evidence; if publication returns an
    /// error, the claim is revoked and that fence is persisted before the
    /// error is returned. A successful publication intentionally leaves the
    /// claim active until the normal verdict/expiry path clears it.
    ///
    /// This is the storage primitive for a reviewer dispatcher. It does not
    /// perform GitHub I/O itself, so callers must bind the receipt to the
    /// supplied exact head and epoch and use authenticated App credentials.
    pub fn claim_reviewer_and_publish<T, E>(
        &self,
        request: ReviewerClaimRequest<'_>,
        publisher: impl FnOnce(&ReviewerClaim) -> Result<T, E>,
    ) -> Result<T, Box<dyn std::error::Error>>
    where
        E: Display,
    {
        let lock = self.lock_pr_scoped(request.repository, request.pr)?;
        let mut state = self
            .get_locked_scoped(request.repository, request.pr, &lock)
            .ok_or_else(|| {
                format!(
                    "no active ship state for {} PR #{}",
                    request.repository, request.pr
                )
            })?;
        let claim = state
            .claim_reviewer(
                request.head_sha,
                request.reviewer,
                request.claimed_at,
                request.deadline_at,
                request.now,
            )
            .ok_or_else(|| {
                format!(
                    "cannot claim reviewer {} for {} PR #{} at {}",
                    request.reviewer, request.repository, request.pr, request.head_sha
                )
            })?;
        self.save_scoped_locked(&state, &lock)?;

        match publisher(&claim) {
            Ok(value) => Ok(value),
            Err(error) => {
                let publish_error = error.to_string();
                if !state.revoke_reviewer_claim(request.head_sha, claim.epoch, request.reviewer) {
                    return Err(format!(
                        "reviewer receipt publication failed ({publish_error}) and claim revocation failed"
                    )
                    .into());
                }
                self.save_scoped_locked(&state, &lock)?;
                Err(publish_error.into())
            }
        }
    }

    /// Claim and publish through the authenticated App transport.
    ///
    /// This typed entrypoint prevents callers in the reviewer path from
    /// accidentally supplying an ambient-token or arbitrary HTTP publisher.
    /// The generic storage primitive remains available for deterministic unit
    /// tests and non-GitHub integrations.
    pub fn claim_reviewer_and_publish_app(
        &self,
        request: ReviewerClaimRequest<'_>,
        transport: &mut crate::reviewer_receipt::GhAppCheckRunTransport,
    ) -> Result<crate::reviewer_receipt::ReviewerReceipt, Box<dyn std::error::Error>> {
        let repository = request.repository.to_owned();
        let pr = request.pr;
        self.claim_reviewer_and_publish(request, |claim| {
            let receipt_request =
                crate::reviewer_receipt::request_from_claim(&repository, pr, claim);
            crate::reviewer_receipt::publish_or_reconcile(transport, &receipt_request)
        })
    }

    /// Delete an active state file.
    pub fn delete(&self, pr: u64) -> Result<(), std::io::Error> {
        let states = self.states_for_pr(pr);
        match states.as_slice() {
            [] => Ok(()),
            [state] => self.delete_scoped(&state.repo, pr),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("PR #{pr} is ambiguous across repositories; repository is required"),
            )),
        }
    }

    /// Delete one repository-scoped active state file.
    pub fn delete_scoped(&self, repository: &str, pr: u64) -> Result<(), std::io::Error> {
        let _lock = self.lock_pr_scoped(repository, pr)?;
        self.delete_scoped_locked(repository, pr)
    }

    /// Delete an active state only if the exact state observed by the caller
    /// is still present under the per-PR lock. A cleanup pass can scan state
    /// outside that lock; this compare-and-delete closes the window where a
    /// worker updates the file after the scan but before deletion.
    pub fn delete_scoped_if_matches(
        &self,
        repository: &str,
        pr: u64,
        expected: &ShipState,
    ) -> Result<bool, std::io::Error> {
        let lock = self.lock_pr_scoped(repository, pr)?;
        let Some(current) = self.get_locked_scoped(repository, pr, &lock) else {
            return Ok(false);
        };
        if current != *expected {
            return Ok(false);
        }
        self.delete_scoped_locked(repository, pr)?;
        Ok(true)
    }

    fn delete_scoped_locked(&self, repository: &str, pr: u64) -> Result<(), std::io::Error> {
        {
            let _writer_domain =
                crate::writer_domain_lease::acquire_for_protected_path(&self.path)?;
            let path = self.state_path_scoped(repository, pr);
            if path.exists() {
                fs::remove_file(path)?;
            }
            self.remove_matching_legacy(repository, pr)?;
        }
        self.sync_legacy_mirror_for_pr(pr)?;
        Ok(())
    }

    /// Move an active state into the archive directory.
    pub fn archive(&self, pr: u64) -> Result<Option<PathBuf>, std::io::Error> {
        let states = self.states_for_pr(pr);
        match states.as_slice() {
            [] => Ok(None),
            [state] => self.archive_scoped(&state.repo, pr),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("PR #{pr} is ambiguous across repositories; repository is required"),
            )),
        }
    }

    /// Archive one repository-scoped active state.
    pub fn archive_scoped(
        &self,
        repository: &str,
        pr: u64,
    ) -> Result<Option<PathBuf>, std::io::Error> {
        let lock = self.lock_pr_scoped(repository, pr)?;
        self.archive_scoped_locked(repository, pr, &lock)
    }

    /// Move an active state into the archive directory while holding the lock.
    pub fn archive_locked(
        &self,
        pr: u64,
        _lock: &ShipStatePrLock,
    ) -> Result<Option<PathBuf>, std::io::Error> {
        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&self.path)?;
        let source = self.state_path(pr);
        if !source.exists() {
            return Ok(None);
        }
        let stamp = Utc::now().format("%Y%m%dT%H%M%SZ");
        let dest = self.archive_dir().join(format!("{pr}-{stamp}.json"));
        fs::rename(source, &dest)?;
        Ok(Some(dest))
    }

    /// Archive a repository-scoped state while holding its scoped lock.
    pub fn archive_scoped_locked(
        &self,
        repository: &str,
        pr: u64,
        _lock: &ShipStatePrLock,
    ) -> Result<Option<PathBuf>, std::io::Error> {
        let scoped = self.state_path_scoped(repository, pr);
        let source = if scoped.exists() {
            scoped
        } else {
            let legacy = self.state_path(pr);
            if !Self::get_unlocked_path(&legacy)
                .is_some_and(|state| same_repository(&state.repo, repository))
            {
                return Ok(None);
            }
            legacy
        };
        let dest = {
            let _writer_domain =
                crate::writer_domain_lease::acquire_for_protected_path(&self.path)?;
            let archive_dir = self.archive_dir().join(repository_key(repository));
            fs::create_dir_all(&archive_dir)?;
            let stamp = Utc::now().format("%Y%m%dT%H%M%SZ");
            let dest = archive_dir.join(format!("{pr}-{stamp}.json"));
            fs::rename(source, &dest)?;
            self.remove_matching_legacy(repository, pr)?;
            dest
        };
        self.sync_legacy_mirror_for_pr(pr)?;
        Ok(Some(dest))
    }

    /// Return active states sorted by PR number.
    pub fn list_active(&self) -> Vec<ShipState> {
        let mut states = BTreeMap::<(String, u64), ShipState>::new();
        if let Ok(entries) = fs::read_dir(&self.path) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.parent() == Some(self.archive_dir().as_path()) {
                    continue;
                }
                if path.extension().and_then(std::ffi::OsStr::to_str) != Some("json") {
                    continue;
                }
                if !path
                    .file_stem()
                    .and_then(std::ffi::OsStr::to_str)
                    .is_some_and(|stem| stem.chars().all(|ch| ch.is_ascii_digit()))
                {
                    continue;
                }
                if let Ok(contents) = fs::read_to_string(&path)
                    && let Ok(state) = serde_json::from_str::<ShipState>(&contents)
                    && !self.collision_marker_path(state.pr).exists()
                {
                    insert_newest_state(&mut states, state);
                }
            }
        }
        let scoped_root = self.path.join("scoped");
        if let Ok(repositories) = fs::read_dir(scoped_root) {
            for repository in repositories.flatten() {
                if !repository.file_type().is_ok_and(|kind| kind.is_dir()) {
                    continue;
                }
                if let Ok(entries) = fs::read_dir(repository.path()) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.extension().and_then(std::ffi::OsStr::to_str) != Some("json") {
                            continue;
                        }
                        if let Some(state) = Self::get_unlocked_path(&path) {
                            insert_newest_state(&mut states, state);
                        }
                    }
                }
            }
        }
        let mut states = states.into_values().collect::<Vec<_>>();
        states.sort_by(|left, right| {
            left.pr.cmp(&right.pr).then_with(|| {
                canonical_repository(&left.repo).cmp(&canonical_repository(&right.repo))
            })
        });
        states
    }

    /// Return only states whose evidence still represents an in-flight ship.
    ///
    /// `list_active` is a storage-level view: it intentionally preserves every
    /// non-archived JSON record for audit and migration. Daemon discovery and
    /// recovery scans must not repeatedly revisit terminal historical records,
    /// so this view applies the same terminal-verdict rules used by watch and
    /// auto-merge without deleting or rewriting any evidence.
    #[must_use]
    pub fn list_in_flight(&self) -> Vec<ShipState> {
        self.list_active()
            .into_iter()
            .filter(|state| {
                !state.is_deferred() && crate::watch::ship_terminal_verdict(state).is_none()
            })
            .collect()
    }

    /// Return archived state file paths sorted by filename.
    #[must_use]
    pub fn list_archived(&self) -> Vec<PathBuf> {
        let mut archived = Vec::new();
        collect_json_files(&self.archive_dir(), &mut archived);
        archived.sort();
        archived
    }

    /// Archive the current state for a PR and create a fresh attempt record.
    pub fn archive_and_replace(
        &self,
        state: &ShipState,
        new_attempt: Option<u32>,
    ) -> Result<ShipState, Box<dyn std::error::Error>> {
        let lock = self.lock_pr_scoped(&state.repo, state.pr)?;
        self.archive_and_replace_locked(state, new_attempt, &lock)
    }

    /// Archive the current state and create a fresh attempt while holding the lock.
    pub fn archive_and_replace_locked(
        &self,
        state: &ShipState,
        new_attempt: Option<u32>,
        lock: &ShipStatePrLock,
    ) -> Result<ShipState, Box<dyn std::error::Error>> {
        let reviewer_claim_epoch = state
            .reviewer_claim_epoch
            .checked_add(1)
            .ok_or_else(|| io::Error::other("reviewer claim epoch exhausted"))?;
        let _ = self.archive_scoped_locked(&state.repo, state.pr, lock)?;
        let now = Utc::now();
        Ok(ShipState {
            schema_version: SHIP_STATE_SCHEMA_VERSION,
            attempt: new_attempt.unwrap_or(state.attempt + 1),
            source_job_id: None,
            dispatched_runs: Vec::new(),
            deferred_targets: BTreeMap::new(),
            evidence_snapshot: BTreeMap::new(),
            created_at: now,
            updated_at: now,
            merge_queue_observed_at: None,
            merge_queue_attempt_started_at: None,
            merge_queue_enqueue_succeeded_at: None,
            merge_queue_enqueue_started_at: None,
            // A fresh attempt must not inherit the prior attempt's terminal
            // abandonment marker, or the re-ship would be dead on arrival.
            abandoned: None,
            // A fresh attempt must fence every claim from the archived
            // attempt, even when it reuses the same exact head.
            reviewer_claim_epoch,
            active_reviewer_claim: None,
            ..state.clone()
        })
    }

    fn lock_path(&self, pr: u64) -> PathBuf {
        self.path.join(format!("{pr}.lock"))
    }

    fn lock_path_scoped(&self, repository: &str, pr: u64) -> PathBuf {
        self.path
            .join("scoped")
            .join(repository_key(repository))
            .join(format!("{pr}.lock"))
    }

    fn compatibility_lock_path(&self, pr: u64) -> PathBuf {
        self.path.join(format!("{pr}.compat.lock"))
    }

    fn collision_marker_path(&self, pr: u64) -> PathBuf {
        self.path.join(format!("{pr}.scoped-collision"))
    }

    fn remove_matching_legacy(&self, repository: &str, pr: u64) -> io::Result<()> {
        let legacy = self.state_path(pr);
        if Self::get_unlocked_path(&legacy)
            .is_some_and(|state| same_repository(&state.repo, repository))
        {
            fs::remove_file(legacy)?;
        }
        Ok(())
    }

    fn states_for_pr(&self, pr: u64) -> Vec<ShipState> {
        self.list_active()
            .into_iter()
            .filter(|state| state.pr == pr)
            .collect()
    }

    fn scoped_states_for_pr(&self, pr: u64) -> Vec<ShipState> {
        let mut states = Vec::new();
        let scoped_root = self.path.join("scoped");
        if let Ok(repositories) = fs::read_dir(scoped_root) {
            for repository in repositories.flatten() {
                if !repository.file_type().is_ok_and(|kind| kind.is_dir()) {
                    continue;
                }
                let path = repository.path().join(format!("{pr}.json"));
                if let Some(state) = Self::get_unlocked_path(&path) {
                    states.push(state);
                }
            }
        }
        states
    }

    fn persist_state_at(state: &ShipState, path: &Path) -> io::Result<()> {
        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(path)?;
        crate::durable_file::replace_json(path, state, true)
    }

    fn persist_work_item_at(item: &WorkItem, path: &Path) -> io::Result<()> {
        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(path)?;
        crate::durable_file::replace_json(path, item, true)
    }

    fn get_unlocked_work_item(path: &Path) -> io::Result<Option<WorkItem>> {
        let contents = match fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let item = serde_json::from_str(&contents)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        validate_work_item_schema(&item)?;
        Ok(Some(item))
    }

    fn legacy_is_preserved(&self, legacy: &ShipState) -> bool {
        if self.collision_marker_path(legacy.pr).exists() {
            return true;
        }
        Self::get_unlocked_path(&self.state_path_scoped(&legacy.repo, legacy.pr))
            .is_some_and(|scoped| scoped.updated_at >= legacy.updated_at)
    }

    fn ensure_legacy_is_preserved(&self, pr: u64) -> io::Result<()> {
        let Some(legacy) = self.get_unlocked(pr) else {
            return Ok(());
        };
        if self.legacy_is_preserved(&legacy) {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "legacy ship-state for {} PR #{} is not yet preserved in its repository namespace",
                legacy.repo, legacy.pr
            ),
        ))
    }

    fn migrate_unrepresented_legacy(&self, pr: u64) -> io::Result<()> {
        if self.collision_marker_path(pr).exists() {
            return Ok(());
        }
        let Some(legacy) = self.get_unlocked(pr) else {
            return Ok(());
        };
        if self.legacy_is_preserved(&legacy) {
            return Ok(());
        }

        let _legacy_lock = self.lock_pr(pr)?;
        let Some(legacy) = self.get_unlocked(pr) else {
            return Ok(());
        };
        if self.legacy_is_preserved(&legacy) {
            return Ok(());
        }
        let _scoped_lock = ShipStatePrLock::acquire(self.lock_path_scoped(&legacy.repo, pr))?;
        let scoped_path = self.state_path_scoped(&legacy.repo, pr);
        if Self::get_unlocked_path(&scoped_path)
            .as_ref()
            .is_none_or(|scoped| legacy.updated_at > scoped.updated_at)
        {
            Self::persist_state_at(&legacy, &scoped_path)?;
        }
        Ok(())
    }

    /// Keep old binaries functional while one repository owns this PR number.
    /// A legacy file cannot represent a cross-repository collision, so remove
    /// it in that case and make old binaries fail closed instead of selecting
    /// an arbitrary repository. The short compatibility lock serializes this
    /// mirror update without serializing the repository-scoped operations.
    fn sync_legacy_mirror_for_pr(&self, pr: u64) -> io::Result<()> {
        let _compatibility_lock = ShipStatePrLock::acquire(self.compatibility_lock_path(pr))?;
        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&self.path)?;
        self.ensure_legacy_is_preserved(pr)?;
        let scoped = self.scoped_states_for_pr(pr);
        let legacy_path = self.state_path(pr);
        let collision_marker = self.collision_marker_path(pr);
        match scoped.as_slice() {
            [state] => {
                crate::durable_file::replace_json(&legacy_path, state, true)?;
                if collision_marker.exists() {
                    fs::remove_file(collision_marker)?;
                }
            }
            [] => {
                if legacy_path.exists() {
                    fs::remove_file(legacy_path)?;
                }
                if collision_marker.exists() {
                    fs::remove_file(collision_marker)?;
                }
            }
            _ => {
                // Persist the fence before removing the ambiguous mirror. An
                // older binary can recreate `<pr>.json` after its lock is
                // released, but new binaries must never import that record
                // over repository-scoped runs and evidence.
                fs::write(&collision_marker, b"repository-scoped\n")?;
                if legacy_path.exists() {
                    fs::remove_file(legacy_path)?;
                }
            }
        }
        Ok(())
    }

    fn migrate_matching_legacy_locked(&self, repository: &str, pr: u64) -> io::Result<()> {
        if self.collision_marker_path(pr).exists() {
            return Ok(());
        }
        let legacy_path = self.state_path(pr);
        let Some(legacy) = Self::get_unlocked_path(&legacy_path) else {
            return Ok(());
        };
        if !same_repository(&legacy.repo, repository) {
            return Ok(());
        }
        let scoped_path = self.state_path_scoped(repository, pr);
        let scoped = Self::get_unlocked_path(&scoped_path);
        if scoped
            .as_ref()
            .is_none_or(|scoped| legacy.updated_at > scoped.updated_at)
        {
            Self::persist_state_at(&legacy, &scoped_path)?;
        }
        self.sync_legacy_mirror_for_pr(pr)?;
        Ok(())
    }
}

/// Held per-PR ship-state lock.
#[derive(Debug)]
pub struct ShipStatePrLock {
    files: Vec<File>,
}

/// How long a read may wait on a per-PR lock before reporting contention.
///
/// A ship worker holds this lock for its entire run, so a *hung* worker (blocked
/// on `gh`, SSH, or a wedged VM) previously froze every reader of that PR with no
/// deadline and no message. A bounded wait converts that silent freeze into a
/// nameable condition.
pub const PR_LOCK_READ_TIMEOUT: Duration = Duration::from_secs(10);

impl ShipStatePrLock {
    /// Acquire with a deadline, distinguishing contention from every other error.
    ///
    /// Returns `ErrorKind::WouldBlock` when the deadline passes with the lock
    /// still held. That distinction is the whole point: a caller must be able to
    /// tell "another process holds this" from "this does not exist", because the
    /// two demand opposite responses and conflating them is how a hung worker
    /// gets reported as a missing or archived ship state.
    fn acquire_bounded(path: &Path, timeout: Duration) -> io::Result<Self> {
        let writer_domain = crate::writer_domain_lease::acquire_for_protected_creation(path)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        drop(writer_domain);
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match FileExt::try_lock_exclusive(&file) {
                Ok(()) => return Ok(Self { files: vec![file] }),
                Err(err) if std::time::Instant::now() >= deadline => {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!(
                            "ship-state lock for {} is held by another process after {}s \
                             (a ship worker may be running, or hung): {err}",
                            path.display(),
                            timeout.as_secs()
                        ),
                    ));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    fn acquire(path: PathBuf) -> io::Result<Self> {
        let writer_domain = crate::writer_domain_lease::acquire_for_protected_creation(&path)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        drop(writer_domain);
        FileExt::lock_exclusive(&file)?;
        Ok(Self { files: vec![file] })
    }

    fn acquire_shared(path: PathBuf) -> io::Result<Self> {
        let writer_domain = crate::writer_domain_lease::acquire_for_protected_creation(&path)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        drop(writer_domain);
        FileExt::lock_shared(&file)?;
        Ok(Self { files: vec![file] })
    }

    fn combine(mut self, mut other: Self) -> Self {
        self.files.append(&mut other.files);
        self
    }
}

impl Drop for ShipStatePrLock {
    fn drop(&mut self) {
        for file in self.files.iter().rev() {
            let _ = FileExt::unlock(file);
        }
    }
}

fn same_repository(left: &str, right: &str) -> bool {
    canonical_repository(left) == canonical_repository(right)
}

fn insert_newest_state(states: &mut BTreeMap<(String, u64), ShipState>, state: ShipState) {
    let key = (canonical_repository(&state.repo), state.pr);
    if states
        .get(&key)
        .is_none_or(|existing| state.updated_at > existing.updated_at)
    {
        states.insert(key, state);
    }
}

pub(crate) fn repository_key(repository: &str) -> String {
    let canonical = canonical_repository(repository);
    let readable = canonical
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '-'
            }
        })
        .take(48)
        .collect::<String>();
    let digest = Sha256::digest(canonical.as_bytes());
    format!("{readable}--{}", hex::encode(digest))
}

fn work_item_digest(key: &WorkItemKey) -> String {
    let bytes = serde_json::to_vec(key).expect("work-item key must serialize");
    hex::encode(Sha256::digest(bytes))
}

fn collect_json_files(directory: &Path, output: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            collect_json_files(&path, output);
        } else if path.extension().and_then(std::ffi::OsStr::to_str) == Some("json") {
            output.push(path);
        }
    }
}

/// Compute a stable digest of merge-policy inputs.
#[must_use]
pub fn compute_policy_signature(
    required_platforms: &[String],
    target_names: &[String],
    mode: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"platforms:");
    let mut platforms = required_platforms.to_vec();
    platforms.sort();
    for platform in platforms {
        hasher.update(platform.as_bytes());
        hasher.update([0]);
    }
    hasher.update(b"targets:");
    let mut targets = target_names.to_vec();
    targets.sort();
    for target in targets {
        hasher.update(target.as_bytes());
        hasher.update([0]);
    }
    hasher.update(b"mode:");
    hasher.update(mode.as_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..8])
}

fn validate_work_item_key(key: &WorkItemKey) -> Result<(), &'static str> {
    if !is_valid_repository_slug(&key.repository)
        || key.repository != canonical_repository(&key.repository)
    {
        return Err("work item repository must be a canonical owner/repository slug");
    }
    for value in [&key.base, &key.work_kind, &key.external_id] {
        if value.is_empty() || value.chars().any(char::is_control) || value.trim() != value {
            return Err("work item key fields must be non-empty and whitespace-free");
        }
    }
    Ok(())
}

fn validate_work_item_schema(item: &WorkItem) -> io::Result<()> {
    if item.schema_version != WORK_ITEM_SCHEMA_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported work-item schema {}", item.schema_version),
        ));
    }
    validate_work_item_key(&item.key)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn default_attempt() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

fn default_ship_state_schema_version() -> u32 {
    SHIP_STATE_SCHEMA_VERSION
}

fn deserialize_run_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::String(text) => Ok(text),
        serde_json::Value::Number(number) => Ok(number.to_string()),
        other => Err(serde::de::Error::custom(format!(
            "run_id must be a string or number, got {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::mpsc;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Duration as StdDuration;

    use chrono::{Duration, TimeZone, Utc};

    use super::{
        AbandonRecord, DispatchedRun, ReviewerClaim, ReviewerClaimRequest,
        SHIP_STATE_SCHEMA_VERSION, ShipState, ShipStateStore, WorkItemCheckpoint, WorkItemKey,
        WorkItemOwner, compute_policy_signature, same_repository,
    };
    use fs2::FileExt;

    fn sample_state(pr: u64, sha: &str) -> ShipState {
        ShipState::new(
            pr,
            "danielraffel/pulp",
            "feature/test",
            "main",
            sha,
            "policy0001",
        )
    }

    fn sample_run(target: &str, run_id: &str) -> DispatchedRun {
        let now = Utc::now();
        DispatchedRun {
            target: target.to_owned(),
            provider: "namespace".to_owned(),
            run_id: run_id.to_owned(),
            status: "in_progress".to_owned(),
            started_at: now,
            updated_at: now,
            attempt: 1,
            last_heartbeat_at: None,
            phase: None,
            required: true,
        }
    }

    /// A ship-state save must survive a power loss: a state file that reads
    /// back empty after a reboot drops the PR's episode. Every file a save
    /// writes (the scoped state and the legacy mirror) is synced along with
    /// its directory.
    #[cfg(unix)]
    #[test]
    fn a_save_syncs_every_file_it_writes_and_its_directory() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let before = crate::durable_file::syncs_on_this_thread();
        store.save(&sample_state(4343, "abc1234")).expect("save");
        let syncs = crate::durable_file::syncs_on_this_thread() - before;
        assert_eq!(
            syncs, 4,
            "scoped state + directory, legacy mirror + directory"
        );
        let lock = store.lock_pr(4343).expect("lock");
        let before = crate::durable_file::syncs_on_this_thread();
        store
            .save_locked(&sample_state(4343, "def5678"), &lock)
            .expect("save_locked");
        assert_eq!(crate::durable_file::syncs_on_this_thread() - before, 2);
        assert_eq!(store.get(4343).expect("state").head_sha, "def5678");
    }

    /// Contention must be distinguishable from absence, or a hung worker is
    /// reported as a finished PR.
    ///
    /// `get_scoped` takes the lock with an unbounded wait, so a caller reading a
    /// PR whose worker is hung does not get an answer at all -- it blocks for as
    /// long as the worker holds it, which is the shape that left a watcher
    /// polling for three days. A bounded read turns that silent freeze into a
    /// nameable `WouldBlock`. The control below is what makes this test meaningful --
    /// it proves the same call returns the state when the lock is free, so a
    /// `WouldBlock` under contention cannot be an artifact of a missing file.
    #[test]
    fn a_held_pr_lock_reports_contention_instead_of_absence() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let state = sample_state(4242, "abc1234");
        store.save(&state).expect("save");

        // CONTROL: with the lock free the bounded read finds the state. Without
        // this, a WouldBlock below could just mean the probe never reached it.
        let found = store
            .get_scoped_bounded("danielraffel/pulp", 4242, StdDuration::from_millis(200))
            .expect("uncontended read must succeed");
        assert_eq!(found.expect("state should exist").pr, 4242);

        // Hold the same lock through a separate file description. flock contends
        // across descriptions, so this reproduces a running ship worker without
        // spawning one.
        let lock_path = temp.path().join("ship").join("4242.lock");
        let holder = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .expect("open lock");
        FileExt::lock_exclusive(&holder).expect("hold lock");

        let err = store
            .get_scoped_bounded("danielraffel/pulp", 4242, StdDuration::from_millis(200))
            .expect_err("a held lock must not read as success");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);

        // The defect this exists to fix, demonstrated without hanging the suite:
        // the unbounded path does not report contention at all, it BLOCKS. Prove
        // that by giving it a generous window and asserting it never answers --
        // then leave it stranded on its own thread rather than joining it, since
        // by construction it cannot return while the lock is held.
        let (tx, rx) = mpsc::channel();
        let unbounded_path = temp.path().join("ship");
        thread::spawn(move || {
            let store = ShipStateStore::new(unbounded_path).expect("store");
            let _ = tx.send(store.get_scoped("danielraffel/pulp", 4242).is_some());
        });
        assert!(
            rx.recv_timeout(StdDuration::from_secs(2)).is_err(),
            "get_scoped must still be blocked; if it answered, the unbounded \
             wait is gone and this test no longer proves anything"
        );

        FileExt::unlock(&holder).expect("release");
    }

    #[test]
    fn dispatched_run_roundtrip_accepts_numeric_run_id() {
        let value = serde_json::json!({
            "target": "cloud",
            "provider": "namespace",
            "run_id": 24_446_948_064_u64,
            "status": "in_progress",
            "started_at": "2026-04-15T10:00:00+00:00",
            "updated_at": "2026-04-15T10:00:00+00:00"
        });
        let run: DispatchedRun = serde_json::from_value(value).expect("run should deserialize");
        assert_eq!(run.run_id, "24446948064");
        assert_eq!(run.attempt, 1);
        assert!(run.required);
    }

    #[test]
    fn ship_state_roundtrip_preserves_optional_fields() {
        let mut state = sample_state(224, "abc1234");
        state.pr_url = "https://github.com/danielraffel/pulp/pull/224".to_owned();
        state.pr_title = "Fix ARA controller".to_owned();
        state.commit_subject = "ara: out-of-line destructor".to_owned();
        state.upsert_run(sample_run("cloud", "99999"));
        state.update_evidence("macos", "pass");

        let restored: ShipState =
            serde_json::from_value(serde_json::to_value(&state).expect("serialize"))
                .expect("deserialize");
        assert_eq!(restored, state);
    }

    #[test]
    fn get_run_returns_most_recent_match() {
        let mut state = sample_state(1, "abc");
        let older = Utc::now() - Duration::minutes(10);
        let newer = Utc::now();
        state.dispatched_runs.push(DispatchedRun {
            updated_at: older,
            started_at: older,
            ..sample_run("cloud", "111")
        });
        state.dispatched_runs.push(DispatchedRun {
            updated_at: newer,
            started_at: newer,
            ..sample_run("cloud", "222")
        });
        assert_eq!(
            state.get_run("cloud").map(|run| run.run_id.as_str()),
            Some("222")
        );
    }

    #[test]
    fn store_save_get_list_and_archive_roundtrip() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let mut state = sample_state(42, "abc1234");
        state.upsert_run(sample_run("cloud", "999"));
        store.save(&state).expect("save");

        let restored = store.get(42).expect("state should exist");
        assert_eq!(restored.pr, 42);
        assert_eq!(
            store
                .list_active()
                .iter()
                .map(|item| item.pr)
                .collect::<Vec<_>>(),
            vec![42]
        );

        let archived = store
            .archive(42)
            .expect("archive call")
            .expect("archive path");
        assert!(archived.exists());
        assert!(store.get(42).is_none());
        assert_eq!(store.list_archived().len(), 1);
    }

    #[test]
    fn claim_reviewer_and_publish_persists_claim_before_publisher() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let state = sample_state(43, "claim-head");
        store.save(&state).expect("save");
        let now = Utc::now();
        let observed = store
            .claim_reviewer_and_publish(
                ReviewerClaimRequest {
                    repository: &state.repo,
                    pr: state.pr,
                    head_sha: &state.head_sha,
                    reviewer: "pulp-review",
                    claimed_at: now,
                    deadline_at: now + Duration::minutes(5),
                    now,
                },
                |claim| {
                    assert_eq!(claim.head_sha, state.head_sha);
                    assert_eq!(claim.reviewer, "pulp-review");
                    assert!(claim.claimed_at <= now && now < claim.deadline_at);
                    assert_eq!(
                        claim.receipt_id(&state.repo, state.pr),
                        claim.receipt_id(&state.repo.to_ascii_uppercase(), state.pr)
                    );
                    Ok::<_, String>((claim.epoch, claim.receipt_id(&state.repo, state.pr)))
                },
            )
            .expect("publish");
        assert_eq!(observed.0, 1);
        let restarted = ShipStateStore::new(temp.path().join("ship")).expect("reopen store");
        let persisted = restarted
            .get_scoped(&state.repo, state.pr)
            .expect("persisted");
        assert_eq!(persisted.reviewer_claim_epoch, 1);
        let claim = persisted.active_reviewer_claim.expect("active claim");
        assert_eq!(observed.1, claim.receipt_id(&state.repo, state.pr));
    }

    #[test]
    fn claim_reviewer_and_publish_revokes_and_fences_on_publish_failure() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let state = sample_state(44, "claim-head");
        store.save(&state).expect("save");
        let now = Utc::now();
        let error = store
            .claim_reviewer_and_publish(
                ReviewerClaimRequest {
                    repository: &state.repo,
                    pr: state.pr,
                    head_sha: &state.head_sha,
                    reviewer: "pulp-review",
                    claimed_at: now,
                    deadline_at: now + Duration::minutes(5),
                    now,
                },
                |_claim| Err::<(), _>("check-run refused"),
            )
            .expect_err("publication failure");
        assert_eq!(error.to_string(), "check-run refused");
        let persisted = store.get_scoped(&state.repo, state.pr).expect("persisted");
        assert_eq!(persisted.reviewer_claim_epoch, 2);
        assert!(persisted.active_reviewer_claim.is_none());
    }

    #[test]
    fn reviewer_receipt_id_changes_when_epoch_or_head_changes() {
        let now = Utc::now();
        let claim = ReviewerClaim {
            head_sha: "head-a".to_owned(),
            epoch: 1,
            reviewer: "pulp-review".to_owned(),
            claimed_at: now,
            deadline_at: now + Duration::minutes(5),
        };
        let same = claim.receipt_id("Generous-Corp/Pulp", 9);
        assert_eq!(same, claim.receipt_id("generous-corp/pulp", 9));
        let mut next_epoch = claim.clone();
        next_epoch.epoch = 2;
        assert_ne!(same, next_epoch.receipt_id("generous-corp/pulp", 9));
        let mut next_head = claim;
        next_head.head_sha = "head-b".to_owned();
        assert_ne!(same, next_head.receipt_id("generous-corp/pulp", 9));
    }

    #[test]
    fn compare_and_delete_preserves_state_updated_after_cleanup_scan() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let observed = sample_state(43, "old-head");
        store.save(&observed).expect("save observed state");

        let mut current = observed.clone();
        current.head_sha = "new-head".to_owned();
        current.touch();
        store.save(&current).expect("save updated state");

        assert!(
            !store
                .delete_scoped_if_matches(&observed.repo, observed.pr, &observed)
                .expect("compare-and-delete")
        );
        assert_eq!(
            store.get(observed.pr).expect("state remains").head_sha,
            "new-head"
        );
    }

    #[test]
    fn list_active_ignores_corrupt_and_non_integer_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        store.save(&sample_state(7, "abc")).expect("save");
        fs::write(store.path().join("notapr.json"), "{}").expect("write stray");
        fs::write(store.state_path(21), "{broken").expect("write corrupt");
        let prs = store
            .list_active()
            .iter()
            .map(|state| state.pr)
            .collect::<Vec<_>>();
        assert_eq!(prs, vec![7]);
    }

    #[test]
    fn list_in_flight_excludes_terminal_historical_records_without_archiving() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let live = sample_state(7, "live");
        let mut terminal = sample_state(8, "done");
        terminal.upsert_run(sample_run("cloud", "8"));
        terminal.update_evidence("cloud", "pass");
        store.save(&live).expect("live save");
        store.save(&terminal).expect("terminal save");

        assert_eq!(store.list_active().len(), 2);
        assert_eq!(
            store
                .list_in_flight()
                .iter()
                .map(|state| state.pr)
                .collect::<Vec<_>>(),
            vec![7]
        );
        assert!(
            store.state_path(8).exists(),
            "terminal evidence is retained"
        );
    }

    #[test]
    fn archive_and_replace_increments_attempt_and_clears_live_fields() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let mut state = sample_state(30, "abc");
        state.attempt = 1;
        state.upsert_run(sample_run("cloud", "999"));
        state.update_evidence("macos", "pass");
        state.merge_queue_observed_at = Some(Utc::now());
        state.merge_queue_attempt_started_at = Some(Utc::now());
        state.merge_queue_enqueue_succeeded_at = Some(Utc::now());
        state.merge_queue_enqueue_started_at = Some(Utc::now());
        let now = Utc::now();
        let claim = state
            .claim_reviewer("abc", "reviewer", now, now + Duration::minutes(5), now)
            .expect("claim current head");
        store.save(&state).expect("save");

        let fresh = store
            .archive_and_replace(&state, None)
            .expect("archive and replace");
        assert_eq!(fresh.attempt, 2);
        assert!(fresh.dispatched_runs.is_empty());
        assert!(fresh.evidence_snapshot.is_empty());
        assert!(fresh.merge_queue_observed_at.is_none());
        assert!(fresh.merge_queue_attempt_started_at.is_none());
        assert!(fresh.merge_queue_enqueue_succeeded_at.is_none());
        assert!(fresh.merge_queue_enqueue_started_at.is_none());
        assert_eq!(fresh.reviewer_claim_epoch, claim.epoch + 1);
        assert!(fresh.active_reviewer_claim.is_none());
        assert_eq!(store.list_archived().len(), 1);
    }

    #[test]
    fn compute_policy_signature_is_stable_and_changes_with_inputs() {
        let a = compute_policy_signature(
            &["macos".to_owned(), "linux".to_owned(), "windows".to_owned()],
            &["mac".to_owned(), "ubuntu".to_owned()],
            "default",
        );
        let b = compute_policy_signature(
            &["windows".to_owned(), "macos".to_owned(), "linux".to_owned()],
            &["ubuntu".to_owned(), "mac".to_owned()],
            "default",
        );
        let c = compute_policy_signature(&["macos".to_owned()], &["mac".to_owned()], "strict");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 16);
    }

    #[test]
    fn legacy_state_without_human_context_fields_still_loads() {
        let value = serde_json::json!({
            "schema_version": 1,
            "pr": 224,
            "repo": "danielraffel/pulp",
            "branch": "feature/test",
            "base_branch": "main",
            "head_sha": "abc1234",
            "policy_signature": "policy0001",
            "dispatched_runs": [],
            "evidence_snapshot": {},
            "attempt": 1,
            "created_at": "2026-04-15T10:00:00+00:00",
            "updated_at": "2026-04-15T10:00:00+00:00"
        });
        let state: ShipState = serde_json::from_value(value).expect("legacy state");
        assert_eq!(state.pr_url, "");
        assert_eq!(state.pr_title, "");
        assert_eq!(state.commit_subject, "");
        assert_eq!(state.reviewer_claim_epoch, 0);
        assert!(state.active_reviewer_claim.is_none());
    }

    #[test]
    fn schema_v2_claim_fence_preserves_v1_loads_and_rejects_missing_epoch() {
        let legacy_value = serde_json::json!({
            "schema_version": 1,
            "pr": 227,
            "repo": "danielraffel/pulp",
            "branch": "feature/test",
            "base_branch": "main",
            "head_sha": "legacy-head",
            "policy_signature": "policy0001",
            "dispatched_runs": [],
            "evidence_snapshot": {},
            "attempt": 1,
            "created_at": "2026-04-15T10:00:00+00:00",
            "updated_at": "2026-04-15T10:00:00+00:00"
        });
        let legacy: ShipState = serde_json::from_value(legacy_value).expect("v1 state loads");
        assert_eq!(legacy.schema_version, 1);
        assert!(!legacy.reviewer_claim_is_current("legacy-head", 1, "reviewer", Utc::now()));

        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let fresh = sample_state(228, "fresh-head");
        store.save(&fresh).expect("save v2 state");
        let saved: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(store.state_path(228)).expect("saved legacy mirror"),
        )
        .expect("saved JSON");
        assert_eq!(saved["schema_version"], SHIP_STATE_SCHEMA_VERSION);
        assert_eq!(SHIP_STATE_SCHEMA_VERSION, 2);

        let claimed_at = Utc.with_ymd_and_hms(2026, 10, 27, 12, 0, 0).unwrap();
        let mut claimed = fresh;
        let claim = claimed
            .claim_reviewer(
                "fresh-head",
                "reviewer",
                claimed_at,
                claimed_at + Duration::minutes(5),
                claimed_at,
            )
            .expect("claim current v2 head");
        let mut missing_epoch = serde_json::to_value(&claimed).expect("serialize claimed state");
        missing_epoch
            .as_object_mut()
            .expect("state object")
            .remove("reviewer_claim_epoch");
        let malformed: ShipState =
            serde_json::from_value(missing_epoch).expect("v2 state with omitted field loads");
        assert_eq!(malformed.schema_version, 2);
        assert_eq!(malformed.reviewer_claim_epoch, 0);
        assert!(!malformed.reviewer_claim_is_current(
            "fresh-head",
            claim.epoch,
            "reviewer",
            claimed_at + Duration::minutes(1)
        ));
    }

    #[test]
    fn claim_reviewer_refuses_a_non_forward_deadline() {
        let claimed_at = Utc.with_ymd_and_hms(2026, 10, 27, 12, 0, 0).unwrap();
        for deadline_at in [claimed_at, claimed_at - Duration::seconds(1)] {
            let mut state = sample_state(229, "head-a");
            assert!(
                state
                    .claim_reviewer("head-a", "reviewer", claimed_at, deadline_at, claimed_at)
                    .is_none(),
                "deadline {deadline_at} is not after the claim"
            );
            assert_eq!(state.reviewer_claim_epoch, 0, "a refusal does not mutate");
            assert!(state.active_reviewer_claim.is_none());
        }
        // Control: one second forward is a valid claim.
        let mut state = sample_state(229, "head-a");
        assert!(
            state
                .claim_reviewer(
                    "head-a",
                    "reviewer",
                    claimed_at,
                    claimed_at + Duration::seconds(1),
                    claimed_at,
                )
                .is_some()
        );
    }

    /// A state holding an expired claim, which a new reviewer may reclaim
    /// unless the state is legacy or its epochs disagree.
    fn state_with_expired_claim(claimed_at: chrono::DateTime<Utc>) -> ShipState {
        let mut state = sample_state(230, "head-a");
        state
            .claim_reviewer(
                "head-a",
                "reviewer-a",
                claimed_at,
                claimed_at + Duration::minutes(5),
                claimed_at,
            )
            .expect("first claim");
        state
    }

    #[test]
    fn claim_reviewer_refuses_legacy_or_mismatched_epoch_state_with_an_active_claim() {
        let claimed_at = Utc.with_ymd_and_hms(2026, 10, 27, 12, 0, 0).unwrap();
        let later = claimed_at + Duration::minutes(10);
        let reclaim = |state: &mut ShipState| {
            state.claim_reviewer(
                "head-a",
                "reviewer-b",
                later,
                later + Duration::minutes(5),
                later,
            )
        };
        // Control: the expired claim is reclaimed with the next epoch.
        let mut control = state_with_expired_claim(claimed_at);
        assert_eq!(reclaim(&mut control).expect("reclaim").epoch, 2);

        let mut legacy = state_with_expired_claim(claimed_at);
        legacy.schema_version = 1;
        assert!(reclaim(&mut legacy).is_none(), "legacy schema");

        let mut behind = state_with_expired_claim(claimed_at);
        behind.reviewer_claim_epoch = 0;
        assert!(
            reclaim(&mut behind).is_none(),
            "state epoch behind the claim"
        );

        let mut ahead = state_with_expired_claim(claimed_at);
        ahead.reviewer_claim_epoch = 5;
        assert!(
            reclaim(&mut ahead).is_none(),
            "state epoch ahead of the claim"
        );

        let mut zero = state_with_expired_claim(claimed_at);
        zero.reviewer_claim_epoch = 0;
        zero.active_reviewer_claim.as_mut().expect("claim").epoch = 0;
        assert!(reclaim(&mut zero).is_none(), "a zero-epoch active claim");
        for refused in [&legacy, &behind, &ahead, &zero] {
            assert_eq!(
                refused
                    .active_reviewer_claim
                    .as_ref()
                    .expect("claim kept")
                    .reviewer,
                "reviewer-a",
                "a refusal does not mutate"
            );
        }
    }

    #[test]
    fn reviewer_claim_fences_timeout_late_verdict_and_stale_epoch() {
        let claimed_at = Utc.with_ymd_and_hms(2026, 10, 27, 12, 0, 0).unwrap();
        let deadline_at = claimed_at + Duration::minutes(5);
        let mut state = sample_state(225, "head-a");

        let first = state
            .claim_reviewer("head-a", "reviewer-a", claimed_at, deadline_at, claimed_at)
            .expect("current head can be claimed");
        assert_eq!(first.epoch, 1);
        assert!(state.reviewer_claim_is_current(
            "head-a",
            first.epoch,
            "reviewer-a",
            claimed_at + Duration::minutes(1)
        ));
        assert!(
            !state.reviewer_claim_is_current("head-a", first.epoch, "reviewer-a", deadline_at),
            "a verdict at the exclusive deadline is late"
        );

        assert!(
            state
                .claim_reviewer(
                    "head-a",
                    "reviewer-b",
                    deadline_at - Duration::seconds(1),
                    deadline_at + Duration::minutes(5),
                    deadline_at - Duration::seconds(1),
                )
                .is_none()
        );
        assert!(
            state
                .claim_reviewer(
                    "head-a",
                    "reviewer-b",
                    deadline_at + Duration::seconds(1),
                    deadline_at + Duration::minutes(5),
                    deadline_at - Duration::seconds(1),
                )
                .is_none(),
            "a future-dated claim cannot bypass an unexpired claim"
        );
        let second = state
            .claim_reviewer(
                "head-a",
                "reviewer-b",
                deadline_at + Duration::seconds(1),
                deadline_at + Duration::minutes(5),
                deadline_at + Duration::seconds(1),
            )
            .expect("an expired claim can be reclaimed");
        assert_eq!(second.epoch, 2);
        assert!(
            !state.reviewer_claim_is_current("head-a", first.epoch, "reviewer-a", deadline_at),
            "the replaced reviewer cannot publish a late verdict"
        );
        assert!(state.reviewer_claim_is_current(
            "head-a",
            second.epoch,
            "reviewer-b",
            deadline_at + Duration::minutes(1)
        ));
        assert!(!state.reviewer_claim_is_current(
            "head-a",
            second.epoch,
            "reviewer-a",
            deadline_at + Duration::minutes(1)
        ));
        assert!(!state.revoke_reviewer_claim("head-a", first.epoch, "reviewer-a"));
        assert!(!state.revoke_reviewer_claim("head-a", second.epoch, "reviewer-a"));
        assert!(state.revoke_reviewer_claim("head-a", second.epoch, "reviewer-b"));
        assert_eq!(state.reviewer_claim_epoch, 3);
        assert!(state.active_reviewer_claim.is_none());
        assert!(!state.reviewer_claim_is_current(
            "head-a",
            second.epoch,
            "reviewer-b",
            deadline_at + Duration::minutes(1)
        ));
    }

    #[test]
    fn reviewer_claim_rejects_wrong_head_without_mutating_fence() {
        let now = Utc.with_ymd_and_hms(2026, 10, 27, 12, 0, 0).unwrap();
        let mut state = sample_state(226, "head-a");
        assert!(
            state
                .claim_reviewer("head-b", "reviewer", now, now + Duration::minutes(5), now)
                .is_none()
        );
        assert!(
            state
                .claim_reviewer(
                    "head-a",
                    "reviewer",
                    now + Duration::seconds(1),
                    now + Duration::minutes(5),
                    now,
                )
                .is_none()
        );
        assert_eq!(state.reviewer_claim_epoch, 0);
        assert!(state.active_reviewer_claim.is_none());
    }

    #[test]
    fn save_is_atomic_and_leaves_no_named_tempfiles() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        store.save(&sample_state(55, "abc")).expect("save");
        let strays = fs::read_dir(store.path())
            .expect("read dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with('.'))
            .collect::<Vec<_>>();
        assert!(strays.is_empty(), "unexpected temp files: {strays:?}");
    }

    #[test]
    fn pr_lock_preserves_two_handle_mutations() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(ShipStateStore::new(temp.path().join("ship")).expect("store"));
        store.save(&sample_state(77, "abc")).expect("save");
        let writer = Arc::clone(&store);
        let (started_tx, started_rx) = mpsc::channel();

        let handle = store
            .with_pr_state_locked(77, |state| {
                let handle = thread::spawn(move || {
                    started_tx.send(()).expect("started");
                    writer
                        .with_pr_state_locked(77, |state| {
                            let state = state.as_mut().expect("state");
                            state.upsert_run(sample_run("linux", "222"));
                            Ok(())
                        })
                        .expect("update linux");
                });
                started_rx.recv().expect("started received");
                thread::sleep(StdDuration::from_millis(50));
                let state = state.as_mut().expect("state");
                state.upsert_run(sample_run("mac", "111"));
                Ok(handle)
            })
            .expect("locked mutation");
        handle.join().expect("writer thread");

        let state = store.get(77).expect("state");
        assert_eq!(
            state.get_run("mac").map(|run| run.run_id.as_str()),
            Some("111")
        );
        assert_eq!(
            state.get_run("linux").map(|run| run.run_id.as_str()),
            Some("222")
        );
    }

    #[test]
    fn same_pr_number_is_isolated_across_pulp_forge_and_vellum() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let identities = [
            ("Generous-Corp/pulp", "pulp"),
            ("Generous-Corp/forge", "forge"),
            ("Generous-Corp/vellum", "vellum"),
        ];

        for (repository, sha) in identities {
            store
                .save(&ShipState::new(
                    42,
                    repository,
                    "feature/shared",
                    "main",
                    sha,
                    "policy",
                ))
                .expect("save scoped state");
        }

        for (repository, sha) in identities {
            assert_eq!(
                store
                    .get_scoped(repository, 42)
                    .expect("scoped state")
                    .head_sha,
                sha
            );
        }
        assert!(
            store.get(42).is_none(),
            "number-only lookup must fail closed when repositories collide"
        );
        assert!(
            !store.state_path(42).exists(),
            "legacy state must fail closed when one PR number spans repositories"
        );
        assert_eq!(store.list_active().len(), identities.len());
    }

    #[test]
    fn same_pr_number_scoped_locks_do_not_block_other_repositories() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(ShipStateStore::new(temp.path().join("ship")).expect("store"));
        let pulp_lock = store
            .lock_pr_scoped("Generous-Corp/pulp", 42)
            .expect("pulp lock");
        let forge_store = Arc::clone(&store);
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let _forge_lock = forge_store
                .lock_pr_scoped("Generous-Corp/forge", 42)
                .expect("forge lock");
            acquired_tx.send(()).expect("acquired");
        });

        acquired_rx
            .recv_timeout(StdDuration::from_secs(1))
            .expect("Forge lock must not wait for Pulp's same-number PR");
        drop(pulp_lock);
        handle.join().expect("lock thread");
    }

    #[test]
    fn concurrent_cross_repository_saves_remove_ambiguous_legacy_mirror() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(ShipStateStore::new(temp.path().join("ship")).expect("store"));
        let start = Arc::new(Barrier::new(3));
        let mut workers = Vec::new();
        for (repository, sha) in [
            ("Generous-Corp/pulp", "pulp"),
            ("Generous-Corp/forge", "forge"),
        ] {
            let worker_store = Arc::clone(&store);
            let worker_start = Arc::clone(&start);
            workers.push(thread::spawn(move || {
                let state = ShipState::new(42, repository, "feature/shared", "main", sha, "policy");
                worker_start.wait();
                worker_store.save(&state).expect("scoped save");
            }));
        }
        start.wait();
        for worker in workers {
            worker.join().expect("save worker");
        }

        assert!(store.get_scoped("Generous-Corp/pulp", 42).is_some());
        assert!(store.get_scoped("Generous-Corp/forge", 42).is_some());
        assert!(
            !store.state_path(42).exists(),
            "legacy mirror must not select one repository after a concurrent collision"
        );
        assert!(store.collision_marker_path(42).exists());
    }

    #[test]
    fn collision_fence_rejects_a_recreated_legacy_state() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let mut pulp = ShipState::new(
            42,
            "Generous-Corp/pulp",
            "feature/shared",
            "main",
            "pulp-scoped",
            "policy",
        );
        pulp.update_evidence("mac", "pass");
        store.save(&pulp).expect("save Pulp state");
        store
            .save(&ShipState::new(
                42,
                "Generous-Corp/forge",
                "feature/shared",
                "main",
                "forge-scoped",
                "policy",
            ))
            .expect("save Forge state");

        let mut recreated = ShipState::new(
            42,
            "Generous-Corp/pulp",
            "feature/shared",
            "main",
            "pulp-legacy-recreated",
            "policy",
        );
        recreated.updated_at = Utc::now() + chrono::Duration::minutes(1);
        let legacy_lock = store.lock_pr(42).expect("legacy writer lock");
        store
            .save_locked(&recreated, &legacy_lock)
            .expect("old binary recreates legacy state");
        drop(legacy_lock);

        let active = store
            .get_scoped("Generous-Corp/pulp", 42)
            .expect("scoped Pulp state");
        assert_eq!(active.head_sha, "pulp-scoped");
        assert_eq!(
            active.evidence_snapshot.get("mac").map(String::as_str),
            Some("pass")
        );
        assert_eq!(
            store
                .list_active()
                .into_iter()
                .find(|state| same_repository(&state.repo, "Generous-Corp/pulp"))
                .expect("listed Pulp state")
                .head_sha,
            "pulp-scoped"
        );

        fs::remove_file(store.state_path_scoped("Generous-Corp/pulp", 42))
            .expect("simulate missing scoped state");
        assert!(
            store.get_scoped("Generous-Corp/pulp", 42).is_none(),
            "collision fence must reject a recreated legacy fallback"
        );

        store.save(&active).expect("resave scoped state");
        assert!(!store.state_path(42).exists());
        assert!(store.collision_marker_path(42).exists());

        store
            .archive_scoped("Generous-Corp/forge", 42)
            .expect("archive Forge state");
        assert!(!store.collision_marker_path(42).exists());
        assert_eq!(
            store
                .get(42)
                .expect("unambiguous compatibility state")
                .head_sha,
            "pulp-scoped"
        );
    }

    #[test]
    fn scoped_lock_fences_legacy_writer_for_full_operation() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(ShipStateStore::new(temp.path().join("ship")).expect("store"));
        let scoped_lock = store
            .lock_pr_scoped("Generous-Corp/pulp", 42)
            .expect("scoped lock");
        let legacy_store = Arc::clone(&store);
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let _legacy_lock = legacy_store.lock_pr(42).expect("legacy lock");
            acquired_tx.send(()).expect("acquired");
        });

        assert!(
            acquired_rx
                .recv_timeout(StdDuration::from_millis(50))
                .is_err(),
            "legacy writer bypassed the scoped operation's compatibility fence"
        );
        drop(scoped_lock);
        acquired_rx
            .recv_timeout(StdDuration::from_secs(1))
            .expect("legacy writer proceeds after scoped operation");
        handle.join().expect("lock thread");
    }

    #[test]
    fn scoped_lock_migrates_only_matching_legacy_repository() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let legacy = sample_state(91, "legacy");
        let legacy_lock = store.lock_pr(91).expect("legacy lock");
        store
            .save_locked(&legacy, &legacy_lock)
            .expect("legacy save");
        drop(legacy_lock);

        assert!(store.get_scoped("Generous-Corp/forge", 91).is_none());
        assert!(store.state_path(91).exists());

        let migrated = store
            .get_scoped("DANIELRAFFEL/PULP", 91)
            .expect("matching legacy state");
        assert_eq!(migrated.head_sha, "legacy");
        assert_eq!(
            ShipStateStore::get_unlocked_path(&store.state_path(91))
                .expect("legacy compatibility mirror")
                .head_sha,
            "legacy"
        );
        assert!(store.state_path_scoped("danielraffel/pulp", 91).exists());
    }

    #[test]
    fn first_colliding_scoped_write_preserves_mismatched_legacy_state() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let legacy = sample_state(93, "pulp-legacy");
        let legacy_lock = store.lock_pr(93).expect("legacy lock");
        store
            .save_locked(&legacy, &legacy_lock)
            .expect("legacy save");
        drop(legacy_lock);

        let forge = ShipState::new(
            93,
            "Generous-Corp/forge",
            "feature/shared",
            "main",
            "forge-new",
            "policy",
        );
        store.save(&forge).expect("colliding scoped save");

        assert_eq!(
            store
                .get_scoped("danielraffel/pulp", 93)
                .expect("preserved Pulp state")
                .head_sha,
            "pulp-legacy"
        );
        assert_eq!(
            store
                .get_scoped("Generous-Corp/forge", 93)
                .expect("new Forge state")
                .head_sha,
            "forge-new"
        );
        assert!(
            !store.state_path(93).exists(),
            "legacy mirror must be removed after preserving both repositories"
        );
    }

    #[test]
    fn scoped_lock_reconciles_newer_legacy_update_under_compatibility_fence() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let mut scoped = sample_state(92, "scoped-old");
        scoped.updated_at = Utc::now() - chrono::Duration::minutes(2);
        store.save(&scoped).expect("scoped save");

        let mut legacy = scoped.clone();
        legacy.head_sha = "legacy-new".to_owned();
        legacy.updated_at = Utc::now();
        let legacy_lock = store.lock_pr(92).expect("legacy lock");
        store
            .save_locked(&legacy, &legacy_lock)
            .expect("mixed-version legacy save");
        drop(legacy_lock);

        assert_eq!(
            store.get(92).expect("newest unscoped state").head_sha,
            "legacy-new",
            "compatibility reads must not let an older scoped mirror hide a newer legacy write"
        );

        let active = store
            .get_scoped("danielraffel/pulp", 92)
            .expect("newest state remains active");
        assert_eq!(active.head_sha, "legacy-new");
        assert_eq!(
            ShipStateStore::get_unlocked_path(&store.state_path(92))
                .expect("legacy compatibility mirror")
                .head_sha,
            "legacy-new"
        );
    }

    #[test]
    fn touch_and_sha_drift_behave_as_expected() {
        let mut state = sample_state(1, "abc");
        let original = Utc
            .with_ymd_and_hms(2026, 1, 1, 0, 0, 0)
            .single()
            .expect("valid date");
        state.updated_at = original;
        state.touch();
        assert!(state.updated_at >= original);
        assert!(!state.is_sha_drift("abc"));
        assert!(state.is_sha_drift("def"));
    }

    #[test]
    fn archive_and_replace_clears_prior_abandonment() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let mut state = sample_state(7, "abc");
        state.mark_abandoned(AbandonRecord {
            reason: "orphaned".to_owned(),
            evidence: "queue_stale".to_owned(),
            stalled_minutes: 90,
            job_id: Some("job-1".to_owned()),
            abandoned_at: Utc::now(),
        });
        store.save(&state).expect("save");

        let fresh = store
            .archive_and_replace(&state, None)
            .expect("archive + fresh attempt");
        assert!(
            !fresh.is_abandoned(),
            "a fresh attempt must not inherit the abandonment marker"
        );
    }

    #[test]
    fn work_item_registration_is_durable_and_idempotent() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let key = WorkItemKey {
            repository: "owner/repo".to_owned(),
            base: "main".to_owned(),
            work_kind: "repair".to_owned(),
            external_id: "task-1".to_owned(),
        };
        let now = Utc::now();
        let first = store
            .register_work_item(key.clone(), "work-item/v1", "fleet/v1", "idem-1", now)
            .expect("register");
        let second = store
            .register_work_item(
                key.clone(),
                "work-item/v1",
                "fleet/v1",
                "idem-1",
                now + chrono::Duration::seconds(1),
            )
            .expect("idempotent register");
        assert_eq!(first, second);

        // A fresh store instance models a controller restart.
        let restarted = ShipStateStore::new(temp.path().join("ship")).expect("restart");
        assert_eq!(restarted.get_work_item(&key).expect("load"), Some(first));
    }

    #[test]
    fn work_item_registration_rejects_protocol_or_capability_drift() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let key = WorkItemKey {
            repository: "owner/repo".to_owned(),
            base: "main".to_owned(),
            work_kind: "review".to_owned(),
            external_id: "pr-42".to_owned(),
        };
        let now = Utc::now();
        store
            .register_work_item(key.clone(), "work-item/v1", "fleet/v1", "idem-42", now)
            .expect("register");
        assert!(
            store
                .register_work_item(key.clone(), "work-item/v2", "fleet/v1", "idem-42", now)
                .is_err()
        );
        assert!(
            store
                .register_work_item(key, "work-item/v1", "fleet/v2", "idem-42", now)
                .is_err()
        );
    }

    #[test]
    fn work_item_registration_rejects_idempotency_drift_and_preserves_corruption() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let key = WorkItemKey {
            repository: "owner/repo".to_owned(),
            base: "main".to_owned(),
            work_kind: "repair".to_owned(),
            external_id: "task-idem".to_owned(),
        };
        let now = Utc::now();
        store
            .register_work_item(key.clone(), "work-item/v1", "fleet/v1", "idem-a", now)
            .expect("register");
        assert!(
            store
                .register_work_item(key.clone(), "work-item/v1", "fleet/v1", "idem-b", now)
                .is_err()
        );
        let path = store.work_item_path(&key);
        fs::write(&path, b"{not-json").expect("corrupt record");
        assert!(
            store
                .register_work_item(key, "work-item/v1", "fleet/v1", "idem-a", now)
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(path).expect("record remains"),
            "{not-json"
        );
    }

    #[test]
    fn work_item_rejects_noncanonical_keys_and_unknown_schema() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let invalid = WorkItemKey {
            repository: "Owner/Repo".to_owned(),
            base: "main".to_owned(),
            work_kind: "repair".to_owned(),
            external_id: "task".to_owned(),
        };
        assert!(
            store
                .register_work_item(invalid, "work-item/v1", "fleet/v1", "idem", Utc::now())
                .is_err()
        );

        let key = WorkItemKey {
            repository: "owner/repo".to_owned(),
            base: "main".to_owned(),
            work_kind: "repair".to_owned(),
            external_id: "task-schema".to_owned(),
        };
        let now = Utc::now();
        store
            .register_work_item(key.clone(), "work-item/v1", "fleet/v1", "idem", now)
            .expect("register");
        let path = store.work_item_path(&key);
        let mut value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("record")).expect("json");
        value["schema_version"] = serde_json::json!(99);
        fs::write(&path, serde_json::to_vec(&value).expect("json")).expect("unsupported schema");
        let error = store
            .get_work_item(&key)
            .expect_err("unknown schema must fail closed");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn work_item_claim_requires_matching_capability_and_cas_version() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let key = WorkItemKey {
            repository: "owner/repo".to_owned(),
            base: "main".to_owned(),
            work_kind: "review".to_owned(),
            external_id: "task-cap".to_owned(),
        };
        let now = Utc::now();
        store
            .register_work_item(key.clone(), "work-item/v1", "fleet/v1", "idem", now)
            .expect("register");
        let owner = WorkItemOwner {
            host: "m3".to_owned(),
            session: "session".to_owned(),
            epoch: 0,
            expires_at: now + chrono::Duration::minutes(5),
            capability_version: "fleet/old".to_owned(),
        };
        assert!(store.claim_work_item(&key, owner.clone(), 1, now).is_err());
        assert!(
            store
                .claim_work_item(
                    &key,
                    WorkItemOwner {
                        capability_version: "fleet/v1".to_owned(),
                        ..owner
                    },
                    2,
                    now
                )
                .is_err()
        );
    }

    #[test]
    fn expired_owner_cannot_checkpoint_until_reclaimed() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let key = WorkItemKey {
            repository: "owner/repo".to_owned(),
            base: "main".to_owned(),
            work_kind: "repair".to_owned(),
            external_id: "task-expiry".to_owned(),
        };
        let now = Utc::now();
        store
            .register_work_item(key.clone(), "work-item/v1", "fleet/v1", "idem", now)
            .expect("register");
        let claimed = store
            .claim_work_item(
                &key,
                WorkItemOwner {
                    host: "m3".to_owned(),
                    session: "session".to_owned(),
                    epoch: 0,
                    expires_at: now + chrono::Duration::seconds(1),
                    capability_version: "fleet/v1".to_owned(),
                },
                1,
                now,
            )
            .expect("claim");
        let checkpoint = WorkItemCheckpoint {
            generation: claimed.generation,
            head_or_input_digest: "sha256:input".to_owned(),
            completed_steps: vec!["registered".to_owned()],
            next_action: "continue".to_owned(),
            blockers: vec![],
            remote_receipt: None,
        };
        assert!(
            store
                .checkpoint_work_item(
                    &key,
                    claimed.owner.expect("owner").epoch,
                    checkpoint,
                    claimed.state_version,
                    now + chrono::Duration::seconds(2),
                )
                .is_err()
        );
    }

    #[test]
    fn concurrent_claims_allow_only_one_expected_version() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("ship");
        let store = ShipStateStore::new(root.clone()).expect("store");
        let key = WorkItemKey {
            repository: "owner/repo".to_owned(),
            base: "main".to_owned(),
            work_kind: "review".to_owned(),
            external_id: "task-race".to_owned(),
        };
        let now = Utc::now();
        store
            .register_work_item(key.clone(), "work-item/v1", "fleet/v1", "idem", now)
            .expect("register");
        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for session in ["a", "b"] {
            let store = ShipStateStore::new(root.clone()).expect("store");
            let key = key.clone();
            let barrier = Arc::clone(&barrier);
            let session = session.to_owned();
            handles.push(thread::spawn(move || {
                barrier.wait();
                store
                    .claim_work_item(
                        &key,
                        WorkItemOwner {
                            host: "m3".to_owned(),
                            session,
                            epoch: 0,
                            expires_at: now + chrono::Duration::minutes(5),
                            capability_version: "fleet/v1".to_owned(),
                        },
                        1,
                        now,
                    )
                    .is_ok()
            }));
        }
        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("claim thread"))
            .collect();
        assert_eq!(results.iter().filter(|result| **result).count(), 1);
        assert_eq!(results.iter().filter(|result| !**result).count(), 1);
    }

    #[test]
    fn work_item_checkpoint_rejects_stale_owner_after_reclaim() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let key = WorkItemKey {
            repository: "owner/repo".to_owned(),
            base: "main".to_owned(),
            work_kind: "repair".to_owned(),
            external_id: "task-epoch".to_owned(),
        };
        let now = Utc::now();
        store
            .register_work_item(key.clone(), "work-item/v1", "fleet/v1", "idem", now)
            .expect("register");
        let first = store
            .claim_work_item(
                &key,
                WorkItemOwner {
                    host: "m1".to_owned(),
                    session: "a".to_owned(),
                    epoch: 0,
                    expires_at: now,
                    capability_version: "fleet/v1".to_owned(),
                },
                1,
                now,
            )
            .expect("first claim");
        let first_epoch = first.owner.as_ref().expect("owner").epoch;
        let second = store
            .claim_work_item(
                &key,
                WorkItemOwner {
                    host: "m3".to_owned(),
                    session: "b".to_owned(),
                    epoch: 0,
                    expires_at: now + chrono::Duration::minutes(5),
                    capability_version: "fleet/v1".to_owned(),
                },
                2,
                now + chrono::Duration::seconds(1),
            )
            .expect("reclaim after expiry");
        let second_epoch = second.owner.as_ref().expect("owner").epoch;
        assert!(second_epoch > first_epoch);
        let checkpoint = WorkItemCheckpoint {
            generation: second.generation,
            head_or_input_digest: "sha256:input".to_owned(),
            completed_steps: vec!["registered".to_owned()],
            next_action: "continue".to_owned(),
            blockers: vec![],
            remote_receipt: None,
        };
        assert!(
            store
                .checkpoint_work_item(&key, first_epoch, checkpoint.clone(), 2, now)
                .is_err()
        );
        assert!(
            store
                .checkpoint_work_item(&key, second_epoch, checkpoint, 3, now)
                .is_ok()
        );
    }

    #[test]
    fn live_lease_refuses_a_second_claim_that_has_the_current_state_version() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let key = WorkItemKey {
            repository: "owner/repo".to_owned(),
            base: "main".to_owned(),
            work_kind: "repair".to_owned(),
            external_id: "task-live-lease".to_owned(),
        };
        let now = Utc::now();
        store
            .register_work_item(key.clone(), "work-item/v1", "fleet/v1", "idem", now)
            .expect("register");
        let owner = |host: &str, session: &str| WorkItemOwner {
            host: host.to_owned(),
            session: session.to_owned(),
            epoch: 0,
            expires_at: now + chrono::Duration::minutes(5),
            capability_version: "fleet/v1".to_owned(),
        };
        let claimed = store
            .claim_work_item(&key, owner("m1", "a"), 1, now)
            .expect("first claim");
        // The second claimer holds the current state version, so only the
        // live-lease check can refuse it; the version check would pass.
        let error = store
            .claim_work_item(
                &key,
                owner("m3", "b"),
                claimed.state_version,
                now + chrono::Duration::seconds(1),
            )
            .expect_err("a live lease must not be replaced");
        assert_eq!(error.to_string(), "work item is already claimed");
        let after = store.get_work_item(&key).expect("read").expect("item");
        assert_eq!(after.owner.as_ref().expect("owner").session, "a");
        assert_eq!(after.state_version, claimed.state_version);
    }

    #[test]
    fn stale_epoch_checkpoint_is_refused_even_with_the_current_state_version() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let key = WorkItemKey {
            repository: "owner/repo".to_owned(),
            base: "main".to_owned(),
            work_kind: "repair".to_owned(),
            external_id: "task-epoch-current-version".to_owned(),
        };
        let now = Utc::now();
        store
            .register_work_item(key.clone(), "work-item/v1", "fleet/v1", "idem", now)
            .expect("register");
        let first = store
            .claim_work_item(
                &key,
                WorkItemOwner {
                    host: "m1".to_owned(),
                    session: "a".to_owned(),
                    epoch: 0,
                    expires_at: now,
                    capability_version: "fleet/v1".to_owned(),
                },
                1,
                now,
            )
            .expect("first claim");
        let first_epoch = first.owner.as_ref().expect("owner").epoch;
        let second = store
            .claim_work_item(
                &key,
                WorkItemOwner {
                    host: "m3".to_owned(),
                    session: "b".to_owned(),
                    epoch: 0,
                    expires_at: now + chrono::Duration::minutes(5),
                    capability_version: "fleet/v1".to_owned(),
                },
                first.state_version,
                now + chrono::Duration::seconds(1),
            )
            .expect("reclaim after expiry");
        assert!(second.owner.as_ref().expect("owner").epoch > first_epoch);
        let checkpoint = WorkItemCheckpoint {
            generation: second.generation,
            head_or_input_digest: "sha256:input".to_owned(),
            completed_steps: vec!["registered".to_owned()],
            next_action: "continue".to_owned(),
            blockers: vec![],
            remote_receipt: None,
        };
        // The stale owner sends the current state version and an unexpired
        // clock, so the version, expiry and generation checks all pass and
        // only the epoch fence can refuse the write.
        let error = store
            .checkpoint_work_item(
                &key,
                first_epoch,
                checkpoint,
                second.state_version,
                now + chrono::Duration::seconds(2),
            )
            .expect_err("a stale owner must not write after a reclaim");
        assert_eq!(error.to_string(), "stale or missing work-item owner epoch");
        let after = store.get_work_item(&key).expect("read").expect("item");
        assert!(after.checkpoint.is_none());
        assert_eq!(after.state_version, second.state_version);
    }
}
