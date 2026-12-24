use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use super::{RepoObservation, RepoReport, StewardLedger};
use crate::flow_monitor::landing::{Facts, PrFacts};
use crate::relay::transport::{DEADLINE_SPENT, SendGuard};

const SEND_FLOOR: Duration = Duration::from_secs(20);

#[cfg(test)]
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
            let mutation = reports
                .iter()
                .find(|report| report.number == fact.number && report.head_sha == fact.head_sha)
                .and_then(|report| report.mutation.as_deref());
            let queued = mutation
                .and_then(|mutation| {
                    mutation.split(',').find_map(|part| {
                        if part.starts_with("enqueued") || part.starts_with("queued") {
                            Some(true)
                        } else if part.starts_with("dequeued")
                            || part.starts_with("removed_from_queue")
                            || part.starts_with("queue_removed")
                        {
                            Some(false)
                        } else {
                            None
                        }
                    })
                })
                .unwrap_or_else(|| fact.queue_position.is_some());
            PrFacts {
                number: fact.number,
                head: fact.head_sha.clone(),
                draft: fact.draft,
                queued,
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
) -> Result<(), String> {
    let config =
        crate::config::LoadedConfig::load_machine_global_from_dir(global_dir.to_path_buf())
            .map_err(|e| e.to_string())?;
    let reports = serde_json::to_value(reports).map_err(|e| e.to_string())?;
    let ledger = crate::flow_monitor::load(&state_dir.join("flow-monitor.json"))?;
    let now = Utc::now();
    let relay = crate::relay::config::parse(&config.data).ok();
    let owner = |repo: &str, pr: Option<u64>| owner_of(state_dir, relay.as_ref(), repo, pr);
    let result = crate::flow_monitor::run_pass(&config.data, repos, &reports, ledger, now, &owner);
    let runner = crate::relay::transport::ProcessRunner {
        timeout: Duration::from_secs(40),
    };
    let lead = Lead::new(relay.as_ref(), &runner, deadline);
    persist_flow_monitor(state_dir, result, now, lead)
}

pub(super) fn persist_flow_monitor(
    state_dir: &Path,
    mut result: crate::flow_monitor::PassResult,
    now: DateTime<Utc>,
    mut lead: Lead<'_>,
) -> Result<(), String> {
    let path = state_dir.join("flow-monitor.json");
    let sent = send_alerts(
        &mut result,
        &state_dir.join("flow-monitor-alerts.jsonl"),
        now,
        &mut |repo, text| lead.send(repo, text),
        &mut |ledger| crate::flow_monitor::save(&path, ledger),
    );
    crate::flow_monitor::save(&path, &result.ledger)?;
    sent?;
    if let Some(digest) = &result.digest {
        append(&state_dir.join("flow-monitor-digests.jsonl"), digest)?;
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
    }
    for alert in &result.alerts {
        if !result.ledger.logged(&alert.key) {
            if append(log, &alert.log_record(false)).is_ok() {
                if let Some(condition) = result.ledger.conditions.get_mut(&alert.key) {
                    condition.raised_logged = true;
                }
                if let Some(item) = result.ledger.items.get_mut(&alert.key) {
                    item.raised_logged = true;
                }
            } else {
                outcome = Err(format!("could not append alert {}", alert.key));
            }
        }
    }
    for alert in std::mem::take(&mut result.alerts) {
        let answer = send(
            &alert.repo,
            &format!(
                "flow alert {}: {}\nOwner: {}\nEvidence: {}\nNext action: {}",
                alert.state, alert.reason, alert.owner, alert.evidence, alert.next_action
            ),
        );
        let delivered = answer == Sent::Delivered;
        if answer == Sent::NotTried {
            result.ledger.skipped(&alert.key);
        } else {
            result.ledger.attempted(&alert.key, delivered, now);
        }
        if delivered {
            let delivery_logged = result
                .ledger
                .conditions
                .get(&alert.key)
                .is_some_and(|condition| condition.delivery_logged)
                || result
                    .ledger
                    .items
                    .get(&alert.key)
                    .is_some_and(|item| item.delivery_logged);
            if !delivery_logged {
                match append(log, &alert.log_record(true)) {
                    Ok(()) => {
                        if let Some(condition) = result.ledger.conditions.get_mut(&alert.key) {
                            condition.delivery_logged = true;
                        }
                        if let Some(item) = result.ledger.items.get_mut(&alert.key) {
                            item.delivery_logged = true;
                        }
                    }
                    Err(error) => outcome = Err(error),
                }
            }
            outcome = outcome.and(save(&result.ledger));
        }
        result.alerts.push(alert);
    }
    outcome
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
