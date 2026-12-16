use super::*;
use crate::test_cache::store::{Context, Observation};
use chrono::{DateTime, TimeZone, Utc};

const KEY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MAX_AGE: Duration = Duration::from_hours(24);

struct Everything;

impl Landed for Everything {
    fn landed(&self, _: &str) -> bool {
        true
    }
}

struct Nothing;

impl Landed for Nothing {
    fn landed(&self, _: &str) -> bool {
        false
    }
}

fn at(hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 15, hour, 0, 0).unwrap()
}

fn run(outcome: Outcome, hour: u32) -> Record {
    Record::new(
        Observation {
            key: KEY.into(),
            unit: "unit".into(),
            outcome,
            attempts: 1,
            commit: "1".repeat(40),
            context: Context::MergeGroup,
            fork: false,
            tree_clean: true,
            duration_seconds: None,
        },
        at(hour),
    )
    .unwrap()
}

#[test]
fn a_failure_after_a_trusted_pass_is_counted_as_hidden() {
    let tally = replay(
        &[run(Outcome::Pass, 1), run(Outcome::Fail, 2)],
        MAX_AGE,
        &Everything,
    );
    assert_eq!(
        (tally.records, tally.would_skip, tally.failed_keyed),
        (2, 1, 1)
    );
    assert_eq!(tally.would_skip_failed, 1);
    assert_eq!(tally.missed[0].unit, "unit");
    assert_eq!(tally.recall(), Some(0.0));
    assert_eq!(tally.miss_rate_upper_95(), None);
}

#[test]
fn a_failure_with_no_trusted_history_is_not_hidden() {
    let first = replay(&[run(Outcome::Fail, 1)], MAX_AGE, &Everything);
    assert_eq!((first.failed_keyed, first.would_skip_failed), (1, 0));
    // The earlier pass never landed, so the judge would not have reused it.
    let unlanded = replay(
        &[run(Outcome::Pass, 1), run(Outcome::Fail, 2)],
        MAX_AGE,
        &Nothing,
    );
    assert_eq!(unlanded.would_skip_failed, 0);
    assert_eq!(unlanded.recall(), Some(1.0));
}

#[test]
fn a_pass_older_than_the_age_limit_is_not_reused_for_a_later_failure() {
    let stale = replay(
        &[run(Outcome::Pass, 1), {
            let mut late = run(Outcome::Fail, 1);
            late.recorded_at = at(1) + chrono::Duration::hours(30);
            late
        }],
        MAX_AGE,
        &Everything,
    );
    assert_eq!(stale.would_skip_failed, 0);
}

#[test]
fn replay_order_does_not_depend_on_the_order_records_are_given() {
    let tally = replay(
        &[run(Outcome::Fail, 2), run(Outcome::Pass, 1)],
        MAX_AGE,
        &Everything,
    );
    assert_eq!(tally.would_skip_failed, 1);
}

#[test]
fn zero_hidden_failures_give_a_three_over_n_bound() {
    let mut tally = Tally::default();
    for _ in 0..GRADUATION_FAILURES - 1 {
        tally.merge(Tally {
            records: 1,
            failed_keyed: 1,
            ..Tally::default()
        });
    }
    tally.merge(Tally {
        records: 1,
        failed_keyed: 1,
        ..Tally::default()
    });
    assert_eq!(tally.recall(), Some(1.0));
    assert_eq!(tally.miss_rate_upper_95(), Some(0.1));
    tally.would_skip_failed = 1;
    assert_eq!(tally.miss_rate_upper_95(), None);
}

#[test]
fn an_empty_population_reports_no_rates() {
    let tally = Tally::default();
    assert_eq!((tally.recall(), tally.miss_rate_upper_95()), (None, None));
}

#[test]
fn the_bound_is_clamped_to_one_for_tiny_samples() {
    let tiny = Tally {
        records: 1,
        failed_keyed: 1,
        ..Tally::default()
    };
    assert_eq!(tiny.miss_rate_upper_95(), Some(1.0));
    let two = Tally {
        records: 2,
        failed_keyed: 2,
        ..Tally::default()
    };
    assert_eq!(two.miss_rate_upper_95(), Some(1.0));
}
