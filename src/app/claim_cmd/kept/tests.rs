//! Kept repairs: the commit survives its lane, and the next lane gets it.
#![cfg(unix)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use chrono::{DateTime, Duration as ChronoDuration};

use super::*;
use crate::kept_repair::OWNER;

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
    statuses: String,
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
            statuses: String::new(),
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
        } else if path.contains("/comments") {
            self.comments.clone()
        } else if path.contains("/labels") {
            self.labels.clone()
        } else if path.contains("/pulls/") || path.contains("/compare/") {
            return self.github(args, &self.pull);
        } else if path.contains("/rules/branches/") {
            "ci-required".to_owned()
        } else if path.contains("/status?") {
            self.statuses.clone()
        } else {
            assert!(path.contains("/check-runs?"), "{path}");
            String::new()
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
    assert!(!drop_it(Err("HTTP 502".to_owned())).0);
    assert_eq!(world.store().of(REPO, PR).len(), 1, "not released, so kept");
    let (dropped, posted) = drop_it(Ok(String::new()));
    assert!(dropped && posted.contains(&format!("repair-claim-released: {OWNER}\n")));
    assert!(world.store().all().0.is_empty());
    assert!(!drop_it(Ok(String::new())).0, "nothing left to drop");
}

#[test]
fn a_commit_kept_again_with_more_on_top_replaces_the_first() {
    let world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::NeedsHost);
    let next = world.next_lane();
    resume_command(
        PR,
        Some(REPO.to_owned()),
        &next,
        &world.state(),
        &mut Vec::new(),
    )
    .expect("resumed");
    let more = commit(&next, "more");
    world.keep_from(&next, Blocker::NeedsHost, "gate");
    let commits: Vec<String> = world
        .store()
        .of(REPO, PR)
        .into_iter()
        .map(|record| record.commit)
        .collect();
    assert_eq!(commits, [more]);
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
    let cases: [(&str, Change<'_>); 7] = [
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
            world.statuses = "success\treview-verdict".to_owned();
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
        world.labels.clear();
        world.comments.clear();
        world.listed = PR.to_string();
        world.statuses.push_str("\nfailure\tci-required");
        assert_eq!(world.retry_at(later(5)), Outcome::Pushed, "{what}");
        assert_eq!(world.live_head(), fix, "{what}");
    }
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
fn a_push_that_keeps_failing_releases_its_claim_and_comments_no_more() {
    let world = World::new();
    commit(&world.lane(), "fix");
    world.keep(Blocker::PushCheck);
    let hook = world.remote().join("hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().expect("hooks")).expect("dir");
    crate::test_support::write_executable_script(&hook, "#!/bin/sh\nexit 1\n");
    for pass in 0..3 {
        assert!(
            matches!(world.retry_at(later(pass * 60)), Outcome::Deferred(why) if why.contains("git push"))
        );
    }
    {
        let posted = world.posted.borrow();
        assert_eq!(posted.len(), 2, "{posted:?}");
        assert!(posted[1].contains(&format!("repair-claim-released: {OWNER}\n")));
    }
    std::fs::remove_file(hook).expect("hook");
    assert_eq!(world.retry_at(later(240)), Outcome::Pushed);
    assert!(world.posted.borrow()[2].contains("repaired: "));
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
    assert_eq!(pass(), "");
    assert!(!left.exists());
}
