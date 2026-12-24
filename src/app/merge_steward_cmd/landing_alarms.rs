use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Instant;

use chrono::{DateTime, Utc};

use super::RepoReport;
use crate::relay::transport::{DEADLINE_SPENT, SendGuard};

pub(super) fn update_flow_monitor(
    state_dir: &Path,
    global_dir: &Path,
    repos: &[String],
    reports: &[RepoReport],
    runner: &dyn crate::relay::transport::CmuxRunner,
) -> Result<(), String> {
    let config =
        crate::config::LoadedConfig::load_machine_global_from_dir(global_dir.to_path_buf())
            .map_err(|e| e.to_string())?;
    let reports = serde_json::to_value(reports).map_err(|e| e.to_string())?;
    let path = state_dir.join("flow-monitor.json");
    let _lock = super::try_acquire_ledger_lock(&path)
        .map_err(|e| e.message)?
        .ok_or("another flow monitor pass is writing its ledger")?;
    let ledger = crate::flow_monitor::load(&path)?;
    let now = Utc::now();
    let relay = crate::relay::config::parse(&config.data).ok();
    let owner = |_: &str, _: Option<u64>| "unassigned".to_owned();
    let result = crate::flow_monitor::run_pass(&config.data, repos, &reports, ledger, now, &owner);
    let lead = Lead::new(relay.as_ref(), runner, None);
    persist_flow_monitor(state_dir, result, now, lead)
}

pub(super) fn persist_flow_monitor(
    state_dir: &Path,
    mut result: crate::flow_monitor::PassResult,
    now: DateTime<Utc>,
    mut lead: Lead<'_>,
) -> Result<(), String> {
    let path = state_dir.join("flow-monitor.json");
    send_alerts(
        &mut result,
        &state_dir.join("flow-monitor-alerts.jsonl"),
        now,
        &mut |repo, text| lead.send(repo, text),
        &mut |ledger| crate::flow_monitor::save(&path, ledger),
    )?;
    if let Some(digest) = result.digest {
        append(&state_dir.join("flow-monitor-digests.jsonl"), &digest)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Sent {
    Delivered,
    Failed,
    NotTried,
}

pub(super) fn send_alerts(
    result: &mut crate::flow_monitor::PassResult,
    log: &Path,
    now: DateTime<Utc>,
    send: &mut dyn FnMut(&str, &str) -> Sent,
    save: &mut dyn FnMut(&crate::flow_monitor::Ledger) -> Result<(), String>,
) -> Result<(), String> {
    let mut outcome = Ok(());
    for alert in &result.alerts {
        if let Some(item) = result.ledger.items.get_mut(&alert.key)
            && item.last_alert_at == Some(alert.at)
        {
            item.last_alert_at = None;
        }
        if !result.ledger.logged(&alert.key) {
            result.ledger.queue_log(alert, false);
        }
    }
    save(&result.ledger)?;
    if let Err(error) = flush_log(log, &mut result.ledger, save) {
        outcome = Err(error);
    }
    for alert in &result.alerts {
        let answer = send(
            &alert.repo,
            &format!(
                "flow alert {}: {}\nOwner: {}\nEvidence: {}\nNext action: {}",
                alert.state, alert.reason, alert.owner, alert.evidence, alert.next_action
            ),
        );
        if answer == Sent::NotTried {
            result.ledger.skipped(&alert.key);
        } else {
            result
                .ledger
                .attempted(&alert.key, answer == Sent::Delivered, now);
        }
        if answer == Sent::Delivered && !result.ledger.delivery_logged(&alert.key) {
            result.ledger.queue_log(alert, true);
        }
        // Save a successful send before exposing its delivery row.
        save(&result.ledger)?;
    }
    if !result.alerts.is_empty()
        && let Err(error) = flush_log(log, &mut result.ledger, save)
    {
        outcome = Err(error);
    }
    outcome
}

fn flush_log(
    path: &Path,
    ledger: &mut crate::flow_monitor::Ledger,
    save: &mut dyn FnMut(&crate::flow_monitor::Ledger) -> Result<(), String>,
) -> Result<(), String> {
    if ledger.pending_log.is_empty() {
        return Ok(());
    }
    let mut written = BTreeSet::new();
    match File::open(path) {
        Ok(file) => {
            for line in BufReader::new(file).split(b'\n') {
                let line = line.map_err(|e| format!("{}: {e}", path.display()))?;
                if let Ok(row) = serde_json::from_slice::<serde_json::Value>(&line)
                    && let Some(receipt) = row.get("receipt").and_then(serde_json::Value::as_str)
                    && ledger.pending_log.contains_key(receipt)
                {
                    written.insert(receipt.to_owned());
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("{}: {error}", path.display())),
    }
    let write = || -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(path)?;
        if file.metadata()?.len() > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut tail = [0];
            file.read_exact(&mut tail)?;
            if tail != *b"\n" {
                writeln!(file)?;
            }
        }
        for (receipt, record) in &ledger.pending_log {
            if !written.contains(receipt) {
                writeln!(file, "{record}")?;
            }
        }
        file.sync_all()
    };
    write().map_err(|e| format!("{}: {e}", path.display()))?;
    ledger.pending_log.clear();
    save(ledger)
}

fn append(path: &Path, record: &serde_json::Value) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    writeln!(file, "{record}").map_err(|e| format!("{}: {e}", path.display()))
}

pub(super) struct Lead<'a> {
    relay: Option<&'a crate::relay::config::RelayConfig>,
    local: String,
    runner: &'a dyn crate::relay::transport::CmuxRunner,
    routes: crate::relay::transport::Routes,
    unreachable: std::collections::BTreeSet<crate::relay::config::Address>,
    deadline: Option<Instant>,
}

impl<'a> Lead<'a> {
    pub(super) fn new(
        relay: Option<&'a crate::relay::config::RelayConfig>,
        runner: &'a dyn crate::relay::transport::CmuxRunner,
        deadline: Option<Instant>,
    ) -> Self {
        Self {
            relay,
            local: relay
                .map(crate::app::owner_cmd::local_host)
                .unwrap_or_default(),
            runner,
            routes: crate::relay::transport::Routes::default(),
            unreachable: std::collections::BTreeSet::new(),
            deadline,
        }
    }

    fn send(&mut self, repo: &str, text: &str) -> Sent {
        let Some(relay) = self
            .relay
            .filter(|relay| relay.enabled && relay.mode == crate::relay::config::Mode::Send)
        else {
            return Sent::Failed;
        };
        let Some(address) = relay.fallbacks(repo).lead else {
            return Sent::Failed;
        };
        if crate::relay::refuses_verdict_text(text) {
            return Sent::Failed;
        }
        if self.unreachable.contains(&address) {
            return Sent::NotTried;
        }
        let sent = crate::relay::transport::send_before(
            self.runner,
            relay,
            &self.local,
            &address,
            text,
            &mut self.routes,
            SendGuard {
                deadline: self.deadline,
                before_send: &mut || Ok(()),
            },
        );
        match sent {
            Ok(_) => Sent::Delivered,
            Err(error) if error == DEADLINE_SPENT => Sent::NotTried,
            Err(_) => {
                self.unreachable.insert(address);
                Sent::Failed
            }
        }
    }
}
