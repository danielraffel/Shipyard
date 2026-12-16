use std::sync::Arc;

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

fn tiebreak_rows(comments: &[String]) -> Value {
    let temp = tempfile::tempdir().expect("temp");
    let actions = fake_gh(
        &temp,
        &format!(
            r#"
case "$*" in
  *"/issues/42/comments?"*) cat <<'JSON'
{}
JSON
;;
  *"/activity?"*) printf '%s' '[]' ;;
  *) exit 1 ;;
esac
"#,
            comments.join("\n")
        ),
    );
    run_rows(&actions, vec![observed(42, false, "BLOCKED")])
}

const ADVERSARY_TAIL: &str = "\nreviewer: infra-review2\n<!-- session: Host/fleet-pass-reviewer-adversarial-m3-1 agent: infra-review2 -->\n";

#[test]
fn ownerless_facts_lists_a_tiebreak_request_nothing_has_ruled_on() {
    let request = comment(
        1,
        "2026-12-15T20:00:00Z",
        "shipyard-local[bot]",
        "Bot",
        "TIEBREAK-REQUEST: 1156-r3-f1 | 7d19cbba | ruling sought",
    );
    let rows = tiebreak_rows(&[request]);
    assert_eq!(
        rows[0]["unruled_tiebreaks"],
        json!([{"ids": ["1156-r3-f1"], "posted_at": "2026-12-15T20:00:00Z"}])
    );
}

#[test]
fn ownerless_facts_closes_exactly_the_ids_the_adversary_ruled() {
    let request = comment(
        1,
        "2026-12-15T20:00:00Z",
        "shipyard-local[bot]",
        "Bot",
        "TIEBREAK-REQUEST: 1191-r1-f1, 1191-r1-f3 (third round)",
    );
    let ruling = comment(
        2,
        "2026-12-15T22:00:00Z",
        "shipyard-local[bot]",
        "Bot",
        &format!("TIEBREAK-RULING: 1191-r1-f1 | abc | dispute upheld{ADVERSARY_TAIL}"),
    );
    let rows = tiebreak_rows(&[request.clone(), ruling]);
    assert_eq!(
        rows[0]["unruled_tiebreaks"][0]["ids"],
        json!(["1191-r1-f3"])
    );
    // Rulings that do not count: another signer, a human, or before the request.
    let wrong_signer = comment(
        2,
        "2026-12-15T22:00:00Z",
        "shipyard-local[bot]",
        "Bot",
        "TIEBREAK-RULING: 1191-r1-f1 | abc | fixed\nreviewer: pulp-review\n<!-- session: Host/fleet-pass-reviewer-adversarial-m3-1 agent: pulp-review -->\n",
    );
    let human = comment(
        3,
        "2026-12-15T22:00:00Z",
        "someone",
        "User",
        &format!("TIEBREAK-RULING: 1191-r1-f1 | abc | fixed{ADVERSARY_TAIL}"),
    );
    let early = comment(
        4,
        "2026-12-15T19:00:00Z",
        "shipyard-local[bot]",
        "Bot",
        &format!("TIEBREAK-RULING: 1191-r1-f1 | abc | fixed{ADVERSARY_TAIL}"),
    );
    let rows = tiebreak_rows(&[request, wrong_signer, human, early]);
    assert_eq!(
        rows[0]["unruled_tiebreaks"][0]["ids"],
        json!(["1191-r1-f1", "1191-r1-f3"])
    );
}

#[test]
fn ownerless_facts_ignores_a_tiebreak_request_from_a_human_account() {
    let request = comment(
        1,
        "2026-12-15T20:00:00Z",
        "someone",
        "User",
        "TIEBREAK-REQUEST: 1156-r3-f1",
    );
    assert!(
        tiebreak_rows(&[request])[0]
            .get("unruled_tiebreaks")
            .is_none()
    );
}
