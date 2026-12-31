//! Kept repairs: the commit survives its lane, and the next lane gets it.
#![cfg(unix)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use chrono::{DateTime, Duration as ChronoDuration};

use super::*;
use crate::kept_repair::{OWNER, prepare_keep, publish};

mod finish;

const REPO: &str = "danielraffel/fleet-handbook";
const PR: u64 = 929;
const NOT_PROTECTED: &str = "ghapp exited: gh: Branch not protected (HTTP 404)";

fn git(dir: &Path, args: &[&str]) -> String {
    let output = git_here(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn commit(dir: &Path, file: &str) -> String {
    let path = dir.join(file);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    std::fs::write(path, file).expect("write");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", file]);
    git(dir, &["rev-parse", "HEAD"])
}

/// Two commits, each with another version of `file`.
fn two_versions(dir: &Path, file: &str) {
    for text in ["first", "second"] {
        std::fs::write(dir.join(file), text).expect("write");
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", text]);
    }
}

/// Store `HEAD` of `lane` without announcing it.
fn keep(
    store: &Store,
    git: &dyn Git,
    lane: &Path,
    request: &KeepRequest<'_>,
    now: DateTime<Utc>,
) -> Result<Option<Record>, String> {
    prepare_keep(store, git, lane, request, now)?
        .map(|prepared| publish(store, git, lane, prepared))
        .transpose()
}

/// A pull request on a local remote, and what GitHub answers about it.
struct World {
    temp: tempfile::TempDir,
    base: String,
    /// Fields on top of an open pull request.
    pull: serde_json::Value,
    /// What they become during the checks.
    late: Option<serde_json::Value>,
    /// The answer of the classic-protection read.
    classic: Result<String, String>,
    /// Every read fails with this.
    outage: Option<String>,
    listed: String,
    labels: String,
    comments: String,
    reviews: String,
    /// The head gets an approval when the clock reaches this.
    approved_at: Duration,
    statuses: String,
    runs: String,
    /// The clock, which every read moves by three seconds.
    clock: Cell<Duration>,
    posted: RefCell<Vec<String>>,
}

impl World {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("temp");
        let init = ["init", "-q", "--bare", "-b", "main", "remote.git"];
        git(temp.path(), &init);
        let remote = temp.path().join("remote.git");
        git(&remote, &["config", "uploadpack.allowFilter", "true"]);
        let lane = temp.path().join("lane");
        git(temp.path(), &["init", "-q", "-b", "main", "lane"]);
        commit(&lane, "one");
        git(&lane, &["checkout", "-q", "-b", "fix"]);
        let base = commit(&lane, "two");
        let url = format!("file://{}", temp.path().join("remote.git").display());
        git(&lane, &["remote", "add", "origin", &url]);
        git(&lane, &["push", "-q", "origin", "main", "fix"]);
        Self {
            temp,
            base,
            pull: serde_json::json!({}),
            late: None,
            classic: Err(NOT_PROTECTED.to_owned()),
            outage: None,
            listed: PR.to_string(),
            labels: String::new(),
            comments: String::new(),
            reviews: String::new(),
            approved_at: Duration::MAX,
            statuses: String::new(),
            runs: String::new(),
            clock: Cell::default(),
            posted: RefCell::default(),
        }
    }

    fn lane(&self) -> PathBuf {
        self.temp.path().join("lane")
    }

    fn remote(&self) -> PathBuf {
        self.temp.path().join("remote.git")
    }

    /// Another worktree on the pull request branch, as the next lane has.
    fn next_lane(&self) -> PathBuf {
        let url = self.remote().display().to_string();
        git(
            self.temp.path(),
            &["clone", "-q", "-b", "fix", &url, "next"],
        );
        self.temp.path().join("next")
    }

    /// A clone that has only the files it checks out.
    fn partial_clone(&self, name: &str) -> PathBuf {
        let url = format!("file://{}", self.remote().display());
        let args = ["clone", "-q", "--filter=blob:none", "-b", "fix", &url, name];
        git(self.temp.path(), &args);
        self.temp.path().join(name)
    }

    fn state(&self) -> PathBuf {
        self.temp.path().join("state")
    }

    /// GitHub's answers about the remote as it is now, with `pull` fields on
    /// top of an open pull request.
    fn github(&self, args: &[String], pull: &serde_json::Value) -> Result<String, String> {
        let head = git(&self.remote(), &["rev-parse", "refs/heads/fix"]);
        if args[1].contains("/pulls/") {
            let mut answer = serde_json::json!({
                "state": "open", "draft": false, "base": {"ref": "main"},
                "user": {"login": "the-author"},
                "head": {"sha": head, "ref": "fix", "repo": {"full_name": REPO}},
            });
            for (key, value) in pull.as_object().expect("fields") {
                answer[key] = value.clone();
            }
            return Ok(answer.to_string());
        }
        let commit = args[1].split("/compare/").nth(1).expect("compare");
        let commit = commit.split("...").next().expect("base");
        match is_ancestor(&self.remote(), commit, &head) {
            Ok(true) => Ok("ahead".to_owned()),
            Ok(false) => Ok("diverged".to_owned()),
            Err(_) => Err("ghapp exited: gh: Not Found (HTTP 404)".to_owned()),
        }
    }

    fn live_head(&self) -> String {
        git(&self.remote(), &["rev-parse", "refs/heads/fix"])
    }

    fn read(&self, args: &[String]) -> Result<String, String> {
        self.clock.set(self.clock.get() + Duration::from_secs(3));
        if let Some(error) = &self.outage {
            return Err(error.clone());
        }
        let path = args.iter().find(|arg| arg.starts_with("repos/"));
        let path = path.expect("a path");
        Ok(if path.contains("/protection/") {
            return self.classic.clone();
        } else if path.contains("/pulls?") {
            self.listed.clone()
        } else if path.contains("/comments") && self.clock.get() >= self.approved_at {
            verdict("APPROVE", &self.base, "10:00")
        } else if path.contains("/comments") {
            self.comments.clone()
        } else if path.contains("/reviews") {
            self.reviews.clone()
        } else if path.contains("/labels") {
            self.labels.clone()
        } else if path.contains("/pulls/") || path.contains("/compare/") {
            let late = self
                .late
                .as_ref()
                .filter(|_| self.clock.get().as_secs() > 3);
            return self.github(args, late.unwrap_or(&self.pull));
        } else if path.contains("/rules/branches/") {
            "ci-required\nreview-verdict".to_owned()
        } else if let Some((_, commit)) = path.rsplit_once("/commits/")
            && !commit.contains('/')
        {
            git(&self.remote(), &["rev-parse", &format!("{commit}^@")])
        } else if path.contains("/status?") {
            self.statuses.clone()
        } else {
            assert!(path.contains("/check-runs?"), "{path}");
            self.runs.clone()
        })
    }

    fn with_git<T>(&self, run: impl FnOnce(&Store, &RealGit<'_>) -> T) -> T {
        let store = self.store();
        let remote = |_: &str| format!("file://{}", self.remote().display());
        let git = RealGit {
            store: &store,
            remote: &remote,
        };
        run(&store, &git)
    }

    /// The same with something that happens while the bundle is made.
    fn during<T>(&self, meanwhile: &dyn Fn(), run: impl FnOnce(&RealGit<'_>) -> T) -> T {
        let remote = |_: &str| {
            meanwhile();
            format!("file://{}", self.remote().display())
        };
        let (store, remote) = (&self.store(), &remote);
        run(&RealGit { store, remote })
    }

    fn retry_at(&self, at: DateTime<Utc>) -> Outcome {
        let read = |_: &str, args: &[String], _: Duration| self.read(args);
        let write = |_: &str, args: &[String]| {
            self.posted.borrow_mut().push(args[3].clone());
            Ok(String::new())
        };
        let io = FenceIo {
            read: &read,
            sleep: &|time| self.clock.set(self.clock.get() + time),
            elapsed: &|| self.clock.get(),
            now: at,
        };
        self.with_git(|store, git| {
            let mut record = store.of(REPO, PR).remove(0);
            retry(store, git, &io, &write, &mut record)
        })
    }

    /// Run `script` as a hook of the remote.
    fn hook(&self, name: &str, script: &str) -> PathBuf {
        let hook = self.remote().join("hooks").join(name);
        std::fs::create_dir_all(hook.parent().expect("hooks")).expect("dir");
        crate::test_support::write_executable_script(&hook, &format!("#!/bin/sh\n{script}\n"));
        hook
    }

    /// One retry pushes, or says `why_not` and leaves the pull request alone.
    fn retry_pushes_unless(&self, why_not: &str, case: &str) {
        let outcome = self.retry_at(now());
        if why_not.is_empty() {
            assert_eq!(outcome, Outcome::Pushed, "{case}");
            return;
        }
        assert!(
            matches!(&outcome, Outcome::Deferred(why) if why.contains(why_not)),
            "{case}: {outcome:?}"
        );
        assert_eq!(self.live_head(), self.base, "{case}");
        assert!(!self.claimed(), "{case}");
    }

    /// Whether this host ever claimed the pull request for its push.
    fn claimed(&self) -> bool {
        let posted = self.posted.borrow();
        posted.iter().any(|body| body.contains("repair-claim: "))
    }

    /// `claim kept` for the pull request, and what it posted.
    fn kept(&self, pull: &serde_json::Value) -> (ExitCode, Vec<String>) {
        let (code, posted, _) = self.kept_rows(pull);
        (code, posted)
    }

    /// The same with the rows it listed.
    fn kept_rows(
        &self,
        pull: &serde_json::Value,
    ) -> (ExitCode, Vec<String>, Vec<serde_json::Value>) {
        let posted = RefCell::new(Vec::new());
        let read = |_: &str, args: &[String], _: Duration| self.github(args, pull);
        let write = |_: &str, args: &[String]| {
            posted.borrow_mut().push(args[3].clone());
            Ok(String::new())
        };
        let github: (Read<'_>, Post<'_>) = (&read, &write);
        let mut out = Vec::new();
        let code = kept_command(Some(PR), Some(REPO), true, &self.state(), github, &mut out)
            .expect("listed");
        let rows = serde_json::from_slice(&out).expect("rows");
        (code, posted.into_inner(), rows)
    }

    /// `claim resume` in the worktree `lane`.
    fn resume(&self, lane: &Path, out: &mut Vec<u8>) {
        let remote = |_: &str| format!("file://{}", self.remote().display());
        let repo = Some(REPO.to_owned());
        resume_command(PR, repo, lane, &self.state(), &remote, out).expect("resumed");
    }

    fn store(&self) -> Store {
        Store::new(&self.state())
    }

    /// Keep the lane's HEAD, then delete the lane as the runner does.
    fn keep(&self, blocker: Blocker) -> Record {
        self.keep_from(&self.lane(), blocker, "97 tests and autoreview passed")
    }

    fn request<'a>(&'a self, gate: &'a str) -> KeepRequest<'a> {
        KeepRequest {
            repo: REPO,
            pr: PR,
            base_head: &self.base,
            blocker: Blocker::NeedsHost,
            gate,
        }
    }

    fn keep_from(&self, lane: &Path, blocker: Blocker, gate: &str) -> Record {
        let record = self
            .with_git(|store, git| {
                keep(
                    store,
                    git,
                    lane,
                    &KeepRequest {
                        repo: REPO,
                        pr: PR,
                        base_head: &self.base,
                        blocker,
                        gate,
                    },
                    now(),
                )
            })
            .expect("kept")
            .expect("a new commit");
        std::fs::remove_dir_all(lane).expect("the lane is gone");
        record
    }
}

/// A comment of the fleet App that ends in a verdict on `head`.
fn verdict(word: &str, head: &str, at: &str) -> String {
    serde_json::json!({
        "id": 1, "type": "Bot", "login": "shipyard-local[bot]", "association": "NONE",
        "at": format!("2026-12-23T{at}:00Z"), "edited": false,
        "body": format!("Reviewed.\n\nverdict: {word} head:{head}"),
    })
    .to_string()
        + "\n"
}

fn now() -> DateTime<Utc> {
    "2026-12-23T12:40:46Z".parse().expect("time")
}

fn state_bytes(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn collect(root: &Path, dir: &Path, files: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).expect("state directory") {
            let entry = entry.expect("state entry");
            let path = entry.path();
            if path.is_dir() {
                collect(root, &path, files);
            } else {
                files.push((
                    path.strip_prefix(root)
                        .expect("relative path")
                        .to_path_buf(),
                    std::fs::read(&path).expect("state bytes"),
                ));
            }
        }
    }
    let mut files = Vec::new();
    collect(root, root, &mut files);
    files.sort_by(|left, right| left.0.cmp(&right.0));
    files
}

fn read_only_kept_then_apply(world: &World, pull: &serde_json::Value) {
    let store = world.store();
    let record = store.of(REPO, PR).remove(0);
    let before = state_bytes(&world.state());
    let read = |_: &str, args: &[String], _: Duration| world.github(args, pull);
    let no_write = |_: &str, _: &[String]| -> Result<String, String> {
        panic!("a read attempted a GitHub write")
    };
    let mut output = Vec::new();
    let code = kept_command(
        Some(PR),
        Some(REPO),
        false,
        &world.state(),
        (&read, &no_write),
        &mut output,
    )
    .expect("read kept records");
    assert_eq!(code, ExitCode::from(1));
    assert_eq!(output, b"[]\n");
    assert_eq!(state_bytes(&world.state()), before);
    assert!(store.bundle(&record).exists());

    // The applying command is the negative control: the same answer now ends
    // the record, removes the stored copy, and posts one release.
    let posted = RefCell::new(Vec::new());
    let write = |_: &str, args: &[String]| {
        posted.borrow_mut().push(args[3].clone());
        Ok(String::new())
    };
    let mut applied_output = Vec::new();
    let applied = kept_command(
        Some(PR),
        Some(REPO),
        true,
        &world.state(),
        (&read, &write),
        &mut applied_output,
    )
    .expect("apply kept records");
    assert_eq!(applied, code);
    assert_eq!(applied_output, output);
    assert!(store.of(REPO, PR).is_empty());
    assert!(!store.bundle(&record).exists());
    assert_eq!(posted.borrow().len(), 1);
    assert!(posted.borrow()[0].contains("repair-claim-released: repair-lane/kept"));
}

#[test]
fn kept_read_does_not_end_a_merged_pull_request() {
    let world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::NeedsHost);
    let pull = serde_json::json!({
        "state": "closed", "merged": true, "closed_at": "2026-12-23T12:40:46Z"
    });
    read_only_kept_then_apply(&world, &pull);
}

#[test]
fn kept_read_does_not_end_a_commit_the_pull_request_contains() {
    let world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::NeedsHost);
    let next = world.next_lane();
    world.resume(&next, &mut Vec::new());
    commit(&next, "more");
    git(&next, &["push", "-q", "origin", "fix"]);
    read_only_kept_then_apply(&world, &serde_json::json!({}));
}

fn later(minutes: i64) -> DateTime<Utc> {
    now() + ChronoDuration::minutes(minutes)
}

/// The runner posts this for the lane right after a pass with no push. It must
/// not end the kept commit's pending head.
#[test]
fn only_the_kept_release_ends_the_pending_head() {
    let world = World::new();
    commit(&world.lane(), "fix");
    let mut record = world.keep(Blocker::PushCheck);
    let body = RefCell::new(String::new());
    let write = |_: &str, args: &[String]| {
        body.replace(args[3].trim_start_matches("body=").to_owned());
        Ok(String::new())
    };
    crate::kept_repair::announce(&world.store(), &write, &mut record, now()).expect("announced");
    let comment = |id: u64, at: &'static str, body: &str| {
        serde_json::json!({
            "id": id, "type": "Bot", "login": "shipyard-local[bot]", "association": "NONE",
            "at": at, "edited": false, "body": body,
        })
    };
    let released = "repair-claim-released: repair-lane/repair (pass ended without a push)";
    let mut comments = vec![
        comment(1, "2026-12-23T12:40:46Z", &body.borrow()),
        comment(2, "2026-12-23T12:41:03Z", released),
    ];
    let held = crate::work_claim::live_claims_in_records(&comments, later(1));
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0].owner, OWNER);
    assert_eq!(
        held[0].pending_head.as_deref(),
        Some(record.commit.as_str())
    );

    // Once it expires, the steward asks for the commit whatever else the
    // branch holds, until the record's own release.
    let asked_for = |comments: &[serde_json::Value]| {
        let held = crate::work_claim::held_claims_in_records(comments);
        crate::work_claim::pending_head(&held, &world.base, later(60)).map(|pending| pending.head)
    };
    assert_eq!(asked_for(&comments).as_ref(), Some(&record.commit));

    // The advice reads the announcement: the commit, what it needs and the
    // command, or, once the head moved, that the commit is based on an old one.
    let advice = |head: &str| {
        let held = crate::work_claim::held_claims_in_records(&comments);
        let pending = crate::work_claim::pending_head(&held, head, later(60)).expect("pending");
        pending.recovery(PR)
    };
    let resume = format!("`shipyard claim resume --pr {PR}`");
    let current = advice(&world.base);
    for part in [record.commit.as_str(), &resume, "Blocker: needs-"] {
        assert!(current.contains(part), "{current}");
    }
    let moved = advice(&"e".repeat(40));
    assert!(moved.contains(&world.base), "{moved}");
    assert!(moved.contains("start from the current head"), "{moved}");
    assert!(!moved.contains(&resume), "{moved}");

    finish(&world.store(), &write, &mut record, "landed").expect("ended");
    comments.push(comment(3, "2026-12-23T13:00:00Z", &body.borrow()));
    assert_eq!(asked_for(&comments), None);
}

#[test]
fn a_head_with_no_repair_or_one_that_needs_a_force_push_keeps_nothing() {
    let world = World::new();
    let store = world.store();
    let request = |base_head| KeepRequest {
        repo: REPO,
        pr: PR,
        base_head,
        blocker: Blocker::NeedsHost,
        gate: "gate",
    };
    let nothing =
        world.with_git(|store, git| keep(store, git, &world.lane(), &request(&world.base), now()));
    assert_eq!(nothing.expect("read"), None);

    // A branch that does not contain the pull request head.
    git(&world.lane(), &["checkout", "-q", "main"]);
    commit(&world.lane(), "elsewhere");
    let error = world
        .with_git(|store, git| keep(store, git, &world.lane(), &request(&world.base), now()))
        .expect_err("not a descendant");
    assert!(error.contains("force push"), "{error}");
    assert!(store.all().0.is_empty());
}

#[test]
fn a_repair_lane_resumes_the_kept_commit() {
    let world = World::new();
    let fix = commit(&world.lane(), "fix");
    world.keep(Blocker::NeedsHost);
    let next = world.next_lane();
    let mut out = Vec::new();
    world.resume(&next, &mut out);
    assert_eq!(git(&next, &["rev-parse", "HEAD"]), fix);
    let open = serde_json::json!({});
    assert_eq!(world.kept(&open), (ExitCode::SUCCESS, Vec::new()));

    // The lane adds a commit and pushes both: nothing is kept any more, and
    // the steward stops asking for the commit.
    commit(&next, "more");
    git(&next, &["push", "-q", "origin", "fix"]);
    let record = world.store().of(REPO, PR).remove(0);
    let (code, posted) = world.kept(&open);
    assert_eq!(code, ExitCode::from(1));
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert!(posted[0].starts_with(&format!("body=repair-claim-released: {OWNER}\n")));
    assert!(!world.store().bundle(&record).exists());
}

#[test]
fn a_repair_that_merged_main_in_a_partial_clone_is_kept_and_restored() {
    let mut world = World::new();
    // Two versions of a file on both branches. The clone never gets the first ones.
    let author = world.lane();
    two_versions(&author, "two");
    world.base = git(&author, &["rev-parse", "HEAD"]);
    git(&author, &["checkout", "-q", "main"]);
    let shared = git(&author, &["rev-parse", "HEAD"]);
    two_versions(&author, "late");
    git(&author, &["push", "-q", "origin", "main", "fix"]);
    let lane = world.partial_clone("partial");
    commit(&lane, "repair");
    git(&lane, &["merge", "-q", "--no-edit", "origin/main"]);
    let args = ["rev-list", "--objects", "--missing=print", "HEAD"];
    assert_eq!(git(&lane, &args).matches('?').count(), 2);
    // What the clone lacks comes from GitHub, whose main has moved on.
    git(&lane, &["remote", "set-url", "origin", "/nonexistent"]);
    commit(&author, "newer");
    git(&author, &["push", "-q", "origin", "main"]);
    let record = world.keep_from(&lane, Blocker::PushCheck, "gates");
    let bundle = std::fs::read(world.store().bundle(&record)).expect("bundle");
    assert_eq!(builds_on(&bundle), Some(vec![shared]));
    // Then main goes back to before what the repair merged, and GitHub drops that.
    let back = ["update-ref", "refs/heads/main", "main~3"];
    git(&world.remote(), &back);
    git(&world.remote(), &["prune", "--expire=now"]);
    // The next lane knows commits and none of their files, and its `origin` does not help.
    let url = format!("file://{}", world.remote().display());
    let args = ["clone", "-q", "--filter=tree:0", "-b", "fix", &url, "bare"];
    git(world.temp.path(), &args);
    let bare = world.temp.path().join("bare");
    git(&bare, &["remote", "set-url", "origin", "/nonexistent"]);
    world.resume(&bare, &mut Vec::new());
    assert_eq!(git(&bare, &["rev-parse", "HEAD"]), record.commit);
    assert_eq!(world.retry_at(now()), Outcome::Pushed);
    assert_eq!(world.live_head(), record.commit);
}

/// What GitHub does not have, and the clone neither, makes the repair impossible to restore.
#[test]
fn a_repair_that_cannot_be_restored_is_refused_and_not_announced() {
    let world = World::new();
    let lane = world.lane();
    commit(&lane, "repair");
    let object = git(&lane, &["rev-parse", "HEAD:repair"]);
    let (directory, name) = object.split_at(2);
    std::fs::remove_file(lane.join(".git/objects").join(directory).join(name)).expect("remove");
    world.with_git(|store, git| {
        let refused = keep(store, git, &lane, &world.request("gates"), now());
        let error = refused.expect_err("refused");
        assert!(error.contains(&object), "{error}");
        assert!(store.all().0.is_empty(), "{error}");
    });
}

/// The author replaces the head after the repair was kept, and GitHub drops the old one.
#[test]
fn a_kept_repair_outlives_the_head_it_was_made_on() {
    let world = World::new();
    let fix = commit(&world.lane(), "fix");
    world.keep(Blocker::NeedsHost);
    its_head_goes_away(&world, &fix);
}

/// `claim kept` marks a commit whose pull request moved on, and keeps its bundle.
#[test]
fn a_kept_repair_that_was_overtaken_is_marked_and_not_deleted() {
    let world = World::new();
    let open = serde_json::json!({});
    commit(&world.lane(), "fix");
    let record = world.keep(Blocker::NeedsHost);
    let (_, _, rows) = world.kept_rows(&open);
    assert_eq!(rows[0]["overtaken"], false, "{rows:?}");
    assert_eq!(rows[0]["pull_request_head"], world.base.as_str());

    let next = world.next_lane();
    let head = commit(&next, "another");
    git(&next, &["push", "-q", "origin", "fix"]);
    let (code, posted, rows) = world.kept_rows(&open);
    assert_eq!((code, posted), (ExitCode::SUCCESS, Vec::new()));
    assert_eq!(rows[0]["overtaken"], true, "{rows:?}");
    assert_eq!(rows[0]["pull_request_head"], head.as_str());
    assert_eq!(rows[0]["commit"], record.commit.as_str());
    assert!(world.store().bundle(&record).exists());

    // A pull request that cannot be read is neither.
    let unread = serde_json::json!({"head": null});
    let (_, _, rows) = world.kept_rows(&unread);
    assert_eq!(rows.len(), 1);
    assert!(rows[0].get("overtaken").is_none(), "{rows:?}");
}

/// The same during an outage. Nothing is known to be on GitHub then, so the bundle needs nothing from it.
#[test]
fn a_repair_kept_during_an_outage_outlives_its_head() {
    let world = World::new();
    commit(&world.lane(), "fix");
    let away = world.temp.path().join("away.git");
    std::fs::rename(world.remote(), &away).expect("offline");
    let record = world.keep(Blocker::NeedsHost);
    std::fs::rename(&away, world.remote()).expect("back");
    // Neither the same commit nor one on top of it, kept while GitHub answers, takes that away.
    let next = world.next_lane();
    world.resume(&next, &mut Vec::new());
    let request = world.request("again");
    let again = |minute| {
        let write = |_: &str, _: &[String]| Ok(String::new());
        let clock = || later(minute);
        world.with_git(|store, git| {
            keep_and_announce(store, git, &write, &next, &request, &clock, 0)
        })
    };
    again(1).expect("kept");
    let more = commit(&next, "more");
    again(2).expect("kept");
    std::fs::remove_dir_all(&next).expect("the lane is gone");
    let whole = world.temp.path().join("whole");
    git(world.temp.path(), &["init", "-q", "whole"]);
    let bundle = world.store().bundle(&record).display().to_string();
    git(&whole, &["fetch", "-q", &bundle, "HEAD"]);
    its_head_goes_away(&world, &more);
}

/// The new bundle gets a name of its own, so a crash before its record is written costs nothing.
#[test]
fn a_commit_that_is_kept_again_does_not_overwrite_the_stored_bundle() {
    let mut world = World::new();
    let (lane, one) = (world.lane(), world.base.clone());
    git(&lane, &["checkout", "-q", "-b", "side", "main"]);
    let (main, other) = (git(&lane, &["rev-parse", "HEAD"]), commit(&lane, "side"));
    git(&lane, &["checkout", "-q", "fix"]);
    git(&lane, &["merge", "-q", "--no-edit", "side"]);
    git(&lane, &["push", "-q", "origin", "fix"]);
    world.base = git(&lane, &["rev-parse", "HEAD"]);
    commit(&lane, "fix");
    let copy = world.temp.path().join("copy");
    git(world.temp.path(), &["clone", "-q", "lane", "copy"]);
    let main_at = |at| git(&world.remote(), &["update-ref", "refs/heads/main", at]);
    let request = world.request("again");
    let again = || world.with_git(|store, git| keep(store, git, &copy, &request, now()));
    // Main moves from one of two parents to the other. Neither bundle can do without its own.
    main_at(&one);
    let old = world.keep(Blocker::NeedsHost);
    main_at(&other);
    let stored = again().expect("kept").expect("a commit").bundle_sha256;
    assert_eq!(stored, old.bundle_sha256);
    // Now a new bundle holds both. The stored one has its name from an earlier version.
    main_at(&main);
    let store = world.store();
    let first = store.path(&old).with_extension("bundle");
    std::fs::rename(store.bundle(&old), &first).expect("rename");
    check_bundle(&old, &store.bundle(&old)).expect("found");
    // The record cannot be replaced, as after a crash between the two files.
    let aside = world.temp.path().join("aside");
    let in_the_way = |path: &Path| {
        std::fs::rename(path, &aside).expect("rename");
        std::fs::create_dir(path).expect("in the way");
        again().expect_err("it cannot be read or replaced");
        std::fs::remove_dir(path).expect("free");
        std::fs::rename(&aside, path).expect("rename");
    };
    in_the_way(&store.path(&old));
    // The same with a damaged record, which could be replaced. Its bundle may be the only whole one.
    let text = std::fs::read(store.path(&old)).expect("read");
    std::fs::write(store.path(&old), "{").expect("damaged");
    again().expect_err("it cannot be read");
    store.remove(&old).expect_err("nor can this");
    std::fs::write(store.path(&old), text).expect("repaired");
    check_bundle(&old, &store.bundle(&old)).expect("still there");
    let new = again().expect("kept").expect("a commit");
    check_bundle(&new, &store.bundle(&new)).expect("the new one");
    assert_ne!(new.bundle_sha256, old.bundle_sha256);
    // Once more with main as it was at first: that bundle would need more, so the stored one stays.
    main_at(&one);
    in_the_way(&store.bundle(&new));
    assert_eq!(again(), Ok(Some(new.clone())));
    // A keep that was started before it and ends after it:
    let before = |store: &Store, git: &RealGit<'_>| keep(store, git, &copy, &request, later(-1));
    assert_eq!(world.with_git(before), Ok(Some(new.clone())));
    // The bundle of the other one is damaged, so this one is stored.
    std::fs::write(store.bundle(&new), "cut").expect("damaged");
    let again = world.with_git(before).expect("kept").expect("a commit");
    check_bundle(&again, &store.bundle(&again)).expect("whole again");
    assert!(!first.exists(), "it is removed after that");
}

/// The head is replaced during a long keep. The late repair ends no newer one, even one it contains.
#[test]
fn a_late_repair_of_a_replaced_head_ends_nothing() {
    for contains_the_newer in [false, true] {
        let world = World::new();
        let stale = world.lane();
        git(&stale, &["worktree", "add", "-q", "../current", "main"]);
        let current = world.temp.path().join("current");
        let head = git(&current, &["rev-parse", "HEAD"]);
        commit(&stale, "stale");
        let good = commit(&current, "good");
        if contains_the_newer {
            git(&stale, &["merge", "-q", "--no-edit", "main"]);
        }
        let posted = RefCell::new(Vec::new());
        let write = |_: &str, args: &[String]| {
            posted.borrow_mut().push(args[3].clone());
            Ok(String::new())
        };
        let keep = |git: &dyn Git, lane: &Path, base_head: &str, minute| {
            let request = KeepRequest {
                base_head,
                ..world.request("gate")
            };
            let clock = || later(minute);
            keep_and_announce(&world.store(), git, &write, lane, &request, &clock, 0)
                .expect("kept")
                .expect("a new commit")
        };
        let (mut late, refused) = world.with_git(|_, git| {
            let meanwhile = || keep(git, &current, &head, 1).1.expect("announced");
            world.during(&meanwhile, |git| keep(git, &stale, &world.base, 0))
        });
        refused.expect_err("it waits");
        let store = world.store();
        let commits = || store.of(REPO, PR).into_iter().map(|record| record.commit);
        assert!(commits().eq([good.clone(), late.commit.clone()]));
        // Its end releases no claim: that belongs to the other one.
        finish(&store, &write, &mut late, "it was dropped").expect("ended");
        assert!(commits().eq([good]));
        assert!(store.of(REPO, PR)[0].announced.is_some());
        let posted = posted.into_inner();
        assert_eq!(posted.len(), 1, "{posted:?}");
        assert!(posted[0].contains("pending-head: "));
    }
}

/// Files that only GitHub has: nothing is stored, so the runner keeps the worktree and asks again.
#[test]
fn an_outage_refuses_a_repair_whose_files_the_clone_lacks() {
    let mut world = World::new();
    let author = world.lane();
    two_versions(&author, "two");
    git(&author, &["push", "-q", "origin", "fix"]);
    world.base = git(&author, &["rev-parse", "HEAD"]);
    let lane = world.partial_clone("partial");
    commit(&lane, "fix");
    let request = world.request("gates");
    let try_keep = || world.with_git(|store, git| keep(store, git, &lane, &request, now()));
    let away = world.temp.path().join("away.git");
    std::fs::rename(world.remote(), &away).expect("offline");
    let error = try_keep().expect_err("refused");
    assert!(error.contains("branch could not be read"), "{error}");
    assert!(world.store().all().0.is_empty());
    std::fs::rename(&away, world.remote()).expect("back");
    assert!(try_keep().expect("kept").is_some());
}

/// A fetch can take minutes. Another repair can be ended meanwhile, the scratch directory is
/// not cleared, and the announced claim is not over before anybody reads it.
#[test]
fn a_slow_bundle_blocks_no_other_repair_and_does_not_use_up_the_claim() {
    let world = World::new();
    commit(&world.lane(), "fix");
    let lane = world.temp.path().join("copy");
    git(world.temp.path(), &["clone", "-q", "lane", "copy"]);
    let store = world.store();
    let mut other = world.keep(Blocker::NeedsHost);
    let bundle = store.bundle(&other);
    other.pr = PR + 1;
    std::fs::create_dir_all(store.bundle(&other).parent().expect("dir")).expect("dir");
    std::fs::copy(bundle, store.bundle(&other)).expect("bundle");
    store.save(&other).expect("another repair");
    let minutes = Cell::new(0);
    let posted = RefCell::new(Vec::new());
    let write = |_: &str, args: &[String]| {
        posted.borrow_mut().push(args[3].clone());
        Ok(String::new())
    };
    let scratch = || {
        let entries = std::fs::read_dir(store.root()).expect("store").flatten();
        let mut paths = entries.map(|entry| entry.path());
        paths.find(|path| path.to_string_lossy().contains(KEEP_SCRATCH))
    };
    let slow = || {
        minutes.set(17);
        drop_command(PR + 1, REPO, &world.state(), &write, &mut Vec::new()).expect("ended");
        let old = std::time::SystemTime::now() - KEEP_SCRATCH_AGE - Duration::from_mins(1);
        let open = std::fs::File::open(scratch().expect("in use")).expect("open");
        open.set_modified(old).expect("age");
        store.remove(&store.of(REPO, PR)[0]).expect("removed");
        retry_command(&world.state(), &mut Vec::new()).expect("a pass");
        assert!(scratch().is_some(), "it is in use");
    };
    let request = world.request("gate");
    let clock = || later(minutes.get());
    let (record, announced) = world
        .during(&slow, |git| {
            keep_and_announce(&store, git, &write, &lane, &request, &clock, 0)
        })
        .expect("kept")
        .expect("a new commit");
    announced.expect("announced");
    assert!(store.of(REPO, PR + 1).is_empty());
    assert_eq!(record.kept_at, later(0));
    let until = "until 2026-12-23T13:02"; // 17 minutes after the start, for 5 minutes
    let posted = posted.into_inner();
    assert!(posted.last().expect("posted").contains(until), "{posted:?}");
}

/// Another pass holds the lock and ends the commit's older record, while the same commit is kept again.
#[test]
fn ending_an_older_record_leaves_what_was_kept_again() {
    let world = World::new();
    commit(&world.lane(), "fix");
    git(world.temp.path(), &["clone", "-q", "lane", "copy"]);
    let lane = world.temp.path().join("copy");
    let mut old = world.keep(Blocker::NeedsHost);
    let store = world.store();
    let request = world.request("gate");
    let held = store.lock().expect("another pass");
    let write = |_: &str, _: &[String]| Ok(String::new());
    let clock = || later(1);
    let (new, announced) = world
        .with_git(|store, git| keep_and_announce(store, git, &write, &lane, &request, &clock, 0))
        .expect("kept")
        .expect("a new commit");
    announced.expect_err("busy");
    finish(&store, &write, &mut old, "it was dropped").expect_err("not the current one");
    store.remove(&old).expect("nothing to remove");
    drop(held);
    assert_eq!(store.of(REPO, PR), std::slice::from_ref(&new));
    check_bundle(&new, &store.bundle(&new)).expect("restorable");
    store.remove(&new).expect("removed");
    assert!(store.of(REPO, PR).is_empty() && !store.bundle(&new).exists());
}

/// GitHub and every clone forget the head the repair was made on. The repair is still there.
fn its_head_goes_away(world: &World, fix: &str) {
    let next = world.next_lane();
    git(&next, &["checkout", "-q", "main"]);
    git(&next, &["push", "-q", "-f", "origin", "main:fix"]);
    git(&next, &["branch", "-q", "-D", "fix"]);
    for repository in [world.remote(), next.clone()] {
        git(&repository, &["reflog", "expire", "--expire=now", "--all"]);
    }
    git(&next, &["remote", "remove", "origin"]);
    git(&next, &["update-ref", "-d", "ORIG_HEAD"]);
    git(&next, &["gc", "-q", "--prune=now"]);
    git(&world.remote(), &["gc", "-q", "--prune=now"]);
    world.resume(&next, &mut Vec::new());
    assert_eq!(git(&next, &["rev-parse", "HEAD"]), fix);
}

#[test]
fn a_try_that_was_killed_does_not_refuse_the_next_one() {
    let world = World::new();
    let repair = commit(&world.lane(), "repair");
    let name = REPO.replace('/', "~");
    let left = world.store().root().join(name).join(PR.to_string());
    std::fs::create_dir_all(&left).expect("dir");
    std::fs::write(left.join(format!("{repair}.partial.lock")), "").expect("lock");
    let record = world.keep(Blocker::PushCheck);
    assert_eq!(world.store().bundle(&record).parent(), Some(left.as_path()));
}

#[test]
fn a_closed_pull_request_keeps_its_commit_until_it_merges_or_stays_closed() {
    let world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    let closed = |at: DateTime<Utc>, merged: bool| serde_json::json!({"state": "closed", "closed_at": at, "merged": merged});
    let recent = Utc::now() - ChronoDuration::days(2);
    assert_eq!(world.kept(&closed(recent, false)).0, ExitCode::SUCCESS);
    // An answer that cannot be read ends nothing.
    let unreadable = serde_json::json!({"state": null});
    assert_eq!(world.kept(&unreadable).0, ExitCode::SUCCESS);
    let old = Utc::now() - ChronoDuration::days(31);
    assert_eq!(world.kept(&closed(old, false)).0, ExitCode::from(1));

    let world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    assert_eq!(world.kept(&closed(recent, true)).0, ExitCode::from(1));
}

#[test]
fn drop_posts_the_release_and_then_forgets_the_commit() {
    let world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::NeedsHost);
    let drop_it = |answer: Result<String, String>| {
        let posted = RefCell::new(String::new());
        let write = |_: &str, args: &[String]| {
            posted.replace(args[3].clone());
            answer.clone()
        };
        let code = drop_command(PR, REPO, &world.state(), &write, &mut Vec::new());
        (code.is_ok(), posted.into_inner())
    };
    // A pass killed while it ended the record may not have posted anything.
    let mut record = world.store().of(REPO, PR).remove(0);
    record.announced = Some("finished".to_owned());
    world.store().save(&record).expect("saved");
    let (dropped, posted) = drop_it(Ok(String::new()));
    assert!(dropped && posted.contains(&format!("repair-claim-released: {OWNER}\n")));
    assert!(world.store().all().0.is_empty());
    assert!(!drop_it(Ok(String::new())).0, "nothing left to drop");

    // A locked pull request takes no comment, and the commit still goes.
    let world = World::new();
    commit(&world.lane(), "fix");
    let record = world.keep(Blocker::NeedsHost);
    let locked = |_: &str, _: &[String]| Err("gh: Unable to create comment (HTTP 403)".to_owned());
    drop_command(PR, REPO, &world.state(), &locked, &mut Vec::new()).expect("dropped");
    assert!(world.store().all().0.is_empty() && !world.store().bundle(&record).exists());
}

/// The lock is held until the comment is posted, so no other pass ends the
/// record in between. When another pass holds it, the commit is kept unannounced.
#[test]
fn keep_announces_under_the_lock_and_replaces_what_the_commit_contains() {
    let world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::NeedsHost);
    let next = world.next_lane();
    world.resume(&next, &mut Vec::new());
    let more = commit(&next, "more");
    let store = world.store();
    let posted = RefCell::new(0);
    let write = |_: &str, _: &[String]| {
        store.lock().expect_err("held while posting");
        *posted.borrow_mut() += 1;
        Ok(String::new())
    };
    let request = KeepRequest {
        repo: REPO,
        pr: PR,
        base_head: &world.base,
        blocker: Blocker::NeedsHost,
        gate: "gate",
    };
    let keep_more = |tries| {
        world
            .with_git(|store, git| {
                keep_and_announce(store, git, &write, &next, &request, &|| later(1), tries)
            })
            .expect("kept")
            .expect("a new commit")
    };
    let held = store.lock().expect("another pass");
    let (record, announced) = keep_more(0);
    announced.expect_err("busy");
    assert_eq!((record.announced, *posted.borrow()), (None, 0));
    assert_eq!(store.of(REPO, PR).len(), 2);

    // The other pass ends while this one waits.
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        drop(held);
    });
    let (record, announced) = keep_more(9);
    announced.expect("announced");
    assert_eq!((record.commit, *posted.borrow()), (more.clone(), 1));
    let kept = store.of(REPO, PR);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].commit, more);

    // The other pass ends the record while this one waits: nothing is posted.
    let held = store.lock().expect("another pass");
    std::thread::scope(|scope| {
        scope.spawn(|| {
            // Only once the commit is stored again, however slow git is.
            let until = Instant::now() + Duration::from_secs(60);
            while store.of(REPO, PR)[0].announced.is_some() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            store.remove(&store.of(REPO, PR)[0]).expect("ended");
            drop(held);
        });
        keep_more(9).1.expect("nothing to announce");
    });
    assert_eq!((store.of(REPO, PR).len(), *posted.borrow()), (0, 1));
}

#[test]
fn divergent_kept_repairs_both_stay_and_take_the_shared_owner_in_turn() {
    let world = World::new();
    commit(&world.lane(), "first");
    let mut first = world.keep(Blocker::NeedsHost);
    let store = world.store();
    first.announced = Some("resume".to_owned());
    store.save(&first).expect("announced before");

    let next = world.next_lane();
    git(&next, &["reset", "-q", "--hard", &world.base]);
    let divergent = commit(&next, "divergent");
    let posted = RefCell::new(Vec::new());
    let write = |_: &str, args: &[String]| {
        posted.borrow_mut().push(args[3].clone());
        Ok(String::new())
    };
    let request = world.request("gate");
    let clock = || later(1);
    let (mut record, announced) = world
        .with_git(|_, git| keep_and_announce(&store, git, &write, &next, &request, &clock, 0))
        .expect("kept")
        .expect("a divergent commit");
    announced.expect("announced");
    assert_eq!(store.of(REPO, PR), [record.clone(), first.clone()]);
    finish(&store, &write, &mut record, "it was dropped").expect("ended");
    let posted = posted.into_inner();
    assert_eq!(posted.len(), 2);
    assert!(posted[0].contains(&format!("pending-head: {OWNER} {divergent}")));
    assert!(posted[1].contains("repair-claim-released: repair-lane/kept"));
    // It is announced again by the next pass.
    first.announced = None;
    assert_eq!(store.of(REPO, PR), [first]);
}

#[test]
fn stale_end_check_does_not_release_a_newer_kept_repair() {
    let world = World::new();
    commit(&world.lane(), "first");
    let old = world.keep(Blocker::NeedsHost);

    let next = world.next_lane();
    git(&next, &["reset", "-q", "--hard", &world.base]);
    let newer = commit(&next, "newer");
    let store = world.store();
    let request = KeepRequest {
        repo: REPO,
        pr: PR,
        base_head: &world.base,
        blocker: Blocker::NeedsHost,
        gate: "gate",
    };
    let posted = RefCell::new(Vec::new());
    let write = |_: &str, args: &[String]| {
        posted.borrow_mut().push(args[3].clone());
        Ok(String::new())
    };
    let inserted = RefCell::new(false);
    let read = |_: &str, _: &[String], _: Duration| {
        if !inserted.replace(true) {
            world
                .with_git(|_, git| {
                    keep_and_announce(&store, git, &write, &next, &request, &|| later(1), 0)
                })
                .expect("new repair kept")
                .expect("new repair commit")
                .1
                .expect("new repair announced");
        }
        Ok(serde_json::json!({
            "state": "closed",
            "closed_at": "2026-12-23T12:40:46Z",
            "merged": true,
            "base": {"ref": "main"},
            "user": {"login": "the-author"},
            "head": {"sha": world.base, "ref": "fix", "repo": {"full_name": REPO}}
        })
        .to_string())
    };
    let github: (Read<'_>, Post<'_>) = (&read, &write);
    let mut output = Vec::new();
    let code = kept_command(
        Some(PR),
        Some(REPO),
        true,
        &world.state(),
        github,
        &mut output,
    )
    .expect("listed");

    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(
        posted
            .borrow()
            .iter()
            .filter(|body| body.contains(&old.commit))
            .count(),
        0,
        "the release would end the claim of the newer one"
    );
    let records = store.of(REPO, PR);
    assert_eq!(records.len(), 1, "the newer repair must remain current");
    assert_eq!(records[0].commit, newer);
    assert!(String::from_utf8(output).expect("output").contains(&newer));
}

#[test]
fn gate_text_is_quoted_and_a_hook_is_not_called_a_missing_gate() {
    let world = World::new();
    commit(&world.lane(), ".githooks/pre-push");
    let gate = format!("`@someone <!-- x --> \u{2028}{}", "y".repeat(5000));
    let lane = world.lane();
    let mut record = world.keep_from(&lane, Blocker::PushCheck, &gate);
    let body = RefCell::new(String::new());
    let write = |_: &str, args: &[String]| {
        body.replace(args[3].clone());
        Ok(String::new())
    };
    crate::kept_repair::announce(&world.store(), &write, &mut record, now()).expect("announced");
    let body = body.into_inner();
    assert!(body.contains("gate=a push from a worktree, whose pre-push hook has to run; passed: `'@someone '!-- x --' ?yyy"), "{body}");
    assert_eq!(body.matches('`').count(), 4, "{body}");
    assert!(body.len() < 900, "{}", body.len());

    // A store that cannot take the note gets no comment, however often.
    record.announced = None;
    let nowhere = Store::new(&world.remote().join("HEAD"));
    let refuse = |_: &str, _: &[String]| panic!("commented without a saved record");
    crate::kept_repair::announce(&nowhere, &refuse, &mut record, now()).expect_err("unwritable");
}

/// fleet-handbook#929: the lane's worktree is gone, and the only thing in the
/// way was GitHub saying the branch has no classic protection. The reads before
/// the fence take longer than the fence's own deadline.
#[test]
fn a_tested_repair_is_pushed_and_claimed_only_right_before() {
    let world = World::new();
    let fix = commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    assert_eq!(world.retry_at(now()), Outcome::Pushed);
    assert_eq!(world.live_head(), fix);
    assert!(world.store().all().0.is_empty());
    let posted = world.posted.borrow();
    assert_eq!(posted.len(), 2, "{posted:?}");
    let claim = format!("body=repair-claim: {OWNER} until ");
    let until = posted[0].strip_prefix(&claim).expect("a claim");
    let until: DateTime<Utc> = until.lines().next().expect("line").parse().expect("time");
    // Ten minutes from the claim, not from the start of the pass.
    let pushed_at = now() + ChronoDuration::from_std(world.clock.get()).expect("clock");
    assert_eq!(until, pushed_at + ChronoDuration::minutes(10));
    assert!(posted[1].contains(&format!("repaired: the kept repair commit is on the branch at {fix}\nrepair-claim-released: {OWNER}\n")));
}

#[test]
fn an_unreadable_answer_keeps_the_commit_and_a_later_pass_pushes_it() {
    let mut world = World::new();
    let fix = commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    world.outage = Some("gh: API rate limit exceeded (HTTP 403)".to_owned());
    assert!(matches!(world.retry_at(now()), Outcome::Deferred(_)));
    world.outage = None;
    for (pass, error) in ["Server Error (HTTP 502)", "Not Found (HTTP 404)"]
        .iter()
        .enumerate()
    {
        world.classic = Err(format!("gh: {error}"));
        let at = later(60 * (i64::try_from(pass).expect("small") + 1));
        assert!(matches!(world.retry_at(at), Outcome::Deferred(why) if why.contains(error)));
        assert_eq!(world.live_head(), world.base, "{error}");
    }
    assert_eq!(world.store().of(REPO, PR)[0].attempts, 3);
    world.classic = Err(NOT_PROTECTED.to_owned());
    assert_eq!(world.retry_at(later(121)), Outcome::Waiting, "backs off");
    assert_eq!(world.retry_at(later(240)), Outcome::Pushed);
    assert_eq!(world.live_head(), fix);
}

type Change<'a> = &'a dyn Fn(&mut World);

#[test]
fn whatever_forbids_the_push_is_found_before_the_claim() {
    let foreign = serde_json::json!({
        "id": 1, "type": "Bot", "login": "shipyard-local[bot]", "association": "NONE",
        "at": "2026-12-23T12:40:00Z", "edited": false,
        "body": "repair-claim: repair-lane/other until 2026-12-23T18:00Z",
    })
    .to_string();
    let fork = serde_json::json!({
        "head": {"sha": "", "ref": "fix", "repo": {"full_name": "someone/fork"}},
    });
    let cases: [(&str, Change<'_>); 8] = [
        ("changed during the checks", &|world| {
            world.late = Some(serde_json::json!({"state": "closed", "closed_at": now()}));
        }),
        ("someone/fork", &|world| {
            world.pull = fork.clone();
            world.pull["head"]["sha"] = world.base.clone().into();
        }),
        ("draft", &|world| {
            world.pull = serde_json::json!({"draft": true});
        }),
        ("closed", &|world| {
            world.pull = serde_json::json!({"state": "closed", "closed_at": now()});
        }),
        ("owner-decision", &|world| {
            world.labels = "owner-decision".to_owned();
        }),
        ("repair-lane/other", &|world| {
            world.comments.clone_from(&foreign);
        }),
        ("not among the open pull requests", &|world| {
            world.listed.clear();
        }),
        ("approved", &|world| {
            world.runs = "success\t10:00\t10:01\treview-verdict\n".to_owned();
        }),
    ];
    for (what, change) in cases {
        let mut world = World::new();
        let fix = commit(&world.lane(), "fix");
        world.keep(Blocker::PushCheck);
        change(&mut world);
        let outcome = world.retry_at(now());
        assert!(
            matches!(&outcome, Outcome::Deferred(why) | Outcome::Resume(why) if why.contains(what)),
            "{what}: {outcome:?}"
        );
        assert_eq!(world.live_head(), world.base, "{what}");
        assert!(!world.claimed(), "{what}: {:?}", world.posted);
        // Once it is out of the way, a closed pull request reopened included.
        world.pull = serde_json::json!({});
        world.late = None;
        world.labels.clear();
        world.comments.clear();
        world.listed = PR.to_string();
        world.runs.push_str("failure\t10:00\t10:01\tci-required");
        assert_eq!(world.retry_at(later(5)), Outcome::Pushed, "{what}");
        assert_eq!(world.live_head(), fix, "{what}");
    }
}

/// GitHub lists the newest run per suite, so an old result stays next to the
/// one that replaced it. The first two are the approved heads of
/// fleet-handbook#642 and fleet-handbook#354. A line is why nothing is pushed
/// (empty when it is), the statuses and the check runs.
#[test]
fn an_approved_head_is_judged_by_the_newest_result_of_each_check() {
    let cases = "\
head is approved|success 10:35:13 10:35:13 review-verdict|failure 10:24:09 10:24:34 review-verdict;success 10:34:59 10:35:16 review-verdict;success 10:25:38 10:25:43 ci-required;success 11:23:31 11:23:35 ci-required;skipped 10:21:59 10:21:53 tests;success 11:09:51 11:20:06 tests
head is approved|success 10:56:32 10:56:32 review-verdict|success 10:56:10 10:56:35 review-verdict;failure 10:40:22 10:40:40 review-verdict;success 10:42:18 10:42:22 ci-required;success 11:07:04 11:07:09 ci-required
head is approved|OK|success 10:10 10:20 ci-required;failure 10:00 10:05 ci-required
head is approved|OK|failure 10:00 10:05 ci-required;queued 10:10  ci-required
head is approved|OK|cancelled 10:10 10:11 ci-required;failure 10:00 10:05 optional
head is approved|OK|skipped 08:59 09:02 review-verdict
head is approved||success 09:00 09:01 review-verdict
cannot be told|OK|failure 10:00 10:20 ci-required;success 10:05 10:10 ci-required
cannot be told|OK|failure  10:20 ci-required;success 10:30 10:40 ci-required
cannot be told|OK|failure 08:59 09:02 review-verdict
failed after the head was approved|OK|failure 10:10 10:20 review-verdict;failure 10:10 10:20 ci-required
being judged|OK|in_progress 10:00  review-verdict
being judged||in_progress 10:00  review-verdict
|OK|success 10:00 10:05 ci-required;failure 10:10 10:20 ci-required
|failure 10:20 10:20 review-verdict|success 09:00 09:01 review-verdict;failure 10:19 10:21 review-verdict
|pending 10:20 10:20 review-verdict|failure 10:19 10:21 review-verdict";
    for case in cases.lines() {
        let case = case.replace("OK", "success 09:00 09:01 review-verdict");
        let [why_not, statuses, runs] = case.splitn(3, '|').collect::<Vec<_>>()[..] else {
            panic!("{case}");
        };
        let mut world = World::new();
        commit(&world.lane(), "fix");
        world.keep(Blocker::PushCheck);
        let answer = |entries: &str| entries.replace(' ', "\t").replace(';', "\n");
        (world.statuses, world.runs) = (answer(statuses), answer(runs));
        world.retry_pushes_unless(why_not, &case);
    }
}

/// Forge has no `review-verdict`: Generous-Corp/forge#375 merged with a green
/// `macos / macos` and an exact-head APPROVE comment.
#[test]
fn without_a_verdict_job_the_exact_head_verdicts_decide() {
    let other = "d".repeat(40);
    let cases: [(&str, Change<'_>); 14] = [
        ("head is approved", &|_| {}),
        // The merge gate takes the HOLD as final.
        ("a HOLD and a later APPROVE", &|world| {
            world
                .comments
                .insert_str(0, &verdict("HOLD", &world.base, "09:00"));
        }),
        ("head is approved", &|world| {
            world.comments = world.comments.replace("shipyard-local[bot]", "a-member");
            world.comments = world.comments.replace("NONE", "MEMBER");
        }),
        ("head is approved", &|world| {
            world.reviews = std::mem::take(&mut world.comments);
        }),
        // The job posted only that it waits, or its run crashed.
        ("head is approved", &|world| {
            world.statuses = "pending\t10:00\t10:00\treview-verdict".to_owned();
            world
                .runs
                .push_str("\nfailure\t10:00\t10:01\treview-verdict");
        }),
        ("was cut", &|world| world.comments.truncate(40)),
        ("", &|world| {
            world
                .comments
                .push_str(&verdict("HOLD", &world.base, "11:00"));
        }),
        ("", &|world| {
            world.comments = verdict("APPROVE", &other, "10:00");
        }),
        // A reviewer that only the repository's settings may name. An account
        // named like the App is one too. A stranger cannot withdraw an approval.
        ("an unknown reviewer approved", &|world| {
            world.comments = world.comments.replace("shipyard-local", "stranger");
        }),
        ("an unknown reviewer approved", &|world| {
            world.comments = world.comments.replace("Bot", "User");
        }),
        ("head is approved", &|world| {
            let hold = verdict("HOLD", &world.base, "11:00");
            world.comments += &hold.replace("shipyard-local", "stranger");
        }),
        // The author's own verdict is none, unless the author is the App.
        ("head is approved", &|world| {
            let hold = verdict("HOLD", &world.base, "11:00").replace("NONE", "OWNER");
            world.comments += &hold.replace("shipyard-local[bot]", "the-author");
        }),
        ("", &|world| {
            world.comments = world.comments.replace("shipyard-local[bot]", "the-author");
            world.comments = world.comments.replace("NONE", "OWNER");
        }),
        ("head is approved", &|world| {
            world.pull = serde_json::json!({"user": {"login": "shipyard-local[bot]"}});
        }),
    ];
    for (index, (why_not, change)) in cases.into_iter().enumerate() {
        let mut world = World::new();
        commit(&world.lane(), "fix");
        world.keep(Blocker::PushCheck);
        world.runs = "success\t06:29:11\t07:09:19\tmacos / macos".to_owned();
        world.comments = verdict("APPROVE", &world.base, "10:00");
        change(&mut world);
        world.retry_pushes_unless(why_not, &format!("case {index}"));
    }
}

/// The merge gate refuses a head with a HOLD whatever comes after it. Neither
/// pushed to nor admitted, the pull request says so, once.
#[test]
fn a_held_and_then_approved_head_is_said_to_need_a_new_one() {
    let mut world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    world.comments =
        verdict("HOLD", &world.base, "09:00") + &verdict("APPROVE", &world.base, "10:00");
    for at in [0, 60, 120] {
        assert!(matches!(world.retry_at(later(at)), Outcome::Deferred(_)));
    }
    {
        let posted = world.posted.borrow();
        assert_eq!(posted.len(), 1, "{posted:?}");
        assert!(posted[0].contains("cannot land until someone pushes a new head"));
        // A comment outlives the head it was posted at, so it names that head
        // and says what holds after a move.
        assert!(posted[0].contains(&format!(
            "It was made on head {}. While that is",
            world.base
        )));
        assert!(posted[0].contains("cannot be pushed as it is"));
        assert!(
            posted[0].contains("\npending-head: ") && posted[0].contains("`shipyard claim resume")
        );
    }
    assert_eq!(world.live_head(), world.base);
}

/// An approval carries over a clean merge of the base, and without the verdict
/// job nothing on the new head says so.
#[test]
fn a_merge_on_top_of_an_approved_commit_is_not_pushed_to() {
    let cases: [(&str, u32, &str, Change<'_>); 6] = [
        ("on top of an approved commit", 1, "APPROVE", &|_| {}),
        ("on top of an approved commit", 3, "APPROVE", &|_| {}),
        ("an unknown reviewer approved", 1, "APPROVE", &|world| {
            world.comments = world.comments.replace("shipyard-local", "stranger");
        }),
        ("", 1, "HOLD", &|_| {}),
        ("", 0, "APPROVE", &|_| {}),
        // The verdict job judges a carried approval itself.
        ("", 1, "APPROVE", &|world| {
            world.statuses = "pending\t10:00\t10:00\treview-verdict".to_owned();
        }),
    ];
    for (index, (why_not, merges, word, change)) in cases.into_iter().enumerate() {
        let mut world = World::new();
        world.comments =
            verdict("APPROVE", &world.base, "09:00") + &verdict(word, &world.base, "10:00");
        let lane = world.lane();
        for merge in 0..merges {
            git(&lane, &["checkout", "-q", "main"]);
            commit(&lane, &format!("main-{merge}"));
            git(&lane, &["checkout", "-q", "fix"]);
            git(&lane, &["merge", "-q", "-m", "merge", "main"]);
        }
        if merges == 0 {
            commit(&lane, "not a merge");
        }
        git(&lane, &["push", "-q", "origin", "main", "fix"]);
        world.base = git(&lane, &["rev-parse", "HEAD"]);
        commit(&lane, "fix");
        world.keep(Blocker::PushCheck);
        change(&mut world);
        world.retry_pushes_unless(why_not, &format!("case {index}"));
    }
}

#[test]
fn an_approval_that_comes_during_the_checks_stops_the_push() {
    let mut world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    // The first look at the verdicts is over by then.
    world.approved_at = Duration::from_secs(25);
    world.retry_pushes_unless("head is approved", "late");
}

#[test]
fn an_untested_commit_or_one_with_a_push_hook_waits_for_a_lane() {
    for (blocker, file) in [
        (Blocker::NeedsReceipt, "fix"),
        (Blocker::NeedsHost, "fix"),
        (Blocker::PushCheck, ".githooks/pre-push"),
    ] {
        let world = World::new();
        commit(&world.lane(), file);
        world.keep(blocker);
        assert!(
            matches!(world.retry_at(now()), Outcome::Resume(_)),
            "{file}"
        );
        assert_eq!(world.live_head(), world.base);
        assert!(!world.claimed());
    }
}

#[test]
fn a_moved_head_is_never_pushed_to_and_is_not_commented_on_again() {
    let world = World::new();
    commit(&world.lane(), "fix");
    let record = world.keep(Blocker::PushCheck);
    let next = world.next_lane();
    for (pass, file) in ["theirs", "more"].into_iter().enumerate() {
        let moved = commit(&next, file);
        git(&next, &["push", "-q", "origin", "fix"]);
        let at = later(60 * i64::try_from(pass).expect("small"));
        assert!(matches!(world.retry_at(at), Outcome::Resume(why) if why.contains(&moved)));
        assert_eq!(world.live_head(), moved);
    }
    assert_eq!(world.posted.borrow().len(), 1, "{:?}", world.posted);
    let error = world
        .with_git(|store, git| git.prepare(&record, &store.bundle(&record), "fix"))
        .expect_err("moved after the read");
    assert!(error.contains("nothing pushed"), "{error}");

    // The branch merges the kept commit: nothing is left to do.
    git(
        &next,
        &[
            "fetch",
            "-q",
            &world.store().bundle(&record).display().to_string(),
            "HEAD",
        ],
    );
    git(&next, &["merge", "-q", "-m", "merge", "FETCH_HEAD"]);
    git(&next, &["push", "-q", "origin", "fix"]);
    assert_eq!(
        world.retry_at(later(240)),
        Outcome::Finished("the pull request contains it")
    );
    assert!(world.store().all().0.is_empty());
}

/// The checks passed, and then the branch is deleted or set back. A plain push
/// would create it again, or fast-forward it.
#[test]
fn a_branch_that_changes_after_the_checks_is_not_pushed() {
    for change in [
        ["update-ref", "-d", "refs/heads/fix"].as_slice(),
        &["update-ref", "refs/heads/fix", "refs/heads/main"],
    ] {
        let world = World::new();
        commit(&world.lane(), "fix");
        let record = world.keep(Blocker::PushCheck);
        world.with_git(|store, git_work| {
            let scratch = git_work
                .prepare(&record, &store.bundle(&record), "fix")
                .expect("ready");
            git(&world.remote(), change);
            let before = git(&world.remote(), &["for-each-ref"]);
            let error = git_work
                .push(scratch.path(), &record, "fix")
                .expect_err("changed");
            assert!(error.contains("stale info"), "{error}");
            assert_eq!(git(&world.remote(), &["for-each-ref"]), before);
        });
    }
}

/// With the lease, git would accept a commit that drops the branch's own work,
/// so nothing but the ancestor check stands in the way.
#[test]
fn a_commit_that_does_not_descend_from_the_branch_is_not_pushed() {
    let world = World::new();
    let lane = world.lane();
    let main = git(&lane, &["rev-parse", "main"]);
    git(&lane, &["checkout", "-q", "main"]);
    commit(&lane, "elsewhere");
    // A record whose base was changed after the bundle was made.
    let mut record = world.with_git(|store, git| {
        let request = KeepRequest {
            repo: REPO,
            pr: PR,
            base_head: &main,
            blocker: Blocker::PushCheck,
            gate: "gate",
        };
        let kept = keep(store, git, &lane, &request, now());
        kept.expect("kept").expect("a new commit")
    });
    record.base_head.clone_from(&world.base);
    world.store().save(&record).expect("saved");
    let outcome = world.retry_at(now());
    assert!(
        matches!(&outcome, Outcome::Deferred(why) if why.contains("not a descendant")),
        "{outcome:?}"
    );
    assert_eq!(world.live_head(), world.base);
}

#[test]
fn a_bundle_that_does_not_match_its_record_is_not_pushed() {
    let world = World::new();
    commit(&world.lane(), "fix");
    let record = world.keep(Blocker::PushCheck);
    let bundle = world.store().bundle(&record);
    let mut bytes = std::fs::read(&bundle).expect("bundle");
    bytes.push(b'x');
    std::fs::write(&bundle, bytes).expect("tampered");
    assert!(
        matches!(world.retry_at(now()), Outcome::Deferred(why) if why.contains("does not match its record"))
    );
    assert!(!world.claimed());
}

#[test]
fn every_push_is_claimed_and_four_that_fail_leave_it_to_a_lane() {
    let world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    world.hook("pre-receive", "exit 1");
    let failed = |outcome| matches!(outcome, Outcome::Deferred(why) if why.contains("git push"));
    // An outage of the push for less than an hour does not use them up.
    for (pass, at) in [0, 5, 20, 65].into_iter().enumerate() {
        if pass > 0 {
            assert_eq!(world.retry_at(later(at - 1)), Outcome::Waiting, "{at}");
        }
        assert!(failed(world.retry_at(later(at))), "{at}");
        let posted = world.posted.borrow();
        let [.., claim, release] = posted.as_slice() else {
            panic!("{posted:?}");
        };
        assert_eq!(posted.len(), 2 * (pass + 1), "{posted:?}");
        assert!(claim.starts_with(&format!("body=repair-claim: {OWNER} until ")));
        assert!(release.starts_with(&format!(
            "body=repair-claim-released: {OWNER}\npending-head: "
        )));
        assert_eq!(release.contains("This host has stopped trying"), pass == 3);
        assert!(release.contains("`shipyard claim resume --repo"));
    }
    for at in [125, 185] {
        assert!(
            matches!(world.retry_at(later(at)), Outcome::Resume(why) if why == "4 pushes did not land")
        );
    }
    assert_eq!(world.posted.borrow().len(), 8, "{:?}", world.posted);

    // One that fails once is claimed again and lands.
    let world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    let record = world.store().path(&world.store().of(REPO, PR)[0]);
    let during = world.temp.path().join("during");
    let copy = format!("cp '{}' '{}'; exit 1", record.display(), during.display());
    let hook = world.hook("pre-receive", &copy);
    assert!(failed(world.retry_at(now())));
    // A pass killed in the push would leave this record: it waits as well.
    let during: Record =
        serde_json::from_slice(&std::fs::read(during).expect("copied")).expect("a record");
    assert_eq!(during.pushes, 1);
    assert!(during.next_attempt_at.is_some_and(|at| at >= later(5)));
    std::fs::remove_file(hook).expect("hook");
    assert_eq!(world.retry_at(later(5)), Outcome::Pushed);
    let posted = world.posted.borrow();
    assert!(posted[2].contains("repair-claim: ") && posted[3].contains("repaired: "));
}

/// The branch takes the commit, and then the connection breaks.
#[test]
fn a_push_that_lands_but_reports_an_error_is_reported_as_landed() {
    let world = World::new();
    let fix = commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    world.hook("post-receive", "kill -KILL $PPID");
    assert_eq!(world.retry_at(now()), Outcome::Pushed);
    assert_eq!(world.live_head(), fix);
    assert_eq!(world.posted.borrow().len(), 2, "{:?}", world.posted);
    assert!(world.posted.borrow()[1].contains(&format!("at {fix}\n")));

    // Nothing is said while the branch cannot be read, and the next pass reads it.
    let world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    world.hook("post-receive", "mv HEAD HEAD.off; kill -KILL $PPID");
    let outcome = world.retry_at(now());
    assert!(
        matches!(&outcome, Outcome::Deferred(why) if why.contains("whether it landed could not be read")),
        "{outcome:?}"
    );
    assert_eq!(world.posted.borrow().len(), 1, "{:?}", world.posted);
    let head = world.remote().join("HEAD");
    std::fs::rename(head.with_extension("off"), &head).expect("back");
    assert_eq!(world.retry_at(later(5)), Outcome::Pushed);
    assert!(world.posted.borrow()[1].contains("repaired: "));
}

/// The record of a killed pass says `claimed`, whether or not it was posted.
#[test]
fn a_push_after_a_killed_pass_is_claimed_again_or_left_to_a_lane() {
    for (pushes, first) in [
        (1, "body=repair-claim: "),
        (4, "body=repair-claim-released: "),
    ] {
        let world = World::new();
        commit(&world.lane(), "fix");
        let mut record = world.keep(Blocker::PushCheck);
        record.announced = Some("claimed".to_owned());
        record.pushes = pushes;
        world.store().save(&record).expect("saved");
        let outcome = world.retry_at(now());
        assert_eq!(outcome == Outcome::Pushed, pushes == 1, "{outcome:?}");
        assert!(
            world.posted.borrow()[0].starts_with(first),
            "{:?}",
            world.posted
        );
    }
}

#[test]
fn a_store_that_cannot_be_written_gets_no_comment_and_no_push() {
    use std::os::unix::fs::PermissionsExt as _;
    let world = World::new();
    commit(&world.lane(), "fix");
    let record = world.keep(Blocker::PushCheck);
    let bundle = world.store().bundle(&record);
    let dir = bundle.parent().expect("dir");
    let mode =
        |mode| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).expect("mode");
    mode(0o555);
    let outcomes = [world.retry_at(now()), world.retry_at(later(5))];
    mode(0o755);
    assert!(
        outcomes
            .iter()
            .all(|outcome| matches!(outcome, Outcome::Deferred(_))),
        "{outcomes:?}"
    );
    assert!(world.posted.borrow().is_empty(), "{:?}", world.posted);
    assert_eq!(world.live_head(), world.base);
}

#[test]
fn one_pass_runs_at_a_time_and_clears_what_a_killed_one_left() {
    let world = World::new();
    let left = world.store().root().join(".push-killed");
    std::fs::create_dir_all(left.join("objects")).expect("left");
    let pass = || {
        let mut out = Vec::new();
        retry_command(&world.state(), &mut out).expect("a pass");
        String::from_utf8(out).expect("text")
    };
    let held = world.store().lock().expect("lock");
    assert!(pass().contains("skipped=busy"));
    assert!(left.exists(), "it may be the running pass's own");
    drop(held);
    // A `keep` works without the lock, so only one that is over for certain is cleared.
    let keeping = world.store().root().join(".keep-running");
    let killed = world.store().root().join(".keep-killed");
    for path in [&keeping, &killed] {
        std::fs::create_dir(path).expect("scratch");
    }
    let old = std::time::SystemTime::now() - KEEP_SCRATCH_AGE - Duration::from_mins(1);
    let killed_dir = std::fs::File::open(&killed).expect("open");
    killed_dir.set_modified(old).expect("age");
    assert_eq!(pass(), "");
    assert!(!left.exists());
    assert!(keeping.exists() && !killed.exists());
}
