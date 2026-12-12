use serde_json::{Value, json};

use super::{ApprovalBlocker, Records, diagnose, not_approved};
use crate::head_approval::tests::by_default;
use crate::head_approval::{ApprovalPolicy, Ejection, HeadGate, decide_for_author};

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OLD_HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn fixture(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/github/review_before_arm")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).expect("fixture")).expect("json")
}

/// A REST comment as the gate's records read it.
fn record(rest: &Value) -> Value {
    json!({"id": rest["id"], "login": rest["user"]["login"], "type": rest["user"]["type"],
           "association": rest["author_association"], "at": rest["created_at"],
           "body": rest["body"]})
}

/// A `--slurp` comments capture, flattened to gate records.
fn slurped_comments(name: &str) -> Vec<Value> {
    fixture(name)
        .as_array()
        .expect("pages")
        .iter()
        .flat_map(|page| page.as_array().cloned().unwrap_or_default())
        .map(|rest| record(&rest))
        .collect()
}

fn pull_head(name: &str) -> String {
    fixture(name)["head"]["sha"]
        .as_str()
        .expect("head")
        .to_owned()
}

/// The gate's verdict and the diagnosis, the way `evaluate_events` pairs them.
fn judge(
    policy: &ApprovalPolicy,
    head: &str,
    reviews: &[Value],
    comments: &[Value],
    author: Option<&str>,
) -> Option<ApprovalBlocker> {
    judge_with_hold(policy, head, reviews, comments, author).0
}

fn judge_with_hold(
    policy: &ApprovalPolicy,
    head: &str,
    reviews: &[Value],
    comments: &[Value],
    author: Option<&str>,
) -> (Option<ApprovalBlocker>, Option<super::HoldEvidence>) {
    judge_with_edit_history(policy, head, reviews, comments, author, UNCHANGED)
}

const UNCHANGED: super::super::RunGh<'_> =
    &|_| Ok(r#"{"data":{"node":{"lastEditedAt":null}}}"#.to_owned());

fn judge_with_edit_history(
    policy: &ApprovalPolicy,
    head: &str,
    reviews: &[Value],
    comments: &[Value],
    author: Option<&str>,
    run_gh: crate::head_approval::RunGh<'_>,
) -> (Option<ApprovalBlocker>, Option<super::HoldEvidence>) {
    let queue = json!({"data": {"repository": {"pullRequest": {
        "timelineItems": {"nodes": []}}}}});
    let gate = decide_for_author(policy, head, reviews, comments, &queue, false, author);
    let mut hold = None;
    let blocker = diagnose(
        &gate,
        &Records {
            head,
            reviews,
            comments,
            all_comments: comments,
            run_gh,
        },
        policy,
        author,
        &mut hold,
    );
    (blocker, hold)
}

fn fleet(at: &str, body: &str) -> Value {
    json!({"id": 7, "login": "shipyard-local[bot]", "type": "Bot", "association": "CONTRIBUTOR",
           "at": at, "body": body})
}

#[test]
fn repair_comment_must_name_the_held_head_and_be_posted_after_the_hold() {
    let policy = by_default("Generous-Corp/pulp");
    let posted = "2026-10-31T10:00:00Z";
    let later = "2026-10-31T10:01:00Z";
    let hold = fleet(
        posted,
        &format!("reviewer: infra-review2\nverdict: HOLD head:{HEAD}"),
    );
    let matching = format!("repaired: fix the race at {HEAD}");
    let unrelated = format!("repaired: fix the race at {OLD_HEAD}");
    let mention = format!("The plan says {matching}");
    for (body, created, updated, expected) in [
        (
            matching.as_str(),
            "2026-10-31T09:59:59Z",
            "2026-10-31T09:59:59Z",
            false,
        ),
        (matching.as_str(), posted, posted, false),
        (unrelated.as_str(), later, later, false),
        (mention.as_str(), later, later, false),
        (matching.as_str(), later, "2026-10-31T10:02:00Z", false),
        (matching.as_str(), later, later, true),
    ] {
        let comment = json!({"id": 10, "node_id": "IC_10", "at": created, "updated_at": updated,
                "body": body, "login": "author"});
        let (blocker, activity) =
            judge_with_hold(&policy, HEAD, &[], &[hold.clone(), comment], Some("author"));
        assert!(
            matches!(blocker, Some(ApprovalBlocker::Held { .. }))
                && activity.is_some_and(
                    |hold| hold.head == HEAD && hold.repair_commented == Some(expected)
                ),
            "{body:?} at {created}, updated {updated}: {blocker:?}"
        );
    }
}

#[test]
fn repair_evidence_requires_graphql_proof_for_hold_claim_and_marker() {
    let policy = by_default("Generous-Corp/pulp");
    let posted = "2026-10-31T10:00:00Z";
    let mut hold = fleet(
        posted,
        &format!("FINDINGS:\n- f1 | a.rs:3 | fix the check\nverdict: HOLD head:{HEAD}"),
    );
    hold["updated_at"] = json!(posted);
    hold["node_id"] = json!("IC_hold");
    let claim = json!({"id": 9, "node_id": "IC_claim", "at": "2026-10-31T10:01:00Z",
        "updated_at": "2026-10-31T10:01:00Z",
        "body": "repair-claim: repair-lane until 2026-10-31T11:00:00Z\n<!-- session: m5/claim-session agent: repair-1 -->",
        "login": "shipyard-local[bot]", "type": "Bot"});
    let marker = json!({"id": 10, "node_id": "IC_marker", "at": "2026-10-31T10:02:00Z",
        "updated_at": "2026-10-31T10:02:00Z",
        "body": format!("repaired: fixed at {HEAD}\n<!-- session: m5/claim-session agent: repair-1 -->"),
        "login": "shipyard-local[bot]", "type": "Bot"});
    let comments = [hold, claim, marker];
    for (node, edited_at, guidance, activity) in [
        ("", None, Some(7), Some(true)),
        ("IC_hold", Some("2026-10-31T10:00:00Z"), None, Some(true)),
        (
            "IC_claim",
            Some("2026-10-31T10:01:00Z"),
            Some(7),
            Some(false),
        ),
        (
            "IC_marker",
            Some("2026-10-31T10:02:00Z"),
            Some(7),
            Some(false),
        ),
        ("IC_hold", None, None, Some(true)),
        ("IC_claim", None, Some(7), None),
        ("IC_marker", None, Some(7), None),
    ] {
        let read = |args: &[String]| {
            assert!(args.iter().any(|arg| arg.contains("lastEditedAt")));
            if args.last().unwrap() != &format!("id={node}") {
                return UNCHANGED(args);
            }
            let edited_at = edited_at.ok_or("edit history unavailable")?;
            Ok(json!({"data": {"node": {"lastEditedAt": edited_at}}}).to_string())
        };
        let (blocker, hold) =
            judge_with_edit_history(&policy, HEAD, &[], &comments, Some("author"), &read);
        assert!(matches!(blocker, Some(ApprovalBlocker::Held { .. })));
        let hold = hold.unwrap();
        assert_eq!(hold.repair_check_comment, guidance, "{node}: push guidance");
        assert_eq!(hold.repair_commented, activity, "{node}: repair activity");
    }
}

#[test]
fn unrelated_commenter_cannot_mark_a_hold_repaired() {
    let policy = by_default("Generous-Corp/pulp");
    let hold = fleet(
        "2026-10-31T10:00:00Z",
        &format!("verdict: HOLD head:{HEAD}"),
    );
    let marker = json!({"id": 8, "at": "2026-10-31T10:02:00Z",
        "updated_at": "2026-10-31T10:02:00Z", "body": format!("repaired: fixed at {HEAD}"),
        "login": "bystander", "type": "User", "association": "NONE"});
    let (_, evidence) = judge_with_hold(&policy, HEAD, &[], &[hold, marker], Some("author"));
    assert_eq!(evidence.unwrap().repair_commented, Some(false));
}

#[test]
fn verified_repair_claimant_can_mark_a_hold_repaired() {
    let policy = by_default("Generous-Corp/pulp");
    let hold = fleet(
        "2026-10-31T10:00:00Z",
        &format!("verdict: HOLD head:{HEAD}"),
    );
    let claim = json!({"id": 9, "node_id": "IC_9", "at": "2026-10-31T10:01:00Z",
        "updated_at": "2026-10-31T10:01:00Z",
        "body": "repair-claim: repair-lane until 2026-10-31T11:00:00Z\n<!-- session: m5/claim-session agent: repair-1 -->",
        "login": "shipyard-local[bot]", "type": "Bot", "association": "NONE"});
    let marker = json!({"id": 10, "node_id": "IC_10", "at": "2026-10-31T10:02:00Z",
        "updated_at": "2026-10-31T10:02:00Z",
        "body": format!("repaired: fixed at {HEAD}\n<!-- session: m5/claim-session agent: repair-1 -->"),
        "login": "shipyard-local[bot]", "type": "Bot", "association": "NONE"});
    let (_, evidence) = judge_with_hold(
        &policy,
        HEAD,
        &[],
        &[hold.clone(), claim.clone(), marker.clone()],
        Some("author"),
    );
    assert_eq!(evidence.unwrap().repair_commented, Some(true));
    for updated in [Some("2026-10-31T10:01:30Z"), None, Some("invalid")] {
        let mut unverified = claim.clone();
        unverified.as_object_mut().unwrap().remove("updated_at");
        if let Some(updated) = updated {
            unverified["updated_at"] = json!(updated);
        }
        let (_, evidence) = judge_with_hold(
            &policy,
            HEAD,
            &[],
            &[hold.clone(), unverified, marker.clone()],
            Some("author"),
        );
        assert_eq!(
            evidence.unwrap().repair_commented,
            Some(false),
            "{updated:?}"
        );
    }
    let mut wrong_session = marker.clone();
    wrong_session["body"] = json!(format!(
        "repaired: fixed at {HEAD}\n<!-- session: m5/another-session agent: repair-1 -->"
    ));
    let (_, evidence) = judge_with_hold(
        &policy,
        HEAD,
        &[],
        &[hold.clone(), claim.clone(), wrong_session],
        Some("app/shipyard-local"),
    );
    assert_eq!(evidence.unwrap().repair_commented, Some(false));
    let mut other = marker;
    other["login"] = json!("bystander");
    let (_, evidence) = judge_with_hold(&policy, HEAD, &[], &[hold, claim, other], Some("author"));
    assert_eq!(evidence.unwrap().repair_commented, Some(false));
}

#[test]
fn repair_claim_attribution_requires_a_direct_claim_with_readable_expiry() {
    let policy = by_default("Generous-Corp/pulp");
    let hold = fleet(
        "2026-10-31T10:00:00Z",
        &format!("verdict: HOLD head:{HEAD}"),
    );
    let identity = "<!-- session: m5/claim-session agent: repair-1 -->";
    let marker = json!({"id": 10, "node_id": "IC_10", "at": "2026-10-31T10:03:00Z",
        "updated_at": "2026-10-31T10:03:00Z", "login": "shipyard-local[bot]", "type": "Bot",
        "body": format!("repaired: fixed at {HEAD}\n{identity}")});
    let claim = |id, at, body: &str| {
        json!({"id": id, "node_id": format!("IC_{id}"), "at": at, "updated_at": at, "body": format!("{body}\n{identity}"),
            "login": "shipyard-local[bot]", "type": "Bot"})
    };
    let direct = claim(
        8,
        "2026-10-31T10:01:00Z",
        "repair-claim: repair-lane until 2026-10-31T11:00:00Z",
    );
    let invalid = claim(
        8,
        "2026-10-31T10:01:00Z",
        "repair-claim: repair-lane until invalid",
    );
    let invalid_suffix = claim(
        8,
        "2026-10-31T10:01:00Z",
        "repair-claim: repair-lane until 2026-10-31T11:00:00Zoops",
    );
    let expired = claim(
        8,
        "2026-10-31T10:01:00Z",
        "repair-claim: repair-lane until 2026-10-31T10:02:00Z",
    );
    let tied = claim(
        8,
        "2026-10-31T10:03:00Z",
        "repair-claim: repair-lane until 2026-10-31T11:00:00Z",
    );
    let mut original = claim(
        8,
        "2026-10-31T10:01:00Z",
        "repair-claim: original-lane until 2026-10-31T11:00:00Z",
    );
    let take = claim(
        9,
        "2026-10-31T10:02:00Z",
        "repair-claim-taken: repair-lane from original-lane",
    );
    let transfer = vec![original.clone(), take.clone()];
    original["updated_at"] = json!("2026-10-31T10:01:30Z");
    for (records, expected, reason) in [
        (vec![direct], true, "direct"),
        (vec![invalid], false, "invalid expiry"),
        (vec![invalid_suffix], false, "invalid expiry suffix"),
        (vec![expired], false, "expired"),
        (vec![tied], false, "same timestamp"),
        (transfer, false, "transfer"),
        (vec![original, take], false, "transfer after edited origin"),
    ] {
        let records = [vec![hold.clone()], records, vec![marker.clone()]].concat();
        let (_, evidence) = judge_with_hold(&policy, HEAD, &[], &records, Some("author"));
        assert_eq!(
            evidence.unwrap().repair_commented,
            Some(expected),
            "{reason}"
        );
    }
}

#[test]
fn held_report_identifies_only_comments_repair_check_can_read() {
    let policy = by_default("Generous-Corp/pulp");
    let posted = "2026-10-31T10:00:00Z";
    let body = format!("FINDINGS:\n- f1 | a.rs:3 | fix the check\nverdict: HOLD head:{HEAD}");
    let mut comment = fleet(posted, &body);
    comment["updated_at"] = json!(posted);
    comment["node_id"] = json!("IC_7");

    let review = json!({"id": 8, "login": "reviewer", "type": "User",
        "association": "MEMBER", "state": "CHANGES_REQUESTED", "commit_id": HEAD,
        "at": posted, "body": body});
    let mut edited = comment.clone();
    edited["updated_at"] = json!("2026-10-31T10:01:00Z");
    let mut missing_stamp = comment.clone();
    missing_stamp.as_object_mut().unwrap().remove("updated_at");
    let mut other_comment = comment.clone();
    other_comment["login"] = json!("reviewer");
    other_comment["type"] = json!("User");
    other_comment["association"] = json!("MEMBER");
    for (reviews, comments, record, checked) in [
        (vec![], vec![comment.clone()], "comment", Some(7)),
        (vec![review], vec![comment], "review", None),
        (vec![], vec![other_comment], "comment", None),
        (vec![], vec![edited], "comment", None),
        (vec![], vec![missing_stamp], "comment", None),
    ] {
        let records = |values: &[Value]| {
            values
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let read = |args: &[String]| {
            if args.iter().any(|arg| arg.ends_with("/pulls/7/reviews")) {
                Ok(records(&reviews))
            } else if args.iter().any(|arg| arg.ends_with("/issues/7/comments")) {
                Ok(records(&comments))
            } else if args
                .iter()
                .any(|arg| arg == &format!("repos/Generous-Corp/pulp/commits/{HEAD}"))
            {
                Ok("2026-10-31T09:00:00Z".to_owned())
            } else if args.iter().any(|arg| arg == "id=IC_7") {
                UNCHANGED(args)
            } else {
                panic!("unexpected read: {args:?}");
            }
        };
        let (gate, _, blocker, evidence) = crate::head_approval::evaluate_with_hold_evidence(
            &read,
            "Generous-Corp/pulp",
            7,
            HEAD,
            &policy,
            &Value::Null,
            Some("author"),
        )
        .unwrap();
        assert!(!gate.allows(), "{gate:?}");
        assert!(
            matches!(blocker, Some(ApprovalBlocker::Held { record: kind, .. }) if kind == record)
        );
        assert_eq!(evidence.unwrap().repair_check_comment, checked);
    }
}

/// Generous-Corp/pulp#11175 sat 3.9 h reported as "waiting for approval"
/// while it carried an APPROVE of its exact head: the App comment
/// 6544869514 is stamped `unattributed`, so the gate excludes it. That is
/// not "no verdict" — a reviewer did review it — and must not read as one.
#[test]
fn pulp_11175s_unattributed_approval_is_excluded_not_no_verdict() {
    let comment = record(&fixture("pulp-11175-unattributed-approve.json"));
    let head = "38615951c673da7532801491d21081aea8d25d35";
    let policy = by_default("Generous-Corp/pulp");
    let blocker = judge(
        &policy,
        head,
        &[],
        std::slice::from_ref(&comment),
        Some("shipyard-local[bot]"),
    )
    .expect("the gate refuses the head");
    assert_ne!(blocker, ApprovalBlocker::NoVerdict);
    assert_eq!(blocker.token(), "approval_excluded:unattributed");
    assert_eq!(blocker.since(), Some("2026-10-31T14:43:31Z"));
    let ApprovalBlocker::Excluded { id, .. } = blocker else {
        panic!("excluded");
    };
    assert_eq!(id, Some(6_544_869_514));
}

/// danielraffel/tartci#513: the only comment carries no verdict line.
#[test]
fn tartci_513_has_no_verdict() {
    let comments = slurped_comments("tartci-513-comments.json");
    let head = pull_head("tartci-513-pull.json");
    let blocker = judge(
        &by_default("danielraffel/tartci"),
        &head,
        &[],
        &comments,
        None,
    );
    assert_eq!(blocker, Some(ApprovalBlocker::NoVerdict));
    assert_eq!(blocker.expect("refused").token(), "no_verdict");
}

/// danielraffel/tartci#490: a HOLD names the current head. The token names
/// the holder and the comment that holds it.
#[test]
fn tartci_490_is_held_with_holder_and_comment() {
    let comments = slurped_comments("tartci-490-comments.json");
    let head = pull_head("tartci-490-pull.json");
    let blocker = judge(
        &by_default("danielraffel/tartci"),
        &head,
        &[],
        &comments,
        None,
    )
    .expect("refused");
    assert_eq!(blocker.token(), "held");
    let ApprovalBlocker::Held {
        holder,
        record,
        id,
        at,
    } = blocker
    else {
        panic!("held: {blocker:?}");
    };
    assert_eq!(record, "comment");
    assert_eq!(id, Some(6_133_569_336));
    assert_eq!(at.as_deref(), Some("2026-10-12T22:12:59Z"));
    assert!(!holder.is_empty());
}

/// danielraffel/tartci#511: the only APPROVE names an earlier head.
#[test]
fn tartci_511_approval_names_an_older_head() {
    let comments = slurped_comments("tartci-511-comments.json");
    let head = pull_head("tartci-511-pull.json");
    let blocker = judge(
        &by_default("danielraffel/tartci"),
        &head,
        &[],
        &comments,
        None,
    )
    .expect("refused");
    assert_eq!(blocker.token(), "approval_excluded:stale_head");
    assert_eq!(
        blocker,
        ApprovalBlocker::StaleHead {
            approved_head: "0d7179d1ffd76a84ae4617d7db48843ef6c47ade".to_owned(),
            at: Some("2026-10-12T22:00:33Z".to_owned()),
        }
    );
}

/// An App APPROVE signed by a reviewer no signer list counts.
#[test]
fn an_uncounted_signer_is_named() {
    let mut policy = by_default("Generous-Corp/pulp");
    policy.signers = Some(vec!["infra-review2".to_owned()]);
    let approval = fleet(
        "2026-10-31T10:00:00Z",
        &format!(
            "reviewer: pulp-review2\n<!-- session: Daniels-Mac-Studio-m3/08fb81d8 -->\nverdict: APPROVE head:{HEAD}"
        ),
    );
    let blocker =
        judge(&policy, HEAD, &[], &[approval], Some("shipyard-local[bot]")).expect("refused");
    assert_eq!(blocker.token(), "approval_excluded:uncounted_signer");
    assert_eq!(blocker.since(), Some("2026-10-31T10:00:00Z"));
}

/// The pull request's own author cannot approve it.
#[test]
fn the_authors_own_approval_is_named() {
    let policy = by_default("Generous-Corp/pulp");
    let own = json!({"id": 9, "login": "danielraffel", "type": "User", "association": "OWNER",
                     "at": "2026-10-31T11:00:00Z",
                     "body": format!("verdict: APPROVE head:{HEAD}")});
    let blocker = judge(&policy, HEAD, &[], &[own], Some("danielraffel")).expect("refused");
    assert_eq!(blocker.token(), "approval_excluded:pr_author");
}

/// An APPROVE naming the head but posted before the head's commit is
/// dropped by the gate; the diagnosis says so instead of "no verdict".
#[test]
fn an_approval_older_than_the_head_commit_is_named() {
    let policy = by_default("Generous-Corp/pulp");
    let early = fleet(
        "2026-10-31T09:00:00Z",
        &format!("verdict: APPROVE head:{HEAD}"),
    );
    let blocker = not_approved(
        &Records {
            head: HEAD,
            reviews: &[],
            comments: &[],
            all_comments: std::slice::from_ref(&early),
            run_gh: UNCHANGED,
        },
        &policy,
        None,
        &mut None,
    );
    assert_eq!(blocker.token(), "approval_excluded:predates_head");
    assert_eq!(blocker.since(), Some("2026-10-31T09:00:00Z"));
}

/// A HOLD outranks an excluded approval: only a push can unhold it.
#[test]
fn a_hold_outranks_an_excluded_approval_and_an_older_head() {
    let policy = by_default("Generous-Corp/pulp");
    let comments = [
        fleet(
            "2026-10-31T08:00:00Z",
            &format!("verdict: APPROVE head:{OLD_HEAD}"),
        ),
        fleet(
            "2026-10-31T09:00:00Z",
            &format!(
                "<!-- session: Daniels-Mac-Studio-m3/unattributed -->\nverdict: APPROVE head:{HEAD}"
            ),
        ),
        fleet(
            "2026-10-31T10:00:00Z",
            &format!("reviewer: infra-review2\nverdict: HOLD head:{HEAD}"),
        ),
    ];
    let blocker =
        judge(&policy, HEAD, &[], &comments, Some("shipyard-local[bot]")).expect("refused");
    assert_eq!(blocker.token(), "held");
    let ApprovalBlocker::Held { holder, .. } = blocker else {
        panic!("held");
    };
    assert_eq!(holder, "infra-review2");
}

#[test]
fn approved_and_not_required_heads_have_no_blocker() {
    let records = Records {
        head: HEAD,
        reviews: &[],
        comments: &[],
        all_comments: &[],
        run_gh: UNCHANGED,
    };
    let policy = by_default("Generous-Corp/pulp");
    assert_eq!(
        diagnose(&HeadGate::NotRequired, &records, &policy, None, &mut None),
        None
    );
}

#[test]
fn ejection_cap_and_self_approval_map_to_their_own_tokens() {
    let records = Records {
        head: HEAD,
        reviews: &[],
        comments: &[],
        all_comments: &[],
        run_gh: UNCHANGED,
    };
    let policy = by_default("Generous-Corp/pulp");
    let cap = diagnose(
        &HeadGate::EjectionCap {
            head: HEAD.to_owned(),
            ejections: vec![Ejection {
                reason: "failed_checks".to_owned(),
                cause: "checks failed",
                at: Some("2026-10-31T12:00:00Z".to_owned()),
            }],
        },
        &records,
        &policy,
        None,
        &mut None,
    )
    .expect("refused");
    assert_eq!(cap.token(), "ejection_cap");
    assert_eq!(cap.since(), Some("2026-10-31T12:00:00Z"));
    let own = diagnose(
        &HeadGate::SelfApproved {
            head: HEAD.to_owned(),
            agent: "m3:infra".to_owned(),
        },
        &records,
        &policy,
        None,
        &mut None,
    )
    .expect("refused");
    assert_eq!(own.token(), "approval_excluded:self_approved");
}

/// An App APPROVE whose comment was edited after it was posted is named as
/// such (merge-queue-rehearsal#47: a PR token edited an App comment).
#[test]
fn an_edited_approval_is_named() {
    let mut policy = by_default("Generous-Corp/pulp");
    policy.signers = Some(vec!["pulp-review".to_owned()]);
    let mut approval = fleet(
        "2026-10-31T10:00:00Z",
        &format!(
            "reviewer: pulp-review\n<!-- session: Daniels-Mac-Studio-m3/08fb81d8 -->\nverdict: APPROVE head:{HEAD}"
        ),
    );
    approval["updated_at"] = json!("2026-10-31T10:00:00Z");
    assert_eq!(
        judge(
            &policy,
            HEAD,
            &[],
            std::slice::from_ref(&approval),
            Some("someone")
        ),
        None,
        "control: unedited, it approves"
    );
    approval["updated_at"] = json!("2026-10-31T10:05:00Z");
    let blocker = judge(&policy, HEAD, &[], &[approval], Some("someone")).expect("refused");
    assert_eq!(blocker.token(), "approval_excluded:edited");
}
