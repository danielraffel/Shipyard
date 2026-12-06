//! The admission queue brake through the real steward pass
//! (`apply_repo_plan`), not the policy module alone: two distinct merge groups
//! failing the same required check engage it; `shadow` reports and changes no
//! decision, `apply` holds the admission.
use super::*;

/// One completed merge-group run for `pr`, whose `job` concluded `failure`.
fn failed_group(run_id: u64, pr: u64, job: &str, created_at: &str) -> (String, String) {
    let run = format!(
        r#"{{"id":{run_id},"workflow_id":77,"run_attempt":1,"name":"Required","head_sha":"{sha}","head_branch":"gh-readonly-queue/main/pr-{pr}-{sha}","status":"completed","event":"merge_group","pull_requests":[],"created_at":"{created_at}"}}"#,
        sha = format!("{pr:0>40}"),
    );
    let jobs = format!(
        r#"  *"actions/runs/{run_id}/jobs"*) printf '%s' '{{"jobs":[{{"id":{run_id}1,"name":"{job}","status":"completed","conclusion":"failure","labels":[]}}]}}' ;;"#
    );
    (run, jobs)
}

/// One dry-run pass over a ready, enqueue-eligible pull request with the given
/// brake `mode` and failed merge groups. Returns the repo report and the
/// stderr-free decision row.
fn pass(mode: Option<&str>, groups: &[(String, String)]) -> RepoReport {
    let temp = tempfile::tempdir().expect("temp");
    let config = match mode {
        Some(mode) => format!(
            "printf '%s\\n' '[auto_merge]' 'arm_requires_head_approval = false' '[auto_merge.queue_brake]' 'mode = \"{mode}\"'"
        ),
        None => "printf '%s\\n' '[auto_merge]' 'arm_requires_head_approval = false'".to_owned(),
    };
    let runs = groups
        .iter()
        .map(|(run, _)| run.as_str())
        .collect::<Vec<_>>()
        .join(",");
    let jobs = groups
        .iter()
        .map(|(_, jobs)| jobs.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let actions = fake_gh(
        &temp,
        &format!(
            r#"# CONFIG_ERROR (the fixture answers the config itself)
case "$*" in
  *contents/.shipyard/config.toml*) {config}; exit 0 ;;
  *"/compare/"*"total_commits"*) printf '%s' '{{"total":0,"shas":[]}}' ;;
  *rules/branches/*per_page=100*) printf '%s' '[[]]' ;;
  *"actions/runs?event=merge_group"*) printf '%s' '{{"workflow_runs":[{runs}]}}' ;;
{jobs}
  *) printf '%s' '{{}}' ;;
esac
"#
        ),
    );
    // A managed pull request the steward owns, so its decision is an arm.
    let mut pr = ready_pr();
    pr.fact.labels.push(MANAGED_LABEL.to_owned());
    pr.fact.checks.push(crate::merge_steward::StewardCheck {
        name: HANDOFF_CONTEXT.to_owned(),
        source: crate::merge_steward::StewardCheckSource::StatusContext,
        app_id: None,
        status: "COMPLETED".to_owned(),
        conclusion: Some("SUCCESS".to_owned()),
        run_id: None,
        observed_at: Some("2026-07-26T00:00:00Z".to_owned()),
        check_id: None,
        description: None,
    });
    let observation = observation_for(pr, true);
    let args = crate::app::merge_steward_cmd::StewardCommandArgs {
        autonomy: crate::app::merge_steward_cmd::autonomy_pass::Control::default(),
        repos: vec!["owner/repo".to_owned()],
        base: "main".to_owned(),
        opt_out_label: "steward:skip".to_owned(),
        provenance_blocking_labels: default_provenance_blocking_labels(),
        managed_label: MANAGED_LABEL.to_owned(),
        handoff_context: HANDOFF_CONTEXT.to_owned(),
        max_transient_reruns: 1,
        recover_hosted_setup_eviction_priority: false,
        coalesce: false,
        preempt_capacity: false,
        max_preemptions_per_head: 1,
        arm_unqueued: true,
        approval_context: crate::merge_steward::DEFAULT_APPROVAL_CONTEXT.to_owned(),
        wake_owner: false,
        unapproved_dequeue: crate::app::merge_steward_cmd::DequeueMode::Report,
        solo_entry: crate::app::merge_steward_cmd::solo_entry::Settings::default(),
        infra_rerun: crate::app::merge_steward_cmd::InfraRerunMode::Off,
        pass_budget: None,
        pass_deadline: None,
        invariants: None,
        apply: false,
        ledger: None,
    };
    let mut ledger = StewardLedger::default();
    let (report, _, _) = apply_repo_plan(
        &actions,
        &args,
        &observation,
        &temp.path().join("ledger.json"),
        &mut ledger,
        0,
        None,
        None,
    );
    report
}

fn two_failing_groups(job: &str) -> Vec<(String, String)> {
    vec![
        failed_group(901, 7, job, "2026-12-05T10:00:00Z"),
        failed_group(902, 8, job, "2026-12-05T10:20:00Z"),
    ]
}

#[test]
fn two_failing_groups_on_a_required_check_hold_admission_in_apply_mode() {
    let report = pass(Some("apply"), &two_failing_groups("macos"));
    assert_eq!(report.queue_brake.as_deref(), Some("apply:macos"));
    assert_eq!(
        report.prs[0].mutation.as_deref(),
        Some("held:queue_brake"),
        "{:?}",
        report.prs[0]
    );
}

#[test]
fn shadow_mode_reports_the_brake_and_changes_no_decision() {
    let baseline = pass(None, &two_failing_groups("macos"));
    let shadow = pass(Some("shadow"), &two_failing_groups("macos"));
    assert_eq!(baseline.queue_brake, None);
    assert_eq!(shadow.queue_brake.as_deref(), Some("shadow:macos"));
    assert_eq!(shadow.prs[0].decision, baseline.prs[0].decision);
    assert_eq!(shadow.prs[0].mutation, baseline.prs[0].mutation);
    assert_eq!(
        shadow.native_auto_merge_backstop.policy,
        baseline.native_auto_merge_backstop.policy,
    );
}

#[test]
fn one_failing_group_or_a_non_required_check_does_not_brake() {
    let baseline = pass(None, &[]);
    for mode in ["shadow", "apply"] {
        let one = pass(Some(mode), &two_failing_groups("macos")[..1]);
        assert_eq!(one.queue_brake, None, "{mode} one group");
        assert_eq!(one.prs[0].mutation, baseline.prs[0].mutation, "{mode}");
        let lint = pass(Some(mode), &two_failing_groups("lint"));
        assert_eq!(lint.queue_brake, None, "{mode} non-required check");
        assert_eq!(lint.prs[0].mutation, baseline.prs[0].mutation, "{mode}");
    }
}
