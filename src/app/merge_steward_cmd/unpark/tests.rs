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

/// Selection for a pull request no marker can name.
fn newest_markers(comments: &[Value], author: Option<&str>) -> Vec<Group> {
    newest_markers_for_pr(comments, author, "o/self", 0)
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
fn the_comment_matches_the_documented_text() {
    let refs = vec![parse_ref("o/r#7").unwrap()];
    assert_eq!(
        unparked_comment(&refs, true, &labels(&["PARKED/x"])),
        "unparked: o/r#7 merged; PARKED/x removed, PR re-enters the pipeline"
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
    let groups = newest_markers_for_pr(&comments, Some("contributor"), "a/b", 1);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].refs[0].text(), "a/b#2");
}

#[test]
fn a_marker_before_a_new_label_application_cannot_release_the_new_hold() {
    let comments = vec![marker_comment(
        "2026-12-17T10:00:00Z",
        "parked-on: a/b#1 label=PARKED/mac",
    )];
    let groups = newest_markers_for_pr(&comments, Some("contributor"), "x/y", 2);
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
    json!({
        "created_at": at,
        "updated_at": at,
        "body": body,
        "user": {"login": "maintainer", "type": "User"},
        "author_association": "OWNER"
    })
}

#[test]
fn untrusted_commenters_cannot_unpark_a_pr() {
    let comment = json!({
        "created_at": "2026-12-17T10:00:00Z",
        "updated_at": "2026-12-17T10:00:00Z",
        "body": "parked-on: a/b#1",
        "user": {"login": "random-user", "type": "User"},
        "author_association": "NONE"
    });
    assert!(newest_markers(&[comment], Some("contributor")).is_empty());
}

#[test]
fn missing_pr_author_keeps_the_marker_untrusted() {
    let comment = marker_comment("2026-12-17T10:00:00Z", "parked-on: a/b#1");
    assert!(newest_markers(&[comment], None).is_empty());
}

#[test]
fn the_pr_author_cannot_override_a_trusted_marker() {
    let comment = marker_comment("2026-12-17T10:00:00Z", "parked-on: a/b#1");
    assert!(newest_markers(&[comment], Some("maintainer")).is_empty());
}

#[test]
fn the_fleet_app_can_post_a_marker() {
    let comment = json!({
        "created_at": "2026-12-17T10:00:00Z",
        "updated_at": "2026-12-17T10:00:00Z",
        "body": "parked-on: a/b#1",
        "user": {"login": "shipyard-local[bot]", "type": "Bot"},
        "author_association": "NONE"
    });
    assert_eq!(newest_markers(&[comment], Some("contributor")).len(), 1);
}

#[test]
fn the_fleet_app_cannot_unpark_its_own_pr() {
    let comment = json!({
        "created_at": "2026-12-17T10:00:00Z",
        "updated_at": "2026-12-17T10:00:00Z",
        "body": "parked-on: a/b#1",
        "user": {"login": "shipyard-local[bot]", "type": "Bot"},
        "author_association": "NONE"
    });
    assert!(newest_markers(&[comment], Some("shipyard-local")).is_empty());
}

#[test]
fn edited_marker_comments_are_ignored() {
    let comment = json!({
        "created_at": "2026-12-17T10:00:00Z",
        "updated_at": "2026-12-17T10:01:00Z",
        "body": "parked-on: a/b#1",
        "user": {"login": "maintainer", "type": "User"},
        "author_association": "OWNER"
    });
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
fn negative_control_flipping_one_input_flips_the_outcome() {
    let marker = group("parked-on: a/b#1");
    let held = labels(&["PARKED/mac"]);
    assert!(matches!(
        judge(&marker, &held, &mut states(&[("a/b#1", MERGED)])),
        Verdict::Unpark { .. }
    ));
    assert_eq!(
        judge(&marker, &held, &mut states(&[("a/b#1", RefState::Open)])),
        Verdict::Wait
    );
    assert_eq!(
        judge(
            &marker,
            &labels(&["bug"]),
            &mut states(&[("a/b#1", MERGED)])
        ),
        Verdict::Wait
    );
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
