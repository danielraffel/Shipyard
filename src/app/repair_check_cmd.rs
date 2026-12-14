//! `shipyard repair-check`: check findings from the latest bot issue comment.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use serde_json::Value;

use super::CliFailure;
use crate::cloud::GitHubActions;
use crate::config::LoadedConfig;
use crate::identity::RuntimeMode;
use crate::repair_check::{self, ChangedFile, FindingResult, Status};

const READ_TIMEOUT: Duration = Duration::from_mins(1);

pub(super) struct RepairCheckArgs {
    pub(super) pr: u64,
    pub(super) repo: Option<String>,
    pub(super) expect_hold_comment: Option<u64>,
    pub(super) answers: Vec<String>,
    pub(super) comment_body: bool,
}

pub(super) fn repair_check_command<W: Write>(
    args: &RepairCheckArgs,
    mode: RuntimeMode,
    cwd: &Path,
    json_output: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let config = LoadedConfig::load_from_cwd(mode, cwd)
        .map_err(|error| CliFailure::new(2, format!("config error: {error}")))?;
    let repo = args
        .repo
        .as_deref()
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| crate::landability::gate::resolve_repo(&config, cwd))
        .ok_or_else(|| CliFailure::new(2, "No repo detected. Pass --repo OWNER/REPO."))?;
    let actions = GitHubActions::from_loaded_config(cwd, &config).with_repo_override(&repo);
    let run_gh = |args: &[String]| {
        actions
            .run_gh_with_timeout(args, READ_TIMEOUT)
            .map_err(|error| error.to_string())
    };
    let read = |path: String| -> Result<Value, CliFailure> {
        let text = run_gh(&["api".to_owned(), path.clone()]).map_err(|error| {
            CliFailure::new(2, format!("repair-check read failed for {path}: {error}"))
        })?;
        serde_json::from_str(&text).map_err(|error| {
            CliFailure::new(2, format!("repair-check JSON failed for {path}: {error}"))
        })
    };
    repair_check_with(&read, &run_gh, &repo, args, json_output, stdout)
}

fn repair_check_with<W: Write>(
    read: &impl Fn(String) -> Result<Value, CliFailure>,
    run_gh: crate::head_approval::RunGh<'_>,
    repo: &str,
    args: &RepairCheckArgs,
    json_output: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let pull = read(format!("repos/{repo}/pulls/{}", args.pr))?;
    if pull.get("number").and_then(Value::as_u64) != Some(args.pr) {
        return Err(CliFailure::new(
            2,
            "PR response does not name the requested PR",
        ));
    }
    let current_head = pull_head(&pull, args.pr)?;
    let comments = read_comments(read, repo, args.pr)?;
    let hold = latest_hold(&comments);
    let latest = latest_verdict(&comments);
    if let Some(id) = latest
        .and_then(unreadable_verdict_id)
        .or_else(|| hold.and_then(|(_, _, comment)| unreadable_verdict_id(comment)))
    {
        return Err(CliFailure::new(
            2,
            format!(
                "a bot verdict (comment {id}) was edited after it was posted, so its \
                 text is not the reviewer's; refusing to judge the HOLD from it"
            ),
        ));
    }
    if let Some(expected) = args.expect_hold_comment
        && hold.and_then(|(_, _, comment)| comment.get("id").and_then(Value::as_u64))
            != Some(expected)
    {
        return Err(CliFailure::new(
            2,
            format!(
                "expected issue comment {expected} as the HOLD to check. Verify the linked HOLD manually"
            ),
        ));
    }
    let Some((hold_head, hold_body, comment)) = hold else {
        if let Some(verdict) = latest {
            verify_edit_history(run_gh, verdict)?;
        }
        return render_no_hold(json_output, stdout);
    };
    let comment_id = comment
        .get("id")
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
        .ok_or_else(|| CliFailure::new(2, "HOLD issue comment has no readable ID"))?;
    if !crate::object_id::is_full_object_id(hold_head) {
        return Err(CliFailure::new(2, "HOLD head must be a full Git object ID"));
    }
    verify_edit_history(run_gh, comment)?;
    if let Some(verdict) = latest.filter(|verdict| !std::ptr::eq(*verdict, comment)) {
        verify_edit_history(run_gh, verdict)?;
    }
    let compare = read(format!("repos/{repo}/compare/{hold_head}...{current_head}"))?;
    verify_compare_heads(&compare, hold_head, current_head)?;
    // The PR can advance while GitHub serves the compare response. Re-read the
    // live head so coverage is never reported for a stale request.
    let refreshed_pull = read(format!("repos/{repo}/pulls/{}", args.pr))?;
    let refreshed_head = pull_head(&refreshed_pull, args.pr)?;
    if refreshed_head != current_head {
        return Err(CliFailure::new(
            2,
            "compare evidence incomplete: PR head moved while the compare was in flight",
        ));
    }
    let changed = compare_files(&compare)?;
    let answers = parse_answers(&args.answers)?;
    let results = check_hold(hold_body, &changed, &answers)?;
    let checked = CheckedComment {
        id: comment_id,
        hold_head,
        current_head,
    };
    render(&results, &checked, json_output, args.comment_body, stdout)
}

fn pull_head(pull: &Value, pr: u64) -> Result<&str, CliFailure> {
    if pull.get("number").and_then(Value::as_u64) != Some(pr) {
        return Err(CliFailure::new(
            2,
            "PR response does not name the requested PR",
        ));
    }
    pull.pointer("/head/sha")
        .and_then(Value::as_str)
        .filter(|head| crate::object_id::is_full_object_id(head))
        .ok_or_else(|| CliFailure::new(2, "PR head must be a full Git object ID"))
}

/// Parse a HOLD body and evaluate it; a HOLD with no parseable findings is an
/// error so an unreadable HOLD can never read as repaired.
fn check_hold(
    hold_body: &str,
    changed: &[ChangedFile],
    answers: &BTreeMap<String, String>,
) -> Result<Vec<FindingResult>, CliFailure> {
    let findings = repair_check::parse_findings(hold_body);
    if findings.is_empty() {
        return Err(CliFailure::new(
            2,
            "latest HOLD has no parseable findings; refusing to report it as repaired",
        ));
    }
    Ok(repair_check::evaluate(&findings, changed, answers))
}

fn read_comments(
    read: &impl Fn(String) -> Result<Value, CliFailure>,
    repo: &str,
    pr: u64,
) -> Result<Vec<Value>, CliFailure> {
    let mut all = Vec::new();
    for page in 1..=100 {
        let value = read(format!(
            "repos/{repo}/issues/{pr}/comments?per_page=100&page={page}"
        ))?;
        let items = value
            .as_array()
            .ok_or_else(|| CliFailure::new(2, "HOLD comments response was not an array"))?;
        all.extend(items.iter().cloned());
        if items.len() < 100 {
            return Ok(all);
        }
    }
    Err(CliFailure::new(
        2,
        "HOLD comments exceeded the 10000-comment safety bound",
    ))
}

/// Select a verdict candidate before parsing the trailer. An undated
/// candidate prevents choosing a trustworthy newest verdict.
fn latest_verdict(comments: &[Value]) -> Option<&Value> {
    let verdicts: Vec<&Value> = comments
        .iter()
        .filter(|comment| {
            comment.pointer("/user/login").and_then(Value::as_str)
                == Some(repair_check::VERDICT_BOT)
                && comment
                    .get("body")
                    .and_then(Value::as_str)
                    .and_then(|body| body.lines().rev().find(|line| !line.trim().is_empty()))
                    .is_some_and(|last| last.trim().starts_with("verdict: "))
        })
        .collect();
    if let Some(unreadable) = verdicts
        .iter()
        .find(|c| verdict_time(c, "created_at").is_none())
    {
        return Some(unreadable);
    }
    // The same choice `latest_hold` makes: the newest by `created_at`.
    verdicts.into_iter().max_by(|a, b| {
        let at = |c: &Value| {
            c.get("created_at")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        at(a).cmp(&at(b))
    })
}

fn verdict_time(comment: &Value, key: &str) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    comment
        .get(key)
        .and_then(Value::as_str)
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
}

fn unreadable_verdict_id(comment: &Value) -> Option<u64> {
    let created = verdict_time(comment, "created_at");
    let updated = verdict_time(comment, "updated_at");
    (created.is_none() || updated != created).then(|| {
        comment
            .get("id")
            .and_then(Value::as_u64)
            .unwrap_or_default()
    })
}

/// The newest bot verdict decides: a HOLD followed by an APPROVE (or any later
/// verdict) is not open. The verdict is read from the comment's last non-blank
/// line, the trailer the runner appends, so a verdict-shaped line quoted inside
/// the summary or a finding is ignored.
fn latest_hold(comments: &[Value]) -> Option<(&str, &str, &Value)> {
    let (_, verdict, head, body, comment) = comments
        .iter()
        .filter_map(|comment| {
            if comment.pointer("/user/login").and_then(Value::as_str)
                != Some(repair_check::VERDICT_BOT)
            {
                return None;
            }
            let body = comment.get("body").and_then(Value::as_str)?;
            let (verdict, head) = repair_check::verdict_trailer(body)?;
            let created = comment
                .get("created_at")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Some((created, verdict, head, body, comment))
        })
        .max_by_key(|record| record.0)?;
    (verdict == "HOLD").then_some((head, body, comment))
}

fn verify_edit_history(
    run_gh: crate::head_approval::RunGh<'_>,
    record: &Value,
) -> Result<(), CliFailure> {
    match crate::head_approval::comment_was_edited(run_gh, record) {
        Ok(false) => Ok(()),
        Ok(true) => Err(CliFailure::new(
            2,
            format!(
                "bot verdict (comment {}) was edited after it was posted",
                record["id"]
            ),
        )),
        Err(error) => Err(CliFailure::new(2, error)),
    }
}

fn verify_compare_heads(
    value: &Value,
    hold_head: &str,
    current_head: &str,
) -> Result<(), CliFailure> {
    let sha = |path| value.pointer(path).and_then(Value::as_str);
    let commits = value.get("commits").and_then(Value::as_array);
    let same = hold_head == current_head;
    // GitHub's three-dot patches start at the merge base. Finding line
    // numbers refer to the held commit.
    if sha("/base_commit/sha") != Some(hold_head)
        || sha("/merge_base_commit/sha") != Some(hold_head)
    {
        return Err(CliFailure::new(
            2,
            "compare response does not start at the requested HOLD head",
        ));
    }
    let status = sha("/status");
    let ahead_by = value.get("ahead_by").and_then(Value::as_u64);
    let tip_verified = if same {
        status == Some("identical")
            && ahead_by == Some(0)
            && commits.is_some_and(Vec::is_empty)
            && value
                .get("files")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
    } else {
        status == Some("ahead")
            && commits.is_some_and(|commits| {
                ahead_by == Some(commits.len() as u64)
                    && commits
                        .last()
                        .and_then(|commit| commit.get("sha"))
                        .and_then(Value::as_str)
                        == Some(current_head)
            })
    };
    if !tip_verified {
        return Err(CliFailure::new(
            2,
            "compare response does not establish the requested current head",
        ));
    }
    Ok(())
}

fn compare_files(value: &Value) -> Result<Vec<ChangedFile>, CliFailure> {
    let files = value
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| CliFailure::new(2, "compare response has no readable files array"))?;
    // The compare endpoint lists at most 300 files; a full page may be cut off.
    if files.len() >= 300 {
        return Err(CliFailure::new(
            2,
            "compare evidence incomplete: response may be truncated at 300 files",
        ));
    }
    files
        .iter()
        .map(|file| {
            let name = file
                .get("filename")
                .and_then(Value::as_str)
                .ok_or_else(|| CliFailure::new(2, "compare file has no filename"))?;
            // GitHub omits `patch` for binary, oversized or truncated diffs. A
            // file with no patch cannot show which lines changed, so coverage
            // from it would be a guess; renames and mode changes report
            // `changes: 0` and have no hunks to cite.
            let patch = match file.get("patch").and_then(Value::as_str) {
                Some(patch) => patch,
                None if file.get("changes").and_then(Value::as_u64) == Some(0) => "",
                None => {
                    return Err(CliFailure::new(
                        2,
                        format!(
                            "compare evidence incomplete: compare file {name} has no patch; its changed lines are unreadable"
                        ),
                    ));
                }
            };
            let hunks = repair_check::parse_hunks(patch).ok_or_else(|| {
                CliFailure::new(
                    2,
                    format!("compare evidence incomplete: compare file {name} has an incomplete or malformed patch"),
                )
            })?;
            // A response cut between hunks (or an empty patch) still parses, so
            // the added and removed lines must match GitHub's per-file totals.
            let counted = |prefix: char| {
                patch
                    .lines()
                    .filter(|line| line.starts_with(prefix))
                    .count() as u64
            };
            if !(patch.is_empty() && file.get("changes").and_then(Value::as_u64) == Some(0)) {
                for (key, prefix) in [("additions", '+'), ("deletions", '-')] {
                    if file.get(key).and_then(Value::as_u64) != Some(counted(prefix)) {
                        return Err(CliFailure::new(
                            2,
                            format!("compare evidence incomplete: compare file {name} patch does not match its reported {key}"),
                        ));
                    }
                }
            }
            Ok(ChangedFile {
                name: name.to_owned(),
                hunks,
            })
        })
        .collect()
}

fn parse_answers(values: &[String]) -> Result<BTreeMap<String, String>, CliFailure> {
    values
        .iter()
        .map(|value| {
            value
                .split_once('=')
                .map(|(id, reason)| (id.to_owned(), reason.to_owned()))
                .ok_or_else(|| {
                    CliFailure::new(2, format!("--answer must be ID=REASON, got {value:?}"))
                })
                .and_then(|(id, reason)| {
                    if id.is_empty() || reason.trim().is_empty() {
                        Err(CliFailure::new(
                            2,
                            "--answer requires a nonempty id and reason",
                        ))
                    } else {
                        Ok((id, reason))
                    }
                })
        })
        .collect()
}

const ISSUE_COMMENT_SCOPE: &str = "issue_comment";

fn render_no_hold<W: Write>(json_output: bool, stdout: &mut W) -> Result<ExitCode, CliFailure> {
    if json_output {
        serde_json::to_writer(
            &mut *stdout,
            &serde_json::json!({"scope": ISSUE_COMMENT_SCOPE, "findings": [], "message": "no open bot issue-comment HOLD"}),
        )
        .map_err(|e| CliFailure::new(2, e.to_string()))?;
        writeln!(stdout).ok();
    } else {
        writeln!(stdout, "no open bot issue-comment HOLD")
            .map_err(|e| CliFailure::new(2, e.to_string()))?;
    }
    Ok(ExitCode::SUCCESS)
}

struct CheckedComment<'a> {
    id: u64,
    hold_head: &'a str,
    current_head: &'a str,
}

fn render<W: Write>(
    results: &[FindingResult],
    checked: &CheckedComment<'_>,
    json_output: bool,
    comment_body: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let open = results
        .iter()
        .any(|result| result.blocking && result.status == Status::Open);
    if json_output {
        serde_json::to_writer(
            &mut *stdout,
            &serde_json::json!({
                "scope": ISSUE_COMMENT_SCOPE,
                "hold_comment_id": checked.id,
                "hold_head": checked.hold_head,
                "current_head": checked.current_head,
                "findings": results,
                "open": open,
            }),
        )
        .map_err(|e| CliFailure::new(2, e.to_string()))?;
        writeln!(stdout).ok();
    } else {
        if comment_body {
            writeln!(stdout, "repaired:").ok();
        }
        writeln!(
            stdout,
            "Checked issue comment {} against {}...{}. Check formal reviews separately.",
            checked.id, checked.hold_head, checked.current_head
        )
        .map_err(|e| CliFailure::new(2, e.to_string()))?;
        writeln!(stdout, "| id | file:line | status | evidence |").ok();
        writeln!(stdout, "| --- | --- | --- | --- |").ok();
        for result in results {
            writeln!(
                stdout,
                "| {} | {}{} | {} | {} |",
                result.id,
                result.file,
                result.line.map_or(String::new(), |line| format!(":{line}")),
                status_label(&result.status),
                result.evidence
            )
            .map_err(|e| CliFailure::new(2, e.to_string()))?;
        }
    }
    Ok(if open {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

fn status_label(status: &Status) -> &'static str {
    match status {
        Status::Addressed => "ADDRESSED",
        Status::Answered => "ANSWERED",
        Status::Open => "OPEN",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited_latest_verdict(comments: &[Value]) -> Option<u64> {
        latest_verdict(comments).and_then(unreadable_verdict_id)
    }

    const UNCHANGED_VERDICT: crate::head_approval::RunGh<'_> =
        &|_| Ok(r#"{"data":{"node":{"lastEditedAt":null}}}"#.to_owned());

    fn compare_fixture(old: &str, head: &str) -> Value {
        serde_json::json!({"status": "ahead", "ahead_by": 1,
            "base_commit": {"sha": old}, "merge_base_commit": {"sha": old},
            "commits": [{"sha": head}],
            "files": [{"filename": "a.rs",
                "additions": 1, "deletions": 1,
                "patch": "@@ -1,4 +1,4 @@\n one\n two\n-old\n+fixed\n four"}]})
    }

    /// Any token with `pull-requests: write` can edit a comment and keep its
    /// author (merge-queue-rehearsal#47), so an edited newest verdict is not
    /// judged: an APPROVE edited over a HOLD would read as no HOLD.
    #[test]
    fn an_edited_newest_verdict_is_refused() {
        let hold = serde_json::json!({"id": 1, "user":{"login":"shipyard-local[bot]"},
            "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z",
            "body":"Findings:\n- [blocking] a.rs 3 r p\nverdict: HOLD head:old"});
        assert_eq!(edited_latest_verdict(std::slice::from_ref(&hold)), None);
        let mut forged = hold.clone();
        forged["body"] = serde_json::json!("ok\nverdict: APPROVE head:old");
        forged["updated_at"] = serde_json::json!("2026-01-01T00:05:00Z");
        assert_eq!(
            latest_hold(std::slice::from_ref(&forged)),
            None,
            "it reads as no HOLD"
        );
        assert_eq!(edited_latest_verdict(&[forged.clone()]), Some(1));
        // The newest verdict decides: an older edited one does not refuse a
        // newer unedited one, and a newer edited one refuses an older one.
        let mut newer = hold.clone();
        newer["id"] = serde_json::json!(2);
        newer["created_at"] = serde_json::json!("2026-01-02T00:00:00Z");
        newer["updated_at"] = serde_json::json!("2026-01-02T00:00:00Z");
        assert_eq!(
            edited_latest_verdict(&[forged.clone(), newer.clone()]),
            None
        );
        let mut newer_edited = newer;
        newer_edited["updated_at"] = serde_json::json!("2026-01-02T00:05:00Z");
        assert_eq!(edited_latest_verdict(&[hold, newer_edited]), Some(2));
    }

    /// Edit metadata that cannot prove the newest verdict is unedited refuses
    /// it: a forged APPROVE whose `updated_at` is missing, null, not a string or
    /// not a time must not read as a closed HOLD.
    #[test]
    fn incomplete_edit_metadata_refuses_the_newest_verdict() {
        let forged = serde_json::json!({"id": 7, "user":{"login":"shipyard-local[bot]"},
            "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z",
            "body":"ok\nverdict: APPROVE head:old"});
        assert_eq!(
            edited_latest_verdict(std::slice::from_ref(&forged)),
            None,
            "control"
        );
        for updated in [
            serde_json::Value::Null,
            serde_json::json!(5),
            serde_json::json!("not a time"),
            serde_json::json!(""),
        ] {
            let mut bad = forged.clone();
            bad["updated_at"] = updated.clone();
            assert_eq!(edited_latest_verdict(&[bad]), Some(7), "{updated}");
        }
        let mut missing = forged.clone();
        missing
            .as_object_mut()
            .expect("object")
            .remove("updated_at");
        assert_eq!(edited_latest_verdict(&[missing]), Some(7), "missing");
        // An unreadable created_at on any bot verdict refuses: the newest
        // verdict cannot be chosen past it.
        let mut undated = forged.clone();
        undated["id"] = serde_json::json!(8);
        undated["created_at"] = serde_json::Value::Null;
        assert_eq!(edited_latest_verdict(&[forged, undated]), Some(8));
    }

    #[test]
    fn latest_hold_uses_the_newest_trusted_bot_comment() {
        let comments = vec![
            serde_json::json!({"user":{"login":"shipyard-local[bot]"},"created_at":"2026-01-01T00:00:00Z","body":"verdict: HOLD head:old"}),
            serde_json::json!({"user":{"login":"someone"},"created_at":"2026-01-03T00:00:00Z","body":"verdict: HOLD head:forged"}),
            serde_json::json!({"user":{"login":"shipyard-local[bot]"},"created_at":"2026-01-02T00:00:00Z","body":"verdict: HOLD head:new"}),
        ];
        assert_eq!(latest_hold(&comments).map(|(head, _, _)| head), Some("new"));
    }

    #[test]
    fn a_later_approve_closes_the_hold() {
        let comments = vec![
            serde_json::json!({"user":{"login":"shipyard-local[bot]"},"created_at":"2026-01-01T00:00:00Z","body":"Findings:\n- [blocking] a.rs 3 r p\nverdict: HOLD head:old"}),
            serde_json::json!({"user":{"login":"shipyard-local[bot]"},"created_at":"2026-01-02T00:00:00Z","body":"ok\nverdict: APPROVE head:new"}),
        ];
        assert_eq!(latest_hold(&comments), None);
    }

    #[test]
    fn a_quoted_verdict_line_is_not_the_verdict() {
        let comments = vec![
            serde_json::json!({"user":{"login":"shipyard-local[bot]"},"created_at":"2026-01-01T00:00:00Z","body":"summary quotes verdict: HOLD head:fake\nverdict: HOLD head:fake2\nmore text after"}),
        ];
        assert_eq!(latest_hold(&comments), None);
    }

    #[test]
    fn expected_hold_comment_refuses_missing_and_different_records() {
        use serde_json::json;

        let old = "a".repeat(40);
        let head = "b".repeat(40);
        let mut args = RepairCheckArgs {
            pr: 7,
            repo: None,
            expect_hold_comment: Some(42),
            answers: Vec::new(),
            comment_body: false,
        };
        let hold = json!({"id": 42, "node_id": "IC_42", "user": {"login": repair_check::VERDICT_BOT},
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
            "body": format!("FINDINGS:\n- f1 | a.rs:3 | fix the check\nverdict: HOLD head:{old}")});
        let mut other = hold.clone();
        other["id"] = json!(43);
        let read_with = |comments: Value| {
            let old = &old;
            let head = &head;
            move |path: String| match path.as_str() {
                "repos/owner/repo/pulls/7" => Ok(json!({"number": 7, "head": {"sha": head}})),
                "repos/owner/repo/issues/7/comments?per_page=100&page=1" => Ok(comments.clone()),
                _ if path == format!("repos/owner/repo/compare/{old}...{head}") => {
                    Ok(compare_fixture(old, head))
                }
                _ => panic!("unexpected read: {path}"),
            }
        };
        assert_eq!(
            repair_check_with(
                &read_with(json!([hold.clone()])),
                UNCHANGED_VERDICT,
                "owner/repo",
                &args,
                true,
                &mut Vec::new()
            )
            .unwrap(),
            ExitCode::SUCCESS
        );
        for comments in [json!([]), json!([other])] {
            let error = repair_check_with(
                &read_with(comments),
                UNCHANGED_VERDICT,
                "owner/repo",
                &args,
                true,
                &mut Vec::new(),
            )
            .unwrap_err();
            assert_eq!(error.code, 2);
            assert!(error.message().contains("issue comment 42"));
        }
        let mut edited = hold.clone();
        edited["updated_at"] = json!("2026-11-11T09:01:00Z");
        let malformed = json!({
            "id": 44, "user": {"login": repair_check::VERDICT_BOT},
            "created_at": "2026-11-11T09:02:00Z", "updated_at": "2026-11-11T09:02:00Z",
            "body": "verdict: malformed",
        });
        let error = repair_check_with(
            &read_with(json!([edited, malformed])),
            UNCHANGED_VERDICT,
            "owner/repo",
            &args,
            true,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(error.message().contains("comment 42") && error.message().contains("edited"));
        args.expect_hold_comment = None;
        assert_eq!(
            repair_check_with(
                &read_with(json!([])),
                UNCHANGED_VERDICT,
                "owner/repo",
                &args,
                true,
                &mut Vec::new()
            )
            .unwrap(),
            ExitCode::SUCCESS
        );
    }

    #[test]
    fn expected_comment_check_covers_only_the_cited_issue_comment() {
        use clap::CommandFactory;
        use serde_json::json;

        let old = "a".repeat(64);
        let head = "b".repeat(64);
        let comment = json!({"id": 42, "node_id": "IC_42", "user": {"login": repair_check::VERDICT_BOT},
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
            "body": format!("FINDINGS:\n- f1 | a.rs:3 | fix the check\nverdict: HOLD head:{old}")});
        let review = json!({"id": 43, "login": "reviewer", "type": "User",
            "association": "MEMBER", "state": "CHANGES_REQUESTED", "commit_id": head,
            "at": "2026-01-02T00:00:00Z", "body": "A newer finding on the pushed head"});
        let policy = crate::head_approval::tests::by_default("danielraffel/Shipyard");
        let audit = crate::head_approval::verdict_audit_events(
            &head,
            &[review],
            &[],
            &policy,
            Some("author"),
        );
        assert!(
            audit
                .iter()
                .any(|event| event.starts_with("head_held:") && event.contains("review 43")),
            "{audit:?}"
        );

        let read = |path: String| match path.as_str() {
            "repos/owner/repo/pulls/7" => Ok(json!({"number": 7, "head": {"sha": head}})),
            "repos/owner/repo/issues/7/comments?per_page=100&page=1" => Ok(json!([comment])),
            _ if path == format!("repos/owner/repo/compare/{old}...{head}") => {
                Ok(compare_fixture(&old, &head))
            }
            _ => panic!("unexpected read: {path}"),
        };
        let args = RepairCheckArgs {
            pr: 7,
            repo: None,
            expect_hold_comment: Some(42),
            answers: Vec::new(),
            comment_body: false,
        };
        let mut output = Vec::new();
        assert_eq!(
            repair_check_with(
                &read,
                UNCHANGED_VERDICT,
                "owner/repo",
                &args,
                true,
                &mut output
            )
            .unwrap(),
            ExitCode::SUCCESS
        );
        let result: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(result["scope"], "issue_comment");
        assert_eq!(result["hold_comment_id"], 42);
        assert_eq!(result["hold_head"], old);
        assert_eq!(result["current_head"], head);
        assert_eq!(result["open"], false);

        let mut output = Vec::new();
        repair_check_with(
            &read,
            UNCHANGED_VERDICT,
            "owner/repo",
            &args,
            false,
            &mut output,
        )
        .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains(&format!("Checked issue comment 42 against {old}...{head}.")));
        assert!(text.contains("Check formal reviews separately."));
        let help = std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(|| {
                super::super::cli::Cli::command()
                    .find_subcommand("repair-check")
                    .unwrap()
                    .get_arguments()
                    .find(|arg| arg.get_long() == Some("expect-hold-comment"))
                    .and_then(clap::Arg::get_help)
                    .unwrap()
                    .to_string()
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(
            help.contains("Formal reviews are outside this check"),
            "{help}"
        );
    }

    #[test]
    fn compare_requires_the_exact_pr_number_and_two_full_object_ids() {
        use serde_json::json;

        let args = RepairCheckArgs {
            pr: 7,
            repo: None,
            expect_hold_comment: Some(42),
            answers: Vec::new(),
            comment_body: false,
        };
        let old = "a".repeat(64);
        let head = "b".repeat(64);
        for (pr, hold_head, current_head, wanted) in [
            (json!(8), old.as_str(), head.as_str(), "requested PR"),
            (Value::Null, old.as_str(), head.as_str(), "requested PR"),
            (
                json!(7),
                old.as_str(),
                "main",
                "PR head must be a full Git object ID",
            ),
            (
                json!(7),
                old.as_str(),
                &head[..12],
                "PR head must be a full Git object ID",
            ),
            (
                json!(7),
                &old[..12],
                head.as_str(),
                "HOLD head must be a full Git object ID",
            ),
            (
                json!(7),
                "main",
                head.as_str(),
                "HOLD head must be a full Git object ID",
            ),
        ] {
            let read = |path: String| match path.as_str() {
                "repos/owner/repo/pulls/7" => {
                    Ok(json!({"number": pr, "head": {"sha": current_head}}))
                }
                "repos/owner/repo/issues/7/comments?per_page=100&page=1" => Ok(json!([{
                    "id": 42, "user": {"login": repair_check::VERDICT_BOT},
                    "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                    "body": format!("FINDINGS:\n- f1 | a.rs:3 | fix the check\nverdict: HOLD head:{hold_head}"),
                }])),
                _ => panic!("unexpected read: {path}"),
            };
            let error = repair_check_with(
                &read,
                UNCHANGED_VERDICT,
                "owner/repo",
                &args,
                true,
                &mut Vec::new(),
            )
            .unwrap_err();
            assert_eq!(error.code, 2);
            assert!(error.message().contains(wanted), "{}", error.message());
        }
    }

    #[test]
    fn repair_check_requires_graphql_proof_for_the_latest_bot_verdict() {
        use serde_json::json;

        let head = "a".repeat(40);
        for verdict in ["HOLD", "APPROVE"] {
            let comment = json!({"id": 42, "node_id": "IC_42", "user": {"login": repair_check::VERDICT_BOT},
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                "body": format!("FINDINGS:\n- f1 | a.rs:3 | fix the check\nverdict: {verdict} head:{head}")});
            let read = |path: String| match path.as_str() {
                "repos/owner/repo/pulls/7" => Ok(json!({"number": 7, "head": {"sha": head}})),
                "repos/owner/repo/issues/7/comments?per_page=100&page=1" => Ok(json!([comment])),
                path if path.contains("/compare/") => Ok(json!({
                    "status": "identical", "ahead_by": 0, "base_commit": {"sha": head},
                    "merge_base_commit": {"sha": head}, "commits": [], "files": []
                })),
                _ => panic!("unexpected read: {path}"),
            };
            let args = RepairCheckArgs {
                pr: 7,
                repo: None,
                expect_hold_comment: None,
                answers: Vec::new(),
                comment_body: false,
            };
            for (answer, expected) in [
                (json!({"data": {"node": {"lastEditedAt": null}}}), None),
                (
                    json!({"data": {"node": {"lastEditedAt": "2026-01-01T00:00:00Z"}}}),
                    Some("was edited"),
                ),
                (
                    json!({"data": {"node": {"lastEditedAt": null}}, "errors": [{"message": "partial"}]}),
                    Some("edit history unreadable"),
                ),
                (
                    json!({"data": {"node": null}}),
                    Some("edit history unreadable"),
                ),
            ] {
                let proof = |args: &[String]| {
                    assert!(args.iter().any(|arg| arg.contains("lastEditedAt")));
                    assert_eq!(args.last().unwrap(), "id=IC_42");
                    Ok(answer.to_string())
                };
                let mut output = Vec::new();
                let result =
                    repair_check_with(&read, &proof, "owner/repo", &args, true, &mut output);
                if let Some(expected) = expected {
                    let error = result.expect_err("unverified verdict must refuse the diagnostic");
                    assert_eq!(error.code, 2);
                    assert!(error.message().contains(expected), "{}", error.message());
                    assert!(output.is_empty());
                } else {
                    assert_eq!(
                        result.unwrap(),
                        if verdict == "HOLD" {
                            ExitCode::from(1)
                        } else {
                            ExitCode::SUCCESS
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn repair_check_refuses_compare_responses_that_do_not_establish_the_heads() {
        use serde_json::json;

        let old = "a".repeat(40);
        let head = "b".repeat(40);
        let other = "c".repeat(40);
        let exact = compare_fixture(&old, &head);
        let with = |pointer: &str, value: Value| {
            let mut response = exact.clone();
            *response.pointer_mut(pointer).unwrap() = value;
            response
        };
        for (compare, expected) in [
            (exact.clone(), None),
            (
                json!({"files": exact["files"]}),
                Some("requested HOLD head"),
            ),
            (
                with("/base_commit/sha", json!(other)),
                Some("requested HOLD head"),
            ),
            (
                with("/merge_base_commit/sha", json!(other)),
                Some("requested HOLD head"),
            ),
            (
                with("/commits/0/sha", json!(other)),
                Some("requested current head"),
            ),
            (
                with("/commits/0/sha", json!(&head[..12])),
                Some("requested current head"),
            ),
            (with("/commits", json!([])), Some("requested current head")),
            (with("/ahead_by", json!(2)), Some("requested current head")),
        ] {
            let read = |path: String| match path.as_str() {
                "repos/owner/repo/pulls/7" => Ok(json!({"number": 7, "head": {"sha": head}})),
                "repos/owner/repo/issues/7/comments?per_page=100&page=1" => Ok(json!([{
                    "id": 42, "node_id": "IC_42", "user": {"login": repair_check::VERDICT_BOT},
                    "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                    "body": format!("FINDINGS:\n- f1 | a.rs:3 | fix the check\nverdict: HOLD head:{old}"),
                }])),
                path if path == format!("repos/owner/repo/compare/{old}...{head}") => {
                    Ok(compare.clone())
                }
                _ => panic!("unexpected read: {path}"),
            };
            let args = RepairCheckArgs {
                pr: 7,
                repo: None,
                expect_hold_comment: Some(42),
                answers: Vec::new(),
                comment_body: false,
            };
            let mut output = Vec::new();
            let result = repair_check_with(
                &read,
                UNCHANGED_VERDICT,
                "owner/repo",
                &args,
                true,
                &mut output,
            );
            if let Some(expected) = expected {
                let error = result.expect_err("unbound compare must refuse the diagnostic");
                assert_eq!(error.code, 2);
                assert!(error.message().contains(expected), "{}", error.message());
                assert!(output.is_empty());
            } else {
                assert_eq!(result.unwrap(), ExitCode::SUCCESS);
            }
        }
    }

    #[test]
    fn repair_check_refuses_a_pr_head_that_moves_during_compare() {
        use serde_json::json;
        use std::cell::Cell;

        let old = "a".repeat(40);
        let head = "b".repeat(40);
        let moved = "c".repeat(40);
        let reads = Cell::new(0);
        let compare = compare_fixture(&old, &head);
        let read = |path: String| match path.as_str() {
            "repos/owner/repo/pulls/7" => {
                let call = reads.get();
                reads.set(call + 1);
                let sha = if call == 0 { &head } else { &moved };
                Ok(json!({"number": 7, "head": {"sha": sha}}))
            }
            "repos/owner/repo/issues/7/comments?per_page=100&page=1" => Ok(json!([{
                "id": 42, "node_id": "IC_42", "user": {"login": repair_check::VERDICT_BOT},
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                "body": format!("FINDINGS:\n- f1 | a.rs:3 | fix the check\nverdict: HOLD head:{old}"),
            }])),
            path if path == format!("repos/owner/repo/compare/{old}...{head}") => {
                Ok(compare.clone())
            }
            _ => panic!("unexpected read: {path}"),
        };
        let args = RepairCheckArgs {
            pr: 7,
            repo: None,
            expect_hold_comment: Some(42),
            answers: Vec::new(),
            comment_body: false,
        };
        let error = repair_check_with(
            &read,
            UNCHANGED_VERDICT,
            "owner/repo",
            &args,
            true,
            &mut Vec::new(),
        )
        .expect_err("a moved head must make compare evidence incomplete");
        assert_eq!(error.code, 2);
        assert!(
            error.message().contains("head moved"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn compare_requires_a_readable_issue_comment_id() {
        use serde_json::json;

        let args = RepairCheckArgs {
            pr: 7,
            repo: None,
            expect_hold_comment: None,
            answers: Vec::new(),
            comment_body: false,
        };
        let head = "a".repeat(40);
        let read = |path: String| match path.as_str() {
            "repos/owner/repo/pulls/7" => Ok(json!({"number": 7, "head": {"sha": head}})),
            "repos/owner/repo/issues/7/comments?per_page=100&page=1" => Ok(json!([{
                "user": {"login": repair_check::VERDICT_BOT},
                "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                "body": format!("FINDINGS:\n- f1 | a.rs:3 | fix the check\nverdict: HOLD head:{head}"),
            }])),
            _ => panic!("unexpected read: {path}"),
        };
        let error = repair_check_with(
            &read,
            UNCHANGED_VERDICT,
            "owner/repo",
            &args,
            true,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(error.message().contains("no readable ID"));
    }

    #[test]
    fn omitted_or_incomplete_patches_are_unreadable_not_coverage() {
        let files = |file: Value| serde_json::json!({"files": [file]});
        // Omitted patch with changes: unreadable.
        let omitted = files(serde_json::json!({"filename": "a.rs", "changes": 900}));
        assert_eq!(compare_files(&omitted).expect_err("omitted").code, 2);
        let missing_changes = files(serde_json::json!({"filename": "a.rs"}));
        assert_eq!(
            compare_files(&missing_changes)
                .expect_err("no changes")
                .code,
            2
        );
        // Header without its body: unreadable.
        let truncated = files(serde_json::json!({"filename": "a.rs", "changes": 3,
            "patch": "@@ -1,40 +1,40 @@\n one\n-two"}));
        assert_eq!(compare_files(&truncated).expect_err("truncated").code, 2);
        // A patch cut between hunks disagrees with the reported totals.
        let cut = files(serde_json::json!({"filename": "a.rs", "changes": 4,
            "additions": 2, "deletions": 2, "patch": "@@ -1,2 +1,2 @@\n-a\n+b"}));
        assert_eq!(compare_files(&cut).expect_err("cut").code, 2);
        let missing_totals = files(serde_json::json!({"filename": "a.rs", "changes": 2,
            "patch": "@@ -1,1 +1,1 @@\n-a\n+b"}));
        assert_eq!(
            compare_files(&missing_totals)
                .expect_err("missing totals")
                .code,
            2
        );
        let empty = files(serde_json::json!({"filename": "a.rs", "changes": 4,
            "additions": 2, "deletions": 2, "patch": ""}));
        assert_eq!(compare_files(&empty).expect_err("empty").code, 2);
        // A pure rename has no patch and no changed lines.
        let renamed = files(serde_json::json!({"filename": "b.rs", "changes": 0}));
        assert!(compare_files(&renamed).expect("rename")[0].hunks.is_empty());
        // A full page of files may be cut off.
        let page = serde_json::json!({"files": (0..300)
            .map(|i| serde_json::json!({"filename": format!("f{i}"), "changes": 0}))
            .collect::<Vec<_>>()});
        assert_eq!(compare_files(&page).expect_err("page").code, 2);
    }

    #[test]
    fn an_open_note_does_not_fail_repair_check() {
        let results = vec![FindingResult {
            id: "note".to_owned(),
            file: "a.rs".to_owned(),
            line: Some(1),
            status: Status::Open,
            evidence: "follow up".to_owned(),
            blocking: false,
        }];
        let exit = render(
            &results,
            &CheckedComment {
                id: 1,
                hold_head: "old",
                current_head: "new",
            },
            true,
            false,
            &mut Vec::new(),
        )
        .expect("render succeeds");
        assert_eq!(exit, ExitCode::SUCCESS);
    }

    #[test]
    fn malformed_compare_is_an_error() {
        assert_eq!(
            compare_files(&serde_json::json!({}))
                .expect_err("must fail")
                .code,
            2
        );
    }

    #[test]
    fn open_unparsed_finding_exits_nonzero() {
        let findings = repair_check::parse_findings("FINDINGS:\n- garbled bullet");
        let results = repair_check::evaluate(&findings, &[], &BTreeMap::new());
        let mut output = Vec::new();
        assert_eq!(
            render(
                &results,
                &CheckedComment {
                    id: 1,
                    hold_head: "old",
                    current_head: "new"
                },
                false,
                false,
                &mut output
            )
            .expect("render"),
            ExitCode::from(1)
        );
    }

    #[test]
    fn unparseable_hold_is_an_error_not_repaired() {
        let error = check_hold(
            "HOLD, prose only\nverdict: HOLD head:x",
            &[],
            &BTreeMap::new(),
        )
        .expect_err("must fail");
        assert_eq!(error.code, 2);
    }

    #[test]
    fn parseable_hold_is_evaluated() {
        let results =
            check_hold("FINDINGS:\n- garbled bullet", &[], &BTreeMap::new()).expect("parsed");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, Status::Open);
    }

    #[test]
    fn no_hold_is_success() {
        let mut output = Vec::new();
        assert_eq!(
            render_no_hold(false, &mut output).expect("render"),
            ExitCode::SUCCESS
        );
        assert!(String::from_utf8_lossy(&output).contains("no open bot issue-comment HOLD"));
    }
}
