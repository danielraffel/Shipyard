//! Stacked pull requests under the carried-commit guard. A child that
//! targets its parent's branch is stacked on the parent and never blocks it,
//! held or not, which is the shape `shipyard pr --stacked-on <n>` opens. A
//! child that targets the base and carries the parent's commits refuses the
//! parent until the child is approved: no label, opening order or graph
//! shape says whose those commits are. The fixtures are the live shapes from
//! Generous-Corp/pulp (#12982 with #12984 and #12987).

use serde_json::json;

use super::{Judgement, OpenPr, PassCache, Refusal, refusal_with};

const MAIN_TIP: &str = "b000000000000000000000000000000000000000";
const A: &str = "a100000000000000000000000000000000000000";
const A_CHILD_1: &str = "a200000000000000000000000000000000000000";
const A_CHILD_2: &str = "a300000000000000000000000000000000000000";

/// One commit and its parents.
type Node = (&'static str, &'static [&'static str]);

/// One listed open pull request: `range` is `main...head`, `own` its diff
/// against its own base (the same as `range` for a base of `main`).
#[derive(Clone, Copy)]
struct Row {
    number: u64,
    base: &'static str,
    head: &'static str,
    range: &'static [Node],
    own: &'static [Node],
    stacked_on: Option<u64>,
}

/// Rows listed as from a fork, by number.
type Forks<'a> = &'a [u64];

fn branch(number: u64) -> String {
    format!("feature/{number}")
}

fn listing(rows: &[Row], forks: Forks<'_>) -> String {
    let nodes: Vec<_> = rows
        .iter()
        .map(|row| {
            let labels: Vec<_> = row
                .stacked_on
                .map(|parent| json!({"name": format!("stacked:{parent}")}))
                .into_iter()
                .collect();
            json!({
                "number": row.number, "headRefName": branch(row.number), "baseRefName": row.base,
                "headRefOid": row.head, "isCrossRepository": forks.contains(&row.number),
                "author": {"login": "someone"},
                "labels": {"nodes": labels},
                "carriedCommits": {"totalCount": row.range.len(),
                    "nodes": row.range.iter().map(|(oid, _)| json!({"commit": {"oid": oid}})).collect::<Vec<_>>()},
            })
        })
        .collect();
    json!({"data": {"repository": {"pullRequests": {
        "pageInfo": {"hasNextPage": false, "endCursor": null},
        "nodes": nodes,
    }}}})
    .to_string()
}

fn compare(range: &[Node], parents: bool) -> String {
    if parents {
        json!({
            "total": range.len(), "merge_base": MAIN_TIP,
            "commits": range.iter().map(|(sha, parents)| json!({"sha": sha, "parents": parents})).collect::<Vec<_>>(),
        })
    } else {
        json!({
            "total": range.len(), "merge_base": MAIN_TIP,
            "shas": range.iter().map(|(sha, _)| sha).collect::<Vec<_>>(),
        })
    }
    .to_string()
}

/// Run the guard for the row numbered `p`, every other row judged `gate`.
fn run(rows: &[Row], p: u64, gate: &dyn Fn(u64) -> Judgement) -> Option<Refusal> {
    let listed = listing(rows, &[]);
    let run_gh = |argv: &[String]| -> Result<String, String> {
        let joined = argv.join(" ");
        if joined.contains("OPEN") {
            return Ok(listed.clone());
        }
        for row in rows {
            if joined.contains(&format!("compare/main...{}?", row.head)) {
                return Ok(compare(row.range, joined.contains("parents")));
            }
            if joined.contains(&format!("compare/{}...{}?", row.base, row.head)) {
                return Ok(compare(row.own, joined.contains("parents")));
            }
        }
        // The landed-content proof: an unreadable base ref keeps the overlap.
        Err(format!("not served: {joined}"))
    };
    let parent = rows.iter().find(|row| row.number == p).expect("P is a row");
    let mut judge = |q: &OpenPr| {
        assert_ne!(q.number, p);
        gate(q.number)
    };
    refusal_with(
        &run_gh,
        "Generous-Corp/pulp",
        "main",
        p,
        &branch(p),
        parent.head,
        &mut PassCache::default(),
        &mut judge,
    )
}

fn unreviewed(_: u64) -> Judgement {
    Judgement::Unapproved("head carries no approval".to_owned())
}

fn held(_: u64) -> Judgement {
    Judgement::Held("HOLD".to_owned())
}

const PARENT: Row = Row {
    number: 12982,
    base: "main",
    head: A,
    range: &[(A, &[MAIN_TIP])],
    own: &[(A, &[MAIN_TIP])],
    stacked_on: None,
};

/// A child built on A that targets the parent's branch.
const fn on_parent_branch(number: u64, head: &'static str, own: &'static [Node]) -> Row {
    Row {
        number,
        base: "feature/12982",
        head,
        range: &[],
        own,
        stacked_on: Some(12982),
    }
}

/// The same child targeting `main`.
const fn on_main(number: u64, head: &'static str, range: &'static [Node]) -> Row {
    Row {
        number,
        base: "main",
        head,
        range,
        own: range,
        stacked_on: Some(12982),
    }
}

const CHILD_1_RANGE: &[Node] = &[(A, &[MAIN_TIP]), (A_CHILD_1, &[A])];
const CHILD_2_RANGE: &[Node] = &[(A, &[MAIN_TIP]), (A_CHILD_2, &[A])];

/// Children stacked on #12982's branch: their listings reach back to A.
fn stacked_children() -> [Row; 3] {
    [
        PARENT,
        Row {
            range: CHILD_1_RANGE,
            ..on_parent_branch(12984, A_CHILD_1, &[(A_CHILD_1, &[A])])
        },
        Row {
            range: CHILD_2_RANGE,
            ..on_parent_branch(12987, A_CHILD_2, &[(A_CHILD_2, &[A])])
        },
    ]
}

#[test]
fn a_parent_with_children_on_its_branch_is_admitted_held_or_not() {
    for gate in [unreviewed as fn(u64) -> Judgement, held] {
        assert_eq!(run(&stacked_children(), 12982, &gate), None);
    }
}

#[test]
fn a_parent_whose_children_target_main_is_refused_until_they_are_approved() {
    // The live #12982 shape: both children target main and carry A.
    let rows = [
        PARENT,
        on_main(12984, A_CHILD_1, CHILD_1_RANGE),
        on_main(12987, A_CHILD_2, CHILD_2_RANGE),
    ];
    for gate in [unreviewed as fn(u64) -> Judgement, held] {
        let refused = run(&rows, 12982, &gate).expect("refused");
        assert_eq!(refused.token, "carries_unapproved_commits:#12984");
        assert!(refused.detail.contains(A), "{}", refused.detail);
        assert!(refused.detail.contains("of #12987"), "{}", refused.detail);
        assert!(
            refused.detail.contains(
                "or, if #12984 builds on this pull request, retarget #12984 onto \
                 `feature/12982` (`ghapp pr edit 12984 --base feature/12982`), or close it"
            ),
            "names the retarget: {}",
            refused.detail
        );
    }

    // Control: both children approved admit the parent.
    assert_eq!(run(&rows, 12982, &|_| Judgement::Approved), None);

    // Control: the same children retargeted onto the parent's branch.
    assert_eq!(run(&stacked_children(), 12982, &held), None);
}

#[test]
fn a_parent_carrying_a_held_prs_exact_head_is_refused() {
    // P (#599) is built on Q's (#600) exact held head; Q targets main.
    const QH: &str = "ad00000000000000000000000000000000000000";
    const PH: &str = "ae00000000000000000000000000000000000000";
    let rows = [
        Row {
            number: 599,
            base: "main",
            head: PH,
            range: &[(QH, &[MAIN_TIP]), (PH, &[QH])],
            own: &[(QH, &[MAIN_TIP]), (PH, &[QH])],
            stacked_on: None,
        },
        Row {
            number: 600,
            base: "main",
            head: QH,
            range: &[(QH, &[MAIN_TIP])],
            own: &[(QH, &[MAIN_TIP])],
            stacked_on: None,
        },
    ];
    let refused = run(&rows, 599, &held).expect("refused");
    assert_eq!(refused.token, "carries_unapproved_commits:#600");
    assert!(refused.detail.contains(QH), "{}", refused.detail);

    // Control: Q approved admits P.
    assert_eq!(run(&rows, 599, &|_| Judgement::Approved), None);
}

/// Named residual: a held Q retargeted onto P's branch is stacked on P and
/// clears. P's own exact-head approval covers those commits (they are in P's
/// diff against the base); it is the only control left.
#[test]
fn residual_a_held_pr_retargeted_onto_the_parents_branch_clears() {
    const QH: &str = "ad00000000000000000000000000000000000000";
    const PH: &str = "ae00000000000000000000000000000000000000";
    let p = Row {
        number: 599,
        base: "main",
        head: PH,
        range: &[(QH, &[MAIN_TIP]), (PH, &[QH])],
        own: &[(QH, &[MAIN_TIP]), (PH, &[QH])],
        stacked_on: None,
    };
    let q_on_main = Row {
        number: 600,
        base: "main",
        head: QH,
        range: &[(QH, &[MAIN_TIP])],
        own: &[(QH, &[MAIN_TIP])],
        stacked_on: None,
    };
    assert!(
        run(&[p, q_on_main], 599, &held).is_some(),
        "on main it refuses"
    );
    let retargeted = Row {
        base: "feature/599",
        own: &[],
        ..q_on_main
    };
    assert_eq!(run(&[p, retargeted], 599, &held), None);
}

/// A fork's head branch shares only a name with this repository's branches:
/// a fork P from its `main` never makes a Q targeting `main` stacked on P.
#[test]
fn a_fork_parent_never_excuses_a_q_as_stacked_on_it() {
    // P (#700) is a fork PR whose head branch is named `main`; Q (#701)
    // targets main and carries P's commit.
    const PH: &str = "af00000000000000000000000000000000000000";
    const QH: &str = "b100000000000000000000000000000000000000";
    let rows = [
        Row {
            number: 700,
            base: "main",
            head: PH,
            range: &[(PH, &[MAIN_TIP])],
            own: &[(PH, &[MAIN_TIP])],
            stacked_on: None,
        },
        Row {
            number: 701,
            base: "main",
            head: QH,
            range: &[(PH, &[MAIN_TIP]), (QH, &[PH])],
            own: &[(PH, &[MAIN_TIP]), (QH, &[PH])],
            stacked_on: None,
        },
    ];
    let refuse = |forks: Forks<'_>| {
        let listed = listing(&rows, forks);
        let run_gh = |argv: &[String]| -> Result<String, String> {
            let joined = argv.join(" ");
            if joined.contains("OPEN") {
                return Ok(listed.clone());
            }
            for row in &rows {
                if joined.contains(&format!("compare/main...{}?", row.head)) {
                    return Ok(compare(row.range, joined.contains("parents")));
                }
            }
            Err(format!("not served: {joined}"))
        };
        // P's head branch is named `main`.
        refusal_with(
            &run_gh,
            "danielraffel/Shipyard",
            "main",
            700,
            "main",
            PH,
            &mut PassCache::default(),
            &mut |_: &OpenPr| held(701),
        )
    };
    // The fork P: Q is judged, and refuses.
    assert_eq!(
        refuse(&[700]).expect("refused").token,
        "carries_unapproved_commits:#701"
    );
    // Control: the same head-branch name in this repository is P's real
    // branch, so Q targeting it is stacked on P.
    assert_eq!(refuse(&[]), None);
}
