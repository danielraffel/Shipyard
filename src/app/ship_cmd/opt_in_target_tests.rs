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

fn ship_args(pr: Option<u64>, gh: Option<std::path::PathBuf>) -> ShipCommandArgs {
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
        body_append: None,
        stacked_on: None,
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
fn fake_pr_origin(repo: &std::path::Path, remote: &std::path::Path, ssh: &std::path::Path) {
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
#[derive(Clone, Copy, PartialEq, Eq)]
enum RemoteDrift {
    None,
    BeforeCompare,
    DuringCompare,
    DuringCreate,
    ExistingPr,
    NewPrRetargeted,
    ExistingWrongBase,
    MultipleBases,
    WrongPrUrl,
}

#[cfg(unix)]
fn run_pr_patch_check(
    files: Option<Vec<serde_json::Value>>,
    refuse_no_patch: bool,
    json: bool,
    drift_at: RemoteDrift,
) -> (Result<ExitCode, super::CliFailure>, bool, String) {
    let mut stdout = Vec::new();
    let (code, created) =
        run_pr_patch_check_with_output(files, refuse_no_patch, json, drift_at, &mut stdout);
    (code, created, String::from_utf8(stdout).expect("UTF-8"))
}

#[cfg(unix)]
fn run_pr_patch_check_with_output(
    files: Option<Vec<serde_json::Value>>,
    refuse_no_patch: bool,
    json: bool,
    drift_at: RemoteDrift,
    stdout: &mut impl std::io::Write,
) -> (Result<ExitCode, super::CliFailure>, bool) {
    let temp = tempfile::tempdir().expect("tempdir");
    let repo = temp.path().join("repo");
    let remote = temp.path().join("remote.git");
    seed_repo_with_local_origin(&repo, &remote);
    let head = git_capture(&["rev-parse", "HEAD"], &repo);
    let (advanced, drift) = remote_drift_fixture(&repo, &remote, &head, drift_at);
    fake_pr_origin(&repo, &remote, &temp.path().join("fake-ssh"));
    let gh = patch_check_github_stub(temp.path(), files, &head, &advanced, &drift, drift_at);
    let created = temp.path().join("created");
    let result = run_pr_patch_fixture(&repo, temp.path(), gh, refuse_no_patch, json, stdout);
    (result, created.is_file())
}

#[cfg(unix)]
fn patch_check_github_stub(
    root: &std::path::Path,
    files: Option<Vec<serde_json::Value>>,
    head: &str,
    advanced: &str,
    drift: &str,
    drift_at: RemoteDrift,
) -> std::path::PathBuf {
    let compare_head = if drift_at == RemoteDrift::BeforeCompare {
        advanced
    } else {
        head
    };
    let created_head = if matches!(
        drift_at,
        RemoteDrift::DuringCreate | RemoteDrift::ExistingPr
    ) {
        advanced
    } else {
        compare_head
    };
    let change_at = |at| if drift_at == at { drift } else { "" };
    let base = if matches!(
        drift_at,
        RemoteDrift::NewPrRetargeted | RemoteDrift::ExistingWrongBase | RemoteDrift::MultipleBases
    ) {
        "other"
    } else {
        "main"
    };
    let compare = root.join("compare.json");
    if let Some(files) = files {
        std::fs::write(&compare, serde_json::json!({"files": files}).to_string())
            .expect("compare fixture");
    }
    let gh = root.join("gh");
    let remote = root.join("remote.git");
    let created = root.join("created");
    fake_gh(
        &gh,
        &format!(
            r#"
case "$1 $2" in
    'api repos/o/r/compare/main...{compare_head}?per_page=1&page=1')
        test "$(git --git-dir='{remote}' rev-parse refs/heads/feature/test)" = '{compare_head}' || exit 9
        {during_compare}
        cat '{compare}' ;;
    'pr list')
        {before_compare}
        case "$*" in
            *'--base main'*) echo '{matching}' ;;
            *) echo '{listed}' ;;
        esac ;;
    'pr create')
        {during_create}
        touch '{created}'
        echo 'https://github.com/o/r/pull/88' ;;
    'pr view')
        case "$3" in
            90|*/pull/90) echo '{matching_snapshot}' ;;
            *) echo '{snapshot}' ;;
        esac ;;
    *) echo "unexpected gh args: $@" >&2; exit 2 ;;
esac
"#,
            listed = match drift_at {
                RemoteDrift::ExistingPr => listed_pr(head, "main", 88),
                RemoteDrift::MultipleBases | RemoteDrift::ExistingWrongBase =>
                    listed_pr(head, "other", 88),
                _ => "[]".to_owned(),
            },
            matching = if drift_at == RemoteDrift::MultipleBases {
                listed_pr(head, "main", 90)
            } else {
                "[]".to_owned()
            },
            matching_snapshot = serde_json::json!({
                "number": 90, "url": "https://github.com/o/r/pull/90",
                "title": "Matching base", "state": "OPEN", "headRefName": "feature/test",
                "headRefOid": head, "baseRefName": "main",
            }),
            before_compare = change_at(RemoteDrift::BeforeCompare),
            during_compare = change_at(RemoteDrift::DuringCompare),
            during_create = change_at(RemoteDrift::DuringCreate),
            remote = remote.display(),
            created = created.display(),
            compare = compare.display(),
            snapshot = serde_json::json!({
                "number": 88,
                "url": if drift_at == RemoteDrift::WrongPrUrl {"https://github.com/o/r/pull/89"} else {"https://github.com/o/r/pull/88"},
                "title": "New PR", "state": "OPEN", "headRefName": "feature/test",
                "headRefOid": created_head,
                "baseRefName": base,
            }),
        ),
    );
    gh
}

#[cfg(unix)]
fn listed_pr(head: &str, base: &str, number: u64) -> String {
    serde_json::json!([{
        "number": number, "url": format!("https://github.com/o/r/pull/{number}"),
        "title": "Existing PR", "state": "OPEN", "headRefName": "feature/test",
        "headRefOid": head, "baseRefName": base,
    }])
    .to_string()
}

#[cfg(unix)]
fn run_pr_patch_fixture(
    repo: &std::path::Path,
    root: &std::path::Path,
    gh: std::path::PathBuf,
    refuse_no_patch: bool,
    json: bool,
    stdout: &mut impl std::io::Write,
) -> Result<ExitCode, super::CliFailure> {
    let paths = RuntimePaths::current_with_overrides(
        RuntimeMode::Isolated,
        Some(root.join("global")),
        Some(root.join("state")),
    );
    let config = config_from(
        root,
        &format!(
            "{}\n[github.auth]\nambient_gh_binary = {}\n",
            OPT_IN_MAC.replace("default = false", ""),
            toml::Value::String(gh.to_string_lossy().into_owned())
        ),
    );
    let mut args = ship_args(None, Some(gh));
    args.skip_targets = vec!["mac".to_owned()];
    args.invocation = ShipInvocation::PrCommand { refuse_no_patch };
    args.merge_result = None;
    args.leave_unarmed = true;
    ship_command(args, &config, repo, &paths, json, stdout)
}

#[cfg(unix)]
fn remote_drift_fixture(
    repo: &std::path::Path,
    remote: &std::path::Path,
    head: &str,
    at: RemoteDrift,
) -> (String, String) {
    if !matches!(
        at,
        RemoteDrift::BeforeCompare
            | RemoteDrift::DuringCompare
            | RemoteDrift::DuringCreate
            | RemoteDrift::ExistingPr
    ) {
        return (head.to_owned(), String::new());
    }
    super::test_support::git(
        &["commit", "-q", "--allow-empty", "-m", "Remote drift"],
        repo,
    );
    let advanced = git_capture(&["rev-parse", "HEAD"], repo);
    super::test_support::git(&["push", "origin", "HEAD:refs/heads/advanced"], repo);
    super::test_support::git(&["reset", "--hard", head], repo);
    let drift = format!(
        "git --git-dir='{}' update-ref refs/heads/feature/test {advanced} || exit 8",
        remote.display()
    );
    (advanced, drift)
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
        false,
        false,
        RemoteDrift::None,
        &mut stdout,
    );
    assert_eq!(code.expect("create with warning"), ExitCode::SUCCESS);
    assert!(created);
    assert_eq!(stdout.0, 1, "expected a missing-patch warning");

    let mut stdout = EnvelopeProbe::default();
    let (code, created) = run_pr_patch_check_with_output(
        Some(compare_patch_fixture()),
        true,
        true,
        RemoteDrift::None,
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
    let (code, created, output) = run_pr_patch_check(
        Some(compare_patch_fixture()),
        false,
        false,
        RemoteDrift::None,
    );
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

    let (code, created, output) = run_pr_patch_check(
        Some(compare_patch_fixture()),
        false,
        true,
        RemoteDrift::None,
    );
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
    let (code, created, output) =
        run_pr_patch_check(Some(compare_patch_fixture()), true, true, RemoteDrift::None);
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
    let (code, created, output) = run_pr_patch_check(Some(files), true, false, RemoteDrift::None);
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
        run_pr_patch_check(Some(files.clone()), true, true, RemoteDrift::None);
    assert_eq!(
        code.expect("create with partial coverage"),
        ExitCode::SUCCESS
    );
    assert!(created);
    let output: serde_json::Value = serde_json::from_str(&output).expect("JSON output");
    assert_eq!(output["no_patch_check_complete"], false);
    assert_eq!(output["no_patch_files"], serde_json::json!([]));

    let (_, _, output) = run_pr_patch_check(Some(files), true, false, RemoteDrift::None);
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
        true,
        false,
        RemoteDrift::BeforeCompare,
    );
    assert_eq!(code.expect_err("advanced head has a missing patch").code, 2);
    assert!(!created);
    assert!(
        output.contains("checking per-file patches at that head"),
        "{output}"
    );
    assert!(output.contains("ledger.tsv"), "{output}");

    let (code, created, output) =
        run_pr_patch_check(Some(Vec::new()), false, false, RemoteDrift::BeforeCompare);
    let error = code.expect_err("advanced head needs fresh preflight before PR creation");
    assert!(error.message.contains("pushed head changed"), "{output}");
    assert!(!created);
}

#[test]
#[cfg(unix)]
fn pr_patch_check_refuses_creation_when_the_branch_moves_during_compare() {
    let (code, created, _) =
        run_pr_patch_check(Some(Vec::new()), false, false, RemoteDrift::DuringCompare);
    let error = code.expect_err("branch moved after Compare started");
    assert!(
        error.message.contains("moved before PR creation"),
        "{}",
        error.message
    );
    assert!(!created);
}

#[test]
#[cfg(unix)]
fn pr_patch_check_reports_the_created_pr_when_creation_returns_a_different_head() {
    let (code, created, _) =
        run_pr_patch_check(Some(Vec::new()), false, false, RemoteDrift::DuringCreate);
    let error = code.expect_err("created PR head differs from Compare");
    assert!(
        error.message.contains("https://github.com/o/r/pull/88"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("created at head"),
        "{}",
        error.message
    );
    assert!(created);
}

#[test]
#[cfg(unix)]
fn pr_patch_check_stops_before_handoff_if_an_existing_pr_head_changed() {
    let (code, created, _) =
        run_pr_patch_check(Some(Vec::new()), false, false, RemoteDrift::ExistingPr);
    let error = code.expect_err("existing PR head differs from the checkout");
    assert!(
        error.message.contains("existing PR at head"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("https://github.com/o/r/pull/88"),
        "{}",
        error.message
    );
    assert!(!created);
}

#[test]
#[cfg(unix)]
fn pr_patch_check_reports_a_created_pr_retargeted_before_handoff() {
    let (code, created, _) =
        run_pr_patch_check(Some(Vec::new()), false, false, RemoteDrift::NewPrRetargeted);
    let error = code.expect_err("created PR base differs from the requested base");
    assert!(
        error
            .message
            .contains("Expected an open PR on o/r from feature/test to main"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("https://github.com/o/r/pull/88"),
        "{}",
        error.message
    );
    assert!(created);
}

#[test]
#[cfg(unix)]
fn pr_patch_check_refuses_a_reused_pr_with_a_different_base() {
    let (result, created, _) = run_pr_patch_check(
        Some(Vec::new()),
        false,
        false,
        RemoteDrift::ExistingWrongBase,
    );
    let error = result.expect_err("existing PR targets another base");
    assert!(
        error
            .message
            .contains("Expected an open PR on o/r from feature/test to main"),
        "{}",
        error.message
    );
    assert!(!created);
}

#[test]
#[cfg(unix)]
fn pr_patch_check_reuses_the_pr_targeting_the_requested_base() {
    let (result, created, _) =
        run_pr_patch_check(Some(Vec::new()), false, false, RemoteDrift::MultipleBases);
    assert_eq!(result.expect("reuse the PR on main"), ExitCode::SUCCESS);
    assert!(!created);
}

#[test]
#[cfg(unix)]
fn pr_patch_check_refuses_a_url_with_a_conflicting_pr_number() {
    let (result, created, _) =
        run_pr_patch_check(Some(Vec::new()), false, false, RemoteDrift::WrongPrUrl);
    let error = result.expect_err("PR number conflicts with URL");
    assert!(
        error.message.contains("changed identity before handoff"),
        "{}",
        error.message
    );
    assert!(created);
}

#[test]
#[cfg(unix)]
fn pr_patch_check_read_error_warns_and_creates_even_with_refusal_enabled() {
    let (code, created, output) = run_pr_patch_check(None, true, false, RemoteDrift::None);
    assert_eq!(code.expect("create after read failure"), ExitCode::SUCCESS);
    assert!(created);
    assert!(
        output.contains("could not check GitHub per-file patches"),
        "{output}"
    );
}

#[test]
#[cfg(unix)]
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
                "title": "New PR", "state": "OPEN", "headRefName": "feature/test",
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
        args.invocation = ShipInvocation::PrCommand {
            refuse_no_patch: false,
        };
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
    assert!(!paths.state_dir.join("queue.json").exists());
    let output: serde_json::Value = serde_json::from_slice(&stdout).expect("json");
    assert_eq!(output["validation"], "delegated");
    output["prepush_shadow"].clone()
}

#[test]
#[cfg(unix)]
fn delegated_ship_still_attempts_the_prepush_shadow() {
    // The fixture origin is a local path, so the shadow is attempted and then
    // declines at observation; "declined" proves it was not gated off.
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
