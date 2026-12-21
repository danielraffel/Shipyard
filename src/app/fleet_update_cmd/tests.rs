#[cfg(unix)]
use std::{
    io::Write,
    process::{Command, Stdio},
};

#[cfg(unix)]
use super::command::{
    auth_token_command, github_api_auth_header_setup, resolver_auth_token_command,
};
use super::*;

fn host(ssh: Option<&str>, shipyard_bin: Option<&str>) -> HostClassConfig {
    let github_cli = match (ssh, shipyard_bin) {
        (Some(_), Some(binary)) => binary.rsplit_once('/').map_or_else(
            || "ghapp".to_owned(),
            |(parent, _)| format!("{parent}/ghapp"),
        ),
        (_, Some(binary)) => Path::new(binary).parent().map_or_else(
            || "ghapp".to_owned(),
            |parent| parent.join("ghapp").display().to_string(),
        ),
        _ => "/Users/ci/.local/bin/ghapp".to_owned(),
    };
    HostClassConfig {
        class: "m5".to_owned(),
        ssh: ssh.map(str::to_owned),
        cap: 2,
        tart_bin: "/opt/homebrew/bin/tart".to_owned(),
        tartci_bin: "/Users/ci/.local/bin/tartci".to_owned(),
        shipyard_bin: shipyard_bin.map(str::to_owned),
        shipyard_mode: Some("shipyard".to_owned()),
        shipyard_global_dir: Some("/Users/ci/Library/Application Support/shipyard".to_owned()),
        shipyard_state_dir: Some("/Users/ci/Library/Application Support/shipyard".to_owned()),
        github_cli: Some(github_cli),
        github_token_helper: Some(
            "/Users/ci/.config/shipyard/bin/shipyard-github-app-token".to_owned(),
        ),
        tart_home: Some("/Users/ci/VMs".to_owned()),
        labels: Vec::new(),
    }
}

#[test]
fn remote_plan_uses_absolute_binary_and_minimal_canonical_path() {
    let plan = host_update_plan(
        &host(Some("m5-lan"), Some("/Users/ci/.local/bin/shipyard")),
        "v0.137.0",
    )
    .expect("plan");
    assert!(plan.command.starts_with("/usr/bin/env -i HOME=\"$HOME\""));
    assert!(plan.command.contains("/opt/homebrew/bin"));
    assert!(plan.command.contains("/usr/bin/perl -e"));
    assert!(plan.command.contains("TERM"));
    assert!(plan.command.contains("KILL"));
    assert!(plan.command.contains("waitpid"));
    assert!(plan.command.contains(&format!(
        " {} /bin/bash -c",
        REMOTE_UPDATE_TIMEOUT.as_secs()
    )));
    assert!(plan.command.contains("/Users/ci/.local/bin/shipyard"));
    assert!(plan.command.contains("/Users/ci/.local/bin/ghapp"));
    assert!(plan.command.contains("auth helper-argv"));
    assert!(plan.command.contains("/usr/sbin/lsof"));
    assert!(plan.command.contains("/bin/ps -ww"));
    assert!(
        plan.command
            .contains("json.loads(os.environ[\"DAEMON_AUTH_PROBE\"])")
    );
    assert!(plan.command.contains("credential_argv"));
    assert!(!plan.command.contains("test -n \"$daemon_auth_probe\""));
    assert!(
        plan.command
            .contains("test \"$auth_generation_share\" = \"$HOME/.local/share\"")
    );
    assert!(plan.command.contains(
        "test /Users/ci/.config/shipyard/bin/shipyard-github-app-token = \"$HOME/.config/shipyard/bin/shipyard-github-app-token\""
    ));
    assert!(
        plan.command
            .contains(&format!("Shipyard/{}/install.sh", "2".repeat(40)))
    );
    assert!(plan.command.contains("releases/assets/11"));
    assert!(plan.command.contains("@$auth_header"));
    assert!(plan.command.contains("application/octet-stream"));
    assert!(!plan.command.contains("/releases/download/"));
    assert!(!plan.command.contains("-H @-"));
    assert!(!plan.command.contains("/usr/bin/printf 'Authorization:"));
    assert!(plan.command.contains(&"a".repeat(64)));
    assert!(plan.command.contains(&"6".repeat(64)));
    assert!(plan.command.contains("--mode shipyard"));
    assert!(
        plan.command
            .contains("/Users/ci/Library/Application Support/shipyard")
    );
    assert!(
        plan.command
            .contains("update --to v0.137.0 --check --unattended-fleet")
    );
    assert_eq!(
        plan.companion_binary,
        PathBuf::from("/Users/ci/.local/bin/shipyard-workstream-provider")
    );
    assert!(plan.companion_required);
    assert_eq!(plan.source_identity, "8".repeat(64));
    assert!(plan.command.contains("/usr/bin/shasum -a 256"));
    assert!(plan.command.contains(REMOTE_BEFORE_STATUS_PREFIX));
    assert!(plan.command.contains(REMOTE_REFRESH_PREFIX));
    assert!(plan.command.contains(REMOTE_AFTER_STATUS_PREFIX));
    assert!(plan.command.contains(REMOTE_AUTHORITY_ID_PREFIX));
    assert!(plan.command.contains(REMOTE_RELEASE_ASSET_SHA256_PREFIX));
    let status_probe = plan.command.find("before_status=").expect("status probe");
    let auth = plan.command.find("token=").expect("auth boundary");
    assert!(
        status_probe < auth,
        "status must fail before auth and install"
    );
    assert!(!plan.command.contains("observed_before="));
    let preflight = plan
        .command
        .find("staged_binary")
        .expect("staged authenticated preflight");
    let replacement = plan
        .command
        .find("SHIPYARD_INSTALL_DIR=\"$auth_generation_stage\"")
        .expect("immutable generation install destination");
    assert!(
        preflight < replacement,
        "governed config and helper must pass before binary replacement"
    );
}

#[cfg(unix)]
#[test]
fn remote_daemon_auth_probe_executes_the_typed_parser_in_a_scrubbed_environment() {
    let plan = host_update_plan(
        &host(Some("m5-lan"), Some("/Users/ci/.local/bin/shipyard")),
        "v0.137.0",
    )
    .expect("plan");
    let quoted_remote_script = plan
        .command
        .rsplit_once(" /bin/bash -c ")
        .map(|(_, script)| script)
        .expect("quoted remote script");
    let decoded = Command::new("/bin/bash")
        .args(["-c", &format!("printf '%s' {quoted_remote_script}")])
        .env_clear()
        .env("HOME", "/Users/ci")
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("decode exact remote script");
    assert!(decoded.status.success());
    let remote_script = String::from_utf8(decoded.stdout).expect("UTF-8 remote script");
    for probe in [
        "auth_generation_selector=\"$(/usr/bin/readlink /Users/ci/.local/bin/ghapp.shipyard-generation)\"",
        "auth_generation_selector_recheck=\"$(/usr/bin/readlink /Users/ci/.local/bin/ghapp.shipyard-generation)\"",
        "test \"$(/usr/bin/readlink /Users/ci/.local/bin/ghapp.shipyard-generation)\" = \"$auth_generation_selector\"",
    ] {
        assert!(
            remote_script.contains(probe),
            "remote generation and daemon receipt probes must read the stable trampoline selector",
        );
    }
    let parser_start = remote_script
        .find("DAEMON_AUTH_PROBE=\"$daemon_auth_probe\" ")
        .expect("remote daemon auth parser start");
    let parser_tail = &remote_script[parser_start..];
    let parser_end = parser_tail
        .find("\nPY\n")
        .map(|offset| offset + "\nPY\n".len())
        .expect("remote daemon auth parser end");
    let parser = &parser_tail[..parser_end];
    let run = |payload: &str| {
        Command::new("/bin/bash")
            .args([
                "-c",
                &format!("daemon_auth_probe={}\n{parser}", shlex_quote(payload)),
            ])
            .env_clear()
            .env("HOME", "/Users/ci")
            .env("PATH", "/usr/bin:/bin")
            .status()
            .expect("remote daemon auth parser probe")
    };

    let valid = serde_json::json!({
        "schema_version": 1,
        "command": "auth.helper-argv",
        "wrapper": "/Users/ci/.local/bin/ghapp",
        "repo": "danielraffel/Shipyard",
        "credential_argv": [
            "--app-id",
            "123456",
            "--private-key",
            "/Users/ci/.config/shipyard/github-app.pem",
        ],
    })
    .to_string();
    assert!(run(&valid).success(), "valid typed receipt must pass");

    let long_app_id = serde_json::json!({
        "schema_version": 1,
        "command": "auth.helper-argv",
        "wrapper": "/Users/ci/.local/bin/ghapp",
        "repo": "danielraffel/Shipyard",
        "credential_argv": [
            "--app-id",
            "123456789012345678901",
            "--private-key",
            "/Users/ci/.config/shipyard/github-app.pem",
        ],
    })
    .to_string();
    assert!(!run(&long_app_id).success(), "oversized app ID must refuse");

    assert!(
        !run(r#"{"token":"nonempty-but-untyped"}"#).success(),
        "nonempty JSON without the typed receipt contract must refuse"
    );
    assert!(
        !run("nonempty-not-json").success(),
        "nonempty malformed JSON must refuse"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn remote_rollout_uses_the_macos_user_temp_even_with_a_shared_path_collision() {
    let temp = tempfile::tempdir().expect("temp");
    let binary = temp.path().join("shipyard");
    std::fs::File::create(temp.path().join("shipyard-ghapp")).expect("shared path collision");
    crate::test_support::write_executable_script(
        &binary,
        r#"#!/bin/bash
root="${TMPDIR:-$(/usr/bin/dirname "$0")}"
if [ -f "$root/shipyard-ghapp" ]; then
    echo "ghapp: private temporary directory is not a directory" >&2
    exit 1
fi
test "$root" = "$(/usr/bin/getconf DARWIN_USER_TEMP_DIR)" || exit 1
exit 42
"#,
    );
    let plan = host_update_plan(&host(Some("m1"), binary.to_str()), "v0.525.0").expect("plan");
    let output = Command::new("/bin/bash")
        .args(["-c", &plan.command])
        .env_clear()
        .env("HOME", temp.path())
        .env("TMPDIR", temp.path())
        .output()
        .expect("run up to the first host probe");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(42), "{stderr}");
    assert!(stderr.contains("checking installed binaries"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn remote_generation_context_probe_executes_exact_mode_and_global_dir_checks() {
    let plan = host_update_plan(
        &host(Some("m5-lan"), Some("/Users/ci/.local/bin/shipyard")),
        "v0.137.0",
    )
    .expect("plan");
    let quoted_remote_script = plan
        .command
        .rsplit_once(" /bin/bash -c ")
        .map(|(_, script)| script)
        .expect("quoted remote script");
    let decoded = Command::new("/bin/bash")
        .args(["-c", &format!("printf '%s' {quoted_remote_script}")])
        .env_clear()
        .env("HOME", "/Users/ci")
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("decode exact remote script");
    assert!(decoded.status.success());
    let remote_script = String::from_utf8(decoded.stdout).expect("UTF-8 remote script");
    let parser_start = remote_script
        .find("import json, sys\npath, expected_mode, expected_global_dir")
        .expect("remote generation context parser start");
    let parser_tail = &remote_script[parser_start..];
    let parser_end = parser_tail.find("\nPY\n").expect("context parser end");
    let parser = &parser_tail[..parser_end];
    let temp = tempfile::tempdir().expect("temp dir");
    let context = temp.path().join("ghapp.shipyard-context.json");
    let generation = "7".repeat(64);
    let authority = "8".repeat(64);
    let run = |mode: &str, global_dir: &str| {
        let value = serde_json::json!({
            "schema_version": 2,
            "mode": mode,
            "global_dir": global_dir,
            "generation_id": generation,
            "authority_identity": authority,
        });
        std::fs::write(&context, value.to_string()).expect("context fixture");
        let mut child = Command::new("/usr/bin/python3")
            .args([
                "-",
                context.to_str().expect("context path"),
                "shipyard",
                "/Users/ci/Library/Application Support/shipyard",
                &generation,
                &authority,
            ])
            .env_clear()
            .env("HOME", "/Users/ci")
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::piped())
            .spawn()
            .expect("generation context parser");
        child
            .stdin
            .as_mut()
            .expect("parser stdin")
            .write_all(parser.as_bytes())
            .expect("parser body");
        child.wait().expect("parser status")
    };

    assert!(
        run("shipyard", "/Users/ci/Library/Application Support/shipyard").success(),
        "valid exact context must pass"
    );
    assert!(
        !run("direct", "/Users/ci/Library/Application Support/shipyard").success(),
        "wrong mode must refuse"
    );
    assert!(
        !run("shipyard", "/different/governed/root").success(),
        "wrong global directory must refuse"
    );
}

#[test]
fn fleet_plan_requires_ghapp_and_shipyard_to_be_siblings() {
    let mut class = host(Some("m5-lan"), Some("/Users/ci/.local/bin/shipyard"));
    class.github_cli = Some("/Users/ci/bin/ghapp".to_owned());
    let error = host_update_plan(&class, "v0.137.0").expect_err("foreign wrapper directory");
    assert!(error.message.contains("ghapp sibling of shipyard_bin"));

    class.github_cli = Some("/Users/ci/.local/bin/renamed-ghapp".to_owned());
    let error = host_update_plan(&class, "v0.137.0").expect_err("foreign wrapper name");
    assert!(error.message.contains("ghapp sibling of shipyard_bin"));
}

#[test]
fn fleet_resolver_probe_uses_exact_global_dir_before_commit() {
    let mut class = host(Some("m5-lan"), Some("/Users/ci/.local/bin/shipyard"));
    class.shipyard_global_dir = Some("/Users/ci/governed global".to_owned());
    class.shipyard_state_dir = Some("/Users/ci/governed state".to_owned());

    let plan = host_update_plan(&class, "v0.137.0").expect("differing governed dirs");
    assert!(plan.command.contains("auth_resolver_required=1"));
    assert!(!plan.command.contains("ghapp auth token"));

    assert!(plan.command.contains("/Users/ci/governed global"));
    assert!(plan.command.contains("/Users/ci/governed state"));
    assert!(plan.command.contains("$auth_wrapper.shipyard-context.json"));
    assert!(
        plan.command
            .contains("--global-dir \"$auth_global_dir\" auth helper-argv")
    );
    assert_eq!(plan.command.matches("auth helper-argv").count(), 3);
    let bootstrap_probe = plan
        .command
        .find("auth helper-argv")
        .expect("bootstrap resolver probe");
    let target_selected = plan
        .command
        .find("auth_write_phase target-selected")
        .expect("atomic selector marker");
    let committed = plan
        .command
        .find("auth_write_phase committed")
        .expect("commit marker");
    let post_install_probe = plan
        .command
        .match_indices("auth helper-argv")
        .map(|(offset, _)| offset)
        .filter(|offset| *offset < committed)
        .last()
        .expect("post-install resolver probe");
    assert!(
        bootstrap_probe < target_selected,
        "bootstrap resolver must acquire auth before artifact installation"
    );
    assert!(target_selected < post_install_probe);
    assert!(post_install_probe < committed);
}

#[cfg(unix)]
#[test]
fn auth_token_command_binds_verified_repo_in_a_scrubbed_non_checkout() {
    let temp = tempfile::tempdir().expect("tempdir");
    let wrapper = temp.path().join("auth wrapper");
    crate::test_support::write_executable_script_with_mode(
        &wrapper,
        "#!/bin/sh\n\
         test \"$#\" -eq 2\n\
         test \"$1\" = auth\n\
         test \"$2\" = token\n\
         test \"$GH_REPO\" = danielraffel/Shipyard\n\
         test -z \"${SHIPYARD_GHAPP_REPO:-}${SHIPYARD_GH_APP_REPO:-}\"\n\
         printf '%s\\n' exact-token\n",
        0o700,
    );

    let token_command = auth_token_command("danielraffel/Shipyard", &wrapper);
    let probe = format!(
        "token=\"$({token_command})\"; test \"$token\" = exact-token; test -z \"${{GH_REPO:-}}\""
    );
    let status = Command::new("/bin/bash")
        .args(["-c", &probe])
        .current_dir(temp.path())
        .env_clear()
        .status()
        .expect("scrubbed token probe");
    assert!(status.success());
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)] // One end-to-end fixture covers the complete fail-closed parser boundary.
fn resolver_auth_token_command_uses_typed_machine_credentials_in_a_scrubbed_environment() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let binary = temp.path().join("shipyard");
    let wrapper = temp.path().join("ghapp");
    let global_dir = temp.path().join("global dir");
    let private_key = temp.path().join("private-key.pem");
    let wrapper_invoked = temp.path().join("wrapper-invoked");
    std::fs::create_dir(&global_dir).expect("global dir");
    std::fs::write(&private_key, "fixture-only").expect("private key fixture");

    let resolver_payload = serde_json::json!({
        "schema_version": 1,
        "command": "auth.helper-argv",
        "wrapper": wrapper.display().to_string(),
        "repo": "danielraffel/Shipyard",
        "credential_argv": [
            "--app-id",
            "000123456",
            "--private-key",
            private_key.display().to_string(),
        ],
    })
    .to_string();
    std::fs::write(
        &binary,
        format!(
            "#!/bin/sh\n\
             test \"$1\" = --mode\n\
             test \"$2\" = shipyard\n\
             test \"$3\" = --global-dir\n\
             test \"$4\" = '{}'\n\
             test \"$5\" = auth\n\
             test \"$6\" = helper-argv\n\
             test \"$7\" = --wrapper\n\
             test \"$8\" = '{}'\n\
             test \"$9\" = --repo\n\
             test \"${{10}}\" = danielraffel/Shipyard\n\
             printf '%s\\n' '{}'\n",
            global_dir.display(),
            wrapper.display(),
            resolver_payload,
        ),
    )
    .expect("resolver fixture");
    let legacy_token = format!(
        "ghs_APP-ID_{}.{}.{}",
        "a".repeat(120),
        "b".repeat(120),
        "c".repeat(120)
    );
    assert!(legacy_token.len() > 255);
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\n\
             /usr/bin/touch '{}'\n\
             test \"$#\" -eq 7\n\
             test \"$1\" = token\n\
             test \"$2\" = --app-id\n\
             test \"$3\" = 000123456\n\
             test \"$4\" = --private-key\n\
             test \"$5\" = '{}'\n\
             test \"$6\" = --repo\n\
             test \"$7\" = danielraffel/Shipyard\n\
             test -z \"${{GH_REPO:-}}${{SHIPYARD_GHAPP_REPO:-}}${{SHIPYARD_GH_APP_REPO:-}}\"\n\
             printf '%s\\n' '{{\"token\":\"exact-token\"}}'\n",
            wrapper_invoked.display(),
            private_key.display(),
        ),
    )
    .expect("wrapper fixture");
    for executable in [&binary, &wrapper] {
        std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o700))
            .expect("fixture executable");
    }

    let token_command = resolver_auth_token_command(
        &binary,
        "shipyard",
        &global_dir,
        "v0.131.0",
        "danielraffel/Shipyard",
        &wrapper,
    );
    let probe = format!("token=\"$({token_command})\"; test \"$token\" = exact-token");
    let status = Command::new("/bin/bash")
        .args(["-c", &probe])
        .current_dir(temp.path())
        .env_clear()
        .env("HOME", temp.path())
        .env("PATH", "/usr/bin:/bin")
        .status()
        .expect("scrubbed resolver probe");
    assert!(status.success());
    assert!(wrapper_invoked.exists());
    std::fs::remove_file(&wrapper_invoked).expect("clear wrapper marker");

    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\n\
             /usr/bin/touch '{}'\n\
             test \"$#\" -eq 7\n\
             test \"$1\" = token\n\
             test \"$2\" = --app-id\n\
             test \"$3\" = 000123456\n\
             test \"$4\" = --private-key\n\
             test \"$5\" = '{}'\n\
             test \"$6\" = --repo\n\
             test \"$7\" = danielraffel/Shipyard\n\
             test -z \"${{GH_REPO:-}}${{SHIPYARD_GHAPP_REPO:-}}${{SHIPYARD_GH_APP_REPO:-}}\"\n\
             printf '%s\\n' '{}'\n",
            wrapper_invoked.display(),
            private_key.display(),
            legacy_token,
        ),
    )
    .expect("legacy wrapper fixture");
    let probe = format!("token=\"$({token_command})\"; test \"$token\" = '{legacy_token}'");
    let status = Command::new("/bin/bash")
        .args(["-c", &probe])
        .current_dir(temp.path())
        .env_clear()
        .env("HOME", temp.path())
        .env("PATH", "/usr/bin:/bin")
        .status()
        .expect("legacy wrapper bootstrap probe");
    assert!(status.success());
    assert!(wrapper_invoked.exists());
    std::fs::remove_file(&wrapper_invoked).expect("clear legacy wrapper marker");

    for legacy_output in [
        "ghp_0123456789abcdefghijklmnopqrstuv\\n",
        "ghs_too-short\\n",
        "ghs_0123456789abcdefghijklmnopqrstuv\\nextra\\n",
        "ghs_0123456789abcdefghijklmnopqrstuv",
    ] {
        std::fs::write(
            &wrapper,
            format!("#!/bin/sh\nprintf '%b' '{legacy_output}'\n"),
        )
        .expect("invalid legacy wrapper fixture");
        let output = Command::new("/bin/bash")
            .args(["-c", &token_command])
            .current_dir(temp.path())
            .env_clear()
            .env("HOME", temp.path())
            .env("PATH", "/usr/bin:/bin")
            .output()
            .expect("invalid legacy wrapper probe");
        assert!(!output.status.success(), "legacy output must refuse");
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains(legacy_output));
        assert!(String::from_utf8_lossy(&output.stderr).contains("malformed JSON or legacy token"));
    }

    for valid_but_wrong_json in ["\"ghs_0123456789abcdefghijklmnopqrstuvwxyz\"", "[]"] {
        std::fs::write(
            &wrapper,
            format!("#!/bin/sh\nprintf '%s\\n' '{valid_but_wrong_json}'\n"),
        )
        .expect("wrong-shape JSON wrapper fixture");
        let output = Command::new("/bin/bash")
            .args(["-c", &token_command])
            .current_dir(temp.path())
            .env_clear()
            .env("HOME", temp.path())
            .env("PATH", "/usr/bin:/bin")
            .output()
            .expect("wrong-shape JSON wrapper probe");
        assert!(!output.status.success(), "wrong-shape JSON must refuse");
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains(valid_but_wrong_json));
        assert!(String::from_utf8_lossy(&output.stderr).contains("malformed token"));
    }

    std::fs::write(
        &wrapper,
        format!("#!/bin/sh\nprintf '%s\\n' '{legacy_token}'\nexit 2\n"),
    )
    .expect("failed legacy wrapper fixture");
    let output = Command::new("/bin/bash")
        .args(["-c", &token_command])
        .current_dir(temp.path())
        .env_clear()
        .env("HOME", temp.path())
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("failed legacy wrapper probe");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&output.stderr).contains(&legacy_token));
    assert!(String::from_utf8_lossy(&output.stderr).contains("wrapper refused"));

    std::fs::write(&binary, "#!/bin/sh\nprintf '{'\n").expect("malformed resolver fixture");
    let output = Command::new("/bin/bash")
        .args(["-c", &token_command])
        .env_clear()
        .env("HOME", temp.path())
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("malformed resolver probe");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("shipyard fleet auth resolver returned malformed JSON")
    );
    assert!(!wrapper_invoked.exists());

    std::fs::write(
        &binary,
        format!("#!/bin/sh\nprintf '%s\\n' '{resolver_payload}'\nexit 2\n"),
    )
    .expect("failed resolver with plausible output fixture");
    let output = Command::new("/bin/bash")
        .args(["-o", "pipefail", "-c", &token_command])
        .env_clear()
        .env("HOME", temp.path())
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("failed resolver with plausible output probe");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(
            "predeploy v0.131.0 with ordinary shipyard update and migrate machine-global"
        )
    );
    assert!(!wrapper_invoked.exists());

    let invalid_payloads = [
        (
            serde_json::json!({
                "schema_version": true,
                "command": "auth.helper-argv",
                "wrapper": wrapper.display().to_string(),
                "repo": "danielraffel/Shipyard",
                "credential_argv": ["--app-id", "123456", "--private-key", private_key.display().to_string()],
            }),
            "shipyard fleet auth resolver returned an unsupported contract",
        ),
        (
            serde_json::json!({
                "schema_version": 1,
                "command": "auth.helper-argv",
                "wrapper": wrapper.display().to_string(),
                "repo": "danielraffel/Shipyard",
                "credential_argv": ["--app-id", "123456", "--private-key", private_key.display().to_string()],
                "extra": "refuse",
            }),
            "shipyard fleet auth resolver returned an unsupported contract",
        ),
        (
            serde_json::json!({
                "schema_version": 1,
                "command": "auth.helper-argv",
                "wrapper": "/foreign/ghapp",
                "repo": "danielraffel/Shipyard",
                "credential_argv": ["--app-id", "123456", "--private-key", private_key.display().to_string()],
            }),
            "shipyard fleet auth resolver returned mismatched authority",
        ),
        (
            serde_json::json!({
                "schema_version": 1,
                "command": "auth.helper-argv",
                "wrapper": wrapper.display().to_string(),
                "repo": "Generous-Corp/pulp",
                "credential_argv": ["--app-id", "123456", "--private-key", private_key.display().to_string()],
            }),
            "shipyard fleet auth resolver returned mismatched authority",
        ),
        (
            serde_json::json!({
                "schema_version": 1,
                "command": "auth.helper-argv",
                "wrapper": wrapper.display().to_string(),
                "repo": "danielraffel/Shipyard",
                "credential_argv": ["--app-id", "123456", "--private-key", format!("/{}", "x".repeat(4096))],
            }),
            "shipyard fleet auth resolver returned an invalid private-key path",
        ),
        (
            serde_json::json!({
                "schema_version": 1,
                "command": "auth.helper-argv",
                "wrapper": wrapper.display().to_string(),
                "repo": "danielraffel/Shipyard",
                "credential_argv": ["--app-id", "123456", "--private-key", "/private\nkey"],
            }),
            "shipyard fleet auth resolver returned an invalid private-key path",
        ),
    ];
    for (payload, expected_error) in invalid_payloads {
        std::fs::write(&binary, format!("#!/bin/sh\nprintf '%s\\n' '{payload}'\n"))
            .expect("invalid resolver fixture");
        let output = Command::new("/bin/bash")
            .args(["-o", "pipefail", "-c", &token_command])
            .env_clear()
            .env("HOME", temp.path())
            .env("PATH", "/usr/bin:/bin")
            .output()
            .expect("invalid resolver probe");
        assert!(!output.status.success(), "payload must refuse: {payload}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(expected_error),
            "unexpected refusal for payload {payload}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!wrapper_invoked.exists());
    }

    std::fs::write(
        &binary,
        "#!/bin/sh\n/usr/bin/python3 -c 'import sys; sys.stdout.write(\"x\" * 16385)'\n",
    )
    .expect("oversized resolver fixture");
    let output = Command::new("/bin/bash")
        .args(["-o", "pipefail", "-c", &token_command])
        .env_clear()
        .env("HOME", temp.path())
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("oversized resolver probe");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("shipyard fleet auth resolver response exceeds 16384 bytes")
    );
    assert!(!wrapper_invoked.exists());
}

#[cfg(target_os = "macos")]
#[test]
fn remote_pair_probe_rejects_mixed_or_malformed_preinstall_state() {
    let temp = tempfile::tempdir().expect("temp dir");
    let primary = temp.path().join("shipyard");
    let companion = temp.path().join(COMPANION_BINARY_NAME);
    let write_binary = |path: &Path, label: &str, version: &str| {
        crate::test_support::write_executable_script(
            path,
            &format!("#!/bin/sh\nprintf '%s\\n' '{label} {version}'\n"),
        );
    };
    write_binary(&primary, "shipyard", "0.126.2");
    let legacy_probe = remote_pair_probe(&primary, &companion, "before", None, false);
    assert!(
        Command::new("/bin/bash")
            .args(["-c", &legacy_probe])
            .status()
            .expect("legacy probe")
            .success()
    );

    write_binary(&companion, COMPANION_BINARY_NAME, "0.137.0");
    assert!(
        !Command::new("/bin/bash")
            .args(["-c", &legacy_probe])
            .status()
            .expect("mixed probe")
            .success()
    );

    write_binary(&primary, "shipyard", "0.137.0");
    let paired_probe = remote_pair_probe(&primary, &companion, "before", None, false);
    assert!(
        Command::new("/bin/bash")
            .args(["-c", &paired_probe])
            .status()
            .expect("paired probe")
            .success()
    );

    for malformed in [
        "0.126.",
        "0.0126.3",
        "0.137.0.1",
        "18446744073709551616.0.0",
    ] {
        write_binary(&primary, "shipyard", malformed);
        write_binary(&companion, COMPANION_BINARY_NAME, malformed);
        let malformed_probe = remote_pair_probe(&primary, &companion, "before", None, false);
        assert!(
            !Command::new("/bin/bash")
                .args(["-c", &malformed_probe])
                .status()
                .expect("malformed probe")
                .success(),
            "malformed preinstall version {malformed:?} must fail before rollout"
        );
    }
}

#[cfg(unix)]
#[test]
fn local_plan_preserves_host_class_daemon_context() {
    let mut class = host(None, Some("/Users/ci/.local/bin/shipyard"));
    class.shipyard_mode = Some("isolated".to_owned());
    class.shipyard_global_dir = Some("/tmp/governed config".to_owned());
    class.shipyard_state_dir = Some("/tmp/governed state".to_owned());
    let plan = host_update_plan(&class, "v0.137.0").expect("plan");
    let command = local_update_command(&plan);

    assert!(command.contains("auth_mode=isolated"));
    assert!(command.contains("auth_global_dir='/tmp/governed config'"));
    assert!(command.contains("auth_state_dir='/tmp/governed state'"));
    assert!(command.contains("SHIPYARD_INSTALL_DIR=\"$auth_generation_stage\""));
    assert!(!command.contains("--refresh-daemon"));
    let resolver_probe = command
        .find("auth helper-argv --wrapper")
        .expect("resolver probe");
    let committed = command
        .rfind("auth_write_phase committed")
        .expect("transaction commit");
    let ghapp_rate_limit = command
        .find("api rate_limit")
        .expect("ghapp rate-limit smoke");
    let ghapp_viewer = command
        .find("api graphql -f query='query { viewer { login } }'")
        .expect("ghapp viewer smoke");
    let target_select = command
        .find("auth_write_phase target-select-intent")
        .expect("target selector phase");
    let daemon_refresh = command
        .find("--json daemon refresh")
        .expect("daemon refresh");
    let lock_release = command.rfind("auth_release_lock").expect("lock release");
    assert_eq!(command.matches("--json daemon refresh").count(), 1);
    assert!(command.contains("--json daemon refresh 9>&-"));
    // The prune guard refuses non-production modes, but the fleet transaction
    // publishes generations into the production home store even for an
    // isolated host class, so the prune must run in production mode.
    assert!(
        command
            .contains("--mode shipyard --global-dir \"$auth_global_dir\" auth generations prune")
    );
    assert!(!command.contains(
        "--mode \"$auth_mode\" --global-dir \"$auth_global_dir\" auth generations prune"
    ));
    assert!(!command[..committed].contains("--json daemon refresh"));
    assert!(resolver_probe < committed);
    assert!(ghapp_rate_limit < ghapp_viewer);
    assert!(ghapp_viewer < target_select);
    assert!(committed < daemon_refresh);
    assert!(daemon_refresh < lock_release);
    assert!(command.contains("fleet-auth-support.transaction"));
    assert!(command.contains("-H \"@$auth_header\" -H 'Accept: application/octet-stream'"));
    assert!(
        command.contains("https://api.github.com/repos/danielraffel/Shipyard/releases/assets/11")
    );
    assert!(!command.contains("/releases/download/"));
    assert!(!command.contains("-H @-"));
    assert!(!command.contains("/usr/bin/printf 'Authorization:"));
}

#[cfg(unix)]
#[test]
fn rendered_plans_contain_only_the_token_resolver_not_token_material() {
    let plan = host_update_plan(
        &host(None, Some("/Users/ci/.local/bin/shipyard")),
        "v0.137.0",
    )
    .expect("plan");
    let mut json = Vec::new();
    render_plan(&mut json, true, "v0.137.0", &[plan], false).expect("rendered plan");
    let rendered = String::from_utf8(json).expect("UTF-8 plan");

    assert!(rendered.contains("auth helper-argv"));
    assert!(rendered.contains("releases/assets/11"));
    assert!(!rendered.contains("ghs_top_secret_fixture"));
    assert!(!rendered.contains("Authorization: Bearer ghs_"));
    assert!(!rendered.contains("/releases/download/"));
}

#[cfg(unix)]
#[test]
fn github_api_header_is_private_and_token_never_reaches_output() {
    let temp = tempfile::tempdir().expect("temp");
    let script = format!(
        "set -euo pipefail; staging_dir={}; token=\"$SECRET_FIXTURE\"; {}; test \"$(/bin/cat \"$auth_header\")\" = \"Authorization: Bearer $SECRET_FIXTURE\"; printf '%s\\n' safe-output",
        shlex_quote(&temp.path().display().to_string()),
        github_api_auth_header_setup(),
    );
    let output = Command::new("/bin/bash")
        .args(["-c", &script])
        .env("SECRET_FIXTURE", "ghs_top_secret_fixture")
        .output()
        .expect("header setup");
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "safe-output\n");
    assert!(output.stderr.is_empty());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("ghs_top_secret_fixture"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("ghs_top_secret_fixture"));

    let setup = github_api_auth_header_setup();
    assert!(setup.contains("printf 'Authorization: Bearer %s\\n' \"$token\""));
    assert!(!setup.contains("/usr/bin/printf"));
    assert!(!setup.contains("curl"));
}

#[cfg(unix)]
#[test]
fn github_api_header_rejects_missing_or_malformed_tokens_before_download() {
    let temp = tempfile::tempdir().expect("temp");
    for token_assignment in ["token=''", "token='token with space'"] {
        let script = format!(
            "set -euo pipefail; staging_dir={}; {token_assignment}; {}; touch {}/unexpected-download",
            shlex_quote(&temp.path().display().to_string()),
            github_api_auth_header_setup(),
            shlex_quote(&temp.path().display().to_string()),
        );
        let output = Command::new("/bin/bash")
            .args(["-c", &script])
            .output()
            .expect("rejected token");
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(output.stderr.is_empty());
        assert!(!temp.path().join("unexpected-download").exists());
        assert!(!temp.path().join("github-api-header").exists());
    }
}

#[cfg(unix)]
#[test]
fn exact_asset_shim_serves_authenticated_and_unauthenticated_installer_urls() {
    let temp = tempfile::tempdir().expect("temp");
    let shim = temp.path().join("curl-shim");
    let pinned = "a".repeat(64);
    std::fs::write(
        &shim,
        exact_asset_curl_shim("shipyard-macos-arm64", &pinned),
    )
    .expect("shim");
    let asset = temp.path().join("verified-asset");
    let output = Command::new("/bin/bash")
        .arg(&shim)
        .arg("https://api.github.com/repos/example/shipyard/releases/tags/v1.2.3")
        .env("SHIPYARD_FLEET_ASSET_PATH", &asset)
        .output()
        .expect("run shim");
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 response");
    let payload: Value =
        serde_json::from_str(stdout.lines().next().expect("release response JSON line"))
            .expect("release response JSON");
    let expected = format!("file://{}", asset.display());
    assert_eq!(
        payload.pointer("/assets/0/url").and_then(Value::as_str),
        Some(expected.as_str())
    );
    assert_eq!(
        payload
            .pointer("/assets/0/browser_download_url")
            .and_then(Value::as_str),
        Some(expected.as_str())
    );
    let manifest = temp
        .path()
        .join("verified-asset.checksums")
        .join("checksums.sha256");
    let manifest_url = format!("file://{}", manifest.display());
    assert_eq!(
        payload.pointer("/assets/1/name").and_then(Value::as_str),
        Some("checksums.sha256")
    );
    for key in ["url", "browser_download_url"] {
        assert_eq!(
            payload
                .pointer(&format!("/assets/1/{key}"))
                .and_then(Value::as_str),
            Some(manifest_url.as_str())
        );
    }
    assert_eq!(
        std::fs::read_to_string(&manifest).expect("manifest"),
        format!("{pinned}  shipyard-macos-arm64\n")
    );
}

/// Runs the repository's real install.sh through the fleet shim, the way
/// `runner fleet-update` does, so install.sh's checksum gate sees the
/// controller-pinned manifest. Returns the installer's exit status and stderr.
#[cfg(unix)]
fn install_through_fleet_shim(pinned_sha256: Option<&str>, with_token: bool) -> (bool, String) {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("temp");
    let asset_bytes = b"#!/bin/sh\necho 'shipyard 0.100.0'\n";
    let asset = temp.path().join("release-asset");
    std::fs::write(&asset, asset_bytes).expect("asset");
    let actual = format!("{:x}", Sha256::digest(asset_bytes));
    let pinned = pinned_sha256.map_or(actual, str::to_owned);
    let shim = temp.path().join("curl-exact-asset");
    std::fs::write(
        &shim,
        exact_asset_curl_shim("shipyard-linux-arm64", &pinned),
    )
    .expect("shim");
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    let install_dir = temp.path().join("bin");
    std::fs::create_dir(&install_dir).expect("install dir");
    let mut command = Command::new("/bin/bash");
    command
        .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh"))
        .env_clear()
        .env("HOME", temp.path())
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("SHIPYARD_FLEET_ASSET_PATH", &asset)
        .env("SHIPYARD_VERSION", "0.100.0")
        .env("SHIPYARD_INSTALL_DIR", &install_dir)
        .env("SHIPYARD_CURL_BIN", &shim)
        .env("SHIPYARD_INSTALL_TEST_UNAME_S", "Linux")
        .env("SHIPYARD_INSTALL_TEST_UNAME_M", "aarch64");
    if with_token {
        command.env("SHIPYARD_GITHUB_TOKEN", "fleet-test-token");
    }
    let output = command.output().expect("run install.sh");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if output.status.success() {
        assert_eq!(
            std::fs::read(install_dir.join("shipyard")).expect("installed"),
            asset_bytes
        );
        let manifest = std::fs::read_to_string(
            temp.path()
                .join("release-asset.checksums")
                .join("checksums.sha256"),
        )
        .expect("served manifest");
        assert_eq!(manifest, format!("{pinned}  shipyard-linux-arm64\n"));
    } else {
        assert!(!install_dir.join("shipyard").exists());
    }
    (output.status.success(), stderr)
}

#[cfg(unix)]
#[test]
fn real_installer_verifies_fleet_staged_asset_against_pinned_manifest() {
    for with_token in [false, true] {
        let (ok, stderr) = install_through_fleet_shim(None, with_token);
        assert!(ok, "token={with_token}: {stderr}");
    }
}

#[cfg(unix)]
#[test]
fn real_installer_refuses_fleet_staged_asset_that_misses_the_pin() {
    let (ok, stderr) = install_through_fleet_shim(Some(&"b".repeat(64)), false);
    assert!(!ok);
    assert!(
        stderr.contains("sha256 mismatch for shipyard-linux-arm64"),
        "{stderr}"
    );
}

#[test]
fn stripped_path_is_launch_environment_drift_not_absence() {
    let error = host_update_plan(&host(Some("m5"), None), "v0.137.0")
        .expect_err("remote relative lookup must fail closed");
    assert!(error.message.contains("launch-environment drift"));
    assert!(!error.message.contains("not installed"));
    assert!(!error.message.contains("absent"));
}

#[test]
fn option_like_ssh_destination_is_rejected_before_spawn() {
    let error = host_update_plan(
        &host(
            Some("-oProxyCommand=/tmp/untrusted"),
            Some("/Users/ci/.local/bin/shipyard"),
        ),
        "v0.137.0",
    )
    .expect_err("SSH option injection");
    assert!(error.message.contains("not a valid SSH destination"));
}

#[test]
fn auth_support_paths_reject_dot_and_parent_components() {
    let mut class = host(Some("m5"), Some("/Users/ci/.local/bin/shipyard"));
    class.github_token_helper =
        Some("/Users/ci/.config/shipyard/bin/../shipyard-github-app-token".to_owned());
    let error = host_update_plan(&class, "v0.137.0")
        .expect_err("parent component must fail before command construction");
    assert!(
        error
            .message
            .contains("must not contain dot or parent components")
    );

    class.github_token_helper =
        Some("/Users/ci/.config/shipyard/./bin/shipyard-github-app-token".to_owned());
    let error = host_update_plan(&class, "v0.137.0")
        .expect_err("dot component must fail before command construction");
    assert!(
        error
            .message
            .contains("must not contain dot or parent components")
    );
}

#[test]
fn daemon_context_paths_reject_controls_dot_and_parent_components() {
    for global_dir in ["/Users/ci/global/../foreign", "/Users/ci/global\nforeign"] {
        let mut class = host(Some("m5-lan"), Some("/Users/ci/.local/bin/shipyard"));
        class.shipyard_global_dir = Some(global_dir.to_owned());
        let error = host_update_plan(&class, "v0.137.0").expect_err("unsafe global dir");
        assert!(error.message.contains("normalized absolute paths"));
    }
}

#[test]
fn auth_support_paths_reject_managed_binary_and_transaction_collisions() {
    let mut class = host(Some("m5"), Some("/Users/ci/.local/bin/shipyard"));
    class.github_token_helper = Some("/Users/ci/.local/bin/shipyard".to_owned());
    let error = host_update_plan(&class, "v0.137.0")
        .expect_err("primary binary collision must fail before rollout");
    assert!(error.message.contains("must not overlap managed binaries"));

    class.github_token_helper =
        Some("/Users/ci/.local/bin/shipyard-workstream-provider".to_owned());
    let error = host_update_plan(&class, "v0.137.0")
        .expect_err("companion binary collision must fail before rollout");
    assert!(error.message.contains("must not overlap managed binaries"));

    class.github_token_helper =
        Some("/Users/ci/.local/bin/shipyard.shipyard-rollback.tmp".to_owned());
    let error = host_update_plan(&class, "v0.137.0")
        .expect_err("atomic backup temp collision must fail before rollout");
    assert!(error.message.contains("must not overlap managed binaries"));

    class.github_token_helper = Some(
        "/Users/ci/Library/Application Support/shipyard/fleet-auth-support.transaction".to_owned(),
    );
    let error = host_update_plan(&class, "v0.137.0")
        .expect_err("journal collision must fail before rollout");
    assert!(error.message.contains("or transaction state"));

    class.github_token_helper =
        Some("/Users/ci/Library/Application Support/shipyard/fleet-auth-support.guard".to_owned());
    let error = host_update_plan(&class, "v0.137.0")
        .expect_err("advisory guard collision must fail before rollout");
    assert!(error.message.contains("or transaction state"));
}

#[test]
fn remote_bootstrap_requires_absolute_governed_auth_helper() {
    let mut config = host(Some("m5-lan"), Some("/Users/ci/.local/bin/shipyard"));
    config.github_cli = Some("ghapp".to_owned());
    let error = host_update_plan(&config, "v0.137.0").expect_err("relative helper");
    assert!(
        error
            .message
            .contains("auth helper and wrapper paths must be distinct absolute paths")
    );
}

#[test]
fn remote_rollout_requires_an_explicit_daemon_context() {
    let mut config = host(Some("m5-lan"), Some("/Users/ci/.local/bin/shipyard"));
    config.shipyard_state_dir = None;
    let error = host_update_plan(&config, "v0.137.0").expect_err("missing context");
    assert!(
        error
            .message
            .contains("shipyard_state_dir is required to identify the daemon context")
    );
}

#[test]
fn remote_bootstrap_rejects_a_filename_the_installer_cannot_replace() {
    let error = host_update_plan(
        &host(Some("m5-lan"), Some("/Users/ci/.local/bin/current")),
        "v0.137.0",
    )
    .expect_err("renamed binary");
    assert!(error.message.contains("must end in /shipyard"));
}

#[cfg(unix)]
#[test]
fn local_rollout_rejects_a_filename_the_installer_cannot_replace() {
    let error = host_update_plan(
        &host(None, Some("/Users/ci/.local/bin/current")),
        "v0.137.0",
    )
    .expect_err("renamed local binary");
    assert!(error.message.contains("must end in /shipyard"));
}

/// A controller-local probe that stalls before the update command runs is a
/// before-mutation failure, so the host is not rolled back.
#[cfg(unix)]
#[test]
fn a_stalled_local_pre_probe_is_classified_before_mutation() {
    let temp = tempfile::tempdir().expect("temp dir");
    let binary = temp.path().join("shipyard");
    crate::test_support::write_executable_script(
        &binary,
        "#!/bin/sh
sleep 60
",
    );
    let plan = host_update_plan(&host(None, binary.to_str()), "v0.137.0").expect("plan");
    assert!(matches!(
        evidence::execute_plan_phased_with_timeout(&plan, Duration::from_millis(50)),
        Err(evidence::PlanPhaseError::BeforeMutation(
            PlanExecutionError::TimedOut(_)
        ))
    ));
}

#[cfg(unix)]
#[test]
fn one_stalled_host_is_terminated_at_its_bound() {
    let temp = tempfile::tempdir().expect("temp dir");
    let binary = temp.path().join("shipyard");
    crate::test_support::write_executable_script(
        &binary,
        "#!/bin/sh\ncase \"$*\" in *\"daemon status\"*) printf '%s\\n' '{\"command\":\"daemon:status\",\"running\":false}' ;; *) sleep 60 ;; esac\n",
    );
    let plan = host_update_plan(&host(None, binary.to_str()), "v0.137.0").expect("plan");
    assert!(matches!(
        execute_plan_with_timeout(&plan, Duration::from_millis(50)),
        Err(PlanExecutionError::TimedOut(_))
    ));
}

#[cfg(unix)]
#[test]
fn configured_absolute_tool_survives_a_stripped_non_login_path() {
    let temp = tempfile::tempdir().expect("temp dir");
    let homebrew_bin = temp.path().join("opt/homebrew/bin");
    std::fs::create_dir_all(&homebrew_bin).expect("homebrew bin");
    let tart = homebrew_bin.join("tart");
    crate::test_support::write_executable_script(&tart, "#!/bin/sh\nexit 0\n");
    let shipyard = homebrew_bin.join("shipyard");
    crate::test_support::write_executable_script(&shipyard, "#!/bin/sh\nexit 0\n");

    let hidden = Command::new("/usr/bin/env")
        .args([
            "-i",
            "PATH=/usr/bin:/bin",
            "/bin/sh",
            "-c",
            "command -v tart",
        ])
        .output()
        .expect("stripped-path probe");
    assert!(
        !hidden.status.success(),
        "ambient lookup must miss the fixture"
    );

    let plan = host_update_plan(&host(Some("m5-lan"), shipyard.to_str()), "v0.137.0")
        .expect("an absolute profile path remains authoritative");
    assert_eq!(plan.binary, shipyard);
    assert!(
        plan.command
            .contains(&shlex_quote(&shipyard.display().to_string()))
    );
}

#[test]
fn exact_release_tag_is_required() {
    assert!(normalize_exact_tag("v0.130.0").is_err());
    assert!(normalize_exact_tag("v0.131.0").is_err());
    assert!(normalize_exact_tag("v0.136.0").is_err());
    assert_eq!(normalize_exact_tag("0.137.0").expect("tag"), "v0.137.0");
    assert!(normalize_exact_tag("v0.99.0").is_err());
    assert!(normalize_exact_tag("v0.98.1").is_err());
    assert!(normalize_exact_tag("latest").is_err());
    assert!(normalize_exact_tag("v0.98").is_err());
    assert!(normalize_exact_tag("v0.98.1-rc1").is_err());
    assert!(normalize_exact_tag("v18446744073709551616.0.0").is_err());
    assert!(!tag_requires_companion("v0.126.2"));
    assert!(tag_requires_companion("v0.137.0"));
    assert!(!tag_supports_auth_resolver("v0.128.9"));
    assert!(!tag_supports_auth_resolver("v0.129.0"));
    assert!(!tag_supports_auth_resolver("v0.130.0"));
    assert!(!tag_supports_auth_resolver("v0.130.1"));
    assert!(tag_supports_auth_resolver("v0.131.0"));
}

#[test]
fn companion_pairing_applies_to_a_bounded_tag_range() {
    const REMOVED_AT: [u64; 3] = [0, 200, 0];
    let bounded =
        |tag: &str| companion_required_for_tag(tag, MIN_PAIRED_BINARY_TARGET, Some(REMOVED_AT));

    // Below the pairing floor the companion was never published.
    assert!(!bounded("v0.126.2"));
    // Inside the paired range those releases really do ship a companion, so it
    // must still be present, mode-checked, and digest-matched.
    assert!(bounded("v0.127.0"));
    assert!(bounded("v0.199.0"));
    assert!(bounded("v0.199.7"));
    // At or above the removal tag the companion was never published either, so
    // requiring it would verify a file the release cannot contain.
    assert!(!bounded("v0.200.0"));
    assert!(!bounded("v0.201.3"));
    assert!(!bounded("v1.0.0"));
    // An open upper bound keeps every paired target paired.
    assert!(companion_required_for_tag(
        "v0.200.0",
        MIN_PAIRED_BINARY_TARGET,
        None
    ));

    // Tripwire: the shipped gate is still open-ended because releases continue
    // to publish the companion. Arming `FIRST_TAG_WITHOUT_COMPANION` reddens
    // these two, and must land with the packaging and installer changes that
    // actually stop publishing it.
    assert!(tag_requires_companion("v0.199.0"));
    assert!(tag_requires_companion("v0.200.0"));
}

#[test]
fn fleet_plan_refuses_pre_atomic_generation_targets_before_rendering() {
    let class = host(Some("m5-lan"), Some("/Users/ci/.local/bin/shipyard"));
    for target in ["v0.130.0", "v0.131.0", "v0.132.0", "v0.136.0"] {
        let error = host_update_plan(&class, target).expect_err("pre-contract target");
        assert!(
            error
                .message
                .contains("sibling-guard auth generation capability")
        );
    }
    host_update_plan(&class, "v0.137.0").expect("atomic generation target");
}

#[cfg(target_os = "macos")]
#[test]
fn real_auth_transaction_publishes_the_atomic_generation_contract() {
    let (status, temp, wrapper, binary, helper) =
        run_auth_transaction("#!/bin/sh\nprintf '{}\\n'\n");
    assert!(status.success());
    assert_installed_auth_generation(&wrapper, &binary, &helper);
    assert!(
        temp.path()
            .join(format!(
                "shipyard-ghapp-{}",
                nix::unistd::Uid::effective().as_raw()
            ))
            .is_dir()
    );
}

#[cfg(target_os = "macos")]
#[test]
fn a_failing_ghapp_smoke_aborts_before_the_selector_is_published() {
    let (status, _temp, wrapper, _binary, _helper) = run_auth_transaction("#!/bin/sh\nexit 1\n");
    assert!(
        !status.success(),
        "a failing smoke must fail the transaction"
    );
    assert!(
        std::fs::read_link(wrapper.with_extension("shipyard-generation")).is_err(),
        "no generation selector may be published after a failed smoke"
    );
}

#[cfg(target_os = "macos")]
fn run_auth_transaction(
    gh_script: &str,
) -> (
    std::process::ExitStatus,
    tempfile::TempDir,
    PathBuf,
    PathBuf,
    PathBuf,
) {
    let temp = tempfile::tempdir().expect("transaction home");
    let bin = temp.path().join(".local/bin");
    let helper_dir = temp.path().join(".config/shipyard/bin");
    let state = temp.path().join("Library/Application Support/shipyard");
    std::fs::create_dir_all(&bin).expect("bin");
    std::fs::create_dir_all(&helper_dir).expect("helper dir");
    std::fs::create_dir_all(&state).expect("state");

    let helper = helper_dir.join("shipyard-github-app-token");
    let wrapper = bin.join("ghapp");
    let binary = bin.join("shipyard");
    let companion = bin.join(COMPANION_BINARY_NAME);
    let helper_source = temp.path().join("release-helper");
    let wrapper_source = temp.path().join("release-ghapp");
    let close_guard_source = temp.path().join("release-close-guard");
    let binary_source = temp.path().join("release-shipyard");
    let gh = bin.join("gh");
    let executable = |path: &Path, bytes: &[u8]| {
        crate::test_support::write_executable_script_with_mode(
            path,
            std::str::from_utf8(bytes).expect("script fixture is UTF-8"),
            0o700,
        );
    };
    executable(
        &helper_source,
        b"#!/usr/bin/env python3\nprint('{\"token\":\"fixture\"}')\n",
    );
    executable(&gh, gh_script.as_bytes());
    executable(&wrapper_source, include_bytes!("../../../scripts/ghapp"));
    executable(
        &close_guard_source,
        include_bytes!("../../../scripts/ghapp_pr_close_guard.py"),
    );
    executable(
        &binary_source,
        format!(
            "#!/bin/sh\ncase \"$*\" in *'auth helper-argv'*) wrapper= repo= prev=; for arg in \"$@\"; do if [ \"$prev\" = --wrapper ]; then wrapper=\"$arg\"; fi; if [ \"$prev\" = --repo ]; then repo=\"$arg\"; fi; prev=\"$arg\"; done; /usr/bin/printf '{{\"schema_version\":1,\"command\":\"auth.helper-argv\",\"wrapper\":\"%s\",\"repo\":\"%s\",\"credential_argv\":[\"--app-id\",\"1\",\"--private-key\",\"/tmp/key\"]}}\\n' \"$wrapper\" \"$repo\"; exit 0 ;; esac\nif [ \"$1 $2\" = 'guards install' ]; then /bin/cp {} \"$4/verdict-session-stamp\"; fi\n",
            shlex_quote(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/scripts/ghapp_verdict_session_stamp.py"
            )),
        )
        .as_bytes(),
    );

    let mut authority = test_release_authority("v0.137.0");
    authority.auth_helper.sha256 = auth_fixture_digest(&helper_source);
    authority.auth_wrapper.sha256 = auth_fixture_digest(&wrapper_source);
    authority.pr_close_guard.sha256 = auth_fixture_digest(&close_guard_source);
    let install_binary = format!(
        "/bin/cp {} \"$auth_generation_stage/shipyard\"; /bin/chmod 700 \"$auth_generation_stage/shipyard\"; /bin/cp \"$auth_generation_stage/shipyard\" \"$auth_generation_stage/{COMPANION_BINARY_NAME}\"",
        shlex_quote(&binary_source.display().to_string())
    );
    let script = auth_support::install_transaction(
        &helper,
        &wrapper,
        &binary,
        &companion,
        true,
        true,
        &shlex_quote(&helper_source.display().to_string()),
        &shlex_quote(&wrapper_source.display().to_string()),
        &shlex_quote(&close_guard_source.display().to_string()),
        &install_binary,
        "/usr/bin/true",
        "shipyard",
        &state,
        &state,
        "danielraffel/Shipyard",
        &authority,
        "",
        false,
    );
    let status = Command::new("/bin/bash")
        .args(["-c", &format!("set -Eeuo pipefail\n{script}")])
        .env_clear()
        .env("HOME", temp.path())
        .env("TMPDIR", temp.path())
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display()),
        )
        .env("SHIPYARD_GHAPP_GH_BINARY", &gh)
        .status()
        .expect("real auth transaction");
    (status, temp, wrapper, binary, helper)
}

#[cfg(target_os = "macos")]
fn assert_installed_auth_generation(wrapper: &Path, binary: &Path, helper: &Path) {
    assert!(!wrapper.is_symlink());
    let wrapper_target = std::fs::read_link(wrapper.with_extension("shipyard-generation"))
        .expect("wrapper generation selector");
    let generation = wrapper_target.parent().expect("generation directory");
    assert_eq!(
        std::fs::read(wrapper).expect("stable public trampoline"),
        std::fs::read(generation.join("ghapp.public-trampoline"))
            .expect("generation public trampoline")
    );
    assert_eq!(
        std::fs::read_link(binary).expect("binary selector"),
        generation.join("shipyard")
    );
    assert_eq!(
        std::fs::read_link(helper).expect("helper selector"),
        generation.join("shipyard-github-app-token")
    );
    let manifest = std::fs::read_to_string(generation.join("generation.manifest"))
        .expect("generation manifest");
    assert_eq!(manifest.lines().count(), 19);
    assert!(generation.join("pr-close-guard").is_file());
    let stamper_digest = auth_fixture_digest(&generation.join("verdict-session-stamp"));
    assert!(
        manifest
            .lines()
            .any(|line| line == format!("stamper_sha256={stamper_digest}"))
    );
    assert!(
        manifest
            .lines()
            .any(|line| line == "generation_contract=auth-selector-v2")
    );
}

#[cfg(target_os = "macos")]
fn auth_fixture_digest(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path).expect("digest input");
    format!("{:x}", Sha256::digest(bytes))
}

/// Scripted host side effects for [`apply_plans`].
struct TestOps<E, V, R> {
    execute: E,
    verify: V,
    rollback: R,
    /// What `installed_version` reports for every host.
    installed: Option<String>,
    rollbacks: Vec<(String, Option<String>)>,
}

impl<E, V, R> HostOps for TestOps<E, V, R>
where
    E: FnMut(&HostUpdatePlan) -> Result<HostUpdateEvidence, evidence::PlanPhaseError>,
    V: FnMut(&HostUpdatePlan, u32) -> verify::HostVerification,
    R: FnMut(&HostUpdatePlan, Option<&str>) -> rollback::RollbackOutcome,
{
    fn installed_version(&mut self, _plan: &HostUpdatePlan) -> Option<String> {
        self.installed.clone()
    }
    fn execute(
        &mut self,
        plan: &HostUpdatePlan,
    ) -> Result<HostUpdateEvidence, evidence::PlanPhaseError> {
        (self.execute)(plan)
    }
    fn verify(&mut self, plan: &HostUpdatePlan, daemon_pid: u32) -> verify::HostVerification {
        (self.verify)(plan, daemon_pid)
    }
    fn canary_smoke(
        &mut self,
        _plan: &HostUpdatePlan,
        _evidence: &HostUpdateEvidence,
    ) -> canary::SmokeOutcome {
        canary::SmokeOutcome::Skipped {
            reason: "not scripted".to_owned(),
        }
    }
    fn rollback(
        &mut self,
        plan: &HostUpdatePlan,
        previous: Option<&str>,
    ) -> rollback::RollbackOutcome {
        self.rollbacks
            .push((plan.class.clone(), previous.map(ToOwned::to_owned)));
        (self.rollback)(plan, previous)
    }
}

fn rolled_back_ok(plan: &HostUpdatePlan, previous: Option<&str>) -> rollback::RollbackOutcome {
    rollback::RollbackOutcome::RolledBack {
        to: format!("v{}", previous.unwrap_or("0.136.0")),
        verification: Box::new(verified_ok(plan, 1)),
    }
}

fn apply_plans_for_test<F>(
    plans: &[HostUpdatePlan],
    target: &str,
    json: bool,
    output: &mut Vec<u8>,
    execute: F,
) -> Result<ExitCode, RolloutFailure>
where
    F: FnMut(&HostUpdatePlan) -> Result<HostUpdateEvidence, PlanExecutionError>,
{
    let mut execute = execute;
    let mut ops = TestOps {
        execute: move |plan: &HostUpdatePlan| {
            execute(plan).map_err(evidence::PlanPhaseError::Command)
        },
        verify: verified_ok,
        rollback: rolled_back_ok,
        installed: Some("0.136.0".to_owned()),
        rollbacks: Vec::new(),
    };
    apply_plans(plans, &[], target, json, output, &mut ops)
}

fn verified_ok(plan: &HostUpdatePlan, pid: u32) -> verify::HostVerification {
    let version = plan.target.trim_start_matches('v');
    verify::judge(
        plan,
        pid,
        &format!(
            "SHIPYARD_VERIFY_CLI=shipyard {version}\n\
             SHIPYARD_VERIFY_DAEMON={{\"command\":\"daemon:status\",\"running\":true,\"shipyard_version\":\"{version}\"}}\n\
             SHIPYARD_VERIFY_DAEMON_PID={pid}\n\
             SHIPYARD_VERIFY_DAEMON_PID_ALIVE=1\n\
             SHIPYARD_VERIFY_GUARDS=unsupported\n"
        ),
    )
}

fn named_host(name: &str) -> HostClassConfig {
    let mut class = host(Some(name), Some("/Users/ci/.local/bin/shipyard"));
    name.clone_into(&mut class.class);
    class
}

fn pair(version: &str, verified: bool) -> BinaryPairEvidence {
    let source_identity = verified.then(|| "8".repeat(64));
    let source_identity_basis = if verified {
        SourceIdentityBasis::VerifiedReleaseAuthority
    } else {
        SourceIdentityBasis::UnverifiedPreinstall
    };
    let primary = BinaryEvidence {
        path: PathBuf::from("/Users/ci/.local/bin/shipyard"),
        semantic_version: version.to_owned(),
        sha256: "a".repeat(64),
        source_identity: source_identity.clone(),
        source_identity_basis,
    };
    let companion = tag_requires_companion(&format!("v{version}")).then(|| BinaryEvidence {
        path: PathBuf::from("/Users/ci/.local/bin/shipyard-workstream-provider"),
        semantic_version: version.to_owned(),
        sha256: "b".repeat(64),
        source_identity,
        source_identity_basis,
    });
    BinaryPairEvidence { primary, companion }
}

fn evidence(version: &str) -> HostUpdateEvidence {
    let mut auth_support_after = auth_support(true);
    if !tag_requires_companion(&format!("v{version}")) {
        auth_support_after
            .generation
            .as_mut()
            .expect("verified generation")
            .companion = None;
    }
    HostUpdateEvidence {
        release_authority_identity: "8".repeat(64),
        release_asset_sha256: "6".repeat(64),
        executable_sha256: "a".repeat(64),
        cli_version: format!("shipyard {version}"),
        before_pair: pair(version, false),
        after_pair: pair(version, true),
        auth_support_before: auth_support(false),
        auth_support_after,
        daemon_version: version.to_owned(),
        daemon_pid: 42,
        daemon_runtime: daemon_runtime(),
        configured_repos_before: Some(vec!["owner/repo".to_owned()]),
        configured_repos_after: vec!["owner/repo".to_owned()],
        configured_repos_preserved: Some(true),
    }
}

fn daemon_runtime() -> DaemonRuntimeEvidence {
    DaemonRuntimeEvidence {
        pid: 42,
        loaded_executable_path: PathBuf::from("/Users/ci/.local/share/shipyard/auth-generations")
            .join("7".repeat(64))
            .join("shipyard"),
        loaded_executable_sha256: "a".repeat(64),
        rendered_launch_sha256: "1".repeat(64),
        loaded_launch_sha256: "1".repeat(64),
        machine_auth_probe_sha256: "2".repeat(64),
        machine_auth_generation_id: "7".repeat(64),
    }
}

fn auth_support(verified: bool) -> AuthSupportEvidence {
    let generation_dir =
        PathBuf::from("/Users/ci/.local/share/shipyard/auth-generations").join("7".repeat(64));
    let file = |path: &str, digest: char, blob: char| SupportFileEvidence {
        path: PathBuf::from(path),
        generation_target: verified.then(|| {
            PathBuf::from("/Users/ci/.local/share/shipyard/auth-generations")
                .join("7".repeat(64))
                .join(Path::new(path).file_name().expect("support file name"))
        }),
        sha256: Some(digest.to_string().repeat(64)),
        mode: Some(if verified { 0o700 } else { 0o755 }),
        source_blob_oid: verified.then(|| blob.to_string().repeat(40)),
        source_identity: verified.then(|| "8".repeat(64)),
        source_identity_basis: if verified {
            SourceIdentityBasis::VerifiedReleaseAuthority
        } else {
            SourceIdentityBasis::UnverifiedPreinstall
        },
    };
    AuthSupportEvidence {
        helper: file(
            "/Users/ci/.config/shipyard/bin/shipyard-github-app-token",
            'c',
            'b',
        ),
        wrapper: file("/Users/ci/.local/bin/ghapp", 'e', 'd'),
        generation: verified.then(|| GenerationEvidence {
            generation_contract: "auth-selector-v2".to_owned(),
            generation_id: "7".repeat(64),
            authority_identity: "8".repeat(64),
            selector_path: PathBuf::from("/Users/ci/.local/bin/ghapp.shipyard-generation"),
            selector_target: generation_dir.join("ghapp"),
            selector_recheck_target: generation_dir.join("ghapp"),
            manifest: generation_member(&generation_dir, "generation.manifest", '9', 0o600),
            helper: generation_member(&generation_dir, "shipyard-github-app-token", 'c', 0o700),
            wrapper: generation_member(&generation_dir, "ghapp", 'e', 0o700),
            public_trampoline: generation_member(
                &generation_dir,
                "ghapp.public-trampoline",
                'f',
                0o700,
            ),
            close_guard: generation_member(&generation_dir, "pr-close-guard", '0', 0o700),
            stamper: Some(generation_member(
                &generation_dir,
                "verdict-session-stamp",
                '1',
                0o700,
            )),
            binary: generation_member(&generation_dir, "shipyard", 'a', 0o700),
            companion: Some(generation_member(
                &generation_dir,
                COMPANION_BINARY_NAME,
                'b',
                0o700,
            )),
            context: Some(generation_member(
                &generation_dir,
                "ghapp.shipyard-context.json",
                'd',
                0o600,
            )),
        }),
    }
}

fn generation_member(
    generation_dir: &Path,
    name: &str,
    digest: char,
    mode: u32,
) -> GenerationMemberEvidence {
    GenerationMemberEvidence {
        path: generation_dir.join(name),
        sha256: digest.to_string().repeat(64),
        mode,
    }
}

#[test]
fn host_selection_is_explicit_ordered_and_fail_closed() {
    let classes = vec![named_host("m1"), named_host("m3"), named_host("m5")];
    let error = select_host_classes(&classes, &[], false).expect_err("implicit fleet");
    assert!(error.message.contains("explicit --all-hosts"));

    let selected = select_host_classes(&classes, &["m5".to_owned(), "m1".to_owned()], false)
        .expect("selected subset");
    assert_eq!(
        selected
            .iter()
            .map(|class| class.class.as_str())
            .collect::<Vec<_>>(),
        ["m5", "m1"]
    );

    let duplicate = select_host_classes(&classes, &["m1".to_owned(), "m1".to_owned()], false)
        .expect_err("duplicate");
    assert!(duplicate.message.contains("more than once"));
    let unknown =
        select_host_classes(&classes, &["studio".to_owned()], false).expect_err("unknown");
    assert!(unknown.message.contains("configured classes: m1, m3, m5"));
    assert!(select_host_classes(&classes, &["m1".to_owned()], true).is_err());
    assert_eq!(
        select_host_classes(&classes, &[], true)
            .expect("explicit all")
            .len(),
        3
    );
}

#[test]
fn configured_rollout_order_puts_the_declared_canary_first() {
    let mut plans = ["m1", "m3", "m5"]
        .iter()
        .map(|name| host_update_plan(&named_host(name), "v0.137.0").expect("plan"))
        .collect::<Vec<_>>();
    let config =
        toml::from_str::<toml::Table>("[fleet_update]\nrollout_order = [\"m5\", \"m1\"]\n")
            .expect("config");
    order_rollout_plans(&mut plans, &config, &["m1", "m3", "m5"]).expect("order");
    assert_eq!(
        plans
            .iter()
            .map(|plan| plan.class.as_str())
            .collect::<Vec<_>>(),
        ["m5", "m1", "m3"]
    );
}

#[test]
fn configured_rollout_order_rejects_duplicates_and_unknown_hosts() {
    let mut plans = vec![host_update_plan(&named_host("m1"), "v0.137.0").expect("plan")];
    for config in [
        "[fleet_update]\nrollout_order = [\"m1\", \"m1\"]\n",
        "[fleet_update]\nrollout_order = [\"m5\"]\n",
    ] {
        let config = toml::from_str::<toml::Table>(config).expect("config");
        assert!(order_rollout_plans(&mut plans, &config, &["m1"]).is_err());
    }
}

#[test]
fn configured_rollout_order_serves_subset_rollouts() {
    let mut plans = vec![host_update_plan(&named_host("m1"), "v0.137.0").expect("plan")];
    let config =
        toml::from_str::<toml::Table>("[fleet_update]\nrollout_order = [\"m5\", \"m1\", \"m3\"]\n")
            .expect("config");
    order_rollout_plans(&mut plans, &config, &["m1", "m3", "m5"]).expect("subset order");
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].class, "m1");
}

#[test]
fn apply_stops_before_every_later_host_after_first_failure() {
    let plans = ["m1", "m3", "m5"]
        .iter()
        .map(|name| host_update_plan(&named_host(name), "v0.137.0").expect("plan"))
        .collect::<Vec<_>>();
    let mut attempted = Vec::new();
    let mut output = Vec::new();
    let error = apply_plans_for_test(&plans, "v0.137.0", true, &mut output, |plan| {
        attempted.push(plan.class.clone());
        if plan.class == "m3" {
            Err(PlanExecutionError::Failed("controlled failure".to_owned()))
        } else {
            Ok(evidence("0.137.0"))
        }
    })
    .expect_err("apply stops");
    assert_eq!(attempted, ["m1", "m3"]);
    assert!(error.failure.message.contains("stopped after m3"));
    let rendered = String::from_utf8(output).expect("UTF-8");
    let receipts = serde_json::Deserializer::from_str(&rendered)
        .into_iter::<Value>()
        .collect::<Result<Vec<_>, _>>()
        .expect("typed receipts");
    // m1: update receipt + verification + canary smoke; m3: failed update;
    // then the summary.
    assert_eq!(receipts.len(), 5);
    assert_eq!(receipts[0]["host_class"], "m1");
    assert_eq!(receipts[1]["event"], "host_verification");
    assert_eq!(receipts[1]["verdict"], "verified");
    assert_eq!(receipts[2]["event"], "canary_smoke");
    assert_eq!(receipts[2]["host_class"], "m1");
    assert_eq!(receipts[4]["event"], "fleet_summary");
    assert_eq!(receipts[4]["verified_hosts"], serde_json::json!(["m1"]));
    assert_eq!(receipts[4]["failed_host"]["host_class"], "m3");
    assert_eq!(
        receipts[4]["not_attempted_hosts"],
        serde_json::json!(["m5"])
    );
    assert!(
        error
            .failure
            .message
            .contains("hosts not verified at v0.137.0: m3, m5")
    );
    assert_eq!(receipts[0]["target"], "v0.137.0");
    assert_eq!(receipts[0]["executable_sha256"], "a".repeat(64));
    assert_eq!(
        receipts[0]["binary_pair_before"]["primary"]["source_identity"],
        Value::Null
    );
    assert_eq!(
        receipts[0]["binary_pair_before"]["primary"]["source_identity_basis"],
        "unverified_preinstall"
    );
    assert!(receipts[0]["binary_pair_after"]["companion"].is_object());
    assert_eq!(receipts[0]["daemon_pid"], 42);
    assert_eq!(receipts[0]["configured_repos_preserved"], true);
    assert_eq!(receipts[3]["host_class"], "m3");
    assert_eq!(receipts[3]["ok"], false);
    assert!(!rendered.contains("\"host_class\": \"m5\""));
}

#[test]
fn authority_receipt_mismatch_stops_before_the_next_host() {
    let plans = ["m1", "m3"]
        .iter()
        .map(|name| host_update_plan(&named_host(name), "v0.137.0").expect("plan"))
        .collect::<Vec<_>>();
    let mut attempted = Vec::new();
    let mut output = Vec::new();
    let error = apply_plans_for_test(&plans, "v0.137.0", true, &mut output, |plan| {
        attempted.push(plan.class.clone());
        let mut observed = evidence("0.137.0");
        if plan.class == "m3" {
            observed.release_authority_identity = "f".repeat(64);
        }
        Ok(observed)
    })
    .expect_err("drift must stop rollout");
    assert_eq!(attempted, ["m1", "m3"]);
    assert!(
        error
            .failure
            .message
            .contains("stopped after m3 evidence failed")
    );
    assert!(error.failure.message.contains("frozen release authority"));
}

#[test]
fn cross_host_binary_pair_hash_drift_stops_rollout() {
    let plans = ["m1", "m3", "m5"]
        .iter()
        .map(|name| host_update_plan(&named_host(name), "v0.137.0").expect("plan"))
        .collect::<Vec<_>>();
    let mut attempted = Vec::new();
    let mut output = Vec::new();
    let error = apply_plans_for_test(&plans, "v0.137.0", true, &mut output, |plan| {
        attempted.push(plan.class.clone());
        let mut observed = evidence("0.137.0");
        if plan.class == "m3" {
            observed.after_pair.primary.sha256 = "d".repeat(64);
            observed.executable_sha256 = "d".repeat(64);
            observed.daemon_runtime.loaded_executable_sha256 = "d".repeat(64);
            observed
                .auth_support_after
                .generation
                .as_mut()
                .expect("generation")
                .binary
                .sha256 = "d".repeat(64);
        }
        Ok(observed)
    })
    .expect_err("cross-host drift must stop rollout");
    assert_eq!(attempted, ["m1", "m3"]);
    assert!(error.failure.message.contains("hashes disagreed"));
}

#[test]
fn paired_host_receipt_exposes_reconcilable_before_and_after_identities() {
    let plan = host_update_plan(&named_host("m1"), "v0.137.0").expect("plan");
    let evidence = evidence("0.137.0");
    let mut output = Vec::new();
    render_host_result(
        &mut output,
        true,
        "v0.137.0",
        &plan,
        true,
        Some(&evidence),
        None,
    )
    .expect("receipt");
    let receipt: Value = serde_json::from_slice(&output).expect("json");
    for phase in ["binary_pair_before", "binary_pair_after"] {
        assert_eq!(receipt[phase]["primary"]["semantic_version"], "0.137.0");
        assert_eq!(receipt[phase]["companion"]["semantic_version"], "0.137.0");
        assert_eq!(
            receipt[phase]["primary"]["source_identity"],
            receipt[phase]["companion"]["source_identity"]
        );
    }
    assert_eq!(
        receipt["binary_pair_before"]["primary"]["source_identity_basis"],
        "unverified_preinstall"
    );
    assert_eq!(
        receipt["binary_pair_after"]["primary"]["source_identity_basis"],
        "verified_release_authority"
    );
    assert_eq!(receipt["release_authority"]["commit_oid"], "2".repeat(40));
    assert_eq!(receipt["release_authority"]["tree_oid"], "3".repeat(40));
    assert_eq!(
        receipt["release_authority"]["checksum_manifest"]["sha256"],
        "4".repeat(64)
    );
    assert_eq!(
        receipt["release_authority"]["platform_asset"]["attestation_statement_sha256"],
        "7".repeat(64)
    );
}

// ---------------------------------------------------------------------------
// Post-rollout verification
// ---------------------------------------------------------------------------

fn verify_transcript(
    cli: &str,
    daemon_version: &str,
    pid: &str,
    alive: &str,
    guards: &str,
) -> String {
    format!(
        "SHIPYARD_VERIFY_CLI={cli}\n\
         SHIPYARD_VERIFY_DAEMON={{\"command\":\"daemon:status\",\"running\":true,\"shipyard_version\":\"{daemon_version}\"}}\n\
         SHIPYARD_VERIFY_DAEMON_PID={pid}\n\
         SHIPYARD_VERIFY_DAEMON_PID_ALIVE={alive}\n\
         SHIPYARD_VERIFY_GUARDS_BEFORE={GUARDS_BEFORE_STALE}\n\
         SHIPYARD_VERIFY_GUARDS_INSTALL={INSTALL_OK}\n\
         SHIPYARD_VERIFY_GUARDS_INSTALL_EXIT=0\n\
         SHIPYARD_VERIFY_GUARDS={guards}\n"
    )
}

const GUARDS_BEFORE_STALE: &str = r#"{"guards":[{"name":"queue-arm-guard","status":"stale","installed_sha256":"abc123"},{"name":"queue-removal-guard","status":"current"}]}"#;
const INSTALL_OK: &str = r#"{"guards":[{"name":"queue-removal-guard","action":"unchanged"},{"name":"queue-arm-guard","action":"replaced"}]}"#;
const INSTALL_REFUSED: &str = r#"{"guards":[{"name":"queue-removal-guard","action":"unchanged"},{"name":"queue-arm-guard","action":"refused","detail":"a symlink"}]}"#;
const GUARDS_CURRENT: &str = r#"{"guards":[{"name":"queue-removal-guard","status":"current"},{"name":"queue-arm-guard","status":"current"}]}"#;
const GUARDS_CURRENT_SWITCH_OFF: &str = r#"{"guards":[{"name":"queue-removal-guard","status":"current"},{"name":"queue-arm-guard","status":"current"}],"switches":[{"name":"review-before-arm","status":"unreadable","detail":"Permission denied"}]}"#;
const GUARDS_CURRENT_OPTED_OUT: &str = r#"{"guards":[{"name":"queue-removal-guard","status":"current"},{"name":"queue-arm-guard","status":"current"}],"switches":[{"name":"review-before-arm","status":"opted_out","record":"{\"reason\":\"lab host\"}"}]}"#;
const GUARDS_STALE: &str = r#"{"guards":[{"name":"queue-removal-guard","status":"stale"},{"name":"queue-arm-guard","status":"missing"}]}"#;

#[test]
fn verification_accepts_only_the_target_binary_daemon_and_current_guards() {
    let plan = host_update_plan(&named_host("m1"), "v0.137.0").expect("plan");
    let good = verify::judge(
        &plan,
        42,
        &verify_transcript("shipyard 0.137.0", "0.137.0", "42", "1", GUARDS_CURRENT),
    );
    assert!(good.verified(), "{good:?}");
    assert_eq!(good.guards, "current");
    assert!(good.guards_installed);
    assert_eq!(
        good.guards_replaced,
        ["queue-arm-guard (replaced sha256 abc123)"]
    );

    let cases = [
        (
            verify_transcript("shipyard 0.136.0", "0.137.0", "42", "1", GUARDS_CURRENT),
            "installed CLI reports",
        ),
        (
            verify_transcript("shipyard 0.137.0", "0.136.0", "42", "1", GUARDS_CURRENT),
            "daemon answers as version",
        ),
        (
            verify_transcript("shipyard 0.137.0", "0.137.0", "41", "1", GUARDS_CURRENT),
            "not the refreshed pid 42",
        ),
        (
            verify_transcript("shipyard 0.137.0", "0.137.0", "42", "0", GUARDS_CURRENT),
            "is not alive",
        ),
        (
            verify_transcript("shipyard 0.137.0", "0.137.0", "42", "1", GUARDS_STALE),
            "queue-removal-guard=stale, queue-arm-guard=missing",
        ),
        (
            "SHIPYARD_VERIFY_CLI=shipyard 0.137.0\n".to_owned(),
            "daemon status could not be read",
        ),
        (
            verify_transcript("shipyard 0.137.0", "0.137.0", "42", "1", GUARDS_CURRENT)
                .replace(INSTALL_OK, INSTALL_REFUSED)
                .replace("INSTALL_EXIT=0", "INSTALL_EXIT=1"),
            "ghapp guards install: exited 1: queue-arm-guard refused (a symlink)",
        ),
        (
            verify_transcript("shipyard 0.137.0", "0.137.0", "42", "1", GUARDS_CURRENT)
                .replace(INSTALL_OK, INSTALL_REFUSED),
            "ghapp guards install: queue-arm-guard refused",
        ),
        (
            verify_transcript("shipyard 0.137.0", "0.137.0", "42", "1", GUARDS_CURRENT)
                .replace("INSTALL_EXIT=0", "INSTALL_EXIT=2"),
            "ghapp guards install: exited 2",
        ),
        (
            verify_transcript("shipyard 0.137.0", "0.137.0", "42", "1", GUARDS_CURRENT)
                .replace(INSTALL_OK, "not json"),
            "ghapp guards install: its receipt was not readable",
        ),
        (
            verify_transcript("shipyard 0.137.0", "0.137.0", "42", "1", GUARDS_CURRENT)
                .replace("\"running\":true", "\"running\":false"),
            "daemon is not running",
        ),
    ];
    for (transcript, expected) in cases {
        let verdict = verify::judge(&plan, 42, &transcript);
        assert!(!verdict.verified(), "{transcript}");
        assert!(
            verdict
                .failures
                .iter()
                .any(|failure| failure.contains(expected)),
            "{expected}: {:?}",
            verdict.failures
        );
    }
}

/// Review-before-arm must be on, or off by an opt-out the host can read; an
/// unreadable opt-out is not current.
#[test]
fn verification_requires_review_before_arm_on_or_readably_opted_out() {
    let plan = host_update_plan(&named_host("m1"), "v0.137.0").expect("plan");
    let off = verify::judge(
        &plan,
        42,
        &verify_transcript(
            "shipyard 0.137.0",
            "0.137.0",
            "42",
            "1",
            GUARDS_CURRENT_SWITCH_OFF,
        ),
    );
    assert!(!off.verified(), "{off:?}");
    assert!(
        off.failures
            .iter()
            .any(|failure| failure.contains("review-before-arm=unreadable")),
        "{:?}",
        off.failures
    );
    let opted_out = verify::judge(
        &plan,
        42,
        &verify_transcript(
            "shipyard 0.137.0",
            "0.137.0",
            "42",
            "1",
            GUARDS_CURRENT_OPTED_OUT,
        ),
    );
    assert!(opted_out.verified(), "{opted_out:?}");
}

#[test]
fn a_release_without_guards_is_verified_without_them() {
    let plan = host_update_plan(&named_host("m1"), "v0.137.0").expect("plan");
    let verdict = verify::judge(
        &plan,
        42,
        &verify_transcript("shipyard 0.137.0", "0.137.0", "42", "1", "unsupported").replace(
            "SHIPYARD_VERIFY_GUARDS_INSTALL={\"command\":\"guards install\"}\n",
            "",
        ),
    );
    assert!(verdict.verified(), "{verdict:?}");
    assert_eq!(verdict.guards, "unsupported");
    assert!(!verdict.guards_installed);
}

fn failing_m3_verification(plan: &HostUpdatePlan, pid: u32) -> verify::HostVerification {
    if plan.class == "m3" {
        verify::judge(
            plan,
            pid,
            &verify_transcript(
                "shipyard 0.136.0",
                "0.137.0",
                &pid.to_string(),
                "1",
                "unsupported",
            ),
        )
    } else {
        verified_ok(plan, pid)
    }
}

fn rollout_receipts(output: Vec<u8>) -> Vec<Value> {
    let rendered = String::from_utf8(output).expect("UTF-8");
    serde_json::Deserializer::from_str(&rendered)
        .into_iter::<Value>()
        .collect::<Result<Vec<_>, _>>()
        .expect("typed receipts")
}

#[test]
fn failed_verification_rolls_the_host_back_and_stops_the_rollout() {
    let plans = ["m1", "m3", "m5"]
        .iter()
        .map(|name| host_update_plan(&named_host(name), "v0.137.0").expect("plan"))
        .collect::<Vec<_>>();
    let mut attempted = Vec::new();
    let mut output = Vec::new();
    let mut ops = TestOps {
        execute: |plan: &HostUpdatePlan| {
            attempted.push(plan.class.clone());
            Ok(evidence("0.137.0"))
        },
        verify: failing_m3_verification,
        rollback: rolled_back_ok,
        installed: Some("0.136.0".to_owned()),
        rollbacks: Vec::new(),
    };
    let error = apply_plans(&plans, &[], "v0.137.0", true, &mut output, &mut ops)
        .expect_err("a host that does not verify must fail the rollout");
    let rollbacks = ops.rollbacks.clone();
    drop(ops);
    assert_eq!(attempted, ["m1", "m3"]);
    assert_eq!(
        rollbacks,
        [("m3".to_owned(), Some("0.136.0".to_owned()))],
        "only the failing host is rolled back, to its pre-update version"
    );
    let message = &error.failure.message;
    assert!(error.rollback_failed_host.is_none());
    assert!(
        message.contains("m3 failed post-rollout verification"),
        "{message}"
    );
    assert!(
        message.contains("rolled back to v0.136.0 (verified)"),
        "{message}"
    );
    assert!(
        message.contains("hosts not verified at v0.137.0: m3, m5"),
        "{message}"
    );
    let receipts = rollout_receipts(output);
    let rollback = receipts
        .iter()
        .find(|receipt| receipt["event"] == "host_rollback")
        .expect("rollback receipt");
    assert_eq!(rollback["host_class"], "m3");
    assert_eq!(rollback["outcome"]["rollback"], "rolled_back");
    assert_eq!(rollback["outcome"]["to"], "v0.136.0");
    let summary = receipts.last().expect("summary");
    assert_eq!(summary["event"], "fleet_summary");
    assert_eq!(summary["verdict"], "failed");
    assert_eq!(summary["verified_hosts"], serde_json::json!(["m1"]));
    assert_eq!(summary["not_attempted_hosts"], serde_json::json!(["m5"]));
}

fn failed_rollback(_: &HostUpdatePlan, _: Option<&str>) -> rollback::RollbackOutcome {
    rollback::RollbackOutcome::Failed {
        to: Some("v0.136.0".to_owned()),
        reason: "rollback did not verify: daemon is not running".to_owned(),
    }
}

#[test]
fn a_failed_rollback_is_reported_loudly_and_still_stops() {
    let plans = ["m3", "m5"]
        .iter()
        .map(|name| host_update_plan(&named_host(name), "v0.137.0").expect("plan"))
        .collect::<Vec<_>>();
    let mut attempted = Vec::new();
    let mut output = Vec::new();
    let mut ops = TestOps {
        execute: |plan: &HostUpdatePlan| {
            attempted.push(plan.class.clone());
            Ok(evidence("0.137.0"))
        },
        verify: failing_m3_verification,
        rollback: failed_rollback,
        installed: Some("0.136.0".to_owned()),
        rollbacks: Vec::new(),
    };
    let error = apply_plans(&plans, &[], "v0.137.0", true, &mut output, &mut ops)
        .expect_err("failed rollback");
    drop(ops);
    assert_eq!(attempted, ["m3"], "no later host after a failed rollback");
    assert_eq!(error.rollback_failed_host.as_deref(), Some("m3"));
    assert_eq!(error.failure.code, EXIT_ROLLBACK_FAILED);
    assert!(
        error.failure.message.contains("ROLLBACK TO v0.136.0 FAILED: rollback did not verify: daemon is not running; the host needs an operator"),
        "{}",
        error.failure.message
    );
    let receipts = rollout_receipts(output);
    assert!(
        receipts
            .iter()
            .any(|receipt| receipt["event"] == "host_rollback"
                && receipt["outcome"]["rollback"] == "failed")
    );
    let summary = receipts.last().expect("summary");
    assert_eq!(summary["verdict"], "rollback_failed");
    assert_eq!(summary["failed_host"]["needs_operator"], true);
}

#[test]
fn a_committed_transaction_is_rolled_back_after_evidence_or_timeout_failures() {
    let plans = vec![host_update_plan(&named_host("m3"), "v0.137.0").expect("plan")];
    // Evidence the validator rejects: the transaction committed, then lied.
    let mut ops = TestOps {
        execute: |_: &HostUpdatePlan| {
            let mut observed = evidence("0.137.0");
            observed.release_authority_identity = "f".repeat(64);
            Ok(observed)
        },
        verify: verified_ok,
        rollback: rolled_back_ok,
        installed: Some("0.136.0".to_owned()),
        rollbacks: Vec::new(),
    };
    let error = apply_plans(&plans, &[], "v0.137.0", true, &mut Vec::new(), &mut ops)
        .expect_err("evidence failure");
    assert!(error.failure.message.contains("evidence failed"));
    assert!(error.failure.message.contains("rolled back to v0.136.0"));
    assert_eq!(
        ops.rollbacks,
        [("m3".to_owned(), Some("0.136.0".to_owned()))]
    );

    // A timeout: no evidence, but the pre-update probe names the version.
    let mut ops = TestOps {
        execute: |_: &HostUpdatePlan| {
            Err(evidence::PlanPhaseError::Command(
                PlanExecutionError::TimedOut("deadline".to_owned()),
            ))
        },
        verify: verified_ok,
        rollback: rolled_back_ok,
        installed: Some("0.135.2".to_owned()),
        rollbacks: Vec::new(),
    };
    let error =
        apply_plans(&plans, &[], "v0.137.0", true, &mut Vec::new(), &mut ops).expect_err("timeout");
    assert!(error.failure.message.contains("m3 timed out"));
    assert_eq!(
        ops.rollbacks,
        [("m3".to_owned(), Some("0.135.2".to_owned()))]
    );

    // A refusal before mutation is not rolled back.
    let mut ops = TestOps {
        execute: |_: &HostUpdatePlan| {
            Err(evidence::PlanPhaseError::Command(
                PlanExecutionError::Failed("ssh: connection refused".to_owned()),
            ))
        },
        verify: verified_ok,
        rollback: rolled_back_ok,
        installed: Some("0.136.0".to_owned()),
        rollbacks: Vec::new(),
    };
    apply_plans(&plans, &[], "v0.137.0", true, &mut Vec::new(), &mut ops).expect_err("failed");
    assert!(ops.rollbacks.is_empty());
}

#[test]
fn a_busy_host_defers_the_rollout_without_rollback_or_later_hosts() {
    let plans = ["m3", "m5"]
        .iter()
        .map(|name| host_update_plan(&named_host(name), "v0.137.0").expect("plan"))
        .collect::<Vec<_>>();
    let mut output = Vec::new();
    let mut ops = TestOps {
        execute: |_: &HostUpdatePlan| {
            Err(evidence::PlanPhaseError::Command(
                PlanExecutionError::HostBusy("sandbox canary owns the host".to_owned()),
            ))
        },
        verify: verified_ok,
        rollback: rolled_back_ok,
        installed: Some("0.136.0".to_owned()),
        rollbacks: Vec::new(),
    };
    let error =
        apply_plans(&plans, &[], "v0.137.0", true, &mut output, &mut ops).expect_err("deferred");
    assert!(
        ops.rollbacks.is_empty(),
        "an untouched busy host is never rolled back"
    );
    assert!(error.rollback_failed_host.is_none());
    assert_eq!(error.failure.code, EXIT_CONTROLLER_BUSY);
    assert!(
        error.failure.message.contains("deferred at m3 is busy")
            && error.failure.message.contains("m3, m5"),
        "{}",
        error.failure.message
    );
    let summary = rollout_receipts(output).pop().expect("summary");
    assert_eq!(summary["verdict"], "deferred");
    assert_eq!(summary["not_attempted_hosts"], serde_json::json!(["m5"]));
}

#[test]
fn a_failure_before_mutation_is_never_rolled_back_and_a_post_commit_one_always_is() {
    let plans = vec![host_update_plan(&named_host("studio"), "v0.137.0").expect("plan")];
    // A controller-local probe timing out before the update command ran: the
    // host is untouched, so nothing is rolled back, even with no known
    // previous version (which would otherwise quarantine a healthy host).
    let mut ops = TestOps {
        execute: |_: &HostUpdatePlan| {
            Err(evidence::PlanPhaseError::BeforeMutation(
                PlanExecutionError::TimedOut(
                    "daemon status for host class studio exhausted the deadline".to_owned(),
                ),
            ))
        },
        verify: verified_ok,
        rollback: failed_rollback,
        installed: None,
        rollbacks: Vec::new(),
    };
    let error = apply_plans(&plans, &[], "v0.137.0", true, &mut Vec::new(), &mut ops)
        .expect_err("before-mutation failure");
    assert!(
        ops.rollbacks.is_empty(),
        "an untouched host is never rolled back"
    );
    assert!(
        error.rollback_failed_host.is_none(),
        "a healthy host is never quarantined"
    );
    assert!(error.failure.message.contains("failed before any change"));

    // The update committed but its evidence could not be collected: the host
    // runs something unverified, so it is rolled back, never taken as current.
    let mut ops = TestOps {
        execute: |_: &HostUpdatePlan| {
            Err(evidence::PlanPhaseError::AfterCommit(
                PlanExecutionError::Failed(
                    "remote evidence missing SHIPYARD_FLEET_AFTER_STATUS".to_owned(),
                ),
            ))
        },
        verify: verified_ok,
        rollback: rolled_back_ok,
        installed: Some("0.136.0".to_owned()),
        rollbacks: Vec::new(),
    };
    let error = apply_plans(&plans, &[], "v0.137.0", true, &mut Vec::new(), &mut ops)
        .expect_err("post-commit failure");
    assert_eq!(
        ops.rollbacks,
        [("studio".to_owned(), Some("0.136.0".to_owned()))]
    );
    assert!(
        error
            .failure
            .message
            .contains("updated but its evidence could not be collected")
    );
    assert!(error.failure.message.contains("rolled back to v0.136.0"));
}

#[test]
fn quarantined_hosts_are_excluded_from_every_rollout() {
    let mut plans = ["m1", "m5", "studio"]
        .iter()
        .map(|name| host_update_plan(&named_host(name), "v0.137.0").expect("plan"))
        .collect::<Vec<_>>();
    let mut ledger = fleet_state::RolloutLedger::default();
    ledger.quarantined.insert(
        "m5".to_owned(),
        fleet_state::Quarantine {
            tag: "v0.136.0".to_owned(),
            reason: "rollback failed".to_owned(),
            since: chrono::Utc::now(),
        },
    );
    let skipped = exclude_quarantined(&mut plans, &ledger, chrono::Utc::now());
    assert_eq!(
        skipped
            .iter()
            .map(|h| h.host_class.as_str())
            .collect::<Vec<_>>(),
        ["m5"]
    );
    assert_eq!(
        plans
            .iter()
            .map(|plan| plan.class.as_str())
            .collect::<Vec<_>>(),
        ["m1", "studio"]
    );
}

#[test]
fn a_fleet_update_rollback_failure_quarantines_and_alerts() {
    let temp = tempfile::tempdir().expect("temp");
    let mut alerts = Vec::new();
    let failure = RolloutFailure {
        rollback_failed_host: Some("m5".to_owned()),
        failure: CliFailure::new(EXIT_ROLLBACK_FAILED, "ROLLBACK TO v0.208.0 FAILED"),
    };
    let error = record_cli_rollback_failure(temp.path(), "0.209.0", failure, |title, body| {
        alerts.push((title.to_owned(), body.to_owned()));
        Ok(())
    });
    assert_eq!(error.code, EXIT_ROLLBACK_FAILED);
    assert!(
        error
            .message
            .contains("m5 is quarantined and an alert was raised")
    );
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].0, fleet_state::alert_title("v0.209.0"));
    assert!(alerts[0].1.contains("--clear-host m5"));
    assert!(!alerts[0].1.contains("ROLLBACK TO v0.208.0 FAILED"));
    let ledger = fleet_state::read_ledger(temp.path()).expect("ledger");
    assert_eq!(ledger.quarantined["m5"].tag, "v0.209.0");
    assert_eq!(
        ledger.quarantined["m5"].reason,
        "ROLLBACK TO v0.208.0 FAILED"
    );
    assert!(ledger.tags["v0.209.0"].terminal.is_some());

    // Clearing the host releases the quarantine and reopens its terminal tag.
    let mut output = Vec::new();
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Shipyard,
        Some(temp.path().join("global")),
        Some(temp.path().to_path_buf()),
    );
    clear_quarantined_host(&paths, "m5", &mut output).expect("clear");
    assert!(String::from_utf8_lossy(&output).contains("cleared m5"));
    let ledger = fleet_state::read_ledger(temp.path()).expect("ledger");
    assert!(ledger.quarantined.is_empty());
    assert!(ledger.tags["v0.209.0"].terminal.is_none());

    // An ordinary failure records nothing.
    let temp = tempfile::tempdir().expect("temp");
    let failure = RolloutFailure::from(CliFailure::new(1, "m1 failed"));
    let error = record_cli_rollback_failure(temp.path(), "v0.209.0", failure, |_, _| {
        panic!("no alert for an ordinary failure")
    });
    assert_eq!(error.code, 1);
    assert!(!fleet_state::ledger_path(temp.path()).exists());
}

#[test]
fn a_pair_hash_disagreement_rolls_the_disagreeing_host_back() {
    let plans = ["m1", "m3"]
        .iter()
        .map(|name| host_update_plan(&named_host(name), "v0.137.0").expect("plan"))
        .collect::<Vec<_>>();
    let mut ops = TestOps {
        execute: |plan: &HostUpdatePlan| {
            let mut observed = evidence("0.137.0");
            if plan.class == "m3" {
                observed.after_pair.primary.sha256 = "d".repeat(64);
                observed.executable_sha256 = "d".repeat(64);
                observed.daemon_runtime.loaded_executable_sha256 = "d".repeat(64);
                observed
                    .auth_support_after
                    .generation
                    .as_mut()
                    .expect("generation")
                    .binary
                    .sha256 = "d".repeat(64);
            }
            Ok(observed)
        },
        verify: verified_ok,
        rollback: rolled_back_ok,
        installed: Some("0.136.0".to_owned()),
        rollbacks: Vec::new(),
    };
    let error = apply_plans(&plans, &[], "v0.137.0", true, &mut Vec::new(), &mut ops)
        .expect_err("pair drift");
    assert!(error.failure.message.contains("hashes disagreed"));
    assert_eq!(ops.rollbacks.len(), 1);
    assert_eq!(ops.rollbacks[0].0, "m3");
}

#[test]
fn lagging_only_skips_current_and_ahead_hosts_and_fails_closed_on_unknown() {
    let plans = ["m1", "m3", "m5"]
        .iter()
        .map(|name| host_update_plan(&named_host(name), "v0.137.0").expect("plan"))
        .collect::<Vec<_>>();
    let versions = [
        ("m1", Some("0.137.0")),
        ("m3", Some("0.136.1")),
        ("m5", Some("0.138.0")),
    ];
    let probe = |plan: &HostUpdatePlan| {
        let version = versions
            .iter()
            .find(|(name, _)| *name == plan.class)
            .and_then(|(_, version)| *version);
        fleet_state::HostVersion {
            host_class: plan.class.clone(),
            ssh: plan.ssh.clone(),
            version: version.map(ToOwned::to_owned),
            error: None,
            lagging: None,
            declares_host_classes: None,
        }
    };
    let (lagging, current) =
        partition_lagging(plans.clone(), "v0.137.0", probe).expect("partition");
    assert_eq!(
        lagging
            .iter()
            .map(|plan| plan.class.as_str())
            .collect::<Vec<_>>(),
        ["m3"]
    );
    assert_eq!(
        current,
        ["m1", "m5"],
        "current and ahead hosts are never reinstalled"
    );

    let unreadable = |plan: &HostUpdatePlan| fleet_state::HostVersion {
        host_class: plan.class.clone(),
        ssh: plan.ssh.clone(),
        version: None,
        error: Some("ssh: timed out".to_owned()),
        lagging: None,
        declares_host_classes: None,
    };
    let error = partition_lagging(plans, "v0.137.0", unreadable).expect_err("unknown");
    assert!(
        error
            .message
            .contains("cannot read the installed version on m1")
    );

    let mut output = Vec::new();
    apply_plans(
        &[],
        &["m1".to_owned(), "m5".to_owned()],
        "v0.137.0",
        true,
        &mut output,
        &mut TestOps {
            execute: |_: &HostUpdatePlan| -> Result<HostUpdateEvidence, evidence::PlanPhaseError> {
                panic!("nothing lags")
            },
            verify: verified_ok,
            rollback: rolled_back_ok,
            installed: None,
            rollbacks: Vec::new(),
        },
    )
    .expect("nothing to do is success");
    let summary = rollout_receipts(output).pop().expect("summary");
    assert_eq!(summary["verdict"], "verified");
    assert_eq!(
        summary["already_current_hosts"],
        serde_json::json!(["m1", "m5"])
    );
}

// fleet-update refuses to run as a non-Unix controller before it reaches the
// lock (see non_unix_tests), so the lock contract is Unix-only.
#[cfg(unix)]
#[test]
fn fleet_update_apply_refuses_while_another_rollout_holds_the_lock() {
    let temp = tempfile::tempdir().expect("temp");
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Shipyard,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    let held = controller_lock::try_acquire(&paths.state_dir)
        .expect("lock")
        .expect("free");
    let args = FleetUpdateArgs {
        to: "v0.209.0".to_owned(),
        host_classes: Vec::new(),
        all_hosts: true,
        apply: true,
        lagging_only: true,
        skip_canary_smoke: false,
        clear_host: None,
        close_stale: false,
    };
    let mut output = Vec::new();
    let error = fleet_update_command(
        &args,
        RuntimeMode::Shipyard,
        temp.path(),
        &paths,
        true,
        &mut output,
    )
    .expect_err("held lock");
    assert_eq!(error.code, EXIT_CONTROLLER_BUSY);
    assert!(
        error
            .message
            .contains("another fleet rollout holds the controller lock")
    );
    assert!(output.is_empty(), "nothing was planned or touched");
    drop(held);
}

#[test]
fn filed_alert_becomes_stale_after_ledger_condition_is_cleared() {
    let tag = "v0.209.0";
    let title = fleet_state::alert_title(tag);
    let issues = vec![(17, title.clone())];
    let mut ledger = fleet_state::RolloutLedger::default();
    ledger.tags.insert(
        tag.to_owned(),
        fleet_state::TagRecord {
            terminal: Some("rollback failed on m5: host unreachable".to_owned()),
        },
    );
    assert!(
        stale_alerts(issues.clone(), &ledger)
            .expect("valid alert title")
            .is_empty()
    );
    ledger.tags.remove(tag);
    assert_eq!(
        stale_alerts(issues, &ledger).expect("valid alert title"),
        vec![(17, tag.to_owned())]
    );
}

#[test]
fn still_present_alert_stays_open_and_dedupe_title_is_unchanged() {
    let tag = "v0.209.0";
    let title = fleet_state::alert_title(tag);
    let mut ledger = fleet_state::RolloutLedger::default();
    ledger.quarantined.insert(
        "m5".to_owned(),
        fleet_state::Quarantine {
            tag: tag.to_owned(),
            reason: "host unreachable".to_owned(),
            since: chrono::Utc::now(),
        },
    );
    assert!(
        stale_alerts(vec![(17, title.clone())], &ledger)
            .expect("valid alert title")
            .is_empty()
    );
    let found = serde_json::json!({
        "incomplete_results": false,
        "items": [{"number": 17, "title": title, "state": "open"}]
    });
    assert_eq!(
        release_authority::existing_alert_issue(&found, &fleet_state::alert_title(tag)),
        Ok(Some(17))
    );
    assert!(stale_alerts(vec![(18, "fleet-reconcile: malformed".to_owned())], &ledger).is_err());
}

#[test]
fn rollback_target_is_the_pre_update_version_when_a_governed_one_exists() {
    let plan = host_update_plan(&named_host("m1"), "v0.140.0").expect("plan");
    assert_eq!(
        rollback::rollback_target(&plan, Some("0.138.2")).as_deref(),
        Ok("v0.138.2")
    );
    assert_eq!(
        rollback::rollback_target(&plan, Some("v0.138.2")).as_deref(),
        Ok("v0.138.2")
    );
    assert!(
        rollback::rollback_target(&plan, Some("0.140.0"))
            .expect_err("same")
            .contains("no earlier version")
    );
    assert!(
        rollback::rollback_target(&plan, Some("0.120.0"))
            .expect_err("old")
            .contains("predates")
    );
    assert!(rollback::rollback_target(&plan, None).is_err());
}

// The local (controller) plan needs an absolute Unix shipyard_bin path.
#[cfg(unix)]
#[test]
fn the_controller_host_is_always_updated_last() {
    let mut local = named_host("studio");
    local.ssh = None;
    local.shipyard_bin = Some("/Users/ci/.local/bin/shipyard".to_owned());
    let mut plans = vec![
        host_update_plan(&local, "v0.137.0").expect("local plan"),
        host_update_plan(&named_host("m1"), "v0.137.0").expect("plan"),
        host_update_plan(&named_host("m5"), "v0.137.0").expect("plan"),
        host_update_plan(&named_host("m7-new-rack"), "v0.137.0").expect("plan"),
    ];
    order_controller_last(&mut plans);
    let order = plans
        .iter()
        .map(|plan| plan.class.as_str())
        .collect::<Vec<_>>();
    assert_eq!(order, ["m1", "m5", "m7-new-rack", "studio"]);
}

#[test]
fn a_fully_verified_rollout_ends_with_a_verified_summary() {
    let plans = ["m1", "m3"]
        .iter()
        .map(|name| host_update_plan(&named_host(name), "v0.137.0").expect("plan"))
        .collect::<Vec<_>>();
    let mut output = Vec::new();
    apply_plans_for_test(&plans, "v0.137.0", true, &mut output, |_| {
        Ok(evidence("0.137.0"))
    })
    .expect("verified rollout");
    let rendered = String::from_utf8(output).expect("UTF-8");
    let summary = serde_json::Deserializer::from_str(&rendered)
        .into_iter::<Value>()
        .last()
        .expect("summary")
        .expect("json");
    assert_eq!(summary["verdict"], "verified");
    assert_eq!(summary["verified_hosts"], serde_json::json!(["m1", "m3"]));
}

/// Run the real verification script locally against a fake installed binary,
/// so the shell the host executes (not just the judge) is covered.
#[cfg(unix)]
#[test]
fn verification_script_installs_guards_and_reads_every_fact_on_the_host() {
    let temp = tempfile::tempdir().expect("temp");
    let bin = temp.path().join("shipyard");
    let log = temp.path().join("calls");
    let state_dir = temp.path().join("state");
    std::fs::create_dir_all(state_dir.join("daemon")).expect("daemon dir");
    let live_pid = std::process::id();
    std::fs::write(state_dir.join("daemon/daemon.pid"), format!("{live_pid}\n")).expect("pid");
    crate::test_support::write_executable_script(
        &bin,
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> '{log}'\n\
             case \"$*\" in\n\
             \x20 --version) echo 'shipyard 0.137.0' ;;\n\
             \x20 *'daemon status'*) printf '%s' '{{\"command\":\"daemon:status\",\"running\":true,\"shipyard_version\":\"0.137.0\"}}' ;;\n\
             \x20 'guards --help') exit 0 ;;\n\
             \x20 '--json guards install') printf '%s' '{INSTALL_OK}' ;;\n\
             \x20 '--json guards status') if [ -f '{marker}' ]; then printf '%s' '{GUARDS_CURRENT}'; else : > '{marker}'; printf '%s' '{GUARDS_BEFORE_STALE}'; fi ;;\n\
             \x20 *) exit 9 ;;\n\
             esac\n",
            log = log.display(),
            marker = temp.path().join("status-read").display()
        ),
    );
    let mut plan = host_update_plan(&named_host("studio"), "v0.137.0").expect("plan");
    plan.ssh = None;
    plan.binary = bin;
    plan.state_dir = state_dir;

    let verdict = verify::verify_host(&plan, live_pid);

    assert!(verdict.verified(), "{verdict:?}");
    assert_eq!(verdict.guards, "current");
    assert!(verdict.guards_installed);
    assert_eq!(
        verdict.guards_replaced,
        ["queue-arm-guard (replaced sha256 abc123)"]
    );
    let calls = std::fs::read_to_string(log).expect("calls");
    assert!(calls.contains("--json guards install"), "{calls}");
    assert!(calls.contains("--json guards status"), "{calls}");
    assert!(calls.contains("--json daemon status"), "{calls}");
}

#[test]
fn doctor_flags_a_host_only_once_it_lags_past_the_soak() {
    let now = chrono::Utc::now();
    let latest = fleet_state::PublishedRelease {
        tag: "v0.208.0".to_owned(),
        published_at: now - chrono::Duration::minutes(45),
    };
    let row = |version: Option<&str>, lagging: Option<bool>| fleet_state::HostVersion {
        host_class: "m5".to_owned(),
        ssh: Some("blackbook".to_owned()),
        version: version.map(ToOwned::to_owned),
        error: version.is_none().then(|| "ssh: timed out".to_owned()),
        lagging,
        declares_host_classes: None,
    };
    let lagging =
        fleet_doctor::fleet_version_row(&row(Some("0.205.0"), Some(true)), Some(&latest), now, 30);
    assert!(!lagging.ok);
    assert!(
        lagging
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("lags v0.208.0 past the 30-minute soak")
    );
    let soaking =
        fleet_doctor::fleet_version_row(&row(Some("0.205.0"), Some(true)), Some(&latest), now, 60);
    assert!(soaking.ok, "{soaking:?}");
    let current =
        fleet_doctor::fleet_version_row(&row(Some("0.208.0"), Some(false)), Some(&latest), now, 30);
    assert!(current.ok);
    let unknown = fleet_doctor::fleet_version_row(&row(None, None), Some(&latest), now, 30);
    assert!(!unknown.ok);
    assert!(
        unknown
            .error
            .as_deref()
            .unwrap_or_default()
            .starts_with("UNKNOWN: ssh: timed out")
    );
    let no_release = fleet_doctor::fleet_version_row(&row(Some("0.205.0"), None), None, now, 30);
    assert!(!no_release.ok);
}

#[test]
fn pr_watch_fleet_rows_fail_only_when_no_host_completes_passes() {
    use crate::pr_watch::liveness::{Liveness, RepoLiveness};
    let scanner = |fresh: bool| Liveness {
        enabled: true,
        stale_after_minutes: 45,
        repos: vec![RepoLiveness {
            repo: "o/r".to_owned(),
            last_scan_at: Some(chrono::Utc::now()),
            age_minutes: Some(if fresh { 5 } else { 90 }),
            fresh,
            error: None,
            coverage: None,
        }],
    };
    let quiet = Liveness {
        enabled: false,
        stale_after_minutes: 45,
        repos: Vec::new(),
    };
    let rows = fleet_doctor::pr_watch_fleet_rows(&[
        ("m3".to_owned(), Ok(quiet.clone())),
        ("m5s".to_owned(), Ok(scanner(true))),
        ("m1".to_owned(), Err("old Shipyard".to_owned())),
    ]);
    assert!(rows["pr-watch:fleet"].ok, "{rows:?}");
    assert_eq!(
        rows["pr-watch:fleet"].version.as_deref(),
        Some("scanning on m5s")
    );
    assert!(rows["pr-watch:m5s"].ok);
    assert!(!rows.contains_key("pr-watch:m3"), "a quiet host has no row");
    assert!(
        rows["pr-watch:m1"].ok,
        "an unanswered host reports, never fails alone"
    );

    // The only scanner went stale: both its row and the fleet row fail.
    let rows = fleet_doctor::pr_watch_fleet_rows(&[
        ("m3".to_owned(), Ok(quiet.clone())),
        ("m5s".to_owned(), Ok(scanner(false))),
    ]);
    assert!(!rows["pr-watch:m5s"].ok);
    assert!(!rows["pr-watch:fleet"].ok);
    assert!(
        rows["pr-watch:fleet"]
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("only stale scanners: m5s")),
        "{rows:?}"
    );

    // Nobody scans at all.
    let rows = fleet_doctor::pr_watch_fleet_rows(&[("m3".to_owned(), Ok(quiet))]);
    assert!(!rows["pr-watch:fleet"].ok);
}

/// [`TestOps`] with a scripted canary smoke, recording which hosts were smoked.
struct CanaryOps<E, V, R> {
    inner: TestOps<E, V, R>,
    /// Outcomes served in order; `Passed` once exhausted.
    smoke: Vec<canary::SmokeOutcome>,
    smoked: Vec<String>,
}

impl<E, V, R> HostOps for CanaryOps<E, V, R>
where
    E: FnMut(&HostUpdatePlan) -> Result<HostUpdateEvidence, evidence::PlanPhaseError>,
    V: FnMut(&HostUpdatePlan, u32) -> verify::HostVerification,
    R: FnMut(&HostUpdatePlan, Option<&str>) -> rollback::RollbackOutcome,
{
    fn installed_version(&mut self, plan: &HostUpdatePlan) -> Option<String> {
        self.inner.installed_version(plan)
    }
    fn execute(
        &mut self,
        plan: &HostUpdatePlan,
    ) -> Result<HostUpdateEvidence, evidence::PlanPhaseError> {
        self.inner.execute(plan)
    }
    fn verify(&mut self, plan: &HostUpdatePlan, daemon_pid: u32) -> verify::HostVerification {
        self.inner.verify(plan, daemon_pid)
    }
    fn canary_smoke(
        &mut self,
        plan: &HostUpdatePlan,
        _evidence: &HostUpdateEvidence,
    ) -> canary::SmokeOutcome {
        self.smoked.push(plan.class.clone());
        if self.smoke.is_empty() {
            canary::SmokeOutcome::Passed { probes: Vec::new() }
        } else {
            self.smoke.remove(0)
        }
    }
    fn rollback(
        &mut self,
        plan: &HostUpdatePlan,
        previous: Option<&str>,
    ) -> rollback::RollbackOutcome {
        self.inner.rollback(plan, previous)
    }
}

fn three_plans() -> Vec<HostUpdatePlan> {
    ["m1", "m3", "m5"]
        .iter()
        .map(|name| host_update_plan(&named_host(name), "v0.137.0").expect("plan"))
        .collect()
}

#[test]
fn a_failed_canary_smoke_rolls_the_canary_back_and_touches_no_other_host() {
    let plans = three_plans();
    let mut attempted = Vec::new();
    let mut output = Vec::new();
    let mut ops = CanaryOps {
        inner: TestOps {
            execute: |plan: &HostUpdatePlan| {
                attempted.push(plan.class.clone());
                Ok(evidence("0.137.0"))
            },
            verify: verified_ok,
            rollback: rolled_back_ok,
            installed: Some("0.136.0".to_owned()),
            rollbacks: Vec::new(),
        },
        smoke: vec![canary::SmokeOutcome::Failed {
            probes: Vec::new(),
            reason: "Generous-Corp/pulp: exit 1 verdict error reason observation_failed: GraphQL: ... exceeds the maximum limit of 500,000.".to_owned(),
        }],
        smoked: Vec::new(),
    };
    let error = apply_plans(&plans, &[], "v0.137.0", true, &mut output, &mut ops)
        .expect_err("a failed canary smoke must stop the rollout");
    let rollbacks = ops.inner.rollbacks.clone();
    let smoked = ops.smoked.clone();
    drop(ops);
    assert_eq!(attempted, ["m1"], "no host after the canary is touched");
    assert_eq!(smoked, ["m1"]);
    assert_eq!(
        rollbacks,
        [("m1".to_owned(), Some("0.136.0".to_owned()))],
        "the canary is restored to its pre-update version"
    );
    assert!(error.rollback_failed_host.is_none());
    assert_eq!(error.failure.code, 1);
    let message = &error.failure.message;
    assert!(
        message.contains("m1 (canary) failed its post-update smoke"),
        "{message}"
    );
    assert!(
        message.contains("exceeds the maximum limit of 500,000"),
        "{message}"
    );
    assert!(
        message.contains("hosts not verified at v0.137.0: m1, m3, m5"),
        "{message}"
    );
    let receipts = rollout_receipts(output);
    let smoke = receipts
        .iter()
        .find(|receipt| receipt["event"] == "canary_smoke")
        .expect("canary smoke receipt");
    assert_eq!(smoke["host_class"], "m1");
    assert_eq!(smoke["result"]["outcome"], "failed");
    let summary = receipts.last().expect("summary");
    assert_eq!(summary["event"], "fleet_summary");
    assert_eq!(summary["verdict"], "failed");
    assert_eq!(summary["verified_hosts"], serde_json::json!([]));
    assert_eq!(
        summary["not_attempted_hosts"],
        serde_json::json!(["m3", "m5"])
    );
}

#[test]
fn a_passing_canary_smoke_lets_the_rollout_continue_and_smokes_only_the_canary() {
    let plans = three_plans();
    let mut attempted = Vec::new();
    let mut ops = CanaryOps {
        inner: TestOps {
            execute: |plan: &HostUpdatePlan| {
                attempted.push(plan.class.clone());
                Ok(evidence("0.137.0"))
            },
            verify: verified_ok,
            rollback: rolled_back_ok,
            installed: Some("0.136.0".to_owned()),
            rollbacks: Vec::new(),
        },
        smoke: vec![canary::SmokeOutcome::Passed { probes: Vec::new() }],
        smoked: Vec::new(),
    };
    apply_plans(&plans, &[], "v0.137.0", true, &mut Vec::new(), &mut ops)
        .expect("a passing canary lets the rollout finish");
    let smoked = ops.smoked.clone();
    let rollbacks = ops.inner.rollbacks.clone();
    drop(ops);
    assert_eq!(attempted, ["m1", "m3", "m5"]);
    assert_eq!(smoked, ["m1"]);
    assert!(rollbacks.is_empty());
}

fn smoke_spec_for(repos: &[&str]) -> canary::SmokeSpec {
    canary::SmokeSpec {
        repos: repos.iter().map(|repo| (*repo).to_owned()).collect(),
        base: "main".to_owned(),
        labels: vec!["self-hosted".to_owned(), "macos".to_owned()],
    }
}

#[test]
fn canary_smoke_judge_accepts_only_an_observed_verdict() {
    let spec = smoke_spec_for(&["o/a", "o/b"]);
    let passed = canary::judge(
        &spec,
        "SHIPYARD_CANARY_SMOKE=o/a|0|{\"verdict\":\"admit\",\"reason\":\"clean\",\"repo\":\"o/a\"}\n\
         SHIPYARD_CANARY_SMOKE_STDERR=o/a|\n\
         SHIPYARD_CANARY_SMOKE=o/b|3|{\"verdict\":\"defer\",\"reason\":\"stale_compatible_runs\",\"repo\":\"O/B\"}\n",
    );
    assert!(
        matches!(passed, canary::SmokeOutcome::Passed { .. }),
        "{passed:?}"
    );

    let failed = canary::judge(
        &spec,
        "SHIPYARD_CANARY_SMOKE=o/a|0|{\"verdict\":\"admit\",\"repo\":\"o/a\"}\n\
         SHIPYARD_CANARY_SMOKE=o/b|1|{\"verdict\":\"error\",\"reason\":\"observation_failed\",\"repo\":\"o/b\",\"error\":\"GraphQL: exceeds the maximum limit of 500,000\"}\n",
    );
    let reason = failed.failed().expect("an error verdict fails the smoke");
    assert!(
        reason.contains("o/b: exit 1 verdict error reason observation_failed"),
        "{reason}"
    );
    assert!(reason.contains("500,000"), "{reason}");
    assert!(!reason.contains("o/a"), "{reason}");

    // A crashed binary prints no JSON; its stderr is the evidence.
    let crashed = canary::judge(
        &smoke_spec_for(&["o/a"]),
        "SHIPYARD_CANARY_SMOKE=o/a|2|\nSHIPYARD_CANARY_SMOKE_STDERR=o/a|error: unrecognized subcommand\n",
    );
    let reason = crashed.failed().expect("no verdict fails");
    assert!(reason.contains("unrecognized subcommand"), "{reason}");

    // A repository with no result line, or two, cannot pass.
    let missing = canary::judge(
        &spec,
        "SHIPYARD_CANARY_SMOKE=o/a|0|{\"verdict\":\"admit\",\"repo\":\"o/a\"}\n",
    );
    assert!(
        missing
            .failed()
            .expect("missing")
            .contains("o/b: no single smoke result")
    );
    // Exit and verdict must agree.
    let mismatched = canary::judge(
        &smoke_spec_for(&["o/a"]),
        "SHIPYARD_CANARY_SMOKE=o/a|0|{\"verdict\":\"defer\",\"reason\":\"stale_compatible_runs\",\"repo\":\"o/a\"}\n",
    );
    assert!(mismatched.failed().is_some());
    // The verdict must name the requested repository.
    for repo_field in ["", ",\"repo\":\"o/other\""] {
        let unnamed = canary::judge(
            &smoke_spec_for(&["o/a"]),
            &format!("SHIPYARD_CANARY_SMOKE=o/a|0|{{\"verdict\":\"admit\"{repo_field}}}\n"),
        );
        assert!(unnamed.failed().is_some(), "{repo_field}");
    }
}

/// A defer returned because another admission holds the observation lock was
/// decided before any GitHub read. It must not let a binary that cannot
/// observe GitHub pass the canary.
#[test]
fn a_lock_held_defer_does_not_pass_the_canary_smoke() {
    for reason in ["observation_in_progress", "stewardship_in_progress"] {
        let outcome = canary::judge(
            &smoke_spec_for(&["o/a"]),
            &format!(
                "SHIPYARD_CANARY_SMOKE=o/a|3|{{\"verdict\":\"defer\",\"reason\":\"{reason}\",\"repo\":\"o/a\"}}\n"
            ),
        );
        let failure = outcome
            .failed()
            .expect("a lock-held defer is not an observation");
        assert!(failure.contains(reason), "{failure}");
    }
}

#[test]
fn canary_smoke_spec_prefers_configured_repos_then_the_daemon_repos() {
    let labels = vec!["self-hosted".to_owned()];
    let daemon = vec!["o/served".to_owned()];
    let spec = canary::smoke_spec(&toml::Table::new(), &labels, &daemon).expect("spec");
    assert_eq!(spec.repos, ["o/served"]);
    assert_eq!(spec.base, "main");
    assert_eq!(spec.labels, labels);

    let config: toml::Table = toml::from_str(
        "[fleet_update]\nsmoke_repos = [\"o/x\", \"o/x\", \"o/y\"]\nsmoke_base = \"trunk\"\n",
    )
    .expect("config");
    let spec = canary::smoke_spec(&config, &labels, &daemon).expect("spec");
    assert_eq!(spec.repos, ["o/x", "o/y"]);
    assert_eq!(spec.base, "trunk");

    let bad: toml::Table =
        toml::from_str("[fleet_update]\nsmoke_repos = \"o/x\"\n").expect("config");
    assert!(canary::smoke_spec(&bad, &labels, &daemon).is_err());
}

#[test]
fn canary_smoke_with_nothing_to_observe_is_reported_as_skipped_not_passed() {
    let plan = host_update_plan(&named_host("m1"), "v0.137.0").expect("plan");
    let none = canary::run_smoke(&plan, &smoke_spec_for(&[]));
    assert!(
        matches!(none, canary::SmokeOutcome::Skipped { .. }),
        "{none:?}"
    );
    assert!(none.failed().is_none());
    let mut unlabeled = smoke_spec_for(&["o/a"]);
    unlabeled.labels.clear();
    assert!(matches!(
        canary::run_smoke(&plan, &unlabeled),
        canary::SmokeOutcome::Skipped { .. }
    ));
}

/// The emitted script runs the installed binary read-only (never `--apply`)
/// and its transcript round-trips through the judge.
#[cfg(unix)]
#[test]
fn canary_smoke_script_runs_admission_read_only_and_reports_each_repo() {
    let temp = tempfile::tempdir().expect("temp");
    let fake = temp.path().join("shipyard");
    let calls = temp.path().join("calls");
    crate::test_support::write_executable_script(
        &fake,
        &format!(
            "#!/bin/sh\ncase \"$*\" in *--help*) exit 0 ;; esac\nprintf '%s\\n' \"$*\" >> '{}'\ncase \"$*\" in\n  *'--repo o/good'*) printf '%s\\n' '{{\"verdict\":\"admit\",\"reason\":\"clean\",\"repo\":\"o/good\"}}' ;;\n  *) printf '%s\\n' '{{\"verdict\":\"error\",\"reason\":\"observation_failed\",\"error\":\"node limit\"}}'; echo 'gh failed' >&2; exit 1 ;;\nesac\n",
            calls.display()
        ),
    );
    let mut plan = host_update_plan(&named_host("m1"), "v0.137.0").expect("plan");
    plan.binary = fake;
    let spec = smoke_spec_for(&["o/bad", "o/good"]);
    let output = Command::new("/bin/bash")
        .args(["-c", &canary::smoke_script(&plan, &spec)])
        .output()
        .expect("run smoke script");
    assert!(output.status.success());
    let outcome = canary::judge(&spec, &String::from_utf8_lossy(&output.stdout));
    let reason = outcome.failed().expect("the bad repo fails the smoke");
    assert!(reason.contains("o/bad: exit 1 verdict error"), "{reason}");
    assert!(reason.contains("node limit"), "{reason}");
    assert!(!reason.contains("o/good"), "{reason}");
    let calls = std::fs::read_to_string(&calls).expect("calls");
    assert_eq!(calls.lines().count(), 2, "{calls}");
    for line in calls.lines() {
        assert!(line.contains("runner admission-clean"), "{line}");
        assert!(line.contains("--labels self-hosted,macos"), "{line}");
        assert!(line.contains("--base main"), "{line}");
        assert!(!line.contains("--apply"), "the smoke never mutates: {line}");
        assert!(
            !line.contains(&format!("--state-dir {}", plan.state_dir.display())),
            "the smoke never contends on the production state dir: {line}"
        );
        assert!(line.contains("--state-dir /"), "{line}");
    }
}

/// The remote scripts must not name `/usr/bin/python3` directly: on a Mac
/// whose Xcode license lapsed it is a shim that exits 69, which made every
/// fleet-update to that host (rollbacks included) exit 69.
#[cfg(unix)]
#[test]
fn remote_python_skips_a_shim_that_does_not_run_and_fails_closed_when_none_does() {
    let candidates = "/opt/homebrew/bin/python3 /usr/local/bin/python3 /usr/bin/python3";
    assert!(command::REMOTE_PYTHON.contains(candidates));
    let temp = tempfile::tempdir().expect("temp");
    let shim = temp.path().join("shim-python3");
    let good = temp.path().join("good-python3");
    crate::test_support::write_executable_script(
        &shim,
        "#!/bin/sh\necho 'You have not agreed to the Xcode license agreements.' >&2\nexit 69\n",
    );
    crate::test_support::write_executable_script(&good, "#!/bin/sh\nexit 0\n");
    let select = |list: &str| {
        Command::new("/bin/bash")
            .args([
                "-c",
                &format!(
                    "printf 'selected=%s\\n' {}",
                    command::REMOTE_PYTHON.replace(candidates, list)
                ),
            ])
            .output()
            .expect("run selector")
    };
    let missing = temp.path().join("missing-python3");
    let chosen = select(&format!(
        "{} {} {}",
        shim.display(),
        missing.display(),
        good.display()
    ));
    assert_eq!(
        String::from_utf8_lossy(&chosen.stdout).trim(),
        format!("selected={}", good.display())
    );
    let none = select(&format!("{} {}", shim.display(), missing.display()));
    assert_eq!(String::from_utf8_lossy(&none.stdout).trim(), "selected=");
    assert!(
        String::from_utf8_lossy(&none.stderr).contains("no runnable python3"),
        "{}",
        String::from_utf8_lossy(&none.stderr)
    );
    let resolver = command::resolver_auth_token_command(
        Path::new("/Users/ci/.local/bin/shipyard"),
        "shipyard",
        Path::new("/Users/ci/Library/Application Support/shipyard"),
        "v0.137.0",
        "danielraffel/Shipyard",
        Path::new("/Users/ci/.local/bin/ghapp"),
    );
    assert!(resolver.contains(command::REMOTE_PYTHON), "{resolver}");
    assert!(!resolver.contains("| /usr/bin/python3"), "{resolver}");
}

/// Whether a target can be smoked is decided from its tag. A binary whose
/// probe errors for any other reason fails the smoke; it is never read as
/// "too old to smoke".
#[cfg(unix)]
#[test]
fn canary_smoke_unsupported_is_decided_by_tag_and_an_erroring_binary_fails() {
    let mut old = host_update_plan(&named_host("m1"), "v0.137.0").expect("plan");
    "v0.93.0".clone_into(&mut old.target);
    old.binary = PathBuf::from("/nonexistent/shipyard");
    assert!(matches!(
        canary::run_smoke(&old, &smoke_spec_for(&["o/a"])),
        canary::SmokeOutcome::Skipped { .. }
    ));

    let temp = tempfile::tempdir().expect("temp");
    let fake = temp.path().join("shipyard");
    crate::test_support::write_executable_script(
        &fake,
        "#!/bin/sh\necho 'thread main panicked' >&2\nexit 101\n",
    );
    let mut plan = host_update_plan(&named_host("m1"), "v0.137.0").expect("plan");
    plan.binary = fake;
    let spec = smoke_spec_for(&["o/a"]);
    let output = Command::new("/bin/bash")
        .args(["-c", &canary::smoke_script(&plan, &spec)])
        .output()
        .expect("run smoke script");
    assert!(output.status.success());
    let outcome = canary::judge(&spec, &String::from_utf8_lossy(&output.stdout));
    let reason = outcome.failed().expect("an erroring binary fails");
    assert!(reason.contains("panicked"), "{reason}");
}

/// A host with nothing to smoke does not use up the canary: the next host is
/// smoked, and a failure there still stops the rollout.
#[test]
fn the_canary_is_the_first_host_that_can_be_smoked() {
    let plans = three_plans();
    let mut attempted = Vec::new();
    let mut ops = CanaryOps {
        inner: TestOps {
            execute: |plan: &HostUpdatePlan| {
                attempted.push(plan.class.clone());
                Ok(evidence("0.137.0"))
            },
            verify: verified_ok,
            rollback: rolled_back_ok,
            installed: Some("0.136.0".to_owned()),
            rollbacks: Vec::new(),
        },
        smoke: vec![
            canary::SmokeOutcome::Skipped {
                reason: "m1 serves no repository".to_owned(),
            },
            canary::SmokeOutcome::Failed {
                probes: Vec::new(),
                reason: "o/a: exit 1 verdict error".to_owned(),
            },
        ],
        smoked: Vec::new(),
    };
    let error = apply_plans(&plans, &[], "v0.137.0", true, &mut Vec::new(), &mut ops)
        .expect_err("the first smokeable host's failure stops the rollout");
    let smoked = ops.smoked.clone();
    let rollbacks = ops.inner.rollbacks.clone();
    drop(ops);
    assert_eq!(attempted, ["m1", "m3"]);
    assert_eq!(smoked, ["m1", "m3"]);
    assert_eq!(rollbacks, [("m3".to_owned(), Some("0.136.0".to_owned()))]);
    assert!(
        error.failure.message.contains("m3 (canary) failed"),
        "{}",
        error.failure.message
    );

    // Once a canary passes, later hosts are not smoked.
    let mut ops = CanaryOps {
        inner: TestOps {
            execute: |_: &HostUpdatePlan| Ok(evidence("0.137.0")),
            verify: verified_ok,
            rollback: rolled_back_ok,
            installed: Some("0.136.0".to_owned()),
            rollbacks: Vec::new(),
        },
        smoke: vec![canary::SmokeOutcome::Skipped {
            reason: "m1 serves no repository".to_owned(),
        }],
        smoked: Vec::new(),
    };
    apply_plans(&plans, &[], "v0.137.0", true, &mut Vec::new(), &mut ops).expect("rollout");
    assert_eq!(ops.smoked, ["m1", "m3"]);
}

#[test]
fn a_host_without_a_ledger_cannot_declare_alerts_cleared() {
    let dir = tempfile::tempdir().expect("tempdir");
    let err = fleet_state::read_existing_ledger(dir.path()).expect_err("no ledger");
    assert!(err.contains("no fleet rollout ledger"), "{err}");
    let path = fleet_state::ledger_path(dir.path());
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(
        &path,
        serde_json::to_string(&fleet_state::RolloutLedger::default()).expect("json"),
    )
    .expect("write ledger");
    assert!(fleet_state::read_existing_ledger(dir.path()).is_ok());
}

fn pin_config(extra: &str) -> toml::Table {
    format!(
        "[fleet_pin.m3]\ntag = \"v0.497.0\"\nreason = \"steward managed\"\nexpires = \"2026-12-20T00:00:00Z\"\n{extra}"
    )
    .parse()
    .expect("toml")
}

fn pin_host(version: Option<&str>) -> fleet_state::HostVersion {
    fleet_state::HostVersion {
        host_class: "m3".to_owned(),
        ssh: Some("m3".to_owned()),
        version: version.map(str::to_owned),
        error: version.is_none().then(|| "ssh unreachable".to_owned()),
        lagging: None,
        declares_host_classes: None,
    }
}

fn at(text: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(text)
        .expect("time")
        .with_timezone(&chrono::Utc)
}

#[test]
fn fleet_pins_require_tag_reason_and_expiry() {
    let pins = fleet_pin::parse_fleet_pins(&pin_config("")).expect("valid pin");
    assert_eq!(pins["m3"].tag, "v0.497.0");
    assert!(
        fleet_pin::parse_fleet_pins(&toml::Table::new())
            .expect("none")
            .is_empty()
    );
    for missing in ["reason", "expires", "tag"] {
        let mut table = pin_config("");
        table["fleet_pin"]["m3"]
            .as_table_mut()
            .expect("table")
            .remove(missing);
        assert!(fleet_pin::parse_fleet_pins(&table).is_err(), "{missing}");
    }
    let bad: toml::Table =
        "[fleet_pin.m3]\ntag = \"latest\"\nreason = \"x\"\nexpires = \"2026-12-20T00:00:00Z\"\n"
            .parse()
            .expect("toml");
    assert!(fleet_pin::parse_fleet_pins(&bad).is_err());
}

#[test]
fn fleet_pins_reject_unknown_host_classes() {
    let pins = fleet_pin::parse_fleet_pins(&pin_config("\n[fleet_pin.typo]\ntag = \"v0.497.0\"\nreason = \"mistyped\"\nexpires = \"2026-12-20T00:00:00Z\"\n"))
        .expect("valid pin fields");
    let error = fleet_pin::validate_fleet_pin_classes(&pins, &["m3".to_owned()])
        .expect_err("unknown class must fail closed");
    assert!(error.contains("fleet_pin.typo"), "{error}");
}

#[test]
fn a_live_pin_is_ok_only_while_the_host_runs_the_pinned_tag() {
    let pin = &fleet_pin::parse_fleet_pins(&pin_config("")).expect("pin")["m3"];
    let now = at("2026-12-14T00:00:00Z");
    let ok = fleet_pin::pinned_row(&pin_host(Some("0.497.0")), pin, None, now);
    assert!(ok.ok && ok.error.is_none());
    assert!(
        ok.detail
            .as_deref()
            .is_some_and(|d| d.contains("steward managed"))
    );
    let drift = fleet_pin::pinned_row(&pin_host(Some("0.494.0")), pin, None, now);
    assert!(!drift.ok);
    let unknown = fleet_pin::pinned_row(&pin_host(None), pin, None, now);
    assert!(!unknown.ok);
}

#[test]
fn an_expired_pin_fails_even_when_the_host_runs_the_pinned_tag() {
    let pin = &fleet_pin::parse_fleet_pins(&pin_config("")).expect("pin")["m3"];
    let expired = fleet_pin::pinned_row(
        &pin_host(Some("0.497.0")),
        pin,
        None,
        at("2026-12-21T00:00:00Z"),
    );
    assert!(!expired.ok);
    assert_eq!(expired.error.as_deref(), Some("pin expired"));
}

#[test]
fn fleet_update_skips_only_hosts_under_a_live_pin() {
    let pins = fleet_pin::parse_fleet_pins(&pin_config("")).expect("pin");
    let mk = |class: &str| host_update_plan(&named_host(class), "v0.137.0").expect("plan");
    let mut live = vec![mk("m3"), mk("m1")];
    let skipped = exclude_pinned(&mut live, &pins, at("2026-12-14T00:00:00Z"));
    assert_eq!(skipped, ["m3"]);
    assert_eq!(
        live.iter().map(|p| p.class.as_str()).collect::<Vec<_>>(),
        ["m1"]
    );
    // Negative control: once the pin expires the host rolls again.
    let mut expired = vec![mk("m3"), mk("m1")];
    assert!(exclude_pinned(&mut expired, &pins, at("2026-12-21T00:00:00Z")).is_empty());
    assert_eq!(expired.len(), 2);
}

#[test]
fn pinned_hosts_are_deferred_in_the_fleet_summary() {
    let plans = ["m1"]
        .iter()
        .map(|name| host_update_plan(&named_host(name), "v0.137.0").expect("plan"))
        .collect::<Vec<_>>();
    let mut output = Vec::new();
    let pinned = vec!["m3".to_owned()];
    apply_plans_with_pins(
        &plans,
        &[],
        &pinned,
        &[],
        "v0.137.0",
        true,
        &mut output,
        &mut TestOps {
            execute: |_: &HostUpdatePlan| Ok(evidence("0.137.0")),
            verify: verified_ok,
            rollback: rolled_back_ok,
            installed: Some("0.136.0".to_owned()),
            rollbacks: Vec::new(),
        },
    )
    .expect("unpinned host still rolls out");
    let summary = rollout_receipts(output).last().cloned().expect("summary");
    assert_eq!(summary["verdict"], "deferred");
    assert_eq!(summary["verified_hosts"], serde_json::json!(["m1"]));
    assert_eq!(summary["skipped_pinned_hosts"], serde_json::json!(["m3"]));
}

fn quarantined_host(
    class: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> fleet_state::QuarantinedHost {
    fleet_state::QuarantinedHost::new(
        class,
        &fleet_state::Quarantine {
            tag: "v0.136.0".to_owned(),
            reason: "rollback failed".to_owned(),
            since: now - chrono::Duration::hours(20 * 24 + 3),
        },
        now,
    )
}

#[test]
fn a_rollout_with_every_quarantine_guard_blocks_when_all_hosts_quarantined() {
    let now = chrono::Utc::now();
    let failure = refuse_fully_quarantined(&[], &[], &[quarantined_host("host-a", now)], &[])
        .expect("nothing applied or confirmed must fail");
    assert_eq!(failure.code, fleet_state::EXIT_FLEET_BLOCKED);
    assert!(failure.message.contains("host-a"), "{}", failure.message);
    assert!(failure.message.contains("20d 3h"), "{}", failure.message);
    assert!(
        failure
            .message
            .contains("shipyard runner fleet-update --clear-host host-a"),
        "{}",
        failure.message
    );
}

#[test]
fn a_rollout_that_skips_a_quarantined_host_is_attention_not_verified() {
    let plans = ["host-b"]
        .iter()
        .map(|name| host_update_plan(&named_host(name), "v0.137.0").expect("plan"))
        .collect::<Vec<_>>();
    let quarantined = vec![quarantined_host("host-a", chrono::Utc::now())];
    let mut output = Vec::new();
    apply_plans_with_pins(
        &plans,
        &[],
        &[],
        &quarantined,
        "v0.137.0",
        true,
        &mut output,
        &mut TestOps {
            execute: |_: &HostUpdatePlan| Ok(evidence("0.137.0")),
            verify: verified_ok,
            rollback: rolled_back_ok,
            installed: Some("0.136.0".to_owned()),
            rollbacks: Vec::new(),
        },
    )
    .expect("the unquarantined host still rolls out");
    let summary = rollout_receipts(output).last().cloned().expect("summary");
    assert_eq!(summary["verdict"], "attention");
    assert_eq!(summary["verified_hosts"], serde_json::json!(["host-b"]));
    let listed = &summary["quarantined_hosts"][0];
    assert_eq!(listed["host_class"], "host-a");
    assert_eq!(listed["tag"], "v0.136.0");
    assert!(listed["age_seconds"].as_i64().expect("age") > 20 * 86_400);
    assert_eq!(
        listed["clear_command"],
        "shipyard runner fleet-update --clear-host host-a"
    );
}

#[test]
fn a_rollout_with_no_quarantine_still_reports_verified() {
    let plans = ["host-b"]
        .iter()
        .map(|name| host_update_plan(&named_host(name), "v0.137.0").expect("plan"))
        .collect::<Vec<_>>();
    let mut output = Vec::new();
    apply_plans_with_pins(
        &plans,
        &[],
        &[],
        &[],
        "v0.137.0",
        true,
        &mut output,
        &mut TestOps {
            execute: |_: &HostUpdatePlan| Ok(evidence("0.137.0")),
            verify: verified_ok,
            rollback: rolled_back_ok,
            installed: Some("0.136.0".to_owned()),
            rollbacks: Vec::new(),
        },
    )
    .expect("rolls out");
    let summary = rollout_receipts(output).last().cloned().expect("summary");
    assert_eq!(summary["verdict"], "verified");
    assert_eq!(summary["quarantined_hosts"], serde_json::json!([]));
}

fn transient_probe(error: &str) -> canary::SmokeOutcome {
    canary::SmokeOutcome::Failed {
        probes: vec![canary::SmokeProbe {
            repo: "o/a".to_owned(),
            exit_code: Some(1),
            verdict: Some("error".to_owned()),
            reason: Some("observation_failed".to_owned()),
            error: Some(error.to_owned()),
        }],
        reason: format!("o/a: {error}"),
    }
}

#[test]
fn only_github_observation_errors_are_transient_smoke_failures() {
    for error in [
        "Get \"https://api.github.com/repos/o/a\": unexpected EOF",
        "context deadline exceeded: request timed out after 107s",
        "HTTP 502: Bad Gateway",
        "connection reset by peer",
    ] {
        assert!(
            transient_probe(error).is_transient_observation_failure(),
            "{error}"
        );
    }
    // Negative controls: a rejected query, a crash, a missing result and a
    // pass are never retried.
    assert!(
        !transient_probe("GraphQL: exceeds the maximum limit of 500,000")
            .is_transient_observation_failure()
    );
    assert!(!transient_probe("HTTP 401: Bad credentials").is_transient_observation_failure());
    let crashed = canary::judge(
        &smoke_spec_for(&["o/a"]),
        "SHIPYARD_CANARY_SMOKE=o/a|2|\nSHIPYARD_CANARY_SMOKE_STDERR=o/a|unexpected EOF\n",
    );
    assert!(!crashed.is_transient_observation_failure());
    assert!(
        !canary::SmokeOutcome::Failed {
            probes: Vec::new(),
            reason: "unexpected EOF".to_owned(),
        }
        .is_transient_observation_failure()
    );
    assert!(
        !canary::SmokeOutcome::Passed { probes: Vec::new() }.is_transient_observation_failure()
    );
}

/// [`CanaryOps`] that records the pauses a rollout takes.
struct PausingOps<E, V, R> {
    inner: CanaryOps<E, V, R>,
    pauses: Vec<std::time::Duration>,
}

impl<E, V, R> HostOps for PausingOps<E, V, R>
where
    E: FnMut(&HostUpdatePlan) -> Result<HostUpdateEvidence, evidence::PlanPhaseError>,
    V: FnMut(&HostUpdatePlan, u32) -> verify::HostVerification,
    R: FnMut(&HostUpdatePlan, Option<&str>) -> rollback::RollbackOutcome,
{
    fn installed_version(&mut self, plan: &HostUpdatePlan) -> Option<String> {
        self.inner.installed_version(plan)
    }
    fn execute(
        &mut self,
        plan: &HostUpdatePlan,
    ) -> Result<HostUpdateEvidence, evidence::PlanPhaseError> {
        self.inner.execute(plan)
    }
    fn verify(&mut self, plan: &HostUpdatePlan, daemon_pid: u32) -> verify::HostVerification {
        self.inner.verify(plan, daemon_pid)
    }
    fn canary_smoke(
        &mut self,
        plan: &HostUpdatePlan,
        evidence: &HostUpdateEvidence,
    ) -> canary::SmokeOutcome {
        self.inner.canary_smoke(plan, evidence)
    }
    fn pause(&mut self, duration: std::time::Duration) {
        self.pauses.push(duration);
    }
    fn rollback(
        &mut self,
        plan: &HostUpdatePlan,
        previous: Option<&str>,
    ) -> rollback::RollbackOutcome {
        self.inner.rollback(plan, previous)
    }
}

#[allow(clippy::type_complexity)]
fn pausing_ops(
    smoke: Vec<canary::SmokeOutcome>,
) -> PausingOps<
    impl FnMut(&HostUpdatePlan) -> Result<HostUpdateEvidence, evidence::PlanPhaseError>,
    fn(&HostUpdatePlan, u32) -> verify::HostVerification,
    fn(&HostUpdatePlan, Option<&str>) -> rollback::RollbackOutcome,
> {
    PausingOps {
        inner: CanaryOps {
            inner: TestOps {
                execute: |_: &HostUpdatePlan| Ok(evidence("0.137.0")),
                verify: verified_ok,
                rollback: rolled_back_ok,
                installed: Some("0.136.0".to_owned()),
                rollbacks: Vec::new(),
            },
            smoke,
            smoked: Vec::new(),
        },
        pauses: Vec::new(),
    }
}

#[test]
fn a_transient_canary_smoke_failure_is_retried_before_the_canary_is_rolled_back() {
    let plans = three_plans();
    let mut ops = pausing_ops(vec![
        transient_probe("unexpected EOF"),
        transient_probe("request timed out"),
        canary::SmokeOutcome::Passed { probes: Vec::new() },
    ]);
    apply_plans(&plans, &[], "v0.137.0", true, &mut Vec::new(), &mut ops)
        .expect("the smoke passes on the third run");
    assert_eq!(ops.inner.smoked.len(), 3);
    assert_eq!(ops.pauses, canary::SMOKE_RETRY_BACKOFF);
    assert!(ops.inner.inner.rollbacks.is_empty());
}

#[test]
fn a_persistent_transient_canary_failure_stops_after_the_bounded_retries() {
    let plans = three_plans();
    let mut ops = pausing_ops(vec![
        transient_probe("unexpected EOF"),
        transient_probe("unexpected EOF"),
        transient_probe("unexpected EOF"),
        transient_probe("unexpected EOF"),
    ]);
    apply_plans(&plans, &[], "v0.137.0", true, &mut Vec::new(), &mut ops)
        .expect_err("three transient failures still fail the rollout");
    assert_eq!(ops.inner.smoked.len(), 3, "bounded at three runs");
    assert_eq!(ops.inner.inner.rollbacks.len(), 1);
}

#[test]
fn a_real_canary_failure_is_not_retried() {
    let plans = three_plans();
    let mut ops = pausing_ops(vec![transient_probe("GraphQL: exceeds the maximum limit")]);
    apply_plans(&plans, &[], "v0.137.0", true, &mut Vec::new(), &mut ops)
        .expect_err("a real failure stops the rollout");
    assert_eq!(ops.inner.smoked.len(), 1);
    assert!(ops.pauses.is_empty());
}

#[test]
fn a_rollout_with_every_pin_guard_blocks_when_all_hosts_pinned() {
    let failure = refuse_fully_quarantined(&[], &[], &[], &["m3".to_owned()])
        .expect("nothing applied or confirmed must fail");
    assert_eq!(failure.code, fleet_state::EXIT_FLEET_BLOCKED);
    assert!(failure.message.contains("m3"), "{}", failure.message);
    assert!(failure.message.contains("pinned"), "{}", failure.message);
}

#[test]
fn a_rollout_with_every_quarantine_guard_stays_quiet_when_work_remains() {
    let now = chrono::Utc::now();
    let plans = [host_update_plan(&named_host("host-b"), "v0.137.0").expect("plan")];
    // Negative controls: the guard must stay quiet for each healthy shape.
    assert!(
        refuse_fully_quarantined(&plans, &[], &[quarantined_host("host-a", now)], &[]).is_none()
    );
    assert!(
        refuse_fully_quarantined(
            &[],
            &["host-b".to_owned()],
            &[quarantined_host("host-a", now)],
            &[]
        )
        .is_none()
    );
    assert!(refuse_fully_quarantined(&[], &[], &[], &[]).is_none());
    let mixed = refuse_fully_quarantined(
        &[],
        &[],
        &[quarantined_host("host-a", now)],
        &["host-c".to_owned()],
    )
    .expect("quarantine must remain fail-closed when pins are also present");
    assert_eq!(mixed.code, fleet_state::EXIT_FLEET_BLOCKED);
}
