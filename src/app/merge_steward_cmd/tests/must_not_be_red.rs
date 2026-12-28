//! `[auto_merge] must_not_be_red` through the real enqueue path: a check that
//! is not required keeps an approved head out of the merge queue while it is
//! red, holds it for a bounded time while it is unfinished, and does nothing
//! when it is absent, green or not named.
use super::ejection_guards::script;
use super::*;
use crate::app::merge_steward_cmd::blocked_on::{GateRead, RowFacts, classify};
use crate::app::merge_steward_cmd::must_not_be_red::Wait;
use crate::app::merge_steward_cmd::next_action::{RowContext, for_row};
use crate::app::merge_steward_cmd::pr_mutations::mutate_pr;
use crate::app::merge_steward_cmd::scheduling_loop::{LoopState, state_for};
use crate::merge_steward::EjectionGuards;
use crate::merge_steward::{StewardCheck, StewardCheckSource, StewardJob};

const NAMED: &str = "[auto_merge]\nmust_not_be_red = [\"web view\", \"ios\"]\n";
const LINK: &str = "https://github.com/owner/repo/actions/runs/5/job/9";

fn guards(config: &str) -> EjectionGuards {
    EjectionGuards::from_table(&config.parse().expect("config"), true)
}

/// The `web view` check with this id, status and conclusion, as `gh pr view`
/// lists it.
fn web(id: u64, status: &str, conclusion: &str) -> serde_json::Value {
    serde_json::json!({
        "__typename": "CheckRun", "name": "web view",
        "status": status.to_uppercase(), "conclusion": conclusion.to_uppercase(),
        "detailsUrl": format!("https://github.com/owner/repo/actions/runs/5/job/{id}"),
        "startedAt": "2026-11-06T09:00:00Z",
    })
}

/// A fake `gh` that lists `seen` on the first read of the pull request and
/// `live` on every later one.
fn fake(
    temp: &tempfile::TempDir,
    seen: &[serde_json::Value],
    live: &[serde_json::Value],
) -> String {
    let body = script(&temp.path().join("calls"), "", &["a.cpp"], &[], "success");
    let (before, rest) = body.split_once("  \"pr view \"*)\n").expect("pr view");
    let (answer, after) = rest.split_once(";;\n").expect("answer");
    let listing = |checks: &[serde_json::Value]| {
        checks.iter().fold(answer.to_owned(), |answer, check| {
            answer.replace(
                r#""statusCheckRollup":["#,
                &format!(r#""statusCheckRollup":[{check},"#),
            )
        })
    };
    format!(
        "{before}  *\"actions/runs/5/jobs?filter=all\"*) cat '{jobs}' ;;\n  \"pr view \"*)\n if [ -e '{marker}' ]; then {}; else touch '{marker}'; {}; fi ;;\n{after}",
        listing(live).trim(),
        listing(seen).trim(),
        marker = temp.path().join("viewed").display(),
        jobs = temp.path().join("jobs").display(),
    )
}

struct Pass {
    mutation: Option<String>,
    error: Option<String>,
    enqueued: bool,
    blocked_on: String,
    detail: Option<String>,
    next_action: String,
    calls: String,
}

fn pr_with(checks: &[serde_json::Value]) -> ObservedPr {
    let mut pr = ready_pr();
    let listed = parse_pr(
        &serde_json::json!({
            "id": "PR_kw", "number": 42, "state": "OPEN", "isDraft": false,
            "baseRefName": "main", "headRefOid": pr.fact.head_sha, "headRefName": "feature",
            "mergeStateStatus": "CLEAN", "autoMergeRequest": null, "labels": [],
            "statusCheckRollup": checks,
        }),
        &BTreeMap::new(),
    )
    .expect("pull request");
    pr.fact.checks.extend(listed.fact.checks);
    pr
}

/// One apply pass over PR 42. `seen` is what the pass's own observation of
/// the head holds, `live` what the final read returns.
fn pass(
    config: &str,
    seen: &[serde_json::Value],
    live: &[serde_json::Value],
    ledger: &mut StewardLedger,
) -> Pass {
    pass_with_attempts(config, seen, live, Some(&[]), ledger)
}

/// The same, with the attempts (id, status, conclusion) the workflow run of
/// `web view` lists, or `None` when that read fails.
fn pass_with_attempts(
    config: &str,
    seen: &[serde_json::Value],
    live: &[serde_json::Value],
    attempts: Option<&[(u64, &str, &str)]>,
    ledger: &mut StewardLedger,
) -> Pass {
    let temp = tempfile::tempdir().expect("temp");
    if let Some(attempts) = attempts {
        let jobs = attempts
            .iter()
            .map(|(id, status, conclusion)| {
                serde_json::json!({
                    "id": id, "name": "web view", "status": status,
                    "conclusion": (!conclusion.is_empty()).then_some(conclusion),
                })
            })
            .collect::<Vec<_>>();
        let listed = serde_json::json!({ "jobs": jobs }).to_string();
        fs::write(temp.path().join("jobs"), listed).expect("jobs");
    }
    let log = temp.path().join("calls");
    let actions = fake_gh(&temp, &fake(&temp, seen, live));
    let pr = pr_with(seen);
    let observation = observation_for(pr.clone(), true);
    let control = mutation_control(&temp, "studio", "studio");
    let ledger_path = temp.path().join("ledger.json");
    let mut context = mutation_apply_context(&actions, &observation, &ledger_path, &control);
    let guards = guards(config);
    context.ejection_guards = guards.clone();
    let mut policy = queue_policy();
    policy.ejection_guards = guards;
    let (mutation, error) = mutate_pr(
        &context,
        &pr,
        &policy,
        &StewardDecision::ArmMergeQueue,
        ledger,
    );
    // The row is reported from the pass's own observation.
    let (stall, _) = classify(
        &RowFacts {
            pr: &pr.fact,
            decision: &StewardDecision::ArmMergeQueue,
            mutation: mutation.as_deref(),
            error: error.as_deref(),
            approval: GateRead::Admits,
            enqueued_at: None,
            ejection: None,
        },
        &policy,
    );
    let next = for_row(
        &RowContext {
            repo: "owner/repo",
            base: "main",
            pr: &pr.fact,
            policy: &policy,
            error: None,
        },
        &stall,
    );
    let calls = fs::read_to_string(log).unwrap_or_default();
    Pass {
        enqueued: calls.contains("enqueuePullRequest"),
        next_action: serde_json::to_string(&next).expect("next action"),
        blocked_on: stall.blocked_on,
        detail: stall.blocked_detail,
        mutation,
        error,
        calls,
    }
}

fn once(config: &str, checks: &[serde_json::Value]) -> Pass {
    pass(config, checks, checks, &mut StewardLedger::default())
}

#[cfg(unix)]
#[test]
fn a_red_named_check_goes_to_the_repair_lane_with_its_name_and_link() {
    for conclusion in ["failure", "timed_out", "startup_failure", "action_required"] {
        let held = once(NAMED, &[web(9, "completed", conclusion)]);
        assert!(!held.enqueued, "{conclusion}: {}", held.calls);
        assert_eq!(held.error, None);
        assert_eq!(held.mutation.as_deref(), Some("must_not_be_red:web_view"));
        assert_eq!(held.blocked_on, "must_not_be_red:web_view");
        assert_eq!(held.detail.as_deref(), Some("web view (run 5)"));
        assert!(
            held.next_action.contains(r#""actor":"repair""#),
            "{}",
            held.next_action
        );
        assert!(held.next_action.contains(LINK), "{}", held.next_action);
        assert_eq!(
            state_for(&held.blocked_on, &StewardDecision::ArmMergeQueue, false),
            Some(LoopState::RequiredRed)
        );
        // Held after the approval read, before the rest of an admission.
        assert!(!held.calls.contains("stackEntry"), "{}", held.calls);
    }
}

#[cfg(unix)]
#[test]
fn a_check_that_turned_red_after_the_observation_is_caught_on_the_final_read() {
    let red = [web(9, "completed", "failure")];
    let held = pass(NAMED, &[], &red, &mut StewardLedger::default());
    assert!(!held.enqueued, "{}", held.calls);
    assert_eq!(held.mutation.as_deref(), Some("must_not_be_red:web_view"));
    assert_eq!(held.blocked_on, "must_not_be_red:web_view");
}

#[cfg(unix)]
#[test]
fn a_dry_run_reports_the_red_check_too() {
    let mut policy = queue_policy();
    policy.ejection_guards = guards(NAMED);
    let pr = pr_with(&[web(9, "completed", "failure")]);
    for (approval, want) in [
        (GateRead::Admits, "must_not_be_red:web_view"),
        // Whether it is approved is unknown: that comes first.
        (GateRead::Unread, "approval_unread"),
    ] {
        let (stall, _) = classify(
            &RowFacts {
                pr: &pr.fact,
                decision: &StewardDecision::ArmMergeQueue,
                mutation: None,
                error: None,
                approval,
                enqueued_at: None,
                ejection: None,
            },
            &policy,
        );
        assert_eq!(stall.blocked_on, want);
    }
}

#[cfg(unix)]
#[test]
fn an_absent_green_or_skipped_named_check_has_no_effect() {
    for checks in [
        vec![],
        vec![web(9, "completed", "success")],
        vec![web(9, "completed", "skipped")],
        // A rerun that passed clears the red run it replaced.
        vec![
            web(9, "completed", "failure"),
            web(10, "completed", "success"),
        ],
    ] {
        let admitted = once(NAMED, &checks);
        assert!(admitted.enqueued, "{:?} {}", admitted.error, admitted.calls);
        assert_eq!(admitted.mutation.as_deref(), Some("enqueued"));
        assert_eq!(admitted.blocked_on, "admitted");
    }
    // And a rerun that failed is red again, whatever passed before it.
    let again = [
        web(9, "completed", "success"),
        web(10, "completed", "failure"),
    ];
    assert!(!once(NAMED, &again).enqueued);
}

#[cfg(unix)]
#[test]
fn a_base_that_names_no_check_behaves_as_before() {
    for config in ["", "[auto_merge]\nmust_not_be_red = []\n"] {
        for checks in [web(9, "completed", "failure"), web(9, "queued", "")] {
            let mut ledger = StewardLedger::default();
            let admitted = pass(
                config,
                std::slice::from_ref(&checks),
                std::slice::from_ref(&checks),
                &mut ledger,
            );
            assert!(admitted.enqueued, "{:?} {}", admitted.error, admitted.calls);
            assert_eq!(admitted.mutation.as_deref(), Some("enqueued"));
            assert_eq!(admitted.blocked_on, "admitted");
            assert!(ledger.must_not_be_red_waits.is_empty());
        }
    }
}

/// A list that does not parse is not an empty list: which checks matter is
/// unknown, so nothing is enqueued, green heads included.
#[cfg(unix)]
#[test]
fn a_list_that_does_not_parse_admits_nothing() {
    for list in ["\"web view\"", "[\"web view\", 3]", "[\"\"]"] {
        let config = format!("[auto_merge]\nmust_not_be_red = {list}\n");
        for conclusion in ["failure", "success"] {
            let held = once(&config, &[web(9, "completed", conclusion)]);
            assert!(!held.enqueued, "{list} {conclusion}: {}", held.calls);
            assert_eq!(held.mutation, None);
            assert!(
                held.error
                    .is_some_and(|error| error.contains("must_not_be_red")),
                "{list}"
            );
            assert_eq!(held.blocked_on, "steward_error");
        }
    }
}

#[test]
fn the_backstop_is_not_offered_a_head_with_a_red_named_check() {
    use crate::app::merge_steward_cmd::must_not_be_red::may_offer;
    let offered = |config: &str, conclusion: &str| {
        let observation = observation_for(pr_with(&[web(9, "completed", conclusion)]), true);
        let mut policy = queue_policy();
        policy.ejection_guards = guards(config);
        may_offer(&observation, &policy, 42)
    };
    assert!(!offered(NAMED, "failure"));
    assert!(offered(NAMED, "success"));
    assert!(offered("", "failure"));
    assert!(!offered(
        "[auto_merge]\nmust_not_be_red = true\n",
        "success"
    ));
}

#[cfg(unix)]
#[test]
fn an_unfinished_named_check_waits_then_is_enqueued_and_named() {
    for (status, conclusion) in [
        ("queued", ""),
        ("in_progress", ""),
        ("completed", "cancelled"),
    ] {
        let checks = [web(9, status, conclusion)];
        let mut ledger = StewardLedger::default();
        let waiting = pass(NAMED, &checks, &checks, &mut ledger);
        assert!(!waiting.enqueued, "{status}: {}", waiting.calls);
        assert_eq!(waiting.error, None);
        assert_eq!(waiting.blocked_on, "must_not_be_red_running:web_view");
        let detail = waiting.detail.expect("detail");
        assert!(
            detail.contains("after") || detail.contains("30 minutes"),
            "{detail}"
        );
        assert!(
            waiting.next_action.contains(r#""actor":"ci""#),
            "{}",
            waiting.next_action
        );
        assert!(
            waiting.next_action.contains(LINK),
            "{}",
            waiting.next_action
        );

        // The wait survives the ledger file, and ends 30 minutes on.
        let mut saved = serde_json::to_value(&ledger.must_not_be_red_waits).expect("waits");
        let since = &mut saved["owner/repo#42"]["since"]["web view\t9"];
        assert!(since.is_string(), "{since}");
        *since = serde_json::json!(chrono::Utc::now() - chrono::Duration::minutes(31));
        ledger.must_not_be_red_waits =
            serde_json::from_value::<BTreeMap<String, Wait>>(saved).expect("waits");
        // The pass's own observation may not hold the check: the final read
        // decides, and the wait is not started over by the difference.
        for seen in [&checks[..], &[]] {
            let mut ledger = StewardLedger {
                must_not_be_red_waits: ledger.must_not_be_red_waits.clone(),
                ..StewardLedger::default()
            };
            let late = pass(NAMED, seen, &checks, &mut ledger);
            assert!(late.enqueued, "{status}: {:?} {}", late.error, late.calls);
            assert_eq!(
                late.mutation.as_deref(),
                Some("enqueued,unfinished_not_waited_for:web_view")
            );
            assert_eq!(late.blocked_on, "admitted");
        }
        // Red in the meantime: the time already waited admits nothing.
        let red = [web(9, "completed", "failure")];
        assert!(!pass(NAMED, &red, &red, &mut ledger).enqueued);
        // Being rerun: a new observation, a new wait.
        let rerun = [web(10, "in_progress", "")];
        let rerun = pass(NAMED, &rerun, &rerun, &mut ledger);
        assert!(!rerun.enqueued, "{}", rerun.calls);
        assert_eq!(rerun.blocked_on, "must_not_be_red_running:web_view");
    }
}

#[cfg(unix)]
#[test]
fn a_base_config_the_pass_could_not_read_is_read_again_before_an_enqueue() {
    let red = [web(9, "completed", "failure")];
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let base = fake(&temp, &red, &red);
    let listed = base.replace(
        "'arm_requires_head_approval = false'",
        "'arm_requires_head_approval = false' 'must_not_be_red = [\"web view\"]'",
    );
    assert_ne!(base, listed);
    let actions = fake_gh(&temp, &listed);
    let pr = pr_with(&red);
    let observation = observation_for(pr.clone(), true);
    let control = mutation_control(&temp, "studio", "studio");
    let ledger_path = temp.path().join("ledger.json");
    let mut context = mutation_apply_context(&actions, &observation, &ledger_path, &control);
    let unread = EjectionGuards {
        read_error: Some("HTTP 502".to_owned()),
        ..EjectionGuards::for_base(true)
    };
    context.ejection_guards = unread.clone();
    let mut policy = queue_policy();
    policy.ejection_guards = unread;
    let (mutation, _) = mutate_pr(
        &context,
        &pr,
        &policy,
        &StewardDecision::ArmMergeQueue,
        &mut StewardLedger::default(),
    );
    assert_eq!(mutation.as_deref(), Some("must_not_be_red:web_view"));
    let calls = fs::read_to_string(log).expect("calls");
    assert!(
        calls.contains("contents/.shipyard/config.toml?ref=main"),
        "{calls}"
    );
    assert!(!calls.contains("enqueuePullRequest"), "{calls}");
}

/// A ledger in which run 5's `web view` job `id` has held PR 42 for `minutes`.
fn waited(id: u64, minutes: i64) -> StewardLedger {
    let mut ledger = StewardLedger::default();
    let checks = [web(id, "queued", "")];
    pass(NAMED, &checks, &checks, &mut ledger);
    let mut saved = serde_json::to_value(&ledger.must_not_be_red_waits).expect("waits");
    saved["owner/repo#42"]["since"][format!("web view\t{id}")] =
        serde_json::json!(chrono::Utc::now() - chrono::Duration::minutes(minutes));
    ledger.must_not_be_red_waits = serde_json::from_value(saved).expect("waits");
    ledger
}

/// A rerun in the same workflow run replaces the failed job in what GitHub
/// lists for the head, so only the run's attempts still show the failure.
#[cfg(unix)]
#[test]
fn a_failure_stands_until_a_rerun_has_passed_however_long_that_is_pending() {
    let config = format!("{NAMED}must_not_be_red_wait_minutes = 20\n");
    let failed = (9, "completed", "failure");
    for (status, conclusion) in [
        ("queued", ""),
        ("in_progress", ""),
        ("completed", "cancelled"),
    ] {
        let rerun = (10, status, conclusion);
        let listed = [web(10, status, conclusion)];
        let ask = |minutes: i64, attempts: Option<&[(u64, &str, &str)]>| {
            pass_with_attempts(
                &config,
                &listed,
                &listed,
                attempts,
                &mut waited(10, minutes),
            )
        };
        // Within the limit the head waits, at no cost in reads.
        let early = ask(19, Some(&[failed, rerun]));
        assert_eq!(early.blocked_on, "must_not_be_red_running:web_view");
        assert!(!early.calls.contains("/jobs?"), "{}", early.calls);

        let held = ask(21, Some(&[failed, rerun]));
        assert!(!held.enqueued, "{status}: {}", held.calls);
        assert_eq!(held.error, None);
        assert_eq!(held.blocked_on, "must_not_be_red:web_view");
        assert_eq!(held.detail, None);
        assert!(
            held.next_action.contains(r#""actor":"repair""#)
                && held.next_action.contains("Check(s) web_view are red")
                && held.next_action.contains("actions/runs/5/job/10"),
            "{}",
            held.next_action
        );

        // Nothing failed, or a pass came after it: the limit applies.
        for attempts in [
            &[rerun][..],
            &[
                (7, "completed", "failure"),
                (8, "completed", "success"),
                rerun,
            ],
        ] {
            let late = ask(21, Some(attempts));
            assert!(late.enqueued, "{status}: {:?} {}", late.error, late.calls);
            assert_eq!(
                late.mutation.as_deref(),
                Some("enqueued,unfinished_not_waited_for:web_view")
            );
        }

        // Attempts that cannot be read rule nothing out.
        let unread = ask(21, None);
        assert!(!unread.enqueued, "{status}: {}", unread.calls);
        assert_eq!(unread.blocked_on, "steward_error");
        assert!(
            unread
                .error
                .is_some_and(|error| error.contains("earlier attempts of web view (run 5)"))
        );
    }
    // The rerun passed: nothing holds the head.
    let passed = [web(10, "completed", "success")];
    let admitted = pass(&config, &passed, &passed, &mut waited(10, 21));
    assert!(admitted.enqueued, "{:?} {}", admitted.error, admitted.calls);
    assert_eq!(admitted.mutation.as_deref(), Some("enqueued"));
}

/// A rerun in a workflow run of its own leaves the failed one listed.
#[cfg(unix)]
#[test]
fn a_failure_in_an_earlier_run_outlasts_a_pending_later_run() {
    let checks = [web(9, "completed", "failure"), web(10, "queued", "")];
    let held = pass(NAMED, &checks, &checks, &mut waited(10, 500));
    assert!(!held.enqueued, "{}", held.calls);
    assert_eq!(held.mutation.as_deref(), Some("must_not_be_red:web_view"));
    assert!(held.next_action.contains(LINK), "{}", held.next_action);
}

/// A non-terminal job must not clear an earlier failure just because it has a
/// clearing conclusion value in malformed or inconsistent API data.
#[cfg(unix)]
#[test]
fn an_unfinished_job_with_a_clearing_conclusion_does_not_clear_a_failure() {
    let config = format!("{NAMED}must_not_be_red_wait_minutes = 20\n");
    let listed = [web(10, "queued", "")];
    let attempts = [(9, "completed", "failure"), (10, "queued", "success")];
    let held = pass_with_attempts(
        &config,
        &listed,
        &listed,
        Some(&attempts),
        &mut waited(10, 21),
    );
    assert!(!held.enqueued, "{}", held.calls);
    assert_eq!(held.error, None);
    assert_eq!(held.blocked_on, "must_not_be_red:web_view");
    assert_eq!(held.detail, None);
}

#[test]
fn unfinished_observations_include_older_workflow_runs() {
    let check = |run_id: u64, check_id: u64, status: &str, conclusion: &str| StewardCheck {
        name: "web view".to_owned(),
        source: StewardCheckSource::CheckRun,
        app_id: None,
        status: status.to_owned(),
        conclusion: (!conclusion.is_empty()).then(|| conclusion.to_owned()),
        run_id: Some(run_id),
        observed_at: None,
        check_id: Some(check_id),
        description: None,
    };
    let checks = [
        check(4, 9, "completed", "cancelled"),
        check(5, 10, "queued", ""),
    ];
    let observations = crate::app::merge_steward_cmd::must_not_be_red::unfinished_observations(
        "web view", &checks,
    );
    assert_eq!(
        observations
            .iter()
            .filter_map(|check| check.run_id)
            .collect::<Vec<_>>(),
        vec![5, 4]
    );
    let jobs = [StewardJob {
        id: 8,
        name: "web view".to_owned(),
        status: "completed".to_owned(),
        conclusion: Some("failure".to_owned()),
        labels: Vec::new(),
        runner_name: None,
    }];
    let (failure, cleared) =
        crate::app::merge_steward_cmd::must_not_be_red::attempt_state(&observations[1], &jobs);
    assert!(failure.is_some());
    assert!(!cleared);
}

/// Checks that cannot be read on the final read rule nothing out, whatever the
/// pass saw before.
#[cfg(unix)]
#[test]
fn a_head_whose_checks_cannot_be_read_is_not_enqueued() {
    let green = [web(9, "completed", "success")];
    for readable in [true, false] {
        let temp = tempfile::tempdir().expect("temp");
        let log = temp.path().join("calls");
        let mut body = fake(&temp, &green, &green);
        if !readable {
            let (before, answer) = body.split_once("  \"pr view \"*)\n").expect("pr view");
            let (_, after) = answer.split_once(";;\n").expect("answer");
            body = format!("{before}  \"pr view \"*) echo 'HTTP 502' >&2; exit 1 ;;\n{after}");
        }
        let actions = fake_gh(&temp, &body);
        let pr = pr_with(&green);
        let observation = observation_for(pr.clone(), true);
        let control = mutation_control(&temp, "studio", "studio");
        let ledger_path = temp.path().join("ledger.json");
        let mut context = mutation_apply_context(&actions, &observation, &ledger_path, &control);
        context.ejection_guards = guards(NAMED);
        let mut policy = queue_policy();
        policy.ejection_guards = guards(NAMED);
        let (mutation, error) = mutate_pr(
            &context,
            &pr,
            &policy,
            &StewardDecision::ArmMergeQueue,
            &mut StewardLedger::default(),
        );
        let calls = fs::read_to_string(log).expect("calls");
        assert_eq!(calls.contains("enqueuePullRequest"), readable, "{calls}");
        assert_eq!(mutation.as_deref(), readable.then_some("enqueued"));
        assert_eq!(
            error.is_some_and(|error| error.contains("read failed") && error.contains("HTTP 502")),
            !readable
        );
    }
}

/// The pass report carries the setting the pass read, so an operator can see
/// that a base's list is live before any head is held on it.
#[cfg(unix)]
#[test]
fn the_pass_report_shows_the_setting_it_read_from_the_base() {
    let report = |config: &str| {
        let temp = tempfile::tempdir().expect("temp");
        let served = temp.path().join("config.toml");
        fs::write(&served, config).expect("config");
        let actions = fake_gh(
            &temp,
            &format!(
                "# CONFIG_ERROR: this fixture serves its own policy file\ncase \"$*\" in\n *\"contents/.shipyard/config.toml\"*) cat '{}' ;;\n *) echo 'not served' >&2; exit 1 ;;\nesac\n",
                served.display()
            ),
        );
        let mut observation = observation_for(ready_pr(), true);
        observation.prs.clear();
        let mut args = super::api_budget::apply_args();
        args.apply = false;
        let (report, ..) = apply_repo_plan(
            &actions,
            &args,
            &observation,
            &temp.path().join("ledger.json"),
            &mut StewardLedger::default(),
            0,
            None,
            None,
        );
        serde_json::to_value(&report).expect("report")
    };
    let read = report(&format!("{NAMED}must_not_be_red_wait_minutes = 20\n"));
    assert_eq!(
        read["must_not_be_red"],
        serde_json::json!({"checks": ["web view", "ios"], "wait_minutes": 20})
    );
    let unreadable = report("[auto_merge]\nmust_not_be_red = \"web view\"\n");
    assert_eq!(unreadable["must_not_be_red"]["checks_unreadable"], true);
    assert!(report("").get("must_not_be_red").is_none());
}
