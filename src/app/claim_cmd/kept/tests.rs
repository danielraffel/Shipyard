//! Kept repairs: the commit survives its lane, and the next lane gets it.
#![cfg(unix)]

use std::cell::RefCell;
use std::path::PathBuf;

use chrono::{DateTime, Duration as ChronoDuration};

use super::*;
use crate::kept_repair::OWNER;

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

    fn store(&self) -> Store {
        Store::new(&self.temp.path().join("state"))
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

fn later(minutes: i64) -> DateTime<Utc> {
    now() + ChronoDuration::minutes(minutes)
}

/// The runner posts this for the lane right after a pass with no push. It must
/// not end the kept commit's pending head.
#[test]
fn the_lane_release_does_not_end_the_kept_claim() {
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
    let held = crate::work_claim::live_claims_in_records(
        &[
            comment(1, "2026-12-23T12:40:46Z", &body.borrow()),
            comment(2, "2026-12-23T12:41:03Z", released),
        ],
        later(1),
    );
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0].owner, OWNER);
    assert_eq!(
        held[0].pending_head.as_deref(),
        Some(record.commit.as_str())
    );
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
    let next = world.temp.path().join("next");
    let url = world.remote().display().to_string();
    git(
        world.temp.path(),
        &["clone", "-q", "-b", "fix", &url, "next"],
    );
    let state = world.temp.path().join("state");
    let mut out = Vec::new();
    resume_command(PR, Some(REPO.to_owned()), &next, &state, &mut out).expect("resumed");
    assert_eq!(git(&next, &["rev-parse", "HEAD"]), fix);

    let mut out = Vec::new();
    let listed = kept_command(Some(PR), Some(REPO), &state, &mut out).expect("listed");
    assert_eq!(listed, ExitCode::SUCCESS);
    assert!(String::from_utf8_lossy(&out).contains(&fix));
    let none = kept_command(Some(1), Some(REPO), &state, &mut out).expect("listed");
    assert_eq!(none, ExitCode::from(1));
}
