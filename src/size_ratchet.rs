//! Changed-file line-count ratchet gate.

use std::path::Path;
use std::process::Command;

use glob::Pattern;
use serde::Deserialize;

const DEFAULT_LIMIT: usize = 1_000;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChangedFile {
    path: String,
    /// The base blob, or none for a new path (including a file that replaces a
    /// directory or a submodule), so the baseline is the diff's own record.
    old: Option<String>,
    new: String,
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
    let (fork, head) = revisions(cwd, base)?;
    let text = policy_text(cwd, &fork)?;
    run_with_config(cwd, &fork, &head, text.as_deref(), json, out)
}

/// The tracked policy at `fork`, read as the committed bytes: the blob id comes
/// from the tree, and `cat-file` applies no attributes, textconv or filter, so a
/// checkout cannot change what the TOML parser sees.
fn policy_text(cwd: &Path, fork: &str) -> Result<Option<String>, String> {
    let listing = git(cwd, &["ls-tree", "--full-tree", fork, "--", CONFIG_PATH])?;
    let Some(line) = listing.lines().next() else {
        return Ok(None);
    };
    let sha = match line
        .split_once('\t')
        .map(|(meta, _)| meta.split(' ').collect::<Vec<_>>())
    {
        Some(meta) if matches!(meta[..], ["100644" | "100755", "blob", _]) => meta[2],
        _ => {
            return Err(format!(
                "{CONFIG_PATH} is not a regular file at the merge base"
            ));
        }
    };
    String::from_utf8(blob(cwd, sha)?)
        .map(Some)
        .map_err(|_| format!("{CONFIG_PATH} is not valid UTF-8"))
}

const NOT_OPTED_IN: &str = "no [size_ratchet] table at the merge base; nothing checked";

/// The merge base of `base` and the head, and the head itself, both resolved
/// once: every later read names these commits, never `HEAD`, so a checkout
/// that changes during the run cannot mix revisions.
fn revisions(cwd: &Path, base: &str) -> Result<(String, String), String> {
    let head = git(cwd, &["rev-parse", "--verify", "HEAD^{commit}"])?
        .trim()
        .to_owned();
    // `base` is caller text: resolve it to one commit with option parsing off,
    // so a value shaped like an option cannot select another operation.
    let base = git(
        cwd,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{base}^{{commit}}"),
        ],
    )
    .map_err(|error| format!("cannot resolve base {base}: {error}"))?;
    let bases = git(cwd, &["merge-base", "--all", base.trim(), &head]).map_err(|error| {
        format!(
            "cannot find the merge base of {} and HEAD: {error}",
            base.trim()
        )
    })?;
    let mut bases = bases.lines().map(str::trim).filter(|line| !line.is_empty());
    let fork = match (bases.next(), bases.next()) {
        (Some(fork), None)
            if fork.len() >= 40 && fork.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            fork
        }
        (Some(_), Some(_)) => {
            return Err(
                "the merge base is ambiguous: more than one best common ancestor".to_owned(),
            );
        }
        other => return Err(format!("merge-base returned an unexpected value {other:?}")),
    };
    Ok((fork.to_owned(), head))
}

fn run_with_config(
    cwd: &Path,
    fork: &str,
    head: &str,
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
    let files = changed_files(cwd, &fork, head)?;
    let include = compile_patterns(config.include.as_deref().unwrap_or(&["**/*".to_owned()]))?;
    let exclude = compile_patterns(config.exclude.as_deref().unwrap_or(&[]))?;
    let limit = config.limit.unwrap_or(DEFAULT_LIMIT);
    let growth = config.growth.unwrap_or(0);
    let mut checked = 0usize;
    let mut findings: Vec<(Measured, &str)> = Vec::new();
    for changed in files {
        if !matches_patterns(&changed.path, &include, &exclude) {
            continue;
        }
        let new = blob(cwd, &changed.new)?;
        let old = changed
            .old
            .as_deref()
            .map_or(Ok(Vec::new()), |sha| blob(cwd, sha))?;
        // A binary head is skipped; a binary base under a text head is a new
        // file with no lines, so replacing a binary with a large text file counts.
        if has_nul(&new) {
            continue;
        }
        let old = if has_nul(&old) { Vec::new() } else { old };
        let file = Measured {
            base_lines: line_count(&old),
            head_lines: line_count(&new),
            path: changed.path,
        };
        checked += 1;
        let rule = if file.base_lines <= limit && file.head_lines > limit {
            Some("crossed limit")
        } else if file.base_lines > limit
            && file.head_lines > file.base_lines.saturating_add(growth)
        {
            Some("grew over limit")
        } else {
            None
        };
        if let Some(rule) = rule {
            findings.push((file, rule));
        }
    }

    if json {
        let rows: Vec<_> = findings.iter().map(|(file, rule)| {
            serde_json::json!({"path": file.path, "base_lines": file.base_lines, "head_lines": file.head_lines, "rule": rule})
        }).collect();
        writeln!(
            out,
            "{}",
            serde_json::json!({"checked": checked, "findings": rows})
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
        }
        writeln!(out, "checked {checked} changed text files").map_err(|e| e.to_string())?;
    }
    Ok(u8::from(!findings.is_empty()))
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
    let config: Option<Config> = table
        .get("size_ratchet")
        .cloned()
        .map(|value| {
            value
                .try_into()
                .map_err(|e| format!("invalid [size_ratchet] in {CONFIG_PATH}: {e}"))
        })
        .transpose()?;
    Ok(config)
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

/// The one raw-diff invocation. `--ignore-submodules=none` overrides any
/// `diff.ignoreSubmodules` or `submodule.<name>.ignore` setting at the
/// enumeration boundary, so a gitlink replaced by a file is always listed.
const DIFF_FLAGS: &[&str] = &[
    "diff",
    "--raw",
    "--no-abbrev",
    "--ignore-submodules=none",
    "-z",
    "--no-renames",
    "--no-relative",
];

/// The non-deleted, non-submodule paths changed since `base`, with their blob ids.
fn changed_files(cwd: &Path, base: &str, head: &str) -> Result<Vec<ChangedFile>, String> {
    // `--no-relative` makes the listing repository-wide whatever `diff.relative`
    // says, and paths stay the root-relative names every blob read uses.
    let args = DIFF_FLAGS
        .iter()
        .copied()
        .chain([base, head, "--"])
        .collect::<Vec<_>>();
    let output = git_raw(cwd, &args)?;
    let mut fields = output
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty());
    let mut files = Vec::new();
    while let Some(meta) = fields.next() {
        // ":<old mode> <new mode> <old sha> <new sha> <status>"
        let meta = String::from_utf8_lossy(meta);
        let parts = meta.trim_start_matches(':').split(' ').collect::<Vec<_>>();
        let (old_mode, new_mode, old_sha, new_sha, status) = match parts.as_slice() {
            [old_mode, new_mode, old_sha, new_sha, status] => {
                (*old_mode, *new_mode, *old_sha, *new_sha, *status)
            }
            _ => return Err(format!("git returned an unreadable diff record {meta:?}")),
        };
        let path = fields
            .next()
            .ok_or_else(|| "git returned an incomplete diff record".to_owned())?;
        // Only regular head files are measured: a symlink blob holds its target
        // path, not file content, and a gitlink holds no blob at all.
        if status.starts_with('D') || !is_regular_mode(new_mode) {
            continue;
        }
        // Renames are not followed: a moved file is a new path with no history,
        // as is an add, or a directory, submodule or symlink replaced by a file.
        // The baseline is the base file only when that was a regular file.
        let absent = !is_regular_mode(old_mode) || old_sha.bytes().all(|byte| byte == b'0');
        files.push(ChangedFile {
            path: utf8_path(path)?,
            old: (!absent).then(|| old_sha.to_owned()),
            new: new_sha.to_owned(),
        });
    }
    Ok(files)
}

/// A regular file tree mode (plain or executable), as opposed to a symlink
/// (120000), gitlink (160000) or the all-zero mode of an absent side.
fn is_regular_mode(mode: &str) -> bool {
    matches!(mode, "100644" | "100755")
}

/// `bytes` as a path, or an error: a path that is not valid UTF-8 cannot be
/// matched, excluded or read back by name without collapsing distinct Git paths
/// into one lossy string, so the gate refuses it before any decision.
fn utf8_path(bytes: &[u8]) -> Result<String, String> {
    String::from_utf8(bytes.to_vec()).map_err(|_| {
        format!(
            "refusing a path that is not valid UTF-8: {:?}",
            String::from_utf8_lossy(bytes)
        )
    })
}

/// The blob with object id `sha` as stored.
///
/// Read with `cat-file`, which applies no `.gitattributes` (no `binary`,
/// `-diff`, text conversion or filter), so a change cannot reclassify its own
/// files. A failed read is an error, never an empty file.
fn blob(cwd: &Path, sha: &str) -> Result<Vec<u8>, String> {
    git_raw(cwd, &["cat-file", "blob", sha])
}

/// Git's own binary test: a NUL byte in the first 8000 bytes of the content.
fn has_nul(bytes: &[u8]) -> bool {
    bytes.iter().take(8000).any(|byte| *byte == 0)
}

fn line_count(bytes: &[u8]) -> usize {
    String::from_utf8_lossy(bytes).lines().count()
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    git_raw(cwd, args).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

fn git_raw(cwd: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    // Replacement refs would substitute other objects under the same ids.
    let output = Command::new("git")
        .args(args)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .current_dir(cwd)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    Ok(output.stdout)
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
        let (fork, head) = super::revisions(dir, "base").unwrap();
        let code =
            super::run_with_config(dir, &fork, &head, Some(config), false, &mut output).unwrap();
        (code, String::from_utf8(output).unwrap())
    }

    #[test]
    fn crossing_limit_fails() {
        let dir = scenario(&[("file.txt", text(1))], &[("file.txt", text(1001))]);
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        assert_eq!(code, 1);
        assert!(output.contains("rule=crossed limit"));
    }

    #[test]
    fn growth_shrink_and_empty_diff_are_reported() {
        let dir = scenario(&[("file.txt", text(1002))], &[("file.txt", text(1003))]);
        let limit = "[size_ratchet]\nlimit = 1000\n";
        let (code, output) = check(dir.path(), limit);
        assert_eq!(code, 1);
        assert!(output.contains("rule=grew over limit"));
        fs::write(dir.path().join("file.txt"), big(1001)).unwrap();
        commit(dir.path(), "shrink");
        assert_eq!(check(dir.path(), limit).0, 0);
        let mut bytes = Vec::new();
        let code =
            super::run_with_config(dir.path(), "HEAD", "HEAD", Some(limit), false, &mut bytes);
        assert_eq!(code.unwrap(), 0);
        assert!(
            String::from_utf8(bytes)
                .unwrap()
                .contains("checked 0 changed text files")
        );
    }

    #[test]
    fn excludes_pass_only_what_they_name() {
        let dir = scenario(
            &[("fixture.txt", text(1)), ("ported.txt", text(1))],
            &[("fixture.txt", text(1001)), ("ported.txt", text(1001))],
        );
        let both = "[size_ratchet]\nlimit = 1000\nexclude = [\"*.txt\"]\n";
        assert_eq!(check(dir.path(), both).0, 0);
        let one = "[size_ratchet]\nlimit = 1000\nexclude = [\"fixture.txt\"]\n";
        let (code, output) = check(dir.path(), one);
        assert_eq!(code, 1, "{output}");
        assert!(output.contains("ported.txt") && !output.contains("fixture.txt base"));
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

    /// 2252-r9-f1 (descoped): renames are not followed, so a moved over-limit
    /// file is a new file and crosses the limit.
    #[test]
    fn a_renamed_over_limit_file_is_measured_as_new() {
        let dir = repo();
        fs::write(dir.path().join("old.txt"), big(1500)).unwrap();
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        git(dir.path(), &["mv", "old.txt", "new.txt"]);
        commit(dir.path(), "rename");
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        assert_eq!(code, 1, "{output}");
        assert!(output.contains("new.txt base=0 head=1500"), "{output}");
    }

    /// 2252-r9-f2: two best common ancestors are refused, never picked between.
    #[test]
    fn an_ambiguous_merge_base_is_refused() {
        let dir = scenario(&[("a.txt", text(1))], &[]);
        for name in ["x", "y"] {
            git(dir.path(), &["switch", "-q", "-c", name, "base"]);
            fs::write(dir.path().join(format!("{name}.txt")), "x\n").unwrap();
            commit(dir.path(), name);
        }
        git(dir.path(), &["switch", "-q", "-c", "m1", "x"]);
        git(dir.path(), &["merge", "-q", "--no-edit", "y"]);
        git(dir.path(), &["switch", "-q", "-c", "m2", "y"]);
        git(dir.path(), &["merge", "-q", "--no-edit", "x"]);
        git(dir.path(), &["branch", "-f", "base", "m1"]);
        let error = super::revisions(dir.path(), "base").unwrap_err();
        assert!(error.contains("ambiguous"), "{error}");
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
    fn json_output_is_one_document_with_its_findings() {
        let dir = scenario(&[("file.txt", text(1))], &[("file.txt", text(1050))]);
        let (fork, head) = super::revisions(dir.path(), "base").unwrap();
        let mut bytes = Vec::new();
        let config = Some("[size_ratchet]\nlimit = 1000\n");
        super::run_with_config(dir.path(), &fork, &head, config, true, &mut bytes).unwrap();
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).expect("the output is a single JSON document");
        assert_eq!(value["findings"][0]["path"], "file.txt");
    }

    #[test]
    fn submodule_pointer_and_excluded_paths_never_error() {
        let dir = scenario(&[("a.txt", text(1))], &[]);
        add_submodule(dir.path());
        fs::write(dir.path().join("gen.txt"), big(1500)).unwrap();
        commit(dir.path(), "submodule and generated");
        let config = "[size_ratchet]\nlimit = 1000\nexclude = [\"gen.txt\"]\n";
        let (code, output) = check(dir.path(), config);
        assert_eq!(code, 0, "{output}");
        assert!(output.contains("checked 1 changed text files"), "{output}");
    }

    /// 2252-r2-f2: the enumeration overrides every submodule ignore setting. The
    /// behaviour cannot be told apart on every Git version, so the invocation
    /// itself is pinned.
    #[test]
    fn the_enumeration_overrides_submodule_ignore_settings() {
        assert!(super::DIFF_FLAGS.contains(&"--ignore-submodules=none"));
    }

    /// A custom include and a nondefault limit committed at the base decide the result.
    #[test]
    fn a_custom_include_and_a_nondefault_limit_control_the_result() {
        let dir = scenario(
            &[("src/a.txt", text(50)), ("other/b.txt", text(50))],
            &[("src/a.txt", text(150)), ("other/b.txt", text(150))],
        );
        let (code, output) = check(
            dir.path(),
            "[size_ratchet]\nlimit = 100\ninclude = [\"src/**\"]\n",
        );
        assert_eq!(code, 1, "{output}");
        assert!(
            output.contains("src/a.txt") && !output.contains("other/b.txt"),
            "{output}"
        );
        assert_eq!(check(dir.path(), "[size_ratchet]\nlimit = 1000\n").0, 0);
    }

    /// 2252-r7-f1: the policy is read as committed, whatever the attributes and
    /// textconv settings say, and a committed policy is applied end to end.
    #[test]
    fn the_tracked_policy_is_read_as_committed_bytes() {
        let dir = scenario(
            &[
                (
                    ".shipyard/config.toml",
                    b"[size_ratchet]\nlimit = 100\n".to_vec(),
                ),
                (
                    ".gitattributes",
                    b".shipyard/config.toml diff=conv\n".to_vec(),
                ),
                ("a.txt", text(50)),
            ],
            &[("a.txt", text(150))],
        );
        git(
            dir.path(),
            &["config", "diff.conv.textconv", "echo [nothing]; true"],
        );
        let mut out = Vec::new();
        let code = run(dir.path(), "base", false, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(code, 1, "{out}");
        assert!(
            out.contains("a.txt base=50 head=150 rule=crossed limit"),
            "{out}"
        );
    }

    /// 2252-r8-f1: a symbolic link at the policy path is not configuration.
    #[cfg(unix)]
    #[test]
    fn a_symlink_at_the_policy_path_is_refused() {
        let dir = scenario(&[("a.txt", text(1))], &[]);
        fs::create_dir_all(dir.path().join(".shipyard")).unwrap();
        std::os::unix::fs::symlink("#x", dir.path().join(".shipyard/config.toml")).unwrap();
        commit(dir.path(), "policy as a link");
        git(dir.path(), &["branch", "-f", "base"]);
        let error = run(dir.path(), "base", false, &mut Vec::new()).unwrap_err();
        assert!(error.contains("not a regular file"), "{error}");
    }

    /// 2252-r3-f5: a misspelt setting is refused.
    #[test]
    fn unknown_settings_are_refused() {
        let error = super::read_config(Some("[size_ratchet]\nlimt = 5\n")).unwrap_err();
        assert!(error.contains("unknown field"), "{error}");
        let error = super::read_config(Some("[size_ratchet]\nexceptions = []\n")).unwrap_err();
        assert!(error.contains("unknown field"), "{error}");
    }

    /// 2252-r5-f1 and r5-f2: an option-shaped base is refused, and replacement
    /// refs cannot substitute the blobs the gate reads.
    #[test]
    fn the_base_is_verified_and_replacement_objects_are_ignored() {
        let dir = scenario(&[("a.txt", text(1))], &[("a.txt", text(1500))]);
        assert!(super::revisions(dir.path(), "--all").is_err());
        fs::write(dir.path().join("small.txt"), "x\n").unwrap();
        let hash = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        let small = hash(&["hash-object", "-w", "small.txt"]);
        let big = hash(&["rev-parse", "HEAD:a.txt"]);
        git(dir.path(), &["replace", &big, &small]);
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        assert_eq!(code, 1, "{output}");
    }

    /// 2252-r3-f6 and r4-f1: a file replacing a directory is a new file, and a
    /// blob that cannot be read is an error, never an empty file.
    #[test]
    fn a_file_replacing_a_directory_is_new_and_an_unreadable_blob_errors() {
        for (lines, code) in [(10, 0), (1500, 1)] {
            let dir = scenario(&[("dir/x.txt", text(3))], &[]);
            fs::remove_dir_all(dir.path().join("dir")).unwrap();
            fs::write(dir.path().join("dir"), big(lines)).unwrap();
            commit(dir.path(), "replace the directory with a file");
            assert_eq!(check(dir.path(), "[size_ratchet]\nlimit = 1000\n").0, code);
        }
        let dir = scenario(&[("a.txt", text(1))], &[]);
        assert!(super::blob(dir.path(), &"1".repeat(40)).is_err());
    }

    /// 2252-r3-f9: an over-limit file without an exception may grow by exactly
    /// the allowance and no more.
    #[test]
    fn the_growth_allowance_applies_to_an_ordinary_over_limit_file() {
        let config = "[size_ratchet]\nlimit = 1000\ngrowth = 50\n";
        for (head, code) in [(1150, 0), (1151, 1)] {
            let dir = scenario(&[("big.txt", text(1100))], &[("big.txt", text(head))]);
            assert_eq!(check(dir.path(), config).0, code, "head {head}");
        }
    }

    /// A repository whose `base` branch holds `before`, and whose head holds
    /// `after` on top of it.
    fn scenario(before: &[(&str, Vec<u8>)], after: &[(&str, Vec<u8>)]) -> TempDir {
        let dir = repo();
        let write = |files: &[(&str, Vec<u8>)]| {
            for (name, bytes) in files {
                let path = dir.path().join(name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, bytes).unwrap();
            }
        };
        write(before);
        commit(dir.path(), "base");
        git(dir.path(), &["branch", "base"]);
        if !after.is_empty() {
            write(after);
            commit(dir.path(), "change");
        }
        dir
    }

    fn text(lines: usize) -> Vec<u8> {
        big(lines).into_bytes()
    }

    /// Add a one-file submodule at `vendor` to the repository at `dir`.
    fn add_submodule(dir: &Path) {
        let sub = repo();
        fs::write(sub.path().join("s.txt"), "s\n").unwrap();
        commit(sub.path(), "sub");
        let url = sub.path().to_str().unwrap();
        let add = [
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            url,
            "vendor",
        ];
        git(dir, &add);
    }

    const CONFIG_FILE: &str = ".shipyard/config.toml";
    /// 2252-r3-f2: a binary replaced by a large text file is measured with an
    /// empty baseline.
    #[test]
    fn a_binary_replaced_by_oversized_text_is_measured_as_new() {
        let dir = scenario(&[("b.dat", vec![0u8, 1, 2])], &[("b.dat", text(1500))]);
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        assert_eq!(code, 1, "{output}");
        assert!(
            output.contains("b.dat base=0 head=1500 rule=crossed limit"),
            "{output}"
        );
    }

    /// 2252-r2-f2: a submodule replaced by a file keeps old mode 160000.
    #[test]
    fn a_submodule_replaced_by_a_file_is_measured_as_a_new_file() {
        let dir = repo();
        fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        commit(dir.path(), "seed");
        add_submodule(dir.path());
        commit(dir.path(), "base with a submodule");
        git(dir.path(), &["branch", "base"]);
        git(dir.path(), &["rm", "-qf", "vendor"]);
        let _ = fs::remove_dir_all(dir.path().join(".git/modules/vendor"));
        fs::write(dir.path().join("vendor"), big(1500)).unwrap();
        commit(dir.path(), "replace the submodule with a large file");
        // 2252-r2-f2: submodule ignore settings must not hide the replacement.
        git(dir.path(), &["config", "diff.ignoreSubmodules", "all"]);
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        assert_eq!(code, 1, "{output}");
        assert!(
            output.contains("vendor base=0 head=1500 rule=crossed limit"),
            "{output}"
        );
    }

    /// 2252-r10-f1: a symlink blob holds its target path, so it is not a baseline.
    #[cfg(unix)]
    #[test]
    fn a_symlink_replaced_by_a_file_is_measured_as_a_new_file() {
        let dir = repo();
        fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        std::os::unix::fs::symlink("a.txt", dir.path().join("link")).unwrap();
        commit(dir.path(), "base with a symlink");
        git(dir.path(), &["branch", "base"]);
        fs::remove_file(dir.path().join("link")).unwrap();
        fs::write(dir.path().join("link"), "one line\n").unwrap();
        commit(dir.path(), "replace the symlink with a file");
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 0\n");
        assert_eq!(code, 1, "{output}");
        assert!(output.contains("link base=0 head=1"), "{output}");
    }

    /// 2252-r10-f1: a head symlink is not file content and never counts.
    #[cfg(unix)]
    #[test]
    fn a_head_symlink_does_not_count_toward_the_limit() {
        let dir = repo();
        fs::write(dir.path().join("a.txt"), "a\n").unwrap();
        commit(dir.path(), "seed");
        git(dir.path(), &["branch", "base"]);
        std::os::unix::fs::symlink("a.txt", dir.path().join("link")).unwrap();
        commit(dir.path(), "add a symlink");
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 0\n");
        assert_eq!(code, 0, "{output}");
    }

    /// 2252-r1-f1: `git diff --numstat` honours a `.gitattributes` the change
    /// itself adds, so marking a text file binary skipped it.
    #[test]
    fn a_planted_gitattributes_cannot_make_a_text_file_binary() {
        let dir = scenario(
            &[("a.txt", text(1))],
            &[
                (".gitattributes", b"*.txt binary -diff\n".to_vec()),
                ("a.txt", text(1500)),
            ],
        );
        let (code, output) = check(dir.path(), "[size_ratchet]\nlimit = 1000\n");
        assert_eq!(code, 1, "{output}");
        assert!(
            output.contains("a.txt base=1 head=1500 rule=crossed limit"),
            "{output}"
        );
    }

    /// Content that really is binary is still skipped, whatever the attributes say.
    #[test]
    fn content_with_a_nul_byte_is_binary_whatever_the_attributes_say() {
        let mut bytes = vec![0u8];
        bytes.extend(text(1500));
        let dir = scenario(
            &[("b.dat", vec![0u8, 1, 2])],
            &[
                (".gitattributes", b"*.dat text\n".to_vec()),
                ("b.dat", bytes),
            ],
        );
        assert_eq!(check(dir.path(), "[size_ratchet]\nlimit = 1000\n").0, 0);
    }

    /// 2252-r1-f3: `--json` always prints one JSON document.
    #[test]
    fn json_without_the_table_prints_the_structured_opt_out() {
        let dir = scenario(&[("a.txt", text(1))], &[("a.txt", text(1500))]);
        let (fork, head) = super::revisions(dir.path(), "base").unwrap();
        let mut bytes = Vec::new();
        let code =
            super::run_with_config(dir.path(), &fork, &head, None, true, &mut bytes).unwrap();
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
            error.contains("cannot resolve base no-such-base"),
            "{error}"
        );
    }

    fn write_config(dir: &Path, text: &str) {
        fs::create_dir_all(dir.join(".shipyard")).unwrap();
        fs::write(dir.join(".shipyard/config.toml"), text).unwrap();
    }

    #[test]
    fn a_change_cannot_raise_its_own_limit() {
        let dir = scenario(
            &[(CONFIG_FILE, b"[size_ratchet]\nlimit = 1000\n".to_vec())],
            &[
                (CONFIG_FILE, b"[size_ratchet]\nlimit = 5000\n".to_vec()),
                ("big.txt", text(1500)),
            ],
        );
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
    fn running_from_a_subdirectory_checks_the_same_files() {
        let config = b"[size_ratchet]\nlimit = 1000\n".to_vec();
        let dir = scenario(
            &[
                (CONFIG_FILE, config),
                ("sub/a.txt", text(1)),
                ("out.txt", text(1)),
            ],
            &[("sub/a.txt", text(1500)), ("out.txt", text(1500))],
        );
        // A relative diff would list only `a.txt`, under the invocation directory.
        git(dir.path(), &["config", "diff.relative", "true"]);
        let mut out = Vec::new();
        let code = run(&dir.path().join("sub"), "base", false, &mut out).unwrap();
        let output = String::from_utf8_lossy(&out);
        assert_eq!(code, 1, "{output}");
        assert!(output.contains("out.txt base=1 head=1500"), "{output}");
        assert!(output.contains("sub/a.txt base=1 head=1500"), "{output}");
    }
}
