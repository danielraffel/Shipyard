//! `shipyard claim keep`, `kept`, `resume`, `retry` and `drop`: the process and git
//! work around [`crate::kept_repair`], which holds the decisions.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use chrono::Utc;

use super::super::CliFailure;
use super::{WRITE_TIMEOUT, fleet_gh, git_here, git_ok, repo_or_origin, run_tool};
use crate::claim_fence::{FenceIo, Read, Write as Post};
use crate::kept_repair::{
    Blocker, Git, KEEP_SCRATCH, KeepRequest, OWNER, Outcome, Record, SCRATCH, Store, finish,
    finish_current, keep_and_announce, over, read_pull, retry, scratch_lock, sha256,
};
use crate::process::run_output_with_input_until;

/// One git transfer may not hang longer than this.
const GIT_TIMEOUT: Duration = Duration::from_mins(10);
/// Longer than every git step of one `keep` together.
const KEEP_SCRATCH_AGE: Duration = Duration::from_hours(2);
/// How often `keep` tries a busy lock again, a second each time.
const LOCK_TRIES: u32 = 60;
/// Tracked hooks a push from a bare repository would not run.
const PUSH_HOOKS: [&str; 2] = [".githooks/pre-push", ".husky/pre-push"];

struct RealGit<'a> {
    store: &'a Store,
    /// The URL of a repository's remote.
    remote: &'a dyn Fn(&str) -> String,
}

fn git_until(command: &mut std::process::Command, what: &str) -> Result<String, String> {
    command.env("GIT_TERMINAL_PROMPT", "0");
    let output =
        crate::process::run_output_until(command, Instant::now() + GIT_TIMEOUT, what.to_owned())
            .map_err(|error| error.to_string())?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    }
    Err(format!(
        "{what}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

impl Git for RealGit<'_> {
    /// A repair that merged the default branch, in a partial clone: the clone lacks older
    /// file versions of that branch. So those commits stay out of the bundle, and only
    /// because the live branch has them: anyone who restores it can fetch them.
    /// The work is done beside the clone. In it, git searched every pack for each missing
    /// file, for minutes in a large repository, and its config is the lane's.
    fn bundle(
        &self,
        worktree: &Path,
        record: &Record,
        scratch: &Path,
        bundle: &Path,
    ) -> Result<(), String> {
        let objects = git_ok(git_here(worktree).args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ]))?;
        // The filter makes this one a partial clone too, so it is only a source of objects.
        let live = beside(&scratch.join("live.git"), &[&objects])?;
        let remote = (self.remote)(&record.repo);
        let fetch = |refs: &str, what: &str| {
            git_until(
                git_here(&live)
                    .args(["fetch", "--quiet", "--no-tags", "--filter=blob:none"])
                    .args([&remote, refs]),
                what,
            )
        };
        let main = fetch("HEAD:refs/kept/main", "git fetch the default branch");
        let live_objects = live.join("objects").to_string_lossy().into_owned();
        let whole = beside(&scratch.join("whole.git"), &[&objects, &live_objects])?;
        let git = |args: &[&str], what: &str| git_until(git_here(&whole).args(args), what);
        git(
            &["update-ref", "--no-deref", "HEAD", &record.commit],
            "git update-ref",
        )?;
        // Without an answer, the default branch as this clone last saw it: GitHub keeps that
        // history. The head the repair was made on is no such thing, because its author can
        // replace it, so it always goes into the bundle.
        let known = match &main {
            Ok(_) => Some(git_ok(
                git_here(&live).args(["rev-parse", "refs/kept/main"]),
            )?),
            Err(_) => match seen_default(worktree, &record.repo, &remote) {
                // It holds the pull request's head, so it is not what its name says.
                Some(seen) if is_ancestor(worktree, &record.base_head, &seen)? => None,
                seen => seen,
            },
        };
        let mut range = vec!["HEAD".to_owned()];
        range.extend(known.map(|commit| format!("^{commit}")));
        let range: Vec<&str> = range.iter().map(String::as_str).collect();
        let path = bundle.to_string_lossy();
        let write = || {
            git(
                &[&["bundle", "create", "--quiet", &path], &range[..]].concat(),
                "git bundle create",
            )?;
            git(
                &[&["rev-list", "--objects", "--no-object-names"], &range[..]].concat(),
                "git rev-list",
            )
        };
        // With the pull request's own commits, and the files of them that the clone lacks:
        // its author may replace them, and GitHub may drop them then.
        let needed = write().or_else(|error| {
            if let Err(why) = &main {
                return Err(format!(
                    "{error} (the default branch could not be read: {why})"
                ));
            }
            fetch_files(&whole, &range, &remote)?;
            write()
        })?;
        let held = objects_in(&whole, bundle)?;
        first_missing(&needed, &held).map_or(Ok(()), |object| {
            Err(format!("the bundle does not hold {object}"))
        })
    }

    fn head(&self, worktree: &Path) -> Result<String, String> {
        git_ok(git_here(worktree).args(["rev-parse", "--verify", "HEAD^{commit}"]))
    }

    fn descends(&self, worktree: &Path, base: &str, commit: &str) -> Result<bool, String> {
        is_ancestor(worktree, base, commit)
    }

    fn has_push_hook(&self, worktree: &Path, commit: &str) -> Result<bool, String> {
        git_ok(
            git_here(worktree)
                .args(["ls-tree", "--name-only", "--full-tree", commit, "--"])
                .args(PUSH_HOOKS),
        )
        .map(|found| !found.is_empty())
    }

    /// A fresh bare repository: the lane's worktree is gone by now.
    fn prepare(
        &self,
        record: &Record,
        bundle: &Path,
        branch: &str,
    ) -> Result<tempfile::TempDir, String> {
        check_bundle(record, bundle)?;
        let temp = tempfile::Builder::new()
            .prefix(SCRATCH)
            .tempdir_in(self.store.root())
            .map_err(|error| format!("no scratch repository: {error}"))?;
        let dir = temp.path();
        let git = |args: &[&str], what: &str| git_until(git_here(dir).args(args), what);
        git(&["init", "--quiet", "--bare"], "git init")?;
        git(
            &["remote", "add", "origin", &(self.remote)(&record.repo)],
            "git remote add",
        )?;
        git(
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--filter=blob:none",
                "origin",
                &format!("refs/heads/{branch}:refs/kept/base"),
            ],
            "git fetch the pull request branch",
        )?;
        let base = git(&["rev-parse", "refs/kept/base"], "git rev-parse")?;
        if base != record.base_head {
            return Err(format!(
                "{branch} is at {base}, not {}; nothing pushed",
                record.base_head
            ));
        }
        fetch_prerequisites(dir, bundle, "origin")?;
        git(
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                &bundle.to_string_lossy(),
                "HEAD:refs/kept/commit",
            ],
            "git fetch the kept bundle",
        )?;
        let commit = git(&["rev-parse", "refs/kept/commit"], "git rev-parse")?;
        if commit != record.commit || !is_ancestor(dir, &base, &commit)? {
            return Err(format!(
                "the bundle holds {commit}, not a descendant {} of {base}",
                record.commit
            ));
        }
        Ok(temp)
    }

    /// The lease is a guard, not a force: `prepare` proved that the commit
    /// descends from the recorded head, and with the lease git refuses the push
    /// when the branch is no longer there, moved or deleted.
    fn push(&self, scratch: &Path, record: &Record, branch: &str) -> Result<(), String> {
        git_until(
            crate::config::clear_repository_selecting_env(crate::supervised::git_push_supervised(
                scratch,
            ))
            .current_dir(scratch)
            .args([
                "push",
                "--quiet",
                &format!(
                    "--force-with-lease=refs/heads/{branch}:{}",
                    record.base_head
                ),
                "origin",
                &format!("refs/kept/commit:refs/heads/{branch}"),
            ]),
            "git push",
        )
        .map(drop)
    }

    fn remote_head(&self, scratch: &Path, branch: &str) -> Result<String, String> {
        let listed = git_until(
            git_here(scratch).args(["ls-remote", "origin", &format!("refs/heads/{branch}")]),
            "git ls-remote",
        )?;
        Ok(listed.split('\t').next().unwrap_or_default().to_owned())
    }
}

/// The default branch of `repo` as the clone at `worktree` last saw it, when `origin` is that repository.
fn seen_default(worktree: &Path, repo: &str, remote: &str) -> Option<String> {
    let origin = git_ok(git_here(worktree).args(["remote", "get-url", "origin"])).ok()?;
    let slug = crate::app::ship_cmd::git_repo_slug(worktree);
    if origin != remote && !slug.is_some_and(|slug| slug.eq_ignore_ascii_case(repo)) {
        return None;
    }
    let seen = |name: &str| {
        let commit = format!("refs/remotes/origin/{name}^{{commit}}");
        git_ok(git_here(worktree).args(["rev-parse", "--verify", "--quiet", &commit])).ok()
    };
    let named: Vec<String> = ["main", "master"].into_iter().filter_map(seen).collect();
    if named.is_empty() {
        return None;
    }
    // Which one is the default is not known here, and `origin/HEAD` is local: it may point to any
    // branch, also to the pull request's. So only what all of them hold is left out.
    let mut common = git_here(worktree);
    common.args(["merge-base", "--octopus"]).args(named);
    git_ok(common.args(seen("HEAD"))).ok()
}

/// An empty repository at `dir` that reads the objects of others, with no config of theirs.
fn beside(dir: &Path, objects: &[&str]) -> Result<PathBuf, String> {
    let failed = |error: std::io::Error| format!("{}: {error}", dir.display());
    std::fs::create_dir_all(dir).map_err(failed)?;
    git_until(
        git_here(dir).args(["init", "--quiet", "--bare"]),
        "git init",
    )?;
    // Quoted, as git reads a path with special characters.
    let quoted: Result<Vec<_>, _> = objects.iter().map(serde_json::to_string).collect();
    let list = quoted.map_err(|error| error.to_string())?.join("\n") + "\n";
    std::fs::write(dir.join("objects/info/alternates"), list).map_err(failed)?;
    Ok(dir.to_path_buf())
}

/// The first object of `git rev-list --objects` output that is not in `held`.
fn first_missing<'a>(needed: &'a str, held: &BTreeSet<String>) -> Option<&'a str> {
    needed
        .lines()
        .filter_map(|line| line.split(' ').next())
        .find(|object| !held.contains(*object))
}

/// The objects a bundle really holds, read back from its pack in the repository `dir`.
fn objects_in(dir: &Path, bundle: &Path) -> Result<BTreeSet<String>, String> {
    let bytes = std::fs::read(bundle).map_err(|error| format!("{}: {error}", bundle.display()))?;
    let header = bytes.windows(2).position(|pair| pair == b"\n\n");
    let header = header.ok_or_else(|| format!("{} has no pack", bundle.display()))?;
    let feed = |args: &[&str], input: &[u8]| {
        let until = Instant::now() + GIT_TIMEOUT;
        let what = format!("git {}", args[0]);
        run_output_with_input_until(git_here(dir).args(args), input, until, what.clone())
            .map_err(|error| error.to_string())
            .and_then(|output| {
                if output.status.success() {
                    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
                } else {
                    let why = String::from_utf8_lossy(&output.stderr);
                    Err(format!("{what}: {}", why.trim()))
                }
            })
    };
    let pack = feed(
        &["index-pack", "--stdin", "--fix-thin"],
        &bytes[header + 2..],
    )?;
    let name = pack.rsplit('\t').next().unwrap_or_default();
    let index = dir.join(format!("objects/pack/pack-{name}.idx"));
    let index = std::fs::read(&index).map_err(|error| format!("{}: {error}", index.display()))?;
    Ok(feed(&["show-index"], &index)?
        .lines()
        .filter_map(|line| line.split(' ').nth(1).map(str::to_owned))
        .collect())
}

/// Fetch from `remote` the commits that the bundle builds on and `dir` lacks. No filter: a
/// full clone must stay full. Returns every commit the bundle builds on.
fn fetch_prerequisites(dir: &Path, bundle: &Path, remote: &str) -> Result<Vec<String>, String> {
    let bytes = std::fs::read(bundle).map_err(|error| format!("{}: {error}", bundle.display()))?;
    let mut commits = Vec::new();
    // The header is text and ends at the first empty line; `-<commit> <subject>` is one of these.
    for line in bytes.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            break;
        }
        let Some(commit) = line.strip_prefix(b"-") else {
            continue;
        };
        let commit = commit
            .split(|byte| *byte == b' ')
            .next()
            .unwrap_or_default();
        if !matches!(commit.len(), 40 | 64) || !commit.iter().all(u8::is_ascii_hexdigit) {
            return Err(format!("{} has an unreadable header", bundle.display()));
        }
        let commit = String::from_utf8_lossy(commit).into_owned();
        let has = git_until(
            git_here(dir).env("GIT_NO_LAZY_FETCH", "1").args([
                "cat-file",
                "-e",
                &format!("{commit}^{{commit}}"),
            ]),
            "git cat-file",
        );
        if has.is_err() {
            git_until(
                git_here(dir).args(["fetch", "--quiet", "--no-tags", remote, &commit]),
                "git fetch what the kept commit builds on",
            )?;
        }
        commits.push(commit);
    }
    Ok(commits)
}

/// Fetch from `remote` the files of the commits in `range` that `dir` lacks: the own remote of a
/// partial clone may be a fork that does not have them. Each round can uncover a level of folders.
fn fetch_files(dir: &Path, range: &[&str], remote: &str) -> Result<(), String> {
    let mut before = String::new();
    loop {
        let listed = git_until(
            git_here(dir)
                .env("GIT_NO_LAZY_FETCH", "1")
                .args(["rev-list", "--objects", "--missing=print"])
                .args(range),
            "git rev-list",
        )?;
        let missing: Vec<_> = listed.lines().filter_map(|l| l.strip_prefix('?')).collect();
        let missing = missing.join("\n");
        if missing.is_empty() {
            return Ok(());
        }
        if missing == before {
            return Err(format!(
                "{remote} does not send the files of {}",
                range.join(" ")
            ));
        }
        let until = Instant::now() + GIT_TIMEOUT;
        let what = "git fetch the files the kept commit builds on".to_owned();
        let output = run_output_with_input_until(
            git_here(dir)
                .env("GIT_TERMINAL_PROMPT", "0")
                .args(["fetch", "--quiet", "--no-tags", "--no-write-fetch-head"])
                .args(["--stdin", remote]),
            missing.as_bytes(),
            until,
            what.clone(),
        )
        .map_err(|error| error.to_string())?;
        if !output.status.success() {
            let why = String::from_utf8_lossy(&output.stderr);
            return Err(format!("{what}: {}", why.trim()));
        }
        before = missing;
    }
}

fn check_bundle(record: &Record, bundle: &Path) -> Result<(), String> {
    let bytes = std::fs::read(bundle).map_err(|error| format!("{}: {error}", bundle.display()))?;
    if sha256(&bytes) == record.bundle_sha256 {
        Ok(())
    } else {
        Err(format!("{} does not match its record", bundle.display()))
    }
}

fn is_ancestor(dir: &Path, base: &str, commit: &str) -> Result<bool, String> {
    let output = crate::process::run_output_until(
        git_here(dir).args(["merge-base", "--is-ancestor", base, commit]),
        Instant::now() + GIT_TIMEOUT,
        "git merge-base".to_owned(),
    )
    .map_err(|error| error.to_string())?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
    }
}

pub(super) fn github_remote(repo: &str) -> String {
    format!("git@github.com:{repo}.git")
}

pub(super) fn read_github(
    repo: &str,
    args: &[String],
    timeout: Duration,
) -> Result<String, String> {
    fleet_gh(repo, args, None, timeout)
}

pub(super) fn write_comment(repo: &str, args: &[String]) -> Result<String, String> {
    run_tool("ghapp", repo, args, true, WRITE_TIMEOUT).map_err(|error| error.text)
}

fn failed(text: impl std::fmt::Display) -> CliFailure {
    CliFailure::new(1, text.to_string())
}

pub(super) struct KeepArgs {
    pub(super) pr: u64,
    pub(super) repo: Option<String>,
    pub(super) base_head: String,
    pub(super) blocker: String,
    pub(super) gate: String,
}

pub(super) fn keep_command<W: Write>(
    args: KeepArgs,
    cwd: &Path,
    state_dir: &Path,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let usage = |text: &str| CliFailure::new(2, text);
    let repo = repo_or_origin(cwd, args.repo)?;
    if args.base_head.len() != 40 || !args.base_head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(usage("--base-head must be a 40-hex SHA"));
    }
    if args.gate.trim().is_empty() || args.gate.chars().any(char::is_control) {
        return Err(usage("--gate must be a non-empty single line"));
    }
    let store = Store::new(state_dir);
    let git = RealGit {
        store: &store,
        remote: &github_remote,
    };
    let request = KeepRequest {
        repo: &repo,
        pr: args.pr,
        base_head: &args.base_head.to_ascii_lowercase(),
        blocker: Blocker::parse(&args.blocker).ok_or_else(|| usage("unknown --blocker"))?,
        gate: args.gate.trim(),
    };
    let clock = &Utc::now;
    let kept = keep_and_announce(
        &store,
        &git,
        &write_comment,
        cwd,
        &request,
        clock,
        LOCK_TRIES,
    )
    .map_err(|error| failed(format!("claim keep refused: {error}")))?;
    let Some((record, announced)) = kept else {
        writeln!(
            stdout,
            "nothing to keep: HEAD is the head of {repo}#{}",
            args.pr
        )
        .map_err(failed)?;
        return Ok(ExitCode::SUCCESS);
    };
    writeln!(
        stdout,
        "kept {} for {repo}#{}: {}",
        record.commit,
        record.pr,
        store.bundle(&record).display()
    )
    .map_err(failed)?;
    if let Err(error) = announced {
        eprintln!(
            "claim keep: the commit is kept, but NOT ANNOUNCED on {repo}#{} ({error}); other \
             repairers cannot see it. Run the same command again to announce it.",
            record.pr
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// Print what is kept. Exit 0 when something is, 1 when nothing is, so a
/// caller can ask before it escalates a pull request. A commit the pull request
/// carries by now is not kept: its record ends here. One GitHub cannot answer
/// for still is.
pub(super) fn kept_command<W: Write>(
    pr: Option<u64>,
    repo: Option<&str>,
    state_dir: &Path,
    (read, write): (Read<'_>, Post<'_>),
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let store = Store::new(state_dir);
    let (mut records, errors) = store.all();
    for error in &errors {
        eprintln!("claim kept: unreadable record: {error}");
    }
    records.retain(|record| {
        pr.is_none_or(|pr| record.pr == pr)
            && repo.is_none_or(|repo| record.repo.eq_ignore_ascii_case(repo))
    });
    let mut rows = Vec::new();
    for mut record in records {
        let label = format!("{}#{} {}", record.repo, record.pr, record.commit);
        let now = Utc::now();
        match read_pull(read, &record.repo, record.pr)
            .and_then(|pull| over(read, &record, &pull, now))
        {
            Ok(Some(why)) => {
                let ended = store
                    .lock()
                    .and_then(|_lock| finish_current(&store, write, &record, why));
                let replaced = match ended {
                    Ok(true) => {
                        eprintln!("claim kept: {label} ended: {why}");
                        false
                    }
                    Ok(false) => {
                        let Some(current) = store.of(&record.repo, record.pr).into_iter().next()
                        else {
                            continue;
                        };
                        record = current;
                        true
                    }
                    Err(error) => {
                        eprintln!("claim kept: {label} is over ({why}), but: {error}");
                        false
                    }
                };
                if !replaced {
                    continue;
                }
            }
            Ok(None) => {}
            Err(error) => eprintln!("claim kept: {label} still counts as kept: {error}"),
        }
        let mut row = serde_json::to_value(&record).unwrap_or_default();
        row["bundle"] = store.bundle(&record).to_string_lossy().into_owned().into();
        rows.push(row);
    }
    let text = serde_json::to_string_pretty(&rows).map_err(failed)?;
    writeln!(stdout, "{text}").map_err(failed)?;
    if !errors.is_empty() {
        return Ok(ExitCode::from(2));
    }
    Ok(if rows.is_empty() {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

/// Bring the kept commit into this worktree. A worktree already on a newer
/// pull request head is left for the lane to merge: it has to test the result.
pub(super) fn resume_command<W: Write>(
    pr: u64,
    repo: Option<String>,
    cwd: &Path,
    state_dir: &Path,
    remote: &dyn Fn(&str) -> String,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let repo = repo_or_origin(cwd, repo)?;
    let store = Store::new(state_dir);
    let record = store
        .of(&repo, pr)
        .into_iter()
        .next()
        .ok_or_else(|| failed(format!("nothing is kept for {repo}#{pr}")))?;
    let bundle = store.bundle(&record);
    let refused = |error: String| failed(format!("claim resume: {error}"));
    check_bundle(&record, &bundle).map_err(refused)?;
    // From the repository of the pull request: `origin` may be a fork that lags behind it.
    let remote = remote(&record.repo);
    for commit in fetch_prerequisites(cwd, &bundle, &remote).map_err(refused)? {
        fetch_files(cwd, &["--no-walk", &commit], &remote).map_err(refused)?;
    }
    git_until(
        git_here(cwd)
            .args(["fetch", "--quiet", "--no-tags"])
            .arg(&bundle)
            .arg("HEAD"),
        "git fetch the kept bundle",
    )
    .map_err(refused)?;
    let head = git_ok(git_here(cwd).args(["rev-parse", "HEAD"])).map_err(refused)?;
    let commit = &record.commit;
    let next = if is_ancestor(cwd, &head, commit).map_err(refused)? {
        git_ok(git_here(cwd).args(["merge", "--quiet", "--ff-only", commit])).map_err(refused)?;
        "HEAD is the kept commit; run what it still needs, then push"
    } else {
        "HEAD is not an ancestor: run `git merge` with this commit, test the result, then push"
    };
    writeln!(
        stdout,
        "kept commit {commit}\nstarted from {}\nstill needs: {}\n{next}",
        record.base_head,
        record.missing()
    )
    .map_err(failed)?;
    Ok(ExitCode::SUCCESS)
}

/// Retry every kept commit that is due, newest first per pull request.
pub(super) fn retry_command<W: Write>(
    state_dir: &Path,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let store = Store::new(state_dir);
    if !store.root().is_dir() {
        return Ok(ExitCode::SUCCESS);
    }
    let _lock = match store.lock() {
        Ok(lock) => lock,
        Err(error) => {
            writeln!(stdout, "kept-repairs skipped=busy ({error})").map_err(failed)?;
            return Ok(ExitCode::SUCCESS);
        }
    };
    // What a killed pass left behind.
    for entry in std::fs::read_dir(store.root()).map_err(failed)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let old = || {
            let changed = entry.metadata().and_then(|data| data.modified()).ok();
            changed.and_then(|at| at.elapsed().ok()) > Some(KEEP_SCRATCH_AGE)
                && scratch_lock(&entry.path()).is_ok()
        };
        if name.starts_with(SCRATCH) || (name.starts_with(KEEP_SCRATCH) && old()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    let git = RealGit {
        store: &store,
        remote: &github_remote,
    };
    let (records, errors) = store.all();
    let mut seen = std::collections::BTreeSet::new();
    let (mut pushed, mut finished, mut resume, mut deferred) = (0, 0, 0, 0);
    for mut record in records {
        // An older commit for the same pull request waits behind the newest.
        if !seen.insert((record.repo.to_ascii_lowercase(), record.pr)) {
            continue;
        }
        let started = Instant::now();
        let elapsed = || started.elapsed();
        let io = FenceIo {
            read: &read_github,
            sleep: &std::thread::sleep,
            elapsed: &elapsed,
            now: Utc::now(),
        };
        let outcome = retry(&store, &git, &io, &write_comment, &mut record);
        let (count, what) = match outcome {
            Outcome::Waiting => continue,
            Outcome::Pushed => (&mut pushed, "pushed".to_owned()),
            Outcome::Finished(why) => (&mut finished, format!("finished ({why})")),
            Outcome::Resume(why) => (&mut resume, format!("needs a repair lane ({why})")),
            Outcome::Deferred(why) => (&mut deferred, format!("kept, will retry ({why})")),
        };
        *count += 1;
        let what = what.split_whitespace().collect::<Vec<_>>().join(" ");
        writeln!(
            stdout,
            "kept-repair {}#{} {} {what}",
            record.repo, record.pr, record.commit
        )
        .map_err(failed)?;
    }
    for error in &errors {
        writeln!(stdout, "kept-repair ERROR unreadable record {error}").map_err(failed)?;
    }
    let kept = store.all().0.len();
    if kept + pushed + finished + errors.len() > 0 {
        writeln!(
            stdout,
            "kept-repairs kept={kept} pushed={pushed} finished={finished} resume={resume} \
             deferred={deferred} unreadable={}",
            errors.len()
        )
        .map_err(failed)?;
    }
    Ok(ExitCode::SUCCESS)
}

/// Stop keeping every commit of one pull request, because someone decided that
/// none is wanted. A release that cannot be posted, as on a locked pull request,
/// is reported and does not stop it.
pub(super) fn drop_command<W: Write>(
    pr: u64,
    repo: &str,
    state_dir: &Path,
    write: Post<'_>,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let store = Store::new(state_dir);
    let refused = |error: String| failed(format!("claim drop: {error}"));
    let _lock = store.lock().map_err(refused)?;
    let records = store.of(repo, pr);
    if records.is_empty() {
        return Err(failed(format!("nothing is kept for {repo}#{pr}")));
    }
    for mut record in records {
        if let Err(error) = finish(&store, write, &mut record, "it was dropped") {
            eprintln!(
                "claim drop: the release of {OWNER} on {repo}#{pr} was not posted ({error}); \
                 the steward asks for {} until someone posts it",
                record.commit
            );
            store.remove(&record).map_err(refused)?;
        }
        writeln!(stdout, "dropped {} for {repo}#{pr}", record.commit).map_err(failed)?;
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests;
