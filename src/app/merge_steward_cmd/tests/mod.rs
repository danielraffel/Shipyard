use super::*;

mod flow_monitor;
mod ledger_merge;
mod queue_culprit;
#[cfg(unix)]
mod ready_event;
#[cfg(unix)]
mod review_774;

#[cfg(unix)]
pub(super) fn base_mergeability_shim(body: &str, head: &str) -> String {
    if body.contains("potentialMergeCommit") {
        return String::new();
    }
    format!(
        r#"case "$*" in *StewardBaseMergeability*)
  for arg do
    case "$arg" in
      number=*) pr_number=${{arg#number=}} ;;
      base=refs/heads/*) base_ref=${{arg#base=refs/heads/}} ;;
    esac
  done
  printf '%s' '{{"data":{{"repository":{{"mergeQueue":{{"entries":{{"pageInfo":{{"hasNextPage":false}},"nodes":[]}}}},"ref":{{"target":{{"oid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}}},"pullRequest":{{"number":'"$pr_number"',"state":"OPEN","isDraft":false,"baseRefName":"'"$base_ref"'","headRefOid":"{head}","mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","potentialMergeCommit":{{"parents":{{"nodes":[{{"oid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}},{{"oid":"{head}"}}]}}}}}}}}}}}}'
  exit 0 ;;
  *"/labels?per_page=100") sh "${{0%/*}}/labels" 2>/dev/null || printf '[]'; exit 0 ;;
esac
"#
    )
}

#[cfg(unix)]
fn fake_gh(temp: &tempfile::TempDir, body: &str) -> GitHubActions {
    fake_gh_at_head(temp, body, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
}

#[cfg(unix)]
fn fake_gh_at_head(temp: &tempfile::TempDir, body: &str, head: &str) -> GitHubActions {
    let path = temp.path().join("gh");
    let policy_shim = if body.contains("# CONFIG_ERROR") {
        String::new()
    } else {
        "case \"$*\" in *contents/.shipyard/config.toml*) printf '%s\\n' '[auto_merge]' 'arm_requires_head_approval = false'; exit 0;; esac\n".to_owned()
    };
    // The carried-commit admission guard compares each candidate with its
    // base; by default a candidate carries no commit, so no other pull
    // request is read. `# CARRIED_COMMITS` lets a fixture answer it itself.
    let carried_shim = if body.contains("# CARRIED_COMMITS") {
        ""
    } else {
        "case \"$*\" in *\"/compare/\"*\"total_commits\"*) printf '%s' '{\"total\":0,\"shas\":[]}'; exit 0;; esac\n"
    };
    // The code-owner admission check reads the base's evaluated rules; by
    // default they require no code-owner review. A fixture that answers
    // `rules/branches` answers it itself.
    let code_owner_shim = if body.contains("rules/branches") {
        ""
    } else {
        "case \"$*\" in *rules/branches/*per_page=100*) printf '%s' '[[]]'; exit 0;; esac\n"
    };
    let base_shim = base_mergeability_shim(body, head);
    crate::test_support::write_executable_script(
        &path,
        &format!(
            "#!/bin/sh\nset -eu\n{policy_shim}{carried_shim}{code_owner_shim}{base_shim}{body}\n"
        ),
    );
    let config = crate::config::LoadedConfig {
        data: toml::Table::new(),
        global_dir: temp.path().join("global"),
        project_dir: None,
        local_dir: None,
        local_overlay_source: crate::config::LocalOverlaySource::None,
    };
    GitHubActions::from_loaded_config(temp.path(), &config).with_gh_binary_for_tests(path)
}

pub(super) fn mutation_control(
    temp: &tempfile::TempDir,
    authority: &str,
    machine: &str,
) -> MutationControl {
    let global_dir = temp.path().join("global");
    let state_dir = temp.path().join("state");
    fs::create_dir_all(&global_dir).expect("global config");
    fs::create_dir_all(&state_dir).expect("state");
    fs::write(
        global_dir.join("config.toml"),
        format!("[merge_queue]\nmutation_machine = \"{authority}\"\n"),
    )
    .expect("authority config");
    fs::write(state_dir.join("machine-tag"), format!("{machine}\n")).expect("machine tag");
    MutationControl {
        store: ShipStateStore::new(state_dir.join("ship")).expect("ship store"),
        cwd: temp.path().to_path_buf(),
        mode: RuntimeMode::Shipyard,
        global_dir,
        state_dir,
    }
}

fn mutation_apply_context<'a>(
    actions: &'a GitHubActions,
    observation: &'a RepoObservation,
    ledger_path: &'a Path,
    mutation_control: &'a MutationControl,
) -> MutationApplyContext<'a> {
    MutationApplyContext {
        actions,
        observation,
        ledger_path,
        mutation_control,
        pass_deadline: None,
        approval_blockers: std::cell::RefCell::default(),
        carried_commits: std::cell::RefCell::default(),
        changed_files: std::cell::RefCell::default(),
        unpark: std::cell::RefCell::default(),
        ejection_guards: crate::merge_steward::EjectionGuards::default(),
        autonomy: None,
        base_poison: None,
        defect_fix: None,
        solo_entry: None,
    }
}

fn ready_pr() -> ObservedPr {
    parse_pr(
        &serde_json::json!({
            "id": "PR_kw",
            "number": 42,
            "state": "OPEN",
            "isDraft": false,
            "baseRefName": "main",
            "headRefOid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "headRefName": "feature",
            "mergeStateStatus": "CLEAN",
            "autoMergeRequest": null,
            "labels": [],
            "statusCheckRollup": [{
                "__typename": "CheckRun",
                "name": "macos",
                "status": "COMPLETED",
                "conclusion": "SUCCESS",
                "completedAt": "2026-07-26T00:00:00Z",
                "detailsUrl": "https://github.com/owner/repo/actions/runs/100"
            }]
        }),
        &BTreeMap::new(),
    )
    .expect("ready PR")
}

#[cfg(unix)]
fn ready_pr_with_wire_owner() -> ObservedPr {
    parse_pr(
        &serde_json::json!({
            "id": "PR_kw",
            "number": 42,
            "state": "OPEN",
            "isDraft": false,
            "baseRefName": "main",
            "headRefOid": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "headRefName": "feature",
            "mergeStateStatus": "DIRTY",
            "autoMergeRequest": null,
            "author": {"login": "app/shipyard-local", "is_bot": true},
            "body": "<!-- whence {\"prov\": {\"session\": \"session-owner\"}} -->",
            "commits": [{"authors": [{"login": "last-committer"}], "committedDate": "2026-08-27T00:00:00Z"}],
            "labels": [{"name": "shipyard:managed"}],
            "statusCheckRollup": [
                {"__typename": "CheckRun", "name": "macos", "status": "COMPLETED", "conclusion": "FAILURE", "completedAt": "2026-08-27T00:00:00Z"},
                {"__typename": "StatusContext", "context": "shipyard/steward-handoff", "state": "SUCCESS", "createdAt": "2026-08-27T00:00:01Z"}
            ]
        }),
        &BTreeMap::new(),
    )
    .expect("wire-shaped PR")
}

fn observation_for(pr: ObservedPr, merge_queue: bool) -> RepoObservation {
    RepoObservation {
        repo: "owner/repo".to_owned(),
        base: "main".to_owned(),
        allow_auto_merge: merge_queue,
        merge_queue,
        required_checks: vec![RequiredCheck {
            context: "macos".to_owned(),
            app_id: None,
        }],
        prs: vec![pr],
        runs: Vec::new(),
        merge_group_heads: BTreeMap::new(),
        merge_group_enqueued_at: BTreeMap::new(),
        base_sha: None,
        capacity_preemption_policy: CapacityPreemptionPolicy::pulp(),
        preemption_error: None,
        merge_queue_grouping: None,
    }
}

fn queue_policy() -> StewardPolicy {
    StewardPolicy {
        merge_queue: true,
        native_auto_merge: true,
        approval_context: crate::merge_steward::DEFAULT_APPROVAL_CONTEXT.to_owned(),
        required_checks: vec![RequiredCheck {
            context: "macos".to_owned(),
            app_id: None,
        }],
        opt_out_label: "steward:skip".to_owned(),
        provenance_blocking_labels: vec![DEFAULT_PROVENANCE_BLOCKING_LABEL.to_owned()],
        managed_label: None,
        handoff_context: "shipyard/steward-handoff".to_owned(),
        max_transient_reruns: 1,
        ejection_guards: crate::merge_steward::EjectionGuards::default(),
    }
}

fn queued_run(id: u64, created_at: &str) -> StewardRun {
    StewardRun {
        id,
        workflow_id: 77,
        run_attempt: 1,
        workflow: "Required".to_owned(),
        head_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        head_branch: "feature".to_owned(),
        status: "queued".to_owned(),
        event: "pull_request".to_owned(),
        pull_request_number: Some(42),
        created_at: created_at.to_owned(),
        jobs: Vec::new(),
    }
}

#[cfg(unix)]
fn pending_cancellation_record() -> PendingCancellation {
    PendingCancellation {
        repo: "owner/repo".to_owned(),
        base: "main".to_owned(),
        run_id: 100,
        workflow_id: 77,
        run_attempt: 1,
        head_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        head_branch: "feature".to_owned(),
        pr_number: 42,
        front_head: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
        initiated_at: "2026-07-26T00:00:00Z".to_owned(),
        phase: PendingCancellationPhase::Accepted,
        mutation_correlation_id: "finished-test-mutation".to_owned(),
        mutation_kind: PendingMutationKind::NormalCancel,
        reason: "advisory_preamble_capacity_theft".to_owned(),
        opt_out_label: "steward:skip".to_owned(),
        provenance_blocking_labels: default_provenance_blocking_labels(),
        managed_label: MANAGED_LABEL.to_owned(),
        handoff_context: HANDOFF_CONTEXT.to_owned(),
    }
}

#[cfg(unix)]
mod admission;
#[cfg(unix)]
mod api_budget;
#[cfg(unix)]
mod arm_guard;
#[cfg(unix)]
#[cfg(unix)]
mod autonomy;
#[cfg(unix)]
mod base_poison;
mod billing_blocked;
mod blocked_on;
#[cfg(unix)]
mod capacity;
#[cfg(unix)]
mod code_owner_wait;
mod defect_fix_removals;
#[cfg(unix)]
mod deliberate_cancels;
mod derived_drift;
mod dwell;
#[cfg(unix)]
mod ejected_retry;
#[cfg(unix)]
mod ejection_guards;
mod exact_head_merge;
mod fix_first;
#[cfg(unix)]
mod flake_requeue;
#[cfg(unix)]
mod head_rollup;
#[cfg(unix)]
mod held_withdrawal;
#[cfg(unix)]
mod landing_alarms;
mod merge_group_failed;
mod merge_group_stall;
mod mq_stall;
mod must_not_be_red;
#[cfg(unix)]
mod mutation_outcome;
mod mutations;
mod next_action;
mod observation;
#[cfg(unix)]
mod ownerless_facts;
mod poison_pause;
#[cfg(unix)]
mod recovery;
#[cfg(unix)]
mod retired_tables;
mod scheduling_loop;
mod solo_entry;
#[cfg(unix)]
mod structured_holds;
mod superseded;
#[cfg(unix)]
mod transient_rerun;
#[cfg(unix)]
mod unapproved_admission;
mod unstable_repair;

/// A CI-health probe that cannot read (an unknown runner inventory, a failed
/// billing read) is advisory: it lands in `ci_health_diagnostics`, never in
/// `errors`, so it cannot mark the repository unhealthy or fail the tick.
#[test]
fn an_unknown_ci_health_probe_is_a_diagnostic_not_a_repo_error() {
    let temp = tempfile::tempdir().unwrap();
    let mut ledger = StewardLedger::default();
    let mut report = super::unreadable_repo_report("o/r", "main", &ledger, "seed".to_owned());
    report.errors.clear();
    super::record_ci_health(
        &temp.path().join("ledger.json"),
        &mut ledger,
        "o/r",
        &mut report,
        &["ci_queued_forever runners unknown: HTTP 403".to_owned()],
        true,
        true,
    );
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.ci_health_diagnostics.len(), 1);
}

#[test]
fn ci_health_probe_timestamp_waits_for_feed_commit() {
    let temp = tempfile::tempdir().unwrap();
    let state_file = temp.path().join("state-file");
    fs::write(&state_file, "not a directory").unwrap();
    let ledger_path = state_file.join("ledger.json");
    let mut ledger = StewardLedger::default();
    let mut report = super::unreadable_repo_report("o/r", "main", &ledger, "seed".to_owned());
    report.errors.clear();
    report.ci_health.push(ci_health::CiHealthOverdue {
        kind: "overdue",
        condition: "ci_billing_blocked",
        repo: "o/r".to_owned(),
        detail: "recent account payments have failed or spending limit".to_owned(),
        at: chrono::Utc::now(),
    });

    assert!(!super::record_ci_health(
        &ledger_path,
        &mut ledger,
        "o/r",
        &mut report,
        &[],
        true,
        true,
    ));
    assert!(ledger.ci_health_probed.is_empty());
    assert!(ledger.ci_health_seen.is_empty());
}

#[cfg(unix)]
mod record_hold;
