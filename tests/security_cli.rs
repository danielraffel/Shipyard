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
