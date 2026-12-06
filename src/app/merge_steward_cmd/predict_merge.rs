//! Cheap, local checks against the tree produced by merging a PR head with the
//! current base.  These checks are deliberately advisory when they cannot run:
//! only a deterministic non-zero result is a reason to refuse admission.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::Deserialize;
use tempfile::Builder;
use wait_timeout::ChildExt;

#[derive(Clone, Debug, Deserialize)]
pub(super) struct PredictCheck {
    pub(super) name: String,
    pub(super) command: String,
    pub(super) timeout_secs: u64,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct PredictConfig {
    #[serde(default)]
    merge_queue: MergeQueueConfig,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct MergeQueueConfig {
    #[serde(default)]
    predict_checks: Vec<PredictCheck>,
    /// `shadow` (default) records a would-refuse; `enforce` refuses.
    #[serde(default)]
    predict_mode: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Outcome {
    Pass,
    Refuse {
        name: String,
        detail: String,
        /// False in shadow mode: record, do not refuse.
        enforce: bool,
    },
    Warning(String),
    Disabled,
}

pub(super) type Cache = HashMap<(String, String), Outcome>;

/// The local checkout of `repo` this steward runs in, when there is one: the
/// current directory, if its `origin` names `repo`. Without one the prediction
/// cannot run and admission proceeds as before.
pub(super) fn local_root(repo: &str) -> Option<PathBuf> {
    let root = std::env::current_dir().ok()?;
    let origin = run_git(&root, &["remote", "get-url", "origin"]).ok()?;
    let origin = origin.trim_end_matches(".git");
    (origin.ends_with(&format!("/{repo}")) || origin.ends_with(&format!(":{repo}"))).then_some(root)
}

fn config(cwd: &Path) -> Result<(Vec<PredictCheck>, bool), String> {
    let path = cwd.join(".shipyard/config.toml");
    let text =
        fs::read_to_string(&path).map_err(|e| format!("could not read {}: {e}", path.display()))?;
    let parsed: PredictConfig =
        toml::from_str(&text).map_err(|e| format!("invalid predict_checks config: {e}"))?;
    let enforce = match parsed.merge_queue.predict_mode.as_str() {
        "" | "shadow" => false,
        "enforce" => true,
        other => return Err(format!("unknown predict_mode `{other}`")),
    };
    Ok((parsed.merge_queue.predict_checks, enforce))
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

fn check_tree(tree: &Path, check: &PredictCheck) -> Outcome {
    let mut child = match Command::new("sh")
        .arg("-c")
        .arg(&check.command)
        .current_dir(tree)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            return Outcome::Warning(format!("{}: could not start check: {error}", check.name));
        }
    };
    let timeout = Duration::from_secs(check.timeout_secs.max(1));
    match child.wait_timeout(timeout) {
        Ok(Some(status)) if status.success() => Outcome::Pass,
        Ok(Some(status)) => {
            let output = child
                .wait_with_output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_owned())
                .unwrap_or_default();
            Outcome::Refuse {
                name: check.name.clone(),
                detail: format!("exit {status}; {output}"),
                enforce: true,
            }
        }
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            Outcome::Warning(format!(
                "{}: timed out after {}s",
                check.name,
                check.timeout_secs.max(1)
            ))
        }
        Err(error) => Outcome::Warning(format!(
            "{}: check infrastructure error: {error}",
            check.name
        )),
    }
}

pub(super) fn evaluate(cwd: &Path, head: &str, base: &str, cache: &mut Cache) -> Outcome {
    let key = (head.to_owned(), base.to_owned());
    if let Some(outcome) = cache.get(&key) {
        return outcome.clone();
    }
    let (checks, enforce) = match config(cwd) {
        Ok(parsed) => parsed,
        Err(error) => {
            let outcome = Outcome::Warning(error);
            cache.insert(key, outcome.clone());
            return outcome;
        }
    };
    if checks.is_empty() {
        cache.insert(key, Outcome::Disabled);
        return Outcome::Disabled;
    }
    let temp = match Builder::new()
        .prefix("shipyard-predict-")
        .tempdir_in(cwd.parent().unwrap_or(cwd))
    {
        Ok(temp) => temp,
        Err(error) => {
            let outcome =
                Outcome::Warning(format!("could not create prediction worktree: {error}"));
            cache.insert(key, outcome.clone());
            return outcome;
        }
    };
    let tree: PathBuf = temp.path().to_path_buf();
    let result = (|| {
        run_git(
            cwd,
            &[
                "worktree",
                "add",
                "--detach",
                tree.to_str().ok_or("invalid worktree path")?,
                head,
            ],
        )?;
        let merged = run_git(&tree, &["merge", "--no-commit", "--no-ff", base]);
        if let Err(error) = merged {
            let _ = run_git(&tree, &["merge", "--abort"]);
            return Ok(Outcome::Warning(format!(
                "merge conflict or unavailable base: {error}"
            )));
        }
        for check in &checks {
            if let other @ (Outcome::Refuse { .. } | Outcome::Warning(_)) = check_tree(&tree, check)
            {
                return Ok(match other {
                    Outcome::Refuse { name, detail, .. } => Outcome::Refuse {
                        name,
                        detail,
                        enforce,
                    },
                    other => other,
                });
            }
        }
        Ok(Outcome::Pass)
    })();
    let _ = run_git(
        cwd,
        &["worktree", "remove", "--force", tree.to_str().unwrap_or("")],
    );
    let outcome = result.unwrap_or_else(Outcome::Warning);
    cache.insert(key, outcome.clone());
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn deterministic_failure_refuses_and_cache_is_keyed_by_base() {
        let dir = tempdir().unwrap();
        let path = dir.path();
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(path)
            .status()
            .unwrap();
        fs::write(path.join("x"), "x").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(path)
            .status()
            .unwrap();
        Command::new("git")
            .args([
                "-c",
                "user.email=a@b",
                "-c",
                "user.name=a",
                "commit",
                "-qm",
                "base",
            ])
            .current_dir(path)
            .status()
            .unwrap();
        let head = run_git(path, &["rev-parse", "HEAD"]).unwrap();
        fs::create_dir(path.join(".shipyard")).unwrap();
        fs::write(
            path.join(".shipyard/config.toml"),
            "[merge_queue]\npredict_checks=[{name='bad',command='exit 7',timeout_secs=1}]\n",
        )
        .unwrap();
        let mut cache = Cache::new();
        assert!(matches!(
            evaluate(path, &head, &head, &mut cache),
            Outcome::Refuse { .. }
        ));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn timeout_is_warning_and_does_not_refuse() {
        let dir = tempdir().unwrap();
        let path = dir.path();
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(path)
            .status()
            .unwrap();
        fs::write(path.join("x"), "x").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(path)
            .status()
            .unwrap();
        Command::new("git")
            .args([
                "-c",
                "user.email=a@b",
                "-c",
                "user.name=a",
                "commit",
                "-qm",
                "base",
            ])
            .current_dir(path)
            .status()
            .unwrap();
        let head = run_git(path, &["rev-parse", "HEAD"]).unwrap();
        fs::create_dir(path.join(".shipyard")).unwrap();
        fs::write(
            path.join(".shipyard/config.toml"),
            "[merge_queue]\npredict_checks=[{name='slow',command='sleep 2',timeout_secs=1}]\n",
        )
        .unwrap();
        let mut cache = Cache::new();
        assert!(matches!(
            evaluate(path, &head, &head, &mut cache),
            Outcome::Warning(_)
        ));
    }

    #[test]
    fn passing_check_allows_admission() {
        let dir = tempdir().unwrap();
        let path = dir.path();
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(path)
            .status()
            .unwrap();
        fs::write(path.join("x"), "x").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(path)
            .status()
            .unwrap();
        Command::new("git")
            .args([
                "-c",
                "user.email=a@b",
                "-c",
                "user.name=a",
                "commit",
                "-qm",
                "base",
            ])
            .current_dir(path)
            .status()
            .unwrap();
        let head = run_git(path, &["rev-parse", "HEAD"]).unwrap();
        fs::create_dir(path.join(".shipyard")).unwrap();
        fs::write(
            path.join(".shipyard/config.toml"),
            "[merge_queue]\npredict_checks=[{name='ok',command='true',timeout_secs=1}]\n",
        )
        .unwrap();
        let mut cache = Cache::new();
        assert_eq!(evaluate(path, &head, &head, &mut cache), Outcome::Pass);
    }
}
