//! Kept repairs: the commit survives its lane, and the next lane gets it.
#![cfg(unix)]

use std::path::PathBuf;

use chrono::{DateTime, Duration as ChronoDuration};

use super::*;

const REPO: &str = "danielraffel/fleet-handbook";
const PR: u64 = 929;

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

/// A pull request on a local remote.
struct World {
    temp: tempfile::TempDir,
    base: String,
}

impl World {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("temp");
        git(temp.path(), &["init", "-q", "--bare", "remote.git"]);
        let lane = temp.path().join("lane");
        git(temp.path(), &["init", "-q", "-b", "main", "lane"]);
        commit(&lane, "one");
        git(&lane, &["checkout", "-q", "-b", "fix"]);
        let base = commit(&lane, "two");
        let url = format!("file://{}", temp.path().join("remote.git").display());
        git(&lane, &["remote", "add", "origin", &url]);
        git(&lane, &["push", "-q", "origin", "main", "fix"]);
        Self { temp, base }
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

    fn state(&self) -> PathBuf {
        self.temp.path().join("state")
    }

    /// GitHub's answers about the remote as it is now, with `pull` fields on
    /// top of an open pull request.
    fn github(&self, args: &[String], pull: &serde_json::Value) -> Result<String, String> {
        let head = git(&self.remote(), &["rev-parse", "refs/heads/fix"]);
        if args[1].contains("/pulls/") {
            let mut answer = serde_json::json!({"state": "open", "head": {"sha": head}});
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

    /// `claim kept` for the pull request.
    fn kept(&self, pull: &serde_json::Value) -> ExitCode {
        let read = |_: &str, args: &[String], _: Duration| self.github(args, pull);
        kept_command(Some(PR), Some(REPO), &self.state(), &read, &mut Vec::new()).expect("listed")
    }

    fn store(&self) -> Store {
        Store::new(&self.state())
    }

    /// Keep the lane's HEAD, then delete the lane as the runner does.
    fn keep(&self, blocker: Blocker) -> Record {
        let store = self.store();
        let record = keep(
            &store,
            &RealGit,
            &self.lane(),
            &KeepRequest {
                repo: REPO,
                pr: PR,
                base_head: &self.base,
                blocker,
                gate: "97 tests and autoreview passed",
            },
            now(),
        )
        .expect("kept")
        .expect("a new commit");
        std::fs::remove_dir_all(self.lane()).expect("the lane is gone");
        record
    }
}

fn now() -> DateTime<Utc> {
    "2026-12-23T12:40:46Z".parse().expect("time")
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
    let nothing = keep(
        &store,
        &RealGit,
        &world.lane(),
        &request(&world.base),
        now(),
    );
    assert_eq!(nothing.expect("read"), None);

    // A branch that does not contain the pull request head.
    git(&world.lane(), &["checkout", "-q", "main"]);
    commit(&world.lane(), "elsewhere");
    let error = keep(
        &store,
        &RealGit,
        &world.lane(),
        &request(&world.base),
        now(),
    )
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
    resume_command(PR, Some(REPO.to_owned()), &next, &world.state(), &mut out).expect("resumed");
    assert_eq!(git(&next, &["rev-parse", "HEAD"]), fix);
    let open = serde_json::json!({});
    assert_eq!(world.kept(&open), ExitCode::SUCCESS);

    // The lane adds a commit and pushes both: nothing is kept any more.
    commit(&next, "more");
    git(&next, &["push", "-q", "origin", "fix"]);
    let record = world.store().of(REPO, PR).remove(0);
    assert_eq!(world.kept(&open), ExitCode::from(1));
    assert!(!world.store().bundle(&record).exists());
}

#[test]
fn a_closed_pull_request_keeps_its_commit_until_it_merges_or_stays_closed() {
    let world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    let closed = |at: DateTime<Utc>, merged: bool| serde_json::json!({"state": "closed", "closed_at": at, "merged": merged});
    let recent = Utc::now() - ChronoDuration::days(2);
    assert_eq!(world.kept(&closed(recent, false)), ExitCode::SUCCESS);
    // An answer that cannot be read ends nothing.
    let unreadable = serde_json::json!({"state": null});
    assert_eq!(world.kept(&unreadable), ExitCode::SUCCESS);
    let old = Utc::now() - ChronoDuration::days(31);
    assert_eq!(world.kept(&closed(old, false)), ExitCode::from(1));

    let world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    assert_eq!(world.kept(&closed(recent, true)), ExitCode::from(1));
}

#[test]
fn drop_forgets_the_commit() {
    let world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::NeedsHost);
    drop_command(PR, REPO, &world.state(), &mut Vec::new()).expect("dropped");
    assert!(world.store().all().0.is_empty());
    drop_command(PR, REPO, &world.state(), &mut Vec::new()).expect_err("nothing left to drop");
}
