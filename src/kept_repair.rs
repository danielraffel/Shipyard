//! Kept repairs: a committed repair that could not be pushed, stored on this
//! host so that losing the lane's worktree never loses the commit.
//!
//! `shipyard claim keep` writes a git bundle and a record under
//! `<state-dir>/kept-repairs/<owner>~<name>/<pr>/`, then announces the commit
//! on the pull request. The next repair lane brings it into its worktree with
//! `shipyard claim resume`.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};

use crate::claim_fence::{Write, claim_time};

/// The claim owner a kept repair is announced under. It names a repair-lane
/// signer, so the fence judges it as one, and no fleet-pass lane uses the tag:
/// the lane's own `repair-claim-released: repair-lane/<slot>` does not end it.
pub(crate) const OWNER: &str = "repair-lane/kept";
const SCHEMA: u32 = 1;
/// How long a commit a repair lane has to resume keeps other repairers off:
/// one tick. After it the steward tells the next repairer to recover it.
const RESUME_CLAIM_MINUTES: i64 = 5;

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
    /// What the last announcement said (`resume`).
    #[serde(default)]
    pub(crate) announced: Option<String>,
}

impl Record {
    /// The two owned lines, and what a reader can do about them.
    fn announcement(&self, now: DateTime<Utc>) -> String {
        format!(
            "repair-claim-released: {OWNER}\npending-head: {OWNER} {} until {} reason={} gate={}\n\n\
             This repair is committed but not pushed. The next repairer recovers it with \
             `shipyard claim resume --repo {} --pr {}` in its worktree instead of starting again.",
            self.commit,
            claim_time(now + ChronoDuration::minutes(RESUME_CLAIM_MINUTES)),
            self.blocker.reason(),
            self.gate,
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

    pub(crate) fn newest(&self, repo: &str, pr: u64) -> Option<Record> {
        self.all()
            .0
            .into_iter()
            .find(|record| record.repo.eq_ignore_ascii_case(repo) && record.pr == pr)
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

pub(crate) fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

/// Post the kept commit for other repairers, once. It is already on disk, so a
/// failed post loses nothing.
pub(crate) fn announce(
    store: &Store,
    write: Write<'_>,
    record: &mut Record,
    now: DateTime<Utc>,
) -> Result<(), String> {
    comment(write, record, &record.announcement(now))?;
    record.announced = Some("resume".to_owned());
    store.save(record)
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
