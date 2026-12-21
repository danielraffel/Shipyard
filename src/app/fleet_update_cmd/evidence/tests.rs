#[cfg(unix)]
use std::process::Stdio;

use super::*;
use crate::capacity::HostClassConfig;

#[cfg(unix)]
#[test]
fn local_generation_evidence_rechecks_the_paired_stamper() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("verdict-session-stamp");
    assert!(
        take_generation_stamper(&mut std::collections::BTreeMap::new(), dir.path())
            .unwrap()
            .is_none()
    );
    crate::test_support::write_executable_script_with_mode(&path, "#!/bin/sh\nexit 0\n", 0o700);
    let digest = sha256_file(&path).unwrap();
    let manifest = std::collections::BTreeMap::from([
        ("stamper_sha256".to_owned(), digest.clone()),
        ("stamper_mode".to_owned(), "700".to_owned()),
    ]);
    let mut values = manifest.clone();
    let evidence = take_generation_stamper(&mut values, dir.path())
        .unwrap()
        .unwrap();
    assert_eq!(evidence.sha256, digest);
    assert!(values.is_empty());
    crate::test_support::write_executable_script_with_mode(&path, "#!/bin/sh\nexit 1\n", 0o700);
    assert!(take_generation_stamper(&mut manifest.clone(), dir.path()).is_err());
    assert!(
        take_generation_stamper(
            &mut std::collections::BTreeMap::from([("stamper_mode".to_owned(), "700".to_owned()),]),
            dir.path()
        )
        .is_err()
    );
}

#[test]
fn local_refresh_pid_accepts_current_and_legacy_typed_receipts_only() {
    assert_eq!(
        local_refresh_daemon_pid(&serde_json::json!({
            "command": "daemon:refresh",
            "new_pid": 42
        })),
        Some(42)
    );
    assert_eq!(
        local_refresh_daemon_pid(
            &serde_json::json!({"event": "daemon_refreshed", "daemon_pid": 41})
        ),
        Some(41)
    );
    assert_eq!(
        local_refresh_daemon_pid(&serde_json::json!({"command": "other", "new_pid": 42})),
        None
    );
}

#[test]
fn local_refresh_pid_survives_preceding_update_event_stream() {
    let stream = br#"{"command":"update","event":"apply"}
{"command":"update","event":"applied"}
{"schema_version":1,"command":"daemon:refresh","new_pid":4242}
"#;
    assert_eq!(local_refresh_daemon_pid_from_output(stream), Some(4242));
    assert_eq!(
        local_refresh_daemon_pid_from_output(
            br#"{"command":"update","event":"apply"}
{"command":"update","event":"applied"}
"#,
        ),
        None
    );
}

#[test]
fn local_auth_launch_probe_requires_the_exact_typed_credential_contract() {
    let plan = super::super::host_update_plan(&host(Some("m5-lan")), "v0.137.0").expect("plan");
    let valid = serde_json::json!({
        "schema_version": 1,
        "command": "auth.helper-argv",
        "wrapper": plan.auth_wrapper,
        "repo": "danielraffel/Shipyard",
        "credential_argv": [
            "--app-id",
            "123456",
            "--private-key",
            "/Users/ci/.config/shipyard/github-app.pem",
        ],
    });
    validate_auth_launch_probe(&plan, valid.to_string().as_bytes()).expect("valid probe");

    let mut invalid = Vec::new();
    let mut value = valid.clone();
    value["schema_version"] = serde_json::json!(2);
    invalid.push(value);
    let mut value = valid.clone();
    value["extra"] = serde_json::json!(true);
    invalid.push(value);
    for argv in [
        serde_json::json!(["--wrong", "123", "--private-key", "/safe/key.pem"]),
        serde_json::json!(["--app-id", "0", "--private-key", "/safe/key.pem"]),
        serde_json::json!([
            "--app-id",
            "123456789012345678901",
            "--private-key",
            "/safe/key.pem"
        ]),
        serde_json::json!(["--app-id", "123", "--private-key", "relative/key.pem"]),
        serde_json::json!(["--app-id", "123", "--private-key", "/safe/../key.pem"]),
    ] {
        let mut value = valid.clone();
        value["credential_argv"] = argv;
        invalid.push(value);
    }
    for value in invalid {
        assert!(
            validate_auth_launch_probe(&plan, value.to_string().as_bytes()).is_err(),
            "accepted invalid auth probe {value}"
        );
    }
}

#[test]
fn local_generation_context_binds_mode_and_global_directory() {
    let plan = super::super::host_update_plan(&host(Some("m5-lan")), "v0.137.0").expect("plan");
    let temp = tempfile::tempdir().expect("temp dir");
    let path = temp.path().join("ghapp.shipyard-context.json");
    let generation_id = "7".repeat(64);
    let authority_identity = "8".repeat(64);
    let valid = serde_json::json!({
        "schema_version": 2,
        "mode": plan.runtime_mode.as_str(),
        "global_dir": plan.global_dir,
        "generation_id": generation_id,
        "authority_identity": authority_identity,
    });
    let member = GenerationMemberEvidence {
        path: path.clone(),
        sha256: "d".repeat(64),
        mode: 0o600,
    };
    std::fs::write(&path, valid.to_string()).expect("context");
    validate_generation_context(&member, &generation_id, &authority_identity, &plan)
        .expect("valid context");

    for (field, replacement) in [
        ("mode", serde_json::json!("direct")),
        ("global_dir", serde_json::json!("/different/governed/root")),
    ] {
        let mut invalid = valid.clone();
        invalid[field] = replacement;
        std::fs::write(&path, invalid.to_string()).expect("invalid context");
        assert!(
            validate_generation_context(&member, &generation_id, &authority_identity, &plan)
                .is_err(),
            "accepted context with wrong {field}"
        );
    }
}

fn verified_source_identity() -> String {
    "8".repeat(64)
}

fn host(ssh: Option<&str>) -> HostClassConfig {
    HostClassConfig {
        class: "m5".to_owned(),
        ssh: ssh.map(str::to_owned),
        cap: 2,
        tart_bin: "/opt/homebrew/bin/tart".to_owned(),
        tartci_bin: "/Users/ci/.local/bin/tartci".to_owned(),
        shipyard_bin: Some("/Users/ci/.local/bin/shipyard".to_owned()),
        shipyard_mode: Some("shipyard".to_owned()),
        shipyard_global_dir: Some("/Users/ci/Library/Application Support/shipyard".to_owned()),
        shipyard_state_dir: Some("/Users/ci/Library/Application Support/shipyard".to_owned()),
        github_cli: Some("/Users/ci/.local/bin/ghapp".to_owned()),
        github_token_helper: Some(
            "/Users/ci/.config/shipyard/bin/shipyard-github-app-token".to_owned(),
        ),
        tart_home: Some("/Users/ci/VMs".to_owned()),
        labels: Vec::new(),
    }
}

fn pair(version: &str, verified: bool) -> BinaryPairEvidence {
    let source_identity = verified.then(verified_source_identity);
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
    HostUpdateEvidence {
        release_authority_identity: verified_source_identity(),
        release_asset_sha256: "6".repeat(64),
        executable_sha256: "a".repeat(64),
        cli_version: format!("shipyard {version}"),
        before_pair: pair(version, false),
        after_pair: pair(version, true),
        auth_support_before: auth_support(false),
        auth_support_after: auth_support(true),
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
        source_identity: verified.then(verified_source_identity),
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
            authority_identity: verified_source_identity(),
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
fn remote_evidence_is_typed_and_proves_repo_preservation() {
    let plan = super::super::host_update_plan(&host(Some("m5-lan")), "v0.137.0").expect("plan");
    let before = serde_json::json!({
        "command": "daemon:status",
        "running": true,
        "configured_repos": ["owner/b", "owner/a"],
        "shipyard_version": "0.126.2"
    });
    let refresh = serde_json::json!({
        "command": "daemon:refresh",
        "new_pid": 4242,
        "repos": ["owner/a", "owner/b"]
    });
    let after = serde_json::json!({
        "command": "daemon:status",
        "running": true,
        "configured_repos": ["owner/a", "owner/b"],
        "shipyard_version": "0.137.0"
    });
    let stdout = format!(
        "{REMOTE_BEFORE_PRIMARY_SHA256_PREFIX}{}\n{REMOTE_BEFORE_PRIMARY_VERSION_PREFIX}shipyard 0.126.2\n{REMOTE_BEFORE_COMPANION_SHA256_PREFIX}absent\n{REMOTE_BEFORE_COMPANION_VERSION_PREFIX}absent\n{REMOTE_AFTER_PRIMARY_SHA256_PREFIX}{}\n{REMOTE_AFTER_PRIMARY_VERSION_PREFIX}shipyard 0.137.0\n{REMOTE_AFTER_COMPANION_SHA256_PREFIX}{}\n{REMOTE_AFTER_COMPANION_VERSION_PREFIX}shipyard-workstream-provider 0.137.0\n{}{}\n{}755\n{}direct\n{}{}\n{}755\n{}direct\n{}{}\n{}700\n{}{generation_root}/shipyard-github-app-token\n{}{}\n{}700\n{}{generation_root}/ghapp\n{REMOTE_GENERATION_SELECTOR_PREFIX}{generation_root}/ghapp\n{REMOTE_GENERATION_SELECTOR_RECHECK_PREFIX}{generation_root}/ghapp\n{REMOTE_GENERATION_ID_PREFIX}{generation_id}\n{REMOTE_GENERATION_CONTRACT_PREFIX}auth-selector-v1\n{REMOTE_GENERATION_AUTHORITY_PREFIX}{authority_identity}\n{REMOTE_GENERATION_MANIFEST_SHA_PREFIX}{manifest_sha}\n{REMOTE_GENERATION_HELPER_SHA_PREFIX}{helper_sha}\n{REMOTE_GENERATION_WRAPPER_SHA_PREFIX}{wrapper_sha}\n{REMOTE_GENERATION_CLOSE_GUARD_SHA_PREFIX}{close_guard_sha}\n{REMOTE_GENERATION_BINARY_SHA_PREFIX}{binary_sha}\n{REMOTE_GENERATION_COMPANION_SHA_PREFIX}{companion_sha}\n{REMOTE_GENERATION_CONTEXT_SHA_PREFIX}{context_sha}\n{REMOTE_DAEMON_PID_PREFIX}4242\n{REMOTE_DAEMON_EXECUTABLE_PREFIX}{generation_root}/shipyard\n{REMOTE_DAEMON_EXECUTABLE_SHA_PREFIX}{binary_sha}\n{REMOTE_DAEMON_LAUNCH_PREFIX}{daemon_launch}\n{REMOTE_DAEMON_AUTH_PROBE_SHA_PREFIX}{auth_probe_sha}\n{REMOTE_BEFORE_STATUS_PREFIX}{before}\n{REMOTE_REFRESH_PREFIX}{refresh}\n{REMOTE_AFTER_STATUS_PREFIX}{after}\n{REMOTE_AUTHORITY_ID_PREFIX}{}\n{REMOTE_RELEASE_ASSET_SHA256_PREFIX}{}\n",
        "a".repeat(64),
        "b".repeat(64),
        "c".repeat(64),
        auth_support::BEFORE_HELPER_SHA_PREFIX,
        "f".repeat(64),
        auth_support::BEFORE_HELPER_MODE_PREFIX,
        auth_support::BEFORE_HELPER_TARGET_PREFIX,
        auth_support::BEFORE_WRAPPER_SHA_PREFIX,
        "a".repeat(64),
        auth_support::BEFORE_WRAPPER_MODE_PREFIX,
        auth_support::BEFORE_WRAPPER_TARGET_PREFIX,
        auth_support::AFTER_HELPER_SHA_PREFIX,
        "c".repeat(64),
        auth_support::AFTER_HELPER_MODE_PREFIX,
        auth_support::AFTER_HELPER_TARGET_PREFIX,
        auth_support::AFTER_WRAPPER_SHA_PREFIX,
        "e".repeat(64),
        auth_support::AFTER_WRAPPER_MODE_PREFIX,
        auth_support::AFTER_WRAPPER_TARGET_PREFIX,
        "8".repeat(64),
        "6".repeat(64),
        generation_root = format!(
            "/Users/ci/.local/share/shipyard/auth-generations/{}",
            "7".repeat(64)
        ),
        generation_id = "7".repeat(64),
        authority_identity = "8".repeat(64),
        manifest_sha = "9".repeat(64),
        helper_sha = "c".repeat(64),
        wrapper_sha = "e".repeat(64),
        close_guard_sha = "0".repeat(64),
        binary_sha = "b".repeat(64),
        companion_sha = "c".repeat(64),
        context_sha = "d".repeat(64),
        daemon_launch = "/Users/ci/.local/bin/shipyard --mode shipyard --global-dir /Users/ci/Library/Application Support/shipyard --state-dir /Users/ci/Library/Application Support/shipyard daemon run --repo owner/a --repo owner/b",
        auth_probe_sha = "5".repeat(64),
    );
    let stdout = stdout.replace(
        &format!(
            "{REMOTE_GENERATION_WRAPPER_SHA_PREFIX}{}\n",
            "e".repeat(64)
        ),
        &format!(
            "{REMOTE_GENERATION_WRAPPER_SHA_PREFIX}{}\n{REMOTE_GENERATION_PUBLIC_TRAMPOLINE_SHA_PREFIX}{}\n",
            "e".repeat(64),
            "f".repeat(64)
        ),
    );
    let stdout = stdout.replace(
        "SHIPYARD_FLEET_GENERATION_CONTRACT=auth-selector-v1",
        "SHIPYARD_FLEET_GENERATION_CONTRACT=auth-selector-v2",
    );
    assert!(
        parse_remote_evidence(&plan, stdout.as_bytes()).is_err(),
        "missing stamper marker"
    );
    let stdout = format!(
        "{stdout}{REMOTE_GENERATION_STAMPER_SHA_PREFIX}{}\n",
        "1".repeat(64)
    );
    let evidence = parse_remote_evidence(&plan, stdout.as_bytes()).expect("evidence");
    assert_eq!(evidence.daemon_pid, 4242);
    assert_eq!(evidence.configured_repos_preserved, Some(true));
    assert_eq!(
        evidence
            .auth_support_after
            .generation
            .as_ref()
            .unwrap()
            .stamper
            .as_ref()
            .unwrap()
            .sha256,
        "1".repeat(64)
    );
    validate_evidence(&plan, &evidence).expect("valid evidence");
}

#[test]
fn evidence_rejects_version_repo_and_digest_drift() {
    let plan = super::super::host_update_plan(&host(Some("m5-lan")), "v0.137.0").expect("plan");
    let mut observed = evidence("0.137.0");
    validate_evidence(&plan, &observed).expect("coherent evidence control");
    observed
        .auth_support_after
        .generation
        .as_mut()
        .expect("generation")
        .close_guard
        .sha256 = "f".repeat(64);
    assert!(validate_evidence(&plan, &observed).is_err());
    observed = evidence("0.137.0");
    observed
        .auth_support_after
        .generation
        .as_mut()
        .expect("generation")
        .public_trampoline
        .mode = 0o755;
    assert!(validate_evidence(&plan, &observed).is_err());
    observed = evidence("0.137.0");
    observed.daemon_version = "0.126.2".to_owned();
    assert!(validate_evidence(&plan, &observed).is_err());
    observed.daemon_version = "0.137.0".to_owned();
    observed.configured_repos_preserved = Some(false);
    assert!(validate_evidence(&plan, &observed).is_err());
    observed.configured_repos_preserved = Some(true);
    observed.executable_sha256 = "d".repeat(64);
    assert!(validate_evidence(&plan, &observed).is_err());
    observed.executable_sha256 = "a".repeat(64);
    observed.release_authority_identity = "9".repeat(64);
    assert!(validate_evidence(&plan, &observed).is_err());
    observed.release_authority_identity = "8".repeat(64);
    observed.release_asset_sha256 = "5".repeat(64);
    assert!(validate_evidence(&plan, &observed).is_err());
    assert!(!valid_sha256(&"A".repeat(64)));
    assert!(!valid_sha256("short"));
}

#[test]
fn daemon_runtime_receipt_refuses_pid_binary_launch_and_auth_generation_drift() {
    let plan = super::super::host_update_plan(&host(Some("m5-lan")), "v0.137.0").expect("plan");
    let control = evidence("0.137.0");
    validate_evidence(&plan, &control).expect("coherent daemon runtime control");

    let mut pid = control.clone();
    pid.daemon_runtime.pid += 1;
    assert!(validate_evidence(&plan, &pid).is_err());

    let mut binary = control.clone();
    binary.daemon_runtime.loaded_executable_sha256 = "f".repeat(64);
    assert!(validate_evidence(&plan, &binary).is_err());

    let mut launch = control.clone();
    launch.daemon_runtime.loaded_launch_sha256 = "f".repeat(64);
    let error = validate_evidence(&plan, &launch).expect_err("launch drift");
    assert!(
        error.contains("launch identity: rendered argv sha256"),
        "launch drift must name the launch binding: {error}"
    );

    let mut auth = control;
    auth.daemon_runtime.machine_auth_generation_id = "f".repeat(64);
    assert!(validate_evidence(&plan, &auth).is_err());
}

#[test]
fn auth_support_evidence_rejects_tamper_and_mixed_release_source() {
    let plan = super::super::host_update_plan(&host(Some("m5-lan")), "v0.137.0").expect("plan");
    let mut observed = evidence("0.137.0");
    observed.auth_support_after.helper.sha256 = Some("f".repeat(64));
    assert!(validate_evidence(&plan, &observed).is_err());

    observed.auth_support_after = auth_support(true);
    observed.auth_support_after.wrapper.source_blob_oid = Some("b".repeat(40));
    assert!(validate_evidence(&plan, &observed).is_err());

    observed.auth_support_after = auth_support(true);
    observed.auth_support_after.wrapper.mode = Some(0o755);
    assert!(validate_evidence(&plan, &observed).is_err());

    observed.auth_support_after = auth_support(true);
    observed.auth_support_after.helper.generation_target = None;
    assert!(validate_evidence(&plan, &observed).is_err());

    observed.auth_support_after = auth_support(true);
    observed.auth_support_after.wrapper.generation_target = Some(
        PathBuf::from("/Users/ci/.local/share/shipyard/auth-generations")
            .join("6".repeat(64))
            .join("ghapp"),
    );
    assert!(validate_evidence(&plan, &observed).is_err());
}

#[test]
fn composed_generation_rejects_selector_toctou_and_mixed_members() {
    let plan = super::super::host_update_plan(&host(Some("m5-lan")), "v0.137.0").expect("plan");
    let mut observed = evidence("0.137.0");
    let generation = observed
        .auth_support_after
        .generation
        .as_mut()
        .expect("generation");
    generation.selector_recheck_target = generation
        .selector_target
        .parent()
        .expect("generation dir")
        .parent()
        .expect("generation root")
        .join("6".repeat(64))
        .join("ghapp");
    assert!(validate_evidence(&plan, &observed).is_err());

    observed.auth_support_after = auth_support(true);
    observed
        .auth_support_after
        .generation
        .as_mut()
        .expect("generation")
        .binary
        .sha256 = "f".repeat(64);
    assert!(validate_evidence(&plan, &observed).is_err());

    observed.auth_support_after = auth_support(true);
    observed
        .auth_support_after
        .generation
        .as_mut()
        .expect("generation")
        .authority_identity = "6".repeat(64);
    assert!(validate_evidence(&plan, &observed).is_err());

    observed.auth_support_after = auth_support(true);
    observed
        .auth_support_after
        .generation
        .as_mut()
        .expect("generation")
        .companion
        .as_mut()
        .expect("companion")
        .sha256 = "f".repeat(64);
    assert!(validate_evidence(&plan, &observed).is_err());
}

#[test]
fn generation_target_shape_requires_canonical_absolute_exact_member() {
    let plan = super::super::host_update_plan(&host(Some("m5-lan")), "v0.137.0").expect("plan");
    let root = PathBuf::from("/Users/ci/.local/share/shipyard/auth-generations");
    let generation = "7".repeat(64);
    let expected = root.join(&generation).join("ghapp");
    assert_eq!(
        validate_generation_target_shape(&plan.auth_wrapper, &expected, &plan).expect("target"),
        root.join(&generation)
    );

    for invalid in [
        PathBuf::from("relative/auth-generations")
            .join(&generation)
            .join("ghapp"),
        root.join("7".repeat(63)).join("ghapp"),
        root.join("A".repeat(64)).join("ghapp"),
        root.join(&generation).join("wrong-name"),
        root.join(&generation).join("extra").join("ghapp"),
        root.join(&generation)
            .join("..")
            .join(&generation)
            .join("ghapp"),
        PathBuf::from("/tmp").join(&generation).join("ghapp"),
    ] {
        assert!(
            validate_generation_target_shape(&plan.auth_wrapper, &invalid, &plan).is_err(),
            "accepted malformed target {}",
            invalid.display()
        );
    }
}

#[cfg(unix)]
#[test]
fn local_generation_target_requires_private_owned_regular_member() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = tempfile::tempdir().expect("temp dir");
    let home = temp.path().join("home");
    let bin = home.join(".local/bin");
    let helper_dir = home.join(".config/shipyard/bin");
    std::fs::create_dir_all(&bin).expect("bin");
    std::fs::create_dir_all(&helper_dir).expect("helper dir");
    let mut class = host(None);
    class.shipyard_bin = Some(bin.join("shipyard").display().to_string());
    class.github_cli = Some(bin.join("ghapp").display().to_string());
    class.github_token_helper = Some(
        helper_dir
            .join("shipyard-github-app-token")
            .display()
            .to_string(),
    );
    let plan = super::super::host_update_plan(&class, "v0.137.0").expect("plan");
    let generation_dir = home
        .join(".local/share/shipyard/auth-generations")
        .join("7".repeat(64));
    std::fs::create_dir_all(&generation_dir).expect("generation dir");
    for private_dir in [
        home.join(".local/share/shipyard"),
        home.join(".local/share/shipyard/auth-generations"),
    ] {
        std::fs::set_permissions(&private_dir, std::fs::Permissions::from_mode(0o700))
            .expect("private generation root");
    }
    std::fs::set_permissions(&generation_dir, std::fs::Permissions::from_mode(0o700))
        .expect("private generation dir");
    let target = generation_dir.join("ghapp");
    crate::test_support::write_executable_script_with_mode(&target, "#!/bin/sh\n", 0o700);
    symlink(&target, &plan.auth_wrapper).expect("canonical link");

    let observed = collect_local_support_file(&plan.auth_wrapper, Some("d"), true, &plan)
        .expect("valid generation target");
    assert_eq!(
        observed.generation_target.as_deref(),
        Some(target.as_path())
    );

    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))
        .expect("unsafe target mode");
    assert!(
        collect_local_support_file(&plan.auth_wrapper, Some("d"), true, &plan).is_err(),
        "accepted unsafe target mode"
    );

    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700))
        .expect("restore target mode");
    std::fs::set_permissions(&generation_dir, std::fs::Permissions::from_mode(0o755))
        .expect("unsafe generation mode");
    assert!(
        collect_local_support_file(&plan.auth_wrapper, Some("d"), true, &plan).is_err(),
        "accepted unsafe generation mode"
    );

    std::fs::set_permissions(&generation_dir, std::fs::Permissions::from_mode(0o700))
        .expect("restore generation mode");
    let share_root = home.join(".local/share");
    std::fs::set_permissions(&share_root, std::fs::Permissions::from_mode(0o777))
        .expect("unsafe share ancestor mode");
    assert!(
        collect_local_support_file(&plan.auth_wrapper, Some("d"), true, &plan).is_err(),
        "accepted a group/world-writable generation ancestor"
    );
    std::fs::set_permissions(&share_root, std::fs::Permissions::from_mode(0o755))
        .expect("restore share ancestor mode");
    std::fs::remove_file(&target).expect("remove regular target");
    let indirect_target = generation_dir.join("indirect-ghapp");
    crate::test_support::write_executable_script_with_mode(&indirect_target, "#!/bin/sh\n", 0o700);
    symlink(&indirect_target, &target).expect("nested target link");
    assert!(
        collect_local_support_file(&plan.auth_wrapper, Some("d"), true, &plan).is_err(),
        "accepted a generation member that was itself a symlink"
    );
}

#[test]
fn evidence_never_accepts_mixed_pair_or_legacy_companion() {
    let paired_plan =
        super::super::host_update_plan(&host(Some("m5-lan")), "v0.137.0").expect("paired plan");
    let mut mixed = evidence("0.137.0");
    mixed
        .after_pair
        .companion
        .as_mut()
        .expect("companion")
        .semantic_version = "0.126.4".to_owned();
    assert!(validate_evidence(&paired_plan, &mixed).is_err());

    let mut wrong_source = evidence("0.137.0");
    wrong_source.after_pair.primary.source_identity = Some("9".repeat(64));
    assert!(validate_evidence(&paired_plan, &wrong_source).is_err());

    let mut legacy_mixed = evidence("0.126.2");
    legacy_mixed.after_pair.companion = Some(BinaryEvidence {
        path: paired_plan.companion_binary.clone(),
        semantic_version: "0.126.2".to_owned(),
        sha256: "d".repeat(64),
        source_identity: Some(verified_source_identity()),
        source_identity_basis: SourceIdentityBasis::VerifiedReleaseAuthority,
    });
    assert!(
        validate_binary_pair(&paired_plan, &legacy_mixed.after_pair, Some("v0.126.2")).is_err()
    );
}

#[test]
fn evidence_never_infers_preinstall_provenance_or_omits_postinstall_binding() {
    let plan = super::super::host_update_plan(&host(Some("m5-lan")), "v0.137.0").expect("plan");

    let mut fabricated_before = evidence("0.137.0");
    fabricated_before.before_pair.primary.source_identity = Some(verified_source_identity());
    fabricated_before.before_pair.primary.source_identity_basis =
        SourceIdentityBasis::VerifiedReleaseAuthority;
    fabricated_before
        .before_pair
        .companion
        .as_mut()
        .expect("companion")
        .source_identity = Some(verified_source_identity());
    fabricated_before
        .before_pair
        .companion
        .as_mut()
        .expect("companion")
        .source_identity_basis = SourceIdentityBasis::VerifiedReleaseAuthority;
    assert!(validate_evidence(&plan, &fabricated_before).is_err());

    let mut unbound_after = evidence("0.137.0");
    unbound_after.after_pair.primary.source_identity = None;
    unbound_after.after_pair.primary.source_identity_basis =
        SourceIdentityBasis::UnverifiedPreinstall;
    unbound_after
        .after_pair
        .companion
        .as_mut()
        .expect("companion")
        .source_identity = None;
    unbound_after
        .after_pair
        .companion
        .as_mut()
        .expect("companion")
        .source_identity_basis = SourceIdentityBasis::UnverifiedPreinstall;
    assert!(validate_evidence(&plan, &unbound_after).is_err());
}

#[test]
fn fresh_daemon_reports_preservation_as_not_applicable() {
    let before = serde_json::json!({"command": "daemon:status", "running": false});
    let after = serde_json::json!({
        "command": "daemon:status",
        "running": true,
        "configured_repos": [],
        "shipyard_version": "0.137.0"
    });
    let pair = evidence("0.137.0").after_pair;
    let observed = evidence_from_values(
        pair.clone(),
        pair,
        auth_support(false),
        auth_support(true),
        9,
        daemon_runtime(),
        &before,
        &after,
        verified_source_identity(),
        "6".repeat(64),
    )
    .expect("fresh evidence");
    assert_eq!(observed.configured_repos_before, None);
    assert_eq!(observed.configured_repos_preserved, None);
}

#[test]
fn remote_evidence_rejects_duplicate_or_incomplete_markers() {
    let plan = super::super::host_update_plan(&host(Some("m5-lan")), "v0.137.0").expect("plan");
    let duplicate = format!(
        "{REMOTE_BEFORE_PRIMARY_SHA256_PREFIX}{}\n{REMOTE_BEFORE_PRIMARY_SHA256_PREFIX}{}\n",
        "a".repeat(64),
        "b".repeat(64)
    );
    assert!(parse_remote_evidence(&plan, duplicate.as_bytes()).is_err());
    assert!(parse_remote_evidence(&plan, b"").is_err());
}

#[cfg(unix)]
#[test]
fn local_evidence_probes_share_the_host_attempt_deadline() {
    let temp = tempfile::tempdir().expect("temp dir");
    let binary = temp.path().join("shipyard");
    crate::test_support::write_executable_script(
        &binary,
        "#!/bin/sh\ncase \"$*\" in *\"daemon status\"*) printf '%s\\n' '{\"command\":\"daemon:status\",\"running\":false}' ;; *\"--version\"*) sleep 60 ;; *) printf '%s\\n' '{\"command\":\"daemon:refresh\",\"new_pid\":42}' ;; esac\n",
    );
    let mut class = host(None);
    class.shipyard_bin = Some(binary.display().to_string());
    class.github_cli = Some(temp.path().join("ghapp").display().to_string());
    let plan = super::super::host_update_plan(&class, "v0.137.0").expect("plan");
    let started = Instant::now();
    assert!(matches!(
        execute_plan_with_timeout(&plan, Duration::from_millis(100)),
        Err(PlanExecutionError::TimedOut(_))
    ));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "evidence probe received a fresh timeout after the host deadline"
    );
}

/// Each phase's failure is classified by the phase, which decides whether the
/// host may have changed: a failure after the command exited 0 is post-commit,
/// never before-mutation.
#[test]
fn host_attempt_failures_are_classified_by_phase() {
    let fail = |message: &str| PlanExecutionError::Failed(message.to_owned());
    let mut ran = Vec::new();
    let before = run_phases(
        || Err::<(), _>(fail("status probe")),
        || -> Result<Vec<u8>, PlanExecutionError> { panic!("command must not run") },
        |(), _| -> Result<(), PlanExecutionError> { panic!("collect must not run") },
    );
    assert!(matches!(before, Err(PlanPhaseError::BeforeMutation(_))));

    let command = run_phases(
        || Ok(()),
        || Err(PlanExecutionError::TimedOut("deadline".to_owned())),
        |(), _| -> Result<(), PlanExecutionError> { panic!("collect must not run") },
    );
    assert!(matches!(
        command,
        Err(PlanPhaseError::Command(PlanExecutionError::TimedOut(_)))
    ));

    let after = run_phases(
        || Ok(()),
        || {
            ran.push("command");
            Ok(b"SHIPYARD_FLEET_AFTER_STATUS=".to_vec())
        },
        |(), stdout| -> Result<(), PlanExecutionError> {
            assert!(!stdout.is_empty(), "collect sees the command output");
            Err(fail("remote evidence missing markers"))
        },
    );
    assert_eq!(
        ran,
        ["command"],
        "control: the command ran before collection failed"
    );
    assert!(matches!(after, Err(PlanPhaseError::AfterCommit(_))));

    let ok = run_phases(|| Ok(1), || Ok(Vec::new()), |before, _| Ok(before + 1));
    assert_eq!(ok.expect("all phases pass"), 2);
}

#[cfg(unix)]
#[test]
fn remote_supervisor_kills_term_ignoring_descendants_after_leader_exits() {
    let temp = tempfile::tempdir().expect("temp dir");
    let pid_file = temp.path().join("descendant.pid");
    let worker = format!(
        "(trap '' TERM; echo $$ > {}; i=0; while [ \"$i\" -lt 60 ]; do sleep 1; i=$((i+1)); done) & wait $!",
        crate::executor::ssh::shlex_quote(&pid_file.display().to_string())
    );
    let status = Command::new("/usr/bin/perl")
        .args([
            "-e",
            super::super::REMOTE_SUPERVISOR,
            "1",
            "/bin/bash",
            "-c",
            &worker,
        ])
        .status()
        .expect("remote supervisor fixture");
    assert_eq!(status.code(), Some(124));

    let pid = std::fs::read_to_string(pid_file)
        .expect("descendant pid")
        .trim()
        .to_owned();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline
        && Command::new("/bin/kill")
            .args(["-0", &pid])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !Command::new("/bin/kill")
            .args(["-0", &pid])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success()),
        "TERM-ignoring descendant survived the remote timeout boundary"
    );
}

#[cfg(unix)]
#[test]
fn only_the_exact_busy_status_and_marker_classify_as_a_deferral() {
    use std::os::unix::process::ExitStatusExt;
    let output = |code: i32, stderr: &str| Output {
        status: std::process::ExitStatus::from_raw(code << 8),
        stdout: Vec::new(),
        stderr: stderr.as_bytes().to_vec(),
    };
    let marker = format!("noise\n{}\n", auth_support::HOST_BUSY_MARKER);
    assert!(matches!(
        classify_update_failure(&output(auth_support::HOST_BUSY_EXIT_CODE, &marker)),
        PlanExecutionError::HostBusy(_)
    ));
    // A bare 75 (some other tool's status) or a marker on another status is
    // an ordinary failure: only both together prove the guard refused first.
    assert!(matches!(
        classify_update_failure(&output(auth_support::HOST_BUSY_EXIT_CODE, "boom\n")),
        PlanExecutionError::Failed(_)
    ));
    assert!(matches!(
        classify_update_failure(&output(1, &marker)),
        PlanExecutionError::Failed(_)
    ));
}

#[cfg(unix)]
#[test]
fn an_activation_refusal_names_the_identity_in_the_receipt() {
    use std::os::unix::process::ExitStatusExt;
    let output = |code: i32, stderr: &str| Output {
        status: std::process::ExitStatus::from_raw(code << 8),
        stdout: Vec::new(),
        stderr: stderr.as_bytes().to_vec(),
    };
    let marker = format!(
        "{}\nshipyard fleet: ...\n",
        auth_support::ACTIVATION_REFUSED_MARKER
    );
    let PlanExecutionError::Failed(detail) =
        classify_update_failure(&output(auth_support::ACTIVATION_REFUSED_EXIT_CODE, &marker))
    else {
        panic!("a refusal is a failure, never a deferral");
    };
    assert!(detail.starts_with("refused to activate: "), "{detail}");
    assert!(detail.contains("team 95CX6P84C4"), "{detail}");
    assert!(
        detail.contains("the active generation is unchanged"),
        "{detail}"
    );
    // Neither part alone is a refusal.
    let PlanExecutionError::Failed(detail) = classify_update_failure(&output(
        auth_support::ACTIVATION_REFUSED_EXIT_CODE,
        "boom\n",
    )) else {
        panic!("failure");
    };
    assert_eq!(detail, "update command exited 78 (stderr tail: boom)");
}

#[cfg(unix)]
#[test]
fn failed_host_command_reports_redacted_output_tails_in_the_receipt() {
    let mut plan = super::super::host_update_plan(&host(None), "v0.525.0").expect("plan");
    plan.command = r"
printf 'old stdout %5000s\n' ''
printf 'old stderr %5000s\n' '' >&2
printf 'staging reported ghs_test.payload\n'
printf 'Authorization: Bearer test-credential\nwrapper refused the temp directory\n' >&2
exit 1
"
    .to_owned();
    let Err(PlanExecutionError::Failed(error)) =
        run_update_command(&plan, Instant::now() + Duration::from_secs(5))
    else {
        panic!("the host command should fail");
    };
    let mut receipt = Vec::new();
    super::super::command::render_host_result(
        &mut receipt,
        true,
        &plan.target,
        &plan,
        false,
        None,
        Some(&error),
    )
    .expect("host result");
    let receipt: serde_json::Value = serde_json::from_slice(&receipt).expect("JSON receipt");
    assert_eq!(receipt["event"], "host_result");
    assert_eq!(receipt["ok"], false);
    assert_eq!(receipt["error"], error);
    assert!(error.starts_with("update command exited 1"), "{error}");
    assert!(
        error.contains("wrapper refused the temp directory"),
        "{error}"
    );
    assert!(
        error.contains("staging reported <redacted-token>"),
        "{error}"
    );
    for omitted in [
        "old stdout",
        "old stderr",
        "test-credential",
        "test.payload",
    ] {
        assert!(!error.contains(omitted), "{error}");
    }
    assert!(error.len() <= 4200, "error exceeded the receipt budget");
}

/// The launch binding renders the daemon argv from the repositories the
/// daemon reports. It holds only when a spawned daemon's argv is exactly the
/// spawn contract over those same repositories, so the two renderers must
/// agree byte for byte.
#[test]
fn rendered_launch_matches_the_spawned_daemon_argv_for_its_reported_repos() {
    let plan = super::super::host_update_plan(&host(Some("m5-lan")), "v0.137.0").expect("plan");
    let reported = vec![
        "danielraffel/tartci".to_owned(),
        "generous-corp/pulp".to_owned(),
        "generous-corp/vellum".to_owned(),
    ];
    let argv = |repos: Vec<String>| {
        let request = crate::daemon_runtime::SpawnRequest {
            binary: plan.binary.clone(),
            mode: plan.runtime_mode,
            global_dir_override: Some(plan.global_dir.clone()),
            state_dir_override: Some(plan.state_dir.clone()),
            state_dir: plan.state_dir.clone(),
            repos,
        };
        std::iter::once(plan.binary.clone().into_os_string())
            .chain(crate::daemon_runtime::daemon_run_arguments(&request))
            .map(|part| part.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ")
    };

    assert_eq!(
        rendered_daemon_launch(&plan, &reported),
        argv(reported.clone()),
        "a daemon spawned with its watch set on the command line binds"
    );
    // A daemon spawned with no `--repo` that then reports a default watch
    // set is exactly the shape that failed on m1 and m5: the binding must
    // keep refusing it, because its argv does not state what it watches.
    assert_ne!(rendered_daemon_launch(&plan, &reported), argv(Vec::new()));

    // A status that reports a mixed-case or duplicated slug renders the same
    // canonical argv the spawn writes.
    let mixed = vec![
        "Generous-Corp/vellum".to_owned(),
        "danielraffel/tartci".to_owned(),
        "Generous-Corp/Pulp".to_owned(),
        "generous-corp/pulp".to_owned(),
    ];
    assert_eq!(rendered_daemon_launch(&plan, &mixed), argv(mixed.clone()));
    assert_eq!(
        rendered_daemon_launch(&plan, &mixed),
        rendered_daemon_launch(&plan, &reported)
    );
}
