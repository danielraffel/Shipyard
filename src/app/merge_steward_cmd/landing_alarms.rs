use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use super::{RepoObservation, RepoReport, StewardLedger};
use crate::flow_monitor::landing::{Facts, PrFacts, QueueEntry};
use crate::relay::transport::{DEADLINE_SPENT, SendGuard};

const SEND_FLOOR: Duration = Duration::from_secs(20);

#[cfg(all(test, unix))]
pub(super) fn facts(observation: &RepoObservation, ledger: &StewardLedger) -> Facts {
    facts_after(observation, ledger, &[])
}

pub(super) fn facts_after(
    observation: &RepoObservation,
    ledger: &StewardLedger,
    reports: &[super::PrReport],
) -> Facts {
    let prs = observation
        .prs
        .iter()
        .map(|pr| {
            let fact = &pr.fact;
            let queue_write = reports
                .iter()
                .filter(|report| report.number == fact.number && report.head_sha == fact.head_sha)
                .filter_map(|report| report.mutation.as_deref())
                .flat_map(|mutation| mutation.split(','))
                .filter_map(|part| match part.split(':').next().unwrap_or_default() {
                    "enqueued" | "enqueued_priority_restored" => Some(true),
                    "dequeued"
                    | "dequeued_held"
                    | "dequeued_unapproved"
                    | "dequeued_unreadable_streak"
                    | "dequeued_solo_entry"
                    | "doomed_group_dequeued" => Some(false),
                    _ => None,
                })
                .next_back();
            let queued = queue_write.unwrap_or_else(|| fact.queue_position.is_some());
            let queue_entry = match queue_write {
                Some(true) => Some(QueueEntry::EnqueuedThisPass),
                None if queued => observation
                    .merge_group_enqueued_at
                    .get(&fact.number)
                    .and_then(|at| at.parse().ok())
                    .map(QueueEntry::ObservedAt),
                _ => None,
            };
            PrFacts {
                number: fact.number,
                head: fact.head_sha.clone(),
                draft: fact.draft,
                queued,
                queue_entry,
                armed: fact.auto_merge_active,
                held: crate::merge_steward::excluded_admission_label(&fact.labels),
                steward_removed_at: super::unapproved_admission::steward_removal_times(
                    ledger,
                    &observation.repo,
                    fact.number,
                    &fact.head_sha,
                )
                .into_iter()
                .max(),
            }
        })
        .collect();
    Facts {
        base: observation.base.clone(),
        base_sha: observation.base_sha.clone(),
        merge_queue: observation.merge_queue,
        prs,
    }
}

fn owner_of(
    state_dir: &Path,
    relay: Option<&crate::relay::config::RelayConfig>,
    repo: &str,
    pr: Option<u64>,
) -> String {
    pr.and_then(|pr| crate::owner_registry::load(state_dir, repo, pr))
        .filter(|record| !record.released)
        .and_then(|record| {
            let session = record.surface.or(record.agent).or(record.session)?;
            Some(format!("{}/{session}", record.host))
        })
        .or_else(|| {
            let lead = relay?.fallbacks(repo).lead?;
            Some(format!("lead {}/{}", lead.host, lead.surface))
        })
        .unwrap_or_else(|| "unassigned".to_owned())
}

pub(super) fn send_deadline(
    started: Instant,
    budget: Option<Duration>,
    now: Instant,
) -> Option<Instant> {
    budget.map(|budget| (started + budget).max(now + SEND_FLOOR))
}

pub(super) fn update_flow_monitor(
    state_dir: &Path,
    global_dir: &Path,
    repos: &[String],
    reports: &[RepoReport],
    deadline: Option<Instant>,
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
    let owner = |repo: &str, pr: Option<u64>| owner_of(state_dir, relay.as_ref(), repo, pr);
    let result = crate::flow_monitor::run_pass(&config.data, repos, &reports, ledger, now, &owner);
    let lead = Lead::new(relay.as_ref(), runner, deadline);
    persist_flow_monitor(state_dir, result, now, lead)
}

pub(super) fn persist_flow_monitor(
    state_dir: &Path,
    mut result: crate::flow_monitor::PassResult,
    now: DateTime<Utc>,
    mut lead: Lead<'_>,
) -> Result<(), String> {
    let path = state_dir.join("flow-monitor.json");
    if let Some(digest) = result.digest.take() {
        // Saved with the ledger that records this digest as made.
        let receipt = now.to_rfc3339();
        let mut row = digest;
        row["receipt"] = receipt.clone().into();
        result.ledger.pending_digests.insert(receipt, row);
    }
    let mut saved = false;
    let sent = send_alerts(
        &mut result,
        &state_dir.join("flow-monitor-alerts.jsonl"),
        now,
        &mut |repo, text| lead.send(repo, text),
        &mut |ledger| {
            crate::flow_monitor::save(&path, ledger)?;
            saved = true;
            Ok(())
        },
    );
    if !saved {
        // Without a ledger that has the digest, every pass would add one.
        return sent;
    }
    let digested = flush_log(
        &state_dir.join("flow-monitor-digests.jsonl"),
        &mut result.ledger,
        |ledger| &mut ledger.pending_digests,
        &mut |ledger| crate::flow_monitor::save(&path, ledger),
    );
    sent.and(digested)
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
    if let Err(error) = flush_log(log, &mut result.ledger, |l| &mut l.pending_log, save) {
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
        && let Err(error) = flush_log(log, &mut result.ledger, |l| &mut l.pending_log, save)
    {
        outcome = Err(error);
    }
    outcome
}

/// Append the saved rows `pending` selects, then drop them from the ledger.
fn flush_log(
    path: &Path,
    ledger: &mut crate::flow_monitor::Ledger,
    pending: fn(&mut crate::flow_monitor::Ledger) -> &mut BTreeMap<String, serde_json::Value>,
    save: &mut dyn FnMut(&crate::flow_monitor::Ledger) -> Result<(), String>,
) -> Result<(), String> {
    let rows = pending(ledger).clone();
    if rows.is_empty() {
        return Ok(());
    }
    let mut written = BTreeSet::new();
    match File::open(path) {
        Ok(file) => {
            for line in BufReader::new(file).split(b'\n') {
                let line = line.map_err(|e| format!("{}: {e}", path.display()))?;
                if let Ok(row) = serde_json::from_slice::<serde_json::Value>(&line)
                    && let Some(receipt) = row.get("receipt").and_then(serde_json::Value::as_str)
                    && rows.contains_key(receipt)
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
        for (receipt, record) in &rows {
            if !written.contains(receipt) {
                writeln!(file, "{record}")?;
            }
        }
        file.sync_all()
    };
    write().map_err(|e| format!("{}: {e}", path.display()))?;
    pending(ledger).clear();
    save(ledger)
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
