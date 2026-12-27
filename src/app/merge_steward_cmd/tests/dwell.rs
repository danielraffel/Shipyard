//! Dwell-time limits and the next-to-admit ranking inside a steward pass.
use std::cell::RefCell;

use std::time::{Duration, Instant};

use super::*;
use crate::app::merge_steward_cmd::blocked_on::Stall;
use crate::app::merge_steward_cmd::carried_commits::{CommitList, OpenPr};
use crate::app::merge_steward_cmd::dwell_pass::{self, ActOutcome, DwellActs, DwellInput};
use crate::app::merge_steward_cmd::next_action::{Actor, NextAction};
use crate::merge_steward::dwell::{ActMode, Disposition, DwellPolicy, DwellState};
use crate::merge_steward::next_admit::Tier;
use crate::relay::config::{HostRoute, RelayConfig};
use crate::relay::pass::RelayState;
use crate::relay::transport::{CmuxResult, CmuxRunner, Routes, SendGuard};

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
    // Delivery state is a property of this pass's relay attempt; the feed
    // keeps only the record the page describes.
    let mut reported = serde_json::to_value(&report).unwrap()["overdue"][0].clone();
    let reported = reported.as_object_mut().unwrap();
    reported.remove("page_state");
    reported.remove("page_undelivered");
    assert_eq!(&serde_json::Value::Object(reported.clone()), record);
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
    deadline: Option<std::time::Instant>,
    census: Option<&'a dyn Fn(DateTime<Utc>) -> Vec<StewardRun>>,
    read_page_pr: Option<&'a dyn Fn(u64) -> Result<Value, String>>,
    marker_socket_allowed: Option<&'a dwell_pass::MarkerSocketAllowed<'a>>,
    relay_running: bool,
    autonomy: crate::app::merge_steward_cmd::autonomy_pass::Control,
}

impl Pass<'_> {
    fn run(&self, ledger: &mut StewardLedger, acts: &FakeActs) -> dwell_pass::DwellRepoReport {
        self.run_pass(ledger, acts, &|_, _, _, _| Err("no lead target".to_owned()))
    }

    fn run_with_page(
        &self,
        ledger: &mut StewardLedger,
        acts: &FakeActs,
        page_lead: &dwell_pass::LeadPage<'_>,
    ) -> dwell_pass::DwellRepoReport {
        let report = self.run_pass(ledger, acts, page_lead);
        if self.apply {
            crate::app::merge_steward_cmd::save_ledger(
                &self.temp.path().join("ledger.json"),
                ledger,
            )
            .unwrap();
        }
        report
    }

    fn run_pass(
        &self,
        ledger: &mut StewardLedger,
        acts: &FakeActs,
        page_lead: &dwell_pass::LeadPage<'_>,
    ) -> dwell_pass::DwellRepoReport {
        self.with_input(page_lead, |input| {
            let mut report = dwell_pass::run(input, &self.reports, ledger, acts);
            dwell_pass::deliver_pages(input, ledger, &mut report);
            report
        })
    }

    fn with_input<T>(
        &self,
        page_lead: &dwell_pass::LeadPage<'_>,
        run: impl FnOnce(&DwellInput<'_>) -> T,
    ) -> T {
        let policy = policy();
        let state_dir = self.temp.path().join("state");
        let input = DwellInput {
            autonomy: &self.autonomy,
            observation: &self.observation,
            policy: &policy,
            dwell_policy: &self.dwell_policy,
            listing: self.listing.as_deref(),
            apply: self.apply,
            ledger_path: &self.temp.path().join("ledger.json"),
            state_dir: Some(&state_dir),
            relay_running: self.relay_running,
            page_lead,
            read_page_pr: self.read_page_pr.unwrap_or(&|_| Ok(unowned_live_pr())),
            marker_socket_allowed: self.marker_socket_allowed.unwrap_or(&|_| Ok(false)),
            marker_route_active: &|owner, _| Ok(owner.host == "m5" && owner.surface.is_some()),
            now: self.now,
            deadline: self.deadline,
            completed_merge_group_runs: self.census,
        };
        run(&input)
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

fn unowned_live_pr() -> Value {
    json!({"state":"open", "base":{"ref":"main"}, "head":{"sha":HEAD, "repo":{"full_name":"owner/repo"}}, "body":""})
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
        deadline: None,
        census: None,
        read_page_pr: None,
        marker_socket_allowed: None,
        relay_running: true,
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

/// pulp#13731: every check green, including `review-verdict`, yet the guard
/// found no verdict naming the head. It ranks as needing review, and the fleet
/// row is not approved-green.
#[test]
fn a_green_approval_check_does_not_rank_a_head_waiting_on_a_verdict_approved_green() {
    let temp = tempfile::tempdir().unwrap();
    let prs = vec![pr(13731, Some("SUCCESS"), Some("SUCCESS"), &[])];
    let reports = vec![report(13731, "no_verdict", Some(3))];
    let pass = pass(&temp, prs, reports);
    let mut ledger = established();
    let report = pass.run(&mut ledger, &FakeActs::default());
    let tiers: Vec<Tier> = report.next_to_admit.iter().map(|row| row.tier).collect();
    assert_eq!(tiers, vec![Tier::GreenNeedsReview]);
    assert!(
        report
            .fleet_rows
            .iter()
            .all(|row| row["approved_green"] == json!(false)),
        "{:?}",
        report.fleet_rows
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
    let mut pass = pass(&temp, prs, reports);
    pass.dwell_policy = DwellPolicy::from_table(
        &"[auto_merge.dwell]\npage_lead_from_level = 0"
            .parse()
            .unwrap(),
    );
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

#[derive(Default)]
struct PageRunner {
    messages: RefCell<Vec<String>>,
    calls: RefCell<Vec<(bool, Option<Instant>)>>,
    feed_path: Option<std::path::PathBuf>,
    fail_first_probe: bool,
    expire_on_probe: bool,
    fail_send: bool,
}

impl CmuxRunner for PageRunner {
    fn run(
        &self,
        _route: &HostRoute,
        args: &[String],
        stdin: Option<&str>,
        deadline: Option<Instant>,
    ) -> CmuxResult {
        let mut calls = self.calls.borrow_mut();
        calls.push((stdin.is_some(), deadline));
        if let Some(message) = stdin {
            assert!(
                args.windows(3)
                    .any(|args| args == ["agent", "message", "surface:lead"])
            );
            if let Some(path) = &self.feed_path {
                let feed = fs::read_to_string(path).expect("feed exists before transport");
                assert_eq!(
                    feed.lines()
                        .filter(|line| line.contains("\"page_lead\":true"))
                        .count(),
                    1
                );
            }
            self.messages.borrow_mut().push(message.to_owned());
            return CmuxResult {
                deadline_before_launch: false,
                failed_before_launch: false,
                ok: !self.fail_send,
                output: "acknowledgement lost".to_owned(),
            };
        }
        if self.expire_on_probe {
            std::thread::sleep(
                deadline
                    .expect("probe deadline")
                    .saturating_duration_since(Instant::now()),
            );
        }
        CmuxResult {
            deadline_before_launch: false,
            failed_before_launch: false,
            ok: !(self.expire_on_probe || self.fail_first_probe && calls.len() == 1),
            output: String::new(),
        }
    }
}

fn lead_pager<'a>(
    config: &'a RelayConfig,
    runner: &'a dyn CmuxRunner,
) -> impl Fn(&str, &str, &mut Routes, SendGuard<'_>) -> Result<String, String> + 'a {
    |repo, message, routes, guard| {
        dwell_pass::page_lead(config, runner, repo, message, routes, guard)
    }
}

fn lead_config(mode: &str) -> crate::relay::config::RelayConfig {
    crate::relay::config::parse(
        &format!(
            r#"[relay]
mode = "{mode}"
host_name = "m3"
sockets = [""]
[relay.repo."owner/repo"]
lead = "m3/surface:lead"
"#
        )
        .parse()
        .unwrap(),
    )
    .unwrap()
}

#[test]
fn dwell_lead_pages_only_from_level_three_and_once_even_after_restart() {
    let temp = tempfile::tempdir().unwrap();
    let pass = pass(
        &temp,
        vec![pr(1, None, None, &[]), pr(2, None, None, &[])],
        vec![
            report(1, "no_verdict", Some(120)),
            report(2, "held", Some(60)),
        ],
    );
    let config = lead_config("send");
    let runner = PageRunner {
        feed_path: Some(temp.path().join("state/steward-dwell/overdue.jsonl")),
        ..PageRunner::default()
    };
    let page_lead = lead_pager(&config, &runner);
    let report = pass.run_with_page(&mut established(), &FakeActs::default(), &page_lead);
    assert_eq!(report.overdue[0].owner.route, "feed");
    assert_eq!(report.overdue[0].level, 3);
    assert_eq!(report.overdue[1].level, 2);
    assert!(report.overdue[0].page_delivered.is_some());
    let snapshot = json!({"repos": [{"dwell": report}]});
    let relay_events = crate::relay::steward_overdue(&snapshot).events;
    assert!(
        !relay_events.contains_key(&1),
        "relay must not repeat the page"
    );
    assert!(
        relay_events.contains_key(&2),
        "existing lower-level relay events remain"
    );

    let mut ledger: StewardLedger =
        serde_json::from_str(&fs::read_to_string(temp.path().join("ledger.json")).unwrap())
            .unwrap();
    pass.run_with_page(&mut ledger, &FakeActs::default(), &page_lead);
    assert_eq!(
        *runner.messages.borrow(),
        [
            "shipyard-relay: owner/repo#1 state=needs_review over_minutes=100 level=3 next_action=next for #1"
        ]
    );
}

fn reload_dwell_ledger(temp: &tempfile::TempDir) -> StewardLedger {
    serde_json::from_str(&fs::read_to_string(temp.path().join("ledger.json")).unwrap()).unwrap()
}

fn dwell_feed(temp: &tempfile::TempDir) -> Vec<Value> {
    fs::read_to_string(temp.path().join("state/steward-dwell/overdue.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn dwell_lead_retries_pages_deferred_by_the_cap_after_restart() {
    let temp = tempfile::tempdir().unwrap();
    let pass = pass(
        &temp,
        (1..=6).map(|n| pr(n, None, None, &[])).collect(),
        (1..=6).map(|n| report(n, "no_verdict", Some(80))).collect(),
    );
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    let first = pass.run_with_page(&mut established(), &FakeActs::default(), &page);
    let sent = runner.messages.borrow().len();
    assert!(sent > 0 && sent < 6);
    assert!(
        first
            .overdue
            .iter()
            .any(|row| row.page_state == Some("deferred"))
    );

    let second = pass.run_with_page(&mut reload_dwell_ledger(&temp), &FakeActs::default(), &page);
    assert!(
        second
            .overdue
            .iter()
            .any(|row| row.page_delivered.is_some())
    );
    assert_eq!(runner.messages.borrow().len(), 6);
}

#[test]
fn dwell_lead_retries_a_page_after_a_tick_with_no_budget() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, None, None, &[])],
        vec![report(1, "no_verdict", Some(80))],
    );
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    pass.deadline = Some(Instant::now());
    let first = pass.run_with_page(&mut established(), &FakeActs::default(), &page);
    assert_eq!(first.overdue[0].page_state, Some("deferred"));
    assert!(runner.calls.borrow().is_empty());

    pass.deadline = None;
    let second = pass.run_with_page(&mut reload_dwell_ledger(&temp), &FakeActs::default(), &page);
    assert!(second.overdue[0].page_delivered.is_some());
    assert_eq!(runner.messages.borrow().len(), 1);
}

#[test]
fn dwell_pending_author_page_stays_with_the_steward_until_paging_is_disabled() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, None, None, &[])],
        vec![report(1, "merge_state:DIRTY", Some(120))],
    );
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    pass.deadline = Some(Instant::now());
    let deferred = pass.run_with_page(&mut established(), &FakeActs::default(), &page);
    assert_eq!(deferred.pending_lead_pages.len(), 1);
    let snapshot = json!({"repos": [{"dwell": deferred}]});
    assert!(crate::relay::steward_overdue(&snapshot).events.is_empty());

    pass.deadline = None;
    pass.dwell_policy.page_lead_from_level = 0;
    let disabled = pass.run_with_page(&mut reload_dwell_ledger(&temp), &FakeActs::default(), &page);
    assert!(disabled.pending_lead_pages.is_empty());
    assert!(runner.calls.borrow().is_empty());
    let snapshot = json!({"repos": [{"dwell": disabled}]});
    assert!(
        crate::relay::steward_overdue(&snapshot)
            .events
            .contains_key(&1)
    );

    pass.dwell_policy.page_lead_from_level = 3;
    let resumed = pass.run_with_page(&mut reload_dwell_ledger(&temp), &FakeActs::default(), &page);
    assert!(resumed.pending_lead_pages.is_empty());
    assert!(runner.calls.borrow().is_empty());
}

#[test]
fn dwell_lead_restores_pending_on_disk_before_the_final_save() {
    let temp = tempfile::tempdir().unwrap();
    let pass = pass(
        &temp,
        vec![pr(1, None, None, &[])],
        vec![report(1, "no_verdict", Some(80))],
    );
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = |repo: &str, message: &str, routes: &mut Routes, guard: SendGuard<'_>| {
        let deadline = Instant::now() + Duration::from_millis(250);
        dwell_pass::page_lead(
            &config,
            &runner,
            repo,
            message,
            routes,
            SendGuard {
                deadline: Some(deadline),
                before_send: &mut || {
                    (guard.before_send)()?;
                    let ledger = reload_dwell_ledger(&temp);
                    assert!(
                        !ledger.dwell["owner/repo@main"]
                            .pending_lead_pages
                            .is_empty()
                    );
                    std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                    Ok(())
                },
            },
        )
    };
    let report = pass.run_pass(&mut established(), &FakeActs::default(), &page);
    assert_eq!(report.overdue[0].page_state, Some("deferred"));
    assert!(runner.messages.borrow().is_empty());
    let mut restarted = reload_dwell_ledger(&temp);
    let disk = &restarted.dwell["owner/repo@main"];
    assert_eq!(disk.pending_lead_pages.len(), 1);
    assert!(disk.attempted_lead_pages.is_empty());
    pass.run_with_page(
        &mut restarted,
        &FakeActs::default(),
        &lead_pager(&config, &runner),
    );
    assert_eq!(runner.messages.borrow().len(), 1);
}

#[test]
fn dwell_restart_preserves_an_ambiguous_legacy_attempt_without_a_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, None, None, &[])],
        vec![report(1, "merge_state:DIRTY", Some(120))],
    );
    let mut ledger = established();
    pass.deadline = Some(Instant::now());
    pass.run_with_page(
        &mut ledger,
        &FakeActs::default(),
        &|_, _, _, _| unreachable!(),
    );

    let state = ledger.dwell.get_mut("owner/repo@main").unwrap();
    state.attempted_lead_pages = std::mem::take(&mut state.pending_lead_pages);
    save_ledger(&temp.path().join("ledger.json"), &ledger).unwrap();

    pass.deadline = None;
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    pass.run_with_page(&mut reload_dwell_ledger(&temp), &FakeActs::default(), &page);
    assert!(runner.messages.borrow().is_empty());
    let restarted = reload_dwell_ledger(&temp);
    assert_eq!(
        restarted.dwell["owner/repo@main"]
            .attempted_lead_pages
            .len(),
        1,
        "an ambiguous old attempt remains fenced"
    );
}

#[test]
fn dwell_restart_at_the_receipt_and_launch_boundaries() {
    for (receipt_written, launched) in [(false, false), (true, false), (true, true)] {
        let temp = tempfile::tempdir().unwrap();
        let pass = pass(
            &temp,
            vec![pr(1, None, None, &[])],
            vec![report(1, "merge_state:DIRTY", Some(120))],
        );
        let sends = std::cell::Cell::new(0);
        let receipt_root = temp.path().join("state/relay/dwell-delivery");
        let crash = |_: &str, _: &str, _: &mut Routes, guard: SendGuard<'_>| {
            if !receipt_written {
                let lock = fs::read_dir(&receipt_root)
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap();
                fs::create_dir(lock.path().with_extension("json")).unwrap();
            }
            assert_eq!((guard.before_send)().is_ok(), receipt_written);
            if launched {
                sends.set(sends.get() + 1);
            }
            panic!("interrupt delivery");
        };
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pass.run_pass(&mut established(), &FakeActs::default(), &crash);
        }));
        assert!(interrupted.is_err());
        let mut ledger = reload_dwell_ledger(&temp);
        assert_eq!(ledger.dwell["owner/repo@main"].pending_lead_pages.len(), 1);

        if !receipt_written {
            let lock = fs::read_dir(&receipt_root)
                .unwrap()
                .flatten()
                .find(|entry| entry.path().extension().is_some_and(|ext| ext == "lock"))
                .unwrap();
            fs::remove_dir(lock.path().with_extension("json")).unwrap();
        }
        let retry = |_: &str, _: &str, _: &mut Routes, guard: SendGuard<'_>| {
            (guard.before_send)()?;
            sends.set(sends.get() + 1);
            Ok("cmux".to_owned())
        };
        let restarted = pass.run_with_page(&mut ledger, &FakeActs::default(), &retry);
        assert_eq!(
            restarted.overdue[0].page_state,
            Some(if receipt_written {
                "already_attempted"
            } else {
                "delivered"
            })
        );
        assert_eq!(sends.get(), usize::from(!receipt_written || launched));
    }
}

#[cfg(unix)]
#[test]
fn dwell_lead_restores_only_a_prelaunch_timeout() {
    use crate::relay::transport::ProcessRunner;
    use std::os::unix::fs::PermissionsExt;

    struct LocalCmux {
        executable: String,
        skip_launch: bool,
    }

    impl CmuxRunner for LocalCmux {
        fn run(
            &self,
            route: &HostRoute,
            args: &[String],
            stdin: Option<&str>,
            deadline: Option<Instant>,
        ) -> CmuxResult {
            if stdin.is_none() {
                return PageRunner::default().run(route, args, stdin, deadline);
            }
            assert!(route.ssh.is_none());
            ProcessRunner {
                timeout: Duration::from_millis(500),
            }
            .run(
                &HostRoute {
                    cmux: self.executable.clone(),
                    ..route.clone()
                },
                args,
                stdin,
                self.skip_launch.then(Instant::now),
            )
        }
    }

    for skip_launch in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let executable = temp.path().join("fake-cmux");
        let launched = temp.path().join("launched");
        fs::write(
            &executable,
            format!(
                "#!/bin/sh\nprintf started > '{}'\nexec /bin/sleep 30\n",
                launched.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let pass = pass(
            &temp,
            vec![pr(1, None, None, &[])],
            vec![report(1, "merge_state:DIRTY", Some(120))],
        );
        let config = lead_config("send");
        let runner = LocalCmux {
            executable: executable.to_str().unwrap().to_owned(),
            skip_launch,
        };
        let first = pass.run_pass(
            &mut established(),
            &FakeActs::default(),
            &lead_pager(&config, &runner),
        );
        assert_eq!(launched.exists(), !skip_launch);
        if skip_launch {
            assert_eq!(first.overdue[0].page_state, Some("deferred"));
        } else {
            assert_eq!(first.overdue[0].page_state, Some("undelivered"));
            assert!(
                first.overdue[0]
                    .page_undelivered
                    .as_ref()
                    .unwrap()
                    .contains("timed out")
            );
        }
        let mut restarted = reload_dwell_ledger(&temp);
        let disk = &restarted.dwell["owner/repo@main"];
        assert_eq!(disk.pending_lead_pages.len(), usize::from(skip_launch));
        assert_eq!(disk.attempted_lead_pages.len(), usize::from(!skip_launch));
        let retry = PageRunner::default();
        pass.run_with_page(
            &mut restarted,
            &FakeActs::default(),
            &lead_pager(&config, &retry),
        );
        assert_eq!(retry.messages.borrow().len(), usize::from(skip_launch));
    }
}

#[test]
fn dwell_lead_attempt_fences_relay_after_success_or_lost_acknowledgement() {
    for fail_send in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let mut pass = pass(
            &temp,
            (1..=4).map(|n| pr(n, None, None, &[])).collect(),
            vec![
                report(1, "merge_state:DIRTY", Some(120)),
                report(2, "merge_state:DIRTY", Some(120)),
                report(3, "merge_state:DIRTY", Some(35)),
                report(4, "merge_state:DIRTY", Some(120)),
            ],
        );
        let state_dir = temp.path().join("state");
        let owner = crate::owner_registry::OwnerRecord {
            schema: 1,
            pr: 2,
            repo: "owner/repo".to_owned(),
            host: "m3".to_owned(),
            client: crate::owner_registry::Client::Codex,
            cmux_socket: None,
            surface: Some("surface:owner".to_owned()),
            agent: None,
            session: Some("session-2".to_owned()),
            registered_at: now(),
            source: crate::owner_registry::Source::Ship,
            released: false,
        };
        crate::owner_registry::save(&state_dir, &owner).unwrap();
        let remote = crate::owner_registry::OwnerRecord {
            pr: 4,
            host: "m5".to_owned(),
            ..owner
        };
        let marker = crate::owner_registry::render_marker(&remote);
        let owner_read = |number: u64| {
            if number == 4 {
                Ok(
                    json!({"state":"open", "base":{"ref":"main"}, "head":{"sha":HEAD, "repo":{"full_name":"owner/repo"}}, "body":marker}),
                )
            } else {
                Ok(unowned_live_pr())
            }
        };
        pass.read_page_pr = Some(&owner_read);
        let config = lead_config("send");
        let runner = PageRunner {
            fail_send,
            ..PageRunner::default()
        };
        let page = lead_pager(&config, &runner);
        let first = pass.run_pass(&mut established(), &FakeActs::default(), &page);
        assert_eq!(runner.messages.borrow().len(), 1);
        let remote_row = first.overdue.iter().find(|row| row.pr == 4).unwrap();
        assert_eq!(remote_row.owner.route, "relay");
        assert_eq!(remote_row.owner.host.as_deref(), Some("m5"));
        assert!(!remote_row.page_lead);
        assert_eq!(
            first
                .overdue
                .iter()
                .find(|row| row.pr == 1)
                .unwrap()
                .page_delivered
                .is_some(),
            !fail_send
        );
        pass.now += chrono::Duration::minutes(1);
        let later = pass.run_pass(&mut reload_dwell_ledger(&temp), &FakeActs::default(), &page);
        assert_eq!(runner.messages.borrow().len(), 1);
        assert!(later.overdue.iter().all(|row| row.page_state.is_none()));
        for report in [first, later] {
            let snapshot = json!({"repos": [{"dwell": report}]});
            let notices = crate::relay::steward_overdue(&snapshot);
            assert_eq!(
                notices.events.keys().copied().collect::<Vec<_>>(),
                [2, 3, 4]
            );
        }
    }
}

#[test]
fn dwell_lead_unreachable_pages_do_not_starve_a_reachable_page() {
    let temp = tempfile::tempdir().unwrap();
    let pass = pass(
        &temp,
        (1..=6).map(|n| pr(n, None, None, &[])).collect(),
        (1..=6)
            .zip((84..=89).rev())
            .map(|(n, age)| report(n, "no_verdict", Some(age)))
            .collect(),
    );
    let probes = RefCell::new(Vec::new());
    let page = |_: &str, message: &str, _: &mut Routes, guard: SendGuard<'_>| {
        probes.borrow_mut().push(message.to_owned());
        if message.contains("owner/repo#6 ") {
            (guard.before_send)()?;
            Ok("cmux".to_owned())
        } else {
            Err("no cmux socket knows the surface".to_owned())
        }
    };
    pass.run_with_page(&mut established(), &FakeActs::default(), &page);
    assert_eq!(probes.borrow().len(), 5);
    assert!(
        probes
            .borrow()
            .iter()
            .all(|message| !message.contains("owner/repo#6 "))
    );
    probes.borrow_mut().clear();
    let later = pass.run_with_page(&mut reload_dwell_ledger(&temp), &FakeActs::default(), &page);
    assert_eq!(probes.borrow().len(), 5);
    assert!(probes.borrow()[0].contains("owner/repo#6 "));
    assert_eq!(
        later
            .overdue
            .iter()
            .find(|row| row.pr == 6)
            .unwrap()
            .page_state,
        Some("delivered")
    );
}

#[test]
fn dwell_lead_planning_leaves_the_deadline_for_native_arm_before_paging() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, None, None, &[])],
        vec![report(1, "no_verdict", Some(80))],
    );
    let calls = std::cell::Cell::new(0);
    let reads = std::cell::Cell::new(0);
    let read = |_| {
        reads.set(reads.get() + 1);
        Ok(unowned_live_pr())
    };
    pass.read_page_pr = Some(&read);
    let page = |_: &str, _: &str, _: &mut Routes, _: SendGuard<'_>| {
        calls.set(calls.get() + 1);
        Err("unreachable".to_owned())
    };
    pass.with_input(&page, |input| {
        let mut ledger = established();
        let mut report = dwell_pass::run(input, &pass.reports, &mut ledger, &FakeActs::default());
        assert_eq!(calls.get(), 0);
        assert_eq!(reads.get(), 0);
        assert_eq!(report.escalations_new, 1);
        dwell_pass::deliver_pages(input, &mut ledger, &mut report);
        assert_eq!(calls.get(), 1);
        assert_eq!(reads.get(), 1);
    });
}

#[test]
fn page_owner_read_failure_or_moved_head_keeps_the_page_pending() {
    for live in [
        Err("HTTP 502".to_owned()),
        Ok(
            json!({"state":"open", "base":{"ref":"main"}, "head":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "repo":{"full_name":"owner/repo"}}, "body":""}),
        ),
        Ok(
            json!({"state":"open", "base":{"ref":"main"}, "head":{"sha":HEAD, "repo":{"full_name":"owner/repo"}}}),
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let mut pass = pass(
            &temp,
            vec![pr(1, None, None, &[])],
            vec![report(1, "no_verdict", Some(80))],
        );
        let read = |_: u64| live.clone();
        pass.read_page_pr = Some(&read);
        let sends = std::cell::Cell::new(0);
        let page = |_: &str, _: &str, _: &mut Routes, _: SendGuard<'_>| {
            sends.set(sends.get() + 1);
            Ok("cmux".to_owned())
        };
        let result = pass.run_with_page(&mut established(), &FakeActs::default(), &page);
        assert_eq!(sends.get(), 0);
        assert_eq!(result.pending_lead_pages.len(), 1);
        assert_eq!(result.overdue[0].page_state, Some("deferred"));
        assert!(result.overdue[0].page_lead);
    }
}

#[test]
fn an_open_fork_at_the_observed_head_can_page_the_lead() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, None, None, &[])],
        vec![report(1, "no_verdict", Some(80))],
    );
    let read_fork = |_| {
        let mut live = unowned_live_pr();
        live["head"]["repo"]["full_name"] = json!("contributor/fork");
        Ok(live)
    };
    pass.read_page_pr = Some(&read_fork);
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    let result = pass.run_with_page(&mut established(), &FakeActs::default(), &page);
    assert_eq!(result.overdue[0].page_state, Some("delivered"));
    assert!(result.pending_lead_pages.is_empty());
}

#[test]
fn fork_marker_cannot_suppress_the_lead_without_an_owner_route() {
    for (token, fork) in [
        ("no_verdict", true),
        ("merge_state:DIRTY", true),
        ("merge_state:DIRTY", false),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let mut pass = pass(
            &temp,
            vec![pr(1, None, None, &[])],
            vec![report(1, token, Some(240))],
        );
        let read = |_| {
            let mut live = unowned_live_pr();
            if fork {
                live["head"]["repo"]["full_name"] = json!("contributor/fork");
            }
            live["body"] =
                json!("<!-- shipyard-owner: host=unknown surface=surface:unroutable -->");
            Ok(live)
        };
        pass.read_page_pr = Some(&read);
        let config = lead_config("send");
        let runner = PageRunner::default();
        pass.run_with_page(
            &mut established(),
            &FakeActs::default(),
            &lead_pager(&config, &runner),
        );
        assert_eq!(
            runner.messages.borrow().len(),
            1,
            "fork marker suppressed {token}"
        );
    }
}

#[test]
fn retargeted_pr_at_same_head_defers_main_and_stacked_pages() {
    for stacked_pr in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let mut pass = pass(
            &temp,
            vec![pr(1, None, None, &[])],
            vec![report(1, "no_verdict", Some(240))],
        );
        pass.dwell_policy.page_lead_from_level = 1;
        pass.dwell_policy.act = ActMode::Off;
        let read = |_| {
            let mut live = unowned_live_pr();
            live["base"]["ref"] = json!("new-base");
            Ok(live)
        };
        pass.read_page_pr = Some(&read);
        let mut ledger = established();
        if stacked_pr {
            pass.observation.prs.clear();
            pass.reports.clear();
            pass.listing = Some(vec![stacked(20, "branch-7", 7)]);
            pass.run(&mut ledger, &FakeActs::default());
            pass.now += chrono::Duration::days(1);
        }
        let config = lead_config("send");
        let runner = PageRunner::default();
        let result = pass.run_with_page(
            &mut ledger,
            &FakeActs::default(),
            &lead_pager(&config, &runner),
        );
        assert_eq!(
            runner.messages.borrow().len(),
            0,
            "retargeted PR received a page"
        );
        assert_eq!(result.pending_lead_pages.len(), 1);
        assert_eq!(
            result.overdue[0].page_undelivered.as_deref(),
            Some("page no longer current: base changed or unreadable")
        );
    }
}

#[test]
fn owner_registered_after_planning_receives_the_author_notice() {
    let temp = tempfile::tempdir().unwrap();
    let pass = pass(
        &temp,
        vec![pr(1, None, None, &[])],
        vec![report(1, "merge_state:DIRTY", Some(240))],
    );
    let page = |_: &str, _: &str, _: &mut Routes, _: SendGuard<'_>| {
        panic!("an owned PR must not page the lead")
    };
    pass.with_input(&page, |input| {
        let mut ledger = established();
        let mut result = dwell_pass::run(input, &pass.reports, &mut ledger, &FakeActs::default());
        let record = crate::owner_registry::OwnerRecord {
            schema: 1,
            pr: 1,
            repo: "owner/repo".to_owned(),
            host: "m5".to_owned(),
            client: crate::owner_registry::Client::Codex,
            cmux_socket: None,
            surface: Some("surface:owner".to_owned()),
            agent: None,
            session: Some("session-1".to_owned()),
            registered_at: now(),
            source: crate::owner_registry::Source::Ship,
            released: false,
        };
        crate::owner_registry::save(&temp.path().join("state"), &record).unwrap();
        dwell_pass::deliver_pages(input, &mut ledger, &mut result);
        assert_eq!(result.overdue[0].owner.route, "relay");
        assert!(result.pending_lead_pages.is_empty());
        let feed = dwell_feed(&temp);
        assert_eq!(feed.len(), 1);
        assert_eq!(feed[0]["owner"]["route"], "relay");
        let snapshot = json!({"repos": [{"dwell": result}]});
        assert_eq!(crate::relay::steward_overdue(&snapshot).events[&1].len(), 1);
    });
}

#[test]
fn page_owner_read_is_capped_and_shared_across_pending_levels() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        (1..=6).map(|n| pr(n, None, None, &[])).collect(),
        (1..=6).map(|n| report(n, "no_verdict", Some(80))).collect(),
    );
    let reads = RefCell::new(Vec::new());
    let read = |number: u64| {
        reads.borrow_mut().push(number);
        Ok(unowned_live_pr())
    };
    pass.read_page_pr = Some(&read);
    let page = |_: &str, _: &str, _: &mut Routes, _: SendGuard<'_>| Err("unreachable".to_owned());
    pass.run_with_page(&mut established(), &FakeActs::default(), &page);
    assert_eq!(reads.borrow().len(), 5);
    reads.borrow_mut().clear();

    pass.reports = vec![report(1, "no_verdict", Some(160))];
    pass.observation.prs.truncate(1);
    pass.now += chrono::Duration::minutes(80);
    pass.run_with_page(&mut reload_dwell_ledger(&temp), &FakeActs::default(), &page);
    assert_eq!(
        reads.borrow().iter().filter(|&&number| number == 1).count(),
        1
    );
}

#[test]
fn body_marker_socket_is_checked_and_never_saved_as_a_local_registration() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, None, None, &[])],
        vec![report(1, "merge_state:DIRTY", Some(120))],
    );
    let read = |_| {
        let mut live = unowned_live_pr();
        live["body"] =
            json!("<!-- shipyard-owner: host=m5 surface=surface:owner socket=/unchecked.sock -->");
        Ok(live)
    };
    let checked = std::cell::Cell::new(false);
    let socket = |value: &str| {
        checked.set(true);
        Ok(value == "/allowed.sock")
    };
    pass.read_page_pr = Some(&read);
    pass.marker_socket_allowed = Some(&socket);
    let result = pass.run_with_page(&mut established(), &FakeActs::default(), &|_, _, _, _| {
        panic!("marker owner should receive the notice")
    });
    assert!(checked.get());
    assert_eq!(result.overdue[0].owner.route, "relay");
    assert!(crate::owner_registry::load(&temp.path().join("state"), "owner/repo", 1).is_none());
}

#[test]
fn simultaneous_dwells_keep_separate_feed_records_on_owner_transfer() {
    use crate::merge_steward::dwell::DwellState::{ApprovedStuck, Dirty};

    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[])],
        vec![report(1, "merge_state:DIRTY", None)],
    );
    pass.dwell_policy.page_lead_from_level = 1;
    pass.dwell_policy.limits.insert(Dirty, 60);
    pass.dwell_policy.limits.insert(ApprovedStuck, 60);
    let read = |_| {
        let mut live = unowned_live_pr();
        live["body"] = json!("<!-- shipyard-owner: host=m5 surface=surface:owner -->");
        Ok(live)
    };
    pass.read_page_pr = Some(&read);
    let mut ledger = established();
    pass.run(&mut ledger, &FakeActs::default());
    pass.now += chrono::Duration::minutes(61);
    for number in 2..=5 {
        pass.observation.prs.push(pr(number, None, None, &[]));
        pass.reports.push(report(number, "no_verdict", Some(240)));
    }
    pass.run(&mut ledger, &FakeActs::default());

    let mut feed: Vec<_> = dwell_feed(&temp)
        .into_iter()
        .filter(|row| row["pr"] == 1)
        .collect();
    feed.sort_by_key(|row| row["state"].as_str().unwrap().to_owned());
    assert_eq!(
        feed.iter()
            .map(|row| row["state"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["approved_stuck", "dirty"]
    );
    assert_eq!(feed[0]["entered_at"], feed[1]["entered_at"]);
    assert_eq!(feed[0]["level"], feed[1]["level"]);
    assert_eq!(feed[0]["head"], feed[1]["head"]);
    assert_eq!(feed[0]["owner"]["route"], "feed");
    assert_eq!(feed[0]["page_lead"], true);
    assert_eq!(feed[1]["owner"]["route"], "relay");
    assert!(feed[1].get("page_lead").is_none());
}

#[test]
fn a_late_owner_transfer_updates_the_original_feed_row() {
    for rotated in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let mut pass = pass(
            &temp,
            vec![pr(1, None, None, &[])],
            vec![report(1, "merge_state:DIRTY", Some(120))],
        );
        let read = |_| {
            let mut live = unowned_live_pr();
            live["body"] = json!("<!-- shipyard-owner: host=m5 surface=surface:owner -->");
            Ok(live)
        };
        pass.deadline = Some(Instant::now());
        let mut ledger = established();
        pass.run(&mut ledger, &FakeActs::default());
        let initial = dwell_feed(&temp);
        assert_eq!(initial[0]["page_lead"], true);

        let current = temp.path().join("state/steward-dwell/overdue.jsonl");
        let archived = current.with_extension("jsonl.1");
        let path = if rotated {
            fs::rename(&current, &archived).unwrap();
            fs::write(&current, "").unwrap();
            &archived
        } else {
            &current
        };
        pass.now += chrono::Duration::minutes(1);
        pass.deadline = None;
        pass.read_page_pr = Some(&read);
        let report = pass.run(&mut ledger, &FakeActs::default());
        assert_eq!(report.escalations_new, 0);
        let feed: Vec<Value> = fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(feed.len(), 1);
        assert_eq!(feed[0]["owner"]["route"], "relay");
        assert!(feed[0].get("page_lead").is_none());
        assert_eq!(feed[0]["at"], initial[0]["at"]);
        assert_eq!(feed[0]["escalated"], true);
    }
}

#[derive(Clone, Copy)]
enum OwnerSend {
    Accepted,
    Unreachable,
    Unknown,
}

struct DwellRelayRunner {
    owner: OwnerSend,
    sent_to: RefCell<Vec<String>>,
}

impl CmuxRunner for DwellRelayRunner {
    fn run(
        &self,
        _: &HostRoute,
        args: &[String],
        stdin: Option<&str>,
        _: Option<Instant>,
    ) -> CmuxResult {
        let surface = if stdin.is_some() {
            &args[args.len() - 5]
        } else {
            &args[args.len() - 3]
        };
        let ok = if surface == "surface:owner" {
            if stdin.is_some() {
                self.sent_to.borrow_mut().push(surface.clone());
                matches!(self.owner, OwnerSend::Accepted)
            } else {
                !matches!(self.owner, OwnerSend::Unreachable)
            }
        } else {
            if stdin.is_some() {
                self.sent_to.borrow_mut().push(surface.clone());
            }
            surface == "surface:repair"
        };
        CmuxResult {
            ok,
            deadline_before_launch: false,
            failed_before_launch: false,
            output: String::new(),
        }
    }
}

fn run_dwell_relay(
    temp: &tempfile::TempDir,
    config: &RelayConfig,
    report: &dwell_pass::DwellRepoReport,
    live: &Value,
    runner: &DwellRelayRunner,
    state: &mut RelayState,
) -> crate::relay::pass::PassReport {
    use crate::relay::pass::{PassInput, run_pass};
    let body = &live["body"];
    let gh = |args: &[String]| {
        assert!(!args.iter().any(|arg| arg.contains("mutation")));
        Ok(json!({"data": {"repository": {
            "defaultBranchRef": {"name": "main"},
            "open": {"nodes": [{"number": 1, "body": body, "isDraft": false}]},
            "pr1": {"id": "PR_1", "number": 1, "state": "OPEN", "isDraft": false,
                "headRefOid": live["head"]["sha"], "baseRefName": live["base"]["ref"],
                "baseRefOid": live["base"]["sha"], "body": body,
                "headRepository": {"nameWithOwner": live["head"]["repo"]["full_name"]},
                "mergeStateStatus": "CLEAN"},
        }}})
        .to_string())
    };
    let state_dir = temp.path().join("state");
    let notices = crate::relay::steward_overdue(&json!({"repos": [{"dwell": report}]}));
    run_pass(
        &PassInput {
            config,
            repos: &["owner/repo".to_owned()],
            local_host: "m3",
            mode: crate::relay::config::Mode::Send,
            state_dir: &state_dir,
            now: now(),
            gh: &gh,
            runner,
            steward: &|_| BTreeMap::default(),
            steward_overdue: &|_| notices.clone(),
            persist: None,
            ready: None,
        },
        state,
    )
}

#[test]
fn only_unattempted_owner_notices_return_to_the_lead() {
    let body = "<!-- shipyard-owner: host=m5 surface=surface:owner -->";
    for owner in [
        OwnerSend::Accepted,
        OwnerSend::Unreachable,
        OwnerSend::Unknown,
    ] {
        let temp = tempfile::tempdir().unwrap();
        let mut pass = pass(
            &temp,
            vec![pr(1, None, None, &[])],
            vec![report(1, "merge_state:DIRTY", Some(120))],
        );
        let read = |_| {
            let mut live = unowned_live_pr();
            live["body"] = json!(body);
            Ok(live)
        };
        pass.read_page_pr = Some(&read);
        let config = crate::relay::config::parse(
            &r#"[relay]
mode = "send"
host_name = "m3"
sockets = [""]
comment_fallback = false
[relay.hosts.m5]
ssh = "m5"
[relay.repo."owner/repo"]
lead = "m3/surface:lead"
"#
            .parse()
            .unwrap(),
        )
        .unwrap();
        let direct = PageRunner::default();
        let page = lead_pager(&config, &direct);
        let first = pass.run_with_page(&mut established(), &FakeActs::default(), &page);
        assert_eq!(first.overdue[0].owner.route, "relay");
        let runner = DwellRelayRunner {
            owner,
            sent_to: RefCell::new(Vec::new()),
        };
        let row = &first.overdue[0];
        let mut relay_state = serde_json::from_value(json!({"prs": {"owner/repo#1": {
            "repo": "owner/repo",
            "pr": 1,
            "pending": [{"event": "overdue", "state": row.state, "head": row.head, "level": row.level}]
        }}})).unwrap();
        let relay = run_dwell_relay(
            &temp,
            &config,
            &first,
            &read(1).unwrap(),
            &runner,
            &mut relay_state,
        );
        assert_eq!(
            relay.repos[0].deliveries,
            usize::from(matches!(owner, OwnerSend::Accepted)),
            "{:?}",
            relay.log
        );
        assert_eq!(
            runner.sent_to.borrow().len(),
            usize::from(!matches!(owner, OwnerSend::Unreachable))
        );
        let restarted = run_dwell_relay(
            &temp,
            &config,
            &first,
            &read(1).unwrap(),
            &runner,
            &mut RelayState::default(),
        );
        assert_eq!(restarted.repos[0].deliveries, 0);
        assert_eq!(
            runner.sent_to.borrow().len(),
            usize::from(!matches!(owner, OwnerSend::Unreachable))
        );

        pass.read_page_pr = None;
        pass.now += chrono::Duration::minutes(1);
        pass.run_with_page(&mut reload_dwell_ledger(&temp), &FakeActs::default(), &page);
        assert_eq!(
            direct.messages.borrow().len(),
            usize::from(matches!(owner, OwnerSend::Unreachable)),
            "an owner notice with a send attempt paged the lead again"
        );
    }
}

#[test]
fn unreachable_lead_allows_the_relay_to_send_to_a_repair_lane() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, None, None, &[])],
        vec![report(1, "merge_state:DIRTY", Some(120))],
    );
    let config = crate::relay::config::parse(
        &r#"[relay]
mode = "send"
host_name = "m3"
sockets = [""]
[relay.hosts.m5]
ssh = "m5"
[relay.repo."owner/repo"]
lead = "m3/surface:lead"
repair_lane = "m3/surface:repair"
"#
        .parse()
        .unwrap(),
    )
    .unwrap();
    let runner = DwellRelayRunner {
        owner: OwnerSend::Accepted,
        sent_to: RefCell::new(Vec::new()),
    };
    let mut fork = unowned_live_pr();
    fork["body"] = json!("<!-- shipyard-owner: host=m5 surface=surface:owner -->");
    fork["head"]["repo"]["full_name"] = json!("fork/repo");
    let fork_read = |_| Ok(fork.clone());
    pass.read_page_pr = Some(&fork_read);
    let page = lead_pager(&config, &runner);
    let first = pass.run_with_page(&mut established(), &FakeActs::default(), &page);
    assert!(runner.sent_to.borrow().is_empty());
    assert_eq!(first.overdue[0].page_state, Some("fallback"));
    let relay = run_dwell_relay(
        &temp,
        &config,
        &first,
        &fork,
        &runner,
        &mut RelayState::default(),
    );
    assert_eq!(relay.repos[0].deliveries, 1, "{:?}", relay.log);
    assert_eq!(&*runner.sent_to.borrow(), &["surface:repair"]);
    let restarted = run_dwell_relay(
        &temp,
        &config,
        &first,
        &fork,
        &runner,
        &mut RelayState::default(),
    );
    assert_eq!(restarted.repos[0].deliveries, 0);
    assert_eq!(&*runner.sent_to.borrow(), &["surface:repair"]);
}

#[test]
fn removed_or_released_body_marker_restores_direct_lead_page() {
    for body in [
        "",
        "<!-- shipyard-owner: host=m5 surface=surface:owner released=true -->",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let mut pass = pass(
            &temp,
            vec![pr(1, None, None, &[])],
            vec![report(1, "merge_state:DIRTY", Some(120))],
        );
        let current = std::cell::RefCell::new(
            "<!-- shipyard-owner: host=m5 surface=surface:owner -->".to_owned(),
        );
        let read = |_| {
            let mut live = unowned_live_pr();
            live["body"] = json!(current.borrow().clone());
            Ok(live)
        };
        pass.read_page_pr = Some(&read);
        let page = |_: &str, _: &str, _: &mut Routes, _: SendGuard<'_>| Ok("cmux".to_owned());
        let first = pass.run_with_page(&mut established(), &FakeActs::default(), &page);
        assert_eq!(first.overdue[0].owner.route, "relay");
        let old_marker = crate::owner_registry::parse_marker(
            "owner/repo",
            1,
            "<!-- shipyard-owner: host=m5 surface=surface:owner socket=/unchecked.sock -->",
        )
        .unwrap();
        crate::owner_registry::save(&temp.path().join("state"), &old_marker).unwrap();
        *current.borrow_mut() = body.to_owned();
        pass.now += chrono::Duration::minutes(1);
        let second =
            pass.run_with_page(&mut reload_dwell_ledger(&temp), &FakeActs::default(), &page);
        assert!(
            second
                .overdue
                .iter()
                .any(|row| row.level == first.overdue[0].level
                    && row.page_state == Some("delivered"))
        );
    }
}

#[test]
fn failed_owner_probes_rotate_without_clearing_pending_pages() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        (1..=6).map(|n| pr(n, None, None, &[])).collect(),
        (1..=6).map(|n| report(n, "no_verdict", Some(80))).collect(),
    );
    let reads = RefCell::new(Vec::new());
    let read = |number: u64| {
        reads.borrow_mut().push(number);
        if number < 6 {
            Err("HTTP 502".to_owned())
        } else {
            Ok(unowned_live_pr())
        }
    };
    pass.read_page_pr = Some(&read);
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    let first = pass.run_with_page(&mut established(), &FakeActs::default(), &page);
    assert_eq!(reads.borrow().as_slice(), &[1, 2, 3, 4, 5]);
    assert_eq!(first.pending_lead_pages.len(), 6);
    reads.borrow_mut().clear();
    let second = pass.run_with_page(&mut reload_dwell_ledger(&temp), &FakeActs::default(), &page);
    assert!(reads.borrow().contains(&6));
    assert_eq!(second.pending_lead_pages.len(), 5);
}

#[test]
fn null_rest_body_is_an_unowned_open_pr() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, None, None, &[])],
        vec![report(1, "no_verdict", Some(80))],
    );
    let read = |_| {
        let mut live = unowned_live_pr();
        live["body"] = Value::Null;
        Ok(live)
    };
    pass.read_page_pr = Some(&read);
    let page = |_: &str, _: &str, _: &mut Routes, _: SendGuard<'_>| Ok("cmux".to_owned());
    let result = pass.run_with_page(&mut established(), &FakeActs::default(), &page);
    assert_eq!(result.overdue[0].page_state, Some("delivered"));
}

#[test]
fn dwell_lead_older_pending_level_survives_a_new_escalation() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, None, None, &[])],
        vec![report(1, "no_verdict", Some(80))],
    );
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    pass.deadline = Some(Instant::now());
    pass.run_with_page(&mut established(), &FakeActs::default(), &page);

    pass.deadline = None;
    pass.now += chrono::Duration::minutes(80);
    let second = pass.run_with_page(&mut reload_dwell_ledger(&temp), &FakeActs::default(), &page);
    assert_eq!(second.escalations_new, 1);
    assert!(
        second
            .overdue
            .iter()
            .all(|row| row.page_delivered.is_some())
    );
    let messages = runner.messages.borrow();
    assert_eq!(messages.len(), 2);
    assert!(messages[0].contains("level=3"));
    assert!(messages[1].contains("level=4"));
    assert_eq!(
        dwell_feed(&temp)
            .iter()
            .map(|row| row["level"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [3, 4]
    );
}

#[test]
fn dwell_lead_defers_to_a_new_owner_at_the_same_or_higher_level() {
    for (elapsed, expected_levels) in [(1, vec![3]), (120, vec![3, 4])] {
        let temp = tempfile::tempdir().unwrap();
        let mut pass = pass(
            &temp,
            vec![pr(1, None, None, &[])],
            vec![report(1, "merge_state:DIRTY", Some(120))],
        );
        let config = lead_config("send");
        let runner = PageRunner::default();
        let page = lead_pager(&config, &runner);
        let acts = FakeActs::default();
        pass.deadline = Some(Instant::now());
        let deferred = pass.run_with_page(&mut established(), &acts, &page);
        let pending = deferred.pending_lead_pages.iter().next().unwrap();
        assert_eq!(pending.level, 3);
        assert_eq!(deferred.pending_lead_pages.len(), 1);
        let snapshot = json!({"repos": [{"dwell": deferred}]});
        assert!(crate::relay::steward_overdue(&snapshot).events.is_empty());

        pass.deadline = None;
        pass.now += chrono::Duration::minutes(elapsed);
        let owner_reads = std::cell::Cell::new(0);
        let owner_read = |_: u64| {
            owner_reads.set(owner_reads.get() + 1);
            Ok(
                json!({"state":"open", "base":{"ref":"main"}, "head":{"sha":HEAD, "repo":{"full_name":"owner/repo"}}, "body":"<!-- shipyard-owner: host=m5 surface=surface:owner -->"}),
            )
        };
        pass.read_page_pr = Some(&owner_read);
        for _ in 0..2 {
            let mut ledger = reload_dwell_ledger(&temp);
            let owned = pass.run_with_page(&mut ledger, &acts, &page);
            assert_eq!(owned.overdue[0].owner.host.as_deref(), Some("m5"));
            assert_eq!(owned.overdue[0].level, *expected_levels.last().unwrap());
            let snapshot = json!({"repos": [{"dwell": owned}]});
            let notices = crate::relay::steward_overdue(&snapshot);
            let mut levels: Vec<_> = notices.events[&1]
                .iter()
                .map(|event| match event {
                    crate::relay::RelayEvent::Overdue { level, .. } => *level,
                    _ => panic!("expected an overdue notice"),
                })
                .collect();
            levels.sort_unstable();
            assert_eq!(levels, expected_levels, "owner relay omitted a dwell level");
            let state = &ledger.dwell["owner/repo@main"];
            assert!(state.pending_lead_pages.is_empty());
            assert!(state.attempted_lead_pages.is_empty());
            assert!(runner.calls.borrow().is_empty());
            pass.now += chrono::Duration::minutes(1);
        }
        assert_eq!(owner_reads.get(), 2);
    }
}

#[test]
fn dwell_owner_relay_keeps_a_transfer_when_registration_precedes_the_threshold() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, None, None, &[])],
        vec![report(1, "merge_state:DIRTY", Some(239))],
    );
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    let acts = FakeActs::default();
    pass.deadline = Some(Instant::now());
    let deferred = pass.run_with_page(&mut established(), &acts, &page);
    assert_eq!(deferred.pending_lead_pages.iter().next().unwrap().level, 3);

    pass.deadline = None;
    let owner_read = |_: u64| {
        Ok(
            json!({"state":"open", "base":{"ref":"main"}, "head":{"sha":HEAD, "repo":{"full_name":"owner/repo"}}, "body":"<!-- shipyard-owner: host=m5 surface=surface:owner -->"}),
        )
    };
    pass.read_page_pr = Some(&owner_read);
    let owned = pass.run_with_page(&mut reload_dwell_ledger(&temp), &acts, &page);
    assert_eq!(owned.overdue.len(), 1);
    assert_eq!(owned.overdue[0].level, 3);
    assert!(owned.pending_lead_pages.is_empty());

    pass.now += chrono::Duration::minutes(1);
    let advanced = pass.run_with_page(&mut reload_dwell_ledger(&temp), &acts, &page);
    assert_eq!(advanced.overdue[0].level, 4);
    let snapshot = json!({"repos": [{"dwell": advanced}]});
    let notices = crate::relay::steward_overdue(&snapshot);
    let mut levels: Vec<_> = notices.events[&1]
        .iter()
        .map(|event| match event {
            crate::relay::RelayEvent::Overdue { level, .. } => *level,
            _ => panic!("expected an overdue notice"),
        })
        .collect();
    levels.sort_unstable();
    assert_eq!(levels, [3, 4], "relay missed the registration tick");
    assert!(runner.calls.borrow().is_empty());
}

#[test]
fn dwell_lead_does_not_replay_levels_from_a_legacy_ledger() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, None, None, &[])],
        vec![report(1, "no_verdict", Some(80))],
    );
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    pass.deadline = Some(Instant::now());
    pass.run_with_page(&mut established(), &FakeActs::default(), &page);
    let path = temp.path().join("ledger.json");
    let mut legacy: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let repo = legacy["dwell"]["owner/repo@main"].as_object_mut().unwrap();
    assert!(repo.remove("pending_lead_pages").is_some());

    pass.deadline = None;
    let mut ledger = serde_json::from_value(legacy).unwrap();
    let second = pass.run_with_page(&mut ledger, &FakeActs::default(), &page);
    assert_eq!(second.overdue[0].escalated_level, 3);
    assert_eq!(second.escalations_new, 0);
    assert!(runner.calls.borrow().is_empty());
    assert_eq!(dwell_feed(&temp).len(), 1);
}

#[test]
fn dwell_lead_shares_one_deadline_across_probes_and_send() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, None, None, &[])],
        vec![report(1, "no_verdict", Some(80))],
    );
    pass.deadline = Some(Instant::now() + Duration::from_secs(5));
    let mut config = lead_config("send");
    config.sockets.insert(0, "/mock-first.sock".to_owned());
    let runner = PageRunner {
        fail_first_probe: true,
        ..PageRunner::default()
    };
    let first = pass.run_with_page(
        &mut established(),
        &FakeActs::default(),
        &lead_pager(&config, &runner),
    );
    assert!(first.overdue[0].page_delivered.is_some());
    assert_eq!(
        &*runner.calls.borrow(),
        &[
            (false, pass.deadline),
            (false, pass.deadline),
            (true, pass.deadline)
        ]
    );
}

#[test]
fn dwell_lead_retries_after_a_probe_exhausts_the_budget_but_never_after_a_send() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, None, None, &[])],
        vec![report(1, "no_verdict", Some(80))],
    );
    pass.deadline = Some(Instant::now() + Duration::from_millis(300));
    let mut config = lead_config("send");
    config.sockets.push("/mock-second.sock".to_owned());
    let probe = PageRunner {
        expire_on_probe: true,
        ..PageRunner::default()
    };
    let first = pass.run_with_page(
        &mut established(),
        &FakeActs::default(),
        &lead_pager(&config, &probe),
    );
    assert_eq!(first.overdue[0].page_state, Some("deferred"));
    assert_eq!(&*probe.calls.borrow(), &[(false, pass.deadline)]);

    pass.deadline = None;
    let failed = PageRunner {
        fail_send: true,
        ..PageRunner::default()
    };
    let send = |repo: &str, message: &str, routes: &mut Routes, guard: SendGuard<'_>| {
        let SendGuard {
            deadline,
            before_send,
        } = guard;
        let before_send = &mut || {
            before_send()?;
            let persisted = reload_dwell_ledger(&temp);
            assert!(
                !persisted.dwell["owner/repo@main"]
                    .pending_lead_pages
                    .is_empty()
            );
            Ok(())
        };
        dwell_pass::page_lead(
            &config,
            &failed,
            repo,
            message,
            routes,
            SendGuard {
                deadline,
                before_send,
            },
        )
    };
    let second = pass.run_with_page(&mut reload_dwell_ledger(&temp), &FakeActs::default(), &send);
    assert_eq!(second.overdue[0].page_state, Some("undelivered"));
    assert_eq!(failed.messages.borrow().len(), 1);

    let healthy = PageRunner::default();
    pass.run_with_page(
        &mut reload_dwell_ledger(&temp),
        &FakeActs::default(),
        &lead_pager(&config, &healthy),
    );
    assert!(healthy.calls.borrow().is_empty());
    assert_eq!(dwell_feed(&temp).len(), 1);
}

#[test]
fn dwell_lead_emits_each_feed_row_once_across_passes() {
    let temp = tempfile::tempdir().unwrap();
    let pass = pass(
        &temp,
        vec![pr(1, None, None, &[]), pr(2, None, None, &[])],
        vec![
            report(1, "no_verdict", Some(80)),
            report(2, "held", Some(60)),
        ],
    );
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    let first = pass.run_with_page(&mut established(), &FakeActs::default(), &page);
    assert!(first.overdue[0].page_delivered.is_some());
    pass.run_with_page(&mut reload_dwell_ledger(&temp), &FakeActs::default(), &page);
    let feed = dwell_feed(&temp);
    assert_eq!(
        feed.iter()
            .map(|row| row["pr"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [1, 2]
    );
}

#[test]
fn dwell_lead_shadow_is_recorded_in_the_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, None, None, &[])],
        vec![report(1, "no_verdict", Some(80))],
    );
    let config = lead_config("shadow");
    let runner = PageRunner::default();
    let page_lead = lead_pager(&config, &runner);
    let report = pass.run_with_page(&mut established(), &FakeActs::default(), &page_lead);
    let reason = "relay mode is shadow";
    assert_eq!(report.overdue[0].page_undelivered.as_deref(), Some(reason));
    let state_dir = temp.path().join("state");
    dwell_pass::write_snapshot(&state_dir, "owner/repo", "main", &report, None, pass.now).unwrap();
    let path = dwell_pass::snapshot_path(&state_dir, "owner/repo", "main");
    let snapshot: Value = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(snapshot["overdue"][0]["page_undelivered"], reason);
    assert_eq!(dwell_feed(&temp).len(), 1);
    assert!(runner.messages.borrow().is_empty());

    pass.dwell_policy = DwellPolicy::from_table(
        &"[auto_merge.dwell]\npage_lead_from_level = 0"
            .parse()
            .unwrap(),
    );
    let disabled = pass.run_with_page(&mut established(), &FakeActs::default(), &page_lead);
    assert!(disabled.overdue[0].page_undelivered.is_none());
}

#[test]
fn dwell_lead_page_text_is_prefixed_bounded_and_strips_controls() {
    let text = dwell_pass::sanitize_page_message("a\u{001b}[31m\u{202e}b\u{0085}c");
    assert!(text.starts_with("shipyard-relay: "));
    assert!(!text.contains('\u{001b}'));
    assert!(!text.contains('\u{202e}'));
    assert!(!text.contains('\u{0085}'));
    assert!(text.len() <= 300);
    assert_eq!(
        dwell_pass::sanitize_page_message(&"x".repeat(500))
            .chars()
            .count(),
        300
    );
}

#[test]
fn dwell_lead_tracks_quarantined_heads_from_the_recorded_quarantine_time() {
    let temp = tempfile::tempdir().unwrap();
    let mut row = report(1, "review_quarantined", Some(481));
    row.blocked.since_source = Some("review_quarantine");
    let pass = pass(&temp, vec![pr(1, None, None, &[])], vec![row]);
    let mut ledger = established();
    // A prior steward saw this PR before dwell tracked quarantines.
    ledger
        .dwell
        .get_mut("owner/repo@main")
        .unwrap()
        .seen
        .insert(1, now() - chrono::Duration::minutes(5));
    let config = lead_config("send");
    let runner = PageRunner::default();
    let acts = FakeActs::default();
    let report = pass.run_with_page(&mut ledger, &acts, &lead_pager(&config, &runner));
    assert_eq!(report.overdue.len(), 1);
    let row = &report.overdue[0];
    assert_eq!(row.state.key(), "review_quarantined");
    assert_eq!(row.limit_minutes, 120);
    assert_eq!(row.level, 3);
    assert!(row.escalated);
    assert_eq!(row.act, Disposition::NoAct);
    assert!(acts.calls.borrow().is_empty());
    assert_eq!(runner.messages.borrow().len(), 1);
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
fn a_stacked_pull_request_uses_a_live_body_marker_owner() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(&temp, vec![pr(1, None, None, &[])], vec![]);
    pass.observation.prs.clear();
    pass.listing = Some(vec![stacked(20, "branch-7", 7)]);
    let owner_read = |_: u64| {
        Ok(
            json!({"state":"open", "base":{"ref":"branch-7"}, "head":{"sha":HEAD, "repo":{"full_name":"owner/repo"}}, "body":"<!-- shipyard-owner: host=m5 surface=S -->"}),
        )
    };
    pass.read_page_pr = Some(&owner_read);
    pass.dwell_policy.act = ActMode::Off;
    let acts = FakeActs::default();
    let mut ledger = established();
    pass.run(&mut ledger, &acts);

    pass.now += chrono::Duration::days(1);
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    let report = pass.run_with_page(&mut ledger, &acts, &page);
    let row = &report.overdue[0];
    assert_eq!(row.pr, 20);
    assert!(row.level >= 3);
    assert_eq!(row.owner.host.as_deref(), Some("m5"));
    assert!(!row.page_lead);
    assert!(runner.calls.borrow().is_empty());
    let snapshot = json!({"repos": [{"dwell": report}]});
    assert!(
        crate::relay::steward_overdue(&snapshot)
            .events
            .contains_key(&20)
    );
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
fn level_one_base_page_checks_waiting_pr_head_and_keeps_base_incident_key() {
    let temp = tempfile::tempdir().unwrap();
    let mut queued = pr(1, Some("SUCCESS"), Some("SUCCESS"), &[]);
    queued.fact.queue_position = Some(0);
    let mut pass = pass(&temp, vec![queued], vec![report(1, "queued", None)]);
    let base = "b".repeat(40);
    pass.observation.base_sha = Some(base.clone());
    pass.dwell_policy.page_lead_from_level = 1;
    let mut ledger = established();
    pass.run(&mut ledger, &FakeActs::default());
    pass.now += chrono::Duration::minutes(61);
    let live_base = RefCell::new("c".repeat(40));
    let read = |_| {
        let mut live = unowned_live_pr();
        live["base"]["sha"] = json!(*live_base.borrow());
        Ok(live)
    };
    pass.read_page_pr = Some(&read);
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page = lead_pager(&config, &runner);
    let stale = pass.run_with_page(&mut ledger, &FakeActs::default(), &page);
    assert!(runner.messages.borrow().is_empty());
    assert_eq!(stale.overdue[0].page_state, Some("deferred"));

    *live_base.borrow_mut() = base.clone();
    let result = pass.run_with_page(&mut ledger, &FakeActs::default(), &page);
    let base_row = result
        .overdue
        .iter()
        .find(|row| row.state == DwellState::BaseStalled)
        .unwrap();
    assert_eq!(base_row.head, base);
    assert_eq!(base_row.page_state, Some("delivered"));
    assert_eq!(runner.messages.borrow().len(), 1);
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
    let events = crate::relay::steward_overdue(&tick).events;
    assert_eq!(
        events[&1][0].describe(),
        "overdue: approved_stuck for 75 min (limit 60 min); blocked on merge_state:UNSTABLE"
    );
}

/// Run `pass` at each minute and return the lead's messages.
fn stuck_pages(pass: &mut Pass<'_>, ledger: &mut StewardLedger, minutes: &[i64]) -> Vec<String> {
    let config = lead_config("send");
    let runner = PageRunner::default();
    let page_lead = lead_pager(&config, &runner);
    for minute in minutes {
        pass.now = now() + chrono::Duration::minutes(*minute);
        pass.run_with_page(ledger, &FakeActs::default(), &page_lead);
    }
    runner.messages.borrow().clone()
}

/// Its one alert is at level 1, below the paging level, so a head stuck on a
/// token no other dwell state covers reached only the feed.
#[test]
fn a_stuck_head_no_other_state_covers_pages_the_lead_once() {
    for (token, pages) in [
        ("revalidating", 1),
        ("merge_state:UNSTABLE", 1),
        // Reported when the ejection happens.
        ("ejected_same_head:failed_checks", 0),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let mut pass = pass(
            &temp,
            vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[])],
            vec![report(1, token, None)],
        );
        let messages = stuck_pages(&mut pass, &mut established(), &[0, 59, 61, 90, 600]);
        assert_eq!(messages.len(), pages, "{token}: {messages:?}");
        assert!(
            messages.iter().all(|text| text.contains("approved_stuck")),
            "{messages:?}"
        );
    }
}

/// `admission_pending` pages through its own state only.
#[test]
fn a_stuck_head_with_a_state_of_its_own_is_not_paged_twice() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[])],
        vec![report(1, "admission_pending", None)],
    );
    let messages = stuck_pages(&mut pass, &mut established(), &[0, 21, 41, 61, 90]);
    assert!(!messages.is_empty());
    assert!(
        messages.iter().all(|text| !text.contains("approved_stuck")),
        "{messages:?}"
    );
}

fn register_owner(temp: &tempfile::TempDir) {
    crate::owner_registry::save(
        &temp.path().join("state"),
        &crate::owner_registry::OwnerRecord {
            schema: 1,
            repo: "owner/repo".to_owned(),
            pr: 1,
            host: "m5".to_owned(),
            client: crate::owner_registry::Client::Codex,
            cmux_socket: None,
            surface: Some("surface:owner".to_owned()),
            agent: None,
            session: Some("session-1".to_owned()),
            registered_at: now(),
            source: crate::owner_registry::Source::Ship,
            released: false,
        },
    )
    .expect("owner record");
}

/// Nothing delivers a row routed to a relay that is not running, so the owner
/// record alone must not take the page away from the lead.
#[test]
fn a_registered_head_pages_the_lead_while_no_relay_runs() {
    for (token, relay_running, pages) in [
        ("revalidating", true, 0),
        ("revalidating", false, 1),
        ("merge_state:DIRTY", false, 1),
    ] {
        let temp = tempfile::tempdir().unwrap();
        register_owner(&temp);
        let mut pass = pass(
            &temp,
            vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[])],
            vec![report(1, token, None)],
        );
        pass.relay_running = relay_running;
        let messages = stuck_pages(&mut pass, &mut established(), &[0, 61, 125, 130]);
        assert_eq!(
            messages.len(),
            pages,
            "{token} {relay_running}: {messages:?}"
        );
    }
}

/// The relay took the one alert and stopped before sending it.
#[test]
fn an_alert_a_stopped_relay_never_sent_goes_to_the_lead_once() {
    let temp = tempfile::tempdir().unwrap();
    register_owner(&temp);
    let mut pass = pass(
        &temp,
        vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[])],
        vec![report(1, "revalidating", None)],
    );
    let mut ledger = established();
    assert!(stuck_pages(&mut pass, &mut ledger, &[0, 61, 70]).is_empty());
    pass.relay_running = false;
    assert_eq!(stuck_pages(&mut pass, &mut ledger, &[75, 80, 90]).len(), 1);
}

/// No admission pass clears a carried commit, so the page itself names the
/// blocker and both ways past it, inside the message limit.
#[test]
fn a_carried_commit_page_names_the_blocker_and_the_move() {
    let temp = tempfile::tempdir().unwrap();
    let mut row = report(1, "carries_unapproved_commits:#12475", None);
    row.blocked.next_action = Some(NextAction::none_for_author());
    let mut pass = pass(
        &temp,
        vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[])],
        vec![row],
    );
    let messages = stuck_pages(&mut pass, &mut established(), &[0, 61, 121, 241]);
    assert_eq!(messages.len(), 1, "{messages:?}");
    for part in [
        "state=carries_unapproved",
        "get #12475 approved at its head",
        "label #12475 `superseded`, comment `superseded by #1` on it",
        "`ghapp pr close 12475`",
    ] {
        assert!(messages[0].contains(part), "{part}: {messages:?}");
    }
    // Room for a long repository name and five-digit numbers under the cap.
    assert!(messages[0].len() < 260, "{}", messages[0].len());
}

#[test]
fn a_conflict_with_a_queued_pull_request_is_not_stuck_until_that_one_leaves() {
    let temp = tempfile::tempdir().unwrap();
    let mut ahead = pr(2, Some("SUCCESS"), Some("SUCCESS"), &[]);
    ahead.fact.queue_position = Some(1);
    let mut pass = pass(
        &temp,
        vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[]), ahead],
        vec![report(1, "deferred_queued_conflict:#2", None)],
    );
    let mut ledger = established();
    assert!(stuck_pages(&mut pass, &mut ledger, &[0, 61, 300]).is_empty());
    pass.observation.prs[1].fact.queue_position = None;
    assert_eq!(stuck_pages(&mut pass, &mut ledger, &[305, 310]).len(), 1);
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

/// The feed is append-only and the ledger is saved after it: a crash between
/// the two replays the same escalation on the next tick, which must not
/// append a second line for the same level and dwell episode.
#[test]
fn a_replayed_escalation_after_a_lost_ledger_save_is_not_appended_twice() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, Some("SUCCESS"), Some("SUCCESS"), &[])],
        vec![report(1, "merge_state:UNSTABLE", None)],
    );
    let mut ledger = established();
    pass.run(&mut ledger, &FakeActs::default());
    let saved = serde_json::to_value(&ledger).expect("ledger json");
    pass.now = now() + chrono::Duration::minutes(61);
    pass.run(&mut ledger, &FakeActs::default());
    let mut replayed: StewardLedger = serde_json::from_value(saved).expect("ledger restore");
    pass.run(&mut replayed, &FakeActs::default());
    let feed = fs::read_to_string(
        temp.path()
            .join("state")
            .join(dwell_pass::DIR)
            .join(dwell_pass::FEED),
    )
    .expect("feed");
    assert_eq!(feed.matches("\"approved_stuck\"").count(), 1, "{feed}");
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

#[path = "dwell_hold.rs"]
mod hold_regressions;

#[path = "dwell_upgrade.rs"]
mod stack_entry_upgrade;

#[test]
fn handoff_missing_pages_once_per_managed_head_after_restart() {
    let temp = tempfile::tempdir().unwrap();
    let mut pass = pass(
        &temp,
        vec![pr(1, None, None, &[MANAGED_LABEL]), pr(2, None, None, &[])],
        vec![
            report(1, "handoff_missing", Some(10)),
            report(2, "handoff_missing", Some(10)),
        ],
    );
    pass.reports
        .iter_mut()
        .for_each(|row| row.decision = StewardDecision::HandoffMissing);
    let config = lead_config("send");
    let runner = PageRunner::default();
    let pager = lead_pager(&config, &runner);
    let first = pass.run_with_page(&mut StewardLedger::default(), &FakeActs::default(), &pager);
    assert_eq!(first.overdue.len(), 1);
    assert_eq!(first.overdue[0].pr, 1);
    assert!(first.overdue[0].page_delivered.is_some());
    pass.now += chrono::Duration::minutes(90);
    let repeated = pass.run_with_page(
        &mut reload_dwell_ledger(&temp),
        &FakeActs::default(),
        &pager,
    );
    assert_eq!(repeated.overdue[0].level, 1);
    assert_eq!(runner.messages.borrow().len(), 1);

    pass.observation.prs[0].fact.head_sha = REPAIR_HEAD.to_owned();
    pass.reports[0].head_sha = REPAIR_HEAD.to_owned();
    pass.read_page_pr = Some(&|_| {
        Ok(json!({
            "state":"open", "base":{"ref":"main"}, "body":"",
            "head":{"sha":REPAIR_HEAD, "repo":{"full_name":"owner/repo"}}
        }))
    });
    let mut restarted = reload_dwell_ledger(&temp);
    pass.run_with_page(&mut restarted, &FakeActs::default(), &pager);
    pass.now += chrono::Duration::minutes(5);
    pass.run_with_page(
        &mut reload_dwell_ledger(&temp),
        &FakeActs::default(),
        &pager,
    );
    assert_eq!(runner.messages.borrow().len(), 2);
}
