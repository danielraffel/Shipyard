use chrono::{Duration, TimeZone, Utc};
use serde_json::json;

use super::*;
use crate::pr_watch::ledger::{Ledger, LedgerEntry};

fn rollup(nodes: &Value, more: bool) -> Value {
    json!({"data": {"repository": {"pullRequest": {
        "headRefOid": "abc",
        "commits": {"nodes": [{"commit": {"oid": "abc", "statusCheckRollup": {"contexts": {
            "pageInfo": {"hasNextPage": more},
            "nodes": nodes
        }}}}]}
    }}}})
}

#[test]
fn the_rollup_names_red_required_actions_jobs_and_nothing_else() {
    let nodes = json!([
        {"__typename": "CheckRun", "databaseId": 11, "name": "macos", "status": "COMPLETED",
         "conclusion": "FAILURE", "isRequired": true,
         "detailsUrl": "https://github.com/o/r/actions/runs/500/job/11"},
        {"__typename": "CheckRun", "databaseId": 12, "name": "Linux", "status": "COMPLETED",
         "conclusion": "FAILURE", "isRequired": false,
         "detailsUrl": "https://github.com/o/r/actions/runs/500/job/12"},
        {"__typename": "CheckRun", "databaseId": 13, "name": "drift-fast", "status": "COMPLETED",
         "conclusion": "SUCCESS", "isRequired": true,
         "detailsUrl": "https://github.com/o/r/actions/runs/501/job/13"},
        {"__typename": "CheckRun", "databaseId": 14, "name": "external", "status": "COMPLETED",
         "conclusion": "FAILURE", "isRequired": true, "detailsUrl": "https://ci.example/1"},
        {"__typename": "StatusContext", "context": "legacy", "state": "ERROR", "isRequired": true}
    ]);
    let parsed = parse_pr_rollup(&rollup(&nodes, false)).expect("parse");
    assert_eq!(parsed.head, "abc");
    assert_eq!(
        parsed.required,
        vec!["drift-fast", "external", "legacy", "macos"]
    );
    assert_eq!(
        parsed.failing,
        vec![RedContext {
            name: "macos".to_owned(),
            run_id: Some(500),
            state: "failure".to_owned()
        }]
    );
    let names: Vec<&str> = parsed
        .unreadable
        .iter()
        .map(|u| u.context.as_str())
        .collect();
    assert_eq!(names, vec!["external", "legacy"]);
}

#[test]
fn a_rollup_past_one_page_says_so() {
    let parsed = parse_pr_rollup(&rollup(&json!([]), true)).expect("parse");
    assert_eq!(parsed.unreadable.len(), 1);
    assert!(parsed.unreadable[0].reason.contains("more than 100"));
}

fn job(id: i64, name: &str, conclusion: &str, runnerless: bool) -> Job {
    Job {
        id,
        name: name.to_owned(),
        conclusion: Some(conclusion.to_owned()),
        status: Some("completed".to_owned()),
        runner_name: Some(if runnerless { "" } else { "r" }.to_owned()),
        run_id: Some(7),
        steps: Some(if runnerless {
            Vec::new()
        } else {
            vec![diagnose::Step::default()]
        }),
        ..Job::default()
    }
}

#[test]
fn annotations_are_read_for_failed_and_cancelled_required_jobs_and_starved_siblings_only() {
    let target = Target {
        head_sha: "abc".to_owned(),
        jobs: vec![
            job(1, "macos", "failure", false),
            job(2, "classify", "cancelled", true),
            job(3, "drift-fast", "cancelled", false),
            job(4, "Linux", "cancelled", false),
            job(5, "version", "success", false),
        ],
        required: vec![
            "macos".to_owned(),
            "drift-fast".to_owned(),
            "version".to_owned(),
        ],
        unreadable: Vec::new(),
    };
    assert_eq!(annotation_targets(&target), vec![1, 2, 3]);
}

#[test]
fn required_failure_logs_use_the_escape_safe_authenticated_reader() {
    let target = Target {
        head_sha: "abc".to_owned(),
        jobs: vec![
            job(7, "required", "failure", false),
            job(8, "optional", "failure", false),
            job(9, "required", "success", false),
        ],
        required: vec!["required".to_owned()],
        unreadable: Vec::new(),
    };
    let asked = std::sync::Mutex::new(Vec::new());
    let read = |args: &[String]| {
        asked.lock().expect("lock").push(args.to_vec());
        assert!(args.iter().any(|arg| arg == "--allow-escape-sequences"));
        Ok("\u{1b}[31mFAILED\u{1b}[0m".to_owned())
    };

    assert_eq!(
        read_logs(&read, "o/r", &target),
        HashMap::from([(7, "\u{1b}[31mFAILED\u{1b}[0m".to_owned())])
    );
    assert_eq!(
        asked.lock().expect("lock").as_slice(),
        [vec![
            "api".to_owned(),
            "--allow-escape-sequences".to_owned(),
            "repos/o/r/actions/jobs/7/logs".to_owned(),
        ]]
    );
}

#[test]
fn required_failure_logs_fall_back_for_an_old_gh() {
    let target = Target {
        head_sha: "abc".to_owned(),
        jobs: vec![job(7, "required", "failure", false)],
        required: vec!["required".to_owned()],
        unreadable: Vec::new(),
    };
    let asked = std::sync::Mutex::new(Vec::new());
    let read = |args: &[String]| {
        asked.lock().expect("lock").push(args.to_vec());
        if args.iter().any(|arg| arg == "--allow-escape-sequences") {
            Err("unknown flag: --allow-escape-sequences".to_owned())
        } else {
            Ok("plain log".to_owned())
        }
    };

    assert_eq!(
        read_logs(&read, "o/r", &target),
        HashMap::from([(7, "plain log".to_owned())])
    );
    assert_eq!(
        asked.lock().expect("lock").as_slice(),
        [
            vec![
                "api".to_owned(),
                "--allow-escape-sequences".to_owned(),
                "repos/o/r/actions/jobs/7/logs".to_owned(),
            ],
            vec!["api".to_owned(), "repos/o/r/actions/jobs/7/logs".to_owned()],
        ]
    );
}

#[test]
fn malformed_negative_job_ids_are_not_wrapped_into_log_paths() {
    let target = Target {
        head_sha: "abc".to_owned(),
        jobs: vec![job(-7, "required", "failure", false)],
        required: vec!["required".to_owned()],
        unreadable: Vec::new(),
    };
    let read = |_args: &[String]| -> Result<String, String> {
        panic!("a negative job id must not be read")
    };

    assert!(read_logs(&read, "o/r", &target).is_empty());
}

#[test]
fn main_lane_code_red_stops_but_advisory_red_repairs_in_parallel() {
    let required = vec!["required".to_owned()];
    let code = job(1, "required", "failure", false);
    let code_doc = diagnose_gathered(&[code], &HashMap::new(), HashMap::new(), &required);
    assert_eq!(
        lane_severity(&code_doc, true),
        Some(LaneSeverity::StopTheLine)
    );

    let advisory = job(2, "advisory", "failure", false);
    let advisory_doc = diagnose_gathered(&[advisory], &HashMap::new(), HashMap::new(), &required);
    assert_eq!(
        lane_severity(&advisory_doc, true),
        Some(LaneSeverity::FixInParallel)
    );
}

#[test]
fn unreadable_required_checks_get_a_parallel_repair_disposition() {
    let mut doc = diagnose_gathered(&[], &HashMap::new(), HashMap::new(), &[]);
    doc.unreadable_checks.push(Unreadable {
        context: "required".to_owned(),
        reason: "job data unavailable".to_owned(),
    });
    assert_eq!(
        lane_severity(&doc, false),
        Some(LaneSeverity::FixInParallel)
    );
}

#[test]
fn a_pr_diagnosis_never_prints_stop_the_line() {
    let required = vec!["required".to_owned()];
    let code = job(1, "required", "failure", false);
    let doc = diagnose_gathered(&[code], &HashMap::new(), HashMap::new(), &required);
    let render = |main_lane| {
        let mut out = Vec::new();
        render_human(&mut out, &doc, main_lane).unwrap();
        String::from_utf8(out).unwrap()
    };
    assert!(render(true).contains("severity: STOP-THE-LINE owner=release P0"));
    let pr = render(false);
    assert!(pr.contains("severity: FIX-IN-PARALLEL"), "{pr}");
    assert!(!pr.contains("STOP-THE-LINE"), "{pr}");
}

#[test]
fn only_jobs_on_the_base_branch_are_the_main_lane() {
    let mut on_main = job(1, "required", "failure", false);
    on_main.head_branch = Some("main".to_owned());
    let mut on_pr = job(2, "required", "failure", false);
    on_pr.head_branch = Some("feature/x".to_owned());
    let mut queued = job(3, "required", "failure", false);
    queued.head_branch = Some("gh-readonly-queue/main/pr-7-abc".to_owned());
    assert!(is_main_lane(std::slice::from_ref(&on_main), "main"));
    assert!(!is_main_lane(&[on_pr], "main"));
    assert!(!is_main_lane(&[queued], "main"));
    assert!(!is_main_lane(&[], "main"));
}

#[test]
fn pull_request_mode_never_reports_the_main_lane() {
    let mut on_main = job(1, "required", "failure", false);
    on_main.head_branch = Some("main".to_owned());
    assert!(is_main_lane_for_mode(
        false,
        std::slice::from_ref(&on_main),
        "main"
    ));
    assert!(!is_main_lane_for_mode(
        true,
        std::slice::from_ref(&on_main),
        "main"
    ));
}

#[test]
fn an_undiagnosed_required_failure_keeps_the_line_stopped() {
    let required = vec!["required".to_owned()];
    let code = job(1, "required", "failure", false);
    let mut doc = diagnose_gathered(&[code], &HashMap::new(), HashMap::new(), &required);
    doc.omitted_checks = std::mem::take(&mut doc.checks)
        .into_iter()
        .filter_map(|check| check.runner.name)
        .collect();
    assert_eq!(lane_severity(&doc, true), Some(LaneSeverity::StopTheLine));
}

fn entry(pr: u64, kind: FlagKind, route: DigestRoute, seen: DateTime<Utc>) -> LedgerEntry {
    LedgerEntry {
        pr,
        kind,
        key: "t".to_owned(),
        title: String::new(),
        url: String::new(),
        verdict: String::new(),
        evidence: String::new(),
        head_sha: String::new(),
        first_seen_at: seen,
        last_seen_at: seen,
        addressed_at: None,
        addressed_reason: None,
        digested_at: None,
        route,
        shared_tests: vec!["QuickJS waits".to_owned()],
        related_prs: vec![9547, 9540],
    }
}

#[test]
fn history_counts_recent_shared_failures_on_other_pull_requests() {
    let now = Utc
        .with_ymd_and_hms(2026, 10, 5, 4, 0, 0)
        .single()
        .expect("time");
    let mut ledger = Ledger::new("o/r", "main");
    ledger.entries.insert(
        "a".to_owned(),
        entry(
            9525,
            FlagKind::RepeatTestFailure,
            DigestRoute::Shared,
            now - Duration::hours(1),
        ),
    );
    let history = history_from_ledger(&ledger, Some(9540), now);
    assert_eq!(
        history.get("QuickJS waits").map(Vec::as_slice),
        Some(&[9525, 9547][..])
    );

    // stale, per-PR, or another rule: no corroboration
    for stale in [
        entry(
            9525,
            FlagKind::RepeatTestFailure,
            DigestRoute::Shared,
            now - Duration::hours(30),
        ),
        entry(9525, FlagKind::RepeatTestFailure, DigestRoute::PerPr, now),
        entry(9525, FlagKind::RepeatedEjection, DigestRoute::Shared, now),
    ] {
        let mut ledger = Ledger::new("o/r", "main");
        ledger.entries.insert("a".to_owned(), stale);
        assert!(history_from_ledger(&ledger, Some(9540), now).is_empty());
    }
}

#[test]
fn annotate_mode_is_off_plan_or_post() {
    assert_eq!(AnnotateMode::parse("off"), Ok(AnnotateMode::Off));
    assert_eq!(AnnotateMode::parse("plan"), Ok(AnnotateMode::Plan));
    assert_eq!(AnnotateMode::parse("post"), Ok(AnnotateMode::Post));
    assert!(AnnotateMode::parse("yes").is_err());
}

#[test]
fn a_merge_group_job_names_its_pull_request() {
    let mut queued = job(1, "macos", "failure", false);
    queued.head_branch = Some(format!("gh-readonly-queue/main/pr-9650-{}", "a".repeat(40)));
    assert_eq!(queue_pr(&queued), Some(9650));
    assert_eq!(queue_pr(&job(2, "macos", "failure", false)), None);
}

#[test]
fn annotate_carries_a_ci_cause_record_for_each_failing_required_job() {
    let fixture = |path: &str| {
        let path = format!("{}/tests/fixtures/{path}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"))
    };
    let jobs: Value =
        serde_json::from_str(&fixture("ctest-log/jobs-mg-run-38308868279.json")).expect("jobs");
    let jobs: Vec<Job> = serde_json::from_value(jobs["jobs"].clone()).expect("jobs");
    let target = Target {
        head_sha: "abc".to_owned(),
        jobs,
        required: vec!["macos".to_owned()],
        unreadable: Vec::new(),
    };
    let logs = HashMap::from([(
        115_009_634_572_i64,
        fixture("ctest-log/log-mg-job-115009634572.log"),
    )]);
    let now = Utc
        .with_ymd_and_hms(2026, 10, 13, 12, 0, 0)
        .single()
        .expect("time");
    // The Linux job failed too, but is not required: one record.
    let causes = cause_records(&target, &logs, "Generous-Corp/pulp", Some(10_154), now);
    assert_eq!(causes.len(), 1);
    assert_eq!(
        causes[0].signature,
        "pulp.vellum-closure-external-input-negative"
    );
    assert_eq!(causes[0].pr, Some(10_154));
    assert_eq!(causes[0].named_at.as_deref(), Some("2026-10-13T12:00:00Z"));
    let doc = diagnose::build(
        &target.jobs,
        &logs,
        &target.required,
        &Context::new(),
        diagnose::DEFAULT_MAX_BYTES,
    );
    let payload = annotated_payload(
        &doc,
        &target,
        &Tree::default(),
        &logs,
        "Generous-Corp/pulp",
        Some(10_154),
        now,
    );
    let text = payload.output.text.expect("records in output.text");
    assert!(text.starts_with("ci.cause/v1 records"));
    let record: cause::CiCause =
        serde_json::from_str(text.lines().nth(1).expect("a record")).expect("record");
    assert_eq!(record, causes[0]);
}
