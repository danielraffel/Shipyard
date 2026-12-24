//! Waits on something GitHub will report, and the message that restarts the
//! waiting work.
//!
//! `shipyard wait-for` records one in this host's `wait-registry.json`. Two
//! readers check them: the relay, for the repositories it reads anyway, and
//! the Shipyard daemon, for every open wait on its host ([`watch_pass`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::config::{Address, Mode, RelayConfig};
use super::pass::PassInput;
use super::transport::{CmuxRunner, Routes, SendGuard, send_before};
use conditions::{Finding, Outcome};
pub(crate) use conditions::{PrState, Target};

mod conditions;

/// A finding that may not last must still hold after this long.
const SETTLE_SECS: i64 = 60;
/// A watch heartbeat older than this means nothing checks this host's waits.
const HEARTBEAT_STALE_MINUTES: i64 = 10;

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
    /// When a finding that may not last was first seen.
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

    /// Whether only the relay can tell that it is met: nothing else reads the
    /// steward's verdict on an open pull request.
    pub(crate) fn needs_relay(&self) -> bool {
        matches!(self.target, Target::Pr(_, PrState::Actionable))
    }

    /// Store what a read found. The first result stays.
    fn note(&mut self, finding: &Finding, now: DateTime<Utc>) {
        if self.result.is_some() || self.closed {
            return;
        }
        let (outcome, detail) = match finding {
            Finding::Ended(outcome, detail) => (*outcome, detail),
            Finding::Settling(outcome, detail) => {
                let since = *self.settling_since.get_or_insert(now);
                if now - since < chrono::Duration::seconds(SETTLE_SECS) {
                    return;
                }
                (*outcome, detail)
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

/// What the last [`watch_pass`] on this host did.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct WatchReport {
    /// When it ran.
    pub at: Option<DateTime<Utc>>,
    /// `[relay] enabled = false`: nothing is checked.
    pub disabled: bool,
    /// Waits open after the pass.
    pub open: usize,
    /// Failed reads and registry errors.
    pub errors: Vec<String>,
    /// Repositories GitHub refused to read, and when to ask again.
    pub paused: BTreeMap<String, Pause>,
    /// What was delivered, for the daemon log.
    pub log: Vec<Value>,
}

/// A repository whose reads fail is left alone for 2, 4, 8, 16 and then 30
/// minutes. Deadlines and messages go on.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Pause {
    failures: u32,
    until: DateTime<Utc>,
}

const MAX_PAUSE_MINUTES: i64 = 30;

impl Pause {
    /// The pause after one more failed read.
    fn after(previous: Option<&Self>, now: DateTime<Utc>) -> Self {
        let failures = previous.map_or(0, |pause| pause.failures).saturating_add(1);
        let minutes = (1_i64 << failures.min(5)).min(MAX_PAUSE_MINUTES);
        Self {
            failures,
            until: now + chrono::Duration::minutes(minutes),
        }
    }
}

fn heartbeat_path(dir: &Path) -> std::path::PathBuf {
    dir.join("wait-watch.json")
}

/// The last watch pass on this host, if any ran.
pub(crate) fn last_watch(dir: &Path) -> Option<WatchReport> {
    serde_json::from_slice(&std::fs::read(heartbeat_path(dir)).ok()?).ok()
}

/// Why nothing on this host is checking its waits, if nothing is.
pub(crate) fn unwatched(dir: &Path, now: DateTime<Utc>) -> Option<String> {
    let Some(report) = last_watch(dir) else {
        return Some("no Shipyard daemon on this host has checked waits yet".to_owned());
    };
    if report.disabled {
        return Some("`[relay] enabled = false` on this host turns wait checks off".to_owned());
    }
    let age = report.at.map_or(i64::MAX, |at| (now - at).num_minutes());
    (age > HEARTBEAT_STALE_MINUTES).then(|| {
        report.at.map_or_else(
            || "the last wait check has no time".to_owned(),
            |at| format!("the Shipyard daemon on this host last checked waits at {at}"),
        )
    })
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
    fn store(&mut self, input: &Delivery<'_>, log: &mut Vec<Value>) {
        for (id, wait) in &mut self.waits {
            let Some(finding) = self.findings.get(id) else {
                continue;
            };
            let mut noted = wait.clone();
            noted.note(finding, input.now);
            if (noted.result, noted.settling_since) == (wait.result, wait.settling_since) {
                continue;
            }
            let stored = edit(input.dir, |registry| {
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
        self,
        input: &PassInput<'_>,
        repo: &str,
        routes: &mut Routes,
        log: &mut Vec<Value>,
    ) {
        if input.mode != Mode::Send || self.waits.is_empty() {
            return;
        }
        self.deliver_with(
            &Delivery {
                dir: input.state_dir,
                config: input.config,
                local_host: input.local_host,
                runner: input.runner,
                now: input.now,
                budget: Duration::from_secs(5),
            },
            repo,
            routes,
            log,
        );
    }

    /// Store what was observed, then send what ended.
    fn deliver_with(
        mut self,
        input: &Delivery<'_>,
        repo: &str,
        routes: &mut Routes,
        log: &mut Vec<Value>,
    ) {
        self.store(input, log);
        let deadline = Instant::now() + input.budget;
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
                    reserve(input.dir, id, true)?;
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
                if let Err(error) = reserve(input.dir, id, false) {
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

/// How one pass sends.
struct Delivery<'a> {
    dir: &'a Path,
    config: &'a RelayConfig,
    local_host: &'a str,
    runner: &'a dyn CmuxRunner,
    now: DateTime<Utc>,
    /// How long all of one repository's sends may take.
    budget: Duration,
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

/// Runs `gh` for one repository.
pub(crate) type RepoGh<'a> = &'a dyn Fn(&str, &[String]) -> Result<String, String>;

/// What a [`watch_pass`] needs.
pub(crate) struct WatchInput<'a> {
    pub(crate) dir: &'a Path,
    pub(crate) config: &'a RelayConfig,
    pub(crate) local_host: &'a str,
    pub(crate) runner: &'a dyn CmuxRunner,
    pub(crate) now: DateTime<Utc>,
    pub(crate) gh: RepoGh<'a>,
}

/// Check every open wait on this host and send what is ready.
///
/// One GraphQL read per repository that has an open wait, one REST read per
/// workflow run waited for, and none once every open wait has ended. A registered
/// wait asks for its message, so it is sent whatever `relay.mode` says;
/// `[relay] enabled = false` turns the pass off. The result is also this
/// host's heartbeat ([`unwatched`]).
pub(crate) fn watch_pass(input: &WatchInput<'_>) -> WatchReport {
    let mut report = WatchReport {
        at: Some(input.now),
        disabled: !input.config.enabled,
        ..WatchReport::default()
    };
    if input.config.enabled {
        watch_repos(input, &mut report);
    }
    if let Err(error) = crate::durable_file::replace_json(&heartbeat_path(input.dir), &report, true)
    {
        report.errors.push(format!("wait heartbeat: {error}"));
    }
    report
}

fn watch_repos(input: &WatchInput<'_>, report: &mut WatchReport) {
    let repos: BTreeSet<String> = match load(input.dir) {
        Ok(registry) => registry
            .waits
            .into_values()
            .filter(|wait| !wait.closed)
            .map(|wait| wait.repo)
            .collect(),
        Err(error) => {
            report.errors.push(format!("wait registry: {error}"));
            return;
        }
    };
    let mut routes = Routes::default();
    let paused = last_watch(input.dir).unwrap_or_default().paused;
    for repo in repos {
        let slug = config_slug(input.config, &repo);
        let mut watch = match Watch::load(input.dir, &repo) {
            Ok(watch) => watch,
            Err(error) => {
                report.errors.push(format!("wait registry: {error}"));
                continue;
            }
        };
        let pause = paused.get(&repo);
        if let Some(pause) = pause.filter(|pause| input.now < pause.until) {
            report.paused.insert(repo.clone(), pause.clone());
            report.errors.push(format!(
                "{repo}: GitHub refused the last {} reads; asked again at {}",
                pause.failures, pause.until
            ));
        } else {
            let gh = |args: &[String]| (input.gh)(&slug, args);
            let failed = watch.read(&gh, &repo, &input.config.review_gates, &mut report.errors);
            if failed {
                report
                    .paused
                    .insert(repo.clone(), Pause::after(pause, input.now));
            }
        }
        watch.deliver_with(
            &Delivery {
                dir: input.dir,
                config: input.config,
                local_host: input.local_host,
                runner: input.runner,
                now: input.now,
                budget: Duration::from_mins(1),
            },
            &slug,
            &mut routes,
            &mut report.log,
        );
    }
    match list(input.dir, None, input.now) {
        Ok(open) => report.open = open.len(),
        Err(error) => report.errors.push(format!("wait registry: {error}")),
    }
}

/// [`watch_pass`] with this machine's config, `gh` and cmux, as the daemon
/// runs it.
#[must_use]
pub fn daemon_pass(global_dir: &Path, state_dir: &Path, now: DateTime<Utc>) -> WatchReport {
    let config =
        match crate::config::LoadedConfig::load_machine_global_from_dir(global_dir.to_path_buf()) {
            Ok(config) => config,
            Err(error) => {
                return WatchReport {
                    errors: vec![format!("config: {error}")],
                    ..WatchReport::default()
                };
            }
        };
    let relay = match super::config::parse(&config.data) {
        Ok(relay) => relay,
        Err(error) => {
            return WatchReport {
                errors: vec![format!("[relay] config: {error}")],
                ..WatchReport::default()
            };
        }
    };
    let local_host =
        crate::owner_registry::resolve_host_name(relay.host_name.as_deref(), &|name| {
            std::env::var(name).ok()
        });
    let actions = crate::cloud::GitHubActions::from_loaded_config(std::env::temp_dir(), &config);
    let gh = |repo: &str, args: &[String]| {
        actions
            .clone()
            .with_repo_override(repo)
            .run_gh_with_timeout_env(args, Duration::from_mins(1), &[("GH_REPO", repo)])
            .map_err(|error| error.to_string())
    };
    let runner = super::transport::ProcessRunner {
        timeout: Duration::from_secs(40),
    };
    watch_pass(&WatchInput {
        dir: state_dir,
        config: &relay,
        local_host: &local_host,
        runner: &runner,
        now,
        gh: &gh,
    })
}

/// The repository as the relay config spells it: waits store it lower-cased.
fn config_slug(config: &RelayConfig, repo: &str) -> String {
    config
        .repo
        .keys()
        .find(|known| known.eq_ignore_ascii_case(repo))
        .cloned()
        .unwrap_or_else(|| repo.to_owned())
}

impl Watch {
    /// Read the state of every wait that has not ended, and say whether
    /// GitHub refused. GitHub fails a whole query that names one number that
    /// does not exist, so the rest is read again without such a wait, which
    /// ends when the next pass finds the same. After any other failure nothing
    /// more is asked. A workflow
    /// run is one REST read, because GraphQL cannot look one up.
    fn read(
        &mut self,
        gh: crate::owner_registry::Gh<'_>,
        repo: &str,
        gates: &BTreeSet<String>,
        errors: &mut Vec<String>,
    ) -> bool {
        if self.read_runs(gh, repo, errors) {
            return true;
        }
        let mut missing = BTreeSet::new();
        loop {
            let fields = self
                .pending()
                .filter(|(id, _)| !missing.contains(id))
                .flat_map(|(id, wait)| wait.target.fields(id, &[]))
                .collect::<BTreeSet<_>>();
            if fields.is_empty() {
                return false;
            }
            let fields = fields.into_iter().collect::<Vec<_>>().join(" ");
            let error = match super::fetch(gh, repo, &[], false, &fields) {
                Ok(read) => {
                    self.observe(&read, &BTreeMap::new(), gates);
                    return false;
                }
                Err(error) => error,
            };
            let found: Vec<(u64, Finding)> = self
                .pending()
                .filter(|(id, _)| !missing.contains(id))
                .filter_map(|(id, wait)| Some((id, wait.target.missing_in(repo, &error)?)))
                .collect();
            if found.is_empty() {
                errors.push(format!("{repo}: {error}"));
                return true;
            }
            missing.extend(found.iter().map(|(id, _)| *id));
            self.findings.extend(found);
        }
    }

    /// Read the workflow runs waited for. Says whether GitHub refused.
    fn read_runs(
        &mut self,
        gh: crate::owner_registry::Gh<'_>,
        repo: &str,
        errors: &mut Vec<String>,
    ) -> bool {
        let mut found = Vec::new();
        let mut refused = false;
        for (id, wait) in self.pending() {
            let (Target::Run(run), Some(path)) = (&wait.target, wait.target.run_path(repo)) else {
                continue;
            };
            let read = gh(&["api".to_owned(), path]).and_then(|raw| {
                serde_json::from_str::<Value>(&raw).map_err(|error| error.to_string())
            });
            match read {
                Ok(value) => {
                    found.extend(
                        conditions::run_finding(repo, *run, &value).map(|finding| (id, finding)),
                    );
                }
                Err(error) if error.contains("HTTP 404") => found.push((
                    id,
                    conditions::unknown(&format!("workflow run {repo}@{run}")),
                )),
                Err(error) => {
                    errors.push(format!("{repo} wait-{id}: {error}"));
                    refused = true;
                    break;
                }
            }
        }
        self.findings.extend(found);
        refused
    }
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
    let done = Finding::Settling(Outcome::Met, "every check passed".to_owned());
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
