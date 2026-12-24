use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::config::{Address, Mode};
use super::pass::PassInput;
use super::transport::{Routes, SendGuard, send_before};
use conditions::{Finding, Outcome};
pub(crate) use conditions::{PrState, Target};

mod conditions;

/// A head's checks must still all be finished this long after they first
/// were: more can be created meanwhile.
const SETTLE_SECS: i64 = 60;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Wait {
    repo: String,
    target: Target,
    surface: String,
    #[serde(default)]
    host: Option<String>,
    resume: String,
    budget_hours: u32,
    pub(crate) created: DateTime<Utc>,
    alerted: bool,
    closed: bool,
    /// How it ended, what happened, and when that was first seen.
    #[serde(default)]
    result: Option<Outcome>,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    ended_at: Option<DateTime<Utc>>,
    /// When every check on the head was first seen finished.
    #[serde(default)]
    settling_since: Option<DateTime<Utc>>,
}

pub(crate) fn validate_surface(surface: &str) -> Result<(), String> {
    let safe = crate::owner_registry::safe_value(surface)
        && !surface.starts_with(['-', '/'])
        && !surface.starts_with("role:")
        && !surface.contains('/');
    safe.then_some(())
        .ok_or_else(|| "expected a cmux surface ID".to_owned())
}

impl Wait {
    pub(crate) fn new(
        reference: &str,
        kind: &str,
        state: Option<PrState>,
        surface: String,
        resume: String,
        budget_hours: u32,
    ) -> Result<Self, String> {
        validate_surface(&surface)?;
        if resume.trim().is_empty()
            || resume.chars().any(char::is_control)
            || super::refuses_verdict_text(&resume)
        {
            return Err("resume must be a nonempty line without verdict text".to_owned());
        }
        let (repo, target) = Target::parse(reference, kind, state)?;
        Ok(Self {
            repo,
            target,
            surface,
            host: None,
            resume,
            budget_hours,
            created: Utc::now(),
            alerted: false,
            closed: false,
            result: None,
            detail: None,
            ended_at: None,
            settling_since: None,
        })
    }

    /// Store what a read found. The first result stays.
    fn note(&mut self, finding: &Finding, now: DateTime<Utc>) {
        if self.result.is_some() || self.closed {
            return;
        }
        let (outcome, detail) = match finding {
            Finding::Ended(outcome, detail) => (*outcome, detail),
            Finding::Settling(detail) => {
                let since = *self.settling_since.get_or_insert(now);
                if now - since < chrono::Duration::seconds(SETTLE_SECS) {
                    return;
                }
                (Outcome::Met, detail)
            }
            Finding::Open => {
                self.settling_since = None;
                return;
            }
        };
        self.result = Some(outcome);
        self.detail = Some(detail.clone());
        self.ended_at = Some(now);
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Registry {
    next: u64,
    waits: BTreeMap<u64, Wait>,
    agents: BTreeMap<String, super::sentinel::Agent>,
}

fn load(dir: &Path) -> Result<Registry, String> {
    match std::fs::read(dir.join("wait-registry.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Registry::default()),
        Err(error) => Err(error.to_string()),
    }
}

fn edit<T>(
    dir: &Path,
    change: impl FnOnce(&mut Registry) -> Result<T, String>,
) -> Result<T, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("wait-registry.lock"))
        .map_err(|e| e.to_string())?;
    fs2::FileExt::lock_exclusive(&file).map_err(|e| e.to_string())?;
    let _lock = crate::file_lock::LockedFile::new(file);
    let mut registry = load(dir)?;
    let output = change(&mut registry)?;
    crate::durable_file::replace_json(&dir.join("wait-registry.json"), &registry, true)
        .map_err(|e| e.to_string())?;
    Ok(output)
}

pub(crate) fn register(dir: &Path, wait: Wait) -> Result<u64, String> {
    edit(dir, |registry| {
        let id = registry
            .next
            .checked_add(1)
            .ok_or("wait ID space exhausted")?;
        registry.next = id;
        registry.waits.insert(id, wait);
        Ok(id)
    })
}

#[derive(Serialize)]
pub(crate) struct OpenWait {
    pub(crate) id: String,
    pub(crate) repo: String,
    pub(crate) target: Target,
    pub(crate) surface: String,
    pub(crate) age_minutes: i64,
}

pub(crate) fn list(
    dir: &Path,
    surface: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Vec<OpenWait>, String> {
    Ok(load(dir)?
        .waits
        .into_iter()
        .filter(|(_, w)| !w.closed && surface.is_none_or(|s| s == w.surface))
        .map(|(id, w)| OpenWait {
            id: format!("wait-{id}"),
            repo: w.repo,
            target: w.target,
            surface: w.surface,
            age_minutes: (now - w.created).num_minutes().max(0),
        })
        .collect())
}

pub(crate) fn agents(dir: &Path) -> Result<BTreeMap<String, super::sentinel::Agent>, String> {
    Ok(load(dir)?.agents)
}

pub(crate) fn set_agent(
    dir: &Path,
    surface: String,
    agent: super::sentinel::Agent,
) -> Result<(), String> {
    edit(dir, |registry| {
        registry.agents.insert(surface, agent);
        Ok(())
    })
}

pub(crate) fn reserve_stall(
    dir: &Path,
    surface: &str,
    mut agent: super::sentinel::Agent,
    fingerprint: String,
) -> Result<(), String> {
    edit(dir, |registry| {
        if registry.agents.get(surface) != Some(&agent) {
            return Err("stall registration changed".to_owned());
        }
        agent.notified = Some(fingerprint);
        registry.agents.insert(surface.to_owned(), agent);
        Ok(())
    })
}

pub(crate) fn record_check_wait(
    dir: &Path,
    repo: &str,
    pr: u32,
    surface: &str,
    resume: &str,
) -> Result<bool, String> {
    let repo = repo.to_ascii_lowercase();
    edit(dir, |registry| {
        if registry.waits.values().any(|wait| {
            !wait.closed
                && wait.repo == repo
                && wait.surface == surface.rsplit_once('/').map_or(surface, |(_, value)| value)
                && wait.host.as_deref() == surface.rsplit_once('/').map(|(host, _)| host)
                && wait.target == Target::Pr(pr, PrState::Actionable)
        }) {
            return Ok(false);
        }
        let id = registry
            .next
            .checked_add(1)
            .ok_or("wait ID space exhausted")?;
        registry.next = id;
        let mut wait = Wait::new(
            &format!("{repo}#{pr}"),
            "pr",
            Some(PrState::Actionable),
            surface
                .rsplit_once('/')
                .map_or(surface, |(_, value)| value)
                .to_owned(),
            resume.to_owned(),
            24,
        )?;
        wait.host = surface.rsplit_once('/').map(|(host, _)| host.to_owned());
        registry.waits.insert(id, wait);
        Ok(true)
    })
}

fn delivery_target(wait: &Wait, local_host: &str) -> Address {
    Address {
        host: wait.host.as_deref().unwrap_or(local_host).to_owned(),
        surface: wait.surface.clone(),
        socket: None,
    }
}

#[derive(Default)]
pub(super) struct Watch {
    waits: BTreeMap<u64, Wait>,
    findings: BTreeMap<u64, Finding>,
}

impl Watch {
    pub(super) fn load(dir: &Path, repo: &str) -> Result<Self, String> {
        Ok(Self {
            waits: load(dir)?
                .waits
                .into_iter()
                .filter(|(_, wait)| !wait.closed && wait.repo.eq_ignore_ascii_case(repo))
                .collect(),
            findings: BTreeMap::new(),
        })
    }

    /// The waits that still need an answer.
    fn pending(&self) -> impl Iterator<Item = (u64, &Wait)> {
        self.waits
            .iter()
            .filter(|(_, wait)| wait.result.is_none())
            .map(|(&id, wait)| (id, wait))
    }

    pub(super) fn fields(&self, live: &[u64]) -> String {
        self.pending()
            .flat_map(|(id, wait)| wait.target.fields(id, live))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub(super) fn observe(
        &mut self,
        read: &super::RepoRead,
        actions: &BTreeMap<u64, super::StewardAction>,
        gates: &BTreeSet<String>,
    ) {
        let found: Vec<_> = self
            .pending()
            .filter_map(|(id, wait)| {
                let action = |number: u64| actions.get(&number).cloned();
                let finding = wait.target.observed(&wait.repo, id, read, action, gates)?;
                Some((id, finding))
            })
            .collect();
        self.findings.extend(found);
    }

    /// Store what was observed. A result that could not be stored is not
    /// sent: the next pass finds it again.
    fn store(&mut self, input: &PassInput<'_>, log: &mut Vec<Value>) {
        for (id, wait) in &mut self.waits {
            let Some(finding) = self.findings.get(id) else {
                continue;
            };
            let mut noted = wait.clone();
            noted.note(finding, input.now);
            if (noted.result, noted.settling_since) == (wait.result, wait.settling_since) {
                continue;
            }
            let stored = edit(input.state_dir, |registry| {
                let live = registry.waits.get_mut(id).ok_or("wait disappeared")?;
                live.note(finding, input.now);
                Ok(live.clone())
            });
            match stored {
                Ok(stored) => *wait = stored,
                Err(error) => log.push(json!({"kind":"wait_registry_error","error":error})),
            }
        }
    }

    pub(super) fn deliver(
        mut self,
        input: &PassInput<'_>,
        repo: &str,
        routes: &mut Routes,
        log: &mut Vec<Value>,
    ) {
        if input.mode != Mode::Send || self.waits.is_empty() {
            return;
        }
        self.store(input, log);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut send =
            |address: &Address, text: &str, before_send: &mut dyn FnMut() -> Result<(), String>| {
                send_before(
                    input.runner,
                    input.config,
                    input.local_host,
                    address,
                    text,
                    routes,
                    SendGuard {
                        deadline: Some(deadline),
                        before_send,
                    },
                )
                .is_ok()
            };
        for (id, wait) in self.waits {
            if Instant::now() >= deadline {
                break;
            }
            if let Some(outcome) = wait.result {
                let what = wait.detail.as_deref().unwrap_or("it ended");
                let target = delivery_target(&wait, input.local_host);
                let text = match outcome {
                    Outcome::Met => {
                        format!("Shipyard wait-{id} is met: {what}. Resume: {}", wait.resume)
                    }
                    Outcome::Impossible => {
                        format!("Shipyard wait-{id} is impossible: {what}. Replan the dependency.")
                    }
                };
                let mut reserved = false;
                let delivered = send(&target, &text, &mut || {
                    reserve(input.state_dir, id, true)?;
                    reserved = true;
                    Ok(())
                });
                if reserved {
                    log.push(json!({"kind":"wait_result","id":id,"repo":repo,"outcome":outcome,"delivered":delivered}));
                    continue;
                }
            }
            if !wait.alerted
                && (input.now - wait.created).num_hours() >= i64::from(wait.budget_hours)
            {
                if let Err(error) = reserve(input.state_dir, id, false) {
                    log.push(json!({"kind":"wait_registry_error","error":error}));
                    continue;
                }
                let delivered = input.config.fallbacks(repo).lead.is_some_and(|lead| {
                    send(&lead, &format!("Shipyard wait-{id} for {repo} exceeded its {}h budget. Check the dependency and its resume plan.", wait.budget_hours), &mut || Ok(()))
                });
                log.push(json!({"kind":"wait_overdue","repo":repo,"id":id,"delivered":delivered}));
            }
        }
    }
}

fn reserve(dir: &Path, id: u64, close: bool) -> Result<(), String> {
    edit(dir, |registry| {
        let wait = registry.waits.get_mut(&id).ok_or("wait disappeared")?;
        if wait.closed || (!close && wait.alerted) {
            return Err("wait event already reserved".to_owned());
        }
        wait.closed = close;
        wait.alerted |= !close;
        Ok(())
    })
}

#[cfg(test)]
#[test]
fn checks_must_stay_finished_for_a_minute() {
    let mut wait = Wait::new(
        &format!("o/r#7@{}", "a".repeat(40)),
        "checks",
        None,
        "S1".to_owned(),
        "Read the results".to_owned(),
        24,
    )
    .expect("wait");
    let start = wait.created;
    let at = |secs: i64| start + chrono::Duration::seconds(secs);
    let done = Finding::Settling("every check passed".to_owned());
    wait.note(&done, at(0));
    wait.note(&Finding::Open, at(30));
    wait.note(&done, at(40));
    wait.note(&done, at(99));
    assert_eq!(wait.result, None, "a new check started meanwhile");
    wait.note(&done, at(100));
    assert_eq!(wait.result, Some(Outcome::Met));
    // The first result stays.
    wait.note(
        &Finding::Ended(Outcome::Impossible, "closed".to_owned()),
        at(200),
    );
    assert_eq!(wait.detail.as_deref(), Some("every check passed"));
}

#[cfg(test)]
#[test]
fn check_wait_deduplication_normalizes_repository_case() {
    let dir = tempfile::tempdir().expect("temp");
    assert!(
        record_check_wait(
            dir.path(),
            "Generous-Corp/pulp",
            2526,
            "m5/S1",
            "Resume when checks finish.",
        )
        .expect("first wait")
    );
    assert!(
        !record_check_wait(
            dir.path(),
            "Generous-Corp/pulp",
            2526,
            "m5/S1",
            "Resume when checks finish.",
        )
        .expect("duplicate wait")
    );
    let registry = load(dir.path()).expect("registry");
    assert_eq!(registry.waits.len(), 1);
    assert_eq!(
        registry.waits.values().next().unwrap().repo,
        "generous-corp/pulp"
    );
}

#[test]
fn recorded_wait_delivery_targets_the_recorded_host() {
    let wait = Wait::new(
        "Generous-Corp/pulp#2526",
        "pr",
        Some(PrState::Actionable),
        "S1".to_owned(),
        "Resume when checks finish.".to_owned(),
        24,
    )
    .expect("wait");
    let mut wait = wait;
    wait.host = Some("m5".to_owned());
    let target = delivery_target(&wait, "m3");
    assert_eq!(target.host, "m5");
    assert_eq!(target.surface, "S1");
}
