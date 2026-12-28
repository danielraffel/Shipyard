use serde_json::json;

use super::*;

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("fixture time")
        .with_timezone(&Utc)
}

fn body(session: &str) -> String {
    format!(
        "Fix it.\n\n<!-- whence {{\"labels\": [\"1·codex\"], \"prov\": {{\"agent\": \"codex\", \"session\": \"{session}\"}}}} -->\n---\n### Provenance\n<!-- /whence -->"
    )
}

fn noise() -> Vec<String> {
    DEFAULT_NOISE_PATHS
        .iter()
        .map(|path| (*path).to_owned())
        .collect()
}

#[test]
fn the_session_is_read_from_the_whence_block_and_the_environment() {
    assert_eq!(whence_session(&body("abc-123")).as_deref(), Some("abc-123"));
    assert_eq!(whence_session("no stamp here"), None);
    assert_eq!(whence_session(&body("")), None);

    let env = |name: &str| match name {
        "CLAUDE_CODE_SESSION_ID" => Some("claude-1".to_owned()),
        "CODEX_SESSION_ID" => Some("codex-1".to_owned()),
        "WHENCE_SESSION_ID" => Some("  ".to_owned()),
        _ => None,
    };
    assert_eq!(current_session(env).as_deref(), Some("claude-1"));
    assert_eq!(current_session(|_| None), None);
}

#[test]
fn families_skip_root_files_and_gate_forced_paths() {
    let touched = [
        "CMakeLists.txt",
        "core/view/src/widgets.cpp",
        "core/view/include/pulp/view/widgets.hpp",
        "test/cmake/view_tests.cmake",
        ".agents/skills/ci/SKILL.md",
        ".claude-plugin/plugin.json",
        "planning",
    ];
    let found = families(touched, &noise());
    assert_eq!(
        found.into_iter().collect::<Vec<_>>(),
        ["core/view", "test/cmake"]
    );
}

const HERE: &str = "feat/here";

fn row(number: u64, change: impl FnOnce(&mut Value)) -> Value {
    let mut row = json!({"number": number, "head": {"ref": format!("feat/{number}")}, "draft": false,
        "auto_merge": null, "labels": [], "created_at": "2026-09-27T09:00:00Z", "body": body("s1")});
    change(&mut row);
    row
}

fn picked(rows: &[Value]) -> Vec<u64> {
    let now = at("2026-09-27T10:00:00Z");
    siblings(&json!(rows), "acme/app", "s1", HERE, now)
        .iter()
        .map(|pr| pr.number)
        .collect()
}

#[test]
fn siblings_are_recent_and_from_this_session_by_either_stamp() {
    let marker = |sid: &str| {
        json!(format!(
            "Fix.\n\n<!-- shipyard-owner: host=m5 client=claude-code sid={sid} at=2026-09-27T09:00:00Z -->"
        ))
    };
    let rows = [
        row(1, |_| {}),
        row(2, |row| row["created_at"] = json!("2026-09-27T01:00:00Z")),
        row(3, |row| row["body"] = json!(body("s2"))),
        row(4, |row| row["head"]["ref"] = json!(HERE)),
        row(5, |row| row["body"] = json!(null)),
        row(6, |row| row["body"] = marker("s1")),
        row(7, |row| row["body"] = marker("s2")),
    ];
    assert_eq!(picked(&rows), [6, 1], "newest first");
}

#[test]
fn a_draft_armed_or_held_pull_request_is_no_sibling() {
    let label = |name: &str| json!([{"name": name}]);
    for (case, value) in [
        ("draft", json!(true)),
        ("auto_merge", json!({"merge_method": "merge"})),
        ("labels", label("shipyard:hold")),
        ("labels", label("shipyard:no-auto-merge")),
        ("labels", label("owner-decision")),
        ("labels", label("superseded")),
        ("labels", label("PARKED/windows")),
        ("labels", json!([{}])),
        ("labels", json!(null)),
        ("draft", json!(null)),
    ] {
        assert_eq!(
            picked(&[row(1, |row| row[case] = value.clone())]),
            [0; 0],
            "{case} {value}"
        );
    }
    assert_eq!(picked(&[row(1, |row| row["labels"] = label("bug"))]), [1]);
}

fn answer(change: impl FnOnce(&mut Value)) -> Value {
    let mut pr = json!({"state": "OPEN", "isInMergeQueue": false, "reviewDecision": null,
        "comments": {"totalCount": 1, "nodes": [{"body": "verdict: HOLD head:abc"}]},
        "files": {"totalCount": 3, "nodes": [
            {"path": "core/view/src/b.cpp", "additions": 30, "deletions": 10},
            {"path": "core/view/fixtures/c.json", "additions": 900, "deletions": 0},
            {"path": "skills/x/SKILL.md", "additions": 5, "deletions": 0}]}});
    change(&mut pr);
    json!({"data": {"repository": {"pullRequest": pr}}})
}

fn sibling(answer: &Value) -> Option<Sibling> {
    let open = parse_open_prs(&json!([row(9, |_| {})]));
    Sibling::read(&open[0], answer, &noise(), &|path| {
        !path.contains("/fixtures/")
    })
}

#[test]
fn an_approved_queued_or_partly_read_pull_request_is_never_advised() {
    let read = sibling(&answer(|_| {})).expect("open and free");
    assert_eq!((read.files, read.lines), (3, 45));
    assert_eq!(read.families, BTreeSet::from(["core/view".to_owned()]));
    for (key, value) in [
        ("state", json!("MERGED")),
        ("isInMergeQueue", json!(true)),
        ("isInMergeQueue", json!(null)),
        ("reviewDecision", json!("APPROVED")),
        (
            "comments",
            json!({"totalCount": 1, "nodes": [{"body": "ok\nverdict: APPROVE head:abc"}]}),
        ),
        ("comments", json!({"totalCount": 101, "nodes": []})),
        ("comments", json!(null)),
        ("files", json!({"totalCount": 101, "nodes": []})),
        (
            "files",
            json!({"totalCount": 1, "nodes": [{"path": "core/view/a.cpp", "additions": 1}]}),
        ),
    ] {
        assert_eq!(
            sibling(&answer(|pr| pr[key] = value.clone())),
            None,
            "{key}: {value}"
        );
    }
    assert_eq!(sibling(&json!({"errors": [{"message": "slow"}]})), None);
}

fn side(number: u64, lines: usize, files: usize, touched: &[&str]) -> Sibling {
    Sibling {
        number,
        branch: format!("feat/{number}"),
        families: touched.iter().map(|&family| family.to_owned()).collect(),
        files,
        lines,
    }
}

#[test]
fn the_sibling_that_fits_and_shares_most_is_named_in_one_line() {
    let here = Here {
        branch: HERE.to_owned(),
        families: BTreeSet::from(["core/view".to_owned(), "test/view".to_owned()]),
        files: 100,
        lines: 600,
    };
    let pick = |all: &[Sibling]| best(&here, all, 1_000, 150).map(|found| found.number);
    assert_eq!(
        pick(&[side(1, 400, 50, &["core/view"])]),
        Some(1),
        "at both limits"
    );
    assert_eq!(
        pick(&[side(1, 401, 1, &["core/view"])]),
        None,
        "too many lines"
    );
    assert_eq!(
        pick(&[side(1, 1, 51, &["core/view"])]),
        None,
        "too many files"
    );
    assert_eq!(pick(&[side(1, 1, 1, &["docs/a"])]), None, "another area");
    let both = side(1, 12, 1, &["core/view", "test/view"]);
    let newer = side(2, 1, 1, &["core/view"]);
    assert_eq!(pick(&[newer.clone(), both.clone()]), Some(1));
    assert_eq!(pick(&[side(3, 1, 1, &["core/view"]), newer]), Some(3));
    let line = advice(&here, &both, 1_000, (12, 3));
    assert!(!line.contains('\n'));
    assert!(advice(&here, &both, 1_000, (0, 0)).ends_with("Advice only."));
    for part in [
        "#1 (feat/1)",
        "core/view, test/view, 612 counted",
        "limit 1000",
        "--fold feat/1`",
        "3 of 12 such",
    ] {
        assert!(line.contains(part), "{part}: {line}");
    }
}

#[test]
fn advice_is_counted_once_and_followed_only_after_it_was_given() {
    let dir = tempfile::tempdir().expect("dir");
    let ledger = Ledger::at(dir.path());
    assert_eq!(ledger.tally("acme/app"), (0, 0));
    ledger.followed("acme/app", HERE, "feat/1").expect("write");
    assert_eq!(ledger.tally("acme/app"), (0, 0), "nobody advised it");
    for _ in 0..2 {
        ledger.given("acme/app", HERE, "feat/1").expect("write");
        ledger.given("acme/app", HERE, "feat/2").expect("write");
        ledger.given("acme/site", HERE, "feat/1").expect("write");
        assert_eq!(ledger.tally("acme/app").0, 2);
    }
    for _ in 0..2 {
        ledger.followed("acme/app", HERE, "feat/1").expect("write");
        assert_eq!(ledger.tally("acme/app"), (2, 1));
    }
    assert_eq!(ledger.tally("acme/site"), (1, 0));
}
