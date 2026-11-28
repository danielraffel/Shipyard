//! [`p_owned`] against served activity logs and compares: every fail-closed
//! branch returns `Err`, and each has a control that settles.

use std::collections::BTreeMap;

use serde_json::json;

use super::{MAX_PUSHES_READ, p_owned};
use crate::app::merge_steward_cmd::carried_commits::{CommitList, OpenPr};

const ZERO: &str = "0000000000000000000000000000000000000000";
const BASE_TIP: &str = "b000000000000000000000000000000000000000";
const C: &str = "c100000000000000000000000000000000000000";
const Q_HEAD: &str = "c200000000000000000000000000000000000000";
const X: &str = "c300000000000000000000000000000000000000";
const P_BRANCH: &str = "feature/p";
const Q_BRANCH: &str = "feature/q";

fn q(created_at: &str, cross_repository: bool) -> OpenPr {
    OpenPr {
        number: 21,
        head_ref: Q_BRANCH.to_owned(),
        base_ref: "main".to_owned(),
        head_sha: Q_HEAD.to_owned(),
        cross_repository,
        author: None,
        commits: CommitList::Complete([C, Q_HEAD].iter().map(|sha| (*sha).to_owned()).collect()),
        stacked_on: None,
        created_at: Some(created_at.parse().expect("time")),
    }
}

/// `(hour, kind, before, after)`.
type Entry = (u32, &'static str, &'static str, &'static str);

fn entry((hour, kind, before, after): &Entry, branch: &str) -> String {
    json!({"at": format!("2026-11-27T{hour:02}:00:00Z"), "kind": kind, "before": before,
        "after": after, "ref": format!("refs/heads/{branch}")})
    .to_string()
}

/// A served world: each branch's log, and `main...sha` as a list of commits
/// (or `None` for a compare over the cap).
struct World {
    logs: BTreeMap<&'static str, Vec<Entry>>,
    compares: BTreeMap<&'static str, Option<Vec<&'static str>>>,
}

impl World {
    /// P created at C (hour 1); Q created at its head, holding C (hour 2).
    fn parent_first() -> Self {
        Self {
            logs: BTreeMap::from([
                (P_BRANCH, vec![(1, "branch_creation", ZERO, C)]),
                (Q_BRANCH, vec![(2, "branch_creation", ZERO, Q_HEAD)]),
            ]),
            compares: BTreeMap::from([
                (C, Some(vec![C])),
                (Q_HEAD, Some(vec![C, Q_HEAD])),
                (X, Some(vec![X])),
            ]),
        }
    }

    fn settle(&self, q: &OpenPr, p_cross_repository: bool) -> Result<Vec<String>, String> {
        let run_gh = |argv: &[String]| -> Result<String, String> {
            let joined = argv.join(" ");
            if joined.contains("/activity?") {
                for (branch, entries) in &self.logs {
                    if joined.contains(&format!("ref=refs/heads/{branch}&")) {
                        // Newest first, as GitHub serves `direction=desc`.
                        return Ok(entries
                            .iter()
                            .rev()
                            .map(|logged| entry(logged, branch))
                            .collect::<Vec<_>>()
                            .join("\n"));
                    }
                }
                return Err("no log".to_owned());
            }
            for (sha, commits) in &self.compares {
                if joined.contains(&format!("compare/main...{sha}?")) {
                    return Ok(match commits {
                        Some(commits) => json!({
                            "total": commits.len(), "merge_base": BASE_TIP,
                            "commits": commits.iter().map(|sha| json!({"sha": sha, "parents": [BASE_TIP]})).collect::<Vec<_>>(),
                        }),
                        None => json!({"total": 300, "merge_base": BASE_TIP, "commits": []}),
                    }
                    .to_string());
                }
            }
            Err(format!("not served: {joined}"))
        };
        p_owned(
            &run_gh,
            "o/r",
            "main",
            P_BRANCH,
            p_cross_repository,
            q,
            &[C.to_owned()],
            &mut BTreeMap::new(),
            &mut BTreeMap::new(),
        )
        .map(|owned| owned.into_iter().collect())
    }
}

const OPENED: &str = "2026-11-27T23:00:00Z";

#[test]
fn the_control_world_settles_c_as_ps() {
    assert_eq!(
        World::parent_first().settle(&q(OPENED, false), false),
        Ok(vec![C.to_owned()])
    );
}

#[test]
fn a_cross_repository_branch_fails_closed() {
    let world = World::parent_first();
    assert!(
        world.settle(&q(OPENED, true), false).is_err(),
        "Q from a fork"
    );
    assert!(
        world.settle(&q(OPENED, false), true).is_err(),
        "P from a fork"
    );
}

#[test]
fn a_log_over_the_entry_cap_fails_closed() {
    let mut world = World::parent_first();
    let mut entries = vec![(1, "branch_creation", ZERO, C)];
    entries.extend((0..MAX_PUSHES_READ).map(|_| (1, "push", C, C)));
    world.logs.insert(P_BRANCH, entries);
    let error = world
        .settle(&q(OPENED, false), false)
        .expect_err("over the cap");
    assert!(error.contains("over the"), "{error}");
}

#[test]
fn an_over_cap_compare_while_walking_a_log_fails_closed() {
    let mut world = World::parent_first();
    world.compares.insert(C, None);
    let error = world
        .settle(&q(OPENED, false), false)
        .expect_err("over-cap compare");
    assert!(error.contains("over the read cap"), "{error}");
}

#[test]
fn a_log_that_never_shows_q_holding_c_fails_closed() {
    // The review's probe: Q's log shows only a creation at an unrelated
    // commit; P took C at hour 2. Q's head holds C, so the log is incomplete.
    let mut world = World::parent_first();
    world
        .logs
        .insert(P_BRANCH, vec![(2, "branch_creation", ZERO, C)]);
    world
        .logs
        .insert(Q_BRANCH, vec![(1, "branch_creation", ZERO, X)]);
    assert!(world.settle(&q(OPENED, false), false).is_err());

    // Even when the log's last entry names Q's head, a log whose entries up to
    // P's arrival never show C, and that has nothing after it, contradicts
    // Q's own diff.
    world
        .logs
        .insert(Q_BRANCH, vec![(1, "branch_creation", ZERO, Q_HEAD)]);
    world.compares.insert(Q_HEAD, Some(vec![Q_HEAD]));
    let error = world
        .settle(&q(OPENED, false), false)
        .expect_err("incomplete");
    assert!(error.contains("does not show it holding"), "{error}");

    // Control: Q's branch reaching its head after P's arrival settles C as P's.
    world.logs.insert(
        Q_BRANCH,
        vec![(1, "branch_creation", ZERO, X), (3, "push", X, Q_HEAD)],
    );
    world.compares.insert(Q_HEAD, Some(vec![C, Q_HEAD]));
    assert_eq!(
        world.settle(&q(OPENED, false), false),
        Ok(vec![C.to_owned()])
    );
}

#[test]
fn a_gap_in_qs_log_fails_closed() {
    let mut world = World::parent_first();
    world.logs.insert(
        Q_BRANCH,
        vec![
            (2, "branch_creation", ZERO, X),
            (3, "push", BASE_TIP, Q_HEAD),
        ],
    );
    let error = world.settle(&q(OPENED, false), false).expect_err("gap");
    assert!(error.contains("skips"), "{error}");

    // Control: the same entries chained.
    world.logs.insert(
        Q_BRANCH,
        vec![(2, "branch_creation", ZERO, X), (3, "push", X, Q_HEAD)],
    );
    assert_eq!(
        world.settle(&q(OPENED, false), false),
        Ok(vec![C.to_owned()])
    );
}

#[test]
fn a_q_branch_created_after_its_pull_request_was_opened_fails_closed() {
    // Renamed or recreated: Q's branch log starts after Q was opened.
    let world = World::parent_first();
    let error = world
        .settle(&q("2026-11-27T01:30:00Z", false), false)
        .expect_err("rename");
    assert!(error.contains("renamed or recreated"), "{error}");
}

#[test]
fn a_log_that_has_not_reached_qs_listed_head_fails_closed() {
    // Q's log ends at X (after P's arrival) while the listing names Q_HEAD:
    // the log lags the branch.
    let mut world = World::parent_first();
    world
        .logs
        .insert(P_BRANCH, vec![(2, "branch_creation", ZERO, C)]);
    world.logs.insert(
        Q_BRANCH,
        vec![
            (1, "branch_creation", ZERO, BASE_TIP),
            (3, "push", BASE_TIP, X),
        ],
    );
    world.compares.insert(BASE_TIP, Some(Vec::new()));
    let error = world
        .settle(&q(OPENED, false), false)
        .expect_err("lagging log");
    assert!(error.contains("has not reached"), "{error}");
}

#[test]
fn a_gap_in_ps_log_fails_closed() {
    // Review 1754-r3-f1: P's branch was created at C (hour 1) and deleted
    // (hour 2); its re-creation is missing, and a push from B to C follows
    // (hour 4). Q's complete log first holds C at hour 3. P's earlier life
    // must not be credited.
    let mut world = World::parent_first();
    world.logs.insert(
        P_BRANCH,
        vec![
            (1, "branch_creation", ZERO, C),
            (2, "branch_deletion", C, ZERO),
            (4, "push", BASE_TIP, C),
        ],
    );
    world
        .logs
        .insert(Q_BRANCH, vec![(3, "branch_creation", ZERO, Q_HEAD)]);
    let error = world
        .settle(&q(OPENED, false), false)
        .expect_err("gap in P's log");
    assert!(error.contains("skips"), "{error}");

    // Control: the re-creation logged (after Q's arrival), the log settles
    // and C is Q's.
    world.logs.insert(
        P_BRANCH,
        vec![
            (1, "branch_creation", ZERO, C),
            (2, "branch_deletion", C, ZERO),
            (3, "branch_creation", ZERO, BASE_TIP),
            (4, "push", BASE_TIP, C),
        ],
    );
    world.compares.insert(BASE_TIP, Some(Vec::new()));
    assert_eq!(world.settle(&q(OPENED, false), false), Ok(Vec::new()));
}

#[test]
fn a_deletion_with_no_later_creation_in_ps_log_fails_closed() {
    let mut world = World::parent_first();
    world.logs.insert(
        P_BRANCH,
        vec![
            (1, "branch_creation", ZERO, C),
            (2, "branch_deletion", C, ZERO),
        ],
    );
    let error = world.settle(&q(OPENED, false), false).expect_err("deleted");
    assert!(error.contains("no creation after it"), "{error}");
}

#[test]
fn the_activity_read_is_one_bounded_page() {
    // Review 1754-r3-f3: one page, newest first, one entry over the cap, and
    // never paginated; a full page is refused.
    let argvs = std::cell::RefCell::new(Vec::new());
    let full_page = (0..=MAX_PUSHES_READ)
        .map(|_| entry(&(1, "push", C, C), P_BRANCH))
        .collect::<Vec<_>>()
        .join("\n");
    let run_gh = |argv: &[String]| -> Result<String, String> {
        argvs.borrow_mut().push(argv.join(" "));
        Ok(full_page.clone())
    };
    let error = p_owned(
        &run_gh,
        "o/r",
        "main",
        P_BRANCH,
        false,
        &q(OPENED, false),
        &[C.to_owned()],
        &mut BTreeMap::new(),
        &mut BTreeMap::new(),
    )
    .expect_err("over the cap");
    assert!(error.contains("over the read cap"), "{error}");
    let argvs = argvs.into_inner();
    assert_eq!(argvs.len(), 1, "one read: {argvs:?}");
    assert!(!argvs[0].contains("--paginate"), "{}", argvs[0]);
    assert!(
        argvs[0].contains(&format!("direction=desc&per_page={}", MAX_PUSHES_READ + 1)),
        "{}",
        argvs[0]
    );
}

#[test]
fn a_deletion_in_the_same_second_as_ps_creation_fails_closed() {
    // Review 1754-r3-f1 again: P created at C and deleted in the same second
    // (hour 1); its later re-creation on C is missing from the log. Q's
    // complete log first holds C at hour 3. A timestamp comparison let the
    // old creation stand; log order does not.
    let mut world = World::parent_first();
    world.logs.insert(
        P_BRANCH,
        vec![
            (1, "branch_creation", ZERO, C),
            (1, "branch_deletion", C, ZERO),
        ],
    );
    world
        .logs
        .insert(Q_BRANCH, vec![(3, "branch_creation", ZERO, Q_HEAD)]);
    let error = world.settle(&q(OPENED, false), false).expect_err("deleted");
    assert!(error.contains("no creation after it"), "{error}");
}

#[test]
fn a_deletion_and_re_creation_in_one_second_is_ambiguous() {
    // Deleted and created again in the same second: which life the creation
    // starts cannot be confirmed by time, so nothing is settled.
    let mut world = World::parent_first();
    world.logs.insert(
        P_BRANCH,
        vec![
            (0, "branch_creation", ZERO, BASE_TIP),
            (1, "branch_deletion", BASE_TIP, ZERO),
            (1, "branch_creation", ZERO, C),
        ],
    );
    world.compares.insert(BASE_TIP, Some(Vec::new()));
    let error = world
        .settle(&q(OPENED, false), false)
        .expect_err("ambiguous");
    assert!(error.contains("same second"), "{error}");

    // Control: the re-creation a second later settles C as P's.
    world.logs.insert(
        P_BRANCH,
        vec![
            (0, "branch_creation", ZERO, BASE_TIP),
            (1, "branch_deletion", BASE_TIP, ZERO),
            (2, "branch_creation", ZERO, C),
        ],
    );
    world
        .logs
        .insert(Q_BRANCH, vec![(3, "branch_creation", ZERO, Q_HEAD)]);
    assert_eq!(
        world.settle(&q(OPENED, false), false),
        Ok(vec![C.to_owned()])
    );
}

#[test]
fn a_push_in_the_same_second_as_ps_creation_is_ambiguous() {
    let mut world = World::parent_first();
    world.logs.insert(
        P_BRANCH,
        vec![
            (1, "branch_creation", ZERO, BASE_TIP),
            (1, "push", BASE_TIP, C),
        ],
    );
    world.compares.insert(BASE_TIP, Some(Vec::new()));
    let error = world
        .settle(&q(OPENED, false), false)
        .expect_err("ambiguous");
    assert!(error.contains("same second"), "{error}");

    // Control: the push a second later settles.
    world.logs.insert(
        P_BRANCH,
        vec![
            (0, "branch_creation", ZERO, BASE_TIP),
            (1, "push", BASE_TIP, C),
        ],
    );
    assert_eq!(
        world.settle(&q(OPENED, false), false),
        Ok(vec![C.to_owned()])
    );
}

#[test]
fn a_log_that_runs_backwards_in_time_fails_closed() {
    let mut world = World::parent_first();
    world.logs.insert(
        P_BRANCH,
        vec![
            (1, "branch_creation", ZERO, BASE_TIP),
            (0, "push", BASE_TIP, C),
        ],
    );
    world.compares.insert(BASE_TIP, Some(Vec::new()));
    let error = world
        .settle(&q(OPENED, false), false)
        .expect_err("backwards");
    assert!(error.contains("backwards"), "{error}");
}

#[test]
fn every_malformed_activity_entry_fails_the_whole_log_closed() {
    // Review 1754-r5-f1 and its class: every field present, well typed and
    // consistent with its kind, or the log is unreadable. Nothing is skipped.
    let good = || {
        json!({"at": "2026-11-27T01:00:00Z", "kind": "push", "before": X, "after": C,
            "ref": format!("refs/heads/{P_BRANCH}")})
    };
    let with = |field: &str, value: serde_json::Value| {
        let mut entry = good();
        entry[field] = value;
        entry
    };
    let without = |field: &str| {
        let mut entry = good();
        entry.as_object_mut().expect("object").remove(field);
        entry
    };
    let cases: Vec<(&str, String)> = vec![
        ("not JSON", "{not json".to_owned()),
        ("no at", without("at").to_string()),
        ("at not a string", with("at", json!(7)).to_string()),
        ("at not a time", with("at", json!("yesterday")).to_string()),
        ("no kind", without("kind").to_string()),
        ("kind not a string", with("kind", json!(null)).to_string()),
        ("unknown kind", with("kind", json!("tag_push")).to_string()),
        ("no before", without("before").to_string()),
        ("before not a sha", with("before", json!("c1")).to_string()),
        (
            "before not hex",
            with("before", json!("z".repeat(40))).to_string(),
        ),
        ("no after", without("after").to_string()),
        ("after not a sha", with("after", json!(42)).to_string()),
        ("no ref", without("ref").to_string()),
        (
            "ref not a string",
            with("ref", json!(["refs/heads/x"])).to_string(),
        ),
        (
            "ref of another branch",
            with("ref", json!("refs/heads/other")).to_string(),
        ),
        (
            "push to the zero sha",
            with("after", json!(ZERO)).to_string(),
        ),
        (
            "push from the zero sha",
            with("before", json!(ZERO)).to_string(),
        ),
        (
            "force push to the zero sha",
            json!({"at": "2026-11-27T01:00:00Z", "kind": "force_push", "before": X,
                "after": ZERO, "ref": format!("refs/heads/{P_BRANCH}")})
            .to_string(),
        ),
        (
            "creation from a commit",
            json!({"at": "2026-11-27T01:00:00Z", "kind": "branch_creation", "before": X,
                "after": C, "ref": format!("refs/heads/{P_BRANCH}")})
            .to_string(),
        ),
        (
            "creation of the zero sha",
            json!({"at": "2026-11-27T01:00:00Z", "kind": "branch_creation", "before": ZERO,
                "after": ZERO, "ref": format!("refs/heads/{P_BRANCH}")})
            .to_string(),
        ),
        (
            "deletion to a commit",
            json!({"at": "2026-11-27T01:00:00Z", "kind": "branch_deletion", "before": C,
                "after": X, "ref": format!("refs/heads/{P_BRANCH}")})
            .to_string(),
        ),
        (
            "deletion from the zero sha",
            json!({"at": "2026-11-27T01:00:00Z", "kind": "branch_deletion", "before": ZERO,
                "after": ZERO, "ref": format!("refs/heads/{P_BRANCH}")})
            .to_string(),
        ),
    ];
    for (shape, line) in &cases {
        let run_gh = |_: &[String]| -> Result<String, String> { Ok(line.clone()) };
        assert!(
            super::read_activity(&run_gh, "o/r", P_BRANCH).is_err(),
            "{shape} must make the log unreadable: {line}"
        );
    }

    // Control: the well-formed entry is read, kept, and settles nothing away.
    let line = good().to_string();
    let run_gh = |_: &[String]| -> Result<String, String> { Ok(line.clone()) };
    let activity = super::read_activity(&run_gh, "o/r", P_BRANCH).expect("read");
    assert_eq!(activity.entries.len(), 1);

    // And through the judgement: one malformed entry in P's log refuses.
    let mut world = World::parent_first();
    world.logs.insert(
        P_BRANCH,
        vec![(1, "branch_creation", ZERO, C), (2, "push", C, ZERO)],
    );
    assert!(world.settle(&q(OPENED, false), false).is_err());
}
