//! Whether a filed result may stand in for a later run of the same key.
//!
//! The judge reads only a record's own fields and the caller's answer to one
//! question, "is this commit an ancestor of the protected branch?". Where a
//! record was found, and what it says about itself beyond those fields, never
//! matters. In this engine's shadow stage the verdict is reported and nothing
//! is skipped.
//!
//! A result is reusable only when all of these hold:
//! - it passed, in one attempt, and the key has never been flaky;
//! - the key has never produced two different outcomes;
//! - its checkout was clean, it did not come from a fork or a pull-request
//!   run, and its commit has landed on the protected branch;
//! - it is no older than `max_age` (24 hours unless a backtest at a longer age
//!   says otherwise) and is not dated in the future.

use std::time::Duration;

use chrono::{DateTime, Utc};

use super::store::{Context, Outcome, Record};

/// A record dated further ahead than this is refused: clocks differ a little,
/// but a result from the future proves nothing.
const CLOCK_SKEW: Duration = Duration::from_mins(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reason {
    /// Nothing was ever recorded for this key.
    NoRecord,
    /// The key has produced both outcomes: never reused.
    Divergent,
    /// The key needed more than one attempt at least once: never reused.
    Flaky,
    /// The newest result failed.
    Failed,
    /// The checkout that produced it had uncommitted or untracked files.
    DirtyTree,
    Fork,
    PullRequest,
    /// Its commit is not an ancestor of the protected branch.
    NotLanded,
    Expired,
    FutureDated,
}

impl Reason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::NoRecord => "no-record",
            Self::Divergent => "divergent-outcomes",
            Self::Flaky => "flaky",
            Self::Failed => "failed",
            Self::DirtyTree => "dirty-tree",
            Self::Fork => "fork",
            Self::PullRequest => "pull-request",
            Self::NotLanded => "not-landed",
            Self::Expired => "expired",
            Self::FutureDated => "future-dated",
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Verdict {
    /// This record could have stood in for the run.
    Reuse(Box<Record>),
    Run(Reason),
}

/// The ancestry question. Asked only for a record that passes every other test.
pub(crate) trait Landed {
    fn landed(&self, commit: &str) -> bool;
}

pub(crate) fn judge(
    records: &[Record],
    now: DateTime<Utc>,
    max_age: Duration,
    landed: &impl Landed,
) -> Verdict {
    if records.is_empty() {
        return Verdict::Run(Reason::NoRecord);
    }
    let passed = records.iter().any(|r| r.outcome == Outcome::Pass);
    let failed = records.iter().any(|r| r.outcome == Outcome::Fail);
    if passed && failed {
        return Verdict::Run(Reason::Divergent);
    }
    if records.iter().any(|r| r.flaky) {
        return Verdict::Run(Reason::Flaky);
    }
    let mut newest_refusal = None;
    for record in records.iter().rev() {
        match refusal(record, now, max_age, landed) {
            None => return Verdict::Reuse(Box::new(record.clone())),
            Some(reason) => {
                newest_refusal.get_or_insert(reason);
            }
        }
    }
    Verdict::Run(newest_refusal.unwrap_or(Reason::NoRecord))
}

fn refusal(
    record: &Record,
    now: DateTime<Utc>,
    max_age: Duration,
    landed: &impl Landed,
) -> Option<Reason> {
    if record.outcome == Outcome::Fail {
        return Some(Reason::Failed);
    }
    if !record.tree_clean {
        return Some(Reason::DirtyTree);
    }
    if record.fork {
        return Some(Reason::Fork);
    }
    if record.context == Context::PullRequest {
        return Some(Reason::PullRequest);
    }
    let age = now.signed_duration_since(record.recorded_at);
    if age < -chrono::Duration::from_std(CLOCK_SKEW).unwrap_or_default() {
        return Some(Reason::FutureDated);
    }
    if age > chrono::Duration::from_std(max_age).unwrap_or(chrono::Duration::MAX) {
        return Some(Reason::Expired);
    }
    (!landed.landed(&record.commit)).then_some(Reason::NotLanded)
}

#[cfg(test)]
mod tests;
