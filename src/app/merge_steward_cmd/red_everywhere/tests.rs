use std::collections::BTreeMap;

use super::*;
use crate::app::merge_steward_cmd::ObservedPr;
use crate::app::merge_steward_cmd::blocked_on::Stall;
use crate::app::merge_steward_cmd::infra_rerun::Record;
use crate::app::merge_steward_cmd::next_action::{Actor, NextAction};
use crate::merge_steward::{
    CapacityPreemptionPolicy, RequiredCheck, StewardCheck, StewardCheckSource, StewardDecision,
    StewardPullRequest,
};

const CHECK: &str = "Enforce version & skill sync";
const T0: i64 = 1_794_500_000;

fn head(pr: u64) -> String {
    format!("{:040x}", 0xb000 + pr)
}

fn red(pr: u64, tests: &[&str]) -> Red {
    Red {
        pr,
        head: head(pr),
        check: CHECK.to_owned(),
        tests: tests.iter().map(|test| (*test).to_owned()).collect(),
    }
}

fn failed(name: &str, run_id: u64) -> StewardCheck {
    StewardCheck {
        name: name.to_owned(),
        source: StewardCheckSource::CheckRun,
        app_id: Some(15_368),
        status: "COMPLETED".to_owned(),
        conclusion: Some("FAILURE".to_owned()),
        run_id: Some(run_id),
        completed_at: None,
        observed_at: None,
        check_id: Some(run_id * 10),
        description: None,
    }
}

fn observed(number: u64, head_sha: String, checks: Vec<StewardCheck>) -> ObservedPr {
    ObservedPr {
        node_id: format!("PR_{number}"),
        owner: None,
        fact: StewardPullRequest {
            number,
            changed_files: None,
            commit_count: None,

            head_sha,
            head_branch: format!("feature-{number}"),
            author: Some("someone".to_owned()),
            draft: false,
            merge_state: "BLOCKED".to_owned(),
            auto_merge_active: false,
            queue_position: None,
            labels: Vec::new(),
            checks,
            created_at: None,
        },
        check_rollup_maybe_truncated: false,
    }
}

fn observation(prs: Vec<ObservedPr>) -> RepoObservation {
    RepoObservation {
        repo: "Generous-Corp/pulp".to_owned(),
        base: "main".to_owned(),
        allow_auto_merge: true,
        merge_queue: true,
        required_checks: [CHECK, "review-verdict"]
            .into_iter()
            .map(|context| RequiredCheck {
                context: context.to_owned(),
                app_id: Some(15_368),
            })
            .collect(),
        prs,
        runs: Vec::new(),
        merge_group_heads: BTreeMap::new(),
        merge_group_enqueued_at: BTreeMap::new(),
        base_sha: None,
        capacity_preemption_policy: CapacityPreemptionPolicy::for_repository("generous-corp/pulp"),
        preemption_error: None,
    }
}

fn report(number: u64) -> PrReport {
    PrReport {
        number,
        head_sha: head(number),
        decision: StewardDecision::RequiredFailed {
            contexts: vec![CHECK.to_owned()],
        },
        mutation: None,
        error: None,
        blocked: Stall {
            blocked_on: format!("required_failed:{CHECK}"),
            next_action: Some(NextAction {
                actor: Actor::Author,
                action: "Required check(s) failed on this head: fix, push once.".to_owned(),
                stop: false,
            }),
            ..Stall::default()
        },
        required_checks: Vec::new(),
    }
}

fn keys(
    groups: &BTreeMap<(String, Option<String>), BTreeMap<u64, String>>,
) -> Vec<(Option<String>, Vec<u64>)> {
    groups
        .iter()
        .map(|((_, test), members)| (test.clone(), members.keys().copied().collect()))
        .collect()
}

#[test]
fn three_prs_failing_the_same_test_form_one_group() {
    let groups = group(&[
        red(12147, &["import_validation_source_contracts"]),
        red(12152, &["import_validation_source_contracts"]),
        red(12160, &["import_validation_source_contracts", "other"]),
    ]);
    assert_eq!(
        keys(&groups),
        vec![(
            Some("import_validation_source_contracts".to_owned()),
            vec![12147, 12152, 12160]
        )]
    );
}

#[test]
fn two_prs_failing_the_same_test_do_not_group() {
    assert!(group(&[red(1, &["t"]), red(2, &["t"])]).is_empty());
}

#[test]
fn three_prs_failing_different_tests_do_not_group() {
    assert!(group(&[red(1, &["a"]), red(2, &["b"]), red(3, &["c"])]).is_empty());
}

#[test]
fn planted_negative_two_on_one_test_and_one_on_another_never_group() {
    assert!(group(&[red(1, &["a"]), red(2, &["a"]), red(3, &["b"])]).is_empty());
}

#[test]
fn heads_whose_tests_were_not_read_group_by_the_check_alone() {
    let groups = group(&[red(1, &[]), red(2, &[]), red(3, &[])]);
    assert_eq!(keys(&groups), vec![(None, vec![1, 2, 3])]);
    // An unread head never joins a named test's group.
    assert!(group(&[red(1, &["a"]), red(2, &["a"]), red(3, &[])]).is_empty());
}

fn three_red_prs() -> RepoObservation {
    observation(
        [12147_u64, 12152, 12160]
            .into_iter()
            .map(|n| observed(n, head(n), vec![failed(CHECK, n)]))
            .collect(),
    )
}

fn ledger_with_tests(obs: &RepoObservation, test: &str) -> StewardLedger {
    let mut ledger = StewardLedger::default();
    for pr in &obs.prs {
        ledger.infra_reruns.insert(
            record_key(&obs.repo, pr.fact.number, &pr.fact.head_sha, CHECK),
            Record {
                pr: pr.fact.number,
                check: CHECK.to_owned(),
                verdict: "declined".to_owned(),
                judged_check_id: pr.fact.checks.first().and_then(|check| check.check_id),
                tests: vec![test.to_owned()],
                ..Record::default()
            },
        );
    }
    ledger
}

#[test]
fn shadow_reports_the_episode_and_rewords_each_member_row_only() {
    let obs = three_red_prs();
    let mut ledger = ledger_with_tests(&obs, "due_soon_fixture");
    let reds = reds(&obs, &ledger, "review-verdict", &[]);
    let mut reports = vec![report(12147), report(12152), report(12160), report(99)];
    let status = run(Mode::Shadow, &obs, &reds, &mut ledger, &mut reports, T0);
    assert_eq!(status.mode, "shadow");
    assert_eq!(status.groups.len(), 1);
    let group = &status.groups[0];
    assert_eq!(
        (group.test.as_deref(), group.prs.clone(), group.new),
        (Some("due_soon_fixture"), vec![12147, 12152, 12160], true)
    );
    assert_eq!(group.first_seen, "2026-11-12T16:13:20Z");
    for row in &reports[..3] {
        let mark = row.blocked.red_everywhere.as_ref().expect("marked");
        assert!(
            !mark.repair_skip,
            "shadow never asks the repair lane to skip"
        );
        let next = row.blocked.next_action.as_ref().expect("next action");
        assert!(
            next.action
                .starts_with("Failing on 3 PRs with the same test"),
            "{}",
            next.action
        );
        assert!(next.action.contains("do not repair this PR"));
        assert_eq!(
            next.actor,
            Actor::Author,
            "the actor is unchanged in shadow"
        );
        assert_eq!(
            row.blocked.blocked_on,
            format!("required_failed:{CHECK}"),
            "blocked_on is unchanged"
        );
    }
    assert!(reports[3].blocked.red_everywhere.is_none());
    // Shadow never holds an enqueue.
    assert_eq!(
        held(Mode::Shadow, &ledger, &obs.repo, 12147, &head(12147)),
        None
    );
    // The next pass reports the same episode with its first sighting.
    let again = run(
        Mode::Shadow,
        &obs,
        &reds,
        &mut ledger,
        &mut reports,
        T0 + 300,
    );
    assert_eq!(
        (again.groups[0].new, again.groups[0].first_seen.as_str()),
        (false, "2026-11-12T16:13:20Z")
    );
}

#[test]
fn enforce_holds_unchanged_heads_and_marks_repair_skip() {
    let obs = three_red_prs();
    let mut ledger = ledger_with_tests(&obs, "due_soon_fixture");
    let reds = reds(&obs, &ledger, "review-verdict", &[]);
    let mut reports = vec![report(12147), report(12152), report(12160)];
    run(Mode::Enforce, &obs, &reds, &mut ledger, &mut reports, T0);
    assert!(reports.iter().all(|row| {
        row.blocked
            .red_everywhere
            .as_ref()
            .is_some_and(|mark| mark.repair_skip)
    }));
    assert_eq!(
        held(Mode::Enforce, &ledger, &obs.repo, 12147, &head(12147)),
        Some(CHECK.to_owned())
    );
    // A new head is never held.
    assert_eq!(
        held(Mode::Enforce, &ledger, &obs.repo, 12147, &head(1)),
        None
    );
}

#[test]
fn a_pr_whose_head_changed_after_the_failure_leaves_the_group() {
    let obs = three_red_prs();
    let mut ledger = ledger_with_tests(&obs, "due_soon_fixture");
    let reds_now = reds(&obs, &ledger, "review-verdict", &[]);
    let mut reports = vec![report(12147), report(12152), report(12160)];
    run(
        Mode::Enforce,
        &obs,
        &reds_now,
        &mut ledger,
        &mut reports,
        T0,
    );
    // #12160 pushes a new head that is green: two remain, so the episode ends.
    let mut moved = three_red_prs();
    moved.prs[2] = observed(12160, head(7), Vec::new());
    let reds_later = reds(&moved, &ledger, "review-verdict", &[]);
    let mut reports = vec![report(12147), report(12152), report(12160)];
    let status = run(
        Mode::Enforce,
        &moved,
        &reds_later,
        &mut ledger,
        &mut reports,
        T0 + 300,
    );
    assert!(status.groups.is_empty());
    assert!(
        reports
            .iter()
            .all(|row| row.blocked.red_everywhere.is_none())
    );
    assert!(
        ledger.red_everywhere.is_empty(),
        "an episode no longer seen is dropped"
    );
    assert_eq!(
        held(Mode::Enforce, &ledger, &moved.repo, 12147, &head(12147)),
        None
    );
}

#[test]
fn a_new_red_head_does_not_inherit_the_old_heads_tests() {
    let obs = three_red_prs();
    let ledger = ledger_with_tests(&obs, "due_soon_fixture");
    let mut moved = three_red_prs();
    moved.prs[2] = observed(12160, head(7), vec![failed(CHECK, 77)]);
    let reds = reds(&moved, &ledger, "review-verdict", &[]);
    assert_eq!(
        reds.iter()
            .find(|red| red.pr == 12160)
            .map(|red| red.tests.len()),
        Some(0)
    );
    assert!(
        group(&reds).is_empty(),
        "two on the test and one unread do not group"
    );
}

#[test]
fn mode_off_produces_nothing_and_forgets_episodes() {
    let obs = three_red_prs();
    let mut ledger = ledger_with_tests(&obs, "due_soon_fixture");
    let reds = reds(&obs, &ledger, "review-verdict", &[]);
    let mut reports = vec![report(12147), report(12152), report(12160)];
    run(Mode::Shadow, &obs, &reds, &mut ledger, &mut reports, T0);
    let mut reports = vec![report(12147), report(12152), report(12160)];
    let status = run(Mode::Off, &obs, &reds, &mut ledger, &mut reports, T0 + 60);
    assert_eq!((status.mode.as_str(), status.groups.len()), ("off", 0));
    assert!(
        reports
            .iter()
            .all(|row| row.blocked.red_everywhere.is_none())
    );
    assert!(ledger.red_everywhere.is_empty());
}

#[test]
fn the_approval_context_never_groups() {
    let obs = observation(
        [1_u64, 2, 3]
            .into_iter()
            .map(|n| observed(n, head(n), vec![failed("review-verdict", n)]))
            .collect(),
    );
    assert!(reds(&obs, &StewardLedger::default(), "review-verdict", &[]).is_empty());
}

#[test]
fn the_base_config_sets_the_mode_and_defaults_to_shadow() {
    use crate::merge_steward::EjectionGuards;
    let table = |raw: &str| raw.parse::<toml::Table>().expect("toml");
    assert_eq!(
        EjectionGuards::from_table(&toml::Table::new(), true).red_everywhere,
        Mode::Shadow
    );
    for (value, want) in [
        ("off", Mode::Off),
        ("enforce", Mode::Enforce),
        ("bogus", Mode::Shadow),
    ] {
        let guards = EjectionGuards::from_table(
            &table(&format!("[auto_merge]\nred_everywhere = \"{value}\"\n")),
            true,
        );
        assert_eq!(guards.red_everywhere, want, "{value}");
    }
}

fn status_failed(name: &str) -> StewardCheck {
    StewardCheck {
        name: name.to_owned(),
        source: StewardCheckSource::StatusContext,
        app_id: Some(15_368),
        status: "COMPLETED".to_owned(),
        conclusion: Some("FAILURE".to_owned()),
        run_id: None,
        completed_at: None,
        observed_at: None,
        check_id: None,
        description: None,
    }
}

#[test]
fn required_status_contexts_and_id_less_check_runs_still_group_by_check() {
    let mut id_less = failed(CHECK, 3);
    id_less.run_id = None;
    id_less.check_id = None;
    let obs = observation(vec![
        observed(1, head(1), vec![status_failed(CHECK)]),
        observed(2, head(2), vec![status_failed(CHECK)]),
        observed(3, head(3), vec![id_less]),
    ]);
    let reds = reds(&obs, &StewardLedger::default(), "review-verdict", &[]);
    assert_eq!(reds.len(), 3, "{reds:?}");
    assert_eq!(keys(&group(&reds)), vec![(None, vec![1, 2, 3])]);
}

#[test]
fn a_newer_run_on_the_same_head_does_not_reuse_an_older_runs_tests() {
    let obs = three_red_prs();
    let mut ledger = ledger_with_tests(&obs, "due_soon_fixture");
    // #12160's record judged an older job of the same check on the same head.
    let key = record_key(&obs.repo, 12160, &head(12160), CHECK);
    ledger
        .infra_reruns
        .get_mut(&key)
        .expect("record")
        .judged_check_id = Some(1);
    let reds = reds(&obs, &ledger, "review-verdict", &[]);
    let tests: Vec<usize> = reds.iter().map(|red| red.tests.len()).collect();
    assert_eq!(tests, vec![1, 1, 0]);
    assert!(
        group(&reds).is_empty(),
        "two on the stale test and one unread never form a false group"
    );
}

#[test]
fn observe_before_mutation_holds_a_new_episode_and_releases_a_recovered_head() {
    let obs = three_red_prs();
    let mut ledger = ledger_with_tests(&obs, "due_soon_fixture");
    // First sighting: held at once, with no rows marked yet.
    let reds_now = reds(&obs, &ledger, "review-verdict", &[]);
    let pass = observe(Mode::Enforce, &obs, &reds_now, &mut ledger, T0);
    assert_eq!(
        held(Mode::Enforce, &ledger, &obs.repo, 12147, &head(12147)),
        Some(CHECK.to_owned())
    );
    let mut reports = vec![report(12147)];
    pass.annotate(&mut reports, &BTreeMap::new());
    assert!(reports[0].blocked.red_everywhere.is_some());
    // The check re-runs green on the same heads of #12152 and #12160: the
    // next pass's observe prunes the episode before any enqueue reads it.
    let mut recovered = three_red_prs();
    for pr in &mut recovered.prs[1..] {
        pr.fact.checks[0].conclusion = Some("SUCCESS".to_owned());
    }
    let reds_later = reds(&recovered, &ledger, "review-verdict", &[]);
    observe(
        Mode::Enforce,
        &recovered,
        &reds_later,
        &mut ledger,
        T0 + 300,
    );
    for pr in [12147, 12152, 12160] {
        assert_eq!(
            held(Mode::Enforce, &ledger, &recovered.repo, pr, &head(pr)),
            None,
            "{pr}"
        );
    }
}

#[test]
fn a_member_that_pushed_a_new_head_leaves_the_episode_even_when_still_red_the_same_way() {
    let four = |moved: bool| {
        observation(
            [12147_u64, 12152, 12160, 12171]
                .into_iter()
                .map(|n| {
                    let h = if moved && n == 12171 {
                        head(7)
                    } else {
                        head(n)
                    };
                    observed(n, h, vec![failed(CHECK, n)])
                })
                .collect(),
        )
    };
    let before = four(false);
    let mut ledger = ledger_with_tests(&before, "due_soon_fixture");
    let reds_before = reds(&before, &ledger, "review-verdict", &[]);
    let mut rows = vec![report(12147), report(12152), report(12160), report(12171)];
    let status = run(
        Mode::Enforce,
        &before,
        &reds_before,
        &mut ledger,
        &mut rows,
        T0,
    );
    assert_eq!(status.groups[0].prs, vec![12147, 12152, 12160, 12171]);
    // #12171 pushes a new head that fails the same check with the same test.
    let after = four(true);
    let mut seeded = ledger_with_tests(&after, "due_soon_fixture");
    ledger.infra_reruns = std::mem::take(&mut seeded.infra_reruns);
    let reds_after = reds(&after, &ledger, "review-verdict", &[]);
    assert!(
        reds_after
            .iter()
            .any(|red| red.pr == 12171 && red.tests == ["due_soon_fixture"])
    );
    let mut rows = vec![report(12147), report(12152), report(12160), report(12171)];
    let status = run(
        Mode::Enforce,
        &after,
        &reds_after,
        &mut ledger,
        &mut rows,
        T0 + 300,
    );
    assert_eq!(
        status.groups[0].prs,
        vec![12147, 12152, 12160],
        "the moved member is not counted"
    );
    assert!(
        rows[3].blocked.red_everywhere.is_none(),
        "the moved member is not marked"
    );
    assert_eq!(
        rows[0].blocked.red_everywhere.as_ref().map(|mark| mark.prs),
        Some(3)
    );
    assert_eq!(
        held(Mode::Enforce, &ledger, &after.repo, 12171, &head(7)),
        None
    );
    assert_eq!(
        held(Mode::Enforce, &ledger, &after.repo, 12147, &head(12147)),
        Some(CHECK.to_owned())
    );
}

#[test]
fn an_episode_that_drops_under_three_unchanged_members_ends() {
    let obs = three_red_prs();
    let mut ledger = ledger_with_tests(&obs, "due_soon_fixture");
    let reds_now = reds(&obs, &ledger, "review-verdict", &[]);
    let mut rows = vec![report(12147), report(12152), report(12160)];
    run(Mode::Enforce, &obs, &reds_now, &mut ledger, &mut rows, T0);
    let mut moved = three_red_prs();
    moved.prs[2] = observed(12160, head(7), vec![failed(CHECK, 12160)]);
    let mut seeded = ledger_with_tests(&moved, "due_soon_fixture");
    ledger.infra_reruns = std::mem::take(&mut seeded.infra_reruns);
    let reds_later = reds(&moved, &ledger, "review-verdict", &[]);
    let mut rows = vec![report(12147), report(12152), report(12160)];
    let status = run(
        Mode::Enforce,
        &moved,
        &reds_later,
        &mut ledger,
        &mut rows,
        T0 + 300,
    );
    assert!(status.groups.is_empty());
    assert!(rows.iter().all(|row| row.blocked.red_everywhere.is_none()));
    assert!(ledger.red_everywhere.is_empty());
    assert_eq!(
        held(Mode::Enforce, &ledger, &moved.repo, 12147, &head(12147)),
        None
    );
}

/// Vellum #415, #418, #419, #423: `release-path-review` red on four pull
/// requests only because approvals are missing is reviewer throughput, never
/// a base-level episode. A genuine red check on three or more still groups.
#[test]
fn waiting_review_statuses_on_many_prs_are_never_a_base_level_episode() {
    let waiting = |number: u64| {
        let mut check = failed("release-path-review", number);
        check.source = StewardCheckSource::StatusContext;
        check.description = Some(format!(
            ".github/workflows/x.yml and 1 more: needs 2 counted APPROVEs of head {} from different signers and sessions; has 0",
            &head(number)[..12]
        ));
        check
    };
    let mut obs = observation(
        [415_u64, 418, 419, 423]
            .into_iter()
            .map(|n| observed(n, head(n), vec![waiting(n)]))
            .collect(),
    );
    obs.required_checks.push(RequiredCheck {
        context: "release-path-review".to_owned(),
        app_id: Some(15_368),
    });
    let ledger = StewardLedger::default();
    assert!(
        reds(&obs, &ledger, "review-verdict", &[]).is_empty(),
        "a waiting review status is never counted"
    );
    let real = three_red_prs();
    let groups = super::group(&reds(&real, &ledger, "review-verdict", &[]));
    assert_eq!(groups.len(), 1, "a genuine red check still groups");
}

/// A crashing review workflow is a base-level cause: a failing review CHECK
/// RUN, or a review status whose description is not a waiting shape (a crash
/// message), still counts toward the episode.
#[test]
fn a_crashing_review_check_or_unknown_review_status_still_groups() {
    let ledger = StewardLedger::default();
    let required = |obs: &mut RepoObservation, context: &str| {
        obs.required_checks.push(RequiredCheck {
            context: context.to_owned(),
            app_id: Some(15_368),
        });
    };
    // post-review-verdict as a failing check run on three PRs.
    let mut crashed_runs = observation(
        [1_u64, 2, 3]
            .into_iter()
            .map(|n| observed(n, head(n), vec![failed("post-review-verdict", n)]))
            .collect(),
    );
    required(&mut crashed_runs, "post-review-verdict");
    let groups = super::group(&reds(&crashed_runs, &ledger, "review-verdict", &[]));
    assert_eq!(groups.len(), 1, "a crashing review check run groups");
    // release-path-review as a status with a crash message on three PRs.
    let crash = |number: u64| {
        let mut check = failed("release-path-review", number);
        check.source = StewardCheckSource::StatusContext;
        check.description =
            Some("Traceback (most recent call last): KeyError 'codeowners'".to_owned());
        check
    };
    let mut crashed_status = observation(
        [4_u64, 5, 6]
            .into_iter()
            .map(|n| observed(n, head(n), vec![crash(n)]))
            .collect(),
    );
    required(&mut crashed_status, "release-path-review");
    let groups = super::group(&reds(&crashed_status, &ledger, "review-verdict", &[]));
    assert_eq!(
        groups.len(),
        1,
        "an unrecognised review status description groups"
    );
}

/// A waiting-shaped review status only leaves the count when its rule binds
/// an app and the status comes from that app. Under an unbound rule, or from
/// another app, it still groups.
#[test]
fn an_unbound_or_foreign_waiting_review_status_still_groups() {
    let ledger = StewardLedger::default();
    let waiting = |number: u64, app_id: Option<u64>| {
        let mut check = failed("release-path-review", number);
        check.source = StewardCheckSource::StatusContext;
        check.app_id = app_id;
        check.description = Some(format!(
            "x: needs 2 counted APPROVEs of head {} from different signers and sessions; has 0",
            &head(number)[..12]
        ));
        check
    };
    let observe = |rule_app: Option<u64>, status_app: Option<u64>| {
        let mut obs = observation(
            [1_u64, 2, 3]
                .into_iter()
                .map(|n| observed(n, head(n), vec![waiting(n, status_app)]))
                .collect(),
        );
        obs.required_checks.push(RequiredCheck {
            context: "release-path-review".to_owned(),
            app_id: rule_app,
        });
        obs
    };
    // Unbound rule: a waiting-shaped status anyone could post still groups.
    let unbound = observe(None, None);
    let groups = super::group(&reds(&unbound, &ledger, "review-verdict", &[]));
    assert_eq!(
        groups.len(),
        1,
        "an unbound status is never trusted to leave the count"
    );
    // Bound rule, status from another app: not the required context at all,
    // so it is neither a red nor a trusted wait.
    let foreign = observe(Some(15_368), Some(999));
    assert!(reds(&foreign, &ledger, "review-verdict", &[]).is_empty());
    assert!(!super::waiting_review_status(
        &foreign.prs[0].fact.checks[0],
        &head(1),
        "review-verdict",
        &foreign.required_checks,
    ));
}

/// Vellum #462, #506, #508: `release-path-review` red on three PRs, each with
/// its own "a HOLD names head <sha>", is three separate review outcomes, not
/// one failing test shared by three PRs. A real failing check still groups.
#[test]
fn hold_statuses_on_many_prs_are_never_a_base_level_episode() {
    let hold = |number: u64| {
        let mut check = failed("release-path-review", number);
        check.source = StewardCheckSource::StatusContext;
        check.description = Some(format!(
            ".github/workflows/x.yml and 6 more: a HOLD names head {} (comment {number})",
            &head(number)[..12]
        ));
        check
    };
    let mut obs = observation(
        [462_u64, 506, 508]
            .into_iter()
            .map(|n| observed(n, head(n), vec![hold(n)]))
            .collect(),
    );
    obs.required_checks.push(RequiredCheck {
        context: "release-path-review".to_owned(),
        app_id: Some(15_368),
    });
    let ledger = StewardLedger::default();
    assert!(
        reds(&obs, &ledger, "review-verdict", &[]).is_empty(),
        "a HOLD status is never counted"
    );
    let real = three_red_prs();
    assert_eq!(
        super::group(&reds(&real, &ledger, "review-verdict", &[])).len(),
        1,
        "a genuine failing check on three PRs still groups"
    );
}

/// Run one enforce pass over the three-PR episode with the given base verdict
/// for the check, and return the first member row.
fn row_with_base(base: Option<BaseCheck>) -> PrReport {
    row_with_base_action(base, None)
}

fn row_with_base_action(base: Option<BaseCheck>, action: Option<NextAction>) -> PrReport {
    let obs = three_red_prs();
    let mut ledger = ledger_with_tests(&obs, "due_soon_fixture");
    let reds = reds(&obs, &ledger, "review-verdict", &[]);
    let mut reports = vec![report(12147), report(12152), report(12160)];
    if action.is_some() {
        reports[0].blocked.next_action = action;
    }
    let pass = observe(Mode::Enforce, &obs, &reds, &mut ledger, T0);
    assert_eq!(pass.episode_checks(), BTreeSet::from([CHECK.to_owned()]));
    let verdicts: BTreeMap<String, BaseCheck> = base
        .map(|base| (CHECK.to_owned(), base))
        .into_iter()
        .collect();
    pass.annotate(&mut reports, &verdicts);
    reports.remove(0)
}

#[test]
fn shared_failure_with_a_red_base_says_wait() {
    let row = row_with_base(Some(BaseCheck::Red));
    let action = row.blocked.next_action.expect("next action").action;
    assert!(action.contains("same test"), "{action}");
    assert!(action.contains("do not repair this PR"), "{action}");
    assert!(action.contains("also failing"), "{action}");
    let mark = row.blocked.red_everywhere.expect("mark");
    assert_eq!((mark.base, mark.repair_skip), (BaseCheck::Red, true));
}

#[test]
fn shared_failure_with_a_green_base_says_repair_and_names_the_test() {
    let row = row_with_base(Some(BaseCheck::Green));
    let action = row.blocked.next_action.expect("next action").action;
    assert!(action.starts_with("Repair this PR"), "{action}");
    assert!(action.contains("due_soon_fixture"), "{action}");
    assert!(action.contains("3 PRs with the same test"), "{action}");
    assert!(action.contains("base tip is green"), "{action}");
    assert!(!action.contains("do not repair"), "{action}");
    let mark = row.blocked.red_everywhere.expect("mark");
    assert_eq!((mark.base, mark.repair_skip), (BaseCheck::Green, false));
}

#[test]
fn shared_failure_with_an_unreadable_base_keeps_the_cautious_text() {
    for base in [None, Some(BaseCheck::Unknown)] {
        let row = row_with_base(base);
        let action = row.blocked.next_action.expect("next action").action;
        assert!(action.contains("do not repair this PR"), "{action}");
        assert!(action.contains("could not be read"), "{action}");
        let mark = row.blocked.red_everywhere.expect("mark");
        assert_eq!((mark.base, mark.repair_skip), (BaseCheck::Unknown, true));
    }
}

#[test]
fn r1_hold_green_base_preserves_verified_derived_repair_advice() {
    let command = NextAction::derived_drift("Generous-Corp/pulp", 12147, &head(12147), 45);
    let row = row_with_base_action(Some(BaseCheck::Green), Some(command));
    let action = row.blocked.next_action.expect("derived advice").action;
    assert!(
        action.contains("shipyard apply-derived --pr 12147 --push"),
        "{action}"
    );
}

#[test]
fn r1_hold_reads_every_base_check_when_one_head_has_two_episodes() {
    use crate::app::merge_steward_cmd::cancellation::annotate_required_red_deadlines;
    use crate::merge_steward::StewardPolicy;

    let mut obs = three_red_prs();
    for context in ["Other check", "Independent check"] {
        obs.required_checks.push(RequiredCheck {
            context: context.to_owned(),
            app_id: Some(15_368),
        });
    }
    let completed = Some("2026-11-01T10:00:00Z".to_owned());
    let mut reds = Vec::new();
    for row in &mut obs.prs {
        let pr = row.fact.number;
        row.fact.checks.push(failed("Other check", pr + 400));
        for check in &mut row.fact.checks {
            check.completed_at.clone_from(&completed);
        }
        reds.push(red(pr, &["drift"]));
        reds.push(Red {
            check: "Other check".to_owned(),
            ..red(pr, &["second drift"])
        });
    }
    let mut ledger = StewardLedger::default();
    let pass = observe(Mode::Enforce, &obs, &reds, &mut ledger, T0);
    assert_eq!(
        pass.episode_checks(),
        BTreeSet::from([CHECK.to_owned(), "Other check".to_owned()])
    );
    let base = BTreeMap::from([
        (CHECK.to_owned(), BaseCheck::Red),
        ("Other check".to_owned(), BaseCheck::Red),
    ]);
    let policy = StewardPolicy {
        merge_queue: true,
        native_auto_merge: true,
        approval_context: "review-verdict".to_owned(),
        required_checks: obs.required_checks.clone(),
        opt_out_label: String::new(),
        provenance_blocking_labels: Vec::new(),
        managed_label: None,
        handoff_context: String::new(),
        max_transient_reruns: 0,
        ejection_guards: crate::merge_steward::EjectionGuards::default(),
    };
    let mut rows = [report(obs.prs[0].fact.number)];
    rows[0].blocked.blocked_on.push_str(",Other check");
    let episodes = pass.annotate(&mut rows, &base);
    annotate_required_red_deadlines(&obs, &policy, &ledger, &mut rows, &episodes, &base);
    let action = &rows[0]
        .blocked
        .next_action
        .as_ref()
        .expect("base action")
        .action;
    assert!(!action.starts_with("repair-deadline-exceeded"), "{action}");

    let mut independent = failed("Independent check", 405);
    independent.completed_at = completed;
    obs.prs[0].fact.checks.push(independent);
    rows[0].blocked.blocked_on.push_str(",Independent check");
    annotate_required_red_deadlines(&obs, &policy, &ledger, &mut rows, &episodes, &base);
    let action = &rows[0]
        .blocked
        .next_action
        .as_ref()
        .expect("independent action")
        .action;
    assert!(action.starts_with("repair-deadline-exceeded"), "{action}");
}

#[test]
fn r1_hold_review_wait_does_not_take_ownership_from_steward_retry() {
    use crate::app::merge_steward_cmd::cancellation::annotate_required_red_deadlines;
    use crate::merge_steward::StewardPolicy;

    let mut obs = three_red_prs();
    obs.required_checks.push(RequiredCheck {
        context: "release-path-review".to_owned(),
        app_id: Some(15368),
    });
    let pr = &mut obs.prs[0].fact;
    let number = pr.number;
    let mut waiting = failed("release-path-review", 75);
    waiting.source = StewardCheckSource::StatusContext;
    waiting.description = Some(format!(
        "x: needs 2 counted APPROVEs of head {} from different signers and sessions; has 0",
        &pr.head_sha[..12]
    ));
    let key = record_key(&obs.repo, number, &pr.head_sha, CHECK);
    let check_id = pr.checks[0].check_id;
    pr.checks.push(waiting);
    let mut ledger = StewardLedger::default();
    ledger.infra_reruns.insert(
        key,
        Record {
            verdict: "rerun".to_owned(),
            judged_check_id: check_id,
            last_rerun_epoch: Some(chrono::Utc::now().timestamp() - 10),
            ..Record::default()
        },
    );
    let policy = StewardPolicy {
        merge_queue: true,
        native_auto_merge: true,
        approval_context: "review-verdict".to_owned(),
        required_checks: obs.required_checks.clone(),
        opt_out_label: String::new(),
        provenance_blocking_labels: Vec::new(),
        managed_label: None,
        handoff_context: String::new(),
        max_transient_reruns: 0,
        ejection_guards: crate::merge_steward::EjectionGuards::default(),
    };
    let mut row = report(number);
    row.blocked.blocked_on.push_str(",release-path-review");
    annotate_required_red_deadlines(
        &obs,
        &policy,
        &ledger,
        std::slice::from_mut(&mut row),
        &RepoStatus::default(),
        &BTreeMap::new(),
    );
    let action = row.blocked.next_action.expect("retry owner");
    assert_eq!(action.actor, Actor::Steward, "{action:?}");
}

#[test]
fn a_shared_red_deadline_keeps_the_base_diagnosis() {
    use crate::app::merge_steward_cmd::cancellation::annotate_required_red_deadlines;
    use crate::merge_steward::StewardPolicy;

    let mut obs = three_red_prs();
    obs.prs[0].fact.checks[0].completed_at = Some("2026-11-01T10:00:00Z".to_owned());
    let policy = StewardPolicy {
        merge_queue: true,
        native_auto_merge: true,
        approval_context: "review-verdict".to_owned(),
        required_checks: obs.required_checks.clone(),
        opt_out_label: String::new(),
        provenance_blocking_labels: Vec::new(),
        managed_label: None,
        handoff_context: String::new(),
        max_transient_reruns: 0,
        ejection_guards: crate::merge_steward::EjectionGuards::default(),
    };
    for (base, has_deadline) in [(BaseCheck::Red, false), (BaseCheck::Unknown, true)] {
        let mut row = row_with_base(Some(base));
        annotate_required_red_deadlines(
            &obs,
            &policy,
            &StewardLedger::default(),
            std::slice::from_mut(&mut row),
            &RepoStatus::default(),
            &BTreeMap::new(),
        );
        let mut snapshot = serde_json::to_value(&row).expect("snapshot");
        snapshot["state"] = serde_json::Value::from("OPEN");
        let warning = crate::app::pr_cmd::repair_deadline_warning(&obs.repo, row.number, &snapshot);
        if has_deadline {
            let warning = warning.expect("overdue shared red warning");
            assert!(warning.contains("do not repair this PR"), "{warning}");
            assert!(
                warning.contains("Base health could not be read"),
                "{warning}"
            );
        } else {
            assert!(warning.is_none());
        }
        let action = row.blocked.next_action.expect("next action").action;
        assert_eq!(
            action.starts_with("repair-deadline-exceeded"),
            has_deadline,
            "{action}"
        );
        assert!(action.contains("do not repair this PR"), "{action}");
    }
}

#[test]
fn only_a_read_completed_passing_verdict_is_green() {
    use crate::base_health::fix_first::TipReading;
    let at = Some(chrono::DateTime::from_timestamp(T0, 0).expect("time"));
    let tip = |red, newest_at, error: Option<&str>| TipReading {
        red,
        newest_at,
        error: error.map(str::to_owned),
        ..TipReading::default()
    };
    assert_eq!(BaseCheck::from_tip(&tip(false, at, None)), BaseCheck::Green);
    assert_eq!(BaseCheck::from_tip(&tip(true, at, None)), BaseCheck::Red);
    assert_eq!(
        BaseCheck::from_tip(&tip(false, None, None)),
        BaseCheck::Unknown
    );
    assert_eq!(
        BaseCheck::from_tip(&tip(false, at, Some("boom"))),
        BaseCheck::Unknown
    );
}

#[test]
fn mixed_failure_advice_keeps_unknown_base_health_explicit() {
    let mut mark = RowMark {
        check: "macos".to_owned(),
        test: None,
        prs: 3,
        repair_skip: false,
        base: BaseCheck::Unknown,
    };
    let unknown = independent_advice(&mark, "owner/repo", 42);
    assert!(unknown.contains("Base health is unknown for macos"));
    assert!(unknown.contains("shipyard diagnose --pr 42 --repo owner/repo"));
    mark.base = BaseCheck::Red;
    assert!(independent_advice(&mark, "owner/repo", 42).contains("The base also fails macos"));
}
