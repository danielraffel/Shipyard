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
        for ticket in &tickets {
            *counts.entry(ticket.repo.clone()).or_default() += 1;
        }
        tickets.sort_by_key(|t| {
            (
                t.priority.rank(),
                counts.get(&t.repo).copied().unwrap_or(0),
                t.created,
            )
        });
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
        self.requeue(&ticket)?;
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
        let _lock = lock(&self.root)?;
        let current = read_ticket(self.root.parent().unwrap_or(&self.root), &ticket.ticket)?;
        if current.state != "queued" || current.alert_sent {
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
        read_tickets(&self.root)
    }
    fn save(&self, ticket: &Ticket) -> Result<(), String> {
        validate_ticket_id(&ticket.ticket)?;
        fs::create_dir_all(self.root.join("tickets")).map_err(|e| e.to_string())?;
        atomic_json(
            &self.root.join(format!("tickets/{}.json", ticket.ticket)),
            ticket,
        )
    }
    fn requeue(&self, ticket: &Ticket) -> Result<(), String> {
        let _lock = lock(&self.root)?;
        let current = read_ticket(&self.root.parent().unwrap_or(&self.root), &ticket.ticket)?;
        if current.state == "cancelled" {
            return Ok(());
        }
        self.save(&Ticket {
            state: "queued".into(),
            host: None,
            ..ticket.clone()
        })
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
                t.repo == repo
                    && t.tree == tree
                    && t.gate == gate
                    && !matches!(t.state.as_str(), "cancelled" | "failed")
            }) {
                if matches!(old.state.as_str(), "publishing" | "queued") {
                    publish(cwd, &root, old.clone())?;
                }
                return print(
                    out,
                    json,
                    &serde_json::json!({"ticket":old.ticket,"deduped":true}),
                );
            }
            let base_ticket = format!(
                "{}-{}",
                now(),
                &hex(&[repo.as_bytes(), tree.as_bytes(), gate.as_bytes()].concat())[..12]
            );
            let mut ticket = base_ticket.clone();
            let mut suffix = 1;
            while existing.iter().any(|old| old.ticket == ticket) {
                ticket = format!("{base_ticket}-{suffix}");
                suffix += 1;
            }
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
            let value = publish(cwd, &root, value)?;
            print(out, json, &value)
        }
        GateCommand::Status { ticket } => {
            let value = read_ticket(state_dir, &ticket)?;
            print(out, json, &value)
        }
        GateCommand::Cancel { ticket } => {
            let root = state_dir.join("gate-queue");
            let _lock = lock(&root)?;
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

// Persist intent before the external effect, but do not make unpublished work
// runnable. A retry republishes the same immutable head and finishes this transition.
fn publish(cwd: &Path, root: &Path, mut ticket: Ticket) -> Result<Ticket, String> {
    validate_ticket_id(&ticket.ticket)?;
    let path = root.join(format!("tickets/{}.json", ticket.ticket));
    ticket.state = "publishing".into();
    atomic_json(&path, &ticket)?;
    let pending = format!("{}:refs/shipyard/pending/{}", ticket.head, ticket.ticket);
    git(cwd, &["push", "origin", &pending])?;
    ticket.state = "queued".into();
    atomic_json(&path, &ticket)?;
    Ok(ticket)
}

fn validate_ticket_id(ticket: &str) -> Result<(), String> {
    if ticket.is_empty()
        || !ticket
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err("invalid gate ticket identifier".into());
    }
    Ok(())
}
fn read_ticket(state: &Path, ticket: &str) -> Result<Ticket, String> {
    validate_ticket_id(ticket)?;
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
            let ticket: Ticket = serde_json::from_str(&s).map_err(|e| e.to_string())?;
            validate_ticket_id(&ticket.ticket)?;
            out.push(ticket);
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
    fn priority_order() {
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
    fn scheduler_favors_repositories_with_fewer_queued_tickets() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("gate-queue");
        fs::create_dir_all(root.join("tickets")).unwrap();
        ticket(&root, "busy-1", "busy", Priority::New, 3);
        ticket(&root, "busy-2", "busy", Priority::New, 2);
        ticket(&root, "quiet", "quiet", Priority::New, 1);
        let scheduler = Scheduler::new(
            d.path(),
            Fake {
                hosts: vec![],
                refusals: 0,
            },
        );
        assert_eq!(scheduler.next().unwrap().unwrap().ticket, "quiet");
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
    fn ticket_paths_stay_inside_queue() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("gate-queue");
        fs::create_dir_all(root.join("tickets")).unwrap();
        ticket(&root, "safe", "repo", Priority::New, 0);
        let bytes = fs::read(root.join("tickets/safe.json")).unwrap();
        fs::write(root.join("outside.json"), &bytes).unwrap();
        for id in ["../outside", "../../outside", "a/b", "a\\b", "", "."] {
            for command in [
                GateCommand::Status { ticket: id.into() },
                GateCommand::Cancel { ticket: id.into() },
                GateCommand::Wait {
                    ticket: id.into(),
                    timeout: 0,
                },
            ] {
                assert!(
                    execute(command, d.path(), d.path())
                        .unwrap_err()
                        .contains("invalid gate ticket")
                );
            }
        }
        assert_eq!(fs::read(root.join("outside.json")).unwrap(), bytes);
        let scheduler = Scheduler::new(
            d.path(),
            Fake {
                hosts: vec![],
                refusals: 0,
            },
        );
        let mut invalid = read_ticket(d.path(), "safe").unwrap();
        invalid.ticket = "../outside".into();
        assert!(
            scheduler
                .save(&invalid)
                .unwrap_err()
                .contains("invalid gate ticket")
        );
        atomic_json(&root.join("tickets/safe.json"), &invalid).unwrap();
        assert!(
            scheduler
                .next()
                .unwrap_err()
                .contains("invalid gate ticket")
        );
    }
    fn execute(
        command: GateCommand,
        cwd: &Path,
        state: &Path,
    ) -> Result<serde_json::Value, String> {
        let mut out = Vec::new();
        assert_eq!(run(command, cwd, state, true, &mut out)?, ExitCode::SUCCESS);
        Ok(serde_json::from_slice(&out).unwrap())
    }
    fn submit() -> GateCommand {
        GateCommand::Submit {
            repo: "owner/repo".into(),
            gate: "test".into(),
            priority: Priority::New,
            notify: None,
            result_file: None,
        }
    }
    // Environment-sensitive command fixtures run in a separate process so alert
    // hooks and Git identity cannot leak into other tests or the user's config.
    #[test]
    #[cfg(unix)]
    fn command_lifecycle_and_publication_recovery() {
        use std::os::unix::fs::PermissionsExt;
        if std::env::var_os("GATE_QUEUE_FIXTURE").is_none() {
            let d = tempfile::tempdir().unwrap();
            let hook = d.path().join("alert");
            fs::write(
                &hook,
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$GATE_ALERT_LOG\"\n",
            )
            .unwrap();
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "app::gate_queue::tests::command_lifecycle_and_publication_recovery",
                    "--nocapture",
                ])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", d.path())
                .env("TMPDIR", d.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GATE_QUEUE_FIXTURE", d.path())
                .env("SHIPYARD_GATE_ALERT_HOOK", hook)
                .env("GATE_ALERT_LOG", d.path().join("alerts"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        check_publication_and_commands();
        check_alert_delivery();
    }
    #[cfg(unix)]
    fn check_publication_and_commands() {
        use std::os::unix::fs::PermissionsExt;
        let dir = PathBuf::from(std::env::var_os("GATE_QUEUE_FIXTURE").unwrap());
        let cwd = dir.join("repo");
        let remote = dir.join("remote.git");
        fs::create_dir(&cwd).unwrap();
        git(&cwd, &["init"]).unwrap();
        git(&cwd, &["config", "user.name", "Fixture"]).unwrap();
        git(&cwd, &["config", "user.email", "fixture@example.invalid"]).unwrap();
        git(&cwd, &["commit", "--allow-empty", "-m", "fixture"]).unwrap();
        git(&cwd, &["init", "--bare", remote.to_str().unwrap()]).unwrap();
        git(&cwd, &["remote", "add", "origin", remote.to_str().unwrap()]).unwrap();
        let reject = remote.join("hooks/pre-receive");
        fs::write(&reject, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&reject, fs::Permissions::from_mode(0o755)).unwrap();
        let state = dir.join("state");
        assert!(execute(submit(), &cwd, &state).is_err());
        let pending = read_tickets(&state.join("gate-queue")).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].state, "publishing");
        assert!(
            Scheduler::new(
                &state,
                Fake {
                    hosts: vec![],
                    refusals: 0
                }
            )
            .next()
            .unwrap()
            .is_none()
        );
        let id = pending[0].ticket.clone();
        let reference = format!("refs/shipyard/pending/{id}");
        assert!(git(&remote, &["rev-parse", "--verify", &reference]).is_err());
        fs::remove_file(reject).unwrap();
        git(
            &cwd,
            &["commit", "--allow-empty", "-m", "same tree, new head"],
        )
        .unwrap();
        // Re-enter the command with only persisted state after publication fails.
        let retried = execute(submit(), &cwd, &state).unwrap();
        assert_eq!(retried["ticket"], id);
        assert_eq!(retried["deduped"], true);
        assert_eq!(
            git(&remote, &["rev-parse", &reference]).unwrap(),
            pending[0].head
        );
        assert_eq!(read_tickets(&state.join("gate-queue")).unwrap().len(), 1);
        // A lost publication or legacy queued ticket is also repaired by dedupe.
        git(&remote, &["update-ref", "-d", &reference]).unwrap();
        assert_eq!(execute(submit(), &cwd, &state).unwrap()["ticket"], id);
        assert_eq!(
            git(&remote, &["rev-parse", &reference]).unwrap(),
            pending[0].head
        );
        let status = execute(GateCommand::Status { ticket: id.clone() }, &cwd, &state).unwrap();
        assert_eq!(status["state"], "queued");
        assert!(
            execute(
                GateCommand::Wait {
                    ticket: id.clone(),
                    timeout: 0
                },
                &cwd,
                &state
            )
            .unwrap_err()
            .contains("timed out")
        );
        assert_eq!(
            execute(GateCommand::Cancel { ticket: id.clone() }, &cwd, &state).unwrap()["state"],
            "cancelled"
        );
        assert_eq!(
            execute(
                GateCommand::Wait {
                    ticket: id,
                    timeout: 0
                },
                &cwd,
                &state
            )
            .unwrap()["state"],
            "cancelled"
        );
        check_completion(&cwd, &dir);
    }
    #[cfg(unix)]
    fn check_completion(cwd: &Path, dir: &Path) {
        let success = dir.join("success");
        let submitted = execute(submit(), cwd, &success).unwrap();
        let id = submitted["ticket"].as_str().unwrap();
        assert_eq!(submitted["state"], "queued");
        assert_eq!(execute(submit(), cwd, &success).unwrap()["deduped"], true);
        let scheduler = Scheduler::new(
            &success,
            Fake {
                hosts: vec!["good".into()],
                refusals: 0,
            },
        );
        scheduler.place_once().unwrap().unwrap();
        let result: ResultRecord = serde_json::from_slice(
            &fs::read(success.join(format!("gate-queue/{id}/result.json"))).unwrap(),
        )
        .unwrap();
        assert!(result.passed);
        assert_eq!(result.ticket, id);
        assert_eq!(
            execute(
                GateCommand::Wait {
                    ticket: id.into(),
                    timeout: 0
                },
                cwd,
                &success
            )
            .unwrap()["state"],
            "passed"
        );
        let mut failed = read_ticket(&success, id).unwrap();
        failed.state = "failed".into();
        scheduler.save(&failed).unwrap();
        assert_eq!(
            execute(
                GateCommand::Wait {
                    ticket: id.into(),
                    timeout: 0
                },
                cwd,
                &success
            )
            .unwrap()["state"],
            "failed"
        );
        let retried = execute(submit(), cwd, &success).unwrap();
        assert_ne!(retried["ticket"], id);
        assert_eq!(retried["state"], "queued");
    }
    #[cfg(unix)]
    fn check_alert_delivery() {
        let dir = PathBuf::from(std::env::var_os("GATE_QUEUE_FIXTURE").unwrap());
        let alert_state = dir.join("alert-state");
        let root = alert_state.join("gate-queue");
        fs::create_dir_all(root.join("tickets")).unwrap();
        ticket(&root, "old", "repo", Priority::New, ALERT_AFTER + 1);
        let scheduler = Scheduler::new(
            &alert_state,
            Fake {
                hosts: vec![],
                refusals: 0,
            },
        );
        scheduler.place_once().unwrap();
        assert!(read_ticket(&alert_state, "old").unwrap().alert_sent);
        let restarted = Scheduler::new(
            &alert_state,
            Fake {
                hosts: vec![],
                refusals: 0,
            },
        );
        restarted.place_once().unwrap();
        ticket(&root, "young", "repo", Priority::Mq, 0);
        restarted.place_once().unwrap();
        assert!(!read_ticket(&alert_state, "young").unwrap().alert_sent);
        assert_eq!(fs::read_to_string(dir.join("alerts")).unwrap(), "old\n");
    }
}
