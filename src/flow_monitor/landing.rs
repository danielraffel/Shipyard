//! Landing alarms: the ways work stops reaching the base branch.
//!
//! Each alarm is a [`Condition`]: raised while it holds, sent to the lead
//! once, retried only until that one message is delivered, and dropped when
//! the state it describes ends. The facts are the steward's own observation
//! ([`Facts`], attached to its report), so nothing here reads GitHub.
//!
//! An approved, green head that nothing admits is not here: the steward's
//! dwell limits ([`crate::merge_steward::dwell`]) page it.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A pull request that was queued is open and no longer queued.
const LEFT_QUEUE: &str = "left_queue_without_merging";
/// A draft that GitHub will still merge from the queue.
const DRAFT_QUEUED: &str = "draft_in_merge_queue";
/// Work is queued and the base has not moved.
const NO_MERGES: &str = "queued_work_not_merging";

/// What the steward observed about one repository, for these alarms.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Facts {
    /// The base branch.
    pub base: String,
    /// The base branch's commit.
    pub base_sha: Option<String>,
    /// The base merges through a merge queue.
    pub merge_queue: bool,
    /// Every open pull request into the base.
    pub prs: Vec<PrFacts>,
}

/// What the steward observed about one open pull request.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct PrFacts {
    pub number: u64,
    pub head: String,
    pub draft: bool,
    pub queued: bool,
    /// Native auto-merge is armed.
    pub armed: bool,
    /// The fleet hold label it carries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
    /// When the steward itself last took this head out of the queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steward_removed_at: Option<DateTime<Utc>>,
}

/// What the previous passes saw of one repository.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct RepoState {
    /// The queued pull requests and their heads at `observed_at`.
    queued: BTreeMap<u64, String>,
    /// Pull requests observed out of the queue after losing an entry.
    left: BTreeMap<u64, LeftQueue>,
    observed_at: Option<DateTime<Utc>>,
    /// Since when the queue has not been empty.
    queue_since: Option<DateTime<Utc>>,
    base_sha: Option<String>,
    /// When a pass first saw `base_sha`.
    base_changed_at: Option<DateTime<Utc>>,
}

/// A head that is out of the queue, and when it was last seen in it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct LeftQueue {
    head: String,
    queued_at: DateTime<Utc>,
}

/// One alarm that holds now.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Condition {
    pub key: String,
    pub repo: String,
    #[serde(default)]
    pub base: String,
    #[serde(default)]
    pub pr: Option<u64>,
    #[serde(default)]
    pub head: Option<String>,
    pub state: String,
    pub reason: String,
    pub evidence: String,
    pub next_action: String,
    /// Who answers for it.
    pub owner: String,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    /// It holds now. A closed one is kept so that the same head flapping in
    /// and out of the state is not sent twice.
    pub open: bool,
    /// When the lead was told. `None` while no send has succeeded.
    #[serde(default)]
    pub alerted_at: Option<DateTime<Utc>>,
    /// Passes that raised it without the lead being told.
    #[serde(default)]
    pub undelivered_passes: u32,
    /// Durable receipts for the append-only alert log.
    #[serde(default)]
    pub raised_logged: bool,
    #[serde(default)]
    pub delivery_logged: bool,
}

/// Who answers for a pull request, or for a repository.
pub type OwnerOf<'a> = &'a dyn Fn(&str, Option<u64>) -> String;

struct Raise<'a> {
    key: String,
    pr: Option<&'a PrFacts>,
    state: &'static str,
    reason: String,
    evidence: String,
    next_action: String,
}

/// One observed pass over one repository.
pub(super) struct Pass<'a> {
    pub repo: &'a str,
    pub facts: &'a Facts,
    /// The steward's row for each pull request it judged.
    pub rows: &'a [Value],
    /// Seconds queued work may wait on an unmoved base.
    pub no_merges_secs: i64,
    pub owner_of: OwnerOf<'a>,
    pub now: DateTime<Utc>,
}

impl Pass<'_> {
    /// Raise what holds and close what no longer does.
    pub(super) fn observe(
        &self,
        state: &mut RepoState,
        conditions: &mut BTreeMap<String, Condition>,
    ) {
        for condition in conditions
            .values_mut()
            .filter(|c| c.repo == self.repo && c.base == self.facts.base)
        {
            condition.open = false;
        }
        let mut queued_now = BTreeMap::new();
        let mut left_now = BTreeMap::new();
        for pr in &self.facts.prs {
            if pr.queued || self.admitted(pr) {
                queued_now.insert(pr.number, pr.head.clone());
                if pr.queued && pr.draft {
                    self.raise(conditions, self.draft_queued(pr));
                }
                continue;
            }
            if let Some((left, seen_before)) = left_queue(pr, state) {
                if seen_before {
                    self.raise(conditions, self.left_queue(pr, &left));
                }
                left_now.insert(pr.number, left);
            }
        }
        let queued = queued_now.len();
        state.queued = queued_now;
        state.left = left_now;
        state.observed_at = Some(self.now);
        self.no_merges(queued, state, conditions);
        conditions.retain(|_, condition| {
            if condition.repo != self.repo || condition.base != self.facts.base {
                return true;
            }
            match condition.pr {
                Some(number) if condition.state != LEFT_QUEUE => self
                    .facts
                    .prs
                    .iter()
                    .any(|pr| pr.number == number && condition.head.as_ref() == Some(&pr.head)),
                _ => condition.open,
            }
        });
    }

    fn raise(&self, conditions: &mut BTreeMap<String, Condition>, raise: Raise<'_>) {
        let prior = conditions.get(&raise.key);
        let condition = Condition {
            repo: self.repo.to_owned(),
            base: self.facts.base.clone(),
            pr: raise.pr.map(|pr| pr.number),
            head: raise.pr.map(|pr| pr.head.clone()),
            state: raise.state.to_owned(),
            reason: raise.reason,
            evidence: raise.evidence,
            next_action: raise.next_action,
            owner: (self.owner_of)(self.repo, raise.pr.map(|pr| pr.number)),
            first_seen: prior.map_or(self.now, |prior| prior.first_seen),
            last_seen: self.now,
            open: true,
            alerted_at: prior.and_then(|prior| prior.alerted_at),
            undelivered_passes: prior.map_or(0, |prior| prior.undelivered_passes),
            raised_logged: prior.is_some_and(|prior| prior.raised_logged),
            delivery_logged: prior.is_some_and(|prior| prior.delivery_logged),
            key: raise.key,
        };
        conditions.insert(condition.key.clone(), condition);
    }

    fn row_text(&self, pr: &PrFacts, field: &str) -> &str {
        self.rows
            .iter()
            .find(|row| row.get("number").and_then(Value::as_u64) == Some(pr.number))
            .and_then(|row| row.get(field))
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    /// Whether this pass put the pull request in the queue: the census it
    /// reports was read before that write.
    fn admitted(&self, pr: &PrFacts) -> bool {
        self.facts.merge_queue
            && self
                .row_text(pr, "mutation")
                .split(',')
                .any(|part| part.starts_with("enqueued"))
    }

    fn draft_queued<'a>(&self, pr: &'a PrFacts) -> Raise<'a> {
        let label = format!("{}#{}", self.repo, pr.number);
        Raise {
            key: format!("{DRAFT_QUEUED}:{}:{label}@{}", self.facts.base, pr.head),
            pr: Some(pr),
            state: DRAFT_QUEUED,
            reason: format!("{label} is a draft and still in the merge queue: it will merge"),
            evidence: format!("{label} head {}", pr.head),
            next_action: format!(
                "to stop it, `shipyard hold {label} --until head-changed --reason \"...\"`; if \
                 it should land, mark it ready"
            ),
        }
    }

    fn left_queue<'a>(&self, pr: &'a PrFacts, left: &LeftQueue) -> Raise<'a> {
        let label = format!("{}#{}", self.repo, pr.number);
        // An ejection's cause can hold a job name the pull request chose.
        let blocked = crate::relay::quotable(self.row_text(pr, "blocked_on"))
            .unwrap_or("see `shipyard landing`");
        Raise {
            key: format!(
                "{LEFT_QUEUE}:{}:{label}@{}:{}",
                self.facts.base,
                pr.head,
                left.queued_at.timestamp()
            ),
            pr: Some(pr),
            state: LEFT_QUEUE,
            reason: format!("{label} left the merge queue without merging ({blocked})"),
            evidence: format!(
                "{label} head {}, last queued at {}",
                pr.head, left.queued_at
            ),
            next_action: "read the merge group's failure: fix the pull request, or re-enqueue it \
                          if the failure was not its own"
                .to_owned(),
        }
    }

    fn no_merges(
        &self,
        queued: usize,
        state: &mut RepoState,
        conditions: &mut BTreeMap<String, Condition>,
    ) {
        if let Some(sha) = &self.facts.base_sha
            && state.base_sha.as_ref() != Some(sha)
        {
            state.base_sha = Some(sha.clone());
            state.base_changed_at = Some(self.now);
        }
        if queued == 0 {
            state.queue_since = None;
            return;
        }
        let queue_since = *state.queue_since.get_or_insert(self.now);
        let (Some(current_sha), Some(sha), Some(base_at), true) = (
            self.facts.base_sha.as_ref(),
            &state.base_sha,
            state.base_changed_at,
            self.facts.merge_queue,
        ) else {
            return;
        };
        if current_sha != sha {
            return;
        }
        let since = base_at.max(queue_since);
        if self.now - since < Duration::seconds(self.no_merges_secs) {
            return;
        }
        let (repo, base) = (self.repo, &self.facts.base);
        let raise = Raise {
            key: format!(
                "{NO_MERGES}:{repo}:{}:{sha}:{}",
                base,
                queue_since.timestamp()
            ),
            pr: None,
            state: NO_MERGES,
            reason: format!(
                "{repo} has {queued} queued and {base} has not moved for {} minutes",
                (self.now - since).num_minutes()
            ),
            evidence: format!("{base} at {sha} since {since}"),
            next_action: "check that the oldest merge group's jobs have runners, then its failures"
                .to_owned(),
        };
        self.raise(conditions, raise);
    }
}

/// The queue entry an unqueued pull request lost, and whether an earlier pass
/// already saw it out. The queue drops an entry seconds before the pull
/// request reads as merged, so one pass alone does not prove an ejection.
///
/// `None` when someone took it out on purpose (a hold label, the steward's own
/// removal, native auto-merge armed again) or pushed a new head.
fn left_queue(pr: &PrFacts, state: &RepoState) -> Option<(LeftQueue, bool)> {
    let seen_before = state
        .left
        .get(&pr.number)
        .filter(|left| left.head == pr.head);
    let left = seen_before.cloned().or_else(|| {
        (state.queued.get(&pr.number) == Some(&pr.head)).then_some(LeftQueue {
            head: pr.head.clone(),
            queued_at: state.observed_at?,
        })
    })?;
    let on_purpose = pr.held.is_some()
        || pr.armed
        || pr
            .steward_removed_at
            .is_some_and(|at| at >= left.queued_at - Duration::minutes(5));
    (!on_purpose).then_some((left, seen_before.is_some()))
}
