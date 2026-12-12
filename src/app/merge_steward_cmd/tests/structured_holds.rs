//! Structured holds through the steward's own `run`: the real gate (dry
//! run, mutation control, autonomy clamp) and the real mutation guard, over
//! a fake `gh` that logs every write.
use super::*;
use crate::app::merge_steward_cmd::structured_holds::{self, State};

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn held_pr() -> ObservedPr {
    parse_pr(
        &serde_json::json!({
            "id": "PR_kw42",
            "number": 42,
            "state": "OPEN",
            "isDraft": false,
            "baseRefName": "main",
            "headRefOid": HEAD,
            "headRefName": "feature",
            "mergeStateStatus": "BLOCKED",
            "autoMergeRequest": null,
            "labels": [{"name": "shipyard:hold"}],
            "statusCheckRollup": []
        }),
        &BTreeMap::new(),
    )
    .expect("PR")
}

/// A fake `gh`: #42 is held by a member's `head-changed` marker whose SHA
/// is not the head, so the condition is met. Writes are logged.
fn script(log: &Path) -> String {
    let hold = format!(
        r#"{{"data":{{"repository":{{"pullRequest":{{"number":42,"state":"OPEN","headRefOid":"{HEAD}","labels":{{"pageInfo":{{"hasNextPage":false}},"nodes":[{{"name":"shipyard:hold"}}]}},"comments":{{"pageInfo":{{"hasPreviousPage":false}},"nodes":[{{"databaseId":9,"createdAt":"2026-12-06T12:10:00Z","isMinimized":false,"authorAssociation":"MEMBER","author":{{"__typename":"User","login":"lead"}},"body":"shipyard-hold: until=head-changed:bbbbbbb reason=\"wait\" placer=lead"}}]}},"timelineItems":{{"nodes":[{{"__typename":"LabeledEvent","createdAt":"2026-12-06T12:10:00Z","label":{{"name":"shipyard:hold"}}}}]}}}}}}}}}}"#
    );
    format!(
        r#"
printf '%s\n' "$*" >> '{log}'
case "$*" in
  *"pullRequests(states:OPEN"*) printf '%s' '{{"data":{{"repository":{{"pullRequests":{{"pageInfo":{{"hasNextPage":false}},"nodes":[{{"number":42,"updatedAt":"2026-12-06T12:10:00Z"}}]}}}}}}}}' ;;
  *"timelineItems"*) printf '%s' '{hold}' ;;
  *"repos/owner/repo/issues/42/comments"*) printf 'WRITE comment\n' >> '{log}'; printf '{{}}' ;;
  *"-X DELETE repos/owner/repo/issues/42/labels/"*) printf 'WRITE unlabel\n' >> '{log}'; printf '[]' ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#,
        log = log.display(),
    )
}

struct Ran {
    row: structured_holds::Row,
    calls: String,
    audit: String,
}

#[derive(Clone, Copy)]
enum Setup {
    DryRun,
    NoControl,
    Clamped,
    CentralHold,
    Acting,
}

fn run_pass(setup: Setup) -> Ran {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let actions = fake_gh(&temp, &script(&log));
    let observation = observation_for(held_pr(), true);
    let mut policy = queue_policy();
    policy.ejection_guards.structured_holds = crate::structured_hold::Mode::Enforce;
    let control = mutation_control(&temp, "studio", "studio");
    let ledger_path = temp.path().join("ledger.json");
    let mut args = super::autonomy::args();
    let mut ledger = StewardLedger::default();
    if matches!(setup, Setup::Clamped) {
        crate::autonomy::clamp::write_off(
            &control.state_dir,
            "owner/repo",
            crate::autonomy::clamp::Level::Halt,
            "test clamp",
            chrono::Utc::now(),
        )
        .expect("clamp");
        args.autonomy.state_dir = Some(control.state_dir.clone());
        crate::app::merge_steward_cmd::autonomy_pass::begin(
            &actions,
            &mut args,
            "owner/repo",
            "main",
            &mut ledger,
        );
    }
    if matches!(setup, Setup::CentralHold) {
        crate::merge_queue_control::hold(&control.state_dir, "test hold").expect("hold");
    }
    let mut context = mutation_apply_context(&actions, &observation, &ledger_path, &control);
    context.autonomy = Some(&args.autonomy);
    let apply = !matches!(setup, Setup::DryRun);
    let context = (!matches!(setup, Setup::NoControl)).then_some(&context);
    let mut state = State::default();
    let pass = structured_holds::run(
        &actions,
        "owner/repo",
        &observation.prs,
        &policy,
        apply,
        context,
        &mut state,
        &|| false,
    );
    Ran {
        row: pass.rows.get(&42).cloned().expect("row"),
        calls: fs::read_to_string(&log).unwrap_or_default(),
        audit: fs::read_to_string(control.state_dir.join("merge_queue/mutations.jsonl"))
            .unwrap_or_default(),
    }
}

#[test]
fn a_dry_run_no_control_or_a_clamp_writes_nothing() {
    for setup in [Setup::DryRun, Setup::NoControl, Setup::Clamped] {
        let ran = run_pass(setup);
        assert_eq!(
            ran.row.outcome, "would_lift:head-changed:bbbbbbb",
            "{:?}",
            ran.row
        );
        assert!(
            ran.row
                .evidence
                .as_deref()
                .is_some_and(|evidence| evidence.contains("not acted on")),
            "{:?}",
            ran.row
        );
        assert!(!ran.calls.contains("WRITE"), "{}", ran.calls);
        assert!(ran.audit.is_empty(), "{}", ran.audit);
    }
}

#[test]
fn the_acting_pass_lifts_under_the_mutation_guard() {
    let ran = run_pass(Setup::Acting);
    assert_eq!(
        ran.row.outcome, "lifted:head-changed:bbbbbbb",
        "{:?}",
        ran.row
    );
    assert!(ran.calls.contains("WRITE comment"), "{}", ran.calls);
    assert!(ran.calls.contains("WRITE unlabel"), "{}", ran.calls);
    assert!(
        ran.audit.contains("runner steward lift a structured hold"),
        "the guard recorded the act: {}",
        ran.audit
    );
}

#[test]
fn a_central_hold_refuses_the_lift_before_any_write() {
    // The guard refuses under `merge_queue/HOLD`; a lift that bypassed the
    // guard would write here.
    let ran = run_pass(Setup::CentralHold);
    assert_eq!(
        ran.row.outcome, "would_lift:head-changed:bbbbbbb",
        "{:?}",
        ran.row
    );
    assert!(!ran.calls.contains("WRITE"), "{}", ran.calls);
}
