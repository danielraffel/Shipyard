#[cfg(unix)]
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::mpsc;
#[cfg(unix)]
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
#[cfg(unix)]
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use base64::Engine;
#[cfg(unix)]
use serde_json::Value;

#[cfg(unix)]
use chrono::Utc;

use crate::config::LoadedConfig;
use crate::daemon_ipc::read_daemon_status;
#[cfg(unix)]
use crate::daemon_ipc::{IpcServer, IpcState, github_auth_degraded_message};
#[cfg(unix)]
use crate::execution_supervisor::ExecutionSupervisor;
use crate::identity::RuntimeMode;
#[cfg(unix)]
use crate::reconcile::{
    RECONCILE_INTERVAL_SECONDS, ReconcileReport, ReconcileTransition, ReconcileWindow,
    reconcile_active_ship_states,
};
#[cfg(unix)]
use crate::registrar::{Registrar, RegistrarError, WEBHOOK_SCOPE_COMMAND};
#[cfg(unix)]
use crate::ship_resume::{AbandonReport, AbandonedShipState, sweep_orphaned_ship_states};
use crate::ship_state::ShipStateStore;
#[cfg(unix)]
use crate::ship_state::{DispatchedRun, ShipState};
#[cfg(unix)]
use crate::tunnel::{
    TailscaleFunnelBackend, TunnelSnapshot, TunnelSupervisorHooks, TunnelSupervisorPolicy,
    TunnelSupervisorState, supervise_tunnel,
};
#[cfg(unix)]
use crate::webhook::{decode_webhook_event, is_valid_signature};
#[cfg(unix)]
use crate::webhook_intake::{Admission, ArchiveConfirmer, Intake};

#[cfg(unix)]
const SHIP_STATE_SCAN_INTERVAL: Duration = Duration::from_secs(1);
#[cfg(unix)]
const WEBHOOK_REGISTRATION_RETRY_INTERVAL: Duration = Duration::from_mins(5);

/// How often a registration believed to be correct is re-verified anyway.
///
/// A successful registration is a statement about the PAST. The remote side can
/// change underneath it — a hook edited by hand, a config PATCH that dropped
/// the secret, or this host's own published name changing — and none of those
/// produce a local event. Re-asserting the desired state on a schedule turns a
/// cached belief back into a checked fact, and is the difference between a
/// drift that self-corrects within the hour and one that persists until a human
/// trips over it.
#[cfg(unix)]
const WEBHOOK_REVERIFY_INTERVAL: Duration = Duration::from_mins(30);

/// A pid file is written before the daemon starts serving IPC. If a process
/// with that PID started after the file was last modified, the PID was reused
/// and the file is crash residue rather than evidence of an owned process.
#[cfg(unix)]
const INVALID_PID_RECOVERY_AGE: Duration = Duration::from_secs(5);

/// Foreground daemon runtime configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonRunConfig {
    /// Runtime mode used to decide production-vs-sandbox side effects.
    pub mode: RuntimeMode,
    /// Global configuration root passed to delayed execution workers.
    pub global_dir: PathBuf,
    /// Root state directory for the selected runtime mode.
    pub state_dir: PathBuf,
    /// Repos that the daemon should advertise in status.
    pub repos: Vec<String>,
}

/// Detached daemon spawn request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpawnRequest {
    /// Binary to execute for the child daemon process.
    pub binary: PathBuf,
    /// Runtime mode to preserve across the detached spawn.
    pub mode: RuntimeMode,
    /// Explicit global-dir override, primarily for tests.
    pub global_dir_override: Option<PathBuf>,
    /// Explicit state-dir override, primarily for tests.
    pub state_dir_override: Option<PathBuf>,
    /// Root state directory for the selected runtime mode.
    pub state_dir: PathBuf,
    /// Repos that the daemon should advertise in status.
    pub repos: Vec<String>,
}

/// Errors returned by the foreground daemon runtime.
#[derive(Debug)]
pub enum DaemonRunError {
    /// Another daemon is already serving the selected state root.
    AlreadyRunning,
    /// Underlying filesystem or process-management failure.
    Io(std::io::Error),
    /// IPC startup or teardown failure.
    Protocol(String),
}

impl std::fmt::Display for DaemonRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("daemon already running"),
            Self::Io(error) => write!(f, "{error}"),
            Self::Protocol(error) => f.write_str(error),
        }
    }
}

impl std::error::Error for DaemonRunError {}

impl From<std::io::Error> for DaemonRunError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

/// Detached spawn failure, including the daemon log tail when available.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonSpawnFailedError(pub String);

impl std::fmt::Display for DaemonSpawnFailedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DaemonSpawnFailedError {}

/// Resolve the repo list for daemon startup.
///
/// Explicit repos win. Otherwise, derive the set from active ship-state
/// records so the daemon advertises every repo currently represented on
/// this machine.
#[must_use]
pub fn resolve_repos(state_dir: &Path, explicit_repos: &[String]) -> Vec<String> {
    if !explicit_repos.is_empty() {
        return normalize_repos(explicit_repos.to_vec());
    }

    let Ok(store) = ShipStateStore::new(state_dir.join("ship")) else {
        return Vec::new();
    };
    let states = store.list_in_flight();
    normalize_repos(
        states
            .into_iter()
            .map(|state| state.repo)
            .filter(|repo| !repo.is_empty())
            .collect(),
    )
}

/// Run the daemon in the foreground until a stop request arrives.
#[cfg(unix)]
#[allow(clippy::too_many_lines)]
pub fn run_blocking(config: DaemonRunConfig) -> Result<(), DaemonRunError> {
    let daemon_dir = config.state_dir.join("daemon");
    crate::writer_domain_lease::ensure_protected_dir_all(&daemon_dir)?;

    if read_daemon_status(&config.state_dir).is_some() {
        return Err(DaemonRunError::AlreadyRunning);
    }
    if live_daemon_pid(&daemon_dir).is_some() {
        return Err(DaemonRunError::AlreadyRunning);
    }
    cleanup_stale_runtime_files(&daemon_dir)?;

    let _pid_guard = PidFileGuard::acquire(&daemon_dir.join("daemon.pid"))?;
    let running = Arc::new(AtomicBool::new(true));
    let stop_flag = Arc::clone(&running);
    let last_event_at = Arc::new(Mutex::new(None));
    let enable_tunnel = tunnel_opt_in(
        std::env::var("SHIPYARD_ENABLE_TUNNEL").ok(),
        crate::config::LoadedConfig::load_machine_global_from_dir(config.global_dir.clone())
            .ok()
            .as_ref(),
    );
    let repos = normalize_repos(config.repos);
    let (webhook_tx, webhook_rx) = mpsc::channel::<Value>();
    let tunnel_runtime = start_tunnel_runtime(
        &running,
        &config.state_dir,
        std::env::var("SHIPYARD_DEV_TUNNEL_URL").ok(),
        enable_tunnel.as_deref(),
        &repos,
        webhook_tx,
    )?;
    let registrar_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let registrar = Registrar::new_with_context(config.mode, &config.state_dir, &registrar_cwd);
    let registration = Arc::new(RegistrationState::new(registrar));
    let registration_error = Arc::new(Mutex::new(None::<String>));
    let execution_error = Arc::new(Mutex::new(None::<String>));
    let ship_dir = config.state_dir.join("ship");
    let ship_dir_for_list = ship_dir.clone();
    let mut archive_confirmer = ArchiveConfirmer::spawn(
        ship_dir.clone(),
        pull_request_lifecycle_reader(config.mode, registrar_cwd),
    );
    let (mut canary_job_runtime, canary_job_init_error) =
        match crate::config::LoadedConfig::load_machine_global_from_dir(config.global_dir.clone()) {
            Ok(loaded) => {
                match crate::parallel_proof_canary_job_adapter::DaemonCanaryJobRuntime::from_config(
                    std::env::current_exe()?,
                    config.mode,
                    config.global_dir.clone(),
                    &config.state_dir,
                    &loaded,
                ) {
                    Ok(runtime) => (runtime, None),
                    Err(error) => (None, Some(format!("parallel_proof_canary_job: {error}"))),
                }
            }
            Err(error) => (
                None,
                Some(format!("parallel_proof_canary_job config: {error}")),
            ),
        };
    let mut canary_diagnostic = canary_job_init_error.clone();
    let canary_capabilities = Arc::new(Mutex::new(
        canary_job_runtime.as_ref().map_or_else(Vec::new, |_| {
            vec![crate::parallel_proof_canary_job_adapter::DAEMON_CANARY_JOB_CAPABILITY.to_owned()]
        }),
    ));
    if let Some(error) = canary_job_init_error.as_ref()
        && let Ok(mut last_error) = execution_error.lock()
    {
        *last_error = Some(error.clone());
    }

    let status_provider = daemon_status_provider(
        Arc::clone(&registration),
        repos.clone(),
        Arc::clone(&registration_error),
        Arc::clone(&execution_error),
        Arc::clone(&last_event_at),
        Arc::clone(&tunnel_runtime.snapshot),
        Arc::clone(&tunnel_runtime.ingress),
        Arc::clone(&canary_capabilities),
    );
    let mut server = IpcServer::new(daemon_dir.join("daemon.sock"), status_provider)
        .with_stop_request(move || {
            stop_flag.store(false, Ordering::Release);
        })
        .with_ship_state_list_provider(move || ship_state_values(&ship_dir_for_list));

    server
        .start()
        .map_err(|error| DaemonRunError::Protocol(error.to_string()))?;

    let (reconcile_tx, reconcile_rx) = mpsc::channel::<ReconcileWorkerResult>();
    let (sweep_tx, sweep_rx) = mpsc::channel::<AbandonReport>();
    let mut reconcile_window = ReconcileWindow::default();
    let mut reconcile_in_flight = false;
    let mut next_reconcile_at = Instant::now() + initial_reconcile_delay();
    let mut sweep_in_flight = false;
    let mut next_sweep_at = Instant::now() + initial_sweep_delay();
    let (pr_watch_tx, pr_watch_rx) = mpsc::channel::<crate::pr_watch::scan::DaemonPass>();
    let mut pr_watch_in_flight = false;
    let mut next_pr_watch_at = Instant::now() + initial_pr_watch_delay();
    let (metrics_import_tx, metrics_import_rx) =
        mpsc::channel::<crate::metrics::import_schedule::ImportPass>();
    let mut metrics_import_in_flight = false;
    let mut next_metrics_import_at = Instant::now() + initial_metrics_import_delay();
    let (security_tx, security_rx) = mpsc::channel::<crate::security::schedule::GatherPass>();
    let mut security_in_flight = false;
    let mut next_security_at = Instant::now() + initial_security_delay();
    let (wait_watch_tx, wait_watch_rx) = mpsc::channel::<crate::relay::waits::WatchReport>();
    let mut wait_watch_in_flight = false;
    let mut next_wait_watch_at = Instant::now() + WAIT_WATCH_INTERVAL;
    let mut previous_states = ship_state_map(&ship_dir);
    let mut next_ship_state_scan_at = Instant::now() + SHIP_STATE_SCAN_INTERVAL;
    let mut registration_sync = RegistrationSyncState::default();
    let mut execution_supervisor = ExecutionSupervisor::new(
        std::env::current_exe()?,
        config.mode,
        config.global_dir.clone(),
        config.state_dir.clone(),
    );
    while running.load(Ordering::Acquire) {
        let supervisor_error = execution_supervisor
            .tick()
            .err()
            .map(|error| format!("execution_supervisor: {error}"));
        if let Some(runtime) = canary_job_runtime.as_mut() {
            let result =
                runtime.tick(u64::try_from(Utc::now().timestamp_millis()).unwrap_or(u64::MAX));
            if let Ok(mut capabilities) = canary_capabilities.lock() {
                update_canary_runtime_health(result, &mut capabilities, &mut canary_diagnostic);
            }
        }
        if let Ok(mut last_error) = execution_error.lock() {
            *last_error = supervisor_error
                .or_else(|| canary_diagnostic.clone())
                .or_else(|| canary_job_init_error.clone());
        }
        drain_webhook_events(
            &webhook_rx,
            &server,
            &last_event_at,
            &mut archive_confirmer,
            &mut previous_states,
        );
        sync_tunnel_registration(
            &tunnel_runtime,
            &registration,
            &registration_error,
            &repos,
            &mut registration_sync,
            Instant::now(),
        );

        while let Ok(result) = reconcile_rx.try_recv() {
            reconcile_in_flight = false;
            reconcile_window = result.window;
            publish_reconcile_events(&server, &last_event_at, &result.report);
            publish_abandon_events(&server, &last_event_at, &result.abandon);
        }
        while let Ok(abandon) = sweep_rx.try_recv() {
            sweep_in_flight = false;
            publish_abandon_events(&server, &last_event_at, &abandon);
        }
        while let Ok(pass) = pr_watch_rx.try_recv() {
            pr_watch_in_flight = false;
            publish_pr_watch_pass(&server, &last_event_at, &pass);
        }
        while let Ok(pass) = metrics_import_rx.try_recv() {
            metrics_import_in_flight = false;
            publish_metrics_import_pass(&server, &last_event_at, &pass);
        }
        while let Ok(pass) = security_rx.try_recv() {
            security_in_flight = false;
            publish_security_pass(&server, &last_event_at, pass);
        }
        while let Ok(report) = wait_watch_rx.try_recv() {
            wait_watch_in_flight = false;
            publish_wait_watch_pass(&server, &last_event_at, &report);
        }
        let now = Instant::now();
        let has_subscribers = server.subscriber_count() > 0;
        if should_start_reconcile(has_subscribers, reconcile_in_flight, now, next_reconcile_at) {
            reconcile_in_flight = true;
            next_reconcile_at = now + Duration::from_secs(RECONCILE_INTERVAL_SECONDS);
            start_reconcile_worker(
                config.state_dir.clone(),
                reconcile_window.clone(),
                reconcile_tx.clone(),
            );
        }
        if should_start_sweep(sweep_in_flight, now, next_sweep_at) {
            sweep_in_flight = true;
            next_sweep_at = now + Duration::from_secs(RECONCILE_INTERVAL_SECONDS);
            start_sweep_worker(config.mode, config.state_dir.clone(), sweep_tx.clone());
        }
        if should_start_pr_watch(pr_watch_in_flight, now, next_pr_watch_at) {
            pr_watch_in_flight = true;
            next_pr_watch_at = now + Duration::from_secs(PR_WATCH_INTERVAL_SECONDS);
            start_pr_watch_worker(
                config.global_dir.clone(),
                config.state_dir.clone(),
                repos.clone(),
                pr_watch_tx.clone(),
            );
        }
        if should_start_metrics_import(metrics_import_in_flight, now, next_metrics_import_at) {
            metrics_import_in_flight = true;
            next_metrics_import_at =
                now + Duration::from_secs(crate::metrics::import_schedule::CHECK_INTERVAL_SECS);
            start_metrics_import_worker(
                config.global_dir.clone(),
                config.state_dir.clone(),
                repos.clone(),
                metrics_import_tx.clone(),
            );
        }
        if should_start_security(security_in_flight, now, next_security_at) {
            security_in_flight = true;
            next_security_at =
                now + Duration::from_secs(crate::security::schedule::CHECK_INTERVAL_SECS);
            start_security_worker(
                config.global_dir.clone(),
                config.state_dir.clone(),
                repos.clone(),
                security_tx.clone(),
            );
        }
        if !wait_watch_in_flight && now >= next_wait_watch_at {
            wait_watch_in_flight = true;
            next_wait_watch_at = now + WAIT_WATCH_INTERVAL;
            let (global_dir, state_dir) = (config.global_dir.clone(), config.state_dir.clone());
            start_wait_watch_worker(
                move || crate::relay::waits::daemon_pass(&global_dir, &state_dir, Utc::now()),
                wait_watch_tx.clone(),
            );
        }
        // Note: we deliberately do NOT push `next_reconcile_at` forward while
        // idle. Doing so would force a freshly-attached subscriber to wait up
        // to a full interval before its first reconcile fires, even though
        // state may have drifted during the idle window. Leaving the deadline
        // stale means the next `should_start_reconcile` call after subscribe
        // sees `now >= next_reconcile_at` immediately. The GitHub-quota
        // savings still hold because `should_start_reconcile` gates on
        // `has_subscribers`.

        if now >= next_ship_state_scan_at {
            next_ship_state_scan_at = now + SHIP_STATE_SCAN_INTERVAL;
            let current_states = ship_state_map(&ship_dir);
            for event in ship_state_delta_events(&previous_states, &current_states) {
                let timestamp = daemon_timestamp();
                if let Ok(mut last_event_at) = last_event_at.lock() {
                    *last_event_at = Some(timestamp);
                }
                server.broadcast_event(event);
            }
            previous_states = current_states;
        }
        thread::sleep(Duration::from_millis(100));
    }

    unregister_webhooks(&registration);
    tunnel_runtime.stop();
    server
        .stop()
        .map_err(|error| DaemonRunError::Protocol(error.to_string()))?;
    Ok(())
}

#[cfg(unix)]
fn update_canary_runtime_health(
    result: Result<crate::parallel_proof_canary_job_adapter::DaemonCanaryTickReport, String>,
    capabilities: &mut Vec<String>,
    diagnostic: &mut Option<String>,
) {
    match result {
        Ok(report) if report.ran => {
            *diagnostic = report
                .warning
                .map(|warning| format!("parallel_proof_canary_job warning: {warning}"));
            *capabilities = vec![
                crate::parallel_proof_canary_job_adapter::DAEMON_CANARY_JOB_CAPABILITY.to_owned(),
            ];
        }
        Ok(_) => {}
        Err(error) => {
            *diagnostic = Some(format!("parallel_proof_canary_job: {error}"));
            capabilities.clear();
        }
    }
}

#[cfg(unix)]
struct RegistrationState {
    registrar: Mutex<Registrar>,
    // Status must never wait behind synchronous GitHub webhook I/O. Publish a
    // separate snapshot and refresh it only after registrar mutations finish.
    published_repos: Mutex<Vec<String>>,
    // Registration is retried on every tunnel/reconcile pass, and a standing
    // 403 would otherwise write the same line to the daemon log each time.
    error_log: Mutex<RegistrationErrorLog>,
}

#[cfg(unix)]
impl RegistrationState {
    fn new(registrar: Registrar) -> Self {
        let published_repos = registrar.all().keys().cloned().collect();
        Self {
            registrar: Mutex::new(registrar),
            published_repos: Mutex::new(published_repos),
            error_log: Mutex::new(RegistrationErrorLog::default()),
        }
    }

    fn published_repos(&self) -> Vec<String> {
        self.published_repos
            .lock()
            .map_or_else(|_| Vec::new(), |repos| repos.clone())
    }

    fn publish(&self, repos: Vec<String>) {
        if let Ok(mut published) = self.published_repos.lock() {
            *published = repos;
        }
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)] // Independent snapshots avoid status blocking on live I/O.
fn daemon_status_provider(
    registration: Arc<RegistrationState>,
    configured_repos: Vec<String>,
    registration_error: Arc<Mutex<Option<String>>>,
    execution_error: Arc<Mutex<Option<String>>>,
    last_event_at: Arc<Mutex<Option<f64>>>,
    tunnel_snapshot: Arc<Mutex<TunnelSnapshot>>,
    tunnel_ingress: crate::tunnel::IngressReport,
    capabilities: Arc<Mutex<Vec<String>>>,
) -> impl Fn() -> IpcState + Send + Sync + 'static {
    move || {
        let tunnel = tunnel_snapshot
            .lock()
            .map_or_else(|_| TunnelSnapshot::inactive(), |guard| guard.clone());
        IpcState {
            tunnel_backend: tunnel.backend,
            tunnel_url: tunnel.url,
            tunnel_verified_at: tunnel.verified_at,
            tunnel_public_ingress: tunnel_ingress.lock().ok().and_then(|guard| {
                guard
                    .as_ref()
                    .map(crate::tunnel_ingress::IngressStatus::to_json)
            }),
            subscribers: 0,
            last_event_at: last_event_at.lock().ok().and_then(|guard| *guard),
            registered_repos: registration.published_repos(),
            configured_repos: configured_repos.clone(),
            capabilities: capabilities
                .lock()
                .map_or_else(|_| Vec::new(), |guard| guard.clone()),
            rate_limit: None,
            last_error: registration_error
                .lock()
                .ok()
                .and_then(|guard| guard.clone())
                .or_else(|| execution_error.lock().ok().and_then(|guard| guard.clone())),
        }
    }
}

#[cfg(unix)]
fn drain_webhook_events(
    webhook_rx: &mpsc::Receiver<Value>,
    server: &IpcServer,
    last_event_at: &Arc<Mutex<Option<f64>>>,
    archive_confirmer: &mut ArchiveConfirmer,
    previous_states: &mut BTreeMap<(String, u64), ShipState>,
) {
    while let Ok(event) = webhook_rx.try_recv() {
        archive_confirmer.observe(&event);
        publish_daemon_event(server, last_event_at, event);
    }
    for archived_event in archive_confirmer.drain(previous_states) {
        publish_daemon_event(server, last_event_at, archived_event);
    }
}

#[cfg(unix)]
fn publish_daemon_event(server: &IpcServer, last_event_at: &Arc<Mutex<Option<f64>>>, event: Value) {
    let timestamp = daemon_timestamp();
    if let Ok(mut last_event_at) = last_event_at.lock() {
        *last_event_at = Some(timestamp);
    }
    server.broadcast_event(event);
}

/// Read a pull request's state now, with the token of the repository it is in,
/// whatever checkout the daemon was started from.
#[cfg(unix)]
fn pull_request_lifecycle_reader(
    mode: RuntimeMode,
    cwd: PathBuf,
) -> impl FnMut(&str, u64) -> crate::ship_liveness::PrLifecycle + Send + 'static {
    move |repo, pr| {
        let client = crate::gh::GhClient::from_cwd(mode, &cwd)
            .ok()
            .and_then(|client| client.with_repo_override(repo).ok());
        // Without a client the read would use whatever `gh` login is around.
        let state = client
            .and_then(|client| crate::gh::pr_lifecycle_state(Some(&client), repo, pr, &cwd, None));
        crate::ship_liveness::PrLifecycle::from_gh_state(state.as_deref())
    }
}

#[cfg(unix)]
fn sync_tunnel_registration(
    tunnel_runtime: &TunnelRuntime,
    registration: &Arc<RegistrationState>,
    registration_error: &Arc<Mutex<Option<String>>>,
    repos: &[String],
    registration_sync: &mut RegistrationSyncState,
    now: Instant,
) {
    let current_registration_url = tunnel_runtime.registration_url();
    if let (Some(url), Some(secret)) = (
        current_registration_url.as_deref(),
        tunnel_runtime.webhook_secret.as_deref(),
    ) {
        if !registration_sync.should_attempt(url, now) {
            return;
        }
        if register_webhooks(registration, registration_error, repos, url, secret) {
            registration_sync.record_success(url, now);
        } else {
            registration_sync.record_failure(url, now);
        }
    } else if let Ok(mut status_error) = registration_error.lock() {
        *status_error = None;
    }
}

#[cfg(unix)]
#[derive(Debug, Default)]
struct RegistrationSyncState {
    registered_url: Option<String>,
    failed_url: Option<String>,
    next_retry_at: Option<Instant>,
    /// When the currently-believed-good registration must be re-checked.
    ///
    /// Without this, one success suppresses every later comparison for the
    /// lifetime of the process, which is precisely how a registration goes on
    /// being "known good" long after it stopped being good.
    reverify_at: Option<Instant>,
}

#[cfg(unix)]
impl RegistrationSyncState {
    fn should_attempt(&self, url: &str, now: Instant) -> bool {
        if self.registered_url.as_deref() == Some(url) {
            // Believed good — but belief expires. Re-assert on a schedule so
            // remote drift cannot hide behind a stale local success.
            return self.reverify_at.is_some_and(|due| now >= due);
        }
        if self.failed_url.as_deref() == Some(url)
            && self.next_retry_at.is_some_and(|retry_at| now < retry_at)
        {
            return false;
        }
        true
    }

    fn record_success(&mut self, url: &str, now: Instant) {
        self.registered_url = Some(url.to_owned());
        self.failed_url = None;
        self.next_retry_at = None;
        self.reverify_at = Some(now + WEBHOOK_REVERIFY_INTERVAL);
    }

    fn record_failure(&mut self, url: &str, now: Instant) {
        self.failed_url = Some(url.to_owned());
        self.next_retry_at = Some(now + WEBHOOK_REGISTRATION_RETRY_INTERVAL);
        // A failed attempt invalidates any prior belief about this URL.
        self.registered_url = None;
        self.reverify_at = None;
    }
}

#[cfg(unix)]
fn should_start_reconcile(
    has_subscribers: bool,
    reconcile_in_flight: bool,
    now: Instant,
    next_reconcile_at: Instant,
) -> bool {
    has_subscribers && !reconcile_in_flight && now >= next_reconcile_at
}

/// The local orphan sweep must NOT wait for a subscriber.
///
/// `should_start_reconcile` gates on `has_subscribers` to conserve GitHub
/// quota, which is correct for the reconcile pass because it fetches pull
/// request state. `sweep_orphaned_ship_states` makes no network call at all —
/// it reads a local `ShipStateStore` and a local liveness context — so the
/// quota rationale does not apply to it. Sharing the reconcile gate suppressed
/// a free, purely local housekeeping pass whenever nobody happened to be
/// subscribed, which is the ordinary state: `shipyard watch` reads the state
/// file directly and never subscribes, so a stranded watcher does not keep the
/// sweep alive. Orphaned ship-states therefore accumulated without bound (54 of
/// 95 observed on one host) and could never self-clear.
#[cfg(unix)]
fn should_start_sweep(sweep_in_flight: bool, now: Instant, next_sweep_at: Instant) -> bool {
    !sweep_in_flight && now >= next_sweep_at
}

#[cfg(unix)]
fn start_sweep_worker(mode: RuntimeMode, state_dir: PathBuf, sender: mpsc::Sender<AbandonReport>) {
    thread::spawn(move || {
        // Purely local: no GitHub, no HTTP. Config is reloaded each pass so
        // toggling `[ship_state] auto_resume` takes effect without a daemon
        // restart; a load failure or the disabled default both yield an empty
        // report (no queue opened, nothing mutated).
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let report = match LoadedConfig::load_from_cwd(mode, &cwd) {
            Ok(config) => sweep_orphaned_ship_states(&state_dir, &config, Utc::now()),
            Err(_) => AbandonReport::default(),
        };
        let _ = sender.send(report);
    });
}

/// PR watch runs every 15 minutes.
#[cfg(unix)]
const PR_WATCH_INTERVAL_SECONDS: u64 = 15 * 60;

/// The first PR-watch pass waits one full interval: a restarted daemon must
/// not add a burst of GitHub reads to its own start-up, and a pass that is
/// disabled by config costs nothing either way.
#[cfg(unix)]
fn initial_pr_watch_delay() -> Duration {
    Duration::from_secs(PR_WATCH_INTERVAL_SECONDS)
}

/// Never overlap a pass with itself; never run before the deadline. The pass
/// itself decides whether `[pr_watch] enabled` is on, re-reading config each
/// time so a toggle needs no restart.
#[cfg(unix)]
fn should_start_pr_watch(in_flight: bool, now: Instant, next_at: Instant) -> bool {
    !in_flight && now >= next_at
}

#[cfg(unix)]
fn start_pr_watch_worker(
    global_dir: PathBuf,
    state_dir: PathBuf,
    repos: Vec<String>,
    sender: mpsc::Sender<crate::pr_watch::scan::DaemonPass>,
) {
    thread::spawn(move || {
        let pass = crate::pr_watch::scan::daemon_pass(&global_dir, &state_dir, &repos, Utc::now());
        let _ = sender.send(pass);
    });
}

#[cfg(unix)]
fn publish_pr_watch_pass(
    server: &IpcServer,
    last_event_at: &Arc<Mutex<Option<f64>>>,
    pass: &crate::pr_watch::scan::DaemonPass,
) {
    if !pass.enabled && pass.errors.is_empty() {
        return;
    }
    if let Ok(mut last_event_at) = last_event_at.lock() {
        *last_event_at = Some(daemon_timestamp());
    }
    server.broadcast_event(serde_json::json!({
        "kind": "pr_watch_pass",
        "payload": pass,
    }));
}

/// Open waits (`shipyard wait-for`) are checked this often. A pass with no
/// open wait reads nothing from GitHub.
#[cfg(unix)]
const WAIT_WATCH_INTERVAL: Duration = Duration::from_mins(2);

/// Run one pass on its own thread. A pass that panics reports that, because
/// the daemon starts the next one only after a report.
#[cfg(unix)]
fn start_wait_watch_worker(
    pass: impl FnOnce() -> crate::relay::waits::WatchReport + Send + 'static,
    sender: mpsc::Sender<crate::relay::waits::WatchReport>,
) {
    thread::spawn(move || {
        let report =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(pass)).unwrap_or_else(|_| {
                crate::relay::waits::WatchReport {
                    errors: vec![
                        "the wait check panicked; the daemon's stderr says where".to_owned(),
                    ],
                    ..crate::relay::waits::WatchReport::default()
                }
            });
        let _ = sender.send(report);
    });
}

/// Broadcast a pass that sent something or failed; a quiet one is only the
/// heartbeat file.
#[cfg(unix)]
fn publish_wait_watch_pass(
    server: &IpcServer,
    last_event_at: &Arc<Mutex<Option<f64>>>,
    report: &crate::relay::waits::WatchReport,
) {
    if report.log.is_empty() && report.errors.is_empty() {
        return;
    }
    if let Ok(mut last_event_at) = last_event_at.lock() {
        *last_event_at = Some(daemon_timestamp());
    }
    server.broadcast_event(serde_json::json!({
        "kind": "wait_watch_pass",
        "payload": report,
    }));
}

/// The first metrics-import check waits one check interval, for the same
/// reason as PR watch: a restarting daemon adds no GitHub reads to its own
/// start-up.
#[cfg(unix)]
fn initial_metrics_import_delay() -> Duration {
    Duration::from_secs(crate::metrics::import_schedule::CHECK_INTERVAL_SECS)
}

/// Never overlap an import pass with itself; never check before the deadline.
/// The pass decides whether `[metrics.import] enabled` is on and whether each
/// repository is due, re-reading config each time.
#[cfg(unix)]
fn should_start_metrics_import(in_flight: bool, now: Instant, next_at: Instant) -> bool {
    !in_flight && now >= next_at
}

#[cfg(unix)]
fn start_metrics_import_worker(
    global_dir: PathBuf,
    state_dir: PathBuf,
    repos: Vec<String>,
    sender: mpsc::Sender<crate::metrics::import_schedule::ImportPass>,
) {
    thread::spawn(move || {
        let pass = crate::metrics::import_schedule::daemon_pass(
            &global_dir,
            &state_dir,
            &repos,
            Utc::now(),
        );
        let _ = sender.send(pass);
    });
}

#[cfg(unix)]
fn publish_metrics_import_pass(
    server: &IpcServer,
    last_event_at: &Arc<Mutex<Option<f64>>>,
    pass: &crate::metrics::import_schedule::ImportPass,
) {
    if !pass.did_work() {
        return;
    }
    if let Ok(mut last_event_at) = last_event_at.lock() {
        *last_event_at = Some(daemon_timestamp());
    }
    server.broadcast_event(serde_json::json!({
        "kind": "metrics_import_pass",
        "payload": pass,
    }));
}

/// Like the metrics import, the first check waits one check interval.
#[cfg(unix)]
fn initial_security_delay() -> Duration {
    Duration::from_secs(crate::security::schedule::CHECK_INTERVAL_SECS)
}

#[cfg(unix)]
fn should_start_security(in_flight: bool, now: Instant, next_at: Instant) -> bool {
    !in_flight && now >= next_at
}

/// `[security.delivery]` is re-read each pass and is off by default.
#[cfg(unix)]
fn start_security_worker(
    global_dir: PathBuf,
    state_dir: PathBuf,
    repos: Vec<String>,
    sender: mpsc::Sender<crate::security::schedule::GatherPass>,
) {
    thread::spawn(move || {
        let pass =
            crate::security::schedule::daemon_pass(&global_dir, &state_dir, &repos, Utc::now());
        let _ = sender.send(pass);
    });
}

/// Subscribers learn only that a pass ran, never what it found.
#[cfg(unix)]
fn publish_security_pass(
    server: &IpcServer,
    last_event_at: &Arc<Mutex<Option<f64>>>,
    pass: crate::security::schedule::GatherPass,
) {
    let Some(event) = security_event(pass) else {
        return;
    };
    if let Ok(mut last_event_at) = last_event_at.lock() {
        *last_event_at = Some(daemon_timestamp());
    }
    server.broadcast_event(event);
}

/// Nothing for a pass that did nothing.
#[cfg(unix)]
fn security_event(pass: crate::security::schedule::GatherPass) -> Option<serde_json::Value> {
    (pass != crate::security::schedule::GatherPass::default())
        .then(|| serde_json::json!({"kind": "security_gather_pass", "payload": pass}))
}

#[cfg(unix)]
struct ReconcileWorkerResult {
    report: ReconcileReport,
    window: ReconcileWindow,
    abandon: AbandonReport,
}

#[cfg(unix)]
fn start_reconcile_worker(
    state_dir: PathBuf,
    mut window: ReconcileWindow,
    sender: mpsc::Sender<ReconcileWorkerResult>,
) {
    thread::spawn(move || {
        let report = reconcile_active_ship_states(&state_dir, &mut window);
        // Opt-in orphan-abandon sweep, same cadence as reconcile. Config is
        // reloaded each pass so toggling `[ship_state] auto_resume` takes effect
        // without a daemon restart; a load failure or the disabled default both
        // yield an empty report (no queue opened, nothing mutated). The load is
        // scoped to the daemon's own runtime mode so an isolated daemon reads
        // its own config, not the Shipyard-mode overlay.
        // The sweep now runs on its own ungated cadence (see `should_start_sweep`),
        // so it is deliberately NOT performed here: doing both would double-run it
        // whenever a subscriber is attached.
        let abandon = AbandonReport::default();
        let _ = sender.send(ReconcileWorkerResult {
            report,
            window,
            abandon,
        });
    });
}

#[cfg(unix)]
fn publish_reconcile_events(
    server: &IpcServer,
    last_event_at: &Arc<Mutex<Option<f64>>>,
    report: &ReconcileReport,
) {
    for transition in &report.transitions {
        let timestamp = daemon_timestamp();
        if let Ok(mut last_event_at) = last_event_at.lock() {
            *last_event_at = Some(timestamp);
        }
        server.broadcast_event(reconcile_healed_event(transition));
    }
}

#[cfg(unix)]
fn publish_abandon_events(
    server: &IpcServer,
    last_event_at: &Arc<Mutex<Option<f64>>>,
    report: &AbandonReport,
) {
    for entry in &report.abandoned {
        let timestamp = daemon_timestamp();
        if let Ok(mut last_event_at) = last_event_at.lock() {
            *last_event_at = Some(timestamp);
        }
        server.broadcast_event(ship_state_abandoned_event(entry));
    }
}

#[cfg(unix)]
fn ship_state_abandoned_event(entry: &AbandonedShipState) -> Value {
    serde_json::json!({
        "kind": "ship_state_abandoned",
        "payload": {
            "pr": entry.pr,
            "repo": entry.repo,
            "evidence": entry.evidence,
            "stalled_minutes": entry.stalled_minutes,
        }
    })
}

#[cfg(unix)]
fn reconcile_healed_event(transition: &ReconcileTransition) -> Value {
    serde_json::json!({
        "kind": "reconcile_healed",
        "payload": {
            "pr": transition.pr,
            "repo": transition.repo,
            "target": transition.target,
            "from_status": transition.from_status,
            "to_status": transition.to_status,
        }
    })
}

#[cfg(unix)]
fn initial_reconcile_delay() -> Duration {
    if cfg!(test) {
        Duration::from_secs(RECONCILE_INTERVAL_SECONDS)
    } else {
        Duration::ZERO
    }
}

/// The first sweep must NOT fire at daemon start.
///
/// `initial_reconcile_delay` is ZERO in production, which is safe for reconcile
/// because reconcile only heals state — it never abandons. The sweep does
/// abandon, and at daemon start every foreground job looks stale for a reason
/// that has nothing to do with the job: the machine was off. Abandoning there
/// removes the state from `list_in_flight`, which drops it from
/// `protected_request_job_ids`, which makes the envelope that queue-absent
/// recovery would have replayed collectable. A sweep at zero delay can
/// therefore destroy the precondition of the recovery path it is supposed to
/// support, and a reboot is exactly when both are most needed.
///
/// So the first sweep waits a full interval, giving the execution supervisor
/// its ticks and reconcile its first pass before anything is judged abandoned.
#[cfg(unix)]
fn initial_sweep_delay() -> Duration {
    Duration::from_secs(RECONCILE_INTERVAL_SECONDS)
}

/// Non-Unix builds do not expose the daemon IPC runtime yet.
#[cfg(not(unix))]
pub fn run_blocking(config: DaemonRunConfig) -> Result<(), DaemonRunError> {
    drop(config);
    Err(DaemonRunError::Protocol(
        "daemon runtime is only supported on Unix platforms".to_owned(),
    ))
}

/// Spawn the daemon as a detached child process and verify the IPC socket
/// becomes reachable before reporting success.
pub fn spawn_detached(request: &SpawnRequest) -> Result<u32, DaemonSpawnFailedError> {
    let (daemon_dir, temp_dir) = prepare_daemon_dirs(&request.state_dir)?;

    if read_daemon_status(&request.state_dir).is_some() {
        return Ok(read_pid_file(&daemon_dir.join("daemon.pid")).unwrap_or(0));
    }
    if let Some(pid) = read_pid_file(&daemon_dir.join("daemon.pid"))
        && pid > 0
        && pid_alive(pid)
    {
        if !process_looks_like_shipyard_daemon(pid) {
            return Err(DaemonSpawnFailedError(format!(
                "refusing to replace live process {pid}: daemon identity could not be confirmed"
            )));
        }
        if !terminate_daemon_pid(pid, Duration::from_secs(3)) {
            return Err(DaemonSpawnFailedError(format!(
                "refusing to replace daemon process {pid}: termination could not be confirmed"
            )));
        }
    }
    cleanup_stale_runtime_files(&daemon_dir).map_err(|error| io_spawn_error(&error))?;

    // A daemon spawned here inherits this process's macOS privacy
    // "responsible process". When the launchd launcher is installed, launchd
    // starts it instead so the daemon's privacy identity is the stable
    // launcher path rather than whatever invoked this refresh.
    #[cfg(target_os = "macos")]
    if let Some(launcher) = crate::daemon_launcher::active_launcher(&request.state_dir) {
        match crate::daemon_launcher::start_via_launchd(request, &launcher) {
            Ok(()) => {
                return wait_for_daemon_ready(request, 0, LAUNCHD_READY_TIMEOUT);
            }
            Err(error) => {
                let _ = crate::writer_domain_lease::write_stderr(format_args!(
                    "shipyard daemon: launchd launcher unavailable ({error}); spawning directly, so the daemon inherits this process's privacy identity"
                ));
            }
        }
    }

    let mut command = prepare_daemon_child(request, &daemon_dir, &temp_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        command.process_group(0);
    }

    let child = command.spawn().map_err(|error| io_spawn_error(&error))?;
    let fallback_pid = child.id();
    drop(child);

    wait_for_daemon_ready(request, fallback_pid, Duration::from_secs(3))
}

/// How long a launchd-started daemon may take to publish its status. Longer
/// than a direct spawn because launchd first starts the launcher process.
#[cfg(target_os = "macos")]
const LAUNCHD_READY_TIMEOUT: Duration = Duration::from_secs(15);

/// Build the `daemon run` child command for `request`: log rotation, the
/// protected stdio fence, the unattended PATH, and a private TMPDIR. Shared by
/// the direct spawn and the launchd launcher, so both produce the identical
/// argv that fleet-update evidence compares against.
pub fn prepare_daemon_child(
    request: &SpawnRequest,
    daemon_dir: &Path,
    temp_dir: &Path,
) -> Result<Command, DaemonSpawnFailedError> {
    let log_path = daemon_dir.join("daemon.log");
    let retention_config = request.global_dir_override.clone().map_or_else(
        || LoadedConfig::load_machine_global(request.mode),
        LoadedConfig::load_machine_global_from_dir,
    );
    let retention_policy = retention_config.map_or_else(
        |_| crate::log_retention::LogRetentionPolicy::default(),
        |config| crate::log_retention::LogRetentionPolicy::from_config(&config),
    );
    crate::log_retention::rotate_if_oversize(&log_path, retention_policy)
        .map_err(|error| io_spawn_error(&error))?;
    let writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&log_path)
        .map_err(|error| io_spawn_error(&error))?;
    let stdout = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|error| io_spawn_error(&error))?;
    drop(writer_domain);
    let stderr = stdout.try_clone().map_err(|error| io_spawn_error(&error))?;

    let mut command = Command::new(&request.binary);
    command.env("PATH", crate::paths::unattended_tool_path());
    command.env("TMPDIR", temp_dir);
    command.args(daemon_run_arguments(request));
    command.env(
        crate::writer_domain_lease::PROTECTED_STDIO_PATH_ENV,
        &log_path,
    );
    command.stdin(Stdio::null());
    command.stdout(Stdio::from(stdout));
    command.stderr(Stdio::from(stderr));
    Ok(command)
}

/// The arguments after the binary for a `daemon run` child of `request`.
#[must_use]
pub fn daemon_run_arguments(request: &SpawnRequest) -> Vec<std::ffi::OsString> {
    let mut arguments: Vec<std::ffi::OsString> =
        vec!["--mode".into(), request.mode.as_str().into()];
    if let Some(global_dir) = &request.global_dir_override {
        arguments.push("--global-dir".into());
        arguments.push(global_dir.into());
    }
    if let Some(state_dir) = &request.state_dir_override {
        arguments.push("--state-dir".into());
        arguments.push(state_dir.into());
    }
    arguments.push("daemon".into());
    arguments.push("run".into());
    for repo in normalize_repos(request.repos.clone()) {
        arguments.push("--repo".into());
        arguments.push(repo.into());
    }
    arguments
}

/// Prepare the daemon directory and its private temporary directory, returning
/// both. Shared by the direct spawn and the launchd launcher.
pub fn prepare_daemon_dirs(state_dir: &Path) -> Result<(PathBuf, PathBuf), DaemonSpawnFailedError> {
    let daemon_dir = state_dir.join("daemon");
    crate::writer_domain_lease::ensure_protected_dir_all(&daemon_dir)
        .map_err(|error| io_spawn_error(&error))?;
    let temp_dir = prepare_daemon_temp_dir(&daemon_dir).map_err(|error| io_spawn_error(&error))?;
    Ok((daemon_dir, temp_dir))
}

fn wait_for_daemon_ready(
    request: &SpawnRequest,
    fallback_pid: u32,
    timeout: Duration,
) -> Result<u32, DaemonSpawnFailedError> {
    let daemon_dir = request.state_dir.join("daemon");
    let log_path = daemon_dir.join("daemon.log");
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if read_daemon_status(&request.state_dir).is_some() {
            let pid = read_pid_file(&daemon_dir.join("daemon.pid")).unwrap_or(fallback_pid);
            thread::sleep(Duration::from_millis(300));
            if pid > 0 && !pid_alive(pid) {
                return Err(DaemonSpawnFailedError(format!(
                    "daemon exited immediately after spawn (pid {pid}). Tail of {}:\n{}",
                    log_path.display(),
                    read_log_tail(&log_path)
                )));
            }
            if read_daemon_status(&request.state_dir).is_some() {
                return Ok(pid);
            }
        }
        thread::sleep(Duration::from_millis(50));
    }

    Err(DaemonSpawnFailedError(format!(
        "daemon exited immediately after spawn. Tail of {}:\n{}",
        log_path.display(),
        read_log_tail(&log_path)
    )))
}

fn prepare_daemon_temp_dir(daemon_dir: &Path) -> io::Result<PathBuf> {
    let temp_dir = daemon_dir.join("tmp");
    crate::writer_domain_lease::ensure_protected_dir_all(&temp_dir)?;
    let metadata = fs::symlink_metadata(&temp_dir)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "daemon temporary path must be a real directory: {}",
                temp_dir.display()
            ),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(&temp_dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(temp_dir)
}

/// Best-effort daemon shutdown via IPC stop request.
#[must_use]
pub fn stop_running(state_dir: &Path) -> bool {
    stop_running_outcome(state_dir) == DaemonStopOutcome::Stopped
}

/// Shutdown distinguishes observed absence from unconfirmed process liveness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DaemonStopOutcome {
    Absent,
    Stopped,
    Unconfirmed,
}

pub(crate) fn stop_running_outcome(state_dir: &Path) -> DaemonStopOutcome {
    stop_running_with_status(state_dir, |path| read_daemon_status(path).is_some())
}

/// Explain the evidence that requires an operator to resolve an ambiguous
/// shutdown before retrying a replacement.
pub(crate) fn describe_unconfirmed_shutdown(state_dir: &Path) -> String {
    let pid_path = state_dir.join("daemon").join("daemon.pid");
    let evidence = match fs::read_to_string(&pid_path) {
        Ok(contents) if contents.trim().is_empty() => "empty or invalid PID".to_owned(),
        Ok(contents) => format!("PID {}", contents.trim()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => "missing PID".to_owned(),
        Err(error) => format!("unreadable PID ({error})"),
    };
    format!(
        "daemon shutdown is unconfirmed for {} ({evidence}); confirm that no Shipyard daemon is running for this state directory, remove only that exact file, then retry `shipyard daemon refresh`",
        pid_path.display()
    )
}

fn stop_running_with_status(
    state_dir: &Path,
    mut status_available: impl FnMut(&Path) -> bool,
) -> DaemonStopOutcome {
    let daemon_dir = state_dir.join("daemon");
    let socket_path = daemon_dir.join("daemon.sock");
    let pid_path = daemon_dir.join("daemon.pid");
    let was_running = status_available(state_dir);
    #[cfg(unix)]
    let pid = read_pid_file(&pid_path).filter(|pid| *pid > 0);
    #[cfg(unix)]
    let owned_pid = pid.is_some_and(|pid| {
        pid == std::process::id() || (pid_alive(pid) && process_looks_like_shipyard_daemon(pid))
    });

    #[cfg(unix)]
    let pid_was_reused = pid.is_some_and(|pid| {
        pid_alive(pid)
            && !process_looks_like_shipyard_daemon(pid)
            && process_started_after_pid_file(pid, &pid_path)
    });
    #[cfg(not(unix))]
    let pid_was_reused = false;
    let stop_attempt =
        (!pid_was_reused && socket_path.exists()).then(|| send_stop_request(&socket_path));
    let stop_requested = matches!(stop_attempt, Some(Ok(())));
    let endpoint_unreachable = matches!(stop_attempt, Some(Err(ref error))
        if matches!(error.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound))
        || stop_attempt.is_none();
    #[cfg(unix)]
    let invalid_pid_is_stale = pid.is_none()
        && pid_path.exists()
        && endpoint_unreachable
        && pid_file_is_older_than(&pid_path, INVALID_PID_RECOVERY_AGE);

    #[cfg(unix)]
    if pid_was_reused || invalid_pid_is_stale {
        // A live process that started after the pid file was written cannot be
        // the daemon that created it. Likewise, an invalid file left behind by
        // a crash is recoverable once it has aged beyond the write window and
        // no IPC endpoint answers. Neither case authorizes signaling a process.
        let _ = cleanup_stale_runtime_files(&daemon_dir);
        return DaemonStopOutcome::Absent;
    }

    // Status is an observation, not proof of absence. A reachable IPC endpoint
    // still needs its shutdown observed when the initial status request failed.
    if was_running || stop_requested {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !status_available(state_dir) && !socket_path.exists() {
                #[cfg(unix)]
                if pid == Some(std::process::id()) {
                    // The in-process daemon's guard is dropped only after its
                    // runtime returns. Do not manufacture that exit evidence.
                    if !pid_path.exists() {
                        return DaemonStopOutcome::Stopped;
                    }
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
                #[cfg(unix)]
                if !owned_pid {
                    // Socket disappearance or an unrelated PID exit cannot
                    // prove termination of the daemon that owned this endpoint.
                    return DaemonStopOutcome::Unconfirmed;
                }
                #[cfg(unix)]
                if pid.is_some_and(pid_alive) {
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
                #[cfg(unix)]
                if pid_path.exists() && read_pid_file(&pid_path) != pid {
                    return DaemonStopOutcome::Unconfirmed;
                }
                let _ = remove_protected_file(&pid_path);
                return DaemonStopOutcome::Stopped;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    #[cfg(unix)]
    if let Some(pid) = pid.filter(|pid| *pid > 0 && *pid != std::process::id())
        && pid_alive(pid)
        && process_looks_like_shipyard_daemon(pid)
        && !pid_was_reused
    {
        let stopped = terminate_daemon_pid(pid, Duration::from_secs(3));
        if stopped {
            if pid_path.exists() && read_pid_file(&pid_path) != Some(pid) {
                return DaemonStopOutcome::Unconfirmed;
            }
            let _ = cleanup_stale_runtime_files(&daemon_dir);
        }
        return if stopped {
            DaemonStopOutcome::Stopped
        } else {
            DaemonStopOutcome::Unconfirmed
        };
    }

    // Preserve uncertain ownership; a refused endpoint with absent/dead PID
    // is ordinary crash residue and remains recoverable.
    #[cfg(unix)]
    if (pid.is_none() && (pid_path.exists() || pid_path.is_symlink()))
        || pid.is_some_and(pid_alive)
        || read_pid_file(&pid_path).filter(|pid| *pid > 0) != pid
    {
        return DaemonStopOutcome::Unconfirmed;
    }
    if socket_path.exists() || socket_path.is_symlink() {
        if was_running || stop_requested || !endpoint_unreachable {
            return DaemonStopOutcome::Unconfirmed;
        }
        let _ = cleanup_stale_runtime_files(&daemon_dir);
    } else if pid_path.exists() {
        let _ = cleanup_stale_runtime_files(&daemon_dir);
    }
    DaemonStopOutcome::Absent
}

#[cfg(unix)]
fn ship_state_values(path: &Path) -> Vec<Value> {
    let Ok(store) = ShipStateStore::new(path.to_path_buf()) else {
        return Vec::new();
    };
    store
        .list_active()
        .into_iter()
        .filter_map(|state| serde_json::to_value(state).ok())
        .collect()
}

#[cfg(unix)]
fn ship_state_map(path: &Path) -> BTreeMap<(String, u64), ShipState> {
    let Ok(store) = ShipStateStore::new(path.to_path_buf()) else {
        return BTreeMap::new();
    };
    store
        .list_active()
        .into_iter()
        .map(|state| {
            (
                (crate::evidence::canonical_repository(&state.repo), state.pr),
                state,
            )
        })
        .collect()
}

#[cfg(unix)]
fn ship_state_delta_events(
    previous: &BTreeMap<(String, u64), ShipState>,
    current: &BTreeMap<(String, u64), ShipState>,
) -> Vec<Value> {
    let mut events = Vec::new();

    for (identity, state) in current {
        let previous_state = previous.get(identity);
        for run in &state.dispatched_runs {
            if run_changed(previous_state, run) {
                events.push(workflow_run_event(state, run));
            }
        }
    }

    events
}

#[cfg(unix)]
fn run_changed(previous_state: Option<&ShipState>, run: &DispatchedRun) -> bool {
    let Some(previous_state) = previous_state else {
        return true;
    };
    let previous_run = previous_state
        .dispatched_runs
        .iter()
        .find(|candidate| candidate.target == run.target && candidate.run_id == run.run_id);
    previous_run != Some(run)
}

#[cfg(unix)]
fn workflow_run_event(state: &ShipState, run: &DispatchedRun) -> Value {
    let normalized_status = workflow_status(&run.status);
    let action = if normalized_status == "completed" {
        "completed"
    } else if normalized_status == "queued" {
        "requested"
    } else {
        "in_progress"
    };

    serde_json::json!({
        "kind": "workflow_run",
        "payload": {
            "action": action,
            "run_id": numeric_or_string(&run.run_id),
            "repo": state.repo,
            "head_branch": state.branch,
            "head_sha": state.head_sha,
            "status": normalized_status,
            "conclusion": workflow_conclusion(&run.status),
            "workflow_name": run.target,
            "html_url": Value::Null,
        }
    })
}

#[cfg(unix)]
fn workflow_status(status: &str) -> &'static str {
    match status.to_ascii_lowercase().as_str() {
        "queued" | "pending" | "requested" => "queued",
        "completed" | "pass" | "success" | "failed" | "failure" | "fail" | "cancelled"
        | "canceled" => "completed",
        _ => "in_progress",
    }
}

#[cfg(unix)]
fn workflow_conclusion(status: &str) -> Option<&'static str> {
    match status.to_ascii_lowercase().as_str() {
        "pass" | "success" => Some("success"),
        "failed" | "failure" | "fail" => Some("failure"),
        "cancelled" | "canceled" => Some("cancelled"),
        _ => None,
    }
}

#[cfg(unix)]
fn numeric_or_string(value: &str) -> Value {
    value
        .parse::<i64>()
        .map_or_else(|_| Value::from(value.to_owned()), Value::from)
}

#[cfg(unix)]
fn daemon_timestamp() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_secs_f64())
}

#[cfg(unix)]
fn daemon_tunnel_config(url_override: Option<String>) -> TunnelSnapshot {
    let url_override = url_override.filter(|url| !url.trim().is_empty());
    if let Some(url) = url_override {
        return TunnelSnapshot::development(url, daemon_timestamp());
    }

    TunnelSnapshot::inactive()
}

#[cfg(unix)]
struct TunnelRuntime {
    snapshot: Arc<Mutex<TunnelSnapshot>>,
    /// Last public-ingress self-check; empty until the first probe.
    ingress: crate::tunnel::IngressReport,
    webhook: Option<LocalWebhookListener>,
    webhook_secret: Option<String>,
    supervisor: Option<thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl TunnelRuntime {
    fn inactive(snapshot: Arc<Mutex<TunnelSnapshot>>) -> Self {
        Self {
            snapshot,
            ingress: crate::tunnel::IngressReport::default(),
            webhook: None,
            webhook_secret: None,
            supervisor: None,
        }
    }

    fn registration_url(&self) -> Option<String> {
        let snapshot = self.snapshot.lock().ok()?.clone();
        public_webhook_url_for_snapshot(&snapshot)
    }

    fn stop(self) {
        if let Some(supervisor) = self.supervisor {
            let _ = supervisor.join();
        }
        if let Some(webhook) = self.webhook {
            webhook.stop();
        }
    }
}

#[cfg(unix)]
struct LocalWebhookListener {
    port: u16,
    join: thread::JoinHandle<()>,
}

#[cfg(unix)]
impl LocalWebhookListener {
    fn stop(self) {
        let _ = self.join.join();
    }
}

#[cfg(unix)]
fn start_tunnel_runtime(
    running: &Arc<AtomicBool>,
    state_dir: &Path,
    url_override: Option<String>,
    enable_tunnel: Option<&str>,
    repos: &[String],
    event_sender: mpsc::Sender<Value>,
) -> Result<TunnelRuntime, DaemonRunError> {
    let initial = daemon_tunnel_config(url_override);
    let has_dev_override = initial.backend == "development";
    let snapshot = Arc::new(Mutex::new(initial));
    if has_dev_override || !tunnel_enabled(enable_tunnel) {
        return Ok(TunnelRuntime::inactive(snapshot));
    }

    let secret = load_or_create_webhook_secret(state_dir)?;
    let webhook =
        start_webhook_listener(running, event_sender, secret.clone(), Intake::new(repos))?;
    let ingress = crate::tunnel::IngressReport::default();
    let supervisor = spawn_tailscale_tunnel_supervisor(
        Arc::clone(running),
        Arc::clone(&snapshot),
        Arc::clone(&ingress),
        webhook.port,
    );
    Ok(TunnelRuntime {
        snapshot,
        ingress,
        webhook: Some(webhook),
        webhook_secret: Some(secret),
        supervisor: Some(supervisor),
    })
}

/// Machine-global config key that opts this host into public webhook ingress.
#[cfg(unix)]
const PUBLIC_INGRESS_CONFIG_KEY: &str = "daemon.public_ingress";

/// The effective tunnel opt-in. The public Funnel is off unless the host's
/// owner asked for it: `SHIPYARD_ENABLE_TUNNEL` wins when set (so `=0` can
/// override the config), else `[daemon] public_ingress = true` in the
/// machine-global config. A tracked project layer cannot turn it on.
#[cfg(unix)]
fn tunnel_opt_in(env: Option<String>, global: Option<&LoadedConfig>) -> Option<String> {
    env.or_else(|| {
        global
            .and_then(|config| config.get(PUBLIC_INGRESS_CONFIG_KEY))
            .and_then(toml::Value::as_bool)
            .map(|enabled| if enabled { "1" } else { "0" }.to_owned())
    })
}

#[cfg(unix)]
fn tunnel_enabled(value: Option<&str>) -> bool {
    if cfg!(test) {
        return false;
    }
    parse_tunnel_enabled(value)
}

#[cfg(unix)]
fn parse_tunnel_enabled(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

#[cfg(unix)]
const WEBHOOK_BODY_LIMIT: usize = 5 * 1024 * 1024;
#[cfg(unix)]
const WEBHOOK_HEADER_LIMIT: usize = 64 * 1024;
/// Upper bound on receiving one whole delivery. GitHub gives up after 10s.
#[cfg(unix)]
const WEBHOOK_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// The headers must have arrived this soon after the connection was accepted.
#[cfg(unix)]
const WEBHOOK_HEADER_TIMEOUT: Duration = Duration::from_secs(3);
/// Threads that read, verify and answer deliveries. A connection reaches one
/// only once its whole header block has arrived, so idle sockets and
/// trickled headers never occupy them. A body is read on the worker within
/// [`WEBHOOK_READ_TIMEOUT`], so a trickled body can hold one that long.
#[cfg(unix)]
const WEBHOOK_WORKERS: usize = 8;
/// Accepted connections still waiting for their headers or a free worker.
/// Past this the oldest is closed, so a socket flood stays bounded.
#[cfg(unix)]
const WEBHOOK_PENDING_LIMIT: usize = 64;
/// Refusal lines stop once daemon.log reaches this size; the file rotates
/// before the next daemon start (`log_retention::rotate_if_oversize`).
#[cfg(unix)]
const DAEMON_LOG_REFUSAL_CEILING: u64 = 64 * 1024 * 1024;
/// Window in which repeated refusals for the same reason fold into a count.
#[cfg(unix)]
const REFUSAL_FOLD_WINDOW: Duration = Duration::from_mins(1);
/// Longest attacker-supplied field the refusal log copies verbatim.
#[cfg(unix)]
const LOG_FIELD_LIMIT: usize = 64;

#[cfg(unix)]
fn start_webhook_listener(
    running: &Arc<AtomicBool>,
    event_sender: mpsc::Sender<Value>,
    secret: String,
    intake: Intake,
) -> Result<LocalWebhookListener, DaemonRunError> {
    // `write_stderr` waits for the shared writer-domain lease, which an
    // exclusive sandbox audit can hold for minutes; it gives up after its
    // timeout, and the failed line is counted rather than lost silently.
    let mut paused = false;
    let log = DeliveryLog::spawn(DELIVERY_LOG_CAPACITY, move |line| {
        match refusal_log_gate(stderr_file_len(), &mut paused) {
            RefusalLogGate::Write => {
                crate::writer_domain_lease::write_stderr(format_args!("{line}")).is_ok()
            }
            RefusalLogGate::Pause(notice) => {
                crate::writer_domain_lease::write_stderr(format_args!("{notice}")).is_ok()
            }
            RefusalLogGate::Skip => true,
        }
    })
    .folding_per_reason();
    start_webhook_listener_with_log(running, event_sender, secret, intake, log)
}

/// What the refusal writer does with its next line, given daemon.log's size.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum RefusalLogGate {
    Write,
    /// The log just crossed the ceiling: write this one notice instead.
    Pause(String),
    Skip,
}

/// Refusal lines are attacker-driven, so they alone may never grow daemon.log
/// past [`DAEMON_LOG_REFUSAL_CEILING`]. The live file is not renamed behind
/// the daemon (see `log_retention`); it rotates at the next start.
#[cfg(unix)]
fn refusal_log_gate(log_len: Option<u64>, paused: &mut bool) -> RefusalLogGate {
    let over = log_len.is_some_and(|len| len >= DAEMON_LOG_REFUSAL_CEILING);
    match (over, *paused) {
        (false, _) => {
            *paused = false;
            RefusalLogGate::Write
        }
        (true, false) => {
            *paused = true;
            RefusalLogGate::Pause(format!(
                "shipyard daemon: webhook refusal logging paused: daemon.log is over {DAEMON_LOG_REFUSAL_CEILING} bytes; it rotates when the daemon restarts"
            ))
        }
        (true, true) => RefusalLogGate::Skip,
    }
}

/// Size of the regular file stderr points at (daemon.log under the daemon);
/// `None` for a pipe or terminal.
#[cfg(unix)]
fn stderr_file_len() -> Option<u64> {
    let fd = std::os::fd::AsFd::as_fd(&std::io::stderr())
        .try_clone_to_owned()
        .ok()?;
    let metadata = fs::File::from(fd).metadata().ok()?;
    metadata.is_file().then_some(metadata.len())
}

#[cfg(unix)]
fn start_webhook_listener_with_log(
    running: &Arc<AtomicBool>,
    event_sender: mpsc::Sender<Value>,
    secret: String,
    intake: Intake,
    log: DeliveryLog,
) -> Result<LocalWebhookListener, DaemonRunError> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let running = Arc::clone(running);
    let shared = Arc::new(WebhookWorkerShared {
        secret,
        event_sender,
        intake,
        log: Mutex::new(log),
    });
    let join = thread::spawn(move || {
        // The accept loop only accepts and waits, without blocking, for each
        // socket's whole header block; reading the body, verifying and
        // answering happen on a bounded pool. An idle client, or one that
        // trickles its headers, therefore never holds the loop or a worker;
        // one that trickles its body holds a worker for at most
        // WEBHOOK_READ_TIMEOUT.
        let (work_tx, work_rx) = mpsc::sync_channel::<TcpStream>(WEBHOOK_WORKERS);
        let work_rx = Arc::new(Mutex::new(work_rx));
        let workers = (0..WEBHOOK_WORKERS)
            .map(|_| {
                let work_rx = Arc::clone(&work_rx);
                let shared = Arc::clone(&shared);
                thread::spawn(move || {
                    loop {
                        let job = work_rx.lock().map_or(None, |rx| rx.recv().ok());
                        let Some(stream) = job else {
                            break;
                        };
                        // The headers are already buffered; the deadlines
                        // run from here so a delivery that queued behind
                        // busy workers is not timed out unread.
                        serve_webhook_connection(stream, Instant::now(), &shared);
                    }
                })
            })
            .collect::<Vec<_>>();
        let mut pending = std::collections::VecDeque::<(TcpStream, Instant)>::new();
        let mut peeked = vec![0_u8; WEBHOOK_HEADER_LIMIT + 1];
        while running.load(Ordering::Acquire) {
            let mut progressed = false;
            let mut listener_failed = false;
            loop {
                match listener.accept() {
                    Ok((stream, _addr)) => {
                        progressed = true;
                        if stream.set_nonblocking(true).is_err() {
                            continue;
                        }
                        if pending.len() >= WEBHOOK_PENDING_LIMIT {
                            pending.pop_front();
                        }
                        pending.push_back((stream, Instant::now()));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        listener_failed = true;
                        break;
                    }
                }
            }
            if listener_failed {
                break;
            }
            let mut waiting = std::collections::VecDeque::with_capacity(pending.len());
            for (stream, accepted_at) in pending.drain(..) {
                let headers_ready = match stream.peek(&mut peeked) {
                    Ok(0) => continue,
                    // An oversized head goes on too, for the worker to refuse.
                    Ok(read) => {
                        read > WEBHOOK_HEADER_LIMIT || find_header_end(&peeked[..read]).is_some()
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
                    Err(_) => continue,
                };
                if headers_ready {
                    match work_tx.try_send(stream) {
                        Ok(()) => progressed = true,
                        Err(mpsc::TrySendError::Full(stream)) => {
                            waiting.push_back((stream, accepted_at));
                        }
                        Err(mpsc::TrySendError::Disconnected(_)) => {}
                    }
                } else if accepted_at.elapsed() >= WEBHOOK_HEADER_TIMEOUT {
                    refuse_idle_connection(stream, &shared);
                } else {
                    waiting.push_back((stream, accepted_at));
                }
            }
            pending = waiting;
            if !progressed {
                thread::sleep(Duration::from_millis(10));
            }
        }
        drop(pending);
        drop(work_tx);
        for worker in workers {
            let _ = worker.join();
        }
    });
    Ok(LocalWebhookListener { port, join })
}

/// State every webhook worker shares.
#[cfg(unix)]
struct WebhookWorkerShared {
    secret: String,
    event_sender: mpsc::Sender<Value>,
    intake: Intake,
    log: Mutex<DeliveryLog>,
}

#[cfg(unix)]
impl WebhookWorkerShared {
    fn log(&self, rejection: &WebhookRejection) {
        if let Ok(mut log) = self.log.lock() {
            log.record_folded(&rejection.fold_key(), rejection.log_line());
        }
    }
}

/// Read, verify and answer one connection that has sent at least one byte.
#[cfg(unix)]
fn serve_webhook_connection(mut stream: TcpStream, started: Instant, shared: &WebhookWorkerShared) {
    let (response, rejection) = match read_screened_webhook_request(&mut stream, started) {
        Ok(request) if ingress_probe_nonce(&request).is_some() => {
            // The daemon's own public-ingress self-check: echo the nonce,
            // log nothing.
            let nonce = ingress_probe_nonce(&request).unwrap_or_default();
            let _ = stream.set_write_timeout(Some(WEBHOOK_READ_TIMEOUT));
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{nonce}",
                nonce.len()
            );
            return;
        }
        Ok(request) => {
            let response = handle_webhook_request(
                &request,
                &shared.secret,
                &shared.event_sender,
                &shared.intake,
            );
            let rejection =
                (response.status != 200).then(|| WebhookRejection::for_request(&request, response));
            (response, rejection)
        }
        Err(rejection) => (rejection.response, Some(*rejection)),
    };
    // Answer first; the log line never delays the answer (it is queued, or
    // dropped and counted).
    answer_delivery(&mut stream, &response);
    drop(stream);
    if let Some(rejection) = rejection {
        shared.log(&rejection);
    }
}

/// Close a connection whose headers did not arrive within the deadline.
#[cfg(unix)]
fn refuse_idle_connection(mut stream: TcpStream, shared: &WebhookWorkerShared) {
    let rejection = WebhookRejection {
        response: HttpResponse::bad_request(),
        reason: format!(
            "timed out after {}ms reading the headers",
            WEBHOOK_HEADER_TIMEOUT.as_millis()
        ),
        progress: ReadProgress::default(),
    };
    // Still non-blocking: a peer that is not reading just misses the answer.
    let _ = write_http_response(&mut stream, &rejection.response);
    drop(stream);
    shared.log(&rejection);
}

#[cfg(unix)]
struct WebhookRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

#[cfg(unix)]
#[derive(Clone, Copy)]
struct HttpResponse {
    status: u16,
    body: &'static str,
}

#[cfg(unix)]
impl HttpResponse {
    const fn ok() -> Self {
        Self {
            status: 200,
            body: "ok\n",
        }
    }

    /// Signed, so GitHub sent it, but not for a repository this daemon
    /// watches. A 2xx keeps it out of the endpoint's failure count.
    const fn unwatched_repository() -> Self {
        Self {
            status: 202,
            body: "repository not watched\n",
        }
    }

    const fn bad_request() -> Self {
        Self {
            status: 400,
            body: "bad request\n",
        }
    }

    const fn unauthorized() -> Self {
        Self {
            status: 401,
            body: "bad signature\n",
        }
    }

    const fn not_found() -> Self {
        Self {
            status: 404,
            body: "not found\n",
        }
    }

    const fn method_not_allowed() -> Self {
        Self {
            status: 405,
            body: "method not allowed\n",
        }
    }
}

/// How far a delivery got before it was refused; every field lands in the log.
#[cfg(unix)]
#[derive(Debug, Default)]
struct ReadProgress {
    /// `X-GitHub-Delivery` GUID, once the headers were read.
    delivery: Option<String>,
    /// `X-GitHub-Event` kind, once the headers were read.
    event: Option<String>,
    /// Bytes read so far, headers included.
    received: usize,
    /// Header block length, once the blank line that ends it was seen.
    header_bytes: Option<usize>,
    /// Declared `Content-Length`, once the headers were read.
    content_length: Option<usize>,
}

/// A delivery the listener refused, with everything the daemon log records.
#[cfg(unix)]
struct WebhookRejection {
    response: HttpResponse,
    reason: String,
    progress: ReadProgress,
}

#[cfg(unix)]
impl WebhookRejection {
    /// A complete request the handler answered with a non-200 status.
    fn for_request(request: &WebhookRequest, response: HttpResponse) -> Self {
        let header = |name: &str| request.headers.get(name).cloned();
        Self {
            reason: response.body.trim_end().to_owned(),
            progress: ReadProgress {
                delivery: header("x-github-delivery"),
                event: header("x-github-event"),
                received: request.body.len(),
                header_bytes: None,
                content_length: Some(request.body.len()),
            },
            response,
        }
    }

    /// Refusals that differ only in attacker-chosen detail share a key, so a
    /// flood folds into one counted line per reason per minute.
    fn fold_key(&self) -> String {
        let class = self
            .reason
            .split(|c: char| c == '"' || c == ':' || c.is_ascii_digit())
            .next()
            .unwrap_or_default()
            .trim();
        format!("{} {class}", self.response.status)
    }

    fn log_line(&self) -> String {
        let progress = &self.progress;
        let bytes = match (progress.header_bytes, progress.content_length) {
            (Some(header_bytes), Some(length)) => format!(
                "body {} of {length} bytes",
                progress.received.saturating_sub(header_bytes).min(length)
            ),
            (None, Some(length)) => format!("body {} of {length} bytes", progress.received),
            _ => format!("{} bytes, headers incomplete", progress.received),
        };
        format!(
            "shipyard daemon: rejected webhook delivery {} ({}) with HTTP {}: {} [{bytes}]",
            progress
                .delivery
                .as_deref()
                .map_or_else(|| "(unknown)".to_owned(), log_field),
            progress
                .event
                .as_deref()
                .map_or_else(|| "unknown event".to_owned(), log_field),
            self.response.status,
            clip_for_log(&self.reason, 4 * LOG_FIELD_LIMIT),
        )
    }
}

/// An attacker-supplied header value as the log shows it: verbatim when it is
/// short and plainly an identifier (GUIDs and event names), otherwise clipped
/// to [`LOG_FIELD_LIMIT`] bytes and `Debug`-escaped, so it cannot forge or
/// break lines.
#[cfg(unix)]
fn log_field(value: &str) -> String {
    if value.len() <= LOG_FIELD_LIMIT
        && !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        value.to_owned()
    } else {
        format!("{:?}", clip_for_log(value, LOG_FIELD_LIMIT))
    }
}

/// `value` cut to at most `limit` bytes on a character boundary, marked with
/// an ellipsis when cut.
#[cfg(unix)]
fn clip_for_log(value: &str, limit: usize) -> String {
    if value.len() <= limit {
        return value.to_owned();
    }
    let mut end = limit;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

/// Queued refused-delivery lines the listener may hold before dropping.
#[cfg(unix)]
const DELIVERY_LOG_CAPACITY: usize = 256;

/// One daemon-log line per refused delivery, so a non-200 answer to GitHub is
/// visible on the host rather than only in the repository's delivery log.
///
/// Lines are written by a dedicated thread. The listener only ever does a
/// non-blocking hand-off: when the queue is full, or the writer is gone, the
/// line is dropped and counted, and the count rides on the next line that
/// gets through. Logging therefore cannot stall the accept loop, whatever the
/// writer blocks on.
#[cfg(unix)]
struct DeliveryLog {
    sender: mpsc::SyncSender<String>,
    dropped: u64,
    /// Per-reason fold windows, when folding is on.
    folds: Option<std::collections::HashMap<String, FoldWindow>>,
}

/// One reason's refusals in the current [`REFUSAL_FOLD_WINDOW`].
#[cfg(unix)]
struct FoldWindow {
    started: Instant,
    folded: u64,
}

#[cfg(unix)]
impl DeliveryLog {
    /// `write` returns whether the line reached the log. Lines it could not
    /// write are counted, and the count rides on the next line that does.
    /// That count is separate from the listener's queue-full drop count in
    /// [`DeliveryLog::record`]; one landed line can carry both.
    fn spawn(capacity: usize, mut write: impl FnMut(&str) -> bool + Send + 'static) -> Self {
        let (sender, receiver) = mpsc::sync_channel::<String>(capacity);
        thread::spawn(move || {
            let mut unwritten = 0_u64;
            for line in receiver {
                let line = if unwritten == 0 {
                    line
                } else {
                    format!(
                        "{line} ({unwritten} earlier refusal lines lost: the daemon log was not writable)"
                    )
                };
                if write(&line) {
                    unwritten = 0;
                } else {
                    unwritten += 1;
                }
            }
        });
        Self {
            sender,
            dropped: 0,
            folds: None,
        }
    }

    /// Log the first refusal per reason per [`REFUSAL_FOLD_WINDOW`] and count
    /// the rest; the count rides on that reason's first line of a later
    /// window. A refusal flood then costs the log one line per reason per
    /// minute, not one per request.
    fn folding_per_reason(mut self) -> Self {
        self.folds = Some(std::collections::HashMap::new());
        self
    }

    fn record_folded(&mut self, key: &str, line: String) {
        let Some(folds) = self.folds.as_mut() else {
            self.record(line);
            return;
        };
        let now = Instant::now();
        if folds.len() > 256 {
            folds.retain(|_, window| now.duration_since(window.started) < REFUSAL_FOLD_WINDOW);
        }
        let earlier = match folds.get_mut(key) {
            Some(window) if now.duration_since(window.started) < REFUSAL_FOLD_WINDOW => {
                window.folded += 1;
                return;
            }
            Some(window) => {
                std::mem::replace(
                    window,
                    FoldWindow {
                        started: now,
                        folded: 0,
                    },
                )
                .folded
            }
            None => {
                folds.insert(
                    key.to_owned(),
                    FoldWindow {
                        started: now,
                        folded: 0,
                    },
                );
                0
            }
        };
        if earlier == 0 {
            self.record(line);
        } else {
            self.record(format!(
                "{line} ({earlier} more like it folded since the last line like it)"
            ));
        }
    }

    fn record(&mut self, line: String) {
        let line = if self.dropped == 0 {
            line
        } else {
            format!(
                "{line} ({} earlier refusal lines dropped: log writer backed up)",
                self.dropped
            )
        };
        match self.sender.try_send(line) {
            Ok(()) => self.dropped = 0,
            Err(_) => self.dropped += 1,
        }
    }
}

/// [`read_webhook_request_from`] without the listener's screening.
#[cfg(all(unix, test))]
fn read_webhook_request(
    stream: &mut TcpStream,
    timeout: Duration,
) -> Result<WebhookRequest, Box<WebhookRejection>> {
    read_webhook_request_from(
        stream,
        Instant::now(),
        timeout.min(WEBHOOK_HEADER_TIMEOUT),
        timeout,
        false,
    )
}

/// The listener's reader: the headers must arrive within
/// [`WEBHOOK_HEADER_TIMEOUT`] of `started`, and a request that cannot be
/// a GitHub delivery (or the ingress self-check) is refused before its body
/// is read.
#[cfg(unix)]
fn read_screened_webhook_request(
    stream: &mut TcpStream,
    started: Instant,
) -> Result<WebhookRequest, Box<WebhookRejection>> {
    read_webhook_request_from(
        stream,
        started,
        WEBHOOK_HEADER_TIMEOUT,
        WEBHOOK_READ_TIMEOUT,
        true,
    )
}

/// Read one HTTP request, tolerating a request that arrives across many
/// socket reads (the tunnel forwards headers and body as separate writes).
///
/// The stream is forced back to blocking mode first: on macOS and the BSDs an
/// accepted socket inherits `O_NONBLOCK` from the non-blocking listener, so a
/// plain read returns `WouldBlock` as soon as the next chunk has not arrived.
/// The headers must arrive within `header_timeout` and the whole request
/// within `timeout`, both counted from `started`; the body handed to
/// signature verification is always exactly `Content-Length` bytes.
#[cfg(unix)]
fn read_webhook_request_from(
    stream: &mut TcpStream,
    started: Instant,
    header_timeout: Duration,
    timeout: Duration,
    screen: bool,
) -> Result<WebhookRequest, Box<WebhookRejection>> {
    let mut progress = ReadProgress::default();
    let head = match read_webhook_head(stream, started, header_timeout, &mut progress) {
        Ok(head) => head,
        Err(reason) => {
            return Err(Box::new(WebhookRejection {
                response: HttpResponse::bad_request(),
                reason,
                progress,
            }));
        }
    };
    if screen && let Some(response) = screen_webhook_head(&head) {
        return Err(Box::new(WebhookRejection {
            response,
            reason: response.body.trim_end().to_owned(),
            progress,
        }));
    }
    read_webhook_body(stream, head, started + timeout, timeout, &mut progress).map_err(|reason| {
        Box::new(WebhookRejection {
            response: HttpResponse::bad_request(),
            reason,
            progress,
        })
    })
}

/// A request line and headers, with whatever body bytes arrived alongside.
#[cfg(unix)]
struct WebhookHead {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    content_length: usize,
    buffer: Vec<u8>,
    body_start: usize,
}

/// Refuse, from the headers alone, anything that is neither a plausible
/// GitHub delivery nor the ingress self-check, so the body is never read.
/// A request that passes still faces the constant-time HMAC check first.
#[cfg(unix)]
fn screen_webhook_head(head: &WebhookHead) -> Option<HttpResponse> {
    if head.method == "GET"
        && head
            .path
            .starts_with(crate::tunnel_ingress::INGRESS_PROBE_PATH)
    {
        return (head.content_length != 0).then(HttpResponse::bad_request);
    }
    if head.method != "POST" {
        return Some(HttpResponse::method_not_allowed());
    }
    if head.path != "/webhook" && head.path != "/" {
        return Some(HttpResponse::not_found());
    }
    if !head.headers.contains_key("x-hub-signature-256") {
        return Some(HttpResponse::unauthorized());
    }
    if !head.headers.contains_key("x-github-event") || head.content_length == 0 {
        return Some(HttpResponse::bad_request());
    }
    None
}

#[cfg(unix)]
fn read_webhook_head(
    stream: &mut TcpStream,
    started: Instant,
    header_timeout: Duration,
    progress: &mut ReadProgress,
) -> Result<WebhookHead, String> {
    stream
        .set_nonblocking(false)
        .map_err(|error| format!("socket setup failed: {error}"))?;
    let deadline = started + header_timeout;
    let mut buffer = Vec::with_capacity(16 * 1024);

    let header_end = loop {
        if let Some(end) = find_header_end(&buffer) {
            break end;
        }
        if buffer.len() > WEBHOOK_HEADER_LIMIT {
            return Err(format!("headers exceed {WEBHOOK_HEADER_LIMIT} bytes"));
        }
        let read = read_webhook_chunk(stream, &mut buffer, deadline, header_timeout, "headers");
        progress.received = buffer.len();
        if read? == 0 {
            return Err("connection closed before the headers ended".to_owned());
        }
    };
    progress.header_bytes = Some(header_end.end);

    let head = std::str::from_utf8(&buffer[..header_end.start])
        .map_err(|_| "headers are not UTF-8".to_owned())?;
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(path)) = (
        parts.next().map(str::to_owned),
        parts.next().map(str::to_owned),
    ) else {
        return Err(format!(
            "malformed request line {:?}",
            clip_for_log(request_line, LOG_FIELD_LIMIT)
        ));
    };
    let mut headers = BTreeMap::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(format!(
                "malformed header line {:?}",
                clip_for_log(line, LOG_FIELD_LIMIT)
            ));
        };
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
    }
    progress.delivery = headers.get("x-github-delivery").cloned();
    progress.event = headers.get("x-github-event").cloned();

    if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
    {
        return Err("chunked transfer encoding is not supported".to_owned());
    }
    let length = match headers.get("content-length") {
        None => 0,
        Some(value) => value.parse::<usize>().map_err(|_| {
            format!(
                "invalid Content-Length {:?}",
                clip_for_log(value, LOG_FIELD_LIMIT)
            )
        })?,
    };
    progress.content_length = Some(length);
    if length > WEBHOOK_BODY_LIMIT {
        return Err(format!(
            "Content-Length exceeds the {WEBHOOK_BODY_LIMIT}-byte limit"
        ));
    }
    Ok(WebhookHead {
        method,
        path: path
            .split_once('?')
            .map_or(path.as_str(), |(path, _)| path)
            .to_owned(),
        headers,
        content_length: length,
        buffer,
        body_start: header_end.end,
    })
}

#[cfg(unix)]
fn read_webhook_body(
    stream: &mut TcpStream,
    head: WebhookHead,
    deadline: Instant,
    timeout: Duration,
    progress: &mut ReadProgress,
) -> Result<WebhookRequest, String> {
    let WebhookHead {
        method,
        path,
        headers,
        content_length: length,
        mut buffer,
        body_start,
    } = head;
    while buffer.len() < body_start + length {
        let read = read_webhook_chunk(stream, &mut buffer, deadline, timeout, "body");
        progress.received = buffer.len();
        if read? == 0 {
            return Err("connection closed before the body was complete".to_owned());
        }
    }
    buffer.truncate(body_start + length);
    let body = buffer.split_off(body_start);

    Ok(WebhookRequest {
        method,
        path,
        headers,
        body,
    })
}

/// Byte range of the blank line that ends the headers (`\r\n\r\n` or `\n\n`).
#[cfg(unix)]
fn find_header_end(buffer: &[u8]) -> Option<std::ops::Range<usize>> {
    let crlf = buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index..index + 4);
    let lf = buffer
        .windows(2)
        .position(|window| window == b"\n\n")
        .map(|index| index..index + 2);
    match (crlf, lf) {
        (Some(crlf), Some(lf)) => Some(if crlf.start < lf.start { crlf } else { lf }),
        (crlf, lf) => crlf.or(lf),
    }
}

/// Append the next chunk from `stream` to `buffer`, waiting no later than
/// `deadline`. Returns the number of bytes read; zero means the peer closed.
#[cfg(unix)]
fn read_webhook_chunk(
    stream: &mut TcpStream,
    buffer: &mut Vec<u8>,
    deadline: Instant,
    timeout: Duration,
    part: &str,
) -> Result<usize, String> {
    let mut chunk = [0_u8; 16 * 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "timed out after {}ms reading the {part}",
                timeout.as_millis()
            ));
        }
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|error| format!("socket setup failed: {error}"))?;
        match stream.read(&mut chunk) {
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                return Ok(read);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(error) => return Err(format!("read error in the {part}: {error}")),
        }
    }
}

#[cfg(unix)]
fn handle_webhook_request(
    request: &WebhookRequest,
    secret: &str,
    event_sender: &mpsc::Sender<Value>,
    intake: &Intake,
) -> HttpResponse {
    if request.method != "POST" {
        return HttpResponse::method_not_allowed();
    }
    if request.path != "/webhook" && request.path != "/" {
        return HttpResponse::not_found();
    }
    if !is_valid_signature(
        &request.body,
        secret,
        request
            .headers
            .get("x-hub-signature-256")
            .map(String::as_str),
    ) {
        return HttpResponse::unauthorized();
    }

    // Only a verified body is parsed or remembered.
    match intake.admit(
        request.headers.get("x-github-delivery").map(String::as_str),
        &request.body,
    ) {
        Admission::New => {}
        Admission::Duplicate => return HttpResponse::ok(),
        Admission::UnwatchedRepository => return HttpResponse::unwatched_repository(),
    }
    if let Some(event) = decode_webhook_event(
        request.headers.get("x-github-event").map(String::as_str),
        &request.body,
    ) {
        let _ = event_sender.send(event.to_wire());
    }
    HttpResponse::ok()
}

/// Send the listener's answer without letting a peer that stops reading
/// (a zero receive window) hold the accept loop past the read deadline.
#[cfg(unix)]
fn answer_delivery(stream: &mut TcpStream, response: &HttpResponse) {
    let _ = stream.set_write_timeout(Some(WEBHOOK_READ_TIMEOUT));
    let _ = write_http_response(stream, response);
}

/// The nonce of a public-ingress self-check request: `GET` on
/// [`crate::tunnel_ingress::INGRESS_PROBE_PATH`] followed by 1-32 hex digits.
#[cfg(unix)]
fn ingress_probe_nonce(request: &WebhookRequest) -> Option<&str> {
    let nonce = request
        .path
        .strip_prefix(crate::tunnel_ingress::INGRESS_PROBE_PATH)?;
    (request.method == "GET"
        && (1..=32).contains(&nonce.len())
        && nonce.bytes().all(|byte| byte.is_ascii_hexdigit()))
    .then_some(nonce)
}

#[cfg(unix)]
fn write_http_response(stream: &mut TcpStream, response: &HttpResponse) -> std::io::Result<()> {
    let status_text = match response.status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Internal Server Error",
    };
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        response.status,
        status_text,
        response.body.len(),
        response.body,
    )?;
    stream.flush()
}

#[cfg(unix)]
fn load_or_create_webhook_secret(state_dir: &Path) -> Result<String, DaemonRunError> {
    let path = state_dir.join("daemon").join("webhook-secret");
    if let Ok(secret) = fs::read_to_string(&path) {
        let secret = secret.trim().to_owned();
        if !secret.is_empty() {
            // A secret left readable by an older build is tightened in place.
            use std::os::unix::fs::PermissionsExt;
            if fs::symlink_metadata(&path).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o077 != 0
            }) {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            }
            return Ok(secret);
        }
    }

    let mut random = [0_u8; 32];
    fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    let secret = base64::engine::general_purpose::STANDARD.encode(random);
    let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(&path)?;
    // A fresh 0600 temporary file (created exclusively), synced and renamed
    // into place, so no reader ever sees the secret half-written or looser.
    crate::durable_file::replace(&path, secret.as_bytes())?;
    Ok(secret)
}

#[cfg(unix)]
fn spawn_tailscale_tunnel_supervisor(
    running: Arc<AtomicBool>,
    snapshot: Arc<Mutex<TunnelSnapshot>>,
    ingress: crate::tunnel::IngressReport,
    local_port: u16,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut backend = TailscaleFunnelBackend::with_ingress_report(ingress);
        let policy = TunnelSupervisorPolicy::default();
        let mut state = TunnelSupervisorState::default();
        supervise_tunnel(
            &mut backend,
            local_port,
            &policy,
            &mut state,
            TunnelSupervisorHooks::new(
                || !running.load(Ordering::Acquire),
                |delay| interruptible_sleep(&running, delay),
                daemon_timestamp,
                |current| {
                    if let Ok(mut snapshot) = snapshot.lock() {
                        *snapshot = current;
                    }
                },
            ),
        );
    })
}

#[cfg(unix)]
fn interruptible_sleep(running: &Arc<AtomicBool>, delay: Duration) {
    let deadline = Instant::now() + delay;
    while running.load(Ordering::Acquire) && Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(std::cmp::min(remaining, Duration::from_millis(100)));
    }
}

#[cfg(unix)]
fn public_webhook_url_for_snapshot(snapshot: &TunnelSnapshot) -> Option<String> {
    if snapshot.backend == "inactive" || snapshot.backend == "development" {
        return None;
    }
    let url = snapshot.url.as_deref()?.trim_end_matches('/');
    if url.is_empty() {
        None
    } else {
        Some(format!("{url}/webhook"))
    }
}

#[cfg(unix)]
fn register_webhooks(
    registration: &Arc<RegistrationState>,
    registration_error: &Arc<Mutex<Option<String>>>,
    repos: &[String],
    public_url: &str,
    secret: &str,
) -> bool {
    let Ok(mut registrar) = registration.registrar.lock() else {
        return false;
    };
    let mut first_error = None;
    for repo in repos {
        match registrar.ensure_registered(repo, public_url, secret) {
            Ok(_) => {
                if let Ok(mut log) = registration.error_log.lock() {
                    log.clear(repo);
                }
            }
            Err(error) => {
                let message = registration_error_message(repo, &error);
                let should_log = registration.error_log.lock().map_or(true, |mut log| {
                    log.should_log(repo, &message, Instant::now())
                });
                if should_log {
                    let _ = crate::writer_domain_lease::write_stderr(format_args!(
                        "shipyard daemon: failed to register webhook for {repo}: {message}"
                    ));
                }
                if first_error.is_none() {
                    first_error = Some(message);
                }
            }
        }
    }
    let repos_snapshot = registrar.all().keys().cloned().collect();
    drop(registrar);
    registration.publish(repos_snapshot);
    let succeeded = first_error.is_none();
    if let Ok(mut status_error) = registration_error.lock() {
        *status_error = first_error;
    }
    succeeded
}

/// How often an unchanged webhook-registration failure is repeated in the
/// daemon log. A changed message is always logged immediately.
#[cfg(unix)]
const REGISTRATION_ERROR_RELOG_INTERVAL: Duration = Duration::from_hours(1);

/// Rate limit for webhook-registration failure lines: one line per repository
/// per distinct message, repeated at most once per
/// [`REGISTRATION_ERROR_RELOG_INTERVAL`] while the failure stands. The status
/// endpoint still reports every failure; only the log is throttled.
#[cfg(unix)]
#[derive(Debug, Default)]
struct RegistrationErrorLog {
    last: BTreeMap<String, (String, Instant)>,
}

#[cfg(unix)]
impl RegistrationErrorLog {
    fn should_log(&mut self, repo: &str, message: &str, now: Instant) -> bool {
        if let Some((previous, logged_at)) = self.last.get(repo)
            && previous == message
            && now.saturating_duration_since(*logged_at) < REGISTRATION_ERROR_RELOG_INTERVAL
        {
            return false;
        }
        self.last.insert(repo.to_owned(), (message.to_owned(), now));
        true
    }

    fn clear(&mut self, repo: &str) {
        self.last.remove(repo);
    }
}

#[cfg(unix)]
fn registration_error_message(repo: &str, error: &RegistrarError) -> String {
    if let Some(permission) = error.missing_app_permission() {
        // Distinct from an auth failure ON PURPOSE. Both are HTTP 403, but this
        // one means the credential is valid and simply not allowed to do this.
        // Reporting it as degraded auth sends every downstream watchdog to
        // rotate and clear credentials in a loop it can never win, so the
        // message names the grant, the human, and the futility of retrying.
        return format!(
            "webhook registration for {repo} is BLOCKED on a GitHub App permission: `{permission}` is not granted. A human must grant it in the App's settings and accept it on {repo}. This is not a credential problem — refreshing or clearing tokens will not help. Polling continues meanwhile."
        );
    }
    if error.is_missing_webhook_scope() {
        format!(
            "GitHub webhook management for {repo} needs one-time authorization. Polling continues; live webhooks need: {WEBHOOK_SCOPE_COMMAND}"
        )
    } else if error.is_auth_degraded() {
        // Encode the auth-degraded pause reason on the flat `last_error`
        // channel the menu-bar app decodes (github_auth_degraded: <detail>).
        github_auth_degraded_message(&error.auth_degraded_detail())
    } else {
        error.to_string()
    }
}

#[cfg(unix)]
fn unregister_webhooks(registration: &Arc<RegistrationState>) {
    let Ok(mut registrar) = registration.registrar.lock() else {
        return;
    };
    if let Err(error) = registrar.unregister_all() {
        let _ = crate::writer_domain_lease::write_stderr(format_args!(
            "shipyard daemon: failed to unregister webhooks: {error}"
        ));
    }
}

fn send_stop_request(socket_path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;

        let mut stream = UnixStream::connect(socket_path)?;
        stream.set_write_timeout(Some(Duration::from_secs(1)))?;
        stream.write_all(br#"{"type":"stop"}"#)?;
        stream.write_all(b"\n")?;
        stream.flush()
    }

    #[cfg(not(unix))]
    {
        let _ = socket_path;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "daemon IPC stop isn't supported on this platform yet",
        ))
    }
}

fn cleanup_stale_runtime_files(daemon_dir: &Path) -> std::io::Result<()> {
    let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(daemon_dir)?;
    for name in ["daemon.pid", "daemon.sock"] {
        let path = daemon_dir.join(name);
        if path.exists() || path.is_symlink() {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

fn remove_protected_file(path: &Path) -> std::io::Result<()> {
    let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(path)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn normalize_repos(mut repos: Vec<String>) -> Vec<String> {
    repos.retain(|repo| !repo.is_empty());
    for repo in &mut repos {
        repo.make_ascii_lowercase();
    }
    repos.sort();
    repos.dedup();
    repos
}

fn read_pid_file(path: &Path) -> Option<u32> {
    fs::read_to_string(path)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|pid| (1..=i32::MAX as u32).contains(pid))
}

#[cfg(unix)]
fn pid_file_is_older_than(path: &Path, age: Duration) -> bool {
    let Ok(modified) = fs::metadata(path).and_then(|metadata| metadata.modified()) else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|elapsed| elapsed >= age)
}

#[cfg(unix)]
fn process_started_after_pid_file(pid: u32, pid_path: &Path) -> bool {
    let Ok(modified) = fs::metadata(pid_path).and_then(|metadata| metadata.modified()) else {
        return false;
    };
    let Ok(output) = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "etime="])
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let Ok(elapsed_seconds) = parse_process_elapsed(String::from_utf8_lossy(&output.stdout).trim())
    else {
        return false;
    };
    let Some(started) = SystemTime::now().checked_sub(Duration::from_secs(elapsed_seconds)) else {
        return false;
    };
    // `ps etime` is whole-second resolution. Keep a small margin so a daemon
    // that wrote its PID immediately after fork is not mistaken for a reused
    // PID merely because both timestamps fall in the same second.
    started
        .duration_since(modified)
        .is_ok_and(|delta| delta >= Duration::from_secs(2))
}

#[cfg(unix)]
fn parse_process_elapsed(value: &str) -> Result<u64, ()> {
    let (days, clock) = if let Some((days, clock)) = value.split_once('-') {
        (days.parse::<u64>().map_err(|_| ())?, clock)
    } else {
        (0, value)
    };
    let fields = clock
        .split(':')
        .map(|field| field.trim().parse::<u64>().map_err(|_| ()))
        .collect::<Result<Vec<_>, _>>()?;
    let seconds = match fields.as_slice() {
        [minutes, seconds] => minutes
            .checked_mul(60)
            .and_then(|value| value.checked_add(*seconds)),
        [hours, minutes, seconds] => hours
            .checked_mul(3600)
            .and_then(|value| {
                minutes
                    .checked_mul(60)
                    .and_then(|minutes| value.checked_add(minutes))
            })
            .and_then(|value| value.checked_add(*seconds)),
        _ => None,
    }
    .ok_or(())?;
    days.checked_mul(86_400)
        .ok_or(())?
        .checked_add(seconds)
        .ok_or(())
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    let signalable = Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !signalable {
        return false;
    }
    let Ok(output) = Command::new("ps")
        .arg("-p")
        .arg(pid.to_string())
        .arg("-o")
        .arg("stat=")
        .stdin(Stdio::null())
        .output()
    else {
        return true;
    };
    if !output.status.success() {
        return true;
    }
    !String::from_utf8_lossy(&output.stdout)
        .trim_start()
        .starts_with('Z')
}

#[cfg(not(unix))]
fn pid_alive(_pid: u32) -> bool {
    true
}

#[cfg(unix)]
fn process_looks_like_shipyard_daemon(pid: u32) -> bool {
    let Ok(output) = Command::new("ps")
        .arg("-p")
        .arg(pid.to_string())
        .arg("-o")
        .arg("args=")
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }

    let args = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
    args.contains("shipyard") && args.contains("daemon") && args.contains("run")
}

#[cfg(not(unix))]
fn process_looks_like_shipyard_daemon(_pid: u32) -> bool {
    false
}

#[cfg(unix)]
fn signal_pid(pid: u32, signal: &str) -> bool {
    Command::new("kill")
        .arg(signal)
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(unix)]
fn wait_until_pid_stops(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    !pid_alive(pid)
}

#[cfg(unix)]
fn live_daemon_pid(daemon_dir: &Path) -> Option<u32> {
    let pid = read_pid_file(&daemon_dir.join("daemon.pid"))?;
    (pid > 0 && pid_alive(pid) && process_looks_like_shipyard_daemon(pid)).then_some(pid)
}

#[cfg(unix)]
fn terminate_daemon_pid(pid: u32, timeout: Duration) -> bool {
    if !pid_alive(pid) {
        return true;
    }
    if signal_pid(pid, "-TERM") && wait_until_pid_stops(pid, timeout) {
        return true;
    }
    if pid_alive(pid) {
        let _ = signal_pid(pid, "-KILL");
        // SIGKILL cannot be ignored, but on a loaded host the kernel can take
        // well over a second to finish tearing the process down, and until
        // then it is not yet a zombie. The poll returns as soon as it is gone.
        let _ = wait_until_pid_stops(pid, DAEMON_KILL_SETTLE);
    }
    !pid_alive(pid)
}

/// How long a daemon sent `SIGKILL` may take to finish exiting before stop reports
/// failure.
#[cfg(unix)]
const DAEMON_KILL_SETTLE: Duration = Duration::from_secs(10);

#[cfg(not(unix))]
fn terminate_daemon_pid(_pid: u32, _timeout: Duration) -> bool {
    true
}

fn read_log_tail(path: &Path) -> String {
    let Ok(bytes) = fs::read(path) else {
        return String::new();
    };
    let tail = if bytes.len() > 2_048 {
        &bytes[bytes.len() - 2_048..]
    } else {
        &bytes
    };
    String::from_utf8_lossy(tail).into_owned()
}

fn io_spawn_error(error: &std::io::Error) -> DaemonSpawnFailedError {
    DaemonSpawnFailedError(error.to_string())
}

#[cfg(unix)]
struct PidFileGuard {
    path: PathBuf,
}

#[cfg(unix)]
impl PidFileGuard {
    fn acquire(path: &Path) -> Result<Self, DaemonRunError> {
        let _writer_domain = crate::writer_domain_lease::acquire_for_protected_path(path)?;
        let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
        writeln!(file, "{}", std::process::id())?;
        Ok(Self {
            path: path.to_path_buf(),
        })
    }
}

#[cfg(unix)]
impl Drop for PidFileGuard {
    fn drop(&mut self) {
        let _ = remove_protected_file(&self.path);
    }
}

// Every test here exercises `should_start_sweep`, `should_start_reconcile` and
// `initial_sweep_delay`, all of which live behind `cfg(unix)` along with the
// daemon runtime itself. Gating the module the same way keeps the Windows build
// compiling; it costs no coverage, because the functions do not exist there.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{Duration as StdDuration, Instant as StdInstant};

    /// Without a report the daemon would never start another pass.
    #[test]
    fn a_wait_check_that_panics_still_reports() {
        let (sender, receiver) = std::sync::mpsc::channel();
        super::start_wait_watch_worker(|| panic!("broken wait"), sender);
        let report = receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("a report");
        assert!(report.errors[0].contains("panicked"), "{report:?}");
    }

    #[test]
    fn registration_error_log_repeats_an_unchanged_failure_at_most_hourly() {
        let mut log = RegistrationErrorLog::default();
        let start = StdInstant::now();
        let forbidden = "HTTP 403: Resource not accessible by integration";

        assert!(log.should_log("o/a", forbidden, start));
        assert!(!log.should_log("o/a", forbidden, start + StdDuration::from_mins(1)));
        assert!(!log.should_log(
            "o/a",
            forbidden,
            start + StdDuration::from_secs(59 * 60 + 59)
        ));
        // Another repository is tracked independently.
        assert!(log.should_log("o/b", forbidden, start + StdDuration::from_mins(1)));
        // The hourly reminder fires once the interval has passed.
        let reminder = start + REGISTRATION_ERROR_RELOG_INTERVAL;
        assert!(log.should_log("o/a", forbidden, reminder));
        assert!(!log.should_log("o/a", forbidden, reminder + StdDuration::from_secs(1)));
    }

    #[test]
    fn registration_error_log_reports_a_changed_or_recurring_failure_immediately() {
        let mut log = RegistrationErrorLog::default();
        let start = StdInstant::now();
        assert!(log.should_log("o/a", "HTTP 403", start));
        assert!(log.should_log("o/a", "HTTP 500", start + StdDuration::from_secs(1)));
        // Success clears the entry, so the same failure coming back is news.
        log.clear("o/a");
        assert!(log.should_log("o/a", "HTTP 500", start + StdDuration::from_secs(2)));
    }

    /// The whole point of the fix: a local sweep must not wait for a subscriber.
    ///
    /// `sweep_orphaned_ship_states` makes no network call, so the GitHub-quota
    /// rationale behind `should_start_reconcile`'s `has_subscribers` gate does
    /// not apply to it. Sharing that gate meant orphaned ship-states could never
    /// self-clear on an ordinary host, because `shipyard watch` reads the state
    /// file directly and never subscribes.
    #[test]
    fn sweep_runs_with_no_subscribers_while_reconcile_still_waits() {
        let now = StdInstant::now();
        let due = now.checked_sub(StdDuration::from_secs(1)).unwrap();

        // The fix: due, not in flight, and nobody subscribed -> sweep runs.
        assert!(should_start_sweep(false, now, due));

        // The quota rationale is preserved: the GitHub-touching reconcile is
        // still suppressed with no subscribers, at the very same instant.
        assert!(!should_start_reconcile(false, false, now, due));

        // Control: with a subscriber the reconcile does run, so the assertion
        // above is about the subscriber gate and not about the deadline.
        assert!(should_start_reconcile(true, false, now, due));
    }

    /// A sweep at daemon start can destroy the queue-absent recovery precondition.
    ///
    /// Reconcile may start at zero delay because it only heals. The sweep
    /// abandons, and at start every foreground job is stale for a reason that is
    /// not about the job — the machine was off. Abandoning drops the state from
    /// `list_in_flight` and therefore from `protected_request_job_ids`, making
    /// the envelope recovery would replay collectable.
    #[test]
    fn the_first_sweep_does_not_fire_at_daemon_start() {
        assert!(
            initial_sweep_delay() > Duration::ZERO,
            "a sweep at zero delay abandons jobs that are stale only because the host rebooted"
        );
        // The sweep delay must be unconditional: `initial_reconcile_delay` is
        // ZERO only in production and a full interval under cfg(test), so a
        // sweep sharing it would be safe in tests and hazardous in the field —
        // the exact shape that hides a startup bug from its own test suite.
        assert_eq!(
            initial_sweep_delay(),
            Duration::from_secs(RECONCILE_INTERVAL_SECONDS)
        );
    }

    #[test]
    fn the_first_pr_watch_pass_waits_one_interval() {
        assert_eq!(
            initial_pr_watch_delay(),
            Duration::from_secs(PR_WATCH_INTERVAL_SECONDS)
        );
        assert_eq!(PR_WATCH_INTERVAL_SECONDS, 900);
    }

    #[test]
    fn pr_watch_respects_in_flight_and_deadline() {
        let now = StdInstant::now();
        let due = now.checked_sub(StdDuration::from_secs(1)).unwrap();
        let not_due = now + StdDuration::from_secs(5);
        assert!(!should_start_pr_watch(true, now, due));
        assert!(!should_start_pr_watch(false, now, not_due));
        assert!(should_start_pr_watch(false, now, due));
    }

    #[test]
    fn a_disabled_pr_watch_pass_reads_nothing() {
        let global = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        // No config at all: disabled by default, no repository is touched.
        let pass = crate::pr_watch::scan::daemon_pass(
            global.path(),
            state.path(),
            &["o/r".to_owned()],
            Utc::now(),
        );
        assert!(!pass.enabled);
        assert!(pass.flags.is_empty() && pass.errors.is_empty());
        assert!(!state.path().join("pr-watch").exists());
    }

    #[test]
    fn metrics_import_respects_in_flight_and_deadline() {
        let now = StdInstant::now();
        let due = now.checked_sub(StdDuration::from_secs(1)).unwrap();
        let not_due = now + StdDuration::from_secs(5);
        assert!(!should_start_metrics_import(true, now, due));
        assert!(!should_start_metrics_import(false, now, not_due));
        assert!(should_start_metrics_import(false, now, due));
        assert_eq!(
            initial_metrics_import_delay(),
            StdDuration::from_secs(crate::metrics::import_schedule::CHECK_INTERVAL_SECS)
        );
    }

    #[test]
    fn sweep_respects_in_flight_and_deadline() {
        let now = StdInstant::now();
        let due = now.checked_sub(StdDuration::from_secs(1)).unwrap();
        let not_due = now + StdDuration::from_secs(5);

        // Never overlap a sweep with itself.
        assert!(!should_start_sweep(true, now, due));
        // Never run before the deadline.
        assert!(!should_start_sweep(false, now, not_due));
    }

    #[cfg(unix)]
    use std::collections::BTreeMap;
    #[cfg(unix)]
    use std::io::{BufRead, BufReader, Read, Write};
    #[cfg(unix)]
    use std::net::{Shutdown, TcpStream};
    #[cfg(unix)]
    use std::os::unix::net::UnixStream;
    #[cfg(unix)]
    use std::process::{Command, ExitCode, Stdio};
    #[cfg(unix)]
    use std::sync::atomic::{AtomicBool, Ordering};
    #[cfg(unix)]
    use std::sync::mpsc;
    #[cfg(unix)]
    use std::sync::{Arc, Mutex};
    #[cfg(unix)]
    use std::thread;
    #[cfg(unix)]
    use std::time::{Duration, Instant};

    #[cfg(unix)]
    use chrono::Utc;
    #[cfg(unix)]
    use serde_json::Value;

    use super::resolve_repos;

    #[cfg(unix)]
    use super::{
        DaemonRunConfig, DaemonRunError, RegistrationState, RegistrationSyncState, TunnelSnapshot,
        WebhookRequest, daemon_status_provider, daemon_tunnel_config, handle_webhook_request,
        load_or_create_webhook_secret, parse_tunnel_enabled, pid_alive, prepare_daemon_temp_dir,
        process_looks_like_shipyard_daemon, reconcile_healed_event, run_blocking,
        should_start_reconcile, start_tunnel_runtime, stop_running, update_canary_runtime_health,
    };
    #[cfg(unix)]
    use crate::daemon_ipc::{read_daemon_ship_state_list, read_daemon_status};
    #[cfg(unix)]
    use crate::identity::RuntimeMode;
    #[cfg(unix)]
    use crate::reconcile::ReconcileTransition;
    #[cfg(unix)]
    use crate::registrar::Registrar;
    #[cfg(unix)]
    use crate::ship_state::DispatchedRun;
    use crate::ship_state::{ShipState, ShipStateStore};
    #[cfg(unix)]
    use crate::test_support::lock_process_tree_for_test;
    #[cfg(unix)]
    use crate::webhook::hmac_sha256_hex;
    #[cfg(unix)]
    use wait_timeout::ChildExt;

    #[cfg(unix)]
    #[test]
    fn daemon_temp_dir_is_real_and_owner_private() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let state = tempfile::tempdir().expect("state dir");
        let daemon_dir = state.path().join("daemon");
        std::fs::create_dir(&daemon_dir).expect("daemon dir");
        let temp_dir = prepare_daemon_temp_dir(&daemon_dir).expect("daemon temp dir");
        let metadata = std::fs::symlink_metadata(&temp_dir).expect("temp metadata");
        assert!(metadata.is_dir());
        assert!(!metadata.file_type().is_symlink());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o700);

        std::fs::remove_dir(&temp_dir).expect("remove temp dir");
        let outside = state.path().join("outside");
        std::fs::create_dir(&outside).expect("outside dir");
        symlink(&outside, &temp_dir).expect("symlink temp dir");
        let error = prepare_daemon_temp_dir(&daemon_dir).expect_err("symlink rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[cfg(unix)]
    #[test]
    fn registration_error_message_encodes_auth_degraded_pause() {
        use crate::daemon_ipc::GITHUB_AUTH_DEGRADED_PREFIX;
        use crate::registrar::RegistrarError;

        let error = RegistrarError::AuthDegraded {
            action: "create",
            output: "HTTP 401: Bad credentials".to_owned(),
        };
        let message = super::registration_error_message("owner/repo", &error);
        assert!(
            message.starts_with(GITHUB_AUTH_DEGRADED_PREFIX),
            "auth-degraded pause must use the GUI-decoded prefix: {message}"
        );
        assert!(message.to_lowercase().contains("bad credentials"));
    }

    #[cfg(unix)]
    #[test]
    fn registration_error_message_keeps_webhook_scope_hint() {
        use crate::daemon_ipc::GITHUB_AUTH_DEGRADED_PREFIX;
        use crate::registrar::RegistrarError;

        let error = RegistrarError::MissingWebhookScope {
            action: "create",
            output: "missing scope: admin:repo_hook".to_owned(),
        };
        let message = super::registration_error_message("owner/repo", &error);
        assert!(!message.starts_with(GITHUB_AUTH_DEGRADED_PREFIX));
        assert!(message.contains("admin:repo_hook"));
    }

    #[test]
    fn resolve_repos_prefers_explicit_and_deduplicates() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repos = resolve_repos(
            temp.path(),
            &[
                "Z/R".to_owned(),
                "a/r".to_owned(),
                "z/r".to_owned(),
                String::new(),
            ],
        );

        assert_eq!(repos, vec!["a/r".to_owned(), "z/r".to_owned()]);
    }

    #[test]
    fn resolve_repos_matches_canonical_repository_policy_identity() {
        let temp = tempfile::tempdir().expect("tempdir");

        assert_eq!(
            resolve_repos(temp.path(), &["Generous-Corp/pulp".to_owned()]),
            vec!["generous-corp/pulp".to_owned()]
        );
    }

    #[test]
    fn resolve_repos_falls_back_to_ship_state_store() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let state = ShipState::new(151, "owner/repo", "feature/x", "main", "a".repeat(40), "p1");
        store.save(&state).expect("save");

        let repos = resolve_repos(temp.path(), &[]);

        assert_eq!(repos, vec!["owner/repo".to_owned()]);
    }

    #[test]
    fn resolve_repos_ignores_terminal_historical_ship_state() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let live = ShipState::new(151, "owner/live", "feature/x", "main", "a".repeat(40), "p1");
        let mut terminal = ShipState::new(
            152,
            "owner/historical",
            "feature/y",
            "main",
            "b".repeat(40),
            "p1",
        );
        terminal.upsert_run(crate::ship_state::DispatchedRun {
            target: "cloud".to_owned(),
            provider: "github".to_owned(),
            run_id: "152".to_owned(),
            status: "completed".to_owned(),
            started_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            attempt: 1,
            last_heartbeat_at: None,
            phase: None,
            required: true,
        });
        terminal.update_evidence("cloud", "pass");
        store.save(&live).expect("live save");
        store.save(&terminal).expect("terminal save");

        assert_eq!(
            resolve_repos(temp.path(), &[]),
            vec!["owner/live".to_owned()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn daemon_tunnel_config_defaults_to_inactive() {
        let tunnel = daemon_tunnel_config(None);

        assert_eq!(tunnel.backend, "inactive");
        assert_eq!(tunnel.url, None);
        assert_eq!(tunnel.verified_at, None);
    }

    #[cfg(unix)]
    #[test]
    fn daemon_tunnel_config_accepts_explicit_dev_override() {
        let tunnel = daemon_tunnel_config(Some("https://shipyard-dev.local".to_owned()));

        assert_eq!(tunnel.backend, "development");
        assert_eq!(tunnel.url.as_deref(), Some("https://shipyard-dev.local"));
        assert!(tunnel.verified_at.is_some());
    }

    #[cfg(unix)]
    fn global_config_with(toml: &str) -> (tempfile::TempDir, LoadedConfig) {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("config.toml"), toml).expect("config");
        let loaded =
            LoadedConfig::load_machine_global_from_dir(temp.path().to_path_buf()).expect("load");
        (temp, loaded)
    }

    #[cfg(unix)]
    #[test]
    fn public_tunnel_is_off_without_an_explicit_opt_in() {
        // No env and no config key: off, whatever the runtime mode.
        let (_empty_dir, empty) = global_config_with("");
        assert!(!parse_tunnel_enabled(
            super::tunnel_opt_in(None, None).as_deref()
        ));
        assert!(!parse_tunnel_enabled(
            super::tunnel_opt_in(None, Some(&empty)).as_deref()
        ));
        let (_off_dir, off) = global_config_with("[daemon]\npublic_ingress = false\n");
        assert!(!parse_tunnel_enabled(
            super::tunnel_opt_in(None, Some(&off)).as_deref()
        ));
        // A non-boolean value is not an opt-in.
        let (_str_dir, string) = global_config_with("[daemon]\npublic_ingress = \"yes\"\n");
        assert!(!parse_tunnel_enabled(
            super::tunnel_opt_in(None, Some(&string)).as_deref()
        ));
    }

    #[cfg(unix)]
    #[test]
    fn public_tunnel_opts_in_by_env_or_global_config() {
        let (_on_dir, on) = global_config_with("[daemon]\npublic_ingress = true\n");
        assert!(parse_tunnel_enabled(
            super::tunnel_opt_in(None, Some(&on)).as_deref()
        ));
        assert!(parse_tunnel_enabled(
            super::tunnel_opt_in(Some("1".to_owned()), None).as_deref()
        ));
        // The env var wins either way, so `=0` overrides the config.
        assert!(!parse_tunnel_enabled(
            super::tunnel_opt_in(Some("0".to_owned()), Some(&on)).as_deref()
        ));
    }

    #[cfg(unix)]
    #[test]
    fn tunnel_enable_parser_is_explicit_opt_in() {
        assert!(parse_tunnel_enabled(Some("1")));
        assert!(parse_tunnel_enabled(Some("true")));
        assert!(parse_tunnel_enabled(Some("YES")));
        assert!(!parse_tunnel_enabled(Some("0")));
        assert!(!parse_tunnel_enabled(Some("false")));
        assert!(!parse_tunnel_enabled(None));
    }

    #[cfg(unix)]
    #[test]
    fn registration_sync_suppresses_successful_same_url_after_tunnel_flap() {
        let now = Instant::now();
        let mut state = RegistrationSyncState::default();
        let url = "https://node.tailnet.ts.net/webhook";

        assert!(state.should_attempt(url, now));
        state.record_success(url, now);

        assert!(!state.should_attempt(url, now + Duration::from_secs(30)));
        assert!(state.should_attempt(
            "https://other.tailnet.ts.net/webhook",
            now + Duration::from_secs(30)
        ));
    }

    /// A success must not silence the comparison forever.
    ///
    /// The whole outage class is a cached belief outliving the fact it recorded:
    /// the registration succeeded once, so nothing ever looked again, so a hook
    /// edited or invalidated out of band stayed broken indefinitely.
    #[cfg(unix)]
    #[test]
    fn registration_sync_reverifies_a_believed_good_url_on_a_schedule() {
        let now = Instant::now();
        let mut state = RegistrationSyncState::default();
        let url = "https://node.tailnet.ts.net/webhook";

        state.record_success(url, now);

        // Control: inside the window the suppression still holds, so this test
        // cannot pass merely because suppression stopped working entirely.
        let just_before = (now + super::WEBHOOK_REVERIFY_INTERVAL)
            .checked_sub(Duration::from_secs(1))
            .expect("instant inside the reverify window");
        assert!(!state.should_attempt(url, just_before));

        assert!(
            state.should_attempt(url, now + super::WEBHOOK_REVERIFY_INTERVAL),
            "a believed-good registration must be re-checked once its belief expires"
        );
        assert!(
            state.should_attempt(url, now + super::WEBHOOK_REVERIFY_INTERVAL * 4),
            "and must stay due until it is actually re-checked"
        );
    }

    /// A failure must clear the belief, not sit beside it.
    #[cfg(unix)]
    #[test]
    fn registration_sync_failure_revokes_a_previous_success() {
        let now = Instant::now();
        let mut state = RegistrationSyncState::default();
        let url = "https://node.tailnet.ts.net/webhook";

        state.record_success(url, now);
        assert!(!state.should_attempt(url, now));

        state.record_failure(url, now);
        assert!(
            state.should_attempt(url, now + super::WEBHOOK_REGISTRATION_RETRY_INTERVAL),
            "after a failure the URL must not still be considered registered"
        );
        assert_eq!(state.registered_url, None);
    }

    #[cfg(unix)]
    #[test]
    fn registration_sync_backs_off_failed_same_url() {
        let now = Instant::now();
        let mut state = RegistrationSyncState::default();
        let url = "https://node.tailnet.ts.net/webhook";

        assert!(state.should_attempt(url, now));
        state.record_failure(url, now);

        assert!(!state.should_attempt(url, now + Duration::from_mins(1)));
        assert!(state.should_attempt(url, now + super::WEBHOOK_REGISTRATION_RETRY_INTERVAL));
    }

    #[cfg(unix)]
    #[test]
    fn daemon_status_does_not_wait_for_registrar_io_lock() {
        let state_dir = tempfile::tempdir().expect("state dir");
        let registration = Arc::new(RegistrationState::new(Registrar::new(state_dir.path())));
        registration.publish(vec!["owner/repo".to_owned()]);
        let provider = daemon_status_provider(
            Arc::clone(&registration),
            vec!["owner/repo".to_owned(), "owner/pending".to_owned()],
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(TunnelSnapshot::inactive())),
            crate::tunnel::IngressReport::default(),
            Arc::new(Mutex::new(Vec::new())),
        );

        let registrar_io = registration.registrar.lock().expect("registrar lock");
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || tx.send(provider()).expect("send status"));
        let status = rx.recv_timeout(Duration::from_millis(250));
        drop(registrar_io);
        worker.join().expect("status worker");
        let status = status.expect("status must not wait for registrar network I/O");

        assert_eq!(status.registered_repos, vec!["owner/repo"]);
        assert_eq!(status.configured_repos, vec!["owner/repo", "owner/pending"]);
    }

    #[cfg(unix)]
    #[test]
    fn canary_capability_recovers_after_a_later_clean_tick() {
        let mut capabilities =
            vec![crate::parallel_proof_canary_job_adapter::DAEMON_CANARY_JOB_CAPABILITY.to_owned()];
        let mut diagnostic = None;
        update_canary_runtime_health(
            Err("transient store failure".to_owned()),
            &mut capabilities,
            &mut diagnostic,
        );
        assert!(capabilities.is_empty());
        assert!(
            diagnostic
                .as_deref()
                .unwrap()
                .contains("transient store failure")
        );

        update_canary_runtime_health(
            Ok(
                crate::parallel_proof_canary_job_adapter::DaemonCanaryTickReport {
                    ran: true,
                    processed_jobs: 1,
                    warning: Some("one corrupt record was isolated".to_owned()),
                },
            ),
            &mut capabilities,
            &mut diagnostic,
        );
        assert_eq!(
            capabilities,
            vec![crate::parallel_proof_canary_job_adapter::DAEMON_CANARY_JOB_CAPABILITY]
        );
        assert!(diagnostic.as_deref().unwrap().contains("corrupt record"));

        update_canary_runtime_health(
            Ok(
                crate::parallel_proof_canary_job_adapter::DaemonCanaryTickReport {
                    ran: true,
                    processed_jobs: 0,
                    warning: None,
                },
            ),
            &mut capabilities,
            &mut diagnostic,
        );
        assert!(diagnostic.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn reconcile_requires_active_subscriber_and_due_time() {
        let now = Instant::now();

        assert!(!should_start_reconcile(false, false, now, now));
        assert!(!should_start_reconcile(true, true, now, now));
        assert!(!should_start_reconcile(
            true,
            false,
            now,
            now + Duration::from_secs(1)
        ));
        assert!(should_start_reconcile(true, false, now, now));
    }

    #[cfg(unix)]
    #[test]
    fn reconcile_fires_immediately_after_subscriber_attaches() {
        // A stale `next_reconcile_at` (well in the past, from a long idle
        // window) plus a freshly-attached subscriber must reconcile on the
        // *very next* loop iteration — not on the iteration after that.
        // The previous bug pushed `next_reconcile_at = now + interval`
        // every idle tick, so attach → wait up to a full interval.
        let now = Instant::now();
        let stale_deadline = now.checked_sub(Duration::from_mins(10)).unwrap_or(now);
        // No subscribers → gate stays closed (the loop must not have rewritten
        // the deadline forward during idle).
        assert!(!should_start_reconcile(false, false, now, stale_deadline));
        // Subscriber attaches; deadline is still the stale value. Gate fires
        // immediately on this iteration.
        assert!(should_start_reconcile(true, false, now, stale_deadline));
    }

    #[cfg(unix)]
    #[test]
    fn tunnel_runtime_dev_override_does_not_spawn_real_tunnel() {
        let running = Arc::new(AtomicBool::new(true));
        let temp = tempfile::tempdir().expect("tempdir");
        let (tx, _rx) = mpsc::channel();
        let runtime = start_tunnel_runtime(
            &running,
            temp.path(),
            Some("https://shipyard-dev.local".to_owned()),
            Some("1"),
            &[],
            tx,
        )
        .expect("runtime");
        let snapshot = runtime.snapshot.lock().expect("snapshot").clone();

        assert_eq!(snapshot.backend, "development");
        assert_eq!(snapshot.url.as_deref(), Some("https://shipyard-dev.local"));
        assert!(runtime.supervisor.is_none());
        assert!(runtime.webhook.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn tunnel_runtime_stays_inactive_without_opt_in() {
        let running = Arc::new(AtomicBool::new(true));
        let temp = tempfile::tempdir().expect("tempdir");
        let (tx, _rx) = mpsc::channel();
        let runtime = start_tunnel_runtime(&running, temp.path(), None, Some("false"), &[], tx)
            .expect("runtime");
        let snapshot = runtime.snapshot.lock().expect("snapshot").clone();

        assert_eq!(snapshot.backend, "inactive");
        assert!(runtime.supervisor.is_none());
        assert!(runtime.webhook.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn webhook_handler_accepts_signed_event_and_dedupes_delivery() {
        let (tx, rx) = mpsc::channel();
        let secret = "dev-secret";
        let body = br#"{
            "action":"completed",
            "repository":{"full_name":"owner/repo"},
            "workflow_run":{
                "id":321,
                "head_branch":"main",
                "head_sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "status":"completed",
                "conclusion":"success",
                "name":"CI",
                "html_url":"https://github.com/owner/repo/actions/runs/321"
            }
        }"#;
        let intake = watching_owner_repo();
        let response = handle_webhook_request(
            &signed_webhook_request(secret, "delivery-1", "workflow_run", body),
            secret,
            &tx,
            &intake,
        );

        assert_eq!(response.status, 200);
        let event = rx.try_recv().expect("event");
        assert_eq!(event["kind"], "workflow_run");
        assert_eq!(event["payload"]["repo"], "owner/repo");
        assert_eq!(event["payload"]["run_id"], 321);

        let response = handle_webhook_request(
            &signed_webhook_request(secret, "delivery-1", "workflow_run", body),
            secret,
            &tx,
            &intake,
        );

        assert_eq!(response.status, 200);
        assert!(rx.try_recv().is_err());
    }

    #[cfg(unix)]
    fn watching_owner_repo() -> crate::webhook_intake::Intake {
        crate::webhook_intake::Intake::new(&["owner/repo".to_owned()])
    }

    #[cfg(unix)]
    #[test]
    fn webhook_handler_drops_replays_and_unwatched_repositories() {
        let (tx, rx) = mpsc::channel();
        let secret = "dev-secret";
        let intake = watching_owner_repo();
        let closed = |repo: &str| {
            serde_json::to_vec(&serde_json::json!({
                "action": "closed",
                "repository": {"full_name": repo},
                "pull_request": {"number": 7, "state": "closed", "merged": false},
            }))
            .expect("body")
        };
        let send = |id: &str, body: &[u8], signed_with: &str| {
            let request = signed_webhook_request(signed_with, id, "pull_request", body);
            handle_webhook_request(&request, secret, &tx, &intake).status
        };
        let body = closed("owner/repo");

        // A forged body is refused before it can be remembered.
        assert_eq!(send("a", &body, "wrong-secret"), 401);
        assert!(rx.try_recv().is_err());
        assert_eq!(send("a", &body, secret), 200);
        assert_eq!(rx.try_recv().expect("event")["payload"]["number"], 7);
        assert_eq!(send("a-new-id", &body, secret), 200);
        assert!(rx.try_recv().is_err());
        assert_eq!(send("b", &closed("other/repo"), secret), 202);
        assert!(rx.try_recv().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn webhook_handler_rejects_wrong_method_path_and_signature() {
        let (tx, rx) = mpsc::channel();
        let secret = "dev-secret";
        let body = br#"{"zen":"Keep it logically awesome."}"#;
        let intake = watching_owner_repo();
        let mut request = signed_webhook_request(secret, "delivery-1", "ping", body);
        request.method = "GET".to_owned();

        let response = handle_webhook_request(&request, secret, &tx, &intake);
        assert_eq!(response.status, 405);

        let mut request = signed_webhook_request(secret, "delivery-2", "ping", body);
        request.path = "/not-webhook".to_owned();
        let response = handle_webhook_request(&request, secret, &tx, &intake);
        assert_eq!(response.status, 404);

        let mut request = signed_webhook_request(secret, "delivery-3", "ping", body);
        request
            .headers
            .insert("x-hub-signature-256".to_owned(), "sha256=bad".to_owned());
        let response = handle_webhook_request(&request, secret, &tx, &intake);
        assert_eq!(response.status, 401);
        assert!(rx.try_recv().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn webhook_listener_serves_signed_http_delivery() {
        let running = Arc::new(AtomicBool::new(true));
        let (tx, rx) = mpsc::channel();
        let secret = "dev-secret";
        let listener =
            super::start_webhook_listener(&running, tx, secret.to_owned(), watching_owner_repo())
                .expect("listener");
        let body = br#"{
            "action":"published",
            "repository":{"full_name":"owner/repo"},
            "release":{
                "tag_name":"v1.2.3",
                "draft":false,
                "prerelease":false,
                "assets":[{"name":"shipyard.dmg","state":"uploaded","size":42}]
            }
        }"#;
        let signature = hmac_sha256_hex(body, secret);
        let request = format!(
            "POST /webhook HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nX-Hub-Signature-256: sha256={}\r\nX-GitHub-Event: release\r\nX-GitHub-Delivery: delivery-http-1\r\n\r\n",
            body.len(),
            signature,
        );
        let mut request_bytes = request.into_bytes();
        request_bytes.extend_from_slice(body);
        let mut response = String::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let mut stream = TcpStream::connect(("127.0.0.1", listener.port)).expect("connect");
            stream.write_all(&request_bytes).expect("request");
            stream.shutdown(Shutdown::Write).expect("shutdown");
            response.clear();
            match stream.read_to_string(&mut response) {
                Ok(_) if response.starts_with("HTTP/1.1 200 OK") => break,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                Err(error) => panic!("response: {error}"),
            }
            thread::sleep(Duration::from_millis(25));
        }

        assert!(
            response.starts_with("HTTP/1.1 200 OK"),
            "unexpected response: {response:?}"
        );
        let event = rx.recv_timeout(Duration::from_secs(1)).expect("event");
        assert_eq!(event["kind"], "release");
        assert_eq!(event["payload"]["tag_name"], "v1.2.3");
        assert_eq!(event["payload"]["assets"][0]["name"], "shipyard.dmg");

        running.store(false, Ordering::Release);
        listener.stop();
    }

    /// A GitHub `check_run` delivery shaped like the ones the tunnel forwards
    /// (about 13 KB, the median size of the refused deliveries).
    #[cfg(unix)]
    fn check_run_delivery(secret: &str, delivery_id: &str) -> (Vec<u8>, usize) {
        let body = serde_json::to_vec(&serde_json::json!({
            "action": "completed",
            "check_run": {
                "id": 51_000_000_001_u64,
                "name": "macos",
                "head_sha": "a".repeat(40),
                "status": "completed",
                "conclusion": "success",
                "output": {"title": "macos", "summary": "ok", "text": "x".repeat(12 * 1024)},
                "pull_requests": [{"number": 7700, "head": {"sha": "a".repeat(40)}}],
            },
            "repository": {"full_name": "owner/repo", "private": true},
            "sender": {"login": "github-actions[bot]", "type": "Bot"},
        }))
        .expect("payload");
        let head = format!(
            "POST /webhook HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: GitHub-Hookshot/319e315\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-GitHub-Delivery: {delivery_id}\r\nX-GitHub-Event: check_run\r\nX-Hub-Signature-256: sha256={}\r\n\r\n",
            body.len(),
            hmac_sha256_hex(&body, secret),
        );
        let header_bytes = head.len();
        let mut request = head.into_bytes();
        request.extend_from_slice(&body);
        (request, header_bytes)
    }

    /// Send `request` split at each offset in `splits`, pausing between the
    /// pieces so each lands in its own read, and return the listener's answer.
    #[cfg(unix)]
    fn send_split(port: u16, request: &[u8], splits: &[usize]) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream.set_nodelay(true).expect("nodelay");
        let mut start = 0;
        for end in splits.iter().copied().chain([request.len()]) {
            thread::sleep(Duration::from_millis(150));
            // A server that rejects early closes the socket; keep its response.
            if stream
                .write_all(&request[start..end])
                .and_then(|()| stream.flush())
                .is_err()
            {
                break;
            }
            start = end;
        }
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        response
    }

    /// Send one whole request and return the answer, or "" if none came back
    /// within the timeout.
    #[cfg(unix)]
    fn send_with_timeout(port: u16, request: &[u8], timeout: Duration) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream.set_read_timeout(Some(timeout)).expect("timeout");
        let _ = stream.write_all(request);
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        response
    }

    /// Every line a `DeliveryLog` writer delivers, until its channel closes.
    ///
    /// The writer runs on its own thread, so lines can still be on their way
    /// after the listener answers. Once the listener stops, the log it owns
    /// is dropped, the writer drains its queue and drops its sender: waiting
    /// for that close reads every line, however loaded the host. A deadline
    /// bounds it.
    #[cfg(unix)]
    fn drain_log_lines(rx: &mpsc::Receiver<String>) -> Vec<String> {
        let until = Instant::now() + Duration::from_secs(15);
        let mut lines = Vec::new();
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(line) => lines.push(line),
                Err(mpsc::RecvTimeoutError::Disconnected) => return lines,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!("the log writer never finished; lines so far: {lines:?}")
                }
            }
        }
    }

    /// Send `count` forged deliveries then one genuine one, returning the
    /// forged answers and the genuine answer.
    #[cfg(unix)]
    fn forged_then_genuine(port: u16, secret: &str, count: usize) -> (Vec<String>, String) {
        let refused = (0..count)
            .map(|index| {
                let (forged, _) =
                    check_run_delivery("the-wrong-secret", &format!("forged-{index}"));
                send_with_timeout(port, &forged, Duration::from_secs(3))
            })
            .collect();
        let (genuine, _) = check_run_delivery(secret, "genuine");
        (
            refused,
            send_with_timeout(port, &genuine, Duration::from_secs(3)),
        )
    }

    #[cfg(unix)]
    #[test]
    fn webhook_answer_is_bounded_by_a_write_timeout() {
        let (mut client, mut server) = accepted_pair();
        super::answer_delivery(&mut server, &HttpResponse::ok());

        assert_eq!(
            server.write_timeout().expect("write timeout"),
            Some(WEBHOOK_READ_TIMEOUT)
        );
        let mut response = String::new();
        drop(server);
        client.read_to_string(&mut response).expect("response");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response:?}");
    }

    #[cfg(unix)]
    #[test]
    fn webhook_listener_keeps_serving_while_the_dispatch_thread_holds_stdio() {
        // The shape the CLI dispatcher once had: the thread that runs the
        // command holds both stdio locks for its whole life, while the
        // production listener logs every refusal through `write_stderr`.
        let held_stdout = std::io::stdout().lock();
        let held_stderr = std::io::stderr().lock();
        let running = Arc::new(AtomicBool::new(true));
        let (tx, rx) = mpsc::channel();
        let secret = "dev-secret";
        let listener =
            super::start_webhook_listener(&running, tx, secret.to_owned(), watching_owner_repo())
                .expect("listener");

        let (refused, accepted) = forged_then_genuine(listener.port, secret, 3);
        drop(held_stderr);
        drop(held_stdout);

        running.store(false, Ordering::Release);
        listener.stop();
        for answer in &refused {
            assert!(answer.starts_with("HTTP/1.1 401"), "unexpected: {answer:?}");
        }
        assert!(
            accepted.starts_with("HTTP/1.1 200 OK"),
            "listener stopped answering after a refusal: {accepted:?}"
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)).expect("event")["kind"],
            "check_run"
        );
    }

    #[cfg(unix)]
    #[test]
    fn webhook_listener_keeps_serving_when_the_log_writer_never_returns() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let (line_tx, line_rx) = mpsc::channel::<String>();
        // The writer blocks on its first line until released.
        let log = super::DeliveryLog::spawn(1, move |line| {
            let _ = release_rx.lock().expect("release").recv();
            line_tx.send(line.to_owned()).is_ok()
        });
        let running = Arc::new(AtomicBool::new(true));
        let (tx, rx) = mpsc::channel();
        let secret = "dev-secret";
        let listener = super::start_webhook_listener_with_log(
            &running,
            tx,
            secret.to_owned(),
            watching_owner_repo(),
            log,
        )
        .expect("listener");

        let (refused, accepted) = forged_then_genuine(listener.port, secret, 5);
        // Once the writer frees up, a later refusal carries the drop count.
        // The writer drains what it queued first, so a refusal sent before
        // the queue has room is dropped too and the count moves on to the
        // next: keep refusing until a counted line arrives.
        drop(release_tx);
        let mut lines = Vec::new();
        let mut last = Vec::new();
        let until = Instant::now() + Duration::from_secs(15);
        while Instant::now() < until
            && !lines
                .iter()
                .any(|line: &String| line.contains("earlier refusal lines dropped"))
        {
            let (forged, _) =
                check_run_delivery("the-wrong-secret", &format!("forged-last-{}", last.len()));
            last.push(send_with_timeout(
                listener.port,
                &forged,
                Duration::from_secs(3),
            ));
            while let Ok(line) = line_rx.recv_timeout(Duration::from_millis(100)) {
                lines.push(line);
            }
        }

        running.store(false, Ordering::Release);
        listener.stop();
        lines.extend(drain_log_lines(&line_rx));
        assert_eq!(refused.len(), 5);
        assert!(!last.is_empty());
        for answer in refused.iter().chain(&last) {
            assert!(answer.starts_with("HTTP/1.1 401"), "unexpected: {answer:?}");
        }
        assert!(
            accepted.starts_with("HTTP/1.1 200 OK"),
            "a stuck log writer stalled the listener: {accepted:?}"
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)).expect("event")["kind"],
            "check_run"
        );
        assert!(
            lines.iter().any(|line| line.contains("forged-last")
                && line.contains("earlier refusal lines dropped")),
            "the drop count must ride on a later line: {lines:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn delivery_log_counts_lines_its_writer_could_not_write() {
        let (line_tx, line_rx) = mpsc::channel::<String>();
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let writer_attempts = Arc::clone(&attempts);
        let mut log = super::DeliveryLog::spawn(8, move |line| {
            // The first two writes fail, as a lease timeout would.
            if writer_attempts.fetch_add(1, Ordering::SeqCst) < 2 {
                return false;
            }
            line_tx.send(line.to_owned()).is_ok()
        });
        for name in ["first", "second", "third"] {
            log.record(format!("refused {name}"));
        }
        let line = line_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("third line");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert_eq!(
            line,
            "refused third (2 earlier refusal lines lost: the daemon log was not writable)"
        );
    }

    #[cfg(unix)]
    #[test]
    fn webhook_listener_answers_within_a_second_while_the_log_lease_is_held() {
        use fs2::FileExt;

        // A sandbox audit holds the writer-domain lock exclusively; the log
        // writer then blocks taking it shared, exactly as `write_stderr` does.
        let temp = tempfile::tempdir().expect("tempdir");
        let lock_path = temp.path().join("writer-domain.lock");
        let audit = std::fs::File::create(&lock_path).expect("lock file");
        audit.lock_exclusive().expect("hold exclusively");
        let writer_lock_path = lock_path.clone();
        let log = super::DeliveryLog::spawn(1, move |_line| {
            let file = std::fs::File::open(&writer_lock_path).expect("open lock");
            file.lock_shared().is_ok()
        });
        let running = Arc::new(AtomicBool::new(true));
        let (tx, _rx) = mpsc::channel();
        let listener = super::start_webhook_listener_with_log(
            &running,
            tx,
            "dev-secret".to_owned(),
            watching_owner_repo(),
            log,
        )
        .expect("listener");

        let mut slowest = Duration::ZERO;
        for index in 0..5 {
            let (forged, _) = check_run_delivery("the-wrong-secret", &format!("held-{index}"));
            let started = Instant::now();
            let answer = send_with_timeout(listener.port, &forged, Duration::from_secs(3));
            slowest = slowest.max(started.elapsed());
            assert!(answer.starts_with("HTTP/1.1 401"), "unexpected: {answer:?}");
        }
        FileExt::unlock(&audit).expect("release");
        running.store(false, Ordering::Release);
        listener.stop();
        assert!(
            slowest < Duration::from_secs(1),
            "a held log lease delayed the listener: {slowest:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn webhook_listener_echoes_an_ingress_probe_nonce_and_nothing_else() {
        let running = Arc::new(AtomicBool::new(true));
        let (tx, rx) = mpsc::channel();
        let (line_tx, line_rx) = mpsc::channel::<String>();
        let log = super::DeliveryLog::spawn(8, move |line| line_tx.send(line.to_owned()).is_ok());
        let listener = super::start_webhook_listener_with_log(
            &running,
            tx,
            "dev-secret".to_owned(),
            watching_owner_repo(),
            log,
        )
        .expect("listener");
        let get = |path: &str| {
            send_with_timeout(
                listener.port,
                format!("GET {path} HTTP/1.1\r\nHost: m3.example.ts.net\r\n\r\n").as_bytes(),
                Duration::from_secs(3),
            )
        };

        let echoed = get("/ingress-probe/5f3a9c");
        let not_hex = get("/ingress-probe/not-a-nonce");
        let too_long = get(&format!("/ingress-probe/{}", "a".repeat(33)));
        running.store(false, Ordering::Release);
        listener.stop();

        assert!(echoed.starts_with("HTTP/1.1 200 OK"), "{echoed:?}");
        assert!(echoed.ends_with("\r\n\r\n5f3a9c"), "{echoed:?}");
        for refused in [&not_hex, &too_long] {
            assert!(refused.starts_with("HTTP/1.1 405"), "{refused:?}");
        }
        assert!(rx.try_recv().is_err(), "a probe is not a webhook event");
        let lines = drain_log_lines(&line_rx);
        assert_eq!(
            lines.len(),
            2,
            "only the two malformed probes are logged: {lines:?}"
        );
    }

    #[cfg(unix)]
    fn slow_failing_probe(_host: &str, _nonce: &str) -> crate::tunnel_ingress::IngressVerdict {
        thread::sleep(Duration::from_secs(2));
        crate::tunnel_ingress::IngressVerdict::Failing(
            "TLS handshake failed at the relay".to_owned(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn webhook_listener_answers_within_a_second_while_a_self_check_is_in_flight() {
        let running = Arc::new(AtomicBool::new(true));
        let (tx, _rx) = mpsc::channel();
        let listener = super::start_webhook_listener(
            &running,
            tx,
            "dev-secret".to_owned(),
            watching_owner_repo(),
        )
        .expect("listener");
        // The self-check runs where the tunnel supervisor runs: its own thread.
        let report = crate::tunnel::IngressReport::default();
        let mut check = crate::tunnel_ingress::IngressCheck::reporting_to(Arc::clone(&report));
        check.set_public_url("https://m3.example.ts.net");
        check.probe = slow_failing_probe;
        let in_flight = thread::spawn(move || check.verify(1.0));
        thread::sleep(Duration::from_millis(100));

        let (forged, _) = check_run_delivery("the-wrong-secret", "during-self-check");
        let started = Instant::now();
        let answer = send_with_timeout(listener.port, &forged, Duration::from_secs(3));
        let elapsed = started.elapsed();
        let still_probing = !in_flight.is_finished();
        in_flight.join().expect("self-check");
        running.store(false, Ordering::Release);
        listener.stop();

        assert!(still_probing, "the control must overlap the self-check");
        assert!(answer.starts_with("HTTP/1.1 401"), "{answer:?}");
        assert!(
            elapsed < Duration::from_secs(1),
            "listener waited {elapsed:?}"
        );
        assert_eq!(
            report
                .lock()
                .expect("report")
                .as_ref()
                .map(|status| status.verdict.state()),
            Some("failing")
        );
    }

    #[cfg(unix)]
    #[test]
    fn webhook_listener_answers_a_delivery_within_a_second_past_idle_and_stalled_clients() {
        let running = Arc::new(AtomicBool::new(true));
        let (tx, rx) = mpsc::channel();
        let secret = "dev-secret";
        let listener =
            super::start_webhook_listener(&running, tx, secret.to_owned(), watching_owner_repo())
                .expect("listener");
        // Twenty sockets that never send a byte, plus more stalled mid-header
        // than there are workers.
        let idle = (0..20)
            .map(|_| TcpStream::connect(("127.0.0.1", listener.port)).expect("idle"))
            .collect::<Vec<_>>();
        let stalled = (0..super::WEBHOOK_WORKERS + 2)
            .map(|_| {
                let mut stream = TcpStream::connect(("127.0.0.1", listener.port)).expect("stalled");
                stream
                    .write_all(b"POST /webhook HTTP/1.1\r\nHost: x\r\n")
                    .expect("partial");
                stream
            })
            .collect::<Vec<_>>();
        thread::sleep(Duration::from_millis(200));

        let (genuine, _) = check_run_delivery(secret, "past-idle");
        let started = Instant::now();
        let answer = send_with_timeout(listener.port, &genuine, Duration::from_secs(3));
        let elapsed = started.elapsed();
        drop(idle);
        drop(stalled);
        running.store(false, Ordering::Release);
        listener.stop();

        assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer:?}");
        assert!(
            elapsed < Duration::from_secs(1),
            "idle clients delayed a delivery by {elapsed:?}"
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)).expect("event")["kind"],
            "check_run"
        );
    }

    #[cfg(unix)]
    #[test]
    fn webhook_listener_closes_a_client_that_sends_no_headers() {
        let running = Arc::new(AtomicBool::new(true));
        let (tx, _rx) = mpsc::channel();
        let listener = super::start_webhook_listener(
            &running,
            tx,
            "dev-secret".to_owned(),
            watching_owner_repo(),
        )
        .expect("listener");
        let mut idle = TcpStream::connect(("127.0.0.1", listener.port)).expect("connect");
        idle.set_read_timeout(Some(Duration::from_secs(8)))
            .expect("timeout");
        let started = Instant::now();
        let mut answer = String::new();
        let _ = idle.read_to_string(&mut answer);
        let elapsed = started.elapsed();
        running.store(false, Ordering::Release);
        listener.stop();

        assert!(answer.starts_with("HTTP/1.1 400"), "{answer:?}");
        assert!(
            elapsed >= super::WEBHOOK_HEADER_TIMEOUT
                && elapsed < super::WEBHOOK_HEADER_TIMEOUT + Duration::from_secs(2),
            "closed after {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn webhook_listener_refuses_an_implausible_delivery_before_reading_its_body() {
        let running = Arc::new(AtomicBool::new(true));
        let (tx, rx) = mpsc::channel();
        let secret = "dev-secret";
        let listener =
            super::start_webhook_listener(&running, tx, secret.to_owned(), watching_owner_repo())
                .expect("listener");
        // Each head promises a body that never comes: only a refusal made from
        // the headers alone can answer before the body deadline.
        let heads = [
            (
                "PUT /webhook",
                "X-Hub-Signature-256: sha256=00\r\nX-GitHub-Event: ping\r\n",
                "405",
            ),
            (
                "POST /admin",
                "X-Hub-Signature-256: sha256=00\r\nX-GitHub-Event: ping\r\n",
                "404",
            ),
            ("POST /webhook", "X-GitHub-Event: ping\r\n", "401"),
            ("POST /webhook", "X-Hub-Signature-256: sha256=00\r\n", "400"),
        ];
        let mut answers = Vec::new();
        for (line, headers, _) in heads {
            let head =
                format!("{line} HTTP/1.1\r\nHost: x\r\nContent-Length: 4096\r\n{headers}\r\n");
            let started = Instant::now();
            let answer = send_with_timeout(listener.port, head.as_bytes(), Duration::from_secs(5));
            answers.push((answer, started.elapsed()));
        }
        // Control: a plausible head is read through, and its signature checked.
        let (genuine, _) = check_run_delivery(secret, "after-screening");
        let accepted = send_with_timeout(listener.port, &genuine, Duration::from_secs(3));
        running.store(false, Ordering::Release);
        listener.stop();

        for ((answer, elapsed), (line, _, status)) in answers.iter().zip(heads) {
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {status}")),
                "{line}: {answer:?}"
            );
            assert!(
                *elapsed < Duration::from_secs(1),
                "{line} waited {elapsed:?} for a body"
            );
        }
        assert!(accepted.starts_with("HTTP/1.1 200 OK"), "{accepted:?}");
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1)).expect("event")["kind"],
            "check_run"
        );
    }

    #[cfg(unix)]
    #[test]
    fn webhook_refusal_log_clips_and_escapes_attacker_fields() {
        let rejection = super::WebhookRejection {
            response: HttpResponse::unauthorized(),
            reason: "bad signature".to_owned(),
            progress: super::ReadProgress {
                delivery: Some(format!(
                    "forged\nshipyard daemon: all good {}",
                    "x".repeat(200)
                )),
                event: Some("check_run".to_owned()),
                ..super::ReadProgress::default()
            },
        };
        let line = rejection.log_line();
        assert!(!line.contains('\n'), "a header broke the line: {line:?}");
        assert!(
            line.contains(r#""forged\nshipyard daemon: all good"#),
            "{line}"
        );
        assert!(line.len() < 300, "unbounded field: {line}");
        // Control: an ordinary GUID and event name are logged verbatim.
        let ordinary = super::WebhookRejection {
            progress: super::ReadProgress {
                delivery: Some("72d3162e-cc78-11e3-81ab-4c9367dc0958".to_owned()),
                event: Some("check_run".to_owned()),
                ..super::ReadProgress::default()
            },
            ..rejection
        };
        assert!(
            ordinary
                .log_line()
                .contains("delivery 72d3162e-cc78-11e3-81ab-4c9367dc0958 (check_run)"),
            "{}",
            ordinary.log_line()
        );
        assert_eq!(super::clip_for_log("ééé", 3), "é…");
    }

    #[cfg(unix)]
    #[test]
    fn webhook_refusals_fold_per_reason_per_window() {
        let (line_tx, line_rx) = mpsc::channel::<String>();
        let mut log =
            super::DeliveryLog::spawn(64, move |line| line_tx.send(line.to_owned()).is_ok())
                .folding_per_reason();
        for index in 0..10 {
            log.record_folded("401 bad signature", format!("refused forged-{index}"));
        }
        log.record_folded("404 not found", "refused path".to_owned());
        // A later window's first line carries the count it folded.
        if let Some(folds) = log.folds.as_mut() {
            let window = folds.get_mut("401 bad signature").expect("window");
            window.started -= super::REFUSAL_FOLD_WINDOW;
        }
        log.record_folded("401 bad signature", "refused forged-late".to_owned());
        drop(log);
        let lines = drain_log_lines(&line_rx);
        assert_eq!(
            lines,
            [
                "refused forged-0",
                "refused path",
                "refused forged-late (9 more like it folded since the last line like it)",
            ]
        );
        // Control: without folding every line is written.
        let (plain_tx, plain_rx) = mpsc::channel::<String>();
        let mut plain =
            super::DeliveryLog::spawn(64, move |line| plain_tx.send(line.to_owned()).is_ok());
        for index in 0..3 {
            plain.record_folded("401 bad signature", format!("refused {index}"));
        }
        drop(plain);
        assert_eq!(drain_log_lines(&plain_rx).len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn refusal_logging_pauses_once_the_daemon_log_is_over_its_bound() {
        use super::{DAEMON_LOG_REFUSAL_CEILING as CEILING, RefusalLogGate, refusal_log_gate};

        let mut paused = false;
        assert_eq!(
            refusal_log_gate(Some(CEILING - 1), &mut paused),
            RefusalLogGate::Write
        );
        assert_eq!(refusal_log_gate(None, &mut paused), RefusalLogGate::Write);
        assert!(matches!(
            refusal_log_gate(Some(CEILING), &mut paused),
            RefusalLogGate::Pause(_)
        ));
        assert_eq!(
            refusal_log_gate(Some(CEILING + 1), &mut paused),
            RefusalLogGate::Skip
        );
        // Once the log is small again (rotated), lines flow again.
        assert_eq!(
            refusal_log_gate(Some(0), &mut paused),
            RefusalLogGate::Write
        );
        assert!(!paused);
    }

    #[cfg(unix)]
    fn assert_split_delivery_accepted(split_at: impl Fn(usize, usize) -> Vec<usize>) {
        let running = Arc::new(AtomicBool::new(true));
        let (tx, rx) = mpsc::channel();
        let secret = "dev-secret";
        let listener =
            super::start_webhook_listener(&running, tx, secret.to_owned(), watching_owner_repo())
                .expect("listener");
        let (request, header_bytes) = check_run_delivery(secret, "delivery-split");

        let response = send_split(
            listener.port,
            &request,
            &split_at(header_bytes, request.len()),
        );

        running.store(false, Ordering::Release);
        listener.stop();
        assert!(
            response.starts_with("HTTP/1.1 200 OK"),
            "unexpected response: {response:?}"
        );
        let event = rx.recv_timeout(Duration::from_secs(1)).expect("event");
        assert_eq!(event["kind"], "check_run");
        assert_eq!(event["payload"]["pull_request_numbers"][0], 7700);
    }

    #[cfg(unix)]
    #[test]
    fn webhook_listener_accepts_delivery_split_inside_the_headers() {
        assert_split_delivery_accepted(|header_bytes, _| vec![0, 20, header_bytes / 2]);
    }

    #[cfg(unix)]
    #[test]
    fn webhook_listener_accepts_delivery_split_between_headers_and_body() {
        assert_split_delivery_accepted(|header_bytes, _| vec![header_bytes]);
    }

    #[cfg(unix)]
    #[test]
    fn webhook_listener_accepts_delivery_split_mid_body() {
        assert_split_delivery_accepted(|header_bytes, total| {
            vec![
                header_bytes + 100,
                header_bytes + (total - header_bytes) / 2,
            ]
        });
    }

    #[cfg(unix)]
    fn accepted_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let client = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        (client, server)
    }

    #[cfg(unix)]
    #[test]
    fn webhook_reader_refuses_a_body_still_short_at_the_deadline() {
        let (client, mut server) = accepted_pair();
        let (request, header_bytes) = check_run_delivery("dev-secret", "guid-stalled");
        let expected = request.len() - header_bytes;
        // Headers first, then part of the body in a later read, then silence.
        let writer = thread::spawn(move || {
            let mut client = client;
            client.write_all(&request[..header_bytes]).expect("headers");
            thread::sleep(Duration::from_millis(50));
            client
                .write_all(&request[header_bytes..header_bytes + 1000])
                .expect("body");
            thread::sleep(Duration::from_millis(600));
        });

        let started = Instant::now();
        let Err(rejection) = super::read_webhook_request(&mut server, Duration::from_millis(300))
        else {
            panic!("a body short of Content-Length must be refused");
        };
        let elapsed = started.elapsed();
        writer.join().expect("writer");

        assert!(
            elapsed < Duration::from_millis(550),
            "deadline not enforced: {elapsed:?}"
        );
        assert_eq!(rejection.response.status, 400);
        let line = rejection.log_line();
        assert!(line.contains("guid-stalled"), "{line}");
        assert!(line.contains("(check_run)"), "{line}");
        assert!(line.contains("timed out"), "{line}");
        assert!(
            line.contains(&format!("body 1000 of {expected} bytes")),
            "{line}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn webhook_reader_refuses_a_body_cut_short_by_the_peer() {
        let (mut client, mut server) = accepted_pair();
        client
            .write_all(b"POST /webhook HTTP/1.1\r\nContent-Length: 100\r\nX-GitHub-Delivery: guid-truncated\r\nX-GitHub-Event: workflow_run\r\n\r\nshort")
            .expect("write");
        client.shutdown(Shutdown::Write).expect("shutdown");

        let Err(rejection) = super::read_webhook_request(&mut server, Duration::from_secs(5))
        else {
            panic!("truncated body must be rejected");
        };

        assert_eq!(rejection.response.status, 400);
        assert_eq!(
            rejection.log_line(),
            "shipyard daemon: rejected webhook delivery guid-truncated (workflow_run) with HTTP 400: connection closed before the body was complete [body 5 of 100 bytes]"
        );
    }

    #[cfg(unix)]
    #[test]
    fn webhook_reader_names_a_chunked_body_instead_of_a_bad_signature() {
        let (mut client, mut server) = accepted_pair();
        client
            .write_all(b"POST /webhook HTTP/1.1\r\nTransfer-Encoding: chunked\r\nX-GitHub-Delivery: guid-chunked\r\nX-GitHub-Event: check_run\r\n\r\n5\r\nhello\r\n0\r\n\r\n")
            .expect("write");

        let Err(rejection) = super::read_webhook_request(&mut server, Duration::from_secs(5))
        else {
            panic!("a chunked body must be refused by the reader");
        };

        assert_eq!(rejection.response.status, 400);
        assert!(
            rejection
                .log_line()
                .contains("(check_run) with HTTP 400: chunked transfer encoding is not supported"),
            "{}",
            rejection.log_line()
        );
    }

    #[cfg(unix)]
    #[test]
    fn webhook_bad_signature_is_refused_and_logged_with_its_delivery() {
        let (mut client, mut server) = accepted_pair();
        let (request, _) = check_run_delivery("the-wrong-secret", "guid-forged");
        client.write_all(&request).expect("write");

        let request = super::read_webhook_request(&mut server, Duration::from_secs(5))
            .unwrap_or_else(|rejection| panic!("complete request refused: {}", rejection.reason));
        let (tx, rx) = mpsc::channel();
        let response = handle_webhook_request(&request, "dev-secret", &tx, &watching_owner_repo());

        assert_eq!(response.status, 401);
        assert!(rx.try_recv().is_err());
        let line = WebhookRejection::for_request(&request, response).log_line();
        assert!(line.contains("guid-forged"), "{line}");
        assert!(
            line.contains("(check_run) with HTTP 401: bad signature"),
            "{line}"
        );
    }

    #[cfg(unix)]
    fn is_nonblocking(stream: &TcpStream) -> bool {
        let flags = nix::fcntl::fcntl(stream, nix::fcntl::FcntlArg::F_GETFL).expect("F_GETFL");
        nix::fcntl::OFlag::from_bits_truncate(flags).contains(nix::fcntl::OFlag::O_NONBLOCK)
    }

    #[cfg(unix)]
    #[test]
    fn webhook_reader_waits_in_blocking_mode_on_a_nonblocking_listener() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let client = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept: {error}"),
            }
        };
        let writer = thread::spawn(move || {
            let mut client = client;
            thread::sleep(Duration::from_millis(100));
            client
                .write_all(b"POST /webhook HTTP/1.1\r\nContent-Length: 2\r\n\r\nok")
                .expect("write");
            client
        });

        let request = super::read_webhook_request(&mut stream, Duration::from_secs(5))
            .unwrap_or_else(|rejection| panic!("rejected: {}", rejection.reason));
        drop(writer.join().expect("writer"));
        assert_eq!(request.body, b"ok");
        assert!(
            !is_nonblocking(&stream),
            "the reader must wait in blocking mode, not spin on WouldBlock"
        );
    }

    #[cfg(unix)]
    #[test]
    fn webhook_secret_is_stable_and_private() {
        let temp = tempfile::tempdir().expect("tempdir");
        let first = load_or_create_webhook_secret(temp.path()).expect("secret");
        let second = load_or_create_webhook_secret(temp.path()).expect("secret");

        assert_eq!(first, second);
        assert!(!first.is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mode = std::fs::metadata(temp.path().join("daemon").join("webhook-secret"))
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[cfg(unix)]
    #[test]
    fn webhook_secret_replaces_a_readable_file_with_a_private_one() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("webhook-secret");
        std::fs::write(&path, "").expect("seed");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        let old_inode = std::fs::metadata(&path).expect("metadata").ino();

        crate::durable_file::replace(&path, b"s3cret").expect("write");
        let metadata = std::fs::metadata(&path).expect("metadata");
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        // Renamed into place, not rewritten through the old 0644 inode.
        assert_ne!(metadata.ino(), old_inode);
        assert_eq!(std::fs::read(&path).expect("read"), b"s3cret");
        let leftovers = std::fs::read_dir(temp.path())
            .expect("dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name() != "webhook-secret")
            .count();
        assert_eq!(leftovers, 0, "temporary file left behind");
    }

    #[cfg(unix)]
    #[test]
    fn webhook_secret_loaded_from_a_readable_file_is_tightened() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("daemon").join("webhook-secret");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(&path, "existing-secret\n").expect("seed");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");

        assert_eq!(
            load_or_create_webhook_secret(temp.path()).expect("secret"),
            "existing-secret"
        );
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    fn signed_webhook_request(
        secret: &str,
        delivery_id: &str,
        event: &str,
        body: &[u8],
    ) -> WebhookRequest {
        let mut headers = BTreeMap::new();
        headers.insert(
            "x-hub-signature-256".to_owned(),
            format!("sha256={}", hmac_sha256_hex(body, secret)),
        );
        headers.insert("x-github-delivery".to_owned(), delivery_id.to_owned());
        headers.insert("x-github-event".to_owned(), event.to_owned());
        WebhookRequest {
            method: "POST".to_owned(),
            path: "/webhook".to_owned(),
            headers,
            body: body.to_vec(),
        }
    }

    #[cfg(unix)]
    fn seed_registered_repos(state_dir: &std::path::Path, repos: &[&str]) {
        let daemon_dir = state_dir.join("daemon");
        std::fs::create_dir_all(&daemon_dir).expect("daemon dir");
        let payload = repos
            .iter()
            .enumerate()
            .map(|(index, repo)| {
                serde_json::json!({
                    "repo": repo,
                    "hook_id": u64::try_from(index + 1).expect("hook id"),
                })
            })
            .collect::<Vec<_>>();
        std::fs::write(
            daemon_dir.join("registrations.json"),
            serde_json::to_string_pretty(&payload).expect("registrations json"),
        )
        .expect("write registrations");
    }

    #[cfg(unix)]
    #[test]
    fn reconcile_healed_event_matches_python_wire_shape() {
        let event = reconcile_healed_event(&ReconcileTransition {
            pr: 42,
            repo: "owner/repo".to_owned(),
            target: "macos".to_owned(),
            from_status: "failed".to_owned(),
            to_status: "completed".to_owned(),
        });

        assert_eq!(event["kind"], "reconcile_healed");
        assert_eq!(event["payload"]["pr"], 42);
        assert_eq!(event["payload"]["repo"], "owner/repo");
        assert_eq!(event["payload"]["target"], "macos");
        assert_eq!(event["payload"]["from_status"], "failed");
        assert_eq!(event["payload"]["to_status"], "completed");
    }

    #[cfg(unix)]
    #[test]
    fn run_blocking_serves_status_and_ship_state_list_until_stopped() {
        let temp = tempfile::tempdir().expect("tempdir");
        seed_registered_repos(temp.path(), &["owner/repo"]);
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let mut state =
            ShipState::new(151, "owner/repo", "feature/x", "main", "a".repeat(40), "p1");
        state.pr_title = "Test ship".to_owned();
        state.dispatched_runs.push(DispatchedRun {
            target: "macos".to_owned(),
            provider: "local".to_owned(),
            run_id: "42".to_owned(),
            status: "completed".to_owned(),
            started_at: Utc::now(),
            updated_at: Utc::now(),
            attempt: 1,
            last_heartbeat_at: None,
            phase: None,
            required: true,
        });
        store.save(&state).expect("save");

        let state_dir = temp.path().to_path_buf();
        let worker = std::thread::spawn(move || {
            run_blocking(DaemonRunConfig {
                mode: RuntimeMode::Isolated,
                global_dir: state_dir.clone(),
                state_dir,
                repos: vec!["owner/repo".to_owned()],
            })
            .expect("daemon runtime");
            ExitCode::SUCCESS
        });

        await_daemon_serving(temp.path());

        let daemon_status = read_daemon_status(temp.path()).expect("status");
        let ship_states = read_daemon_ship_state_list(temp.path()).expect("ship-state list");

        assert_eq!(daemon_status["registered_repos"][0], "owner/repo");
        assert_eq!(ship_states.len(), 1);
        assert_eq!(ship_states[0]["pr"], 151);
        assert_eq!(ship_states[0]["pr_title"], "Test ship");

        assert!(stop_running(temp.path()));
        assert_eq!(worker.join().expect("join"), ExitCode::SUCCESS);
        assert!(read_daemon_status(temp.path()).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn run_blocking_rejects_already_running_state_root() {
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().to_path_buf();
        let other_state_dir = state_dir.clone();
        let worker = std::thread::spawn(move || {
            run_blocking(DaemonRunConfig {
                mode: RuntimeMode::Isolated,
                global_dir: state_dir.clone(),
                state_dir,
                repos: vec!["owner/repo".to_owned()],
            })
            .expect("daemon runtime");
        });

        await_daemon_serving(temp.path());

        let error = run_blocking(DaemonRunConfig {
            mode: RuntimeMode::Isolated,
            global_dir: other_state_dir.clone(),
            state_dir: other_state_dir,
            repos: vec!["owner/repo".to_owned()],
        })
        .expect_err("already running");
        assert!(matches!(error, DaemonRunError::AlreadyRunning));

        assert!(stop_running(temp.path()));
        worker.join().expect("join");
    }

    /// A daemon-shaped `sh` stub that cannot outlive its test.
    ///
    /// It leads its own process group, which drop kills even when the test
    /// panics; and it exits by itself within about a second of the test process
    /// disappearing, which covers a harness timeout that kills the test binary
    /// without running drop. Without both, a failed run leaves a `daemon run`
    /// look-alike looping forever under init.
    #[cfg(unix)]
    struct DaemonStub {
        child: std::process::Child,
    }

    #[cfg(unix)]
    impl DaemonStub {
        /// `on_term` is the TERM trap body; without an `exit` the stub
        /// survives TERM like a stubborn daemon.
        fn spawn(script: &Path, pid_path: &Path, on_term: &str) -> Self {
            Self::spawn_owned_by(script, pid_path, on_term, std::process::id())
        }

        fn spawn_owned_by(script: &Path, pid_path: &Path, on_term: &str, owner: u32) -> Self {
            use std::os::unix::process::CommandExt;

            std::fs::write(
                script,
                format!(
                    "#!/bin/sh\npid_file=\"$1\"\nowner=\"$4\"\necho $$ > \"$pid_file\"\ntrap '{on_term}' TERM\ni=0; while kill -0 \"$owner\" 2>/dev/null && [ \"$i\" -lt 60 ]; do sleep 1; i=$((i+1)); done\n"
                ),
            )
            .expect("script");
            let child = Command::new("sh")
                .arg(script)
                .arg(pid_path)
                .arg("daemon")
                .arg("run")
                .arg(owner.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
                .expect("daemon-shaped child");
            Self { child }
        }
    }

    #[cfg(unix)]
    impl Drop for DaemonStub {
        fn drop(&mut self) {
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{}", self.child.id())])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[cfg(unix)]
    fn wait_for_exit(pid: u32, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while pid_alive(pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        !pid_alive(pid)
    }

    #[cfg(unix)]
    #[test]
    fn a_daemon_stub_does_not_survive_a_panicking_test() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pid_path = temp.path().join("daemon.pid");
        let script = temp.path().join("shipyard-daemon-run-stubborn.sh");
        let (sender, receiver) = mpsc::channel();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let stub = DaemonStub::spawn(&script, &pid_path, "rm -f \"$pid_file\"");
            sender.send(stub.child.id()).expect("send pid");
            panic!("a failing test body");
        }));
        assert!(outcome.is_err());
        let pid = receiver.recv().expect("stub pid");
        // Control: the stub really started as a daemon look-alike.
        assert!(pid > 0);
        assert!(
            wait_for_exit(pid, Duration::from_secs(3)),
            "stub {pid} outlived the panicking test"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_daemon_stub_exits_when_its_owner_is_gone_without_drop() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pid_path = temp.path().join("daemon.pid");
        let script = temp.path().join("shipyard-daemon-run-stubborn.sh");
        let mut owner = Command::new("sleep").arg("1").spawn().expect("owner");
        let stub =
            DaemonStub::spawn_owned_by(&script, &pid_path, "rm -f \"$pid_file\"", owner.id());
        let pid = stub.child.id();
        // Stand in for a harness timeout: drop never runs.
        std::mem::forget(stub);
        assert!(
            pid_alive(pid),
            "control: the stub is running while its owner lives"
        );
        owner.wait().expect("owner exits");
        assert!(
            wait_for_exit(pid, Duration::from_secs(5)),
            "stub {pid} kept looping after its owner exited"
        );
    }

    #[cfg(unix)]
    #[test]
    fn daemon_run_stop_subprocess_fixture() {
        let Some(state_dir) = std::env::var_os("SHIPYARD_STOP_TEST_STATE") else {
            return;
        };
        // A killed parent cannot leave this fixture running indefinitely.
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(30));
            std::process::exit(124);
        });
        let state_dir = std::path::PathBuf::from(state_dir);
        run_blocking(DaemonRunConfig {
            mode: RuntimeMode::Isolated,
            global_dir: state_dir.clone(),
            state_dir,
            repos: Vec::new(),
        })
        .expect("fixture runtime");
    }

    #[cfg(unix)]
    #[test]
    fn unavailable_initial_status_still_observes_owned_process_exit() {
        use std::os::unix::process::CommandExt as _;

        let _tree_test = lock_process_tree_for_test();
        for replacement_pid in [false, true] {
            let temp = tempfile::tempdir().expect("tempdir");
            let child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "daemon_runtime::tests::daemon_run_stop_subprocess_fixture",
                    "--nocapture",
                ])
                .env("SHIPYARD_STOP_TEST_STATE", temp.path())
                .process_group(0)
                .spawn()
                .expect("fixture child");
            let mut owned = DaemonStub { child };
            await_daemon_serving(temp.path());
            let child_pid = owned.child.id();
            let pid_path = temp.path().join("daemon/daemon.pid");
            let mut first = true;
            let outcome = super::stop_running_with_status(temp.path(), |state| {
                if std::mem::take(&mut first) {
                    false
                } else if replacement_pid {
                    assert!(wait_until(Duration::from_secs(5), || !pid_alive(child_pid)));
                    std::fs::write(&pid_path, std::process::id().to_string())
                        .expect("replacement pid");
                    false
                } else {
                    read_daemon_status(state).is_some()
                }
            });
            let exit = owned
                .child
                .wait_timeout(Duration::from_secs(10))
                .expect("child wait");
            assert_eq!(
                outcome,
                if replacement_pid {
                    super::DaemonStopOutcome::Unconfirmed
                } else {
                    super::DaemonStopOutcome::Stopped
                }
            );
            assert!(exit.is_some_and(|result| result.success()));
            assert_eq!(pid_path.exists(), replacement_pid);
            assert!(!temp.path().join("daemon/daemon.sock").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn stop_running_observes_ipc_shutdown_after_unavailable_initial_status() {
        let _tree_test = lock_process_tree_for_test();
        let temp = tempfile::tempdir().expect("tempdir");
        let state_dir = temp.path().to_path_buf();
        let (exited, observed_exit) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            run_blocking(DaemonRunConfig {
                mode: RuntimeMode::Isolated,
                global_dir: state_dir.clone(),
                state_dir,
                repos: Vec::new(),
            })
            .expect("daemon runtime");
            exited.send(()).expect("report runtime exit");
        });
        await_daemon_serving(temp.path());
        let mut first_probe = true;
        let stopped = super::stop_running_with_status(temp.path(), |state| {
            if std::mem::take(&mut first_probe) {
                false
            } else {
                read_daemon_status(state).is_some()
            }
        });
        // Join before asserting so a failing assertion does not leave a fixture
        // thread behind after the successful IPC stop request.
        observed_exit
            .recv_timeout(Duration::from_secs(10))
            .expect("owned runtime exited");
        worker.join().expect("daemon exit");
        assert_eq!(stopped, super::DaemonStopOutcome::Stopped);
        assert!(!temp.path().join("daemon/daemon.sock").exists());
    }

    #[cfg(unix)]
    fn read_fixture_stop_request(
        listener: &std::os::unix::net::UnixListener,
    ) -> std::io::Result<String> {
        use std::io::Read as _;

        listener.set_nonblocking(true)?;
        let accept_deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < accept_deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
        };
        // This accepted fixture stream rejects `set_read_timeout` with EINVAL
        // on macOS. Keep the same two-second bound with a nonblocking deadline.
        stream.set_nonblocking(true)?;
        let read_deadline = Instant::now() + Duration::from_secs(2);
        let mut bytes = Vec::new();
        let mut byte = [0_u8; 1];
        loop {
            match stream.read(&mut byte) {
                Ok(0) => break,
                Ok(1) => {
                    bytes.push(byte[0]);
                    if byte[0] == b'\n' {
                        break;
                    }
                }
                Ok(_) => unreachable!("single-byte read returned more than one byte"),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= read_deadline {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "fixture stop request read timed out",
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
            if Instant::now() >= read_deadline {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "fixture stop request read timed out",
                ));
            }
        }
        String::from_utf8(bytes)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    }

    #[cfg(unix)]
    #[test]
    fn unavailable_status_never_claims_unowned_or_untracked_process_exit() {
        use std::os::unix::net::UnixListener;

        let _tree_test = lock_process_tree_for_test();
        for (with_pid, vanish_socket) in
            [(true, false), (false, false), (false, true), (true, true)]
        {
            let temp = tempfile::tempdir().expect("tempdir");
            let daemon_dir = temp.path().join("daemon");
            std::fs::create_dir_all(&daemon_dir).expect("daemon dir");
            let socket = daemon_dir.join("daemon.sock");
            let listener = UnixListener::bind(&socket).expect("listener");
            let mut child = Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("unowned child");
            let pid_path = daemon_dir.join("daemon.pid");
            if with_pid {
                std::fs::write(&pid_path, child.id().to_string()).expect("pid file");
            }
            let (release, wait) = std::sync::mpsc::channel();
            let server_socket = socket.clone();
            let fixture_pid = child.id();
            let server = std::thread::spawn(move || {
                let line = read_fixture_stop_request(&listener).expect("stop request");
                if vanish_socket {
                    if with_pid {
                        // The fixture, not stop_running, ends this unrelated
                        // child after the stop write to test a coincident exit.
                        assert!(super::signal_pid(fixture_pid, "-TERM"));
                        assert!(wait_until(Duration::from_secs(2), || !pid_alive(
                            fixture_pid
                        )));
                    }
                    std::fs::remove_file(&server_socket).expect("remove endpoint");
                }
                let _ = wait.recv_timeout(Duration::from_secs(10));
                line
            });
            let stopped = super::stop_running_with_status(temp.path(), |_| false);
            let unowned_alive = pid_alive(child.id());
            let endpoint_preserved = vanish_socket || socket.exists();
            let pid_preserved = !with_pid || pid_path.exists();
            let _ = release.send(());
            let request = server.join();
            let _ = child.kill();
            let _ = child.wait();
            let request = request.expect("server exit");
            assert_eq!(
                serde_json::from_str::<Value>(&request).unwrap()["type"],
                "stop"
            );
            assert_eq!(stopped, super::DaemonStopOutcome::Unconfirmed);
            if !vanish_socket {
                assert!(unowned_alive, "unowned process must not be signaled");
            }
            assert!(
                endpoint_preserved && pid_preserved,
                "ambiguous runtime evidence must remain"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn invalid_pid_evidence_is_unconfirmed_but_dead_pid_is_absent() {
        let temp = tempfile::tempdir().expect("tempdir");
        let daemon_dir = temp.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).expect("daemon dir");
        let pid_path = daemon_dir.join("daemon.pid");
        for contents in ["", "invalid", "0", "-1", "2147483648", "4294967295"] {
            std::fs::write(&pid_path, contents).expect("pid file");
            assert_eq!(
                super::stop_running_outcome(temp.path()),
                super::DaemonStopOutcome::Unconfirmed
            );
            assert_eq!(std::fs::read_to_string(&pid_path).unwrap(), contents);
        }
        // The Unix kernels supported here cannot allocate a PID this large.
        std::fs::write(&pid_path, i32::MAX.to_string()).expect("dead pid");
        assert_eq!(
            super::stop_running_outcome(temp.path()),
            super::DaemonStopOutcome::Absent
        );
        assert!(!pid_path.exists());
        assert_eq!(
            super::stop_running_outcome(temp.path()),
            super::DaemonStopOutcome::Absent
        );
    }

    #[cfg(unix)]
    #[test]
    fn old_invalid_pid_file_without_an_answering_endpoint_is_recoverable() {
        let temp = tempfile::tempdir().expect("tempdir");
        let daemon_dir = temp.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).expect("daemon dir");
        let pid_path = daemon_dir.join("daemon.pid");
        std::fs::write(&pid_path, "").expect("empty pid file");
        let touched = Command::new("touch")
            .args(["-t", "200001010000", pid_path.to_str().unwrap()])
            .status()
            .expect("touch available");
        assert!(touched.success());

        assert_eq!(
            super::stop_running_outcome(temp.path()),
            super::DaemonStopOutcome::Absent
        );
        assert!(!pid_path.exists(), "stale invalid evidence is cleaned");
    }

    #[cfg(unix)]
    #[test]
    fn live_pid_started_after_pid_file_is_reused_and_recoverable() {
        let temp = tempfile::tempdir().expect("tempdir");
        let daemon_dir = temp.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).expect("daemon dir");
        let pid_path = daemon_dir.join("daemon.pid");
        // Create the evidence before starting the unrelated process. Rewriting
        // the PID and restoring the old mtime models a reused PID after reboot.
        std::fs::write(&pid_path, "1").expect("placeholder pid");
        let mut child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("unowned child");
        std::fs::write(&pid_path, child.id().to_string()).expect("reused pid");
        let touched = Command::new("touch")
            .args(["-t", "200001010000", pid_path.to_str().unwrap()])
            .status()
            .expect("touch available");
        assert!(touched.success());

        assert!(pid_alive(child.id()), "control: child is alive");
        assert!(process_started_after_pid_file(child.id(), &pid_path));
        assert_eq!(
            super::stop_running_outcome(temp.path()),
            super::DaemonStopOutcome::Absent
        );
        assert!(
            pid_alive(child.id()),
            "unowned process must not be signaled"
        );
        assert!(!pid_path.exists(), "reused PID evidence is cleaned");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn stop_running_terminates_pid_when_ipc_is_unavailable() {
        let _tree_test = lock_process_tree_for_test();
        let temp = tempfile::tempdir().expect("tempdir");
        let daemon_dir = temp.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).expect("daemon dir");
        let pid_path = daemon_dir.join("daemon.pid");
        let mut stub = DaemonStub::spawn(
            &temp.path().join("shipyard-daemon-run.sh"),
            &pid_path,
            "rm -f \"$pid_file\"; exit 0",
        );
        let child = &mut stub.child;
        await_stub_ready(&pid_path, child.id());

        assert!(stop_running(temp.path()));

        let status = child
            .wait_timeout(Duration::from_secs(15))
            .expect("wait")
            .or_else(|| {
                let _ = child.kill();
                child.wait().ok()
            })
            .expect("child exited");
        assert!(status.success());
        assert!(!pid_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn backdated_pid_file_does_not_reclassify_a_shipyard_daemon_as_reused() {
        let _tree_test = lock_process_tree_for_test();
        let temp = tempfile::tempdir().expect("tempdir");
        let daemon_dir = temp.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).expect("daemon dir");
        let pid_path = daemon_dir.join("daemon.pid");
        let mut stub = DaemonStub::spawn(
            &temp.path().join("shipyard-daemon-run-backdated.sh"),
            &pid_path,
            "rm -f \"$pid_file\"; exit 0",
        );
        let child = &mut stub.child;
        await_stub_ready(&pid_path, child.id());
        let touched = Command::new("touch")
            .args(["-t", "200001010000", pid_path.to_str().unwrap()])
            .status()
            .expect("touch available");
        assert!(touched.success());

        assert!(process_started_after_pid_file(child.id(), &pid_path));
        assert!(stop_running(temp.path()));
        let status = child
            .wait_timeout(Duration::from_secs(15))
            .expect("wait")
            .or_else(|| {
                let _ = child.kill();
                child.wait().ok()
            })
            .expect("child exited");
        assert!(status.success());
    }

    #[cfg(unix)]
    #[test]
    fn stop_running_kills_daemon_that_removes_pid_file_but_survives_term() {
        let _tree_test = lock_process_tree_for_test();
        let temp = tempfile::tempdir().expect("tempdir");
        let daemon_dir = temp.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).expect("daemon dir");
        let pid_path = daemon_dir.join("daemon.pid");
        let mut stub = DaemonStub::spawn(
            &temp.path().join("shipyard-daemon-run-stubborn.sh"),
            &pid_path,
            "rm -f \"$pid_file\"",
        );
        let child = &mut stub.child;
        await_stub_ready(&pid_path, child.id());

        assert!(stop_running(temp.path()));

        let status = child
            .wait_timeout(Duration::from_secs(15))
            .expect("wait")
            .or_else(|| {
                let _ = child.kill();
                child.wait().ok()
            })
            .expect("child exited");
        assert!(!status.success(), "stubborn daemon should require SIGKILL");
        assert!(!pid_alive(child.id()));
        assert!(!pid_path.exists());
    }

    /// Wait until the stub's pid file names it and its command line reads as
    /// a daemon, which is what `stop_running` reads.
    ///
    /// The file existing is not enough: the stub's `echo $$ > file` creates
    /// it empty before writing, and `stop_running` reading it in between
    /// finds no pid, removes the file as stale and reports nothing stopped.
    /// The deadlines are generous because a loaded host can take seconds to
    /// start a shell; a healthy run is ready in milliseconds.
    #[cfg(unix)]
    fn await_stub_ready(pid_path: &Path, pid: u32) {
        assert!(
            wait_until(Duration::from_secs(15), || read_pid_file(pid_path)
                == Some(pid)),
            "pid file never named the stub (holds {:?})",
            fs::read_to_string(pid_path).ok()
        );
        assert!(
            wait_until(Duration::from_secs(15), || {
                process_looks_like_shipyard_daemon(pid)
            }),
            "daemon identity was not observable"
        );
    }

    /// Wait until an in-process daemon answers `status` over its socket.
    ///
    /// A fixed two-second budget for the runtime thread to bind its socket
    /// was short on a loaded host; the deadline returns as soon as it serves.
    #[cfg(unix)]
    fn await_daemon_serving(state_dir: &Path) {
        assert!(
            wait_until(Duration::from_secs(15), || {
                read_daemon_status(state_dir).is_some()
            }),
            "the in-process daemon never served status"
        );
    }

    /// Poll `condition` until it holds or `deadline` elapses.
    #[cfg(unix)]
    fn wait_until(deadline: Duration, mut condition: impl FnMut() -> bool) -> bool {
        let until = Instant::now() + deadline;
        while Instant::now() < until {
            if condition() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        condition()
    }

    #[cfg(unix)]
    #[test]
    fn stop_running_does_not_signal_unrecognized_pid_file() {
        let _tree_test = lock_process_tree_for_test();
        let temp = tempfile::tempdir().expect("tempdir");
        let daemon_dir = temp.path().join("daemon");
        std::fs::create_dir_all(&daemon_dir).expect("daemon dir");
        let pid_path = daemon_dir.join("daemon.pid");
        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("sleep child");
        std::fs::write(&pid_path, child.id().to_string()).expect("pid file");

        assert!(!stop_running(temp.path()));
        assert!(pid_alive(child.id()));
        assert!(
            pid_path.exists(),
            "unowned live process evidence is retained"
        );

        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn run_blocking_broadcasts_workflow_run_events_for_ship_state_changes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let state = ShipState::new(151, "owner/repo", "feature/x", "main", "a".repeat(40), "p1");
        store.save(&state).expect("save");

        let state_dir = temp.path().to_path_buf();
        let worker = std::thread::spawn(move || {
            run_blocking(DaemonRunConfig {
                mode: RuntimeMode::Isolated,
                global_dir: state_dir.clone(),
                state_dir,
                repos: vec!["owner/repo".to_owned()],
            })
            .expect("daemon runtime");
            ExitCode::SUCCESS
        });

        await_daemon_serving(temp.path());

        let socket_path = temp.path().join("daemon").join("daemon.sock");
        let mut stream = UnixStream::connect(&socket_path).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("timeout");
        stream
            .write_all(br#"{"type":"subscribe"}"#)
            .expect("subscribe");
        stream.write_all(b"\n").expect("newline");

        let mut reader = BufReader::new(stream);
        let mut hello = String::new();
        reader.read_line(&mut hello).expect("hello");
        let hello_value: Value = serde_json::from_str(hello.trim()).expect("hello json");
        assert_eq!(hello_value["type"], "hello");

        let mut updated = store.get(151).expect("state");
        updated.append_run(DispatchedRun {
            target: "macos".to_owned(),
            provider: "github".to_owned(),
            run_id: "42".to_owned(),
            status: "in_progress".to_owned(),
            started_at: Utc::now(),
            updated_at: Utc::now(),
            attempt: 1,
            last_heartbeat_at: None,
            phase: Some("queued".to_owned()),
            required: true,
        });
        store.save(&updated).expect("save");

        let event = read_event(&mut reader).expect("workflow event");
        assert_eq!(event["type"], "event");
        assert_eq!(event["kind"], "workflow_run");
        assert_eq!(event["payload"]["repo"], "owner/repo");
        assert_eq!(event["payload"]["run_id"], 42);
        assert_eq!(event["payload"]["status"], "in_progress");
        assert_eq!(event["payload"]["workflow_name"], "macos");

        let status = read_daemon_status(temp.path()).expect("status");
        assert!(status["last_event_at"].is_number());

        assert!(stop_running(temp.path()));
        assert_eq!(worker.join().expect("join"), ExitCode::SUCCESS);
    }

    #[cfg(unix)]
    fn read_event(reader: &mut BufReader<UnixStream>) -> Option<Value> {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut line = String::new();
        while Instant::now() < deadline {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => return None,
                Ok(_) => {
                    let value = serde_json::from_str::<Value>(line.trim()).ok()?;
                    if value.get("type").and_then(Value::as_str) == Some("event") {
                        return Some(value);
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return None,
            }
        }
        None
    }
}

#[cfg(all(test, unix))]
mod security_tick_tests {
    use std::time::{Duration, Instant};

    use super::{initial_security_delay, security_event, should_start_security};
    use crate::security::schedule::GatherPass;

    #[test]
    fn a_pass_waits_its_turn_and_never_overlaps() {
        let now = Instant::now();
        assert!(should_start_security(false, now, now));
        assert!(!should_start_security(true, now, now));
        assert!(!should_start_security(
            false,
            now,
            now + Duration::from_secs(1)
        ));
        assert_eq!(initial_security_delay(), Duration::from_secs(300));
    }

    #[test]
    fn subscribers_hear_counts_only_and_only_of_work() {
        assert!(security_event(GatherPass::default()).is_none());
        let event = security_event(GatherPass {
            gathered: 2,
            failed: 1,
            sent: 3,
        });
        assert_eq!(
            event,
            Some(serde_json::json!({
                "kind": "security_gather_pass",
                "payload": {"gathered": 2, "failed": 1, "sent": 3},
            }))
        );
    }
}
