//! Kept repairs: the commit survives its lane, and the next lane gets it.
#![cfg(unix)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use chrono::{DateTime, Duration as ChronoDuration};

use super::*;
use crate::kept_repair::{OWNER, keep};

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

/// A pull request on a local remote, and what GitHub answers about it.
struct World {
    temp: tempfile::TempDir,
    base: String,
    /// Fields on top of an open pull request.
    pull: serde_json::Value,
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
        git(temp.path(), &["init", "-q", "--bare", "remote.git"]);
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
            return self.github(args, &self.pull);
        } else if path.contains("/rules/branches/") {
            "ci-required\nreview-verdict".to_owned()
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
        let posted = RefCell::new(Vec::new());
        let read = |_: &str, args: &[String], _: Duration| self.github(args, pull);
        let write = |_: &str, args: &[String]| {
            posted.borrow_mut().push(args[3].clone());
            Ok(String::new())
        };
        let github: (Read<'_>, Post<'_>) = (&read, &write);
        let code = kept_command(Some(PR), Some(REPO), &self.state(), github, &mut Vec::new())
            .expect("listed");
        (code, posted.into_inner())
    }

    fn store(&self) -> Store {
        Store::new(&self.state())
    }

    /// Keep the lane's HEAD, then delete the lane as the runner does.
    fn keep(&self, blocker: Blocker) -> Record {
        self.keep_from(&self.lane(), blocker, "97 tests and autoreview passed")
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
    resume_command(PR, Some(REPO.to_owned()), &next, &world.state(), &mut out).expect("resumed");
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
    let resumed = resume_command(
        PR,
        Some(REPO.to_owned()),
        &next,
        &world.state(),
        &mut Vec::new(),
    );
    resumed.expect("resumed");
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
                keep_and_announce(store, git, &write, &next, &request, now(), tries)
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
    assert_eq!((record.commit, *posted.borrow()), (more.clone(), 2));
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
            store.remove(&kept[0]).expect("ended");
            drop(held);
        });
        keep_more(9).1.expect("nothing to announce");
    });
    assert_eq!((store.of(REPO, PR).len(), *posted.borrow()), (0, 2));
}

#[test]
fn divergent_kept_repairs_release_the_old_shared_owner_before_announcing() {
    let world = World::new();
    commit(&world.lane(), "first");
    world.keep(Blocker::NeedsHost);

    let next = world.next_lane();
    git(&next, &["reset", "-q", "--hard", &world.base]);
    let divergent = commit(&next, "divergent");
    let store = world.store();
    let posted = RefCell::new(Vec::new());
    let write = |_: &str, args: &[String]| {
        posted.borrow_mut().push(args[3].clone());
        Ok(String::new())
    };
    let request = KeepRequest {
        repo: REPO,
        pr: PR,
        base_head: &world.base,
        blocker: Blocker::NeedsHost,
        gate: "gate",
    };

    let (record, announced) = world
        .with_git(|_, git| keep_and_announce(&store, git, &write, &next, &request, now(), 0))
        .expect("kept")
        .expect("a divergent commit");
    announced.expect("announced");

    let posted = posted.into_inner();
    assert_eq!(posted.len(), 2, "old owner must be released first");
    assert!(posted[0].contains("repair-claim-released: repair-lane/kept"));
    assert!(posted[1].contains(&format!("pending-head: {OWNER} {divergent}")));
    assert_eq!(store.of(REPO, PR).len(), 1);
    assert_eq!(store.of(REPO, PR)[0].commit, record.commit);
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
                    keep_and_announce(&store, git, &write, &next, &request, now(), 0)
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
            "head": {"sha": world.base, "ref": "fix", "repo": {"full_name": REPO}}
        })
        .to_string())
    };
    let github: (Read<'_>, Post<'_>) = (&read, &write);
    let mut output = Vec::new();
    let code =
        kept_command(Some(PR), Some(REPO), &world.state(), github, &mut output).expect("listed");

    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(
        posted
            .borrow()
            .iter()
            .filter(|body| body.contains(&old.commit))
            .count(),
        1,
        "stale record was released more than once"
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
    assert!(posted[0].contains(&format!("repair-claim: {OWNER} until ")));
    assert!(posted[1].contains(&format!("repaired: the kept repair commit is on the branch at {fix}\nrepair-claim-released: {OWNER}\n")));
}

type Change<'a> = &'a dyn Fn(&mut World);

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
    let cases: [(&str, Change<'_>); 10] = [
        ("head is approved", &|_| {}),
        // Two pages, and an approval after a HOLD.
        ("head is approved", &|world| {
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
        ("", &|world| {
            world.comments = world.comments.replace("shipyard-local", "stranger");
        }),
        // Anyone may name an account like the App.
        ("", &|world| {
            world.comments = world.comments.replace("Bot", "User");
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

#[test]
fn an_approval_that_comes_during_the_checks_stops_the_push() {
    let mut world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    // The first look at the verdicts is over by then.
    world.approved_at = Duration::from_secs(25);
    world.retry_pushes_unless("head is approved", "late");
}
