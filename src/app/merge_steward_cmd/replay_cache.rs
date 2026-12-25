//! The local repository in which a merge into the live base is replayed.
//!
//! One bare, blob-less clone per repository is kept below
//! `<state_dir>/merge-replay/`, so a replay fetches only the commits it does
//! not have yet. Unpacking a large repository's whole history for every pull
//! request outlasted the time limit on a busy host, and approved heads stayed
//! out of the merge queue.
//!
//! The clone only supplies objects. Every question names its commits by full
//! object id, and each id must resolve to itself before a replay starts, so a
//! stale clone cannot answer for another base or head. After any git failure
//! except a timeout the next attempt builds a new clone beside the old one and
//! swaps them once it is complete. One file lock covers fetch, replay and swap.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fs2::FileExt as _;
use serde::{Deserialize, Serialize};

use super::base_mergeability::{BaseMergeability, checked_git, replay, split_slug};

/// All fetches of one replay together, while the pass holds the mutation guard,
/// and the first of them into an existing clone, which leaves time for a second.
const FETCH: (Duration, Duration) = (Duration::from_secs(45), Duration::from_secs(25));
const REPLAY: Duration = Duration::from_secs(30);
/// The fetch of a repair, which runs with no guard held.
const REPAIR: Duration = Duration::from_secs(150);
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

/// Why a git step gave no answer.
#[derive(Debug)]
pub(super) struct GitFailure {
    pub(super) text: String,
    pub(super) timed_out: bool,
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
    fetch_limits: (Duration, Duration),
    pass_deadline: Option<Instant>,
}

impl ReplayCache {
    /// `pass_deadline` ends the steward pass this cache works for.
    pub(super) fn new(
        state_dir: &Path,
        repo: &str,
        pass_deadline: Option<Instant>,
    ) -> Result<Self, String> {
        let (owner, name) = split_slug(repo)?;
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
            fetch_limits: FETCH,
            pass_deadline,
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
        let (all, first) = self.fetch_limits;
        let deadline = Instant::now() + all;
        let mut fresh = false;
        let mut failures = Vec::new();
        for attempt in 1..=2 {
            // Too little time for a second fetch: leave it to `repair`.
            if attempt > 1 && Instant::now() + LOCAL_STEP > deadline {
                break;
            }
            let started = Instant::now();
            let update = started + if attempt == 1 { first } else { all };
            let result = self
                .prepare(base, &heads, fresh, update.min(deadline), deadline)
                .and_then(|()| {
                    let until = Instant::now() + REPLAY;
                    replay(&self.clone_dir(), until, base, ahead, head)
                });
            match result {
                Ok(answer) => {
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
        // Without time for it, the request waits for the next pass.
        if !self.request_path().is_file()
            || super::pass_budget::deadline_passed(
                self.pass_deadline.and_then(|end| end.checked_sub(REPAIR)),
            )
        {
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
        let deadline = started + REPAIR;
        match self.prepare(
            &request.base,
            &request.heads,
            request.fresh,
            deadline,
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
        while let Err(error) = file.try_lock_exclusive() {
            if Instant::now() >= deadline {
                return Err(format!(
                    "merge replay cache is in use by another pass: {error}"
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(file)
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
        update_deadline: Instant,
        deadline: Instant,
    ) -> Result<(), GitFailure> {
        let clone = self.clone_dir();
        if !fresh && clone.is_dir() {
            let get_url = ["config", "--get-all", "remote.origin.url"];
            let url = checked_git(&clone, Instant::now() + LOCAL_STEP, &get_url)?;
            if url.trim() != self.remote {
                return Err("merge replay cache belongs to another repository"
                    .to_owned()
                    .into());
            }
            return fetch(&clone, update_deadline, base, heads);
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
        let format = if base.len() == 64 {
            "--object-format=sha256"
        } else {
            "--object-format=sha1"
        };
        let local = || Instant::now() + LOCAL_STEP;
        checked_git(dir, local(), &["init", "--bare", "--quiet", format])?;
        checked_git(dir, local(), &["config", "remote.origin.url", &self.remote])?;
        Ok(())
    }
}

fn remove_dir(dir: &Path) -> Result<(), GitFailure> {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("merge replay cache: {error}").into())
        }
        _ => Ok(()),
    }
}

/// Fetch the named commits and prove that each one is present.
fn fetch(dir: &Path, deadline: Instant, base: &str, heads: &[String]) -> Result<(), GitFailure> {
    // The base ref is what git offers the server as already present; without
    // it every fetch would download the whole history again.
    let base_ref = format!("+{base}:{BASE_REF}");
    let mut args = vec!["fetch", "--progress", "--no-tags", "--no-write-fetch-head"];
    args.extend(["--filter=blob:none", "origin", &base_ref]);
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
        return Err("merge replay cache does not hold the exact commits"
            .to_owned()
            .into());
    }
    Ok(())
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
