use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::supervised::git_supervised;

const CONFIG_PATH: &str = ".shipyard/config.toml";

#[derive(Clone, Debug, Eq, PartialEq)]
struct Declaration {
    path: String,
    proof_check: String,
    proof_inputs: Vec<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct Declarations {
    entries: Vec<Declaration>,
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
        match parse(value) {
            Ok(entries) => Self {
                entries,
                invalid: None,
            },
            Err(reason) => Self {
                entries: Vec::new(),
                invalid: Some(reason),
            },
        }
    }

    pub(super) fn eligible(
        &self,
        cwd: &Path,
        base: &str,
        diff: &str,
    ) -> Result<BTreeMap<&str, &str>, String> {
        if let Some(reason) = &self.invalid {
            return Err(reason.clone());
        }
        if self.entries.is_empty() {
            return Ok(BTreeMap::new());
        }

        let changes = changes(cwd, diff).ok_or("could not read changed paths and statuses")?;
        let proof_inputs: BTreeSet<_> = self
            .entries
            .iter()
            .flat_map(|entry| entry.proof_inputs.iter())
            .map(|path| path.to_ascii_lowercase())
            .collect();
        let directories: BTreeSet<_> = self
            .entries
            .iter()
            .map(|entry| entry.path.to_ascii_lowercase())
            .chain(proof_inputs.iter().cloned())
            .map(|path| directory(&path).to_owned())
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
            if proof_inputs.contains(&path) {
                return Err("the branch changes a proof input".into());
            }
            if change.added && directories.iter().any(|dir| related(dir, directory(&path))) {
                return Err("the branch adds a file near a declared path or proof input".into());
            }
        }

        let modified: BTreeSet<_> = changes
            .iter()
            .filter(|change| change.regular_modified)
            .map(|change| change.path.as_str())
            .collect();
        let eligible: BTreeMap<_, _> = self
            .entries
            .iter()
            .filter(|entry| modified.contains(entry.path.as_str()))
            .map(|entry| (entry.path.as_str(), entry.proof_check.as_str()))
            .collect();
        if eligible.is_empty() {
            return Ok(eligible);
        }
        // A stack author can declare paths on their own branch. The reviewer
        // accepts declarations only on the repository's default branch.
        if !is_default_branch(cwd, base) {
            return Err("the base is not the verified default branch of origin".into());
        }
        if !self.declared_files_are_regular(cwd) {
            return Err(
                "a declared path is missing or is not a non-executable regular file".into(),
            );
        }
        // Only the reviewer can verify the required check and named step at
        // the remote PR head. The size guard also runs before the first push.
        Ok(eligible)
    }

    fn declared_files_are_regular(&self, cwd: &Path) -> bool {
        let output = git_supervised()
            .args([
                "--literal-pathspecs",
                "ls-tree",
                "-z",
                "--full-tree",
                "HEAD",
                "--",
            ])
            .args(self.entries.iter().map(|entry| &entry.path))
            .current_dir(cwd)
            .output();
        output.is_ok_and(|output| {
            if !output.status.success() {
                return false;
            }
            let Some(tree) = output.stdout.strip_suffix(&[0]) else {
                return false;
            };
            let records = tree.split(|byte| *byte == 0);
            records.clone().count() == self.entries.len()
                && records
                    .into_iter()
                    .all(|record| record.starts_with(b"100644 blob "))
        })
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
            let path = required_string("path")?;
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
                proof_check: proof_check.to_owned(),
                proof_inputs: inputs.into_iter().map(str::to_owned).collect(),
            })
        })
        .collect()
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
    regular_modified: bool,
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
            regular_modified: status == "M" && old_mode == ":100644" && new_mode == "100644",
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
