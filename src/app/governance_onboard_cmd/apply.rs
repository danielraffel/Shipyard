use std::collections::BTreeMap;
use std::thread;
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::governance::GovernanceGh;
use crate::governance_audit::GithubReader;
use crate::governance_onboard::{
    ACTIONS_INTEGRATION_ID, ALLOWED_PATHS, OnboardError, OnboardRequest, REVIEW_VERDICT_CONTEXT,
    REVIEW_VERDICT_TRIGGER, SHIPYARD_REPO, read_all_pages, read_json, render_files,
    rendered_hashes, resolve_pin, validate_path_allowlist,
};
use crate::head_approval::{self, Approval, ApprovalPolicy, HeadGate, SignerSource};
use crate::merge_steward::RequiredCheck;
use crate::required_check_policy::{
    classic_required_checks, encode_path_segment, evaluated_required_checks,
    normalize_required_checks,
};

const LABEL: &str = "fleet:onboarding";
const TITLE: &str = "Install Shipyard review workflows";
const COMMIT: &str =
    "mutation($input:CreateCommitOnBranchInput!){createCommitOnBranch(input:$input){commit{oid}}}";
const MERGE: &str = "mutation($id:ID!,$head:GitObjectID!){mergePullRequest(input:{pullRequestId:$id,expectedHeadOid:$head,mergeMethod:MERGE}){pullRequest{number merged mergeCommit{oid}}}}";
type Result<T> = std::result::Result<T, OnboardError>;
type Files = BTreeMap<String, String>;

fn refuse(message: &str) -> OnboardError {
    OnboardError::Refused(message.to_owned())
}

fn text<'a>(record: &'a Value, key: &str) -> Result<&'a str> {
    record
        .pointer(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| OnboardError::Unreadable(format!("missing {key} in GitHub response")))
}

fn oid<'a>(record: &'a Value, key: &str) -> Result<&'a str> {
    let value = text(record, key)?;
    if head_approval::is_api_sha(value) {
        Ok(value)
    } else {
        Err(OnboardError::Unreadable(format!(
            "invalid GitHub ID at {key}"
        )))
    }
}

fn write(gh: &GovernanceGh, path: &str, body: &Value) -> Result<Value> {
    gh.onboard_write(path, body)
        .map_err(OnboardError::Unreadable)
}

fn optional(gh: &GovernanceGh, path: &str) -> Result<Option<Value>> {
    gh.get_json(path).map_err(OnboardError::Unreadable)
}

fn raw(gh: &GovernanceGh, path: &str) -> Result<Option<String>> {
    gh.get_raw(path).map_err(OnboardError::Unreadable)
}

struct Render {
    files: Files,
    body: String,
}

fn render(
    gh: &GovernanceGh,
    request: &OnboardRequest,
    base: &str,
    deadline: Instant,
) -> Result<Render> {
    let release = gh.clone().for_onboarding(SHIPYARD_REPO, deadline);
    let pin = resolve_pin(&release, &request.shipyard_version)?;
    let (review, config) = render_files(gh, request, base, &pin)?;
    let hashes = rendered_hashes(&review, REVIEW_VERDICT_TRIGGER, &config.text);
    let files = ALLOWED_PATHS
        .iter()
        .copied()
        .zip([review, REVIEW_VERDICT_TRIGGER.to_owned(), config.text])
        .map(|(path, content)| (path.to_owned(), content))
        .collect();
    let body = format!(
        "Rendered by shipyard governance onboard (Shipyard v{} at {}).\n\n         Shipyard merges this PR after exact-head approval.\n\n`{}`",
        pin.version,
        pin.commit,
        json!(hashes)
    );
    Ok(Render { files, body })
}

fn policy(config: &str) -> Result<ApprovalPolicy> {
    let table = config
        .parse::<toml::Table>()
        .map_err(|error| refuse(&error.to_string()))?;
    head_approval::signers_shape(&table).map_err(OnboardError::Refused)?;
    head_approval::signer_identities_shape(&table).map_err(OnboardError::Refused)?;
    head_approval::stamp_sessions_shape(&table).map_err(OnboardError::Refused)?;
    let mut policy = ApprovalPolicy::from_table_for_repo(&table, "", false);
    if policy.signers.as_ref().is_none_or(Vec::is_empty)
        || policy.stamp_sessions.as_ref().is_none_or(Vec::is_empty)
        || !policy.any_reviewer_but_author
        || !policy.reviewer_logins.is_empty()
        || !policy.source.is_comments()
        || !policy.trusted_signals.is_empty()
    {
        return Err(refuse(
            "onboarding needs fleet review with explicit signers and stamp sessions",
        ));
    }
    policy.signer_source = SignerSource::Base;
    policy.human_reviewer_logins.clear();
    Ok(policy)
}

fn approval(
    policy: &ApprovalPolicy,
    head: &str,
    reviews: &[Value],
    comments: &[Value],
    writer: &Value,
) -> Result<Option<Approval>> {
    head_approval::verdict_records_checked(reviews, comments, policy)
        .map_err(OnboardError::Unreadable)?;
    if head_approval::head_hold(head, reviews, comments, policy, None).is_some() {
        return Err(refuse("a counted HOLD names this onboarding head"));
    }
    let gate = head_approval::without_host_guards(|| {
        head_approval::decide(policy, head, reviews, comments, &Value::Null)
    });
    let HeadGate::Approved { approval } = gate else {
        return match gate {
            HeadGate::NotApproved { .. } => Ok(None),
            _ => Err(refuse(&gate.explain())),
        };
    };
    let record = approval
        .comment_id()
        .and_then(|id| comments.iter().find(|row| row["id"].as_u64() == Some(id)))
        .ok_or_else(|| refuse("onboarding requires a stamped approval comment"))?;
    let body = text(record, "/body")?;
    let session = text(writer, "/session")?;
    let independent = head_approval::stamped_session(body).is_some_and(|stamp| {
        !stamp.eq_ignore_ascii_case(session)
            && policy.stamp_sessions.as_ref().is_some_and(|patterns| {
                let stamp = stamp.to_ascii_lowercase();
                patterns
                    .iter()
                    .any(|pattern| head_approval::glob_match(&pattern.to_ascii_lowercase(), &stamp))
            })
    });
    let agent = head_approval::stamped_agent(body);
    if !independent
        || session == "unattributed"
        || agent.is_some() && agent.as_deref() == writer["agent"].as_str()
    {
        return Err(refuse("onboarding requires an independent reviewer stamp"));
    }
    Ok(Some(approval))
}

fn records(gh: &GovernanceGh, repo: &str, number: u64, reviews: bool) -> Result<Vec<Value>> {
    let path = if reviews {
        format!("pulls/{number}/reviews")
    } else {
        format!("issues/{number}/comments")
    };
    Ok(read_all_pages(gh, &format!("{repo}/{path}?"))?.into_iter().map(|row| json!({
        "id": row["id"], "login": row["user"]["login"], "type": row["user"]["type"],
        "association": row["author_association"], "body": row["body"],
        "performed_via_github_app_id": row["performed_via_github_app"]["id"],
        "state": row["state"], "commit_id": row["commit_id"], "updated_at": row["updated_at"],
        "at": row[if reviews { "submitted_at" } else { "created_at" }],
    })).collect())
}

fn tree(gh: &GovernanceGh, repo: &str, commit: &str) -> Result<BTreeMap<String, (String, String)>> {
    let response = read_json(gh, &format!("{repo}/git/trees/{commit}?recursive=1"))?;
    if response["truncated"].as_bool() != Some(false) {
        return Err(refuse("GitHub did not return a complete onboarding tree"));
    }
    let rows = response["tree"]
        .as_array()
        .ok_or_else(|| refuse("missing Git tree entries"))?;
    let mut entries = BTreeMap::new();
    for row in rows {
        if text(row, "/type")? == "tree" {
            continue;
        }
        let entry = (text(row, "/mode")?.into(), oid(row, "/sha")?.into());
        if entries.insert(text(row, "/path")?.into(), entry).is_some() {
            return Err(refuse("duplicate Git tree path"));
        }
    }
    Ok(entries)
}

fn compare_rendered(expected: &[u8], actual: &[u8]) -> Result<()> {
    (actual == expected).then_some(()).ok_or_else(|| {
        refuse(&format!(
            "onboarding bytes differ from the rendering (expected {} bytes, got {})",
            expected.len(),
            actual.len()
        ))
    })
}

fn check_content(
    gh: &GovernanceGh,
    repo: &str,
    base: &str,
    head: &str,
    files: &Files,
) -> Result<()> {
    let commit = read_json(gh, &format!("{repo}/git/commits/{head}"))?;
    if commit["parents"].as_array().map(Vec::len) != Some(1)
        || oid(&commit, "/parents/0/sha")? != base
    {
        return Err(refuse(
            "onboarding head must be a single commit on the current default branch",
        ));
    }
    let before = tree(gh, repo, base)?;
    let after = tree(gh, repo, head)?;
    let paths: Vec<_> = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .cloned()
        .collect();
    validate_path_allowlist(&paths).map_err(OnboardError::Refused)?;

    for (path, expected) in files {
        let (mode, sha) = after
            .get(path)
            .ok_or_else(|| refuse("rendered file missing from onboarding head"))?;
        if mode != "100644" {
            return Err(refuse("rendered file mode must be 100644"));
        }
        let blob = read_json(gh, &format!("{repo}/git/blobs/{sha}"))?;
        let encoded: String = text(&blob, "/content")?.lines().collect();
        if text(&blob, "/encoding")? != "base64" || oid(&blob, "/sha")? != sha {
            return Err(refuse("GitHub returned an unexpected onboarding blob"));
        }
        let actual = STANDARD
            .decode(encoded)
            .map_err(|_| refuse("invalid onboarding blob encoding"))?;
        compare_rendered(expected.as_bytes(), &actual)?;
    }
    Ok(())
}

fn required(gh: &GovernanceGh, repo: &str, branch: &str) -> Result<Vec<RequiredCheck>> {
    let branch = encode_path_segment(branch);
    let rules = read_all_pages(gh, &format!("{repo}/rules/branches/{branch}?"))?;
    for rule in &rules {
        if matches!(
            text(rule, "/type")?,
            "merge_queue" | "required_workflows" | "workflows"
        ) {
            return Err(refuse("this base needs ordinary GitHub admission"));
        }
    }
    let mut checks =
        evaluated_required_checks(&Value::Array(rules)).map_err(OnboardError::Unreadable)?;
    let path = format!("{repo}/branches/{branch}/protection/required_status_checks");
    if let Some(classic) = optional(gh, &path)? {
        if !classic["strict"].is_boolean()
            || !(classic["checks"].is_array() || classic["contexts"].is_array())
        {
            return Err(refuse("classic required-check policy is unreadable"));
        }
        checks.extend(classic_required_checks(&classic).map_err(OnboardError::Unreadable)?);
    }
    Ok(normalize_required_checks(checks))
}

fn unproducible(workflow_missing: bool, own_errors: bool, blocked_by_policy: bool) -> bool {
    workflow_missing || own_errors || blocked_by_policy
}

fn own_workflow_errors(gh: &GovernanceGh, repo: &str, branch: &str) -> Result<bool> {
    let branch = encode_path_segment(branch);
    let answer = read_json(
        gh,
        &format!(
            "{repo}/actions/workflows/review-verdict.yml/runs?event=pull_request_target&branch={branch}&per_page=3"
        ),
    )?;
    let runs = answer["workflow_runs"]
        .as_array()
        .ok_or_else(|| refuse("missing verdict workflow runs"))?;
    Ok(runs.len() == 3
        && runs.iter().all(|run| {
            run["event"] == "pull_request_target" && run["conclusion"] == "startup_failure"
        }))
}

fn bootstrap_checks(
    gh: &GovernanceGh,
    repo: &str,
    branch: &str,
    base: &str,
) -> Result<Vec<RequiredCheck>> {
    let mut checks = required(gh, repo, branch)?;
    if !checks
        .iter()
        .any(|check| check.context.eq_ignore_ascii_case(REVIEW_VERDICT_CONTEXT))
    {
        return Ok(checks);
    }
    let path = format!("{repo}/contents/{}?ref={base}", ALLOWED_PATHS[0]);
    let missing = raw(gh, &path)?.is_none();
    let (errors, blocked) = if missing {
        (false, false)
    } else {
        let permissions = read_json(gh, &format!("{repo}/actions/permissions"))?;
        let enabled = permissions["enabled"]
            .as_bool()
            .ok_or_else(|| refuse("unreadable Actions policy"))?;
        (enabled && own_workflow_errors(gh, repo, branch)?, !enabled)
    };
    if !unproducible(missing, errors, blocked) {
        return Err(refuse("review-verdict can run. Use the ordinary steward."));
    }
    checks.retain(|check| {
        !(check.context == REVIEW_VERDICT_CONTEXT && check.app_id == Some(ACTIONS_INTEGRATION_ID))
    });
    Ok(checks)
}

fn check_green(
    gh: &GovernanceGh,
    repo: &str,
    head: &str,
    required: &[RequiredCheck],
) -> Result<()> {
    if required.is_empty() {
        return Ok(());
    }
    let statuses = read_all_pages(gh, &format!("{repo}/commits/{head}/statuses?"))?;
    let checks = read_json(
        gh,
        &format!("{repo}/commits/{head}/check-runs?filter=latest&per_page=100"),
    )?;
    let runs = checks["check_runs"]
        .as_array()
        .ok_or_else(|| refuse("missing check runs"))?;
    if checks["total_count"].as_u64() != Some(runs.len() as u64) {
        return Err(refuse("incomplete exact-head check runs"));
    }
    for check in required {
        let status = statuses.iter().find(|row| row["context"] == check.context);
        let matches: Vec<_> = runs
            .iter()
            .filter(|row| {
                row["name"] == check.context
                    && check
                        .app_id
                        .is_none_or(|id| row["app"]["id"].as_u64() == Some(id))
            })
            .collect();
        if matches.len() > 1
            || (matches.is_empty() && (check.app_id.is_some() || status.is_none()))
            || matches.iter().any(|row| {
                row["head_sha"] != head
                    || row["status"] != "completed"
                    || row["conclusion"] != "success"
            })
            || (check.app_id.is_none() && status.is_some_and(|row| row["state"] != "success"))
        {
            return Err(refuse(&format!(
                "required context {} is not green on the onboarding head",
                check.context
            )));
        }
    }
    Ok(())
}

fn create_pr(
    gh: &GovernanceGh,
    repo: &str,
    branch: &str,
    base: &str,
    head_branch: &str,
    render: &Render,
) -> Result<u64> {
    let reference = format!("{repo}/git/ref/heads/{}", encode_path_segment(head_branch));
    let existing = optional(gh, &reference)?;
    let current = if let Some(reference) = &existing {
        oid(reference, "/object/sha")?
    } else {
        write(
            gh,
            &format!("{repo}/git/refs"),
            &json!({
                "ref": format!("refs/heads/{head_branch}"), "sha": base,
            }),
        )?;
        base
    };
    let head = if current == base {
        let additions: Vec<_> = render
            .files
            .iter()
            .map(|(path, content)| json!({"path": path, "contents": STANDARD.encode(content)}))
            .collect();
        let answer = write(
            gh,
            "graphql",
            &json!({"query": COMMIT, "variables": {"input": {
                "branch": {"repositoryNameWithOwner": &repo["repos/".len()..], "branchName": head_branch},
                "expectedHeadOid": base, "message": {"headline": TITLE},
                "fileChanges": {"additions": additions},
            }}}),
        )?;
        oid(&answer, "/data/createCommitOnBranch/commit/oid")?.to_owned()
    } else {
        current.to_owned()
    };
    check_content(gh, repo, base, &head, &render.files)?;
    let answer = write(
        gh,
        &format!("{repo}/pulls"),
        &json!({
            "head": head_branch, "base": branch, "title": TITLE, "body": render.body, "draft": false,
        }),
    )?;
    answer["number"]
        .as_u64()
        .ok_or_else(|| refuse("missing onboarding PR number"))
}

fn pr_head<'a>(
    pr: &'a Value,
    repo: &str,
    branch: &str,
    head_branch: &str,
    base: &str,
) -> Result<&'a str> {
    if pr["state"] != "open"
        || pr["draft"] != false
        || pr["head"]["repo"]["full_name"] != repo
        || pr["base"]["repo"]["full_name"] != repo
        || pr["head"]["ref"] != head_branch
        || pr["base"]["ref"] != branch
        || oid(pr, "/base/sha")? != base
        || pr["user"]["type"] != "Bot"
        || !pr["user"]["login"]
            .as_str()
            .is_some_and(head_approval::is_fleet_author)
        || pr.get("auto_merge") != Some(&Value::Null)
    {
        return Err(refuse("unexpected onboarding PR state, actor or branch"));
    }
    let labels = pr["labels"]
        .as_array()
        .ok_or_else(|| refuse("unreadable onboarding PR labels"))?;
    for label in labels {
        if crate::pr_watch::flags::is_hold_label(text(label, "/name")?) {
            return Err(refuse("onboarding PR has a hold label"));
        }
    }
    oid(pr, "/head/sha")
}

fn merge_variables(id: &str, evaluated: &str, expected: &str) -> Result<Value> {
    if evaluated != expected || !head_approval::is_api_sha(expected) {
        return Err(refuse("merge head differs from the evaluated head"));
    }
    Ok(json!({"id": id, "head": expected}))
}

fn admission_ready(pr: &Value) -> bool {
    pr["mergeable"] == true
        && matches!(
            pr["mergeable_state"].as_str(),
            Some("clean" | "unstable" | "has_hooks")
        )
}

#[allow(clippy::too_many_lines)]
pub(super) fn run(
    gh: &GovernanceGh,
    reader: &GovernanceGh,
    request: &OnboardRequest,
    stop: &str,
    deadline: Instant,
) -> Result<Value> {
    let name = &request.repo;
    let repo = format!("repos/{name}");
    let access = |app, client: &GovernanceGh| {
        read_json(client, &repo).map_err(|error| {
        OnboardError::Unreadable(format!(
            "{app} cannot read {name} ({}). Open the owner’s GitHub Settings → Installed GitHub Apps → Configure the App used by {app} → Repository access. Add {name} and save.",
            error.message()
        ))
    })
    };
    let meta = access("ghapp", gh)?;
    if name.to_ascii_lowercase().starts_with("generous-corp/") {
        access("ghread", reader)?;
    }
    let canonical_name = text(&meta, "/full_name")?;
    let branch = text(&meta, "/default_branch")?;
    if !canonical_name.eq_ignore_ascii_case(name) || meta["archived"] != false {
        return Err(refuse("onboarding requires an active repository"));
    }
    let reference = read_json(
        gh,
        &format!("{repo}/git/ref/heads/{}", encode_path_segment(branch)),
    )?;
    let base = oid(&reference, "/object/sha")?;
    let render_initial = render(gh, request, base, deadline)?;
    let mut changed = false;
    for (path, content) in &render_initial.files {
        changed |=
            raw(gh, &format!("{repo}/contents/{path}?ref={base}"))?.as_ref() != Some(content);
    }
    if !changed {
        return Ok(json!({"mode": "apply", "repo": name, "step": "files_present", "base": base}));
    }
    let policy = policy(&render_initial.files[ALLOWED_PATHS[2]])?;
    bootstrap_checks(gh, &repo, branch, base)?;
    let mut result = json!({"mode": "apply", "repo": name, "step": "preflight", "base": base});
    if stop == "preflight" {
        return Ok(result);
    }

    let writer = Value::Object(head_approval::writer_identity());
    if text(&writer, "/session")? == "unattributed" {
        return Err(refuse("an identified steward session is required"));
    }
    let head_branch = format!("fleet/onboard-{}", request.shipyard_version);
    let owner = name.split('/').next().unwrap_or_default();
    let candidate = encode_path_segment(&format!("{owner}:{head_branch}"));
    let candidates = read_all_pages(gh, &format!("{repo}/pulls?state=open&head={candidate}"))?;
    let number = match candidates.as_slice() {
        [] => create_pr(gh, &repo, branch, base, &head_branch, &render_initial)?,
        [pr] => pr["number"]
            .as_u64()
            .ok_or_else(|| refuse("missing onboarding PR number"))?,
        _ => return Err(refuse("ambiguous onboarding PRs")),
    };
    let pr_path = format!("{repo}/pulls/{number}");
    let pr = read_json(gh, &pr_path)?;
    let head = pr_head(&pr, canonical_name, branch, &head_branch, base)?;
    check_content(gh, &repo, base, head, &render_initial.files)?;
    if !pr["labels"]
        .as_array()
        .is_some_and(|labels| labels.iter().any(|row| row["name"] == LABEL))
    {
        let label = LABEL;
        if optional(gh, &format!("{repo}/labels/{label}"))?.is_none() {
            write(
                gh,
                &format!("{repo}/labels"),
                &json!({"name": LABEL, "color": "0e8a16"}),
            )?;
        }
        write(
            gh,
            &format!("{repo}/issues/{number}/labels"),
            &json!({"labels": [LABEL]}),
        )?;
    }
    result["pr"] = json!(number);
    result["head"] = json!(head);
    result["step"] = json!("pr");
    if stop == "pr" {
        return Ok(result);
    }

    let approvals = || {
        approval(
            &policy,
            head,
            &records(gh, &repo, number, true)?,
            &records(gh, &repo, number, false)?,
            &writer,
        )
    };
    let approved = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(refuse("approval wait expired (next_action: reviewer)"));
        }
        let live = read_json(gh, &pr_path)?;
        if pr_head(&live, canonical_name, branch, &head_branch, base)? != head {
            return Err(refuse("onboarding head moved during approval wait"));
        }
        if let Some(approved) = approvals()? {
            break approved;
        }
        thread::sleep(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_mins(1)),
        );
    };
    result["approval"] = json!(approved);
    result["step"] = json!("approved");
    if stop == "approved" {
        return Ok(result);
    }

    if text(&read_json(gh, &repo)?, "/default_branch")? != branch {
        return Err(refuse("default branch changed during onboarding"));
    }
    let latest = render(gh, request, base, deadline)?;
    check_content(gh, &repo, base, head, &latest.files)?;
    check_green(gh, &repo, head, &bootstrap_checks(gh, &repo, branch, base)?)?;
    let live = read_json(gh, &pr_path)?;
    let live_head = pr_head(&live, canonical_name, branch, &head_branch, base)?;
    let variables = merge_variables(text(&live, "/node_id")?, head, live_head)?;
    if !admission_ready(&live) {
        return Err(refuse("onboarding head is not mergeable"));
    }
    result["step"] = json!("green");
    if stop == "green" {
        return Ok(result);
    }

    let final_approval =
        approvals()?.ok_or_else(|| refuse("onboarding approval no longer counts"))?;
    let answer = write(
        gh,
        "graphql",
        &json!({"query": MERGE, "variables": variables}),
    )?;
    let merged = &answer["data"]["mergePullRequest"]["pullRequest"];
    if merged["number"] != number || merged["merged"] != true {
        return Err(refuse("merge unconfirmed. Re-run to reconcile."));
    }
    result["step"] = json!("merged");
    result["approval"] = json!(final_approval);
    result["merge_commit"] = json!(oid(merged, "/mergeCommit/oid")?);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
    const OTHER: &str = "abcdef0123456789abcdef0123456789abcdef01";

    fn verdict(id: u64, kind: &str, signer: &str, session: &str, head: &str) -> Value {
        json!({
            "id": id, "login": "shipyard-local[bot]", "type": "Bot", "association": "CONTRIBUTOR",
            "at": "2026-12-21T12:49:31Z", "updated_at": "2026-12-21T12:49:31Z",
            "body": format!("reviewer: {signer}\n<!-- session: reviewer-host/{session} -->\nverdict: {kind} head:{head}"),
        })
    }

    #[test]
    fn rejects_hold_wrong_signer_wrong_session_wrong_head_and_self_approval() {
        let policy = policy("[auto_merge]\nfleet_review_required=true\nreviewer_signers=['pulp-review']\nreviewer_stamp_sessions=['fleet-pass-reviewer-allowed-*']").unwrap();
        let signer = "pulp-review";
        let session = "fleet-pass-reviewer-allowed-1";
        let pass = verdict(1, "APPROVE", signer, session, HEAD);
        let hold = verdict(2, "HOLD", signer, session, HEAD);
        let writer = json!({"session": "steward"});
        let judge = |comments: &[Value]| approval(&policy, HEAD, &[], comments, &writer);
        assert!(judge(std::slice::from_ref(&pass)).unwrap().is_some());
        let negatives = [
            verdict(3, "APPROVE", "other-signer", session, HEAD),
            verdict(4, "APPROVE", signer, "fleet-pass-reviewer-other-1", HEAD),
            verdict(5, "APPROVE", signer, session, OTHER),
        ];
        let accepted = negatives.map(|row| judge(&[row]).unwrap().is_some());
        assert_eq!(
            (judge(&[pass.clone(), hold]).is_ok(), accepted),
            (false, [false; 3]),
            "HOLD, signer, session, head"
        );
        assert!(approval(&policy, HEAD, &[], &[pass], &json!({"session":session})).is_err());
    }

    #[test]
    fn bootstrap_requires_positive_evidence() {
        let observed = [
            unproducible(false, false, false),
            unproducible(true, false, false),
            unproducible(false, true, false),
            unproducible(false, false, true),
        ];
        assert_eq!(
            observed,
            [false, true, true, true],
            "healthy, absent, own errors, policy blocked"
        );
    }

    #[test]
    fn only_the_evaluated_head_can_be_sent() {
        assert_eq!(
            merge_variables("PR_test", HEAD, HEAD).unwrap()["head"],
            HEAD
        );
        assert!(merge_variables("PR_test", HEAD, OTHER).is_err());
        assert!(MERGE.contains("expectedHeadOid:$head"));
    }

    #[test]
    fn a_single_changed_byte_is_refused() {
        assert!(compare_rendered(b"workflow\n", b"workflow\n").is_ok());
        assert!(compare_rendered(b"workflow\n", b"workflow ").is_err());
    }

    #[test]
    fn approval_accepts_the_configured_custom_reviewer_session_glob() {
        let policy = policy(
            "[auto_merge]\nfleet_review_required=true\nreviewer_signers=['pulp-review']\nreviewer_stamp_sessions=['custom-reviewer-*']",
        )
        .unwrap();
        let comment = verdict(1, "APPROVE", "pulp-review", "custom-reviewer-1", HEAD);
        let writer = json!({"session": "steward"});
        assert!(
            approval(&policy, HEAD, &[], &[comment], &writer)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn blocked_mergeable_state_is_not_admission_ready() {
        let blocked = json!({"mergeable": true, "mergeable_state": "blocked"});
        let clean = json!({"mergeable": true, "mergeable_state": "clean"});
        assert!(!admission_ready(&blocked));
        assert!(admission_ready(&clean));
    }

    #[test]
    fn pr_head_rejects_a_head_change_after_approval() {
        assert!(merge_variables("PR_test", HEAD, HEAD).is_ok());
        assert!(merge_variables("PR_test", HEAD, OTHER).is_err());
    }
}
