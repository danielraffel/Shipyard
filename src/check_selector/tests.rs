use std::cell::RefCell;
use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::*;

const SHA: &str = "abc123abc123abc123abc123abc123abc123abcd";
const GROUP_SUITE: u64 = 500;
const PUSH_SUITE: u64 = 900;

/// A reader over canned responses keyed by exact API path.
struct Canned {
    responses: BTreeMap<String, Result<Value, String>>,
    calls: RefCell<Vec<String>>,
}

impl Canned {
    fn new() -> Self {
        Self {
            responses: BTreeMap::new(),
            calls: RefCell::new(Vec::new()),
        }
    }

    fn with(mut self, path: String, answer: Value) -> Self {
        self.responses.insert(path, Ok(answer));
        self
    }

    fn failing(mut self, path: String, error: &str) -> Self {
        self.responses.insert(path, Err(error.to_owned()));
        self
    }

    fn call(&self, args: &[String]) -> Result<String, String> {
        let path = args.get(1).ok_or("no path")?.clone();
        self.calls.borrow_mut().push(path.clone());
        match self.responses.get(&path) {
            Some(Ok(value)) => Ok(value.to_string()),
            Some(Err(error)) => Err(error.clone()),
            None => Err(format!("gh: Not Found (HTTP 404) {path}")),
        }
    }
}

fn runs_path(page: u32) -> String {
    let base = format!("repos/o/r/actions/runs?head_sha={SHA}&event=merge_group&per_page=100");
    if page == 1 {
        base
    } else {
        format!("{base}&page={page}")
    }
}

fn checks_path(page: u32) -> String {
    format!("repos/o/r/commits/{SHA}/check-runs?per_page=100&page={page}&filter=all")
}

fn group_runs(suites: &[u64]) -> Value {
    json!({
        "total_count": suites.len(),
        "workflow_runs": suites.iter().map(|suite| json!({
            "head_sha": SHA, "event": "merge_group", "check_suite_id": suite,
        })).collect::<Vec<_>>(),
    })
}

fn actions_run(name: &str, conclusion: &str, id: u64, suite: u64) -> Value {
    json!({
        "id": id, "name": name, "status": "completed", "conclusion": conclusion,
        "app": {"id": ACTIONS_APP_ID, "slug": "github-actions"},
        "check_suite": {"id": suite},
    })
}

fn page(rows: &[Value], total: usize) -> Value {
    json!({"total_count": total, "check_runs": rows})
}

fn conclusion(run: Option<&Value>) -> Option<&str> {
    run.and_then(|run| run.get("conclusion"))
        .and_then(Value::as_str)
}

/// A merged group's head becomes the base tip; the later `push` run posts a
/// same-named, newer check run. It is not the group's verdict.
#[test]
fn a_later_push_run_on_the_same_commit_does_not_speak_for_the_group() {
    let canned = Canned::new()
        .with(runs_path(1), group_runs(&[GROUP_SUITE]))
        .with(
            checks_path(1),
            page(
                &[
                    actions_run("verify", "failure", 20, PUSH_SUITE),
                    actions_run("verify", "success", 10, GROUP_SUITE),
                ],
                2,
            ),
        );
    let selected = select_checks(
        &|args| canned.call(args),
        "o/r",
        SHA,
        CheckEvent::MergeGroup,
    )
    .expect("read");
    assert_eq!(conclusion(selected.newest("verify", None)), Some("success"));
    assert_eq!(selected.owned.len(), 1);
}

/// A cancelled duplicate followed by a later success reads as success, and
/// the order the rows are listed in does not matter.
#[test]
fn a_cancelled_duplicate_followed_by_a_later_success_reads_as_success() {
    for rows in [
        vec![
            actions_run("verify", "cancelled", 10, GROUP_SUITE),
            actions_run("verify", "success", 11, GROUP_SUITE),
        ],
        vec![
            actions_run("verify", "success", 11, GROUP_SUITE),
            actions_run("verify", "cancelled", 10, GROUP_SUITE),
        ],
    ] {
        let selected = newest(&rows, "verify", None);
        assert_eq!(conclusion(selected), Some("success"), "{rows:?}");
    }
    // A later failure still wins over an earlier success: newest, not best.
    let rows = vec![
        actions_run("verify", "success", 10, GROUP_SUITE),
        actions_run("verify", "failure", 11, GROUP_SUITE),
    ];
    assert_eq!(conclusion(newest(&rows, "verify", None)), Some("failure"));
}

/// The group's own run on page two of the check runs still decides.
#[test]
fn check_runs_are_read_past_the_first_page_of_100() {
    let mut first = (0..100)
        .map(|index| actions_run("other", "success", 1_000 + index, PUSH_SUITE))
        .collect::<Vec<_>>();
    first.insert(0, actions_run("verify", "failure", 2_000, PUSH_SUITE));
    first.truncate(100);
    let canned = Canned::new()
        .with(runs_path(1), group_runs(&[GROUP_SUITE]))
        .with(checks_path(1), page(&first, 101))
        .with(
            checks_path(2),
            page(&[actions_run("verify", "success", 5, GROUP_SUITE)], 101),
        );
    let selected = select_checks(
        &|args| canned.call(args),
        "o/r",
        SHA,
        CheckEvent::MergeGroup,
    )
    .expect("read");
    assert_eq!(conclusion(selected.newest("verify", None)), Some("success"));
    assert_eq!(canned.calls.borrow().len(), 3);
}

/// Workflow runs are read past their first page too.
#[test]
fn workflow_runs_are_read_past_the_first_page() {
    let mut first = (0..100_u64)
        .map(|index| json!({"head_sha": SHA, "event": "merge_group", "check_suite_id": 10_000 + index}))
        .collect::<Vec<_>>();
    first.truncate(100);
    let canned = Canned::new()
        .with(
            runs_path(1),
            json!({"total_count": 101, "workflow_runs": first}),
        )
        .with(
            runs_path(2),
            json!({"total_count": 101, "workflow_runs": [
                {"head_sha": SHA, "event": "merge_group", "check_suite_id": GROUP_SUITE},
            ]}),
        );
    let runs = event_runs(
        &|args| canned.call(args),
        "o/r",
        SHA,
        CheckEvent::MergeGroup,
    )
    .expect("read");
    assert!(runs.suites.contains(&GROUP_SUITE));
    assert_eq!(runs.suites.len(), 101);
}

/// An unreadable page, a page without its count, a short listing, or a
/// listing past the cap is an error, never a partial answer.
#[test]
fn an_unreadable_or_incomplete_read_is_an_error() {
    let one_full_page = (0..100)
        .map(|index| actions_run("other", "success", index, GROUP_SUITE))
        .collect::<Vec<_>>();
    let cases = [
        Canned::new()
            .with(runs_path(1), group_runs(&[GROUP_SUITE]))
            .with(checks_path(1), page(&one_full_page, 150))
            .failing(checks_path(2), "HTTP 502"),
        Canned::new()
            .with(runs_path(1), group_runs(&[GROUP_SUITE]))
            .with(checks_path(1), json!({"check_runs": []})),
        Canned::new()
            .with(runs_path(1), group_runs(&[GROUP_SUITE]))
            .with(checks_path(1), page(&one_full_page, 150))
            .with(checks_path(2), page(&[], 150)),
        Canned::new().failing(runs_path(1), "HTTP 500"),
        Canned::new().with(runs_path(1), json!({"workflow_runs": []})),
        Canned::new().with(runs_path(1), json!({"total_count": 3, "workflow_runs": []})),
    ];
    for (index, canned) in cases.iter().enumerate() {
        let read = select_checks(
            &|args| canned.call(args),
            "o/r",
            SHA,
            CheckEvent::MergeGroup,
        );
        assert!(read.is_err(), "case {index}: {:?}", read.map(|s| s.owned));
    }
    let mut capped = Canned::new().with(runs_path(1), group_runs(&[GROUP_SUITE]));
    for number in 1..=MAX_CHECK_RUN_PAGES {
        let rows = (0..100)
            .map(|index| {
                actions_run(
                    "other",
                    "success",
                    u64::from(number) * 1_000 + index,
                    GROUP_SUITE,
                )
            })
            .collect::<Vec<_>>();
        capped = capped.with(checks_path(number), page(&rows, 2_000));
    }
    let error = select_checks(
        &|args| capped.call(args),
        "o/r",
        SHA,
        CheckEvent::MergeGroup,
    )
    .expect_err("capped");
    assert!(error.contains("partial"), "{error}");
}

/// Rows the selector cannot place are kept apart, never owned.
#[test]
fn rows_without_a_suite_or_an_integration_are_unattributed() {
    let suites = BTreeSet::from([GROUP_SUITE]);
    let no_suite = json!({"id": 1, "name": "verify", "app": {"id": ACTIONS_APP_ID}});
    let no_app = json!({"id": 2, "name": "verify"});
    let other_app = json!({"id": 3, "name": "verify", "app": {"id": 7}});
    let foreign = actions_run("verify", "success", 4, PUSH_SUITE);
    assert_eq!(attribute(&no_suite, &suites), Attribution::Unattributed);
    assert_eq!(attribute(&no_app, &suites), Attribution::Unattributed);
    assert_eq!(attribute(&other_app, &suites), Attribution::Owned);
    assert_eq!(attribute(&foreign, &suites), Attribution::Foreign);
}

/// Another event's runs never enter the event's suites, even when GitHub's
/// filter lets them through.
#[test]
fn another_event_or_commit_in_the_run_listing_is_dropped() {
    let canned = Canned::new().with(
        runs_path(1),
        json!({"total_count": 3, "workflow_runs": [
            {"head_sha": SHA, "event": "push", "check_suite_id": PUSH_SUITE},
            {"head_sha": "ffff", "event": "merge_group", "check_suite_id": 1},
            {"head_sha": SHA, "event": "merge_group", "check_suite_id": GROUP_SUITE},
        ]}),
    );
    let runs = event_runs(
        &|args| canned.call(args),
        "o/r",
        SHA,
        CheckEvent::MergeGroup,
    )
    .expect("read");
    assert_eq!(runs.suites, BTreeSet::from([GROUP_SUITE]));
    assert_eq!(runs.runs.len(), 1);
}

/// A listing that moved between page reads (a row created at the top shifts
/// the last row of page one onto page two, or the count changes) is refused:
/// the reading may repeat one row and miss the newest.
#[test]
fn a_listing_that_shifted_between_pages_is_an_error() {
    let first = (0..100)
        .map(|index| actions_run("other", "success", 1_000 - index, GROUP_SUITE))
        .collect::<Vec<_>>();
    let repeated = Canned::new()
        .with(runs_path(1), group_runs(&[GROUP_SUITE]))
        .with(checks_path(1), page(&first, 101))
        .with(
            checks_path(2),
            page(&[actions_run("other", "success", 901, GROUP_SUITE)], 101),
        );
    let error = select_checks(
        &|args| repeated.call(args),
        "o/r",
        SHA,
        CheckEvent::MergeGroup,
    )
    .expect_err("repeated row");
    assert!(error.contains("repeated"), "{error}");
    let recounted = Canned::new()
        .with(runs_path(1), group_runs(&[GROUP_SUITE]))
        .with(checks_path(1), page(&first, 101))
        .with(
            checks_path(2),
            page(&[actions_run("other", "success", 5, GROUP_SUITE)], 102),
        );
    let error = select_checks(
        &|args| recounted.call(args),
        "o/r",
        SHA,
        CheckEvent::MergeGroup,
    )
    .expect_err("changed count");
    assert!(error.contains("changed between pages"), "{error}");
}

/// A run of the event without a readable check suite would turn its own
/// check runs into another event's: the reading is refused.
#[test]
fn an_event_run_without_a_check_suite_is_an_error() {
    let canned = Canned::new().with(
        runs_path(1),
        json!({"total_count": 2, "workflow_runs": [
            {"head_sha": SHA, "event": "merge_group", "check_suite_id": GROUP_SUITE},
            {"head_sha": SHA, "event": "merge_group"},
        ]}),
    );
    let error = event_runs(
        &|args| canned.call(args),
        "o/r",
        SHA,
        CheckEvent::MergeGroup,
    )
    .expect_err("no suite");
    assert!(error.contains("check_suite_id"), "{error}");
}

fn named_checks_path(name: &str, page: u32) -> String {
    format!(
        "repos/o/r/commits/{SHA}/check-runs?check_name={}&per_page=100&page={page}&filter=all",
        crate::pr::url_encode(name)
    )
}

/// Both check-run reads ask for every run (`filter=all`), not GitHub's
/// default latest-per-name: a later push run of the same name would
/// otherwise hide the group's own run before attribution sees it.
#[test]
fn check_run_reads_ask_for_every_run_not_only_the_latest() {
    let canned = Canned::new()
        .with(
            checks_path(1),
            page(&[actions_run("verify", "success", 1, GROUP_SUITE)], 1),
        )
        .with(
            named_checks_path("verify", 1),
            page(
                &[
                    actions_run("verify", "failure", 9, PUSH_SUITE),
                    actions_run("verify", "success", 1, GROUP_SUITE),
                ],
                2,
            ),
        );
    commit_check_runs(&|args| canned.call(args), "o/r", SHA).expect("whole listing");
    let named = commit_check_runs_named(&|args| canned.call(args), "o/r", SHA, "verify")
        .expect("named listing");
    assert_eq!(
        named.len(),
        2,
        "both the push run and the group's run are read"
    );
    let calls = canned.calls.borrow();
    assert!(
        calls.iter().all(|path| path.ends_with("&filter=all")),
        "{calls:?}"
    );
}

/// A listing that cannot be shown consistent is an error, never a smaller
/// answer: a row without a numeric id, more rows than `total_count`, or a
/// by-name row of another name or none.
#[test]
fn an_inconsistent_check_run_listing_is_an_error() {
    let read = |rows: Vec<Value>, total: usize| {
        let canned = Canned::new().with(named_checks_path("verify", 1), page(&rows, total));
        commit_check_runs_named(&|args| canned.call(args), "o/r", SHA, "verify")
    };
    let good = actions_run("verify", "success", 1, GROUP_SUITE);
    let cases = [
        (
            vec![json!({"name": "verify", "app": {"id": ACTIONS_APP_ID}})],
            1,
            "numeric id",
        ),
        (vec![json!({"id": "7", "name": "verify"})], 1, "numeric id"),
        (
            vec![
                good.clone(),
                actions_run("verify", "success", 2, GROUP_SUITE),
            ],
            1,
            "total_count",
        ),
        (
            vec![
                good.clone(),
                actions_run("other", "success", 2, GROUP_SUITE),
            ],
            2,
            "named \"other\"",
        ),
        (vec![good.clone(), json!({"id": 3})], 2, "named nothing"),
    ];
    for (index, (rows, total, needle)) in cases.into_iter().enumerate() {
        let error = read(rows, total).expect_err(&format!("case {index}"));
        assert!(error.contains(needle), "case {index}: {error}");
    }
    assert_eq!(read(vec![good], 1).expect("consistent").len(), 1);
}
