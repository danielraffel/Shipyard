//! Kept repairs: a committed repair that could not be pushed, stored on this
//! host so that losing the lane's worktree never loses the commit.
//!
//! `shipyard claim keep` writes a git bundle and a record under
//! `<state-dir>/kept-repairs/<owner>~<name>/<pr>/`, then announces the commit
//! on the pull request. The next repair lane brings it into its worktree with
//! `shipyard claim resume`. The record ends when the pull request carries the
//! commit, merges or stays closed, or when someone runs `shipyard claim drop`.
//!
//! `shipyard claim retry` pushes a kept commit from this host once every check
//! passes (docs/claim-fence.md, "Keeping a repair that cannot be pushed"). It
//! only ever fast-forwards the head the repair started from, and it claims the
//! pull request last, right before the push. Otherwise it keeps the commit and
//! backs off. Nothing here merges, arms or enqueues anything.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use fs2::FileExt as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::claim_fence::{Fence, FenceEnv, FenceIo, Read, Write, check_push, claim_time};
use crate::head_approval::{COMMENT_RECORD_JQ, is_fleet_author, trusted_reviewer, verdict_line};

/// The claim owner a kept repair is announced under. It names a repair-lane
/// signer, so the fence judges it as one, and no fleet-pass lane uses the tag:
/// the lane's own `repair-claim-released: repair-lane/<slot>` does not end it.
pub(crate) const OWNER: &str = "repair-lane/kept";
const SCHEMA: u32 = 1;
/// How long a commit a repair lane has to resume keeps other repairers off:
/// one tick. After it the steward tells the next repairer to recover it.
const RESUME_CLAIM_MINUTES: i64 = 5;
/// How long the claim right before a push lasts: one git transfer.
const PUSH_CLAIM_MINUTES: i64 = 10;
/// The first retry waits one tick, the last ones an hour.
const MAX_BACKOFF_MINUTES: i64 = 60;
const PUSHED: &str = "this host pushed it";
/// [`Record::announced`] once the push claim is posted.
const CLAIMED: &str = "claimed";
/// A closed pull request may reopen, so its commit is kept this much longer.
const CLOSED_DAYS: i64 = 30;
/// The most of `--gate` a comment quotes. The record has all of it.
const QUOTED_GATE_CHARS: usize = 200;
const READ_TIMEOUT: Duration = Duration::from_secs(20);

/// What stopped the lane from pushing.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Blocker {
    /// Gates and receipt passed; only a check before the push could not be
    /// answered.
    PushCheck,
    NeedsReceipt,
    NeedsHost,
}

impl Blocker {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text {
            "push-check" => Some(Self::PushCheck),
            "needs-receipt" => Some(Self::NeedsReceipt),
            "needs-host" => Some(Self::NeedsHost),
            _ => None,
        }
    }

    /// The `reason=` word of the `pending-head:` line.
    fn reason(self) -> &'static str {
        match self {
            Self::NeedsReceipt => "needs-receipt",
            Self::PushCheck | Self::NeedsHost => "needs-host",
        }
    }
}

/// One kept commit.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Record {
    pub(crate) schema: u32,
    pub(crate) repo: String,
    pub(crate) pr: u64,
    /// The pull request head the repair started from.
    pub(crate) base_head: String,
    pub(crate) commit: String,
    pub(crate) blocker: Blocker,
    /// The gate that is missing, or the evidence that every gate passed.
    pub(crate) gate: String,
    /// The commit tracks a pre-push hook (`.githooks/pre-push`).
    pub(crate) has_push_hook: bool,
    pub(crate) bundle_sha256: String,
    pub(crate) kept_at: DateTime<Utc>,
    /// The last comment made for this record, saved before it is posted, so a
    /// store that cannot be written never repeats one.
    #[serde(default)]
    pub(crate) announced: Option<String>,
    #[serde(default)]
    pub(crate) attempts: u32,
    #[serde(default)]
    pub(crate) next_attempt_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub(crate) last_result: Option<String>,
}

impl Record {
    /// The gate text as posted. It is someone's free text: it is quoted as one
    /// short code span, so it cannot mention anyone, add markup or start a line
    /// of its own.
    fn quoted(&self) -> String {
        self.gate
            .chars()
            .take(QUOTED_GATE_CHARS)
            .map(|c| match c {
                '`' | '<' | '>' => '\'',
                ' '..='~' => c,
                _ => '?',
            })
            .collect()
    }

    /// What still stands between the commit and the branch, as posted.
    pub(crate) fn missing(&self) -> String {
        let quoted = self.quoted();
        match self.blocker {
            Blocker::PushCheck if self.has_push_hook => {
                format!(
                    "a push from a worktree, whose pre-push hook has to run; passed: `{quoted}`"
                )
            }
            Blocker::PushCheck => format!("only the push; passed: `{quoted}`"),
            Blocker::NeedsReceipt | Blocker::NeedsHost => format!("`{quoted}`"),
        }
    }

    /// The two owned lines, and what a reader can do about them.
    fn announcement(&self, now: DateTime<Utc>) -> String {
        format!(
            "repair-claim-released: {OWNER}\npending-head: {OWNER} {} until {} reason={} gate={}\n\n\
             This repair is committed but not pushed. The next repairer recovers it with \
             `shipyard claim resume --repo {} --pr {}` in its worktree instead of starting again.",
            self.commit,
            claim_time(now + ChronoDuration::minutes(RESUME_CLAIM_MINUTES)),
            self.blocker.reason(),
            self.missing(),
            self.repo,
            self.pr
        )
    }
}

/// The records under one state directory.
pub(crate) struct Store {
    root: PathBuf,
}

impl Store {
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn new(state_dir: &Path) -> Self {
        Self {
            root: state_dir.join("kept-repairs"),
        }
    }

    fn pr_dir(&self, repo: &str, pr: u64) -> PathBuf {
        self.root
            .join(repo.to_ascii_lowercase().replace('/', "~"))
            .join(pr.to_string())
    }

    pub(crate) fn bundle(&self, record: &Record) -> PathBuf {
        self.pr_dir(&record.repo, record.pr)
            .join(format!("{}.bundle", record.commit))
    }

    pub(crate) fn save(&self, record: &Record) -> Result<(), String> {
        let path = self.bundle(record).with_extension("json");
        crate::durable_file::replace_json(&path, record, true)
            .map_err(|error| format!("{}: {error}", path.display()))
    }

    /// Held while a record is removed or retried. It waits a second: a child
    /// that another thread is starting holds an ended lock until it execs.
    pub(crate) fn lock(&self) -> Result<std::fs::File, String> {
        let file = std::fs::create_dir_all(&self.root)
            .and_then(|()| std::fs::File::create(self.root.join(".lock")))
            .map_err(|error| format!("{}: {error}", self.root.display()))?;
        for _ in 0..20 {
            if file.try_lock_exclusive().is_ok() {
                return Ok(file);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(format!("another pass holds {}", self.root.display()))
    }

    /// The record goes first: a bundle without one is only disk space.
    pub(crate) fn remove(&self, record: &Record) -> Result<(), String> {
        let bundle = self.bundle(record);
        for path in [bundle.with_extension("json"), bundle] {
            match std::fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(format!("{}: {error}", path.display()));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Every record, newest first. A record that does not parse is an error
    /// for the caller to print, never a silent loss.
    pub(crate) fn all(&self) -> (Vec<Record>, Vec<String>) {
        let mut records = Vec::new();
        let mut errors = Vec::new();
        for dir in subdirectories(&self.root) {
            for pr in subdirectories(&dir) {
                let Ok(entries) = std::fs::read_dir(&pr) else {
                    errors.push(format!("{}: unreadable", pr.display()));
                    continue;
                };
                for path in entries.flatten().map(|entry| entry.path()) {
                    if path.extension().is_none_or(|ext| ext != "json") {
                        continue;
                    }
                    match std::fs::read(&path)
                        .map_err(|error| error.to_string())
                        .and_then(|raw| {
                            serde_json::from_slice::<Record>(&raw).map_err(|e| e.to_string())
                        }) {
                        Ok(record) if record.schema == SCHEMA => records.push(record),
                        Ok(record) => errors.push(format!(
                            "{}: schema {} is not {SCHEMA}",
                            path.display(),
                            record.schema
                        )),
                        Err(error) => errors.push(format!("{}: {error}", path.display())),
                    }
                }
            }
        }
        records.sort_by_key(|record| std::cmp::Reverse(record.kept_at));
        (records, errors)
    }

    /// The records of one pull request, newest first.
    pub(crate) fn of(&self, repo: &str, pr: u64) -> Vec<Record> {
        let mut records = self.all().0;
        records.retain(|record| record.repo.eq_ignore_ascii_case(repo) && record.pr == pr);
        records
    }
}

fn subdirectories(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir).map_or_else(
        |_| Vec::new(),
        |entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .collect()
        },
    )
}

/// The git work, so tests can point it at local repositories.
pub(crate) trait Git {
    /// Write `HEAD` of `worktree`, minus what `base_head` holds, to `bundle`.
    fn bundle(&self, worktree: &Path, base_head: &str, bundle: &Path) -> Result<(), String>;
    /// `HEAD` of `worktree`.
    fn head(&self, worktree: &Path) -> Result<String, String>;
    /// Whether `base` is an ancestor of `commit` in `worktree`.
    fn descends(&self, worktree: &Path, base: &str, commit: &str) -> Result<bool, String>;
    /// Whether `commit` tracks a pre-push hook.
    fn has_push_hook(&self, worktree: &Path, commit: &str) -> Result<bool, String>;
    /// A scratch repository that holds the bundled commit, checked to descend
    /// from the live `branch`. Fails when the branch is not at the record's base.
    fn prepare(
        &self,
        record: &Record,
        bundle: &Path,
        branch: &str,
    ) -> Result<tempfile::TempDir, String>;
    /// Fast-forward `branch` from the record's base to its commit.
    fn push(&self, scratch: &Path, record: &Record, branch: &str) -> Result<(), String>;
}

/// What `keep` was asked to store.
pub(crate) struct KeepRequest<'a> {
    pub(crate) repo: &'a str,
    pub(crate) pr: u64,
    pub(crate) base_head: &'a str,
    pub(crate) blocker: Blocker,
    pub(crate) gate: &'a str,
}

/// Store `HEAD` of `worktree`. `None` when it is the pull request's own head:
/// there is nothing to keep. The commit is on disk before this returns.
pub(crate) fn keep(
    store: &Store,
    git: &dyn Git,
    worktree: &Path,
    request: &KeepRequest<'_>,
    now: DateTime<Utc>,
) -> Result<Option<Record>, String> {
    let commit = git.head(worktree)?;
    if commit.eq_ignore_ascii_case(request.base_head) {
        return Ok(None);
    }
    if !git.descends(worktree, request.base_head, &commit)? {
        return Err(format!(
            "{commit} does not descend from the pull request head {}; it could never be pushed \
             without a force push",
            request.base_head
        ));
    }
    let mut record = Record {
        schema: SCHEMA,
        repo: request.repo.to_owned(),
        pr: request.pr,
        base_head: request.base_head.to_ascii_lowercase(),
        has_push_hook: git.has_push_hook(worktree, &commit)?,
        commit,
        blocker: request.blocker,
        gate: request.gate.to_owned(),
        bundle_sha256: String::new(),
        kept_at: now,
        announced: None,
        attempts: 0,
        next_attempt_at: None,
        last_result: None,
    };
    let bundle = store.bundle(&record);
    if let Some(parent) = bundle.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let partial = bundle.with_extension("partial");
    git.bundle(worktree, &record.base_head, &partial)?;
    let bytes =
        std::fs::read(&partial).map_err(|error| format!("{}: {error}", partial.display()))?;
    record.bundle_sha256 = sha256(&bytes);
    crate::durable_file::replace(&bundle, &bytes)
        .map_err(|error| format!("{}: {error}", bundle.display()))?;
    let _ = std::fs::remove_file(&partial);
    store.save(&record)?;
    Ok(Some(record))
}

/// A kept record, and whether it was announced.
pub(crate) type Kept = (Record, Result<(), String>);

/// [`keep`], then announce it, and say whether that worked. Under the lock from
/// before the record exists: a pass that ended it in between would otherwise
/// see it written again, without its bundle, and announced. The commit is kept
/// even when the lock is busy; the lock is then tried `tries` more times.
pub(crate) fn keep_and_announce(
    store: &Store,
    git: &dyn Git,
    write: Write<'_>,
    worktree: &Path,
    request: &KeepRequest<'_>,
    now: DateTime<Utc>,
    tries: u32,
) -> Result<Option<Kept>, String> {
    let mut lock = store.lock();
    let Some(mut record) = keep(store, git, worktree, request, now)? else {
        return Ok(None);
    };
    for _ in 0..tries {
        if lock.is_ok() {
            break;
        }
        lock = store.lock();
        // The pass that held it may have announced or ended the record.
        let mut stored = store.of(&record.repo, record.pr).into_iter();
        match stored.find(|stored| stored.commit == record.commit) {
            Some(stored) => record = stored,
            None => return Ok(Some((record, Ok(())))),
        }
    }
    let announced = lock.and_then(|_lock| {
        // Only one record may use the shared owner. Release every prior record
        // before announcing this one, including divergent repairs.
        for old in store.of(&record.repo, record.pr) {
            if old.commit != record.commit {
                finish_current(store, write, &old, "replaced by a newer kept repair")?;
            }
        }
        announce(store, write, &mut record, now)
    });
    Ok(Some((record, announced)))
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

/// Post the kept commit for other repairers, once.
pub(crate) fn announce(
    store: &Store,
    write: Write<'_>,
    record: &mut Record,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let body = record.announcement(now);
    post_once(store, write, record, "resume", &body)
}

/// Post `body` unless the record says it was, and save that before posting.
fn post_once(
    store: &Store,
    write: Write<'_>,
    record: &mut Record,
    state: &str,
    body: &str,
) -> Result<(), String> {
    if record.announced.as_deref() == Some(state) {
        return Ok(());
    }
    let before = record.announced.replace(state.to_owned());
    let posted = store
        .save(record)
        .and_then(|()| comment(write, record, body));
    if posted.is_err() {
        record.announced = before;
        let _ = store.save(record);
    }
    posted
}

/// End a record: post `why` with the release of the kept claim, then remove
/// the files. A post that failed or was cut short is tried again: a release
/// posted twice is harmless, one never posted leaves the steward asking.
pub(crate) fn finish(
    store: &Store,
    write: Write<'_>,
    record: &mut Record,
    why: &str,
) -> Result<(), String> {
    let repaired = if why == PUSHED {
        format!(
            "repaired: the kept repair commit is on the branch at {}\n",
            record.commit
        )
    } else {
        String::new()
    };
    let body = format!(
        "{repaired}repair-claim-released: {OWNER}\n\nThe kept repair commit {} is no longer kept: {why}. \
         Recorded when it was kept: `{}`",
        record.commit,
        record.quoted()
    );
    // Nothing is posted by a store that could not then forget the record.
    store.save(record)?;
    comment(write, record, &body)?;
    store.remove(record)
}

/// Finish a record only when the same bundle is still current for its pull
/// request. The caller holds the store lock while this check and finish run.
pub(crate) fn finish_current(
    store: &Store,
    write: Write<'_>,
    record: &Record,
    why: &str,
) -> Result<bool, String> {
    let Some(mut current) = store
        .of(&record.repo, record.pr)
        .into_iter()
        .find(|candidate| {
            candidate.commit == record.commit
                && candidate.base_head == record.base_head
                && candidate.bundle_sha256 == record.bundle_sha256
                && candidate.kept_at == record.kept_at
        })
    else {
        return Ok(false);
    };
    finish(store, write, &mut current, why)?;
    Ok(true)
}

fn comment(write: Write<'_>, record: &Record, body: &str) -> Result<(), String> {
    write(
        &record.repo,
        &[
            "api".to_owned(),
            format!("repos/{}/issues/{}/comments", record.repo, record.pr),
            "--raw-field".to_owned(),
            format!("body={body}"),
        ],
    )
    .map(drop)
}

/// What one retry did with a kept commit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Outcome {
    /// Not due yet.
    Waiting,
    /// Pushed by this host.
    Pushed,
    /// Nobody needs it any more.
    Finished(&'static str),
    /// Kept, for a repair lane to resume.
    Resume(String),
    /// Kept; this host tries again after a backoff.
    Deferred(String),
}

/// One retry of `record`, under [`Store::lock`].
pub(crate) fn retry(
    store: &Store,
    git: &dyn Git,
    io: &FenceIo<'_>,
    write: Write<'_>,
    record: &mut Record,
) -> Outcome {
    if record.next_attempt_at.is_some_and(|at| io.now < at) {
        return Outcome::Waiting;
    }
    let mut outcome = attempt(store, git, io, write, record).unwrap_or_else(Outcome::Deferred);
    let over = match &outcome {
        Outcome::Pushed => Some(PUSHED),
        Outcome::Finished(why) => Some(*why),
        _ => None,
    };
    if let Some(why) = over
        && let Err(error) = finish(store, write, record, why)
    {
        outcome = Outcome::Deferred(format!("{why}, but its record could not end: {error}"));
    }
    if let Outcome::Deferred(why) | Outcome::Resume(why) = &mut outcome {
        // `keep` could not post it.
        if record.announced.is_none()
            && let Err(error) = announce(store, write, record, io.now)
        {
            *why = format!("{why}; not announced: {error}");
        }
        record.attempts = record.attempts.saturating_add(1);
        let minutes = (5_i64 << record.attempts.saturating_sub(1).min(5)).min(MAX_BACKOFF_MINUTES);
        record.next_attempt_at = Some(io.now + ChronoDuration::minutes(minutes));
        record.last_result = Some(why.clone());
        if let Err(error) = store.save(record) {
            *why = format!("{why}; the record could not be saved: {error}");
        }
    }
    outcome
}

fn attempt(
    store: &Store,
    git: &dyn Git,
    io: &FenceIo<'_>,
    write: Write<'_>,
    record: &mut Record,
) -> Result<Outcome, String> {
    let pull = read_pull(io.read, &record.repo, record.pr)?;
    if pull.head == record.commit && record.announced.as_deref() == Some(CLAIMED) {
        // An earlier pass pushed it and could not say so.
        return Ok(Outcome::Pushed);
    }
    if let Some(why) = over(io.read, record, &pull, io.now)? {
        return Ok(Outcome::Finished(why));
    }
    if pull.closed_at.is_some() {
        return Err("the pull request is closed; kept in case it reopens".to_owned());
    }
    if pull.head != record.base_head {
        return Ok(Outcome::Resume(format!(
            "the pull request moved from {} to {}; merge and test again",
            record.base_head, pull.head
        )));
    }
    if record.blocker != Blocker::PushCheck || record.has_push_hook {
        return Ok(Outcome::Resume(format!("it needs {}", record.missing())));
    }
    if !pull.head_repo.eq_ignore_ascii_case(&record.repo) {
        return Ok(Outcome::Resume(format!(
            "the head branch is in {:?}, not {}",
            pull.head_repo, record.repo
        )));
    }
    if pull.draft {
        return Err("the pull request is a draft".to_owned());
    }
    refuse_approved(io.read, record, &pull)?;
    let scratch = git.prepare(record, &store.bundle(record), &pull.branch)?;
    // Last, so that a claim or a hold posted during the work above counts.
    check_fence(io, record, &pull.branch)?;
    refuse_approved(io.read, record, &pull)?;
    if read_pull(io.read, &record.repo, record.pr)? != pull {
        return Err("the pull request changed during the checks".to_owned());
    }
    // One claim comment per record: a push that keeps failing stays quiet.
    if record.announced.as_deref() != Some("push failed") {
        let until = claim_time(io.now + ChronoDuration::minutes(PUSH_CLAIM_MINUTES));
        let body = format!(
            "repair-claim: {OWNER} until {until}\n\nEvery check passed; this host is pushing the \
             kept repair commit {}.",
            record.commit
        );
        post_once(store, write, record, CLAIMED, &body)?;
    }
    if let Err(error) = git.push(scratch.path(), record, &pull.branch) {
        let body = record.announcement(io.now);
        let released = post_once(store, write, record, "push failed", &body);
        return Err(match released {
            Ok(()) => error,
            Err(why) => format!("{error}; claim not released: {why}"),
        });
    }
    record.announced = Some(CLAIMED.to_owned());
    Ok(Outcome::Pushed)
}

/// Whether the claim fence lets a repair lane push `branch` now.
fn check_fence(io: &FenceIo<'_>, record: &Record, branch: &str) -> Result<(), String> {
    // The fence has its own deadline, which the reads before it do not use up.
    let start = (io.elapsed)();
    let elapsed = || (io.elapsed)().saturating_sub(start);
    // It allows a branch with no open pull request. Here there is one, so a
    // list without it is not an answer.
    let read = |repo: &str, args: &[String], timeout: Duration| {
        let out = (io.read)(repo, args, timeout)?;
        let listed = || out.lines().any(|line| line.trim() == record.pr.to_string());
        if args.iter().any(|arg| arg.contains("/pulls?state=open")) && !listed() {
            return Err(format!(
                "#{} is not among the open pull requests",
                record.pr
            ));
        }
        Ok(out)
    };
    let env = FenceEnv {
        owner: Some(OWNER.to_owned()),
        enabled: true,
        records: Vec::new(),
    };
    let io = FenceIo {
        read: &read,
        sleep: io.sleep,
        elapsed: &elapsed,
        now: io.now,
    };
    match check_push(&io, &env, &record.repo, &[branch.to_owned()]).fence {
        Fence::Allow => Ok(()),
        other => Err(other
            .message()
            .unwrap_or_else(|| "the claim fence did not answer".to_owned())),
    }
}

#[derive(Eq, PartialEq)]
pub(crate) struct Pull {
    head: String,
    branch: String,
    head_repo: String,
    base: String,
    draft: bool,
    merged: bool,
    closed_at: Option<DateTime<Utc>>,
}

fn api(read: Read<'_>, repo: &str, path: String, extra: &[&str]) -> Result<String, String> {
    let mut args = vec!["api".to_owned(), path];
    args.extend(extra.iter().map(|arg| (*arg).to_owned()));
    read(repo, &args, READ_TIMEOUT)
}

pub(crate) fn read_pull(read: Read<'_>, repo: &str, pr: u64) -> Result<Pull, String> {
    let what = format!("{repo}#{pr}");
    let raw = api(read, repo, format!("repos/{repo}/pulls/{pr}"), &[])?;
    let value: Value =
        serde_json::from_str(&raw).map_err(|error| format!("{what} was not JSON: {error}"))?;
    let text = |pointer: &str| {
        value
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("{what} has no {pointer}"))
    };
    Ok(Pull {
        closed_at: match text("/state")?.as_str() {
            "open" => None,
            _ => Some(
                text("/closed_at")?
                    .parse()
                    .map_err(|error| format!("{what} closed_at: {error}"))?,
            ),
        },
        merged: value["merged"] == true,
        head: text("/head/sha")?.to_ascii_lowercase(),
        branch: text("/head/ref")?,
        // A deleted fork reads as null, which is not this repository.
        head_repo: text("/head/repo/full_name").unwrap_or_default(),
        base: text("/base/ref")?,
        draft: value["draft"] != false,
    })
}

/// Why nobody needs `record` any more. `None` while someone does.
pub(crate) fn over(
    read: Read<'_>,
    record: &Record,
    pull: &Pull,
    now: DateTime<Utc>,
) -> Result<Option<&'static str>, String> {
    Ok(if pull.head == record.commit {
        Some("it is the head of the pull request")
    } else if pull.merged {
        Some("the pull request merged")
    } else if pull
        .closed_at
        .is_some_and(|at| now - at > ChronoDuration::days(CLOSED_DAYS))
    {
        Some("the pull request stayed closed")
    } else if pull.head != record.base_head
        && contains(read, &record.repo, &record.commit, &pull.head)?
    {
        Some("the pull request contains it")
    } else {
        None
    })
}

/// Whether `head` already contains `commit`. GitHub answers 404 for a commit
/// it has never seen, which a kept commit normally is.
fn contains(read: Read<'_>, repo: &str, commit: &str, head: &str) -> Result<bool, String> {
    match api(
        read,
        repo,
        format!("repos/{repo}/compare/{commit}...{head}"),
        &["--jq", ".status"],
    ) {
        Ok(status) => Ok(matches!(status.trim(), "ahead" | "identical")),
        Err(error) if error.ends_with("Not Found (HTTP 404)") => Ok(false),
        Err(error) => Err(format!("compare unreadable: {error}")),
    }
}

/// The contexts `base` requires, from its rulesets and classic protection.
/// GitHub's `Branch not protected` 404 is an answer (no classic protection, so
/// the rulesets are the whole list). Every other failure is unreadable.
pub(crate) fn required_contexts(
    read: Read<'_>,
    repo: &str,
    base: &str,
) -> Result<Vec<String>, String> {
    let base = base.replace('/', "%2F");
    let rules = api(
        read,
        repo,
        format!("repos/{repo}/rules/branches/{base}?per_page=100"),
        &["--paginate", "--jq", ".[] | select(.type == \"required_status_checks\") | .parameters.required_status_checks[].context"],
    )
    .map_err(|error| format!("branch rules unreadable: {error}"))?;
    let classic = match api(
        read,
        repo,
        format!("repos/{repo}/branches/{base}/protection/required_status_checks"),
        &["--jq", ".contexts[]"],
    ) {
        Ok(contexts) => contexts,
        Err(error)
            if error.ends_with("gh: Branch not protected (HTTP 404)")
                || error.ends_with("gh: Required status checks not enabled (HTTP 404)") =>
        {
            String::new()
        }
        Err(error) => return Err(format!("classic protection unreadable: {error}")),
    };
    let mut contexts: Vec<String> = rules
        .lines()
        .chain(classic.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    contexts.sort();
    contexts.dedup();
    Ok(contexts)
}

const VERDICT: &str = "review-verdict";
/// Reviews as [`COMMENT_RECORD_JQ`] gives comments, with the verdict each is.
const REVIEW_RECORD_JQ: &str = ".[] | {APPROVED: \"APPROVE\", CHANGES_REQUESTED: \"HOLD\"}[.state] as $verdict | select($verdict) | {login: .user.login, type: .user.type, association: .author_association, at: .submitted_at, body: \"verdict: \\($verdict) head:\\(.commit_id)\"}";

/// One result of a status context or check run. Skipped, cancelled and timed
/// out are neither passed nor red: they are run again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Check {
    Passed,
    Red,
    Running,
    Other,
}

struct Entry<'a> {
    check: Check,
    start: &'a str,
    end: &'a str,
    name: &'a str,
}

impl<'a> Entry<'a> {
    fn parse(line: &'a str) -> Result<Self, String> {
        let mut fields = line.splitn(4, '\t');
        let mut field = || {
            fields
                .next()
                .ok_or_else(|| format!("{line:?} is no result"))
        };
        let check = match field()? {
            "success" => Check::Passed,
            "failure" | "error" | "action_required" | "startup_failure" => Check::Red,
            "skipped" | "neutral" | "cancelled" | "timed_out" | "stale" => Check::Other,
            _ => Check::Running,
        };
        let (start, end, name) = (field()?, field()?, field()?);
        // Unfinished sorts after every time.
        let end = if check == Check::Running { "~" } else { end };
        Ok(Self {
            check,
            start,
            end,
            name,
        })
    }

    fn is_after(&self, other: &Self) -> bool {
        let known = [self.start, self.end, other.start, other.end];
        known.iter().all(|time| !time.is_empty())
            && self.start > other.start
            && self.end > other.end
    }
}

fn parse_entries(lines: &str) -> Result<Vec<Entry<'_>>, String> {
    let lines = lines.lines().filter(|line| !line.is_empty());
    lines.map(Entry::parse).collect()
}

/// The newest of one context's results: it began and ended after every
/// different one. The API lists the newest per suite, not per name, so an old
/// failure stays next to the success that replaced it.
fn newest(name: &str, entries: &[&Entry<'_>]) -> Result<Option<Check>, String> {
    // A verdict job that was skipped or cancelled judged nothing.
    let entries: Vec<_> = entries
        .iter()
        .filter(|entry| entry.name == name)
        .filter(|entry| name != VERDICT || entry.check != Check::Other)
        .collect();
    let newest = entries.iter().find(|entry| {
        entries
            .iter()
            .all(|other| other.check == entry.check || entry.is_after(other))
    });
    match newest {
        Some(entry) => Ok(Some(entry.check)),
        None if entries.is_empty() => Ok(None),
        None => Err(format!("the newest result of {name} cannot be told")),
    }
}

/// A push voids an approval, so an approved head is left to land unless
/// another required check is red. Whatever cannot be told is an error, and
/// then nothing is pushed.
fn refuse_approved(read: Read<'_>, record: &Record, pull: &Pull) -> Result<(), String> {
    let (repo, head) = (&record.repo, &pull.head);
    let required = required_contexts(read, repo, &pull.base)?;
    let list = |what: &str, jq: &str| {
        let path = format!("repos/{repo}/commits/{head}/{what}?per_page=100");
        api(read, repo, path, &["--paginate", "--jq", jq])
            .map_err(|error| format!("{what} unreadable: {error}"))
    };
    let statuses = list(
        "status",
        ".statuses[] | [.state, .created_at, .updated_at, .context] | join(\"\\t\")",
    )?;
    let runs = list(
        "check-runs",
        ".check_runs[] | [.conclusion // .status, .started_at, .completed_at, .name] \
         | join(\"\\t\")",
    )?;
    let (statuses, runs) = (parse_entries(&statuses)?, parse_entries(&runs)?);
    if !verdict_passed(&statuses, &runs)? && !approved_by_comment(read, record, head)? {
        return Ok(());
    }
    let results: Vec<_> = statuses.iter().chain(&runs).collect();
    for context in required.iter().filter(|context| *context != VERDICT) {
        if newest(context, &results)? == Some(Check::Red) {
            return Ok(());
        }
    }
    Err("the live head is approved, with no other required check red".to_owned())
}

/// Whether the `review-verdict` job approved the head. Its status is the
/// answer: the job's run is also red when it could not read the pull request,
/// and then it posts no status. So a run that is not over before a green
/// status, and did not pass, leaves the answer open.
fn verdict_passed(statuses: &[Entry<'_>], runs: &[Entry<'_>]) -> Result<bool, String> {
    let all: Vec<_> = statuses.iter().chain(runs).collect();
    let judged = |entry: &&Entry<'_>| entry.name == VERDICT && entry.check == Check::Running;
    if runs.iter().any(|run| judged(&run)) {
        return Err("the head is being judged".to_owned());
    }
    let passed = |entry: &Entry<'_>| entry.name == VERDICT && entry.check == Check::Passed;
    if statuses.iter().any(passed) {
        return match newest(VERDICT, &all)? {
            Some(Check::Passed) => Ok(true),
            _ => Err("a verdict job failed after the head was approved".to_owned()),
        };
    }
    if statuses.iter().any(|status| status.name == VERDICT) {
        return Ok(false);
    }
    Ok(newest(VERDICT, &all)? == Some(Check::Passed))
}

/// Whether the newest verdict on exactly `head`, in a comment or a review, is
/// an approval. A repository without the `review-verdict` job has only these.
/// They count from the authors the pull request relay trusts.
fn approved_by_comment(read: Read<'_>, record: &Record, head: &str) -> Result<bool, String> {
    let (repo, pr) = (&record.repo, record.pr);
    let list = |path: String, jq: &str| {
        api(read, repo, path, &["--paginate", "--jq", jq])
            .map_err(|error| format!("verdicts unreadable: {error}"))
    };
    let raw = list(
        format!("repos/{repo}/issues/{pr}/comments?per_page=100"),
        COMMENT_RECORD_JQ,
    )? + "\n"
        + &list(
            format!("repos/{repo}/pulls/{pr}/reviews?per_page=100"),
            REVIEW_RECORD_JQ,
        )?;
    let mut newest: Option<(DateTime<Utc>, bool)> = None;
    for line in raw.lines().filter(|line| !line.trim().is_empty()) {
        let value: Value =
            serde_json::from_str(line).map_err(|error| format!("a verdict was cut: {error}"))?;
        let text = |key: &str| value[key].as_str();
        let Some((approve, _)) = verdict_line(text("body").unwrap_or_default())
            .filter(|(_, named)| named.eq_ignore_ascii_case(head))
        else {
            continue;
        };
        let login = text("login").unwrap_or_default();
        if !trusted_reviewer(login, text("association"), None)
            || (is_fleet_author(login) && text("type") != Some("Bot"))
        {
            continue;
        }
        let at = text("at").and_then(|at| at.parse().ok());
        let at = at.ok_or("a verdict on the head has no time")?;
        // Of two at one time the approval counts.
        newest = newest.max(Some((at, approve)));
    }
    Ok(newest.is_some_and(|(_, approve)| approve))
}
