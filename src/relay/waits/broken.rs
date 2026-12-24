//! The alarm for a wait registry that cannot be read or written: no wait on
//! this host can wake anybody then. What it knows is kept in memory, because
//! the disk is what failed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use chrono::{DateTime, Duration, Utc};

use super::WatchInput;
use super::delivery::{REFUSED_ATTEMPTS, backoff};
use crate::relay::config::Address;
use crate::relay::transport::{REFUSED, Routes, SendGuard, send_before};

/// How long it must last before the leads hear of it.
const PATIENCE: Duration = Duration::minutes(10);
const SEND_TIME: std::time::Duration = std::time::Duration::from_mins(1);

#[derive(Clone)]
struct Episode {
    since: DateTime<Utc>,
    leads: BTreeMap<Address, Telling>,
}

/// How far telling one lead has come.
#[derive(Clone, Default)]
struct Telling {
    attempts: u32,
    /// Sends that may have arrived although they failed.
    refused: u32,
    /// `None`: at once.
    next: Option<DateTime<Utc>>,
    done: bool,
}

/// By state directory. A daemon restart starts an episode again.
static EPISODES: Mutex<BTreeMap<PathBuf, Episode>> = Mutex::new(BTreeMap::new());

/// Follow the registry's state after a pass, and tell every lead on this host
/// once when it stays broken. Returns the sends that failed. They are repeated
/// with the pauses of a wait, and like a wait a lead that refuses three times
/// is left alone, because the message may have arrived.
pub(super) fn follow(input: &WatchInput<'_>, error: Option<&str>) -> Vec<String> {
    let episodes = || EPISODES.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(error) = error else {
        episodes().remove(input.dir);
        return Vec::new();
    };
    let known = episodes().get(input.dir).cloned();
    let mut episode = known.unwrap_or_else(|| {
        // The heartbeat is next to the registry, so it may not be written.
        let _ = crate::writer_domain_lease::write_stderr(format_args!(
            "shipyard daemon: wait registry in {}: {error}\n",
            input.dir.display()
        ));
        let episode = Episode {
            since: input.now,
            leads: BTreeMap::new(),
        };
        episodes().insert(input.dir.to_owned(), episode.clone());
        episode
    });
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
    for lead in &leads {
        let telling = episode.leads.entry(lead.clone()).or_default();
        if telling.done || telling.next.is_some_and(|at| input.now < at) {
            continue;
        }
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
            Ok(_) => telling.done = true,
            Err(error) => {
                telling.attempts += 1;
                telling.refused += u32::from(error.contains(REFUSED));
                telling.done = telling.refused >= REFUSED_ATTEMPTS;
                telling.next = Some(input.now + backoff(telling.attempts));
                failed.push(format!("wait registry alarm: {error}"));
            }
        }
    }
    episodes().insert(input.dir.to_owned(), episode);
    failed
}
