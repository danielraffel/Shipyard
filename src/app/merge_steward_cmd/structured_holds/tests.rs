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
        fleet_app: true,
        minimized: false,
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
    /// `updatedAt` of #7 in the index; `None` makes the index read fail.
    updated_at: RefCell<Option<String>>,
    fail: Vec<&'static str>,
    writes: RefCell<Vec<String>>,
    hold_reads: RefCell<u32>,
    target_reads: RefCell<u32>,
    rate_limited: bool,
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
                unlabeled_at: None,
                comments_truncated: false,
            }),
            updated_at: RefCell::new(Some("2026-12-06T12:10:00Z".to_owned())),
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
    fn read_index(&self) -> Result<BTreeMap<u64, String>, String> {
        if self.rate_limited {
            return Err("API rate limit exceeded for installation".to_owned());
        }
        self.updated_at
            .borrow()
            .clone()
            .map(|at| BTreeMap::from([(7, at)]))
            .ok_or_else(|| "HTTP 502".to_owned())
    }

    fn read_hold(&self, number: u64) -> Result<LiveHold, String> {
        assert_eq!(number, 7);
        *self.hold_reads.borrow_mut() += 1;
        Ok(self.live.borrow().clone())
    }

    fn read_target(&self, target: &Target) -> Result<TargetState, String> {
        *self.target_reads.borrow_mut() += 1;
        self.targets
            .get(&target.label())
            .cloned()
            .unwrap_or_else(|| Err("not found".to_owned()))
    }

    fn read_release(&self, release: &Release) -> Result<TargetState, String> {
        *self.target_reads.borrow_mut() += 1;
        self.targets
            .get(&release.label())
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
}

/// One pass of [`run_with`] over #7 with the fake. `may` says whether the
/// pass may act; the act is [`perform`] (the steward's adds the guard,
/// tested in `tests/structured_holds.rs`).
fn pass_at(fake: &Fake, mode: Mode, may: bool, state: &mut State, now: DateTime<Utc>) -> Pass {
    let gate = || {
        if may {
            Ok(())
        } else {
            Err("a dry run writes nothing".to_owned())
        }
    };
    let act = |number: u64, plan: &Plan| {
        let (outcome, error) = perform(fake, number, plan);
        Acted::Done(outcome, error)
    };
    run_with(
        fake,
        &PassInput {
            repo: "o/r",
            held: vec![7],
            mode,
            gate: &gate,
            act: &act,
            stop: &|| false,
            now,
        },
        state,
    )
}

fn judge(fake: &Fake, mode: Mode, may: bool, state: &mut State) -> (Row, Option<String>) {
    let mut pass = pass_at(fake, mode, may, state, at(20));
    (pass.rows.remove(&7).expect("row"), pass.errors.remove(&7))
}

fn shadow(fake: &Fake) -> Row {
    judge(fake, Mode::Shadow, false, &mut State::default()).0
}

fn enforce(fake: &Fake) -> (Row, Option<String>) {
    judge(fake, Mode::Enforce, true, &mut State::default())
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
    for state in [
        TargetState::Open,
        TargetState::Closed,
        TargetState::MergedElsewhere,
    ] {
        let fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))]).target("o/r#5", state);
        let (row, error) = enforce(&fake);
        assert_eq!(row.outcome, "holding", "{state:?}");
        assert!(error.is_none());
        assert!(fake.writes().is_empty());
    }
}

#[test]
fn closed_issue_is_revalidated_before_a_lift() {
    let fake = Fake::held(vec![comment(1, 10, &marker("closed:o/r#5"))])
        .target("o/r#5", TargetState::IssueOpen);
    let plan = Plan {
        marker: Marker {
            condition: crate::structured_hold::Condition::Closed(
                Target::parse("o/r#5").expect("target"),
            ),
            reason: "waits".to_owned(),
            placer: "pulp-lead".to_owned(),
            only: false,
        },
        marker_comment: 1,
        evidence: "o/r#5 was closed".to_owned(),
        audited: false,
    };
    let result = revalidate_plan(&fake, HEAD, &plan);
    assert!(
        result.is_err(),
        "an issue reopened after assessment must keep its hold"
    );
    assert!(fake.writes().is_empty());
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
fn superseded_by_is_report_only_in_every_mode() {
    let merged = Fake::held(vec![comment(1, 10, &marker("superseded-by:o/r#9"))])
        .target("o/r#9", TargetState::Merged);
    assert_eq!(shadow(&merged).outcome, "would_close:superseded-by:o/r#9");
    let (row, error) = enforce(&merged);
    assert_eq!(row.outcome, "would_close:superseded-by:o/r#9");
    assert!(error.is_none());
    assert!(merged.writes().is_empty(), "{:?}", merged.writes());
    let open = Fake::held(vec![comment(1, 10, &marker("superseded-by:o/r#9"))])
        .target("o/r#9", TargetState::Open);
    assert_eq!(shadow(&open).outcome, "holding");
}

#[test]
fn superseded_by_reports_only_when_the_target_merged_not_when_it_closed() {
    let closed = Fake::held(vec![comment(1, 10, &marker("superseded-by:o/r#9"))])
        .target("o/r#9", TargetState::Closed);
    let (row, error) = enforce(&closed);
    assert_eq!(row.outcome, "holding");
    assert!(error.is_none());
    assert!(closed.writes().is_empty());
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
        comment(3, 8, "shipyard-hold: until=nonsense reason=\"x\" placer=y"),
        comment(1, 10, &marker("merged:o/r#5")),
        comment(2, 20, &marker("merged:o/r#6")),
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
fn a_marker_before_a_hand_removal_does_not_lift_the_next_hold() {
    let fake = Fake::held(vec![comment(
        1,
        10,
        &marker(&format!("head-changed:{HEAD}")),
    )]);
    {
        let mut live = fake.live.borrow_mut();
        live.head = NEW_HEAD.to_owned();
        live.unlabeled_at = Some(at(12));
        live.labeled_at = Some(at(14));
    }
    let (row, _) = enforce(&fake);
    assert_eq!(row.kind, "manual");
    assert!(fake.writes().is_empty());
}

#[test]
fn shadow_records_without_mutating() {
    let fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))])
        .target("o/r#5", TargetState::Merged);
    // Shadow mode, even on a pass that may act; and enforce mode on a pass
    // that may not (a dry run or a clamp).
    for (mode, acting) in [
        (Mode::Shadow, true),
        (Mode::Shadow, false),
        (Mode::Enforce, false),
    ] {
        let (row, error) = judge(&fake, mode, acting, &mut State::default());
        assert_eq!(row.outcome, "would_lift:merged:o/r#5");
        assert!(error.is_none());
    }
    assert!(fake.writes().is_empty());
}

#[test]
fn enforce_mutates_exactly_once() {
    let fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))])
        .target("o/r#5", TargetState::Merged);
    let mut state = State::default();
    let (row, error) = judge(&fake, Mode::Enforce, true, &mut state);
    assert_eq!(row.outcome, "lifted:merged:o/r#5");
    assert!(error.is_none());
    assert_eq!(fake.writes(), ["comment #7", "unlabel #7 shipyard:hold"]);
    // The next pass reads the label gone and writes nothing.
    let (row, error) = judge(&fake, Mode::Enforce, true, &mut state);
    assert_eq!(row.outcome, "label_gone");
    assert!(error.is_none());
    assert_eq!(fake.writes().len(), 2);
}

#[test]
fn a_failed_lift_is_reported_and_not_retried_within_the_pass() {
    let mut fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))])
        .target("o/r#5", TargetState::Merged);
    fake.fail = vec!["unlabel"];
    let mut state = State::default();
    let (row, error) = judge(&fake, Mode::Enforce, true, &mut state);
    assert_eq!(row.outcome, "lift_failed:merged:o/r#5");
    assert!(error.expect("error").contains("label removal failed"));
    assert_eq!(fake.writes(), ["comment #7", "unlabel #7 shipyard:hold"]);
    // The next pass retries only the removal: the audit comment it already
    // posted is not posted again.
    fake.fail.clear();
    let (row, error) = judge(&fake, Mode::Enforce, true, &mut state);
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
    assert!(state.attempts.is_empty(), "a success clears the count");
}

#[test]
fn a_lift_that_keeps_failing_is_terminal_after_three_attempts() {
    let mut fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))])
        .target("o/r#5", TargetState::Merged);
    fake.fail = vec!["unlabel"];
    let mut state = State::default();
    for _ in 0..3 {
        let (row, error) = judge(&fake, Mode::Enforce, true, &mut state);
        assert_eq!(row.outcome, "lift_failed:merged:o/r#5");
        assert!(error.is_some());
    }
    assert_eq!(fake.writes().len(), 4, "{:?}", fake.writes());
    // Terminal: no write, no error, the row still says it failed.
    for _ in 0..2 {
        let (row, error) = judge(&fake, Mode::Enforce, true, &mut state);
        assert_eq!(row.outcome, "lift_failed:merged:o/r#5");
        assert!(row.evidence.expect("evidence").contains("gave up after 3"));
        assert!(error.is_none());
    }
    assert_eq!(fake.writes().len(), 4);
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
fn an_audit_tag_from_anyone_but_the_fleet_app_is_not_proof() {
    let fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))])
        .target("o/r#5", TargetState::Merged);
    let marker_line =
        crate::structured_hold::parse_line(marker("merged:o/r#5").lines().nth(1).expect("line"))
            .expect("marker")
            .expect("valid");
    let mut forged = comment(
        2,
        11,
        &crate::structured_hold::audit_body(1, &marker_line, "x"),
    );
    forged.fleet_app = false;
    fake.live.borrow_mut().comments.push(forged);
    let (row, _) = enforce(&fake);
    assert_eq!(row.outcome, "lifted:merged:o/r#5");
    assert_eq!(fake.writes(), ["comment #7", "unlabel #7 shipyard:hold"]);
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
fn a_manual_or_holding_row_is_reused_until_updated_at_moves_or_30_minutes_pass() {
    let fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))])
        .target("o/r#5", TargetState::Open);
    let mut state = State::default();
    let first = pass_at(&fake, Mode::Shadow, false, &mut state, at(20));
    assert_eq!(first.rows[&7].outcome, "holding");
    assert!(!first.rows[&7].cached);
    // Same updatedAt, 10 minutes later: no read.
    let second = pass_at(&fake, Mode::Shadow, false, &mut state, at(30));
    assert!(second.rows[&7].cached);
    assert_eq!(*fake.hold_reads.borrow(), 1);
    // updatedAt moved: read again.
    *fake.updated_at.borrow_mut() = Some("2026-12-06T12:31:00Z".to_owned());
    pass_at(&fake, Mode::Shadow, false, &mut state, at(32));
    assert_eq!(*fake.hold_reads.borrow(), 2);
    // Unchanged but 30 minutes on: read again.
    pass_at(&fake, Mode::Shadow, false, &mut state, at(33));
    assert_eq!(*fake.hold_reads.borrow(), 2);
    pass_at(
        &fake,
        Mode::Shadow,
        false,
        &mut state,
        at(32) + Duration::minutes(31),
    );
    assert_eq!(*fake.hold_reads.borrow(), 3);
}

#[test]
fn a_would_lift_row_is_never_cached() {
    let fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))])
        .target("o/r#5", TargetState::Merged);
    let mut state = State::default();
    pass_at(&fake, Mode::Shadow, false, &mut state, at(20));
    pass_at(&fake, Mode::Shadow, false, &mut state, at(21));
    assert_eq!(*fake.hold_reads.borrow(), 2);
    assert!(state.cache.is_empty());
}

#[test]
fn a_rate_limited_read_stops_the_pass_and_is_reported() {
    let fake = Fake {
        rate_limited: true,
        ..Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))])
    };
    let pass = pass_at(&fake, Mode::Shadow, false, &mut State::default(), at(20));
    assert!(
        pass.rate_limit
            .as_deref()
            .is_some_and(|error| error.contains("rate limit")),
        "{pass:?}"
    );
    assert!(pass.rows.is_empty());
    assert_eq!(*fake.hold_reads.borrow(), 0);
}

#[test]
fn a_target_is_read_once_per_pass() {
    let fake = Fake::held(vec![comment(1, 10, &marker("merged:o/r#5"))])
        .target("o/r#5", TargetState::Open);
    let mut targets = Targets::new();
    assess(&fake, "o/r", 7, Mode::Shadow, &mut targets);
    assess(&fake, "o/r", 7, Mode::Shadow, &mut targets);
    assert_eq!(*fake.target_reads.borrow(), 1);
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
fn at_most_five_lifts_per_pass() {
    struct Many(RefCell<Vec<u64>>);
    impl HoldIo for Many {
        fn read_index(&self) -> Result<BTreeMap<u64, String>, String> {
            Err("HTTP 502".to_owned())
        }
        fn read_hold(&self, _: u64) -> Result<LiveHold, String> {
            Ok(LiveHold {
                open: true,
                head: NEW_HEAD.to_owned(),
                labels: vec!["shipyard:hold".to_owned()],
                comments: vec![comment(1, 10, &marker(&format!("head-changed:{HEAD}")))],
                labeled_at: Some(at(10)),
                ..LiveHold::default()
            })
        }
        fn read_target(&self, _: &Target) -> Result<TargetState, String> {
            unreachable!()
        }
        fn read_release(&self, _: &Release) -> Result<TargetState, String> {
            unreachable!("no release condition here")
        }
        fn post_comment(&self, _: u64, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn remove_label(&self, number: u64, _: &str) -> Result<(), String> {
            self.0.borrow_mut().push(number);
            Ok(())
        }
    }
    let io = Many(RefCell::default());
    let act = |number: u64, plan: &Plan| {
        let (outcome, error) = perform(&io, number, plan);
        Acted::Done(outcome, error)
    };
    let pass = run_with(
        &io,
        &PassInput {
            repo: "o/r",
            held: (1..=8).collect(),
            mode: Mode::Enforce,
            gate: &|| Ok(()),
            act: &act,
            stop: &|| false,
            now: at(20),
        },
        &mut State::default(),
    );
    assert_eq!(io.0.borrow().len(), MAX_ACTS_PER_PASS);
    let waiting = pass
        .rows
        .values()
        .filter(|row| row.outcome.starts_with("would_lift:"))
        .count();
    assert_eq!(waiting, 8 - MAX_ACTS_PER_PASS);
}

#[test]
fn the_hold_read_parses_and_binds_to_the_last_label_events() {
    let pull = json!({
        "number": 7,
        "state": "OPEN",
        "headRefOid": HEAD,
        "labels": {"pageInfo": {"hasNextPage": false}, "nodes": [{"name": "shipyard:hold"}]},
        "comments": {
            "pageInfo": {"hasPreviousPage": false},
            "nodes": [
                {"databaseId": 1, "createdAt": "2026-12-06T12:10:00Z", "body": "x", "isMinimized": false,
                 "authorAssociation": "MEMBER", "author": {"__typename": "User", "login": "a"}},
                {"databaseId": 2, "createdAt": "2026-12-06T12:11:00Z", "body": "y", "isMinimized": false,
                 "authorAssociation": "NONE", "author": {"__typename": "Bot", "login": "shipyard-local"}},
                {"databaseId": 4, "createdAt": "2026-12-06T12:11:30Z", "body": "w", "isMinimized": true,
                 "authorAssociation": "NONE", "author": {"__typename": "Bot", "login": "other-app"}},
                {"databaseId": 3, "createdAt": "2026-12-06T12:12:00Z", "body": "z", "isMinimized": false,
                 "authorAssociation": "NONE", "author": {"__typename": "User", "login": "shipyard-local"}}
            ]
        },
        "timelineItems": {"nodes": [
            {"__typename": "LabeledEvent", "createdAt": "2026-12-06T11:00:00Z", "label": {"name": "shipyard:hold"}},
            {"__typename": "UnlabeledEvent", "createdAt": "2026-12-06T11:30:00Z", "label": {"name": "shipyard:hold"}},
            {"__typename": "LabeledEvent", "createdAt": "2026-12-06T12:09:00Z", "label": {"name": "shipyard:hold"}},
            {"__typename": "UnlabeledEvent", "createdAt": "2026-12-06T12:30:00Z", "label": {"name": "bug"}}
        ]}
    });
    let live = parse_hold(&pull, 7).expect("parse");
    assert!(live.open);
    assert_eq!(live.labeled_at, Some(at(9)));
    assert_eq!(
        live.unlabeled_at,
        Some(
            Utc.with_ymd_and_hms(2026, 12, 6, 11, 30, 0)
                .single()
                .expect("t")
        )
    );
    let trusted: Vec<bool> = live.comments.iter().map(|c| c.trusted).collect();
    assert_eq!(trusted, [true, true, false, false]);
    let fleet: Vec<bool> = live.comments.iter().map(|c| c.fleet_app).collect();
    assert_eq!(fleet, [false, true, false, false]);
    assert!(live.comments[2].minimized);
    assert!(parse_hold(&pull, 8).is_err());
    let mut truncated = pull.clone();
    truncated["labels"]["pageInfo"]["hasNextPage"] = json!(true);
    assert!(parse_hold(&truncated, 7).is_err());
    // A malformed comment node is an error, not a dropped comment.
    let mut broken = pull.clone();
    broken["comments"]["nodes"][0]["databaseId"] = json!(null);
    assert!(parse_hold(&broken, 7).is_err());
}

#[test]
fn the_target_read_counts_a_merge_into_the_default_branch_only() {
    let repository = |state: &str, merged: bool, base: &str| {
        json!({"defaultBranchRef": {"name": "main"},
               "pullRequest": {"__typename": "PullRequest", "number": 5, "state": state, "merged": merged, "baseRefName": base}})
    };
    assert_eq!(
        parse_target(&repository("MERGED", true, "main"), 5),
        Ok(TargetState::Merged)
    );
    assert_eq!(
        parse_target(&repository("MERGED", true, "feature/parent"), 5),
        Ok(TargetState::MergedElsewhere)
    );
    assert_eq!(
        parse_target(&repository("CLOSED", false, "main"), 5),
        Ok(TargetState::Closed)
    );
    assert_eq!(
        parse_target(&repository("OPEN", false, "main"), 5),
        Ok(TargetState::Open)
    );
    assert!(parse_target(&repository("OPEN", false, "main"), 6).is_err());
    let issue = |state: &str| {
        json!({"defaultBranchRef": {"name": "main"},
               "pullRequest": {"__typename": "Issue", "number": 5, "issueState": state,
                                "timelineItems": {"nodes": [{"actor": {"__typename": "Bot", "login": "shipyard-local[bot]"}}]}}})
    };
    assert_eq!(
        parse_target(&issue("CLOSED"), 5),
        Ok(TargetState::IssueClosed)
    );
    assert_eq!(parse_target(&issue("OPEN"), 5), Ok(TargetState::IssueOpen));
    assert!(parse_target(&json!({"pullRequest": {"number": 5}}), 5).is_err());
}

#[test]
fn target_parser_rejects_mixed_variants_and_untrusted_issue_closers() {
    let mixed = json!({"defaultBranchRef": {"name": "main"},
        "pullRequest": {"__typename": "Issue", "number": 5, "issueState": "CLOSED",
                         "merged": true, "timelineItems": {"nodes": [{"actor": {"__typename": "Bot", "login": "shipyard[bot]"}}]}}});
    assert!(parse_target(&mixed, 5).is_err());
    let untrusted = json!({"pullRequest": {"__typename": "Issue", "number": 5,
        "issueState": "CLOSED", "timelineItems": {"nodes": [{"actor": {"__typename": "User", "login": "contributor"}}]}}});
    assert!(parse_target(&untrusted, 5).is_err());
}

const RELEASED: &str = "released:o/r@v1.2.0";

#[test]
fn a_release_hold_lifts_only_for_the_published_release() {
    let held = || Fake::held(vec![comment(1, 10, &marker(RELEASED))]);
    for (state, outcome) in [
        (TargetState::NoRelease, "holding"),
        (TargetState::ReleaseDraft, "holding"),
        (TargetState::Merged, "unread"),
    ] {
        let fake = held().target("o/r@v1.2.0", state);
        let (row, error) = enforce(&fake);
        assert_eq!(row.outcome, outcome, "{state:?}");
        assert!(error.is_none() && fake.writes().is_empty());
    }
    let unreadable = held();
    assert_eq!(enforce(&unreadable).0.outcome, "unread");
    assert!(unreadable.writes().is_empty());
    // Another tag, also one that differs only in case, is another release.
    let other = held().target("o/r@V1.2.0", TargetState::ReleasePublished);
    assert_eq!(enforce(&other).0.outcome, "unread");

    let fake = held().target("o/r@v1.2.0", TargetState::ReleasePublished);
    assert_eq!(
        shadow(&fake).outcome,
        format!("would_lift:{RELEASED}"),
        "shadow only reports"
    );
    assert!(fake.writes().is_empty());
    assert_eq!(enforce(&fake).0.outcome, format!("lifted:{RELEASED}"));
    assert_eq!(fake.writes(), ["comment #7", "unlabel #7 shipyard:hold"]);
}

#[test]
fn a_release_is_read_again_before_the_lift() {
    let published = Fake::held(Vec::new()).target("o/r@v1.2.0", TargetState::ReleasePublished);
    let plan = Plan {
        marker: Marker {
            condition: Condition::parse(RELEASED).expect("condition"),
            reason: "waits".to_owned(),
            placer: "pulp-lead".to_owned(),
            only: false,
        },
        marker_comment: 1,
        evidence: "o/r@v1.2.0 was published".to_owned(),
        audited: false,
    };
    assert!(revalidate_plan(&published, HEAD, &plan).is_ok());
    for fake in [
        Fake::held(Vec::new()).target("o/r@v1.2.0", TargetState::ReleaseDraft),
        Fake::held(Vec::new()).target("o/r@v1.2.0", TargetState::NoRelease),
        Fake::held(Vec::new()),
    ] {
        assert!(revalidate_plan(&fake, HEAD, &plan).is_err());
    }
}

/// The first two answers are GitHub's, for a published release and for a tag
/// that has none.
#[test]
fn the_release_read_calls_nothing_published_that_it_cannot_prove() {
    let read = |raw: &str| {
        let answer: Value = serde_json::from_str(raw).expect("JSON");
        parse_release(&answer, "v1.2.0")
    };
    assert_eq!(
        read(
            r#"{"release":{"tagName":"v1.2.0","isDraft":false,"publishedAt":"2026-12-29T03:55:24Z"}}"#
        ),
        Ok(TargetState::ReleasePublished)
    );
    assert_eq!(read(r#"{"release":null}"#), Ok(TargetState::NoRelease));
    assert_eq!(
        read(r#"{"release":{"tagName":"v1.2.0","isDraft":true,"publishedAt":null}}"#),
        Ok(TargetState::ReleaseDraft)
    );
    for unproven in [
        "{}",
        r#"{"release":{}}"#,
        r#"{"release":{"tagName":"v1.2.0","publishedAt":"2026-12-29T03:55:24Z"}}"#,
        r#"{"release":{"tagName":"v1.2.0","isDraft":false,"publishedAt":null}}"#,
        r#"{"release":{"tagName":"v1.2.0","isDraft":false,"publishedAt":"soon"}}"#,
        r#"{"release":{"tagName":"v1.2.1","isDraft":false,"publishedAt":"2026-12-29T03:55:24Z"}}"#,
    ] {
        assert!(read(unproven).is_err(), "{unproven}");
    }
}

#[test]
fn a_met_condition_does_not_lift_when_the_reason_names_another_pull_request() {
    let line = |reason: &str, more: &str| {
        format!("shipyard-hold: until=merged:o/r#5 reason=\"{reason}\" placer=lead{more}")
    };
    let run = |text: &str| {
        let fake = Fake::held(vec![comment(1, 10, text)]).target("o/r#5", TargetState::Merged);
        let (row, error) = enforce(&fake);
        assert!(error.is_none());
        (row, fake.writes().len())
    };
    let (row, writes) = run(&line("needs #5 and acme/engine#9", ""));
    assert_eq!(row.outcome, "check_reason:merged:o/r#5");
    assert!(row.evidence.expect("evidence").contains("acme/engine#9"));
    assert_eq!(writes, 0);
    // Confirmed by the placer; and a reason that names only the condition's
    // pull request and the held one.
    for text in [
        line("needs #5 and acme/engine#9", " only=yes"),
        line("#5 is the base of #7", ""),
    ] {
        let (row, writes) = run(&text);
        assert_eq!(row.outcome, "lifted:merged:o/r#5", "{text}");
        assert_eq!(writes, 2);
    }
    // While the condition is not met, the row says only that.
    let fake =
        Fake::held(vec![comment(1, 10, &line("also #9", ""))]).target("o/r#5", TargetState::Open);
    assert_eq!(shadow(&fake).outcome, "holding");
}

/// Answers GitHub gave to [`TARGET_QUERY`], shortened to other numbers.
#[test]
fn the_target_read_accepts_recorded_answers() {
    let read = |raw: &str| {
        let answer: Value = serde_json::from_str(raw).expect("recorded JSON");
        parse_target(&answer["data"]["repository"], 5)
    };
    assert_eq!(
        read(
            r#"{"data":{"repository":{"defaultBranchRef":{"name":"main"},"pullRequest":{"__typename":"Issue","number":5,"issueState":"OPEN","timelineItems":{"nodes":[]}}}}}"#
        ),
        Ok(TargetState::IssueOpen)
    );
    assert_eq!(
        read(
            r#"{"data":{"repository":{"defaultBranchRef":{"name":"main"},"pullRequest":{"__typename":"PullRequest","number":5,"state":"MERGED","merged":true,"baseRefName":"main"}}}}"#
        ),
        Ok(TargetState::Merged)
    );
    // Closed by a bot that is not the fleet App.
    assert!(
        read(
            r#"{"data":{"repository":{"defaultBranchRef":{"name":"main"},"pullRequest":{"__typename":"Issue","number":5,"issueState":"CLOSED","timelineItems":{"nodes":[{"actor":{"__typename":"Bot","login":"github-actions"}}]}}}}}"#
        )
        .is_err()
    );
    // A closer whose account is gone, and no event at all.
    for nodes in [json!([{"actor": null}]), json!([])] {
        let issue = json!({"pullRequest": {"__typename": "Issue", "number": 5,
            "issueState": "CLOSED", "timelineItems": {"nodes": nodes}}});
        assert!(parse_target(&issue, 5).is_err());
    }
}

/// GitHub's `Issue` has no such field, and asking for it fails the whole read.
#[test]
fn the_target_query_asks_only_for_fields_an_issue_has() {
    assert!(!TARGET_QUERY.contains("closedBy"));
}

#[test]
fn closed_issue_does_not_require_default_branch() {
    let issue = json!({"defaultBranchRef": null,
        "pullRequest": {"__typename": "Issue", "number": 5, "issueState": "CLOSED",
                         "timelineItems": {"nodes": [{"actor": {"__typename": "Bot", "login": "shipyard-local[bot]"}}]}}});
    assert_eq!(parse_target(&issue, 5), Ok(TargetState::IssueClosed));
}

#[test]
fn the_index_read_refuses_a_truncated_or_malformed_list() {
    let ok = json!({"pullRequests": {"pageInfo": {"hasNextPage": false},
        "nodes": [{"number": 7, "updatedAt": "2026-12-06T12:10:00Z"}]}});
    assert_eq!(
        parse_index(&ok),
        Ok(BTreeMap::from([(7, "2026-12-06T12:10:00Z".to_owned())]))
    );
    let mut more = ok.clone();
    more["pullRequests"]["pageInfo"]["hasNextPage"] = json!(true);
    assert!(parse_index(&more).is_err());
    let mut broken = ok.clone();
    broken["pullRequests"]["nodes"][0]["updatedAt"] = json!(null);
    assert!(parse_index(&broken).is_err());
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
                kind: "structured".to_owned(),
                outcome: "would_lift:merged:o/r#5".to_owned(),
                mode: "shadow".to_owned(),
                ..Row::default()
            },
        )]),
        errors: BTreeMap::from([(7, "boom".to_owned())]),
        rate_limit: None,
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

#[test]
fn a_marker_already_lifted_does_not_lift_a_quick_manual_re_hold() {
    // Marker at 10, lifted at 12, labelled again by hand at 14: inside the
    // window, but the fleet App's audit comment spends the marker.
    let marked = marker(&format!("head-changed:{HEAD}"));
    let parsed = crate::structured_hold::parse_line(marked.lines().nth(1).expect("line"))
        .expect("marker")
        .expect("valid");
    let lifted = crate::structured_hold::audit_body(1, &parsed, "moved");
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
