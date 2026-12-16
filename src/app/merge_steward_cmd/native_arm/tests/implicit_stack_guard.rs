//! The implicit-stack guard `shipyard pr` runs once its head is pushed. The
//! head carries a commit of #11361, whose head is held or approved.

use super::*;
use crate::app::pr_cmd::{check_stacked_parent, refuse_implicit_stack};

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HELD_HEAD: &str = "883bb3f600000000000000000000000000000000";
const LISTED: &str = r#""isCrossRepository":false"#;
const CANDIDATE_COMPARE: &str = r#"*"/compare/main..."*"total_commits"*)"#;

fn held() -> String {
    format!(
        r#"{{"id":777,"login":"someone","type":"User","at":"2026-10-04T02:00:00Z","body":"verdict: HOLD head:{HELD_HEAD}"}}"#
    )
}

fn approved() -> String {
    format!(
        r#"{{"login":"someone","type":"User","at":"2026-10-04T02:00:00Z","state":"APPROVED","commit_id":"{HELD_HEAD}"}}"#
    )
}

fn guard(
    actions: &GitHubActions,
    base: &str,
    stacked_on: Option<u64>,
) -> Result<(), crate::app::CliFailure> {
    guard_with(actions, base, stacked_on, false)
}

fn guard_with(
    actions: &GitHubActions,
    base: &str,
    stacked_on: Option<u64>,
    not_stacked: bool,
) -> Result<(), crate::app::CliFailure> {
    refuse_implicit_stack(
        actions,
        "owner/repo",
        base,
        "main",
        stacked_on,
        not_stacked,
        "feature",
        HEAD,
    )
}

/// A rewrite of a fixture script.
type Edit = dyn Fn(String) -> String;

/// The approved #11361 fixture with `edit` applied to its script, answering
/// `answers` (shell `case` arms) before every other read.
fn approved_11361(
    temp: &tempfile::TempDir,
    answers: &str,
    edit: &dyn Fn(String) -> String,
) -> GitHubActions {
    let log = temp.path().join("calls.log");
    let script = carrying_a_commit_of_11361(&log.display().to_string(), &approved(), "");
    let script =
        edit(script).replacen("case \"$*\" in\n", &format!("case \"$*\" in\n{answers}"), 1);
    fake_gh(temp, &script)
}

/// #11361 listed in full (open, ready for review), in this repository or a fork.
fn listed_in_full(cross_repository: bool) -> impl Fn(String) -> String {
    move |script| {
        script.replacen(
            LISTED,
            &format!(r#""state":"OPEN","isDraft":false,"isCrossRepository":{cross_repository}"#),
            1,
        )
    }
}

/// #11361's head is in this branch's history.
fn behind_head() -> String {
    format!("  *compare/{HEAD}...{HELD_HEAD}*) printf 'behind'; exit 0 ;;\n")
}

fn calls(temp: &tempfile::TempDir) -> String {
    std::fs::read_to_string(temp.path().join("calls.log")).unwrap_or_default()
}

#[test]
fn a_branch_carrying_a_held_commit_is_refused_even_when_not_stacked() {
    for (reviews, comments, refused) in [
        (String::new(), held(), true),
        (approved(), String::new(), false),
    ] {
        let temp = tempfile::tempdir().expect("temp");
        let log = temp.path().join("calls.log");
        let actions = fake_gh(
            &temp,
            &carrying_a_commit_of_11361(&log.display().to_string(), &reviews, &comments),
        );
        // `--not-stacked` never waives a held carried commit.
        let result = guard_with(&actions, "main", None, true);
        if refused {
            let error = result.expect_err("a held carried commit refuses");
            assert_eq!(error.code, 2);
            for expected in [
                "carries_unapproved_commits:#11361",
                "next_action",
                "No pull request was created",
            ] {
                assert!(error.message.contains(expected), "{}", error.message);
            }
        } else {
            result.expect("an approved carried commit admits with --not-stacked");
        }
    }
}

/// vellum #1178 and #1209 (2026-12-15): #1209 was built on approved #1178
/// but opened against main, so the steward held #1178 until #1209 was
/// approved too. When the steward could prove #11361 as the parent, the
/// refusal names the exact command, and that command opens through the real
/// `--stacked-on` path: the parent check, then the guard on that base.
#[test]
fn a_provable_parent_is_offered_with_a_command_that_opens() {
    let temp = tempfile::tempdir().expect("temp");
    let actions = approved_11361(&temp, &behind_head(), &listed_in_full(false));
    let error = guard(&actions, "main", None).expect_err("an unstated stack refuses");
    assert_eq!(error.code, 2);
    let suggested = "--stacked-on 11361 --base feat/real-world-inputs-t2";
    assert!(error.message.contains(suggested), "{}", error.message);
    assert!(error.message.contains("--not-stacked"), "{}", error.message);
    assert!(
        error.message.contains("No pull request was created"),
        "{}",
        error.message
    );
    let parent = r#"{"state":"open","head":{"ref":"feat/real-world-inputs-t2","repo":{"full_name":"owner/repo"}}}"#;
    check_stacked_parent(parent, "owner/repo", 11361, "feat/real-world-inputs-t2")
        .expect("the suggested parent and base pass the --stacked-on check");
    guard(&actions, "feat/real-world-inputs-t2", Some(11361)).expect("the suggested command opens");
    guard_with(&actions, "main", None, true).expect("--not-stacked opens it");
}

/// A carrier the steward could not prove as a parent is never offered as
/// one: a fork, a draft or partial listing, or a head ahead of this branch.
#[test]
fn an_unprovable_parent_is_never_offered_as_a_stack() {
    let fork = listed_in_full(true);
    let ahead = listed_in_full(false);
    let partial = |script: String| script;
    let cases: [(&str, &Edit, String); 3] = [
        ("in a fork", &fork, behind_head()),
        ("not in this branch's history", &ahead, String::new()),
        ("open and ready for review", &partial, behind_head()),
    ];
    for (reason, edit, answers) in cases {
        let temp = tempfile::tempdir().expect("temp");
        let actions = approved_11361(&temp, &answers, edit);
        let error = guard(&actions, "main", None).expect_err("an unstated stack refuses");
        assert!(
            error.message.contains("cannot be its stack parent"),
            "{reason}: {}",
            error.message
        );
        assert!(
            error.message.contains(reason),
            "{reason}: {}",
            error.message
        );
        assert!(
            !error.message.contains("--stacked-on"),
            "{reason}: {}",
            error.message
        );
        assert!(
            error.message.contains("--not-stacked"),
            "{reason}: {}",
            error.message
        );
        guard_with(&actions, "main", None, true).expect("--not-stacked opens it");
    }
}

/// The admission guard and the stack question read the candidate's commits
/// once. A compare that fails on any later read can no longer turn a found
/// carrier into an admitted branch.
#[test]
fn the_stack_question_reuses_the_admission_reads() {
    let temp = tempfile::tempdir().expect("temp");
    let once = temp.path().join("compared");
    let actions = approved_11361(&temp, "", &|script: String| {
        script.replacen(
            CANDIDATE_COMPARE,
            &format!(
                "{CANDIDATE_COMPARE} if [ -e '{0}' ]; then exit 1; fi; : > '{0}';",
                once.display()
            ),
            1,
        )
    });
    let error = guard(&actions, "main", None).expect_err("a carrier refuses");
    assert!(error.message.contains("open #11361"), "{}", error.message);
    assert_eq!(
        calls(&temp).matches("total_commits").count(),
        1,
        "{}",
        calls(&temp)
    );
}

/// A base that does not require head approval skips the admission guard, so
/// it skips the stack question too: nothing would hold #11361 there. The
/// branch really carries #11361's commit, and none is read.
#[test]
fn a_base_without_head_approval_admits_a_real_overlap_unread() {
    let temp = tempfile::tempdir().expect("temp");
    let no_policy = "  *contents/.shipyard/config.toml*) printf ''; exit 0 ;;\n";
    let actions = approved_11361(&temp, no_policy, &|script: String| script);
    guard(&actions, "main", None).expect("approval not required admits");
    assert!(calls(&temp).contains("config.toml"), "the policy was read");
    assert!(!calls(&temp).contains("/compare/"), "{}", calls(&temp));
}

#[test]
fn an_explicit_stack_or_another_base_skips_the_guard_without_reading_github() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let actions = fake_gh(
        &temp,
        &carrying_a_commit_of_11361(&log.display().to_string(), "", &held()),
    );
    guard(&actions, "main", Some(11361)).expect("--stacked-on skips");
    guard(&actions, "release/1.0", None).expect("a non-configured base skips");
    assert!(!log.exists(), "no GitHub read for a skipped guard");
}

#[test]
fn an_unreadable_compare_or_policy_refuses_instead_of_admitting() {
    let temp = tempfile::tempdir().expect("temp");
    let actions = fake_gh(&temp, "exit 1");
    let error = guard(&actions, "main", None).expect_err("unreadable refuses");
    assert_eq!(error.code, 2);
    assert!(error.message.contains("unreadable"), "{}", error.message);
}

#[test]
fn a_repository_that_does_not_require_approval_admits_and_no_origin_refuses() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls.log");
    let script = format!(
        "printf '%s\\n' \"$*\" >> '{}'\ncase \"$*\" in\n  *contents/.shipyard/config.toml*) printf '' ;;\n  *) printf '%s' '{{}}' ;;\nesac",
        log.display()
    );
    let actions = fake_gh(&temp, &script);
    guard(&actions, "main", None).expect("approval not required admits");
    assert!(log.exists(), "the policy was read");
    assert!(!calls(&temp).contains("/compare/"), "{}", calls(&temp));
    let error = refuse_implicit_stack(&actions, "", "main", "main", None, false, "feature", HEAD)
        .expect_err("no GitHub origin refuses");
    assert!(
        error.message.contains("no GitHub origin"),
        "{}",
        error.message
    );
}
