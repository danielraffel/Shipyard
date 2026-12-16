use std::cell::RefCell;
use std::collections::BTreeMap;

use serde_json::json;

use super::*;

const CONTEXT: &str = "Versioning & Skill-Sync";
const GATE: &str = "macos";

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("fixture time")
        .with_timezone(&Utc)
}

fn now() -> DateTime<Utc> {
    at("2026-11-11T02:00:00Z")
}

fn check(context: &str, conclusion: &str) -> GroupCheck {
    GroupCheck {
        context: context.to_owned(),
        conclusion: conclusion.to_owned(),
        check_id: Some(1),
        completed_at: Some(at("2026-11-11T01:30:00Z")),
        title: Some(format!("{context} {conclusion}")),
    }
}

fn group(sha: &str, prs: &[u64], checks: &[(&str, &str)]) -> MergeGroup {
    MergeGroup {
        head_sha: sha.to_owned(),
        prs: prs.iter().copied().collect(),
        checks: checks
            .iter()
            .map(|(context, conclusion)| check(context, conclusion))
            .collect(),
    }
}

fn required() -> Vec<String> {
    vec![CONTEXT.to_owned(), GATE.to_owned()]
}

fn required_rules() -> Vec<RequiredCheck> {
    vec![
        RequiredCheck {
            context: CONTEXT.to_owned(),
            app_id: None,
        },
        RequiredCheck {
            context: GATE.to_owned(),
            app_id: None,
        },
    ]
}

#[test]
fn two_consecutive_groups_with_different_prs_failing_one_context_poison_it() {
    let groups = [
        group(
            "b",
            &[12016, 12017],
            &[(CONTEXT, "failure"), (GATE, "success")],
        ),
        group("a", &[12001], &[(CONTEXT, "failure"), (GATE, "success")]),
    ];
    let health = detect(&groups, &required(), now());
    assert_eq!(health.poisoned_contexts(), vec![CONTEXT.to_owned()]);
    let poison = &health.poisoned()[0];
    assert_eq!(poison.groups.len(), 2);
    assert_eq!(
        poison.first_error.as_deref(),
        Some("Versioning & Skill-Sync failure")
    );
}

#[test]
fn a_single_failing_group_is_not_poison() {
    // Negative control for the streak length: one failure, then a pass.
    let groups = [
        group("b", &[12016], &[(CONTEXT, "failure")]),
        group("a", &[12001], &[(CONTEXT, "success")]),
    ];
    assert!(matches!(
        detect(&groups, &required(), now()),
        MergeGroupHealth::Clear { .. }
    ));
}

#[test]
fn groups_sharing_one_pull_request_point_at_that_pull_request_not_the_base() {
    // Negative control for the "different PR sets" rule: the same culprit
    // rides in both failing groups.
    let groups = [
        group("b", &[12016, 12017], &[(CONTEXT, "failure")]),
        group("a", &[12016], &[(CONTEXT, "failure")]),
    ];
    let health = detect(&groups, &required(), now());
    let MergeGroupHealth::Clear { detail, .. } = health else {
        panic!("expected clear, got {health:?}");
    };
    assert!(detail.contains("#12016"), "{detail}");
}

#[test]
fn identical_pr_sets_are_not_poison() {
    let groups = [
        group("b", &[7], &[(CONTEXT, "failure")]),
        group("a", &[7], &[(CONTEXT, "failure")]),
    ];
    assert!(detect(&groups, &required(), now()).poisoned().is_empty());
}

#[test]
fn a_newer_passing_group_clears_the_poison() {
    let poisoned = [
        group("b", &[2], &[(CONTEXT, "failure")]),
        group("a", &[1], &[(CONTEXT, "failure")]),
    ];
    assert!(!detect(&poisoned, &required(), now()).poisoned().is_empty());
    let mut cleared = vec![group("c", &[12025], &[(CONTEXT, "success")])];
    cleared.extend(poisoned);
    assert!(detect(&cleared, &required(), now()).poisoned().is_empty());
}

#[test]
fn groups_without_a_verdict_neither_break_nor_extend_a_streak() {
    let groups = [
        group("d", &[4], &[(CONTEXT, "")]),
        group("c", &[3], &[(CONTEXT, "failure")]),
        group("b", &[2], &[(CONTEXT, "cancelled")]),
        group("a", &[1], &[(CONTEXT, "failure")]),
    ];
    let health = detect(&groups, &required(), now());
    assert_eq!(health.poisoned()[0].groups.len(), 2);
    // Control: the same history with a pass in the middle is clear.
    let broken = [
        group("c", &[3], &[(CONTEXT, "failure")]),
        group("b", &[2], &[(CONTEXT, "success")]),
        group("a", &[1], &[(CONTEXT, "failure")]),
    ];
    assert!(detect(&broken, &required(), now()).poisoned().is_empty());
}

#[test]
fn a_stale_streak_is_not_acted_on() {
    let groups = [
        group("b", &[2], &[(CONTEXT, "failure")]),
        group("a", &[1], &[(CONTEXT, "failure")]),
    ];
    let later = at("2026-11-11T09:00:00Z");
    let health = detect(&groups, &required(), later);
    let MergeGroupHealth::Clear { detail, .. } = health else {
        panic!("expected clear, got {health:?}");
    };
    assert!(detail.contains("stale"), "{detail}");
    // Control: the same groups read soon after are poisoned.
    assert!(!detect(&groups, &required(), now()).poisoned().is_empty());
}

#[test]
fn merged_prs_reads_merge_commit_subjects_only() {
    let prs = merged_prs(&[
        "Merge pull request #12016 from Generous-Corp/fix/a\n\nbody",
        "fix: unrelated #999",
        "Merge pull request #12017 from x/y",
    ]);
    assert_eq!(prs, BTreeSet::from([12016, 12017]));
}

/// A reader over canned responses keyed by API path, recording every call.
struct Canned {
    responses: BTreeMap<String, Value>,
    calls: RefCell<Vec<String>>,
}

impl Canned {
    fn call(&self, args: &[String]) -> Result<String, String> {
        let path = args.get(1).ok_or("no path")?.clone();
        self.calls.borrow_mut().push(path.clone());
        // An exact path first, so the run listing and one head's merge-group
        // runs (same path, different query) can answer differently.
        let key = path.split('?').next().unwrap_or(&path).to_owned();
        if let Some(exact) = self.responses.get(&path) {
            return Ok(exact.to_string());
        }
        let whole = self
            .responses
            .get(&key)
            .ok_or_else(|| format!("gh: Not Found (HTTP 404) {key}"))?;
        // A by-name read answered from the commit's whole listing gets what
        // GitHub's `check_name` filter returns: only that name's rows.
        let Some(encoded) = path
            .split(['?', '&'])
            .find_map(|part| part.strip_prefix("check_name="))
        else {
            return Ok(whole.to_string());
        };
        let rows = whole["check_runs"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter(|row| {
                        row["name"]
                            .as_str()
                            .is_some_and(|name| crate::pr::url_encode(name) == encoded)
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Ok(json!({"total_count": rows.len(), "check_runs": rows}).to_string())
    }
}

/// The check suite of every fixture head's merge-group run.
const GROUP_SUITE: u64 = 500;
/// The check suite of a `push` run on the same commit.
const PUSH_SUITE: u64 = 900;

/// GitHub Actions check runs in the merge group's own suite.
fn check_runs(rows: &[(&str, &str, u64)]) -> Value {
    check_runs_in(
        &rows
            .iter()
            .map(|(name, conclusion, id)| (*name, *conclusion, *id, GROUP_SUITE))
            .collect::<Vec<_>>(),
    )
}

/// GitHub Actions check runs, each in the named check suite.
fn check_runs_in(rows: &[(&str, &str, u64, u64)]) -> Value {
    json!({"total_count": rows.len(), "check_runs": rows.iter().map(|(name, conclusion, id, suite)| json!({
        "id": id,
        "name": name,
        "status": "completed",
        "conclusion": conclusion,
        "completed_at": "2026-11-11T01:30:00Z",
        "output": {"title": format!("{name} {conclusion}")},
        "app": {"id": 15_368, "slug": "github-actions"},
        "check_suite": {"id": suite},
    })).collect::<Vec<_>>()})
}

/// The exact path of one head's merge-group runs.
fn head_runs_path(sha: &str) -> String {
    format!("repos/o/r/actions/runs?head_sha={sha}&event=merge_group&per_page=100")
}

/// One head's merge-group runs, one per check suite.
fn head_runs(sha: &str, suites: &[u64]) -> Value {
    json!({
        "total_count": suites.len(),
        "workflow_runs": suites.iter().map(|suite| json!({
            "head_sha": sha,
            "event": "merge_group",
            "check_suite_id": suite,
        })).collect::<Vec<_>>(),
    })
}

fn check_runs_with_app(rows: &[(&str, &str, u64)], app_id: u64) -> Value {
    json!({"total_count": rows.len(), "check_runs": rows.iter().map(|(name, conclusion, id)| json!({
        "id": id,
        "name": name,
        "status": "completed",
        "conclusion": conclusion,
        "completed_at": "2026-11-11T01:30:00Z",
        "output": {"title": format!("{name} {conclusion}")},
        "app": {"id": app_id},
    })).collect::<Vec<_>>()})
}

fn merge_group_runs(heads: &[(&str, u64)]) -> Value {
    json!({"workflow_runs": heads.iter().map(|(sha, pr)| json!({
        "head_sha": sha,
        "head_branch": format!("gh-readonly-queue/main/pr-{pr}-{sha}"),
    })).collect::<Vec<_>>()})
}

#[test]
fn read_returns_unknown_when_a_failing_group_membership_compare_is_unreadable() {
    let canned = Canned {
        responses: BTreeMap::from([
            (head_runs_path("bbb"), head_runs("bbb", &[GROUP_SUITE])),
            (head_runs_path("aaa"), head_runs("aaa", &[GROUP_SUITE])),
            (
                "repos/o/r/actions/runs".to_owned(),
                merge_group_runs(&[("bbb", 12016), ("bbb", 12016), ("aaa", 12001)]),
            ),
            (
                "repos/o/r/commits/bbb/check-runs".to_owned(),
                check_runs(&[
                    (CONTEXT, "failure", 20),
                    (CONTEXT, "success", 10),
                    (GATE, "success", 21),
                ]),
            ),
            (
                "repos/o/r/commits/aaa/check-runs".to_owned(),
                check_runs(&[(CONTEXT, "failure", 11), (GATE, "success", 12)]),
            ),
            (
                "repos/o/r/compare/main...bbb".to_owned(),
                json!({"commits": [
                    {"commit": {"message": "Merge pull request #12015 from a/b"}},
                    {"commit": {"message": "Merge pull request #12016 from c/d"}},
                ]}),
            ),
            (
                "repos/o/r/check-runs/20/annotations".to_owned(),
                json!([
                    {"annotation_level": "warning", "message": "not this"},
                    {"annotation_level": "failure", "message": "Process completed with exit code 1."},
                    {"annotation_level": "failure", "message": "\nsource-contract recheck overdue: figma due 2026-11-10\nmore"},
                ]),
            ),
        ]),
        calls: RefCell::default(),
    };
    let health = read(
        &|args| canned.call(args),
        "o/r",
        "main",
        &required_rules(),
        now(),
    );
    assert!(
        matches!(health, MergeGroupHealth::Unknown { .. }),
        "{health:?}"
    );
}

#[test]
fn read_returns_unknown_when_membership_compare_has_no_commits_array() {
    let canned = Canned {
        responses: BTreeMap::from([
            (head_runs_path("bbb"), head_runs("bbb", &[GROUP_SUITE])),
            (head_runs_path("aaa"), head_runs("aaa", &[GROUP_SUITE])),
            (
                "repos/o/r/actions/runs".to_owned(),
                merge_group_runs(&[("bbb", 12016), ("aaa", 12001)]),
            ),
            (
                "repos/o/r/commits/bbb/check-runs".to_owned(),
                check_runs(&[(CONTEXT, "failure", 20), (GATE, "success", 21)]),
            ),
            (
                "repos/o/r/commits/aaa/check-runs".to_owned(),
                check_runs(&[(CONTEXT, "failure", 11), (GATE, "success", 12)]),
            ),
            ("repos/o/r/compare/main...bbb".to_owned(), json!({})),
        ]),
        calls: RefCell::default(),
    };
    let health = read(
        &|args| canned.call(args),
        "o/r",
        "main",
        &required_rules(),
        now(),
    );
    assert!(
        matches!(health, MergeGroupHealth::Unknown { .. }),
        "{health:?}"
    );
}

#[test]
fn read_ignores_a_same_name_check_from_the_wrong_integration() {
    let required = vec![
        RequiredCheck {
            context: CONTEXT.to_owned(),
            app_id: Some(15_368),
        },
        RequiredCheck {
            context: GATE.to_owned(),
            app_id: None,
        },
    ];
    let canned = Canned {
        responses: BTreeMap::from([
            (head_runs_path("bbb"), head_runs("bbb", &[GROUP_SUITE])),
            (head_runs_path("aaa"), head_runs("aaa", &[GROUP_SUITE])),
            (
                "repos/o/r/actions/runs".to_owned(),
                merge_group_runs(&[("bbb", 12016), ("aaa", 12001)]),
            ),
            (
                "repos/o/r/commits/bbb/check-runs".to_owned(),
                check_runs_with_app(&[(CONTEXT, "failure", 20), (GATE, "success", 21)], 99),
            ),
            (
                "repos/o/r/commits/aaa/check-runs".to_owned(),
                check_runs_with_app(&[(CONTEXT, "failure", 11), (GATE, "success", 12)], 99),
            ),
        ]),
        calls: RefCell::default(),
    };
    let health = read(&|args| canned.call(args), "o/r", "main", &required, now());
    assert!(
        matches!(health, MergeGroupHealth::Clear { .. }),
        "{health:?}"
    );
}

#[test]
fn read_names_the_context_its_first_error_and_every_carried_pr() {
    let canned = Canned {
        responses: BTreeMap::from([
            (head_runs_path("bbb"), head_runs("bbb", &[GROUP_SUITE])),
            (head_runs_path("aaa"), head_runs("aaa", &[GROUP_SUITE])),
            (
                "repos/o/r/actions/runs".to_owned(),
                merge_group_runs(&[("bbb", 12016), ("bbb", 12016), ("aaa", 12001)]),
            ),
            (
                "repos/o/r/commits/bbb/check-runs".to_owned(),
                check_runs(&[
                    (CONTEXT, "failure", 20),
                    (CONTEXT, "success", 10),
                    (GATE, "success", 21),
                ]),
            ),
            (
                "repos/o/r/commits/aaa/check-runs".to_owned(),
                check_runs(&[(CONTEXT, "failure", 11), (GATE, "success", 12)]),
            ),
            (
                "repos/o/r/compare/main...bbb".to_owned(),
                json!({"commits": [
                    {"commit": {"message": "Merge pull request #12015 from a/b"}},
                    {"commit": {"message": "Merge pull request #12016 from c/d"}},
                ]}),
            ),
            (
                "repos/o/r/compare/main...aaa".to_owned(),
                json!({"commits": [
                    {"commit": {"message": "Merge pull request #12001 from e/f"}},
                ]}),
            ),
            (
                "repos/o/r/check-runs/20/annotations".to_owned(),
                json!([
                    {"annotation_level": "warning", "message": "not this"},
                    {"annotation_level": "failure", "message": "Process completed with exit code 1."},
                    {"annotation_level": "failure", "message": "\nsource-contract recheck overdue: figma due 2026-11-10\nmore"},
                ]),
            ),
        ]),
        calls: RefCell::default(),
    };
    let health = read(
        &|args| canned.call(args),
        "o/r",
        "main",
        &required_rules(),
        now(),
    );
    let poison = health.poisoned().first().expect("poisoned").clone();
    assert_eq!(poison.context, CONTEXT);
    assert_eq!(
        poison.first_error.as_deref(),
        Some("source-contract recheck overdue: figma due 2026-11-10")
    );
    assert_eq!(poison.groups[0].prs, vec![12015, 12016]);
    assert_eq!(poison.groups[1].prs, vec![12001]);
}

#[test]
fn read_stops_after_the_newest_group_passes_everything() {
    let canned = Canned {
        responses: BTreeMap::from([
            (head_runs_path("ccc"), head_runs("ccc", &[GROUP_SUITE])),
            (
                "repos/o/r/actions/runs".to_owned(),
                merge_group_runs(&[("ccc", 3), ("bbb", 2), ("aaa", 1)]),
            ),
            (
                "repos/o/r/commits/ccc/check-runs".to_owned(),
                check_runs(&[(CONTEXT, "success", 30), (GATE, "success", 31)]),
            ),
        ]),
        calls: RefCell::default(),
    };
    let health = read(
        &|args| canned.call(args),
        "o/r",
        "main",
        &required_rules(),
        now(),
    );
    assert!(
        matches!(health, MergeGroupHealth::Clear { .. }),
        "{health:?}"
    );
    // The run listing, then the newest head's merge-group runs and one check
    // run listing per required context; no older head is read.
    let calls = canned.calls.borrow();
    assert_eq!(calls.len(), 4, "{calls:?}");
}

#[test]
fn an_unreadable_run_list_is_unknown_never_poisoned() {
    let canned = Canned {
        responses: BTreeMap::new(),
        calls: RefCell::default(),
    };
    let health = read(
        &|args| canned.call(args),
        "o/r",
        "main",
        &required_rules(),
        now(),
    );
    assert!(
        matches!(health, MergeGroupHealth::Unknown { .. }),
        "{health:?}"
    );
}

#[test]
fn the_strict_predicate_needs_one_readable_error_shared_by_every_group() {
    let line = |text: &str| Some(text.to_owned());
    assert!(same_first_error(&[line("overdue"), line("overdue")]));
    assert!(!same_first_error(&[line("overdue"), line("timeout")]));
    assert!(!same_first_error(&[line("overdue"), None]));
    assert!(!same_first_error(&[None, None]));
    assert!(!same_first_error(&[line("overdue")]));
}

/// Merge groups are judged from check runs: a crashing review check run
/// (here release-path-review) failing two groups with different pull
/// requests still poisons, so a broken review workflow stays visible.
#[test]
fn a_crashing_review_check_run_still_poisons_merge_groups() {
    let groups = [
        group("e", &[2], &[("release-path-review", "failure")]),
        group("d", &[1], &[("release-path-review", "failure")]),
    ];
    let health = detect(&groups, &["release-path-review".to_owned()], now());
    assert_eq!(
        health.poisoned_contexts(),
        vec!["release-path-review".to_owned()]
    );
}

/// The two merged Vellum groups of the 2026-11-30 hold, newest first.
const NEWER: &str = "77fa8fb4f";
const OLDER: &str = "f4623774f";

/// A reader over [`NEWER`] (PR 866) and [`OLDER`] (PR 865): each head's
/// merge-group runs are in `suites`, and its check runs are `rows` plus a
/// passing [`GATE`].
/// One head's merge-group suites and its `(name, conclusion, id, suite)`
/// check runs.
type Head<'a> = (&'a [u64], &'a [(&'a str, &'a str, u64, u64)]);

fn two_merged_heads(newer: Head<'_>, older: Head<'_>) -> Canned {
    let with_gate = |rows: &[(&str, &str, u64, u64)], id: u64| {
        let mut rows = rows.to_vec();
        rows.push((GATE, "success", id, GROUP_SUITE));
        check_runs_in(&rows)
    };
    Canned {
        responses: BTreeMap::from([
            (
                "repos/o/r/actions/runs".to_owned(),
                merge_group_runs(&[(NEWER, 866), (OLDER, 865)]),
            ),
            (head_runs_path(NEWER), head_runs(NEWER, newer.0)),
            (head_runs_path(OLDER), head_runs(OLDER, older.0)),
            (
                format!("repos/o/r/commits/{NEWER}/check-runs"),
                with_gate(newer.1, 91),
            ),
            (
                format!("repos/o/r/commits/{OLDER}/check-runs"),
                with_gate(older.1, 81),
            ),
            (
                format!("repos/o/r/compare/main...{NEWER}"),
                json!({"commits": [{"commit": {"message": "Merge pull request #866 from a/b"}}]}),
            ),
            (
                format!("repos/o/r/compare/main...{OLDER}"),
                json!({"commits": [{"commit": {"message": "Merge pull request #865 from c/d"}}]}),
            ),
        ]),
        calls: RefCell::default(),
    }
}

fn read_canned(canned: &Canned) -> MergeGroupHealth {
    read(
        &|args| canned.call(args),
        "o/r",
        "main",
        &required_rules(),
        now(),
    )
}

/// The 2026-11-30 Vellum hold: each merged group passed `provenance-verify`
/// in its own run, then the push to `main` posted a failing check run under
/// the same name on the same commit with a larger id. The groups passed.
#[test]
fn a_later_push_failure_on_a_merged_group_head_is_still_a_passing_group() {
    let canned = two_merged_heads(
        (
            &[GROUP_SUITE],
            &[
                (CONTEXT, "success", 10, GROUP_SUITE),
                (CONTEXT, "failure", 20, PUSH_SUITE),
            ],
        ),
        (
            &[GROUP_SUITE],
            &[
                (CONTEXT, "success", 11, GROUP_SUITE),
                (CONTEXT, "failure", 21, PUSH_SUITE),
            ],
        ),
    );
    let health = read_canned(&canned);
    match &health {
        MergeGroupHealth::Clear { passed, .. } => {
            assert!(passed.contains(&CONTEXT.to_owned()), "{health:?}");
        }
        other => panic!("a group's own pass was overridden by a push run: {other:?}"),
    }
}

/// The reverse: a passing push run on the same commit must not clear a real
/// streak of failing groups.
#[test]
fn a_later_push_success_does_not_clear_failing_merge_groups() {
    let canned = two_merged_heads(
        (
            &[GROUP_SUITE],
            &[
                (CONTEXT, "failure", 10, GROUP_SUITE),
                (CONTEXT, "success", 20, PUSH_SUITE),
            ],
        ),
        (
            &[GROUP_SUITE],
            &[
                (CONTEXT, "failure", 11, GROUP_SUITE),
                (CONTEXT, "success", 21, PUSH_SUITE),
            ],
        ),
    );
    let health = read_canned(&canned);
    assert_eq!(
        health.poisoned_contexts(),
        vec![CONTEXT.to_owned()],
        "{health:?}"
    );
    let poison = &health.poisoned()[0];
    assert_eq!(poison.check_id, Some(10));
    assert_eq!(poison.groups[0].prs, vec![866]);
    assert_eq!(poison.groups[1].prs, vec![865]);
}

/// Without the group's check suites the group cannot be told from a push:
/// the base is unread, never clear.
#[test]
fn an_unreadable_merge_group_association_is_unknown() {
    let suiteless = json!({
        "total_count": 1,
        "workflow_runs": [{"head_sha": NEWER, "event": "merge_group"}],
    });
    let push_only = json!({
        "total_count": 1,
        "workflow_runs": [{"head_sha": NEWER, "event": "push", "check_suite_id": PUSH_SUITE}],
    });
    let truncated = json!({
        "total_count": 101,
        "workflow_runs": [{"head_sha": NEWER, "event": "merge_group", "check_suite_id": GROUP_SUITE}],
    });
    for answer in [suiteless, push_only, truncated, json!({})] {
        let mut canned = two_merged_heads(
            (&[GROUP_SUITE], &[(CONTEXT, "success", 10, GROUP_SUITE)]),
            (&[GROUP_SUITE], &[(CONTEXT, "success", 11, GROUP_SUITE)]),
        );
        canned
            .responses
            .insert(head_runs_path(NEWER), answer.clone());
        let health = read_canned(&canned);
        assert!(
            matches!(health, MergeGroupHealth::Unknown { .. }),
            "{answer}: {health:?}"
        );
    }
}

/// An Actions check run whose check suite cannot be read is no verdict:
/// it never passes a group, so it never breaks a streak.
#[test]
fn an_actions_check_run_without_a_suite_never_passes_a_group() {
    let suiteless = |id: u64| {
        json!({
            "id": id,
            "name": CONTEXT,
            "status": "completed",
            "conclusion": "success",
            "completed_at": "2026-11-11T01:30:00Z",
            "app": {"id": 15_368, "slug": "github-actions"},
        })
    };
    let mut canned = two_merged_heads(
        (&[GROUP_SUITE], &[(CONTEXT, "failure", 10, GROUP_SUITE)]),
        (&[GROUP_SUITE], &[(CONTEXT, "failure", 11, GROUP_SUITE)]),
    );
    for (sha, id) in [(NEWER, 30), (OLDER, 31)] {
        let path = format!("repos/o/r/commits/{sha}/check-runs");
        let rows = canned.responses[&path]["check_runs"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut rows = rows;
        rows.push(suiteless(id));
        canned
            .responses
            .insert(path, json!({"total_count": rows.len(), "check_runs": rows}));
    }
    let health = read_canned(&canned);
    assert_eq!(
        health.poisoned_contexts(),
        vec![CONTEXT.to_owned()],
        "{health:?}"
    );
}

/// A head the queue tested more than once: the newest merge-group run's
/// check decides, and a push run with an even larger id never does.
#[test]
fn the_newest_merge_group_attempt_decides_the_group() {
    let retried_pass = two_merged_heads(
        (
            &[GROUP_SUITE, GROUP_SUITE + 1],
            &[
                (CONTEXT, "failure", 10, GROUP_SUITE),
                (CONTEXT, "success", 30, GROUP_SUITE + 1),
                (CONTEXT, "failure", 40, PUSH_SUITE),
            ],
        ),
        (&[GROUP_SUITE], &[(CONTEXT, "failure", 11, GROUP_SUITE)]),
    );
    let health = read_canned(&retried_pass);
    match &health {
        MergeGroupHealth::Clear { passed, .. } => {
            assert!(passed.contains(&CONTEXT.to_owned()), "{health:?}");
        }
        other => panic!("the newest merge-group attempt passed: {other:?}"),
    }

    let retried_fail = two_merged_heads(
        (
            &[GROUP_SUITE, GROUP_SUITE + 1],
            &[
                (CONTEXT, "success", 10, GROUP_SUITE),
                (CONTEXT, "failure", 30, GROUP_SUITE + 1),
                (CONTEXT, "success", 40, PUSH_SUITE),
            ],
        ),
        (&[GROUP_SUITE], &[(CONTEXT, "failure", 11, GROUP_SUITE)]),
    );
    let health = read_canned(&retried_fail);
    assert_eq!(
        health.poisoned_contexts(),
        vec![CONTEXT.to_owned()],
        "{health:?}"
    );
    assert_eq!(health.poisoned()[0].check_id, Some(30));
}

/// One page of a head's check-run listing: `rows` out of `total`.
fn page_of(rows: &[(&str, &str, u64, u64)], total: usize) -> Value {
    let mut page = check_runs_in(rows);
    page["total_count"] = json!(total);
    page
}

/// A merged head's listing is newest first: its push and default-branch
/// runs fill the first page, and the group's own runs sit beyond it. The
/// verdict needs every page.
#[test]
fn a_group_check_run_beyond_the_first_page_still_decides() {
    let mut canned = two_merged_heads((&[GROUP_SUITE], &[]), (&[GROUP_SUITE], &[]));
    for (sha, base) in [(NEWER, 1_000), (OLDER, 2_000)] {
        let push_rows = (0..100)
            .map(|offset| (CONTEXT, "failure", base + 200 - offset, PUSH_SUITE))
            .collect::<Vec<_>>();
        canned.responses.insert(
            format!("repos/o/r/commits/{sha}/check-runs"),
            page_of(&push_rows, 102),
        );
        // Each required context is read by name; this one's listing is the
        // 100 push runs and, on page 2, the group's own pass.
        canned
            .responses
            .insert(named_path(sha, CONTEXT, 1), page_of(&push_rows, 101));
        canned.responses.insert(
            named_path(sha, CONTEXT, 2),
            page_of(&[(CONTEXT, "success", base + 2, GROUP_SUITE)], 101),
        );
        canned.responses.insert(
            named_path(sha, GATE, 1),
            page_of(&[(GATE, "success", base + 1, GROUP_SUITE)], 1),
        );
    }
    let health = read_canned(&canned);
    match &health {
        MergeGroupHealth::Clear { passed, .. } => {
            assert!(passed.contains(&CONTEXT.to_owned()), "{health:?}");
        }
        other => panic!("the group's own pass on page 2 was missed: {other:?}"),
    }
}

/// A listing longer than the page cap is unread, never a partial verdict.
/// Every page carries new ids, so the read reaches the cap rather than
/// stopping at a repeated row, and says why it refused.
#[test]
fn a_check_run_listing_beyond_the_page_cap_is_unknown() {
    let mut canned = two_merged_heads((&[GROUP_SUITE], &[]), (&[GROUP_SUITE], &[]));
    let cap = crate::check_selector::MAX_CHECK_RUN_PAGES;
    let total = cap as usize * 100 + 1;
    for page in 1..=cap {
        let top = 100_000 - u64::from(page - 1) * 100;
        let rows = (0..100)
            .map(|offset| (CONTEXT, "failure", top - offset, PUSH_SUITE))
            .collect::<Vec<_>>();
        canned
            .responses
            .insert(named_path(NEWER, CONTEXT, page), page_of(&rows, total));
    }
    let health = read_canned(&canned);
    match &health {
        MergeGroupHealth::Unknown { detail } => {
            assert!(
                detail.contains(&format!("more than {}", cap * 100)),
                "{detail}"
            );
        }
        other => panic!("a listing past the cap was read: {other:?}"),
    }
}

/// The group's own run on page 6, past the former five-page cap, still
/// decides: this read failed as unknown with a cap of five.
#[test]
fn a_group_check_run_on_page_six_still_decides() {
    let mut canned = two_merged_heads((&[GROUP_SUITE], &[]), (&[GROUP_SUITE], &[]));
    for (sha, base) in [(NEWER, 10_000_u64), (OLDER, 20_000)] {
        for page in 1..=5_u32 {
            let top = base + 1_000 - u64::from(page - 1) * 100;
            let rows = (0..100)
                .map(|offset| (CONTEXT, "failure", top - offset, PUSH_SUITE))
                .collect::<Vec<_>>();
            canned
                .responses
                .insert(named_path(sha, CONTEXT, page), page_of(&rows, 501));
        }
        canned.responses.insert(
            named_path(sha, CONTEXT, 6),
            page_of(&[(CONTEXT, "success", base + 2, GROUP_SUITE)], 501),
        );
        canned.responses.insert(
            named_path(sha, GATE, 1),
            page_of(&[(GATE, "success", base + 1, GROUP_SUITE)], 1),
        );
    }
    let health = read_canned(&canned);
    match &health {
        MergeGroupHealth::Clear { passed, .. } => {
            assert!(passed.contains(&CONTEXT.to_owned()), "{health:?}");
        }
        other => panic!("the group's own pass on page 6 was missed: {other:?}"),
    }
}

fn named_path(sha: &str, name: &str, page: u32) -> String {
    format!(
        "repos/o/r/commits/{sha}/check-runs?check_name={}&per_page=100&page={page}&filter=all",
        crate::pr::url_encode(name)
    )
}

/// Pulp 0385a4d7 (2026-12-16): the tip's whole listing grew from 451 to 452
/// rows between pages, as unrelated runs kept arriving. Only the required
/// contexts decide the group, and their own listings were stable, so the
/// health is read, not unknown.
#[test]
fn unrelated_check_runs_added_during_the_read_do_not_make_health_unknown() {
    let mut canned = two_merged_heads((&[GROUP_SUITE], &[]), (&[GROUP_SUITE], &[]));
    for (sha, base) in [(NEWER, 1_000), (OLDER, 2_000)] {
        let other = (0..100)
            .map(|offset| {
                (
                    "macOS test tier record",
                    "success",
                    base + 300 - offset,
                    PUSH_SUITE,
                )
            })
            .collect::<Vec<_>>();
        // The whole listing shifts: a read of it is refused.
        canned.responses.insert(
            format!("repos/o/r/commits/{sha}/check-runs"),
            page_of(&other, 451),
        );
        canned.responses.insert(
            format!("repos/o/r/commits/{sha}/check-runs?per_page=100&page=2&filter=all"),
            page_of(&other, 452),
        );
        canned.responses.insert(
            named_path(sha, CONTEXT, 1),
            page_of(&[(CONTEXT, "success", base + 2, GROUP_SUITE)], 1),
        );
        canned.responses.insert(
            named_path(sha, GATE, 1),
            page_of(&[(GATE, "success", base + 1, GROUP_SUITE)], 1),
        );
    }
    let health = read_canned(&canned);
    assert!(
        matches!(health, MergeGroupHealth::Clear { .. }),
        "unrelated runs made the base unread: {health:?}"
    );
}

/// A required context's own listing that moves under the read is still a
/// shifted reading: the health stays unknown (fail closed).
#[test]
fn a_required_context_listing_that_shifts_is_still_unknown() {
    let mut canned = two_merged_heads((&[GROUP_SUITE], &[]), (&[GROUP_SUITE], &[]));
    for (sha, base) in [(NEWER, 1_000), (OLDER, 2_000)] {
        let rows = (0..100)
            .map(|offset| (CONTEXT, "failure", base + 200 - offset, PUSH_SUITE))
            .collect::<Vec<_>>();
        canned
            .responses
            .insert(named_path(sha, CONTEXT, 1), page_of(&rows, 101));
        canned.responses.insert(
            named_path(sha, CONTEXT, 2),
            page_of(&[(CONTEXT, "success", base + 2, GROUP_SUITE)], 102),
        );
        canned.responses.insert(
            named_path(sha, GATE, 1),
            page_of(&[(GATE, "success", base + 1, GROUP_SUITE)], 1),
        );
    }
    let health = read_canned(&canned);
    assert!(
        matches!(health, MergeGroupHealth::Unknown { .. }),
        "{health:?}"
    );
}

/// A required context's listing that is inconsistent (a row of another
/// name, or more rows than its count) leaves the base unread, never a
/// verdict from what remains.
#[test]
fn an_inconsistent_required_context_listing_is_unknown() {
    for (rows, total) in [
        (
            vec![
                (CONTEXT, "success", 1_002, GROUP_SUITE),
                (GATE, "failure", 1_003, GROUP_SUITE),
            ],
            2,
        ),
        (
            vec![
                (CONTEXT, "success", 1_002, GROUP_SUITE),
                (CONTEXT, "failure", 1_003, GROUP_SUITE),
            ],
            1,
        ),
    ] {
        let mut canned = two_merged_heads((&[GROUP_SUITE], &[]), (&[GROUP_SUITE], &[]));
        canned
            .responses
            .insert(named_path(NEWER, CONTEXT, 1), page_of(&rows, total));
        let health = read_canned(&canned);
        assert!(
            matches!(&health, MergeGroupHealth::Unknown { detail } if detail.contains("inconsistent")),
            "{health:?}"
        );
    }
}
