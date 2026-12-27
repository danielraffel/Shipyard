use super::test_support::{fake_gh, git, git_capture, loaded_config, seed_repo_with_local_origin};
use super::*;

struct Fixture {
    temp: tempfile::TempDir,
    repo: PathBuf,
    gh: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path().join("repo");
        let remote = temp.path().join("origin.git");
        seed_repo_with_local_origin(&repo, &remote);
        super::opt_in_target_tests::fake_pr_origin(&repo, &remote, &temp.path().join("ssh"));
        let gh = temp.path().join("gh");
        let fixture = Self { temp, repo, gh };
        fixture.metadata(None, "");
        fixture
    }

    fn commit(&self, name: &str, contents: &str) {
        std::fs::write(self.repo.join(name), contents).unwrap();
        git(&["add", name], &self.repo);
        git(&["commit", "-qm", "test change"], &self.repo);
    }

    fn metadata(&self, base: Option<&str>, mutation: &str) {
        let head = git_capture(&["rev-parse", "HEAD"], &self.repo);
        let info = serde_json::json!({"number":42,"url":"https://github.com/o/r/pull/42","title":"change","state":"OPEN","headRefName":"feature/test","headRefOid":head,"baseRefName":base.unwrap_or("main")});
        let list = base.map_or_else(|| "[]".to_owned(), |_| format!("[{info}]"));
        fake_gh(
            &self.gh,
            &format!(
                r#"
{mutation}
case "$1 $2" in
  "pr list") printf '%s\n' '{list}' ;;
  "pr view") printf '%s\n' '{info}' ;;
  *) echo 'unexpected effect' >&2; exit 91 ;;
esac
"#
            ),
        );
    }

    fn args(&self, pr: Option<u64>, base: &str) -> ShipCommandArgs {
        let mut args = super::opt_in_target_tests::ship_args(pr, Some(self.gh.clone()));
        base.clone_into(&mut args.base);
        args.merge_result = None;
        args.skip_targets = vec!["preparation-sentinel".into()];
        args.leave_unarmed = true;
        args
    }

    fn run(&self, pr: Option<u64>, base: &str) -> (CliFailure, Value) {
        let mut config = loaded_config(self.temp.path());
        config.data["validation"]["default"]["command"] =
            toml::Value::String("touch validation-ran".into());
        let state = self.temp.path().join("state");
        let paths = RuntimePaths::current_with_overrides(
            RuntimeMode::Isolated,
            Some(self.temp.path().join("global")),
            Some(state.clone()),
        );
        let mut stdout = Vec::new();
        let error = ship_command(
            self.args(pr, base),
            &config,
            &self.repo,
            &paths,
            true,
            &mut stdout,
        )
        .unwrap_err();
        assert!(
            !state.exists(),
            "no validation or claim state may be created"
        );
        assert!(!self.repo.join("validation-ran").exists());
        let output = serde_json::from_slice(&stdout).unwrap_or(Value::Null);
        (error, output)
    }
}

#[test]
fn command_refuses_oversize_before_preparation_and_passes_control_to_preparation() {
    let fixture = Fixture::new();
    fixture.commit("large.rs", &"line\n".repeat(1001));
    let (error, output) = fixture.run(None, "main");
    assert_eq!(error.code, 2);
    assert!(error.message.contains("needs-split"), "{error:?}");
    assert_eq!(output["status"], "needs-split");
    assert_eq!(output["changed_lines"], 1001);
    assert_eq!(output["refusal_threshold"], 1000);
    let control = Fixture::new();
    control.commit("small.rs", "line\n");
    let (error, _) = control.run(None, "main");
    assert!(error.message.contains("preparation-sentinel"), "{error:?}");
}

#[test]
fn command_uses_existing_base_for_explicit_and_implicit_stacks_in_both_directions() {
    let fixture = Fixture::new();
    fixture.commit("parent.rs", &"line\n".repeat(1001));
    git(&["push", "origin", "HEAD:refs/heads/parent"], &fixture.repo);
    fixture.commit("child.rs", "line\n");
    for pr in [None, Some(42)] {
        fixture.metadata(Some("parent"), "");
        let (error, _) = fixture.run(pr, "main");
        assert!(error.message.contains("preparation-sentinel"), "{error:?}");
        fixture.metadata(Some("main"), "");
        let (error, output) = fixture.run(pr, "parent");
        assert_eq!(error.code, 2);
        assert_eq!(output["changed_lines"], 1002);
    }
}

#[test]
fn command_fetches_missing_tracking_base_and_refuses_unavailable_comparisons() {
    let fixture = Fixture::new();
    fixture.commit("large.rs", &"line\n".repeat(1001));
    git(
        &["update-ref", "-d", "refs/remotes/origin/main"],
        &fixture.repo,
    );
    fixture.metadata(Some("main"), "");
    let (_, output) = fixture.run(Some(42), "main");
    assert_eq!(output["status"], "needs-split");
    fixture.metadata(Some("missing"), "");
    let (error, _) = fixture.run(Some(42), "main");
    assert!(error.message.contains("unverified-size"), "{error:?}");
    fixture.metadata(None, "");
    let (_, output) = fixture.run(None, "release/new");
    assert_eq!(
        output["changed_lines"], 1001,
        "prospective base is measured at main"
    );
    assert!(
        git_optional(
            &fixture.repo,
            &["rev-parse", "--verify", "refs/remotes/origin/release/new"]
        )
        .is_none()
    );
}

#[test]
fn command_refuses_a_base_without_shared_history() {
    let fixture = Fixture::new();
    git(&["checkout", "--orphan", "unrelated"], &fixture.repo);
    git(&["commit", "-qm", "unrelated root"], &fixture.repo);
    git(&["push", "origin", "unrelated"], &fixture.repo);
    git(&["checkout", "feature/test"], &fixture.repo);
    fixture.metadata(Some("unrelated"), "");
    let (error, _) = fixture.run(Some(42), "main");
    assert!(error.message.contains("unverified-size"), "{error:?}");
}

#[test]
fn command_preserves_line_refusal_when_both_limits_trip_and_structures_file_only_refusal() {
    let fixture = Fixture::new();
    for index in 0..151 {
        std::fs::write(fixture.repo.join(format!("file-{index}")), "").unwrap();
    }
    git(&["add", "."], &fixture.repo);
    git(&["commit", "-qm", "many empty files"], &fixture.repo);
    fixture.metadata(Some("main"), "");
    let (error, output) = fixture.run(Some(42), "main");
    assert_eq!(error.code, 2);
    assert!(!error.message.contains("No pull request was created"));
    assert_eq!(output["status"], "needs-split");
    assert_eq!(output["changed_files"], 151);
    assert_eq!(output["file_limit"], 150);
    fixture.commit("large.rs", &"line\n".repeat(1001));
    fixture.metadata(Some("main"), "");
    let (_, output) = fixture.run(Some(42), "main");
    assert_eq!(output["changed_lines"], 1001);
    assert_eq!(output["refusal_threshold"], 1000);
}

#[test]
fn command_rejects_head_drift_during_read_only_pr_lookup() {
    let fixture = Fixture::new();
    fixture.commit("small.rs", "line\n");
    fixture.metadata(None, "git update-ref HEAD HEAD~1");
    let (error, _) = fixture.run(None, "main");
    assert!(error.message.contains("head or base changed"), "{error:?}");
}

#[test]
fn stale_tracking_ref_does_not_authorize_a_failed_fetch() {
    let fixture = Fixture::new();
    fixture.metadata(Some("main"), "");
    fake_gh(&fixture.temp.path().join("ssh"), "exit 1");
    let (error, _) = fixture.run(Some(42), "main");
    assert!(error.message.contains("could not refresh"), "{error:?}");
    let error =
        crate::pr::pre_gate_size_check(&loaded_config(fixture.temp.path()), &fixture.repo, "main")
            .unwrap_err();
    assert!(error.to_string().contains("could not refresh"));
}

#[test]
fn prospective_base_requires_successful_creation_at_the_measured_commit() {
    let fixture = Fixture::new();
    fixture.commit("small.rs", "line\n");
    let cwd = fixture.repo.as_path();
    let head = git_capture(&["rev-parse", "HEAD"], cwd);
    let config = loaded_config(fixture.temp.path());
    let args = fixture.args(None, "release/new");
    let checkout = CheckoutIdentity {
        repo: "o/r",
        branch: "feature/test",
        head: &head,
    };
    let preflight =
        size_preflight::check(&args, &config, cwd, checkout, true, &mut Vec::new()).unwrap();
    let verify = || preflight.verify(&config, &args, cwd, checkout);
    let create = || {
        maybe_auto_create_base_branch(
            cwd,
            &args.base,
            preflight.prospective_start().unwrap(),
            &config,
            Some(&fixture.gh),
        );
    };
    assert!(verify().is_err(), "failed creation");
    git(&["push", "origin", "HEAD:refs/heads/release/new"], cwd);
    create();
    assert!(verify().is_err(), "competing base");
    git(&["push", "origin", ":refs/heads/release/new"], cwd);
    create();
    assert!(verify().is_ok(), "exact base created");
    let existing =
        size_preflight::check(&args, &config, cwd, checkout, true, &mut Vec::new()).unwrap();
    assert!(existing.prospective_start().is_none());
    git(&["push", "origin", ":refs/heads/release/new"], cwd);
    assert!(
        existing.verify(&config, &args, cwd, checkout).is_err(),
        "deleted base must not be recreated"
    );
}

#[test]
fn post_push_selection_rejects_open_close_and_retarget_races() {
    for (before, after) in [
        (None, Some("main")),
        (Some("main"), None),
        (Some("main"), Some("parent")),
    ] {
        let fixture = Fixture::new();
        let head = git_capture(&["rev-parse", "HEAD"], &fixture.repo);
        let config = loaded_config(fixture.temp.path());
        let args = fixture.args(None, "main");
        let checkout = CheckoutIdentity {
            repo: "o/r",
            branch: "feature/test",
            head: &head,
        };
        fixture.metadata(before, "");
        let context = read_pr_context(&config, &args, &fixture.repo, checkout).unwrap();
        fixture.metadata(after, "");
        let result = resolve_pr_context(
            &config,
            &args,
            &fixture.repo,
            checkout,
            &"0".repeat(40),
            (None, context),
            || panic!("must not create a PR after selection drift"),
        );
        assert!(
            result
                .unwrap_err()
                .message
                .contains("selection changed during push")
        );
    }
}
