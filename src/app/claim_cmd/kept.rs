//! `shipyard claim keep`, `kept` and `resume`: the process and git
//! work around [`crate::kept_repair`], which holds the decisions.

use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use chrono::Utc;

use super::super::CliFailure;
use super::{WRITE_TIMEOUT, git_here, git_ok, repo_or_origin, run_tool};
use crate::kept_repair::{Blocker, Git, KeepRequest, Record, Store, keep, sha256};

/// One git transfer may not hang longer than this.
const GIT_TIMEOUT: Duration = Duration::from_mins(10);
/// Tracked hooks a push from a bare repository would not run.
const PUSH_HOOKS: [&str; 2] = [".githooks/pre-push", ".husky/pre-push"];

struct RealGit;

fn git_until(command: &mut std::process::Command, what: &str) -> Result<String, String> {
    command.env("GIT_TERMINAL_PROMPT", "0");
    let output =
        crate::process::run_output_until(command, Instant::now() + GIT_TIMEOUT, what.to_owned())
            .map_err(|error| error.to_string())?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    }
    Err(format!(
        "{what}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

impl Git for RealGit {
    fn bundle(&self, worktree: &Path, base_head: &str, bundle: &Path) -> Result<(), String> {
        git_until(
            git_here(worktree)
                .args(["bundle", "create", "--quiet"])
                .arg(bundle)
                .args(["HEAD", &format!("^{base_head}")]),
            "git bundle create",
        )
        .map(drop)
    }

    fn head(&self, worktree: &Path) -> Result<String, String> {
        git_ok(git_here(worktree).args(["rev-parse", "--verify", "HEAD^{commit}"]))
    }

    fn descends(&self, worktree: &Path, base: &str, commit: &str) -> Result<bool, String> {
        is_ancestor(worktree, base, commit)
    }

    fn has_push_hook(&self, worktree: &Path, commit: &str) -> Result<bool, String> {
        git_ok(
            git_here(worktree)
                .args(["ls-tree", "--name-only", "--full-tree", commit, "--"])
                .args(PUSH_HOOKS),
        )
        .map(|found| !found.is_empty())
    }
}

fn check_bundle(record: &Record, bundle: &Path) -> Result<(), String> {
    let bytes = std::fs::read(bundle).map_err(|error| format!("{}: {error}", bundle.display()))?;
    if sha256(&bytes) == record.bundle_sha256 {
        Ok(())
    } else {
        Err(format!("{} does not match its record", bundle.display()))
    }
}

fn is_ancestor(dir: &Path, base: &str, commit: &str) -> Result<bool, String> {
    let output = git_here(dir)
        .args(["merge-base", "--is-ancestor", base, commit])
        .output()
        .map_err(|error| format!("git could not run: {error}"))?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
    }
}

fn write_comment(repo: &str, args: &[String]) -> Result<String, String> {
    run_tool("ghapp", repo, args, true, WRITE_TIMEOUT).map_err(|error| error.text)
}

fn failed(text: impl std::fmt::Display) -> CliFailure {
    CliFailure::new(1, text.to_string())
}

pub(super) struct KeepArgs {
    pub(super) pr: u64,
    pub(super) repo: Option<String>,
    pub(super) base_head: String,
    pub(super) blocker: String,
    pub(super) gate: String,
}

pub(super) fn keep_command<W: Write>(
    args: KeepArgs,
    cwd: &Path,
    state_dir: &Path,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let usage = |text: &str| CliFailure::new(2, text);
    let repo = repo_or_origin(cwd, args.repo)?;
    if args.base_head.len() != 40 || !args.base_head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(usage("--base-head must be a 40-hex SHA"));
    }
    if args.gate.trim().is_empty() || args.gate.chars().any(char::is_control) {
        return Err(usage("--gate must be a non-empty single line"));
    }
    let store = Store::new(state_dir);
    let request = KeepRequest {
        repo: &repo,
        pr: args.pr,
        base_head: &args.base_head.to_ascii_lowercase(),
        blocker: Blocker::parse(&args.blocker).ok_or_else(|| usage("unknown --blocker"))?,
        gate: args.gate.trim(),
    };
    let now = Utc::now();
    let kept = keep(&store, &RealGit, cwd, &request, now)
        .map_err(|error| failed(format!("claim keep refused: {error}")))?;
    let Some(mut record) = kept else {
        writeln!(
            stdout,
            "nothing to keep: HEAD is the head of {repo}#{}",
            args.pr
        )
        .map_err(failed)?;
        return Ok(ExitCode::SUCCESS);
    };
    writeln!(
        stdout,
        "kept {} for {repo}#{}: {}",
        record.commit,
        record.pr,
        store.bundle(&record).display()
    )
    .map_err(failed)?;
    if let Err(error) = crate::kept_repair::announce(&store, &write_comment, &mut record, now) {
        eprintln!("claim keep: the commit is kept, but not announced ({error})");
    }
    Ok(ExitCode::SUCCESS)
}

/// Print what is kept. Exit 0 when something is, 1 when nothing is, so a
/// caller can ask before it escalates a pull request.
pub(super) fn kept_command<W: Write>(
    pr: Option<u64>,
    repo: Option<&str>,
    state_dir: &Path,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let store = Store::new(state_dir);
    let (records, errors) = store.all();
    for error in &errors {
        eprintln!("claim kept: unreadable record: {error}");
    }
    let rows: Vec<serde_json::Value> = records
        .iter()
        .filter(|record| pr.is_none_or(|pr| record.pr == pr))
        .filter(|record| repo.is_none_or(|repo| record.repo.eq_ignore_ascii_case(repo)))
        .map(|record| {
            let mut row = serde_json::to_value(record).unwrap_or_default();
            row["bundle"] = store.bundle(record).to_string_lossy().into_owned().into();
            row
        })
        .collect();
    let text = serde_json::to_string_pretty(&rows).map_err(failed)?;
    writeln!(stdout, "{text}").map_err(failed)?;
    if !errors.is_empty() {
        return Ok(ExitCode::from(2));
    }
    Ok(if rows.is_empty() {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

/// Bring the kept commit into this worktree. A worktree already on a newer
/// pull request head is left for the lane to merge: it has to test the result.
pub(super) fn resume_command<W: Write>(
    pr: u64,
    repo: Option<String>,
    cwd: &Path,
    state_dir: &Path,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let repo = repo_or_origin(cwd, repo)?;
    let store = Store::new(state_dir);
    let record = store
        .newest(&repo, pr)
        .ok_or_else(|| failed(format!("nothing is kept for {repo}#{pr}")))?;
    let bundle = store.bundle(&record);
    let refused = |error: String| failed(format!("claim resume: {error}"));
    check_bundle(&record, &bundle).map_err(refused)?;
    git_until(
        git_here(cwd)
            .args(["fetch", "--quiet", "--no-tags"])
            .arg(&bundle)
            .arg("HEAD"),
        "git fetch the kept bundle",
    )
    .map_err(refused)?;
    let head = git_ok(git_here(cwd).args(["rev-parse", "HEAD"])).map_err(refused)?;
    let commit = &record.commit;
    let next = if is_ancestor(cwd, &head, commit).map_err(refused)? {
        git_ok(git_here(cwd).args(["merge", "--quiet", "--ff-only", commit])).map_err(refused)?;
        "HEAD is the kept commit; run what it still needs, then push"
    } else {
        "HEAD is not an ancestor: run `git merge` with this commit, test the result, then push"
    };
    writeln!(
        stdout,
        "kept commit {commit}\nstarted from {}\nstill needs: {}\n{next}",
        record.base_head, record.gate
    )
    .map_err(failed)?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests;
