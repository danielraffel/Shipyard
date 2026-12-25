use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Output};
use std::time::Instant;

use super::replay_cache::{GitFailure, ReplayCache, last_words};
use super::{GitHubActions, ObservedPr, Value, is_full_sha, observation::gh_json};

struct Snapshot {
    base: String,
    ahead: Vec<(u64, String)>,
    cached: BaseMergeability,
    /// GitHub reports the head mergeable and ready, but its test merge is on
    /// an older base. GitHub can leave that stale for hours after the base
    /// moves, so the live base is checked by replaying the merge locally.
    stale_test_merge: bool,
}

impl Snapshot {
    /// Whether GitHub's cached answer must be confirmed by a local replay:
    /// queued heads sit ahead of this one, or GitHub's test merge is stale.
    fn needs_replay(&self) -> bool {
        !matches!(self.cached, BaseMergeability::Conflict)
            && (!self.ahead.is_empty() || self.stale_test_merge)
    }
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

/// `owner` and `name`, both safe as a path component.
pub(super) fn split_slug(repo: &str) -> Result<(&str, &str), String> {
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
    Ok((owner, name))
}

pub(super) fn read(
    actions: &GitHubActions,
    cache: Option<&ReplayCache>,
    repo: &str,
    base: &str,
    pr: &ObservedPr,
) -> Result<BaseMergeability, String> {
    let (owner, name) = split_slug(repo)?;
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
    let number = pr.fact.number;
    let head = pr.fact.head_sha.as_str();
    let Some(live) = snapshot(&value, base, number, head)? else {
        return Ok(BaseMergeability::Pending);
    };
    if !live.needs_replay() {
        return Ok(live.cached);
    }
    let result = if let Some(cache) = cache {
        cache.replay(&live.base, &live.ahead, head)?
    } else {
        // An audit has no state directory to keep a clone in.
        let dir = tempfile::tempdir().map_err(|error| format!("queue merge tree: {error}"))?;
        ReplayCache::new(dir.path(), repo, None)?.replay(&live.base, &live.ahead, head)?
    };
    let confirmation = gh_json(&actions, &args, "queue mergeability confirmation")?;
    if snapshot(&confirmation, base, number, head)?.is_none_or(|next| next.base != live.base)
        || confirmation.pointer("/data/repository/mergeQueue")
            != value.pointer("/data/repository/mergeQueue")
    {
        return Ok(BaseMergeability::Pending);
    }
    Ok(result)
}

fn snapshot(
    value: &Value,
    base: &str,
    number: u64,
    head_sha: &str,
) -> Result<Option<Snapshot>, String> {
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
    if live["number"].as_u64() != Some(number)
        || live["state"].as_str() != Some("OPEN")
        || live["isDraft"].as_bool() != Some(false)
        || live["baseRefName"].as_str() != Some(base)
        || live["headRefOid"].as_str() != Some(head_sha)
    {
        return Ok(None);
    }
    let Some(ahead) = queue_heads(&repo["mergeQueue"]["entries"], number) else {
        return Ok(None);
    };
    let mergeable = live["mergeable"].as_str();
    let state = live["mergeStateStatus"].as_str();
    // GitHub can still report MERGEABLE and return a test merge for an older
    // base. The test merge's parents bind the result to the live base and head.
    // The test merge's first parent is the base GitHub merged against.
    let test_merge_base = live
        .pointer("/potentialMergeCommit/parents/nodes")
        .and_then(Value::as_array)
        .and_then(|parents| {
            let [first, second] = parents.as_slice() else {
                return None;
            };
            (second["oid"].as_str() == Some(head_sha))
                .then(|| first["oid"].as_str())
                .flatten()
        });
    let ready = mergeable == Some("MERGEABLE")
        && state.is_some_and(|state| {
            state == "BLOCKED" || crate::auto_arm::merge_state_is_arm_ready(state)
        });
    let mut stale_test_merge = false;
    let cached = if mergeable == Some("CONFLICTING") || state == Some("DIRTY") {
        BaseMergeability::Conflict
    } else if ready && test_merge_base == Some(base_sha) {
        BaseMergeability::Clean
    } else {
        stale_test_merge = ready && test_merge_base.is_some_and(is_full_sha);
        BaseMergeability::Pending
    };
    Ok(Some(Snapshot {
        base: base_sha.to_owned(),
        ahead,
        cached,
        stale_test_merge,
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

fn run_git(dir: &Path, deadline: Instant, args: &[&str]) -> Result<Output, GitFailure> {
    let started = Instant::now();
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .args(["--no-replace-objects", "-c", "maintenance.auto=false"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        // A damaged clone must not be mistaken for a repository above it.
        .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap_or(dir))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env("GIT_AUTHOR_NAME", "Shipyard")
        .env("GIT_AUTHOR_EMAIL", "shipyard@example.invalid")
        .env("GIT_COMMITTER_NAME", "Shipyard")
        .env("GIT_COMMITTER_EMAIL", "shipyard@example.invalid");
    let label = format!("queue merge tree git {}", args[0]);
    crate::process::run_output_until(&mut command, deadline, label).map_err(|error| {
        let (timed_out, stderr) = match &error {
            crate::process::BoundedOutputError::TimedOut { stderr, .. } => {
                (true, last_words(stderr))
            }
            _ => (false, String::new()),
        };
        GitFailure {
            text: format!(
                "{error} after {:.1} s{stderr}",
                started.elapsed().as_secs_f32()
            ),
            timed_out,
        }
    })
}

pub(super) fn checked_git(
    dir: &Path,
    deadline: Instant,
    args: &[&str],
) -> Result<String, GitFailure> {
    let started = Instant::now();
    let output = run_git(dir, deadline, args)?;
    // Git can work around a damaged pack: it complains and exits with 0.
    let complaint = output.stderr.starts_with(b"error: ")
        || output.stderr.windows(8).any(|part| part == b"\nerror: ");
    if complaint || !output.status.success() {
        return Err(format!(
            "queue merge tree git {} {} after {:.1} s{}",
            args[0],
            output.status,
            started.elapsed().as_secs_f32(),
            last_words(&output.stderr)
        )
        .into());
    }
    String::from_utf8(output.stdout)
        .map_err(|error| format!("queue merge tree git {}: {error}", args[0]).into())
}

struct MergeTree {
    tree: String,
    conflicts: Vec<String>,
}

fn merge_tree(
    dir: &Path,
    deadline: Instant,
    left: &str,
    right: &str,
) -> Result<MergeTree, GitFailure> {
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
    if !matches!(output.status.code(), Some(0 | 1)) {
        return Err(format!(
            "queue merge tree git merge-tree {}{}",
            output.status,
            last_words(&output.stderr)
        )
        .into());
    }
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
        _ => Err(format!("git merge-tree exited {}", output.status).into()),
    }
}

pub(super) fn replay(
    dir: &Path,
    deadline: Instant,
    base: &str,
    ahead: &[(u64, String)],
    head: &str,
) -> Result<BaseMergeability, GitFailure> {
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
            return Err("git commit-tree did not return a commit".into());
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
    use std::time::Duration;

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

    const LIVE: &str = "0385a4d7d9f98161a533068739fb6d86d24210d2";
    const OLD: &str = "98f7f2f58f1c029a8fce3ab7284372e9f43a1454";
    const HEAD: &str = "ca2f4b19a07485f7535b5002ac174912200878f3";

    /// The live read of pulp#13800 on 2026-12-16: main had moved 21 commits
    /// past the base of GitHub's test merge, which GitHub had not recomputed.
    fn live_read(mergeable: &str, state: &str, merge_base: &str) -> Value {
        serde_json::json!({"data": {"repository": {
            "ref": {"target": {"oid": LIVE}},
            "mergeQueue": {"entries": {"pageInfo": {"hasNextPage": false}, "nodes": []}},
            "pullRequest": {
                "number": 13800, "state": "OPEN", "isDraft": false,
                "baseRefName": "main", "headRefOid": HEAD,
                "mergeable": mergeable, "mergeStateStatus": state,
                "potentialMergeCommit": {"parents": {"nodes": [
                    {"oid": merge_base}, {"oid": HEAD}
                ]}}
            }
        }}})
    }

    #[test]
    fn a_test_merge_on_an_older_base_is_replayed_against_the_live_base() {
        let live = snapshot(&live_read("MERGEABLE", "CLEAN", OLD), "main", 13800, HEAD)
            .expect("read")
            .expect("snapshot");
        assert!(matches!(live.cached, BaseMergeability::Pending));
        assert!(live.stale_test_merge);
        assert!(live.ahead.is_empty());
        assert!(
            live.needs_replay(),
            "a stale test merge must not wait forever"
        );
    }

    #[test]
    fn a_current_test_merge_is_clean_without_a_replay() {
        let live = snapshot(&live_read("MERGEABLE", "CLEAN", LIVE), "main", 13800, HEAD)
            .expect("read")
            .expect("snapshot");
        assert!(matches!(live.cached, BaseMergeability::Clean));
        assert!(!live.needs_replay());
    }

    #[test]
    fn a_stale_test_merge_that_github_does_not_call_mergeable_stays_pending() {
        for (mergeable, state) in [("UNKNOWN", "UNKNOWN"), ("MERGEABLE", "UNKNOWN")] {
            let live = snapshot(&live_read(mergeable, state, OLD), "main", 13800, HEAD)
                .expect("read")
                .expect("snapshot");
            assert!(matches!(live.cached, BaseMergeability::Pending));
            assert!(!live.needs_replay(), "{mergeable} {state}");
        }
        let conflict = snapshot(&live_read("CONFLICTING", "DIRTY", OLD), "main", 13800, HEAD)
            .expect("read")
            .expect("snapshot");
        assert!(matches!(conflict.cached, BaseMergeability::Conflict));
        assert!(!conflict.needs_replay());
    }

    #[test]
    fn the_replay_of_a_stale_test_merge_reports_a_conflict_on_the_live_base() {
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
        let old = commit("original");
        let live = commit("main moved");
        git(&["checkout", "--quiet", "--detach", &old]);
        let head = commit("pr edit");
        // GitHub's stale test merge (old + head) is clean; the live base is not.
        assert!(matches!(
            replay(path, deadline, &old, &[], &head).expect("old"),
            BaseMergeability::Clean
        ));
        assert!(matches!(
            replay(path, deadline, &live, &[], &head).expect("live"),
            BaseMergeability::Conflict
        ));
        // A head that merges cleanly into the live base is admitted.
        std::fs::write(path.join("other.txt"), "x").expect("write file");
        git(&["checkout", "--quiet", "--detach", &live]);
        git(&["add", "other.txt"]);
        git(&["commit", "--quiet", "-m", "unrelated"]);
        let clean_head = git(&["rev-parse", "HEAD"]).trim().to_owned();
        let newer = {
            git(&["checkout", "--quiet", "--detach", &live]);
            std::fs::write(path.join("third.txt"), "y").expect("write file");
            git(&["add", "third.txt"]);
            git(&["commit", "--quiet", "-m", "main moved again"]);
            git(&["rev-parse", "HEAD"]).trim().to_owned()
        };
        assert!(matches!(
            replay(path, deadline, &newer, &[], &clean_head).expect("clean"),
            BaseMergeability::Clean
        ));
        // A replay that cannot read the base is an error, which the caller
        // reports as waiting_base_mergeability: never Clean.
        let missing = "1111111111111111111111111111111111111111";
        assert!(replay(path, deadline, missing, &[], &clean_head).is_err());
    }
}
