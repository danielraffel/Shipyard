use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use serde_json::{Value, json};

use super::CliFailure;
use super::changed_surface_cmd::base_path_mode;
use super::cli::{TestCommand, TestExplainArgs};
use super::reuse_rederive::git_bytes;
use super::ship_cmd::executable_reuse_plan::platform_probe_output;
use crate::test_cache::{
    ActionKey, CONFIG_PATH, Manifest, PlatformKey, TestConfig, inputs, key_for_unit,
};

pub(super) fn test_command(
    command: TestCommand,
    cwd: &Path,
    json: bool,
    stdout: &mut impl Write,
) -> Result<ExitCode, CliFailure> {
    let TestCommand::Explain(args) = command;
    let explanation = observe(&args, cwd).map_err(|error| CliFailure::new(2, error))?;
    let output = if json {
        explanation.to_string()
    } else {
        serde_json::to_string_pretty(&explanation)
            .map_err(|error| CliFailure::new(1, error.to_string()))?
    };
    writeln!(stdout, "{output}").map_err(|error| CliFailure::new(1, error.to_string()))?;
    Ok(ExitCode::SUCCESS)
}

fn observe(args: &TestExplainArgs, cwd: &Path) -> Result<Value, String> {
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
            return Ok(
                json!({"unit": args.unit, "decision": "run", "reason": "policy-changed", "detail": path}),
            );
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
        .find(|unit| unit.id == args.unit)
        .ok_or_else(|| format!("unit {:?} is not declared by the protected base", args.unit))?;
    if !unit.cacheable {
        return Ok(
            json!({"unit": args.unit, "decision": "run", "reason": "not-cacheable", "detail": unit.cacheable_reason}),
        );
    }

    let invocation = Manifest::invocation(
        &fs::read(cwd.join(&args.units)).map_err(|error| format!("read unit manifest: {error}"))?,
        &args.unit,
    )?;
    let build = root.join(&args.build_root);
    let build = match build.canonicalize() {
        Ok(build) if build.is_dir() && build != root => build,
        Ok(_) => return Err("build root must be a directory distinct from the source root".into()),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && args.build_root == Path::new("build") =>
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
}
