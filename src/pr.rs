//! Pull request shell boundary used by `ship`.

use std::error::Error;
use std::ffi::OsString;
use std::fmt::{self, Display, Formatter};
use std::path::Path;
use std::process::Command;

use serde_json::Value;

use crate::config::{LoadedConfig, ProjectLayerSource};
use crate::gh::{GhAuthPolicy, GhClient, GhSupervision};
use crate::identity::RuntimeMode;

mod generated_paths;
mod size;

use generated_paths::Declarations;
pub(crate) use size::Comparison as SizeComparison;
pub use size::{changed_line_count, changed_line_count_with_policy};

/// GitHub pull request metadata needed by ship orchestration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PrInfo {
    /// Pull request number.
    pub number: u64,
    /// Pull request URL.
    pub url: String,
    /// Pull request title.
    pub title: String,
    /// Pull request state.
    pub state: String,
    /// Head branch name.
    pub branch: String,
    /// Base branch name.
    pub base: String,
}

/// Pull request metadata plus the exact immutable head needed for submission guards.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PrCheckoutInfo {
    pub(crate) info: PrInfo,
    pub(crate) head_sha: String,
}

/// Error returned by PR shell helpers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PrError {
    message: String,
}

/// Most changed files the fleet reviewer's packet holds; the limit is
/// `FILE_LIMIT` in fleet-handbook `scripts/pass-runner/review-workspace.py`.
pub const REVIEW_FILE_LIMIT: usize = 150;

/// Exclusions every policy keeps. A configured `exclude_globs` adds to these and
/// never replaces them, so a base policy that names one extra glob still
/// excludes vendored paths and minified files.
const BUILTIN_EXCLUDE_GLOBS: &[&str] = &[
    "**/Cargo.lock",
    "**/package-lock.json",
    "**/yarn.lock",
    "**/pnpm-lock.yaml",
    "**/*.lock",
    "**/*.min.*",
    "vendor/**",
    "vendored/**",
    "**/fixtures/**",
    "**/testdata/**",
];

fn size_rule(policy: &PrSizePolicy) -> String {
    format!(
        "One concern per PR. Over {} counted lines, split the change into a stack; over {} it is refused.",
        policy.warn_threshold, policy.refuse_threshold
    )
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Repository policy for counted pull-request lines.
pub struct PrSizePolicy {
    /// Count above which Shipyard suggests a stack.
    pub warn_threshold: usize,
    /// Count above which opening a pull request is refused.
    pub refuse_threshold: usize,
    /// Repository-relative globs omitted from the count.
    pub exclude_globs: Vec<String>,
    /// Canonical repositories allowed to exceed the refusal threshold.
    pub exempt_repositories: Vec<String>,
}

/// Result of the cheap size check that runs before validation or claim work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrSizeStatus {
    /// The measured diff is within the configured refusal threshold.
    Pass {
        /// Counted additions and deletions.
        count: usize,
    },
    /// The measured diff must be split before any expensive work starts.
    NeedsSplit {
        /// Counted additions and deletions.
        count: usize,
        /// Configured refusal threshold that the count exceeded.
        refusal_threshold: usize,
    },
    /// The reviewer cannot accept the measured number of changed files.
    TooManyFiles {
        /// Counted additions and deletions.
        count: usize,
        /// Number of changed paths, including excluded generated files.
        files: usize,
        /// Maximum number of paths the reviewer accepts.
        file_limit: usize,
    },
}

impl Default for PrSizePolicy {
    fn default() -> Self {
        Self {
            warn_threshold: 400,
            refuse_threshold: 1_000,
            exclude_globs: BUILTIN_EXCLUDE_GLOBS
                .iter()
                .map(|glob| (*glob).to_owned())
                .collect(),
            exempt_repositories: Vec::new(),
        }
    }
}

impl PrSizePolicy {
    /// Load the policy from sources the pull request cannot edit: the machine-global
    /// configuration and the tracked project file as committed at `origin/<base>`.
    /// The working tree's project file and the local overlay are never read, so a
    /// branch cannot widen `exclude_globs`, raise a threshold or exempt its repository
    /// in the same change it is measured on. A base without the file, or one that
    /// cannot be read, gets the machine-global layer and defaults.
    pub fn from_base_ref(config: &LoadedConfig, cwd: &Path, base: &str) -> Result<Self, PrError> {
        load_base_policy(config, cwd, base).map(|(policy, _)| policy)
    }

    /// Load the policy from `[pr.size]` of an already-resolved configuration,
    /// applying safe defaults.
    pub fn from_config(config: &LoadedConfig) -> Result<Self, PrError> {
        let mut policy = Self::default();
        let Some(table) = config.get("pr.size").and_then(toml::Value::as_table) else {
            return Ok(policy);
        };
        let read_positive = |name: &str, default: usize| -> Result<usize, PrError> {
            match table.get(name) {
                None => Ok(default),
                Some(value) => value
                    .as_integer()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n > 0)
                    .ok_or_else(|| {
                        PrError::new(format!("[pr.size] {name} must be a positive integer"))
                    }),
            }
        };
        policy.warn_threshold = read_positive(
            "warn_threshold",
            read_positive("warn_lines", policy.warn_threshold)?,
        )?;
        policy.refuse_threshold = read_positive(
            "refuse_threshold",
            read_positive("refuse_lines", policy.refuse_threshold)?,
        )?;
        if policy.refuse_threshold <= policy.warn_threshold {
            return Err(PrError::new(
                "[pr.size] refuse_threshold must exceed warn_threshold",
            ));
        }
        if let Some(value) = table.get("exclude_globs") {
            let configured = value
                .as_array()
                .ok_or_else(|| PrError::new("[pr.size] exclude_globs must be an array of strings"))?
                .iter()
                .map(|value| {
                    value.as_str().map(str::to_owned).ok_or_else(|| {
                        PrError::new("[pr.size] exclude_globs must contain only strings")
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            for glob in configured {
                if !policy.exclude_globs.contains(&glob) {
                    policy.exclude_globs.push(glob);
                }
            }
        }
        if let Some(value) = table
            .get("exempt_repositories")
            .or_else(|| table.get("exempt_repos"))
        {
            policy.exempt_repositories = value
                .as_array()
                .ok_or_else(|| {
                    PrError::new("[pr.size] exempt_repositories must be an array of strings")
                })?
                .iter()
                .map(|value| {
                    value.as_str().map(str::to_owned).ok_or_else(|| {
                        PrError::new("[pr.size] exempt_repositories must contain only strings")
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
        }
        Ok(policy)
    }
}

fn load_base_policy(
    config: &LoadedConfig,
    cwd: &Path,
    base: &str,
) -> Result<(PrSizePolicy, Declarations), PrError> {
    let base_sha = size::resolve_commit(cwd, &format!("refs/remotes/origin/{base}"))?;
    load_policy_at(config, cwd, &base_sha)
}

fn load_policy_at(
    config: &LoadedConfig,
    cwd: &Path,
    base: &str,
) -> Result<(PrSizePolicy, Declarations), PrError> {
    let mut trusted = config.clone();
    trusted.local_dir = None;
    // Both runtime modes track the project file in the same directory.
    let (layered, source, project) =
        trusted.with_project_table_at_ref(RuntimeMode::Shipyard, cwd, base);
    let layered = match source {
        ProjectLayerSource::GitRef(_) => layered,
        ProjectLayerSource::WorkingTreeFallback { .. } => {
            LoadedConfig::load_machine_global_from_dir(config.global_dir.clone())
                .map_err(|error| PrError::new(error.to_string()))?
        }
    };
    if config.get("pr.size") != layered.get("pr.size") {
        eprintln!(
            "warning: [pr.size] in this checkout differs from {base}; the size policy is read from {base} and the machine-global config only"
        );
    }
    Ok((
        PrSizePolicy::from_config(&layered)?,
        Declarations::from_project(project.as_ref()),
    ))
}

/// Enforce and report the local pull-request size policy.
pub fn check_pr_size(
    config: &LoadedConfig,
    cwd: &Path,
    base: &str,
    stack_base: Option<u64>,
) -> Result<usize, PrError> {
    match pre_gate_size_check(config, cwd, base)? {
        PrSizeStatus::Pass { count } => Ok(count),
        PrSizeStatus::TooManyFiles { files, .. } => Err(PrError::new(format!(
            "{} No pull request was created.",
            file_limit_decision(files, false).unwrap_err()
        ))),
        PrSizeStatus::NeedsSplit {
            count,
            refusal_threshold,
        } => {
            let stack_detail = stack_base
                .map(|pr| {
                    format!(" Stack slice {pr} is also over the {refusal_threshold} line limit.")
                })
                .unwrap_or_default();
            Err(PrError::new(format!(
                "PR has {count} counted changed lines, above the configured refusal threshold of {refusal_threshold}. Split it into a stack before opening it.{stack_detail} No pull request was created."
            )))
        }
    }
}

/// Run the shared size measurement and return a machine-readable pre-gate result.
/// This performs no claim, gate, push or GitHub write.
pub fn pre_gate_size_check(
    config: &LoadedConfig,
    cwd: &Path,
    base: &str,
) -> Result<PrSizeStatus, PrError> {
    let head = size::resolve_commit(cwd, "HEAD")?;
    refresh_base(cwd, base)?;
    let comparison = SizeComparison::capture(cwd, base, &head)?;
    let status = pre_gate_size_check_at(config, cwd, &comparison)?;
    comparison.verify(cwd)?;
    Ok(status)
}

pub(crate) fn pre_gate_size_check_at(
    config: &LoadedConfig,
    cwd: &Path,
    comparison: &SizeComparison,
) -> Result<PrSizeStatus, PrError> {
    let (policy, generated) = load_policy_at(config, cwd, &comparison.base_sha)?;
    let measurement = size::measure_at(cwd, comparison, &policy, &generated)?;
    measurement.report();
    let count = measurement.lines;
    let exempt = repo_slug(cwd).is_ok_and(|repo| {
        policy
            .exempt_repositories
            .iter()
            .any(|item| item.eq_ignore_ascii_case(&repo))
    });
    if size_decision(&policy, count, exempt).is_err() {
        return Ok(PrSizeStatus::NeedsSplit {
            count,
            refusal_threshold: policy.refuse_threshold,
        });
    }
    let files = changed_file_count(cwd, comparison)?;
    if file_limit_decision(files, exempt).is_err() {
        return Ok(PrSizeStatus::TooManyFiles {
            count,
            files,
            file_limit: REVIEW_FILE_LIMIT,
        });
    }
    if count > policy.warn_threshold {
        eprintln!(
            "WARNING: PR has {count} counted changed lines. Historical first-review HOLD rates are 18% at 1-100, 39% at 101-400, 70% at 401-1,000, and 90% above 1,000. Split this change into a stack."
        );
    }
    Ok(PrSizeStatus::Pass { count })
}

/// Update `origin/<base>` so lines already merged into the base are not counted. A
/// failed fetch is reported so callers can refuse an unverified comparison.
pub(crate) fn refresh_base(cwd: &Path, base: &str) -> Result<(), PrError> {
    let refspec = format!("+refs/heads/{base}:refs/remotes/origin/{base}");
    let fetched = crate::supervised::git_supervised()
        .args(["fetch", "--quiet", "--no-tags", "origin", &refspec])
        .current_dir(cwd)
        .output()
        .is_ok_and(|output| output.status.success());
    if fetched {
        Ok(())
    } else {
        Err(PrError::new(format!(
            "unverified-size: could not refresh origin/{base}"
        )))
    }
}

fn file_limit_decision(files: usize, exempt: bool) -> Result<(), String> {
    if files > REVIEW_FILE_LIMIT && !exempt {
        return Err(format!(
            "PR changes {files} files, above the fleet reviewer's packet limit of {REVIEW_FILE_LIMIT}; the review verdict would be withheld. Split it into a stack before opening it."
        ));
    }
    Ok(())
}

/// Count every file changed against the base, which is what the reviewer packet counts.
fn changed_file_count(cwd: &Path, comparison: &SizeComparison) -> Result<usize, PrError> {
    let spec = comparison.diff();
    let output = crate::supervised::git_supervised()
        .args(["diff", "--name-only", "--no-renames", &spec])
        .current_dir(cwd)
        .output()
        .map_err(|error| PrError::new(format!("failed to list changed files: {error}")))?;
    if !output.status.success() {
        return Err(PrError::new(format!(
            "cannot list changed files: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).lines().count())
}

fn size_decision(policy: &PrSizePolicy, count: usize, exempt: bool) -> Result<(), String> {
    if count > policy.refuse_threshold && !exempt {
        return Err(format!(
            "PR has {count} counted changed lines, above the configured refusal threshold of {}. Split it into a stack before opening it.",
            policy.refuse_threshold
        ));
    }
    Ok(())
}

/// A numstat count; binary files report `-` and count as zero lines. Any other
/// non-number is an unreadable diff, which refuses rather than counting zero.
fn numstat_count(field: &str, path: &str) -> Result<usize, PrError> {
    if field == "-" {
        return Ok(0);
    }
    field.parse::<usize>().map_err(|_| {
        PrError::new(format!(
            "unreadable `git diff --numstat` count {field:?} for {path}"
        ))
    })
}

#[cfg(test)]
fn excluded_size_path(path: &str) -> bool {
    excluded_size_path_with_policy(
        Path::new("."),
        "origin/main",
        "HEAD",
        path,
        &PrSizePolicy::default(),
    )
}

fn excluded_size_path_with_policy(
    cwd: &Path,
    base_ref: &str,
    head: &str,
    path: &str,
    policy: &PrSizePolicy,
) -> bool {
    excluded_by_name(path, policy)
        || is_generated_file(cwd, base_ref, head, &path.replace('\\', "/"))
}

/// Whether the size count leaves `path` out for its name alone.
pub(crate) fn excluded_by_name(path: &str, policy: &PrSizePolicy) -> bool {
    let normalized = path.replace('\\', "/");
    let lower = normalized.to_ascii_lowercase();
    policy
        .exclude_globs
        .iter()
        .any(|glob| crate::head_approval::glob_match(glob, &normalized))
        || lower.contains("/fixtures/")
        || lower.starts_with("fixtures/")
        || lower.contains("/testdata/")
        || lower.starts_with("testdata/")
        || lower.ends_with("cargo.lock")
        || lower.ends_with("package-lock.json")
        || lower.ends_with("-lock.yaml")
        || lower.ends_with("-lock.yml")
        || lower.ends_with("-lock.json")
        || lower.ends_with(".lock.hcl")
        || lower.ends_with("bun.lockb")
        || lower.ends_with("composer.lock")
        || std::path::Path::new(&lower)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
        || lower.split('/').any(|part| {
            part == "generated" || part.ends_with(".generated") || part.contains(".generated.")
        })
        || matches!(
            lower.rsplit('/').next().unwrap_or(""),
            "version" | "version.txt" | "version.json"
        )
}

/// True when the file's first lines carry a comment-anchored generator marker.
fn has_generated_marker(contents: &str) -> bool {
    contents.lines().take(3).any(|line| {
        let line = line.trim_start().to_ascii_lowercase();
        let commented = ["//", "#", "/*", "--", ";"]
            .iter()
            .any(|leader| line.starts_with(leader));
        commented
            && (line.contains("@generated")
                || (line.contains("code generated") && line.contains("do not edit")))
    })
}

fn git_show_blob(cwd: &Path, rev: &str, path: &str) -> Option<String> {
    let output = crate::supervised::git_supervised()
        .args(["show", &format!("{rev}:{path}")])
        .current_dir(cwd)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// A generated file is one whose committed header says so. A marker added to a file
/// that already existed on the base without one does not exempt its lines.
fn is_generated_file(cwd: &Path, base_ref: &str, head: &str, path: &str) -> bool {
    let Some(head) = git_show_blob(cwd, head, path) else {
        return false;
    };
    if !has_generated_marker(&head) {
        return false;
    }
    git_show_blob(cwd, base_ref, path).is_none_or(|old| has_generated_marker(&old))
}

impl PrError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    fn message(&self) -> &str {
        &self.message
    }
}

impl Display for PrError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for PrError {}

/// Push the current branch before PR lookup/create.
pub fn push_branch(cwd: &Path, branch: &str) -> Result<(), PrError> {
    push_branch_with_env(cwd, branch, std::iter::empty::<(OsString, OsString)>())
}

/// Push the current branch while extending the supervised child environment.
///
/// Callers must supply only trusted, process-local transport values. This seam
/// exists so a repository pre-push hook can consume an exact Shipyard receipt
/// without placing policy or caller-selected test expressions on the command
/// line.
pub fn push_branch_with_env(
    cwd: &Path,
    branch: &str,
    environment: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<(), PrError> {
    push_branch_internal(cwd, branch, None, environment)
}

/// Push the branch while asserting the remote head observed before the local
/// gates ran. Git refuses the push when another actor moved the branch in the
/// meantime, which makes duplicate repairs and stale repair jobs cheap no-ops.
pub(crate) fn push_branch_with_expected_head(
    cwd: &Path,
    branch: &str,
    expected_remote_head: &str,
    environment: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<(), PrError> {
    push_branch_internal(cwd, branch, Some(expected_remote_head), environment)
}

/// What [`push_branch_unless_current`] did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PushOutcome {
    Pushed,
    AlreadyCurrent,
}

/// Push like [`push_branch_with_expected_head`], unless the remote already
/// holds everything that push would send. Git runs `pre-push` even for a push
/// with no ref to update, so repeating one repeats the repository's hook over
/// a head it already let through.
///
/// Anything short of a clear "nothing to send" ends in the ordinary push.
pub(crate) fn push_branch_unless_current(
    cwd: &Path,
    branch: &str,
    expected_remote_head: &str,
    environment: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<PushOutcome, PrError> {
    let environment: Vec<_> = environment.into_iter().collect();
    if nothing_to_push(cwd, branch, expected_remote_head, &environment)
        && record_upstream(cwd, branch, &environment)
    {
        return Ok(PushOutcome::AlreadyCurrent);
    }
    push_branch_internal(cwd, branch, Some(expected_remote_head), environment)?;
    Ok(PushOutcome::Pushed)
}

/// Ask git what the push would send, against the remote as it is now. The dry
/// run reads the same push URLs, credentials and `push.*` settings as the real
/// push, which a separate `ls-remote` would not. It sends nothing, so
/// `--no-verify` leaves out a hook with nothing to judge; the real push never
/// carries that flag. `-u` stays out because its dry-run note is translated.
/// `check` makes the dry run fail when a submodule has a commit to send, where
/// `on-demand` would start a push of its own there and still report "current".
fn nothing_to_push(
    cwd: &Path,
    branch: &str,
    expected_remote_head: &str,
    environment: &[(OsString, OsString)],
) -> bool {
    let output = push_command(cwd, branch, Some(expected_remote_head), environment)
        .args(["--dry-run", "--porcelain", "--no-verify"])
        .arg("--recurse-submodules=check")
        .output();
    output.is_ok_and(|output| {
        output.status.success()
            && reports_nothing_to_push(&String::from_utf8_lossy(&output.stdout), branch)
    })
}

/// Read `git push --porcelain`: a `=` line is a ref the remote already holds.
/// Any other ref line, and any line this does not know, means "push".
fn reports_nothing_to_push(report: &str, branch: &str) -> bool {
    let current = format!("=\trefs/heads/{branch}:refs/heads/{branch}\t");
    report.lines().any(|line| line.starts_with(&current))
        && report
            .lines()
            .all(|line| line.starts_with("=\t") || line.starts_with("To ") || line == "Done")
}

/// Leave the checkout as `git push -u` would: the branch tracks `origin`, and
/// its remote-tracking ref names the pushed head.
fn record_upstream(cwd: &Path, branch: &str, environment: &[(OsString, OsString)]) -> bool {
    let local = format!("refs/heads/{branch}");
    let tracking = format!("refs/remotes/origin/{branch}");
    let git = |args: &[&str]| {
        crate::supervised::git_push_supervised(cwd)
            .envs(environment.iter().map(|(key, value)| (key, value)))
            .args(args)
            .current_dir(cwd)
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| output.stdout)
    };
    if git(&["rev-parse", "--verify", "--quiet", &tracking])
        != git(&["rev-parse", "--verify", "--quiet", &local])
    {
        // Updates the tracking ref when the configured refspec covers it.
        let _ = git(&["fetch", "--quiet", "--no-tags", "origin", &local]);
    }
    git(&["config", &format!("branch.{branch}.remote"), "origin"]).is_some()
        && git(&["config", &format!("branch.{branch}.merge"), &local]).is_some()
}

fn push_command(
    cwd: &Path,
    branch: &str,
    expected_remote_head: Option<&str>,
    environment: &[(OsString, OsString)],
) -> std::process::Command {
    // Supervised git push — sets SHIPYARD_PR_RUNNING=1 so downstream
    // pre-push hooks know this push originated from `shipyard pr`.
    let mut command = crate::supervised::git_push_supervised(cwd);
    command
        .envs(environment.iter().map(|(key, value)| (key, value)))
        .args(["push", "origin", branch]);
    if let Some(expected) = expected_remote_head {
        command.arg(format!("--force-with-lease=refs/heads/{branch}:{expected}"));
    }
    command.current_dir(cwd);
    command
}

fn push_branch_internal(
    cwd: &Path,
    branch: &str,
    expected_remote_head: Option<&str>,
    environment: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<(), PrError> {
    let environment: Vec<_> = environment.into_iter().collect();
    let child_writer_path = environment.iter().find_map(|(key, value)| {
        (key == crate::writer_domain_lease::CHILD_WRITER_PATH_ENV)
            .then(|| std::path::PathBuf::from(value))
    });
    let mut command = push_command(cwd, branch, expected_remote_head, &environment);
    command.arg("-u");
    let mut command = if let Some(path) = child_writer_path {
        crate::writer_domain_lease::guarded_child_command(&command, &path)
            .map_err(|error| PrError::new(format!("git push guardian failed to start: {error}")))?
    } else {
        command
    };
    let output = command
        .output()
        .map_err(|error| PrError::new(format!("git push failed to start: {error}")))?;
    if output.status.success() {
        return Ok(());
    }
    Err(PrError::new(format!(
        "git push failed: {}",
        stderr_or_stdout(&output)
    )))
}

/// Git configuration, as `GIT_CONFIG_*` environment, that makes a push to
/// github.com authenticate through `shipyard auth git-credential` (an App token
/// covering only the pushed repository) over HTTPS, whatever credentials the
/// host's own git config holds. Empty unless the machine-global
/// `git_credential.shipyard_push` is true.
pub fn scoped_push_environment(global_dir: &Path) -> Result<Vec<(OsString, OsString)>, PrError> {
    let config = LoadedConfig::load_machine_global_from_dir(global_dir.to_path_buf())
        .map_err(|error| PrError::new(error.to_string()))?;
    match config.get("git_credential.shipyard_push") {
        None | Some(toml::Value::Boolean(false)) => return Ok(Vec::new()),
        Some(toml::Value::Boolean(true)) => {}
        Some(_) => {
            return Err(PrError::new(
                "machine-global git_credential.shipyard_push must be a boolean",
            ));
        }
    }
    let binary = std::env::current_exe()
        .map_err(|error| PrError::new(format!("cannot locate the shipyard binary: {error}")))?;
    let helper = format!(
        "!{} --global-dir {} auth git-credential",
        shell_single_quote(&binary.to_string_lossy())?,
        shell_single_quote(&global_dir.to_string_lossy())?,
    );
    let entries = [
        ("url.https://github.com/.insteadOf", "git@github.com:"),
        ("url.https://github.com/.insteadOf", "ssh://git@github.com/"),
        // The empty helper drops every inherited one, such as a personal
        // `gh auth git-credential`, before adding the scoped helper.
        ("credential.https://github.com.helper", ""),
        ("credential.https://github.com.helper", helper.as_str()),
        ("credential.https://github.com.useHttpPath", "true"),
        ("credential.interactive", "never"),
    ];
    let mut environment = vec![(
        OsString::from("GIT_CONFIG_COUNT"),
        OsString::from(entries.len().to_string()),
    )];
    for (index, (key, value)) in entries.iter().enumerate() {
        environment.push((format!("GIT_CONFIG_KEY_{index}").into(), (*key).into()));
        environment.push((format!("GIT_CONFIG_VALUE_{index}").into(), (*value).into()));
    }
    environment.push(("GIT_TERMINAL_PROMPT".into(), "0".into()));
    Ok(environment)
}

fn shell_single_quote(value: &str) -> Result<String, PrError> {
    if value.contains('\'') || value.chars().any(char::is_control) {
        return Err(PrError::new(format!(
            "cannot pass {value:?} to git's credential helper shell"
        )));
    }
    Ok(format!("'{value}'"))
}

/// Find the first open PR for `branch`.
pub fn find_pr_for_branch(
    config: &LoadedConfig,
    cwd: &Path,
    gh_command: Option<&Path>,
    branch: &str,
) -> Result<Option<PrInfo>, PrError> {
    let client = gh_client(config)?;
    let output = gh(&client, cwd, gh_command)?
        .args([
            "pr",
            "list",
            "--head",
            branch,
            "--state",
            "open",
            "--limit",
            "1",
            "--json",
            PR_JSON_FIELDS,
        ])
        .current_dir(cwd)
        .output()
        .map_err(|error| PrError::new(format!("gh pr list failed to start: {error}")))?;
    if !output.status.success() {
        let message = stderr_or_stdout(&output);
        if is_graphql_rate_limited(&message) {
            report_rate_limit_fallback_with_client(&client, "gh pr list", cwd);
            return find_pr_for_branch_rest(&client, cwd, gh_command, branch);
        }
        return Err(PrError::new(format!("gh pr list failed: {message}")));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_pr_list(&text)
}

/// Find an open PR for an exact head SHA and base branch, regardless of the
/// source branch name. A unique match is safe to reuse; duplicate matches are
/// refused so callers cannot attach work to an ambiguous PR.
pub fn find_pr_for_head(
    config: &LoadedConfig,
    cwd: &Path,
    gh_command: Option<&Path>,
    base: &str,
    head_sha: &str,
) -> Result<Option<PrInfo>, PrError> {
    let client = gh_client(config)?;
    let output = gh(&client, cwd, gh_command)?
        .args([
            "pr",
            "list",
            "--base",
            base,
            "--state",
            "open",
            "--limit",
            "100",
            "--json",
            PR_JSON_FIELDS,
        ])
        .current_dir(cwd)
        .output()
        .map_err(|error| PrError::new(format!("gh pr list failed to start: {error}")))?;
    if !output.status.success() {
        let message = stderr_or_stdout(&output);
        if is_graphql_rate_limited(&message) {
            report_rate_limit_fallback_with_client(&client, "gh pr list", cwd);
            return find_pr_for_head_rest(&client, cwd, gh_command, base, head_sha);
        }
        return Err(PrError::new(format!("gh pr list failed: {message}")));
    }
    let value = serde_json::from_slice::<Value>(&output.stdout)
        .map_err(|error| PrError::new(format!("failed to parse gh pr list JSON: {error}")))?;
    select_unique_head_match(&value, base, head_sha)
}

fn find_pr_for_head_rest(
    client: &GhClient,
    cwd: &Path,
    gh_command: Option<&Path>,
    base: &str,
    head_sha: &str,
) -> Result<Option<PrInfo>, PrError> {
    let repo = repo_slug(cwd)?;
    let endpoint = format!(
        "repos/{repo}/pulls?base={}&state=open&per_page=100",
        url_encode(base)
    );
    let output = gh(client, cwd, gh_command)?
        .args(["api", "-X", "GET"])
        .arg(&endpoint)
        .output()
        .map_err(|error| PrError::new(format!("gh REST PR lookup failed to start: {error}")))?;
    if !output.status.success() {
        return Err(PrError::new(format!(
            "gh REST PR lookup failed after GraphQL rate limit: {}",
            stderr_or_stdout(&output)
        )));
    }
    let value = serde_json::from_slice::<Value>(&output.stdout)
        .map_err(|error| PrError::new(format!("failed to parse REST PR list JSON: {error}")))?;
    let items = value
        .as_array()
        .ok_or_else(|| PrError::new("REST PR list JSON was not an array"))?;
    let matches = items
        .iter()
        .filter(|item| {
            item.get("head")
                .and_then(|head| head.get("sha"))
                .and_then(Value::as_str)
                == Some(head_sha)
                && item
                    .get("base")
                    .and_then(|base| base.get("ref"))
                    .and_then(Value::as_str)
                    == Some(base)
        })
        .map(parse_pr_rest_value)
        .collect::<Result<Vec<_>, _>>()?;
    match matches.as_slice() {
        [] => Ok(None),
        [info] => Ok(Some(info.clone())),
        _ => Err(PrError::new(format!(
            "multiple open PRs match base {base:?} and head {head_sha}; refusing ambiguous reuse"
        ))),
    }
}

fn select_unique_head_match(
    value: &Value,
    base: &str,
    head_sha: &str,
) -> Result<Option<PrInfo>, PrError> {
    let items = value
        .as_array()
        .ok_or_else(|| PrError::new("gh pr list JSON was not an array"))?;
    let matches = items
        .iter()
        .filter(|item| {
            item.get("headRefOid").and_then(Value::as_str) == Some(head_sha)
                && item.get("baseRefName").and_then(Value::as_str) == Some(base)
        })
        .map(parse_pr_value)
        .collect::<Result<Vec<_>, _>>()?;
    match matches.as_slice() {
        [] => Ok(None),
        [info] => Ok(Some(info.clone())),
        _ => Err(PrError::new(format!(
            "multiple open PRs match base {base:?} and head {head_sha}; refusing ambiguous reuse"
        ))),
    }
}

/// The text a pull request opens with.
#[derive(Clone, Copy, Debug)]
pub enum PrBody<'a> {
    /// Built from the commits; the size note is added.
    Composed(&'a str),
    /// Written by the caller; sent as it is.
    Given(&'a str),
}

/// Create a PR and normalize its metadata through `gh pr view`.
pub fn create_pr(
    config: &LoadedConfig,
    cwd: &Path,
    gh_command: Option<&Path>,
    branch: &str,
    base: &str,
    title: &str,
    body: PrBody<'_>,
) -> Result<PrInfo, PrError> {
    let comparison = SizeComparison::capture(cwd, base, "HEAD")?;
    let (policy, generated) = load_policy_at(config, cwd, &comparison.base_sha)?;
    // An unreadable diff refuses: a pull request is never opened without its
    // size having been measured against the trusted policy.
    let count = size::measure_at(cwd, &comparison, &policy, &generated)?;
    comparison.verify(cwd)?;
    let body = match body {
        PrBody::Composed(text) => format!("{text}{}", size::size_guidance(&count, &policy)),
        PrBody::Given(text) => text.to_owned(),
    };
    count.report();
    eprintln!("▸ PR size: {} changed lines", count.lines);
    let client = gh_client(config)?;
    let output = gh(&client, cwd, gh_command)?
        .args([
            "pr", "create", "--head", branch, "--base", base, "--title", title, "--body", &body,
        ])
        .output()
        .map_err(|error| PrError::new(format!("gh pr create failed to start: {error}")))?;
    if !output.status.success() {
        let message = stderr_or_stdout(&output);
        let message = if message.is_empty() {
            format!(
                "process exited with status {} and produced no diagnostic",
                output.status
            )
        } else {
            message
        };
        if is_graphql_rate_limited(&message) {
            report_graphql_pr_create_fallback_with_client(&client, &message, cwd);
            return create_pr_rest(&client, cwd, gh_command, branch, base, title, &body);
        }
        if is_graphql_pr_create_integration_blocked(&message) {
            report_graphql_pr_create_fallback_with_client(&client, &message, cwd);
            return match create_pr_rest(&client, cwd, gh_command, branch, base, title, &body) {
                Ok(info) => Ok(info),
                Err(error) if is_integration_blocked(error.message()) => {
                    create_pr_with_ambient_gh(&client, cwd, gh_command, branch, base, title, &body)
                }
                Err(error) => Err(error),
            };
        }
        return Err(PrError::new(format!("gh pr create failed: {message}")));
    }
    let selector = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if selector.is_empty() {
        return Err(PrError::new("gh pr create did not print a PR URL"));
    }
    get_pr_status_with_client(&client, cwd, gh_command, &selector)
}

/// Close a pull request whose head was not checked before creation.
pub(crate) fn quarantine_unchecked_pr(
    config: &LoadedConfig,
    cwd: &Path,
    gh_command: Option<&Path>,
    info: &PrInfo,
    reason: &str,
) -> Result<(), PrError> {
    let client = gh_client(config)?;
    let selector = info.number.to_string();
    let mut last_close_error = None;
    for _ in 0..3 {
        // A command that cannot be prepared or started is a failed attempt like
        // any other: the retry, state re-check, and draft fence still have to run.
        let attempt = gh(&client, cwd, gh_command)
            .map_err(|error| error.to_string())
            .and_then(|mut command| {
                command
                    .args(["pr", "close", &selector, "--comment", reason])
                    .output()
                    .map_err(|error| format!("gh pr close failed to start: {error}"))
            });
        match attempt {
            Ok(output) if output.status.success() => {
                // A zero exit is an acknowledgement, not proof: read the PR back.
                let closed = get_pr_status_with_client(&client, cwd, gh_command, &selector)
                    .is_ok_and(|pr| !pr.state.eq_ignore_ascii_case("OPEN"));
                if closed {
                    return Ok(());
                }
                last_close_error =
                    Some("gh pr close succeeded but the PR still reads OPEN".to_owned());
            }
            Ok(output) => last_close_error = Some(stderr_or_stdout(&output)),
            Err(error) => last_close_error = Some(error),
        }
    }

    let state = get_pr_status_with_client(&client, cwd, gh_command, &selector);
    if state
        .as_ref()
        .is_ok_and(|pr| !pr.state.eq_ignore_ascii_case("OPEN"))
    {
        return Ok(());
    }

    let draft_error = gh(&client, cwd, gh_command)
        .map_err(|error| error.to_string())
        .and_then(|mut command| {
            command
                .args(["pr", "ready", &selector, "--undo"])
                .output()
                .map_err(|error| format!("gh pr ready --undo failed to start: {error}"))
        })
        .and_then(|output| {
            if output.status.success() {
                Ok(())
            } else {
                Err(format!(
                    "gh pr ready --undo failed: {}",
                    stderr_or_stdout(&output)
                ))
            }
        })
        .and_then(
            |()| match pr_is_draft(&client, cwd, gh_command, &selector) {
                Ok(true) => Ok(()),
                Ok(false) => Err("the PR still reads ready for review".to_owned()),
                Err(error) => Err(format!("the draft state could not be read back: {error}")),
            },
        )
        .err();
    let state_error = state.err().map_or_else(
        || "the PR is still open".to_owned(),
        |error| error.to_string(),
    );
    Err(PrError::new(format!(
        "unchecked pull request {} ({}) remains open after 3 close attempts ({}) and state re-check ({state_error}); draft fence{}; it must be closed by hand",
        info.number,
        info.url,
        last_close_error.unwrap_or_else(|| "unknown close failure".to_owned()),
        draft_error.map_or_else(
            || " applied".to_owned(),
            |error| format!(" failed ({error})"),
        ),
    )))
}

/// Read whether a PR is currently a draft.
fn pr_is_draft(
    client: &GhClient,
    cwd: &Path,
    gh_command: Option<&Path>,
    selector: &str,
) -> Result<bool, String> {
    let output = gh(client, cwd, gh_command)
        .map_err(|error| error.to_string())?
        .args(["pr", "view", selector, "--json", "isDraft"])
        .output()
        .map_err(|error| format!("gh pr view failed to start: {error}"))?;
    if !output.status.success() {
        return Err(stderr_or_stdout(&output));
    }
    serde_json::from_slice::<Value>(&output.stdout)
        .map_err(|error| format!("unreadable gh pr view JSON: {error}"))?
        .get("isDraft")
        .and_then(Value::as_bool)
        .ok_or_else(|| "gh pr view did not report isDraft".to_owned())
}

/// Return normalized PR metadata for a PR selector.
pub fn get_pr_status(
    config: &LoadedConfig,
    cwd: &Path,
    gh_command: Option<&Path>,
    selector: &str,
) -> Result<PrInfo, PrError> {
    let client = gh_client(config)?;
    get_pr_status_with_client(&client, cwd, gh_command, selector)
}

/// Return normalized PR metadata plus its exact live head SHA.
pub(crate) fn get_pr_checkout_status(
    config: &LoadedConfig,
    cwd: &Path,
    gh_command: Option<&Path>,
    selector: &str,
) -> Result<PrCheckoutInfo, PrError> {
    let client = gh_client(config)?;
    let output = gh(&client, cwd, gh_command)?
        .args(["pr", "view", selector, "--json", PR_CHECKOUT_JSON_FIELDS])
        .output()
        .map_err(|error| PrError::new(format!("gh pr view failed to start: {error}")))?;
    if !output.status.success() {
        let message = stderr_or_stdout(&output);
        if is_graphql_rate_limited(&message) {
            report_rate_limit_fallback_with_client(&client, "gh pr view", cwd);
            return get_pr_checkout_status_rest(&client, cwd, gh_command, selector);
        }
        return Err(PrError::new(format!("gh pr view failed: {message}")));
    }
    parse_pr_checkout_info(&String::from_utf8_lossy(&output.stdout))
}

fn get_pr_status_with_client(
    client: &GhClient,
    cwd: &Path,
    gh_command: Option<&Path>,
    selector: &str,
) -> Result<PrInfo, PrError> {
    let output = gh(client, cwd, gh_command)?
        .args(["pr", "view", selector, "--json", PR_JSON_FIELDS])
        .output()
        .map_err(|error| PrError::new(format!("gh pr view failed to start: {error}")))?;
    if !output.status.success() {
        let message = stderr_or_stdout(&output);
        if is_graphql_rate_limited(&message) {
            report_rate_limit_fallback_with_client(client, "gh pr view", cwd);
            return get_pr_status_rest(client, cwd, gh_command, selector);
        }
        return Err(PrError::new(format!("gh pr view failed: {message}")));
    }
    parse_pr_info(&String::from_utf8_lossy(&output.stdout))
}

const PR_JSON_FIELDS: &str = "number,url,title,state,headRefName,headRefOid,baseRefName";
const PR_CHECKOUT_JSON_FIELDS: &str = "number,url,title,state,headRefName,headRefOid,baseRefName";

fn gh_client(config: &LoadedConfig) -> Result<GhClient, PrError> {
    // Build the gh client from the caller's already-resolved config (not a
    // fresh `from_cwd` read of the real global dir) so PR creation honors the
    // same `[github.auth]` the rest of the ship used — and so tests that pass an
    // isolated config don't pick up the operator's global GitHub App auth.
    GhClient::from_loaded_config(config)
        .map_err(|error| PrError::new(format!("github auth config failed: {error}")))
}

fn gh(client: &GhClient, cwd: &Path, gh_command: Option<&Path>) -> Result<Command, PrError> {
    gh_with_policy(client, cwd, gh_command, GhAuthPolicy::Default)
}

fn gh_with_policy(
    client: &GhClient,
    cwd: &Path,
    gh_command: Option<&Path>,
    auth_policy: GhAuthPolicy,
) -> Result<Command, PrError> {
    client
        .prepare_command(cwd, gh_command, GhSupervision::Supervised, auth_policy)
        .map_err(|error| PrError::new(format!("gh command preparation failed: {error}")))
}

fn stderr_or_stdout(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if !stderr.is_empty() {
        return stderr;
    }
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn parse_pr_list(text: &str) -> Result<Option<PrInfo>, PrError> {
    let value = serde_json::from_str::<Value>(text)
        .map_err(|error| PrError::new(format!("failed to parse gh pr list JSON: {error}")))?;
    let Some(items) = value.as_array() else {
        return Err(PrError::new("gh pr list JSON was not an array"));
    };
    items.first().map(parse_pr_value).transpose()
}

fn find_pr_for_branch_rest(
    client: &GhClient,
    cwd: &Path,
    gh_command: Option<&Path>,
    branch: &str,
) -> Result<Option<PrInfo>, PrError> {
    let repo = repo_slug(cwd)?;
    let owner = repo
        .split('/')
        .next()
        .filter(|owner| !owner.is_empty())
        .ok_or_else(|| PrError::new(format!("could not derive owner from repo {repo:?}")))?;
    // Build a query-string URL so `gh api` issues a GET. Passing `-f`
    // without `-X GET` makes gh send the parameters as a request body
    // and switch to POST against `repos/:r/pulls` — which is the
    // *create-PR* endpoint. GitHub then 422s on missing `base`, which
    // is the symptom captured in #282. Force GET semantics explicitly.
    let head = format!("{owner}:{branch}");
    let endpoint = format!(
        "repos/{repo}/pulls?head={}&state=open&per_page=1",
        url_encode(&head)
    );
    let args = vec![
        "api".to_owned(),
        "-X".to_owned(),
        "GET".to_owned(),
        endpoint,
    ];
    let output = gh(client, cwd, gh_command)?
        .args(args)
        .output()
        .map_err(|error| PrError::new(format!("gh REST PR lookup failed to start: {error}")))?;
    if !output.status.success() {
        return Err(PrError::new(format!(
            "gh REST PR lookup failed after GraphQL rate limit: {}",
            stderr_or_stdout(&output)
        )));
    }
    parse_pr_rest_list(&String::from_utf8_lossy(&output.stdout))
}

fn create_pr_rest(
    client: &GhClient,
    cwd: &Path,
    gh_command: Option<&Path>,
    branch: &str,
    base: &str,
    title: &str,
    body: &str,
) -> Result<PrInfo, PrError> {
    let repo = repo_slug(cwd)?;
    let endpoint = format!("repos/{repo}/pulls");
    let args = vec![
        "api".to_owned(),
        "-X".to_owned(),
        "POST".to_owned(),
        endpoint,
        "-f".to_owned(),
        format!("title={title}"),
        "-f".to_owned(),
        format!("head={branch}"),
        "-f".to_owned(),
        format!("base={base}"),
        "-f".to_owned(),
        format!("body={body}"),
    ];
    let output = gh(client, cwd, gh_command)?
        .args(args)
        .output()
        .map_err(|error| PrError::new(format!("gh REST PR create failed to start: {error}")))?;
    if !output.status.success() {
        return Err(PrError::new(format!(
            "gh pr create hit GraphQL rate limit, then REST fallback failed: {}",
            stderr_or_stdout(&output)
        )));
    }
    parse_pr_rest_info(&String::from_utf8_lossy(&output.stdout))
}

fn create_pr_with_ambient_gh(
    client: &GhClient,
    cwd: &Path,
    gh_command: Option<&Path>,
    branch: &str,
    base: &str,
    title: &str,
    body: &str,
) -> Result<PrInfo, PrError> {
    let _ = crate::writer_domain_lease::write_stderr(format_args!(
        "shipyard: GitHub App token cannot create this pull request through GraphQL or REST. Falling back to ambient gh auth for PR creation only."
    ));
    let output = gh_with_policy(client, cwd, gh_command, GhAuthPolicy::AmbientOnly)?
        .args([
            "pr", "create", "--head", branch, "--base", base, "--title", title, "--body", body,
        ])
        .output()
        .map_err(|error| PrError::new(format!("ambient gh pr create failed to start: {error}")))?;
    if !output.status.success() {
        return Err(PrError::new(format!(
            "ambient gh pr create failed after GitHub App fallback was blocked: {}",
            stderr_or_stdout(&output)
        )));
    }
    let selector = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if selector.is_empty() {
        return Err(PrError::new("ambient gh pr create did not print a PR URL"));
    }
    get_pr_status_with_client(client, cwd, gh_command, &selector)
}

fn get_pr_status_rest(
    client: &GhClient,
    cwd: &Path,
    gh_command: Option<&Path>,
    selector: &str,
) -> Result<PrInfo, PrError> {
    let repo = repo_slug(cwd)?;
    let number = selector_pr_number(selector)
        .ok_or_else(|| PrError::new(format!("could not parse PR selector {selector:?}")))?;
    let endpoint = format!("repos/{repo}/pulls/{number}");
    let output = gh(client, cwd, gh_command)?
        .args(["api", &endpoint])
        .output()
        .map_err(|error| PrError::new(format!("gh REST PR view failed to start: {error}")))?;
    if !output.status.success() {
        return Err(PrError::new(format!(
            "gh REST PR view failed after GraphQL rate limit: {}",
            stderr_or_stdout(&output)
        )));
    }
    parse_pr_rest_info(&String::from_utf8_lossy(&output.stdout))
}

fn get_pr_checkout_status_rest(
    client: &GhClient,
    cwd: &Path,
    gh_command: Option<&Path>,
    selector: &str,
) -> Result<PrCheckoutInfo, PrError> {
    let repo = repo_slug(cwd)?;
    let number = selector_pr_number(selector)
        .ok_or_else(|| PrError::new(format!("could not parse PR selector {selector:?}")))?;
    let endpoint = format!("repos/{repo}/pulls/{number}");
    let output = gh(client, cwd, gh_command)?
        .args(["api", &endpoint])
        .output()
        .map_err(|error| PrError::new(format!("gh REST PR view failed to start: {error}")))?;
    if !output.status.success() {
        return Err(PrError::new(format!(
            "gh REST PR view failed after GraphQL rate limit: {}",
            stderr_or_stdout(&output)
        )));
    }
    parse_pr_checkout_rest_info(&String::from_utf8_lossy(&output.stdout))
}

fn repo_slug(cwd: &Path) -> Result<String, PrError> {
    let output = crate::supervised::git_supervised()
        .args(["config", "--get", "remote.origin.url"])
        .current_dir(cwd)
        .output()
        .map_err(|error| PrError::new(format!("git remote probe failed: {error}")))?;
    if !output.status.success() {
        return Err(PrError::new(format!(
            "git remote probe failed: {}",
            stderr_or_stdout(&output)
        )));
    }
    let remote = String::from_utf8_lossy(&output.stdout);
    parse_github_remote_slug(remote.trim()).ok_or_else(|| {
        PrError::new(format!(
            "remote.origin.url is not a supported GitHub remote: {}",
            remote.trim()
        ))
    })
}

/// Minimal percent-encoder for query-string values used by REST fallbacks.
/// Encodes the characters `gh api` needs us to escape (`:` `/` `?` `&` `=` `#`
/// and spaces) so query parameters survive without pulling in a dependency.
pub(crate) fn url_encode(value: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => out.push(ch),
            _ => {
                let mut buf = [0u8; 4];
                for byte in ch.encode_utf8(&mut buf).as_bytes() {
                    write!(&mut out, "%{byte:02X}").expect("write to String");
                }
            }
        }
    }
    out
}

fn parse_github_remote_slug(remote: &str) -> Option<String> {
    crate::gh::parse_github_remote_slug(remote)
}

fn selector_pr_number(selector: &str) -> Option<u64> {
    selector
        .trim()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .and_then(|part| part.parse::<u64>().ok())
}

/// Detect the surface-level marker of a GraphQL rate-limit exhaustion in
/// `gh` stderr. Used by `src/pr.rs` (existing) and `src/app/auto_merge_cmd.rs`
/// to opt into a REST fallback when GraphQL is at 0/5000 but REST still has
/// budget.
#[must_use]
pub(crate) fn is_graphql_rate_limited(message: &str) -> bool {
    crate::gh::is_graphql_rate_limited(message)
}

fn is_graphql_pr_create_integration_blocked(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("graphql")
        && lower.contains("resource not accessible by integration")
        && lower.contains("createpullrequest")
}

fn is_integration_blocked(message: &str) -> bool {
    message
        .to_ascii_lowercase()
        .contains("resource not accessible by integration")
}

fn report_graphql_pr_create_fallback_with_client(client: &GhClient, message: &str, cwd: &Path) {
    if is_graphql_rate_limited(message) {
        report_rate_limit_fallback_with_client(client, "gh pr create", cwd);
        return;
    }
    let _ = crate::writer_domain_lease::write_stderr(format_args!(
        "shipyard: GraphQL PR creation is unavailable for this GitHub identity. Falling back to REST."
    ));
}

/// Print a one-line user-facing notice that GraphQL is exhausted and
/// the operation is falling back to REST. Best-effort: probes
/// `gh api rate_limit` (a separate quota that does not consume
/// GraphQL budget) to surface the reset time; silently omits the
/// time if the probe fails (network glitch, gh not on PATH, etc.).
///
/// Issue #266: prior to v0.56.x the fallback happened silently so
/// users couldn't tell GraphQL had bailed. Surfacing this on stderr
/// keeps the operation succeeding while making the cost visible.
pub(crate) fn report_rate_limit_fallback_with_client(
    client: &GhClient,
    operation: &str,
    cwd: &Path,
) {
    let reset_suffix = fetch_graphql_reset_unix(client, cwd)
        .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
        .map(|dt| format!("; reset at {} UTC", dt.format("%H:%M:%S")))
        .unwrap_or_default();
    let _ = crate::writer_domain_lease::write_stderr(format_args!(
        "shipyard: GraphQL rate limit hit for {operation}{reset_suffix}. Falling back to REST."
    ));
}

/// Probe `gh api rate_limit --jq .resources.graphql.reset` for the
/// unix timestamp at which the GraphQL bucket refills. Returns None
/// if the probe fails for any reason — caller falls back to omitting
/// the reset time from its user-facing message.
///
/// `rate_limit` is in its own GitHub API quota bucket (the "shared"
/// REST core bucket), so this probe does NOT itself consume GraphQL
/// budget and is safe to call from inside a GraphQL-rate-limited
/// recovery path.
fn fetch_graphql_reset_unix(client: &GhClient, cwd: &Path) -> Option<i64> {
    let output = gh(client, cwd, None)
        .ok()?
        .args(["api", "rate_limit", "--jq", ".resources.graphql.reset"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.trim().parse::<i64>().ok()
}

fn parse_pr_rest_list(text: &str) -> Result<Option<PrInfo>, PrError> {
    let value = serde_json::from_str::<Value>(text)
        .map_err(|error| PrError::new(format!("failed to parse REST PR list JSON: {error}")))?;
    let Some(items) = value.as_array() else {
        return Err(PrError::new("REST PR list JSON was not an array"));
    };
    items.first().map(parse_pr_rest_value).transpose()
}

fn parse_pr_rest_info(text: &str) -> Result<PrInfo, PrError> {
    let value = serde_json::from_str::<Value>(text)
        .map_err(|error| PrError::new(format!("failed to parse REST PR JSON: {error}")))?;
    parse_pr_rest_value(&value)
}

fn parse_pr_checkout_rest_info(text: &str) -> Result<PrCheckoutInfo, PrError> {
    let value = serde_json::from_str::<Value>(text)
        .map_err(|error| PrError::new(format!("failed to parse REST PR JSON: {error}")))?;
    Ok(PrCheckoutInfo {
        info: parse_pr_rest_value(&value)?,
        head_sha: nested_string_field(&value, &["head", "sha"])?,
    })
}

fn parse_pr_rest_value(value: &Value) -> Result<PrInfo, PrError> {
    Ok(PrInfo {
        number: value
            .get("number")
            .and_then(Value::as_u64)
            .ok_or_else(|| PrError::new("REST PR JSON missing number"))?,
        url: string_field(value, "html_url")?,
        title: string_field(value, "title")?,
        state: string_field(value, "state")?.to_ascii_uppercase(),
        branch: nested_string_field(value, &["head", "ref"])?,
        base: nested_string_field(value, &["base", "ref"])?,
    })
}

fn parse_pr_info(text: &str) -> Result<PrInfo, PrError> {
    let value = serde_json::from_str::<Value>(text)
        .map_err(|error| PrError::new(format!("failed to parse gh pr view JSON: {error}")))?;
    parse_pr_value(&value)
}

fn parse_pr_checkout_info(text: &str) -> Result<PrCheckoutInfo, PrError> {
    let value = serde_json::from_str::<Value>(text)
        .map_err(|error| PrError::new(format!("failed to parse gh pr view JSON: {error}")))?;
    Ok(PrCheckoutInfo {
        info: parse_pr_value(&value)?,
        head_sha: string_field(&value, "headRefOid")?,
    })
}

fn parse_pr_value(value: &Value) -> Result<PrInfo, PrError> {
    Ok(PrInfo {
        number: value
            .get("number")
            .and_then(Value::as_u64)
            .ok_or_else(|| PrError::new("PR JSON missing number"))?,
        url: string_field(value, "url")?,
        title: string_field(value, "title")?,
        state: string_field(value, "state")?,
        branch: string_field(value, "headRefName")?,
        base: string_field(value, "baseRefName")?,
    })
}

fn string_field(value: &Value, field: &str) -> Result<String, PrError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| PrError::new(format!("PR JSON missing {field}")))
}

fn nested_string_field(value: &Value, path: &[&str]) -> Result<String, PrError> {
    let mut current = value;
    for field in path {
        current = current
            .get(field)
            .ok_or_else(|| PrError::new(format!("REST PR JSON missing {}", path.join("."))))?;
    }
    current
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| PrError::new(format!("REST PR JSON missing {}", path.join("."))))
}

#[cfg(test)]
mod tests {
    use super::{
        PrInfo, PrSizePolicy, PushOutcome, excluded_size_path,
        is_graphql_pr_create_integration_blocked, is_graphql_rate_limited, is_integration_blocked,
        parse_github_remote_slug, parse_pr_checkout_info, parse_pr_checkout_rest_info,
        parse_pr_info, parse_pr_list, parse_pr_rest_info, parse_pr_rest_list,
        push_branch_unless_current, push_branch_with_expected_head, reports_nothing_to_push,
        scoped_push_environment, select_unique_head_match, selector_pr_number, shell_single_quote,
        size_decision, url_encode,
    };
    use std::process::Command;

    fn write_global_config(contents: &str) -> tempfile::TempDir {
        let global = tempfile::tempdir().expect("tempdir");
        std::fs::write(global.path().join("config.toml"), contents).expect("config");
        global
    }

    #[test]
    fn scoped_push_environment_is_empty_unless_enabled() {
        for contents in ["", "[git_credential]\nshipyard_push = false\n"] {
            let global = write_global_config(contents);
            assert!(
                scoped_push_environment(global.path())
                    .expect("environment")
                    .is_empty()
            );
        }
        let global = write_global_config("[git_credential]\nshipyard_push = \"yes\"\n");
        let error = scoped_push_environment(global.path()).expect_err("non-boolean");
        assert!(error.to_string().contains("must be a boolean"));
    }

    #[test]
    fn scoped_push_environment_routes_github_through_the_scoped_helper() {
        let global = write_global_config("[git_credential]\nshipyard_push = true\n");
        let environment = scoped_push_environment(global.path()).expect("environment");
        let repo = tempfile::tempdir().expect("repo");
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .envs(environment.iter().map(|(key, value)| (key, value)))
                .output()
                .expect("git");
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).expect("utf8")
        };
        git(&["init", "-q"]);
        git(&["remote", "add", "origin", "git@github.com:owner/repo.git"]);
        assert_eq!(
            git(&["remote", "get-url", "--push", "origin"]).trim(),
            "https://github.com/owner/repo.git"
        );
        let helpers = git(&[
            "config",
            "--get-urlmatch",
            "credential.helper",
            "https://github.com/owner/repo.git",
        ]);
        let helper = helpers.trim();
        assert!(helper.starts_with("!'"), "{helper}");
        assert!(helper.ends_with(&format!(
            " --global-dir '{}' auth git-credential",
            global.path().display()
        )));
        assert_eq!(
            git(&[
                "config",
                "--get-urlmatch",
                "credential.useHttpPath",
                "https://github.com/owner/repo.git"
            ])
            .trim(),
            "true"
        );
    }

    #[test]
    fn stale_expected_head_refuses_a_duplicate_push() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bare = temp.path().join("origin.git");
        let seed = temp.path().join("seed");
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        let run = |cwd: &std::path::Path, args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git");
            assert!(output.status.success(), "{}: {:?}", args.join(" "), output);
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        run(
            temp.path(),
            &["init", "--bare", "-q", bare.to_str().unwrap()],
        );
        run(temp.path(), &["init", "-q", seed.to_str().unwrap()]);
        run(&seed, &["config", "user.email", "test@example.com"]);
        run(&seed, &["config", "user.name", "Test"]);
        std::fs::write(seed.join("README"), "base\n").expect("base");
        run(&seed, &["add", "README"]);
        run(&seed, &["commit", "-qm", "base"]);
        run(&seed, &["branch", "-M", "feature/repair"]);
        run(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
        run(&seed, &["push", "-qu", "origin", "feature/repair"]);
        run(
            temp.path(),
            &[
                "clone",
                "-q",
                bare.to_str().unwrap(),
                first.to_str().unwrap(),
            ],
        );
        run(
            temp.path(),
            &[
                "clone",
                "-q",
                bare.to_str().unwrap(),
                second.to_str().unwrap(),
            ],
        );
        for checkout in [&first, &second] {
            run(checkout, &["config", "user.email", "test@example.com"]);
            run(checkout, &["config", "user.name", "Test"]);
            run(checkout, &["switch", "-q", "feature/repair"]);
        }
        let expected = run(&first, &["rev-parse", "origin/feature/repair"]);
        std::fs::write(first.join("README"), "first\n").expect("first edit");
        run(&first, &["commit", "-qam", "first repair"]);
        std::fs::write(second.join("README"), "second\n").expect("second edit");
        run(&second, &["commit", "-qam", "duplicate repair"]);
        push_branch_with_expected_head(&first, "feature/repair", &expected, std::iter::empty())
            .expect("first repair push");
        let duplicate = push_branch_with_expected_head(
            &second,
            "feature/repair",
            &expected,
            std::iter::empty(),
        )
        .expect_err("stale lease must refuse duplicate push");
        assert!(
            duplicate.to_string().contains("stale info")
                || duplicate.to_string().contains("rejected"),
            "{duplicate}"
        );
    }

    /// A checkout on `feature/x` whose `pre-push` hook counts its runs in
    /// `hook.log`, with the branch already on a bare `origin`.
    #[cfg(unix)]
    struct PushedBranch {
        temp: tempfile::TempDir,
        repo: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl PushedBranch {
        fn new() -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            let this = Self {
                repo: temp.path().join("repo"),
                temp,
            };
            std::fs::create_dir(&this.repo).expect("repo");
            this.bare("origin.git");
            this.git(&["init", "-q", "--initial-branch=feature/x"]);
            this.git(&["config", "user.email", "test@example.com"]);
            this.git(&["config", "user.name", "Test"]);
            this.git(&["config", "commit.gpgsign", "false"]);
            this.git(&["config", "tag.gpgsign", "false"]);
            this.commit("base");
            this.git(&["remote", "add", "origin", &this.path("origin.git")]);
            this.git(&["push", "-q", "origin", "feature/x"]);
            this.git(&["config", "core.hooksPath", &this.path("hooks")]);
            std::fs::create_dir(this.temp.path().join("hooks")).expect("hooks");
            crate::test_support::write_executable_script(
                &this.temp.path().join("hooks/pre-push"),
                &format!("#!/bin/sh\necho run >> '{}'\n", this.path("hook.log")),
            );
            this
        }

        fn path(&self, name: &str) -> String {
            self.temp.path().join(name).display().to_string()
        }

        fn bare(&self, name: &str) {
            self.git(&["init", "--bare", "-q", &self.path(name)]);
        }

        fn git(&self, args: &[&str]) -> String {
            let output = Command::new("git")
                .args(args)
                .current_dir(&self.repo)
                .output()
                .expect("git");
            assert!(output.status.success(), "{}: {output:?}", args.join(" "));
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }

        fn commit(&self, message: &str) {
            self.git(&["commit", "-q", "--allow-empty", "-m", message]);
        }

        fn remote_ref(&self, remote: &str, name: &str) -> String {
            let line = self.git(&["ls-remote", &self.path(remote), name]);
            line.split_whitespace()
                .next()
                .unwrap_or_default()
                .to_owned()
        }

        fn hook_runs(&self) -> usize {
            std::fs::read_to_string(self.temp.path().join("hook.log"))
                .map_or(0, |log| log.lines().count())
        }

        /// Push with the lease `ship` would take: the remote head it reads
        /// before its local checks.
        fn push(&self) -> Result<PushOutcome, super::PrError> {
            let lease = self.remote_ref("origin.git", "refs/heads/feature/x");
            push_branch_unless_current(&self.repo, "feature/x", &lease, std::iter::empty())
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_branch_already_on_the_remote_is_not_pushed_again() {
        let branch = PushedBranch::new();
        assert_eq!(branch.push().expect("push"), PushOutcome::AlreadyCurrent);
        assert_eq!(branch.hook_runs(), 0);
        assert_eq!(
            branch.git(&["rev-parse", "--abbrev-ref", "feature/x@{upstream}"]),
            "origin/feature/x"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_skipped_push_still_refreshes_the_tracking_ref() {
        let branch = PushedBranch::new();
        branch.git(&["update-ref", "-d", "refs/remotes/origin/feature/x"]);
        assert_eq!(branch.push().expect("push"), PushOutcome::AlreadyCurrent);
        assert_eq!(
            branch.git(&["rev-parse", "refs/remotes/origin/feature/x"]),
            branch.git(&["rev-parse", "HEAD"])
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_new_commit_is_pushed_through_the_hook() {
        let branch = PushedBranch::new();
        branch.commit("more");
        assert_eq!(branch.push().expect("push"), PushOutcome::Pushed);
        assert_eq!(branch.hook_runs(), 1);
        assert_eq!(
            branch.remote_ref("origin.git", "refs/heads/feature/x"),
            branch.git(&["rev-parse", "HEAD"])
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_remote_is_read_when_pushing_not_when_the_lease_was_taken() {
        let branch = PushedBranch::new();
        let lease = branch.git(&["rev-parse", "HEAD"]);
        // Another writer moves the branch on; the stale lease and tracking ref
        // still name this checkout's head.
        branch.git(&["checkout", "-q", "--detach"]);
        branch.commit("other");
        let other = branch.git(&["rev-parse", "HEAD"]);
        branch.git(&[
            "push",
            "-q",
            "--no-verify",
            &branch.path("origin.git"),
            "HEAD:refs/heads/feature/x",
        ]);
        branch.git(&["checkout", "-q", "feature/x"]);
        let refused =
            push_branch_unless_current(&branch.repo, "feature/x", &lease, std::iter::empty())
                .expect_err("a moved branch must be refused, not taken for current");
        assert!(refused.to_string().contains("git push failed"), "{refused}");
        assert_eq!(
            branch.remote_ref("origin.git", "refs/heads/feature/x"),
            other
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_remote_read_falls_back_to_the_ordinary_push() {
        let branch = PushedBranch::new();
        let head = branch.git(&["rev-parse", "HEAD"]);
        // The first connection drops, every later one works.
        let ssh = branch.temp.path().join("ssh");
        crate::test_support::write_executable_script(
            &ssh,
            &format!(
                "#!/bin/sh\nif [ ! -e '{0}' ]; then : > '{0}'; exit 255; fi\nexec git receive-pack '{1}'\n",
                branch.path("dropped"),
                branch.path("origin.git"),
            ),
        );
        branch.git(&["config", "core.sshCommand", &branch.path("ssh")]);
        branch.git(&["remote", "set-url", "origin", "git@example.com:o/r.git"]);
        let outcome =
            push_branch_unless_current(&branch.repo, "feature/x", &head, std::iter::empty())
                .expect("push");
        assert_eq!(outcome, PushOutcome::Pushed);
        assert!(branch.temp.path().join("dropped").exists());
        assert_eq!(branch.hook_runs(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_push_with_a_tag_to_send_is_not_skipped() {
        let branch = PushedBranch::new();
        branch.git(&["config", "push.followTags", "true"]);
        branch.git(&["tag", "-a", "v1", "-m", "v1"]);
        assert_eq!(branch.push().expect("push"), PushOutcome::Pushed);
        assert!(!branch.remote_ref("origin.git", "refs/tags/v1").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_second_push_url_that_lacks_the_head_still_gets_it() {
        let branch = PushedBranch::new();
        branch.bare("mirror.git");
        for name in ["origin.git", "mirror.git"] {
            branch.git(&[
                "remote",
                "set-url",
                "--push",
                "--add",
                "origin",
                &branch.path(name),
            ]);
        }
        // The mirror lacks the branch, so the lease on origin's head cannot
        // hold there: the push is tried and says so.
        let refused = branch.push().expect_err("the mirror refuses the lease");
        assert!(refused.to_string().contains("mirror.git"), "{refused}");
    }

    #[cfg(unix)]
    #[test]
    fn a_submodule_commit_that_is_not_on_its_remote_is_still_sent() {
        let branch = PushedBranch::new();
        branch.bare("lib.git");
        branch.git(&["config", "push.recurseSubmodules", "on-demand"]);
        let lib = branch.path("repo/lib");
        let in_lib = |args: &[&str]| branch.git(&[&["-C", lib.as_str()], args].concat());
        let commit_lib = |message: &str| {
            in_lib(&["commit", "-q", "--allow-empty", "-m", message]);
            branch.git(&["add", "lib"]);
            branch.commit(message);
        };
        // Git pushes the submodule's branch of the same name.
        branch.git(&["init", "-q", "--initial-branch=feature/x", &lib]);
        for (key, value) in [
            ("user.email", "test@example.com"),
            ("user.name", "Test"),
            ("commit.gpgsign", "false"),
        ] {
            in_lib(&["config", key, value]);
        }
        in_lib(&["commit", "-q", "--allow-empty", "-m", "lib"]);
        in_lib(&["remote", "add", "origin", &branch.path("lib.git")]);
        in_lib(&["push", "-q", "-u", "origin", "feature/x"]);
        std::fs::write(
            branch.repo.join(".gitmodules"),
            format!(
                "[submodule \"lib\"]\n\tpath = lib\n\turl = {}\n",
                branch.path("lib.git")
            ),
        )
        .expect("gitmodules");
        branch.git(&["add", ".gitmodules", "lib"]);
        branch.commit("add lib");
        assert_eq!(branch.push().expect("push"), PushOutcome::Pushed);
        assert_eq!(branch.push().expect("push"), PushOutcome::AlreadyCurrent);

        // The branch reaches the remote by its URL, without the submodule.
        commit_lib("more");
        branch.git(&[
            "push",
            "-q",
            "--no-verify",
            "--recurse-submodules=no",
            &branch.path("origin.git"),
            "feature/x",
        ]);
        assert_eq!(branch.push().expect("push"), PushOutcome::Pushed);
        assert_eq!(
            branch.remote_ref("lib.git", "refs/heads/feature/x"),
            in_lib(&["rev-parse", "HEAD"])
        );
    }

    #[test]
    fn only_a_report_of_current_refs_means_nothing_to_push() {
        let current = "=\trefs/heads/x:refs/heads/x\t[up to date]";
        assert!(reports_nothing_to_push(
            &format!("To origin\n{current}\nDone\n"),
            "x"
        ));
        for report in [
            String::new(),
            "Done\n".to_owned(),
            "To origin\n=\trefs/heads/xy:refs/heads/xy\t[up to date]\nDone\n".to_owned(),
            "To origin\n=\trefs/tags/x:refs/tags/x\t[up to date]\nDone\n".to_owned(),
            format!("To origin\n{current}\n*\trefs/tags/v1:refs/tags/v1\t[new tag]\nDone\n"),
            format!("To origin\n{current}\n!\trefs/heads/x:refs/heads/x\t[rejected]\nDone\n"),
            format!("a line git does not print today\nTo origin\n{current}\nDone\n"),
        ] {
            assert!(!reports_nothing_to_push(&report, "x"), "{report:?}");
        }
    }

    #[test]
    fn helper_paths_with_quotes_are_refused() {
        assert!(shell_single_quote("/a/b c").is_ok());
        assert!(shell_single_quote("/a/b'c").is_err());
        assert!(shell_single_quote("/a/b\nc").is_err());
    }

    const GRAPHQL_PR: &str = r#"{
        "number": 42,
        "url": "https://github.com/o/r/pull/42",
        "title": "Fix thing",
        "state": "OPEN",
        "headRefName": "feature/test",
        "headRefOid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "baseRefName": "main"
    }"#;

    const REST_PR: &str = r#"{
        "number": 273,
        "html_url": "https://github.com/danielraffel/Shipyard/pull/273",
        "title": "REST fallback",
        "state": "open",
        "head": {"ref": "feature/rest-fallback", "sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"},
        "base": {"ref": "main"}
    }"#;

    #[test]
    fn parses_pr_view_payload() {
        let info = parse_pr_info(GRAPHQL_PR).expect("pr info");

        assert_eq!(
            info,
            PrInfo {
                number: 42,
                url: "https://github.com/o/r/pull/42".to_owned(),
                title: "Fix thing".to_owned(),
                state: "OPEN".to_owned(),
                branch: "feature/test".to_owned(),
                base: "main".to_owned(),
            }
        );
        let checkout = parse_pr_checkout_info(GRAPHQL_PR).expect("checkout info");
        assert_eq!(checkout.info, info);
        assert_eq!(checkout.head_sha, "a".repeat(40));
    }

    #[test]
    fn parses_empty_and_non_empty_pr_lists() {
        assert_eq!(parse_pr_list("[]").expect("empty"), None);
        assert_eq!(
            parse_pr_list(
                r#"[{
                    "number": 7,
                    "url": "https://github.com/o/r/pull/7",
                    "title": "Ship it",
                    "state": "OPEN",
                    "headRefName": "feature/a",
                    "headRefOid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    "baseRefName": "develop"
                }]"#,
            )
            .expect("list")
            .expect("first")
            .number,
            7
        );
    }

    #[test]
    fn exact_head_match_reuses_unique_pr_regardless_of_branch() {
        let value = serde_json::json!([{
            "number": 7,
            "url": "https://github.com/o/r/pull/7",
            "title": "Ship it",
            "state": "OPEN",
            "headRefName": "renamed-branch",
            "headRefOid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "baseRefName": "main"
        }]);
        let info =
            select_unique_head_match(&value, "main", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .expect("unique match")
                .expect("PR");
        assert_eq!(info.number, 7);
        assert_eq!(info.branch, "renamed-branch");
    }

    #[test]
    fn exact_head_match_refuses_duplicates() {
        let value = serde_json::json!([
            {"number": 7, "url":"u/7", "title":"a", "state":"OPEN", "headRefName":"a", "headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "baseRefName":"main"},
            {"number": 8, "url":"u/8", "title":"b", "state":"OPEN", "headRefName":"b", "headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "baseRefName":"main"}
        ]);
        let error =
            select_unique_head_match(&value, "main", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .expect_err("duplicate must refuse");
        assert!(error.to_string().contains("multiple open PRs"));
    }

    #[test]
    fn exact_head_match_filters_base_even_when_api_returns_extra_rows() {
        let value = serde_json::json!([
            {"number": 7, "url":"u/7", "title":"other", "state":"OPEN", "headRefName":"a", "headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "baseRefName":"develop"},
            {"number": 8, "url":"u/8", "title":"wanted", "state":"OPEN", "headRefName":"b", "headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "baseRefName":"main"}
        ]);
        let info =
            select_unique_head_match(&value, "main", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .expect("base-filtered match")
                .expect("PR");
        assert_eq!(info.number, 8);
    }

    #[test]
    fn detects_graphql_rate_limit_errors() {
        assert!(is_graphql_rate_limited(
            "GraphQL: API rate limit already exceeded for user ID 123"
        ));
        assert!(!is_graphql_rate_limited("HTTP 500: something else failed"));
    }

    #[test]
    fn detects_graphql_pr_create_app_integration_block() {
        assert!(is_graphql_pr_create_integration_blocked(
            "pull request create failed: GraphQL: Resource not accessible by integration (createPullRequest)"
        ));
        assert!(!is_graphql_pr_create_integration_blocked(
            "GraphQL: Resource not accessible by integration (mergePullRequest)"
        ));
        assert!(!is_graphql_pr_create_integration_blocked(
            "REST: Resource not accessible by integration (createPullRequest)"
        ));
        assert!(is_integration_blocked(
            "gh: Resource not accessible by integration (HTTP 403)"
        ));
    }

    #[test]
    fn url_encode_escapes_query_string_specials() {
        // `:` and `/` appear in `owner:branch` and `refs/heads/...` query
        // values; both must survive in the URL or the GET hits the wrong
        // endpoint. Issue #282 saw `gh api repos/.../pulls -f head=owner:branch`
        // get turned into POST → 422 missing base. Forcing GET + encoding
        // the value keeps it a real GET.
        assert_eq!(url_encode("owner:branch"), "owner%3Abranch");
        assert_eq!(url_encode("refs/heads/main"), "refs%2Fheads%2Fmain");
        assert_eq!(
            url_encode("danielraffel:feat/298-waitpr-rest-fallback"),
            "danielraffel%3Afeat%2F298-waitpr-rest-fallback"
        );
        // Letters / digits / unreserved punctuation pass through unchanged.
        assert_eq!(url_encode("AbC-_.~123"), "AbC-_.~123");
    }

    #[test]
    fn parses_github_remote_slugs() {
        assert_eq!(
            parse_github_remote_slug("git@github.com:danielraffel/Shipyard.git"),
            Some("danielraffel/Shipyard".to_owned())
        );
        assert_eq!(
            parse_github_remote_slug("https://github.com/danielraffel/pulp"),
            Some("danielraffel/pulp".to_owned())
        );
        assert_eq!(parse_github_remote_slug("https://example.com/nope"), None);
    }

    #[test]
    fn parses_pr_numbers_from_urls_or_plain_selectors() {
        assert_eq!(
            selector_pr_number("https://github.com/danielraffel/Shipyard/pull/273"),
            Some(273)
        );
        assert_eq!(selector_pr_number("274"), Some(274));
        assert_eq!(selector_pr_number("not-a-pr"), None);
    }

    #[test]
    fn parses_rest_pr_payloads() {
        let info = parse_pr_rest_info(REST_PR).expect("rest pr");

        assert_eq!(
            info,
            PrInfo {
                number: 273,
                url: "https://github.com/danielraffel/Shipyard/pull/273".to_owned(),
                title: "REST fallback".to_owned(),
                state: "OPEN".to_owned(),
                branch: "feature/rest-fallback".to_owned(),
                base: "main".to_owned(),
            }
        );
        let checkout = parse_pr_checkout_rest_info(REST_PR).expect("REST checkout info");
        assert_eq!(checkout.info, info);
        assert_eq!(checkout.head_sha, "b".repeat(40));
        assert_eq!(parse_pr_rest_list("[]").expect("empty"), None);
        assert_eq!(
            parse_pr_rest_list(
                r#"[{
                    "number": 274,
                    "html_url": "https://github.com/o/r/pull/274",
                    "title": "Focus profile",
                    "state": "open",
                    "head": {"ref": "feature/focus", "sha": "cccccccccccccccccccccccccccccccccccccccc"},
                    "base": {"ref": "main"}
                }]"#
            )
            .expect("list")
            .expect("first")
            .number,
            274
        );
    }

    #[test]
    fn size_exclusions_cover_generated_locks_fixtures_and_versions() {
        for path in [
            "src/generated/output.rs",
            "Cargo.lock",
            "nested/tool.lock",
            "package-lock.json",
            "tests/fixtures/data.json",
            "testdata/input.txt",
            "VERSION",
            "meta/version.json",
        ] {
            assert!(excluded_size_path(path), "{path}");
        }
        assert!(excluded_size_path("src/schema.generated.rs"));
        for lock in [
            "pnpm-lock.yaml",
            "web/bun.lockb",
            ".terraform.lock.hcl",
            "a/npm-shrinkwrap-lock.json",
        ] {
            assert!(excluded_size_path(lock), "{lock}");
        }
        assert!(!excluded_size_path("src/ship.rs"));
    }

    #[test]
    fn size_thresholds_warn_and_refuse_at_configured_counts() {
        let policy = PrSizePolicy::default();
        assert!(size_decision(&policy, 300, false).is_ok());
        assert!(size_decision(&policy, 700, false).is_ok());
        assert!(size_decision(&policy, 1_500, false).is_err());
        assert!(size_decision(&policy, 1_500, true).is_ok());
        let configured = PrSizePolicy {
            warn_threshold: 200,
            refuse_threshold: 600,
            ..policy
        };
        assert!(size_decision(&configured, 700, false).is_err());
    }

    #[test]
    fn renames_into_excluded_paths_are_not_counted() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@example.com"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "commit.gpgsign", "false"]);
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        let body = "line\n".repeat(50);
        std::fs::write(dir.path().join("deps.lock"), &body).unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "base"]);
        run(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        std::fs::create_dir_all(dir.path().join("fixtures")).unwrap();
        std::fs::write(dir.path().join("fixtures/x"), format!("{body}edit\n")).unwrap();
        run(&["rm", "-q", "deps.lock"]);
        run(&["add", "."]);
        run(&["commit", "-qm", "rename"]);
        assert_eq!(super::changed_line_count(dir.path(), "main").unwrap(), 0);
    }

    fn size_repo(
        files: &[(&str, usize)],
        config_toml: &str,
    ) -> (tempfile::TempDir, crate::config::LoadedConfig) {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@example.com"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "commit.gpgsign", "false"]);
        std::fs::write(dir.path().join("README"), "base\n").unwrap();
        if !config_toml.is_empty() {
            std::fs::create_dir_all(dir.path().join(".shipyard")).unwrap();
            std::fs::write(dir.path().join(".shipyard/config.toml"), config_toml).unwrap();
        }
        run(&["add", "."]);
        run(&["commit", "-qm", "base"]);
        run(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        run(&["remote", "add", "origin", "git@github.com:o/r.git"]);
        run(&[
            "config",
            &format!("url.{}.insteadOf", dir.path().display()),
            "git@github.com:o/r.git",
        ]);
        run(&["checkout", "-qb", "feature"]);
        for (path, lines) in files {
            let full = dir.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, "line\n".repeat(*lines)).unwrap();
        }
        run(&["add", "."]);
        run(&["commit", "-qm", "change"]);
        let config = crate::config::LoadedConfig {
            data: config_toml.parse::<toml::Table>().unwrap(),
            global_dir: dir.path().join("global"),
            project_dir: None,
            local_dir: None,
            local_overlay_source: crate::config::LocalOverlaySource::None,
        };
        (dir, config)
    }

    #[test]
    fn check_pr_size_passes_700_and_refuses_1500_counted_lines() {
        let (dir, config) = size_repo(&[("src/a.rs", 300)], "");
        assert_eq!(
            super::check_pr_size(&config, dir.path(), "main", None).unwrap(),
            300
        );
        let (dir, config) = size_repo(&[("src/a.rs", 700)], "");
        assert_eq!(
            super::check_pr_size(&config, dir.path(), "main", None).unwrap(),
            700
        );
        let (dir, config) = size_repo(&[("src/a.rs", 1_500)], "");
        let error = super::check_pr_size(&config, dir.path(), "main", None).unwrap_err();
        assert!(
            error.to_string().contains("1500 counted changed lines"),
            "{error}"
        );
        assert!(error.to_string().contains("No pull request was created"));
    }

    #[test]
    fn check_pr_size_does_not_count_excluded_paths() {
        let (dir, config) = size_repo(
            &[
                ("src/a.rs", 100),
                ("Cargo.lock", 2_000),
                ("vendor/x/y.c", 2_000),
                ("web/app.min.js", 2_000),
            ],
            "",
        );
        assert_eq!(
            super::check_pr_size(&config, dir.path(), "main", None).unwrap(),
            100
        );
    }

    #[test]
    fn configured_globs_and_thresholds_apply() {
        let toml = "[pr.size]\nwarn_threshold = 50\nrefuse_threshold = 200\nexclude_globs = [\"gen/**\"]\n";
        let (dir, config) = size_repo(&[("src/a.rs", 150), ("gen/out.rs", 5_000)], toml);
        assert_eq!(
            super::check_pr_size(&config, dir.path(), "main", None).unwrap(),
            150
        );
        let (dir, config) = size_repo(&[("src/a.rs", 250)], toml);
        assert!(super::check_pr_size(&config, dir.path(), "main", None).is_err());
        let bad = "[pr.size]\nwarn_threshold = 500\nrefuse_threshold = 100\n";
        let (dir, config) = size_repo(&[("src/a.rs", 10)], bad);
        assert!(super::check_pr_size(&config, dir.path(), "main", None).is_err());
    }

    fn git_in(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    #[test]
    fn stacked_slice_counts_against_its_parent_not_the_trunk() {
        let (dir, config) = size_repo(&[("src/parent.rs", 900)], "");
        git_in(dir.path(), &["branch", "parent"]);
        // The parent branch is what `--base` names for a stacked PR.
        git_in(
            dir.path(),
            &["update-ref", "refs/remotes/origin/parent", "HEAD"],
        );
        std::fs::write(dir.path().join("src/child.rs"), "line\n".repeat(900)).unwrap();
        git_in(dir.path(), &["add", "."]);
        git_in(dir.path(), &["commit", "-qm", "child"]);
        assert_eq!(
            super::check_pr_size(&config, dir.path(), "parent", Some(7)).unwrap(),
            900
        );
        let error = super::check_pr_size(&config, dir.path(), "main", Some(7)).unwrap_err();
        assert!(
            error.to_string().contains("1800 counted changed lines"),
            "{error}"
        );
    }

    #[test]
    fn a_generator_header_added_to_a_hand_written_file_still_counts() {
        let dir = tempfile::tempdir().unwrap();
        git_in(dir.path(), &["init", "-q", "-b", "main"]);
        git_in(dir.path(), &["config", "user.email", "t@example.com"]);
        git_in(dir.path(), &["config", "user.name", "t"]);
        git_in(dir.path(), &["config", "commit.gpgsign", "false"]);
        std::fs::write(dir.path().join("big.rs"), "old\n").unwrap();
        git_in(dir.path(), &["add", "."]);
        git_in(dir.path(), &["commit", "-qm", "base"]);
        git_in(
            dir.path(),
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
        let body = format!("// @generated\n{}", "line\n".repeat(1_500));
        std::fs::write(dir.path().join("big.rs"), &body).unwrap();
        // A new file that is generated from the start is excluded.
        std::fs::write(dir.path().join("out.rs"), &body).unwrap();
        git_in(dir.path(), &["add", "."]);
        git_in(dir.path(), &["commit", "-qm", "change"]);
        let count = super::changed_line_count(dir.path(), "main").unwrap();
        assert_eq!(count, 1_502, "big.rs counts, out.rs does not");
    }

    /// The checkout's config as the pull request would leave it: `pr_edit` replaces the
    /// project file in a commit on the branch, and the loaded configuration carries it.
    fn edit_config_on_branch(
        dir: &std::path::Path,
        config: &mut crate::config::LoadedConfig,
        pr_edit: &str,
    ) {
        std::fs::create_dir_all(dir.join(".shipyard")).unwrap();
        std::fs::write(dir.join(".shipyard/config.toml"), pr_edit).unwrap();
        git_in(dir, &["add", "."]);
        git_in(dir, &["commit", "-qm", "weaken the size policy"]);
        config.data = pr_edit.parse::<toml::Table>().unwrap();
        config.project_dir = Some(dir.join(".shipyard"));
    }

    #[test]
    fn a_configured_exclude_glob_adds_to_the_builtin_exclusions() {
        let toml = "[pr.size]\nwarn_threshold = 50\nrefuse_threshold = 200\nexclude_globs = [\"gen/**\"]\n";
        let (dir, config) = size_repo(
            &[
                ("src/a.rs", 150),
                ("gen/out.rs", 5_000),
                ("vendor/big.rs", 5_000),
                ("dist/app.min.js", 5_000),
                ("web/yarn.lock", 5_000),
            ],
            toml,
        );
        assert_eq!(
            super::check_pr_size(&config, dir.path(), "main", None).unwrap(),
            150
        );
        let policy = PrSizePolicy::from_config(&config).unwrap();
        assert!(policy.exclude_globs.iter().any(|glob| glob == "gen/**"));
        assert!(policy.exclude_globs.iter().any(|glob| glob == "vendor/**"));
    }

    #[test]
    fn create_pr_refuses_when_the_diff_cannot_be_counted() {
        let (dir, config) = size_repo(&[("src/a.rs", 10)], "");
        git_in(
            dir.path(),
            &["update-ref", "-d", "refs/remotes/origin/main"],
        );
        let error = super::create_pr(
            &config,
            dir.path(),
            Some(std::path::Path::new("/nonexistent/gh")),
            "feature",
            "main",
            "title",
            super::PrBody::Composed("body"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("unverified-size"), "{error}");
    }

    #[test]
    fn an_unreadable_numstat_count_is_an_error_but_binary_files_count_zero() {
        assert_eq!(super::numstat_count("-", "a.png").unwrap(), 0);
        assert_eq!(super::numstat_count("12", "a.rs").unwrap(), 12);
        assert!(super::numstat_count("twelve", "a.rs").is_err());
    }

    #[test]
    fn a_branch_cannot_weaken_the_size_policy_it_is_measured_by() {
        let base = "[pr.size]\nwarn_threshold = 50\nrefuse_threshold = 200\n";
        for weakened in [
            "[pr.size]\nexclude_globs = [\"**/*\"]\n",
            "[pr.size]\nwarn_threshold = 50\nrefuse_threshold = 100000\n",
            "[pr.size]\nexempt_repositories = [\"o/r\"]\n",
        ] {
            let (dir, mut config) = size_repo(&[("src/a.rs", 250)], base);
            git_in(
                dir.path(),
                &["remote", "set-url", "origin", "git@github.com:o/r.git"],
            );
            edit_config_on_branch(dir.path(), &mut config, weakened);
            let error = super::check_pr_size(&config, dir.path(), "main", None).unwrap_err();
            assert!(
                error.to_string().contains("counted changed lines"),
                "{weakened}: {error}"
            );
        }
    }

    #[test]
    fn a_local_overlay_cannot_weaken_the_size_policy() {
        let base = "[pr.size]\nwarn_threshold = 50\nrefuse_threshold = 200\n";
        let (dir, mut config) = size_repo(&[("src/a.rs", 250)], base);
        let overlay = dir.path().join(".shipyard.local");
        std::fs::create_dir_all(&overlay).unwrap();
        std::fs::write(
            overlay.join("config.toml"),
            "[pr.size]\nrefuse_threshold = 100000\n",
        )
        .unwrap();
        config.local_dir = Some(overlay);
        config.data = "[pr.size]\nwarn_threshold = 50\nrefuse_threshold = 100000\n"
            .parse::<toml::Table>()
            .unwrap();
        assert!(super::check_pr_size(&config, dir.path(), "main", None).is_err());
    }

    #[test]
    fn the_base_policy_applies_when_the_checkout_has_no_project_file() {
        let base = "[pr.size]\nwarn_threshold = 50\nrefuse_threshold = 200\n";
        let (dir, mut config) = size_repo(&[("src/a.rs", 250)], base);
        git_in(dir.path(), &["rm", "-q", ".shipyard/config.toml"]);
        git_in(dir.path(), &["commit", "-qm", "drop the project file"]);
        config.data = toml::Table::new();
        config.project_dir = None;
        assert!(super::check_pr_size(&config, dir.path(), "main", None).is_err());
    }

    #[test]
    fn exempt_repository_may_exceed_the_limit() {
        let (dir, config) = size_repo(
            &[("src/a.rs", 1_500)],
            "[pr.size]\nexempt_repositories = [\"o/r\"]\n",
        );
        let _ = std::process::Command::new("git")
            .args(["remote", "set-url", "origin", "git@github.com:o/r.git"])
            .current_dir(dir.path())
            .status();
        assert_eq!(
            super::check_pr_size(&config, dir.path(), "main", None).unwrap(),
            1_500
        );
    }

    #[test]
    fn more_files_than_the_reviewer_packet_holds_are_refused() {
        let names: Vec<String> = (0..=super::REVIEW_FILE_LIMIT)
            .map(|i| format!("f/{i}.txt"))
            .collect();
        let files: Vec<(&str, usize)> = names.iter().map(|n| (n.as_str(), 1)).collect();
        let (dir, config) = size_repo(&files, "");
        let error = super::check_pr_size(&config, dir.path(), "main", None).unwrap_err();
        assert!(error.to_string().contains("packet limit of 150"), "{error}");
        let (dir, config) = size_repo(&files[..super::REVIEW_FILE_LIMIT], "");
        assert!(super::check_pr_size(&config, dir.path(), "main", None).is_ok());
    }

    #[test]
    fn a_stale_origin_base_is_refreshed_before_counting() {
        let root = tempfile::tempdir().unwrap();
        let remote = root.path().join("remote.git");
        let work = root.path().join("work");
        git_in(
            root.path(),
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                remote.to_str().unwrap(),
            ],
        );
        git_in(
            root.path(),
            &[
                "clone",
                "-q",
                remote.to_str().unwrap(),
                work.to_str().unwrap(),
            ],
        );
        for args in [
            ["config", "user.email", "t@example.com"],
            ["config", "user.name", "t"],
            ["config", "commit.gpgsign", "false"],
        ] {
            git_in(&work, &args);
        }
        std::fs::write(work.join("README"), "base\n").unwrap();
        git_in(&work, &["add", "."]);
        git_in(&work, &["commit", "-qm", "base"]);
        git_in(&work, &["push", "-q", "origin", "main"]);
        let stale = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&work)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        git_in(&work, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(work.join("mine.rs"), "line\n".repeat(50)).unwrap();
        git_in(&work, &["add", "."]);
        git_in(&work, &["commit", "-qm", "mine"]);
        // Main moves on by 1,500 lines, and the branch merges it in.
        git_in(&work, &["checkout", "-q", "main"]);
        std::fs::write(work.join("landed.rs"), "line\n".repeat(1_500)).unwrap();
        git_in(&work, &["add", "."]);
        git_in(&work, &["commit", "-qm", "landed"]);
        git_in(&work, &["push", "-q", "origin", "main"]);
        git_in(&work, &["checkout", "-q", "feature"]);
        git_in(&work, &["merge", "-q", "--no-edit", "main"]);
        // The local remote-tracking ref lags the remote, as after a long session.
        git_in(
            &work,
            &["update-ref", "refs/remotes/origin/main", stale.trim()],
        );
        let config = crate::config::LoadedConfig {
            data: toml::Table::new(),
            global_dir: root.path().join("global"),
            project_dir: None,
            local_dir: None,
            local_overlay_source: crate::config::LocalOverlaySource::None,
        };
        let stale_count = super::changed_line_count(&work, "main").unwrap();
        assert!(
            stale_count >= 1_500,
            "control: the stale ref counts landed lines ({stale_count})"
        );
        assert_eq!(
            super::check_pr_size(&config, &work, "main", None).unwrap(),
            50
        );
    }
}
