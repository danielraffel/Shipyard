//! Jobs GitHub never gave a runner, on three recorded Generous-Corp/vellum
//! shapes (read back with `ghread`, trimmed to the fields the stall reads):
//!
//! * `mq_stall_vellum_825.json`, 2026-11-28T04:55Z: the queue head #825's
//!   run 46104476461 had job 140854026289 queued with runner id 0 since
//!   03:46:57 while job 140859201898 of #791's run 46106139411 (created
//!   04:08:34) started on `m5studio-vellum-gate-01-19987-181` at 04:11:24.
//!   The same-second sibling 140854029336 (#769, started 03:51:50) is a batch
//!   sibling and never a witness;
//! * `mq_stall_vellum_825_batch_sibling.json`, 08:00Z, a negative: head job
//!   140908713155 (created 07:38:19) waited while only its batch sibling
//!   140908717862 (created 07:38:21) had started; the head got a runner at
//!   08:10:19 and #825 merged at 09:03:46 unaided;
//! * `mq_stall_vellum_pr_jobs.json`, 09:29Z: seven approved pull requests'
//!   `gpu-macos-arm64` jobs queued from 05:12Z while job 140898811001 (run
//!   46118904930, created 06:56:33) started at 09:05:16 and completed.
use std::cell::RefCell;
use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::*;
use crate::app::merge_steward_cmd::mq_stall::{self, Detection, Kind};
use crate::merge_steward::mq_stall::{MqStallMode, MqStallPolicy};

const REPO: &str = "Generous-Corp/vellum";
const G825: &str = "430728e9c997d53d71f6255dc26a3c76ea076131";
const G769: &str = "14817233736013cf383caf8480bac78d6cb5e7a0";
const G791: &str = "a616c7b8a01fbee43478d69b51ceea89cad603b1";
const RUN_825: u64 = 46_104_476_461;
const JOB_825: u64 = 140_854_026_289;
const RUN_769: u64 = 46_104_477_453;
const JOB_769: u64 = 140_854_029_336;
const RUN_791: u64 = 46_106_139_411;
const JOB_791: u64 = 140_859_201_898;
const WITNESS_PR_RUN: u64 = 46_118_904_930;
const WITNESS_PR_JOB: u64 = 140_898_811_001;

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("time")
        .with_timezone(&Utc)
}

fn fixture(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/app/merge_steward_cmd/tests/fixtures")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).expect("fixture")).expect("json")
}

/// A recorded shape: the census, the workflow listing and each run's jobs,
/// editable before the fake GitHub answers from it.
struct Shape {
    now: DateTime<Utc>,
    census: Vec<StewardRun>,
    workflow_runs: Vec<Value>,
    jobs: BTreeMap<u64, Vec<Value>>,
    /// Paths that answer with an error.
    failing: Vec<String>,
    /// Paths read, in order.
    reads: RefCell<Vec<String>>,
}

impl Shape {
    fn load(name: &str) -> Self {
        let value = fixture(name);
        Self {
            now: at(value["now"].as_str().expect("now")),
            census: value["census"]
                .as_array()
                .expect("census")
                .iter()
                .map(|row| crate::app::merge_steward_cmd::observation::parse_run(row).expect("run"))
                .collect(),
            workflow_runs: value["workflow_runs"].as_array().expect("runs").clone(),
            jobs: value["jobs"]
                .as_object()
                .expect("jobs")
                .iter()
                .map(|(id, jobs)| {
                    (
                        id.parse().expect("run id"),
                        jobs.as_array().expect("jobs").clone(),
                    )
                })
                .collect(),
            failing: Vec::new(),
            reads: RefCell::default(),
        }
    }

    fn job_mut(&mut self, job_id: u64) -> &mut Value {
        self.jobs
            .values_mut()
            .flatten()
            .find(|job| job["id"].as_u64() == Some(job_id))
            .expect("job")
    }

    fn gh(&self, argv: &[String]) -> Result<String, String> {
        let path = argv.last().cloned().unwrap_or_default();
        self.reads.borrow_mut().push(path.clone());
        if self.failing.iter().any(|failing| path.contains(failing)) {
            return Err("HTTP 502".to_owned());
        }
        if path.contains("/actions/workflows/") {
            return Ok(serde_json::json!({
                "total_count": self.workflow_runs.len(),
                "workflow_runs": self.workflow_runs,
            })
            .to_string());
        }
        let run_id = path
            .split("/actions/runs/")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .and_then(|id| id.parse::<u64>().ok())
            .ok_or_else(|| format!("unexpected read {path}"))?;
        let jobs = self.jobs.get(&run_id).cloned().unwrap_or_default();
        Ok(serde_json::json!({"total_count": jobs.len(), "jobs": jobs}).to_string())
    }

    fn read_jobs_of(&self, run_id: u64) -> bool {
        self.reads
            .borrow()
            .iter()
            .any(|path| path.contains(&format!("/actions/runs/{run_id}/jobs")))
    }
}

/// An open pull request; `approved` puts a green `review-verdict` on its
/// head, `gpu_run` a queued required `gpu-macos-arm64` check from that run.
fn pr(
    number: u64,
    head: &str,
    position: Option<u64>,
    approved: bool,
    gpu_run: Option<u64>,
) -> ObservedPr {
    let mut rollup = Vec::new();
    if approved {
        rollup.push(serde_json::json!({
            "__typename": "CheckRun", "name": "review-verdict", "status": "COMPLETED",
            "conclusion": "SUCCESS", "completedAt": "2026-11-28T05:00:00Z",
        }));
    }
    if let Some(run) = gpu_run {
        rollup.push(serde_json::json!({
            "__typename": "CheckRun", "name": "gpu-macos-arm64", "status": "QUEUED",
            "conclusion": null,
            "detailsUrl": format!("https://github.com/{REPO}/actions/runs/{run}/job/1"),
        }));
    }
    let positions = position
        .map(|position| BTreeMap::from([(number, position)]))
        .unwrap_or_default();
    parse_pr(
        &serde_json::json!({
            "id": format!("PR_{number}"),
            "number": number,
            "state": "OPEN",
            "isDraft": false,
            "baseRefName": "main",
            "headRefOid": head,
            "headRefName": format!("branch-{number}"),
            "mergeStateStatus": "BLOCKED",
            "autoMergeRequest": null,
            "labels": [],
            "statusCheckRollup": rollup,
        }),
        &positions,
    )
    .expect("pr")
}

fn required() -> Vec<RequiredCheck> {
    ["gpu-macos-arm64", "review-verdict"]
        .iter()
        .map(|context| RequiredCheck {
            context: (*context).to_owned(),
            app_id: None,
        })
        .collect()
}

fn observation(prs: Vec<ObservedPr>, runs: Vec<StewardRun>) -> RepoObservation {
    let mut observation = observation_for(prs[0].clone(), true);
    observation.repo = REPO.to_owned();
    observation.required_checks = required();
    observation.prs = prs;
    observation.runs = runs;
    observation
}

/// The 04:55Z queue: #825 head, #769, #791.
fn queue_825(shape: &Shape) -> RepoObservation {
    let mut observation = observation(
        vec![
            pr(825, &"8".repeat(40), Some(1), true, None),
            pr(769, &"7".repeat(40), Some(2), true, None),
            pr(791, &"9".repeat(40), Some(3), true, None),
        ],
        shape.census.clone(),
    );
    observation.merge_group_heads = BTreeMap::from([
        (825, G825.to_owned()),
        (769, G769.to_owned()),
        (791, G791.to_owned()),
    ]);
    observation
}

fn detect(shape: &Shape, observation: &RepoObservation, now: DateTime<Utc>) -> Detection {
    mq_stall::detect(
        &|argv: &[String]| shape.gh(argv),
        observation,
        Some(crate::merge_steward::DEFAULT_APPROVAL_CONTEXT),
        20,
        now,
    )
}

#[test]
fn the_825_shape_is_a_queue_head_stall_with_the_791_witness() {
    let shape = Shape::load("mq_stall_vellum_825.json");
    let detection = detect(&shape, &queue_825(&shape), shape.now);
    assert!(detection.unread.is_none(), "{detection:?}");
    assert_eq!(detection.stalls.len(), 1, "{detection:?}");
    let stall = &detection.stalls[0];
    assert_eq!(stall.kind, Kind::MergeQueue);
    assert_eq!(
        (stall.pr, stall.run_id, stall.job_id),
        (825, RUN_825, JOB_825)
    );
    // Not #769's same-second batch sibling: #791's job, 11.6 minutes later.
    assert_eq!(
        (stall.witness_run_id, stall.witness_job_id),
        (RUN_791, JOB_791)
    );
    assert_eq!(
        stall.witness_runner.as_deref(),
        Some("m5studio-vellum-gate-01-19987-181")
    );
    assert_eq!(stall.token(), "#825:run:46104476461:job:140854026289:68m");
    // Jobs are read once per pass: the stalled run, the listing, #769's run,
    // the witness run.
    assert_eq!(detection.reads, 4, "{:?}", shape.reads.borrow());
}

/// The 07:38Z shape: only a batch sibling had a runner, and the head was
/// served 32 minutes in and merged by itself.
#[test]
fn a_batch_sibling_taking_the_free_runner_is_not_a_witness() {
    let shape = Shape::load("mq_stall_vellum_825_batch_sibling.json");
    let mut observation = observation(
        vec![
            pr(825, &"8".repeat(40), Some(1), true, None),
            pr(837, &"3".repeat(40), Some(2), true, None),
            pr(816, &"6".repeat(40), Some(3), true, None),
        ],
        shape.census.clone(),
    );
    observation.merge_group_heads = BTreeMap::from([
        (825, "a563a7a70457181faf57d0b170a9e80344a7e257".to_owned()),
        (816, "3d4f2d17399052076984888ee8c959d9f2a1c1ed".to_owned()),
    ]);
    let detection = detect(&shape, &observation, shape.now);
    assert!(detection.unread.is_none(), "{detection:?}");
    assert!(detection.stalls.is_empty(), "{detection:?}");
    // The same shape with a later witness would count: the margin is the guard.
    let mut later = Shape::load("mq_stall_vellum_825_batch_sibling.json");
    later.job_mut(140_908_717_862)["created_at"] = "2026-11-28T07:43:30Z".into();
    assert_eq!(detect(&later, &observation, later.now).stalls.len(), 1);
}

#[test]
fn a_full_fleet_with_no_newer_started_job_is_not_a_stall() {
    let mut shape = Shape::load("mq_stall_vellum_825.json");
    // Nothing newer with these labels got a runner.
    for job in [JOB_769, 140_859_201_898] {
        let job = shape.job_mut(job);
        job["status"] = "queued".into();
        job["conclusion"] = Value::Null;
        job["runner_id"] = 0.into();
        job["runner_name"] = "".into();
    }
    let detection = detect(&shape, &queue_825(&shape), shape.now);
    assert!(detection.stalls.is_empty(), "{detection:?}");
    assert!(
        detection
            .notes
            .iter()
            .any(|note| note.contains("no newer job with its labels")),
        "{detection:?}"
    );
}

#[test]
fn a_stalled_job_with_no_labels_is_never_a_stall() {
    let mut shape = Shape::load("mq_stall_vellum_825.json");
    shape.job_mut(JOB_825)["labels"] = serde_json::json!([]);
    assert!(
        detect(&shape, &queue_825(&shape), shape.now)
            .stalls
            .is_empty()
    );
}

#[test]
fn a_run_off_the_heads_current_group_is_never_judged() {
    let shape = Shape::load("mq_stall_vellum_825.json");
    let mut observation = queue_825(&shape);
    // #825's queue entry moved to a new group; the old group's run lingers.
    observation.merge_group_heads.insert(825, "c".repeat(40));
    let detection = detect(&shape, &observation, shape.now);
    assert!(detection.stalls.is_empty(), "{detection:?}");
    assert!(!shape.read_jobs_of(RUN_825), "{:?}", shape.reads.borrow());
}

#[test]
fn pull_request_targets_are_read_only_when_their_knob_is_on() {
    let shape = Shape::load("mq_stall_vellum_pr_jobs.json");
    let detection = mq_stall::detect(
        &|argv: &[String]| shape.gh(argv),
        &pr_jobs(&shape),
        None,
        20,
        shape.now,
    );
    assert!(detection.stalls.is_empty(), "{detection:?}");
    assert!(
        shape.reads.borrow().is_empty(),
        "{:?}",
        shape.reads.borrow()
    );
}

#[test]
fn a_witness_with_fewer_labels_does_not_count() {
    let mut shape = Shape::load("mq_stall_vellum_825.json");
    for job in [JOB_769, 140_859_201_898] {
        shape.job_mut(job)["labels"] = serde_json::json!(["self-hosted", "macOS", "ARM64"]);
    }
    assert!(
        detect(&shape, &queue_825(&shape), shape.now)
            .stalls
            .is_empty()
    );
}

#[test]
fn a_non_head_entry_is_never_judged() {
    let shape = Shape::load("mq_stall_vellum_825.json");
    let mut observation = queue_825(&shape);
    // #769 is the head now; #825's stalled run belongs to a non-head entry.
    for pr in &mut observation.prs {
        pr.fact.queue_position = match pr.fact.number {
            769 => Some(1),
            791 => Some(2),
            _ => Some(3),
        };
    }
    let detection = detect(&shape, &observation, shape.now);
    assert!(detection.stalls.is_empty(), "{detection:?}");
    assert!(!shape.read_jobs_of(RUN_825), "{:?}", shape.reads.borrow());
}

#[test]
fn a_job_with_a_runner_is_never_a_stall() {
    let mut shape = Shape::load("mq_stall_vellum_825.json");
    shape.job_mut(JOB_825)["runner_id"] = 35_831.into();
    assert!(
        detect(&shape, &queue_825(&shape), shape.now)
            .stalls
            .is_empty()
    );
    let mut named = Shape::load("mq_stall_vellum_825.json");
    named.job_mut(JOB_825)["runner_name"] = "studio-vellum-gate-01".into();
    assert!(
        detect(&named, &queue_825(&named), named.now)
            .stalls
            .is_empty()
    );
}

#[test]
fn under_the_threshold_nothing_is_read() {
    let shape = Shape::load("mq_stall_vellum_825.json");
    let detection = detect(&shape, &queue_825(&shape), at("2026-11-28T04:06:00Z"));
    assert!(detection.stalls.is_empty(), "{detection:?}");
    assert!(
        shape.reads.borrow().is_empty(),
        "{:?}",
        shape.reads.borrow()
    );
    // The run is old enough but the job is not: read, not a stall.
    let mut young = Shape::load("mq_stall_vellum_825.json");
    young.job_mut(JOB_825)["created_at"] = "2026-11-28T04:40:00Z".into();
    assert!(
        detect(&young, &queue_825(&young), young.now)
            .stalls
            .is_empty()
    );
}

#[test]
fn another_job_of_the_run_in_progress_holds_the_verdict() {
    let mut shape = Shape::load("mq_stall_vellum_825.json");
    shape.job_mut(140_854_026_055)["status"] = "in_progress".into();
    let detection = detect(&shape, &queue_825(&shape), shape.now);
    assert!(detection.stalls.is_empty(), "{detection:?}");
}

#[test]
fn an_incomplete_read_decides_nothing() {
    for failing in [
        format!("/actions/runs/{RUN_825}/jobs"),
        "/actions/workflows/".to_owned(),
        format!("/actions/runs/{RUN_769}/jobs"),
    ] {
        let mut shape = Shape::load("mq_stall_vellum_825.json");
        shape.failing.push(failing.clone());
        let detection = detect(&shape, &queue_825(&shape), shape.now);
        assert!(detection.stalls.is_empty(), "{failing}: {detection:?}");
        assert!(detection.unread.is_some(), "{failing}: {detection:?}");
    }
    // A page that may not hold every job is refused like a failed read.
    let partial = |argv: &[String]| -> Result<String, String> {
        let path = argv.last().cloned().unwrap_or_default();
        if path.contains(&format!("/actions/runs/{RUN_825}/jobs")) {
            return Ok(r#"{"total_count":120,"jobs":[]}"#.to_owned());
        }
        Ok(r#"{"total_count":0,"jobs":[],"workflow_runs":[]}"#.to_owned())
    };
    let shape = Shape::load("mq_stall_vellum_825.json");
    let detection = mq_stall::detect(
        &partial,
        &queue_825(&shape),
        Some("review-verdict"),
        20,
        shape.now,
    );
    assert!(detection.unread.is_some(), "{detection:?}");
}

/// Approved PR heads of the 09:29Z shape: each with its queued GPU run.
fn pr_jobs(shape: &Shape) -> RepoObservation {
    let prs = shape
        .census
        .iter()
        .map(|run| {
            pr(
                run.pull_request_number.expect("pr"),
                &run.head_sha,
                None,
                true,
                Some(run.id),
            )
        })
        .collect::<Vec<_>>();
    observation(prs, shape.census.clone())
}

#[test]
fn approved_pr_heads_with_old_queued_gpu_jobs_are_pr_stalls() {
    let shape = Shape::load("mq_stall_vellum_pr_jobs.json");
    let detection = detect(&shape, &pr_jobs(&shape), shape.now);
    assert!(detection.unread.is_none(), "{detection:?}");
    let stalled = detection
        .stalls
        .iter()
        .map(|stall| stall.pr)
        .collect::<Vec<_>>();
    // Over 20 minutes old and created at least 5 minutes before the 06:56:33
    // witness; #833's job (06:54:10) is too close to it.
    assert_eq!(stalled, vec![842, 843, 844], "{detection:?}");
    assert!(
        detection
            .stalls
            .iter()
            .all(|stall| stall.kind == Kind::PullRequest
                && stall.witness_run_id == WITNESS_PR_RUN
                && stall.witness_job_id == WITNESS_PR_JOB)
    );
    // The witness run had completed: only the workflow listing names it.
    assert!(!shape.census.iter().any(|run| run.id == WITNESS_PR_RUN));
    assert_eq!(
        detection.stalls[0].token(),
        "#842:run:46111057074:job:140874457840:257m"
    );
}

#[test]
fn an_unapproved_or_draft_pr_is_not_a_target() {
    let shape = Shape::load("mq_stall_vellum_pr_jobs.json");
    let mut observation = pr_jobs(&shape);
    observation.prs = observation
        .prs
        .iter()
        .map(|row| pr(row.fact.number, &row.fact.head_sha, None, false, Some(0)))
        .collect();
    let detection = detect(&shape, &observation, shape.now);
    assert!(detection.stalls.is_empty() && shape.reads.borrow().is_empty());
    let mut drafts = pr_jobs(&shape);
    for row in &mut drafts.prs {
        row.fact.draft = true;
    }
    assert!(detect(&shape, &drafts, shape.now).stalls.is_empty());
}

#[test]
fn a_pr_job_that_produces_no_required_check_is_not_a_stall() {
    let shape = Shape::load("mq_stall_vellum_pr_jobs.json");
    let mut observation = pr_jobs(&shape);
    observation.required_checks = vec![RequiredCheck {
        context: "review-verdict".to_owned(),
        app_id: None,
    }];
    observation.prs = observation
        .prs
        .iter()
        .map(|row| pr(row.fact.number, &row.fact.head_sha, None, true, None))
        .collect();
    let detection = detect(&shape, &observation, shape.now);
    assert!(detection.stalls.is_empty(), "{detection:?}");
}

fn policy(mode: MqStallMode, pr_mode: MqStallMode) -> MqStallPolicy {
    MqStallPolicy {
        mode,
        pr_mode,
        ..MqStallPolicy::default()
    }
}

fn stalled_825() -> (Shape, Detection) {
    let shape = Shape::load("mq_stall_vellum_825.json");
    let detection = detect(&shape, &queue_825(&shape), shape.now);
    assert_eq!(detection.stalls.len(), 1);
    (shape, detection)
}

#[test]
fn off_reports_the_stall_and_shadow_adds_would_cancel() {
    let (_, detection) = stalled_825();
    let off = mq_stall::status(&MqStallPolicy::default(), detection.clone());
    assert_eq!(
        off.summary.mq_stall,
        vec!["#825:run:46104476461:job:140854026289:68m"]
    );
    assert!(off.actions.is_empty() && off.summary.act.is_empty());
    let shadow = mq_stall::status(&policy(MqStallMode::Shadow, MqStallMode::Off), detection);
    assert_eq!(
        shadow.summary.act,
        vec!["would_cancel:#825:run:46104476461"]
    );
    assert_eq!(shadow.actions[0].outcome, "would_cancel");
    assert!(shadow.errors().is_empty() && shadow.summary.errors.is_empty());
}

#[test]
fn an_unread_detection_reports_no_would_cancel_and_is_a_repository_error() {
    let (_, mut detection) = stalled_825();
    detection.unread = Some("run 1 jobs: HTTP 502".to_owned());
    let status = mq_stall::status(&policy(MqStallMode::Shadow, MqStallMode::Shadow), detection);
    assert!(status.actions.is_empty() && status.summary.act.is_empty());
    assert_eq!(status.summary.errors, vec!["unread"]);
    assert!(
        status.errors()[0].contains("HTTP 502"),
        "{:?}",
        status.errors()
    );
}

#[test]
fn the_queue_and_pr_knobs_are_separate() {
    let shape = Shape::load("mq_stall_vellum_pr_jobs.json");
    let detection = detect(&shape, &pr_jobs(&shape), shape.now);
    let queue_only = mq_stall::status(
        &policy(MqStallMode::Shadow, MqStallMode::Off),
        detection.clone(),
    );
    assert_eq!(queue_only.summary.pr_stall.len(), 3);
    assert!(queue_only.summary.act.is_empty());
    let pr = mq_stall::status(&policy(MqStallMode::Off, MqStallMode::Shadow), detection);
    assert_eq!(pr.summary.act.len(), 3);
    assert!(pr.summary.mq_stall.is_empty());
}

#[test]
fn the_policy_reads_from_the_base_config_on_a_merge_queue_base_only() {
    use crate::merge_steward::EjectionGuards;
    let table: toml::Table = toml::from_str(
        "[auto_merge]\nmq_stall_recover = \"shadow\"\npr_stall_recover = \"apply\"\n",
    )
    .expect("toml");
    let queued = EjectionGuards::from_table(&table, true).mq_stall;
    assert_eq!(
        (queued.mode, queued.pr_mode),
        (MqStallMode::Shadow, MqStallMode::Shadow)
    );
    assert!(queued.error.is_some());
    assert_eq!(
        EjectionGuards::from_table(&table, false).mq_stall,
        MqStallPolicy::default()
    );
    assert_eq!(
        EjectionGuards::for_base(true).mq_stall.mode,
        MqStallMode::Off
    );
}

#[test]
fn malformed_runner_fields_or_labels_are_unreadable_not_no_runner() {
    let row = |patch: Value| {
        let mut row = serde_json::json!({
            "id": JOB_825, "run_id": RUN_825, "name": "gpu-macos-arm64", "status": "queued",
            "created_at": "2026-11-28T03:46:57Z", "started_at": "2026-11-28T03:46:57Z",
            "runner_id": 0, "runner_name": "", "labels": ["self-hosted", "macOS"],
        });
        if let (Some(row), Some(patch)) = (row.as_object_mut(), patch.as_object()) {
            for (key, value) in patch {
                row.insert(key.clone(), value.clone());
            }
        }
        row
    };
    assert!(
        mq_stall::parse_job(&row(serde_json::json!({})))
            .expect("clean")
            .waiting()
    );
    assert!(
        mq_stall::parse_job(&row(
            serde_json::json!({"runner_id": null, "runner_name": null})
        ))
        .is_ok()
    );
    for bad in [
        serde_json::json!({"runner_id": "35831"}),
        serde_json::json!({"runner_id": -1}),
        serde_json::json!({"runner_name": 7}),
        serde_json::json!({"labels": ["self-hosted", 1]}),
        serde_json::json!({"labels": "self-hosted"}),
    ] {
        assert!(mq_stall::parse_job(&row(bad.clone())).is_err(), "{bad}");
    }
    // In a pass, the malformed stalled job decides nothing.
    let mut shape = Shape::load("mq_stall_vellum_825.json");
    shape.job_mut(JOB_825)["runner_id"] = "35831".into();
    let detection = detect(&shape, &queue_825(&shape), shape.now);
    assert!(
        detection.stalls.is_empty() && detection.unread.is_some(),
        "{detection:?}"
    );
}

fn job_row() -> Value {
    serde_json::json!({
        "id": JOB_825, "run_id": RUN_825, "name": "gpu-macos-arm64", "status": "queued",
        "conclusion": null, "created_at": "2026-11-28T03:46:57Z",
        "started_at": "2026-11-28T03:46:57Z", "runner_id": 0, "runner_name": "",
        "labels": ["self-hosted"],
    })
}

/// Job fields outside GitHub's documented values are unreadable.
#[test]
fn job_fields_outside_their_closed_sets_are_unreadable() {
    let base = job_row();
    let with = |key: &str, value: Value| {
        let mut row = base.clone();
        row[key] = value;
        row
    };
    assert!(mq_stall::parse_job(&base).is_ok());
    for status in mq_stall::JOB_STATUSES {
        assert!(
            mq_stall::parse_job(&with("status", status.into())).is_ok(),
            "{status}"
        );
    }
    for conclusion in mq_stall::JOB_CONCLUSIONS {
        assert!(
            mq_stall::parse_job(&with("conclusion", conclusion.into())).is_ok(),
            "{conclusion}"
        );
    }
    let table: Vec<(&str, Value)> = vec![
        ("name", Value::Null),
        ("name", "".into()),
        ("name", 7.into()),
        ("id", Value::Null),
        ("id", 0.into()),
        ("run_id", Value::Null),
        ("run_id", 0.into()),
        ("run_id", "46104476461".into()),
        ("status", "bogus".into()),
        ("status", "Queued".into()),
        ("status", Value::Null),
        ("status", 3.into()),
        ("conclusion", "weird".into()),
        ("conclusion", 5.into()),
        ("created_at", "yesterday".into()),
        ("created_at", 5.into()),
        ("started_at", "x".into()),
        ("runner_id", "35831".into()),
        ("runner_name", 7.into()),
        ("labels", serde_json::json!(["self-hosted", 1])),
    ];
    for (key, value) in &table {
        assert!(
            mq_stall::parse_job(&with(key, value.clone())).is_err(),
            "{key} = {value}"
        );
    }
}

/// A listing is accepted only when it is whole and self-consistent.
#[test]
fn job_listings_are_validated_before_they_decide_anything() {
    let now = at("2026-11-28T04:55:00Z");
    let job = |id: u64, patch: &[(&str, Value)]| {
        let mut row = job_row();
        row["id"] = id.into();
        for (key, value) in patch {
            row[*key] = value.clone();
        }
        row
    };
    let listing = |total: usize, jobs: Vec<Value>| {
        let answer = serde_json::json!({"total_count": total, "jobs": jobs}).to_string();
        mq_stall::read_jobs(&move |_: &[String]| Ok(answer.clone()), REPO, RUN_825, now)
    };
    assert_eq!(
        listing(2, vec![job(1, &[]), job(2, &[])])
            .expect("clean")
            .len(),
        2
    );
    let bad: Vec<(&str, usize, Vec<Value>)> = vec![
        ("duplicate id", 2, vec![job(1, &[]), job(1, &[])]),
        // Two copies, and a total that matches the distinct count.
        (
            "duplicate id, total of one",
            1,
            vec![job(1, &[]), job(1, &[])],
        ),
        (
            "fewer distinct than total",
            3,
            vec![job(1, &[]), job(2, &[])],
        ),
        ("more than total", 1, vec![job(1, &[]), job(2, &[])]),
        (
            "another run's job",
            1,
            vec![job(1, &[("run_id", 46_104_477_453u64.into())])],
        ),
        (
            "created in the future",
            1,
            vec![job(1, &[("created_at", "2026-11-29T04:55:00Z".into())])],
        ),
        (
            "started in the future",
            1,
            vec![job(1, &[("started_at", "2026-11-28T05:30:00Z".into())])],
        ),
        (
            "started before created",
            1,
            vec![job(1, &[("started_at", "2026-11-28T03:40:00Z".into())])],
        ),
        (
            "unknown state",
            1,
            vec![job(1, &[("status", "paused".into())])],
        ),
    ];
    for (what, total, jobs) in bad {
        assert!(listing(total, jobs).is_err(), "{what}");
    }
    let no_total = serde_json::json!({"jobs": [job(1, &[])]}).to_string();
    assert!(
        mq_stall::read_jobs(
            &move |_: &[String]| Ok(no_total.clone()),
            REPO,
            RUN_825,
            now
        )
        .is_err()
    );
}

/// A witness from tomorrow, or one started before it was created, is not
/// evidence: the listing that carries it is unread.
#[test]
fn a_witness_with_impossible_times_decides_nothing() {
    for (key, value) in [
        ("created_at", "2026-11-29T04:08:34Z"),
        ("started_at", "2026-11-29T04:11:24Z"),
        ("started_at", "2026-11-28T04:00:00Z"),
    ] {
        let mut shape = Shape::load("mq_stall_vellum_825.json");
        shape.job_mut(JOB_791)[key] = value.into();
        let detection = detect(&shape, &queue_825(&shape), shape.now);
        assert!(detection.stalls.is_empty(), "{key}={value}: {detection:?}");
        assert!(detection.unread.is_some(), "{key}={value}");
    }
}

/// A required check names a run, not every job in it. #842's run with a
/// required `gpu-macos-arm64` job that already passed and an unrelated job
/// still queued is not a stall; the queued job produces no required check.
#[test]
fn an_unrelated_queued_job_in_a_run_with_a_required_job_is_not_a_stall() {
    const RUN_842: u64 = 46_111_057_074;
    const REQUIRED_JOB: u64 = 140_874_457_840;
    const OTHER_JOB: u64 = 140_874_457_999;
    let mut shape = Shape::load("mq_stall_vellum_pr_jobs.json");
    let required = shape.job_mut(REQUIRED_JOB);
    required["status"] = "completed".into();
    required["conclusion"] = "success".into();
    required["runner_id"] = 35_840.into();
    required["runner_name"] = "studio-vellum-gate-01".into();
    required["started_at"] = "2026-11-28T05:13:00Z".into();
    required["check_run_url"] =
        format!("https://api.github.com/repos/{REPO}/check-runs/{REQUIRED_JOB}").into();
    let mut other = shape.job_mut(REQUIRED_JOB).clone();
    other["id"] = OTHER_JOB.into();
    other["name"] = "docs-preview".into();
    other["status"] = "queued".into();
    other["conclusion"] = Value::Null;
    other["runner_id"] = 0.into();
    other["runner_name"] = "".into();
    other["started_at"] = other["created_at"].clone();
    other["check_run_url"] =
        format!("https://api.github.com/repos/{REPO}/check-runs/{OTHER_JOB}").into();
    shape.jobs.get_mut(&RUN_842).expect("run").push(other);
    let head = shape
        .census
        .iter()
        .find(|run| run.id == RUN_842)
        .expect("run")
        .head_sha
        .clone();
    let row = parse_pr(
        &serde_json::json!({
            "id": "PR_842", "number": 842, "state": "OPEN", "isDraft": false,
            "baseRefName": "main", "headRefOid": head, "headRefName": "branch-842",
            "mergeStateStatus": "BLOCKED", "autoMergeRequest": null, "labels": [],
            "statusCheckRollup": [
                {"__typename": "CheckRun", "name": "review-verdict", "status": "COMPLETED",
                 "conclusion": "SUCCESS", "completedAt": "2026-11-28T05:00:00Z"},
                {"__typename": "CheckRun", "name": "gpu-macos-arm64", "status": "COMPLETED",
                 "conclusion": "SUCCESS", "completedAt": "2026-11-28T06:00:00Z",
                 "detailsUrl": format!("https://github.com/{REPO}/actions/runs/{RUN_842}/job/{REQUIRED_JOB}")},
            ],
        }),
        &BTreeMap::new(),
    )
    .expect("pr");
    let runs = shape
        .census
        .iter()
        .filter(|run| run.id == RUN_842)
        .cloned()
        .collect::<Vec<_>>();
    let observation = observation(vec![row], runs);
    let detection = detect(&shape, &observation, shape.now);
    assert!(detection.unread.is_none(), "{detection:?}");
    assert!(detection.stalls.is_empty(), "{detection:?}");
    assert!(
        detection
            .notes
            .iter()
            .any(|note| note.contains(&format!("job {OTHER_JOB}"))
                && note.contains("no required check")),
        "{detection:?}"
    );
}

fn run_row(id: u64, workflow_id: u64, status: &str) -> Value {
    serde_json::json!({
        "id": id, "workflow_id": workflow_id, "run_attempt": 1,
        "name": "Locked macOS GPU proof", "head_sha": G825,
        "head_branch": "gh-readonly-queue/main/pr-825-x", "status": status,
        "conclusion": null, "event": "merge_group",
        "created_at": "2026-11-28T03:46:56Z", "pull_requests": [],
    })
}

/// One fake page of a workflow listing: its `total_count` and rows.
type Page = (Value, Vec<Value>);

/// The workflow listing is read page by page until complete, and refused
/// when it cannot be shown complete and consistent.
#[test]
fn workflow_run_listings_are_paged_and_validated() {
    const WF: u64 = 318_592_245;
    let since = at("2026-11-28T03:46:57Z");
    // pages: (total_count on that page, rows on that page)
    let read = |pages: Vec<Page>| {
        let pages = RefCell::new(pages.into_iter());
        mq_stall::read_workflow_runs(
            &move |argv: &[String]| {
                let path = argv.last().cloned().unwrap_or_default();
                assert!(path.contains("&page="), "{path}");
                let (total, rows) = pages
                    .borrow_mut()
                    .next()
                    .unwrap_or((Value::Null, Vec::new()));
                Ok(serde_json::json!({"total_count": total, "workflow_runs": rows}).to_string())
            },
            REPO,
            WF,
            since,
        )
    };
    let page = |from: u64, n: u64| {
        (from..from + n)
            .map(|id| run_row(id, WF, "completed"))
            .collect::<Vec<_>>()
    };
    // Complete over two pages.
    let two = read(vec![
        (150.into(), page(1, 100)),
        (150.into(), page(101, 50)),
    ])
    .expect("two pages");
    assert_eq!(two.len(), 150);
    let bad: Vec<(&str, Vec<Page>)> = vec![
        (
            "first page only",
            vec![(150.into(), page(1, 100)), (150.into(), Vec::new())],
        ),
        ("fewer than total", vec![(3.into(), page(1, 2))]),
        ("over the page cap", vec![(501.into(), page(1, 100))]),
        ("no total_count", vec![(Value::Null, page(1, 2))]),
        (
            "total changes between pages",
            vec![(150.into(), page(1, 100)), (151.into(), page(101, 51))],
        ),
        (
            "duplicate across pages",
            vec![(150.into(), page(1, 100)), (150.into(), page(100, 50))],
        ),
        // Two copies of run 1 alongside run 2: the distinct count matches.
        (
            "duplicate within a page",
            vec![(
                2.into(),
                vec![
                    run_row(1, WF, "completed"),
                    run_row(1, WF, "completed"),
                    run_row(2, WF, "completed"),
                ],
            )],
        ),
        (
            "another workflow's run",
            vec![(1.into(), vec![run_row(1, WF + 1, "completed")])],
        ),
        (
            "unknown run status",
            vec![(1.into(), vec![run_row(1, WF, "paused")])],
        ),
        (
            "malformed run",
            vec![(1.into(), vec![serde_json::json!({"id": 1})])],
        ),
    ];
    for (what, pages) in bad {
        assert!(read(pages).is_err(), "{what}");
    }
}

/// In a pass, an incomplete witness listing decides nothing.
#[test]
fn an_incomplete_workflow_listing_decides_nothing() {
    let mut shape = Shape::load("mq_stall_vellum_825.json");
    let extra = run_row(46_200_000_000, 318_592_245, "completed");
    // total_count says one more run than the listing holds.
    shape.workflow_runs.push(extra);
    let listing = shape.workflow_runs.clone();
    let short = listing.len() - 1;
    let observation = queue_825(&shape);
    let detection = mq_stall::detect(
        &|argv: &[String]| {
            let path = argv.last().cloned().unwrap_or_default();
            if path.contains("/actions/workflows/") {
                return Ok(serde_json::json!({
                    "total_count": listing.len(),
                    "workflow_runs": listing[..short],
                })
                .to_string());
            }
            shape.gh(argv)
        },
        &observation,
        Some(crate::merge_steward::DEFAULT_APPROVAL_CONTEXT),
        20,
        shape.now,
    );
    assert!(detection.stalls.is_empty(), "{detection:?}");
    assert!(detection.unread.is_some(), "{detection:?}");
}

/// A listing over the page cap is refused on its first page, without
/// reading the rest.
#[test]
fn a_workflow_listing_over_the_page_cap_is_refused_at_once() {
    let calls = RefCell::new(0u32);
    let rows = (1..=100)
        .map(|id| run_row(id, 318_592_245, "completed"))
        .collect::<Vec<_>>();
    let result = mq_stall::read_workflow_runs(
        &|_: &[String]| {
            *calls.borrow_mut() += 1;
            Ok(serde_json::json!({"total_count": 501, "workflow_runs": rows}).to_string())
        },
        REPO,
        318_592_245,
        at("2026-11-28T03:46:57Z"),
    );
    assert!(result.is_err());
    assert_eq!(*calls.borrow(), 1);
}
