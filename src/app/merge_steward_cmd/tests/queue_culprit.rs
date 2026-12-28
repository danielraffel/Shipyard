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
use crate::app::merge_steward_cmd::queue_culprit::{self, Report, Suspect};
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
    /// Reads whose path contains the first get the second.
    broken: Option<(&'static str, Result<&'static str, &'static str>)>,
    /// Whether another run on each group is still going.
    busy: bool,
    required: Vec<&'static str>,
    lint: bool,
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
            required: vec!["proof"],
            lint: false,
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
        if let Some((_, answer)) = self.broken.filter(|(of, _)| path.contains(of)) {
            return answer.map(str::to_owned).map_err(str::to_owned);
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
        for (index, entry) in self.entries.iter().enumerate() {
            let (job, sha) = (&entry["job"], entry["group_sha"].as_str().expect("sha"));
            let id = job["id"].as_u64().expect("job id");
            if path.contains(&format!("/commits/{sha}/check-runs")) {
                let of = |job: &Value| {
                    let status = job["status"].as_str().expect("status");
                    let id = job["id"].as_u64().expect("job id");
                    check(id, status, job["conclusion"].as_str())
                };
                let mut runs = vec![of(job)];
                if let (true, Some(next)) = (self.lint, self.entries.get(index + 1)) {
                    runs.push(of(&next["job"]));
                    runs[1]["name"] = json!("lint");
                }
                return Ok(checks(&json!(runs)));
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
        let rule = |context: &&str| RequiredCheck {
            context: (*context).to_owned(),
            app_id: Some(15_368),
        };
        observation.required_checks = self.required.iter().map(rule).collect();
        observation.merge_queue_grouping = Some(self.grouping.to_owned());
        observation.prs = prs;
        observation.base_sha = Some("b0".repeat(20));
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

    fn report_of(&self, observation: &RepoObservation, mode: PoisonHold, late: bool) -> Report {
        let read = |argv: &[String]| self.answer(argv);
        let pass = merge_group_stall::observe(&read, observation, mode, &BTreeMap::new(), now());
        let seen = self.reads.borrow().join(" ");
        assert!(!seen.contains("/git/commits/"), "the search runs later");
        let queue = pass.headgreen.as_ref();
        let find = |queue| queue_culprit::find(&read, &|| late, observation, queue);
        queue.map(find).unwrap_or_default()
    }

    fn report(&self) -> Report {
        self.reads.borrow_mut().clear();
        self.report_of(&self.observation(), PoisonHold::DryRun, false)
    }

    fn named(&self) -> Vec<(u64, u64)> {
        let suspects = self.report().suspects;
        suspects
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
        queue.reads.borrow_mut().clear();
        let report = queue.report_of(&queue.observation(), mode, false);
        let suspect = Suspect {
            pr: 23,
            group_sha: "a3".repeat(20),
            context: "proof".to_owned(),
            step: BROWSER.to_owned(),
            job: 9003,
            next_pr: 24,
            next_job: 9004,
        };
        assert_eq!(
            (report.suspects.as_slice(), &*report.errors),
            (&[suspect][..], &[][..])
        );
        let line = report.lines().join("");
        assert!(
            line.starts_with(
                "merge-group-suspect #23 group a3a3a3a3a3a3: possible culprit, not confirmed"
            ),
            "{line}"
        );
        let pass = queue.pass(mode);
        assert!(
            (21..=26).all(|pr| pass.doomed(pr).is_none()),
            "{mode:?} dooms nothing"
        );
    }
    let mut reads = queue.reads.borrow()[..].to_vec();
    reads.truncate(reads.len() - 12); // `pass` read the groups once more
    let all = reads.len();
    reads.sort();
    reads.dedup();
    assert_eq!(all, reads.len(), "one answer is read once");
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
    for ended in [None, Some("cancelled")] {
        let mut queue = Queue::recorded();
        queue.end(21, ended, BROWSER, ended);
        assert_eq!(queue.named(), []);
    }
}

#[test]
fn a_queue_that_is_being_rebuilt_blames_nobody() {
    for pr in 21..=24 {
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
    queue.broken = Some(("jobs/8000", Err("unreadable")));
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
    // Green, past the step and still running, green without the step.
    for (pr, job, step) in [
        (25, Some("success"), "success"),
        (25, None, "success"),
        (26, Some("success"), "skipped"),
    ] {
        let mut queue = Queue::recorded();
        queue.end(pr, job, BROWSER, Some(step));
        assert_eq!(queue.named(), [], "#{pr} {job:?}");
    }
}

#[test]
fn a_rear_entry_counts_until_its_job_ended_or_got_past_the_step() {
    let mut queue = Queue::recorded();
    queue.end(25, None, BROWSER, None);
    assert_eq!(queue.named(), [(23, 24)], "#25 has not reached the step");
    // A job skipped by its condition satisfies the required context.
    for ended in ["skipped", "neutral"] {
        queue.end(25, Some(ended), BROWSER, Some("skipped"));
        assert_eq!(queue.named(), [], "{ended}");
    }
}

/// #26 passed the step, and what hides it is reported.
#[test]
fn a_queue_not_seen_in_full_blames_nobody() {
    let mut queue = Queue::recorded();
    queue.end(26, None, BROWSER, Some("success"));
    let whole = queue.observation();
    let (mut headless, mut gap, mut unlisted, mut baseless) =
        (whole.clone(), whole.clone(), whole.clone(), whole.clone());
    headless.merge_group_heads.remove(&25);
    for pr in &mut gap.prs[4..] {
        pr.fact.queue_position = pr.fact.queue_position.map(|position| position + 1);
    }
    unlisted.prs.pop();
    baseless.base_sha = None;
    let report = |observation: &RepoObservation| {
        queue.reads.borrow_mut().clear();
        queue.report_of(observation, PoisonHold::DryRun, false)
    };
    assert_eq!(report(&whole), Report::default());
    for (what, observation) in [
        ("queue", headless),
        ("queue", gap),
        ("queue", unlisted),
        ("branch commit", baseless),
    ] {
        let report = report(&observation);
        assert_eq!(report.suspects, []);
        assert!(
            report.errors[0].starts_with(&format!("`proof`: the {what} was not read")),
            "{report:?}"
        );
    }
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
fn an_answer_that_is_unread_or_malformed_blames_nobody_and_is_reported() {
    let mut queue = Queue::recorded();
    queue.end(23, Some("timed_out"), BROWSER, Some("failure"));
    assert_eq!(
        queue.report(),
        Report::default(),
        "a timeout is no answer missed"
    );
    let bad_step = Ok(r#"{"steps": [{"name": "Test", "conclusion": 1}]}"#);
    let mut answers = vec![
        ("a5a5a5/check-runs", Err("unreadable")),
        ("jobs/9003/logs", Ok("no step here")),
    ];
    for of in [
        "jobs/9001",
        "jobs/9003",
        "jobs/9004",
        "jobs/9005",
        "jobs/9004/logs",
        "/git/commits/",
    ] {
        answers.push((of, Err("unreadable")));
        answers.push((of, Ok("{}")));
        if of.starts_with("jobs/900") && !of.ends_with("logs") {
            answers.push((of, bad_step));
        }
    }
    for broken in answers {
        let mut queue = Queue::recorded();
        queue.broken = Some(broken);
        let report = queue.report();
        assert_eq!(
            (report.suspects.len(), report.errors.len()),
            (0, 1),
            "{broken:?}"
        );
        assert!(report.lines()[0].starts_with("merge-group-suspect: nobody named for `proof`: "));
    }
    let mut queue = Queue::recorded().front(23);
    queue.broken = Some((
        "b0b0b0/check-runs",
        Ok(r#"{"total_count": 1, "check_runs": [{}]}"#),
    ));
    assert_eq!(queue.report().errors.len(), 1, "the branch commit");
    let queue = Queue::recorded();
    let report = queue.report_of(&queue.observation(), PoisonHold::DryRun, true);
    assert_eq!(report.errors, ["`proof`: the pass is out of time"]);
    assert_eq!(queue.reads.borrow().len(), 12, "two light reads per group");
}

#[test]
fn other_groupings_and_off_name_nobody() {
    let mut queue = Queue::recorded();
    queue.busy = false; // a finished group is read under `off` too
    assert_eq!(queue.named(), [(23, 24)]);
    assert_eq!(queue.pass(PoisonHold::Off).headgreen, None);
    queue.grouping = "ALLGREEN";
    assert_eq!(queue.pass(PoisonHold::DryRun).headgreen, None);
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
    assert_eq!(queue.job(21)["steps"][4]["name"], BROWSER);
    queue.job(21)["steps"][4]["conclusion"] = json!(null);
    assert_eq!(queue.named(), [], "#21 has not finished the second one");
}

/// `lint` has no result, then on each entry the job `proof` has one further
/// back, so that it broke one entry earlier.
#[test]
fn each_required_context_has_its_own_culprit() {
    let mut queue = Queue::recorded();
    queue.required.insert(0, "lint");
    let named = |queue: &Queue| {
        let suspects = queue.report().suspects;
        let of = |suspect: &Suspect| (suspect.context.clone(), suspect.pr);
        suspects.iter().map(of).collect::<Vec<_>>()
    };
    assert_eq!(named(&queue), [("proof".to_owned(), 23)]);
    queue.lint = true;
    assert_eq!(
        named(&queue),
        [("lint".to_owned(), 22), ("proof".to_owned(), 23)]
    );
}
