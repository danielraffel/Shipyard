//! The merge-tree rule of the merge-only carry.
//!
//! A head carries its approval under this rule when its tree is exactly what
//! `git merge-tree --write-tree` makes of the approved head and the newest
//! merged base commit, with no conflict: every line at the head is then
//! reviewed content or base content, combined by git's deterministic merge,
//! the operation a merge queue performs.
//!
//! The commits are read from a bare blob-less partial clone per repository
//! under [`MIRROR_DIR_ENV`] (default `~/.cache/shipyard/carry-mirror`),
//! fetched from [`MIRROR_REMOTE_ENV`] (a URL or path with `{repo}` replaced;
//! default [`MIRROR_REMOTE_DEFAULT`]). `off` in either turns the rule off.
//! The Python guard's `merge_tree_carry` is the same.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Where the mirrors live.
pub const MIRROR_DIR_ENV: &str = "SHIPYARD_CARRY_MIRROR_DIR";
/// Where a mirror fetches from.
pub const MIRROR_REMOTE_ENV: &str = "SHIPYARD_CARRY_MIRROR_REMOTE";
/// Why the rule did not run when it is turned off; the carry's refusal then
/// names only the blob rule.
pub const OFF: &str = "the merge-tree proof is off";
/// The remote when [`MIRROR_REMOTE_ENV`] is unset.
pub const MIRROR_REMOTE_DEFAULT: &str = "https://github.com/{repo}.git";
const FETCH_TIMEOUT: Duration = Duration::from_secs(600);
const MERGE_TREE_TIMEOUT: Duration = Duration::from_secs(300);
const QUICK_TIMEOUT: Duration = Duration::from_secs(60);
const LOCK_WAIT: Duration = Duration::from_secs(60);

/// Configuration that could steer a merge, pinned on every git command the
/// rule runs: no attributes from any tree or file (a `merge=union` attribute
/// would resolve a conflict silently), git's default rename handling, and a
/// directory rename reported as a conflict rather than applied.
const PINS: [&str; 12] = [
    "-c",
    "attr.tree=4b825dc642cb6eb9a060e54bf8d69288fbee4904",
    "-c",
    "core.attributesFile=/dev/null",
    "-c",
    "merge.renames=true",
    "-c",
    "merge.directoryRenames=conflict",
    "-c",
    "merge.renormalize=false",
    "-c",
    "core.useReplaceRefs=false",
];

/// The only local config keys a mirror may hold: what `git init --bare` and
/// this rule write. Anything else (a merge driver, an include, a filter) was
/// put there by someone else, and the proof does not run on it.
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

/// Files that would change what the mirror's objects mean: attributes,
/// grafts, a shallow boundary, or objects borrowed from another store.
const MIRROR_STEERING_FILES: [&str; 5] = [
    "info/attributes",
    "info/grafts",
    "shallow",
    "objects/info/alternates",
    "objects/info/http-alternates",
];

/// What the merge-tree rule found.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// The head's tree is git's clean merge; the tree it wrote.
    Carries(String),
    /// A conflict, or a head tree that differs from git's merge.
    Disagrees(String),
    /// The rule could not run; never a carry.
    Unavailable(String),
}

#[cfg(test)]
thread_local! {
    static MIRROR_OVERRIDE: std::cell::RefCell<Option<(PathBuf, String)>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `body` with mirrors under `dir`, fetched from `remote`, on this
/// thread. Without it a test never runs the rule.
#[cfg(test)]
pub(crate) fn with_mirror<T>(dir: &Path, remote: &str, body: impl FnOnce() -> T) -> T {
    MIRROR_OVERRIDE.with(|cell| *cell.borrow_mut() = Some((dir.to_path_buf(), remote.to_owned())));
    let result = body();
    MIRROR_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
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

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// `git` with no system or global configuration: only the mirror's own
/// config, which this rule writes, applies. `Err` on a spawn failure or a
/// timeout.
fn git(mirror: Option<&Path>, args: &[&str], timeout: Duration) -> Result<Ran, String> {
    git_with(mirror, args, timeout, false)
}

/// [`git`], with `local_only` refusing the partial clone's lazy fetch of a
/// missing object: a presence check must not fetch one commit without its
/// history.
fn git_with(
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
    command
        .args(PINS)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot run git: {error}"))?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out = std::thread::spawn(move || {
        // A path git prints need not be UTF-8.
        let mut bytes = Vec::new();
        if let Some(pipe) = stdout.as_mut() {
            let _ = pipe.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let err = std::thread::spawn(move || {
        // A path git prints need not be UTF-8.
        let mut bytes = Vec::new();
        if let Some(pipe) = stderr.as_mut() {
            let _ = pipe.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let status = match wait_timeout::ChildExt::wait_timeout(&mut child, timeout) {
        Ok(Some(status)) => status,
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("git {} timed out", args.first().unwrap_or(&"")));
        }
        Err(error) => return Err(format!("cannot wait for git: {error}")),
    };
    Ok(Ran {
        code: status.code(),
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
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

/// Whether `head` is exactly git's merge of `approved` and `merged`.
#[must_use]
pub fn carry(repo: &str, approved: &str, merged: &str, head: &str) -> Outcome {
    let Some((root, template)) = settings() else {
        return Outcome::Unavailable(OFF.to_owned());
    };
    if !repo_name_ok(repo) {
        return Outcome::Unavailable(format!("{repo:?} is not a repository name"));
    }
    let shas = [approved, merged, head].map(str::to_ascii_lowercase);
    if !shas.iter().all(|sha| full_sha(sha)) {
        return Outcome::Unavailable("a commit is not a full SHA".to_owned());
    }
    match prove(&root, &template, repo, &shas) {
        Ok(outcome) => outcome,
        Err(why) => Outcome::Unavailable(why),
    }
}

/// The repository's mirror, created and configured, and the lock that holds
/// it for this proof.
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
    // Another proof may hold the mirror through a long first fetch; past
    // LOCK_WAIT this one gives way to the blob rule rather than queue.
    let waited = std::time::Instant::now();
    while fs2::FileExt::try_lock_exclusive(&lock).is_err() {
        if waited.elapsed() > LOCK_WAIT {
            return Err("another proof holds the mirror".to_owned());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    if !mirror.join("HEAD").is_file() {
        let path = mirror.to_string_lossy().into_owned();
        let made = git(None, &["init", "-q", "--bare", &path], QUICK_TIMEOUT)?;
        if made.code != Some(0) {
            return Err(format!("cannot create the mirror: {}", tail(&made.stderr)));
        }
        owner_only(&mirror)?;
    }
    let helper = if remote.starts_with("https://") {
        let gh = std::env::var("GHAPP_REAL_GH").unwrap_or_else(|_| "gh".to_owned());
        format!("!'{gh}' auth git-credential")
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
        let done = git(Some(&mirror), &["config", key, value], QUICK_TIMEOUT)?;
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

/// Why `mirror` may not be trusted for a proof, or `None`. The proof trusts
/// the mirror's objects, so a mirror another user can write, or one holding
/// state this rule never writes, is refused.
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
        let path = mirror.join(name);
        if let Ok(meta) = std::fs::symlink_metadata(&path)
            && (!meta.is_file() || meta.len() > 0)
        {
            return Ok(Some(format!("the mirror holds {name}")));
        }
    }
    let keys = git_with(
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
            "the mirror's config holds {key}, which this rule never writes"
        )));
    }
    let replaced = git_with(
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

/// Why `approved` and `merged` do not meet at one commit on `merged`'s own
/// first-parent history, or `None`. A merge base reached some other way (a
/// sibling commit the pull request merged with `-s ours`, then the base
/// landed) lets git's merge keep the pull request's side of a base change no
/// reviewer was shown.
fn foreign_merge_base(
    mirror: &Path,
    approved: &str,
    merged: &str,
) -> Result<Option<String>, String> {
    let bases = git_with(
        Some(mirror),
        &["merge-base", "--all", approved, merged],
        QUICK_TIMEOUT,
        true,
    )?;
    let found: Vec<&str> = bases.stdout.split_whitespace().collect();
    if bases.code != Some(0) || found.len() != 1 {
        return Ok(Some(format!(
            "{} and {} have {} merge bases, not one",
            &approved[..12],
            &merged[..12],
            if found.is_empty() {
                "no".to_owned()
            } else {
                found.len().to_string()
            }
        )));
    }
    let chain = git_with(
        Some(mirror),
        &["rev-list", "--first-parent", merged],
        Duration::from_secs(120),
        true,
    )?;
    if chain.code != Some(0) {
        return Err(format!("cannot read {}'s history", &merged[..12]));
    }
    if !chain.stdout.split_whitespace().any(|sha| sha == found[0]) {
        return Ok(Some(format!(
            "the merge base {} is not on {}'s first-parent history",
            &found[0][..12],
            &merged[..12]
        )));
    }
    Ok(None)
}

/// Fetch `shas` into `mirror` unless it holds them all.
fn fetch(mirror: &Path, shas: &[String; 3]) -> Result<(), String> {
    let [approved, merged, head] = shas;
    let mut have = true;
    for sha in shas {
        let spec = format!("{sha}^{{commit}}");
        if git_with(
            Some(mirror),
            &["cat-file", "-e", &spec],
            QUICK_TIMEOUT,
            true,
        )?
        .code
            != Some(0)
        {
            have = false;
            break;
        }
    }
    if !have {
        let fetched = git(
            Some(mirror),
            &[
                "fetch",
                "-q",
                "--filter=blob:none",
                "--no-tags",
                "--no-write-fetch-head",
                "origin",
                approved,
                merged,
                head,
            ],
            FETCH_TIMEOUT,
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
            &["update-ref", "refs/carry/base", merged],
            QUICK_TIMEOUT,
        );
    }
    Ok(())
}

fn prove(root: &Path, template: &str, repo: &str, shas: &[String; 3]) -> Result<Outcome, String> {
    let [approved, merged, head] = shas;
    let (mirror, lock) = open(root, template, repo)?;
    fetch(&mirror, shas)?;
    let spec = format!("{head}^{{tree}}");
    let tree = git_with(
        Some(&mirror),
        &["rev-parse", "--verify", &spec],
        QUICK_TIMEOUT,
        true,
    )?;
    if tree.code != Some(0) {
        return Err(format!("cannot read {}'s tree", &head[..12]));
    }
    if let Some(why) = foreign_merge_base(&mirror, approved, merged)? {
        return Ok(Outcome::Disagrees(why));
    }
    let merge = git(
        Some(&mirror),
        &[
            "merge-tree",
            "--write-tree",
            "--no-messages",
            approved,
            merged,
        ],
        MERGE_TREE_TIMEOUT,
    )?;
    drop(lock);
    let written = merge.stdout.lines().next().unwrap_or("").trim().to_owned();
    if merge.code == Some(1) {
        return Ok(Outcome::Disagrees(format!(
            "merging {} into {} conflicts, so the head resolved a conflict",
            &merged[..12],
            &approved[..12]
        )));
    }
    if merge.code != Some(0) || !full_sha(&written) {
        return Err(format!("git merge-tree failed: {}", tail(&merge.stderr)));
    }
    if written != tree.stdout.trim() {
        return Ok(Outcome::Disagrees(format!(
            "{}'s tree is not git's merge of {} and {} ({})",
            &head[..12],
            &approved[..12],
            &merged[..12],
            &written[..12]
        )));
    }
    Ok(Outcome::Carries(written))
}
