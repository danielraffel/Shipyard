//! `shipyard claim`: the push claim fence (`check-push`, called by a git
//! pre-push hook), a session's own claim (`post`, `release`), and the explicit
//! take of another's (`take`). The decision lives in [`crate::claim_fence`];
//! this module only does the I/O.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use chrono::Utc;
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};

use super::CliFailure;
use super::cli::ClaimCommand;
use crate::claim_fence::{
    ClaimProofRecord, ClaimRecord, Fence, FenceEnv, FenceIo, RECORD_KEY_PATTERN,
    check_push_with_proofs, parse_until, post_with_proof, pushed_branches, release, take,
};

mod kept;

/// `ghread`'s answer for a repository it does not serve (`danielraffel/*`).
const GHREAD_NOT_SERVED: i32 = 75;
/// A write (the take) may not hang longer than this.
const WRITE_TIMEOUT: Duration = Duration::from_secs(20);

/// Record a pending head: the committed repair and the gate it still needs.
#[allow(clippy::too_many_arguments)]
fn pending_command<W: Write>(
    cwd: &Path,
    stdout: &mut W,
    pr: u64,
    repo: Option<String>,
    head: &str,
    reason: &str,
    gate: &str,
    until: &str,
) -> Result<ExitCode, CliFailure> {
    let repo = repo_or_origin(cwd, repo)?;
    let owner = std::env::var("SHIPYARD_CLAIM_OWNER")
        .map_err(|_| CliFailure::new(2, "pending claim requires SHIPYARD_CLAIM_OWNER"))?;
    let write = |repo: &str, args: &[String]| {
        run_tool("ghapp", repo, args, true, WRITE_TIMEOUT).map_err(|error| error.text)
    };
    let line = pending_line(&owner, head, reason, gate, until, Utc::now())?;
    let (.., url) = crate::claim_fence::post_line(&write, &repo, pr, &line)
        .map_err(|error| CliFailure::new(1, format!("pending claim refused: {}", error.0)))?;
    writeln!(stdout, "{line}\nposted: {url}")
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    Ok(ExitCode::SUCCESS)
}

pub(super) fn claim_command<W: Write>(
    command: ClaimCommand,
    cwd: &Path,
    state_dir: &Path,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    match command {
        ClaimCommand::CheckPush {
            remote: _,
            url,
            branches,
        } => {
            let env = FenceEnv::from_env(&|name| std::env::var(name).ok());
            let branches = if branches.is_empty() {
                let mut stdin = String::new();
                std::io::stdin()
                    .read_to_string(&mut stdin)
                    .map_err(|error| {
                        CliFailure::new(2, format!("cannot read the hook's stdin: {error}"))
                    })?;
                pushed_branches(&stdin)
            } else {
                branches
            };
            Ok(check_push_exit(cwd, &env, &url, &branches, None))
        }
        ClaimCommand::Post {
            pr,
            repo,
            owner,
            until,
        } => post_command(cwd, stdout, pr, repo, &owner, &until),
        ClaimCommand::Pending {
            pr,
            repo,
            head,
            reason,
            gate,
            until,
        } => pending_command(cwd, stdout, pr, repo, &head, &reason, &gate, &until),
        ClaimCommand::Keep {
            pr,
            repo,
            base_head,
            blocker,
            gate,
        } => {
            let args = kept::KeepArgs {
                pr,
                repo,
                base_head,
                blocker,
                gate,
            };
            kept::keep_command(args, cwd, state_dir, stdout)
        }
        ClaimCommand::Kept { pr, repo, apply } => {
            let github: (crate::claim_fence::Read<'_>, crate::claim_fence::Write<'_>) =
                (&kept::read_github, &kept::write_comment);
            kept::kept_command(pr, repo.as_deref(), apply, state_dir, github, stdout)
        }
        ClaimCommand::Retry => kept::retry_command(state_dir, stdout),
        ClaimCommand::CanFinish(args) => kept::finish::can_finish_command(&args, state_dir, stdout),
        ClaimCommand::Drop { pr, repo } => {
            let repo = repo_or_origin(cwd, repo)?;
            kept::drop_command(pr, &repo, state_dir, &kept::write_comment, stdout)
        }
        ClaimCommand::Resume { pr, repo } => {
            kept::resume_command(pr, repo, cwd, state_dir, &kept::github_remote, stdout)
        }
        ClaimCommand::Release { pr, repo } => release_command(cwd, stdout, pr, repo),
        ClaimCommand::Take {
            from,
            reason,
            pr,
            repo,
        } => {
            let repo = repo_or_origin(cwd, repo)?;
            let read = |repo: &str, args: &[String], timeout: Duration| {
                fleet_gh(repo, args, None, timeout)
            };
            let started = Instant::now();
            let elapsed = || started.elapsed();
            let io = FenceIo {
                read: &read,
                sleep: &std::thread::sleep,
                elapsed: &elapsed,
                now: Utc::now(),
            };
            let pr = match pr {
                Some(pr) => pr,
                None => current_branch_pr(cwd, &io, &repo)?,
            };
            let write = |repo: &str, args: &[String]| {
                run_tool("ghapp", repo, args, true, WRITE_TIMEOUT).map_err(|error| error.text)
            };
            let env = FenceEnv::from_env(&|name| std::env::var(name).ok());
            let posted = take_proven_claim(cwd, &io, &write, &env, &repo, pr, &from, &reason)?;
            writeln!(stdout, "{posted}").map_err(|error| CliFailure::new(1, error.to_string()))?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// `shipyard claim post`: post this session's claim, then record that exact
/// comment in this worktree's own config.
fn post_command<W: Write>(
    cwd: &Path,
    stdout: &mut W,
    pr: u64,
    repo: Option<String>,
    owner: &str,
    until: &str,
) -> Result<ExitCode, CliFailure> {
    let repo = repo_or_origin(cwd, repo)?;
    let now = Utc::now();
    let until = parse_until(until, now)
        .map_err(|error| CliFailure::new(2, format!("claim post refused: {error}")))?;
    let read = |repo: &str, args: &[String], timeout: Duration| fleet_gh(repo, args, None, timeout);
    let started = Instant::now();
    let elapsed = || started.elapsed();
    let io = FenceIo {
        read: &read,
        sleep: &std::thread::sleep,
        elapsed: &elapsed,
        now,
    };
    let write = |repo: &str, args: &[String]| {
        run_tool("ghapp", repo, args, true, WRITE_TIMEOUT).map_err(|error| error.text)
    };
    let (record, posted) = post_proven_claim(cwd, &io, &write, &repo, pr, owner, until)?;
    writeln!(
        stdout,
        "{posted}\nrecorded in this worktree: {} = {}",
        ClaimRecord::key(&repo, pr),
        record.value()
    )
    .map_err(|error| CliFailure::new(1, error.to_string()))?;
    Ok(ExitCode::SUCCESS)
}

fn new_claim_secret(verb: &str) -> Result<([u8; 32], String), CliFailure> {
    let mut secret = [0_u8; 32];
    SystemRandom::new().fill(&mut secret).map_err(|error| {
        CliFailure::new(1, format!("claim {verb} refused: random proof: {error}"))
    })?;
    let digest = hex::encode(Sha256::digest(secret));
    Ok((secret, digest))
}

/// Secrets kept for one pull request: the claim's own and those of posts that
/// may have reached GitHub without an answer.
const MAX_SECRETS: usize = 8;

/// Post a claim or a take through `post`, which gets the digest of a new
/// secret and a write that stores it first. The secret is on disk before the
/// comment exists, beside the earlier ones, so whatever fails afterwards this
/// worktree can still prove a claim that reached GitHub. A refusal before the
/// write stores nothing. A confirmed comment drops the earlier ones, so the
/// oldest secret is the last confirmed claim's and is never the one dropped.
fn with_new_proof(
    cwd: &Path,
    repo: &str,
    pr: u64,
    verb: &str,
    write: crate::claim_fence::Write<'_>,
    post: impl FnOnce(
        &str,
        crate::claim_fence::Write<'_>,
    ) -> Result<(ClaimRecord, String), crate::claim_fence::TakeError>,
) -> Result<(ClaimRecord, String), CliFailure> {
    let (secret, digest) = new_claim_secret(verb)?;
    let refused = |error: String| CliFailure::new(1, format!("claim {verb} refused: {error}"));
    let path = claim_proof_path(cwd, repo, pr).map_err(&refused)?;
    let mut secrets = vec![secret];
    secrets.extend(read_secrets(&path));
    if secrets.len() > MAX_SECRETS {
        secrets.drain(MAX_SECRETS - 1..secrets.len() - 1);
    }
    let storing_write = |repo: &str, args: &[String]| {
        write_claim_proof(&path, &secrets)
            .map_err(|error| format!("the proof could not be stored: {error}"))?;
        write(repo, args)
    };
    let (record, posted) = post(&digest, &storing_write).map_err(|error| refused(error.0))?;
    // Only tidying: the new secret is stored already.
    let _ = write_claim_proof(&path, &[secret]);
    write_record(cwd, &record).map_err(|error| {
        CliFailure::new(
            1,
            format!(
                "{posted}\nclaim {verb}: the claim is posted and this worktree can push, but its \
                 record could not be stored: {error}. To end the claim early, comment \
                 `repair-claim-released: {}`",
                record.owner
            ),
        )
    })?;
    Ok((record, posted))
}

fn post_proven_claim(
    cwd: &Path,
    io: &FenceIo<'_>,
    write: crate::claim_fence::Write<'_>,
    repo: &str,
    pr: u64,
    owner: &str,
    until: chrono::DateTime<Utc>,
) -> Result<(ClaimRecord, String), CliFailure> {
    let held = read_claim_proofs(cwd, repo, pr);
    with_new_proof(cwd, repo, pr, "post", write, |digest, write| {
        post_with_proof(io, write, repo, pr, owner, until, Some((digest, &held)))
    })
}

#[allow(clippy::too_many_arguments)]
fn take_proven_claim(
    cwd: &Path,
    io: &FenceIo<'_>,
    write: crate::claim_fence::Write<'_>,
    env: &FenceEnv,
    repo: &str,
    pr: u64,
    from: &str,
    reason: &str,
) -> Result<String, CliFailure> {
    with_new_proof(cwd, repo, pr, "take", write, |digest, write| {
        take(io, write, env, repo, pr, from, reason, Some(digest))
    })
    .map(|(_, posted)| posted)
}

fn pending_line(
    owner: &str,
    head: &str,
    reason: &str,
    gate: &str,
    until: &str,
    now: chrono::DateTime<Utc>,
) -> Result<String, CliFailure> {
    if head.len() != 40 || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CliFailure::new(2, "pending head must be a 40-hex SHA"));
    }
    if gate.trim().is_empty() || gate.contains(['\n', '\r']) {
        return Err(CliFailure::new(2, "--gate must be a non-empty single line"));
    }
    if !crate::claim_fence::claim_owner_ok(owner) {
        return Err(CliFailure::new(
            2,
            "SHIPYARD_CLAIM_OWNER is not a valid claim owner",
        ));
    }
    let until = parse_until(until, now)
        .map_err(|error| CliFailure::new(2, format!("pending claim refused: {error}")))?;
    Ok(format!(
        "pending-head: {owner} {head} until {} reason={reason} gate={}",
        crate::claim_fence::claim_time(until),
        gate.trim()
    ))
}

/// `shipyard claim release`: release the claim this worktree recorded.
fn release_command<W: Write>(
    cwd: &Path,
    stdout: &mut W,
    pr: u64,
    repo: Option<String>,
) -> Result<ExitCode, CliFailure> {
    let repo = repo_or_origin(cwd, repo)?;
    let record = read_records(cwd)
        .into_iter()
        .find(|record| record.repo == repo.to_ascii_lowercase() && record.pr == pr)
        .ok_or_else(|| {
            CliFailure::new(
                1,
                format!("claim release refused: this worktree has no claim record for {repo}#{pr}"),
            )
        })?;
    let read = |repo: &str, args: &[String], timeout: Duration| fleet_gh(repo, args, None, timeout);
    let started = Instant::now();
    let elapsed = || started.elapsed();
    let io = FenceIo {
        read: &read,
        sleep: &std::thread::sleep,
        elapsed: &elapsed,
        now: Utc::now(),
    };
    let write = |repo: &str, args: &[String]| {
        run_tool("ghapp", repo, args, true, WRITE_TIMEOUT).map_err(|error| error.text)
    };
    let posted = release(
        &io,
        &write,
        &repo,
        &record,
        &read_claim_proofs(cwd, &repo, pr),
    )
    .map_err(|error| CliFailure::new(1, format!("claim release refused: {}", error.0)))?;
    remove_record(cwd, &repo, pr).map_err(|error| {
        CliFailure::new(
            1,
            format!("{posted}\nclaim release: the record could not be removed: {error}"),
        )
    })?;
    remove_claim_proof(cwd, &repo, pr).map_err(|error| {
        CliFailure::new(
            1,
            format!("{posted}\nclaim release: the proof could not be removed: {error}"),
        )
    })?;
    writeln!(stdout, "{posted}").map_err(|error| CliFailure::new(1, error.to_string()))?;
    Ok(ExitCode::SUCCESS)
}

/// The fence before `shipyard pr`/ship pushes `branch`: a refusal is a
/// failure; anything else is reported on stderr and the push goes ahead.
/// `gh_override` is the command's own `--gh-command`, when given. Returns the
/// environment to hand the push. The hook always reads claims again: the local
/// commit cannot prove that remote ownership stayed unchanged.
pub(super) fn fence_before_push(
    cwd: &Path,
    branch: &str,
    gh_override: Option<&Path>,
) -> Result<Vec<(OsString, OsString)>, CliFailure> {
    fence_before_push_with(cwd, branch, gh_override, &fence_env())
}

/// Whether this session's push is checked at all: the claim fence is on, or
/// the pusher is a repair lane, whose hold-label check runs either way.
fn push_is_checked(env: &FenceEnv) -> bool {
    env.enabled || env.repair_lane()
}

/// Where a push's remote points, for the fence.
#[derive(Debug, Eq, PartialEq)]
enum RemoteTarget {
    /// A GitHub repository: check it.
    Repo(String),
    /// Not GitHub: print the note and let the push go.
    Unchecked(String),
    /// Not GitHub, and the pusher is a repair lane: refuse.
    Refused(String),
}

/// The fence's reading of a remote URL (`None` when it could not be read).
/// A repair lane only ever pushes to GitHub, so a remote the fence cannot
/// read as GitHub (an SSH host alias, say) refuses its push rather than skip
/// the hold-label check.
fn remote_target(env: &FenceEnv, url: Option<&str>) -> RemoteTarget {
    let url = url.unwrap_or("origin");
    match github_target(url) {
        Ok(repo) => RemoteTarget::Repo(repo),
        Err(note) if env.repair_lane() => RemoteTarget::Refused(format!(
            "{note}\nclaim-fence: hold-label: refusing a repair-lane push to a remote the \
             hold-label check cannot read; push to the GitHub URL"
        )),
        Err(note) => RemoteTarget::Unchecked(note),
    }
}

/// `shipyard claim check-push`'s answer for `env`, after the hook's stdin.
fn check_push_exit(
    cwd: &Path,
    env: &FenceEnv,
    url: &str,
    branches: &[String],
    gh_override: Option<&Path>,
) -> ExitCode {
    if !push_is_checked(env) {
        return ExitCode::SUCCESS;
    }
    match remote_target(env, Some(url)) {
        RemoteTarget::Repo(repo) => report(&run_fence(cwd, env, &repo, branches, gh_override)),
        RemoteTarget::Unchecked(note) => {
            eprintln!("{note}");
            ExitCode::SUCCESS
        }
        RemoteTarget::Refused(text) => {
            eprintln!("{text}");
            ExitCode::from(1)
        }
    }
}

fn fence_before_push_with(
    cwd: &Path,
    branch: &str,
    gh_override: Option<&Path>,
    env: &FenceEnv,
) -> Result<Vec<(OsString, OsString)>, CliFailure> {
    if !push_is_checked(env) {
        return Ok(Vec::new());
    }
    let url = super::ship_cmd::git_origin_url(cwd);
    let repo = match remote_target(env, url.as_deref()) {
        RemoteTarget::Repo(repo) => repo,
        RemoteTarget::Unchecked(note) => {
            eprintln!("{note}");
            return Ok(Vec::new());
        }
        RemoteTarget::Refused(text) => return Err(CliFailure::new(1, text)),
    };
    match run_fence(cwd, env, &repo, &[branch.to_owned()], gh_override) {
        Fence::Refuse(text) => Err(CliFailure::new(1, text)),
        other => {
            if let Some(message) = other.message() {
                eprintln!("{message}");
            }
            Ok(Vec::new())
        }
    }
}

#[cfg(test)]
thread_local! {
    /// A test's `SHIPYARD_CLAIM_FENCE=on`, for this thread only.
    pub(super) static TEST_FENCE_ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// This process's fence settings (and, in a test, this thread's switch).
fn fence_env() -> FenceEnv {
    let env = FenceEnv::from_env(&|name| std::env::var(name).ok());
    #[cfg(test)]
    let env = FenceEnv {
        enabled: env.enabled || TEST_FENCE_ON.with(std::cell::Cell::get),
        ..env
    };
    env
}

fn run_fence(
    cwd: &Path,
    env: &FenceEnv,
    repo: &str,
    branches: &[String],
    gh_override: Option<&Path>,
) -> Fence {
    if branches.is_empty() {
        return Fence::Allow;
    }
    let records = read_records(cwd);
    let env = FenceEnv {
        records,
        ..env.clone()
    };
    let read =
        |repo: &str, args: &[String], timeout: Duration| fleet_gh(repo, args, gh_override, timeout);
    let started = Instant::now();
    let elapsed = || started.elapsed();
    let io = FenceIo {
        read: &read,
        sleep: &std::thread::sleep,
        elapsed: &elapsed,
        now: Utc::now(),
    };
    let outcome = check_push_with_proofs(&io, &env, repo, branches, &|repo, pr| {
        read_claim_proofs(cwd, repo, pr)
    });
    for note in &outcome.notes {
        eprintln!("{note}");
    }
    outcome.fence
}

fn repo_or_origin(cwd: &Path, repo: Option<String>) -> Result<String, CliFailure> {
    match repo {
        Some(repo) => Ok(repo),
        None => super::ship_cmd::git_repo_slug(cwd).ok_or_else(|| {
            CliFailure::new(
                2,
                "origin is not a GitHub repository; pass --repo OWNER/REPO",
            )
        }),
    }
}

/// `git` in `cwd`, finding its repository from `cwd` alone: a hook exports
/// `GIT_DIR`, and a `-c` from the caller must not reach the config read.
fn git_here(cwd: &Path) -> Command {
    let mut command =
        crate::config::clear_repository_selecting_env(crate::supervised::git_supervised());
    command.current_dir(cwd);
    command
}

/// The claim records in this worktree's own config (`config.worktree`).
/// A record anywhere else (the clone's shared `.git/config`, a global or a
/// `-c`) is not this worktree's and does not count: git reads
/// `config.worktree` only with `extensions.worktreeConfig`, and
/// `--show-scope` says which file each entry came from.
fn read_records(cwd: &Path) -> Vec<ClaimRecord> {
    let Ok(output) = git_here(cwd)
        .args(["config", "--show-scope", "--get-regexp", RECORD_KEY_PATTERN])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("worktree\t"))
        .filter_map(ClaimRecord::parse)
        .collect()
}

fn claim_proof_path(cwd: &Path, repo: &str, pr: u64) -> Result<PathBuf, String> {
    let git_dir = git_ok(git_here(cwd).args(["rev-parse", "--absolute-git-dir"]))?;
    let key = format!("{}#{pr}", repo.to_ascii_lowercase());
    let name = hex::encode(Sha256::digest(key.as_bytes()));
    Ok(Path::new(&git_dir).join(format!("shipyard-claim-proof-{name}")))
}

/// The secrets in the proof file, newest first; none when it is not a whole
/// number of them.
fn read_secrets(path: &Path) -> Vec<[u8; 32]> {
    let bytes = fs::read(path).unwrap_or_default();
    if !bytes.len().is_multiple_of(32) {
        return Vec::new();
    }
    bytes
        .chunks_exact(32)
        .filter_map(|secret| secret.try_into().ok())
        .collect()
}

fn read_claim_proofs(cwd: &Path, repo: &str, pr: u64) -> Vec<ClaimProofRecord> {
    let Ok(path) = claim_proof_path(cwd, repo, pr) else {
        return Vec::new();
    };
    read_secrets(&path)
        .iter()
        .map(|secret| ClaimProofRecord {
            repo: repo.to_owned(),
            pr,
            digest: hex::encode(Sha256::digest(secret)),
        })
        .collect()
}

fn remove_claim_proof(cwd: &Path, repo: &str, pr: u64) -> Result<(), String> {
    let Ok(path) = claim_proof_path(cwd, repo, pr) else {
        return Ok(());
    };
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn write_claim_proof(path: &Path, secrets: &[[u8; 32]]) -> Result<(), String> {
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temp).map_err(|error| error.to_string())?;
        file.write_all(&secrets.concat())
            .map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        #[cfg(not(unix))]
        if path.exists() {
            fs::remove_file(path).map_err(|error| error.to_string())?;
        }
        fs::rename(&temp, path).map_err(|error| error.to_string())?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn git_ok(command: &mut Command) -> Result<String, String> {
    let output = command
        .output()
        .map_err(|error| format!("git could not run: {error}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

/// Write `record` to this worktree's own config, turning on
/// `extensions.worktreeConfig` first if it is off: without it `--worktree`
/// writes the clone's shared config, which every worktree reads.
///
/// With the extension on, git stops reading `core.bare` and `core.worktree`
/// from the shared config as the main worktree's own, so a bare clone's linked
/// worktrees would stop working and a shared `core.worktree` would move every
/// worktree's top level. Like git's own `worktree add`, this first moves them
/// to the main worktree's `config.worktree`.
fn write_record(cwd: &Path, record: &ClaimRecord) -> Result<(), String> {
    let enabled =
        git_ok(git_here(cwd).args(["config", "--type=bool", "extensions.worktreeConfig"]))
            .is_ok_and(|value| value == "true");
    if !enabled {
        enable_worktree_config(cwd)?;
    }
    git_ok(git_here(cwd).args([
        "config",
        "--worktree",
        &ClaimRecord::key(&record.repo, record.pr),
        &record.value(),
    ]))
    .map(drop)
}

/// Turn on `extensions.worktreeConfig`, moving a shared `core.bare=true` and
/// `core.worktree` to the main worktree's `config.worktree` first.
fn enable_worktree_config(cwd: &Path) -> Result<(), String> {
    let common =
        git_ok(git_here(cwd).args(["rev-parse", "--path-format=absolute", "--git-common-dir"]))?;
    // Every `--file` edit runs from the common git dir: run from a linked
    // worktree, git would resolve a relative `core.worktree` against that
    // worktree once the extension is on, and die before the edit.
    let common_dir = Path::new(&common);
    let shared = Path::new(&common).join("config");
    let main_worktree = Path::new(&common).join("config.worktree");
    let shared_arg = shared.to_string_lossy().into_owned();
    let main_arg = main_worktree.to_string_lossy().into_owned();
    let read = |args: &[&str]| -> Option<String> {
        git_ok(
            git_here(common_dir)
                .args(["config", "--file", &shared_arg])
                .args(args),
        )
        .ok()
        .filter(|value| !value.is_empty())
    };
    let bare = read(&["--type=bool", "core.bare"]).is_some_and(|value| value == "true");
    let worktree = read(&["core.worktree"]);
    if bare {
        git_ok(git_here(common_dir).args(["config", "--file", &main_arg, "core.bare", "true"]))?;
    }
    if let Some(worktree) = &worktree {
        git_ok(git_here(common_dir).args([
            "config",
            "--file",
            &main_arg,
            "core.worktree",
            worktree,
        ]))?;
    }
    git_ok(git_here(common_dir).args([
        "config",
        "--file",
        &shared_arg,
        "extensions.worktreeConfig",
        "true",
    ]))?;
    if bare {
        git_ok(git_here(common_dir).args([
            "config",
            "--file",
            &shared_arg,
            "--unset",
            "core.bare",
        ]))?;
    }
    if worktree.is_some() {
        git_ok(git_here(common_dir).args([
            "config",
            "--file",
            &shared_arg,
            "--unset",
            "core.worktree",
        ]))?;
    }
    Ok(())
}

fn remove_record(cwd: &Path, repo: &str, pr: u64) -> Result<(), String> {
    git_ok(git_here(cwd).args([
        "config",
        "--worktree",
        "--unset",
        &ClaimRecord::key(repo, pr),
    ]))
    .map(drop)
}

/// The `OWNER/REPO` a remote URL names, or the note to print when it names
/// none (an SSH host alias, a typo, a local path): that push is not checked.
fn github_target(url: &str) -> Result<String, String> {
    super::wait_cmd::parse_github_repo_slug(url)
        .ok_or_else(|| format!("claim-fence: {url} is not a GitHub remote; not checked"))
}

fn report(fence: &Fence) -> ExitCode {
    if let Some(message) = fence.message() {
        eprintln!("{message}");
    }
    if matches!(fence, Fence::Refuse(_)) {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn current_branch_pr(cwd: &Path, io: &FenceIo<'_>, repo: &str) -> Result<u64, CliFailure> {
    let output = crate::supervised::git_supervised()
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .output()
        .map_err(|error| CliFailure::new(2, format!("git could not run: {error}")))?;
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() || branch.is_empty() || branch == "HEAD" {
        return Err(CliFailure::new(2, "no current branch; pass --pr"));
    }
    let prs = crate::claim_fence::open_prs(io, repo, &branch)
        .map_err(|error| CliFailure::new(1, format!("cannot find the pull request: {error}")))?;
    match prs.as_slice() {
        [pr] => Ok(*pr),
        [] => Err(CliFailure::new(
            2,
            format!("{branch} has no open pull request; pass --pr"),
        )),
        _ => Err(CliFailure::new(
            2,
            format!("{branch} has several open pull requests; pass --pr"),
        )),
    }
}

/// A read through the fleet's App clients: `ghapp` for `danielraffel/*`,
/// `ghread` (its own budget) elsewhere, falling back to `ghapp` only when
/// `ghread` is missing or does not serve the repository (never after a
/// timeout: that would spend the fence's deadline twice).
fn fleet_gh(
    repo: &str,
    args: &[String],
    gh_override: Option<&Path>,
    timeout: Duration,
) -> Result<String, String> {
    if let Some(program) = gh_override {
        return run_tool(&program.to_string_lossy(), repo, args, false, timeout)
            .map_err(|error| error.text);
    }
    fleet_gh_with(repo, args, timeout, "ghread", "ghapp")
}

fn fleet_gh_with(
    repo: &str,
    args: &[String],
    timeout: Duration,
    ghread: &str,
    ghapp: &str,
) -> Result<String, String> {
    let read = |program: &str| run_tool(program, repo, args, false, timeout);
    let owner = repo.split('/').next().unwrap_or_default();
    if owner.eq_ignore_ascii_case("danielraffel") {
        return read(ghapp).map_err(|error| error.text);
    }
    match read(ghread) {
        Ok(out) => Ok(out),
        Err(ToolError {
            kind: ToolFailure::NotRun | ToolFailure::Exit(GHREAD_NOT_SERVED),
            ..
        }) => read(ghapp).map_err(|error| error.text),
        Err(error) => Err(error.text),
    }
}

/// How a tool call failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ToolFailure {
    /// It could not be started.
    NotRun,
    /// It ran past its timeout and was killed.
    TimedOut,
    /// It exited with this code.
    Exit(i32),
    /// Anything else (a signal, a wait error).
    Other,
}

#[derive(Debug)]
struct ToolError {
    kind: ToolFailure,
    text: String,
}

/// Run one `gh`-shaped tool bound to `repo`, for at most `timeout`.
fn run_tool(
    program: &str,
    repo: &str,
    args: &[String],
    write: bool,
    timeout: Duration,
) -> Result<String, ToolError> {
    let fail = |kind, text: String| ToolError { kind, text };
    let mut command = Command::new(program);
    command
        .args(args)
        .env("GH_REPO", repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if write {
        crate::queue_arm_gate::strip_queue_authority(&mut command);
    }
    let name = Path::new(program).file_name().map_or_else(
        || program.to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    let mut child = command.spawn().map_err(|error| {
        fail(
            ToolFailure::NotRun,
            format!("{name} could not run: {error}"),
        )
    })?;
    let mut out = child.stdout.take().expect("piped stdout");
    let mut err = child.stderr.take().expect("piped stderr");
    let out_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = out.read_to_end(&mut buffer);
        buffer
    });
    let err_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = err.read_to_end(&mut buffer);
        buffer
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(fail(
                    ToolFailure::TimedOut,
                    format!("{name} timed out after {}s", timeout.as_secs()),
                ));
            }
            Err(error) => {
                return Err(fail(
                    ToolFailure::Other,
                    format!("{name} could not be waited on: {error}"),
                ));
            }
        }
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    if status.success() {
        return Ok(String::from_utf8_lossy(&stdout).into_owned());
    }
    let detail = String::from_utf8_lossy(&stderr);
    let detail = detail
        .trim()
        .lines()
        .last()
        .unwrap_or("no detail")
        .to_owned();
    let kind = status.code().map_or(ToolFailure::Other, ToolFailure::Exit);
    Err(fail(kind, format!("{name} exited with {status}: {detail}")))
}

#[cfg(test)]
mod tests;
