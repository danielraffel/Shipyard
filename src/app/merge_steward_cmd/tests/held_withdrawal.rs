//! A hold label withdraws admission already granted: a queued pull request
//! carrying `owner-decision`, `superseded`, `PARKED/<platform>`,
//! `shipyard:hold` or `shipyard:no-auto-merge` is removed from the merge
//! queue, and an armed one is disarmed, whatever its approval
//! (Generous-Corp/pulp#13207). The fake `gh` keeps the pull request's state
//! in files, so the readback sees what the writes did, and runs the real
//! `ghapp` queue-removal guard on each removal.
use super::*;

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HOLDS: [&str; 5] = [
    "owner-decision",
    "superseded",
    "PARKED/linux",
    "shipyard:hold",
    "shipyard:no-auto-merge",
];

fn guard_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/ghapp_queue_removal_guard.py")
}

#[derive(Clone)]
#[allow(clippy::struct_excessive_bools)] // Independent fixture switches.
struct Fixture {
    label: &'static str,
    queued: bool,
    armed: bool,
    /// Labels the live read reports; `None` reports the census label.
    live_labels: Option<&'static str>,
    /// The live state read fails.
    unreadable: bool,
    /// The live state reports this pull request state.
    state: &'static str,
    /// The live queue entry's state.
    entry_state: &'static str,
    /// The dequeue is accepted but GitHub merged the group anyway.
    merged_on_dequeue: bool,
    apply: bool,
    dequeue_mode: crate::app::merge_steward_cmd::DequeueMode,
    /// Comments already on the pull request when an owed one is replayed.
    owed_comments: &'static str,
}

impl Fixture {
    fn queued(label: &'static str) -> Self {
        Self {
            label,
            queued: true,
            armed: false,
            live_labels: None,
            unreadable: false,
            state: "OPEN",
            entry_state: "AWAITING_CHECKS",
            merged_on_dequeue: false,
            apply: true,
            dequeue_mode: crate::app::merge_steward_cmd::DequeueMode::Apply,
            owed_comments: "[]",
        }
    }

    fn armed(label: &'static str) -> Self {
        Self {
            queued: false,
            armed: true,
            ..Self::queued(label)
        }
    }

    fn script(&self, dir: &Path, log: &Path) -> String {
        let labels = self.live_labels.map_or_else(
            || format!(r#"{{"name":"{}"}}"#, self.label),
            ToOwned::to_owned,
        );
        let entry = format!(r#"{{"state":"{}"}}"#, self.entry_state);
        let armed = r#"{"enabledAt":"2026-12-01T12:00:00Z"}"#;
        format!(
            r#"
D='{dir}'
printf '%s\n' "$*" >> '{log}'
case "$*" in
  *"labels(first:100)"*)
    {unreadable}
    state='{state}'; queued={queued}; entry='{entry}'; armed='{armed_json}'
    if [ -e "$D/dequeued" ]; then queued=false; entry=null; fi
    if [ -e "$D/merged" ]; then state=MERGED; queued=false; entry=null; fi
    if [ -e "$D/disarmed" ]; then armed=null; fi
    printf '{{"data":{{"repository":{{"pullRequest":{{"number":42,"state":"%s","headRefOid":"{HEAD}","isInMergeQueue":%s,"mergeQueueEntry":%s,"autoMergeRequest":%s,"labels":{{"pageInfo":{{"hasNextPage":false}},"nodes":[{labels}]}}}}}}}}}}' "$state" "$queued" "$entry" "$armed" ;;
  *"disablePullRequestAutoMerge"*)
    printf 'marker=%s\n' "${{SHIPYARD_INTERNAL_QUEUE_MUTATION:-}}" >> '{log}'
    python3 -I '{guard}' "$@" 2>> '{log}' || exit 97
    : > "$D/disarmed"
    printf '%s' '{{"data":{{"disablePullRequestAutoMerge":{{"pullRequest":{{"number":42,"autoMergeRequest":null}}}}}}}}' ;;
  *"dequeuePullRequest"*)
    printf 'marker=%s\n' "${{SHIPYARD_INTERNAL_QUEUE_MUTATION:-}}" >> '{log}'
    python3 -I '{guard}' "$@" 2>> '{log}' || exit 97
    {on_dequeue}
    printf '%s' '{{"data":{{"dequeuePullRequest":{{"mergeQueueEntry":{{"id":"MQE_1"}}}}}}}}' ;;
  *"issues/42/comments?since="*) printf '%s' '{owed_comments}' ;;
  *"-X POST repos/owner/repo/issues/42/comments"*) printf 'comment-posted\n' >> '{log}'; printf '{{}}' ;;
  *"enablePullRequestAutoMerge"*) echo "must never arm" >&2; exit 92 ;;
  *"enqueuePullRequest"*) echo "must never enqueue" >&2; exit 91 ;;
  *"mergePullRequest("*) echo "must never merge" >&2; exit 93 ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#,
            dir = dir.display(),
            owed_comments = self.owed_comments,
            log = log.display(),
            guard = guard_script().display(),
            unreadable = if self.unreadable {
                r#"echo "gh: Validation Failed (HTTP 422)" >&2; exit 1"#
            } else {
                ":"
            },
            state = self.state,
            queued = self.queued,
            entry = if self.queued { entry.as_str() } else { "null" },
            armed_json = if self.armed { armed } else { "null" },
            on_dequeue = if self.merged_on_dequeue {
                r#": > "$D/merged""#
            } else {
                r#": > "$D/dequeued""#
            },
        )
    }
}

struct Outcome {
    report: PrReport,
    calls: String,
    ledger: StewardLedger,
}

fn census(fixture: &Fixture) -> ObservedPr {
    let positions = if fixture.queued {
        BTreeMap::from([(42, 1)])
    } else {
        BTreeMap::new()
    };
    let auto_merge = if fixture.armed {
        serde_json::json!({"enabledAt": "2026-12-01T12:00:00Z"})
    } else {
        Value::Null
    };
    parse_pr(
        &serde_json::json!({
            "id": "PR_kw42",
            "number": 42,
            "state": "OPEN",
            "isDraft": false,
            "baseRefName": "main",
            "headRefOid": HEAD,
            "headRefName": "feature",
            "mergeStateStatus": "CLEAN",
            "autoMergeRequest": auto_merge,
            "labels": [{"name": fixture.label}],
            "statusCheckRollup": [{
                "__typename": "CheckRun", "name": "macos", "status": "COMPLETED",
                "conclusion": "SUCCESS", "completedAt": "2026-12-01T00:00:00Z",
                "detailsUrl": "https://github.com/owner/repo/actions/runs/100"
            }]
        }),
        &positions,
    )
    .expect("PR")
}

fn run(fixture: &Fixture) -> Outcome {
    run_with(fixture, StewardLedger::default())
}

fn run_with(fixture: &Fixture, mut ledger: StewardLedger) -> Outcome {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let state = temp.path().join("pr-state");
    fs::create_dir_all(&state).expect("state dir");
    let actions = fake_gh(&temp, &fixture.script(&state, &log));
    let observation = observation_for(census(fixture), true);
    let mut args = super::autonomy::args();
    args.apply = fixture.apply;
    args.unapproved_dequeue = fixture.dequeue_mode;
    args.infra_rerun = crate::app::merge_steward_cmd::InfraRerunMode::Off;
    let control = mutation_control(&temp, "studio", "studio");
    let (reports, _unhealthy, _) =
        crate::app::merge_steward_cmd::cancellation::apply_pr_plans_with_poison(
            &actions,
            &args,
            &observation,
            &queue_policy(),
            &temp.path().join("ledger.json"),
            &mut ledger,
            fixture.apply.then_some(&control),
            None,
            None,
            None,
        );
    Outcome {
        report: reports[0].clone(),
        calls: fs::read_to_string(log).unwrap_or_default(),
        ledger,
    }
}

fn mutation(outcome: &Outcome) -> &str {
    outcome.report.mutation.as_deref().unwrap_or_default()
}

fn assert_no_write(outcome: &Outcome) {
    for write in [
        "disablePullRequestAutoMerge",
        "dequeuePullRequest",
        "comment-posted",
    ] {
        assert!(!outcome.calls.contains(write), "{write}\n{}", outcome.calls);
    }
}

fn assert_guarded(outcome: &Outcome) {
    assert!(outcome.calls.contains("marker=1"), "{}", outcome.calls);
    assert!(!outcome.calls.contains("refusing"), "{}", outcome.calls);
}

#[test]
fn a_queued_pull_request_with_each_hold_label_is_dequeued() {
    for label in HOLDS {
        let outcome = run(&Fixture::queued(label));
        assert!(
            mutation(&outcome).contains(&format!("dequeued_held:{label}:{HEAD}")),
            "{label}: {:?}\n{}",
            outcome.report,
            outcome.calls
        );
        assert_guarded(&outcome);
        assert!(
            !outcome
                .report
                .error
                .as_deref()
                .is_some_and(|error| error.contains("held")),
            "{label}: {:?}",
            outcome.report
        );
        // The removal names the label and the pass, and none is left owed.
        assert!(
            outcome.calls.contains("comment-posted"),
            "{}",
            outcome.calls
        );
        let comment = outcome
            .calls
            .split_once("-X POST repos/owner/repo/issues/42/comments")
            .expect("comment call")
            .1;
        assert!(comment.contains(&format!("`{label}`")), "{comment}");
        assert!(comment.contains("steward pass of 20"), "{comment}");
        assert!(outcome.ledger.held_withdrawal_comments.is_empty());
        assert!(
            outcome
                .ledger
                .audit
                .iter()
                .any(|entry| entry.action == "dequeue_held_queue_entry"),
            "{label}"
        );
    }
}

#[test]
fn an_armed_pull_request_with_each_hold_label_is_disarmed() {
    for label in HOLDS {
        let outcome = run(&Fixture::armed(label));
        assert!(
            mutation(&outcome).contains(&format!("disarmed_held:{label}:{HEAD}")),
            "{label}: {:?}\n{}",
            outcome.report,
            outcome.calls
        );
        assert_guarded(&outcome);
        assert!(!outcome.calls.contains("dequeuePullRequest"));
        assert_eq!(
            outcome.calls.matches("disablePullRequestAutoMerge").count(),
            1,
            "{label}: one disarm, not a second from the owned-arm path\n{}",
            outcome.calls
        );
    }
}

#[test]
fn a_label_removed_before_the_write_leaves_it_alone() {
    let outcome = run(&Fixture {
        live_labels: Some(r#"{"name":"enhancement"}"#),
        ..Fixture::queued("superseded")
    });
    assert_no_write(&outcome);
    assert!(
        mutation(&outcome).contains(&format!("held_withdrawal_skipped_label_removed:{HEAD}")),
        "{:?}",
        outcome.report
    );
    let armed = run(&Fixture {
        live_labels: Some(""),
        ..Fixture::armed("owner-decision")
    });
    assert_no_write(&armed);
}

#[test]
fn an_unreadable_state_makes_no_write() {
    for fixture in [Fixture::queued("superseded"), Fixture::armed("superseded")] {
        let outcome = run(&Fixture {
            unreadable: true,
            ..fixture
        });
        assert_no_write(&outcome);
        assert!(
            mutation(&outcome).contains("held_withdrawal_deferred_unreadable"),
            "{:?}",
            outcome.report
        );
        assert!(
            outcome
                .report
                .error
                .as_deref()
                .is_some_and(|error| error.contains("unreadable")),
            "{:?}",
            outcome.report
        );
    }
}

/// `[merge_steward] unapproved_dequeue = "report"` is the lowest the host can
/// set the unapproved sweep's removal; a hold is a restriction and is not
/// governed by it.
#[test]
fn an_autonomy_clamp_does_not_stop_it() {
    for fixture in [
        Fixture::queued("superseded"),
        Fixture::armed("PARKED/linux"),
    ] {
        let outcome = run(&Fixture {
            dequeue_mode: crate::app::merge_steward_cmd::DequeueMode::Report,
            ..fixture
        });
        assert!(
            mutation(&outcome).contains("dequeued_held:")
                || mutation(&outcome).contains("disarmed_held:"),
            "{:?}\n{}",
            outcome.report,
            outcome.calls
        );
    }
    let knob = crate::autonomy::KNOBS
        .iter()
        .find(|knob| knob.name == "hold_label_withdrawal")
        .expect("hold_label_withdrawal is classified");
    assert_eq!(knob.group, crate::autonomy::Group::Safety);
    assert!(knob.lever.is_none(), "no clamp can reach it");
}

#[test]
fn a_merged_pull_request_is_reported_not_dequeued() {
    let outcome = run(&Fixture {
        state: "MERGED",
        ..Fixture::queued("superseded")
    });
    assert_no_write(&outcome);
    assert!(
        mutation(&outcome).contains(&format!("held_merged_before_withdrawal:{HEAD}")),
        "{:?}",
        outcome.report
    );
    assert!(outcome.report.error.is_some());
}

#[test]
fn a_group_github_merged_during_the_dequeue_is_reported() {
    let outcome = run(&Fixture {
        merged_on_dequeue: true,
        ..Fixture::queued("superseded")
    });
    assert!(
        mutation(&outcome).contains("held_merged_before_withdrawal"),
        "{:?}",
        outcome.report
    );
    assert!(!outcome.calls.contains("comment-posted"));
}

#[test]
fn a_locked_merge_group_is_not_dequeued() {
    let outcome = run(&Fixture {
        entry_state: "LOCKED",
        ..Fixture::queued("shipyard:hold")
    });
    assert_no_write(&outcome);
    assert!(outcome.report.error.is_some());
}

#[test]
fn a_dry_run_reports_and_writes_nothing() {
    let outcome = run(&Fixture {
        apply: false,
        ..Fixture::queued("superseded")
    });
    assert_no_write(&outcome);
    assert_eq!(
        mutation(&outcome),
        format!("would_dequeue_held:superseded:{HEAD}")
    );
}

fn owed_ledger() -> StewardLedger {
    let mut ledger = StewardLedger::default();
    ledger.held_withdrawal_comments.insert(
        format!("owner/repo#42:{HEAD}"),
        crate::app::merge_steward_cmd::held_withdrawal::PendingComment {
            label: "superseded".to_owned(),
            pass: "2026-12-01T12:34:42Z (shipyard 0)".to_owned(),
            withdrawn: vec!["dequeued".to_owned()],
            phase: "confirmed".to_owned(),
            at: "2026-12-01T12:35:00Z".to_owned(),
        },
    );
    ledger
}

/// A crash after the readback, before the comment, leaves it owed; the next
/// pass posts it once.
#[test]
fn an_owed_comment_is_posted_on_the_next_pass() {
    let fixture = Fixture {
        queued: false,
        armed: false,
        ..Fixture::queued("superseded")
    };
    let outcome = run_with(&fixture, owed_ledger());
    assert_eq!(
        outcome.calls.matches("comment-posted").count(),
        1,
        "{}",
        outcome.calls
    );
    assert!(outcome.ledger.held_withdrawal_comments.is_empty());

    let already = run_with(
        &Fixture {
            owed_comments: r#"[{"body":"<!-- shipyard:held-withdrawal owner/repo#42:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa -->"}]"#,
            ..fixture
        },
        owed_ledger(),
    );
    assert!(
        !already.calls.contains("comment-posted"),
        "{}",
        already.calls
    );
    assert!(already.ledger.held_withdrawal_comments.is_empty());
}
