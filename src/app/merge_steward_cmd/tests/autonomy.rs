//! The autonomy mode as a whole steward pass sees it: the base's
//! `[autonomy]` key, read from the same base-config fetch as every other
//! policy table, and the snapshot `shipyard autonomy status` reads.

use super::*;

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
  *"contents/.shipyard/config.toml?ref=main"*) printf '%s' '{config}' ;;
  "api graphql "*) printf '%s' '{{"data":{{"repository":{{"mergeQueue":null}}}}}}' ;;
  "pr list "*) printf '%s' '[]' ;;
  *"issues?labels=autonomy:off"*) printf '%s' '{label}' ;;
  *"actions/runs?status="*) printf '%s' '{{"workflow_runs":[]}}' ;;
  *) printf '%s' '{{}}' ;;
esac
"#,
            calls = calls.display(),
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

/// The clamp is consulted only by the act paths. None of these may read it:
/// the unapproved-admission sweep and stale-arm disarm, and the queue
/// mutation guard and its HOLD.
#[test]
fn the_safety_net_never_reads_the_clamp() {
    for (name, source) in [
        (
            "unapproved_admission.rs",
            include_str!("../unapproved_admission.rs"),
        ),
        (
            "merge_queue_control.rs",
            include_str!("../../../merge_queue_control.rs"),
        ),
        ("ready_event.rs", include_str!("../ready_event.rs")),
    ] {
        assert!(
            !source.contains("autonomy"),
            "{name} must not read the autonomy clamp"
        );
    }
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
