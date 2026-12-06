//! A merge group whose required context reported failure, replayed from
//! Generous-Corp/vellum on 2026-12-06 (`fixtures/vellum_2026-12-06_pr1031.json`):
//! the queue was #1022 (1), #1031 (2), #1037 (3). The required
//! `product-quality` (classic branch protection, app 15368) failed on #1031's
//! group `ab8626df` at 05:10:27Z, while #1022's group had passed it at
//! 05:08:58Z and #1031's GPU job only started at 05:41:43Z. #1037's group
//! failed it at 05:08:50Z because it carries #1031.
use std::cell::RefCell;
use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::*;
use crate::app::merge_steward_cmd::merge_group_stall::{self, Acts, StallPass, Verdict};
use crate::base_health::PoisonHold;
use crate::merge_steward::RequiredCheck;

const REPO: &str = "Generous-Corp/vellum";
const ACTIONS: u64 = 15_368;
const FIXTURE: &str = include_str!("fixtures/vellum_2026-12-06_pr1031.json");

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("time")
        .with_timezone(&Utc)
}

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).expect("fixture")
}

/// The steward's required contexts on Vellum main that day: ruleset 24874039
/// plus classic branch protection, all from app 15368.
fn required_nine() -> Vec<RequiredCheck> {
    [
        "release-policy",
        "release-path-review",
        "framework-trusted-verify",
        "gpu-macos-arm64",
        "product-quality",
        "provenance-verify",
        "clean-release",
        "forbidden-deps",
        "sterile-consumer",
    ]
    .iter()
    .map(|context| RequiredCheck {
        context: (*context).to_owned(),
        app_id: Some(ACTIONS),
    })
    .collect()
}

/// Only the ruleset's three: `product-quality` is not required here.
fn required_ruleset_only() -> Vec<RequiredCheck> {
    required_nine()
        .into_iter()
        .filter(|rule| {
            matches!(
                rule.context.as_str(),
                "release-policy" | "release-path-review" | "framework-trusted-verify"
            )
        })
        .collect()
}

fn entry_pr(entry: &Value) -> ObservedPr {
    let mut pr = ready_pr();
    pr.fact.number = entry["pr"].as_u64().expect("pr");
    pr.fact.head_sha = entry["pr_head"].as_str().expect("head").to_owned();
    pr.fact.queue_position = entry["position"].as_u64();
    pr
}

/// The observation at 05:10:30Z: three queued pull requests, each group with
/// a run still going (the GPU and provenance jobs).
fn observation(required: Vec<RequiredCheck>) -> RepoObservation {
    let data = fixture();
    let entries = data["entries"].as_array().expect("entries");
    let mut observation = observation_for(entry_pr(&entries[0]), true);
    observation.repo = REPO.to_owned();
    observation.required_checks = required;
    observation.prs = entries.iter().map(entry_pr).collect();
    for (index, entry) in entries.iter().enumerate() {
        let pr = entry["pr"].as_u64().expect("pr");
        let group = entry["group_sha"].as_str().expect("group").to_owned();
        observation.merge_group_heads.insert(pr, group.clone());
        observation.runs.push(crate::merge_steward::StewardRun {
            id: 47_611_121_000 + index as u64,
            workflow_id: 1,
            run_attempt: 1,
            workflow: "Locked macOS GPU proof".to_owned(),
            head_sha: group,
            head_branch: format!("gh-readonly-queue/main/pr-{pr}-x"),
            status: "queued".to_owned(),
            event: "merge_group".to_owned(),
            pull_request_number: None,
            created_at: "2026-12-06T05:02:45Z".to_owned(),
            jobs: Vec::new(),
        });
    }
    observation
}

/// Answers the light reading from the fixture: check runs and statuses by
/// commit. Anything else is an error.
fn fixture_reader(reads: &RefCell<Vec<String>>) -> impl Fn(&[String]) -> Result<String, String> {
    let data = fixture();
    move |argv: &[String]| {
        let line = argv.join(" ");
        reads.borrow_mut().push(line.clone());
        for entry in data["entries"].as_array().expect("entries") {
            let sha = entry["group_sha"].as_str().expect("sha");
            if !line.contains(&format!("/commits/{sha}/")) {
                continue;
            }
            if line.contains("/check-runs") {
                let runs = entry["check_runs"].clone();
                let count = runs.as_array().map_or(0, Vec::len);
                return Ok(
                    serde_json::json!({"total_count": count, "check_runs": runs}).to_string(),
                );
            }
            if line.contains("/statuses") {
                return Ok(entry["statuses"].to_string());
            }
        }
        Err(format!("unexpected {line}"))
    }
}

fn replay(required: Vec<RequiredCheck>, mode: PoisonHold) -> (StallPass, Vec<String>) {
    let reads = RefCell::new(Vec::new());
    let observation = observation(required);
    let pass = merge_group_stall::observe(
        &fixture_reader(&reads),
        &observation,
        mode,
        &BTreeMap::new(),
        at("2026-12-06T05:10:30Z"),
    );
    (pass, reads.into_inner())
}

fn pr(number: u64) -> ObservedPr {
    observation(required_nine())
        .prs
        .into_iter()
        .find(|pr| pr.fact.number == number)
        .expect("queued")
}

fn group(number: u64) -> String {
    observation(required_nine())
        .merge_group_heads
        .get(&number)
        .expect("group")
        .clone()
}

struct Recorder {
    group: String,
    dequeued: RefCell<Vec<u64>>,
    reasons: RefCell<Vec<String>>,
    comments: RefCell<Vec<String>>,
}

impl Recorder {
    fn new(group: String) -> Self {
        Self {
            group,
            dequeued: RefCell::default(),
            reasons: RefCell::default(),
            comments: RefCell::default(),
        }
    }
}

impl Acts for Recorder {
    fn reread(&self, pr: &ObservedPr) -> Result<(String, Option<String>), String> {
        Ok((pr.fact.head_sha.clone(), Some(self.group.clone())))
    }
    fn dequeue(
        &self,
        pr: &ObservedPr,
        reason: &str,
        _ledger: &mut StewardLedger,
    ) -> Result<Option<String>, String> {
        self.dequeued.borrow_mut().push(pr.fact.number);
        self.reasons.borrow_mut().push(reason.to_owned());
        Ok(None)
    }
    fn comment(&self, _pr: u64, body: &str) -> Result<(), String> {
        self.comments.borrow_mut().push(body.to_owned());
        Ok(())
    }
}

fn decide(pass: &StallPass, number: u64, apply: bool, acts: &Recorder) -> Option<PrReport> {
    let pr = pr(number);
    let decision = StewardDecision::Queued {
        position: pr.fact.queue_position.expect("position"),
    };
    merge_group_stall::decide(
        pass,
        apply,
        REPO,
        &pr,
        &decision,
        &mut StewardLedger::default(),
        acts,
        at("2026-12-06T05:10:30Z"),
    )
}

fn queued_row(number: u64) -> PrReport {
    let pr = pr(number);
    PrReport {
        number,
        head_sha: pr.fact.head_sha,
        decision: StewardDecision::Queued {
            position: pr.fact.queue_position.expect("position"),
        },
        mutation: None,
        error: None,
        blocked: crate::app::merge_steward_cmd::blocked_on::Stall {
            blocked_on: "queued".to_owned(),
            next_action: Some(crate::app::merge_steward_cmd::next_action::NextAction {
                actor: crate::app::merge_steward_cmd::next_action::Actor::Steward,
                action: format!(
                    "In the merge queue (position {number}). Nothing to do: do not push, do not merge main."
                ),
                stop: false,
            }),
            ..Default::default()
        },
        required_checks: Vec::new(),
    }
}

/// (a) #1031's group is doomed at 05:10:30Z, from its own failed
/// `product-quality` (05:10:27Z) and #1022's pass, before its GPU job started.
/// Dry run reports `would_dequeue`; `on` dequeues it once with one comment.
#[test]
fn replay_pr_1031_is_doomed_at_05_10_before_its_gpu_job_started() {
    let data = fixture();
    let own = &data["entries"][1];
    assert_eq!(own["pr"], 1031);
    assert!(
        !own["check_runs"]
            .as_array()
            .expect("runs")
            .iter()
            .any(|run| run["name"] == "gpu-macos-arm64"),
        "the GPU job had not started at 05:10:30Z"
    );
    let (pass, reads) = replay(required_nine(), PoisonHold::DryRun);
    assert_eq!(reads.len(), 6, "two light reads per group: {reads:?}");
    let entry = pass.entries.get(&1031).expect("judged");
    let Verdict::Failed {
        failed,
        since,
        waits_on,
    } = &entry.verdict
    else {
        panic!("{:?}", entry.verdict);
    };
    assert_eq!(failed.context, "product-quality");
    assert_eq!(failed.conclusion, "failure");
    assert_eq!(*waits_on, None, "every entry ahead passed it");
    let since = since.expect("dated");
    assert_eq!(since, at("2026-12-06T05:10:27Z"));
    assert!(since < at("2026-12-06T05:41:43Z"));
    assert_eq!(
        pass.doomed(1031).map(|(entry, _)| entry.group_sha.as_str()),
        Some("ab8626df1042f8fd0cf43ba384cff2905f5acfa3")
    );

    let acts = Recorder::new(group(1031));
    let report = decide(&pass, 1031, true, &acts).expect("acts on #1031");
    assert_eq!(
        report.mutation.as_deref(),
        Some("would_dequeue_doomed_group:product-quality:ab8626df1042")
    );
    assert!(
        acts.dequeued.borrow().is_empty(),
        "dry run dequeues nothing"
    );

    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let acts = Recorder::new(group(1031));
    let report = decide(&pass, 1031, true, &acts).expect("acts on #1031");
    assert_eq!(
        report.mutation.as_deref(),
        Some("doomed_group_dequeued:product-quality:ab8626df1042")
    );
    assert_eq!(*acts.dequeued.borrow(), vec![1031]);
    assert!(
        acts.reasons.borrow()[0].contains("concluded failing"),
        "{:?}",
        acts.reasons.borrow()
    );
    let comments = acts.comments.borrow();
    assert_eq!(comments.len(), 1);
    assert!(
        comments[0].contains("`product-quality` concluded `failure`"),
        "{}",
        comments[0]
    );
}

/// (a, row) #1031's fleet row: once its group failed a required context it
/// no longer reads "Nothing to do".
#[test]
fn replay_pr_1031_row_no_longer_says_nothing_to_do() {
    let (pass, _) = replay(required_nine(), PoisonHold::DryRun);
    let mut reports = vec![queued_row(1031)];
    merge_group_stall::annotate(&pass, &mut reports);
    let blocked = &reports[0].blocked;
    assert_eq!(blocked.blocked_on, "merge_group_stalled:product-quality");
    let next = blocked.next_action.as_ref().expect("next action");
    assert!(!next.action.contains("Nothing to do"), "{}", next.action);
    assert!(next.action.contains("product-quality"), "{}", next.action);
    assert!(
        next.action.contains("do not push while it is queued"),
        "{}",
        next.action
    );
    // Dry run: the steward only reports, so the row does not promise a
    // dequeue that never comes.
    assert!(next.action.contains("only reports"), "{}", next.action);
    assert!(
        !next.action.contains("removes this entry"),
        "{}",
        next.action
    );

    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let mut reports = vec![queued_row(1031)];
    merge_group_stall::annotate(&pass, &mut reports);
    let next = reports[0].blocked.next_action.as_ref().expect("next");
    assert!(
        next.action.contains("The steward removes this entry"),
        "{}",
        next.action
    );
    assert_eq!(
        next.actor,
        crate::app::merge_steward_cmd::next_action::Actor::Steward
    );
}

/// (e) The front entry is never doomed by this rule: with #1022's own
/// `product-quality` turned red, #1022 (position 1) is not dequeued and #1031
/// now waits on it.
#[test]
fn the_front_entry_is_never_doomed_and_the_one_behind_waits_on_it() {
    let reads = RefCell::new(Vec::new());
    let inner = fixture_reader(&reads);
    let red_front = |argv: &[String]| {
        let answer = inner(argv)?;
        if !argv
            .join(" ")
            .contains("f7e1732eea05ed37d66106824a62a4eb77120778/check-runs")
        {
            return Ok(answer);
        }
        let mut page: Value = serde_json::from_str(&answer).map_err(|e| e.to_string())?;
        for run in page["check_runs"].as_array_mut().expect("runs") {
            if run["name"] == "product-quality" {
                run["conclusion"] = Value::from("failure");
            }
        }
        Ok(page.to_string())
    };
    let pass = merge_group_stall::observe(
        &red_front,
        &observation(required_nine()),
        PoisonHold::On,
        &BTreeMap::new(),
        at("2026-12-06T05:10:30Z"),
    );
    let Some(Verdict::Failed { waits_on, .. }) = pass.entries.get(&1022).map(|e| &e.verdict) else {
        panic!("{:?}", pass.entries);
    };
    assert!(
        waits_on
            .as_deref()
            .is_some_and(|why| why.contains("front of the queue")),
        "{waits_on:?}"
    );
    assert!(pass.doomed(1022).is_none());
    assert!(pass.doomed(1031).is_none(), "{:?}", pass.entries);
    let acts = Recorder::new(group(1022));
    assert!(decide(&pass, 1022, true, &acts).is_none());
}

/// (b) Negative control: #1022's own group passed `product-quality`; it is
/// not judged failed and nothing dequeues it.
#[test]
fn replay_pr_1022_passed_product_quality_and_is_not_dequeued() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    assert!(!pass.entries.contains_key(&1022), "{:?}", pass.entries);
    let acts = Recorder::new(group(1022));
    assert!(decide(&pass, 1022, true, &acts).is_none());
    assert!(acts.dequeued.borrow().is_empty());
}

/// (c) #1037's group failed `product-quality` too, but #1031 ahead also
/// failed it: the blame goes to #1031 alone, #1037 waits, and its row does
/// not say "Nothing to do" either.
#[test]
fn replay_pr_1037_waits_on_1031_and_is_not_dequeued() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let entry = pass.entries.get(&1037).expect("judged");
    let Verdict::Failed { waits_on, .. } = &entry.verdict else {
        panic!("{:?}", entry.verdict);
    };
    assert_eq!(
        waits_on.as_deref(),
        Some("#1031 ahead also failed `product-quality`")
    );
    assert!(pass.doomed(1037).is_none());
    let acts = Recorder::new(group(1037));
    assert!(decide(&pass, 1037, true, &acts).is_none());
    assert!(acts.dequeued.borrow().is_empty());

    let mut reports = vec![queued_row(1037)];
    merge_group_stall::annotate(&pass, &mut reports);
    assert_eq!(reports[0].blocked.blocked_on, "queued");
    let next = reports[0].blocked.next_action.as_ref().expect("next");
    assert!(!next.action.contains("Nothing to do"), "{}", next.action);
    assert!(next.action.contains("#1031"), "{}", next.action);
}

/// (c, ahead unseen) An entry ahead that cannot be read, or a gap in the
/// queue positions, never blames the entry behind it.
#[test]
fn an_unread_or_missing_entry_ahead_never_dooms_the_one_behind() {
    let reads = RefCell::new(Vec::new());
    let inner = fixture_reader(&reads);
    let failing = |argv: &[String]| {
        if argv
            .join(" ")
            .contains("f7e1732eea05ed37d66106824a62a4eb77120778")
        {
            return Err("HTTP 502".to_owned());
        }
        inner(argv)
    };
    let observation = observation(required_nine());
    let pass = merge_group_stall::observe(
        &failing,
        &observation,
        PoisonHold::On,
        &BTreeMap::new(),
        at("2026-12-06T05:10:30Z"),
    );
    assert!(pass.unread.contains_key(&1022));
    assert!(pass.doomed(1031).is_none(), "{:?}", pass.entries);

    let mut observation = self::observation(required_nine());
    observation.prs.retain(|pr| pr.fact.number != 1022);
    let pass = merge_group_stall::observe(
        &fixture_reader(&RefCell::default()),
        &observation,
        PoisonHold::On,
        &BTreeMap::new(),
        at("2026-12-06T05:10:30Z"),
    );
    assert!(pass.doomed(1031).is_none(), "{:?}", pass.entries);
}

/// (d) The same failure on a context the rules do not require never dooms
/// the group: with only the ruleset's three contexts required,
/// `product-quality` does not gate and nothing is dequeued.
#[test]
fn a_failing_context_that_is_not_required_never_dequeues() {
    let (pass, _) = replay(required_ruleset_only(), PoisonHold::On);
    for number in [1022, 1031, 1037] {
        assert!(
            !matches!(
                pass.entries.get(&number).map(|entry| &entry.verdict),
                Some(Verdict::Failed { .. })
            ),
            "#{number}: {:?}",
            pass.entries
        );
        let acts = Recorder::new(group(number));
        assert!(decide(&pass, number, true, &acts).is_none(), "#{number}");
        assert!(acts.dequeued.borrow().is_empty());
    }
}
