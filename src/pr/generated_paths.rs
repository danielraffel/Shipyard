use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::head_approval::glob_match;
use crate::supervised::git_supervised;

const CONFIG_PATH: &str = ".shipyard/config.toml";

#[derive(Clone, Debug, Eq, PartialEq)]
struct Declaration {
    path: String,
    dir: bool,
    exclude: Vec<String>,
    proof_check: String,
    proof_inputs: Vec<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct Declarations {
    entries: Vec<Declaration>,
    /// Lowercased proof inputs named in `[review] generated_index_inputs`.
    index_inputs: BTreeSet<String>,
    /// Why each refused entry exempts nothing. The other entries still apply.
    pub(super) refused: Vec<String>,
    invalid: Option<String>,
}

impl Declarations {
    pub(super) fn from_project(project: Option<&toml::Table>) -> Self {
        let review = project.and_then(|table| table.get("review"));
        let Some(value) = review.and_then(|review| review.get("generated_paths")) else {
            return Self::default();
        };
        let invalid = |reason: &str| Self {
            invalid: Some(reason.to_owned()),
            ..Self::default()
        };
        let Some(items) = value.as_array() else {
            return invalid("expected an array of declarations");
        };
        let mut refused = Vec::new();
        let mut entries = Vec::new();
        for (index, item) in items.iter().enumerate() {
            match parse_entry(item) {
                Ok(entry) => entries.push(entry),
                Err(message) => refused.push(format!("entry {} {message}", index + 1)),
            }
        }
        let index_inputs = review.and_then(|review| review.get("generated_index_inputs"));
        let index_inputs = match parse_index_inputs(index_inputs, &entries, &mut refused) {
            Ok(inputs) => inputs,
            Err(reason) => return invalid(&reason),
        };
        let entries = refuse_conflicts(entries, &index_inputs, &mut refused);
        Self {
            entries,
            index_inputs,
            refused,
            invalid: None,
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
                // Excluded regular files stay counted without shadowing any proof.
                let covered = change.regular && self.covering_entry(&change.path).is_some();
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
                let entry = self.covering_entry(&change.path)?;
                if entry.excludes(&change.path) {
                    return None;
                }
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
        // the change that adds it, or present with another mode. Either way
        // only that entry is skipped and reported.
        let notes = self
            .unusable_declared_files(cwd)
            .ok_or("could not read the declared paths at HEAD")?;
        // Only the reviewer can verify the required check and named step at
        // the remote PR head. The size guard also runs before the first push.
        Ok((eligible, notes))
    }

    pub(super) fn excludes(&self, path: &str) -> bool {
        self.covering_entry(path)
            .is_some_and(|entry| entry.excludes(path))
    }

    fn covering_entry(&self, path: &str) -> Option<&Declaration> {
        self.entries.iter().find(|entry| {
            if entry.dir {
                inside(path, &entry.path)
            } else {
                entry.path == path
            }
        })
    }

    /// A note for each declared file that is absent at HEAD or is not a
    /// non-executable regular file, or `None` when the tree cannot be read.
    fn unusable_declared_files(&self, cwd: &Path) -> Option<Vec<String>> {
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
        let mut modes = BTreeMap::new();
        for record in output.stdout.split(|byte| *byte == 0) {
            if record.is_empty() {
                continue;
            }
            let (mode, path) = std::str::from_utf8(record).ok()?.split_once('\t')?;
            modes.insert(path, mode.starts_with("100644 blob "));
        }
        Some(
            files
                .iter()
                .filter_map(|entry| match modes.get(entry.path.as_str()) {
                    Some(true) => None,
                    Some(false) => Some(format!(
                        "skipped {}: not a non-executable regular file",
                        entry.path
                    )),
                    None => Some(format!("skipped {}: absent at HEAD", entry.path)),
                })
                .collect(),
        )
    }
}

impl Declaration {
    fn excludes(&self, path: &str) -> bool {
        relative_to(path, &self.path).is_some_and(|relative| {
            self.exclude
                .iter()
                .any(|pattern| glob_match(pattern, relative))
        })
    }
}

fn parse_entry(entry: &toml::Value) -> Result<Declaration, String> {
    let table = entry.as_table().ok_or("must be a table")?;
    let required_string = |key| {
        table
            .get(key)
            .and_then(toml::Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| format!("requires a non-empty {key}"))
    };
    let (path, dir) = match (table.contains_key("path"), table.contains_key("dir")) {
        (true, false) => (required_string("path")?, false),
        (false, true) => (required_string("dir")?, true),
        _ => return Err("requires exactly one of path or dir".into()),
    };
    let proof_check = required_string("proof_check")?;
    required_string("proof_step")?;
    let proof_inputs = table
        .get("proof_inputs")
        .and_then(toml::Value::as_array)
        .filter(|inputs| !inputs.is_empty())
        .ok_or("requires a non-empty proof_inputs array")?;
    let exclude = table.get("exclude");
    if exclude.is_some() && !dir {
        return Err("only dir entries accept exclude".into());
    }
    if table.len() != 4 + usize::from(exclude.is_some()) {
        return Err("has an unknown key".into());
    }
    let exclude = match exclude {
        Some(value) => value
            .as_array()
            .and_then(|patterns| {
                patterns
                    .iter()
                    .map(|pattern| {
                        pattern
                            .as_str()
                            .filter(|pattern| exclude_glob(pattern))
                            .map(str::to_owned)
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or("requires an array of directory-relative exclude patterns")?,
        None => Vec::new(),
    };
    if !exact_path(path) {
        return Err("requires an exact repository-relative path".into());
    }
    let mut inputs = BTreeSet::new();
    for input in proof_inputs {
        let input = input
            .as_str()
            .filter(|input| exact_path(input))
            .ok_or("requires exact repository-relative proof_inputs")?;
        if !inputs.insert(input) {
            return Err("repeats a proof input".into());
        }
    }
    Ok(Declaration {
        path: path.to_owned(),
        dir,
        exclude,
        proof_check: proof_check.to_owned(),
        proof_inputs: inputs.into_iter().map(str::to_owned).collect(),
    })
}

/// Read `[review] generated_index_inputs`: proof inputs that are JSON indexes,
/// where a change that only adds new entries keeps the exemption. A value that
/// is not an array of unique strings voids every declaration; a name that is
/// not a declared proof input is refused on its own.
fn parse_index_inputs(
    value: Option<&toml::Value>,
    entries: &[Declaration],
    refused: &mut Vec<String>,
) -> Result<BTreeSet<String>, String> {
    let Some(value) = value else {
        return Ok(BTreeSet::new());
    };
    let error = || "generated_index_inputs requires an array of unique paths".to_owned();
    let declared: BTreeSet<_> = entries
        .iter()
        .flat_map(|entry| entry.proof_inputs.iter())
        .map(String::as_str)
        .collect();
    let mut inputs = BTreeSet::new();
    for input in value.as_array().ok_or_else(error)? {
        let input = input.as_str().ok_or_else(error)?;
        if !inputs.insert(input.to_ascii_lowercase()) {
            return Err(error());
        }
        if !declared.contains(input) {
            refused.push(format!(
                "generated_index_inputs names {input}, which is not a declared proof input"
            ));
            inputs.remove(&input.to_ascii_lowercase());
        }
    }
    Ok(inputs)
}

/// Refuse entries that conflict: two entries for the same path, a directory
/// inside another declared directory, or a file inside a declared directory.
/// Refuse a directory that excludes a proof input or holds a non-index input.
fn refuse_conflicts(
    entries: Vec<Declaration>,
    index_inputs: &BTreeSet<String>,
    refused: &mut Vec<String>,
) -> Vec<Declaration> {
    let lower: Vec<String> = entries
        .iter()
        .map(|entry| entry.path.to_ascii_lowercase())
        .collect();
    let inputs: BTreeSet<String> = entries
        .iter()
        .flat_map(|entry| entry.proof_inputs.iter())
        .map(|input| input.to_ascii_lowercase())
        .collect();
    let mut drop = BTreeSet::new();
    for (i, entry) in entries.iter().enumerate() {
        for (j, other) in entries.iter().enumerate().skip(i + 1) {
            let nested = (entry.dir && inside(&lower[j], &lower[i]))
                || (other.dir && inside(&lower[i], &lower[j]));
            if lower[i] == lower[j] || nested {
                refused.push(format!("{} and {} overlap", entry.path, other.path));
                drop.extend([i, j]);
            }
        }
        if !entry.dir {
            continue;
        }
        let patterns: Vec<_> = entry
            .exclude
            .iter()
            .map(|pattern| pattern.to_ascii_lowercase())
            .collect();
        if inputs.iter().any(|input| {
            relative_to(input, &lower[i]).is_some_and(|relative| {
                patterns.iter().any(|pattern| glob_match(pattern, relative))
            })
        }) {
            refused.push(format!("dir {} excludes a proof input", entry.path));
            drop.insert(i);
        } else if inputs
            .iter()
            .any(|input| !index_inputs.contains(input) && inside(input, &lower[i]))
        {
            refused.push(format!(
                "dir {} holds a proof input that is not a generated index input",
                entry.path
            ));
            drop.insert(i);
        }
    }
    entries
        .into_iter()
        .enumerate()
        .filter(|(index, _)| !drop.contains(index))
        .map(|(_, entry)| entry)
        .collect()
}

/// Whether `path` lies beneath directory `dir`.
fn inside(path: &str, dir: &str) -> bool {
    relative_to(path, dir).is_some()
}

fn relative_to<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    path.strip_prefix(dir)?.strip_prefix('/')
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
    relative_path(path) && !path.contains(['*', '?'])
}

fn exclude_glob(pattern: &str) -> bool {
    relative_path(pattern)
        && !matches!(pattern.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z', b':', ..])
        && pattern
            .split('/')
            .all(|part| part == "**" || !part.contains("**"))
}

fn relative_path(path: &str) -> bool {
    path.is_ascii()
        && !path.contains(['\\', '[', ']', '\0'])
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
