//! `shipyard wait pr <n> --state actionable`'s snapshot, end to end over a
//! fake `gh`: one pull request read, the same admission dry run the steward
//! runs, and the next action an agent follows.
use super::*;
use crate::app::merge_steward_cmd::pr_next_action_snapshot;

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// The repository and policy answers every scenario shares: a merge-queue
/// base whose rules require `macos` and `review-verdict` from GitHub Actions.
const REPO_CASES: &str = r#"
  *"api repos/owner/repo") printf '%s' '{"full_name":"owner/repo","allow_auto_merge":true,"default_branch":"main"}' ;;
  *"rules/branches/main"*) printf '%s' '[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"macos","integration_id":15368},{"context":"review-verdict","integration_id":15368}]}}]' ;;
  *"branches/main/protection/required_status_checks"*) echo 'HTTP 404: Not Found' >&2; exit 1 ;;
  *"mergeQueue(branch"*) printf '%s' '{"data":{"repository":{"mergeQueue":{"entries":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}}' ;;
  *"isInMergeQueue"*) printf '%s' '{"data":{"repository":{"pullRequest":{"number":42,"state":"OPEN","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","isInMergeQueue":false,"mergeQueueEntry":null,"autoMergeRequest":null,"timelineItems":{"pageInfo":{"hasPreviousPage":false},"nodes":[]}}}}}' ;;
  *"contents/.shipyard/config.toml"*) printf '%s\n' '[auto_merge]' 'arm_requires_head_approval = true' 'reviewer_identities = ["shipyard-review[bot]"]' ;;
  *"pulls/42/reviews"*) ;;
  *"commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/check-runs"*) printf '%s' '{"total_count":0,"check_runs":[]}' ;;
  *"commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/statuses"*) printf '%s' '[]' ;;
  *"commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"*"--jq"*) printf '%s\n' '2026-11-01T09:00:00Z' ;;
  *"commits/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"*) printf '%s' '{"commit":{"committer":{"date":"2026-11-01T09:00:00Z"}}}' ;;
  *"pulls/42"*"--jq"*) printf '%s\n' 'shipyard-local[bot]' ;;
"#;

fn check(name: &str, conclusion: &str, at: &str) -> String {
    format!(
        r#"{{"__typename":"CheckRun","name":"{name}","status":"COMPLETED","conclusion":"{conclusion}","startedAt":"{at}","completedAt":"{at}","detailsUrl":"https://github.com/owner/repo/actions/runs/100","checkSuite":{{"app":{{"databaseId":15368}}}}}}"#
    )
}

/// A `gh pr view` answer with [`observation::PR_VIEW_FIELDS`].
fn pr_row(state: &str, base: &str, merge_state: &str, changed_files: u64, rollup: &str) -> String {
    format!(
        r#"{{"id":"PR_kw","number":42,"state":"{state}","isDraft":false,"baseRefName":"{base}","headRefOid":"{HEAD}","headRefName":"feature","mergeStateStatus":"{merge_state}","autoMergeRequest":null,"labels":[],"author":{{"login":"app/shipyard-local"}},"changedFiles":{changed_files},"mergedAt":{merged_at},"statusCheckRollup":[{rollup}]}}"#,
        merged_at = if state == "MERGED" {
            r#""2026-11-01T10:00:00Z""#
        } else {
            "null"
        }
    )
}

fn script(log: &Path, pr_row: &str, comments: &str, extra_cases: &str) -> String {
    format!(
        r#"
# CONFIG_ERROR: this fixture serves its own policy file
printf '%s\n' "$*" >> '{log}'
case "$*" in
  "pr view 42 --repo owner/repo --json "*) printf '%s' '{pr_row}' ;;
  *"issues/42/comments"*) printf '%s\n' '{comments}' ;;
{extra_cases}{REPO_CASES}
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#,
        log = log.display(),
    )
}

fn read_snapshot(temp: &tempfile::TempDir, body: &str) -> (Value, String) {
    read_snapshot_for_base(temp, body, None)
}

fn read_snapshot_for_base(
    temp: &tempfile::TempDir,
    body: &str,
    expected_base: Option<&str>,
) -> (Value, String) {
    let log = temp.path().join("calls");
    let actions = fake_gh(temp, body);
    let state_dir = temp.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let snapshot = crate::head_approval::with_host_review_default(true, || {
        super::super::pr_next_action_snapshot_for_base(
            &actions,
            &state_dir,
            &temp.path().join("global"),
            "owner/repo",
            42,
            expected_base,
        )
    })
    .expect("snapshot");
    let calls = fs::read_to_string(log).unwrap_or_default();
    (snapshot, calls)
}

fn green_rollup() -> String {
    format!(
        "{},{}",
        check("macos", "SUCCESS", "2026-11-01T10:00:00Z"),
        check("review-verdict", "FAILURE", "2026-11-01T10:05:00Z")
    )
}

fn repair_comment(id: u64, at: &str, login: &str, body: &str) -> Value {
    let (kind, login) = login
        .strip_suffix("[bot]")
        .map_or(("User", login), |bot| ("Bot", bot));
    json!({
        "fullDatabaseId": id.to_string(),
        "author": {"__typename": kind, "login": login},
        "authorAssociation": "CONTRIBUTOR",
        "body": body,
        "createdAt": format!("2026-12-09T{at}Z"),
        "updatedAt": format!("2026-12-09T{at}Z"),
        "lastEditedAt": null
    })
}

fn repair_comments_response(head: &str, truncated: bool, comments: &[Value]) -> String {
    let response = json!({"data":{"repository":{"pullRequest":{
        "headRefOid": head,
        "comments": {"pageInfo":{"hasPreviousPage": truncated},"nodes": comments}
    }}}});
    format!("  *\"comments(last:100)\"*) printf '%s' '{response}' ;;\n")
}

fn repaired_red_snapshot(cases: &str) -> (Value, String) {
    let temp = tempfile::tempdir().expect("temp");
    let rollup = format!(
        "{},{}",
        check("macos", "FAILURE", "2026-12-09T02:05:00Z"),
        check("review-verdict", "SUCCESS", "2026-12-09T02:05:00Z")
    );
    let row = pr_row("OPEN", "main", "CLEAN", 3, &rollup);
    let body = script(&temp.path().join("calls"), &row, "", cases);
    read_snapshot(&temp, &body)
}

fn repair_action(snapshot: &Value) -> &str {
    snapshot["next_action"]["action"].as_str().expect("action")
}

#[cfg(unix)]
#[test]
fn repaired_head_comment_read_is_bounded_and_reports_unavailable_evidence() {
    let repair = repair_comment(
        7_572_404_231,
        "02:04:55",
        "shipyard-local[bot]",
        &format!("repaired: red lint and python-39-tests at {HEAD}"),
    );
    let comments = &[repair];
    for (cases, status) in [
        (repair_comments_response(HEAD, true, comments), "truncated"),
        (
            repair_comments_response(&"b".repeat(40), false, comments),
            "head_changed",
        ),
        (
            repair_comments_response(HEAD, false, &[Value::Null]),
            "invalid",
        ),
        (
            "  *\"comments(last:100)\"*) exit 1 ;;\n".to_owned(),
            "read_failed",
        ),
    ] {
        let (snapshot, calls) = repaired_red_snapshot(&cases);
        let comment_calls: Vec<_> = calls
            .lines()
            .filter(|call| {
                call.contains("comments(last:100)") || call.contains("issues/42/comments")
            })
            .collect();
        assert_eq!(comment_calls.len(), 1, "{calls}");
        assert!(comment_calls[0].contains("comments(last:100)"), "{calls}");
        assert!(!comment_calls[0].contains("--paginate"), "{calls}");
        let result =
            crate::app::wait_cmd::evaluate_pr_actionable(Some(&snapshot)).expect("wait result");
        assert_eq!(
            result.observed.get("repair_comment_read"),
            Some(&json!(status)),
            "{snapshot:#}"
        );
        assert!(
            repair_action(&snapshot).starts_with("Required check(s) macos failed"),
            "{snapshot:#}"
        );
    }
}

#[cfg(unix)]
#[test]
fn repaired_head_skips_edited_comments() {
    let repair = format!("repaired: red lint and python-39-tests at {HEAD}");
    let original = repair_comment(7_572_388_921, "02:04:05", "original", &repair);
    let mut edited = repair_comment(7_572_404_231, "02:04:55", "editor", &repair);
    edited["updatedAt"] = json!("2026-12-09T02:05:00Z");
    let (snapshot, _) =
        repaired_red_snapshot(&repair_comments_response(HEAD, false, &[original, edited]));
    assert!(
        repair_action(&snapshot).starts_with("@original (no claim owner),"),
        "{snapshot:#}"
    );
}

#[cfg(unix)]
#[test]
fn repaired_head_uses_the_latest_unreleased_claim() {
    let bot = "shipyard-local[bot]";
    let comments = [
        repair_comment(
            7_572_388_920,
            "02:04:00",
            bot,
            "repair-claim: repair-lane/repair-2 until 2026-12-09 04:03 UTC",
        ),
        repair_comment(
            7_572_388_921,
            "02:04:05",
            bot,
            "repair-claim: shipyard-74 until 2026-12-09T04:03Z",
        ),
        repair_comment(
            7_572_404_231,
            "02:04:55",
            bot,
            &format!("repaired: red lint and python-39-tests at {HEAD}"),
        ),
        repair_comment(
            7_572_404_232,
            "02:04:56",
            bot,
            "repair-claim-released: shipyard-74 (pushed and commented)",
        ),
        repair_comment(
            7_572_404_233,
            "02:04:57",
            bot,
            "repair-claim: pr-driver until 2026-12-09T05:03Z",
        ),
    ];
    let (snapshot, _) =
        repaired_red_snapshot(&repair_comments_response(HEAD, false, &comments[..3]));
    assert!(
        repair_action(&snapshot).starts_with("@shipyard-74,"),
        "{snapshot:#}"
    );
    let (snapshot, _) = repaired_red_snapshot(&repair_comments_response(HEAD, false, &comments));
    assert!(
        repair_action(&snapshot).starts_with("@repair-lane/repair-2,"),
        "{snapshot:#}"
    );
}

#[cfg(unix)]
#[test]
fn pending_head_waits_for_capacity_and_becomes_claimable_at_expiry() {
    let pending = "b".repeat(40);
    for (until, actor, actionable) in [
        ("2099-01-01T00:00Z", "operator", false),
        ("2020-01-01T00:00Z", "repair", true),
    ] {
        let body = format!(
            "pending-head: lane-a {pending} until {until} reason=needs-receipt gate=autoreview"
        );
        let comments = [repair_comment(
            7_572_388_920,
            "02:04:00",
            "shipyard-local[bot]",
            &body,
        )];
        let (snapshot, _) =
            repaired_red_snapshot(&repair_comments_response(HEAD, false, &comments));
        assert_eq!(snapshot["next_action"]["actor"], actor, "{snapshot:#}");
        assert_eq!(snapshot["actionable"], actionable, "{snapshot:#}");
        let action = repair_action(&snapshot);
        assert!(action.contains(&pending), "{action}");
        assert_eq!(action.contains("lane-a owns"), !actionable, "{action}");
    }
}

#[cfg(unix)]
#[test]
fn a_kept_repair_names_its_blocker_and_the_command_only_at_the_head_it_was_made_on() {
    let (kept, old) = ("b".repeat(40), "c".repeat(40));
    for (base, resumes) in [(HEAD, true), (old.as_str(), false)] {
        let body = format!(
            "repair-claim-released: repair-lane/kept\npending-head: repair-lane/kept {kept} until \
             2020-01-01T00:00Z reason=needs-host gate=`macos`\n\nThis repair is committed but not \
             pushed. It was made on head {base}. While that is"
        );
        let comments = [repair_comment(
            7_572_388_920,
            "02:04:00",
            "shipyard-local[bot]",
            &body,
        )];
        let (snapshot, _) =
            repaired_red_snapshot(&repair_comments_response(HEAD, false, &comments));
        assert_eq!(snapshot["next_action"]["actor"], "repair", "{snapshot:#}");
        let action = repair_action(&snapshot);
        assert!(action.contains(&kept), "{action}");
        assert_eq!(
            action.contains("shipyard claim resume --pr"),
            resumes,
            "{action}"
        );
        assert_eq!(action.contains("needs-host (`macos`)"), resumes, "{action}");
        assert_eq!(action.contains(&old), !resumes, "{action}");
    }
}

#[cfg(unix)]
#[test]
fn repaired_head_uses_a_valid_agent_trailer_or_marks_the_login_as_fallback() {
    let bot = "shipyard-local[bot]";
    for (agent, owner) in [
        ("infra-review2", "@infra-review2"),
        ("infra@review2", "@shipyard-local[bot] (no claim owner)"),
        (&"x".repeat(65), "@shipyard-local[bot] (no claim owner)"),
    ] {
        let repair = format!(
            "repaired: red lint and python-39-tests at {HEAD}\n\n<!-- session: Daniels-Mac-Studio-m3/fleet-pass-reviewer-Daniels-Mac-Studio-m3-20261210T020452Z-60817 agent: {agent} -->"
        );
        let comments = [repair_comment(7_572_404_231, "02:04:55", bot, &repair)];
        let (snapshot, _) =
            repaired_red_snapshot(&repair_comments_response(HEAD, false, &comments));
        assert!(
            repair_action(&snapshot).starts_with(&format!("{owner},")),
            "{snapshot:#}"
        );
    }
}

#[cfg(unix)]
#[test]
fn repaired_head_advice_requires_a_current_comment_and_failed_required_checks() {
    let current = format!("repaired: restore runner setup at {HEAD}");
    let older = format!("repaired: restore runner setup at {}", "b".repeat(40));
    let malformed = format!("repaired: restore runner setup at {HEAD} needs re-review");
    let abbreviated = format!("repaired: restore runner setup at {}", &HEAD[..12]);
    for (case, conclusion, newest, latest_at, owner_expected) in [
        ("red", "FAILURE", current.as_str(), "10:01:00", true),
        ("green", "SUCCESS", current.as_str(), "10:01:00", false),
        ("older head", "FAILURE", older.as_str(), "10:01:00", false),
        (
            "malformed",
            "FAILURE",
            malformed.as_str(),
            "10:01:00",
            false,
        ),
        (
            "abbreviated",
            "FAILURE",
            abbreviated.as_str(),
            "10:01:00",
            false,
        ),
        ("tied", "FAILURE", current.as_str(), "10:00:00", true),
    ] {
        let temp = tempfile::tempdir().expect("temp");
        let rollup = format!(
            "{},{},{}",
            check("macos", conclusion, "2026-11-01T10:05:00Z"),
            check("review-verdict", "SUCCESS", "2026-11-01T10:05:00Z"),
            check("advisory", "FAILURE", "2026-11-01T10:05:00Z")
        );
        let row = pr_row("OPEN", "main", "CLEAN", 3, &rollup);
        let comments = [
            repair_comment(6_133_406_039, "10:00:00", "earlier-repairer", &current),
            repair_comment(6_133_406_040, latest_at, "repairer", newest),
            repair_comment(6_133_406_041, "10:02:00", "observer", "Watching CI"),
        ];
        let cases = repair_comments_response(HEAD, false, &comments);
        let body = script(&temp.path().join("calls"), &row, "", &cases);
        let (snapshot, calls) = read_snapshot(&temp, &body);
        let action = snapshot["next_action"]["action"].as_str().expect("action");
        if owner_expected {
            assert_eq!(
                action,
                "@repairer (no claim owner), fix the red checks on your repaired head. Failed required checks: macos.",
                "{case}: {snapshot:#}"
            );
            assert_eq!(snapshot["actionable"], true, "{snapshot:#}");
            assert_eq!(snapshot["next_action"]["stop"], false, "{snapshot:#}");
        } else {
            assert!(
                !action.contains("your repaired head"),
                "{case}: {snapshot:#}"
            );
            if conclusion == "FAILURE" {
                assert!(
                    action.starts_with("Required check(s) macos failed"),
                    "{case}: {snapshot:#}"
                );
            } else {
                assert!(!calls.contains("comments(last:100)"), "{calls}");
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn a_dry_run_reads_the_machine_global_quarantine_file() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let global = temp.path().join("global");
    fs::create_dir_all(&global).expect("global");
    let quarantine = temp.path().join("review-quarantine.txt");
    fs::write(
        &quarantine,
        format!("owner/repo#42 {HEAD} reviewer_unverified_exhausted since=1763049600\n"),
    )
    .expect("quarantine");
    fs::write(
        global.join("config.toml"),
        format!(
            "[loop]\nreview_quarantine_file = \"{}\"\n",
            quarantine.display()
        ),
    )
    .expect("config");
    let body = script(
        &log,
        &pr_row("OPEN", "main", "CLEAN", 3, &green_rollup()),
        "",
        "",
    );
    let actions = fake_gh(&temp, &body);
    let state_dir = temp.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let snapshot = crate::head_approval::with_host_review_default(true, || {
        pr_next_action_snapshot(&actions, &state_dir, &global, "owner/repo", 42)
    })
    .expect("snapshot");
    // The quarantined head is named for the author, not left as a wait on
    // the reviewer.
    assert_eq!(snapshot["blocked_on"], "review_quarantined", "{snapshot:#}");
    assert_eq!(snapshot["next_action"]["actor"], "author", "{snapshot:#}");
    assert_eq!(snapshot["loop"]["state"], "quarantined", "{snapshot:#}");
}

#[cfg(unix)]
#[test]
fn a_retargeted_pr_does_not_produce_advice_for_its_old_base() {
    let temp = tempfile::tempdir().expect("temp");
    let body = script(
        &temp.path().join("calls"),
        &pr_row("OPEN", "release", "CLEAN", 3, &green_rollup()),
        "",
        "",
    );
    let (snapshot, calls) = read_snapshot_for_base(&temp, &body, Some("main"));
    assert!(crate::app::pr_cmd::repair_deadline_warning("owner/repo", 42, &snapshot).is_none());
    assert!(!calls.contains("rules/branches/release"), "{calls}");
}

#[cfg(unix)]
#[test]
fn a_hold_at_the_exact_head_is_the_repair_lanes_move_with_the_record_linked() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let at = (chrono::Utc::now() - chrono::Duration::minutes(61)).to_rfc3339();
    let hold = format!(
        r#"{{"id":6544000001,"login":"shipyard-review[bot]","type":"Bot","at":"{at}","body":"verdict: HOLD head:{HEAD}","performed_via_github_app_id":99}}"#
    );
    let body = script(
        &log,
        &pr_row("OPEN", "main", "CLEAN", 3, &green_rollup()),
        &hold,
        "",
    );
    let (snapshot, calls) = read_snapshot(&temp, &body);
    assert_eq!(
        snapshot["blocked_on"], "held:review-verdict",
        "{snapshot:#}\n{calls}"
    );
    assert_eq!(snapshot["actionable"], true);
    assert_eq!(snapshot["next_action"]["actor"], "repair");
    assert_eq!(snapshot["next_action"]["stop"], false);
    let action = snapshot["next_action"]["action"]
        .as_str()
        .expect("action text");
    assert!(action.starts_with("repair-deadline-exceeded"), "{action}");
    assert!(action.contains("HOLD by shipyard-review[bot]"), "{action}");
    assert!(
        action.contains("https://github.com/owner/repo/pull/42#issuecomment-6544000001"),
        "{action}"
    );
    assert_eq!(snapshot["held_by"]["holder"], "shipyard-review[bot]");
    assert_eq!(snapshot["state"], "OPEN");
    assert_eq!(snapshot["headRefOid"], HEAD);
    assert_eq!(snapshot["required_contexts"][0], "macos (app_id=15368)");
    assert!(
        !calls.contains("enqueuePullRequest") && !calls.contains("-X POST"),
        "a snapshot must not mutate:\n{calls}"
    );
}

#[cfg(unix)]
#[test]
fn open_pr_advice_warns_about_a_current_counted_hold() {
    let (lines, calls) = run_open_pr_advice("main", 1);
    assert!(calls.contains("pr view 42"), "{calls}");
    assert!(
        lines.iter().any(|line| {
            line.contains("https://github.com/owner/repo/pull/42")
                && line.contains("repair-deadline-exceeded")
        }),
        "{lines:?}\n{calls}"
    );
}

#[cfg(unix)]
#[test]
fn open_pr_advice_skips_hold_snapshots_for_non_default_bases() {
    let (lines, calls) = run_open_pr_advice("release", 1);
    assert!(!calls.contains("pr view 42"), "{lines:?}\n{calls}");
}

/// #43 carries only the owner marker, and changes `src/app` like this branch.
#[cfg(unix)]
#[test]
fn open_pr_advice_names_a_sibling_that_fits_and_counts_it() {
    let named = |lines: &[String]| lines.iter().any(|line| line.contains("--fold sibling"));
    let (lines, calls) = run_open_pr_advice("release", 990);
    assert!(named(&lines), "{lines:?}\n{calls}");
    assert!(calls.contains("name=repo -F number=43"), "{calls}");
    let (lines, _) = run_open_pr_advice("release", 991);
    assert!(!named(&lines), "1001 lines do not fit: {lines:?}");
}

#[cfg(unix)]
fn run_open_pr_advice(base: &str, counted_lines: usize) -> (Vec<String>, String) {
    let temp = tempfile::tempdir().expect("temp");
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(temp.path())
            .args(args)
            .output()
            .expect("git");
        assert!(output.status.success(), "{args:?}: {output:?}");
    };
    git(&["init"]);
    git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/owner/repo.git",
    ]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--allow-empty",
        "-m",
        "Initial",
    ]);
    git(&["update-ref", &format!("refs/remotes/origin/{base}"), "HEAD"]);
    fs::create_dir_all(temp.path().join("src/app")).expect("src");
    fs::write(temp.path().join("src/app/a.rs"), "// a\n").expect("file");
    git(&["add", "src"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-m",
        "Change src/app",
    ]);
    let log = temp.path().join("calls");
    let hold = format!(
        r#"{{"id":6544000001,"login":"shipyard-review[bot]","type":"Bot","at":"2026-11-01T11:00:00Z","body":"verdict: HOLD head:{HEAD}","performed_via_github_app_id":99}}"#
    );
    let now = chrono::Utc::now().to_rfc3339();
    let list = r#"
  *"number=43"*) printf '%s' '{"data":{"repository":{"pullRequest":{"state":"OPEN","isInMergeQueue":false,"reviewDecision":null,"comments":{"totalCount":0,"nodes":[]},"files":{"totalCount":1,"nodes":[{"path":"src/app/b.rs","additions":10,"deletions":0}]}}}}}' ;;
  *"pulls?state=open"*) printf '%s' '[[{"number":43,"head":{"ref":"sibling"},"draft":false,"auto_merge":null,"labels":[],"created_at":"NOW","body":"<!-- shipyard-owner: host=m5 client=other sid=advice-session at=NOW -->"},{"number":42,"head":{"ref":"held-branch"},"base":{"repo":{"default_branch":"main"}},"created_at":"2026-11-01T10:00:00Z","body":"<!-- whence {\"prov\":{\"session\":\"advice-session\"}} -->"}]]' ;;
"#
    .replace("NOW", &now);
    let body = script(
        &log,
        &pr_row("OPEN", "main", "CLEAN", 3, &green_rollup()),
        &hold,
        &list,
    );
    let actions = fake_gh(&temp, &body);
    let config = crate::config::LoadedConfig {
        data: toml::Table::new(),
        global_dir: temp.path().join("global"),
        project_dir: None,
        local_dir: None,
        local_overlay_source: crate::config::LocalOverlaySource::None,
    };
    let paths = crate::paths::RuntimePaths::for_platform(
        crate::platform::Platform::current(),
        temp.path(),
        crate::identity::RuntimeMode::Shipyard,
    );
    fs::create_dir_all(&paths.state_dir).expect("state dir");
    let mut lines = Vec::new();
    crate::head_approval::with_host_review_default(true, || {
        crate::app::pr_cmd::open_pr_advice(
            actions,
            temp.path(),
            &config,
            base,
            counted_lines,
            &paths,
            "advice-session",
            &mut |line| lines.push(line.to_owned()),
        )
    })
    .expect("advice");
    (lines, fs::read_to_string(log).expect("calls"))
}

#[cfg(unix)]
fn optional_verdict_comment_response(verdict: &str, head: &str) -> String {
    let marker = match verdict {
        "outsider" => "HOLD",
        "edited" => "APPROVE",
        _ => verdict,
    };
    let mut comment = repair_comment(
        7_963_916_099,
        "19:04:59",
        "shipyard-local[bot]",
        &format!(
            "reviewer: infra-review2\n<!-- session: m3/fleet-pass-reviewer-test -->\nverdict: {marker} head:{head}"
        ),
    );
    comment["id"] = json!("IC_kwDOTeE11M8AAAAB2q-3Qw");
    comment["authorAssociation"] = json!("NONE");
    comment["createdAt"] = json!("2026-12-22T19:04:59Z");
    comment["updatedAt"] = comment["createdAt"].clone();
    if verdict == "outsider" {
        comment["author"] = json!({"__typename": "User", "login": "outsider"});
    }
    if verdict == "edited" {
        comment["lastEditedAt"] = comment["createdAt"].clone();
    }
    let comments = if verdict.is_empty() {
        vec![]
    } else {
        vec![comment]
    };
    if verdict == "unread" {
        r#"  *"comments(last:100)"*) echo 'HTTP 503' >&2; exit 1 ;;"#.to_owned()
    } else {
        repair_comments_response(HEAD, verdict == "truncated", &comments)
    }
}

#[cfg(unix)]
#[test]
fn actionable_wait_reads_verdicts_without_a_required_verdict_check() {
    let older_head = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let edited = "approval_excluded:edited";
    let cases = [
        ("HOLD", HEAD, "SUCCESS", "held:review-verdict", true),
        ("APPROVE", HEAD, "SUCCESS", "ready", false),
        ("", HEAD, "SUCCESS", "no_verdict", false),
        ("APPROVE", older_head, "SUCCESS", "no_verdict", false),
        ("unread", HEAD, "SUCCESS", "approval_unread", false),
        ("truncated", HEAD, "SUCCESS", "approval_unread", false),
        ("outsider", HEAD, "SUCCESS", "no_verdict", false),
        ("edited", HEAD, "SUCCESS", edited, false),
        ("HOLD", HEAD, "FAILURE", "required_failed:macos", true),
    ];
    for (verdict, head, conclusion, token, actionable) in cases {
        let temp = tempfile::tempdir().expect("temp");
        let log = temp.path().join("calls");
        let rollup = check("macos", conclusion, "2026-12-22T19:20:00Z");
        let comment_read = optional_verdict_comment_response(verdict, head);
        let cases = format!(
            r#"
  *"rules/branches/main"*) printf '%s' '[{{"type":"required_status_checks","parameters":{{"required_status_checks":[{{"context":"macos","integration_id":15368}}]}}}}]' ;;
  *"contents/.shipyard/config.toml"*) printf '%s\n' '[auto_merge]' 'reviewer_signers = ["infra-review2"]' 'reviewer_stamp_sessions = ["fleet-pass-reviewer-*"]' ;;
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{no_base_changes}' ;;
{comment_read}
"#,
            no_base_changes = crate::head_approval::base_change::NO_BASE_CHANGES,
        );
        let row = pr_row("OPEN", "main", "CLEAN", 3, &rollup);
        let body = script(&log, &row, "", &cases);
        let (snapshot, calls) = read_snapshot(&temp, &body);
        assert_eq!(
            snapshot["blocked_on"], token,
            "{verdict}: {snapshot:#}\n{calls}"
        );
        assert_eq!(snapshot["actionable"], actionable, "{snapshot:#}");
        assert_eq!(
            snapshot["required_contexts"],
            json!(["macos (app_id=15368)"])
        );
        assert_eq!(
            calls
                .matches("comments(last:100){pageInfo{hasPreviousPage} nodes{id ")
                .count(),
            usize::from(conclusion == "SUCCESS"),
            "{calls}"
        );
        if conclusion == "SUCCESS" {
            assert_eq!(calls.matches("comments(last:100)").count(), 1, "{calls}");
            assert!(!calls.contains("issues/42/comments"), "{calls}");
            assert!(!calls.contains("node(id:"), "{calls}");
        }
        if token == "held:review-verdict" {
            fs::remove_file(&log).expect("reset call log");
            let (ordinary, calls) = read_snapshot_for_base(&temp, &body, Some("main"));
            assert_eq!(ordinary["blocked_on"], "ready", "{ordinary:#}");
            assert_eq!(ordinary["decision"], snapshot["decision"]);
            assert!(!calls.contains("comments(last:100)"), "{calls}");
        }
        let action = snapshot["next_action"]["action"].as_str().expect("action");
        match token {
            "held:review-verdict" => assert!(
                action.contains("https://github.com/owner/repo/pull/42#issuecomment-7963916099"),
                "{action}"
            ),
            "ready" => assert!(action.contains("Approved and green"), "{action}"),
            "approval_unread" => assert!(action.contains("could not be read"), "{action}"),
            "no_verdict" => assert!(
                action.contains("awaiting the standing reviewer"),
                "{action}"
            ),
            _ => {}
        }
    }
}

#[cfg(unix)]
fn carried_predecessor_script(log: &Path, predecessor: &str, predecessor_reviews: &Path) -> String {
    let rollup = format!(
        "{},{}",
        check("macos", "SUCCESS", "2026-11-01T10:00:00Z"),
        check("review-verdict", "SUCCESS", "2026-11-01T10:05:00Z")
    );
    let row = pr_row("OPEN", "main", "CLEAN", 3, &rollup);
    let review = json!({
        "id": 123, "login": "shipyard-review[bot]", "type": "Bot",
        "state": "APPROVED", "commit_id": HEAD, "at": "2026-11-01T10:04:00Z"
    });
    let listing = json!({"data":{"repository":{"pullRequests":{
        "pageInfo":{"hasNextPage":false}, "nodes":[{
            "number":41, "state":"OPEN", "isDraft":false, "isCrossRepository":false,
            "headRefName":"predecessor", "baseRefName":"main", "headRefOid":predecessor,
            "author":{"login":"other"}, "carriedCommits":{
                "totalCount":1, "nodes":[{"commit":{"oid":predecessor}}]
            }
        }]
    }}}});
    let cases = format!(
        r#"
  # CARRIED_COMMITS and potentialMergeCommit disable shims that bypass the call log.
  *"mergeQueue(branch"*) printf '%s' '{{"data":{{"repository":{{"mergeQueue":null}}}}}}' ;;
  *"pulls/42/reviews"*) printf '%s\n' '{review}' ;;
  *"BASE_REF_CHANGED_EVENT"*) printf '%s' '{no_base_changes}' ;;
  *"/compare/main...{HEAD}?"*"total_commits"*) printf '%s' '{{"total":2,"shas":["{predecessor}","{HEAD}"]}}' ;;
  *"carriedCommits"*) printf '%s' '{listing}' ;;
  *"isInMergeQueue"*"number=41"*) printf '%s' '{{"data":{{"repository":{{"pullRequest":{{"number":41,"state":"OPEN","headRefOid":"{predecessor}","isInMergeQueue":false,"mergeQueueEntry":null,"autoMergeRequest":null,"timelineItems":{{"pageInfo":{{"hasPreviousPage":false}},"nodes":[]}}}}}}}}}}' ;;
  *"pulls/41/reviews"*) cat '{reviews}' ;;
  *"issues/41/comments"*) ;;
  "api repos/owner/repo/git/ref/heads/main") printf '%s' '{{"ref":"refs/heads/main","object":{{"type":"commit","sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}}}}' ;;
  *"mergePullRequest("*'expectedHeadOid:$head'*"head={HEAD}"*) printf '%s' '{{"data":{{"mergePullRequest":{{"pullRequest":{{"number":42,"merged":true}}}}}}}}' ;;
"#,
        reviews = predecessor_reviews.display(),
        no_base_changes = crate::head_approval::base_change::NO_BASE_CHANGES,
    );
    script(log, &row, "", &cases)
}

#[cfg(unix)]
#[test]
fn approved_and_green_without_a_merge_queue_is_provisional() {
    use crate::app::merge_steward_cmd::ready_event::{ReadyEvent, observe_event_pr};
    use crate::app::relay_cmd::steward_actions;

    const PREDECESSOR: &str = "cccccccccccccccccccccccccccccccccccccccc";
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let reviews = temp.path().join("reviews-41");
    fs::write(&reviews, "").expect("no predecessor approval");
    let body = carried_predecessor_script(&log, PREDECESSOR, &reviews);
    let relay = || steward_actions(Some(temp.path()), "owner/repo", Duration::from_mins(10));
    assert!(relay().is_empty());
    assert_provisional_snapshot(&temp, &body);

    // Only an applying pass checks for overlap. Feed its actual PR rows to the
    // relay's tick reader, keeping the successor and the ledger across passes.
    let control = mutation_control(&temp, "studio", "studio");
    let mut ledger = StewardLedger::default();
    let event = ReadyEvent {
        repo: "owner/repo".to_owned(),
        base: "main".to_owned(),
        number: 42,
        head: HEAD.to_owned(),
    };
    let actions = fake_gh(&temp, &body);
    let observation = observe_event_pr(&actions, &event).expect("successor");
    let args = single_repo_args(&event.repo, &event.base, true);
    let policy = cancellation::pass_policy(&actions, &args, &observation);
    let mut apply = |tick: u8| {
        fs::write(&log, "").expect("reset calls");
        let (prs, _) = crate::head_approval::with_host_review_default(true, || {
            cancellation::apply_pr_plans(
                &actions,
                &args,
                &observation,
                &policy,
                &control.state_dir.join("merge-steward.json"),
                &mut ledger,
                Some(&control),
            )
        });
        let calls = fs::read_to_string(&log).expect("applied calls");
        assert_eq!(calls.matches("carriedCommits").count(), 1, "{calls}");
        assert_eq!(calls.matches("pulls/41/reviews").count(), 1, "{calls}");
        let report = json!({"repos": [{"repo": event.repo, "prs": prs}]});
        let path = temp.path().join(format!("owner_repo-{tick}.json"));
        fs::write(path, report.to_string()).expect("tick report");
        let pr = &report["repos"][0]["prs"][0];
        assert_eq!(pr["number"], 42);
        assert_eq!(pr["head_sha"], HEAD);
        let text = relay().remove(&42).expect("relay guidance").1;
        assert_eq!(pr["next_action"]["action"], text, "{pr:#}");
        (pr.clone(), text, calls)
    };
    let (refused, guidance, calls) = apply(1);
    assert_eq!(refused["blocked_on"], "carries_unapproved_commits:#41");
    assert_eq!(refused["mutation"], refused["blocked_on"], "{refused:#}");
    assert_eq!(refused["next_action"]["actor"], "author");
    assert!(guidance.contains("wait for #41's approval"), "{guidance}");
    assert!(guidance.contains("drop its commits"), "{guidance}");
    assert!(!calls.contains("mutation("), "{calls}");

    // A fresh tick informs the relay. A single-PR read still has no such evidence.
    fs::write(&log, "").expect("reset calls");
    assert_provisional_snapshot(&temp, &body);
    let approval = json!({
        "id": 124, "login": "shipyard-review[bot]", "type": "Bot",
        "state": "APPROVED", "commit_id": PREDECESSOR, "at": "2026-11-01T10:06:00Z"
    });
    fs::write(reviews, approval.to_string()).expect("approve predecessor");
    // An approval alone is not fresh applied evidence. This read still
    // has its normal budget and must not overwrite the previous tick.
    fs::write(&log, "").expect("reset calls");
    assert_provisional_snapshot(&temp, &body);
    assert_eq!(relay().remove(&42).expect("prior refusal").1, guidance);
    let (cleared, guidance, calls) = apply(2);
    assert_eq!(cleared["blocked_on"], "admitted", "{cleared:#}\n{calls}");
    assert!(cleared["error"].is_null(), "{cleared:#}");
    assert_eq!(cleared["mutation"], format!("merged_exact_head:{HEAD}"));
    assert_eq!(calls.matches("mergePullRequest(").count(), 1, "{calls}");
    assert_eq!(cleared["next_action"]["actor"], "nobody");
    assert!(!guidance.contains("#41"), "{guidance}");
}

#[cfg(unix)]
fn assert_provisional_snapshot(temp: &tempfile::TempDir, body: &str) {
    let ledger = temp.path().join("state/merge-steward.json");
    let before = fs::read(&ledger).ok();
    let (snapshot, calls) = read_snapshot(temp, body);
    assert_eq!(fs::read(ledger).ok(), before);
    assert!(
        !calls.contains("mutation(") && !calls.contains("-X POST"),
        "{calls}"
    );
    assert_eq!(snapshot["number"], 42);
    assert_eq!(snapshot["headRefOid"], HEAD);
    assert!(snapshot["mutation"].is_null(), "{snapshot:#}");
    assert_eq!(snapshot["blocked_on"], "ready", "{snapshot:#}\n{calls}");
    assert_eq!(
        snapshot["required_contexts"],
        json!(["macos (app_id=15368)", "review-verdict (app_id=15368)"])
    );
    assert_eq!(snapshot["actionable"], false);
    assert_eq!(snapshot["next_action"]["actor"], "steward");
    assert_eq!(snapshot["next_action"]["stop"], false);
    let action = snapshot["next_action"]["action"].as_str().expect("action");
    assert!(action.contains("may still hold"), "{action}");
    assert!(!action.contains("next pass"), "{action}");

    // Only the existing snapshot reads, including the approval and code owner checks.
    let reads = [
        ("pr view 42 ", 1),
        ("api repos/owner/repo\n", 1),
        ("rules/branches/main", 2),
        ("branches/main/protection/required_status_checks", 1),
        ("mergeQueue(branch", 1),
        ("/check-runs?", 1),
        ("contents/.shipyard/config.toml", 3),
        ("isInMergeQueue", 1),
        ("pulls/42/reviews", 1),
        ("issues/42/comments", 1),
        ("BASE_REF_CHANGED_EVENT", 1),
    ];
    let total = reads.iter().map(|(_, count)| count).sum::<usize>();
    assert_eq!(calls.lines().count(), total, "{calls}");
    for (read, count) in reads {
        assert_eq!(calls.matches(read).count(), count, "{read}\n{calls}");
    }
}

#[cfg(unix)]
#[test]
fn green_with_no_verdict_is_a_wait_not_an_action() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let body = script(
        &log,
        &pr_row("OPEN", "main", "BEHIND", 3, &green_rollup()),
        "",
        "",
    );
    let (snapshot, calls) = read_snapshot(&temp, &body);
    assert_eq!(
        snapshot["blocked_on"], "no_verdict",
        "{snapshot:#}\n{calls}"
    );
    assert_eq!(snapshot["actionable"], false);
    assert_eq!(snapshot["next_action"]["actor"], "steward");
    assert_eq!(snapshot["next_action"]["action"], "none_for_author");
    assert_eq!(snapshot["merge_state"], "BEHIND");
}

#[cfg(unix)]
#[test]
fn a_failed_required_check_names_the_check() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let rollup = format!(
        "{},{}",
        check("macos", "FAILURE", "2026-11-01T10:00:00Z"),
        check("review-verdict", "FAILURE", "2026-11-01T10:05:00Z")
    );
    let body = script(&log, &pr_row("OPEN", "main", "CLEAN", 3, &rollup), "", "");
    let (snapshot, calls) = read_snapshot(&temp, &body);
    assert_eq!(
        snapshot["blocked_on"], "required_failed:macos,review-verdict",
        "{snapshot:#}\n{calls}"
    );
    assert_eq!(snapshot["actionable"], true);
    assert_eq!(snapshot["next_action"]["actor"], "author");
    let action = snapshot["next_action"]["action"]
        .as_str()
        .expect("action text");
    assert!(
        action.contains("shipyard diagnose --pr 42 --repo owner/repo"),
        "{action}"
    );
}

#[cfg(unix)]
#[test]
fn an_ordinary_red_with_a_hold_comment_keeps_the_ci_action() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let rollup = format!(
        "{},{}",
        check("macos", "FAILURE", "2026-11-01T10:00:00Z"),
        check("review-verdict", "FAILURE", "2026-11-01T10:05:00Z")
    );
    let hold = format!(
        r#"{{"id":6544000001,"login":"shipyard-review[bot]","type":"Bot","at":"2026-11-01T10:06:00Z","body":"verdict: HOLD head:{HEAD}","performed_via_github_app_id":99}}"#
    );
    let body = script(
        &log,
        &pr_row("OPEN", "main", "CLEAN", 3, &rollup),
        &hold,
        "",
    );
    let (snapshot, calls) = read_snapshot(&temp, &body);
    assert_eq!(
        snapshot["blocked_on"], "required_failed:macos,review-verdict",
        "{snapshot:#}\n{calls}"
    );
    assert_eq!(snapshot["next_action"]["actor"], "author");
    assert_eq!(
        crate::app::pr_cmd::repair_deadline_warning("owner/repo", 42, &snapshot),
        None,
        "{snapshot:#}"
    );
}

#[cfg(unix)]
#[test]
fn a_merged_pull_request_stops_the_caller_before_any_admission_read() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let body = script(&log, &pr_row("MERGED", "main", "UNKNOWN", 3, ""), "", "");
    let (snapshot, calls) = read_snapshot(&temp, &body);
    assert_eq!(snapshot["blocked_on"], "merged", "{snapshot:#}");
    assert_eq!(snapshot["merged"], true);
    assert_eq!(snapshot["actionable"], true);
    assert_eq!(snapshot["next_action"]["stop"], true);
    assert_eq!(snapshot["next_action"]["actor"], "nobody");
    let action = snapshot["next_action"]["action"]
        .as_str()
        .expect("action text");
    assert!(action.contains("2026-11-01T10:00:00Z"), "{action}");
    assert!(action.contains("stacked on `feature`"), "{action}");
    assert!(action.contains("retargeted to `main`"), "{action}");
    assert_eq!(
        calls.lines().count(),
        2,
        "a merged pull request costs the view and the settings read only:\n{calls}"
    );
}

#[cfg(unix)]
#[test]
fn a_stacked_pull_request_waits_for_its_open_parent() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let parent = r#"  *"pr list --repo owner/repo --head feat/parent"*) printf '%s' '[{"number":7}]' ;;
"#;
    let body = script(
        &log,
        &pr_row("OPEN", "feat/parent", "CLEAN", 3, &green_rollup()),
        "",
        parent,
    );
    let (snapshot, _) = read_snapshot(&temp, &body);
    assert_eq!(
        snapshot["blocked_on"], "stacked_on:feat/parent",
        "{snapshot:#}"
    );
    assert_eq!(snapshot["actionable"], false);
    assert_eq!(snapshot["next_action"]["actor"], "steward");
    let action = snapshot["next_action"]["action"]
        .as_str()
        .expect("action text");
    assert!(
        action.contains("shipyard wait pr 7 --state merged"),
        "{action}"
    );

    // The parent gone (merged, branch kept): retarget now.
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let no_parent = r#"  *"pr list --repo owner/repo --head feat/parent"*) printf '%s' '[]' ;;
  *"rules/branches/feat%2Fparent"*) printf '%s' '[[]]' ;;
"#;
    let body = script(
        &log,
        &pr_row("OPEN", "feat/parent", "CLEAN", 3, &green_rollup()),
        "",
        no_parent,
    );
    let (snapshot, _) = read_snapshot(&temp, &body);
    assert_eq!(snapshot["actionable"], true);
    assert_eq!(snapshot["next_action"]["actor"], "author");
    assert!(
        snapshot["next_action"]["action"]
            .as_str()
            .is_some_and(|action| action.contains("retarget this pull request to `main` now")),
        "{snapshot:#}"
    );
}

fn release_snapshot(rules_case: &str) -> (Value, String) {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let body = script(
        &log,
        &pr_row("OPEN", "release/v1.0.10", "CLEAN", 3, &green_rollup()),
        "",
        rules_case,
    );
    read_snapshot(&temp, &body)
}

fn release_rules(contexts: &str) -> String {
    format!(
        r#"  *"rules/branches/release%2Fv1.0.10"*) printf '%s' '[[{{"type":"required_status_checks","ruleset_id":5,"parameters":{{"required_status_checks":[{contexts}]}}}}]]' ;;
"#
    )
}

fn assert_release_stop(snapshot: &Value) {
    assert_eq!(
        snapshot["blocked_on"], "release_base:release/v1.0.10",
        "{snapshot:#}"
    );
    assert_eq!(snapshot["actionable"], true);
    assert_eq!(snapshot["next_action"]["actor"], "owner", "{snapshot:#}");
    assert_eq!(snapshot["next_action"]["stop"], true);
    let action = snapshot["next_action"]["action"].as_str().expect("action");
    assert!(
        action.starts_with("stop: no standing review path for base `release/v1.0.10`"),
        "{action}"
    );
    assert!(action.contains("Don't retarget to `main`"), "{action}");
    assert!(!action.contains("retarget this pull request"), "{action}");
}

/// A release refresh (spectr 348, 2026-11-15): a `release/*` base is a
/// release base, not a stack, and always the owner's stop. Its pattern
/// decides it, so neither the parent lookup nor its rules are read.
#[cfg(unix)]
#[test]
fn a_release_base_stops_with_the_landing_path_and_is_never_a_stack() {
    let (snapshot, calls) = release_snapshot("");
    assert_release_stop(&snapshot);
    assert!(!calls.contains("pr list"), "{calls}");
    assert!(!calls.contains("rules/branches"), "{calls}");
}

/// The standing reviewer does not review release bases (fleet-handbook
/// #140, parked), so rules that require a review context, or rules that
/// cannot be read, still give the stop, never a reviewer wait.
#[cfg(unix)]
#[test]
fn a_release_base_stops_whatever_its_rules_say() {
    for rules in [
        release_rules(r#"{"context":"review-verdict"}"#),
        release_rules(r#"{"context":"release-path-review"}"#),
        r#"  *"rules/branches/release%2Fv1.0.10"*) echo 'HTTP 502: Bad Gateway' >&2; exit 1 ;;
"#
        .to_owned(),
    ] {
        assert_release_stop(&release_snapshot(&rules).0);
    }
}

/// A base no pattern names is a release base when a ruleset that names it
/// protects it; a repo-wide (`~ALL`) ruleset does not make an orphan stack a
/// release base, and an unreadable ruleset is an error, never the retarget
/// advice.
#[cfg(unix)]
#[test]
fn a_ruleset_that_names_the_base_makes_it_a_release_base_but_a_repo_wide_one_does_not() {
    let cases = |include: &str| {
        format!(
            r#"  *"pr list --repo owner/repo --head stable"*) printf '%s' '[]' ;;
  *"rules/branches/stable"*) printf '%s' '[[{{"type":"pull_request","ruleset_id":9}}]]' ;;
  *"rulesets/9"*) printf '%s' '{{"id":9,"conditions":{{"ref_name":{{"include":[{include}],"exclude":[]}}}}}}' ;;
"#
        )
    };
    let read = |include: &str| {
        let temp = tempfile::tempdir().expect("temp");
        let log = temp.path().join("calls");
        let body = script(
            &log,
            &pr_row("OPEN", "stable", "CLEAN", 3, &green_rollup()),
            "",
            &cases(include),
        );
        read_snapshot(&temp, &body).0
    };
    let named = read(r#""refs/heads/stable""#);
    assert_eq!(named["blocked_on"], "release_base:stable", "{named:#}");
    assert_eq!(named["next_action"]["stop"], true);
    let repo_wide = read(r#""~ALL""#);
    assert_eq!(
        repo_wide["blocked_on"], "stacked_on:stable",
        "{repo_wide:#}"
    );
    assert_eq!(repo_wide["next_action"]["actor"], "author");

    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let unreadable = r#"  *"pr list --repo owner/repo --head stable"*) printf '%s' '[]' ;;
  *"rules/branches/stable"*) echo 'HTTP 502: Bad Gateway' >&2; exit 1 ;;
"#;
    let body = script(
        &log,
        &pr_row("OPEN", "stable", "CLEAN", 3, &green_rollup()),
        "",
        unreadable,
    );
    let actions = fake_gh(&temp, &body);
    let state_dir = temp.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    let error = pr_next_action_snapshot(
        &actions,
        &state_dir,
        &temp.path().join("global"),
        "owner/repo",
        42,
    )
    .expect_err("an unreadable ruleset fails closed");
    assert!(
        error.contains("could not classify base `stable`"),
        "{error}"
    );
}

#[cfg(unix)]
#[test]
fn an_empty_diff_is_the_authors_move_whatever_the_checks_say() {
    let temp = tempfile::tempdir().expect("temp");
    let log = temp.path().join("calls");
    let body = script(
        &log,
        &pr_row("OPEN", "main", "CLEAN", 0, &green_rollup()),
        "",
        &format!(
            r#"  *"api repos/owner/repo/pulls/42") printf '%s' '{{"head":{{"sha":"{HEAD}"}},"base":{{"ref":"main"}},"changed_files":0,"commits":2}}' ;;
"#
        ),
    );
    let (snapshot, calls) = read_snapshot(&temp, &body);
    assert_eq!(snapshot["blocked_on"], "empty_diff", "{snapshot:#}");
    assert_eq!(snapshot["actionable"], true);
    assert_eq!(snapshot["next_action"]["actor"], "author");
    assert!(
        snapshot["next_action"]["action"]
            .as_str()
            .is_some_and(|action| action.contains("0 changed files")),
        "{snapshot:#}"
    );
    assert!(calls.contains("api repos/owner/repo/pulls/42"), "{calls}");
}

#[cfg(unix)]
#[test]
fn a_missing_pull_request_is_an_error_the_wait_reports_as_absent() {
    let temp = tempfile::tempdir().expect("temp");
    let actions = fake_gh(
        &temp,
        r"echo 'GraphQL: Could not resolve to a PullRequest with the number of 42. (repository.pullRequest)' >&2; exit 1",
    );
    let error = pr_next_action_snapshot(
        &actions,
        temp.path(),
        &temp.path().join("global"),
        "owner/repo",
        42,
    )
    .expect_err("absent PR");
    assert!(error.starts_with("pull request failed"), "{error}");
    let fetched = crate::app::wait_cmd::fetch_pr_actionable_snapshot(
        &actions,
        temp.path(),
        &temp.path().join("global"),
        "owner/repo",
        42,
    )
    .expect("absent is Ok(None)");
    assert!(fetched.is_none());
}
