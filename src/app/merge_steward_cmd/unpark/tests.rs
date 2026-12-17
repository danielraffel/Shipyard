use super::*;
use serde_json::json;

fn labels(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn group(line: &str) -> Group {
    parse_markers(line).remove(0)
}

fn states(table: &'static [(&'static str, RefState)]) -> impl FnMut(&Ref) -> Option<RefState> {
    move |reference| {
        table
            .iter()
            .find(|(text, _)| *text == reference.text())
            .map(|(_, state)| *state)
    }
}

/// Selection for a pull request no marker can name, with no label events.
fn newest_markers(comments: &[Value], author: Option<&str>) -> Vec<Group> {
    newest_held(comments, author, &[], &[])
}

/// Selection for a pull request carrying `held` labels with `events`.
fn newest_held(
    comments: &[Value],
    author: Option<&str>,
    held: &[String],
    events: &[Value],
) -> Vec<Group> {
    let view = PrView {
        author,
        labels: held,
        events,
    };
    newest_markers_for_pr(comments, view, "o/self", 0)
}

const MERGED: RefState = RefState::Done { issue: false };

#[test]
fn all_refs_merged_unparks_the_parked_label() {
    let verdict = judge(
        &group("parked-on: a/b#1, c/d#2"),
        &labels(&["PARKED/windows", "bug"]),
        &mut states(&[("a/b#1", MERGED), ("c/d#2", MERGED)]),
    );
    match verdict {
        Verdict::Unpark {
            labels: removed,
            all_prs,
            refs,
        } => {
            assert_eq!(removed, vec!["PARKED/windows".to_owned()]);
            assert!(all_prs);
            assert_eq!(refs.len(), 2);
            assert_eq!(
                unparked_comment(&refs, all_prs, &removed),
                "unparked: a/b#1, c/d#2 merged; PARKED/windows removed, PR re-enters the pipeline"
            );
        }
        other => panic!("expected unpark, got {other:?}"),
    }
}

#[test]
fn one_open_ref_leaves_the_pr_parked() {
    let verdict = judge(
        &group("parked-on: a/b#1, c/d#2"),
        &labels(&["PARKED/windows"]),
        &mut states(&[("a/b#1", MERGED), ("c/d#2", RefState::Open)]),
    );
    assert_eq!(verdict, Verdict::Wait);
}

#[test]
fn an_unreadable_ref_leaves_the_pr_parked() {
    let verdict = judge(
        &group("parked-on: a/b#1"),
        &labels(&["shipyard:hold"]),
        &mut states(&[]),
    );
    assert_eq!(verdict, Verdict::Wait);
}

#[test]
fn a_ref_closed_unmerged_asks_for_a_look_and_never_unparks() {
    let verdict = judge(
        &group("parked-on: a/b#1, c/d#2"),
        &labels(&["PARKED/windows"]),
        &mut states(&[("a/b#1", MERGED), ("c/d#2", RefState::ClosedUnmerged)]),
    );
    match verdict {
        Verdict::NeedsLook { refs } => assert_eq!(refs[0].text(), "c/d#2"),
        other => panic!("expected look, got {other:?}"),
    }
    let comment = look_comment(&[parse_ref("c/d#2").unwrap()]);
    assert!(comment.starts_with(&look_marker(&[parse_ref("c/d#2").unwrap()])));
}

#[test]
fn a_closed_issue_counts_and_the_comment_says_merged_or_closed() {
    let verdict = judge(
        &group("parked-on: a/b#1"),
        &labels(&["PARKED/linux"]),
        &mut states(&[("a/b#1", RefState::Done { issue: true })]),
    );
    let Verdict::Unpark {
        labels: removed,
        refs,
        all_prs,
        ..
    } = verdict
    else {
        panic!("expected unpark");
    };
    assert_eq!(
        unparked_comment(&refs, all_prs, &removed),
        "unparked: a/b#1 merged or closed; PARKED/linux removed, PR re-enters the pipeline"
    );
}

#[test]
fn owner_decision_is_never_governed() {
    // Even when every ref is merged and the marker names the label.
    let all = &mut states(&[("a/b#1", MERGED)]);
    assert_eq!(
        judge(
            &group("parked-on: a/b#1"),
            &labels(&["owner-decision"]),
            all
        ),
        Verdict::Wait
    );
    // The marker cannot name it either: the line is malformed.
    assert!(parse_markers("parked-on: a/b#1 label=owner-decision").is_empty());
    // With both labels present only the parked one goes.
    let Verdict::Unpark {
        labels: removed, ..
    } = judge(
        &group("parked-on: a/b#1"),
        &labels(&["owner-decision", "PARKED/mac"]),
        all,
    )
    else {
        panic!("expected unpark");
    };
    assert_eq!(removed, vec!["PARKED/mac".to_owned()]);
}

#[test]
fn label_names_the_governed_label_only() {
    let Verdict::Unpark {
        labels: removed, ..
    } = judge(
        &group("parked-on: a/b#1 label=shipyard:hold"),
        &labels(&["PARKED/mac", "shipyard:hold"]),
        &mut states(&[("a/b#1", MERGED)]),
    )
    else {
        panic!("expected unpark");
    };
    assert_eq!(removed, vec!["shipyard:hold".to_owned()]);
    // Naming a label the PR does not carry governs nothing.
    assert_eq!(
        judge(
            &group("parked-on: a/b#1 label=PARKED/win"),
            &labels(&["PARKED/mac"]),
            &mut states(&[("a/b#1", MERGED)]),
        ),
        Verdict::Wait
    );
}

#[test]
fn malformed_markers_are_ignored() {
    for line in [
        "parked-on:",
        "parked-on: nope",
        "parked-on: a/b",
        "parked-on: a/b#",
        "parked-on: a/b#x",
        "parked-on: a/b#0",
        "parked-on: a/b#1, broken",
        "parked-on: a/b#1 label=",
        "parked-on: a/b#1 label=superseded",
        "parked-on: a/b#1 label=PARKED/a b",
        "see parked-on: a/b#1",
        "> quoted parked-on: a/b#1",
        "parked-on a/b#1",
        "123456789🚀",
    ] {
        assert!(parse_markers(line).is_empty(), "{line:?} must be ignored");
    }
}

#[test]
fn a_valid_line_among_noise_parses_with_case_and_spacing_tolerance() {
    let groups = parse_markers("text\n  Parked-On:  a/b#1 ,c/d#22  label=PARKED/win \nmore");
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].refs.len(), 2);
    assert_eq!(groups[0].label.as_deref(), Some("PARKED/win"));
}

#[test]
fn the_newest_comment_with_a_marker_wins() {
    let comments = vec![
        marker_comment("2026-12-16T10:00:00Z", "parked-on: a/b#1"),
        marker_comment("2026-12-17T10:00:00Z", "parked-on: a/b#2"),
        marker_comment("2026-12-17T11:00:00Z", "just chatting"),
        marker_comment("2026-12-17T12:00:00Z", "parked-on: broken"),
    ];
    let groups = newest_markers(&comments, Some("contributor"));
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].refs[0].text(), "a/b#2");
    assert!(newest_markers(&[], None).is_empty());
}

#[test]
fn a_self_reference_is_ignored_before_an_older_marker_can_be_replaced() {
    let comments = vec![
        marker_comment("2026-12-17T10:00:00Z", "parked-on: a/b#2"),
        marker_comment("2026-12-17T11:00:00Z", "parked-on: A/B#1"),
    ];
    let groups = newest_markers_for_pr(
        &comments,
        PrView {
            author: Some("contributor"),
            labels: &[],
            events: &[],
        },
        "a/b",
        1,
    );
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].refs[0].text(), "a/b#2");
}

#[test]
fn a_marker_before_a_new_label_application_cannot_release_the_new_hold() {
    let comments = vec![marker_comment(
        "2026-12-17T10:00:00Z",
        "parked-on: a/b#1 label=PARKED/mac",
    )];
    let groups = newest_markers_for_pr(
        &comments,
        PrView {
            author: Some("contributor"),
            labels: &[],
            events: &[],
        },
        "x/y",
        2,
    );
    let events = vec![json!({
        "event": "labeled",
        "label": {"name": "PARKED/mac"},
        "created_at": "2026-12-17T11:00:00Z"
    })];
    assert!(!marker_is_current(
        &groups[0],
        &labels(&["PARKED/mac"]),
        &events
    ));
}

#[test]
fn overlapping_marker_lines_fail_closed() {
    let comments = vec![marker_comment(
        "2026-12-17T10:00:00Z",
        "parked-on: a/b#1\nparked-on: a/b#2 label=PARKED/mac",
    )];
    let groups = newest_markers(&comments, Some("contributor"));
    assert!(markers_overlap(&groups, &labels(&["PARKED/mac"])));
}

fn marker_comment(at: &str, body: &str) -> Value {
    let mut comment = comment_by("maintainer", "User", "OWNER", at);
    comment["created_at"] = json!(at);
    comment["body"] = json!(body);
    comment
}

/// A `parked-on: a/b#1` comment created at 10:00 and last updated at `updated`.
fn comment_by(login: &str, kind: &str, association: &str, updated: &str) -> Value {
    json!({
        "created_at": "2026-12-17T10:00:00Z",
        "updated_at": updated,
        "body": "parked-on: a/b#1",
        "user": {"login": login, "type": kind},
        "author_association": association
    })
}

#[test]
fn untrusted_commenters_cannot_unpark_a_pr() {
    let comment = comment_by("random-user", "User", "NONE", "2026-12-17T10:00:00Z");
    assert!(newest_markers(&[comment], Some("contributor")).is_empty());
}

#[test]
fn missing_pr_author_keeps_the_marker_untrusted() {
    let comment = marker_comment("2026-12-17T10:00:00Z", "parked-on: a/b#1");
    assert!(newest_markers(&[comment], None).is_empty());
}

#[test]
fn the_pr_author_cannot_override_a_hold_it_did_not_place() {
    let comment = marker_comment("2026-12-17T10:00:00Z", "parked-on: a/b#1");
    assert!(newest_markers(&[comment], Some("maintainer")).is_empty());
}

#[test]
fn the_fleet_app_can_post_a_marker() {
    let comment = comment_by("shipyard-local[bot]", "Bot", "NONE", "2026-12-17T10:00:00Z");
    assert_eq!(newest_markers(&[comment], Some("contributor")).len(), 1);
}

#[test]
fn the_fleet_app_cannot_unpark_its_own_pr_without_its_own_label_event() {
    let comment = comment_by("shipyard-local[bot]", "Bot", "NONE", "2026-12-17T10:00:00Z");
    assert!(newest_markers(&[comment], Some("shipyard-local")).is_empty());
}

const APP: &str = "shipyard-local[bot]";

/// The newest event applying `shipyard:hold`, by `login` of account `kind`.
fn hold_by(login: &str, kind: &str) -> Value {
    json!({
        "event": "labeled",
        "label": {"name": "shipyard:hold"},
        "actor": {"login": login, "type": kind},
        "created_at": "2026-12-17T09:00:00Z"
    })
}

fn app_marker() -> Value {
    comment_by(APP, "Bot", "NONE", "2026-12-17T10:00:00Z")
}

#[test]
fn the_app_releases_a_hold_it_placed_on_its_own_pr() {
    let held = labels(&["shipyard:hold"]);
    let events = [hold_by(APP, "Bot")];
    let groups = newest_held(&[app_marker()], Some(APP), &held, &events);
    assert_eq!(groups.len(), 1);
    assert!(marker_is_current(&groups[0], &held, &events));
}

#[test]
fn the_app_cannot_release_a_human_hold_on_its_own_pr() {
    let held = labels(&["shipyard:hold"]);
    let events = [hold_by("maintainer", "User")];
    assert!(newest_held(&[app_marker()], Some(APP), &held, &events).is_empty());
}

#[test]
fn a_user_named_like_the_app_does_not_match_an_app_hold() {
    let held = labels(&["shipyard:hold"]);
    let events = [hold_by(APP, "User")];
    assert!(newest_held(&[app_marker()], Some(APP), &held, &events).is_empty());
}

#[test]
fn a_human_author_cannot_release_an_app_hold_on_its_own_pr() {
    let held = labels(&["shipyard:hold"]);
    let events = [hold_by(APP, "Bot")];
    let own = comment_by(
        "contributor",
        "User",
        "COLLABORATOR",
        "2026-12-17T10:00:00Z",
    );
    assert!(newest_held(&[own], Some("contributor"), &held, &events).is_empty());
}

#[test]
fn a_trusted_non_author_releases_any_hold() {
    let held = labels(&["shipyard:hold"]);
    let events = [hold_by(APP, "Bot")];
    let marker = marker_comment("2026-12-17T10:00:00Z", "parked-on: a/b#1");
    assert_eq!(newest_held(&[marker], Some(APP), &held, &events).len(), 1);
}

#[test]
fn an_edited_app_marker_fails_even_when_the_app_placed_the_hold() {
    let held = labels(&["shipyard:hold"]);
    let events = [hold_by(APP, "Bot")];
    let edited = comment_by(APP, "Bot", "NONE", "2026-12-17T10:01:00Z");
    assert!(newest_held(&[edited], Some(APP), &held, &events).is_empty());
}

#[test]
fn a_missing_or_unreadable_label_event_fails_closed() {
    let held = labels(&["shipyard:hold"]);
    let mut no_actor = hold_by(APP, "Bot");
    no_actor.as_object_mut().unwrap().remove("actor");
    let mut no_time = hold_by(APP, "Bot");
    no_time["created_at"] = json!("yesterday");
    for events in [vec![], vec![no_actor], vec![no_time]] {
        assert!(newest_held(&[app_marker()], Some(APP), &held, &events).is_empty());
    }
    // A marker that governs nothing the PR carries has no placer to match.
    let events = [hold_by(APP, "Bot")];
    assert!(newest_held(&[app_marker()], Some(APP), &[], &events).is_empty());
}

#[test]
fn the_newest_hold_decides_who_placed_it() {
    let held = labels(&["shipyard:hold"]);
    let mut human = hold_by("maintainer", "User");
    human["created_at"] = json!("2026-12-17T09:30:00Z");
    let events = [hold_by(APP, "Bot"), human];
    assert!(newest_held(&[app_marker()], Some(APP), &held, &events).is_empty());
}

#[test]
fn edited_marker_comments_are_ignored() {
    let comment = comment_by("maintainer", "User", "OWNER", "2026-12-17T10:01:00Z");
    assert!(newest_markers(&[comment], Some("contributor")).is_empty());
}

#[test]
fn ref_state_reads_prs_and_issues() {
    let open = r#"{"state":"open","pull_request":{"merged_at":null}}"#;
    let merged = r#"{"state":"closed","pull_request":{"merged_at":"2026-12-16T23:24:00Z"}}"#;
    let unmerged = r#"{"state":"closed","pull_request":{"merged_at":null}}"#;
    let issue = r#"{"state":"closed"}"#;
    assert_eq!(parse_state(open), Some(RefState::Open));
    assert_eq!(parse_state(merged), Some(MERGED));
    assert_eq!(parse_state(unmerged), Some(RefState::ClosedUnmerged));
    assert_eq!(parse_state(issue), Some(RefState::Done { issue: true }));
    assert_eq!(parse_state("not json"), None);
    assert_eq!(parse_state(r#"{"state":"weird"}"#), None);
}

#[test]
fn owner_decision_staleness_needs_a_later_repaired_comment() {
    let labeled = DateTime::parse_from_rfc3339("2026-12-16T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let later = vec![json!({"created_at": "2026-12-16T12:00:00Z", "body": "repaired: x at abc"})];
    let earlier = vec![json!({"created_at": "2026-12-16T09:00:00Z", "body": "repaired: x at abc"})];
    let other = vec![json!({"created_at": "2026-12-16T12:00:00Z", "body": "looks fine"})];
    assert!(owner_decision_maybe_stale(&later, labeled));
    assert!(!owner_decision_maybe_stale(&earlier, labeled));
    assert!(!owner_decision_maybe_stale(&other, labeled));
}

#[test]
fn last_labeled_at_takes_the_newest_owner_decision_event() {
    let events = vec![
        json!({"event":"labeled","label":{"name":"owner-decision"},"created_at":"2026-12-15T10:00:00Z"}),
        json!({"event":"labeled","label":{"name":"owner-decision"},"created_at":"2026-12-16T10:00:00Z"}),
        json!({"event":"labeled","label":{"name":"bug"},"created_at":"2026-12-17T10:00:00Z"}),
        json!({"event":"unlabeled","label":{"name":"owner-decision"},"created_at":"2026-12-17T11:00:00Z"}),
    ];
    assert_eq!(
        last_labeled_at(&events).map(|at| at.to_rfc3339()),
        Some("2026-12-16T10:00:00+00:00".to_owned())
    );
    assert_eq!(last_labeled_at(&[]), None);
}
