//! What a gate host checks before it finishes a kept repair. GitHub is a fake
//! and the remote is local.

use std::os::unix::fs::PermissionsExt;

use super::super::finish::{Code, Finisher, Policy};
use super::*;
use crate::config::LoadedConfig;

/// A kept repair on a gate host.
struct Host {
    world: World,
    record: Record,
    policy: Policy,
}

impl Host {
    fn new() -> Self {
        Self::with("fix.txt", Blocker::NeedsHost)
    }

    fn with(file: &str, blocker: Blocker) -> Self {
        let world = World::new();
        commit(&world.lane(), file);
        Self::of(world, blocker)
    }

    fn of(world: World, blocker: Blocker) -> Self {
        let record = world.keep(blocker);
        let policy = Policy::parse(&format!(
            "repository = {REPO:?}\nclone_dir = {:?}\ngate = [\"true\"]\n\
             sensitive_paths = [\"tools/gates*\"]\n\
             review_minutes = 1\ngate_minutes = 1\npush_minutes = 1\n",
            world.temp.path().join("clone")
        ))
        .expect("policy");
        Self {
            world,
            record,
            policy,
        }
    }

    fn run<T>(&self, act: impl FnOnce(&Finisher<'_>) -> T) -> T {
        let read = |_: &str, args: &[String], _: Duration| self.world.read(args);
        let global = self.world.temp.path().join("global");
        let config = LoadedConfig::load_machine_global_from_dir(global).expect("config");
        act(&Finisher {
            dir: self.world.state().join("kept-finishes"),
            policy: &self.policy,
            config: &config,
            io: &FenceIo {
                read: &read,
                sleep: &|_| {},
                elapsed: &|| self.world.clock.get(),
                now: now(),
            },
            remote: &|_| format!("file://{}", self.world.remote().display()),
        })
    }

    /// Why the commit is for a lane, or nothing when it is ready.
    fn prepare(&self) -> Result<Option<(Code, String)>, String> {
        let bundle = self.world.store().bundle(&self.record);
        self.run(|finisher| finisher.prepare(&self.record, &bundle))
            .map(|(_, stop)| stop)
    }

    /// The commit is checked out, on the branch of the pull request.
    fn is_ready(&self) {
        assert_eq!(self.prepare(), Ok(None));
        let clone = &self.policy.clone_dir;
        assert_eq!(git(clone, &["rev-parse", "HEAD"]), self.record.commit);
        assert_eq!(git(clone, &["branch", "--show-current"]), "fix");
        assert_eq!(self.world.live_head(), self.record.base_head);
    }

    fn is_for_a_lane(&self, code: Code, detail: &str) {
        let (found, why) = self.prepare().expect("a decision").expect("a reason");
        assert_eq!(found, code, "{why}");
        assert!(why.contains(detail), "{why}");
    }

    fn waits(&self, why: &str) {
        let error = self.prepare().expect_err("not now");
        assert!(error.contains(why), "{error}");
    }
}

/// The pull request branch gets a hook before the repair, so the repair does not change it.
fn with_hook(script: &str, mode: u32) -> Host {
    let mut world = World::new();
    let hook = world.lane().join(".githooks/pre-push");
    std::fs::create_dir_all(hook.parent().expect("dir")).expect("dir");
    crate::test_support::write_executable_script(&hook, &format!("#!/bin/sh\n{script}\n"));
    std::fs::set_permissions(&hook, PermissionsExt::from_mode(mode)).expect("mode");
    world.base = commit(&world.lane(), "beside");
    git(&world.lane(), &["push", "-q", "origin", "fix"]);
    commit(&world.lane(), "fix.txt");
    Host::of(world, Blocker::NeedsHost)
}

#[test]
fn a_kept_commit_is_checked_out_for_its_gates() {
    let host = with_hook("exit 0", 0o755);
    host.is_ready();
    let clone = &host.policy.clone_dir;
    let folder = git(clone, &["config", "--local", "core.hooksPath"]);
    assert_eq!(folder, ".githooks");
    // What an earlier run left is in nobody's way.
    std::fs::write(clone.join("fix.txt"), "changed").expect("write");
    std::fs::write(clone.join("left"), "").expect("write");
    std::fs::write(clone.join(".git/info/exclude"), "ignored\n").expect("write");
    std::fs::write(clone.join("ignored"), "").expect("write");
    git(clone, &["update-ref", "refs/heads/old", "HEAD"]);
    host.is_ready();
    assert_eq!(git(clone, &["status", "--porcelain", "--ignored"]), "");
    assert!(host.world.posted.borrow().is_empty());
    // Neither is a setting that sends a push elsewhere or past the hook.
    for setting in [
        &["remote.origin.pushurl", "file:///elsewhere"][..],
        &["url.file:///elsewhere.pushInsteadOf", "file://"],
        &["core.sshCommand", "/elsewhere"],
        &["include.path", "/elsewhere"],
        &["extensions.worktreeConfig", "true"],
        &["--worktree", "core.hooksPath", "/elsewhere"],
    ] {
        git(clone, &[&["config"], setting].concat());
    }
    host.is_ready();
    let left = git(clone, &["config", "--list", "--show-scope"]);
    assert!(!left.contains("elsewhere"), "{left}");
    // Git skips a hook that is not executable. That would be a push without it.
    with_hook("exit 1", 0o644).waits("git would not run the tracked hook");
}

#[test]
fn a_commit_without_a_review_needs_a_review_command() {
    let mut host = Host::with("fix.txt", Blocker::NeedsReceipt);
    host.is_for_a_lane(Code::NoReview, "no review command");
    host.policy.review = vec!["true".to_owned()];
    host.is_ready();
}

#[test]
fn a_repair_of_the_gates_or_the_hook_is_left_to_a_lane() {
    for file in [
        "tools/gates.sh",
        ".githooks/lib/x.sh",
        ".github/workflows/ci.yml",
    ] {
        Host::with(file, Blocker::NeedsHost).is_for_a_lane(Code::Sensitive, file);
    }
}

#[test]
fn a_gate_file_that_the_repair_merged_from_main_does_not_count() {
    let world = World::new();
    let lane = world.lane();
    git(&lane, &["checkout", "-q", "main"]);
    commit(&lane, "tools/gates.sh");
    git(&lane, &["push", "-q", "origin", "main"]);
    git(&lane, &["checkout", "-q", "fix"]);
    git(&lane, &["merge", "-q", "--no-edit", "main"]);
    Host::of(world, Blocker::NeedsHost).is_ready();
}

#[test]
fn a_pull_request_over_the_size_limit_is_left_to_a_lane() {
    let world = World::new();
    std::fs::write(world.lane().join("big.txt"), "line\n".repeat(1_001)).expect("write");
    commit(&world.lane(), "fix.txt");
    Host::of(world, Blocker::NeedsHost).is_for_a_lane(Code::TooLarge, "limit 1000");
}

#[test]
fn it_does_not_begin_while_the_pull_request_may_not_be_pushed_to() {
    let claim = |owner: &str| {
        serde_json::json!({
            "id": 1, "type": "Bot", "login": "shipyard-local[bot]", "association": "NONE",
            "at": "2026-12-23T12:30:00Z", "edited": false,
            "body": format!("repair-claim: {owner} until 2026-12-23T14:00Z"),
        })
        .to_string()
    };
    let mut host = Host::new();
    host.world.comments = claim("repair-lane/slot-2");
    host.waits("repair-lane/slot-2");
    let mut host = Host::new();
    host.world.labels = "shipyard:hold".to_owned();
    host.waits("shipyard:hold");
    let mut host = Host::new();
    host.world.comments = verdict("APPROVE", &host.record.base_head, "10:00");
    host.waits("approved");
    for (field, value) in [
        ("draft", serde_json::json!(true)),
        ("state", "closed".into()),
    ] {
        let mut host = Host::new();
        host.world.pull = serde_json::json!({field: value, "closed_at": "2026-12-23T12:00:00Z"});
        host.waits("closed or a draft");
    }
    let mut host = Host::new();
    host.world.outage = Some("GitHub is down".to_owned());
    host.waits("GitHub is down");
    let mut host = Host::new();
    host.record.base_head = "a".repeat(40);
    host.waits("the repair was made on");
    let mut host = Host::new();
    host.record.commit = "../state".to_owned();
    host.waits("is no commit");
    let mut host = Host::new();
    host.policy.repository = "somebody/else".to_owned();
    host.waits("the policy is for somebody/else");
}

#[test]
fn a_damaged_bundle_or_a_clone_of_somebody_else_does_not_begin() {
    let mut host = Host::new();
    host.record.bundle_sha256 = "0".repeat(64);
    let bundle = host.world.temp.path().join("copied.bundle");
    std::fs::write(&bundle, "cut").expect("write");
    let result = host.run(|finisher| finisher.prepare(&host.record, &bundle));
    let error = result.map(drop).expect_err("damaged");
    assert!(error.contains("does not match its record"), "{error}");
    let host = Host::new();
    std::fs::create_dir(&host.policy.clone_dir).expect("dir");
    git(&host.policy.clone_dir, &["init", "-q"]);
    host.waits("not a clone that this command made");
}

#[test]
fn two_runs_do_not_work_at_the_same_time() {
    let host = Host::new();
    host.run(|first| {
        let _held = first.lock().expect("lock");
        assert!(host.run(|second| second.lock().map(drop)).is_err());
    });
}

#[test]
fn a_policy_with_a_mistake_is_refused() {
    let good = "repository = \"o/r\"\nclone_dir = \"/c\"\ngate = [\"g\"]\nsensitive_paths = []\n\
                review_minutes = 1\ngate_minutes = 1\npush_minutes = 1\n";
    assert!(Policy::parse(good).is_ok());
    for (from, to) in [
        ("sensitive_paths = []\n", ""),
        ("gate = [\"g\"]", "gate = []"),
        ("gate_minutes = 1", "gate_minutes = 1500"),
        ("sensitive_paths = []", "sensitive_paths = [\"a/***\"]"),
        ("push_minutes", "push_minute"),
    ] {
        assert!(Policy::parse(&good.replace(from, to)).is_err(), "{to}");
    }
}
