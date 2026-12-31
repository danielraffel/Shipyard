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
use crate::work_claim::MADE_ON;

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
/// A commit whose push was tried this often is left to a repair lane, so that
/// a push that cannot work does not claim the pull request again and again.
const MAX_PUSHES: u32 = 4;
/// A closed pull request may reopen, so its commit is kept this much longer.
const CLOSED_DAYS: i64 = 30;
/// The most of `--gate` a comment quotes. The record has all of it.
const QUOTED_GATE_CHARS: usize = 200;
/// Names a scratch directory in the store, so that a later pass can remove it.
pub(crate) const SCRATCH: &str = ".push-";
/// The same for one `keep`, which may run beside a retry pass: only an old one is removed.
pub(crate) const KEEP_SCRATCH: &str = ".keep-";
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
    /// How many pushes were claimed on the pull request and then begun.
    #[serde(default)]
    pub(crate) pushes: u32,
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
        let stopped = if self.pushes >= MAX_PUSHES {
            format!(
                " This host has stopped trying: {} pushes did not land.",
                self.pushes
            )
        } else {
            String::new()
        };
        format!(
            "repair-claim-released: {OWNER}\npending-head: {OWNER} {} until {} reason={} gate={}\n\n\
             This repair is committed but not pushed.{stopped} {MADE_ON}{}. While that is \
             the pull request's head, the next repairer recovers it with \
             `shipyard claim resume --repo {} --pr {}` in its worktree instead of starting again. \
             If the head is another commit, this repair is based on an older head and cannot be \
             pushed as it is: start from the pull request's head.",
            self.commit,
            claim_time(now + ChronoDuration::minutes(RESUME_CLAIM_MINUTES)),
            self.blocker.reason(),
            self.missing(),
            self.base_head,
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

    /// Named by its checksum, so a commit that is kept again never overwrites the bundle that
    /// the current record names.
    fn named(&self, record: &Record) -> PathBuf {
        let sum = record.bundle_sha256.get(..16).unwrap_or_default();
        self.pr_dir(&record.repo, record.pr)
            .join(format!("{}.{sum}.bundle", record.commit))
    }

    /// The bundle of a stored record. One from an earlier version has the commit's name alone.
    pub(crate) fn bundle(&self, record: &Record) -> PathBuf {
        let named = self.named(record);
        let before = named.with_file_name(format!("{}.bundle", record.commit));
        if before.exists() && !named.exists() {
            before
        } else {
            named
        }
    }

    /// What the bundle of a stored record holds. `None` when it is certain that it is gone or damaged.
    fn intact(&self, record: &Record) -> Result<Option<Vec<u8>>, String> {
        let path = self.bundle(record);
        match std::fs::read(&path) {
            Ok(bytes) => Ok((sha256(&bytes) == record.bundle_sha256).then_some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }

    pub(crate) fn path(&self, record: &Record) -> PathBuf {
        self.pr_dir(&record.repo, record.pr)
            .join(format!("{}.json", record.commit))
    }

    /// Remove the bundles of the record's commit but `current`.
    fn drop_bundles(&self, record: &Record, current: Option<&Path>) -> Result<(), String> {
        let entries = std::fs::read_dir(self.pr_dir(&record.repo, record.pr));
        for entry in entries.into_iter().flatten().flatten() {
            let path = entry.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if Some(path.as_path()) != current
                && name.starts_with(&record.commit)
                && name.ends_with(".bundle")
            {
                std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            }
        }
        Ok(())
    }

    /// Refused when the same commit was kept again meanwhile: this record is
    /// not the current one then.
    pub(crate) fn save(&self, record: &Record) -> Result<(), String> {
        let _files = self.files()?;
        if self.kept_again(record)? {
            return Err(format!("{} was kept again meanwhile", record.commit));
        }
        self.write(record)
    }

    /// Held only while files are written or removed, never during a transfer or
    /// a post: `keep` has to write also when another pass holds [`Self::lock`].
    fn files(&self) -> Result<std::fs::File, String> {
        std::fs::create_dir_all(&self.root)
            .and_then(|()| std::fs::File::create(self.root.join(".files")))
            .and_then(|file| file.lock_exclusive().map(|()| file))
            .map_err(|error| format!("{}: {error}", self.root.display()))
    }

    /// The stored record of the same commit. An error when one is there and cannot be read: its
    /// bundle may be the only whole one, so nothing is replaced or removed then.
    fn stored(&self, record: &Record) -> Result<Option<Record>, String> {
        let path = self.path(record);
        let raw = match std::fs::read(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            read => read.unwrap_or_default(),
        };
        let stored = serde_json::from_slice::<Record>(&raw).ok();
        let stored = stored.filter(|stored| stored.schema == SCHEMA);
        let error = || format!("{}: the kept record cannot be read", path.display());
        stored.ok_or_else(error).map(Some)
    }

    /// Whether the store now holds the commit of `record` from another `keep`.
    fn kept_again(&self, record: &Record) -> Result<bool, String> {
        Ok(self.stored(record)?.is_some_and(|stored| {
            stored.kept_at != record.kept_at || stored.bundle_sha256 != record.bundle_sha256
        }))
    }

    fn write(&self, record: &Record) -> Result<(), String> {
        let path = self.path(record);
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

    /// The record goes first: a bundle without one is only disk space. The files
    /// stay when the same commit was kept again meanwhile.
    pub(crate) fn remove(&self, record: &Record) -> Result<(), String> {
        let _files = self.files()?;
        if self.kept_again(record)? {
            return Ok(());
        }
        let path = self.path(record);
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("{}: {error}", path.display()))
            }
            _ => self.drop_bundles(record, None),
        }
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

    /// Whether the record is the one that its pull request is about: the comments name only that
    /// one, `retry` works on it, and the shared claim is its own. The others wait.
    fn is_first(&self, record: &Record) -> bool {
        let first = self.of(&record.repo, record.pr).into_iter().next();
        first.is_none_or(|first| first.commit == record.commit)
    }

    /// The records of one pull request, the one that was started last first.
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
    /// Write the record's commit from `worktree` to `bundle`, with everything that the pull
    /// request's head did not yet share with the default branch. An error when a part of that
    /// cannot be found. `scratch` is a directory for this work alone.
    fn bundle(
        &self,
        worktree: &Path,
        record: &Record,
        scratch: &Path,
        bundle: &Path,
    ) -> Result<(), String>;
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
    /// The commit the remote's `branch` is at now, empty when it is gone.
    fn remote_head(&self, scratch: &Path, branch: &str) -> Result<String, String>;
}

/// What `keep` was asked to store.
pub(crate) struct KeepRequest<'a> {
    pub(crate) repo: &'a str,
    pub(crate) pr: u64,
    pub(crate) base_head: &'a str,
    pub(crate) blocker: Blocker,
    pub(crate) gate: &'a str,
}

/// A commit with its bundle, ready to be stored.
pub(crate) struct Prepared {
    record: Record,
    bundle: Vec<u8>,
}

/// Bundle `HEAD` of `worktree`. `None` when it is the pull request's own head:
/// there is nothing to keep. This can take minutes, so it needs no lock and
/// leaves nothing in the store.
pub(crate) fn prepare_keep(
    store: &Store,
    git: &dyn Git,
    worktree: &Path,
    request: &KeepRequest<'_>,
    now: DateTime<Utc>,
) -> Result<Option<Prepared>, String> {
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
        pushes: 0,
        attempts: 0,
        next_attempt_at: None,
        last_result: None,
    };
    // A directory of its own: a killed git leaves `<name>.lock`, which refused every later try.
    std::fs::create_dir_all(store.root())
        .map_err(|error| format!("{}: {error}", store.root().display()))?;
    let scratch = tempfile::Builder::new()
        .prefix(KEEP_SCRATCH)
        .tempdir_in(store.root())
        .map_err(|error| format!("{}: {error}", store.root().display()))?;
    let _running = scratch_lock(scratch.path())?;
    let partial = scratch.path().join("repair.bundle");
    git.bundle(worktree, &record, scratch.path(), &partial)?;
    let bundle =
        std::fs::read(&partial).map_err(|error| format!("{}: {error}", partial.display()))?;
    record.bundle_sha256 = sha256(&bundle);
    Ok(Some(Prepared { record, bundle }))
}

/// Held by the `keep` that works in the scratch directory `dir`: whoever gets it may clear that.
pub(crate) fn scratch_lock(dir: &Path) -> Result<std::fs::File, String> {
    std::fs::File::create(dir.join(".lock"))
        .and_then(|file| file.try_lock_exclusive().map(|()| file))
        .map_err(|error| format!("{}: {error}", dir.display()))
}

/// The commits that a bundle builds on. Its header is text and ends at the first empty line;
/// `-<commit> <subject>` is one of these. `None` when it cannot be read.
pub(crate) fn builds_on(bundle: &[u8]) -> Option<Vec<String>> {
    let header = bundle.split(|byte| *byte == b'\n');
    header
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.strip_prefix(b"-"))
        .map(|line| {
            let commit = line.split(|byte| *byte == b' ').next()?;
            (matches!(commit.len(), 40 | 64) && commit.iter().all(u8::is_ascii_hexdigit))
                .then(|| String::from_utf8_lossy(commit).into_owned())
        })
        .collect()
}

/// Whether everything that `bundle` needs from GitHub is surely history that `other` needs too.
fn needs_no_more(git: &dyn Git, worktree: &Path, bundle: &[u8], other: &[u8]) -> bool {
    let within = |need: &str, other: &String| git.descends(worktree, need, other) == Ok(true);
    let both = builds_on(bundle).zip(builds_on(other));
    both.is_some_and(|(needs, others)| {
        (needs.iter()).all(|need| others.iter().any(|other| within(need, other)))
    })
}

/// Put a prepared commit into the store, unless a later `keep` of the same commit did so. It is
/// on disk before this returns. A stored bundle stays unless the new one surely needs no more.
pub(crate) fn publish(
    store: &Store,
    git: &dyn Git,
    worktree: &Path,
    prepared: Prepared,
) -> Result<Record, String> {
    let (mut record, mut bundle) = (prepared.record, prepared.bundle);
    let _files = store.files()?;
    if let Some(old) = store.stored(&record)?
        && let Some(bytes) = store.intact(&old)?
    {
        if old.kept_at > record.kept_at {
            return Ok(old);
        }
        if !needs_no_more(git, worktree, &bundle, &bytes) {
            (record.bundle_sha256, bundle) = (old.bundle_sha256, bytes);
        }
    }
    let path = store.named(&record);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    crate::durable_file::replace(&path, &bundle)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    store.write(&record)?;
    store.drop_bundles(&record, Some(&path))?;
    Ok(record)
}

/// A kept record, and whether it was announced.
pub(crate) type Kept = (Record, Result<(), String>);

/// Bundle the commit, then store and announce it, and say whether the announcement worked. Other
/// repairs need the store meanwhile, so the bundle is made before the lock is taken. The lock is
/// held from before the record exists: a pass could otherwise end it before it is announced. The
/// commit is kept even when the lock is busy; the lock is then tried `tries` more times.
pub(crate) fn keep_and_announce(
    store: &Store,
    git: &dyn Git,
    write: Write<'_>,
    worktree: &Path,
    request: &KeepRequest<'_>,
    clock: &dyn Fn() -> DateTime<Utc>,
    tries: u32,
) -> Result<Option<Kept>, String> {
    let Some(prepared) = prepare_keep(store, git, worktree, request, clock())? else {
        return Ok(None);
    };
    let mut lock = store.lock();
    let mut record = publish(store, git, worktree, prepared)?;
    for _ in 0..tries {
        if lock.is_ok() {
            break;
        }
        lock = store.lock();
        // The pass that held it may have announced or ended the record.
        match store.stored(&record)? {
            Some(stored) => record = stored,
            None => return Ok(Some((record, Ok(())))),
        }
    }
    let bundle = store.intact(&record)?.ok_or("its bundle is damaged")?;
    let announced = lock.and_then(|_lock| {
        // A stored repair ends only when it was started earlier, its own commit is an ancestor of
        // this one, and this bundle needs no more from GitHub: nothing is lost. Any other stays.
        for old in store.of(&record.repo, record.pr) {
            if old.kept_at < record.kept_at
                && git.descends(worktree, &old.commit, &record.commit) == Ok(true)
                && (store.intact(&old)?)
                    .is_none_or(|old| needs_no_more(git, worktree, &bundle, &old))
            {
                finish_current(store, write, &old, "replaced by a newer kept repair")?;
            }
        }
        if !store.is_first(&record) {
            return Err("a repair that was started later is kept; this one waits".to_owned());
        }
        announce(store, write, &mut record, clock())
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
    if !store.is_first(record) {
        // The release would end the claim of the one that is.
        return store.remove(record);
    }
    // Nothing is posted by a store that could not then forget the record.
    store.save(record)?;
    comment(write, record, &body)?;
    store.remove(record)?;
    // The next one is announced again, because that release ended its claim too.
    if let Some(mut next) = store.of(&record.repo, record.pr).into_iter().next()
        && next.announced.take().is_some()
    {
        store.save(&next)?;
    }
    Ok(())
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
    if matches!(outcome, Outcome::Resume(_)) && record.announced.as_deref() == Some(CLAIMED) {
        // A claimed push did not land, and no pass has said so.
        record.announced = None;
    }
    if matches!(&outcome, Outcome::Deferred(why) if why == HELD_AND_APPROVED) {
        // The merge gate takes that HOLD as final, so the pull request would
        // wait forever, neither pushed to nor admitted.
        let body = format!(
            "{}\n\nThis host does not push it, because {HELD_AND_APPROVED}. The HOLD still \
             refuses the head, so this pull request cannot land until someone pushes a new head: \
             resume the kept commit, test it and push it.",
            record.announcement(clock(io))
        );
        if let Err(error) = post_once(store, write, record, "held", &body) {
            outcome = Outcome::Deferred(format!("{HELD_AND_APPROVED}; not announced: {error}"));
        }
    }
    if let Outcome::Deferred(why) | Outcome::Resume(why) = &mut outcome {
        // `keep` could not post it.
        if record.announced.is_none()
            && let Err(error) = announce(store, write, record, io.now)
        {
            *why = format!("{why}; not announced: {error}");
        }
        record.attempts = record.attempts.saturating_add(1);
        record.next_attempt_at = Some(io.now + backoff(record));
        record.last_result = Some(why.clone());
        if let Err(error) = store.save(record) {
            *why = format!("{why}; the record could not be saved: {error}");
        }
    }
    outcome
}

/// 5 minutes, doubled with every attempt, and after a push 5, 15 and 45
/// minutes, so that an outage of up to an hour does not use up the pushes.
fn backoff(record: &Record) -> ChronoDuration {
    let steps = |count: u32| count.saturating_sub(1).min(4);
    let minutes = match record.pushes {
        0 => 0,
        pushes => 5 * 3_i64.pow(steps(pushes)),
    };
    let minutes = minutes.max(5 << steps(record.attempts));
    ChronoDuration::minutes(minutes.min(MAX_BACKOFF_MINUTES))
}

fn attempt(
    store: &Store,
    git: &dyn Git,
    io: &FenceIo<'_>,
    write: Write<'_>,
    record: &mut Record,
) -> Result<Outcome, String> {
    let pull = read_pull(io.read, &record.repo, record.pr)?;
    if pull.head == record.commit && record.pushes > 0 {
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
    if record.pushes >= MAX_PUSHES {
        return Ok(Outcome::Resume(format!(
            "{} pushes did not land",
            record.pushes
        )));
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
    claim(store, io, write, record)?;
    let Err(error) = git.push(scratch.path(), record, &pull.branch) else {
        return Ok(Outcome::Pushed);
    };
    // The push may have landed although git reports an error.
    match git.remote_head(scratch.path(), &pull.branch) {
        Ok(head) if head == record.commit => Ok(Outcome::Pushed),
        Ok(_) => {
            let body = record.announcement(clock(io));
            let released = post_once(store, write, record, "push failed", &body);
            Err(match released {
                Ok(()) => error,
                Err(why) => format!("{error}; claim not released: {why}"),
            })
        }
        // Say nothing: the next pass reads the head, and the claim expires.
        Err(why) => Err(format!(
            "{error}; whether it landed could not be read: {why}"
        )),
    }
}

/// The time now. `io.now` is when this retry began.
pub(crate) fn clock(io: &FenceIo<'_>) -> DateTime<Utc> {
    io.now + ChronoDuration::from_std((io.elapsed)()).unwrap_or_default()
}

/// Claim the pull request for one push. An earlier claim proves nothing: it
/// was released or expired, or a pass was killed before it was posted. The
/// record is written before the comment and after it, so a store that cannot
/// count the push gets neither.
fn claim(
    store: &Store,
    io: &FenceIo<'_>,
    write: Write<'_>,
    record: &mut Record,
) -> Result<(), String> {
    store.save(record)?;
    let until = claim_time(clock(io) + ChronoDuration::minutes(PUSH_CLAIM_MINUTES));
    let body = format!(
        "repair-claim: {OWNER} until {until}\n\nEvery check passed; this host is pushing the \
         kept repair commit {}.",
        record.commit
    );
    comment(write, record, &body)?;
    record.announced = Some(CLAIMED.to_owned());
    record.pushes += 1;
    // For a pass that is killed before it can set this.
    record.next_attempt_at = Some(clock(io) + backoff(record));
    store.save(record)
}

/// Whether the claim fence lets a repair lane push `branch` now.
pub(crate) fn check_fence(io: &FenceIo<'_>, record: &Record, branch: &str) -> Result<(), String> {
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
        proofs: Vec::new(),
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
    pub(crate) head: String,
    pub(crate) branch: String,
    pub(crate) head_repo: String,
    author: String,
    pub(crate) base: String,
    pub(crate) draft: bool,
    merged: bool,
    pub(crate) closed_at: Option<DateTime<Utc>>,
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
        author: text("/user/login")?,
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
const HELD_AND_APPROVED: &str = "the head has a HOLD and a later APPROVE";
/// How many merges of the base an approval is looked for under.
const MAX_MERGES: usize = 10;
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
pub(crate) fn refuse_approved(read: Read<'_>, record: &Record, pull: &Pull) -> Result<(), String> {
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
    if !verdict_passed(&statuses, &runs)? {
        let has_job = statuses.iter().any(|status| status.name == VERDICT);
        if !approved_by_comment(read, record, pull, has_job)? {
            return Ok(());
        }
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
/// There an approval may also carry over a merge of the base, which no comment
/// says, so a merge on top of an approved commit is no answer.
fn approved_by_comment(
    read: Read<'_>,
    record: &Record,
    pull: &Pull,
    has_job: bool,
) -> Result<bool, String> {
    let verdicts = read_verdicts(read, record, &pull.author)?;
    let on = |commit: &str| {
        let named = |verdict: &&CommitVerdict| verdict.commit.eq_ignore_ascii_case(commit);
        // Of two at one time the approval counts.
        let newest = verdicts.iter().filter(named);
        let newest = newest.max_by_key(|verdict| (verdict.at, verdict.approve));
        let unknown = verdicts
            .iter()
            .filter(named)
            .find(|verdict| !verdict.trusted);
        unknown.map_or(Ok(newest), |verdict| {
            Err(format!("an unknown reviewer approved {}", verdict.commit))
        })
    };
    if let Some(newest) = on(&pull.head)? {
        let refused = |verdict: &CommitVerdict| !verdict.approve && verdict.commit == newest.commit;
        if newest.approve && verdicts.iter().any(refused) {
            return Err(HELD_AND_APPROVED.to_owned());
        }
        return Ok(newest.approve);
    }
    if has_job {
        return Ok(false);
    }
    let mut commit = pull.head.clone();
    for _ in 0..MAX_MERGES {
        let path = format!("repos/{}/commits/{commit}", record.repo);
        let parents = api(read, &record.repo, path, &["--jq", ".parents[].sha"])
            .map_err(|error| format!("commit unreadable: {error}"))?;
        let parents: Vec<_> = parents.split_whitespace().collect();
        if parents.len() < 2 {
            return Ok(false);
        }
        let mut below = None;
        for parent in &parents {
            below = below.or(on(parent)?);
        }
        match below {
            Some(newest) if newest.approve => {
                return Err("the head is a merge on top of an approved commit".to_owned());
            }
            Some(_) => return Ok(false),
            None => {}
        }
        parents[0].clone_into(&mut commit);
    }
    Err("the head is a merge on top of too many others".to_owned())
}

struct CommitVerdict {
    commit: String,
    approve: bool,
    at: DateTime<Utc>,
    /// Its author is one the pull request relay trusts.
    trusted: bool,
}

/// Every verdict that may count. The pull request's own author has none, as in
/// the merge gate, unless it is the App all agents share. A stranger cannot
/// hold a head, but an approval by one may be from a reviewer that only the
/// repository's settings name.
fn read_verdicts(
    read: Read<'_>,
    record: &Record,
    author: &str,
) -> Result<Vec<CommitVerdict>, String> {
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
    let mut verdicts = Vec::new();
    for line in raw.lines().filter(|line| !line.trim().is_empty()) {
        let value: Value =
            serde_json::from_str(line).map_err(|error| format!("a verdict was cut: {error}"))?;
        let text = |key: &str| value[key].as_str();
        let Some((approve, commit)) = verdict_line(text("body").unwrap_or_default()) else {
            continue;
        };
        let login = text("login").unwrap_or_default();
        let trusted = trusted_reviewer(login, text("association"), Some(author))
            && (!is_fleet_author(login) || text("type") == Some("Bot"));
        if !trusted && (!approve || login.eq_ignore_ascii_case(author)) {
            continue;
        }
        let at = text("at").and_then(|at| at.parse().ok());
        verdicts.push(CommitVerdict {
            commit,
            approve,
            at: at.ok_or("a verdict has no time")?,
            trusted,
        });
    }
    Ok(verdicts)
}
