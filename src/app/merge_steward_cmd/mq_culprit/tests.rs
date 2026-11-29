//! Culprit attribution and the hold that outlives merge-only heads.

use std::cell::RefCell;
use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};

use super::*;

const REPO: &str = "Generous-Corp/vellum";
const TEST: &str = "vellum.mirror-install-consumer";
const CHECK: &str = "gpu-macos-arm64";
/// #792's head before and after its real merge of main, and later heads.
const CULPRIT_HEAD: &str = "0b05702c77f9861fd266d55c2cb5b9d09cfa3513";
const MERGE_MAIN_HEAD: &str = "69f2a0daf540655c904a4a651a0108a62d74f1c4";
const SECOND_MERGE_MAIN_HEAD: &str = "1111111111111111111111111111111111111111";
const FIXED_HEAD: &str = "2222222222222222222222222222222222222222";

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-11-29T10:00:00Z")
        .expect("time")
        .with_timezone(&Utc)
}

/// A fake GitHub: listed groups, their readings and head fingerprints. A
/// missing entry is an error; `panic` makes every read fail the test.
#[derive(Default)]
struct Fake {
    listed: Option<Result<Vec<GroupRef>, String>>,
    groups: BTreeMap<String, Result<GroupReading, String>>,
    prints: BTreeMap<String, Result<String, String>>,
    panic: bool,
    calls: RefCell<Vec<String>>,
}

impl Reads for Fake {
    fn failed_groups(&self, _since: DateTime<Utc>) -> Result<Vec<GroupRef>, String> {
        assert!(!self.panic, "off must not read");
        self.calls.borrow_mut().push("list".to_owned());
        self.listed.clone().unwrap_or_else(|| Ok(Vec::new()))
    }

    fn group(&self, sha: &str) -> Result<GroupReading, String> {
        assert!(!self.panic, "off must not read");
        self.calls.borrow_mut().push(format!("group {sha}"));
        self.groups
            .get(sha)
            .cloned()
            .unwrap_or_else(|| Err("not found".to_owned()))
    }

    fn fingerprint(&self, head: &str) -> Result<String, String> {
        assert!(!self.panic, "off must not read");
        self.calls.borrow_mut().push(format!("print {head}"));
        self.prints
            .get(head)
            .cloned()
            .unwrap_or_else(|| Err("compare failed".to_owned()))
    }
}

impl Fake {
    fn add_group(&mut self, sha: &str, minutes_ago: i64, members: &[(u64, &str)], tests: &[&str]) {
        let listed = self.listed.get_or_insert_with(|| Ok(Vec::new()));
        listed.as_mut().expect("listed").push(GroupRef {
            sha: sha.to_owned(),
            at: (now() - Duration::minutes(minutes_ago)).to_rfc3339(),
        });
        self.groups.insert(
            sha.to_owned(),
            Ok(GroupReading {
                at: String::new(),
                members: members
                    .iter()
                    .map(|(pr, head)| (*pr, (*head).to_owned()))
                    .collect(),
                tests: tests
                    .iter()
                    .map(|test| ((*test).to_owned(), [CHECK.to_owned()].into()))
                    .collect(),
                complete: true,
                ..GroupReading::default()
            }),
        );
    }

    fn print(&mut self, head: &str, digest: &str) {
        self.prints.insert(head.to_owned(), Ok(digest.to_owned()));
    }

    /// The #792 shape: #792 at the bottom of a stacked queue, and each group
    /// built on it failing the same test. The group commits and members are
    /// Vellum's; #792's member head is its 11-28 head (0b05702), so the
    /// candidate's 11-29 merge of main (69f2a0d) is a different SHA.
    fn vellum_792() -> Self {
        let mut fake = Self::default();
        let a = CULPRIT_HEAD;
        fake.add_group("aa92e763c4ca", 226, &[(792, a)], &[TEST]);
        fake.add_group("e8ae2a7d8930", 207, &[(792, a), (843, "x843")], &[TEST]);
        fake.add_group(
            "9dd9716ebed2",
            131,
            &[(792, a), (843, "x843"), (852, "x852")],
            &[TEST],
        );
        fake.add_group(
            "0eb67df42368",
            52,
            &[(792, a), (843, "x843"), (852, "x852"), (846, "x846")],
            &[TEST],
        );
        // A merge of main leaves the pull request's own diff alone.
        fake.print(CULPRIT_HEAD, "fp-792");
        fake.print(MERGE_MAIN_HEAD, "fp-792");
        fake.print(SECOND_MERGE_MAIN_HEAD, "fp-792");
        fake.print(FIXED_HEAD, "fp-792-fixed");
        fake
    }
}

fn candidate<'a>(
    mode: MqCulpritMode,
    pr: u64,
    head: &'a str,
    flaky: &'a [String],
) -> Candidate<'a> {
    Candidate {
        mode,
        repo: REPO,
        pr,
        head,
        known_flaky: flaky,
        base_red: &[],
    }
}

fn pass(state: &mut State) -> RepoStatus {
    let mut ledger = StewardLedger {
        mq_culprit: std::mem::take(state),
        ..StewardLedger::default()
    };
    let policy = MqCulpritPolicy {
        mode: MqCulpritMode::Apply,
        error: None,
    };
    let status = finish(&policy, REPO, None, &mut ledger, now());
    *state = ledger.mq_culprit;
    status
}

#[test]
fn the_792_shape_holds_a_merge_main_head_and_keeps_holding_it() {
    let fake = Fake::vellum_792();
    let mut state = State::default();
    let token = evaluate(
        &candidate(MqCulpritMode::Apply, 792, MERGE_MAIN_HEAD, &[]),
        &fake,
        &mut state,
        now(),
    );
    assert_eq!(
        token.as_deref(),
        Some("held_mq_culprit:vellum.mirror-install-consumer:4")
    );
    let status = pass(&mut state);
    assert_eq!(
        status.summary,
        vec!["#792:vellum.mirror-install-consumer:4".to_owned()]
    );
    assert_eq!(status.decisions[0].outcome, "held");
    // The innocent pull requests stacked on it are not held.
    for (pr, head) in [(843, "x843"), (852, "x852"), (846, "x846")] {
        assert_eq!(
            evaluate(
                &candidate(MqCulpritMode::Apply, pr, head, &[]),
                &fake,
                &mut state,
                now(),
            ),
            None,
            "#{pr}"
        );
    }
    pass(&mut state);
    // Another merge of main, days later when the groups have left the window:
    // the recorded hold still refuses it.
    let later = Fake {
        prints: fake.prints.clone(),
        ..Fake::default()
    };
    let token = evaluate(
        &candidate(MqCulpritMode::Apply, 792, SECOND_MERGE_MAIN_HEAD, &[]),
        &later,
        &mut state,
        now() + Duration::days(3),
    );
    assert_eq!(
        token.as_deref(),
        Some("held_mq_culprit:vellum.mirror-install-consumer:4")
    );
}

#[test]
fn a_real_code_change_clears_the_hold() {
    let fake = Fake::vellum_792();
    let mut state = State::default();
    assert!(
        evaluate(
            &candidate(MqCulpritMode::Apply, 792, MERGE_MAIN_HEAD, &[]),
            &fake,
            &mut state,
            now(),
        )
        .is_some()
    );
    pass(&mut state);
    assert_eq!(
        evaluate(
            &candidate(MqCulpritMode::Apply, 792, FIXED_HEAD, &[]),
            &fake,
            &mut state,
            now(),
        ),
        None
    );
    assert!(state.holds.is_empty());
    let status = pass(&mut state);
    assert_eq!(status.decisions[0].outcome, "cleared");
    assert!(status.summary.is_empty());
    // The same failed groups are still in the window: they name the old
    // change, not this one, so the next pass does not hold it again.
    assert_eq!(
        evaluate(
            &candidate(MqCulpritMode::Apply, 792, FIXED_HEAD, &[]),
            &fake,
            &mut state,
            now(),
        ),
        None
    );
}

/// Generous-Corp/vellum#833 was alone in group `ba6edabcba31`, which failed
/// `vellum.app-host-agent-workflow`, and later merged on a head that only
/// merged main on top of the failed one. One failed group is never enough.
#[test]
fn a_pull_request_alone_in_one_failed_group_is_not_held() {
    let mut fake = Fake::default();
    fake.add_group(
        "ba6edabcba31",
        60,
        &[(833, "8605c0f5443c")],
        &["vellum.app-host-agent-workflow"],
    );
    fake.print("8605c0f5443c", "fp-833");
    fake.print("a8e77e819df6", "fp-833");
    let mut state = State::default();
    assert_eq!(
        evaluate(
            &candidate(MqCulpritMode::Apply, 833, "a8e77e819df6", &[]),
            &fake,
            &mut state,
            now(),
        ),
        None
    );
    assert!(state.holds.is_empty());
}

/// Generous-Corp/vellum#791 was alone in two failed groups
/// (`a616c7b8a01f`, `7b1712b5c2cf`) that failed the same test: held.
#[test]
fn a_pull_request_alone_in_two_failed_groups_is_the_culprit() {
    let mut fake = Fake::default();
    fake.add_group("a616c7b8a01f", 90, &[(791, "a791")], &["unit.parser"]);
    fake.add_group("7b1712b5c2cf", 30, &[(791, "a791")], &["unit.parser"]);
    fake.print("a791", "fp-791");
    fake.print("m791", "fp-791");
    let mut state = State::default();
    assert_eq!(
        evaluate(
            &candidate(MqCulpritMode::Apply, 791, "m791", &[]),
            &fake,
            &mut state,
            now(),
        )
        .as_deref(),
        Some("held_mq_culprit:unit.parser:2")
    );
}

#[test]
fn two_common_members_are_not_attributed() {
    let mut fake = Fake::default();
    fake.add_group("g1", 30, &[(500, "a500"), (501, "a501")], &["unit.parser"]);
    fake.add_group(
        "g2",
        20,
        &[(500, "a500"), (501, "a501"), (502, "a502")],
        &["unit.parser"],
    );
    fake.print("a500", "fp-500");
    let mut state = State::default();
    for pr in [500, 501, 502] {
        assert_eq!(
            evaluate(
                &candidate(MqCulpritMode::Apply, pr, &format!("a{pr}"), &[]),
                &fake,
                &mut state,
                now(),
            ),
            None,
            "#{pr}"
        );
    }
    assert!(state.holds.is_empty());
}

#[test]
fn a_test_failing_across_unrelated_pull_requests_is_not_attributed() {
    let mut fake = Fake::vellum_792();
    // The same test fails a group #792 is not in: the base or a flake.
    fake.add_group("g900", 10, &[(900, "a900")], &[TEST]);
    let mut state = State::default();
    assert_eq!(
        evaluate(
            &candidate(MqCulpritMode::Apply, 792, MERGE_MAIN_HEAD, &[]),
            &fake,
            &mut state,
            now(),
        ),
        None
    );
    assert_eq!(
        evaluate(
            &candidate(MqCulpritMode::Apply, 900, "a900", &[]),
            &fake,
            &mut state,
            now(),
        ),
        None
    );
    assert!(state.holds.is_empty());
    assert!(state.unread.is_empty());
    // A configured known flake is never attributed either.
    let fake = Fake::vellum_792();
    let flaky = vec!["vellum.mirror-*".to_owned()];
    assert_eq!(
        evaluate(
            &candidate(MqCulpritMode::Apply, 792, MERGE_MAIN_HEAD, &flaky),
            &fake,
            &mut state,
            now(),
        ),
        None
    );
    // Nor a test whose check the base is confirmed red on.
    let base_red = vec![CHECK.to_owned()];
    let red = Candidate {
        base_red: &base_red,
        ..candidate(MqCulpritMode::Apply, 792, MERGE_MAIN_HEAD, &[])
    };
    assert_eq!(evaluate(&red, &fake, &mut state, now()), None);
    assert!(state.holds.is_empty());
}

#[test]
fn unreadable_group_membership_gives_no_hold_and_reports_it() {
    let mut fake = Fake::vellum_792();
    fake.groups.insert(
        "9dd9716ebed2".to_owned(),
        Err("commit 9dd9716ebed2 of the group's chain is not a queue merge".to_owned()),
    );
    let mut state = State::default();
    assert_eq!(
        evaluate(
            &candidate(MqCulpritMode::Apply, 792, MERGE_MAIN_HEAD, &[]),
            &fake,
            &mut state,
            now(),
        ),
        None
    );
    assert!(state.holds.is_empty());
    let status = pass(&mut state);
    assert_eq!(status.attribution_unread.len(), 1);
    assert_eq!(status.attribution_unread[0].pr, 792);
    assert!(
        status.attribution_unread[0]
            .detail
            .contains("not a queue merge"),
        "{:?}",
        status.attribution_unread
    );
    // The unread group was not cached; the readable ones were.
    assert!(!state.groups.contains_key(&group_key(REPO, "9dd9716ebed2")));
    assert!(state.groups.contains_key(&group_key(REPO, "aa92e763c4ca")));
    // An unreadable listing is the same: no attribution, reported.
    let fake = Fake {
        listed: Some(Err("HTTP 502".to_owned())),
        ..Fake::default()
    };
    let mut state = State::default();
    assert_eq!(
        evaluate(
            &candidate(MqCulpritMode::Apply, 792, MERGE_MAIN_HEAD, &[]),
            &fake,
            &mut state,
            now(),
        ),
        None
    );
    assert_eq!(state.unread.len(), 1);
}

#[test]
fn a_recorded_hold_whose_new_diff_is_unreadable_stays_held() {
    let fake = Fake::vellum_792();
    let mut state = State::default();
    evaluate(
        &candidate(MqCulpritMode::Apply, 792, MERGE_MAIN_HEAD, &[]),
        &fake,
        &mut state,
        now(),
    );
    pass(&mut state);
    let token = evaluate(
        &candidate(MqCulpritMode::Apply, 792, "3333", &[]),
        &fake,
        &mut state,
        now(),
    );
    assert_eq!(
        token.as_deref(),
        Some("held_mq_culprit:vellum.mirror-install-consumer:4")
    );
    let status = pass(&mut state);
    assert_eq!(status.decisions[0].outcome, "diff_unread");
}

#[test]
fn shadow_reports_and_refuses_nothing_and_off_reads_nothing() {
    let fake = Fake::vellum_792();
    let mut state = State::default();
    assert_eq!(
        evaluate(
            &candidate(MqCulpritMode::Shadow, 792, MERGE_MAIN_HEAD, &[]),
            &fake,
            &mut state,
            now(),
        ),
        None
    );
    let status = pass(&mut state);
    assert_eq!(status.decisions[0].outcome, "would_hold");
    assert_eq!(
        status.summary,
        vec!["#792:vellum.mirror-install-consumer:4".to_owned()]
    );
    let off = Fake {
        panic: true,
        ..Fake::default()
    };
    let mut state = State::default();
    assert_eq!(
        evaluate(
            &candidate(MqCulpritMode::Off, 792, MERGE_MAIN_HEAD, &[]),
            &off,
            &mut state,
            now(),
        ),
        None
    );
}

#[test]
fn a_group_is_read_once_and_the_listing_once_per_pass() {
    let fake = Fake::vellum_792();
    let mut state = State::default();
    for pr in [843, 852, 792] {
        evaluate(
            &candidate(MqCulpritMode::Apply, pr, "x", &[]),
            &fake,
            &mut state,
            now(),
        );
    }
    pass(&mut state);
    evaluate(
        &candidate(MqCulpritMode::Apply, 846, "x846", &[]),
        &fake,
        &mut state,
        now(),
    );
    let calls = fake.calls.borrow();
    assert_eq!(calls.iter().filter(|call| *call == "list").count(), 2);
    for sha in [
        "aa92e763c4ca",
        "e8ae2a7d8930",
        "9dd9716ebed2",
        "0eb67df42368",
    ] {
        assert_eq!(
            calls
                .iter()
                .filter(|call| **call == format!("group {sha}"))
                .count(),
            1,
            "{calls:?}"
        );
    }
}

#[test]
fn the_token_parses_back_and_carries_no_separator() {
    assert_eq!(token_test("check: a, b;c=d e"), "check__a__b_c_d_e");
    assert_eq!(
        parse_token("held_mq_culprit:vellum.mirror-install-consumer:4"),
        Some(("vellum.mirror-install-consumer", "4"))
    );
    assert_eq!(parse_token("held_red_everywhere:x"), None);
}

// ── GitHub readers, against recorded Vellum responses ──────────────────

fn fixture(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/github/mq_culprit")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(&path).expect("fixture")).expect("json")
}

#[test]
fn members_come_from_the_real_stacked_group_chain() {
    let compare = fixture("vellum_group_846_compare.json");
    let group = compare["commits"]
        .as_array()
        .and_then(|commits| commits.last())
        .and_then(|commit| commit["sha"].as_str())
        .expect("group sha")
        .to_owned();
    assert!(group.starts_with("0eb67df42368"));
    let members = members_from_compare(&compare, &group)
        .expect("members")
        .expect("not landed");
    assert_eq!(
        members.keys().copied().collect::<Vec<_>>(),
        vec![792, 843, 846, 852]
    );
    assert_eq!(members[&792], MERGE_MAIN_HEAD);
    // A chain that is not queue merges all the way down is unread, never a
    // partial set.
    let mut cut = compare.clone();
    let commits = cut["commits"].as_array_mut().expect("commits");
    let at = commits
        .iter()
        .position(|commit| {
            commit["commit"]["message"]
                .as_str()
                .is_some_and(|message| message.starts_with("Merge pull request #792"))
        })
        .expect("792 merge");
    commits.remove(at);
    assert!(members_from_compare(&cut, &group).is_err());
}

#[test]
fn the_real_merge_main_head_keeps_the_fingerprint_and_an_edit_changes_it() {
    let before = fixture("vellum_792_diff_0b05702.json");
    let after = fixture("vellum_792_diff_69f2a0d.json");
    assert_ne!(
        before["merge_base_commit"]["sha"], after["merge_base_commit"]["sha"],
        "the merge of main moved the merge base"
    );
    assert_eq!(fingerprint(&before), fingerprint(&after));
    // Hunk headers and context lines move with the base; they do not count.
    let shifted = json!({"files": [{"filename": "a.rs", "status": "modified",
        "patch": "@@ -10,3 +12,3 @@ fn x()\n ctx\n-old\n+new\n other"}]});
    let base = json!({"files": [{"filename": "a.rs", "status": "modified",
        "patch": "@@ -1,3 +1,3 @@\n ctx2\n-old\n+new\n other2"}]});
    let edited = json!({"files": [{"filename": "a.rs", "status": "modified",
        "patch": "@@ -1,3 +1,3 @@\n ctx2\n-old\n+newer\n other2"}]});
    assert_eq!(fingerprint(&shifted), fingerprint(&base));
    assert_ne!(fingerprint(&edited), fingerprint(&base));
    let capped = json!({"files": vec![json!({"filename": "f"}); 300]});
    assert!(fingerprint(&capped).is_err());
}

#[test]
fn failed_groups_are_listed_once_per_group_commit() {
    let groups =
        failed_groups_from(&[fixture("vellum_failed_group_runs.json")], "main").expect("groups");
    assert_eq!(
        groups
            .iter()
            .map(|group| short(&group.sha).to_owned())
            .collect::<Vec<_>>(),
        {
            let mut shas = vec![
                "aa92e763c4ca".to_owned(),
                "e8ae2a7d8930".to_owned(),
                "9dd9716ebed2".to_owned(),
                "0eb67df42368".to_owned(),
            ];
            shas.sort();
            shas
        }
    );
    let page = json!({"total_count": 101, "workflow_runs": []});
    assert!(failed_groups_from(&[page], "main").is_err());
}

fn text_fixture(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/github/mq_culprit")
        .join(name);
    std::fs::read_to_string(&path).expect("fixture")
}

/// `gh` withholds a coloured log unless asked with `--allow-escape-sequences`:
/// this fake answers a job log only then, the way `gh` does.
fn escape_guarded_log(argv: &[String], log: &str) -> Result<String, String> {
    if argv.iter().any(|arg| arg == "--allow-escape-sequences") {
        Ok(log.to_owned())
    } else {
        Err("the response contains terminal escape sequences; pass \
             --allow-escape-sequences to output it anyway"
            .to_owned())
    }
}

/// The real Vellum logs of #792's groups and #823's lone group. In three of
/// them stdout and stderr interleave, so `Errors while running CTest` sits
/// between the ctest header and the test line; the control (141292977863)
/// prints them in order.
#[test]
fn the_real_interleaved_ctest_logs_name_their_test() {
    for (job, test) in [
        ("141255961067", TEST),
        ("141040611891", TEST),
        ("140652639477", "vellum.app-host-agent-workflow"),
        ("141292977863", TEST),
    ] {
        let log = text_fixture(&format!("vellum_job_{job}.log"));
        let steps = fixture(&format!("vellum_job_{job}.json"));
        let started = steps["steps"]
            .as_array()
            .and_then(|steps| steps.iter().find(|step| step["conclusion"] == "failure"))
            .and_then(|step| step["started_at"].as_str())
            .expect("failing step");
        assert_eq!(
            crate::environment_requeue::failed_tests_in_step(&log, started),
            vec![test.to_owned()],
            "job {job}"
        );
    }
}

#[test]
fn a_group_reading_names_the_failing_test_from_the_real_job_log() {
    let compare = fixture("vellum_group_846_compare.json");
    let group = compare["commits"]
        .as_array()
        .and_then(|commits| commits.last())
        .and_then(|commit| commit["sha"].as_str())
        .expect("group sha")
        .to_owned();
    let runs = json!({"total_count": 2, "check_runs": [
        {"id": 141_255_961_067_u64, "name": CHECK, "status": "completed", "conclusion": "failure",
         "app": {"slug": "github-actions"}},
        {"id": 1, "name": "release-policy", "status": "completed", "conclusion": "success",
         "app": {"slug": "github-actions"}}
    ]});
    let job = fixture("vellum_job_141255961067.json");
    let log = text_fixture("vellum_job_141255961067.log");
    let run_gh = |argv: &[String]| -> Result<String, String> {
        let path = argv.last().cloned().unwrap_or_default();
        if path.contains("/compare/") {
            Ok(compare.to_string())
        } else if path.contains("/check-runs") {
            Ok(runs.to_string())
        } else if path.ends_with("/logs") {
            escape_guarded_log(argv, &log)
        } else if path.contains("/actions/jobs/") {
            Ok(job.to_string())
        } else {
            Err(format!("unexpected read {path}"))
        }
    };
    let reads = GhReads {
        run_gh: &run_gh,
        repo: REPO,
        base: "main",
    };
    let reading = reads.group(&group).expect("reading");
    assert!(reading.complete);
    assert!(!reading.landed);
    assert_eq!(
        reading.members.keys().copied().collect::<Vec<_>>(),
        vec![792, 843, 846, 852]
    );
    assert_eq!(
        reading.tests,
        BTreeMap::from([(TEST.to_owned(), [CHECK.to_owned()].into())])
    );
}

// ── F2: a recorded hold is judged again every pass ─────────────────────

fn held_792(state: &mut State, mode: MqCulpritMode) {
    let fake = Fake::vellum_792();
    evaluate(
        &candidate(mode, 792, MERGE_MAIN_HEAD, &[]),
        &fake,
        state,
        now(),
    );
    pass(state);
    assert!(state.holds.contains_key(&hold_key(REPO, 792)));
}

#[test]
fn a_recorded_hold_is_released_when_the_test_fails_without_it() {
    let mut state = State::default();
    held_792(&mut state, MqCulpritMode::Apply);
    let mut fake = Fake::vellum_792();
    fake.add_group("g900", 5, &[(900, "a900")], &[TEST]);
    assert_eq!(
        evaluate(
            &candidate(MqCulpritMode::Apply, 792, SECOND_MERGE_MAIN_HEAD, &[]),
            &fake,
            &mut state,
            now(),
        ),
        None
    );
    assert!(state.holds.is_empty());
    let status = pass(&mut state);
    assert_eq!(status.decisions[0].outcome, "released");
    assert!(status.summary.is_empty());
}

#[test]
fn a_recorded_hold_is_released_by_a_known_flake_or_a_red_base() {
    let flaky = [TEST.to_owned()];
    let base_red = [CHECK.to_owned()];
    for (flaky, base_red) in [(&flaky[..], &[][..]), (&[][..], &base_red[..])] {
        let mut state = State::default();
        held_792(&mut state, MqCulpritMode::Apply);
        let fake = Fake::vellum_792();
        let judged = Candidate {
            known_flaky: flaky,
            base_red,
            ..candidate(MqCulpritMode::Apply, 792, SECOND_MERGE_MAIN_HEAD, &[])
        };
        assert_eq!(evaluate(&judged, &fake, &mut state, now()), None);
        assert!(state.holds.is_empty());
        assert_eq!(pass(&mut state).decisions[0].outcome, "released");
    }
}

#[test]
fn a_shadow_hold_is_not_enforced_under_apply_without_fresh_evidence() {
    let mut state = State::default();
    held_792(&mut state, MqCulpritMode::Shadow);
    // A shadow record gives the recovery reconcile nothing to keep.
    assert!(!holds_head(&state, REPO, 792, MERGE_MAIN_HEAD));
    // Ten days later, with no failed group left in the window.
    let later = Fake {
        prints: Fake::vellum_792().prints,
        ..Fake::default()
    };
    assert_eq!(
        evaluate(
            &candidate(MqCulpritMode::Apply, 792, SECOND_MERGE_MAIN_HEAD, &[]),
            &later,
            &mut state,
            now() + Duration::days(10),
        ),
        None
    );
    assert!(state.holds.is_empty());
    assert_eq!(pass(&mut state).decisions[0].outcome, "shadow_unconfirmed");
    // With the evidence still in the window, the shadow record is confirmed
    // and enforced.
    let mut state = State::default();
    held_792(&mut state, MqCulpritMode::Shadow);
    assert!(
        evaluate(
            &candidate(MqCulpritMode::Apply, 792, SECOND_MERGE_MAIN_HEAD, &[]),
            &Fake::vellum_792(),
            &mut state,
            now(),
        )
        .is_some()
    );
    assert!(holds_head(&state, REPO, 792, SECOND_MERGE_MAIN_HEAD));
}

#[test]
fn a_hold_never_expires_by_age_and_goes_when_its_pull_request_closes() {
    let mut state = State::default();
    held_792(&mut state, MqCulpritMode::Apply);
    let mut ledger = StewardLedger {
        mq_culprit: std::mem::take(&mut state),
        ..StewardLedger::default()
    };
    let policy = MqCulpritPolicy {
        mode: MqCulpritMode::Apply,
        error: None,
    };
    let open = BTreeSet::from([792_u64]);
    finish(
        &policy,
        REPO,
        Some(&open),
        &mut ledger,
        now() + Duration::days(90),
    );
    assert!(ledger.mq_culprit.holds.contains_key(&hold_key(REPO, 792)));
    let closed = BTreeSet::from([1_u64]);
    finish(&policy, REPO, Some(&closed), &mut ledger, now());
    assert!(ledger.mq_culprit.holds.is_empty());
}

// ── F4 and F5: landed groups, late reads, one read a pass ──────────────

#[test]
fn a_failed_run_whose_group_landed_is_not_a_failed_group() {
    // 36d9617e33b7 failed a run and is #839's merge commit on main.
    let landed = fixture("vellum_group_36d9617e33b7_compare.json");
    assert_eq!(
        members_from_compare(&landed, "36d9617e33b762d776da4525ddbdca5c2ea1c59a"),
        Ok(None)
    );
    // Groups read late, after a member's own head landed: the chain ends at
    // the first commit the base reaches.
    for (name, expected) in [
        (
            "vellum_group_a616c7b8a01f_compare.json",
            vec![769, 791, 825],
        ),
        (
            "vellum_group_ee72f067d4c6_compare.json",
            vec![791, 803, 840, 842, 854],
        ),
    ] {
        let compare = fixture(name);
        let group = compare["commits"]
            .as_array()
            .and_then(|commits| commits.last())
            .and_then(|commit| commit["sha"].as_str())
            .expect("group sha")
            .to_owned();
        let members = members_from_compare(&compare, &group)
            .expect(name)
            .expect("not landed");
        assert_eq!(
            members.keys().copied().collect::<Vec<_>>(),
            expected,
            "{name}"
        );
    }
    // A landed group in the window neither blocks nor counts.
    let mut fake = Fake::vellum_792();
    fake.listed
        .as_mut()
        .expect("listed")
        .as_mut()
        .expect("ok")
        .push(GroupRef {
            sha: "36d9617e33b7".to_owned(),
            at: now().to_rfc3339(),
        });
    fake.groups.insert(
        "36d9617e33b7".to_owned(),
        Ok(GroupReading {
            complete: true,
            landed: true,
            // Were it counted, this would read as the test failing without
            // #792 and release it.
            tests: BTreeMap::from([(TEST.to_owned(), [CHECK.to_owned()].into())]),
            ..GroupReading::default()
        }),
    );
    let mut state = State::default();
    assert!(
        evaluate(
            &candidate(MqCulpritMode::Apply, 792, MERGE_MAIN_HEAD, &[]),
            &fake,
            &mut state,
            now(),
        )
        .is_some()
    );
    assert!(state.unread.is_empty());
}

#[test]
fn an_unreadable_group_is_read_once_a_pass() {
    let mut fake = Fake::vellum_792();
    fake.groups
        .insert("9dd9716ebed2".to_owned(), Err("HTTP 502".to_owned()));
    let mut state = State::default();
    for pr in [792, 843, 852, 846] {
        evaluate(
            &candidate(MqCulpritMode::Apply, pr, "x", &[]),
            &fake,
            &mut state,
            now(),
        );
    }
    let reads = |calls: &[String]| {
        calls
            .iter()
            .filter(|call| *call == "group 9dd9716ebed2")
            .count()
    };
    assert_eq!(reads(&fake.calls.borrow()), 1);
    pass(&mut state);
    evaluate(
        &candidate(MqCulpritMode::Apply, 792, "x", &[]),
        &fake,
        &mut state,
        now(),
    );
    assert_eq!(reads(&fake.calls.borrow()), 2, "a new pass tries it again");
}
