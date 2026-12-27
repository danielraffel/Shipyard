use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::{MutationApplyContext, ObservedPr, Value};
use crate::process::{BoundedOutputError, run_output_until};

const GIT_TIMEOUT: Duration = Duration::from_mins(1);

#[derive(Deserialize)]
struct Config {
    #[serde(default)]
    merge_invariants: Vec<Invariant>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invariant {
    name: String,
    command: Vec<String>,
    timeout_secs: u64,
}

pub(super) struct Failure {
    pub(super) name: String,
    reason: String,
}

fn parse_config(raw: &str) -> Result<Vec<Invariant>, String> {
    let config: Config = toml::from_str(raw)
        .map_err(|_| "invalid .shipyard/config.toml for merge invariants".to_owned())?;
    let mut names = BTreeSet::new();
    let mut budget = 0;
    for item in &config.merge_invariants {
        if item.name.is_empty()
            || item.name.len() > 64
            || !item
                .name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
            || !names.insert(&item.name)
            || !(1..=30).contains(&item.timeout_secs)
            || item.command.first().is_none_or(|arg| arg.trim().is_empty())
            || item.command.iter().any(|arg| arg.contains('\0'))
            || !item
                .command
                .iter()
                .skip(1)
                .any(|arg| arg.contains("{tree}"))
        {
            return Err("invalid merge_invariants entry in .shipyard/config.toml".to_owned());
        }
        budget += item.timeout_secs;
        if budget > 60 {
            return Err("merge_invariants exceed the 60 second command budget".to_owned());
        }
    }
    Ok(config.merge_invariants)
}

pub(super) fn read_base(context: &MutationApplyContext<'_>) -> Result<String, String> {
    let repo = &context.observation.repo;
    let base = &context.observation.base;
    let raw = context
        .actions
        .clone()
        .without_read_caches()
        .run_gh(&[
            "api".to_owned(),
            format!("repos/{repo}/git/ref/heads/{base}"),
        ])
        .map_err(|error| format!("merge invariant base unreadable: {error}"))?;
    let reference: Value = serde_json::from_str(&raw)
        .map_err(|_| "invalid merge invariant base response".to_owned())?;
    if reference.get("ref").and_then(Value::as_str) != Some(&format!("refs/heads/{base}"))
        || reference.pointer("/object/type").and_then(Value::as_str) != Some("commit")
    {
        return Err("unexpected merge invariant base ref".to_owned());
    }
    reference
        .pointer("/object/sha")
        .and_then(Value::as_str)
        .filter(|sha| crate::object_id::is_full_object_id(sha))
        .map(str::to_owned)
        .ok_or_else(|| "merge invariant base has no commit SHA".to_owned())
}

pub(super) fn check(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    base: &str,
) -> Result<Option<Failure>, String> {
    let repo = &context.observation.repo;
    let raw = match context.actions.run_gh(&[
        "api".to_owned(),
        "-H".to_owned(),
        "Accept: application/vnd.github.raw+json".to_owned(),
        format!("repos/{repo}/contents/.shipyard/config.toml?ref={base}"),
    ]) {
        Ok(raw) => raw,
        Err(error) if error.to_string().contains("HTTP 404") => return Ok(None),
        Err(error) => return Err(format!("merge invariant config unreadable: {error}")),
    };
    let invariants = parse_config(&raw)?;
    if invariants.is_empty() {
        return Ok(None);
    }
    let cwd = &context.mutation_control.cwd;
    let remote = git(
        cwd,
        &["remote", "get-url", "origin"],
        Instant::now() + GIT_TIMEOUT,
    )
    .ok()
    .filter(|url| {
        (cfg!(test) && Path::new(url).is_absolute())
            || (!url.starts_with("http://")
                && crate::gh::parse_github_remote_slug(url)
                    .is_some_and(|slug| slug.eq_ignore_ascii_case(repo)))
    })
    .unwrap_or_else(|| format!("https://github.com/{repo}.git"));
    check_tree(
        &remote,
        base,
        pr.fact.number,
        &pr.fact.head_sha,
        &invariants,
    )
}

fn check_tree(
    remote: &str,
    base: &str,
    number: u64,
    head: &str,
    invariants: &[Invariant],
) -> Result<Option<Failure>, String> {
    if base.len() != head.len()
        || !crate::object_id::is_full_object_id(base)
        || !crate::object_id::is_full_object_id(head)
    {
        return Err("invalid merge invariant commit SHA".to_owned());
    }
    let scratch = tempfile::tempdir().map_err(|error| format!("create merge scratch: {error}"))?;
    let trusted = scratch.path().join("base");
    let merged = scratch.path().join("merged");
    std::fs::create_dir(&trusted).map_err(|error| format!("create base checkout: {error}"))?;
    let merged_path = merged.to_str().ok_or("merge scratch path is not UTF-8")?;
    let deadline = Instant::now() + GIT_TIMEOUT;
    let object_format = if base.len() == 64 { "sha256" } else { "sha1" };
    git(
        &trusted,
        &[
            "init",
            "--quiet",
            "--template=",
            &format!("--object-format={object_format}"),
        ],
        deadline,
    )?;
    git(
        &trusted,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--",
            remote,
            base,
            &format!("refs/pull/{number}/head:refs/shipyard/head"),
        ],
        deadline,
    )?;
    let fetched = git(&trusted, &["rev-parse", "refs/shipyard/head"], deadline)?;
    if !fetched.eq_ignore_ascii_case(head) {
        return Err("pull request head moved before the merge invariant check".to_owned());
    }
    let tree = git(
        &trusted,
        &["merge-tree", "--write-tree", base, head],
        deadline,
    )?;
    if !crate::object_id::is_full_object_id(&tree) {
        return Err("merge-tree did not return a tree SHA".to_owned());
    }
    let candidate = git(
        &trusted,
        &[
            "commit-tree",
            &tree,
            "-p",
            base,
            "-p",
            head,
            "-m",
            "Merged tree for invariants",
        ],
        deadline,
    )?;
    if !crate::object_id::is_full_object_id(&candidate) {
        return Err("commit-tree did not return a commit SHA".to_owned());
    }
    git(
        &trusted,
        &["checkout", "--quiet", "--detach", base],
        deadline,
    )?;
    git(
        &trusted,
        &["worktree", "add", "--detach", merged_path, &candidate],
        deadline,
    )?;
    for invariant in invariants {
        if let Some(failure) = run(invariant, &trusted, merged_path) {
            return Ok(Some(failure));
        }
    }
    Ok(None)
}

fn git(cwd: &Path, args: &[&str], deadline: Instant) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args);
    for (key, _) in std::env::vars_os().filter(|(key, _)| key.to_string_lossy().starts_with("GIT_"))
    {
        if !matches!(key.to_str(), Some("GIT_SSH_COMMAND" | "GIT_SSH")) {
            command.env_remove(key);
        }
    }
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1");
    if args[0] != "fetch" && args[0] != "remote" {
        command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
    }
    if args[0] == "commit-tree" {
        command
            .env("GIT_AUTHOR_NAME", "Shipyard")
            .env("GIT_AUTHOR_EMAIL", "shipyard@localhost")
            .env("GIT_COMMITTER_NAME", "Shipyard")
            .env("GIT_COMMITTER_EMAIL", "shipyard@localhost");
    }
    let label = format!("merge invariant git {}", args[0]);
    let output =
        run_output_until(&mut command, deadline, &label).map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!("{label} failed ({})", output.status));
    }
    String::from_utf8(output.stdout)
        .map(|text| text.trim().to_owned())
        .map_err(|_| format!("{label} returned invalid UTF-8"))
}

fn run(invariant: &Invariant, trusted: &Path, merged: &str) -> Option<Failure> {
    // The approved tree is input data. Resolve repository tools from the base checkout.
    let mut command = Command::new(&invariant.command[0]);
    command
        .current_dir(trusted)
        .args(
            invariant.command[1..]
                .iter()
                .map(|arg| arg.replace("{tree}", merged)),
        )
        .env_clear();
    if let Some(path) = std::env::var_os("PATH")
        && let Ok(path) =
            std::env::join_paths(std::env::split_paths(&path).filter(|dir| dir.is_absolute()))
    {
        command.env("PATH", path);
    }
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    let deadline = Instant::now() + Duration::from_secs(invariant.timeout_secs);
    let reason = match run_output_until(&mut command, deadline, &invariant.name) {
        Ok(output) if output.status.success() => return None,
        Ok(output) => output.status.code().map_or_else(
            || "the command was terminated".to_owned(),
            |code| format!("the command exited with code {code}"),
        ),
        Err(BoundedOutputError::TimedOut { .. }) => "the command timed out".to_owned(),
        Err(_) => "the command could not complete".to_owned(),
    };
    Some(Failure {
        name: invariant.name.clone(),
        reason,
    })
}

pub(super) fn notify(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    base: &str,
    failure: &Failure,
) -> Result<(), String> {
    let repo = &context.observation.repo;
    let number = pr.fact.number;
    let head = &pr.fact.head_sha;
    let endpoint = format!("repos/{repo}/issues/{number}/comments");
    let marker = format!("<!-- shipyard-merge-invariant:{head}:{} -->", failure.name);
    let actions = context
        .actions
        .clone()
        .without_read_caches()
        .with_absolute_deadline(Instant::now() + Duration::from_secs(20));
    let seen = || {
        let raw = actions
            .run_gh(&[
                "api".to_owned(),
                format!("{endpoint}?per_page=100"),
                "--paginate".to_owned(),
                "--slurp".to_owned(),
            ])
            .map_err(|error| format!("merge invariant comment read failed: {error}"))?;
        let pages: Vec<Vec<Comment>> = serde_json::from_str(&raw)
            .map_err(|_| "invalid merge invariant comment listing".to_owned())?;
        if pages.is_empty() {
            return Err("merge invariant comment listing had no pages".to_owned());
        }
        Ok(pages
            .iter()
            .flatten()
            .any(|comment| comment.body.lines().any(|line| line == marker)))
    };
    if seen()? {
        return Ok(());
    }
    let body = format!(
        "Merge held for head `{head}` against base `{base}`. Invariant `{}` failed because {}. \
         Merge the current base into the branch, fix the invariant, and push the repaired head.\n\n{marker}",
        failure.name, failure.reason,
    );
    let _posted = actions.run_gh(&[
        "api".to_owned(),
        "-X".to_owned(),
        "POST".to_owned(),
        endpoint.clone(),
        "-f".to_owned(),
        format!("body={body}"),
    ]);
    if seen()? {
        Ok(())
    } else {
        Err("merge invariant comment was not confirmed".to_owned())
    }
}

#[derive(Deserialize)]
struct Comment {
    body: String,
}
