use super::*;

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
fn proof_read_for_the_judged_pull_request_needs_no_record() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).expect("repo");
    git_must(&repo, &["init", "-q", "-b", "main"]);
    let secret = [3_u8; 32];
    let path = claim_proof_path(&repo, "example/repo", 42).expect("path");
    std::fs::write(&path, secret).expect("proof");
    assert!(read_records(&repo).is_empty());
    assert_eq!(
        read_claim_proofs(&repo, "example/repo", 42)[0].digest,
        hex::encode(Sha256::digest(secret))
    );
    assert!(read_claim_proofs(&repo, "example/repo", 43).is_empty());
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
