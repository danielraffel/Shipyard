//! GitHub Actions workflow discovery, dispatch planning, and `gh` helpers.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use toml::Table;

use crate::config::LoadedConfig;
use crate::gh::{GhAuthPolicy, GhClient, GhSupervision};
use crate::identity::RuntimeMode;

mod read_cache;
pub(crate) use read_cache::ReadCache;

const RUN_JSON_FIELDS: &str =
    "databaseId,status,conclusion,url,createdAt,updatedAt,workflowName,headBranch,headSha";
const JOB_ACTIVE_STATUSES: [&str; 2] = ["queued", "in_progress"];
/// Maximum page size the GitHub Actions runs API accepts. Paginated listers
/// request this many items per page and stop early on a short page.
const RUNS_API_PAGE_SIZE: u32 = 100;
const DEADLINE_GH_STDOUT_BYTES: usize = 4 * 1024 * 1024;
const DEADLINE_GH_STDERR_BYTES: usize = 64 * 1024;

/// Build the `gh api` path for a workflow-runs query.
///
/// Pure string assembly so the pagination helpers can be unit-tested without a
/// real `gh` on `PATH`. When `page` is `Some`, the path requests a full page
/// (`per_page=RUNS_API_PAGE_SIZE`) at that page number; when `None`, it
/// requests `per_page=limit` for the single-shot listers.
fn runs_query_path(
    repository: &str,
    status: &str,
    branch: Option<&str>,
    limit: u32,
    page: Option<u32>,
) -> String {
    let mut path = match page {
        Some(page) => format!(
            "repos/{repository}/actions/runs?status={status}&per_page={RUNS_API_PAGE_SIZE}&page={page}"
        ),
        None => format!("repos/{repository}/actions/runs?status={status}&per_page={limit}"),
    };
    if let Some(branch) = branch.filter(|value| !value.is_empty()) {
        path.push_str("&branch=");
        path.push_str(&encode_branch(branch));
    }
    path
}

/// A workflow that can be launched with `workflow_dispatch`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WorkflowDefinition {
    /// Stable local key, derived from the workflow filename or an alias.
    pub key: String,
    /// GitHub workflow filename.
    pub file: String,
    /// Display name from the workflow file.
    pub name: String,
    /// Human-readable summary for CLI rendering.
    pub description: String,
    /// Whether the workflow declares a `workflow_dispatch` trigger.
    pub dispatchable: bool,
    /// Declared `workflow_dispatch` input names.
    pub inputs: Vec<String>,
    /// Required inputs that do not declare a default value.
    pub required_inputs: Vec<String>,
}

/// Resolved GitHub Actions dispatch settings.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CloudDispatchPlan {
    /// Workflow selected for dispatch.
    pub workflow: WorkflowDefinition,
    /// Optional configured repository override.
    pub repository: Option<String>,
    /// Git ref/branch to dispatch.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Resolved runner provider.
    pub provider: String,
    /// `workflow_dispatch` fields to send to GitHub.
    pub dispatch_fields: BTreeMap<String, String>,
    /// Where important plan values came from.
    pub sources: BTreeMap<String, String>,
}

/// CLI-supplied dispatch overrides layered on top of config/provider defaults.
#[derive(Clone, Copy, Debug, Default)]
pub struct CloudDispatchOverrides<'a> {
    /// Runner provider override, matching `shipyard cloud run --provider`.
    pub provider: Option<&'a str>,
    /// Generic runner selector override.
    pub runner_selector: Option<&'a str>,
    /// Linux runner selector override.
    pub linux_runner_selector: Option<&'a str>,
    /// Windows runner selector override.
    pub windows_runner_selector: Option<&'a str>,
    /// macOS runner selector override.
    pub macos_runner_selector: Option<&'a str>,
}

impl<'a> CloudDispatchOverrides<'a> {
    /// Build overrides that only carry the provider override.
    #[must_use]
    pub fn provider(provider: Option<&'a str>) -> Self {
        Self {
            provider,
            ..Self::default()
        }
    }

    fn platform_selectors(self) -> BTreeMap<&'static str, &'a str> {
        [
            ("linux-x64", self.linux_runner_selector),
            ("windows-x64", self.windows_runner_selector),
            ("macos-arm64", self.macos_runner_selector),
        ]
        .into_iter()
        .filter_map(|(platform, selector)| selector.map(|selector| (platform, selector)))
        .collect()
    }
}

/// Minimal GitHub Actions workflow run shape used by cloud commands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkflowRun {
    /// GitHub database ID for the run.
    pub database_id: u64,
    /// Current GitHub Actions status.
    pub status: String,
    /// Terminal conclusion, when present.
    pub conclusion: Option<String>,
    /// HTML URL, when returned by `gh`.
    pub url: Option<String>,
}

/// Minimal GitHub Actions job shape used by retargeting.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WorkflowJob {
    /// GitHub database ID for the job.
    pub database_id: u64,
    /// GitHub Actions job name.
    pub name: String,
}

/// Queued workflow run returned by the GitHub Actions API.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueuedRun {
    /// GitHub database ID for the run.
    pub database_id: u64,
    /// Workflow/run display name.
    pub name: String,
    /// Branch associated with the run.
    pub head_branch: String,
    /// Commit the run tested; empty when the answer carried none.
    pub head_sha: String,
    /// GitHub event that created the run (`pull_request`, `merge_group`, etc.).
    pub event: String,
    /// ISO-8601 creation timestamp.
    pub created_at: String,
    /// ISO-8601 execution-start timestamp, when GitHub reported one. Absent
    /// (`None`) while a run is still `queued`; set once the run begins
    /// `in_progress`.
    pub run_started_at: Option<String>,
    /// Workflow display name.
    pub workflow_name: String,
    /// HTML URL.
    pub url: Option<String>,
    /// Workflow path, e.g. `.github/workflows/ci.yml`.
    pub path: String,
    /// GitHub Actions status (`queued`, `in_progress`, `completed`, ...).
    pub status: String,
    /// Terminal conclusion when the run is completed.
    pub conclusion: Option<String>,
}

/// Metadata for a single workflow run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunMetadata {
    /// Workflow file path.
    pub path: String,
    /// Branch associated with the run.
    pub head_branch: String,
    /// Workflow/run display name.
    pub name: String,
    /// GitHub Actions status.
    pub status: String,
}

/// Error returned by GitHub Actions helper operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitHubError {
    message: String,
    before_spawn: bool,
    command_exited: bool,
}

impl GitHubError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            before_spawn: false,
            command_exited: false,
        }
    }

    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    fn before_spawn(mut self) -> Self {
        self.before_spawn = true;
        self
    }

    pub(crate) fn is_before_spawn(&self) -> bool {
        self.before_spawn
    }

    pub(crate) fn command_exited(&self) -> bool {
        self.command_exited
    }

    fn command_failed(args: &[String], status: Option<i32>, stderr: &[u8]) -> Self {
        let stderr = String::from_utf8_lossy(stderr).trim().to_owned();
        let code = status.map_or_else(|| "signal".to_owned(), |code| code.to_string());
        let mut error = Self::new(format!(
            "gh {} failed with status {code}: {stderr}",
            args.join(" ")
        ));
        error.command_exited = status.is_some();
        error
    }
}

impl Display for GitHubError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for GitHubError {}

/// Captured result of a bounded `gh` command, including non-zero GraphQL
/// responses whose stdout can still contain usable partial data.
pub(crate) struct GitHubCommandOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

struct CapturedCommandStream {
    bytes: Vec<u8>,
    truncated: bool,
}

fn read_command_capture(
    capture: &mut File,
    limit: Option<usize>,
) -> std::io::Result<CapturedCommandStream> {
    capture.seek(SeekFrom::Start(0))?;
    let mut bytes = limit.map_or_else(Vec::new, |limit| Vec::with_capacity(limit.min(8_192)));
    let captured_bytes = capture.metadata()?.len();
    let truncated = limit.is_some_and(|limit| captured_bytes > limit as u64);
    if let Some(limit) = limit {
        capture.take(limit as u64).read_to_end(&mut bytes)?;
    } else {
        capture.read_to_end(&mut bytes)?;
    }
    Ok(CapturedCommandStream { bytes, truncated })
}

fn capture_exceeds_limit(capture: &File, limit: usize) -> std::io::Result<bool> {
    Ok(capture.metadata()?.len() > limit as u64)
}

impl GitHubCommandOutput {
    pub(crate) fn success(&self) -> bool {
        self.status.success()
    }

    pub(crate) fn stdout(&self) -> &[u8] {
        &self.stdout
    }

    pub(crate) fn command_error(&self, args: &[String]) -> GitHubError {
        GitHubError::command_failed(args, self.status.code(), &self.stderr)
    }
}

/// Narrow pull-request facts the trigger-reachability classifier needs.
#[derive(Clone, Debug)]
pub struct PullRequestTriggerFacts {
    /// Pull request number.
    pub number: u64,
    /// Current base branch, after any retarget.
    pub base_ref: String,
    /// Current head SHA.
    pub head_sha: String,
    /// When the pull request was opened.
    pub created_at: Option<DateTime<Utc>>,
    /// Whether an App (rather than a human) authored it.
    pub author_is_app: bool,
}

/// One `base_ref_changed` timeline entry.
#[derive(Clone, Debug)]
pub struct BaseRefChange {
    /// When the retarget happened.
    pub at: DateTime<Utc>,
    /// The base the pull request was retargeted away from.
    pub from: Option<String>,
}

/// One workflow run observed on a head SHA.
///
/// Carries no `pull_requests[]` field on purpose — see
/// [`GitHubActions::workflow_runs_for_head_sha`].
#[derive(Clone, Debug)]
pub struct HeadShaRun {
    /// Run id.
    pub id: u64,
    /// Event that created it.
    pub event: String,
    /// `.github/workflows/…` path.
    pub path: String,
    /// `queued` / `in_progress` / `completed`.
    pub status: String,
    /// Conclusion once completed.
    pub conclusion: Option<String>,
    /// Creation time.
    pub created_at: DateTime<Utc>,
}

/// Shell-backed GitHub Actions client.
#[derive(Clone, Debug)]
pub struct GitHubActions {
    cwd: PathBuf,
    gh: Result<GhClient, String>,
    gh_binary_override: Option<PathBuf>,
    absolute_deadline: Option<Instant>,
    /// Explicit repository provenance for the authenticated `ghapp` wrapper.
    /// This is separate from the token-helper override: the wrapper itself
    /// needs `GH_REPO` even when the native `gh api` command has no `--repo`
    /// option.
    repo_override: Option<String>,
    /// Admission-only reuse of argv-determined reads (see `read_cache`).
    /// Shared across clones so every scoped copy of one client hits it.
    read_cache: Option<std::sync::Arc<ReadCache>>,
    bypass_pass_cache: bool,
    /// The steward pass this client counts its `gh` children for, and whose
    /// narrow read cache it consults ([`crate::gh_pass`]).
    pass: Option<std::sync::Arc<crate::gh_pass::GhPass>>,
    /// Reads this client may answer in process instead of spawning `gh`
    /// ([`crate::github_read`]). Writes never use it.
    inproc: Option<crate::github_read::InprocReads>,
    /// Route classified steward reads through the trusted native gh binary.
    native_reads: bool,
}

impl PartialEq for GitHubActions {
    fn eq(&self, other: &Self) -> bool {
        self.cwd == other.cwd
    }
}

impl Eq for GitHubActions {}

impl GitHubActions {
    /// Build a client that runs `gh` from `cwd`.
    #[must_use]
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self::from_cwd(RuntimeMode::Shipyard, cwd)
    }

    /// Build a client that runs `gh` from `cwd` using the requested runtime mode.
    #[must_use]
    pub fn from_cwd(mode: RuntimeMode, cwd: impl Into<PathBuf>) -> Self {
        let cwd = cwd.into();
        let gh = GhClient::from_cwd(mode, &cwd)
            .map_err(|error| format!("failed to load GitHub auth config for gh commands: {error}"));
        Self {
            cwd,
            gh,
            gh_binary_override: None,
            absolute_deadline: None,
            repo_override: None,
            read_cache: None,
            bypass_pass_cache: false,
            pass: None,
            inproc: None,
            native_reads: false,
        }
    }

    /// Build a client from an already loaded Shipyard config.
    #[must_use]
    pub fn from_loaded_config(cwd: impl Into<PathBuf>, config: &LoadedConfig) -> Self {
        let cwd = cwd.into();
        let gh = GhClient::from_loaded_config(config)
            .map_err(|error| format!("failed to load GitHub auth config for gh commands: {error}"));
        Self {
            cwd,
            gh,
            gh_binary_override: None,
            absolute_deadline: None,
            repo_override: None,
            read_cache: None,
            bypass_pass_cache: false,
            pass: None,
            inproc: None,
            native_reads: false,
        }
    }

    /// Count every `gh` child against `pass`, and let it answer the reads it
    /// may cache ([`crate::gh_pass::pass_cacheable`]).
    #[must_use]
    pub(crate) fn with_pass(mut self, pass: std::sync::Arc<crate::gh_pass::GhPass>) -> Self {
        self.pass = Some(pass);
        self
    }

    /// Override repository placeholders used by configured token helpers.
    #[must_use]
    pub(crate) fn with_repo_override(mut self, repo: &str) -> Self {
        self.repo_override = Some(repo.to_owned());
        self.gh = self.gh.and_then(|client| {
            client
                .with_repo_override(repo)
                .map_err(|error| format!("failed to scope GitHub auth to explicit repo: {error}"))
        });
        self
    }

    /// Run `gh_binary` in place of `gh`.
    ///
    /// # Panics
    ///
    /// When the client's auth config would run an executable outside the
    /// fixture directory that holds `gh_binary` (its token helper, or a
    /// configured `gh` or `git`). A client built with [`Self::new`] or
    /// [`Self::from_cwd`] reads the machine-global Shipyard config, so on a
    /// host whose `[github.auth]` runs a token helper the test would mint a
    /// real token through it and reach GitHub. Build the client with
    /// [`Self::hermetic_for_tests`], or from a config whose helpers are
    /// fixtures.
    #[cfg(all(test, unix))]
    pub(crate) fn with_gh_binary_for_tests(mut self, gh_binary: impl Into<PathBuf>) -> Self {
        let gh_binary = gh_binary.into();
        if let Ok(client) = &self.gh {
            crate::test_support::assert_fixture_executables(
                &gh_binary,
                &client.configured_executables(),
            );
        }
        self.gh_binary_override = Some(gh_binary);
        self
    }

    /// A client that runs only `gh_binary`: ambient auth, no token helper, and
    /// no machine-global config, whatever the host has configured.
    #[cfg(all(test, unix))]
    pub(crate) fn hermetic_for_tests(
        cwd: impl Into<PathBuf>,
        gh_binary: impl Into<PathBuf>,
    ) -> Self {
        let cwd = cwd.into();
        Self {
            gh: Ok(GhClient::ambient()),
            cwd,
            gh_binary_override: None,
            absolute_deadline: None,
            repo_override: None,
            read_cache: None,
            bypass_pass_cache: false,
            pass: None,
            inproc: None,
            native_reads: false,
        }
        .with_gh_binary_for_tests(gh_binary)
    }

    /// A hermetic client for a test that must not run `gh` at all: any call
    /// fails to start, because its `gh` is a path inside `cwd` that does not
    /// exist.
    #[cfg(test)]
    pub(crate) fn offline_for_tests(cwd: impl Into<PathBuf>) -> Self {
        let cwd = cwd.into();
        Self {
            gh_binary_override: Some(cwd.join(".shipyard-test-gh-is-not-provided")),
            cwd,
            gh: Ok(GhClient::ambient()),
            absolute_deadline: None,
            repo_override: None,
            read_cache: None,
            bypass_pass_cache: false,
            pass: None,
            inproc: None,
            native_reads: false,
        }
    }

    /// Answer the reads [`crate::github_read::argv::classify`] accepts in
    /// process through `reads`; every other command still runs `gh`.
    #[must_use]
    pub(crate) fn with_inproc_reads(
        mut self,
        reads: Option<crate::github_read::InprocReads>,
    ) -> Self {
        self.inproc = reads;
        self
    }

    /// Enable native gh for classified reads after pinning App auth once.
    /// A failed pin leaves the wrapper path active.
    #[must_use]
    pub(crate) fn with_native_reads(mut self) -> Self {
        self.native_reads = false;
        let Ok(mut client) = self.gh.clone() else {
            return self;
        };
        if client
            .pin_command_auth_with_timeout(&self.cwd, NATIVE_READ_AUTH_TIMEOUT)
            .is_ok()
        {
            self.gh = Ok(client);
            self.native_reads = true;
        }
        self
    }

    /// The in-process reader, when this client has one.
    pub(crate) fn inproc_reads(&self) -> Option<&crate::github_read::InprocReads> {
        self.inproc.as_ref()
    }

    /// Answer this client's cacheable GitHub reads from `cache` when it holds
    /// a fresh copy, and store the live answers it does make.
    #[must_use]
    pub(crate) fn with_read_cache(mut self, cache: Option<ReadCache>) -> Self {
        self.read_cache = cache.map(std::sync::Arc::new);
        self
    }

    /// Skip both read caches while keeping pass accounting and the deadline.
    #[must_use]
    pub(crate) fn without_read_caches(mut self) -> Self {
        self.read_cache = None;
        self.bypass_pass_cache = true;
        self
    }

    /// Use `client` for every command this client prepares, keeping its
    /// working directory, deadline, repository scope and read cache.
    #[must_use]
    pub(crate) fn with_gh_client(mut self, client: GhClient) -> Self {
        self.gh = Ok(client);
        self
    }

    pub(crate) fn with_absolute_deadline(mut self, deadline: Instant) -> Self {
        self.absolute_deadline = Some(
            self.absolute_deadline
                .map_or(deadline, |current| current.min(deadline)),
        );
        self
    }

    /// Stable, non-secret identity for the credential scope used by a repo.
    /// The steward uses this to keep one installation's rate-limit cooldown
    /// from suppressing another installation's observations.
    pub(crate) fn rate_limit_scope_key(&self, repo: &str) -> String {
        self.gh.as_ref().map_or_else(
            |_| format!("auth-unavailable:{repo}"),
            |client| client.rate_limit_scope_key(repo),
        )
    }

    /// Dispatch a workflow with optional repository and input fields.
    pub fn workflow_dispatch(
        &self,
        repository: Option<&str>,
        workflow_file: &str,
        ref_name: &str,
        fields: &BTreeMap<String, String>,
    ) -> Result<(), GitHubError> {
        let mut args = vec![
            "workflow".to_owned(),
            "run".to_owned(),
            workflow_file.to_owned(),
            "--ref".to_owned(),
            ref_name.to_owned(),
        ];
        if let Some(repository) = repository {
            args.extend(["--repo".to_owned(), repository.to_owned()]);
        }
        for (key, value) in fields {
            args.extend(["-f".to_owned(), format!("{key}={value}")]);
        }
        self.run_gh(&args).map(|_| ())
    }

    /// Check whether the `gh` CLI is authenticated.
    #[must_use]
    pub fn auth_status(&self) -> bool {
        let Ok(mut command) = self.prepare_gh_command(&[]) else {
            return false;
        };
        command.args(["auth", "status"]);
        command.output().is_ok_and(|output| output.status.success())
    }

    /// Poll for the most recent run created by a workflow dispatch.
    pub fn find_dispatched_run(
        &self,
        repository: Option<&str>,
        workflow_file: &str,
        ref_name: &str,
        timeout: Duration,
        poll_interval: Duration,
    ) -> Result<WorkflowRun, GitHubError> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(run) =
                self.latest_workflow_run_for_branch(repository, workflow_file, ref_name)?
            {
                return Ok(run);
            }
            std::thread::sleep(poll_interval);
        }
        Err(GitHubError::new(format!(
            "Workflow run for '{workflow_file}' on '{ref_name}' did not appear within {}s",
            timeout.as_secs()
        )))
    }

    /// Poll for a workflow run created after a known pre-dispatch baseline.
    pub fn find_dispatched_run_after(
        &self,
        repository: Option<&str>,
        workflow_file: &str,
        ref_name: &str,
        previous_database_id: Option<u64>,
        timeout: Duration,
        poll_interval: Duration,
    ) -> Result<WorkflowRun, GitHubError> {
        if previous_database_id.is_none() {
            return self.find_dispatched_run(
                repository,
                workflow_file,
                ref_name,
                timeout,
                poll_interval,
            );
        }

        let deadline = Instant::now() + timeout;
        let mut last_seen = previous_database_id;
        while Instant::now() < deadline {
            if let Some(run) =
                self.latest_workflow_run_for_branch(repository, workflow_file, ref_name)?
            {
                last_seen = Some(run.database_id);
                if workflow_run_is_newer(&run, previous_database_id) {
                    return Ok(run);
                }
            }
            std::thread::sleep(poll_interval);
        }
        Err(GitHubError::new(format!(
            "New workflow run for '{workflow_file}' on '{ref_name}' did not appear within {}s; baseline={previous_database_id:?} last_seen={last_seen:?}",
            timeout.as_secs()
        )))
    }

    /// Fetch the newest workflow run for `workflow_file` on `branch`.
    pub fn latest_workflow_run_for_branch(
        &self,
        repository: Option<&str>,
        workflow_file: &str,
        branch: &str,
    ) -> Result<Option<WorkflowRun>, GitHubError> {
        let mut args = vec![
            "run".to_owned(),
            "list".to_owned(),
            "--workflow".to_owned(),
            workflow_file.to_owned(),
            "--branch".to_owned(),
            branch.to_owned(),
            "--limit".to_owned(),
            "1".to_owned(),
            "--json".to_owned(),
            RUN_JSON_FIELDS.to_owned(),
        ];
        if let Some(repository) = repository {
            args.extend(["--repo".to_owned(), repository.to_owned()]);
        }
        let stdout = self.run_gh(&args)?;
        parse_first_workflow_run(&stdout)
    }

    /// Facts about one pull request needed to decide whether its required
    /// contexts were ever *requested*.
    ///
    /// One call. Deliberately narrow: base ref, head SHA, creation time.
    pub fn pull_request_trigger_facts(
        &self,
        repository: &str,
        number: u64,
    ) -> Result<PullRequestTriggerFacts, GitHubError> {
        let raw = self.run_gh(&[
            "api".to_owned(),
            format!("repos/{repository}/pulls/{number}"),
        ])?;
        let value: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|error| GitHubError::new(format!("pull request JSON malformed: {error}")))?;
        Ok(PullRequestTriggerFacts {
            number,
            base_ref: value
                .pointer("/base/ref")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            head_sha: value
                .pointer("/head/sha")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            created_at: value
                .get("created_at")
                .and_then(serde_json::Value::as_str)
                .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
                .map(|at| at.with_timezone(&Utc)),
            author_is_app: value
                .pointer("/user/type")
                .and_then(serde_json::Value::as_str)
                == Some("Bot"),
        })
    }

    /// Every workflow run on one head SHA, repository-wide.
    ///
    /// **Keyed on `head_sha` and nothing else.** A run's `pull_requests[]`
    /// association is not usable evidence: the one genuine `pull_request` run
    /// on the pull request that motivated this code came back with
    /// `pull_requests: []`, so a detector filtering on that array reports *no
    /// run* for a pull request whose run exists. One call answers the
    /// question for every required context at once.
    pub fn workflow_runs_for_head_sha(
        &self,
        repository: &str,
        head_sha: &str,
    ) -> Result<Vec<HeadShaRun>, GitHubError> {
        let raw = self.run_gh(&[
            "api".to_owned(),
            format!("repos/{repository}/actions/runs?head_sha={head_sha}&per_page=50"),
        ])?;
        let value: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|error| GitHubError::new(format!("runs JSON malformed: {error}")))?;
        Ok(value
            .get("workflow_runs")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(HeadShaRun {
                            id: item.get("id")?.as_u64()?,
                            event: item.get("event")?.as_str()?.to_owned(),
                            path: item.get("path")?.as_str()?.to_owned(),
                            status: item
                                .get("status")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            conclusion: item
                                .get("conclusion")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned),
                            created_at: item
                                .get("created_at")
                                .and_then(serde_json::Value::as_str)
                                .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
                                .map_or_else(Utc::now, |at| at.with_timezone(&Utc)),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// The pass this client counts against, if any ([`Self::with_pass`]).
    pub(crate) fn gh_pass(&self) -> Option<&crate::gh_pass::GhPass> {
        self.pass.as_deref()
    }

    /// Whether this client reads through a read cache ([`Self::with_read_cache`]).
    #[cfg(test)]
    pub(crate) const fn has_read_cache(&self) -> bool {
        self.read_cache.is_some()
    }

    /// The most recent `base_ref_changed` event on a pull request's timeline.
    ///
    /// The conditional third call: spent only when the first two already say
    /// "the base is admitted now and no pull-request run exists on the head",
    /// which is the only shape a retarget can explain.
    pub fn pull_request_base_changes(
        &self,
        repository: &str,
        number: u64,
    ) -> Result<Option<BaseRefChange>, GitHubError> {
        let raw = self.run_gh(&[
            "api".to_owned(),
            format!("repos/{repository}/issues/{number}/timeline?per_page=100"),
        ])?;
        let value: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|error| GitHubError::new(format!("timeline JSON malformed: {error}")))?;
        let Some(items) = value.as_array() else {
            return Ok(None);
        };
        Ok(items
            .iter()
            .filter(|item| {
                item.get("event").and_then(serde_json::Value::as_str) == Some("base_ref_changed")
            })
            .filter_map(|item| {
                let at = item
                    .get("created_at")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|text| DateTime::parse_from_rfc3339(text).ok())?
                    .with_timezone(&Utc);
                let from = item
                    .pointer("/base_ref/from")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                Some(BaseRefChange { at, from })
            })
            .max_by_key(|change| change.at))
    }

    /// Fetch the status of one workflow run.
    pub fn workflow_run_status(
        &self,
        repository: Option<&str>,
        run_id: u64,
    ) -> Result<WorkflowRun, GitHubError> {
        let mut args = vec![
            "run".to_owned(),
            "view".to_owned(),
            run_id.to_string(),
            "--json".to_owned(),
            RUN_JSON_FIELDS.to_owned(),
        ];
        if let Some(repository) = repository {
            args.extend(["--repo".to_owned(), repository.to_owned()]);
        }
        let stdout = self.run_gh(&args)?;
        parse_workflow_run(&stdout)
    }

    /// Return active jobs in a run whose names contain `target`.
    pub fn matching_jobs(
        &self,
        repository: &str,
        run_id: u64,
        target: &str,
    ) -> Result<Vec<WorkflowJob>, GitHubError> {
        let args = vec![
            "run".to_owned(),
            "view".to_owned(),
            run_id.to_string(),
            "--repo".to_owned(),
            repository.to_owned(),
            "--json".to_owned(),
            "jobs".to_owned(),
        ];
        let stdout = self.run_gh(&args)?;
        parse_matching_jobs(&stdout, target)
    }

    /// Return every active job in a run.
    pub fn active_jobs(
        &self,
        repository: &str,
        run_id: u64,
    ) -> Result<Vec<WorkflowJob>, GitHubError> {
        let args = vec![
            "run".to_owned(),
            "view".to_owned(),
            run_id.to_string(),
            "--repo".to_owned(),
            repository.to_owned(),
            "--json".to_owned(),
            "jobs".to_owned(),
        ];
        let stdout = self.run_gh(&args)?;
        parse_active_jobs(&stdout)
    }

    /// Read the jobs for one workflow run, retaining the fields used by the
    /// steward's bounded CI-health probes.
    pub(crate) fn workflow_run_jobs_raw(
        &self,
        repository: &str,
        run_id: u64,
    ) -> Result<Value, GitHubError> {
        const PAGE_SIZE: usize = 100;
        const MAX_PAGES: usize = 10;
        let mut jobs = Vec::new();
        for page in 1..=MAX_PAGES {
            let query = if page == 1 {
                format!("repos/{repository}/actions/runs/{run_id}/jobs?per_page={PAGE_SIZE}")
            } else {
                format!(
                    "repos/{repository}/actions/runs/{run_id}/jobs?per_page={PAGE_SIZE}&page={page}"
                )
            };
            let stdout = self.run_gh(&["api".to_owned(), query])?;
            let value: Value = serde_json::from_str(&stdout).map_err(|error| {
                GitHubError::new(format!("workflow jobs JSON malformed: {error}"))
            })?;
            let page_jobs = value
                .get("jobs")
                .and_then(Value::as_array)
                .ok_or_else(|| GitHubError::new("workflow jobs JSON missing jobs array"))?;
            let count = page_jobs.len();
            jobs.extend(page_jobs.iter().cloned());
            if count < PAGE_SIZE {
                return Ok(serde_json::json!({"jobs": jobs}));
            }
        }
        Err(GitHubError::new("workflow jobs exceeded 10 pages"))
    }

    /// Read annotations for one failed check run.
    pub(crate) fn check_run_annotations_raw(
        &self,
        repository: &str,
        check_run_id: u64,
    ) -> Result<Value, GitHubError> {
        const PAGE_SIZE: usize = 30;
        const MAX_PAGES: usize = 10;
        let mut annotations = Vec::new();
        for page in 1..=MAX_PAGES {
            let query = if page == 1 {
                format!(
                    "repos/{repository}/check-runs/{check_run_id}/annotations?per_page={PAGE_SIZE}"
                )
            } else {
                format!(
                    "repos/{repository}/check-runs/{check_run_id}/annotations?per_page={PAGE_SIZE}&page={page}"
                )
            };
            let stdout = self.run_gh(&["api".to_owned(), query])?;
            let value: Value = serde_json::from_str(&stdout).map_err(|error| {
                GitHubError::new(format!("annotations JSON malformed: {error}"))
            })?;
            let page_annotations = value
                .as_array()
                .ok_or_else(|| GitHubError::new("annotations JSON is not an array"))?;
            let count = page_annotations.len();
            annotations.extend(page_annotations.iter().cloned());
            if count < PAGE_SIZE {
                return Ok(Value::Array(annotations));
            }
        }
        Err(GitHubError::new("annotations exceeded 10 pages"))
    }

    fn runners_raw_paginated(&self, path: &str) -> Result<Value, GitHubError> {
        const PAGE_SIZE: usize = 100;
        const MAX_PAGES: usize = 10;
        let mut runners = Vec::new();
        for page in 1..=MAX_PAGES {
            let query = if page == 1 {
                format!("{path}?per_page={PAGE_SIZE}")
            } else {
                format!("{path}?per_page={PAGE_SIZE}&page={page}")
            };
            let stdout = self.run_gh(&["api".to_owned(), query])?;
            let value: Value = serde_json::from_str(&stdout)
                .map_err(|error| GitHubError::new(format!("runners JSON malformed: {error}")))?;
            let page_runners = value
                .get("runners")
                .and_then(Value::as_array)
                .ok_or_else(|| GitHubError::new("runners JSON missing runners array"))?;
            let count = page_runners.len();
            runners.extend(page_runners.iter().cloned());
            if count < PAGE_SIZE {
                return Ok(serde_json::json!({"runners": runners}));
            }
        }
        Err(GitHubError::new("runners inventory exceeded 10 pages"))
    }

    /// Read the repository's visible self-hosted runner inventory.
    pub(crate) fn repository_runners_raw(&self, repository: &str) -> Result<Value, GitHubError> {
        self.runners_raw_paginated(&format!("repos/{repository}/actions/runners"))
    }

    /// Return the GitHub account type that owns a repository (`User` or
    /// `Organization`). This is used when an organization-scoped runner read
    /// returns 404: only a confirmed personal repository may safely fall back
    /// to repository-only inventory.
    pub(crate) fn repository_owner_type(&self, repository: &str) -> Result<String, GitHubError> {
        let stdout = self.run_gh(&["api".to_owned(), format!("repos/{repository}")])?;
        let value: Value = serde_json::from_str(&stdout)
            .map_err(|error| GitHubError::new(format!("repository JSON malformed: {error}")))?;
        value
            .pointer("/owner/type")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .ok_or_else(|| GitHubError::new("repository JSON missing owner type"))
    }

    /// Read an organization's visible self-hosted runner inventory.
    pub(crate) fn organization_runners_raw(
        &self,
        organization: &str,
    ) -> Result<Value, GitHubError> {
        self.runners_raw_paginated(&format!("orgs/{organization}/actions/runners"))
    }

    /// Cancel a single workflow job.
    pub fn cancel_workflow_job(&self, repository: &str, job_id: u64) -> Result<(), GitHubError> {
        let args = vec![
            "api".to_owned(),
            "-X".to_owned(),
            "POST".to_owned(),
            format!("repos/{repository}/actions/jobs/{job_id}/cancel"),
        ];
        self.run_gh(&args).map(|_| ())
    }

    /// Cancel a whole workflow run.
    pub fn cancel_workflow_run(&self, repository: &str, run_id: u64) -> Result<(), GitHubError> {
        let args = vec![
            "api".to_owned(),
            "-X".to_owned(),
            "POST".to_owned(),
            format!("repos/{repository}/actions/runs/{run_id}/cancel"),
        ];
        self.run_gh(&args).map(|_| ())
    }

    /// Force-cancel an exact workflow run after normal cancellation failed to terminalize it.
    pub fn force_cancel_workflow_run(
        &self,
        repository: &str,
        run_id: u64,
    ) -> Result<(), GitHubError> {
        let args = vec![
            "api".to_owned(),
            "-X".to_owned(),
            "POST".to_owned(),
            format!("repos/{repository}/actions/runs/{run_id}/force-cancel"),
        ];
        self.run_gh(&args).map(|_| ())
    }

    /// Re-trigger only the failed jobs in a workflow run. Used by the runner
    /// kill recovery path to immediately re-queue a PR whose Worker we just
    /// terminated.
    pub fn rerun_failed_jobs(&self, repository: &str, run_id: u64) -> Result<(), GitHubError> {
        let args = vec![
            "api".to_owned(),
            "-X".to_owned(),
            "POST".to_owned(),
            format!("repos/{repository}/actions/runs/{run_id}/rerun-failed-jobs"),
        ];
        self.run_gh(&args).map(|_| ())
    }

    /// Re-run one job of a workflow run, and the jobs that depend on it
    /// (`POST /actions/jobs/{job_id}/rerun`). Other failed jobs of the run
    /// are left as they are.
    pub fn rerun_job(&self, repository: &str, job_id: u64) -> Result<(), GitHubError> {
        let args = vec![
            "api".to_owned(),
            "-X".to_owned(),
            "POST".to_owned(),
            format!("repos/{repository}/actions/jobs/{job_id}/rerun"),
        ];
        self.run_gh(&args).map(|_| ())
    }

    /// Fetch raw status + conclusion for a workflow run as `(status,
    /// conclusion)`. Both fields are returned as raw strings, e.g.
    /// `("completed", "failure")` or `("in_progress", "")`. Used by the runner
    /// kill recovery path to wait for GitHub to recognise that a killed worker
    /// has cleared.
    pub fn run_status_conclusion(
        &self,
        repository: &str,
        run_id: u64,
    ) -> Result<(String, String), GitHubError> {
        let args = vec![
            "api".to_owned(),
            format!("repos/{repository}/actions/runs/{run_id}"),
        ];
        let stdout = self.run_gh(&args)?;
        let value: Value = serde_json::from_str(&stdout)
            .map_err(|error| GitHubError::new(format!("failed to parse run JSON: {error}")))?;
        let status = value
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let conclusion = value
            .get("conclusion")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        Ok((status, conclusion))
    }

    /// List queued workflow runs for a repository.
    pub fn list_queued_runs(
        &self,
        repository: &str,
        limit: u32,
    ) -> Result<Vec<QueuedRun>, GitHubError> {
        let args = vec![
            "api".to_owned(),
            runs_query_path(repository, "queued", None, limit, None),
        ];
        let stdout = self.run_gh(&args)?;
        parse_queued_runs(&stdout)
    }

    /// Like `list_queued_runs` but paginates up to `max_pages`
    /// (`per_page=RUNS_API_PAGE_SIZE` each) so callers can cover busy repos
    /// with more than one page of queued runs. Stops early on a short page.
    pub fn list_queued_runs_paginated(
        &self,
        repository: &str,
        max_pages: u32,
    ) -> Result<Vec<QueuedRun>, GitHubError> {
        self.list_runs_with_status_paginated(repository, "queued", None, max_pages)
    }

    /// List workflow runs filtered by status (and optional branch).
    pub fn list_runs_with_status(
        &self,
        repository: &str,
        status: &str,
        branch: Option<&str>,
        limit: u32,
    ) -> Result<Vec<QueuedRun>, GitHubError> {
        let args = vec![
            "api".to_owned(),
            runs_query_path(repository, status, branch, limit, None),
        ];
        let stdout = self.run_gh(&args)?;
        parse_queued_runs(&stdout)
    }

    /// Like `list_runs_with_status` but paginates up to `max_pages`
    /// (`per_page=RUNS_API_PAGE_SIZE` each). Stops early on a short page — a
    /// page with fewer than a full `RUNS_API_PAGE_SIZE` items is the last one.
    pub fn list_runs_with_status_paginated(
        &self,
        repository: &str,
        status: &str,
        branch: Option<&str>,
        max_pages: u32,
    ) -> Result<Vec<QueuedRun>, GitHubError> {
        let mut out = Vec::new();
        for page in 1..=max_pages.max(1) {
            let args = vec![
                "api".to_owned(),
                runs_query_path(repository, status, branch, RUNS_API_PAGE_SIZE, Some(page)),
            ];
            let stdout = self.run_gh(&args)?;
            let page_runs = parse_queued_runs(&stdout)?;
            let count = page_runs.len();
            out.extend(page_runs);
            if count < RUNS_API_PAGE_SIZE as usize {
                break;
            }
        }
        Ok(out)
    }

    /// Re-arm the failed jobs of a workflow run (`gh run rerun --failed`).
    pub fn rerun_failed_run(&self, repository: &str, run_id: u64) -> Result<(), GitHubError> {
        let args = vec![
            "run".to_owned(),
            "rerun".to_owned(),
            run_id.to_string(),
            "--failed".to_owned(),
            "--repo".to_owned(),
            repository.to_owned(),
        ];
        self.run_gh(&args).map(|_| ())
    }

    /// Fetch metadata for a workflow run.
    pub fn run_metadata(&self, repository: &str, run_id: u64) -> Result<RunMetadata, GitHubError> {
        let args = vec![
            "api".to_owned(),
            format!("repos/{repository}/actions/runs/{run_id}"),
        ];
        let stdout = self.run_gh(&args)?;
        parse_run_metadata(&stdout)
    }

    /// The commit a branch of `repository` points at now.
    pub fn branch_head_sha(&self, repository: &str, branch: &str) -> Result<String, GitHubError> {
        let stdout = self.run_gh(&[
            "api".to_owned(),
            format!("repos/{repository}/git/ref/heads/{branch}"),
        ])?;
        serde_json::from_str::<Value>(&stdout)
            .ok()
            .and_then(|value| {
                value
                    .pointer("/object/sha")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .ok_or_else(|| GitHubError::new(format!("no head commit for branch {branch}")))
    }

    /// Fetch a PR's head ref from GitHub.
    pub fn pr_head_ref(&self, repository: &str, pr: u64) -> Result<Option<String>, GitHubError> {
        let args = vec![
            "pr".to_owned(),
            "view".to_owned(),
            pr.to_string(),
            "--repo".to_owned(),
            repository.to_owned(),
            "--json".to_owned(),
            "headRefName,number,state".to_owned(),
        ];
        let stdout = match self.run_gh(&args) {
            Ok(stdout) => stdout,
            Err(error) if crate::gh::is_graphql_rate_limited(error.message()) => {
                return self.pr_head_ref_rest(repository, pr);
            }
            Err(error) => return Err(error),
        };
        let value = serde_json::from_str::<Value>(&stdout).map_err(|error| {
            GitHubError::new(format!("failed to parse gh pr view JSON: {error}"))
        })?;
        Ok(value
            .get("headRefName")
            .and_then(Value::as_str)
            .filter(|head| !head.is_empty())
            .map(ToOwned::to_owned))
    }

    fn pr_head_ref_rest(&self, repository: &str, pr: u64) -> Result<Option<String>, GitHubError> {
        let args = vec!["api".to_owned(), format!("repos/{repository}/pulls/{pr}")];
        let stdout = self.run_gh(&args).map_err(|error| {
            GitHubError::new(format!(
                "gh pr view hit GraphQL rate limit, then REST PR lookup failed: {error}"
            ))
        })?;
        let value = serde_json::from_str::<Value>(&stdout)
            .map_err(|error| GitHubError::new(format!("failed to parse REST PR JSON: {error}")))?;
        Ok(value
            .get("head")
            .and_then(|head| head.get("ref"))
            .and_then(Value::as_str)
            .filter(|head| !head.is_empty())
            .map(ToOwned::to_owned))
    }

    pub(crate) fn run_gh(&self, args: &[String]) -> Result<String, GitHubError> {
        self.run_gh_with_env(args, &[])
    }

    /// Run a queue-mutating `gh` command as Shipyard's own exact-head path.
    ///
    /// Marks it ([`crate::queue_arm_gate::mark_internal_queue_mutation`]) so
    /// the `ghapp` queue guards, reached when `gh` resolves to that wrapper,
    /// recognise this one call rather than re-judging it.
    pub(crate) fn run_gh_internal_queue_mutation(
        &self,
        args: &[String],
    ) -> Result<String, GitHubError> {
        self.run_gh_gated(args, &[], true)
    }

    fn run_gh_with_env(
        &self,
        args: &[String],
        env: &[(&str, &str)],
    ) -> Result<String, GitHubError> {
        self.run_gh_gated(args, env, false)
    }

    /// Every `gh` call this client makes passes here or through
    /// [`Self::run_gh_with_timeout_output_limits`], and a call that can arm,
    /// enqueue or merge first passes [`crate::queue_arm_gate::check`].
    fn run_gh_gated(
        &self,
        args: &[String],
        env: &[(&str, &str)],
        internal: bool,
    ) -> Result<String, GitHubError> {
        if internal {
            return self.run_gh_gated_uncached(args, env, internal);
        }
        if env.is_empty() {
            return self.cached_read(args, || {
                self.through_pass_cache(args, || self.run_gh_gated_uncached(args, env, internal))
            });
        }
        self.through_pass_cache(args, || self.run_gh_gated_uncached(args, env, internal))
    }

    /// Serve `args` from the admission read cache when it is cacheable and
    /// fresh; otherwise run `live` and remember a successful answer.
    fn cached_read(
        &self,
        args: &[String],
        live: impl FnOnce() -> Result<String, GitHubError>,
    ) -> Result<String, GitHubError> {
        let Some(cache) = self.read_cache.as_deref() else {
            return live();
        };
        if let Some(body) = cache.get(args) {
            return Ok(body);
        }
        let body = live()?;
        cache.put(args, &body);
        Ok(body)
    }

    /// Answer a read from the pass cache when it holds one, otherwise run
    /// `spawn` and keep a successful answer the pass may reuse.
    fn through_pass_cache(
        &self,
        args: &[String],
        spawn: impl FnOnce() -> Result<String, GitHubError>,
    ) -> Result<String, GitHubError> {
        let Some(pass) = self.pass.as_deref() else {
            return spawn();
        };
        if !self.bypass_pass_cache
            && let Some(hit) = pass.cached(args)
        {
            return Ok(hit);
        }
        let output = spawn();
        pass.observe_comment_read(args, &output);
        if !self.bypass_pass_cache
            && let Ok(stdout) = &output
        {
            pass.remember(args, stdout);
        }
        output
    }

    fn record_pass_call(&self, args: &[String], started: Instant) {
        if let Some(pass) = self.pass.as_deref() {
            if self.native_reads
                && crate::github_read::argv::classify(args, self.repo_override.as_deref()).is_some()
            {
                pass.record_native(args, started.elapsed());
            } else {
                pass.record(args, started.elapsed());
            }
        }
    }

    fn run_gh_gated_uncached(
        &self,
        args: &[String],
        env: &[(&str, &str)],
        internal: bool,
    ) -> Result<String, GitHubError> {
        if let Some(timeout) = self
            .remaining_deadline()
            .map_err(GitHubError::before_spawn)?
        {
            let output = self.run_gh_with_timeout_output_limits(
                args,
                timeout,
                Some((DEADLINE_GH_STDOUT_BYTES, DEADLINE_GH_STDERR_BYTES)),
                env,
                internal,
            )?;
            if !output.success() {
                return Err(output.command_error(args));
            }
            return Ok(String::from_utf8_lossy(output.stdout()).to_string());
        }
        let mut fallback_timeout = None;
        if let Some((result, remaining)) =
            self.try_inproc(args, INPROC_UNBOUNDED_READ_TIMEOUT, None, env, internal)
        {
            match result {
                Some(Ok(output)) => {
                    if !output.success() {
                        return Err(output.command_error(args));
                    }
                    return Ok(String::from_utf8_lossy(output.stdout()).to_string());
                }
                Some(Err(error)) => return Err(error),
                None => fallback_timeout = Some(remaining),
            }
        }
        if let Some(remaining) = fallback_timeout {
            if remaining < INPROC_FALLBACK_FLOOR {
                return Err(GitHubError::new(format!(
                    "gh {} timed out after {}ms",
                    args.join(" "),
                    INPROC_UNBOUNDED_READ_TIMEOUT.as_millis()
                )));
            }
            // An in-process attempt spent part of the budget before handing
            // the read back; `gh` gets the rest, bounded like any timed read.
            let output = self.run_gh_with_timeout_output_limits_via(
                args, remaining, None, env, internal, false,
            )?;
            if !output.success() {
                return Err(output.command_error(args));
            }
            return Ok(String::from_utf8_lossy(output.stdout()).to_string());
        }
        let mut command = self
            .prepare_gh_command(args)
            .map_err(GitHubError::before_spawn)?;
        gate_landing(&mut command, args, internal).map_err(GitHubError::before_spawn)?;
        apply_repo_environment(&mut command, env, self.repo_override.as_deref());
        let started = Instant::now();
        let output = command
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| {
                GitHubError::new(format!("failed to run gh {}: {error}", args.join(" ")))
                    .before_spawn()
            })
            .and_then(|child| {
                child.wait_with_output().map_err(|error| {
                    GitHubError::new(format!("failed waiting for gh {}: {error}", args.join(" ")))
                })
            });
        self.record_pass_call(args, started);
        self.record_transport(
            crate::gh_pass::GH,
            started,
            if output.is_ok() {
                crate::gh_pass::CallEnd::Answered
            } else {
                crate::gh_pass::CallEnd::Failed
            },
        );
        let output = output?;
        if !output.status.success() {
            return Err(GitHubError::command_failed(
                args,
                output.status.code(),
                &output.stderr,
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    pub(crate) fn run_gh_with_timeout(
        &self,
        args: &[String],
        timeout: Duration,
    ) -> Result<String, GitHubError> {
        self.through_pass_cache(args, || {
            let output = self.run_gh_with_timeout_output(args, timeout)?;
            if !output.success() {
                return Err(output.command_error(args));
            }
            Ok(String::from_utf8_lossy(output.stdout()).to_string())
        })
    }

    /// Like [`Self::run_gh_with_timeout`] with extra environment for the child,
    /// for example `GH_REPO` so a `ghapp` wrapper on `PATH` binds its
    /// installation to the repository when no checkout names it.
    pub(crate) fn run_gh_with_timeout_env(
        &self,
        args: &[String],
        timeout: Duration,
        env: &[(&str, &str)],
    ) -> Result<String, GitHubError> {
        let output = self.run_gh_with_timeout_output_limits(args, timeout, None, env, false)?;
        if !output.success() {
            return Err(output.command_error(args));
        }
        Ok(String::from_utf8_lossy(output.stdout()).to_string())
    }

    pub(crate) fn run_gh_with_timeout_output(
        &self,
        args: &[String],
        timeout: Duration,
    ) -> Result<GitHubCommandOutput, GitHubError> {
        self.run_gh_with_timeout_output_limits(args, timeout, None, &[], false)
    }

    /// Run `gh` and return its raw stdout bytes, refusing more than
    /// `max_stdout_bytes`. Never served from a cache or in process: it is for
    /// binary downloads such as a workflow artifact's zip.
    pub(crate) fn run_gh_bytes_bounded(
        &self,
        args: &[String],
        timeout: Duration,
        max_stdout_bytes: usize,
    ) -> Result<Vec<u8>, GitHubError> {
        let output = self.run_gh_with_timeout_output_limits_via(
            args,
            timeout,
            Some((max_stdout_bytes.max(1), 64 * 1024)),
            &[],
            false,
            false,
        )?;
        if !output.success() {
            return Err(output.command_error(args));
        }
        Ok(output.stdout)
    }

    pub(crate) fn run_gh_with_timeout_bounded(
        &self,
        args: &[String],
        timeout: Duration,
        max_stdout_bytes: usize,
        max_stderr_bytes: usize,
    ) -> Result<String, GitHubError> {
        if max_stdout_bytes == 0 || max_stderr_bytes == 0 {
            return Err(GitHubError::new(
                "bounded gh output limits must be positive".to_owned(),
            ));
        }
        self.cached_read(args, || {
            let output = self.run_gh_with_timeout_output_limits(
                args,
                timeout,
                Some((max_stdout_bytes, max_stderr_bytes)),
                &[],
                false,
            )?;
            if !output.success() {
                return Err(output.command_error(args));
            }
            Ok(String::from_utf8_lossy(output.stdout()).to_string())
        })
    }

    fn run_gh_with_timeout_output_limits(
        &self,
        args: &[String],
        timeout: Duration,
        output_limits: Option<(usize, usize)>,
        env: &[(&str, &str)],
        internal: bool,
    ) -> Result<GitHubCommandOutput, GitHubError> {
        self.run_gh_with_timeout_output_limits_via(
            args,
            timeout,
            output_limits,
            env,
            internal,
            true,
        )
    }

    fn run_gh_with_timeout_output_limits_via(
        &self,
        args: &[String],
        timeout: Duration,
        output_limits: Option<(usize, usize)>,
        env: &[(&str, &str)],
        internal: bool,
        allow_inproc: bool,
    ) -> Result<GitHubCommandOutput, GitHubError> {
        let mut timeout = timeout;
        if allow_inproc
            && let Some((result, remaining)) =
                self.try_inproc(args, timeout, output_limits, env, internal)
        {
            match result {
                Some(result) => return result,
                None if remaining < INPROC_FALLBACK_FLOOR => {
                    return Err(GitHubError::new(format!(
                        "gh {} timed out after {}ms",
                        args.join(" "),
                        timeout.as_millis()
                    )));
                }
                None => timeout = remaining,
            }
        }
        let started = Instant::now();
        let output =
            self.spawn_gh_with_timeout_output_limits(args, timeout, output_limits, env, internal);
        self.record_pass_call(args, started);
        let end = match &output {
            Ok(_) => crate::gh_pass::CallEnd::Answered,
            Err(error) if error.message().contains("timed out") => {
                crate::gh_pass::CallEnd::TimedOut
            }
            Err(_) => crate::gh_pass::CallEnd::Failed,
        };
        self.record_transport(crate::gh_pass::GH, started, end);
        output
    }

    fn record_transport(
        &self,
        transport: &'static str,
        started: Instant,
        end: crate::gh_pass::CallEnd,
    ) {
        if let Some(pass) = self.pass.as_deref() {
            pass.record_transport(transport, started.elapsed(), end);
        }
    }

    /// Try `args` in process. `None` when this client has no in-process
    /// reader or the command is not one it may answer (a write, an internal
    /// queue mutation, a call with extra environment, or a shape the
    /// classifier declines); the caller then runs `gh`. Otherwise the second
    /// element is the time left for `gh` if the first is `None` (the read was
    /// eligible but handed back), and the first is the answer.
    fn try_inproc(
        &self,
        args: &[String],
        timeout: Duration,
        output_limits: Option<(usize, usize)>,
        env: &[(&str, &str)],
        internal: bool,
    ) -> Option<(Option<Result<GitHubCommandOutput, GitHubError>>, Duration)> {
        use crate::github_read::{FailureKind, ReadOutcome};
        let reads = self.inproc.as_ref()?;
        // A landing request (`pr merge`, an arm or enqueue mutation, a bare
        // `api repos/O/R/pulls/N/merge`) keeps the guarded `gh` path even when
        // its shape reads like a GET.
        if internal || !env.is_empty() || crate::queue_arm_gate::is_landing_request(args) {
            return None;
        }
        let timeout = match self.remaining_deadline() {
            Ok(Some(remaining)) => timeout.min(remaining),
            Ok(None) => timeout,
            Err(error) => return Some((Some(Err(error)), Duration::ZERO)),
        };
        let started = Instant::now();
        let outcome = reads.try_read(
            args,
            self.repo_override.as_deref(),
            timeout,
            output_limits.map(|(stdout, _)| stdout),
        );
        let remaining = timeout.saturating_sub(started.elapsed());
        let (result, end, meta) = match outcome {
            ReadOutcome::Declined { reason: None } => return None,
            ReadOutcome::Declined {
                reason: Some(reason),
            } => {
                if let Some(pass) = self.pass.as_deref() {
                    pass.record_fallback("in-process read -> gh", &reason);
                }
                return Some((None, remaining));
            }
            ReadOutcome::Answered {
                success,
                stdout,
                stderr,
                meta,
            } => (
                Ok(GitHubCommandOutput {
                    status: synthetic_exit_status(i32::from(!success)),
                    stdout,
                    stderr: stderr.into_bytes(),
                }),
                crate::gh_pass::CallEnd::Answered,
                meta,
            ),
            ReadOutcome::Failed {
                kind: FailureKind::Transport,
                detail,
                meta,
            } => {
                // A transport this client cannot use (a proxy, a TLS
                // interception) may still let `gh` through: hand it back.
                if let Some(pass) = self.pass.as_deref() {
                    pass.record_inproc_cost(&meta);
                    pass.record_transport(
                        crate::gh_pass::INPROC,
                        started.elapsed(),
                        crate::gh_pass::CallEnd::Failed,
                    );
                    pass.record_fallback("in-process transport -> gh", &detail);
                }
                return Some((None, remaining));
            }
            ReadOutcome::Failed {
                kind: FailureKind::TimedOut,
                meta,
                ..
            } => (
                Err(GitHubError::new(format!(
                    "gh {} timed out after {}ms",
                    args.join(" "),
                    timeout.as_millis()
                ))),
                crate::gh_pass::CallEnd::TimedOut,
                meta,
            ),
            ReadOutcome::Failed {
                kind: FailureKind::TooLarge,
                meta,
                ..
            } => (
                Err(GitHubError::new(match output_limits {
                    Some((stdout, stderr)) => format!(
                        "gh {} exceeded bounded output capture (stdout limit {stdout} bytes, stderr limit {stderr} bytes)",
                        args.join(" ")
                    ),
                    None => format!(
                        "gh {} answer exceeded the in-process read limit",
                        args.join(" ")
                    ),
                })),
                crate::gh_pass::CallEnd::Failed,
                meta,
            ),
        };
        self.record_pass_call(args, started);
        if let Some(pass) = self.pass.as_deref() {
            pass.record_inproc_cost(&meta);
            pass.record_transport(crate::gh_pass::INPROC, started.elapsed(), end);
        }
        Some((Some(result), remaining))
    }

    #[allow(clippy::too_many_lines)] // Preparation, dispatch, and capture share one timeout budget.
    fn spawn_gh_with_timeout_output_limits(
        &self,
        args: &[String],
        timeout: Duration,
        output_limits: Option<(usize, usize)>,
        env: &[(&str, &str)],
        internal: bool,
    ) -> Result<GitHubCommandOutput, GitHubError> {
        let prepare = || {
            let timeout = self
                .remaining_deadline()?
                .map_or(timeout, |remaining| timeout.min(remaining));
            let started = Instant::now();
            let (deadline, execution_deadline) = gh_command_deadlines(started, timeout)?;
            let mut command = self.prepare_gh_command_with_timeout(args, timeout)?;
            gate_landing(&mut command, args, internal)?;
            if Instant::now() >= deadline {
                return Err(GitHubError::new(format!(
                    "gh {} timed out during credential preparation after {}ms",
                    args.join(" "),
                    timeout.as_millis()
                )));
            }
            let stdout_capture = tempfile::NamedTempFile::new().map_err(|error| {
                GitHubError::new(format!("failed to create gh stdout capture: {error}"))
            })?;
            let stderr_capture = tempfile::NamedTempFile::new().map_err(|error| {
                GitHubError::new(format!("failed to create gh stderr capture: {error}"))
            })?;
            apply_repo_environment(&mut command, env, self.repo_override.as_deref());
            command
                .args(args)
                // Regular-file capture cannot leave a Rust reader blocked when a
                // detached descendant inherits stdio. Each reopened writer has an
                // independent cursor; the retained handles below remain readable
                // on every timeout/error path without a helper thread to join.
                .stdout(std::process::Stdio::from(stdout_capture.reopen().map_err(
                    |error| GitHubError::new(format!("failed to open gh stdout capture: {error}")),
                )?))
                .stderr(std::process::Stdio::from(stderr_capture.reopen().map_err(
                    |error| GitHubError::new(format!("failed to open gh stderr capture: {error}")),
                )?));
            if Instant::now() >= deadline {
                return Err(GitHubError::new(format!(
                    "gh {} timed out preparing output capture after {}ms",
                    args.join(" "),
                    timeout.as_millis()
                )));
            }
            Ok((
                command,
                stdout_capture,
                stderr_capture,
                timeout,
                deadline,
                execution_deadline,
            ))
        };
        let (
            mut command,
            mut stdout_capture,
            mut stderr_capture,
            timeout,
            deadline,
            execution_deadline,
        ) = prepare().map_err(GitHubError::before_spawn)?;
        let mut process_tree =
            crate::process::ProcessTree::spawn(&mut command).map_err(|error| {
                let error =
                    GitHubError::new(format!("failed to run gh {}: {error}", args.join(" ")));
                // The Windows wrapper can fail after creating the child.
                #[cfg(unix)]
                let error = error.before_spawn();
                error
            })?;
        let stdout_limit = output_limits.map(|(stdout, _)| stdout);
        let stderr_limit = output_limits.map(|(_, stderr)| stderr);
        let mut terminal_error = None;
        let status = loop {
            if let Some((max_stdout, max_stderr)) = output_limits {
                let stdout_exceeded = capture_exceeds_limit(stdout_capture.as_file(), max_stdout)
                    .map_err(|error| {
                    GitHubError::new(format!("failed inspecting gh stdout capture: {error}"))
                })?;
                let stderr_exceeded = capture_exceeds_limit(stderr_capture.as_file(), max_stderr)
                    .map_err(|error| {
                    GitHubError::new(format!("failed inspecting gh stderr capture: {error}"))
                })?;
                if stdout_exceeded || stderr_exceeded {
                    terminal_error = Some(format!(
                        "gh {} exceeded bounded output capture (stdout limit {max_stdout} bytes, stderr limit {max_stderr} bytes)",
                        args.join(" ")
                    ));
                    break None;
                }
            }
            match process_tree.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < execution_deadline => {
                    let poll = if output_limits.is_some() { 10 } else { 50 };
                    std::thread::sleep(
                        Duration::from_millis(poll)
                            .min(execution_deadline.saturating_duration_since(Instant::now())),
                    );
                }
                Ok(None) => {
                    terminal_error = Some(format!(
                        "gh {} timed out after {}ms",
                        args.join(" "),
                        timeout.as_millis()
                    ));
                    break None;
                }
                Err(error) => {
                    terminal_error =
                        Some(format!("failed waiting for gh {}: {error}", args.join(" ")));
                    break None;
                }
            }
        };
        // Reap the complete supervised tree even after the direct child exits.
        // A process that escaped the tree may retain the regular file, but it
        // cannot block capture reads or retain a detached Rust reader thread.
        process_tree.terminate_until(deadline);
        let stdout = read_command_capture(stdout_capture.as_file_mut(), stdout_limit)
            .map_err(|error| GitHubError::new(format!("failed reading gh stdout: {error}")))?;
        let stderr = read_command_capture(stderr_capture.as_file_mut(), stderr_limit)
            .map_err(|error| GitHubError::new(format!("failed reading gh stderr: {error}")))?;
        if stdout.truncated || stderr.truncated {
            let (stdout_limit, stderr_limit) =
                output_limits.expect("truncation requires configured output limits");
            return Err(GitHubError::new(format!(
                "gh {} exceeded bounded output capture (stdout limit {stdout_limit} bytes, stderr limit {stderr_limit} bytes)",
                args.join(" ")
            )));
        }
        if let Some(error) = terminal_error {
            return Err(GitHubError::new(error));
        }
        Ok(GitHubCommandOutput {
            status: status.expect("successful wait has a process status"),
            stdout: stdout.bytes,
            stderr: stderr.bytes,
        })
    }

    fn remaining_deadline(&self) -> Result<Option<Duration>, GitHubError> {
        let Some(deadline) = self.absolute_deadline else {
            return Ok(None);
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(GitHubError::new(
                "gh command exceeded its absolute deadline".to_owned(),
            ));
        }
        Ok(Some(remaining))
    }

    fn prepare_gh_command(&self, args: &[String]) -> Result<std::process::Command, GitHubError> {
        let client = self
            .gh
            .as_ref()
            .map_err(|error| GitHubError::new(error.clone()))?;
        let routed = target_repo(args).and_then(|slug| client.routed_for_target(&slug));
        let selected = routed.as_ref().unwrap_or(client);
        if self.native_reads
            && crate::github_read::argv::classify(args, self.repo_override.as_deref()).is_some()
            && let Ok(command) =
                selected.prepare_privileged_command(&self.cwd, GhSupervision::Unsupervised)
        {
            return Ok(command);
        }
        selected
            .prepare_command(
                &self.cwd,
                self.gh_binary_override.as_deref(),
                GhSupervision::Unsupervised,
                GhAuthPolicy::Default,
            )
            .map_err(|error| GitHubError::new(format!("failed to prepare gh command: {error}")))
    }

    /// The `gh` command the bundled queue-arm guard runs under, with its token
    /// resolved for `repo`. The caller's working directory is not a source of
    /// that repository: the steward tick runs from a directory with no GitHub
    /// remote, where a `token_command` placeholder has nothing to resolve from.
    pub(crate) fn prepare_queue_guard_command(
        &self,
        repo: &str,
    ) -> Result<std::process::Command, String> {
        self.prepare_gh_command(&["api".to_owned(), format!("repos/{repo}")])
            .map_err(|error| format!("failed to prepare gh command: {error}"))
    }

    fn prepare_gh_command_with_timeout(
        &self,
        args: &[String],
        timeout: Duration,
    ) -> Result<std::process::Command, GitHubError> {
        let client = self
            .gh
            .as_ref()
            .map_err(|error| GitHubError::new(error.clone()))?;
        let routed = target_repo(args).and_then(|slug| client.routed_for_target(&slug));
        let selected = routed.as_ref().unwrap_or(client);
        if self.native_reads
            && crate::github_read::argv::classify(args, self.repo_override.as_deref()).is_some()
            && let Ok(command) = selected.prepare_privileged_command_with_auth_timeout(
                &self.cwd,
                GhSupervision::Unsupervised,
                timeout,
            )
        {
            return Ok(command);
        }
        selected
            .prepare_command_with_auth_timeout(
                &self.cwd,
                self.gh_binary_override.as_deref(),
                GhSupervision::Unsupervised,
                GhAuthPolicy::Default,
                timeout,
            )
            .map_err(|error| GitHubError::new(format!("failed to prepare gh command: {error}")))
    }
}

/// Longest an in-process read may take when its caller set no timeout (a
/// `gh` child in that position has none at all).
const INPROC_UNBOUNDED_READ_TIMEOUT: Duration = Duration::from_mins(1);
/// Bound on the one-time App auth pin that enables native reads, so a wedged
/// token helper falls back to the wrapper instead of stalling the pass.
const NATIVE_READ_AUTH_TIMEOUT: Duration = Duration::from_secs(5);

/// Less time than this left after an in-process read hands back is reported
/// as the timeout it is, rather than starting a `gh` child that cannot finish.
const INPROC_FALLBACK_FLOOR: Duration = Duration::from_secs(1);

/// The exit status `gh` would have reported: 0 or 1.
fn synthetic_exit_status(code: i32) -> std::process::ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        std::process::ExitStatus::from_raw(code << 8)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt as _;
        std::process::ExitStatus::from_raw(code.unsigned_abs())
    }
}

/// The one repository a `gh` command names: its `--repo`/`-R` value, or an
/// `api` endpoint under `repos/OWNER/REPO`. The App token is routed there, so a
/// client built in one checkout can still act on another repository when the
/// token covers only one. `None` for anything else (graphql, `orgs/...`).
const API_VALUE_FLAGS: &[&str] = &[
    "-X",
    "--method",
    "-H",
    "--header",
    "-f",
    "--raw-field",
    "-F",
    "--field",
    "-q",
    "--jq",
    "-t",
    "--template",
    "--input",
    "-p",
    "--preview",
    "--cache",
    "--hostname",
];

fn target_repo(args: &[String]) -> Option<String> {
    let mut found: Option<String> = None;
    let mut note = |slug: &str| -> bool {
        match &found {
            Some(existing) if !existing.eq_ignore_ascii_case(slug) => false,
            _ => {
                found = Some(slug.to_owned());
                true
            }
        }
    };
    let mut iter = args.iter();
    let is_api = args.first().is_some_and(|first| first == "api");
    let mut endpoint_seen = false;
    while let Some(arg) = iter.next() {
        let value = match arg.as_str() {
            "--repo" | "-R" => iter.next().map(String::as_str),
            other => other
                .strip_prefix("--repo=")
                .or_else(|| other.strip_prefix("-R").filter(|rest| !rest.is_empty())),
        };
        if let Some(value) = value {
            if !note(value) {
                return None;
            }
            continue;
        }
        if is_api && API_VALUE_FLAGS.contains(&arg.as_str()) {
            iter.next();
            continue;
        }
        if is_api && !endpoint_seen && arg != "api" && !arg.starts_with('-') {
            endpoint_seen = true;
            let path = arg.trim_start_matches('/');
            if let Some(rest) = path.strip_prefix("repos/") {
                let mut parts = rest.splitn(3, '/');
                if let (Some(owner), Some(name)) = (parts.next(), parts.next()) {
                    let name = name.split(['?', '#']).next().unwrap_or(name);
                    if !note(&format!("{owner}/{name}")) {
                        return None;
                    }
                }
            }
        }
    }
    found.filter(|slug| crate::gh::validate_repo_slug(slug).is_ok())
}

fn apply_repo_environment(
    command: &mut std::process::Command,
    env: &[(&str, &str)],
    repo: Option<&str>,
) {
    command.envs(env.iter().copied());
    if let Some(repo) = repo {
        command.env("GH_REPO", repo);
    }
}

/// [`crate::queue_arm_gate::check`] for one prepared `gh` command, which
/// then carries no queue authority unless it is one of Shipyard's own queue
/// mutations (`internal`), marked for this call alone.
fn gate_landing(
    command: &mut std::process::Command,
    args: &[String],
    internal: bool,
) -> Result<(), GitHubError> {
    crate::queue_arm_gate::strip_queue_authority(command);
    crate::queue_arm_gate::check(command, args, &crate::queue_arm_gate::process_caller())
        .map_err(GitHubError::new)?;
    if internal {
        crate::queue_arm_gate::mark_internal_queue_mutation(command).map_err(GitHubError::new)?;
    }
    Ok(())
}

fn gh_command_deadlines(
    started: Instant,
    timeout: Duration,
) -> Result<(Instant, Instant), GitHubError> {
    let deadline = started
        .checked_add(timeout)
        .ok_or_else(|| GitHubError::new("gh timeout exceeded Instant range".to_owned()))?;
    let execution = deadline
        .checked_sub(Duration::from_millis(500).min(timeout / 4))
        .expect("teardown budget does not exceed timeout");
    Ok((deadline, execution))
}

/// Discover workflow-dispatchable GitHub Actions workflows below `repo_root`.
#[must_use]
pub fn discover_workflows(repo_root: &Path) -> BTreeMap<String, WorkflowDefinition> {
    let workflow_dir = repo_root.join(".github").join("workflows");
    let mut paths = Vec::new();
    let Ok(entries) = fs::read_dir(workflow_dir) else {
        return BTreeMap::new();
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(extension) = path.extension().and_then(|value| value.to_str()) else {
            continue;
        };
        if matches!(extension, "yml" | "yaml") {
            paths.push(path);
        }
    }
    paths.sort();

    let mut discovered = BTreeMap::new();
    for path in paths {
        let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        let Some(filename) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        let contents = fs::read_to_string(&path).unwrap_or_default();
        let (dispatchable, inputs, required_inputs) = discover_workflow_dispatch(&contents);
        let key = stem.to_owned();
        let name = discover_workflow_name(&contents).unwrap_or_else(|| titleize(stem));
        let definition = WorkflowDefinition {
            key: key.clone(),
            file: filename.to_owned(),
            description: format!("{name} ({filename})"),
            name,
            dispatchable,
            inputs,
            required_inputs,
        };
        discovered.insert(key.clone(), definition.clone());
        if key == "ci" && !discovered.contains_key("build") {
            discovered.insert(
                "build".to_owned(),
                WorkflowDefinition {
                    key: "build".to_owned(),
                    ..definition
                },
            );
        }
    }
    discovered
}

/// Resolve the default cloud workflow key.
#[must_use]
pub fn default_workflow_key(
    config: &LoadedConfig,
    workflows: &BTreeMap<String, WorkflowDefinition>,
) -> Option<String> {
    if let Some(configured) = config.get_str("cloud.default_workflow")
        && workflows
            .get(configured)
            .is_some_and(|workflow| workflow.dispatchable)
    {
        return Some(configured.to_owned());
    }
    if workflows
        .get("build")
        .is_some_and(|workflow| workflow.dispatchable)
    {
        return Some("build".to_owned());
    }
    workflows
        .iter()
        .find(|(_, workflow)| workflow.dispatchable)
        .map(|(key, _)| key.clone())
}

/// Resolve provider and dispatch fields for a workflow.
pub fn resolve_cloud_dispatch_plan(
    config: &LoadedConfig,
    workflows: &BTreeMap<String, WorkflowDefinition>,
    workflow_key: &str,
    ref_name: &str,
    provider_override: Option<&str>,
) -> Result<CloudDispatchPlan, String> {
    resolve_cloud_dispatch_plan_with_overrides(
        config,
        workflows,
        workflow_key,
        ref_name,
        CloudDispatchOverrides::provider(provider_override),
    )
}

/// Resolve a dispatch plan while layering CLI overrides above config/provider defaults.
pub fn resolve_cloud_dispatch_plan_with_overrides(
    config: &LoadedConfig,
    workflows: &BTreeMap<String, WorkflowDefinition>,
    workflow_key: &str,
    ref_name: &str,
    overrides: CloudDispatchOverrides<'_>,
) -> Result<CloudDispatchPlan, String> {
    let workflow = workflows
        .get(workflow_key)
        .cloned()
        .ok_or_else(|| format!("Unknown workflow '{workflow_key}'"))?;
    if !workflow.dispatchable {
        return Err(format!(
            "Workflow '{}' does not declare workflow_dispatch",
            workflow.file
        ));
    }
    let repository = config.get_str("cloud.repository").map(ToOwned::to_owned);
    let workflow_config_key = format!("cloud.workflows.{workflow_key}");
    let workflow_config = table_at(config, &workflow_config_key);

    let mut sources = BTreeMap::new();
    let provider = if let Some(provider) = overrides.provider.filter(|value| !value.is_empty()) {
        sources.insert("provider".to_owned(), "cli".to_owned());
        provider.to_owned()
    } else if let Some(provider) = config.get_str(&format!("{workflow_config_key}.provider")) {
        sources.insert(
            "provider".to_owned(),
            format!("config:cloud.workflows.{workflow_key}.provider"),
        );
        provider.to_owned()
    } else {
        let provider = config
            .get_str("cloud.provider")
            .unwrap_or("github-hosted")
            .to_owned();
        sources.insert(
            "provider".to_owned(),
            if config.get_str("cloud.provider").is_some() {
                "config:cloud.provider".to_owned()
            } else {
                "default".to_owned()
            },
        );
        provider
    };

    let provider_config = table_at(config, &format!("cloud.providers.{provider}"));
    let mut dispatch_fields = BTreeMap::new();
    let inputs: BTreeSet<&str> = workflow.inputs.iter().map(String::as_str).collect();

    if inputs.contains("runner_provider") {
        dispatch_fields.insert("runner_provider".to_owned(), provider.clone());
    }

    if let Some(selector) = overrides
        .runner_selector
        .filter(|selector| inputs.contains("runner_selector") && !selector.is_empty())
    {
        dispatch_fields.insert("runner_selector".to_owned(), selector.to_owned());
        sources.insert("runner_selector".to_owned(), "cli".to_owned());
    } else if inputs.contains("runner_selector")
        && let Some((selector, source)) = workflow_config
            .and_then(|table| table_str(table, "runner_selector"))
            .map(|selector| {
                (
                    selector,
                    format!("config:cloud.workflows.{workflow_key}.runner_selector"),
                )
            })
            .or_else(|| {
                provider_config
                    .and_then(|table| table_str(table, "runner_selector"))
                    .map(|selector| {
                        (
                            selector,
                            format!("config:cloud.providers.{provider}.runner_selector"),
                        )
                    })
            })
    {
        dispatch_fields.insert("runner_selector".to_owned(), selector.to_owned());
        sources.insert("runner_selector".to_owned(), source);
    }

    let cli_platform_selectors = overrides.platform_selectors();
    let runner_overrides = resolve_runner_overrides(
        &provider,
        provider_config,
        workflow_config,
        &cli_platform_selectors,
    );
    if !runner_overrides.is_empty() && inputs.contains("runner_overrides") {
        let encoded = serde_json::to_string(&runner_overrides)
            .map_err(|error| format!("failed to encode runner_overrides: {error}"))?;
        dispatch_fields.insert("runner_overrides".to_owned(), encoded);
        sources.insert(
            "runner_overrides".to_owned(),
            "cli/config/provider".to_owned(),
        );
    } else {
        apply_platform_specific_inputs(&inputs, &runner_overrides, &mut dispatch_fields);
    }

    Ok(CloudDispatchPlan {
        workflow,
        repository,
        ref_name: ref_name.to_owned(),
        provider,
        dispatch_fields,
        sources,
    })
}

/// Return whether a lane is merge-blocking according to config.
#[must_use]
pub fn lane_is_required(config: &LoadedConfig, target: &str) -> bool {
    !config
        .get(&format!("targets.{target}.advisory"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(false)
}

/// Parse the first workflow run from `gh run list --json ...`.
pub fn parse_first_workflow_run(stdout: &str) -> Result<Option<WorkflowRun>, GitHubError> {
    let runs = serde_json::from_str::<Vec<Value>>(stdout)
        .map_err(|error| GitHubError::new(format!("failed to parse gh run list JSON: {error}")))?;
    let Some(first) = runs.first() else {
        return Ok(None);
    };
    workflow_run_from_value(first).map(Some)
}

/// Parse one workflow run from `gh run view --json ...`.
pub fn parse_workflow_run(stdout: &str) -> Result<WorkflowRun, GitHubError> {
    let value = serde_json::from_str::<Value>(stdout)
        .map_err(|error| GitHubError::new(format!("failed to parse gh run view JSON: {error}")))?;
    workflow_run_from_value(&value)
}

/// Parse active jobs whose names match `target`.
pub fn parse_matching_jobs(stdout: &str, target: &str) -> Result<Vec<WorkflowJob>, GitHubError> {
    let value = serde_json::from_str::<Value>(stdout)
        .map_err(|error| GitHubError::new(format!("failed to parse gh run view JSON: {error}")))?;
    let Some(jobs) = value.get("jobs").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let needle = target.to_lowercase();
    let mut matches = Vec::new();
    for job in jobs {
        let Some(name) = job.get("name").and_then(Value::as_str) else {
            continue;
        };
        let status = job
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !JOB_ACTIVE_STATUSES.contains(&status) || !name.to_lowercase().contains(&needle) {
            continue;
        }
        let Some(database_id) = job.get("databaseId").and_then(Value::as_u64) else {
            continue;
        };
        matches.push(WorkflowJob {
            database_id,
            name: name.to_owned(),
        });
    }
    Ok(matches)
}

/// Parse all active jobs in a workflow run.
pub fn parse_active_jobs(stdout: &str) -> Result<Vec<WorkflowJob>, GitHubError> {
    let value = serde_json::from_str::<Value>(stdout)
        .map_err(|error| GitHubError::new(format!("failed to parse gh run view JSON: {error}")))?;
    let Some(jobs) = value.get("jobs").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut active = Vec::new();
    for job in jobs {
        let status = job
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !JOB_ACTIVE_STATUSES.contains(&status) {
            continue;
        }
        let Some(database_id) = job.get("databaseId").and_then(Value::as_u64) else {
            continue;
        };
        let name = job
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        active.push(WorkflowJob { database_id, name });
    }
    Ok(active)
}

/// Parse queued workflow runs from `gh api repos/:repo/actions/runs`.
pub fn parse_queued_runs(stdout: &str) -> Result<Vec<QueuedRun>, GitHubError> {
    let value = serde_json::from_str::<Value>(stdout)
        .map_err(|error| GitHubError::new(format!("failed to parse gh runs JSON: {error}")))?;
    let runs = value
        .get("workflow_runs")
        .and_then(Value::as_array)
        .ok_or_else(|| GitHubError::new("gh runs JSON missing workflow_runs array"))?;
    let mut out = Vec::new();
    for run in runs {
        let database_id = run
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| GitHubError::new("gh runs JSON has run without id"))?;
        let created_at = run
            .get("created_at")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| GitHubError::new("gh runs JSON has run without created_at"))?;
        let name = run
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let head_branch = run
            .get("head_branch")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let event = run
            .get("event")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let created_at = created_at.to_owned();
        let run_started_at = run
            .get("run_started_at")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        let path = run
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let status = run
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let conclusion = run
            .get("conclusion")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        out.push(QueuedRun {
            database_id,
            workflow_name: name.clone(),
            name,
            head_branch,
            head_sha: run
                .get("head_sha")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            event,
            created_at,
            run_started_at,
            url: run
                .get("html_url")
                .or_else(|| run.get("url"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            path,
            status,
            conclusion,
        });
    }
    Ok(out)
}

/// Parse workflow run metadata from the GitHub Actions API.
pub fn parse_run_metadata(stdout: &str) -> Result<RunMetadata, GitHubError> {
    let value = serde_json::from_str::<Value>(stdout)
        .map_err(|error| GitHubError::new(format!("failed to parse gh run JSON: {error}")))?;
    Ok(RunMetadata {
        path: value
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        head_branch: value
            .get("head_branch")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        name: value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        status: value
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    })
}

fn encode_branch(branch: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(branch.len());
    for ch in branch.chars() {
        match ch {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' | '~' | '/' => out.push(ch),
            _ => {
                let mut buf = [0u8; 4];
                let encoded = ch.encode_utf8(&mut buf);
                for byte in encoded.bytes() {
                    write!(out, "%{byte:02X}").expect("write to String");
                }
            }
        }
    }
    out
}

fn workflow_run_from_value(value: &Value) -> Result<WorkflowRun, GitHubError> {
    let database_id = value
        .get("databaseId")
        .and_then(Value::as_u64)
        .ok_or_else(|| GitHubError::new("gh run JSON missing databaseId"))?;
    Ok(WorkflowRun {
        database_id,
        status: value
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned(),
        conclusion: value
            .get("conclusion")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        url: value
            .get("url")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    })
}

pub(crate) fn workflow_run_is_newer(run: &WorkflowRun, previous_database_id: Option<u64>) -> bool {
    previous_database_id.is_none_or(|previous| run.database_id > previous)
}

fn discover_workflow_name(contents: &str) -> Option<String> {
    contents.lines().find_map(|line| {
        let stripped = line.trim();
        let rest = stripped.strip_prefix("name:")?;
        Some(rest.trim().trim_matches(['"', '\'']).to_owned())
    })
}

fn discover_workflow_dispatch(contents: &str) -> (bool, Vec<String>, Vec<String>) {
    let mut inputs = Vec::new();
    let mut required_inputs = Vec::new();
    let mut dispatchable = false;
    let mut on_indent = None;
    let mut workflow_indent = None;
    let mut in_inputs = false;
    let mut inputs_indent = None;
    let mut current_input: Option<(String, usize, bool, bool)> = None;

    let finish_input = |current: &mut Option<(String, usize, bool, bool)>,
                        required: &mut Vec<String>| {
        if let Some((name, _indent, is_required, has_default)) = current.take()
            && is_required
            && !has_default
        {
            required.push(name);
        }
    };

    for raw_line in contents.lines() {
        if raw_line.trim().is_empty() || raw_line.trim_start().starts_with('#') {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start_matches(' ').len();
        let stripped = raw_line.trim();

        if let Some((key, rest)) = yaml_mapping_entry(stripped)
            && key == "on"
        {
            on_indent = Some(indent);
            if rest.contains("workflow_dispatch") {
                dispatchable = true;
            }
            continue;
        }

        if on_indent.is_some_and(|on_indent| indent <= on_indent) {
            finish_input(&mut current_input, &mut required_inputs);
            on_indent = None;
            workflow_indent = None;
            in_inputs = false;
        }

        if on_indent.is_some()
            && yaml_mapping_entry(stripped).is_some_and(|(key, _)| key == "workflow_dispatch")
        {
            dispatchable = true;
            in_inputs = false;
            workflow_indent = Some(indent);
            continue;
        }
        if workflow_indent.is_some()
            && workflow_indent.is_some_and(|workflow_indent| indent <= workflow_indent)
            && stripped.contains(':')
        {
            finish_input(&mut current_input, &mut required_inputs);
            workflow_indent = None;
            in_inputs = false;
        }
        if workflow_indent.is_some() && stripped.starts_with("inputs:") {
            in_inputs = true;
            inputs_indent = Some(indent);
            continue;
        }
        if in_inputs && inputs_indent.is_some_and(|inputs_indent| indent <= inputs_indent) {
            finish_input(&mut current_input, &mut required_inputs);
            in_inputs = false;
        }
        if in_inputs
            && inputs_indent.is_some_and(|inputs_indent| indent == inputs_indent + 2)
            && stripped.ends_with(':')
        {
            finish_input(&mut current_input, &mut required_inputs);
            let name = stripped
                .trim_end_matches(':')
                .trim_matches(['\'', '"'])
                .to_owned();
            inputs.push(name.clone());
            current_input = Some((name, indent, false, false));
            continue;
        }
        if let Some((_name, input_indent, is_required, has_default)) = current_input.as_mut()
            && indent > *input_indent
        {
            if stripped
                .strip_prefix("required:")
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
            {
                *is_required = true;
            }
            if stripped.starts_with("default:") {
                *has_default = true;
            }
        }
    }
    finish_input(&mut current_input, &mut required_inputs);
    (dispatchable, inputs, required_inputs)
}

fn yaml_mapping_entry(line: &str) -> Option<(String, &str)> {
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' && quote == Some('"') {
            escaped = true;
            continue;
        }
        if matches!(character, '\'' | '"') {
            quote = if quote == Some(character) {
                None
            } else if quote.is_none() {
                Some(character)
            } else {
                quote
            };
            continue;
        }
        if character == ':' && quote.is_none() {
            let key = line[..index].trim().trim_matches(['\'', '"']).to_owned();
            let rest = line[index + 1..]
                .split_once(" #")
                .map_or(&line[index + 1..], |(value, _)| value)
                .trim();
            return Some((key, rest));
        }
    }
    None
}

fn titleize(key: &str) -> String {
    key.replace(['-', '_'], " ")
        .split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn table_at<'a>(config: &'a LoadedConfig, dotted_key: &str) -> Option<&'a Table> {
    config.get(dotted_key)?.as_table()
}

fn table_str<'a>(table: &'a Table, key: &str) -> Option<&'a str> {
    table.get(key)?.as_str()
}

fn resolve_runner_overrides(
    provider: &str,
    provider_config: Option<&Table>,
    workflow_config: Option<&Table>,
    cli_overrides: &BTreeMap<&str, &str>,
) -> BTreeMap<String, String> {
    let mut overrides = BTreeMap::new();
    for platform in ["linux-x64", "windows-x64", "macos-arm64"] {
        if let Some(value) = cli_overrides
            .get(platform)
            .filter(|value| !value.is_empty())
            .map(|value| (*value).to_owned())
            .or_else(|| nested_table_str(workflow_config, "runner_overrides", platform))
            .or_else(|| nested_table_str(provider_config, "runner_overrides", platform))
            .or_else(|| resolve_provider_selector(provider, platform, provider_config))
        {
            overrides.insert(platform.to_owned(), value);
        }
    }
    overrides
}

fn nested_table_str(table: Option<&Table>, section: &str, key: &str) -> Option<String> {
    table?
        .get(section)?
        .as_table()?
        .get(key)?
        .as_str()
        .map(ToOwned::to_owned)
}

fn resolve_provider_selector(
    provider: &str,
    platform: &str,
    provider_config: Option<&Table>,
) -> Option<String> {
    match provider {
        "github-hosted" => github_hosted_selector(platform),
        "namespace" => namespace_selector(platform, provider_config),
        _ => None,
    }
}

fn github_hosted_selector(platform: &str) -> Option<String> {
    match platform {
        "linux-x64" | "linux" | "ubuntu" => Some("ubuntu-latest".to_owned()),
        "windows-x64" | "windows" => Some("windows-latest".to_owned()),
        "macos-arm64" | "macos" => Some("macos-15".to_owned()),
        "macos-x64" => Some("macos-13".to_owned()),
        _ => None,
    }
}

fn namespace_selector(platform: &str, provider_config: Option<&Table>) -> Option<String> {
    if let Some(value) = nested_table_str(provider_config, "profiles", platform) {
        return Some(format!("namespace-profile-{value}"));
    }
    let machine = nested_table_str(provider_config, "machines", platform)?;
    if machine.starts_with("nscloud-") {
        Some(machine)
    } else {
        Some(format!("nscloud-{machine}"))
    }
}

fn apply_platform_specific_inputs(
    inputs: &BTreeSet<&str>,
    overrides: &BTreeMap<String, String>,
    dispatch_fields: &mut BTreeMap<String, String>,
) {
    for (platform, input) in [
        ("linux-x64", "linux_runner_selector"),
        ("windows-x64", "windows_runner_selector"),
        ("macos-arm64", "macos_runner_selector"),
    ] {
        if inputs.contains(input)
            && let Some(value) = overrides.get(platform)
        {
            dispatch_fields.insert(input.to_owned(), value.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    #[cfg(unix)]
    use std::path::Path;

    use tempfile::TempDir;

    use super::{
        CloudDispatchOverrides, GitHubActions, default_workflow_key, discover_workflows,
        parse_active_jobs, parse_first_workflow_run, parse_matching_jobs,
        resolve_cloud_dispatch_plan, resolve_cloud_dispatch_plan_with_overrides,
    };
    use crate::config::{LoadedConfig, LocalOverlaySource};

    #[cfg(unix)]
    fn write_executable(path: &Path, contents: &str) {
        crate::test_support::write_executable_script(path, contents);
    }

    #[cfg(unix)]
    fn config_with_command_helper(helper: &Path) -> LoadedConfig {
        let text = format!(
            r#"
[github.auth]
source = "command"
token_command = ["{}"]
cache_ttl_seconds = 300
"#,
            helper.display()
        );
        LoadedConfig {
            data: text.parse().expect("parse config"),
            global_dir: Path::new("/tmp/shipyard-global").to_path_buf(),
            project_dir: None,
            local_dir: None,
            local_overlay_source: LocalOverlaySource::None,
        }
    }

    #[test]
    fn target_repo_reads_the_repository_a_command_names() {
        let target = |args: &[&str]| {
            super::target_repo(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
        };
        assert_eq!(
            target(&["pr", "view", "1", "--repo", "o/r"]).as_deref(),
            Some("o/r")
        );
        assert_eq!(
            target(&["pr", "view", "1", "-R", "o/r"]).as_deref(),
            Some("o/r")
        );
        assert_eq!(
            target(&["run", "list", "--repo=o/r"]).as_deref(),
            Some("o/r")
        );
        assert_eq!(
            target(&["api", "repos/o/r/pulls/1"]).as_deref(),
            Some("o/r")
        );
        assert_eq!(target(&["api", "/repos/o/r"]).as_deref(), Some("o/r"));
        assert_eq!(
            target(&["api", "repos/o/r?per_page=1"]).as_deref(),
            Some("o/r")
        );
        assert_eq!(
            target(&[
                "api",
                "-X",
                "POST",
                "repos/o/r/actions/runners/registration-token"
            ])
            .as_deref(),
            Some("o/r")
        );
        assert_eq!(
            target(&[
                "api",
                "--paginate",
                "-H",
                "Accept: x",
                "repos/o/r/hooks",
                "--jq",
                ".[]"
            ])
            .as_deref(),
            Some("o/r")
        );
        // Not a single repository: leave the caller's routing alone.
        assert_eq!(target(&["api", "orgs/o/actions/runners"]), None);
        assert_eq!(target(&["api", "graphql", "-f", "query=repos/o/r"]), None);
        assert_eq!(target(&["api", "repos/o/r", "--repo", "o/other"]), None);
        assert_eq!(target(&["api", "repos/o"]), None);
        assert_eq!(target(&["auth", "status"]), None);
    }

    /// The steward tick runs `steward-invariants` from a directory with no
    /// GitHub remote: the carry preflight's command must take its token from
    /// a fleet repository, not from that directory.
    #[cfg(unix)]
    #[test]
    fn the_queue_guard_command_resolves_its_token_from_a_fleet_repo_not_the_cwd() {
        let temp = TempDir::new().expect("tempdir");
        let cwd = temp.path().join("launchd-cwd");
        std::fs::create_dir(&cwd).expect("cwd");
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&cwd)
                .status()
                .expect("git")
                .success()
        );
        let helper = temp.path().join("token-helper");
        write_executable(
            &helper,
            r#"#!/bin/sh
printf '{"token":"ghs_for_%s","expires_at":"2099-01-01T00:00:00Z"}' "$(printf '%s' "$1" | tr / _)"
"#,
        );
        let config = LoadedConfig {
            data: format!(
                "[github.auth]\nsource = \"command\"\ntoken_command = [\"{}\", \"{{repo_slug}}\"]\n",
                helper.display()
            )
            .parse()
            .expect("config"),
            global_dir: Path::new("/tmp/shipyard-global").to_path_buf(),
            project_dir: None,
            local_dir: None,
            local_overlay_source: LocalOverlaySource::None,
        };
        let gh = temp.path().join("gh");
        write_executable(&gh, "#!/bin/sh\nprintf '{}'\n");
        let client =
            super::GitHubActions::from_loaded_config(&cwd, &config).with_gh_binary_for_tests(&gh);
        let error = client
            .prepare_gh_command(&[])
            .expect_err("a directory with no GitHub remote names no repository");
        assert!(
            error.to_string().contains("requires remote.origin.url"),
            "{error}"
        );
        let command = client
            .prepare_queue_guard_command("o/fleet")
            .expect("the token resolves from the fleet repository");
        let token = command
            .get_envs()
            .find(|(name, _)| *name == "GH_TOKEN")
            .and_then(|(_, value)| value)
            .expect("GH_TOKEN");
        assert_eq!(token, "ghs_for_o_fleet");
    }

    #[cfg(unix)]
    #[test]
    fn app_token_follows_the_repository_each_command_names() {
        let temp = TempDir::new().expect("tempdir");
        // The checkout is o/checkout; every call below targets another repository.
        let checkout = temp.path().join("checkout");
        std::fs::create_dir(&checkout).expect("checkout");
        for args in [
            &["init", "-q"][..],
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/o/checkout.git",
            ][..],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&checkout)
                    .status()
                    .expect("git")
                    .success()
            );
        }
        let helper = temp.path().join("token-helper");
        write_executable(
            &helper,
            r#"#!/bin/sh
printf '{"token":"ghs_for_%s","expires_at":"2099-01-01T00:00:00Z"}' "$(printf '%s' "$1" | tr / _)"
"#,
        );
        let log = temp.path().join("gh.log");
        let gh = temp.path().join("gh");
        write_executable(
            &gh,
            &format!(
                "#!/bin/sh\nprintf '%s %s\\n' \"$GH_TOKEN\" \"$*\" >> '{}'\nprintf '{{}}'\n",
                log.display()
            ),
        );
        let config = LoadedConfig {
            data: format!(
                "[github.auth]\nsource = \"command\"\ntoken_command = [\"{}\", \"{{repo_slug}}\"]\n",
                helper.display()
            )
            .parse()
            .expect("config"),
            global_dir: Path::new("/tmp/shipyard-global").to_path_buf(),
            project_dir: None,
            local_dir: None,
            local_overlay_source: LocalOverlaySource::None,
        };
        let client = super::GitHubActions::from_loaded_config(&checkout, &config)
            .with_gh_binary_for_tests(&gh);
        let run = |args: &[&str]| {
            client
                .run_gh(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
                .expect("gh");
        };
        run(&["api", "repos/o/target/pulls/1"]);
        run(&["pr", "view", "1", "--repo", "o/other"]);
        run(&["api", "orgs/o/actions/runners"]);
        let pinned = client.clone().with_repo_override("o/pinned");
        pinned
            .run_gh(&["api".to_owned(), "repos/o/target/hooks".to_owned()])
            .expect("gh");

        assert_eq!(
            std::fs::read_to_string(log).expect("log"),
            "ghs_for_o_target api repos/o/target/pulls/1\n\
             ghs_for_o_other pr view 1 --repo o/other\n\
             ghs_for_o_checkout api orgs/o/actions/runners\n\
             ghs_for_o_pinned api repos/o/target/hooks\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pr_head_ref_falls_back_to_rest_with_configured_app_token() {
        let temp = TempDir::new().expect("tempdir");
        let helper = temp.path().join("token-helper");
        write_executable(
            &helper,
            r#"#!/bin/sh
printf '{"token":"ghs_app_token","kind":"github-app-installation","expires_at":"2099-01-01T00:00:00Z"}'
"#,
        );

        let log = temp.path().join("gh.log");
        let gh = temp.path().join("gh");
        write_executable(
            &gh,
            &format!(
                r#"#!/bin/sh
printf 'GH_TOKEN=%s ARGS=%s\n' "$GH_TOKEN" "$*" >> '{}'
case "$1 $2" in
  "pr view")
    printf 'GraphQL: API rate limit already exceeded\n' >&2
    exit 1
    ;;
  "api repos/danielraffel/pulp/pulls/314")
    printf '{{"head":{{"ref":"feat/app-quota"}}}}'
    exit 0
    ;;
esac
printf 'unexpected gh args: %s\n' "$*" >&2
exit 2
"#,
                log.display()
            ),
        );

        let config = config_with_command_helper(&helper);
        let client = super::GitHubActions::from_loaded_config(temp.path(), &config)
            .with_gh_binary_for_tests(&gh);

        let head = client
            .pr_head_ref("danielraffel/pulp", 314)
            .expect("head ref");

        assert_eq!(head.as_deref(), Some("feat/app-quota"));
        let log = std::fs::read_to_string(log).expect("gh log");
        assert!(log.contains("GH_TOKEN=ghs_app_token ARGS=pr view 314"));
        assert!(log.contains("GH_TOKEN=ghs_app_token ARGS=api repos/danielraffel/pulp/pulls/314"));
    }

    /// The panic message `with_gh_binary_for_tests` gives a non-hermetic
    /// client, or `None` when it accepts the client.
    #[cfg(unix)]
    fn refusal(config: &LoadedConfig, gh: &Path) -> Option<String> {
        let actions = super::GitHubActions::from_loaded_config(gh.parent().expect("dir"), config);
        let gh = gh.to_path_buf();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            actions.with_gh_binary_for_tests(gh);
        }))
        .err()
        .map(|panic| panic.downcast_ref::<String>().cloned().unwrap_or_default())
    }

    #[cfg(unix)]
    #[test]
    fn a_fake_gh_with_a_token_helper_outside_its_fixture_tree_is_refused() {
        let temp = TempDir::new().expect("tempdir");
        let gh = temp.path().join("gh");
        // Control: a helper in the fixture tree is accepted, including one in
        // a sibling directory of the fake `gh`.
        let inside = temp.path().join("helpers").join("token-helper");
        assert_eq!(refusal(&config_with_command_helper(&inside), &gh), None);
        // The fleet's installed helper, and a bare name that would resolve
        // through PATH, are refused with the reason.
        for helper in ["/Users/someone/.local/bin/ghapp", "ghapp"] {
            let message = refusal(&config_with_command_helper(Path::new(helper)), &gh)
                .unwrap_or_else(|| panic!("{helper} was accepted"));
            assert!(message.contains("not hermetic"), "{message}");
            assert!(message.contains(helper), "{message}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_hermetic_client_ignores_the_shipyard_config_around_it() {
        // A token helper in the cwd's own Shipyard config is refused for a
        // client built from that config; the hermetic client never reads it.
        let temp = TempDir::new().expect("tempdir");
        std::fs::create_dir_all(temp.path().join(".shipyard.local")).expect("local dir");
        std::fs::write(
            temp.path().join(".shipyard.local/config.toml"),
            "[github.auth]\nsource = \"command\"\ntoken_command = [\"/Users/someone/.local/bin/ghapp\"]\n",
        )
        .expect("config");
        let gh = temp.path().join("gh");
        let loaded = std::panic::catch_unwind(|| {
            super::GitHubActions::new(temp.path()).with_gh_binary_for_tests(&gh)
        });
        assert!(loaded.is_err(), "control: the cwd config was not read");
        let client = super::GitHubActions::hermetic_for_tests(temp.path(), &gh);
        assert!(
            client
                .gh
                .as_ref()
                .expect("client")
                .configured_executables()
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_hermetic_client_runs_only_its_fake_gh() {
        let temp = TempDir::new().expect("tempdir");
        let gh = temp.path().join("gh");
        let log = temp.path().join("calls.log");
        write_executable(
            &gh,
            &format!(
                "#!/bin/sh\nprintf 'ARGS=%s\\n' \"$*\" >> '{}'\nprintf '{{}}'\n",
                log.display()
            ),
        );
        let client = super::GitHubActions::hermetic_for_tests(temp.path(), &gh);
        assert!(
            client
                .gh
                .as_ref()
                .expect("client")
                .configured_executables()
                .is_empty()
        );
        client
            .run_gh(&["api".to_owned(), "repos/owner/repo".to_owned()])
            .expect("fake gh");
        let log = std::fs::read_to_string(log).expect("log");
        assert_eq!(log, "ARGS=api repos/owner/repo\n");
    }

    #[cfg(unix)]
    #[test]
    fn workflow_run_jobs_paginates_beyond_one_hundred_jobs() {
        let temp = TempDir::new().expect("tempdir");
        let gh = temp.path().join("gh");
        let page_one = serde_json::json!({
            "jobs": (0..100)
                .map(|id| serde_json::json!({"id": id, "conclusion": "success"}))
                .collect::<Vec<_>>()
        })
        .to_string();
        let page_two = serde_json::json!({
            "jobs": [{"id": 100, "conclusion": "failure"}]
        })
        .to_string();
        let script = format!(
            "#!/bin/sh\nset -eu\ncase \"$*\" in\n  *\"runs/42/jobs?per_page=100&page=2\") printf '%s' '{page_two}';;\n  *\"runs/42/jobs?per_page=100\") printf '%s' '{page_one}';;\n  *) echo \"unexpected args: $*\" >&2; exit 1;;\nesac\n"
        );
        write_executable(&gh, &script);
        let client = GitHubActions::hermetic_for_tests(temp.path(), &gh);
        let jobs = client
            .workflow_run_jobs_raw("acme/repo", 42)
            .expect("paginated jobs");
        assert_eq!(jobs["jobs"].as_array().expect("jobs array").len(), 101);
    }

    #[cfg(unix)]
    #[test]
    fn check_run_annotations_paginates_beyond_thirty_annotations() {
        let temp = TempDir::new().expect("temp");
        let gh = temp.path().join("gh");
        let page_one = serde_json::json!(
            (0..30)
                .map(|index| serde_json::json!({"message": format!("annotation-{index}")}))
                .collect::<Vec<_>>()
        )
        .to_string();
        let page_two = serde_json::json!([{"message": "spending limit reached"}]).to_string();
        let script = format!(
            "#!/bin/sh\nset -eu\ncase \"$*\" in\n  *\"check-runs/9/annotations?per_page=30&page=2\") printf '%s' '{page_two}';;\n  *\"check-runs/9/annotations?per_page=30\") printf '%s' '{page_one}';;\n  *) echo \"unexpected args: $*\" >&2; exit 1;;\nesac\n"
        );
        write_executable(&gh, &script);
        let client = GitHubActions::hermetic_for_tests(temp.path(), &gh);
        let annotations = client
            .check_run_annotations_raw("acme/repo", 9)
            .expect("paginated annotations");
        assert_eq!(annotations.as_array().expect("annotation array").len(), 31);
        assert_eq!(annotations[30]["message"], "spending limit reached");
    }

    #[cfg(unix)]
    #[test]
    fn native_reads_stay_off_when_token_helper_wedges() {
        let temp = TempDir::new().expect("tempdir");
        let helper = temp.path().join("token-helper");
        write_executable(&helper, "#!/bin/sh\nexec sleep 60\n");
        let native = temp.path().join("native-gh");
        std::fs::copy("/bin/echo", &native).expect("native gh");
        let wrapper = temp.path().join("ghapp");
        write_executable(&wrapper, "#!/bin/sh\nprintf '{}\\n'\n");
        let config = LoadedConfig {
            data: format!(
                "[github.auth]\nsource=\"command\"\ntoken_command=[\"{}\"]\nprivileged_gh_binary=\"{}\"\n",
                helper.display(),
                native.display()
            )
            .parse()
            .expect("config"),
            global_dir: temp.path().to_path_buf(),
            project_dir: None,
            local_dir: None,
            local_overlay_source: LocalOverlaySource::None,
        };
        let started = std::time::Instant::now();
        let actions = GitHubActions::from_loaded_config(temp.path(), &config)
            .with_gh_binary_for_tests(&wrapper)
            .with_repo_override("o/r")
            .with_native_reads();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "a wedged token helper must not stall native-read setup"
        );
        assert!(
            !actions.native_reads,
            "native routing stays off when the auth pin times out"
        );
        let mut sticky = actions;
        sticky.native_reads = true;
        assert!(
            !sticky.with_native_reads().native_reads,
            "a failed re-pin must clear earlier native routing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn native_reads_use_trusted_gh_and_writes_keep_wrapper() {
        let temp = TempDir::new().expect("tempdir");
        let helper = temp.path().join("token-helper");
        let helper_count = temp.path().join("helper-count");
        write_executable(
            &helper,
            &format!(
                "#!/bin/sh\nprintf x >> '{}'\nprintf '{{\"token\":\"ghs_tick\",\"kind\":\"github-app-installation\",\"expires_at\":\"2099-01-01T00:00:00Z\"}}'\n",
                helper_count.display()
            ),
        );
        let native = temp.path().join("native-gh");
        std::fs::copy("/bin/echo", &native).expect("native gh");
        let wrapper = temp.path().join("ghapp");
        let wrapper_log = temp.path().join("wrapper.log");
        write_executable(
            &wrapper,
            &format!(
                "#!/bin/sh\nprintf '%s\n' \"$*\" >> '{}'\nprintf '{{}}\n'",
                wrapper_log.display()
            ),
        );
        let config = LoadedConfig {
            data: format!(
                "[github.auth]
source=\"command\"
token_command=[\"{}\"]
privileged_gh_binary=\"{}\"
",
                helper.display(),
                native.display()
            )
            .parse()
            .expect("config"),
            global_dir: temp.path().to_path_buf(),
            project_dir: None,
            local_dir: None,
            local_overlay_source: LocalOverlaySource::None,
        };
        let actions = GitHubActions::from_loaded_config(temp.path(), &config)
            .with_gh_binary_for_tests(&wrapper)
            .with_repo_override("o/r")
            .with_native_reads();
        let read_command = actions
            .prepare_gh_command(&["api".into(), "repos/o/r/pulls/1".into()])
            .expect("native read command");
        assert_eq!(
            read_command.get_program(),
            native.canonicalize().expect("native path")
        );
        let second_read = actions
            .prepare_gh_command(&["api".into(), "repos/o/r/pulls/2".into()])
            .expect("second native read");
        assert_eq!(second_read.get_program(), read_command.get_program());
        let mutation = actions
            .prepare_gh_command(&[
                "api".into(),
                "graphql".into(),
                "-f".into(),
                "query=mutation { addStar(input: {starrableId: \"x\"}) { clientMutationId } }"
                    .into(),
            ])
            .expect("mutation command");
        assert_ne!(
            mutation.get_program(),
            read_command.get_program(),
            "a graphql mutation must stay on the wrapper"
        );
        actions
            .run_gh(&[
                "api".into(),
                "repos/o/r/issues/1/comments".into(),
                "-f".into(),
                "body=note".into(),
            ])
            .expect("write");
        assert_eq!(
            std::fs::read_to_string(wrapper_log).expect("wrapper log"),
            "api repos/o/r/issues/1/comments -f body=note\n"
        );
        assert_eq!(
            std::fs::read_to_string(helper_count)
                .expect("helper count")
                .len(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn explicit_repository_scope_reaches_ghapp_without_native_api_repo_flag() {
        let temp = TempDir::new().expect("tempdir");
        let gh = temp.path().join("gh");
        let log = temp.path().join("calls.log");
        write_executable(
            &gh,
            &format!(
                "#!/bin/sh\nprintf 'GH_REPO=%s ARGS=%s\\n' \"$GH_REPO\" \"$*\" > '{}'\nprintf '{{}}'\\n",
                log.display()
            ),
        );
        let client = super::GitHubActions::hermetic_for_tests(temp.path(), &gh)
            .with_repo_override("owner/repo");
        client
            .run_gh(&["api".to_owned(), "graphql".to_owned()])
            .expect("fake gh");
        let log = std::fs::read_to_string(log).expect("log");
        assert_eq!(log, "GH_REPO=owner/repo ARGS=api graphql\n");
    }

    #[cfg(unix)]
    #[test]
    fn absolute_deadline_also_bounds_gh_output_capture() {
        let temp = TempDir::new().expect("tempdir");
        let helper = temp.path().join("token-helper");
        write_executable(
            &helper,
            r#"#!/bin/sh
printf '{"token":"ghs_app_token","kind":"github-app-installation","expires_at":"2099-01-01T00:00:00Z"}'
"#,
        );
        let gh = temp.path().join("gh");
        write_executable(
            &gh,
            r"#!/bin/sh
/bin/dd if=/dev/zero bs=1048576 count=5 2>/dev/null
",
        );
        let config = config_with_command_helper(&helper);
        let client = super::GitHubActions::from_loaded_config(temp.path(), &config)
            .with_gh_binary_for_tests(&gh)
            .with_absolute_deadline(std::time::Instant::now() + std::time::Duration::from_secs(30));

        let error = client
            .run_gh(&["api".to_owned(), "repos/owner/repo".to_owned()])
            .expect_err("oversized output must fail closed");

        assert!(
            error
                .to_string()
                .contains("exceeded bounded output capture")
        );
    }

    #[test]
    fn discovers_workflow_dispatch_inputs_and_build_alias() {
        let temp = TempDir::new().expect("tempdir");
        let workflows = temp.path().join(".github").join("workflows");
        std::fs::create_dir_all(&workflows).expect("workflows dir");
        std::fs::write(
            workflows.join("ci.yml"),
            r"
name: CI
on:
  workflow_dispatch:
    inputs:
      runner_provider:
        required: false
      macos_runner_selector:
        required: false
",
        )
        .expect("workflow");

        let discovered = discover_workflows(temp.path());

        assert!(discovered.contains_key("ci"));
        assert!(discovered["build"].dispatchable);
        assert_eq!(discovered["build"].file, "ci.yml");
        assert_eq!(
            discovered["build"].inputs,
            vec!["runner_provider", "macos_runner_selector"]
        );
        assert!(discovered["build"].required_inputs.is_empty());
    }

    #[test]
    fn discovers_quoted_workflow_dispatch_mapping_keys() {
        let temp = TempDir::new().expect("tempdir");
        let workflows = temp.path().join(".github").join("workflows");
        std::fs::create_dir_all(&workflows).expect("workflows dir");
        std::fs::write(
            workflows.join("quoted.yml"),
            "name: Quoted\n\"on\":\n  'workflow_dispatch':\n    inputs:\n      mode:\n        required: true\n",
        )
        .expect("workflow");

        let discovered = discover_workflows(temp.path());

        assert!(discovered["quoted"].dispatchable);
        assert_eq!(discovered["quoted"].inputs, vec!["mode"]);
        assert_eq!(discovered["quoted"].required_inputs, vec!["mode"]);
    }

    #[test]
    fn inline_comment_does_not_make_workflow_dispatchable() {
        let temp = TempDir::new().expect("tempdir");
        let workflows = temp.path().join(".github").join("workflows");
        std::fs::create_dir_all(&workflows).expect("workflows dir");
        std::fs::write(
            workflows.join("push.yml"),
            "name: Push\non: push # workflow_dispatch\njobs: {}\n",
        )
        .expect("workflow");

        let discovered = discover_workflows(temp.path());

        assert!(!discovered["push"].dispatchable);
    }

    #[test]
    fn discovers_required_dispatch_inputs_without_defaults() {
        let temp = TempDir::new().expect("tempdir");
        let workflows = temp.path().join(".github").join("workflows");
        std::fs::create_dir_all(&workflows).expect("workflows dir");
        std::fs::write(
            workflows.join("freeze.yml"),
            r"
name: Freeze
on:
  pull_request:
  workflow_dispatch:
    inputs:
      pr_number:
        required: true
      mode:
        required: true
        default: safe
",
        )
        .expect("workflow");

        let discovered = discover_workflows(temp.path());

        assert!(discovered["freeze"].dispatchable);
        assert_eq!(discovered["freeze"].inputs, vec!["pr_number", "mode"]);
        assert_eq!(discovered["freeze"].required_inputs, vec!["pr_number"]);
    }

    #[test]
    fn distinguishes_workflows_without_manual_dispatch() {
        let temp = TempDir::new().expect("tempdir");
        let workflows = temp.path().join(".github").join("workflows");
        std::fs::create_dir_all(&workflows).expect("workflows dir");
        std::fs::write(
            workflows.join("lint.yml"),
            "name: Lint\non:\n  pull_request:\njobs: {}\n",
        )
        .expect("workflow");

        let discovered = discover_workflows(temp.path());

        assert!(!discovered["lint"].dispatchable);
        assert!(discovered["lint"].inputs.is_empty());
        assert!(discovered["lint"].required_inputs.is_empty());
        assert_eq!(
            default_workflow_key(
                &LoadedConfig {
                    data: toml::Table::new(),
                    global_dir: temp.path().join("global"),
                    project_dir: None,
                    local_dir: None,
                    local_overlay_source: LocalOverlaySource::None,
                },
                &discovered
            ),
            None
        );
    }

    #[test]
    fn resolves_provider_and_platform_specific_inputs() {
        let temp = TempDir::new().expect("tempdir");
        let project = temp.path().join(".shipyard");
        std::fs::create_dir_all(&project).expect("project dir");
        std::fs::write(
            project.join("config.toml"),
            r#"
[cloud]
provider = "namespace"

[cloud.providers.namespace.profiles]
macos-arm64 = "generouscorp-macos"
"#,
        )
        .expect("config");
        let config = LoadedConfig::load(None, Some(project), None, LocalOverlaySource::None)
            .expect("config");
        let mut workflows = BTreeMap::new();
        workflows.insert(
            "build".to_owned(),
            super::WorkflowDefinition {
                key: "build".to_owned(),
                file: "ci.yml".to_owned(),
                name: "CI".to_owned(),
                description: "CI".to_owned(),
                dispatchable: true,
                inputs: vec![
                    "runner_provider".to_owned(),
                    "macos_runner_selector".to_owned(),
                ],
                required_inputs: Vec::new(),
            },
        );

        let plan =
            resolve_cloud_dispatch_plan(&config, &workflows, "build", "feature/x", None).unwrap();

        assert_eq!(
            default_workflow_key(&config, &workflows),
            Some("build".to_owned())
        );
        assert_eq!(plan.provider, "namespace");
        assert_eq!(plan.dispatch_fields["runner_provider"], "namespace");
        assert_eq!(
            plan.dispatch_fields["macos_runner_selector"],
            "namespace-profile-generouscorp-macos"
        );
    }

    #[test]
    fn cli_selector_overrides_win_over_config_and_provider_defaults() {
        let temp = TempDir::new().expect("tempdir");
        let project = temp.path().join(".shipyard");
        std::fs::create_dir_all(&project).expect("project dir");
        std::fs::write(
            project.join("config.toml"),
            r#"
[cloud]
provider = "github-hosted"

[cloud.providers.github-hosted]
runner_selector = "config-selector"
"#,
        )
        .expect("config");
        let config = LoadedConfig::load(None, Some(project), None, LocalOverlaySource::None)
            .expect("config");
        let mut workflows = BTreeMap::new();
        workflows.insert(
            "build".to_owned(),
            super::WorkflowDefinition {
                key: "build".to_owned(),
                file: "ci.yml".to_owned(),
                name: "CI".to_owned(),
                description: "CI".to_owned(),
                dispatchable: true,
                inputs: vec![
                    "runner_provider".to_owned(),
                    "runner_selector".to_owned(),
                    "runner_overrides".to_owned(),
                ],
                required_inputs: Vec::new(),
            },
        );

        let plan = resolve_cloud_dispatch_plan_with_overrides(
            &config,
            &workflows,
            "build",
            "feature/x",
            CloudDispatchOverrides {
                provider: None,
                runner_selector: Some("cli-selector"),
                linux_runner_selector: Some("custom-linux"),
                windows_runner_selector: None,
                macos_runner_selector: None,
            },
        )
        .unwrap();

        assert_eq!(plan.dispatch_fields["runner_provider"], "github-hosted");
        assert_eq!(plan.dispatch_fields["runner_selector"], "cli-selector");
        assert_eq!(plan.sources["runner_selector"], "cli");
        let runner_overrides: BTreeMap<String, String> =
            serde_json::from_str(&plan.dispatch_fields["runner_overrides"]).unwrap();
        assert_eq!(runner_overrides["linux-x64"], "custom-linux");
        assert_eq!(runner_overrides["windows-x64"], "windows-latest");
        assert_eq!(runner_overrides["macos-arm64"], "macos-15");
    }

    #[test]
    fn parses_first_workflow_run() {
        let parsed = parse_first_workflow_run(
            r#"[{"databaseId":123,"status":"queued","conclusion":null,"url":"https://example"}]"#,
        )
        .expect("parse")
        .expect("run");

        assert_eq!(parsed.database_id, 123);
        assert_eq!(parsed.status, "queued");
        assert_eq!(parsed.url.as_deref(), Some("https://example"));
    }

    #[test]
    fn workflow_run_newer_requires_id_after_baseline() {
        let run = super::WorkflowRun {
            database_id: 200,
            status: "queued".to_owned(),
            conclusion: None,
            url: None,
        };

        assert!(super::workflow_run_is_newer(&run, None));
        assert!(super::workflow_run_is_newer(&run, Some(199)));
        assert!(!super::workflow_run_is_newer(&run, Some(200)));
        assert!(!super::workflow_run_is_newer(&run, Some(201)));
    }

    #[test]
    fn matching_jobs_filters_active_case_insensitive_substrings() {
        let parsed = parse_matching_jobs(
            r#"{"jobs":[
                {"databaseId":1,"name":"macOS (ARM64) [namespace]","status":"in_progress"},
                {"databaseId":2,"name":"macOS old","status":"completed"},
                {"databaseId":3,"name":"Linux","status":"queued"}
            ]}"#,
            "macos",
        )
        .expect("parse");

        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].database_id, 1);
    }

    #[test]
    fn active_jobs_filters_terminal_jobs() {
        let parsed = parse_active_jobs(
            r#"{"jobs":[
                {"databaseId":1,"name":"Cloud Live Smoke","status":"in_progress"},
                {"databaseId":2,"name":"Linux","status":"queued"},
                {"databaseId":3,"name":"old","status":"completed"}
            ]}"#,
        )
        .expect("parse");

        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].database_id, 1);
        assert_eq!(parsed[1].database_id, 2);
    }

    #[test]
    fn queued_runs_parse_github_api_shape() {
        let parsed = super::parse_queued_runs(
            r#"{"workflow_runs":[{"id":555,"name":"CI","head_branch":"feat/x","event":"pull_request","created_at":"2026-04-23T12:00:00Z","run_started_at":"2026-04-23T12:05:00Z","html_url":"https://example/run/555","path":".github/workflows/ci.yml"}]}"#,
        )
        .expect("parse");

        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].database_id, 555);
        assert_eq!(parsed[0].path, ".github/workflows/ci.yml");
        assert_eq!(parsed[0].event, "pull_request");
        // P1: `run_started_at` is captured so the reaper can age in_progress
        // runs from execution start, not creation time.
        assert_eq!(
            parsed[0].run_started_at.as_deref(),
            Some("2026-04-23T12:05:00Z")
        );
    }

    #[test]
    fn queued_runs_parse_without_run_started_at() {
        // P1: a still-queued run has no `run_started_at`; it must parse as
        // `None` rather than an empty string, so the reaper's null check works.
        let parsed = super::parse_queued_runs(
            r#"{"workflow_runs":[{"id":7,"name":"CI","head_branch":"main","created_at":"2026-04-23T12:00:00Z","path":".github/workflows/ci.yml"}]}"#,
        )
        .expect("parse");

        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].run_started_at, None);
    }

    #[test]
    fn runs_query_path_paginates_with_full_page_size() {
        // P2: paginated listers must request a full RUNS_API_PAGE_SIZE page at
        // an explicit page number — and never emit the literal backticks that
        // the pre-fix code shipped (`per_page=100` as a quoted token).
        let page2 = super::runs_query_path("owner/repo", "queued", None, 100, Some(2));
        assert_eq!(
            page2,
            "repos/owner/repo/actions/runs?status=queued&per_page=100&page=2"
        );
        assert!(!page2.contains('`'), "URL must not contain backticks");

        let page1 = super::runs_query_path("owner/repo", "in_progress", None, 100, Some(1));
        assert_eq!(
            page1,
            "repos/owner/repo/actions/runs?status=in_progress&per_page=100&page=1"
        );
    }

    #[test]
    fn runs_query_path_single_shot_uses_limit_and_no_page() {
        // The non-paginated form keeps `per_page=<limit>` and omits `page=`.
        let path = super::runs_query_path("owner/repo", "queued", None, 25, None);
        assert_eq!(
            path,
            "repos/owner/repo/actions/runs?status=queued&per_page=25"
        );
        assert!(!path.contains("&page="));
    }

    #[test]
    fn runs_query_path_appends_encoded_branch() {
        // Branch filtering survives pagination and is percent-encoded.
        let path = super::runs_query_path("owner/repo", "queued", Some("feat/a b"), 100, Some(3));
        assert!(
            path.starts_with(
                "repos/owner/repo/actions/runs?status=queued&per_page=100&page=3&branch="
            ),
            "got {path}"
        );
        assert!(
            path.contains("feat/a%20b"),
            "branch must be encoded: {path}"
        );
    }

    #[test]
    fn run_metadata_parses_workflow_file_and_ref() {
        let parsed = super::parse_run_metadata(
            r#"{"path":".github/workflows/ci.yml","head_branch":"feat/x","name":"CI","status":"queued"}"#,
        )
        .expect("parse");

        assert_eq!(parsed.path, ".github/workflows/ci.yml");
        assert_eq!(parsed.head_branch, "feat/x");
    }
}
