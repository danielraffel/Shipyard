use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::supervised::git_supervised;

const CONFIG_PATH: &str = ".shipyard/config.toml";

#[derive(Clone, Debug, Eq, PartialEq)]
struct Declaration {
    /// An exact file (`path`) or, when `dir` is true, every file beneath an
    /// exact directory (`dir`).
    path: String,
    dir: bool,
    proof_check: String,
    proof_inputs: Vec<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct Declarations {
    entries: Vec<Declaration>,
    /// Lowercased proof inputs named in `[review] generated_index_inputs`.
    index_inputs: BTreeSet<String>,
    invalid: Option<String>,
}

impl Declarations {
    pub(super) fn from_project(project: Option<&toml::Table>) -> Self {
        let Some(value) = project
            .and_then(|table| table.get("review"))
            .and_then(|review| review.get("generated_paths"))
        else {
            return Self::default();
        };
        let index_inputs = project
            .and_then(|table| table.get("review"))
            .and_then(|review| review.get("generated_index_inputs"));
        match parse(value).and_then(|entries| {
            let index_inputs = parse_index_inputs(index_inputs, &entries)?;
            check_directories(&entries, &index_inputs)?;
            Ok((entries, index_inputs))
        }) {
            Ok((entries, index_inputs)) => Self {
                entries,
                index_inputs,
                invalid: None,
            },
            Err(reason) => Self {
                entries: Vec::new(),
                index_inputs: BTreeSet::new(),
                invalid: Some(reason),
            },
        }
    }

    pub(super) fn eligible(
        &self,
        cwd: &Path,
        base: &str,
        diff: &str,
    ) -> Result<(BTreeMap<String, &str>, Vec<String>), String> {
        if let Some(reason) = &self.invalid {
            return Err(reason.clone());
        }
        if self.entries.is_empty() {
            return Ok((BTreeMap::new(), Vec::new()));
        }

        let changes = changes(cwd, diff).ok_or("could not read changed paths and statuses")?;
        let proof_inputs: BTreeSet<_> = self
            .entries
            .iter()
            .flat_map(|entry| entry.proof_inputs.iter())
            .map(|path| path.to_ascii_lowercase())
            .collect();
        // A directory declaration names its own directory; a file declaration
        // and each proof input name the directory that holds them.
        let declared_dirs = self.entries.iter().map(|entry| {
            let path = entry.path.to_ascii_lowercase();
            if entry.dir {
                path
            } else {
                directory(&path).to_owned()
            }
        });
        let directories: BTreeSet<String> = declared_dirs
            .chain(proof_inputs.iter().map(|input| directory(input).to_owned()))
            .collect();

        // Match the review projection's governance and shadowing checks. The local
        // guard applies these to the whole exemption before counting any path.
        for change in &changes {
            if !change.path.is_ascii() {
                return Err("cannot compare non-ASCII changed paths with the review policy".into());
            }
            let path = change.path.to_ascii_lowercase();
            if matches!(
                path.as_str(),
                CONFIG_PATH | ".github" | ".github/workflows" | ".github/actions"
            ) || path.starts_with(".github/workflows/")
                || path.starts_with(".github/actions/")
            {
                return Err("the branch changes Shipyard configuration or GitHub Actions".into());
            }
            if proof_inputs.contains(&path)
                && !(self.index_inputs.contains(&path)
                    && change.regular
                    && !change.added
                    && only_adds_index_entries(cwd, base, &change.path))
            {
                return Err("the branch changes a proof input".into());
            }
            if change.added {
                // A regular file added beneath a declared directory is output
                // the proof step verifies. No proof input other than a JSON
                // index can sit in that directory (`check_directories`).
                let covered = change.regular && self.directory_entry(&change.path).is_some();
                if !covered && directories.iter().any(|dir| related(dir, directory(&path))) {
                    return Err("the branch adds a file near a declared path or proof input".into());
                }
            }
        }

        let eligible: BTreeMap<_, _> = changes
            .iter()
            .filter(|change| {
                change.regular && !proof_inputs.contains(&change.path.to_ascii_lowercase())
            })
            .filter_map(|change| {
                let entry = self
                    .entries
                    .iter()
                    .find(|entry| !entry.dir && entry.path == change.path && !change.added)
                    .or_else(|| self.directory_entry(&change.path))?;
                Some((change.path.clone(), entry.proof_check.as_str()))
            })
            .collect();
        if eligible.is_empty() {
            return Ok((eligible, Vec::new()));
        }
        // A stack author can declare paths on their own branch. The reviewer
        // accepts declarations only on the repository's default branch.
        if !is_default_branch(cwd, base) {
            return Err("the base is not the verified default branch of origin".into());
        }
        // A declared file can be absent at HEAD, for example declared ahead of
        // the change that adds it. It is skipped and reported; the other
        // declarations still apply.
        let missing = self
            .missing_declared_files(cwd)
            .ok_or("a declared path could not be read or is not a non-executable regular file")?;
        // Only the reviewer can verify the required check and named step at
        // the remote PR head. The size guard also runs before the first push.
        Ok((eligible, missing))
    }

    /// The directory declaration that covers `path`, if any.
    fn directory_entry(&self, path: &str) -> Option<&Declaration> {
        self.entries.iter().find(|entry| {
            entry.dir
                && path
                    .strip_prefix(entry.path.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    /// Declared files absent at HEAD, or `None` when the tree cannot be read
    /// or a declared file is present but is not a non-executable regular file.
    fn missing_declared_files(&self, cwd: &Path) -> Option<Vec<String>> {
        let files: Vec<_> = self.entries.iter().filter(|entry| !entry.dir).collect();
        if files.is_empty() {
            return Some(Vec::new());
        }
        let output = git_supervised()
            .args([
                "--literal-pathspecs",
                "ls-tree",
                "-z",
                "--full-tree",
                "HEAD",
                "--",
            ])
            .args(files.iter().map(|entry| &entry.path))
            .current_dir(cwd)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let mut present = BTreeSet::new();
        for record in output.stdout.split(|byte| *byte == 0) {
            if record.is_empty() {
                continue;
            }
            let (mode, path) = std::str::from_utf8(record).ok()?.split_once('\t')?;
            if !mode.starts_with("100644 blob ") {
                return None;
            }
            present.insert(path);
        }
        Some(
            files
                .iter()
                .filter(|entry| !present.contains(entry.path.as_str()))
                .map(|entry| entry.path.clone())
                .collect(),
        )
    }
}

fn parse(value: &toml::Value) -> Result<Vec<Declaration>, String> {
    let entries = value
        .as_array()
        .ok_or("expected an array of declarations")?;
    let mut paths = BTreeSet::new();
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let error = |message: &str| format!("entry {} {message}", index + 1);
            let table = entry.as_table().ok_or_else(|| error("must be a table"))?;
            let required_string = |key| {
                table
                    .get(key)
                    .and_then(toml::Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| error(&format!("requires a non-empty {key}")))
            };
            let (path, dir) = match (table.contains_key("path"), table.contains_key("dir")) {
                (true, false) => (required_string("path")?, false),
                (false, true) => (required_string("dir")?, true),
                _ => return Err(error("requires exactly one of path or dir")),
            };
            let proof_check = required_string("proof_check")?;
            required_string("proof_step")?;
            let proof_inputs = table
                .get("proof_inputs")
                .and_then(toml::Value::as_array)
                .filter(|inputs| !inputs.is_empty())
                .ok_or_else(|| error("requires a non-empty proof_inputs array"))?;
            if table.len() != 4 {
                return Err(error("has an unknown key"));
            }
            if !exact_path(path) || !paths.insert(path) {
                return Err(error("requires a unique, exact repository-relative path"));
            }
            let mut inputs = BTreeSet::new();
            for input in proof_inputs {
                let input = input
                    .as_str()
                    .filter(|input| exact_path(input))
                    .ok_or_else(|| error("requires exact repository-relative proof_inputs"))?;
                if !inputs.insert(input) {
                    return Err(error("repeats a proof input"));
                }
            }
            Ok(Declaration {
                path: path.to_owned(),
                dir,
                proof_check: proof_check.to_owned(),
                proof_inputs: inputs.into_iter().map(str::to_owned).collect(),
            })
        })
        .collect()
}

/// Read `[review] generated_index_inputs`: proof inputs that are JSON indexes,
/// where a change that only adds new entries keeps the exemption.
fn parse_index_inputs(
    value: Option<&toml::Value>,
    entries: &[Declaration],
) -> Result<BTreeSet<String>, String> {
    let Some(value) = value else {
        return Ok(BTreeSet::new());
    };
    let error = || "generated_index_inputs requires an array of declared proof_inputs".to_owned();
    let declared: BTreeSet<_> = entries
        .iter()
        .flat_map(|entry| entry.proof_inputs.iter())
        .map(String::as_str)
        .collect();
    let mut inputs = BTreeSet::new();
    for input in value.as_array().ok_or_else(error)? {
        let input = input
            .as_str()
            .filter(|input| declared.contains(input))
            .ok_or_else(error)?;
        if !inputs.insert(input.to_ascii_lowercase()) {
            return Err("generated_index_inputs repeats a path".into());
        }
    }
    Ok(inputs)
}

/// A directory declaration may not hold a proof input other than an index
/// input: its files would be exempt output and inputs at once.
fn check_directories(
    entries: &[Declaration],
    index_inputs: &BTreeSet<String>,
) -> Result<(), String> {
    for entry in entries.iter().filter(|entry| entry.dir) {
        let dir = entry.path.to_ascii_lowercase();
        let inside = entries
            .iter()
            .flat_map(|entry| entry.proof_inputs.iter())
            .map(|input| input.to_ascii_lowercase())
            .any(|input| !index_inputs.contains(&input) && input.starts_with(&format!("{dir}/")));
        if inside {
            return Err(format!(
                "dir {} holds a proof input that is not a generated index input",
                entry.path
            ));
        }
    }
    Ok(())
}

/// Whether the change to `path` between the merge base and HEAD only inserts
/// new members into one JSON object, leaving every existing value unchanged.
/// Anything unreadable, unparseable or otherwise different returns false.
fn only_adds_index_entries(cwd: &Path, base: &str, path: &str) -> bool {
    let Some(merge_base) = git_stdout(cwd, &["merge-base", &format!("origin/{base}"), "HEAD"])
    else {
        return false;
    };
    let read = |commit: &str| {
        git_stdout(cwd, &["show", &format!("{commit}:{path}")])
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    };
    let commit = String::from_utf8_lossy(&merge_base).trim().to_owned();
    match (read(&commit), read("HEAD")) {
        (Some(old), Some(new)) => adds_members_to_one_object(&old, &new) == Some(true),
        _ => false,
    }
}

/// `Some(true)` when `new` is `old` with members added to exactly one object,
/// `Some(false)` when they are equal, and `None` for any other difference.
fn adds_members_to_one_object(old: &serde_json::Value, new: &serde_json::Value) -> Option<bool> {
    use serde_json::Value;
    if old == new {
        return Some(false);
    }
    let (Value::Object(old), Value::Object(new)) = (old, new) else {
        return None;
    };
    let added = new.keys().any(|key| !old.contains_key(key));
    let mut grown = usize::from(added);
    for (key, old_value) in old {
        let new_value = new.get(key)?;
        if added {
            // Members of the object that gains entries must stay identical.
            if old_value != new_value {
                return None;
            }
        } else if adds_members_to_one_object(old_value, new_value)? {
            grown += 1;
        }
    }
    (grown == 1).then_some(true)
}

fn git_stdout(cwd: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = git_supervised().args(args).current_dir(cwd).output().ok()?;
    output.status.success().then_some(output.stdout)
}

fn exact_path(path: &str) -> bool {
    path.is_ascii()
        && !path.contains(['\\', '*', '?', '[', ']', '\0'])
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn directory(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn related(a: &str, b: &str) -> bool {
    a.is_empty()
        || b.is_empty()
        || a == b
        || a.strip_prefix(b).is_some_and(|rest| rest.starts_with('/'))
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('/'))
}

struct Change {
    path: String,
    added: bool,
    /// Added or modified, and a non-executable regular file on both sides
    /// that exist.
    regular: bool,
}

fn changes(cwd: &Path, diff: &str) -> Option<Vec<Change>> {
    // With rename detection off, the old name remains in the inventory and the
    // new name counts as an addition for both eligibility and shadowing.
    let output = git_supervised()
        .args(["diff", "--raw", "--no-renames", "-z", diff, "--"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    if output.stdout.is_empty() {
        return Some(Vec::new());
    }
    let mut fields = output.stdout.strip_suffix(&[0])?.split(|byte| *byte == 0);
    let mut changes = Vec::new();
    while let Some(metadata) = fields.next() {
        let mut parts = std::str::from_utf8(metadata).ok()?.split_ascii_whitespace();
        let old_mode = parts.next()?;
        let new_mode = parts.next()?;
        let status = parts.nth(2)?;
        if !matches!(status, "A" | "D" | "M" | "T") {
            return None;
        }
        let path = std::str::from_utf8(fields.next()?).ok()?;
        changes.push(Change {
            path: path.to_owned(),
            added: status == "A",
            regular: new_mode == "100644"
                && ((status == "M" && old_mode == ":100644")
                    || (status == "A" && old_mode == ":000000")),
        });
    }
    Some(changes)
}

fn is_default_branch(cwd: &Path, base: &str) -> bool {
    let Ok(local) = git_supervised()
        .args([
            "rev-parse",
            "--verify",
            &format!("refs/remotes/origin/{base}^{{commit}}"),
        ])
        .current_dir(cwd)
        .output()
    else {
        return false;
    };
    if !local.status.success() {
        return false;
    }
    let oid = String::from_utf8_lossy(&local.stdout);
    let symref = format!("ref: refs/heads/{base}\tHEAD");
    let tip = format!("{}\tHEAD", oid.trim_end());
    git_supervised()
        .args(["ls-remote", "--symref", "origin", "HEAD"])
        .current_dir(cwd)
        .output()
        .is_ok_and(|output| {
            let stdout = String::from_utf8_lossy(&output.stdout);
            output.status.success() && stdout.lines().eq([symref.as_str(), tip.as_str()])
        })
}
