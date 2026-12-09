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

#[test]
fn pr_json_keeps_gate_output_on_stderr() {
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
    let ssh = root.join("ssh");
    executable(
        &ssh,
        r#"#!/bin/sh
for arg do
    case "$arg" in
        git-upload-pack\ *) exec git upload-pack "$SHIPYARD_FIXTURE_REMOTE" ;;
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
    'api repos/o/r/compare/'*) echo '{"files":[]}' ;;
    'pr list') echo '[]' ;;
    'pr create') echo 'https://github.com/o/r/pull/88' ;;
    'pr view')
        head=$(git rev-parse HEAD) || exit 3
        echo '{"number":88,"url":"https://github.com/o/r/pull/88","title":"Feature","state":"OPEN","headRefName":"feature/test","baseRefName":"main","headRefOid":"'"$head"'"}' ;;
    *) exit 2 ;;
esac
"#,
    );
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

    let output = fixture_command(env!("CARGO_BIN_EXE_shipyard"), root)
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
        ])
        .output()
        .expect("shipyard pr");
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
