//! `shipyard security` through the binary, where nothing needs the network.

use std::path::Path;
use std::process::Command;

fn last(root: &Path, more: &[&str]) -> (Option<i32>, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_shipyard"))
        .arg("--global-dir")
        .arg(root.join("global"))
        .arg("--state-dir")
        .arg(root.join("state"))
        .args(["security", "--last"])
        .args(more)
        .current_dir(root)
        .output()
        .expect("run");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

#[test]
fn last_answers_from_the_host_alone() {
    let root = tempfile::tempdir().expect("dir");
    std::fs::create_dir_all(root.path().join("global")).expect("dir");
    let (code, text) = last(root.path(), &[]);
    assert_eq!(code, Some(9), "{text}");
    assert_eq!(
        text,
        "security: this host does not gather ([security.delivery] enabled is not set)\n"
    );

    std::fs::write(
        root.path().join("global/config.toml"),
        "[security.delivery]\nenabled = true\n",
    )
    .expect("write");
    let (code, text) = last(root.path(), &[]);
    assert_eq!(code, Some(9), "{text}");
    assert_eq!(text, "security: no saved result on this host yet\n");

    let (code, text) = last(root.path(), &["--repo", "o/r", "--json"]);
    assert_eq!(code, Some(9), "{text}");
    let json: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(json["schema"], "shipyard-security-last/v1");
    assert_eq!(json["opted_in"], true);
    assert_eq!(json["repos"][0]["repo"], "o/r");
    assert_eq!(json["repos"][0]["status"], "missing");

    let (code, text) = last(root.path(), &["--repo", "o/r?x=1"]);
    assert_eq!((code, text.as_str()), (Some(1), ""));
}

/// A `gh` that answers for one repository with one alert of each kind and no
/// manifest, so nothing reaches OSV.
#[cfg(unix)]
const FAKE_GH: &str = r#"#!/bin/sh
for path; do :; done
ok() { printf 'HTTP/2.0 200 OK\r\n\r\n%s' "$1"; exit 0; }
case "$path" in
  repos/o/r) ok '{"default_branch":"main"}' ;;
  repos/o/r/dependabot/alerts*) ok '[{"number":7}]' ;;
  repos/o/r/code-scanning/alerts*) ok '[{"number":3}]' ;;
  repos/o/r/code-scanning/analyses*) ok '[]' ;;
esac
printf 'HTTP/2.0 404 Not Found\r\n\r\n{"message":"Not Found"}'
exit 1
"#;

#[cfg(unix)]
#[test]
fn a_dry_run_previews_the_configured_repositories_and_writes_nothing() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().expect("dir");
    let bin = root.path().join("bin");
    std::fs::create_dir_all(&bin).expect("dir");
    std::fs::write(bin.join("gh"), FAKE_GH).expect("write");
    std::fs::set_permissions(bin.join("gh"), std::fs::Permissions::from_mode(0o755)).expect("mode");
    std::fs::create_dir_all(root.path().join("global")).expect("dir");
    std::fs::write(
        root.path().join("global/config.toml"),
        "[security.delivery]\nrepos = [\"o/r\"]\n",
    )
    .expect("write");
    let output = Command::new(env!("CARGO_BIN_EXE_shipyard"))
        .arg("--global-dir")
        .arg(root.path().join("global"))
        .arg("--state-dir")
        .arg(root.path().join("state"))
        .args(["security", "--deliver", "--dry-run"])
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("HOME", root.path())
        .env("SHIPYARD_GITHUB_READS", "gh")
        .current_dir(root.path())
        .output()
        .expect("run");
    let text = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{text}{errors}");
    assert!(
        text.starts_with("o/r: would not send: this host is not [merge_queue] mutation_machine\n"),
        "{text}{errors}"
    );
    assert!(
        text.contains("new open findings: Dependabot 1, code scanning 1"),
        "{text}"
    );
    assert!(
        text.ends_with("note: [security.delivery] enabled is not set on this host\n"),
        "{text}"
    );
    assert!(!root.path().join("state/security").exists());
}
