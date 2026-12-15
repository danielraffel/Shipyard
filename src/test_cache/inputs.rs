use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use glob::{MatchOptions, Pattern};
use sha2::{Digest, Sha256};

use super::TestUnit;

pub(super) fn capture(
    root: &Path,
    build: &Path,
    unit: &TestUnit,
    tracked: &[&str],
) -> Result<BTreeMap<String, String>, String> {
    let mut files = BTreeMap::new();
    let mut select = |root: &Path, namespace: &str, path: &str| {
        let name = format!("{namespace}/{path}");
        if let std::collections::btree_map::Entry::Vacant(entry) = files.entry(name) {
            let mut file = File::open(regular_file(root, path)?)
                .map_err(|error| format!("read input {path:?}: {error}"))?;
            let mut digest = Sha256::new();
            std::io::copy(&mut file, &mut digest)
                .map_err(|error| format!("hash input {path:?}: {error}"))?;
            entry.insert(format!("{:x}", digest.finalize()));
        }
        Ok::<_, String>(())
    };

    select_globs(&unit.inputs, tracked, |path| select(root, "source", path))?;
    if !unit.build_inputs.is_empty() {
        let build_paths = walk_build(build)?;
        let paths = build_paths.iter().map(String::as_str).collect::<Vec<_>>();
        select_globs(&unit.build_inputs, &paths, |path| {
            select(build, "build", path)
        })?;
    }
    for path in unit.executables.iter().chain(&unit.spawns) {
        let (namespace, path) = path
            .split_once('/')
            .ok_or_else(|| format!("executable {path:?} needs a source/ or build/ prefix"))?;
        match namespace {
            "source" if tracked.contains(&path) => select(root, namespace, path)?,
            "build" => select(build, namespace, path)?,
            _ => {
                return Err(format!(
                    "executable {namespace}/{path} is outside declared roots or untracked"
                ));
            }
        }
    }
    Ok(files)
}

fn select_globs(
    patterns: &[String],
    paths: &[&str],
    mut select: impl FnMut(&str) -> Result<(), String>,
) -> Result<(), String> {
    for pattern in patterns {
        if !relative(pattern) {
            return Err(format!("invalid input glob {pattern:?}"));
        }
        let glob = Pattern::new(pattern)
            .map_err(|error| format!("invalid input glob {pattern:?}: {error}"))?;
        let mut found = false;
        for &path in paths {
            if glob.matches_with(
                path,
                MatchOptions {
                    require_literal_separator: true,
                    ..MatchOptions::new()
                },
            ) {
                select(path)?;
                found = true;
            }
        }
        if !found {
            return Err(format!("declared input {pattern:?} matched no files"));
        }
    }
    Ok(())
}

fn relative(path: &str) -> bool {
    !path.contains(['\\', ':', '\0'])
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

pub(crate) fn regular_file(root: &Path, path: &str) -> Result<PathBuf, String> {
    if !relative(path) {
        return Err(format!("invalid input path {path:?}"));
    }
    let mut full = root.to_owned();
    for part in path.split('/') {
        full.push(part);
        let meta = full
            .symlink_metadata()
            .map_err(|error| format!("inspect input {path:?}: {error}"))?;
        if meta.is_symlink() {
            return Err(format!("input {path:?} traverses a symlink"));
        }
    }
    if !full.is_file() {
        return Err(format!("input {path:?} is not a regular file"));
    }
    Ok(full)
}

fn walk_build(root: &Path) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    let mut directories = vec![root.to_owned()];
    while let Some(dir) = directories.pop() {
        for entry in fs::read_dir(&dir).map_err(|error| format!("read build inputs: {error}"))? {
            let entry = entry.map_err(|error| format!("read build entry: {error}"))?;
            let kind = entry
                .file_type()
                .map_err(|error| format!("inspect build entry: {error}"))?;
            let path = entry.path();
            if kind.is_dir() {
                directories.push(path);
            } else {
                let relative = path.strip_prefix(root).expect("inside build root");
                let parts = relative
                    .iter()
                    .map(|part| part.to_str().ok_or("build input is not UTF-8"))
                    .collect::<Result<Vec<_>, _>>()?;
                paths.push(parts.join("/"));
            }
        }
    }
    Ok(paths)
}
