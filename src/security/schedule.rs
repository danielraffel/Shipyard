//! Gathering on a schedule, from the daemon.
//!
//! ```toml
//! [security.delivery]        # machine-global
//! enabled = true             # default false: nothing is read or written
//! repos = ["OWNER/REPO"]     # default: the repositories the daemon serves
//! interval_hours = 24
//! remind_days = 7           # 0 never repeats a finding already told
//! ```
//!
//! Each host that opts in gathers and saves its own result. Intervals start at
//! an offset taken from the host name, so hosts do not all read at once. A
//! source that was not fully read is read again after an hour, at most
//! [`MAX_ATTEMPTS`] times an interval.

use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};

use super::RepoReport;
use super::delivery::{self, DeliveryState, Route};
use super::saved::{self, Observation, SAVED_SCHEMA, Saved};
use crate::config::LoadedConfig;
use crate::relay::config::{Address, RelayConfig};

/// How often the daemon asks whether a gather is due.
pub const CHECK_INTERVAL_SECS: u64 = 5 * 60;
/// Gathers of one repository in one interval.
pub const MAX_ATTEMPTS: u32 = 3;
/// Default hours between gathers.
const DEFAULT_INTERVAL_HOURS: i64 = 24;

/// Default days before an open finding is mentioned again.
const DEFAULT_REMIND_DAYS: i64 = 7;

/// `[security.delivery]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryConfig {
    /// Whether this host gathers.
    pub enabled: bool,
    /// Repositories; empty means the daemon's.
    pub repos: Vec<String>,
    /// Time between gathers.
    pub interval: Duration,
    /// Time before open findings are mentioned again; zero never.
    pub remind: Duration,
}

impl DeliveryConfig {
    /// Read `[security.delivery]`; every key is optional.
    #[must_use]
    pub fn from_config(config: &LoadedConfig) -> Self {
        let hours = config
            .get("security.delivery.interval_hours")
            .and_then(toml::Value::as_integer)
            .map_or(DEFAULT_INTERVAL_HOURS, |hours| hours.clamp(1, 168));
        Self {
            enabled: config
                .get("security.delivery.enabled")
                .and_then(toml::Value::as_bool)
                .unwrap_or(false),
            repos: config
                .get("security.delivery.repos")
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned)
                .collect(),
            interval: Duration::hours(hours),
            remind: Duration::days(
                config
                    .get("security.delivery.remind_days")
                    .and_then(toml::Value::as_integer)
                    .map_or(DEFAULT_REMIND_DAYS, |days| days.clamp(0, 365)),
            ),
        }
    }
}

/// Where in the interval `host` starts.
#[must_use]
pub fn host_offset(host: &str, interval: Duration) -> i64 {
    let digest = Sha256::digest(host.as_bytes());
    let mut first = [0; 8];
    first.copy_from_slice(&digest[..8]);
    let seconds = interval.num_seconds().max(1).unsigned_abs();
    i64::try_from(u64::from_be_bytes(first) % seconds).unwrap_or_default()
}

/// The `(interval number, attempt)` to make now, if any.
#[must_use]
pub fn due(
    saved: Option<&Saved>,
    now: DateTime<Utc>,
    interval: Duration,
    offset: i64,
) -> Option<(i64, u32)> {
    let cycle = (now.timestamp() - offset).div_euclid(interval.num_seconds().max(1));
    let Some(saved) = saved.filter(|saved| saved.cycle == cycle) else {
        return Some((cycle, 1));
    };
    // No observation means the last attempt never finished.
    let retry = saved.observation.as_ref().is_none_or(|observation| {
        observation
            .sources
            .values()
            .any(|source| source.state.worth_retrying())
    });
    let waited = now - saved.last_attempt_at >= Duration::hours(1);
    (retry && waited && saved.attempts < MAX_ATTEMPTS).then_some((cycle, saved.attempts + 1))
}

/// What one daemon pass did. Broadcast to subscribers, so counts only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct GatherPass {
    /// Repositories gathered.
    pub gathered: usize,
    /// Repositories that could not be handled.
    pub failed: usize,
    /// Messages the relay took.
    pub sent: usize,
}

/// Gather every repository that is due and save what was seen.
pub fn gather_due(
    state_dir: &Path,
    config: &DeliveryConfig,
    daemon_repos: &[String],
    host: &str,
    now: DateTime<Utc>,
    gather: &mut dyn FnMut(&str) -> RepoReport,
) -> GatherPass {
    let mut pass = GatherPass::default();
    if !config.enabled {
        return pass;
    }
    let repos = if config.repos.is_empty() {
        daemon_repos
    } else {
        &config.repos
    };
    let offset = host_offset(host, config.interval);
    for repo in repos {
        // An unusable document is replaced by a fresh gather.
        let previous = saved::load(state_dir, repo).unwrap_or_else(|error| {
            eprintln!("security: saved result replaced: {error}");
            None
        });
        let Some((cycle, attempts)) = due(previous.as_ref(), now, config.interval, offset) else {
            continue;
        };
        let mut document = previous.unwrap_or_else(|| Saved {
            schema: SAVED_SCHEMA.to_owned(),
            repo: repo.clone(),
            cycle,
            attempts,
            last_attempt_at: now,
            observation: None,
            report: serde_json::Value::Null,
            delivery: DeliveryState::default(),
        });
        (document.cycle, document.attempts) = (cycle, attempts);
        document.last_attempt_at = now;
        // Counted before reading, so a crash cannot repeat an attempt at once.
        let outcome = saved::store(state_dir, &document).and_then(|()| {
            let report = gather(repo);
            let seen = Observation::of(&report, now);
            document.delivery.observe(&seen);
            document.observation = Some(seen);
            document.report = serde_json::to_value(&report).map_err(|error| error.to_string())?;
            saved::store(state_dir, &document)
        });
        match outcome {
            Ok(()) => pass.gathered += 1,
            Err(error) => {
                eprintln!("security: gather not saved: {error}");
                pass.failed += 1;
            }
        }
    }
    pass
}

/// The daemon's pass with its reads and its sends supplied: live config and
/// host state.
pub(crate) fn pass_with(
    global_dir: &Path,
    state_dir: &Path,
    daemon_repos: &[String],
    now: DateTime<Utc>,
    gather: &mut dyn FnMut(&LoadedConfig, &str) -> RepoReport,
    send: &mut Deliver<'_>,
) -> GatherPass {
    let config = match LoadedConfig::load_machine_global_from_dir(global_dir.to_path_buf()) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("security: config: {error}");
            return GatherPass {
                failed: 1,
                ..GatherPass::default()
            };
        }
    };
    let delivery = DeliveryConfig::from_config(&config);
    if !delivery.enabled {
        return GatherPass::default();
    }
    // An unreadable `[relay]` sends nothing; gathering goes on.
    let relay = crate::relay::config::parse(&config.data)
        .map_err(|error| eprintln!("security: [relay] config: {error}"))
        .ok();
    let host = crate::owner_registry::resolve_host_name(
        relay.as_ref().and_then(|relay| relay.host_name.as_deref()),
        &|name| std::env::var(name).ok(),
    );
    let mut pass = gather_due(
        state_dir,
        &delivery,
        daemon_repos,
        &host,
        now,
        &mut |repo| gather(&config, repo),
    );
    let Some(relay) = relay else {
        return pass;
    };
    let route = Route {
        relay: &relay,
        owner: is_owner(global_dir, state_dir),
        remind: delivery.remind,
    };
    let repos = if delivery.repos.is_empty() {
        daemon_repos
    } else {
        &delivery.repos
    };
    pass.sent = delivery::send_due(state_dir, repos, &route, now, &mut |lead, message| {
        send(&relay, &host, lead, message)
    });
    pass
}

/// Hand one message to the relay.
pub(crate) type Deliver<'a> =
    dyn FnMut(&RelayConfig, &str, &Address, &str) -> Result<(), String> + 'a;

/// The daemon's pass: [`pass_with`] reading GitHub and OSV and sending over
/// the relay.
#[must_use]
pub fn daemon_pass(
    global_dir: &Path,
    state_dir: &Path,
    daemon_repos: &[String],
    now: DateTime<Utc>,
) -> GatherPass {
    let options = super::gather::Options::standard(now);
    let runner = crate::relay::transport::ProcessRunner {
        timeout: std::time::Duration::from_secs(40),
    };
    pass_with(
        global_dir,
        state_dir,
        daemon_repos,
        now,
        &mut |config, repo| {
            let reader = super::transport::GhReader {
                actions: crate::cloud::GitHubActions::from_loaded_config(
                    std::env::temp_dir(),
                    config,
                )
                .with_repo_override(repo),
            };
            super::gather::repository(&reader, &super::transport::OsvHttp, repo, &options)
        },
        &mut |relay, host, lead, message| {
            let mut routes = crate::relay::transport::Routes::new();
            crate::relay::transport::send(&runner, relay, host, lead, message, &mut routes)
                .map(|_| ())
        },
    )
}

/// Whether this host is the one `[merge_queue] mutation_machine` names.
pub(crate) fn is_owner(global_dir: &Path, state_dir: &Path) -> bool {
    crate::merge_queue_control::authority_status(
        state_dir,
        Path::new("."),
        crate::identity::RuntimeMode::Shipyard,
        global_dir,
    )
    .is_ok_and(|status| status["authority_matches"].as_bool() == Some(true))
}
