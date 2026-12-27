//! What a correctly signed webhook delivery is allowed to do.
//!
//! A signature proves that GitHub produced the body. It does not prove that
//! the body is new, that it concerns a repository this daemon watches, or that
//! it still describes the pull request. So a delivery only wakes work:
//!
//! - [`Intake`] drops repositories outside the watch list and bodies already
//!   seen. The delivery ID header is not covered by the signature, so the body
//!   digest identifies a delivery as well.
//! - [`ArchiveConfirmer`] archives a ship record only after GitHub, asked now,
//!   says the pull request is merged or closed.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::evidence::canonical_repository;
use crate::ship_liveness::PrLifecycle;
use crate::ship_state::{ShipState, ShipStateStore};

/// Deliveries remembered for the life of the daemon.
const REMEMBERED_DELIVERIES: usize = 16_384;

/// Longest delivery ID worth remembering; GitHub's are 36-byte GUIDs. A longer
/// one is ignored and the body digest alone identifies the delivery.
const DELIVERY_ID_LIMIT: usize = 64;

/// Waits before asking GitHub again when it does not yet confirm the close: a
/// read can trail the webhook that announced the change.
const CONFIRM_RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(10)];

/// Whether a signed delivery may be passed on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Admission {
    /// First sight of a delivery for a watched repository.
    New,
    /// Its ID or its exact body was seen before.
    Duplicate,
    /// It names no repository, or one this daemon does not watch.
    UnwatchedRepository,
}

/// Decides which signed deliveries reach the daemon.
#[derive(Debug)]
pub(crate) struct Intake {
    watched: BTreeSet<String>,
    seen: Mutex<SeenDeliveries>,
}

impl Intake {
    /// Accept deliveries for `repos` only. An empty list accepts none.
    pub(crate) fn new(repos: &[String]) -> Self {
        Self {
            watched: repos
                .iter()
                .map(|repo| canonical_repository(repo))
                .collect(),
            seen: Mutex::new(SeenDeliveries::new(REMEMBERED_DELIVERIES)),
        }
    }

    /// Judge a delivery whose signature has already been verified. Never call
    /// this first: an unsigned body must not be parsed or remembered.
    pub(crate) fn admit(&self, delivery_id: Option<&str>, body: &[u8]) -> Admission {
        if !event_repository(body).is_some_and(|repo| self.watched.contains(&repo)) {
            return Admission::UnwatchedRepository;
        }
        let digest: [u8; 32] = Sha256::digest(body).into();
        let id = delivery_id
            .filter(|id| !id.is_empty() && id.len() <= DELIVERY_ID_LIMIT)
            .map(str::to_owned);
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.insert(id, digest) {
            Admission::New
        } else {
            Admission::Duplicate
        }
    }
}

fn event_repository(body: &[u8]) -> Option<String> {
    let event = serde_json::from_slice::<Value>(body).ok()?;
    let name = event.get("repository")?.get("full_name")?.as_str()?;
    Some(canonical_repository(name))
}

/// The newest deliveries, bounded by count.
#[derive(Debug)]
struct SeenDeliveries {
    capacity: usize,
    order: VecDeque<(Option<String>, [u8; 32])>,
    ids: HashSet<String>,
    digests: HashSet<[u8; 32]>,
}

impl SeenDeliveries {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            order: VecDeque::new(),
            ids: HashSet::new(),
            digests: HashSet::new(),
        }
    }

    /// Remember a delivery. False when its ID or body is already known.
    fn insert(&mut self, id: Option<String>, digest: [u8; 32]) -> bool {
        if self.digests.contains(&digest) || id.as_ref().is_some_and(|id| self.ids.contains(id)) {
            return false;
        }
        self.digests.insert(digest);
        if let Some(id) = &id {
            self.ids.insert(id.clone());
        }
        self.order.push_back((id, digest));
        if self.order.len() > self.capacity
            && let Some((id, digest)) = self.order.pop_front()
        {
            self.digests.remove(&digest);
            if let Some(id) = id {
                self.ids.remove(&id);
            }
        }
        true
    }
}

/// A ship record whose pull request a delivery says is finished.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ArchiveRequest {
    repo: String,
    pr: u64,
    /// Head the record had when the delivery arrived.
    head_sha: String,
}

/// Archives ship records of finished pull requests, on GitHub's word rather
/// than the delivery's. The reads run on one worker thread, so neither the
/// daemon loop nor the webhook listener waits for GitHub.
pub(crate) struct ArchiveConfirmer {
    ship_dir: PathBuf,
    requests: mpsc::Sender<ArchiveRequest>,
    answers: mpsc::Receiver<(ArchiveRequest, PrLifecycle)>,
    /// Pull requests being confirmed; it bounds the queue to one entry each.
    pending: BTreeSet<(String, u64)>,
}

impl ArchiveConfirmer {
    /// Confirm through `lifecycle_of`, which reads the pull request's current
    /// state from GitHub.
    pub(crate) fn spawn(
        ship_dir: PathBuf,
        lifecycle_of: impl FnMut(&str, u64) -> PrLifecycle + Send + 'static,
    ) -> Self {
        Self::spawn_with_sleep(ship_dir, lifecycle_of, thread::sleep)
    }

    fn spawn_with_sleep(
        ship_dir: PathBuf,
        mut lifecycle_of: impl FnMut(&str, u64) -> PrLifecycle + Send + 'static,
        mut sleep: impl FnMut(Duration) + Send + 'static,
    ) -> Self {
        let (requests, request_rx) = mpsc::channel::<ArchiveRequest>();
        let (answer_tx, answers) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(request) = request_rx.recv() {
                let mut lifecycle = lifecycle_of(&request.repo, request.pr);
                for delay in CONFIRM_RETRY_DELAYS {
                    if is_finished(lifecycle) {
                        break;
                    }
                    sleep(delay);
                    lifecycle = lifecycle_of(&request.repo, request.pr);
                }
                if answer_tx.send((request, lifecycle)).is_err() {
                    break;
                }
            }
        });
        Self {
            ship_dir,
            requests,
            answers,
            pending: BTreeSet::new(),
        }
    }

    /// Ask GitHub about the pull request in `event` when the event says it is
    /// finished and this host holds a record for it. Changes nothing itself.
    pub(crate) fn observe(&mut self, event: &Value) {
        let Some((repo, pr)) = finished_pull_request(event) else {
            return;
        };
        let key = (canonical_repository(&repo), pr);
        if self.pending.contains(&key) {
            return;
        }
        let Some(record) = ShipStateStore::new(self.ship_dir.clone())
            .ok()
            .and_then(|store| store.get_scoped(&repo, pr))
        else {
            return;
        };
        let request = ArchiveRequest {
            repo,
            pr,
            head_sha: record.head_sha,
        };
        if self.requests.send(request).is_ok() {
            self.pending.insert(key);
        }
    }

    /// Archive the records GitHub has confirmed since the last call, and
    /// return one `state-archived` event for each.
    pub(crate) fn drain(
        &mut self,
        previous_states: &mut BTreeMap<(String, u64), ShipState>,
    ) -> Vec<Value> {
        let mut events = Vec::new();
        while let Ok((request, lifecycle)) = self.answers.try_recv() {
            let key = (canonical_repository(&request.repo), request.pr);
            self.pending.remove(&key);
            if is_finished(lifecycle)
                && let Some(event) = archive_record(&self.ship_dir, &request, lifecycle)
            {
                previous_states.remove(&key);
                events.push(event);
            }
        }
        events
    }
}

fn is_finished(lifecycle: PrLifecycle) -> bool {
    matches!(lifecycle, PrLifecycle::Merged | PrLifecycle::Closed)
}

/// The pull request a `pull_request` event describes as merged or closed.
fn finished_pull_request(event: &Value) -> Option<(String, u64)> {
    if event.get("kind").and_then(Value::as_str) != Some("pull_request") {
        return None;
    }
    let payload = event.get("payload")?;
    let text = |field: &str| {
        payload
            .get(field)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    let finished = text("action") == "closed"
        || text("state") == "closed"
        || payload.get("merged").and_then(Value::as_bool) == Some(true)
        || !text("closed_at").trim().is_empty();
    let pr = payload.get("number").and_then(Value::as_u64)?;
    let repo = text("repo");
    (finished && !repo.is_empty()).then(|| (repo.to_owned(), pr))
}

/// Move the record to the archive, unless a new ship replaced its head while
/// GitHub was being asked.
fn archive_record(
    ship_dir: &Path,
    request: &ArchiveRequest,
    lifecycle: PrLifecycle,
) -> Option<Value> {
    let ArchiveRequest { repo, pr, head_sha } = request;
    let store = ShipStateStore::new(ship_dir.to_path_buf()).ok()?;
    let lock = store.lock_pr_scoped(repo, *pr).ok()?;
    let current = store.get_locked_scoped(repo, *pr, &lock)?;
    if current.head_sha != *head_sha {
        return None;
    }
    store
        .archive_scoped_locked(repo, *pr, &lock)
        .ok()
        .flatten()?;
    let outcome = lifecycle.as_str();
    Some(serde_json::json!({
        "kind": "state-archived",
        "payload": {
            "pr": pr,
            "repo": repo,
            "source": "pull_request.closed",
            "message": format!("PR #{pr} {outcome}; archived local ship state."),
        }
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use super::*;

    fn body(repo: &str, marker: u32) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "repository": {"full_name": repo},
            "marker": marker,
        }))
        .expect("body")
    }

    fn intake(repos: &[&str]) -> Intake {
        Intake::new(
            &repos
                .iter()
                .map(|&repo| repo.to_owned())
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn a_replayed_body_is_a_duplicate_under_any_delivery_id() {
        let intake = intake(&["owner/repo"]);
        let body = body("owner/repo", 1);
        assert_eq!(intake.admit(Some("guid-1"), &body), Admission::New);
        assert_eq!(intake.admit(Some("guid-1"), &body), Admission::Duplicate);
        assert_eq!(intake.admit(Some("guid-2"), &body), Admission::Duplicate);
        assert_eq!(intake.admit(None, &body), Admission::Duplicate);
        assert_eq!(intake.admit(Some(""), &body), Admission::Duplicate);
    }

    #[test]
    fn a_repeated_delivery_id_is_a_duplicate_and_new_bodies_need_none() {
        let intake = intake(&["owner/repo"]);
        assert_eq!(
            intake.admit(Some("guid"), &body("owner/repo", 1)),
            Admission::New
        );
        assert_eq!(
            intake.admit(Some("guid"), &body("owner/repo", 2)),
            Admission::Duplicate
        );
        assert_eq!(intake.admit(None, &body("owner/repo", 3)), Admission::New);
        assert_eq!(intake.admit(None, &body("owner/repo", 4)), Admission::New);
    }

    #[test]
    fn only_watched_repositories_are_admitted_whatever_their_case() {
        let watching = intake(&["owner/repo"]);
        assert_eq!(
            watching.admit(Some("a"), &body("Owner/Repo", 1)),
            Admission::New
        );
        for foreign in [body("other/repo", 1), b"{}".to_vec(), b"not json".to_vec()] {
            assert_eq!(
                watching.admit(Some("b"), &foreign),
                Admission::UnwatchedRepository
            );
        }
        // A refused delivery is not remembered, so it cannot use up an ID.
        assert_eq!(
            watching.admit(Some("b"), &body("owner/repo", 2)),
            Admission::New
        );
        assert_eq!(
            intake(&[]).admit(Some("c"), &body("owner/repo", 1)),
            Admission::UnwatchedRepository
        );
    }

    #[test]
    fn the_memory_of_deliveries_is_bounded_and_drops_the_oldest() {
        let mut seen = SeenDeliveries::new(2);
        assert!(seen.insert(Some("1".to_owned()), [1; 32]));
        assert!(seen.insert(Some("2".to_owned()), [2; 32]));
        assert!(seen.insert(None, [3; 32]));
        assert_eq!((seen.order.len(), seen.digests.len()), (2, 2));
        assert_eq!(seen.ids.len(), 1);
        assert!(!seen.insert(None, [2; 32]));
        assert!(seen.insert(Some("1".to_owned()), [1; 32]));
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        store: ShipStateStore,
        confirmer: ArchiveConfirmer,
        reads: Arc<Mutex<Vec<(String, u64)>>>,
        previous: BTreeMap<(String, u64), ShipState>,
    }

    /// A record for owner/repo#151, and a GitHub that gives `answers` in
    /// order, repeating the last one.
    fn fixture(answers: Vec<PrLifecycle>) -> Fixture {
        let temp = tempfile::tempdir().expect("tempdir");
        let ship_dir = temp.path().join("ship");
        let store = ShipStateStore::new(ship_dir.clone()).expect("store");
        let state = record("a");
        store.save(&state).expect("save");
        let reads = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&reads);
        let confirmer = ArchiveConfirmer::spawn_with_sleep(
            ship_dir,
            move |repo, pr| {
                let mut log = log.lock().expect("reads");
                log.push((repo.to_owned(), pr));
                answers[(log.len() - 1).min(answers.len() - 1)]
            },
            |_| {},
        );
        Fixture {
            _temp: temp,
            store,
            confirmer,
            reads,
            previous: BTreeMap::from([(("owner/repo".to_owned(), 151), state)]),
        }
    }

    fn record(head: &str) -> ShipState {
        ShipState::new(
            151,
            "owner/repo",
            "feature/x",
            "main",
            head.repeat(40),
            "p1",
        )
    }

    fn closed_event(repo: &str) -> Value {
        serde_json::json!({
            "kind": "pull_request",
            "payload": {
                "action": "closed", "number": 151, "repo": repo, "state": "closed",
                "merged": true, "closed_at": "2026-05-06T12:00:00Z",
            }
        })
    }

    impl Fixture {
        /// Drain until the confirmation in flight has been answered.
        fn settle(&mut self) -> Vec<Value> {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut events = Vec::new();
            while !self.confirmer.pending.is_empty() {
                assert!(Instant::now() < deadline, "the confirmation never came");
                events.extend(self.confirmer.drain(&mut self.previous));
                thread::sleep(Duration::from_millis(5));
            }
            events
        }

        fn assert_kept(&self) {
            assert!(self.store.get_scoped("owner/repo", 151).is_some());
            assert!(self.store.list_archived().is_empty());
            assert!(self.previous.contains_key(&("owner/repo".to_owned(), 151)));
        }

        fn read_count(&self) -> usize {
            self.reads.lock().expect("reads").len()
        }
    }

    #[test]
    fn a_close_github_confirms_archives_the_record() {
        let mut fixture = fixture(vec![PrLifecycle::Merged]);
        fixture.confirmer.observe(&closed_event("Owner/Repo"));
        let events = fixture.settle();
        assert!(fixture.store.get_scoped("owner/repo", 151).is_none());
        assert_eq!(fixture.store.list_archived().len(), 1);
        assert!(fixture.previous.is_empty());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["kind"], "state-archived");
        assert_eq!(events[0]["payload"]["pr"], 151);
        assert_eq!(events[0]["payload"]["source"], "pull_request.closed");
        assert_eq!(
            events[0]["payload"]["message"],
            "PR #151 merged; archived local ship state."
        );
    }

    #[test]
    fn a_late_close_of_a_reopened_pull_request_keeps_the_record() {
        let mut fixture = fixture(vec![PrLifecycle::Open]);
        fixture.confirmer.observe(&closed_event("owner/repo"));
        assert!(fixture.settle().is_empty());
        fixture.assert_kept();
        assert_eq!(fixture.read_count(), 1 + CONFIRM_RETRY_DELAYS.len());
    }

    #[test]
    fn an_unreadable_pull_request_keeps_the_record() {
        let mut fixture = fixture(vec![PrLifecycle::Unknown]);
        fixture.confirmer.observe(&closed_event("owner/repo"));
        assert!(fixture.settle().is_empty());
        fixture.assert_kept();
    }

    #[test]
    fn a_read_that_trails_the_close_is_asked_again() {
        let mut fixture = fixture(vec![PrLifecycle::Open, PrLifecycle::Closed]);
        fixture.confirmer.observe(&closed_event("owner/repo"));
        assert_eq!(fixture.settle().len(), 1);
        assert_eq!(fixture.read_count(), 2);
        assert_eq!(fixture.store.list_archived().len(), 1);
    }

    #[test]
    fn a_record_with_a_new_head_since_the_event_is_kept() {
        let mut fixture = fixture(vec![PrLifecycle::Closed]);
        fixture.confirmer.observe(&closed_event("owner/repo"));
        fixture.store.save(&record("b")).expect("new ship");
        assert!(fixture.settle().is_empty());
        fixture.assert_kept();
    }

    #[test]
    fn github_is_asked_only_about_a_finished_pull_request_with_a_record() {
        let mut fixture = fixture(vec![PrLifecycle::Closed]);
        let mut open = closed_event("owner/repo");
        open["payload"] = serde_json::json!({
            "action": "synchronize", "number": 151, "repo": "owner/repo", "state": "open",
            "merged": false,
        });
        let mut check = closed_event("owner/repo");
        check["kind"] = "check_run".into();
        for event in [open, check, closed_event("other/repo")] {
            fixture.confirmer.observe(&event);
            assert!(fixture.confirmer.pending.is_empty(), "{event}");
        }
        assert_eq!(fixture.read_count(), 0);
        fixture.assert_kept();
    }
}
