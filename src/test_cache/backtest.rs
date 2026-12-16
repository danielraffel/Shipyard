//! Replays a result store to ask what the trust judge would have done.
//!
//! Each record is judged against only the records filed strictly before it, as
//! of its own `recorded_at`. If the judge would have reused an earlier result
//! for a run that then failed, that failure was hidden: a would-skip failure.
//! Shadow evidence for turning a class on is a population of failed keyed runs
//! with none of them hidden.

use std::time::Duration;

use super::store::{MAX_RECORDS_PER_KEY, Outcome, Record};
use super::trust::{Landed, Verdict, judge};

/// Failed keyed runs a class needs before its shadow evidence is worth reading.
/// Reported as a reference only; this command does not grant graduation.
pub(crate) const GRADUATION_FAILURES: usize = 30;

/// A failed run the judge would have hidden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Missed {
    pub key: String,
    pub unit: String,
    pub commit: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Tally {
    pub records: usize,
    /// Runs for which the judge would have offered a reusable result.
    pub would_skip: usize,
    pub failed_keyed: usize,
    pub would_skip_failed: usize,
    pub missed: Vec<Missed>,
}

impl Tally {
    pub(crate) fn merge(&mut self, other: Tally) {
        self.records += other.records;
        self.would_skip += other.would_skip;
        self.failed_keyed += other.failed_keyed;
        self.would_skip_failed += other.would_skip_failed;
        self.missed.extend(other.missed);
    }

    /// Share of failed keyed runs the judge would have let through to run.
    pub(crate) fn recall(&self) -> Option<f64> {
        if self.failed_keyed == 0 {
            return None;
        }
        Some(1.0 - ratio(self.would_skip_failed, self.failed_keyed))
    }

    /// With no hidden failures in `n` failed runs, the 95% upper bound on the
    /// rate at which a failure would be hidden is 3/n (rule of three). With
    /// any hidden failure there is no such bound to claim.
    pub(crate) fn miss_rate_upper_95(&self) -> Option<f64> {
        if self.failed_keyed == 0 || self.would_skip_failed > 0 {
            return None;
        }
        // Rule of three: assumes independent failures drawn from the population
        // that will be judged; with fewer than 3 failures it says nothing, so
        // it is clamped to 1.
        Some(ratio(3, self.failed_keyed).min(1.0))
    }
}

/// `part / whole` for counts far below 2^32; a larger count saturates.
fn ratio(part: usize, whole: usize) -> f64 {
    let narrow = |n: usize| f64::from(u32::try_from(n).unwrap_or(u32::MAX));
    narrow(part) / narrow(whole)
}

/// Replay the records of one key.
pub(crate) fn replay(records: &[Record], max_age: Duration, landed: &impl Landed) -> Tally {
    let mut ordered: Vec<&Record> = records.iter().collect();
    ordered.sort_by_key(|record| record.recorded_at);
    let mut tally = Tally::default();
    for current in &ordered {
        // Production reads only the newest records per key; replay the same
        // window, chosen before anything is cloned.
        let end = ordered.partition_point(|record| record.recorded_at < current.recorded_at);
        let earlier: Vec<Record> = ordered[end.saturating_sub(MAX_RECORDS_PER_KEY)..end]
            .iter()
            .map(|record| (*record).clone())
            .collect();
        let reusable = matches!(
            judge(&earlier, current.recorded_at, max_age, landed),
            Verdict::Reuse(_)
        );
        tally.records += 1;
        tally.would_skip += usize::from(reusable);
        if current.outcome == Outcome::Fail {
            tally.failed_keyed += 1;
            if reusable {
                tally.would_skip_failed += 1;
                tally.missed.push(Missed {
                    key: current.key.clone(),
                    unit: current.unit.clone(),
                    commit: current.commit.clone(),
                });
            }
        }
    }
    tally
}

#[cfg(test)]
mod tests;
