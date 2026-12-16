use super::*;
use crate::test_cache::store::Observation;
use chrono::TimeZone;
use std::collections::BTreeSet;

const KEY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const LANDED: &str = "1111111111111111111111111111111111111111";
const UNLANDED: &str = "2222222222222222222222222222222222222222";

struct Ancestry(BTreeSet<&'static str>);

impl Landed for Ancestry {
    fn landed(&self, commit: &str) -> bool {
        self.0.contains(commit)
    }
}

const MAX_AGE: std::time::Duration = std::time::Duration::from_hours(24);

fn ancestry() -> Ancestry {
    Ancestry(BTreeSet::from([LANDED]))
}

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 15, 12, 0, 0).unwrap()
}

fn record(edit: impl FnOnce(&mut Observation), age_hours: i64) -> Record {
    let mut observation = Observation {
        key: KEY.into(),
        unit: "unit".into(),
        outcome: Outcome::Pass,
        attempts: 1,
        commit: LANDED.into(),
        context: Context::Branch,
        fork: false,
        tree_clean: true,
        duration_seconds: None,
    };
    edit(&mut observation);
    Record::new(observation, now() - chrono::Duration::hours(age_hours)).unwrap()
}

fn verdict(records: &[Record]) -> Verdict {
    judge(records, now(), MAX_AGE, &ancestry())
}

fn refused(records: &[Record]) -> Reason {
    match verdict(records) {
        Verdict::Run(reason) => reason,
        Verdict::Reuse(_) => panic!("expected a refusal"),
    }
}

#[test]
fn a_clean_landed_single_attempt_pass_within_the_age_limit_is_reusable() {
    let good = record(|_| {}, 1);
    assert_eq!(
        verdict(std::slice::from_ref(&good)),
        Verdict::Reuse(Box::new(good))
    );
}

#[test]
fn nothing_recorded_runs() {
    assert_eq!(refused(&[]), Reason::NoRecord);
}

#[test]
fn only_landed_commits_are_trusted() {
    let unlanded = record(|o| o.commit = UNLANDED.into(), 1);
    assert_eq!(refused(&[unlanded]), Reason::NotLanded);
    // A merge-group result of a commit that has not landed is measured, not reused.
    let group = record(
        |o| {
            o.commit = UNLANDED.into();
            o.context = Context::MergeGroup;
        },
        1,
    );
    assert_eq!(refused(&[group]), Reason::NotLanded);
}

#[test]
fn pull_request_fork_and_dirty_results_are_never_trusted() {
    // Each is landed and clean in every other respect, so only its own flag refuses it.
    assert_eq!(
        refused(&[record(|o| o.context = Context::PullRequest, 1)]),
        Reason::PullRequest
    );
    assert_eq!(refused(&[record(|o| o.fork = true, 1)]), Reason::Fork);
    assert_eq!(
        refused(&[record(|o| o.tree_clean = false, 1)]),
        Reason::DirtyTree
    );
}

#[test]
fn results_expire_after_24_hours_and_future_dated_ones_are_refused() {
    assert!(matches!(verdict(&[record(|_| {}, 24)]), Verdict::Reuse(_)));
    assert_eq!(refused(&[record(|_| {}, 25)]), Reason::Expired);
    assert_eq!(refused(&[record(|_| {}, -2)]), Reason::FutureDated);
    // A longer limit is a deliberate argument, never a default.
    let old = record(|_| {}, 30);
    assert!(matches!(
        judge(&[old], now(), Duration::from_secs(48 * 3600), &ancestry()),
        Verdict::Reuse(_)
    ));
}

#[test]
fn more_than_one_attempt_is_flaky_and_poisons_the_key() {
    let flaky = record(|o| o.attempts = 2, 1);
    assert_eq!(refused(std::slice::from_ref(&flaky)), Reason::Flaky);
    // A later clean single-attempt pass does not clear it.
    assert_eq!(refused(&[flaky, record(|_| {}, 0)]), Reason::Flaky);
}

#[test]
fn a_key_that_produced_two_outcomes_is_never_reused() {
    let pass = record(|_| {}, 1);
    let fail = record(|o| o.outcome = Outcome::Fail, 2);
    assert_eq!(refused(&[fail.clone(), pass]), Reason::Divergent);
    assert_eq!(refused(&[fail]), Reason::Failed);
}

#[test]
fn the_newest_eligible_result_wins_and_the_newest_refusal_is_reported() {
    let stale = record(|_| {}, 30);
    let fresh = record(|_| {}, 2);
    assert_eq!(
        verdict(&[stale.clone(), fresh.clone()]),
        Verdict::Reuse(Box::new(fresh))
    );
    let dirty = record(|o| o.tree_clean = false, 1);
    assert_eq!(refused(&[stale, dirty]), Reason::DirtyTree);
}
