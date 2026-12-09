//! The autonomy mode as a whole steward pass sees it: the base's
//! `[autonomy]` key, read from the same base-config fetch as every other
//! policy table, and the snapshot `shipyard autonomy status` reads.

use super::*;

/// [`repo_gh`]'s config that answers the base-config read with a 404.
const NOT_FOUND: &str = "__404__";

/// A `gh` stand-in for one empty repository whose base config is `config`.
fn repo_gh(temp: &tempfile::TempDir, calls: &Path, config: &str) -> GitHubActions {
    fake_gh(
        temp,
        &format!(
            r#"
# CONFIG_ERROR: this fixture serves its own base config
printf '%s\n' "$*" >> '{calls}'
case "$*" in
  "api repos/owner/repo") printf '%s' '{{"full_name":"owner/repo","allow_auto_merge":true}}' ;;
  *"rules/branches/main --paginate --slurp"*) printf '%s' '[[]]' ;;
  *"branches/main/protection/required_status_checks"*) printf '%s' '{{"contexts":[],"checks":[]}}' ;;
  *"contents/.shipyard/config.toml?ref=main"*) {config_answer} ;;
  "api graphql "*) printf '%s' '{{"data":{{"repository":{{"mergeQueue":null}}}}}}' ;;
  "pr list "*) printf '%s' '[]' ;;
  *"issues?labels=autonomy:off"*) printf '%s' '{label}' ;;
  *"actions/runs?status="*) printf '%s' '{{"workflow_runs":[]}}' ;;
  *) printf '%s' '{{}}' ;;
esac
"#,
            calls = calls.display(),
            config_answer = if config == NOT_FOUND {
                "echo 'gh: Not Found (HTTP 404)' >&2; exit 1".to_owned()
            } else {
                format!("printf '%s' '{config}'")
            },
            label = if config.contains("LABEL_HIT") {
                "[{\"number\":1}]"
            } else {
                "[]"
            },
        ),
    )
}

pub(super) fn args() -> StewardCommandArgs {
    StewardCommandArgs {
        autonomy: crate::app::merge_steward_cmd::autonomy_pass::Control::default(),
        repos: vec!["owner/repo".to_owned()],
        base: "main".to_owned(),
        opt_out_label: "steward:skip".to_owned(),
        provenance_blocking_labels: default_provenance_blocking_labels(),
        managed_label: MANAGED_LABEL.to_owned(),
        handoff_context: HANDOFF_CONTEXT.to_owned(),
        max_transient_reruns: 1,
        recover_hosted_setup_eviction_priority: false,
        coalesce: true,
        preempt_capacity: true,
        max_preemptions_per_head: 1,
        arm_unqueued: false,
        approval_context: crate::merge_steward::DEFAULT_APPROVAL_CONTEXT.to_owned(),
        wake_owner: false,
        unapproved_dequeue: crate::app::merge_steward_cmd::DequeueMode::Report,
        solo_entry: crate::app::merge_steward_cmd::solo_entry::Settings::default(),
        infra_rerun: crate::app::merge_steward_cmd::InfraRerunMode::Enforce,
        apply: true,
        ledger: None,
        pass_budget: None,
        pass_deadline: None,
        invariants: None,
    }
}

#[test]
fn an_applying_pass_records_the_resolution_status_reads() {
    let temp = tempfile::tempdir().expect("temp");
    let calls = temp.path().join("calls");
    let actions = repo_gh(
        &temp,
        &calls,
        "[autonomy]\nmode = \"shadow\"\nepoch = 2\n[auto_merge]\nred_everywhere = \"off\"\n",
    );
    let control = mutation_control(&temp, "studio", "studio");
    let mut ledger = StewardLedger::default();
    let mut remaining = 0;
    let (report, _) = super::super::steward_repo(
        &actions,
        &args(),
        "owner/repo",
        &temp.path().join("ledger.json"),
        &mut ledger,
        &mut remaining,
        Some(&control),
        &control.global_dir,
        &mut BTreeMap::new(),
        &mut BTreeMap::new(),
    );
    assert!(report.dwell.is_some(), "{:?}", report.errors);
    let snapshot = crate::autonomy::read_status(&control.state_dir, "owner/repo")
        .expect("read")
        .expect("the pass wrote a snapshot");
    let resolution = snapshot.resolution;
    assert_eq!(resolution.config_error, None);
    assert_eq!(resolution.base_key.mode, crate::autonomy::Mode::Shadow);
    assert_eq!(resolution.base_key.epoch, 2);
    let row = |knob: &str| {
        resolution
            .rows
            .iter()
            .find(|row| row.knob == knob)
            .unwrap_or_else(|| panic!("no {knob} row"))
            .clone()
    };
    assert_eq!(
        row("red_everywhere").source,
        crate::autonomy::Source::Explicit
    );
    assert_eq!(row("infra_rerun").effective.as_deref(), Some("enforce"));
    // The resolution rode the pass's one base-config read.
    let config_reads = fs::read_to_string(&calls)
        .expect("calls")
        .lines()
        .filter(|line| line.contains("contents/.shipyard/config.toml"))
        .count();
    assert_eq!(config_reads, 1, "{}", fs::read_to_string(&calls).unwrap());
}

#[test]
fn a_dry_pass_records_nothing() {
    let temp = tempfile::tempdir().expect("temp");
    let calls = temp.path().join("calls");
    let actions = repo_gh(&temp, &calls, "[autonomy]\nmode = \"shadow\"\n");
    let control = mutation_control(&temp, "studio", "studio");
    let mut args = args();
    args.apply = false;
    let mut ledger = StewardLedger::default();
    let mut remaining = 0;
    let _ = super::super::steward_repo(
        &actions,
        &args,
        "owner/repo",
        &temp.path().join("ledger.json"),
        &mut ledger,
        &mut remaining,
        None,
        &control.global_dir,
        &mut BTreeMap::new(),
        &mut BTreeMap::new(),
    );
    assert!(
        crate::autonomy::read_status(&control.state_dir, "owner/repo")
            .expect("read")
            .is_none()
    );
}

/// One applying pass over `config` with the clamp files in the pass's state
/// directory; returns the recorded resolution, the ledger and the calls.
fn clamped_pass(
    config: &str,
    plant: impl FnOnce(&Path),
) -> (crate::autonomy::Resolution, StewardLedger, String) {
    let temp = tempfile::tempdir().expect("temp");
    let calls = temp.path().join("calls");
    let actions = repo_gh(&temp, &calls, config);
    let control = mutation_control(&temp, "studio", "studio");
    plant(&control.state_dir);
    let mut args = args();
    args.autonomy.state_dir = Some(control.state_dir.clone());
    let mut ledger = StewardLedger::default();
    let mut remaining = 0;
    let (report, _) = super::super::steward_repo(
        &actions,
        &args,
        "owner/repo",
        &temp.path().join("ledger.json"),
        &mut ledger,
        &mut remaining,
        Some(&control),
        &control.global_dir,
        &mut BTreeMap::new(),
        &mut BTreeMap::new(),
    );
    assert!(report.dwell.is_some(), "{:?}", report.errors);
    let resolution = crate::autonomy::read_status(&control.state_dir, "owner/repo")
        .expect("read")
        .expect("snapshot")
        .resolution;
    (
        resolution,
        ledger,
        fs::read_to_string(&calls).unwrap_or_default(),
    )
}

fn effective(resolution: &crate::autonomy::Resolution, knob: &str) -> Option<String> {
    resolution
        .rows
        .iter()
        .find(|row| row.knob == knob)
        .and_then(|row| row.effective.clone())
}

const EXPLICIT_ACTS: &str =
    "[auto_merge.dwell]\nact = \"apply\"\n[queue.environment_requeue]\nenabled = true\n";

#[test]
fn a_clamp_on_the_host_lowers_explicit_acts_for_the_pass() {
    let (open, ledger, _) = clamped_pass(EXPLICIT_ACTS, |_| {});
    assert_eq!(effective(&open, "dwell_acts").as_deref(), Some("apply"));
    assert_eq!(
        effective(&open, "environment_requeue").as_deref(),
        Some("true")
    );
    assert_eq!(effective(&open, "infra_rerun").as_deref(), Some("enforce"));
    assert!(ledger.autonomy_clamps.is_empty());

    let (clamped, ledger, _) = clamped_pass(EXPLICIT_ACTS, |state| {
        crate::autonomy::clamp::write_off(
            state,
            "owner/repo",
            crate::autonomy::clamp::Level::Off,
            "travel",
            Utc::now(),
        )
        .expect("off");
    });
    assert_eq!(
        clamped.clamp.level,
        Some(crate::autonomy::clamp::Level::Off)
    );
    assert_eq!(effective(&clamped, "dwell_acts").as_deref(), Some("shadow"));
    assert_eq!(
        effective(&clamped, "environment_requeue").as_deref(),
        Some("false")
    );
    assert_eq!(
        effective(&clamped, "infra_rerun").as_deref(),
        Some("shadow")
    );
    assert_eq!(
        effective(&clamped, "transient_reruns").as_deref(),
        Some("0")
    );
    // Restrictions and signals: never.
    let row = |knob: &str| {
        clamped
            .rows
            .iter()
            .find(|row| row.knob == knob)
            .cloned()
            .expect("row")
    };
    assert_eq!(row("red_everywhere").clamp.as_deref(), Some("never"));
    assert_eq!(row("wake_owner").clamp.as_deref(), Some("never"));
    assert_eq!(row("auto_jump").clamp.as_deref(), Some("runs"));
    // The steward remembers it, so deleting the file does not lift it.
    assert!(ledger.autonomy_clamps.contains_key("owner/repo"));
}

#[test]
fn the_off_label_is_read_once_only_where_the_base_mode_is_not_off() {
    let label_reads = |calls: &str| {
        calls
            .lines()
            .filter(|line| line.contains("issues?labels=autonomy:off"))
            .count()
    };
    let (resolution, _, calls) = clamped_pass(EXPLICIT_ACTS, |_| {});
    assert_eq!(label_reads(&calls), 0, "{calls}");
    assert!(!resolution.clamp.clamped());
    let (resolution, _, calls) = clamped_pass("[autonomy]\nmode = \"shadow\"\n", |_| {});
    assert_eq!(label_reads(&calls), 1, "{calls}");
    assert!(!resolution.clamp.clamped(), "{resolution:?}");
    let (resolution, _, _) = clamped_pass("# LABEL_HIT\n[autonomy]\nmode = \"shadow\"\n", |_| {});
    assert_eq!(
        resolution.clamp.level,
        Some(crate::autonomy::clamp::Level::Off),
        "{resolution:?}"
    );
}

/// The same-head re-enqueue reads the base's opt-in; under a clamp it reads
/// it as off, whatever the base says.
#[test]
fn a_clamp_turns_the_environment_requeue_opt_in_off() {
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/github/pr_real_8811_same_head_ejected.json"
    );
    let queue: Value =
        serde_json::from_str(&fs::read_to_string(fixture).expect("fixture")).expect("json");
    let report = crate::pr_queue_state::explain_pr_queue_state(&queue);
    let temp = tempfile::tempdir().expect("temp");
    let calls = temp.path().join("calls");
    let actions = repo_gh(
        &temp,
        &calls,
        "[queue.environment_requeue]\nenabled = true\n",
    );
    let observation = observation_for(ready_pr(), true);
    let mut guards = crate::merge_steward::EjectionGuards::for_base(true);
    let reason = |guards: &crate::merge_steward::EjectionGuards| {
        super::super::pr_mutations::same_head_retry_verdict(&actions, &observation, &report, guards)
            .map(|verdict| verdict.reason)
            .unwrap_or_default()
    };
    let open = reason(&guards);
    assert!(!open.contains("has not opted in"), "{open}");
    guards.environment_requeue_clamped = true;
    let clamped = reason(&guards);
    assert!(clamped.contains("has not opted in"), "{clamped}");
}

/// One applying `steward_repo` pass over `config`, sharing `temp`'s state
/// directory and `ledger` with earlier passes, as consecutive ticks do.
fn tick(
    temp: &tempfile::TempDir,
    control: &MutationControl,
    ledger: &mut StewardLedger,
    config: &str,
) -> crate::autonomy::Resolution {
    let calls = temp.path().join("calls");
    let actions = repo_gh(temp, &calls, config);
    let mut args = args();
    args.autonomy.state_dir = Some(control.state_dir.clone());
    let mut remaining = 0;
    let _ = super::super::steward_repo(
        &actions,
        &args,
        "owner/repo",
        &temp.path().join("ledger.json"),
        ledger,
        &mut remaining,
        Some(control),
        &control.global_dir,
        &mut BTreeMap::new(),
        &mut BTreeMap::new(),
    );
    crate::autonomy::read_status(&control.state_dir, "owner/repo")
        .expect("read")
        .expect("snapshot")
        .resolution
}

/// A 404 (or a malformed `[autonomy]`) on the first pass that sees a clamp
/// must not bind it at epoch 0, or the next pass, reading the real epoch,
/// would lift it.
#[test]
fn a_config_read_that_sees_no_epoch_never_lifts_a_clamp() {
    for first in [NOT_FOUND, "[autonomy]\nmode = \"yolo\"\nepoch = 3\n"] {
        let temp = tempfile::tempdir().expect("temp");
        let control = mutation_control(&temp, "studio", "studio");
        crate::autonomy::clamp::write_off(
            &control.state_dir,
            "owner/repo",
            crate::autonomy::clamp::Level::Off,
            "travel",
            Utc::now(),
        )
        .expect("off");
        let mut ledger = StewardLedger::default();
        let at_epoch_3 =
            "[autonomy]\nmode = \"shadow\"\nepoch = 3\n[auto_merge.dwell]\nact = \"apply\"\n";
        assert!(
            tick(&temp, &control, &mut ledger, first).clamp.clamped(),
            "{first}"
        );
        let second = tick(&temp, &control, &mut ledger, at_epoch_3);
        assert!(second.clamp.clamped(), "{first}: {second:?}");
        assert_eq!(
            effective(&second, "dwell_acts").as_deref(),
            Some("shadow"),
            "{first}"
        );
        // A reviewed raise of the epoch still lifts it.
        let raised = tick(
            &temp,
            &control,
            &mut ledger,
            "[autonomy]\nmode = \"shadow\"\nepoch = 4\n",
        );
        assert!(!raised.clamp.clamped(), "{first}: {raised:?}");
    }
}

/// The dwell step runs under the clamped dwell policy the pass reads, not
/// only what status reports: its own report says `shadow`.
#[test]
fn the_dwell_step_runs_under_the_clamped_policy() {
    for (clamped, expected) in [
        (false, crate::merge_steward::dwell::ActMode::Apply),
        (true, crate::merge_steward::dwell::ActMode::Shadow),
    ] {
        let temp = tempfile::tempdir().expect("temp");
        let calls = temp.path().join("calls");
        let actions = repo_gh(&temp, &calls, EXPLICIT_ACTS);
        let control = mutation_control(&temp, "studio", "studio");
        if clamped {
            crate::autonomy::clamp::write_off(
                &control.state_dir,
                "owner/repo",
                crate::autonomy::clamp::Level::Off,
                "travel",
                Utc::now(),
            )
            .expect("off");
        }
        let mut args = args();
        args.autonomy.state_dir = Some(control.state_dir.clone());
        let mut ledger = StewardLedger::default();
        let mut remaining = 0;
        let (report, _) = super::super::steward_repo(
            &actions,
            &args,
            "owner/repo",
            &temp.path().join("ledger.json"),
            &mut ledger,
            &mut remaining,
            Some(&control),
            &control.global_dir,
            &mut BTreeMap::new(),
            &mut BTreeMap::new(),
        );
        let dwell = report.dwell.expect("dwell report");
        assert_eq!(dwell.act_mode, expected, "clamped {clamped}");
    }
}

/// Settling a wedge cancel whose outcome is unknown is a read, so it runs
/// under a clamp too (the clamp lowers `coalesce`, which gates the cancel,
/// not the reconcile): an intent left by a killed tick still moves on.
#[test]
fn a_clamp_never_skips_the_wedge_receipt_reconcile() {
    let temp = tempfile::tempdir().expect("temp");
    let calls = temp.path().join("calls");
    let actions = fake_gh(
        &temp,
        &format!(
            r#"
printf '%s\n' "$*" >> '{calls}'
case "$*" in
  "api repos/owner/repo/actions/runs/100") printf '%s' '{{"id":100,"workflow_id":77,"run_attempt":1,"name":"Build","head_sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","head_branch":"feature","status":"in_progress","event":"pull_request","pull_requests":[{{"number":42}}],"created_at":"2026-10-11T08:02:00Z"}}' ;;
  *) printf '%s' '{{}}' ;;
esac
"#,
            calls = calls.display()
        ),
    );
    let control = mutation_control(&temp, "studio", "studio");
    crate::autonomy::clamp::write_off(
        &control.state_dir,
        "owner/repo",
        crate::autonomy::clamp::Level::Off,
        "travel",
        Utc::now(),
    )
    .expect("off");
    let mut ledger = StewardLedger::default();
    let candidate = crate::merge_steward::StalePrRunWedgeCandidate {
        repo: "owner/repo".to_owned(),
        pr_number: 42,
        old_run_id: 100,
        old_head_sha: "a".repeat(40),
        old_run_attempt: 1,
        new_run_id: 200,
        new_head_sha: "b".repeat(40),
        new_run_attempt: 1,
        workflow_id: 77,
        workflow: "Build".to_owned(),
        head_ref: "feature".to_owned(),
        local_required_job: crate::merge_steward::StewardJob {
            id: 900,
            name: "macos".to_owned(),
            status: "in_progress".to_owned(),
            conclusion: None,
            labels: Vec::new(),
            runner_name: None,
        },
    };
    ledger.stale_pr_run_wedge_receipts.insert(
        "owner/repo#42:100".to_owned(),
        super::super::StalePrRunWedgeReceipt {
            candidate,
            phase: super::super::StalePrRunWedgeReceiptPhase::Intent,
            mutation_correlation_id: "correlation".to_owned(),
            created_at: "2026-10-11T08:00:00Z".to_owned(),
            updated_at: "2026-10-11T08:00:00Z".to_owned(),
            detail: String::new(),
        },
    );
    let mut args = args();
    args.autonomy.state_dir = Some(control.state_dir.clone());
    crate::app::merge_steward_cmd::autonomy_pass::begin(
        &actions,
        &mut args,
        "owner/repo",
        "main",
        &mut ledger,
    );
    assert!(args.autonomy.clamped() && !args.coalesce);
    let observation = observation_for(ready_pr(), true);
    let _ = apply_repo_plan(
        &actions,
        &args,
        &observation,
        &temp.path().join("ledger.json"),
        &mut ledger,
        0,
        Some(&control),
        None,
    );
    assert_eq!(
        ledger.stale_pr_run_wedge_receipts["owner/repo#42:100"].phase,
        super::super::StalePrRunWedgeReceiptPhase::Uncertain,
        "{}",
        fs::read_to_string(&calls).unwrap_or_default()
    );
}

/// A clamp written after the pass started (the pass-start read saw none)
/// stops the next run cancel before any read or write for it.
#[test]
fn a_clamp_written_mid_pass_stops_the_next_cancel() {
    let temp = tempfile::tempdir().expect("temp");
    let calls = temp.path().join("calls");
    let actions = fake_gh(
        &temp,
        &format!(
            "printf '%s\\n' \"$*\" >> '{}'\nprintf '%s' '{{}}'\n",
            calls.display()
        ),
    );
    let control = mutation_control(&temp, "studio", "studio");
    let mut pr = ready_pr();
    pr.fact.labels.push(MANAGED_LABEL.to_owned());
    pr.fact.checks.push(crate::merge_steward::StewardCheck {
        name: HANDOFF_CONTEXT.to_owned(),
        source: crate::merge_steward::StewardCheckSource::StatusContext,
        app_id: None,
        status: "COMPLETED".to_owned(),
        conclusion: Some("SUCCESS".to_owned()),
        run_id: None,
        completed_at: None,
        observed_at: Some("2026-07-26T00:00:00Z".to_owned()),
        check_id: None,
        description: None,
    });
    let mut observation = observation_for(pr, true);
    let mut stale = queued_run(100, "2026-07-26T00:00:00Z");
    stale.head_sha = "c".repeat(40);
    let mut current = queued_run(101, "2026-07-26T00:05:00Z");
    current.head_sha = observation.prs[0].fact.head_sha.clone();
    observation.runs = vec![stale, current];
    let mut args = args();
    args.preempt_capacity = false;
    args.autonomy = crate::app::merge_steward_cmd::autonomy_pass::Control {
        state_dir: Some(control.state_dir.clone()),
        repo: "owner/repo".to_owned(),
        base_epoch: Some(0),
        ..crate::app::merge_steward_cmd::autonomy_pass::Control::default()
    };
    crate::autonomy::clamp::write_off(
        &control.state_dir,
        "owner/repo",
        crate::autonomy::clamp::Level::Off,
        "travel",
        Utc::now(),
    )
    .expect("off");
    let mut ledger = StewardLedger::default();
    let (report, _, _) = apply_repo_plan(
        &actions,
        &args,
        &observation,
        &temp.path().join("ledger.json"),
        &mut ledger,
        0,
        Some(&control),
        None,
    );
    let calls = fs::read_to_string(&calls).unwrap_or_default();
    assert_eq!(
        report.cancellations.len(),
        1,
        "{:?} {:?} {}",
        report.cancellations,
        report.errors,
        report.merge_path
    );
    assert_eq!(
        report.cancellations[0].mutation.as_deref(),
        Some("skipped_autonomy_clamp"),
        "{:?}",
        report.cancellations
    );
    assert!(!calls.contains("/cancel"), "{calls}");
}

/// The pass wires the red-base re-enqueue to the host clamp: with the act
/// `on` and a clamp written after the pass-start read, the whole pass leaves
/// the entry unexcused. Without a clamp the same pass excuses it, so the
/// fixture does reach the act.
#[test]
fn a_pass_re_reads_the_clamp_before_the_red_base_excuse() {
    for clamped in [false, true] {
        let temp = tempfile::tempdir().expect("temp");
        let calls = temp.path().join("calls");
        let actions = repo_gh(
            &temp,
            &calls,
            "[base_health]\nreenqueue_red_base_ejections = \"on\"\n",
        );
        let control = mutation_control(&temp, "studio", "studio");
        let observation = observation_for(ready_pr(), true);
        let pr = &observation.prs[0];
        let now = Utc::now();
        let mut ledger = StewardLedger::default();
        ledger.red_base_ejections.insert(
            format!(
                "{}@{}",
                observation.repo.to_ascii_lowercase(),
                observation.base
            ),
            vec![super::super::red_base_ejections::Entry {
                pr: pr.fact.number,
                head: pr.fact.head_sha.clone(),
                context: "macos".to_owned(),
                from: (now - chrono::Duration::hours(2)).to_rfc3339(),
                until: Some(now.to_rfc3339()),
                ready: false,
                recorded_at: now.to_rfc3339(),
            }],
        );
        let mut args = args();
        args.preempt_capacity = false;
        // The pass-start read saw no clamp.
        args.autonomy = crate::app::merge_steward_cmd::autonomy_pass::Control {
            state_dir: Some(control.state_dir.clone()),
            repo: "owner/repo".to_owned(),
            base_epoch: Some(0),
            ..crate::app::merge_steward_cmd::autonomy_pass::Control::default()
        };
        if clamped {
            crate::autonomy::clamp::write_off(
                &control.state_dir,
                "owner/repo",
                crate::autonomy::clamp::Level::Off,
                "travel",
                now,
            )
            .expect("off");
        }
        let (report, _, _) = apply_repo_plan(
            &actions,
            &args,
            &observation,
            &temp.path().join("ledger.json"),
            &mut ledger,
            0,
            Some(&control),
            None,
        );
        let ready: Vec<bool> = super::super::red_base_ejections::entries(
            &ledger,
            &observation.repo,
            &observation.base,
        )
        .iter()
        .map(|entry| entry.ready)
        .collect();
        assert_eq!(
            ready,
            vec![!clamped],
            "clamped {clamped}: {:?} {:?}",
            report.errors,
            report.merge_path
        );
    }
}
