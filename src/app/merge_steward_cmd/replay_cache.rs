//! The local repository in which a merge into the live base is replayed.
//!
//! One bare, blob-less clone per repository is kept below
//! `<state_dir>/merge-replay/`, so a replay fetches only the commits it does
//! not have yet. The steward's launchd job can run far below the priority of
//! the builds on its host: unpacking the whole history of a large repository
//! for every pull request then outlasted the replay's time limit, and approved
//! heads stayed out of the merge queue.
//!
//! The cache only supplies objects. Every question names its commits by full
//! object id, and each id must resolve to itself before a replay starts, so a
//! stale cache cannot answer for another base or head. When git reports any
//! failure other than a timeout, the next attempt builds a new clone beside
//! the old one and replaces it only once the new clone is complete.
//!
//! One exclusive file lock covers fetch, replay and replacement.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use fs2::FileExt as _;
use serde::{Deserialize, Serialize};

use super::base_mergeability::{BaseMergeability, replay};
use crate::process::BoundedOutputError;

/// Limits for a replay that runs while the pass holds the mutation guard.
const GUARDED: Limits = Limits {
    fetch: Duration::from_secs(45),
    first_fetch: Duration::from_secs(25),
    replay: Duration::from_secs(30),
};
/// Limits for the repair that runs with no guard held.
const REPAIR: Limits = Limits {
    fetch: Duration::from_secs(150),
    first_fetch: Duration::from_secs(150),
    replay: Duration::from_secs(30),
};
/// `init`, `config`, `rev-parse`: local, and a few milliseconds each.
const LOCAL_STEP: Duration = Duration::from_secs(10);
/// A repair that failed is not tried again before this many seconds, so one
/// unreachable remote costs a pass one repair, not one per pull request.
const REPAIR_BACKOFF_S: i64 = 240;
/// Each fetch leaves a pack behind. Past this many, start over.
const MAX_PACKS: usize = 400;
/// Starts the error of a replay that gave no answer.
const NO_ANSWER: &str = "merge replay gave no answer: ";
const BASE_REF: &str = "refs/shipyard/base";

#[derive(Clone, Copy)]
struct Limits {
    /// All fetches of one replay together.
    fetch: Duration,
    /// The first fetch into an existing cache, which leaves time for a second.
    first_fetch: Duration,
    /// One replay of the queue.
    replay: Duration,
}

/// Why a git step gave no answer.
#[derive(Debug)]
pub(super) struct GitFailure {
    text: String,
    timed_out: bool,
}

impl std::fmt::Display for GitFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.text)
    }
}

impl From<String> for GitFailure {
    fn from(text: String) -> Self {
        Self {
            text,
            timed_out: false,
        }
    }
}

impl From<&str> for GitFailure {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

/// The commits one replay needs, left behind when it could not finish.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct RepairRequest {
    base: String,
    heads: Vec<String>,
    /// Build a new clone; do not trust the one that is there.
    fresh: bool,
    /// Unix time of the last repair that failed.
    #[serde(default)]
    failed_at: Option<i64>,
}

pub(super) struct ReplayCache {
    /// Holds the clone, its lock and its repair request.
    parent: PathBuf,
    name: String,
    remote: String,
}

impl ReplayCache {
    pub(super) fn new(state_dir: &Path, repo: &str) -> Result<Self, String> {
        let (owner, name) = repo.split_once('/').ok_or("malformed repository slug")?;
        // Both parts become path components below.
        if [owner, name].into_iter().any(|part| {
            part.is_empty()
                || matches!(part, "." | "..")
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        }) {
            return Err("malformed repository slug".to_owned());
        }
        // Unit tests never reach the network: their replay fails like an
        // unreachable remote, which must leave the head waiting.
        let remote = if cfg!(test) {
            format!("file:///nonexistent/shipyard-test-remote/{repo}.git")
        } else {
            format!("https://github.com/{repo}.git")
        };
        Ok(Self {
            parent: state_dir.join("merge-replay").join(owner),
            name: name.to_owned(),
            remote,
        })
    }

    fn clone_dir(&self) -> PathBuf {
        self.parent.join(format!("{}.git", self.name))
    }

    fn request_path(&self) -> PathBuf {
        self.parent.join(format!("{}.repair.json", self.name))
    }

    /// Replay `head` on `base` behind the queued heads, fetching what is
    /// missing. A failed first attempt is retried once.
    pub(super) fn replay(
        &self,
        base: &str,
        ahead: &[(u64, String)],
        head: &str,
    ) -> Result<BaseMergeability, String> {
        let _lock = self.lock(Instant::now() + LOCAL_STEP)?;
        let heads: Vec<String> = std::iter::once(head.to_owned())
            .chain(ahead.iter().map(|(_, oid)| oid.clone()))
            .collect();
        let deadline = Instant::now() + GUARDED.fetch;
        let mut fresh = false;
        let mut failures = Vec::new();
        for attempt in 1..=2 {
            // Too little time for a second fetch: leave it to `repair`.
            if attempt > 1 && Instant::now() + LOCAL_STEP > deadline {
                break;
            }
            let started = Instant::now();
            let result = self
                .prepare(base, &heads, fresh, attempt == 1, GUARDED, deadline)
                .and_then(|()| {
                    let until = Instant::now() + GUARDED.replay;
                    replay(&self.clone_dir(), until, base, ahead, head)
                });
            match result {
                Ok(answer) => {
                    eprintln!(
                        "merge replay {}: {head} on {base} behind {} queued, attempt {attempt}, {:.1} s",
                        self.remote,
                        ahead.len(),
                        started.elapsed().as_secs_f32()
                    );
                    let _ = std::fs::remove_file(self.request_path());
                    if self.packs() > MAX_PACKS {
                        self.request_repair(base, &heads, true, None);
                    }
                    return Ok(answer);
                }
                Err(failure) => {
                    // A slow host is no reason to distrust the clone; any
                    // other failure is.
                    fresh |= !failure.timed_out;
                    failures.push(format!(
                        "attempt {attempt} ({:.1} s): {failure}",
                        started.elapsed().as_secs_f32()
                    ));
                }
            }
        }
        self.request_repair(base, &heads, fresh, None);
        Err(format!("{NO_ANSWER}{}", failures.join("; ")))
    }

    /// Finish what a failed [`Self::replay`] asked for, with a longer limit.
    /// Call it with no mutation guard held. `true` when the clone now holds the
    /// commits, so the caller can ask again from the start.
    pub(super) fn repair(&self) -> Result<bool, String> {
        if !self.request_path().is_file() {
            return Ok(false);
        }
        let _lock = self.lock(Instant::now() + LOCAL_STEP)?;
        let request = std::fs::read(self.request_path())
            .ok()
            .and_then(|bytes| serde_json::from_slice::<RepairRequest>(&bytes).ok());
        let Some(request) = request.filter(|request| {
            std::iter::once(&request.base)
                .chain(&request.heads)
                .all(|oid| super::is_full_sha(oid))
        }) else {
            // Another pass finished it, or it is unreadable: the next replay
            // that fails writes a new one.
            let _ = std::fs::remove_file(self.request_path());
            return Ok(false);
        };
        let now = chrono::Utc::now().timestamp();
        if request
            .failed_at
            .is_some_and(|at| (0..REPAIR_BACKOFF_S).contains(&(now - at)))
        {
            return Ok(false);
        }
        let started = Instant::now();
        let deadline = started + REPAIR.fetch;
        match self.prepare(
            &request.base,
            &request.heads,
            request.fresh,
            false,
            REPAIR,
            deadline,
        ) {
            Ok(()) => {
                std::fs::remove_file(self.request_path())
                    .map_err(|error| format!("merge replay repair request: {error}"))?;
                Ok(true)
            }
            Err(failure) => {
                self.request_repair(&request.base, &request.heads, request.fresh, Some(now));
                Err(format!(
                    "repair ({:.1} s): {failure}",
                    started.elapsed().as_secs_f32()
                ))
            }
        }
    }

    /// Run `ask`, and when it waits for a replay that failed, repair the clone
    /// and ask once more from the start. The repair can take minutes, so it
    /// runs while `ask` holds nothing, and every check in `ask` is read again.
    pub(super) fn ask_with_repair<T>(
        &self,
        mut ask: impl FnMut() -> T,
        error: impl Fn(&mut T) -> Option<&mut String>,
    ) -> T {
        let earlier = self.repair().err();
        let mut answer = ask();
        let Some(detail) = error(&mut answer).filter(|text| text.starts_with(NO_ANSWER)) else {
            return answer;
        };
        match earlier.map_or_else(|| self.repair(), Err) {
            Ok(true) => ask(),
            Ok(false) => answer,
            Err(failure) => {
                detail.push_str("; ");
                detail.push_str(&failure);
                answer
            }
        }
    }

    /// Best effort: without the request the next pass starts where this one did.
    fn request_repair(&self, base: &str, heads: &[String], fresh: bool, failed_at: Option<i64>) {
        // A failed repair keeps its time until a repair succeeds.
        let failed_at = failed_at.or_else(|| {
            let bytes = std::fs::read(self.request_path()).ok()?;
            serde_json::from_slice::<RepairRequest>(&bytes)
                .ok()?
                .failed_at
        });
        let request = RepairRequest {
            base: base.to_owned(),
            heads: heads.to_vec(),
            fresh,
            failed_at,
        };
        if let Ok(bytes) = serde_json::to_vec(&request) {
            let _ = std::fs::write(self.request_path(), bytes);
        }
    }

    fn lock(&self, deadline: Instant) -> Result<File, String> {
        std::fs::create_dir_all(&self.parent)
            .map_err(|error| format!("merge replay cache: {error}"))?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.parent.join(format!("{}.lock", self.name)))
            .map_err(|error| format!("merge replay cache lock: {error}"))?;
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(file),
                Err(error)
                    if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
                {
                    if Instant::now() >= deadline {
                        return Err("merge replay cache is in use by another pass".to_owned());
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(error) => return Err(format!("merge replay cache lock: {error}")),
            }
        }
    }

    fn packs(&self) -> usize {
        std::fs::read_dir(self.clone_dir().join("objects/pack")).map_or(0, |entries| {
            entries
                .flatten()
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"))
                .count()
        })
    }

    /// Make the clone hold `base` and `heads`. The caller holds the lock.
    fn prepare(
        &self,
        base: &str,
        heads: &[String],
        fresh: bool,
        first: bool,
        limits: Limits,
        deadline: Instant,
    ) -> Result<(), GitFailure> {
        let clone = self.clone_dir();
        if !fresh && clone.is_dir() {
            clear_interrupted(&clone);
            let limit = if first {
                deadline.min(Instant::now() + limits.first_fetch)
            } else {
                deadline
            };
            self.check_identity(&clone, base)?;
            return fetch(&clone, limit, base, heads);
        }
        // Build beside the old clone: an unreachable remote must not cost it.
        let staging = self.parent.join(format!("{}.new", self.name));
        remove_dir(&staging)?;
        std::fs::create_dir_all(&staging)
            .map_err(|error| format!("merge replay cache: {error}"))?;
        let built = self
            .init(&staging, base)
            .and_then(|()| fetch(&staging, deadline, base, heads));
        if let Err(failure) = built {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(failure);
        }
        remove_dir(&clone)?;
        std::fs::rename(&staging, &clone)
            .map_err(|error| format!("merge replay cache: {error}").into())
    }

    fn init(&self, dir: &Path, base: &str) -> Result<(), GitFailure> {
        let format = format!("--object-format={}", object_format(base));
        let local = || Instant::now() + LOCAL_STEP;
        checked_git(dir, local(), &["init", "--bare", "--quiet", &format])?;
        checked_git(dir, local(), &["config", "remote.origin.url", &self.remote])?;
        Ok(())
    }

    /// The clone must be a repository for this remote and object format.
    fn check_identity(&self, dir: &Path, base: &str) -> Result<(), GitFailure> {
        let local = || Instant::now() + LOCAL_STEP;
        let url = checked_git(dir, local(), &["config", "--get-all", "remote.origin.url"])?;
        let format = checked_git(dir, local(), &["rev-parse", "--show-object-format"])?;
        if url.trim() != self.remote || format.trim() != object_format(base) {
            return Err("merge replay cache belongs to another repository".into());
        }
        Ok(())
    }
}

fn object_format(oid: &str) -> &'static str {
    if oid.len() == 64 { "sha256" } else { "sha1" }
}

fn remove_dir(dir: &Path) -> Result<(), GitFailure> {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("merge replay cache: {error}").into())
        }
        _ => Ok(()),
    }
}

/// Remove what a killed git left behind. The caller holds the lock, and every
/// git of an earlier holder was reaped or died with its pass.
fn clear_interrupted(dir: &Path) {
    for lock in ["config.lock", "packed-refs.lock", "refs/shipyard/base.lock"] {
        let _ = std::fs::remove_file(dir.join(lock));
    }
    let Ok(entries) = std::fs::read_dir(dir.join("objects/pack")) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with("tmp_") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Fetch the named commits and prove that each one is present.
fn fetch(dir: &Path, deadline: Instant, base: &str, heads: &[String]) -> Result<(), GitFailure> {
    // The base ref is what git offers the server as already present; without
    // it every fetch would download the whole history again.
    let base_ref = format!("+{base}:{BASE_REF}");
    let mut args = vec![
        "fetch",
        "--progress",
        "--no-tags",
        "--no-write-fetch-head",
        "--filter=blob:none",
        "origin",
        &base_ref,
    ];
    args.extend(heads.iter().map(String::as_str));
    checked_git(dir, deadline, &args)?;
    let commits: Vec<String> = std::iter::once(base)
        .chain(heads.iter().map(String::as_str))
        .map(|oid| format!("{oid}^{{commit}}"))
        .collect();
    let mut args = vec!["rev-parse"];
    args.extend(commits.iter().map(String::as_str));
    let present = checked_git(dir, Instant::now() + LOCAL_STEP, &args)?;
    if present
        .lines()
        .ne(std::iter::once(base).chain(heads.iter().map(String::as_str)))
    {
        return Err("merge replay cache does not hold the exact commits".into());
    }
    Ok(())
}

pub(super) fn run_git(dir: &Path, deadline: Instant, args: &[&str]) -> Result<Output, GitFailure> {
    let started = Instant::now();
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .args(["--no-replace-objects", "-c", "gc.auto=0"])
        .args(["-c", "maintenance.auto=false"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        // A damaged clone must not be mistaken for a repository above it.
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap_or(dir))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Shipyard")
        .env("GIT_AUTHOR_EMAIL", "shipyard@example.invalid")
        .env("GIT_COMMITTER_NAME", "Shipyard")
        .env("GIT_COMMITTER_EMAIL", "shipyard@example.invalid");
    let label = format!("queue merge tree git {}", args[0]);
    crate::process::run_output_until(&mut command, deadline, label.as_str()).map_err(|error| {
        let (timed_out, stderr) = match &error {
            BoundedOutputError::TimedOut { stderr, .. } => (true, last_words(stderr)),
            _ => (false, String::new()),
        };
        GitFailure {
            text: format!(
                "{error} after {:.1} s{stderr}",
                started.elapsed().as_secs_f32()
            ),
            timed_out,
        }
    })
}

pub(super) fn checked_git(
    dir: &Path,
    deadline: Instant,
    args: &[&str],
) -> Result<String, GitFailure> {
    let started = Instant::now();
    let output = run_git(dir, deadline, args)?;
    if !output.status.success() {
        return Err(format!(
            "queue merge tree git {} {} after {:.1} s{}",
            args[0],
            output.status,
            started.elapsed().as_secs_f32(),
            last_words(&output.stderr)
        )
        .into());
    }
    String::from_utf8(output.stdout)
        .map_err(|error| format!("queue merge tree git {}: {error}", args[0]).into())
}

/// The last two lines git wrote, as `: a | b`. Git redraws a progress line
/// with a carriage return, so the last one says how far it came.
pub(super) fn last_words(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text
        .split(['\r', '\n'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    let tail = lines[lines.len().saturating_sub(2)..].join(" | ");
    let short: String = tail.chars().take(300).collect();
    format!(": {}", short.escape_debug())
}

#[cfg(test)]
#[path = "replay_cache/tests.rs"]
mod tests;
