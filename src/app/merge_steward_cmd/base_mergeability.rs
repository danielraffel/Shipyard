use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use super::{GitHubActions, ObservedPr, Value, is_full_sha, observation::gh_json};

struct Snapshot {
    base: String,
    ahead: Vec<(u64, String)>,
    cached: BaseMergeability,
}

const QUERY: &str = "query StewardBaseMergeability($owner:String!,$name:String!,\
    $base:String!,$branch:String!,$number:Int!){repository(owner:$owner,name:$name){\
    ref(qualifiedName:$base){target{oid}} \
    mergeQueue(branch:$branch){entries(first:100){pageInfo{hasNextPage} \
    nodes{id position headCommit{parents(first:3){nodes{oid}}} pullRequest{number headRefOid}}}} pullRequest(number:$number){\
    number state isDraft baseRefName headRefOid mergeable mergeStateStatus \
    potentialMergeCommit{parents(first:3){nodes{oid}}}}}}";

pub(super) enum BaseMergeability {
    Clean,
    Conflict,
    Pending,
    Ahead { number: u64, files: Vec<String> },
}

impl BaseMergeability {
    pub(super) fn deferral(&self) -> Option<String> {
        match self {
            Self::Clean => None,
            Self::Conflict => Some("deferred_base_conflict".to_owned()),
            Self::Pending => Some("waiting_base_mergeability".to_owned()),
            Self::Ahead { number, .. } => Some(format!("deferred_queued_conflict:#{number}")),
        }
    }

    pub(super) fn detail(&self) -> Option<String> {
        match self {
            Self::Ahead { number, files } => Some(format!(
                "deferred: conflicts with queued #{number} ({})",
                files.join(", ")
            )),
            _ => None,
        }
    }
}

pub(super) fn read(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
    pr: &ObservedPr,
) -> Result<BaseMergeability, String> {
    let (owner, name) = repo.split_once('/').ok_or("malformed repository slug")?;
    if [owner, name].into_iter().any(|part| {
        part.is_empty()
            || matches!(part, "." | "..")
            || !part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    }) {
        return Err("malformed repository slug".to_owned());
    }
    let args = [
        "api".to_owned(),
        "graphql".to_owned(),
        "-f".to_owned(),
        format!("query={QUERY}"),
        "-f".to_owned(),
        format!("owner={owner}"),
        "-f".to_owned(),
        format!("name={name}"),
        "-f".to_owned(),
        format!("base=refs/heads/{base}"),
        "-f".to_owned(),
        format!("branch={base}"),
        "-F".to_owned(),
        format!("number={}", pr.fact.number),
    ];
    let actions = actions.clone().with_repo_override(repo);
    let value = gh_json(&actions, &args, "live queue mergeability")?;
    let Some(live) = snapshot(&value, base, pr)? else {
        return Ok(BaseMergeability::Pending);
    };
    if live.ahead.is_empty() || matches!(live.cached, BaseMergeability::Conflict) {
        return Ok(live.cached);
    }
    let head = pr.fact.head_sha.as_str();
    let result = replay_remote(repo, &live.base, &live.ahead, head)?;
    let confirmation = gh_json(&actions, &args, "queue mergeability confirmation")?;
    if snapshot(&confirmation, base, pr)?.is_none_or(|next| next.base != live.base)
        || confirmation.pointer("/data/repository/mergeQueue")
            != value.pointer("/data/repository/mergeQueue")
    {
        return Ok(BaseMergeability::Pending);
    }
    Ok(result)
}

fn snapshot(value: &Value, base: &str, pr: &ObservedPr) -> Result<Option<Snapshot>, String> {
    if value.get("errors").is_some() {
        return Err("live base mergeability returned GraphQL errors".to_owned());
    }
    let repo = &value["data"]["repository"];
    let Some(base_sha) = repo
        .pointer("/ref/target/oid")
        .and_then(Value::as_str)
        .filter(|sha| is_full_sha(sha))
    else {
        return Ok(None);
    };
    let live = &repo["pullRequest"];
    let head_sha = pr.fact.head_sha.as_str();
    if live["number"].as_u64() != Some(pr.fact.number)
        || live["state"].as_str() != Some("OPEN")
        || live["isDraft"].as_bool() != Some(false)
        || live["baseRefName"].as_str() != Some(base)
        || live["headRefOid"].as_str() != Some(head_sha)
    {
        return Ok(None);
    }
    let Some(ahead) = queue_heads(&repo["mergeQueue"]["entries"], pr.fact.number) else {
        return Ok(None);
    };
    let mergeable = live["mergeable"].as_str();
    let state = live["mergeStateStatus"].as_str();
    // GitHub can still report MERGEABLE and return a test merge for an older
    // base. The test merge's parents bind the result to the live base and head.
    let exact_parents = live
        .pointer("/potentialMergeCommit/parents/nodes")
        .and_then(Value::as_array)
        .is_some_and(|parents| {
            let [first, second] = parents.as_slice() else {
                return false;
            };
            first["oid"].as_str() == Some(base_sha) && second["oid"].as_str() == Some(head_sha)
        });
    let cached = if mergeable == Some("CONFLICTING") || state == Some("DIRTY") {
        BaseMergeability::Conflict
    } else if mergeable == Some("MERGEABLE")
        && state.is_some_and(|state| {
            state == "BLOCKED" || crate::auto_arm::merge_state_is_arm_ready(state)
        })
        && exact_parents
    {
        BaseMergeability::Clean
    } else {
        BaseMergeability::Pending
    };
    Ok(Some(Snapshot {
        base: base_sha.to_owned(),
        ahead,
        cached,
    }))
}

fn queue_heads(entries: &Value, candidate: u64) -> Option<Vec<(u64, String)>> {
    if entries.pointer("/pageInfo/hasNextPage")?.as_bool()? {
        return None;
    }
    let mut positions = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut identities = BTreeSet::new();
    for entry in entries.get("nodes")?.as_array()? {
        let number = entry.pointer("/pullRequest/number")?.as_u64()?;
        let head = entry.pointer("/pullRequest/headRefOid")?.as_str()?;
        let id = entry.get("id")?.as_str()?;
        if id.is_empty()
            || number == 0
            || number == candidate
            || !seen.insert(number)
            || !identities.insert(id)
            || !is_full_sha(head)
        {
            return None;
        }
        if !entry.get("headCommit")?.is_null()
            && entry.pointer("/headCommit/parents/nodes/1/oid")?.as_str()? != head
        {
            return None;
        }
        if positions
            .insert(entry.get("position")?.as_u64()?, (number, head.to_owned()))
            .is_some()
        {
            return None;
        }
    }
    Some(positions.into_values().collect())
}

fn replay_remote(
    repo: &str,
    base: &str,
    ahead: &[(u64, String)],
    head: &str,
) -> Result<BaseMergeability, String> {
    let dir = tempfile::tempdir().map_err(|error| format!("queue merge tree: {error}"))?;
    let deadline = Instant::now() + Duration::from_secs(45);
    let remote = format!("https://github.com/{repo}.git");
    let format = if base.len() == 64 {
        "--object-format=sha256"
    } else {
        "--object-format=sha1"
    };
    checked_git(dir.path(), deadline, &["init", "--bare", "--quiet", format])?;
    checked_git(dir.path(), deadline, &["remote", "add", "origin", &remote])?;
    let mut fetch = vec![
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--filter=blob:none",
        "origin",
        base,
        head,
    ];
    fetch.extend(ahead.iter().map(|(_, oid)| oid.as_str()));
    checked_git(dir.path(), deadline, &fetch)?;
    replay(dir.path(), deadline, base, ahead, head)
}

fn run_git(dir: &Path, deadline: Instant, args: &[&str]) -> Result<Output, String> {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .arg("--no-replace-objects")
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Shipyard")
        .env("GIT_AUTHOR_EMAIL", "shipyard@example.invalid")
        .env("GIT_COMMITTER_NAME", "Shipyard")
        .env("GIT_COMMITTER_EMAIL", "shipyard@example.invalid");
    crate::process::run_output_until(
        &mut command,
        deadline,
        format!("queue merge tree git {}", args[0]),
    )
    .map_err(|error| error.to_string())
}

fn checked_git(dir: &Path, deadline: Instant, args: &[&str]) -> Result<String, String> {
    let output = run_git(dir, deadline, args)?;
    if !output.status.success() {
        return Err(format!(
            "queue merge tree git {} exited {}",
            args[0], output.status
        ));
    }
    String::from_utf8(output.stdout)
        .map_err(|error| format!("queue merge tree git {}: {error}", args[0]))
}

struct MergeTree {
    tree: String,
    conflicts: Vec<String>,
}

fn merge_tree(dir: &Path, deadline: Instant, left: &str, right: &str) -> Result<MergeTree, String> {
    let output = run_git(
        dir,
        deadline,
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            "-z",
            left,
            right,
        ],
    )?;
    let mut fields = output
        .stdout
        .strip_suffix(&[0])
        .ok_or("git merge-tree output is not NUL-terminated")?
        .split(|byte| *byte == 0);
    let tree = fields
        .next()
        .and_then(|field| std::str::from_utf8(field).ok())
        .filter(|tree| is_full_sha(tree))
        .ok_or("git merge-tree did not return a tree")?;
    let conflicts: Vec<_> = fields
        .take(20)
        .map(|file| String::from_utf8_lossy(file).escape_debug().to_string())
        .collect();
    match (output.status.code(), conflicts.is_empty()) {
        (Some(0), true) | (Some(1), false) => Ok(MergeTree {
            tree: tree.to_owned(),
            conflicts,
        }),
        _ => Err(format!("git merge-tree exited {}", output.status)),
    }
}

fn replay(
    dir: &Path,
    deadline: Instant,
    base: &str,
    ahead: &[(u64, String)],
    head: &str,
) -> Result<BaseMergeability, String> {
    if !merge_tree(dir, deadline, base, head)?.conflicts.is_empty() {
        return Ok(BaseMergeability::Conflict);
    }
    let mut tip = base.to_owned();
    for (number, queued) in ahead {
        let merged = merge_tree(dir, deadline, &tip, queued)?;
        if !merged.conflicts.is_empty() {
            return Ok(BaseMergeability::Ahead {
                number: *number,
                files: merged.conflicts,
            });
        }
        let next = checked_git(
            dir,
            deadline,
            &[
                "commit-tree",
                &merged.tree,
                "-p",
                &tip,
                "-p",
                queued,
                "-m",
                "Merge queued head",
            ],
        )?;
        next.trim().clone_into(&mut tip);
        if !is_full_sha(&tip) {
            return Err("git commit-tree did not return a commit".to_owned());
        }
        let files = merge_tree(dir, deadline, &tip, head)?.conflicts;
        if !files.is_empty() {
            return Ok(BaseMergeability::Ahead {
                number: *number,
                files,
            });
        }
    }
    Ok(BaseMergeability::Clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_replay_defers_a_head_until_its_conflicting_predecessor_leaves() {
        let dir = tempfile::tempdir().expect("repository");
        let path = dir.path();
        let deadline = Instant::now() + Duration::from_secs(20);
        let git = |args: &[&str]| checked_git(path, deadline, args).expect("git command");
        git(&["init", "--quiet"]);
        let commit = |content: &str| {
            std::fs::write(path.join("shared.txt"), content).expect("write file");
            git(&["add", "shared.txt"]);
            git(&["commit", "--quiet", "-m", content]);
            git(&["rev-parse", "HEAD"]).trim().to_owned()
        };
        let base = commit("original");
        let queued = commit("queued edit");
        git(&["checkout", "--quiet", "--detach", &base]);
        let candidate = commit("candidate edit");
        let check = replay(path, deadline, &base, &[(42, queued)], &candidate).expect("replay");
        assert_eq!(
            check.deferral().as_deref(),
            Some("deferred_queued_conflict:#42")
        );
        assert_eq!(
            check.detail().as_deref(),
            Some("deferred: conflicts with queued #42 (shared.txt)")
        );
        let after_removal =
            replay(path, deadline, &base, &[], &candidate).expect("replay empty queue");
        assert!(matches!(after_removal, BaseMergeability::Clean));
    }
}
