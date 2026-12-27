//! The pending claim CLI posts through the GitHub App comment path.
#![cfg(unix)]

mod common;

use std::process::Command;

use chrono::{DateTime, Duration, Utc};

#[test]
fn pending_posts_the_claim_through_the_app_comment_path() {
    let temp = tempfile::tempdir().expect("temp");
    let root = temp.path();
    common::write_executable(
        &root.join("ghapp"),
        r#"#!/bin/sh
set -eu
[ "$GH_REPO" = danielraffel/Shipyard ]
[ "$#" -eq 4 ]
[ "$1" = api ]
[ "$2" = repos/danielraffel/Shipyard/issues/42/comments ]
[ "$3" = --raw-field ]
printf '%s\n' "$4" > "$CLAIM_CAPTURE"
printf '{"id":75293821,"body":"%s\\n<!-- shipyard-identity: agent=lane-a session=test host=m5 provider=codex -->","html_url":"https://github.com/danielraffel/Shipyard/pull/42#issuecomment-75293821"}\n' "${4#body=}"
"#,
    );
    let capture = root.join("claim");
    let head = "0123456789abcdef0123456789abcdef01234567";
    let before = Utc::now();
    let output = Command::new(env!("CARGO_BIN_EXE_shipyard"))
        .current_dir(root)
        .args(["--mode", "isolated", "--global-dir"])
        .arg(root.join("global"))
        .arg("--state-dir")
        .arg(root.join("state"))
        .args([
            "claim",
            "pending",
            "--repo",
            "danielraffel/Shipyard",
            "--pr",
            "42",
            "--head",
            head,
            "--reason",
            "needs-host",
            "--gate",
            "macOS gate",
            "--until",
            "3h",
        ])
        .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
        .env("HOME", root)
        .env("SHIPYARD_CLAIM_OWNER", "lane-a")
        .env("CLAIM_CAPTURE", &capture)
        .output()
        .expect("shipyard claim pending");
    assert!(output.status.success(), "{output:?}");
    let raw = std::fs::read_to_string(capture).expect("comment body");
    let until = raw
        .strip_prefix(&format!("body=pending-head: lane-a {head} until "))
        .and_then(|body| body.strip_suffix(" reason=needs-host gate=macOS gate\n"))
        .expect(&raw);
    assert!(until.ends_with('Z'), "{until}");
    let until = DateTime::parse_from_rfc3339(until).expect("UTC deadline");
    assert!(until > before + Duration::hours(3) - Duration::seconds(1));
    assert!(until <= Utc::now() + Duration::hours(3));
}
