//! Onboarding CLI argument and configuration checks.
#![cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
const TEST_COMMIT: &str = "abcdef0123456789abcdef0123456789abcdef01";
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
    let bin = root.join("bin");
    Command::new(env!("CARGO_BIN_EXE_shipyard"))
        .current_dir(root)
        .args(["--mode", "isolated", "--global-dir"])
        .arg(root.join("global"))
        .arg("--state-dir")
        .arg(root.join("state"))
        .args(["governance", "onboard", "--repo", "danielraffel/spectr"])
        .args(extra)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("HOME", root)
        .output()
        .expect("run isolated CLI")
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
    let base_config = "[auto_merge]\nfleet_review_required = true\nreviewer_signers = [\"pulp-review\"]\nreviewer_stamp_sessions = [\"custom-reviewer-*\"]\n";
    let rendered = shipyard::governance_onboard::render_config(Some(base_config), &[], &[], false)
        .unwrap()
        .text;
    let review = shipyard::governance_onboard::render_review_verdict(
        &shipyard::governance_onboard::ShipyardPin {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            commit: TEST_COMMIT.to_owned(),
        },
    );
    let fixture = root.join("fixture.json");
    let log = root.join("fake.log");
    let contents = serde_json::json!({
        ".github/workflows/review-verdict.yml": review,
        ".github/workflows/review-verdict-trigger.yml": shipyard::governance_onboard::REVIEW_VERDICT_TRIGGER,
        ".shipyard/config.toml": rendered,
    });
    std::fs::write(
        &fixture,
        serde_json::json!({"base": base_config, "contents": contents}).to_string(),
    )
    .unwrap();
    let script = bin.join("ghapp");
    std::fs::write(
        &script,
        r##"#!/usr/bin/env python3
import base64, json, os, sys
data = json.load(open(os.environ["SHIPYARD_FAKE_FIXTURE"])); fixture = data["contents"]
args = sys.argv[1:]
method = args[args.index("--method") + 1]
path = args[args.index("--method") + 2]
open(os.environ["SHIPYARD_FAKE_LOG"], "a").write(method + " " + path + "\\n")
if method == "POST":
    body = json.load(open(args[args.index("--input") + 1]))
    if path == "repos/danielraffel/spectr/git/refs":
        print(json.dumps({"object": {"sha": "0123456789abcdef0123456789abcdef01234567"}})); sys.exit(0)
    if path == "graphql":
        if "createCommitOnBranch" in body["query"]:
            print(json.dumps({"data": {"createCommitOnBranch": {"commit": {"oid": "abcdef0123456789abcdef0123456789abcdef01"}}}}))
        else:
            print(json.dumps({"data": {"mergePullRequest": {"pullRequest": {"number": 1, "merged": True, "mergeCommit": {"oid": "fedcba9876543210fedcba9876543210fedcba98"}}}}}))
        sys.exit(0)
    if path.endswith("/pulls"):
        print('{"number":1}'); sys.exit(0)
    print('{}'); sys.exit(0)
if path == "repos/danielraffel/spectr": print('{"full_name":"danielraffel/spectr","default_branch":"main","archived":false}')
elif "/commits/v" in path: print(json.dumps({"sha": "abcdef0123456789abcdef0123456789abcdef01"}))
elif "/git/ref/heads/main" in path: print(json.dumps({"object":{"sha":"0123456789abcdef0123456789abcdef01234567"}}))
elif "/git/ref/heads/" in path: print("gh: Not Found (HTTP 404)", file=sys.stderr); sys.exit(1)
elif "/rules/branches/" in path: print('[]')
elif path.endswith("required_status_checks"): print("gh: Branch not protected (HTTP 404)", file=sys.stderr); sys.exit(1)
elif "/contents/.shipyard/config.toml" in path: sys.stdout.write(data["base"])
elif "/contents/" in path: print("gh: Not Found (HTTP 404)", file=sys.stderr); sys.exit(1)
elif "/pulls?state=open" in path: print('[]')
elif path.endswith("/pulls/1"):
    print(json.dumps({"state":"open","draft":False,"head":{"repo":{"full_name":"danielraffel/spectr"},"ref":"fleet/onboard-" + os.environ["SHIPYARD_VERSION"] + "","sha":"abcdef0123456789abcdef0123456789abcdef01"},"base":{"repo":{"full_name":"danielraffel/spectr"},"ref":"main","sha":"0123456789abcdef0123456789abcdef01234567"},"user":{"type":"Bot","login":"app/shipyard-local"},"auto_merge":None,"labels":[],"node_id":"PR_test","mergeable":True,"mergeable_state":"clean"}))
elif "/reviews" in path: print('[]')
elif "/issues/1/comments" in path: print(json.dumps([{"id":1,"user":{"login":"shipyard-local","type":"Bot"},"author_association":"CONTRIBUTOR","body":"reviewer: pulp-review\n<!-- session: host/custom-reviewer-1 -->\nverdict: APPROVE head:abcdef0123456789abcdef0123456789abcdef01","state":"","commit_id":"","updated_at":"2026-12-21T12:49:31Z","created_at":"2026-12-21T12:49:31Z"}]))
elif "/git/commits/abcdef" in path: print(json.dumps({"parents":[{"sha":"0123456789abcdef0123456789abcdef01234567"}]}))
elif "/git/trees/012345" in path: print(json.dumps({"truncated":False,"tree":[{"path":".shipyard/config.toml","type":"blob","mode":"100644","sha":"1111111111111111111111111111111111111111"}]}))
elif "/git/trees/abcdef" in path: print(json.dumps({"truncated":False,"tree":[{"path":p,"type":"blob","mode":"100644","sha":str(i+2)*40} for i,p in enumerate(fixture)]}))
elif "/git/blobs/" in path:
    sha = path.rsplit('/',1)[1]; index = int(sha[0])-2; value = list(fixture.values())[index]
    open(os.environ["SHIPYARD_FAKE_LOG"], "a").write("blob " + sha[0] + " " + str(len(value)) + "\\n")
    print(json.dumps({"content":base64.b64encode(value.encode()).decode(),"encoding":"base64","sha":sha}))
elif "/statuses" in path: print('[]')
elif "/check-runs" in path: print('{"total_count":0,"check_runs":[]}')
elif "/labels/" in path: print("gh: Not Found (HTTP 404)", file=sys.stderr); sys.exit(1)
else: print('{}')
"##,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_shipyard"))
        .current_dir(root)
        .args(["--mode", "isolated", "--global-dir"])
        .arg(root.join("global"))
        .args(["--state-dir"])
        .arg(root.join("state"))
        .args([
            "governance",
            "onboard",
            "--repo",
            "danielraffel/spectr",
            "--apply",
            "--through",
            "merged",
        ])
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("HOME", root)
        .env("SHIPYARD_FAKE_FIXTURE", &fixture)
        .env("SHIPYARD_FAKE_LOG", &log)
        .env("SHIPYARD_VERSION", env!("CARGO_PKG_VERSION"))
        .env("CODEX_COMPANION_SESSION_ID", "steward")
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}\n{}",
        String::from_utf8_lossy(&output.stderr),
        std::fs::read_to_string(&log).unwrap_or_default()
    );
    let result = String::from_utf8_lossy(&output.stdout);
    assert!(result.contains("\"step\": \"merged\""), "{result}");
}
