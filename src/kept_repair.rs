//! Kept repairs: a committed repair that could not be pushed, stored on this
//! host so that losing the lane's worktree never loses the commit.
//!
//! `shipyard claim keep` writes a git bundle and a record under
//! `<state-dir>/kept-repairs/<owner>~<name>/<pr>/`, then announces the commit
//! on the pull request. The next repair lane brings it into its worktree with
//! `shipyard claim resume`. The record ends when the pull request carries the
//! commit, merges or stays closed, or when someone runs `shipyard claim drop`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use fs2::FileExt as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::claim_fence::{Read, Write, claim_time};

/// The claim owner a kept repair is announced under. It names a repair-lane
/// signer, so the fence judges it as one, and no fleet-pass lane uses the tag:
/// the lane's own `repair-claim-released: repair-lane/<slot>` does not end it.
pub(crate) const OWNER: &str = "repair-lane/kept";
const SCHEMA: u32 = 1;
/// How long a commit a repair lane has to resume keeps other repairers off:
/// one tick. After it the steward tells the next repairer to recover it.
const RESUME_CLAIM_MINUTES: i64 = 5;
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
}

impl Record {
    /// What still stands between the commit and the branch, as posted. The
    /// gate text is someone's free text: it is quoted as one short code span,
    /// so it cannot mention anyone, add markup or start a line of its own.
    pub(crate) fn missing(&self) -> String {
        let quoted: String = self
            .gate
            .chars()
            .take(QUOTED_GATE_CHARS)
            .map(|c| match c {
                '`' | '<' | '>' => '\'',
                ' '..='~' => c,
                _ => '?',
            })
            .collect();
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
    let body = format!(
        "repair-claim-released: {OWNER}\n\nThe kept repair commit {} is no longer kept: {why}.",
        record.commit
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

pub(crate) struct Pull {
    head: String,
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
