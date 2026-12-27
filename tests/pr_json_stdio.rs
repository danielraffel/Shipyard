//! End-to-end coverage for the JSON output of the PR entry point.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn fixture_command(program: &str, home: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid");
    command
}

fn git(home: &Path, cwd: &Path, args: &[&str]) {
    let output = fixture_command("git", home)
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn executable(path: &Path, script: &str) {
    fs::write(path, script).expect("script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("executable");
}

fn seed_pr_repo(home: &Path, repo: &Path, remote: &Path) {
    git(home, remote, &["init", "-q", "--bare"]);
    git(home, repo, &["init", "-q", "--initial-branch=main"]);
    git(home, repo, &["commit", "-qm", "Base", "--allow-empty"]);
    git(
        home,
        repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(home, repo, &["push", "-q", "origin", "main"]);
    git(home, repo, &["checkout", "-qb", "feature/test"]);
    git(home, repo, &["commit", "-qm", "Feature", "--allow-empty"]);
    git(
        home,
        repo,
        &["remote", "set-url", "origin", "git@github.com:o/r.git"],
    );
}

fn write_gate_fixtures(repo: &Path) {
    let scripts = repo.join("scripts");
    fs::create_dir(&scripts).expect("gate directory");
    fs::write(
        scripts.join("skill_sync_check.py"),
        "import sys\nprint('skill-sync fixture stdout')\nprint('skill-sync fixture stderr', file=sys.stderr)\n",
    )
    .expect("skill-sync stub");
    fs::write(
        scripts.join("version_bump_check.py"),
        "print('version gate fixture stdout')\n",
    )
    .expect("version stub");
    fs::write(scripts.join("versioning.json"), "{}").expect("gate config");
}

fn write_transport_fixtures(root: &Path) -> std::path::PathBuf {
    let ssh = root.join("ssh");
    executable(
        &ssh,
        r#"#!/bin/sh
for arg do
    case "$arg" in
        git-upload-pack\ *)
            if test -f "$HOME/fail-lookup"; then
                echo 'fixture post-push lookup error' >&2
                exit 2
            fi
            exec git upload-pack "$SHIPYARD_FIXTURE_REMOTE" ;;
        git-receive-pack\ *) exec git receive-pack "$SHIPYARD_FIXTURE_REMOTE" ;;
    esac
done
exit 2
"#,
    );

    let gh = root.join("gh");
    executable(
        &gh,
        r#"#!/bin/sh
case "$1 $2" in
    'api -H')
        # The implicit-stack preflight reads the base's approval policy: an
        # empty config is a repository that does not require approval.
        case "$4" in
            'repos/o/r/contents/.shipyard/config.toml?ref=main') exit 0 ;;
            *) exit 2 ;;
        esac ;;
    'api repos/o/r/compare/'*) cat "$HOME/compare.json" ;;
    'pr list')
        # The size preflight looks up an existing PR before pushing.  Arm the
        # simulated post-push lookup failure only after that push has reached
        # the synthetic remote.
        if test "${SHIPYARD_FIXTURE_FAIL_LOOKUP:-}" = 1 \
            && git --git-dir="$SHIPYARD_FIXTURE_REMOTE" show-ref --verify --quiet refs/heads/feature/test; then
            touch "$HOME/fail-lookup"
        fi
        echo '[]' ;;
    'pr create')
        touch "$HOME/created"
        if test "${SHIPYARD_FIXTURE_FAIL_CREATE:-}" = 1; then
            exit 17
        fi
        echo 'https://github.com/o/r/pull/88' ;;
    'pr view')
        head=$(git rev-parse HEAD) || exit 3
        echo '{"number":88,"url":"https://github.com/o/r/pull/88","title":"Feature","state":"OPEN","headRefName":"feature/test","baseRefName":"main","headRefOid":"'"$head"'"}' ;;
    *) exit 2 ;;
esac
"#,
    );
    ssh
}

#[derive(Clone, Copy)]
enum PrScenario {
    Default,
    RefuseNoPatch,
    PostPushLookupFailure,
    PrCreateFailure,
}

struct PrRun {
    output: std::process::Output,
    created: bool,
    pushed: bool,
}

fn run_pr(scenario: PrScenario) -> PrRun {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();
    let repo = root.join("repo");
    let remote = root.join("remote.git");
    let global = shipyard::paths::RuntimePaths::for_platform(
        shipyard::platform::Platform::current(),
        root,
        shipyard::identity::RuntimeMode::Isolated,
    )
    .global_dir;
    for directory in [&repo, &remote, &global] {
        fs::create_dir_all(directory).expect("fixture directory");
    }
    seed_pr_repo(root, &repo, &remote);
    let ssh = write_transport_fixtures(root);
    fs::write(
        global.join("config.toml"),
        r#"
[validation.default]
command = "true"

[targets.mac]
backend = "local"
platform = "macos-arm64"

[pr.provenance]
command = ["/bin/sh", "-c", "true"]
"#,
    )
    .expect("isolated config");
    write_gate_fixtures(&repo);
    let files = if matches!(scenario, PrScenario::RefuseNoPatch) {
        serde_json::json!([
            {"filename":"missing.txt","status":"modified","changes":1,"additions":1,"deletions":0}
        ])
    } else {
        serde_json::json!([])
    };
    fs::write(
        root.join("compare.json"),
        serde_json::json!({"files": files}).to_string(),
    )
    .expect("stubbed Compare response");

    let mut command = fixture_command(env!("CARGO_BIN_EXE_shipyard"), root);
    command
        .current_dir(&repo)
        .env(
            "PATH",
            std::env::join_paths([root, Path::new("/usr/bin"), Path::new("/bin")])
                .expect("fixture PATH"),
        )
        .env("GIT_SSH_COMMAND", format!("'{}'", ssh.display()))
        .env("SHIPYARD_FIXTURE_REMOTE", &remote)
        .args(["--json", "--mode", "isolated", "--global-dir"])
        .arg(&global)
        .arg("--state-dir")
        .arg(root.join("state"))
        .args([
            "pr",
            "--skip-landability",
            "--skip-target",
            "mac",
            "--no-arm",
        ]);
    match scenario {
        PrScenario::Default => {}
        PrScenario::RefuseNoPatch => {
            command.arg("--refuse-no-patch");
        }
        PrScenario::PostPushLookupFailure => {
            command.env("SHIPYARD_FIXTURE_FAIL_LOOKUP", "1");
        }
        PrScenario::PrCreateFailure => {
            command.env("SHIPYARD_FIXTURE_FAIL_CREATE", "1");
        }
    }
    let output = command.output().expect("shipyard pr");
    let pushed = fixture_command("git", root)
        .args(["show-ref", "--verify", "--quiet", "refs/heads/feature/test"])
        .current_dir(&remote)
        .status()
        .expect("check synthetic remote")
        .success();
    PrRun {
        output,
        created: root.join("created").is_file(),
        pushed,
    }
}

#[test]
fn pr_json_keeps_gate_output_on_stderr() {
    let PrRun { output, .. } = run_pr(PrScenario::Default);
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 stdout");
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 stderr");
    assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
    let envelope: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|error| panic!("{error}: {stdout}"));
    assert_eq!(envelope["pr"], 88);
    assert_eq!(envelope["validation"], "deferred");
    for line in [
        "skill-sync fixture stdout",
        "skill-sync fixture stderr",
        "version gate fixture stdout",
        "Handing off to `shipyard ship`",
        "PR provenance hook completed",
    ] {
        assert!(stderr.contains(line), "missing {line:?} in {stderr}");
    }
}

#[test]
fn pr_json_refuses_missing_patch_without_calling_pr_create() {
    let PrRun {
        output, created, ..
    } = run_pr(PrScenario::RefuseNoPatch);
    assert!(
        !created,
        "the CLI called pr create despite --refuse-no-patch"
    );
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 stderr");
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    let envelope: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON stdout");
    assert_eq!(envelope["status"], "refused-no-patch");
    assert_eq!(envelope["no_patch_check_complete"], true);
    assert_eq!(envelope["no_patch_files"][0]["filename"], "missing.txt");
}

#[test]
fn pr_json_reports_lookup_error_after_the_branch_was_pushed() {
    let PrRun {
        output,
        created,
        pushed,
    } = run_pr(PrScenario::PostPushLookupFailure);
    assert!(
        pushed,
        "expected the fixture branch to reach the local remote"
    );
    assert!(!created, "the CLI called pr create after the lookup failed");
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 stderr");
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("branch feature/test was already pushed"),
        "{stderr}"
    );
    assert!(
        stderr.contains("fixture post-push lookup error"),
        "{stderr}"
    );
}

#[test]
fn pr_json_reports_a_pr_create_failure_after_the_branch_was_pushed() {
    let PrRun {
        output,
        created,
        pushed,
    } = run_pr(PrScenario::PrCreateFailure);
    assert!(
        pushed,
        "expected the fixture branch to reach the local remote"
    );
    assert!(
        created,
        "the fixture should record the attempted PR creation"
    );
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 stderr");
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("gh pr create failed: process exited with status")
            && stderr.contains("no diagnostic"),
        "{stderr}"
    );
}
