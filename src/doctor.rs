use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::Value;

use crate::cloud::{GitHubActions, workflow_run_is_newer};
use crate::config::LoadedConfig;
use crate::daemon_version::{DaemonVersionRelation, read_daemon_version_relation};
use crate::executor::dispatch::{
    ExecutorDispatcher, ResolvedBackend, ResolvedTarget, resolve_targets,
};
use crate::gh::{
    GhAuthPolicy, GhAuthSourceSummary, GhAuthSummary, GhClient, GhPrepareError, GhSupervision,
};
use crate::identity::RuntimeMode;
use crate::job::ValidationMode;

pub mod stuck_git;

const RELEASE_CHAIN_WORKFLOW: &str = "auto-release.yml";
const RELEASE_CHAIN_POLL_ATTEMPTS: usize = 30;
const RELEASE_CHAIN_POLL_INTERVAL_SECS: u64 = 10;
const CLEANUP_STATUS_RELATIVE_PATH: &str = "cleanup/last-run.json";
const CLEANUP_STATUS_MIN_STALE_AGE: Duration = Duration::hours(48);
const CLEANUP_DEFAULT_INTERVAL_SECS: i64 = 86_400;

/// A single doctor entry shown in one section of the report.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DoctorEntry {
    /// Whether the check passed.
    pub ok: bool,
    /// Short version or summary line when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Detailed explanation when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Error summary when the tool is missing or broken.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl DoctorEntry {
    fn ok(version: impl Into<String>) -> Self {
        Self {
            ok: true,
            version: Some(version.into()),
            detail: None,
            error: None,
        }
    }

    fn missing() -> Self {
        Self {
            ok: false,
            version: None,
            detail: None,
            error: Some("not installed".to_owned()),
        }
    }
}

/// Structured doctor report consumed by the CLI and GUI.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DoctorReport {
    /// Overall readiness result.
    pub ready: bool,
    /// Sectioned doctor checks.
    pub checks: BTreeMap<String, BTreeMap<String, DoctorEntry>>,
}

/// Abstraction over command probing for testability.
pub trait CommandProbe {
    /// Return a single-line version string on success.
    fn probe(&self, command: &str, args: &[&str]) -> Option<String>;

    /// Return full command output when a check needs more than one line.
    fn run(&self, command: &str, args: &[&str]) -> Option<DoctorCommandOutput> {
        self.probe(command, args).map(|stdout| DoctorCommandOutput {
            success: true,
            stdout,
            stderr: String::new(),
        })
    }
}

/// Captured output from a doctor command probe.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DoctorCommandOutput {
    /// Whether the command exited successfully.
    pub success: bool,
    /// Captured standard output.
    pub stdout: String,
    /// Captured standard error.
    pub stderr: String,
}

/// Default probe implementation that shells out to the local machine.
pub struct SystemCommandProbe;

impl CommandProbe for SystemCommandProbe {
    fn probe(&self, command: &str, args: &[&str]) -> Option<String> {
        let output = self.run(command, args)?;
        let stdout = output.stdout;
        let stderr = output.stderr;
        let line = stdout
            .lines()
            .find(|line| !line.trim().is_empty())
            .or_else(|| stderr.lines().find(|line| !line.trim().is_empty()))?;
        Some(line.trim().to_owned())
    }

    fn run(&self, command: &str, args: &[&str]) -> Option<DoctorCommandOutput> {
        let mut command = if command == "gh" {
            crate::gh::bare_gh_command()
        } else {
            Command::new(command)
        };
        let output = command.args(args).output().ok()?;
        Some(DoctorCommandOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        })
    }
}

/// The `gh` doctor checks: the config's `github.auth.ambient_gh_binary` when
/// it names one, since that is the `gh` Shipyard runs, else `gh` on `PATH`.
fn doctor_gh_program(mode: RuntimeMode, cwd: &Path) -> String {
    LoadedConfig::load_from_cwd(mode, cwd)
        .ok()
        .and_then(|config| crate::gh::configured_ambient_gh_binary(&config))
        .map_or_else(|| "gh".to_owned(), |path| path.display().to_string())
}

/// Collect the current machine-scoped doctor report.
#[must_use]
pub fn collect_report(
    probe: &impl CommandProbe,
    mode: RuntimeMode,
    cwd: &Path,
    state_dir: &Path,
) -> DoctorReport {
    collect_report_for_repo(probe, mode, cwd, state_dir, None)
}

/// Collect the doctor report with an explicit repository for auth placeholders.
#[must_use]
pub fn collect_report_for_repo(
    probe: &impl CommandProbe,
    mode: RuntimeMode,
    cwd: &Path,
    state_dir: &Path,
    repo: Option<&str>,
) -> DoctorReport {
    collect_report_with_github_auth(
        probe,
        mode,
        cwd,
        state_dir,
        &github_auth_summary(mode, cwd, repo),
    )
}

fn collect_report_with_github_auth(
    probe: &impl CommandProbe,
    mode: RuntimeMode,
    cwd: &Path,
    state_dir: &Path,
    github_auth: &Result<GhAuthSummary, GhAuthCheckError>,
) -> DoctorReport {
    let mut checks = BTreeMap::new();

    let mut core = BTreeMap::new();
    core.insert(
        "git".to_owned(),
        check_command(probe, "git", &["--version"]),
    );
    core.insert("ssh".to_owned(), check_command(probe, "ssh", &["-V"]));
    core.insert("rich-bundle".to_owned(), check_rich_bundle_health());
    core.insert("shipyard-on-path".to_owned(), check_shipyard_path_shadows());
    core.insert("rustc-rustup-proxy".to_owned(), check_rustc_rustup_proxy());
    if let Some(entry) = check_macos_gatekeeper_health() {
        core.insert("macos-gatekeeper".to_owned(), entry);
    }
    if let Some(entry) =
        check_daemon_version_drift(state_dir, &format!("v{}", env!("CARGO_PKG_VERSION")))
    {
        core.insert("daemon-version".to_owned(), entry);
    }
    if let Some(entry) = check_ghapp_generation() {
        core.insert("ghapp-generation".to_owned(), entry);
    }
    if let Some(entry) = check_release_identity() {
        core.insert("release-identity".to_owned(), entry);
    }
    if let Some(entry) = check_daemon_watched_repos(mode, state_dir) {
        core.insert("daemon-repos".to_owned(), entry);
    }
    if let Some(entry) = crate::daemon_ipc::read_daemon_status(state_dir)
        .and_then(|status| daemon_public_ingress_entry(&status))
    {
        core.insert("daemon-public-ingress".to_owned(), entry);
    }
    if let Some(entry) = check_cleanup_status(state_dir) {
        core.insert("cleanup".to_owned(), entry);
    }
    let ready = ["git", "ssh", "rich-bundle"]
        .iter()
        .all(|name| core.get(*name).is_some_and(|entry| entry.ok))
        && core.get("macos-gatekeeper").is_none_or(|entry| entry.ok)
        && core.get("daemon-version").is_none_or(|entry| entry.ok)
        && core.get("daemon-repos").is_none_or(|entry| entry.ok);
    checks.insert("Core".to_owned(), core);

    let mut cloud = BTreeMap::new();
    let gh = doctor_gh_program(mode, cwd);
    cloud.insert("gh".to_owned(), check_command(probe, &gh, &["--version"]));
    let ambient_gh_auth = probe_ambient_gh_cli_auth(probe, &gh);
    cloud.insert(
        "github-auth".to_owned(),
        github_auth_entry_result(github_auth, &ambient_gh_auth),
    );
    if let Ok(summary) = github_auth
        && let Some(entry) = check_gh_workflow_scope_for_auth(probe, summary, &gh)
    {
        cloud.insert("gh-scope".to_owned(), entry);
    }
    cloud.insert(
        "nsc".to_owned(),
        nsc_entry(
            probe.probe("nsc", &["version"]),
            namespace_in_use(mode, cwd),
        ),
    );
    checks.insert("Cloud providers".to_owned(), cloud);

    let mut release = BTreeMap::new();
    if let Some(entry) = check_release_bot_token(mode, cwd) {
        release.insert("RELEASE_BOT_TOKEN".to_owned(), entry);
    }
    if let Some(entry) = check_tag_drift(cwd, 3) {
        release.insert("tag_drift".to_owned(), entry);
    }
    if !release.is_empty() {
        checks.insert("Release pipeline".to_owned(), release);
    }

    DoctorReport { ready, checks }
}

/// Read the last scheduled cleanup receipt when the fleet cleanup agent is installed.
/// Missing state remains invisible so ordinary interactive installations do not fail
/// doctor merely because they do not use the macOS fleet scheduler.
#[allow(clippy::too_many_lines)] // Keep cleanup receipt states in one fail-closed decision chain.
fn check_cleanup_status(state_dir: &Path) -> Option<DoctorEntry> {
    let path = state_dir.join(CLEANUP_STATUS_RELATIVE_PATH);
    let in_progress = state_dir.join("cleanup/last-run.in-progress");
    if in_progress.exists() {
        let marker = fs::read_to_string(&in_progress)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        let marker_schema_valid = marker
            .as_ref()
            .and_then(|value| value.get("schema"))
            .and_then(Value::as_str)
            == Some("shipyard-cleanup-progress/v1");
        let started_at = marker
            .as_ref()
            .and_then(|value| value.get("started_at"))
            .and_then(Value::as_str)
            .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
            .map(|timestamp| timestamp.with_timezone(&Utc));
        let interval = marker
            .as_ref()
            .and_then(|value| value.get("interval_seconds"))
            .and_then(Value::as_i64)
            .filter(|seconds| *seconds >= 900)
            .unwrap_or(CLEANUP_DEFAULT_INTERVAL_SECS);
        let stale_after = cleanup_stale_after(interval);
        let age = started_at.map(|timestamp| Utc::now().signed_duration_since(timestamp));
        let pid_alive = marker
            .as_ref()
            .and_then(|value| value.get("pid"))
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
            .is_some_and(process_is_alive);
        if marker_schema_valid
            && let Some(started_at) = started_at
            && pid_alive
            && age.is_some_and(|value| value >= Duration::zero() && value <= stale_after)
        {
            return Some(DoctorEntry::ok(format!(
                "scheduled cleanup is in progress ({}; pid {})",
                started_at.to_rfc3339(),
                marker
                    .as_ref()
                    .and_then(|value| value.get("pid"))
                    .and_then(Value::as_u64)
                    .map_or_else(|| "unknown".to_owned(), |pid| pid.to_string())
            )));
        }
        return Some(DoctorEntry {
            ok: false,
            version: Some("interrupted".to_owned()),
            detail: Some(format!(
                "scheduled cleanup left a stale in-progress marker at {}",
                in_progress.display()
            )),
            error: Some("cleanup did not publish a terminal receipt".to_owned()),
        });
    }
    if !path.exists() {
        return None;
    }
    let value = match fs::read_to_string(&path)
        .map_err(|error| error.to_string())
        .and_then(|text| serde_json::from_str::<Value>(&text).map_err(|error| error.to_string()))
    {
        Ok(value) => value,
        Err(error) => {
            return Some(DoctorEntry {
                ok: false,
                version: Some("unreadable".to_owned()),
                detail: None,
                error: Some(format!("{}: {error}", path.display())),
            });
        }
    };
    if value.get("schema").and_then(Value::as_str) != Some("shipyard-cleanup-status/v1") {
        return Some(DoctorEntry {
            ok: false,
            version: Some("invalid".to_owned()),
            detail: None,
            error: Some(format!("{} has an unsupported schema", path.display())),
        });
    }
    let observed_at = value
        .get("observed_at")
        .and_then(Value::as_str)
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .map(|timestamp| timestamp.with_timezone(&Utc));
    let Some(observed_at) = observed_at else {
        return Some(DoctorEntry {
            ok: false,
            version: Some("invalid".to_owned()),
            detail: None,
            error: Some(format!("{} has no valid observed_at", path.display())),
        });
    };
    if observed_at > Utc::now() + Duration::minutes(5) {
        return Some(DoctorEntry {
            ok: false,
            version: Some("invalid".to_owned()),
            detail: Some(format!("receipt timestamp is in the future: {observed_at}")),
            error: Some("cleanup receipt clock binding is invalid".to_owned()),
        });
    }
    let interval = value
        .get("interval_seconds")
        .and_then(Value::as_i64)
        .filter(|seconds| *seconds >= 900)
        .unwrap_or(CLEANUP_DEFAULT_INTERVAL_SECS);
    let stale_after = cleanup_stale_after(interval);
    let age = Utc::now().signed_duration_since(observed_at);
    if age > stale_after {
        return Some(DoctorEntry {
            ok: false,
            version: Some("stale".to_owned()),
            detail: Some(format!(
                "last scheduled cleanup was {} hours ago",
                age.num_hours()
            )),
            error: Some(format!(
                "cleanup scheduler has not reported within {} hours",
                stale_after.num_hours()
            )),
        });
    }
    let cleanup_exit = value.get("cleanup_exit").and_then(Value::as_i64);
    let validation_exit = value.get("validation_tmp_exit").and_then(Value::as_i64);
    let failed_output = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(|text| text.chars().take(600).collect::<String>())
    };
    if value.get("ok").and_then(Value::as_bool) != Some(true)
        || cleanup_exit != Some(0)
        || validation_exit != Some(0)
    {
        let mut details = Vec::new();
        if cleanup_exit != Some(0)
            && let Some(output) = failed_output("cleanup_output")
        {
            details.push(format!("cleanup: {output}"));
        }
        if validation_exit != Some(0)
            && let Some(output) = failed_output("validation_tmp_output")
        {
            details.push(format!("validation-tmp: {output}"));
        }
        return Some(DoctorEntry {
            ok: false,
            version: Some("failed".to_owned()),
            detail: (!details.is_empty()).then(|| details.join("; ")),
            error: Some("scheduled cleanup reported a refusal or command failure".to_owned()),
        });
    }
    Some(DoctorEntry::ok(format!(
        "last run {}",
        observed_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    )))
}

fn cleanup_stale_after(interval_seconds: i64) -> Duration {
    let interval = Duration::seconds(interval_seconds.saturating_mul(3));
    if interval > CLEANUP_STATUS_MIN_STALE_AGE {
        interval
    } else {
        CLEANUP_STATUS_MIN_STALE_AGE
    }
}

#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(not(unix))]
fn process_is_alive(_pid: u32) -> bool {
    false
}

/// Probe configured non-local runner targets using the same dispatcher
/// diagnostics used by run/ship preflight.
#[must_use]
pub fn collect_runner_checks(config: &LoadedConfig) -> Option<BTreeMap<String, DoctorEntry>> {
    let targets = match resolve_targets(config, ValidationMode::Full) {
        Ok(targets) => targets,
        Err(error) => {
            return Some(runner_config_error_checks(error.to_string()));
        }
    };
    let runner_targets: Vec<_> = targets.into_iter().filter(is_runner_target).collect();
    if runner_targets.is_empty() {
        return None;
    }

    let dispatcher = ExecutorDispatcher::new(None);
    let mut rows = BTreeMap::new();
    for target in runner_targets {
        // An opt-in target is never probed: an unreachable one is not a gap
        // in validation nobody asked for.
        let row = if crate::opt_in_targets::is_opt_in(&config.data, &target.name) {
            DoctorEntry {
                ok: true,
                version: Some(crate::opt_in_targets::NOT_RUN.to_owned()),
                detail: Some(
                    "not probed; GitHub required checks decide unless --target requests it"
                        .to_owned(),
                ),
                error: None,
            }
        } else {
            runner_check(&dispatcher, &target)
        };
        rows.insert(target.name.clone(), row);
    }
    Some(rows)
}

/// Return a Runners section for invalid configuration.
#[must_use]
pub fn runner_config_error_checks(detail: impl Into<String>) -> BTreeMap<String, DoctorEntry> {
    BTreeMap::from([(
        "config".to_owned(),
        DoctorEntry {
            ok: false,
            version: Some("misconfigured".to_owned()),
            detail: Some(detail.into()),
            error: None,
        },
    )])
}

fn check_command(probe: &impl CommandProbe, command: &str, args: &[&str]) -> DoctorEntry {
    probe
        .probe(command, args)
        .map_or_else(DoctorEntry::missing, DoctorEntry::ok)
}

/// Doctor entry for the Namespace CLI (`nsc`).
///
/// `nsc` is only needed when CI runs on Namespace runners. Treat it as an
/// optional provider: if it's installed, report its version; if it's absent and
/// the user hasn't configured Namespace anywhere, report a calm "not configured
/// (optional)" green row (same idiom as `rich-bundle`) rather than a red ✗.
/// It only fails when Namespace IS configured but the CLI is missing.
fn nsc_entry(version: Option<String>, namespace_configured: bool) -> DoctorEntry {
    match version {
        Some(version) => DoctorEntry::ok(version),
        None if namespace_configured => DoctorEntry::missing(),
        None => DoctorEntry {
            ok: true,
            version: Some("not configured (optional)".to_owned()),
            detail: Some(
                "Namespace Cloud CLI (nsc) is not installed. It's only needed if you run CI on Namespace runners; setups using GitHub-hosted or local runners can ignore this.".to_owned(),
            ),
            error: None,
        },
    }
}

/// Whether the merged config opts into Namespace anywhere — either the global
/// `cloud.provider = "namespace"` or a per-target provider override. Used to
/// decide whether a missing `nsc` is a real failure or just an unused optional.
/// Returns false (treat as not in use) when config can't be loaded.
fn namespace_in_use(mode: RuntimeMode, cwd: &Path) -> bool {
    let Ok(config) = LoadedConfig::load_from_cwd(mode, cwd) else {
        return false;
    };
    if config.get_str("cloud.provider") == Some("namespace") {
        return true;
    }
    let Some(targets) = config.data.get("targets").and_then(toml::Value::as_table) else {
        return false;
    };
    targets.values().any(|target| {
        target.as_table().is_some_and(|table| {
            ["provider", "runner_provider"]
                .iter()
                .any(|key| table.get(*key).and_then(toml::Value::as_str) == Some("namespace"))
        })
    })
}

fn is_runner_target(target: &ResolvedTarget) -> bool {
    !matches!(target.backend, ResolvedBackend::Local(_))
}

fn runner_check(dispatcher: &ExecutorDispatcher, target: &ResolvedTarget) -> DoctorEntry {
    if matches!(
        target.backend,
        ResolvedBackend::Ssh(_) | ResolvedBackend::Windows(_)
    ) && target.host.as_deref().is_none_or(str::is_empty)
    {
        return DoctorEntry {
            ok: false,
            version: Some("misconfigured".to_owned()),
            detail: Some("target has no `host` field".to_owned()),
            error: None,
        };
    }

    let diagnostic = dispatcher.diagnose(target);
    if diagnostic.reachable {
        return DoctorEntry {
            ok: true,
            version: Some(format!("reachable ({})", runner_label(target))),
            detail: None,
            error: None,
        };
    }

    let mut detail = format!(
        "{}: {}",
        runner_label(target),
        diagnostic.message.as_deref().unwrap_or("unreachable")
    );
    if let Some(category) = diagnostic.category.as_deref() {
        let _ = write!(detail, " [category={category}]");
    }
    DoctorEntry {
        ok: false,
        version: Some("unreachable".to_owned()),
        detail: Some(detail),
        error: None,
    }
}

fn runner_label(target: &ResolvedTarget) -> String {
    target
        .host
        .as_deref()
        .filter(|host| !host.is_empty())
        .unwrap_or(&target.backend_name)
        .to_owned()
}

fn check_rich_bundle_health() -> DoctorEntry {
    DoctorEntry {
        ok: true,
        version: Some("not applicable (native renderer)".to_owned()),
        detail: Some(
            "Shipyard no longer embeds Python rich/_unicode_data; this row is retained so doctor JSON keeps the upstream diagnostic surface.".to_owned(),
        ),
        error: None,
    }
}

fn check_rustc_rustup_proxy() -> DoctorEntry {
    let Some(path) = std::env::var_os("PATH").and_then(|value| {
        std::env::split_paths(&value)
            .map(|dir| dir.join("rustc"))
            .find(|candidate| candidate.exists())
    }) else {
        return DoctorEntry {
            ok: false,
            version: None,
            detail: None,
            error: Some("rustc is not on PATH".to_owned()),
        };
    };
    let is_cargo_proxy = path.ends_with(".cargo/bin/rustc")
        && fs::read_link(&path)
            .ok()
            .is_some_and(|target| target.file_name() == Some(std::ffi::OsStr::new("rustup")));
    if is_cargo_proxy {
        DoctorEntry::ok(format!("{} (rustup proxy)", path.display()))
    } else {
        DoctorEntry {
            ok: false,
            version: None,
            detail: Some(format!("PATH rustc resolves to {}", path.display())),
            error: Some("rustc is not the rustup proxy".to_owned()),
        }
    }
}

fn check_shipyard_path_shadows() -> DoctorEntry {
    let path_env = std::env::var_os("PATH").unwrap_or_default();
    check_shipyard_path_shadows_with(
        &path_env.to_string_lossy(),
        &format!("v{}", env!("CARGO_PKG_VERSION")),
        |binary| {
            let output = Command::new(binary).arg("--version").output().ok()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            Some(
                stdout
                    .lines()
                    .chain(stderr.lines())
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
            )
        },
    )
}

fn check_macos_gatekeeper_health() -> Option<DoctorEntry> {
    if !cfg!(target_os = "macos") || cfg!(debug_assertions) {
        return None;
    }
    let binary = std::env::current_exe().ok()?;
    check_macos_gatekeeper_health_with(true, &binary, |command, args| {
        let output = Command::new(command).args(args).output().ok()?;
        Some(DoctorCommandOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        })
    })
}

fn check_macos_gatekeeper_health_with<F>(
    enabled: bool,
    binary: &Path,
    mut run_command: F,
) -> Option<DoctorEntry>
where
    F: FnMut(&str, &[String]) -> Option<DoctorCommandOutput>,
{
    if !enabled || !binary.exists() {
        return None;
    }

    let binary_arg = binary.display().to_string();
    let mut problems = Vec::new();

    if let Some(output) = run_command("xattr", std::slice::from_ref(&binary_arg))
        && output.stdout.contains("com.apple.quarantine")
    {
        problems.push(format!(
            "com.apple.quarantine xattr present — binary is in Gatekeeper first-run evaluation state. Clear with: xattr -d com.apple.quarantine {binary_arg}"
        ));
    }

    if let Some(output) = run_command(
        "codesign",
        &[
            "--verify".to_owned(),
            "--deep".to_owned(),
            binary_arg.clone(),
        ],
    ) && !output.success
    {
        let detail = first_non_empty(&output.stderr, &output.stdout)
            .unwrap_or("verification failed")
            .chars()
            .take(200)
            .collect::<String>();
        problems.push(format!(
            "codesign --verify failed: {detail}. Binary signature is broken; reinstall from the release artifact via install.sh."
        ));
    }

    if problems.is_empty() {
        return Some(DoctorEntry::ok("codesign + xattr healthy"));
    }

    Some(DoctorEntry {
        ok: false,
        version: Some("macOS signing integrity issue".to_owned()),
        detail: Some(problems.join("\n  ")),
        error: None,
    })
}

fn first_non_empty<'a>(first: &'a str, second: &'a str) -> Option<&'a str> {
    [first.trim(), second.trim()]
        .into_iter()
        .find(|value| !value.is_empty())
}

fn check_shipyard_path_shadows_with<F>(
    path_env: &str,
    self_version: &str,
    mut version_for_binary: F,
) -> DoctorEntry
where
    F: FnMut(&Path) -> Option<String>,
{
    let binaries = enumerate_path_binaries("shipyard", path_env);
    if binaries.is_empty() {
        return DoctorEntry {
            ok: true,
            version: Some(format!("{self_version} (shipyard not on PATH)")),
            detail: None,
            error: None,
        };
    }
    if binaries.len() == 1 {
        return DoctorEntry {
            ok: true,
            version: Some(format!("{self_version} (single binary on PATH)")),
            detail: None,
            error: None,
        };
    }

    let winner = &binaries[0];
    let rows = binaries
        .iter()
        .enumerate()
        .map(|(index, binary)| {
            let label = if index == 0 {
                "WINS".to_owned()
            } else {
                format!("shadowed by {}", winner.display())
            };
            let version = version_for_binary(binary).unwrap_or_default();
            format!("    {} -> {}  [{}]", binary.display(), version, label)
        })
        .collect::<Vec<_>>();
    let detail = format!(
        "Multiple `shipyard` binaries on PATH — if PATH order ever shifts, a stale one could silently shadow the active one.\n{}\n  Fix: remove the unused entries (e.g. {}) or reorder PATH so the intended binary stays first.",
        rows.join("\n"),
        binaries
            .last()
            .map_or_else(String::new, |path| path.display().to_string())
    );

    DoctorEntry {
        ok: false,
        version: Some(format!(
            "{self_version} ({} binaries found)",
            binaries.len()
        )),
        detail: Some(detail),
        error: None,
    }
}

fn enumerate_path_binaries(binary_name: &str, path_env: &str) -> Vec<PathBuf> {
    let mut binaries = Vec::new();
    let mut seen_real = std::collections::BTreeSet::new();
    let candidate_names = if cfg!(windows) {
        vec![format!("{binary_name}.exe"), binary_name.to_owned()]
    } else {
        vec![binary_name.to_owned()]
    };

    for directory in std::env::split_paths(path_env) {
        for candidate_name in &candidate_names {
            let candidate = directory.join(candidate_name);
            if !candidate.is_file() {
                continue;
            }
            let real = candidate
                .canonicalize()
                .unwrap_or_else(|_| candidate.clone());
            if seen_real.insert(real) {
                binaries.push(candidate);
            }
            break;
        }
    }

    binaries
}

fn check_release_bot_token(mode: RuntimeMode, cwd: &Path) -> Option<DoctorEntry> {
    let repo = detect_repo_slug(cwd)?;
    check_release_bot_token_with(Some(&repo), |repo_slug| {
        let output = gh_command(mode, cwd)?
            .args([
                "api",
                &format!("repos/{repo_slug}/actions/secrets"),
                "--paginate",
                "--jq",
                ".secrets[].name",
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect(),
        )
    })
}

/// Dispatch auto-release.yml and report whether the release-bot checkout chain works.
#[must_use]
pub fn check_release_chain(cwd: &Path) -> Option<DoctorEntry> {
    check_release_chain_with_mode(RuntimeMode::Shipyard, cwd)
}

/// Dispatch auto-release.yml using the configured GitHub auth for `mode`.
#[must_use]
pub fn check_release_chain_with_mode(mode: RuntimeMode, cwd: &Path) -> Option<DoctorEntry> {
    let repo = detect_repo_slug(cwd)?;
    Some(check_release_chain_for_repo(
        mode,
        cwd,
        &repo,
        release_bot_secret_state(mode, cwd),
    ))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReleaseBotSecretState {
    Present,
    Missing,
    Unknown,
}

fn release_bot_secret_state(mode: RuntimeMode, cwd: &Path) -> ReleaseBotSecretState {
    match check_release_bot_token(mode, cwd) {
        Some(entry) if entry.ok => ReleaseBotSecretState::Present,
        Some(_) => ReleaseBotSecretState::Missing,
        None => ReleaseBotSecretState::Unknown,
    }
}

fn check_release_chain_for_repo(
    mode: RuntimeMode,
    cwd: &Path,
    repo: &str,
    secret_state: ReleaseBotSecretState,
) -> DoctorEntry {
    let branch = default_branch(mode, cwd, repo).unwrap_or_else(|| "main".to_owned());
    let client = GitHubActions::from_cwd(mode, cwd);
    let baseline = match client.latest_workflow_run_for_branch(
        Some(repo),
        RELEASE_CHAIN_WORKFLOW,
        &branch,
    ) {
        Ok(run) => run.map(|run| run.database_id),
        Err(error) => {
            return release_chain_entry(
                false,
                "dispatch-failed",
                format!(
                    "Couldn't establish a run-ID baseline before dispatch. {error}. Retry once gh is reachable."
                ),
            );
        }
    };

    if let Err(error) = client.workflow_dispatch(
        Some(repo),
        RELEASE_CHAIN_WORKFLOW,
        &branch,
        &BTreeMap::new(),
    ) {
        return release_chain_entry(
            false,
            "dispatch-failed",
            format!(
                "gh workflow run failed. {error}. The workflow may not accept workflow_dispatch."
            ),
        );
    }

    let mut last_error = None;
    for _ in 0..RELEASE_CHAIN_POLL_ATTEMPTS {
        match client.latest_workflow_run_for_branch(Some(repo), RELEASE_CHAIN_WORKFLOW, &branch) {
            Ok(Some(run)) if run.status == "completed" && workflow_run_is_newer(&run, baseline) => {
                return release_chain_result_entry(
                    run.conclusion.as_deref().unwrap_or("unknown"),
                    secret_state,
                );
            }
            Ok(_) => {}
            Err(error) => last_error = Some(error.to_string()),
        }
        std::thread::sleep(std::time::Duration::from_secs(
            RELEASE_CHAIN_POLL_INTERVAL_SECS,
        ));
    }

    let detail = last_error.map_or_else(
        || "Verification workflow didn't complete in 5 min. Check Actions tab manually.".to_owned(),
        |error| {
            format!("Verification workflow didn't complete in 5 min. Last polling error: {error}")
        },
    );
    release_chain_entry(false, "timeout", detail)
}

fn release_chain_result_entry(
    conclusion: &str,
    secret_state: ReleaseBotSecretState,
) -> DoctorEntry {
    if conclusion == "success" {
        return match secret_state {
            ReleaseBotSecretState::Present => release_chain_entry(
                true,
                "checkout-ok",
                "auto-release.yml dispatched and completed; actions/checkout accepted RELEASE_BOT_TOKEN.",
            ),
            ReleaseBotSecretState::Missing => release_chain_entry(
                false,
                "fallback-token",
                "auto-release.yml succeeded but RELEASE_BOT_TOKEN is missing; checkout used the GITHUB_TOKEN fallback. Tag pushes from that token won't trigger release.yml, so binary releases still won't ship. Set the secret via `shipyard release-bot setup`.",
            ),
            ReleaseBotSecretState::Unknown => release_chain_entry(
                false,
                "checkout-ok-unverified",
                "auto-release.yml dispatched and completed, but gh secret listing was unavailable so Shipyard could not prove whether RELEASE_BOT_TOKEN or the GITHUB_TOKEN fallback was used. Re-run with authenticated gh for a definitive verdict.",
            ),
        };
    }

    release_chain_entry(
        false,
        conclusion,
        "auto-release.yml did not conclude success. Most likely: the stored token's PAT scope excludes this repo, or the stored value drifted. Run `shipyard release-bot status` for a non-destructive diagnosis; `shipyard release-bot setup --reconfigure` to re-paste.",
    )
}

fn release_chain_entry(
    ok: bool,
    version: impl Into<String>,
    detail: impl Into<String>,
) -> DoctorEntry {
    DoctorEntry {
        ok,
        version: Some(version.into()),
        detail: Some(detail.into()),
        error: None,
    }
}

/// Summarize the effective GitHub auth Shipyard will apply to operational `gh`
/// calls.
#[must_use]
pub fn check_github_auth(mode: RuntimeMode, cwd: &Path) -> DoctorEntry {
    check_github_auth_for_repo(mode, cwd, None)
}

/// Summarize GitHub auth using an exact repository override when supplied.
#[must_use]
pub fn check_github_auth_for_repo(
    mode: RuntimeMode,
    cwd: &Path,
    repo: Option<&str>,
) -> DoctorEntry {
    let result = github_auth_summary(mode, cwd, repo);
    let ambient_gh_auth =
        probe_ambient_gh_cli_auth(&SystemCommandProbe, &doctor_gh_program(mode, cwd));
    github_auth_entry_result(&result, &ambient_gh_auth)
}

/// Why a configured `[github.auth]` source couldn't be summarized — kept typed
/// so the doctor entry can distinguish a context-dependent placeholder (benign)
/// from a genuinely broken source.
enum GhAuthCheckError {
    /// Couldn't even construct the gh client (config load / parse error).
    Client(String),
    /// The configured source failed to produce a token.
    Prepare(GhPrepareError),
}

impl GhAuthCheckError {
    fn message(&self) -> String {
        match self {
            Self::Client(error) => error.clone(),
            Self::Prepare(error) => error.to_string(),
        }
    }
}

fn github_auth_summary(
    mode: RuntimeMode,
    cwd: &Path,
    repo: Option<&str>,
) -> Result<GhAuthSummary, GhAuthCheckError> {
    let client = GhClient::from_cwd(mode, cwd)
        .map_err(|error| GhAuthCheckError::Client(error.to_string()))?;
    let client = match repo {
        Some(repo) => client
            .with_repo_override(repo)
            .map_err(GhAuthCheckError::Prepare)?,
        None => client,
    };
    client
        .auth_summary(cwd, GhAuthPolicy::Default)
        .map_err(GhAuthCheckError::Prepare)
}

fn github_auth_entry_result(
    result: &Result<GhAuthSummary, GhAuthCheckError>,
    ambient: &AmbientGhCliAuth,
) -> DoctorEntry {
    match result {
        Ok(summary) => github_auth_entry(summary, ambient),
        // A repo-placeholder token_command can't be filled in a repo-less
        // context (doctor/daemon run outside a checkout) — but it resolves fine
        // when Shipyard runs inside a repo. That's expected, not broken, so keep
        // it green with guidance rather than a red ✗.
        Err(GhAuthCheckError::Prepare(GhPrepareError::RepoSlugRequired)) => DoctorEntry {
            ok: true,
            version: Some("configured (resolves inside a repo)".to_owned()),
            detail: Some(
                "A [github.auth] token_command is configured with a repo placeholder ({repo_slug}/{repo_name}), which can't be filled in a repo-less context like `doctor` or the daemon. It resolves normally when Shipyard runs inside a repo. To make it resolve everywhere (e.g. an account-wide GitHub App), pin a repo by replacing {repo_slug} with `--repo <owner>/<name>`.".to_owned(),
            ),
            error: None,
        },
        Err(error) => DoctorEntry {
            ok: false,
            version: Some("misconfigured".to_owned()),
            detail: Some(format!(
                "A [github.auth] token source is configured but couldn't produce a token: {}. This only affects setups that opt into a custom token source — if you authenticate with the GitHub CLI, remove the [github.auth] section and Shipyard will use your ambient `gh` login.",
                error.message()
            )),
            error: Some("github auth unavailable".to_owned()),
        },
    }
}

/// Validity of the ambient `gh` login as reported by `gh auth status`. The
/// ambient (`GhCli`) auth source used to be reported unconditionally green, which
/// hid a dead token — this lets the doctor downgrade a genuinely broken ambient
/// login while still preferring calm guidance over an alarming ✗ when the token
/// is fine or simply can't be verified here.
#[derive(Clone, Debug, Eq, PartialEq)]
enum AmbientGhCliAuth {
    /// `gh auth status` succeeded — the ambient token authenticates.
    Valid,
    /// `gh auth status` exited non-zero — the ambient token is missing,
    /// invalid, or expired. Carries a concise reason line from `gh`.
    Invalid(String),
    /// `gh auth status` couldn't be run (gh absent / probe unavailable). Not a
    /// downgrade — surfaced as a caveat instead.
    Unknown,
}

/// Probe the ambient `gh` login via the `CommandProbe` (`gh auth status`).
fn probe_ambient_gh_cli_auth(probe: &impl CommandProbe, gh: &str) -> AmbientGhCliAuth {
    ambient_gh_cli_auth_from(|args| probe.run(gh, args))
}

/// Testable core of the ambient-auth probe. Treats a non-zero
/// `gh auth status` exit as an invalid ambient token, mirroring how
/// `check_gh_workflow_scope_with` treats the same signal.
fn ambient_gh_cli_auth_from<F>(mut run: F) -> AmbientGhCliAuth
where
    F: FnMut(&[&str]) -> Option<DoctorCommandOutput>,
{
    let Some(output) = run(&["auth", "status", "--hostname", "github.com"]) else {
        return AmbientGhCliAuth::Unknown;
    };
    if output.success {
        return AmbientGhCliAuth::Valid;
    }
    let combined = format!("{}\n{}", output.stdout, output.stderr);
    let reason = combined
        .lines()
        .map(str::trim)
        .find(|line| {
            let lowered = line.to_lowercase();
            !line.is_empty()
                && (lowered.contains("invalid")
                    || lowered.contains("not logged")
                    || lowered.contains("expired")
                    || lowered.contains("bad credentials")
                    || lowered.contains("error")
                    || lowered.contains("could not"))
        })
        .or_else(|| {
            combined
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
        })
        .map_or_else(
            || "gh auth status reported the ambient token is not usable".to_owned(),
            |line| line.chars().take(200).collect::<String>(),
        );
    AmbientGhCliAuth::Invalid(reason)
}

/// Resolved-detail text for a working (or unverifiable) ambient `gh` login,
/// with a caveat that a later-invalid token pauses live updates.
fn ambient_gh_cli_detail(ambient: &AmbientGhCliAuth) -> String {
    let base = "Resolved. Shipyard will use ambient gh auth. Classic PAT scopes can usually be inspected with `gh auth status`. If GH_TOKEN is exported in the parent environment, gh gives that token precedence over keychain auth.";
    let caveat = if matches!(ambient, AmbientGhCliAuth::Unknown) {
        " Couldn't verify the ambient token with `gh auth status` here — check it manually. If it is invalid or missing, live updates pause and GitHub API polling falls back to the anonymous 60/hr limit; for unattended hosts prefer a [github.auth] App token."
    } else {
        " Note: if this ambient token later becomes invalid or expires, live updates pause and GitHub API polling falls back to the anonymous 60/hr limit — re-check with `gh auth status`; for unattended hosts prefer a [github.auth] App token."
    };
    format!("{base}{caveat}")
}

fn github_auth_entry(summary: &GhAuthSummary, ambient: &AmbientGhCliAuth) -> DoctorEntry {
    // A dead ambient token is the one case that must not read as bare "ok":
    // it silently pauses live updates and drops GitHub calls to the anonymous
    // 60/hr limit. Downgrade to a clear problem row (still not a red-scare for
    // the healthy/unverifiable cases, which stay green with a caveat).
    if let (GhAuthSourceSummary::GhCli, AmbientGhCliAuth::Invalid(reason)) =
        (&summary.source, ambient)
    {
        return DoctorEntry {
            ok: false,
            version: Some("gh-cli (ambient) - token invalid".to_owned()),
            detail: Some(format!(
                "Ambient `gh` auth is not working: {reason}. An invalid, expired, or missing ambient token pauses live updates and drops GitHub API calls to the anonymous 60/hr limit. Fix with `gh auth login` / `gh auth refresh -h github.com`, or configure a [github.auth] App token for unattended hosts. Re-check with `gh auth status`."
            )),
            error: Some("ambient gh token invalid".to_owned()),
        };
    }

    let mut details = vec![match &summary.source {
        GhAuthSourceSummary::GhCli => ambient_gh_cli_detail(ambient),
        GhAuthSourceSummary::Env { token_env } => format!(
            "Resolved. Shipyard will read {token_env} and inject it into child gh commands as GH_TOKEN. The token value is not stored by Shipyard."
        ),
        GhAuthSourceSummary::Command => {
            "Resolved. Shipyard ran the configured token_command and will inject the returned token into child gh commands as GH_TOKEN. Token helper results are cached only in memory when the helper provides an expiry or TTL.".to_owned()
        }
    }];

    if let Some(kind) = summary
        .token_kind
        .as_deref()
        .filter(|kind| !kind.is_empty())
    {
        details.push(format!(
            "Token kind reported by helper: {}",
            safe_auth_value(kind)
        ));
        if kind == "github-app-installation" {
            details.push(
                "GitHub App installation token detected. Permissions live on the App installation, not on the invoking user's gh auth scopes.".to_owned(),
            );
        }
    }
    if let Some(expires_at) = summary.expires_at {
        details.push(format!("Token expires at {}.", expires_at.to_rfc3339()));
    }

    DoctorEntry {
        ok: true,
        version: Some(github_auth_summary_label(summary)),
        detail: Some(details.join("\n")),
        error: None,
    }
}

fn github_auth_summary_label(summary: &GhAuthSummary) -> String {
    let base = match &summary.source {
        GhAuthSourceSummary::GhCli => "gh-cli (ambient)".to_owned(),
        GhAuthSourceSummary::Env { token_env } => format!("env {token_env}"),
        GhAuthSourceSummary::Command => "command helper".to_owned(),
    };
    summary
        .token_kind
        .as_deref()
        .filter(|kind| !kind.is_empty())
        .map_or(base.clone(), |kind| {
            format!("{base} ({})", safe_auth_value(kind))
        })
}

fn safe_auth_value(value: &str) -> String {
    value.chars().take(80).collect()
}

fn check_gh_workflow_scope_for_auth(
    probe: &impl CommandProbe,
    summary: &GhAuthSummary,
    gh: &str,
) -> Option<DoctorEntry> {
    match &summary.source {
        GhAuthSourceSummary::GhCli => check_gh_workflow_scope(probe, gh),
        GhAuthSourceSummary::Env { .. } | GhAuthSourceSummary::Command => {
            Some(configured_token_scope_entry(summary))
        }
    }
}

fn configured_token_scope_entry(summary: &GhAuthSummary) -> DoctorEntry {
    let is_app = matches!(&summary.source, GhAuthSourceSummary::Command)
        && summary.token_kind.as_deref() == Some("github-app-installation");
    let detail = match &summary.source {
        GhAuthSourceSummary::Env { token_env } => format!(
            "Configured auth comes from {token_env} and is injected as GH_TOKEN. `gh auth status` reports the ambient login, so Shipyard does not use it as a scope check for this token. Confirm the token has Actions: Read and write when using cloud retarget/handoff."
        ),
        GhAuthSourceSummary::Command => {
            if is_app {
                "Configured auth comes from a GitHub App installation token. `gh auth status` cannot inspect App installation permissions locally; confirm Actions: Read and write on the App installation when using cloud retarget/handoff.".to_owned()
            } else {
                "Configured auth comes from a token helper and is injected as GH_TOKEN. `gh auth status` reports the ambient login, so Shipyard does not use it as a scope check for this token. Confirm the helper-issued token has Actions: Read and write when using cloud retarget/handoff.".to_owned()
            }
        }
        GhAuthSourceSummary::GhCli => unreachable!("ambient gh auth is handled by gh auth status"),
    };
    // Not a failure — a configured Env/App/helper token simply can't have its
    // scopes inspected locally (same situation as a fine-grained/app token under
    // ambient gh, which is already reported green). Surface it as a calm
    // informational row with the "verify Actions: Read/write" reminder in detail,
    // not an alarming red ✗ that only appears for the rare configured-token user.
    let label = if is_app {
        "app token - verify Actions: Read/write (not inspectable locally)"
    } else {
        "configured token - verify Actions: Read/write (not inspectable locally)"
    };
    DoctorEntry {
        ok: true,
        version: Some(label.to_owned()),
        detail: Some(detail),
        error: None,
    }
}

fn check_gh_workflow_scope(probe: &impl CommandProbe, gh: &str) -> Option<DoctorEntry> {
    check_gh_workflow_scope_with(|args| probe.run(gh, args))
}

fn check_gh_workflow_scope_with<F>(mut run_auth_status: F) -> Option<DoctorEntry>
where
    F: FnMut(&[&str]) -> Option<DoctorCommandOutput>,
{
    let output = run_auth_status(&["auth", "status", "--hostname", "github.com"])?;
    if !output.success {
        return None;
    }
    let combined = format!("{}{}", output.stdout, output.stderr).to_lowercase();
    if !combined.contains("token scopes") {
        return Some(DoctorEntry {
            ok: true,
            version: Some(
                "gh auth (fine-grained / app) - scope not inspectable locally".to_owned(),
            ),
            detail: None,
            error: None,
        });
    }

    if combined.contains("'workflow'") || combined.contains("\"workflow\"") {
        return Some(DoctorEntry {
            ok: true,
            version: Some("workflow scope present".to_owned()),
            detail: None,
            error: None,
        });
    }

    Some(DoctorEntry {
        ok: false,
        version: Some("gh token missing `workflow` scope".to_owned()),
        detail: Some(
            "`cloud retarget`/`cloud handoff run --apply` need workflow scope to cancel runs. Fix:\n  gh auth refresh -h github.com -s workflow\nFine-grained tokens + GitHub App identities: see docs/install.md First-run auth.".to_owned(),
        ),
        error: None,
    })
}

fn check_daemon_version_drift(state_dir: &Path, cli_version: &str) -> Option<DoctorEntry> {
    Some(daemon_version_entry(read_daemon_version_relation(
        state_dir,
        cli_version,
    )?))
}

#[cfg(test)]
fn check_daemon_version_drift_with(
    status: Option<&serde_json::Value>,
    cli_version: &str,
) -> Option<DoctorEntry> {
    Some(daemon_version_entry(
        crate::daemon_version::compare_daemon_version(status, cli_version)?,
    ))
}

/// Whether the active `~/.local/bin/shipyard` is the Developer ID release.
/// macOS privacy grants follow that identity, so any other binary there (a
/// local build, an ad-hoc re-sign) raises prompts that stall unattended work.
/// Advisory for readiness: the binary itself still runs.
fn check_release_identity() -> Option<DoctorEntry> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let active = crate::paths::home_dir().join(".local/bin/shipyard");
    release_identity_entry(&active, crate::release_identity::check)
}

fn release_identity_entry(
    active: &Path,
    check: impl FnOnce(&Path) -> crate::release_identity::ReleaseIdentity,
) -> Option<DoctorEntry> {
    use crate::release_identity::{RELEASE_IDENTIFIER, RELEASE_TEAM, ReleaseIdentity};
    if !active.exists() {
        return None;
    }
    let resolved = std::fs::canonicalize(active).unwrap_or_else(|_| active.to_path_buf());
    let expected = format!("Developer ID, identifier {RELEASE_IDENTIFIER}, team {RELEASE_TEAM}");
    Some(match check(&resolved) {
        ReleaseIdentity::Release => DoctorEntry::ok(format!("release identity ({expected})")),
        ReleaseIdentity::NotRelease(detail) => DoctorEntry {
            ok: false,
            version: Some("not the Developer ID release".to_owned()),
            detail: Some(format!(
                "{} is not signed as the release ({expected}): {detail}. macOS treats it as a new \
                 privacy identity, so unattended work that touches a protected location waits on a \
                 prompt. Install the release with `shipyard runner fleet-update --to <tag> \
                 --host-class <this host> --apply`.",
                resolved.display()
            )),
            error: None,
        },
        ReleaseIdentity::Unchecked(detail) => DoctorEntry {
            ok: false,
            version: Some("release identity unchecked".to_owned()),
            detail: Some(format!("could not check {}: {detail}", resolved.display())),
            error: None,
        },
    })
}

fn check_ghapp_generation() -> Option<DoctorEntry> {
    let generation = crate::auth_generation::selected_generation(&crate::paths::home_dir())?;
    let version = crate::auth_generation::generation_version(&generation);
    Some(ghapp_generation_entry(
        env!("CARGO_PKG_VERSION"),
        version.as_deref(),
    ))
}

/// Advisory generation check shared by `doctor` and the lightweight status
/// command. A missing selector is intentionally silent for installations that
/// do not use the GitHub App wrapper.
pub(crate) fn ghapp_generation_status_entry() -> Option<DoctorEntry> {
    check_ghapp_generation()
}

/// Report the live ghapp wrapper generation against this CLI. Advisory: it
/// does not affect readiness, because an older wrapper still works; it only
/// lacks the wrapper fixes released since.
fn ghapp_generation_entry(cli_version: &str, generation_version: Option<&str>) -> DoctorEntry {
    let Some(generation_version) = generation_version else {
        return DoctorEntry {
            ok: false,
            version: None,
            detail: Some(
                "the selected ghapp generation's Shipyard binary did not report a version"
                    .to_owned(),
            ),
            error: None,
        };
    };
    match crate::auth_generation::lag_warning(cli_version, generation_version) {
        None => DoctorEntry::ok(format!("ghapp wrapper from Shipyard {generation_version}")),
        Some(warning) => DoctorEntry {
            ok: false,
            version: Some(format!(
                "ghapp wrapper: {generation_version}   cli: {cli_version}"
            )),
            detail: Some(warning),
            error: None,
        },
    }
}

/// The running daemon's public-ingress self-check. A failing check means
/// GitHub cannot deliver webhooks to this host, so waits fall back to polling;
/// that is degraded, never silent. Advisory for readiness: the host still
/// works through polling. `None` for a daemon that has not run the check.
fn daemon_public_ingress_entry(status: &serde_json::Value) -> Option<DoctorEntry> {
    let ingress = status.get("tunnel")?.get("public_ingress")?.as_object()?;
    let state = ingress.get("state")?.as_str()?;
    let detail = ingress
        .get("detail")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    Some(match state {
        "failing" => {
            let heal = ingress.get("self_heal");
            let attempts = heal
                .and_then(|heal| heal.get("reapplies"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            let exhausted = heal
                .and_then(|heal| heal.get("exhausted"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            DoctorEntry {
                ok: false,
                version: Some("degraded: GitHub cannot reach this daemon".to_owned()),
                detail: Some(format!(
                    "{detail}. Funnel re-applied {attempts} time(s){}; waits fall back to polling until a check succeeds.",
                    if exhausted {
                        ", self-heal exhausted: re-apply the funnel by hand"
                    } else {
                        ""
                    }
                )),
                error: None,
            }
        }
        "ok" => DoctorEntry::ok("public ingress reachable"),
        other => DoctorEntry {
            ok: true,
            version: Some(format!("public ingress check {other}")),
            detail: (!detail.is_empty()).then(|| detail.to_owned()),
            error: None,
        },
    })
}

fn check_daemon_watched_repos(mode: RuntimeMode, state_dir: &Path) -> Option<DoctorEntry> {
    let status = crate::daemon_ipc::read_daemon_status(state_dir)?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let registrar = crate::registrar::Registrar::new_with_context(mode, state_dir, &cwd);
    daemon_watched_repos_entry(&status, |repo| {
        let mut anonymous = crate::repo_slug::anonymous_probe;
        let mut authenticated = |slug: &str| registrar.probe_repo_name(slug);
        crate::repo_slug::resolve(repo, &mut [&mut anonymous, &mut authenticated])
    })
}

/// Flag every repository the running daemon watches under a name GitHub no
/// longer answers to. Such a daemon keeps polling through redirects while its
/// webhook registration fails on every attempt, so nothing else surfaces it.
fn daemon_watched_repos_entry(
    status: &serde_json::Value,
    mut resolve_one: impl FnMut(&str) -> crate::repo_slug::SlugResolution,
) -> Option<DoctorEntry> {
    use crate::repo_slug::SlugResolution;

    let repos: Vec<String> = status
        .get("configured_repos")
        .or_else(|| status.get("registered_repos"))
        .and_then(serde_json::Value::as_array)?
        .iter()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_owned)
        .collect();
    if repos.is_empty() {
        return None;
    }
    let mut problems = Vec::new();
    let mut unresolved = Vec::new();
    for repo in &repos {
        match resolve_one(repo) {
            SlugResolution::Canonical => {}
            SlugResolution::Renamed { to } => problems.push(format!(
                "{repo} is now {to} on GitHub; run `shipyard daemon refresh` so the daemon watches {to}"
            )),
            SlugResolution::NotFound => problems.push(format!(
                "{repo} returns 404 to both an anonymous read and the configured credential"
            )),
            SlugResolution::Unknown { reason } => unresolved.push(format!("{repo}: {reason}")),
        }
    }
    let mut detail = problems.clone();
    if !unresolved.is_empty() {
        detail.push(format!("could not resolve {}", unresolved.join("; ")));
    }
    Some(DoctorEntry {
        ok: problems.is_empty(),
        version: Some(format!("daemon advertises {} repo(s)", repos.len())),
        detail: (!detail.is_empty()).then(|| detail.join("\n")),
        error: None,
    })
}

fn daemon_version_entry(relation: DaemonVersionRelation) -> DoctorEntry {
    match relation {
        DaemonVersionRelation::Match { daemon_version, .. } => DoctorEntry {
            ok: true,
            version: Some(format!("daemon v{daemon_version} matches CLI")),
            detail: None,
            error: None,
        },
        DaemonVersionRelation::Mismatch {
            daemon_version,
            cli_version,
        } => DoctorEntry {
            ok: false,
            version: Some(format!("daemon: v{daemon_version}   cli: {cli_version}")),
            detail: Some(
                "The running daemon is an older build than the CLI on PATH. Run `shipyard daemon refresh` to replace it with a fresh daemon from the current binary.".to_owned(),
            ),
            error: None,
        },
        DaemonVersionRelation::UnknownDaemonVersion { cli_version } => DoctorEntry {
            ok: false,
            version: Some(format!("daemon: <unknown>   cli: {cli_version}")),
            detail: Some(
                "The running daemon predates version reporting. Run `shipyard daemon refresh` to replace it with a fresh daemon from the current binary.".to_owned(),
            ),
            error: None,
        },
    }
}

fn check_release_bot_token_with<F>(
    repo_slug: Option<&str>,
    mut secret_names: F,
) -> Option<DoctorEntry>
where
    F: FnMut(&str) -> Option<Vec<String>>,
{
    let repo_slug = repo_slug?;
    let secrets = secret_names(repo_slug)?;
    if secrets.iter().any(|name| name == "RELEASE_BOT_TOKEN") {
        return Some(DoctorEntry {
            ok: true,
            version: Some("configured".to_owned()),
            detail: Some(
                "auto-release.yml will use this for tag pushes; downstream release.yml fires on its own.".to_owned(),
            ),
            error: None,
        });
    }

    Some(DoctorEntry {
        ok: false,
        version: Some("missing".to_owned()),
        detail: Some(format!(
            "Auto-release will fall back to GITHUB_TOKEN; tag pushes won't trigger release.yml. Fix: github.com/{repo_slug}/settings/secrets/actions -> add repository secret RELEASE_BOT_TOKEN. See RELEASING.md for the full walkthrough."
        )),
        error: None,
    })
}

fn check_tag_drift(cwd: &Path, warn_threshold: u32) -> Option<DoctorEntry> {
    check_tag_drift_with(cwd, warn_threshold, |args, cwd| {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    })
}

fn check_tag_drift_with<F>(
    cwd: &Path,
    warn_threshold: u32,
    mut git_output: F,
) -> Option<DoctorEntry>
where
    F: FnMut(&[&str], &Path) -> Option<String>,
{
    let tag = git_output(
        &["describe", "--tags", "--abbrev=0", "--match", "v[0-9]*"],
        cwd,
    )?;
    if tag.is_empty() {
        return None;
    }
    let count = git_output(
        &["rev-list", "--count", &format!("{tag}..HEAD"), "--", "src/"],
        cwd,
    )?;
    let count = count.parse::<u32>().ok()?;

    if count == 0 {
        return Some(DoctorEntry {
            ok: true,
            version: Some(format!("up-to-date ({tag})")),
            detail: Some("No CLI-surface commits since the latest tag.".to_owned()),
            error: None,
        });
    }
    if count < warn_threshold {
        return Some(DoctorEntry {
            ok: true,
            version: Some(format!("{count} commit(s) ahead of {tag}")),
            detail: Some(format!(
                "A release would pick up these changes. Under threshold ({warn_threshold}), so advisory only."
            )),
            error: None,
        });
    }

    Some(DoctorEntry {
        ok: false,
        version: Some(format!("{count} commits ahead of {tag}")),
        detail: Some(
            "User-visible changes have accumulated without a release. Either bump before release or update the release process so CLI-facing fixes do not drift indefinitely.".to_owned(),
        ),
        error: None,
    })
}

fn detect_repo_slug(cwd: &Path) -> Option<String> {
    let output = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_github_repo_slug(String::from_utf8_lossy(&output.stdout).trim())
}

fn default_branch(mode: RuntimeMode, cwd: &Path, repo_slug: &str) -> Option<String> {
    let output = gh_command(mode, cwd)?
        .args([
            "repo",
            "view",
            repo_slug,
            "--json",
            "defaultBranchRef",
            "--jq",
            ".defaultBranchRef.name",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if branch.is_empty() {
        return None;
    }
    Some(branch)
}

fn gh_command(mode: RuntimeMode, cwd: &Path) -> Option<Command> {
    GhClient::from_cwd(mode, cwd)
        .ok()?
        .prepare_command(
            cwd,
            None,
            GhSupervision::Unsupervised,
            GhAuthPolicy::Default,
        )
        .ok()
}

fn parse_github_repo_slug(remote: &str) -> Option<String> {
    let remote = remote.trim().trim_end_matches('/').trim_end_matches(".git");
    [
        "git@github.com:",
        "ssh://git@github.com/",
        "https://github.com/",
        "http://github.com/",
    ]
    .iter()
    .find_map(|prefix| remote.strip_prefix(prefix))
    .and_then(|path| {
        let mut parts = path.split('/');
        let owner = parts.next()?;
        let repo = parts.next()?;
        if owner.is_empty() || repo.is_empty() || parts.next().is_some() {
            return None;
        }
        Some(format!("{owner}/{repo}"))
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[cfg(unix)]
    use super::{CLEANUP_DEFAULT_INTERVAL_SECS, cleanup_stale_after};

    #[cfg(unix)]
    #[test]
    fn the_system_probe_refuses_gh_from_path_in_a_test() {
        let refused =
            std::panic::catch_unwind(|| super::SystemCommandProbe.run("gh", &["--version"]));
        assert!(refused.is_err(), "the system probe ran `gh` from PATH");
        // Any other command is the host's, as before.
        assert!(super::SystemCommandProbe.run("true", &[]).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn doctor_checks_the_gh_the_config_names() {
        // With no config doctor checks `gh` on PATH; with
        // `github.auth.ambient_gh_binary` it checks that binary, the one
        // Shipyard runs.
        let temp = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            super::doctor_gh_program(crate::identity::RuntimeMode::Shipyard, temp.path()),
            "gh"
        );
        std::fs::create_dir_all(temp.path().join(".shipyard.local")).expect("local dir");
        std::fs::write(
            temp.path().join(".shipyard.local/config.toml"),
            crate::test_support::refusing_gh_config(),
        )
        .expect("config");
        assert_eq!(
            super::doctor_gh_program(crate::identity::RuntimeMode::Shipyard, temp.path()),
            crate::test_support::refusing_gh().display().to_string()
        );
    }

    use super::{
        AmbientGhCliAuth, CommandProbe, DoctorCommandOutput, DoctorReport, GhAuthCheckError,
        ReleaseBotSecretState, ambient_gh_cli_auth_from, check_cleanup_status,
        check_daemon_version_drift_with, check_gh_workflow_scope_for_auth,
        check_gh_workflow_scope_with, check_macos_gatekeeper_health_with,
        check_release_bot_token_with, check_shipyard_path_shadows_with, check_tag_drift_with,
        collect_report_with_github_auth, configured_token_scope_entry, github_auth_entry,
        github_auth_entry_result, is_runner_target, nsc_entry, parse_github_repo_slug,
        release_chain_result_entry, runner_check,
    };
    use crate::executor::dispatch::{ExecutorDispatcher, resolve_targets_from_table};
    use crate::gh::{GhAuthSourceSummary, GhAuthSummary, GhPrepareError};
    use crate::identity::RuntimeMode;
    use crate::job::ValidationMode;

    struct FakeProbe {
        values: std::collections::HashMap<String, String>,
    }

    impl CommandProbe for FakeProbe {
        fn probe(&self, command: &str, _args: &[&str]) -> Option<String> {
            self.values.get(command).cloned()
        }
    }

    fn report_with(values: &[(&str, &str)]) -> DoctorReport {
        let temp = tempfile::tempdir().expect("tempdir");
        let probe = FakeProbe {
            values: values
                .iter()
                .map(|(command, version)| ((*command).to_owned(), (*version).to_owned()))
                .collect(),
        };
        collect_report_with_github_auth(
            &probe,
            RuntimeMode::Isolated,
            temp.path(),
            temp.path(),
            &Ok(GhAuthSummary {
                source: GhAuthSourceSummary::GhCli,
                token_kind: None,
                expires_at: None,
            }),
        )
    }

    #[test]
    fn doctor_reports_a_failing_public_ingress_as_degraded() {
        let failing = serde_json::json!({"tunnel": {"public_ingress": {
            "state": "failing",
            "detail": "208.111.34.11: TLS handshake failed at the relay",
            "self_heal": {"reapplies": 6, "exhausted": true},
        }}});
        let entry = super::daemon_public_ingress_entry(&failing).expect("entry");
        assert!(!entry.ok);
        assert_eq!(
            entry.version.as_deref(),
            Some("degraded: GitHub cannot reach this daemon")
        );
        let detail = entry.detail.expect("detail");
        assert!(detail.contains("TLS handshake failed"), "{detail}");
        assert!(detail.contains("self-heal exhausted"), "{detail}");

        let ok = serde_json::json!({"tunnel": {"public_ingress": {"state": "ok", "detail": ""}}});
        assert!(super::daemon_public_ingress_entry(&ok).expect("entry").ok);
        // A daemon without the check yields no row rather than a false pass.
        let old = serde_json::json!({"tunnel": {"backend": "tailscale"}});
        assert!(super::daemon_public_ingress_entry(&old).is_none());
    }

    #[test]
    fn ready_depends_on_core_tools_only() {
        let report = report_with(&[("git", "git version 2.48.0"), ("ssh", "OpenSSH_9.9")]);
        assert!(report.ready);
        assert!(report.checks["Core"]["git"].ok);
        assert!(report.checks["Core"]["ssh"].ok);
        assert!(!report.checks["Cloud providers"]["gh"].ok);
        // nsc is an optional provider: absent + unconfigured reads as a calm
        // green "not configured (optional)", not a red ✗.
        let nsc = &report.checks["Cloud providers"]["nsc"];
        assert!(nsc.ok);
        assert_eq!(nsc.version.as_deref(), Some("not configured (optional)"));
    }

    #[test]
    fn cleanup_status_is_absent_until_the_scheduler_has_run() {
        let temp = tempfile::tempdir().expect("tempdir");
        assert!(check_cleanup_status(temp.path()).is_none());
    }

    #[test]
    fn cleanup_status_surfaces_an_interrupted_run_without_a_receipt() {
        let temp = tempfile::tempdir().expect("tempdir");
        let marker = temp.path().join("cleanup/last-run.in-progress");
        std::fs::create_dir_all(marker.parent().expect("parent")).expect("directory");
        std::fs::write(&marker, "2026-10-29T08:00:00Z\n").expect("marker");
        let entry = check_cleanup_status(temp.path()).expect("entry");
        assert!(!entry.ok);
        assert_eq!(entry.version.as_deref(), Some("interrupted"));
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_status_rejects_a_stale_marker_even_when_its_pid_is_reused() {
        let temp = tempfile::tempdir().expect("tempdir");
        let marker = temp.path().join("cleanup/last-run.in-progress");
        std::fs::create_dir_all(marker.parent().expect("parent")).expect("directory");
        let started_at = chrono::Utc::now()
            - cleanup_stale_after(CLEANUP_DEFAULT_INTERVAL_SECS)
            - chrono::Duration::minutes(1);
        std::fs::write(
            &marker,
            serde_json::json!({
                "schema": "shipyard-cleanup-progress/v1",
                "pid": std::process::id(),
                "started_at": started_at.to_rfc3339(),
                "interval_seconds": CLEANUP_DEFAULT_INTERVAL_SECS
            })
            .to_string(),
        )
        .expect("marker");
        let entry = check_cleanup_status(temp.path()).expect("entry");
        assert!(!entry.ok);
        assert_eq!(entry.version.as_deref(), Some("interrupted"));
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_status_rejects_a_future_in_progress_marker() {
        let temp = tempfile::tempdir().expect("tempdir");
        let marker = temp.path().join("cleanup/last-run.in-progress");
        std::fs::create_dir_all(marker.parent().expect("parent")).expect("directory");
        let started_at = chrono::Utc::now() + chrono::Duration::minutes(10);
        std::fs::write(
            &marker,
            serde_json::json!({
                "schema": "shipyard-cleanup-progress/v1",
                "pid": std::process::id(),
                "started_at": started_at.to_rfc3339(),
                "interval_seconds": CLEANUP_DEFAULT_INTERVAL_SECS
            })
            .to_string(),
        )
        .expect("marker");
        let entry = check_cleanup_status(temp.path()).expect("entry");
        assert!(!entry.ok);
        assert_eq!(entry.version.as_deref(), Some("interrupted"));
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_status_rejects_an_unrecognised_progress_marker_schema() {
        let temp = tempfile::tempdir().expect("tempdir");
        let marker = temp.path().join("cleanup/last-run.in-progress");
        std::fs::create_dir_all(marker.parent().expect("parent")).expect("directory");
        std::fs::write(
            &marker,
            serde_json::json!({
                "schema": "other-progress/v1",
                "pid": std::process::id(),
                "started_at": chrono::Utc::now().to_rfc3339(),
                "interval_seconds": CLEANUP_DEFAULT_INTERVAL_SECS
            })
            .to_string(),
        )
        .expect("marker");
        let entry = check_cleanup_status(temp.path()).expect("entry");
        assert!(!entry.ok);
        assert_eq!(entry.version.as_deref(), Some("interrupted"));
    }

    #[test]
    fn cleanup_status_surfaces_a_recent_refusal() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("cleanup/last-run.json");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(
            &path,
            serde_json::json!({
                "schema": "shipyard-cleanup-status/v1",
                "observed_at": chrono::Utc::now().to_rfc3339(),
                "ok": false,
                "cleanup_exit": 1,
                "validation_tmp_exit": 0,
                "cleanup_output": "refusing log cleanup: malformed terminal job sy-1"
            })
            .to_string(),
        )
        .expect("status");
        let entry = check_cleanup_status(temp.path()).expect("entry");
        assert!(!entry.ok);
        assert_eq!(entry.version.as_deref(), Some("failed"));
        assert!(
            entry
                .detail
                .as_deref()
                .unwrap()
                .contains("malformed terminal job")
        );
    }

    #[test]
    fn failed_cleanup_receipt_degrades_the_doctor_report() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("cleanup/last-run.json");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(
            &path,
            serde_json::json!({
                "schema": "shipyard-cleanup-status/v1",
                "observed_at": chrono::Utc::now().to_rfc3339(),
                "ok": false,
                "cleanup_exit": 1,
                "validation_tmp_exit": 0,
                "cleanup_output": "refusing log cleanup: malformed terminal job sy-1"
            })
            .to_string(),
        )
        .expect("status");
        // report_with uses a different temporary home; exercise the collector
        // directly so the state directory is the one carrying the receipt.
        let probe = FakeProbe {
            values: [("git", "git version 2.48.0"), ("ssh", "OpenSSH_9.9")]
                .into_iter()
                .map(|(command, version)| (command.to_owned(), version.to_owned()))
                .collect(),
        };
        let report = collect_report_with_github_auth(
            &probe,
            RuntimeMode::Isolated,
            temp.path(),
            temp.path(),
            &Ok(GhAuthSummary {
                source: GhAuthSourceSummary::GhCli,
                token_kind: None,
                expires_at: None,
            }),
        );
        assert!(
            report.ready,
            "cleanup warnings must not make CI readiness red: {report:?}"
        );
        assert!(!report.checks["Core"]["cleanup"].ok);
    }

    #[test]
    fn cleanup_status_rejects_stale_scheduler_receipt() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("cleanup/last-run.json");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(
            &path,
            serde_json::json!({
                "schema": "shipyard-cleanup-status/v1",
                "observed_at": (chrono::Utc::now() - chrono::Duration::hours(49)).to_rfc3339(),
                "interval_seconds": 21600,
                "ok": true,
                "cleanup_exit": 0,
                "validation_tmp_exit": 0
            })
            .to_string(),
        )
        .expect("status");
        let entry = check_cleanup_status(temp.path()).expect("entry");
        assert!(!entry.ok);
        assert_eq!(entry.version.as_deref(), Some("stale"));
    }

    #[test]
    fn cleanup_status_reports_validation_only_failure() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("cleanup/last-run.json");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(
            &path,
            serde_json::json!({
                "schema": "shipyard-cleanup-status/v1",
                "observed_at": chrono::Utc::now().to_rfc3339(),
                "ok": false,
                "cleanup_exit": 0,
                "validation_tmp_exit": 1,
                "cleanup_output": "cleanup ok",
                "validation_tmp_output": "validation refusal"
            })
            .to_string(),
        )
        .expect("status");
        let entry = check_cleanup_status(temp.path()).expect("entry");
        assert!(!entry.ok);
        assert!(entry.detail.as_deref().unwrap().contains("validation-tmp"));
        assert!(
            entry
                .detail
                .as_deref()
                .unwrap()
                .contains("validation refusal")
        );
        assert!(!entry.detail.as_deref().unwrap().contains("cleanup ok"));
    }

    #[test]
    fn cleanup_status_rejects_future_receipt() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("cleanup/last-run.json");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        std::fs::write(
            &path,
            serde_json::json!({
                "schema": "shipyard-cleanup-status/v1",
                "observed_at": (chrono::Utc::now() + chrono::Duration::minutes(10)).to_rfc3339(),
                "ok": true,
                "cleanup_exit": 0,
                "validation_tmp_exit": 0
            })
            .to_string(),
        )
        .expect("status");
        let entry = check_cleanup_status(temp.path()).expect("entry");
        assert!(!entry.ok);
        assert_eq!(entry.version.as_deref(), Some("invalid"));
    }

    #[test]
    fn nsc_entry_reports_version_when_installed() {
        let entry = nsc_entry(Some("nsc 1.2.3".to_owned()), false);
        assert!(entry.ok);
        assert_eq!(entry.version.as_deref(), Some("nsc 1.2.3"));
    }

    #[test]
    fn nsc_entry_is_optional_green_when_absent_and_unconfigured() {
        let entry = nsc_entry(None, false);
        assert!(entry.ok);
        assert_eq!(entry.version.as_deref(), Some("not configured (optional)"));
        assert!(entry.error.is_none());
    }

    #[test]
    fn nsc_entry_fails_when_configured_but_missing() {
        let entry = nsc_entry(None, true);
        assert!(!entry.ok);
        assert_eq!(entry.error.as_deref(), Some("not installed"));
    }

    #[test]
    fn github_auth_repo_slug_in_repoless_context_is_green_not_misconfigured() {
        let entry = github_auth_entry_result(
            &Err(GhAuthCheckError::Prepare(GhPrepareError::RepoSlugRequired)),
            &AmbientGhCliAuth::Unknown,
        );
        assert!(
            entry.ok,
            "repo-context placeholder should not read as broken"
        );
        assert!(entry.error.is_none());
        assert!(
            entry
                .detail
                .as_deref()
                .unwrap()
                .contains("--repo <owner>/<name>"),
            "should suggest pinning a repo"
        );
    }

    #[test]
    fn github_auth_broken_source_is_red_with_gh_fallback_hint() {
        let entry = github_auth_entry_result(
            &Err(GhAuthCheckError::Prepare(GhPrepareError::HelperStdoutEmpty)),
            &AmbientGhCliAuth::Unknown,
        );
        assert!(!entry.ok);
        // No longer leads with the alarming "fails closed" wording; instead it
        // tells gh-only users they can just drop [github.auth].
        let detail = entry.detail.as_deref().unwrap();
        assert!(detail.contains("ambient `gh`"));
        assert!(!detail.contains("fails closed"));
    }

    #[test]
    fn ambient_probe_reports_valid_on_success() {
        let ambient = ambient_gh_cli_auth_from(|args| {
            assert_eq!(args, ["auth", "status", "--hostname", "github.com"]);
            Some(DoctorCommandOutput {
                success: true,
                stdout: "✓ Logged in to github.com account octocat\n".to_owned(),
                stderr: String::new(),
            })
        });
        assert_eq!(ambient, AmbientGhCliAuth::Valid);
    }

    #[test]
    fn ambient_probe_reports_invalid_on_nonzero_exit() {
        let ambient = ambient_gh_cli_auth_from(|_| {
            Some(DoctorCommandOutput {
                success: false,
                stdout: String::new(),
                stderr: "X github.com: The token in keyring is invalid.\n".to_owned(),
            })
        });
        match ambient {
            AmbientGhCliAuth::Invalid(reason) => assert!(reason.to_lowercase().contains("invalid")),
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[test]
    fn ambient_probe_reports_unknown_when_gh_absent() {
        let ambient = ambient_gh_cli_auth_from(|_| None);
        assert_eq!(ambient, AmbientGhCliAuth::Unknown);
    }

    #[test]
    fn github_auth_entry_downgrades_invalid_ambient_token() {
        let summary = GhAuthSummary {
            source: GhAuthSourceSummary::GhCli,
            token_kind: None,
            expires_at: None,
        };
        let entry = github_auth_entry(
            &summary,
            &AmbientGhCliAuth::Invalid("The token in keyring is invalid.".to_owned()),
        );
        assert!(!entry.ok, "a dead ambient token must not read as ok");
        assert_eq!(entry.error.as_deref(), Some("ambient gh token invalid"));
        let detail = entry.detail.as_deref().expect("detail");
        assert!(detail.contains("pauses live updates"));
        assert!(detail.contains("gh auth"));
    }

    #[test]
    fn github_auth_entry_valid_ambient_is_green_with_caveat() {
        let summary = GhAuthSummary {
            source: GhAuthSourceSummary::GhCli,
            token_kind: None,
            expires_at: None,
        };
        let entry = github_auth_entry(&summary, &AmbientGhCliAuth::Valid);
        assert!(entry.ok);
        assert_eq!(entry.version.as_deref(), Some("gh-cli (ambient)"));
        let detail = entry.detail.as_deref().expect("detail");
        // Still green, but no longer a bare "ok" — warns about the failure mode.
        assert!(detail.contains("anonymous 60/hr"));
    }

    #[test]
    fn github_auth_entry_unknown_ambient_stays_green_with_verify_hint() {
        let summary = GhAuthSummary {
            source: GhAuthSourceSummary::GhCli,
            token_kind: None,
            expires_at: None,
        };
        let entry = github_auth_entry(&summary, &AmbientGhCliAuth::Unknown);
        assert!(entry.ok);
        let detail = entry.detail.as_deref().expect("detail");
        assert!(detail.contains("Couldn't verify"));
    }

    #[test]
    fn missing_core_tool_makes_report_not_ready() {
        let report = report_with(&[("git", "git version 2.48.0")]);
        assert!(!report.ready);
        assert_eq!(
            report.checks["Core"]["ssh"].error.as_deref(),
            Some("not installed")
        );
    }

    #[test]
    fn report_sections_match_gui_expectations() {
        let report = report_with(&[
            ("git", "git version 2.48.0"),
            ("ssh", "OpenSSH_9.9"),
            ("gh", "gh version 2.78.0"),
            ("nsc", "0.0.0"),
        ]);
        assert!(report.checks.contains_key("Core"));
        assert!(report.checks.contains_key("Cloud providers"));
        assert!(report.checks["Core"]["rich-bundle"].ok);
        assert_eq!(
            report.checks["Core"]["rich-bundle"].version.as_deref(),
            Some("not applicable (native renderer)")
        );
        assert_eq!(
            report.checks["Cloud providers"]["gh"].version.as_deref(),
            Some("gh version 2.78.0")
        );
        assert!(report.checks["Cloud providers"].contains_key("gh-scope"));
    }

    #[test]
    fn runner_check_reports_missing_ssh_host_as_misconfigured() {
        let config = r#"
            [targets.linux]
            backend = "ssh"
            platform = "linux-x64"
            repo_path = "/srv/repo"
        "#
        .parse()
        .expect("toml");
        let target = resolve_targets_from_table(&config, ValidationMode::Full)
            .expect("targets")
            .remove(0);
        let entry = runner_check(&ExecutorDispatcher::new(None), &target);

        assert!(!entry.ok);
        assert_eq!(entry.version.as_deref(), Some("misconfigured"));
        assert_eq!(entry.detail.as_deref(), Some("target has no `host` field"));
    }

    fn runner_config(default_line: &str) -> crate::config::LoadedConfig {
        crate::config::LoadedConfig {
            data: format!(
                "[targets.linux]\nbackend = \"ssh\"\nplatform = \"linux-x64\"\nrepo_path = \"/srv/repo\"\n{default_line}\n"
            )
            .parse()
            .expect("toml"),
            global_dir: std::path::PathBuf::from("/nonexistent-global"),
            project_dir: None,
            local_dir: None,
            local_overlay_source: crate::config::LocalOverlaySource::None,
        }
    }

    #[test]
    fn runner_checks_name_an_opt_in_target_without_probing_it() {
        let rows = super::collect_runner_checks(&runner_config("default = false")).expect("rows");
        let entry = &rows["linux"];
        assert!(
            entry.ok,
            "an unrequested opt-in target is not a validation gap"
        );
        assert_eq!(entry.version.as_deref(), Some("opt-in, not run"));

        let probed = super::collect_runner_checks(&runner_config("")).expect("rows");
        assert!(
            !probed["linux"].ok,
            "control: the same target probes as misconfigured"
        );
    }

    #[test]
    fn runner_filter_omits_local_targets() {
        let config = r#"
            [targets.local]
            backend = "local"
            platform = "linux-x64"
        "#
        .parse()
        .expect("toml");
        let target = resolve_targets_from_table(&config, ValidationMode::Full)
            .expect("targets")
            .remove(0);

        assert!(!is_runner_target(&target));
    }

    #[test]
    fn release_chain_success_with_missing_secret_reports_fallback_token() {
        let entry = release_chain_result_entry("success", ReleaseBotSecretState::Missing);

        assert!(!entry.ok);
        assert_eq!(entry.version.as_deref(), Some("fallback-token"));
        assert!(
            entry
                .detail
                .as_deref()
                .expect("detail")
                .contains("GITHUB_TOKEN fallback")
        );
    }

    #[test]
    fn gh_workflow_scope_uses_github_com_and_detects_classic_scope() {
        let mut requested_args = Vec::new();
        let entry = check_gh_workflow_scope_with(|args| {
            requested_args = args.iter().map(ToString::to_string).collect();
            Some(DoctorCommandOutput {
                success: true,
                stdout: String::new(),
                stderr: "Token scopes: 'gist', 'repo', 'workflow'\n".to_owned(),
            })
        })
        .expect("entry");

        assert_eq!(
            requested_args,
            ["auth", "status", "--hostname", "github.com"]
        );
        assert!(entry.ok);
        assert_eq!(entry.version.as_deref(), Some("workflow scope present"));
    }

    #[test]
    fn gh_workflow_scope_flags_missing_classic_scope() {
        let entry = check_gh_workflow_scope_with(|_| {
            Some(DoctorCommandOutput {
                success: true,
                stdout: "Token scopes: 'repo'\n".to_owned(),
                stderr: String::new(),
            })
        })
        .expect("entry");

        assert!(!entry.ok);
        assert_eq!(
            entry.version.as_deref(),
            Some("gh token missing `workflow` scope")
        );
        assert!(
            entry
                .detail
                .as_deref()
                .expect("detail")
                .contains("gh auth refresh -h github.com -s workflow")
        );
    }

    #[test]
    fn gh_workflow_scope_passes_when_scope_is_not_locally_inspectable() {
        let entry = check_gh_workflow_scope_with(|_| {
            Some(DoctorCommandOutput {
                success: true,
                stdout: "Logged in to github.com account user\n".to_owned(),
                stderr: String::new(),
            })
        })
        .expect("entry");

        assert!(entry.ok);
        assert!(
            entry
                .version
                .as_deref()
                .expect("version")
                .contains("scope not inspectable locally")
        );
    }

    #[test]
    fn gh_workflow_scope_is_silent_when_gh_auth_status_fails() {
        assert!(
            check_gh_workflow_scope_with(|_| Some(DoctorCommandOutput {
                success: false,
                stdout: String::new(),
                stderr: "not logged in".to_owned(),
            }))
            .is_none()
        );
    }

    #[test]
    fn github_auth_entry_describes_env_source_without_token_value() {
        let summary = GhAuthSummary {
            source: GhAuthSourceSummary::Env {
                token_env: "SHIPYARD_GITHUB_TOKEN".to_owned(),
            },
            token_kind: None,
            expires_at: None,
        };

        let entry = github_auth_entry(&summary, &AmbientGhCliAuth::Unknown);

        assert!(entry.ok);
        assert_eq!(entry.version.as_deref(), Some("env SHIPYARD_GITHUB_TOKEN"));
        let detail = entry.detail.as_deref().expect("detail");
        assert!(detail.contains("SHIPYARD_GITHUB_TOKEN"));
        assert!(detail.contains("GH_TOKEN"));
    }

    #[test]
    fn github_auth_entry_describes_app_helper_expiry() {
        let expires_at = chrono::DateTime::parse_from_rfc3339("2026-05-26T20:12:00Z")
            .expect("time")
            .with_timezone(&chrono::Utc);
        let summary = GhAuthSummary {
            source: GhAuthSourceSummary::Command,
            token_kind: Some("github-app-installation".to_owned()),
            expires_at: Some(expires_at),
        };

        let entry = github_auth_entry(&summary, &AmbientGhCliAuth::Unknown);

        assert!(entry.ok);
        assert_eq!(
            entry.version.as_deref(),
            Some("command helper (github-app-installation)")
        );
        let detail = entry.detail.as_deref().expect("detail");
        assert!(detail.contains("GitHub App installation token detected"));
        assert!(detail.contains("2026-05-26T20:12:00+00:00"));
    }

    #[test]
    fn configured_token_scope_entry_is_green_informational_for_app_token() {
        let summary = GhAuthSummary {
            source: GhAuthSourceSummary::Command,
            token_kind: Some("github-app-installation".to_owned()),
            expires_at: None,
        };

        let entry = configured_token_scope_entry(&summary);

        // App-token scopes can't be inspected locally — that's informational
        // (green), matching the ambient fine-grained/app path, not a red ✗.
        assert!(entry.ok);
        assert!(entry.error.is_none());
        let version = entry.version.as_deref().expect("version");
        assert!(version.contains("app token"));
        assert!(version.contains("not inspectable locally"));
        // The actionable "verify Actions: Read/write" guidance is retained.
        let detail = entry.detail.as_deref().expect("detail");
        assert!(detail.contains("App installation permissions"));
        assert!(detail.contains("Actions: Read and write"));
    }

    #[test]
    fn workflow_scope_uses_ambient_probe_only_for_gh_cli_auth() {
        let summary = GhAuthSummary {
            source: GhAuthSourceSummary::GhCli,
            token_kind: None,
            expires_at: None,
        };
        let probe = FakeProbe {
            values: std::collections::HashMap::from([(
                "gh".to_owned(),
                "Token scopes: 'workflow'\n".to_owned(),
            )]),
        };

        let entry = check_gh_workflow_scope_for_auth(&probe, &summary, "gh").expect("entry");

        assert!(entry.ok);
    }

    #[test]
    fn path_shadow_check_flags_multiple_binaries() {
        let temp = tempfile::tempdir().expect("tempdir");
        let first_dir = temp.path().join("first");
        let second_dir = temp.path().join("second");
        std::fs::create_dir_all(&first_dir).expect("dir");
        std::fs::create_dir_all(&second_dir).expect("dir");
        let first = first_dir.join("shipyard");
        let second = second_dir.join("shipyard");
        let first_script = "#!/bin/sh\nprintf '%s\\n' 'shipyard 0.21.1'\n";
        let second_script = "#!/bin/sh\nprintf '%s\\n' 'shipyard 0.11.0'\n";
        #[cfg(unix)]
        {
            crate::test_support::write_executable_script(&first, first_script);
            crate::test_support::write_executable_script(&second, second_script);
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&first, first_script).expect("write");
            std::fs::write(&second, second_script).expect("write");
        }

        let entry = check_shipyard_path_shadows_with(
            &std::env::join_paths([&first_dir, &second_dir])
                .expect("path")
                .to_string_lossy(),
            "v0.1.0",
            |binary| Some(binary.display().to_string()),
        );

        assert!(!entry.ok);
        let detail = entry.detail.expect("detail");
        assert!(detail.contains(first.to_str().expect("first")));
        assert!(detail.contains(second.to_str().expect("second")));
        assert!(detail.contains("shadowed by"));
    }

    #[test]
    fn macos_gatekeeper_check_skips_when_disabled() {
        let temp = tempfile::tempdir().expect("tempdir");
        let binary = temp.path().join("shipyard");
        std::fs::write(&binary, "stub").expect("binary");

        assert!(
            check_macos_gatekeeper_health_with(false, &binary, |_, _| {
                panic!("disabled check must not shell out")
            })
            .is_none()
        );
    }

    #[test]
    fn macos_gatekeeper_check_reports_green() {
        let temp = tempfile::tempdir().expect("tempdir");
        let binary = temp.path().join("shipyard");
        std::fs::write(&binary, "stub").expect("binary");

        let entry = check_macos_gatekeeper_health_with(true, &binary, |_, _| {
            Some(DoctorCommandOutput {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            })
        })
        .expect("entry");

        assert!(entry.ok);
        assert_eq!(entry.version.as_deref(), Some("codesign + xattr healthy"));
    }

    #[test]
    fn release_identity_reports_the_resolved_active_binary() {
        use super::release_identity_entry;
        use crate::release_identity::ReleaseIdentity;
        let dir = tempfile::tempdir().expect("dir");
        let generation = dir.path().join("generation-shipyard");
        std::fs::write(&generation, b"x").expect("binary");
        let active = dir.path().join("shipyard");
        std::os::unix::fs::symlink(&generation, &active).expect("link");
        let resolved = std::fs::canonicalize(&generation).expect("resolved");

        let mut checked = None;
        let entry = release_identity_entry(&active, |path| {
            checked = Some(path.to_path_buf());
            ReleaseIdentity::Release
        })
        .expect("entry");
        assert!(entry.ok);
        assert_eq!(checked.as_deref(), Some(resolved.as_path()));

        let entry = release_identity_entry(&active, |_| {
            ReleaseIdentity::NotRelease(
                "code failed to satisfy specified code requirement(s)".to_owned(),
            )
        })
        .expect("entry");
        assert!(!entry.ok);
        assert_eq!(
            entry.version.as_deref(),
            Some("not the Developer ID release")
        );
        let detail = entry.detail.expect("detail");
        assert!(detail.contains("team 95CX6P84C4"), "{detail}");
        assert!(detail.contains("shipyard runner fleet-update"), "{detail}");

        let entry =
            release_identity_entry(&active, |_| ReleaseIdentity::Unchecked("gone".to_owned()))
                .expect("entry");
        assert!(!entry.ok);

        assert!(
            release_identity_entry(&dir.path().join("absent"), |_| ReleaseIdentity::Release)
                .is_none()
        );
    }

    #[test]
    fn macos_gatekeeper_check_surfaces_quarantine_and_codesign_without_spctl() {
        let temp = tempfile::tempdir().expect("tempdir");
        let binary = temp.path().join("shipyard");
        std::fs::write(&binary, "stub").expect("binary");

        let entry = check_macos_gatekeeper_health_with(true, &binary, |command, _| match command {
            "xattr" => Some(DoctorCommandOutput {
                success: true,
                stdout: "com.apple.quarantine\n".to_owned(),
                stderr: String::new(),
            }),
            "spctl" => panic!("spctl --assess false-positives on bare CLI binaries"),
            "codesign" => Some(DoctorCommandOutput {
                success: false,
                stdout: String::new(),
                stderr: "code object is not signed at all".to_owned(),
            }),
            _ => None,
        })
        .expect("entry");

        assert!(!entry.ok);
        assert_eq!(
            entry.version.as_deref(),
            Some("macOS signing integrity issue")
        );
        let detail = entry.detail.expect("detail");
        assert!(detail.contains("quarantine"));
        assert!(!detail.contains("spctl"));
        assert!(detail.contains("codesign --verify failed"));
    }

    #[test]
    fn macos_gatekeeper_check_tolerates_missing_probe_tools() {
        let temp = tempfile::tempdir().expect("tempdir");
        let binary = temp.path().join("shipyard");
        std::fs::write(&binary, "stub").expect("binary");

        let entry = check_macos_gatekeeper_health_with(true, &binary, |_, _| None).expect("entry");

        assert!(entry.ok);
    }

    #[test]
    fn release_bot_token_check_reports_configured_or_missing() {
        let configured = check_release_bot_token_with(Some("owner/repo"), |_| {
            Some(vec!["RELEASE_BOT_TOKEN".to_owned(), "OTHER".to_owned()])
        })
        .expect("entry");
        assert!(configured.ok);
        assert_eq!(configured.version.as_deref(), Some("configured"));

        let missing =
            check_release_bot_token_with(Some("owner/repo"), |_| Some(vec![])).expect("entry");
        assert!(!missing.ok);
        assert_eq!(missing.version.as_deref(), Some("missing"));
        assert!(
            missing
                .detail
                .as_deref()
                .expect("detail")
                .contains("RELEASE_BOT_TOKEN")
        );
    }

    #[test]
    fn tag_drift_reports_zero_advisory_and_threshold_crossing() {
        let up_to_date = check_tag_drift_with(Path::new("."), 3, |args, _| {
            if args[0] == "describe" {
                Some("v0.8.0".to_owned())
            } else {
                Some("0".to_owned())
            }
        })
        .expect("entry");
        assert!(up_to_date.ok);
        assert!(
            up_to_date
                .version
                .as_deref()
                .expect("version")
                .contains("up-to-date")
        );

        let advisory = check_tag_drift_with(Path::new("."), 3, |args, _| {
            if args[0] == "describe" {
                Some("v0.8.0".to_owned())
            } else {
                Some("1".to_owned())
            }
        })
        .expect("entry");
        assert!(advisory.ok);
        assert!(
            advisory
                .version
                .as_deref()
                .expect("version")
                .contains("1 commit(s) ahead")
        );

        let drift = check_tag_drift_with(Path::new("."), 3, |args, _| {
            if args[0] == "describe" {
                Some("v0.8.0".to_owned())
            } else {
                Some("5".to_owned())
            }
        })
        .expect("entry");
        assert!(!drift.ok);
        assert!(
            drift
                .version
                .as_deref()
                .expect("version")
                .contains("5 commits ahead")
        );
    }

    #[test]
    fn parse_repo_slug_handles_https_and_ssh() {
        assert_eq!(
            parse_github_repo_slug("https://github.com/danielraffel/Shipyard.git"),
            Some("danielraffel/Shipyard".to_owned())
        );
        assert_eq!(
            parse_github_repo_slug("git@github.com:danielraffel/Shipyard.git"),
            Some("danielraffel/Shipyard".to_owned())
        );
        assert_eq!(parse_github_repo_slug("file:///tmp/repo"), None);
    }

    #[test]
    fn a_ghapp_wrapper_from_another_release_is_flagged_with_the_install_command() {
        let entry = super::ghapp_generation_entry("0.224.0", Some("0.217.0"));
        assert!(!entry.ok);
        let detail = entry.detail.expect("detail");
        assert!(
            detail.contains("shipyard runner fleet-update --to v0.224.0 --all-hosts --apply"),
            "{detail}"
        );
        assert!(super::ghapp_generation_entry("0.224.0", Some("0.224.0")).ok);
        assert!(!super::ghapp_generation_entry("0.224.0", None).ok);
    }

    #[test]
    fn a_daemon_watching_a_renamed_or_missing_repository_is_flagged() {
        use crate::repo_slug::SlugResolution;

        let status = serde_json::json!({
            "configured_repos": ["danielraffel/pulp", "generous-corp/pulp", "owner/gone", "owner/offline"],
        });
        let entry = super::daemon_watched_repos_entry(&status, |repo| match repo {
            "danielraffel/pulp" => SlugResolution::Renamed {
                to: "Generous-Corp/pulp".to_owned(),
            },
            "owner/gone" => SlugResolution::NotFound,
            "owner/offline" => SlugResolution::Unknown {
                reason: "timed out".to_owned(),
            },
            _ => SlugResolution::Canonical,
        })
        .expect("entry");
        assert!(!entry.ok);
        let detail = entry.detail.expect("detail");
        assert!(
            detail.contains("danielraffel/pulp is now Generous-Corp/pulp"),
            "{detail}"
        );
        assert!(detail.contains("owner/gone returns 404"), "{detail}");
        assert!(
            detail.contains("could not resolve owner/offline"),
            "{detail}"
        );

        // An unreadable probe alone is reported but does not fail the check.
        let offline = serde_json::json!({"configured_repos": ["owner/offline"]});
        let entry = super::daemon_watched_repos_entry(&offline, |_| SlugResolution::Unknown {
            reason: "timed out".to_owned(),
        })
        .expect("entry");
        assert!(entry.ok);

        let healthy = serde_json::json!({"configured_repos": ["generous-corp/pulp"]});
        let entry = super::daemon_watched_repos_entry(&healthy, |_| SlugResolution::Canonical)
            .expect("entry");
        assert!(entry.ok);
        assert_eq!(entry.detail, None);
        assert!(
            super::daemon_watched_repos_entry(&serde_json::json!({}), |_| {
                SlugResolution::Canonical
            })
            .is_none()
        );
    }

    #[test]
    fn daemon_version_drift_reports_match_skew_and_unknown() {
        let matched = check_daemon_version_drift_with(
            Some(&serde_json::json!({"shipyard_version": "0.1.0"})),
            "v0.1.0",
        )
        .expect("entry");
        assert!(matched.ok);
        assert_eq!(
            matched.version.as_deref(),
            Some("daemon v0.1.0 matches CLI")
        );

        let skew = check_daemon_version_drift_with(
            Some(&serde_json::json!({"shipyard_version": "0.0.9"})),
            "v0.1.0",
        )
        .expect("entry");
        assert!(!skew.ok);
        assert!(
            skew.version
                .as_deref()
                .expect("version")
                .contains("daemon: v0.0.9   cli: v0.1.0")
        );
        assert!(
            skew.detail
                .as_deref()
                .expect("detail")
                .contains("shipyard daemon refresh")
        );

        let unknown =
            check_daemon_version_drift_with(Some(&serde_json::json!({})), "v0.1.0").expect("entry");
        assert!(!unknown.ok);
        assert!(
            unknown
                .version
                .as_deref()
                .expect("version")
                .contains("daemon: <unknown>   cli: v0.1.0")
        );
        assert!(
            unknown
                .detail
                .as_deref()
                .expect("detail")
                .contains("shipyard daemon refresh")
        );
    }
}
