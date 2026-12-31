//! The `shipyard job` commands over [`crate::detached_job`].

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::{Value, json};

use super::CliFailure;
use super::cli::{DetachedJobCommand, JobStart};
use super::owner_cmd::{local_host, machine_relay_config_from_dir};
use crate::detached_job::{self as jobs, End, Record, State};
use crate::owner_registry::SessionIdentity;
use crate::paths::RuntimePaths;
use crate::relay::config::{Address, RelayConfig};
use crate::relay::transport::{ProcessRunner, send};

/// The exit codes `shipyard wait` uses.
const TIMED_OUT: u8 = 1;
const JOB_FAILED: u8 = 4;
const INVALID: u8 = 5;
/// Each message may take this long.
const TELL_TIMEOUT: Duration = Duration::from_secs(20);

#[allow(clippy::needless_pass_by_value)]
fn written(error: std::io::Error) -> CliFailure {
    CliFailure::new(2, error.to_string())
}

pub(super) fn run<W: Write>(
    command: DetachedJobCommand,
    paths: &RuntimePaths,
    json: bool,
    mut stdout: W,
) -> Result<ExitCode, CliFailure> {
    let (state_dir, global_dir) = (&paths.state_dir, &paths.global_dir);
    match command {
        DetachedJobCommand::Start(args) => {
            let line = start(args, state_dir, global_dir, json)?;
            writeln!(stdout, "{line}").map_err(written)?;
        }
        DetachedJobCommand::Wait {
            names,
            timeout,
            any,
        } => {
            return wait(&names, timeout, any, state_dir, json, stdout);
        }
        DetachedJobCommand::Status => status(state_dir, json, stdout)?,
        DetachedJobCommand::Supervise { run } => supervise(&run, global_dir)?,
    }
    Ok(ExitCode::SUCCESS)
}

/// `shipyard job start`. Returns the line to print.
fn start(
    args: JobStart,
    state_dir: &Path,
    global_dir: &Path,
    json: bool,
) -> Result<String, CliFailure> {
    let invalid = |e: String| CliFailure::new(INVALID, e);
    if !jobs::valid_name(&args.name) {
        return Err(invalid(format!(
            "job name {:?} must be letters, digits, '.', '_' or '-'",
            args.name
        )));
    }
    // A broken relay config must not stop a job that tells nobody.
    let relay = match machine_relay_config_from_dir(global_dir) {
        Ok(relay) => relay,
        Err(error) if !args.tell.is_empty() => return Err(error),
        Err(_) => RelayConfig::default(),
    };
    let host = local_host(&relay);
    let tell = args
        .tell
        .iter()
        .map(|target| address(target, &relay, &host))
        .collect::<Result<Vec<_>, _>>()
        .map_err(invalid)?;
    let session = SessionIdentity::from_env(host, &|name| std::env::var(name).ok());
    let record = Record {
        name: args.name.clone(),
        command: args.command,
        deadline_secs: args.deadline,
        owner_surface: session.surface,
        owner_session: session.session,
        tell,
        socket: session.cmux_socket,
        ..Record::default()
    };
    let binary = std::env::current_exe().map_err(written)?;
    let run = jobs::start(state_dir, record, |run| {
        let mut supervisor = Command::new(binary);
        supervisor.arg("--global-dir").arg(global_dir);
        supervisor.args(["job", "supervise", "--run"]).arg(run);
        supervisor
    })
    .map_err(invalid)?;
    if let Some(end) = jobs::load(&run).map_err(invalid)?.end
        && ["not started", "supervisor error"]
            .iter()
            .any(|failed| end.reason.starts_with(failed))
    {
        let reason = format!("job {} {}", args.name, end.reason);
        return Err(CliFailure::new(JOB_FAILED, reason));
    }
    let log = run.join("log");
    Ok(if json {
        json!({"name": args.name, "log": log}).to_string()
    } else {
        format!("started {}; log {}", args.name, log.display())
    })
}

/// The detached process: run the job, record its end, then tell who was named.
fn supervise(run: &Path, global_dir: &Path) -> Result<(), CliFailure> {
    let failed = |e: String| CliFailure::new(2, e);
    let (record, _lock) = jobs::supervise(run).map_err(failed)?;
    let Some(end) = record.end.as_ref().filter(|_| !record.tell.is_empty()) else {
        return Ok(());
    };
    let results = match machine_relay_config_from_dir(global_dir) {
        Ok(relay) => deliver(&relay, &record, end),
        Err(error) => record
            .tell
            .iter()
            .map(|target| told_row(target, Err(error.message.clone())))
            .collect(),
    };
    jobs::write_json(&run.join("tell.json"), &results).map_err(failed)
}

/// `host/surface`, or a bare surface on this host.
fn address(target: &str, relay: &RelayConfig, host: &str) -> Result<String, String> {
    let full = if target.contains('/') {
        target.to_owned()
    } else {
        format!("{host}/{target}")
    };
    let parsed = Address::parse(&full)?;
    if !relay.knows_host(&parsed.host, host) {
        return Err(format!(
            "--tell {target}: host {} is not this host and not in relay.hosts",
            parsed.host
        ));
    }
    Ok(full)
}

/// One short message. No log lines: they are untrusted and may hold secrets.
fn message(record: &Record, end: &End, host: &str) -> String {
    let outcome = if end.rc == 0 { "succeeded" } else { "FAILED" };
    let minutes = (end.ended_at - record.started_at).num_minutes();
    // The reason of a start failure carries the OS error; the rc says enough.
    let reason = end.reason.split(':').next().unwrap_or_default();
    format!(
        "shipyard job {name} on {host} {outcome} (rc={rc}, {reason}) after {minutes} min. Details: shipyard job status",
        name = record.name,
        rc = end.rc,
    )
}

fn told_row(target: &str, result: Result<String, String>) -> Value {
    let sent = result.is_ok();
    let detail = result.unwrap_or_else(|error| error);
    json!({"target": target, "sent": sent, "detail": detail})
}

fn deliver(relay: &RelayConfig, record: &Record, end: &End) -> Vec<Value> {
    let runner = ProcessRunner {
        timeout: TELL_TIMEOUT,
    };
    let host = local_host(relay);
    let text = message(record, end, &host);
    let mut routes = BTreeMap::new();
    let mut one = |target: &str| {
        // As `wait-for` does: an explicit request is sent whatever `relay.mode`
        // says, and only the relay's off switch stops it.
        if !relay.enabled {
            return Err("relay.enabled is false".to_owned());
        }
        let mut to = Address::parse(target)?;
        if to.host == host {
            to.socket.clone_from(&record.socket);
        }
        send(&runner, relay, &host, &to, &text, &mut routes)
    };
    record
        .tell
        .iter()
        .map(|target| told_row(target, one(target)))
        .collect()
}

/// The record, where it stands, and what became of its messages.
fn view(run: &Path, record: &Record, state: &State) -> Value {
    let mut value = json!(record);
    let (word, orphan) = match state {
        State::Running => ("running", None),
        State::Ended(end) if end.rc == 0 => ("succeeded", None),
        State::Ended(_) => ("failed", None),
        State::Vanished { orphan } => ("vanished", *orphan),
    };
    value["state"] = json!(word);
    value["command_still_running"] = json!(orphan);
    value["log"] = json!(run.join("log"));
    value["told"] = json!(jobs::told(run));
    value
}

fn summary(record: &Record, state: &State) -> String {
    let name = &record.name;
    match state {
        State::Running => format!("{name}: running since {}", record.started_at.to_rfc3339()),
        State::Ended(end) => format!(
            "{name}: ended rc={} ({}) at {}",
            end.rc,
            end.reason,
            end.ended_at.to_rfc3339()
        ),
        State::Vanished { orphan } => {
            let left = orphan.map_or_else(String::new, |pid| {
                format!("; its command may still be running (process group {pid})")
            });
            format!("{name}: vanished, the supervisor is gone and recorded no end{left}")
        }
    }
}

/// Block until the named jobs answer. The runs are fixed at entry, so a later
/// run under the same name cannot answer for this one.
fn wait<W: Write>(
    names: &[String],
    timeout: u64,
    any: bool,
    state_dir: &Path,
    json: bool,
    mut stdout: W,
) -> Result<ExitCode, CliFailure> {
    let invalid = |e: String| CliFailure::new(INVALID, e);
    let runs = names
        .iter()
        .map(|name| {
            jobs::current(state_dir, name).ok_or_else(|| invalid(format!("no such job: {name}")))
        })
        .collect::<Result<Vec<PathBuf>, _>>()?;
    let started = Instant::now();
    loop {
        let (mut over, mut running) = (Vec::new(), Vec::new());
        for run in &runs {
            let (record, state) = jobs::state(run).map_err(|e| CliFailure::new(2, e))?;
            let (code, lines) = match &state {
                State::Running => {
                    running.push(record.name);
                    continue;
                }
                State::Ended(end) => (
                    if end.rc == 0 { 0 } else { JOB_FAILED },
                    end.last_lines.clone(),
                ),
                State::Vanished { .. } => (JOB_FAILED, jobs::tail(&run.join("log"))),
            };
            over.push((run, record, state, code, lines));
        }
        let code = over.iter().map(|row| row.3).max();
        let answered = code == Some(JOB_FAILED) || over.len() == runs.len() || any;
        if let Some(code) = code.filter(|_| answered) {
            for (run, record, state, _, lines) in over {
                if json {
                    writeln!(stdout, "{}", view(run, &record, &state)).map_err(written)?;
                } else {
                    let lines: String = lines.iter().flat_map(|l| ["\n  ", l]).collect();
                    writeln!(stdout, "{}{lines}", summary(&record, &state)).map_err(written)?;
                }
            }
            return Ok(ExitCode::from(code));
        }
        if started.elapsed() >= Duration::from_secs(timeout) {
            let list = running.join(", ");
            let line = if json {
                json!({"state": "timeout", "names": running}).to_string()
            } else {
                format!("timeout after {timeout}s; still running: {list}")
            };
            writeln!(stdout, "{line}").map_err(written)?;
            return Ok(ExitCode::from(TIMED_OUT));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Running jobs, and those that ended in the last day.
fn status<W: Write>(state_dir: &Path, json: bool, mut stdout: W) -> Result<(), CliFailure> {
    let entries = std::fs::read_dir(jobs::root(state_dir))
        .into_iter()
        .flatten();
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    names.sort();
    let cutoff = Utc::now() - chrono::Duration::hours(24);
    let mut rows = Vec::new();
    for name in &names {
        let found =
            jobs::current(state_dir, name).and_then(|run| Some((jobs::state(&run).ok()?, run)));
        let Some(((record, state), run)) = found else {
            continue;
        };
        if matches!(&state, State::Ended(end) if end.ended_at < cutoff) {
            continue;
        }
        if json {
            rows.push(view(&run, &record, &state));
            continue;
        }
        let owner = record
            .owner_surface
            .clone()
            .or(record.owner_session.clone());
        let owner = owner.map_or_else(String::new, |o| format!(" [owner {o}]"));
        writeln!(stdout, "{}{owner}", summary(&record, &state)).map_err(written)?;
        let told = jobs::told(&run);
        for row in told.iter().filter(|row| row["sent"] == false) {
            writeln!(stdout, "  not told {}: {}", row["target"], row["detail"]).map_err(written)?;
        }
        if told.is_empty() && !record.tell.is_empty() && matches!(state, State::Ended(_)) {
            writeln!(stdout, "  no delivery recorded for --tell").map_err(written)?;
        }
    }
    if json {
        writeln!(stdout, "{}", json!(rows)).map_err(written)?;
    }
    Ok(())
}
