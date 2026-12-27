use serde_json::{Value, json};

use super::{
    Approval, ApprovalPolicy, EJECTION_CAP, HeadGate, decide, decide_excusing, decide_for_author,
    ejection_cause, find_approval, head_ejections, read_policy,
};

/// The heads Generous-Corp/pulp#9438 was force-pushed to on 2026-10-04, in
/// order. Each push was followed within seconds by Shipyard re-arming it.
pub(crate) const PR_9438_HEADS: &[&str] = &[
    "d89dfa7b4ee1b11b797d9d03edfdeddf640b8d3c",
    "92f3fceadd215065fe8f5e817b698b13f7e32199",
    "5c64192d3ed885cfb9ef9eec4b034987cad0434e",
    "7f7bf0bcab7305af2892e82e497ff0cb0456f820",
    "df36a4160da0e35101f04cc9417129f849a93fc0",
    "d9385a887b82ebaedfc985030c6ae6d664d62742",
    "db2c94acbfddf9583fed3c6142288a57870ca4d5",
];

/// #9438's merge-queue timeline as `PR_QUEUE_STATE_QUERY` returned it just
/// after the force-push to `head`: every event up to and including that push.
///
/// Each removal's `beforeCommit` is the merge-group commit, carrying the
/// parents `PR_QUEUE_STATE_QUERY` selects. The parents were read from
/// `repos/Generous-Corp/pulp/commits/<group>` on 2026-11-13: the second is the
/// head the queue removed (an earlier head, `PR_9438_HEADS[2]`, then
/// `PR_9438_HEADS[5]`), the first the queue base.
pub(crate) fn pr_9438_queue(head: &str) -> Value {
    let removal = |at: &str, reason: &str, oid: &str, parents: [&str; 2]| {
        json!({"__typename": "RemovedFromMergeQueueEvent", "createdAt": at, "reason": reason,
               "actor": {"login": "shipyard-local"},
               "beforeCommit": {"oid": oid, "parents": {"nodes": [
                   {"oid": parents[0]}, {"oid": parents[1]}]}}})
    };
    let push = |at: &str, oid: &str| {
        json!({"__typename": "HeadRefForcePushedEvent", "createdAt": at,
               "afterCommit": {"oid": oid}})
    };
    let events = vec![
        removal(
            "2026-10-04T00:48:52Z",
            "manual",
            "0394ac44cd909550325cf0095ef4e68e9ca2654e",
            [
                "3737efba9caf8cd45e48d92f15841b562df48a94",
                "51e3eb42c77a52a08604dfef29b234c39d23aa13",
            ],
        ),
        push("2026-10-04T00:50:06Z", PR_9438_HEADS[0]),
        push("2026-10-04T01:04:25Z", PR_9438_HEADS[1]),
        push("2026-10-04T01:40:30Z", PR_9438_HEADS[2]),
        removal(
            "2026-10-04T02:20:39Z",
            "manual",
            "cca4ee6c25a8b4fda6b97e6e9993994c34a69eb2",
            ["fe3da67476fba2c34fdc32eb3ffad39b30851eac", PR_9438_HEADS[2]],
        ),
        push("2026-10-04T02:29:36Z", PR_9438_HEADS[3]),
        push("2026-10-04T03:44:17Z", PR_9438_HEADS[4]),
        push("2026-10-04T04:04:26Z", PR_9438_HEADS[5]),
        removal(
            "2026-10-04T04:41:55Z",
            "manual",
            "a436b80422de2da55e96c5e05ec8d8077940eb8e",
            ["930553a61cc009f73fe851ae2d5ff03dff433a6d", PR_9438_HEADS[5]],
        ),
        push("2026-10-04T04:43:06Z", PR_9438_HEADS[6]),
    ];
    let pushed = events
        .iter()
        .position(|event| event.pointer("/afterCommit/oid").and_then(Value::as_str) == Some(head))
        .expect("head is one of #9438's pushes");
    json!({"data": {"repository": {"pullRequest": {
        "number": 9438, "state": "OPEN", "headRefOid": head, "isInMergeQueue": false,
        "mergeQueueEntry": null, "autoMergeRequest": null,
        "timelineItems": {"pageInfo": {"hasPreviousPage": false},
                          "nodes": events[..=pushed].to_vec()}}}}})
}

/// The reviewer comments #9438 carried, all posted through the shared
/// Shipyard App identity. The last one is the approval of the final head; a
/// marker naming each head is added to prove a bot marker never counts.
pub(crate) fn pr_9438_bot_comments() -> Vec<Value> {
    let mut comments = vec![
        json!({"login": "shipyard-local[bot]", "type": "Bot", "at": "2026-10-04T03:57:36Z",
               "body": "Review of df36a416 (fable-graph, design owner). Verdict: one must-fix, then approve."}),
        json!({"login": "shipyard-local[bot]", "type": "Bot", "at": "2026-10-04T04:49:15Z",
               "body": "Re-review of 3ac483be (fable-graph). Approve this exact head."}),
    ];
    for head in PR_9438_HEADS {
        comments.push(json!({"login": "shipyard-local[bot]", "type": "Bot",
                             "at": "2026-10-04T05:00:00Z", "body": format!("reviewed:{head}")}));
    }
    comments
}

fn required(reviewers: &[&str]) -> ApprovalPolicy {
    ApprovalPolicy {
        required: true,
        reviewer_logins: if reviewers.is_empty() {
            vec!["someone".to_owned()]
        } else {
            reviewers.iter().map(|login| (*login).to_owned()).collect()
        },
        any_reviewer_but_author: false,
        human_reviewer_logins: Vec::new(),
        signers: None,
        signer_identities: std::collections::BTreeMap::new(),
        stamp_sessions: None,
        rebase_carry: false,
        merge_carry: true,
        signer_source: super::SignerSource::Host,
        carry_excluded: None,
        dry_run: false,
        inspect_optional_review: false,
        source: super::guard::ApprovalSource::Comments,
        trusted_signals: Vec::new(),
    }
}

fn human(login: &str, at: &str, body: &str) -> Value {
    json!({"login": login, "type": "User", "at": at, "body": body})
}

fn review(login: &str, kind: &str, state: &str, commit: &str, at: &str) -> Value {
    json!({"login": login, "type": kind, "at": at, "state": state, "commit_id": commit})
}

pub(crate) fn empty_queue(head: &str) -> Value {
    json!({"data": {"repository": {"pullRequest": {"headRefOid": head,
        "timelineItems": {"nodes": []}}}}})
}

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

// ---------------------------------------------------------------------------
// #9438 replayed
// ---------------------------------------------------------------------------

/// Negative control: every head #9438 was rebased to stays disarmed, even
/// with a reviewer listed, because nothing a non-bot account wrote approved
/// any of them.
#[test]
fn replaying_9438_leaves_every_rebased_head_unapproved() {
    let policy = required(&["danielraffel"]);
    let comments = pr_9438_bot_comments();
    for head in PR_9438_HEADS {
        let gate = decide(&policy, head, &[], &comments, &pr_9438_queue(head));
        assert_eq!(
            gate,
            HeadGate::NotApproved {
                head: (*head).to_owned()
            },
            "{head}"
        );
    }
}

/// Positive control: the same sequence with a listed reviewer's marker for one
/// rebased head approves exactly that head.
#[test]
fn replaying_9438_with_a_marker_approves_exactly_the_marked_head() {
    let policy = required(&["danielraffel"]);
    let mut comments = pr_9438_bot_comments();
    comments.push(human(
        "danielraffel",
        "2026-10-04T04:45:00Z",
        &format!("Read it.\nreviewed:{}\n", PR_9438_HEADS[6]),
    ));
    let approved: Vec<&str> = PR_9438_HEADS
        .iter()
        .copied()
        .filter(|head| decide(&policy, head, &[], &comments, &pr_9438_queue(head)).allows())
        .collect();
    assert_eq!(approved, vec![PR_9438_HEADS[6]]);
}

// ---------------------------------------------------------------------------
// What counts as approval
// ---------------------------------------------------------------------------

#[test]
fn an_approving_review_on_the_head_counts() {
    let reviews = [review(
        "someone",
        "User",
        "APPROVED",
        HEAD,
        "2026-10-04T01:00:00Z",
    )];
    assert_eq!(
        find_approval(HEAD, &reviews, &[], &required(&[]), None),
        Some(Approval::Review {
            login: "someone".to_owned(),
            performed_via_github_app_id: None,
        })
    );
}

#[test]
fn an_approving_review_of_an_earlier_head_does_not_count() {
    let reviews = [review(
        "someone",
        "User",
        "APPROVED",
        OTHER,
        "2026-10-04T01:00:00Z",
    )];
    assert_eq!(
        find_approval(HEAD, &reviews, &[], &required(&[]), None),
        None
    );
}

#[test]
fn a_review_that_is_not_an_approval_does_not_count() {
    let reviews = [review(
        "someone",
        "User",
        "COMMENTED",
        HEAD,
        "2026-10-04T01:00:00Z",
    )];
    assert_eq!(
        find_approval(HEAD, &reviews, &[], &required(&["someone"]), None),
        None
    );
}

#[test]
fn an_approving_review_from_a_bot_does_not_count() {
    let reviews = [
        review(
            "shipyard-local[bot]",
            "Bot",
            "APPROVED",
            HEAD,
            "2026-10-04T01:00:00Z",
        ),
        review("helper", "Bot", "APPROVED", HEAD, "2026-10-04T01:00:00Z"),
    ];
    assert_eq!(
        find_approval(HEAD, &reviews, &[], &required(&[]), None),
        None
    );
}

#[test]
fn a_marker_from_a_listed_reviewer_counts() {
    let comments = [human(
        "reviewer",
        "2026-10-04T01:00:00Z",
        "reviewed:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    )];
    assert_eq!(
        find_approval(HEAD, &[], &comments, &required(&["Reviewer"]), None),
        Some(Approval::Marker {
            login: "reviewer".to_owned(),
            comment_id: None,
            performed_via_github_app_id: None,
        })
    );
}

#[test]
fn real_reviewer_comment_accepts_spaced_final_marker() {
    let body = r"## fable-graph review of 57802dbb66a6c963300cd0dd0177a9143ac4c63d: APPROVED

- Required checks on the exact head: `macos` success, `linux`, `windows`, `Enforce version & skill sync` all success.

reviewed: 57802dbb66a6c963300cd0dd0177a9143ac4c63d";
    assert!(find_approval(
        "57802dbb66a6c963300cd0dd0177a9143ac4c63d",
        &[],
        &[serde_json::json!({"login": "fable-graph", "type": "User", "at": "2026-10-11T12:00:00Z", "body": body})],
        &required(&["fable-graph"]),
        None,
    ).is_some());
}

#[test]
fn a_marker_counts_only_once_reviewers_are_listed() {
    let comments = [human(
        "reviewer",
        "2026-10-04T01:00:00Z",
        &format!("reviewed:{HEAD}"),
    )];
    assert_eq!(
        find_approval(HEAD, &[], &comments, &required(&[]), None),
        None
    );
    assert_eq!(
        find_approval(HEAD, &[], &comments, &required(&["someone-else"]), None),
        None
    );
}

#[test]
fn a_marker_from_a_listed_bot_does_not_count() {
    let comments = [json!({"login": "shipyard-local[bot]", "type": "Bot",
                           "at": "2026-10-04T01:00:00Z", "body": format!("reviewed:{HEAD}")})];
    assert_eq!(
        find_approval(
            HEAD,
            &[],
            &comments,
            &required(&["shipyard-local[bot]"]),
            None
        ),
        None
    );
}

#[test]
fn structured_current_head_verdicts_and_latest_hold_are_scoped() {
    let policy = required(&["shipyard-review[bot]"]);
    let comments = [
        json!({"login":"shipyard-review[bot]","type":"Bot","at":"2026-10-04T01:00:00Z","body":format!("verdict: APPROVE head:{HEAD}")}),
        json!({"login":"shipyard-review[bot]","type":"Bot","at":"2026-10-04T02:00:00Z","body":format!("verdict: HOLD head:{HEAD}")}),
    ];
    assert!(!decide(&policy, HEAD, &[], &comments, &empty_queue(HEAD)).allows());
    let prose = [human(
        "shipyard-review[bot]",
        "2026-10-04T03:00:00Z",
        "HOLD is mentioned in prose",
    )];
    assert_eq!(find_approval(HEAD, &[], &prose, &policy, None), None);
}

#[test]
fn review_app_and_self_review_rules_are_enforced() {
    let policy = required(&["shipyard-review[bot]"]);
    let review = json!({
        "login":"shipyard-review[bot]", "type":"Bot", "at":"2026-10-04T01:00:00Z",
        "state":"APPROVED", "commit_id":HEAD, "performed_via_github_app_id": 42
    });
    assert_eq!(
        find_approval(HEAD, &[review], &[], &policy, None),
        Some(Approval::Review {
            login: "shipyard-review[bot]".to_owned(),
            performed_via_github_app_id: Some(42)
        })
    );
    assert!(!decide_for_author(
        &policy, HEAD, &[json!({"login":"shipyard-review[bot]","type":"Bot","at":"2026-10-04T01:00:00Z","state":"APPROVED","commit_id":HEAD})], &[], &empty_queue(HEAD), false, Some("shipyard-review[bot]")
    ).allows());
}

#[test]
fn fleet_author_review_and_earlier_review_head_are_negative_controls() {
    let policy = required(&["shipyard-review[bot]"]);
    let fleet_review = json!({
        "login":"app/shipyard-local", "type":"Bot", "at":"2026-10-04T01:00:00Z",
        "state":"APPROVED", "commit_id":HEAD, "performed_via_github_app_id": 7
    });
    assert_eq!(
        find_approval(HEAD, &[fleet_review], &[], &policy, None),
        None
    );
    let old_review = json!({
        "login":"shipyard-review[bot]", "type":"Bot", "at":"2026-10-04T01:00:00Z",
        "state":"APPROVED", "commit_id":OTHER
    });
    assert_eq!(find_approval(HEAD, &[old_review], &[], &policy, None), None);
}

#[test]
fn ignored_verdicts_are_auditable_without_affecting_the_gate() {
    let policy = required(&["shipyard-review[bot]"]);
    let comments = [
        json!({"login":"shipyard-review[bot]", "at":"2026-10-04T01:00:00Z", "body":format!("verdict: HOLD head:{OTHER}")}),
        json!({"login":"shipyard-review[bot]", "at":"2026-10-04T02:00:00Z", "body":"The hold is only prose."}),
    ];
    let events =
        super::verdict_audit_events(HEAD, &[], &comments, &policy, Some("app/shipyard-local"));
    assert_eq!(events, vec!["stale_hold", "unstructured_hold_mention"]);
}

#[test]
fn short_markers_and_older_head_holds_never_gate() {
    let policy = required(&["shipyard-review[bot]"]);
    let short = [
        json!({"login":"shipyard-review[bot]","type":"Bot","at":"2026-10-04T01:00:00Z","body":"reviewed:aaaaaaa"}),
    ];
    assert!(!decide(&policy, HEAD, &[], &short, &empty_queue(HEAD)).allows());
    let older_hold = [
        json!({"login":"shipyard-review[bot]","type":"Bot","at":"2026-10-04T01:00:00Z","body":format!("verdict: HOLD head:{OTHER}")}),
    ];
    let approve = [
        json!({"login":"shipyard-review[bot]","type":"Bot","at":"2026-10-04T02:00:00Z","body":format!("reviewed: {HEAD}")}),
    ];
    assert!(!decide(&policy, HEAD, &[], &older_hold, &empty_queue(HEAD)).allows());
    assert!(decide(&policy, HEAD, &[], &approve, &empty_queue(HEAD)).allows());
}

fn reviewer_comment(at: &str, body: &str) -> Value {
    json!({"login": "shipyard-review[bot]", "type": "Bot", "at": at, "body": body})
}

#[test]
fn a_hold_on_another_head_does_not_block_an_approval_of_this_head() {
    let policy = required(&["shipyard-review[bot]"]);
    let approve = reviewer_comment(
        "2026-10-04T01:00:00Z",
        &format!("verdict: APPROVE head:{HEAD}"),
    );
    // The addendum's order: HOLD on head A, then APPROVE on head B.
    let hold_first = [
        reviewer_comment(
            "2026-10-04T00:30:00Z",
            &format!("verdict: HOLD head:{OTHER}"),
        ),
        approve.clone(),
    ];
    assert!(decide(&policy, HEAD, &[], &hold_first, &empty_queue(HEAD)).allows());
    // A HOLD on another head posted after the approval is still not a
    // verdict on this head.
    let hold_after = [
        approve,
        reviewer_comment(
            "2026-10-04T02:00:00Z",
            &format!("verdict: HOLD head:{OTHER}"),
        ),
    ];
    assert!(decide(&policy, HEAD, &[], &hold_after, &empty_queue(HEAD)).allows());
}

#[test]
fn only_the_last_non_empty_line_is_a_verdict() {
    let policy = required(&["shipyard-review[bot]"]);
    let decide_on = |comments: &[Value]| decide(&policy, HEAD, &[], comments, &empty_queue(HEAD));

    // An APPROVE line above trailing prose is not a verdict.
    let approve_then_prose = [reviewer_comment(
        "2026-10-04T01:00:00Z",
        &format!("verdict: APPROVE head:{HEAD}\nThanks, nice work."),
    )];
    assert!(!decide_on(&approve_then_prose).allows());

    // A quoted HOLD on the last line is not a verdict, so the earlier
    // APPROVE stands.
    let quoted_hold = [
        reviewer_comment(
            "2026-10-04T01:00:00Z",
            &format!("verdict: APPROVE head:{HEAD}"),
        ),
        reviewer_comment(
            "2026-10-04T02:00:00Z",
            &format!("Earlier I wrote:\n> verdict: HOLD head:{HEAD}"),
        ),
    ];
    assert!(decide_on(&quoted_hold).allows());

    // A HOLD above an APPROVE last line does not block.
    let hold_above_approve = [reviewer_comment(
        "2026-10-04T01:00:00Z",
        &format!("verdict: HOLD head:{HEAD}\n\nverdict: APPROVE head:{HEAD}\n"),
    )];
    assert!(decide_on(&hold_above_approve).allows());
}

#[test]
fn an_undated_hold_on_this_head_blocks_an_approval() {
    let policy = required(&["shipyard-review[bot]"]);
    let comments = [
        reviewer_comment(
            "2026-10-04T01:00:00Z",
            &format!("verdict: APPROVE head:{HEAD}"),
        ),
        json!({"login": "shipyard-review[bot]", "type": "Bot", "at": "not a time",
               "body": format!("verdict: HOLD head:{HEAD}")}),
    ];
    assert!(!decide(&policy, HEAD, &[], &comments, &empty_queue(HEAD)).allows());
}

#[test]
fn a_marker_must_name_this_head_on_its_own_line() {
    let policy = required(&["reviewer"]);
    for body in [
        format!("reviewed:{OTHER}"),
        "reviewed:aaaaaa".to_owned(),
        format!("not reviewed:{HEAD}"),
        format!("reviewed: {HEAD} looks fine"),
    ] {
        let comments = [human("reviewer", "2026-10-04T01:00:00Z", &body)];
        assert_eq!(
            find_approval(HEAD, &[], &comments, &policy, None),
            None,
            "{body}"
        );
    }
}

#[test]
fn a_repository_that_does_not_require_approval_arms_without_one() {
    assert_eq!(
        decide(
            &ApprovalPolicy::default(),
            HEAD,
            &[],
            &[],
            &empty_queue(HEAD)
        ),
        HeadGate::NotRequired
    );
}

// ---------------------------------------------------------------------------
// Ejections
// ---------------------------------------------------------------------------

const BASE: &str = "cccccccccccccccccccccccccccccccccccccccc";
const GROUP_1: &str = "1111111111111111111111111111111111111111";
const GROUP_2: &str = "2222222222222222222222222222222222222222";
const GROUP_3: &str = "3333333333333333333333333333333333333333";
const GROUP_4: &str = "4444444444444444444444444444444444444444";

/// A `RemovedFromMergeQueueEvent` in the shape GitHub returns it for a queue
/// that built a group: `beforeCommit` is the merge-group commit `group`, whose
/// second parent is the removed `head` (`tests/fixtures/github/README.md`).
fn group_removal(at: &str, reason: &str, group: &str, head: &str) -> Value {
    json!({"__typename": "RemovedFromMergeQueueEvent", "createdAt": at, "reason": reason,
           "beforeCommit": {"oid": group, "parents": {"nodes": [
               {"oid": BASE}, {"oid": head}]}}})
}

fn timeline(head: &str, nodes: Vec<Value>) -> Value {
    json!({"data": {"repository": {"pullRequest": {"headRefOid": head,
        "timelineItems": {"pageInfo": {"hasPreviousPage": false},
                          "nodes": Value::Array(nodes)}}}}})
}

/// `head` removed from two merge groups, plus a removal of another head's
/// group and a merge, none of which is `head`'s ejection.
fn ejected_twice(head: &str) -> Value {
    timeline(
        head,
        vec![
            group_removal("2026-10-04T01:00:00Z", "FAILED_CHECKS", GROUP_1, head),
            group_removal(
                "2026-10-04T02:00:00Z",
                "INVALID_MERGE_COMMIT",
                GROUP_2,
                head,
            ),
            group_removal("2026-10-04T03:00:00Z", "MANUAL", GROUP_3, OTHER),
            group_removal("2026-10-04T04:00:00Z", "MERGED", GROUP_4, head),
        ],
    )
}

#[test]
fn ejections_are_counted_per_head_with_their_cause_and_merges_excluded() {
    let ejections = head_ejections(&ejected_twice(HEAD), HEAD);
    assert_eq!(ejections.len(), 2);
    assert_eq!(ejections[0].reason, "FAILED_CHECKS");
    assert_eq!(
        ejections[0].cause,
        "checks failed, its own or a batch neighbour's"
    );
    assert_eq!(ejections[1].cause, "main moved under it");
    assert_eq!(head_ejections(&ejected_twice(HEAD), OTHER).len(), 1);
}

/// The merge-group commit itself is never the head, so a reader that matched
/// `beforeCommit.oid` against the head counted none of these.
#[test]
fn a_merge_group_removal_counts_against_the_head_that_is_its_parent() {
    let queue = timeline(
        HEAD,
        vec![group_removal(
            "2026-10-04T01:00:00Z",
            "failed_checks",
            GROUP_1,
            HEAD,
        )],
    );
    assert_eq!(head_ejections(&queue, HEAD).len(), 1);
    assert!(
        head_ejections(&queue, GROUP_1).len() == 1,
        "beforeCommit itself"
    );
    assert!(head_ejections(&queue, OTHER).is_empty());
}

#[test]
fn two_merge_group_failed_checks_removals_reach_the_cap() {
    let queue = timeline(
        HEAD,
        vec![
            group_removal("2026-10-04T01:00:00Z", "failed_checks", GROUP_1, HEAD),
            group_removal("2026-10-04T02:00:00Z", "failed_checks", GROUP_2, HEAD),
        ],
    );
    let old = [review(
        "someone",
        "User",
        "APPROVED",
        HEAD,
        "2026-10-04T00:30:00Z",
    )];
    assert!(matches!(
        decide(&required(&[]), HEAD, &old, &[], &queue),
        HeadGate::EjectionCap { ref ejections, .. } if ejections.len() == 2
    ));
}

/// Held and lifted twice on one head: the head is readmitted, because a hold
/// is not a failure. A manual removal with no hold on still counts.
#[test]
fn a_hold_that_dequeues_does_not_reach_the_cap() {
    let label = |kind: &str, at: &str| json!({"__typename": kind, "createdAt": at, "label": {"name": "shipyard:hold"}});
    let manual = |at: &str, group| group_removal(at, "manual", group, HEAD);
    let queue = |removals: Vec<Value>, labels: Vec<Value>| {
        let mut queue = timeline(HEAD, removals);
        queue["data"]["repository"]["pullRequest"]["holdLabels"] = json!({"nodes": labels});
        queue
    };
    let held = queue(
        vec![
            manual("2026-10-04T01:00:05Z", GROUP_1),
            manual("2026-10-04T02:00:05Z", GROUP_2),
        ],
        vec![
            label("LabeledEvent", "2026-10-04T01:00:00Z"),
            label("UnlabeledEvent", "2026-10-04T01:30:00Z"),
            label("LabeledEvent", "2026-10-04T02:00:00Z"),
        ],
    );
    assert!(head_ejections(&held, HEAD).is_empty());
    let lifted_first = queue(
        vec![manual("2026-10-04T01:40:00Z", GROUP_1)],
        vec![
            label("LabeledEvent", "2026-10-04T01:00:00Z"),
            label("UnlabeledEvent", "2026-10-04T01:30:00Z"),
        ],
    );
    assert_eq!(head_ejections(&lifted_first, HEAD).len(), 1);
    // A failed merge group counts whatever labels are on.
    let failed = queue(
        vec![group_removal(
            "2026-10-04T01:00:05Z",
            "failed_checks",
            GROUP_1,
            HEAD,
        )],
        vec![label("LabeledEvent", "2026-10-04T01:00:00Z")],
    );
    assert_eq!(head_ejections(&failed, HEAD).len(), 1);
}

/// `timelineItems` is the last 100 of the types it asks for: label events
/// among them would push out the removals the ejection cap counts.
#[test]
fn label_events_do_not_share_the_queue_events_window() {
    let query = crate::pr_queue_state::PR_QUEUE_STATE_QUERY;
    let (queue_events, labels) = query.split_once("holdLabels:").expect("own window");
    assert!(!queue_events.contains("LABELED_EVENT"), "{queue_events}");
    assert!(labels.contains("itemTypes:[LABELED_EVENT,UNLABELED_EVENT]"));
}

#[test]
fn a_removal_of_another_heads_merge_group_does_not_count() {
    // Two removals of OTHER's groups (an earlier head of the pull request):
    // every parent was read and none is HEAD.
    let queue = timeline(
        HEAD,
        vec![
            group_removal("2026-10-04T01:00:00Z", "failed_checks", GROUP_1, OTHER),
            group_removal("2026-10-04T02:00:00Z", "failed_checks", GROUP_2, OTHER),
        ],
    );
    assert!(head_ejections(&queue, HEAD).is_empty());
    let old = [review(
        "someone",
        "User",
        "APPROVED",
        HEAD,
        "2026-10-04T00:30:00Z",
    )];
    assert!(decide(&required(&[]), HEAD, &old, &[], &queue).allows());
}

/// A removal the response cannot attribute counts against the head (fail
/// closed): no `beforeCommit` (every `merge_conflict` removal, and some
/// `manual` ones), a `beforeCommit` without `parents`, a parent without an
/// oid, and a full `parents(first:3)` page that may have been cut.
#[test]
fn an_unattributable_removal_counts_against_the_head() {
    let unattributable = [
        json!(null),
        json!({"oid": GROUP_1}),
        json!({"oid": GROUP_1, "parents": null}),
        json!({"oid": GROUP_1, "parents": {"nodes": [{"oid": BASE}, {}]}}),
        json!({"oid": GROUP_1, "parents": {"nodes": []}}),
        // A single-parent commit, as a squash or rebase queue would build.
        json!({"oid": GROUP_1, "parents": {"nodes": [{"oid": BASE}]}}),
        json!({"oid": GROUP_1, "parents": {"nodes": [
            {"oid": BASE}, {"oid": OTHER}, {"oid": GROUP_2}]}}),
    ];
    for before in unattributable {
        let removal = |at: &str| {
            json!({"__typename": "RemovedFromMergeQueueEvent", "createdAt": at,
                   "reason": "merge_conflict", "beforeCommit": before.clone()})
        };
        let queue = timeline(
            HEAD,
            vec![
                removal("2026-10-04T01:00:00Z"),
                removal("2026-10-04T02:00:00Z"),
            ],
        );
        assert_eq!(head_ejections(&queue, HEAD).len(), 2, "{before}");
        let old = [review(
            "someone",
            "User",
            "APPROVED",
            HEAD,
            "2026-10-04T00:30:00Z",
        )];
        assert!(
            matches!(
                decide(&required(&[]), HEAD, &old, &[], &queue),
                HeadGate::EjectionCap { .. }
            ),
            "{before}"
        );
    }
}

fn conflict_removal(at: &str) -> Value {
    json!({"__typename": "RemovedFromMergeQueueEvent", "createdAt": at,
           "reason": "merge_conflict", "beforeCommit": null})
}

fn force_push(at: &str, head: &str) -> Value {
    json!({"__typename": "HeadRefForcePushedEvent", "createdAt": at,
           "afterCommit": {"oid": head}})
}

fn commit(head: &str, suite: Option<&str>) -> Value {
    let suites = suite.map_or_else(Vec::new, |at| vec![json!({"createdAt": at})]);
    json!({"__typename": "PullRequestCommit",
           "commit": {"oid": head, "checkSuites": {"nodes": suites}}})
}

/// An unattributable removal remains charged without authoritative push
/// evidence. Check-suite creation and commit timeline order are not push
/// evidence; a server-timestamped force-push of the current head is.
#[test]
fn an_unattributable_removal_requires_authoritative_push_evidence_to_clear() {
    let removals = || {
        vec![
            conflict_removal("2026-10-04T01:00:00Z"),
            conflict_removal("2026-10-04T02:00:00Z"),
        ]
    };
    let with = |extra: Vec<Value>| {
        let mut nodes = removals();
        nodes.extend(extra);
        timeline(HEAD, nodes)
    };
    let suite_after = with(vec![commit(HEAD, Some("2026-10-04T03:00:00Z"))]);
    let with_window = |queue: &Value, page_info: Value| {
        let mut queue = queue.clone();
        queue["data"]["repository"]["pullRequest"]["timelineItems"]["pageInfo"] = page_info;
        queue
    };
    for queue in [
        // A suite created after the removals can lag the push.
        suite_after.clone(),
        // Pushed before the removals, with a later suite on its commit.
        {
            let mut nodes = vec![force_push("2026-10-04T00:30:00Z", HEAD)];
            nodes.extend(removals());
            nodes.push(commit(HEAD, Some("2026-10-04T03:00:00Z")));
            timeline(HEAD, nodes)
        },
        with_window(&suite_after, json!({"hasPreviousPage": true})),
        with_window(&suite_after, json!({})),
        with_window(&suite_after, Value::Null),
        // A later head's arrival says nothing about this one.
        with(vec![commit(OTHER, Some("2026-10-04T03:00:00Z"))]),
    ] {
        assert_eq!(head_ejections(&queue, HEAD).len(), 2, "{queue}");
    }
    // A force-push away and back after the removals, to a head that was
    // already on the branch before them (a normal push, seen as a
    // PullRequestCommit), is the same head: both removals stay charged.
    let force_pushed_back = |earlier: &str| {
        let mut nodes = vec![commit(earlier, None)];
        nodes.extend(removals());
        nodes.push(force_push("2026-10-04T02:30:00Z", OTHER));
        nodes.push(force_push("2026-10-04T03:00:00Z", HEAD));
        timeline(HEAD, nodes)
    };
    assert_eq!(head_ejections(&force_pushed_back(HEAD), HEAD).len(), 2);
    // Control: when the earlier commit was another head, the later force-push
    // is the first arrival of HEAD and proves both removals predate it.
    assert!(head_ejections(&force_pushed_back(OTHER), HEAD).is_empty());
    // A server-timestamped force-push after the removals proves that both
    // removals predate the current head and must not cap it.
    let queue = with(vec![force_push("2026-10-04T03:00:00Z", HEAD)]);
    assert!(head_ejections(&queue, HEAD).is_empty());
    // A later commit timeline item is not authoritative push evidence, even
    // without a check suite, so both unattributable removals stay charged.
    assert_eq!(
        head_ejections(&with(vec![commit(HEAD, None)]), HEAD).len(),
        2
    );
    assert_eq!(
        head_ejections(
            &with(vec![json!({"__typename": "PullRequestCommit",
                         "commit": {"oid": HEAD, "checkSuites": null}})]),
            HEAD
        )
        .len(),
        2
    );
}

/// `queue` with an activity page for head ref `feature` attached, as the
/// steward's read attaches it.
fn with_activity(mut queue: Value, rows: Vec<Value>) -> Value {
    queue["data"]["repository"]["pullRequest"]["headRefName"] = json!("feature");
    queue["data"]["repository"]["pullRequest"]["isCrossRepository"] = json!(false);
    queue[crate::pr_queue_state::PUSH_ACTIVITY_KEY] =
        json!({"headRef": "feature", "crossRepository": false, "rows": Value::Array(rows)});
    queue
}

fn push_row(at: &str, after: &str) -> Value {
    json!({"activity_type": "push", "after": after, "before": "9999999999999999999999999999999999999999", "ref": "refs/heads/feature",
           "timestamp": at})
}

/// The mandated repair after two `merge_conflict` removals (merge main, push
/// normally) leaves only a `PullRequestCommit`; a repository activity row of
/// the head after the removals clears both from the ejection cap.
#[test]
fn a_normal_push_with_activity_evidence_clears_conflict_removals() {
    let queue = || {
        let mut nodes = vec![commit(OTHER, None)];
        nodes.extend([
            conflict_removal("2026-10-04T01:00:00Z"),
            conflict_removal("2026-10-04T02:00:00Z"),
            commit(HEAD, None),
        ]);
        timeline(HEAD, nodes)
    };
    let rows = |head_at: &str, after: &str| {
        vec![
            push_row(head_at, after),
            push_row("2026-10-04T00:30:00Z", OTHER),
        ]
    };
    assert!(
        head_ejections(
            &with_activity(queue(), rows("2026-10-04T03:00:00Z", HEAD)),
            HEAD
        )
        .is_empty()
    );
    // No activity, a fetch error, another head, a push before the removals,
    // a fork head: both stay charged.
    let mut error = queue();
    error[crate::pr_queue_state::PUSH_ACTIVITY_KEY] = json!({"error": "HTTP 502"});
    let mut fork = with_activity(queue(), rows("2026-10-04T03:00:00Z", HEAD));
    fork["data"]["repository"]["pullRequest"]["isCrossRepository"] = json!(true);
    for charged in [
        queue(),
        error,
        with_activity(queue(), rows("2026-10-04T03:00:00Z", OTHER)),
        with_activity(
            queue(),
            vec![
                push_row("2026-10-04T00:40:00Z", HEAD),
                push_row("2026-10-04T00:30:00Z", OTHER),
            ],
        ),
        fork,
    ] {
        assert_eq!(head_ejections(&charged, HEAD).len(), 2, "{charged}");
    }
}

/// A later force-push of the current head clears an unattributable removal
/// only when the timeline window is complete. In a truncated or unmeasured
/// window an earlier push of the same head can sit on an unread page, so the
/// visible later push does not prove the head arrived after the removal.
#[test]
fn a_later_force_push_clears_an_unattributable_removal_only_in_a_complete_window() {
    let nodes = vec![
        conflict_removal("2026-10-04T01:00:00Z"),
        conflict_removal("2026-10-04T02:00:00Z"),
        force_push("2026-10-04T02:30:00Z", OTHER),
        force_push("2026-10-04T03:00:00Z", HEAD),
    ];
    let complete = timeline(HEAD, nodes);
    assert!(head_ejections(&complete, HEAD).is_empty());
    for page_info in [
        json!({"hasPreviousPage": true}),
        json!({}),
        json!({"hasPreviousPage": null}),
        Value::Null,
    ] {
        let mut queue = complete.clone();
        queue["data"]["repository"]["pullRequest"]["timelineItems"]["pageInfo"] = page_info.clone();
        assert_eq!(head_ejections(&queue, HEAD).len(), 2, "{page_info}");
    }
    let mut no_page_info = complete;
    no_page_info["data"]["repository"]["pullRequest"]["timelineItems"]
        .as_object_mut()
        .unwrap()
        .remove("pageInfo");
    assert_eq!(head_ejections(&no_page_info, HEAD).len(), 2);
}

/// pulp#9653, captured live: a `merge_conflict` removal (no `beforeCommit`),
/// then head `99403d83` whose commit sorts before the removal. Without a
/// server-timestamped force-push in the captured window, the removal is charged.
#[test]
fn the_real_9653_capture_charges_a_conflict_removal_to_the_later_head() {
    let queue = real_capture("pr_real_9653_merge_conflict_backdated_push.json");
    assert_eq!(
        head_ejections(&queue, "99403d83614a0e535a3d2a5bac391e5ab326b639").len(),
        1
    );
}

#[test]
fn a_removal_without_a_reason_counts_against_the_head() {
    let mut removal = group_removal("2026-10-04T01:00:00Z", "failed_checks", GROUP_1, HEAD);
    removal.as_object_mut().expect("object").remove("reason");
    let ejections = head_ejections(&timeline(HEAD, vec![removal]), HEAD);
    assert_eq!(ejections.len(), 1);
    assert_eq!(ejections[0].reason, "unknown");
}

fn real_capture(name: &str) -> Value {
    let path = format!(
        "{}/tests/fixtures/github/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).expect("fixture")).expect("fixture JSON")
}

/// pulp#8678, captured live: head `f0fb2fb3` removed for `failed_checks` from
/// merge groups `2410ca49` and `b82856ec`, each with the head as its second
/// parent. That is the cap.
#[test]
fn the_real_8678_capture_reaches_the_cap_on_its_merge_group_removals() {
    let queue = real_capture("pr_real_8678_second_ejection_same_head.json");
    let head = "f0fb2fb38ef5c900efad7ea0630906f081db53a9";
    let ejections = head_ejections(&queue, head);
    let failed = ejections
        .iter()
        .filter(|ejection| ejection.reason.eq_ignore_ascii_case("failed_checks"))
        .count();
    assert_eq!(failed, 2);
    // Its earlier `manual` removal has `beforeCommit: null`: unattributable,
    // so it is charged to the head as well.
    assert_eq!(ejections.len(), 3);
    let old = [review(
        "someone",
        "User",
        "APPROVED",
        head,
        "2026-09-23T03:00:00Z",
    )];
    assert!(matches!(
        decide(&required(&[]), head, &old, &[], &queue),
        HeadGate::EjectionCap { .. }
    ));
}

/// pulp#8912, captured live: one removal, from merge group `3dba2caa` whose
/// second parent `f4b97cb8` is the removed head. The new head `c246e05b` is
/// not charged with it.
#[test]
fn the_real_8912_capture_charges_the_removed_head_not_the_next_one() {
    let queue = real_capture("pr_real_8912_backdated_fix_after_ejection.json");
    assert_eq!(
        head_ejections(&queue, "f4b97cb8e4458072e2ff10429c2361ec3b446b5e").len(),
        1
    );
    assert!(head_ejections(&queue, "c246e05b54069e800a8d1e5f8f4c9d5e841818d7").is_empty());
}

#[test]
fn ejection_causes_name_manual_and_unknown_reasons() {
    assert_eq!(ejection_cause("manual"), "removed by hand");
    assert_eq!(ejection_cause("merge_conflict"), "main moved under it");
    assert_eq!(ejection_cause("something_new"), "another reason");
}

#[test]
fn a_head_ejected_twice_needs_an_approval_newer_than_the_last_ejection() {
    assert_eq!(EJECTION_CAP, 2);
    let policy = required(&["reviewer"]);
    let old = [review(
        "someone",
        "User",
        "APPROVED",
        HEAD,
        "2026-10-04T01:30:00Z",
    )];
    let gate = decide(&policy, HEAD, &old, &[], &ejected_twice(HEAD));
    assert!(matches!(gate, HeadGate::EjectionCap { ref ejections, .. } if ejections.len() == 2));
    assert!(
        gate.explain().contains("FAILED_CHECKS"),
        "{}",
        gate.explain()
    );

    let fresh = [human(
        "reviewer",
        "2026-10-04T02:30:00Z",
        &format!("reviewed:{HEAD}"),
    )];
    assert!(decide(&policy, HEAD, &old, &fresh, &ejected_twice(HEAD)).allows());
}

#[test]
fn an_interruption_ejection_does_not_count_toward_the_cap() {
    let policy = required(&["someone"]);
    let old = [review(
        "someone",
        "User",
        "APPROVED",
        HEAD,
        "2026-10-04T01:30:00Z",
    )];
    // The second removal was classified an interruption: one counted
    // ejection remains, under the cap, so the earlier approval still holds.
    assert!(decide_excusing(&policy, HEAD, &old, &[], &ejected_twice(HEAD), true).allows());
    // Control: unexcused, the same facts hit the cap.
    assert!(matches!(
        decide_excusing(&policy, HEAD, &old, &[], &ejected_twice(HEAD), false),
        HeadGate::EjectionCap { .. }
    ));
}

#[test]
fn a_head_ejected_once_keeps_its_earlier_approval() {
    let queue = timeline(
        HEAD,
        vec![group_removal(
            "2026-10-04T02:00:00Z",
            "failed_checks",
            GROUP_1,
            HEAD,
        )],
    );
    let old = [review(
        "someone",
        "User",
        "APPROVED",
        HEAD,
        "2026-10-04T01:30:00Z",
    )];
    assert!(decide(&required(&[]), HEAD, &old, &[], &queue).allows());
}

// ---------------------------------------------------------------------------
// The policy
// ---------------------------------------------------------------------------

#[test]
fn the_policy_is_read_from_the_auto_merge_table() {
    let table: toml::Table = "[auto_merge]\narm_requires_head_approval = true\n\
         reviewer_logins = [\"DanielRaffel\"]\n"
        .parse()
        .expect("toml");
    assert_eq!(
        ApprovalPolicy::from_table(&table),
        ApprovalPolicy {
            required: true,
            reviewer_logins: vec!["danielraffel".to_owned()],
            any_reviewer_but_author: false,
            human_reviewer_logins: Vec::new(),
            signers: None,
            signer_identities: std::collections::BTreeMap::new(),
            stamp_sessions: None,
            rebase_carry: false,
            merge_carry: true,
            signer_source: super::SignerSource::Host,
            carry_excluded: None,
            dry_run: false,
            inspect_optional_review: false,
            source: super::guard::ApprovalSource::Comments,
            trusted_signals: Vec::new(),
        }
    );
    let empty: toml::Table = "[project]\nname = \"x\"\n".parse().expect("toml");
    assert_eq!(
        ApprovalPolicy::from_table(&empty),
        ApprovalPolicy::default()
    );
}

#[test]
fn policy_rejects_the_fleet_author_as_a_reviewer_identity() {
    let table = toml::toml! {
        auto_merge = {
            arm_requires_head_approval = true,
            reviewer_identities = ["shipyard-review[bot]", "shipyard-local[bot]"]
        }
    };
    let policy = ApprovalPolicy::from_table(&table);
    assert!(policy.validate().is_err());
}

#[test]
fn the_policy_comes_from_the_base_branch_and_a_missing_file_is_the_default() {
    let asked = std::cell::RefCell::new(String::new());
    let present = |args: &[String]| -> Result<String, String> {
        *asked.borrow_mut() = args.join(" ");
        Ok("[auto_merge]\narm_requires_head_approval = true\n".to_owned())
    };
    assert!(read_policy(&present, "o/r", "main").expect("read").required);
    assert!(
        asked
            .borrow()
            .contains("repos/o/r/contents/.shipyard/config.toml?ref=main"),
        "{}",
        asked.borrow()
    );
    let missing =
        |_: &[String]| -> Result<String, String> { Err("gh: Not Found (HTTP 404)".to_owned()) };
    assert_eq!(
        read_policy(&missing, "o/r", "main"),
        Ok(ApprovalPolicy::default())
    );
}

#[test]
fn an_unreadable_policy_is_an_error_not_the_default() {
    let failing =
        |_: &[String]| -> Result<String, String> { Err("HTTP 502: Bad Gateway".to_owned()) };
    assert!(read_policy(&failing, "o/r", "main").is_err());
    let garbled = |_: &[String]| -> Result<String, String> { Ok("[auto_merge\n".to_owned()) };
    assert!(read_policy(&garbled, "o/r", "main").is_err());
}

// ---------------------------------------------------------------------------
// Repositories that require review by default
// ---------------------------------------------------------------------------

pub(crate) fn by_default(repo: &str) -> ApprovalPolicy {
    ApprovalPolicy::without_config(repo, true)
}

/// [`by_default`] with `humans` listed in `human_reviewers`.
fn by_default_with_humans(repo: &str, humans: &[&str]) -> ApprovalPolicy {
    let mut policy = by_default(repo);
    policy.human_reviewer_logins = humans
        .iter()
        .map(|login| login.to_ascii_lowercase())
        .collect();
    policy
}

#[test]
fn managed_repositories_enable_merge_carry_and_config_can_disable_it() {
    assert!(by_default("Generous-Corp/vellum").merge_carry);
    assert!(by_default("example/repo").merge_carry);
    let table = "[auto_merge]\nmerge_carry = false\n"
        .parse()
        .expect("config");
    assert!(!ApprovalPolicy::from_table_for_repo(&table, "Generous-Corp/vellum", true).merge_carry);
}

/// A comment as GitHub reports the fleet App's: `CONTRIBUTOR`.
fn fleet(at: &str, body: &str) -> Value {
    json!({"login": "shipyard-local[bot]", "type": "Bot", "association": "CONTRIBUTOR",
           "at": at, "body": body})
}

fn person(login: &str, association: &str, body: &str) -> Value {
    json!({"login": login, "type": "User", "association": association,
           "at": "2026-10-12T01:00:00Z", "body": body})
}

fn allows(policy: &ApprovalPolicy, comments: &[Value], author: Option<&str>) -> bool {
    decide_for_author(
        policy,
        HEAD,
        &[],
        comments,
        &empty_queue(HEAD),
        false,
        author,
    )
    .allows()
}

#[test]
fn a_listed_repository_requires_review_only_on_a_host_that_turns_it_on() {
    for repo in super::REVIEW_REQUIRED_REPOS {
        let policy = by_default(repo);
        assert!(policy.required, "{repo}");
        assert!(policy.any_reviewer_but_author, "{repo}");
        assert!(policy.validate().is_ok(), "{repo}");
        assert_eq!(
            ApprovalPolicy::without_config(repo, false),
            ApprovalPolicy::default(),
            "a new binary alone changes nothing: {repo}"
        );
    }
    assert!(
        by_default("danielraffel/shipyard").required,
        "slugs are case-blind"
    );
    assert_eq!(by_default("someone/else"), ApprovalPolicy::default());
    let silent: toml::Table = "[auto_merge]\nqueue = true\n".parse().expect("toml");
    assert!(ApprovalPolicy::from_table_for_repo(&silent, "danielraffel/tartci", true).required);
    assert!(!ApprovalPolicy::from_table_for_repo(&silent, "danielraffel/tartci", false).required);
}

#[test]
fn the_handbook_requires_review_and_counts_the_fleet_app_verdict_on_its_own_pr() {
    let policy = by_default("danielraffel/fleet-handbook");
    assert!(policy.required);
    assert!(policy.any_reviewer_but_author);
    // The handbook's pull requests are opened by the fleet App, and so is its
    // reviewer's verdict: the App's APPROVE counts on an App-authored PR.
    let approve = [fleet(
        "2026-10-12T01:00:00Z",
        &format!("verdict: APPROVE head:{HEAD}"),
    )];
    assert!(allows(&policy, &approve, Some("shipyard-local[bot]")));
    // Only the exact slug is listed, case-blind.
    assert!(by_default("DanielRaffel/Fleet-Handbook").required);
    for near in [
        "danielraffel/fleet-handbook-staging",
        "someone/fleet-handbook",
        "danielraffel/fleet",
    ] {
        assert_eq!(by_default(near), ApprovalPolicy::default(), "{near}");
    }
}

#[test]
fn the_capacity_watchdog_requires_an_exact_head_approval_from_the_reviewer_pass() {
    // Its base sets no `.shipyard/config.toml`: only the list default gates it.
    let policy = by_default("danielraffel/cmux-capacity-watchdog");
    assert!(policy.required);
    assert!(policy.any_reviewer_but_author);
    assert!(policy.validate().is_ok());
    assert!(by_default("DanielRaffel/CMUX-Capacity-Watchdog").required);
    assert_eq!(
        by_default("danielraffel/cmux-capacity"),
        ApprovalPolicy::default()
    );
    let author = Some("shipyard-local[bot]");
    assert!(
        !allows(&policy, &[], author),
        "an unapproved head is refused"
    );
    let approve = [fleet(
        "2026-11-11T01:00:00Z",
        &format!(
            "Reviewed.\n\nreviewer: infra-review2\n\
             <!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-m3-20261111T010000Z-1 agent: infra-review2 -->\n\
             verdict: APPROVE head:{HEAD}\n"
        ),
    )];
    assert!(allows(&policy, &approve, author));
}

#[test]
fn fleet_ssh_requires_an_exact_head_approval_from_the_reviewer_pass() {
    // Its base sets no `.shipyard/config.toml`: only the list default gates it.
    let policy = by_default("danielraffel/fleet-ssh");
    assert!(policy.required);
    assert!(policy.any_reviewer_but_author);
    assert!(policy.validate().is_ok());
    assert!(by_default("DanielRaffel/Fleet-SSH").required);
    assert_eq!(by_default("danielraffel/fleet"), ApprovalPolicy::default());
    let author = Some("shipyard-local[bot]");
    assert!(
        !allows(&policy, &[], author),
        "an unapproved head is refused"
    );
    let approve = [fleet(
        "2026-11-11T01:00:00Z",
        &format!(
            "Reviewed.\n\nreviewer: infra-review2\n\
             <!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-m3-20261111T010000Z-1 agent: infra-review2 -->\n\
             verdict: APPROVE head:{HEAD}\n"
        ),
    )];
    assert!(allows(&policy, &approve, author));
}

#[test]
fn spectr_requires_an_exact_head_approval_from_the_reviewer_pass() {
    // Its base config sets no `arm_requires_head_approval`: only the list default gates it.
    let policy = by_default("danielraffel/spectr");
    assert!(policy.required);
    assert!(policy.any_reviewer_but_author);
    assert!(policy.validate().is_ok());
    assert!(by_default("DanielRaffel/Spectr").required);
    assert_eq!(by_default("danielraffel/spec"), ApprovalPolicy::default());
    let author = Some("shipyard-local[bot]");
    assert!(
        !allows(&policy, &[], author),
        "an unapproved head is refused"
    );
    let approve = [fleet(
        "2026-11-11T01:00:00Z",
        &format!(
            "Reviewed.\n\nreviewer: infra-review2\n\
             <!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-m3-20261111T010000Z-1 agent: infra-review2 -->\n\
             verdict: APPROVE head:{HEAD}\n"
        ),
    )];
    assert!(allows(&policy, &approve, author));
}

/// The handbook's base config once it drops `arm_requires_head_approval`
/// (it keeps `reviewer_signers` and `reviewer_stamp_sessions`): the list
/// default applies, and the base's own signer and session rules still bind
/// the fleet App's verdict, so an author lane's APPROVE on its own PR does not
/// count while the scheduled reviewer run's does.
#[test]
fn the_handbook_base_keeps_its_signer_and_session_rules_under_the_list_default() {
    const SILENT: &str = "[auto_merge]\n\
         reviewer_signers = [\"pulp-review\", \"infra-review2\"]\n\
         reviewer_stamp_sessions = [\"fleet-pass-reviewer-*\"]\n";
    let table: toml::Table = SILENT.parse().expect("toml");
    let mut policy =
        ApprovalPolicy::from_table_for_repo(&table, "danielraffel/fleet-handbook", true);
    assert!(policy.required);
    assert!(policy.any_reviewer_but_author);
    assert!(policy.validate().is_ok());
    let reviewer = fleet(
        "2026-11-09T01:00:00Z",
        &format!(
            "Reviewed.\n\nreviewer: infra-review2\n\
             <!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-m3-20261109T010000Z-1 agent: infra-review2 -->\n\
             verdict: APPROVE head:{HEAD}\n"
        ),
    );
    let author_lane = fleet(
        "2026-11-09T01:00:00Z",
        &format!(
            "Looks good.\n\nreviewer: infra-review2\n\
             <!-- session: Daniels-Mac-Studio-m3/01a18030-f638-7010-94b9-2198e940232f agent: author -->\n\
             verdict: APPROVE head:{HEAD}\n"
        ),
    );
    let unsigned = fleet(
        "2026-11-09T01:00:00Z",
        &format!(
            "<!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-m3-20261109T010000Z-1 -->\n\
             verdict: APPROVE head:{HEAD}\n"
        ),
    );
    let hold = fleet(
        "2026-11-09T02:00:00Z",
        &format!(
            "<!-- session: Daniels-Mac-Studio-m3/01a18030-f638-7010-94b9-2198e940232f -->\n\
             verdict: HOLD head:{HEAD}\n"
        ),
    );
    super::with_host_sessions(None, || {
        for source in [super::SignerSource::Host, super::SignerSource::Base] {
            policy.signer_source = source;
            assert!(
                gate_on(&policy, HEAD, std::slice::from_ref(&reviewer)).allows(),
                "{source:?}"
            );
            assert!(
                !gate_on(&policy, HEAD, std::slice::from_ref(&author_lane)).allows(),
                "{source:?}"
            );
            assert!(
                !gate_on(&policy, HEAD, std::slice::from_ref(&unsigned)).allows(),
                "{source:?}"
            );
            assert!(
                !gate_on(&policy, HEAD, &[reviewer.clone(), hold.clone()]).allows(),
                "{source:?}"
            );
        }
    });
    // A host that opted out does not apply the list: nothing is required, so
    // the steward's approved-heads-only merge path refuses rather than merging.
    assert!(
        !ApprovalPolicy::from_table_for_repo(&table, "danielraffel/fleet-handbook", false).required
    );
    // Setting the key, even to true, selects the strict rule: the fleet App's
    // verdict never counts there, which is why the handbook must drop it.
    let keyed: toml::Table = format!("{SILENT}arm_requires_head_approval = true\n")
        .parse()
        .expect("toml");
    let strict = ApprovalPolicy::from_table_for_repo(&keyed, "danielraffel/fleet-handbook", true);
    assert!(strict.required);
    assert!(!strict.any_reviewer_but_author);
    super::with_host_sessions(None, || {
        assert!(!gate_on(&strict, HEAD, std::slice::from_ref(&reviewer)).allows());
    });
}

#[test]
fn a_config_that_sets_the_key_decides_over_the_default() {
    let off: toml::Table = "[auto_merge]\narm_requires_head_approval = false\n"
        .parse()
        .expect("toml");
    let expected = ApprovalPolicy {
        merge_carry: true,
        ..ApprovalPolicy::default()
    };
    assert_eq!(
        ApprovalPolicy::from_table_for_repo(&off, "Generous-Corp/pulp", true),
        expected
    );
    let listed: toml::Table = "[auto_merge]\narm_requires_head_approval = true\n\
         reviewer_identities = [\"fable-graph\"]\n"
        .parse()
        .expect("toml");
    for host in [true, false] {
        let policy = ApprovalPolicy::from_table_for_repo(&listed, "Generous-Corp/pulp", host);
        assert!(
            policy.required,
            "the repository's own key needs no host switch"
        );
        assert!(!policy.any_reviewer_but_author);
        // The strict rule holds: the fleet App's marker does not count.
        let marker = [fleet("2026-10-12T01:00:00Z", &format!("reviewed: {HEAD}"))];
        assert!(!allows(&policy, &marker, None));
    }
}

/// The message `GitHubError::command_failed` builds for a failed `gh` call:
/// the arguments, which name the repository, path and ref, then the status,
/// then stderr.
fn command_failed(args: &str, stderr: &str) -> String {
    format!("gh {args} failed with status 1: {stderr}")
}

fn config_args(repo: &str, base: &str) -> String {
    format!(
        "api -H Accept: application/vnd.github.raw+json repos/{repo}/contents/.shipyard/config.toml?ref={base}"
    )
}

type StrictReader = dyn Fn(&[String]) -> Result<String, String>;

/// A `gh` stand-in for the strict read: the config answers `config`, the
/// branch reads back as `base`, and the `.shipyard` directory is absent.
fn strict_reader(config: impl Fn(&str) -> String) -> impl Fn(&[String]) -> Result<String, String> {
    move |argv: &[String]| {
        let joined = argv.join(" ");
        if joined.contains("contents/.shipyard/config.toml") {
            Err(config(&joined))
        } else if joined.contains("/branches/") {
            Ok("main\n".to_owned())
        } else if joined.contains("contents/.shipyard?ref=") {
            Err(command_failed(&joined, "gh: Not Found (HTTP 404)"))
        } else {
            Err(format!("unexpected: {joined}"))
        }
    }
}

/// A clean, confirmed 404 is positive evidence that the base has no config;
/// anything else is an unread config. The classification reads only the
/// stderr `gh` printed, never the arguments it was given.
#[test]
fn the_required_read_types_absence_apart_from_an_unreadable_config() {
    super::with_host_review_default(false, || {
        let absent = strict_reader(|args| command_failed(args, "gh: Not Found (HTTP 404)"));
        assert!(matches!(
            super::read_policy_required(&absent, "owner/repo", "main"),
            Err(super::PolicyReadError::Absent(_))
        ));
        let cases: [(&str, Box<StrictReader>); 3] = [
            (
                "a 502 on a repository and ref named 404",
                Box::new(strict_reader(|_| {
                    command_failed(
                        &config_args("owner/404-tools", "rel-404"),
                        "HTTP 502: Bad Gateway (https://api.github.com/repos/owner/404-tools)",
                    )
                })),
            ),
            (
                "a token-mint 404",
                Box::new(strict_reader(|args| {
                    command_failed(
                        args,
                        "ghapp: could not mint an installation token\ngh: Not Found (HTTP 404)",
                    )
                })),
            ),
            (
                "a 404 without gh's not-found line",
                Box::new(strict_reader(|args| {
                    command_failed(args, "HTTP 404: Not Found")
                })),
            ),
        ];
        for (shape, reader) in &cases {
            assert!(
                matches!(
                    super::read_policy_required(reader.as_ref(), "owner/404-tools", "main"),
                    Err(super::PolicyReadError::Unreadable(_))
                ),
                "{shape}"
            );
        }
        let garbled = |_: &[String]| -> Result<String, String> { Ok("not = [toml".to_owned()) };
        assert!(matches!(
            super::read_policy_required(&garbled, "owner/repo", "main"),
            Err(super::PolicyReadError::Unreadable(_))
        ));
    });
}

/// A clean 404 counts as absence only when a second, independent read agrees.
#[test]
fn absence_needs_a_confirming_read() {
    let not_found = |args: &str| command_failed(args, "gh: Not Found (HTTP 404)");
    super::with_host_review_default(false, || {
        let branch_unreadable = |argv: &[String]| -> Result<String, String> {
            let joined = argv.join(" ");
            if joined.contains("/branches/") {
                Err(command_failed(&joined, "HTTP 502: Bad Gateway"))
            } else {
                Err(not_found(&joined))
            }
        };
        let lists_config = |argv: &[String]| -> Result<String, String> {
            let joined = argv.join(" ");
            if joined.contains("/branches/") {
                Ok("main\n".to_owned())
            } else if joined.contains("contents/.shipyard?ref=") {
                Ok("config.toml\n".to_owned())
            } else {
                Err(not_found(&joined))
            }
        };
        let other_files = |argv: &[String]| -> Result<String, String> {
            let joined = argv.join(" ");
            if joined.contains("/branches/") {
                Ok("main\n".to_owned())
            } else if joined.contains("contents/.shipyard?ref=") {
                Ok("signers.toml\n".to_owned())
            } else {
                Err(not_found(&joined))
            }
        };
        for (shape, reader) in [
            ("branch unreadable", &branch_unreadable as super::RunGh<'_>),
            ("directory lists config.toml", &lists_config),
        ] {
            assert!(
                matches!(
                    super::read_policy_required(reader, "owner/repo", "main"),
                    Err(super::PolicyReadError::Unreadable(_))
                ),
                "{shape}"
            );
        }
        assert!(matches!(
            super::read_policy_required(&other_files, "owner/repo", "main"),
            Err(super::PolicyReadError::Absent(_))
        ));
    });
}

#[test]
fn the_http_status_is_read_from_stderr_only() {
    assert_eq!(
        super::gh_error_http_status(&command_failed(
            &config_args("owner/repo-404", "404"),
            "HTTP 502: Bad Gateway"
        )),
        Some(502)
    );
    assert_eq!(
        super::gh_error_http_status(&command_failed(
            &config_args("o/r", "main"),
            "gh: Not Found (HTTP 404)"
        )),
        Some(404)
    );
    assert_eq!(
        super::gh_error_http_status(&command_failed(&config_args("o/r404", "404"), "timeout")),
        None
    );
}

#[test]
fn a_missing_config_on_a_listed_repository_follows_the_host_switch() {
    let missing =
        |_: &[String]| -> Result<String, String> { Err("gh: Not Found (HTTP 404)".to_owned()) };
    super::with_host_review_default(true, || {
        assert_eq!(
            read_policy(&missing, "danielraffel/tartci", "main"),
            Ok(by_default("danielraffel/tartci"))
        );
        assert!(
            super::read_policy_required(&missing, "Generous-Corp/vellum", "main")
                .expect("a listed repository needs no file")
                .required
        );
    });
    super::with_host_review_default(false, || {
        assert_eq!(
            read_policy(&missing, "danielraffel/tartci", "main"),
            Ok(ApprovalPolicy::default())
        );
        assert!(super::read_policy_required(&missing, "Generous-Corp/vellum", "main").is_err());
    });
}

#[test]
fn a_config_that_does_not_parse_refuses_instead_of_loosening() {
    let garbled = |_: &[String]| -> Result<String, String> {
        Ok("[auto_merge\nreviewer_identities = [\"fable-graph\"]\n".to_owned())
    };
    super::with_host_review_default(true, || {
        assert!(read_policy(&garbled, "Generous-Corp/pulp", "main").is_err());
    });
}

#[test]
fn the_fleet_apps_verdict_counts_on_the_fleet_apps_pull_request() {
    let policy = by_default("danielraffel/Shipyard");
    let approve = [fleet(
        "2026-10-12T01:00:00Z",
        &format!("Delta review.\n\nverdict: APPROVE head:{HEAD}"),
    )];
    assert!(allows(&policy, &approve, Some("app/shipyard-local")));
    // No verdict, or one naming an older head, is refused and says what is needed.
    let gate = decide_for_author(
        &policy,
        HEAD,
        &[],
        &[],
        &empty_queue(HEAD),
        false,
        Some("app/shipyard-local"),
    );
    assert!(!gate.allows());
    assert!(
        gate.explain().contains(&format!(
            "`verdict: APPROVE head:{HEAD}` or `reviewed: {HEAD}`"
        )),
        "{}",
        gate.explain()
    );
    let older = [fleet("2026-10-12T01:00:00Z", &format!("reviewed: {OTHER}"))];
    assert!(!allows(&policy, &older, Some("app/shipyard-local")));
}

#[test]
fn a_drive_by_account_cannot_approve_on_a_public_repository() {
    let policy = by_default("danielraffel/tartci");
    for association in [
        "NONE",
        "CONTRIBUTOR",
        "FIRST_TIME_CONTRIBUTOR",
        "FIRST_TIMER",
    ] {
        let drive_by = [person(
            "some-random-github-user",
            association,
            &format!("verdict: APPROVE head:{HEAD}"),
        )];
        assert!(
            !allows(&policy, &drive_by, Some("shipyard-local[bot]")),
            "{association}"
        );
    }
    let unread = [json!({"login": "some-random-github-user", "type": "User",
                         "at": "2026-10-12T01:00:00Z", "body": format!("reviewed: {HEAD}")})];
    assert!(!allows(&policy, &unread, Some("shipyard-local[bot]")));
    let drive_by_review = [json!({"login": "some-random-github-user", "type": "User",
        "association": "NONE", "at": "2026-10-12T01:00:00Z", "state": "APPROVED",
        "commit_id": HEAD})];
    assert!(
        !decide_for_author(
            &policy,
            HEAD,
            &drive_by_review,
            &[],
            &empty_queue(HEAD),
            false,
            Some("shipyard-local[bot]")
        )
        .allows()
    );
    let listed = by_default_with_humans("danielraffel/tartci", &["fable-graph"]);
    for association in super::TRUSTED_ASSOCIATIONS {
        let trusted = [person(
            "fable-graph",
            association,
            &format!("reviewed: {HEAD}"),
        )];
        assert!(
            !allows(&policy, &trusted, Some("shipyard-local[bot]")),
            "an unlisted human does not approve: {association}"
        );
        assert!(
            allows(&listed, &trusted, Some("shipyard-local[bot]")),
            "{association}"
        );
    }
    // A drive-by HOLD does not block either.
    let comments = [
        fleet(
            "2026-10-12T01:00:00Z",
            &format!("verdict: APPROVE head:{HEAD}"),
        ),
        json!({"login": "some-random-github-user", "type": "User", "association": "NONE",
               "at": "2026-10-12T02:00:00Z", "body": format!("verdict: HOLD head:{HEAD}")}),
    ];
    assert!(allows(&policy, &comments, Some("shipyard-local[bot]")));
}

#[test]
fn a_distinguishable_author_cannot_approve_their_own_head() {
    let policy = by_default("Generous-Corp/pulp");
    let own = [person(
        "DanielRaffel",
        "OWNER",
        &format!("reviewed: {HEAD}"),
    )];
    assert!(!allows(&policy, &own, Some("danielraffel")));
    let other = [person(
        "fable-graph",
        "COLLABORATOR",
        &format!("reviewed: {HEAD}"),
    )];
    let listed = by_default_with_humans("Generous-Corp/pulp", &["fable-graph", "danielraffel"]);
    assert!(allows(&listed, &other, Some("danielraffel")));
    assert!(
        !allows(&listed, &own, Some("danielraffel")),
        "listing a human never lets them approve their own pull request"
    );
    let own_review = [
        json!({"login": "danielraffel", "type": "User", "association": "OWNER",
        "at": "2026-10-12T01:00:00Z", "state": "APPROVED", "commit_id": HEAD}),
    ];
    assert!(
        !decide_for_author(
            &policy,
            HEAD,
            &own_review,
            &[],
            &empty_queue(HEAD),
            false,
            Some("danielraffel")
        )
        .allows()
    );
}

/// pulp#10293: an APPROVED review by the owner's own account, posted a minute
/// before an agent armed the App's pull request. Only the fleet App's verdict,
/// or a human listed in `human_reviewers`, approves.
#[test]
fn a_human_review_approves_only_when_the_base_lists_that_human() {
    let review = |login: &str, state: &str| {
        json!({"login": login, "type": "User", "association": "OWNER",
               "at": "2026-10-14T17:50:05Z", "state": state, "commit_id": HEAD})
    };
    let gate = |policy: &ApprovalPolicy, reviews: &[Value], comments: &[Value]| {
        decide_for_author(
            policy,
            HEAD,
            reviews,
            comments,
            &empty_queue(HEAD),
            false,
            Some("shipyard-local"),
        )
    };
    let unlisted = by_default("Generous-Corp/pulp");
    let owner_review = [review("danielraffel", "APPROVED")];
    assert!(
        !gate(&unlisted, &owner_review, &[]).allows(),
        "an unlisted human's APPROVED review does not approve"
    );
    assert_eq!(
        super::verdict_audit_events(HEAD, &owner_review, &[], &unlisted, Some("shipyard-local")),
        vec!["excluded_human_approval:danielraffel".to_owned()],
        "the exclusion is reported"
    );
    let owner_marker = [person(
        "danielraffel",
        "OWNER",
        &format!("verdict: APPROVE head:{HEAD}"),
    )];
    assert!(!gate(&unlisted, &[], &owner_marker).allows());
    let listed = by_default_with_humans("Generous-Corp/pulp", &["DanielRaffel"]);
    assert!(
        gate(&listed, &owner_review, &[]).allows(),
        "a listed human approves"
    );
    assert!(gate(&listed, &[], &owner_marker).allows());
    assert!(super::verdict_audit_events(HEAD, &owner_review, &[], &listed, None).is_empty());
    let app = [fleet(
        "2026-10-14T17:00:00Z",
        &format!("verdict: APPROVE head:{HEAD}"),
    )];
    assert!(
        gate(&unlisted, &[], &app).allows(),
        "the fleet App approves"
    );
    // An unlisted human's HOLD still stops the landing: it cannot approve.
    let held = [review("danielraffel", "CHANGES_REQUESTED")];
    assert!(!gate(&unlisted, &held, &app).allows());
    // A repository that lists reviewer_identities decides by that list alone.
    let strict = required(&["danielraffel"]);
    assert!(gate(&strict, &owner_review, &[]).allows());
}

#[test]
fn human_reviewers_is_read_from_the_base_config() {
    let table: toml::Table = "[auto_merge]\nhuman_reviewers = [\"DanielRaffel\", \"app/x[bot]\"]\n"
        .parse()
        .expect("toml");
    assert_eq!(
        ApprovalPolicy::from_table(&table).human_reviewer_logins,
        vec!["danielraffel".to_owned(), "x".to_owned()]
    );
    assert!(
        ApprovalPolicy::without_config("Generous-Corp/pulp", true)
            .human_reviewer_logins
            .is_empty(),
        "empty by default"
    );
}

/// A REST comment fixture as the gate's records read it.
fn record_from(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/github/review_before_arm")
        .join(name);
    let rest: Value =
        serde_json::from_str(&std::fs::read_to_string(path).expect("fixture")).expect("json");
    json!({"id": rest["id"], "login": rest["user"]["login"], "type": rest["user"]["type"],
           "association": rest["author_association"], "at": rest["created_at"],
           "body": rest["body"]})
}

fn marker_head(record: &Value) -> String {
    super::marker_verdict(record["body"].as_str().expect("body"))
        .expect("a verdict")
        .1
}

fn gate_on(policy: &ApprovalPolicy, head: &str, comments: &[Value]) -> HeadGate {
    decide_for_author(
        policy,
        head,
        &[],
        comments,
        &empty_queue(head),
        false,
        Some("shipyard-local[bot]"),
    )
}

/// GitHub's GraphQL names the App `shipyard-local`, a login anyone can
/// register as a user; only the App itself is a Bot.
#[test]
fn a_user_account_named_like_the_app_never_counts() {
    let policy = by_default("Generous-Corp/pulp");
    for login in ["shipyard-local", "shipyard-local[bot]"] {
        for association in ["NONE", "OWNER"] {
            let spoof = json!({"login": login, "type": "User", "association": association,
                "at": "2026-10-12T01:00:00Z",
                "body": format!("reviewer: pulp-review\nverdict: APPROVE head:{HEAD}")});
            assert!(
                !gate_on(&policy, HEAD, &[spoof]).allows(),
                "{login} {association}"
            );
        }
    }
    let control = fleet(
        "2026-10-12T01:00:00Z",
        &format!("verdict: APPROVE head:{HEAD}"),
    );
    assert!(gate_on(&policy, HEAD, &[control]).allows());
}

/// pulp#10315: a bare APPROVE posted through ghapp from a session with no
/// identity armed the pull request.
#[test]
fn pulp_10315s_bare_unattributed_approve_never_counts() {
    let comment = record_from("pulp-10315-unattributed-approve.json");
    let head = marker_head(&comment);
    let policy = by_default("Generous-Corp/pulp");
    assert!(!gate_on(&policy, &head, std::slice::from_ref(&comment)).allows());
    assert_eq!(
        super::verdict_audit_events(&head, &[], &[comment], &policy, None),
        vec!["excluded_app_approval:its session stamp is unattributed".to_owned()]
    );
}

/// pulp#10320: an App APPROVE with no reviewer of record, on a head CI had
/// failed. On a host with a signers file it needs an allowed signer.
#[test]
fn pulp_10320s_unsigned_approve_needs_an_allowed_signer() {
    let comment = record_from("pulp-10320-unsigned-approve.json");
    let head = marker_head(&comment);
    let mut signed = by_default("Generous-Corp/pulp");
    signed.signers = Some(vec!["pulp-review".to_owned(), "infra-review2".to_owned()]);
    assert!(!gate_on(&signed, &head, std::slice::from_ref(&comment)).allows());
    assert_eq!(
        super::verdict_audit_events(&head, &[], std::slice::from_ref(&comment), &signed, None),
        vec!["excluded_app_approval:it has no `reviewer: <name>` line".to_owned()],
        "an unsigned APPROVE is refused for having no signer, not for its signer"
    );
    let body = comment["body"].as_str().expect("body");
    let (prose, verdict) = body.trim_end().rsplit_once('\n').expect("two parts");
    for (signer, counts) in [
        ("pulp-review", true),
        ("Infra-Review2", true),
        ("codex-g2h", false),
    ] {
        let mut signed_comment = comment.clone();
        signed_comment["body"] = json!(format!("{prose}\nreviewer: {signer}\n{verdict}"));
        assert_eq!(
            gate_on(&signed, &head, &[signed_comment]).allows(),
            counts,
            "{signer}"
        );
    }
    // A host with no signers file does not apply the rule.
    assert!(gate_on(&by_default("Generous-Corp/pulp"), &head, &[comment]).allows());
}

const LISTED_SESSION: &str = "session: pulp-review (team-lead team, agent pulp-review, host m3)";
/// The stamp `ghapp` adds on m3, whose hostname the short name `m3` maps to.
const M3_STAMP: &str = "<!-- session: Daniels-Mac-Studio-m3/01a1-genuine agent: pulp-review -->";
const M3_HOSTS: &[&str] = &["Daniels-Mac-Studio-m3", "Daniels-Mac-Studio-m3-4"];
const M5_HOSTS: &[&str] = &["Daniels-M5-Studio"];

/// The fleet App's APPROVE of `head` carrying `lines`, signed by the base.
fn app_approve(head: &str, lines: &[&str]) -> (ApprovalPolicy, Value) {
    let mut policy = by_default("Generous-Corp/pulp");
    policy.signers = Some(vec!["pulp-review".to_owned()]);
    let body = format!(
        "Read-only review.\n{}\nverdict: APPROVE head:{head}",
        lines.join("\n")
    );
    (policy, fleet("2026-10-18T23:33:31Z", &body))
}

/// pulp#10563 at 8a4e7dd4: a `Daniels-M5-Studio` session signed its APPROVE
/// `reviewer: pulp-review`. With a session allowlist on the host it needs a
/// listed `session:` line; the listed line passes.
#[test]
fn a_forged_signer_line_needs_a_listed_session_line() {
    let head = "a".repeat(40);
    let listed: &[&str] = &[LISTED_SESSION];
    let forged = app_approve(
        &head,
        &[
            "reviewer: pulp-review",
            "<!-- session: Daniels-M5-Studio//root/independent_repair_review agent: independent_repair_review -->",
        ],
    );
    let hosts: &[(&str, &[&str])] = &[("m3", M3_HOSTS), ("m5", M5_HOSTS)];
    super::with_host_session_hosts(hosts, || {
        super::with_host_sessions(Some(listed), || {
            assert!(!gate_on(&forged.0, &head, std::slice::from_ref(&forged.1)).allows());
            assert_eq!(
                super::verdict_audit_events(
                    &head,
                    &[],
                    std::slice::from_ref(&forged.1),
                    &forged.0,
                    None
                ),
                vec!["excluded_app_approval:it has no `session:` line".to_owned()]
            );
            let (policy, plain) = app_approve(
                &head,
                &[
                    "session: Daniels-M5-Studio/01a0ec3e-83bb-7c72-9086-8a4048dbe113",
                    "reviewer: pulp-review",
                ],
            );
            assert_eq!(
            super::verdict_audit_events(&head, &[], std::slice::from_ref(&plain), &policy, None),
            vec![
                "excluded_app_approval:its session line `session: Daniels-M5-Studio/01a0ec3e-83bb-7c72-9086-8a4048dbe113` is not on this host's allowlist"
                    .to_owned()
            ]
        );
            assert!(!gate_on(&policy, &head, &[plain]).allows());
            let (policy, mixed) = app_approve(
                &head,
                &[
                    LISTED_SESSION,
                    "session: Daniels-M5-Studio/x",
                    "reviewer: pulp-review",
                ],
            );
            assert!(
                !gate_on(&policy, &head, &[mixed]).allows(),
                "every session line must be listed"
            );
            let (policy, good) =
                app_approve(&head, &[LISTED_SESSION, "reviewer: pulp-review", M3_STAMP]);
            assert!(
                gate_on(&policy, &head, &[good]).allows(),
                "the listed line passes"
            );
            let (policy, unsigned) =
                app_approve(&head, &[LISTED_SESSION, "reviewer: codex-g2h", M3_STAMP]);
            assert!(
                !gate_on(&policy, &head, &[unsigned]).allows(),
                "a listed session does not replace the signer rule"
            );
        });
    });
    // No allowlist on the host: today's behaviour (with a warning).
    super::with_host_sessions(None, || {
        assert!(gate_on(&forged.0, &head, std::slice::from_ref(&forged.1)).allows());
    });
    // The repository-side rule never reads the host's list.
    let mut repository_side = forged.0.clone();
    repository_side.signer_source = super::SignerSource::Base;
    super::with_host_sessions(Some(&[]), || {
        assert!(gate_on(&repository_side, &head, std::slice::from_ref(&forged.1)).allows());
    });
}

const INFRA_SESSION: &str = "session: infra-review2 (team-lead team, agent infra-review2, host m3)";
const TARTCI_623_HEAD: &str = "a26e79ebb8d841f5f2dd6eb33d349f65ebdf0df3";
const TARTCI_623_STAMP: &str = "<!-- session: Daniels-M5-Studio/unattributed -->";

/// tartci#623's deciding APPROVE (comment 6321450475), exactly as posted: it
/// copied infra-review2's signer and session lines, and `ghapp` on the M5
/// Studio stamped it.
fn tartci_623() -> String {
    format!(
        "Exact-head re-review completed for `{TARTCI_623_HEAD}`.\n\n\
         The prior approval at `a5e2fe1eba87d197c7643c665167e4446d1aba2c` carries across the \
         merge-only current head; the protected `review-verdict` check confirms every commit \
         since is a merge of the base and every PR file remains unchanged. Required checks are \
         green: `lint`, `python-39-tests`, `python-floor`, and `review-verdict`. No blocker \
         found.\n\n\
         reviewer: infra-review2\n\
         {INFRA_SESSION}\n\
         {TARTCI_623_STAMP}\n\
         verdict: APPROVE head:{TARTCI_623_HEAD}"
    )
}

/// What the host-local rule says about the fleet App's APPROVE `body` of
/// tartci#623's head: `None` when it counts, else the refusal.
fn infra_refusal(body: &str) -> Option<String> {
    let mut policy = by_default("danielraffel/tartci");
    policy.signers = Some(vec!["infra-review2".to_owned()]);
    let comment = fleet("2026-10-21T16:47:39Z", body);
    if gate_on(&policy, TARTCI_623_HEAD, std::slice::from_ref(&comment)).allows() {
        return None;
    }
    let events = super::verdict_audit_events(
        TARTCI_623_HEAD,
        &[],
        std::slice::from_ref(&comment),
        &policy,
        None,
    );
    Some(events.join("; "))
}

/// Shipyard#881 review 6331485438: `<!--` + U+00A0 + `session:` passed
/// `ghapp`'s byte check and counted as an m3 stamp. Only the exact ASCII form
/// counts; any variant refuses the APPROVE, alone or beside a genuine stamp.
#[test]
fn only_the_exact_stamp_counts_and_a_variant_refuses() {
    let genuine = "<!-- session: Daniels-Mac-Studio-m3/08fb81d8-38a3-4b20-8bcc-c34ba2a66ffb -->";
    let hosts: &[(&str, &[&str])] = &[("m3", M3_HOSTS), ("m5", M5_HOSTS)];
    let body = tartci_623();
    super::with_host_session_hosts(hosts, || {
        super::with_host_sessions(Some(&[INFRA_SESSION]), || {
            assert_eq!(
                infra_refusal(&body.replace(TARTCI_623_STAMP, genuine)),
                None
            );
            for variant in [
                genuine.replace("<!-- ", "<!--\u{a0}"),
                genuine.replace("<!-- ", "<!--\u{2003}"),
                genuine.replace("<!-- ", "<!--  "),
                genuine.replace("<!-- ", "<!--"),
                genuine.replace("session: ", "session:\u{a0}"),
                genuine.replace("session:", "SESSION:"),
                genuine.replace("<!-- ", "<!--\t"),
            ] {
                assert_eq!(super::stamped_session(&variant), None, "{variant:?}");
                for with in [variant.clone(), format!("{genuine}\n{variant}")] {
                    let refusal = infra_refusal(&body.replace(TARTCI_623_STAMP, &with))
                        .expect("a variant refuses");
                    assert!(
                        refusal.contains("it carries a non-canonical session stamp"),
                        "{with:?}: {refusal}"
                    );
                }
            }
        });
    });
}

#[test]
fn a_copied_session_line_needs_a_stamp_from_its_host() {
    let attributed = "<!-- session: Daniels-M5-Studio/01a15711-0679-70e0-81d2-4eb92dd5e038 -->";
    let genuine = "<!-- session: Daniels-Mac-Studio-m3/08fb81d8-38a3-4b20-8bcc-c34ba2a66ffb -->";
    let hosts: &[(&str, &[&str])] = &[("m3", M3_HOSTS), ("m5", M5_HOSTS)];
    let body = tartci_623();
    super::with_host_session_hosts(hosts, || {
        super::with_host_sessions(Some(&[INFRA_SESSION]), || {
            for (body, why) in [
                (body.clone(), "its session stamp is unattributed"),
                (
                    body.replace(TARTCI_623_STAMP, attributed),
                    "its stamp host Daniels-M5-Studio is not host m3",
                ),
                (
                    body.replace(&format!("{TARTCI_623_STAMP}\n"), ""),
                    "it has no `ghapp` session stamp",
                ),
                (
                    body.replace(TARTCI_623_STAMP, &format!("{genuine}\n{attributed}")),
                    "it carries 2 `ghapp` session stamps",
                ),
                (
                    body.replace(TARTCI_623_STAMP, attributed)
                        .replace("host m3", "host m9"),
                    "is not on this host's allowlist",
                ),
            ] {
                let refusal = infra_refusal(&body).expect(why);
                assert!(refusal.contains(why), "{why}: {refusal}");
            }
            assert_eq!(
                infra_refusal(&body.replace(TARTCI_623_STAMP, genuine)),
                None
            );
            let other_case = genuine.replace("Daniels-Mac-Studio-m3", "daniels-mac-studio-m3-4");
            assert_eq!(
                infra_refusal(&body.replace(TARTCI_623_STAMP, &other_case)),
                None
            );
        });
    });
    let unhosted = "session: infra-review2 (team-lead team, agent infra-review2)";
    let only_m5: &[(&str, &[&str])] = &[("m5", M5_HOSTS)];
    let empty_m3: &[(&str, &[&str])] = &[("m3", &[])];
    for (line, hosts, why) in [
        (unhosted, hosts, "names no host"),
        (INFRA_SESSION, only_m5, "host m3 has no `session_hosts`"),
        (INFRA_SESSION, empty_m3, "is not host m3"),
    ] {
        let body = body
            .replace(TARTCI_623_STAMP, genuine)
            .replace(INFRA_SESSION, line);
        super::with_host_session_hosts(hosts, || {
            super::with_host_sessions(Some(&[line]), || {
                let refusal = infra_refusal(&body).expect(why);
                assert!(refusal.contains(why), "{why}: {refusal}");
            });
        });
    }
}

/// infra-review2's tartci#628 APPROVE (comment 6308128031) was posted
/// unstamped; it counts with the stamp its later posts through `ghapp api
/// -f body=` carry on m3 (tartci comment 6328633216).
#[test]
fn a_genuine_verdict_passes_once_ghapp_stamps_it() {
    let body = format!(
        "This re-posts my tartci#628 APPROVE at head 532f9756 in the signed format, with a \
         session line.\n\n{INFRA_SESSION}\nreviewer: infra-review2\n\
         verdict: APPROVE head:{TARTCI_623_HEAD}\n"
    );
    let stamped = body.replace(
        "verdict:",
        "<!-- session: Daniels-Mac-Studio-m3/08fb81d8-38a3-4b20-8bcc-c34ba2a66ffb -->\nverdict:",
    );
    super::with_host_session_hosts(&[("m3", M3_HOSTS)], || {
        super::with_host_sessions(Some(&[INFRA_SESSION]), || {
            let refusal = infra_refusal(&body).expect("unstamped, as it was posted");
            assert!(
                refusal.contains("it has no `ghapp` session stamp"),
                "{refusal}"
            );
            assert_eq!(infra_refusal(&stamped), None);
        });
    });
}

#[test]
fn the_session_host_map_fails_closed() {
    let temp = tempfile::tempdir().expect("temp");
    let path = temp.path().join(super::SIGNERS_FILE);
    assert!(super::session_hosts_at(&path).is_empty(), "no file: no map");
    let m3: super::SessionHosts = [("m3".to_owned(), vec!["daniels-mac-studio-m3".to_owned()])]
        .into_iter()
        .collect();
    for (contents, expected) in [
        (r#"{"sessions": []}"#, super::SessionHosts::new()),
        (r#"{"session_hosts": ["m3"]}"#, super::SessionHosts::new()),
        (
            r#"{"session_hosts": {"m3": "Daniels-Mac-Studio-m3"}}"#,
            super::SessionHosts::new(),
        ),
        (
            r#"{"session_hosts": {"m3": ["Daniels-Mac-Studio-m3", 7]}}"#,
            super::SessionHosts::new(),
        ),
        ("{not json", super::SessionHosts::new()),
        (
            r#"{"session_hosts": {" M3 ": [" Daniels-Mac-Studio-m3 ", ""]}}"#,
            m3.clone(),
        ),
    ] {
        std::fs::write(&path, contents).expect("write");
        assert_eq!(super::session_hosts_at(&path), expected, "{contents}");
    }
}

#[test]
fn the_session_allowlist_is_off_without_one_and_fails_closed() {
    let temp = tempfile::tempdir().expect("temp");
    let path = temp.path().join(super::SIGNERS_FILE);
    assert_eq!(super::sessions_at(&path), None, "no file: off");
    let listed = vec![LISTED_SESSION["session: ".len()..].to_owned()];
    for (contents, expected) in [
        (r#"{"default": ["pulp-review"]}"#.to_owned(), None),
        (r#"{"sessions": []}"#.to_owned(), Some(Vec::new())),
        (
            format!(r#"{{"sessions": "{LISTED_SESSION}"}}"#),
            Some(Vec::new()),
        ),
        (
            format!(r#"{{"sessions": ["{LISTED_SESSION}", 7]}}"#),
            Some(Vec::new()),
        ),
        ("{not json".to_owned(), Some(Vec::new())),
        (r#"["pulp-review"]"#.to_owned(), Some(Vec::new())),
        (
            format!(r#"{{"sessions": ["  {LISTED_SESSION}  "]}}"#),
            Some(listed.clone()),
        ),
        (
            format!(
                r#"{{"sessions": ["{}"]}}"#,
                &LISTED_SESSION["session: ".len()..]
            ),
            Some(listed.clone()),
        ),
    ] {
        std::fs::write(&path, &contents).expect("write");
        assert_eq!(super::sessions_at(&path), expected, "{contents}");
    }
}

#[test]
fn a_missing_signers_file_is_off_and_an_unreadable_one_admits_nobody() {
    let temp = tempfile::tempdir().expect("temp");
    let path = temp.path().join(super::SIGNERS_FILE);
    assert_eq!(super::signers_at(&path, "Generous-Corp/pulp"), None);
    std::fs::write(&path, "{not json").expect("write");
    assert_eq!(
        super::signers_at(&path, "Generous-Corp/pulp"),
        Some(Vec::new())
    );
    std::fs::write(&path, r#"{"default": ["pulp-review"]}"#).expect("write");
    assert_eq!(
        super::signers_at(&path, "Generous-Corp/pulp"),
        Some(vec!["pulp-review".to_owned()])
    );
}

#[test]
fn the_base_config_can_name_its_own_signers() {
    let table: toml::Table = "[auto_merge]\nreviewer_signers = [\"Pulp-Review\"]\n"
        .parse()
        .expect("toml");
    assert_eq!(
        ApprovalPolicy::from_table(&table).signers,
        Some(vec!["pulp-review".to_owned()])
    );
    let silent: toml::Table = "[auto_merge]\nqueue = true\n".parse().expect("toml");
    assert_eq!(ApprovalPolicy::from_table(&silent).signers, None);
}

/// The base's list wins over this host's file: a signer only the host lists
/// does not count when the base names its own.
#[test]
fn the_base_signer_list_beats_a_permissive_host_file() {
    let read = |config: &'static str| {
        let answer = move |_: &[String]| -> Result<String, String> { Ok(config.to_owned()) };
        super::with_host_signers(&["pulp-review", "codex-g2h"], || {
            read_policy(&answer, "Generous-Corp/pulp", "main").expect("read")
        })
    };
    // Control: with no list on the base, the host file is what is read.
    assert_eq!(
        read("[auto_merge]\nqueue = true\n").signers,
        Some(vec!["pulp-review".to_owned(), "codex-g2h".to_owned()])
    );
    let policy = read("[auto_merge]\nreviewer_signers = [\"pulp-review\"]\n");
    assert_eq!(policy.signers, Some(vec!["pulp-review".to_owned()]));
    let comment = record_from("pulp-10320-unsigned-approve.json");
    let head = marker_head(&comment);
    let body = comment["body"].as_str().expect("body");
    let (prose, verdict) = body.trim_end().rsplit_once('\n').expect("two parts");
    let mut host_only = comment.clone();
    host_only["body"] = json!(format!("{prose}\nreviewer: codex-g2h\n{verdict}"));
    let mut base_policy = by_default("Generous-Corp/pulp");
    base_policy.signers = policy.signers;
    assert!(!gate_on(&base_policy, &head, &[host_only]).allows());
}

/// A `reviewer_signers` that is not a list of names is an error, never a
/// silent fall back to the host's file.
#[test]
fn a_signer_list_that_is_not_a_list_of_names_is_an_error() {
    for config in [
        "[auto_merge]\nreviewer_signers = \"pulp-review\"\n",
        "[auto_merge]\nreviewer_signers = [\"pulp-review\", 7]\n",
        "[auto_merge]\nreviewer_signers = { default = [\"pulp-review\"] }\n",
    ] {
        let answer = move |_: &[String]| -> Result<String, String> { Ok(config.to_owned()) };
        let error = super::with_host_signers(&["pulp-review"], || {
            read_policy(&answer, "Generous-Corp/pulp", "main")
        })
        .expect_err(config);
        assert!(
            error.contains("must be a list of reviewer names"),
            "{error}"
        );
    }
    let empty: toml::Table = "[auto_merge]\nreviewer_signers = []\n"
        .parse()
        .expect("toml");
    assert_eq!(super::signers_shape(&empty), Ok(()));
}

#[test]
fn the_signers_file_names_a_list_per_repository() {
    let data = json!({"default": ["pulp-review", "Infra-Review2"],
                      "repos": {"danielraffel/tartci": ["tartci-review"]}});
    assert_eq!(
        super::signers_from(&data, "Generous-Corp/pulp"),
        vec!["pulp-review", "infra-review2"]
    );
    assert_eq!(
        super::signers_from(&data, "DanielRaffel/Tartci"),
        vec!["tartci-review"]
    );
    assert!(super::signers_from(&json!({"default": "x"}), "o/r").is_empty());
}

#[test]
fn a_hold_after_the_approve_refuses_by_default() {
    let policy = by_default("danielraffel/tartci");
    let comments = [
        fleet(
            "2026-10-12T01:00:00Z",
            &format!("verdict: APPROVE head:{HEAD}"),
        ),
        fleet(
            "2026-10-12T02:00:00Z",
            &format!("verdict: HOLD head:{HEAD}"),
        ),
    ];
    assert!(!allows(&policy, &comments, None));
    // The same pair the other way round refuses too: a HOLD is final for its
    // head, so a later APPROVE of the same head does not outrank it.
    let reversed = [
        fleet(
            "2026-10-12T01:00:00Z",
            &format!("verdict: HOLD head:{HEAD}"),
        ),
        fleet(
            "2026-10-12T02:00:00Z",
            &format!("verdict: APPROVE head:{HEAD}"),
        ),
    ];
    assert!(!allows(&policy, &reversed, None));
}

// ---------------------------------------------------------------------------
// A HOLD makes its head un-approvable (pulp#11117 / pulp#11311, 2026-10-31)
// ---------------------------------------------------------------------------

/// The incident's signers: the standing reviewer and a second allowlisted one.
fn pulp_signed() -> ApprovalPolicy {
    let mut policy = by_default("Generous-Corp/pulp");
    policy.signers = Some(vec!["pulp-review".to_owned(), "infra-review2".to_owned()]);
    policy
}

/// A signed fleet-App verdict comment with an id, from `session`.
fn signed_verdict(
    id: u64,
    at: &str,
    signer: &str,
    session: &str,
    verdict: &str,
    head: &str,
) -> Value {
    let mut comment = fleet(
        at,
        &format!(
            "Review.\nreviewer: {signer}\n<!-- session: Daniels-Mac-Studio-m3/{session} -->\n\
             verdict: {verdict} head:{head}"
        ),
    );
    comment["id"] = json!(id);
    comment
}

/// pulp#11117: the interactive `pulp-review` session HOLDs a head; 40 minutes
/// later a scheduled reviewer session signed `pulp-review` APPROVEs the same
/// unchanged head without addressing the HOLD. The head stays held.
#[test]
fn a_hold_then_a_later_approve_of_the_same_head_is_not_approved() {
    let policy = pulp_signed();
    let comments = [
        signed_verdict(
            1,
            "2026-10-31T14:40:00Z",
            "pulp-review",
            "737146e7-interactive",
            "HOLD",
            HEAD,
        ),
        signed_verdict(
            2,
            "2026-10-31T15:21:00Z",
            "pulp-review",
            "fleet-pass-reviewer-1",
            "APPROVE",
            HEAD,
        ),
    ];
    super::with_host_sessions(None, || {
        // Control: the APPROVE alone counts, so the refusal below is the HOLD's.
        assert!(allows(&policy, &comments[1..], None));
        assert!(!allows(&policy, &comments, None));
        assert_eq!(
            super::verdict_audit_events(HEAD, &[], &comments, &policy, None),
            vec![
                "excluded_approval:head held by pulp-review at comment 1".to_owned(),
                "head_held:held by pulp-review at comment 1".to_owned()
            ]
        );
    });
}

#[test]
fn an_approve_then_a_later_hold_of_the_same_head_is_not_approved() {
    let policy = pulp_signed();
    let comments = [
        signed_verdict(
            1,
            "2026-10-31T14:00:00Z",
            "pulp-review",
            "a",
            "APPROVE",
            HEAD,
        ),
        signed_verdict(2, "2026-10-31T15:00:00Z", "pulp-review", "a", "HOLD", HEAD),
    ];
    super::with_host_sessions(None, || assert!(!allows(&policy, &comments, None)));
}

#[test]
fn a_hold_on_an_old_head_does_not_block_an_approve_of_the_new_head() {
    let policy = pulp_signed();
    let comments = [
        signed_verdict(1, "2026-10-31T14:00:00Z", "pulp-review", "a", "HOLD", OTHER),
        signed_verdict(
            2,
            "2026-10-31T15:00:00Z",
            "pulp-review",
            "b",
            "APPROVE",
            HEAD,
        ),
    ];
    super::with_host_sessions(None, || {
        assert!(allows(&policy, &comments, None));
        assert!(
            !super::verdict_audit_events(HEAD, &[], &comments, &policy, None)
                .iter()
                .any(|event| event.starts_with("excluded_approval:"))
        );
    });
}

#[test]
fn a_hold_from_a_login_that_does_not_count_is_ignored() {
    let policy = pulp_signed();
    let mut drive_by = person("drive-by", "NONE", &format!("verdict: HOLD head:{HEAD}"));
    drive_by["at"] = json!("2026-10-31T14:00:00Z");
    let comments = [
        drive_by,
        signed_verdict(
            2,
            "2026-10-31T15:00:00Z",
            "pulp-review",
            "b",
            "APPROVE",
            HEAD,
        ),
    ];
    super::with_host_sessions(None, || {
        assert!(allows(&policy, &comments, None));
        assert!(super::verdict_audit_events(HEAD, &[], &comments, &policy, None).is_empty());
    });
}

#[test]
fn one_signers_hold_is_not_outranked_by_another_signers_later_approve() {
    let policy = pulp_signed();
    let comments = [
        signed_verdict(
            7,
            "2026-10-31T14:00:00Z",
            "infra-review2",
            "a",
            "HOLD",
            HEAD,
        ),
        signed_verdict(
            8,
            "2026-10-31T15:00:00Z",
            "pulp-review",
            "b",
            "APPROVE",
            HEAD,
        ),
    ];
    super::with_host_sessions(None, || {
        assert!(!allows(&policy, &comments, None));
        assert_eq!(
            super::verdict_audit_events(HEAD, &[], &comments, &policy, None),
            vec![
                "excluded_approval:head held by infra-review2 at comment 7".to_owned(),
                "head_held:held by infra-review2 at comment 7".to_owned()
            ]
        );
    });
}

#[test]
fn a_changes_requested_review_is_not_outranked_by_a_later_approved_review() {
    let policy = required(&["shipyard-review[bot]"]);
    let mut hold = review(
        "shipyard-review[bot]",
        "Bot",
        "CHANGES_REQUESTED",
        HEAD,
        "2026-10-31T14:00:00Z",
    );
    hold["id"] = json!(55);
    let approve = review(
        "shipyard-review[bot]",
        "Bot",
        "APPROVED",
        HEAD,
        "2026-10-31T15:00:00Z",
    );
    let reviews = [hold, approve.clone()];
    assert!(decide(&policy, HEAD, &[approve], &[], &empty_queue(HEAD)).allows());
    assert!(!decide(&policy, HEAD, &reviews, &[], &empty_queue(HEAD)).allows());
    assert_eq!(
        super::verdict_audit_events(HEAD, &reviews, &[], &policy, None),
        vec![
            "excluded_approval:head held by shipyard-review[bot] at review 55".to_owned(),
            "head_held:held by shipyard-review[bot] at review 55".to_owned()
        ]
    );
}

/// A held head's later APPROVE does not carry to a merge-only update either:
/// the carry is refused before anything is read from GitHub.
#[test]
fn an_approval_of_a_held_head_does_not_carry() {
    let policy = pulp_signed();
    let comments = [
        signed_verdict(1, "2026-10-31T14:00:00Z", "pulp-review", "a", "HOLD", OTHER),
        signed_verdict(
            2,
            "2026-10-31T15:00:00Z",
            "pulp-review",
            "b",
            "APPROVE",
            OTHER,
        ),
    ];
    let input = super::CarryInput {
        repo: "Generous-Corp/pulp",
        pr: 11117,
        head: HEAD,
        reviews: &[],
        comments: &comments,
        policy: &policy,
        author: None,
    };
    let gh = |args: &[String]| -> Result<String, String> {
        panic!("a held head must not reach a carry read: {args:?}")
    };
    let gate = HeadGate::NotApproved {
        head: HEAD.to_owned(),
    };
    super::with_host_sessions(None, || {
        assert_eq!(super::with_carry(&gh, &input, gate.clone()), gate);
    });
}

#[test]
fn the_arm_path_reads_the_author_before_judging() {
    let calls = std::cell::RefCell::new(Vec::<String>::new());
    let gh = |args: &[String]| -> Result<String, String> {
        let joined = args.join(" ");
        calls.borrow_mut().push(joined.clone());
        if joined.contains("contents/.shipyard/config.toml") {
            Err("gh: Not Found (HTTP 404)".to_owned())
        } else if joined.contains("BASE_REF_CHANGED_EVENT") {
            Ok(super::base_change::NO_BASE_CHANGES.to_owned())
        } else if joined.contains("/reviews") {
            Ok(String::new())
        } else if joined.contains("/comments") {
            Ok(json!({"id": 1, "login": "danielraffel", "type": "User",
                      "association": "OWNER", "at": "2026-10-12T01:00:00Z",
                      "body": format!("reviewed: {HEAD}")})
            .to_string())
        } else if joined.contains("repos/Generous-Corp/pulp/pulls/7 --jq .user.login") {
            Ok("danielraffel\n".to_owned())
        } else if joined.contains("repos/Generous-Corp/pulp/pulls/7 ") {
            Ok("main\n".to_owned())
        } else {
            Err(format!("unexpected gh call: {joined}"))
        }
    };
    let gate = super::with_host_review_default(true, || {
        super::evaluate(
            &gh,
            "Generous-Corp/pulp",
            7,
            HEAD,
            "main",
            &empty_queue(HEAD),
        )
    })
    .expect("readable");
    assert!(
        !gate.allows(),
        "the author's own marker must not count: {gate:?}"
    );
    assert!(
        calls
            .borrow()
            .iter()
            .any(|call| call.contains("repos/Generous-Corp/pulp/pulls/7 --jq .user.login")),
        "{:?}",
        calls.borrow()
    );
}

// ---------------------------------------------------------------------------
// Merge-only updates carry an approval: real crafted git histories (the cases
// of the reviewer's carry_probe), answered the way GitHub's compare does.
// ---------------------------------------------------------------------------

/// A scratch git repository with a pull request that adds a guard line (and
/// optionally changes a binary), its approved head, and a base commit since.
/// Past this size the fake GitHub, like GitHub, omits a text file's patch.
const LARGE_TEXT: u64 = 100_000;

pub(crate) struct History {
    dir: tempfile::TempDir,
    /// Where the carry's git mirror lives; it fetches from `dir`.
    mirrors: tempfile::TempDir,
    pub(crate) approved: String,
    blobs_unreadable: bool,
    /// The base requires `macos`, and it concluded `skipped` on every head.
    skipped_required: bool,
    /// The base's `.shipyard/config.toml`; `None` answers 404. With one, the
    /// fleet App's approval is signed `reviewer: pulp-review`.
    config: Option<&'static str>,
    /// Lines written above the fleet App's APPROVE.
    verdict_note: &'static str,
    /// Lines written between the review base and the verdict line.
    verdict_extra: String,
}

impl History {
    pub(crate) fn new(binary: bool) -> Self {
        Self::with(binary, false)
    }

    /// A history whose pull request also adds a one-line JSON text file
    /// larger than GitHub shows a patch for, when `large_text`.
    fn with(binary: bool, large_text: bool) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let history = Self {
            dir,
            mirrors: tempfile::tempdir().expect("tempdir"),
            approved: String::new(),
            blobs_unreadable: false,
            skipped_required: false,
            config: None,
            verdict_note: "",
            verdict_extra: String::new(),
        };
        history.git(&["init", "-q", "-b", "main"]);
        history.git(&["config", "user.email", "r@r"]);
        history.git(&["config", "user.name", "r"]);
        // Windows runners set core.autocrlf: a checkout would turn the LF
        // lines these tests edit by text into CRLF.
        history.git(&["config", "core.autocrlf", "false"]);
        history.serve_commits();
        let lines: String = (1..=60)
            .map(|n| ["line ", &n.to_string(), "\n"].concat())
            .collect();
        history.write("guard.c", lines.as_bytes());
        if binary {
            history.write("x.bin", b"\x00\x01base-binary");
        }
        history.git(&["add", "-A"]);
        history.git(&["commit", "-qm", "base0"]);
        history.git(&["checkout", "-qb", "pr"]);
        let mut lines: Vec<String> = history.read("guard.c").lines().map(str::to_owned).collect();
        lines.insert(9, "  if (!authorized) return;".to_owned());
        history.write("guard.c", (lines.join("\n") + "\n").as_bytes());
        if binary {
            history.write("x.bin", b"\x00\x01pr-binary-v1");
        }
        if large_text {
            let rows = vec![r#"{"k": "v"}"#; 40_000].join(",");
            history.write(
                "fixture.json",
                format!(r#"{{"rows": [{rows}]}}"#).as_bytes(),
            );
            history.git(&["add", "fixture.json"]);
        }
        history.git(&["commit", "-qam", "pr: add guard"]);
        let approved = history.git(&["rev-parse", "HEAD"]);
        history.mark_review_base();
        history.git(&["checkout", "-q", "main"]);
        history.write("other.txt", b"unrelated\n");
        history.git(&["add", "other.txt"]);
        history.git(&["commit", "-qm", "base1"]);
        Self {
            approved,
            ..history
        }
    }

    /// A sibling branch adds the guard line; the pull request is built on
    /// the sibling (reverting it when `revert`) and adds feature.txt; the
    /// sibling then lands on the base by a merge commit.
    fn absorbed(revert: bool) -> Self {
        Self::absorbed_with(revert, false)
    }

    /// [`Self::absorbed`], with the sibling also changing other.txt after the
    /// pull request branched from it, when `sibling_moves_on`.
    fn absorbed_with(revert: bool, sibling_moves_on: bool) -> Self {
        let history = Self {
            dir: tempfile::tempdir().expect("tempdir"),
            mirrors: tempfile::tempdir().expect("tempdir"),
            approved: String::new(),
            blobs_unreadable: false,
            skipped_required: false,
            config: None,
            verdict_note: "",
            verdict_extra: String::new(),
        };
        history.git(&["init", "-q", "-b", "main"]);
        history.git(&["config", "user.email", "r@r"]);
        history.git(&["config", "user.name", "r"]);
        history.git(&["config", "core.autocrlf", "false"]);
        history.serve_commits();
        let lines: String = (1..=60)
            .map(|n| ["line ", &n.to_string(), "\n"].concat())
            .collect();
        history.write("guard.c", lines.as_bytes());
        history.git(&["add", "-A"]);
        history.git(&["commit", "-qm", "base0"]);
        history.git(&["checkout", "-qb", "sibling"]);
        let guarded = lines.replacen("line 9\n", "line 9\n  if (!authorized) return;\n", 1);
        history.write("guard.c", guarded.as_bytes());
        history.git(&["commit", "-qam", "sibling: add guard"]);
        history.git(&["checkout", "-qb", "pr"]);
        if revert {
            history.git(&["revert", "--no-edit", "HEAD"]);
        }
        history.write("feature.txt", b"harmless\n");
        history.git(&["add", "feature.txt"]);
        history.git(&["commit", "-qm", "feature"]);
        let approved = history.git(&["rev-parse", "HEAD"]);
        history.mark_review_base();
        if sibling_moves_on {
            history.git(&["checkout", "-q", "sibling"]);
            history.write("other.txt", b"sibling moves on\n");
            history.git(&["add", "other.txt"]);
            history.git(&["commit", "-qm", "sibling: other"]);
        }
        history.git(&["checkout", "-q", "main"]);
        history.git(&[
            "merge",
            "-q",
            "--no-ff",
            "-m",
            "Merge the sibling",
            "sibling",
        ]);
        Self {
            approved,
            ..history
        }
    }

    fn git(&self, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(self.dir.path())
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    pub(crate) fn write(&self, name: &str, data: &[u8]) {
        std::fs::write(self.dir.path().join(name), data).expect("write");
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).expect("read")
    }

    /// Merge the base into the approved head, letting `edit` change the
    /// merge before it is committed.
    pub(crate) fn merge(&self, edit: impl FnOnce(&Self)) -> String {
        self.git(&["checkout", "-q", "-B", "head", &self.approved]);
        self.git(&["merge", "-q", "--no-commit", "main"]);
        edit(self);
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", "Merge branch 'main' into pr"]);
        self.git(&["rev-parse", "HEAD"])
    }

    /// Rebase the approved head onto the base after `on_base` changes the
    /// base (and commits, when it changed anything), then let `on_pr` change
    /// the rebased head (amended into it).
    pub(crate) fn rebase(&self, on_base: impl FnOnce(&Self), on_pr: impl FnOnce(&Self)) -> String {
        self.git(&["checkout", "-q", "main"]);
        on_base(self);
        if !self.git(&["status", "--porcelain"]).is_empty() {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-qm", "base edit"]);
        }
        self.git(&["checkout", "-q", "-B", "head", &self.approved]);
        self.git(&["rebase", "-q", "main"]);
        on_pr(self);
        if !self.git(&["status", "--porcelain"]).is_empty() {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "--amend", "--no-edit"]);
        }
        self.git(&["rev-parse", "HEAD"])
    }

    /// The gate on `head`, with the rebase carry on for this evaluation when
    /// `rebase_carry`.
    fn gate_with(&self, head: &str, rebase_carry: bool) -> HeadGate {
        let mut policy = by_default("danielraffel/tartci");
        policy.rebase_carry = rebase_carry;
        self.mirrored(|| {
            super::evaluate_with_policy_for_author(
                &|args: &[String]| self.gh(args),
                "danielraffel/tartci",
                7,
                head,
                &policy,
                &empty_queue(head),
                None,
            )
        })
        .expect("readable")
    }

    /// Record the base as the review saw it: the approval's `review-base:`
    /// line is the merge base of the approved head and this commit.
    pub(crate) fn mark_review_base(&self) {
        self.git(&["update-ref", "refs/review/base", "main"]);
    }

    /// The review base the fleet App's approval records.
    pub(crate) fn review_base(&self) -> String {
        self.git(&["merge-base", &self.approved, "refs/review/base"])
    }

    /// Let the carry's git mirror fetch unadvertised commits from here.
    fn serve_commits(&self) {
        self.git(&["config", "uploadpack.allowAnySHA1InWant", "true"]);
        self.git(&["config", "uploadpack.allowFilter", "true"]);
    }

    /// Run `body` with the carry's git mirror fetching from this repository.
    pub(crate) fn mirrored<T>(&self, body: impl FnOnce() -> T) -> T {
        let remote = self.dir.path().to_string_lossy().into_owned();
        super::mirror::with_mirror(self.mirrors.path(), &remote, body)
    }

    fn rebase_refusal(&self, head: &str) -> String {
        self.rebase_reviewed(head, Some(&self.review_base()))
            .expect_err("refused")
    }

    /// The rebase carry from the approved head to `head`, with the approval
    /// recording `reviewed_base`.
    fn rebase_reviewed(
        &self,
        head: &str,
        reviewed_base: Option<&str>,
    ) -> Result<super::rebase::CarryRecord, String> {
        self.mirrored(|| {
            super::rebase_carry(
                &|args: &[String]| self.gh(args),
                "danielraffel/tartci",
                7,
                &self.approved,
                head,
                &super::ApprovalPolicy::default().carry_excluded_paths(),
                reviewed_base,
            )
        })
    }

    /// GitHub's answer to a tree query: each `dN:object(expression:"<sha>:<dir>")`
    /// alias's entries, from `git ls-tree`.
    fn trees(&self, query: &str) -> String {
        const MARK: &str = ":object(expression:";
        let mut repository = serde_json::Map::new();
        for (at, _) in query.match_indices(MARK) {
            let alias: String = query[..at]
                .chars()
                .rev()
                .take_while(char::is_ascii_alphanumeric)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let rest = &query[at + MARK.len()..];
            let literal = &rest[..rest.find(')').expect("literal")];
            let expression: String = serde_json::from_str(literal).expect("string");
            let (commit, directory) = expression.split_once(':').expect("sha:dir");
            let spec = if directory.is_empty() {
                commit.to_owned()
            } else {
                expression.clone()
            };
            let entries: Vec<Value> = self
                .git(&["ls-tree", &spec])
                .lines()
                .map(|line| {
                    let (meta, name) = line.split_once('\t').expect("ls-tree line");
                    let mode = meta.split_whitespace().next().expect("mode");
                    json!({"name": name, "mode": u64::from_str_radix(mode, 8).expect("octal")})
                })
                .collect();
            repository.insert(alias, json!({"entries": entries}));
        }
        json!({"data": {"repository": repository}}).to_string()
    }

    /// GitHub's answer to the carry's reads of this repository.
    /// The rebase carry's reads: rulesets, classic protection, check runs,
    /// and a comparison as a diff.
    fn rebase_reads(&self, joined: &str, args: &[String]) -> Option<Result<String, String>> {
        if joined.contains("/rules/branches/") {
            return Some(Ok(if self.skipped_required {
                r#"[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"macos"}]}}]"#
            } else {
                "[]"
            }
            .to_owned()));
        }
        if joined.contains("/protection/required_status_checks") {
            return Some(Err("gh: Not Found (HTTP 404)".to_owned()));
        }
        if joined.contains("/check-runs") {
            return Some(Ok(r#"{"total_count":1,"check_runs":[{"id":1,"name":"macos","status":"completed","conclusion":"skipped","output":{"annotations_count":0}}]}"#.to_owned()));
        }
        if joined.contains("application/vnd.github.diff") {
            let range = args
                .iter()
                .find_map(|arg| {
                    arg.split_once("/compare/")
                        .map(|(_, range)| range.to_owned())
                })
                .expect("a compare range");
            let (x, y) = range.split_once("...").expect("a three-dot range");
            let base = self.git(&["merge-base", x, y]);
            return Some(Ok(self.git(&["diff", &base, y]) + "\n"));
        }
        None
    }

    /// The base config, the pull request as `review-verdict` reads it, and
    /// the fleet App's approval (signed when there is a config).
    fn policy_reads(&self, joined: &str) -> Option<Result<String, String>> {
        if joined.contains("contents/.shipyard/config.toml") {
            return Some(
                self.config
                    .map(str::to_owned)
                    .ok_or_else(|| "gh: Not Found (HTTP 404)".to_owned()),
            );
        }
        if joined.contains(".commit.committer.date") {
            assert!(
                crate::github_read::jq::Program::parse_allowed(".commit.committer.date").is_some(),
                "the head date is read in process"
            );
            // Before the fleet App's approval, so the approval counts.
            return Some(Ok("2026-10-11T00:00:00Z\n".to_owned()));
        }
        if joined.contains("pulls/7 --jq {head") {
            return Some(Ok(
                json!({"head": self.approved, "base": "main", "default_branch": "main",
                                  "author": "shipyard-local[bot]"})
                .to_string(),
            ));
        }
        if joined.contains("/comments") {
            // With a base signer list the repository-side rule applies: a
            // signed and stamped APPROVE.
            let signer = if self.config.is_some() {
                "reviewer: pulp-review\n<!-- session: Daniels-Mac-Studio-m3/review-1 -->\n"
            } else {
                "reviewer: pulp-review\n"
            };
            // Now: a carry needs a verdict younger than MAX_CARRY_AGE_HOURS.
            let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
            let mut comment = fleet(
                &now,
                &format!(
                    "{}{signer}review-base: {}\n{}verdict: APPROVE head:{}",
                    self.verdict_note,
                    self.review_base(),
                    self.verdict_extra,
                    self.approved
                ),
            );
            comment["id"] = json!(4242);
            comment["node_id"] = json!("IC_4242");
            comment["updated_at"] = json!(now);
            return Some(Ok(comment.to_string()));
        }
        None
    }

    pub(crate) fn gh(&self, args: &[String]) -> Result<String, String> {
        let joined = args.join(" ");
        if joined.contains("lastEditedAt") && joined.contains("IC_4242") {
            return Ok(json!({"data": {"node": {"lastEditedAt": null}}}).to_string());
        }
        if joined.contains(":object(expression:") {
            return Ok(self.trees(&joined));
        }
        if let Some(answer) = self.policy_reads(&joined) {
            return answer;
        }
        if joined.contains("/reviews") {
            return Ok(String::new());
        }
        if joined.contains("pulls/7 --jq .user.login") {
            return Ok("shipyard-local[bot]\n".to_owned());
        }
        if joined.contains("pulls/7 --jq .base.ref") {
            return Ok("main\n".to_owned());
        }
        if joined.contains("git/ref/heads/main --jq .object.sha") {
            return Ok(self.git(&["rev-parse", "main"]) + "\n");
        }
        if joined.contains("BASE_REF_CHANGED_EVENT") {
            return Ok(super::base_change::NO_BASE_CHANGES.to_owned());
        }
        if let Some(sha) = args
            .iter()
            .find_map(|arg| arg.split_once("/git/blobs/").map(|(_, sha)| sha.to_owned()))
        {
            return self.blob(&sha);
        }
        if let Some(answer) = self.rebase_reads(&joined, args) {
            return answer;
        }
        let range = args
            .iter()
            .find_map(|arg| {
                arg.split_once("/compare/")
                    .map(|(_, range)| range.to_owned())
            })
            .ok_or_else(|| format!("unexpected gh call: {joined}"))?;
        let (x, y) = range.split_once("...").expect("a three-dot range");
        let base = self.git(&["merge-base", x, y]);
        let count = |range: &str| {
            self.git(&["rev-list", "--count", range])
                .parse::<u64>()
                .expect("count")
        };
        let (ahead, behind) = (
            count(&format!("{base}..{y}")),
            count(&format!("{base}..{x}")),
        );
        let status = match (ahead, behind) {
            (0, 0) => "identical",
            (_, 0) => "ahead",
            (0, _) => "behind",
            _ => "diverged",
        };
        if joined.ends_with("--jq .status") {
            return Ok(format!("{status}\n"));
        }
        if joined.contains("merge_base") {
            return Ok(self.compare_files_json(&base, y));
        }
        let commits: Vec<Value> = self
            .git(&[
                "rev-list",
                "--reverse",
                "--parents",
                &format!("{base}..{y}"),
            ])
            .lines()
            .map(|line| {
                let mut parts = line.split_whitespace();
                let sha = parts.next().expect("sha");
                json!({"sha": sha, "parents": parts.collect::<Vec<_>>()})
            })
            .collect();
        Ok(
            json!({"status": status, "behind_by": behind, "total_commits": ahead,
                  "commits": commits})
            .to_string(),
        )
    }

    /// `compare/<x>...<y>` file listing, as `compare_files` asks for it.
    fn compare_files_json(&self, base: &str, y: &str) -> String {
        let binary: Vec<String> = self
            .git(&["diff", "--numstat", base, y])
            .lines()
            .filter(|line| line.starts_with("-\t-\t"))
            .map(|line| line[4..].to_owned())
            .collect();
        let files: Vec<Value> = self
            .git(&["diff", "--raw", "--no-abbrev", "--no-renames", base, y])
            .lines()
            .map(|line| {
                let (meta, name) = line.split_once('\t').expect("raw line");
                let fields: Vec<&str> = meta.split_whitespace().collect();
                let status = match fields[4] {
                    "A" => "added",
                    "D" => "removed",
                    _ => "modified",
                };
                let sha = if fields[4] == "D" {
                    fields[2]
                } else {
                    fields[3]
                };
                json!({"filename": name, "status": status, "sha": sha,
                       "patch": !binary.iter().any(|b| b == name)
                           && self.shows_patch(sha, fields[4] == "D")})
            })
            .collect();
        json!({"merge_base": base, "files": files}).to_string()
    }

    /// GitHub sends no patch for a text file too large to show.
    fn shows_patch(&self, sha: &str, deleted: bool) -> bool {
        deleted
            || self
                .git(&["cat-file", "-s", sha])
                .parse::<u64>()
                .expect("size")
                <= LARGE_TEXT
    }

    /// `git/blobs/<sha>` answered from the repository.
    fn blob(&self, sha: &str) -> Result<String, String> {
        use base64::Engine as _;
        if self.blobs_unreadable {
            return Err("HTTP 502".to_owned());
        }
        let data = std::process::Command::new("git")
            .args(["cat-file", "blob", sha])
            .current_dir(self.dir.path())
            .output()
            .expect("git runs")
            .stdout;
        Ok(json!({"encoding": "base64",
                  "content": base64::engine::general_purpose::STANDARD.encode(&data),
                  "size": data.len()})
        .to_string())
    }

    fn gate(&self, head: &str) -> HeadGate {
        self.mirrored(|| {
            super::with_host_review_default(true, || {
                super::evaluate(
                    &|args: &[String]| self.gh(args),
                    "danielraffel/tartci",
                    7,
                    head,
                    "main",
                    &empty_queue(head),
                )
            })
        })
        .expect("readable")
    }

    /// Merge the base, after one more base commit, into the current merged
    /// head: one more clean update on the chain.
    fn merge_again(&self, n: usize) -> String {
        self.git(&["checkout", "-q", "main"]);
        self.write("other.txt", format!("unrelated {n}\n").as_bytes());
        self.git(&["commit", "-qam", "base again"]);
        self.git(&["checkout", "-q", "head"]);
        self.git(&[
            "merge",
            "-q",
            "--no-edit",
            "-m",
            "Merge branch 'main' into pr",
            "main",
        ]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn carry_record(&self, head: &str, excluded: &[String]) -> Result<super::MergeCarry, String> {
        self.mirrored(|| {
            super::merge_only_carry_record(
                &|args: &[String]| self.gh(args),
                "danielraffel/tartci",
                7,
                &self.approved,
                head,
                excluded,
                Some(&self.review_base()),
            )
        })
    }

    fn refusal(&self, head: &str) -> String {
        let pr = 7;
        self.mirrored(|| {
            super::merge_only_carry(
                &|args: &[String]| self.gh(args),
                "danielraffel/tartci",
                pr,
                &self.approved,
                head,
                Some(&self.review_base()),
            )
        })
        .expect_err("refused")
    }
}

// ---------------------------------------------------------------------------
// The rebase carry (the twin of the Python guard's rebase_carry).
// ---------------------------------------------------------------------------

#[test]
fn a_rebase_that_keeps_every_file_carries_only_when_the_rebase_carry_is_on() {
    let history = History::new(false);
    let head = history.rebase(|history| history.write("more.txt", b"more base\n"), |_| {});
    assert_ne!(head, history.approved);
    match history.gate_with(&head, true) {
        HeadGate::Approved {
            approval: Approval::Carried {
                from_head, rebase, ..
            },
        } => {
            assert_eq!(from_head, history.approved);
            assert!(rebase, "carried across the rebase, not by merges");
        }
        gate => panic!("expected a rebase carry, got {gate:?}"),
    }
    // Off (the default, and every host without the switch): a rebase is not
    // a merge-only update, so it needs a new verdict.
    assert!(matches!(
        history.gate_with(&head, false),
        HeadGate::NotApproved { .. }
    ));
    let carried = HeadGate::Approved {
        approval: Approval::Carried {
            from_head: history.approved.clone(),
            approval: Box::new(Approval::Review {
                login: "x".to_owned(),
                performed_via_github_app_id: None,
            }),
            rebase: true,
        },
    };
    assert!(carried.explain().contains("across a rebase"));
}

/// pulp#10219 through `shipyard review-verdict`: a blob-identical rebase of
/// an approved head lands only when the caller turns the rebase carry on.
#[test]
fn review_verdict_carries_a_clean_rebase_only_with_the_rebase_carry_on() {
    let mut history = History::new(false);
    history.config = Some("[auto_merge]\nreviewer_signers = [\"pulp-review\"]\n");
    let head = history.rebase(|history| history.write("more.txt", b"more base\n"), |_| {});
    // The rebase carry reads the merge bases from the mirror.
    let judge = |carry: bool| {
        history
            .mirrored(|| {
                crate::review_verdict::review_verdict(
                    &|args: &[String]| history.gh(args),
                    "danielraffel/tartci",
                    7,
                    Some(&head),
                    carry,
                )
            })
            .expect("readable")
    };
    let on = judge(true);
    assert!(on.allowed(), "{on:?}");
    assert!(
        matches!(&on.approval, Some(Approval::Carried { rebase: true, .. })),
        "{on:?}"
    );
    let off = judge(false);
    assert!(!off.allowed(), "{off:?}");
    // Control: the approved head itself is allowed either way.
    let approved = crate::review_verdict::review_verdict(
        &|args: &[String]| history.gh(args),
        "danielraffel/tartci",
        7,
        Some(&history.approved),
        false,
    )
    .expect("readable");
    assert!(approved.allowed(), "{approved:?}");
}

#[test]
fn a_rebase_that_changes_the_prs_file_needs_a_new_verdict() {
    let history = History::new(false);
    let head = history.rebase(
        |_| {},
        |history| {
            let before = history.read("guard.c");
            let text = before.replace(
                "  if (!authorized) return;",
                "  if (!authorized) { return; }",
            );
            assert_ne!(text, before, "the edit must change guard.c");
            history.write("guard.c", text.as_bytes());
        },
    );
    assert!(matches!(
        history.gate_with(&head, true),
        HeadGate::NotApproved { .. }
    ));
    let why = history.rebase_refusal(&head);
    assert!(why.contains("patch-id changed"), "{why}");
    assert!(why.contains("guard.c at"), "{why}");
}

#[test]
fn a_rebase_over_a_base_that_touched_the_prs_file_needs_a_new_verdict() {
    let history = History::new(false);
    // The base edits a line far from the pull request's: the rebase applies
    // cleanly and the patch keeps its id, but the file is no longer the one
    // approved.
    let head = history.rebase(
        |history| {
            let before = history.read("guard.c");
            let text = before.replace("line 50\n", "line fifty\n");
            assert_ne!(text, before, "the base edit must change guard.c");
            history.write("guard.c", text.as_bytes());
        },
        |_| {},
    );
    let why = history.rebase_refusal(&head);
    assert!(
        why.contains("guard.c was changed, renamed or deleted by the base"),
        "{why}"
    );
    assert!(
        !why.contains("patch-id"),
        "the patch itself is unchanged: {why}"
    );
}

#[test]
fn a_rebase_whose_required_check_was_skipped_needs_a_new_verdict() {
    let mut history = History::new(false);
    let head = history.rebase(|history| history.write("more.txt", b"more\n"), |_| {});
    history.skipped_required = true;
    let why = history.rebase_refusal(&head);
    assert!(
        why.contains("required check `macos`") && why.contains("concluded `skipped`"),
        "{why}"
    );
}

#[test]
fn patch_id_is_none_for_an_empty_diff_and_stable_across_line_numbers() {
    assert_eq!(super::patch_id("").expect("git runs"), None);
    let at = |line: u32| {
        format!(
            "diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n@@ -{line},2 +{line},3 @@\n a\n+b\n c\n"
        )
    };
    let first = super::patch_id(&at(3)).expect("git runs");
    assert!(first.is_some());
    assert_eq!(first, super::patch_id(&at(40)).expect("git runs"));
}

#[test]
fn an_honest_merge_of_the_base_carries_the_approval() {
    let history = History::new(false);
    let head = history.merge(|_| {});
    match history.gate(&head) {
        HeadGate::Approved {
            approval: Approval::Carried { from_head, .. },
        } => assert_eq!(from_head, history.approved),
        gate => panic!("expected a carried approval, got {gate:?}"),
    }
}

#[test]
fn a_merge_that_moves_the_prs_guard_line_needs_a_new_verdict() {
    let history = History::new(false);
    let head = history.merge(|history| {
        let mut lines: Vec<String> = history
            .read("guard.c")
            .lines()
            .filter(|line| !line.contains("authorized"))
            .map(str::to_owned)
            .collect();
        lines.insert(48, "  if (!authorized) return;".to_owned());
        history.write("guard.c", (lines.join("\n") + "\n").as_bytes());
    });
    assert!(matches!(history.gate(&head), HeadGate::NotApproved { .. }));
    assert!(
        history.refusal(&head).contains("guard.c at"),
        "{}",
        history.refusal(&head)
    );
}

#[test]
fn a_merge_that_swaps_a_binary_the_pr_touches_needs_a_new_verdict() {
    let history = History::new(true);
    let head = history.merge(|history| history.write("x.bin", b"\x00\x01EVIL-binary"));
    assert!(matches!(history.gate(&head), HeadGate::NotApproved { .. }));
    assert_eq!(
        history.refusal(&head),
        "the pull request changes a binary file (x.bin)"
    );
}

/// Each file's mode is its own entry's, even when a sibling with another
/// mode is listed first, and a file its directory does not list has none.
#[test]
fn tree_modes_reads_each_files_own_entry() {
    let gh = |args: &[String]| -> Result<String, String> {
        let query = args.join(" ");
        assert!(query.contains("d0:object(expression:\"abc:\")"), "{query}");
        assert!(
            query.contains("d1:object(expression:\"abc:bin/sub\")"),
            "{query}"
        );
        Ok(json!({"data": {"repository": {
            "d0": {"entries": [{"name": "a.sh", "mode": 33261}, {"name": "guard.c", "mode": 33188}]},
            "d1": {"entries": [{"name": "run", "mode": 33261}, {"name": "tool.py", "mode": 33188}]}}}})
        .to_string())
    };
    let modes = super::tree_modes(
        &gh,
        "o/r",
        "abc",
        &["guard.c", "bin/sub/tool.py", "bin/sub/gone.txt"],
    )
    .expect("read");
    assert_eq!(modes.get("guard.c"), Some(&0o100_644));
    assert_eq!(modes.get("bin/sub/tool.py"), Some(&0o100_644));
    assert_eq!(modes.get("bin/sub/gone.txt"), None);
}

#[cfg(unix)]
#[test]
fn a_merge_that_only_flips_a_prs_file_mode_needs_a_new_verdict() {
    use std::os::unix::fs::PermissionsExt;
    let history = History::new(false);
    let head = history.merge(|history| {
        let path = history.dir.path().join("guard.c");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    });
    // The blob is unchanged; only the mode moved, which compare cannot show.
    assert_eq!(
        history.git(&["rev-parse", &format!("{head}:guard.c")]),
        history.git(&["rev-parse", &format!("{}:guard.c", history.approved)])
    );
    assert!(
        history
            .git(&["ls-tree", &head, "guard.c"])
            .starts_with("100755")
    );
    assert!(matches!(history.gate(&head), HeadGate::NotApproved { .. }));
    let why = history.refusal(&head);
    assert!(why.contains("does not keep the mode approved"), "{why}");
    assert!(
        why.contains("the merge-tree rule:") && why.contains("the merge was edited"),
        "{why}"
    );
    // Control: the honest merge reads the same trees and carries.
    let honest = history.merge(|_| {});
    assert!(matches!(
        history.gate(&honest),
        HeadGate::Approved {
            approval: Approval::Carried { .. }
        }
    ));
}

#[test]
fn a_merge_that_adds_a_line_needs_a_new_verdict() {
    let history = History::new(false);
    history.edit_base_line(50);
    let head = history.merge(|history| {
        let text = history.read("guard.c") + "  backdoor();\n";
        history.write("guard.c", text.as_bytes());
    });
    assert!(matches!(history.gate(&head), HeadGate::NotApproved { .. }));
    let why = history.refusal(&head);
    assert!(
        why.contains("is not the blob approved") && why.contains("the merge was edited"),
        "{why}"
    );
    history
        .carry_record(&history.merge(|_| {}), &[])
        .expect("clean merge carries");
}

#[test]
fn a_file_both_the_pr_and_the_base_changed_needs_a_new_verdict() {
    let history = History::new(false);
    history.git(&["checkout", "-q", "main"]);
    let text = format!("base head\n{}", history.read("guard.c"));
    history.write("guard.c", text.as_bytes());
    history.git(&["commit", "-qam", "base edit"]);
    // The merge keeps the PR's blob, quietly dropping the base's change.
    let approved = history.approved.clone();
    let head = history.merge(|history| {
        history.git(&["checkout", &approved, "--", "guard.c"]);
    });
    assert!(matches!(history.gate(&head), HeadGate::NotApproved { .. }));
    let why = history.refusal(&head);
    assert!(
        why.starts_with("guard.c was changed by both the pull request and the base"),
        "{why}"
    );
    assert!(
        why.contains("the merge-tree rule:") && why.contains("the merge was edited"),
        "{why}"
    );
    history
        .carry_record(&history.merge(|_| {}), &[])
        .expect("clean merge carries");
}

#[test]
fn a_commit_that_is_not_a_merge_needs_a_new_verdict() {
    let history = History::new(false);
    history.git(&["checkout", "-q", "-B", "single", &history.approved]);
    history.write("notes.txt", b"note\n");
    history.git(&["add", "-A"]);
    history.git(&["commit", "-qm", "single parent"]);
    let head = history.git(&["rev-parse", "HEAD"]);
    assert!(history.refusal(&head).contains("is not a merge"));
}

#[test]
fn a_head_that_does_not_descend_from_the_approved_one_needs_a_new_verdict() {
    let history = History::new(false);
    history.git(&["checkout", "-q", "-B", "rewritten", "main"]);
    history.git(&["checkout", &history.approved, "--", "guard.c"]);
    history.git(&["commit", "-qam", "pr: add guard (rebased)"]);
    let head = history.git(&["rev-parse", "HEAD"]);
    assert!(history.refusal(&head).contains("does not descend from"));
}

#[test]
fn a_hold_on_the_updated_head_is_not_overridden_by_a_carry() {
    let history = History::new(false);
    let head = history.merge(|_| {});
    let comments = [
        fleet(
            "2026-10-12T01:00:00Z",
            &format!("verdict: APPROVE head:{}", history.approved),
        ),
        fleet(
            "2026-10-12T02:00:00Z",
            &format!("verdict: HOLD head:{head}"),
        ),
    ];
    let gh = |args: &[String]| {
        if args.join(" ").contains("/comments") {
            Ok(comments
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"))
        } else {
            history.gh(args)
        }
    };
    let gate = super::with_host_review_default(true, || {
        super::evaluate(
            &gh,
            "danielraffel/tartci",
            7,
            &head,
            "main",
            &empty_queue(&head),
        )
    })
    .expect("readable");
    assert!(matches!(gate, HeadGate::NotApproved { .. }), "{gate:?}");
}

// ---------------------------------------------------------------------------
// The host switch itself, read from a child process so no test override
// stands in for it.
// ---------------------------------------------------------------------------

const PROBE: &str = "SHIPYARD_HOST_SWITCH_PROBE";

#[test]
fn host_switch_probe() {
    if std::env::var_os(PROBE).is_some() {
        println!("HOST_SWITCH={}", super::host_review_default());
    }
}

fn host_switch(env: &[(&str, &std::path::Path)], switch: Option<&str>) -> bool {
    let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
    command
        .args([
            "--exact",
            "head_approval::tests::host_switch_probe",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PROBE, "1")
        .env_remove(super::HOST_ENABLE_ENV)
        .env_remove("SHIPYARD_GHAPP_GUARDS_DIR")
        .env_remove("SHIPYARD_TEST_HOME");
    for (key, value) in env {
        command.env(key, value);
        // The guards directory is read under the test home when one is set.
        if *key == "HOME" {
            command.env("SHIPYARD_TEST_HOME", value);
        }
    }
    if let Some(switch) = switch {
        command.env(super::HOST_ENABLE_ENV, switch);
    }
    let output = command.output().expect("probe runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    // libtest prints the probe's line after the test's name, on one line.
    match stdout
        .split_whitespace()
        .find_map(|word| word.strip_prefix("HOST_SWITCH="))
    {
        Some("true") => true,
        Some("false") => false,
        _ => panic!("probe printed no switch: {stdout}"),
    }
}

const OPT_OUT_RECORD: &str =
    r#"{"reason":"lab host","at":"2026-10-14T00:00:00Z","by":"shipyard test"}"#;

#[test]
fn the_host_switch_is_on_unless_the_opt_out_file_exists() {
    let empty = tempfile::tempdir().expect("tempdir");
    let opted = tempfile::tempdir().expect("tempdir");
    std::fs::write(opted.path().join(super::HOST_OPT_OUT_FILE), OPT_OUT_RECORD).expect("opt-out");
    let guards = "SHIPYARD_GHAPP_GUARDS_DIR";
    assert!(
        host_switch(&[(guards, empty.path())], None),
        "on by default"
    );
    assert!(
        !host_switch(&[(guards, opted.path())], None),
        "the opt-out file turns it off"
    );
    assert!(
        host_switch(&[(guards, empty.path())], Some("0")),
        "nothing in the environment turns it off"
    );
    assert!(
        host_switch(&[(guards, opted.path())], Some("1")),
        "1 forces it on for one process"
    );
    // Without the guards-dir variable, the opt-out is read from HOME.
    let home = tempfile::tempdir().expect("tempdir");
    let dir = home.path().join(".config/shipyard/guards");
    std::fs::create_dir_all(&dir).expect("dirs");
    assert!(host_switch(&[("HOME", home.path())], None));
    std::fs::write(dir.join(super::HOST_OPT_OUT_FILE), "").expect("opt-out");
    assert!(
        host_switch(&[("HOME", home.path())], None),
        "an empty file is not an opt-out"
    );
    std::fs::write(dir.join(super::HOST_OPT_OUT_FILE), OPT_OUT_RECORD).expect("opt-out");
    assert!(!host_switch(&[("HOME", home.path())], None));
}

// ---------------------------------------------------------------------------
// A session cannot approve its own landing.
// ---------------------------------------------------------------------------

fn stamped_approval(session: Option<&str>, agent: Option<&str>) -> Value {
    let stamp = session.map_or_else(String::new, |session| {
        let agent = agent.map_or_else(String::new, |agent| format!(" agent: {agent}"));
        format!("<!-- session: m5s/{session}{agent} -->\n")
    });
    json!({"id": 77, "login": "shipyard-local[bot]", "type": "Bot", "association": "CONTRIBUTOR",
           "at": "2026-10-14T01:00:00Z",
           "body": format!("Reviewed.\n{stamp}verdict: APPROVE head:{HEAD}")})
}

fn gate_for(comment: &Value, arming_agent: Option<&str>) -> HeadGate {
    super::with_arming_agent(arming_agent, || {
        decide_for_author(
            &by_default("Generous-Corp/pulp"),
            HEAD,
            &[],
            std::slice::from_ref(comment),
            &empty_queue(HEAD),
            false,
            Some("someone-else"),
        )
    })
}

#[test]
fn the_agent_that_approved_a_head_cannot_arm_it() {
    let gate = gate_for(
        &stamped_approval(Some("team-1"), Some("impl")),
        Some("impl"),
    );
    assert_eq!(
        gate,
        HeadGate::SelfApproved {
            head: HEAD.to_owned(),
            agent: "impl".to_owned()
        }
    );
    assert!(!gate.allows());
    assert!(gate.explain().contains("cannot approve its own landing"));
}

#[test]
fn a_shared_session_never_refuses_only_a_shared_agent_does() {
    let approved = |gate: HeadGate| matches!(gate, HeadGate::Approved { .. });
    // One Claude Code team: reviewer and lead share the session, not the agent.
    assert!(approved(gate_for(
        &stamped_approval(Some("team-1"), Some("reviewer")),
        Some("lead")
    )));
    // The same session with no agent id on either side, or on one side.
    assert!(approved(gate_for(
        &stamped_approval(Some("team-1"), None),
        None
    )));
    assert!(approved(gate_for(
        &stamped_approval(Some("team-1"), None),
        Some("lead")
    )));
    assert!(approved(gate_for(
        &stamped_approval(Some("team-1"), Some("reviewer")),
        None
    )));
    // Unstamped verdicts count as before.
    assert!(approved(gate_for(
        &stamped_approval(None, None),
        Some("lead")
    )));
    // Only the stamp's agent is compared: an arming agent id equal to the
    // approval's session string is still another agent.
    assert!(approved(gate_for(
        &stamped_approval(Some("team-1"), Some("reviewer")),
        Some("team-1")
    )));
}

#[test]
fn the_stamp_is_read_from_the_comment_body() {
    let body = "x\n<!-- session: m3/abc-123 agent: reviewer -->\nverdict: APPROVE head:a";
    assert_eq!(super::stamped_session(body), Some("abc-123".to_owned()));
    assert_eq!(super::stamped_agent(body), Some("reviewer".to_owned()));
    let plain = "x\n<!-- session: m3/abc-123 -->\nverdict: APPROVE head:a";
    assert_eq!(super::stamped_session(plain), Some("abc-123".to_owned()));
    assert_eq!(super::stamped_agent(plain), None);
    assert_eq!(super::stamped_session("verdict: APPROVE head:a"), None);
}

fn files(names: &[&str]) -> std::collections::BTreeMap<String, (String, String, bool)> {
    names
        .iter()
        .map(|name| {
            (
                (*name).to_owned(),
                ("modified".to_owned(), "1".repeat(40), true),
            )
        })
        .collect()
}

fn sources(pairs: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, previous)| ((*name).to_owned(), (*previous).to_owned()))
        .collect()
}

/// A rename counts under both names, on the pull request's side and on the
/// base's: a base edit to the file a pull request renames from would be
/// dropped by a merge that keeps the approved destination.
#[test]
fn a_base_change_to_a_rename_source_is_a_change_to_the_prs_file() {
    let pr = files(&["b.py"]);
    let pr_sources = sources(&[("b.py", "a.py")]);
    let none = sources(&[]);
    assert_eq!(
        super::touched_by_base(&pr, &[&pr_sources, &none], &files(&["a.py"]), &none),
        Some("a.py".to_owned())
    );
    // The base renamed the source away.
    assert_eq!(
        super::touched_by_base(
            &pr,
            &[&pr_sources, &pr_sources],
            &files(&["moved.py"]),
            &sources(&[("moved.py", "a.py")])
        ),
        Some("a.py".to_owned())
    );
    // Control: a base edit elsewhere touches nothing of the pull request's.
    assert_eq!(
        super::touched_by_base(
            &pr,
            &[&pr_sources, &pr_sources],
            &files(&["elsewhere.py"]),
            &none
        ),
        None
    );
    assert_eq!(
        super::touched_by_base(&pr, &[&none, &none], &files(&["b.py"]), &none),
        Some("b.py".to_owned())
    );
}

/// GitHub omits the patch of a one-line JSON fixture too large to show; its
/// blob has no NUL byte, so it is text and the approval carries.
#[test]
fn a_large_one_line_text_file_is_not_binary() {
    let history = History::with(false, true);
    let head = history.merge(|_| {});
    assert!(
        matches!(
            history.gate(&head),
            HeadGate::Approved {
                approval: Approval::Carried { .. }
            }
        ),
        "{:?}",
        history.gate(&head)
    );
    // Control: a real binary beside it still refuses.
    let history = History::with(true, true);
    let head = history.merge(|_| {});
    assert_eq!(
        history.refusal(&head),
        "the pull request changes a binary file (x.bin)"
    );
}

#[test]
fn a_rename_whose_source_changed_does_not_carry() {
    assert_eq!(
        super::rename_source_moved(&sources(&[("b.py", "a.py")]), &sources(&[("b.py", "c.py")])),
        Some("b.py".to_owned())
    );
    assert_eq!(
        super::rename_source_moved(&sources(&[("b.py", "a.py")]), &sources(&[])),
        Some("b.py".to_owned())
    );
    assert_eq!(
        super::rename_source_moved(&sources(&[("b.py", "a.py")]), &sources(&[("b.py", "a.py")])),
        None
    );
}

#[test]
fn an_unreadable_blob_refuses_without_calling_it_binary() {
    let history = History {
        blobs_unreadable: true,
        ..History::with(false, true)
    };
    let head = history.merge(|_| {});
    let refusal = history.refusal(&head);
    assert!(refusal.starts_with("cannot tell whether blob"), "{refusal}");
    assert!(!refusal.contains("binary file"), "{refusal}");
}

#[test]
fn a_blob_whose_content_is_short_of_its_size_is_unknown() {
    use base64::Engine as _;
    let blob = |data: &[u8], size: Option<u64>| {
        let mut value = json!({"encoding": "base64",
            "content": base64::engine::general_purpose::STANDARD.encode(data)});
        if let Some(size) = size {
            value["size"] = json!(size);
        }
        value
    };
    assert_eq!(super::binary_blob(&blob(b"{}{}", Some(4))), Ok(false));
    assert_eq!(super::binary_blob(&blob(b"\x00\x01", Some(2))), Ok(true));
    for (data, size) in [
        (&b"{}{}"[..], Some(5)),
        (&b""[..], Some(406_888)),
        (&b"text"[..], None),
    ] {
        assert!(
            super::binary_blob(&blob(data, size)).is_err(),
            "{data:?} of {size:?} must be unknown"
        );
    }
}

/// Only the repository-side rule requires a stamp: a host's own judgement of
/// an unstamped, signed App APPROVE is unchanged (its session allowlist, if
/// any, decides).
#[test]
fn only_the_repository_side_rule_requires_a_stamp() {
    let comment = fleet(
        "2026-10-12T01:00:00Z",
        &format!("Reviewed.\nreviewer: pulp-review\nverdict: APPROVE head:{HEAD}"),
    );
    let mut policy = by_default("danielraffel/tartci");
    policy.signers = Some(vec!["pulp-review".to_owned()]);
    super::with_host_sessions(None, || {
        assert_eq!(super::app_approval_refusal(&comment, &policy), None);
        policy.signer_source = super::SignerSource::Base;
        assert_eq!(
            super::app_approval_refusal(&comment, &policy).as_deref(),
            Some("it has no `ghapp` session stamp")
        );
    });
}

#[test]
fn a_base_signer_identity_binding_rejects_wrong_host_or_agent() {
    let table: toml::Table = "[auto_merge]\nreviewer_signers = [\"codex-review\"]\n\
         [auto_merge.reviewer_signer_identities]\n\
         codex-review = [\"Daniels-Mac-Studio-m3 agent:codex-reviewer\"]\n"
        .parse()
        .expect("toml");
    let mut policy = ApprovalPolicy::from_table(&table);
    policy.signer_source = super::SignerSource::Base;
    let head = "a".repeat(40);
    for (stamp, allowed) in [
        (
            "<!-- session: Daniels-Mac-Studio-m3/rotating agent: codex-reviewer -->",
            true,
        ),
        (
            "<!-- session: Daniels-M5-Studio/rotating agent: codex-reviewer -->",
            false,
        ),
        ("<!-- session: Daniels-Mac-Studio-m3/rotating -->", false),
    ] {
        let comment = fleet(
            "2026-10-18T23:33:31Z",
            &format!("reviewer: codex-review\n{stamp}\nverdict: APPROVE head:{head}"),
        );
        assert_eq!(
            super::app_approval_refusal(&comment, &policy).is_none(),
            allowed,
            "{stamp}"
        );
    }
}

/// pulp#11407: the authoring Codex session approved its own head (comment
/// 6568210591), signed `reviewer: pulp-review` and stamped `agent:
/// pulp-review` under its own session, and the `review-verdict` status
/// counted it. A signer line and an agent id are text any lane can write; a
/// reviewer run's session id is minted for that run. With the base listing
/// the reviewer runs' session globs, only such a run's APPROVE counts, under
/// the host rule and the repository-side rule alike. A HOLD from any session
/// still holds the head.
#[test]
fn pulp_11407s_author_lane_approve_is_refused_where_the_base_lists_reviewer_sessions() {
    let author = record_from("pulp-11407-author-lane-approve.json");
    let head = marker_head(&author);
    assert_eq!(head, "25ee078ece3441cce0cae581ef5e7b4b7510c9c0");
    let table: toml::Table = "[auto_merge]\n\
         reviewer_signers = [\"pulp-review\", \"infra-review2\"]\n\
         reviewer_stamp_sessions = [\"fleet-pass-reviewer-*\"]\n"
        .parse()
        .expect("toml");
    let mut policy = ApprovalPolicy::from_table_for_repo(&table, "Generous-Corp/pulp", true);
    assert_eq!(
        policy.stamp_sessions.as_deref(),
        Some(["fleet-pass-reviewer-*".to_owned()].as_slice())
    );
    // The standing reviewer run's APPROVE of the same head (comment 6568664369).
    let reviewer = fleet(
        "2026-11-02T03:55:50Z",
        &format!(
            "Reviewed exact head {head}.\n\nreviewer: pulp-review\n\
             session: pulp-review (team-lead team, agent pulp-review, host m3)\n\
             <!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-Daniels-Mac-Studio-m3-20261102T033922Z-92868 agent: pulp-review -->\n\
             verdict: APPROVE head:{head}\n"
        ),
    );
    let mut hold = author.clone();
    hold["id"] = json!(6_568_210_592_u64);
    hold["at"] = json!("2026-11-02T04:00:00Z");
    hold["body"] = json!(
        author["body"]
            .as_str()
            .expect("body")
            .replace("verdict: APPROVE", "verdict: HOLD")
    );
    super::with_host_sessions(None, || {
        for source in [super::SignerSource::Host, super::SignerSource::Base] {
            policy.signer_source = source;
            assert!(
                !gate_on(&policy, &head, std::slice::from_ref(&author)).allows(),
                "{source:?}"
            );
            assert_eq!(
                super::app_approval_refusal_reason(&author, &policy).map(|(token, _)| token),
                Some("unlisted_stamp_session"),
                "{source:?}"
            );
            assert_eq!(
                super::verdict_audit_events(
                    &head,
                    &[],
                    std::slice::from_ref(&author),
                    &policy,
                    None
                ),
                vec![
                    "excluded_app_approval:its stamp session \
                     01a18030-f638-7010-94b9-2198e940232f is not one of the base's \
                     `reviewer_stamp_sessions` (fleet-pass-reviewer-*)"
                        .to_owned()
                ],
                "{source:?}"
            );
            // Control: the reviewer run's APPROVE counts.
            assert!(
                gate_on(&policy, &head, std::slice::from_ref(&reviewer)).allows(),
                "{source:?}"
            );
            // A HOLD never needs a listed session: the author lane's holds the head.
            let gate = gate_on(&policy, &head, &[reviewer.clone(), hold.clone()]);
            assert!(!gate.allows(), "{source:?}");
            assert!(
                super::verdict_audit_events(
                    &head,
                    &[],
                    &[reviewer.clone(), hold.clone()],
                    &policy,
                    None
                )
                .iter()
                .any(|event| event.starts_with("head_held:")),
                "{source:?}"
            );
        }
        // With no list on the base, the rule is off and the author lane's
        // APPROVE counts: what the status did on pulp#11407.
        policy.stamp_sessions = None;
        assert!(gate_on(&policy, &head, std::slice::from_ref(&author)).allows());
    });
}

/// `reviewer_stamp_sessions` matches the stamp's session by the carry glob
/// (`*` within a segment) without case, and an exact session id lists as
/// itself. A stamp with no session cannot match any list.
#[test]
fn reviewer_stamp_sessions_match_the_stamped_session_by_glob() {
    let table: toml::Table = "[auto_merge]\n\
         reviewer_signers = [\"pulp-review\"]\n\
         reviewer_stamp_sessions = [\"Fleet-Pass-Reviewer-*\", \"08fb81d8-38a3-4b20-8bcc-c34ba2a66ffb\"]\n"
        .parse()
        .expect("toml");
    let mut policy = ApprovalPolicy::from_table(&table);
    policy.signer_source = super::SignerSource::Base;
    for (stamp, allowed) in [
        (
            "<!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-Daniels-Mac-Studio-m3-20261102T033922Z-92868 -->",
            true,
        ),
        (
            "<!-- session: Daniels-M5-Studio/FLEET-PASS-REVIEWER-m5-1 agent: pulp-review -->",
            true,
        ),
        (
            "<!-- session: Daniels-Mac-Studio-m3/08fb81d8-38a3-4b20-8bcc-c34ba2a66ffb -->",
            true,
        ),
        (
            "<!-- session: Daniels-Mac-Studio-m3/fleet-pass-repair-Daniels-Mac-Studio-m3-20261102T033922Z-1 -->",
            false,
        ),
        (
            "<!-- session: Daniels-Mac-Studio-m3/737146e7-1497-4dda-b178-f95c88c28b91 agent: pulp-review -->",
            false,
        ),
        ("", false),
    ] {
        let comment = fleet(
            "2026-11-02T03:55:50Z",
            &format!("reviewer: pulp-review\n{stamp}\nverdict: APPROVE head:{HEAD}"),
        );
        assert_eq!(
            super::app_approval_refusal(&comment, &policy).is_none(),
            allowed,
            "{stamp}"
        );
    }
}

/// An empty or malformed `reviewer_stamp_sessions` is an unreadable policy,
/// not a list that admits nobody or one that is silently ignored.
#[test]
fn reviewer_stamp_sessions_must_be_a_non_empty_list_of_globs() {
    let parse =
        |body: &str| -> toml::Table { format!("[auto_merge]\n{body}\n").parse().expect("toml") };
    assert!(super::stamp_sessions_shape(&parse("queue = true")).is_ok());
    assert!(super::stamp_sessions_shape(&parse("reviewer_stamp_sessions = [\"a-*\"]")).is_ok());
    for bad in [
        "reviewer_stamp_sessions = []",
        "reviewer_stamp_sessions = \"a-*\"",
        "reviewer_stamp_sessions = [\"\"]",
        "reviewer_stamp_sessions = [\" \"]",
        "reviewer_stamp_sessions = [1]",
    ] {
        assert!(super::stamp_sessions_shape(&parse(bad)).is_err(), "{bad}");
    }
    super::with_host_review_default(true, || {
        let empty = |argv: &[String]| -> Result<String, String> {
            let joined = argv.join(" ");
            if joined.contains("contents/.shipyard/config.toml") {
                Ok("[auto_merge]\nreviewer_stamp_sessions = []\n".to_owned())
            } else if joined.contains("/branches/") {
                Ok("main\n".to_owned())
            } else {
                Err(format!("unexpected: {joined}"))
            }
        };
        let error = super::read_policy_required(&empty, "Generous-Corp/pulp", "main")
            .expect_err("an empty list is unreadable");
        let detail = String::from(error);
        assert!(
            detail.contains("reviewer_stamp_sessions must be a non-empty list of session globs"),
            "{detail}"
        );
    });
}

/// Every line boundary Python's `str.splitlines` knows ends a verdict line
/// here too, so this gate, the queue-arm guard and the verdict stamper read
/// the same verdict (Shipyard#881 review: a `\r\n` ending once split them).
#[test]
fn a_verdict_line_ends_where_the_python_readers_end_it() {
    let head = "a".repeat(40);
    for ending in [
        "\r\n",
        "\r",
        "\u{2028}",
        "\u{2029}",
        "\u{0c}",
        "\u{0b}",
        "\u{85}",
        "\u{1e}",
        "\n\r\n \r\n",
    ] {
        assert_eq!(
            super::marker_verdict(&format!("verdict: APPROVE head:{head}{ending}")),
            Some((super::Verdict::Approve, head.clone())),
            "{ending:?}"
        );
        assert_eq!(
            super::marker_verdict(&format!("x{ending}verdict: HOLD head:{head}{ending}")),
            Some((super::Verdict::Hold, head.clone())),
            "{ending:?}"
        );
        assert_eq!(
            super::marker_verdict(&format!("verdict: APPROVE head:{head}{ending}then prose")),
            None,
            "{ending:?}"
        );
    }
}

/// The adversary's ruling marker, `adversarial-ruling: OK|FIX-FIRST|BLOCK
/// head:<sha>`, is stamped like a verdict (so must-review can trust who ruled)
/// and is a verdict to nothing: this twin and the Python guard's
/// `marker_verdict` both read `None` from it, stamped or bare, whatever the
/// line ending, so no ruling approves or holds a head.
#[test]
fn an_adversarial_ruling_is_never_a_verdict() {
    let head = "a".repeat(40);
    for ruling in ["OK", "FIX-FIRST", "BLOCK"] {
        for ending in ["\n", "\r\n", "\r", "\u{2028}", ""] {
            for body in [
                format!("adversarial-ruling: {ruling} head:{head}{ending}"),
                format!(
                    "Adversarial review: {ruling} head {head}\n\nNo open finding is a defect.\n\n\
                     reviewer: infra-review2\n\
                     <!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-adversarial-1 \
                     agent: infra-review2 -->\n\
                     adversarial-ruling: {ruling} head:{head}{ending}"
                ),
                format!(
                    "verdict: APPROVE head:{head}\nadversarial-ruling: {ruling} head:{head}{ending}"
                ),
            ] {
                assert_eq!(super::marker_verdict(&body), None, "{body:?}");
                assert_eq!(super::verdict_line(&body), None, "{body:?}");
                assert!(!super::marker_names_head(&body, &head), "{body:?}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Carry guardrails (the twin of the Python guard's carry_excluded,
// carry_limits and MAX_CARRY_MERGES).
// ---------------------------------------------------------------------------

#[test]
fn glob_match_treats_double_star_as_whole_segments() {
    use super::glob_match;
    assert!(glob_match(
        ".github/workflows/**",
        ".github/workflows/ci.yml"
    ));
    assert!(glob_match(
        ".github/workflows/**",
        ".github/workflows/sub/ci.yml"
    ));
    assert!(!glob_match(".github/workflows/**", ".github/ci.yml"));
    assert!(glob_match(
        "scripts/ghapp*",
        "scripts/ghapp_queue_arm_guard.py"
    ));
    assert!(!glob_match("scripts/ghapp*", "scripts/sub/ghapp.py"));
    assert!(glob_match("**/*signing*", "tools/release/signing.sh"));
    assert!(glob_match("**/*signing*", "signing.toml"));
    assert!(glob_match("tools/ci/**", "tools/ci/a/b.sh"));
    assert!(glob_match("src/head_approval?rs", "src/head_approval.rs"));
    assert!(!glob_match("tools/ci/**", "tools/cid/run.sh"));
}

#[test]
fn every_default_exclusion_names_the_paths_it_means() {
    let defaults = super::ApprovalPolicy::default().carry_excluded_paths();
    for path in [
        ".github/workflows/build.yml",
        ".agents/contract.toml",
        ".shipyard/config.toml",
        ".shipyard/changed-surface-families.toml",
        "tools/ci/run_gate.py",
        "scripts/ghapp_queue_arm_guard.py",
        "src/head_approval.rs",
        "src/head_approval/rebase.rs",
        "src/queue_arm_gate.rs",
        "src/auto_arm.rs",
        "release-please-config.json",
        "tools/release/codesign.sh",
    ] {
        assert!(
            super::carry_excluded([path], &defaults).is_some(),
            "{path} should never carry"
        );
    }
    assert_eq!(
        super::carry_excluded(["src/lib.rs", "docs/x.md"], &defaults),
        None
    );
}

#[test]
fn the_base_config_replaces_the_excluded_paths() {
    let table: toml::Table = "[auto_merge]\ncarry_excluded_paths = [\"docs/**\"]\n"
        .parse()
        .expect("toml");
    assert_eq!(
        super::ApprovalPolicy::from_table(&table).carry_excluded_paths(),
        vec!["docs/**".to_owned()]
    );
    // Not a list of globs: no carry at all.
    let table: toml::Table = "[auto_merge]\ncarry_excluded_paths = \"docs\"\n"
        .parse()
        .expect("toml");
    assert_eq!(
        super::ApprovalPolicy::from_table(&table).carry_excluded_paths(),
        vec!["**".to_owned()]
    );
}

fn carry_policy(config: &str) -> Vec<String> {
    let table: toml::Table = format!("[auto_merge]\n{config}\n").parse().expect("toml");
    super::ApprovalPolicy::from_table(&table).carry_excluded_paths()
}

fn carries(path: &str, excluded: &[String]) -> bool {
    super::carry_excluded([path], excluded).is_none()
}

#[test]
fn extra_carry_exclusions_add_to_the_defaults_and_to_a_replaced_list() {
    let extra = carry_policy("carry_excluded_paths_extra = [\"docs/**\"]");
    assert!(!carries("docs/x.md", &extra));
    // The defaults still hold.
    assert!(!carries(".github/workflows/ci.yml", &extra));
    // Control: without the extra glob the same path carries.
    assert!(carries(
        "docs/x.md",
        &carry_policy("carry_excluded_paths_extra = []")
    ));
    let replaced =
        carry_policy("carry_excluded_paths = [\"a/**\"]\ncarry_excluded_paths_extra = [\"b/**\"]");
    assert_eq!(replaced, vec!["a/**".to_owned(), "b/**".to_owned()]);
    // The replace list still replaces: a default path now carries.
    assert!(carries(".github/workflows/ci.yml", &replaced));
}

#[test]
fn an_allow_reincludes_a_default_path_and_nothing_else() {
    let allowed = carry_policy(
        "carry_excluded_paths_allow = [\".shipyard/notes/**\", \"release-please-config.json\"]",
    );
    assert!(carries(".shipyard/notes/a.toml", &allowed));
    assert!(carries("release-please-config.json", &allowed));
    // Neighbours stay excluded.
    assert!(!carries(".shipyard/config.toml", &allowed));
    assert!(!carries(".shipyard/other.toml", &allowed));
    assert!(!carries(".release-please-manifest.json", &allowed));
    // A signing name under an allowed directory stays excluded at match time.
    assert!(!carries(".shipyard/notes/signing.toml", &allowed));
    // Control: without the allow the same paths never carry.
    let defaults = super::ApprovalPolicy::default().carry_excluded_paths();
    assert!(!carries(".shipyard/notes/a.toml", &defaults));
    assert!(!carries("release-please-config.json", &defaults));
}

#[test]
fn a_refused_allow_turns_every_carry_off() {
    for (entry, why) in [
        (".github/workflows/ci.yml", "overlaps .github/workflows/**"),
        (".github/workflows/**", "overlaps .github/workflows/**"),
        ("tools/ci/run.sh", "overlaps tools/ci/**"),
        ("tools/ci/sub/**", "overlaps tools/ci/**"),
        (
            "scripts/ghapp_queue_arm_guard.py",
            "overlaps scripts/ghapp*",
        ),
        ("src/auto_arm/**", "overlaps src/auto_arm"),
        ("tools/release/codesign.sh", "overlaps **/*codesign*"),
        ("x/notarize.sh", "overlaps **/*notariz*"),
        (".shipyard/**", "overlaps .shipyard/config.toml"),
        (".shipyard/config.toml", "overlaps .shipyard/config.toml"),
        (".agents/contract.toml", "overlaps .agents/contract.toml"),
        ("docs/x.md", "is not under a default"),
        ("src/lib.rs", "is not under a default"),
        (".shipyard/*.toml", "is not a repository path"),
        (".shipyard/../tools/ci/run.sh", "is not a repository path"),
        ("/.shipyard/a", "is not a repository path"),
    ] {
        let error = super::carry_allow_error(entry).unwrap_or_default();
        assert!(error.contains(why), "{entry}: {error:?}");
        let table: toml::Table =
            format!("[auto_merge]\ncarry_excluded_paths_allow = [{entry:?}]\n")
                .parse()
                .expect("toml");
        let section = table["auto_merge"].as_table().expect("table");
        assert!(
            super::carry_paths(section)
                .expect_err("refused")
                .contains(entry),
            "{entry}"
        );
        assert_eq!(
            carry_policy(&format!("carry_excluded_paths_allow = [{entry:?}]")),
            vec!["**".to_owned()],
            "{entry}"
        );
    }
    // Control: an allowed default path is accepted.
    assert_eq!(super::carry_allow_error(".shipyard/notes/a.toml"), None);
    assert_eq!(
        super::carry_allow_error(".release-please-manifest.json"),
        None
    );
}

#[test]
fn a_bang_outside_the_allow_list_or_a_non_list_turns_every_carry_off() {
    for config in [
        "carry_excluded_paths = [\"!tools/ci/**\"]",
        "carry_excluded_paths_extra = [\"!tools/ci/**\"]",
        "carry_excluded_paths_extra = \"docs/**\"",
        "carry_excluded_paths_allow = \".shipyard/notes/**\"",
    ] {
        assert_eq!(carry_policy(config), vec!["**".to_owned()], "{config}");
    }
    // Control: the same globs, well formed, are read.
    assert!(carries(
        ".shipyard/notes/a",
        &carry_policy("carry_excluded_paths_allow = [\".shipyard/notes/**\"]")
    ));
}

#[test]
fn a_protected_path_never_carries_even_when_a_replaced_list_allows_it() {
    // A protected path a `!` entry names stays excluded whenever a glob
    // excludes it.
    let excluded = vec!["tools/**".to_owned(), "!tools/ci/run.sh".to_owned()];
    assert!(!carries("tools/ci/run.sh", &excluded));
    // Control: an unprotected path the `!` names carries.
    let excluded = vec!["tools/**".to_owned(), "!tools/x.sh".to_owned()];
    assert!(carries("tools/x.sh", &excluded));
}

/// A pull request that changes an excluded path never carries, even over an
/// honest merge; the same merge carries when nothing it changes is excluded.
#[test]
fn a_merge_carry_refuses_a_pull_request_touching_an_excluded_path() {
    let history = History::new(false);
    let head = history.merge(|_| {});
    let refused = history
        .carry_record(&head, &["guard.c".to_owned()])
        .expect_err("refused");
    assert!(
        refused.contains("it changes guard.c (guard.c)"),
        "{refused}"
    );
    let carried = history
        .carry_record(
            &head,
            &super::ApprovalPolicy::default().carry_excluded_paths(),
        )
        .expect("carries");
    assert_eq!(carried.merges, 1);
    assert_ne!(carried.old_base, carried.new_base);
}

/// pulp 13540: the pull request carried a sibling's commit. After the approval
/// carried across a merge of the base, the base landed that sibling, so the
/// live branch had two merge bases with the head and a three-dot listing
/// against it saw a different file set. The head did not move, so the carry
/// must still hold.
#[test]
fn a_merge_carry_holds_after_the_base_lands_a_commit_the_pr_shares() {
    let mut history = History::new(false);
    let base0 = history.git(&["rev-parse", "main~1"]);
    history.git(&["checkout", "-q", "-b", "sibling", &base0]);
    history.write("sib.txt", b"sibling\n");
    history.git(&["add", "sib.txt"]);
    history.git(&["commit", "-qm", "sibling change"]);
    history.git(&["checkout", "-q", "-B", "pr", "sibling"]);
    let approved = history.approved.clone();
    history.git(&["cherry-pick", &approved]);
    history.approved = history.git(&["rev-parse", "HEAD"]);
    let head = history.merge(|_| {});
    let excluded = super::ApprovalPolicy::default().carry_excluded_paths();
    // Control: the carry holds before the base lands the sibling.
    assert_eq!(
        history.carry_record(&head, &excluded).map(|c| c.merges),
        Ok(1)
    );
    history.git(&["checkout", "-q", "main"]);
    history.git(&[
        "merge",
        "-q",
        "--no-ff",
        "-m",
        "Merge the sibling",
        "sibling",
    ]);
    let merge_bases = history.git(&["merge-base", "--all", "main", &head]);
    assert_eq!(
        merge_bases.lines().count(),
        2,
        "the scenario needs two merge bases"
    );
    assert_eq!(
        history.carry_record(&head, &excluded).map(|c| c.merges),
        Ok(1)
    );
}

/// The newest merge merges the base commit the pull request forked from, older
/// than what an earlier merge brought in, and keeps the approved tree: the head
/// drops other.txt, which the base added. Listed against that old commit, the
/// approved head and this one change the same file, so the walk must refuse.
#[test]
fn a_newest_merge_of_an_older_base_commit_needs_a_new_verdict() {
    let history = History::new(false);
    let fork = history.git(&["rev-parse", "main~1"]);
    let newer = history.git(&["rev-parse", "main"]);
    let honest = history.merge(|_| {});
    let tree = history.git(&["rev-parse", &format!("{}^{{tree}}", history.approved)]);
    let head = history.git(&[
        "commit-tree",
        &tree,
        "-p",
        &honest,
        "-p",
        &fork,
        "-m",
        "Merge main",
    ]);
    assert!(
        !history
            .git(&["ls-tree", "--name-only", &head])
            .contains("other.txt")
    );
    let excluded = super::ApprovalPolicy::default().carry_excluded_paths();
    let refused = history.carry_record(&head, &excluded).expect_err("refused");
    let expected = format!(
        "merged parent {} is not an ancestor of {}",
        &newer[..12],
        &fork[..12]
    );
    assert!(refused.contains(&expected), "{refused}");
}

#[test]
fn sequential_merges_of_newer_base_commits_carry() {
    let history = History::new(false);
    history.edit_base_line(50);
    history.merge(|_| {});
    let head = history.merge_again(0);
    let excluded = super::ApprovalPolicy::default().carry_excluded_paths();
    assert_eq!(
        history.carry_record(&head, &excluded).map(|c| c.merges),
        Ok(2)
    );
}

#[test]
fn an_approval_carries_across_at_most_three_base_merges() {
    let history = History::new(false);
    let mut heads = vec![history.merge(|_| {})];
    for n in 0..3 {
        heads.push(history.merge_again(n));
    }
    let excluded = super::ApprovalPolicy::default().carry_excluded_paths();
    assert_eq!(
        history
            .carry_record(&heads[2], &excluded)
            .map(|carry| carry.merges),
        Ok(3)
    );
    let refused = history
        .carry_record(&heads[3], &excluded)
        .expect_err("refused");
    assert!(refused.contains("more than 3 base merges"), "{refused}");
}

fn limits_input<'a>(
    comments: &'a [Value],
    policy: &'a super::ApprovalPolicy,
) -> super::CarryInput<'a> {
    super::CarryInput {
        repo: "danielraffel/tartci",
        pr: 7,
        head: HEAD,
        reviews: &[],
        comments,
        policy,
        author: Some("someone-else"),
    }
}

/// `carry: no` in the deciding APPROVE, or a verdict older than 48h, keeps
/// the approval to its exact head; a plain recent APPROVE carries.
#[test]
fn carry_no_or_an_old_verdict_keeps_an_approval_to_its_exact_head() {
    const FROM: &str = "1111111111111111111111111111111111111111";
    let policy = required(&["reviewer"]);
    let now = chrono::DateTime::parse_from_rfc3339("2026-10-26T12:00:00Z")
        .expect("time")
        .with_timezone(&chrono::Utc);
    let approve = |at: &str, body: &str| {
        json!({"login": "reviewer", "type": "User", "association": "MEMBER", "at": at,
               "body": format!("{body}verdict: APPROVE head:{FROM}")})
    };
    let limits =
        |comments: &[Value]| super::carry_limits(FROM, &limits_input(comments, &policy), now);
    assert_eq!(
        limits(&[approve("2026-10-26T10:00:00Z", "Looks good.\n")]),
        None
    );
    assert_eq!(
        limits(&[approve("2026-10-26T10:00:00Z", "Looks good.\ncarry: no\n")]),
        Some("its verdict says `carry: no`".to_owned())
    );
    assert_eq!(
        limits(&[approve("2026-10-26T10:00:00Z", "  Carry :NO \n")]),
        Some("its verdict says `carry: no`".to_owned())
    );
    assert!(
        limits(&[approve("2026-10-24T11:59:00Z", "")])
            .is_some_and(|why| why.contains("older than 48h"))
    );
    assert_eq!(limits(&[approve("2026-10-24T12:01:00Z", "")]), None);
}

/// The evaluation itself honours `carry: no`: the same honest merge carries
/// without the line and not with it.
#[test]
fn carry_no_in_the_approve_stops_the_merge_carry() {
    let mut history = History::new(false);
    let head = history.merge(|_| {});
    assert!(matches!(
        history.gate(&head),
        HeadGate::Approved {
            approval: Approval::Carried { .. }
        }
    ));
    history.verdict_note = "Reviewed.\ncarry: no\n";
    assert!(matches!(history.gate(&head), HeadGate::NotApproved { .. }));
}

#[test]
fn merge_only_carry_records_a_sha256_diff_digest_and_refuses_modified_heads() {
    let history = History::new(false);
    let clean = history.merge(|_| {});
    let record = history
        .carry_record(
            &clean,
            &super::ApprovalPolicy::default().carry_excluded_paths(),
        )
        .expect("clean merge carries");
    assert_eq!(record.old_diff_sha256.len(), 64);
    assert_eq!(record.new_diff_sha256.len(), 64);
    assert_eq!(record.old_diff_sha256, record.new_diff_sha256);

    let modified = history.merge(|history| history.write("feature.txt", b"changed after review\n"));
    let refusal = history.refusal(&modified);
    assert!(refusal.contains("feature.txt"), "{refusal}");
}

#[test]
fn merge_only_carry_disabled_is_a_negative_control() {
    let history = History::new(false);
    let head = history.merge(|_| {});
    let mut policy = by_default("danielraffel/tartci");
    policy.merge_carry = false;
    let gate = history
        .mirrored(|| {
            super::evaluate_with_policy_for_author(
                &|args: &[String]| history.gh(args),
                "danielraffel/tartci",
                7,
                &head,
                &policy,
                &empty_queue(&head),
                None,
            )
        })
        .expect("readable");
    assert!(matches!(gate, HeadGate::NotApproved { .. }));
}

/// The rebase carry refuses an excluded path too, before reading anything
/// else about the rebase.
#[test]
fn a_rebase_carry_refuses_a_pull_request_touching_an_excluded_path() {
    let history = History::new(false);
    let head = history.rebase(|history| history.write("more.txt", b"more base\n"), |_| {});
    let refused = super::rebase_carry(
        &|args: &[String]| history.gh(args),
        "danielraffel/tartci",
        7,
        &history.approved,
        &head,
        &["guard.c".to_owned()],
        Some(&history.review_base()),
    )
    .expect_err("refused");
    assert!(
        refused.contains("it changes guard.c (guard.c)"),
        "{refused}"
    );
}

// ---------------------------------------------------------------------------
// The merge-only carry's merge base must be on the base's first-parent
// history (mirror::check_carry).
// ---------------------------------------------------------------------------

/// The pull request is built on an unlanded sibling that adds the guard line,
/// and reverts it: against the base at review time it shows only
/// feature.txt. The sibling then lands by a merge commit, the merge base moves
/// to the sibling, and every listing drops the revert, so merging the base
/// would land the guard's removal unreviewed.
#[test]
fn a_revert_of_a_sibling_that_lands_by_a_merge_commit_does_not_carry() {
    let history = History::absorbed(true);
    let reviewed = history.git(&[
        "diff",
        "--name-only",
        &format!("main~1...{}", history.approved),
    ]);
    assert_eq!(reviewed, "feature.txt");
    let head = history.merge(|_| {});
    assert!(
        !history
            .git(&["show", &format!("{head}:guard.c")])
            .contains("authorized")
    );
    assert!(
        history
            .git(&["show", "main:guard.c"])
            .contains("authorized")
    );
    assert!(matches!(history.gate(&head), HeadGate::NotApproved { .. }));
    let refused = history.refusal(&head);
    assert!(refused.contains("first-parent history"), "{refused}");

    history.edit_base_line(50);
    let refused = history.refusal(&history.merge(|_| {}));
    assert!(
        refused.contains("the merge-tree rule:") && refused.contains("first-parent history"),
        "{refused}"
    );
}

/// The honest stacked case pays for the rule: its merge base is the landed
/// parent's own commit, off the base's first-parent history.
#[test]
fn a_stacked_pull_request_whose_parent_lands_by_a_merge_commit_does_not_carry() {
    let history = History::absorbed(false);
    let head = history.merge(|_| {});
    let refused = history.refusal(&head);
    assert!(refused.contains("first-parent history"), "{refused}");
}

#[test]
fn a_carry_whose_merge_base_cannot_be_checked_is_refused() {
    let history = History::new(false);
    history.edit_base_line(50);
    let head = history.merge(|_| {});
    let excluded = super::ApprovalPolicy::default().carry_excluded_paths();
    // Control: the same merge carries.
    assert_eq!(
        history.carry_record(&head, &excluded).map(|c| c.merges),
        Ok(1)
    );
    let read = |remote: Option<&str>| {
        let run = || {
            super::merge_only_carry_record(
                &|args: &[String]| history.gh(args),
                "danielraffel/tartci",
                7,
                &history.approved,
                &head,
                &excluded,
                Some(&history.review_base()),
            )
        };
        match remote {
            Some(remote) => {
                let mirrors = tempfile::tempdir().expect("tempdir");
                super::mirror::with_mirror(mirrors.path(), remote, run)
            }
            None => run(),
        }
    };
    for (remote, expected) in [
        (Some("/nonexistent/remote"), "cannot fetch the commits"),
        (None, "is off"),
    ] {
        let refused = read(remote).expect_err("refused");
        assert!(
            refused.contains("the merge-tree rule: its merge base cannot be checked")
                && refused.contains(expected),
            "{refused}"
        );
    }
    let tip = history.git(&["rev-parse", "main"]);
    let why =
        super::mirror::merge_tree(history.dir.path(), &history.approved, &tip, &"f".repeat(40))
            .expect_err("missing head");
    assert!(
        why.contains("cannot read") && why.contains("'s tree"),
        "{why}"
    );
}

/// One way to tamper with a carry mirror, and the refusal it draws.
type Tamper<'a> = (&'a str, Box<dyn Fn() + 'a>);

/// The check trusts the mirror's history, so state it never writes (grafts,
/// replace refs, a foreign config key) stops it.
#[test]
fn a_tampered_mirror_is_refused() {
    let history = History::new(false);
    let head = history.merge(|_| {});
    let excluded = super::ApprovalPolicy::default().carry_excluded_paths();
    let mirror = history.mirrors.path().join("danielraffel/tartci.git");
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&mirror)
            .args(args)
            .output()
            .expect("git runs")
            .status;
        assert!(status.success(), "git {args:?}");
    };
    let approved = history.approved.clone();
    let tampers: [Tamper<'_>; 3] = [
        (
            "the mirror holds info/grafts",
            Box::new(|| {
                std::fs::create_dir_all(mirror.join("info")).expect("info");
                std::fs::write(mirror.join("info/grafts"), format!("{approved}\n")).expect("graft");
            }),
        ),
        (
            "the mirror holds replace refs",
            Box::new(|| git(&["update-ref", &format!("refs/replace/{approved}"), &head])),
        ),
        (
            "which the carry check never writes",
            Box::new(|| git(&["config", "core.hooksPath", "/tmp"])),
        ),
    ];
    for (expected, tamper) in tampers {
        let _ = std::fs::remove_dir_all(history.mirrors.path().join("danielraffel"));
        assert_eq!(
            history.carry_record(&head, &excluded).map(|c| c.merges),
            Ok(1)
        );
        tamper();
        let refused = history.carry_record(&head, &excluded).expect_err("refused");
        assert!(refused.contains(expected), "{expected}: {refused}");
    }
}

/// A merge whose merged parent is the landed sibling's own tip, not an update
/// of the base: on the sibling's own first-parent history every merge base
/// sits, so the history must be read from the base tip.
#[test]
fn a_merge_of_a_landed_siblings_tip_does_not_carry() {
    let history = History::absorbed(true);
    let sibling = history.git(&["rev-parse", "sibling"]);
    let tree = history.git(&["rev-parse", &format!("{}^{{tree}}", history.approved)]);
    let head = history.git(&[
        "commit-tree",
        &tree,
        "-p",
        &history.approved,
        "-p",
        &sibling,
        "-m",
        "Merge branch 'main' into pr",
    ]);
    assert!(
        !history
            .git(&["show", &format!("{head}:guard.c")])
            .contains("authorized")
    );
    let excluded = super::ApprovalPolicy::default().carry_excluded_paths();
    let refused = history.carry_record(&head, &excluded).expect_err("refused");
    let expected = format!(
        "merged parent {} is not on main's first-parent history",
        &sibling[..12]
    );
    assert!(refused.contains(&expected), "{refused}");
}

/// The sibling adds the guard (S1) and then changes other.txt (S2); the pull
/// request is built on S1, reverts it and adds feature.txt. After the sibling
/// lands by a merge commit, the head merges S2: the merge base S1 is on S2's
/// own first-parent history, but neither is on the base's.
#[test]
fn a_merge_of_a_landed_siblings_later_commit_does_not_carry() {
    let history = History::absorbed_with(true, true);
    let s2 = history.git(&["rev-parse", "sibling"]);
    let s1 = history.git(&["rev-parse", "sibling~1"]);
    assert_eq!(history.git(&["merge-base", &history.approved, &s2]), s1);
    history.git(&["checkout", "-q", "-B", "head", &history.approved]);
    history.git(&[
        "merge",
        "-q",
        "--no-edit",
        "-m",
        "Merge branch 'main' into pr",
        &s2,
    ]);
    let head = history.git(&["rev-parse", "HEAD"]);
    assert!(
        !history
            .git(&["show", &format!("{head}:guard.c")])
            .contains("authorized")
    );
    let refused = history.refusal(&head);
    let expected = format!(
        "merged parent {} is not on main's first-parent history",
        &s2[..12]
    );
    assert!(refused.contains(&expected), "{refused}");
}

/// A criss-cross: the approved head and the base tip share two merge bases,
/// base1 on the base's first-parent history and a side commit off it. A check
/// of one merge base alone (base1, the newer) would carry.
#[test]
fn a_criss_cross_with_one_merge_base_off_the_first_parent_history_does_not_carry() {
    let mut history = History::new(false);
    let base0 = history.git(&["rev-parse", "main~1"]);
    let base1 = history.git(&["rev-parse", "main"]);
    // The side commit is older than base1, so a lone `git merge-base` names
    // base1, the merge base that is on the first-parent history. It changes
    // no file, so the files the pull request changes stay the same.
    history.git(&["checkout", "-q", "-b", "side", &base0]);
    let committed = std::process::Command::new("git")
        .args(["commit", "-q", "--allow-empty", "-m", "side"])
        .env("GIT_AUTHOR_DATE", "2001-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2001-01-01T00:00:00Z")
        .current_dir(history.dir.path())
        .status()
        .expect("git runs");
    assert!(committed.success());
    let side = history.git(&["rev-parse", "HEAD"]);
    history.git(&["checkout", "-q", "main"]);
    history.git(&["merge", "-q", "--no-ff", "-m", "Merge side", "side"]);
    history.git(&["checkout", "-q", "-B", "pr", &history.approved]);
    history.git(&["merge", "-q", "--no-edit", "-m", "Merge base1", &base1]);
    history.git(&["merge", "-q", "--no-edit", "-m", "Merge side", &side]);
    history.approved = history.git(&["rev-parse", "HEAD"]);
    let mut merge_bases: Vec<String> = history
        .git(&["merge-base", "--all", &history.approved, "main"])
        .lines()
        .map(str::to_owned)
        .collect();
    merge_bases.sort();
    let mut wanted = vec![base1.clone(), side.clone()];
    wanted.sort();
    assert_eq!(merge_bases, wanted, "the scenario needs both merge bases");
    assert_eq!(
        history.git(&["merge-base", &history.approved, "main"]),
        base1,
        "a lone merge base must be the one on the first-parent history"
    );
    let head = history.merge(|_| {});
    let newest = history.git(&["rev-parse", "main"]);
    let why = super::mirror::merge_tree(history.dir.path(), &history.approved, &newest, &head)
        .expect_err("criss-cross");
    assert!(why.contains("have 2 merge bases, not one"), "{why}");
    let excluded = super::ApprovalPolicy::default().carry_excluded_paths();
    let refused = history.carry_record(&head, &excluded).expect_err("refused");
    let expected = format!(
        "the merge base {} of {}",
        &side[..12],
        &history.approved[..12]
    );
    assert!(
        refused.contains(&expected) && refused.contains("is not on main's first-parent history"),
        "{refused}"
    );
}

/// A commit-graph, a `commondir` or a whitespace-split config key steers what
/// the mirror's history means, so each refuses; a planted hook never runs.
#[cfg(unix)]
#[test]
fn a_mirror_steered_by_a_commit_graph_commondir_hook_or_odd_key_is_refused() {
    use std::os::unix::fs::PermissionsExt as _;
    let history = History::new(false);
    let head = history.merge(|_| {});
    let excluded = super::ApprovalPolicy::default().carry_excluded_paths();
    let mirror = history.mirrors.path().join("danielraffel/tartci.git");
    let fresh = || {
        let _ = std::fs::remove_dir_all(history.mirrors.path().join("danielraffel"));
        assert_eq!(
            history.carry_record(&head, &excluded).map(|c| c.merges),
            Ok(1)
        );
    };
    let tampers: [Tamper<'_>; 4] = [
        (
            "the mirror holds objects/info/commit-graph",
            Box::new(|| {
                std::fs::write(mirror.join("objects/info/commit-graph"), b"CGPH").expect("graph");
            }),
        ),
        (
            "the mirror holds objects/info/commit-graphs",
            Box::new(|| {
                std::fs::create_dir_all(mirror.join("objects/info/commit-graphs")).expect("graphs");
            }),
        ),
        (
            "the mirror holds commondir",
            Box::new(|| std::fs::write(mirror.join("commondir"), b".\n").expect("dir")),
        ),
        (
            "\"core.bare gc.auto\", which the carry check never writes",
            Box::new(|| {
                let status = std::process::Command::new("git")
                    .arg("-C")
                    .arg(&mirror)
                    .args(["config", "core.bare gc.auto", "0"])
                    .status()
                    .expect("git runs");
                assert!(status.success());
            }),
        ),
    ];
    for (expected, tamper) in tampers {
        fresh();
        tamper();
        let refused = history.carry_record(&head, &excluded).expect_err("refused");
        assert!(refused.contains(expected), "{expected}: {refused}");
    }
    // A hook the mirror holds never runs. The base moves on first, so the
    // fetch must update refs/carry/tip, which would run reference-transaction.
    fresh();
    history.git(&["checkout", "-q", "main"]);
    history.write("other.txt", b"unrelated again\n");
    history.git(&["commit", "-qam", "base again"]);
    history.git(&["checkout", "-q", "head"]);
    let marker = history.mirrors.path().join("hook-ran");
    let hook = mirror.join("hooks/reference-transaction");
    std::fs::create_dir_all(mirror.join("hooks")).expect("hooks");
    std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).expect("hook");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    assert_eq!(
        history.carry_record(&head, &excluded).map(|c| c.merges),
        Ok(1)
    );
    assert!(!marker.exists(), "the mirror's hook ran");
}

/// The lock is opened without following a symlink: a planted one refuses the
/// check and its target is never created.
#[cfg(unix)]
#[test]
fn a_symlinked_mirror_lock_is_refused_and_its_target_left_alone() {
    let history = History::new(false);
    let head = history.merge(|_| {});
    let excluded = super::ApprovalPolicy::default().carry_excluded_paths();
    let owner = history.mirrors.path().join("danielraffel");
    std::fs::create_dir(&owner).expect("owner");
    let target = history.mirrors.path().join("elsewhere");
    std::os::unix::fs::symlink(&target, owner.join("tartci.lock")).expect("symlink");
    let refused = history.carry_record(&head, &excluded).expect_err("refused");
    assert!(
        refused.contains("its merge base cannot be checked")
            && refused.contains("cannot lock the mirror"),
        "{refused}"
    );
    assert!(
        std::fs::symlink_metadata(&target).is_err(),
        "the target was created"
    );
}

/// A mirror root another user can write refuses before anything is written
/// under it.
#[cfg(unix)]
#[test]
fn a_group_writable_mirror_root_is_refused_before_any_write() {
    use std::os::unix::fs::PermissionsExt as _;
    let history = History::new(false);
    let head = history.merge(|_| {});
    let excluded = super::ApprovalPolicy::default().carry_excluded_paths();
    let root = history.mirrors.path();
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o770)).expect("chmod");
    let refused = history.carry_record(&head, &excluded).expect_err("refused");
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    assert!(
        refused.contains("its merge base cannot be checked")
            && refused.contains("is writable by another user"),
        "{refused}"
    );
    assert!(
        std::fs::read_dir(root).expect("root").next().is_none(),
        "something was written under the root"
    );
    // Control: the same root, owner-only, carries.
    assert_eq!(
        history.carry_record(&head, &excluded).map(|c| c.merges),
        Ok(1)
    );
}

/// Only a landing logs a carry: a dry evaluation (a read-only caller) judges
/// the same merge-only and rebase carries and leaves `carries.jsonl`
/// byte-identical; the same evaluation as a landing appends each.
#[test]
fn a_dry_evaluation_judges_carries_without_logging_them() {
    let guards = tempfile::tempdir().expect("guards");
    let log = guards.path().join("carries.jsonl");
    std::fs::write(&log, "{\"kind\":\"rebase\",\"earlier\":true}\n").expect("seed");
    let before = std::fs::read(&log).expect("log");
    let merged = History::new(false);
    let merge_head = merged.merge(|_| {});
    let overlapping = History::new(false);
    overlapping.edit_base_line(50);
    let tree_head = overlapping.merge(|_| {});
    let rebased = History::new(false);
    let rebase_head = rebased.rebase(|history| history.write("more.txt", b"more base\n"), |_| {});
    let evaluate = |history: &History, head: &str, dry_run: bool| {
        let mut policy = by_default("danielraffel/tartci");
        policy.rebase_carry = true;
        policy.dry_run = dry_run;
        history
            .mirrored(|| {
                super::with_guards_dir(guards.path(), || {
                    super::evaluate_with_policy_for_author(
                        &|args: &[String]| history.gh(args),
                        "danielraffel/tartci",
                        7,
                        head,
                        &policy,
                        &empty_queue(head),
                        None,
                    )
                })
            })
            .expect("readable")
    };
    for (history, head) in [
        (&merged, &merge_head),
        (&overlapping, &tree_head),
        (&rebased, &rebase_head),
    ] {
        assert!(matches!(
            evaluate(history, head, true),
            HeadGate::Approved {
                approval: Approval::Carried { .. }
            }
        ));
    }
    assert_eq!(std::fs::read(&log).expect("log"), before);
    evaluate(&merged, &merge_head, false);
    evaluate(&overlapping, &tree_head, false);
    evaluate(&rebased, &rebase_head, false);
    let rows: Vec<Value> = std::fs::read_to_string(&log)
        .expect("log")
        .lines()
        .map(|line| serde_json::from_str(line).expect("json"))
        .collect();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[1]["kind"], "merge");
    assert_eq!(rows[1]["rule"], "blob");
    assert!(rows[1].get("tree").is_none());
    assert!(rows[1].get("blob_refusal").is_none());
    assert_eq!(rows[2]["kind"], "merge");
    assert_eq!(rows[2]["rule"], "merge-tree");
    assert_eq!(
        rows[2]["tree"],
        overlapping.git(&["rev-parse", &format!("{tree_head}^{{tree}}")])
    );
    assert!(
        rows[2]["blob_refusal"]
            .as_str()
            .expect("blob refusal")
            .contains("is not the blob approved")
    );
    assert_eq!(rows[3]["kind"], "rebase");
}

#[test]
fn the_base_fleet_review_switch_requires_review_off_the_compiled_list() {
    let on: toml::Table = "[auto_merge]\nfleet_review_required = true\n"
        .parse()
        .expect("toml");
    for host_default in [false, true] {
        let policy =
            ApprovalPolicy::from_table_for_repo(&on, "danielraffel/not-listed", host_default);
        assert!(policy.required, "host_default={host_default}");
        assert!(
            policy.any_reviewer_but_author,
            "host_default={host_default}"
        );
    }
    let strict_off: toml::Table =
        "[auto_merge]\narm_requires_head_approval = false\nfleet_review_required = true\n"
            .parse()
            .expect("toml");
    assert!(
        ApprovalPolicy::from_table_for_repo(&strict_off, "danielraffel/not-listed", false).required
    );
    let strict_on: toml::Table = "[auto_merge]\narm_requires_head_approval = true\nreviewer_identities = [\"reviewer\"]\nfleet_review_required = true\n"
        .parse()
        .expect("toml");
    let policy = ApprovalPolicy::from_table_for_repo(&strict_on, "danielraffel/not-listed", false);
    assert!(policy.required);
    assert!(!policy.any_reviewer_but_author);
    assert_eq!(policy.reviewer_logins, ["reviewer"]);
    for silent in [
        "[auto_merge]\nfleet_review_required = false\n",
        "[auto_merge]\n",
    ] {
        let table: toml::Table = silent.parse().expect("toml");
        let policy = ApprovalPolicy::from_table_for_repo(&table, "danielraffel/not-listed", false);
        assert!(!policy.required, "{silent}");
        assert!(!policy.any_reviewer_but_author, "{silent}");
    }
}

#[test]
fn a_non_boolean_fleet_review_switch_is_refused() {
    for value in ["\"yes\"", "1", "[]"] {
        let table: toml::Table = format!("[auto_merge]\nfleet_review_required = {value}\n")
            .parse()
            .expect("toml");
        assert!(
            super::fleet_review_required_shape(&table).is_err(),
            "{value}"
        );
    }
    let table: toml::Table = "[auto_merge]\nfleet_review_required = true\n"
        .parse()
        .expect("toml");
    assert!(super::fleet_review_required_shape(&table).is_ok());
}

/// A string `"true"` (or any non-boolean) for `fleet_review_required` read
/// from the base is an unreadable policy, never a switch that reads as off.
#[test]
fn a_non_boolean_fleet_review_switch_on_the_base_is_unreadable() {
    super::with_host_review_default(true, || {
        let typo = |argv: &[String]| -> Result<String, String> {
            let joined = argv.join(" ");
            if joined.contains("contents/.shipyard/config.toml") {
                Ok("[auto_merge]\nfleet_review_required = \"true\"\n".to_owned())
            } else if joined.contains("/branches/") {
                Ok("main\n".to_owned())
            } else {
                Err(format!("unexpected: {joined}"))
            }
        };
        let error = super::read_policy_required(&typo, "danielraffel/not-listed", "main")
            .expect_err("a string switch is unreadable");
        let detail = String::from(error);
        assert!(
            detail.contains("fleet_review_required must be a boolean"),
            "{detail}"
        );
        let on = |argv: &[String]| -> Result<String, String> {
            let joined = argv.join(" ");
            if joined.contains("contents/.shipyard/config.toml") {
                Ok("[auto_merge]\nfleet_review_required = true\n".to_owned())
            } else if joined.contains("/branches/") {
                Ok("main\n".to_owned())
            } else {
                Err(format!("unexpected: {joined}"))
            }
        };
        let policy = super::read_policy_required(&on, "danielraffel/not-listed", "main")
            .expect("a boolean switch reads");
        assert!(policy.required, "{policy:?}");
    });
}

// ---------------------------------------------------------------------------
// An edited verdict comment (merge-queue-rehearsal#47, 2026-11-24): a pull
// request's own `GITHUB_TOKEN` with `pull-requests: write` edited an App
// comment into new text, and the author stayed `shipyard-local[bot]`.
// ---------------------------------------------------------------------------

/// `comment` as GitHub reports it after an edit at `edited_at`.
fn edited(mut comment: Value, edited_at: &str) -> Value {
    comment["updated_at"] = json!(edited_at);
    comment
}

#[test]
fn an_edited_approve_does_not_approve_its_head() {
    let policy = pulp_signed();
    let approve = signed_verdict(
        7,
        "2026-11-24T01:52:01Z",
        "pulp-review",
        "fleet-pass-reviewer-1",
        "APPROVE",
        HEAD,
    );
    super::with_host_sessions(None, || {
        // Control: the same comment, never edited (`updated_at == created_at`).
        let unedited = edited(approve.clone(), "2026-11-24T01:52:01Z");
        assert!(allows(&policy, &[unedited], None));
        let forged = edited(approve.clone(), "2026-11-24T01:52:24Z");
        assert!(!allows(&policy, std::slice::from_ref(&forged), None));
        assert_eq!(
            super::verdict_audit_events(HEAD, &[], &[forged], &policy, None),
            vec!["excluded_edited_approval:shipyard-local[bot]".to_owned()]
        );
        // Times that cannot be compared count as edited.
        assert!(!allows(&policy, &[edited(approve, "yesterday")], None));
    });
}

#[test]
fn an_edited_approve_of_an_earlier_head_names_no_head_a_carry_could_start_from() {
    let policy = pulp_signed();
    let approve = signed_verdict(
        7,
        "2026-11-24T01:52:01Z",
        "pulp-review",
        "fleet-pass-reviewer-1",
        "APPROVE",
        OTHER,
    );
    let input = |comments: &[Value]| {
        super::verdict_heads(&super::CarryInput {
            repo: "Generous-Corp/pulp",
            pr: 1,
            head: HEAD,
            reviews: &[],
            comments,
            policy: &policy,
            author: None,
        })
    };
    super::with_host_sessions(None, || {
        assert_eq!(
            input(std::slice::from_ref(&approve)),
            vec![OTHER.to_owned()]
        );
        assert!(input(&[edited(approve, "2026-11-24T01:52:24Z")]).is_empty());
    });
}

#[test]
fn an_edited_hold_still_holds() {
    let policy = pulp_signed();
    let comments = [
        signed_verdict(
            1,
            "2026-10-31T14:40:00Z",
            "pulp-review",
            "fleet-pass-reviewer-1",
            "APPROVE",
            HEAD,
        ),
        edited(
            signed_verdict(
                2,
                "2026-10-31T15:21:00Z",
                "pulp-review",
                "fleet-pass-reviewer-1",
                "HOLD",
                HEAD,
            ),
            "2026-10-31T15:30:00Z",
        ),
    ];
    super::with_host_sessions(None, || {
        assert!(allows(&policy, &comments[..1], None));
        assert!(!allows(&policy, &comments, None));
    });
}

#[test]
fn every_comment_record_reader_carries_updated_at() {
    // Without `updated_at` an edit is invisible to `comment_edited`.
    assert!(super::COMMENT_RECORD_JQ.contains("updated_at: .updated_at"));
}

/// A `gh` for `Generous-Corp/pulp#7` whose only comment is a signed App
/// APPROVE of `HEAD`, read the way `COMMENT_RECORD_JQ` reads it (equal REST
/// times), with `edited` as its GraphQL `lastEditedAt` answer.
fn same_second_gh(edited: Result<Value, String>) -> impl Fn(&[String]) -> Result<String, String> {
    move |args: &[String]| {
        let joined = args.join(" ");
        if joined.contains("contents/.shipyard/config.toml") {
            Ok("[auto_merge]\nreviewer_signers = [\"pulp-review\"]\n".to_owned())
        } else if joined.contains("BASE_REF_CHANGED_EVENT") {
            Ok(super::base_change::NO_BASE_CHANGES.to_owned())
        } else if joined.contains("lastEditedAt") {
            assert!(joined.contains("id=IC_node7"), "{joined}");
            edited.clone().map(|value| value.to_string())
        } else if joined.contains("/reviews") {
            Ok(String::new())
        } else if joined.contains("/comments") {
            Ok(json!({"id": 7, "node_id": "IC_node7", "login": "shipyard-local[bot]",
                      "type": "Bot", "association": "CONTRIBUTOR",
                      "at": "2026-10-12T01:00:00Z", "updated_at": "2026-10-12T01:00:00Z",
                      "body": format!("reviewer: pulp-review\n<!-- session: \
                                       Daniels-Mac-Studio-m3/r1 -->\nverdict: APPROVE head:{HEAD}")})
            .to_string())
        } else if joined.contains(".commit.committer.date") {
            Ok("2026-10-12T00:00:00Z\n".to_owned())
        } else if joined.contains("pulls/7 --jq .user.login") {
            Ok("someone\n".to_owned())
        } else {
            Err(format!("unexpected gh call: {joined}"))
        }
    }
}

/// REST times have one-second resolution: an APPROVE edited in the second it
/// was posted reads `updated_at == created_at`. GraphQL's `lastEditedAt`
/// still shows the edit, and an unreadable answer is never an approval.
#[test]
fn an_approve_edited_in_its_own_second_is_refused_by_graphql() {
    let judge = |edited: Result<Value, String>| {
        let gh = same_second_gh(edited);
        super::with_host_sessions(None, || {
            let policy = super::read_policy_repository_side(&gh, "Generous-Corp/pulp", "main")
                .expect("policy");
            super::evaluate_with_policy_for_author_with_diagnosis(
                &gh,
                "Generous-Corp/pulp",
                7,
                HEAD,
                &policy,
                &empty_queue(HEAD),
                Some("someone"),
            )
        })
    };
    let (gate, _, blocker) =
        judge(Ok(json!({"data": {"node": {"lastEditedAt": null}}}))).expect("readable");
    assert!(gate.allows(), "control: never edited: {gate:?}");
    assert_eq!(blocker, None);
    let (gate, _, blocker) = judge(Ok(json!({"data": {"node": {
        "lastEditedAt": "2026-10-12T01:00:00Z"}}})))
    .expect("readable");
    assert!(!gate.allows(), "{gate:?}");
    assert_eq!(
        blocker.map(|blocker| blocker.token()),
        Some("approval_excluded:edited".to_owned())
    );
    assert!(judge(Err("gh: HTTP 502".to_owned())).is_err());
    assert!(judge(Ok(json!({"data": {"node": null}}))).is_err());
    // Errors beside partial data are not an answer.
    assert!(
        judge(Ok(json!({"data": {"node": {"lastEditedAt": null}},
                        "errors": [{"message": "rate limited"}]})))
        .is_err()
    );
}

/// A comment read from the API (it carries `updated_at`) with no `node_id`
/// cannot be checked, so it never approves.
#[test]
fn an_api_comment_with_no_node_id_never_approves() {
    let comments = [json!({"id": 7, "at": "2026-10-12T01:00:00Z",
                           "updated_at": "2026-10-12T01:00:00Z"})];
    let approved = HeadGate::Approved {
        approval: Approval::Marker {
            login: "shipyard-local[bot]".to_owned(),
            comment_id: Some(7),
            performed_via_github_app_id: None,
        },
    };
    let gh = |_: &[String]| -> Result<String, String> { panic!("no read without a node id") };
    assert!(super::edit_checked(&gh, HEAD, &comments, approved.clone()).is_err());
    let mut with_node = comments[0].clone();
    with_node["node_id"] = json!("IC_7");
    let gh = |_: &[String]| Ok(json!({"data": {"node": {"lastEditedAt": null}}}).to_string());
    assert!(
        super::edit_checked(&gh, HEAD, &[with_node], approved)
            .expect("readable")
            .allows()
    );
}

/// The deciding APPROVE comment must carry its edit metadata: with no
/// `updated_at`, or a null or non-string one, the GraphQL edit check is never
/// skipped and the head is never approved.
#[test]
fn a_deciding_comment_without_edit_metadata_never_approves() {
    let approved = HeadGate::Approved {
        approval: Approval::Marker {
            login: "shipyard-local[bot]".to_owned(),
            comment_id: Some(7),
            performed_via_github_app_id: None,
        },
    };
    let gh = |_: &[String]| Ok(json!({"data": {"node": {"lastEditedAt": null}}}).to_string());
    let good = json!({"id": 7, "node_id": "IC_7", "at": "2026-10-12T01:00:00Z",
                      "updated_at": "2026-10-12T01:00:00Z"});
    assert!(
        super::edit_checked(&gh, HEAD, std::slice::from_ref(&good), approved.clone())
            .expect("control: readable")
            .allows()
    );
    let mut missing = good.clone();
    missing
        .as_object_mut()
        .expect("object")
        .remove("updated_at");
    let mut shapes = vec![missing];
    for bad in [Value::Null, json!(5), json!(true)] {
        let mut record = good.clone();
        record["updated_at"] = bad;
        shapes.push(record);
    }
    for record in shapes {
        assert!(
            super::edit_checked(&gh, HEAD, std::slice::from_ref(&record), approved.clone())
                .is_err(),
            "{record}"
        );
    }
}

/// An edited APPROVE from a listed human, or a listed reviewer identity,
/// counts no more than the App's.
#[test]
fn an_edited_approve_by_a_listed_human_or_reviewer_does_not_count() {
    let human = |updated: &str| {
        let mut comment = person(
            "danielraffel",
            "OWNER",
            &format!("verdict: APPROVE head:{HEAD}"),
        );
        comment["updated_at"] = json!(updated);
        comment
    };
    let humans = by_default_with_humans("danielraffel/tartci", &["danielraffel"]);
    assert!(allows(
        &humans,
        &[human("2026-10-12T01:00:00Z")],
        Some("author")
    ));
    assert!(!allows(
        &humans,
        &[human("2026-10-12T01:00:09Z")],
        Some("author")
    ));
    let listed = required(&["danielraffel"]);
    assert!(allows(
        &listed,
        &[human("2026-10-12T01:00:00Z")],
        Some("author")
    ));
    assert!(!allows(
        &listed,
        &[human("2026-10-12T01:00:09Z")],
        Some("author")
    ));
}

/// Times that cannot be compared count as edited: a null or other
/// non-string, an unparseable string, or a missing creation time. Only a
/// record with no `updated_at` key at all (a review) is not an edit.
#[test]
fn noncomparable_edit_times_count_as_edited() {
    let record = |updated: Value| json!({"at": "2026-10-12T01:00:00Z", "updated_at": updated});
    assert!(!super::comment_edited(&record(json!(
        "2026-10-12T01:00:00Z"
    ))));
    assert!(!super::comment_edited(
        &json!({"at": "2026-10-12T01:00:00Z"})
    ));
    for bad in [
        Value::Null,
        json!(5),
        json!(true),
        json!("yesterday"),
        json!(""),
    ] {
        assert!(super::comment_edited(&record(bad.clone())), "{bad}");
    }
    assert!(super::comment_edited(
        &json!({"updated_at": "2026-10-12T01:00:00Z"})
    ));
}

/// Both edit stamps are parsed before they are compared: identical malformed
/// strings are not "never edited", so an APPROVE carrying them never counts,
/// even when GraphQL reports `lastEditedAt: null`.
#[test]
fn identical_malformed_edit_stamps_count_as_edited() {
    let at = "2026-10-12T01:00:00Z";
    let record = |created: Value, updated: Value| json!({"at": created, "updated_at": updated});
    assert_eq!(super::comment_edit_stamps(&json!({"at": at})), Ok(None));
    assert!(matches!(
        super::comment_edit_stamps(&record(json!(at), json!(at))),
        Ok(Some((created, updated))) if created == updated
    ));
    let malformed = [
        (json!("yesterday"), json!("yesterday")),
        (json!(""), json!("")),
        (json!("2026-10-12"), json!("2026-10-12")),
        (Value::Null, Value::Null),
        (json!(5), json!(5)),
        (json!({}), json!({})),
        (json!([]), json!([])),
        (json!(true), json!(true)),
        (json!(at), json!("yesterday")),
        (json!("yesterday"), json!(at)),
        (Value::Null, json!(at)),
    ];
    for (created, updated) in malformed {
        let bad = record(created, updated);
        assert!(super::comment_edit_stamps(&bad).is_err(), "{bad}");
        assert!(super::comment_edited(&bad), "{bad}");
    }
    let mut missing_at = record(json!(at), json!(at));
    missing_at.as_object_mut().expect("object").remove("at");
    assert!(super::comment_edit_stamps(&missing_at).is_err());
    assert!(super::comment_edited(&missing_at));

    // The deciding APPROVE with identical malformed stamps is refused even
    // when GraphQL says it was never edited.
    let approved = HeadGate::Approved {
        approval: Approval::Marker {
            login: "shipyard-local[bot]".to_owned(),
            comment_id: Some(7),
            performed_via_github_app_id: None,
        },
    };
    let gh = |_: &[String]| Ok(json!({"data": {"node": {"lastEditedAt": null}}}).to_string());
    let good = json!({"id": 7, "node_id": "IC_7", "at": at, "updated_at": at});
    assert!(
        super::edit_checked(&gh, HEAD, std::slice::from_ref(&good), approved.clone())
            .expect("control: readable")
            .allows()
    );
    let mut bad = good.clone();
    bad["at"] = json!("yesterday");
    bad["updated_at"] = json!("yesterday");
    assert!(super::edit_checked(&gh, HEAD, std::slice::from_ref(&bad), approved).is_err());
}

/// Every field the gate judges a verdict by, fed a table of malformed
/// variants: each refuses the records, never drops the verdict.
#[test]
#[allow(clippy::too_many_lines)]
fn a_verdict_record_with_any_malformed_identity_field_refuses() {
    const HEAD: &str = "fd0e94e25f447578256f3aae97cc0ab6103d5f0c";
    let policy = by_default("danielraffel/Shipyard");
    let hold = json!({"id": 1, "login": "someone", "type": "User", "association": "OWNER",
                      "at": "2026-11-25T00:00:00Z", "updated_at": "2026-11-25T00:00:00Z",
                      "body": format!("verdict: HOLD head:{HEAD}")});
    let app = json!({"id": 2, "login": "shipyard-local[bot]", "type": "Bot",
                     "association": "NONE", "body": format!("verdict: HOLD head:{HEAD}")});
    let review = json!({"id": 3, "login": "someone", "type": "User", "association": "MEMBER",
                        "state": "CHANGES_REQUESTED", "commit_id": HEAD});
    assert_eq!(
        super::verdict_records_checked(
            std::slice::from_ref(&review),
            &[hold.clone(), app.clone()],
            &policy
        ),
        Ok(()),
        "control"
    );
    let bad_logins = [
        json!(""),
        json!(" "),
        json!(" someone"),
        json!("someone "),
        json!("some one"),
        json!("x".repeat(40)),
        json!("-x"),
        json!("x\n"),
        json!("x[BOT]"),
        json!(5),
        json!(null),
        json!(["someone"]),
    ];
    let bad_enum = |good: &str| {
        vec![
            json!(""),
            json!(format!(" {good}")),
            json!(good.to_ascii_lowercase()),
            json!("unknown"),
            json!(5),
            json!(null),
            json!([good]),
        ]
    };
    let bad_shas = [
        json!(""),
        json!(HEAD.to_ascii_uppercase()),
        json!(&HEAD[..39]),
        json!(format!("{HEAD}0")),
        json!(format!(" {HEAD}")),
        json!("g".repeat(40)),
        json!(5),
        json!(null),
    ];
    let refuses = |reviews: &[Value], comments: &[Value], what: &str| {
        assert!(
            super::verdict_records_checked(reviews, comments, &policy).is_err(),
            "{what}"
        );
    };
    let set = |record: &Value, key: &str, value: Option<&Value>| {
        let mut record = record.clone();
        match value {
            Some(value) => record[key] = value.clone(),
            None => {
                record.as_object_mut().expect("object").remove(key);
            }
        }
        record
    };
    for value in bad_logins.iter().map(Some).chain([None]) {
        refuses(
            &[],
            &[set(&hold, "login", value)],
            &format!("comment login {value:?}"),
        );
        refuses(
            &[set(&review, "login", value)],
            &[],
            &format!("review login {value:?}"),
        );
    }
    for value in bad_enum("OWNER").iter().map(Some).chain([None]) {
        refuses(
            &[],
            &[set(&hold, "association", value)],
            &format!("association {value:?}"),
        );
        refuses(
            &[set(&review, "association", value)],
            &[],
            &format!("association {value:?}"),
        );
    }
    for value in bad_enum("Bot").iter().map(Some).chain([None]) {
        refuses(
            &[],
            &[set(&app, "type", value)],
            &format!("App type {value:?}"),
        );
    }
    for value in bad_enum("CHANGES_REQUESTED").iter().map(Some).chain([None]) {
        refuses(
            &[set(&review, "state", value)],
            &[],
            &format!("state {value:?}"),
        );
    }
    for value in bad_shas.iter().map(Some).chain([None]) {
        refuses(
            &[set(&review, "commit_id", value)],
            &[],
            &format!("commit_id {value:?}"),
        );
    }
    for value in [json!(5), json!(null), json!(["x"])] {
        refuses(
            &[],
            &[set(&hold, "body", Some(&value))],
            &format!("body {value:?}"),
        );
    }
    // Controls: a record with no verdict is never judged, and a field the
    // policy never reads (an association under a reviewer list) is not
    // checked.
    let plain = json!({"id": 4, "login": null, "body": "thanks"});
    let commented = json!({"id": 5, "login": null, "state": "COMMENTED"});
    assert_eq!(
        super::verdict_records_checked(&[commented], &[plain], &policy),
        Ok(())
    );
    assert_eq!(
        super::verdict_records_checked(
            &[],
            &[set(&hold, "association", None)],
            &required(&["someone"])
        ),
        Ok(())
    );
}

#[test]
fn logins_and_shas_follow_githubs_canonical_form() {
    for login in [
        "someone",
        "shipyard-local[bot]",
        "app/shipyard-local",
        "A-b-1",
        &"a".repeat(39),
    ] {
        assert!(super::is_login(login), "{login}");
    }
    for login in [
        "",
        " ",
        "-x",
        "a b",
        "x[BOT]",
        "x[bot] ",
        &"a".repeat(40),
        "a@b",
    ] {
        assert!(!super::is_login(login), "{login:?}");
    }
    assert!(super::is_api_sha(
        "fd0e94e25f447578256f3aae97cc0ab6103d5f0c"
    ));
    for sha in [
        "",
        "FD0E94E25F447578256F3AAE97CC0AB6103D5F0C",
        "fd0e94e25f447578256f3aae97cc0ab6103d5f0",
        " fd0e94e25f447578256f3aae97cc0ab6103d5f0",
        "gd0e94e25f447578256f3aae97cc0ab6103d5f0c",
    ] {
        assert!(!super::is_api_sha(sha), "{sha:?}");
    }
}

/// The author read for the self-approval rule must be a canonical login:
/// an empty or malformed one would read as "nobody to exclude".
#[test]
fn pr_author_refuses_a_non_canonical_login() {
    let policy = by_default("danielraffel/Shipyard");
    let read = |answer: &'static str| {
        let gh = move |_: &[String]| -> Result<String, String> { Ok(answer.to_owned()) };
        super::pr_author(&gh, "danielraffel/Shipyard", 7, &policy, None)
    };
    assert_eq!(read("someone\n"), Ok(Some("someone".to_owned())), "control");
    for answer in ["", "\n", " \n", " someone\n", "some one\n", "someone \n"] {
        assert!(read(answer).is_err(), "{answer:?}");
    }
    let gh = |_: &[String]| -> Result<String, String> { Err("not read".to_owned()) };
    for known in ["", " someone", "some one"] {
        assert!(
            super::pr_author(&gh, "danielraffel/Shipyard", 7, &policy, Some(known)).is_err(),
            "{known:?}"
        );
    }
    assert_eq!(
        super::pr_author(
            &gh,
            "danielraffel/Shipyard",
            7,
            &policy,
            Some("app/shipyard-local")
        ),
        Ok(Some("app/shipyard-local".to_owned())),
        "control: GraphQL's App login"
    );
}

/// Shipyard#1844: Shipyard's own base config lists no `human_reviewers`, so an
/// APPROVED review or verdict marker from the owner's login (which automation
/// also acts under) never approves a head, while the scheduled reviewer run's
/// signed fleet verdict still does. Reads the checked-in config, so re-adding
/// `human_reviewers = ["danielraffel"]` fails here.
#[test]
fn shipyards_own_config_counts_no_owner_login_approval() {
    let config = include_str!("../../.shipyard/config.toml");
    let table: toml::Table = config.parse().expect("toml");
    let mut policy = ApprovalPolicy::from_table_for_repo(&table, "danielraffel/Shipyard", true);
    assert!(policy.required);
    assert!(policy.any_reviewer_but_author);
    assert!(policy.validate().is_ok());
    assert!(
        policy.human_reviewer_logins.is_empty(),
        "Shipyard's config lists no human_reviewers: {:?}",
        policy.human_reviewer_logins
    );
    let owner_review = [
        json!({"login": "danielraffel", "type": "User", "association": "OWNER",
                               "at": "2026-12-01T06:00:00Z", "state": "APPROVED",
                               "commit_id": HEAD}),
    ];
    let owner_marker = [person(
        "danielraffel",
        "OWNER",
        &format!("verdict: APPROVE head:{HEAD}"),
    )];
    let signed = fleet(
        "2026-12-01T06:24:29Z",
        &format!(
            "Reviewed.\n\nreviewer: infra-review2\n\
             <!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-Daniels-Mac-Studio-m3-20261201T061608Z-13566 agent: infra-review2 -->\n\
             verdict: APPROVE head:{HEAD}\n"
        ),
    );
    let gate = |policy: &ApprovalPolicy, reviews: &[Value], comments: &[Value]| {
        decide_for_author(
            policy,
            HEAD,
            reviews,
            comments,
            &empty_queue(HEAD),
            false,
            Some("shipyard-local"),
        )
    };
    super::with_host_sessions(None, || {
        for source in [super::SignerSource::Host, super::SignerSource::Base] {
            policy.signer_source = source;
            assert!(
                !gate(&policy, &owner_review, &[]).allows(),
                "{source:?}: the owner's APPROVED review does not approve"
            );
            assert!(
                !gate(&policy, &[], &owner_marker).allows(),
                "{source:?}: the owner's verdict marker does not approve"
            );
            assert_eq!(
                super::verdict_audit_events(HEAD, &owner_review, &[], &policy, None),
                vec!["excluded_human_approval:danielraffel".to_owned()],
                "{source:?}"
            );
            assert!(
                gate(&policy, &[], std::slice::from_ref(&signed)).allows(),
                "{source:?}: the signed fleet reviewer verdict approves"
            );
        }
    });
}

#[test]
fn full_object_id_markers_accept_sha256_and_reject_sha1_prefixes() {
    let sha256 = "a".repeat(64);
    assert_eq!(
        super::marker_verdict(&format!("reviewed:{sha256}")),
        Some((super::Verdict::Approve, sha256.clone()))
    );
    let prefix = &sha256[..40];
    assert_eq!(
        super::marker_verdict(&format!("reviewed:{prefix}")),
        Some((super::Verdict::Approve, prefix.to_owned()))
    );
    assert!(super::marker_names_head(
        &format!("reviewed:{sha256}"),
        &sha256
    ));
    assert!(!super::marker_names_head(
        &format!("reviewed:{prefix}"),
        &sha256
    ));
    assert!(super::is_api_sha(&sha256));
    assert!(super::is_api_sha(prefix));
}

// ---------------------------------------------------------------------------
// The review base (the Python guard's `review_base`): no merge base of the
// approved head and the newest merged parent may be newer than the base the
// approval's review was shown, which must be on the base's first-parent
// history and an ancestor of the approved head; none recorded refuses.
// ---------------------------------------------------------------------------

impl History {
    /// [`Self::carry_record`] with `reviewed_base`, and the base tip the
    /// API reports replaced by `api_tip` when given.
    fn carry_reviewed(
        &self,
        head: &str,
        reviewed_base: Option<&str>,
        api_tip: Option<&str>,
    ) -> Result<super::MergeCarry, String> {
        let excluded = super::ApprovalPolicy::default().carry_excluded_paths();
        let gh = |args: &[String]| match api_tip {
            Some(tip) if args.join(" ").contains("git/ref/heads/main") => Ok(format!("{tip}\n")),
            _ => self.gh(args),
        };
        self.mirrored(|| {
            super::merge_only_carry_record(
                &gh,
                "danielraffel/tartci",
                7,
                &self.approved,
                head,
                &excluded,
                reviewed_base,
            )
        })
    }
}

#[test]
fn a_merge_carry_without_a_review_base_is_refused() {
    let history = History::new(false);
    history.edit_base_line(50);
    let head = history.merge(|_| {});
    let refused = history
        .carry_reviewed(&head, None, None)
        .expect_err("refused");
    assert!(
        refused.contains("the merge-tree rule:") && refused.contains("records no review base"),
        "{refused}"
    );
    // Control: the review base the history recorded carries.
    let base = history.review_base();
    assert_eq!(
        history
            .carry_reviewed(&head, Some(&base), None)
            .map(|c| c.merges),
        Ok(1)
    );
}

#[test]
fn a_review_base_off_the_first_parent_history_or_not_an_ancestor_is_refused() {
    let history = History::new(false);
    history.edit_base_line(50);
    let head = history.merge(|_| {});
    // The approved head itself is off main's first-parent history.
    let refused = history
        .carry_reviewed(&head, Some(&history.approved), None)
        .expect_err("refused");
    assert!(
        refused.contains("is not on main's first-parent history"),
        "{refused}"
    );
    // main's tip is on that history but not an ancestor of the approved head.
    let tip = history.git(&["rev-parse", "main"]);
    let refused = history
        .carry_reviewed(&head, Some(&tip), None)
        .expect_err("refused");
    assert!(
        refused.contains("the merge-tree rule:")
            && refused.contains("is not an ancestor of the approved head"),
        "{refused}"
    );
}

#[test]
fn a_merge_base_newer_than_the_review_base_is_refused() {
    // A sibling is queued as Q (main plus the sibling). The pull request is
    // built on Q, reverts the sibling and adds feature.txt; its review
    // against main shows feature.txt alone. The queue lands Q by a
    // fast-forward, so every first-parent check passes, and only the review
    // base shows the sibling was not in the review.
    let mut history = History::new(false);
    history.git(&["checkout", "-q", "-b", "sibling", "main"]);
    history.write("sib.txt", b"sibling\n");
    history.git(&["add", "sib.txt"]);
    history.git(&["commit", "-qm", "sibling"]);
    history.git(&["checkout", "-q", "-b", "queue", "main"]);
    history.git(&[
        "merge",
        "-q",
        "--no-ff",
        "-m",
        "Merge the sibling (queued)",
        "sibling",
    ]);
    history.git(&["checkout", "-q", "-b", "pr2"]);
    history.git(&["revert", "--no-edit", "-m", "1", "HEAD"]);
    let pr_text = history
        .read("guard.c")
        .replace("line 10\n", "reviewed line\n");
    history.write("guard.c", pr_text.as_bytes());
    history.write("feature.txt", b"harmless\n");
    history.git(&["add", "feature.txt", "guard.c"]);
    history.git(&["commit", "-qm", "feature"]);
    history.approved = history.git(&["rev-parse", "HEAD"]);
    history.mark_review_base();
    let reviewed = history.review_base();
    assert_eq!(reviewed, history.git(&["rev-parse", "main"]));
    history.git(&["checkout", "-q", "main"]);
    history.git(&["merge", "-q", "--ff-only", "queue"]);
    history.write("other.txt", b"after the queue\n");
    history.git(&["add", "other.txt"]);
    history.git(&["commit", "-qm", "base after the queue"]);
    history.edit_base_line(50);
    let head = history.merge(|_| {});
    assert!(
        !history
            .git(&["ls-tree", "--name-only", &head])
            .contains("sib.txt")
    );
    let refused = history
        .carry_reviewed(&head, Some(&reviewed), None)
        .expect_err("refused");
    assert!(
        refused.contains("the merge-tree rule:")
            && refused.contains("is newer than the review base"),
        "{refused}"
    );
    // Control: a review that was shown Q carries.
    let queued = history.git(&["rev-parse", "queue"]);
    assert_eq!(
        history
            .carry_reviewed(&head, Some(&queued), None)
            .map(|c| c.merges),
        Ok(1)
    );
}

#[test]
fn a_fetched_tip_that_is_not_the_api_tip_is_refused() {
    let history = History::new(false);
    let head = history.merge(|_| {});
    let base = history.review_base();
    let other = history.git(&["rev-parse", "main~1"]);
    let refused = history
        .carry_reviewed(&head, Some(&base), Some(&other))
        .expect_err("refused");
    assert!(
        refused.contains("cannot be checked") && refused.contains("GitHub reports"),
        "{refused}"
    );
    let refused = history
        .carry_reviewed(&head, Some(&base), Some("not a sha"))
        .expect_err("refused");
    assert!(refused.contains("cannot read the tip of main"), "{refused}");
}

#[test]
fn an_approval_whose_trailer_records_no_single_review_base_does_not_carry() {
    // Two review-base lines in the signature block record none.
    let mut history = History::new(false);
    let head = history.merge(|_| {});
    let control = history.gate(&head);
    assert!(
        matches!(control, HeadGate::Approved { .. }),
        "control: {control:?}"
    );
    history.verdict_extra = format!("review-base: {}\n", history.review_base());
    let gate = history.gate(&head);
    assert!(!matches!(gate, HeadGate::Approved { .. }), "{gate:?}");
}

#[test]
fn a_rebase_carry_needs_the_review_base_and_the_first_parent_history() {
    let history = History::new(false);
    let head = history.rebase(|history| history.write("more.txt", b"more base\n"), |_| {});
    // Control: the rebase carries with the review base the history recorded.
    let base = history.review_base();
    assert!(
        history.rebase_reviewed(&head, Some(&base)).is_ok(),
        "{:?}",
        history.rebase_reviewed(&head, Some(&base))
    );
    let refused = history.rebase_reviewed(&head, None).expect_err("refused");
    assert!(refused.contains("records no review base"), "{refused}");
    // A rebase onto a sibling that landed by a merge commit: the merge base
    // of the approved head and the new merge base is the sibling's own.
    let history = History::absorbed(true);
    let head = history.rebase(|_| {}, |_| {});
    let refused = history
        .rebase_reviewed(&head, Some(&history.review_base()))
        .expect_err("refused");
    assert!(
        refused.contains("the merge base") && refused.contains("first-parent history"),
        "{refused}"
    );
}

impl History {
    fn edit_base_line(&self, line: u32) {
        self.git(&["checkout", "-q", "main"]);
        let text = self
            .read("guard.c")
            .replace(&format!("line {line}\n"), &format!("base line {line}\n"));
        self.write("guard.c", text.as_bytes());
        self.git(&["commit", "-qam", "base edit"]);
    }
}

#[test]
fn merge_tree_carry_refuses_a_new_binary_blob() {
    let history = History::new(false);
    history.edit_base_line(50);
    history
        .carry_record(&history.merge(|_| {}), &[])
        .expect("matching tree carries");
    let binary = history.merge(|h| h.write("guard.c", (h.read("guard.c") + "\0\n").as_bytes()));
    assert_eq!(
        history.refusal(&binary),
        "the pull request changes a binary file (guard.c)"
    );
}

#[test]
fn merge_tree_refuses_conflicts_with_or_without_a_union_attribute() {
    let history = History::new(false);
    history.edit_base_line(50);
    history
        .carry_record(&history.merge(|_| {}), &[])
        .expect("matching tree carries");
    history.edit_base_line(10);
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .current_dir(history.dir.path())
            .args(args)
            .output()
            .expect("git runs")
    };
    let tip = history.git(&["rev-parse", "main"]);
    let conflict = git(&[
        "merge-tree",
        "--write-tree",
        "--no-messages",
        &history.approved,
        &tip,
    ]);
    assert_eq!(conflict.status.code(), Some(1));
    let stdout = String::from_utf8(conflict.stdout).expect("tree");
    let tree = stdout.lines().next().expect("conflict tree");
    let head = history.git(&[
        "commit-tree",
        tree,
        "-p",
        &history.approved,
        "-p",
        "main",
        "-m",
        "Merge main",
    ]);
    let why = history.refusal(&head);
    assert!(
        why.contains("conflicts, so the head resolved a conflict"),
        "{why}"
    );

    history.write(".gitattributes", b"guard.c merge=union\n");
    history.git(&["add", ".gitattributes"]);
    history.git(&["commit", "-qm", "base attributes"]);
    history.write(".git/info/attributes", b"guard.c merge=union\n");
    let union = history.merge(|_| {});
    let why = history.refusal(&union);
    assert!(
        why.contains("conflicts, so the head resolved a conflict"),
        "{why}"
    );
}

#[test]
fn merge_tree_carry_keeps_the_reviewed_paths_statuses_and_sources() {
    let history = History::new(false);
    history.edit_base_line(50);
    let head = history.merge(|_| {});
    let before = (
        files(&["guard.c"]),
        String::new(),
        sources(&[("guard.c", "old.c")]),
    );
    assert_eq!(super::merge_tree_paths_moved(&before, &before), None);
    let mut after = before.clone();
    after.0.get_mut("guard.c").expect("guard.c").0 = "added".to_owned();
    assert!(
        super::merge_tree_paths_moved(&before, &after)
            .expect("status changed")
            .contains("is added at the head")
    );
    after.0.clone_from(&before.0);
    after
        .2
        .insert("guard.c".to_owned(), "different.c".to_owned());
    assert!(
        super::merge_tree_paths_moved(&before, &after)
            .expect("source changed")
            .contains("renames are not the approved head's")
    );
    let tip = history.git(&["rev-parse", "main"]);
    history
        .carry_record(&head, &[])
        .expect("merged tree proof carries");

    history.git(&["checkout", "-q", "main"]);
    for (path, reason) in [
        ("prod.c", "changes other files"),
        (
            ".github/workflows/guard.c",
            "it changes .github/workflows/guard.c",
        ),
    ] {
        std::fs::create_dir_all(history.dir.path().join(path).parent().expect("parent"))
            .expect("directory");
        history.git(&["mv", "guard.c", path]);
        history.git(&["commit", "-qm", "base rename"]);
        let why = history.refusal(&history.merge(|_| {}));
        assert!(why.contains(reason), "{why}");
        history.git(&["checkout", "-q", "main"]);
        history.git(&["reset", "-q", "--hard", &tip]);
    }
}

#[test]
fn merge_tree_directory_rename_refuses_in_either_destination() {
    let mut history = History::new(false);
    history.git(&["checkout", "-q", "-B", "main", &history.review_base()]);
    std::fs::create_dir(history.dir.path().join("src")).expect("src");
    history.write("src/old.c", b"old\n");
    history.git(&["add", "src"]);
    history.git(&["commit", "-qm", "base directory"]);
    history.mark_review_base();
    history.git(&["checkout", "-qb", "add-file"]);
    history.git(&["cherry-pick", &history.approved]);
    history.write("src/new.c", b"new\n");
    history.git(&["add", "src/new.c"]);
    history.git(&["commit", "-qm", "add source file"]);
    history.approved = history.git(&["rev-parse", "HEAD"]);
    history.edit_base_line(50);
    let clean = history.merge(|_| {});
    history
        .carry_record(&clean, &[])
        .expect("no directory move");
    history.git(&["checkout", "-q", "main"]);
    history.git(&["mv", "src", "lib"]);
    history.git(&["commit", "-qm", "base directory move"]);
    for (setting, reason) in [("false", "conflicts"), ("true", "changes other files")] {
        history.git(&["checkout", "-q", "-B", "head", &history.approved]);
        history.git(&[
            "-c",
            &format!("merge.directoryRenames={setting}"),
            "merge",
            "-qm",
            "Merge main",
            "main",
        ]);
        let why = history.refusal(&history.git(&["rev-parse", "HEAD"]));
        assert!(
            why.contains("the merge-tree rule:") && why.contains(reason),
            "{why}"
        );
    }
}
