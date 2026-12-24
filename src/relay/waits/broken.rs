//! The alarm for a wait registry that cannot be read or written: no wait on
//! this host can wake anybody then. What it knows is kept in memory, because
//! the disk is what failed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use chrono::{DateTime, Duration, Utc};

use super::WatchInput;
use crate::relay::config::Address;
use crate::relay::transport::{Routes, SendGuard, send_before};

/// How long it must last before the leads hear of it.
const PATIENCE: Duration = Duration::minutes(10);
const SEND_TIME: std::time::Duration = std::time::Duration::from_mins(1);

#[derive(Clone)]
struct Episode {
    since: DateTime<Utc>,
    told: BTreeSet<Address>,
}

/// By state directory. A daemon restart starts an episode again.
static EPISODES: Mutex<BTreeMap<PathBuf, Episode>> = Mutex::new(BTreeMap::new());

/// Follow the registry's state after a pass, and tell every lead on this host
/// once when it stays broken. Returns the sends that failed; the next pass
/// repeats those.
pub(super) fn follow(input: &WatchInput<'_>, error: Option<&str>) -> Vec<String> {
    let episodes = || EPISODES.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(error) = error else {
        episodes().remove(input.dir);
        return Vec::new();
    };
    let mut episode = episodes()
        .entry(input.dir.to_owned())
        .or_insert_with(|| Episode {
            since: input.now,
            told: BTreeSet::new(),
        })
        .clone();
    if input.now - episode.since <= PATIENCE {
        return Vec::new();
    }
    let text = format!(
        "Shipyard cannot use the wait registry on {} since {} ({}): no `shipyard wait-for` on that \
         host can wake anybody. Next action: check the free space and wait-registry.json in {}",
        input.local_host,
        episode.since.format("%Y-%m-%dT%H:%MZ"),
        crate::relay::quotable(error).unwrap_or("`shipyard waits` there says why"),
        input.dir.display(),
    );
    let leads: BTreeSet<Address> = input
        .config
        .repo
        .values()
        .filter_map(|repo| repo.lead.clone())
        .collect();
    let mut failed = Vec::new();
    let mut routes = Routes::default();
    for lead in leads.difference(&episode.told.clone()) {
        let sent = send_before(
            input.runner,
            input.config,
            input.local_host,
            lead,
            &text,
            &mut routes,
            SendGuard {
                deadline: Some(Instant::now() + SEND_TIME),
                before_send: &mut || Ok(()),
            },
        );
        match sent {
            Ok(_) => {
                episode.told.insert(lead.clone());
            }
            Err(error) => failed.push(format!("wait registry alarm: {error}")),
        }
    }
    episodes().insert(input.dir.to_owned(), episode);
    failed
}
