//! Waits on something GitHub will report, and the message that restarts the
//! waiting work.
//!
//! `shipyard wait-for` records one in this host's `wait-registry-v2.json`. Two
//! readers check them: the relay, for the repositories it reads anyway, and
//! the Shipyard daemon, for every open wait on its host ([`watch_pass`]).
//!
//! A wait ends once, as met, impossible or past its deadline. The result is
//! stored before anything is sent, and the wait closes only when its session
//! or its lead took the message: a crash or an unreachable session delays the
//! message and never loses it.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::config::{Mode, RelayConfig};
use super::pass::PassInput;
use super::transport::{CmuxRunner, Routes};
use conditions::{Finding, Outcome};
pub(crate) use conditions::{PrState, Target};
use delivery::{Delivery, Elapsed};

mod broken;
mod conditions;
mod delivery;
pub(crate) mod old_relay;
pub(crate) mod registry_file;

/// What a session does when its deadline passes first.
const FALLBACK: &str = "recheck the condition and report to the lead";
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
    /// The deadline, in hours after `created`.
    budget_hours: u32,
    pub(crate) created: DateTime<Utc>,
    /// Written for older binaries, which page an overdue wait by it.
    alerted: bool,
    closed: bool,
    /// The cmux socket of the session that registered it, when it had one.
    #[serde(default)]
    socket: Option<String>,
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
    /// Failed sends since it ended.
    #[serde(default)]
    attempts: u32,
    /// No sender may try before this: a lease while one is sending, a backoff
    /// after a failure.
    #[serde(default)]
    not_before: Option<DateTime<Utc>>,
    #[serde(default)]
    last_error: Option<String>,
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
            socket: None,
            result: None,
            detail: None,
            ended_at: None,
            settling_since: None,
            attempts: 0,
            not_before: None,
            last_error: None,
        })
    }

    /// Address the session: its fleet host (this one by default) and the cmux
    /// socket it runs under.
    pub(crate) fn at(mut self, host: Option<String>, socket: Option<String>) -> Self {
        // A socket path is only meaningful on the host that recorded it.
        self.socket = socket.filter(|_| host.is_none());
        self.host = host;
        self
    }

    /// Whether only the relay can tell that it is met: nothing else reads the
    /// steward's verdict on an open pull request.
    pub(crate) fn needs_relay(&self) -> bool {
        matches!(self.target, Target::Pr(_, PrState::Actionable))
    }

    pub(crate) fn deadline(&self) -> DateTime<Utc> {
        self.created + chrono::Duration::hours(i64::from(self.budget_hours))
    }

    /// Whether a sender may try it now.
    fn due(&self, now: DateTime<Utc>) -> bool {
        self.not_before.is_none_or(|at| at <= now)
    }

    /// Store what a read found. The first result stays; without one, a passed
    /// deadline is the result.
    fn note(&mut self, finding: Option<&Finding>, now: DateTime<Utc>) {
        if self.result.is_some() || self.closed {
            return;
        }
        match finding {
            Some(Finding::Ended(outcome, detail)) => {
                self.result = Some(*outcome);
                self.detail = Some(detail.clone());
                self.ended_at = Some(now);
            }
            Some(Finding::Settling(outcome, detail)) => {
                let since = *self.settling_since.get_or_insert(now);
                if now - since >= chrono::Duration::seconds(SETTLE_SECS) {
                    self.result = Some(*outcome);
                    self.detail = Some(detail.clone());
                    self.ended_at = Some(now);
                }
            }
            Some(Finding::Open) => self.settling_since = None,
            None => {}
        }
        if self.result.is_none() && now >= self.deadline() {
            self.result = Some(Outcome::Deadline);
            self.ended_at = Some(now);
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Registry {
    next: u64,
    waits: BTreeMap<u64, Wait>,
    agents: BTreeMap<String, super::sentinel::Agent>,
}

fn load(dir: &Path) -> Result<Registry, String> {
    registry_file::read(dir)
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
    registry_file::move_old(dir)?;
    let mut registry = load(dir)?;
    let output = change(&mut registry)?;
    registry_file::write(dir, &registry)?;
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
    pub(crate) deadline: DateTime<Utc>,
    /// How it ended, once it has.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) result: Option<Outcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
    pub(crate) attempts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_error: Option<String>,
}

/// What the last [`watch_pass`] on this host did.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct WatchReport {
    /// When it ran.
    pub at: Option<DateTime<Utc>>,
    /// `[relay] enabled = false`: nothing is checked.
    pub disabled: bool,
    /// An older relay runs on this host: nothing is checked.
    pub old_relay: Option<String>,
    /// Waits open after the pass.
    pub open: usize,
    /// Ended waits whose message nobody took.
    pub undelivered: Vec<String>,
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
    if report.old_relay.is_some() {
        return report.old_relay;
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
            deadline: w.deadline(),
            repo: w.repo,
            target: w.target,
            surface: w.surface,
            age_minutes: (now - w.created).num_minutes().max(0),
            result: w.result,
            detail: w.detail,
            attempts: w.attempts,
            last_error: w.last_error,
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

/// The deadline of a wait the stall sentinel records.
const CHECK_WAIT_HOURS: u32 = 24;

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
            CHECK_WAIT_HOURS,
        )?;
        wait.host = surface.rsplit_once('/').map(|(host, _)| host.to_owned());
        registry.waits.insert(id, wait);
        Ok(true)
    })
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

    /// `started`: when the pass began, which is `input.now`.
    pub(super) fn deliver(
        self,
        input: &PassInput<'_>,
        started: Instant,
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
                elapsed: &|| started.elapsed(),
                budget: Duration::from_secs(5),
                held: RefCell::default(),
                broken: RefCell::default(),
            },
            repo,
            routes,
            log,
        );
    }

    /// Store what was observed and which deadlines passed, then send what
    /// ended.
    fn deliver_with(
        mut self,
        delivery: &Delivery<'_>,
        repo: &str,
        routes: &mut Routes,
        log: &mut Vec<Value>,
    ) {
        let now = delivery.clock();
        for (id, wait) in &mut self.waits {
            let finding = self.findings.get(id);
            let mut noted = wait.clone();
            noted.note(finding, now);
            if (noted.result, noted.settling_since) == (wait.result, wait.settling_since) {
                continue;
            }
            let stored = delivery.edit(|registry| {
                Ok(registry.waits.get_mut(id).map(|live| {
                    live.note(finding, now);
                    live.clone()
                }))
            });
            match stored {
                Ok(stored) => *wait = stored.unwrap_or_else(|| wait.clone()),
                // Not stored, so not sent: the next pass finds it again.
                Err(error) => log.push(json!({"kind":"wait_registry_error","error":error})),
            }
        }
        delivery.run(repo, &self.waits, routes, log);
    }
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
    pub(crate) elapsed: Elapsed<'a>,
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
        report.old_relay = old_relay::running(input.dir);
        let broken = if report.old_relay.is_some() {
            report.old_relay.clone()
        } else {
            watch_repos(input, &mut report).err()
        };
        if let Some(error) = &broken {
            report.errors.push(format!("wait registry: {error}"));
        }
        report.errors.extend(broken::follow(
            input,
            broken.as_deref(),
            report.old_relay.is_some(),
        ));
    }
    if let Err(error) = crate::durable_file::replace_json(&heartbeat_path(input.dir), &report, true)
    {
        report.errors.push(format!("wait heartbeat: {error}"));
    }
    report
}

/// Fails when the registry could not be read or written.
fn watch_repos(input: &WatchInput<'_>, report: &mut WatchReport) -> Result<(), String> {
    let mut broken = None;
    let repos: BTreeSet<String> = load(input.dir)?
        .waits
        .into_values()
        .filter(|wait| !wait.closed)
        .map(|wait| wait.repo)
        .collect();
    let mut routes = Routes::default();
    let paused = last_watch(input.dir).unwrap_or_default().paused;
    for repo in repos {
        let slug = config_slug(input.config, &repo);
        let mut watch = Watch::load(input.dir, &repo)?;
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
        let delivery = Delivery {
            dir: input.dir,
            config: input.config,
            local_host: input.local_host,
            runner: input.runner,
            now: input.now,
            elapsed: input.elapsed,
            budget: Duration::from_mins(1),
            held: RefCell::default(),
            broken: RefCell::default(),
        };
        watch.deliver_with(&delivery, &slug, &mut routes, &mut report.log);
        broken = delivery.broken.into_inner().or(broken);
    }
    let open = list(input.dir, None, input.now)?;
    report.open = open.len();
    for wait in open.into_iter().filter(|wait| wait.result.is_some()) {
        report.undelivered.push(wait.id);
    }
    broken.map_or(Ok(()), Err)
}

/// [`watch_pass`] with this machine's config, `gh` and cmux, as the daemon
/// runs it.
#[must_use]
pub fn daemon_pass(global_dir: &Path, state_dir: &Path, now: DateTime<Utc>) -> WatchReport {
    let started = Instant::now();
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
        elapsed: &|| started.elapsed(),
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
    wait.note(Some(&done), at(0));
    wait.note(Some(&Finding::Open), at(30));
    wait.note(Some(&done), at(40));
    wait.note(Some(&done), at(99));
    assert_eq!(wait.result, None, "a new check started meanwhile");
    wait.note(Some(&done), at(100));
    assert_eq!(wait.result, Some(Outcome::Met));
    // The first result stays.
    wait.note(
        Some(&Finding::Ended(Outcome::Impossible, "closed".to_owned())),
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

#[cfg(test)]
#[test]
fn recorded_wait_delivery_targets_the_recorded_host() {
    let mut wait = Wait::new(
        "Generous-Corp/pulp#2526",
        "pr",
        Some(PrState::Actionable),
        "S1".to_owned(),
        "Resume when checks finish.".to_owned(),
        24,
    )
    .expect("wait");
    wait.host = Some("m5".to_owned());
    let target = delivery::owner_address(&wait, "m3");
    assert_eq!(target.host, "m5");
    assert_eq!(target.surface, "S1");
}
