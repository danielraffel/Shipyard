use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use serde_json::{Value, json};

use super::CliFailure;
use super::changed_surface_cmd::base_path_mode;
use super::cli::{
    RecordedContext, RecordedResult, TestBacktestArgs, TestCommand, TestExplainArgs, TestPlanArgs,
    TestRecordArgs,
};
use super::reuse_rederive::git_bytes;
use super::ship_cmd::executable_reuse_plan::platform_probe_output;
use crate::test_cache::backtest::{GRADUATION_FAILURES, Tally, replay};
use crate::test_cache::store::{Context, LocalStore, Observation, Outcome, Record, ResultStore};
use crate::test_cache::trust::{self, Landed, Verdict};
use crate::test_cache::{
    ActionKey, CONFIG_PATH, Manifest, Mode, PlatformKey, TestConfig, inputs, key_for_unit,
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
        TestCommand::Plan(args) => plan(&args, cwd),
        TestCommand::Backtest(args) => backtest(&args, cwd),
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

/// The oldest result a command may count. Bounded so the conversion to a
/// duration and to a timestamp cannot overflow.
fn max_age(hours: u64) -> Result<std::time::Duration, String> {
    const LIMIT_HOURS: u64 = 24 * 365 * 10;
    if hours > LIMIT_HOURS {
        return Err(format!("--max-age-hours must be at most {LIMIT_HOURS}"));
    }
    Ok(std::time::Duration::from_hours(hours))
}

/// What the trust judge would have done to every run already in the store.
fn backtest(args: &TestBacktestArgs, cwd: &Path) -> Result<Value, String> {
    backtest_store(&LocalStore::new(cwd.join(&args.store)), args, cwd)
}

fn backtest_store(
    store: &LocalStore,
    args: &TestBacktestArgs,
    cwd: &Path,
) -> Result<Value, String> {
    let landed = ProtectedBranch::open(cwd)?;
    let max_age = max_age(args.max_age_hours)?;
    let (mut tally, mut keys, mut unreadable) = (Tally::default(), 0, 0);
    for key in store.keys()? {
        let listing = store.all_records(&key)?;
        unreadable += listing.unreadable;
        keys += 1;
        tally.merge(replay(&listing.records, max_age, &landed));
    }
    landed.finish()?;
    let missed: Vec<Value> = tally
        .missed
        .iter()
        .take(20)
        .map(|m| json!({"key": m.key, "unit": m.unit, "commit": m.commit}))
        .collect();
    Ok(json!({
        "schema": "shipyard-test-backtest/v1", "shadow": true,
        "max_age_hours": args.max_age_hours, "keys": keys, "unreadable": unreadable,
        "records": tally.records, "would_skip": tally.would_skip,
        "failed_keyed": tally.failed_keyed, "would_skip_failed": tally.would_skip_failed,
        "recall": tally.recall(), "miss_rate_upper_95": tally.miss_rate_upper_95(),
        "complete": unreadable == 0,
        "protected_tip": landed.tip,
        "basis": "simulation: every record is judged against present-day origin/main, not the branch as it stood then",
        "pooled_across_classes": true,
        "graduation": "withheld",
        "failure_population": {"reference": GRADUATION_FAILURES, "advisory": true},
        "missed": missed,
    }))
}

/// Ancestry of a record's commit against the protected branch, asked of git.
/// The branch tip is pinned when opened. Git exit 0 is "landed" and exit 1 is
/// a definite "not landed"; anything else is unknown and recorded, so a run
/// that could not judge ancestry fails in `finish` instead of reading as
/// "nothing landed".
struct ProtectedBranch<'a> {
    root: &'a Path,
    tip: String,
    unknown: std::cell::RefCell<Vec<String>>,
}

impl<'a> ProtectedBranch<'a> {
    /// The protected ref must exist: without it nothing could be called
    /// landed, and a report would read as "no reusable history" rather than
    /// "ancestry unknown".
    fn open(root: &'a Path) -> Result<Self, String> {
        let tip = git_text(
            root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "refs/remotes/origin/main^{commit}",
            ],
        )
        .map_err(|_| {
            "refs/remotes/origin/main is missing, so ancestry cannot be judged; fetch it first"
                .to_string()
        })?;
        Ok(Self {
            root,
            tip: tip.trim().to_string(),
            unknown: std::cell::RefCell::new(Vec::new()),
        })
    }

    /// Fails when any ancestry question could not be answered.
    fn finish(&self) -> Result<(), String> {
        let unknown = self.unknown.borrow();
        match unknown.first() {
            None => Ok(()),
            Some(first) => Err(format!(
                "ancestry could not be determined for {} record(s), so the result would not be a measurement: {first}",
                unknown.len()
            )),
        }
    }
}

impl Landed for ProtectedBranch<'_> {
    fn landed(&self, commit: &str) -> bool {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(self.root)
            .args(["merge-base", "--is-ancestor", commit, &self.tip])
            .output();
        match output {
            Ok(out) if out.status.success() => true,
            Ok(out) if out.status.code() == Some(1) => false,
            Ok(out) => {
                let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
                self.unknown.borrow_mut().push(format!("{commit}: {why}"));
                false
            }
            Err(error) => {
                self.unknown.borrow_mut().push(format!("{commit}: {error}"));
                false
            }
        }
    }
}

/// What each unit's stored results would let a run skip. Shadow: every unit's
/// `decision` is `run`; `would_skip` says what a graduated class would do. A
/// class marked `enforce` is reported as requested and withheld.
fn plan(args: &TestPlanArgs, cwd: &Path) -> Result<Value, String> {
    let root = git_text(cwd, &["rev-parse", "--show-toplevel"])?;
    let root = Path::new(root.trim_end_matches('\n'))
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let config = TestConfig::parse(&git_bytes(
        &root,
        &["show", &format!("refs/remotes/origin/main:{CONFIG_PATH}")],
    )?)?;
    let store = LocalStore::new(cwd.join(&args.store));
    let landed = ProtectedBranch::open(&root)?;
    let now = chrono::Utc::now();
    let max_age = max_age(args.max_age_hours)?;
    let mut units = Vec::new();
    for unit in &config.units {
        if !args.only.is_empty() && !args.only.contains(&unit.id) {
            continue;
        }
        let class = unit.class.clone().unwrap_or_else(|| "default".into());
        let mode = config.classes.get(&class).map_or(Mode::Shadow, |c| c.mode);
        let (would_skip, reason, key, from) = if unit.never_skip {
            (false, "never-skip".to_owned(), None, None)
        } else {
            match resolve(&unit.id, &args.units, &args.build_root, cwd) {
                Err(error) => (false, format!("unkeyable: {error}"), None, None),
                Ok(Resolved::Run(report)) => (
                    false,
                    report["reason"].as_str().unwrap_or("run").to_owned(),
                    None,
                    None,
                ),
                Ok(Resolved::Key(action)) => {
                    let digest = action.digest();
                    let listing = store.records(&digest)?;
                    match trust::judge(&listing.records, now, max_age, &landed) {
                        Verdict::Reuse(record) => (
                            true,
                            "reusable".to_owned(),
                            Some(digest),
                            Some(
                                json!({"commit": record.commit, "recorded_at": record.recorded_at}),
                            ),
                        ),
                        Verdict::Run(reason) => {
                            (false, reason.as_str().to_owned(), Some(digest), None)
                        }
                    }
                }
            }
        };
        units.push(json!({
            "unit": unit.id, "class": class, "mode": mode,
            "decision": "run", "would_skip": would_skip, "reason": reason,
            "enforcement": if mode == Mode::Enforce { "withheld" } else { "shadow" },
            "key": key, "reuses": from,
        }));
    }
    let would_skip = units.iter().filter(|u| u["would_skip"] == true).count();
    landed.finish()?;
    Ok(
        json!({"schema": "shipyard-test-plan/v1", "shadow": true, "max_age_hours": args.max_age_hours,
        "units": units.len(), "would_skip": would_skip, "plan": units}),
    )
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
    use std::path::PathBuf;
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

    /// A repository whose protected branch is `HEAD`, with one cacheable and one manual unit.
    fn repo(classes: &str, fixture_extra: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git = |args: &[&str]| git_bytes(&root, args).unwrap();
        git(&["init", "-q"]);
        fs::create_dir(root.join(".shipyard")).unwrap();
        let policy = format!(
            "schema = 'shipyard-test-config/v1'\nderivation_paths = ['probe.py']\nplatform_probe = ['python3', '-I', 'probe.py']\n[[units]]\nid = 'fixture'\nrunner = 'command'\ncacheable = true\ninputs = ['data']\n{fixture_extra}[[units]]\nid = 'manual'\nrunner = 'command'\ncacheable = false\ncacheable_reason = 'interactive'\n{classes}"
        );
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
        (dir, root)
    }

    #[test]
    fn record_files_the_explained_key_with_clean_tree_and_flaky_state() {
        let (_dir, root) = repo("", "");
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

    fn plan_args() -> TestPlanArgs {
        TestPlanArgs {
            units: "units.json".into(),
            build_root: "build".into(),
            store: "store".into(),
            only: vec![],
            max_age_hours: 24,
        }
    }

    fn record_pass(root: &Path) {
        let args = TestRecordArgs {
            unit: "fixture".into(),
            units: "units.json".into(),
            build_root: "build".into(),
            store: "store".into(),
            result: RecordedResult::Pass,
            attempts: 1,
            context: RecordedContext::MergeGroup,
            fork: false,
            duration: None,
            prune_days: None,
        };
        record(&args, root).unwrap();
    }

    fn entry<'a>(plan: &'a Value, unit: &str) -> &'a Value {
        plan["plan"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["unit"] == unit)
            .unwrap()
    }

    #[test]
    fn plan_reports_would_skip_for_a_landed_pass_and_never_skips() {
        let (_dir, root) = repo("", "");
        let cold = plan(&plan_args(), &root).unwrap();
        assert_eq!(entry(&cold, "fixture")["reason"], "no-record");
        assert_eq!(cold["would_skip"], 0);
        record_pass(&root);
        let warm = plan(&plan_args(), &root).unwrap();
        let fixture = entry(&warm, "fixture");
        assert_eq!(fixture["would_skip"], true);
        assert_eq!(fixture["decision"], "run");
        assert_eq!(fixture["enforcement"], "shadow");
        assert_eq!(warm["shadow"], true);
        assert_eq!(entry(&warm, "manual")["would_skip"], false);
    }

    #[test]
    fn plan_withholds_enforcement_and_honours_never_skip() {
        let (_dir, root) = repo("[classes.fast]\nmode = 'enforce'\n", "class = 'fast'\n");
        record_pass(&root);
        let enforced = plan(&plan_args(), &root).unwrap();
        let fixture = entry(&enforced, "fixture");
        assert_eq!(fixture["mode"], "enforce");
        assert_eq!(fixture["enforcement"], "withheld");
        assert_eq!(fixture["decision"], "run");
        let (_dir2, root2) = repo("", "never_skip = true\n");
        record_pass(&root2);
        let never = plan(&plan_args(), &root2).unwrap();
        assert_eq!(entry(&never, "fixture")["would_skip"], false);
        assert_eq!(entry(&never, "fixture")["reason"], "never-skip");
    }

    #[test]
    fn plan_refuses_a_result_whose_commit_never_landed() {
        let (_dir, root) = repo("", "");
        git_bytes(
            &root,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "unlanded",
            ],
        )
        .unwrap();
        record_pass(&root);
        git_bytes(&root, &["update-ref", "refs/remotes/origin/main", "HEAD~1"]).unwrap();
        let orphan = plan(&plan_args(), &root).unwrap();
        assert_eq!(entry(&orphan, "fixture")["would_skip"], false);
        assert_eq!(entry(&orphan, "fixture")["reason"], "not-landed");
    }

    #[test]
    fn backtest_replays_the_store_and_reports_the_failure_population() {
        let (_dir, root) = repo("", "");
        record_pass(&root);
        let fail = TestRecordArgs {
            unit: "fixture".into(),
            units: "units.json".into(),
            build_root: "build".into(),
            store: "store".into(),
            result: RecordedResult::Fail,
            attempts: 1,
            context: RecordedContext::MergeGroup,
            fork: false,
            duration: None,
            prune_days: None,
        };
        record(&fail, &root).unwrap();
        let args = TestBacktestArgs {
            store: "store".into(),
            max_age_hours: 24,
        };
        let report = backtest(&args, &root).unwrap();
        assert_eq!(report["keys"], 1);
        assert_eq!(report["records"], 2);
        assert_eq!(report["failed_keyed"], 1);
        assert_eq!(report["graduation"], "withheld");
    }

    #[test]
    fn backtest_errors_when_the_protected_ref_is_missing() {
        let (_dir, root) = repo("", "");
        record_pass(&root);
        git_bytes(&root, &["update-ref", "-d", "refs/remotes/origin/main"]).unwrap();
        let args = TestBacktestArgs {
            store: "store".into(),
            max_age_hours: 24,
        };
        let error = backtest(&args, &root).unwrap_err();
        assert!(error.contains("ancestry cannot be judged"), "{error}");
    }

    #[test]
    fn undeterminable_ancestry_is_an_error_not_unlanded() {
        let (_dir, root) = repo("", "");
        let commit = git_text(&root, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        let broken = ProtectedBranch {
            root: &root,
            tip: "0".repeat(40),
            unknown: std::cell::RefCell::new(Vec::new()),
        };
        assert!(!broken.landed(&commit));
        let error = broken.finish().unwrap_err();
        assert!(
            error.contains("ancestry could not be determined"),
            "{error}"
        );
        let sound = ProtectedBranch::open(&root).unwrap();
        assert!(sound.landed(&commit));
        sound.finish().unwrap();
    }

    #[test]
    fn backtest_replays_the_whole_store_and_flags_incomplete_history() {
        let (_dir, root) = repo("", "");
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
        let key = explained["digest"].as_str().unwrap().to_string();
        let commit = git_text(&root, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        let store = LocalStore::new(root.join("store"));
        let base = chrono::Utc::now() - chrono::Duration::hours(2);
        for second in 0..258 {
            let record = Record::new(
                Observation {
                    key: key.clone(),
                    unit: "fixture".into(),
                    outcome: Outcome::Pass,
                    attempts: 1,
                    commit: commit.clone(),
                    context: Context::MergeGroup,
                    fork: false,
                    tree_clean: true,
                    duration_seconds: None,
                },
                base + chrono::Duration::seconds(second),
            )
            .unwrap();
            store.put(&record).unwrap();
        }
        let args = TestBacktestArgs {
            store: "store".into(),
            max_age_hours: 24,
        };
        let whole = backtest(&args, &root).unwrap();
        assert_eq!(whole["records"], 258);
        assert_eq!(whole["complete"], true);
        fs::write(root.join("store/keys").join(&key).join("zz.json"), "{").unwrap();
        let damaged = backtest(&args, &root).unwrap();
        assert_eq!(damaged["complete"], false);
    }

    #[test]
    fn backtest_withholds_graduation_and_labels_its_basis() {
        let (_dir, root) = repo("", "");
        record_pass(&root);
        let args = TestBacktestArgs {
            store: "store".into(),
            max_age_hours: 24,
        };
        let report = backtest(&args, &root).unwrap();
        assert_eq!(report["graduation"], "withheld");
        assert_eq!(report["pooled_across_classes"], true);
        assert!(report["basis"].as_str().unwrap().contains("present-day"));
        assert!(report["failure_population"].get("met").is_none());
    }

    #[test]
    fn an_absurd_max_age_is_a_cli_error_not_a_panic() {
        let (_dir, root) = repo("", "");
        let args = TestBacktestArgs {
            store: "store".into(),
            max_age_hours: u64::MAX,
        };
        let error = backtest(&args, &root).unwrap_err();
        assert!(error.contains("--max-age-hours"), "{error}");
        let mut plan_args = plan_args();
        plan_args.max_age_hours = u64::MAX;
        assert!(
            plan(&plan_args, &root)
                .unwrap_err()
                .contains("--max-age-hours")
        );
    }

    fn lister_with_a_failing_entry(dir: &Path) -> std::io::Result<Vec<std::io::Result<PathBuf>>> {
        let mut entries: Vec<_> = fs::read_dir(dir)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect();
        entries.push(Err(std::io::Error::other("entry unreadable")));
        Ok(entries)
    }

    fn lister_failing_in_key_directories(
        dir: &Path,
    ) -> std::io::Result<Vec<std::io::Result<PathBuf>>> {
        if dir
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "keys")
        {
            lister_with_a_failing_entry(dir)
        } else {
            Ok(fs::read_dir(dir)?
                .map(|entry| entry.map(|entry| entry.path()))
                .collect())
        }
    }

    #[test]
    fn backtest_fails_or_reports_incomplete_when_the_store_scan_has_a_failing_entry() {
        let (_dir, root) = repo("", "");
        record_pass(&root);
        let args = TestBacktestArgs {
            store: "store".into(),
            max_age_hours: 24,
        };
        let healthy = backtest(&args, &root).unwrap();
        assert_eq!(healthy["complete"], true);
        // A failing entry in the keys directory makes the whole backtest fail.
        let broken_keys =
            LocalStore::new(root.join("store")).with_lister(lister_with_a_failing_entry);
        let error = backtest_store(&broken_keys, &args, &root).unwrap_err();
        assert!(error.contains("could not be read"), "{error}");
        // A failing entry inside a key directory marks the replay incomplete.
        let broken_key =
            LocalStore::new(root.join("store")).with_lister(lister_failing_in_key_directories);
        let report = backtest_store(&broken_key, &args, &root).unwrap();
        assert_eq!(report["complete"], false);
        assert_eq!(report["unreadable"], 1);
    }
}
