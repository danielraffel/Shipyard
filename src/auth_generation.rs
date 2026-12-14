//! Which release the installed `ghapp` wrapper comes from.
//!
//! `~/.local/bin/ghapp` is a stable trampoline. It executes the wrapper of the
//! auth *generation* named by the selector symlink
//! `~/.local/bin/ghapp.shipyard-generation`, and each generation carries the
//! release-matched Shipyard binary it was built with. Only
//! `shipyard runner fleet-update` publishes a generation and moves the
//! selector; `shipyard update` replaces the CLI and never touches either. A
//! host updated with `shipyard update` alone therefore keeps running the old
//! wrapper while every version check of the CLI reads current, which is how
//! a released wrapper fix stayed off a host that believed it had it.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use wait_timeout::ChildExt;

/// Selector symlink naming the live generation's wrapper, under `~/.local/bin`.
pub const SELECTOR: &str = "ghapp.shipyard-generation";
const GENERATION_ID_LEN: usize = 64;
const EXTRA_GENERATIONS_TO_KEEP: usize = 5;

/// Prune the auth generations below `<home>/.local/share/shipyard/auth-generations`,
/// retaining the generation currently selected for `home`.
pub fn prune_home_generations(home: &Path, dry_run: bool) -> io::Result<Vec<PathBuf>> {
    let root = home.join(".local/share/shipyard/auth-generations");
    reject_symlinked_components(home, &root)?;
    let current = selected_generation(home).and_then(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
    });
    prune_generations(&root, current.as_deref(), dry_run)
}

/// Refuse a generation root reached through a symlink.
///
/// `read_dir` and `remove_dir_all` both follow a symlinked path component, so a
/// link anywhere between `home` and `root` (or at `root` itself) would aim the
/// deletions at directories outside the store. A missing component is fine:
/// there is nothing to prune.
fn reject_symlinked_components(base: &Path, root: &Path) -> io::Result<()> {
    let relative = root.strip_prefix(base).unwrap_or(root);
    let mut current = if root.starts_with(base) {
        base.to_path_buf()
    } else {
        PathBuf::new()
    };
    for component in relative.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing to prune: {} is a symlink, not a real directory",
                        current.display()
                    ),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Remove old immutable auth generations below `root`.
///
/// `root` itself must not be a symlink; each deletion is re-anchored to the
/// resolved root before it runs. Only direct, non-symlink directories named by a lowercase 64-hex
/// generation ID are eligible. The selected generation, the newest other
/// generation, five further newest generations, and IDs found in small
/// pointer/state files are retained. Set `dry_run` to return the deletions
/// without removing them.
pub fn prune_generations(
    root: &Path,
    current: Option<&str>,
    dry_run: bool,
) -> io::Result<Vec<PathBuf>> {
    let mut candidates = Vec::new();
    let mut referenced = BTreeSet::new();
    reject_symlinked_components(root.parent().unwrap_or_else(|| Path::new("")), root)?;
    let real_root = match root.canonicalize() {
        Ok(real) => real,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let metadata = entry.path().symlink_metadata()?;
        if metadata.file_type().is_symlink() {
            if let Ok(target) = std::fs::read_link(&path)
                && let Some(id) = generation_id_from_path(&target)
            {
                referenced.insert(id);
            }
            continue;
        }
        let file_name = entry.file_name();
        let Some(id) = file_name.to_str().and_then(valid_generation_id) else {
            if metadata.is_file() {
                collect_references(&path, &mut referenced)?;
            }
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        candidates.push((
            id.to_owned(),
            metadata.modified().unwrap_or(std::time::UNIX_EPOCH),
        ));
    }
    collect_process_references(root, &mut referenced);
    candidates.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| right.0.cmp(&left.0)));
    let mut keep = referenced;
    if let Some(current) = current.and_then(valid_generation_id) {
        keep.insert(current.to_owned());
    }
    let newest_other = candidates
        .iter()
        .filter(|(id, _)| !keep.contains(id))
        .take(1 + EXTRA_GENERATIONS_TO_KEEP)
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    for id in newest_other {
        keep.insert(id);
    }
    let deletions = candidates
        .into_iter()
        .filter(|(id, _)| !keep.contains(id))
        .map(|(id, _)| root.join(id))
        .collect::<Vec<_>>();
    if !dry_run {
        for path in &deletions {
            let metadata = path.symlink_metadata()?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                continue;
            }
            if path.canonicalize()?.parent() != Some(real_root.as_path()) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing to remove {}: it resolves outside {}",
                        path.display(),
                        real_root.display()
                    ),
                ));
            }
            std::fs::remove_dir_all(path)?;
        }
    }
    Ok(deletions)
}

fn valid_generation_id(value: &str) -> Option<&str> {
    (value.len() == GENERATION_ID_LEN
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then_some(value)
}

fn generation_id_from_path(path: &Path) -> Option<String> {
    let parent = path.parent()?;
    let id = parent.file_name()?.to_str()?;
    valid_generation_id(id).map(str::to_owned)
}

fn collect_references(path: &Path, referenced: &mut BTreeSet<String>) -> io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.len() > 4096 || !metadata.is_file() || metadata.file_type().is_symlink() {
        return Ok(());
    }
    let text = std::fs::read_to_string(path).unwrap_or_default();
    for token in text.split(|character: char| !character.is_ascii_hexdigit()) {
        if let Some(id) = valid_generation_id(token) {
            referenced.insert(id.to_owned());
        }
    }
    Ok(())
}

fn collect_process_references(root: &Path, referenced: &mut BTreeSet<String>) {
    #[cfg(target_os = "linux")]
    {
        let root = root.to_string_lossy();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return;
        };
        for entry in entries.flatten() {
            let command = entry.path().join("cmdline");
            let Ok(bytes) = std::fs::read(command) else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            let Some(start) = text.find(root.as_ref()) else {
                continue;
            };
            if let Some(id) = text[start + root.len()..]
                .strip_prefix('/')
                .and_then(|tail| tail.split('/').next())
                .and_then(valid_generation_id)
            {
                referenced.insert(id.to_owned());
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (root, referenced);
}

/// The directory of the live auth generation, when this host has one.
///
/// Only a selector pointing at `<home>/.local/share/shipyard/auth-generations/
/// <64-hex id>/ghapp` counts; anything else is not a generation this code can
/// speak for.
#[must_use]
pub fn selected_generation(home: &Path) -> Option<PathBuf> {
    let target = std::fs::read_link(home.join(".local/bin").join(SELECTOR)).ok()?;
    let root = home.join(".local/share/shipyard/auth-generations");
    let relative = target.strip_prefix(&root).ok()?;
    let mut parts = relative.components();
    let id = parts.next()?.as_os_str().to_str()?;
    let member = parts.next()?.as_os_str().to_str()?;
    let well_formed = parts.next().is_none()
        && member == "ghapp"
        && id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    well_formed.then(|| root.join(id))
}

/// The Shipyard version bundled in `generation`, read from its binary.
#[must_use]
pub fn generation_version(generation: &Path) -> Option<String> {
    let mut child = Command::new(generation.join("shipyard"))
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if child.wait_timeout(Duration::from_secs(10)).ok()?.is_none() {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let output = child.wait_with_output().ok()?;
    parse_version(&String::from_utf8_lossy(&output.stdout))
}

/// `0.223.0` from `shipyard 0.223.0`.
#[must_use]
pub fn parse_version(text: &str) -> Option<String> {
    let version = text.trim().strip_prefix("shipyard ")?.trim();
    (!version.is_empty()).then(|| version.to_owned())
}

/// The command that installs the wrapper generation for `version`.
#[must_use]
pub fn fleet_update_command(version: &str) -> String {
    format!(
        "shipyard runner fleet-update --to v{} --all-hosts --apply",
        version.trim_start_matches('v')
    )
}

/// A warning when the live wrapper generation is from another release than
/// `cli_version`; `None` when they agree.
#[must_use]
pub fn lag_warning(cli_version: &str, generation_version: &str) -> Option<String> {
    let cli = cli_version.trim_start_matches('v');
    let generation = generation_version.trim_start_matches('v');
    (cli != generation).then(|| {
        format!(
            "WARNING: the ghapp wrapper in use is from Shipyard {generation}, but the CLI is {cli}. \
             `shipyard update` does not install the ghapp wrapper; fixes to it are not live until \
             `{}` runs on the controller (review the plan first without --apply).",
            fleet_update_command(cli)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    const ID: &str = "75f602aa0abfc8e8cccca632702bfadf1e1cb1dcd64883ac46c083299b686c28";

    #[cfg(unix)]
    fn home_with_generation(version: &str) -> tempfile::TempDir {
        use std::os::unix::fs::symlink;

        let home = tempfile::tempdir().expect("home");
        let generation = home
            .path()
            .join(".local/share/shipyard/auth-generations")
            .join(ID);
        std::fs::create_dir_all(&generation).expect("generation");
        let binary = generation.join("shipyard");
        crate::test_support::write_executable_script_with_mode(
            &binary,
            &format!("#!/bin/sh\necho 'shipyard {version}'\n"),
            0o700,
        );
        std::fs::create_dir_all(home.path().join(".local/bin")).expect("bin");
        symlink(
            generation.join("ghapp"),
            home.path().join(".local/bin").join(SELECTOR),
        )
        .expect("selector");
        home
    }

    #[test]
    fn prune_home_generations_walks_the_home_store_and_keeps_the_newest() {
        let home = tempfile::tempdir().expect("home");
        let root = home.path().join(".local/share/shipyard/auth-generations");
        for i in 0..9 {
            std::fs::create_dir_all(root.join(format!("{i:064x}"))).expect("gen");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let planned = prune_home_generations(home.path(), true).expect("dry run");
        assert!(!planned.is_empty());
        assert!(planned.iter().all(|path| path.exists()));
        let deleted = prune_home_generations(home.path(), false).expect("prune");
        assert_eq!(deleted, planned);
        assert!(deleted.iter().all(|path| !path.exists()));
    }

    #[cfg(unix)]
    #[test]
    fn the_live_generation_and_its_release_are_read_from_the_selector() {
        let home = home_with_generation("0.217.0");
        let generation = selected_generation(home.path()).expect("selected");
        assert!(generation.ends_with(ID));
        assert_eq!(generation_version(&generation).as_deref(), Some("0.217.0"));
    }

    #[cfg(unix)]
    #[test]
    fn a_selector_outside_the_generation_store_names_nothing() {
        use std::os::unix::fs::symlink;

        let home = tempfile::tempdir().expect("home");
        std::fs::create_dir_all(home.path().join(".local/bin")).expect("bin");
        symlink(
            "/tmp/elsewhere/ghapp",
            home.path().join(".local/bin").join(SELECTOR),
        )
        .expect("selector");
        assert_eq!(selected_generation(home.path()), None);

        let short = tempfile::tempdir().expect("short id");
        std::fs::create_dir_all(short.path().join(".local/bin")).expect("bin");
        symlink(
            short
                .path()
                .join(".local/share/shipyard/auth-generations/abc/ghapp"),
            short.path().join(".local/bin").join(SELECTOR),
        )
        .expect("selector");
        assert_eq!(
            selected_generation(short.path()),
            None,
            "not a generation id"
        );

        let empty = tempfile::tempdir().expect("empty");
        assert_eq!(selected_generation(empty.path()), None);
    }

    #[test]
    fn a_lagging_generation_warns_with_the_exact_install_command() {
        let warning = lag_warning("v0.224.0", "0.217.0").expect("lagging");
        assert!(warning.contains("Shipyard 0.217.0"), "{warning}");
        assert!(warning.contains("the CLI is 0.224.0"), "{warning}");
        assert!(
            warning.contains("`shipyard runner fleet-update --to v0.224.0 --all-hosts --apply`"),
            "{warning}"
        );
        assert!(
            warning.contains("does not install the ghapp wrapper"),
            "{warning}"
        );
        assert_eq!(lag_warning("v0.224.0", "0.224.0"), None);
        assert_eq!(
            parse_version("shipyard 0.224.0\n").as_deref(),
            Some("0.224.0")
        );
        assert_eq!(parse_version("ghapp: nope"), None);
    }

    #[cfg(unix)]
    #[test]
    fn pruning_keeps_current_previous_recent_referenced_and_ignores_other_entries() {
        use std::os::unix::fs::symlink;
        use std::thread;
        use std::time::Duration;

        let temp = tempfile::tempdir().expect("root");
        let ids = (0..9)
            .map(|number| format!("{number:064x}"))
            .collect::<Vec<_>>();
        for id in &ids {
            std::fs::create_dir(temp.path().join(id)).expect("generation");
            thread::sleep(Duration::from_millis(2));
        }
        std::fs::write(temp.path().join("pointer.state"), &ids[0]).expect("pointer");
        std::fs::write(temp.path().join("README"), "leave me").expect("non-matching");
        symlink(temp.path().join(&ids[0]), temp.path().join("outside-link")).expect("symlink");

        let current = ids[8].as_str();
        let dry_run = prune_generations(temp.path(), Some(current), true).expect("dry run");
        assert_eq!(
            dry_run.len(),
            1,
            "current + previous + five recent + reference"
        );
        assert!(dry_run[0].ends_with(&ids[1]));
        prune_generations(temp.path(), Some(current), false).expect("prune");
        assert!(!temp.path().join(&ids[1]).exists());
        assert!(temp.path().join(&ids[0]).exists());
        assert!(temp.path().join("outside-link").is_symlink());
        assert!(temp.path().join("README").exists());
    }
    #[cfg(unix)]
    fn outside_store_with_generations() -> (tempfile::TempDir, Vec<PathBuf>) {
        let outside = tempfile::tempdir().expect("outside");
        let ids = (0..9)
            .map(|number| outside.path().join(format!("{:064x}", number + 0xabc0)))
            .collect::<Vec<_>>();
        for id in &ids {
            std::fs::create_dir(id).expect("generation");
            std::thread::sleep(Duration::from_millis(2));
        }
        (outside, ids)
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_generation_root_is_refused_and_nothing_outside_is_deleted() {
        let (outside, ids) = outside_store_with_generations();
        let temp = tempfile::tempdir().expect("holder");
        let root = temp.path().join("auth-generations");
        std::os::unix::fs::symlink(outside.path(), &root).expect("symlinked root");

        let error = prune_generations(&root, None, false).expect_err("symlinked root refused");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(ids.iter().all(|id| id.exists()), "outside store untouched");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_ancestor_of_the_home_store_is_refused() {
        for linked in [".local", ".local/share/shipyard"] {
            let home = tempfile::tempdir().expect("home");
            let (outside, ids) = outside_store_with_generations();
            let link = home.path().join(linked);
            std::fs::create_dir_all(link.parent().expect("parent")).expect("parents");
            let target = outside.path().join("target");
            std::fs::create_dir_all(target.join(if linked == ".local" {
                "share/shipyard/auth-generations"
            } else {
                "auth-generations"
            }))
            .expect("target store");
            let store = target.join(if linked == ".local" {
                "share/shipyard/auth-generations"
            } else {
                "auth-generations"
            });
            for id in &ids {
                std::fs::rename(id, store.join(id.file_name().expect("id"))).expect("move");
            }
            std::os::unix::fs::symlink(&target, &link).expect("symlinked ancestor");

            let error =
                prune_home_generations(home.path(), false).expect_err("symlinked ancestor refused");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{linked}");
            assert_eq!(
                std::fs::read_dir(&store).expect("store").count(),
                9,
                "{linked}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_store_or_ancestor_is_not_an_error() {
        let home = tempfile::tempdir().expect("home");
        assert!(
            prune_home_generations(home.path(), false)
                .expect("no store")
                .is_empty()
        );
        std::fs::create_dir_all(home.path().join(".local/share")).expect("partial");
        assert!(
            prune_home_generations(home.path(), false)
                .expect("partial")
                .is_empty()
        );
    }
}
