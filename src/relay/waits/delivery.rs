//! Sending a wait's result to the session that waits, and to its lead when
//! that session is gone or keeps refusing. The lead gets one message for all
//! of a session's waits.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::conditions::Outcome;
use super::{FALLBACK, Wait, edit};
use crate::relay::config::{Address, RelayConfig};
use crate::relay::transport::{CmuxRunner, NO_SOCKET, REFUSED, Routes, SendGuard, send_before};

/// How long one sender holds a wait: a second reader leaves it alone, and a
/// sender that died is taken over after it.
const SEND_LEASE_SECS: i64 = 120;
/// Sends a session must refuse before its lead gets the wait. A surface cmux
/// says is gone goes to the lead at once.
const REFUSED_ATTEMPTS: u32 = 3;
/// Checks that must fail before the lead gets a wait whose surface could not
/// be looked up (ssh down, cmux restarting, a socket that is never there): the
/// fifth is half an hour after the first.
const UNKNOWN_ATTEMPTS: u32 = 5;
/// The longest pause between two attempts.
const MAX_BACKOFF_MINUTES: i64 = 30;
/// Waits one message to the lead names; the rest go in the next.
const WAITS_PER_PAGE: usize = 8;

/// How one pass sends.
pub(super) struct Delivery<'a> {
    pub(super) dir: &'a Path,
    pub(super) config: &'a RelayConfig,
    pub(super) local_host: &'a str,
    pub(super) runner: &'a dyn CmuxRunner,
    pub(super) now: DateTime<Utc>,
    /// How long all of one repository's sends may take.
    pub(super) budget: Duration,
    /// The waits this pass holds the lease of: a session that refused the
    /// message is followed by its lead under the same lease.
    pub(super) held: RefCell<BTreeSet<u64>>,
}

/// A wait the lead has to hear about.
struct Stranded {
    id: u64,
    text: String,
    /// The failed send that stranded it.
    error: String,
}

enum SendFailure {
    /// Another reader is sending it, or it is already closed.
    Taken,
    Failed(String),
}

pub(super) fn owner_address(wait: &Wait, local_host: &str) -> Address {
    Address {
        host: wait.host.as_deref().unwrap_or(local_host).to_owned(),
        surface: wait.surface.clone(),
        socket: wait.socket.clone(),
    }
}

impl Delivery<'_> {
    /// Send every ended wait that is due: the session first, then one message
    /// per stranded session to its lead. A wait left out for lack of time is
    /// sent by the next pass.
    pub(super) fn run(
        &self,
        repo: &str,
        waits: &BTreeMap<u64, Wait>,
        routes: &mut Routes,
        log: &mut Vec<Value>,
    ) {
        let deadline = Instant::now() + self.budget;
        let mut stranded: BTreeMap<(Address, Option<Address>), Vec<Stranded>> = BTreeMap::new();
        for (&id, wait) in waits {
            if Instant::now() >= deadline {
                break;
            }
            let Some(outcome) = wait.result.filter(|_| !wait.closed && wait.due(self.now)) else {
                continue;
            };
            let owner = owner_address(wait, self.local_host);
            let row = self.tell_owner(repo, id, wait, outcome, &owner, deadline, routes, log);
            if let Some(row) = row {
                let lead = self.config.fallbacks(repo).lead;
                stranded.entry((owner, lead)).or_default().push(row);
            }
        }
        for ((owner, lead), rows) in stranded {
            for rows in rows.chunks(WAITS_PER_PAGE) {
                log.push(self.tell_lead(repo, &owner, lead.as_ref(), rows, deadline, routes));
            }
        }
    }

    /// Tell the waiting session. Returns the wait when its lead has to hear
    /// it instead.
    #[allow(clippy::too_many_arguments)]
    fn tell_owner(
        &self,
        repo: &str,
        id: u64,
        wait: &Wait,
        outcome: Outcome,
        owner: &Address,
        deadline: Instant,
        routes: &mut Routes,
        log: &mut Vec<Value>,
    ) -> Option<Stranded> {
        let news = news(id, repo, wait, outcome);
        let error = match self.send(&[id], owner, &news, deadline, routes) {
            Ok(()) => None,
            Err(SendFailure::Taken) => return None,
            Err(SendFailure::Failed(error)) => Some(error),
        };
        if let Some(error) = &error
            && let Some(state) = given_up(error, wait.attempts + 1)
        {
            return Some(Stranded {
                id,
                text: format!("{state} {news}"),
                error: error.clone(),
            });
        }
        let settled = settle(self.dir, &[id], self.now, error.as_deref(), |wait| {
            wait.closed = true;
        });
        log.push(
            json!({"kind":"wait_result","id":id,"repo":repo,"outcome":outcome,
            "delivered":error.is_none(),"error":error,"registry_error":settled.err()}),
        );
        None
    }

    /// Tell a lead about one session's stranded waits, in one message.
    fn tell_lead(
        &self,
        repo: &str,
        owner: &Address,
        lead: Option<&Address>,
        rows: &[Stranded],
        deadline: Instant,
        routes: &mut Routes,
    ) -> Value {
        let ids: Vec<u64> = rows.iter().map(|row| row.id).collect();
        let session = format!("{}/{}", owner.host, owner.surface);
        let error = if let Some(lead) = lead {
            let lines: Vec<&str> = rows.iter().map(|row| row.text.as_str()).collect();
            let text = format!("Shipyard waits of {session}: {}", lines.join(" | "));
            match self.send(&ids, lead, &text, deadline, routes) {
                Ok(()) => None,
                Err(SendFailure::Taken) => Some("another reader is sending it".to_owned()),
                Err(SendFailure::Failed(error)) => Some(error),
            }
        } else {
            Some("no lead is configured for this repository".to_owned())
        };
        let error = error.map(|error| format!("{}; lead: {error}", rows[0].error));
        let settled = settle(self.dir, &ids, self.now, error.as_deref(), |wait| {
            wait.closed = true;
        });
        json!({"kind":"wait_lead_page","repo":repo,"session":session,"ids":ids,
            "delivered":error.is_none(),"error":error,"registry_error":settled.err()})
    }

    /// Send to one address, taking the waits' lease right before the message
    /// goes out. `Ok` once the message was taken.
    fn send(
        &self,
        ids: &[u64],
        address: &Address,
        text: &str,
        deadline: Instant,
        routes: &mut Routes,
    ) -> Result<(), SendFailure> {
        let mut leased = true;
        let sent = send_before(
            self.runner,
            self.config,
            self.local_host,
            address,
            text,
            routes,
            SendGuard {
                deadline: Some(deadline),
                before_send: &mut || {
                    let taken = lease(self.dir, ids, self.now, &self.held.borrow());
                    leased = taken.is_ok();
                    if leased {
                        self.held.borrow_mut().extend(ids);
                    }
                    taken
                },
            },
        );
        match sent {
            Ok(_) => Ok(()),
            Err(_) if !leased => Err(SendFailure::Taken),
            Err(error) => Err(SendFailure::Failed(error)),
        }
    }
}

/// What the lead is told about a session this failed attempt gives up on, or
/// `None` when the session is tried again. Only cmux's own answer says that a
/// session is gone; after any other failure it may still be at work.
fn given_up(error: &str, attempts: u32) -> Option<&'static str> {
    if error.contains(NO_SOCKET) {
        return Some("Its session is gone: restart that work.");
    }
    let limit = if error.contains(REFUSED) {
        REFUSED_ATTEMPTS
    } else {
        UNKNOWN_ATTEMPTS
    };
    (attempts >= limit).then_some(
        "Its session could not be told and may still be running: look at it before restarting \
         that work.",
    )
}

/// What the waiting session has to know, in one line.
fn news(id: u64, repo: &str, wait: &Wait, outcome: Outcome) -> String {
    let what = wait
        .detail
        .clone()
        .unwrap_or_else(|| wait.target.describe(repo));
    match outcome {
        Outcome::Met => format!("Shipyard wait-{id} is met: {what}. Resume: {}", wait.resume),
        Outcome::Impossible => format!(
            "Shipyard wait-{id} is impossible: {what}. Replan the dependency; the fallback was: {FALLBACK}"
        ),
        Outcome::Deadline => format!(
            "Shipyard wait-{id} reached its deadline before {}. Fallback: {FALLBACK} (It was waiting to: {})",
            wait.target.describe(repo),
            wait.resume
        ),
    }
}

/// Take waits for sending. Fails when one is closed or another reader holds
/// it. `held`: this pass took those already, and only extends them.
fn lease(dir: &Path, ids: &[u64], now: DateTime<Utc>, held: &BTreeSet<u64>) -> Result<(), String> {
    edit(dir, |registry| {
        for id in ids {
            let wait = registry.waits.get_mut(id).ok_or("wait disappeared")?;
            if wait.closed || !(held.contains(id) || wait.due(now)) {
                return Err("wait is closed or being sent".to_owned());
            }
            wait.not_before = Some(now + chrono::Duration::seconds(SEND_LEASE_SECS));
        }
        Ok(())
    })
}

/// Release waits after a send: `done` on success, else a longer pause.
fn settle(
    dir: &Path,
    ids: &[u64],
    now: DateTime<Utc>,
    error: Option<&str>,
    mut done: impl FnMut(&mut Wait),
) -> Result<(), String> {
    edit(dir, |registry| {
        for id in ids {
            let wait = registry.waits.get_mut(id).ok_or("wait disappeared")?;
            if let Some(error) = error {
                wait.attempts = wait.attempts.saturating_add(1);
                let minutes = 1_i64 << wait.attempts.min(5);
                wait.not_before =
                    Some(now + chrono::Duration::minutes(minutes.min(MAX_BACKOFF_MINUTES)));
                wait.last_error = Some(error.to_owned());
            } else {
                wait.attempts = 0;
                wait.not_before = None;
                wait.last_error = None;
                done(wait);
            }
        }
        Ok(())
    })
}
