//! The merge-only carry's git check: every merge base of the approved head and
//! the newest merged base commit must lie on that commit's own first-parent
//! history.
//!
//! A merge base reached through a merge's second parent is a commit the
//! approved head carried that reached the base by another route (a sibling or
//! stacked pull request landing by a merge commit). The comparison against
//! the base then starts at that commit, so anything the pull request did to
//! it, such as reverting it, drops out of every listing the carry reads, and
//! the head would land a change no reviewer was shown.
//!
//! The commits are read from a bare blob-less partial clone per repository
//! under [`MIRROR_DIR_ENV`] (default `~/.cache/shipyard/carry-mirror`),
//! fetched from [`MIRROR_REMOTE_ENV`] (a URL or path with `{repo}` replaced;
//! default [`MIRROR_REMOTE_DEFAULT`]). A check that cannot run refuses the
//! carry, so `off` in either stops every merge-only carry on this host. The
//! Python guard's `carry_merge_base_refusal` is the same.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Where the mirrors live.
pub const MIRROR_DIR_ENV: &str = "SHIPYARD_CARRY_MIRROR_DIR";
/// Where a mirror fetches from.
pub const MIRROR_REMOTE_ENV: &str = "SHIPYARD_CARRY_MIRROR_REMOTE";
/// The remote when [`MIRROR_REMOTE_ENV`] is unset.
pub const MIRROR_REMOTE_DEFAULT: &str = "https://github.com/{repo}.git";
/// The gh the credential helper runs when `GHAPP_REAL_GH` is unset and this
/// one is installed; otherwise the first `gh` on `PATH`. The Python guard's
/// `CARRY_MIRROR_DEFAULT_GH` is the same.
pub const DEFAULT_GH: &str = "/opt/homebrew/bin/gh";
const FETCH_TIMEOUT: Duration = Duration::from_secs(600);
const QUICK_TIMEOUT: Duration = Duration::from_secs(60);
const LOCK_WAIT: Duration = Duration::from_secs(60);

/// Configuration pinned on every git command the check runs, so nothing but
/// the commits themselves decides what it reads (the empty tree as the only
/// attribute source).
const PINS: [&str; 6] = [
    "-c",
    "attr.tree=4b825dc642cb6eb9a060e54bf8d69288fbee4904",
    "-c",
    "core.attributesFile=/dev/null",
    "-c",
    "core.useReplaceRefs=false",
];

/// The only local config keys a mirror may hold: what `git init --bare` and
/// this check write. Anything else (an include, a filter, a hook path) was
/// put there by someone else, and the check does not run on it.
const MIRROR_CONFIG_KEYS: [&str; 14] = [
    "core.repositoryformatversion",
    "core.filemode",
    "core.bare",
    "core.ignorecase",
    "core.precomposeunicode",
    "core.symlinks",
    "core.logallrefupdates",
    "gc.auto",
    "remote.origin.url",
    "remote.origin.promisor",
    "remote.origin.partialclonefilter",
    "remote.origin.fetch",
    "credential.helper",
    "extensions.partialclone",
];

/// Files that would change what the mirror's history means: attributes,
/// grafts, a shallow boundary, or objects borrowed from another store.
const MIRROR_STEERING_FILES: [&str; 5] = [
    "info/attributes",
    "info/grafts",
    "shallow",
    "objects/info/alternates",
    "objects/info/http-alternates",
];

#[cfg(test)]
thread_local! {
    static MIRROR_OVERRIDE: std::cell::RefCell<Option<(PathBuf, String)>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `body` with mirrors under `dir`, fetched from `remote`, on this
/// thread. Without it a test's check reports the mirror off, and refuses.
#[cfg(test)]
pub(crate) fn with_mirror<T>(dir: &Path, remote: &str, body: impl FnOnce() -> T) -> T {
    let previous =
        MIRROR_OVERRIDE.with(|cell| cell.replace(Some((dir.to_path_buf(), remote.to_owned()))));
    let result = body();
    MIRROR_OVERRIDE.with(|cell| *cell.borrow_mut() = previous);
    result
}

#[cfg(test)]
fn settings() -> Option<(PathBuf, String)> {
    MIRROR_OVERRIDE.with(|cell| cell.borrow().clone())
}

#[cfg(not(test))]
fn settings() -> Option<(PathBuf, String)> {
    let remote = std::env::var(MIRROR_REMOTE_ENV)
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| MIRROR_REMOTE_DEFAULT.to_owned());
    let dir = std::env::var(MIRROR_DIR_ENV)
        .ok()
        .filter(|value| !value.is_empty());
    if remote.trim().eq_ignore_ascii_case("off")
        || dir
            .as_deref()
            .is_some_and(|dir| dir.trim().eq_ignore_ascii_case("off"))
    {
        return None;
    }
    let dir = match dir {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".cache/shipyard/carry-mirror"),
    };
    Some((dir, remote))
}

fn repo_name_ok(repo: &str) -> bool {
    let part_ok = |part: &str| {
        !part.is_empty()
            && !part.starts_with(['.', '-'])
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    };
    !repo.contains("..")
        && repo
            .split_once('/')
            .is_some_and(|(owner, name)| part_ok(owner) && part_ok(name))
}

fn full_sha(text: &str) -> bool {
    text.len() == 40
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `path` may be named in the credential helper, a shell command: an
/// absolute path of letters, digits and `./_+-`.
fn shell_inert_path(path: &str) -> bool {
    path.len() > 1
        && path.starts_with('/')
        && path.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'+' | b'-')
        })
}

/// The gh the mirror's credential helper runs: `GHAPP_REAL_GH`, else
/// [`DEFAULT_GH`] when installed, else the first `gh` on `PATH`.
fn credential_gh() -> Result<String, String> {
    let found = match std::env::var("GHAPP_REAL_GH") {
        Ok(named) if !named.is_empty() => named,
        _ if is_executable(Path::new(DEFAULT_GH)) => DEFAULT_GH.to_owned(),
        _ => std::env::var_os("PATH")
            .and_then(|path| {
                std::env::split_paths(&path)
                    .map(|dir| dir.join("gh"))
                    .find(|candidate| is_executable(candidate))
            })
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default(),
    };
    if shell_inert_path(&found) {
        Ok(found)
    } else {
        Err(format!(
            "the credential helper's gh {found:?} is not an absolute path of letters, \
             digits and ./_+-"
        ))
    }
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// `git` with no system or global configuration, no replace refs and no
/// attributes: only the mirror's own config, which this check writes,
/// applies. `local_only` refuses the partial clone's lazy fetch of a missing
/// object: a presence check must not fetch one commit without its history. The
/// whole process tree is killed at the deadline, and that is an `Err`.
fn git(
    mirror: Option<&Path>,
    args: &[&str],
    timeout: Duration,
    local_only: bool,
) -> Result<Ran, String> {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "/usr/bin/false")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
        .env("GIT_NO_REPLACE_OBJECTS", "1");
    if local_only {
        command.env("GIT_NO_LAZY_FETCH", "1");
    }
    if let Some(mirror) = mirror {
        command.arg("-C").arg(mirror);
    }
    command.args(PINS).args(args).stdin(Stdio::null());
    let label = format!("git {}", args.first().unwrap_or(&""));
    let output = crate::process::run_output_until(&mut command, Instant::now() + timeout, label)
        .map_err(|error| error.to_string())?;
    // A path git prints need not be UTF-8.
    Ok(Ran {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn tail(text: &str) -> String {
    let text = text.trim();
    let start = text
        .char_indices()
        .rev()
        .nth(199)
        .map_or(0, |(index, _)| index);
    text[start..].to_owned()
}

/// Why the merge-only carry from `approved` across a merge of `merged` is
/// refused, or `None`: a merge base of the two off `merged`'s first-parent
/// history, or a check that cannot run.
#[must_use]
pub fn merge_base_refusal(repo: &str, approved: &str, merged: &str) -> Option<String> {
    let unchecked = |why: &str| Some(format!("its merge base cannot be checked ({why})"));
    let Some((root, template)) = settings() else {
        return unchecked(&format!("{MIRROR_REMOTE_ENV} or {MIRROR_DIR_ENV} is off"));
    };
    if !repo_name_ok(repo) {
        return unchecked(&format!("{repo:?} is not a repository name"));
    }
    let shas = [approved, merged].map(str::to_ascii_lowercase);
    if !shas.iter().all(|sha| full_sha(sha)) {
        return unchecked("a commit is not a full SHA");
    }
    match check(&root, &template, repo, &shas) {
        Ok(refusal) => refusal,
        Err(why) => unchecked(&why),
    }
}

fn check(
    root: &Path,
    template: &str,
    repo: &str,
    shas: &[String; 2],
) -> Result<Option<String>, String> {
    let (mirror, lock) = open(root, template, repo)?;
    fetch(&mirror, shas)?;
    let refusal = off_first_parent(&mirror, &shas[0], &shas[1]);
    drop(lock);
    refusal
}

/// The repository's mirror, created and configured, and the lock that holds
/// it for this check.
fn open(root: &Path, template: &str, repo: &str) -> Result<(PathBuf, std::fs::File), String> {
    let lower = repo.to_ascii_lowercase();
    let (owner, name) = lower.split_once('/').unwrap_or((&lower, ""));
    let parent = root.join(owner);
    let mirror = parent.join(format!("{name}.git"));
    let remote = template.replace("{repo}", repo);
    if !parent.is_dir() {
        std::fs::create_dir_all(&parent)
            .map_err(|error| format!("cannot create the mirror: {error}"))?;
        owner_only(&parent)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(parent.join(format!("{name}.lock")))
        .map_err(|error| format!("cannot lock the mirror: {error}"))?;
    let waited = Instant::now();
    while fs2::FileExt::try_lock_exclusive(&lock).is_err() {
        if waited.elapsed() > LOCK_WAIT {
            return Err("another check holds the mirror".to_owned());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    if !mirror.join("HEAD").is_file() {
        let path = mirror.to_string_lossy().into_owned();
        let made = git(None, &["init", "-q", "--bare", &path], QUICK_TIMEOUT, false)?;
        if made.code != Some(0) {
            return Err(format!("cannot create the mirror: {}", tail(&made.stderr)));
        }
        owner_only(&mirror)?;
    }
    let helper = if remote.starts_with("https://") {
        format!("!{} auth git-credential", credential_gh()?)
    } else {
        String::new()
    };
    for (key, value) in [
        ("gc.auto", "0"),
        ("remote.origin.url", remote.as_str()),
        ("remote.origin.promisor", "true"),
        ("remote.origin.partialclonefilter", "blob:none"),
        ("credential.helper", helper.as_str()),
    ] {
        let done = git(Some(&mirror), &["config", key, value], QUICK_TIMEOUT, false)?;
        if done.code != Some(0) {
            return Err(format!(
                "cannot configure the mirror: {}",
                tail(&done.stderr)
            ));
        }
    }
    if let Some(why) = tampered(&mirror)? {
        return Err(why);
    }
    Ok((mirror, lock))
}

fn owner_only(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("cannot restrict {}: {error}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Why `mirror` may not be trusted, or `None`. The check trusts the mirror's
/// history, so a mirror another user can write, or one holding state this
/// check never writes, is refused.
fn tampered(mirror: &Path) -> Result<Option<String>, String> {
    #[cfg(unix)]
    for path in [mirror.parent().unwrap_or(mirror), mirror] {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::metadata(path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        let euid = nix::unistd::geteuid().as_raw();
        if meta.uid() != euid || meta.mode() & 0o022 != 0 {
            return Ok(Some(format!(
                "{} is writable by another user",
                path.display()
            )));
        }
    }
    for name in MIRROR_STEERING_FILES {
        if let Ok(meta) = std::fs::symlink_metadata(mirror.join(name))
            && (!meta.is_file() || meta.len() > 0)
        {
            return Ok(Some(format!("the mirror holds {name}")));
        }
    }
    let keys = git(
        Some(mirror),
        &["config", "--local", "--name-only", "--list"],
        QUICK_TIMEOUT,
        true,
    )?;
    if keys.code != Some(0) {
        return Ok(Some("the mirror's config is unreadable".to_owned()));
    }
    let mut foreign: Vec<String> = keys
        .stdout
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .filter(|key| !MIRROR_CONFIG_KEYS.contains(&key.as_str()))
        .collect();
    foreign.sort();
    if let Some(key) = foreign.first() {
        return Ok(Some(format!(
            "the mirror's config holds {key}, which the carry check never writes"
        )));
    }
    let replaced = git(
        Some(mirror),
        &["for-each-ref", "--count=1", "refs/replace/"],
        QUICK_TIMEOUT,
        true,
    )?;
    if replaced.code != Some(0) || !replaced.stdout.trim().is_empty() {
        return Ok(Some("the mirror holds replace refs".to_owned()));
    }
    Ok(None)
}

/// Fetch `shas` into `mirror` unless it holds them all.
fn fetch(mirror: &Path, shas: &[String; 2]) -> Result<(), String> {
    for sha in shas {
        let spec = format!("{sha}^{{commit}}");
        if git(
            Some(mirror),
            &["cat-file", "-e", &spec],
            QUICK_TIMEOUT,
            true,
        )?
        .code
            == Some(0)
        {
            continue;
        }
        let fetched = git(
            Some(mirror),
            &[
                "fetch",
                "-q",
                "--filter=blob:none",
                "--no-tags",
                "--no-write-fetch-head",
                "origin",
                &shas[0],
                &shas[1],
            ],
            FETCH_TIMEOUT,
            false,
        )?;
        if fetched.code != Some(0) {
            return Err(format!(
                "cannot fetch the commits: {}",
                tail(&fetched.stderr)
            ));
        }
        // A ref on a base commit is what the next fetch offers as common
        // history, so it downloads only what is new.
        let _ = git(
            Some(mirror),
            &["update-ref", "refs/carry/base", &shas[1]],
            QUICK_TIMEOUT,
            false,
        );
        break;
    }
    Ok(())
}

/// Why `approved` and `merged` do not meet only on `merged`'s own
/// first-parent history, or `None`. A merge base `b` is on it exactly when
/// `merged~n` is `b`, for the `n` first-parent commits of `merged` that `b`
/// does not reach.
fn off_first_parent(mirror: &Path, approved: &str, merged: &str) -> Result<Option<String>, String> {
    let bases = git(
        Some(mirror),
        &["merge-base", "--all", approved, merged],
        QUICK_TIMEOUT,
        true,
    )?;
    let found: Vec<&str> = bases.stdout.split_whitespace().collect();
    if bases.code != Some(0) || found.is_empty() || !found.iter().all(|sha| full_sha(sha)) {
        return Ok(Some(format!(
            "{} and {} have no merge base",
            &approved[..12],
            &merged[..12]
        )));
    }
    for base in found {
        let exclude = format!("^{base}");
        let count = git(
            Some(mirror),
            &["rev-list", "--first-parent", "--count", merged, &exclude],
            QUICK_TIMEOUT,
            true,
        )?;
        let steps = count.stdout.trim();
        if count.code != Some(0) || steps.is_empty() || !steps.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("cannot read {}'s history", &merged[..12]));
        }
        let spec = format!("{merged}~{steps}");
        let at = git(
            Some(mirror),
            &["rev-parse", "--verify", &spec],
            QUICK_TIMEOUT,
            true,
        )?;
        if at.code != Some(0) {
            return Err(format!("cannot read {}'s history", &merged[..12]));
        }
        if at.stdout.trim() != base {
            return Ok(Some(format!(
                "the merge base {} of {} and {} is not on {}'s first-parent history: the \
                 base absorbed a commit the approved head carried, so the comparison the \
                 approval was given against no longer shows what the head changes",
                &base[..12],
                &approved[..12],
                &merged[..12],
                &merged[..12]
            )));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_credential_helper_names_only_a_shell_inert_gh() {
        for (path, ok) in [
            ("/opt/homebrew/bin/gh", true),
            ("/usr/bin/gh", true),
            ("gh", false),
            ("/bin/gh;touch pwned", false),
            ("/opt/x/gh $(id)", false),
            ("/opt/x/'gh'", false),
            ("/", false),
        ] {
            assert_eq!(shell_inert_path(path), ok, "{path}");
        }
    }
}
