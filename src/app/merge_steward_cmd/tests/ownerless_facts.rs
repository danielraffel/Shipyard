use std::sync::Arc;

use super::super::ownerless_facts as facts;
use super::*;

fn observed(number: u64, draft: bool, merge_state: &str) -> ObservedPr {
    parse_pr(
        &json!({
            "id": format!("PR_{number}"),
            "number": number,
            "isDraft": draft,
            "headRefOid": "99403d83614a0e535a3d2a5bac391e5ab326b639",
            "headRefName": "fix/safe-relative-path-helper",
            "isCrossRepository": false,
            "mergeStateStatus": merge_state,
            "labels": [{ "name": "owner-needed" }],
            "createdAt": "2026-10-05T22:00:00Z",
            "updatedAt": "2026-10-06T02:00:00Z",
        }),
        &BTreeMap::new(),
    )
    .expect("PR census")
}

fn run_rows(actions: &GitHubActions, prs: Vec<ObservedPr>) -> Value {
    let mut observation = observation_for(prs[0].clone(), false);
    observation.prs = prs;
    let mut reports: Vec<_> = observation
        .prs
        .iter()
        .map(|pr| PrReport {
            number: pr.fact.number,
            head_sha: pr.fact.head_sha.clone(),
            decision: classify_pr(&pr.fact, &queue_policy(), &BTreeMap::new()),
            mutation: None,
            error: None,
            blocked: crate::app::merge_steward_cmd::blocked_on::Stall::default(),
            required_checks: Vec::new(),
        })
        .collect();
    super::super::ownerless_facts::annotate(actions, &observation, None, &mut reports);
    serde_json::to_value(reports).expect("tick rows")
}

#[test]
fn ownerless_facts_dirty_draft_uses_the_server_push_and_extracts_a_live_claim() {
    let temp = tempfile::tempdir().expect("temp");
    let capture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/github/activity_real_9653.json");
    let raw = std::fs::read_to_string(capture).expect("activity capture");
    let activity: Value = serde_json::from_str(&raw).expect("activity");
    let actions = fake_gh(
        &temp,
        &format!(
            r#"
case "$*" in
  *"/activity?"*) printf '%s' '{}' ;;
  *"/issues/42/comments?"*) printf '%s\n' '{{"id":1,"at":"2026-12-15T05:00:00Z","updated_at":"2026-12-15T05:00:00Z","association":"OWNER","type":"User","login":"owner","body":"repair-claim: x until 2099-01-01T00:00Z"}}' ;;
  *) exit 1 ;;
esac
"#,
            activity["rows"]
        ),
    );
    let rows = run_rows(&actions, vec![observed(42, true, "dirty")]);
    let row = &rows[0];
    assert_eq!(row["draft"], true);
    assert_eq!(row["decision"]["action"], "draft");
    assert_eq!(row["merge_state"], "DIRTY");
    assert_eq!(row["labels"], json!(["owner-needed"]));
    assert_eq!(row["created_at"], "2026-10-05T22:00:00Z");
    assert_eq!(row["last_push_at"], "2026-10-06T00:01:06Z");
    assert_eq!(row["claims_read"], true);
    assert_eq!(
        row["live_claims"],
        json!([{"owner":"x","until":"2099-01-01T00:00:00Z"}])
    );
}

#[test]
fn ownerless_facts_clean_draft_skips_comments_and_an_unreadable_dirty_draft_omits_claims() {
    let temp = tempfile::tempdir().expect("temp");
    let calls = temp.path().join("calls");
    let actions = fake_gh(
        &temp,
        &format!(
            r#"printf '%s\n' "$*" >> '{}'
case "$*" in
  *"/issues/42/comments?"*) echo 'HTTP 403' >&2; exit 1 ;;
  *) printf '%s' '[]' ;;
esac
"#,
            calls.display()
        ),
    );
    let rows = run_rows(
        &actions,
        vec![observed(42, true, "DIRTY"), observed(43, true, "CLEAN")],
    );
    for row in rows.as_array().expect("rows") {
        assert_eq!(row["claims_read"], false);
        assert!(row.get("live_claims").is_none());
        assert!(row["last_push_at"].is_null());
    }
    let reads = std::fs::read_to_string(calls).expect("calls");
    assert!(reads.contains("/issues/42/comments?"), "{reads}");
    assert!(!reads.contains("/issues/43/comments"), "{reads}");
}

#[test]
fn ownerless_facts_reads_non_drafts_and_reuses_gate_comments_without_serving_them_to_the_gate() {
    let temp = tempfile::tempdir().expect("temp");
    let calls = temp.path().join("calls");
    let actions = fake_gh(
        &temp,
        &format!(
            r#"printf '%s\n' "$*" >> '{}'
case "$*" in
  *"/issues/42/comments "*) printf '%s\n' '{{"id":1,"at":"2026-12-15T05:00:00Z","updated_at":"2026-12-15T05:00:00Z","association":"OWNER","type":"User","login":"owner","body":"repair-claim: x until 2099-01-01T00:00Z"}}' ;;
  *"/issues/43/comments?"*) exit 0 ;;
  *"/activity?"*) printf '%s' '[]' ;;
  *) exit 1 ;;
esac
"#,
            calls.display()
        ),
    )
    .with_pass(Arc::new(crate::gh_pass::GhPass::caching()));
    let gate_args = [
        "api",
        "--paginate",
        "repos/owner/repo/issues/42/comments",
        "--jq",
        crate::head_approval::COMMENT_RECORD_JQ,
    ]
    .map(str::to_owned);
    actions.run_gh(&gate_args).expect("gate read");
    actions.run_gh(&gate_args).expect("fresh gate read");
    let rows = run_rows(
        &actions,
        vec![observed(42, false, "CLEAN"), observed(43, false, "BLOCKED")],
    );
    assert_eq!(rows[0]["live_claims"][0]["owner"], "x");
    assert_eq!(rows[1]["claims_read"], true);
    assert_eq!(rows[1]["live_claims"], json!([]));
    let reads = std::fs::read_to_string(calls).expect("calls");
    assert_eq!(reads.matches("/issues/42/comments").count(), 2, "{reads}");
    assert_eq!(reads.matches("/issues/43/comments").count(), 1, "{reads}");
}

#[test]
fn ownerless_facts_resolves_an_unknown_draft_merge_state_at_the_census_head() {
    let temp = tempfile::tempdir().expect("temp");
    let actions = fake_gh(
        &temp,
        r#"
case "$*" in
  *"/pulls/42") printf '%s' '{"head":{"sha":"99403d83614a0e535a3d2a5bac391e5ab326b639"},"mergeable_state":"dirty"}' ;;
  *"/pulls/43") printf '%s' '{"head":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"mergeable_state":"dirty"}' ;;
  *"/issues/42/comments?"*) exit 0 ;;
  *"/activity?"*) printf '%s' '[]' ;;
  *) exit 1 ;;
esac
"#,
    );
    let rows = run_rows(
        &actions,
        vec![observed(42, true, "UNKNOWN"), observed(43, true, "UNKNOWN")],
    );
    assert_eq!(rows[0]["decision"]["action"], "draft");
    assert_eq!(rows[0]["merge_state"], "DIRTY");
    assert_eq!(rows[0]["claims_read"], true);
    assert_eq!(rows[1]["merge_state"], "UNKNOWN");
    assert_eq!(rows[1]["claims_read"], false);
    assert!(rows[1].get("live_claims").is_none());
}

fn comment(id: u64, at: &str, login: &str, kind: &str, body: &str) -> String {
    json!({"id": id, "at": at, "updated_at": at, "association": "NONE", "type": kind,
           "login": login, "body": body})
    .to_string()
}

const HEAD: &str = "99403d83614a0e535a3d2a5bac391e5ab326b639";
const OLD: &str = "1111111111111111111111111111111111111111";
const REF: &str = "danielraffel/Shipyard#42";

fn request(id: u64, at: &str, ids: &str, head: &str) -> Value {
    serde_json::from_str(&comment(
        id,
        at,
        "shipyard-local[bot]",
        "Bot",
        &format!("TIEBREAK-REQUEST: {ids} | {head} | reviewer says unfixed"),
    ))
    .expect("request")
}

fn ruling(id: u64, at: &str, finding: &str, head: &str, disposition: &str, signer: &str) -> Value {
    serde_json::from_str(&comment(
        id,
        at,
        "shipyard-local[bot]",
        "Bot",
        &format!(
            "Tiebreak ruling: {finding} | {head} | {disposition}\n\nwhy\n\nreviewer: {signer}\n"
        ),
    ))
    .expect("ruling")
}

fn ids(open: &[facts::Tiebreak]) -> Vec<Vec<String>> {
    open.iter().map(|item| item.ids.clone()).collect()
}

fn open(records: &[Value], ledger: &facts::Ledger) -> Vec<Vec<String>> {
    ids(&facts::unruled_tiebreaks(
        records,
        "danielraffel/Shipyard",
        42,
        HEAD,
        ledger,
    ))
}

fn recorded(id: u64, finding: &str, head: &str, disposition: &str) -> facts::Ledger {
    facts::Ledger::with(id, REF, head, &format!("TIEBREAK:{finding}:{disposition}"))
}

#[test]
fn ownerless_facts_lists_a_tiebreak_request_nothing_has_ruled_on() {
    let temp = tempfile::tempdir().expect("temp");
    let body = comment(
        1,
        "2026-12-15T20:00:00Z",
        "shipyard-local[bot]",
        "Bot",
        &format!("TIEBREAK-REQUEST: 1156-r3-f1 | {HEAD} | ruling sought"),
    );
    let actions = fake_gh(
        &temp,
        &format!(
            "case \"$*\" in\n  *\"/issues/42/comments?\"*) cat <<'JSON'\n{body}\nJSON\n;;\n  *\"/activity?\"*) printf '%s' '[]' ;;\n  *) exit 1 ;;\nesac\n"
        ),
    );
    let rows = run_rows(&actions, vec![observed(42, false, "BLOCKED")]);
    assert_eq!(
        rows[0]["unruled_tiebreaks"],
        json!([{"ids": ["1156-r3-f1"], "posted_at": "2026-12-15T20:00:00Z"}])
    );
    assert_eq!(rows[0]["tiebreaks_read"], true);
}

#[test]
fn ownerless_facts_a_recorded_ruling_closes_exactly_its_id() {
    let records = [
        request(1, "2026-12-15T20:00:00Z", "1191-r1-f1, 1191-r1-f3", HEAD),
        ruling(
            2,
            "2026-12-15T22:00:00Z",
            "1191-r1-f1",
            HEAD,
            "dispute upheld",
            "infra-review2",
        ),
    ];
    let ledger = recorded(2, "1191-r1-f1", HEAD, "dispute upheld");
    assert_eq!(open(&records, &ledger), vec![vec!["1191-r1-f3".to_owned()]]);
}

#[test]
fn ownerless_facts_a_ruling_without_a_ledger_row_or_for_another_head_closes_nothing() {
    let want = vec![vec!["1191-r1-f1".to_owned()]];
    let req = request(1, "2026-12-15T20:00:00Z", "1191-r1-f1", HEAD);
    let good = ruling(
        2,
        "2026-12-15T22:00:00Z",
        "1191-r1-f1",
        HEAD,
        "fixed",
        "infra-review2",
    );
    // No row, so a posted-form comment from the fleet bot proves nothing.
    assert_eq!(
        open(&[req.clone(), good.clone()], &facts::Ledger::default()),
        want
    );
    // Control: with its row the same comment closes it.
    assert!(
        open(
            &[req.clone(), good],
            &recorded(2, "1191-r1-f1", HEAD, "fixed")
        )
        .is_empty()
    );
    for (case, record, ledger) in [
        (
            "ruling for another head",
            ruling(
                2,
                "2026-12-15T22:00:00Z",
                "1191-r1-f1",
                OLD,
                "fixed",
                "infra-review2",
            ),
            recorded(2, "1191-r1-f1", OLD, "fixed"),
        ),
        (
            "invalid disposition",
            ruling(
                2,
                "2026-12-15T22:00:00Z",
                "1191-r1-f1",
                HEAD,
                "maybe",
                "infra-review2",
            ),
            recorded(2, "1191-r1-f1", HEAD, "maybe"),
        ),
        (
            "another signer",
            ruling(
                2,
                "2026-12-15T22:00:00Z",
                "1191-r1-f1",
                HEAD,
                "fixed",
                "pulp-review",
            ),
            recorded(2, "1191-r1-f1", HEAD, "fixed"),
        ),
        (
            "ledger row for another disposition",
            ruling(
                2,
                "2026-12-15T22:00:00Z",
                "1191-r1-f1",
                HEAD,
                "fixed",
                "infra-review2",
            ),
            recorded(2, "1191-r1-f1", HEAD, "unfixed"),
        ),
        (
            "before the request",
            ruling(
                2,
                "2026-12-15T19:00:00Z",
                "1191-r1-f1",
                HEAD,
                "fixed",
                "infra-review2",
            ),
            recorded(2, "1191-r1-f1", HEAD, "fixed"),
        ),
    ] {
        assert_eq!(open(&[req.clone(), record], &ledger), want, "{case}");
    }
}

#[test]
fn ownerless_facts_an_edited_comment_counts_for_nothing() {
    let mut edited_request = request(1, "2026-12-15T20:00:00Z", "1191-r1-f1", HEAD);
    edited_request["updated_at"] = json!("2026-12-15T20:30:00Z");
    assert!(open(&[edited_request], &facts::Ledger::default()).is_empty());
    let req = request(1, "2026-12-15T20:00:00Z", "1191-r1-f1", HEAD);
    let mut edited_ruling = ruling(
        2,
        "2026-12-15T22:00:00Z",
        "1191-r1-f1",
        HEAD,
        "fixed",
        "infra-review2",
    );
    edited_ruling["updated_at"] = json!("2026-12-15T23:00:00Z");
    // An edited ruling cannot suppress the alert, even with a ledger row.
    assert_eq!(
        open(
            &[req, edited_ruling],
            &recorded(2, "1191-r1-f1", HEAD, "fixed")
        ),
        vec![vec!["1191-r1-f1".to_owned()]]
    );
}

#[test]
fn ownerless_facts_reads_every_request_record_and_skips_stale_quoted_or_headless_ones() {
    let both = serde_json::from_str::<Value>(&comment(
        1,
        "2026-12-15T20:00:00Z",
        "shipyard-local[bot]",
        "Bot",
        &format!("TIEBREAK-REQUEST: 1-r1-f1 | {HEAD} | a\nTIEBREAK-REQUEST: 2-r1-f1 | {HEAD} | b"),
    ))
    .expect("both");
    assert_eq!(
        open(&[both], &facts::Ledger::default()),
        vec![vec!["1-r1-f1".to_owned()], vec!["2-r1-f1".to_owned()]]
    );
    let quoted = serde_json::from_str::<Value>(&comment(
        1,
        "2026-12-15T20:00:00Z",
        "shipyard-local[bot]",
        "Bot",
        &format!("> TIEBREAK-REQUEST: 1-r1-f1 | {HEAD} | a\n```\nTIEBREAK-REQUEST: 2-r1-f1 | {HEAD} | b\n```\nTIEBREAK-REQUEST: 3-r1-f1"),
    ))
    .expect("quoted");
    assert!(open(&[quoted], &facts::Ledger::default()).is_empty());
    let stale = request(1, "2026-12-15T20:00:00Z", "1-r1-f1", OLD);
    assert!(open(&[stale], &facts::Ledger::default()).is_empty());
}

#[test]
fn ownerless_facts_ignores_a_tiebreak_request_from_a_human_account() {
    let human = serde_json::from_str::<Value>(&comment(
        1,
        "2026-12-15T20:00:00Z",
        "someone",
        "User",
        &format!("TIEBREAK-REQUEST: 1156-r3-f1 | {HEAD} | x"),
    ))
    .expect("human");
    assert!(open(&[human], &facts::Ledger::default()).is_empty());
}
