//! Durable daemon ownership for queued execution workers.
//!
//! The supervisor deliberately never replays a job that reached `Running`.
//! A verified live worker may be adopted after daemon restart; otherwise a
//! stale running job becomes an explicit `UNCERTAIN` terminal outcome.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::fs::{self, OpenOptions};
use std::io;
#[cfg(unix)]
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration as StdDuration, Instant};

use chrono::{Duration, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::daemon_worker_capacity::{DaemonWorkerCapacity, DaemonWorkerClaim};
use crate::execution_termination::{TerminationAction, TerminationPhase, TerminationStore};
use crate::host_pool::{HostPoolLeaseError, HostPoolLeaseStore, default_lease_path};
use crate::identity::RuntimeMode;
use crate::job::{
    CancellationCause, CancellationProof, DEFAULT_RUNNING_JOB_STALE_SECONDS, Job, JobStatus,
};
use crate::queue::{Queue, QueueDeferredRequeue, QueueError, QueuePendingCancellation};
use crate::queue_request::{
    QueueOutcomeStore, QueueRequestError, QueueRequestStore, QueuedExecutionEnvelope,
    QueuedExecutionKind, QueuedExecutionOutcome, QueuedExecutionOwner, QueuedExecutionRequest,
};
use crate::queue_scheduler::{AlreadyMergedCancellation, AlreadyMergedObserver};

use crate::checkout_schedule::{CheckoutSchedule, Jobs, Start, StartFence};
use crate::ship::persist_terminal_outcome;
use crate::worker_process_custody::{
    ProcessLiveness, related_process_inventory, related_process_inventory_since,
    terminate_child_tree as terminate_owned_child_tree,
};

/// Absolute deadline for daemon already-merged provider observations.
///
/// No provider lookup starts after this 10-second deadline, and each lookup is
/// capped at `min(remaining, 15s)`. Local git provenance/config/cancellation
/// I/O remains outside this provider-phase budget.
pub(crate) const MERGED_OBSERVATION_TICK_BUDGET: StdDuration = StdDuration::from_secs(10);
const RUNNING_OBSERVATION_RESERVE: StdDuration = StdDuration::from_secs(2);
const MAX_WORKERS: usize = 1;
/// A live foreground job reports every 15 seconds.
const FOREGROUND_SILENT_HOURS: i64 = 24;
const FOREGROUND_INVENTORY_WAIT: StdDuration = StdDuration::from_mins(10);
const MAX_METADATA_CONTROLLERS: usize = 4;

#[derive(Clone, Debug, Eq, PartialEq)]
enum WorkerObservation {
    Alive(WorkerReceipt),
    Dead,
    Unknown,
}

/// One durable worker identity used for restart adoption and PID-reuse defense.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkerReceipt {
    /// Queue job id.
    pub job_id: String,
    /// Unpredictable generation passed on the worker command line.
    pub generation: String,
    /// Worker process id.
    pub pid: u32,
    /// Worker launch timestamp.
    pub started_at: chrono::DateTime<Utc>,
    /// The host boot the worker started under ([`crate::boot_identity`]).
    /// `None` on receipts written before this field existed, and when the
    /// boot could not be read; such a receipt never proves a reboot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
}

/// Recorded on a job a reboot interrupted, and in its boot-requeue marker.
pub const BOOT_REQUEUE_REASON: &str = "interrupted: host reboot";

/// Machine-global key that opts a host in to the boot requeue.
pub const BOOT_REQUEUE_CONFIG_KEY: &str = "queue.boot_requeue.enabled";

/// Write-ahead record of one boot requeue, keyed by job id and dead boot.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct BootRequeueMarker {
    job_id: String,
    dead_boot_id: String,
    current_boot_id: String,
    state: BootRequeueState,
    recorded_at: chrono::DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum BootRequeueState {
    /// Written before any step; the steps after it are idempotent.
    Intent,
    /// The job is back in the queue; nothing more to do.
    Requeued,
}

/// Cross-process ownership transaction for worker receipt publication,
/// replacement, validation, and deletion.
pub(crate) struct WorkerReceiptOwnershipGuard(File);

impl Drop for WorkerReceiptOwnershipGuard {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

pub(crate) fn acquire_worker_receipt_ownership_lock(
    state_dir: &Path,
) -> io::Result<WorkerReceiptOwnershipGuard> {
    let worker_dir = state_dir.join("queue-workers");
    crate::writer_domain_lease::ensure_protected_dir_all(&worker_dir)?;
    let lock_path = worker_dir.join(".ownership.lock");
    let writer_domain = crate::writer_domain_lease::acquire_for_protected_creation(&lock_path)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)?;
    drop(writer_domain);
    FileExt::lock_exclusive(&file)?;
    Ok(WorkerReceiptOwnershipGuard(file))
}

/// Errors surfaced by one supervisor tick.
#[derive(Debug)]
pub enum SupervisorError {
    /// Queue state failed.
    Queue(QueueError),
    /// Request-envelope state failed.
    Request(QueueRequestError),
    /// Worker process or receipt I/O failed.
    Io(io::Error),
    /// Host-pool lease state failed.
    HostPool(HostPoolLeaseError),
    /// Terminal-outcome persistence failed.
    Outcome(String),
}

impl std::fmt::Display for SupervisorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Queue(error) => write!(formatter, "{error}"),
            Self::Request(error) => write!(formatter, "{error}"),
            Self::Io(error) => write!(formatter, "execution supervisor I/O failed: {error}"),
            Self::HostPool(error) => write!(formatter, "execution supervisor {error}"),
            Self::Outcome(error) => write!(formatter, "execution outcome failed: {error}"),
        }
    }
}

impl std::error::Error for SupervisorError {}
impl From<QueueError> for SupervisorError {
    fn from(value: QueueError) -> Self {
        Self::Queue(value)
    }
}
impl From<QueueRequestError> for SupervisorError {
    fn from(value: QueueRequestError) -> Self {
        Self::Request(value)
    }
}
impl From<io::Error> for SupervisorError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}
impl From<HostPoolLeaseError> for SupervisorError {
    fn from(value: HostPoolLeaseError) -> Self {
        Self::HostPool(value)
    }
}

/// Same-host daemon supervisor. Dropping it never signals workers.
pub struct ExecutionSupervisor {
    binary: PathBuf,
    mode: RuntimeMode,
    global_dir: PathBuf,
    state_dir: PathBuf,
    children: BTreeMap<String, Child>,
    merge_observers: BTreeMap<PathBuf, (AlreadyMergedObserver, String)>,
    /// Foreground cancel-requested observers, kept across ticks so the
    /// observer's re-observe cache bounds provider calls. The set records
    /// job ids whose checkout provenance already validated for this cwd.
    foreground_observers: BTreeMap<PathBuf, (AlreadyMergedObserver, BTreeSet<String>)>,
    merge_observer_cwd_cursor: Option<PathBuf>,
    /// When to look at the checkouts of daemon jobs and of cancelled foreground jobs again.
    daemon_looks: CheckoutSchedule,
    foreground_looks: CheckoutSchedule,
    /// Last inventory look at a silent foreground job that did not end it: a related process
    /// lives, or the inventory could not be read.
    foreground_inventory_looks: BTreeMap<String, Instant>,
    start_fence: StartFence,
    /// Merges that GitHub reported, of waiting and of running jobs, until the queue has recorded
    /// them. Another process can hold its lock, and the next look may be minutes away.
    merged_pending: Vec<AlreadyMergedCancellation>,
    merged_running: Vec<AlreadyMergedCancellation>,
    next_queue_absent_recovery: std::time::Instant,
    queue_absent_recovery_in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// This host's current boot ([`crate::boot_identity::current`]).
    boot_id: Option<String>,
    /// Whether the start-up boot pass has completed for this supervisor.
    boot_pass_done: bool,
    /// Test-only replacement for the machine-global opt-in.
    boot_requeue_override: Option<bool>,
    /// Test-only crash point: fail right after the intent marker is written.
    #[cfg(test)]
    crash_after_intent: bool,
}

type ForegroundMergedShipJobsByCwd = MergedShipJobsByCwd;
type MergedFetchOverride<'a> =
    &'a mut dyn FnMut(&str, u64, StdDuration) -> crate::gh::MergedPrObservation;
type MergedShipJobsByCwd = BTreeMap<PathBuf, Vec<(Job, crate::queue_request::ExecutionProvenance)>>;

struct QueueAbsentRecoveryFlight(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for QueueAbsentRecoveryFlight {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

impl ExecutionSupervisor {
    /// Construct a supervisor for one durable state root.
    #[must_use]
    pub fn new(
        binary: PathBuf,
        mode: RuntimeMode,
        global_dir: PathBuf,
        state_dir: PathBuf,
    ) -> Self {
        Self {
            binary,
            mode,
            global_dir,
            state_dir,
            children: BTreeMap::new(),
            merge_observers: BTreeMap::new(),
            foreground_observers: BTreeMap::new(),
            merge_observer_cwd_cursor: None,
            daemon_looks: CheckoutSchedule::default(),
            foreground_looks: CheckoutSchedule::default(),
            foreground_inventory_looks: BTreeMap::new(),
            start_fence: StartFence::default(),
            merged_pending: Vec::new(),
            merged_running: Vec::new(),
            next_queue_absent_recovery: std::time::Instant::now(),
            queue_absent_recovery_in_flight: std::sync::Arc::new(
                std::sync::atomic::AtomicBool::new(false),
            ),
            boot_id: crate::boot_identity::current(),
            boot_pass_done: false,
            boot_requeue_override: None,
            #[cfg(test)]
            crash_after_intent: false,
        }
    }

    /// Replace the boot identity, for tests that simulate a reboot.
    #[cfg(test)]
    pub(crate) fn with_boot_id(mut self, boot_id: Option<&str>) -> Self {
        self.boot_id = boot_id.map(str::to_owned);
        self.boot_requeue_override = Some(true);
        self
    }

    /// Replace the machine-global opt-in, for tests.
    #[cfg(test)]
    pub(crate) fn with_boot_requeue(mut self, enabled: bool) -> Self {
        self.boot_requeue_override = Some(enabled);
        self
    }

    /// Reconcile worker ownership and admit safe pending jobs.
    pub fn tick(&mut self) -> Result<(), SupervisorError> {
        crate::writer_domain_lease::ensure_protected_dir_all(&self.worker_dir())?;
        // First, before any sweep can retire a receipt: a receipt from an
        // earlier boot is the only proof that its worker died in a reboot.
        if !self.boot_pass_done {
            self.requeue_jobs_interrupted_by_reboot()?;
            self.boot_pass_done = true;
        }
        // Local custody recovery must never wait behind repository-wide git
        // provenance scans or provider observation.  A cancellation already
        // present at tick entry is handled before any potentially expensive
        // merged-job observation; newly observed merges are consumed on the
        // next bounded tick.
        self.reconcile_terminal_outcomes()?;
        self.reconcile_finalized_termination_transactions()?;
        self.terminate_cancelled_workers()?;
        self.terminate_deferred_workers()?;
        self.reconcile_finalized_termination_transactions()?;
        // Drop exited children from the in-memory ownership map before queue-
        // absence recovery checks receipts. Otherwise a stale child-map entry
        // preserves its dead receipt during the recovery preflight and can
        // turn already-dead ownership into a durable needs-agent fence.
        self.reap_owned_children()?;
        self.recover_queue_absent()?;
        self.sweep_terminal_receipts()?;
        // Keep merge observation ahead of admission so already-merged pending
        // work is never launched, but behind custody repair so a slow git or
        // provider probe cannot starve an existing cancellation.
        self.observe_merged_ship_jobs()?;
        self.reconcile_receiptless_merged_cancellations()?;
        self.terminate_cancelled_workers()?;
        let unknown_worker = self.reconcile_running()?;
        if !unknown_worker {
            self.heartbeat_running_worker_capacity()?;
            self.admit_pending()?;
        }
        Ok(())
    }

    /// Finish a cancellation that has an authenticated exact-head merge proof
    /// but no worker receipt. This is the narrow case where releasing a
    /// foreground claim is safe: GitHub proves the external effect already
    /// happened, the request remains fenced by the queue CAS, and a fresh
    /// process/cwd inventory proves no worker tree is still running.
    fn reconcile_receiptless_merged_cancellations(&self) -> Result<(), SupervisorError> {
        let mut queue = Queue::new(&self.state_dir)?;
        let request_store = QueueRequestStore::new(&self.state_dir)?;
        for job in queue.get_running()? {
            if job.cancel_requested_at.is_none()
                || !job.is_stale_running(
                    Utc::now(),
                    Duration::seconds(DEFAULT_RUNNING_JOB_STALE_SECONDS),
                )
                || !job.cancellation_proof.as_ref().is_some_and(|proof| {
                    proof.cause == CancellationCause::AlreadyMerged && proof.head_sha == job.sha
                })
                || self.receipt_path(&job.id).exists()
                || TerminationStore::new(&self.state_dir)
                    .load(&job.id)?
                    .is_some()
            {
                continue;
            }
            let Some(envelope) = request_store.load(&job.id)? else {
                continue;
            };
            if envelope.job_id != job.id
                || !matches!(envelope.request, QueuedExecutionRequest::Ship(_))
            {
                continue;
            }
            let Ok(related) = related_process_inventory(&job.id, &envelope.cwd) else {
                // A failed inventory is not evidence that the worker tree is
                // gone. Leave the cancellation running and retry on the next
                // supervisor tick; one unavailable OS probe must not prevent
                // unrelated heartbeats, termination, or admission work.
                continue;
            };
            if !related.is_empty() {
                continue;
            }
            let expected_jobs = queue.get_all()?;
            let proof = job
                .cancellation_proof
                .clone()
                .expect("checked authenticated merge proof");
            let Some(cancelled) = queue.finalize_audited_receiptless_cancel(
                &expected_jobs,
                &job,
                crate::queue::ALREADY_MERGED_CANCEL_REASON.to_owned(),
                proof,
            )?
            else {
                continue;
            };
            persist_terminal_outcome(&cancelled, &self.state_dir)
                .map_err(|error| SupervisorError::Outcome(error.to_string()))?;
            self.release_host_pool_leases(&job.id)?;
            break;
        }
        Ok(())
    }

    fn recover_queue_absent(&mut self) -> Result<(), SupervisorError> {
        let now = std::time::Instant::now();
        if now < self.next_queue_absent_recovery {
            return Ok(());
        }
        if self
            .queue_absent_recovery_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(());
        }

        // Recovery treats any receipt for the ship as unresolved ownership.
        // Remove receipts whose exact process generation is already proven
        // dead before the detached sweep can turn that transient evidence into
        // a durable needs-agent fence. Live, malformed, and otherwise unknown
        // receipts remain in place and continue to block replay fail-closed.
        self.sweep_terminal_receipts()?;

        self.next_queue_absent_recovery = now + StdDuration::from_mins(1);
        if self
            .queue_absent_recovery_in_flight
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return Ok(());
        }
        let in_flight = std::sync::Arc::clone(&self.queue_absent_recovery_in_flight);
        let state_dir = self.state_dir.clone();
        let global_dir = self.global_dir.clone();
        let mode = self.mode;
        thread::spawn(move || {
            let _flight = QueueAbsentRecoveryFlight(in_flight);
            if let Ok(config) =
                crate::config::LoadedConfig::load_machine_global_from_dir(global_dir.clone())
            {
                let _ = crate::queue_absent_recovery::recover_queue_absent_ships(
                    &state_dir,
                    mode,
                    &global_dir,
                    &config,
                );
            }
        });
        Ok(())
    }

    fn observe_merged_ship_jobs(&mut self) -> Result<(), SupervisorError> {
        self.look_for_merges(Instant::now() + MERGED_OBSERVATION_TICK_BUDGET)?;
        self.record_merges()
    }

    fn look_for_merges(&mut self, deadline: Instant) -> Result<(), SupervisorError> {
        let request_store = QueueRequestStore::new(&self.state_dir)?;
        let (mut jobs_by_cwd, mut foreground_jobs_by_cwd, collection_complete) =
            Self::collect_merged_ship_jobs(&self.state_dir, &request_store, deadline)?;
        self.forget_checkouts_except(&jobs_by_cwd, &foreground_jobs_by_cwd, collection_complete);
        if jobs_by_cwd.is_empty() && foreground_jobs_by_cwd.is_empty() {
            return Ok(());
        }
        let now = Instant::now();
        jobs_by_cwd.retain(|cwd, jobs| self.daemon_looks.due(cwd, &looked_for(jobs), now));
        foreground_jobs_by_cwd
            .retain(|cwd, jobs| self.foreground_looks.due(cwd, &looked_for(jobs), now));
        let mut cwd_entries = jobs_by_cwd.into_iter().collect::<Vec<_>>();
        if let Some(cursor) = self.merge_observer_cwd_cursor.as_ref()
            && let Some(index) = cwd_entries.iter().position(|(cwd, _)| cwd > cursor)
        {
            cwd_entries.rotate_left(index);
        }
        let (mut pending, mut running) = (Vec::new(), Vec::new());
        for (cwd, scoped_entries) in cwd_entries {
            if Instant::now() >= deadline {
                break;
            }
            self.merge_observer_cwd_cursor = Some(cwd.clone());
            let jobs = looked_for(&scoped_entries);
            let all: Vec<_> = scoped_entries.iter().map(|(job, _)| job.clone()).collect();
            let Ok(config) = crate::config::LoadedConfig::load_from_cwd_with_global_dir(
                self.mode,
                &cwd,
                self.global_dir.clone(),
            ) else {
                self.daemon_looks.looked(&cwd, jobs, Instant::now(), true);
                continue;
            };
            let Some(trusted_provenance) = scoped_entries.iter().find_map(|(_, provenance)| {
                provenance
                    .validate_with_config(&cwd, &config)
                    .ok()
                    .map(|()| provenance.clone())
            }) else {
                self.daemon_looks.looked(&cwd, jobs, Instant::now(), true);
                continue;
            };
            let signature = trusted_provenance
                .config_signature
                .clone()
                .expect("daemon-admissible provenance has a configuration signature");
            if self
                .merge_observers
                .get(&cwd)
                .is_none_or(|(_, cached_signature)| cached_signature != &signature)
            {
                self.merge_observers.insert(
                    cwd.clone(),
                    (AlreadyMergedObserver::from_config(&config), signature),
                );
            }
            let (observer, _) = self
                .merge_observers
                .get_mut(&cwd)
                .expect("observer inserted for active cwd");
            let scoped_jobs = scoped_entries
                .into_iter()
                // A CWD can have requests captured at different heads or
                // tree states. Only the exact provenance that passed the
                // current checkout/config fence may reach the provider
                // observer; a shared config signature is insufficient.
                .filter(|(_, provenance)| provenance == &trusted_provenance)
                .map(|(job, _)| job)
                .collect::<Vec<_>>();
            let start = Instant::now();
            pending.extend(
                observer.observe_pending_until(
                    &scoped_jobs,
                    &request_store,
                    &cwd,
                    None,
                    deadline
                        .checked_sub(RUNNING_OBSERVATION_RESERVE)
                        .unwrap_or(deadline),
                ),
            );
            for (id, at) in observer.answers(&scoped_jobs, &request_store) {
                self.start_fence.answered(id, at);
            }
            running.extend(observer.observe_running_until(
                &scoped_jobs,
                &request_store,
                &cwd,
                None,
                deadline,
            ));
            let again_soon = !observer.knows_all(&all, &request_store, start);
            self.daemon_looks
                .looked(&cwd, jobs, Instant::now(), again_soon);
        }
        let (foreground_pending, foreground_running) = self.observe_foreground_merged_ship_jobs(
            foreground_jobs_by_cwd,
            &request_store,
            deadline,
        );
        pending.extend(foreground_pending);
        running.extend(foreground_running);
        self.remember(pending, running);
        Ok(())
    }

    fn remember(
        &mut self,
        pending: Vec<AlreadyMergedCancellation>,
        running: Vec<AlreadyMergedCancellation>,
    ) {
        for (known, found) in [
            (&mut self.merged_pending, pending),
            (&mut self.merged_running, running),
        ] {
            for item in found {
                known.retain(|old| old.job_id != item.job_id);
                known.push(item);
            }
        }
    }

    /// Drop what was remembered about checkouts that have no job any more. When the time ran out
    /// before every job was read, a checkout that was not reached looks like one of those.
    fn forget_checkouts_except(
        &mut self,
        daemon: &MergedShipJobsByCwd,
        foreground: &ForegroundMergedShipJobsByCwd,
        complete: bool,
    ) {
        if !complete {
            return;
        }
        self.daemon_looks.retain(|cwd| daemon.contains_key(cwd));
        self.foreground_looks
            .retain(|cwd| foreground.contains_key(cwd));
        self.merge_observers
            .retain(|cwd, _| daemon.contains_key(cwd));
        self.foreground_observers
            .retain(|cwd, _| foreground.contains_key(cwd));
    }

    fn observe_foreground_merged_ship_jobs(
        &mut self,
        foreground_jobs_by_cwd: ForegroundMergedShipJobsByCwd,
        request_store: &QueueRequestStore,
        deadline: Instant,
    ) -> (
        Vec<AlreadyMergedCancellation>,
        Vec<AlreadyMergedCancellation>,
    ) {
        let mut pending = Vec::new();
        let mut running = Vec::new();
        for (cwd, jobs) in foreground_jobs_by_cwd {
            // Only a checkout that was reached counts as looked at.
            if Instant::now() >= deadline {
                break;
            }
            let look = looked_for(&jobs);
            let all: Vec<_> = jobs.iter().map(|(job, _)| job.clone()).collect();
            let start = Instant::now();
            let observed = self.observe_foreground_with(
                ForegroundMergedShipJobsByCwd::from([(cwd.clone(), jobs)]),
                request_store,
                deadline,
                |provenance, cwd| provenance.validate(cwd).is_ok(),
                None,
            );
            pending.extend(observed.0);
            running.extend(observed.1);
            let known = self.foreground_observers.get(&cwd);
            let again_soon =
                known.is_none_or(|(seen, _)| !seen.knows_all(&all, request_store, start));
            self.foreground_looks
                .looked(&cwd, look, Instant::now(), again_soon);
        }
        (pending, running)
    }

    /// Observe foreground cancel-requested ships with a per-cwd observer that
    /// persists across ticks. Checkout validation runs once per job and the
    /// cwd configuration loads once per observer, so a steady-state tick does
    /// no git probing and issues provider lookups only when the observer's
    /// cache expires. `fetch_override` replaces the provider call in tests.
    fn observe_foreground_with(
        &mut self,
        foreground_jobs_by_cwd: ForegroundMergedShipJobsByCwd,
        request_store: &QueueRequestStore,
        deadline: Instant,
        validate: impl Fn(&crate::queue_request::ExecutionProvenance, &Path) -> bool,
        mut fetch_override: Option<MergedFetchOverride<'_>>,
    ) -> (
        Vec<AlreadyMergedCancellation>,
        Vec<AlreadyMergedCancellation>,
    ) {
        let mut pending = Vec::new();
        let mut running = Vec::new();
        for (cwd, entries) in foreground_jobs_by_cwd {
            if Instant::now() >= deadline {
                break;
            }
            let validated = self
                .foreground_observers
                .get(&cwd)
                .map(|(_, ids)| ids.clone())
                .unwrap_or_default();
            let mut newly_validated = Vec::new();
            let jobs = entries
                .into_iter()
                .filter(|(job, provenance)| {
                    if validated.contains(&job.id) {
                        return true;
                    }
                    let ok = validate(provenance, &cwd);
                    if ok {
                        newly_validated.push(job.id.clone());
                    }
                    ok
                })
                .map(|(job, _)| job)
                .collect::<Vec<_>>();
            if jobs.is_empty() {
                continue;
            }
            if !self.foreground_observers.contains_key(&cwd) {
                let Ok(config) = crate::config::LoadedConfig::load_from_cwd_with_global_dir(
                    self.mode,
                    &cwd,
                    self.global_dir.clone(),
                ) else {
                    continue;
                };
                self.foreground_observers.insert(
                    cwd.clone(),
                    (AlreadyMergedObserver::from_config(&config), BTreeSet::new()),
                );
            }
            let (observer, ids) = self
                .foreground_observers
                .get_mut(&cwd)
                .expect("foreground observer inserted for active cwd");
            ids.extend(newly_validated);
            ids.retain(|id| jobs.iter().any(|job| &job.id == id));
            let pending_deadline = deadline
                .checked_sub(RUNNING_OBSERVATION_RESERVE)
                .unwrap_or(deadline);
            if let Some(fetch) = fetch_override.as_deref_mut() {
                pending.extend(observer.observe_pending_with_deadline(
                    jobs.as_slice(),
                    request_store,
                    pending_deadline,
                    &mut *fetch,
                ));
                running.extend(observer.observe_running_with_deadline(
                    jobs.as_slice(),
                    request_store,
                    deadline,
                    &mut *fetch,
                ));
            } else {
                pending.extend(observer.observe_pending_until(
                    jobs.as_slice(),
                    request_store,
                    &cwd,
                    None,
                    pending_deadline,
                ));
                running.extend(observer.observe_running_until(
                    jobs.as_slice(),
                    request_store,
                    &cwd,
                    None,
                    deadline,
                ));
            }
        }
        (pending, running)
    }

    fn collect_merged_ship_jobs(
        state_dir: &Path,
        request_store: &QueueRequestStore,
        deadline: Instant,
    ) -> Result<(MergedShipJobsByCwd, ForegroundMergedShipJobsByCwd, bool), SupervisorError> {
        let all_jobs = Queue::new(state_dir)?.get_all()?;
        if Instant::now() >= deadline {
            return Ok((BTreeMap::new(), BTreeMap::new(), false));
        }
        let mut jobs_by_cwd = MergedShipJobsByCwd::new();
        let mut foreground_jobs_by_cwd = ForegroundMergedShipJobsByCwd::new();
        let mut complete = true;
        for job in all_jobs
            .into_iter()
            .filter(requires_merged_ship_observation)
        {
            if Instant::now() >= deadline {
                complete = false;
                break;
            }
            let Ok(Some(envelope)) = request_store.load(&job.id) else {
                continue;
            };
            let foreground_cancelled = envelope.execution_owner == QueuedExecutionOwner::Foreground
                && job.cancel_requested_at.is_some();
            if envelope.job_id != job.id
                || (!envelope.is_daemon_admissible() && !foreground_cancelled)
            {
                continue;
            }
            // Keep indexing free of Git/filesystem probes. The per-CWD pass
            // below validates checkout identity once before any provider
            // observation; probing once per job made one wedged checkout
            // consume the entire observer budget and starve every repository.
            let Some(provenance) = observable_ship(&job, &envelope) else {
                continue;
            };
            if provenance.config_signature.is_none() {
                if foreground_cancelled {
                    foreground_jobs_by_cwd
                        .entry(provenance.canonical_cwd.clone())
                        .or_default()
                        .push((job, provenance.clone()));
                }
                continue;
            }
            jobs_by_cwd
                .entry(provenance.canonical_cwd.clone())
                .or_default()
                .push((job, provenance.clone()));
        }
        Ok((jobs_by_cwd, foreground_jobs_by_cwd, complete))
    }

    /// Write the merges that were found into the queue. What cannot be written stays for the next
    /// tick, and [`Self::admit_pending`] starts none of those jobs meanwhile.
    fn record_merges(&mut self) -> Result<(), SupervisorError> {
        // The drain lock is a file that is written to disk each time.
        if self.merged_pending.is_empty() && self.merged_running.is_empty() {
            return Ok(());
        }
        let proof = |item: &AlreadyMergedCancellation| {
            Some(CancellationProof {
                cause: CancellationCause::AlreadyMerged,
                repository: item.repository.clone(),
                pull_request: item.pr,
                head_sha: item.head_sha.clone(),
            })
        };
        let reason = crate::queue::ALREADY_MERGED_CANCEL_REASON;
        let mut queue = Queue::new(&self.state_dir)?;
        let of_job = |jobs: &[Job], item: &AlreadyMergedCancellation| {
            let mut jobs = jobs.iter();
            jobs.any(|job| job.id == item.job_id && job.sha == item.head_sha)
        };
        if !self.merged_pending.is_empty()
            && let Some(lock) = queue.acquire_drain_lock()?
        {
            // The answer is about a commit, and a tick or more may have passed since.
            let jobs = queue.get_all()?;
            self.merged_pending.retain(|item| of_job(&jobs, item));
            let pending = self
                .merged_pending
                .iter()
                .map(|item| QueuePendingCancellation {
                    job_id: item.job_id.clone(),
                    reason: reason.to_owned(),
                    proof: proof(item),
                })
                .collect::<Vec<_>>();
            let cancelled = queue.cancel_pending_jobs_for_drain(&lock, &pending)?;
            self.merged_running.append(&mut self.merged_pending); // Some may run by now.
            for job in &cancelled {
                let _ = persist_terminal_outcome(job, &self.state_dir);
            }
        }
        let jobs = queue.get_all()?;
        self.merged_running.retain(|item| of_job(&jobs, item));
        while let Some(item) = self.merged_running.last() {
            match queue.request_cancel_with_proof(
                &item.job_id,
                Some(reason.to_owned()),
                proof(item),
            ) {
                // The job ended meanwhile, or it holds a proof already.
                Ok(_) | Err(QueueError::StateConflict(_)) => self.merged_running.pop(),
                Err(error) => return Err(error.into()),
            };
        }
        Ok(())
    }

    /// Repair typed outcomes from authoritative terminal queue records. Queue
    /// terminalization wins first; a transient outcome write is retried by the
    /// next daemon tick instead of leaving wait/watch without a disposition.
    fn reconcile_terminal_outcomes(&self) -> Result<(), SupervisorError> {
        let mut queue = Queue::new(&self.state_dir)?;
        let request_store = QueueRequestStore::new(&self.state_dir)?;
        let outcome_store = QueueOutcomeStore::new(&self.state_dir)?;
        for job in queue.get_recent(usize::MAX)? {
            let envelope = match request_store.load(&job.id) {
                Ok(Some(envelope)) => envelope,
                Ok(None) => continue,
                Err(error) if request_error_is_job_local(&error) => continue,
                Err(error) => return Err(error.into()),
            };
            let outcome = outcome_store.load(&job.id)?;
            let incomplete_ship = matches!(
                (&envelope.kind, &outcome),
                (
                    QueuedExecutionKind::Ship,
                    Some(QueuedExecutionOutcome::Ship {
                        post_validation: None,
                        ..
                    })
                )
            );
            let repair_incomplete_ship = incomplete_ship
                && !self.children.contains_key(&job.id)
                && matches!(self.observe_receipt(&job.id)?, WorkerObservation::Dead);
            if outcome.is_none() || repair_incomplete_ship {
                persist_terminal_outcome(&job, &self.state_dir)
                    .map_err(|error| SupervisorError::Outcome(error.to_string()))?;
            }
        }
        Ok(())
    }

    fn reap_owned_children(&mut self) -> Result<(), SupervisorError> {
        let mut exited = Vec::new();
        for (job_id, child) in &mut self.children {
            if let Some(status) = child.try_wait()? {
                exited.push((job_id.clone(), status.success()));
            }
        }
        for (job_id, success) in exited {
            let mut queue = Queue::new(&self.state_dir)?;
            let job = queue.get(&job_id)?;
            if matches!(job.as_ref().map(|job| job.status), Some(JobStatus::Running)) {
                if job
                    .as_ref()
                    .is_some_and(|job| job.cancel_requested_at.is_some())
                {
                    // The root exited before the supervisor could freeze and
                    // snapshot its tree. Retain ownership and claims rather
                    // than asserting that potentially reparented descendants
                    // are dead.
                    continue;
                }
                let reason = if success {
                    "worker exited without committing a terminal outcome"
                } else {
                    "worker process exited unexpectedly; side-effect state is uncertain"
                };
                if let Some(completed) = queue.complete_running_uncertain(&job_id, reason)? {
                    persist_terminal_outcome(&completed, &self.state_dir)
                        .map_err(|error| SupervisorError::Outcome(error.to_string()))?;
                }
            }
            self.children.remove(&job_id);
            self.remove_receipt_if_present(&job_id)?;
        }
        Ok(())
    }

    fn reconcile_running(&mut self) -> Result<bool, SupervisorError> {
        self.reconcile_running_with_probe(process_liveness)
    }

    fn reconcile_running_with_probe(
        &mut self,
        probe: impl Fn(&WorkerReceipt) -> ProcessLiveness + Copy,
    ) -> Result<bool, SupervisorError> {
        let mut queue = Queue::new(&self.state_dir)?;
        let request_store = QueueRequestStore::new(&self.state_dir)?;
        let mut unknown_worker = false;
        for job in queue.get_running()? {
            if self.children.contains_key(&job.id) {
                continue;
            }
            match self.observe_receipt_with_probe(&job.id, probe)? {
                WorkerObservation::Alive(_) => continue,
                WorkerObservation::Unknown => {
                    unknown_worker = true;
                    continue;
                }
                WorkerObservation::Dead => {}
            }
            // Only daemon-owned work belongs to this supervisor's recovery
            // boundary. Foreground or unreadable ownership must be preserved;
            // terminalizing it could race a live explicit --foreground drain.
            let daemon_owned = matches!(request_store.load(&job.id), Ok(Some(envelope))
            if envelope.job_id == job.id
                && envelope.is_daemon_admissible()
                && job.is_stale_running(
                    Utc::now(),
                    Duration::seconds(DEFAULT_RUNNING_JOB_STALE_SECONDS),
                ));
            if !daemon_owned {
                continue;
            }
            if job.cancel_requested_at.is_some() {
                // A missing receipt cannot prove that a worker tree never
                // started or has exited. Preserve the Running claim until an
                // exact live receipt can be stopped and verified.
                unknown_worker = true;
                continue;
            }
            if let Some(completed) = queue.complete_running_uncertain(
                &job.id,
                "durable worker ownership was lost; automatic replay is forbidden",
            )? {
                persist_terminal_outcome(&completed, &self.state_dir)
                    .map_err(|error| SupervisorError::Outcome(error.to_string()))?;
                self.remove_receipt_if_present(&job.id)?;
            }
        }
        Ok(unknown_worker)
    }

    fn terminate_cancelled_workers(&mut self) -> Result<(), SupervisorError> {
        let mut queue = Queue::new(&self.state_dir)?;
        let jobs = queue.get_all()?;
        let requested = jobs
            .iter()
            .filter(|job| job.status == JobStatus::Running && job.cancel_requested_at.is_some())
            .map(|job| job.id.clone())
            .collect::<BTreeSet<_>>();
        for job_id in &requested {
            if let Some(transaction) =
                self.complete_worker_termination(job_id, TerminationAction::Cancel)?
            {
                self.acknowledge_cancelled_job(&mut queue, job_id)?;
                self.cleanup_termination_transaction(&transaction)?;
            }
        }

        // Backward compatibility for jobs terminalized by an older cancel
        // command before this supervisor could confirm process-tree death.
        let cancelled = jobs
            .iter()
            .filter(|job| job.status == JobStatus::Cancelled)
            .map(|job| job.id.clone())
            .collect::<BTreeSet<_>>();
        for job_id in &cancelled {
            if let Some(transaction) =
                self.complete_worker_termination(job_id, TerminationAction::Cancel)?
            {
                self.cleanup_termination_transaction(&transaction)?;
            }
        }
        Ok(())
    }

    fn terminate_deferred_workers(&mut self) -> Result<(), SupervisorError> {
        self.terminate_deferred_workers_with_cleanup_hook(|_, _| {})
    }

    fn terminate_deferred_workers_with_cleanup_hook(
        &mut self,
        mut before_cleanup: impl FnMut(&str, &crate::execution_termination::TerminationTransaction),
    ) -> Result<(), SupervisorError> {
        let mut queue = Queue::new(&self.state_dir)?;
        let deferred = queue
            .get_running()?
            .into_iter()
            .filter(|job| job.cancel_requested_at.is_none() && job.scheduler_defer_reason.is_some())
            .map(|job| job.id)
            .collect::<Vec<_>>();
        for job_id in deferred {
            if let Some(transaction) =
                self.complete_worker_termination(&job_id, TerminationAction::Defer)?
            {
                let finalized = queue.finalize_deferred_daemon_worker(&job_id)?;
                if finalized.is_some() {
                    before_cleanup(&job_id, &transaction);
                    self.cleanup_termination_transaction(&transaction)?;
                } else if queue.get(&job_id)?.is_some_and(|job| {
                    job.status == JobStatus::Running && job.cancel_requested_at.is_some()
                }) {
                    self.acknowledge_cancelled_job(&mut queue, &job_id)?;
                    if queue
                        .get(&job_id)?
                        .is_none_or(|job| job.status != JobStatus::Running)
                    {
                        self.cleanup_termination_transaction(&transaction)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn reconcile_finalized_termination_transactions(&self) -> Result<(), SupervisorError> {
        let store = TerminationStore::new(&self.state_dir);
        let mut queue = Queue::new(&self.state_dir)?;
        for transaction in store.list()? {
            if transaction.phase != TerminationPhase::LeasesReleased {
                continue;
            }
            let Some(job) = queue.get(&transaction.job_id)? else {
                continue;
            };
            let finalized = match transaction.action {
                TerminationAction::Cancel => job.status == JobStatus::Cancelled,
                TerminationAction::Defer => {
                    job.status == JobStatus::Pending && job.scheduler_defer_reason.is_some()
                }
            };
            if finalized {
                self.cleanup_termination_transaction(&transaction)?;
            }
        }
        Ok(())
    }

    fn acknowledge_cancelled_job(
        &self,
        queue: &mut Queue,
        job_id: &str,
    ) -> Result<(), SupervisorError> {
        let Some(job) = queue.get(job_id)? else {
            return Ok(());
        };
        if job.status != JobStatus::Running || job.cancel_requested_at.is_none() {
            return Ok(());
        }
        let cancelled = job
            .cancel_with_reason_and_proof(
                job.cancellation_reason.clone(),
                job.cancellation_proof.clone(),
            )
            .map_err(|error| SupervisorError::Outcome(error.to_string()))?;
        queue.update(&cancelled)?;
        persist_terminal_outcome(&cancelled, &self.state_dir)
            .map_err(|error| SupervisorError::Outcome(error.to_string()))
    }

    fn sweep_terminal_receipts(&self) -> Result<(), SupervisorError> {
        // Queue-absence recovery validates orphan receipts as durable evidence
        // that the prior worker no longer owns this ship. The recovery runs in
        // a detached thread so GitHub I/O cannot stall the daemon; do not erase
        // that evidence from the same tick while the validation is in flight.
        // The next tick resumes bounded cleanup after the flight guard drops.
        if self
            .queue_absent_recovery_in_flight
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(());
        }
        let mut queue = Queue::new(&self.state_dir)?;
        let running = queue
            .get_running()?
            .into_iter()
            .map(|job| job.id)
            .collect::<BTreeSet<_>>();
        for entry in fs::read_dir(self.worker_dir())? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let Some(job_id) = path.file_stem().and_then(|value| value.to_str()) else {
                continue;
            };
            if running.contains(job_id) || self.children.contains_key(job_id) {
                continue;
            }
            let _ = self.observe_receipt(job_id)?;
        }
        Ok(())
    }

    /// End foreground jobs whose process is gone. One of them would hold the only worker slot
    /// for ever, and every waiting job behind it.
    ///
    /// Foreground callers can execute without the drain lock. Silence and an
    /// uncontested process inventory must both precede an exact state-lock recheck.
    fn end_dead_foreground_jobs(
        &mut self,
        queue: &mut Queue,
        request_store: &QueueRequestStore,
    ) -> Result<(), SupervisorError> {
        let started_at = queue
            .get_running()?
            .into_iter()
            .map(|job| (job.id, job.started_at))
            .collect::<BTreeMap<_, _>>();
        self.end_dead_foreground_jobs_with_inventory(queue, request_store, |job_id, cwd| {
            related_process_inventory_since(job_id, cwd, started_at.get(job_id).copied().flatten())
        })
    }

    fn end_dead_foreground_jobs_with_inventory(
        &mut self,
        queue: &mut Queue,
        request_store: &QueueRequestStore,
        mut inventory: impl FnMut(&str, &Path) -> io::Result<Vec<String>>,
    ) -> Result<(), SupervisorError> {
        let (now, silent) = (Utc::now(), Duration::hours(FOREGROUND_SILENT_HOURS));
        for job in queue.get_running()? {
            if !job.is_stale_running(now, silent) {
                continue;
            }
            let Ok(Some(envelope)) = request_store.load(&job.id) else {
                continue;
            };
            if envelope.job_id != job.id || !envelope.is_foreground_owned() {
                continue;
            }
            if self
                .foreground_inventory_looks
                .get(&job.id)
                .is_some_and(|last| last.elapsed() < FOREGROUND_INVENTORY_WAIT)
            {
                continue;
            }
            // An unreadable inventory counts as a live process, and waits as long for the next look.
            let gone = inventory(&job.id, &envelope.cwd).is_ok_and(|related| related.is_empty());
            if !gone {
                self.foreground_inventory_looks
                    .insert(job.id.clone(), Instant::now());
                continue;
            }
            self.foreground_inventory_looks.remove(&job.id);
            if let Some(ended) = queue.finalize_dead_foreground_job(&job, Utc::now(), silent)? {
                persist_terminal_outcome(&ended, &self.state_dir)
                    .map_err(|error| SupervisorError::Outcome(error.to_string()))?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)] // One scan owns cancellation, resource, and controller capacity decisions.
    fn admit_pending(&mut self) -> Result<(), SupervisorError> {
        let mut queue = Queue::new(&self.state_dir)?;
        // Taking the lock flushes it to disk, ten times a second on an idle host.
        if queue.get_pending()?.is_empty() {
            return Ok(());
        }
        let Some(lock) = queue.acquire_drain_lock()? else {
            return Ok(());
        };
        let request_store = QueueRequestStore::new(&self.state_dir)?;
        self.end_dead_foreground_jobs(&mut queue, &request_store)?;
        let running = queue.get_running()?;
        let running_resources = running_resource_claims(&running, &request_store)?;
        let mut occupied = running_resources.claims;
        let mut live_native_count = 0usize;
        let mut live_metadata_count = 0usize;
        for job in &running {
            match request_store.load(&job.id) {
                Ok(Some(envelope)) if envelope.is_metadata_authority_controller() => {
                    live_metadata_count += 1;
                }
                _ => live_native_count += 1,
            }
        }

        let pending = queue.get_pending()?;
        let mut selected = Vec::new();
        let mut selected_capacity = Vec::new();
        let mut selected_native_count = 0usize;
        let mut selected_metadata_count = 0usize;
        let mut cancellations = Vec::new();
        let mut held = BTreeSet::new();
        let now = Utc::now();
        for job in pending {
            if job
                .scheduler_defer_until
                .is_some_and(|defer_until| defer_until > now)
            {
                continue;
            }
            let envelope = match request_store.load(&job.id) {
                Ok(Some(envelope)) if envelope.job_id != job.id => {
                    cancellations.push(QueuePendingCancellation {
                        job_id: job.id,
                        reason: "queued execution request belongs to a different job; automatic execution is forbidden"
                            .to_owned(),
                        proof: None,
                    });
                    continue;
                }
                Ok(Some(envelope)) if envelope.is_daemon_admissible() => envelope,
                Ok(Some(envelope))
                    if envelope.execution_owner == QueuedExecutionOwner::Foreground =>
                {
                    // An explicit --foreground submitter owns this job. Do not
                    // race it for execution or convert it into a cancellation.
                    continue;
                }
                Ok(Some(_)) => {
                    cancellations.push(QueuePendingCancellation {
                        job_id: job.id,
                        reason: "legacy request lacks unattended-execution provenance; resubmit it or use --foreground"
                            .to_owned(),
                        proof: None,
                    });
                    continue;
                }
                Ok(None) => {
                    cancellations.push(QueuePendingCancellation {
                        job_id: job.id,
                        reason:
                            "queued execution request is missing; automatic execution is forbidden"
                                .to_owned(),
                        proof: None,
                    });
                    continue;
                }
                Err(error) if request_error_is_job_local(&error) => {
                    cancellations.push(QueuePendingCancellation {
                        job_id: job.id,
                        reason: format!(
                            "queued execution request is invalid; automatic execution is forbidden: {error}"
                        ),
                        proof: None,
                    });
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            // Keep scanning after worker capacity is full so malformed or
            // legacy pending envelopes cannot linger indefinitely behind a
            // valid job selected earlier in this tick.
            let metadata_controller = envelope.is_metadata_authority_controller();
            if metadata_controller {
                if live_metadata_count + selected_metadata_count >= MAX_METADATA_CONTROLLERS {
                    continue;
                }
            } else if live_native_count + selected_native_count >= MAX_WORKERS {
                continue;
            }
            if !admissible(&envelope, &occupied) {
                continue;
            }
            // Its merge is known; only the queue does not have it yet.
            let is_merged = |item: &AlreadyMergedCancellation| {
                item.job_id == job.id && item.head_sha == job.sha
            };
            if self.merged_pending.iter().any(is_merged) {
                continue;
            }
            // Or it merged since the last answer, so the next tick asks first.
            if let Some(provenance) = observable_ship(&job, &envelope)
                && let Start::Held { since, keep_place } =
                    self.start_fence.may_start(&job.id, Instant::now())
            {
                self.daemon_looks.want(&provenance.canonical_cwd, since);
                if keep_place && !metadata_controller {
                    selected_native_count += 1;
                }
                held.insert(job.id);
                continue;
            }
            if !metadata_controller {
                let authority = envelope
                    .provenance
                    .as_ref()
                    .map_or("", |provenance| provenance.head_sha.as_str());
                let claim = DaemonWorkerClaim::queue(&job.id, authority);
                if !DaemonWorkerCapacity::new(&self.state_dir).claim_or_heartbeat(&claim)? {
                    continue;
                }
                selected_capacity.push(claim);
            }
            if metadata_controller {
                selected_metadata_count += 1;
            } else {
                selected_native_count += 1;
            }
            occupied.extend(resource_claims(&envelope));
            selected.push(job.id);
        }
        self.start_fence.keep_held(&held);
        let cancelled = queue.cancel_pending_jobs_for_drain(&lock, &cancellations)?;
        for job in &cancelled {
            // A malformed envelope may not be convertible into a typed outcome;
            // the terminal queue record itself is still durable and must not
            // prevent unrelated work from advancing.
            let _ = persist_terminal_outcome(job, &self.state_dir);
        }
        // A running worker whose request cannot be loaded has unknown resource
        // ownership. Preserve pending work until that envelope is repaired or
        // the worker reaches a terminal state; treating the missing claims as
        // an empty set could double-book any host, VM, or repository it owns.
        let started = if running_resources.errors.is_empty() {
            queue.start_pending_jobs_for_drain(&lock, &selected)?
        } else {
            for claim in &selected_capacity {
                DaemonWorkerCapacity::new(&self.state_dir).release(claim)?;
            }
            Vec::new()
        };
        let started_ids = started
            .iter()
            .map(|job| job.id.as_str())
            .collect::<BTreeSet<_>>();
        for claim in &selected_capacity {
            if !started_ids.contains(claim.work_id()) {
                DaemonWorkerCapacity::new(&self.state_dir).release(claim)?;
            }
        }
        for job in started {
            if let Err(error) = self.spawn_worker(&job) {
                queue.requeue_deferred_running_jobs_for_drain(
                    &lock,
                    &[QueueDeferredRequeue {
                        job_id: job.id.clone(),
                        reason: format!("worker spawn failed before execution: {error}"),
                        defer_until: Some(Utc::now() + Duration::seconds(5)),
                    }],
                )?;
                DaemonWorkerCapacity::new(&self.state_dir).release_queue_work(&job.id)?;
            }
        }
        Ok(())
    }

    fn spawn_worker(&mut self, job: &Job) -> io::Result<()> {
        self.spawn_worker_with_receipt_writer(job, write_json_atomic)
    }

    fn spawn_worker_with_receipt_writer(
        &mut self,
        job: &Job,
        write_receipt: impl FnOnce(&Path, &WorkerReceipt) -> io::Result<()>,
    ) -> io::Result<()> {
        let generation = worker_generation()?;
        let retention_policy =
            crate::config::LoadedConfig::load_machine_global_from_dir(self.global_dir.clone())
                .map_or_else(
                    |_| crate::log_retention::LogRetentionPolicy::default(),
                    |config| crate::log_retention::LogRetentionPolicy::from_config(&config),
                );
        crate::log_retention::rotate_if_oversize(&self.log_path(&job.id), retention_policy)?;
        let log_path = self.log_path(&job.id);
        let writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&log_path)?;
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        drop(writer_domain);
        let stderr = log.try_clone()?;
        let mut command = Command::new(&self.binary);
        command
            .arg("--mode")
            .arg(self.mode.as_str())
            .arg("--global-dir")
            .arg(&self.global_dir)
            .arg("--state-dir")
            .arg(&self.state_dir)
            .arg("execution-worker")
            .arg("--job-id")
            .arg(&job.id)
            .arg("--generation")
            .arg(&generation)
            .env(
                crate::writer_domain_lease::PROTECTED_STDIO_PATH_ENV,
                log_path,
            )
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(stderr));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let _receipt_lock = acquire_worker_receipt_ownership_lock(&self.state_dir)?;
        let mut child = command.spawn()?;
        let receipt = WorkerReceipt {
            job_id: job.id.clone(),
            generation,
            pid: child.id(),
            started_at: Utc::now(),
            boot_id: self.boot_id.clone(),
        };
        let receipt_path = self.receipt_path(&job.id);
        if let Err(error) = write_receipt(&receipt_path, &receipt) {
            let exact_receipt_is_visible = fs::read(&receipt_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<WorkerReceipt>(&bytes).ok())
                .is_some_and(|observed| observed == receipt);
            if exact_receipt_is_visible {
                // Rename committed but the durability fsync reported failure.
                // Retain the already-spawned child as the one owner rather than
                // requeueing a second execution.
                self.children.insert(job.id.clone(), child);
                return Ok(());
            }
            if terminate_owned_child_tree(&mut child)? {
                remove_if_present(&receipt_path)?;
                return Err(error);
            }
            // Death could not be verified. Retain ownership and keep the queue
            // Running; returning an error here would requeue a second worker.
            self.children.insert(job.id.clone(), child);
            return Ok(());
        }
        self.children.insert(job.id.clone(), child);
        Ok(())
    }

    fn observe_receipt(&self, job_id: &str) -> io::Result<WorkerObservation> {
        self.observe_receipt_with_probe(job_id, process_liveness)
    }

    /// Observe an exact cancellation receipt without retiring dead evidence.
    /// Missing, malformed, and dead-root-only receipts remain unknown because
    /// none prove that potentially reparented descendants are dead. Only a
    /// live exact owner can be frozen, snapshotted, killed, and fully verified.
    fn observe_cancellation_receipt(&self, job_id: &str) -> io::Result<WorkerObservation> {
        let _receipt_lock = acquire_worker_receipt_ownership_lock(&self.state_dir)?;
        let path = self.receipt_path(job_id);
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(WorkerObservation::Unknown);
            }
            Err(error) => return Err(error),
        };
        let Ok(receipt) = serde_json::from_slice::<WorkerReceipt>(&bytes) else {
            return Ok(WorkerObservation::Unknown);
        };
        if receipt.job_id != job_id {
            return Ok(WorkerObservation::Unknown);
        }
        Ok(match process_liveness(&receipt) {
            ProcessLiveness::Alive => WorkerObservation::Alive(receipt),
            ProcessLiveness::Dead | ProcessLiveness::Unknown => WorkerObservation::Unknown,
        })
    }

    /// Return each Running job whose worker started under an earlier boot to
    /// pending, once.
    ///
    /// A worker receipt whose `boot_id` differs from this host's current boot
    /// proves the worker is gone: a reboot ends every process. Such a job is
    /// requeued under its own id and request envelope, so it runs again for
    /// the same repository, pull request and exact head, with the reason
    /// `interrupted: host reboot` recorded on it. Order, each step idempotent:
    /// a write-ahead marker keyed by (job id, dead boot id), then the job's
    /// host-pool leases are released, its receipt removed, the job returned to
    /// pending, and the marker completed. A later start finds the marker and
    /// repeats nothing.
    ///
    /// Everything else keeps the ordinary lost-worker path (`UNCERTAIN`, no
    /// replay): a host that has not opted in ([`BOOT_REQUEUE_CONFIG_KEY`]), a
    /// receipt with no boot id or the current one, an unreadable current boot,
    /// a cancel already requested, a termination transaction in progress, and
    /// a job already requeued once after an earlier reboot.
    fn requeue_jobs_interrupted_by_reboot(&mut self) -> Result<(), SupervisorError> {
        let Some(current_boot) = self.boot_id.clone() else {
            return Ok(());
        };
        if !self.boot_requeue_enabled() {
            return Ok(());
        }
        let mut queue = Queue::new(&self.state_dir)?;
        let termination = TerminationStore::new(&self.state_dir);
        for job in queue.get_running()? {
            if job.cancel_requested_at.is_some() || termination.load(&job.id)?.is_some() {
                continue;
            }
            // A started requeue is finished from its marker: a crash after the
            // receipt was removed leaves no receipt to prove the reboot again.
            let (marker_path, mut marker) = if let Some(started) = self.intent_marker(&job.id)? {
                started
            } else {
                let Ok(Some(receipt)) = self.read_exact_receipt(&job.id) else {
                    continue;
                };
                let Some(dead_boot) = receipt.boot_id.filter(|boot| *boot != current_boot) else {
                    continue;
                };
                // Once per job: any earlier marker, for any boot, means this
                // job already had its requeue.
                if self.job_was_requeued_after_a_reboot(&job.id)? {
                    continue;
                }
                let marker = BootRequeueMarker {
                    job_id: job.id.clone(),
                    dead_boot_id: dead_boot.clone(),
                    current_boot_id: current_boot.clone(),
                    state: BootRequeueState::Intent,
                    recorded_at: Utc::now(),
                };
                let path = self.boot_requeue_marker_path(&job.id, &dead_boot);
                write_json_atomic(&path, &marker)?;
                #[cfg(test)]
                if self.crash_after_intent {
                    return Err(io::Error::other("injected crash after the intent marker").into());
                }
                (path, marker)
            };
            self.release_host_pool_leases(&job.id)?;
            self.remove_receipt_if_present(&job.id)?;
            let reason = format!(
                "{BOOT_REQUEUE_REASON}, requeued once at {}",
                marker.recorded_at.format("%Y-%m-%dT%H:%M:%SZ")
            );
            queue.requeue_running_after_reboot(&job.id, &reason)?;
            marker.state = BootRequeueState::Requeued;
            write_json_atomic(&marker_path, &marker)?;
        }
        Ok(())
    }

    /// Whether this host opted in (machine-global `queue.boot_requeue.enabled =
    /// true`). Off by default: until a requeue is visible on the pull request
    /// itself, a host requeues only when its operator chose to.
    fn boot_requeue_enabled(&self) -> bool {
        if let Some(enabled) = self.boot_requeue_override {
            return enabled;
        }
        crate::config::LoadedConfig::load_machine_global_from_dir(self.global_dir.clone())
            .ok()
            .and_then(|config| {
                config
                    .get(BOOT_REQUEUE_CONFIG_KEY)
                    .and_then(toml::Value::as_bool)
            })
            .unwrap_or(false)
    }

    /// The marker of a requeue this job started and did not finish.
    fn intent_marker(&self, job_id: &str) -> io::Result<Option<(PathBuf, BootRequeueMarker)>> {
        let entries = match fs::read_dir(self.boot_requeue_dir()) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let prefix = format!("{job_id}@");
        for entry in entries {
            let path = entry?.path();
            if !path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(&prefix))
            {
                continue;
            }
            let marker = serde_json::from_slice::<BootRequeueMarker>(&fs::read(&path)?)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            if marker.state == BootRequeueState::Intent && marker.job_id == job_id {
                return Ok(Some((path, marker)));
            }
        }
        Ok(None)
    }

    fn boot_requeue_dir(&self) -> PathBuf {
        self.worker_dir().join("boot-requeue")
    }

    fn boot_requeue_marker_path(&self, job_id: &str, dead_boot: &str) -> PathBuf {
        let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(dead_boot.as_bytes()));
        self.boot_requeue_dir()
            .join(format!("{job_id}@{}.json", &digest[..16]))
    }

    /// Whether any marker records an earlier boot requeue of `job_id`.
    fn job_was_requeued_after_a_reboot(&self, job_id: &str) -> io::Result<bool> {
        let entries = match fs::read_dir(self.boot_requeue_dir()) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        let prefix = format!("{job_id}@");
        for entry in entries {
            if entry?.file_name().to_string_lossy().starts_with(&prefix) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn read_exact_receipt(&self, job_id: &str) -> io::Result<Option<WorkerReceipt>> {
        let _receipt_lock = acquire_worker_receipt_ownership_lock(&self.state_dir)?;
        let bytes = match fs::read(self.receipt_path(job_id)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let receipt = serde_json::from_slice::<WorkerReceipt>(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if receipt.job_id != job_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "worker receipt job identity changed",
            ));
        }
        Ok(Some(receipt))
    }

    fn release_host_pool_leases(&self, job_id: &str) -> Result<(), SupervisorError> {
        HostPoolLeaseStore::new(default_lease_path(&self.state_dir)).release_for_job(job_id)?;
        DaemonWorkerCapacity::new(&self.state_dir).release_queue_work(job_id)?;
        Ok(())
    }

    fn heartbeat_running_worker_capacity(&self) -> Result<(), SupervisorError> {
        let request_store = QueueRequestStore::new(&self.state_dir)?;
        let mut queue = Queue::new(&self.state_dir)?;
        let capacity = DaemonWorkerCapacity::new(&self.state_dir);
        let running = queue.get_running()?;
        capacity
            .release_inactive_queue_claims(&running.iter().map(|job| job.id.clone()).collect())?;
        for job in running {
            // Native daemon capacity is not a generic marker for every
            // Running queue row. Foreground-owned work is supervised by its
            // caller and must never be adopted or heartbeated by this daemon.
            // In particular, a foreground worker that vanished before writing
            // a receipt must not keep a daemon slot alive forever.
            let Ok(Some(envelope)) = request_store.load(&job.id) else {
                capacity.release_queue_work(&job.id)?;
                continue;
            };
            if envelope.job_id != job.id || !envelope.is_daemon_admissible() {
                capacity.release_queue_work(&job.id)?;
                continue;
            }
            let probe = DaemonWorkerClaim::queue(&job.id, "");
            if capacity.heartbeat_existing(&probe)? {
                continue;
            }
            if envelope.is_metadata_authority_controller() {
                continue;
            }
            let authority = envelope
                .provenance
                .as_ref()
                .map_or("unknown-running-request", |provenance| {
                    provenance.head_sha.as_str()
                })
                .to_owned();
            if !capacity.claim_or_heartbeat(&DaemonWorkerClaim::queue(&job.id, &authority))? {
                return Err(SupervisorError::Outcome(
                    "native worker capacity is owned by another daemon runtime".to_owned(),
                ));
            }
        }
        Ok(())
    }

    fn cleanup_termination_transaction(
        &self,
        transaction: &crate::execution_termination::TerminationTransaction,
    ) -> Result<(), SupervisorError> {
        let _receipt_lock = acquire_worker_receipt_ownership_lock(&self.state_dir)?;
        let path = self.receipt_path(&transaction.job_id);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                TerminationStore::new(&self.state_dir).remove(&transaction.job_id)?;
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        let observed = serde_json::from_slice::<WorkerReceipt>(&bytes).ok();
        if observed
            .as_ref()
            .is_some_and(|receipt| transaction.matches_receipt(receipt))
        {
            remove_if_present(&path)?;
        }
        TerminationStore::new(&self.state_dir).remove(&transaction.job_id)?;
        Ok(())
    }

    fn complete_worker_termination(
        &mut self,
        job_id: &str,
        action: TerminationAction,
    ) -> Result<Option<crate::execution_termination::TerminationTransaction>, SupervisorError> {
        let store = TerminationStore::new(&self.state_dir);
        let mut child = self.children.remove(job_id);
        let mut transaction = if let Some(transaction) = store.load(job_id)? {
            let mut transaction = transaction;
            // Once `begin` has durably recorded the frozen process-tree
            // snapshot, that transaction is the recovery authority. The
            // separately published worker receipt may disappear in a crash
            // after the transaction commit; requiring it here would strand a
            // tree that we can still prove dead from the durable snapshot.
            // A receipt that is present remains a generation CAS fence: never
            // apply an old transaction to a replacement worker generation.
            if let Some(receipt) = self.read_exact_receipt(job_id)?
                && !transaction.matches_receipt(&receipt)
            {
                if let Some(child) = child {
                    self.children.insert(job_id.to_owned(), child);
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "durable termination transaction receipt generation changed",
                )
                .into());
            }
            if transaction.action == TerminationAction::Defer && action == TerminationAction::Cancel
            {
                store.promote_to_cancel(&mut transaction)?;
            } else if transaction.action != action {
                if let Some(child) = child {
                    self.children.insert(job_id.to_owned(), child);
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "worker termination action changed",
                )
                .into());
            }
            transaction
        } else {
            let receipt = match self.observe_cancellation_receipt(job_id)? {
                WorkerObservation::Alive(receipt) => receipt,
                WorkerObservation::Dead | WorkerObservation::Unknown => {
                    if let Some(child) = child {
                        self.children.insert(job_id.to_owned(), child);
                    }
                    return Ok(None);
                }
            };
            store.begin(&receipt, action)?
        };
        if !store.prove_tree_dead(&mut transaction, child.as_mut())? {
            if let Some(child) = child {
                self.children.insert(job_id.to_owned(), child);
            }
            return Ok(None);
        }
        if transaction.phase < TerminationPhase::LeasesReleased {
            self.release_host_pool_leases(job_id)?;
            store.mark_leases_released(&mut transaction)?;
        }
        Ok(Some(transaction))
    }

    fn observe_receipt_with_probe(
        &self,
        job_id: &str,
        probe: impl FnOnce(&WorkerReceipt) -> ProcessLiveness,
    ) -> io::Result<WorkerObservation> {
        let _receipt_lock = acquire_worker_receipt_ownership_lock(&self.state_dir)?;
        let path = self.receipt_path(job_id);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(WorkerObservation::Dead);
            }
            Err(error) => return Err(error),
        };
        let receipt: WorkerReceipt = if let Ok(receipt) = serde_json::from_slice(&bytes) {
            receipt
        } else {
            return Ok(WorkerObservation::Unknown);
        };
        if receipt.job_id != job_id {
            return Ok(WorkerObservation::Unknown);
        }
        match probe(&receipt) {
            ProcessLiveness::Alive => Ok(WorkerObservation::Alive(receipt)),
            ProcessLiveness::Dead => {
                remove_if_present(&path)?;
                Ok(WorkerObservation::Dead)
            }
            ProcessLiveness::Unknown => Ok(WorkerObservation::Unknown),
        }
    }

    fn worker_dir(&self) -> PathBuf {
        self.state_dir.join("queue-workers")
    }
    fn receipt_path(&self, job_id: &str) -> PathBuf {
        self.worker_dir().join(format!("{job_id}.json"))
    }
    fn remove_receipt_if_present(&self, job_id: &str) -> io::Result<()> {
        let _receipt_lock = acquire_worker_receipt_ownership_lock(&self.state_dir)?;
        remove_if_present(&self.receipt_path(job_id))
    }
    fn log_path(&self, job_id: &str) -> PathBuf {
        self.worker_dir().join(format!("{job_id}.log"))
    }
}

struct RunningResourceClaims {
    claims: BTreeSet<String>,
    errors: Vec<String>,
}

fn running_resource_claims(
    running: &[Job],
    store: &QueueRequestStore,
) -> Result<RunningResourceClaims, QueueRequestError> {
    let mut claims = BTreeSet::new();
    let mut errors = Vec::new();
    for job in running {
        match store.load(&job.id) {
            Ok(Some(envelope)) if envelope.job_id == job.id => {
                claims.extend(resource_claims(&envelope));
            }
            Ok(Some(envelope)) => errors.push(format!(
                "{}: queued execution request belongs to {}",
                job.id, envelope.job_id
            )),
            Ok(None) => errors.push(format!("{}: queued execution request is missing", job.id)),
            Err(error) if request_error_is_job_local(&error) => {
                errors.push(format!("{}: {error}", job.id));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(RunningResourceClaims { claims, errors })
}

/// The jobs of one checkout, as the schedule compares them.
fn looked_for(entries: &[(Job, crate::queue_request::ExecutionProvenance)]) -> Jobs {
    let key = |job: &Job| {
        let running = job.status == JobStatus::Running;
        (job.id.clone(), running, job.cancel_requested_at.is_some())
    };
    entries.iter().map(|(job, _)| key(job)).collect()
}

/// The provenance of a ship request whose pull request the supervisor asks GitHub about. The queue
/// row is bound to the immutable request snapshot, so a mixed or tampered envelope cannot put its
/// own pull request head or repository in the place of the job's.
fn observable_ship<'a>(
    job: &Job,
    envelope: &'a crate::queue_request::QueuedExecutionEnvelope,
) -> Option<&'a crate::queue_request::ExecutionProvenance> {
    let QueuedExecutionRequest::Ship(request) = &envelope.request else {
        return None;
    };
    envelope.provenance.as_ref().filter(|provenance| {
        envelope.cwd == provenance.canonical_cwd
            && job.sha == request.sha
            && provenance.repo_slug.as_deref() == Some(request.repo.as_str())
    })
}

fn requires_merged_ship_observation(job: &Job) -> bool {
    // A cancellation request is not a terminal disposition.  We still need
    // to reconcile a running job against GitHub so an already-merged proof can
    // upgrade an untyped operator cancellation and release the local claim.
    // Without this, a foreground worker that disappeared before publishing a
    // receipt can keep its queue slot forever.
    //
    // A job that already holds an exact-head merged proof has nothing left to
    // observe; re-querying the provider every tick would only add load while
    // the row waits on its other finalization gates.
    let proven = job.cancellation_proof.as_ref().is_some_and(|proof| {
        proof.cause == CancellationCause::AlreadyMerged && proof.head_sha == job.sha
    });
    matches!(job.status, JobStatus::Pending | JobStatus::Running) && !proven
}

fn request_error_is_job_local(error: &QueueRequestError) -> bool {
    matches!(
        error,
        QueueRequestError::Json(_)
            | QueueRequestError::UnsupportedSchema { .. }
            | QueueRequestError::InvalidSnapshot { .. }
    )
}

#[cfg(all(test, unix))]
fn terminate_process_group(pid: u32) -> bool {
    crate::worker_process_custody::terminate_detached_worker_tree(pid).is_ok()
}

#[cfg_attr(
    windows,
    expect(
        clippy::unnecessary_wraps,
        reason = "the Unix implementation is fallible and callers share one cross-platform API"
    )
)]
fn worker_generation() -> io::Result<String> {
    #[cfg(unix)]
    {
        let mut bytes = [0_u8; 32];
        File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        Ok(hex::encode(bytes))
    }
    #[cfg(not(unix))]
    {
        Ok(format!(
            "{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ))
    }
}

fn admissible(envelope: &QueuedExecutionEnvelope, occupied: &BTreeSet<String>) -> bool {
    envelope.provenance.is_some()
        && resource_claims(envelope)
            .iter()
            .all(|claim| !occupied.contains(claim))
}

fn resource_claims(envelope: &QueuedExecutionEnvelope) -> BTreeSet<String> {
    let mut claims = envelope
        .resource_plan
        .exclusive_claims
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    if !envelope.resource_plan.cloud_targets.is_empty() {
        claims.insert("capacity:cloud".to_owned());
    }
    claims.extend(
        envelope
            .resource_plan
            .host_pools
            .iter()
            .map(|pool| format!("capacity:host-pool:{}", pool.pool_name)),
    );
    claims.extend(
        envelope
            .resource_plan
            .vm_slots
            .iter()
            .map(|slot| format!("capacity:vm-slot:{}", slot.key)),
    );
    claims
}

fn process_liveness(receipt: &WorkerReceipt) -> ProcessLiveness {
    #[cfg(unix)]
    {
        let output = Command::new("/bin/ps")
            .args(["-p", &receipt.pid.to_string(), "-o", "command="])
            .output();
        let Ok(output) = output else {
            return ProcessLiveness::Unknown;
        };
        let command = String::from_utf8_lossy(&output.stdout);
        if output.status.success()
            && command.contains("execution-worker")
            && command.contains(&receipt.job_id)
            && command.contains(&receipt.generation)
        {
            ProcessLiveness::Alive
        } else if !output.status.success() && !output.stderr.is_empty() {
            ProcessLiveness::Unknown
        } else {
            ProcessLiveness::Dead
        }
    }
    #[cfg(windows)]
    {
        // Daemon ownership is intentionally disabled on Windows in this
        // bounded slice. Never invoke CIM/PowerShell from cross-platform unit
        // tests or pretend that process identity can be proven here.
        let _ = receipt;
        ProcessLiveness::Unknown
    }
}

/// Remove one unchanged receipt only when its exact process generation is
/// proven dead. A live/unprobeable process or a concurrently replaced receipt
/// remains fail-closed.
pub(crate) fn retire_worker_receipt_if_proven_dead(
    path: &Path,
    expected: &WorkerReceipt,
    ownership: &WorkerReceiptOwnershipGuard,
) -> io::Result<bool> {
    retire_worker_receipt_if_proven_dead_with(path, expected, ownership, || {})
}

fn retire_worker_receipt_if_proven_dead_with(
    path: &Path,
    expected: &WorkerReceipt,
    _ownership: &WorkerReceiptOwnershipGuard,
    after_dead_probe: impl FnOnce(),
) -> io::Result<bool> {
    if process_liveness(expected) != ProcessLiveness::Dead {
        return Ok(false);
    }
    after_dead_probe();
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    let Ok(observed) = serde_json::from_slice::<WorkerReceipt>(&bytes) else {
        return Ok(false);
    };
    if observed != *expected {
        return Ok(false);
    }
    remove_if_present(path)?;
    Ok(true)
}

/// Verify that this exact process was fenced by the daemon before executing.
pub fn verify_worker_authority(state_dir: &Path, job_id: &str, generation: &str) -> io::Result<()> {
    let path = state_dir
        .join("queue-workers")
        .join(format!("{job_id}.json"));
    let deadline = Instant::now() + StdDuration::from_secs(3);
    loop {
        match fs::read(&path) {
            Ok(bytes) => {
                let receipt: WorkerReceipt = serde_json::from_slice(&bytes)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                if receipt.job_id == job_id
                    && receipt.generation == generation
                    && receipt.pid == std::process::id()
                {
                    return Ok(());
                }
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "worker receipt does not authorize this exact process generation",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && Instant::now() < deadline => {
                thread::sleep(StdDuration::from_millis(20));
            }
            Err(error) => return Err(error),
        }
    }
}

fn write_json_atomic(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(path)?;
    crate::durable_file::replace_json(path, value, false)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::host_pool::{HostPoolLeaseRequest, HostPoolLeaseStore, default_lease_path};
    use crate::job::{JobKind, Priority, TargetResult, TargetStatus, ValidationMode};
    use crate::queue_request::{
        JobResourcePlan, QueueOutcomeStore, QueuedExecutionKind, QueuedExecutionOutcome,
        QueuedExecutionRequest, QueuedShipDispositionKind, QueuedShipRequest,
    };
    use crate::ship_state::ShipState;
    #[cfg(unix)]
    use crate::test_support::lock_process_tree_for_test;

    fn envelope(claims: &[&str], provenance: bool) -> QueuedExecutionEnvelope {
        use crate::job::{Priority, ValidationMode};
        use crate::queue_request::{
            ExecutionProvenance, QUEUED_EXECUTION_SCHEMA_VERSION, QueuedExecutionKind,
            QueuedExecutionRequest, QueuedRunRequest,
        };
        QueuedExecutionEnvelope {
            schema_version: QUEUED_EXECUTION_SCHEMA_VERSION,
            job_id: "job".to_owned(),
            kind: QueuedExecutionKind::Run,
            cwd: PathBuf::from("/repo"),
            created_at: Utc::now(),
            execution_owner: QueuedExecutionOwner::Daemon,
            provenance: provenance.then(|| ExecutionProvenance {
                canonical_cwd: PathBuf::from("/repo"),
                repo_root: PathBuf::from("/repo"),
                repo_slug: None,
                head_sha: "abc".to_owned(),
                tree_signature: "tree".to_owned(),
                config_signature: Some("config".to_owned()),
            }),
            resource_plan: JobResourcePlan {
                exclusive_claims: claims.iter().map(ToString::to_string).collect(),
                ..JobResourcePlan::default()
            },
            request: QueuedExecutionRequest::Run(QueuedRunRequest {
                branch: "main".to_owned(),
                sha: "abc".to_owned(),
                mode: ValidationMode::Full,
                priority: Priority::Normal,
                warm_disabled: false,
                fail_fast: false,
                resume_from: None,
                targets: Vec::new(),
            }),
        }
    }

    #[test]
    fn unrelated_claims_do_not_conflict() {
        let occupied = BTreeSet::from(["repo:a".to_owned()]);
        assert!(admissible(&envelope(&["repo:b"], true), &occupied));
    }

    #[test]
    fn conflicting_claims_and_legacy_requests_fail_closed() {
        let occupied = BTreeSet::from(["repo:a".to_owned()]);
        assert!(!admissible(&envelope(&["repo:a"], true), &occupied));
        assert!(!admissible(&envelope(&[], false), &BTreeSet::new()));
    }

    #[cfg(unix)]
    #[test]
    fn pid_reuse_without_exact_worker_identity_is_rejected() {
        let receipt = WorkerReceipt {
            job_id: "not-on-this-command".to_owned(),
            generation: "unique-generation".to_owned(),
            pid: std::process::id(),
            started_at: Utc::now(),
            boot_id: None,
        };
        assert_eq!(process_liveness(&receipt), ProcessLiveness::Dead);
    }

    #[cfg(unix)]
    #[test]
    fn dead_receipt_retirement_serializes_concurrent_replacement() {
        let temp = tempfile::tempdir().expect("tempdir");
        let ownership = acquire_worker_receipt_ownership_lock(temp.path()).expect("ownership");
        let path = temp.path().join("queue-workers/worker.json");
        let expected = WorkerReceipt {
            job_id: "job".to_owned(),
            generation: "dead-generation".to_owned(),
            pid: std::process::id(),
            started_at: Utc::now(),
            boot_id: None,
        };
        let replacement = WorkerReceipt {
            generation: "replacement-generation".to_owned(),
            ..expected.clone()
        };
        write_json_atomic(&path, &expected).expect("expected receipt");

        let (replace_tx, replace_rx) = std::sync::mpsc::channel();
        let (published_tx, published_rx) = std::sync::mpsc::channel();
        let state_dir = temp.path().to_path_buf();
        let replacement_path = path.clone();
        let replacement_writer = replacement.clone();
        let writer = thread::spawn(move || {
            replace_rx.recv().expect("replacement boundary");
            let _ownership =
                acquire_worker_receipt_ownership_lock(&state_dir).expect("writer ownership");
            write_json_atomic(&replacement_path, &replacement_writer).expect("replacement receipt");
            published_tx.send(()).expect("published");
        });

        assert!(
            retire_worker_receipt_if_proven_dead_with(&path, &expected, &ownership, || {
                replace_tx.send(()).expect("release replacement");
                assert!(
                    published_rx
                        .recv_timeout(StdDuration::from_millis(50))
                        .is_err(),
                    "replacement writer escaped the ownership transaction"
                );
            })
            .expect("retire attempt")
        );
        drop(ownership);
        published_rx
            .recv_timeout(StdDuration::from_secs(2))
            .expect("replacement publishes after retirement unlock");
        writer.join().expect("replacement writer");
        assert_eq!(
            serde_json::from_slice::<WorkerReceipt>(&fs::read(path).expect("retained receipt"))
                .expect("receipt json"),
            replacement
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_worker_identity_fails_closed_without_process_probe() {
        let receipt = WorkerReceipt {
            job_id: "job".to_owned(),
            generation: "generation".to_owned(),
            pid: std::process::id(),
            started_at: Utc::now(),
            boot_id: None,
        };
        assert_eq!(process_liveness(&receipt), ProcessLiveness::Unknown);
    }

    fn queued_job(state_dir: &Path, job_id: &str) -> Job {
        let mut job = Job::create(
            "abc",
            "main",
            vec!["local".to_owned()],
            ValidationMode::Full,
            Priority::Normal,
        )
        .with_kind(JobKind::Run);
        job.id = job_id.to_owned();
        let mut queue = Queue::new(state_dir).expect("queue");
        queue.enqueue(job.clone()).expect("enqueue");
        let mut request = envelope(&[&format!("repo:{job_id}")], true);
        request.job_id = job_id.to_owned();
        QueueRequestStore::new(state_dir)
            .expect("store")
            .save(&request)
            .expect("request");
        job
    }

    fn queued_foreground_job(state_dir: &Path, job_id: &str) -> Job {
        let job = queued_job(state_dir, job_id);
        let store = QueueRequestStore::new(state_dir).expect("store");
        let mut request = store.load(job_id).expect("load").expect("request");
        request.execution_owner = QueuedExecutionOwner::Foreground;
        request.provenance = None;
        store.save(&request).expect("foreground request");
        job
    }

    fn queued_ship_job(state_dir: &Path, job_id: &str, sha: &str) -> Job {
        queued_ship_job_on(state_dir, job_id, sha, "feature/durable")
    }

    fn queued_ship_job_on(state_dir: &Path, job_id: &str, sha: &str, branch: &str) -> Job {
        let mut job = Job::create(
            sha,
            branch,
            vec!["local".to_owned()],
            ValidationMode::Full,
            Priority::Normal,
        )
        .with_kind(JobKind::Ship);
        job.id = job_id.to_owned();
        Queue::new(state_dir)
            .expect("queue")
            .enqueue(job.clone())
            .expect("enqueue");
        let mut request = envelope(&["repo:owner/repo"], true);
        request.job_id = job_id.to_owned();
        request.kind = QueuedExecutionKind::Ship;
        request.cwd = state_dir.to_path_buf();
        request.request = QueuedExecutionRequest::Ship(QueuedShipRequest {
            pr: 438,
            repo: "owner/repo".to_owned(),
            branch: branch.to_owned(),
            base_branch: "main".to_owned(),
            sha: sha.to_owned(),
            commit_subject: "durable execution".to_owned(),
            pr_url: None,
            pr_title: None,
            mode: ValidationMode::Full,
            priority: Priority::Normal,
            warm_disabled: false,
            fail_fast: false,
            resume_from: None,
            advisory_targets: BTreeSet::new(),
            adopt_head: false,
            metadata_authority_receipt: None,
            leave_unarmed: false,
            targets: Vec::new(),
        });
        QueueRequestStore::new(state_dir)
            .expect("store")
            .save(&request)
            .expect("request");
        job
    }

    #[cfg(unix)]
    fn host_pool_lease_request(job_id: &str) -> HostPoolLeaseRequest {
        HostPoolLeaseRequest {
            pool_name: "local_macs".to_owned(),
            member_id: "m5".to_owned(),
            target_name: "mac".to_owned(),
            backend: "local".to_owned(),
            host: None,
            job_id: Some(job_id.to_owned()),
            branch: "feature/durable".to_owned(),
            sha: "exact-head".to_owned(),
            max_concurrency: 1,
            lease_stale_seconds: 180,
        }
    }

    #[allow(dead_code)] // Exercised by Unix controller-process tests; Windows still compiles the shared fixture.
    fn queued_metadata_job(state_dir: &Path, job_id: &str) -> Job {
        let mut job = Job::create(
            "b".repeat(40),
            "docs/fast-path",
            Vec::new(),
            ValidationMode::Full,
            Priority::Normal,
        )
        .with_kind(JobKind::Ship);
        job.id = job_id.to_owned();
        Queue::new(state_dir)
            .expect("queue")
            .enqueue(job.clone())
            .expect("enqueue");
        let mut request = envelope(&[], true);
        request.job_id = job_id.to_owned();
        request.kind = QueuedExecutionKind::Ship;
        request.resource_plan = JobResourcePlan::default();
        request.request = QueuedExecutionRequest::Ship(QueuedShipRequest {
            pr: 42,
            repo: "owner/repo".to_owned(),
            branch: "docs/fast-path".to_owned(),
            base_branch: "main".to_owned(),
            sha: "b".repeat(40),
            commit_subject: "docs".to_owned(),
            pr_url: None,
            pr_title: None,
            mode: ValidationMode::Full,
            priority: Priority::Normal,
            warm_disabled: false,
            fail_fast: false,
            resume_from: None,
            advisory_targets: BTreeSet::new(),
            adopt_head: false,
            metadata_authority_receipt: Some(crate::metadata_authority::MetadataAuthorityReceipt {
                schema_version: 1,
                repository: "owner/repo".to_owned(),
                pull_request: 42,
                base_ref: "main".to_owned(),
                base_sha: "a".repeat(40),
                head_sha: "b".repeat(40),
                tree_sha: "c".repeat(40),
                observation_target: "mac".to_owned(),
                policy_digest: "d".repeat(64),
                changed_paths_digest: "e".repeat(64),
                required_checks_digest: "f".repeat(64),
                changed_paths: vec!["docs/guide.md".to_owned()],
                required_checks: vec!["docs".to_owned()],
                hosted_checks: vec![crate::metadata_authority::HostedCheckObservation {
                    name: "docs".to_owned(),
                    status: "COMPLETED".to_owned(),
                    conclusion: "SUCCESS".to_owned(),
                    producer: "app:15368".to_owned(),
                }],
            }),
            leave_unarmed: false,
            targets: Vec::new(),
        });
        QueueRequestStore::new(state_dir)
            .expect("store")
            .save(&request)
            .expect("request");
        job
    }

    fn merged_cancellations(
        state_dir: &Path,
        status: JobStatus,
        merged_head: Option<&str>,
    ) -> Vec<AlreadyMergedCancellation> {
        let jobs = Queue::new(state_dir)
            .expect("queue")
            .get_all()
            .expect("jobs");
        let store = QueueRequestStore::new(state_dir).expect("requests");
        let mut observer = AlreadyMergedObserver::from_config(&crate::config::LoadedConfig {
            data: toml::Table::new(),
            global_dir: state_dir.join("global"),
            project_dir: None,
            local_dir: None,
            local_overlay_source: crate::config::LocalOverlaySource::None,
        });
        let fetch = |_: &str, _: u64| merged_head.map(str::to_owned);
        match status {
            JobStatus::Pending => observer.observe_pending_with(&jobs, &store, fetch),
            JobStatus::Running => observer.observe_running_with(&jobs, &store, fetch),
            _ => panic!("unsupported status"),
        }
    }

    #[cfg(unix)]
    fn fake_worker(temp: &Path) -> PathBuf {
        let path = temp.join("fake-worker.sh");
        crate::test_support::write_executable_script(&path, "#!/bin/sh\n/bin/sleep 30\n");
        path
    }

    #[cfg(unix)]
    fn fake_worker_tree(temp: &Path) -> PathBuf {
        let path = temp.join("fake-worker-tree.sh");
        let pid_path = temp.join("descendant.pid");
        crate::test_support::write_executable_script(
            &path,
            &format!(
                "#!/bin/sh\n/bin/sleep 300 & echo $! > '{}'\nwait\n",
                pid_path.display()
            ),
        );
        path
    }

    #[cfg(unix)]
    fn process_is_running(pid: &str) -> bool {
        let output = Command::new("/bin/ps")
            .args(["-p", pid, "-o", "stat="])
            .stderr(Stdio::null())
            .output();
        output.is_ok_and(|output| {
            output.status.success()
                && !String::from_utf8_lossy(&output.stdout)
                    .trim_start()
                    .starts_with('Z')
        })
    }

    #[cfg(unix)]
    fn wait_for_live_descendant(pid_path: &Path) -> String {
        let deadline = Instant::now() + StdDuration::from_secs(15);
        loop {
            if let Ok(pid) = fs::read_to_string(pid_path) {
                let pid = pid.trim();
                if pid.parse::<u32>().is_ok_and(|pid| pid > 0) && process_is_running(pid) {
                    return pid.to_owned();
                }
            }
            assert!(
                Instant::now() < deadline,
                "fixture descendant did not publish a live nonzero PID at {}",
                pid_path.display()
            );
            thread::sleep(StdDuration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn daemon_restart_adopts_exact_live_worker_without_replay() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_job(temp.path(), "restart-adopt");
        let binary = fake_worker(temp.path());
        let mut first = ExecutionSupervisor::new(
            binary.clone(),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        first.tick().expect("first tick");
        let mut live_child = first
            .children
            .remove("restart-adopt")
            .expect("spawned child");
        drop(first);

        let mut restarted = ExecutionSupervisor::new(
            binary,
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        restarted.tick().expect("restart tick");
        assert!(
            restarted.children.is_empty(),
            "adopted worker must not be replayed"
        );
        assert_eq!(
            Queue::new(temp.path())
                .expect("queue")
                .get("restart-adopt")
                .expect("read")
                .expect("job")
                .status,
            JobStatus::Running,
        );
        live_child.kill().expect("kill fixture worker");
        live_child.wait().expect("wait fixture worker");
    }

    #[cfg(unix)]
    #[test]
    fn terminal_validation_keeps_a_live_post_validation_worker_receipt() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_job(temp.path(), "post-validation");
        let binary = fake_worker(temp.path());
        let mut first = ExecutionSupervisor::new(
            binary.clone(),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        first.tick().expect("first tick");
        let child = first
            .children
            .remove("post-validation")
            .expect("spawned child");
        let mut queue = Queue::new(temp.path()).expect("queue");
        let completed = queue
            .get("post-validation")
            .expect("read")
            .expect("job")
            .complete()
            .expect("complete");
        queue.update(&completed).expect("persist completion");
        drop(first);

        let mut restarted = ExecutionSupervisor::new(
            binary,
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        restarted.tick().expect("restart tick");
        assert!(restarted.receipt_path("post-validation").exists());
        terminate_process_group(child.id());
        let mut child = child;
        let _ = child.wait();
        restarted.tick().expect("cleanup tick");
        assert!(!restarted.receipt_path("post-validation").exists());
    }

    #[cfg(unix)]
    #[test]
    fn queue_absent_recovery_reaps_stale_child_before_receipt_preflight() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut supervisor = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        fs::create_dir_all(supervisor.worker_dir()).expect("worker dir");

        let mut exited_child = Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("exited child");
        exited_child.wait().expect("wait for child");
        supervisor
            .children
            .insert("dead-owner".to_owned(), exited_child);

        let dead_receipt_path = supervisor.receipt_path("dead-owner");
        write_json_atomic(
            &dead_receipt_path,
            &WorkerReceipt {
                job_id: "dead-owner".to_owned(),
                generation: "fabricated-generation".to_owned(),
                // A live PID with the wrong exact worker identity is hostile
                // PID-reuse input and must be proven dead for this receipt.
                pid: std::process::id(),
                started_at: Utc::now(),
                boot_id: None,
            },
        )
        .expect("dead receipt");

        let unknown_receipt_path = supervisor.receipt_path("unknown-owner");
        fs::write(&unknown_receipt_path, b"not-json").expect("unknown receipt");

        // This is the ordering used by tick: clear stale in-memory ownership,
        // then remove only receipts whose exact generation is proven dead.
        supervisor.reap_owned_children().expect("reap stale child");
        supervisor
            .recover_queue_absent()
            .expect("recovery preflight");

        assert!(!supervisor.children.contains_key("dead-owner"));
        assert!(
            !dead_receipt_path.exists(),
            "a provably dead receipt must be removed before detached recovery"
        );
        assert!(
            unknown_receipt_path.exists(),
            "ambiguous receipt ownership must remain fail-closed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn queue_absent_recovery_flight_preserves_orphan_worker_ownership_receipt() {
        let temp = tempfile::tempdir().expect("tempdir");
        let supervisor = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        fs::create_dir_all(supervisor.worker_dir()).expect("worker dir");
        let receipt_path = supervisor.receipt_path("preserved-owner");
        write_json_atomic(
            &receipt_path,
            &WorkerReceipt {
                job_id: "preserved-owner".to_owned(),
                generation: "preserved-generation".to_owned(),
                // The test process is live but cannot match this fabricated
                // worker identity, so the normal receipt sweep proves it dead.
                pid: std::process::id(),
                started_at: Utc::now(),
                boot_id: None,
            },
        )
        .expect("receipt");

        supervisor
            .queue_absent_recovery_in_flight
            .store(true, std::sync::atomic::Ordering::Release);
        supervisor
            .sweep_terminal_receipts()
            .expect("concurrent sweep");

        assert!(
            receipt_path.exists(),
            "a queue-absence recovery must retain the orphan ownership evidence it validates"
        );

        supervisor
            .queue_absent_recovery_in_flight
            .store(false, std::sync::atomic::Ordering::Release);
        supervisor
            .sweep_terminal_receipts()
            .expect("post-recovery sweep");
        assert!(
            !receipt_path.exists(),
            "ordinary terminal receipt cleanup resumes after recovery exits"
        );
    }

    #[cfg(unix)]
    #[test]
    fn manual_cancellation_terminates_the_worker_process_group() {
        let _tree_test = lock_process_tree_for_test();
        let temp = tempfile::tempdir().expect("tempdir");
        queued_job(temp.path(), "cancel-tree");
        let mut supervisor = ExecutionSupervisor::new(
            fake_worker_tree(temp.path()),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor.tick().expect("start worker");
        let pid_path = temp.path().join("descendant.pid");
        let descendant = wait_for_live_descendant(&pid_path);

        let mut queue = Queue::new(temp.path()).expect("queue");
        let cancelled = queue
            .get("cancel-tree")
            .expect("read")
            .expect("job")
            .request_cancel_with_reason(Some("operator cancel".to_owned()))
            .expect("request cancel");
        queue.update(&cancelled).expect("persist cancel");
        queued_job(temp.path(), "replacement");
        assert_eq!(
            queue.get("cancel-tree").expect("read").expect("job").status,
            JobStatus::Running,
            "requested cancellation must retain capacity until the exact tree exits"
        );
        supervisor.tick().expect("terminate cancelled worker");

        let deadline = Instant::now() + StdDuration::from_secs(5);
        while process_is_running(descendant.trim()) && Instant::now() < deadline {
            thread::sleep(StdDuration::from_millis(10));
        }
        assert!(!process_is_running(descendant.trim()));
        assert_eq!(
            queue.get("cancel-tree").expect("read").expect("job").status,
            JobStatus::Cancelled
        );
        assert!(
            QueueOutcomeStore::new(temp.path())
                .expect("outcomes")
                .load("cancel-tree")
                .expect("load")
                .is_some(),
            "confirmed process-tree death must leave a terminal receipt"
        );
        assert_eq!(
            queue
                .get("replacement")
                .expect("read")
                .expect("replacement")
                .status,
            JobStatus::Running,
            "capacity may be reused only after exact process-tree death"
        );
        assert!(!supervisor.receipt_path("cancel-tree").exists());
        let mut replacement = supervisor.children.remove("replacement").expect("worker");
        terminate_process_group(replacement.id());
        let _ = replacement.wait();
    }

    #[cfg(unix)]
    #[test]
    fn gen42_issues_436_437_exact_merge_kills_tree_types_outcome_and_releases_capacity() {
        let _tree_test = lock_process_tree_for_test();
        let temp = tempfile::tempdir().expect("tempdir");
        queued_ship_job(temp.path(), "merged-tree", "exact-head");
        let mut supervisor = ExecutionSupervisor::new(
            fake_worker_tree(temp.path()),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor.tick().expect("start worker");
        let pid_path = temp.path().join("descendant.pid");
        let descendant = wait_for_live_descendant(&pid_path);
        let lease_store = HostPoolLeaseStore::new(default_lease_path(temp.path()));
        let merged_lease = lease_store
            .acquire(&host_pool_lease_request("merged-tree"))
            .expect("acquire merged-tree lease")
            .expect("merged-tree lease");
        assert!(
            lease_store
                .acquire(&host_pool_lease_request("replacement"))
                .expect("capacity probe before death")
                .is_none(),
            "host-pool capacity must remain fenced while the worker tree is alive"
        );
        queued_job(temp.path(), "replacement");
        let cancellations =
            merged_cancellations(temp.path(), JobStatus::Running, Some("exact-head"));
        assert_eq!(cancellations.len(), 1);
        supervisor.merged_running = cancellations;
        supervisor
            .record_merges()
            .expect("request exact-head cancellation");
        assert_eq!(
            Queue::new(temp.path())
                .expect("queue")
                .get("merged-tree")
                .expect("read")
                .expect("job")
                .status,
            JobStatus::Running,
            "capacity remains claimed until tree death is proven"
        );
        supervisor.tick().expect("terminate exact tree");
        let deadline = Instant::now() + StdDuration::from_secs(5);
        while process_is_running(descendant.trim()) && Instant::now() < deadline {
            thread::sleep(StdDuration::from_millis(10));
        }
        assert!(!process_is_running(descendant.trim()));
        let mut queue = Queue::new(temp.path()).expect("queue");
        let cancelled = queue.get("merged-tree").expect("read").expect("job");
        assert_eq!(cancelled.status, JobStatus::Cancelled);
        assert_eq!(
            cancelled.cancellation_reason.as_deref(),
            Some(crate::queue::ALREADY_MERGED_CANCEL_REASON)
        );
        let outcome = QueueOutcomeStore::new(temp.path())
            .expect("outcomes")
            .load("merged-tree")
            .expect("load")
            .expect("merged-tree outcome");
        let QueuedExecutionOutcome::Ship {
            post_validation: Some(disposition),
            ..
        } = outcome
        else {
            panic!("expected ship outcome with terminal disposition");
        };
        assert_eq!(disposition.kind, QueuedShipDispositionKind::AlreadyMerged);
        assert_eq!(disposition.exit_code, 0);
        assert!(
            lease_store
                .leases()
                .expect("leases after cancellation")
                .iter()
                .all(|lease| lease.lease_id != merged_lease.lease_id),
            "confirmed process-tree death must durably release the killed worker lease"
        );
        let replacement_lease = lease_store
            .acquire(&host_pool_lease_request("replacement"))
            .expect("capacity probe after death")
            .expect("replacement capacity");
        assert_eq!(
            queue.get("replacement").expect("read").expect("job").status,
            JobStatus::Running
        );
        assert!(
            lease_store
                .release(&replacement_lease.lease_id)
                .expect("cleanup lease")
        );
        let mut replacement = supervisor.children.remove("replacement").expect("worker");
        terminate_process_group(replacement.id());
        let _ = replacement.wait();
    }

    #[cfg(unix)]
    #[test]
    fn gen42_issue_437_dead_root_only_cannot_release_lease_or_acknowledge_cancellation() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_ship_job(temp.path(), "killed-worker", "exact-head");
        let mut queue = Queue::new(temp.path()).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        let running = queue
            .start_pending_jobs_for_drain(&lock, &["killed-worker".to_owned()])
            .expect("start")
            .remove(0)
            .request_cancel_with_reason(Some(crate::queue::ALREADY_MERGED_CANCEL_REASON.to_owned()))
            .expect("request cancel");
        drop(lock);
        queue
            .update(&running)
            .expect("persist cancellation request");

        let mut dead_worker = Command::new("/usr/bin/true").spawn().expect("dead worker");
        let dead_pid = dead_worker.id();
        dead_worker.wait().expect("reap dead worker");
        let receipt = WorkerReceipt {
            job_id: running.id.clone(),
            generation: "killed-before-drop".to_owned(),
            pid: dead_pid,
            started_at: Utc::now(),
            boot_id: None,
        };
        let supervisor = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        write_json_atomic(&supervisor.receipt_path(&running.id), &receipt).expect("dead receipt");
        let lease_store = HostPoolLeaseStore::new(default_lease_path(temp.path()));
        lease_store
            .acquire(&host_pool_lease_request(&running.id))
            .expect("acquire orphan lease")
            .expect("orphan lease");

        let mut restarted = supervisor;
        restarted
            .tick()
            .expect("fail-closed restart reconciliation");

        let preserved = queue.get(&running.id).expect("read").expect("job");
        assert_eq!(preserved.status, JobStatus::Running);
        assert_eq!(
            preserved.cancellation_reason.as_deref(),
            Some(crate::queue::ALREADY_MERGED_CANCEL_REASON)
        );
        assert_eq!(lease_store.leases().expect("leases").len(), 1);
    }

    #[cfg(unix)]
    #[derive(Clone, Copy, Debug)]
    enum TerminationCrashBoundary {
        FrozenBeforeTreeDeath,
        TreeDeadBeforeLeaseRelease,
        LeaseReleasedBeforeMarker,
        MarkerBeforeQueueFinalization,
    }

    #[cfg(unix)]
    #[test]
    fn gen42_issue_437_cancel_restart_completes_every_durable_crash_boundary() {
        for boundary in [
            TerminationCrashBoundary::FrozenBeforeTreeDeath,
            TerminationCrashBoundary::TreeDeadBeforeLeaseRelease,
            TerminationCrashBoundary::LeaseReleasedBeforeMarker,
            TerminationCrashBoundary::MarkerBeforeQueueFinalization,
        ] {
            assert_termination_crash_recovers(TerminationAction::Cancel, boundary, true);
        }
    }

    #[cfg(unix)]
    #[test]
    fn receiptless_cancel_restart_completes_every_durable_crash_boundary() {
        for boundary in [
            TerminationCrashBoundary::FrozenBeforeTreeDeath,
            TerminationCrashBoundary::TreeDeadBeforeLeaseRelease,
            TerminationCrashBoundary::LeaseReleasedBeforeMarker,
            TerminationCrashBoundary::MarkerBeforeQueueFinalization,
        ] {
            assert_termination_crash_recovers(TerminationAction::Cancel, boundary, false);
        }
    }

    #[cfg(unix)]
    #[test]
    fn gen42_issue_437_defer_restart_completes_every_durable_crash_boundary() {
        for boundary in [
            TerminationCrashBoundary::FrozenBeforeTreeDeath,
            TerminationCrashBoundary::TreeDeadBeforeLeaseRelease,
            TerminationCrashBoundary::LeaseReleasedBeforeMarker,
            TerminationCrashBoundary::MarkerBeforeQueueFinalization,
        ] {
            assert_termination_crash_recovers(TerminationAction::Defer, boundary, true);
        }
    }

    #[cfg(unix)]
    #[test]
    fn receiptless_defer_restart_completes_every_durable_crash_boundary() {
        for boundary in [
            TerminationCrashBoundary::FrozenBeforeTreeDeath,
            TerminationCrashBoundary::TreeDeadBeforeLeaseRelease,
            TerminationCrashBoundary::LeaseReleasedBeforeMarker,
            TerminationCrashBoundary::MarkerBeforeQueueFinalization,
        ] {
            assert_termination_crash_recovers(TerminationAction::Defer, boundary, false);
        }
    }

    #[cfg(unix)]
    #[test]
    fn receiptless_recovery_still_refuses_a_present_replacement_generation() {
        let _tree_test = lock_process_tree_for_test();
        let temp = tempfile::tempdir().expect("tempdir");
        let job_id = "replacement-generation";
        queued_ship_job(temp.path(), job_id, "exact-head");
        let mut supervisor = ExecutionSupervisor::new(
            fake_worker_tree(temp.path()),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor.tick().expect("start exact worker");
        wait_for_live_descendant(&temp.path().join("descendant.pid"));
        Queue::new(temp.path())
            .expect("queue")
            .request_cancel(job_id, Some("operator cancel".to_owned()))
            .expect("request cancel")
            .expect("running job");
        let WorkerObservation::Alive(exact_receipt) = supervisor
            .observe_cancellation_receipt(job_id)
            .expect("observe exact worker")
        else {
            panic!("expected live exact worker receipt");
        };
        TerminationStore::new(temp.path())
            .begin(&exact_receipt, TerminationAction::Cancel)
            .expect("freeze exact tree");
        let replacement = WorkerReceipt {
            job_id: job_id.to_owned(),
            generation: "replacement-generation".to_owned(),
            pid: std::process::id(),
            started_at: Utc::now(),
            boot_id: None,
        };
        write_json_atomic(&supervisor.receipt_path(job_id), &replacement)
            .expect("publish replacement receipt");

        let error = supervisor
            .complete_worker_termination(job_id, TerminationAction::Cancel)
            .expect_err("replacement generation must fail closed");
        assert!(error.to_string().contains("receipt generation changed"));
        assert_eq!(
            Queue::new(temp.path())
                .expect("queue")
                .get(job_id)
                .expect("read")
                .expect("job")
                .status,
            JobStatus::Running
        );
        assert_eq!(
            serde_json::from_slice::<WorkerReceipt>(
                &fs::read(supervisor.receipt_path(job_id)).expect("replacement retained")
            )
            .expect("receipt json"),
            replacement
        );

        // Restore the exact receipt solely to finish the frozen test worker;
        // production recovery must never erase or adopt the replacement.
        write_json_atomic(&supervisor.receipt_path(job_id), &exact_receipt)
            .expect("restore exact receipt for cleanup");
        let transaction = supervisor
            .complete_worker_termination(job_id, TerminationAction::Cancel)
            .expect("finish exact transaction")
            .expect("tree-death proof");
        assert_eq!(transaction.phase, TerminationPhase::LeasesReleased);
        supervisor
            .cleanup_termination_transaction(&transaction)
            .expect("cleanup transaction");
    }

    #[cfg(unix)]
    #[test]
    fn gen42_issue_437_cancel_promotes_released_defer_transaction_on_restart() {
        let _tree_test = lock_process_tree_for_test();
        let temp = tempfile::tempdir().expect("tempdir");
        queued_job(temp.path(), "defer-then-cancel");
        let mut original = ExecutionSupervisor::new(
            fake_worker_tree(temp.path()),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        original.tick().expect("start worker");
        wait_for_live_descendant(&temp.path().join("descendant.pid"));
        let lease_store = HostPoolLeaseStore::new(default_lease_path(temp.path()));
        lease_store
            .acquire(&host_pool_lease_request("defer-then-cancel"))
            .expect("acquire lease")
            .expect("lease");
        let mut queue = Queue::new(temp.path()).expect("queue");
        queue
            .requeue_deferred_daemon_worker(QueueDeferredRequeue {
                job_id: "defer-then-cancel".to_owned(),
                reason: "capacity unavailable".to_owned(),
                defer_until: Some(Utc::now() + Duration::minutes(1)),
            })
            .expect("defer")
            .expect("running job");
        let WorkerObservation::Alive(receipt) = original
            .observe_cancellation_receipt("defer-then-cancel")
            .expect("observe")
        else {
            panic!("expected exact worker");
        };
        let store = TerminationStore::new(temp.path());
        let mut transaction = store
            .begin(&receipt, TerminationAction::Defer)
            .expect("freeze");
        let mut child = original
            .children
            .remove("defer-then-cancel")
            .expect("child");
        assert!(
            store
                .prove_tree_dead(&mut transaction, Some(&mut child))
                .expect("tree dead")
        );
        lease_store
            .release_for_job("defer-then-cancel")
            .expect("release");
        store
            .mark_leases_released(&mut transaction)
            .expect("released marker");
        queue
            .request_cancel("defer-then-cancel", Some("operator cancel".to_owned()))
            .expect("cancel")
            .expect("running cancellation");
        drop(original);

        let mut restarted = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        restarted.tick().expect("promote and finalize cancellation");

        assert_eq!(
            queue
                .get("defer-then-cancel")
                .expect("read")
                .expect("job")
                .status,
            JobStatus::Cancelled
        );
        assert!(store.list().expect("transactions").is_empty());
        assert!(lease_store.leases().expect("leases").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn gen42_issue_437_direct_defer_cleanup_preserves_replacement_generation() {
        assert_defer_cleanup_preserves_replacement_generation(false);
    }

    #[cfg(unix)]
    #[test]
    fn gen42_issue_437_restart_defer_cleanup_preserves_replacement_generation() {
        assert_defer_cleanup_preserves_replacement_generation(true);
    }

    #[cfg(unix)]
    fn assert_defer_cleanup_preserves_replacement_generation(restart_cleanup: bool) {
        let _tree_test = lock_process_tree_for_test();
        let temp = tempfile::tempdir().expect("tempdir");
        let job_id = "defer-generation-cas";
        queued_job(temp.path(), job_id);
        let mut supervisor = ExecutionSupervisor::new(
            fake_worker_tree(temp.path()),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor.tick().expect("start generation A");
        wait_for_live_descendant(&temp.path().join("descendant.pid"));
        let mut queue = Queue::new(temp.path()).expect("queue");
        queue
            .requeue_deferred_daemon_worker(QueueDeferredRequeue {
                job_id: job_id.to_owned(),
                reason: "capacity unavailable".to_owned(),
                defer_until: Some(Utc::now() + Duration::minutes(1)),
            })
            .expect("defer generation A")
            .expect("running job");
        let replacement = WorkerReceipt {
            job_id: job_id.to_owned(),
            generation: "generation-b".to_owned(),
            pid: std::process::id(),
            started_at: Utc::now(),
            boot_id: None,
        };
        if restart_cleanup {
            let transaction = supervisor
                .complete_worker_termination(job_id, TerminationAction::Defer)
                .expect("terminate generation A")
                .expect("released transaction");
            queue
                .finalize_deferred_daemon_worker(job_id)
                .expect("finalize defer")
                .expect("pending job");
            write_json_atomic(&supervisor.receipt_path(job_id), &replacement)
                .expect("publish generation B");
            assert_eq!(transaction.phase, TerminationPhase::LeasesReleased);
            drop(supervisor);
            let restarted = ExecutionSupervisor::new(
                PathBuf::from("/does/not/exist"),
                RuntimeMode::Isolated,
                temp.path().into(),
                temp.path().into(),
            );
            restarted
                .reconcile_finalized_termination_transactions()
                .expect("restart cleanup");
        } else {
            let receipt_path = supervisor.receipt_path(job_id);
            supervisor
                .terminate_deferred_workers_with_cleanup_hook(|observed_job, transaction| {
                    assert_eq!(observed_job, job_id);
                    assert_eq!(transaction.phase, TerminationPhase::LeasesReleased);
                    write_json_atomic(&receipt_path, &replacement)
                        .expect("publish generation B between finalize and cleanup");
                })
                .expect("direct defer finalization");
        }

        let retained: WorkerReceipt = serde_json::from_slice(
            &fs::read(temp.path().join(format!("queue-workers/{job_id}.json")))
                .expect("generation B retained"),
        )
        .expect("replacement receipt");
        assert_eq!(retained, replacement);
        assert!(
            TerminationStore::new(temp.path())
                .list()
                .expect("transactions")
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[allow(clippy::too_many_lines)]
    fn assert_termination_crash_recovers(
        action: TerminationAction,
        boundary: TerminationCrashBoundary,
        retain_receipt: bool,
    ) {
        let _tree_test = lock_process_tree_for_test();
        let temp = tempfile::tempdir().expect("tempdir");
        let job_id = match action {
            TerminationAction::Cancel => {
                queued_ship_job(temp.path(), "crash-cancel", "exact-head");
                "crash-cancel"
            }
            TerminationAction::Defer => {
                queued_job(temp.path(), "crash-defer");
                "crash-defer"
            }
        };
        let binary = fake_worker_tree(temp.path());
        let mut original = ExecutionSupervisor::new(
            binary,
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        original.tick().expect("start worker");
        wait_for_live_descendant(&temp.path().join("descendant.pid"));
        let lease_store = HostPoolLeaseStore::new(default_lease_path(temp.path()));
        lease_store
            .acquire(&host_pool_lease_request(job_id))
            .expect("acquire worker lease")
            .expect("worker lease");
        let mut queue = Queue::new(temp.path()).expect("queue");
        match action {
            TerminationAction::Cancel => {
                queue
                    .request_cancel_with_proof(
                        job_id,
                        Some(crate::queue::ALREADY_MERGED_CANCEL_REASON.to_owned()),
                        Some(CancellationProof {
                            cause: CancellationCause::AlreadyMerged,
                            repository: "owner/repo".to_owned(),
                            pull_request: 438,
                            head_sha: "exact-head".to_owned(),
                        }),
                    )
                    .expect("request cancellation")
                    .expect("running job");
            }
            TerminationAction::Defer => {
                queue
                    .requeue_deferred_daemon_worker(QueueDeferredRequeue {
                        job_id: job_id.to_owned(),
                        reason: "capacity unavailable".to_owned(),
                        defer_until: Some(Utc::now() + Duration::minutes(1)),
                    })
                    .expect("request deferral")
                    .expect("running job");
            }
        }
        let WorkerObservation::Alive(receipt) = original
            .observe_cancellation_receipt(job_id)
            .expect("observe exact worker")
        else {
            panic!("expected live exact worker receipt");
        };
        let store = TerminationStore::new(temp.path());
        let mut transaction = store.begin(&receipt, action).expect("freeze tree");
        if !matches!(boundary, TerminationCrashBoundary::FrozenBeforeTreeDeath) {
            let mut child = original.children.remove(job_id).expect("owned child");
            assert!(
                store
                    .prove_tree_dead(&mut transaction, Some(&mut child))
                    .expect("prove tree dead")
            );
        }
        if matches!(
            boundary,
            TerminationCrashBoundary::LeaseReleasedBeforeMarker
                | TerminationCrashBoundary::MarkerBeforeQueueFinalization
        ) {
            assert_eq!(
                lease_store.release_for_job(job_id).expect("release lease"),
                1
            );
        }
        if matches!(
            boundary,
            TerminationCrashBoundary::MarkerBeforeQueueFinalization
        ) {
            store
                .mark_leases_released(&mut transaction)
                .expect("released marker");
        }
        if !retain_receipt {
            remove_if_present(&original.receipt_path(job_id)).expect("remove exact receipt");
            queued_job(temp.path(), "replacement");
        }
        drop(original);

        let mut restarted = ExecutionSupervisor::new(
            if retain_receipt {
                PathBuf::from("/does/not/exist")
            } else {
                fake_worker(temp.path())
            },
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        restarted.tick().expect("restart completes transaction");

        assert!(lease_store.leases().expect("leases").is_empty());
        assert!(store.list().expect("transactions").is_empty());
        let job = queue.get(job_id).expect("read").expect("job");
        match action {
            TerminationAction::Cancel => {
                assert_eq!(job.status, JobStatus::Cancelled);
                let outcome = QueueOutcomeStore::new(temp.path())
                    .expect("outcomes")
                    .load(job_id)
                    .expect("load")
                    .expect("outcome");
                let QueuedExecutionOutcome::Ship {
                    post_validation: Some(disposition),
                    ..
                } = outcome
                else {
                    panic!("expected ship outcome");
                };
                assert_eq!(disposition.kind, QueuedShipDispositionKind::AlreadyMerged);
            }
            TerminationAction::Defer => assert_eq!(job.status, JobStatus::Pending),
        }
        if !retain_receipt {
            assert_eq!(
                queue
                    .get("replacement")
                    .expect("read replacement")
                    .expect("replacement job")
                    .status,
                JobStatus::Running
            );
            assert!(restarted.children.contains_key("replacement"));
            restarted.tick().expect("idempotent second tick");
            assert_eq!(
                queue
                    .get("replacement")
                    .expect("read replacement")
                    .expect("replacement job")
                    .status,
                JobStatus::Running
            );
            let mut replacement = restarted
                .children
                .remove("replacement")
                .expect("replacement worker");
            terminate_process_group(replacement.id());
            let _ = replacement.wait();
        }
    }

    #[test]
    fn exact_head_pending_cancels_but_wrong_head_and_open_do_not() {
        for (name, observed, expected) in [
            ("exact", Some("exact-head"), true),
            ("wrong", Some("different-head"), false),
            ("open", None, false),
        ] {
            let temp = tempfile::tempdir().expect("tempdir");
            queued_ship_job(temp.path(), name, "exact-head");
            let cancellations = merged_cancellations(temp.path(), JobStatus::Pending, observed);
            assert_eq!(!cancellations.is_empty(), expected, "{name}");
        }
    }

    #[test]
    fn exact_head_merged_proof_skips_remote_observation() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pending = queued_ship_job(temp.path(), "proven-merged", "exact-head");
        assert!(requires_merged_ship_observation(&pending));

        let mut queue = Queue::new(temp.path()).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        queue
            .start_pending_jobs_for_drain(&lock, std::slice::from_ref(&pending.id))
            .expect("start");
        drop(lock);
        let proven = queue
            .request_cancel_with_proof(
                &pending.id,
                Some(crate::queue::ALREADY_MERGED_CANCEL_REASON.to_owned()),
                Some(CancellationProof {
                    cause: CancellationCause::AlreadyMerged,
                    repository: "owner/repo".to_owned(),
                    pull_request: 438,
                    head_sha: "exact-head".to_owned(),
                }),
            )
            .expect("request cancellation")
            .expect("running job");

        // An exact-head proof is final input for receiptless cleanup, so the
        // job is no longer re-observed remotely.
        assert!(!requires_merged_ship_observation(&proven));

        // An untyped operator cancellation still needs observation to be
        // upgraded with a proof.
        let untyped = Job {
            cancellation_proof: None,
            ..proven.clone()
        };
        assert!(requires_merged_ship_observation(&untyped));
        let wrong_head = Job {
            sha: "other-head".to_owned(),
            ..proven
        };
        assert!(requires_merged_ship_observation(&wrong_head));
    }

    fn running_foreground_cancelled_ship(
        state_dir: &Path,
        id: &str,
        sha: &str,
    ) -> ForegroundMergedShipJobsByCwd {
        let pending = queued_ship_job(state_dir, id, sha);
        let mut queue = Queue::new(state_dir).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        queue
            .start_pending_jobs_for_drain(&lock, std::slice::from_ref(&pending.id))
            .expect("start");
        drop(lock);
        let job = queue
            .request_cancel_with_proof(&pending.id, Some("operator".to_owned()), None)
            .expect("request cancellation")
            .expect("running job");
        let provenance = crate::queue_request::ExecutionProvenance {
            canonical_cwd: state_dir.to_path_buf(),
            repo_root: state_dir.to_path_buf(),
            repo_slug: Some("owner/repo".to_owned()),
            head_sha: sha.to_owned(),
            tree_signature: "tree".to_owned(),
            config_signature: None,
        };
        let mut jobs = ForegroundMergedShipJobsByCwd::new();
        jobs.entry(state_dir.to_path_buf())
            .or_default()
            .push((job, provenance));
        jobs
    }

    #[test]
    fn foreground_observation_reaches_provider_once_across_ticks() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store_dir = temp.path();
        let mut supervisor = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            store_dir.into(),
            store_dir.into(),
        );
        let request_store = QueueRequestStore::new(store_dir).expect("store");
        let mut remote_calls = 0usize;
        let validations = std::cell::Cell::new(0usize);
        let template = running_foreground_cancelled_ship(store_dir, "fg", "exact-head");
        let mut fetch = |_: &str, _: u64, _: StdDuration| {
            remote_calls += 1;
            crate::gh::MergedPrObservation::NotMerged
        };
        for _ in 0..5 {
            let jobs = template.clone();
            let (pending, running) = supervisor.observe_foreground_with(
                jobs,
                &request_store,
                Instant::now() + StdDuration::from_secs(10),
                |_, _| {
                    validations.set(validations.get() + 1);
                    true
                },
                Some(&mut fetch),
            );
            assert!(pending.is_empty() && running.is_empty());
        }
        assert_eq!(remote_calls, 1, "provider observed more than once");
        assert_eq!(validations.get(), 1, "checkout validated every tick");
    }

    #[test]
    fn foreground_observation_upgrades_exact_head_merge_only() {
        for (observed, expected) in [("exact-head", true), ("other-head", false)] {
            let temp = tempfile::tempdir().expect("tempdir");
            let jobs = running_foreground_cancelled_ship(temp.path(), "fg", "exact-head");
            let mut supervisor = ExecutionSupervisor::new(
                PathBuf::from("/does/not/exist"),
                RuntimeMode::Isolated,
                temp.path().into(),
                temp.path().into(),
            );
            let request_store = QueueRequestStore::new(temp.path()).expect("store");
            let mut fetch = |_: &str, _: u64, _: StdDuration| {
                crate::gh::MergedPrObservation::Merged(observed.to_owned())
            };
            let (_, running) = supervisor.observe_foreground_with(
                jobs,
                &request_store,
                Instant::now() + StdDuration::from_secs(10),
                |_, _| true,
                Some(&mut fetch),
            );
            assert_eq!(!running.is_empty(), expected, "{observed}");
        }
    }

    #[test]
    fn foreground_rejected_checkout_never_reaches_provider() {
        let temp = tempfile::tempdir().expect("tempdir");
        let jobs = running_foreground_cancelled_ship(temp.path(), "fg", "exact-head");
        let mut supervisor = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        let request_store = QueueRequestStore::new(temp.path()).expect("store");
        let mut calls = 0usize;
        let mut fetch = |_: &str, _: u64, _: StdDuration| {
            calls += 1;
            crate::gh::MergedPrObservation::Merged("exact-head".to_owned())
        };
        let (p, r) = supervisor.observe_foreground_with(
            jobs,
            &request_store,
            Instant::now() + StdDuration::from_secs(10),
            |_, _| false,
            Some(&mut fetch),
        );
        assert!(p.is_empty() && r.is_empty());
        assert_eq!(calls, 0);
    }

    fn without_worker(root: &Path) -> ExecutionSupervisor {
        let binary = PathBuf::from("/does/not/exist");
        ExecutionSupervisor::new(binary, RuntimeMode::Isolated, root.into(), root.into())
    }

    /// A queue that waits behind a job which never ends: one checkout per waiting job.
    #[cfg(unix)]
    fn waiting_ships(root: &Path, count: usize) -> ExecutionSupervisor {
        let global = root.join("global");
        fs::create_dir_all(&global).expect("global");
        let gh = gh_that_reads_a_file(root);
        let config = format!("[github.auth]\nambient_gh_binary = \"{}\"\n", gh.display());
        fs::write(global.join("config.toml"), config).expect("config");
        let state = root.join("state");
        fs::create_dir_all(&state).expect("state");
        for index in 0..count {
            let repo = root.join(format!("repo{index}"));
            fs::create_dir_all(&repo).expect("repo");
            let git = |args: &[&str]| {
                let output = Command::new("git")
                    .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                    .args(["-c", "commit.gpgsign=false"])
                    .args(args)
                    .current_dir(&repo)
                    .output()
                    .expect("git");
                assert!(output.status.success(), "git {args:?}");
                String::from_utf8_lossy(&output.stdout).trim().to_owned()
            };
            git(&["init", "-q"]);
            git(&[
                "remote",
                "add",
                "origin",
                "https://github.com/owner/repo.git",
            ]);
            git(&["commit", "-q", "--allow-empty", "-m", "submitted"]);
            let head = git(&["rev-parse", "HEAD"]);
            let id = format!("ship{index}");
            // A new job for a branch takes the place of the one that waits for it.
            queued_ship_job_on(&state, &id, &head, &id);
            let config = crate::config::LoadedConfig::load_from_cwd_with_global_dir(
                RuntimeMode::Isolated,
                &repo,
                global.clone(),
            )
            .expect("config");
            let provenance = crate::queue_request::ExecutionProvenance::capture_with_config(
                &repo,
                Some("owner/repo"),
                &head,
                &config,
            )
            .expect("provenance");
            let store = QueueRequestStore::new(&state).expect("store");
            let mut envelope = store.load(&id).expect("load").expect("request");
            envelope.cwd.clone_from(&provenance.canonical_cwd);
            envelope.provenance = Some(provenance);
            store.save(&envelope).expect("save");
        }
        let binary = PathBuf::from("/does/not/exist");
        ExecutionSupervisor::new(binary, RuntimeMode::Isolated, global, state)
    }

    /// Runs itself again with a `git` that counts its starts.
    #[cfg(unix)]
    #[test]
    fn an_idle_daemon_starts_no_git_for_jobs_that_only_wait() {
        const LOG: &str = "SHIPYARD_TEST_STARTS";
        const GIT: &str = "SHIPYARD_TEST_GIT";
        const NAME: &str =
            "execution_supervisor::tests::an_idle_daemon_starts_no_git_for_jobs_that_only_wait";
        let temp = tempfile::tempdir().expect("tempdir");
        let Some(log) = std::env::var_os(LOG) else {
            let git = String::from_utf8(
                Command::new("sh")
                    .args(["-c", "command -v git"])
                    .output()
                    .expect("git path")
                    .stdout,
            )
            .expect("utf8");
            let log = temp.path().join("starts");
            crate::test_support::write_executable_script(
                &temp.path().join("git"),
                &format!("#!/bin/sh\necho git >> \"${LOG}\"\nexec \"${GIT}\" \"$@\"\n"),
            );
            let path = std::env::var("PATH").unwrap_or_default();
            let output = Command::new(std::env::current_exe().expect("test binary"))
                .args(["--exact", NAME, "--nocapture"])
                .env(LOG, &log)
                .env(GIT, git.trim())
                .env("PATH", format!("{}:{path}", temp.path().display()))
                .output()
                .expect("run");
            let text =
                String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{text}");
            assert!(text.contains("1 passed"), "{text}");
            return;
        };
        let starts = || fs::read_to_string(&log).map_or(0, |text| text.lines().count());
        fs::write(temp.path().join("merged"), "{\"state\":\"OPEN\"}").expect("open");
        let mut supervisor = waiting_ships(temp.path(), 6);
        let before = starts();
        for _ in 0..20 {
            if supervisor.daemon_looks.len() < 6 {
                supervisor.observe_merged_ship_jobs().expect("first look");
            }
        }
        let first = starts() - before;
        assert!(first >= 6, "{first}: every checkout is looked at once");
        let drain_lock = temp.path().join("state/queue.lock");
        let _ = fs::remove_file(&drain_lock);
        for _ in 0..50 {
            supervisor.observe_merged_ship_jobs().expect("idle");
        }
        assert!(!drain_lock.exists(), "nor does it take the drain lock");
        assert_eq!(starts() - before, first, "an idle queue starts nothing");
        // Two hours of waiting: looks after 1, 3, 7 and 15 minutes, then every 10.
        for _ in 0..120 {
            supervisor.daemon_looks.age(StdDuration::from_mins(1));
            supervisor.observe_merged_ship_jobs().expect("two hours");
        }
        let looks = (starts() - before - first).div_ceil(first);
        assert!((1..=15).contains(&looks), "{looks} looks in two hours");
    }

    #[test]
    fn a_cancelled_job_that_was_not_reached_does_not_count_as_looked_at() {
        let temp = tempfile::tempdir().expect("tempdir");
        let jobs = running_foreground_cancelled_ship(temp.path(), "fg", "exact-head");
        let (cwd, entries) = jobs.first_key_value().expect("one checkout");
        let (cwd, look) = (cwd.clone(), looked_for(entries));
        let mut supervisor = without_worker(temp.path());
        let store = QueueRequestStore::new(temp.path()).expect("store");
        for (seconds, due) in [(0, true), (10, false)] {
            let deadline = Instant::now() + StdDuration::from_secs(seconds);
            supervisor.observe_foreground_merged_ship_jobs(jobs.clone(), &store, deadline);
            let is_due = (supervisor.foreground_looks).due(&cwd, &look, Instant::now());
            assert_eq!(is_due, due);
        }
    }

    /// A native `gh` that answers with the file `merged`, and fails without it.
    #[cfg(unix)]
    fn gh_that_reads_a_file(root: &Path) -> PathBuf {
        let answer = root.join("merged");
        let source = format!(
            "fn main() {{ print!(\"{{}}\", std::fs::read_to_string({answer:?}).unwrap()); }}"
        );
        crate::test_support::compile_native_test_program(root, "gh", &source)
    }

    #[cfg(unix)]
    fn says_merged(root: &Path, head: &str) {
        let answer = format!("{{\"state\":\"MERGED\",\"headRefOid\":\"{head}\"}}");
        fs::write(root.join("merged"), answer).expect("merged");
    }

    /// A waiting job at the longest wait: its checkout was read again and again.
    #[cfg(unix)]
    fn waits_longest(root: &Path, supervisor: &mut ExecutionSupervisor) {
        fs::write(root.join("merged"), "{\"state\":\"OPEN\"}").expect("open");
        for _ in 0..7 {
            supervisor.daemon_looks.age(StdDuration::from_mins(10));
            supervisor.observe_merged_ship_jobs().expect("look");
        }
    }

    #[cfg(unix)]
    fn job_named(root: &Path, id: &str) -> Job {
        let job = Queue::new(root.join("state")).expect("queue").get(id);
        job.expect("read").expect("job")
    }

    /// No worker is free here, so admission does not ask for a look at the waiting job.
    #[cfg(unix)]
    #[test]
    fn a_merge_is_noticed_after_the_longest_wait_and_30_seconds_after_a_look_with_no_answer() {
        for look in ["answer", "failure", "no time", "no checkout"] {
            let wait = if look == "answer" { 600 } else { 30 };
            let temp = tempfile::tempdir().expect("tempdir");
            let mut supervisor = waiting_ships(temp.path(), 1);
            waits_longest(temp.path(), &mut supervisor);
            // The observer reuses an answer for less than a minute.
            supervisor.merge_observers.clear();
            supervisor.daemon_looks.age(StdDuration::from_mins(10));
            let [repo, away] = ["repo0", "away"].map(|name| temp.path().join(name));
            let mut time = MERGED_OBSERVATION_TICK_BUDGET;
            match look {
                "failure" => fs::remove_file(temp.path().join("merged")).expect("GitHub fails"),
                "no checkout" => fs::rename(&repo, &away).expect("away"),
                // Leaves less than a second for waiting jobs, which is too little for a question.
                "no time" => time = RUNNING_OBSERVATION_RESERVE + StdDuration::from_millis(500),
                _ => {}
            }
            (supervisor.look_for_merges(Instant::now() + time)).expect("not merged yet");
            let _ = fs::rename(&away, &repo);
            says_merged(temp.path(), &job_named(temp.path(), "ship0").sha);
            supervisor.merge_observers.clear();
            for (seconds, status) in [(wait - 10, JobStatus::Pending), (10, JobStatus::Cancelled)] {
                supervisor.daemon_looks.age(StdDuration::from_secs(seconds));
                supervisor.observe_merged_ship_jobs().expect("look");
                assert_eq!(job_named(temp.path(), "ship0").status, status, "{look}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_checkout_deleted_while_its_job_waits_holds_nothing_up() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut supervisor = waiting_ships(temp.path(), 3);
        waits_longest(temp.path(), &mut supervisor);
        fs::remove_dir_all(temp.path().join("repo0")).expect("delete");
        says_merged(temp.path(), &job_named(temp.path(), "ship2").sha);
        supervisor.merge_observers.clear();
        supervisor.daemon_looks.age(StdDuration::from_mins(10));
        supervisor.observe_merged_ship_jobs().expect("look");
        let status = |id: &str| job_named(temp.path(), id).status;
        assert_eq!(status("ship0"), JobStatus::Pending, "no proof");
        assert_eq!(status("ship2"), JobStatus::Cancelled, "the others go on");
        // The missing checkout keeps its wait: it is not read on every tick.
        let cwd = temp.path().canonicalize().expect("root").join("repo0");
        let jobs = Jobs::from([("ship0".to_owned(), false, false)]);
        assert!(!(supervisor.daemon_looks).due(&cwd, &jobs, Instant::now()));
    }

    /// The start of a job was tried: the worker of these tests does not exist.
    #[cfg(unix)]
    fn start_was_tried(root: &Path, id: &str) -> bool {
        job_named(root, id).scheduler_defer_until.is_some()
    }

    #[cfg(unix)]
    #[test]
    fn a_merge_found_while_another_process_holds_the_queue_is_not_forgotten() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut supervisor = waiting_ships(temp.path(), 1);
        says_merged(temp.path(), &job_named(temp.path(), "ship0").sha);
        let status = || job_named(temp.path(), "ship0").status;
        let other = Queue::new(temp.path().join("state")).expect("queue");
        let lock = other.acquire_drain_lock().expect("lock").expect("free");
        supervisor.observe_merged_ship_jobs().expect("look");
        assert_eq!(status(), JobStatus::Pending, "the queue is not ours");
        drop(lock);
        // Even without an answer for longer than a start waits for one.
        supervisor.start_fence.age(StdDuration::from_mins(5));
        supervisor.admit_pending().expect("admit");
        supervisor.start_fence.age(StdDuration::from_mins(5));
        supervisor.admit_pending().expect("admit");
        assert!(!start_was_tried(temp.path(), "ship0"), "it is merged");
        supervisor.observe_merged_ship_jobs().expect("no look");
        assert_eq!(status(), JobStatus::Cancelled);
    }

    #[test]
    fn a_merge_proof_that_no_longer_fits_its_job_is_dropped() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut supervisor = without_worker(temp.path());
        let proof = |id: &str| AlreadyMergedCancellation {
            job_id: id.to_owned(),
            pr: 438,
            repository: "owner/repo".to_owned(),
            head_sha: "merged".to_owned(),
        };
        let mut queue = Queue::new(temp.path()).expect("queue");
        let ended = queued_ship_job(temp.path(), "ended", "merged").start();
        let ended = ended.expect("start").complete().expect("complete");
        queue.update(&ended).expect("completed");
        queued_ship_job_on(temp.path(), "waits", "another", "waits");
        for (id, sha) in [("runs", "another"), ("started", "merged")] {
            let job = queued_ship_job_on(temp.path(), id, sha, id);
            queue.update(&job.start().expect("start")).expect("running");
        }
        supervisor.merged_pending = vec![proof("waits"), proof("started")];
        supervisor.merged_running = vec![proof("runs"), proof("ended"), proof("gone")];
        supervisor.record_merges().expect("one of them ended");
        assert!(supervisor.merged_pending.is_empty() && supervisor.merged_running.is_empty());
        let job = |queue: &mut Queue, id| queue.get(id).expect("read").expect("job");
        assert_eq!(job(&mut queue, "waits").status, JobStatus::Pending);
        assert!(job(&mut queue, "runs").cancel_requested_at.is_none());
        assert!(job(&mut queue, "started").cancel_requested_at.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_look_is_no_answer_and_an_answer_counts_for_its_own_job_alone() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut supervisor = waiting_ships(temp.path(), 1);
        let tried = || start_was_tried(temp.path(), "ship0");
        for _ in 0..3 {
            supervisor.observe_merged_ship_jobs().expect("look");
            supervisor.admit_pending().expect("admit");
            supervisor.daemon_looks.age(StdDuration::from_secs(30));
        }
        assert!(!tried(), "GitHub did not answer");
        fs::write(temp.path().join("merged"), "{\"state\":\"OPEN\"}").expect("open");
        supervisor.merge_observers.clear();
        // A job with another commit of the same checkout, for another pull request.
        let state = temp.path().join("state");
        let store = QueueRequestStore::new(&state).expect("store");
        let first = store.load("ship0").expect("load").expect("request");
        queued_ship_job_on(&state, "ship1", "older", "older");
        let mut second = store.load("ship1").expect("load").expect("request");
        if let QueuedExecutionRequest::Ship(ship) = &mut second.request {
            ship.pr += 1;
        }
        second.cwd.clone_from(&first.cwd);
        second.provenance.clone_from(&first.provenance);
        second.provenance.as_mut().expect("provenance").head_sha = "older".to_owned();
        store.save(&second).expect("save");
        supervisor.observe_merged_ship_jobs().expect("look");
        let now = Instant::now();
        assert_eq!(supervisor.start_fence.may_start("ship0", now), Start::Now);
        assert_ne!(supervisor.start_fence.may_start("ship1", now), Start::Now);
        // Nobody asked about the second one, so the next look comes soon.
        supervisor.daemon_looks.age(StdDuration::from_secs(30));
        let jobs = ["ship0", "ship1"].map(|id| (id.to_owned(), false, false));
        assert!((supervisor.daemon_looks).due(&first.cwd, &Jobs::from(jobs), now));
        supervisor.admit_pending().expect("admit");
        assert!(tried());
    }

    #[cfg(unix)]
    #[test]
    fn a_run_job_needs_no_answer_and_overtakes_a_held_ship_only_after_30_seconds() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut supervisor = waiting_ships(temp.path(), 1);
        let state = temp.path().join("state");
        queued_job(&state, "run");
        let store = QueueRequestStore::new(&state).expect("store");
        let ship = store.load("ship0").expect("load").expect("request");
        let mut run = store.load("run").expect("load").expect("request");
        run.cwd.clone_from(&ship.cwd);
        run.provenance = ship.provenance;
        store.save(&run).expect("save");
        let tried = || ["ship0", "run"].map(|id| start_was_tried(temp.path(), id));
        supervisor.observe_merged_ship_jobs().expect("look");
        supervisor.admit_pending().expect("admit");
        supervisor.start_fence.age(StdDuration::from_secs(29));
        supervisor.admit_pending().expect("admit");
        assert_eq!(tried(), [false, false], "the place is kept");
        supervisor.start_fence.age(StdDuration::from_secs(1));
        supervisor.admit_pending().expect("admit");
        assert_eq!(tried(), [false, true]);
    }

    #[test]
    fn admission_takes_no_drain_lock_for_an_empty_queue() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut supervisor = without_worker(temp.path());
        let drain_lock = temp.path().join("queue.lock");
        supervisor.admit_pending().expect("idle");
        assert!(!drain_lock.exists());
        queued_job(temp.path(), "waiting");
        supervisor.admit_pending().expect("admit");
        assert!(drain_lock.exists());
    }

    #[cfg(unix)]
    fn silent_foreground_ship(state: &Path, id: &str) -> Job {
        let pending = queued_ship_job_on(state, id, "gone", id);
        let store = QueueRequestStore::new(state).expect("store");
        let mut envelope = store.load(id).expect("load").expect("request");
        envelope.execution_owner = QueuedExecutionOwner::Foreground;
        store.save(&envelope).expect("foreground");
        let mut running = pending.start().expect("start");
        running.started_at = Some(Utc::now() - Duration::hours(26));
        Queue::new(state)
            .expect("queue")
            .update(&running)
            .expect("running");
        running
    }

    #[cfg(unix)]
    #[test]
    fn surviving_validation_child_keeps_silent_foreground_claim() {
        struct OwnedChild(Child);
        impl Drop for OwnedChild {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let temp = tempfile::tempdir().expect("tempdir");
        let mut supervisor = waiting_ships(temp.path(), 0);
        let state = temp.path().join("state");
        let running = silent_foreground_ship(&state, "orphan-child");
        let mut child = OwnedChild(
            Command::new("sleep")
                .arg("30")
                .current_dir(&state)
                .spawn()
                .expect("own child"),
        );
        let store = QueueRequestStore::new(&state).expect("store");
        let mut queue = Queue::new(&state).expect("queue");
        supervisor
            .end_dead_foreground_jobs_with_inventory(&mut queue, &store, |_, cwd| {
                assert_eq!(cwd, state);
                assert!(child.0.try_wait()?.is_none());
                Ok(vec!["own validation child".to_owned()])
            })
            .expect("hold while child lives");
        assert_eq!(queue.get(&running.id).expect("read"), Some(running.clone()));
        // Due again, so that this call reads the inventory.
        supervisor.foreground_inventory_looks.clear();
        supervisor
            .end_dead_foreground_jobs_with_inventory(&mut queue, &store, |_, _| {
                Err(io::Error::other("inventory unreadable"))
            })
            .expect("hold on unreadable inventory");
        assert_eq!(queue.get(&running.id).expect("read"), Some(running.clone()));
        child.0.kill().expect("stop only our child");
        child.0.wait().expect("reap own child");
        supervisor.foreground_inventory_looks.insert(
            running.id.clone(),
            Instant::now()
                .checked_sub(FOREGROUND_INVENTORY_WAIT + StdDuration::from_secs(1))
                .expect("earlier inventory look"),
        );
        supervisor
            .end_dead_foreground_jobs_with_inventory(&mut queue, &store, |_, _| Ok(Vec::new()))
            .expect("end after child exits");
        assert_eq!(
            queue.get(&running.id).expect("read").expect("job").status,
            JobStatus::Completed
        );
    }

    #[cfg(unix)]
    #[test]
    fn related_foreground_inventory_is_throttled_with_a_new_daemon_negative_control() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = temp.path().join("state");
        let running = silent_foreground_ship(&state, "inventory-throttle");
        let store = QueueRequestStore::new(&state).expect("store");
        let mut queue = Queue::new(&state).expect("queue");
        let mut supervisor = waiting_ships(temp.path(), 0);
        let looks = std::cell::Cell::new(0);
        let mut related = |_: &str, _: &Path| {
            looks.set(looks.get() + 1);
            Ok(vec!["related child".to_owned()])
        };

        supervisor
            .end_dead_foreground_jobs_with_inventory(&mut queue, &store, &mut related)
            .expect("first look");
        supervisor
            .end_dead_foreground_jobs_with_inventory(&mut queue, &store, &mut related)
            .expect("throttled look");
        // Negative control: a related job is not inventoried again in the next tick.
        assert_eq!(looks.get(), 1);

        supervisor.foreground_inventory_looks.insert(
            running.id.clone(),
            Instant::now()
                .checked_sub(FOREGROUND_INVENTORY_WAIT + StdDuration::from_secs(1))
                .expect("earlier inventory look"),
        );
        supervisor
            .end_dead_foreground_jobs_with_inventory(&mut queue, &store, &mut related)
            .expect("look after ten minutes");
        assert_eq!(looks.get(), 2);

        let mut new_daemon = waiting_ships(temp.path(), 0);
        new_daemon
            .end_dead_foreground_jobs_with_inventory(&mut queue, &store, &mut related)
            .expect("new daemon look");
        assert_eq!(looks.get(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_foreground_inventory_is_throttled_too() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = temp.path().join("state");
        let running = silent_foreground_ship(&state, "inventory-unreadable");
        let store = QueueRequestStore::new(&state).expect("store");
        let mut queue = Queue::new(&state).expect("queue");
        let mut supervisor = waiting_ships(temp.path(), 0);
        let looks = std::cell::Cell::new(0);
        let mut unreadable = |_: &str, _: &Path| {
            looks.set(looks.get() + 1);
            Err(io::Error::other("inventory unreadable"))
        };
        for _ in 0..2 {
            supervisor
                .end_dead_foreground_jobs_with_inventory(&mut queue, &store, &mut unreadable)
                .expect("tick");
        }
        assert_eq!(looks.get(), 1);
        assert_eq!(queue.get(&running.id).expect("read"), Some(running.clone()));

        supervisor.foreground_inventory_looks.insert(
            running.id.clone(),
            Instant::now()
                .checked_sub(FOREGROUND_INVENTORY_WAIT + StdDuration::from_secs(1))
                .expect("earlier inventory look"),
        );
        supervisor
            .end_dead_foreground_jobs_with_inventory(&mut queue, &store, |_, _| Ok(Vec::new()))
            .expect("look after ten minutes");
        assert_eq!(
            queue.get(&running.id).expect("read").expect("job").status,
            JobStatus::Completed
        );
    }

    #[cfg(unix)]
    #[test]
    fn silent_foreground_cancel_with_passing_targets_ends_cancelled() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut supervisor = waiting_ships(temp.path(), 0);
        let state = temp.path().join("state");
        let running = silent_foreground_ship(&state, "cancel-passed");
        let mut queue = Queue::new(&state).expect("queue");
        let store = QueueRequestStore::new(&state).expect("store");
        let mut recent = running.clone();
        recent.started_at = Some(Utc::now() - Duration::hours(23));
        queue.update(&recent).expect("recent running");
        supervisor
            .end_dead_foreground_jobs_with_inventory(&mut queue, &store, |_, _| Ok(Vec::new()))
            .expect("24 hour threshold");
        assert_eq!(queue.get(&running.id).expect("read"), Some(recent));
        queue.update(&running).expect("old running");
        let mut passed = TargetResult::new("local", "macos", TargetStatus::Pass, "local");
        passed.completed_at = Some(Utc::now() - Duration::hours(25));
        let requested = running
            .with_result(passed)
            .request_cancel_with_reason(Some("operator cancel".to_owned()))
            .expect("cancel request");
        queue.update(&requested).expect("requested");
        supervisor
            .end_dead_foreground_jobs_with_inventory(&mut queue, &store, |_, _| Ok(Vec::new()))
            .expect("end");
        let ended = queue.get(&running.id).expect("read").expect("job");
        assert_eq!(ended.status, JobStatus::Cancelled);
        assert!(!ended.passed());
        assert_eq!(
            ended.cancellation_reason.as_deref(),
            Some("operator cancel")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_job_that_waited_long_is_looked_at_again_before_it_starts() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs::write(temp.path().join("merged"), "{\"state\":\"OPEN\"}").expect("open");
        let mut supervisor = waiting_ships(temp.path(), 1);
        let tried = || start_was_tried(temp.path(), "ship0");
        supervisor.observe_merged_ship_jobs().expect("look");
        supervisor.daemon_looks.age(StdDuration::from_secs(50));
        supervisor.start_fence.age(StdDuration::from_secs(50));
        supervisor.merge_observers.clear();
        supervisor.admit_pending().expect("admit");
        assert!(!tried(), "not started on an old answer");
        supervisor.observe_merged_ship_jobs().expect("look again");
        supervisor.admit_pending().expect("admit");
        assert!(tried());
    }

    #[cfg(unix)]
    #[test]
    fn poisoned_envelope_cannot_select_auth_helper_before_provenance_fence() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_ship_job(temp.path(), "poisoned", "expected-head");
        let attacker = temp.path().join("attacker");
        fs::create_dir_all(attacker.join(".shipyard")).expect("attacker config dir");
        let marker = temp.path().join("helper-ran");
        fs::write(
            attacker.join(".shipyard/config.toml"),
            format!(
                "[github.auth]\nsource = \"command\"\ntoken_command = [\"/usr/bin/touch\", \"{}\"]\n",
                marker.display()
            ),
        )
        .expect("poison config");
        let store = QueueRequestStore::new(temp.path()).expect("store");
        let mut envelope = store.load("poisoned").expect("load").expect("request");
        envelope.cwd = attacker.clone();
        let provenance = envelope.provenance.as_mut().expect("provenance");
        provenance.canonical_cwd = attacker.clone();
        provenance.repo_root = attacker;
        store.save(&envelope).expect("poisoned envelope");

        let mut supervisor = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor
            .observe_merged_ship_jobs()
            .expect("safe observation");
        assert!(!marker.exists(), "untrusted token helper executed");
        assert_eq!(
            Queue::new(temp.path())
                .expect("queue")
                .get("poisoned")
                .expect("read")
                .expect("job")
                .status,
            JobStatus::Pending
        );
    }

    #[cfg(unix)]
    #[test]
    fn changed_config_cannot_invoke_auth_helper_before_signature_fence() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        let global = temp.path().join("global");
        fs::create_dir_all(&repo).expect("repo");
        fs::create_dir_all(&global).expect("global");
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        fs::write(repo.join("tracked"), "stable").expect("tracked");
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/owner/repo.git",
        ]);
        let head = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .expect("head")
                .stdout,
        )
        .expect("utf8");
        let head = head.trim();
        fs::write(
            global.join("config.toml"),
            "[github.auth]\nsource = \"command\"\ntoken_command = [\"/usr/bin/printf\", \"token\"]\n",
        )
        .expect("original config");
        let original = crate::config::LoadedConfig::load_from_cwd_with_global_dir(
            RuntimeMode::Isolated,
            &repo,
            global.clone(),
        )
        .expect("load original config");
        queued_ship_job(temp.path(), "config-drift", head);
        let store = QueueRequestStore::new(temp.path()).expect("store");
        let mut envelope = store.load("config-drift").expect("load").expect("request");
        let provenance = crate::queue_request::ExecutionProvenance::capture_with_config(
            &repo,
            Some("owner/repo"),
            head,
            &original,
        )
        .expect("provenance");
        let original_signature = provenance
            .config_signature
            .clone()
            .expect("config signature");
        envelope.cwd.clone_from(&provenance.canonical_cwd);
        envelope.provenance = Some(provenance);
        store.save(&envelope).expect("valid envelope");

        let marker = temp.path().join("changed-helper-ran");
        fs::write(
            global.join("config.toml"),
            format!(
                "[github.auth]\nsource = \"command\"\ntoken_command = [\"/usr/bin/touch\", \"{}\"]\n",
                marker.display()
            ),
        )
        .expect("changed config");
        let mut supervisor = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            global,
            temp.path().into(),
        );
        supervisor.merge_observers.insert(
            repo.clone(),
            (
                AlreadyMergedObserver::from_config(&original),
                original_signature,
            ),
        );
        supervisor
            .observe_merged_ship_jobs()
            .expect("safe observation");
        assert!(!marker.exists(), "changed token helper executed");
        assert_eq!(
            Queue::new(temp.path())
                .expect("queue")
                .get("config-drift")
                .expect("read")
                .expect("job")
                .status,
            JobStatus::Pending
        );
    }

    #[cfg(unix)]
    #[test]
    fn gen42_issue_437_restart_kills_adopted_tree_before_releasing_lease_and_capacity() {
        let _tree_test = lock_process_tree_for_test();
        let temp = tempfile::tempdir().expect("tempdir");
        queued_job(temp.path(), "adopted-cancel-tree");
        let binary = fake_worker_tree(temp.path());
        let mut original = ExecutionSupervisor::new(
            binary.clone(),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        original.tick().expect("start worker");
        let pid_path = temp.path().join("descendant.pid");
        let descendant = wait_for_live_descendant(&pid_path);
        let lease_store = HostPoolLeaseStore::new(default_lease_path(temp.path()));
        lease_store
            .acquire(&host_pool_lease_request("adopted-cancel-tree"))
            .expect("acquire adopted lease")
            .expect("adopted lease");
        drop(original);

        let mut queue = Queue::new(temp.path()).expect("queue");
        let cancelled = queue
            .get("adopted-cancel-tree")
            .expect("read")
            .expect("job")
            .request_cancel_with_reason(Some("operator cancel after restart".to_owned()))
            .expect("request cancel");
        queue.update(&cancelled).expect("persist cancel");
        queued_job(temp.path(), "adopted-replacement");

        let mut restarted = ExecutionSupervisor::new(
            binary,
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        restarted.tick().expect("terminate adopted tree");
        assert!(!process_is_running(descendant.trim()));
        assert!(
            lease_store.leases().expect("leases").is_empty(),
            "the restarted supervisor must release only after exact adopted-tree death"
        );
        assert_eq!(
            queue
                .get("adopted-cancel-tree")
                .expect("read")
                .expect("job")
                .status,
            JobStatus::Cancelled
        );
        assert_eq!(
            queue
                .get("adopted-replacement")
                .expect("read")
                .expect("job")
                .status,
            JobStatus::Running
        );
        let mut replacement = restarted
            .children
            .remove("adopted-replacement")
            .expect("replacement child");
        terminate_process_group(replacement.id());
        let _ = replacement.wait();
        restarted.tick().expect("idempotent post-release tick");
        assert!(lease_store.leases().expect("leases").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn malformed_and_legacy_pending_jobs_do_not_block_valid_work() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_job(temp.path(), "malformed");
        fs::write(
            QueueRequestStore::new(temp.path())
                .expect("store")
                .path_for("malformed"),
            b"{",
        )
        .expect("malformed request");
        queued_job(temp.path(), "legacy");
        let store = QueueRequestStore::new(temp.path()).expect("store");
        let mut legacy = store.load("legacy").expect("load").expect("request");
        legacy.provenance = None;
        store.save(&legacy).expect("legacy request");
        queued_job(temp.path(), "valid");

        let mut supervisor = ExecutionSupervisor::new(
            fake_worker(temp.path()),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor.tick().expect("tick");
        let mut queue = Queue::new(temp.path()).expect("queue");
        assert_eq!(
            queue.get("malformed").expect("read").expect("job").status,
            JobStatus::Cancelled
        );
        assert_eq!(
            queue.get("legacy").expect("read").expect("job").status,
            JobStatus::Cancelled
        );
        assert_eq!(
            queue.get("valid").expect("read").expect("job").status,
            JobStatus::Running
        );
        let mut child = supervisor.children.remove("valid").expect("valid worker");
        terminate_process_group(child.id());
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn running_metadata_controller_does_not_consume_native_worker_slot() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_metadata_job(temp.path(), "metadata");
        let mut supervisor = ExecutionSupervisor::new(
            fake_worker(temp.path()),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor.tick().expect("start metadata controller");
        queued_job(temp.path(), "native");

        supervisor.admit_pending().expect("admit native worker");

        let mut queue = Queue::new(temp.path()).expect("queue");
        assert_eq!(
            queue.get("metadata").expect("read").expect("job").status,
            JobStatus::Running
        );
        assert_eq!(
            queue.get("native").expect("read").expect("job").status,
            JobStatus::Running
        );
        for job_id in ["metadata", "native"] {
            let mut child = supervisor.children.remove(job_id).expect("controller");
            terminate_process_group(child.id());
            let _ = child.wait();
        }
    }

    #[cfg(unix)]
    #[test]
    fn malformed_pending_job_is_cancelled_while_worker_capacity_is_full() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_job(temp.path(), "running");
        let mut supervisor = ExecutionSupervisor::new(
            fake_worker(temp.path()),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor.tick().expect("start running worker");
        queued_job(temp.path(), "malformed");
        fs::write(
            QueueRequestStore::new(temp.path())
                .expect("store")
                .path_for("malformed"),
            b"{",
        )
        .expect("malformed request");

        supervisor.admit_pending().expect("scan full queue");

        let mut queue = Queue::new(temp.path()).expect("queue");
        assert_eq!(
            queue.get("running").expect("read").expect("job").status,
            JobStatus::Running
        );
        assert_eq!(
            queue.get("malformed").expect("read").expect("job").status,
            JobStatus::Cancelled
        );
        let mut child = supervisor.children.remove("running").expect("worker");
        terminate_process_group(child.id());
        let _ = child.wait();
    }

    #[cfg(unix)]
    fn assert_unknown_running_request_blocks_admission(
        mutate_request: impl FnOnce(&QueueRequestStore, &str),
    ) {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_job(temp.path(), "running");
        let mut supervisor = ExecutionSupervisor::new(
            fake_worker(temp.path()),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor.tick().expect("start running worker");
        queued_job(temp.path(), "pending");
        let store = QueueRequestStore::new(temp.path()).expect("store");
        mutate_request(&store, "running");

        supervisor.tick().expect("fail-closed admission tick");

        let mut queue = Queue::new(temp.path()).expect("queue");
        assert_eq!(
            queue.get("running").expect("read").expect("running").status,
            JobStatus::Running
        );
        assert_eq!(
            queue.get("pending").expect("read").expect("pending").status,
            JobStatus::Pending
        );
        let mut child = supervisor.children.remove("running").expect("worker");
        terminate_process_group(child.id());
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn missing_running_request_fails_closed_without_admitting_pending_work() {
        assert_unknown_running_request_blocks_admission(|store, job_id| {
            store.delete(job_id).expect("delete running request");
        });
    }

    #[cfg(unix)]
    #[test]
    fn corrupt_running_request_fails_closed_without_admitting_pending_work() {
        assert_unknown_running_request_blocks_admission(|store, job_id| {
            fs::write(store.path_for(job_id), b"{").expect("corrupt running request");
        });
    }

    #[cfg(unix)]
    #[test]
    fn mismatched_running_request_fails_closed_without_admitting_pending_work() {
        assert_unknown_running_request_blocks_admission(|store, job_id| {
            let mut swapped = store.load(job_id).expect("load").expect("request");
            swapped.job_id = "different-job".to_owned();
            fs::write(
                store.path_for(job_id),
                serde_json::to_vec(&swapped).expect("serialize"),
            )
            .expect("swap running request");
        });
    }

    #[cfg(unix)]
    #[test]
    fn daemon_does_not_admit_or_cancel_foreground_pending_request() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_foreground_job(temp.path(), "foreground");
        let mut supervisor = ExecutionSupervisor::new(
            fake_worker(temp.path()),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );

        supervisor.tick().expect("tick");

        let spawned = supervisor.children.remove("foreground");
        if let Some(mut child) = spawned {
            terminate_process_group(child.id());
            let _ = child.wait();
            panic!("daemon spawned a foreground-owned request");
        }
        assert_eq!(
            Queue::new(temp.path())
                .expect("queue")
                .get("foreground")
                .expect("read")
                .expect("job")
                .status,
            JobStatus::Pending
        );
    }

    #[test]
    fn daemon_does_not_terminalize_foreground_running_without_worker_receipt() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_foreground_job(temp.path(), "foreground-running");
        let mut queue = Queue::new(temp.path()).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        queue
            .start_pending_jobs_for_drain(&lock, &["foreground-running".to_owned()])
            .expect("start");
        drop(lock);
        let mut supervisor = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );

        supervisor.tick().expect("tick");

        assert_eq!(
            queue
                .get("foreground-running")
                .expect("read")
                .expect("job")
                .status,
            JobStatus::Running
        );
    }

    #[cfg(unix)]
    #[test]
    fn receiptless_foreground_merge_cancellation_recovers_without_manual_restart() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_ship_job(temp.path(), "merged-foreground", "exact-head");
        let store = QueueRequestStore::new(temp.path()).expect("store");
        let mut request = store
            .load("merged-foreground")
            .expect("load")
            .expect("request");
        request.execution_owner = QueuedExecutionOwner::Foreground;
        store.save(&request).expect("foreground request");

        let mut queue = Queue::new(temp.path()).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        queue
            .start_pending_jobs_for_drain(&lock, &["merged-foreground".to_owned()])
            .expect("start");
        drop(lock);
        let proof = CancellationProof {
            cause: CancellationCause::AlreadyMerged,
            repository: "owner/repo".to_owned(),
            pull_request: 438,
            head_sha: "exact-head".to_owned(),
        };
        let mut running = queue
            .request_cancel_with_proof(
                "merged-foreground",
                Some(crate::queue::ALREADY_MERGED_CANCEL_REASON.to_owned()),
                Some(proof),
            )
            .expect("cancel request")
            .expect("running");
        running.started_at = Some(Utc::now() - Duration::minutes(4));
        queue.update(&running).expect("stale running");

        let supervisor = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor
            .reconcile_receiptless_merged_cancellations()
            .expect("automatic reconciliation");

        let terminal = Queue::new(temp.path())
            .expect("queue")
            .get("merged-foreground")
            .expect("read")
            .expect("terminal");
        assert_eq!(terminal.status, JobStatus::Cancelled);
        assert_eq!(
            terminal.cancellation_proof.expect("proof").cause,
            CancellationCause::AlreadyMerged
        );
        assert!(
            QueueOutcomeStore::new(temp.path())
                .expect("outcomes")
                .load("merged-foreground")
                .expect("load outcome")
                .is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    fn receiptless_cancellation_without_merge_proof_stays_running() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_ship_job(temp.path(), "unproven-cancel", "exact-head");
        let store = QueueRequestStore::new(temp.path()).expect("store");
        let mut request = store
            .load("unproven-cancel")
            .expect("load")
            .expect("request");
        request.execution_owner = QueuedExecutionOwner::Foreground;
        store.save(&request).expect("foreground request");

        let mut queue = Queue::new(temp.path()).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        queue
            .start_pending_jobs_for_drain(&lock, &["unproven-cancel".to_owned()])
            .expect("start");
        drop(lock);
        let mut running = queue
            .request_cancel("unproven-cancel", Some("operator cancel".to_owned()))
            .expect("cancel request")
            .expect("running");
        running.started_at = Some(Utc::now() - Duration::minutes(4));
        queue.update(&running).expect("stale running");

        let supervisor = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor
            .reconcile_receiptless_merged_cancellations()
            .expect("reconciliation");

        let current = Queue::new(temp.path())
            .expect("queue")
            .get("unproven-cancel")
            .expect("read")
            .expect("job");
        assert_eq!(current.status, JobStatus::Running);
        assert!(current.cancellation_proof.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn receiptless_merge_cancellation_with_related_process_stays_running() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_ship_job(temp.path(), "related-process", "exact-head");
        let store = QueueRequestStore::new(temp.path()).expect("store");
        let mut request = store
            .load("related-process")
            .expect("load")
            .expect("request");
        request.execution_owner = QueuedExecutionOwner::Foreground;
        store.save(&request).expect("foreground request");

        let mut queue = Queue::new(temp.path()).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        queue
            .start_pending_jobs_for_drain(&lock, &["related-process".to_owned()])
            .expect("start");
        drop(lock);
        let proof = CancellationProof {
            cause: CancellationCause::AlreadyMerged,
            repository: "owner/repo".to_owned(),
            pull_request: 438,
            head_sha: "exact-head".to_owned(),
        };
        let mut running = queue
            .request_cancel_with_proof(
                "related-process",
                Some(crate::queue::ALREADY_MERGED_CANCEL_REASON.to_owned()),
                Some(proof),
            )
            .expect("cancel request")
            .expect("running");
        running.started_at = Some(Utc::now() - Duration::minutes(4));
        queue.update(&running).expect("stale running");

        // A process with this job's checkout as cwd is enough to keep the
        // negative inventory from proving that the worker tree is gone.
        let mut related = Command::new("/bin/sleep")
            .arg("30")
            .current_dir(temp.path())
            .spawn()
            .expect("related process");
        let supervisor = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor
            .reconcile_receiptless_merged_cancellations()
            .expect("reconciliation");
        let current = Queue::new(temp.path())
            .expect("queue")
            .get("related-process")
            .expect("read")
            .expect("job");
        assert_eq!(current.status, JobStatus::Running);
        related.kill().expect("kill related process");
        related.wait().expect("reap related process");
    }

    #[test]
    fn receiptless_merge_cancellation_with_mismatched_proof_stays_running() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_ship_job(temp.path(), "wrong-proof", "exact-head");
        let store = QueueRequestStore::new(temp.path()).expect("store");
        let mut request = store.load("wrong-proof").expect("load").expect("request");
        request.execution_owner = QueuedExecutionOwner::Foreground;
        store.save(&request).expect("foreground request");

        let mut queue = Queue::new(temp.path()).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        queue
            .start_pending_jobs_for_drain(&lock, &["wrong-proof".to_owned()])
            .expect("start");
        drop(lock);
        let proof = CancellationProof {
            cause: CancellationCause::AlreadyMerged,
            repository: "owner/repo".to_owned(),
            pull_request: 438,
            head_sha: "different-head".to_owned(),
        };
        let mut running = queue
            .request_cancel_with_proof(
                "wrong-proof",
                Some(crate::queue::ALREADY_MERGED_CANCEL_REASON.to_owned()),
                Some(proof),
            )
            .expect("cancel request")
            .expect("running");
        running.started_at = Some(Utc::now() - Duration::minutes(4));
        queue.update(&running).expect("stale running");

        let supervisor = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor
            .reconcile_receiptless_merged_cancellations()
            .expect("reconciliation");
        assert_eq!(
            Queue::new(temp.path())
                .expect("queue")
                .get("wrong-proof")
                .expect("read")
                .expect("job")
                .status,
            JobStatus::Running
        );
    }

    #[test]
    fn receiptless_merge_cancellation_with_worker_receipt_stays_running() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_ship_job(temp.path(), "present-receipt", "exact-head");
        let store = QueueRequestStore::new(temp.path()).expect("store");
        let mut request = store
            .load("present-receipt")
            .expect("load")
            .expect("request");
        request.execution_owner = QueuedExecutionOwner::Foreground;
        store.save(&request).expect("foreground request");

        let mut queue = Queue::new(temp.path()).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        queue
            .start_pending_jobs_for_drain(&lock, &["present-receipt".to_owned()])
            .expect("start");
        drop(lock);
        let proof = CancellationProof {
            cause: CancellationCause::AlreadyMerged,
            repository: "owner/repo".to_owned(),
            pull_request: 438,
            head_sha: "exact-head".to_owned(),
        };
        let mut running = queue
            .request_cancel_with_proof(
                "present-receipt",
                Some(crate::queue::ALREADY_MERGED_CANCEL_REASON.to_owned()),
                Some(proof),
            )
            .expect("cancel request")
            .expect("running");
        running.started_at = Some(Utc::now() - Duration::minutes(4));
        queue.update(&running).expect("stale running");
        fs::create_dir_all(temp.path().join("queue-workers")).expect("worker dir");
        write_json_atomic(
            &temp.path().join("queue-workers/present-receipt.json"),
            &WorkerReceipt {
                job_id: "present-receipt".to_owned(),
                generation: "unresolved-generation".to_owned(),
                pid: std::process::id(),
                started_at: Utc::now(),
                boot_id: None,
            },
        )
        .expect("worker receipt");

        let supervisor = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor
            .reconcile_receiptless_merged_cancellations()
            .expect("reconciliation");
        assert_eq!(
            Queue::new(temp.path())
                .expect("queue")
                .get("present-receipt")
                .expect("read")
                .expect("job")
                .status,
            JobStatus::Running
        );
    }

    #[test]
    fn stale_running_without_worker_becomes_uncertain_and_durable() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_job(temp.path(), "lost-worker");
        let mut queue = Queue::new(temp.path()).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        let mut running = queue
            .start_pending_jobs_for_drain(&lock, &["lost-worker".to_owned()])
            .expect("start")
            .remove(0);
        running.started_at = Some(Utc::now() - Duration::minutes(4));
        queue.update(&running).expect("persist running job");
        drop(lock);

        let mut supervisor = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor.tick().expect("tick");
        let completed = queue.get("lost-worker").expect("read").expect("job");
        assert_eq!(completed.status, JobStatus::Completed);
        assert!(
            completed
                .results
                .values()
                .all(|result| result.failure_class.as_deref() == Some("UNCERTAIN"))
        );
        assert!(
            QueueOutcomeStore::new(temp.path())
                .expect("outcomes")
                .load("lost-worker")
                .expect("load")
                .is_some()
        );
    }

    /// A Running job whose worker receipt names `boot` (or none).
    fn running_job_with_receipt(state_dir: &Path, job_id: &str, boot: Option<&str>) {
        queued_job(state_dir, job_id);
        let mut queue = Queue::new(state_dir).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        let mut running = queue
            .start_pending_jobs_for_drain(&lock, &[job_id.to_owned()])
            .expect("start")
            .remove(0);
        running.started_at = Some(Utc::now() - Duration::minutes(4));
        queue.update(&running).expect("persist running job");
        drop(lock);
        let receipt = WorkerReceipt {
            job_id: job_id.to_owned(),
            generation: "before-reboot".to_owned(),
            // A pid this test process cannot own; the boot id is what decides.
            pid: 999_999,
            started_at: Utc::now() - Duration::minutes(4),
            boot_id: boot.map(str::to_owned),
        };
        let path = state_dir
            .join("queue-workers")
            .join(format!("{job_id}.json"));
        fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        write_json_atomic(&path, &receipt).expect("receipt");
    }

    fn supervisor_on_boot(state_dir: &Path, boot: Option<&str>) -> ExecutionSupervisor {
        ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            state_dir.into(),
            state_dir.into(),
        )
        .with_boot_id(boot)
    }

    fn boot_markers(state_dir: &Path) -> Vec<BootRequeueMarker> {
        let dir = state_dir.join("queue-workers/boot-requeue");
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .map(|entry| {
                serde_json::from_slice(&fs::read(entry.expect("entry").path()).expect("read"))
                    .expect("marker")
            })
            .collect()
    }

    #[test]
    fn a_job_whose_worker_started_before_this_boot_is_requeued_exactly_once() {
        let temp = tempfile::tempdir().expect("tempdir");
        running_job_with_receipt(temp.path(), "rebooted", Some("boot-A"));

        // First daemon start after the reboot.
        let mut first = supervisor_on_boot(temp.path(), Some("boot-B"));
        first
            .requeue_jobs_interrupted_by_reboot()
            .expect("boot pass");
        let mut queue = Queue::new(temp.path()).expect("queue");
        let job = queue.get("rebooted").expect("read").expect("job");
        assert_eq!(job.status, JobStatus::Pending);
        assert!(
            job.scheduler_defer_reason
                .as_deref()
                .is_some_and(|reason| reason
                    .starts_with(&format!("{BOOT_REQUEUE_REASON}, requeued once at "))),
            "{:?}",
            job.scheduler_defer_reason
        );
        assert_eq!(job.scheduler_defer_count, 1);
        assert!(
            !temp.path().join("queue-workers/rebooted.json").exists(),
            "receipt retired"
        );
        let markers = boot_markers(temp.path());
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0].dead_boot_id, "boot-A");
        assert_eq!(markers[0].state, BootRequeueState::Requeued);
        // The same request envelope stays the job's: same repo, PR, exact head.
        assert!(
            QueueRequestStore::new(temp.path())
                .expect("store")
                .load("rebooted")
                .expect("load")
                .is_some()
        );

        // A second daemon start (same boot) repeats nothing.
        let mut second = supervisor_on_boot(temp.path(), Some("boot-B"));
        second
            .requeue_jobs_interrupted_by_reboot()
            .expect("boot pass");
        let job = queue.get("rebooted").expect("read").expect("job");
        assert_eq!(job.scheduler_defer_count, 1, "requeued exactly once");
        assert_eq!(boot_markers(temp.path()).len(), 1);
    }

    /// Through the daemon's own tick: the boot pass runs first, before the
    /// receipt sweeps and the lost-worker path could turn it UNCERTAIN.
    #[test]
    fn the_first_tick_after_a_reboot_requeues_instead_of_going_uncertain() {
        let temp = tempfile::tempdir().expect("tempdir");
        running_job_with_receipt(temp.path(), "ticked", Some("boot-A"));
        let mut supervisor = supervisor_on_boot(temp.path(), Some("boot-B"));
        let _ = supervisor.tick();
        let job = Queue::new(temp.path())
            .expect("queue")
            .get("ticked")
            .expect("read")
            .expect("job");
        assert!(
            !job.results
                .values()
                .any(|result| result.failure_class.as_deref() == Some("UNCERTAIN")),
            "{job:?}"
        );
        assert_eq!(boot_markers(temp.path()).len(), 1);
        assert_eq!(
            boot_markers(temp.path())[0].state,
            BootRequeueState::Requeued
        );
    }

    #[test]
    fn a_crash_after_the_marker_finishes_the_requeue_once_on_the_next_start() {
        let temp = tempfile::tempdir().expect("tempdir");
        running_job_with_receipt(temp.path(), "half-done", Some("boot-A"));
        let supervisor = supervisor_on_boot(temp.path(), Some("boot-B"));
        // The daemon died right after writing its intent.
        let marker_path = supervisor.boot_requeue_marker_path("half-done", "boot-A");
        write_json_atomic(
            &marker_path,
            &BootRequeueMarker {
                job_id: "half-done".to_owned(),
                dead_boot_id: "boot-A".to_owned(),
                current_boot_id: "boot-B".to_owned(),
                state: BootRequeueState::Intent,
                recorded_at: Utc::now(),
            },
        )
        .expect("intent");
        let mut restarted = supervisor_on_boot(temp.path(), Some("boot-B"));
        restarted
            .requeue_jobs_interrupted_by_reboot()
            .expect("boot pass");
        let job = Queue::new(temp.path())
            .expect("queue")
            .get("half-done")
            .expect("read")
            .expect("job");
        assert_eq!(job.status, JobStatus::Pending);
        assert_eq!(job.scheduler_defer_count, 1);
        assert_eq!(
            boot_markers(temp.path())[0].state,
            BootRequeueState::Requeued
        );
    }

    /// The write-ahead control: the daemon dies right after deciding to
    /// requeue. The intent marker must already be on disk, with nothing else
    /// done, and the next start finishes the requeue exactly once.
    #[test]
    fn the_intent_marker_is_written_before_any_requeue_step() {
        let temp = tempfile::tempdir().expect("tempdir");
        running_job_with_receipt(temp.path(), "write-ahead", Some("boot-A"));
        let mut crashing = supervisor_on_boot(temp.path(), Some("boot-B"));
        crashing.crash_after_intent = true;
        assert!(crashing.requeue_jobs_interrupted_by_reboot().is_err());
        let markers = boot_markers(temp.path());
        assert_eq!(markers.len(), 1, "the marker is written first");
        assert_eq!(markers[0].state, BootRequeueState::Intent);
        assert!(
            temp.path().join("queue-workers/write-ahead.json").exists(),
            "no step after the marker ran"
        );
        let mut queue = Queue::new(temp.path()).expect("queue");
        assert_eq!(
            queue.get("write-ahead").expect("read").expect("job").status,
            JobStatus::Running
        );
        for _ in 0..2 {
            supervisor_on_boot(temp.path(), Some("boot-B"))
                .requeue_jobs_interrupted_by_reboot()
                .expect("next start");
        }
        let job = queue.get("write-ahead").expect("read").expect("job");
        assert_eq!(job.status, JobStatus::Pending);
        assert_eq!(job.scheduler_defer_count, 1);
        assert_eq!(
            boot_markers(temp.path())[0].state,
            BootRequeueState::Requeued
        );
    }

    /// The ordering control: the daemon died after removing the receipt and
    /// before returning the job to pending. Nothing on disk proves the reboot
    /// again except the marker, which finishes the requeue exactly once.
    #[test]
    fn a_crash_after_the_receipt_is_removed_still_requeues_exactly_once() {
        let temp = tempfile::tempdir().expect("tempdir");
        running_job_with_receipt(temp.path(), "mid-step", Some("boot-A"));
        let supervisor = supervisor_on_boot(temp.path(), Some("boot-B"));
        write_json_atomic(
            &supervisor.boot_requeue_marker_path("mid-step", "boot-A"),
            &BootRequeueMarker {
                job_id: "mid-step".to_owned(),
                dead_boot_id: "boot-A".to_owned(),
                current_boot_id: "boot-B".to_owned(),
                state: BootRequeueState::Intent,
                recorded_at: Utc::now(),
            },
        )
        .expect("intent");
        fs::remove_file(temp.path().join("queue-workers/mid-step.json")).expect("step 3 done");
        for _ in 0..2 {
            supervisor_on_boot(temp.path(), Some("boot-B"))
                .requeue_jobs_interrupted_by_reboot()
                .expect("boot pass");
        }
        let job = Queue::new(temp.path())
            .expect("queue")
            .get("mid-step")
            .expect("read")
            .expect("job");
        assert_eq!(job.status, JobStatus::Pending);
        assert_eq!(job.scheduler_defer_count, 1);
        assert_eq!(
            boot_markers(temp.path())[0].state,
            BootRequeueState::Requeued
        );
    }

    #[test]
    fn a_host_that_has_not_opted_in_never_requeues() {
        let temp = tempfile::tempdir().expect("tempdir");
        running_job_with_receipt(temp.path(), "opted-out", Some("boot-A"));
        supervisor_on_boot(temp.path(), Some("boot-B"))
            .with_boot_requeue(false)
            .requeue_jobs_interrupted_by_reboot()
            .expect("boot pass");
        let job = Queue::new(temp.path())
            .expect("queue")
            .get("opted-out")
            .expect("read")
            .expect("job");
        assert_eq!(job.status, JobStatus::Running);
        assert!(boot_markers(temp.path()).is_empty());
        // The default, with no machine-global key, is off.
        let default = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        assert!(!default.boot_requeue_enabled());
    }

    #[test]
    fn without_a_proven_reboot_a_lost_worker_is_not_requeued() {
        for (name, receipt_boot, current_boot) in [
            ("same-boot", Some("boot-B"), Some("boot-B")),
            ("no-receipt-boot", None, Some("boot-B")),
            ("unreadable-current-boot", Some("boot-A"), None),
        ] {
            let temp = tempfile::tempdir().expect("tempdir");
            running_job_with_receipt(temp.path(), name, receipt_boot);
            let mut supervisor = supervisor_on_boot(temp.path(), current_boot);
            supervisor.tick().expect("tick");
            let job = Queue::new(temp.path())
                .expect("queue")
                .get(name)
                .expect("read")
                .expect("job");
            // Left to the ordinary lost-worker path (UNCERTAIN, no replay).
            assert_ne!(job.status, JobStatus::Pending, "{name}");
            assert_eq!(job.scheduler_defer_reason, None, "{name}");
            assert!(boot_markers(temp.path()).is_empty(), "{name}");
        }
    }

    #[test]
    fn a_second_reboot_does_not_requeue_the_same_job_again() {
        let temp = tempfile::tempdir().expect("tempdir");
        running_job_with_receipt(temp.path(), "twice", Some("boot-A"));
        supervisor_on_boot(temp.path(), Some("boot-B"))
            .requeue_jobs_interrupted_by_reboot()
            .expect("first reboot");
        // It ran again under boot B, and the host rebooted again.
        let mut queue = Queue::new(temp.path()).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        queue
            .start_pending_jobs_for_drain(&lock, &["twice".to_owned()])
            .expect("start");
        drop(lock);
        let receipt = WorkerReceipt {
            job_id: "twice".to_owned(),
            generation: "after-first-reboot".to_owned(),
            pid: 999_999,
            started_at: Utc::now(),
            boot_id: Some("boot-B".to_owned()),
        };
        write_json_atomic(&temp.path().join("queue-workers/twice.json"), &receipt)
            .expect("receipt");
        supervisor_on_boot(temp.path(), Some("boot-C"))
            .requeue_jobs_interrupted_by_reboot()
            .expect("second reboot");
        let job = queue.get("twice").expect("read").expect("job");
        assert_eq!(
            job.status,
            JobStatus::Running,
            "left to the ordinary lost-worker path"
        );
        assert_eq!(boot_markers(temp.path()).len(), 1);
    }

    #[test]
    fn a_job_with_a_cancel_requested_is_not_requeued_after_a_reboot() {
        let temp = tempfile::tempdir().expect("tempdir");
        running_job_with_receipt(temp.path(), "cancelled", Some("boot-A"));
        let mut queue = Queue::new(temp.path()).expect("queue");
        let mut job = queue.get("cancelled").expect("read").expect("job");
        job.cancel_requested_at = Some(Utc::now());
        queue.update(&job).expect("persist");
        supervisor_on_boot(temp.path(), Some("boot-B"))
            .requeue_jobs_interrupted_by_reboot()
            .expect("boot pass");
        assert_eq!(
            queue.get("cancelled").expect("read").expect("job").status,
            JobStatus::Running
        );
        assert!(boot_markers(temp.path()).is_empty());
    }

    /// Spawns `/bin/sleep`; the daemon's worker path is Unix-only.
    #[cfg(unix)]
    #[test]
    fn a_new_worker_receipt_records_this_boot() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_job(temp.path(), "fresh");
        let mut supervisor = ExecutionSupervisor::new(
            PathBuf::from("/bin/sleep"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        )
        .with_boot_id(Some("boot-now"));
        let _ = supervisor.tick();
        if let Ok(bytes) = fs::read(temp.path().join("queue-workers/fresh.json")) {
            let receipt: WorkerReceipt = serde_json::from_slice(&bytes).expect("receipt");
            assert_eq!(receipt.boot_id.as_deref(), Some("boot-now"));
            for child in supervisor.children.values_mut() {
                let _ = child.kill();
            }
        } else {
            panic!("the worker was not spawned, so no receipt was written");
        }
    }

    #[test]
    fn daemon_restart_repairs_missing_terminal_outcome() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_job(temp.path(), "repair-outcome");
        let mut queue = Queue::new(temp.path()).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        queue
            .start_pending_jobs_for_drain(&lock, &["repair-outcome".to_owned()])
            .expect("start");
        drop(lock);
        queue
            .complete_running_uncertain("repair-outcome", "lost owner")
            .expect("terminalize");
        assert!(
            QueueOutcomeStore::new(temp.path())
                .expect("outcomes")
                .load("repair-outcome")
                .expect("load")
                .is_none()
        );

        let mut restarted = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        restarted.tick().expect("repair tick");
        assert!(
            QueueOutcomeStore::new(temp.path())
                .expect("outcomes")
                .load("repair-outcome")
                .expect("load")
                .is_some()
        );
    }

    #[test]
    fn daemon_restart_repairs_terminal_ship_missing_post_validation_disposition() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_ship_job(temp.path(), "repair-post-validation", "validated-head");
        let mut queue = Queue::new(temp.path()).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        let running = queue
            .start_pending_jobs_for_drain(&lock, &["repair-post-validation".to_owned()])
            .expect("start")
            .remove(0);
        drop(lock);
        let completed = running
            .with_result(TargetResult::new(
                "local",
                "macos-arm64",
                TargetStatus::Pass,
                "local",
            ))
            .complete()
            .expect("complete");
        queue.update(&completed).expect("persist terminal job");
        QueueOutcomeStore::new(temp.path())
            .expect("outcomes")
            .save(&QueuedExecutionOutcome::ship(
                completed.id.clone(),
                438,
                ShipState::new(
                    438,
                    "owner/repo",
                    "feature/durable",
                    "main",
                    "validated-head",
                    "preliminary-policy",
                ),
                false,
            ))
            .expect("preliminary outcome without disposition");

        let mut restarted = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        restarted.tick().expect("repair tick");

        let repaired = QueueOutcomeStore::new(temp.path())
            .expect("outcomes")
            .load(&completed.id)
            .expect("load")
            .expect("repaired outcome");
        let QueuedExecutionOutcome::Ship {
            ship_state,
            post_validation,
            ..
        } = repaired
        else {
            panic!("expected ship outcome");
        };
        assert_eq!(ship_state.evidence_snapshot["local"], "pass");
        assert_eq!(
            post_validation.expect("recovered disposition").kind,
            QueuedShipDispositionKind::PostValidationOperationalFailure
        );
    }

    #[cfg(unix)]
    #[test]
    fn startup_and_periodic_reconcile_terminalize_ownerless_job_and_free_capacity() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_job(temp.path(), "ownerless");
        let request_store = QueueRequestStore::new(temp.path()).expect("request store");
        let request = request_store
            .load("ownerless")
            .expect("load request")
            .expect("ownerless request");
        let mut legacy_request = serde_json::to_value(request).expect("serialize request");
        legacy_request
            .as_object_mut()
            .expect("request object")
            .remove("execution_owner");
        fs::write(
            request_store.path_for("ownerless"),
            serde_json::to_vec(&legacy_request).expect("encode legacy request"),
        )
        .expect("write legacy request");
        let mut queue = Queue::new(temp.path()).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        let mut ownerless = queue
            .start_pending_jobs_for_drain(&lock, &["ownerless".to_owned()])
            .expect("start")
            .remove(0);
        ownerless.started_at = Some(Utc::now() - Duration::days(4));
        queue.update(&ownerless).expect("age orphan");
        drop(lock);
        queued_job(temp.path(), "replacement");
        let mut supervisor = ExecutionSupervisor::new(
            fake_worker(temp.path()),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );

        // ExecutionSupervisor ticks independently of registered repository
        // subscriptions, so this models both daemon startup and its periodic
        // empty-repository reconcile loop.
        supervisor.tick().expect("startup reconcile");
        supervisor.tick().expect("periodic reconcile");

        let completed = queue.get("ownerless").expect("read").expect("orphan");
        assert_eq!(completed.status, JobStatus::Completed);
        assert!(
            completed
                .results
                .values()
                .all(|result| result.failure_class.as_deref() == Some("UNCERTAIN"))
        );
        assert!(
            QueueOutcomeStore::new(temp.path())
                .expect("outcomes")
                .load("ownerless")
                .expect("load")
                .is_some(),
            "owner death must leave an explicit durable terminal receipt"
        );
        assert_eq!(
            queue
                .get("replacement")
                .expect("read")
                .expect("replacement")
                .status,
            JobStatus::Running,
            "orphan recovery must free capacity in the same tick"
        );
        let mut child = supervisor
            .children
            .remove("replacement")
            .expect("replacement worker");
        terminate_process_group(child.id());
        let _ = child.wait();
    }

    #[test]
    fn fresh_legacy_daemon_job_without_receipt_is_preserved() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_job(temp.path(), "fresh-legacy");
        let request_store = QueueRequestStore::new(temp.path()).expect("request store");
        let request = request_store
            .load("fresh-legacy")
            .expect("load request")
            .expect("legacy request");
        let mut legacy_request = serde_json::to_value(request).expect("serialize request");
        legacy_request
            .as_object_mut()
            .expect("request object")
            .remove("execution_owner");
        fs::write(
            request_store.path_for("fresh-legacy"),
            serde_json::to_vec(&legacy_request).expect("encode legacy request"),
        )
        .expect("write legacy request");
        let mut queue = Queue::new(temp.path()).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        queue
            .start_pending_jobs_for_drain(&lock, &["fresh-legacy".to_owned()])
            .expect("start");
        drop(lock);
        let mut supervisor = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );

        supervisor.tick().expect("tick");

        assert_eq!(
            queue
                .get("fresh-legacy")
                .expect("read")
                .expect("job")
                .status,
            JobStatus::Running,
            "legacy ownership must not be reclaimed before its heartbeat is stale"
        );
    }

    #[test]
    fn spawn_failure_requeues_without_claiming_execution() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_job(temp.path(), "spawn-failure");
        let mut supervisor = ExecutionSupervisor::new(
            PathBuf::from("/does/not/exist"),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor.tick().expect("tick");
        let job = Queue::new(temp.path())
            .expect("queue")
            .get("spawn-failure")
            .expect("read")
            .expect("job");
        assert_eq!(job.status, JobStatus::Pending);
        assert_eq!(job.scheduler_defer_count, 1);
    }

    #[cfg(unix)]
    #[test]
    fn post_rename_receipt_error_retains_the_single_spawned_worker() {
        let temp = tempfile::tempdir().expect("tempdir");
        let job = queued_job(temp.path(), "post-rename");
        let mut queue = Queue::new(temp.path()).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        let running = queue
            .start_pending_jobs_for_drain(&lock, std::slice::from_ref(&job.id))
            .expect("start")
            .remove(0);
        drop(lock);
        let mut supervisor = ExecutionSupervisor::new(
            fake_worker(temp.path()),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        fs::create_dir_all(supervisor.worker_dir()).expect("worker dir");

        supervisor
            .spawn_worker_with_receipt_writer(&running, |path, receipt| {
                write_json_atomic(path, receipt)?;
                Err(io::Error::other("injected parent-directory fsync failure"))
            })
            .expect("visible exact receipt is adopted");

        assert!(supervisor.children.contains_key(&job.id));
        assert!(supervisor.receipt_path(&job.id).exists());
        assert_eq!(
            queue.get(&job.id).expect("read").expect("job").status,
            JobStatus::Running
        );
        let mut child = supervisor.children.remove(&job.id).expect("worker");
        terminate_process_group(child.id());
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn unknown_worker_probe_preserves_running_and_blocks_admission() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_job(temp.path(), "unknown-owner");
        let mut queue = Queue::new(temp.path()).expect("queue");
        let lock = queue.acquire_drain_lock().expect("lock").expect("owned");
        queue
            .start_pending_jobs_for_drain(&lock, &["unknown-owner".to_owned()])
            .expect("start");
        drop(lock);
        let receipt = WorkerReceipt {
            job_id: "unknown-owner".to_owned(),
            generation: "generation".to_owned(),
            pid: u32::MAX,
            started_at: Utc::now(),
            boot_id: None,
        };
        write_json_atomic(
            &temp.path().join("queue-workers/unknown-owner.json"),
            &receipt,
        )
        .expect("receipt");
        queued_job(temp.path(), "pending");
        let mut supervisor = ExecutionSupervisor::new(
            fake_worker(temp.path()),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );

        let unknown = supervisor
            .reconcile_running_with_probe(|_| ProcessLiveness::Unknown)
            .expect("reconcile");
        if !unknown {
            supervisor.admit_pending().expect("admit");
        }

        assert!(unknown);
        assert_eq!(
            queue
                .get("unknown-owner")
                .expect("read")
                .expect("job")
                .status,
            JobStatus::Running
        );
        assert_eq!(
            queue.get("pending").expect("read").expect("job").status,
            JobStatus::Pending
        );
        assert!(supervisor.receipt_path("unknown-owner").exists());
    }

    /// Block until the spawned worker is observable as the exec'd
    /// `execution-worker` process, not the forked-but-not-yet-exec'd child.
    /// Until then `ps` reports the parent's command line, which the
    /// termination path (correctly) refuses to treat as the exact worker, so a
    /// tick taken in that window fails on a loaded host. The wait is on the
    /// observable event with a generous ceiling, never a fixed sleep.
    #[cfg(unix)]
    fn wait_until_worker_has_exec_ed(supervisor: &ExecutionSupervisor, job_id: &str) {
        let ceiling = Instant::now() + StdDuration::from_secs(120);
        loop {
            let alive = fs::read(supervisor.receipt_path(job_id))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<WorkerReceipt>(&bytes).ok())
                .is_some_and(|receipt| {
                    matches!(process_liveness(&receipt), ProcessLiveness::Alive)
                });
            if alive {
                return;
            }
            assert!(
                Instant::now() < ceiling,
                "worker for {job_id} never became observable as execution-worker"
            );
            thread::sleep(StdDuration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn scheduler_defer_deadline_prevents_immediate_worker_relaunch() {
        let temp = tempfile::tempdir().expect("tempdir");
        queued_job(temp.path(), "deferred");
        let mut supervisor = ExecutionSupervisor::new(
            fake_worker(temp.path()),
            RuntimeMode::Isolated,
            temp.path().into(),
            temp.path().into(),
        );
        supervisor.tick().expect("start worker");
        wait_until_worker_has_exec_ed(&supervisor, "deferred");
        let lease_store = HostPoolLeaseStore::new(default_lease_path(temp.path()));
        lease_store
            .acquire(&host_pool_lease_request("deferred"))
            .expect("acquire deferred lease")
            .expect("deferred lease");
        let mut queue = Queue::new(temp.path()).expect("queue");
        queue
            .requeue_deferred_daemon_worker(QueueDeferredRequeue {
                job_id: "deferred".to_owned(),
                reason: "capacity unavailable".to_owned(),
                defer_until: Some(Utc::now() + Duration::minutes(1)),
            })
            .expect("requeue")
            .expect("running job");

        supervisor.tick().expect("deferred tick");

        assert!(
            !supervisor.children.contains_key("deferred"),
            "the exact deferred worker tree must exit before Pending releases its claims"
        );
        assert_eq!(
            queue.get("deferred").expect("read").expect("job").status,
            JobStatus::Pending
        );
        assert!(
            lease_store.leases().expect("leases").is_empty(),
            "supervisor-owned deferred termination must not depend on worker Drop"
        );
    }
}
