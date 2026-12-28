//! Hold an approved head back from the merge queue while a check the base
//! names in `[auto_merge] must_not_be_red` is red, or for a bounded time while
//! one is unfinished. The rule is in [`crate::merge_steward::must_not_be_red`].
//!
//! Every steward enqueue asks twice: once after the approval read, so a held
//! head costs no further reads, and once on the final live read.
//!
//! The wait is counted from the first apply pass that found the check
//! unfinished on an approved head, per observation, in the ledger. A rerun is
//! a new observation and starts a new wait, so a head whose red check is being
//! rerun is not enqueued on the time its first run took. Nor on the time the
//! rerun takes: before a wait runs out, the earlier attempts of the job are
//! read, and a failure no attempt has cleared since keeps the head red.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use super::{MutationApplyContext, ObservedPr, StewardLedger};
use crate::merge_steward::must_not_be_red::{
    Judgement, MustNotBeRed, NamedCheck, is_failure, judge,
};
use crate::merge_steward::{StewardCheck, StewardJob};

/// Mutation part and `blocked_on` kind of a head with a red named check.
pub(super) const RED: &str = "must_not_be_red";
/// The same for a head that waits for an unfinished named check.
pub(super) const RUNNING: &str = "must_not_be_red_running";
/// Mutation part of a head enqueued after the wait ran out.
pub(super) const UNFINISHED: &str = "unfinished_not_waited_for";

/// The unfinished named checks of one pull request and since when each holds it.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Wait {
    head: String,
    /// `<check>\t<check id, else its time>` to the first sighting.
    since: BTreeMap<String, DateTime<Utc>>,
}

/// What the named checks say about enqueueing a head now.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Verdict {
    /// Nothing holds it.
    Clear,
    /// Not now: the mutation part to report.
    Hold(String),
    /// Go on, and report this part with the enqueue: the wait ran out.
    Overdue(String),
}

/// Check names come from workflows a pull request can edit: keep them to one
/// part of the mutation and one field of the tick summary line.
pub(super) fn part(kind: &str, checks: &[NamedCheck]) -> String {
    let names = checks
        .iter()
        .map(|check| {
            check
                .name
                .chars()
                .map(|c| {
                    if c.is_control() || c.is_whitespace() || ",;|=".contains(c) {
                        '_'
                    } else {
                        c
                    }
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>();
    format!("{kind}:{}", names.join("|"))
}

fn ledger_key(repo: &str, number: u64) -> String {
    format!("{}#{number}", repo.to_ascii_lowercase())
}

fn decide(
    judgement: &Judgement,
    setting: &MustNotBeRed,
    waits: &mut BTreeMap<String, Wait>,
    key: String,
    head: &str,
    now: DateTime<Utc>,
) -> Verdict {
    if !judgement.red.is_empty() {
        return Verdict::Hold(part(RED, &judgement.red));
    }
    if judgement.unfinished.is_empty() {
        return Verdict::Clear;
    }
    // Sightings at this head are kept, not replaced: the two reads of one pass
    // can differ, and dropping one here would start its wait over every pass.
    let wait = waits.entry(key).or_default();
    if !wait.head.eq_ignore_ascii_case(head) {
        *wait = Wait {
            head: head.to_owned(),
            since: BTreeMap::new(),
        };
    }
    let limit = Duration::minutes(i64::from(setting.wait_minutes));
    let mut overdue = true;
    for check in &judgement.unfinished {
        // A commit status may carry no id; its time tells posts apart.
        let id = check
            .check_id
            .map(|id| id.to_string())
            .or_else(|| check.observed_at.clone())
            .unwrap_or_else(|| "-".to_owned());
        let first = wait
            .since
            .entry(format!("{}\t{id}", check.name))
            .or_insert(now);
        // A clock that went back starts the wait over, never lengthens it.
        *first = (*first).min(now);
        overdue &= now - *first >= limit;
    }
    if overdue {
        Verdict::Overdue(part(UNFINISHED, &judgement.unfinished))
    } else {
        Verdict::Hold(part(RUNNING, &judgement.unfinished))
    }
}

fn is_clearing(status: &str, conclusion: Option<&str>) -> bool {
    status.eq_ignore_ascii_case("completed")
        && conclusion.is_some_and(|conclusion| {
            ["success", "neutral", "skipped"]
                .iter()
                .any(|clearing| conclusion.eq_ignore_ascii_case(clearing))
        })
}

/// The latest meaningful attempt of `check`'s job. A cancelled or unfinished
/// one is no result, so an earlier failed attempt remains uncleared.
pub(crate) fn attempt_state(check: &NamedCheck, jobs: &[StewardJob]) -> (Option<NamedCheck>, bool) {
    let failed = |job: &StewardJob| is_failure(&job.status, job.conclusion.as_deref());
    let latest = jobs
        .iter()
        .filter(|job| job.name.trim() == check.name)
        .filter(|job| failed(job) || is_clearing(&job.status, job.conclusion.as_deref()))
        .max_by_key(|job| job.id);
    match latest {
        Some(job) if failed(job) => (
            Some(NamedCheck {
                check_id: Some(job.id),
                ..check.clone()
            }),
            false,
        ),
        Some(_) => (None, true),
        None => (None, false),
    }
}

/// Every unfinished observation of a named check, newest first. GitHub's
/// rollup can retain a cancelled attempt from run A while a newer run B is
/// queued; both runs must be inspected before admitting the head.
pub(crate) fn unfinished_observations(name: &str, checks: &[StewardCheck]) -> Vec<NamedCheck> {
    let mut observations = checks
        .iter()
        .filter(|check| check.name.trim() == name.trim())
        .filter(|check| {
            !is_failure(&check.status, check.conclusion.as_deref())
                && !is_clearing(&check.status, check.conclusion.as_deref())
        })
        .filter_map(|check| {
            check.run_id.map(|_| NamedCheck {
                name: check.name.trim().to_owned(),
                check_id: check.check_id,
                run_id: check.run_id,
                observed_at: check.observed_at.clone(),
            })
        })
        .collect::<Vec<_>>();
    observations.sort_by(|left, right| {
        right
            .check_id
            .cmp(&left.check_id)
            .then_with(|| right.observed_at.cmp(&left.observed_at))
    });
    observations
}

/// Whether the base's named checks let `pr` be enqueued now. `Err` is a base
/// config, a list in it or a job's earlier attempts that cannot be read, which
/// never admits.
pub(super) fn verdict(
    context: &MutationApplyContext<'_>,
    setting: &MustNotBeRed,
    pr: &ObservedPr,
    ledger: &mut StewardLedger,
    now: DateTime<Utc>,
) -> Result<Verdict, String> {
    // The pass-start config read failed, so the list is unknown. A failed
    // read is never cached: ask again, as the batch guard does.
    let reread;
    let setting = if context.ejection_guards.read_error.is_some() {
        let guards =
            super::generated_paths::read_ejection_guards(context.actions, context.observation);
        if let Some(error) = guards.read_error {
            return Err(format!(
                "base config unreadable, so a red named check cannot be ruled out: {error}"
            ));
        }
        reread = guards.must_not_be_red;
        &reread
    } else {
        setting
    };
    if setting.checks_unreadable {
        return Err(format!(
            "a red named check cannot be ruled out: {}",
            setting.error.as_deref().unwrap_or("the list is unreadable")
        ));
    }
    if setting.checks.is_empty() {
        return Ok(Verdict::Clear);
    }
    let judgement = judge(&pr.fact, setting);
    let repo = &context.observation.repo;
    let verdict = decide(
        &judgement,
        setting,
        &mut ledger.must_not_be_red_waits,
        ledger_key(repo, pr.fact.number),
        &pr.fact.head_sha,
        now,
    );
    if !matches!(verdict, Verdict::Overdue(_)) {
        return Ok(verdict);
    }
    // Only now: until the wait runs out the head is held either way.
    let mut red = Vec::new();
    let mut cleared = BTreeSet::new();
    let mut seen_runs = BTreeSet::new();
    for unfinished in &judgement.unfinished {
        for check in unfinished_observations(&unfinished.name, &pr.fact.checks) {
            let Some(run) = check.run_id else { continue };
            if !seen_runs.insert((check.name.clone(), run)) || cleared.contains(&check.name) {
                continue;
            }
            let jobs = super::fetch_run_jobs(context.actions, repo, run).map_err(|error| {
                format!(
                    "the earlier attempts of {} are unreadable, so a failure cannot be ruled \
                     out: {error}",
                    check.describe()
                )
            })?;
            let (failure, did_clear) = attempt_state(&check, &jobs);
            if let Some(failure) = failure {
                red.push(failure);
            } else if did_clear {
                cleared.insert(check.name);
            }
        }
    }
    Ok(if red.is_empty() {
        verdict
    } else {
        Verdict::Hold(part(RED, &red))
    })
}

/// Whether the `--arm-unqueued` backstop may be offered pull request `number`:
/// not while a named check is red on it, nor any while the list is unreadable.
pub(super) fn may_offer(
    observation: &super::RepoObservation,
    policy: &crate::merge_steward::StewardPolicy,
    number: u64,
) -> bool {
    let setting = &policy.ejection_guards.must_not_be_red;
    !setting.checks_unreadable
        && observation
            .prs
            .iter()
            .filter(|pr| pr.fact.number == number)
            .all(|pr| judge(&pr.fact, setting).red.is_empty())
}

/// Forget the waits of pull requests in `repo` that are no longer open.
pub(super) fn prune(waits: &mut BTreeMap<String, Wait>, repo: &str, open: &BTreeSet<u64>) {
    let prefix = ledger_key(repo, 0);
    let prefix = prefix.trim_end_matches('0');
    waits.retain(|key, _| {
        key.strip_prefix(prefix)
            .is_none_or(|number| number.parse().is_ok_and(|number| open.contains(&number)))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(name: &str, id: u64) -> NamedCheck {
        NamedCheck {
            name: name.to_owned(),
            check_id: Some(id),
            run_id: None,
            observed_at: None,
        }
    }

    fn at(minute: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_800_000_000 + minute * 60, 0).expect("time")
    }

    fn unfinished(checks: &[NamedCheck]) -> Judgement {
        Judgement {
            unfinished: checks.to_vec(),
            ..Judgement::default()
        }
    }

    #[test]
    fn an_unfinished_check_holds_for_the_limit_and_a_rerun_or_new_head_starts_over() {
        let setting = MustNotBeRed::default();
        let mut waits = BTreeMap::new();
        let mut ask = |judgement: &Judgement, head: &str, minute: i64| {
            decide(
                judgement,
                &setting,
                &mut waits,
                "o/r#1".to_owned(),
                head,
                at(minute),
            )
        };
        let holds = Verdict::Hold("must_not_be_red_running:web".to_owned());
        let overdue = Verdict::Overdue("unfinished_not_waited_for:web".to_owned());
        let first = unfinished(&[check("web", 1)]);
        assert_eq!(ask(&first, "a", 0), holds);
        assert_eq!(ask(&first, "a", 29), holds);
        assert_eq!(ask(&first, "a", 30), overdue);
        // A rerun is a new observation: the time the first run took is not its.
        let rerun = unfinished(&[check("web", 2)]);
        assert_eq!(ask(&rerun, "a", 31), holds);
        assert_eq!(ask(&rerun, "a", 61), overdue);
        assert_eq!(ask(&rerun, "b", 62), holds);
        // One that started later still holds the head.
        let both = unfinished(&[check("ios", 3), check("web", 2)]);
        assert_eq!(
            ask(&both, "b", 92),
            Verdict::Hold("must_not_be_red_running:ios|web".to_owned())
        );
        // A clock that went back starts the wait over instead of extending it.
        assert_eq!(ask(&rerun, "b", 10), holds);
        assert_eq!(ask(&rerun, "b", 40), overdue);
    }

    #[test]
    fn a_red_check_outranks_the_wait_and_names_stay_one_token() {
        let mut waits = BTreeMap::new();
        let judgement = Judgement {
            red: vec![check("ios (arm64, x86_64)", 1)],
            unfinished: vec![check("web", 2)],
        };
        for minute in [0, 500] {
            assert_eq!(
                decide(
                    &judgement,
                    &MustNotBeRed::default(),
                    &mut waits,
                    "o/r#1".to_owned(),
                    "a",
                    at(minute)
                ),
                Verdict::Hold("must_not_be_red:ios_(arm64__x86_64)".to_owned())
            );
        }
    }

    #[test]
    fn waits_of_closed_pull_requests_are_forgotten() {
        let mut waits = ["o/r#1", "o/r#2", "o/r2#2"]
            .map(|key| (key.to_owned(), Wait::default()))
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        prune(&mut waits, "O/R", &BTreeSet::from([1]));
        assert_eq!(waits.keys().collect::<Vec<_>>(), ["o/r#1", "o/r2#2"]);
    }
}
