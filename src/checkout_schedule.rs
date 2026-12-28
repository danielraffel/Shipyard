//! When the daemon looks at the checkout of a waiting or running job again.
//!
//! One look is several git processes. The daemon ticks about ten times a second, so a
//! queue of waiting jobs that is read on every tick keeps git running without a pause.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A running job: its pull request can merge while the worker holds the host.
const RUNNING_WAIT: Duration = Duration::from_secs(30);
/// The first wait of a waiting job. Each look that finds the same jobs doubles it.
const FIRST_WAIT: Duration = Duration::from_mins(1);
const LONGEST_WAIT: Duration = Duration::from_mins(10);
/// A job may start on a look that is not older than this: one of this tick or the last. The
/// provider's answer in it can be older by the time for which an observer reuses one.
const FRESH: Duration = Duration::from_secs(5);

/// What decides whether a look is out of date before its time: job id, running, cancel requested.
pub(crate) type Jobs = BTreeSet<(String, bool, bool)>;

struct Look {
    jobs: Jobs,
    at: Instant,
    wait: Duration,
    /// A job is about to start and needs a new look.
    wanted: bool,
}

/// The last look at each checkout.
#[derive(Default)]
pub(crate) struct CheckoutSchedule(BTreeMap<PathBuf, Look>);

impl CheckoutSchedule {
    /// Whether to look at `cwd` now: never seen, other jobs than last time, or its wait is over.
    pub(crate) fn due(&self, cwd: &Path, jobs: &Jobs, now: Instant) -> bool {
        self.0.get(cwd).is_none_or(|look| {
            look.wanted || look.jobs != *jobs || now.duration_since(look.at) >= look.wait
        })
    }

    /// Record a look, whatever it found. `cut_short`: there was no time left to ask the provider.
    /// That look counts as well, or a slow checkout would never let its job start.
    pub(crate) fn looked(&mut self, cwd: &Path, jobs: Jobs, now: Instant, cut_short: bool) {
        let wait = if cut_short || jobs.iter().any(|(_, running, _)| *running) {
            RUNNING_WAIT
        } else {
            match self.0.get(cwd) {
                Some(last) if last.jobs == jobs => (last.wait * 2).min(LONGEST_WAIT),
                _ => FIRST_WAIT,
            }
        };
        let look = Look {
            jobs,
            at: now,
            wait,
            wanted: false,
        };
        self.0.insert(cwd.to_path_buf(), look);
    }

    /// Whether a job of `cwd` may start. When the last look is too old, ask for a new one.
    /// A checkout without a look is not this schedule's to refuse.
    pub(crate) fn may_start(&mut self, cwd: &Path, now: Instant) -> bool {
        self.0.get_mut(cwd).is_none_or(|look| {
            look.wanted = now.duration_since(look.at) > FRESH;
            !look.wanted
        })
    }

    /// Forget the checkouts that have no job any more.
    pub(crate) fn retain(&mut self, active: impl Fn(&Path) -> bool) {
        self.0.retain(|cwd, _| active(cwd));
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    /// Make every look `by` older.
    #[cfg(test)]
    pub(crate) fn age(&mut self, by: Duration) {
        for look in self.0.values_mut() {
            look.at = look.at.checked_sub(by).expect("an earlier instant");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jobs(id: &str, running: bool, cancelled: bool) -> Jobs {
        Jobs::from([(id.to_owned(), running, cancelled)])
    }

    #[test]
    fn a_waiting_job_is_looked_at_less_and_less_often() {
        let (cwd, mut now) = (Path::new("/checkout"), Instant::now());
        let mut schedule = CheckoutSchedule::default();
        let waiting = jobs("a", false, false);
        assert!(schedule.due(cwd, &waiting, now));
        for minutes in [1, 2, 4, 8, 10, 10] {
            schedule.looked(cwd, waiting.clone(), now, false);
            now += Duration::from_mins(minutes);
            let earlier = now.checked_sub(Duration::from_millis(1)).expect("earlier");
            assert!(!schedule.due(cwd, &waiting, earlier));
            assert!(schedule.due(cwd, &waiting, now), "{minutes}");
        }
    }

    #[test]
    fn a_change_of_the_jobs_is_seen_at_once_and_a_running_one_every_30_seconds() {
        let (cwd, now) = (Path::new("/checkout"), Instant::now());
        let mut schedule = CheckoutSchedule::default();
        for _ in 0..6 {
            schedule.looked(cwd, jobs("a", false, false), now, false);
        }
        // The first one is a job added to a checkout that already has one.
        let both = &jobs("a", false, false) | &jobs("b", false, false);
        for changed in [
            both,
            jobs("b", false, false),
            jobs("a", true, false),
            jobs("a", false, true),
        ] {
            assert!(schedule.due(cwd, &changed, now), "{changed:?}");
        }
        let running = jobs("a", true, false);
        for _ in 0..3 {
            schedule.looked(cwd, running.clone(), now, false);
        }
        assert!(!schedule.due(cwd, &running, now + Duration::from_secs(29)));
        assert!(schedule.due(cwd, &running, now + RUNNING_WAIT));
    }

    #[test]
    fn a_look_that_ran_out_of_time_lets_the_job_start_and_is_repeated_soon() {
        let (cwd, now) = (Path::new("/checkout"), Instant::now());
        let mut schedule = CheckoutSchedule::default();
        let waiting = jobs("a", false, false);
        for _ in 0..3 {
            schedule.looked(cwd, waiting.clone(), now, true);
        }
        assert!(schedule.may_start(cwd, now));
        assert!(schedule.due(cwd, &waiting, now + RUNNING_WAIT));
    }

    #[test]
    fn a_job_starts_only_on_a_fresh_look() {
        let (cwd, now) = (Path::new("/checkout"), Instant::now());
        let mut schedule = CheckoutSchedule::default();
        assert!(schedule.may_start(cwd, now), "never looked at");
        let waiting = jobs("a", false, false);
        schedule.looked(cwd, waiting.clone(), now, false);
        schedule.looked(cwd, waiting.clone(), now, false);
        assert!(schedule.may_start(cwd, now + FRESH));
        let later = now + FRESH + Duration::from_secs(1);
        assert!(!schedule.due(cwd, &waiting, later));
        assert!(!schedule.may_start(cwd, later));
        assert!(schedule.due(cwd, &waiting, later), "asked for");
        schedule.looked(cwd, waiting, later, false);
        assert!(schedule.may_start(cwd, later));
    }
}
