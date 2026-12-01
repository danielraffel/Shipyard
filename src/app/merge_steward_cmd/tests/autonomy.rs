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
  *"actions/runs?status="*) printf '%s' '{{"workflow_runs":[]}}' ;;
  *) printf '%s' '{{}}' ;;
esac
"#,
            calls = calls.display(),
        ),
    )
}

pub(super) fn args() -> StewardCommandArgs {
    StewardCommandArgs {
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
