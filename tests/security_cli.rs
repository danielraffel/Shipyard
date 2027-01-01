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

/// Run `--deliver --dry-run` against [`FAKE_GH`] and expect success.
#[cfg(unix)]
fn dry_run(root: &Path, config: &str) -> String {
    use std::os::unix::fs::PermissionsExt;

    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).expect("dir");
    std::fs::write(bin.join("gh"), FAKE_GH).expect("write");
    std::fs::set_permissions(bin.join("gh"), std::fs::Permissions::from_mode(0o755)).expect("mode");
    std::fs::create_dir_all(root.join("global")).expect("dir");
    std::fs::write(root.join("global/config.toml"), config).expect("write");
    let output = Command::new(env!("CARGO_BIN_EXE_shipyard"))
        .arg("--global-dir")
        .arg(root.join("global"))
        .arg("--state-dir")
        .arg(root.join("state"))
        .args(["security", "--deliver", "--dry-run"])
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("HOME", root)
        .env("SHIPYARD_GITHUB_READS", "gh")
        .current_dir(root)
        .output()
        .expect("run");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let errors = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{text}{errors}");
    text
}

#[cfg(unix)]
#[test]
fn a_dry_run_previews_the_configured_repositories_and_writes_nothing() {
    let root = tempfile::tempdir().expect("dir");
    let text = dry_run(root.path(), "[security.delivery]\nrepos = [\"o/r\"]\n");
    assert!(
        text.starts_with("o/r: would not send: this host is not [merge_queue] mutation_machine\n"),
        "{text}"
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

#[cfg(unix)]
#[test]
fn a_dry_run_shows_a_reminder_that_is_due_unless_reminders_are_off() {
    let root = tempfile::tempdir().expect("dir");
    let saved = root.path().join("state/security");
    std::fs::create_dir_all(&saved).expect("dir");
    // Told long ago of everything the fake still reports.
    let told = serde_json::json!({
        "schema": "shipyard-security-saved/v1",
        "repo": "o/r",
        "cycle": 0,
        "attempts": 1,
        "last_attempt_at": "2020-01-01T00:00:00Z",
        "observation": null,
        "report": null,
        "delivery": {
            "delivered": [
                {"kind": "dependabot", "number": 7},
                {"kind": "code", "number": 3},
            ],
            "announced": {"scans": "not_set_up"},
            "not_read": {},
            "last_send_at": null,
            "last_taken_at": "2020-01-01T00:00:00Z",
            "last_error": null,
        },
    });
    std::fs::write(saved.join("o__r.json"), told.to_string()).expect("write");
    let repos = "[security.delivery]\nrepos = [\"o/r\"]\n";
    let text = dry_run(root.path(), repos);
    assert!(
        text.contains("reminder, still open: Dependabot 1, code scanning 1."),
        "{text}"
    );
    let text = dry_run(root.path(), &format!("{repos}remind_days = 0\n"));
    assert!(text.starts_with("o/r: nothing to send\n"), "{text}");
}
