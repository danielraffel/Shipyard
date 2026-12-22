use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::config::{Address, Mode};
use super::pass::PassInput;
use super::transport::{Routes, SendGuard, send_before};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PrState {
    Merged,
    Actionable,
    Closed,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Target {
    Pr(u32, PrState),
    Issue(u32),
    Release(String),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Ready,
    Impossible,
}

#[derive(Debug, Deserialize, Serialize)]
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
        let (repo, key) = reference
            .split_once(if kind == "release" { '@' } else { '#' })
            .ok_or("expected OWNER/REPO#NUMBER or OWNER/REPO@TAG")?;
        crate::gh::validate_repo_slug(repo).map_err(|error| error.to_string())?;
        let number = || {
            key.parse::<u32>()
                .ok()
                .filter(|n| (1..=2_147_483_647).contains(n))
                .ok_or_else(|| "expected a positive GitHub number".to_owned())
        };
        let target = match (kind, state) {
            ("pr", Some(state)) => Target::Pr(number()?, state),
            ("issue", Some(PrState::Closed)) => Target::Issue(number()?),
            ("release", None) if crate::owner_registry::safe_value(key) => {
                Target::Release(key.to_owned())
            }
            _ => return Err(
                "use --state with --pr, --state closed with --issue, or --release OWNER/REPO@TAG"
                    .to_owned(),
            ),
        };
        Ok(Self {
            repo: repo.to_ascii_lowercase(),
            target,
            surface,
            host: None,
            resume,
            budget_hours,
            created: Utc::now(),
            alerted: false,
            closed: false,
        })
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
    outcomes: BTreeMap<u64, Outcome>,
}

impl Watch {
    pub(super) fn load(dir: &Path, repo: &str) -> Result<Self, String> {
        Ok(Self {
            waits: load(dir)?
                .waits
                .into_iter()
                .filter(|(_, wait)| !wait.closed && wait.repo.eq_ignore_ascii_case(repo))
                .collect(),
            outcomes: BTreeMap::new(),
        })
    }

    pub(super) fn fields(&self, live: &[u64]) -> String {
        let mut fields = std::collections::BTreeSet::new();
        for (id, wait) in &self.waits {
            match &wait.target {
                Target::Pr(number, _) if live.contains(&u64::from(*number)) => {}
                Target::Pr(number, _) | Target::Issue(number) => {
                    fields.insert(format!("waitItem{number}:issueOrPullRequest(number:{number}){{__typename ... on PullRequest{{number state merged headRefOid isDraft}} ... on Issue{{number state}}}}"));
                }
                Target::Release(tag) => {
                    fields.insert(format!(
                        "waitRelease{id}:release(tagName:{}){{tagName isDraft publishedAt}}",
                        json!(tag)
                    ));
                }
            }
        }
        fields.into_iter().collect::<Vec<_>>().join(" ")
    }

    pub(super) fn observe(
        &mut self,
        read: &super::RepoRead,
        actions: &BTreeMap<u64, super::StewardAction>,
    ) {
        for (&id, wait) in &self.waits {
            if let Some(outcome) = observed(wait, id, read, actions) {
                self.outcomes.insert(id, outcome);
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
            if let Some(outcome) = self.outcomes.get(&id).copied() {
                let target = delivery_target(&wait, input.local_host);
                let text = match outcome {
                    Outcome::Ready => {
                        format!("Shipyard wait-{id} is ready. Resume: {}", wait.resume)
                    }
                    Outcome::Impossible => format!(
                        "Shipyard wait-{id} is impossible because the PR closed without merging. Replan the dependency."
                    ),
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

fn observed(
    wait: &Wait,
    id: u64,
    read: &super::RepoRead,
    actions: &BTreeMap<u64, super::StewardAction>,
) -> Option<Outcome> {
    match &wait.target {
        Target::Pr(number, wanted) => {
            let node = read
                .prs
                .get(&u64::from(*number))
                .and_then(Option::as_ref)
                .or_else(|| {
                    read.waits
                        .get(&format!("waitItem{number}"))
                        .filter(|n| n["__typename"] == "PullRequest")
                })?;
            if node["number"].as_u64()? != u64::from(*number) {
                return None;
            }
            pr_outcome(node, *wanted, actions.get(&u64::from(*number)))
        }
        Target::Issue(number) => {
            let node = read.waits.get(&format!("waitItem{number}"))?;
            (node["__typename"] == "Issue"
                && node["state"] == "CLOSED"
                && node["number"].as_u64()? == u64::from(*number))
            .then_some(Outcome::Ready)
        }
        Target::Release(tag) => {
            let node = read.waits.get(&format!("waitRelease{id}"))?;
            DateTime::parse_from_rfc3339(node["publishedAt"].as_str()?).ok()?;
            (node["tagName"].as_str()? == tag && node["isDraft"] == false).then_some(Outcome::Ready)
        }
    }
}

fn pr_outcome(
    node: &Value,
    wanted: PrState,
    action: Option<&super::StewardAction>,
) -> Option<Outcome> {
    match (node["state"].as_str()?, node["merged"].as_bool()?, wanted) {
        ("MERGED", true, _) | ("CLOSED", false, PrState::Closed | PrState::Actionable) => {
            Some(Outcome::Ready)
        }
        ("CLOSED", false, PrState::Merged) => Some(Outcome::Impossible),
        ("OPEN", false, PrState::Actionable)
            if node["isDraft"] == false
                && action.is_some_and(|a| a.2 && !a.0.is_empty() && node["headRefOid"] == a.0) =>
        {
            Some(Outcome::Ready)
        }
        _ => None,
    }
}

#[cfg(test)]
#[test]
fn pr_waits_require_matching_state_and_head() {
    let closed = json!({"number":7,"state":"CLOSED","merged":false});
    for (node, state, expected) in [
        (&closed, PrState::Merged, Some(Outcome::Impossible)),
        (&closed, PrState::Closed, Some(Outcome::Ready)),
        (&json!({"state":"CLOSED"}), PrState::Merged, None),
    ] {
        assert_eq!(pr_outcome(node, state, None), expected);
    }
    let open = json!({"state":"OPEN","merged":false,"headRefOid":"a","isDraft":false});
    for (head, actionable, expected) in [
        ("b", true, None),
        ("a", true, Some(Outcome::Ready)),
        ("a", false, None),
    ] {
        let action = (head.to_owned(), String::new(), actionable);
        assert_eq!(
            pr_outcome(&open, PrState::Actionable, Some(&action)),
            expected
        );
    }
}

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
