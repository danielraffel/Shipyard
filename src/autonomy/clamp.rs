//! The host clamp: the off switch for a repository's autonomous acts, kept in
//! the steward host's state directory so it works with CI, GitHub and the
//! merge path all broken.
//!
//! `shipyard autonomy off --repo X --reason ...` writes
//! `<state>/autonomy/<owner>__<repo>.clamp.json` (temp file plus rename) and
//! appends one row to `<state>/autonomy/switch.jsonl`. `--all` also writes the
//! fleet clamp `_all.clamp.json`, which every repository reads, so one added
//! to the fleet later starts clamped. The precedent is `merge_queue/HOLD`: a
//! state file written by a CLI verb, never a hand edit of a config.
//!
//! `off` and `resume` each hold an exclusive lock on
//! `<state>/autonomy/switch.lock` from their first read to their last write,
//! so they never interleave. The steward pass only reads and never takes it.
//!
//! A clamp lowers actions, never restrictions: it forces every group C knob
//! in [`super::KNOBS`] to shadow, report, dry-run or off, whatever the base
//! config says, and touches nothing in groups A, B or D. It never undoes
//! anything already in flight.
//!
//! The steward reads it at the start of each repository pass, through
//! [`evaluate`]. It reads it again right before each dwell act and each
//! removal, cancel and re-enqueue it writes; retries (infra and transient
//! re-runs) keep the pass-start read.
//! The rules that keep it lower-only:
//!
//! * The steward binds each clamp it sees to the highest base epoch it has
//!   ever read for the repository, in its own ledger ([`Memory`]). A pass
//!   that could not read an epoch (no config, a malformed `[autonomy]`, a
//!   failed read) binds and releases nothing. A bound clamp stays in force
//!   until the base config carries a higher epoch (a reviewed pull request)
//!   or, for a manual clamp, until `shipyard autonomy resume` logs a resume
//!   row for it. A clamp a stop rule wrote is lifted only by a higher epoch.
//! * Deleting the file does not lift it: the steward remembers it, keeps it
//!   in force and reports `autonomy_clamp_missing`. An `off` row in
//!   `switch.jsonl` whose file was deleted before the steward ever read it is
//!   bound the same way.
//! * A clamp file that does not parse, or names a level or origin this build
//!   does not know, means off for that pass. So does an unreadable
//!   `switch.jsonl`.
//! * `halt` is reserved: it parses and orders above `off`, and today acts as
//!   `off`. Stopping landing under `halt` comes with its own change.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{repo_slug, state_subdir};

/// The pseudo-repository of the fleet clamp.
pub const FLEET: &str = "_all";
/// The audit log of every off and resume.
pub const SWITCH_LOG: &str = "switch.jsonl";
/// The lock file `off` and `resume` hold exclusively, so they never overlap.
pub const SWITCH_LOCK: &str = "switch.lock";
/// How long `off` or `resume` waits for the other to finish.
const SWITCH_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How far a clamp lowers.
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// Every group C act forced down. Landing keeps running.
    #[default]
    Off,
    /// Reserved: also stops landing. Acts as `off` until its change lands.
    Halt,
}

impl Level {
    /// The file value.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Halt => "halt",
        }
    }
}

/// Who wrote a clamp, which decides what lifts it.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// A person or agent ran `shipyard autonomy off`; `resume` lifts it.
    #[default]
    Manual,
    /// A stop rule tripped; only a higher base epoch lifts it.
    StopRule,
}

/// A clamp file.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClampFile {
    /// Schema version (1).
    pub schema: u32,
    /// Unique id; `resume` names it.
    pub id: String,
    /// `owner/name`, or [`FLEET`].
    pub repo: String,
    /// How far it lowers.
    pub level: Level,
    /// Who wrote it.
    pub origin: Origin,
    /// Why.
    pub reason: String,
    /// The host that wrote it.
    pub host: String,
    /// The session that wrote it, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// When.
    pub at: DateTime<Utc>,
    /// The base epoch the writer knew, if any; the steward binds the clamp
    /// to at least the base epoch it reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<u64>,
}

/// One row of `switch.jsonl`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SwitchRow {
    /// When.
    pub at: DateTime<Utc>,
    /// `off` or `resume`.
    pub action: String,
    /// `owner/name`, or [`FLEET`].
    pub repo: String,
    /// The clamp id.
    pub id: String,
    /// The clamp level.
    pub level: Level,
    /// The clamp origin.
    pub origin: Origin,
    /// Why.
    pub reason: String,
    /// The host.
    pub host: String,
    /// The session, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

/// What reading one clamp file found.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileRead {
    /// No file.
    Absent,
    /// A well-formed clamp.
    Valid(ClampFile),
    /// A file that is there but cannot be read or parsed: off.
    Malformed(String),
}

/// Where `repo`'s clamp lives ([`FLEET`] for the fleet clamp).
#[must_use]
pub fn clamp_path(state_dir: &Path, repo: &str) -> PathBuf {
    let stem = if repo == FLEET {
        FLEET.to_owned()
    } else {
        repo_slug(repo)
    };
    state_subdir(state_dir).join(format!("{stem}.clamp.json"))
}

/// The switch log.
#[must_use]
pub fn switch_path(state_dir: &Path) -> PathBuf {
    state_subdir(state_dir).join(SWITCH_LOG)
}

/// Read one clamp file. A file of the wrong repository is malformed.
#[must_use]
pub fn read_file(state_dir: &Path, repo: &str) -> FileRead {
    let path = clamp_path(state_dir, repo);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return FileRead::Absent,
        Err(error) => return FileRead::Malformed(format!("{}: {error}", path.display())),
    };
    match serde_json::from_str::<ClampFile>(&text) {
        Ok(clamp) if clamp.schema == 1 && clamp.repo.eq_ignore_ascii_case(repo) => {
            FileRead::Valid(clamp)
        }
        Ok(clamp) => FileRead::Malformed(format!(
            "{}: schema {} for {}, expected schema 1 for {repo}",
            path.display(),
            clamp.schema,
            clamp.repo
        )),
        Err(error) => FileRead::Malformed(format!("{}: {error}", path.display())),
    }
}

/// Every row of the switch log; an empty list when there is none.
///
/// # Errors
///
/// When the log exists but cannot be read, or a line does not parse.
pub fn read_switch(state_dir: &Path) -> Result<Vec<SwitchRow>, String> {
    let path = switch_path(state_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    // A crash mid-append leaves a final line with no newline. It is skipped
    // when it does not parse (the clamp file it logs was written first), and
    // the next append drops it.
    let torn = !text.is_empty() && !text.ends_with('\n');
    let lines: Vec<&str> = text.lines().collect();
    let last = lines.len().saturating_sub(1);
    let mut rows = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str(line) {
            Ok(row) => rows.push(row),
            Err(_) if torn && index == last => {}
            Err(error) => {
                return Err(format!(
                    "{} line {}: {error}; repair or remove that line",
                    path.display(),
                    index + 1
                ));
            }
        }
    }
    Ok(rows)
}

/// Who is writing: the host's machine tag and the cmux surface, when set.
#[must_use]
pub fn writer(state_dir: &Path) -> (String, Option<String>) {
    let host = std::fs::read_to_string(state_dir.join("machine-tag"))
        .ok()
        .map(|tag| tag.trim().to_owned())
        .filter(|tag| !tag.is_empty())
        .or_else(|| {
            std::env::var("HOSTNAME")
                .ok()
                .filter(|host| !host.is_empty())
        })
        .unwrap_or_else(|| "unconfigured".to_owned());
    let session = std::env::var("CMUX_SURFACE_ID")
        .ok()
        .filter(|surface| !surface.is_empty());
    (host, session)
}

/// An exclusive `flock` on `<state>/autonomy/switch.lock`, released when
/// dropped (and by the kernel if the process dies). Only `off` and `resume`
/// take it: one `off` and one `resume` never interleave, so `resume` can
/// never remove a clamp file an `off` wrote after its snapshot. The steward
/// pass only reads these files and never takes it.
struct SwitchLock(std::fs::File);

impl Drop for SwitchLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

/// Take [`SwitchLock`] in `directory` (which must exist), waiting up to
/// [`SWITCH_LOCK_TIMEOUT`].
fn lock_switch(directory: &Path) -> Result<SwitchLock, String> {
    let path = directory.join(SWITCH_LOCK);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let deadline = std::time::Instant::now() + SWITCH_LOCK_TIMEOUT;
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(SwitchLock(file)),
            Err(error) if error.kind() == fs2::lock_contended_error().kind() => {
                if std::time::Instant::now() >= deadline {
                    return Err(format!(
                        "{}: another `autonomy off` or `resume` held it for {}s",
                        path.display(),
                        SWITCH_LOCK_TIMEOUT.as_secs()
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(error) => return Err(format!("{}: {error}", path.display())),
        }
    }
}

fn append_row(state_dir: &Path, row: &SwitchRow) -> Result<(), String> {
    let path = switch_path(state_dir);
    let line = serde_json::to_string(row).map_err(|error| error.to_string())?;
    // Drop a torn final line (a crash mid-append) so the log heals.
    if let Ok(bytes) = std::fs::read(&path)
        && bytes.last().is_some_and(|byte| *byte != b'\n')
    {
        let keep = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |at| at + 1);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_len(keep as u64))
            .map_err(|error| format!("{}: {error}", path.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    writeln!(file, "{line}").map_err(|error| format!("{}: {error}", path.display()))?;
    file.sync_all()
        .map_err(|error| format!("{}: {error}", path.display()))
}

/// Write a manual clamp for `repo` (or [`FLEET`]) and log it. The file is
/// durable (temp file, rename, directory sync) before this returns.
///
/// # Errors
///
/// When the directory, the file or the log cannot be written.
pub fn write_off(
    state_dir: &Path,
    repo: &str,
    level: Level,
    reason: &str,
    now: DateTime<Utc>,
) -> Result<ClampFile, String> {
    let directory = state_subdir(state_dir);
    let _lease = crate::writer_domain_lease::acquire_for_protected_path(&directory)
        .map_err(|error| error.to_string())?;
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("{}: {error}", directory.display()))?;
    // Held to the end: a `resume` never runs between this file and its row.
    let _switch = lock_switch(&directory)?;
    let (host, session) = writer(state_dir);
    let clamp = ClampFile {
        schema: 1,
        id: format!(
            "{}-{}-{}",
            now.format("%Y%m%dT%H%M%S%.6fZ"),
            std::process::id(),
            repo_slug(repo)
        ),
        repo: repo.to_owned(),
        level,
        origin: Origin::Manual,
        reason: reason.to_owned(),
        host,
        session,
        at: now,
        epoch: None,
    };
    let path = clamp_path(state_dir, repo);
    crate::durable_file::replace_json(&path, &clamp, true)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    append_row(
        state_dir,
        &SwitchRow {
            at: now,
            action: "off".to_owned(),
            repo: repo.to_owned(),
            id: clamp.id.clone(),
            level,
            origin: Origin::Manual,
            reason: reason.to_owned(),
            host: clamp.host.clone(),
            session: clamp.session.clone(),
        },
    )?;
    Ok(clamp)
}

/// What `resume` did for one repository.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "outcome")]
pub enum Resumed {
    /// These manual clamps are lifted. `stop_rule` names clamps in the same
    /// scope that stay, because only a higher base epoch lifts them.
    Lifted {
        /// The lifted clamp ids.
        ids: Vec<String>,
        /// Stop-rule clamp ids left in force.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        stop_rule: Vec<String>,
    },
    /// No clamp in this scope, in the file or the log.
    NoClamp,
    /// Only stop-rule clamps; only a higher base epoch lifts them.
    StopRule {
        /// The clamp ids.
        ids: Vec<String>,
    },
    /// The file does not parse, so it reads as off whatever the log says;
    /// remove it by hand once its cause is known. `ids` were lifted.
    Malformed {
        /// Why.
        detail: String,
        /// Manual clamp ids lifted from the log.
        ids: Vec<String>,
    },
}

/// Lift every manual clamp in `repo`'s scope (`owner/name` or [`FLEET`])
/// that has no resume row yet, from the log and the file: log a resume row
/// for each, then remove the file. The rows are what the steward honours,
/// so a crash between the two still lifts them, and a second `off` that
/// replaced the file is lifted too. Never lifts a stop-rule clamp, and
/// never raises anything above the base config.
///
/// # Errors
///
/// When the log cannot be read or written, or the file cannot be removed.
pub fn resume(
    state_dir: &Path,
    repo: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> Result<Resumed, String> {
    resume_inner(state_dir, repo, reason, now, || {})
}

#[cfg(test)]
pub(super) fn resume_for_test<F: FnOnce()>(
    state_dir: &Path,
    repo: &str,
    reason: &str,
    now: DateTime<Utc>,
    after_snapshot: F,
) -> Result<Resumed, String> {
    resume_inner(state_dir, repo, reason, now, after_snapshot)
}

fn resume_inner<F: FnOnce()>(
    state_dir: &Path,
    repo: &str,
    reason: &str,
    now: DateTime<Utc>,
    after_snapshot: F,
) -> Result<Resumed, String> {
    // The writer lease is shared, so it does not keep a concurrent `off` out.
    // The switch lock does: `write_off` holds it while replacing the file and
    // appending its row, and this holds it from before the snapshot to the
    // last write, so the file removed below is the one the snapshot read.
    let directory = state_subdir(state_dir);
    let _lease = crate::writer_domain_lease::acquire_for_protected_path(&directory)
        .map_err(|error| error.to_string())?;
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("{}: {error}", directory.display()))?;
    let _switch = lock_switch(&directory)?;
    let file = read_file(state_dir, repo);
    let rows = read_switch(state_dir)?;
    after_snapshot();
    let in_scope = |scope: &str| scope.eq_ignore_ascii_case(repo);
    let resumed: BTreeSet<&str> = rows
        .iter()
        .filter(|row| row.action == "resume" && in_scope(&row.repo))
        .map(|row| row.id.as_str())
        .collect();
    let mut open: Vec<(String, Level, Origin)> = Vec::new();
    // When the log and the file disagree about an id's origin, stop rule
    // wins: resume may never lift what a stop rule wrote.
    let mut push = |id: &str, level: Level, origin: Origin| {
        if resumed.contains(id) {
            return;
        }
        match open.iter_mut().find(|(seen, ..)| seen == id) {
            Some(entry) if origin == Origin::StopRule => entry.2 = Origin::StopRule,
            Some(_) => {}
            None => open.push((id.to_owned(), level, origin)),
        }
    };
    for row in rows
        .iter()
        .filter(|row| row.action == "off" && in_scope(&row.repo))
    {
        push(&row.id, row.level, row.origin);
    }
    if let FileRead::Valid(clamp) = &file {
        push(&clamp.id, clamp.level, clamp.origin);
    }
    let stop_rule: Vec<String> = open
        .iter()
        .filter(|(.., origin)| *origin == Origin::StopRule)
        .map(|(id, ..)| id.clone())
        .collect();
    let manual: Vec<(String, Level, Origin)> = open
        .into_iter()
        .filter(|(.., origin)| *origin == Origin::Manual)
        .collect();
    if !manual.is_empty() {
        let (host, session) = writer(state_dir);
        for (id, level, origin) in &manual {
            append_row(
                state_dir,
                &SwitchRow {
                    at: now,
                    action: "resume".to_owned(),
                    repo: repo.to_owned(),
                    id: id.clone(),
                    level: *level,
                    origin: *origin,
                    reason: reason.to_owned(),
                    host: host.clone(),
                    session: session.clone(),
                },
            )?;
        }
        if let FileRead::Valid(clamp) = &file
            && clamp.origin == Origin::Manual
        {
            let path = clamp_path(state_dir, repo);
            std::fs::remove_file(&path).map_err(|error| format!("{}: {error}", path.display()))?;
            crate::durable_file::sync_parent_directory(&path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
        }
    }
    let ids: Vec<String> = manual.into_iter().map(|(id, ..)| id).collect();
    Ok(match file {
        FileRead::Malformed(detail) => Resumed::Malformed { detail, ids },
        _ if !ids.is_empty() => Resumed::Lifted { ids, stop_rule },
        _ if !stop_rule.is_empty() => Resumed::StopRule { ids: stop_rule },
        _ => Resumed::NoClamp,
    })
}

/// A clamp the steward has seen, bound to a base epoch.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Bound {
    /// `owner/name` or [`FLEET`]: which file it came from.
    pub scope: String,
    /// Its level.
    pub level: Level,
    /// Its origin.
    pub origin: Origin,
    /// In force while the base epoch is at most this.
    pub epoch: u64,
    /// When it was written.
    pub at: DateTime<Utc>,
    /// Why.
    pub reason: String,
}

/// What the steward remembers about one repository's clamps, in its ledger.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Memory {
    /// Clamps in force, by id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bound: BTreeMap<String, Bound>,
    /// Clamps lifted (by resume or a higher epoch), by id: never bound again.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub released: BTreeSet<String>,
    /// The highest base epoch read while a clamp was in view. A clamp is
    /// never bound below it, so a lower read cannot set up an early lift.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highest_epoch: Option<u64>,
}

impl Memory {
    /// Whether there is nothing to remember.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bound.is_empty() && self.released.is_empty() && self.highest_epoch.is_none()
    }
}

/// The `autonomy:off` label fallback, as this pass read it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LabelRead {
    /// Not read (the base mode is `off`, or there is no GitHub).
    NotRead,
    /// No open issue carries the label.
    Clear,
    /// An open issue carries it: off for this pass.
    Hit,
    /// The read failed: off for this pass.
    Failed(String),
}

/// The clamp one repository pass runs under.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct PassClamp {
    /// The strongest clamp in force; `None` is no clamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<Level>,
    /// One line per clamp in force.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub why: Vec<String>,
    /// Findings: a missing or malformed file, an unreadable log.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<String>,
}

impl PassClamp {
    /// Whether any clamp is in force.
    #[must_use]
    pub const fn clamped(&self) -> bool {
        self.level.is_some()
    }

    fn force(&mut self, level: Level, why: String) {
        self.level = Some(self.level.map_or(level, |current| current.max(level)));
        self.why.push(why);
    }
}

/// The clamp `repo`'s pass runs under, and the steward's memory updated.
///
/// `base_epoch` is the base config's `[autonomy] epoch`, `None` when the base
/// config could not be read: then no clamp is bound or released this pass,
/// and every candidate is in force.
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "one pass over files, log and memory, in order"
)]
pub fn evaluate(
    state_dir: &Path,
    repo: &str,
    base_epoch: Option<u64>,
    memory: &mut Memory,
    label: &LabelRead,
) -> PassClamp {
    let mut pass = PassClamp::default();
    let rows = match read_switch(state_dir) {
        Ok(rows) => rows,
        Err(error) => {
            pass.force(Level::Off, format!("switch log unreadable: {error}"));
            pass.findings
                .push(format!("autonomy_switch_unreadable: {error}"));
            Vec::new()
        }
    };
    let in_scope = |scope: &str| scope.eq_ignore_ascii_case(repo) || scope == FLEET;
    let resumed: BTreeSet<&str> = rows
        .iter()
        .filter(|row| row.action == "resume" && in_scope(&row.repo))
        .map(|row| row.id.as_str())
        .collect();
    // Candidates: each well-formed file, and each `off` row (a file deleted
    // before the steward read it still counts).
    let mut files: BTreeMap<String, ClampFile> = BTreeMap::new();
    let mut candidates: Vec<(String, Bound, Option<u64>)> = Vec::new();
    for scope in [repo, FLEET] {
        match read_file(state_dir, scope) {
            FileRead::Absent => {}
            FileRead::Malformed(detail) => {
                pass.force(Level::Off, format!("malformed clamp file: {detail}"));
                pass.findings
                    .push(format!("autonomy_clamp_malformed: {detail}"));
            }
            FileRead::Valid(clamp) => {
                candidates.push((
                    clamp.id.clone(),
                    Bound {
                        scope: clamp.repo.clone(),
                        level: clamp.level,
                        origin: clamp.origin,
                        epoch: 0,
                        at: clamp.at,
                        reason: clamp.reason.clone(),
                    },
                    clamp.epoch,
                ));
                files.insert(clamp.id.clone(), clamp);
            }
        }
    }
    for row in rows
        .iter()
        .filter(|row| row.action == "off" && in_scope(&row.repo))
    {
        candidates.push((
            row.id.clone(),
            Bound {
                scope: row.repo.clone(),
                level: row.level,
                origin: row.origin,
                epoch: 0,
                at: row.at,
                reason: row.reason.clone(),
            },
            None,
        ));
    }
    if let Some(epoch) = base_epoch
        && (!candidates.is_empty() || !memory.bound.is_empty())
    {
        memory.highest_epoch = Some(memory.highest_epoch.map_or(epoch, |seen| seen.max(epoch)));
    }
    for (id, mut bound, written_epoch) in candidates {
        if memory.bound.contains_key(&id)
            || memory.released.contains(&id)
            || (bound.origin == Origin::Manual && resumed.contains(id.as_str()))
        {
            continue;
        }
        match base_epoch {
            Some(epoch) => {
                bound.epoch = written_epoch
                    .unwrap_or(0)
                    .max(epoch)
                    .max(memory.highest_epoch.unwrap_or(0));
                memory.bound.insert(id, bound);
            }
            // The base epoch is unknown: in force this pass, bound later.
            None => pass.force(
                bound.level,
                format!(
                    "{} clamp {id} ({}): \"{}\"",
                    bound.level.label(),
                    bound.scope,
                    bound.reason
                ),
            ),
        }
    }
    let mut released = Vec::new();
    for (id, bound) in &memory.bound {
        let lifted_by_resume = bound.origin == Origin::Manual && resumed.contains(id.as_str());
        let lifted_by_epoch = base_epoch.is_some_and(|epoch| epoch > bound.epoch);
        if lifted_by_resume || lifted_by_epoch {
            released.push(id.clone());
            continue;
        }
        pass.force(
            bound.level,
            format!(
                "{} clamp {id} ({}, until base epoch > {}): \"{}\"",
                bound.level.label(),
                bound.scope,
                bound.epoch,
                bound.reason
            ),
        );
        if !files.contains_key(id) {
            pass.findings.push(format!(
                "autonomy_clamp_missing: clamp {id} ({}) has no file and no resume row; it stays \
                 in force",
                bound.scope
            ));
        }
    }
    for id in released {
        memory.bound.remove(&id);
        memory.released.insert(id);
    }
    match label {
        LabelRead::NotRead | LabelRead::Clear => {}
        LabelRead::Hit => pass.force(
            Level::Off,
            "an open issue carries the autonomy:off label".to_owned(),
        ),
        LabelRead::Failed(error) => pass.force(
            Level::Off,
            format!("the autonomy:off label read failed, so off for this pass: {error}"),
        ),
    }
    pass
}

#[cfg(test)]
#[path = "clamp_tests.rs"]
mod tests;
