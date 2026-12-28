//! The culprit of a `HEADGREEN` queue, replayed from a queue of 2026-12-27
//! (`fixtures/headgreen_2026-12-27_chain.json`, pull request numbers, commits
//! and step names replaced): the state the steward read at 15:14Z. #21 was
//! past the browser test, #22 had failed at a later step, #23 had failed the
//! browser test at 15:10:22Z and so had every entry behind it. The steward
//! blamed nobody. GitHub removed #23 at 15:47:56Z.
use std::cell::RefCell;
use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::*;
use crate::app::merge_steward_cmd::merge_group_stall::{self, StallPass};
use crate::app::merge_steward_cmd::queue_culprit::Suspect;
use crate::base_health::PoisonHold;
use crate::merge_steward::RequiredCheck;

const FIXTURE: &str = include_str!("fixtures/headgreen_2026-12-27_chain.json");
const BROWSER: &str = "Test the browser library";
const SOURCE: &str = "Verify the release source";

struct Queue {
    entries: Vec<Value>,
    base: Value,
    grouping: &'static str,
    /// Job id to the line its failing step printed.
    logs: BTreeMap<u64, &'static str>,
    broken: Option<String>,
    /// Whether another run on each group is still going.
    busy: bool,
    reads: RefCell<Vec<String>>,
}

impl Queue {
    fn recorded() -> Self {
        let data: Value = serde_json::from_str(FIXTURE).expect("fixture");
        let mut entries = data["entries"].as_array().expect("entries").clone();
        let mut below = "b0".repeat(20);
        for entry in &mut entries {
            entry["parent"] = json!(below);
            entry["group_sha"]
                .as_str()
                .expect("sha")
                .clone_into(&mut below);
        }
        Self {
            entries,
            base: json!([check(8000, "completed", Some("success"))]),
            grouping: "HEADGREEN",
            logs: BTreeMap::new(),
            broken: None,
            busy: true,
            reads: RefCell::new(Vec::new()),
        }
    }

    fn job(&mut self, pr: u64) -> &mut Value {
        let entry = self.entries.iter_mut().find(|entry| entry["pr"] == pr);
        &mut entry.expect("queued")["job"]
    }

    /// Give `pr`'s job this conclusion, with every `step` ended as `ended`.
    fn end(&mut self, pr: u64, conclusion: Option<&str>, step: &str, ended: Option<&str>) {
        let job = self.job(pr);
        job["status"] = json!(conclusion.map_or("in_progress", |_| "completed"));
        job["conclusion"] = json!(conclusion);
        for row in job["steps"].as_array_mut().expect("steps") {
            if row["name"] == step {
                row["conclusion"] = json!(ended);
            }
        }
    }

    /// Drop the entries ahead of `pr`.
    fn front(mut self, pr: u64) -> Self {
        self.entries
            .retain(|entry| entry["pr"].as_u64() >= Some(pr));
        for (index, entry) in self.entries.iter_mut().enumerate() {
            entry["position"] = json!(index + 1);
        }
        self.entries[0]["parent"] = json!("b0".repeat(20));
        self
    }

    fn answer(&self, argv: &[String]) -> Result<String, String> {
        let path = argv.last().expect("path");
        self.reads.borrow_mut().push(path.clone());
        if self
            .broken
            .as_ref()
            .is_some_and(|broken| path.contains(broken))
        {
            return Err("unreadable".to_owned());
        }
        if path.contains("/actions/runs?") {
            return Ok(json!({"total_count": 0, "workflow_runs": []}).to_string());
        }
        if path.contains("/statuses") {
            return Ok("[]".to_owned());
        }
        let checks = |runs: &Value| {
            let count = runs.as_array().expect("runs").len();
            json!({"total_count": count, "check_runs": runs}).to_string()
        };
        if path.contains(&format!("/commits/{}/check-runs", "b0".repeat(20))) {
            return Ok(checks(&self.base));
        }
        for (id, browser) in [(8000, "success"), (8001, "skipped"), (8002, "failure")] {
            if path.ends_with(&format!("/actions/jobs/{id}")) {
                return Ok(json!({"steps": [{"name": BROWSER, "conclusion": browser}]}).to_string());
            }
        }
        for entry in &self.entries {
            let (job, sha) = (&entry["job"], entry["group_sha"].as_str().expect("sha"));
            let id = job["id"].as_u64().expect("job id");
            if path.contains(&format!("/commits/{sha}/check-runs")) {
                let status = job["status"].as_str().expect("status");
                return Ok(checks(&json!([check(
                    id,
                    status,
                    job["conclusion"].as_str()
                )])));
            }
            if path.ends_with(&format!("/git/commits/{sha}")) {
                return Ok(
                    json!({"parents": [{"sha": entry["parent"]}, {"sha": "c1"}]}).to_string(),
                );
            }
            if path.ends_with(&format!("/actions/jobs/{id}/logs")) {
                return Ok(self.log(job, id));
            }
            if path.ends_with(&format!("/actions/jobs/{id}")) {
                return Ok(job.to_string());
            }
        }
        Err(format!("unexpected {path}"))
    }

    fn log(&self, job: &Value, id: u64) -> String {
        let steps = job["steps"].as_array().expect("steps");
        let failed = steps
            .iter()
            .find(|step| step["conclusion"] == "failure")
            .expect("failed step");
        let stamp = failed["started_at"].as_str().expect("start");
        let stamp = stamp.trim_end_matches('Z');
        let line = self
            .logs
            .get(&id)
            .unwrap_or(&"wasm-ld: error: view.a(keys.o): undefined symbol: dispatch");
        format!(
            "{stamp}.1000000Z ##[group]Run ./test\n{stamp}.1100000Z ##[endgroup]\n{stamp}.2000000Z {line}\n{stamp}.3000000Z ##[error]Process completed with exit code 1.\n"
        )
    }

    fn pass(&self, mode: PoisonHold) -> StallPass {
        merge_group_stall::observe(
            &|argv: &[String]| self.answer(argv),
            &self.observation(),
            mode,
            &BTreeMap::new(),
            now(),
        )
    }

    fn observation(&self) -> RepoObservation {
        let prs = self.entries.iter().map(|entry| {
            let mut pr = ready_pr();
            pr.fact.number = entry["pr"].as_u64().expect("pr");
            pr.fact.queue_position = entry["position"].as_u64();
            pr
        });
        let prs = prs.collect::<Vec<_>>();
        let mut observation = observation_for(prs[0].clone(), true);
        observation.repo = "acme/app".to_owned();
        observation.required_checks = vec![RequiredCheck {
            context: "proof".to_owned(),
            app_id: Some(15_368),
        }];
        observation.merge_queue_grouping = Some(self.grouping.to_owned());
        observation.prs = prs;
        for (index, entry) in self.entries.iter().enumerate() {
            let group = entry["group_sha"].as_str().expect("sha").to_owned();
            let pr = entry["pr"].as_u64().expect("pr");
            observation.merge_group_heads.insert(pr, group.clone());
            if !self.busy {
                continue;
            }
            observation.runs.push(crate::merge_steward::StewardRun {
                id: 700 + index as u64,
                workflow_id: 1,
                run_attempt: 1,
                workflow: "Other checks".to_owned(),
                head_sha: group,
                head_branch: format!("gh-readonly-queue/main/pr-{pr}-x"),
                status: "queued".to_owned(),
                event: "merge_group".to_owned(),
                pull_request_number: None,
                created_at: "2026-12-27T15:00:00Z".to_owned(),
                jobs: Vec::new(),
            });
        }
        observation
    }

    fn culprits(&self) -> Vec<Suspect> {
        self.pass(PoisonHold::DryRun).possible_culprits
    }

    fn named(&self) -> Vec<(u64, u64)> {
        self.culprits()
            .iter()
            .map(|culprit| (culprit.pr, culprit.next_pr))
            .collect()
    }
}

fn now() -> DateTime<Utc> {
    let now = DateTime::parse_from_rfc3339("2026-12-27T15:14:00Z");
    now.expect("time").with_timezone(&Utc)
}

fn check(id: u64, status: &str, conclusion: Option<&str>) -> Value {
    json!({"id": id, "name": "proof", "app": {"id": 15_368}, "check_suite": {"id": id}, "status": status,
        "conclusion": conclusion, "started_at": "2026-12-27T15:00:00Z", "completed_at": conclusion.map(|_| "2026-12-27T15:13:00Z")})
}

#[test]
fn the_recorded_queue_names_its_culprit_34_minutes_before_github_removed_it() {
    let queue = Queue::recorded();
    for mode in [PoisonHold::DryRun, PoisonHold::On] {
        let pass = queue.pass(mode);
        assert_eq!(
            pass.possible_culprits,
            [Suspect {
                pr: 23,
                group_sha: "a3".repeat(20),
                context: "proof".to_owned(),
                step: BROWSER.to_owned(),
                job: 9003,
                next_pr: 24,
                next_job: 9004,
            }]
        );
        assert!(
            (21..=26).all(|pr| pass.doomed(pr).is_none()),
            "a report dooms nothing under {mode:?}"
        );
        let lines = pass.lines();
        let of = |pr: u64| {
            lines
                .iter()
                .filter(|line| line.contains(&format!("#{pr} group")))
                .map(|line| line.split(' ').next().unwrap_or_default())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            of(23),
            ["merge-group-failed", "merge-group-suspect"],
            "{lines:?}"
        );
        assert_eq!(of(22), ["merge-group-failed"], "{lines:?}");
    }
}

#[test]
fn the_row_names_the_failure_and_keeps_its_state() {
    let pass = Queue::recorded().pass(PoisonHold::DryRun);
    let mut reports = [23, 24].map(|number| PrReport {
        number,
        head_sha: ready_pr().fact.head_sha,
        decision: StewardDecision::Queued { position: 3 },
        mutation: None,
        error: None,
        blocked: crate::app::merge_steward_cmd::blocked_on::Stall::default(),
        required_checks: Vec::new(),
    });
    merge_group_stall::annotate(&pass, &mut reports);
    let detail = |index: usize| {
        reports[index]
            .blocked
            .blocked_detail
            .clone()
            .unwrap_or_default()
    };
    let next = |index: usize| reports[index].blocked.next_action.clone().expect("action");
    assert!(detail(0).contains("not blamed on this entry"));
    assert!(detail(0).contains("possible culprit, not confirmed"));
    assert!(
        next(0)
            .action
            .starts_with("Compare the failed jobs 9003 and 9004")
    );
    assert_eq!(next(0).actor, next(1).actor);
    assert!(!next(1).action.starts_with("Compare"));
    assert!(detail(1).contains("not blamed on this entry"));
    assert!(
        reports
            .iter()
            .all(|report| report.blocked.blocked_on.is_empty()),
        "a report gives the row no token of its own"
    );
}

#[test]
fn one_failure_waits_for_the_entry_behind_and_reads_nothing_more() {
    let mut queue = Queue::recorded();
    queue.entries.truncate(4);
    queue.end(22, Some("success"), SOURCE, Some("success"));
    queue.end(24, None, BROWSER, None);
    assert_eq!(queue.named(), []);
    assert_eq!(queue.reads.borrow().len(), 8, "two light reads per group");
}

#[test]
fn a_failure_at_another_step_confirms_nothing() {
    let mut queue = Queue::recorded();
    queue.entries.truncate(4);
    queue.end(24, Some("failure"), BROWSER, Some("success"));
    queue.end(24, Some("failure"), SOURCE, Some("failure"));
    assert_eq!(queue.named(), []);
}

#[test]
fn the_earliest_entry_that_failed_there_is_blamed() {
    let mut queue = Queue::recorded();
    queue.end(22, Some("failure"), SOURCE, Some("skipped"));
    queue.end(22, Some("failure"), BROWSER, Some("failure"));
    assert_eq!(queue.named(), [(22, 23)]);
}

#[test]
fn an_entry_ahead_that_has_not_got_past_the_step_blames_nobody() {
    let mut queue = Queue::recorded();
    queue.end(21, None, BROWSER, None);
    assert_eq!(queue.named(), []);
    queue.end(21, Some("cancelled"), BROWSER, Some("cancelled"));
    assert_eq!(queue.named(), []);
}

#[test]
fn a_queue_that_is_being_rebuilt_blames_nobody() {
    for pr in [22, 23, 24] {
        let mut queue = Queue::recorded();
        let entry = queue.entries.iter_mut().find(|entry| entry["pr"] == pr);
        entry.expect("queued")["parent"] = json!("dd".repeat(20));
        assert_eq!(queue.named(), [], "#{pr} sits on another commit");
    }
}

#[test]
fn a_front_entry_is_blamed_only_when_the_branch_beneath_it_passed() {
    let mut queue = Queue::recorded().front(23);
    assert_eq!(queue.named(), [(23, 24)]);
    queue.broken = Some("jobs/8000".to_owned());
    assert_eq!(queue.named(), [], "unread");
    queue.broken = None;
    for base in [
        json!([check(8002, "completed", Some("failure"))]),
        json!([]),
        json!([check(8001, "completed", Some("success"))]), // it skipped the step
    ] {
        queue.base = base;
        assert_eq!(queue.named(), [], "{}", queue.base);
    }
}

/// #25 contains both failed entries. When it is green, `HEADGREEN` lands them.
#[test]
fn a_green_entry_further_back_clears_the_two_ahead_of_it() {
    let mut queue = Queue::recorded();
    queue.end(25, Some("success"), BROWSER, Some("success"));
    assert_eq!(queue.named(), []);
    let mut queue = Queue::recorded();
    queue.end(25, None, BROWSER, Some("success"));
    assert_eq!(queue.named(), [], "it got past the step and still runs");
    let mut queue = Queue::recorded();
    queue.end(26, Some("success"), BROWSER, Some("skipped"));
    assert_eq!(queue.named(), [], "it lands all of them without the step");
}

/// Without that entry's answer the pair could be cleared, so nobody is named.
#[test]
fn an_unread_entry_further_back_blames_nobody() {
    for broken in ["jobs/9005", "a5a5a5/check-runs"] {
        let mut queue = Queue::recorded();
        queue.end(25, None, BROWSER, Some("success"));
        queue.broken = Some(broken.to_owned());
        assert_eq!(queue.named(), [], "{broken}");
    }
    let mut queue = Queue::recorded();
    queue.end(25, None, BROWSER, None);
    assert_eq!(queue.named(), [(23, 24)], "#25 has not reached the step");
}

/// A green job can have skipped the step: it says nothing about it.
#[test]
fn a_green_job_that_skipped_the_step_clears_nobody_behind_it() {
    let mut queue = Queue::recorded();
    queue.end(22, Some("success"), BROWSER, Some("skipped"));
    queue.end(22, Some("success"), SOURCE, Some("skipped"));
    assert_eq!(queue.named(), []);
}

#[test]
fn an_environment_failure_on_either_entry_blames_nobody() {
    for line in [
        "curl: (56) Recv failure",
        "HTTP Error 503: Service Unavailable",
        "The action has timed out after 30 minutes.",
    ] {
        for job in [9003, 9004] {
            let mut queue = Queue::recorded();
            queue.entries.truncate(4);
            assert_eq!(queue.named(), [(23, 24)]);
            queue.logs.insert(job, line);
            assert_eq!(queue.named(), [], "job {job}: {line}");
        }
    }
}

#[test]
fn a_timeout_or_an_unreadable_answer_blames_nobody() {
    let mut queue = Queue::recorded();
    queue.entries.truncate(4);
    queue.end(23, Some("timed_out"), BROWSER, Some("failure"));
    assert_eq!(queue.named(), []);
    for broken in [
        "jobs/9001",
        "jobs/9003",
        "jobs/9004",
        "jobs/9003/logs",
        "jobs/9004/logs",
        "/git/commits/",
    ] {
        let mut queue = Queue::recorded();
        queue.entries.truncate(4);
        queue.broken = Some(broken.to_owned());
        assert_eq!(queue.named(), [], "{broken}");
    }
}

#[test]
fn a_gap_in_the_queue_ends_the_reading() {
    let mut queue = Queue::recorded();
    for entry in &mut queue.entries[1..] {
        entry["position"] = json!(entry["position"].as_u64().expect("position") + 1);
    }
    assert_eq!(queue.named(), []);
}

#[test]
fn other_groupings_and_off_name_nobody() {
    let mut queue = Queue::recorded();
    assert_eq!(queue.pass(PoisonHold::Off).possible_culprits, []);
    queue.busy = false; // a finished group is read under `off` too
    queue.reads.borrow_mut().clear();
    assert_eq!(queue.pass(PoisonHold::Off).possible_culprits, []);
    let reads = queue.reads.borrow().join(" ");
    assert!(!reads.contains("/actions/jobs/"), "{reads}");
    assert_eq!(queue.named(), [(23, 24)]);
    queue.grouping = "ALLGREEN";
    assert_eq!(queue.named(), []);
}

/// Two steps can share a name: the first one's success says nothing about the
/// second.
#[test]
fn steps_of_one_name_are_told_apart() {
    let mut queue = Queue::recorded();
    for pr in 21..=26 {
        let steps = queue.job(pr)["steps"].as_array_mut().expect("steps");
        let mut first = steps[0].clone();
        first["name"] = json!(BROWSER);
        steps.insert(1, first);
    }
    assert_eq!(queue.named(), [(23, 24)]);
    let steps = queue.job(21)["steps"].as_array_mut().expect("steps");
    let second = steps
        .iter_mut()
        .filter(|step| step["name"] == BROWSER)
        .nth(1);
    second.expect("second")["conclusion"] = json!(null);
    assert_eq!(queue.named(), [], "#21 has not finished the second one");
}

#[test]
fn a_required_context_without_a_result_hides_no_other() {
    let queue = Queue::recorded();
    let mut observation = queue.observation();
    let other = RequiredCheck {
        context: "lint".to_owned(),
        app_id: Some(15_368),
    };
    observation.required_checks.insert(0, other);
    let read = |argv: &[String]| queue.answer(argv);
    let mode = PoisonHold::DryRun;
    let pass = merge_group_stall::observe(&read, &observation, mode, &BTreeMap::new(), now());
    let contexts = pass
        .possible_culprits
        .iter()
        .map(|suspect| suspect.context.as_str());
    assert_eq!(contexts.collect::<Vec<_>>(), ["proof"]);
}

#[test]
fn each_required_context_has_its_own_culprit() {
    let queue = Queue::recorded();
    let mut observation = queue.observation();
    observation.required_checks.push(RequiredCheck {
        context: "lint".to_owned(),
        app_id: Some(15_368),
    });
    // `lint` passed on #21 and failed on every entry from #22 on.
    let read = |argv: &[String]| {
        let path = argv.last().expect("path");
        if let Some((_, id)) = path.split_once("/actions/jobs/70") {
            if id.ends_with("/logs") {
                let stamp = "2026-12-27T15:01:00";
                return Ok(format!(
                    "{stamp}.1000000Z ##[group]Run ./lint\n{stamp}.1100000Z ##[endgroup]\n{stamp}.2000000Z unused variable\n{stamp}.3000000Z ##[error]Process completed with exit code 1.\n"
                ));
            }
            let conclusion = if id == "21" { "success" } else { "failure" };
            return Ok(json!({"steps": [{"name": "Lint", "conclusion": conclusion,
                "started_at": "2026-12-27T15:01:00Z", "completed_at": "2026-12-27T15:02:00Z"}]})
            .to_string());
        }
        let mut answer: Value = match serde_json::from_str(&queue.answer(argv)?) {
            Ok(answer) => answer,
            Err(_) => return queue.answer(argv),
        };
        let entry = queue
            .entries
            .iter()
            .find(|entry| path.contains(entry["group_sha"].as_str().expect("sha")));
        if let (Some(entry), true) = (entry, path.contains("/check-runs")) {
            let pr = entry["pr"].as_u64().expect("pr");
            let conclusion = if pr == 21 { "success" } else { "failure" };
            let mut lint = check(7000 + pr, "completed", Some(conclusion));
            lint["name"] = json!("lint");
            answer["check_runs"]
                .as_array_mut()
                .expect("runs")
                .push(lint);
            answer["total_count"] = json!(2);
        }
        Ok(answer.to_string())
    };
    let mode = PoisonHold::DryRun;
    let pass = merge_group_stall::observe(&read, &observation, mode, &BTreeMap::new(), now());
    let named = pass
        .possible_culprits
        .iter()
        .map(|suspect| (suspect.context.as_str(), suspect.pr, suspect.next_pr))
        .collect::<Vec<_>>();
    assert_eq!(named, [("proof", 23, 24), ("lint", 22, 23)]);
}

#[test]
fn one_answer_is_read_once_and_an_unread_one_is_reported() {
    let queue = Queue::recorded();
    assert_eq!(queue.named(), [(23, 24)]);
    let mut reads = queue.reads.borrow().clone();
    let all = reads.len();
    reads.sort();
    reads.dedup();
    assert_eq!(all, reads.len());

    let mut queue = Queue::recorded();
    queue.broken = Some("jobs/9003".to_owned());
    let pass = queue.pass(PoisonHold::DryRun);
    assert_eq!(pass.culprit_error.as_deref(), Some("unreadable"));
    let lines = pass.lines();
    assert!(
        lines.iter().any(|line| line.ends_with("read: unreadable")),
        "{lines:?}"
    );
}

#[test]
fn a_pass_that_is_out_of_time_reads_nothing_more() {
    let queue = Queue::recorded();
    let pass = merge_group_stall::observe_until(
        &|argv: &[String]| queue.answer(argv),
        &queue.observation(),
        PoisonHold::DryRun,
        &BTreeMap::new(),
        now(),
        Some(std::time::Instant::now()),
    );
    assert_eq!(pass.possible_culprits, []);
    assert_eq!(
        pass.culprit_error.as_deref(),
        Some("the pass is out of time")
    );
    assert_eq!(queue.reads.borrow().len(), 12, "two light reads per group");
}
