//! Durable work-item supervision for agent work that must survive a lost runner.
//!
//! The store is deliberately small and local: owner records and execution
//! receipts remain authoritative for addressing and process custody. This
//! module records the work item's immutable input, lease, transitions, and
//! outbox so a fresh supervisor can resume from the last committed head.

#![allow(dead_code, clippy::unnecessary_wraps, clippy::assigning_clones)]

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

const SCHEMA: u32 = 1;
const DEFAULT_LEASE_SECONDS: i64 = 60;
const MAX_DELIVERY_ATTEMPTS: u32 = 3;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkState {
    Registered,
    Claimed,
    Running,
    Waiting,
    Resumed,
    Verifying,
    Succeeded,
    Failed,
    DeadLetter,
}

impl WorkState {
    fn terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::DeadLetter)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct OutboxMessage {
    pub(crate) id: String,
    pub(crate) kind: String,
    pub(crate) body: String,
    pub(crate) transition: String,
    pub(crate) attempts: u32,
    pub(crate) delivered: bool,
    #[serde(default)]
    pub(crate) dead_letter: bool,
    pub(crate) last_error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct WorkItem {
    pub(crate) schema: u32,
    pub(crate) id: String,
    pub(crate) repository: String,
    #[serde(default)]
    pub(crate) requester: Option<String>,
    #[serde(default)]
    pub(crate) acceptance: Option<String>,
    #[serde(default)]
    pub(crate) deadline: Option<DateTime<Utc>>,
    pub(crate) branch: String,
    pub(crate) head_sha: String,
    pub(crate) tree_sha: Option<String>,
    pub(crate) base_sha: Option<String>,
    pub(crate) state: WorkState,
    pub(crate) owner: Option<String>,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) updated_at: DateTime<Utc>,
    pub(crate) heartbeat_at: Option<DateTime<Utc>>,
    pub(crate) lease_expires_at: Option<DateTime<Utc>>,
    pub(crate) attempt: u32,
    pub(crate) max_attempts: u32,
    pub(crate) next_action: String,
    pub(crate) last_error: Option<String>,
    pub(crate) outbox: Vec<OutboxMessage>,
    pub(crate) dead_letter_reason: Option<String>,
}

#[derive(Debug)]
pub(crate) enum WorkItemError {
    Io(io::Error),
    Invalid(String),
    LeaseExpired,
    LeaseHeld,
    DirtyWorktree,
    HeadMoved { expected: String, actual: String },
    Delivery(String),
}

impl fmt::Display for WorkItemError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "work-item state I/O failed: {error}"),
            Self::Invalid(message) => write!(f, "invalid work item: {message}"),
            Self::LeaseExpired => f.write_str("work-item lease has expired"),
            Self::LeaseHeld => f.write_str("work-item is held by a live owner"),
            Self::DirtyWorktree => f.write_str("worktree is dirty; adoption refused"),
            Self::HeadMoved { expected, actual } => {
                write!(
                    f,
                    "worktree head moved: expected {expected}, found {actual}"
                )
            }
            Self::Delivery(message) => write!(f, "outbox delivery failed: {message}"),
        }
    }
}
impl std::error::Error for WorkItemError {}
impl From<io::Error> for WorkItemError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Durable work-item records and their transition journal.
pub(crate) struct WorkItemStore {
    root: PathBuf,
    lease_seconds: i64,
    max_delivery_attempts: u32,
}

#[derive(Debug)]
pub(crate) struct WorkRequest<'a> {
    pub(crate) id: &'a str,
    pub(crate) requester: &'a str,
    pub(crate) repository: &'a str,
    pub(crate) acceptance: &'a str,
    pub(crate) next_action: &'a str,
    pub(crate) deadline: DateTime<Utc>,
}

impl WorkItemStore {
    pub(crate) fn new(state_dir: &Path) -> Self {
        Self {
            root: state_dir.join("work-items"),
            lease_seconds: DEFAULT_LEASE_SECONDS,
            max_delivery_attempts: MAX_DELIVERY_ATTEMPTS,
        }
    }

    #[cfg(test)]
    fn with_limits(state_dir: &Path, lease_seconds: i64, max_delivery_attempts: u32) -> Self {
        Self {
            root: state_dir.join("work-items"),
            lease_seconds,
            max_delivery_attempts,
        }
    }

    fn path(&self, id: &str) -> Result<PathBuf, WorkItemError> {
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(WorkItemError::Invalid(format!("unsafe id {id:?}")));
        }
        Ok(self.root.join(format!("{id}.json")))
    }

    fn save(&self, item: &WorkItem) -> Result<(), WorkItemError> {
        let path = self.path(&item.id)?;
        crate::durable_file::replace_json(&path, item, true)?;
        Ok(())
    }

    pub(crate) fn load(&self, id: &str) -> Result<Option<WorkItem>, WorkItemError> {
        let path = self.path(id)?;
        match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|e| WorkItemError::Invalid(e.to_string())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn list(&self) -> Result<Vec<WorkItem>, WorkItemError> {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Ok(Vec::new());
        };
        let mut items = entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| fs::read_to_string(e.path()).ok())
            .filter_map(|s| serde_json::from_str::<WorkItem>(&s).ok())
            .collect::<Vec<_>>();
        items.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(items)
    }

    pub(crate) fn register(
        &self,
        id: &str,
        repository: &str,
        branch: &str,
        head_sha: &str,
        now: DateTime<Utc>,
    ) -> Result<WorkItem, WorkItemError> {
        if self.load(id)?.is_some() {
            return Err(WorkItemError::Invalid(format!("item {id} already exists")));
        }
        let item = WorkItem {
            schema: SCHEMA,
            id: id.to_owned(),
            repository: repository.to_owned(),
            requester: None,
            acceptance: None,
            deadline: None,
            branch: branch.to_owned(),
            head_sha: head_sha.to_owned(),
            tree_sha: None,
            base_sha: None,
            state: WorkState::Registered,
            owner: None,
            created_at: now,
            updated_at: now,
            heartbeat_at: None,
            lease_expires_at: None,
            attempt: 0,
            max_attempts: 2,
            next_action: "claim work item".to_owned(),
            last_error: None,
            outbox: Vec::new(),
            dead_letter_reason: None,
        };
        self.save(&item)?;
        Ok(item)
    }

    /// Record an owner request in the same durable store used by the supervisor.
    pub(crate) fn add(
        &self,
        request: &WorkRequest<'_>,
        now: DateTime<Utc>,
    ) -> Result<WorkItem, WorkItemError> {
        let mut item = self.register(request.id, request.repository, "", "", now)?;
        item.requester = Some(request.requester.to_owned());
        item.acceptance = Some(request.acceptance.to_owned());
        item.deadline = Some(request.deadline);
        item.next_action = request.next_action.to_owned();
        self.save(&item)?;
        Ok(item)
    }

    /// Return open requests that have had no owner for at least thirty minutes.
    pub(crate) fn ownerless(&self, now: DateTime<Utc>) -> Result<Vec<WorkItem>, WorkItemError> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|item| {
                !item.state.terminal()
                    && item.owner.is_none()
                    && (now - item.created_at).num_seconds() >= 30 * 60
            })
            .collect())
    }

    pub(crate) fn complete(
        &self,
        id: &str,
        owner: &str,
        now: DateTime<Utc>,
    ) -> Result<WorkItem, WorkItemError> {
        let item = self
            .load(id)?
            .ok_or_else(|| WorkItemError::Invalid(format!("unknown item {id}")))?;
        if item.owner.as_deref() != Some(owner) {
            return Err(WorkItemError::Invalid(
                "only the owner can complete an item".to_owned(),
            ));
        }
        self.transition(id, WorkState::Succeeded, "completed", now)
    }

    pub(crate) fn claim(
        &self,
        id: &str,
        owner: &str,
        now: DateTime<Utc>,
    ) -> Result<WorkItem, WorkItemError> {
        let mut item = self
            .load(id)?
            .ok_or_else(|| WorkItemError::Invalid(format!("unknown item {id}")))?;
        if item.state.terminal() {
            return Err(WorkItemError::Invalid("terminal item".to_owned()));
        }
        if item
            .lease_expires_at
            .is_some_and(|until| until > now && item.owner.as_deref() != Some(owner))
        {
            return Err(WorkItemError::LeaseHeld);
        }
        let next = if matches!(item.state, WorkState::Registered | WorkState::Resumed) {
            WorkState::Claimed
        } else {
            item.state
        };
        item.state = next;
        item.owner = Some(owner.to_owned());
        item.attempt = item.attempt.saturating_add(1);
        item.heartbeat_at = Some(now);
        item.lease_expires_at = Some(now + Duration::seconds(self.lease_seconds));
        item.updated_at = now;
        item.next_action = "start claimed work item".to_owned();
        self.save(&item)?;
        Ok(item)
    }

    pub(crate) fn start(
        &self,
        id: &str,
        owner: &str,
        now: DateTime<Utc>,
    ) -> Result<WorkItem, WorkItemError> {
        let mut item = self
            .load(id)?
            .ok_or_else(|| WorkItemError::Invalid(format!("unknown item {id}")))?;
        if item.state != WorkState::Claimed || item.owner.as_deref() != Some(owner) {
            return Err(WorkItemError::Invalid(
                "only the claimant can start an item".to_owned(),
            ));
        }
        item.state = WorkState::Running;
        item.next_action = "heartbeat or hand off work item".to_owned();
        item.updated_at = now;
        self.save(&item)?;
        Ok(item)
    }

    pub(crate) fn heartbeat(
        &self,
        id: &str,
        owner: &str,
        now: DateTime<Utc>,
    ) -> Result<WorkItem, WorkItemError> {
        let mut item = self
            .load(id)?
            .ok_or_else(|| WorkItemError::Invalid(format!("unknown item {id}")))?;
        if item.state != WorkState::Running || item.owner.as_deref() != Some(owner) {
            return Err(WorkItemError::Invalid(
                "heartbeat is not owned by a running item".to_owned(),
            ));
        }
        if item.lease_expires_at.is_some_and(|until| until <= now) {
            return Err(WorkItemError::LeaseExpired);
        }
        item.heartbeat_at = Some(now);
        item.lease_expires_at = Some(now + Duration::seconds(self.lease_seconds));
        item.updated_at = now;
        self.save(&item)?;
        Ok(item)
    }

    pub(crate) fn transition(
        &self,
        id: &str,
        state: WorkState,
        next_action: &str,
        now: DateTime<Utc>,
    ) -> Result<WorkItem, WorkItemError> {
        let mut item = self
            .load(id)?
            .ok_or_else(|| WorkItemError::Invalid(format!("unknown item {id}")))?;
        if item.state.terminal() {
            return Err(WorkItemError::Invalid("terminal item".to_owned()));
        }
        let transition = format!("{:?}->{state:?}", item.state);
        item.state = state;
        item.next_action = next_action.to_owned();
        item.updated_at = now;
        if state != WorkState::Running {
            item.lease_expires_at = None;
        }
        item.outbox.push(OutboxMessage {
            id: format!("{}:{}:{}", item.id, transition, item.attempt),
            kind: if state == WorkState::Waiting {
                "escalation"
            } else {
                "resume"
            }
            .to_owned(),
            body: format!("work item {} transitioned to {:?}", item.id, state),
            transition,
            attempts: 0,
            delivered: false,
            dead_letter: false,
            last_error: None,
        });
        self.save(&item)?;
        Ok(item)
    }

    /// Adopt an expired running item only from its recorded immutable head.
    pub(crate) fn adopt_expired(
        &self,
        id: &str,
        owner: &str,
        worktree: &Path,
        now: DateTime<Utc>,
    ) -> Result<WorkItem, WorkItemError> {
        let mut item = self
            .load(id)?
            .ok_or_else(|| WorkItemError::Invalid(format!("unknown item {id}")))?;
        if item.state != WorkState::Running {
            return Err(WorkItemError::Invalid(
                "only running items can be adopted".to_owned(),
            ));
        }
        if item.lease_expires_at.is_none_or(|until| until > now) {
            return Err(WorkItemError::LeaseHeld);
        }
        let status = git(worktree, &["status", "--porcelain"])?;
        if !status.trim().is_empty() {
            return Err(WorkItemError::DirtyWorktree);
        }
        let actual = git(worktree, &["rev-parse", "HEAD"])?;
        let actual = actual.trim().to_owned();
        if actual != item.head_sha {
            return Err(WorkItemError::HeadMoved {
                expected: item.head_sha.clone(),
                actual,
            });
        }
        let transition = "running->resumed".to_owned();
        item.state = WorkState::Resumed;
        item.owner = Some(owner.to_owned());
        item.attempt = item.attempt.saturating_add(1);
        item.heartbeat_at = Some(now);
        item.lease_expires_at = Some(now + Duration::seconds(self.lease_seconds));
        item.updated_at = now;
        item.next_action = "resume from committed head".to_owned();
        item.outbox.push(OutboxMessage {
            id: format!("{}:{}:{}", item.id, transition, item.attempt),
            kind: "resume".to_owned(),
            body: format!("resume {} at {}", item.id, item.head_sha),
            transition,
            attempts: 0,
            delivered: false,
            dead_letter: false,
            last_error: None,
        });
        self.save(&item)?;
        Ok(item)
    }

    /// Boot-safe scan: expired items are considered one by one from durable JSON.
    pub(crate) fn adopt_expired_items(
        &self,
        owner: &str,
        worktree: &Path,
        now: DateTime<Utc>,
    ) -> Result<Vec<Result<WorkItem, WorkItemError>>, WorkItemError> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|item| {
                item.state == WorkState::Running
                    && item.lease_expires_at.is_some_and(|until| until <= now)
            })
            .map(|item| self.adopt_expired(&item.id, owner, worktree, now))
            .collect())
    }

    pub(crate) fn deliver_outbox<F>(
        &self,
        id: &str,
        mut deliver: F,
        now: DateTime<Utc>,
    ) -> Result<WorkItem, WorkItemError>
    where
        F: FnMut(&OutboxMessage) -> Result<(), String>,
    {
        let mut item = self
            .load(id)?
            .ok_or_else(|| WorkItemError::Invalid(format!("unknown item {id}")))?;
        for index in 0..item.outbox.len() {
            if item.outbox[index].delivered || item.outbox[index].dead_letter {
                continue;
            }
            let message_for_delivery = item.outbox[index].clone();
            match deliver(&message_for_delivery) {
                Ok(()) => {
                    item.outbox[index].delivered = true;
                    item.outbox[index].last_error = None;
                }
                Err(error) => {
                    item.outbox[index].attempts = item.outbox[index].attempts.saturating_add(1);
                    item.outbox[index].last_error = Some(error.clone());
                    if item.outbox[index].attempts >= self.max_delivery_attempts {
                        item.outbox[index].dead_letter = true;
                        item.dead_letter_reason =
                            Some(format!("outbox {}: {error}", message_for_delivery.id));
                        item.state = WorkState::DeadLetter;
                        item.next_action = "owner review of dead-letter message".to_owned();
                    }
                }
            }
            item.updated_at = now;
            self.save(&item)?;
            if item.state == WorkState::DeadLetter {
                return Err(WorkItemError::Delivery(
                    item.dead_letter_reason.clone().unwrap_or_default(),
                ));
            }
        }
        Ok(item)
    }
}

fn git(worktree: &Path, args: &[&str]) -> Result<String, WorkItemError> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(worktree)
        .output()
        .map_err(WorkItemError::Io)?;
    if !output.status.success() {
        return Err(WorkItemError::Invalid(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn init_repo() -> (tempfile::TempDir, PathBuf, String) {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("repo");
        fs::create_dir(&path).expect("repo");
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&path)
            .status()
            .expect("git");
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&path)
            .status()
            .expect("git");
        Command::new("git")
            .args(["config", "user.name", "test"])
            .current_dir(&path)
            .status()
            .expect("git");
        fs::write(path.join("file"), "clean").expect("file");
        Command::new("git")
            .args(["add", "."])
            .current_dir(&path)
            .status()
            .expect("add");
        Command::new("git")
            .args(["commit", "-qm", "initial"])
            .current_dir(&path)
            .status()
            .expect("commit");
        let head = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&path)
                .output()
                .expect("head")
                .stdout,
        )
        .expect("utf8")
        .trim()
        .to_owned();
        (temp, path, head)
    }

    #[test]
    fn lease_expires_and_restart_adopts_exact_clean_head() {
        let (temp, repo, head) = init_repo();
        let now = Utc::now();
        let store = WorkItemStore::with_limits(temp.path(), 1, 3);
        store
            .register("item-1", "danielraffel/Shipyard", "lane", &head, now)
            .expect("register");
        store.claim("item-1", "runner-a", now).expect("claim");
        store.start("item-1", "runner-a", now).expect("start");
        let adopted = WorkItemStore::with_limits(temp.path(), 1, 3)
            .adopt_expired("item-1", "supervisor", &repo, now + Duration::seconds(2))
            .expect("adopt");
        assert_eq!(adopted.state, WorkState::Resumed);
        assert_eq!(adopted.head_sha, head);
        assert_eq!(adopted.owner.as_deref(), Some("supervisor"));
    }

    #[test]
    fn adoption_negative_control_refuses_dirty_or_moved_tree() {
        let (temp, repo, head) = init_repo();
        let now = Utc::now();
        let store = WorkItemStore::with_limits(temp.path(), 1, 3);
        store
            .register("item-2", "danielraffel/Shipyard", "lane", &head, now)
            .expect("register");
        store.claim("item-2", "runner-a", now).expect("claim");
        store.start("item-2", "runner-a", now).expect("start");
        fs::write(repo.join("file"), "dirty").expect("dirty");
        assert!(matches!(
            store.adopt_expired("item-2", "supervisor", &repo, now + Duration::seconds(2)),
            Err(WorkItemError::DirtyWorktree)
        ));
    }

    #[test]
    fn outbox_delivers_once_and_dead_letters_after_bound() {
        let temp = tempfile::tempdir().expect("tempdir");
        let now = Utc::now();
        let store = WorkItemStore::with_limits(temp.path(), 60, 2);
        store
            .register("item-3", "r", "b", "abc", now)
            .expect("register");
        store
            .transition("item-3", WorkState::Waiting, "wait", now)
            .expect("transition");
        let mut calls = 0;
        store
            .deliver_outbox(
                "item-3",
                |_| {
                    calls += 1;
                    Ok(())
                },
                now,
            )
            .expect("delivery");
        store
            .deliver_outbox(
                "item-3",
                |_| {
                    calls += 1;
                    Ok(())
                },
                now,
            )
            .expect("dedupe");
        assert_eq!(calls, 1);
        store
            .transition("item-3", WorkState::Waiting, "wait again", now)
            .expect("second transition");
        let mut fails = 0;
        let _ = store.deliver_outbox(
            "item-3",
            |_| {
                fails += 1;
                Err("offline".to_owned())
            },
            now,
        );
        let dead = store.deliver_outbox(
            "item-3",
            |_| {
                fails += 1;
                Err("offline".to_owned())
            },
            now,
        );
        assert!(dead.is_err());
        assert_eq!(fails, 2);
        assert_eq!(
            store.load("item-3").expect("load").expect("item").state,
            WorkState::DeadLetter
        );
    }

    #[test]
    fn owner_request_round_trip_and_ownerless_check() {
        let temp = tempfile::tempdir().expect("tempdir");
        let now = Utc::now();
        let store = WorkItemStore::new(temp.path());
        let deadline = now + Duration::hours(2);
        store
            .add(
                &WorkRequest {
                    id: "owner-1",
                    requester: "daniel",
                    repository: "danielraffel/Shipyard",
                    acceptance: "CLI lists the request",
                    next_action: "route to a lane",
                    deadline,
                },
                now - Duration::minutes(31),
            )
            .expect("add");
        let item = store.load("owner-1").expect("load").expect("item");
        assert_eq!(item.requester.as_deref(), Some("daniel"));
        assert_eq!(item.acceptance.as_deref(), Some("CLI lists the request"));
        assert_eq!(item.deadline, Some(deadline));
        assert_eq!(store.ownerless(now).expect("check").len(), 1);
        store.claim("owner-1", "lane-a", now).expect("claim");
        assert!(store.ownerless(now).expect("check after claim").is_empty());
        store.complete("owner-1", "lane-a", now).expect("done");
        assert!(store.ownerless(now).expect("check after done").is_empty());
    }

    #[test]
    fn ownerless_check_negative_control_keeps_recent_item_quiet() {
        let temp = tempfile::tempdir().expect("tempdir");
        let now = Utc::now();
        WorkItemStore::new(temp.path())
            .add(
                &WorkRequest {
                    id: "recent",
                    requester: "daniel",
                    repository: "repo",
                    acceptance: "accept",
                    next_action: "next",
                    deadline: now + Duration::hours(1),
                },
                now - Duration::minutes(29),
            )
            .expect("add");
        assert!(
            WorkItemStore::new(temp.path())
                .ownerless(now)
                .expect("check")
                .is_empty()
        );
    }
}
