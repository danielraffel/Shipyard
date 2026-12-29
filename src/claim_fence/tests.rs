use std::cell::{Cell, RefCell};

use chrono::TimeZone;
use serde_json::json;
use sha2::{Digest, Sha256};

use super::*;

/// The claim from Generous-Corp/vellum#462, verbatim.
const INCIDENT: &str = "repair-claim: team-lead (repair-462-allowlist) until 2026-11-16T22:00Z";
const REPO: &str = "Generous-Corp/vellum";
const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

fn at(hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 16, hour, minute, 0)
        .single()
        .expect("time")
}

fn record(id: u64, at: &str, body: &str) -> String {
    json!({"id": id, "type": "Bot", "login": "shipyard-local[bot]", "association": "NONE", "at": at, "edited": false, "body": body})
        .to_string()
}

/// A GitHub that has PR 462 open on `fix` with `comments`. Each read takes
/// `read_cost` of the fence's clock.
struct FakeGitHub {
    comments: Vec<String>,
    /// PR 463, open on `other`.
    other: Vec<String>,
    /// PR 462's labels, read at the time of each read (a test adds one
    /// between the claim and the push).
    labels: RefCell<Vec<String>>,
    fail_reads: Cell<u32>,
    calls: Cell<u32>,
    clock: Cell<Duration>,
    read_cost: Duration,
    timeouts: RefCell<Vec<Duration>>,
    /// PR 462's head commit message; the head is unreadable when unset.
    head_message: RefCell<Option<String>>,
}

impl FakeGitHub {
    fn new(comments: &[(u64, &str, &str)]) -> Self {
        Self {
            comments: comments
                .iter()
                .map(|(id, at, body)| record(*id, at, body))
                .collect(),
            other: Vec::new(),
            labels: RefCell::new(Vec::new()),
            fail_reads: Cell::new(0),
            calls: Cell::new(0),
            clock: Cell::new(Duration::ZERO),
            read_cost: Duration::from_millis(100),
            timeouts: RefCell::new(Vec::new()),
            head_message: RefCell::new(None),
        }
    }

    fn read(&self, repo: &str, args: &[String], timeout: Duration) -> Result<String, String> {
        self.calls.set(self.calls.get() + 1);
        self.timeouts.borrow_mut().push(timeout);
        self.clock
            .set(self.clock.get() + self.read_cost.min(timeout));
        assert_eq!(repo, REPO);
        if self.fail_reads.get() > 0 {
            self.fail_reads.set(self.fail_reads.get() - 1);
            return Err("gh: HTTP 503".to_owned());
        }
        let path = &args[if args[1] == "--paginate" { 2 } else { 1 }];
        if path.starts_with(&format!(
            "repos/{REPO}/pulls?state=open&head=Generous-Corp:fix"
        )) {
            return Ok("462\n".to_owned());
        }
        if path.starts_with(&format!(
            "repos/{REPO}/pulls?state=open&head=Generous-Corp:other"
        )) {
            return Ok("463\n".to_owned());
        }
        if path == &format!("repos/{REPO}/issues/463/comments") {
            return Ok(self.other.join("\n"));
        }
        if path.starts_with(&format!("repos/{REPO}/pulls?")) {
            return Ok(String::new());
        }
        if path == &format!("repos/{REPO}/pulls/463") {
            return Ok(String::new());
        }
        if path == &format!("repos/{REPO}/pulls/462") {
            return Ok(if self.head_message.borrow().is_some() {
                HEAD.to_owned()
            } else {
                String::new()
            });
        }
        if path == &format!("repos/{REPO}/commits/{HEAD}") {
            return Ok(self.head_message.borrow().clone().unwrap_or_default());
        }
        if path == &format!("repos/{REPO}/issues/462/comments") {
            return Ok(self.comments.join("\n"));
        }
        if path == &format!("repos/{REPO}/issues/462/labels?per_page=100") {
            return Ok(self.labels.borrow().join("\n"));
        }
        if path == &format!("repos/{REPO}/issues/463/labels?per_page=100") {
            return Ok(String::new());
        }
        panic!("unexpected read {args:?}");
    }
}

fn on(owner: Option<&str>) -> FenceEnv {
    FenceEnv {
        owner: owner.map(str::to_owned),
        enabled: true,
        records: Vec::new(),
        proofs: Vec::new(),
    }
}

/// Run the fence; the outcome and how often it slept before a retry.
fn run(github: &FakeGitHub, env: &FenceEnv, now: DateTime<Utc>) -> (Outcome, u32) {
    let read = |repo: &str, args: &[String], timeout: Duration| github.read(repo, args, timeout);
    let slept = Cell::new(0);
    let sleep = |delay: Duration| {
        assert_eq!(delay, RETRY_DELAY);
        slept.set(slept.get() + 1);
        github.clock.set(github.clock.get() + delay);
    };
    let elapsed = || github.clock.get();
    let io = FenceIo {
        read: &read,
        sleep: &sleep,
        elapsed: &elapsed,
        now,
    };
    let outcome = check_push(&io, env, REPO, &["fix".to_owned()]);
    (outcome, slept.get())
}

fn check(github: &FakeGitHub, owner: Option<&str>, now: DateTime<Utc>) -> Fence {
    run(github, &on(owner), now).0.fence
}

fn refused(fence: &Fence) -> &str {
    match fence {
        Fence::Refuse(text) => text,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn the_fence_is_off_unless_switched_on() {
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    for value in [None, Some("off"), Some("1"), Some("yes")] {
        let env = FenceEnv::from_env(&|name| {
            (name == SWITCH_ENV)
                .then(|| value.map(str::to_owned))
                .flatten()
        });
        assert!(!env.enabled, "{value:?}");
        assert_eq!(run(&github, &env, at(18, 36)).0.fence, Fence::Disabled);
    }
    assert_eq!(github.calls.get(), 0, "no read when off");
    assert!(FenceEnv::from_env(&|name| (name == SWITCH_ENV).then(|| "on".to_owned())).enabled);
}

#[test]
fn switched_on_a_foreign_live_claim_refuses_the_push() {
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    let env = FenceEnv::from_env(&|name| match name {
        SWITCH_ENV => Some("on".to_owned()),
        OWNER_ENV => Some("vellum-lead".to_owned()),
        _ => None,
    });
    let fence = run(&github, &env, at(18, 36)).0.fence;
    let text = refused(&fence);
    assert!(text.contains("team-lead until 2026-11-16T22:00Z"), "{text}");
    assert!(text.contains("pull request #462"), "{text}");
}

#[test]
fn a_refusal_names_only_the_take_never_an_override() {
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    let fence = check(&github, None, at(18, 36));
    let text = refused(&fence);
    assert!(
        text.contains(
            "shipyard claim take --repo Generous-Corp/vellum --pr 462 --from team-lead --reason"
        ),
        "{text}"
    );
    let holder = text.find("comment on the pull request").expect("guidance");
    let end = text
        .find("push again after 2026-11-16T22:00:00Z")
        .expect("end time");
    let take = text.find("shipyard claim take").expect("take");
    assert!(holder < end && end < take, "{text}");
    assert!(text.contains("if the holder is gone"), "{text}");
    assert!(text.contains("owner names can collide"), "{text}");
    for named in [
        OWNER_ENV,
        SWITCH_ENV,
        "SHIPYARD_CLAIM_FENCE_DONE",
        "=off",
        "--no-verify",
    ] {
        assert!(!text.contains(named), "a refusal names {named}: {text}");
    }
}

#[test]
fn a_refusal_gives_the_real_end_of_a_claim_with_an_unreadable_time() {
    let github = FakeGitHub::new(&[(
        1,
        "2026-11-16T18:17:00Z",
        "repair-claim: team-lead until tonight-ish",
    )]);
    let fence = check(&github, None, at(18, 36));
    let text = refused(&fence);
    assert!(
        text.contains("push again after 2026-11-16T22:17:00Z"),
        "{text}"
    );
}

#[test]
fn the_owner_s_own_claim_allows_the_push() {
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    assert_eq!(check(&github, Some("team-lead"), at(18, 36)), Fence::Allow);
}

#[test]
fn an_expired_claim_allows_the_push() {
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    assert_eq!(check(&github, None, at(22, 0)), Fence::Allow);
}

#[test]
fn a_released_claim_allows_the_push_until_a_new_claim_lands() {
    let mut github = FakeGitHub::new(&[
        (1, "2026-11-16T18:17:00Z", INCIDENT),
        (
            2,
            "2026-11-16T18:30:00Z",
            "done\nrepair-claim-released: team-lead",
        ),
    ]);
    assert_eq!(check(&github, None, at(18, 36)), Fence::Allow);
    github.comments.push(record(
        3,
        "2026-11-16T18:40:00Z",
        "repair-claim: team-lead until 2026-11-16T23:00Z",
    ));
    refused(&check(&github, None, at(18, 41)));
}

#[test]
fn a_release_by_someone_else_does_not_end_the_claim() {
    let github = FakeGitHub::new(&[
        (1, "2026-11-16T18:17:00Z", INCIDENT),
        (
            2,
            "2026-11-16T18:30:00Z",
            "repair-claim-released: vellum-lead",
        ),
    ]);
    refused(&check(&github, None, at(18, 36)));
}

#[test]
fn a_bare_release_ends_every_earlier_claim_as_preclaim_reads_it() {
    let github = FakeGitHub::new(&[
        (1, "2026-11-16T18:17:00Z", INCIDENT),
        (2, "2026-11-16T18:30:00Z", "repair-claim-released:"),
    ]);
    assert_eq!(check(&github, None, at(18, 36)), Fence::Allow);
}

#[test]
fn an_unreadable_time_is_live_for_four_hours_after_its_comment_and_is_named() {
    let github = FakeGitHub::new(&[(
        7,
        "2026-11-16T18:17:00Z",
        "repair-claim: team-lead until tonight-ish",
    )]);
    let (outcome, _) = run(&github, &on(None), at(22, 16));
    refused(&outcome.fence);
    assert_eq!(
        outcome.notes,
        vec![
            "claim-fence: comment 7 claims for team-lead with an unreadable time `tonight-ish`; \
             it counts until 2026-11-16T22:17:00+00:00 (4h after it was posted)"
                .to_owned()
        ]
    );
    let (outcome, _) = run(&github, &on(None), at(22, 17));
    assert_eq!(outcome.fence, Fence::Allow, "four hours on, it has expired");
    assert_eq!(
        outcome.notes.len(),
        1,
        "still named when it no longer blocks"
    );
}

#[test]
fn an_outsider_s_claim_does_not_count() {
    let mut github = FakeGitHub::new(&[]);
    github.comments = vec![
        json!({"id": 1, "type": "User", "association": "NONE",
               "at": "2026-11-16T18:17:00Z", "body": INCIDENT})
        .to_string(),
    ];
    assert_eq!(check(&github, None, at(18, 36)), Fence::Allow);
}

#[test]
fn a_branch_without_an_open_pull_request_is_allowed() {
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    let read = |repo: &str, args: &[String], timeout: Duration| github.read(repo, args, timeout);
    let io = FenceIo {
        read: &read,
        sleep: &|_| {},
        elapsed: &|| Duration::ZERO,
        now: at(18, 36),
    };
    let outcome = check_push(&io, &on(None), REPO, &["new-branch".to_owned()]);
    assert_eq!(outcome.fence, Fence::Allow);
}

#[test]
fn an_unreadable_github_fails_open_loudly_after_one_retry() {
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    github.fail_reads.set(2);
    let (outcome, slept) = run(&github, &on(None), at(18, 36));
    assert_eq!(github.calls.get(), 2, "one read and one retry");
    assert_eq!(slept, 1, "one pause before the retry");
    assert_eq!(
        outcome.fence.message().as_deref(),
        Some(
            "claim-fence: could not read claims (gh: HTTP 503 (after one retry)); pushing without the check"
        )
    );
}

#[test]
fn one_failed_read_is_retried_and_still_refuses() {
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    github.fail_reads.set(1);
    let (outcome, slept) = run(&github, &on(None), at(18, 36));
    refused(&outcome.fence);
    assert_eq!(slept, 1);
}

#[test]
fn the_whole_check_fails_open_at_its_deadline() {
    let mut github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    // The PR lookup alone takes 10 s; the comments read gets only the 5 s left.
    github.read_cost = Duration::from_secs(10);
    let (outcome, slept) = run(&github, &on(None), at(18, 36));
    refused(&outcome.fence);
    assert_eq!(
        *github.timeouts.borrow(),
        vec![DEADLINE, Duration::from_secs(5)],
        "each read gets what is left of the one deadline"
    );
    assert_eq!(slept, 0);

    // A first read that fails at 14 s leaves no time for the retry.
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    github.clock.set(Duration::from_secs(14));
    github.fail_reads.set(1);
    let (outcome, slept) = run(&github, &on(None), at(18, 36));
    let Fence::FailOpen(reason) = &outcome.fence else {
        panic!("expected fail-open, got {:?}", outcome.fence);
    };
    assert!(reason.contains("no time left to retry"), "{reason}");
    assert_eq!((github.calls.get(), slept), (1, 0));

    // Past the deadline, nothing more is read.
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    github.clock.set(DEADLINE);
    let (outcome, _) = run(&github, &on(None), at(18, 36));
    assert_eq!(
        outcome.fence,
        Fence::FailOpen("the check passed its 15s deadline".to_owned())
    );
    assert_eq!(github.calls.get(), 0);
}

fn take_with(
    github: &FakeGitHub,
    owner: Option<&str>,
    from: &str,
    posted: &RefCell<Vec<Vec<String>>>,
) -> Result<String, TakeError> {
    let read = |repo: &str, args: &[String], timeout: Duration| github.read(repo, args, timeout);
    let io = FenceIo {
        read: &read,
        sleep: &|_| {},
        elapsed: &|| Duration::ZERO,
        now: at(18, 36),
    };
    let write = |repo: &str, args: &[String]| {
        assert_eq!(repo, REPO);
        posted.borrow_mut().push(args.to_vec());
        let body = args[3].strip_prefix("body=").expect("body field");
        Ok(json!({"id": 2, "body": body, "html_url": "https://github.com/x/1"}).to_string())
    };
    take(
        &io,
        &write,
        &on(owner),
        REPO,
        462,
        from,
        "lead\n  idle for an hour",
        None,
    )
    .map(|(_, posted)| posted)
}

#[test]
fn a_take_posts_the_taken_comment_and_then_the_push_is_allowed() {
    let mut github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    let posted = RefCell::new(Vec::new());
    let out = take_with(&github, Some("vellum-lead"), "team-lead", &posted).expect("take");
    let line = "repair-claim-taken: vellum-lead from team-lead reason=lead idle for an hour";
    assert!(out.starts_with(line), "{out}");
    assert_eq!(
        posted.borrow()[0],
        vec![
            "api".to_owned(),
            format!("repos/{REPO}/issues/462/comments"),
            "--raw-field".to_owned(),
            format!("body={line}"),
        ]
    );
    github
        .comments
        .push(record(2, "2026-11-16T18:37:00Z", line));
    assert_eq!(
        check(&github, Some("vellum-lead"), at(18, 38)),
        Fence::Allow
    );
    // The claim moved, with its expiry: the old owner is now the foreigner.
    let fence = check(&github, Some("team-lead"), at(18, 38));
    let text = refused(&fence);
    assert!(
        text.contains("by vellum-lead until 2026-11-16T22:00Z"),
        "{text}"
    );
}

#[test]
fn a_take_needs_an_owner_and_a_live_claim_to_take() {
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    let posted = RefCell::new(Vec::new());
    let unset = take_with(&github, None, "team-lead", &posted).expect_err("no owner");
    assert!(
        unset.0.contains("SHIPYARD_CLAIM_OWNER is unset"),
        "{unset:?}"
    );
    let nothing = take_with(&github, Some("vellum-lead"), "someone", &posted).expect_err("none");
    assert!(nothing.0.contains("nothing to take"), "{nothing:?}");
    assert!(
        posted.borrow().is_empty(),
        "nothing posted on a refused take"
    );
}

#[test]
fn a_proved_take_is_owned_after_the_name_cutoff_without_a_record() {
    let mut github = FakeGitHub::new(&[(
        1,
        "2027-01-10T18:00:00Z",
        "repair-claim: lane-a until 2027-01-12T22:00:00Z",
    )]);
    let now = Utc.with_ymd_and_hms(2027, 1, 11, 1, 0, 0).unwrap();
    let read = |repo: &str, args: &[String], timeout: Duration| github.read(repo, args, timeout);
    let io = FenceIo {
        read: &read,
        sleep: &|_| {},
        elapsed: &|| Duration::ZERO,
        now,
    };
    let posted = RefCell::new(String::new());
    let write = |_: &str, args: &[String]| {
        let body = args[3].strip_prefix("body=").unwrap();
        *posted.borrow_mut() = body.to_owned();
        Ok(
            json!({"id": 2, "body": body, "html_url": "https://example.test/comment/2"})
                .to_string(),
        )
    };
    let digest = "b".repeat(64);
    let (take_record, _) = take(
        &io,
        &write,
        &on(Some("lane-b")),
        REPO,
        462,
        "lane-a",
        "holder gone",
        Some(&digest),
    )
    .expect("take");
    assert_eq!(take_record.comment_id, 2);
    assert_eq!(take_record.owner, "lane-b");
    assert_eq!(take_record.until, "2027-01-12T22:00:00Z");
    assert!(
        posted
            .borrow()
            .contains(&format!("<!-- repair-claim-proof: sha256:{digest} -->"))
    );
    github
        .comments
        .push(record(2, "2027-01-11T01:00:00Z", &posted.borrow()));
    let mut env = on(Some("lane-b"));
    env.proofs.push(ClaimProofRecord {
        repo: REPO.to_owned(),
        pr: 462,
        digest,
    });
    assert_eq!(push_at(&github, &env, "fix", now).fence, Fence::Allow);
    env.proofs.clear();
    assert!(matches!(
        push_at(&github, &env, "fix", now).fence,
        Fence::Refuse(_)
    ));
}

#[test]
fn every_comment_writer_checks_all_requested_lines() {
    let write = |_: &str, args: &[String]| {
        let body = args[3].strip_prefix("body=").unwrap();
        let first = body.lines().next().unwrap();
        Ok(
            json!({"id": 2, "body": first, "html_url": "https://example.test/comment/2"})
                .to_string(),
        )
    };
    assert!(
        post_line(
            &|_, _| Ok(json!({"id": 2, "body": "other"}).to_string()),
            REPO,
            462,
            "repair-claim-released: lane-a"
        )
        .is_err()
    );
    let github = FakeGitHub::new(&[]);
    let read = |repo: &str, args: &[String], timeout: Duration| github.read(repo, args, timeout);
    let io = FenceIo {
        read: &read,
        sleep: &|_| {},
        elapsed: &|| Duration::ZERO,
        now: at(18, 36),
    };
    assert!(
        post_with_proof(
            &io,
            &write,
            REPO,
            462,
            "lane-a",
            at(19, 0),
            Some((&"b".repeat(64), &[]))
        )
        .is_err()
    );
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    let read = |repo: &str, args: &[String], timeout: Duration| github.read(repo, args, timeout);
    let io = FenceIo {
        read: &read,
        sleep: &|_| {},
        elapsed: &|| Duration::ZERO,
        now: at(18, 36),
    };
    assert!(
        take(
            &io,
            &write,
            &on(Some("lane-a")),
            REPO,
            462,
            "team-lead",
            "holder gone",
            Some(&"b".repeat(64))
        )
        .is_err()
    );
}

#[test]
fn pushed_branches_reads_the_hook_s_stdin() {
    let stdin = "refs/heads/fix 1111 refs/heads/fix 2222\n\
                 refs/tags/v1 3333 refs/tags/v1 0000\n\
                 (delete) 0000 refs/heads/old 4444\n";
    assert_eq!(
        pushed_branches(stdin),
        vec!["fix".to_owned(), "old".to_owned()]
    );
}

// A session's own claim, proven by the record `shipyard claim post` wrote in
// its worktree rather than by an environment variable.

const MINE: &str = "repair-claim: lane-a until 2026-11-16T22:00:00Z";

/// The record `post` writes for comment `comment_id` on `repo#pr`.
fn mine(pr: u64, comment_id: u64) -> FenceEnv {
    FenceEnv {
        owner: None,
        enabled: true,
        records: vec![ClaimRecord {
            repo: REPO.to_ascii_lowercase(),
            pr,
            owner: "lane-a".to_owned(),
            until: "2026-11-16T22:00:00Z".to_owned(),
            comment_id,
        }],
        proofs: Vec::new(),
    }
}

fn push(github: &FakeGitHub, env: &FenceEnv, branch: &str) -> Outcome {
    push_at(github, env, branch, at(18, 36))
}

fn push_at(github: &FakeGitHub, env: &FenceEnv, branch: &str, now: DateTime<Utc>) -> Outcome {
    let read = |repo: &str, args: &[String], timeout: Duration| github.read(repo, args, timeout);
    let io = FenceIo {
        read: &read,
        sleep: &|_| {},
        elapsed: &|| Duration::ZERO,
        now,
    };
    check_push(&io, env, REPO, &[branch.to_owned()])
}

fn proof_body(digest: &str) -> String {
    format!(
        "repair-claim: lane-a until 2026-11-16T22:00:00Z\n<!-- repair-claim-proof: sha256:{digest} -->"
    )
}

fn proof_env(digest: &str) -> FenceEnv {
    FenceEnv {
        owner: Some("lane-a".to_owned()),
        enabled: true,
        records: vec![ClaimRecord {
            repo: REPO.to_ascii_lowercase(),
            pr: 462,
            owner: "lane-a".to_owned(),
            until: "2026-11-16T22:00:00Z".to_owned(),
            comment_id: 10,
        }],
        proofs: vec![ClaimProofRecord {
            repo: REPO.to_ascii_lowercase(),
            pr: 462,
            digest: digest.to_owned(),
        }],
    }
}

#[test]
fn proof_bearing_claims_need_the_matching_worktree_proof() {
    let secret = b"claim secret";
    let digest = hex::encode(Sha256::digest(secret));
    let valid = proof_body(&digest);
    for (label, body, proofs) in [
        ("wrong", proof_body(&"0".repeat(64)), vec![digest.clone()]),
        ("missing", valid.clone(), vec![digest.clone()]),
        (
            "malformed",
            valid.clone().replace(&digest, "not-a-digest"),
            vec![digest.clone()],
        ),
        (
            "duplicated",
            format!("{valid}\n<!-- repair-claim-proof: sha256:{digest} -->"),
            vec![digest.clone()],
        ),
    ] {
        let github = FakeGitHub::new(&[(10, "2026-11-16T18:00:00Z", &body)]);
        let mut env = proof_env(&proofs[0]);
        if label == "missing" {
            env.proofs.clear();
        }
        assert!(
            matches!(push(&github, &env, "fix").fence, Fence::Refuse(_)),
            "{label}"
        );
    }
    let github = FakeGitHub::new(&[(10, "2026-11-16T18:00:00Z", &valid)]);
    assert_eq!(
        push(&github, &proof_env(&digest), "fix").fence,
        Fence::Allow
    );
    let mut without_record = proof_env(&digest);
    without_record.records.clear();
    assert_eq!(push(&github, &without_record, "fix").fence, Fence::Allow);
    let legacy = FakeGitHub::new(&[(
        10,
        "2026-11-16T18:00:00Z",
        "repair-claim: lane-a until 2026-11-16T22:00:00Z",
    )]);
    assert_eq!(push(&legacy, &mine(462, 10), "fix").fence, Fence::Allow);
    assert!(matches!(
        push(
            &github,
            &FenceEnv {
                owner: Some("lane-a".to_owned()),
                enabled: true,
                records: Vec::new(),
                proofs: Vec::new()
            },
            "fix"
        )
        .fence,
        Fence::Refuse(_)
    ));
}

#[test]
fn legacy_name_only_claims_change_at_the_cutoff() {
    let body = "repair-claim: lane-a until 2027-01-12T22:00:00Z";
    let github = FakeGitHub::new(&[(10, "2027-01-10T18:00:00Z", body)]);
    let env = FenceEnv {
        owner: Some("lane-a".to_owned()),
        enabled: true,
        records: Vec::new(),
        proofs: Vec::new(),
    };
    let before = push_at(
        &github,
        &env,
        "fix",
        Utc.with_ymd_and_hms(2027, 1, 10, 23, 59, 59).unwrap(),
    );
    assert_eq!(before.fence, Fence::Allow);
    assert!(
        before
            .notes
            .iter()
            .any(|note| note.contains("should be posted with `shipyard claim post`"))
    );
    let after = push_at(
        &github,
        &env,
        "fix",
        Utc.with_ymd_and_hms(2027, 1, 11, 0, 0, 0).unwrap(),
    );
    assert!(matches!(after.fence, Fence::Refuse(_)));
    let lane = FenceEnv {
        owner: Some("repair-lane/one".to_owned()),
        enabled: true,
        records: Vec::new(),
        proofs: Vec::new(),
    };
    let lane_github = FakeGitHub::new(&[(
        10,
        "2027-01-10T18:00:00Z",
        "repair-claim: repair-lane/one until 2027-01-12T22:00:00Z",
    )]);
    assert_eq!(
        push_at(
            &lane_github,
            &lane,
            "fix",
            Utc.with_ymd_and_hms(2027, 1, 12, 0, 0, 0).unwrap()
        )
        .fence,
        Fence::Allow
    );
}

#[test]
fn a_record_naming_the_live_claim_allows_its_own_push() {
    let github = FakeGitHub::new(&[(10, "2026-11-16T18:00:00Z", MINE)]);
    let outcome = push(&github, &mine(462, 10), "fix");
    assert_eq!(outcome.fence, Fence::Allow);
    assert!(outcome.notes.is_empty(), "{:?}", outcome.notes);
    // The same comments without the record: the claim is someone else's.
    refused(&push(&github, &on(None), "fix").fence);
}

#[test]
fn a_record_naming_another_comment_than_the_live_claim_is_refused() {
    // Another session claimed under the same owner name: its comment, not ours.
    let github = FakeGitHub::new(&[
        (10, "2026-11-16T18:00:00Z", MINE),
        (12, "2026-11-16T18:10:00Z", MINE),
    ]);
    let outcome = push(&github, &mine(462, 10), "fix");
    let text = refused(&outcome.fence);
    assert!(text.contains("comment 12"), "{text}");
    assert!(
        outcome.notes[0].contains("names comment 10 by lane-a"),
        "{:?}",
        outcome.notes
    );
}

#[test]
fn a_record_for_an_expired_released_or_taken_claim_does_not_count() {
    let reclaimed = "repair-claim: lane-a until 2026-11-16T23:00:00Z";
    let cases: [&[(u64, &str, &str)]; 3] = [
        // Expired at 18:30; the name is claimed again by another session.
        &[
            (
                10,
                "2026-11-16T18:00:00Z",
                "repair-claim: lane-a until 2026-11-16T18:30:00Z",
            ),
            (12, "2026-11-16T18:31:00Z", reclaimed),
        ],
        // Released; the name is claimed again by another session.
        &[
            (10, "2026-11-16T18:00:00Z", MINE),
            (11, "2026-11-16T18:20:00Z", "repair-claim-released: lane-a"),
            (12, "2026-11-16T18:21:00Z", reclaimed),
        ],
        // Taken by lane-b: the claim is lane-b's now.
        &[
            (10, "2026-11-16T18:00:00Z", MINE),
            (
                11,
                "2026-11-16T18:20:00Z",
                "repair-claim-taken: lane-b from lane-a reason=idle",
            ),
        ],
    ];
    for comments in cases {
        let github = FakeGitHub::new(comments);
        let outcome = push(&github, &mine(462, 10), "fix");
        refused(&outcome.fence);
        assert!(
            outcome
                .notes
                .iter()
                .any(|note| note.contains("not a live claim")),
            "{:?}",
            outcome.notes
        );
    }
    // Expired and nothing else live: there is no claim to respect.
    let github = FakeGitHub::new(&[(
        10,
        "2026-11-16T18:00:00Z",
        "repair-claim: lane-a until 2026-11-16T18:30:00Z",
    )]);
    assert_eq!(push(&github, &mine(462, 10), "fix").fence, Fence::Allow);
}

#[test]
fn a_record_does_not_exempt_another_session_s_claim() {
    let github = FakeGitHub::new(&[
        (10, "2026-11-16T18:00:00Z", MINE),
        (11, "2026-11-16T18:05:00Z", INCIDENT),
    ]);
    let text = refused(&push(&github, &mine(462, 10), "fix").fence).to_owned();
    assert!(text.contains("by team-lead"), "{text}");
}

#[test]
fn a_record_for_another_pull_request_or_branch_is_refused() {
    let mut github = FakeGitHub::new(&[(10, "2026-11-16T18:00:00Z", MINE)]);
    // The same owner and comment id, but recorded for #463.
    let outcome = push(&github, &mine(463, 10), "fix");
    refused(&outcome.fence);
    // A push of `other` (#463, claimed by lane-a in comment 10) with the
    // record for #462.
    github.other = vec![record(10, "2026-11-16T18:00:00Z", MINE)];
    let text = refused(&push(&github, &mine(462, 10), "other").fence).to_owned();
    assert!(text.contains("pull request #463"), "{text}");
    // The repository counts too, case aside.
    let mut env = mine(462, 10);
    env.records[0].repo = "generous-corp/pulp".to_owned();
    refused(&push(&github, &env, "fix").fence);
    env.records[0].repo = "GENEROUS-CORP/VELLUM".to_ascii_lowercase();
    assert_eq!(push(&github, &env, "fix").fence, Fence::Allow);
}

#[test]
fn a_record_reads_back_from_its_config_line() {
    let record = ClaimRecord {
        repo: "generous-corp/x.github.io".to_owned(),
        pr: 462,
        owner: "repair-lane/repair-2".to_owned(),
        until: "2026-11-27T22:00:00Z".to_owned(),
        comment_id: 123,
    };
    let key = ClaimRecord::key("Generous-Corp/x.github.io", 462);
    assert_eq!(key, "shipyard.claim.generous-corp/x.github.io#462.record");
    assert_eq!(
        ClaimRecord::parse(&format!("{key} {}", record.value())),
        Some(record)
    );
    assert_eq!(
        ClaimRecord::parse(&format!("{key} lane-a 2026-11-27T22:00:00Z")),
        None
    );
    assert_eq!(ClaimRecord::parse(&format!("{key} lane-a t 1 extra")), None);
    assert_eq!(ClaimRecord::parse("shipyard.other.x#1.record a b 1"), None);
    let pattern = regex::Regex::new(RECORD_KEY_PATTERN).expect("pattern");
    assert!(pattern.is_match(&key));
}

fn post_with(
    github: &FakeGitHub,
    owner: &str,
    posted: &RefCell<Vec<Vec<String>>>,
) -> Result<(ClaimRecord, String), TakeError> {
    let read = |repo: &str, args: &[String], timeout: Duration| github.read(repo, args, timeout);
    let io = FenceIo {
        read: &read,
        sleep: &|_| {},
        elapsed: &|| Duration::ZERO,
        now: at(18, 36),
    };
    let write = |repo: &str, args: &[String]| {
        assert_eq!(repo, REPO);
        posted.borrow_mut().push(args.to_vec());
        let body = args[3].strip_prefix("body=").expect("body field");
        // A guard may stamp the comment below the line.
        Ok(
            json!({"id": 99, "body": format!("{body}\n<!-- session: x -->"),
                  "html_url": "https://github.com/x/99"})
            .to_string(),
        )
    };
    post(&io, &write, REPO, 462, owner, at(22, 0))
}

#[test]
fn a_post_writes_the_claim_both_checkers_read_and_its_record() {
    let mut github = FakeGitHub::new(&[]);
    let posted = RefCell::new(Vec::new());
    let (record, out) = post_with(&github, "repair-lane/repair-2", &posted).expect("post");
    let line = "repair-claim: repair-lane/repair-2 until 2026-11-16T22:00:00Z";
    assert!(out.starts_with(line), "{out}");
    assert_eq!(posted.borrow()[0][3], format!("body={line}"));
    assert_eq!(
        record,
        ClaimRecord {
            repo: "generous-corp/vellum".to_owned(),
            pr: 462,
            owner: "repair-lane/repair-2".to_owned(),
            until: "2026-11-16T22:00:00Z".to_owned(),
            comment_id: 99,
        }
    );
    // This crate's parser reads it with the same owner and time.
    let lines = crate::work_claim::claim_lines(line);
    assert_eq!(lines[0].owner, "repair-lane/repair-2");
    assert_eq!(
        crate::work_claim::claim_expiry(&lines[0].until),
        Some(at(22, 0))
    );
    // And the posted comment, with its record, is this session's own.
    github.comments.push(record_json(99, line));
    let env = FenceEnv {
        records: vec![record],
        ..on(None)
    };
    assert_eq!(push(&github, &env, "fix").fence, Fence::Allow);
}

fn record_json(id: u64, body: &str) -> String {
    record(id, "2026-11-16T18:36:00Z", body)
}

#[test]
fn a_post_is_refused_over_another_live_claim_and_for_an_owner_pulp_cannot_read() {
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    let posted = RefCell::new(Vec::new());
    let error = post_with(&github, "lane-a", &posted).expect_err("held");
    assert!(error.0.contains("team-lead holds it"), "{error:?}");
    assert!(error.0.contains("shipyard claim take"), "{error:?}");
    let github = FakeGitHub::new(&[]);
    for owner in ["a:b", "a/b/c", "a b", "", "x@y", &"a".repeat(65)] {
        post_with(&github, owner, &posted).expect_err(owner);
    }
    assert!(posted.borrow().is_empty(), "nothing posted on a refusal");
    // The same owner claiming again is a renewal.
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:00:00Z", MINE)]);
    post_with(&github, "lane-a", &posted).expect("renewal");
}

fn release_with(github: &FakeGitHub, record: &ClaimRecord) -> (String, Vec<Vec<String>>) {
    release_holding(github, record, &[])
}

fn release_holding(
    github: &FakeGitHub,
    record: &ClaimRecord,
    proofs: &[ClaimProofRecord],
) -> (String, Vec<Vec<String>>) {
    let read = |repo: &str, args: &[String], timeout: Duration| github.read(repo, args, timeout);
    let io = FenceIo {
        read: &read,
        sleep: &|_| {},
        elapsed: &|| Duration::ZERO,
        now: at(18, 36),
    };
    let posted = RefCell::new(Vec::new());
    let write = |_: &str, args: &[String]| {
        posted.borrow_mut().push(args.to_vec());
        let body = args[3].strip_prefix("body=").expect("body field");
        Ok(json!({"id": 100, "body": body}).to_string())
    };
    let out = release(&io, &write, REPO, record, proofs).expect("release");
    (out, posted.into_inner())
}

#[test]
fn a_release_posts_the_named_release_while_its_comment_holds_the_claim() {
    let github = FakeGitHub::new(&[(10, "2026-11-16T18:00:00Z", MINE)]);
    let record = mine(462, 10).records.remove(0);
    let (out, posted) = release_with(&github, &record);
    assert!(out.starts_with("repair-claim-released: lane-a"), "{out}");
    assert_eq!(posted[0][1], format!("repos/{REPO}/issues/462/comments"));
}

#[test]
fn a_release_ends_a_claim_that_a_pending_head_carried_on() {
    let digest = "a".repeat(64);
    let claim = format!("{MINE}\n<!-- repair-claim-proof: sha256:{digest} -->");
    let pending = format!(
        "pending-head: lane-a {HEAD} until 2026-11-16T21:00:00Z reason=needs-host gate=macos"
    );
    let github = FakeGitHub::new(&[
        (10, "2026-11-16T18:00:00Z", claim.as_str()),
        (11, "2026-11-16T18:10:00Z", pending.as_str()),
    ]);
    let record = mine(462, 10).records.remove(0);
    let proof = |digest: String| ClaimProofRecord {
        repo: REPO.to_owned(),
        pr: 462,
        digest,
    };
    let (out, posted) = release_holding(&github, &record, &[proof(digest)]);
    assert!(out.starts_with("repair-claim-released: lane-a"), "{out}");
    assert_eq!(posted.len(), 1);
    // Another worktree's claim under the same name stays.
    let (_, posted) = release_holding(&github, &record, &[proof("b".repeat(64))]);
    assert!(posted.is_empty());
}

#[test]
fn a_stale_record_s_release_posts_nothing_over_another_session_s_reclaim() {
    // Comment 12 is another session's claim under the same owner name.
    let github = FakeGitHub::new(&[
        (
            10,
            "2026-11-16T18:00:00Z",
            "repair-claim: lane-a until 2026-11-16T18:30:00Z",
        ),
        (12, "2026-11-16T18:31:00Z", MINE),
    ]);
    let record = mine(462, 10).records.remove(0);
    let (out, posted) = release_with(&github, &record);
    assert!(posted.is_empty(), "posted {posted:?}");
    assert!(out.contains("posted nothing"), "{out}");
}

#[test]
fn a_record_exempts_only_its_own_owner_s_line_in_a_shared_comment() {
    // One comment carries two owners' claim lines; lane-a's record names it.
    let github = FakeGitHub::new(&[(
        10,
        "2026-11-16T18:00:00Z",
        "repair-claim: lane-a until 2026-11-16T22:00:00Z\nrepair-claim: lane-b until 2026-11-16T22:00:00Z",
    )]);
    let text = refused(&push(&github, &mine(462, 10), "fix").fence).to_owned();
    assert!(text.contains("by lane-b"), "{text}");
}

#[test]
fn until_reads_a_time_or_a_duration_and_stays_within_a_day() {
    let now = at(18, 36);
    assert_eq!(parse_until("2h", now), Ok(at(20, 36)));
    assert_eq!(parse_until("90m", now), Ok(at(20, 6)));
    assert_eq!(parse_until("1h30m", now), Ok(at(20, 6)));
    assert_eq!(parse_until("2026-11-16T22:00Z", now), Ok(at(22, 0)));
    for bad in ["m", "h", "", "soon", "2026-11-16T18:00Z", "25h", "-5m"] {
        assert!(parse_until(bad, now).is_err(), "{bad}");
    }
    assert_eq!(claim_time(at(22, 0)), "2026-11-16T22:00:00Z");
}

/// Generous-Corp/pulp#13127 (2026-11-30): the repair lane claimed and pushed a
/// `shipyard:hold` security fix over its owner's reviewed work.
const REPAIR_LANE: &str = "repair-lane/repair";

fn repair_lane(enabled: bool) -> FenceEnv {
    FenceEnv {
        owner: Some(REPAIR_LANE.to_owned()),
        enabled,
        records: Vec::new(),
        proofs: Vec::new(),
    }
}

#[test]
fn a_repair_lane_does_not_claim_a_held_pull_request() {
    let posted = RefCell::new(Vec::new());
    for held in [
        "shipyard:hold",
        "shipyard:no-auto-merge",
        "Shipyard:Hold",
        "owner-decision",
        "PARKED/linux",
    ] {
        let github = FakeGitHub::new(&[]);
        github.labels.borrow_mut().push(held.to_owned());
        let error = post_with(&github, REPAIR_LANE, &posted).expect_err(held);
        assert!(error.0.contains("hold-label"), "{error:?}");
        assert!(error.0.contains(held), "{error:?}");
        // The pull request's owner still claims its own held work.
        post_with(&github, "team-lead", &posted).expect("the owner claims a held PR");
    }
    assert_eq!(posted.borrow().len(), 5, "only the owner's claims posted");
    // Unheld, the repair lane claims as before.
    let github = FakeGitHub::new(&[]);
    github.labels.borrow_mut().push("bug".to_owned());
    post_with(&github, REPAIR_LANE, &posted).expect("unheld PR is claimed");
}

#[test]
fn a_hold_label_added_after_the_claim_stops_the_repair_lane_s_push() {
    let github = FakeGitHub::new(&[]);
    // Selected and claimed while unheld: the push check allows it, with the
    // fence switch off or on.
    for enabled in [false, true] {
        assert_eq!(
            push(&github, &repair_lane(enabled), "fix").fence,
            Fence::Allow
        );
    }
    // The owner labels it before the lane pushes.
    github.labels.borrow_mut().push("shipyard:hold".to_owned());
    for enabled in [false, true] {
        let outcome = push(&github, &repair_lane(enabled), "fix");
        let text = refused(&outcome.fence);
        assert!(text.contains("hold-label"), "{text}");
        assert!(text.contains("#462 carries `shipyard:hold`"), "{text}");
        assert!(
            text.contains("repair-claim-released: repair-lane/repair"),
            "{text}"
        );
    }
    // With this worktree's claim record, it names the release command.
    let env = FenceEnv {
        records: vec![ClaimRecord {
            repo: REPO.to_ascii_lowercase(),
            pr: 462,
            owner: REPAIR_LANE.to_owned(),
            until: "2026-11-16T22:00:00Z".to_owned(),
            comment_id: 7,
        }],
        ..repair_lane(false)
    };
    let outcome = push(&github, &env, "fix");
    assert!(
        refused(&outcome.fence)
            .contains("shipyard claim release --repo Generous-Corp/vellum --pr 462"),
        "{outcome:?}"
    );
}

#[test]
fn the_owner_still_pushes_to_its_held_pull_request() {
    let github = FakeGitHub::new(&[]);
    github.labels.borrow_mut().push("shipyard:hold".to_owned());
    // The fence off: nothing is read for a session that is not a repair lane.
    let outcome = push(&github, &FenceEnv::default(), "fix");
    assert_eq!(outcome.fence, Fence::Disabled);
    assert_eq!(github.calls.get(), 0);
    // The fence on: the owner lane's push is judged on claims alone.
    assert_eq!(
        push(&github, &on(Some("team-lead")), "fix").fence,
        Fence::Allow
    );
}

#[test]
fn a_repair_lane_push_fails_closed_when_labels_cannot_be_read() {
    let github = FakeGitHub::new(&[]);
    github.fail_reads.set(2);
    let outcome = push(&github, &repair_lane(false), "fix");
    let text = refused(&outcome.fence);
    assert!(text.contains("could not read whether"), "{text}");
}

#[test]
fn repair_lane_owners_are_the_fleet_pass_repair_signers() {
    for owner in [
        "repair-lane/repair",
        "repair-lane/repair-2",
        "drain-operator/operator",
        "repair-lane",
    ] {
        assert!(is_repair_lane(owner), "{owner}");
    }
    for owner in [
        "team-lead",
        "pulp-review/reviewer",
        "lane-a",
        "repair-lanes/x",
        "",
    ] {
        assert!(!is_repair_lane(owner), "{owner}");
    }
}

#[test]
fn a_repair_lane_does_not_take_a_claim_on_a_held_pull_request() {
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    let posted = RefCell::new(Vec::new());
    // Unheld: the repair lane takes the lead's claim.
    take_with(&github, Some(REPAIR_LANE), "team-lead", &posted).expect("unheld take");
    assert_eq!(posted.borrow().len(), 1);
    github.labels.borrow_mut().push("shipyard:hold".to_owned());
    let error = take_with(&github, Some(REPAIR_LANE), "team-lead", &posted).expect_err("held");
    assert!(error.0.contains("hold-label"), "{error:?}");
    assert!(error.0.contains("shipyard:hold"), "{error:?}");
    assert_eq!(posted.borrow().len(), 1, "nothing posted on a held take");
    // Another owner still takes it.
    take_with(&github, Some("vellum-lead"), "team-lead", &posted).expect("owner take");
}

/// A repair lane's live claim on PR 462, posted the way fleet-pass posts it.
const LANE_CLAIM: &str = "repair-claim: repair-lane/repair until 2026-11-16T22:00:00Z";

#[test]
fn a_non_repair_pusher_is_allowed_past_a_repair_lane_claim() {
    // Generous-Corp/pulp#13127 and #13146 (2026-11-30): the owner lane's push
    // was refused by the repair lane's claim until it expired.
    for lane_claim in [
        LANE_CLAIM,
        "repair-claim: drain-operator/operator until 2026-11-16T22:00:00Z",
        "repair-claim: Repair-Lane/repair-2 (rebase) until 2026-11-16T22:00:00Z",
    ] {
        let github = FakeGitHub::new(&[(5, "2026-11-16T18:00:00Z", lane_claim)]);
        for owner in [None, Some("team-lead"), Some("c4a-row2b")] {
            let outcome = push(&github, &on(owner), "fix");
            assert_eq!(outcome.fence, Fence::Allow, "{owner:?} over {lane_claim}");
            assert_eq!(outcome.notes.len(), 1, "{:?}", outcome.notes);
            assert!(
                outcome.notes[0]
                    .contains("a pusher that is not a repair lane supersedes repair-lane claim"),
                "{:?}",
                outcome.notes
            );
            assert!(
                outcome.notes[0].contains("(comment 5)"),
                "{:?}",
                outcome.notes
            );
        }
    }
    // A claim a repair lane took from the owner gives way too.
    let github = FakeGitHub::new(&[
        (1, "2026-11-16T18:00:00Z", INCIDENT),
        (
            2,
            "2026-11-16T18:10:00Z",
            "repair-claim-taken: repair-lane/repair from team-lead reason=steward escalated",
        ),
    ]);
    let outcome = push(&github, &on(None), "fix");
    assert_eq!(outcome.fence, Fence::Allow, "{outcome:?}");
    assert!(
        outcome.notes[0].contains("repair-lane claim repair-lane/repair"),
        "{:?}",
        outcome.notes
    );
}

#[test]
fn a_repair_lane_is_still_refused_by_another_repair_lane_s_claim() {
    let github = FakeGitHub::new(&[(5, "2026-11-16T18:00:00Z", LANE_CLAIM)]);
    for owner in ["repair-lane/repair-2", "drain-operator/operator"] {
        let text = refused(&push(&github, &on(Some(owner)), "fix").fence).to_owned();
        assert!(
            text.contains("live repair claim by repair-lane/repair"),
            "{text}"
        );
    }
    // A lane that recorded its claim with `claim post` but exported no
    // owner still ranks as a repair lane.
    let env = FenceEnv {
        owner: None,
        enabled: true,
        records: vec![ClaimRecord {
            repo: REPO.to_ascii_lowercase(),
            pr: 463,
            owner: "repair-lane/repair-2".to_owned(),
            until: "2026-11-16T22:00:00Z".to_owned(),
            comment_id: 9,
        }],
        proofs: Vec::new(),
    };
    refused(&push(&github, &env, "fix").fence);
    // The lane's own claim does not refuse it.
    assert_eq!(
        push(&github, &on(Some(REPAIR_LANE)), "fix").fence,
        Fence::Allow
    );
}

#[test]
fn a_non_repair_claim_still_blocks_every_other_pusher() {
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    for owner in [None, Some("vellum-lead"), Some(REPAIR_LANE)] {
        refused(&push(&github, &on(owner), "fix").fence);
    }
    // Beside a repair-lane claim, the other claim still refuses, and no
    // supersede note is printed for a push that does not go ahead.
    let github = FakeGitHub::new(&[
        (5, "2026-11-16T18:00:00Z", LANE_CLAIM),
        (6, "2026-11-16T18:05:00Z", INCIDENT),
    ]);
    let outcome = push(&github, &on(Some("vellum-lead")), "fix");
    assert!(
        refused(&outcome.fence).contains("live repair claim by team-lead"),
        "{outcome:?}"
    );
    assert!(outcome.notes.is_empty(), "{:?}", outcome.notes);
}

#[test]
fn the_hold_label_still_stops_a_repair_lane_while_the_owner_passes_its_claim() {
    let github = FakeGitHub::new(&[(5, "2026-11-16T18:00:00Z", LANE_CLAIM)]);
    github.labels.borrow_mut().push("shipyard:hold".to_owned());
    for enabled in [false, true] {
        let outcome = push(&github, &repair_lane(enabled), "fix");
        assert!(
            refused(&outcome.fence).contains("hold-label"),
            "{outcome:?}"
        );
    }
    let outcome = push(&github, &on(Some("team-lead")), "fix");
    assert_eq!(outcome.fence, Fence::Allow, "{outcome:?}");
}

#[test]
fn an_unset_owner_passing_a_repair_lane_claim_is_warned_it_may_be_a_lane() {
    // A repair lane that lost its SHIPYARD_CLAIM_OWNER export used to be
    // refused by its own claim; now it passes, so the note must tell it.
    let github = FakeGitHub::new(&[(5, "2026-11-16T18:00:00Z", LANE_CLAIM)]);
    let outcome = push(&github, &on(None), "fix");
    assert_eq!(outcome.fence, Fence::Allow, "{outcome:?}");
    assert_eq!(outcome.notes.len(), 1, "{:?}", outcome.notes);
    let note = &outcome.notes[0];
    assert!(
        note.contains(
            "a pusher that is not a repair lane supersedes repair-lane claim repair-lane/repair"
        ),
        "{note}"
    );
    assert!(!note.contains("owner push"), "{note}");
    assert!(
        note.contains(
            "SHIPYARD_CLAIM_OWNER is unset. If you are a repair lane, your owner export is missing: do not push."
        ),
        "{note}"
    );
    // A named non-repair pusher gets no such warning.
    let outcome = push(&github, &on(Some("c4a-row2b")), "fix");
    assert!(
        !outcome.notes[0].contains("is unset"),
        "{:?}",
        outcome.notes
    );
}

#[test]
fn a_live_claim_check_labels_the_head_commit_trailer_as_metadata() {
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    *github.head_message.borrow_mut() = Some(
        "fix: x\n\nbody\n\nAgent-Identity: agent=lane-a session=s-1 host=m5 provider=codex\n"
            .to_owned(),
    );
    let (outcome, _) = run(&github, &on(Some("team-lead")), at(18, 36));
    let note = outcome
        .notes
        .iter()
        .find(|note| note.contains("metadata of the head commit Generous-Corp/vellum#462"))
        .unwrap_or_else(|| panic!("{:?}", outcome.notes));
    assert!(note.contains("not proof of who pushed"), "{note}");
    assert!(
        note.contains("Agent-Identity: agent=lane-a session=s-1"),
        "{note}"
    );
}

#[test]
fn an_expired_claim_skips_head_commit_diagnostics() {
    let github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    let (outcome, _) = run(&github, &on(Some("team-lead")), at(23, 0));
    assert_eq!(outcome.fence, Fence::Allow);
    assert_eq!(
        github.calls.get(),
        2,
        "only the PR list and comments are read"
    );
}

#[test]
fn only_a_real_trailer_is_a_head_commit_identity() {
    let id = "agent=a session=s host=h provider=p";
    let want = Some(format!("Agent-Identity: {id}"));
    assert_eq!(
        commit_trailer_identity(&format!(
            "s\n\nb\n\nCo-Authored-By: x <y>\nAgent-Identity: {id}\n"
        )),
        want
    );
    for message in [
        // The line in the subject or the body is message text.
        format!("Agent-Identity: {id}"),
        format!("s\n\nAgent-Identity: {id}\n\nnot a trailer block"),
        format!("fix Agent-Identity: {id}\n\nmore text"),
        // A trailer paragraph that holds prose is not a trailer block.
        format!("s\n\nsome prose\nAgent-Identity: {id}"),
        // Two trailers, a malformed value, a forged extra key.
        format!("s\n\nAgent-Identity: {id}\nAgent-Identity: {id}"),
        "s\n\nAgent-Identity: agent=a host=h".to_owned(),
        format!("s\n\nAgent-Identity: {id} x=y"),
    ] {
        assert_eq!(commit_trailer_identity(&message), None, "{message:?}");
    }
}

#[test]
fn optional_diagnostics_never_spend_the_time_a_later_ref_needs() {
    // Each read costs 4s of the 15s deadline. PR 462's claim check takes
    // two reads after listing; if its head and commit reads came first, PR
    // 463's would run out of time and the push would fail open.
    let mut github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", INCIDENT)]);
    github.read_cost = Duration::from_secs(4);
    github.other = vec![record(
        10,
        "2026-11-16T18:00:00Z",
        "repair-claim: someone-else until 2026-11-16T22:00Z",
    )];
    *github.head_message.borrow_mut() = Some("fix: x\n".to_owned());
    let read = |repo: &str, args: &[String], timeout: Duration| github.read(repo, args, timeout);
    let sleep = |delay: Duration| github.clock.set(github.clock.get() + delay);
    let elapsed = || github.clock.get();
    let io = FenceIo {
        read: &read,
        sleep: &sleep,
        elapsed: &elapsed,
        now: at(18, 36),
    };
    let outcome = check_push(
        &io,
        &on(Some("team-lead")),
        REPO,
        &["fix".to_owned(), "other".to_owned()],
    );
    assert!(
        matches!(outcome.fence, Fence::Refuse(_)),
        "the later ref's claim must be decided, got {outcome:?}"
    );
}

#[test]
fn a_refusal_names_the_claimant_identity_the_comment_carries() {
    let github = FakeGitHub::new(&[(
        1,
        "2026-11-16T18:17:00Z",
        "<!-- shipyard-identity: agent=lane-a session=s-1 host=m5 provider=codex -->\nrepair-claim: team-lead (repair-462-allowlist) until 2026-11-16T22:00Z",
    )]);
    let fence = check(&github, None, at(18, 36));
    assert!(
        refused(&fence).contains("(text on the comment; unverified, GitHub timestamps cannot rule out an edit in the second it was posted) agent=lane-a session=s-1 host=m5 provider=codex"),
        "{fence:?}"
    );
}

#[test]
fn a_refusal_names_no_claimant_without_a_known_bot_poster() {
    let body = "<!-- shipyard-identity: agent=lane-a session=s-1 host=m5 provider=codex -->\nrepair-claim: team-lead (x) until 2026-11-16T22:00Z";
    for (kind, login) in [
        ("Bot", None),
        ("User", Some("x[bot]")),
        ("Bot", Some("someone")),
    ] {
        let mut github = FakeGitHub::new(&[(1, "2026-11-16T18:17:00Z", body)]);
        let mut value = json!({"id": 1, "type": kind, "association": "OWNER",
            "at": "2026-11-16T18:17:00Z", "edited": false, "body": body});
        if let Some(login) = login {
            value["login"] = login.into();
        }
        github.comments = vec![value.to_string()];
        let fence = check(&github, None, at(18, 36));
        assert!(
            !refused(&fence).contains("claimant"),
            "{kind} {login:?}: {fence:?}"
        );
    }
}

#[test]
fn repair_push_rechecks_claims_even_when_the_optional_fence_is_off() {
    let mut github = FakeGitHub::new(&[]);
    let lane = repair_lane(false);
    assert!(!matches!(
        push(&github, &lane, "fix").fence,
        Fence::Refuse(_)
    ));
    github
        .comments
        .push(record(17, "2026-11-16T18:17:00Z", INCIDENT));
    let outcome = push(&github, &lane, "fix");
    assert!(refused(&outcome.fence).contains("team-lead"));
}

#[test]
fn repair_push_rechecks_claim_read_failures_as_holds() {
    let github = FakeGitHub::new(&[]);
    let read = |repo: &str, args: &[String], timeout: Duration| {
        if args.iter().any(|arg| arg.ends_with("/comments")) {
            Err("unavailable".to_owned())
        } else {
            github.read(repo, args, timeout)
        }
    };
    let io = FenceIo {
        read: &read,
        sleep: &|_| {},
        elapsed: &|| Duration::ZERO,
        now: at(18, 36),
    };
    let outcome = check_push(&io, &repair_lane(false), REPO, &["fix".to_owned()]);
    assert!(refused(&outcome.fence).contains("unavailable"));
}
