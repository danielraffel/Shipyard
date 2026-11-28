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

/// Rows listed as drafts, by number.
type Drafts<'a> = &'a [u64];

fn branch(number: u64) -> String {
    format!("feature/{number}")
}

fn listing(rows: &[Row], forks: Forks<'_>, drafts: Drafts<'_>) -> String {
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
                "isDraft": drafts.contains(&row.number),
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
    run_listed(rows, rows, p, &[], gate)
}

/// [`run`], where only `listed_rows` are in the open listing (the rest are
/// closed but still answer compares) and `drafts` are listed as drafts.
/// An ancestry probe `of...ancestor` answers from `of`'s `main...` range.
fn run_listed(
    rows: &[Row],
    listed_rows: &[Row],
    p: u64,
    drafts: Drafts<'_>,
    gate: &dyn Fn(u64) -> Judgement,
) -> Option<Refusal> {
    let listed = listing(listed_rows, &[], drafts);
    let run_gh = |argv: &[String]| -> Result<String, String> {
        let joined = argv.join(" ");
        if joined.contains("OPEN") {
            return Ok(listed.clone());
        }
        if argv.iter().any(|arg| arg.ends_with("?per_page=1")) {
            let range = joined
                .split("compare/")
                .nth(1)
                .and_then(|rest| rest.split('?').next())
                .unwrap_or_default();
            let (of, ancestor) = range.split_once("...").unwrap_or_default();
            let row = rows.iter().find(|row| row.head == of);
            let reaches = of == ancestor
                || row.is_some_and(|row| row.range.iter().any(|(sha, _)| *sha == ancestor));
            return Ok(if reaches { "behind" } else { "diverged" }.to_owned());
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
        let listed = listing(&rows, forks, &[]);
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
}

/// Review 1754-r7-f1: a name chain alone never proves a stack. A transitive
/// child Q (held) targets R's branch; R targets P's branch. Q introduced C
/// (C is in Q's diff against R's branch), and P carries C.
mod proof {
    use super::*;

    const C: &str = "c900000000000000000000000000000000000000";
    const R_HEAD: &str = "ca00000000000000000000000000000000000000";
    const STALE_R: &str = "cb00000000000000000000000000000000000000";
    const Q_HEAD: &str = "cc00000000000000000000000000000000000000";
    const P_HEAD: &str = "cd00000000000000000000000000000000000000";

    /// P (#800): A then C merged in. R (#801) on P's branch at A. Q (#802) on
    /// R's branch, introducing C.
    fn world(
        r_head: &'static str,
        r_range: &'static [Node],
        r_own: &'static [Node],
        q_range: &'static [Node],
        q_own: &'static [Node],
    ) -> [Row; 3] {
        [
            Row {
                number: 800,
                base: "main",
                head: P_HEAD,
                range: &[(A, &[MAIN_TIP]), (C, &[MAIN_TIP]), (P_HEAD, &[A, C])],
                own: &[(A, &[MAIN_TIP]), (C, &[MAIN_TIP]), (P_HEAD, &[A, C])],
                stacked_on: None,
            },
            Row {
                number: 801,
                base: "feature/800",
                head: r_head,
                range: r_range,
                own: r_own,
                stacked_on: Some(800),
            },
            Row {
                number: 802,
                base: "feature/801",
                head: Q_HEAD,
                range: q_range,
                own: q_own,
                stacked_on: Some(801),
            },
        ]
    }

    /// R is up to date: it contains P's head.
    fn fresh() -> [Row; 3] {
        world(
            R_HEAD,
            &[
                (A, &[MAIN_TIP]),
                (C, &[MAIN_TIP]),
                (P_HEAD, &[A, C]),
                (R_HEAD, &[P_HEAD]),
            ],
            &[(R_HEAD, &[P_HEAD])],
            &[
                (A, &[MAIN_TIP]),
                (C, &[MAIN_TIP]),
                (P_HEAD, &[A, C]),
                (R_HEAD, &[P_HEAD]),
                (Q_HEAD, &[R_HEAD]),
            ],
            &[(Q_HEAD, &[R_HEAD])],
        )
    }

    /// R is stale (or its branch was reset): it does not contain P's head.
    fn stale() -> [Row; 3] {
        world(
            STALE_R,
            &[(A, &[MAIN_TIP]), (STALE_R, &[A])],
            &[(STALE_R, &[A])],
            // Q branched off the stale R and introduced C.
            &[
                (A, &[MAIN_TIP]),
                (STALE_R, &[A]),
                (C, &[STALE_R]),
                (Q_HEAD, &[C]),
            ],
            &[(C, &[STALE_R]), (Q_HEAD, &[C])],
        )
    }

    #[test]
    fn a_proven_stack_never_blocks_its_parent() {
        assert_eq!(run(&fresh(), 800, &held), None);
    }

    #[test]
    fn a_stack_whose_parent_head_is_not_an_ancestor_is_not_stacked() {
        let refused = run(&stale(), 800, &held).expect("refused");
        assert_eq!(refused.token, "carries_unapproved_commits:#802");
        assert!(refused.detail.contains(C), "{}", refused.detail);
    }
}

/// A closed P (its branch name reused by nothing listed) proves no stack,
/// and neither does an unreadable ancestry compare.
#[test]
fn proven_stacked_needs_a_listed_parent_and_a_readable_ancestry() {
    let child = OpenPr {
        number: 2,
        head_ref: "feat/child".to_owned(),
        base_ref: "feat/p".to_owned(),
        head_sha: "ch".to_owned(),
        cross_repository: false,
        author: None,
        commits: super::CommitList::Complete(std::collections::BTreeSet::new()),
        stacked_on: Some(1),
        draft: Some(false),
    };
    let p = OpenPr {
        number: 1,
        head_ref: "feat/p".to_owned(),
        base_ref: "main".to_owned(),
        head_sha: "ph".to_owned(),
        commits: super::CommitList::Complete(std::collections::BTreeSet::new()),
        stacked_on: None,
        ..child.clone()
    };
    let behind = |_: &[String]| -> Result<String, String> { Ok("behind".to_owned()) };
    let both = [p.clone(), child.clone()];
    assert_eq!(
        super::proven_stacked(&behind, "o/r", 1, "feat/p", "ph", &both),
        std::iter::once(2).collect()
    );
    // P closed: not in the listing.
    assert!(
        super::proven_stacked(
            &behind,
            "o/r",
            1,
            "feat/p",
            "ph",
            std::slice::from_ref(&child)
        )
        .is_empty()
    );
    // P listed at another head than the one under admission.
    assert!(super::proven_stacked(&behind, "o/r", 1, "feat/p", "other", &both).is_empty());
    // Draft unknown.
    let unknown = [
        OpenPr {
            draft: None,
            ..p.clone()
        },
        child.clone(),
    ];
    assert!(super::proven_stacked(&behind, "o/r", 1, "feat/p", "ph", &unknown).is_empty());
    // A draft P.
    let draft = [
        OpenPr {
            draft: Some(true),
            ..p.clone()
        },
        child.clone(),
    ];
    assert!(super::proven_stacked(&behind, "o/r", 1, "feat/p", "ph", &draft).is_empty());
    // A draft intermediate: grandchild on the child's branch.
    let grandchild = OpenPr {
        number: 3,
        head_ref: "feat/grandchild".to_owned(),
        base_ref: "feat/child".to_owned(),
        head_sha: "gh".to_owned(),
        ..child.clone()
    };
    let chain = [p.clone(), child.clone(), grandchild.clone()];
    assert_eq!(
        super::proven_stacked(&behind, "o/r", 1, "feat/p", "ph", &chain),
        [2, 3].into_iter().collect()
    );
    let draft_mid = [
        p.clone(),
        OpenPr {
            draft: Some(true),
            ..child.clone()
        },
        grandchild,
    ];
    assert_eq!(
        super::proven_stacked(&behind, "o/r", 1, "feat/p", "ph", &draft_mid),
        std::iter::once(2).collect(),
        "the draft child is stacked, but nothing proves the grandchild through it"
    );
    // Unreadable or diverged ancestry.
    let failing = |_: &[String]| -> Result<String, String> { Err("HTTP 502".to_owned()) };
    assert!(super::proven_stacked(&failing, "o/r", 1, "feat/p", "ph", &both).is_empty());
    let diverged = |_: &[String]| -> Result<String, String> { Ok("diverged".to_owned()) };
    assert!(super::proven_stacked(&diverged, "o/r", 1, "feat/p", "ph", &both).is_empty());
}
