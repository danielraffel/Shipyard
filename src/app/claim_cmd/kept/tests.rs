//! Kept repairs against a local remote: what is pushed, and what is only kept.
#![cfg(unix)]

use std::cell::RefCell;
use std::path::PathBuf;

use chrono::{DateTime, Duration as ChronoDuration};

use super::*;
use crate::kept_repair::OWNER;

const REPO: &str = "danielraffel/fleet-handbook";
const PR: u64 = 929;
const NOT_PROTECTED: &str = "ghapp exited with exit status: 1: gh: Branch not protected (HTTP 404)";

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

/// A pull request on a local remote, and what GitHub answers about it.
struct World {
    temp: tempfile::TempDir,
    base: String,
    /// The answer of the classic-protection read.
    classic: Result<String, String>,
    /// Every read fails with this.
    outage: Option<String>,
    labels: String,
    comments: String,
    statuses: String,
    state: &'static str,
    posted: RefCell<Vec<String>>,
}

impl World {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("temp");
        let remote = temp.path().join("remote.git");
        git(temp.path(), &["init", "-q", "--bare", "remote.git"]);
        git(&remote, &["config", "uploadpack.allowFilter", "true"]);
        let lane = temp.path().join("lane");
        git(temp.path(), &["init", "-q", "-b", "main", "lane"]);
        commit(&lane, "one");
        git(&lane, &["checkout", "-q", "-b", "fix"]);
        let base = commit(&lane, "two");
        let url = format!("file://{}", remote.display());
        git(&lane, &["remote", "add", "origin", &url]);
        git(&lane, &["push", "-q", "origin", "main", "fix"]);
        Self {
            temp,
            base,
            classic: Err(NOT_PROTECTED.to_owned()),
            outage: None,
            labels: String::new(),
            comments: String::new(),
            statuses: String::new(),
            state: "open",
            posted: RefCell::default(),
        }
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

    fn live_head(&self) -> String {
        git(&self.remote(), &["rev-parse", "refs/heads/fix"])
    }

    fn read(&self, args: &[String]) -> Result<String, String> {
        if let Some(error) = &self.outage {
            return Err(error.clone());
        }
        let path = args
            .iter()
            .find(|arg| arg.starts_with("repos/"))
            .expect("a path");
        let head = self.live_head();
        Ok(if path.contains("/protection/") {
            return self.classic.clone();
        } else if path.contains("/pulls?") {
            PR.to_string()
        } else if path.contains("/comments") {
            self.comments.clone()
        } else if path.ends_with("/labels") || args.iter().any(|arg| arg.contains("labels")) {
            self.labels.clone()
        } else if path.contains("/pulls/") {
            serde_json::json!({
                "state": self.state,
                "head": {"sha": head, "ref": "fix", "repo": {"full_name": REPO}},
                "base": {"ref": "main"},
            })
            .to_string()
        } else if path.contains("/compare/") {
            return Err("ghapp exited: gh: Not Found (HTTP 404)".to_owned());
        } else if path.contains("/rules/branches/") {
            "ci-required".to_owned()
        } else if path.contains("/status?") {
            self.statuses.clone()
        } else {
            String::new()
        })
    }

    /// Keep the lane's HEAD, then delete the lane as the runner does.
    fn keep(&self, blocker: Blocker) -> Record {
        let store = self.store();
        let remote = |_: &str| format!("file://{}", self.remote().display());
        let git = RealGit {
            store: &store,
            remote: &remote,
        };
        let record = keep(
            &store,
            &git,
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

    fn retry_at(&self, at: DateTime<Utc>) -> Outcome {
        let store = self.store();
        let remote = |_: &str| format!("file://{}", self.remote().display());
        let git = RealGit {
            store: &store,
            remote: &remote,
        };
        let read = |_: &str, args: &[String], _: Duration| self.read(args);
        let write = |_: &str, args: &[String]| {
            self.posted
                .borrow_mut()
                .push(args.last().expect("body").clone());
            Ok(String::new())
        };
        let io = FenceIo {
            read: &read,
            sleep: &|_| {},
            elapsed: &|| Duration::ZERO,
            now: at,
        };
        let mut record = store.newest(REPO, PR).expect("a kept record");
        retry(&store, &git, &io, &write, &mut record)
    }
}

fn now() -> DateTime<Utc> {
    "2026-12-23T12:40:46Z".parse().expect("time")
}

fn later(minutes: i64) -> DateTime<Utc> {
    now() + ChronoDuration::minutes(minutes)
}

/// fleet-handbook#929: the lane's worktree is gone, and the only thing in the
/// way was GitHub saying the branch has no classic protection.
#[test]
fn not_protected_is_an_answer_and_the_tested_repair_is_pushed() {
    let world = World::new();
    let fix = commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);

    assert_eq!(world.retry_at(now()), Outcome::Pushed);
    assert_eq!(world.live_head(), fix);
    assert_eq!(world.store().newest(REPO, PR), None);
    let posted = world.posted.borrow();
    assert!(
        posted[0].contains(&format!("repair-claim: {OWNER} until "))
            && posted[0].contains(&format!("pending-head: {OWNER} {fix} until ")),
        "{posted:?}"
    );
    assert!(posted[1].contains(&format!("at {fix}")), "{posted:?}");
    assert!(
        posted[1].contains(&format!("repair-claim-released: {OWNER}")),
        "{posted:?}"
    );
}

#[test]
fn an_api_error_keeps_the_commit_and_a_later_pass_pushes_it() {
    let mut world = World::new();
    let fix = commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    for error in [
        "gh: Server Error (HTTP 502)",
        "gh: Not Found (HTTP 404)",
        "gh: Bad credentials (HTTP 401)",
    ] {
        world.classic = Err(error.to_owned());
        let at = world
            .store()
            .newest(REPO, PR)
            .expect("kept")
            .next_attempt_at
            .unwrap_or_else(now);
        assert!(
            matches!(world.retry_at(at), Outcome::Deferred(why) if why.contains(error)),
            "{error}"
        );
        assert_eq!(world.live_head(), world.base, "{error}");
    }
    let kept = world.store().newest(REPO, PR).expect("still kept");
    assert_eq!(kept.attempts, 3);
    world.classic = Err(NOT_PROTECTED.to_owned());
    assert_eq!(world.retry_at(now()), Outcome::Waiting, "backs off");
    assert_eq!(world.retry_at(later(120)), Outcome::Pushed);
    assert_eq!(world.live_head(), fix);
}

#[test]
fn a_total_outage_never_drops_the_commit() {
    let mut world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    world.outage = Some("gh: API rate limit exceeded (HTTP 403)".to_owned());
    for pass in 0..12 {
        assert!(matches!(
            world.retry_at(later(pass * 61)),
            Outcome::Deferred(_)
        ));
    }
    let kept = world.store().newest(REPO, PR).expect("still kept");
    assert!(world.store().bundle(&kept).is_file());
}

#[test]
fn a_moved_head_is_never_pushed_to() {
    let world = World::new();
    commit(&world.lane(), "fix");
    // Another session pushes to the branch.
    let other = world.temp.path().join("other");
    let url = world.remote().display().to_string();
    git(
        world.temp.path(),
        &["clone", "-q", "-b", "fix", &url, "other"],
    );
    let moved = commit(&other, "theirs");
    let record = world.keep(Blocker::PushCheck);
    git(&other, &["push", "-q", "origin", "fix"]);

    assert!(matches!(world.retry_at(now()), Outcome::Resume(why) if why.contains(&moved)));
    assert_eq!(world.live_head(), moved);
    assert!(world.posted.borrow()[0].contains("shipyard claim resume"));

    // Moved after the read: the push itself refuses.
    let store = world.store();
    let remote = |_: &str| format!("file://{}", world.remote().display());
    let git = RealGit {
        store: &store,
        remote: &remote,
    };
    let error = git
        .push(&record, &store.bundle(&record), "fix")
        .expect_err("moved");
    assert!(error.contains("nothing pushed"), "{error}");
    assert_eq!(world.live_head(), moved);
}

#[test]
fn an_untested_commit_or_a_repository_with_a_push_hook_is_kept_for_a_lane() {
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
            "{blocker:?} {file}"
        );
        assert_eq!(world.live_head(), world.base);
        assert!(world.store().newest(REPO, PR).is_some());
        // Other repairers are not kept away from a commit nobody will push.
        assert!(!world.posted.borrow()[0].contains("repair-claim:"));
    }
}

#[test]
fn a_foreign_claim_or_an_approved_head_stops_the_push() {
    let mut world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    world.comments = serde_json::json!({
        "id": 1, "type": "Bot", "login": "shipyard-local[bot]", "association": "NONE",
        "at": "2026-12-23T12:40:00Z", "edited": false,
        "body": "repair-claim: drain-lead until 2026-12-23T18:00Z",
    })
    .to_string();
    assert!(matches!(world.retry_at(now()), Outcome::Deferred(why) if why.contains("drain-lead")));
    world.comments.clear();

    world.statuses = "success\treview-verdict".to_owned();
    assert!(
        matches!(world.retry_at(later(10)), Outcome::Deferred(why) if why.contains("approved"))
    );
    assert_eq!(world.live_head(), world.base);

    world.statuses = "success\treview-verdict\nfailure\tci-required".to_owned();
    assert_eq!(world.retry_at(later(60)), Outcome::Pushed);
}

/// The runner posts this for the lane right after a pass with no push. It must
/// not end the kept commit's claim, and the lane slots must see the claim.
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
    crate::kept_repair::announce(&world.store(), &write, &mut record, None, now())
        .expect("announced");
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
        later(5),
    );
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0].owner, OWNER);
    assert_eq!(
        held[0].pending_head.as_deref(),
        Some(record.commit.as_str())
    );
}

#[test]
fn a_closed_pull_request_drops_the_commit_and_its_own_head_keeps_nothing() {
    let mut world = World::new();
    let store = world.store();
    let remote = |_: &str| String::new();
    let git = RealGit {
        store: &store,
        remote: &remote,
    };
    let request = KeepRequest {
        repo: REPO,
        pr: PR,
        base_head: &world.base,
        blocker: Blocker::NeedsHost,
        gate: "gate",
    };
    let nothing = keep(&store, &git, &world.lane(), &request, now()).expect("read");
    assert_eq!(nothing, None);

    commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    world.state = "closed";
    assert!(matches!(world.retry_at(now()), Outcome::Finished(_)));
    assert!(world.store().all().0.is_empty());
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
