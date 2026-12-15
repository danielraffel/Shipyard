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
/// `--no-renames` makes a rename a delete plus an add: the new path is measured
/// as a new file with an empty baseline, so moving an over-limit file fails.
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
/// into one lossy string, so the gate refuses it before any decision. This
/// covers the changed paths the gate measures (regular, non-deleted files);
/// deleted, symlink and submodule entries are skipped before their names are read.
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
mod tests;
