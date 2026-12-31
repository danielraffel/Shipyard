//! `shipyard job`: a detached command whose end its supervisor records.
//!
//! A run lives in `<state>/detached-jobs/<name>/<run id>/`, and `<name>/current`
//! names the latest. The supervisor holds `run.lock` for life, so a free lock
//! and no recorded end means it vanished, with no process or pid search.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use fs2::FileExt;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::file_lock::LockedFile;

/// Stop-to-kill time, and how much of the log an end record keeps.
const GRACE: Duration = Duration::from_secs(5);
const TAIL_BYTES: u64 = 4096;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub(crate) struct Record {
    pub(crate) name: String,
    pub(crate) run_id: String,
    pub(crate) command: Vec<String>,
    pub(crate) started_at: DateTime<Utc>,
    pub(crate) deadline_secs: Option<u64>,
    pub(crate) owner_surface: Option<String>,
    pub(crate) owner_session: Option<String>,
    /// `host/surface` targets told about the end.
    pub(crate) tell: Vec<String>,
    /// The cmux socket the caller used, tried first for a local target.
    pub(crate) socket: Option<String>,
    pub(crate) boot: Option<String>,
    pub(crate) supervisor_pid: Option<u32>,
    /// Also the job's process group.
    pub(crate) child_pid: Option<u32>,
    /// When that process started, to tell it from a later one with its id.
    pub(crate) child_start: Option<String>,
    pub(crate) end: Option<End>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct End {
    pub(crate) rc: i32,
    /// `exited`, `signal N`, `deadline Ns` or `not started: ...`.
    pub(crate) reason: String,
    pub(crate) ended_at: DateTime<Utc>,
    pub(crate) last_lines: Vec<String>,
}

/// Where a run stands.
#[derive(Debug)]
pub(crate) enum State {
    Running,
    Ended(End),
    /// The supervisor is gone and recorded nothing. `orphan` is the job's
    /// process group when that still runs.
    Vanished {
        orphan: Option<u32>,
    },
}

pub(crate) fn root(state_dir: &Path) -> PathBuf {
    state_dir.join("detached-jobs")
}

pub(crate) fn valid_name(name: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
    name.len() <= 100
        && !name.starts_with(['.', '-'])
        && !name.is_empty()
        && name.bytes().all(plain)
}

fn private_dir(path: &Path) -> Result<(), String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|e| format!("cannot create {}: {e}", path.display()))
}

fn private_file(path: &Path) -> Result<File, String> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))
}

pub(crate) fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<(), String> {
    crate::durable_file::replace_json(path, value, true)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

pub(crate) fn load(run: &Path) -> Result<Record, String> {
    let path = run.join("record.json");
    let bytes = fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("cannot read {}: {e}", path.display()))
}

pub(crate) fn told(run: &Path) -> Vec<Value> {
    let bytes = fs::read(run.join("tell.json")).unwrap_or_default();
    serde_json::from_slice(&bytes).unwrap_or_default()
}

/// The latest run of `name`, if it has one.
pub(crate) fn current(state_dir: &Path, name: &str) -> Option<PathBuf> {
    let dir = valid_name(name).then(|| root(state_dir).join(name))?;
    let id = fs::read_to_string(dir.join("current")).ok()?;
    Some(dir.join(id.trim()))
}

/// Whether a supervisor holds the run. The probe is shared, so probes never
/// block each other, and the supervisor waits for one to end.
fn supervised(run: &Path) -> bool {
    File::open(run.join("run.lock")).is_ok_and(|file| {
        let free = FileExt::try_lock_shared(&file).is_ok();
        drop(LockedFile::new(file));
        !free
    })
}

fn group_alive(pgid: u32) -> bool {
    i32::try_from(pgid).is_ok_and(|pid| killpg(Pid::from_raw(pid), None).is_ok())
}

/// The start time of a live process, in a form that does not depend on the
/// caller's time zone or locale.
fn start_time(pid: u32) -> Option<String> {
    let output = Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .env("LC_ALL", "C")
        .env("TZ", "UTC0")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// Whether the command's process group still runs. A group id is not reused
/// while the group lives, so only a leader that started at another time shows
/// that the number now belongs to someone else.
fn orphan_alive(pid: u32, started: Option<&String>) -> bool {
    group_alive(pid)
        && match (started, start_time(pid)) {
            (Some(then), Some(now)) => *then == now,
            _ => true,
        }
}

pub(crate) fn state(run: &Path) -> Result<(Record, State), String> {
    let mut record = load(run)?;
    if record.end.is_none() {
        if supervised(run) {
            return Ok((record, State::Running));
        }
        // It may have recorded the end between the read and the probe.
        record = load(run)?;
    }
    if let Some(end) = record.end.clone() {
        return Ok((record, State::Ended(end)));
    }
    let same_boot = record.boot == crate::boot_identity::current();
    let started = record.child_start.as_ref();
    let orphan = record
        .child_pid
        .filter(|&pid| same_boot && orphan_alive(pid, started));
    Ok((record, State::Vanished { orphan }))
}

/// Record a new run from `record` (its name, command and caller) and start its
/// supervisor. Returns the run directory once the job is published.
pub(crate) fn start(
    state_dir: &Path,
    mut record: Record,
    supervisor: impl FnOnce(&Path) -> Command,
) -> Result<PathBuf, String> {
    let dir = root(state_dir).join(&record.name);
    private_dir(&dir)?;
    // Held until the new run is supervised, so two starts cannot both pass.
    let gate = private_file(&dir.join("start.lock"))?;
    gate.lock_exclusive()
        .map_err(|e| format!("cannot lock {}: {e}", dir.display()))?;
    let _gate = LockedFile::new(gate);
    if let Some(previous) = current(state_dir, &record.name)
        && let Ok((last, state)) = state(&previous)
    {
        match state {
            State::Running => return Err(format!("job {} is still running", last.name)),
            State::Vanished { orphan: Some(pid) } => {
                return Err(format!(
                    "job {} lost its supervisor but its command still runs (process group {pid}); end it first",
                    last.name
                ));
            }
            State::Ended(_) | State::Vanished { orphan: None } => {}
        }
    }
    record.started_at = Utc::now();
    let stamp = record.started_at.format("%Y%m%dT%H%M%S%.6fZ");
    record.run_id = format!("{stamp}-{}", std::process::id());
    let run = dir.join(&record.run_id);
    private_dir(&run)?;
    record.boot = crate::boot_identity::current();
    write_json(&run.join("record.json"), &record)?;
    let log = private_file(&run.join("log"))?;
    let mut command = supervisor(&run);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        // The supervisor's own errors belong with the job's output.
        .stderr(log);
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start the supervisor: {e}"))?;
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let exited = child.try_wait().map_err(|e| e.to_string())?.is_some();
        let record = load(&run)?;
        if record.child_pid.is_some() || record.end.is_some() {
            return Ok(run);
        }
        if exited || Instant::now() >= until {
            return Err(give_up(&run, &mut child, exited));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Why `start` stops waiting. A supervisor that holds the run is left alone:
/// killing it could leave its command running with no record.
fn give_up(run: &Path, supervisor: &mut std::process::Child, exited: bool) -> String {
    let log = run.join("log");
    if !exited && supervised(run) {
        return format!(
            "the job is still starting; see `shipyard job status` and {}",
            log.display()
        );
    }
    let _ = supervisor.kill();
    format!("the job did not start; see {}", log.display())
}

/// Run the job recorded in `run` and record its end. The caller is the
/// detached supervisor. The returned lock marks the supervisor as present.
pub(crate) fn supervise(run: &Path) -> Result<(Record, LockedFile), String> {
    // Its own session: the caller's shell, terminal or ssh can go away.
    let _ = rustix::process::setsid();
    let lock = private_file(&run.join("run.lock"))?;
    lock.lock_exclusive()
        .map_err(|e| format!("cannot lock {}: {e}", run.display()))?;
    let lock = LockedFile::new(lock);
    let mut record = load(run)?;
    record.supervisor_pid = Some(std::process::id());
    write_json(&run.join("record.json"), &record)?;
    // Named by the supervisor, so a caller that dies mid-start loses nothing.
    let current = run.parent().ok_or("no job directory")?.join("current");
    crate::durable_file::replace(&current, record.run_id.as_bytes())
        .map_err(|e| format!("cannot record the run: {e}"))?;
    let log_path = run.join("log");
    let log = private_file(&log_path)?;
    let errors = log.try_clone().map_err(|e| e.to_string())?;
    let (program, args) = record.command.split_first().ok_or("no command")?;
    let spawned = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(errors)
        .process_group(0)
        .spawn();
    let (rc, reason) = match spawned {
        Err(error) => (127, format!("not started: {error}")),
        Ok(mut child) => {
            record.child_pid = Some(child.id());
            watch(&mut child, run, &mut record)
        }
    };
    record.end = Some(End {
        rc,
        reason,
        ended_at: Utc::now(),
        last_lines: tail(&log_path),
    });
    write_json(&run.join("record.json"), &record)?;
    Ok((record, lock))
}

/// Publish the command and wait for it. Its id goes out before its start time,
/// which takes another process to read. A supervisor that cannot do either
/// must not leave the command running unrecorded, so it stops it.
fn watch(child: &mut std::process::Child, run: &Path, record: &mut Record) -> (i32, String) {
    let pgid = child.id();
    let published = run.join("record.json");
    write_json(&published, record)
        .and_then(|()| {
            record.child_start = start_time(pgid);
            write_json(&published, record)
        })
        .and_then(|()| await_end(child, record.deadline_secs))
        .unwrap_or_else(|error| {
            stop_group(child, pgid);
            (125, format!("supervisor error: {error}"))
        })
}

fn await_end(
    child: &mut std::process::Child,
    deadline_secs: Option<u64>,
) -> Result<(i32, String), String> {
    let pgid = child.id();
    let started = Instant::now();
    let deadline = deadline_secs.map(Duration::from_secs);
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            return Ok(match (status.code(), status.signal()) {
                (Some(code), _) => (code, "exited".to_owned()),
                (None, signal) => {
                    let signal = signal.unwrap_or_default();
                    (128 + signal, format!("signal {signal}"))
                }
            });
        }
        if let Some(limit) = deadline.filter(|&limit| started.elapsed() >= limit) {
            stop_group(child, pgid);
            return Ok((124, format!("deadline {}s", limit.as_secs())));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Ask the whole group to stop, then kill whatever of it is left, including
/// grandchildren that outlive the command itself.
fn stop_group(child: &mut std::process::Child, pgid: u32) {
    let Ok(group) = i32::try_from(pgid).map(Pid::from_raw) else {
        return;
    };
    let _ = killpg(group, Signal::SIGTERM);
    let until = Instant::now() + GRACE;
    while Instant::now() < until {
        // Reaped, an exited leader no longer keeps the group alive.
        let _ = child.try_wait();
        if !group_alive(pgid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = killpg(group, Signal::SIGKILL);
    let _ = child.wait();
}

/// The last lines of the log, bounded in bytes.
pub(crate) fn tail(log: &Path) -> Vec<String> {
    let mut bytes = Vec::new();
    if let Ok(mut file) = File::open(log) {
        let length = file.metadata().map_or(0, |m| m.len());
        let _ = file.seek(SeekFrom::Start(length.saturating_sub(TAIL_BYTES)));
        let _ = file.take(TAIL_BYTES).read_to_end(&mut bytes);
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(15)..]
        .iter()
        .map(|line| (*line).to_owned())
        .collect()
}

#[cfg(test)]
mod tests;
