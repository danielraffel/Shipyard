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
/// A job may start on an answer that is not older than this. An observer reuses one for 30
/// seconds, and a tick that reads many checkouts takes ten more.
const FRESH: Duration = Duration::from_secs(45);
/// For how long a job that could start waits for an answer. An outage of GitHub delays a start
/// by this much and does not stop it.
const HOLD_LIMIT: Duration = Duration::from_mins(2);
/// For how long such a job keeps its place, so that no later one overtakes it during one look.
const KEEP_PLACE: Duration = Duration::from_secs(30);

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

    /// Record that the checkout was read, whatever came of it. This decides only when it is read
    /// again; whether a job may start is up to [`StartFence`]. `again_soon`: there was no time
    /// left to ask the provider, or a job that could start still has no answer.
    pub(crate) fn looked(&mut self, cwd: &Path, jobs: Jobs, now: Instant, again_soon: bool) {
        let wait = if again_soon || jobs.iter().any(|(_, running, _)| *running) {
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

    /// Look at `cwd` on the next tick, unless that was done after `since`.
    pub(crate) fn want(&mut self, cwd: &Path, since: Instant) {
        if let Some(look) = self.0.get_mut(cwd) {
            look.wanted |= look.at <= since;
        }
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

/// Whether a waiting ship job may start.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Start {
    Now,
    /// Not before there is an answer about its pull request. `keep_place`: nothing else may take
    /// what this job is about to use.
    Held {
        since: Instant,
        keep_place: bool,
    },
}

/// What is known about the pull requests of waiting ship jobs, by job and not by checkout: two
/// jobs of one checkout can have different commits.
#[derive(Default)]
pub(crate) struct StartFence {
    /// When GitHub answered for the job, and the answer was not that its commit is merged.
    answered: BTreeMap<String, Instant>,
    /// Since when a job that could start has no answer.
    held: BTreeMap<String, Instant>,
}

impl StartFence {
    /// GitHub answered for the job at `at`.
    pub(crate) fn answered(&mut self, id: String, at: Instant) {
        self.answered
            .retain(|_, old| at.saturating_duration_since(*old) <= FRESH);
        self.answered.insert(id, at);
    }

    /// Whether the job could start and has no answer yet.
    pub(crate) fn holds(&self, id: &str) -> bool {
        self.held.contains_key(id) && !self.answered.contains_key(id)
    }

    /// Whether the job, which could start otherwise, may do so.
    pub(crate) fn may_start(&mut self, id: &str, now: Instant) -> Start {
        let old = |at: &Instant| now.saturating_duration_since(*at) > FRESH;
        self.answered.retain(|_, at| !old(at));
        let since = *self.held.entry(id.to_owned()).or_insert(now);
        let held_for = now.saturating_duration_since(since);
        if self.answered.contains_key(id) || held_for >= HOLD_LIMIT {
            return Start::Now;
        }
        Start::Held {
            since,
            keep_place: held_for < KEEP_PLACE,
        }
    }

    /// End the wait of every job but `held`: the others started, ended or cannot start now.
    pub(crate) fn keep_held(&mut self, held: &BTreeSet<String>) {
        self.held.retain(|id, _| held.contains(id));
    }

    /// Make every answer and every wait `by` older.
    #[cfg(test)]
    pub(crate) fn age(&mut self, by: Duration) {
        for at in self.answered.values_mut().chain(self.held.values_mut()) {
            *at = at.checked_sub(by).expect("an earlier instant");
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
    fn a_look_without_an_answer_is_repeated_soon() {
        let (cwd, now) = (Path::new("/checkout"), Instant::now());
        let mut schedule = CheckoutSchedule::default();
        let waiting = jobs("a", false, false);
        for _ in 0..3 {
            schedule.looked(cwd, waiting.clone(), now, true);
        }
        assert!(schedule.due(cwd, &waiting, now + RUNNING_WAIT));
    }

    #[test]
    fn a_wanted_look_is_done_once() {
        let (cwd, now) = (Path::new("/checkout"), Instant::now());
        let mut schedule = CheckoutSchedule::default();
        let waiting = jobs("a", false, false);
        schedule.looked(cwd, waiting.clone(), now, false);
        let since = now + Duration::from_secs(1);
        assert!(!schedule.due(cwd, &waiting, since));
        schedule.want(cwd, since);
        assert!(schedule.due(cwd, &waiting, since));
        let look = since + Duration::from_secs(1);
        schedule.looked(cwd, waiting.clone(), look, true);
        // It is still held since then. Without an answer the next look comes after its wait.
        schedule.want(cwd, since);
        assert!(!schedule.due(cwd, &waiting, look));
    }

    #[test]
    fn only_an_answer_about_the_job_itself_lets_it_start() {
        let now = Instant::now();
        let mut fence = StartFence::default();
        fence.answered("other".to_owned(), now);
        let held = |since, keep_place| Start::Held { since, keep_place };
        assert_eq!(fence.may_start("a", now), held(now, true));
        assert!(fence.holds("a"));
        let later = now + KEEP_PLACE;
        assert_eq!(fence.may_start("a", later), held(now, false));
        fence.answered("a".to_owned(), later);
        assert!(!fence.holds("a"));
        assert_eq!(fence.may_start("a", later + FRESH), Start::Now);
    }

    #[test]
    fn an_old_answer_does_not_count_and_an_outage_delays_a_start_by_two_minutes() {
        let now = Instant::now();
        let mut fence = StartFence::default();
        fence.answered("a".to_owned(), now);
        let old = now + FRESH + Duration::from_secs(1);
        assert_ne!(fence.may_start("a", old), Start::Now);
        let last = old + Duration::from_secs(119);
        assert_ne!(fence.may_start("a", last), Start::Now);
        assert_eq!(fence.may_start("a", old + HOLD_LIMIT), Start::Now);
        // A job that could not start meanwhile waits for its own answer from the beginning.
        fence.keep_held(&BTreeSet::new());
        assert_ne!(fence.may_start("a", old + HOLD_LIMIT), Start::Now);
    }
}
