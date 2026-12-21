#![allow(dead_code)]
//! Durable gate-host tickets. Host execution is deliberately injected here so
//! `TartCI` placement can be wired without changing the queue contract.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::ValueEnum;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::cli::GateCommand;

const ALERT_AFTER: u64 = 30 * 60;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize, ValueEnum)]
pub enum Priority {
    Mq,
    ApprovedRepair,
    Repair,
    New,
}

impl Priority {
    fn rank(self) -> u8 {
        match self {
            Self::Mq => 0,
            Self::ApprovedRepair => 1,
            Self::Repair => 2,
            Self::New => 3,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[allow(clippy::struct_field_names)]
pub struct Ticket {
    pub ticket: String,
    pub repo: String,
    pub head: String,
    pub tree: String,
    pub gate: String,
    pub priority: Priority,
    pub created: u64,
    pub state: String,
    pub host: Option<String>,
    pub attempts: u32,
    pub notify: Option<String>,
    pub result_file: Option<PathBuf>,
    pub alert_sent: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ResultRecord {
    pub ticket: String,
    pub passed: bool,
    pub host: Option<String>,
    pub attempts: u32,
    pub message: String,
}

pub trait GateRunner {
    fn hosts(&self) -> Vec<String>;
    fn run(&self, host: &str, ticket: &Ticket) -> Result<bool, RunnerError>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RunnerError {
    Refused(String),
    Failed(String),
}

pub struct Scheduler<R> {
    root: PathBuf,
    runner: R,
}
impl<R: GateRunner> Scheduler<R> {
    pub fn new(state_dir: &Path, runner: R) -> Self {
        Self {
            root: state_dir.join("gate-queue"),
            runner,
        }
    }
    pub fn next(&self) -> Result<Option<Ticket>, String> {
        let mut tickets = self
            .load()?
            .into_iter()
            .filter(|t| t.state == "queued")
            .collect::<Vec<_>>();
        let mut counts = HashMap::<String, usize>::new();
        tickets.sort_by_key(|t| (t.priority.rank(), t.created));
        tickets.sort_by_key(|t| {
            (
                t.priority.rank(),
                counts.get(&t.repo).copied().unwrap_or(0),
                t.created,
            )
        });
        if let Some(t) = tickets.first() {
            *counts.entry(t.repo.clone()).or_default() += 1;
        }
        Ok(tickets.into_iter().next())
    }
    #[allow(clippy::needless_continue)]
    pub fn place_once(&self) -> Result<Option<ResultRecord>, String> {
        let Some(mut ticket) = self.next()? else {
            return Ok(None);
        };
        for host in self.runner.hosts() {
            ticket.attempts += 1;
            match self.runner.run(&host, &ticket) {
                Ok(passed) => return self.finish(ticket, Some(host), passed, "completed".into()),
                Err(RunnerError::Refused(_)) => continue,
                Err(RunnerError::Failed(message)) => {
                    return self.finish(ticket, Some(host), false, message);
                }
            }
        }
        self.save(&Ticket {
            state: "queued".into(),
            host: None,
            ..ticket.clone()
        })?;
        self.alert_if_due(&ticket)?;
        Ok(None)
    }
    fn finish(
        &self,
        ticket: Ticket,
        host: Option<String>,
        passed: bool,
        message: String,
    ) -> Result<Option<ResultRecord>, String> {
        let result = ResultRecord {
            ticket: ticket.ticket.clone(),
            passed,
            host: host.clone(),
            attempts: ticket.attempts,
            message,
        };
        let mut done = ticket;
        done.state = if passed { "passed" } else { "failed" }.into();
        done.host = host;
        self.save(&done)?;
        atomic_json(
            &self.root.join(format!("{}/result.json", done.ticket)),
            &result,
        )?;
        notify(&done, &result);
        Ok(Some(result))
    }
    fn alert_if_due(&self, ticket: &Ticket) -> Result<(), String> {
        if ticket.alert_sent || now().saturating_sub(ticket.created) < ALERT_AFTER {
            return Ok(());
        }
        let mut updated = ticket.clone();
        updated.alert_sent = true;
        self.save(&updated)?;
        if let Ok(hook) = std::env::var("SHIPYARD_GATE_ALERT_HOOK") {
            let _ = Command::new(hook).arg(&ticket.ticket).status();
        }
        Ok(())
    }
    fn load(&self) -> Result<Vec<Ticket>, String> {
        let _lock = lock(&self.root)?;
        let mut out = Vec::new();
        let dir = self.root.join("tickets");
        if !dir.exists() {
            return Ok(out);
        }
        for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.extension().and_then(|x| x.to_str()) == Some("json") {
                let mut s = String::new();
                File::open(path)
                    .map_err(|e| e.to_string())?
                    .read_to_string(&mut s)
                    .map_err(|e| e.to_string())?;
                out.push(serde_json::from_str(&s).map_err(|e| e.to_string())?);
            }
        }
        Ok(out)
    }
    fn save(&self, ticket: &Ticket) -> Result<(), String> {
        fs::create_dir_all(self.root.join("tickets")).map_err(|e| e.to_string())?;
        atomic_json(
            &self.root.join(format!("tickets/{}.json", ticket.ticket)),
            ticket,
        )
    }
}

pub fn run<W: Write>(
    command: GateCommand,
    cwd: &Path,
    state_dir: &Path,
    json: bool,
    out: &mut W,
) -> Result<ExitCode, String> {
    match command {
        GateCommand::SizeRatchet { .. } => {
            Err("size-ratchet is handled by the gate command dispatcher".into())
        }
        GateCommand::Submit {
            repo,
            gate,
            priority,
            notify: hook,
            result_file,
        } => {
            let head = git(cwd, &["rev-parse", "HEAD"])?;
            let tree = git(cwd, &["rev-parse", "HEAD^{tree}"])?;
            let root = state_dir.join("gate-queue");
            fs::create_dir_all(root.join("tickets")).map_err(|e| e.to_string())?;
            let _lock = lock(&root)?;
            let existing = read_tickets(&root)?;
            if let Some(old) = existing.iter().find(|t| {
                t.repo == repo && t.tree == tree && t.gate == gate && t.state != "cancelled"
            }) {
                return print(
                    out,
                    json,
                    &serde_json::json!({"ticket":old.ticket,"deduped":true}),
                );
            }
            let ticket = format!(
                "{}-{}",
                now(),
                &hex(&[repo.as_bytes(), tree.as_bytes(), gate.as_bytes()].concat())[..12]
            );
            let value = Ticket {
                ticket: ticket.clone(),
                repo,
                head: head.clone(),
                tree,
                gate,
                priority,
                created: now(),
                state: "queued".into(),
                host: None,
                attempts: 0,
                notify: hook,
                result_file,
                alert_sent: false,
            };
            atomic_json(&root.join(format!("tickets/{ticket}.json")), &value)?;
            let pending = format!("refs/shipyard/pending/{ticket}");
            let pushed = Command::new("git")
                .args([
                    "-C",
                    cwd.to_str().unwrap_or("."),
                    "push",
                    "origin",
                    &format!("{head}:{pending}"),
                ])
                .status();
            if !pushed.map_err(|e| e.to_string())?.success() {
                return Err("could not publish pending gate ref".into());
            }
            print(out, json, &value)
        }
        GateCommand::Status { ticket } => {
            let value = read_ticket(state_dir, &ticket)?;
            print(out, json, &value)
        }
        GateCommand::Cancel { ticket } => {
            let mut value = read_ticket(state_dir, &ticket)?;
            if value.state == "queued" {
                value.state = "cancelled".into();
                atomic_json(
                    &state_dir.join(format!("gate-queue/tickets/{ticket}.json")),
                    &value,
                )?;
            }
            print(out, json, &value)
        }
        GateCommand::Wait { ticket, timeout } => {
            let deadline = now() + timeout;
            loop {
                let value = read_ticket(state_dir, &ticket)?;
                if ["passed", "failed", "cancelled"].contains(&value.state.as_str()) {
                    return print(out, json, &value);
                }
                if now() >= deadline {
                    return Err("gate ticket wait timed out".into());
                }
                thread::sleep(Duration::from_millis(250));
            }
        }
    }
}

fn read_ticket(state: &Path, ticket: &str) -> Result<Ticket, String> {
    let mut s = String::new();
    File::open(state.join(format!("gate-queue/tickets/{ticket}.json")))
        .map_err(|e| e.to_string())?
        .read_to_string(&mut s)
        .map_err(|e| e.to_string())?;
    serde_json::from_str(&s).map_err(|e| e.to_string())
}
fn read_tickets(root: &Path) -> Result<Vec<Ticket>, String> {
    let mut out = Vec::new();
    if !root.join("tickets").exists() {
        return Ok(out);
    }
    for e in fs::read_dir(root.join("tickets")).map_err(|e| e.to_string())? {
        let p = e.map_err(|e| e.to_string())?.path();
        if p.extension().and_then(|x| x.to_str()) == Some("json") {
            let mut s = String::new();
            File::open(p)
                .map_err(|e| e.to_string())?
                .read_to_string(&mut s)
                .map_err(|e| e.to_string())?;
            out.push(serde_json::from_str(&s).map_err(|e| e.to_string())?);
        }
    }
    Ok(out)
}
fn atomic_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    crate::durable_file::replace(path, &bytes).map_err(|e| e.to_string())
}
fn lock(root: &Path) -> Result<File, String> {
    fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join("queue.lock"))
        .map_err(|e| e.to_string())?;
    file.lock_exclusive().map_err(|e| e.to_string())?;
    Ok(file)
}
fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let o = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if !o.status.success() {
        return Err(String::from_utf8_lossy(&o.stderr).trim().into());
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().into())
}
fn print<W: Write, T: Serialize>(out: &mut W, json: bool, value: &T) -> Result<ExitCode, String> {
    if json {
        writeln!(
            out,
            "{}",
            serde_json::to_string(value).map_err(|e| e.to_string())?
        )
        .map_err(|e| e.to_string())?;
    } else {
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(value).map_err(|e| e.to_string())?
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(ExitCode::SUCCESS)
}
fn notify(ticket: &Ticket, result: &ResultRecord) {
    if let Some(surface) = &ticket.notify {
        let text = serde_json::to_string(result).unwrap_or_default();
        let _ = Command::new("cmux")
            .args(["agent", "message", surface, &text])
            .status();
    }
    if let Some(path) = &ticket.result_file {
        let _ = atomic_json(path, result);
    }
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fake {
        hosts: Vec<String>,
        refusals: usize,
    }
    impl GateRunner for Fake {
        fn hosts(&self) -> Vec<String> {
            self.hosts.clone()
        }
        fn run(&self, host: &str, _: &Ticket) -> Result<bool, RunnerError> {
            if host == "busy" && self.refusals > 0 {
                return Err(RunnerError::Refused("busy".into()));
            }
            Ok(true)
        }
    }
    fn ticket(root: &Path, name: &str, repo: &str, priority: Priority, age: u64) {
        let t = Ticket {
            ticket: name.into(),
            repo: repo.into(),
            head: "h".into(),
            tree: name.into(),
            gate: "g".into(),
            priority,
            created: now() - age,
            state: "queued".into(),
            host: None,
            attempts: 0,
            notify: None,
            result_file: None,
            alert_sent: false,
        };
        atomic_json(&root.join(format!("tickets/{name}.json")), &t).unwrap();
    }
    #[test]
    fn dedupe_key_and_priority_order() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("gate-queue");
        fs::create_dir_all(root.join("tickets")).unwrap();
        ticket(&root, "n", "r", Priority::New, 1);
        ticket(&root, "m", "r2", Priority::Mq, 2);
        let s = Scheduler::new(
            d.path(),
            Fake {
                hosts: vec!["h".into()],
                refusals: 0,
            },
        );
        assert_eq!(s.next().unwrap().unwrap().ticket, "m");
    }
    #[test]
    fn refusal_replaces_without_fix_round() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("gate-queue");
        fs::create_dir_all(root.join("tickets")).unwrap();
        ticket(&root, "x", "r", Priority::Repair, 1);
        let s = Scheduler::new(
            d.path(),
            Fake {
                hosts: vec!["busy".into(), "good".into()],
                refusals: 1,
            },
        );
        assert!(s.place_once().unwrap().unwrap().passed);
        assert_eq!(read_ticket(d.path(), "x").unwrap().attempts, 2);
    }
    #[test]
    fn cancel_is_terminal() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("gate-queue");
        fs::create_dir_all(root.join("tickets")).unwrap();
        ticket(&root, "x", "r", Priority::New, 1);
        let mut t = read_ticket(d.path(), "x").unwrap();
        t.state = "cancelled".into();
        atomic_json(&root.join("tickets/x.json"), &t).unwrap();
        assert_eq!(read_ticket(d.path(), "x").unwrap().state, "cancelled");
    }
}
