//! Governance onboarding CLI tests.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn logging_gh(dir: &Path, name: &str, log: &Path) {
    let path = dir.join(name);
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\necho \"{name} $*\" >> '{}'\necho '{{}}'\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn onboard(root: &Path, extra: &[&str]) -> std::process::Output {
    let bin = root.join("bin");
    let mut gh_binary = vec![
        "--gh-binary".to_owned(),
        bin.join("ghapp").display().to_string(),
    ];
    gh_binary.extend(extra.iter().map(|arg| (*arg).to_owned()));
    onboard_with_args(root, &gh_binary)
}

fn onboard_with_args(root: &Path, extra: &[String]) -> std::process::Output {
    onboard_command(root)
        .args(extra)
        .output()
        .expect("run isolated CLI")
}

fn onboard_command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_shipyard"));
    command
        .current_dir(root)
        .args(["--mode", "isolated", "--global-dir"])
        .arg(root.join("global"))
        .arg("--state-dir")
        .arg(root.join("state"))
        .args(["governance", "onboard", "--repo", "danielraffel/spectr"])
        .env("PATH", format!("{}/bin:/usr/bin:/bin", root.display()))
        .env("HOME", root);
    command
}

#[test]
fn apply_requires_an_explicit_supported_stop_before_starting_gh() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(root.join("global")).unwrap();
    let log = root.join("gh.log");
    for name in ["gh", "ghapp", "ghread"] {
        logging_gh(&bin, name, &log);
    }

    let output = onboard(root, &["--apply"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--apply requires --through"),
        "{output:?}"
    );
    assert!(
        !log.exists(),
        "gh was started: {}",
        std::fs::read_to_string(&log).unwrap_or_default()
    );

    // Control: without --apply the same setup does reach the fake CLI.
    let output = onboard(root, &[]);
    assert_ne!(
        output.status.code(),
        Some(0),
        "the fake answers nothing usable"
    );
    assert!(log.exists(), "control: the plan reads through the fake CLI");
}

#[test]
fn an_unreadable_config_fails_instead_of_falling_back_to_ambient_gh() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(root.join("global")).unwrap();
    std::fs::create_dir_all(root.join(".shipyard")).unwrap();
    std::fs::write(
        root.join(".shipyard/config.toml"),
        "this is = = not toml [\n",
    )
    .unwrap();
    let log = root.join("gh.log");
    for name in ["gh", "ghapp", "ghread"] {
        logging_gh(&bin, name, &log);
    }

    // No --gh-binary: the identity must come from the config, and a config
    // that cannot be read must stop the plan before any CLI is started.
    let output = onboard_with_args(root, &[]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("config"),
        "{output:?}"
    );
    assert!(
        !log.exists(),
        "a gh-compatible CLI was started: {}",
        std::fs::read_to_string(&log).unwrap_or_default()
    );

    // Control: an explicit --gh-binary does not need the config.
    let output = onboard(root, &[]);
    assert_ne!(
        output.status.code(),
        Some(0),
        "the fake answers nothing usable"
    );
    assert!(log.exists(), "control: --gh-binary reaches the fake CLI");
}

#[test]
fn an_unreadable_local_overlay_fails_instead_of_falling_back_to_ambient_gh() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(root.join(".shipyard-dev.local")).unwrap();
    std::fs::write(
        root.join(".shipyard-dev.local/config.toml"),
        "this is = = not toml [\n",
    )
    .unwrap();
    let log = root.join("gh.log");
    for name in ["gh", "ghapp", "ghread"] {
        logging_gh(&bin, name, &log);
    }

    // The malformed local overlay must stop the plan before any CLI runs.
    let output = onboard_with_args(root, &[]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("config"),
        "{output:?}"
    );
    assert!(
        !log.exists(),
        "a gh-compatible CLI was started: {}",
        std::fs::read_to_string(&log).unwrap_or_default()
    );

    // Control: an explicit --gh-binary bypasses config loading by design.
    let output = onboard(root, &[]);
    assert_ne!(
        output.status.code(),
        Some(0),
        "the fake answers nothing usable"
    );
    assert!(log.exists(), "control: --gh-binary reaches the fake CLI");
}

#[test]
fn apply_reaches_approval_check_and_merge_with_a_fake_github() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(root.join("global")).unwrap();
    let log = root.join("fake.log");
    let script = bin.join("ghapp");
    std::fs::write(&script, FAKE_GITHUB).unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    for (case, refusal) in [
        ("green", ""),
        ("healthy", "review-verdict can run"),
        ("moved", "merge head differs from the evaluated head"),
        ("red", "required context CI is not green"),
        ("bytes", "onboarding bytes differ from the rendering"),
        ("blocked", "onboarding head is not mergeable"),
    ] {
        std::fs::write(&log, "").unwrap();
        let output = onboard_command(root)
            .args(["--apply", "--through", "merged"])
            .env("SHIPYARD_FAKE_CASE", case)
            .env("SHIPYARD_VERSION", env!("CARGO_PKG_VERSION"))
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env("CODEX_COMPANION_SESSION_ID", "steward")
            .output()
            .unwrap();
        let trace = std::fs::read_to_string(&log).unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.success(),
            refusal.is_empty(),
            "{case}: {error}\n{trace}"
        );
        if refusal.is_empty() {
            let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(result["step"], "merged");
            assert!(trace.contains("POST /pulls\n") && trace.contains("/check-runs?"));
        } else {
            assert!(error.contains(refusal), "{case}: {error}");
        }
        let expected = usize::from(case != "healthy") + usize::from(refusal.is_empty());
        assert_eq!(trace.matches("POST graphql\n").count(), expected);
    }
}

const FAKE_GITHUB: &str = r#"#!/usr/bin/env python3
import base64, json, os, sys
from pathlib import Path

repo = "danielraffel/spectr"
base, head, moved = "b" * 40, "a" * 40, "c" * 40
case = os.environ["SHIPYARD_FAKE_CASE"]
log = Path("fake.log")
files = Path("commit.json")
method, path = sys.argv[3:5]
path = path.removeprefix(f"repos/{repo}")
with log.open("a") as trace:
    print(method, path, file=trace)

def answer(value):
    print(json.dumps(value))
    sys.exit(0)

if method == "POST":
    body = json.loads(Path(sys.argv[-1]).read_text())
    if path == "graphql":
        if "createCommitOnBranch" in body["query"]:
            commit = body["variables"]["input"]
            assert commit["expectedHeadOid"] == base
            files.write_text(json.dumps(commit["fileChanges"]["additions"]))
            answer({"data": {"createCommitOnBranch": {"commit": {"oid": head}}}})
        assert "expectedHeadOid:$head" in body["query"]
        assert body["variables"] == {"id": "PR_test", "head": head}
        assert case == "green", case
        answer({"data": {"mergePullRequest": {"pullRequest": {"number": 1, "merged": True, "mergeCommit": {"oid": moved}}}}})
    answer({"number": 1} if path == "/pulls" else {})

ref = {"repo": {"full_name": repo}}
if not path: answer({"full_name": repo, "default_branch": "main", "archived": False})
if "/commits/v" in path: answer({"sha": head})
if path == "/git/ref/heads/main": answer({"object": {"sha": base}})
if path.startswith(("/rules/branches/", "/pulls?", "/pulls/1/reviews")) or "/statuses?" in path: answer([])
if path.endswith("required_status_checks"):
    answer({"strict": True, "checks": [{"context": name, "app_id": 15368} for name in ("CI", "review-verdict")]})
if case == "healthy" and path.startswith("/contents/.github/workflows/review-verdict.yml?"): answer("installed")
if path == "/actions/permissions": answer({"enabled": True})
if "/runs?" in path: answer({"workflow_runs": []})
if path.startswith("/contents/.shipyard/config.toml"):
    print('[auto_merge]\nreviewer_signers = ["pulp-review"]\nreviewer_stamp_sessions = ["custom-reviewer-*"]')
    sys.exit(0)
if path == "/pulls/1":
    current = moved if case == "moved" and "/check-runs?" in log.read_text() else head
    answer({"state": "open", "draft": False, "head": dict(ref, ref="fleet/onboard-" + os.environ["SHIPYARD_VERSION"], sha=current),
            "base": dict(ref, ref="main", sha=base), "user": {"type": "Bot", "login": "shipyard-local[bot]"},
            "auto_merge": None, "labels": [], "node_id": "PR_test", "mergeable": True, "mergeable_state": "blocked" if case == "blocked" else "clean"})
if path.startswith("/issues/1/comments"):
    stamp = "2026-12-21T12:49:31Z"
    answer([{"id": 1, "user": {"login": "shipyard-local[bot]", "type": "Bot"}, "author_association": "CONTRIBUTOR",
             "body": f"reviewer: pulp-review\n<!-- session: host/custom-reviewer-1 -->\nverdict: APPROVE head:{head}",
             "updated_at": stamp, "created_at": stamp}])
if path == f"/git/commits/{head}": answer({"parents": [{"sha": base}]})
if path.startswith("/git/trees/"):
    entries = [file["path"] for file in json.loads(files.read_text())] if head in path else [".shipyard/config.toml"]
    answer({"truncated": False, "tree": [{"path": p, "type": "blob", "mode": "100644", "sha": str(i)*40}
                                         for i, p in enumerate(entries, start=2 if head in path else 1)]})
if path.startswith("/git/blobs/"):
    sha = path.rsplit("/", 1)[1]
    blob = base64.b64decode(json.loads(files.read_text())[int(sha[0]) - 2]["contents"])
    answer({"content": base64.b64encode(blob + (b" " if case == "bytes" else b"")).decode(), "encoding": "base64", "sha": sha})
if "/check-runs?" in path:
    answer({"total_count": 1, "check_runs": [{"name": "CI", "app": {"id": 15368}, "head_sha": head,
           "status": "completed", "conclusion": "failure" if case == "red" else "success"}]})
print("gh: Not Found (HTTP 404)", file=sys.stderr)
sys.exit(1)
"#;
