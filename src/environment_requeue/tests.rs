use std::collections::HashMap;

use serde_json::{Value, json};

use super::*;
use crate::pr_queue_state::explain_pr_queue_state;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/github");
const REPO: &str = "Generous-Corp/pulp";

fn fixture(name: &str) -> Value {
    let raw = std::fs::read_to_string(format!("{FIXTURES}/{name}")).expect("fixture");
    serde_json::from_str(&raw).expect("fixture JSON")
}

fn job_fixture(name: &str) -> Value {
    fixture(&format!("job_logs/{name}"))
}

fn failing_steps(job: &Value) -> Vec<(String, String)> {
    job["job"]["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .filter(|step| step["conclusion"] == "failure")
        .map(|step| {
            (
                step["name"].as_str().expect("name").to_owned(),
                step["started_at"].as_str().expect("started").to_owned(),
            )
        })
        .collect()
}

#[test]
fn every_job_log_matches_the_shared_expectations() {
    let expected = job_fixture("expected_environment_signatures.json");
    let mut checked = 0;
    for (name, steps) in expected.as_object().expect("object") {
        if name.starts_with('_') {
            continue;
        }
        let job = job_fixture(name);
        let log = job["log"].as_str().expect("log");
        let failing = failing_steps(&job);
        assert_eq!(
            failing.len(),
            steps.as_object().expect("steps").len(),
            "{name}"
        );
        for (step, started) in failing {
            let want = &steps[&step];
            let reading = read_failing_step(log, &started);
            match &reading {
                StepReading::Environment(hit) => {
                    assert_eq!(want["reading"], "environment", "{name}/{step}");
                    assert_eq!(want["signature"], hit.signature.as_str(), "{name}/{step}");
                }
                StepReading::Interruption(hit) => {
                    assert_eq!(want["reading"], "interruption", "{name}/{step}");
                    assert_eq!(want["signature"], hit.signature.as_str(), "{name}/{step}");
                }
                StepReading::NoSignature => {
                    assert_eq!(want["reading"], "no_signature", "{name}/{step}");
                }
                StepReading::NotLocated => panic!("{name}/{step}: output not located"),
            }
            checked += 1;
        }
    }
    // Control: every failing step of every excerpt was read.
    assert_eq!(checked, 6);
}

#[test]
fn a_later_continue_on_error_step_is_not_the_failing_step() {
    // The pip excerpt ends with an `if: always()` step that errors with exit 2
    // and carries no signature. Reading "the first ##[error] of the log" would
    // still work here, so pin the stronger property: the output read for the
    // failing step stops at its own error line.
    let job = job_fixture("job_real_pip_relay_403.json");
    let (_, started) = failing_steps(&job).remove(0);
    let output = failing_step_output(job["log"].as_str().expect("log"), &started).expect("output");
    let last = output.last().expect("line");
    assert_eq!(*last, "##[error]Process completed with exit code 1.");
    assert!(!output.iter().any(|line| line.contains("exit code 2")));
}

/// The trap the task names: a step's own script can quote the signature.
/// Real lines: the `Install visual-analysis Python dependencies` step of
/// #8933's job, whose script comment quotes the pip relay 403, followed by
/// its real (passing) output. Only the failure line is appended.
#[test]
fn a_signature_in_the_script_echo_is_not_output() {
    let job = job_fixture("job_real_8933_test_failure.json");
    let log = job["log"].as_str().expect("log");
    let mut lines = log.lines();
    let mut segment = vec![lines.next().expect("first line")];
    segment.extend(lines.take_while(|line| !line.contains("##[group]Run ")));
    assert!(
        segment[0].contains("##[group]Run set -euo pipefail"),
        "excerpt starts at the pip step"
    );
    // Control: the signature IS in the text handed over.
    assert!(
        segment
            .iter()
            .any(|line| line.contains("Tunnel connection failed"))
    );
    let started = &segment[0][..20];
    let mut synthetic = segment.join("\n");
    synthetic
        .push_str("\n2026-09-29T06:33:30.0000000Z ##[error]Process completed with exit code 1.\n");
    assert_eq!(
        read_failing_step(&synthetic, started),
        StepReading::NoSignature
    );
    // The property itself, independent of the proximity window: no echoed
    // script line is read as output.
    let output = failing_step_output(&synthetic, started).expect("output");
    assert!(
        !output
            .iter()
            .any(|line| line.contains("Tunnel connection failed"))
    );
    assert!(
        !output
            .iter()
            .any(|line| line.starts_with("set -euo pipefail"))
    );
}

#[test]
fn a_signature_far_from_the_failure_explains_nothing() {
    let header = "2026-09-29T00:00:00.0000000Z ##[group]Run make\n2026-09-29T00:00:00.1000000Z make\n2026-09-29T00:00:00.2000000Z ##[endgroup]\n";
    let line = |text: &str| format!("2026-09-29T00:00:01.0000000Z {text}\n");
    let build = |gap: usize| {
        let mut log = header.to_owned();
        log.push_str(&line(
            "warning: spurious network error: Could not resolve host: index.crates.io",
        ));
        for _ in 0..gap {
            log.push_str(&line("[12/40] Compiling foo.cpp"));
        }
        log.push_str(&line("foo.cpp:1:1: error: expected ';'"));
        log.push_str(&line("##[error]Process completed with exit code 1."));
        log
    };
    // Signature, gap lines, the compile error, the ##[error]: the window is
    // FAILURE_PROXIMITY_LINES lines ending at the ##[error].
    let edge = FAILURE_PROXIMITY_LINES - 3;
    assert!(matches!(
        read_failing_step(&build(edge), "2026-09-29T00:00:00Z"),
        StepReading::Environment(_)
    ));
    assert_eq!(
        read_failing_step(&build(edge + 1), "2026-09-29T00:00:00Z"),
        StepReading::NoSignature
    );
}

#[test]
fn a_step_is_read_from_its_own_start_not_an_earlier_error() {
    // Real log: Chrome fails with curl (56) and a later continue-on-error step
    // errors with exit 2. Read at the later step's start, the earlier step's
    // signature must not be the answer.
    let job = job_fixture("job_real_chrome_proxy_connect.json");
    let later = job["job"]["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|step| {
            step["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("Observe ctest non-runs"))
        })
        .expect("later step");
    assert_eq!(
        read_failing_step(
            job["log"].as_str().expect("log"),
            later["started_at"].as_str().expect("started")
        ),
        StepReading::NoSignature
    );
}

#[test]
fn a_step_with_no_run_segment_is_not_located() {
    let job = job_fixture("job_real_chrome_proxy_connect.json");
    // A start after every segment in the excerpt.
    assert_eq!(
        read_failing_step(job["log"].as_str().expect("log"), "2026-09-30T00:00:00Z"),
        StepReading::NotLocated
    );
}

#[test]
fn transport_markers_are_shared_with_the_infra_classifier() {
    for marker in NETWORK_TRANSPORT_MARKERS {
        assert!(ENVIRONMENT_SIGNATURES.contains(&marker));
        assert_eq!(
            crate::classify::classify_failure("", marker, 1, false, false),
            crate::classify::FailureClass::Infra,
            "{marker}"
        );
    }
}

/// A `gh` stand-in answering from real captures.
struct FakeGh {
    answers: HashMap<String, Result<String, String>>,
}

impl FakeGh {
    fn new() -> Self {
        let checks = fixture("merge_group_required_checks_real.json");
        let mut answers = HashMap::new();
        answers.insert(
            format!("repos/{REPO}/rules/branches/main"),
            Ok(checks["rules_branches_main"].to_string()),
        );
        answers.insert(
            format!("repos/{REPO}/branches/main/protection/required_status_checks"),
            Ok(checks["required_status_checks"].to_string()),
        );
        for (sha, commit) in checks["commits"].as_object().expect("commits") {
            answers.insert(
                format!("repos/{REPO}/commits/{sha}/check-runs?per_page=100"),
                Ok(commit["check_runs"].to_string()),
            );
            answers.insert(
                format!("repos/{REPO}/commits/{sha}/status"),
                Ok(commit["status"].to_string()),
            );
        }
        for pr in [8678, 8911, 8933] {
            answers.insert(
                format!("repos/{REPO}/pulls/{pr}"),
                Ok(json!({"base": {"ref": "main"}}).to_string()),
            );
        }
        for name in [
            "job_real_pip_relay_403.json",
            "job_real_cargo_dns_in_build.json",
            "job_real_8933_test_failure.json",
        ] {
            let job = job_fixture(name);
            let id = job["job"]["id"].as_u64().expect("id");
            answers.insert(
                format!("repos/{REPO}/actions/jobs/{id}"),
                Ok(job["job"].to_string()),
            );
            answers.insert(
                format!("repos/{REPO}/actions/jobs/{id}/logs"),
                Ok(job["log"].as_str().expect("log").to_owned()),
            );
        }
        Self { answers }
    }

    fn call(&self, args: &[String]) -> Result<String, String> {
        assert_eq!(args[0], "api");
        self.answers
            .get(args.last().expect("path"))
            .cloned()
            .unwrap_or_else(|| Err(format!("unexpected call {}", args.last().expect("path"))))
    }
}

fn assess_fixture(gh: &FakeGh, pr_fixture: &str, opted_in: bool) -> Option<EnvironmentRequeue> {
    let report = explain_pr_queue_state(&fixture(pr_fixture));
    assess(&|args: &[String]| gh.call(args), REPO, &report, opted_in)
}

#[test]
fn pip_relay_ejection_of_8678_allows_one_re_enqueue() {
    let verdict = assess_fixture(
        &FakeGh::new(),
        "pr_real_8678_first_environment_ejection.json",
        true,
    )
    .expect("applies");
    assert!(verdict.allowed, "{}", verdict.reason);
    assert_eq!(verdict.evidence.len(), 1);
    assert_eq!(verdict.evidence[0].check, "macos");
    assert_eq!(
        verdict.evidence[0].step,
        "Install visual-analysis Python dependencies"
    );
    // The advisory Linux job also failed on that commit and is not read.
    assert!(
        verdict
            .evidence
            .iter()
            .all(|step| !step.check.starts_with("Linux"))
    );
}

#[test]
fn cargo_dns_ejection_of_8911_allows_one_re_enqueue() {
    let verdict = assess_fixture(
        &FakeGh::new(),
        "pr_real_8911_environment_ejection.json",
        true,
    )
    .expect("applies");
    assert!(verdict.allowed, "{}", verdict.reason);
    assert!(matches!(
        &verdict.evidence[0].reading,
        StepReading::Environment(hit) if hit.signature == "Could not resolve host"
    ));
}

#[test]
fn test_failure_ejection_of_8933_stays_refused() {
    let verdict = assess_fixture(
        &FakeGh::new(),
        "pr_real_8933_test_failure_ejection.json",
        true,
    )
    .expect("applies");
    assert!(!verdict.allowed);
    // Refused for the test failure itself: this was the head's first
    // failed_checks ejection, so the bound is not what refuses it.
    assert!(
        verdict.reason.contains("macos / Test (non-Windows)"),
        "{}",
        verdict.reason
    );
    assert_eq!(verdict.evidence[0].reading, StepReading::NoSignature);
}

#[test]
fn a_second_ejection_of_the_same_head_is_refused() {
    // The real capture of 8678's second ejection: its merge-group commit has
    // no answers here, so it refuses whether or not the logs are read.
    let verdict = assess_fixture(
        &FakeGh::new(),
        "pr_real_8678_second_ejection_same_head.json",
        true,
    )
    .expect("applies");
    assert!(!verdict.allowed, "{}", verdict.reason);
}

#[test]
fn a_network_failure_allows_only_the_first_ejection() {
    let gh = FakeGh::new();
    let mut report =
        explain_pr_queue_state(&fixture("pr_real_8678_first_environment_ejection.json"));
    report.ejections_of_current_head = 2;
    let verdict = assess(&|args: &[String]| gh.call(args), REPO, &report, true).expect("applies");
    assert!(!verdict.allowed);
    assert!(verdict.reason.contains("2 times"), "{}", verdict.reason);
    assert!(
        matches!(&verdict.evidence[0].reading, StepReading::Environment(_)),
        "the evidence was network, and network allows one"
    );
}

const GROUP: &str = "c0ffee0000000000000000000000000000000001";

/// A merge group whose required `macos` check ended `conclusion` on Actions
/// job 7, with `job` as that job's API record and `log` as its log.
fn interrupted_group(
    conclusion: &str,
    job: &Value,
    log: &str,
) -> HashMap<String, Result<String, String>> {
    let checks = fixture("merge_group_required_checks_real.json");
    let mut answers = HashMap::new();
    answers.insert(
        format!("repos/{REPO}/rules/branches/main"),
        Ok(checks["rules_branches_main"].to_string()),
    );
    answers.insert(
        format!("repos/{REPO}/branches/main/protection/required_status_checks"),
        Ok(json!({"contexts": ["macos"]}).to_string()),
    );
    answers.insert(
        format!("repos/{REPO}/pulls/8678"),
        Ok(json!({"base": {"ref": "main"}}).to_string()),
    );
    answers.insert(
        format!("repos/{REPO}/commits/{GROUP}/check-runs?per_page=100"),
        Ok(json!({"total_count": 1, "check_runs": [{
            "id": 7, "name": "macos", "status": "completed", "conclusion": conclusion,
            "app": {"slug": "github-actions"}
        }]})
        .to_string()),
    );
    answers.insert(
        format!("repos/{REPO}/commits/{GROUP}/status"),
        Ok(json!({"statuses": []}).to_string()),
    );
    answers.insert(format!("repos/{REPO}/actions/jobs/7"), Ok(job.to_string()));
    answers.insert(
        format!("repos/{REPO}/check-runs/7/annotations"),
        Ok("[]".to_owned()),
    );
    answers.insert(
        format!("repos/{REPO}/actions/jobs/7/logs"),
        Ok(log.to_owned()),
    );
    answers
}

fn assess_group(
    answers: &HashMap<String, Result<String, String>>,
    ejections: u32,
) -> EnvironmentRequeue {
    let mut report =
        explain_pr_queue_state(&fixture("pr_real_8678_first_environment_ejection.json"));
    report.ejections_of_current_head = ejections;
    if let Some(ejection) = report.last_ejection.as_mut() {
        ejection.merge_group_commit = Some(GROUP.to_owned());
    }
    let gh = |args: &[String]| {
        answers
            .get(args.last().expect("path"))
            .cloned()
            .unwrap_or_else(|| Err(format!("unexpected call {}", args.last().expect("path"))))
    };
    assess(&gh, REPO, &report, true).expect("applies")
}

fn queued_job(runner: &str, created: &str, completed: &str) -> Value {
    json!({
        "id": 7, "status": "completed", "conclusion": "cancelled",
        "created_at": created, "started_at": null, "completed_at": completed,
        "runner_name": runner, "labels": ["pulp-gate"], "steps": []
    })
}

#[test]
fn a_required_job_starved_of_a_runner_is_an_interruption() {
    // #9650/#9657/#9658's shape: cancelled 16 min after creation, no runner.
    let job = queued_job("", "2026-10-08T10:00:00Z", "2026-10-08T10:16:00Z");
    let verdict = assess_group(&interrupted_group("cancelled", &job, ""), 1);
    assert!(verdict.allowed, "{}", verdict.reason);
    assert!(verdict.is_allowed_interruption());
    assert!(matches!(
        &verdict.evidence[0].reading,
        StepReading::Interruption(hit) if hit.signature == "starved"
    ));
    // The bound: a second interruption is allowed, a third is not.
    assert!(assess_group(&interrupted_group("cancelled", &job, ""), 2).allowed);
    let third = assess_group(&interrupted_group("cancelled", &job, ""), 3);
    assert!(
        !third.allowed && third.reason.contains("3 times"),
        "{}",
        third.reason
    );
}

#[test]
fn a_concurrency_supersede_is_not_starvation() {
    // Run 37891885987's macos job: no runner, 16.5 min queued, then GitHub
    // cancelled it for a higher-priority run in its concurrency group.
    let job = queued_job("", "2026-10-08T10:00:00Z", "2026-10-08T10:16:30Z");
    let mut answers = interrupted_group("cancelled", &job, "");
    answers.insert(
        format!("repos/{REPO}/check-runs/7/annotations"),
        Ok(json!([{"annotation_level": "failure", "message":
            "Canceling since a higher priority waiting request for build-refs/pull/9957/merge exists"}])
        .to_string()),
    );
    let verdict = assess_group(&answers, 1);
    assert!(!verdict.allowed, "{}", verdict.reason);
    assert_eq!(verdict.evidence[0].reading, StepReading::NoSignature);
    // Control: the same job with no annotation is starved.
    assert!(assess_group(&interrupted_group("cancelled", &job, ""), 1).allowed);
    // Positive control for the new branch: annotations present, none of them
    // a supersede (the not-acquired text GitHub writes on a starved job).
    let mut annotated = interrupted_group("cancelled", &job, "");
    annotated.insert(
        format!("repos/{REPO}/check-runs/7/annotations"),
        Ok(json!([{"annotation_level": "failure", "message":
            "The job was not acquired by Runner of type self-hosted even after multiple attempts"}])
        .to_string()),
    );
    let starved = assess_group(&annotated, 1);
    assert!(starved.allowed, "{}", starved.reason);
    assert!(matches!(
        &starved.evidence[0].reading,
        StepReading::Interruption(hit) if hit.signature == "starved"
    ));
    // Unreadable annotations cannot rule a supersede out.
    let mut unreadable = interrupted_group("cancelled", &job, "");
    unreadable.insert(
        format!("repos/{REPO}/check-runs/7/annotations"),
        Err("HTTP 502".to_owned()),
    );
    assert!(!assess_group(&unreadable, 1).allowed);
}

#[test]
fn a_cancel_that_had_a_runner_or_never_waited_is_not_starvation() {
    for (runner, completed, why) in [
        (
            "studio-pulp-gate-01",
            "2026-10-08T10:16:00Z",
            "a runner took it",
        ),
        (
            "",
            "2026-10-08T10:02:00Z",
            "a 2-minute cancel is a superseding push",
        ),
        ("", "", "no completion time fails closed"),
    ] {
        let mut job = queued_job(runner, "2026-10-08T10:00:00Z", completed);
        if completed.is_empty() {
            job["completed_at"] = Value::Null;
        }
        let verdict = assess_group(&interrupted_group("cancelled", &job, ""), 1);
        assert!(!verdict.allowed, "{why}: {}", verdict.reason);
        assert_eq!(
            verdict.evidence[0].reading,
            StepReading::NoSignature,
            "{why}"
        );
    }
}

const UPLOAD_STALL_LOG: &str = "\
2026-10-09T23:10:00.0000000Z ##[group]Run cargo test
2026-10-09T23:10:00.0000000Z cargo test
2026-10-09T23:10:00.0000000Z ##[endgroup]
2026-10-09T23:30:00.0000000Z test result: ok. 22592 passed; 0 failed
2026-10-09T23:30:01.0000000Z ##[group]Run actions/upload-artifact@v4
2026-10-09T23:30:01.0000000Z with:
2026-10-09T23:30:01.0000000Z ##[endgroup]
2026-10-09T23:30:02.0000000Z Uploading 812 files
2026-10-09T23:37:00.0000000Z ##[error]Upload progress stalled.
";

fn upload_job(test_conclusion: &str) -> Value {
    json!({
        "id": 7, "status": "completed", "conclusion": "failure",
        "created_at": "2026-10-09T23:00:00Z", "completed_at": "2026-10-09T23:37:00Z",
        "runner_name": "studio-pulp-gate-01",
        "steps": [
            {"name": "Test", "conclusion": test_conclusion, "started_at": "2026-10-09T23:10:00Z"},
            {"name": "Upload test artifacts", "conclusion": "failure", "started_at": "2026-10-09T23:30:01Z"}
        ]
    })
}

#[test]
fn an_upload_that_stalls_after_a_green_test_step_is_an_interruption() {
    // #9976, job 114059088753: 22592/22592 passed, then the upload stalled.
    let verdict = assess_group(
        &interrupted_group("failure", &upload_job("success"), UPLOAD_STALL_LOG),
        1,
    );
    assert!(verdict.allowed, "{}", verdict.reason);
    assert!(verdict.is_allowed_interruption());
    assert_eq!(verdict.evidence.len(), 1);
    assert_eq!(verdict.evidence[0].step, "Upload test artifacts");
}

#[test]
fn a_recovered_stall_earlier_in_the_step_does_not_explain_its_failure() {
    // The upload stalled, recovered, and later failed for another reason.
    let log = UPLOAD_STALL_LOG.replace(
        "2026-10-09T23:37:00.0000000Z ##[error]Upload progress stalled.\n",
        "2026-10-09T23:31:00.0000000Z Upload progress stalled.\n\
         2026-10-09T23:32:00.0000000Z Retrying upload\n\
         2026-10-09T23:36:00.0000000Z Finalizing artifact\n\
         2026-10-09T23:37:00.0000000Z ##[error]Artifact storage quota has been hit.\n",
    );
    let verdict = assess_group(
        &interrupted_group("failure", &upload_job("success"), &log),
        1,
    );
    assert!(!verdict.allowed, "{}", verdict.reason);
    assert_eq!(verdict.evidence[0].reading, StepReading::NoSignature);
}

#[test]
fn a_real_red_before_a_stalled_upload_stays_refused() {
    let log = UPLOAD_STALL_LOG.replace(
        "test result: ok. 22592 passed; 0 failed",
        "test result: FAILED. 22591 passed; 1 failed\n2026-10-09T23:30:00.5000000Z ##[error]Process completed with exit code 101.",
    );
    let verdict = assess_group(
        &interrupted_group("failure", &upload_job("failure"), &log),
        1,
    );
    assert!(!verdict.allowed, "{}", verdict.reason);
    assert!(verdict.reason.contains("Test"), "{}", verdict.reason);
}

#[test]
fn a_repository_that_has_not_opted_in_is_refused() {
    let verdict = assess_fixture(
        &FakeGh::new(),
        "pr_real_8678_first_environment_ejection.json",
        false,
    )
    .expect("applies");
    assert!(!verdict.allowed);
    assert!(verdict.reason.contains(CONFIG_KEY));
}

#[test]
fn only_same_head_failed_checks_ejections_are_assessed() {
    let gh = FakeGh::new();
    for name in [
        "pr_queued.json",
        "pr_never_armed.json",
        "pr_ejected_new_head.json",
        "pr_merged.json",
    ] {
        assert!(assess_fixture(&gh, name, true).is_none(), "{name}");
    }
}

#[test]
fn a_failed_job_with_no_failing_step_refuses() {
    let mut gh = FakeGh::new();
    let path = format!("repos/{REPO}/actions/jobs/107036733221");
    let mut job: Value =
        serde_json::from_str(gh.answers[&path].as_ref().expect("job")).expect("json");
    for step in job["steps"].as_array_mut().expect("steps") {
        step["conclusion"] = Value::from("success");
    }
    gh.answers.insert(path, Ok(job.to_string()));
    let verdict =
        assess_fixture(&gh, "pr_real_8678_first_environment_ejection.json", true).expect("applies");
    assert!(!verdict.allowed);
    assert!(
        verdict.reason.contains("no failing step recorded"),
        "{}",
        verdict.reason
    );
}

#[test]
fn an_unreadable_log_refuses() {
    let mut gh = FakeGh::new();
    gh.answers.insert(
        format!("repos/{REPO}/actions/jobs/107036733221/logs"),
        Err("HTTP 404: Not Found".to_owned()),
    );
    let verdict =
        assess_fixture(&gh, "pr_real_8678_first_environment_ejection.json", true).expect("applies");
    assert!(!verdict.allowed);
    assert!(
        verdict.reason.contains("could not be read"),
        "{}",
        verdict.reason
    );
}

#[test]
fn a_failing_required_commit_status_refuses() {
    let mut gh = FakeGh::new();
    gh.answers.insert(
        format!("repos/{REPO}/commits/2410ca497342cfc0264bf5b72713de0b56099a0f/status"),
        Ok(json!({"statuses": [{"context": "Vellum freeze", "state": "failure"}]}).to_string()),
    );
    let verdict =
        assess_fixture(&gh, "pr_real_8678_first_environment_ejection.json", true).expect("applies");
    assert!(!verdict.allowed);
    assert!(
        verdict.reason.contains("not a GitHub Actions job"),
        "{}",
        verdict.reason
    );
}

// ---- Not-head-caused retry: a head ejected once whose failure is placed away
// from it gets one re-enqueue; a head-caused, unplaceable, or second ejection
// does not.

const HEAD_8678: &str = "f0fb2fb38ef5c900efad7ea0630906f081db53a9";

/// The test-failure log shape: a failing step with no environment signature.
const TEST_FAILURE_LOG: &str = "\
2026-10-09T23:10:00.0000000Z ##[group]Run ctest
2026-10-09T23:10:00.0000000Z ctest
2026-10-09T23:10:00.0000000Z ##[endgroup]
2026-10-09T23:30:00.0000000Z 1/2 Test #4: dylib-reproducibility ....***Failed
2026-10-09T23:30:01.0000000Z ##[error]Process completed with exit code 8.
";

fn test_failure_job() -> Value {
    json!({
        "id": 7, "status": "completed", "conclusion": "failure",
        "created_at": "2026-10-09T23:00:00Z", "completed_at": "2026-10-09T23:30:01Z",
        "runner_name": "studio-pulp-gate-01",
        "steps": [{"name": "Test", "conclusion": "failure", "started_at": "2026-10-09T23:10:00Z"}]
    })
}

/// Answer the base-tip and head lookups for `macos`: `None` is no completed
/// run, `Some(conclusion)` one completed run.
fn compare(
    answers: &mut HashMap<String, Result<String, String>>,
    on_base: Option<&str>,
    on_head: Option<&str>,
) {
    for (reference, conclusion) in [("main", on_base), (HEAD_8678, on_head)] {
        let runs = conclusion.map_or_else(Vec::new, |conclusion| {
            vec![json!({"id": 9, "name": "macos", "status": "completed", "conclusion": conclusion})]
        });
        answers.insert(
            format!("repos/{REPO}/commits/{reference}/check-runs?check_name=macos&per_page=100"),
            Ok(json!({"total_count": runs.len(), "check_runs": runs}).to_string()),
        );
        answers.insert(
            format!("repos/{REPO}/commits/{reference}/status"),
            Ok(json!({"statuses": []}).to_string()),
        );
    }
}

fn flake_group(
    on_base: Option<&str>,
    on_head: Option<&str>,
) -> HashMap<String, Result<String, String>> {
    let mut answers = interrupted_group("failure", &test_failure_job(), TEST_FAILURE_LOG);
    compare(&mut answers, on_base, on_head);
    answers
}

fn only_cause(verdict: &EnvironmentRequeue) -> &FailureAttribution {
    assert_eq!(verdict.attribution.len(), 1, "{verdict:?}");
    &verdict.attribution[0].attribution
}

#[test]
fn a_runner_conclusion_ejected_once_gets_one_retry() {
    for conclusion in INFRA_CONCLUSIONS {
        // No base or head lookup is answered: the conclusion alone places it.
        let verdict = assess_group(&interrupted_group(conclusion, &test_failure_job(), ""), 1);
        assert!(verdict.allowed, "{conclusion}: {}", verdict.reason);
        assert_eq!(verdict.class, Some(RequeueClass::NotHeadCaused));
        assert!(
            matches!(only_cause(&verdict), FailureAttribution::Infra(detail) if detail.contains(conclusion)),
            "{verdict:?}"
        );
    }
}

#[test]
fn a_lost_runner_annotation_ejected_once_gets_one_retry() {
    let mut job = test_failure_job();
    job["steps"] = json!([]);
    let mut answers = interrupted_group("failure", &job, "");
    answers.insert(
        format!("repos/{REPO}/check-runs/7/annotations"),
        Ok(json!([{"annotation_level": "failure", "message":
            "The self-hosted runner: studio-pulp-gate-01 lost communication with the server."}])
        .to_string()),
    );
    let verdict = assess_group(&answers, 1);
    assert!(verdict.allowed, "{}", verdict.reason);
    assert!(matches!(only_cause(&verdict), FailureAttribution::Infra(_)));
    // Control: the same job without the annotation is unplaced.
    let bare = assess_group(&interrupted_group("failure", &job, ""), 1);
    assert!(!bare.allowed, "{}", bare.reason);
}

#[test]
fn a_check_that_passed_on_the_head_gets_one_retry_and_only_one() {
    let verdict = assess_group(&flake_group(Some("success"), Some("success")), 1);
    assert!(verdict.allowed, "{}", verdict.reason);
    assert_eq!(verdict.class, Some(RequeueClass::NotHeadCaused));
    assert!(matches!(
        only_cause(&verdict),
        FailureAttribution::PassedOnHead(_)
    ));
    // The signature reading still says what it saw.
    assert_eq!(verdict.evidence[0].reading, StepReading::NoSignature);
    // The second ejection of the same head: spent, reported with the job.
    let second = assess_group(&flake_group(Some("success"), Some("success")), 2);
    assert!(!second.allowed, "{}", second.reason);
    assert!(
        second.reason.contains("has been spent"),
        "{}",
        second.reason
    );
    assert!(second.reason.contains("macos / Test"), "{}", second.reason);
    assert!(second.attribution.is_empty());
}

#[test]
fn a_check_also_failing_on_the_base_tip_gets_one_retry() {
    let verdict = assess_group(&flake_group(Some("failure"), None), 1);
    assert!(verdict.allowed, "{}", verdict.reason);
    assert!(matches!(
        only_cause(&verdict),
        FailureAttribution::FailsOnBase(_)
    ));
}

#[test]
fn a_check_that_passed_on_the_base_and_not_on_the_head_is_head_caused() {
    for on_head in [Some("failure"), None] {
        let verdict = assess_group(&flake_group(Some("success"), on_head), 1);
        assert!(!verdict.allowed, "{}", verdict.reason);
        assert_eq!(verdict.class, None);
        assert!(matches!(
            only_cause(&verdict),
            FailureAttribution::HeadCaused(_)
        ));
        assert!(
            verdict.reason.contains("`macos` head-caused"),
            "{}",
            verdict.reason
        );
    }
}

#[test]
fn a_check_nothing_can_place_is_not_retried() {
    // No completed run on the base tip or the head.
    let verdict = assess_group(&flake_group(None, None), 1);
    assert!(!verdict.allowed, "{}", verdict.reason);
    assert!(matches!(
        only_cause(&verdict),
        FailureAttribution::Unknown(_)
    ));
    assert!(
        verdict.reason.contains("`macos` unknown"),
        "{}",
        verdict.reason
    );
    // Unreadable lookups are unknown too, never permission.
    let unread = assess_group(
        &interrupted_group("failure", &test_failure_job(), TEST_FAILURE_LOG),
        1,
    );
    assert!(!unread.allowed, "{}", unread.reason);
    assert!(
        matches!(only_cause(&unread), FailureAttribution::Unknown(detail) if detail.contains("unreadable"))
    );
}

#[test]
fn one_head_caused_check_refuses_even_beside_a_runner_failure() {
    let mut answers = flake_group(Some("success"), Some("failure"));
    let checks = fixture("merge_group_required_checks_real.json");
    answers.insert(
        format!("repos/{REPO}/rules/branches/main"),
        Ok(checks["rules_branches_main"].to_string()),
    );
    answers.insert(
        format!("repos/{REPO}/branches/main/protection/required_status_checks"),
        Ok(json!({"contexts": ["macos", "linux"]}).to_string()),
    );
    answers.insert(
        format!("repos/{REPO}/commits/{GROUP}/check-runs?per_page=100"),
        Ok(json!({"total_count": 2, "check_runs": [
            {"id": 7, "name": "macos", "status": "completed", "conclusion": "failure",
             "app": {"slug": "github-actions"}},
            {"id": 8, "name": "linux", "status": "completed", "conclusion": "timed_out",
             "app": {"slug": "github-actions"}}
        ]})
        .to_string()),
    );
    let verdict = assess_group(&answers, 1);
    assert!(!verdict.allowed, "{}", verdict.reason);
    assert_eq!(verdict.attribution.len(), 2);
    assert!(
        verdict
            .attribution
            .iter()
            .any(|check| check.check == "linux"
                && matches!(check.attribution, FailureAttribution::Infra(_)))
    );
}

// ── retry discipline (`assess_with` infra_only) ────────────────────────────

fn assess_strict(
    answers: &HashMap<String, Result<String, String>>,
    ejections: u32,
) -> EnvironmentRequeue {
    assess_flaky(answers, ejections, &[])
}

fn assess_flaky(
    answers: &HashMap<String, Result<String, String>>,
    ejections: u32,
    known: &[&str],
) -> EnvironmentRequeue {
    let known = known
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    let mut report =
        explain_pr_queue_state(&fixture("pr_real_8678_first_environment_ejection.json"));
    report.ejections_of_current_head = ejections;
    if let Some(ejection) = report.last_ejection.as_mut() {
        ejection.merge_group_commit = Some(GROUP.to_owned());
    }
    let gh = |args: &[String]| {
        answers
            .get(args.last().expect("path"))
            .cloned()
            .unwrap_or_else(|| Err(format!("unexpected call {}", args.last().expect("path"))))
    };
    assess_with(&gh, REPO, &report, true, Some(&known)).expect("applies")
}

/// One failing `Run` step whose output ends at `lines`, the last of which is
/// expected to be its `##[error]`.
fn step_log(lines: &[&str]) -> String {
    let mut log = String::from(
        "2026-10-09T23:10:00.0000000Z ##[group]Run ./bootstrap.sh\n\
         2026-10-09T23:10:00.0000000Z # retries HTTP Error 504 and rate limit exceeded itself\n\
         2026-10-09T23:10:00.0000000Z ./bootstrap.sh\n\
         2026-10-09T23:10:00.0000000Z ##[endgroup]\n",
    );
    for line in lines {
        log.push_str("2026-10-09T23:20:00.0000000Z ");
        log.push_str(line);
        log.push('\n');
    }
    log
}

#[test]
fn the_discipline_does_not_retry_a_failure_that_merely_passed_on_the_head() {
    // #11471's shape: green on the head, red on the merge group, no signature.
    let lenient = assess_group(&flake_group(Some("success"), Some("success")), 1);
    assert!(lenient.allowed, "{}", lenient.reason);
    let strict = assess_strict(&flake_group(Some("success"), Some("success")), 1);
    assert!(!strict.allowed, "{}", strict.reason);
    assert!(matches!(
        only_cause(&strict),
        FailureAttribution::NoInfraSignature(_)
    ));
    assert!(
        strict.reason.contains("no infrastructure signature"),
        "{}",
        strict.reason
    );
    // Base poison is not a reason to retry the same head either: it fails
    // again until the base is fixed.
    let poisoned = assess_strict(&flake_group(Some("failure"), None), 1);
    assert!(!poisoned.allowed, "{}", poisoned.reason);
}

#[test]
fn the_discipline_still_retries_runner_conclusions_and_cancels() {
    for conclusion in INFRA_CONCLUSIONS {
        let verdict = assess_strict(&interrupted_group(conclusion, &test_failure_job(), ""), 1);
        assert!(verdict.allowed, "{conclusion}: {}", verdict.reason);
        assert_eq!(verdict.class, Some(RequeueClass::NotHeadCaused));
    }
    // #11451's shape: the macos job cancelled at a late step with a runner
    // attached, so not starved. Under the discipline a cancel is
    // infrastructure; without it, it is placed by comparison (unanswered
    // here, so unknown).
    let cancelled = queued_job(
        "studio-pulp-gate-03",
        "2026-11-03T10:00:00Z",
        "2026-11-03T10:40:00Z",
    );
    let mut answers = interrupted_group("cancelled", &cancelled, "");
    // Without the head's own pass a cancel is not cleared: a job timeout
    // reads `cancelled`, and a head can hang only in the merged tree.
    compare(&mut answers, Some("success"), None);
    let unproven = assess_strict(&answers, 1);
    assert!(!unproven.allowed, "{}", unproven.reason);
    assert!(matches!(
        only_cause(&unproven),
        FailureAttribution::NoInfraSignature(_)
    ));
    compare(&mut answers, Some("success"), Some("success"));
    let strict = assess_strict(&answers, 1);
    assert!(strict.allowed, "{}", strict.reason);
    assert!(
        matches!(only_cause(&strict), FailureAttribution::Infra(detail) if detail.contains("cancelled"))
    );
    // The retry is still one per head.
    let second = assess_strict(&answers, 2);
    assert!(!second.allowed, "{}", second.reason);
}

#[test]
fn the_discipline_reads_real_infrastructure_lines_at_the_failure() {
    let cases: [(&str, &[&str]); 5] = [
        // 11441/11446: drift-fast bootstrap FetchContent clones.
        (
            "has timed out after",
            &[
                "Cloning into 'skia'...",
                "##[error]The action 'Bootstrap repository dependencies' has timed out after 10 minutes.",
            ],
        ),
        // 11845: skia-builder release download.
        (
            "HTTP Error 403: rate limit exceeded",
            &[
                "urllib.error.HTTPError: HTTP Error 403: rate limit exceeded",
                "##[error]Process completed with exit code 1.",
            ],
        ),
        // Vellum artifact downloads.
        (
            "HTTP Error 504",
            &[
                "pulp-view-audio-archive: cannot download libpulp-view-audio.a: HTTP Error 504: Gateway Time-out",
                "##[error]Process completed with exit code 1.",
            ],
        ),
        (
            "The requested URL returned error: 504",
            &[
                "curl: (22) The requested URL returned error: 504",
                "##[error]Process completed with exit code 22.",
            ],
        ),
        // Generous-Corp/vellum run 51554873055: a pinned header, at configure.
        (
            "HTTP response code said error",
            &[
                "CMake Error at rmlui/cmake/VellumRmlUiDependencies.cmake:152 (file):",
                "    server response: HTTP status code: 503",
                "  file DOWNLOAD cannot compute hash on failed download",
                "    status: [22;\"HTTP response code said error\"]",
                "-- Configuring incomplete, errors occurred!",
                "##[error]Process completed with exit code 1.",
            ],
        ),
    ];
    for (signature, lines) in cases {
        let log = step_log(lines);
        let hit = infra_signature_at_failure(&log, "2026-10-09T23:10:00Z").expect(signature);
        assert_eq!(hit.signature, signature);
        let mut answers = interrupted_group("failure", &test_failure_job(), &log);
        // Not cleared until the same check is seen passing on the head.
        compare(&mut answers, Some("success"), Some("failure"));
        let unproven = assess_strict(&answers, 1);
        assert!(!unproven.allowed, "{signature}: {}", unproven.reason);
        compare(&mut answers, Some("success"), Some("success"));
        let strict = assess_strict(&answers, 1);
        assert!(strict.allowed, "{signature}: {}", strict.reason);
        assert!(
            matches!(only_cause(&strict), FailureAttribution::Infra(detail) if detail.contains(signature))
        );
    }
}

/// A checkout that hung for 5 minutes, and the upload that then found no report: the lines of a real
/// merge-group job. The checkout decides, because the upload only repeats that something failed.
#[test]
fn an_upload_with_nothing_to_upload_does_not_hide_an_earlier_step_timeout() {
    const HUNG: &str =
        "##[error]The action 'Check out the exact source tree' has timed out after 5 minutes.";
    const NO_FILE: &str = "##[error]No files were found with the provided path: /home/runner/work/_temp/report.json. No artifacts will be uploaded.";
    let attempt = |first: &str, second: &str, on_head: &str| {
        let log = format!(
            "2026-12-29T05:15:48.1000000Z ##[group]Run actions/checkout@0123456\n\
             2026-12-29T05:15:48.2000000Z ##[endgroup]\n\
             2026-12-29T05:20:48.5308196Z {first}\n\
             2026-12-29T05:20:48.5445716Z ##[group]Run actions/upload-artifact@0123456\n\
             2026-12-29T05:20:48.5447335Z ##[endgroup]\n\
             2026-12-29T05:20:48.6488567Z {second}\n"
        );
        let job = json!({
            "id": 7, "status": "completed", "conclusion": "failure",
            "created_at": "2026-12-29T05:15:00Z", "completed_at": "2026-12-29T05:20:51Z",
            "runner_name": "a-runner",
            "steps": [
                {"name": "Check out", "conclusion": "failure", "started_at": "2026-12-29T05:15:48Z"},
                {"name": "Test", "conclusion": "skipped", "started_at": "2026-12-29T05:20:48Z"},
                {"name": "Retain evidence", "conclusion": "failure", "started_at": "2026-12-29T05:20:48Z"}
            ]
        });
        let mut answers = interrupted_group("failure", &job, &log);
        compare(&mut answers, Some("success"), Some(on_head));
        assess_strict(&answers, 1)
    };
    let hung = attempt(HUNG, NO_FILE, "success");
    assert!(hung.allowed, "{}", hung.reason);
    assert!(
        matches!(only_cause(&hung), FailureAttribution::Infra(detail)
            if detail.contains("timed out after 5 minutes") && !detail.contains("No files"))
    );
    let failed = "##[error]Process completed with exit code 1.";
    for (first, second, on_head, why) in [
        (
            HUNG,
            NO_FILE,
            "failure",
            "the check did not pass on the head",
        ),
        (HUNG, failed, "success", "a later step failed by itself"),
        (
            failed,
            NO_FILE,
            "success",
            "the earlier step has no outside cause",
        ),
        (
            NO_FILE,
            HUNG,
            "success",
            "the first failure is the missing file",
        ),
    ] {
        let refused = attempt(first, second, on_head);
        assert!(!refused.allowed, "{why}: {}", refused.reason);
    }
}

#[test]
fn generic_cmake_http_error_requires_a_transient_status() {
    let ambiguous = step_log(&[
        "configure: dependency lookup failed",
        "server response: HTTP status code: 404",
        "  file DOWNLOAD cannot compute hash on failed download",
        "status: [22;\"HTTP response code said error\"]",
        "##[error]Process completed with exit code 1.",
    ]);
    assert_eq!(
        infra_signature_at_failure(&ambiguous, "2026-10-09T23:10:00Z"),
        None,
        "a permanent HTTP status must not earn an infrastructure retry"
    );

    let tied_to_download = step_log(&[
        "CMake Error at dependencies.cmake:152 (file):",
        "server response: HTTP status code: 503",
        "  file DOWNLOAD cannot compute hash on failed download",
        "    status: [22;\"HTTP response code said error\"]",
        "##[error]Process completed with exit code 1.",
    ]);
    let hit = infra_signature_at_failure(&tied_to_download, "2026-10-09T23:10:00Z")
        .expect("CMake's status must remain attributable to its failed download");
    assert_eq!(hit.signature, "HTTP response code said error");
}

#[test]
fn cmake_download_rejects_conflicting_unattributed_and_inexact_statuses() {
    let cases: &[&[&str]] = &[
        &[
            "server response: HTTP status code: 503",
            "CMake Error at dependencies.cmake:152 (file):",
            "server response: HTTP status code: 404",
        ],
        &[
            "curl: (22) The requested URL returned error: 503",
            "CMake Error at dependencies.cmake:152 (file):",
            "server response: HTTP status code: 404",
        ],
        &[
            "CMake Error at dependencies.cmake:152 (file):",
            "server response: HTTP status code: 404",
            "server response: HTTP status code: 503",
        ],
        &[
            "CMake Error at dependencies.cmake:152 (file):",
            "server response: HTTP status code: 503",
            "server response: HTTP status code: 404",
        ],
        &["server response: HTTP status code: 503"],
        &[
            "CMake Error at dependencies.cmake:152 (file):",
            "HTTP/2 503",
        ],
        &[
            "CMake Error at dependencies.cmake:152 (file):",
            "server response: HTTP status code: 5030",
        ],
        &[
            "CMake Error at dependencies.cmake:152 (file):",
            "server response: HTTP status code: 503 or 404",
        ],
        &[
            "CMake Error at dependencies.cmake:152 (file):",
            "server response: HTTP status code: 501",
        ],
        &[
            "CMake Error at dependencies.cmake:152 (file):",
            "server response: HTTP status code: 503",
            "Fetching another dependency",
        ],
    ];
    for prefix in cases {
        let mut lines = prefix.to_vec();
        lines.extend([
            "  file DOWNLOAD cannot compute hash on failed download",
            "    status: [22;\"HTTP response code said error\"]",
            "##[error]Process completed with exit code 1.",
        ]);
        let log = step_log(&lines);
        assert_eq!(
            infra_signature_at_failure(&log, "2026-10-09T23:10:00Z"),
            None,
            "{prefix:?}"
        );
        let mut answers = interrupted_group("failure", &test_failure_job(), &log);
        compare(&mut answers, Some("success"), Some("success"));
        let strict = assess_strict(&answers, 1);
        assert!(!strict.allowed, "{prefix:?}: {}", strict.reason);
    }
}

#[test]
fn infrastructure_lines_in_the_script_echo_or_far_from_the_failure_do_not_count() {
    // The script echo quotes two signatures; the output is a test failure.
    let log = step_log(&[
        "1/2 Test #4: hosted_editor ....***Failed",
        "##[error]Process completed with exit code 8.",
    ]);
    assert_eq!(
        infra_signature_at_failure(&log, "2026-10-09T23:10:00Z"),
        None
    );
    let strict = assess_strict(&interrupted_group("failure", &test_failure_job(), &log), 1);
    assert!(!strict.allowed, "{}", strict.reason);
    // A recovered 504 more than FAILURE_PROXIMITY_LINES before a compile error.
    let mut lines = vec!["transient download failure (HTTP Error 504: Gateway Time-out); retrying"];
    lines.extend(std::iter::repeat_n(
        "[ 50%] Building CXX object",
        FAILURE_PROXIMITY_LINES + 5,
    ));
    lines.push("error: no member named 'pos'");
    lines.push("##[error]Process completed with exit code 2.");
    let log = step_log(&lines);
    assert_eq!(
        infra_signature_at_failure(&log, "2026-10-09T23:10:00Z"),
        None
    );
    // A ctest-level timeout is not an infrastructure line.
    let log = step_log(&[
        "5/9 Test #7: WakeSignal racing publish ...***Timeout 60.01 sec",
        "##[error]Process completed with exit code 8.",
    ]);
    assert_eq!(
        infra_signature_at_failure(&log, "2026-10-09T23:10:00Z"),
        None
    );
}

// ── known flakes (`known_flaky_tests`) ─────────────────────────────────────

/// Pulp's ctest summary shape, naming `tests`.
fn ctest_log(tests: &[&str]) -> String {
    let mut lines = vec![
        "99% tests passed, 1 tests failed out of 24365".to_owned(),
        "The following tests FAILED:".to_owned(),
    ];
    for (index, test) in tests.iter().enumerate() {
        lines.push(format!("\t{} - {test} (Failed)", 13_700 + index));
    }
    lines.push("Errors while running CTest".to_owned());
    lines.push("##[error]Process completed with exit code 8.".to_owned());
    step_log(&lines.iter().map(String::as_str).collect::<Vec<_>>())
}

const PULP_FLAKES: [&str; 3] = [
    "ui-script-plugin-editor-au",
    "AsyncBlockWorker: a fast pull without an offline flag waits in Auto mode",
    "a public WaveNet node runs its GPU path*",
];

#[test]
fn the_ctest_failed_block_names_the_failing_tests() {
    let log = ctest_log(&[
        "ui-script-plugin-editor-au",
        "Graphite still shadows the coordinates",
    ]);
    assert_eq!(
        failed_tests_in_step(&log, "2026-10-09T23:10:00Z"),
        vec![
            "ui-script-plugin-editor-au",
            "Graphite still shadows the coordinates"
        ]
    );
    assert!(failed_tests_in_step(TEST_FAILURE_LOG, "2026-10-09T23:10:00Z").is_empty());
    assert!(known_flaky_match(
        "a public WaveNet node runs its GPU path*",
        "a public WaveNet node runs its GPU path on Metal"
    ));
    assert!(!known_flaky_match(
        "ui-script-plugin-editor-au",
        "ui-script-plugin-editor-au3"
    ));
}

/// #11584's shape: only `ui-script-plugin-editor-au` failed in the merge
/// group, and the same check passed on the head.
#[test]
fn a_listed_flake_that_passed_on_the_head_gets_the_one_retry() {
    let mut answers = interrupted_group(
        "failure",
        &test_failure_job(),
        &ctest_log(&["ui-script-plugin-editor-au"]),
    );
    compare(&mut answers, Some("success"), Some("success"));
    let verdict = assess_flaky(&answers, 1, &PULP_FLAKES);
    assert!(verdict.allowed, "{}", verdict.reason);
    assert!(
        matches!(only_cause(&verdict), FailureAttribution::KnownFlake(detail) if detail.contains("ui-script-plugin-editor-au"))
    );
    // Control: the same ejection with no list is refused under the discipline.
    assert!(!assess_flaky(&answers, 1, &[]).allowed);
    // Still one per head.
    assert!(!assess_flaky(&answers, 2, &PULP_FLAKES).allowed);
}

#[test]
fn a_listed_flake_beside_an_unlisted_failure_or_red_on_the_head_is_refused() {
    // #11471's test beside a listed flake: the unlisted one decides.
    let mut answers = interrupted_group(
        "failure",
        &test_failure_job(),
        &ctest_log(&[
            "ui-script-plugin-editor-au",
            "every hosted format adapter builds its editor from hosted_editor()",
        ]),
    );
    compare(&mut answers, Some("success"), Some("success"));
    let mixed = assess_flaky(&answers, 1, &PULP_FLAKES);
    assert!(!mixed.allowed, "{}", mixed.reason);
    // A listed flake whose check did not pass on the head is not cleared.
    let mut answers = interrupted_group(
        "failure",
        &test_failure_job(),
        &ctest_log(&["ui-script-plugin-editor-au"]),
    );
    compare(&mut answers, Some("success"), Some("failure"));
    let red_head = assess_flaky(&answers, 1, &PULP_FLAKES);
    assert!(!red_head.allowed, "{}", red_head.reason);
    assert!(matches!(
        only_cause(&red_head),
        FailureAttribution::NoInfraSignature(_)
    ));
    // A step that names no test is never a known flake.
    let mut answers = interrupted_group("failure", &test_failure_job(), TEST_FAILURE_LOG);
    compare(&mut answers, Some("success"), Some("success"));
    assert!(!assess_flaky(&answers, 1, &["dylib-*"]).allowed);
}

/// A listed check name (a single-test job such as
/// `inject-worktree-lineage-hook`) is a known flake by itself.
#[test]
fn a_listed_check_name_is_a_known_flake() {
    let mut answers = interrupted_group("failure", &test_failure_job(), TEST_FAILURE_LOG);
    compare(&mut answers, Some("success"), Some("success"));
    let verdict = assess_flaky(&answers, 1, &["macos"]);
    assert!(verdict.allowed, "{}", verdict.reason);
}

#[test]
fn every_failed_block_counts_and_must_end_cleanly() {
    let started = "2026-10-09T23:10:00Z";
    // `ctest || ctest --rerun-failed`: the first block names an unlisted test.
    let two = step_log(&[
        "The following tests FAILED:",
        "\t13716 - hosted_editor (Failed)",
        "Errors while running CTest",
        "The following tests FAILED:",
        "\t13717 - ui-script-plugin-editor-au (Failed)",
        "Errors while running CTest",
        "##[error]Process completed with exit code 8.",
    ]);
    assert_eq!(
        failed_tests_in_step(&two, started),
        vec!["hosted_editor", "ui-script-plugin-editor-au"]
    );
    // An interleaved line inside the block grants nothing.
    let torn = step_log(&[
        "The following tests FAILED:",
        "\t13717 - ui-script-plugin-editor-au (Failed)",
        "[ 3%] some parallel output",
        "\t13716 - hosted_editor (Failed)",
        "Errors while running CTest",
        "##[error]Process completed with exit code 8.",
    ]);
    assert!(failed_tests_in_step(&torn, started).is_empty());
    // A flaky block, then something else in the step fails far later.
    let mut lines = vec![
        "The following tests FAILED:",
        "\t13717 - ui-script-plugin-editor-au (Failed)",
        "Errors while running CTest",
    ];
    lines.extend(std::iter::repeat_n(
        "lint: checking",
        FAILURE_PROXIMITY_LINES + 5,
    ));
    lines.push("##[error]Process completed with exit code 1.");
    assert!(failed_tests_in_step(&step_log(&lines), started).is_empty());
}

#[test]
fn a_bare_star_or_a_test_glob_never_lists_the_check() {
    let mut answers = interrupted_group(
        "failure",
        &test_failure_job(),
        &ctest_log(&["hosted_editor"]),
    );
    compare(&mut answers, Some("success"), Some("success"));
    for pattern in ["*", "**", "mac*"] {
        assert!(!assess_flaky(&answers, 1, &[pattern]).allowed, "{pattern}");
    }
}

// ── coloured GPU logs (Generous-Corp/vellum) ────────────────────────────

fn vellum_gpu(job: &str) -> (String, String) {
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/github/job_logs");
    let log = std::fs::read_to_string(dir.join(format!("vellum_gpu_{job}.log"))).expect("log");
    let steps: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.join(format!("vellum_gpu_{job}.json"))).expect("job"),
    )
    .expect("json");
    let started = steps["steps"]
        .as_array()
        .and_then(|steps| steps.iter().find(|step| step["conclusion"] == "failure"))
        .and_then(|step| step["started_at"].as_str())
        .expect("failing step")
        .to_owned();
    (log, started)
}

/// Three of these real logs print ctest's `Errors while running CTest`
/// between the header and the test line; the control prints them in order.
#[test]
fn real_interleaved_ctest_blocks_name_their_test() {
    for (job, test) in [
        ("141255961067", "vellum.mirror-install-consumer"),
        ("141040611891", "vellum.mirror-install-consumer"),
        ("140652639477", "vellum.app-host-agent-workflow"),
        ("141292977863", "vellum.mirror-install-consumer"),
    ] {
        let (log, started) = vellum_gpu(job);
        assert_eq!(
            failed_tests_in_step(&log, &started),
            vec![test.to_owned()],
            "job {job}"
        );
    }
}

/// `gh` withholds a coloured log unless asked with
/// `--allow-escape-sequences`; `read_job` asks.
#[test]
fn read_job_asks_for_a_coloured_log() {
    let (log, started) = vellum_gpu("141255961067");
    let job = serde_json::json!({"steps": [{"name": "Run native, capture, and sterile-consumer tests",
        "conclusion": "failure", "started_at": started}]});
    let run_gh = |args: &[String]| -> Result<String, String> {
        let path = args.last().cloned().unwrap_or_default();
        if path.ends_with("/logs") {
            if args.iter().any(|arg| arg == "--allow-escape-sequences") {
                Ok(log.clone())
            } else {
                Err("the response contains terminal escape sequences; pass \
                     --allow-escape-sequences to output it anyway"
                    .to_owned())
            }
        } else if path.ends_with("/actions/jobs/141255961067") {
            Ok(job.to_string())
        } else {
            Err(format!("unexpected call {path}"))
        }
    };
    let steps = read_job(&run_gh, REPO, "gpu-macos-arm64", 141_255_961_067).expect("read");
    assert_eq!(steps.len(), 1);
    assert_eq!(
        steps[0].failed_tests,
        vec!["vellum.mirror-install-consumer".to_owned()]
    );
}

/// A step's output as the runner prints it, the script echo and the summary
/// carrying real colour and OSC bytes.
fn coloured_ctest_log(header: &str, entry_prefix: &str) -> String {
    let stamp = "2026-10-09T23:20:00.0000000Z ";
    let mut log = String::from(
        "2026-10-09T23:10:00.0000000Z ##[group]Run ./bootstrap.sh\n\
         2026-10-09T23:10:00.0000000Z \x1b[36;1m./bootstrap.sh\x1b[0m\n\
         2026-10-09T23:10:00.0000000Z ##[endgroup]\n",
    );
    for line in [
        "\x1b]0;ctest\x07\x1b[31m99% tests passed, 1 tests failed out of 24365\x1b[0m",
        header,
        &format!("{entry_prefix}\t13700 - flaky.listed (Failed)"),
        &format!("{entry_prefix}\t13701 - real.break (Failed)\x1b[0m"),
        "Errors while running CTest",
        "##[error]Process completed with exit code 8.",
    ] {
        log.push_str(stamp);
        log.push_str(line);
        log.push('\n');
    }
    log
}

#[test]
fn raw_escape_bytes_outside_the_structure_parse_like_the_neutralised_log() {
    let raw = coloured_ctest_log("The following tests FAILED:", "");
    let started = "2026-10-09T23:10:00Z";
    assert_eq!(
        failed_tests_in_step(&raw, started),
        vec!["flaky.listed".to_owned(), "real.break".to_owned()]
    );
}

#[test]
fn raw_escape_bytes_before_the_header_or_an_entry_fail_closed() {
    let started = "2026-10-09T23:10:00Z";
    let header = coloured_ctest_log("\x1b[1mThe following tests FAILED:", "");
    assert!(failed_tests_in_step(&header, started).is_empty());
    let entry = coloured_ctest_log("The following tests FAILED:", "\x1b[31m");
    assert!(failed_tests_in_step(&entry, started).is_empty());
}

#[test]
fn a_test_name_with_a_control_character_reads_as_no_tests() {
    let log = ctest_log(&["a\x1b]0;t\x07b"]);
    assert!(failed_tests_in_step(&log, "2026-10-09T23:10:00Z").is_empty());
}

#[test]
fn an_error_marker_between_entries_does_not_drop_the_later_entries() {
    let log = step_log(&[
        "The following tests FAILED:",
        "\t1 - flaky.listed (Failed)",
        "Errors while running CTest",
        "\t2 - real.break (Failed)",
        "##[error]Process completed with exit code 8.",
    ]);
    assert_eq!(
        failed_tests_in_step(&log, "2026-10-09T23:10:00Z"),
        vec!["flaky.listed".to_owned(), "real.break".to_owned()]
    );
}
