use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sha2::{Digest, Sha256};

use super::*;
use crate::app::fleet_update_cmd::test_release_authority;

const NEW_WRAPPER: &[u8] = b"#!/bin/bash\n# Shipyard-Auth-Generation-Contract: auth-selector-v2\n# Shipyard-Sibling-Close-Guard-Contract: sibling-close-guard-v1\n# Shipyard-Stable-Public-Trampoline-Contract: stable-selector-v1\n# Shipyard-Stable-Public-Trampoline-BEGIN\n# Shipyard-Stable-Public-Trampoline-END\nexit 0\n";
const PUBLIC_TRAMPOLINE: &[u8] = b"#!/bin/bash\n# Shipyard-Auth-Generation-Contract: auth-selector-v2\n# Shipyard-Sibling-Close-Guard-Contract: sibling-close-guard-v1\n# Shipyard-Stable-Public-Trampoline-Contract: stable-selector-v1\n# Shipyard-Stable-Public-Trampoline-BEGIN\n# Shipyard-Stable-Public-Trampoline-END\necho \"ghapp: stable public trampoline fell through\" >&2\nexit 1\n";

/// Every fixture binary is an unsigned script; tests that are not about the
/// release identity accept it.
const ACCEPTING_CODESIGN: &str = "/usr/bin/true";

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

enum RefreshBehavior {
    Success,
    Fail,
    SignalTerm,
    SpawnDetached,
    ReplaceLegacyPid,
    ObservePublishedLock(PathBuf),
    Touch(PathBuf),
}

enum LockPublishBehavior {
    Success,
    CrashBeforePublish,
    RaceWithLegacy,
    RaceThenCrashAfterMove,
}

impl LockPublishBehavior {
    fn shell_prefix(self, state: &Path) -> String {
        let publish_command = r#"/bin/mv -n "$auth_lock_staging" "$auth_state_dir/""#;
        let trap_condition = format!("[ \"$BASH_COMMAND\" = {} ]", shlex_quote(publish_command));
        match self {
            Self::Success => String::new(),
            Self::CrashBeforePublish => {
                let trap_body = format!("if {trap_condition}; then trap - DEBUG; exit 90; fi");
                format!("trap {} DEBUG\n", shlex_quote(&trap_body))
            }
            behavior @ (Self::RaceWithLegacy | Self::RaceThenCrashAfterMove) => {
                let lock = state.join("fleet-auth-support.lock");
                let crash = matches!(behavior, Self::RaceThenCrashAfterMove);
                let after_race = if crash {
                    format!("{publish_command}; exit 91")
                } else {
                    ":".to_owned()
                };
                let trap_body = format!(
                    "if {trap_condition}; then trap - DEBUG; /bin/mkdir \"$test_auth_lock\"; /usr/bin/printf '%s\\n' \"$test_foreign_pid\" > \"$test_auth_lock/pid\"; /bin/chmod 600 \"$test_auth_lock/pid\"; {after_race}; fi"
                );
                format!(
                    "test_auth_lock={}\ntest_foreign_pid={}\ntrap {} DEBUG\n",
                    shlex_quote(&lock.display().to_string()),
                    std::process::id(),
                    shlex_quote(&trap_body)
                )
            }
        }
    }
}

struct RunOptions {
    fail_after_helper: bool,
    target: &'static str,
    resolver_succeeds: bool,
    refresh_prefix: &'static str,
    refresh: RefreshBehavior,
    lock_publish: LockPublishBehavior,
    codesign: String,
    /// Replaces the staged release binary after the fixture writes it.
    staged_binary: Option<PathBuf>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            fail_after_helper: false,
            target: "v0.137.0",
            resolver_succeeds: true,
            refresh_prefix: "",
            refresh: RefreshBehavior::Success,
            lock_publish: LockPublishBehavior::Success,
            codesign: ACCEPTING_CODESIGN.to_owned(),
            staged_binary: None,
        }
    }
}

struct Fixture {
    root: tempfile::TempDir,
    helper: PathBuf,
    wrapper: PathBuf,
    helper_source: PathBuf,
    wrapper_source: PathBuf,
    close_guard_source: PathBuf,
    authority: ReleaseAuthority,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("root");
        let bin = root.path().join(".local/bin");
        let helper_dir = root.path().join(".config/shipyard/bin");
        let state = root.path().join("Library/Application Support/shipyard");
        std::fs::create_dir_all(&bin).expect("bin");
        std::fs::create_dir_all(&helper_dir).expect("helper dir");
        std::fs::create_dir_all(&state).expect("state");
        let helper = helper_dir.join("shipyard-github-app-token");
        let wrapper = bin.join("ghapp");
        let helper_source = root.path().join("new-helper");
        let wrapper_source = root.path().join("new-wrapper");
        let close_guard_source = root.path().join("new-close-guard");
        std::fs::write(&helper_source, b"new helper\n").expect("helper source");
        std::fs::write(&wrapper_source, NEW_WRAPPER).expect("wrapper source");
        crate::test_support::write_executable_script_with_mode(
            &close_guard_source,
            "#!/bin/sh\nexit 0\n",
            0o700,
        );
        let mut authority = test_release_authority("v0.127.0");
        authority.auth_helper.sha256 = digest(b"new helper\n");
        authority.auth_wrapper.sha256 = digest(NEW_WRAPPER);
        authority.pr_close_guard.sha256 = digest(b"#!/bin/sh\nexit 0\n");
        Self {
            root,
            helper,
            wrapper,
            helper_source,
            wrapper_source,
            close_guard_source,
            authority,
        }
    }

    fn state(&self) -> PathBuf {
        self.root
            .path()
            .join("Library/Application Support/shipyard")
    }

    fn binary(&self) -> PathBuf {
        self.root.path().join(".local/bin/shipyard")
    }

    fn companion(&self) -> PathBuf {
        self.root
            .path()
            .join(".local/bin/shipyard-workstream-provider")
    }

    fn installed_binary_command(
        &self,
        options: &RunOptions,
        state: &Path,
        _binary: &Path,
    ) -> String {
        let expected_global_dir = shlex_quote(&state.display().to_string());
        let expected_wrapper = shlex_quote(&self.wrapper.display().to_string());
        let mut lines = vec![
            "#!/bin/sh".to_owned(),
            "set -eu".to_owned(),
            format!(
                "if [ \"$1\" = guards ]; then /bin/cp {} \"$4/verdict-session-stamp\"; exit 0; fi",
                shlex_quote(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/scripts/ghapp_verdict_session_stamp.py"
                ))
            ),
            "test \"$1\" = --mode".to_owned(),
            "test \"$2\" = shipyard".to_owned(),
            "test \"$3\" = --global-dir".to_owned(),
            format!("test \"$4\" = {expected_global_dir}"),
            "if [ \"$5\" = auth ]; then".to_owned(),
            "  test \"$#\" = 10".to_owned(),
            "  test \"$6\" = helper-argv".to_owned(),
            "  test \"$7\" = --wrapper".to_owned(),
            format!("  test \"$8\" = {expected_wrapper}"),
            "  test \"$9\" = --repo".to_owned(),
            "  test \"${10}\" = danielraffel/Shipyard".to_owned(),
            format!("  exit {}", if options.resolver_succeeds { 0 } else { 71 }),
            "fi".to_owned(),
            "test \"$#\" = 9".to_owned(),
            "test \"$5\" = --state-dir".to_owned(),
            format!("test \"$6\" = {expected_global_dir}"),
            "test \"$7\" = --json".to_owned(),
            "test \"$8\" = daemon".to_owned(),
            "test \"$9\" = refresh".to_owned(),
        ];
        match &options.refresh {
            RefreshBehavior::Success => {}
            RefreshBehavior::Fail => lines.push("exit 72".to_owned()),
            RefreshBehavior::SignalTerm => {
                lines.push("/bin/kill -TERM \"$PPID\"".to_owned());
            }
            RefreshBehavior::SpawnDetached => {
                lines.push("(/bin/sleep 2 >/dev/null 2>&1 &)".to_owned());
            }
            RefreshBehavior::ReplaceLegacyPid => {
                let pid = state.join("fleet-auth-support.lock/pid");
                lines.extend([
                    format!(
                        "/usr/bin/printf '%s\\n' 99999999 > {}",
                        shlex_quote(&pid.display().to_string())
                    ),
                    format!("/bin/chmod 600 {}", shlex_quote(&pid.display().to_string())),
                ]);
            }
            RefreshBehavior::ObservePublishedLock(path) => {
                let lock = state.join("fleet-auth-support.lock");
                let pid = lock.join("pid");
                lines.extend([
                    format!("test -d {}", shlex_quote(&lock.display().to_string())),
                    format!("test ! -L {}", shlex_quote(&lock.display().to_string())),
                    format!("test -f {}", shlex_quote(&pid.display().to_string())),
                    format!("test ! -L {}", shlex_quote(&pid.display().to_string())),
                    format!(
                        "test \"$(/usr/bin/stat -f '%Lp' {})\" = 600",
                        shlex_quote(&pid.display().to_string())
                    ),
                    format!(
                        "published_pid=\"$(/bin/cat {})\"",
                        shlex_quote(&pid.display().to_string())
                    ),
                    "case \"$published_pid\" in ''|*[!0-9]*) exit 73 ;; esac".to_owned(),
                    "/bin/kill -0 \"$published_pid\"".to_owned(),
                    format!(
                        "/usr/bin/touch {}",
                        shlex_quote(&path.display().to_string())
                    ),
                ]);
            }
            RefreshBehavior::Touch(path) => lines.push(format!(
                "/usr/bin/touch {}",
                shlex_quote(&path.display().to_string())
            )),
        }
        lines.push(
            "/usr/bin/printf '%s\\n' '{\"schema_version\":1,\"command\":\"daemon:refresh\",\"new_pid\":4242}'"
                .to_owned(),
        );
        let quoted_lines = lines
            .iter()
            .map(|line| shlex_quote(line))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "/usr/bin/printf '%s\\n' {quoted_lines} > \"$auth_generation_stage/shipyard\"; /bin/chmod 700 \"$auth_generation_stage/shipyard\"; /bin/cp \"$auth_generation_stage/shipyard\" \"$auth_generation_stage/shipyard-workstream-provider\""
        )
    }

    /// The installed pair every run starts from when a test did not set one.
    fn seed_installed_pair(&self) {
        for path in [self.binary(), self.companion()] {
            if !path.exists() {
                crate::test_support::write_executable_script_with_mode(
                    &path,
                    "#!/bin/sh\nexit 0\n",
                    0o700,
                );
            }
        }
    }

    fn run_output(&self, options: RunOptions) -> Output {
        let resolver_required =
            crate::app::fleet_update_cmd::tag_supports_auth_resolver(options.target);
        let state = self.state();
        let binary = self.binary();
        let companion = self.companion();
        self.seed_installed_pair();

        let mut installed_binary = self.installed_binary_command(&options, &state, &binary);
        if let Some(staged) = &options.staged_binary {
            use std::fmt::Write as _;
            write!(
                installed_binary,
                "; /bin/cp {} \"$auth_generation_stage/shipyard\"",
                shlex_quote(&staged.display().to_string())
            )
            .expect("write to String");
        }
        let codesign = options.codesign.clone();
        let script = install_transaction(
            &self.helper,
            &self.wrapper,
            &binary,
            &companion,
            true,
            resolver_required,
            &shlex_quote(&self.helper_source.display().to_string()),
            &shlex_quote(&self.wrapper_source.display().to_string()),
            &shlex_quote(&self.close_guard_source.display().to_string()),
            &installed_binary,
            &codesign,
            "shipyard",
            &state,
            &state,
            "danielraffel/Shipyard",
            &self.authority,
            options.refresh_prefix,
            options.fail_after_helper,
        );
        let shell_prefix = options.lock_publish.shell_prefix(&state);
        Command::new("/bin/bash")
            .args(["-c", &format!("set -Eeuo pipefail\n{shell_prefix}{script}")])
            .env("HOME", self.root.path())
            .output()
            .expect("transaction")
    }

    fn run(&self, options: RunOptions) -> std::process::ExitStatus {
        self.run_output(options).status
    }
}

mod atomic_readers;
mod journal_v2;
mod lock;

#[test]
fn committed_transaction_streams_the_typed_refresh_receipt() {
    let fixture = Fixture::new();
    let output = fixture.run_output(RunOptions::default());
    assert!(output.status.success());
    let receipt: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("typed refresh receipt");
    assert_eq!(receipt["schema_version"], 1);
    assert_eq!(receipt["command"], "daemon:refresh");
    assert_eq!(receipt["new_pid"], 4242);
}

#[test]
fn committed_transaction_frames_the_remote_refresh_marker_exactly() {
    let fixture = Fixture::new();
    let output = fixture.run_output(RunOptions {
        refresh_prefix: crate::app::fleet_update_cmd::REMOTE_REFRESH_PREFIX,
        ..RunOptions::default()
    });
    assert!(output.status.success());
    let line = std::str::from_utf8(&output.stdout).expect("remote refresh marker");
    assert!(line.ends_with('\n'));
    assert_eq!(line.matches('\n').count(), 1);
    let payload = line
        .strip_prefix(crate::app::fleet_update_cmd::REMOTE_REFRESH_PREFIX)
        .and_then(|value| value.strip_suffix('\n'))
        .expect("exact remote marker framing");
    let receipt: serde_json::Value =
        serde_json::from_str(payload).expect("typed remote refresh receipt");
    assert_eq!(receipt["schema_version"], 1);
    assert_eq!(receipt["command"], "daemon:refresh");
    assert_eq!(receipt["new_pid"], 4242);
}

#[test]
fn wrapper_without_a_sibling_stamper_gets_the_legacy_manifest() {
    let fixture = Fixture::new();
    let output = fixture.run_output(RunOptions::default());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let wrapper_target = std::fs::read_link(fixture.wrapper.with_extension("shipyard-generation"))
        .expect("installed generation");
    let manifest = std::fs::read_to_string(wrapper_target.with_file_name("generation.manifest"))
        .expect("legacy generation manifest");
    assert_eq!(manifest.lines().count(), 17);
    assert!(
        !wrapper_target
            .with_file_name("verdict-session-stamp")
            .exists()
    );
}

#[test]
fn legacy_pair_is_migrated_helper_first_to_exact_private_files() {
    let fixture = Fixture::new();
    std::fs::write(&fixture.helper, b"legacy fixed installation helper\n").expect("old helper");
    std::fs::write(&fixture.wrapper, b"legacy wrapper\n").expect("old wrapper");
    std::fs::set_permissions(&fixture.helper, std::fs::Permissions::from_mode(0o755))
        .expect("mode");
    std::fs::set_permissions(&fixture.wrapper, std::fs::Permissions::from_mode(0o755))
        .expect("mode");

    let output = fixture.run_output(RunOptions::default());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read(&fixture.helper).expect("helper"),
        b"new helper\n"
    );
    assert_eq!(
        std::fs::read(&fixture.wrapper).expect("wrapper"),
        PUBLIC_TRAMPOLINE
    );
    let context = fixture
        .wrapper
        .with_file_name("ghapp.shipyard-context.json");
    let context_value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&context).expect("resolver context"))
            .expect("typed resolver context");
    let wrapper_target = std::fs::read_link(fixture.wrapper.with_extension("shipyard-generation"))
        .expect("generation selector");
    let generation_id = wrapper_target
        .parent()
        .and_then(Path::file_name)
        .and_then(|value| value.to_str())
        .expect("generation id");
    assert_eq!(context_value["schema_version"], 2);
    assert_eq!(context_value["mode"], "shipyard");
    assert_eq!(
        context_value["global_dir"],
        fixture
            .root
            .path()
            .join("Library/Application Support/shipyard")
            .display()
            .to_string()
    );
    assert_eq!(
        context_value["authority_identity"],
        fixture.authority.identity_sha256
    );
    assert_eq!(context_value["generation_id"], generation_id);
    assert_eq!(
        std::fs::metadata(&context)
            .expect("context metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(&fixture.helper)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&fixture.wrapper)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(
        !fixture
            .root
            .path()
            .join("Library/Application Support/shipyard/fleet-auth-support.transaction")
            .exists()
    );
}

#[test]
fn v0_130_target_retains_four_target_transaction_without_resolver_probe() {
    let fixture = Fixture::new();

    assert!(
        fixture
            .run(RunOptions {
                fail_after_helper: false,
                target: "v0.130.1",
                resolver_succeeds: false,
                ..RunOptions::default()
            })
            .success(),
        "legacy target must not execute the installed binary's failing resolver path",
    );
    assert!(
        !fixture
            .wrapper
            .with_file_name("ghapp.shipyard-context.json")
            .exists()
    );
    assert!(
        !fixture
            .root
            .path()
            .join("Library/Application Support/shipyard/fleet-auth-support.transaction")
            .exists()
    );
}
#[test]
fn v0_131_recovers_v0_130_nine_line_journal_and_partial_atomic_backups() {
    let fixture = Fixture::new();
    let state = fixture
        .root
        .path()
        .join("Library/Application Support/shipyard");
    let binary = fixture.root.path().join(".local/bin/shipyard");
    let companion = fixture
        .root
        .path()
        .join(".local/bin/shipyard-workstream-provider");
    for (path, contents) in [
        (&fixture.helper, b"old helper\n".as_slice()),
        (&fixture.wrapper, b"old wrapper\n".as_slice()),
        (&binary, b"old binary\n".as_slice()),
        (&companion, b"old companion\n".as_slice()),
    ] {
        std::fs::write(path, contents).expect("old artifact");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("old mode");
    }
    for path in [&binary, &companion] {
        std::fs::write(
            format!("{}.shipyard-rollback.tmp", path.display()),
            b"partial backup",
        )
        .expect("interrupted backup");
    }
    let journal = state.join("fleet-auth-support.transaction");
    let journal_contents = format!(
        "preparing\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n1\n",
        "f".repeat(64),
        fixture.helper.display(),
        fixture.wrapper.display(),
        binary.display(),
        companion.display(),
        digest(b"old helper\n"),
        digest(b"old wrapper\n"),
    );
    assert_eq!(journal_contents.lines().count(), 9);
    std::fs::write(&journal, journal_contents).expect("legacy journal");

    assert!(
        !fixture
            .run(RunOptions {
                fail_after_helper: true,
                target: "v0.137.0",
                resolver_succeeds: false,
                ..RunOptions::default()
            })
            .success()
    );
    for (path, expected) in [
        (&fixture.helper, b"old helper\n".as_slice()),
        (&fixture.wrapper, b"old wrapper\n".as_slice()),
        (&binary, b"old binary\n".as_slice()),
        (&companion, b"old companion\n".as_slice()),
    ] {
        assert_eq!(std::fs::read(path).expect("restored artifact"), expected);
    }
    assert!(!journal.exists());
    assert!(!state.join("fleet-auth-support.lock").exists());
    let lock = state.join("fleet-auth-support.guard");
    assert!(lock.is_file());
    assert_eq!(
        std::fs::metadata(&lock)
            .expect("lock metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(!std::path::Path::new(&format!("{}.shipyard-rollback.tmp", binary.display())).exists());
    assert!(
        !std::path::Path::new(&format!("{}.shipyard-rollback.tmp", companion.display())).exists()
    );
}

#[test]
fn v0_131_preparing_recovery_discards_v0_130_partial_direct_backups() {
    let fixture = Fixture::new();
    let state = fixture.state();
    let binary = fixture.binary();
    let companion = fixture.companion();
    for (path, contents) in [
        (&binary, b"old binary\n".as_slice()),
        (&companion, b"old companion\n".as_slice()),
    ] {
        std::fs::write(path, contents).expect("intact live binary");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .expect("binary mode");
        std::fs::write(
            format!("{}.shipyard-rollback", path.display()),
            b"partial direct backup",
        )
        .expect("legacy partial rollback");
    }
    for (path, contents) in [
        (&fixture.helper, b"old helper\n".as_slice()),
        (&fixture.wrapper, b"old wrapper\n".as_slice()),
    ] {
        std::fs::write(format!("{}.shipyard-rollback", path.display()), contents)
            .expect("moved legacy auth artifact");
    }
    let journal = state.join("fleet-auth-support.transaction");
    std::fs::write(
        &journal,
        format!(
            "preparing\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n1\n",
            "f".repeat(64),
            fixture.helper.display(),
            fixture.wrapper.display(),
            binary.display(),
            companion.display(),
            digest(b"new helper\n"),
            digest(NEW_WRAPPER),
        ),
    )
    .expect("legacy preparing journal");

    assert!(
        !fixture
            .run(RunOptions {
                fail_after_helper: true,
                target: "v0.137.0",
                ..RunOptions::default()
            })
            .success()
    );
    for (path, expected) in [
        (&fixture.helper, b"old helper\n".as_slice()),
        (&fixture.wrapper, b"old wrapper\n".as_slice()),
        (&binary, b"old binary\n".as_slice()),
        (&companion, b"old companion\n".as_slice()),
    ] {
        assert_eq!(std::fs::read(path).expect("recovered artifact"), expected);
        assert!(!std::path::Path::new(&format!("{}.shipyard-rollback", path.display())).exists());
    }
    assert!(!journal.exists());
}

#[test]
fn partial_install_failure_rolls_back_both_legacy_files() {
    let fixture = Fixture::new();
    std::fs::write(&fixture.helper, b"old helper\n").expect("old helper");
    std::fs::write(&fixture.wrapper, b"old wrapper\n").expect("old wrapper");
    assert!(
        !fixture
            .run(RunOptions {
                fail_after_helper: true,
                ..RunOptions::default()
            })
            .success()
    );
    assert_eq!(
        std::fs::read(&fixture.helper).expect("helper"),
        b"old helper\n"
    );
    assert_eq!(
        std::fs::read(&fixture.wrapper).expect("wrapper"),
        b"old wrapper\n"
    );
}

#[test]
fn post_install_resolver_failure_rolls_back_all_installed_artifacts() {
    let fixture = Fixture::new();
    let binary = fixture.root.path().join(".local/bin/shipyard");
    let companion = fixture
        .root
        .path()
        .join(".local/bin/shipyard-workstream-provider");
    let context = fixture
        .wrapper
        .with_file_name("ghapp.shipyard-context.json");
    for (path, contents) in [
        (&fixture.helper, b"old helper\n".as_slice()),
        (&fixture.wrapper, b"old wrapper\n".as_slice()),
        (&binary, b"old binary\n".as_slice()),
        (&companion, b"old companion\n".as_slice()),
    ] {
        std::fs::write(path, contents).expect("old artifact");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("old mode");
    }
    std::fs::write(&context, b"old context\n").expect("old context");
    std::fs::set_permissions(&context, std::fs::Permissions::from_mode(0o600))
        .expect("context mode");

    assert!(
        !fixture
            .run(RunOptions {
                fail_after_helper: false,
                target: "v0.137.0",
                resolver_succeeds: false,
                ..RunOptions::default()
            })
            .success()
    );
    assert_eq!(
        std::fs::read(&fixture.helper).expect("helper"),
        b"old helper\n"
    );
    assert_eq!(
        std::fs::read(&fixture.wrapper).expect("wrapper"),
        b"old wrapper\n"
    );
    assert_eq!(std::fs::read(&binary).expect("binary"), b"old binary\n");
    assert_eq!(std::fs::read(&context).expect("context"), b"old context\n");
    assert_eq!(
        std::fs::read(&companion).expect("companion"),
        b"old companion\n"
    );
}

#[test]
fn next_release_recovers_an_interrupted_prior_release_before_installing() {
    let fixture = Fixture::new();
    let state = fixture
        .root
        .path()
        .join("Library/Application Support/shipyard");
    let binary = fixture.root.path().join(".local/bin/shipyard");
    let companion = fixture
        .root
        .path()
        .join(".local/bin/shipyard-workstream-provider");
    std::fs::write(
        fixture.helper.with_extension("shipyard-rollback"),
        b"old helper\n",
    )
    .expect("helper rollback");
    std::fs::write(
        fixture.wrapper.with_extension("shipyard-rollback"),
        b"old wrapper\n",
    )
    .expect("wrapper rollback");
    std::fs::write(&fixture.helper, b"interrupted prior-release helper\n")
        .expect("interrupted helper");
    for (path, current, old) in [
        (
            &binary,
            b"interrupted binary\n".as_slice(),
            b"old binary\n".as_slice(),
        ),
        (
            &companion,
            b"interrupted companion\n".as_slice(),
            b"old companion\n".as_slice(),
        ),
    ] {
        std::fs::write(path, current).expect("interrupted binary pair");
        let rollback = path.with_extension("shipyard-rollback");
        std::fs::write(&rollback, old).expect("binary rollback");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .expect("binary mode");
        std::fs::set_permissions(&rollback, std::fs::Permissions::from_mode(0o700))
            .expect("rollback mode");
    }
    let journal = state.join("fleet-auth-support.transaction");
    std::fs::write(
        &journal,
        format!(
            "auth-installed\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n1\n",
            "f".repeat(64),
            fixture.helper.display(),
            fixture.wrapper.display(),
            binary.display(),
            companion.display(),
            digest(b"interrupted prior-release helper\n"),
            digest(b"interrupted prior-release wrapper\n")
        ),
    )
    .expect("prior journal");
    let lock = state.join("fleet-auth-support.lock");
    std::fs::create_dir(&lock).expect("stale legacy lock");
    std::fs::write(lock.join("pid"), b"99999999\n").expect("stale legacy pid");
    std::fs::set_permissions(lock.join("pid"), std::fs::Permissions::from_mode(0o600))
        .expect("stale pid mode");

    assert!(
        !fixture
            .run(RunOptions {
                fail_after_helper: true,
                ..RunOptions::default()
            })
            .success()
    );
    assert_eq!(
        std::fs::read(&fixture.helper).expect("helper"),
        b"old helper\n"
    );
    assert_eq!(
        std::fs::read(&fixture.wrapper).expect("wrapper"),
        b"old wrapper\n"
    );
    assert_eq!(std::fs::read(&binary).expect("binary"), b"old binary\n");
    assert_eq!(
        std::fs::read(&companion).expect("companion"),
        b"old companion\n"
    );
    assert!(!journal.exists());

    assert!(fixture.run(RunOptions::default()).success());
    assert_eq!(
        std::fs::read(&fixture.helper).expect("helper"),
        b"new helper\n"
    );
    assert_eq!(
        std::fs::read(&fixture.wrapper).expect("wrapper"),
        PUBLIC_TRAMPOLINE
    );
}

#[test]
fn next_release_rolls_back_an_interrupted_context_install() {
    let fixture = Fixture::new();
    let state = fixture
        .root
        .path()
        .join("Library/Application Support/shipyard");
    let binary = fixture.root.path().join(".local/bin/shipyard");
    let companion = fixture
        .root
        .path()
        .join(".local/bin/shipyard-workstream-provider");
    let context = fixture
        .wrapper
        .with_file_name("ghapp.shipyard-context.json");
    for (path, current, old, mode) in [
        (
            &fixture.helper,
            b"new helper\n".as_slice(),
            b"old helper\n".as_slice(),
            0o700,
        ),
        (
            &fixture.wrapper,
            NEW_WRAPPER,
            b"old wrapper\n".as_slice(),
            0o700,
        ),
        (
            &binary,
            b"new binary\n".as_slice(),
            b"old binary\n".as_slice(),
            0o700,
        ),
        (
            &companion,
            b"new companion\n".as_slice(),
            b"old companion\n".as_slice(),
            0o700,
        ),
        (
            &context,
            b"new context\n".as_slice(),
            b"old context\n".as_slice(),
            0o600,
        ),
    ] {
        std::fs::write(path, current).expect("interrupted artifact");
        std::fs::write(
            std::path::PathBuf::from(format!("{}.shipyard-rollback", path.display())),
            old,
        )
        .expect("rollback artifact");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .expect("artifact mode");
    }
    std::fs::write(
        state.join("fleet-auth-support.transaction"),
        format!(
            "context-installed\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n1\n",
            "f".repeat(64),
            fixture.helper.display(),
            fixture.wrapper.display(),
            binary.display(),
            companion.display(),
            context.display(),
            digest(b"new helper\n"),
            digest(NEW_WRAPPER),
            digest(b"new context\n"),
        ),
    )
    .expect("current journal");

    assert!(
        !fixture
            .run(RunOptions {
                fail_after_helper: true,
                ..RunOptions::default()
            })
            .success()
    );
    for (path, expected) in [
        (&fixture.helper, b"old helper\n".as_slice()),
        (&fixture.wrapper, b"old wrapper\n".as_slice()),
        (&binary, b"old binary\n".as_slice()),
        (&companion, b"old companion\n".as_slice()),
        (&context, b"old context\n".as_slice()),
    ] {
        assert_eq!(std::fs::read(path).expect("restored artifact"), expected);
    }
}

#[test]
fn tampered_source_and_symlink_target_fail_before_mutation() {
    let fixture = Fixture::new();
    std::fs::write(&fixture.helper_source, b"tampered\n").expect("tamper");
    assert!(!fixture.run(RunOptions::default()).success());
    assert!(!fixture.helper.exists());
    assert!(!fixture.wrapper.exists());

    std::fs::write(&fixture.helper_source, b"new helper\n").expect("restore source");
    let real = fixture.root.path().join("real-helper");
    std::fs::write(&real, b"legacy\n").expect("real");
    symlink(&real, &fixture.helper).expect("symlink");
    assert!(!fixture.run(RunOptions::default()).success());
    assert_eq!(std::fs::read_link(&fixture.helper).expect("link"), real);
}

#[test]
fn missing_authenticated_close_guard_fails_before_mutation() {
    let fixture = Fixture::new();
    std::fs::remove_file(&fixture.close_guard_source).expect("remove close guard source");

    assert!(!fixture.run(RunOptions::default()).success());
    assert!(!fixture.helper.exists());
    assert!(!fixture.wrapper.exists());
}

#[test]
fn target_wrapper_requires_the_exclusive_v2_sibling_guard_contract() {
    for wrapper in [
        b"#!/bin/bash\n# Shipyard-Auth-Generation-Contract: auth-selector-v1\n# Shipyard-Sibling-Close-Guard-Contract: sibling-close-guard-v1\nexit 0\n".as_slice(),
        b"#!/bin/bash\n# Shipyard-Auth-Generation-Contract: auth-selector-v1\n# Shipyard-Auth-Generation-Contract: auth-selector-v2\n# Shipyard-Sibling-Close-Guard-Contract: sibling-close-guard-v1\nexit 0\n".as_slice(),
        b"#!/bin/bash\n# Shipyard-Auth-Generation-Contract: auth-selector-v2\nexit 0\n".as_slice(),
    ] {
        let mut fixture = Fixture::new();
        std::fs::write(&fixture.wrapper_source, wrapper).expect("candidate wrapper");
        fixture.authority.auth_wrapper.sha256 = digest(wrapper);

        assert!(!fixture.run(RunOptions::default()).success());
        assert!(!fixture.helper.exists());
        assert!(!fixture.wrapper.exists());
    }
}

#[test]
fn guardless_generation_is_anchored_and_restored_after_the_public_guard() {
    let fixture = Fixture::new();
    let state = fixture.state();
    let script = install_transaction(
        &fixture.helper,
        &fixture.wrapper,
        &fixture.binary(),
        &fixture.companion(),
        true,
        true,
        &shlex_quote(&fixture.helper_source.display().to_string()),
        &shlex_quote(&fixture.wrapper_source.display().to_string()),
        &shlex_quote(&fixture.close_guard_source.display().to_string()),
        "/bin/true",
        ACCEPTING_CODESIGN,
        "shipyard",
        &state,
        &state,
        "danielraffel/Shipyard",
        &fixture.authority,
        "",
        false,
    );
    assert!(
        script.contains("if ! /usr/bin/grep -q '^close_guard_sha256=' \"$auth_original_manifest\"")
    );
    assert!(script.contains("auth_previous_wrapper_needs_anchor=1"));

    let restore = script
        .split("auth_restore_transaction() {")
        .nth(1)
        .and_then(|tail| tail.split("auth_backup_record() {").next())
        .expect("restore transaction body");
    let guard_restore = restore
        .find("auth_restore_one \"$auth_restore_close_guard\"")
        .expect("public guard restore");
    let legacy_selector_restore = restore
        .rfind("auth_restore_one \"$auth_restore_wrapper\"")
        .expect("legacy selector restore");
    assert!(guard_restore < legacy_selector_restore);
    assert!(restore.contains("auth_restore_wrapper_first=0"));
    assert!(restore.contains("Shipyard-Sibling-Close-Guard-Contract: sibling-close-guard-v1"));
}

/// Whatever was public before the run: the binary, helper and wrapper paths,
/// the generation directories, and the transaction's lock and journal.
fn public_state(fixture: &Fixture) -> Vec<String> {
    fixture.seed_installed_pair();
    let mut seen = Vec::new();
    for path in [
        fixture.binary(),
        fixture.companion(),
        fixture.helper.clone(),
        fixture.wrapper.clone(),
        fixture.wrapper.with_extension("shipyard-generation"),
        fixture.state().join("fleet-auth-support.lock"),
        fixture.state().join("fleet-auth-support.transaction"),
    ] {
        seen.push(format!(
            "{} exists={} link={:?}",
            path.display(),
            path.exists() || path.is_symlink(),
            std::fs::read_link(&path).ok()
        ));
    }
    let generations = fixture
        .root
        .path()
        .join(".local/share/shipyard/auth-generations");
    let mut entries = std::fs::read_dir(&generations)
        .map(|dir| {
            dir.map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    entries.sort();
    seen.push(format!("generations={entries:?}"));
    seen
}

fn assert_refused(output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(ACTIVATION_REFUSED_EXIT_CODE),
        "stderr:\n{stderr}"
    );
    assert!(
        stderr.lines().any(|line| line == ACTIVATION_REFUSED_MARKER),
        "{stderr}"
    );
    assert!(
        stderr.contains("refused to activate this release"),
        "{stderr}"
    );
    assert!(stderr.contains("team 95CX6P84C4"), "{stderr}");
    assert!(
        stderr.contains("The active generation is unchanged."),
        "{stderr}"
    );
    // The refusal names no way around it.
    for word in ["override", "ALLOW", "SKIP", "bypass", "--force"] {
        assert!(!stderr.contains(word), "refusal names {word}: {stderr}");
    }
}

#[test]
fn a_binary_codesign_refuses_is_never_activated() {
    let fixture = Fixture::new();
    let refuse = fixture.root.path().join("codesign-refuses");
    crate::test_support::write_executable_script_with_mode(
        &refuse,
        "#!/bin/sh\necho 'test-requirement: code failed to satisfy specified code requirement(s)' >&2\nexit 3\n",
        0o700,
    );
    let before = public_state(&fixture);
    let output = fixture.run_output(RunOptions {
        codesign: refuse.display().to_string(),
        ..RunOptions::default()
    });
    assert_refused(&output);
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("codesign: test-requirement: code failed to satisfy"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Nothing public moved, no generation or stage is left, and the lock is free.
    assert_eq!(public_state(&fixture), before);
    // The lock really is free: the same release installs once codesign accepts it.
    assert!(fixture.run(RunOptions::default()).success());
}

#[test]
fn a_missing_codesign_refuses_rather_than_skipping_the_check() {
    let fixture = Fixture::new();
    let before = public_state(&fixture);
    let output = fixture.run_output(RunOptions {
        codesign: "/nonexistent/codesign".to_owned(),
        ..RunOptions::default()
    });
    assert_refused(&output);
    assert_eq!(public_state(&fixture), before);
}

#[test]
fn the_staged_binary_is_checked_against_the_exact_release_requirement() {
    let fixture = Fixture::new();
    let accept = fixture.root.path().join("codesign-checks-argv");
    let calls = fixture.root.path().join("codesign-calls");
    crate::test_support::write_executable_script_with_mode(
        &accept,
        &format!(
            "#!/bin/sh\n/usr/bin/printf '%s\\n' \"$@\" >> {calls}\ntest \"$#\" = 4 || exit 9\ntest \"$1\" = --verify || exit 9\ntest \"$2\" = --strict || exit 9\ntest \"$3\" = {requirement} || exit 9\ncase \"$4\" in */.stage.*/shipyard) ;; *) exit 9 ;; esac\ntest -x \"$4\" || exit 9\n",
            calls = shlex_quote(&calls.display().to_string()),
            requirement = shlex_quote(&format!(
                "-R={}",
                crate::release_identity::RELEASE_REQUIREMENT
            )),
        ),
        0o700,
    );
    let output = fixture.run_output(RunOptions {
        codesign: accept.display().to_string(),
        ..RunOptions::default()
    });
    assert!(
        output.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = std::fs::read_to_string(calls).expect("codesign ran");
    assert_eq!(
        calls.lines().count(),
        4,
        "exactly one codesign call: {calls}"
    );
    assert!(
        std::fs::read_link(fixture.binary())
            .expect("binary selected")
            .ends_with("shipyard")
    );
}

/// The real codesign, through the generated quoting: the fixture's unsigned
/// script is refused, so the requirement reaches codesign intact.
#[cfg(target_os = "macos")]
#[test]
fn real_codesign_refuses_an_unsigned_release_binary() {
    let fixture = Fixture::new();
    let before = public_state(&fixture);
    let output = fixture.run_output(RunOptions {
        codesign: crate::release_identity::CODESIGN.to_owned(),
        ..RunOptions::default()
    });
    assert_refused(&output);
    assert_eq!(public_state(&fixture), before);
}

/// The real codesign on an ad-hoc signed binary, the shape install.sh's
/// re-sign or a local build produces: refused, nothing moves.
#[cfg(target_os = "macos")]
#[test]
fn real_codesign_refuses_an_ad_hoc_signed_release_binary() {
    let fixture = Fixture::new();
    let adhoc = fixture.root.path().join("adhoc-shipyard");
    std::fs::copy("/usr/bin/true", &adhoc).expect("copy");
    let signed = Command::new(crate::release_identity::CODESIGN)
        .args(["--force", "--sign", "-"])
        .arg(&adhoc)
        .output()
        .expect("codesign");
    assert!(signed.status.success(), "ad-hoc sign: {signed:?}");
    let before = public_state(&fixture);
    let output = fixture.run_output(RunOptions {
        codesign: crate::release_identity::CODESIGN.to_owned(),
        staged_binary: Some(adhoc),
        ..RunOptions::default()
    });
    assert_refused(&output);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("codesign: "),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(public_state(&fixture), before);
}
