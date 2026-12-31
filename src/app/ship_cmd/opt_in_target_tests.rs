use std::collections::BTreeSet;
use std::process::ExitCode;

use toml::Table;

#[cfg(unix)]
use super::test_support::{fake_gh, seed_repo_with_local_origin};
use super::test_support::{git_capture, seed_repo};
use super::{ShipCommandArgs, ShipInvocation, select_targets, ship_command};
use crate::app::cli::MergeResult;
use crate::config::{LoadedConfig, LocalOverlaySource};
use crate::executor::dispatch::{opt_in_target_names, resolve_targets_from_table};
use crate::identity::RuntimeMode;
use crate::job::ValidationMode;
use crate::paths::RuntimePaths;

fn config_from(root: &std::path::Path, toml: &str) -> LoadedConfig {
    LoadedConfig {
        data: toml.parse::<Table>().expect("config TOML"),
        global_dir: root.join("global"),
        project_dir: None,
        local_dir: None,
        local_overlay_source: LocalOverlaySource::None,
    }
}

const OPT_IN_MAC: &str = r#"
    [validation.default]
    command = "rustc --version"

    [targets.mac]
    backend = "local"
    platform = "macos-arm64"
    default = false
"#;

const DEFAULT_MAC_OPT_IN_LINUX: &str = r#"
    [validation.default]
    command = "rustc --version"

    [targets.mac]
    backend = "local"
    platform = "macos-arm64"

    [targets.linux]
    backend = "local"
    platform = "linux-x64"
    default = false
"#;

fn names(targets: &[crate::executor::dispatch::ResolvedTarget]) -> Vec<&str> {
    targets.iter().map(|target| target.name.as_str()).collect()
}

#[test]
fn pr_patch_check_tests_use_the_ci_stack_size() {
    assert_eq!(std::env::var("RUST_MIN_STACK").as_deref(), Ok("8388608"));
}

fn select(toml: &str, requested: &[&str], skip: &[&str]) -> Result<Vec<String>, super::CliFailure> {
    let data = toml.parse::<Table>().expect("config TOML");
    let resolved = resolve_targets_from_table(&data, ValidationMode::Full).expect("resolve");
    let opt_in = opt_in_target_names(&data).expect("opt-in names");
    let requested = requested
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    let skip = skip
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    select_targets(resolved, &opt_in, &requested, &skip, false)
        .map(|targets| names(&targets).into_iter().map(ToOwned::to_owned).collect())
}

#[test]
fn opt_in_target_is_left_out_of_the_default_set() {
    assert_eq!(
        select(DEFAULT_MAC_OPT_IN_LINUX, &[], &[]).expect("select"),
        vec!["mac"]
    );
}

#[test]
fn requested_opt_in_target_joins_the_default_set() {
    assert_eq!(
        select(DEFAULT_MAC_OPT_IN_LINUX, &["linux"], &[]).expect("select"),
        vec!["linux", "mac"]
    );
}

#[test]
fn all_opt_in_without_a_request_selects_nothing_rather_than_failing() {
    assert!(select(OPT_IN_MAC, &[], &[]).expect("select").is_empty());
    assert_eq!(
        select(OPT_IN_MAC, &["mac"], &[]).expect("select"),
        vec!["mac"]
    );
}

#[test]
fn skipping_every_default_target_still_exits_two() {
    let error = select(DEFAULT_MAC_OPT_IN_LINUX, &[], &["mac"]).expect_err("skip-empty");
    assert_eq!(error.code, 2);
    assert!(
        error
            .message
            .contains("No targets remain after --skip-target")
    );
}

#[test]
fn unknown_or_contradictory_target_requests_exit_two() {
    let unknown = select(OPT_IN_MAC, &["windows"], &[]).expect_err("unknown");
    assert_eq!(unknown.code, 2);
    assert!(unknown.message.contains("windows"));
    let both = select(OPT_IN_MAC, &["mac"], &["mac"]).expect_err("contradiction");
    assert_eq!(both.code, 2);
}

#[test]
fn opt_in_names_reject_a_non_boolean_default() {
    let data = r#"
        [targets.mac]
        backend = "local"
        default = "no"
    "#
    .parse::<Table>()
    .expect("config TOML");
    let error = opt_in_target_names(&data).expect_err("non-boolean default");
    assert!(error.to_string().contains("`default` must be a boolean"));
}

#[test]
fn an_active_profile_selection_overrides_opt_in() {
    let data = format!(
        "{OPT_IN_MAC}\n[project]\nprofile = \"local\"\n\n[profiles.local]\ntargets = [\"mac\"]\n"
    )
    .parse::<Table>()
    .expect("config TOML");
    assert_eq!(
        opt_in_target_names(&data).expect("opt-in names"),
        BTreeSet::new()
    );
    let bare = OPT_IN_MAC.parse::<Table>().expect("config TOML");
    assert_eq!(
        opt_in_target_names(&bare).expect("opt-in names"),
        BTreeSet::from(["mac".to_owned()])
    );
}

pub(super) fn ship_args(pr: Option<u64>, gh: Option<std::path::PathBuf>) -> ShipCommandArgs {
    ShipCommandArgs {
        allow_unserved_lanes: Vec::new(),
        allow_unreachable_triggers: Vec::new(),
        skip_landability: true,
        pr,
        base: "main".to_owned(),
        auto_create_base: None,
        no_warm: true,
        resume_from: None,
        merge_command: None,
        merge_result: Some(MergeResult::Success),
        gh_command: gh,
        pr_snapshot_file: None,
        allow_unreachable_targets: false,
        allow_fleet_epoch_drift: false,
        skip_targets: Vec::new(),
        targets: Vec::new(),
        adopt_head: false,
        steward_handoff: None,
        invocation: ShipInvocation::Direct,
        foreground: true,
        arm_auto_merge: crate::app::cli::ArmRequest::Off,
        leave_unarmed: false,
        body: None,
        body_append: None,
        stacked_on: None,
        not_stacked: false,
        next_steps: None,
    }
}

#[test]
#[cfg(unix)]
fn ship_with_only_opt_in_targets_pushes_and_delegates_to_required_checks() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let remote = temp.path().join("remote.git");
    seed_repo_with_local_origin(&repo, &remote);
    fake_pr_origin(&repo, &remote, &temp.path().join("ssh"));
    let gh = temp.path().join("gh");
    fake_gh(
        &gh,
        &format!(
            r#"
if [ "$1" = "pr" ] && [ "$2" = "list" ]; then
  head=$(git -C "{}" rev-parse HEAD)
  echo '[{{"number":88,"url":"https://github.com/o/r/pull/88","title":"Existing PR","state":"OPEN","headRefName":"feature/test","headRefOid":"'"$head"'","baseRefName":"main"}}]'
  exit 0
fi
echo "unexpected gh args: $@" >&2
exit 2
"#,
            repo.display()
        ),
    );
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    let mut stdout = Vec::new();

    let code = ship_command(
        ship_args(None, Some(gh)),
        &config_from(temp.path(), OPT_IN_MAC),
        &repo,
        &paths,
        true,
        &mut stdout,
    )
    .expect("ship command");

    assert_eq!(
        code,
        ExitCode::SUCCESS,
        "{}",
        String::from_utf8_lossy(&stdout)
    );
    let output: serde_json::Value = serde_json::from_slice(&stdout).expect("json");
    assert_eq!(output["pr"], 88);
    assert_eq!(output["validation"], "delegated");
    assert_eq!(output["verdict_owner"], "required-checks");
    assert_eq!(
        output["opt_in_targets"],
        serde_json::json!([{
            "name": "mac",
            "status": "opt-in, not run",
            "verdict_owner": "required-checks",
        }])
    );
    let pushed = git_capture(&["rev-parse", "refs/heads/feature/test"], &remote);
    assert_eq!(pushed, git_capture(&["rev-parse", "HEAD"], &repo));
    assert!(!paths.state_dir.join("queue.json").exists());
    assert!(!paths.state_dir.join("ship").join("88.json").exists());
}

#[test]
fn ship_with_requested_opt_in_target_validates_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let head = git_capture(&["rev-parse", "HEAD"], &repo);
    let snapshot = temp.path().join("pr.json");
    std::fs::write(
        &snapshot,
        format!(r#"{{"headRefName":"feature/test","headRefOid":"{head}"}}"#),
    )
    .expect("write snapshot");
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    let mut args = ship_args(Some(42), None);
    args.pr_snapshot_file = Some(snapshot);
    args.targets = vec!["mac".to_owned()];
    let mut stdout = Vec::new();

    let code = ship_command(
        args,
        &config_from(temp.path(), OPT_IN_MAC),
        &repo,
        &paths,
        true,
        &mut stdout,
    )
    .expect("ship command");

    assert_eq!(
        code,
        ExitCode::SUCCESS,
        "{}",
        String::from_utf8_lossy(&stdout)
    );
    let output: serde_json::Value = serde_json::from_slice(&stdout).expect("json");
    assert_eq!(output["ship_state"]["evidence_snapshot"]["mac"], "pass");
    assert!(output.get("validation").is_none());
}

#[cfg(unix)]
pub(super) fn fake_pr_origin(
    repo: &std::path::Path,
    remote: &std::path::Path,
    ssh: &std::path::Path,
) {
    fake_gh(
        ssh,
        &format!(
            r#"
for arg do
    case "$arg" in
        git-upload-pack\ *) exec git upload-pack '{}' ;;
        git-receive-pack\ *) exec git receive-pack '{}' ;;
    esac
done
exit 2
"#,
            remote.display(),
            remote.display()
        ),
    );
    super::test_support::git(
        &["config", "core.sshCommand", &format!("'{}'", ssh.display())],
        repo,
    );
    super::test_support::git(
        &["remote", "set-url", "origin", "git@github.com:o/r.git"],
        repo,
    );
}

#[cfg(unix)]
fn run_pr_patch_check(
    files: Option<Vec<serde_json::Value>>,
    refusal_flags: &[&str],
    json: bool,
    remote_drifts: bool,
) -> (Result<ExitCode, super::CliFailure>, bool, String) {
    let mut stdout = Vec::new();
    let (code, created) =
        run_pr_patch_check_with_output(files, refusal_flags, json, remote_drifts, &mut stdout);
    (code, created, String::from_utf8(stdout).expect("UTF-8"))
}

/// Like `run_pr_patch_check`, but enters through the production `pr_command`
/// (flags parsed from the real CLI, then handed to `ship_command`) instead of
/// constructing the ship invocation by hand.
#[cfg(unix)]
fn run_pr_patch_check_through_pr_command(
    files: Option<Vec<serde_json::Value>>,
    refusal_flags: &[&str],
) -> (Result<ExitCode, super::CliFailure>, bool, String) {
    let mut stdout = Vec::new();
    let (code, created) = run_pr_patch_check_inner(
        files,
        refusal_flags,
        true,
        false,
        true,
        "",
        "",
        BranchRace::None,
        &mut stdout,
    );
    (code, created, String::from_utf8(stdout).expect("UTF-8"))
}

#[cfg(unix)]
fn run_pr_patch_check_with_output(
    files: Option<Vec<serde_json::Value>>,
    refusal_flags: &[&str],
    json: bool,
    remote_drifts: bool,
    stdout: &mut impl std::io::Write,
) -> (Result<ExitCode, super::CliFailure>, bool) {
    run_pr_patch_check_inner(
        files,
        refusal_flags,
        json,
        remote_drifts,
        false,
        "",
        "",
        BranchRace::None,
        stdout,
    )
}

#[cfg(unix)]
/// A force-push to the pushed branch landing at a chosen moment.
#[derive(Clone, Copy, PartialEq)]
enum BranchRace {
    None,
    /// After the carried-commit guard read the compare, before creation.
    BeforeCreate,
    /// While `gh pr create` runs, so only the created PR's head shows it.
    DuringCreate,
    DuringCreateCloseFails,
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_pr_patch_check_inner(
    files: Option<Vec<serde_json::Value>>,
    refusal_flags: &[&str],
    json: bool,
    remote_drifts: bool,
    through_pr_command: bool,
    base_policy_toml: &str,
    project_extra_toml: &str,
    race: BranchRace,
    stdout: &mut impl std::io::Write,
) -> (Result<ExitCode, super::CliFailure>, bool) {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let remote = temp.path().join("remote.git");
    let created = temp.path().join("created");
    seed_repo_with_local_origin(&repo, &remote);
    let head = git_capture(&["rev-parse", "HEAD"], &repo);
    let (compare_head, drift) = if remote_drifts {
        super::test_support::git(
            &["commit", "-q", "--allow-empty", "-m", "Remote drift"],
            &repo,
        );
        let advanced = git_capture(&["rev-parse", "HEAD"], &repo);
        super::test_support::git(&["push", "origin", "HEAD:refs/heads/advanced"], &repo);
        super::test_support::git(&["reset", "--hard", &head], &repo);
        let drift = format!(
            "git --git-dir='{}' update-ref refs/heads/feature/test {advanced} || exit 8",
            remote.display()
        );
        (advanced, drift)
    } else {
        (head, String::new())
    };
    let raced = if race == BranchRace::None {
        String::new()
    } else {
        super::test_support::git(&["commit", "-q", "--allow-empty", "-m", "Raced"], &repo);
        let raced = git_capture(&["rev-parse", "HEAD"], &repo);
        super::test_support::git(&["push", "origin", "HEAD:refs/heads/raced"], &repo);
        super::test_support::git(&["reset", "--hard", &compare_head], &repo);
        raced
    };
    let move_branch = format!(
        "git --git-dir='{}' update-ref refs/heads/feature/test {raced} || exit 8",
        remote.display()
    );
    let (after_compare, during_create) = match race {
        BranchRace::None => (String::new(), String::new()),
        BranchRace::BeforeCreate => (move_branch, String::new()),
        BranchRace::DuringCreate | BranchRace::DuringCreateCloseFails => {
            (String::new(), move_branch)
        }
    };
    // A readable, clean carried-commit answer, so the race alone decides the
    // outcome; without a race the guard stays unreadable.
    let guard_case = if race == BranchRace::None {
        String::new()
    } else {
        format!(
            "'api repos/o/r/compare/main...{compare_head}?per_page=100&page=1')\n        {after_compare}\n        printf '%s' '{{\"total\":0,\"shas\":[]}}' ;;"
        )
    };
    let guard_case = guard_case.as_str();
    let view_head = if matches!(
        race,
        BranchRace::DuringCreate | BranchRace::DuringCreateCloseFails
    ) {
        raced.clone()
    } else {
        compare_head.clone()
    };
    fake_pr_origin(&repo, &remote, &temp.path().join("fake-ssh"));
    let compare = temp.path().join("compare.json");
    if let Some(files) = files {
        std::fs::write(&compare, serde_json::json!({"files": files}).to_string())
            .expect("compare fixture");
    }
    let gh = temp.path().join("gh");
    fake_gh(
        &gh,
        &format!(
            r#"
case "$1 $2" in
    'api -H')
        # The implicit-stack preflight reads the base's approval policy: an
        # empty config is a repository that does not require approval.
        case "$4" in
            'repos/o/r/contents/.shipyard/config.toml?ref=main') printf '%s' '{base_policy_toml}'; exit 0 ;;
            *) echo "unexpected gh args: $@" >&2; exit 2 ;;
        esac ;;
    'api repos/o/r/compare/main...{compare_head}?per_page=1&page=1')
        test "$(git --git-dir='{remote}' rev-parse refs/heads/feature/test)" = '{compare_head}' || exit 9
        cat '{compare}' ;;
    {guard_case}
    'pr list')
        if git --git-dir='{remote}' rev-parse --verify refs/heads/feature/test >/dev/null 2>&1; then
            :
            {drift}
        fi
        echo '[]' ;;
    'pr create')
        touch '{created}'
        {during_create}
        echo 'https://github.com/o/r/pull/88' ;;
    'pr close')
        if [ '{close_fails}' = 'true' ]; then echo 'close failed' >&2; exit 7; fi
        touch '{created}.closed' ;;
    'pr ready')
        true ;;
    'pr view')
        if [ -e '{created}.closed' ]; then echo '{closed_snapshot}'; else echo '{snapshot}'; fi ;;
    *) echo "unexpected gh args: $@" >&2; exit 2 ;;
esac
"#,
            remote = remote.display(),
            created = created.display(),
            compare = compare.display(),
            close_fails = race == BranchRace::DuringCreateCloseFails,
            base_policy_toml = base_policy_toml,
            snapshot = serde_json::json!({
                "number": 88, "url": "https://github.com/o/r/pull/88",
                "title": "New PR", "state": "OPEN", "isDraft": true, "headRefName": "feature/test",
                "headRefOid": view_head, "baseRefName": "main",
            }),
            closed_snapshot = serde_json::json!({
                "number": 88, "url": "https://github.com/o/r/pull/88",
                "title": "New PR", "state": "CLOSED", "headRefName": "feature/test",
                "headRefOid": view_head, "baseRefName": "main",
            }),
        ),
    );
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    let gh_auth_toml = format!(
        "[github.auth]\nambient_gh_binary = {}\n",
        toml::Value::String(gh.to_string_lossy().into_owned())
    );
    let config_toml = format!(
        "{}\n{gh_auth_toml}",
        OPT_IN_MAC.replace("default = false", "")
    );
    if through_pr_command {
        // Drive the real CLI dispatcher: flags are parsed by clap, mapped by
        // `handle_pr_variant`, handed to `pr_command`, then to `ship_command`.
        // `gh` resolves from the repository's own config, which also opts out
        // of the Python PR gates.
        let project = repo.join(".shipyard");
        std::fs::create_dir_all(&project).expect("project dir");
        std::fs::write(
            project.join("config.toml"),
            format!(
                "{}\n[validation]\npr_gates = false\n{project_extra_toml}",
                OPT_IN_MAC.replace("default = false", "")
            ),
        )
        .expect("project config");
        // A tracked layer may not set github.auth; the untracked overlay may.
        let local = repo.join(".shipyard-dev.local");
        std::fs::create_dir_all(&local).expect("local dir");
        // Any `gh` call that does not use the injected fake is refused, not run.
        std::fs::write(
            local.join("config.toml"),
            crate::test_support::refusing_gh_config(),
        )
        .expect("local config");
        std::fs::write(
            repo.join(".git/info/exclude"),
            ".shipyard/\n.shipyard-dev.local/\n",
        )
        .expect("exclude");
        let command = {
            use crate::app::cli::Cli;
            Cli::try_parse_from(
                [
                    "shipyard",
                    "pr",
                    "--skip-target",
                    "mac",
                    "--skip-landability",
                ]
                .into_iter()
                .chain(refusal_flags.iter().copied()),
            )
            .expect("parse pr flags")
            .command
        };
        crate::app::pr_cmd::TEST_HANDOFF_GH.with(|slot| *slot.borrow_mut() = Some(gh));
        let code = crate::app::handle_pr_variant(
            command,
            RuntimeMode::Isolated,
            &repo,
            &paths,
            json,
            stdout,
        );
        crate::app::pr_cmd::TEST_HANDOFF_GH.with(|slot| *slot.borrow_mut() = None);
        return (code, created.is_file());
    }
    let config = config_from(temp.path(), &config_toml);
    let mut args = ship_args(None, Some(gh));
    args.skip_targets = vec!["mac".to_owned()];
    args.invocation = fixture_pr_invocation(refusal_flags);
    args.merge_result = None;
    args.leave_unarmed = true;
    let code = ship_command(args, &config, &repo, &paths, json, stdout);
    (code, created.is_file())
}

#[cfg(unix)]
fn fixture_pr_invocation(refusal_flags: &[&str]) -> ShipInvocation {
    use crate::app::cli::{Cli, Command};

    let cli = Cli::try_parse_from(
        ["shipyard", "pr"]
            .into_iter()
            .chain(refusal_flags.iter().copied()),
    )
    .expect("parse fixture flags");
    let Command::Pr {
        refuse_no_patch,
        refuse_oversize,
        ..
    } = cli.command
    else {
        panic!("expected the pr command");
    };
    ShipInvocation::PrCommand {
        refuse_no_patch,
        refuse_oversize,
    }
}

#[cfg(unix)]
fn compare_patch_fixture() -> Vec<serde_json::Value> {
    serde_json::from_str(r#"[
        {"filename":"ledger.tsv","status":"added","changes":2167,"additions":2167,"deletions":0},
        {"filename":"sound.wav","status":"modified","changes":0,"additions":0,"deletions":0},
        {"filename":"removed.tsv","status":"removed","changes":9,"additions":0,"deletions":9},
        {"filename":"normal.txt","status":"modified","changes":2,"additions":1,"deletions":1,"patch":"@@ -1 +1 @@\n-old\n+new"},
        {"filename":"new.png","status":"added","changes":0,"additions":0,"deletions":0,"patch":null}
    ]"#).expect("fixture JSON")
}

#[test]
#[cfg(unix)]
fn pr_patch_check_leases_protected_stdout_for_warning_and_refusal() {
    use crate::writer_domain_lease::{
        PROTECTED_STDIO_PATH_ENV, is_current_protected_path, thread_lease_depth,
    };
    use std::io::{self, Write};

    #[derive(Default)]
    struct WarningProbe(usize);

    impl Write for WarningProbe {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }

        fn write_fmt(&mut self, args: std::fmt::Arguments<'_>) -> io::Result<()> {
            if args
                .to_string()
                .contains("GitHub returns no per-file patch")
            {
                assert!(
                    thread_lease_depth() > 0,
                    "protected stdout warning lacked the writer lease"
                );
                self.0 += 1;
            }
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct EnvelopeProbe(Vec<u8>);

    impl Write for EnvelopeProbe {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            assert!(
                thread_lease_depth() > 0,
                "protected stdout JSON lacked the writer lease"
            );
            self.0.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            assert!(
                thread_lease_depth() > 0,
                "protected stdout flush lacked the writer lease"
            );
            Ok(())
        }
    }

    const CHILD: &str = "SHIPYARD_TEST_PROTECTED_PATCH_STDOUT";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().expect("test home");
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args(["--exact", "app::ship_cmd::opt_in_target_tests::pr_patch_check_leases_protected_stdout_for_warning_and_refusal"])
            .env(CHILD, "1")
            .env("SHIPYARD_TEST_HOME", home.path())
            .env(PROTECTED_STDIO_PATH_ENV, home.path().join(".shipyard/pr.log"))
            .output()
            .expect("run test with protected stdout marker");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }

    let path = std::env::var_os(PROTECTED_STDIO_PATH_ENV).expect("protected path");
    assert!(is_current_protected_path(std::path::Path::new(&path)).expect("classify path"));
    let mut stdout = WarningProbe::default();
    let (code, created) = run_pr_patch_check_with_output(
        Some(compare_patch_fixture()),
        &[],
        false,
        false,
        &mut stdout,
    );
    assert_eq!(code.expect("create with warning"), ExitCode::SUCCESS);
    assert!(created);
    assert_eq!(stdout.0, 1, "expected a missing-patch warning");

    let mut stdout = EnvelopeProbe::default();
    let (code, created) = run_pr_patch_check_with_output(
        Some(compare_patch_fixture()),
        &["--refuse-no-patch"],
        true,
        false,
        &mut stdout,
    );
    assert_eq!(code.expect_err("strict patch check must refuse").code, 2);
    assert!(!created);
    let envelope: serde_json::Value = serde_json::from_slice(&stdout.0).expect("JSON stdout");
    assert_eq!(envelope["status"], "refused-no-patch");
    assert_eq!(thread_lease_depth(), 0);
}

#[test]
#[cfg(unix)]
fn pr_patch_check_warns_and_creates_by_default() {
    let (code, created, output) =
        run_pr_patch_check(Some(compare_patch_fixture()), &[], false, false);
    assert_eq!(code.expect("create with warning"), ExitCode::SUCCESS);
    assert!(created);
    assert!(output.contains("ledger.tsv\" (+2167/-0)"), "{output}");
    assert!(
        output.contains("usually blocks the fleet reviewer"),
        "{output}"
    );
    assert_eq!(
        output.matches("GitHub returns no per-file patch").count(),
        1
    );

    let (code, created, output) =
        run_pr_patch_check(Some(compare_patch_fixture()), &[], true, false);
    assert_eq!(code.expect("create with JSON findings"), ExitCode::SUCCESS);
    assert!(created);
    let output: serde_json::Value = serde_json::from_str(&output).expect("JSON output");
    assert_eq!(output["validation"], "deferred");
    assert_eq!(output["no_patch_check_complete"], true);
    assert_eq!(
        output["no_patch_files"],
        serde_json::json!([{"filename":"ledger.tsv","additions":2167,"deletions":0}]),
    );
}

#[test]
#[cfg(unix)]
fn pr_patch_check_refuses_and_lists_only_the_text_file_in_json() {
    let (code, created, output) = run_pr_patch_check(
        Some(compare_patch_fixture()),
        &["--refuse-no-patch"],
        true,
        false,
    );
    assert_eq!(code.expect_err("strict patch check must refuse").code, 2);
    assert!(!created, "the PR create call must never happen");
    let output: serde_json::Value = serde_json::from_str(&output).expect("JSON output");
    assert_eq!(output["status"], "refused-no-patch");
    assert_eq!(output["no_patch_check_complete"], true);
    assert_eq!(
        output["no_patch_files"],
        serde_json::json!([{"filename":"ledger.tsv","additions":2167,"deletions":0}]),
    );
}

#[cfg(unix)]
fn compare_size_fixture(
    file_count: usize,
    additions: u64,
    deletions: u64,
) -> Vec<serde_json::Value> {
    (0..file_count)
        .map(|i| {
            let (additions, deletions) = if i < 2 {
                (additions, deletions)
            } else {
                (1, 0)
            };
            serde_json::json!({
                "filename": format!("file-{i}.txt"),
                "status": "modified",
                "changes": additions + deletions,
                "additions": additions,
                "deletions": deletions,
                "patch": "@@ -1 +1 @@\n-old\n+new"
            })
        })
        .collect()
}

#[test]
#[cfg(unix)]
fn pr_patch_check_warns_above_the_line_limit() {
    let files = compare_size_fixture(2, 1_005, 996);
    let (code, created, output) = run_pr_patch_check(Some(files), &[], false, false);
    assert_eq!(code.expect("create with a warning"), ExitCode::SUCCESS);
    assert!(created);
    assert!(
        output.contains("4002 changed lines, above the fleet reviewer limit of 4000"),
        "{output}"
    );
    assert!(
        output.contains("under about 2,500 changed lines"),
        "{output}"
    );
}

/// The implicit-stack guard runs in `ship`, once the head is pushed and before
/// the pull request exists. On a repository that requires head approval, a
/// guard that cannot read what it needs refuses: the branch is on origin, no
/// pull request was created.
#[test]
#[cfg(unix)]
fn the_implicit_stack_guard_refuses_after_the_push_and_before_creation_when_it_cannot_read() {
    let mut stdout = Vec::new();
    let (code, created) = run_pr_patch_check_inner(
        Some(compare_patch_fixture()),
        &[],
        true,
        false,
        false,
        "[auto_merge]\narm_requires_head_approval = true\nreviewer_identities = [\"someone\"]\n",
        "",
        BranchRace::None,
        &mut stdout,
    );
    let error = code.expect_err("an unreadable guard refuses");
    assert_eq!(error.code, 2);
    assert!(
        error.message.contains("carried_commits_unreadable"),
        "{}",
        error.message
    );
    assert!(error.message.contains("No pull request was created"));
    assert!(!created, "the PR create call must never happen");
}

/// A force-push landing after the carried-commit guard read its compare but
/// before creation must not let the new head through: nothing is created.
#[test]
#[cfg(unix)]
fn a_branch_moved_after_the_guard_creates_no_pull_request() {
    run_on_large_stack(a_branch_moved_after_the_guard_creates_no_pull_request_impl);
}

#[cfg(unix)]
fn a_branch_moved_after_the_guard_creates_no_pull_request_impl() {
    let mut stdout = Vec::new();
    let (code, created) = run_pr_patch_check_inner(
        Some(compare_patch_fixture()),
        &[],
        true,
        false,
        false,
        "[auto_merge]\narm_requires_head_approval = true\nreviewer_identities = [\"someone\"]\n",
        "",
        BranchRace::BeforeCreate,
        &mut stdout,
    );
    let error = code.expect_err("a moved branch refuses");
    assert_eq!(error.code, 2);
    assert!(error.message.contains("moved from"), "{}", error.message);
    assert!(error.message.contains("No pull request was created"));
    assert!(!created, "the PR create call must never happen");
}

/// A force-push landing while creation runs is caught by the created PR's own
/// head, and that PR is closed rather than left to carry an unchecked head.
#[test]
#[cfg(unix)]
fn a_branch_moved_during_creation_closes_the_created_pull_request() {
    run_on_large_stack(a_branch_moved_during_creation_closes_the_created_pull_request_impl);
}

#[cfg(unix)]
fn a_branch_moved_during_creation_closes_the_created_pull_request_impl() {
    let mut stdout = Vec::new();
    let (code, created) = run_pr_patch_check_inner(
        Some(compare_patch_fixture()),
        &[],
        true,
        false,
        false,
        "[auto_merge]\narm_requires_head_approval = true\nreviewer_identities = [\"someone\"]\n",
        "",
        BranchRace::DuringCreate,
        &mut stdout,
    );
    let error = code.expect_err("a head that differs from the checked one refuses");
    assert_eq!(error.code, 2);
    assert!(
        error.message.contains("not the checked"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("it has been closed"),
        "{}",
        error.message
    );
    assert!(
        created,
        "creation ran, so the close is what protects the head"
    );
}

#[test]
#[cfg(unix)]
fn a_close_failure_retries_rechecks_drafts_and_reports_the_open_pull_request() {
    run_on_large_stack(
        a_close_failure_retries_rechecks_drafts_and_reports_the_open_pull_request_impl,
    );
}

#[cfg(unix)]
fn a_close_failure_retries_rechecks_drafts_and_reports_the_open_pull_request_impl() {
    let mut stdout = Vec::new();
    let (code, created) = run_pr_patch_check_inner(
        Some(compare_patch_fixture()),
        &[],
        true,
        false,
        false,
        "[auto_merge]\narm_requires_head_approval = true\nreviewer_identities = [\"someone\"]\n",
        "",
        BranchRace::DuringCreateCloseFails,
        &mut stdout,
    );
    let error = code.expect_err("an open unchecked PR must fail loudly");
    assert!(created);
    assert!(error.message.contains("https://github.com/o/r/pull/88"));
    assert!(
        error.message.contains("3 close attempts"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("state re-check"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("draft fence applied"),
        "{}",
        error.message
    );
    assert!(error.message.contains("remains open"), "{}", error.message);
    assert!(
        error.message.contains("must be closed by hand"),
        "{}",
        error.message
    );
}

#[test]
#[cfg(unix)]
fn a_gh_that_cannot_start_still_runs_every_close_retry_and_the_fence() {
    let temp = tempfile::tempdir().expect("tempdir");
    let config = config_from(temp.path(), "");
    let missing_gh = temp.path().join("no-such-gh");
    let info = crate::pr::PrInfo {
        number: 88,
        url: "https://github.com/o/r/pull/88".to_owned(),
        title: "t".to_owned(),
        state: "OPEN".to_owned(),
        branch: "b".to_owned(),
        base: "main".to_owned(),
    };
    let error = crate::pr::quarantine_unchecked_pr(
        &config,
        temp.path(),
        Some(&missing_gh),
        &info,
        "unchecked head",
    )
    .expect_err("a PR that cannot be closed or fenced must fail loudly");
    let message = error.to_string();
    assert!(message.contains("3 close attempts"), "{message}");
    assert!(message.contains("draft fence failed"), "{message}");
    assert!(message.contains("must be closed by hand"), "{message}");
}

#[test]
#[cfg(unix)]
fn a_draft_request_that_leaves_the_pr_ready_for_review_is_reported_as_a_failed_fence() {
    let temp = tempfile::tempdir().expect("tempdir");
    let config = config_from(temp.path(), "");
    let gh = temp.path().join("gh");
    fake_gh(
        &gh,
        r#"
if [ "$1" = "pr" ] && [ "$2" = "close" ]; then echo 'close failed' >&2; exit 7; fi
if [ "$1" = "pr" ] && [ "$2" = "ready" ]; then exit 0; fi
if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  echo '{"number":88,"url":"https://github.com/o/r/pull/88","title":"t","state":"OPEN","isDraft":false,"headRefName":"b","headRefOid":"abc","baseRefName":"main"}'
  exit 0
fi
exit 2
"#,
    );
    let info = crate::pr::PrInfo {
        number: 88,
        url: "https://github.com/o/r/pull/88".to_owned(),
        title: "t".to_owned(),
        state: "OPEN".to_owned(),
        branch: "b".to_owned(),
        base: "main".to_owned(),
    };
    let error = crate::pr::quarantine_unchecked_pr(&config, temp.path(), Some(&gh), &info, "r")
        .expect_err("an unfenced open PR must fail loudly");
    let message = error.to_string();
    assert!(message.contains("draft fence failed"), "{message}");
    assert!(
        message.contains("still reads ready for review"),
        "{message}"
    );
}

#[test]
#[cfg(unix)]
fn a_close_that_exits_zero_but_leaves_the_pr_open_is_not_reported_as_fenced() {
    let temp = tempfile::tempdir().expect("tempdir");
    let config = config_from(temp.path(), "");
    let gh = temp.path().join("gh");
    fake_gh(
        &gh,
        r#"
if [ "$1" = "pr" ] && [ "$2" = "close" ]; then exit 0; fi
if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  echo '{"number":88,"url":"https://github.com/o/r/pull/88","title":"t","state":"OPEN","headRefName":"b","headRefOid":"abc","baseRefName":"main"}'
  exit 0
fi
if [ "$1" = "pr" ] && [ "$2" = "ready" ]; then exit 0; fi
exit 2
"#,
    );
    let info = crate::pr::PrInfo {
        number: 88,
        url: "https://github.com/o/r/pull/88".to_owned(),
        title: "t".to_owned(),
        state: "OPEN".to_owned(),
        branch: "b".to_owned(),
        base: "main".to_owned(),
    };
    let error = crate::pr::quarantine_unchecked_pr(&config, temp.path(), Some(&gh), &info, "r")
        .expect_err("a PR that still reads OPEN must not count as closed");
    let message = error.to_string();
    assert!(message.contains("still reads OPEN"), "{message}");
    assert!(message.contains("must be closed by hand"), "{message}");
}

/// A test worker has a 2 MiB stack and a debug-build clap parse needs more, so
/// a test outside `cli` only parses when it reaches `Cli`'s own wrapper.
#[test]
fn a_cli_parse_from_another_module_runs_on_the_large_stack() {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            use crate::app::cli::Cli;
            #[allow(unused_imports)]
            use clap::Parser;
            Cli::try_parse_from(["shipyard", "pr", "--skip-target", "mac"])
                .expect("the pr flags parse");
        })
        .expect("small test stack")
        .join()
        .expect("the parse must not overflow a small stack");
}

#[cfg(unix)]
fn run_on_large_stack(test: fn()) {
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(test)
        .expect("large test stack")
        .join()
        .expect("race test completed");
}

/// Control: with approval not required, the same flow creates the pull request.
#[test]
#[cfg(unix)]
fn the_implicit_stack_guard_admits_a_repository_without_required_approval() {
    let (code, created, _) = run_pr_patch_check(Some(compare_patch_fixture()), &[], false, false);
    assert_eq!(code.expect("admitted"), ExitCode::SUCCESS);
    assert!(created);
}

#[test]
#[cfg(unix)]
fn pr_patch_check_warns_above_the_file_limit() {
    let files = compare_size_fixture(151, 1, 0);
    let (code, created, output) = run_pr_patch_check(Some(files), &[], false, false);
    assert_eq!(code.expect("create with a warning"), ExitCode::SUCCESS);
    assert!(created);
    assert!(
        output.contains("151 changed files, above the fleet reviewer limit of 150"),
        "{output}"
    );
}

#[test]
#[cfg(unix)]
fn pr_patch_check_refuses_oversize_before_creation() {
    let files = compare_size_fixture(151, 1_005, 996);
    let (code, created, output) =
        run_pr_patch_check(Some(files), &["--refuse-oversize"], true, false);
    let error = code.expect_err("strict size check must refuse");
    assert_eq!(error.code, 2);
    assert!(error.message.contains("--refuse-oversize"));
    assert!(!created, "the PR create call must never happen");
    let output: serde_json::Value = serde_json::from_str(&output).expect("JSON output");
    assert_eq!(output["status"], "refused-oversize");
    assert_eq!(
        output["review_limits_exceeded"],
        serde_json::json!([
            {"unit": "changed lines", "actual": 4151, "limit": 4000},
            {"unit": "changed files", "actual": 151, "limit": 150}
        ]),
    );
}

#[test]
#[cfg(unix)]
fn pr_patch_check_refuses_oversize_on_either_limit_alone() {
    // Lines only: 4,001 lines in 2 files.
    let (code, created, output) = run_pr_patch_check(
        Some(compare_size_fixture(2, 2_000, 1)),
        &["--refuse-oversize"],
        true,
        false,
    );
    assert_eq!(code.expect_err("line overage must refuse").code, 2);
    assert!(!created);
    let output: serde_json::Value = serde_json::from_str(&output).expect("JSON output");
    assert_eq!(output["status"], "refused-oversize");
    assert_eq!(
        output["review_limits_exceeded"].as_array().unwrap().len(),
        1
    );
    assert_eq!(output["review_limits_exceeded"][0]["unit"], "changed lines");

    // Files only: 151 files, 151 lines.
    let (code, created, output) = run_pr_patch_check(
        Some(compare_size_fixture(151, 1, 0)),
        &["--refuse-oversize"],
        true,
        false,
    );
    assert_eq!(code.expect_err("file overage must refuse").code, 2);
    assert!(!created);
    let output: serde_json::Value = serde_json::from_str(&output).expect("JSON output");
    assert_eq!(output["status"], "refused-oversize");
    assert_eq!(
        output["review_limits_exceeded"].as_array().unwrap().len(),
        1
    );
    assert_eq!(output["review_limits_exceeded"][0]["unit"], "changed files");
}

#[test]
#[cfg(unix)]
fn shipyard_pr_cli_refuses_oversize_on_either_limit_alone_before_creating() {
    for (files, unit) in [
        (compare_size_fixture(2, 2_000, 1), "changed lines"),
        (compare_size_fixture(151, 1, 0), "changed files"),
    ] {
        let (code, created, output) =
            run_pr_patch_check_through_pr_command(Some(files), &["--refuse-oversize"]);
        assert_eq!(
            code.expect_err("the CLI flag must reach the refusal").code,
            2,
            "{output}"
        );
        assert!(!created, "no PR may be created: {output}");
        assert!(output.contains(unit), "{output}");
    }
    // Without the flag the same oversize PR is created: the refusal is the flag's doing.
    let (code, created, _) =
        run_pr_patch_check_through_pr_command(Some(compare_size_fixture(151, 1, 0)), &[]);
    assert_eq!(code.expect("warn only"), ExitCode::SUCCESS);
    assert!(created);
}

#[test]
#[cfg(unix)]
fn shipyard_pr_cli_refuses_a_file_without_a_patch_before_creating() {
    let (code, created, output) = run_pr_patch_check_through_pr_command(
        Some(compare_patch_fixture()),
        &["--refuse-no-patch"],
    );
    assert_eq!(
        code.expect_err("the CLI flag must reach the refusal").code,
        2,
        "{output}"
    );
    assert!(!created, "no PR may be created: {output}");
    let output: serde_json::Value = serde_json::from_str(&output).expect("JSON output");
    assert_eq!(output["status"], "refused-no-patch");
    // Without the flag the same PR is created: the refusal is the flag's doing.
    let (code, created, _) =
        run_pr_patch_check_through_pr_command(Some(compare_patch_fixture()), &[]);
    assert_eq!(code.expect("warn only"), ExitCode::SUCCESS);
    assert!(created);
}

#[test]
#[cfg(unix)]
fn pr_patch_check_refuses_oversize_when_the_size_is_unverified() {
    // Compare unavailable.
    let (code, created, output) = run_pr_patch_check(None, &["--refuse-oversize"], true, false);
    assert_eq!(code.expect_err("unverified size must refuse").code, 2);
    assert!(!created);
    let output: serde_json::Value = serde_json::from_str(&output).expect("JSON output");
    assert_eq!(output["status"], "refused-oversize-unverified");
    assert_eq!(output["size_check_complete"], false);

    // A row without line counts.
    let files = vec![serde_json::json!({
        "filename":"unknown.txt","status":"modified","patch":"@@ -1 +1 @@\n-a\n+b"
    })];
    let (code, created, output) =
        run_pr_patch_check(Some(files.clone()), &["--refuse-oversize"], true, false);
    assert_eq!(code.expect_err("missing counts must refuse").code, 2);
    assert!(!created);
    let output: serde_json::Value = serde_json::from_str(&output).expect("JSON output");
    assert_eq!(output["status"], "refused-oversize-unverified");

    // Without the flag the PR is still created.
    let (code, created, _) = run_pr_patch_check(Some(files), &[], false, false);
    assert_eq!(code.expect("warn only"), ExitCode::SUCCESS);
    assert!(created);
}

#[test]
#[cfg(unix)]
fn pr_patch_check_allows_both_exact_limits_without_warning() {
    let files = compare_size_fixture(150, 1_000, 926);
    let (code, created, output) =
        run_pr_patch_check(Some(files), &["--refuse-oversize"], false, false);
    assert_eq!(code.expect("create at both limits"), ExitCode::SUCCESS);
    assert!(created);
    assert!(!output.contains("fleet reviewer limit"), "{output}");
}

#[test]
#[cfg(unix)]
fn pr_patch_check_reports_the_compare_file_cap() {
    let files = (0..300)
        .map(|i| {
            serde_json::json!({
                "filename":format!("file-{i}.txt"),"status":"added",
                "changes":1,"additions":1,"deletions":0,"patch":"+content"
            })
        })
        .collect();
    let (code, created, output) =
        run_pr_patch_check(Some(files), &["--refuse-no-patch"], false, false);
    assert_eq!(
        code.expect("create with partial coverage"),
        ExitCode::SUCCESS
    );
    assert!(created);
    assert!(
        output.contains("could not see all changed files"),
        "{output}"
    );
}

#[test]
#[cfg(unix)]
fn pr_patch_check_reports_partial_coverage_for_unclassifiable_rows() {
    let files = vec![serde_json::json!({
        "filename":"unknown.txt","status":"modified","additions":2,"deletions":0
    })];
    let (code, created, output) =
        run_pr_patch_check(Some(files.clone()), &["--refuse-no-patch"], true, false);
    assert_eq!(
        code.expect("create with partial coverage"),
        ExitCode::SUCCESS
    );
    assert!(created);
    let output: serde_json::Value = serde_json::from_str(&output).expect("JSON output");
    assert_eq!(output["no_patch_check_complete"], false);
    assert_eq!(output["no_patch_files"], serde_json::json!([]));

    let (_, _, output) = run_pr_patch_check(Some(files), &["--refuse-no-patch"], false, false);
    assert!(
        output.contains("patch check has partial coverage"),
        "{output}"
    );
}

#[test]
#[cfg(unix)]
fn pr_patch_check_uses_the_remote_head_after_push() {
    let (code, created, output) = run_pr_patch_check(
        Some(compare_patch_fixture()),
        &["--refuse-no-patch"],
        false,
        true,
    );
    assert_eq!(code.expect_err("advanced head has a missing patch").code, 2);
    assert!(!created);
    assert!(
        output.contains("checking per-file patches at that head"),
        "{output}"
    );
    assert!(output.contains("ledger.tsv"), "{output}");

    let (code, created, output) = run_pr_patch_check(Some(Vec::new()), &[], false, true);
    let error = code.expect_err("advanced head needs fresh preflight before PR creation");
    assert!(error.message.contains("pushed head changed"), "{output}");
    assert!(!created);
}

#[test]
#[cfg(unix)]
fn pr_patch_check_read_error_warns_and_creates_even_with_refusal_enabled() {
    let (code, created, output) = run_pr_patch_check(None, &["--refuse-no-patch"], false, false);
    assert_eq!(code.expect("create after read failure"), ExitCode::SUCCESS);
    assert!(created);
    assert!(
        output.contains("could not check GitHub per-file patches"),
        "{output}"
    );
}

#[test]
#[cfg(unix)]
#[allow(clippy::too_many_lines)] // one scripted gh plus the whole ship flow
fn pr_skipping_its_only_target_opens_and_records_deferred_validation() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let remote = temp.path().join("remote.git");
    seed_repo_with_local_origin(&repo, &remote);
    let head = git_capture(&["rev-parse", "HEAD"], &repo);
    fake_pr_origin(&repo, &remote, &temp.path().join("fake-ssh"));
    let gh = temp.path().join("gh");
    fake_gh(
        &gh,
        &format!(
            r#"
case "$1 $2" in
    'api -H')
        # The implicit-stack guard reads the base's approval policy: an empty
        # config is a repository that does not require approval.
        case "$4" in
            'repos/o/r/contents/.shipyard/config.toml?ref=main') exit 0 ;;
            *) echo "unexpected gh args: $@" >&2; exit 2 ;;
        esac ;;
    'api repos/o/r/compare/main...{head}?per_page=1&page=1')
        echo '{{"files":[]}}' ;;
    'pr list')
        if [ -f '{created}' ]; then
            echo '[{snapshot}]'
        else
            echo '[]'
        fi ;;
    'pr create')
        git --git-dir='{remote}' rev-parse --verify refs/heads/feature/test >/dev/null || exit 3
        if [ -f '{created}' ]; then exit 4; fi
        touch '{created}'
        echo 'https://github.com/o/r/pull/88' ;;
    'pr view')
        test -f '{created}' || exit 5
        echo '{snapshot}' ;;
    *) echo "unexpected gh args: $@" >&2; exit 2 ;;
esac
"#,
            created = temp.path().join("created").display(),
            remote = remote.display(),
            snapshot = serde_json::json!({
                "number": 88, "url": "https://github.com/o/r/pull/88",
                "title": "New PR", "state": "OPEN", "isDraft": true, "headRefName": "feature/test",
                "headRefOid": head, "baseRefName": "main",
            }),
        ),
    );
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    let config = config_from(
        temp.path(),
        &format!(
            "{}\n[github.auth]\nambient_gh_binary = {}\n",
            OPT_IN_MAC.replace("default = false", ""),
            toml::Value::String(gh.to_string_lossy().into_owned())
        ),
    );
    let run = || {
        let mut args = ship_args(None, Some(gh.clone()));
        args.skip_targets = vec!["mac".to_owned()];
        args.invocation = fixture_pr_invocation(&[]);
        args.foreground = false;
        args.merge_result = None;
        args.arm_auto_merge = crate::app::cli::ArmRequest::Default;
        let mut stdout = Vec::new();
        let code = ship_command(args, &config, &repo, &paths, true, &mut stdout)
            .expect("PR should open with deferred validation");
        assert_eq!(code, ExitCode::SUCCESS);
        serde_json::from_slice::<serde_json::Value>(&stdout).expect("JSON output")
    };

    let output = run();
    assert!(temp.path().join("created").is_file());
    assert_eq!(output["validation"], "deferred");
    assert_eq!(output["dispatch"], "shipyard ship --pr 88 --no-arm");
    let store =
        crate::ship_state::ShipStateStore::new(paths.state_dir.join("ship")).expect("store");
    let state = store.get_scoped("o/r", 88).expect("persisted ship state");
    assert_eq!(state.head_sha, head);
    let persisted = serde_json::to_value(&state).expect("serialize");
    assert_eq!(
        persisted["deferred_targets"]["mac"],
        "explicitly skipped with --skip-target"
    );
    assert!(state.dispatched_runs.is_empty());
    assert!(state.evidence_snapshot.is_empty());
    assert!(!paths.state_dir.join("queue.json").exists());
    assert_eq!(run()["validation"], "deferred");
    assert_eq!(store.get_scoped("o/r", 88).as_ref(), Some(&state));
    assert!(store.list_in_flight().is_empty());
    assert_eq!(crate::watch::ship_terminal_verdict(&state), None);

    let mut args = ship_args(Some(88), Some(gh.clone()));
    args.merge_result = None;
    args.leave_unarmed = true;
    let code = ship_command(args, &config, &repo, &paths, true, &mut Vec::new())
        .expect("dispatch deferred validation from the exact checkout");
    assert_eq!(code, ExitCode::SUCCESS);
    let validated = store.get_scoped("o/r", 88).expect("validated ship state");
    assert!(!validated.is_deferred());
    assert!(!validated.policy_signature.is_empty());
    assert_eq!(validated.evidence_snapshot["mac"], "pass");
    assert_eq!(run()["validation"], "already-tracked");
    assert_eq!(store.get_scoped("o/r", 88).as_ref(), Some(&validated));
}

#[test]
fn ship_skipping_the_only_default_target_exits_two_before_any_push() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    let mut args = ship_args(Some(42), None);
    let snapshot = temp.path().join("pr.json");
    let head = git_capture(&["rev-parse", "HEAD"], &repo);
    std::fs::write(
        &snapshot,
        serde_json::json!({"headRefName":"feature/test", "headRefOid":head,"baseRefName":"main"})
            .to_string(),
    )
    .unwrap();
    args.pr_snapshot_file = Some(snapshot);
    args.skip_targets = vec!["mac".to_owned()];
    let mut stdout = Vec::new();

    let error = ship_command(
        args,
        &config_from(temp.path(), DEFAULT_MAC_OPT_IN_LINUX),
        &repo,
        &paths,
        true,
        &mut stdout,
    )
    .expect_err("skip-empty stays an error");

    assert_eq!(error.code, 2);
    assert!(stdout.is_empty());
    assert!(!paths.state_dir.join("queue.json").exists());
}

#[test]
fn skipping_an_unrequested_opt_in_target_is_not_reported_as_a_gap() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    let head = git_capture(&["rev-parse", "HEAD"], &repo);
    let snapshot = temp.path().join("pr.json");
    std::fs::write(
        &snapshot,
        format!(r#"{{"headRefName":"feature/test","headRefOid":"{head}"}}"#),
    )
    .expect("write snapshot");
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    let run = |skip: &str| {
        let mut args = ship_args(Some(42), None);
        args.pr_snapshot_file = Some(snapshot.clone());
        args.skip_targets = vec![skip.to_owned()];
        let mut stdout = Vec::new();
        let config = format!(
            "{DEFAULT_MAC_OPT_IN_LINUX}\n[targets.extra]\nbackend = \"local\"\nplatform = \"linux-x64\"\n"
        );
        let _ = ship_command(
            args,
            &config_from(temp.path(), &config),
            &repo,
            &paths,
            false,
            &mut stdout,
        );
        String::from_utf8(stdout).expect("utf8")
    };

    let opt_in = run("linux");
    assert!(!opt_in.contains("deliberately skipped"), "{opt_in}");
    // Control: skipping a default target is still announced.
    let default = run("extra");
    assert!(
        default.contains("Target 'extra' deliberately skipped"),
        "{default}"
    );
}

#[test]
fn an_opt_in_target_is_never_a_shipyard_required_context() {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    seed_repo(&repo);
    std::fs::create_dir_all(repo.join(".github/workflows")).expect("workflows dir");
    std::fs::write(
        repo.join(".github/workflows/build.yml"),
        "name: build\non: pull_request\njobs:\n  macos:\n    runs-on: macos-15\n    steps:\n      - run: true\n",
    )
    .expect("workflow");
    super::test_support::git(&["add", "."], &repo);
    super::test_support::git(&["commit", "-q", "-m", "workflow"], &repo);
    let contexts = |default_line: &str| {
        let config = format!(
            "[merge]\nrequire_platforms = [\"macos\"]\n\n[targets.mac]\nbackend = \"local\"\nplatform = \"macos-arm64\"\nworkflow = \"build\"\n{default_line}\n"
        );
        crate::landability::gate::shipyard_required_contexts(
            &config_from(temp.path(), &config),
            &repo,
            "main",
        )
    };

    assert_eq!(
        contexts("")
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
        vec!["macos"],
        "control: a default target's workflow is a Shipyard-derived context"
    );
    assert!(contexts("default = false").is_empty());
}

#[test]
fn delegated_human_output_names_each_opt_in_target() {
    let mut out = Vec::new();
    super::render_required_checks_delegation(
        &config_from(std::path::Path::new("/nonexistent"), OPT_IN_MAC),
        88,
        &super::PrepushShadow::Disabled,
        None,
        &[],
        false,
        &mut out,
    )
    .expect("render");
    let text = String::from_utf8(out).expect("utf8");
    assert!(
        text.contains("  mac: opt-in, not run (GitHub required checks decide)"),
        "{text}"
    );
}

#[cfg(unix)]
fn delegated_prepush_shadow(shadow_on: bool) -> serde_json::Value {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let remote = temp.path().join("remote.git");
    seed_repo_with_local_origin(&repo, &remote);
    fake_pr_origin(&repo, &remote, &temp.path().join("ssh"));
    let gh = temp.path().join("gh");
    fake_gh(
        &gh,
        &format!(
            r#"
if [ "$1" = "pr" ] && [ "$2" = "list" ]; then
  head=$(git -C "{}" rev-parse HEAD)
  echo '[{{"number":88,"url":"https://github.com/o/r/pull/88","title":"Existing PR","state":"OPEN","headRefName":"feature/test","headRefOid":"'"$head"'","baseRefName":"main"}}]'
  exit 0
fi
echo "unexpected gh args: $@" >&2
exit 2
"#,
            repo.display()
        ),
    );
    std::fs::create_dir_all(temp.path().join("global")).expect("global dir");
    if shadow_on {
        std::fs::write(
            temp.path().join("global").join("config.toml"),
            "[changed_surface_prepush]\nmode = 'shadow_compare'\n",
        )
        .expect("trusted config");
    }
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(temp.path().join("global")),
        Some(temp.path().join("state")),
    );
    let mut config = config_from(temp.path(), OPT_IN_MAC);
    config.data.extend(
        crate::test_support::refusing_gh_config()
            .parse::<toml::Table>()
            .unwrap(),
    );
    let mut stdout = Vec::new();
    let code = ship_command(
        ship_args(None, Some(gh)),
        &config,
        &repo,
        &paths,
        true,
        &mut stdout,
    )
    .expect("ship command");
    assert_eq!(
        code,
        ExitCode::SUCCESS,
        "{}",
        String::from_utf8_lossy(&stdout)
    );
    assert!(!paths.state_dir.join("queue.json").exists());
    let output: serde_json::Value = serde_json::from_slice(&stdout).expect("json");
    assert_eq!(output["validation"], "delegated");
    output["prepush_shadow"].clone()
}

#[test]
#[cfg(unix)]
fn delegated_ship_still_attempts_the_prepush_shadow() {
    // The fake provider refuses the shadow observation; "declined" proves it was not gated off.
    assert_eq!(
        delegated_prepush_shadow(true),
        serde_json::json!({"planned": false, "reason": "declined"})
    );
    // Control: with no trusted shadow mode it is reported as disabled.
    assert_eq!(
        delegated_prepush_shadow(false),
        serde_json::json!({"planned": false, "reason": "disabled"})
    );
}

#[test]
fn prepush_shadow_lines_distinguish_planned_from_not_planned() {
    let planned = super::PrepushShadow::Planned {
        target: "mac".to_owned(),
        receipt_digest: "0123456789abcdef".to_owned(),
    };
    assert_eq!(
        planned.line(),
        "pre-push changed-surface shadow: planned for mac, not run (receipt 0123456789ab)"
    );
    assert_eq!(planned.to_json()["planned"], true);
    assert!(
        super::PrepushShadow::Declined
            .line()
            .contains("not planned (declined)")
    );
}

#[test]
fn prepush_policy_targets_include_opt_in_targets() {
    let temp = tempfile::tempdir().expect("tempdir");
    let targets = super::prepush_policy_targets(&config_from(temp.path(), OPT_IN_MAC))
        .expect("declared targets");
    assert_eq!(names(&targets), vec!["mac"]);
}

/// A required provenance hook that fails still ends the run, but the session
/// is already recorded as the owner.
#[test]
#[cfg(unix)]
fn a_failing_provenance_hook_still_leaves_the_owner_registered() {
    let mut stdout = Vec::new();
    let (code, created) = run_pr_patch_check_inner(
        None,
        &[],
        false,
        false,
        true,
        "",
        "\n[pr.provenance]\ncommand = [\"/bin/sh\", \"-c\", \"echo no-footer >&2; exit 7\"]\n",
        BranchRace::None,
        &mut stdout,
    );
    let output = String::from_utf8(stdout).expect("UTF-8");
    let error = code.expect_err("a required hook still fails the run");
    assert!(error.message.contains("exit 7"), "{}", error.message);
    assert!(error.message.contains("no-footer"), "{}", error.message);
    assert!(created, "{output}");
    assert!(output.contains("Owner of o/r#88"), "{output}");
}
