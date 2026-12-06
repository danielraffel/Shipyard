use std::cell::RefCell;
use std::collections::BTreeMap;

use chrono::TimeZone;
use serde_json::json;

use super::*;

const HEAD: &str = "abcdef1234567890abcdef1234567890abcdef12";
const NEW_HEAD: &str = "1234567890abcdef1234567890abcdef12345678";

fn at(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 6, 12, minute, 0)
        .single()
        .expect("time")
}

fn comment(id: u64, minute: u32, body: &str) -> Comment {
    Comment {
        id,
        at: at(minute),
        body: body.to_owned(),
        trusted: true,
    }
}

fn marker(until: &str) -> String {
    format!("Holding.\nshipyard-hold: until={until} reason=\"waits\" placer=pulp-lead")
}

/// A fake GitHub: one held pull request (#7), target states by label, and
/// every write recorded. Writes named in `fail` return an error.
#[derive(Default)]
struct Fake {
    live: RefCell<LiveHold>,
    targets: BTreeMap<String, Result<TargetState, String>>,
    fail: Vec<&'static str>,
    writes: RefCell<Vec<String>>,
    target_reads: RefCell<u32>,
}

impl Fake {
    fn held(comments: Vec<Comment>) -> Self {
        Self {
            live: RefCell::new(LiveHold {
                open: true,
                head: HEAD.to_owned(),
                labels: vec!["shipyard:hold".to_owned()],
                comments,
                labeled_at: Some(at(10)),
                comments_truncated: false,
            }),
            ..Self::default()
        }
    }

    fn target(mut self, label: &str, state: TargetState) -> Self {
        self.targets.insert(label.to_owned(), Ok(state));
        self
    }

    fn write(&self, what: String, name: &'static str) -> Result<(), String> {
        self.writes.borrow_mut().push(what);
        if self.fail.contains(&name) {
            Err(format!("{name}: HTTP 500"))
        } else {
            Ok(())
        }
    }

    fn writes(&self) -> Vec<String> {
        self.writes.borrow().clone()
    }
}

impl HoldIo for Fake {
    fn read_hold(&self, number: u64) -> Result<LiveHold, String> {
        assert_eq!(number, 7);
        Ok(self.live.borrow().clone())
    }

    fn read_target(&self, target: &Target) -> Result<TargetState, String> {
        *self.target_reads.borrow_mut() += 1;
        self.targets
            .get(&target.label())
            .cloned()
            .unwrap_or_else(|| Err("not found".to_owned()))
    }

    fn post_comment(&self, number: u64, body: &str) -> Result<(), String> {
        let result = self.write(format!("comment #{number}"), "comment");
        if result.is_ok() {
            let mut live = self.live.borrow_mut();
            let id = 1000 + live.comments.len() as u64;
            live.comments.push(comment(id, 50, body));
        }
        result
    }

    fn remove_label(&self, number: u64, label: &str) -> Result<(), String> {
        let result = self.write(format!("unlabel #{number} {label}"), "unlabel");
        if result.is_ok() {
            self.live.borrow_mut().labels.retain(|name| name != label);
        }
        result
    }

    fn add_label(&self, number: u64, label: &str) -> Result<(), String> {
        let result = self.write(format!("label #{number} {label}"), "label");
        if result.is_ok() {
            self.live.borrow_mut().labels.push(label.to_owned());
        }
        result
    }

    fn close(&self, number: u64) -> Result<(), String> {
        let result = self.write(format!("close #{number}"), "close");
        if result.is_ok() {
            self.live.borrow_mut().open = false;
        }
        result
    }
}

/// [`evaluate_one`] with the fake: `may` says whether the pass may act.
fn judge(
    fake: &Fake,
    number: u64,
    mode: Mode,
    may: bool,
    targets: &mut Targets,
) -> (Row, Option<String>) {
    let gate = || {
        if may {
            Ok(())
        } else {
            Err("a dry run writes nothing".to_owned())
        }
    };
    let act = |plan: &Plan| perform(fake, number, plan);
    evaluate_one(fake, number, mode, &gate, targets, &act)
}

fn shadow(fake: &Fake) -> Row {
    judge(fake, 7, Mode::Shadow, false, &mut Targets::new()).0
}

fn enforce(fake: &Fake) -> (Row, Option<String>) {
    judge(fake, 7, Mode::Enforce, true, &mut Targets::new())
}

#[test]
fn merged_condition_true_would_lift_in_shadow() {
    let fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))])
        .target("o/r#5", TargetState::Merged);
    let row = shadow(&fake);
    assert_eq!(row.kind, "structured");
    assert_eq!(row.condition.as_deref(), Some("merged:o/r#5"));
    assert_eq!(row.outcome, "would_lift:merged:o/r#5");
    assert_eq!(row.mode, "shadow");
}

#[test]
fn merged_condition_false_keeps_holding() {
    for state in [TargetState::Open, TargetState::Closed] {
        let fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))]).target("o/r#5", state);
        let (row, error) = enforce(&fake);
        assert_eq!(row.outcome, "holding", "{state:?}");
        assert!(error.is_none());
        assert!(fake.writes().is_empty());
    }
}

#[test]
fn head_changed_true_and_false() {
    let held = Fake::held(vec![comment(
        1,
        10,
        &marker(&format!("head-changed:{HEAD}")),
    )]);
    assert_eq!(shadow(&held).outcome, "holding");
    let moved = Fake::held(vec![comment(
        1,
        10,
        &marker(&format!("head-changed:{HEAD}")),
    )]);
    moved.live.borrow_mut().head = NEW_HEAD.to_owned();
    assert_eq!(
        shadow(&moved).outcome,
        format!("would_lift:head-changed:{HEAD}")
    );
}

#[test]
fn superseded_by_true_and_false() {
    let merged = Fake::held(vec![comment(1, 10, &marker("superseded-by:o/r#9"))])
        .target("o/r#9", TargetState::Merged);
    assert_eq!(shadow(&merged).outcome, "would_close:superseded-by:o/r#9");
    let open = Fake::held(vec![comment(1, 10, &marker("superseded-by:o/r#9"))])
        .target("o/r#9", TargetState::Open);
    assert_eq!(shadow(&open).outcome, "holding");
}

#[test]
fn superseded_by_closes_only_when_the_target_merged_not_when_it_closed() {
    let closed = Fake::held(vec![comment(1, 10, &marker("superseded-by:o/r#9"))])
        .target("o/r#9", TargetState::Closed);
    let (row, error) = enforce(&closed);
    assert_eq!(row.outcome, "holding");
    assert!(error.is_none());
    assert!(closed.writes().is_empty());

    let merged = Fake::held(vec![comment(1, 10, &marker("superseded-by:o/r#9"))])
        .target("o/r#9", TargetState::Merged);
    let (row, error) = enforce(&merged);
    assert_eq!(row.outcome, "closed:superseded-by:o/r#9");
    assert!(error.is_none());
    assert_eq!(
        merged.writes(),
        ["comment #7", "label #7 superseded", "close #7"]
    );
}

#[test]
fn a_malformed_marker_is_reported_and_holds_manually() {
    let fake = Fake::held(vec![comment(
        1,
        10,
        "shipyard-hold: until=merged:o/r#5 reason=\"no placer\"",
    )]);
    let (row, _) = enforce(&fake);
    assert_eq!(row.kind, "manual");
    assert_eq!(row.outcome, "manual");
    assert_eq!(row.malformed, ["comment 1: placer= is missing"]);
    assert!(fake.writes().is_empty());
}

#[test]
fn several_markers_the_newest_valid_one_wins() {
    let fake = Fake::held(vec![
        comment(1, 10, &marker("merged:o/r#5")),
        comment(2, 20, &marker("merged:o/r#6")),
        comment(3, 30, "shipyard-hold: until=nonsense reason=\"x\" placer=y"),
    ])
    .target("o/r#5", TargetState::Merged)
    .target("o/r#6", TargetState::Open);
    let row = shadow(&fake);
    assert_eq!(row.condition.as_deref(), Some("merged:o/r#6"));
    assert_eq!(row.marker_comment, Some(2));
    assert_eq!(row.outcome, "holding");
    assert_eq!(row.malformed.len(), 1);
}

#[test]
fn a_manual_hold_is_untouched() {
    let fake = Fake::held(vec![comment(1, 10, "Holding until the owner looks.")]);
    let (row, error) = enforce(&fake);
    assert_eq!(row.kind, "manual");
    assert_eq!(row.outcome, "manual");
    assert!(error.is_none());
    assert!(fake.writes().is_empty());
    assert_eq!(*fake.target_reads.borrow(), 0);
}

#[test]
fn a_marker_for_an_earlier_hold_does_not_lift_a_later_manual_one() {
    let fake = Fake::held(vec![comment(
        1,
        10,
        &marker(&format!("head-changed:{HEAD}")),
    )]);
    {
        let mut live = fake.live.borrow_mut();
        live.head = NEW_HEAD.to_owned();
        live.labeled_at = Some(at(59));
    }
    let (row, _) = enforce(&fake);
    assert_eq!(row.kind, "manual");
    assert!(fake.writes().is_empty());
}

#[test]
fn shadow_records_without_mutating() {
    let fake = Fake::held(vec![comment(1, 10, &marker("superseded-by:o/r#9"))])
        .target("o/r#9", TargetState::Merged);
    // Shadow mode, even on a pass that may act; and enforce mode on a pass
    // that may not (a dry run or a clamp).
    for (mode, acting) in [
        (Mode::Shadow, true),
        (Mode::Shadow, false),
        (Mode::Enforce, false),
    ] {
        let (row, error) = judge(&fake, 7, mode, acting, &mut Targets::new());
        assert_eq!(row.outcome, "would_close:superseded-by:o/r#9");
        assert!(error.is_none());
    }
    assert!(fake.writes().is_empty());
}

#[test]
fn enforce_mutates_exactly_once() {
    let fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))])
        .target("o/r#5", TargetState::Merged);
    let (row, error) = enforce(&fake);
    assert_eq!(row.outcome, "lifted:merged:o/r#5");
    assert!(error.is_none());
    assert_eq!(fake.writes(), ["comment #7", "unlabel #7 shipyard:hold"]);
    // The next pass reads the label gone and writes nothing.
    let (row, error) = enforce(&fake);
    assert_eq!(row.outcome, "label_gone");
    assert!(error.is_none());
    assert_eq!(fake.writes().len(), 2);
}

#[test]
fn a_failed_lift_is_reported_and_not_retried_within_the_pass() {
    let mut fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))])
        .target("o/r#5", TargetState::Merged);
    fake.fail = vec!["unlabel"];
    let (row, error) = enforce(&fake);
    assert_eq!(row.outcome, "lift_failed:merged:o/r#5");
    assert!(error.expect("error").contains("label removal failed"));
    assert_eq!(fake.writes(), ["comment #7", "unlabel #7 shipyard:hold"]);
    // The next pass retries only the removal: the audit comment it already
    // posted is not posted again.
    fake.fail.clear();
    let (row, error) = enforce(&fake);
    assert_eq!(row.outcome, "lifted:merged:o/r#5");
    assert!(error.is_none());
    assert_eq!(
        fake.writes(),
        [
            "comment #7",
            "unlabel #7 shipyard:hold",
            "unlabel #7 shipyard:hold"
        ]
    );
}

#[test]
fn a_failed_audit_comment_stops_before_the_label_is_removed() {
    let mut fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))])
        .target("o/r#5", TargetState::Merged);
    fake.fail = vec!["comment"];
    let (row, error) = enforce(&fake);
    assert_eq!(row.outcome, "lift_failed:merged:o/r#5");
    assert!(error.is_some());
    assert_eq!(fake.writes(), ["comment #7"]);
}

#[test]
fn a_close_is_refused_while_owner_decision_is_on_the_pull_request() {
    let fake = Fake::held(vec![comment(1, 10, &marker("superseded-by:o/r#9"))])
        .target("o/r#9", TargetState::Merged);
    fake.live
        .borrow_mut()
        .labels
        .push("owner-decision".to_owned());
    let (row, error) = enforce(&fake);
    assert_eq!(row.outcome, "close_refused:superseded-by:o/r#9");
    assert!(error.is_some());
    assert!(fake.writes().is_empty());
}

#[test]
fn an_unreadable_target_or_label_event_holds() {
    let fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))]);
    let (row, _) = enforce(&fake);
    assert_eq!(row.outcome, "unread");
    assert!(fake.writes().is_empty());
    let fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))])
        .target("o/r#5", TargetState::Merged);
    fake.live.borrow_mut().labeled_at = None;
    let (row, _) = enforce(&fake);
    assert_eq!(row.outcome, "unread");
    assert!(fake.writes().is_empty());
}

#[test]
fn a_target_is_read_once_per_pass() {
    let fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))])
        .target("o/r#5", TargetState::Open);
    let mut targets = Targets::new();
    judge(&fake, 7, Mode::Shadow, false, &mut targets);
    judge(&fake, 7, Mode::Shadow, false, &mut targets);
    assert_eq!(*fake.target_reads.borrow(), 1);
}

#[test]
fn the_hold_read_parses_and_binds_to_the_last_label_event() {
    let pull = json!({
        "number": 7,
        "state": "OPEN",
        "headRefOid": HEAD,
        "labels": {"pageInfo": {"hasNextPage": false}, "nodes": [{"name": "shipyard:hold"}]},
        "comments": {
            "pageInfo": {"hasPreviousPage": false},
            "nodes": [
                {"databaseId": 1, "createdAt": "2026-12-06T12:10:00Z", "body": "x",
                 "authorAssociation": "MEMBER", "author": {"__typename": "User", "login": "a"}},
                {"databaseId": 2, "createdAt": "2026-12-06T12:11:00Z", "body": "y",
                 "authorAssociation": "NONE", "author": {"__typename": "Bot", "login": "shipyard-local"}},
                {"databaseId": 4, "createdAt": "2026-12-06T12:11:30Z", "body": "w",
                 "authorAssociation": "NONE", "author": {"__typename": "Bot", "login": "other-app"}},
                {"databaseId": 3, "createdAt": "2026-12-06T12:12:00Z", "body": "z",
                 "authorAssociation": "NONE", "author": {"__typename": "User", "login": "b"}}
            ]
        },
        "timelineItems": {"nodes": [
            {"createdAt": "2026-12-06T11:00:00Z", "label": {"name": "shipyard:hold"}},
            {"createdAt": "2026-12-06T12:09:00Z", "label": {"name": "shipyard:hold"}},
            {"createdAt": "2026-12-06T12:30:00Z", "label": {"name": "bug"}}
        ]}
    });
    let live = parse_hold(&pull, 7).expect("parse");
    assert!(live.open);
    assert_eq!(live.labeled_at, Some(at(9)));
    let trusted: Vec<bool> = live.comments.iter().map(|c| c.trusted).collect();
    assert_eq!(trusted, [true, true, false, false]);
    assert!(parse_hold(&pull, 8).is_err());
    let mut truncated = pull.clone();
    truncated["labels"]["pageInfo"]["hasNextPage"] = json!(true);
    assert!(parse_hold(&truncated, 7).is_err());
}

#[test]
fn the_target_read_counts_merged_only() {
    assert_eq!(
        parse_target(&json!({"state": "MERGED", "merged": true})),
        Ok(TargetState::Merged)
    );
    assert_eq!(
        parse_target(&json!({"state": "CLOSED", "merged": false})),
        Ok(TargetState::Closed)
    );
    assert_eq!(
        parse_target(&json!({"state": "OPEN", "merged": false})),
        Ok(TargetState::Open)
    );
    assert!(parse_target(&json!({"state": "CLOSED"})).is_err());
}

#[test]
fn a_dry_run_a_missing_control_or_a_clamp_may_not_act() {
    assert_eq!(may_act(true, true, None), Ok(()));
    assert!(may_act(false, true, None).is_err());
    assert!(may_act(true, false, None).is_err());
    assert!(
        may_act(true, true, Some("off by owner".to_owned()))
            .expect_err("clamped")
            .contains("autonomy clamp")
    );
}

#[test]
fn a_marker_already_acted_on_does_not_lift_a_quick_manual_re_hold() {
    // Marker at 10, lifted at 12, labelled again by hand at 14: still inside
    // the window, but the marker is spent.
    let marked = marker(&format!("head-changed:{HEAD}"));
    let lifted = crate::structured_hold::audit_body(
        "lift",
        1,
        &crate::structured_hold::parse_line(marked.lines().nth(1).expect("line"))
            .expect("marker")
            .expect("valid"),
        "moved",
    );
    let fake = Fake::held(vec![comment(1, 10, &marked), comment(2, 12, &lifted)]);
    {
        let mut live = fake.live.borrow_mut();
        live.head = NEW_HEAD.to_owned();
        live.labeled_at = Some(at(14));
    }
    let (row, _) = enforce(&fake);
    assert_eq!(row.kind, "manual");
    assert!(fake.writes().is_empty());
    // The same audit comment posted after the label (a failed removal) does
    // not spend it: the next pass finishes the lift.
    fake.live.borrow_mut().labeled_at = Some(at(11));
    let (row, _) = enforce(&fake);
    assert_eq!(row.outcome, format!("lifted:head-changed:{HEAD}"));
    assert_eq!(fake.writes(), ["unlabel #7 shipyard:hold"]);
}

#[test]
fn the_row_carries_the_hold_at_the_top_level() {
    let mut report = PrReport {
        number: 7,
        head_sha: HEAD.to_owned(),
        decision: crate::merge_steward::StewardDecision::Draft,
        mutation: None,
        error: None,
        blocked: super::super::blocked_on::Stall::default(),
        required_checks: Vec::new(),
    };
    let pass = Pass {
        rows: BTreeMap::from([(
            7,
            Row {
                kind: "structured",
                outcome: "would_lift:merged:o/r#5".to_owned(),
                mode: "shadow",
                ..Row::default()
            },
        )]),
        errors: BTreeMap::from([(7, "boom".to_owned())]),
    };
    assert!(attach(&pass, std::slice::from_mut(&mut report)));
    let json = serde_json::to_value(&report).expect("json");
    assert_eq!(
        json["structured_hold"]["outcome"],
        "would_lift:merged:o/r#5"
    );
    assert_eq!(json["structured_hold"]["kind"], "structured");
    assert_eq!(json["error"], "boom");
}
