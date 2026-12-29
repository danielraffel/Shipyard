use super::*;
use chrono::TimeZone;
use serde_json::json;

fn script(dir: &Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    crate::test_support::write_executable_script(&path, &format!("#!/bin/sh\n{body}\n"));
    path.to_string_lossy().into_owned()
}

#[test]
#[cfg(unix)]
fn a_ghread_timeout_is_not_retried_through_ghapp() {
    let temp = tempfile::tempdir().expect("tempdir");
    let log = temp.path().join("ghapp.log");
    let ghread = script(temp.path(), "ghread", "sleep 5");
    let ghapp = script(
        temp.path(),
        "ghapp",
        &format!("echo called >> '{}'; echo ok", log.display()),
    );
    let args = vec!["api".to_owned(), "x".to_owned()];
    let error = fleet_gh_with(
        "Generous-Corp/vellum",
        &args,
        Duration::from_millis(300),
        &ghread,
        &ghapp,
    )
    .expect_err("timed out");
    assert!(error.contains("timed out"), "{error}");
    assert!(!log.exists(), "ghapp ran after a ghread timeout");
}

#[test]
#[cfg(unix)]
fn ghapp_reads_what_ghread_does_not_serve() {
    let temp = tempfile::tempdir().expect("tempdir");
    let ghread = script(temp.path(), "ghread", "exit 75");
    let ghapp = script(temp.path(), "ghapp", "echo from-ghapp");
    let missing = temp.path().join("absent").to_string_lossy().into_owned();
    let args = vec!["api".to_owned(), "x".to_owned()];
    for first in [&ghread, &missing] {
        let out = fleet_gh_with(
            "Generous-Corp/vellum",
            &args,
            Duration::from_secs(5),
            first,
            &ghapp,
        )
        .expect("fallback");
        assert_eq!(out.trim(), "from-ghapp");
    }
}

#[test]
#[cfg(unix)]
fn shipyard_pr_never_caches_claim_checks_for_the_push_hook() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).expect("repo");
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "x"]);
    git(&[
        "remote",
        "add",
        "origin",
        "git@github.com:Generous-Corp/vellum.git",
    ]);
    let gh = temp.path().join("gh");
    script(temp.path(), "gh", "exit 0");
    TEST_FENCE_ON.with(|on| on.set(true));
    let env = fence_before_push(&repo, "main", Some(&gh)).expect("allowed");
    TEST_FENCE_ON.with(|on| on.set(false));
    assert!(
        env.is_empty(),
        "a local head cannot prove remote claims stayed unchanged"
    );
    assert!(
        fence_before_push(&repo, "main", Some(&gh))
            .expect("off")
            .is_empty(),
        "nothing handed on when the fence is off"
    );
}

#[test]
fn a_remote_that_is_not_github_is_named_as_not_checked() {
    for url in [
        "m3-git:Generous-Corp/vellum.git",
        "git@gihtub.com:o/r.git",
        "/srv/git/r.git",
    ] {
        assert_eq!(
            github_target(url),
            Err(format!(
                "claim-fence: {url} is not a GitHub remote; not checked"
            ))
        );
    }
    assert_eq!(
        github_target("git@github.com:Generous-Corp/vellum.git").as_deref(),
        Ok("Generous-Corp/vellum")
    );
}

#[test]
#[cfg(unix)]
fn a_claim_record_stays_in_the_worktree_that_wrote_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let main = temp.path().join("main");
    let lane = temp.path().join("lane");
    std::fs::create_dir_all(&main).expect("main");
    let git = |dir: &Path, args: &[&str]| {
        let status = git_here(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?}");
    };
    git(&main, &["init", "-q", "-b", "main"]);
    git(&main, &["commit", "-q", "--allow-empty", "-m", "x"]);
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            &lane.to_string_lossy(),
            "-b",
            "lane",
        ],
    );
    let record = |pr: u64| ClaimRecord {
        repo: "generous-corp/vellum".to_owned(),
        pr,
        owner: "lane-a".to_owned(),
        until: "2026-11-27T22:00:00Z".to_owned(),
        comment_id: 10,
    };
    write_record(&lane, &record(462)).expect("write");
    assert_eq!(read_records(&lane), vec![record(462)]);
    assert!(
        read_records(&main).is_empty(),
        "leaked into the main worktree"
    );

    write_record(&main, &record(463)).expect("write");
    assert_eq!(read_records(&main), vec![record(463)]);
    assert_eq!(
        read_records(&lane),
        vec![record(462)],
        "leaked into the lane"
    );

    // A record in the clone's shared config is not this worktree's.
    git(
        &main,
        &[
            "config",
            "--local",
            &ClaimRecord::key("generous-corp/vellum", 464),
            &record(464).value(),
        ],
    );
    assert_eq!(read_records(&lane), vec![record(462)]);
    assert_eq!(read_records(&main), vec![record(463)]);

    remove_record(&lane, "Generous-Corp/vellum", 462).expect("remove");
    assert!(read_records(&lane).is_empty());
    assert_eq!(read_records(&main), vec![record(463)]);
}

#[test]
#[cfg(unix)]
fn claim_proof_is_private_to_the_worktree_and_replaced_on_renewal() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).expect("repo");
    git_must(&repo, &["init", "-q", "-b", "main"]);
    git_must(&repo, &["commit", "-q", "--allow-empty", "-m", "x"]);
    let path = claim_proof_path(&repo, "Owner/Repo", 42).expect("proof path");
    let first = [7_u8; 32];
    write_claim_proof(&path, &[first]).expect("first proof");
    assert_eq!(std::fs::read(&path).expect("read first"), first);
    assert_eq!(
        std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let second = [9_u8; 32];
    write_claim_proof(&path, &[second]).expect("renew proof");
    assert_eq!(std::fs::read(&path).expect("read second"), second);
    remove_claim_proof(&repo, "Owner/Repo", 42).expect("release proof");
    assert!(!path.exists());
}

#[test]
fn proof_read_for_the_judged_pull_request_needs_no_record() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).expect("repo");
    git_must(&repo, &["init", "-q", "-b", "main"]);
    let secret = [3_u8; 32];
    let path = claim_proof_path(&repo, "example/repo", 42).expect("path");
    write_claim_proof(&path, &[secret]).expect("proof");
    assert!(read_records(&repo).is_empty());
    assert_eq!(
        read_claim_proofs(&repo, "example/repo", 42)[0].digest,
        hex::encode(Sha256::digest(secret))
    );
    assert!(read_claim_proofs(&repo, "example/repo", 43).is_empty());
}

#[test]
#[allow(clippy::too_many_lines)]
fn failed_post_and_take_keep_the_earlier_worktree_files() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cwd = temp.path().join("repo");
    std::fs::create_dir_all(&cwd).expect("repo");
    git_must(&cwd, &["init", "-q", "-b", "main"]);
    let repo = "example/repo";
    let pr = 42;
    let old = ClaimRecord {
        repo: repo.to_owned(),
        pr,
        owner: "lane-a".to_owned(),
        until: "2026-12-28T22:00:00Z".to_owned(),
        comment_id: 7,
    };
    write_record(&cwd, &old).expect("old record");
    let path = claim_proof_path(&cwd, repo, pr).expect("path");
    let secret = [5_u8; 32];
    write_claim_proof(&path, &[secret]).expect("old proof");
    let now = Utc.with_ymd_and_hms(2026, 12, 28, 20, 0, 0).unwrap();
    let comments = [
        json!({"id": 7, "type": "User", "login": "tester", "association": "OWNER", "at": "2026-12-28T19:00:00Z", "edited": false, "body": "repair-claim: lane-a until 2026-12-28T22:00:00Z"}),
        json!({"id": 8, "type": "User", "login": "tester", "association": "OWNER", "at": "2026-12-28T19:01:00Z", "edited": false, "body": "repair-claim: lane-b until 2026-12-28T22:00:00Z"}),
    ];
    let read_post = |_: &str, _: &[String], _: Duration| Ok(comments[0].to_string());
    let io = FenceIo {
        read: &read_post,
        sleep: &|_| {},
        elapsed: &|| Duration::ZERO,
        now,
    };
    let failed_write = |_: &str, _: &[String]| Err("injected post failure".to_owned());
    let error = post_proven_claim(
        &cwd,
        &io,
        &failed_write,
        repo,
        pr,
        "lane-a",
        now + chrono::Duration::hours(1),
    )
    .expect_err("failed post");
    assert!(
        error.message().contains("injected post failure"),
        "{error:?}"
    );
    assert_eq!(read_records(&cwd), vec![old.clone()]);
    assert_eq!(read_secrets(&path).last(), Some(&secret));
    let read_take = |_: &str, _: &[String], _: Duration| Ok(comments[1].to_string());
    let io = FenceIo {
        read: &read_take,
        sleep: &|_| {},
        elapsed: &|| Duration::ZERO,
        now,
    };
    let env = FenceEnv {
        owner: Some("lane-c".to_owned()),
        enabled: true,
        records: Vec::new(),
        proofs: Vec::new(),
    };
    let error = take_proven_claim(
        &cwd,
        &io,
        &failed_write,
        &env,
        repo,
        pr,
        "lane-b",
        "holder gone",
    )
    .expect_err("failed take");
    assert!(
        error.message().contains("injected post failure"),
        "{error:?}"
    );
    assert_eq!(read_records(&cwd), vec![old.clone()]);
    assert_eq!(read_secrets(&path).last(), Some(&secret));
    let posted = std::cell::RefCell::new(String::new());
    let write = |_: &str, args: &[String]| {
        let body = args[3].strip_prefix("body=").unwrap();
        *posted.borrow_mut() = body.to_owned();
        Ok(
            json!({"id": 9, "body": body, "html_url": "https://example.test/comment/9"})
                .to_string(),
        )
    };
    // A secret that cannot be stored posts nothing.
    let blocked_temp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&blocked_temp, b"occupied").expect("block proof write");
    let error = take_proven_claim(&cwd, &io, &write, &env, repo, pr, "lane-b", "holder gone")
        .expect_err("proof write fails");
    assert!(
        error.message().contains("the proof could not be stored"),
        "{error:?}"
    );
    assert_eq!(*posted.borrow(), "");
    take_proven_claim(&cwd, &io, &write, &env, repo, pr, "lane-b", "holder gone").expect("take");
    let record = read_records(&cwd).pop().expect("take record");
    assert_eq!((record.owner.as_str(), record.comment_id), ("lane-c", 9));
    let digest = &read_claim_proofs(&cwd, repo, pr)[0].digest;
    assert!(
        posted
            .borrow()
            .contains(&format!("<!-- repair-claim-proof: sha256:{digest} -->"))
    );
    // Confirmed: only the new secret stays.
    let kept = read_secrets(&path);
    assert_eq!(kept.len(), 1);
    assert_ne!(kept[0], secret);
}

/// The comment reached GitHub, and then everything went wrong.
#[test]
fn a_posted_claim_is_provable_even_when_the_post_reports_a_failure() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cwd = temp.path().join("repo");
    std::fs::create_dir_all(&cwd).expect("repo");
    git_must(&cwd, &["init", "-q", "-b", "main"]);
    let read = |_: &str, _: &[String], _: Duration| Ok(String::new());
    let now = Utc.with_ymd_and_hms(2026, 12, 28, 20, 0, 0).unwrap();
    let io = FenceIo {
        read: &read,
        sleep: &|_| {},
        elapsed: &|| Duration::ZERO,
        now,
    };
    let posted = std::cell::RefCell::new(Vec::new());
    let lost_answer = |_: &str, args: &[String]| {
        posted.borrow_mut().push(args[3].clone());
        Err("timed out".to_owned())
    };
    let until = now + chrono::Duration::hours(1);
    for _ in 0..2 {
        post_proven_claim(&cwd, &io, &lost_answer, "o/r", 42, "lane-a", until)
            .expect_err("no answer");
    }
    let held = read_claim_proofs(&cwd, "o/r", 42);
    let posted = posted.borrow();
    assert_eq!(posted.len(), 2);
    for body in posted.iter() {
        assert!(
            held.iter().any(|proof| body.contains(&proof.digest)),
            "{body} cannot be proven"
        );
    }
}

/// Attempts that fail must not push out the secret of the claim that is live.
#[test]
fn many_failed_attempts_keep_the_live_claims_secret() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cwd = temp.path().join("repo");
    std::fs::create_dir_all(&cwd).expect("repo");
    git_must(&cwd, &["init", "-q", "-b", "main"]);
    let now = Utc.with_ymd_and_hms(2026, 12, 28, 20, 0, 0).unwrap();
    let until = now + chrono::Duration::hours(1);
    let path = claim_proof_path(&cwd, "o/r", 42).expect("path");
    let live = [5_u8; 32];
    write_claim_proof(&path, &[live]).expect("live proof");
    let io = |read| FenceIo {
        read,
        sleep: &|_| {},
        elapsed: &|| Duration::ZERO,
        now,
    };
    // Refused before anything is posted: nothing is stored.
    let held_by_other = |_: &str, _: &[String], _: Duration| {
        Ok(json!({"id": 1, "type": "User", "login": "tester", "association": "OWNER", "at": "2026-12-28T19:00:00Z", "edited": false, "body": "repair-claim: lane-b until 2026-12-28T22:00:00Z"}).to_string())
    };
    let never = |_: &str, _: &[String]| panic!("a refused claim must not post");
    post_proven_claim(
        &cwd,
        &io(&held_by_other),
        &never,
        "o/r",
        42,
        "lane-a",
        until,
    )
    .expect_err("held by another lane");
    assert_eq!(read_secrets(&path), vec![live]);
    // Posts without an answer are stored, up to the limit.
    let free = |_: &str, _: &[String], _: Duration| Ok(String::new());
    let digests = std::cell::RefCell::new(Vec::new());
    let lost = |_: &str, args: &[String]| {
        digests.borrow_mut().push(args[3].clone());
        Err("timed out".to_owned())
    };
    for _ in 0..MAX_SECRETS + 2 {
        post_proven_claim(&cwd, &io(&free), &lost, "o/r", 42, "lane-a", until)
            .expect_err("no answer");
    }
    let kept = read_secrets(&path);
    assert_eq!(kept.len(), MAX_SECRETS);
    assert_eq!(kept.last(), Some(&live));
    let newest = &read_claim_proofs(&cwd, "o/r", 42)[0].digest;
    assert!(digests.borrow().last().unwrap().contains(newest));
}

/// `claim post` under the holder's name must not replace the holder's proof.
#[test]
fn a_post_under_the_name_of_another_worktrees_claim_is_refused() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (holder, other) = (temp.path().join("holder"), temp.path().join("other"));
    for dir in [&holder, &other] {
        std::fs::create_dir_all(dir).expect("dir");
        git_must(dir, &["init", "-q", "-b", "main"]);
    }
    let now = Utc.with_ymd_and_hms(2026, 12, 28, 20, 0, 0).unwrap();
    let until = now + chrono::Duration::hours(1);
    let comments = std::cell::RefCell::new(Vec::<serde_json::Value>::new());
    let read = |_: &str, _: &[String], _: Duration| {
        Ok(comments
            .borrow()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"))
    };
    let write = |_: &str, args: &[String]| {
        let body = args[3].strip_prefix("body=").unwrap();
        let id = comments.borrow().len() + 1;
        comments.borrow_mut().push(json!({"id": id, "type": "User", "login": "tester",
            "association": "OWNER", "at": format!("2026-12-28T19:0{id}:00Z"), "edited": false, "body": body}));
        Ok(json!({"id": id, "body": body, "html_url": "https://example.test/c"}).to_string())
    };
    let io = FenceIo {
        read: &read,
        sleep: &|_| {},
        elapsed: &|| Duration::ZERO,
        now,
    };
    let post = |dir: &Path| post_proven_claim(dir, &io, &write, "o/r", 42, "lane-a", until);
    post(&holder).expect("first claim");
    let error = post(&other).expect_err("the name alone");
    assert!(
        error.message().contains("another worktree holds the claim"),
        "{error:?}"
    );
    assert_eq!(comments.borrow().len(), 1);
    post(&holder).expect("the holder renews");
}

fn git_out(dir: &Path, args: &[&str]) -> std::process::Output {
    git_here(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .expect("git")
}

fn git_must(dir: &Path, args: &[&str]) -> String {
    let output = git_out(dir, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn a_record(pr: u64) -> ClaimRecord {
    ClaimRecord {
        repo: "generous-corp/vellum".to_owned(),
        pr,
        owner: "lane-a".to_owned(),
        until: "2026-11-27T22:00:00Z".to_owned(),
        comment_id: 10,
    }
}

#[test]
#[cfg(unix)]
fn recording_a_claim_keeps_a_bare_clone_s_linked_worktree_working() {
    let temp = tempfile::tempdir().expect("tempdir");
    let source = temp.path().join("source");
    let bare = temp.path().join("bare.git");
    let lane = temp.path().join("lane");
    std::fs::create_dir_all(&source).expect("source");
    git_must(&source, &["init", "-q", "-b", "main"]);
    git_must(&source, &["commit", "-q", "--allow-empty", "-m", "x"]);
    git_must(
        temp.path(),
        &[
            "clone",
            "-q",
            "--bare",
            &source.to_string_lossy(),
            &bare.to_string_lossy(),
        ],
    );
    git_must(
        &bare,
        &[
            "worktree",
            "add",
            "-q",
            &lane.to_string_lossy(),
            "-b",
            "lane",
        ],
    );
    git_must(&lane, &["status", "--short"]);

    write_record(&lane, &a_record(462)).expect("write");
    assert_eq!(read_records(&lane), vec![a_record(462)]);
    git_must(&lane, &["status", "--short"]);
    assert_eq!(
        git_must(&lane, &["rev-parse", "--is-bare-repository"]),
        "false"
    );
    assert_eq!(
        git_must(&bare, &["rev-parse", "--is-bare-repository"]),
        "true"
    );
}

#[test]
#[cfg(unix)]
fn recording_a_claim_keeps_a_shared_core_worktree_on_the_main_worktree_only() {
    let temp = tempfile::tempdir().expect("tempdir");
    let main = temp.path().join("main");
    let gitdir = temp.path().join("repo.git");
    let lane = temp.path().join("lane");
    std::fs::create_dir_all(&main).expect("main");
    git_must(
        &main,
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--separate-git-dir",
            &gitdir.to_string_lossy(),
        ],
    );
    git_must(&main, &["commit", "-q", "--allow-empty", "-m", "x"]);
    // A git dir that names its work tree in its shared config (a submodule's
    // git dir looks like this).
    git_must(&main, &["config", "core.worktree", &main.to_string_lossy()]);
    git_must(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            &lane.to_string_lossy(),
            "-b",
            "lane",
        ],
    );
    let top = |dir: &Path| {
        std::fs::canonicalize(git_must(dir, &["rev-parse", "--show-toplevel"])).expect("top")
    };
    let lane_top = top(&lane);
    let main_top = top(&main);

    write_record(&lane, &a_record(462)).expect("write");
    assert_eq!(read_records(&lane), vec![a_record(462)]);
    assert_eq!(top(&lane), lane_top, "the lane's top level moved");
    assert_eq!(top(&main), main_top, "the main worktree's top level moved");
}

#[test]
#[cfg(unix)]
fn recording_a_claim_keeps_a_relative_core_worktree_working() {
    // A submodule's layout: the git dir lives under the superproject's
    // `.git/modules/<name>` and names its work tree (here at `vendor/sub`,
    // a path other than its name) with a relative path.
    let temp = tempfile::tempdir().expect("tempdir");
    let main = temp.path().join("super").join("vendor").join("sub");
    let gitdir = temp
        .path()
        .join("super")
        .join(".git")
        .join("modules")
        .join("sub");
    let lane = temp.path().join("lane");
    std::fs::create_dir_all(&main).expect("main");
    std::fs::create_dir_all(gitdir.parent().expect("modules")).expect("modules");
    git_must(
        &main,
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--separate-git-dir",
            &gitdir.to_string_lossy(),
        ],
    );
    git_must(&main, &["commit", "-q", "--allow-empty", "-m", "x"]);
    git_must(&main, &["config", "core.worktree", "../../../vendor/sub"]);
    git_must(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            &lane.to_string_lossy(),
            "-b",
            "lane",
        ],
    );
    let top = |dir: &Path| {
        std::fs::canonicalize(git_must(dir, &["rev-parse", "--show-toplevel"])).expect("top")
    };
    let lane_top = top(&lane);
    let main_top = top(&main);

    write_record(&lane, &a_record(462)).expect("write");
    assert_eq!(read_records(&lane), vec![a_record(462)]);
    git_must(&lane, &["status", "--short"]);
    git_must(&main, &["status", "--short"]);
    assert_eq!(top(&lane), lane_top, "the lane's top level moved");
    assert_eq!(top(&main), main_top, "the main worktree's top level moved");
}

/// A repo whose `origin` is `url`, and a `gh` stub that answers PR 462 open on
/// any branch with `labels`, logging each call.
#[cfg(unix)]
fn held_repo(
    url: &str,
    labels: &str,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).expect("repo");
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "fix"]);
    git(&["commit", "-q", "--allow-empty", "-m", "x"]);
    git(&["remote", "add", "origin", url]);
    let log = temp.path().join("gh.log");
    let gh = temp.path().join("gh");
    script(
        temp.path(),
        "gh",
        &format!(
            "echo \"$*\" >> '{}'\ncase \"$2\" in *pulls*) echo 462 ;; *labels*) printf '%s\\n' {labels} ;; *) : ;; esac",
            log.display()
        ),
    );
    (temp, repo, gh, log)
}

#[cfg(unix)]
fn lane_env(owner: Option<&str>) -> FenceEnv {
    FenceEnv {
        owner: owner.map(str::to_owned),
        enabled: false,
        records: Vec::new(),
        proofs: Vec::new(),
    }
}

#[test]
#[cfg(unix)]
fn with_the_switch_off_check_push_refuses_a_repair_lane_on_a_held_pr_only() {
    let url = "git@github.com:Generous-Corp/vellum.git";
    let (_temp, repo, gh, log) = held_repo(url, "shipyard:hold");
    let branches = vec!["fix".to_owned()];
    let lane = lane_env(Some("repair-lane/repair"));
    assert_eq!(
        check_push_exit(&repo, &lane, url, &branches, Some(&gh)),
        ExitCode::from(1),
        "a repair lane's push to a held PR is refused with the fence off"
    );
    std::fs::remove_file(&log).expect("log");
    assert_eq!(
        check_push_exit(
            &repo,
            &lane_env(Some("team-lead")),
            url,
            &branches,
            Some(&gh)
        ),
        ExitCode::SUCCESS
    );
    assert_eq!(
        check_push_exit(&repo, &lane_env(None), url, &branches, Some(&gh)),
        ExitCode::SUCCESS
    );
    assert!(
        !log.exists(),
        "nothing read for a non-repair push with the fence off"
    );
    let (_temp, repo, gh, _) = held_repo(url, "bug");
    assert_eq!(
        check_push_exit(&repo, &lane, url, &branches, Some(&gh)),
        ExitCode::SUCCESS,
        "an unheld PR is pushed"
    );
}

#[test]
#[cfg(unix)]
fn with_the_switch_off_shipyard_pr_refuses_a_repair_lane_on_a_held_pr_only() {
    let url = "git@github.com:Generous-Corp/vellum.git";
    let (_temp, repo, gh, log) = held_repo(url, "shipyard:hold");
    let refused = fence_before_push_with(
        &repo,
        "fix",
        Some(&gh),
        &lane_env(Some("repair-lane/repair")),
    )
    .expect_err("held");
    assert!(
        refused.message.contains("hold-label"),
        "{}",
        refused.message
    );
    std::fs::remove_file(&log).expect("log");
    assert!(
        fence_before_push_with(&repo, "fix", Some(&gh), &lane_env(Some("team-lead")))
            .expect("owner")
            .is_empty()
    );
    assert!(
        !log.exists(),
        "nothing read for a non-repair push with the fence off"
    );
}

#[test]
#[cfg(unix)]
fn an_unrecognised_remote_is_noted_for_others_and_refused_for_a_repair_lane() {
    let url = "m3-git:Generous-Corp/vellum.git";
    let lane = lane_env(Some("drain-operator/operator"));
    let mut others = lane_env(Some("team-lead"));
    others.enabled = true;
    assert_eq!(
        remote_target(&others, Some(url)),
        RemoteTarget::Unchecked(format!(
            "claim-fence: {url} is not a GitHub remote; not checked"
        ))
    );
    assert!(
        matches!(remote_target(&lane, Some(url)), RemoteTarget::Refused(text) if text.contains("hold-label"))
    );
    let (_temp, repo, gh, log) = held_repo(url, "shipyard:hold");
    let branches = vec!["fix".to_owned()];
    assert_eq!(
        check_push_exit(&repo, &lane, url, &branches, Some(&gh)),
        ExitCode::from(1)
    );
    assert_eq!(
        check_push_exit(&repo, &others, url, &branches, Some(&gh)),
        ExitCode::SUCCESS
    );
    assert!(fence_before_push_with(&repo, "fix", Some(&gh), &lane).is_err());
    assert!(
        fence_before_push_with(&repo, "fix", Some(&gh), &others)
            .expect("noted, not refused")
            .is_empty()
    );
    assert!(!log.exists(), "an unrecognised remote is never read");
}

/// `held_repo`, but PR 462 is unheld and carries a live claim by `claimer`.
#[cfg(unix)]
fn claimed_repo(
    url: &str,
    claimer: &str,
) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let (temp, repo, gh, _log) = held_repo(url, "bug");
    let now = Utc::now();
    let comment = serde_json::json!({
        "id": 77,
        "type": "Bot",
        "association": "NONE",
        "at": crate::claim_fence::claim_time(now - chrono::Duration::minutes(5)),
        "body": format!(
            "repair-claim: {claimer} until {}",
            crate::claim_fence::claim_time(now + chrono::Duration::hours(2))
        ),
    });
    let comments = temp.path().join("comments.json");
    std::fs::write(&comments, format!("{comment}\n")).expect("comments");
    script(
        temp.path(),
        "gh",
        &format!(
            "case \"$2 $3\" in *pulls*) echo 462 ;; *labels*) echo bug ;; *comments*) cat '{}' ;; *) : ;; esac",
            comments.display()
        ),
    );
    (temp, repo, gh)
}

#[test]
#[cfg(unix)]
fn an_owner_push_passes_a_repair_lane_claim_on_both_push_paths() {
    let url = "git@github.com:Generous-Corp/pulp.git";
    let branches = vec!["fix".to_owned()];
    let switched_on = |owner: Option<&str>| FenceEnv {
        enabled: true,
        ..lane_env(owner)
    };
    let (_temp, repo, gh) = claimed_repo(url, "repair-lane/repair");
    for owner in [None, Some("c4a-row2b")] {
        let env = switched_on(owner);
        assert_eq!(
            check_push_exit(&repo, &env, url, &branches, Some(&gh)),
            ExitCode::SUCCESS,
            "check-push lets {owner:?} past the repair lane's claim"
        );
        assert!(
            fence_before_push_with(&repo, "fix", Some(&gh), &env).is_ok(),
            "shipyard pr lets {owner:?} past the repair lane's claim"
        );
    }
    // Another repair lane is still refused on both paths.
    let lane = switched_on(Some("drain-operator/operator"));
    assert_eq!(
        check_push_exit(&repo, &lane, url, &branches, Some(&gh)),
        ExitCode::from(1)
    );
    assert!(fence_before_push_with(&repo, "fix", Some(&gh), &lane).is_err());
    // A claim by a non-repair owner still refuses the owner lane.
    let (_temp, repo, gh) = claimed_repo(url, "team-lead");
    let env = switched_on(Some("c4a-row2b"));
    assert_eq!(
        check_push_exit(&repo, &env, url, &branches, Some(&gh)),
        ExitCode::from(1)
    );
    assert!(fence_before_push_with(&repo, "fix", Some(&gh), &env).is_err());
}
