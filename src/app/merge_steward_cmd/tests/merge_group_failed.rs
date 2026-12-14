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
use crate::app::merge_steward_cmd::defect_fix_removals::Reading;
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
    let mut data: Value = serde_json::from_str(FIXTURE).expect("fixture");
    let log = &mut data["failing_job"]["log"];
    *log = Value::String(log.as_str().expect("job log").replace(r"\x1b", "\x1b"));
    data
}

#[test]
fn replay_retains_ansi_escapes() {
    let data = fixture();
    let log = data["failing_job"]["log"].as_str().expect("job log");
    assert_eq!(log.matches('\x1b').count(), 2);
    assert!(!log.contains(r"\x1b"));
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
    observation.merge_queue_grouping = Some("ALLGREEN".to_owned());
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
    reader_with_log(reads, None)
}

/// The fixture reader, with the failing `product-quality` job's log (job
/// 145960796702 on #1031's group) replaced by `log` when given.
fn reader_with_log(
    reads: &RefCell<Vec<String>>,
    log: Option<String>,
) -> impl Fn(&[String]) -> Result<String, String> + '_ {
    let data = fixture();
    move |argv: &[String]| {
        let line = argv.join(" ");
        reads.borrow_mut().push(line.clone());
        let job = &data["failing_job"];
        let id = job["id"].as_u64().expect("job id");
        if line.contains(&format!("actions/jobs/{id}/logs")) {
            return Ok(log
                .clone()
                .unwrap_or_else(|| job["log"].as_str().expect("log").to_owned()));
        }
        if line.contains(&format!("actions/jobs/{id}")) {
            return Ok(job["job"].to_string());
        }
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

#[allow(clippy::struct_excessive_bools)] // The fixture toggles independent failure points.
struct Recorder {
    repo: &'static str,
    group: String,
    entry_id: &'static str,
    /// The group head the re-read answers; `None` once dequeued.
    queued: RefCell<Option<String>>,
    dequeued: RefCell<Vec<u64>>,
    reasons: RefCell<Vec<String>>,
    comments: RefCell<Vec<String>>,
    /// Ledger snapshots at each save.
    saves: RefCell<Vec<Value>>,
    save_fails: bool,
    reread_error: Option<&'static str>,
    queue_changed: bool,
    /// A host autonomy clamp read at act time.
    clamp: Option<String>,
    /// The dequeue lands, then the pass stops (panics) before returning.
    crash_after_dequeue: bool,
    dequeue_error: Option<&'static str>,
    crash_during_comment: bool,
    replace_during_guard: bool,
    replace_during_workflow_read: bool,
    group_read: std::cell::Cell<bool>,
    workflow_read: std::cell::Cell<bool>,
    group_change: AbsentGroupChange,
    policy_read: std::cell::Cell<bool>,
    guarded: std::cell::Cell<bool>,
    guarded_rerun: Option<merge_group_stall::ContextResult>,
    policy: (Option<String>, Vec<RequiredCheck>),
    #[cfg(unix)]
    wire: Option<(tempfile::TempDir, GitHubActions)>,
    #[cfg(unix)]
    ledger_override: Option<std::path::PathBuf>,
    #[cfg(unix)]
    confirmation_fails: bool,
    /// Group head -> check runs and statuses on the act-time re-read.
    results: RefCell<BTreeMap<String, Vec<merge_group_stall::ContextResult>>>,
}

impl Recorder {
    fn new(group: String) -> Self {
        let reads = RefCell::new(Vec::new());
        let reader = fixture_reader(&reads);
        let results = fixture()["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .map(|entry| {
                let sha = entry["group_sha"].as_str().expect("sha").to_owned();
                let read = merge_group_stall::read_results(&reader, REPO, &sha, &required_nine())
                    .expect("read");
                (sha, read)
            })
            .collect();
        Self {
            repo: REPO,
            queued: RefCell::new(Some(group.clone())),
            group,
            entry_id: "entry-1031",
            dequeued: RefCell::default(),
            reasons: RefCell::default(),
            comments: RefCell::default(),
            saves: RefCell::default(),
            save_fails: false,
            reread_error: None,
            queue_changed: false,
            clamp: None,
            crash_after_dequeue: false,
            dequeue_error: None,
            crash_during_comment: false,
            replace_during_guard: false,
            replace_during_workflow_read: false,
            group_read: std::cell::Cell::new(false),
            workflow_read: std::cell::Cell::new(false),
            group_change: AbsentGroupChange::Unchanged,
            policy_read: std::cell::Cell::new(false),
            guarded: std::cell::Cell::new(false),
            guarded_rerun: None,
            policy: (Some("ALLGREEN".to_owned()), required_nine()),
            #[cfg(unix)]
            wire: None,
            #[cfg(unix)]
            ledger_override: None,
            #[cfg(unix)]
            confirmation_fails: false,
            results: RefCell::new(results),
        }
    }
}

impl Acts for Recorder {
    fn read_dequeue_policy(&self) -> Result<(Option<String>, Vec<RequiredCheck>), String> {
        assert!(self.guarded.get(), "policy read must run under the guard");
        self.policy_read.set(true);
        Ok(self.policy.clone())
    }

    fn clamped(&self) -> Option<String> {
        self.clamp.clone()
    }
    fn reread(&self, pr: &ObservedPr) -> Result<(String, Option<(String, String)>), String> {
        if let Some(error) = self.reread_error {
            return Err(error.to_owned());
        }
        let id = if self.replace_during_workflow_read && self.workflow_read.get() {
            "replacement-entry"
        } else {
            self.entry_id
        };
        Ok((
            pr.fact.head_sha.clone(),
            self.queued
                .borrow()
                .clone()
                .map(|group| (id.to_owned(), group)),
        ))
    }
    fn read_results(&self, sha: &str) -> Result<Vec<merge_group_stall::ContextResult>, String> {
        self.results
            .borrow()
            .get(sha)
            .cloned()
            .ok_or_else(|| format!("unexpected group {sha}"))
    }
    fn read_group(
        &self,
        sha: &str,
        required: &[RequiredCheck],
    ) -> Result<merge_group_stall::GroupFacts, String> {
        assert!(self.guarded.get() && self.policy_read.get());
        assert_eq!(sha, self.group);
        let reads = RefCell::new(Vec::new());
        let reader = absent_group_reader(501, Some(41), self.group_change, &reads);
        let result = merge_group_stall::read_group(&reader, self.repo, sha, required);
        self.group_read.set(true);
        result
    }
    fn read_workflows(&self, sha: &str) -> Result<Vec<Value>, String> {
        assert!(self.guarded.get() && self.group_read.get());
        assert_eq!(sha, self.group);
        let reads = RefCell::new(Vec::new());
        let reader = absent_group_reader(501, Some(41), self.group_change, &reads);
        let result = crate::check_selector::workflow_runs_on_head(&reader, self.repo, sha);
        self.workflow_read.set(true);
        result
    }
    fn queue_prefix_matches(&self, entry: &merge_group_stall::Entry, expected_id: &str) -> bool {
        let seen_id = if self.guarded.get() && self.replace_during_guard {
            "replacement-entry"
        } else {
            self.entry_id
        };
        !self.queue_changed
            && merge_group_stall::matches_prefix_target(
                entry,
                expected_id,
                Some(&(seen_id.to_owned(), entry.pr_head.clone())),
            )
    }
    fn save(&self, ledger: &StewardLedger) -> Result<(), String> {
        self.saves
            .borrow_mut()
            .push(serde_json::to_value(ledger).expect("ledger json"));
        if self.save_fails {
            return Err("disk full".to_owned());
        }
        #[cfg(unix)]
        if let Some(path) = &self.ledger_override {
            super::super::save_ledger(path, ledger).map_err(|error| error.message().to_owned())?;
        }
        Ok(())
    }
    #[cfg(unix)]
    fn confirm_removal(&self, pr: &ObservedPr, intent_id: &str) -> Result<(), String> {
        if self.confirmation_fails {
            return Err("removal ledger unavailable".to_owned());
        }
        if let Some((dir, _)) = &self.wire {
            super::super::defect_fix_removals::append_confirmation(
                &dir.path().join("removals.jsonl"),
                self.repo,
                pr.fact.number,
                &pr.fact.head_sha,
                at("2026-12-06T05:12:01Z"),
                intent_id,
            )?;
        }
        Ok(())
    }

    #[cfg(unix)]
    fn void_removal(&self, pr: &ObservedPr, intent_id: &str) -> Result<(), String> {
        let (dir, _) = self.wire.as_ref().expect("wire fixture");
        super::super::defect_fix_removals::append_void_intent(
            &dir.path().join("removals.jsonl"),
            self.repo,
            pr.fact.number,
            &pr.fact.head_sha,
            "dequeue refused before dispatch",
            at("2026-12-06T05:10:31Z"),
            intent_id,
        )
    }

    fn dequeue(
        &self,
        pr: &ObservedPr,
        target: merge_group_stall::DequeueTarget<'_>,
        reason: &str,
        intent_id: &str,
        ledger: &mut StewardLedger,
    ) -> Result<Option<String>, merge_group_stall::DequeueError> {
        self.guarded.set(true);
        if let Some(rerun) = self.guarded_rerun.clone() {
            self.results
                .borrow_mut()
                .get_mut(&target.entry.group_sha)
                .expect("guarded group")
                .push(rerun);
        }
        if let Some(why) =
            merge_group_stall::guarded_dequeue_refusal(self, pr, &target, ledger, self.repo)
        {
            return Err(merge_group_stall::DequeueError::Refused(why));
        }
        #[cfg(not(unix))]
        let _ = intent_id;
        #[cfg(unix)]
        if let Some((dir, actions)) = &self.wire {
            super::super::defect_fix_removals::append_intent(
                &dir.path().join("removals.jsonl"),
                self.repo,
                pr.fact.number,
                &pr.fact.head_sha,
                reason,
                at("2026-12-06T05:10:30Z"),
                intent_id,
            )
            .expect("provisional removal");
            let mut observation = observation(self.policy.1.clone());
            observation.repo = self.repo.to_owned();
            let control = mutation_control(dir, "studio", "studio");
            let ledger_path = dir.path().join("ledger.json");
            let context = mutation_apply_context(actions, &observation, &ledger_path, &control);
            let result = super::super::unapproved_admission::dequeue_with_receipt(
                &context,
                pr,
                &pr.fact.head_sha,
                ledger,
                "defect-fix",
                Some(target.entry_id),
            );
            return merge_group_stall::dequeue_dispatch_result(result, Ok(()));
        }
        self.dequeued.borrow_mut().push(pr.fact.number);
        self.reasons.borrow_mut().push(reason.to_owned());
        self.queued.replace(None);
        assert!(
            !self.crash_after_dequeue,
            "the pass stops after the dequeue landed"
        );
        if let Some(error) = self.dequeue_error {
            return Err(merge_group_stall::DequeueError::Ambiguous {
                error: error.to_owned(),
                dispatch_completed_at: None,
            });
        }
        let _ = &self.group;
        Ok(None)
    }
    fn comment(&self, _pr: u64, body: &str) -> Result<(), String> {
        assert!(
            !self.crash_during_comment,
            "controller stopped in comment transport"
        );
        self.comments.borrow_mut().push(body.to_owned());
        Ok(())
    }
}

fn decide(pass: &StallPass, number: u64, apply: bool, acts: &Recorder) -> Option<PrReport> {
    decide_at(
        pass,
        number,
        apply,
        acts,
        &mut StewardLedger::default(),
        "2026-12-06T05:10:30Z",
    )
}

fn decide_at(
    pass: &StallPass,
    number: u64,
    apply: bool,
    acts: &Recorder,
    ledger: &mut StewardLedger,
    now: &str,
) -> Option<PrReport> {
    let pr = pr(number);
    let decision = StewardDecision::Queued {
        position: pr.fact.queue_position.expect("position"),
    };
    merge_group_stall::decide(
        pass,
        apply,
        acts.repo,
        &pr,
        &decision,
        ledger,
        acts,
        at(now),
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
    assert_eq!(
        reads.len(),
        8,
        "two light reads per group, then the doomed candidate's job and log: {reads:?}"
    );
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
    // Dry run: its own token, which the scheduling loop keeps queued.
    assert_eq!(blocked.blocked_on, "merge_group_failed:product-quality");
    assert_eq!(
        crate::app::merge_steward_cmd::scheduling_loop::state_for(
            &blocked.blocked_on,
            &reports[0].decision,
            false
        ),
        Some(crate::app::merge_steward_cmd::scheduling_loop::LoopState::Queued)
    );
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
    assert_eq!(
        reports[0].blocked.blocked_on,
        "merge_group_stalled:product-quality"
    );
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

fn result(
    id: u64,
    name: &str,
    app: u64,
    completed: bool,
    conclusion: Option<&str>,
) -> merge_group_stall::ContextResult {
    merge_group_stall::ContextResult {
        name: name.to_owned(),
        app: Some(app),
        id,
        status: false,
        suite_id: None,
        completed,
        conclusion: conclusion.map(str::to_owned),
        at: Some(at("2026-12-06T05:10:27Z")),
        reported_at: Some(at("2026-12-06T05:10:27Z")),
        url: None,
    }
}

fn product_quality() -> Vec<RequiredCheck> {
    vec![RequiredCheck {
        context: "product-quality".to_owned(),
        app_id: Some(ACTIONS),
    }]
}

#[test]
fn independent_producer_uses_the_newest_cross_kind_result() {
    let mut older_pass = result(10, "product-quality", ACTIONS, true, Some("success"));
    older_pass.reported_at = Some(at("2026-12-06T05:10:00Z"));
    let mut newer_failure = result(3, "product-quality", ACTIONS, true, Some("failure"));
    newer_failure.status = true;
    newer_failure.suite_id = Some(7);
    newer_failure.reported_at = Some(at("2026-12-06T05:20:00Z"));
    let facts = merge_group_stall::GroupFacts {
        results: vec![older_pass, newer_failure],
        ..Default::default()
    };
    let run = merge_group_stall::GroupRun {
        id: 22,
        attempt: None,
        suite_id: Some(7),
        workflow_id: Some(8),
        name: "Missing workflow".to_owned(),
        path: ".github/workflows/missing.yml".to_owned(),
        status: "completed".to_owned(),
        conclusion: None,
        updated_at: None,
        url: None,
    };

    assert!(!merge_group_stall::independent_producer(
        &run,
        &facts,
        &product_quality()
    ));
}

/// (Fable 4) A newer re-run of the failed context beats the older failure,
/// whether it is still going or passed.
#[test]
fn a_newer_rerun_in_progress_or_passed_beats_an_older_failure() {
    let failed = result(10, "product-quality", ACTIONS, true, Some("failure"));
    let going = result(11, "product-quality", ACTIONS, false, None);
    let passed = result(11, "product-quality", ACTIONS, true, Some("success"));
    assert!(
        merge_group_stall::failed_required(std::slice::from_ref(&failed), &product_quality())
            .is_some()
    );
    assert!(
        merge_group_stall::failed_required(&[going, failed.clone()], &product_quality()).is_none()
    );
    assert!(merge_group_stall::failed_required(&[passed, failed], &product_quality()).is_none());
}

/// (1996-r4-f1) When both the check run and the commit status of a required
/// context fail, the status is the one reported, so `vet_failed` refuses
/// instead of reading only the check run's job log.
#[test]
fn a_failing_status_is_chosen_over_a_failing_check_run() {
    let run = result(20, "product-quality", ACTIONS, true, Some("failure"));
    let mut status = result(5, "product-quality", ACTIONS, true, Some("failure"));
    status.status = true;
    for results in [[run.clone(), status.clone()], [status.clone(), run.clone()]] {
        let failed = merge_group_stall::failed_required(&results, &product_quality())
            .expect("a required context failed");
        assert!(failed.status, "the failing status must be the one judged");
        assert_eq!(failed.run_id, 5);
    }
}

/// (Fable 4) A check of the same name from another app is not the required
/// context: its failure does not count, and does not hide the rule's pass.
#[test]
fn the_same_name_from_another_app_is_not_the_required_context() {
    let ours = result(10, "product-quality", ACTIONS, true, Some("success"));
    let theirs = result(11, "product-quality", 999, true, Some("failure"));
    assert!(
        merge_group_stall::failed_required(&[ours, theirs.clone()], &product_quality()).is_none()
    );
    assert!(merge_group_stall::failed_required(&[theirs], &product_quality()).is_none());
}

/// (Fable 4) An entry ahead whose same context is still running has not
/// passed it: the entry behind waits.
#[test]
fn an_entry_ahead_still_pending_keeps_the_one_behind_waiting() {
    let own = [result(
        10,
        "product-quality",
        ACTIONS,
        true,
        Some("failure"),
    )];
    let ahead_results = [result(20, "product-quality", ACTIONS, false, None)];
    let ahead = [merge_group_stall::Ahead {
        pr: 1022,
        results: Some(&ahead_results),
    }];
    let Some(Verdict::Failed { waits_on, .. }) =
        merge_group_stall::judge_failed(&own, &product_quality(), Some(&ahead))
    else {
        panic!("failed verdict expected");
    };
    assert_eq!(
        waits_on.as_deref(),
        Some("#1022 ahead has not passed `product-quality` yet")
    );
}

/// (Fable 5) `action_required` waits for a person; it is not a failure that
/// dooms a group.
#[test]
fn action_required_is_not_a_reported_failure() {
    let waiting = result(
        10,
        "product-quality",
        ACTIONS,
        true,
        Some("action_required"),
    );
    assert!(merge_group_stall::failed_required(&[waiting], &product_quality()).is_none());
}

/// (Fable 1) A re-run of `product-quality` that passed (or is still going)
/// lands between the pass's reading and the act: nothing is dequeued and
/// nothing is recorded, so a later pass decides again.
#[test]
fn a_changed_queue_prefix_refuses_the_dequeue() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let mut acts = Recorder::new(group(1031));
    acts.queue_changed = true;
    let report = decide(&pass, 1031, true, &acts).expect("decided");
    assert!(acts.dequeued.borrow().is_empty(), "{report:?}");
    assert!(acts.saves.borrow().is_empty());
}

#[test]
fn a_passing_rerun_at_guarded_dispatch_leaves_the_same_entry_queued() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let mut acts = Recorder::new(group(1031));
    acts.guarded_rerun = Some(result(
        145_960_900_000,
        "product-quality",
        ACTIONS,
        true,
        Some("success"),
    ));
    let report = decide(&pass, 1031, true, &acts).expect("guarded result");
    assert!(acts.dequeued.borrow().is_empty());
    assert!(acts.comments.borrow().is_empty());
    assert!(
        report
            .error
            .as_deref()
            .unwrap()
            .contains("guarded check re-read"),
        "{report:?}"
    );
}

#[test]
fn a_rerun_between_observe_and_decide_refuses_the_dequeue() {
    for rerun in [
        result(
            145_960_900_000,
            "product-quality",
            ACTIONS,
            true,
            Some("success"),
        ),
        result(145_960_900_000, "product-quality", ACTIONS, false, None),
    ] {
        let (pass, _) = replay(required_nine(), PoisonHold::On);
        assert!(pass.doomed(1031).is_some());
        let acts = Recorder::new(group(1031));
        acts.results
            .borrow_mut()
            .get_mut(&group(1031))
            .expect("group")
            .push(rerun);
        let mut ledger = StewardLedger::default();
        let report = decide_at(
            &pass,
            1031,
            true,
            &acts,
            &mut ledger,
            "2026-12-06T05:12:00Z",
        )
        .expect("decided");
        assert_eq!(
            report.mutation.as_deref(),
            Some("doomed_group_not_dequeued:product-quality:ab8626df1042")
        );
        let mut rows = vec![report];
        merge_group_stall::annotate(&pass, &mut rows);
        assert_eq!(rows[0].blocked.blocked_on, "queued");
        assert!(
            rows[0]
                .blocked
                .blocked_detail
                .as_deref()
                .is_some_and(|detail| detail.contains("dequeue not confirmed"))
        );
        assert!(acts.dequeued.borrow().is_empty());
        assert!(
            ledger.doomed_dequeues.is_empty(),
            "{:?}",
            ledger.doomed_dequeues
        );
    }
}

/// (Fable 2) A failing job whose log shows an environment failure (a host
/// that did not resolve) keeps the entry waiting: nothing is dequeued.
#[test]
fn an_environment_failure_is_not_doomed() {
    let data = fixture();
    let log = data["failing_job"]["log"].as_str().expect("log").replace(
        "##[error]..................Fs.F",
        "curl: (6) Could not resolve host: registry.npmjs.org\n2026-12-06T05:10:25.2385580Z ##[error]..................Fs.F",
    );
    let reads = RefCell::new(Vec::new());
    let pass = merge_group_stall::observe(
        &reader_with_log(&reads, Some(log)),
        &observation(required_nine()),
        PoisonHold::On,
        &BTreeMap::new(),
        at("2026-12-06T05:10:30Z"),
    );
    let Some(Verdict::Failed { waits_on, .. }) = pass.entries.get(&1031).map(|e| &e.verdict) else {
        panic!("{:?}", pass.entries);
    };
    assert!(
        waits_on
            .as_deref()
            .is_some_and(|why| why.contains("environment failure")),
        "{waits_on:?}"
    );
    let acts = Recorder::new(group(1031));
    assert!(decide(&pass, 1031, true, &acts).is_none());
    assert!(acts.dequeued.borrow().is_empty());
}

/// (Fable 2) A failing job whose log cannot be read is never read as "not
/// the environment": the entry waits.
#[test]
fn an_unreadable_failing_job_is_not_doomed() {
    let reads = RefCell::new(Vec::new());
    let inner = fixture_reader(&reads);
    let failing = |argv: &[String]| {
        if argv.join(" ").contains("actions/jobs/") {
            return Err("HTTP 502".to_owned());
        }
        inner(argv)
    };
    let pass = merge_group_stall::observe(
        &failing,
        &observation(required_nine()),
        PoisonHold::On,
        &BTreeMap::new(),
        at("2026-12-06T05:10:30Z"),
    );
    assert!(pass.doomed(1031).is_none(), "{:?}", pass.entries);
}

/// (1996-r6-f1) A `timed_out` or `startup_failure` required context is a
/// reported failure no job log can classify: it waits with an explicit reason
/// and no log is read, instead of failing inside the log reader.
#[test]
fn a_timed_out_or_unstarted_context_waits_without_reading_a_log() {
    for conclusion in ["timed_out", "startup_failure"] {
        let reads = RefCell::new(Vec::new());
        let inner = fixture_reader(&reads);
        let swapped = |argv: &[String]| {
            inner(argv).map(|body| {
                if argv.join(" ").contains("/check-runs") {
                    body.replace(
                        "\"conclusion\":\"failure\"",
                        &format!("\"conclusion\":\"{conclusion}\""),
                    )
                } else {
                    body
                }
            })
        };
        let pass = merge_group_stall::observe(
            &swapped,
            &observation(required_nine()),
            PoisonHold::On,
            &BTreeMap::new(),
            at("2026-12-06T05:10:30Z"),
        );
        assert!(
            pass.doomed(1031).is_none(),
            "{conclusion}: {:?}",
            pass.entries
        );
        let waits = format!("{:?}", pass.entries);
        assert!(
            waits.contains(&format!(
                "concluded `{conclusion}`, which no job log can show"
            )),
            "{conclusion}: {waits}"
        );
        assert!(
            !reads
                .borrow()
                .iter()
                .any(|read| read.contains("actions/jobs/")),
            "{conclusion}: no job log is read"
        );
    }
}

/// (Fable 2) An outage that fails the same context on entries 2 and 3 in
/// turn dequeues at most one: after #1031's dequeue, #1037 (now second, its
/// group rebuilt) is capped inside the window.
#[test]
fn one_reported_failure_dequeue_per_context_per_window() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let acts = Recorder::new(group(1031));
    let mut ledger = StewardLedger::default();
    let first = decide_at(
        &pass,
        1031,
        true,
        &acts,
        &mut ledger,
        "2026-12-06T05:10:30Z",
    )
    .expect("decided");
    assert_eq!(
        first.mutation.as_deref(),
        Some("doomed_group_dequeued:product-quality:ab8626df1042")
    );
    // #1037's rebuilt group, now behind #1022 only, fails the same context.
    let mut later = pass.clone();
    let mut entry = later.entries.get(&1031).expect("entry").clone();
    entry.pr = 1037;
    entry.pr_head = pr(1037).fact.head_sha;
    entry.group_sha = "1111111111111111111111111111111111111111".to_owned();
    later.entries.clear();
    later.entries.insert(1037, entry);
    let acts = Recorder::new("1111111111111111111111111111111111111111".to_owned());
    let capped = decide_at(
        &later,
        1037,
        true,
        &acts,
        &mut ledger,
        "2026-12-06T05:40:00Z",
    )
    .expect("decided");
    assert_eq!(
        capped.mutation.as_deref(),
        Some("doomed_group_capped:product-quality:111111111111")
    );
    assert!(acts.dequeued.borrow().is_empty());
    // Past the window it is judged again (here it then dequeues).
    let after = decide_at(
        &later,
        1037,
        false,
        &acts,
        &mut ledger,
        "2026-12-06T09:20:00Z",
    )
    .expect("decided");
    assert_eq!(
        after.mutation.as_deref(),
        Some("would_dequeue_doomed_group:product-quality:111111111111")
    );
}

/// (Fable 6) The intent is saved before the dequeue; a pass that stops right
/// after the dequeue landed cannot attribute a shared App timeline event.
/// The saved intent stays pending and prevents a second dequeue.
#[test]
fn a_crash_after_dequeue_preserves_an_unattributable_intent() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let mut acts = Recorder::new(group(1031));
    acts.crash_after_dequeue = true;
    let mut ledger = StewardLedger::default();
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        decide_at(
            &pass,
            1031,
            true,
            &acts,
            &mut ledger,
            "2026-12-06T05:10:30Z",
        )
    }));
    assert!(crashed.is_err(), "the pass stopped");
    assert_eq!(*acts.dequeued.borrow(), vec![1031]);
    let saved: StewardLedger = serde_json::from_value(
        acts.saves
            .borrow()
            .last()
            .cloned()
            .expect("saved before the dequeue"),
    )
    .expect("ledger");
    let key = merge_group_stall::receipt_key(REPO, 1031, &group(1031));
    assert_eq!(
        saved.doomed_dequeues.get(&key).map(|r| r.outcome.as_str()),
        Some("intent")
    );
    assert_eq!(
        saved.doomed_dequeues[&key].entry_id.as_deref(),
        Some("entry-1031")
    );
    // The next pass starts from the saved ledger.
    let mut ledger = saved;
    acts.crash_after_dequeue = false;
    let observation = observation(required_nine());
    let void = |_, _: &str, _: &str| -> Result<(), String> { panic!("no void") };
    let unread = merge_group_stall::settle_intents(
        &mut ledger,
        &observation,
        &|_| Err("missing group head".to_owned()),
        &Reading::default(),
        &void,
        at("2026-12-06T05:12:00Z"),
    );
    assert!(unread[0].contains("missing group head"), "{unread:?}");
    assert_eq!(ledger.doomed_dequeues[&key].outcome, "intent");
    assert!(acts.comments.borrow().is_empty());
    let live = intent_queue(None, &[matching_removal()]);
    let pending = merge_group_stall::settle_intents(
        &mut ledger,
        &observation,
        &|_| Ok(live.clone()),
        &Reading::default(),
        &void,
        at("2026-12-06T05:15:00Z"),
    );
    assert!(pending[0].contains("intent pending"), "{pending:?}");
    assert_eq!(*acts.dequeued.borrow(), vec![1031], "never dequeued twice");
    assert!(acts.comments.borrow().is_empty());
    assert_eq!(ledger.doomed_dequeues[&key].outcome, "intent");
}

/// (Fable 6) An intent that cannot be saved stops the dequeue.
#[test]
fn an_intent_that_cannot_be_saved_dequeues_nothing() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let mut acts = Recorder::new(group(1031));
    acts.save_fails = true;
    let mut ledger = StewardLedger::default();
    let report = decide_at(
        &pass,
        1031,
        true,
        &acts,
        &mut ledger,
        "2026-12-06T05:10:30Z",
    )
    .expect("decided");
    assert_eq!(
        report.mutation.as_deref(),
        Some("doomed_group_not_dequeued:product-quality:ab8626df1042")
    );
    assert!(acts.dequeued.borrow().is_empty());
    assert!(ledger.doomed_dequeues.is_empty());
}

/// Grouping: under `HEADGREEN` (or an unread grouping) a failing group does
/// not doom its entry; it is reported only.
#[test]
fn only_an_allgreen_queue_dooms_a_reported_failure() {
    for grouping in [Some("HEADGREEN"), None] {
        let reads = RefCell::new(Vec::new());
        let mut observation = observation(required_nine());
        observation.merge_queue_grouping = grouping.map(str::to_owned);
        let pass = merge_group_stall::observe(
            &fixture_reader(&reads),
            &observation,
            PoisonHold::On,
            &BTreeMap::new(),
            at("2026-12-06T05:10:30Z"),
        );
        let Some(Verdict::Failed { waits_on, .. }) = pass.entries.get(&1031).map(|e| &e.verdict)
        else {
            panic!("{:?}", pass.entries);
        };
        assert!(
            waits_on
                .as_deref()
                .is_some_and(|why| why.contains("not ALLGREEN")),
            "{grouping:?}: {waits_on:?}"
        );
        let acts = Recorder::new(group(1031));
        assert!(decide(&pass, 1031, true, &acts).is_none());
    }
}

/// The grouping strategy is read from the evaluated branch rules.
#[test]
fn the_grouping_strategy_is_read_from_the_evaluated_rules() {
    let pages = serde_json::json!([[
        {"type": "pull_request", "parameters": {}},
        {"type": "merge_queue", "parameters": {"grouping_strategy": "ALLGREEN"}}
    ]]);
    assert_eq!(
        crate::app::merge_steward_cmd::observation::merge_queue_grouping(&pages).as_deref(),
        Some("ALLGREEN")
    );
    assert_eq!(
        crate::app::merge_steward_cmd::observation::merge_queue_grouping(&serde_json::json!([])),
        None
    );
}

#[test]
fn live_queue_read_requires_explicit_absence() {
    use serde_json::json;
    let head = group(1031);
    for unread in [
        json!({}),
        json!({"mergeQueueEntry": {"headCommit": null}}),
        json!({"mergeQueueEntry": {"headCommit": {"oid": "1234"}}}),
    ] {
        assert!(
            merge_group_stall::live_queue_group(&unread).is_err(),
            "{unread}"
        );
    }
    assert_eq!(
        merge_group_stall::live_queue_group(&json!({"mergeQueueEntry": null})),
        Ok(None)
    );
    let queued = json!({"mergeQueueEntry": {"headCommit": {"oid": head}}});
    assert_eq!(merge_group_stall::live_queue_group(&queued), Ok(Some(head)));
}

#[test]
fn pre_dispatch_read_requires_graphql_success_and_exact_entry_identity() {
    let valid = serde_json::json!({"data":{"repository":{"pullRequest":{
        "headRefOid":pr(1031).fact.head_sha,
        "mergeQueueEntry":{"id":"entry-1031","headCommit":{"oid":group(1031)}}
    }}}});
    assert_eq!(
        merge_group_stall::live_queue_identity(&valid),
        Ok((
            pr(1031).fact.head_sha,
            Some(("entry-1031".to_owned(), group(1031)))
        ))
    );
    for changed in ["errors", "head", "id", "group"] {
        let mut unread = valid.clone();
        match changed {
            "errors" => unread["errors"] = serde_json::json!([{"message":"partial result"}]),
            "head" => {
                unread["data"]["repository"]["pullRequest"]["headRefOid"] =
                    serde_json::json!("short");
            }
            "id" => {
                unread["data"]["repository"]["pullRequest"]["mergeQueueEntry"]["id"] =
                    serde_json::Value::Null;
            }
            "group" => {
                unread["data"]["repository"]["pullRequest"]["mergeQueueEntry"]["headCommit"]["oid"] =
                    serde_json::json!("short");
            }
            _ => unreachable!(),
        }
        assert!(
            merge_group_stall::live_queue_identity(&unread).is_err(),
            "{changed}"
        );
    }
}

#[test]
fn an_unattributed_absence_keeps_the_intent() {
    let key = merge_group_stall::receipt_key(REPO, 1031, &group(1031));
    let intent = || merge_group_stall::Receipt {
        at: "2026-12-06T05:10:30Z".to_owned(),
        dispatch_completed_at: Some("2026-12-06T05:10:31Z".to_owned()),
        outcome: "intent".to_owned(),
        commented: false,
        comment: None,
        context: Some("product-quality".to_owned()),
        reported: true,
        head: Some(pr(1031).fact.head_sha),
        intent_id: Some("intent-1031".to_owned()),
        entry_id: Some("entry-1031".to_owned()),
    };
    let mut ledger = StewardLedger::default();
    ledger.doomed_dequeues.insert(key.clone(), intent());
    let mut queue = observation(required_nine());
    queue
        .merge_group_enqueued_at
        .insert(1031, "2026-12-06T05:02:45Z".to_owned());
    let absent = |_| {
        Ok(
            serde_json::json!({"data":{"repository":{"pullRequest":{"headRefOid":pr(1031).fact.head_sha,"isInMergeQueue":false,"mergeQueueEntry":null,"timelineItems":{"pageInfo":{"hasPreviousPage":false},"nodes":[]}}}}}),
        )
    };
    let void = |_, _: &str, _: &str| -> Result<(), String> { panic!("no void") };
    assert_eq!(
        merge_group_stall::settle_intents(
            &mut ledger,
            &queue,
            &absent,
            &Reading::default(),
            &void,
            at("2026-12-06T05:12:00Z")
        )
        .len(),
        1
    );
    queue.merge_group_heads.remove(&1031);
    assert_eq!(
        merge_group_stall::settle_intents(
            &mut ledger,
            &queue,
            &absent,
            &Reading::default(),
            &void,
            at("2026-12-06T05:12:00Z")
        )
        .len(),
        1
    );
    queue.merge_group_enqueued_at.clear();
    queue.merge_queue = false;
    assert!(
        merge_group_stall::settle_intents(
            &mut ledger,
            &queue,
            &absent,
            &Reading::default(),
            &void,
            at("2026-12-06T05:12:00Z")
        )
        .is_empty()
    );
    assert_eq!(ledger.doomed_dequeues[&key].outcome, "intent");
    queue.merge_queue = true;
    let lines = merge_group_stall::settle_intents(
        &mut ledger,
        &queue,
        &absent,
        &Reading::default(),
        &void,
        at("2026-12-06T05:12:00Z"),
    );
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(ledger.doomed_dequeues[&key].outcome, "intent");
}

fn saved_intent() -> (StewardLedger, String) {
    let key = merge_group_stall::receipt_key(REPO, 1031, &group(1031));
    let mut ledger = StewardLedger::default();
    ledger.doomed_dequeues.insert(
        key.clone(),
        merge_group_stall::Receipt {
            at: "2026-12-06T05:10:30Z".to_owned(),
            dispatch_completed_at: Some("2026-12-06T05:10:31Z".to_owned()),
            outcome: "intent".to_owned(),
            commented: false,
            comment: None,
            context: Some("product-quality".to_owned()),
            reported: true,
            head: Some(pr(1031).fact.head_sha),
            intent_id: Some("intent-1031".to_owned()),
            entry_id: Some("entry-1031".to_owned()),
        },
    );
    (ledger, key)
}

fn intent_queue(current: Option<&str>, removals: &[Value]) -> Value {
    serde_json::json!({"data":{"repository":{"pullRequest":{
        "headRefOid":pr(1031).fact.head_sha,
        "isInMergeQueue":current.is_some(),
        "mergeQueueEntry":current.map(|group| serde_json::json!({"id":"entry-1031","headCommit":{"oid":group}})),
        "timelineItems":{"pageInfo":{"hasPreviousPage":false},"nodes":removals}
    }}}})
}

fn matching_removal() -> Value {
    serde_json::json!({
        "__typename":"RemovedFromMergeQueueEvent",
        "createdAt":"2026-12-06T05:10:31Z",
        "reason":"manual",
        "actor":{"login":"shipyard-local[bot]"},
        "beforeCommit":{"oid":group(1031),"parents":{"nodes":[
            {"oid":"b".repeat(40)}, {"oid":pr(1031).fact.head_sha}
        ]}}
    })
}

#[test]
fn same_entry_after_group_rebuild_voids_the_provisional_removal() {
    let (mut ledger, key) = saved_intent();
    let queue = observation(required_nine());
    let replacement = "f".repeat(40);
    let live = intent_queue(Some(&replacement), &[]);
    let voids = RefCell::new(Vec::new());
    let lines = merge_group_stall::settle_intents(
        &mut ledger,
        &queue,
        &|_| Ok(live.clone()),
        &Reading::default(),
        &|number, head, intent| {
            voids
                .borrow_mut()
                .push((number, head.to_owned(), intent.to_owned()));
            Ok(())
        },
        at("2026-12-06T05:12:00Z"),
    );
    assert!(lines[0].contains("provisional removal voided"), "{lines:?}");
    assert_eq!(
        ledger.doomed_dequeues[&key].outcome,
        "failed: exact entry survived dequeue"
    );
    assert_eq!(voids.borrow().len(), 1);
}

#[test]
fn new_entry_with_same_group_keeps_saved_intent() {
    let (mut ledger, key) = saved_intent();
    let queue = observation(required_nine());
    let mut live = intent_queue(Some(&group(1031)), &[]);
    live["data"]["repository"]["pullRequest"]["mergeQueueEntry"]["id"] =
        serde_json::json!("replacement-entry");
    let lines = merge_group_stall::settle_intents(
        &mut ledger,
        &queue,
        &|_| Ok(live.clone()),
        &Reading::default(),
        &|_, _, _| panic!("replacement entry cannot void"),
        at("2026-12-06T05:12:00Z"),
    );
    assert!(lines[0].contains("intent pending"), "{lines:?}");
    assert_eq!(ledger.doomed_dequeues[&key].outcome, "intent");
}

#[test]
fn same_entry_inside_grace_keeps_saved_intent() {
    let (mut ledger, key) = saved_intent();
    let queue = observation(required_nine());
    let live = intent_queue(Some(&group(1031)), &[]);
    let lines = merge_group_stall::settle_intents(
        &mut ledger,
        &queue,
        &|_| Ok(live.clone()),
        &Reading::default(),
        &|_, _, _| panic!("grace cannot void"),
        at("2026-12-06T05:10:59Z"),
    );
    assert!(lines[0].contains("intent pending"), "{lines:?}");
    assert_eq!(ledger.doomed_dequeues[&key].outcome, "intent");
}

#[test]
fn legacy_intent_without_entry_id_stays_pending() {
    let (mut ledger, key) = saved_intent();
    ledger
        .doomed_dequeues
        .get_mut(&key)
        .expect("intent")
        .entry_id = None;
    let queue = observation(required_nine());
    let live = intent_queue(Some(&group(1031)), &[]);
    let lines = merge_group_stall::settle_intents(
        &mut ledger,
        &queue,
        &|_| Ok(live.clone()),
        &Reading::default(),
        &|_, _, _| panic!("legacy intent cannot void"),
        at("2026-12-06T05:12:00Z"),
    );
    assert!(
        lines[0].contains("lacks exact recovery identity"),
        "{lines:?}"
    );
    assert_eq!(ledger.doomed_dequeues[&key].outcome, "intent");
}

#[test]
fn rounded_event_before_fractional_intent_is_not_precise_removal_evidence() {
    let (mut ledger, key) = saved_intent();
    ledger.doomed_dequeues.get_mut(&key).expect("intent").at =
        "2026-12-06T05:10:30.500Z".to_owned();
    let queue = observation(required_nine());
    let mut removal = matching_removal();
    removal["createdAt"] = serde_json::json!("2026-12-06T05:10:30Z");
    let mut live = intent_queue(Some(&group(1031)), &[removal]);
    live["data"]["repository"]["pullRequest"]["mergeQueueEntry"]["id"] =
        serde_json::json!("replacement-entry");
    let lines = merge_group_stall::settle_intents(
        &mut ledger,
        &queue,
        &|_| Ok(live.clone()),
        &Reading::default(),
        &|_, _, _| panic!("ambiguous time cannot void"),
        at("2026-12-06T05:12:00Z"),
    );
    assert!(lines[0].contains("intent pending"), "{lines:?}");
    assert_eq!(ledger.doomed_dequeues[&key].outcome, "intent");
}

#[test]
fn exact_entry_survival_voids_only_its_provisional_removal() {
    let (mut ledger, key) = saved_intent();
    let queue = observation(required_nine());
    let live = intent_queue(Some(&group(1031)), &[]);
    let voids = RefCell::new(Vec::new());
    let lines = merge_group_stall::settle_intents(
        &mut ledger,
        &queue,
        &|_| Ok(live.clone()),
        &Reading::default(),
        &|number, head, intent| {
            voids
                .borrow_mut()
                .push((number, head.to_owned(), intent.to_owned()));
            Ok(())
        },
        at("2026-12-06T05:12:00Z"),
    );
    assert!(lines[0].contains("provisional removal voided"), "{lines:?}");
    assert_eq!(
        ledger.doomed_dequeues[&key].outcome,
        "failed: exact entry survived dequeue"
    );
    assert_eq!(
        voids.borrow().as_slice(),
        &[(1031, pr(1031).fact.head_sha, "intent-1031".to_owned())]
    );
}

#[test]
fn matching_shared_app_removal_stays_ambiguous_after_readmission() {
    let (mut ledger, key) = saved_intent();
    let queue = observation(required_nine());
    let replacement = "f".repeat(40);
    let mut live = intent_queue(Some(&replacement), &[matching_removal()]);
    live["data"]["repository"]["pullRequest"]["mergeQueueEntry"]["id"] =
        serde_json::json!("MQE_replacement");
    let void =
        |_, _: &str, _: &str| -> Result<(), String> { panic!("ambiguous removal cannot void") };
    let lines = merge_group_stall::settle_intents(
        &mut ledger,
        &queue,
        &|_| Ok(live.clone()),
        &Reading::default(),
        &void,
        at("2026-12-06T05:12:00Z"),
    );
    assert!(lines[0].contains("intent pending"), "{lines:?}");
    assert_eq!(ledger.doomed_dequeues[&key].outcome, "intent");
}

#[test]
fn matching_shared_app_removal_and_new_head_stay_ambiguous() {
    let (mut ledger, key) = saved_intent();
    let queue = observation(required_nine());
    let mut live = intent_queue(Some(&group(1031)), &[matching_removal()]);
    live["data"]["repository"]["pullRequest"]["headRefOid"] = serde_json::json!("e".repeat(40));
    live["data"]["repository"]["pullRequest"]["mergeQueueEntry"]["id"] =
        serde_json::json!("replacement-entry");
    let lines = merge_group_stall::settle_intents(
        &mut ledger,
        &queue,
        &|_| Ok(live.clone()),
        &Reading::default(),
        &|_, _, _| panic!("ambiguous removal cannot void"),
        at("2026-12-06T05:12:00Z"),
    );
    assert!(lines[0].contains("intent pending"), "{lines:?}");
    assert_eq!(ledger.doomed_dequeues[&key].outcome, "intent");
}

#[test]
fn unreadable_outcome_keeps_saved_intent() {
    let (mut ledger, key) = saved_intent();
    let mut queue = observation(required_nine());
    queue.merge_group_heads.remove(&1031);
    queue.merge_group_enqueued_at.remove(&1031);
    let void =
        |_, _: &str, _: &str| -> Result<(), String> { panic!("unreadable outcome cannot void") };
    let lines = merge_group_stall::settle_intents(
        &mut ledger,
        &queue,
        &|_| Err("HTTP 502".to_owned()),
        &Reading::default(),
        &void,
        at("2026-12-06T05:12:00Z"),
    );
    assert!(lines[0].contains("HTTP 502"), "{lines:?}");
    assert_eq!(ledger.doomed_dequeues[&key].outcome, "intent");
}

#[test]
fn a_removal_with_the_wrong_identity_does_not_confirm_the_intent() {
    let queue = observation(required_nine());
    for changed in ["reason", "actor", "group", "head", "time"] {
        let (mut ledger, key) = saved_intent();
        let mut removal = matching_removal();
        match changed {
            "reason" => removal["reason"] = serde_json::json!("failed_checks"),
            "actor" => removal["actor"]["login"] = serde_json::json!("someone-else"),
            "group" => removal["beforeCommit"]["oid"] = serde_json::json!("f".repeat(40)),
            "head" => {
                removal["beforeCommit"]["parents"]["nodes"][1]["oid"] =
                    serde_json::json!("f".repeat(40));
            }
            "time" => removal["createdAt"] = serde_json::json!("2026-12-06T05:10:29Z"),
            _ => unreachable!(),
        }
        let replacement = "f".repeat(40);
        let mut live = intent_queue(Some(&replacement), &[removal]);
        live["data"]["repository"]["pullRequest"]["mergeQueueEntry"]["id"] =
            serde_json::json!("replacement-entry");
        let lines = merge_group_stall::settle_intents(
            &mut ledger,
            &queue,
            &|_| Ok(live.clone()),
            &Reading::default(),
            &|_, _, _| panic!("cannot void"),
            at("2026-12-06T05:12:00Z"),
        );
        assert!(lines[0].contains("intent pending"), "{changed}: {lines:?}");
        assert_eq!(ledger.doomed_dequeues[&key].outcome, "intent", "{changed}");
    }
}

#[test]
fn a_truncated_timeline_cannot_prove_survival() {
    let (mut ledger, key) = saved_intent();
    let queue = observation(required_nine());
    let mut live = intent_queue(Some(&group(1031)), &[]);
    live["data"]["repository"]["pullRequest"]["timelineItems"]["pageInfo"]["hasPreviousPage"] =
        serde_json::json!(true);
    let lines = merge_group_stall::settle_intents(
        &mut ledger,
        &queue,
        &|_| Ok(live.clone()),
        &Reading::default(),
        &|_, _, _| panic!("cannot void"),
        at("2026-12-06T05:12:00Z"),
    );
    assert!(lines[0].contains("truncated"), "{lines:?}");
    assert_eq!(ledger.doomed_dequeues[&key].outcome, "intent");
}

#[test]
fn an_error_after_dispatch_retains_the_saved_intent() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let mut acts = Recorder::new(group(1031));
    acts.dequeue_error = Some("response lost after dispatch");
    let mut ledger = StewardLedger::default();
    let report = decide_at(
        &pass,
        1031,
        true,
        &acts,
        &mut ledger,
        "2026-12-06T05:10:30Z",
    )
    .expect("decided");
    let key = merge_group_stall::receipt_key(REPO, 1031, &group(1031));
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|error| error.contains("response lost"))
    );
    assert_eq!(ledger.doomed_dequeues[&key].outcome, "intent");
    assert_eq!(acts.dequeued.borrow().as_slice(), &[1031]);
}

fn landed(at: &str) -> merge_group_stall::Receipt {
    merge_group_stall::Receipt {
        at: at.to_owned(),
        dispatch_completed_at: None,
        outcome: "dequeued".to_owned(),
        commented: true,
        comment: None,
        context: Some("product-quality".to_owned()),
        reported: true,
        head: None,
        intent_id: None,
        entry_id: None,
    }
}

#[test]
fn lost_response_reserves_the_next_candidate_after_restart() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let (mut ledger, first_key) = saved_intent();
    let first = ledger
        .doomed_dequeues
        .remove(&first_key)
        .expect("first intent");
    ledger.doomed_dequeues.insert(
        merge_group_stall::receipt_key(REPO, 1000, "2222222222222222222222222222222222222222"),
        first,
    );
    let mut restarted: StewardLedger =
        serde_json::from_value(serde_json::to_value(&ledger).expect("saved ledger"))
            .expect("restarted ledger");
    let acts = Recorder::new(group(1031));
    let report = decide_at(
        &pass,
        1031,
        true,
        &acts,
        &mut restarted,
        "2026-12-06T10:12:00Z",
    )
    .expect("second candidate");
    assert_eq!(
        report.mutation.as_deref(),
        Some("doomed_group_capped:product-quality:ab8626df1042")
    );
    assert!(acts.dequeued.borrow().is_empty());
}

/// (Fable 2-1) A log that ends before the failing step's `##[error]` (a
/// truncated log) locates nothing: the reading fails closed and the entry
/// waits instead of being doomed.
#[test]
fn a_truncated_failing_log_fails_closed() {
    let data = fixture();
    let full = data["failing_job"]["log"].as_str().expect("log");
    let truncated = full
        .lines()
        .take_while(|line| !line.contains("##[error]"))
        .take(20)
        .collect::<Vec<_>>()
        .join("\n");
    let reads = RefCell::new(Vec::new());
    let reader = reader_with_log(&reads, Some(truncated));
    let error = crate::environment_requeue::live_failure_environment(
        &reader,
        REPO,
        &group(1031),
        "product-quality",
        data["failing_job"]["id"].as_u64().expect("id"),
        "failure",
    )
    .expect_err("fails closed");
    assert!(error.contains("could not be located"), "{error}");
    let pass = merge_group_stall::observe(
        &reader,
        &observation(required_nine()),
        PoisonHold::On,
        &BTreeMap::new(),
        at("2026-12-06T05:10:30Z"),
    );
    assert!(pass.doomed(1031).is_none(), "{:?}", pass.entries);
}

/// (Fable 2-2) A cap hit is not an error and does not advertise a dequeue:
/// the row reads `merge_group_failed` (kept queued by the loop) and says it
/// is left to GitHub's ejection. The same for an autonomy clamp.
#[test]
fn a_capped_or_clamped_doomed_row_is_left_to_github_without_an_error() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let mut ledger = StewardLedger::default();
    ledger.doomed_dequeues.insert(
        merge_group_stall::receipt_key(REPO, 1000, "2222222222222222222222222222222222222222"),
        landed("2026-12-06T04:30:00Z"),
    );
    let acts = Recorder::new(group(1031));
    let capped = decide_at(
        &pass,
        1031,
        true,
        &acts,
        &mut ledger,
        "2026-12-06T05:10:30Z",
    )
    .expect("decided");
    assert_eq!(
        capped.mutation.as_deref(),
        Some("doomed_group_capped:product-quality:ab8626df1042")
    );
    assert_eq!(capped.error, None, "a cap is policy, not an error");
    let mut clamped_acts = Recorder::new(group(1031));
    clamped_acts.clamp = Some("host clamp".to_owned());
    let clamped = decide_at(
        &pass,
        1031,
        true,
        &clamped_acts,
        &mut StewardLedger::default(),
        "2026-12-06T05:10:30Z",
    )
    .expect("decided");
    assert!(clamped_acts.dequeued.borrow().is_empty());
    for (decided, word) in [(capped, "capped"), (clamped, "autonomy clamp")] {
        let mut row = queued_row(1031);
        row.mutation.clone_from(&decided.mutation);
        let mut reports = vec![row];
        merge_group_stall::annotate(&pass, &mut reports);
        let blocked = &reports[0].blocked;
        assert_eq!(
            blocked.blocked_on, "merge_group_failed:product-quality",
            "{word}"
        );
        assert_eq!(
            crate::app::merge_steward_cmd::scheduling_loop::state_for(
                &blocked.blocked_on,
                &reports[0].decision,
                false
            ),
            Some(crate::app::merge_steward_cmd::scheduling_loop::LoopState::Queued)
        );
        let next = blocked.next_action.as_ref().expect("next");
        assert!(next.action.contains(word), "{}", next.action);
        assert!(
            next.action.contains("left to GitHub's ejection"),
            "{}",
            next.action
        );
        assert!(
            !next.action.contains("removes this entry"),
            "{}",
            next.action
        );
    }
}

#[test]
fn a_correlated_void_retracts_its_removal_and_preserves_a_later_removal() {
    use crate::app::merge_steward_cmd::defect_fix_removals::{Reading, parse};
    let line = |reason: &str, at: &str| {
        serde_json::json!({
            "at": at, "reason": reason, "note": "n", "host": "shipyard-merge-steward",
            "intent": "intent-1031",
            "targets": [{"repo": REPO, "pr": 1031, "head": "8846c7d0ce04ccec570f68ba61bd3a02e14d7ad1"}]
        })
        .to_string()
    };
    let reading = |lines: &[String]| Reading {
        removals: parse(&lines.join("\n")).0,
        ..Reading::default()
    };
    let head = "8846c7d0ce04ccec570f68ba61bd3a02e14d7ad1";
    let removed = line("defect-fix", "2026-12-06T05:10:30Z");
    let void = line("defect-fix-void", "2026-12-06T05:10:31Z");
    let again = line("defect-fix", "2026-12-06T06:00:00Z");
    assert!(
        reading(std::slice::from_ref(&removed))
            .blocking(REPO, 1031, head)
            .is_some()
    );
    assert!(
        reading(&[removed.clone(), void.clone()])
            .blocking(REPO, 1031, head)
            .is_none()
    );
    assert!(
        reading(&[removed, void, again])
            .blocking(REPO, 1031, head)
            .is_some()
    );
}

#[test]
fn the_cap_ignores_attempts_known_to_have_made_no_dequeue() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    for outcome in ["failed: re-read: HTTP 502", "refused: head moved to 1234"] {
        let mut ledger = StewardLedger::default();
        let mut receipt = landed("2026-12-06T04:30:00Z");
        receipt.outcome = outcome.to_owned();
        ledger.doomed_dequeues.insert(
            merge_group_stall::receipt_key(REPO, 1000, "2222222222222222222222222222222222222222"),
            receipt,
        );
        let acts = Recorder::new(group(1031));
        let report = decide_at(
            &pass,
            1031,
            true,
            &acts,
            &mut ledger,
            "2026-12-06T05:10:30Z",
        )
        .expect("decided");
        assert_eq!(
            report.mutation.as_deref(),
            Some("doomed_group_dequeued:product-quality:ab8626df1042"),
            "{outcome}"
        );
    }
}

/// (Fable 2-5) The act is pinned to the failing result the pass judged: a
/// newer re-run that failed again is a different result and is not acted on.
#[test]
fn a_newer_failing_rerun_is_not_the_judged_result() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let acts = Recorder::new(group(1031));
    acts.results
        .borrow_mut()
        .get_mut(&group(1031))
        .expect("group")
        .push(result(
            145_960_900_000,
            "product-quality",
            ACTIONS,
            true,
            Some("failure"),
        ));
    let mut ledger = StewardLedger::default();
    let report = decide_at(
        &pass,
        1031,
        true,
        &acts,
        &mut ledger,
        "2026-12-06T05:12:00Z",
    )
    .expect("decided");
    assert_eq!(
        report.mutation.as_deref(),
        Some("doomed_group_not_dequeued:product-quality:ab8626df1042")
    );
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|error| error.contains("145960900000")),
        "{:?}",
        report.error
    );
    assert!(acts.dequeued.borrow().is_empty());
}

#[test]
fn replacement_after_guarded_identity_read_is_refused() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let mut acts = Recorder::new(group(1031));
    acts.replace_during_guard = true;
    let report = decide(&pass, 1031, true, &acts).expect("decided");
    assert!(acts.dequeued.borrow().is_empty(), "{report:?}");
    assert!(report.error.unwrap().contains("queue entries changed"));
}

#[test]
fn dequeue_receipt_must_name_the_verified_entry() {
    use crate::app::merge_steward_cmd::unapproved_admission::check_dequeue_response;

    let reply =
        |id| json!({"data":{"dequeuePullRequest":{"mergeQueueEntry":{"id":id}}}}).to_string();
    assert!(check_dequeue_response(&reply("entry-1031"), 1031, Some("entry-1031")).is_ok());
    assert!(check_dequeue_response(&reply("replacement"), 1031, Some("entry-1031")).is_err());
    assert!(check_dequeue_response(&reply("replacement"), 1031, None).is_ok());
}

#[test]
fn malformed_required_producer_on_either_group_prevents_dequeue() {
    for number in [1022, 1031] {
        for app in [json!({"id":"15368"}), Value::Null, json!({"id":0})] {
            let reads = RefCell::new(Vec::new());
            let base = fixture_reader(&reads);
            let sha = group(number);
            let reader = |argv: &[String]| {
                let raw = base(argv)?;
                if !argv[1].contains(&format!("/commits/{sha}/check-runs")) {
                    return Ok(raw);
                }
                let mut payload: Value = serde_json::from_str(&raw).unwrap();
                let conclusion = if number == 1022 { "failure" } else { "success" };
                payload["check_runs"].as_array_mut().unwrap().push(json!({
                    "name":"product-quality", "id":999_999_999_999_u64,
                    "app":app, "status":"completed", "conclusion":conclusion
                }));
                payload["total_count"] = json!(payload["check_runs"].as_array().unwrap().len());
                Ok(payload.to_string())
            };
            let pass = merge_group_stall::observe(
                &reader,
                &observation(required_nine()),
                PoisonHold::On,
                &BTreeMap::new(),
                at("2026-12-06T05:10:30Z"),
            );
            assert!(
                pass.doomed(1031).is_none(),
                "malformed producer on {number}"
            );
            assert!(pass.unread[&number].contains("producer identity"));
        }
    }
}

#[test]
fn mixed_failing_steps_keep_environment_failure_out_of_dequeue() {
    let data = fixture();
    let job = &data["failing_job"];
    let id = job["id"].as_u64().unwrap();
    let mut job_body = job["job"].clone();
    job_body["steps"].as_array_mut().unwrap().push(json!({
        "number":99, "name":"second failure", "conclusion":"failure",
        "started_at":"2026-12-06T05:11:00Z"
    }));
    let log = job["log"].as_str().unwrap().to_owned()
        + "\n2026-12-06T05:11:00.0000000Z ##[group]Run npm install\n\
           2026-12-06T05:11:00.0000000Z ##[endgroup]\n\
           2026-12-06T05:11:01.0000000Z ##[error]curl: (6) Could not resolve host: registry.npmjs.org\n";
    let reads = RefCell::new(Vec::new());
    let base = reader_with_log(&reads, Some(log));
    let reader = |argv: &[String]| {
        if argv[1].ends_with(&format!("/actions/jobs/{id}")) {
            Ok(job_body.to_string())
        } else {
            base(argv)
        }
    };
    let pass = merge_group_stall::observe(
        &reader,
        &observation(required_nine()),
        PoisonHold::On,
        &BTreeMap::new(),
        at("2026-12-06T05:12:00Z"),
    );
    assert!(pass.doomed(1031).is_none(), "{:?}", pass.entries[&1031]);
    assert!(
        matches!(&pass.entries[&1031].verdict, Verdict::Failed { waits_on: Some(why), .. }
        if why.contains("environment failure") && why.contains("second failure")),
        "{:?}",
        pass.entries[&1031]
    );
}

#[test]
fn predispatch_refusal_does_not_reserve_context_after_entry_leaves() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let mut acts = Recorder::new(group(1031));
    acts.replace_during_guard = true;
    let mut ledger = StewardLedger::default();
    let first = decide_at(
        &pass,
        1031,
        true,
        &acts,
        &mut ledger,
        "2026-12-06T05:10:30Z",
    )
    .unwrap();
    assert!(first.error.is_some());
    let mut restarted: StewardLedger =
        serde_json::from_value(acts.saves.borrow().last().unwrap().clone()).unwrap();
    let live = intent_queue(None, &[]);
    merge_group_stall::settle_intents(
        &mut restarted,
        &observation(required_nine()),
        &|_| Ok(live.clone()),
        &Reading::default(),
        &|_, _, _| panic!("no provisional removal"),
        at("2026-12-06T05:12:00Z"),
    );
    let mut later = pass.clone();
    let mut entry = later.entries.remove(&1031).unwrap();
    entry.pr = 1037;
    entry.pr_head = pr(1037).fact.head_sha;
    entry.group_sha = group(1037);
    later.entries.insert(1037, entry);
    let report = decide_at(
        &later,
        1037,
        false,
        &Recorder::new(group(1037)),
        &mut restarted,
        "2026-12-06T05:12:30Z",
    )
    .unwrap();
    assert!(
        report
            .mutation
            .unwrap()
            .starts_with("would_dequeue_doomed_group:")
    );
}

#[test]
fn restart_during_comment_retries_from_confirmed_receipt() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let mut acts = Recorder::new(group(1031));
    acts.crash_during_comment = true;
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        decide(&pass, 1031, true, &acts)
    }));
    assert!(crashed.is_err());
    let mut restarted: StewardLedger =
        serde_json::from_value(acts.saves.borrow().last().unwrap().clone()).unwrap();
    let key = merge_group_stall::receipt_key(REPO, 1031, &group(1031));
    assert_eq!(restarted.doomed_dequeues[&key].outcome, "dequeued");
    acts.crash_during_comment = false;
    for _ in 0..2 {
        merge_group_stall::retry_comments(&mut restarted, REPO, &|pr, body| acts.comment(pr, body));
    }
    assert_eq!(acts.comments.borrow().len(), 1);
    let report = decide_at(
        &pass,
        1031,
        true,
        &acts,
        &mut restarted,
        "2026-12-06T05:12:00Z",
    )
    .unwrap();
    assert!(
        report
            .mutation
            .unwrap()
            .starts_with("doomed_group_not_dequeued:")
    );
    assert_eq!(*acts.dequeued.borrow(), vec![1031]);
}

#[test]
fn waiting_required_context_does_not_hide_independent_failure() {
    let reads = RefCell::new(Vec::new());
    let base = fixture_reader(&reads);
    let (own, ahead) = (group(1031), group(1022));
    let reader = |argv: &[String]| {
        if argv[1].contains("/statuses") && (argv[1].contains(&own) || argv[1].contains(&ahead)) {
            let state = if argv[1].contains(&own) {
                "failure"
            } else {
                "success"
            };
            return Ok(json!([{"context":"required-status", "state":state, "id":7}]).to_string());
        }
        base(argv)
    };
    let mut required = product_quality();
    required.insert(
        0,
        RequiredCheck {
            context: "required-status".to_owned(),
            app_id: None,
        },
    );
    let pass = merge_group_stall::observe(
        &reader,
        &observation(required),
        PoisonHold::On,
        &BTreeMap::new(),
        at("2026-12-06T05:10:30Z"),
    );
    assert_eq!(
        pass.doomed(1031).map(|(_, failed)| failed.context.as_str()),
        Some("product-quality")
    );
}

#[test]
fn on_mode_annotation_uses_confirmed_or_report_only_outcome() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    for (apply, expected) in [
        (true, "removed this entry"),
        (false, "reported a doomed entry"),
    ] {
        let acts = Recorder::new(group(1031));
        let report = decide(&pass, 1031, apply, &acts).unwrap();
        let mut reports = [report];
        merge_group_stall::annotate(&pass, &mut reports);
        let action = &reports[0].blocked.next_action.as_ref().unwrap().action;
        assert!(action.contains(expected), "{action}");
    }
}

#[test]
fn changed_conclusion_on_the_same_check_id_refuses_dispatch() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let acts = Recorder::new(group(1031));
    {
        let mut results = acts.results.borrow_mut();
        let row = results
            .get_mut(&group(1031))
            .unwrap()
            .iter_mut()
            .find(|row| row.name == "product-quality")
            .unwrap();
        row.conclusion = Some("timed_out".to_owned());
    }
    let report = decide(&pass, 1031, true, &acts).unwrap();
    assert!(acts.dequeued.borrow().is_empty(), "{report:?}");
    assert!(report.error.unwrap().contains("timed_out"));
}

#[test]
fn operator_docs_describe_exact_entry_survival_and_reservation() {
    for guide in [
        include_str!("../../../../docs/automated-draining.md"),
        include_str!("../../../../skills/shipyard/SKILL.md"),
    ] {
        assert!(guide.contains("`settle_intents`"));
        assert!(guide.contains("`append_void_intent`"));
        assert!(!guide.contains("void_after_failed_dequeue"));
        assert!(!guide.contains("a failed dequeue is retried next pass"));
    }
}

#[cfg(unix)]
#[test]
fn guarded_result_read_bypasses_admission_cache() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let gh = dir.path().join("gh");
    std::fs::write(&gh, r#"#!/bin/sh
case "$2" in
  */check-runs*) printf '%s' '{"total_count":1,"check_runs":[{"name":"product-quality","id":12,"status":"completed","conclusion":"success","app":{"id":15368}}]}' ;;
  */statuses*) printf '%s' '[]' ;;
  *) exit 91 ;;
esac
"#).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
    let sha = group(1031);
    let cache =
        crate::cloud::ReadCache::new(dir.path().join("cache"), Duration::from_mins(3)).unwrap();
    let args = vec![
        "api".to_owned(),
        format!("repos/{REPO}/commits/{sha}/check-runs?per_page=100&page=1"),
    ];
    let cached = r#"{"total_count":1,"check_runs":[{"name":"product-quality","id":11,"status":"completed","conclusion":"failure","app":{"id":15368}}]}"#;
    cache.put(&args, cached);
    assert_eq!(cache.get(&args).as_deref(), Some(cached));
    let actions = GitHubActions::hermetic_for_tests(dir.path(), gh).with_read_cache(Some(cache));
    let results =
        merge_group_stall::read_live_results(&actions, &observation(product_quality()), &sha)
            .unwrap();
    assert_eq!(results[0].conclusion.as_deref(), Some("success"));
}

#[cfg(unix)]
fn wire_recorder(body: &str, expired: bool) -> Recorder {
    let dir = tempfile::tempdir().unwrap();
    let gh = dir.path().join("gh");
    crate::test_support::write_executable_script(
        &gh,
        &format!(
            "#!/bin/sh\nset -eu\ncase \"$*\" in *dequeuePullRequest*) ;; *) exit 91;; esac\nprintf 'dispatch\\n' >> '{}'\n{body}\n",
            dir.path().join("calls").display()
        ),
    );
    let actions = GitHubActions::hermetic_for_tests(dir.path(), gh);
    let actions = if expired {
        actions.with_absolute_deadline(std::time::Instant::now())
    } else {
        actions
    };
    let mut acts = Recorder::new(group(1031));
    acts.wire = Some((dir, actions));
    acts
}

#[cfg(unix)]
#[test]
fn lost_ack_after_slow_preparation_preserves_the_dispatch_window_on_restart() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let mut acts = wire_recorder("echo lost acknowledgement >&2; exit 1", false);
    let dir = &acts.wire.as_ref().unwrap().0;
    let ledger_path = dir.path().join("ledger.json");
    let calls = dir.path().join("calls");
    acts.ledger_override = Some(ledger_path.clone());
    let prepared = Utc::now() - chrono::Duration::minutes(2);
    let report = decide_at(
        &pass,
        1031,
        true,
        &acts,
        &mut StewardLedger::default(),
        &prepared.to_rfc3339(),
    )
    .unwrap();
    assert!(report.error.unwrap().contains("lost acknowledgement"));
    assert_eq!(fs::read_to_string(&calls).unwrap(), "dispatch\n");

    let mut restarted = super::super::load_ledger(&ledger_path).unwrap();
    let key = merge_group_stall::receipt_key(REPO, 1031, &group(1031));
    let completed = at(restarted.doomed_dequeues[&key]
        .dispatch_completed_at
        .as_deref()
        .unwrap());
    assert!(completed - prepared >= chrono::Duration::seconds(30));
    let live = intent_queue(Some(&group(1031)), &[]);
    let observation = observation(required_nine());
    let early = completed + chrono::Duration::seconds(1);
    let lines = merge_group_stall::settle_intents(
        &mut restarted,
        &observation,
        &|_| Ok(live.clone()),
        &Reading::default(),
        &|_, _, _| panic!("prepare time cannot release the dispatch fence"),
        early,
    );
    assert!(lines[0].contains("intent pending"), "{lines:?}");
    let retry = decide_at(
        &pass,
        1031,
        true,
        &acts,
        &mut restarted,
        &early.to_rfc3339(),
    )
    .unwrap();
    assert!(
        retry
            .error
            .unwrap()
            .contains("awaits timeline reconciliation")
    );
    assert_eq!(fs::read_to_string(&calls).unwrap(), "dispatch\n");

    let lines = merge_group_stall::settle_intents(
        &mut restarted,
        &observation,
        &|_| Ok(live.clone()),
        &Reading::default(),
        &|number, head, intent| {
            assert_eq!(number, 1031);
            assert_eq!(head, pr(1031).fact.head_sha);
            acts.void_removal(&pr(1031), intent)
        },
        completed + chrono::Duration::seconds(30),
    );
    assert!(lines[0].contains("provisional removal voided"), "{lines:?}");
    assert_eq!(fs::read_to_string(&calls).unwrap(), "dispatch\n");
}

#[test]
fn unknown_dispatch_completion_time_keeps_the_intent() {
    let queue = observation(required_nine());
    let live = intent_queue(Some(&group(1031)), &[]);
    for completed in [
        None,
        Some("unreadable"),
        Some("2026-12-06T05:10:29Z"),
        Some("2026-12-06T05:12:01Z"),
    ] {
        let (mut ledger, key) = saved_intent();
        ledger
            .doomed_dequeues
            .get_mut(&key)
            .unwrap()
            .dispatch_completed_at = completed.map(str::to_owned);
        let mut restarted: StewardLedger =
            serde_json::from_value(serde_json::to_value(&ledger).unwrap()).unwrap();
        let lines = merge_group_stall::settle_intents(
            &mut restarted,
            &queue,
            &|_| Ok(live.clone()),
            &Reading::default(),
            &|_, _, _| panic!("unknown dispatch time cannot release the fence"),
            at("2026-12-06T05:12:00Z"),
        );
        assert!(
            lines[0].contains("dispatch completion time is unknown"),
            "{lines:?}"
        );
        assert_eq!(restarted.doomed_dequeues[&key].outcome, "intent");
    }
}

#[cfg(unix)]
#[test]
fn mismatched_dequeue_stays_unconfirmed_in_admission_and_annotation_after_restart() {
    use super::super::{defect_fix_removals, next_action::Actor, pr_mutations};

    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let acts = wire_recorder(
        r#"printf '%s' '{"data":{"dequeuePullRequest":{"mergeQueueEntry":{"id":"replacement-entry"}}}}'"#,
        false,
    );
    let report = decide(&pass, 1031, true, &acts).unwrap();
    assert!(report.error.unwrap().contains("replacement-entry"));
    assert!(acts.comments.borrow().is_empty());

    let (dir, actions) = acts.wire.as_ref().unwrap();
    let mut restarted: StewardLedger =
        serde_json::from_value(acts.saves.borrow().last().unwrap().clone()).unwrap();
    let observation = observation(required_nine());
    let now = at("2026-12-06T05:12:00Z");
    let lines = merge_group_stall::settle_intents(
        &mut restarted,
        &observation,
        &|_| Ok(intent_queue(None, &[matching_removal()])),
        &Reading::default(),
        &|_, _, _| panic!("the ambiguous removal must stay fenced"),
        now,
    );
    assert!(lines[0].contains("intent pending"));
    let repeated = decide_at(
        &pass,
        1031,
        true,
        &acts,
        &mut restarted,
        "2026-12-06T05:12:00Z",
    )
    .unwrap();
    assert!(repeated.error.unwrap().contains("timeline reconciliation"));
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "dispatch\n"
    );

    let reading = defect_fix_removals::read(
        &dir.path().join("removals.jsonl"),
        &mut defect_fix_removals::Cache::default(),
        now,
    );
    let pr = pr(1031);
    assert!(reading.blocking(REPO, 1031, &pr.fact.head_sha).is_some());
    let control = mutation_control(dir, "studio", "studio");
    let ledger_path = dir.path().join("ledger.json");
    let mut context = mutation_apply_context(actions, &observation, &ledger_path, &control);
    context.defect_fix = Some(&reading);
    let (mutation, error) = pr_mutations::mutate_pr_with_recovery(
        &context,
        &pr,
        &queue_policy(),
        &StewardDecision::ArmMergeQueue,
        &mut restarted,
        false,
    );
    assert!(error.is_none());
    let mut row = queued_row(1031);
    row.decision = StewardDecision::ArmMergeQueue;
    row.mutation = mutation;
    merge_group_stall::annotate_defect_fix(
        &reading,
        REPO,
        &restarted,
        std::slice::from_mut(&mut row),
    );
    assert_eq!(row.blocked.blocked_on, "defect_fix_removal_pending");
    assert_eq!(row.blocked.next_action.unwrap().actor, Actor::Steward);
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "dispatch\n"
    );
}

#[test]
fn replacement_with_the_same_head_and_group_cannot_inherit_a_saved_confirmation() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let original = Recorder::new(group(1031));
    let first = decide(&pass, 1031, true, &original).unwrap();
    assert!(
        first
            .mutation
            .unwrap()
            .starts_with("doomed_group_dequeued:")
    );
    let mut restarted: StewardLedger =
        serde_json::from_value(original.saves.borrow().last().unwrap().clone()).unwrap();
    let mut replacement = Recorder::new(group(1031));
    replacement.entry_id = "replacement-entry";
    let row = decide_at(
        &pass,
        1031,
        true,
        &replacement,
        &mut restarted,
        "2026-12-06T05:12:00Z",
    )
    .unwrap();
    let mut rows = [row];
    merge_group_stall::annotate(&pass, &mut rows);
    assert_eq!(rows[0].blocked.blocked_on, "queued");
    assert!(
        rows[0]
            .blocked
            .blocked_detail
            .as_deref()
            .unwrap()
            .contains("does not identify the current queue entry")
    );
    assert!(replacement.dequeued.borrow().is_empty());
    assert_eq!(
        replacement.queued.borrow().as_deref(),
        Some(group(1031).as_str())
    );
}

#[cfg(unix)]
#[test]
fn deadline_before_spawn_voids_removal_and_releases_context_after_restart() {
    use super::super::defect_fix_removals;

    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let acts = wire_recorder("exit 99", true);
    let report = decide(&pass, 1031, true, &acts).unwrap();
    assert!(report.error.unwrap().contains("absolute deadline"));
    let (dir, _) = acts.wire.as_ref().unwrap();
    assert!(!dir.path().join("calls").exists());
    let mut restarted: StewardLedger =
        serde_json::from_value(acts.saves.borrow().last().unwrap().clone()).unwrap();
    let observation = observation(required_nine());
    let now = at("2026-12-06T05:12:00Z");
    let lines = merge_group_stall::settle_intents(
        &mut restarted,
        &observation,
        &|_| Ok(intent_queue(None, &[])),
        &Reading::default(),
        &|_, _, _| panic!("the saved refusal has no remaining provisional removal"),
        now,
    );
    assert!(lines.is_empty(), "{lines:?}");
    let reading = defect_fix_removals::read(
        &dir.path().join("removals.jsonl"),
        &mut defect_fix_removals::Cache::default(),
        now,
    );
    assert_eq!(reading.removals.len(), 2);
    assert!(
        reading
            .blocking(REPO, 1031, &pr(1031).fact.head_sha)
            .is_none()
    );
    let mut later = pass.clone();
    let mut candidate = later.entries.remove(&1031).unwrap();
    candidate.pr = 1037;
    candidate.pr_head = pr(1037).fact.head_sha;
    candidate.group_sha = group(1037);
    later.entries.insert(1037, candidate);
    let row = decide_at(
        &later,
        1037,
        false,
        &Recorder::new(group(1037)),
        &mut restarted,
        "2026-12-06T05:12:00Z",
    )
    .unwrap();
    assert!(
        row.mutation
            .unwrap()
            .starts_with("would_dequeue_doomed_group:")
    );
}

#[test]
fn changes_to_guarded_required_binding_or_grouping_refuse_dispatch() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    for (grouping, required, expected) in [
        ("ALLGREEN", Vec::new(), "binding changed"),
        (
            "ALLGREEN",
            vec![RequiredCheck {
                context: "product-quality".to_owned(),
                app_id: Some(ACTIONS + 1),
            }],
            "binding changed",
        ),
        ("HEADGREEN", product_quality(), "expected ALLGREEN"),
    ] {
        let mut acts = Recorder::new(group(1031));
        acts.policy = (Some(grouping.to_owned()), required);
        let report = decide(&pass, 1031, true, &acts).unwrap();
        assert!(
            report
                .error
                .as_deref()
                .is_some_and(|error| error.contains(expected)),
            "{report:?}"
        );
        assert!(acts.dequeued.borrow().is_empty());
    }
    let acts = Recorder::new(group(1031));
    let report = decide(&pass, 1031, true, &acts).unwrap();
    assert!(
        report
            .mutation
            .unwrap()
            .starts_with("doomed_group_dequeued:")
    );
    assert_eq!(*acts.dequeued.borrow(), [1031]);
}

#[test]
fn a_reserved_context_does_not_hide_another_doomed_context_on_the_same_entry() {
    const SECOND_JOB_OFFSET: u64 = 1_000_000_000_000;
    let reads = RefCell::new(Vec::new());
    let base = fixture_reader(&reads);
    let job = fixture()["failing_job"]["id"].as_u64().unwrap();
    let second_job_path = format!("actions/jobs/{}", job + SECOND_JOB_OFFSET);
    let reader = |argv: &[String]| {
        if argv.iter().any(|arg| arg.contains(&second_job_path)) {
            let original: Vec<_> = argv
                .iter()
                .map(|arg| arg.replace(&second_job_path, &format!("actions/jobs/{job}")))
                .collect();
            return base(&original);
        }
        let raw = base(argv)?;
        if !argv[1].contains("/check-runs") {
            return Ok(raw);
        }
        let mut value: Value = serde_json::from_str(&raw).unwrap();
        let runs = value["check_runs"].as_array_mut().unwrap();
        if let Some(mut second) = runs
            .iter()
            .find(|run| run["name"] == "product-quality")
            .cloned()
        {
            second["name"] = json!("second-required");
            second["id"] = json!(second["id"].as_u64().unwrap() + SECOND_JOB_OFFSET);
            runs.push(second);
            value["total_count"] = json!(runs.len());
        }
        Ok(value.to_string())
    };
    let mut rules = product_quality();
    rules.push(RequiredCheck {
        context: "second-required".to_owned(),
        app_id: Some(ACTIONS),
    });
    let now = at("2026-12-06T05:12:00Z");
    let pass = merge_group_stall::observe(
        &reader,
        &observation(rules.clone()),
        PoisonHold::On,
        &BTreeMap::new(),
        now,
    );
    assert_eq!(pass.doomed(1031).unwrap().1.context, "product-quality");
    let mut acts = Recorder::new(group(1031));
    acts.policy.1 = rules;
    for (sha, results) in acts.results.get_mut() {
        *results = merge_group_stall::read_results(&reader, REPO, sha, &acts.policy.1).unwrap();
    }
    let (mut ledger, key) = saved_intent();
    let reservation = ledger.doomed_dequeues.remove(&key).unwrap();
    let earlier = merge_group_stall::receipt_key(REPO, 1000, &"2".repeat(40));
    ledger
        .doomed_dequeues
        .insert(earlier.clone(), reservation.clone());
    let row = decide_at(
        &pass,
        1031,
        true,
        &acts,
        &mut ledger,
        "2026-12-06T05:12:00Z",
    )
    .unwrap();
    assert_eq!(
        row.mutation.as_deref(),
        Some("doomed_group_dequeued:second-required:ab8626df1042")
    );
    assert_eq!(ledger.doomed_dequeues[&earlier], reservation);
    let mut rows = [row];
    merge_group_stall::annotate(&pass, &mut rows);
    assert!(
        rows[0]
            .blocked
            .next_action
            .as_ref()
            .unwrap()
            .action
            .contains("`second-required`")
    );
    assert_eq!(*acts.dequeued.borrow(), [1031]);
}

#[cfg(unix)]
#[test]
fn guarded_policy_read_bypasses_the_census_pass_cache() {
    let dir = tempfile::tempdir().unwrap();
    let gh = dir.path().join("gh");
    crate::test_support::write_executable_script(
        &gh,
        r#"#!/bin/sh
case "$2" in
  */rules/branches/main) printf '%s' '[[{"type":"merge_queue","parameters":{"grouping_strategy":"HEADGREEN"}}]]' ;;
  */protection/required_status_checks) printf '%s' '{"checks":[{"context":"product-quality","app_id":15369}]}' ;;
  *) exit 91 ;;
esac
"#,
    );
    let pass = std::sync::Arc::new(crate::gh_pass::GhPass::caching());
    pass.remember(
        &[
            "api".to_owned(),
            format!("repos/{REPO}/rules/branches/main"),
            "--paginate".to_owned(),
            "--slurp".to_owned(),
        ],
        r#"[[{"type":"merge_queue","parameters":{"grouping_strategy":"ALLGREEN"}}]]"#,
    );
    pass.remember(
        &[
            "api".to_owned(),
            format!("repos/{REPO}/branches/main/protection/required_status_checks"),
        ],
        r#"{"checks":[{"context":"product-quality","app_id":15368}]}"#,
    );
    let actions = GitHubActions::hermetic_for_tests(dir.path(), gh).with_pass(pass);
    let observation = observation(product_quality());
    let control = mutation_control(&dir, "studio", "studio");
    let ledger_path = dir.path().join("ledger.json");
    let context = mutation_apply_context(&actions, &observation, &ledger_path, &control);

    assert_eq!(
        super::super::observation::required_checks(&actions, REPO, &observation.base).unwrap(),
        product_quality(),
    );
    let acts = merge_group_stall::GitHubActs { context: &context };
    let (grouping, required) = acts.read_dequeue_policy().unwrap();
    assert_eq!(grouping.as_deref(), Some("HEADGREEN"));
    assert_eq!(required[0].app_id, Some(ACTIONS + 1));
}

#[cfg(unix)]
#[test]
fn missing_gh_executable_refuses_before_dispatch_with_or_without_deadline() {
    use super::super::defect_fix_removals;

    let (pass, _) = replay(required_nine(), PoisonHold::On);
    for bounded in [false, true] {
        let mut acts = wire_recorder("exit 99", false);
        let (dir, actions) = acts.wire.as_mut().unwrap();
        fs::remove_file(dir.path().join("gh")).unwrap();
        if bounded {
            *actions = actions.clone().with_absolute_deadline(
                std::time::Instant::now() + std::time::Duration::from_secs(30),
            );
        }
        let report = decide(&pass, 1031, true, &acts).unwrap();
        assert!(report.error.unwrap().contains("failed to run gh"));
        let (dir, _) = acts.wire.as_ref().unwrap();
        assert!(!dir.path().join("calls").exists());
        let restarted: StewardLedger =
            serde_json::from_value(acts.saves.borrow().last().unwrap().clone()).unwrap();
        assert_eq!(
            restarted.doomed_dequeues.values().next().unwrap().outcome,
            "failed: dequeue refused before dispatch",
            "bounded={bounded}"
        );
        let (records, skipped) = defect_fix_removals::parse(
            &fs::read_to_string(dir.path().join("removals.jsonl")).unwrap(),
        );
        assert_eq!(skipped, 0);
        assert_eq!(records.len(), 2);
        assert!(!records[0].void && records[1].void);
        assert_eq!(records[0].intent, records[1].intent);
    }
}

#[test]
fn restart_releases_only_the_durable_void_correlation_after_independent_removal() {
    use super::super::defect_fix_removals;

    let (ledger, key) = saved_intent();
    let observed = observation(required_nine());
    let head = pr(1031).fact.head_sha;
    let now = at("2026-12-06T05:12:00Z");
    let record = |repo: &str, pr: u64, head: &str, intent: &str| {
        json!({
            "reason": "defect-fix-void", "at": now.to_rfc3339(), "intent": intent,
            "targets": [{"repo": repo, "pr": pr, "head": head}]
        })
        .to_string()
    };
    for (void, matches) in [
        (record(REPO, 1031, &head, "intent-1031"), true),
        (record("another/repo", 1031, &head, "intent-1031"), false),
        (record(REPO, 1037, &head, "intent-1031"), false),
        (record(REPO, 1031, &"c".repeat(40), "intent-1031"), false),
        (record(REPO, 1031, &head, "another-intent"), false),
    ] {
        let (removals, skipped) = defect_fix_removals::parse(&void);
        assert_eq!(skipped, 0);
        let reading = Reading {
            removals,
            ..Reading::default()
        };
        let mut restarted: StewardLedger =
            serde_json::from_value(serde_json::to_value(&ledger).unwrap()).unwrap();
        let reads = std::cell::Cell::new(0);
        merge_group_stall::settle_intents(
            &mut restarted,
            &observed,
            &|_| {
                reads.set(reads.get() + 1);
                Ok(intent_queue(None, &[matching_removal()]))
            },
            &reading,
            &|_, _, _| panic!("restart must reuse the durable void or hold the intent"),
            now,
        );
        assert_eq!(
            restarted.doomed_dequeues[&key].outcome,
            if matches {
                "failed: correlated removal voided"
            } else {
                "intent"
            },
            "{void}"
        );
        assert_eq!(reads.get(), usize::from(!matches), "{void}");
    }
}

#[test]
fn a_rebuilt_group_cannot_dispatch_another_context_for_the_same_pending_entry() {
    let (mut pass, _) = replay(required_nine(), PoisonHold::On);
    let original_group = group(1031);
    let rebuilt_group = "d".repeat(40);
    pass.entries
        .get_mut(&1031)
        .unwrap()
        .group_sha
        .clone_from(&rebuilt_group);
    let mut acts = Recorder::new(rebuilt_group);
    let results = acts.results.get_mut();
    let group_results = results.remove(&original_group).unwrap();
    results.insert(acts.group.clone(), group_results);

    let (mut ledger, key) = saved_intent();
    let receipt = ledger.doomed_dequeues.get_mut(&key).unwrap();
    receipt.context = Some("another-required-context".to_owned());
    let saved = receipt.clone();
    let mut restarted: StewardLedger =
        serde_json::from_value(serde_json::to_value(&ledger).unwrap()).unwrap();
    let mut timeline = intent_queue(Some(&acts.group), &[]);
    timeline["data"]["repository"]["pullRequest"]["timelineItems"]["pageInfo"]["hasPreviousPage"] =
        json!(true);
    merge_group_stall::settle_intents(
        &mut restarted,
        &observation(required_nine()),
        &|_| Ok(timeline.clone()),
        &Reading::default(),
        &|_, _, _| panic!("truncated evidence cannot void the earlier intent"),
        at("2026-12-06T05:12:00Z"),
    );

    let row = decide_at(
        &pass,
        1031,
        true,
        &acts,
        &mut restarted,
        "2026-12-06T05:12:01Z",
    )
    .unwrap();
    assert!(acts.dequeued.borrow().is_empty(), "{row:?}");
    assert!(
        row.error
            .unwrap()
            .contains("awaits timeline reconciliation for this pull request")
    );
    assert_eq!(restarted.doomed_dequeues[&key], saved);
}

const ABSENT_CONTEXT: &str = "independent-required";
const ABSENT_WORKFLOW_FILE: &str = "missing-workflow.yml";

#[derive(Clone, Copy)]
enum AbsentGroupChange {
    Unchanged,
    PassingCheck,
    ActiveRun,
    ActivePush,
    RecoveredInAllEvents,
    NewSuccessfulRunInAllEvents,
    MissingEventInAllEvents,
    MissingPathInAllEvents,
    MissingIdentityInAllEvents,
    UnreadableAllEvents,
    NewAttempt,
    UnreadableAttempt,
    UnreadableRuns,
    DependentProducer,
}

fn absent_group_all_events(
    group: &str,
    absent_suite: u64,
    absent_workflow: Option<u64>,
    change: AbsentGroupChange,
) -> Value {
    if matches!(change, AbsentGroupChange::UnreadableAllEvents) {
        return json!({"total_count":1,"workflow_runs":[]});
    }
    let status = if matches!(change, AbsentGroupChange::ActivePush) {
        "waiting"
    } else {
        "completed"
    };
    let recovered = matches!(change, AbsentGroupChange::RecoveredInAllEvents);
    let mut failed = json!({
        "id": 1400, "name": "Missing workflow", "head_sha": group, "event": "merge_group",
        "path": format!(".github/workflows/{ABSENT_WORKFLOW_FILE}"),
        "status": "completed", "run_attempt": if recovered { 2 } else { 1 },
        "check_suite_id": absent_suite, "workflow_id": absent_workflow,
        "conclusion": if recovered { "success" } else { "failure" }
    });
    let mut runs = vec![
        failed.clone(),
        json!({"id": 1600, "head_sha": group, "event": "push", "status": status}),
        json!({"id": 1700, "head_sha": "e".repeat(40), "event": "push", "status": "queued"}),
    ];
    if matches!(
        change,
        AbsentGroupChange::NewSuccessfulRunInAllEvents
            | AbsentGroupChange::MissingEventInAllEvents
            | AbsentGroupChange::MissingPathInAllEvents
            | AbsentGroupChange::MissingIdentityInAllEvents
    ) {
        failed["id"] = json!(1500);
        failed["check_suite_id"] = json!(601);
        failed["conclusion"] = json!("success");
        let fields = failed.as_object_mut().unwrap();
        match change {
            AbsentGroupChange::MissingEventInAllEvents => {
                fields.remove("event");
            }
            AbsentGroupChange::MissingPathInAllEvents => {
                fields.remove("path");
            }
            AbsentGroupChange::MissingIdentityInAllEvents => {
                fields.remove("path");
                fields.remove("workflow_id");
            }
            _ => {}
        }
        runs.push(failed);
    }
    json!({"total_count": runs.len(), "workflow_runs": runs})
}

fn absent_group_reader(
    absent_suite: u64,
    absent_workflow: Option<u64>,
    change: AbsentGroupChange,
    reads: &RefCell<Vec<String>>,
) -> impl Fn(&[String]) -> Result<String, String> + '_ {
    let fixture = fixture_reader(reads);
    let group = group(1031);
    move |argv: &[String]| {
        if argv[1].contains("actions/runs?head_sha=") && argv[1].contains(&group) {
            if !argv[1].contains("&event=") {
                return Ok(
                    absent_group_all_events(&group, absent_suite, absent_workflow, change)
                        .to_string(),
                );
            }
            if matches!(change, AbsentGroupChange::UnreadableRuns) {
                return Err("workflow listing unavailable".to_owned());
            }
            let mut runs = vec![json!({
                "id": 1400, "name": "Missing workflow", "head_sha": group, "event": "merge_group",
                "path": format!(".github/workflows/{ABSENT_WORKFLOW_FILE}"), "run_attempt": 1,
                "check_suite_id": absent_suite, "workflow_id": absent_workflow,
                "status": "completed", "conclusion": "failure"
            })];
            match change {
                AbsentGroupChange::ActiveRun => {
                    runs[0]["status"] = json!("in_progress");
                    runs[0]["conclusion"] = Value::Null;
                }
                AbsentGroupChange::NewAttempt => runs[0]["run_attempt"] = json!(2),
                AbsentGroupChange::UnreadableAttempt => runs[0]["run_attempt"] = Value::Null,
                _ => {}
            }
            if absent_suite != 500 {
                let quality_workflow = if matches!(change, AbsentGroupChange::DependentProducer) {
                    41
                } else {
                    40
                };
                runs.push(json!({
                    "id": 1300, "name": "Quality", "head_sha": group, "event": "merge_group",
                    "check_suite_id": 500, "workflow_id": quality_workflow,
                    "status": "completed", "conclusion": "failure"
                }));
            }
            return Ok(json!({"total_count": runs.len(), "workflow_runs": runs}).to_string());
        }
        let raw = fixture(argv)?;
        if argv[1].contains(&group) && argv[1].contains("/check-runs") {
            let mut value: Value = serde_json::from_str(&raw).unwrap();
            for row in value["check_runs"].as_array_mut().unwrap() {
                row["status"] = json!("completed");
                row["check_suite"]["id"] = json!(500);
            }
            if matches!(change, AbsentGroupChange::PassingCheck) {
                let checks = value["check_runs"].as_array_mut().unwrap();
                checks.push(json!({
                    "id": 1520, "name": ABSENT_CONTEXT, "app": {"id": ACTIONS},
                    "status": "completed", "conclusion": "success",
                    "check_suite": {"id": absent_suite}
                }));
                value["total_count"] = json!(checks.len());
            }
            return Ok(value.to_string());
        }
        Ok(raw)
    }
}

fn reported_and_absent_pass(
    absent_suite: u64,
    absent_workflow: Option<u64>,
) -> (StallPass, Vec<RequiredCheck>) {
    let reads = RefCell::new(Vec::new());
    let read = absent_group_reader(
        absent_suite,
        absent_workflow,
        AbsentGroupChange::Unchanged,
        &reads,
    );
    let producers = BTreeMap::from([(ABSENT_CONTEXT.to_owned(), ABSENT_WORKFLOW_FILE.to_owned())]);
    let mut rules = product_quality();
    rules.push(RequiredCheck {
        context: ABSENT_CONTEXT.to_owned(),
        app_id: Some(ACTIONS),
    });
    let mut observed = observation(rules.clone());
    let group = group(1031);
    observed.runs.retain(|run| run.head_sha != group);
    let pass = merge_group_stall::observe(
        &read,
        &observed,
        PoisonHold::On,
        &producers,
        at("2026-12-06T05:12:00Z"),
    );
    assert_eq!(pass.doomed(1031).unwrap().1.context, "product-quality");
    (pass, rules)
}

fn reserve_reported_context() -> StewardLedger {
    let (mut ledger, key) = saved_intent();
    let reserved = ledger.doomed_dequeues.remove(&key).unwrap();
    ledger.doomed_dequeues.insert(
        merge_group_stall::receipt_key(REPO, 1000, &"2".repeat(40)),
        reserved,
    );
    ledger
}

#[test]
fn capped_reported_context_leaves_the_independent_missing_producer_eligible() {
    let (pass, rules) = reported_and_absent_pass(501, Some(41));
    let mut acts = Recorder::new(group(1031));
    acts.policy.1 = rules;

    let first = decide(&pass, 1031, false, &acts).unwrap();
    assert!(
        first
            .mutation
            .unwrap()
            .starts_with("would_dequeue_doomed_group:product-quality:")
    );

    let mut ledger = reserve_reported_context();
    let row = decide_at(
        &pass,
        1031,
        true,
        &acts,
        &mut ledger,
        "2026-12-06T05:12:00Z",
    )
    .unwrap();
    assert_eq!(
        row.mutation.as_deref(),
        Some("doomed_group_dequeued:independent-required:ab8626df1042")
    );
    assert!(acts.policy_read.get());
    assert!(acts.group_read.get());
    assert_eq!(*acts.dequeued.borrow(), [1031]);
    assert!(acts.reasons.borrow()[0].contains("producing run failed"));
    let receipt =
        &ledger.doomed_dequeues[&merge_group_stall::receipt_key(REPO, 1031, &group(1031))];
    assert_eq!(receipt.context.as_deref(), Some(ABSENT_CONTEXT));
    assert!(!receipt.reported);
    let mut rows = [row];
    merge_group_stall::annotate(&pass, &mut rows);
    assert!(
        rows[0]
            .blocked
            .next_action
            .as_ref()
            .unwrap()
            .action
            .contains(ABSENT_CONTEXT)
    );
}

#[test]
fn absent_context_fallback_refuses_guarded_required_inventory_drift() {
    let (pass, rules) = reported_and_absent_pass(501, Some(41));
    let mut acts = Recorder::new(group(1031));
    acts.policy.1 = rules.clone();
    acts.policy.1.reverse();
    acts.policy.1.push(rules[0].clone());
    let attempt = |acts: &Recorder| {
        decide_at(
            &pass,
            1031,
            true,
            acts,
            &mut reserve_reported_context(),
            "2026-12-06T05:12:00Z",
        )
        .unwrap()
    };
    let report = attempt(&acts);
    assert!(report.error.is_none(), "{report:?}");
    assert_eq!(*acts.dequeued.borrow(), [1031]);

    let mut acts = Recorder::new(group(1031));
    acts.policy.1 = rules;
    acts.policy.1.push(RequiredCheck {
        context: "other-required".to_owned(),
        app_id: Some(ACTIONS),
    });
    let report = attempt(&acts);
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|error| error.contains("inventory changed")),
        "{report:?}"
    );
    assert!(acts.dequeued.borrow().is_empty());
}

#[test]
fn capped_reported_context_holds_without_an_independent_missing_producer() {
    for (suite, workflow) in [(500, Some(40)), (501, Some(40)), (501, None)] {
        let (pass, rules) = reported_and_absent_pass(suite, workflow);
        let mut acts = Recorder::new(group(1031));
        acts.policy.1 = rules;
        let row = decide_at(
            &pass,
            1031,
            true,
            &acts,
            &mut reserve_reported_context(),
            "2026-12-06T05:12:00Z",
        )
        .unwrap();
        assert_eq!(
            row.mutation.as_deref(),
            Some("doomed_group_capped:product-quality:ab8626df1042"),
            "suite {suite}, workflow {workflow:?}"
        );
        assert!(acts.dequeued.borrow().is_empty());
    }
}

fn assert_absent_fallback_refused(acts: &Recorder, pass: &StallPass, reason: &str) -> String {
    let mut ledger = reserve_reported_context();
    let (reserved_key, reserved) = ledger.doomed_dequeues.clone().into_iter().next().unwrap();
    let row = decide_at(pass, 1031, true, acts, &mut ledger, "2026-12-06T05:12:00Z").unwrap();
    assert!(acts.dequeued.borrow().is_empty(), "{row:?}");
    assert!(acts.comments.borrow().is_empty(), "{row:?}");
    assert_eq!(ledger.doomed_dequeues[&reserved_key], reserved);
    let error = row.error.unwrap();
    assert!(error.contains(reason), "{error}");
    assert!(acts.group_read.get());
    error
}

fn assert_absent_group_change_refused(change: AbsentGroupChange, reason: &str) {
    let (pass, rules) = reported_and_absent_pass(501, Some(41));
    let mut acts = Recorder::new(group(1031));
    acts.policy.1 = rules;
    acts.group_change = change;
    assert_absent_fallback_refused(&acts, &pass, reason);
}

#[test]
fn absent_context_fallback_refuses_a_recovered_check() {
    assert_absent_group_change_refused(AbsentGroupChange::PassingCheck, "failed producer changed");
}

#[test]
fn absent_context_fallback_refuses_an_active_producer() {
    assert_absent_group_change_refused(AbsentGroupChange::ActiveRun, "failed producer changed");
}

#[test]
fn absent_context_fallback_refuses_a_new_push_run_without_check_runs() {
    assert_absent_group_change_refused(AbsentGroupChange::ActivePush, "active workflow run");
}

#[test]
fn absent_context_fallback_refuses_a_recovered_producer_in_the_final_run_listing() {
    assert_absent_group_change_refused(
        AbsentGroupChange::RecoveredInAllEvents,
        "failed producer changed in the guarded workflow listing",
    );
}

#[test]
fn absent_context_fallback_refuses_a_new_successful_run_in_the_final_listing() {
    assert_absent_group_change_refused(
        AbsentGroupChange::NewSuccessfulRunInAllEvents,
        "failed producer changed in the guarded workflow listing",
    );
}

#[test]
fn absent_context_fallback_refuses_a_run_without_an_event_in_the_final_listing() {
    assert_absent_group_change_refused(
        AbsentGroupChange::MissingEventInAllEvents,
        "workflow run has an unreadable event",
    );
}

#[test]
fn absent_context_fallback_refuses_a_pathless_success_in_the_final_listing() {
    assert_absent_group_change_refused(
        AbsentGroupChange::MissingPathInAllEvents,
        "failed producer changed in the guarded workflow listing",
    );
}

#[test]
fn absent_context_fallback_refuses_an_unidentified_newer_run_in_the_final_listing() {
    assert_absent_group_change_refused(
        AbsentGroupChange::MissingIdentityInAllEvents,
        "failed producer changed in the guarded workflow listing",
    );
}

#[test]
fn absent_context_fallback_refuses_an_incomplete_all_event_listing() {
    assert_absent_group_change_refused(
        AbsentGroupChange::UnreadableAllEvents,
        "guarded active workflow read failed",
    );
}

#[test]
fn absent_context_fallback_refuses_a_new_attempt_with_the_same_run_id() {
    assert_absent_group_change_refused(AbsentGroupChange::NewAttempt, "failed producer changed");
}

#[test]
fn absent_context_fallback_refuses_an_unreadable_attempt() {
    assert_absent_group_change_refused(
        AbsentGroupChange::UnreadableAttempt,
        "failed producer changed",
    );
}

#[test]
fn absent_context_fallback_refuses_an_unreadable_workflow_listing() {
    assert_absent_group_change_refused(
        AbsentGroupChange::UnreadableRuns,
        "workflow listing unavailable",
    );
}

#[test]
fn absent_context_fallback_refuses_a_now_dependent_producer() {
    assert_absent_group_change_refused(
        AbsentGroupChange::DependentProducer,
        "failed producer changed",
    );
}

#[test]
fn absent_context_fallback_refuses_when_the_queue_prefix_changed() {
    let (pass, rules) = reported_and_absent_pass(501, Some(41));
    let mut acts = Recorder::new(group(1031));
    acts.policy.1 = rules;
    acts.queue_changed = true;
    assert_absent_fallback_refused(&acts, &pass, "queue entries changed");
}

#[test]
fn missing_context_checks_queue_identity_after_the_active_workflow_read() {
    let (pass, rules) = reported_and_absent_pass(501, Some(41));
    let mut acts = Recorder::new(group(1031));
    acts.policy.1 = rules;
    acts.replace_during_workflow_read = true;
    let error =
        assert_absent_fallback_refused(&acts, &pass, "final guarded queue identity changed");
    assert!(error.contains("replacement-entry"), "{error}");
}

#[cfg(unix)]
#[test]
fn confirmed_dequeue_is_attributed_with_either_steward_ledger_override() {
    let (pass, _) = replay(required_nine(), PoisonHold::On);
    for explicit_ledger in [true, false] {
        let mut acts = wire_recorder(
            r#"printf '%s' '{"data":{"dequeuePullRequest":{"mergeQueueEntry":{"id":"entry-1031"}}}}'"#,
            false,
        );
        let (dir, _) = acts.wire.as_ref().unwrap();
        let paths = crate::paths::RuntimePaths::current_with_overrides(
            RuntimeMode::Shipyard,
            None,
            Some(dir.path().join("custom-state")),
        );
        let override_path = if explicit_ledger {
            dir.path().join("custom-ledger.json")
        } else {
            paths.state_dir.join("merge-steward.json")
        };
        acts.ledger_override = Some(override_path.clone());
        let row = decide(&pass, 1031, true, &acts).unwrap();
        assert!(row.error.is_none(), "{row:?}");
        let saved: StewardLedger =
            serde_json::from_slice(&fs::read(override_path).unwrap()).unwrap();
        assert_eq!(
            saved.doomed_dequeues.values().next().unwrap().outcome,
            "dequeued"
        );
        assert_eq!(
            attributed_removals(&acts),
            1,
            "explicit ledger={explicit_ledger}"
        );
        let default_ledger = dir.path().join("different-state/merge-steward.json");
        let reading = super::super::defect_fix_removals::read(
            &dir.path().join("removals.jsonl"),
            &mut super::super::defect_fix_removals::Cache::default(),
            at("2026-12-06T05:15:00Z"),
        );
        let mut new_steward = super::super::ledger::load_ledger(&default_ledger).unwrap();
        let pr = pr(1031);
        let observation = observation(required_nine());
        let control = mutation_control(dir, "studio", "studio");
        let mut context = mutation_apply_context(
            &acts.wire.as_ref().unwrap().1,
            &observation,
            &default_ledger,
            &control,
        );
        context.defect_fix = Some(&reading);
        let (mutation, error) = super::super::pr_mutations::mutate_pr_with_recovery(
            &context,
            &pr,
            &queue_policy(),
            &StewardDecision::ArmMergeQueue,
            &mut new_steward,
            false,
        );
        assert_eq!(mutation.as_deref(), Some("defect_fix_removed:defect-fix"));
        assert!(error.is_none());
        let mut reports = [PrReport {
            decision: StewardDecision::ArmMergeQueue,
            mutation,
            ..queued_row(1031)
        }];
        merge_group_stall::annotate_defect_fix(&reading, REPO, &new_steward, &mut reports);
        assert_eq!(
            reports[0].blocked.next_action.as_ref().unwrap().actor,
            super::super::next_action::Actor::Repair,
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("calls")).unwrap(),
            "dispatch\n"
        );
    }
}

#[cfg(unix)]
fn attributed_removals(acts: &Recorder) -> usize {
    let (dir, _) = acts.wire.as_ref().unwrap();
    let text = fs::read_to_string(dir.path().join("removals.jsonl")).unwrap();
    let (entries, skipped) = crate::who::parse_ledgers("studio", "", &text);
    assert_eq!(skipped, 0);
    let event = crate::who::TimelineEvent {
        kind: "RemovedFromMergeQueueEvent".to_owned(),
        verb: "remove".to_owned(),
        at: at("2026-12-06T05:12:00Z"),
        actor: Some("shared-app".to_owned()),
        head: Some(pr(1031).fact.head_sha),
    };
    if let Some(entry) = &crate::who::attribute(REPO, 1031, &[event], &entries)[0].entry {
        assert_eq!(entry.host, "shipyard-merge-steward");
        assert_eq!(entry.at, at("2026-12-06T05:10:30Z"));
    }
    entries.len()
}

#[cfg(unix)]
#[test]
fn restart_publishes_saved_confirmation_once_without_redispatch() {
    use super::super::defect_fix_removals;

    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let mut acts = wire_recorder(
        r#"printf '%s' '{"data":{"dequeuePullRequest":{"mergeQueueEntry":{"id":"entry-1031"}}}}'"#,
        false,
    );
    let (dir, _) = acts.wire.as_ref().unwrap();
    let custom_ledger = dir.path().join("custom-ledger.json");
    acts.ledger_override = Some(custom_ledger.clone());
    acts.confirmation_fails = true;
    let row = decide(&pass, 1031, true, &acts).unwrap();
    assert!(row.mutation.unwrap().starts_with("doomed_group_dequeued:"));
    assert!(
        row.error
            .unwrap()
            .contains("confirmation could not be published")
    );
    assert_eq!(acts.comments.borrow().len(), 1);
    assert_eq!(attributed_removals(&acts), 0);

    let restarted: StewardLedger =
        serde_json::from_slice(&fs::read(custom_ledger).unwrap()).unwrap();
    let path = dir.path().join("removals.jsonl");
    let now = at("2026-12-06T05:13:00Z");
    let mut cache = defect_fix_removals::Cache::default();
    for _ in 0..2 {
        let reading = defect_fix_removals::read(&path, &mut cache, now);
        assert!(
            defect_fix_removals::reconcile_confirmations(&path, REPO, &restarted, &reading, now)
                .is_empty()
        );
    }
    assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 2);
    assert_eq!(attributed_removals(&acts), 1);
    let reading = defect_fix_removals::read(&path, &mut cache, now);
    let head = pr(1031).fact.head_sha;
    assert_eq!(
        reading.blocking(REPO, 1031, &head).unwrap().reason,
        "defect-fix"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "dispatch\n"
    );
}

#[cfg(unix)]
#[test]
fn a_restarted_cross_repo_dequeue_survives_a_torn_confirmation_tail() {
    use super::super::defect_fix_removals;
    use crate::app::merge_steward_cmd::next_action::Actor;
    use std::io::Write as _;

    let (pass, _) = replay(required_nine(), PoisonHold::On);
    let mut acts = wire_recorder(
        r#"printf '%s' '{"data":{"dequeuePullRequest":{"mergeQueueEntry":{"id":"entry-1031"}}}}'"#,
        false,
    );
    let (dir, _) = acts.wire.as_ref().unwrap();
    let shared = dir.path().join("removals.jsonl");
    let original = dir.path().join("original-ledger.json");
    acts.ledger_override = Some(original.clone());
    acts.confirmation_fails = true;
    let first = decide(&pass, 1031, true, &acts).unwrap();
    assert!(
        first
            .mutation
            .unwrap()
            .starts_with("doomed_group_dequeued:")
    );
    let preserved = fs::read(&shared).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(&shared)
        .unwrap()
        .write_all(b"{\"reason\":\"defect-fix-confirmed\",\"note\":\"\xe2\x82")
        .unwrap();

    let mut restarted: StewardLedger =
        serde_json::from_slice(&fs::read(original).unwrap()).unwrap();
    acts.repo = "another/repo";
    acts.ledger_override = Some(dir.path().join("restarted-ledger.json"));
    acts.confirmation_fails = false;
    let second = decide_at(
        &pass,
        1031,
        true,
        &acts,
        &mut restarted,
        "2026-12-06T05:14:00Z",
    )
    .unwrap();
    assert!(
        second
            .mutation
            .unwrap()
            .starts_with("doomed_group_dequeued:")
    );
    let bytes = fs::read(&shared).unwrap();
    assert!(bytes.starts_with(&preserved));
    let text = std::str::from_utf8(&bytes).unwrap();
    let (entries, skipped) = crate::who::parse_ledgers("studio", "", text);
    assert_eq!(skipped, 0);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].repo.as_deref(), Some(acts.repo));

    let reading = defect_fix_removals::read(
        &shared,
        &mut defect_fix_removals::Cache::default(),
        at("2026-12-06T05:15:00Z"),
    );
    let mut reports = [PrReport {
        decision: StewardDecision::ArmMergeQueue,
        ..queued_row(1031)
    }];
    merge_group_stall::annotate_defect_fix(&reading, acts.repo, &restarted, &mut reports);
    assert_eq!(
        reports[0].blocked.next_action.as_ref().unwrap().actor,
        Actor::Repair
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "dispatch\ndispatch\n"
    );
}

/// (1996-r7-f1) The newest result is picked across check runs and statuses:
/// a newer pending status hides an older failing check run, and a newer
/// pending check run hides an older success, so neither is judged failed or
/// passed while the context is rerunning.
#[test]
fn a_newer_pending_result_of_the_other_kind_hides_an_older_failure_or_pass() {
    let required = product_quality();
    let rule = &required[0];
    let mut old_failed = result(10, "product-quality", ACTIONS, true, Some("failure"));
    old_failed.at = Some(at("2026-12-06T05:10:00Z"));
    old_failed.reported_at = Some(at("2026-12-06T05:10:00Z"));
    let mut old_passed = result(10, "product-quality", ACTIONS, true, Some("success"));
    old_passed.at = Some(at("2026-12-06T05:10:00Z"));
    old_passed.reported_at = Some(at("2026-12-06T05:10:00Z"));
    // A status id is from a different id space: its smaller id is still newer.
    let mut pending_status = result(3, "product-quality", ACTIONS, false, Some("pending"));
    pending_status.status = true;
    pending_status.at = Some(at("2026-12-06T05:20:00Z"));
    pending_status.reported_at = Some(at("2026-12-06T05:20:00Z"));
    let mut pending_run = result(11, "product-quality", ACTIONS, false, None);
    pending_run.at = Some(at("2026-12-06T05:20:00Z"));
    pending_run.reported_at = Some(at("2026-12-06T05:20:00Z"));

    assert!(
        merge_group_stall::failed_required(&[old_failed, pending_status.clone()], &required)
            .is_none()
    );
    assert!(!merge_group_stall::passed_context(
        &[old_passed.clone(), pending_run],
        rule
    ));
    assert!(!merge_group_stall::passed_context(
        &[old_passed, pending_status],
        rule
    ));
}

/// A rerun that has only been queued reports no time at all; it is still the
/// newest result, so it hides an older finished result of either kind.
#[test]
fn a_queued_check_rerun_with_no_report_time_hides_an_older_status() {
    let required = product_quality();
    let rule = &required[0];
    let mut old_failed = result(3, "product-quality", ACTIONS, true, Some("failure"));
    old_failed.status = true;
    let mut old_passed = result(4, "product-quality", ACTIONS, true, Some("success"));
    old_passed.status = true;
    let mut queued = result(11, "product-quality", ACTIONS, false, None);
    queued.at = None;
    queued.reported_at = None;
    assert!(merge_group_stall::failed_required(&[old_failed, queued.clone()], &required).is_none());
    assert!(!merge_group_stall::passed_context(
        &[old_passed, queued],
        rule
    ));
}

/// A check run still in progress carries its start time, which orders it
/// against a status reported later or earlier.
#[test]
fn an_in_progress_check_run_is_ordered_by_its_start_time() {
    let required = product_quality();
    let rule = &required[0];
    let mut status_failed = result(3, "product-quality", ACTIONS, true, Some("failure"));
    status_failed.status = true;
    status_failed.at = Some(at("2026-12-06T05:10:00Z"));
    status_failed.reported_at = status_failed.at;
    let mut running = result(11, "product-quality", ACTIONS, false, None);
    running.at = None;
    running.reported_at = Some(at("2026-12-06T05:20:00Z"));
    assert!(
        merge_group_stall::failed_required(&[status_failed.clone(), running.clone()], &required)
            .is_none(),
        "a newer in-progress rerun hides the older failed status"
    );
    running.reported_at = Some(at("2026-12-06T05:00:00Z"));
    assert!(
        merge_group_stall::failed_required(&[status_failed, running], &required).is_some(),
        "an older in-progress run does not hide a newer failure"
    );
    assert!(!merge_group_stall::passed_context(&[], rule));
}

#[test]
fn a_replacement_queue_entry_cannot_dequeue_past_an_unresolved_intent_for_the_pull_request() {
    let (mut pass, _) = replay(required_nine(), PoisonHold::On);
    let original_group = group(1031);
    let rebuilt_group = "d".repeat(40);
    pass.entries
        .get_mut(&1031)
        .unwrap()
        .group_sha
        .clone_from(&rebuilt_group);
    let mut acts = Recorder::new(rebuilt_group);
    acts.entry_id = "replacement-entry";
    let results = acts.results.get_mut();
    let group_results = results.remove(&original_group).unwrap();
    results.insert(acts.group.clone(), group_results);

    let (mut ledger, key) = saved_intent();
    // Another context, so the per-context cap is not what refuses.
    ledger.doomed_dequeues.get_mut(&key).unwrap().context =
        Some("another-required-context".to_owned());
    let saved = ledger.doomed_dequeues[&key].clone();
    let row = decide_at(
        &pass,
        1031,
        true,
        &acts,
        &mut ledger,
        "2026-12-06T05:12:01Z",
    )
    .unwrap();
    assert!(acts.dequeued.borrow().is_empty(), "{row:?}");
    assert!(
        row.error
            .unwrap()
            .contains("awaits timeline reconciliation for this pull request")
    );
    assert_eq!(ledger.doomed_dequeues[&key], saved);
}
