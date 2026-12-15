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
    /// The path a rename came from, so its base size is the old file's size.
    source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Measured {
    path: String,
    base_lines: usize,
    head_lines: usize,
}

/// Run the size-ratchet gate.
///
/// The settings come from the merge base, never from the pull request under
/// test, so a change cannot raise its own limit. A repository with no
/// `[size_ratchet]` table at the merge base has not opted in and passes.
pub fn run(
    cwd: &Path,
    base: &str,
    json: bool,
    out: &mut impl std::io::Write,
) -> Result<u8, String> {
    let fork = merge_base(cwd, base)?;
    let text = git(
        cwd,
        &["ls-tree", "--full-tree", "--name-only", &fork, CONFIG_PATH],
    )?;
    let text = if text.trim().is_empty() {
        None
    } else {
        Some(git(cwd, &["show", &format!("{fork}:{CONFIG_PATH}")])?)
    };
    run_with_config(cwd, &fork, text.as_deref(), json, out)
}

const NOT_OPTED_IN: &str = "no [size_ratchet] table at the merge base; nothing checked";

fn merge_base(cwd: &Path, base: &str) -> Result<String, String> {
    git(cwd, &["merge-base", base, "HEAD"])
        .map(|fork| fork.trim().to_owned())
        .map_err(|error| format!("cannot find the merge base of {base} and HEAD: {error}"))
}

fn run_with_config(
    cwd: &Path,
    fork: &str,
    config_text: Option<&str>,
    json: bool,
    out: &mut impl std::io::Write,
) -> Result<u8, String> {
    let Some(config) = read_config(config_text)? else {
        if json {
            writeln!(
                out,
                "{}",
                serde_json::json!({
                    "checked": 0,
                    "findings": [],
                    "hints": [],
                    "opted_in": false,
                    "reason": NOT_OPTED_IN,
                })
            )
            .map_err(|e| e.to_string())?;
        } else {
            writeln!(out, "size-ratchet: {NOT_OPTED_IN}").map_err(|e| e.to_string())?;
        }
        return Ok(0);
    };
    let fork = fork.to_owned();
    let files = changed_files(cwd, &fork)?;
    let include = compile_patterns(config.include.as_deref().unwrap_or(&["**/*".to_owned()]))?;
    let exclude = compile_patterns(config.exclude.as_deref().unwrap_or(&[]))?;
    let limit = config.limit.unwrap_or(DEFAULT_LIMIT);
    let growth = config.growth.unwrap_or(0);
    let exceptions = config.exceptions.unwrap_or_default();
    let mut checked = 0usize;
    let mut findings = Vec::new();
    let mut hints = Vec::new();

    for changed in files {
        if !matches_patterns(&changed.path, &include, &exclude) {
            continue;
        }
        let head = blob_at(cwd, "HEAD", &changed.path)?;
        let base = blob_at(
            cwd,
            &fork,
            changed.source.as_deref().unwrap_or(&changed.path),
        )?;
        if has_nul(&head) || has_nul(&base) {
            continue;
        }
        let file = Measured {
            base_lines: line_count(&base),
            head_lines: line_count(&head),
            path: changed.path,
        };
        checked += 1;
        let exception = exceptions.iter().find(|item| item.path == file.path);
        let rule = match exception {
            // The reviewed ceiling is absolute, below the limit as well as
            // above it: neither the limit nor the growth allowance raises it.
            Some(item) if file.head_lines > item.max_loc => Some("over exception ceiling"),
            None if file.base_lines <= limit && file.head_lines > limit => Some("crossed limit"),
            None if file.base_lines > limit && file.head_lines > file.base_lines + growth => {
                Some("grew over limit")
            }
            Some(_) | None => None,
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
                    "hint: {} shrank from {} to {} lines; lower its exception ceiling if it has one",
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
            writeln!(
                out,
                "hint: to record a reviewed ceiling, add this to {CONFIG_PATH} on the base branch \
                 (replace an existing entry for the path; write the real reason):\n\
                 [[size_ratchet.exceptions]]\n\
                 path = {}\n\
                 max_loc = {}\n\
                 reason = \"reviewed reason\"",
                toml_string(&file.path),
                file.head_lines
            )
            .map_err(|e| e.to_string())?;
        }
        for hint in &hints {
            writeln!(out, "{hint}").map_err(|e| e.to_string())?;
        }
        writeln!(out, "checked {checked} changed text files").map_err(|e| e.to_string())?;
    }
    Ok(u8::from(!findings.is_empty()))
}

/// `value` as a TOML basic string, so a pasted exception stays valid for any path.
fn toml_string(value: &str) -> String {
    toml::Value::String(value.to_owned()).to_string()
}

const CONFIG_PATH: &str = ".shipyard/config.toml";

/// The `[size_ratchet]` settings in `text`; `None` when the repository has not opted in.
fn read_config(text: Option<&str>) -> Result<Option<Config>, String> {
    let Some(text) = text else {
        return Ok(None);
    };
    let table = text
        .parse::<toml::Table>()
        .map_err(|e| format!("invalid {CONFIG_PATH}: {e}"))?;
    table
        .get("size_ratchet")
        .cloned()
        .map(|value| {
            value
                .try_into()
                .map_err(|e| format!("invalid [size_ratchet] in {CONFIG_PATH}: {e}"))
        })
        .transpose()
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

/// The non-deleted, non-submodule paths changed since `base`, renames mapped to their source.
fn changed_files(cwd: &Path, base: &str) -> Result<Vec<ChangedFile>, String> {
    let output = git(cwd, &["diff", "--raw", "-z", "-M", base, "HEAD", "--"])?;
    let mut fields = output.split('\0').filter(|field| !field.is_empty());
    let mut files = Vec::new();
    while let Some(meta) = fields.next() {
        // ":<old mode> <new mode> <old sha> <new sha> <status>"
        let parts = meta.trim_start_matches(':').split(' ').collect::<Vec<_>>();
        let (new_mode, status) = match parts.as_slice() {
            [_, new_mode, _, _, status] => (*new_mode, *status),
            _ => return Err(format!("git returned an unreadable diff record {meta:?}")),
        };
        let renamed = status.starts_with('R') || status.starts_with('C');
        let first = fields
            .next()
            .ok_or_else(|| "git returned an incomplete diff record".to_owned())?;
        let (source, path) = if renamed {
            let to = fields
                .next()
                .ok_or_else(|| "git returned an incomplete rename record".to_owned())?;
            // A rename keeps its size history; a copy is a new file.
            (status.starts_with('R').then(|| first.to_owned()), to)
        } else {
            (None, first)
        };
        if status.starts_with('D') || new_mode == "160000" {
            continue;
        }
        files.push(ChangedFile {
            path: path.to_owned(),
            source,
        });
    }
    Ok(files)
}

/// The blob at `rev:path` as stored, or empty when the path is absent at `rev`.
///
/// Read with `cat-file`, which applies no `.gitattributes` (no `binary`,
/// `-diff`, text conversion or filter), so a change cannot reclassify its own
/// files. Any git failure other than an absent path is an error.
fn blob_at(cwd: &Path, rev: &str, path: &str) -> Result<Vec<u8>, String> {
    let spec = format!("{rev}:{path}");
    let exists = Command::new("git")
        .args(["cat-file", "-e", &spec])
        .current_dir(cwd)
        .output()
        .map_err(|e| e.to_string())?;
    if !exists.status.success() {
        let tree = git(
            cwd,
            &[
                "ls-tree",
                "--name-only",
                rev,
                "--",
                &format!(":(top,literal){path}"),
            ],
        )?;
        if tree.trim().is_empty() {
            return Ok(Vec::new());
        }
        return Err(String::from_utf8_lossy(&exists.stderr).trim().to_owned());
    }
    let output = Command::new("git")
        .args(["cat-file", "blob", &spec])
        .current_dir(cwd)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    Ok(output.stdout)
}

/// Git's own binary test: a NUL byte in the first 8000 bytes of the content.
fn has_nul(bytes: &[u8]) -> bool {
    bytes.iter().take(8000).any(|byte| *byte == 0)
}

fn line_count(bytes: &[u8]) -> usize {
    String::from_utf8_lossy(bytes).lines().count()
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
        let mut output = Vec::new();
        let fork = super::merge_base(dir, "base").unwrap();
        let code = super::run_with_config(dir, &fork, Some(config), false, &mut output).unwrap();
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
        assert!(output.contains("lower its exception ceiling"));
        let mut bytes = Vec::new();
        let code = super::run_with_config(
            dir.path(),
            "HEAD",
            Some("[size_ratchet]\nlimit = 1000\n"),
            false,
            &mut bytes,
        )
        .unwrap();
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
        let mut bytes = Vec::new();
        let fork = super::merge_base(dir.path(), "base").unwrap();
        super::run_with_config(
            dir.path(),
            &fork,
            Some("[size_ratchet]\nlimit = 1000\n"),
            true,
            &mut bytes,
        )
        .unwrap();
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

    #[test]
    fn submodule_pointer_and_excluded_paths_never_error() {
        let dir = repo();
        fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        let sub = tempfile::tempdir().unwrap();
        git(sub.path(), &["init", "-q"]);
        git(sub.path(), &["config", "user.email", "t@example.com"]);
        git(sub.path(), &["config", "user.name", "T"]);
        fs::write(sub.path().join("s.txt"), "s\n").unwrap();
        commit(sub.path(), "sub");
        let url = sub.path().to_str().unwrap();
        git(
            dir.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                url,
                "vendor",
            ],
        );
        fs::write(dir.path().join("gen.txt"), big(1500)).unwrap();
        commit(dir.path(), "submodule and generated");
        let (code, output) = check(
            dir.path(),
            "[size_ratchet]\nlimit = 1000\nexclude = [\"gen.txt\"]\n",
        );
        assert_eq!(code, 0, "{output}");
        assert!(output.contains("checked 1 changed text files"), "{output}");
    }

    #[test]
    fn the_printed_exception_is_valid_toml_for_any_path() {
        let dir = repo();
        fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        fs::write(dir.path().join("q\"x.txt"), big(1001)).unwrap();
        commit(dir.path(), "odd name");
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        assert_eq!(code, 1);
        let start = output
            .lines()
            .position(|l| l == "[[size_ratchet.exceptions]]")
            .expect("the hint prints the exception table header on its own line");
        let block: Vec<&str> = output.lines().skip(start).take(4).collect();
        let parsed: toml::Table = block
            .join("\n")
            .parse()
            .expect("the printed block is valid, copyable TOML");
        let entry = &parsed["size_ratchet"]["exceptions"][0];
        assert_eq!(entry["path"].as_str(), Some("q\"x.txt"));
        assert_eq!(entry["max_loc"].as_integer(), Some(1001));
        assert!(entry["reason"].as_str().is_some());
        assert!(
            output.contains("hint: to record a reviewed ceiling"),
            "{output}"
        );
    }

    #[test]
    fn the_growth_allowance_never_raises_a_reviewed_ceiling() {
        let dir = repo();
        fs::write(dir.path().join("big.txt"), big(1100)).unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        fs::write(dir.path().join("big.txt"), big(1150)).unwrap();
        commit(dir.path(), "grow");
        let config = "[size_ratchet]\nlimit = 1000\ngrowth = 100\nexceptions = [{ path = \"big.txt\", max_loc = 1100, reason = \"mirror\" }]\n";
        let (code, output) = check(dir.path(), config);
        assert_eq!(code, 1, "{output}");
        assert!(output.contains("rule=over exception ceiling"), "{output}");
    }

    /// 2252-r1-f1: `git diff --numstat` honours a `.gitattributes` the change
    /// itself adds, so marking a text file binary skipped it.
    #[test]
    fn a_planted_gitattributes_cannot_make_a_text_file_binary() {
        let dir = repo();
        fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        fs::write(dir.path().join(".gitattributes"), "*.txt binary -diff\n").unwrap();
        fs::write(dir.path().join("a.txt"), big(1500)).unwrap();
        commit(dir.path(), "mark the file binary and cross the limit");
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        assert_eq!(code, 1, "{output}");
        assert!(
            output.contains("a.txt base=1 head=1500 rule=crossed limit"),
            "{output}"
        );
    }

    /// A file whose content really is binary is still skipped.
    #[test]
    fn content_with_a_nul_byte_is_binary_whatever_the_attributes_say() {
        let dir = repo();
        fs::write(dir.path().join("b.dat"), [0u8, 1, 2]).unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        fs::write(dir.path().join(".gitattributes"), "*.dat text\n").unwrap();
        let mut bytes = vec![0u8];
        bytes.extend(big(1500).into_bytes());
        fs::write(dir.path().join("b.dat"), bytes).unwrap();
        commit(dir.path(), "binary content forced to text");
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        assert_eq!(code, 0, "{output}");
    }

    /// 2252-r1-f2: a ceiling below the global limit binds too.
    #[test]
    fn an_exception_ceiling_below_the_limit_is_enforced() {
        let dir = repo();
        fs::write(dir.path().join("m.txt"), big(100)).unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        fs::write(dir.path().join("m.txt"), big(300)).unwrap();
        commit(
            dir.path(),
            "grow past the reviewed ceiling, under the limit",
        );
        let config = "[size_ratchet]\nlimit = 1000\nexceptions = [{ path = \"m.txt\", max_loc = 200, reason = \"reviewed\" }]\n";
        let (code, output) = check(dir.path(), config);
        assert_eq!(code, 1, "{output}");
        assert!(output.contains("rule=over exception ceiling"), "{output}");
        let within = "[size_ratchet]\nlimit = 1000\nexceptions = [{ path = \"m.txt\", max_loc = 300, reason = \"reviewed\" }]\n";
        assert_eq!(check(dir.path(), within).0, 0);
    }

    /// 2252-r1-f3: `--json` always prints one JSON document.
    #[test]
    fn json_without_the_table_prints_the_structured_opt_out() {
        let dir = repo();
        fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        fs::write(dir.path().join("a.txt"), big(1500)).unwrap();
        commit(dir.path(), "large");
        let fork = super::merge_base(dir.path(), "base").unwrap();
        let mut bytes = Vec::new();
        let code = super::run_with_config(dir.path(), &fork, None, true, &mut bytes).unwrap();
        assert_eq!(code, 0);
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).expect("the opt-out is one JSON document");
        assert_eq!(value["opted_in"], false);
        assert_eq!(value["checked"], 0);
        assert!(value["findings"].as_array().unwrap().is_empty());
        assert!(value["reason"].as_str().unwrap().contains("[size_ratchet]"));
    }

    #[test]
    fn an_unrelated_base_names_the_merge_base_failure() {
        let dir = repo();
        fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        commit(dir.path(), "base");
        let mut out = Vec::new();
        let error = run(dir.path(), "no-such-base", false, &mut out).unwrap_err();
        assert!(
            error.contains("cannot find the merge base of no-such-base"),
            "{error}"
        );
    }

    fn write_config(dir: &Path, text: &str) {
        fs::create_dir_all(dir.join(".shipyard")).unwrap();
        fs::write(dir.join(".shipyard/config.toml"), text).unwrap();
    }

    #[test]
    fn a_change_cannot_raise_its_own_limit() {
        let dir = repo();
        write_config(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        commit(dir.path(), "base with config");
        git(dir.path(), &["branch", "base"]);
        write_config(dir.path(), "[size_ratchet]\nlimit = 5000\n");
        fs::write(dir.path().join("big.txt"), big(1500)).unwrap();
        commit(dir.path(), "raise the limit and cross the old one");
        let mut out = Vec::new();
        let code = run(dir.path(), "base", false, &mut out).unwrap();
        assert_eq!(code, 1, "{}", String::from_utf8_lossy(&out));
    }

    #[test]
    fn a_repository_without_the_table_has_not_opted_in() {
        let dir = repo();
        write_config(dir.path(), "[validation]\n");
        fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        fs::write(dir.path().join("big.txt"), big(1500)).unwrap();
        commit(dir.path(), "large");
        let mut out = Vec::new();
        assert_eq!(run(dir.path(), "base", false, &mut out).unwrap(), 0);
        assert!(String::from_utf8_lossy(&out).contains("nothing checked"));
    }

    #[test]
    fn a_path_with_pathspec_magic_is_taken_literally() {
        let dir = repo();
        fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        fs::write(dir.path().join("a*.txt"), big(1001)).unwrap();
        commit(dir.path(), "glob-named file");
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        assert_eq!(code, 1, "{output}");
        assert!(output.contains("a*.txt base=0 head=1001"), "{output}");
    }

    #[test]
    fn running_from_a_subdirectory_checks_the_same_files() {
        let dir = repo();
        write_config(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        fs::create_dir_all(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/a.txt"), "a\n").unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        fs::write(dir.path().join("sub/a.txt"), big(1500)).unwrap();
        commit(dir.path(), "cross");
        let mut out = Vec::new();
        let code = run(&dir.path().join("sub"), "base", false, &mut out).unwrap();
        assert_eq!(code, 1, "{}", String::from_utf8_lossy(&out));
    }
}
