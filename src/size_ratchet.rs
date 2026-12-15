//! Changed-file line-count ratchet gate.

use std::path::Path;
use std::process::Command;

use glob::Pattern;
use serde::Deserialize;

const DEFAULT_LIMIT: usize = 1_000;

#[derive(Debug, Default, Deserialize)]
/// Repository file-size ratchet settings.
pub struct Config {
    /// Maximum ordinary-file line count.
    pub limit: Option<usize>,
    /// Allowed growth for files already above the limit.
    pub growth: Option<usize>,
    /// Included path globs.
    pub include: Option<Vec<String>>,
    /// Excluded path globs.
    pub exclude: Option<Vec<String>>,
    /// Reviewed path-specific ceilings.
    pub exceptions: Option<Vec<Exception>>,
    /// Optional verified-port command.
    pub port_hook: Option<String>,
}

#[derive(Debug, Deserialize)]
/// A reviewed path-specific ceiling.
pub struct Exception {
    /// Repository-relative path.
    pub path: String,
    /// Maximum physical line count.
    pub max_loc: usize,
    /// Review reason recorded with the exception.
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChangedFile {
    path: String,
    base_lines: usize,
    head_lines: usize,
    binary: bool,
}

/// Run the size-ratchet gate.
pub fn run(
    cwd: &Path,
    base: &str,
    json: bool,
    out: &mut impl std::io::Write,
) -> Result<u8, String> {
    let config = read_config(cwd)?;
    // Count both sides at the fork point so the changed-file list and the base counts agree.
    let fork = git(cwd, &["merge-base", base, "HEAD"])?.trim().to_owned();
    let files = changed_files(cwd, &fork)?;
    let include = compile_patterns(config.include.as_deref().unwrap_or(&["**/*".to_owned()]))?;
    let exclude = compile_patterns(config.exclude.as_deref().unwrap_or(&[]))?;
    let limit = config.limit.unwrap_or(DEFAULT_LIMIT);
    let growth = config.growth.unwrap_or(0);
    let exceptions = config.exceptions.unwrap_or_default();
    let mut checked = 0usize;
    let mut findings = Vec::new();
    let mut hints = Vec::new();

    for file in files {
        if file.binary || !matches_patterns(&file.path, &include, &exclude) {
            continue;
        }
        checked += 1;
        let exception = exceptions.iter().find(|item| item.path == file.path);
        if exception.is_some_and(|item| file.head_lines <= item.max_loc) {
            continue;
        }
        let rule = if file.base_lines <= limit && file.head_lines > limit {
            Some("crossed limit")
        } else if file.base_lines > limit && file.head_lines > file.base_lines + growth {
            Some("grew over limit")
        } else {
            None
        };
        match rule {
            // The port hook only runs for a file that would otherwise fail.
            Some(rule) => {
                let ported = config
                    .port_hook
                    .as_deref()
                    .is_some_and(|hook| hook_passes(cwd, hook, &file.path));
                if !ported {
                    findings.push((file, rule));
                }
            }
            None if file.base_lines > limit && file.head_lines < file.base_lines => {
                hints.push(format!(
                    "hint: {} shrank from {} to {} lines; lower its recorded ceiling",
                    file.path, file.base_lines, file.head_lines
                ));
            }
            None => {}
        }
    }

    if json {
        let rows: Vec<_> = findings.iter().map(|(file, rule)| {
            serde_json::json!({"path": file.path, "base_lines": file.base_lines, "head_lines": file.head_lines, "rule": rule})
        }).collect();
        writeln!(
            out,
            "{}",
            serde_json::json!({"checked": checked, "findings": rows, "hints": hints})
        )
        .map_err(|e| e.to_string())?;
    } else {
        for (file, rule) in &findings {
            writeln!(
                out,
                "{} base={} head={} rule={}",
                file.path, file.base_lines, file.head_lines, rule
            )
            .map_err(|e| e.to_string())?;
            writeln!(out, "allow: exceptions = [{{ path = \"{}\", max_loc = {}, reason = \"reviewed reason\" }}]", file.path, file.head_lines).map_err(|e| e.to_string())?;
        }
        for hint in &hints {
            writeln!(out, "{hint}").map_err(|e| e.to_string())?;
        }
        writeln!(out, "checked {checked} changed text files").map_err(|e| e.to_string())?;
    }
    Ok(u8::from(!findings.is_empty()))
}

fn read_config(cwd: &Path) -> Result<Config, String> {
    let path = cwd.join(".shipyard/config.toml");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("could not read {}: {e}", path.display()))?;
    let table = text
        .parse::<toml::Table>()
        .map_err(|e| format!("invalid {}: {e}", path.display()))?;
    table
        .get("size_ratchet")
        .cloned()
        .map_or(Ok(Config::default()), |value| {
            value
                .try_into()
                .map_err(|e| format!("invalid [size_ratchet] in {}: {e}", path.display()))
        })
}

fn compile_patterns(values: &[String]) -> Result<Vec<Pattern>, String> {
    values
        .iter()
        .map(|value| {
            Pattern::new(value).map_err(|e| format!("invalid size-ratchet glob {value:?}: {e}"))
        })
        .collect()
}

fn matches_patterns(path: &str, include: &[Pattern], exclude: &[Pattern]) -> bool {
    include.iter().any(|pattern| pattern.matches(path))
        && !exclude.iter().any(|pattern| pattern.matches(path))
}

fn changed_files(cwd: &Path, base: &str) -> Result<Vec<ChangedFile>, String> {
    let output = git(
        cwd,
        &["diff", "--name-status", "-z", "-M", base, "HEAD", "--"],
    )?;
    let fields = output
        .split('\0')
        .filter(|field| !field.is_empty())
        .collect::<Vec<_>>();
    let mut files = Vec::new();
    let mut index = 0;
    while index < fields.len() {
        let status = fields[index];
        index += 1;
        let mut source = None;
        let path = if status.starts_with('R') || status.starts_with('C') {
            let from = fields
                .get(index)
                .ok_or_else(|| "git returned an incomplete rename record".to_owned())?;
            index += 1;
            let value = fields
                .get(index)
                .ok_or_else(|| "git returned an incomplete rename record".to_owned())?;
            index += 1;
            // A rename keeps its size history; a copy is a new file.
            if status.starts_with('R') {
                source = Some(*from);
            }
            *value
        } else {
            let value = fields
                .get(index)
                .ok_or_else(|| "git returned an incomplete status record".to_owned())?;
            index += 1;
            *value
        };
        if status.starts_with('D') {
            continue;
        }
        let numstat = git(cwd, &["diff", "--numstat", base, "HEAD", "--", path])?;
        let first = numstat.lines().next().unwrap_or_default();
        let binary = first.starts_with("-\t-");
        let base_lines = count_at(cwd, base, source.unwrap_or(path))?;
        let head_lines = count_at(cwd, "HEAD", path)?;
        files.push(ChangedFile {
            path: path.to_owned(),
            base_lines,
            head_lines,
            binary,
        });
    }
    Ok(files)
}

fn count_at(cwd: &Path, rev: &str, path: &str) -> Result<usize, String> {
    // A path absent at `rev` counts as zero lines; any other git failure is an error.
    if git(cwd, &["ls-tree", "--name-only", rev, "--", path])?
        .trim()
        .is_empty()
    {
        return Ok(0);
    }
    let output = Command::new("git")
        .args(["show", &format!("{rev}:{path}")])
        .current_dir(cwd)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout).lines().count())
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn hook_passes(cwd: &Path, hook: &str, path: &str) -> bool {
    #[cfg(windows)]
    let mut command = Command::new("cmd");
    #[cfg(not(windows))]
    let mut command = Command::new("sh");
    #[cfg(windows)]
    command.args(["/C", hook, path]);
    #[cfg(not(windows))]
    command.args(["-c", hook, "size-ratchet-port-hook", path]);
    command
        .current_dir(cwd)
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::run;
    use std::fs;
    use std::path::Path;
    use std::process::Command;
    use tempfile::TempDir;

    fn repo() -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.email", "test@example.com"]);
        git(dir.path(), &["config", "user.name", "Test"]);
        dir
    }

    fn git(dir: &Path, args: &[&str]) {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(dir)
                .status()
                .unwrap()
                .success()
        );
    }

    fn commit(dir: &Path, message: &str) {
        git(dir, &["add", "."]);
        git(dir, &["commit", "-qm", message]);
    }

    fn check(dir: &Path, config: &str) -> (u8, String) {
        fs::create_dir_all(dir.join(".shipyard")).unwrap();
        fs::write(dir.join(".shipyard/config.toml"), config).unwrap();
        let mut output = Vec::new();
        let code = run(dir, "base", false, &mut output).unwrap();
        (code, String::from_utf8(output).unwrap())
    }

    #[test]
    fn crossing_limit_fails() {
        let dir = repo();
        fs::write(dir.path().join("file.txt"), "a\n").unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        fs::write(
            dir.path().join("file.txt"),
            (0..1001).map(|_| "a\n").collect::<String>(),
        )
        .unwrap();
        commit(dir.path(), "cross");
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        assert_eq!(code, 1);
        assert!(output.contains("rule=crossed limit"));
    }

    #[test]
    fn growth_shrink_and_empty_diff_are_reported() {
        let dir = repo();
        fs::write(
            dir.path().join("file.txt"),
            (0..1002).map(|_| "a\n").collect::<String>(),
        )
        .unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        fs::write(
            dir.path().join("file.txt"),
            (0..1003).map(|_| "a\n").collect::<String>(),
        )
        .unwrap();
        commit(dir.path(), "grow");
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        assert_eq!(code, 1);
        assert!(output.contains("rule=grew over limit"));
        fs::write(
            dir.path().join("file.txt"),
            (0..1001).map(|_| "a\n").collect::<String>(),
        )
        .unwrap();
        commit(dir.path(), "shrink");
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        assert_eq!(code, 0);
        assert!(output.contains("lower its recorded ceiling"));
        fs::write(
            dir.path().join(".shipyard/config.toml"),
            "[size_ratchet]\nlimit = 1000\n",
        )
        .unwrap();
        let mut bytes = Vec::new();
        let code = run(dir.path(), "HEAD", false, &mut bytes).unwrap();
        let output = String::from_utf8(bytes).unwrap();
        assert_eq!(code, 0);
        assert!(output.contains("checked 0 changed text files"));
    }

    #[test]
    fn excludes_exceptions_and_port_hook_pass_only() {
        let dir = repo();
        fs::write(dir.path().join("fixture.txt"), "a\n").unwrap();
        fs::write(dir.path().join("ported.txt"), "a\n").unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        fs::write(
            dir.path().join("fixture.txt"),
            (0..1001).map(|_| "a\n").collect::<String>(),
        )
        .unwrap();
        fs::write(
            dir.path().join("ported.txt"),
            (0..1001).map(|_| "a\n").collect::<String>(),
        )
        .unwrap();
        commit(dir.path(), "large");
        let config = "[size_ratchet]\nlimit = 1000\nexclude = [\"fixture.txt\"]\nexceptions = [{ path = \"ported.txt\", max_loc = 1001, reason = \"mirror\" }]\n";
        let (code, _) = check(dir.path(), config);
        assert_eq!(code, 0);
        let config = "[size_ratchet]\nlimit = 1000\nport_hook = \"exit 0\"\n";
        let (code, _) = check(dir.path(), config);
        assert_eq!(code, 0);
        let config = "[size_ratchet]\nlimit = 1000\nport_hook = \"exit 1\"\n";
        let (code, output) = check(dir.path(), config);
        assert_eq!(code, 1);
        assert!(output.contains("ported.txt"));
    }

    #[test]
    fn binary_and_deleted_files_are_ignored() {
        let dir = repo();
        fs::write(
            dir.path().join("gone.txt"),
            (0..1001).map(|_| "a\n").collect::<String>(),
        )
        .unwrap();
        fs::write(dir.path().join("binary.bin"), [0, 159, 146, 150]).unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        fs::remove_file(dir.path().join("gone.txt")).unwrap();
        fs::write(dir.path().join("binary.bin"), [0, 159, 146, 150, 0, 1]).unwrap();
        commit(dir.path(), "delete and binary");
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        assert_eq!(code, 0);
        assert!(output.contains("checked 0 changed text files"));
    }

    fn big(lines: usize) -> String {
        (0..lines).map(|_| "a\n").collect()
    }

    #[test]
    fn renaming_an_over_limit_file_is_not_a_crossing() {
        let dir = repo();
        fs::write(dir.path().join("old.txt"), big(1500)).unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        git(dir.path(), &["mv", "old.txt", "new.txt"]);
        commit(dir.path(), "rename");
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        assert_eq!(code, 0, "{output}");
    }

    #[test]
    fn base_counts_use_the_fork_point_not_the_moved_base_tip() {
        let dir = repo();
        fs::write(dir.path().join("big.txt"), big(1200)).unwrap();
        commit(dir.path(), "fork");
        git(dir.path(), &["branch", "feature"]);
        fs::write(dir.path().join("big.txt"), big(800)).unwrap();
        commit(dir.path(), "main shrinks it");
        git(dir.path(), &["branch", "base"]);
        git(dir.path(), &["checkout", "-q", "feature"]);
        fs::write(dir.path().join("big.txt"), big(1200)).unwrap();
        fs::write(dir.path().join("other.txt"), "x\n").unwrap();
        commit(dir.path(), "feature touches other");
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        assert_eq!(code, 0, "{output}");
    }

    #[test]
    fn json_output_stays_one_document_and_carries_hints() {
        let dir = repo();
        fs::write(dir.path().join("file.txt"), big(1100)).unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        fs::write(dir.path().join("file.txt"), big(1050)).unwrap();
        commit(dir.path(), "shrink");
        fs::create_dir_all(dir.path().join(".shipyard")).unwrap();
        fs::write(
            dir.path().join(".shipyard/config.toml"),
            "[size_ratchet]\nlimit = 1000\n",
        )
        .unwrap();
        let mut bytes = Vec::new();
        run(dir.path(), "base", true, &mut bytes).unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).expect("the output is a single JSON document");
        assert!(value["hints"][0].as_str().unwrap().contains("file.txt"));
    }

    #[test]
    fn port_hook_runs_only_for_files_that_would_fail() {
        let dir = repo();
        fs::write(dir.path().join("small.txt"), "a\n").unwrap();
        fs::write(dir.path().join("large.txt"), "a\n").unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        fs::write(dir.path().join("small.txt"), "b\n").unwrap();
        fs::write(dir.path().join("large.txt"), big(1001)).unwrap();
        commit(dir.path(), "change");
        let log = dir.path().join("hook.log");
        let config = format!(
            "[size_ratchet]\nlimit = 1000\nport_hook = \"echo $0 $1 >> {} ; exit 0\"\n",
            log.display()
        );
        let (code, _) = check(dir.path(), &config);
        assert_eq!(code, 0);
        let calls = fs::read_to_string(&log).unwrap();
        assert!(calls.contains("large.txt"));
        assert!(!calls.contains("small.txt"));
    }
}
