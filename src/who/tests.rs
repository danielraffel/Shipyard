use serde_json::json;

use super::{attribute, parse_ledgers, parse_ledgers_with_receipts, timeline_events};

const REPO: &str = "Generous-Corp/pulp";
const H1: &str = "1111111111111111111111111111111111111111";
const H2: &str = "2222222222222222222222222222222222222222";

/// A timeline shaped like pulp#10219 on 2026-10-14: two pushes, then the
/// merge-queue enqueue GitHub attributes only to the fleet App.
fn timeline_10219() -> serde_json::Value {
    json!({"data": {"repository": {"pullRequest": {
    "number": 10219, "headRefOid": H2, "merged": false,
    "timelineItems": {"nodes": [
        {"__typename": "PullRequestCommit",
         "commit": {"oid": H1, "committedDate": "2026-10-14T02:40:00Z"}},
        {"__typename": "PullRequestCommit",
         "commit": {"oid": H2, "committedDate": "2026-10-14T03:05:00Z"}},
        {"__typename": "AddedToMergeQueueEvent", "createdAt": "2026-10-14T03:12:05Z",
         "actor": {"login": "shipyard-local"}}
    ]}}}}})
}

fn line(
    host: &str,
    session: &str,
    at: &str,
    pr: u64,
    head: &str,
    verb: &str,
    verdict: &str,
) -> String {
    json!({"at": at, "host": host, "session": session, "repo": REPO, "pr": pr,
           "head": head, "verb": verb, "verdict": verdict, "review": "on"})
    .to_string()
}

/// The fleet's ledgers as `who` reads them: one string per host.
fn fleet_ledgers() -> Vec<(&'static str, String)> {
    vec![
        (
            "studio",
            [line(
                "Daniels-Mac-Studio",
                "sess-m3",
                "2026-10-14T03:00:00Z",
                10182,
                H2,
                "arm",
                "allowed",
            )]
            .join("\n"),
        ),
        (
            "m5studio",
            [
                // An earlier arm of the old head, refused, and the one that landed.
                line(
                    "Daniels-M5-Studio",
                    "codex-7f3e",
                    "2026-10-14T02:50:00Z",
                    10219,
                    H1,
                    "arm",
                    "refused",
                ),
                line(
                    "Daniels-M5-Studio",
                    "codex-7f3e",
                    "2026-10-14T03:12:01Z",
                    10219,
                    H2,
                    "arm",
                    "allowed",
                ),
            ]
            .join("\n"),
        ),
        (
            "m1",
            [
                // Same pull request and verb, older head: loses on the head.
                line(
                    "m1",
                    "sess-m1",
                    "2026-10-14T03:11:58Z",
                    10219,
                    H1,
                    "arm",
                    "allowed",
                ),
                "not json".to_owned(),
            ]
            .join("\n"),
        ),
    ]
}

fn read_all(ledgers: &[(&str, String)]) -> Vec<super::LedgerEntry> {
    ledgers
        .iter()
        .flat_map(|(host, arms)| parse_ledgers(host, arms, "").0)
        .collect()
}

#[test]
fn the_10219_enqueue_is_attributed_to_its_host_and_session() {
    let events = timeline_events(&timeline_10219()).expect("timeline");
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].head.as_deref(),
        Some(H2),
        "the head at enqueue time"
    );
    let found = attribute(REPO, 10219, &events, &read_all(&fleet_ledgers()));
    assert_eq!(found[0].who(), "Daniels-M5-Studio/codex-7f3e");
    assert_eq!(found[0].head_match, Some(true));
}

#[test]
fn an_agent_id_in_the_ledger_is_named_and_a_shared_session_alone_is_not() {
    let events = timeline_events(&timeline_10219()).expect("timeline");
    let with_agent = json!({"at": "2026-10-14T03:12:00Z", "host": "m3", "session": "team-1",
        "agent": "sy-impl", "repo": REPO, "pr": 10219, "head": H2, "verb": "arm",
        "verdict": "allowed", "review": "on"})
    .to_string();
    let (entries, skipped) = parse_ledgers("studio", &with_agent, "");
    assert_eq!(skipped, 0);
    let found = attribute(REPO, 10219, &events, &entries);
    assert_eq!(found[0].who(), "m3/team-1 agent sy-impl");
    let without = line(
        "m3",
        "team-1",
        "2026-10-14T03:12:00Z",
        10219,
        H2,
        "arm",
        "allowed",
    );
    let (entries, _) = parse_ledgers("studio", &without, "");
    assert_eq!(
        attribute(REPO, 10219, &events, &entries)[0].who(),
        "m3/team-1"
    );
}

#[test]
fn a_shipyard_internal_entry_without_a_number_joins_by_its_exact_head() {
    let events = timeline_events(&timeline_10219()).expect("timeline");
    let internal = |head: &str, repo: Option<&str>| {
        json!({"at": "2026-10-14T03:12:00Z", "host": "m5s", "session": "codex-7f3e",
            "repo": repo, "pr": null, "node": "PR_kwDO", "head": head, "verb": "arm",
            "verdict": "allowed", "review": "shipyard internal"})
        .to_string()
    };
    let (entries, skipped) = parse_ledgers("m5studio", &internal(H2, Some(REPO)), "");
    assert_eq!(skipped, 0);
    assert_eq!(
        attribute(REPO, 10219, &events, &entries)[0].who(),
        "m5s/codex-7f3e"
    );
    // Another head, or another repository, explains nothing.
    let (entries, _) = parse_ledgers("m5studio", &internal(H1, Some(REPO)), "");
    assert_eq!(
        attribute(REPO, 10219, &events, &entries)[0].who(),
        "unattributed"
    );
    let (entries, _) = parse_ledgers("m5studio", &internal(H2, Some("someone/else")), "");
    assert_eq!(
        attribute(REPO, 10219, &events, &entries)[0].who(),
        "unattributed"
    );
    // A numbered entry with no repository is ambiguous and explains nothing.
    let unnamed = json!({"at": "2026-10-14T03:12:00Z", "host": "m5s", "session": "s",
        "pr": 10219, "head": H2, "verb": "arm", "verdict": "allowed"})
    .to_string();
    let (entries, _) = parse_ledgers("m5studio", &unnamed, "");
    assert_eq!(
        attribute(REPO, 10219, &events, &entries)[0].who(),
        "unattributed"
    );
}

/// Negative control: with no ledger entry for the event (a landing through
/// native gh passes no guard), the answer is `unattributed`, never a guess
/// from a nearby entry for another pull request or a refused arm.
#[test]
fn an_event_no_ledger_explains_is_unattributed() {
    let events = timeline_events(&timeline_10219()).expect("timeline");
    let ledgers = vec![
        (
            "studio",
            line(
                "m3",
                "sess-m3",
                "2026-10-14T03:12:00Z",
                10182,
                H2,
                "arm",
                "allowed",
            ),
        ),
        (
            "m5studio",
            line(
                "m5s",
                "codex-7f3e",
                "2026-10-14T03:12:01Z",
                10219,
                H2,
                "arm",
                "refused",
            ),
        ),
    ];
    let found = attribute(REPO, 10219, &events, &read_all(&ledgers));
    assert_eq!(found[0].who(), "unattributed");
    assert!(found[0].entry.is_none());
}

#[test]
fn time_breaks_ties_only_among_entries_that_agree_on_the_key() {
    let events = timeline_events(&timeline_10219()).expect("timeline");
    let ledgers = vec![(
        "m5studio",
        [
            line(
                "m5s",
                "early",
                "2026-10-14T03:01:00Z",
                10219,
                H2,
                "arm",
                "allowed",
            ),
            line(
                "m5s",
                "late",
                "2026-10-14T03:12:03Z",
                10219,
                H2,
                "arm",
                "allowed",
            ),
            // Two hours before: outside the window.
            line(
                "m5s",
                "stale",
                "2026-10-14T01:00:00Z",
                10219,
                H2,
                "arm",
                "allowed",
            ),
        ]
        .join("\n"),
    )];
    let found = attribute(REPO, 10219, &events, &read_all(&ledgers));
    assert_eq!(found[0].who(), "m5s/late");
}

#[test]
fn an_entry_for_the_events_head_beats_a_nearer_entry_for_another_head() {
    let events = timeline_events(&timeline_10219()).expect("timeline");
    let ledgers = vec![(
        "m5studio",
        [
            line(
                "m5s",
                "right-head",
                "2026-10-14T03:06:00Z",
                10219,
                H2,
                "arm",
                "allowed",
            ),
            // Nearer in time, but it armed the old head.
            line(
                "m5s",
                "old-head",
                "2026-10-14T03:12:00Z",
                10219,
                H1,
                "arm",
                "allowed",
            ),
        ]
        .join("\n"),
    )];
    let found = attribute(REPO, 10219, &events, &read_all(&ledgers));
    assert_eq!(found[0].who(), "m5s/right-head");
    assert_eq!(found[0].head_match, Some(true));
}

#[test]
fn a_merge_and_a_removal_join_by_their_own_verbs() {
    let timeline = json!({"data": {"repository": {"pullRequest": {
    "number": 7, "headRefOid": H2, "merged": true,
    "timelineItems": {"nodes": [
        {"__typename": "RemovedFromMergeQueueEvent", "createdAt": "2026-10-14T04:00:00Z",
         "reason": "manual", "actor": {"login": "shipyard-local"}, "beforeCommit": {"oid": H1}},
        {"__typename": "MergedEvent", "createdAt": "2026-10-14T05:00:00Z",
         "actor": {"login": "shipyard-local"}}
    ]}}}}});
    let events = timeline_events(&timeline).expect("timeline");
    let removal = json!({"at": "2026-10-14T03:59:58+00:00", "host": "m1", "session": "sess-r",
        "reason": "defect", "targets": [{"repo": REPO, "pr": 7, "head": H1}]})
    .to_string();
    let arms = line(
        "m3",
        "sess-merge",
        "2026-10-14T04:59:59Z",
        7,
        H2,
        "merge",
        "allowed",
    );
    let (entries, skipped) = parse_ledgers("m1", &arms, &removal);
    assert_eq!(skipped, 0);
    let found = attribute(REPO, 7, &events, &entries);
    assert_eq!(found[0].event.verb, "remove");
    assert_eq!(found[0].who(), "m1/sess-r");
    assert_eq!(found[1].event.verb, "merge");
    assert_eq!(found[1].who(), "m3/sess-merge");
}

#[test]
fn a_line_without_host_takes_the_host_it_was_read_from_and_bad_lines_are_counted() {
    let arms = json!({"at": "2026-10-14T03:12:01Z", "repo": REPO, "pr": 1, "head": H1,
        "verb": "arm", "verdict": "allowed"})
    .to_string();
    let (entries, skipped) = parse_ledgers("m5studio", &format!("{arms}\n{{bad"), "");
    assert_eq!(skipped, 1);
    assert_eq!(entries[0].host, "m5studio");
    assert_eq!(entries[0].session, "unattributed");
}

#[test]
fn steward_attribution_requires_the_exact_confirmed_receipt_and_no_correlated_void() {
    let removed = json!({"data": {"repository": {"pullRequest": {
        "headRefOid": H2, "timelineItems": {"nodes": [{
            "__typename": "RemovedFromMergeQueueEvent", "createdAt": "2026-10-14T03:13:00Z",
            "reason": "MANUAL", "actor": {"login":"shipyard-local"}, "beforeCommit": {"oid": H2}
        }]}
    }}}});
    let events = timeline_events(&removed).unwrap();
    let key = format!("{}#7@{H1}", REPO.to_ascii_lowercase());
    let intent = format!("{key}:123");
    let removal = |reason: &str, intent: &str, head: &str| {
        json!({
            "at": "2026-10-14T03:12:00Z", "host": "steward", "session": "drain",
            "reason": reason, "intent": intent,
            "targets": [{"repo": REPO, "pr": 7, "head": head}]
        })
        .to_string()
    };
    let provisional = removal("defect-fix", &intent, H2);
    let void = removal("defect-fix-void", &intent, H2);
    let confirmed = |outcome: &str, id: &str, head: &str| {
        json!({"doomed_dequeues": {
            &key: {"outcome": outcome, "intent_id": id, "entry_id": "entry-7", "head": head}
        }})
        .to_string()
    };
    let receipt = confirmed("dequeued", &intent, H2);
    for (records, ledger, who) in [
        (provisional.clone(), String::new(), "unattributed"),
        (
            provisional.clone(),
            confirmed("intent", &intent, H2),
            "unattributed",
        ),
        (
            provisional.clone(),
            confirmed("void_pending", &intent, H2),
            "unattributed",
        ),
        (
            provisional.clone(),
            confirmed("dequeued", "other-intent", H2),
            "unattributed",
        ),
        (
            provisional.clone(),
            confirmed("dequeued", &intent, H1),
            "unattributed",
        ),
        (void.clone(), receipt.clone(), "unattributed"),
        (
            format!("{provisional}\n{void}"),
            receipt.clone(),
            "unattributed",
        ),
        (provisional.clone(), receipt.clone(), "steward/drain"),
        (
            format!(
                "{provisional}\n{}",
                removal("defect-fix-void", "other-intent", H2)
            ),
            receipt.clone(),
            "steward/drain",
        ),
        (
            format!("{provisional}\n{}", removal("defect-fix-void", &intent, H1)),
            receipt,
            "steward/drain",
        ),
    ] {
        let (entries, skipped) = parse_ledgers_with_receipts("studio", "", &records, &ledger);
        assert_eq!(skipped, 0);
        assert_eq!(
            attribute(REPO, 7, &events, &entries)[0].who(),
            who,
            "{records} {ledger}"
        );
    }
}

#[test]
fn shared_removal_confirmation_requires_an_earlier_exact_provisional_without_a_void() {
    let key = format!("{}#7@{H1}", REPO.to_ascii_lowercase());
    let intent = format!("{key}:123");
    let removal = |reason: &str, intent: &str, head: &str, pr: u64| {
        json!({
            "at": "2026-10-14T03:12:00Z", "host": "steward", "session": "drain",
            "reason": reason, "intent": intent,
            "targets": [{"repo": REPO, "pr": pr, "head": head}]
        })
        .to_string()
    };
    let provisional = removal("defect-fix", &intent, H2, 7);
    let void = removal("defect-fix-void", &intent, H2, 7);
    let marker = removal("defect-fix-confirmed", &intent, H2, 7);
    let wrong_head = removal("defect-fix-confirmed", &intent, H1, 7);
    let wrong_pr = removal("defect-fix-confirmed", &intent, H2, 8);
    let wrong_intent = removal("defect-fix-confirmed", &format!("{key}:456"), H2, 7);
    for (records, count) in [
        (marker.clone(), 0),
        (format!("{marker}\n{provisional}"), 0),
        (format!("{provisional}\n{wrong_head}"), 0),
        (format!("{provisional}\n{wrong_pr}"), 0),
        (format!("{provisional}\n{wrong_intent}"), 0),
        (format!("{provisional}\n{marker}\n{marker}"), 1),
        (format!("{provisional}\n{marker}\n{void}"), 0),
        (format!("{provisional}\n{void}\n{marker}"), 0),
    ] {
        let (entries, skipped) = parse_ledgers("studio", "", &records);
        assert_eq!(skipped, 0);
        assert_eq!(entries.len(), count, "{records}");
    }
}
