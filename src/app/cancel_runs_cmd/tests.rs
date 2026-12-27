use std::cell::{Cell, RefCell};

use super::*;

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[derive(Default)]
enum CancelResponse {
    #[default]
    Confirmed,
    Lost,
    LostAfterCompletion,
}

#[derive(Default)]
enum RerunResponse {
    #[default]
    Confirmed,
    Lost,
    LostAfterAdvance,
}

/// What else happens while a marked run is read.
#[derive(Default, PartialEq)]
enum Meanwhile {
    #[default]
    Nothing,
    JobStarts,
    HeadMoves,
    MarkerChanges,
}

/// A repository that logs every write, in order.
#[derive(Default)]
struct Fake {
    runs: RefCell<BTreeMap<u64, Run>>,
    jobs: BTreeMap<u64, Vec<Job>>,
    /// Answers of the second and later job reads of a run.
    later_jobs: BTreeMap<u64, Vec<Job>>,
    markers: RefCell<Markers>,
    read_jobs: RefCell<Vec<u64>>,
    writes: RefCell<Vec<String>>,
    cancel_response: CancelResponse,
    refuse_mark: bool,
    lose_mark_reply: bool,
    advance_on_mark: bool,
    rerun_response: RerunResponse,
    meanwhile: Meanwhile,
    read_marked: Cell<bool>,
}

impl RunsGitHub for Fake {
    fn open_head(&self, _number: u64) -> Result<String, String> {
        if self.meanwhile == Meanwhile::HeadMoves && self.read_marked.get() {
            return Ok("b".repeat(40));
        }
        Ok(HEAD.to_owned())
    }

    fn runs(&self, head: &str) -> Result<Vec<Run>, String> {
        let runs = self.runs.borrow();
        Ok(runs
            .values()
            .filter(|run| run.head == head)
            .cloned()
            .collect())
    }

    fn run(&self, run_id: u64) -> Result<Run, String> {
        if marker::holds(&self.markers.borrow(), Some(run_id)) {
            self.read_marked.set(true);
        }
        let runs = self.runs.borrow();
        runs.get(&run_id)
            .cloned()
            .ok_or_else(|| "no run".to_owned())
    }

    fn approval_paths(&self, _: u64) -> Result<Vec<String>, String> {
        Ok(vec![".github/workflows/custom-verdict.yml".to_owned()])
    }

    fn jobs(&self, run: &Run) -> Result<Vec<Job>, String> {
        let run_id = run.id;
        if self.meanwhile == Meanwhile::JobStarts && self.read_marked.get() {
            return Ok(vec![job("macos", "in_progress")]);
        }
        let again = self.read_jobs.borrow().contains(&run_id);
        self.read_jobs.borrow_mut().push(run_id);
        let later = self.later_jobs.get(&run_id).filter(|_| again);
        Ok(later
            .or(self.jobs.get(&run_id))
            .cloned()
            .unwrap_or_default())
    }

    fn markers(&self, _head: &str) -> Result<Markers, String> {
        let mut markers = self.markers.borrow().clone();
        if self.meanwhile == Meanwhile::MarkerChanges && self.read_marked.get() {
            for marker in markers.values_mut().flatten() {
                marker.owner = "someone-else".to_owned();
            }
        }
        Ok(markers)
    }

    fn mark(&self, head: &str, run_id: u64, marker: &Marker) -> Result<(), String> {
        if self.refuse_mark {
            return Err("not the fleet App".to_owned());
        }
        assert_eq!(head, HEAD);
        let word = if marker.active { "active" } else { "lifted" };
        self.writes
            .borrow_mut()
            .push(format!("{word} {run_id} attempt {}", marker.attempt));
        self.markers.borrow_mut().insert(run_id, Ok(marker.clone()));
        if self.advance_on_mark && marker.active {
            self.runs
                .borrow_mut()
                .get_mut(&run_id)
                .expect("run")
                .attempt += 1;
        }
        if self.lose_mark_reply {
            Err("reply lost".to_owned())
        } else {
            Ok(())
        }
    }

    fn cancel(&self, run_id: u64) -> Result<(), String> {
        if !matches!(self.cancel_response, CancelResponse::Confirmed) {
            if matches!(self.cancel_response, CancelResponse::LostAfterCompletion) {
                self.runs
                    .borrow_mut()
                    .insert(run_id, run_of(run_id, "completed", "success", 2));
            }
            return Err("cancel reply lost".to_owned());
        }
        self.writes.borrow_mut().push(format!("cancel {run_id}"));
        Ok(())
    }

    fn rerun(&self, run_id: u64) -> Result<(), String> {
        self.writes.borrow_mut().push(format!("rerun {run_id}"));
        if matches!(self.rerun_response, RerunResponse::LostAfterAdvance) {
            let mut runs = self.runs.borrow_mut();
            let run = runs.get_mut(&run_id).expect("run");
            run.attempt += 1;
            run.status = "queued".to_owned();
            run.conclusion.clear();
        }
        if !matches!(self.rerun_response, RerunResponse::Confirmed) {
            return Err("rerun reply lost".to_owned());
        }
        Ok(())
    }
}

fn run_of(id: u64, status: &str, conclusion: &str, attempt: u64) -> Run {
    Run {
        id,
        name: format!("workflow {id}"),
        head: HEAD.to_owned(),
        path: ".github/workflows/ci.yml".to_owned(),
        event: "pull_request".to_owned(),
        status: status.to_owned(),
        conclusion: conclusion.to_owned(),
        attempt,
    }
}

fn job(name: &str, status: &str) -> Job {
    Job {
        name: name.to_owned(),
        status: status.to_owned(),
    }
}

/// 1 waits, 2 has a job in progress, 3 is the approval check, 4 was cancelled
/// already, 5 passed, 6 waits at an older head.
fn repository() -> Fake {
    let fake = Fake {
        jobs: BTreeMap::from([
            (1, vec![job("lint", "completed"), job("macos", "queued")]),
            (2, vec![job("linux", "queued"), job("macos", "in_progress")]),
            (3, vec![job("setup", "queued")]),
            (6, vec![job("macos", "queued")]),
        ]),
        ..Fake::default()
    };
    fake.runs.borrow_mut().extend([
        (1, run_of(1, "queued", "", 2)),
        (2, run_of(2, "in_progress", "", 1)),
        (
            3,
            Run {
                path: ".github/workflows/custom-verdict.yml".to_owned(),
                ..run_of(3, "queued", "", 1)
            },
        ),
        (4, run_of(4, "completed", "cancelled", 1)),
        (5, run_of(5, "completed", "success", 1)),
        (
            6,
            Run {
                head: "b".repeat(40),
                ..run_of(6, "queued", "", 1)
            },
        ),
    ]);
    fake
}

fn args(runs: &[u64]) -> CancelRunsArgs {
    CancelRunsArgs {
        target: "owner/repo#7".to_owned(),
        runs: runs.to_vec(),
        reason: Some("the release needs a Mac".to_owned()),
        owner: Some("lead".to_owned()),
        hours: 6,
        allow_started: false,
        lift: false,
        dry_run: false,
        json: false,
    }
}

fn marker() -> Marker {
    wanted(&args(&[]), "2026-12-25T04:00:00Z".parse().expect("time")).expect("marker")
}

fn actions(rows: &[Row]) -> Vec<(u64, &str)> {
    rows.iter().map(|row| (row.run_id, row.action)).collect()
}

#[test]
fn without_run_ids_only_the_runs_that_wait_are_cancelled() {
    let fake = repository();
    let rows = cancel(&fake, 7, &args(&[]), &marker()).expect("rows");
    assert_eq!(
        actions(&rows),
        [(1, "cancelled"), (2, "skipped"), (3, "skipped")]
    );
    // The marker comes before the cancel, with the run's own attempt.
    assert_eq!(*fake.writes.borrow(), ["active 1 attempt 2", "cancel 1"]);
}

#[test]
fn a_named_run_is_cancelled_marked_or_refused() {
    let fake = repository();
    let rows = cancel(&fake, 7, &args(&[1, 2, 4, 5, 6, 99]), &marker()).expect("rows");
    assert_eq!(
        actions(&rows),
        [
            (1, "cancelled"),
            (2, "failed"),
            (4, "marked"),
            (5, "failed"),
            (6, "failed"),
            (99, "failed"),
        ]
    );
    assert!(rows[1].detail.contains("macos is in progress"), "{rows:?}");
    assert_eq!(
        *fake.writes.borrow(),
        ["active 1 attempt 2", "cancel 1", "active 4 attempt 1"]
    );

    let fake = repository();
    let started = CancelRunsArgs {
        allow_started: true,
        ..args(&[2])
    };
    let rows = cancel(&fake, 7, &started, &marker()).expect("rows");
    assert_eq!(actions(&rows), [(2, "cancelled")]);
}

#[test]
fn a_cancel_that_does_not_go_through_leaves_no_active_marker() {
    let refused = Fake {
        cancel_response: CancelResponse::LostAfterCompletion,
        ..repository()
    };
    // The job started while the marker was written.
    let started = Fake {
        later_jobs: BTreeMap::from([(1, vec![job("macos", "in_progress")])]),
        ..repository()
    };
    // A new attempt that has no jobs yet.
    let no_jobs = Fake {
        later_jobs: BTreeMap::from([(1, vec![])]),
        ..repository()
    };
    let started_last = Fake {
        meanwhile: Meanwhile::JobStarts,
        ..repository()
    };
    for fake in [refused, started, no_jobs, started_last] {
        let rows = cancel(&fake, 7, &args(&[1]), &marker()).expect("rows");
        assert_eq!(actions(&rows), [(1, "failed")]);
        assert_eq!(
            *fake.writes.borrow(),
            ["active 1 attempt 2", "lifted 1 attempt 2"]
        );
    }
}

#[test]
fn a_marker_that_does_not_count_cancels_nothing() {
    let fake = Fake {
        refuse_mark: true,
        ..repository()
    };
    let rows = cancel(&fake, 7, &args(&[1]), &marker()).expect("rows");
    assert_eq!(actions(&rows), [(1, "failed")]);
    assert!(fake.writes.borrow().is_empty());
}

#[test]
fn a_dry_run_writes_nothing() {
    let dry = |runs: &[u64]| CancelRunsArgs {
        dry_run: true,
        ..args(runs)
    };
    let fake = repository();
    fake.markers.borrow_mut().insert(4, Ok(marker()));
    let rows = cancel(&fake, 7, &dry(&[1, 4]), &marker()).expect("rows");
    assert_eq!(actions(&rows), [(1, "would_cancel"), (4, "would_mark")]);
    let rows = lift_all(&fake, 7, &dry(&[])).expect("rows");
    assert_eq!(actions(&rows), [(4, "would_rerun")]);
    assert!(fake.writes.borrow().is_empty());
}

#[test]
fn a_lift_reruns_what_is_still_cancelled_and_ends_the_marker() {
    let fake = repository();
    fake.runs.borrow_mut().extend([
        // Someone re-ran it since; it was cancelled again, not on purpose.
        (7, run_of(7, "completed", "cancelled", 2)),
        // GitHub is still cancelling it.
        (8, run_of(8, "in_progress", "", 1)),
    ]);
    let marked = Marker {
        attempt: 1,
        ..marker()
    };
    let over = Marker {
        active: false,
        ..marked.clone()
    };
    fake.markers.borrow_mut().extend([
        (4, Ok(marked.clone())),
        (5, Ok(over)),
        (7, Ok(marked.clone())),
        (8, Ok(marked)),
    ]);
    let preview = CancelRunsArgs {
        dry_run: true,
        ..args(&[])
    };
    let rows = lift_all(&fake, 7, &preview).expect("rows");
    assert_eq!(
        actions(&rows),
        [(4, "would_rerun"), (7, "would_lift"), (8, "failed")]
    );
    assert!(fake.writes.borrow().is_empty());
    let rows = lift_all(&fake, 7, &args(&[])).expect("rows");
    assert_eq!(actions(&rows), [(4, "rerun"), (7, "lifted"), (8, "failed")]);
    assert_eq!(
        *fake.writes.borrow(),
        ["rerun 4", "lifted 4 attempt 1", "lifted 7 attempt 1"]
    );
    // Lifting again, or lifting what was never marked, is an error.
    let rows = lift_all(&fake, 7, &args(&[4, 1])).expect("rows");
    assert_eq!(actions(&rows), [(4, "failed"), (1, "failed")]);
}

#[test]
fn a_lost_rerun_reply_requires_a_new_attempt_before_lifting() {
    for advance_on_rerun in [false, true] {
        let fake = Fake {
            rerun_response: if advance_on_rerun {
                RerunResponse::LostAfterAdvance
            } else {
                RerunResponse::Lost
            },
            ..repository()
        };
        fake.markers.borrow_mut().insert(4, Ok(marker()));
        let rows = lift_all(&fake, 7, &args(&[4])).expect("rows");
        if advance_on_rerun {
            assert_eq!(actions(&rows), [(4, "rerun")]);
            assert_eq!(*fake.writes.borrow(), ["rerun 4", "lifted 4 attempt 1"]);
        } else {
            assert_eq!(actions(&rows), [(4, "failed")]);
            assert_eq!(*fake.writes.borrow(), ["rerun 4"]);
        }
        assert_eq!(
            marker::holds(&fake.markers(HEAD).expect("markers"), Some(4)),
            !advance_on_rerun
        );
    }
}

#[test]
fn a_lift_does_not_rerun_after_the_head_or_marker_changed() {
    for meanwhile in [Meanwhile::HeadMoves, Meanwhile::MarkerChanges] {
        let fake = Fake {
            meanwhile,
            ..repository()
        };
        fake.markers.borrow_mut().insert(4, Ok(marker()));
        let rows = lift_all(&fake, 7, &args(&[4])).expect("rows");
        assert_eq!(actions(&rows), [(4, "failed")]);
        assert!(fake.writes.borrow().is_empty());
    }
}

#[test]
fn an_unreadable_marker_does_not_authorize_a_rerun() {
    let fake = repository();
    let mut found = Markers::new();
    found.insert(4, Err("garbled".to_owned()));
    *fake.markers.borrow_mut() = found;
    let rows = lift_all(&fake, 7, &args(&[])).expect("rows");
    assert_eq!(actions(&rows), [(4, "failed")]);
    assert!(fake.writes.borrow().is_empty());
}

#[test]
fn bulk_requires_a_queued_job_on_both_reads() {
    for jobs in [
        vec![job("CI", "pending")],
        vec![],
        vec![job("CI", "completed")],
    ] {
        let mut initial = repository();
        initial.jobs.insert(1, jobs.clone());
        let rows = cancel(&initial, 7, &args(&[]), &marker()).expect("rows");
        assert_eq!(actions(&rows)[0], (1, "skipped"));
        assert!(initial.writes.borrow().is_empty());

        let mut later = repository();
        later.later_jobs.insert(1, jobs);
        let rows = cancel(&later, 7, &args(&[]), &marker()).expect("rows");
        assert_eq!(actions(&rows)[0], (1, "failed"));
        assert_eq!(
            *later.writes.borrow(),
            ["active 1 attempt 2", "lifted 1 attempt 2"]
        );
    }
}

#[test]
fn a_new_attempt_is_never_cancelled_under_the_old_marker() {
    let fake = Fake {
        advance_on_mark: true,
        ..repository()
    };
    let started = CancelRunsArgs {
        allow_started: true,
        ..args(&[1])
    };
    let rows = cancel(&fake, 7, &started, &marker()).expect("rows");
    assert_eq!(actions(&rows), [(1, "failed")]);
    assert_eq!(
        *fake.writes.borrow(),
        ["active 1 attempt 2", "lifted 1 attempt 2"]
    );
}

#[test]
fn a_lost_marker_reply_is_reconciled_before_cancelling() {
    let fake = Fake {
        lose_mark_reply: true,
        ..repository()
    };
    let rows = cancel(&fake, 7, &args(&[1]), &marker()).expect("rows");
    assert_eq!(actions(&rows), [(1, "cancelled")]);
    assert_eq!(*fake.writes.borrow(), ["active 1 attempt 2", "cancel 1"]);
}

#[test]
fn an_ambiguous_cancel_retains_the_confirmed_marker_after_restart() {
    let fake = Fake {
        cancel_response: CancelResponse::Lost,
        ..repository()
    };
    let rows = cancel(&fake, 7, &args(&[1]), &marker()).expect("rows");
    assert!(rows[0].detail.contains("cancel unconfirmed"), "{rows:?}");
    assert_eq!(*fake.writes.borrow(), ["active 1 attempt 2"]);
    assert!(marker::holds(
        &fake.markers(HEAD).expect("markers"),
        Some(1)
    ));

    let restarted = Fake {
        markers: fake.markers,
        runs: fake.runs,
        jobs: fake.jobs,
        ..Fake::default()
    };
    let rows = cancel(&restarted, 7, &args(&[1]), &marker()).expect("rows");
    assert!(
        rows[0].detail.contains("active marker already exists"),
        "{rows:?}"
    );
    let rows = lift_all(&restarted, 7, &args(&[1])).expect("rows");
    assert_eq!(actions(&rows), [(1, "failed")]);
    assert!(restarted.writes.borrow().is_empty());
}

#[test]
fn a_lift_refuses_wrong_head_or_older_attempt() {
    let fake = repository();
    for run in [
        Run {
            head: "b".repeat(40),
            ..run_of(4, "completed", "cancelled", 2)
        },
        run_of(4, "completed", "cancelled", 1),
    ] {
        fake.runs.borrow_mut().insert(4, run);
        let marked = Marker {
            attempt: 2,
            ..marker()
        };
        assert!(lift(&fake, 7, HEAD, 4, &marked, false).is_err());
        assert!(fake.writes.borrow().is_empty());
    }
}

#[test]
fn only_the_fleet_apps_status_is_confirmed() {
    let by = |login: &str| serde_json::json!({"creator": {"login": login}}).to_string();
    assert_eq!(confirm_writer(&by(WRITER)), Ok(()));
    assert!(confirm_writer(&by("octocat")).is_err());
    assert!(confirm_writer(&by("github-actions[bot]")).is_err());
    assert!(confirm_writer("{}").is_err());
}

#[test]
fn jobs_of_a_newer_attempt_are_refused() {
    let listing = |attempts: &[u64]| {
        let jobs: Vec<Value> = attempts
            .iter()
            .map(|attempt| {
                serde_json::json!({"name": "CI", "status": "completed", "run_attempt": attempt})
            })
            .collect();
        serde_json::json!({"total_count": jobs.len(), "jobs": jobs})
    };
    assert_eq!(parse_jobs(&listing(&[1, 2]), 2).expect("jobs").len(), 2);
    assert!(parse_jobs(&listing(&[1, 2]), 1).is_err());
    let unknown = serde_json::json!({
        "total_count": 1, "jobs": [{"name": "CI", "status": "completed"}]
    });
    assert!(parse_jobs(&unknown, 1).is_err());
}

#[test]
fn an_incomplete_listing_is_refused() {
    let page = |total| serde_json::json!({"total_count": total, "jobs": [{}]});
    assert!(listed(&page(1), "jobs").is_ok());
    assert!(listed(&page(2), "jobs").is_err());
    assert!(listed(&page(1), "workflow_runs").is_err());
}

#[test]
fn the_hours_and_the_owner_are_checked() {
    let now = Utc::now();
    assert_eq!(
        wanted(&args(&[]), now).expect("marker").until,
        now + Duration::hours(6)
    );
    for hours in [0, MAX_HOURS + 1] {
        assert!(wanted(&CancelRunsArgs { hours, ..args(&[]) }, now).is_err());
    }
    let spaced = CancelRunsArgs {
        owner: Some("a b".to_owned()),
        ..args(&[])
    };
    assert!(wanted(&spaced, now).is_err());
}
