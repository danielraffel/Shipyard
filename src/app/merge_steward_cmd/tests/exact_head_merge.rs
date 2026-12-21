//! Server-enforced exact-head merge on a base with no merge queue but a
//! GitHub-enforced, app-bound required approval context.
use super::*;
use crate::app::merge_steward_cmd::cancellation::apply_pr_plans;

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BASE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const MOVED: &str = "cccccccccccccccccccccccccccccccccccccccc";
const ACTIONS_APP: u64 = 15368;

const POLICY_REQUIRED: &str = r#"printf '%s\n' '[auto_merge]' 'arm_requires_head_approval = true' 'reviewer_identities = ["shipyard-review[bot]"]'"#;
const POLICY_NOT_REQUIRED: &str =
    r"printf '%s\n' '[auto_merge]' 'arm_requires_head_approval = false'";

fn required(bound: bool) -> Vec<RequiredCheck> {
    vec![
        RequiredCheck {
            context: "macos".to_owned(),
            app_id: None,
        },
        RequiredCheck {
            context: "review-verdict".to_owned(),
            app_id: bound.then_some(ACTIONS_APP),
        },
    ]
}

fn no_queue_policy(required_checks: Vec<RequiredCheck>) -> StewardPolicy {
    StewardPolicy {
        merge_queue: false,
        native_auto_merge: true,
        required_checks,
        ..queue_policy()
    }
}

/// The PR as GitHub reports it. `review-verdict` comes from the head's
/// check-runs (app-bound), not the rollup.
/// The PR as GitHub reports it; its rollup optionally carries an app-less `review-verdict` commit
/// status in `state`, as the canonical workflow posts it.
fn pr_json_with_status(head: &str, clean: bool, armed: bool, status: Option<&str>) -> String {
    pr_json_labelled(head, clean, armed, status, &[])
}

/// [`pr_json_with_status`] with `labels` attached.
fn pr_json_labelled(
    head: &str,
    clean: bool,
    armed: bool,
    status: Option<&str>,
    labels: &[&str],
) -> String {
    let labels = labels
        .iter()
        .map(|name| format!(r#"{{"name":"{name}"}}"#))
        .collect::<Vec<_>>()
        .join(",");
    let status = status.map_or_else(String::new, |state| {
        format!(
            r#",{{"__typename":"StatusContext","context":"review-verdict","state":"{state}","createdAt":"2026-10-30T00:02:00Z"}}"#
        )
    });
    let state = if clean { "CLEAN" } else { "BLOCKED" };
    let auto_merge = if armed {
        r#"{"enabledAt":"2026-10-30T00:00:00Z"}"#
    } else {
        "null"
    };
    format!(
        r#"{{"id":"PR_kw","number":42,"state":"OPEN","isDraft":false,"baseRefName":"main","headRefOid":"{head}","headRefName":"feature","mergeStateStatus":"{state}","autoMergeRequest":{auto_merge},"labels":[{labels}],"statusCheckRollup":[{{"__typename":"CheckRun","name":"macos","status":"COMPLETED","conclusion":"SUCCESS","completedAt":"2026-10-30T00:00:00Z","detailsUrl":"https://github.com/owner/repo/actions/runs/100"}}{status}]}}"#
    )
}

/// The census row the steward observed.
fn observed_pr(clean: bool, armed: bool) -> ObservedPr {
    observed_pr_with(clean, armed, true, None, ACTIONS_BOT)
}

/// The creator GitHub records on a status posted with a workflow's token.
const ACTIONS_BOT: (&str, u64) = ("github-actions[bot]", 41_898_282);

/// A REST commit-status row, which, unlike the rollup, names its creator.
fn rest_status(state: &str, creator: (&str, u64)) -> String {
    let (login, id) = creator;
    format!(
        r#"{{"context":"review-verdict","state":"{}","created_at":"2026-10-30T00:02:00Z","updated_at":"2026-10-30T00:02:00Z","target_url":"https://github.com/owner/repo/actions/runs/101","creator":{{"login":"{login}","id":{id},"type":"Bot"}}}}"#,
        state.to_ascii_lowercase()
    )
}

/// A REST check-run row shaped as GitHub returns it for the canonical job.
fn rest_check_run(clean: bool) -> String {
    let (status, conclusion) = if clean {
        ("completed", r#""success""#)
    } else {
        ("in_progress", "null")
    };
    format!(
        r#"{{"id":9001,"name":"review-verdict","head_sha":"{HEAD}","status":"{status}","conclusion":{conclusion},"started_at":"2026-10-30T00:00:30Z","completed_at":"2026-10-30T00:01:00Z","details_url":"https://github.com/owner/repo/actions/runs/101/job/9001","app":{{"id":{ACTIONS_APP},"slug":"github-actions"}}}}"#
    )
}

fn observed_pr_with(
    clean: bool,
    armed: bool,
    check_run: bool,
    status: Option<&str>,
    creator: (&str, u64),
) -> ObservedPr {
    let mut pr = parse_pr(
        &serde_json::from_str(&pr_json_with_status(HEAD, clean, armed, status)).expect("PR json"),
        &BTreeMap::new(),
    )
    .expect("PR");
    if check_run {
        pr.fact.checks.push(
            crate::app::merge_steward_cmd::observation::parse_rest_check(
                &serde_json::from_str(&rest_check_run(clean)).expect("check run"),
            )
            .expect("check run"),
        );
    }
    // The census reads the status's creator over REST, as hydration does when
    // a bound rule's context appears as a rollup status.
    if let Some(state) = status {
        pr.fact.checks.extend(
            crate::app::merge_steward_cmd::observation::parse_rest_status(
                &serde_json::from_str(&rest_status(state, creator)).expect("status"),
            )
            .filter(|status| status.app_id.is_some()),
        );
    }
    pr
}

fn observation(pr: ObservedPr) -> RepoObservation {
    let mut observation = observation_for(pr, false);
    observation.allow_auto_merge = true;
    observation.required_checks = required(true);
    observation
}

fn comment(body: &str) -> String {
    format!(
        r#"{{"id":12345,"login":"shipyard-review[bot]","type":"Bot","at":"2026-10-30T12:00:00Z","updated_at":"2026-10-30T12:00:00Z","node_id":"IC_12345","body":"{body}","performed_via_github_app_id":99}}"#
    )
}

fn approved() -> String {
    comment(&format!("LGTM\\nreviewed: {HEAD}"))
}

struct Fixture<'a> {
    policy: &'a str,
    comments: String,
    /// Head the live `pr view` reports.
    live_head: &'a str,
    /// Head the gate's queue-state read reports.
    queue_head: &'a str,
    clean: bool,
    armed: bool,
    /// Whether the head has the app-bound `review-verdict` check run.
    check_run: bool,
    /// The `review-verdict` commit status, when one exists.
    status: Option<&'a str>,
    /// Who created that status.
    status_creator: (&'a str, u64),
    /// Labels on the census row.
    census_labels: &'a [&'a str],
    /// Labels on the live `pr view` read.
    live_labels: &'a [&'a str],
}

impl Fixture<'_> {
    fn approved_clean() -> Self {
        Fixture {
            policy: POLICY_REQUIRED,
            comments: approved(),
            live_head: HEAD,
            queue_head: HEAD,
            clean: true,
            armed: false,
            check_run: true,
            status: None,
            status_creator: ACTIONS_BOT,
            census_labels: &[],
            live_labels: &[],
        }
    }

    fn script(&self, log: &Path) -> String {
        let auto_merge = if self.armed {
            r#"{"enabledAt":"2026-10-30T00:00:00Z"}"#
        } else {
            "null"
        };
        let check_runs = if self.check_run {
            rest_check_run(self.clean)
        } else {
            String::new()
        };
        let statuses = self
            .status
            .map_or_else(String::new, |state| rest_status(state, self.status_creator));
        format!(
            r#"
# CONFIG_ERROR: this fixture serves its own policy file
printf '%s\n' "$*" >> '{log}'
case "$*" in
  "api repos/owner/repo/git/ref/heads/main") printf '%s' '{{"ref":"refs/heads/main","object":{{"type":"commit","sha":"{BASE}"}}}}' ;;
  *"contents/.shipyard/config.toml"*) {policy} ;;
  *"enablePullRequestAutoMerge"*) echo "a server-enforced base must never arm" >&2; exit 92 ;;
  *"mergePullRequest("*) printf '%s' '{{"data":{{"mergePullRequest":{{"pullRequest":{{"number":42,"merged":true}}}}}}}}' ;;
  *"disablePullRequestAutoMerge"*) : > '{log}.disarmed'; printf '%s' '{{"data":{{"disablePullRequestAutoMerge":{{"pullRequest":{{"number":42}}}}}}}}' ;;
  *"labels(first:100)"*) armed='{auto_merge}'; if [ -e '{log}.disarmed' ]; then armed=null; fi; printf '{{"data":{{"repository":{{"pullRequest":{{"id":"PR_kw","number":42,"state":"OPEN","headRefOid":"{queue_head}","isInMergeQueue":false,"mergeQueueEntry":null,"autoMergeRequest":%s,"labels":{{"pageInfo":{{"hasNextPage":false}},"nodes":[{held_labels}]}}}}}}}}}}' "$armed" ;;
  *"-X POST repos/owner/repo/issues/42/comments"*) printf '{{}}' ;;
  *"enqueuePullRequest"*) echo "a no-queue base must never enqueue" >&2; exit 91 ;;
  *"pulls/42/reviews"*) printf '' ;;
  *"issues/42/comments"*) printf '%s\n' '{comments}' ;;
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"baseRefName":"main","timelineItems":{{"filteredCount":0,"pageInfo":{{"hasNextPage":false}},"nodes":[]}}}}}}}}}}'; exit 0 ;;
  *"lastEditedAt"*) printf '%s' '{{"data":{{"node":{{"lastEditedAt":null}}}}}}' ;;
  *"/check-runs?"*) printf '%s' '{{"check_runs":[{check_runs}]}}' ;;
  *"/statuses?"*) printf '%s' '[{statuses}]' ;;
  *"commits/{HEAD}"*) printf '%s' '2026-10-30T00:00:00Z' ;;
  *"isInMergeQueue"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"number":42,"state":"OPEN","headRefOid":"{queue_head}","isInMergeQueue":false,"mergeQueueEntry":null,"autoMergeRequest":{auto_merge},"timelineItems":{{"pageInfo":{{"hasPreviousPage":false}},"nodes":[]}}}}}}}}}}' ;;
  *"query=query("*"mergeQueue"*) printf '%s' '{{"data":{{"repository":{{"mergeQueue":null}}}}}}' ;;
  "pr view "*) printf '%s' '{live_pr}' ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#,
            log = log.display(),
            policy = self.policy,
            comments = self.comments,
            queue_head = self.queue_head,
            held_labels = self
                .live_labels
                .iter()
                .map(|label| format!(r#"{{"name":"{label}"}}"#))
                .collect::<Vec<_>>()
                .join(","),
            live_pr = pr_json_labelled(
                self.live_head,
                self.clean,
                self.armed,
                self.status,
                self.live_labels
            ),
        )
    }
}

struct Outcome {
    decision: StewardDecision,
    mutation: Option<String>,
    error: Option<String>,
    calls: String,
    ledger: StewardLedger,
    temp: tempfile::TempDir,
}

/// Classify the census row, then run the PR mutation as the steward would.
fn run(fixture: &Fixture<'_>) -> Outcome {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let actions = fake_gh(&temp, &fixture.script(&log));
    let mut pr = observed_pr_with(
        fixture.clean,
        fixture.armed,
        fixture.check_run,
        fixture.status,
        fixture.status_creator,
    );
    pr.fact.labels.extend(
        fixture
            .census_labels
            .iter()
            .map(|label| (*label).to_owned()),
    );
    let observation = observation(pr.clone());
    let policy = no_queue_policy(required(true));
    let mut ledger = StewardLedger::default();
    let control = mutation_control(&temp, "studio", "studio");
    let ledger_path = temp.path().join("ledger.json");
    let context = mutation_apply_context(&actions, &observation, &ledger_path, &control);
    let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
    let (mutation, error) = mutate_pr(&context, &pr, &policy, &decision, &mut ledger);
    let calls = fs::read_to_string(log).unwrap_or_default();
    Outcome {
        decision,
        mutation,
        error,
        calls,
        ledger,
        temp,
    }
}

fn assert_no_write(outcome: &Outcome) {
    for write in [
        "mergePullRequest(",
        "enablePullRequestAutoMerge",
        "enqueuePullRequest",
    ] {
        assert!(
            !outcome.calls.contains(write),
            "{write}: {:?} {:?}\n{}",
            outcome.mutation,
            outcome.error,
            outcome.calls
        );
    }
}

#[test]
fn merge_path_requires_no_queue_and_an_app_bound_required_approval_context() {
    assert_eq!(
        no_queue_policy(required(true)).merge_path(),
        "server_enforced_exact_head_merge"
    );
    let refused = [
        no_queue_policy(Vec::new()),
        no_queue_policy(required(true)[..1].to_vec()),
        // Bound by name only: anyone who can post that status satisfies it.
        no_queue_policy(required(false)),
        StewardPolicy {
            approval_context: String::new(),
            ..no_queue_policy(required(true))
        },
    ];
    for policy in refused {
        assert_eq!(
            policy.merge_path(),
            "direct_merge_refused_server_enforcement_required"
        );
        assert_ne!(
            classify_pr(&observed_pr(true, false).fact, &policy, &BTreeMap::new()),
            StewardDecision::ArmMergeQueue
        );
    }
}

#[test]
fn org_queue_path_is_unchanged() {
    let mut policy = queue_policy();
    policy.required_checks = required(true);
    assert_eq!(policy.merge_path(), "native_queue_exact_head");
    assert!(!policy.server_enforced_exact_head_merge());
    assert_eq!(
        classify_pr(&observed_pr(false, false).fact, &policy, &BTreeMap::new()),
        StewardDecision::WaitingRequired {
            contexts: vec![format!("review-verdict (app_id={ACTIONS_APP})")]
        }
    );
}

#[test]
fn only_a_clean_all_green_head_is_a_merge_candidate() {
    let policy = no_queue_policy(required(true));
    assert!(matches!(
        classify_pr(&observed_pr(false, false).fact, &policy, &BTreeMap::new()),
        StewardDecision::WaitingRequired { .. }
    ));
    let mut failed = observed_pr(true, false);
    for check in &mut failed.fact.checks {
        check.conclusion = Some("FAILURE".to_owned());
        check.run_id = None;
    }
    assert!(matches!(
        classify_pr(&failed.fact, &policy, &BTreeMap::new()),
        StewardDecision::RequiredFailed { .. }
    ));
    assert_eq!(
        classify_pr(&observed_pr(true, false).fact, &policy, &BTreeMap::new()),
        StewardDecision::ArmMergeQueue
    );
}

#[cfg(unix)]
#[test]
fn clean_approved_head_is_merged_by_exact_head() {
    let outcome = run(&Fixture::approved_clean());
    assert_eq!(outcome.decision, StewardDecision::ArmMergeQueue);
    assert!(
        outcome.error.is_none(),
        "{:?}\n{}",
        outcome.error,
        outcome.calls
    );
    assert_eq!(outcome.mutation, Some(format!("merged_exact_head:{HEAD}")));
    let merge = outcome
        .calls
        .lines()
        .find(|line| line.contains("mergePullRequest("))
        .expect("merge call");
    assert!(merge.contains("expectedHeadOid:$head"), "{merge}");
    assert!(merge.contains("mergeMethod:MERGE"), "{merge}");
    assert!(merge.contains(&format!("head={HEAD}")), "{merge}");
    assert_eq!(outcome.calls.matches("mergePullRequest(").count(), 1);
    assert!(!outcome.calls.contains("AutoMerge("), "{}", outcome.calls);
    assert!(
        outcome
            .ledger
            .audit
            .iter()
            .any(|entry| entry.action == "merge_exact_head_server_enforced"
                && entry.subject == format!("pr:42:{HEAD}"))
    );
    let audit = fs::read_to_string(
        outcome
            .temp
            .path()
            .join("state/merge_queue/mutations.jsonl"),
    )
    .expect("mutation audit");
    assert!(audit.contains("merged_exact_head"), "{audit}");
    assert!(audit.contains("\"approval_comment_id\":12345"), "{audit}");
}

#[cfg(unix)]
#[test]
fn pending_head_is_neither_armed_nor_merged() {
    let outcome = run(&Fixture {
        clean: false,
        ..Fixture::approved_clean()
    });
    assert!(matches!(
        outcome.decision,
        StewardDecision::WaitingRequired { .. }
    ));
    assert!(outcome.mutation.is_none(), "{:?}", outcome.mutation);
    assert_no_write(&outcome);
}

#[cfg(unix)]
#[test]
fn not_required_approval_is_refused_on_this_path() {
    let outcome = run(&Fixture {
        policy: POLICY_NOT_REQUIRED,
        comments: String::new(),
        ..Fixture::approved_clean()
    });
    assert_eq!(outcome.mutation.as_deref(), Some("waiting_head_approval"));
    assert!(
        outcome
            .error
            .as_deref()
            .is_some_and(|error| error.contains("not required")),
        "{:?}",
        outcome.error
    );
    assert_no_write(&outcome);
}

#[cfg(unix)]
#[test]
fn unapproved_held_or_earlier_head_approval_is_never_merged() {
    let hold = format!(
        "{}\n{}",
        approved(),
        r#"{"id":12346,"login":"shipyard-review[bot]","type":"Bot","at":"2026-10-30T13:00:00Z","body":"verdict: HOLD head:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#
    );
    for comments in [
        String::new(),
        hold,
        comment(&format!("LGTM\\nreviewed: {MOVED}")),
    ] {
        let outcome = run(&Fixture {
            comments: comments.clone(),
            ..Fixture::approved_clean()
        });
        assert_eq!(
            outcome.mutation.as_deref(),
            Some("waiting_head_approval"),
            "{comments}: {:?}",
            outcome.error
        );
        assert_no_write(&outcome);
    }
}

/// An approved, clean, all-green head carrying a hold label is never merged
/// by exact head: neither when the census saw the label, nor when the label
/// arrived after the census and only the live revalidation read sees it.
#[cfg(unix)]
#[test]
fn a_held_head_is_never_merged_by_exact_head() {
    for held in ["shipyard:hold", "Shipyard:Hold", "shipyard:no-auto-merge"] {
        let both = [held];
        let outcome = run(&Fixture {
            census_labels: &both,
            live_labels: &both,
            ..Fixture::approved_clean()
        });
        assert!(
            matches!(
                outcome.decision,
                StewardDecision::ExcludedLabel { .. } | StewardDecision::OptedOut
            ),
            "{held}: {:?}",
            outcome.decision
        );
        assert_no_write(&outcome);

        let outcome = run(&Fixture {
            live_labels: &both,
            ..Fixture::approved_clean()
        });
        assert_eq!(outcome.decision, StewardDecision::ArmMergeQueue, "{held}");
        assert!(
            !outcome
                .mutation
                .as_deref()
                .is_some_and(|mutation| mutation.starts_with("merged_exact_head")),
            "{held}: {:?} {:?}",
            outcome.mutation,
            outcome.error
        );
        assert_no_write(&outcome);
    }
}

#[cfg(unix)]
#[test]
fn moved_head_is_never_merged() {
    // GitHub's live PR moved: the gate is re-evaluated on the new head, which
    // carries no approval.
    let outcome = run(&Fixture {
        live_head: MOVED,
        ..Fixture::approved_clean()
    });
    assert_eq!(outcome.mutation.as_deref(), Some("waiting_head_approval"));
    assert_no_write(&outcome);
    // The head moved between the PR read and the gate's queue-state read.
    let outcome = run(&Fixture {
        queue_head: MOVED,
        ..Fixture::approved_clean()
    });
    assert_eq!(
        outcome.mutation.as_deref(),
        Some("skipped_after_live_revalidation")
    );
    assert_no_write(&outcome);
}

#[cfg(unix)]
#[test]
fn an_armed_request_is_disarmed_before_the_merge() {
    let outcome = run(&Fixture {
        armed: true,
        ..Fixture::approved_clean()
    });
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.mutation,
        Some(format!(
            "auto_merge_disabled:{HEAD},merged_exact_head:{HEAD}"
        ))
    );
    let disarm = outcome
        .calls
        .find("disablePullRequestAutoMerge")
        .expect("disarm");
    let merge = outcome.calls.find("mergePullRequest(").expect("merge");
    assert!(disarm < merge, "{}", outcome.calls);
}

/// The sweep runs for an owned PR whatever its decision: here the head is
/// unapproved and still waiting, which is exactly when a leftover arm would
/// merge a head nobody judged.
#[cfg(unix)]
#[test]
fn an_armed_request_on_an_unapproved_waiting_head_is_disarmed() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let fixture = Fixture {
        comments: String::new(),
        clean: false,
        armed: true,
        ..Fixture::approved_clean()
    };
    let actions = fake_gh(&temp, &fixture.script(&log));
    let pr = observed_pr(false, true);
    assert!(pr.fact.auto_merge_active);
    let observation = observation(pr);
    let args = StewardCommandArgs {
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
        infra_rerun: crate::app::merge_steward_cmd::InfraRerunMode::Off,
        pass_budget: None,
        pass_deadline: None,
        invariants: None,
        apply: true,
        ledger: None,
    };
    let mut ledger = StewardLedger::default();
    let control = mutation_control(&temp, "studio", "studio");
    let (reports, _failed) = apply_pr_plans(
        &actions,
        &args,
        &observation,
        &no_queue_policy(required(true)),
        &temp.path().join("ledger.json"),
        &mut ledger,
        Some(&control),
    );
    let calls = fs::read_to_string(log).unwrap_or_default();
    assert!(
        matches!(reports[0].decision, StewardDecision::WaitingRequired { .. }),
        "{:?}",
        reports[0]
    );
    assert!(
        reports[0]
            .mutation
            .as_deref()
            .is_some_and(|mutation| mutation.contains(&format!("auto_merge_disabled:{HEAD}"))),
        "{:?}\n{calls}",
        reports[0]
    );
    assert!(calls.contains("disablePullRequestAutoMerge"), "{calls}");
    assert!(!calls.contains("mergePullRequest("), "{calls}");
    assert!(!calls.contains("enablePullRequestAutoMerge"), "{calls}");
}

/// Run one apply pass over the approved, clean, armed PR carrying `labels`,
/// with `opt_out` as the steward's opt-out label.
#[cfg(unix)]
fn armed_pass(labels: &[&str], opt_out: &str) -> (PrReport, String) {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let fixture = Fixture {
        armed: true,
        census_labels: labels,
        live_labels: labels,
        ..Fixture::approved_clean()
    };
    let actions = fake_gh(&temp, &fixture.script(&log));
    let mut pr = observed_pr(true, true);
    pr.fact
        .labels
        .extend(labels.iter().map(|label| (*label).to_owned()));
    let observation = observation(pr);
    let args = StewardCommandArgs {
        autonomy: crate::app::merge_steward_cmd::autonomy_pass::Control::default(),
        repos: vec!["owner/repo".to_owned()],
        base: "main".to_owned(),
        opt_out_label: opt_out.to_owned(),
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
        infra_rerun: crate::app::merge_steward_cmd::InfraRerunMode::Off,
        pass_budget: None,
        pass_deadline: None,
        invariants: None,
        apply: true,
        ledger: None,
    };
    let mut ledger = StewardLedger::default();
    let control = mutation_control(&temp, "studio", "studio");
    let mut policy = no_queue_policy(required(true));
    policy.opt_out_label = opt_out.to_owned();
    let (mut reports, _failed) = apply_pr_plans(
        &actions,
        &args,
        &observation,
        &policy,
        &temp.path().join("ledger.json"),
        &mut ledger,
        Some(&control),
    );
    (
        reports.remove(0),
        fs::read_to_string(log).unwrap_or_default(),
    )
}

/// A held, approved, armed PR is disarmed, never merged: the hold denies
/// admission, so an arm left on it would let GitHub land the head with no
/// steward decision. Run at the production default, where
/// `shipyard:no-auto-merge` is the opt-out label and classifies `OptedOut`,
/// and with another opt-out label, where it classifies `ExcludedLabel`. Every
/// exclusion label disarms, `owner-decision` too (`held_withdrawal`;
/// Generous-Corp/pulp#13207), and exactly once.
#[cfg(unix)]
#[test]
fn an_armed_request_on_a_held_pr_is_disarmed() {
    for opt_out in ["shipyard:no-auto-merge", "steward:skip"] {
        for held in [
            "shipyard:hold",
            "Shipyard:Hold",
            "shipyard:no-auto-merge",
            "owner-decision",
        ] {
            let (report, calls) = armed_pass(&[held], opt_out);
            assert!(
                matches!(
                    report.decision,
                    StewardDecision::ExcludedLabel { .. } | StewardDecision::OptedOut
                ),
                "{opt_out} {held}: {report:?}"
            );
            assert!(
                report.mutation.as_deref().is_some_and(
                    |mutation| mutation.contains(&format!("disarmed_held:{held}:{HEAD}"))
                ),
                "{opt_out} {held}: {report:?}\n{calls}"
            );
            assert_eq!(
                calls.matches("disablePullRequestAutoMerge").count(),
                1,
                "{calls}"
            );
            assert!(!calls.contains("mergePullRequest("), "{calls}");
            assert!(!calls.contains("enablePullRequestAutoMerge"), "{calls}");
        }
    }
    // The production default classifies `shipyard:no-auto-merge` OptedOut:
    // the disarm reads the label, not the classification.
    let (report, _) = armed_pass(&["shipyard:no-auto-merge"], "shipyard:no-auto-merge");
    assert_eq!(report.decision, StewardDecision::OptedOut);
}

/// The shapes the live repositories show: the canonical job's check run from
/// github-actions (app 15368), and a status of the same name that the job
/// posts with its `GITHUB_TOKEN`, so its creator is `github-actions[bot]`.
/// Either satisfies the bound rule, as GitHub's branch protection counts it;
/// a status of that name from any other creator never does; and a refusing
/// status refuses even when the job's check run is green, because the job
/// succeeds whenever it posts a verdict.
#[cfg(unix)]
#[test]
fn an_app_bound_rule_counts_that_apps_check_run_or_status_and_no_one_elses_status() {
    let both = run(&Fixture {
        status: Some("SUCCESS"),
        ..Fixture::approved_clean()
    });
    assert_eq!(both.decision, StewardDecision::ArmMergeQueue);
    assert_eq!(both.mutation, Some(format!("merged_exact_head:{HEAD}")));

    // The job renamed away from the context: only the Actions status remains.
    let status_only = run(&Fixture {
        check_run: false,
        status: Some("SUCCESS"),
        ..Fixture::approved_clean()
    });
    assert_eq!(status_only.decision, StewardDecision::ArmMergeQueue);
    assert_eq!(
        status_only.mutation,
        Some(format!("merged_exact_head:{HEAD}")),
        "{:?}\n{}",
        status_only.error,
        status_only.calls
    );

    for creator in [
        ("octocat", 583_231),
        ("someone-elses-app[bot]", 99_999),
        // The Actions login without its user ID is not the Actions bot.
        ("github-actions[bot]", 1),
    ] {
        let spoofed = run(&Fixture {
            check_run: false,
            status: Some("SUCCESS"),
            status_creator: creator,
            ..Fixture::approved_clean()
        });
        assert_eq!(
            spoofed.decision,
            StewardDecision::WaitingRequired {
                contexts: vec![format!("review-verdict (app_id={ACTIONS_APP})")]
            },
            "{creator:?}"
        );
        assert_no_write(&spoofed);
    }

    let refused = run(&Fixture {
        status: Some("FAILURE"),
        ..Fixture::approved_clean()
    });
    assert!(
        matches!(&refused.decision, StewardDecision::RequiredFailed { contexts }
            if contexts.iter().all(|context| context.starts_with("review-verdict "))),
        "{:?}",
        refused.decision
    );
    assert_no_write(&refused);

    let pending = run(&Fixture {
        check_run: false,
        status: Some("PENDING"),
        ..Fixture::approved_clean()
    });
    assert_eq!(
        pending.decision,
        StewardDecision::WaitingRequired {
            contexts: vec![format!("review-verdict (app_id={ACTIONS_APP})")]
        }
    );
    assert_no_write(&pending);
}

/// The PR as GitHub reports it while the steward's own failed recovery status
/// and its `needs-agent` label are still on the head: everything required is
/// green, but that red non-required status holds the merge state at UNSTABLE.
fn recovery_flagged_pr_json() -> String {
    pr_json_with_status(HEAD, true, false, None)
        .replace(r#""mergeStateStatus":"CLEAN""#, r#""mergeStateStatus":"UNSTABLE""#)
        .replace(r#""labels":[]"#, r#""labels":[{"name":"shipyard:needs-agent"}]"#)
        .replace(
            "]}",
            &format!(
                r#",{{"__typename":"StatusContext","context":"{RECOVERY_CONTEXT}","state":"FAILURE","createdAt":"2026-10-30T00:03:00Z"}}]}}"#
            ),
        )
}

/// The same PR once the clear has landed: label gone, recovery status green,
/// merge state CLEAN.
fn recovery_cleared_pr_json() -> String {
    pr_json_with_status(HEAD, true, false, None).replace(
        "]}",
        &format!(
            r#",{{"__typename":"StatusContext","context":"{RECOVERY_CONTEXT}","state":"SUCCESS","createdAt":"2026-10-30T00:04:00Z"}}]}}"#
        ),
    )
}

/// Run one full steward pass over a recovery-flagged, otherwise-ready head.
/// The fake GitHub reports the cleared shape only after the steward has
/// written its success recovery status, and reports `cleared_merge_state`
/// as the merge state from then on.
fn run_recovery_clear_pass(cleared_merge_state: &str) -> (PrReport, String) {
    run_recovery_clear_pass_under(cleared_merge_state, &no_queue_policy(required(true)), &[])
}

/// Append completed check runs no rule requires to a PR JSON rollup.
fn with_extra_checks(json: &str, extra: &[(&str, &str)]) -> String {
    use std::fmt::Write as _;
    let rows = extra
        .iter()
        .enumerate()
        .fold(String::new(), |mut rows, (index, (name, conclusion))| {
            let _ = write!(
                rows,
                r#",{{"__typename":"CheckRun","name":"{name}","status":"COMPLETED","conclusion":"{conclusion}","completedAt":"2026-10-30T00:00:30Z","detailsUrl":"https://github.com/owner/repo/actions/runs/{}"}}"#,
                400 + index
            );
            rows
        });
    let end = json.rfind("]}").expect("rollup end");
    format!("{}{rows}{}", &json[..end], &json[end..])
}

fn run_recovery_clear_pass_under(
    cleared_merge_state: &str,
    policy: &StewardPolicy,
    extra: &[(&str, &str)],
) -> (PrReport, String) {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let marker = temp.path().join("recovery-cleared");
    let base = Fixture::approved_clean().script(&log);
    let live_line = format!(
        r#"  "pr view "*) printf '%s' '{}' ;;"#,
        pr_json_with_status(HEAD, true, false, None)
    );
    assert!(base.contains(&live_line), "fixture shape changed");
    let cleared = with_extra_checks(
        &recovery_cleared_pr_json().replace("\"CLEAN\"", &format!("\"{cleared_merge_state}\"")),
        extra,
    );
    let flagged = with_extra_checks(&recovery_flagged_pr_json(), extra);
    let script = base.replace(
        &live_line,
        &format!(
            r#"  *"-X POST repos/owner/repo/statuses/{HEAD}"*) : > '{marker}'; printf '%s' '{{}}' ;;
  *"-X DELETE repos/owner/repo/issues/42/labels/"*) printf '%s' '{{}}' ;;
  "api repos/owner/repo/pulls/42") printf '%s' '{{"state":"open","head":{{"sha":"{HEAD}"}}}}' ;;
  "pr view "*) if [ -e '{marker}' ]; then printf '%s' '{cleared}'; else printf '%s' '{flagged}'; fi ;;"#,
            marker = marker.display(),
        ),
    );
    let actions = fake_gh(&temp, &script);
    let mut pr = parse_pr(
        &serde_json::from_str(&flagged).expect("PR json"),
        &BTreeMap::new(),
    )
    .expect("PR");
    pr.fact.checks.push(
        crate::app::merge_steward_cmd::observation::parse_rest_check(
            &serde_json::from_str(&rest_check_run(true)).expect("check run"),
        )
        .expect("check run"),
    );
    let observation = observation(pr);
    let args = StewardCommandArgs {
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
        infra_rerun: crate::app::merge_steward_cmd::InfraRerunMode::Off,
        pass_budget: None,
        pass_deadline: None,
        invariants: None,
        apply: true,
        ledger: None,
    };
    let mut ledger = StewardLedger::default();
    let control = mutation_control(&temp, "studio", "studio");
    let (mut reports, _failed) = apply_pr_plans(
        &actions,
        &args,
        &observation,
        policy,
        &temp.path().join("ledger.json"),
        &mut ledger,
        Some(&control),
    );
    let calls = fs::read_to_string(log).unwrap_or_default();
    (reports.remove(0), calls)
}

/// A pass that clears the steward's own stale recovery signal from an
/// otherwise-ready head merges it in that same pass, instead of leaving it to
/// wait on the UNSTABLE merge state the cleared status caused.
#[cfg(unix)]
#[test]
fn clearing_a_stale_recovery_signal_merges_the_ready_head_in_the_same_pass() {
    let (report, calls) = run_recovery_clear_pass("CLEAN");
    assert!(report.error.is_none(), "{report:?}\n{calls}");
    assert_eq!(report.decision, StewardDecision::ArmMergeQueue, "{calls}");
    assert_eq!(
        report.mutation,
        Some(format!("needs_agent_cleared,merged_exact_head:{HEAD}")),
        "{calls}"
    );
    // The clear is written before the merge, and the merge is exact-head.
    let clear = calls.find("state=success").expect("recovery clear");
    let merge = calls.find("mergePullRequest(").expect("merge");
    assert!(clear < merge, "{calls}");
    assert!(calls.contains(&format!("head={HEAD}")), "{calls}");
    assert_eq!(calls.matches("mergePullRequest(").count(), 1, "{calls}");
}

/// When GitHub still reports UNSTABLE after the clear and the base's
/// `unstable_advisory_checks` list is unknown, the pass merges nothing: the
/// re-read is a live classification, not a waiver of the CLEAN requirement.
#[cfg(unix)]
#[test]
fn a_head_still_unstable_after_the_clear_waits_for_the_next_pass() {
    let (report, calls) = run_recovery_clear_pass("UNSTABLE");
    assert!(report.error.is_none(), "{report:?}\n{calls}");
    assert_eq!(
        report.decision,
        StewardDecision::WaitingRequired {
            contexts: vec!["github-merge-state:CLEAN (current=UNSTABLE)".to_owned()]
        }
    );
    assert_eq!(report.mutation.as_deref(), Some("needs_agent_cleared"));
    assert_no_write(&Outcome {
        decision: report.decision.clone(),
        mutation: report.mutation.clone(),
        error: None,
        calls: calls.clone(),
        ledger: StewardLedger::default(),
        temp: tempfile::tempdir().expect("temp"),
    });
}

/// A no-queue policy as the steward reads it from a base config: `listed` is
/// `[auto_merge] unstable_advisory_checks`, `None` when unknown.
fn unstable_policy(listed: Option<&[&str]>) -> StewardPolicy {
    let mut policy = no_queue_policy(required(true));
    policy.ejection_guards.unstable_advisory_checks =
        listed.map(|names| names.iter().map(|name| (*name).to_owned()).collect());
    policy
}

/// The approved head as GitHub reports it `UNSTABLE`, with the required
/// `macos` check concluding `macos` and `extra` rollup rows (checks no rule
/// requires) appended. A name starting `status:` is a commit status with that
/// context and state; any other is a completed check run with that
/// conclusion, or a queued one when the conclusion is `QUEUED`.
fn unstable_pr_json(macos: &str, extra: &[(&str, &str)]) -> String {
    use std::fmt::Write as _;
    let rows = extra
        .iter()
        .enumerate()
        .fold(String::new(), |mut rows, (index, (name, outcome))| {
            if let Some(context) = name.strip_prefix("status:") {
                let _ = write!(
                    rows,
                    r#",{{"__typename":"StatusContext","context":"{context}","state":"{outcome}","createdAt":"2026-10-30T00:00:4{index}Z"}}"#
                );
            } else if *outcome == "QUEUED" {
                let _ = write!(
                    rows,
                    r#",{{"__typename":"CheckRun","name":"{name}","status":"QUEUED","conclusion":null,"completedAt":null,"detailsUrl":"https://github.com/owner/repo/actions/runs/{}"}}"#,
                    300 + index
                );
            } else {
                let _ = write!(
                    rows,
                    r#",{{"__typename":"CheckRun","name":"{name}","status":"COMPLETED","conclusion":"{outcome}","completedAt":"2026-10-30T00:00:30Z","detailsUrl":"https://github.com/owner/repo/actions/runs/{}"}}"#,
                    300 + index
                );
            }
            rows
        });
    let macos_row = if macos == "IN_PROGRESS" {
        r#""status":"IN_PROGRESS","conclusion":null,"completedAt":null"#.to_owned()
    } else {
        format!(
            r#""status":"COMPLETED","conclusion":"{macos}","completedAt":"2026-10-30T00:00:00Z""#
        )
    };
    let json = pr_json_with_status(HEAD, true, false, None)
        .replace(
            r#""mergeStateStatus":"CLEAN""#,
            r#""mergeStateStatus":"UNSTABLE""#,
        )
        .replace(
            r#""status":"COMPLETED","conclusion":"SUCCESS","completedAt":"2026-10-30T00:00:00Z""#,
            &macos_row,
        )
        .replace("]}", &format!("{rows}]}}"));
    if macos == "MISSING" {
        let start = json
            .find(r#"{"__typename":"CheckRun","name":"macos""#)
            .expect("macos row");
        let end = start + json[start..].find('}').expect("row end") + 1;
        let tail = &json[end..];
        let tail = tail.strip_prefix(',').unwrap_or(tail);
        return format!("{}{tail}", &json[..start]);
    }
    json
}

/// One steward pass (classify the census row, then mutate) over a head the
/// census and the final live read both report as `census` and `live`.
fn run_unstable(policy: &StewardPolicy, census: &str, live: &str) -> Outcome {
    run_unstable_reads(policy, census, live, live)
}

/// [`run_unstable`], with the last live read (the final revalidation under
/// the merge guard) reporting `final_live` while every earlier one reports
/// `live`.
fn run_unstable_reads(
    policy: &StewardPolicy,
    census: &str,
    live: &str,
    final_live: &str,
) -> Outcome {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let reads = temp.path().join("pr-view-reads");
    let base = Fixture::approved_clean().script(&log);
    let live_line = format!(
        r#"  "pr view "*) printf '%s' '{}' ;;"#,
        pr_json_with_status(HEAD, true, false, None)
    );
    assert!(base.contains(&live_line), "fixture shape changed");
    // The final revalidation is the pass's second live `pr view`; the first is
    // the pre-guard live re-read.
    let script = base.replace(
        &live_line,
        &format!(
            r#"  "pr view "*) printf x >> '{reads}'; if [ "$(wc -c < '{reads}' | tr -d ' ')" -ge 2 ]; then printf '%s' '{final_live}'; else printf '%s' '{live}'; fi ;;"#,
            reads = reads.display()
        ),
    );
    let actions = fake_gh(&temp, &script);
    let mut pr = parse_pr(
        &serde_json::from_str(census).expect("PR json"),
        &BTreeMap::new(),
    )
    .expect("PR");
    pr.fact.checks.push(
        crate::app::merge_steward_cmd::observation::parse_rest_check(
            &serde_json::from_str(&rest_check_run(true)).expect("check run"),
        )
        .expect("check run"),
    );
    let observation = observation(pr.clone());
    let mut ledger = StewardLedger::default();
    let control = mutation_control(&temp, "studio", "studio");
    let ledger_path = temp.path().join("ledger.json");
    let context = mutation_apply_context(&actions, &observation, &ledger_path, &control);
    let decision = classify_pr(&pr.fact, policy, &BTreeMap::new());
    let (mutation, error) = mutate_pr(&context, &pr, policy, &decision, &mut ledger);
    let calls = fs::read_to_string(log).unwrap_or_default();
    Outcome {
        decision,
        mutation,
        error,
        calls,
        ledger,
        temp,
    }
}

fn assert_merged(outcome: &Outcome) {
    assert_eq!(
        outcome.decision,
        StewardDecision::ArmMergeQueue,
        "{}",
        outcome.calls
    );
    assert!(
        outcome.error.is_none(),
        "{:?}\n{}",
        outcome.error,
        outcome.calls
    );
    assert_eq!(outcome.calls.matches("mergePullRequest(").count(), 1);
    assert!(
        outcome.calls.contains(&format!("head={HEAD}")),
        "{}",
        outcome.calls
    );
}

/// GitHub reports UNSTABLE because only a check the base lists advisory is
/// red; every required check is green and the head is approved, so the
/// steward merges it by exact head and names the advisory check.
#[cfg(unix)]
#[test]
fn unstable_head_red_only_in_an_advisory_check_is_merged() {
    let json = unstable_pr_json("SUCCESS", &[("zizmor (report only)", "FAILURE")]);
    let outcome = run_unstable(
        &unstable_policy(Some(&["zizmor (report only)"])),
        &json,
        &json,
    );
    assert_merged(&outcome);
    assert_eq!(
        outcome.mutation,
        Some(format!(
            "merged_exact_head:{HEAD},advisory_not_green:zizmor_(report_only)"
        ))
    );
}

/// A red or pending check the base does not list holds an UNSTABLE head,
/// even beside a listed one; the list also has to be known at all.
#[cfg(unix)]
#[test]
fn unstable_head_with_an_unlisted_red_or_pending_check_is_not_merged() {
    let policy = unstable_policy(Some(&["zizmor (report only)"]));
    // Control: only the listed check is red.
    let listed_only = unstable_pr_json("SUCCESS", &[("zizmor (report only)", "FAILURE")]);
    assert_merged(&run_unstable(&policy, &listed_only, &listed_only));

    for outcome in [
        "FAILURE",
        "QUEUED",
        "CANCELLED",
        "TIMED_OUT",
        "ACTION_REQUIRED",
    ] {
        let json = unstable_pr_json(
            "SUCCESS",
            &[("zizmor (report only)", "FAILURE"), ("risk-tier", outcome)],
        );
        let held = run_unstable(&policy, &json, &json);
        assert_eq!(
            held.decision,
            StewardDecision::WaitingRequired {
                contexts: vec![
                    UNSTABLE_WAIT.to_owned(),
                    "risk-tier (not in unstable_advisory_checks)".to_owned(),
                ]
            },
            "{outcome}"
        );
        assert_no_write(&held);
    }

    // An unknown list holds even a head red only in that check.
    let held = run_unstable(&unstable_policy(None), &listed_only, &listed_only);
    assert_eq!(
        held.decision,
        StewardDecision::WaitingRequired {
            contexts: vec![UNSTABLE_WAIT.to_owned()]
        }
    );
    assert_no_write(&held);
}

/// An advisory check reported as a commit status admits like a check run;
/// an unlisted red commit status holds.
#[cfg(unix)]
#[test]
fn an_advisory_commit_status_admits_and_an_unlisted_one_holds() {
    let policy = unstable_policy(Some(&["ci/report"]));
    let listed = unstable_pr_json("SUCCESS", &[("status:ci/report", "FAILURE")]);
    let merged = run_unstable(&policy, &listed, &listed);
    assert_merged(&merged);
    assert_eq!(
        merged.mutation,
        Some(format!(
            "merged_exact_head:{HEAD},advisory_not_green:ci/report"
        ))
    );
    let unlisted = unstable_pr_json(
        "SUCCESS",
        &[
            ("status:ci/report", "FAILURE"),
            ("status:ci/other", "PENDING"),
        ],
    );
    let held = run_unstable(&policy, &unlisted, &unlisted);
    assert_eq!(
        held.decision,
        StewardDecision::WaitingRequired {
            contexts: vec![
                UNSTABLE_WAIT.to_owned(),
                "ci/other (not in unstable_advisory_checks)".to_owned(),
            ]
        }
    );
    assert_no_write(&held);
}

/// A required check that is red, still running, or missing never lands on an
/// UNSTABLE head, whatever the advisory list says, whether the census or only
/// the final live read sees it.
#[cfg(unix)]
#[test]
fn unstable_head_with_a_required_check_not_green_is_never_merged() {
    let policy = unstable_policy(Some(&["zizmor (report only)", "macos"]));
    let green = unstable_pr_json("SUCCESS", &[("zizmor (report only)", "FAILURE")]);
    // Control.
    assert_merged(&run_unstable(&policy, &green, &green));

    for macos in ["FAILURE", "IN_PROGRESS", "MISSING"] {
        let json = unstable_pr_json(macos, &[("zizmor (report only)", "FAILURE")]);
        let census = run_unstable(&policy, &json, &json);
        assert!(
            matches!(
                &census.decision,
                StewardDecision::RequiredFailed { contexts } | StewardDecision::WaitingRequired { contexts }
                    if contexts == &vec!["macos".to_owned()]
            ),
            "{macos}: {:?}",
            census.decision
        );
        assert_no_write(&census);

        let live_only = run_unstable_reads(&policy, &green, &green, &json);
        assert_eq!(
            live_only.decision,
            StewardDecision::ArmMergeQueue,
            "{macos}"
        );
        assert_no_write(&live_only);
    }
}

/// A refusing `review-verdict` commit status holds an UNSTABLE head even
/// with the approval context listed advisory.
#[cfg(unix)]
#[test]
fn a_refusing_review_verdict_status_holds_an_unstable_head() {
    let policy = unstable_policy(Some(&["review-verdict", "zizmor (report only)"]));
    let refused = unstable_pr_json(
        "SUCCESS",
        &[
            ("zizmor (report only)", "FAILURE"),
            ("status:review-verdict", "FAILURE"),
        ],
    );
    let held = run_unstable(&policy, &refused, &refused);
    assert_ne!(held.decision, StewardDecision::ArmMergeQueue);
    assert_no_write(&held);
    // Control: the same head with the status green merges.
    let agreed = unstable_pr_json(
        "SUCCESS",
        &[
            ("zizmor (report only)", "FAILURE"),
            ("status:review-verdict", "SUCCESS"),
        ],
    );
    assert_merged(&run_unstable(&policy, &agreed, &agreed));
}

/// The steward's own recovery status can never be advisory: red at the
/// census, or turning red only at the final live read, it holds the head.
#[cfg(unix)]
#[test]
fn the_stewards_own_red_recovery_status_holds_an_unstable_head() {
    let policy = unstable_policy(Some(&[RECOVERY_CONTEXT, "zizmor (report only)"]));
    let green = unstable_pr_json("SUCCESS", &[("zizmor (report only)", "FAILURE")]);
    let flagged = unstable_pr_json(
        "SUCCESS",
        &[
            ("zizmor (report only)", "FAILURE"),
            (&format!("status:{RECOVERY_CONTEXT}"), "FAILURE"),
        ],
    );
    // Control.
    assert_merged(&run_unstable(&policy, &green, &green));
    let census = run_unstable(&policy, &flagged, &flagged);
    assert_eq!(
        census.decision,
        StewardDecision::WaitingRequired {
            contexts: vec![
                UNSTABLE_WAIT.to_owned(),
                format!("{RECOVERY_CONTEXT} (not in unstable_advisory_checks)"),
            ]
        }
    );
    assert!(crate::merge_steward::waits_only_on_recovery_status(
        match &census.decision {
            StewardDecision::WaitingRequired { contexts } => contexts,
            other => panic!("{other:?}"),
        }
    ));
    assert_no_write(&census);
    let final_only = run_unstable_reads(&policy, &green, &green, &flagged);
    assert_eq!(final_only.decision, StewardDecision::ArmMergeQueue);
    assert_no_write(&final_only);
}

/// GitHub says UNSTABLE but every check the steward sees is green: nothing
/// explains the state, so it holds rather than guess.
#[cfg(unix)]
#[test]
fn an_unexplained_unstable_state_holds() {
    let json = unstable_pr_json("SUCCESS", &[("zizmor (report only)", "SUCCESS")]);
    let held = run_unstable(
        &unstable_policy(Some(&["zizmor (report only)"])),
        &json,
        &json,
    );
    assert_eq!(
        held.decision,
        StewardDecision::WaitingRequired {
            contexts: vec![
                UNSTABLE_WAIT.to_owned(),
                "unstable-without-a-visible-non-green-check".to_owned(),
            ]
        }
    );
    assert_no_write(&held);
}

/// A held head reports each advisory entry that matches no check on it, so
/// a typo or a renamed job is visible; it admits nothing.
#[test]
fn an_advisory_entry_matching_no_check_is_reported_on_a_held_head() {
    let json = unstable_pr_json("SUCCESS", &[("zizmor (report only)", "FAILURE")]);
    let mut pr = parse_pr(
        &serde_json::from_str(&json).expect("PR json"),
        &BTreeMap::new(),
    )
    .expect("PR")
    .fact;
    pr.checks.push(
        crate::app::merge_steward_cmd::observation::parse_rest_check(
            &serde_json::from_str(&rest_check_run(true)).expect("check run"),
        )
        .expect("check run"),
    );
    assert_eq!(
        classify_pr(
            &pr,
            &unstable_policy(Some(&["zizmor(report only)"])),
            &BTreeMap::new()
        ),
        StewardDecision::WaitingRequired {
            contexts: vec![
                UNSTABLE_WAIT.to_owned(),
                "zizmor (report only) (not in unstable_advisory_checks)".to_owned(),
                "unstable_advisory_checks entry matches no check: zizmor(report only)".to_owned(),
            ]
        }
    );
}

/// A valid advisory entry does not let an unmatched entry bypass the hold.
#[test]
fn an_unmatched_advisory_entry_holds_even_when_another_advisory_is_red() {
    let json = unstable_pr_json("SUCCESS", &[("zizmor (report only)", "FAILURE")]);
    let mut pr = parse_pr(
        &serde_json::from_str(&json).expect("PR json"),
        &BTreeMap::new(),
    )
    .expect("PR")
    .fact;
    pr.checks.push(
        crate::app::merge_steward_cmd::observation::parse_rest_check(
            &serde_json::from_str(&rest_check_run(true)).expect("check run"),
        )
        .expect("check run"),
    );
    assert_eq!(
        classify_pr(
            &pr,
            &unstable_policy(Some(&["zizmor (report only)", "renamed-check"])),
            &BTreeMap::new()
        ),
        StewardDecision::WaitingRequired {
            contexts: vec![
                UNSTABLE_WAIT.to_owned(),
                "unstable_advisory_checks entry matches no check: renamed-check".to_owned(),
            ]
        }
    );
}

const UNSTABLE_WAIT: &str = "github-merge-state:CLEAN (current=UNSTABLE)";

/// With the list known, a head GitHub still reports UNSTABLE after the clear,
/// red only in an advisory check, merges in the same pass.
#[cfg(unix)]
#[test]
fn a_head_still_unstable_after_the_clear_merges_when_only_advisory_checks_are_red() {
    let (report, calls) = run_recovery_clear_pass_under(
        "UNSTABLE",
        &unstable_policy(Some(&["zizmor (report only)"])),
        &[("zizmor (report only)", "FAILURE")],
    );
    assert!(report.error.is_none(), "{report:?}\n{calls}");
    assert_eq!(report.decision, StewardDecision::ArmMergeQueue, "{calls}");
    assert_eq!(
        report.mutation,
        Some(format!(
            "needs_agent_cleared,merged_exact_head:{HEAD},advisory_not_green:zizmor_(report_only)"
        )),
        "{calls}"
    );
    let clear = calls.find("state=success").expect("recovery clear");
    let merge = calls.find("mergePullRequest(").expect("merge");
    assert!(clear < merge, "{calls}");
}

/// An approved UNSTABLE head, red only in the advisory zizmor, as the census
/// holds it.
fn identity_base_pr() -> StewardPullRequest {
    let json = unstable_pr_json("SUCCESS", &[("zizmor (report only)", "FAILURE")]);
    let mut pr = parse_pr(
        &serde_json::from_str(&json).expect("PR json"),
        &BTreeMap::new(),
    )
    .expect("PR")
    .fact;
    pr.checks.push(
        crate::app::merge_steward_cmd::observation::parse_rest_check(
            &serde_json::from_str(&rest_check_run(true)).expect("check run"),
        )
        .expect("check run"),
    );
    pr
}

/// One completed observation.
fn observed(
    name: &str,
    source: crate::merge_steward::StewardCheckSource,
    app: Option<u64>,
    run: Option<u64>,
    conclusion: &str,
    id: u64,
) -> StewardCheck {
    StewardCheck {
        name: name.to_owned(),
        source,
        app_id: app,
        status: "COMPLETED".to_owned(),
        conclusion: Some(conclusion.to_owned()),
        run_id: run,
        observed_at: Some(format!("2026-10-30T00:00:{:02}Z", id % 60)),
        check_id: Some(id),
        description: None,
    }
}

fn identity_classify(pr: &StewardPullRequest, advisory: &[&str]) -> StewardDecision {
    classify_pr(pr, &unstable_policy(Some(advisory)), &BTreeMap::new())
}

fn held_by(name: &str) -> StewardDecision {
    StewardDecision::WaitingRequired {
        contexts: vec![
            UNSTABLE_WAIT.to_owned(),
            format!("{name} (not in unstable_advisory_checks)"),
        ],
    }
}

/// No green check run can stand in for a red one: every check-run
/// observation is judged on its own (both reads return only the latest run
/// per check), so a newer green of the same name, from the same workflow run
/// (a matrix sibling), another run or another app, never hides a red one.
/// Names compare exactly: a green `lint` does not hide a red `Lint`, and
/// listing `lint` does not waive `Lint`.
#[test]
fn no_green_check_run_hides_a_red_one_and_names_compare_exactly() {
    use crate::merge_steward::StewardCheckSource::CheckRun;
    let zizmor = ["zizmor (report only)"];
    // Control: only the advisory zizmor is red.
    assert_eq!(
        identity_classify(&identity_base_pr(), &zizmor),
        StewardDecision::ArmMergeQueue
    );
    for (run, app) in [
        (500, Some(ACTIONS_APP)),
        (501, Some(ACTIONS_APP)),
        (500, Some(99)),
    ] {
        let mut pr = identity_base_pr();
        pr.checks.push(observed(
            "build",
            CheckRun,
            Some(ACTIONS_APP),
            Some(500),
            "FAILURE",
            10,
        ));
        pr.checks
            .push(observed("build", CheckRun, app, Some(run), "SUCCESS", 11));
        assert_eq!(
            identity_classify(&pr, &zizmor),
            held_by("build"),
            "run {run} app {app:?}"
        );
    }
    let mut pr = identity_base_pr();
    pr.checks.push(observed(
        "Lint",
        CheckRun,
        Some(ACTIONS_APP),
        Some(500),
        "FAILURE",
        10,
    ));
    pr.checks.push(observed(
        "lint",
        CheckRun,
        Some(ACTIONS_APP),
        Some(500),
        "SUCCESS",
        11,
    ));
    assert_eq!(
        identity_classify(&pr, &["zizmor (report only)", "lint"]),
        held_by("Lint")
    );
    assert_eq!(
        identity_classify(&pr, &["zizmor (report only)", "Lint"]),
        StewardDecision::ArmMergeQueue
    );
}

/// A commit status superseded by a newer status of the same context is
/// judged on the newer one, as GitHub's combined status is; `Scan` and
/// `scan` are different contexts.
#[test]
fn a_commit_status_is_judged_on_its_newest_status_per_exact_context() {
    use crate::merge_steward::StewardCheckSource::StatusContext;
    let zizmor = ["zizmor (report only)"];
    let mut pr = identity_base_pr();
    pr.checks
        .push(observed("scan", StatusContext, None, None, "FAILURE", 10));
    pr.checks
        .push(observed("scan", StatusContext, None, None, "SUCCESS", 11));
    assert_eq!(
        identity_classify(&pr, &zizmor),
        StewardDecision::ArmMergeQueue
    );
    let mut pr = identity_base_pr();
    pr.checks
        .push(observed("Scan", StatusContext, None, None, "FAILURE", 10));
    pr.checks
        .push(observed("scan", StatusContext, None, None, "SUCCESS", 11));
    assert_eq!(identity_classify(&pr, &zizmor), held_by("Scan"));
}

/// Equal-timestamp status observations are ambiguous; a tied non-green one
/// must keep an UNSTABLE head held instead of letting a green row win.
#[test]
fn a_tied_commit_status_observation_holds_on_the_non_green_row() {
    use crate::merge_steward::StewardCheckSource::StatusContext;
    let mut pr = identity_base_pr();
    let mut red = observed("scan", StatusContext, None, None, "FAILURE", 10);
    red.check_id = None;
    let mut green = observed("scan", StatusContext, None, None, "SUCCESS", 10);
    green.check_id = None;
    pr.checks.push(red);
    pr.checks.push(green);
    assert_eq!(
        identity_classify(&pr, &["zizmor (report only)"]),
        held_by("scan")
    );
}

/// A check name with a newline or spaces stays one token in the mutation.
#[cfg(unix)]
#[test]
fn a_hostile_check_name_cannot_split_the_mutation_or_summary_line() {
    let name = "evil\\nok=1, x;y|z";
    let json = unstable_pr_json("SUCCESS", &[(name, "FAILURE")]);
    let outcome = run_unstable(&unstable_policy(Some(&["evil\nok=1, x;y|z"])), &json, &json);
    assert_merged(&outcome);
    let mutation = outcome.mutation.expect("mutation");
    assert!(
        !mutation.contains('\n') && !mutation.contains(' '),
        "{mutation:?}"
    );
    assert_eq!(mutation.matches(',').count(), 1, "{mutation:?}");
}

/// The final revalidation under the merge guard holds on its own: the census
/// and the pre-guard read are mergeable, and only the final read sees an
/// unlisted check red, so nothing merges. Its re-classification refuses
/// first; the explicit merge-state term after it re-checks the same read.
#[cfg(unix)]
#[test]
fn the_final_live_read_alone_refuses_an_unlisted_red_check() {
    let policy = unstable_policy(Some(&["zizmor (report only)"]));
    let green = unstable_pr_json("SUCCESS", &[("zizmor (report only)", "FAILURE")]);
    // Control: green on every read merges, after two live reads.
    let merged = run_unstable_reads(&policy, &green, &green, &green);
    assert_merged(&merged);
    let reads = merged
        .calls
        .lines()
        .filter(|line| line.starts_with("pr view "))
        .count();
    assert_eq!(reads, 2, "{}", merged.calls);

    let unlisted_red = unstable_pr_json(
        "SUCCESS",
        &[
            ("zizmor (report only)", "FAILURE"),
            ("risk-tier", "FAILURE"),
        ],
    );
    let held = run_unstable_reads(&policy, &green, &green, &unlisted_red);
    assert_eq!(held.decision, StewardDecision::ArmMergeQueue);
    assert!(
        held.mutation
            .as_deref()
            .is_some_and(|m| m.contains("skipped_after_final_live_revalidation")),
        "{:?}\n{}",
        held.mutation,
        held.calls
    );
    assert_no_write(&held);
}

/// danielraffel/v8-builder#69 as GitHub reported it while it sat UNSTABLE
/// for ten hours: both required checks (`review-verdict`, `unit-tests`,
/// app-bound) green, `review-verdict` also present as a commit status, and
/// only the report-only zizmor job red. Listed advisory, it is admitted;
/// unlisted (or with no list) it holds. The duplicate `review-verdict`
/// copies from other producers never hold it.
#[test]
fn v8_builder_69_is_admitted_once_zizmor_is_advisory() {
    const V8_HEAD: &str = "3573681990d2eede3af8e5835f9532bcaa77f279";
    let rollup = r#"[
        {"__typename":"CheckRun","name":"zizmor (report only)","status":"COMPLETED","conclusion":"FAILURE","completedAt":"2026-11-18T01:03:16Z","detailsUrl":"https://github.com/danielraffel/v8-builder/actions/runs/44212755939/job/134494964357"},
        {"__typename":"CheckRun","name":"review-verdict","status":"COMPLETED","conclusion":"SUCCESS","completedAt":"2026-11-18T10:44:44Z","detailsUrl":"https://github.com/danielraffel/v8-builder/actions/runs/44212752922/job/134746210269"},
        {"__typename":"CheckRun","name":"unit-tests","status":"COMPLETED","conclusion":"SUCCESS","completedAt":"2026-11-18T01:03:13Z","detailsUrl":"https://github.com/danielraffel/v8-builder/actions/runs/44212755975/job/134494964776"},
        {"__typename":"StatusContext","context":"review-verdict","state":"SUCCESS","createdAt":"2026-11-18T10:44:40Z"}
    ]"#;
    let json = format!(
        r#"{{"id":"PR_kw69","number":69,"state":"OPEN","isDraft":false,"baseRefName":"main","headRefOid":"{V8_HEAD}","headRefName":"ci/two-reviews","mergeStateStatus":"UNSTABLE","autoMergeRequest":null,"labels":[],"statusCheckRollup":{rollup}}}"#
    );
    let mut pr = parse_pr(
        &serde_json::from_str(&json).expect("PR json"),
        &BTreeMap::new(),
    )
    .expect("PR")
    .fact;
    // The census hydrates the head's check runs over REST (latest per check).
    for (id, run, name, conclusion, completed) in [
        (
            134_746_210_269_u64,
            44_212_752_922_u64,
            "review-verdict",
            "success",
            "2026-11-18T10:44:44Z",
        ),
        (
            134_494_964_776,
            44_212_755_975,
            "unit-tests",
            "success",
            "2026-11-18T01:03:13Z",
        ),
        (
            134_494_964_357,
            44_212_755_939,
            "zizmor (report only)",
            "failure",
            "2026-11-18T01:03:16Z",
        ),
    ] {
        pr.checks.push(
            crate::app::merge_steward_cmd::observation::parse_rest_check(
                &serde_json::from_str(&format!(
                    r#"{{"id":{id},"name":"{name}","head_sha":"{V8_HEAD}","status":"completed","conclusion":"{conclusion}","started_at":"2026-11-18T01:03:05Z","completed_at":"{completed}","details_url":"https://github.com/danielraffel/v8-builder/actions/runs/{run}/job/{id}","app":{{"id":{ACTIONS_APP},"slug":"github-actions"}}}}"#
                ))
                .expect("check run"),
            )
            .expect("check run"),
        );
    }
    let policy = |listed: Option<&[&str]>| {
        let mut policy = no_queue_policy(vec![
            RequiredCheck {
                context: "review-verdict".to_owned(),
                app_id: Some(ACTIONS_APP),
            },
            RequiredCheck {
                context: "unit-tests".to_owned(),
                app_id: Some(ACTIONS_APP),
            },
        ]);
        policy.ejection_guards.unstable_advisory_checks =
            listed.map(|names| names.iter().map(|name| (*name).to_owned()).collect());
        policy
    };
    assert_eq!(
        classify_pr(
            &pr,
            &policy(Some(&["zizmor (report only)"])),
            &BTreeMap::new()
        ),
        StewardDecision::ArmMergeQueue
    );
    for listed in [None, Some(&[][..]), Some(&["unit-tests"][..])] {
        assert!(
            matches!(
                classify_pr(&pr, &policy(listed), &BTreeMap::new()),
                StewardDecision::WaitingRequired { contexts } if contexts[0] == UNSTABLE_WAIT
            ),
            "{listed:?}"
        );
    }
}

/// `[auto_merge] adopt_bot_authors`, through the pass's own reads: the base
/// config, the adopted bot's check read, classification, and the live
/// revalidation before the exact-head merge.
#[cfg(unix)]
mod bot_adoption {
    use super::*;
    use crate::app::merge_steward_cmd::observation::with_adoptable_bot_checks;

    const ADOPTS: &str = r#"printf '%s\n' '[auto_merge]' 'arm_requires_head_approval = true' 'reviewer_identities = ["shipyard-review[bot]"]' 'adopt_bot_authors = ["dependabot"]'"#;
    const MALFORMED: &str = r#"printf '%s\n' '[auto_merge]' 'arm_requires_head_approval = true' 'reviewer_identities = ["shipyard-review[bot]"]' 'adopt_bot_authors = "dependabot"'"#;

    /// A Dependabot pull request numbered `number`, with the label the
    /// steward gave it while it was unadmissible; `rollup` adds the live
    /// view's check rollup, `draft`/`state` its census facts.
    fn bot_pr_json_with(
        number: u64,
        rollup: bool,
        draft: bool,
        state: &str,
        extra: &str,
    ) -> String {
        let rollup = if rollup {
            r#","statusCheckRollup":[{"__typename":"CheckRun","name":"macos","status":"COMPLETED","conclusion":"SUCCESS","completedAt":"2026-10-30T00:00:00Z","detailsUrl":"https://github.com/owner/repo/actions/runs/100"}]"#
        } else {
            ""
        };
        format!(
            r#"{{"id":"PR_kw{number}","number":{number},"state":"OPEN","isDraft":{draft},"baseRefName":"main","headRefOid":"{HEAD}","headRefName":"dependabot/github_actions/group","mergeStateStatus":"{state}","autoMergeRequest":null,"author":{{"is_bot":true,"login":"app/dependabot"}},"labels":[{{"name":"dependencies"}},{{"name":"shipyard:unmanaged"}}{extra}]{rollup}}}"#
        )
    }

    fn bot_pr_json(rollup: bool) -> String {
        bot_pr_json_with(42, rollup, false, "CLEAN", "")
    }

    fn census_row(json: &str) -> ObservedPr {
        parse_pr(
            &serde_json::from_str(json).expect("PR json"),
            &BTreeMap::new(),
        )
        .expect("PR")
    }

    /// `check_runs` answers the head's check-run read: `None` is the green
    /// `macos` and `review-verdict` (green when `verdict_green`).
    fn script(log: &Path, config: &str, verdict_green: bool, check_runs: Option<&str>) -> String {
        let check_runs = check_runs.map_or_else(
            || {
                format!(
                    r#"printf '%s' '{{"check_runs":[{{"id":9000,"name":"macos","head_sha":"{HEAD}","status":"completed","conclusion":"success","app":{{"id":{ACTIONS_APP},"slug":"github-actions"}}}},{}]}}'"#,
                    rest_check_run(verdict_green)
                )
            },
            str::to_owned,
        );
        format!(
            r#"
# CONFIG_ERROR: this fixture serves its own policy file
printf '%s\n' "$*" >> '{log}'
case "$*" in
  "api repos/owner/repo/git/ref/heads/main") printf '%s' '{{"ref":"refs/heads/main","object":{{"type":"commit","sha":"{BASE}"}}}}' ;;
  *"contents/.shipyard/config.toml"*) {config} ;;
  *"enablePullRequestAutoMerge"*) echo "a server-enforced base must never arm" >&2; exit 92 ;;
  *"mergePullRequest("*) printf '%s' '{{"data":{{"mergePullRequest":{{"pullRequest":{{"number":42,"merged":true}}}}}}}}' ;;
  *"enqueuePullRequest"*) printf '%s' '{{"data":{{"enqueuePullRequest":{{"mergeQueueEntry":{{"position":1}}}}}}}}' ;;
  *"pulls/42/reviews"*) printf '' ;;
  *"issues/42/comments"*) printf '%s\n' '{comments}' ;;
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"baseRefName":"main","timelineItems":{{"filteredCount":0,"pageInfo":{{"hasNextPage":false}},"nodes":[]}}}}}}}}}}'; exit 0 ;;
  *"lastEditedAt"*) printf '%s' '{{"data":{{"node":{{"lastEditedAt":null}}}}}}' ;;
  *"/check-runs?"*) {check_runs} ;;
  *"/statuses?"*) printf '%s' '[]' ;;
  *"commits/{HEAD}"*) printf '%s' '2026-10-30T00:00:00Z' ;;
  *"isInMergeQueue"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"number":42,"state":"OPEN","headRefOid":"{HEAD}","isInMergeQueue":false,"mergeQueueEntry":null,"autoMergeRequest":null,"timelineItems":{{"pageInfo":{{"hasPreviousPage":false}},"nodes":[]}}}}}}}}}}' ;;
  *"stackConfig"*) printf '%s' '{{"data":{{"repository":{{"stackConfig":null,"pullRequest":{{"headRefOid":"{HEAD}","stack":null,"stackEntry":null}}}}}}}}' ;;
  *"stackEntry"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"stack":null,"stackEntry":null}}}}}}}}' ;;
  *"query=query("*"mergeQueue"*) printf '%s' '{{"data":{{"repository":{{"mergeQueue":null}}}}}}' ;;
  "pr view "*) printf '%s' '{live}' ;;
  *) printf '%s' '{{}}' ;;
esac
"#,
            log = log.display(),
            comments = approved(),
            live = bot_pr_json(true),
        )
    }

    fn adopting_policy(actions: &GitHubActions, observation: &RepoObservation) -> StewardPolicy {
        StewardPolicy {
            managed_label: Some(MANAGED_LABEL.to_owned()),
            ejection_guards: crate::app::merge_steward_cmd::generated_paths::read_ejection_guards(
                actions,
                observation,
            ),
            ..no_queue_policy(required(true))
        }
    }

    struct Pass {
        before: StewardDecision,
        decision: StewardDecision,
        hydrated: bool,
        errors: Vec<String>,
        mutation: Option<String>,
        error: Option<String>,
        calls: String,
    }

    /// One pass over the census row the steward observed: policy from the
    /// served base config, the adopted bot's checks, then the PR mutation.
    fn pass(config: &str, verdict_green: bool) -> Pass {
        let temp = tempfile::tempdir().expect("temp");
        let log = temp.path().join("calls");
        let actions = fake_gh(&temp, &script(&log, config, verdict_green, None));
        let census = census_row(&bot_pr_json(false));
        assert!(
            census.fact.checks.is_empty(),
            "the census leaves the rollup out"
        );
        let observation = observation(census.clone());
        let policy = adopting_policy(&actions, &observation);
        let before = classify_pr(&census.fact, &policy, &BTreeMap::new());
        let (adopted, errors) = with_adoptable_bot_checks(&actions, &observation, &policy, None);
        let hydrated = adopted.is_some();
        let observation = adopted.unwrap_or(observation);
        let pr = observation.prs[0].clone();
        let decision = classify_pr(&pr.fact, &policy, &BTreeMap::new());
        let mut ledger = StewardLedger::default();
        let control = mutation_control(&temp, "studio", "studio");
        let ledger_path = temp.path().join("ledger.json");
        let context = mutation_apply_context(&actions, &observation, &ledger_path, &control);
        let (mutation, error) = mutate_pr(&context, &pr, &policy, &decision, &mut ledger);
        Pass {
            before,
            decision,
            hydrated,
            errors,
            mutation,
            error,
            calls: fs::read_to_string(log).unwrap_or_default(),
        }
    }

    #[test]
    fn an_adopted_bot_pull_request_merges_at_its_approved_head() {
        let pass = pass(ADOPTS, true);
        assert_eq!(pass.before, StewardDecision::Unmanaged);
        assert!(pass.hydrated);
        assert!(pass.errors.is_empty(), "{:?}", pass.errors);
        assert_eq!(pass.decision, StewardDecision::ArmMergeQueue);
        assert!(pass.error.is_none(), "{:?}\n{}", pass.error, pass.calls);
        assert!(
            pass.calls.contains("mergePullRequest(") && pass.calls.contains(HEAD),
            "{:?}\n{}",
            pass.mutation,
            pass.calls
        );
    }

    #[test]
    fn a_bot_head_awaiting_its_verdict_is_not_adopted_or_merged() {
        let pass = pass(ADOPTS, false);
        assert!(pass.hydrated);
        assert_eq!(pass.decision, StewardDecision::Unmanaged);
        assert!(!pass.calls.contains("mergePullRequest("), "{}", pass.calls);
    }

    #[test]
    fn a_base_that_adopts_no_bot_reads_and_merges_nothing_more() {
        for config in [
            POLICY_REQUIRED,
            MALFORMED,
            r#"echo "gh: Not Found (HTTP 404)" >&2; exit 1"#,
            r#"echo "HTTP 502: Bad Gateway" >&2; exit 1"#,
        ] {
            let pass = pass(config, true);
            assert!(!pass.hydrated, "{config}");
            assert_eq!(pass.decision, StewardDecision::Unmanaged, "{config}");
            assert!(
                !pass.calls.contains("/check-runs?"),
                "{config}\n{}",
                pass.calls
            );
            assert!(
                !pass.calls.contains("mergePullRequest("),
                "{config}\n{}",
                pass.calls
            );
        }
    }

    /// The census-fact filter, the deadline and the rate-limit stop bound
    /// the extra reads.
    #[test]
    fn bot_check_reads_skip_rows_that_cannot_adopt_and_stop_when_bounded() {
        let temp = tempfile::tempdir().expect("temp");
        let log = temp.path().join("calls");
        let actions = fake_gh(&temp, &script(&log, ADOPTS, true, None));
        let rows = [
            bot_pr_json_with(1, false, true, "CLEAN", ""),
            bot_pr_json_with(2, false, false, "DIRTY", ""),
            bot_pr_json_with(3, false, false, "CONFLICTING", ""),
            bot_pr_json_with(4, false, false, "CLEAN", r#",{"name":"steward:skip"}"#),
            bot_pr_json_with(5, false, false, "CLEAN", r#",{"name":"owner-decision"}"#),
            bot_pr_json_with(6, false, false, "CLEAN", r#",{"name":"5·unresolved"}"#),
        ];
        let mut observation = observation(census_row(&rows[0]));
        observation.prs = rows.iter().map(|row| census_row(row)).collect();
        let policy = adopting_policy(&actions, &observation);
        let (adopted, errors) = with_adoptable_bot_checks(&actions, &observation, &policy, None);
        assert!(adopted.is_none() && errors.is_empty(), "{errors:?}");
        let calls = fs::read_to_string(&log).unwrap_or_default();
        assert!(!calls.contains("/check-runs?"), "{calls}");

        // A queued row is still read: an adopted queued head needs its
        // checks to report `Queued`.
        let mut queued = census_row(&bot_pr_json(false));
        queued.fact.queue_position = Some(0);
        let observation = super::observation(queued);
        let (adopted, errors) = with_adoptable_bot_checks(&actions, &observation, &policy, None);
        assert!(errors.is_empty(), "{errors:?}");
        let adopted = adopted.expect("queued bot row read");
        assert!(!adopted.prs[0].fact.checks.is_empty());

        // A spent deadline reads nothing.
        fs::write(&log, "").expect("reset log");
        let (_, errors) = with_adoptable_bot_checks(
            &actions,
            &observation,
            &policy,
            Some(std::time::Instant::now()),
        );
        assert!(errors.is_empty(), "{errors:?}");
        let calls = fs::read_to_string(&log).unwrap_or_default();
        assert!(!calls.contains("/check-runs?"), "{calls}");
    }

    #[test]
    fn a_rate_limited_bot_check_read_stops_the_rest() {
        let temp = tempfile::tempdir().expect("temp");
        let log = temp.path().join("calls");
        let actions = fake_gh(
            &temp,
            &script(
                &log,
                ADOPTS,
                true,
                Some(r#"echo "HTTP 403: API rate limit exceeded" >&2; exit 1"#),
            ),
        );
        let mut observation = observation(census_row(&bot_pr_json(false)));
        observation.prs = [7, 8]
            .into_iter()
            .map(|number| census_row(&bot_pr_json_with(number, false, false, "CLEAN", "")))
            .collect();
        let policy = adopting_policy(&actions, &observation);
        let (adopted, errors) = with_adoptable_bot_checks(&actions, &observation, &policy, None);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("#7"), "{errors:?}");
        let adopted = adopted.expect("candidates");
        assert!(adopted.prs.iter().all(|pr| pr.fact.checks.is_empty()));
        assert!(adopted.prs.iter().all(
            |pr| classify_pr(&pr.fact, &policy, &BTreeMap::new()) == StewardDecision::Unmanaged
        ));
    }

    /// On a base whose head approval is not required, an adopted bot head
    /// is still enqueued only on an `Approved` exact-head gate: a required
    /// check its own workflow could produce is never enough.
    #[test]
    fn an_adopted_bot_head_is_not_enqueued_on_a_not_required_gate() {
        let temp = tempfile::tempdir().expect("temp");
        let log = temp.path().join("calls");
        let actions = fake_gh(&temp, &script(&log, POLICY_NOT_REQUIRED, true, None));
        let mut observation = observation(census_row(&bot_pr_json(true)));
        observation.merge_queue = true;
        let policy = StewardPolicy {
            merge_queue: true,
            managed_label: Some(MANAGED_LABEL.to_owned()),
            ejection_guards: crate::merge_steward::EjectionGuards {
                adopt_bot_authors: vec!["dependabot".to_owned()],
                ..crate::merge_steward::EjectionGuards::default()
            },
            ..no_queue_policy(required(true))
        };
        let (adopted, _) = with_adoptable_bot_checks(&actions, &observation, &policy, None);
        let observation = adopted.expect("bot row read");
        let pr = observation.prs[0].clone();
        assert_eq!(
            classify_pr(&pr.fact, &policy, &BTreeMap::new()),
            StewardDecision::ArmMergeQueue
        );
        let mut ledger = StewardLedger::default();
        let control = mutation_control(&temp, "studio", "studio");
        let ledger_path = temp.path().join("ledger.json");
        let context = mutation_apply_context(&actions, &observation, &ledger_path, &control);
        let (mutation, error) = mutate_pr(
            &context,
            &pr,
            &policy,
            &StewardDecision::ArmMergeQueue,
            &mut ledger,
        );
        let calls = fs::read_to_string(log).unwrap_or_default();
        assert_eq!(
            mutation.as_deref(),
            Some("waiting_head_approval"),
            "{error:?}\n{calls}"
        );
        assert!(
            error
                .as_deref()
                .is_some_and(|error| error.contains("adopted bot")),
            "{error:?}"
        );
        assert!(!calls.contains("enqueuePullRequest"), "{calls}");
    }

    fn tick_args() -> crate::app::merge_steward_cmd::StewardCommandArgs {
        crate::app::merge_steward_cmd::StewardCommandArgs {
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
            arm_unqueued: false,
            approval_context: crate::merge_steward::DEFAULT_APPROVAL_CONTEXT.to_owned(),
            wake_owner: false,
            unapproved_dequeue: crate::app::merge_steward_cmd::DequeueMode::Report,
            solo_entry: crate::app::merge_steward_cmd::solo_entry::Settings::default(),
            infra_rerun: crate::app::merge_steward_cmd::InfraRerunMode::Off,
            pass_budget: None,
            pass_deadline: None,
            invariants: None,
            apply: true,
            ledger: None,
        }
    }

    /// One applying tick through `apply_repo_plan`, the scheduled pass.
    fn tick(config: &str, check_runs: Option<&str>) -> (RepoReport, bool, String) {
        let temp = tempfile::tempdir().expect("temp");
        let log = temp.path().join("calls");
        let actions = fake_gh(&temp, &script(&log, config, true, check_runs));
        let observation = observation(census_row(&bot_pr_json(false)));
        let control = mutation_control(&temp, "studio", "studio");
        let mut ledger = StewardLedger::default();
        let (report, unhealthy, _) = apply_repo_plan(
            &actions,
            &tick_args(),
            &observation,
            &temp.path().join("ledger.json"),
            &mut ledger,
            0,
            Some(&control),
            None,
        );
        (
            report,
            unhealthy,
            fs::read_to_string(log).unwrap_or_default(),
        )
    }

    #[test]
    fn a_scheduled_pass_adopts_and_merges_an_approved_bot_head() {
        let (report, unhealthy, calls) = tick(ADOPTS, None);
        let row = &report.prs[0];
        assert_eq!(row.decision, StewardDecision::ArmMergeQueue, "{calls}");
        assert!(
            row.mutation
                .as_deref()
                .is_some_and(|mutation| mutation.contains(&format!("merged_exact_head:{HEAD}"))),
            "{:?} {:?}\n{calls}",
            row.mutation,
            row.error
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(!unhealthy, "{:?}", report.errors);
    }

    #[test]
    fn a_scheduled_pass_reports_an_unreadable_bot_check_set() {
        let (report, unhealthy, calls) = tick(
            ADOPTS,
            Some(r#"echo "gh: Validation Failed (HTTP 422)" >&2; exit 1"#),
        );
        assert_eq!(report.prs[0].decision, StewardDecision::Unmanaged);
        assert!(!calls.contains("mergePullRequest("), "{calls}");
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("adopted bot pull request #42 checks unreadable")),
            "{:?}",
            report.errors
        );
        assert!(unhealthy);
    }

    #[test]
    fn a_scheduled_pass_reports_a_malformed_bot_list() {
        let (report, unhealthy, calls) = tick(MALFORMED, None);
        assert_eq!(report.prs[0].decision, StewardDecision::Unmanaged);
        assert!(!calls.contains("mergePullRequest("), "{calls}");
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains("adopt_bot_authors")),
            "{:?}",
            report.errors
        );
        assert!(unhealthy);
    }
}

#[cfg(unix)]
mod merge_invariants;
