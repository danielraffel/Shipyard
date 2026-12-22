//! Immutable lane submissions. The lane's command text is evidence, never authority.

use super::{WorkItem, WorkItemError, WorkItemStore, WorkState};
use chrono::{DateTime, Duration, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LaneResult {
    #[serde(deserialize_with = "schema_one")]
    pub(crate) schema: u32,
    pub(crate) repo: String,
    pub(crate) branch: String,
    pub(crate) base: String,
    pub(crate) head_sha: String,
    pub(crate) pr_title: String,
    pub(crate) pr_body_file: String,
    pub(crate) gate_command: String,
    pub(crate) claim_id: String,
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) pr_number: Option<u64>,
    #[serde(default)]
    pub(crate) pr_url: Option<String>,
}

fn schema_one<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    if value == serde_json::json!(1) || value == serde_json::json!("1") {
        Ok(1)
    } else {
        Err(serde::de::Error::custom("unsupported lane-result schema"))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct LaneInput {
    pub(crate) result: LaneResult,
    pub(crate) directory: PathBuf,
    pub(crate) body: String,
    pub(crate) pending_ref: String,
}

fn invalid(message: &str) -> WorkItemError {
    WorkItemError::Invalid(message.to_owned())
}

fn safe_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._/".contains(&c))
        && !value.starts_with(['-', '/', '.'])
        && !value.ends_with(['/', '.'])
        && !value.contains("..")
        && !value.contains("//")
        && !value.to_ascii_lowercase().ends_with(".lock")
}

fn git(repo: &Path, args: &[&str]) -> Result<String, WorkItemError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        // Git stderr can include credential-helper output or remote-controlled text.
        return Err(invalid("lane git observation failed"));
    }
    String::from_utf8(output.stdout)
        .map(|s| s.trim().to_owned())
        .map_err(|_| invalid("lane git observation is not UTF-8"))
}

/// Inspect local configuration before commands such as status can invoke helpers.
fn check_clone(repo: &Path) -> Result<(), WorkItemError> {
    if repo.join(".git/commondir").exists() {
        return Err(invalid("lane clone cannot share a Git common directory"));
    }
    let metadata = fs::symlink_metadata(repo.join(".git"))?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(invalid("lane must contain a self-contained clone"));
    }
    let config = git(
        repo,
        &[
            "config",
            "--local",
            "--no-includes",
            "--name-only",
            "--list",
        ],
    )?;
    for key in config.lines() {
        let key = key.to_ascii_lowercase();
        if key.starts_with("include")
            || key.starts_with("alias.")
            || key.starts_with("filter.")
            || key.starts_with("url.")
            || key.starts_with("credential.")
            || key.starts_with("diff.")
            || key.starts_with("merge.")
            || matches!(
                key.as_str(),
                "core.fsmonitor" | "core.sshcommand" | "core.worktree"
            )
        {
            return Err(invalid(
                "lane clone contains an executable or redirecting local configuration",
            ));
        }
    }
    let hook = PathBuf::from(git(
        repo,
        &["rev-parse", "--git-path", "hooks/reference-transaction"],
    )?);
    let hook = if hook.is_absolute() {
        hook
    } else {
        repo.join(hook)
    };
    if fs::symlink_metadata(hook).is_ok() {
        return Err(invalid(
            "lane intake cannot run a reference-transaction hook",
        ));
    }
    Ok(())
}

fn read_input(lane: &Path) -> Result<(LaneInput, String, String), WorkItemError> {
    let lane = lane.canonicalize()?;
    if lane.join("RETIRED").exists() {
        return Err(invalid("retired lane cannot be submitted"));
    }
    let result_path = lane.join("lane-result.json");
    let metadata = fs::symlink_metadata(&result_path)?;
    if !metadata.is_file() || metadata.len() > 64 * 1024 {
        return Err(invalid(
            "lane-result must be a regular file smaller than 64 KiB",
        ));
    }
    let result: LaneResult = serde_json::from_slice(&fs::read(&result_path)?)
        .map_err(|_| invalid("invalid lane-result JSON"))?;
    if !safe_name(&result.repo) || result.repo.split('/').count() != 2 {
        return Err(invalid("invalid lane repository"));
    }
    if !safe_name(&result.branch)
        || !safe_name(&result.base)
        || result.branch == result.base
        || matches!(result.branch.as_str(), "main" | "master")
        || (!result.branch.starts_with("lane/") && result.pr_number.is_none())
    {
        return Err(invalid("invalid lane branch or base"));
    }
    if !matches!(result.head_sha.len(), 40 | 64)
        || !result
            .head_sha
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(invalid("invalid lane head"));
    }
    if result.pr_title.is_empty()
        || result.pr_title.len() > 200
        || result.pr_title.chars().any(char::is_control)
        || !safe_name(&result.claim_id)
        || result.gate_command.trim().is_empty()
        || !matches!(result.status.as_str(), "ready" | "needs-host")
        || result.pr_number == Some(0)
        || result.pr_url.is_some()
    {
        return Err(invalid("invalid lane publication metadata"));
    }
    let body_path = lane.join(&result.pr_body_file).canonicalize()?;
    if !body_path.starts_with(&lane) || body_path == lane || !body_path.is_file() {
        return Err(invalid("PR body must be a file inside the lane"));
    }
    if fs::metadata(&body_path)?.len() > 64 * 1024 {
        return Err(invalid("PR body exceeds 64 KiB"));
    }
    let body = fs::read_to_string(body_path)?;
    let repo = lane.join("repo");
    if repo.canonicalize()? != repo {
        return Err(invalid("lane clone cannot be a symbolic link"));
    }
    check_clone(&repo)?;
    let origin = git(&repo, &["config", "--local", "--get", "remote.origin.url"])?;
    let slug = origin
        .strip_prefix("git@github.com:")
        .or_else(|| origin.strip_prefix("https://github.com/"))
        .ok_or_else(|| invalid("lane origin must be a GitHub repository"))?;
    if !slug
        .trim_end_matches(".git")
        .eq_ignore_ascii_case(&result.repo)
    {
        return Err(invalid("lane repository differs from origin"));
    }
    if !git(&repo, &["status", "--porcelain", "--untracked-files=all"])?.is_empty() {
        return Err(WorkItemError::DirtyWorktree);
    }
    let head = git(&repo, &["rev-parse", "HEAD"])?;
    if head != result.head_sha {
        return Err(WorkItemError::HeadMoved {
            expected: result.head_sha,
            actual: head,
        });
    }
    if git(&repo, &["symbolic-ref", "--short", "HEAD"])? != result.branch {
        return Err(invalid("lane branch differs from checkout"));
    }
    let tree = git(&repo, &["rev-parse", "HEAD^{tree}"])?;
    let base = git(
        &repo,
        &[
            "rev-parse",
            "--verify",
            &format!("refs/remotes/origin/{}^{{commit}}", result.base),
        ],
    )?;
    let input = LaneInput {
        result,
        directory: lane,
        body,
        pending_ref: String::new(),
    };
    Ok((input, tree, base))
}

impl WorkItemStore {
    pub(crate) fn submit_lane(
        &self,
        lane: &Path,
        now: DateTime<Utc>,
    ) -> Result<WorkItem, WorkItemError> {
        let (mut input, tree, base) = read_input(lane)?;
        let identity = format!(
            "{}\n{}\n{}",
            input.result.repo.to_ascii_lowercase(),
            input.result.branch,
            input.result.head_sha
        );
        let id = format!("lane-{:x}", Sha256::digest(identity.as_bytes()));
        input.pending_ref = format!("refs/shipyard/pending/{id}");
        crate::writer_domain_lease::ensure_protected_dir_all(&self.root)?;
        let _domain = crate::writer_domain_lease::acquire_for_protected_path(
            &self.root.join("registration.lock"),
        )?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.root.join("registration.lock"))?;
        lock.lock_exclusive()?;
        if let Some(item) = self.load(&id)? {
            if item.lane.as_ref() != Some(&input)
                || item.tree_sha.as_ref() != Some(&tree)
                || item.base_sha.as_ref() != Some(&base)
            {
                return Err(invalid("lane submission conflicts with durable input"));
            }
            retain_head(&input)?;
            return Ok(item);
        }
        let item = WorkItem {
            schema: super::SCHEMA,
            id,
            repository: input.result.repo.clone(),
            requester: Some(input.result.claim_id.clone()),
            acceptance: Some("gated branch push and exact-head unarmed PR".to_owned()),
            deadline: Some(now + Duration::minutes(30)),
            branch: input.result.branch.clone(),
            head_sha: input.result.head_sha.clone(),
            tree_sha: Some(tree),
            base_sha: Some(base),
            state: WorkState::Waiting,
            owner: Some("lane-supervisor".to_owned()),
            created_at: now,
            updated_at: now,
            heartbeat_at: None,
            lease_expires_at: None,
            attempt: 0,
            max_attempts: 2,
            next_action: "run trusted host gates for the committed lane input".to_owned(),
            last_error: None,
            outbox: Vec::new(),
            dead_letter_reason: None,
            kind: "lane".to_owned(),
            transcript_tail: None,
            unread_message: None,
            lane: Some(input.clone()),
        };
        // Persist custody before touching Git. Replay repairs an interrupted ref write.
        self.save(&item)?;
        retain_head(&input)?;
        Ok(item)
    }
}

fn retain_head(input: &LaneInput) -> Result<(), WorkItemError> {
    let repo = input.directory.join("repo");
    let head = &input.result.head_sha;
    if git(&repo, &["update-ref", &input.pending_ref, head, head]).is_err() {
        git(
            &repo,
            &[
                "update-ref",
                &input.pending_ref,
                head,
                &"0".repeat(head.len()),
            ],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
