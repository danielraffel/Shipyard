use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use serde_json::{Value, json};

use super::CliFailure;
use super::changed_surface_cmd::base_path_mode;
use super::cli::{RecordedContext, RecordedResult, TestCommand, TestExplainArgs, TestRecordArgs};
use super::reuse_rederive::git_bytes;
use super::ship_cmd::executable_reuse_plan::platform_probe_output;
use crate::test_cache::store::{Context, LocalStore, Observation, Outcome, Record, ResultStore};
use crate::test_cache::{
    ActionKey, CONFIG_PATH, Manifest, PlatformKey, TestConfig, inputs, key_for_unit,
};

pub(super) fn test_command(
    command: TestCommand,
    cwd: &Path,
    json: bool,
    stdout: &mut impl Write,
) -> Result<ExitCode, CliFailure> {
    let report = match command {
        TestCommand::Explain(args) => observe(&args, cwd),
        TestCommand::Record(args) => record(&args, cwd),
    }
    .map_err(|error| CliFailure::new(2, error))?;
    let output = if json {
        report.to_string()
    } else {
        serde_json::to_string_pretty(&report)
            .map_err(|error| CliFailure::new(1, error.to_string()))?
    };
    writeln!(stdout, "{output}").map_err(|error| CliFailure::new(1, error.to_string()))?;
    Ok(ExitCode::SUCCESS)
}

/// What the protected base's declaration makes of one unit on this checkout.
enum Resolved {
    /// The unit must run, with the reason (and the file or fact behind it).
    Run(Value),
    Key(Box<ActionKey>),
}

fn observe(args: &TestExplainArgs, cwd: &Path) -> Result<Value, String> {
    let key = match resolve(&args.unit, &args.units, &args.build_root, cwd)? {
        Resolved::Run(report) => return Ok(report),
        Resolved::Key(key) => key,
    };
    let differences = if let Some(path) = &args.against {
        let bytes =
            fs::read(cwd.join(path)).map_err(|error| format!("read comparison key: {error}"))?;
        let mut value: Value = serde_json::from_slice(&bytes)
            .map_err(|error| format!("invalid comparison key: {error}"))?;
        let key_value = value.get_mut("key").map(Value::take).unwrap_or(value);
        let other: ActionKey = serde_json::from_value(key_value)
            .map_err(|error| format!("invalid comparison key: {error}"))?;
        key.differences(&other)
    } else {
        Vec::new()
    };
    Ok(json!({"unit": args.unit, "digest": key.digest(), "key": key, "differences": differences}))
}

/// File one keyed run's result. A unit that must run, or has no key, files
/// nothing: there is no key to file it under.
fn record(args: &TestRecordArgs, cwd: &Path) -> Result<Value, String> {
    let key = match resolve(&args.unit, &args.units, &args.build_root, cwd)? {
        Resolved::Run(report) => return Ok(json!({"recorded": false, "reason": report})),
        Resolved::Key(key) => key,
    };
    let root = git_text(cwd, &["rev-parse", "--show-toplevel"])?;
    let root = root.trim_end_matches('\n');
    let commit = git_text(Path::new(root), &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let dirty = git_text(Path::new(root), &["status", "--porcelain", "-z"])?;
    let record = Record::new(
        Observation {
            key: key.digest(),
            unit: args.unit.clone(),
            outcome: match args.result {
                RecordedResult::Pass => Outcome::Pass,
                RecordedResult::Fail => Outcome::Fail,
            },
            attempts: args.attempts,
            commit: commit.trim().to_owned(),
            context: match args.context {
                RecordedContext::MergeGroup => Context::MergeGroup,
                RecordedContext::Branch => Context::Branch,
                RecordedContext::PullRequest => Context::PullRequest,
            },
            fork: args.fork,
            tree_clean: dirty.is_empty(),
            duration_seconds: args.duration,
        },
        chrono::Utc::now(),
    )?;
    let store = LocalStore::new(cwd.join(&args.store));
    let path = store.put(&record)?;
    let pruned = args
        .prune_days
        .map(|days| store.prune(record.recorded_at - chrono::Duration::days(i64::from(days))))
        .transpose()?;
    let history = store.records(&record.key)?;
    let count = |outcome: Outcome| {
        history
            .records
            .iter()
            .filter(|r| r.outcome == outcome)
            .count()
    };
    Ok(json!({
        "recorded": true, "key": record.key, "flaky": record.flaky,
        "tree_clean": record.tree_clean, "path": path, "pruned": pruned,
        "history": {
            "records": history.records.len(), "pass": count(Outcome::Pass),
            "fail": count(Outcome::Fail),
            "flaky": history.records.iter().filter(|r| r.flaky).count(),
            "unreadable": history.unreadable,
        },
    }))
}

fn resolve(unit_id: &str, units: &Path, build_root: &Path, cwd: &Path) -> Result<Resolved, String> {
    let root = git_text(cwd, &["rev-parse", "--show-toplevel"])?;
    let root = Path::new(root.trim_end_matches('\n'))
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let base = git_text(
        &root,
        &["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"],
    )?;
    let base = base.trim();
    let read_base = |path: &str| {
        let is_file = matches!(
            base_path_mode(&root, base, path)?.as_deref(),
            Some("100644" | "100755")
        );
        if !is_file {
            return Err(format!("protected base needs a regular file at {path:?}"));
        }
        git_bytes(&root, &["show", &format!("{base}:{path}")])
    };
    let config_bytes = read_base(CONFIG_PATH)?;
    let config = TestConfig::parse(&config_bytes)?;
    let probe_dir = tempfile::tempdir().map_err(|error| format!("stage base probe: {error}"))?;
    let policy_files = std::iter::once(Ok((CONFIG_PATH, config_bytes))).chain(
        config
            .derivation_paths
            .iter()
            .map(|path| read_base(path).map(|bytes| (path.as_str(), bytes))),
    );
    for file in policy_files {
        let (path, bytes) = file?;
        let head = git_bytes(&root, &["show", &format!("HEAD:{path}")]);
        let local = inputs::regular_file(&root, path)
            .and_then(|file| fs::read(file).map_err(|error| error.to_string()));
        if head.as_ref() != Ok(&bytes)
            || local.as_ref() != Ok(&bytes)
            || base_path_mode(&root, "HEAD", path)? != base_path_mode(&root, base, path)?
        {
            return Ok(Resolved::Run(
                json!({"unit": unit_id, "decision": "run", "reason": "policy-changed", "detail": path}),
            ));
        }
        if path != CONFIG_PATH {
            let dest = probe_dir.path().join(path);
            fs::create_dir_all(dest.parent().expect("probe file parent"))
                .map_err(|error| error.to_string())?;
            fs::write(dest, bytes).map_err(|error| error.to_string())?;
        }
    }
    let unit = config
        .units
        .iter()
        .find(|unit| unit.id == unit_id)
        .ok_or_else(|| format!("unit {unit_id:?} is not declared by the protected base"))?;
    if !unit.cacheable {
        return Ok(Resolved::Run(
            json!({"unit": unit_id, "decision": "run", "reason": "not-cacheable", "detail": unit.cacheable_reason}),
        ));
    }

    let invocation = Manifest::invocation(
        &fs::read(cwd.join(units)).map_err(|error| format!("read unit manifest: {error}"))?,
        unit_id,
    )?;
    let build = root.join(build_root);
    let build = match build.canonicalize() {
        Ok(build) if build.is_dir() && build != root => build,
        Ok(_) => return Err("build root must be a directory distinct from the source root".into()),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound && build_root == Path::new("build") =>
        {
            build
        }
        Err(error) => return Err(format!("resolve build root: {error}")),
    };
    let probe = platform_probe_output(&config.platform_probe, probe_dir.path(), &build)?;
    let platform = PlatformKey::from_probe(&probe, unit)?;
    let tracked = git_text(&root, &["ls-files", "--cached", "-z"])?;
    let mut paths = tracked.split_terminator('\0').collect::<Vec<_>>();
    paths.sort_unstable();
    if paths.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err("tracked input inventory contains unmerged paths".into());
    }
    let key = key_for_unit(&root, &build, unit, invocation, platform, &paths, |name| {
        std::env::var_os(name)
    })?;
    Ok(Resolved::Key(Box::new(key)))
}

fn git_text(cwd: &Path, args: &[&str]) -> Result<String, String> {
    String::from_utf8(git_bytes(cwd, args)?)
        .map_err(|_| format!("git {} returned non-UTF-8 text", args.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protected_policy_and_derivation_changes_report_policy_changed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| git_bytes(root, args).unwrap();
        git(&["init", "-q"]);
        fs::create_dir(root.join(".shipyard")).unwrap();
        let policy = "schema = 'shipyard-test-config/v1'\nderivation_paths = ['probe.py']\n[[units]]\nid = 'fixture'\nrunner = 'command'\ncacheable = false\ncacheable_reason = 'interactive'\n";
        fs::write(root.join(CONFIG_PATH), policy).unwrap();
        fs::write(root.join("probe.py"), "# base").unwrap();
        git(&["add", "."]);
        git(&["config", "user.name", "Fixture"]);
        git(&["config", "user.email", "fixture@example.test"]);
        git(&["-c", "commit.gpgsign=false", "commit", "-qm", "fixture"]);
        let args = TestExplainArgs {
            unit: "fixture".into(),
            units: "unused".into(),
            build_root: "build".into(),
            against: None,
        };
        assert!(
            observe(&args, root)
                .unwrap_err()
                .contains("refs/remotes/origin/main")
        );
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        assert_eq!(observe(&args, root).unwrap()["reason"], "not-cacheable");
        for (path, original) in [(CONFIG_PATH, policy), ("probe.py", "# base")] {
            fs::write(root.join(path), policy.replace("false", "true")).unwrap();
            let report = observe(&args, root).unwrap();
            assert_eq!(report["reason"], "policy-changed");
            assert_eq!(report["detail"], path);
            fs::write(root.join(path), original).unwrap();
        }
    }

    #[test]
    fn record_files_the_explained_key_with_clean_tree_and_flaky_state() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git = |args: &[&str]| git_bytes(&root, args).unwrap();
        git(&["init", "-q"]);
        fs::create_dir(root.join(".shipyard")).unwrap();
        let policy = "schema = 'shipyard-test-config/v1'\nderivation_paths = ['probe.py']\nplatform_probe = ['python3', '-I', 'probe.py']\n[[units]]\nid = 'fixture'\nrunner = 'command'\ncacheable = true\ninputs = ['data']\n[[units]]\nid = 'manual'\nrunner = 'command'\ncacheable = false\ncacheable_reason = 'interactive'\n";
        fs::write(root.join(CONFIG_PATH), policy).unwrap();
        fs::write(
            root.join("probe.py"),
            "import json\nprint(json.dumps({'os':'o','os_build':'1','arch':'a','toolchain':'t','properties':{}}))\n",
        )
        .unwrap();
        fs::write(root.join("data"), "one").unwrap();
        fs::write(root.join(".gitignore"), "build\nstore\n").unwrap();
        fs::create_dir(root.join("build")).unwrap();
        fs::write(
            root.join("units.json"),
            json!({"schema": "shipyard-test-config/v1", "units": [
                {"id": "fixture", "argv": ["true"], "working_directory": "."},
                {"id": "manual", "argv": ["true"], "working_directory": "."}]})
            .to_string(),
        )
        .unwrap();
        git(&["add", "."]);
        git(&["config", "user.name", "Fixture"]);
        git(&["config", "user.email", "fixture@example.test"]);
        git(&["-c", "commit.gpgsign=false", "commit", "-qm", "fixture"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let args = |unit: &str, attempts: u32| TestRecordArgs {
            unit: unit.into(),
            units: "units.json".into(),
            build_root: "build".into(),
            store: "store".into(),
            result: RecordedResult::Pass,
            attempts,
            context: RecordedContext::Branch,
            fork: false,
            duration: Some(2.0),
            prune_days: None,
        };
        let explained = observe(
            &TestExplainArgs {
                unit: "fixture".into(),
                units: "units.json".into(),
                build_root: "build".into(),
                against: None,
            },
            &root,
        )
        .unwrap();
        let clean = record(&args("fixture", 1), &root).unwrap();
        assert_eq!(clean["key"], explained["digest"]);
        assert_eq!(
            (clean["tree_clean"].as_bool(), clean["flaky"].as_bool()),
            (Some(true), Some(false))
        );
        // An untracked file makes the tree unclean, and two attempts make the result flaky.
        fs::write(root.join("stray"), "x").unwrap();
        let unclean = record(&args("fixture", 2), &root).unwrap();
        assert_eq!(
            (unclean["tree_clean"].as_bool(), unclean["flaky"].as_bool()),
            (Some(false), Some(true))
        );
        // A unit that must run has no key and files nothing.
        let manual = record(&args("manual", 1), &root).unwrap();
        assert_eq!(manual["recorded"], false);
        assert_eq!(unclean["history"]["records"], 2);
        assert_eq!(unclean["history"]["flaky"], 1);
        let key = explained["digest"].as_str().unwrap();
        let listing = LocalStore::new(root.join("store")).records(key).unwrap();
        assert_eq!(listing.records.len(), 2);
        assert_eq!(listing.records.iter().filter(|r| r.flaky).count(), 1);
    }
}
