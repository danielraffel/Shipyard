//! Dwell-time limits and the next-to-admit ranking inside a steward pass.
use std::cell::RefCell;

use super::*;
use crate::app::merge_steward_cmd::blocked_on::Stall;
use crate::app::merge_steward_cmd::carried_commits::{CommitList, OpenPr};
use crate::app::merge_steward_cmd::dwell_pass::{self, ActOutcome, DwellActs, DwellInput};
use crate::app::merge_steward_cmd::next_action::{Actor, NextAction};
use crate::merge_steward::dwell::{ActMode, Disposition, DwellPolicy, DwellState};
use crate::merge_steward::next_admit::Tier;

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const REPAIR_HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-11-09T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

#[test]
fn reviewer_hold_age_uses_hold_posted_timestamp() {
    let blocked = Stall {
        blocked_on: "held:review-verdict".to_owned(),
        since: Some(ago(75)),
        since_source: Some("hold_posted"),
        ..Stall::default()
    };
    assert_eq!(dwell_pass::hold_age_minutes(&blocked, now()), Some(75));
}

#[test]
fn hold_push_evidence_uses_the_observed_head_across_passes() {
    let temp = tempfile::tempdir().unwrap();
    let mut row = report(1, "held:review-verdict", Some(121));
    row.blocked.since_source = Some("hold_posted");
    row.blocked.hold_activity = Some(crate::app::merge_steward_cmd::blocked_on::HoldActivity {
        head: HEAD.to_owned(),
        repair_commented: Some(false),
        repair_check_comment: None,
        live_head: None,
    });
    row.mutation = Some("pushed_merge_main".to_owned());
    let mut pass = pass(
        &temp,
        vec![pr(1, Some("SUCCESS"), Some("FAILURE"), &[])],
        vec![row],
    );
    let mut ledger = established();
    let acts = FakeActs::default();
    let mut evidence = Vec::new();
    for (head, live_head, repair_commented) in [
        (HEAD, Some(HEAD), Some(false)),
        (HEAD, Some(REPAIR_HEAD), None),
        (REPAIR_HEAD, None, Some(false)),
        (HEAD, Some(HEAD), Some(true)),
        (HEAD, Some(HEAD), None),
    ] {
        pass.observation.prs[0].fact.head_sha = head.to_owned();
        let activity = pass.reports[0].blocked.hold_activity.as_mut().unwrap();
        activity.live_head = live_head.map(str::to_owned);
        activity.repair_commented = repair_commented;
        let dwell = pass.run(&mut ledger, &acts);
        evidence.push((
            dwell.fleet_rows[0]["hold_push_since"].clone(),
            dwell.holds_over_60_no_push,
        ));
        pass.reports[0].mutation = None;
        pass.now += chrono::Duration::minutes(5);
    }
    assert_eq!(
        evidence,
        vec![
            (json!(false), 1),
            (json!(true), 0),
            (json!(null), 0),
            (json!(true), 0),
            (json!(null), 0),
        ]
    );
}

fn stale_hold_pass(temp: &tempfile::TempDir) -> Pass<'_> {
    let mut row = report(1, "held:review-verdict", Some(121));
    row.blocked.since_source = Some("hold_posted");
    row.blocked.held_by = Some(crate::app::merge_steward_cmd::blocked_on::HeldBy {
        holder: "reviewer".to_owned(),
        record: "comment",
        id: Some(7),
    });
    pass(
        temp,
        vec![pr(1, Some("SUCCESS"), Some("FAILURE"), &[])],
        vec![row],
    )
}

#[test]
fn stale_hold_with_unknown_activity_keeps_its_age_and_route() {
    let temp = tempfile::tempdir().unwrap();
    let pass = stale_hold_pass(&temp);
    let mut ledger = established();
    let report = pass.run(&mut ledger, &FakeActs::default());
    assert_eq!(report.hold_age_max.as_deref(), Some("#1:121"));
    assert_eq!(report.holds_over_60_no_push, 0);
    assert_eq!(report.stale_holds, vec![1]);
    let row = &report.fleet_rows[0];
    assert_eq!(row["hold_age_minutes"], 121);
    assert_eq!(row["hold_push_since"], Value::Null);
    assert_eq!(row["stale_hold"], true);
    assert_eq!(row["next_action"]["actor"], "repair");
}

#[test]
fn reviewer_hold_verification_uses_its_exact_record_after_one_push() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = stale_hold_pass(&temp);
    pass.reports[0].blocked.hold_activity =
        Some(crate::app::merge_steward_cmd::blocked_on::HoldActivity {
            head: HEAD.to_owned(),
            repair_commented: Some(false),
            repair_check_comment: Some(7),
            live_head: Some(HEAD.to_owned()),
        });
    let report = pass.run(&mut established(), &FakeActs::default());
    let action = report.fleet_rows[0]["next_action"]["action"]
        .as_str()
        .unwrap();
    let push = action.find("push once").unwrap();
    let check = action
        .find("shipyard repair-check --repo owner/repo --pr 1 --expect-hold-comment 7")
        .unwrap();
    let comment = action.find("repaired:").unwrap();
    assert!(action.contains("https://github.com/owner/repo/pull/1#issuecomment-7"));
    assert!(action.contains("cited issue comment against the diff"));
    assert!(action.contains("Verify each fix independently"));
    assert!(action.contains("newer HOLDs, including formal reviews"));
    assert!(push < check && check < comment, "{action}");
    assert_eq!(action.matches("push once").count(), 1);
}

#[test]
fn hold_without_unchanged_comment_evidence_routes_to_manual_verification() {
    let temp = tempfile::tempdir().unwrap();
    for record in ["comment", "review"] {
        let mut pass = stale_hold_pass(&temp);
        let blocked = &mut pass.reports[0].blocked;
        blocked.held_by.as_mut().unwrap().record = record;
        blocked.hold_activity = Some(crate::app::merge_steward_cmd::blocked_on::HoldActivity {
            head: HEAD.to_owned(),
            repair_commented: Some(false),
            repair_check_comment: None,
            live_head: Some(HEAD.to_owned()),
        });
        let report = pass.run(&mut established(), &FakeActs::default());
        let json = serde_json::to_value(&report).unwrap();
        for row in [&report.fleet_rows[0], &json["overdue"][0]] {
            let action = row["next_action"]["action"].as_str().unwrap();
            assert!(
                action.contains("verify the original HOLD and its findings"),
                "{action}"
            );
            assert!(!action.contains("push once"), "{action}");
            assert!(!action.contains("repair-check"), "{action}");
            assert!(!action.contains("issuecomment-7"), "{action}");
        }
    }
}

#[test]
fn stale_hold_action_and_marker_reach_the_overdue_feed() {
    let temp = tempfile::tempdir().unwrap();
    let pass = stale_hold_pass(&temp);
    let mut ledger = established();
    let acts = FakeActs::default();
    let report = pass.run(&mut ledger, &acts);
    let repeated = pass.run(&mut ledger, &acts);
    assert_eq!(repeated.escalations_new, 0);
    let feed =
        std::fs::read_to_string(temp.path().join("state/steward-dwell/overdue.jsonl")).unwrap();
    let records: Vec<Value> = feed
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record["pr"], 1);
    assert_eq!(record["state"], "held");
    assert_eq!(record["head"], HEAD);
    assert_eq!(record["stale_hold"], true);
    assert_eq!(record["next_action"], report.fleet_rows[0]["next_action"]);
    assert_eq!(
        serde_json::to_value(&report).unwrap()["overdue"][0],
        *record
    );
}

#[test]
fn unverified_live_hold_head_withholds_push_and_repair_check() {
    for live_head in [None, Some("invalid".to_owned())] {
        let temp = tempfile::tempdir().unwrap();
        let mut pass = stale_hold_pass(&temp);
        pass.reports[0].blocked.hold_activity =
            Some(crate::app::merge_steward_cmd::blocked_on::HoldActivity {
                head: HEAD.to_owned(),
                repair_commented: Some(false),
                repair_check_comment: Some(7),
                live_head,
            });
        let report = pass.run(&mut established(), &FakeActs::default());
        let value = serde_json::to_value(&report).unwrap();
        for action in [
            &report.fleet_rows[0]["next_action"]["action"],
            &value["overdue"][0]["next_action"]["action"],
        ] {
            let action = action.as_str().unwrap();
            assert!(action.contains("verify the current head"), "{action}");
            assert!(!action.contains("push once"), "{action}");
            assert!(!action.contains("repair-check"), "{action}");
        }
    }
}

#[test]
fn same_head_hold_routes_push_only_for_an_open_live_pr() {
    use crate::app::merge_steward_cmd::blocked_on::{GateRecord, HELD_DETAIL};
    use crate::head_approval::HoldEvidence;

    let temp = tempfile::tempdir().unwrap();
    for (number, state, push) in [
        (json!(1), json!("OPEN"), true),
        (json!(2), json!("OPEN"), false),
        (Value::Null, json!("OPEN"), false),
        (json!(1), json!("CLOSED"), false),
        (json!(1), json!("MERGED"), false),
        (json!(1), Value::Null, false),
    ] {
        let mut pass = stale_hold_pass(&temp);
        let blocked = &mut pass.reports[0].blocked;
        blocked.blocked_detail = Some(HELD_DETAIL.to_owned());
        let queue = json!({"data": {"repository": {"pullRequest": {
            "number": number, "state": state, "headRefOid": HEAD
        }}}});
        let mut queue = queue;
        if number.is_null() {
            queue["data"]["repository"]["pullRequest"]
                .as_object_mut()
                .unwrap()
                .remove("number");
        }
        GateRecord::new(1, HEAD, None, &queue, false)
            .with_hold(Some(HoldEvidence {
                head: HEAD.to_owned(),
                repair_commented: Some(false),
                repair_check_comment: Some(7),
                ledger_posted_at: None,
            }))
            .annotate_hold(blocked);
        let report = pass.run(&mut established(), &FakeActs::default());
        let value = serde_json::to_value(&report).unwrap();
        for row in [&report.fleet_rows[0], &value["overdue"][0]] {
            let action = row["next_action"]["action"].as_str().unwrap();
            assert_eq!(action.contains("push once"), push, "{state}: {action}");
            assert_eq!(action.contains("repair-check"), push, "{state}: {action}");
        }
    }
}

#[test]
fn moved_hold_head_withholds_push_in_fleet_and_overdue_actions() {
    let temp = tempfile::tempdir().unwrap();
    for live_head in [Some(REPAIR_HEAD.to_owned()), None] {
        let mut pass = stale_hold_pass(&temp);
        let inspection = if live_head.is_none() {
            REPAIR_HEAD.clone_into(&mut pass.observation.prs[0].fact.head_sha);
            "verify the current head"
        } else {
            "Inspect the current head"
        };
        pass.reports[0].blocked.hold_activity =
            Some(crate::app::merge_steward_cmd::blocked_on::HoldActivity {
                head: HEAD.to_owned(),
                repair_commented: Some(false),
                repair_check_comment: Some(7),
                live_head,
            });
        let report = pass.run(&mut established(), &FakeActs::default());
        let value = serde_json::to_value(&report).unwrap();
        for action in [
            &report.fleet_rows[0]["next_action"]["action"],
            &value["overdue"][0]["next_action"]["action"],
        ] {
            let action = action.as_str().unwrap();
            assert!(action.contains(inspection), "{action}");
            assert!(!action.contains("push once"), "{action}");
        }
    }
}

#[test]
fn missing_pr_owner_does_not_route_repair_to_reviewer() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = stale_hold_pass(&temp);
    pass.observation.prs[0].owner = None;
    pass.observation.prs[0].fact.author = Some("unverified-author".to_owned());
    let report = pass.run(&mut established(), &FakeActs::default());
    let action = report.fleet_rows[0]["next_action"]["action"]
        .as_str()
        .unwrap();
    assert!(action.starts_with("the PR owner,"), "{action}");
}

fn ago(minutes: i64) -> String {
    (now() - chrono::Duration::minutes(minutes)).to_rfc3339()
}

fn check(name: &str, status: &str, conclusion: Option<&str>, run: u64) -> Value {
    json!({"__typename": "CheckRun", "name": name, "status": status,
           "conclusion": conclusion, "completedAt": "2026-11-09T11:00:00Z",
           "detailsUrl": format!("https://github.com/owner/repo/actions/runs/{run}")})
}

/// `macos` and `review-verdict` in the given states.
fn pr(number: u64, macos: Option<&str>, verdict: Option<&str>, labels: &[&str]) -> ObservedPr {
    let mut rollup = Vec::new();
    match macos {
        Some("PENDING") => rollup.push(check("macos", "IN_PROGRESS", None, 100 + number)),
        Some(conclusion) => {
            rollup.push(check("macos", "COMPLETED", Some(conclusion), 100 + number));
        }
        None => {}
    }
    if let Some(conclusion) = verdict {
        rollup.push(check(
            "review-verdict",
            "COMPLETED",
            Some(conclusion),
            900 + number,
        ));
    }
    parse_pr(
        &json!({
            "id": format!("PR_{number}"), "number": number, "isDraft": false,
            "baseRefName": "main", "headRefOid": HEAD, "headRefName": format!("branch-{number}"),
            "mergeStateStatus": "CLEAN", "autoMergeRequest": null,
            "author": {"login": "app/shipyard-local"},
            "labels": labels.iter().map(|name| json!({"name": name})).collect::<Vec<_>>(),
            "statusCheckRollup": rollup,
        }),
        &BTreeMap::new(),
    )
    .expect("PR")
}

fn policy() -> StewardPolicy {
    StewardPolicy {
        required_checks: vec![
            RequiredCheck {
                context: "macos".to_owned(),
                app_id: None,
            },
            RequiredCheck {
                context: "review-verdict".to_owned(),
                app_id: None,
            },
        ],
        ..queue_policy()
    }
}

fn report(number: u64, token: &str, since_minutes: Option<i64>) -> PrReport {
    PrReport {
        number,
        head_sha: HEAD.to_owned(),
        decision: StewardDecision::ArmMergeQueue,
        mutation: None,
        error: None,
        blocked: Stall {
            blocked_on: token.to_owned(),
            since: since_minutes.map(ago),
            next_action: Some(NextAction {
                actor: Actor::Steward,
                action: format!("next for #{number}"),
                stop: false,
            }),
            ..Stall::default()
        },
        required_checks: Vec::new(),
    }
}

#[derive(Default)]
struct FakeActs {
    calls: RefCell<Vec<String>>,
    /// Dispatch reports a failure after its side effect was attempted.
    dispatch_fails: bool,
    /// The ledger file, read at the moment of each side effect.
    ledger_path: Option<std::path::PathBuf>,
    intent_on_disk: RefCell<Vec<bool>>,
    /// What a retrigger answers; done when unset.
    retrigger_outcome: Option<ActOutcome>,
}

impl DwellActs for FakeActs {
    fn rerun_verdict(&self, pr: &ObservedPr, _ledger: &StewardLedger) -> ActOutcome {
        if let Some(path) = &self.ledger_path {
            let saved = fs::read_to_string(path).unwrap_or_default();
            self.intent_on_disk
                .borrow_mut()
                .push(saved.contains("\"intent\""));
        }
        self.calls
            .borrow_mut()
            .push(format!("rerun #{}", pr.fact.number));
        ActOutcome::Done("re-ran".to_owned())
    }
    fn dispatch(&self, pr: &ObservedPr, workflows: &[String]) -> ActOutcome {
        self.calls.borrow_mut().push(format!(
            "dispatch #{} {}",
            pr.fact.number,
            workflows.join(",")
        ));
        if self.dispatch_fails {
            return ActOutcome::Failed("second workflow: HTTP 502".to_owned());
        }
        ActOutcome::Done("dispatched".to_owned())
    }
    fn retarget(&self, pr: &OpenPr) -> ActOutcome {
        self.calls
            .borrow_mut()
            .push(format!("retarget #{}", pr.number));
        ActOutcome::Done("retargeted".to_owned())
    }
    fn retrigger(&self, pr: &ObservedPr, _ledger: &StewardLedger) -> ActOutcome {
        self.calls
            .borrow_mut()
            .push(format!("retrigger #{}", pr.fact.number));
        self.retrigger_outcome
            .clone()
            .unwrap_or_else(|| ActOutcome::Done("closed and reopened".to_owned()))
    }
}

struct Pass<'a> {
    observation: RepoObservation,
    reports: Vec<PrReport>,
    dwell_policy: DwellPolicy,
    listing: Option<Vec<OpenPr>>,
    apply: bool,
    temp: &'a tempfile::TempDir,
    now: DateTime<Utc>,
    census: Option<&'a dyn Fn(DateTime<Utc>) -> Vec<StewardRun>>,
    autonomy: crate::app::merge_steward_cmd::autonomy_pass::Control,
}

impl Pass<'_> {
    fn run(&self, ledger: &mut StewardLedger, acts: &FakeActs) -> dwell_pass::DwellRepoReport {
        let policy = policy();
        let state_dir = self.temp.path().join("state");
        dwell_pass::run(
            &DwellInput {
                autonomy: &self.autonomy,
                observation: &self.observation,
                policy: &policy,
                dwell_policy: &self.dwell_policy,
                listing: self.listing.as_deref(),
                apply: self.apply,
                ledger_path: &self.temp.path().join("ledger.json"),
                state_dir: Some(&state_dir),
                now: self.now,
                deadline: None,
                completed_merge_group_runs: self.census,
            },
            &self.reports,
            ledger,
            acts,
        )
    }
}

/// A ledger for a repository the steward already tracks: its first pass
/// seeds the backlog silently.
fn established() -> StewardLedger {
    let mut ledger = StewardLedger::default();
    ledger
        .dwell
        .entry("owner/repo@main".to_owned())
        .or_default()
        .initialized = true;
    ledger
}

fn pass(temp: &tempfile::TempDir, prs: Vec<ObservedPr>, reports: Vec<PrReport>) -> Pass<'_> {
    let mut observation = observation_for(prs[0].clone(), true);
    observation.prs = prs;
    Pass {
        observation,
        reports,
        dwell_policy: DwellPolicy {
            act: ActMode::Apply,
            ..DwellPolicy::default()
        },
        listing: None,
        apply: true,
        temp,
        now: now(),
        census: None,
        autonomy: crate::app::merge_steward_cmd::autonomy_pass::Control::default(),
    }
}

#[test]
fn ranking_puts_stack_bases_then_approved_green_pending_and_review_and_names_one_action() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![
        pr(1, Some("SUCCESS"), Some("SUCCESS"), &[]),
        pr(2, Some("PENDING"), Some("SUCCESS"), &[]),
        pr(3, Some("SUCCESS"), None, &[]),
        pr(4, Some("SUCCESS"), Some("SUCCESS"), &[]),
        pr(5, Some("PENDING"), Some("SUCCESS"), &[]),
        pr(6, Some("FAILURE"), None, &["stacked:5"]),
        pr(7, Some("SUCCESS"), Some("SUCCESS"), &[]),
    ];
    let mut reports = vec![
        report(1, "ready", Some(3)),
        report(2, "required_pending", Some(3)),
        report(3, "no_verdict", Some(3)),
        report(4, "merge_state:DIRTY", Some(3)),
        report(5, "required_pending", Some(3)),
        report(6, "required_failed:macos", Some(3)),
        report(7, "queued", Some(3)),
    ];
    reports[6].decision = StewardDecision::Queued { position: 1 };
    let pass = pass(&temp, prs, reports);
    let mut ledger = established();
    let report = pass.run(&mut ledger, &FakeActs::default());
    assert_eq!(
        report.ranking,
        vec![5, 1, 2, 3, 4, 6],
        "queued #7 is not ranked"
    );
    let tiers: Vec<Tier> = report.next_to_admit.iter().map(|row| row.tier).collect();
    assert_eq!(
        tiers,
        vec![
            Tier::StackBase,
            Tier::ApprovedGreen,
            Tier::ApprovedPending,
            Tier::GreenNeedsReview,
            Tier::Rest
        ]
    );
    assert_eq!(report.next_to_admit.len(), 5);
    assert_eq!(report.next_to_admit[0].unblocks, 1);
    assert_eq!(report.next_to_admit[1].action, "next for #1");
    assert_eq!(
        ledger.dwell["owner/repo@main"].admission_rank,
        vec![5, 1, 2, 3, 4, 6],
        "the next pass admits in this order"
    );
}

#[test]
fn the_next_pass_evaluates_overstayed_then_ranked_candidates_first() {
    let prs: Vec<ObservedPr> = (1..=4)
        .map(|n| pr(n, Some("SUCCESS"), Some("SUCCESS"), &[]))
        .collect();
    let decisions = vec![StewardDecision::ArmMergeQueue; 4];
    let mut ledger = established();
    let state = ledger
        .dwell
        .entry("owner/repo@main".to_owned())
        .or_default();
    state.admission_rank = vec![3, 1, 4, 2];
    state.readmit_first = vec![2];
    let order: Vec<u64> =
        pass_budget::processing_order("Owner/Repo", "main", &prs, &decisions, &ledger)
            .into_iter()
            .map(|index| prs[index].fact.number)
            .collect();
    assert_eq!(order, vec![2, 3, 1, 4]);
}

#[test]
fn a_stale_verdict_check_is_rerun_once_with_the_intent_saved_first() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![pr(1, Some("SUCCESS"), Some("FAILURE"), &[])];
    let mut pass = pass(
        &temp,
        prs,
        vec![report(1, "required_failed:review-verdict", Some(15))],
    );
    let mut ledger = established();
    let acts = FakeActs {
        ledger_path: Some(temp.path().join("ledger.json")),
        ..FakeActs::default()
    };
    let first = pass.run(&mut ledger, &acts);
    assert_eq!(*acts.calls.borrow(), vec!["rerun #1".to_owned()]);
    assert_eq!(
        *acts.intent_on_disk.borrow(),
        vec![true],
        "the intent was on disk when the side effect ran"
    );
    assert_eq!(first.overdue[0].state, DwellState::StaleVerdictCheck);
    assert!(
        !first.overdue[0].escalated,
        "the act runs before any escalation"
    );
    let saved = fs::read_to_string(temp.path().join("ledger.json")).expect("intent persisted");
    assert!(
        saved.contains("\"intent\""),
        "the intent is durable before the side effect"
    );
    // Later passes, the check still red at the same head: never again.
    pass.now = now() + chrono::Duration::minutes(30);
    let second = pass.run(&mut ledger, &acts);
    pass.now = now() + chrono::Duration::minutes(90);
    let _ = pass.run(&mut ledger, &acts);
    assert_eq!(acts.calls.borrow().len(), 1, "{:?}", acts.calls.borrow());
    assert!(matches!(second.overdue[0].act, Disposition::Acted { .. }));
    assert!(
        second.overdue[0].escalated,
        "an act that did not clear it escalates"
    );
}

/// A clamp written after the pass started (so the pass-start read saw none)
/// stops the next act: the steward re-reads it right before the intent.
#[test]
fn a_clamp_written_mid_pass_stops_the_next_act() {
    let temp = tempfile::tempdir().unwrap();
    let state_dir = temp.path().join("state");
    let prs = vec![pr(1, Some("SUCCESS"), Some("FAILURE"), &[])];
    let mut pass = pass(
        &temp,
        prs,
        vec![report(1, "required_failed:review-verdict", Some(15))],
    );
    pass.autonomy = crate::app::merge_steward_cmd::autonomy_pass::Control {
        state_dir: Some(state_dir.clone()),
        repo: "owner/repo".to_owned(),
        base_epoch: Some(0),
        ..crate::app::merge_steward_cmd::autonomy_pass::Control::default()
    };
    crate::autonomy::clamp::write_off(
        &state_dir,
        "owner/repo",
        crate::autonomy::clamp::Level::Off,
        "travel",
        now(),
    )
    .expect("off");
    let mut ledger = established();
    let acts = FakeActs {
        ledger_path: Some(temp.path().join("ledger.json")),
        ..FakeActs::default()
    };
    let report = pass.run(&mut ledger, &acts);
    assert!(acts.calls.borrow().is_empty(), "{:?}", acts.calls.borrow());
    let outcome = report.overdue[0].act_outcome.clone().unwrap_or_default();
    assert!(outcome.contains("autonomy clamp"), "{outcome}");
}

#[test]
fn a_crash_after_the_intent_never_repeats_the_act() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![pr(1, Some("SUCCESS"), Some("FAILURE"), &[])];
    let pass = pass(
        &temp,
        prs,
        vec![report(1, "required_failed:review-verdict", Some(15))],
    );
    let mut ledger = established();
    pass.run(&mut ledger, &FakeActs::default());
    // Reload what was saved before the side effect, as a restarted steward.
    let mut reloaded: StewardLedger =
        serde_json::from_str(&fs::read_to_string(temp.path().join("ledger.json")).unwrap())
            .unwrap();
    let acts = FakeActs::default();
    pass.run(&mut reloaded, &acts);
    assert!(acts.calls.borrow().is_empty());
}

#[test]
fn never_acts_on_dirty_held_or_carried_heads_and_escalates_them_to_the_feed() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![
        pr(1, Some("SUCCESS"), Some("SUCCESS"), &[]),
        pr(2, Some("SUCCESS"), Some("SUCCESS"), &[]),
        pr(3, Some("SUCCESS"), Some("SUCCESS"), &[]),
    ];
    let reports = vec![
        report(1, "merge_state:DIRTY", Some(10_000)),
        report(2, "held", Some(10_000)),
        report(3, "carries_unapproved_commits:#9", Some(10_000)),
    ];
    let pass = pass(&temp, prs, reports);
    let mut ledger = established();
    let acts = FakeActs::default();
    let report = pass.run(&mut ledger, &acts);
    assert!(acts.calls.borrow().is_empty(), "{:?}", acts.calls.borrow());
    assert!(ledger.dwell["owner/repo@main"].readmit_first.is_empty());
    assert!(ledger.dwell["owner/repo@main"].acts.is_empty());
    assert_eq!(report.overdue.len(), 3);
    assert!(
        report
            .overdue
            .iter()
            .all(|row| row.act == Disposition::NoAct && row.escalated)
    );
    let feed = fs::read_to_string(temp.path().join("state/steward-dwell/overdue.jsonl")).unwrap();
    assert_eq!(feed.lines().count(), 3);
    // Each level goes to the feed once.
    pass.run(&mut ledger, &acts);
    let feed = fs::read_to_string(temp.path().join("state/steward-dwell/overdue.jsonl")).unwrap();
    assert_eq!(
        feed.lines().count(),
        3,
        "no repeat escalation at the same level"
    );
}

#[test]
fn a_dry_run_takes_no_github_act_and_writes_no_feed() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![pr(1, Some("SUCCESS"), Some("FAILURE"), &[])];
    let mut pass = pass(
        &temp,
        prs,
        vec![report(1, "required_failed:review-verdict", Some(15))],
    );
    pass.apply = false;
    let acts = FakeActs::default();
    let report = pass.run(&mut established(), &acts);
    assert!(acts.calls.borrow().is_empty());
    assert!(
        report.overdue[0]
            .act_outcome
            .as_deref()
            .unwrap()
            .contains("dry run")
    );
    assert!(
        !temp
            .path()
            .join("state/steward-dwell/overdue.jsonl")
            .exists()
    );
}

#[test]
fn shadow_mode_takes_no_github_act_but_readmits_an_approved_green_head() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![
        pr(1, Some("SUCCESS"), Some("FAILURE"), &[]),
        pr(2, Some("SUCCESS"), Some("SUCCESS"), &[]),
    ];
    let mut pass = pass(
        &temp,
        prs,
        vec![
            report(1, "required_failed:review-verdict", Some(15)),
            report(2, "ready", Some(6)),
        ],
    );
    pass.dwell_policy.act = ActMode::Shadow;
    let mut ledger = established();
    let acts = FakeActs::default();
    let report = pass.run(&mut ledger, &acts);
    assert!(acts.calls.borrow().is_empty());
    assert_eq!(ledger.dwell["owner/repo@main"].readmit_first, vec![2]);
    let row = |n: u64| report.overdue.iter().find(|row| row.pr == n).unwrap();
    assert!(matches!(row(1).act, Disposition::WouldAct { .. }));
    assert!(row(1).escalated);
}

#[test]
fn a_never_ran_check_is_dispatched_once_from_the_configured_map() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![pr(1, None, Some("SUCCESS"), &[])];
    let mut pass = pass(
        &temp,
        prs,
        vec![report(1, "required_never_ran:macos", Some(31))],
    );
    pass.dwell_policy
        .dispatch
        .insert("macos".to_owned(), "build.yml".to_owned());
    let mut ledger = established();
    let acts = FakeActs::default();
    pass.run(&mut ledger, &acts);
    pass.run(&mut ledger, &acts);
    assert_eq!(
        *acts.calls.borrow(),
        vec!["dispatch #1 build.yml".to_owned()]
    );
}

fn stacked(number: u64, base_ref: &str, parent: u64) -> OpenPr {
    OpenPr {
        number,
        head_ref: format!("branch-{number}"),
        base_ref: base_ref.to_owned(),
        head_sha: HEAD.to_owned(),
        cross_repository: false,
        author: None,
        commits: CommitList::Complete(std::collections::BTreeSet::new()),
        stacked_on: Some(parent),
        draft: Some(false),
        provable: true,
    }
}

#[test]
fn a_pull_request_stacked_on_a_merged_base_is_retargeted_once() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[])];
    let mut pass = pass(&temp, prs, vec![report(1, "ready", Some(1))]);
    // #20 sits on #7's branch; #7 is no longer open. #21 waits on open #1.
    pass.listing = Some(vec![stacked(20, "branch-7", 7), stacked(21, "branch-1", 1)]);
    let mut ledger = established();
    let acts = FakeActs::default();
    let first = pass.run(&mut ledger, &acts);
    assert!(
        acts.calls.borrow().is_empty(),
        "first sighting is not yet overdue"
    );
    assert_eq!(first.stack_listing, "reused");
    assert_eq!(first.next_to_admit[0].unblocks, 1, "#21 waits on #1");
    pass.now = now() + chrono::Duration::minutes(11);
    pass.run(&mut ledger, &acts);
    // A pass without the listing keeps the stacked entry, and does not act.
    pass.listing = None;
    pass.now = now() + chrono::Duration::minutes(40);
    pass.run(&mut ledger, &acts);
    assert!(ledger.dwell["owner/repo@main"].entries.contains_key(&20));
    assert_eq!(*acts.calls.borrow(), vec!["retarget #20".to_owned()]);
}

#[test]
fn an_owned_pull_request_escalates_through_the_relay_route() {
    let temp = tempfile::tempdir().unwrap();
    let state_dir = temp.path().join("state");
    crate::owner_registry::save(
        &state_dir,
        &crate::owner_registry::OwnerRecord {
            schema: 1,
            repo: "owner/repo".to_owned(),
            pr: 1,
            host: "m5".to_owned(),
            client: crate::owner_registry::Client::Codex,
            cmux_socket: None,
            surface: Some("1000130019".to_owned()),
            agent: None,
            session: Some("session-1".to_owned()),
            registered_at: now(),
            source: crate::owner_registry::Source::Ship,
            released: false,
        },
    )
    .expect("owner record");
    let prs = vec![
        pr(1, Some("SUCCESS"), Some("SUCCESS"), &[]),
        pr(2, Some("SUCCESS"), Some("SUCCESS"), &[]),
    ];
    let pass = pass(
        &temp,
        prs,
        vec![report(1, "held", Some(31)), report(2, "held", Some(31))],
    );
    let report = pass.run(&mut established(), &FakeActs::default());
    let row = |n: u64| report.overdue.iter().find(|row| row.pr == n).unwrap();
    assert_eq!(row(1).owner.route, "relay");
    assert_eq!(row(1).owner.surface.as_deref(), Some("1000130019"));
    assert_eq!(row(2).owner.route, "feed");
    assert_eq!(row(2).owner.role, "author");
}

#[test]
fn a_row_the_pass_budget_deferred_keeps_its_dwell() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[])];
    let mut pass = pass(&temp, prs.clone(), vec![report(1, "held", Some(25))]);
    let mut ledger = established();
    pass.run(&mut ledger, &FakeActs::default());
    let entered = ledger.dwell["owner/repo@main"].entries[&1].entered_at;
    pass.reports = vec![pass_budget::deferred_report(
        &prs[0],
        StewardDecision::ArmMergeQueue,
        "budget",
    )];
    pass.now = now() + chrono::Duration::minutes(10);
    let report = pass.run(&mut ledger, &FakeActs::default());
    assert_eq!(
        ledger.dwell["owner/repo@main"].entries[&1].entered_at,
        entered
    );
    assert_eq!(report.overdue.len(), 1, "still overdue while deferred");
}

fn approval_rule() -> RequiredCheck {
    RequiredCheck {
        context: "review-verdict".to_owned(),
        app_id: None,
    }
}

/// A fake `gh` that logs argv and answers `pulls/1` as an open pull request
/// at `HEAD` whose head branch lives in `head_repo`.
fn live_pr_script(log: &std::path::Path, head_repo: &str) -> String {
    format!(
        "printf '%s\\n' \"$*\" >> '{log}'\n\
         case \"$*\" in\n\
           *pulls/1*) printf '%s' '{{\"state\":\"open\",\"head\":{{\"sha\":\"{HEAD}\",\"repo\":{{\"full_name\":\"{head_repo}\"}}}}}}';;\n\
           *) printf '%s' '{{}}';;\n\
         esac",
        log = log.display()
    )
}

#[cfg(unix)]
#[test]
fn github_acts_dispatch_through_the_guard_and_never_arm_merge_or_update() {
    let temp = tempfile::tempdir().unwrap();
    let approval = approval_rule();
    let log = temp.path().join("gh.log");
    let actions = fake_gh(&temp, &live_pr_script(&log, "owner/repo"));
    let control = mutation_control(&temp, "m3", "m3");
    let observed = pr(1, None, Some("SUCCESS"), &[]);
    let observation = observation_for(observed.clone(), true);
    let acts = dwell_pass::GitHubDwellActs {
        actions: &actions,
        observation: &observation,
        control: Some(&control),
        approval: Some(&approval),
    };
    let outcome = acts.dispatch(&observed, &["build.yml".to_owned()]);
    assert!(matches!(outcome, ActOutcome::Done(_)), "{outcome:?}");
    let calls = fs::read_to_string(&log).unwrap();
    assert!(
        calls.contains("workflow run build.yml --ref branch-1 --repo owner/repo"),
        "{calls}"
    );
    for forbidden in ["merge", "auto-merge", "enqueue", "update-branch", "--admin"] {
        assert!(!calls.contains(forbidden), "{forbidden} in {calls}");
    }
}

#[cfg(unix)]
#[test]
fn retarget_refuses_when_the_parent_closed_without_merging() {
    let temp = tempfile::tempdir().unwrap();
    let approval = approval_rule();
    let log = temp.path().join("gh.log");
    let body = format!(
        "printf '%s\\n' \"$*\" >> '{log}'\n\
         case \"$*\" in\n\
           *pulls/20*) printf '%s' '{{\"state\":\"open\",\"base\":{{\"ref\":\"branch-7\"}},\"head\":{{\"sha\":\"{HEAD}\",\"repo\":{{\"full_name\":\"owner/repo\"}}}}}}';;\n\
           *pulls/7*) printf '%s' '{{\"state\":\"closed\",\"merged_at\":null}}';;\n\
           *) printf '%s' '{{}}';;\n\
         esac",
        log = log.display()
    );
    let actions = fake_gh(&temp, &body);
    let control = mutation_control(&temp, "m3", "m3");
    let observation = observation_for(pr(1, None, None, &[]), true);
    let acts = dwell_pass::GitHubDwellActs {
        actions: &actions,
        observation: &observation,
        control: Some(&control),
        approval: Some(&approval),
    };
    let outcome = acts.retarget(&stacked(20, "branch-7", 7));
    assert!(
        matches!(outcome, ActOutcome::Refused(ref why) if why.contains("closed without merging")),
        "{outcome:?}"
    );
    assert!(!fs::read_to_string(&log).unwrap().contains("PATCH"));
}

#[cfg(unix)]
#[test]
fn a_fork_pull_request_is_never_dispatched() {
    let temp = tempfile::tempdir().unwrap();
    let approval = approval_rule();
    let log = temp.path().join("gh.log");
    let actions = fake_gh(&temp, &live_pr_script(&log, "someone/fork"));
    let control = mutation_control(&temp, "m3", "m3");
    let observed = pr(1, None, Some("SUCCESS"), &[]);
    let observation = observation_for(observed.clone(), true);
    let acts = dwell_pass::GitHubDwellActs {
        actions: &actions,
        observation: &observation,
        control: Some(&control),
        approval: Some(&approval),
    };
    let outcome = acts.dispatch(&observed, &["build.yml".to_owned()]);
    assert!(
        matches!(outcome, ActOutcome::Refused(ref why) if why.contains("fork")),
        "{outcome:?}"
    );
    assert!(!fs::read_to_string(&log).unwrap().contains("workflow run"));
}

#[test]
fn live_revalidation_refuses_a_moved_closed_or_fork_head() {
    let live = |state: &str, sha: &str, repo: &str| json!({"state": state, "head": {"sha": sha, "repo": {"full_name": repo}}});
    assert!(
        dwell_pass::live_pr_matches(&live("open", HEAD, "Owner/Repo"), "owner/repo", HEAD).is_ok()
    );
    assert!(
        dwell_pass::live_pr_matches(&live("closed", HEAD, "owner/repo"), "owner/repo", HEAD)
            .is_err()
    );
    assert!(
        dwell_pass::live_pr_matches(&live("open", "bbbb", "owner/repo"), "owner/repo", HEAD)
            .is_err()
    );
    assert!(
        dwell_pass::live_pr_matches(&live("open", HEAD, "fork/repo"), "owner/repo", HEAD).is_err()
    );
}

fn failed_merge_group_run() -> StewardRun {
    StewardRun {
        id: 7,
        workflow_id: 8,
        run_attempt: 1,
        workflow: "Build".to_owned(),
        head_sha: "b".repeat(40),
        head_branch: "gh-readonly-queue/main/pr-1-x".to_owned(),
        status: "completed".to_owned(),
        event: "merge_group".to_owned(),
        pull_request_number: Some(1),
        created_at: "2026-11-09T11:00:00Z".to_owned(),
        jobs: vec![StewardJob {
            id: 9,
            name: "macOS merge gate".to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("failure".to_owned()),
            labels: Vec::new(),
            runner_name: None,
        }],
    }
}

#[test]
fn failed_job_ignores_skipped_jobs_and_newer_nonfailed_runs() {
    let mut older = failed_merge_group_run();
    let mut skipped = older.jobs[0].clone();
    skipped.name = "skipped advisory".into();
    skipped.conclusion = Some("skipped".into());
    older.jobs.insert(0, skipped.clone());
    let mut newer = older.clone();
    newer.created_at = "2026-11-09T12:00:00Z".into();
    newer.jobs = vec![skipped];
    assert_eq!(
        dwell_pass::failed_merge_group_job([&newer, &older].into_iter()).as_deref(),
        Some("macOS merge gate")
    );
}

#[test]
fn quota_deferred_base_alarm_does_not_read_census_until_capacity() {
    let temp = tempfile::tempdir().unwrap();
    let reads = std::cell::Cell::new(0);
    let census = |_| {
        reads.set(reads.get() + 1);
        vec![failed_merge_group_run()]
    };
    let mut queued = pr(1, Some("SUCCESS"), Some("SUCCESS"), &[]);
    queued.fact.queue_position = Some(0);
    let mut pass = pass(&temp, vec![queued], vec![report(1, "queued", None)]);
    pass.observation.base_sha = Some("a".repeat(40));
    pass.census = Some(&census);
    pass.dwell_policy.max_escalations_per_pass = 0;
    let mut ledger = established();
    pass.run(&mut ledger, &FakeActs::default());
    for minute in [61, 62] {
        pass.now = now() + chrono::Duration::minutes(minute);
        let report = pass.run(&mut ledger, &FakeActs::default());
        assert!(
            report
                .overdue
                .iter()
                .any(|row| row.state == DwellState::BaseStalled && row.escalation_deferred)
        );
    }
    assert_eq!(reads.get(), 0);
    pass.dwell_policy.max_escalations_per_pass = 1;
    pass.now = now() + chrono::Duration::minutes(63);
    let report = pass.run(&mut ledger, &FakeActs::default());
    assert!(
        report
            .overdue
            .iter()
            .any(|row| row.state == DwellState::BaseStalled
                && row.escalated
                && row.blocked_on == "base_stalled:macOS merge gate")
    );
    assert_eq!(reads.get(), 1);
}

#[test]
fn queued_approved_green_pr_starts_and_escalates_base_stall() {
    let temp = tempfile::tempdir().unwrap();
    let mut queued = pr(1, Some("SUCCESS"), Some("SUCCESS"), &[]);
    queued.fact.queue_position = Some(0);
    let mut pass = pass(&temp, vec![queued], vec![report(1, "queued", None)]);
    pass.observation.base_sha = Some("a".repeat(40));
    let mut ledger = established();
    let first = pass.run(&mut ledger, &FakeActs::default());
    assert_eq!(first.base_eligible, Some(1));
    pass.now = now() + chrono::Duration::minutes(61);
    let later = pass.run(&mut ledger, &FakeActs::default());
    assert!(later.overdue.iter().any(|row| row.state
        == crate::merge_steward::dwell::DwellState::BaseStalled
        && row.escalated));
    assert!(
        !later
            .overdue
            .iter()
            .any(|row| row.state == crate::merge_steward::dwell::DwellState::ApprovedStuck)
    );
}

/// The completed merge-group census is read once, on the pass the
/// base-stalled alarm first escalates, and its failing job names the alarm;
/// later passes neither read it again nor lose the job.
#[test]
fn a_base_stalled_alarm_reads_the_completed_run_census_once_and_names_the_job() {
    assert_eq!(
        dwell_pass::failed_merge_group_job(std::iter::once(&failed_merge_group_run())).as_deref(),
        Some("macOS merge gate")
    );
    let temp = tempfile::tempdir().unwrap();
    let reads = std::cell::Cell::new(0);
    let census = |_| {
        reads.set(reads.get() + 1);
        vec![failed_merge_group_run()]
    };
    let mut pass = pass(
        &temp,
        vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[])],
        vec![report(1, "merge_state:UNSTABLE", None)],
    );
    pass.observation.base_sha = Some("a".repeat(40));
    pass.census = Some(&census);
    let mut ledger = established();
    let base_rows = |report: &dwell_pass::DwellRepoReport| {
        report
            .overdue
            .iter()
            .filter(|row| row.state == crate::merge_steward::dwell::DwellState::BaseStalled)
            .map(|row| (row.blocked_on.clone(), row.escalated))
            .collect::<Vec<_>>()
    };
    for minute in [0, 30, 59] {
        pass.now = now() + chrono::Duration::minutes(minute);
        assert!(base_rows(&pass.run(&mut ledger, &FakeActs::default())).is_empty());
    }
    assert_eq!(reads.get(), 0, "no census before the alarm");
    pass.now = now() + chrono::Duration::minutes(61);
    assert_eq!(
        base_rows(&pass.run(&mut ledger, &FakeActs::default())),
        vec![("base_stalled:macOS merge gate".to_owned(), true)]
    );
    pass.now = now() + chrono::Duration::minutes(75);
    assert_eq!(
        base_rows(&pass.run(&mut ledger, &FakeActs::default())),
        vec![("base_stalled:macOS merge gate".to_owned(), false)]
    );
    assert_eq!(reads.get(), 1, "census read once per incident");
}

#[test]
fn base_stalled_report_records_when_the_detector_is_disabled() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[])],
        vec![report(1, "merge_state:UNSTABLE", None)],
    );
    pass.dwell_policy.limits.insert(DwellState::BaseStalled, 0);
    pass.observation.base_sha = Some("a".repeat(40));
    let mut ledger = established();
    let report = pass.run(&mut ledger, &FakeActs::default());
    assert_eq!(report.base_stalled_enabled, Some(false));
    assert!(
        report
            .overdue
            .iter()
            .all(|row| { row.state != crate::merge_steward::dwell::DwellState::BaseStalled })
    );
}

#[test]
fn retarget_requires_the_parent_to_have_merged_the_exact_branch_into_the_base() {
    let stacked = stacked(20, "branch-7", 7);
    let live = json!({"state": "open", "base": {"ref": "branch-7"},
                      "head": {"sha": HEAD, "repo": {"full_name": "owner/repo"}}});
    let parent = |merged: bool, head_ref: &str, base: &str| {
        json!({"number": 7, "merged_at": if merged { json!("2026-11-09T10:00:00Z") } else { Value::Null },
               "head": {"ref": head_ref, "sha": "cccc", "repo": {"full_name": "owner/repo"}},
               "base": {"ref": base}})
    };
    let ok = parent(true, "branch-7", "main");
    let allowed = |parent: &Value, tip: Option<&str>| {
        dwell_pass::retarget_allowed(&stacked, &live, parent, tip, "owner/repo", "main")
    };
    assert_eq!(allowed(&ok, Some("cccc")), Ok(()));
    assert!(
        allowed(&parent(false, "branch-7", "main"), Some("cccc"))
            .unwrap_err()
            .contains("closed without merging")
    );
    assert!(
        allowed(&parent(true, "other-branch", "main"), Some("cccc"))
            .unwrap_err()
            .contains("was not the pull request")
    );
    assert!(
        allowed(&parent(true, "branch-7", "release/1"), Some("cccc"))
            .unwrap_err()
            .contains("not `main`")
    );
    assert!(
        allowed(&ok, Some("dddd"))
            .unwrap_err()
            .contains("moved after"),
        "unlanded commits on the base branch"
    );
    assert!(
        allowed(&ok, None).is_err(),
        "a deleted base branch is GitHub's to retarget"
    );
    let moved = json!({"state": "open", "base": {"ref": "branch-x"},
                       "head": {"sha": HEAD, "repo": {"full_name": "owner/repo"}}});
    assert!(
        dwell_pass::retarget_allowed(&stacked, &moved, &ok, Some("cccc"), "owner/repo", "main")
            .is_err()
    );
}

fn verdict_check(
    status: &str,
    conclusion: Option<&str>,
    run: u64,
    id: u64,
) -> crate::merge_steward::StewardCheck {
    crate::merge_steward::StewardCheck {
        name: "review-verdict".to_owned(),
        source: crate::merge_steward::StewardCheckSource::CheckRun,
        app_id: None,
        status: status.to_owned(),
        conclusion: conclusion.map(str::to_owned),
        run_id: Some(run),
        observed_at: None,
        check_id: Some(id),
        description: None,
    }
}

#[test]
fn only_a_completed_red_newest_verdict_run_is_rerun() {
    let rule = approval_rule();
    let red = verdict_check("COMPLETED", Some("FAILURE"), 10, 1);
    assert_eq!(
        dwell_pass::rerun_target(std::slice::from_ref(&red), &rule),
        Ok(10)
    );
    let running = verdict_check("IN_PROGRESS", None, 11, 2);
    assert!(
        dwell_pass::rerun_target(&[red.clone(), running], &rule)
            .unwrap_err()
            .contains("still running")
    );
    let green = verdict_check("COMPLETED", Some("SUCCESS"), 12, 3);
    assert!(
        dwell_pass::rerun_target(&[red, green], &rule)
            .unwrap_err()
            .contains("not red")
    );
    assert!(dwell_pass::rerun_target(&[], &rule).is_err());
}

#[test]
fn only_an_exact_head_approval_allows_a_verdict_rerun() {
    use crate::head_approval::{Approval, ApprovalBlocker, HeadGate};
    let approved = HeadGate::Approved {
        approval: Approval::Review {
            login: "reviewer".to_owned(),
            performed_via_github_app_id: None,
        },
    };
    assert_eq!(dwell_pass::gate_allows_rerun(&approved, None), Ok(()));
    assert!(
        dwell_pass::gate_allows_rerun(&HeadGate::NotRequired, None).is_err(),
        "not required is not approved"
    );
    let hold = ApprovalBlocker::Held {
        holder: "infra-review2".to_owned(),
        record: "comment",
        id: Some(1),
        at: None,
    };
    assert!(
        dwell_pass::gate_allows_rerun(&approved, Some(&hold))
            .unwrap_err()
            .contains("held")
    );
}

#[test]
fn a_deferred_row_is_never_acted_on() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![pr(1, None, Some("SUCCESS"), &[])];
    let mut pass = pass(
        &temp,
        prs.clone(),
        vec![report(1, "required_never_ran:macos", Some(31))],
    );
    pass.dwell_policy
        .dispatch
        .insert("macos".to_owned(), "build.yml".to_owned());
    pass.apply = false;
    let mut ledger = established();
    pass.run(&mut ledger, &FakeActs::default());
    pass.apply = true;
    pass.reports = vec![pass_budget::deferred_report(
        &prs[0],
        StewardDecision::ArmMergeQueue,
        "budget",
    )];
    let acts = FakeActs::default();
    let report = pass.run(&mut ledger, &acts);
    assert!(acts.calls.borrow().is_empty());
    assert!(
        matches!(report.overdue[0].act, Disposition::ActLater { .. }),
        "{:?}",
        report.overdue[0].act
    );
    assert!(
        ledger.dwell["owner/repo@main"].acts.is_empty(),
        "nothing recorded, so it runs once classified"
    );
}

#[test]
fn a_dwell_state_for_another_base_is_left_alone() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[])],
        vec![report(1, "held", Some(40))],
    );
    let mut ledger = established();
    pass.run(&mut ledger, &FakeActs::default());
    pass.observation.base = "release/1".to_owned();
    pass.reports = Vec::new();
    pass.observation.prs = Vec::new();
    pass.run(&mut ledger, &FakeActs::default());
    assert!(ledger.dwell["owner/repo@main"].entries.contains_key(&1));
}

#[test]
fn a_dispatch_that_failed_after_its_attempt_is_never_sent_again_at_that_head() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![pr(1, None, Some("SUCCESS"), &[])];
    let mut pass = pass(
        &temp,
        prs,
        vec![report(1, "required_never_ran:macos,linux", Some(31))],
    );
    pass.dwell_policy
        .dispatch
        .insert("macos".to_owned(), "build.yml".to_owned());
    pass.dwell_policy
        .dispatch
        .insert("linux".to_owned(), "linux.yml".to_owned());
    let mut ledger = established();
    let acts = FakeActs {
        dispatch_fails: true,
        ..FakeActs::default()
    };
    let first = pass.run(&mut ledger, &acts);
    assert!(first.overdue[0].escalated, "a failed act escalates at once");
    for minutes in [20, 50, 120, 300] {
        pass.now = now() + chrono::Duration::minutes(minutes);
        pass.run(&mut ledger, &acts);
    }
    assert_eq!(
        *acts.calls.borrow(),
        vec!["dispatch #1 build.yml,linux.yml".to_owned()]
    );
}

#[test]
fn a_seeded_backlog_is_not_reported_as_emitted_to_the_relay() {
    let temp = tempfile::tempdir().unwrap();
    let pass = pass(
        &temp,
        vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[])],
        vec![report(1, "held", Some(500))],
    );
    let mut fresh = StewardLedger::default();
    let report = pass.run(&mut fresh, &FakeActs::default());
    assert!(!report.overdue[0].escalated);
    assert_eq!(
        report.overdue[0].escalated_level, 0,
        "seeded, never emitted"
    );
}

fn blocked_by_guard() -> ActOutcome {
    ActOutcome::Blocked("retrigger_blocked: guard (pr-close-guard: refusing PR #1)".to_owned())
}

#[test]
fn a_stale_merge_ref_is_retriggered_and_a_guard_refusal_waits_a_day() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![pr(1, Some("FAILURE"), Some("SUCCESS"), &[])];
    let mut pass = pass(
        &temp,
        prs,
        vec![report(1, "stale_merge_ref:macos", Some(15))],
    );
    let mut ledger = established();
    let acts = FakeActs {
        retrigger_outcome: Some(blocked_by_guard()),
        ..FakeActs::default()
    };
    let first = pass.run(&mut ledger, &acts);
    assert_eq!(*acts.calls.borrow(), vec!["retrigger #1".to_owned()]);
    assert_eq!(first.overdue[0].state, DwellState::StaleMergeRef);
    let outcome = first.overdue[0].act_outcome.clone().unwrap_or_default();
    assert!(
        outcome.contains("blocked") && outcome.contains("retrigger_blocked: guard"),
        "{outcome}"
    );
    let record = ledger.dwell["owner/repo@main"]
        .acted(1, DwellState::StaleMergeRef, HEAD)
        .expect("recorded")
        .clone();
    assert_eq!(record.status, "blocked");
    // Every pass for the next day: never tried again.
    for minutes in [10, 60, 600, 1400] {
        pass.now = now() + chrono::Duration::minutes(minutes);
        let report = pass.run(&mut ledger, &acts);
        assert!(
            matches!(&report.overdue[0].act, Disposition::Acted { status, .. } if status == "blocked"),
            "{:?}",
            report.overdue[0].act
        );
    }
    assert_eq!(acts.calls.borrow().len(), 1, "{:?}", acts.calls.borrow());
    // A day later one more try, then two days after that, then never.
    for minutes in [1500, 1600, 4400, 4500, 20_000] {
        pass.now = now() + chrono::Duration::minutes(minutes);
        let _ = pass.run(&mut ledger, &acts);
    }
    assert_eq!(
        acts.calls.borrow().len(),
        3,
        "bounded by MAX_ATTEMPTS: {:?}",
        acts.calls.borrow()
    );
}

#[test]
fn a_retrigger_that_happened_is_never_repeated_at_the_head() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![pr(1, Some("FAILURE"), Some("SUCCESS"), &[])];
    let mut pass = pass(
        &temp,
        prs,
        vec![report(1, "stale_merge_ref:macos", Some(15))],
    );
    let mut ledger = established();
    let acts = FakeActs::default();
    let _ = pass.run(&mut ledger, &acts);
    pass.now = now() + chrono::Duration::days(3);
    let _ = pass.run(&mut ledger, &acts);
    assert_eq!(*acts.calls.borrow(), vec!["retrigger #1".to_owned()]);
}

#[test]
fn a_stale_merge_ref_in_shadow_mode_only_says_it_would_act() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![pr(1, Some("FAILURE"), Some("SUCCESS"), &[])];
    let mut pass = pass(
        &temp,
        prs,
        vec![report(1, "stale_merge_ref:macos", Some(15))],
    );
    pass.dwell_policy.act = ActMode::Shadow;
    let mut ledger = established();
    let acts = FakeActs::default();
    let report = pass.run(&mut ledger, &acts);
    assert!(acts.calls.borrow().is_empty());
    assert!(matches!(
        report.overdue[0].act,
        Disposition::WouldAct { .. }
    ));
}

#[test]
fn a_retriggered_head_is_never_retriggered_again_after_the_act_record_expires() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![pr(1, Some("FAILURE"), Some("SUCCESS"), &[])];
    let mut pass = pass(
        &temp,
        prs,
        vec![report(1, "stale_merge_ref:macos", Some(15))],
    );
    let mut ledger = established();
    let acts = FakeActs::default();
    let _ = pass.run(&mut ledger, &acts);
    // Reopened at the same head and red again: past the 14-day act TTL,
    // then a year on.
    for days in [15, 30, 365] {
        pass.now = now() + chrono::Duration::days(days);
        let report = pass.run(&mut ledger, &acts);
        assert!(
            matches!(report.overdue[0].act, Disposition::NoAct),
            "{days}: {:?}",
            report.overdue[0].act
        );
    }
    assert_eq!(*acts.calls.borrow(), vec!["retrigger #1".to_owned()]);
    let mark = &ledger.dwell["owner/repo@main"].retriggers[0];
    assert!(mark.done && mark.attempts == 1, "{mark:?}");
}

#[test]
fn blocked_retriggers_stop_at_max_attempts_across_act_record_expiry() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![pr(1, Some("FAILURE"), Some("SUCCESS"), &[])];
    let mut pass = pass(
        &temp,
        prs,
        vec![report(1, "stale_merge_ref:macos", Some(15))],
    );
    let mut ledger = established();
    let acts = FakeActs {
        retrigger_outcome: Some(blocked_by_guard()),
        ..FakeActs::default()
    };
    for days in [0, 2, 5, 20, 40, 80, 160] {
        pass.now = now() + chrono::Duration::days(days);
        let _ = pass.run(&mut ledger, &acts);
    }
    assert_eq!(
        acts.calls.borrow().len(),
        3,
        "three attempts per head, ever: {:?}",
        acts.calls.borrow()
    );
}

#[test]
fn a_new_head_may_be_retriggered_again() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![pr(1, Some("FAILURE"), Some("SUCCESS"), &[])];
    let mut pass = pass(
        &temp,
        prs,
        vec![report(1, "stale_merge_ref:macos", Some(15))],
    );
    let mut ledger = established();
    let acts = FakeActs::default();
    let _ = pass.run(&mut ledger, &acts);
    let new_head = "f".repeat(40);
    pass.reports[0].head_sha.clone_from(&new_head);
    pass.observation.prs[0].fact.head_sha = new_head;
    pass.now = now() + chrono::Duration::hours(1);
    let _ = pass.run(&mut ledger, &acts);
    pass.now = now() + chrono::Duration::hours(2);
    let _ = pass.run(&mut ledger, &acts);
    assert_eq!(acts.calls.borrow().len(), 2, "{:?}", acts.calls.borrow());
}

mod stale_annotate {
    use std::cell::Cell;

    use super::*;
    use crate::app::merge_steward_cmd::dwell_pass::retrigger_preconditions;
    use crate::app::merge_steward_cmd::stale_merge_ref::{
        StaleReads, advance_args, annotate_with, outcome,
    };
    use crate::merge_steward::stale_merge_ref::{RetriggerResult, StaleMemo};

    const OLD_BASE: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const NEW_BASE: &str = "dddddddddddddddddddddddddddddddddddddddd";

    fn observation(prs: Vec<ObservedPr>) -> RepoObservation {
        let mut observation = observation_for(prs[0].clone(), true);
        observation.prs = prs;
        observation
    }

    /// The facts one annotate call reads, and how many reads it made.
    struct World {
        /// The base of the current merge ref (`None`: no merge commit).
        merge_base: Result<Option<String>, String>,
        /// The base the red run was tested on.
        run_base: Result<Option<String>, String>,
        tip: Result<bool, String>,
        approved: bool,
        reads: Cell<usize>,
    }

    impl World {
        /// The vellum case: red measured on a merge commit since rebuilt.
        fn stale() -> Self {
            Self {
                merge_base: Ok(Some(NEW_BASE.to_owned())),
                run_base: Ok(Some(OLD_BASE.to_owned())),
                tip: Ok(true),
                approved: true,
                reads: Cell::new(0),
            }
        }

        fn annotate(&self, memo: &mut BTreeMap<u64, StaleMemo>, reports: &mut [PrReport]) {
            let observation = observation(vec![pr(1, Some("FAILURE"), Some("SUCCESS"), &[])]);
            let merge_base = |_: &ObservedPr| {
                self.reads.set(self.reads.get() + 1);
                self.merge_base.clone()
            };
            let run_base = |run: u64, _: &ObservedPr| {
                assert_eq!(run, 101, "the red macos run");
                self.reads.set(self.reads.get() + 1);
                self.run_base.clone()
            };
            let tip_green = |_: &str| self.tip.clone();
            let approves = |_: &ObservedPr| self.approved;
            annotate_with(
                &observation,
                &policy(),
                memo,
                now(),
                reports,
                &StaleReads {
                    merge_base: &merge_base,
                    run_base: &run_base,
                    tip_green: &tip_green,
                    approves: &approves,
                },
            );
        }

        fn token(&self) -> String {
            let mut reports = vec![report(1, "required_failed:macos", Some(60))];
            self.annotate(&mut BTreeMap::new(), &mut reports);
            reports[0].blocked.blocked_on.clone()
        }
    }

    #[test]
    fn a_red_measured_on_a_merge_commit_that_no_longer_exists_reads_stale() {
        let world = World::stale();
        let mut reports = vec![report(1, "required_failed:macos", Some(60))];
        world.annotate(&mut BTreeMap::new(), &mut reports);
        let blocked = &reports[0].blocked;
        assert_eq!(blocked.blocked_on, "stale_merge_ref:macos");
        let detail = blocked.blocked_detail.clone().unwrap_or_default();
        assert!(detail.contains("no longer exists"), "{detail}");
        assert_eq!(
            blocked.next_action.as_ref().map(|next| next.actor),
            Some(Actor::Steward)
        );
    }

    #[test]
    fn a_genuine_red_on_the_current_merge_ref_is_never_a_candidate_however_old() {
        let world = World {
            run_base: Ok(Some(NEW_BASE.to_owned())),
            ..World::stale()
        };
        // Red for nine days, on the merge commit that exists now.
        let mut reports = vec![report(1, "required_failed:macos", Some(60 * 24 * 9))];
        world.annotate(&mut BTreeMap::new(), &mut reports);
        assert_eq!(reports[0].blocked.blocked_on, "required_failed:macos");
    }

    #[test]
    fn missing_evidence_keeps_the_red_token() {
        for (why, world) in [
            (
                "not a pull_request run of this head",
                World {
                    run_base: Ok(None),
                    ..World::stale()
                },
            ),
            (
                "no current merge commit",
                World {
                    merge_base: Ok(None),
                    ..World::stale()
                },
            ),
            (
                "run unread",
                World {
                    run_base: Err("HTTP 502".to_owned()),
                    ..World::stale()
                },
            ),
            (
                "merge ref unread",
                World {
                    merge_base: Err("HTTP 502".to_owned()),
                    ..World::stale()
                },
            ),
            (
                "red on the base tip too",
                World {
                    tip: Ok(false),
                    ..World::stale()
                },
            ),
            (
                "tip unread",
                World {
                    tip: Err("HTTP 502".to_owned()),
                    ..World::stale()
                },
            ),
            (
                "not approved",
                World {
                    approved: false,
                    ..World::stale()
                },
            ),
        ] {
            assert_eq!(world.token(), "required_failed:macos", "{why}");
        }
    }

    #[test]
    fn a_verdict_is_remembered_so_the_same_red_is_not_read_every_pass() {
        let world = World::stale();
        let mut memo = BTreeMap::new();
        for _ in 0..3 {
            let mut reports = vec![report(1, "required_failed:macos", Some(60))];
            world.annotate(&mut memo, &mut reports);
            assert_eq!(reports[0].blocked.blocked_on, "stale_merge_ref:macos");
        }
        assert_eq!(world.reads.get(), 2, "one merge-ref and one run read, once");
        let fresh = World {
            run_base: Ok(Some(NEW_BASE.to_owned())),
            ..World::stale()
        };
        let mut memo = BTreeMap::new();
        for _ in 0..3 {
            let mut reports = vec![report(1, "required_failed:macos", Some(60))];
            fresh.annotate(&mut memo, &mut reports);
        }
        assert_eq!(fresh.reads.get(), 2, "a not-stale verdict holds for hours");
    }

    #[test]
    fn rows_that_are_not_red_cost_no_read() {
        for token in [
            "no_verdict",
            "required_never_ran:macos",
            "merge_state:BEHIND",
            "ready",
        ] {
            let world = World::stale();
            let mut reports = vec![report(1, token, Some(60))];
            world.annotate(&mut BTreeMap::new(), &mut reports);
            assert_eq!(reports[0].blocked.blocked_on, token);
            assert_eq!(world.reads.get(), 0, "{token}");
        }
    }

    #[test]
    fn a_dirty_pull_request_is_never_named_stale_or_retriggered() {
        let world = World::stale();
        let mut reports = vec![report(1, "merge_state:DIRTY", Some(60 * 24 * 9))];
        world.annotate(&mut BTreeMap::new(), &mut reports);
        assert_eq!(reports[0].blocked.blocked_on, "merge_state:DIRTY");
        assert_eq!(world.reads.get(), 0);
        // However long it sits, the dwell pass takes no act on it.
        let temp = tempfile::tempdir().unwrap();
        let mut pass = pass(
            &temp,
            vec![pr(1, Some("FAILURE"), Some("SUCCESS"), &[])],
            reports,
        );
        let mut ledger = established();
        let acts = FakeActs::default();
        for days in [0, 1, 3, 9] {
            pass.now = now() + chrono::Duration::days(days);
            let report = pass.run(&mut ledger, &acts);
            assert!(
                report
                    .overdue
                    .iter()
                    .all(|row| matches!(row.act, Disposition::NoAct)),
                "{:?}",
                report.overdue
            );
        }
        assert!(acts.calls.borrow().is_empty(), "{:?}", acts.calls.borrow());
    }

    fn live(draft: bool, mergeable: &str) -> Value {
        json!({"state": "open", "draft": draft, "mergeable_state": mergeable,
               "head": {"sha": HEAD, "repo": {"full_name": "owner/repo"}}})
    }

    fn queue(in_queue: bool, armed: bool) -> Value {
        json!({"data": {"repository": {"pullRequest": {
            "isInMergeQueue": in_queue,
            "mergeQueueEntry": if in_queue { json!({"state": "QUEUED"}) } else { Value::Null },
            "autoMergeRequest": if armed { json!({"enabledAt": "x"}) } else { Value::Null }}}}})
    }

    #[test]
    fn the_steward_refuses_a_draft_dirty_queued_or_armed_head_at_act_time() {
        let check =
            |live: &Value, queue: &Value| retrigger_preconditions(live, queue, "owner/repo", HEAD);
        assert!(check(&live(false, "unstable"), &queue(false, false)).is_ok());
        assert!(check(&live(false, "behind"), &queue(false, false)).is_ok());
        for (why, live, queue) in [
            ("draft", live(true, "unstable"), queue(false, false)),
            ("dirty", live(false, "dirty"), queue(false, false)),
            ("queued", live(false, "clean"), queue(true, false)),
            ("armed", live(false, "clean"), queue(false, true)),
            ("queue unread", live(false, "clean"), json!({"errors": []})),
            (
                "entry omitted",
                live(false, "clean"),
                json!({"data": {"repository": {"pullRequest": {
                    "isInMergeQueue": false, "autoMergeRequest": null}}}}),
            ),
            (
                "auto-merge omitted",
                live(false, "clean"),
                json!({"data": {"repository": {"pullRequest": {
                    "isInMergeQueue": false, "mergeQueueEntry": null}}}}),
            ),
        ] {
            assert!(check(&live, &queue).is_err(), "{why}");
        }
        let mut moved = live(false, "clean");
        moved["head"]["sha"] = json!("e".repeat(40));
        assert!(check(&moved, &queue(false, false)).is_err(), "head moved");
    }

    #[test]
    fn the_steward_calls_advance_for_the_exact_head_and_maps_its_answer() {
        let args = advance_args("owner/repo", 7, HEAD);
        assert_eq!(args[..3], ["advance", "owner/repo#7", "--retrigger"]);
        assert!(args.windows(2).any(|pair| pair == ["--head", HEAD]));
        assert!(args.contains(&"--json".to_owned()));
        assert!(matches!(
            outcome(RetriggerResult::Blocked(
                "retrigger_blocked: guard".to_owned()
            )),
            ActOutcome::Blocked(_)
        ));
        assert!(matches!(
            outcome(RetriggerResult::Failed("x".to_owned())),
            ActOutcome::Failed(_)
        ));
    }
}

/// Through a real dwell pass: only an approved, required-green pull request
/// the steward neither merged nor queued is tracked; past 60 minutes it
/// raises one author-routed `approved_stuck` row naming the steward's
/// `blocked_on`, written once to the overdue feed, then reported without
/// escalating. A red, an unapproved (no green verdict, or a refusing verdict
/// status), and an enqueued pull request never are.
#[test]
fn an_approved_green_pull_request_the_steward_did_not_merge_is_alerted_once() {
    let temp = tempfile::tempdir().unwrap();
    // #5: every required check green, but its newest `review-verdict` commit
    // status refuses the head, so it is not approved.
    let mut refused = pr(5, Some("SUCCESS"), Some("SUCCESS"), &[]);
    refused
        .fact
        .checks
        .push(crate::merge_steward::StewardCheck {
            name: "review-verdict".to_owned(),
            source: crate::merge_steward::StewardCheckSource::StatusContext,
            app_id: None,
            status: "COMPLETED".to_owned(),
            conclusion: Some("FAILURE".to_owned()),
            run_id: None,
            observed_at: Some("2026-11-09T10:00:00Z".to_owned()),
            check_id: None,
            description: None,
        });
    let prs = vec![
        pr(1, Some("SUCCESS"), Some("SUCCESS"), &[]),
        pr(2, Some("FAILURE"), Some("SUCCESS"), &[]),
        pr(3, Some("SUCCESS"), Some("FAILURE"), &[]),
        pr(4, Some("SUCCESS"), Some("SUCCESS"), &[]),
        refused,
    ];
    let mut enqueued = report(4, "admitted", None);
    enqueued.mutation = Some("enqueued".to_owned());
    let mut pass = pass(
        &temp,
        prs,
        vec![
            report(1, "merge_state:UNSTABLE", None),
            report(2, "required_failed:macos", None),
            report(3, "no_verdict", None),
            enqueued,
            report(5, "required_failed:review-verdict", None),
        ],
    );
    let mut ledger = established();
    let stuck_rows = |report: &dwell_pass::DwellRepoReport| {
        report
            .overdue
            .iter()
            .filter(|row| row.state == crate::merge_steward::dwell::DwellState::ApprovedStuck)
            .map(|row| {
                (
                    row.pr,
                    row.blocked_on.clone(),
                    row.escalated,
                    row.owner.role,
                )
            })
            .collect::<Vec<_>>()
    };
    for minute in [0, 15, 30, 45, 59] {
        pass.now = now() + chrono::Duration::minutes(minute);
        assert!(stuck_rows(&pass.run(&mut ledger, &FakeActs::default())).is_empty());
    }
    pass.now = now() + chrono::Duration::minutes(61);
    let first = pass.run(&mut ledger, &FakeActs::default());
    assert_eq!(
        stuck_rows(&first),
        vec![(1, "merge_state:UNSTABLE".to_owned(), true, "author")]
    );
    let feed = fs::read_to_string(
        temp.path()
            .join("state")
            .join(dwell_pass::DIR)
            .join(dwell_pass::FEED),
    )
    .expect("feed");
    assert_eq!(feed.matches("\"approved_stuck\"").count(), 1, "{feed}");
    pass.now = now() + chrono::Duration::minutes(75);
    let later = pass.run(&mut ledger, &FakeActs::default());
    assert_eq!(
        stuck_rows(&later),
        vec![(1, "merge_state:UNSTABLE".to_owned(), false, "author")]
    );
    let feed = fs::read_to_string(
        temp.path()
            .join("state")
            .join(dwell_pass::DIR)
            .join(dwell_pass::FEED),
    )
    .expect("feed");
    assert_eq!(
        feed.matches("\"approved_stuck\"").count(),
        1,
        "alerted once"
    );
    // The row the relay reads delivers, with the reason.
    let tick =
        serde_json::json!({"repos": [{"dwell": serde_json::to_value(&later).expect("json")}]});
    let events = crate::relay::steward_overdue(&tick);
    assert_eq!(
        events[&1][0].describe(),
        "overdue: approved_stuck for 75 min (limit 60 min); blocked on merge_state:UNSTABLE"
    );
}

/// Approval for the alarm is the newest `review-verdict` observation, green,
/// with no newer refusing status, whether or not `review-verdict` is a
/// required check: an older green attempt never stands in for a newer red
/// one, and a head with no verdict at all is not approved.
#[test]
fn the_alarm_reads_approval_from_the_newest_verdict_observation() {
    let not_required = StewardPolicy {
        required_checks: vec![RequiredCheck {
            context: "macos".to_owned(),
            app_id: None,
        }],
        ..queue_policy()
    };
    let verdict = |conclusion: &str, id: u64, at: &str| crate::merge_steward::StewardCheck {
        name: "review-verdict".to_owned(),
        source: crate::merge_steward::StewardCheckSource::CheckRun,
        app_id: None,
        status: "COMPLETED".to_owned(),
        conclusion: Some(conclusion.to_owned()),
        run_id: Some(id),
        observed_at: Some(at.to_owned()),
        check_id: Some(id),
        description: None,
    };
    for policy in [policy(), not_required] {
        let approved = pr(1, Some("SUCCESS"), Some("SUCCESS"), &[]);
        assert!(dwell_pass::approved_at_head(&approved.fact, &policy));
        let mut regressed = pr(2, Some("SUCCESS"), None, &[]);
        regressed
            .fact
            .checks
            .push(verdict("SUCCESS", 10, "2026-11-09T10:00:00Z"));
        regressed
            .fact
            .checks
            .push(verdict("FAILURE", 11, "2026-11-09T11:00:00Z"));
        assert!(!dwell_pass::approved_at_head(&regressed.fact, &policy));
        let none = pr(3, Some("SUCCESS"), None, &[]);
        assert!(!dwell_pass::approved_at_head(&none.fact, &policy));
        for no_verdict in ["NEUTRAL", "SKIPPED"] {
            let mut skipped = pr(4, Some("SUCCESS"), None, &[]);
            skipped
                .fact
                .checks
                .push(verdict(no_verdict, 12, "2026-11-09T11:00:00Z"));
            assert!(
                !dwell_pass::approved_at_head(&skipped.fact, &policy),
                "{no_verdict}"
            );
        }
    }
}

/// A stuck alert counts against `max_escalations_per_pass`; one the cap
/// defers is reported as deferred, not marked, and escalates on a later pass
/// with budget.
#[test]
fn a_stuck_alert_is_within_the_per_pass_escalation_cap() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[])],
        vec![report(1, "merge_state:UNSTABLE", None)],
    );
    pass.dwell_policy.max_escalations_per_pass = 0;
    let mut ledger = established();
    for minute in [0, 15, 30, 45, 55] {
        pass.now = now() + chrono::Duration::minutes(minute);
        pass.run(&mut ledger, &FakeActs::default());
    }
    pass.now = now() + chrono::Duration::minutes(61);
    let capped = pass.run(&mut ledger, &FakeActs::default());
    let row = capped
        .overdue
        .iter()
        .find(|row| row.state == crate::merge_steward::dwell::DwellState::ApprovedStuck)
        .expect("stuck row");
    assert!(!row.escalated && row.escalation_deferred);
    assert_eq!(row.escalated_level, 0, "a deferred alert is not relayed");
    assert_eq!(capped.escalations_new, 0);
    pass.dwell_policy.max_escalations_per_pass = 1;
    pass.now = now() + chrono::Duration::minutes(66);
    let released = pass.run(&mut ledger, &FakeActs::default());
    assert_eq!(
        released.escalations_new, 1,
        "the deferred alert was not used up"
    );
}

/// A pass that does not apply reports the stuck row but as not emitted
/// (`escalated_level` 0), writes no feed, and leaves the alert for the next
/// apply pass.
#[test]
fn a_dry_run_pass_reports_the_stuck_row_as_not_emitted() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[])],
        vec![report(1, "merge_state:UNSTABLE", None)],
    );
    let mut ledger = established();
    pass.run(&mut ledger, &FakeActs::default());
    pass.apply = false;
    pass.now = now() + chrono::Duration::minutes(61);
    let dry = pass.run(&mut ledger, &FakeActs::default());
    let row = dry
        .overdue
        .iter()
        .find(|row| row.state == crate::merge_steward::dwell::DwellState::ApprovedStuck)
        .expect("stuck row");
    assert_eq!(row.escalated_level, 0);
    assert!(
        !temp
            .path()
            .join("state")
            .join(dwell_pass::DIR)
            .join(dwell_pass::FEED)
            .exists(),
        "a dry run writes no feed"
    );
    pass.apply = true;
    pass.now = now() + chrono::Duration::minutes(62);
    assert_eq!(
        pass.run(&mut ledger, &FakeActs::default()).escalations_new,
        1
    );
}

/// Through a real pass: a row the pass budget defers on every pass is still
/// judged from its census facts, so the alert fires at 60 minutes while it
/// is deferred, naming the last real reason rather than the deferral.
#[test]
fn a_row_deferred_every_pass_still_alerts() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[])];
    let mut pass = pass(
        &temp,
        prs.clone(),
        vec![report(1, "merge_state:UNSTABLE", None)],
    );
    let mut ledger = established();
    pass.run(&mut ledger, &FakeActs::default());
    pass.reports = vec![pass_budget::deferred_report(
        &prs[0],
        StewardDecision::ArmMergeQueue,
        "budget",
    )];
    let mut alerts = Vec::new();
    for minute in (5..=90).step_by(5) {
        pass.now = now() + chrono::Duration::minutes(minute);
        let report = pass.run(&mut ledger, &FakeActs::default());
        alerts.extend(
            report
                .overdue
                .iter()
                .filter(|row| {
                    row.state == crate::merge_steward::dwell::DwellState::ApprovedStuck
                        && row.escalated
                })
                .map(|row| (minute, row.blocked_on.clone())),
        );
    }
    assert_eq!(alerts, vec![(60, "merge_state:UNSTABLE".to_owned())]);
}

/// The alarm covers pull requests the steward manages. An approved,
/// required-green pull request it does not manage (no managed label, or no
/// handoff receipt at its head) is not one it left unmerged, so it never
/// alerts; the same pull request managed does.
#[test]
fn an_unmanaged_pull_request_never_alerts() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![
        pr(1, Some("SUCCESS"), Some("SUCCESS"), &[]),
        pr(2, Some("SUCCESS"), Some("SUCCESS"), &[]),
        pr(3, Some("SUCCESS"), Some("SUCCESS"), &[]),
    ];
    let mut unmanaged = report(1, "unmanaged", None);
    unmanaged.decision = StewardDecision::Unmanaged;
    let mut no_handoff = report(2, "handoff_missing", None);
    no_handoff.decision = StewardDecision::HandoffMissing;
    let mut pass = pass(
        &temp,
        prs,
        vec![
            unmanaged,
            no_handoff,
            report(3, "merge_state:UNSTABLE", None),
        ],
    );
    let mut ledger = established();
    let mut alerted = Vec::new();
    for minute in (0..=65).step_by(5) {
        pass.now = now() + chrono::Duration::minutes(minute);
        let report = pass.run(&mut ledger, &FakeActs::default());
        alerted.extend(
            report
                .overdue
                .iter()
                .filter(|row| {
                    row.state == crate::merge_steward::dwell::DwellState::ApprovedStuck
                        && row.escalated
                })
                .map(|row| row.pr),
        );
    }
    assert_eq!(alerted, vec![3]);
}

/// Approved, required-green, managed pull requests that are deliberately
/// parked (`owner-decision`, `superseded`, `PARKED/<platform>`), drafts, and
/// queued ones never alert; the same pull request without any of those does.
#[test]
fn parked_draft_and_queued_pull_requests_never_alert() {
    let temp = tempfile::tempdir().unwrap();
    let mut draft = pr(4, Some("SUCCESS"), Some("SUCCESS"), &[]);
    draft.fact.draft = true;
    let mut queued = pr(5, Some("SUCCESS"), Some("SUCCESS"), &[]);
    queued.fact.queue_position = Some(0);
    let prs = vec![
        pr(1, Some("SUCCESS"), Some("SUCCESS"), &["owner-decision"]),
        pr(2, Some("SUCCESS"), Some("SUCCESS"), &["superseded"]),
        pr(3, Some("SUCCESS"), Some("SUCCESS"), &["PARKED/windows"]),
        draft,
        queued,
        pr(6, Some("SUCCESS"), Some("SUCCESS"), &[]),
    ];
    let reports = vec![
        report(1, "excluded_label:owner-decision", None),
        report(2, "excluded_label:superseded", None),
        report(3, "excluded_label:PARKED/windows", None),
        report(4, "draft", None),
        report(5, "queued", None),
        report(6, "merge_state:UNSTABLE", None),
    ];
    let mut pass = pass(&temp, prs, reports);
    let mut ledger = established();
    let mut alerted = Vec::new();
    for minute in (0..=65).step_by(5) {
        pass.now = now() + chrono::Duration::minutes(minute);
        let report = pass.run(&mut ledger, &FakeActs::default());
        alerted.extend(
            report
                .overdue
                .iter()
                .filter(|row| {
                    row.state == crate::merge_steward::dwell::DwellState::ApprovedStuck
                        && row.escalated
                })
                .map(|row| row.pr),
        );
    }
    assert_eq!(alerted, vec![6]);
}
