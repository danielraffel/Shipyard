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
use super::{FALLBACK, Registry, Wait, edit};
use crate::relay::config::{Address, RelayConfig};
use crate::relay::transport::{CmuxRunner, NO_SOCKET, REFUSED, Routes, SendGuard, send_before};

/// How long one sender holds a wait: a second reader leaves it alone, and a
/// sender that died is taken over after it.
const SEND_LEASE_SECS: i64 = 120;
/// Sends a session must refuse before its lead gets the wait. A surface cmux
/// says is gone goes to the lead at once. A send that times out after cmux took
/// the message looks refused too, so the message can arrive this many times.
pub(super) const REFUSED_ATTEMPTS: u32 = 3;
/// Checks that must fail before the lead gets a wait whose surface could not
/// be looked up (ssh down, cmux restarting, a socket that is never there): the
/// fifth is half an hour after the first.
const UNKNOWN_ATTEMPTS: u32 = 5;
/// The longest pause between two attempts.
const MAX_BACKOFF_MINUTES: i64 = 30;
/// Waits one message to the lead names; the rest go in the next.
const WAITS_PER_PAGE: usize = 8;

/// How long a pass has run. Tests fix it, so that a slow host changes nothing.
pub(crate) type Elapsed<'a> = &'a dyn Fn() -> Duration;

/// How one pass sends.
pub(super) struct Delivery<'a> {
    pub(super) dir: &'a Path,
    pub(super) config: &'a RelayConfig,
    pub(super) local_host: &'a str,
    pub(super) runner: &'a dyn CmuxRunner,
    /// When the pass began, and how long it has run.
    pub(super) now: DateTime<Utc>,
    pub(super) elapsed: Elapsed<'a>,
    /// How long all of one repository's sends may take.
    pub(super) budget: Duration,
    /// The waits this pass holds the lease of: a session that refused the
    /// message is followed by its lead under the same lease.
    pub(super) held: RefCell<BTreeSet<u64>>,
    /// Why the registry could not be read or written, if it could not.
    pub(super) broken: RefCell<Option<String>>,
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
    /// The lease could not be stored, so nothing was sent.
    Registry(String),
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
    /// The time now. A pass can take longer than a lease lasts, so a lease
    /// counted from its start could have ended already.
    pub(super) fn clock(&self) -> DateTime<Utc> {
        let secs = i64::try_from((self.elapsed)().as_secs()).unwrap_or(0);
        self.now + chrono::Duration::seconds(secs)
    }

    /// Change the registry, and remember why when that fails.
    pub(super) fn edit<T>(
        &self,
        change: impl FnOnce(&mut Registry) -> Result<T, String>,
    ) -> Result<T, String> {
        edit(self.dir, change).inspect_err(|error| {
            *self.broken.borrow_mut() = Some(error.clone());
        })
    }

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
            let Some(outcome) = wait
                .result
                .filter(|_| !wait.closed && wait.due(self.clock()))
            else {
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
            Err(SendFailure::Registry(error)) => {
                log.push(json!({"kind":"wait_registry_error","id":id,"error":error}));
                return None;
            }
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
        let settled = self.settle(&[id], error.as_deref(), |wait| {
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
                Err(SendFailure::Registry(error)) => Some(format!("wait registry: {error}")),
                Err(SendFailure::Failed(error)) => Some(error),
            }
        } else {
            Some("no lead is configured for this repository".to_owned())
        };
        let error = error.map(|error| format!("{}; lead: {error}", rows[0].error));
        let settled = self.settle(&ids, error.as_deref(), |wait| {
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
        let mut unleased = None;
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
                    self.lease(ids).map_err(|failure| {
                        unleased = Some(failure);
                        "not leased".to_owned()
                    })
                },
            },
        );
        match sent {
            Ok(_) => Ok(()),
            Err(error) => Err(unleased.unwrap_or(SendFailure::Failed(error))),
        }
    }

    /// Take waits for sending, unless one is closed or another reader holds
    /// it. A lease this pass already has is extended.
    fn lease(&self, ids: &[u64]) -> Result<(), SendFailure> {
        let now = self.clock();
        let free = self
            .edit(|registry| {
                let held = self.held.borrow();
                let free = ids.iter().all(|id| {
                    registry
                        .waits
                        .get(id)
                        .is_some_and(|wait| !wait.closed && (held.contains(id) || wait.due(now)))
                });
                for id in ids.iter().filter(|_| free) {
                    if let Some(wait) = registry.waits.get_mut(id) {
                        wait.not_before = Some(now + chrono::Duration::seconds(SEND_LEASE_SECS));
                    }
                }
                Ok(free)
            })
            .map_err(SendFailure::Registry)?;
        if !free {
            return Err(SendFailure::Taken);
        }
        self.held.borrow_mut().extend(ids);
        Ok(())
    }

    /// Release waits after a send: `done` on success, else a longer pause.
    fn settle(
        &self,
        ids: &[u64],
        error: Option<&str>,
        mut done: impl FnMut(&mut Wait),
    ) -> Result<(), String> {
        let now = self.clock();
        self.edit(|registry| {
            for id in ids {
                let Some(wait) = registry.waits.get_mut(id) else {
                    continue;
                };
                if let Some(error) = error {
                    wait.attempts = wait.attempts.saturating_add(1);
                    wait.not_before = Some(now + backoff(wait.attempts));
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
}

/// The pause after so many failed sends: 2, 4, 8, 16 and then 30 minutes.
pub(super) fn backoff(attempts: u32) -> chrono::Duration {
    chrono::Duration::minutes((1_i64 << attempts.min(5)).min(MAX_BACKOFF_MINUTES))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::config::HostRoute;
    use crate::relay::transport::CmuxResult;
    use crate::relay::waits::{PrState, load, register};

    /// Records until when the wait is leased while its message goes out.
    struct Leased<'a>(&'a Path, RefCell<Option<DateTime<Utc>>>);

    impl CmuxRunner for Leased<'_> {
        fn run(
            &self,
            _route: &HostRoute,
            args: &[String],
            _stdin: Option<&str>,
            _deadline: Option<Instant>,
        ) -> CmuxResult {
            if args.contains(&"message".to_owned()) {
                *self.1.borrow_mut() = load(self.0).expect("registry").waits[&1].not_before;
            }
            CmuxResult {
                ok: true,
                deadline_before_launch: false,
                failed_before_launch: false,
                output: String::new(),
            }
        }
    }

    /// A pass that began three minutes ago still takes a lease in the future.
    #[test]
    fn a_lease_counts_from_the_send_not_from_the_start_of_the_pass() {
        let dir = tempfile::tempdir().expect("temp");
        let mut wait = Wait::new(
            "o/r#7",
            "pr",
            Some(PrState::Merged),
            "S1".to_owned(),
            "Go on".to_owned(),
            4,
        )
        .expect("wait");
        wait.result = Some(Outcome::Met);
        register(dir.path(), wait).expect("registered");
        let runner = Leased(dir.path(), RefCell::default());
        let now = Utc::now();
        let delivery = Delivery {
            dir: dir.path(),
            config: &RelayConfig::default(),
            local_host: "m3",
            runner: &runner,
            now,
            elapsed: &|| Duration::from_mins(3),
            budget: Duration::from_mins(1),
            held: RefCell::default(),
            broken: RefCell::default(),
        };
        let waits = load(dir.path()).expect("registry").waits;
        delivery.run("o/r", &waits, &mut Routes::default(), &mut Vec::new());
        let until = runner.1.borrow().expect("leased");
        assert!(until >= now + chrono::Duration::minutes(5), "{until}");
    }
}
