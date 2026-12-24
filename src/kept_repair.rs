//! Kept repairs: a committed repair that could not be pushed, stored on this
//! host so that losing the lane's worktree never loses the commit.
//!
//! `shipyard claim keep` writes a git bundle and a record under
//! `<state-dir>/kept-repairs/<owner>~<name>/<pr>/`, then announces the commit
//! on the pull request. `shipyard claim retry` runs from the steward tick and
//! pushes a kept commit once every check it needs can be read. It pushes only
//! when all of these hold:
//!
//! * the pull request is open and its live head is still the head the repair
//!   started from, so the push is a plain fast-forward. A moved head is never
//!   pushed to: the commit has to be merged and tested again by a repair lane
//!   (`shipyard claim resume`);
//! * the lane recorded that its gates and its review receipt had passed
//!   ([`Blocker::PushCheck`]), and the repository tracks no pre-push hook,
//!   which a push from here would not run;
//! * no other session holds a live claim and no hold label is set
//!   ([`crate::claim_fence::check_push`], judged as a repair lane, so an
//!   unreadable answer refuses);
//! * the live head is not approved, or a required check on it is red.
//!
//! A read that fails keeps the commit and backs off. Nothing here merges,
//! arms or enqueues anything.

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::claim_fence::{Fence, FenceEnv, FenceIo, Read, Write, check_push, claim_time};

/// The claim owner a kept repair is announced under. It names a repair-lane
/// signer, so the fence judges it as one, and no fleet-pass lane uses the tag:
/// the lane's own `repair-claim-released: repair-lane/<slot>` does not end it.
pub(crate) const OWNER: &str = "repair-lane/kept";
const SCHEMA: u32 = 1;
/// How long an announced commit this host will push keeps other repairers off.
const PUSH_CLAIM_HOURS: i64 = 2;
/// How long a commit a repair lane has to resume keeps other repairers off:
/// one tick. After it the steward tells the next repairer to recover it.
const RESUME_CLAIM_MINUTES: i64 = 5;
const READ_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_BACKOFF_MINUTES: i64 = 60;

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
    /// What the last announcement said (`push`, `resume` or `moved:<head>`).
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
    /// Whether this host may push the commit itself.
    fn pushable(&self) -> bool {
        self.blocker == Blocker::PushCheck && !self.has_push_hook
    }

    /// The two owned lines, and what a reader can do about them.
    fn announcement(&self, now: DateTime<Utc>, moved_to: Option<&str>) -> String {
        let gate = &self.gate;
        let pending = |until: DateTime<Utc>| {
            format!(
                "pending-head: {OWNER} {} until {} reason={} gate={gate}",
                self.commit,
                claim_time(until),
                self.blocker.reason()
            )
        };
        if self.pushable() && moved_to.is_none() {
            let until = now + ChronoDuration::hours(PUSH_CLAIM_HOURS);
            // The claim line is for readers that do not know pending heads.
            return format!(
                "repair-claim: {OWNER} until {}\n{}\n\nThis repair is committed and tested, and \
                 a check before its push could not be read. The commit is kept on the fleet \
                 host, which pushes it when the check answers. No owner action is needed.",
                claim_time(until),
                pending(until)
            );
        }
        let why = moved_to.map_or_else(
            || "It still needs the gate named above.".to_owned(),
            |head| {
                format!(
                    "The pull request moved to {head} since, so it needs a merge and a new test \
                     run."
                )
            },
        );
        format!(
            "repair-claim-released: {OWNER}\n{}\n\nThis repair is committed but not pushed. {why} \
             The next repairer recovers it with `shipyard claim resume --repo {} --pr {}` in its \
             worktree instead of starting again.",
            pending(now + ChronoDuration::minutes(RESUME_CLAIM_MINUTES)),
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

    pub(crate) fn lock_path(&self) -> PathBuf {
        self.root.join(".lock")
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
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

    /// Drop `record` and every older one for its pull request. A commit kept
    /// while this pass ran stays. Each record goes before its bundle, so a
    /// crash leaves a bundle with no record, never a record with no bundle.
    fn remove(&self, record: &Record) -> Result<(), String> {
        for old in self.all().0.into_iter().filter(|old| {
            old.repo.eq_ignore_ascii_case(&record.repo)
                && old.pr == record.pr
                && old.kept_at <= record.kept_at
        }) {
            let bundle = self.bundle(&old);
            for file in [bundle.with_extension("json"), bundle] {
                match std::fs::remove_file(&file) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Err(format!("{}: {error}", file.display()));
                    }
                    _ => {}
                }
            }
        }
        // Not empty when a newer commit is kept there.
        let _ = std::fs::remove_dir(self.pr_dir(&record.repo, record.pr));
        Ok(())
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
    /// Push the bundled commit to `branch`, as a plain fast-forward.
    fn push(&self, record: &Record, bundle: &Path, branch: &str) -> Result<(), String>;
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

pub(crate) fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

/// Post what the record's state means for other repairers, once per state.
/// The commit is already on disk, so a failed post loses nothing: the next
/// retry posts it.
pub(crate) fn announce(
    store: &Store,
    write: Write<'_>,
    record: &mut Record,
    moved_to: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let state = moved_to.map_or_else(
        || if record.pushable() { "push" } else { "resume" }.to_owned(),
        |head| format!("moved:{head}"),
    );
    if record.announced.as_deref() == Some(state.as_str()) {
        return Ok(());
    }
    comment(write, record, &record.announcement(now, moved_to))?;
    record.announced = Some(state);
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

/// What one retry did with a kept commit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Outcome {
    /// Not due yet.
    Waiting,
    /// Pushed by this pass, and the pull request head reads as the commit.
    Pushed,
    /// The pull request already carries the commit, or it closed.
    Finished(&'static str),
    /// Kept, for a repair lane to resume.
    Resume(String),
    /// Kept; this host tries again after a backoff.
    Deferred(String),
}

struct Pull {
    state: String,
    head: String,
    branch: String,
    head_repo: String,
    base: String,
}

/// One retry of `record`. Removes it only when the pull request carries the
/// commit or has closed.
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
    let outcome = attempt(store, git, io, write, record).unwrap_or_else(Outcome::Deferred);
    match &outcome {
        Outcome::Pushed | Outcome::Finished(_) => {
            if let Err(error) = store.remove(record) {
                return Outcome::Deferred(format!("the kept files could not be removed: {error}"));
            }
        }
        Outcome::Deferred(why) | Outcome::Resume(why) => {
            record.attempts = record.attempts.saturating_add(1);
            let minutes =
                (5_i64 << record.attempts.saturating_sub(1).min(5)).min(MAX_BACKOFF_MINUTES);
            record.next_attempt_at = Some(io.now + ChronoDuration::minutes(minutes));
            record.last_result = Some(why.clone());
            if let Err(error) = store.save(record) {
                return Outcome::Deferred(format!("{why}; the record could not be saved: {error}"));
            }
        }
        Outcome::Waiting => {}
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
    if pull.state != "open" {
        return Ok(Outcome::Finished("the pull request closed"));
    }
    if pull.head == record.commit {
        finish_comment(write, record)?;
        return Ok(Outcome::Finished(
            "the pull request head is the kept commit",
        ));
    }
    if pull.head != record.base_head {
        if contains(io.read, &record.repo, &record.commit, &pull.head)? {
            finish_comment(write, record)?;
            return Ok(Outcome::Finished(
                "the pull request contains the kept commit",
            ));
        }
        announce(store, write, record, Some(&pull.head), io.now)?;
        return Ok(Outcome::Resume(format!(
            "the pull request moved from {} to {}; merge and test again",
            record.base_head, pull.head
        )));
    }
    announce(store, write, record, None, io.now)?;
    if !record.pushable() {
        return Ok(Outcome::Resume(if record.blocker == Blocker::PushCheck {
            "the repository has a pre-push hook, which only a repair lane's worktree runs"
                .to_owned()
        } else {
            format!("it still needs {}", record.gate)
        }));
    }
    if !pull.head_repo.eq_ignore_ascii_case(&record.repo) {
        return Ok(Outcome::Resume(format!(
            "the head branch is in {}, not {}",
            pull.head_repo, record.repo
        )));
    }
    if approved_and_green(io.read, &record.repo, &pull)? {
        return Err("the live head is approved with no red required check".to_owned());
    }
    // Last, so that a claim or a hold posted during the reads above counts.
    let env = FenceEnv {
        owner: Some(OWNER.to_owned()),
        enabled: true,
        records: Vec::new(),
    };
    let fence = check_push(io, &env, &record.repo, std::slice::from_ref(&pull.branch));
    if !matches!(fence.fence, Fence::Allow) {
        return Err(fence
            .fence
            .message()
            .unwrap_or_else(|| "the claim fence did not answer".to_owned()));
    }
    git.push(record, &store.bundle(record), &pull.branch)?;
    let live = read_pull(io.read, &record.repo, record.pr)?;
    if live.head != record.commit {
        return Err(format!(
            "pushed, but the pull request head still reads {}",
            live.head
        ));
    }
    finish_comment(write, record)?;
    Ok(Outcome::Pushed)
}

/// Tell reviewers the repaired head is there and end the kept claim.
fn finish_comment(write: Write<'_>, record: &Record) -> Result<(), String> {
    comment(
        write,
        record,
        &format!(
            "repaired: the kept repair commit is on the branch at {}\n\
             repair-claim-released: {OWNER}\n\nEvidence recorded when it was kept: {}",
            record.commit, record.gate
        ),
    )
}

fn api(read: Read<'_>, repo: &str, path: String, extra: &[&str]) -> Result<String, String> {
    let mut args = vec!["api".to_owned(), path];
    args.extend(extra.iter().map(|arg| (*arg).to_owned()));
    read(repo, &args, READ_TIMEOUT)
}

fn parsed(raw: &str, what: &str) -> Result<Value, String> {
    serde_json::from_str(raw).map_err(|error| format!("{what} was not JSON: {error}"))
}

fn text(value: &Value, pointer: &str, what: &str) -> Result<String, String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("{what} has no {pointer}"))
}

fn read_pull(read: Read<'_>, repo: &str, pr: u64) -> Result<Pull, String> {
    let what = format!("{repo}#{pr}");
    let value = parsed(
        &api(read, repo, format!("repos/{repo}/pulls/{pr}"), &[])?,
        &what,
    )?;
    Ok(Pull {
        state: text(&value, "/state", &what)?,
        head: text(&value, "/head/sha", &what)?.to_ascii_lowercase(),
        branch: text(&value, "/head/ref", &what)?,
        // A deleted fork reads as null, which is not this repository.
        head_repo: text(&value, "/head/repo/full_name", &what).unwrap_or_default(),
        base: text(&value, "/base/ref", &what)?,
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

/// A push voids an approval, so an approved head with no red required check is
/// left to land. The kept commit waits, and goes when the pull request closes.
fn approved_and_green(read: Read<'_>, repo: &str, pull: &Pull) -> Result<bool, String> {
    let required = required_contexts(read, repo, &pull.base)?;
    let head = &pull.head;
    let statuses = api(
        read,
        repo,
        format!("repos/{repo}/commits/{head}/status?per_page=100"),
        &[
            "--paginate",
            "--jq",
            ".statuses[] | \"\\(.state)\\t\\(.context)\"",
        ],
    )
    .map_err(|error| format!("statuses unreadable: {error}"))?;
    let runs = api(
        read,
        repo,
        format!("repos/{repo}/commits/{head}/check-runs?per_page=100"),
        &[
            "--paginate",
            "--jq",
            ".check_runs[] | \"\\(.conclusion // .status)\\t\\(.name)\"",
        ],
    )
    .map_err(|error| format!("check runs unreadable: {error}"))?;
    let outcomes: Vec<(&str, &str)> = statuses
        .lines()
        .chain(runs.lines())
        .filter_map(|line| line.split_once('\t'))
        .collect();
    let approved = outcomes
        .iter()
        .any(|(state, name)| *name == "review-verdict" && *state == "success");
    let required_failed = outcomes.iter().any(|(state, name)| {
        required.iter().any(|context| context == name)
            && matches!(
                *state,
                "failure"
                    | "error"
                    | "timed_out"
                    | "cancelled"
                    | "action_required"
                    | "startup_failure"
            )
    });
    Ok(approved && !required_failed)
}
