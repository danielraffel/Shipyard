//! The merge-only carry's git check: every merged parent on the carried
//! chain, and every merge base of the approved head and the newest merged
//! parent, must lie on the base branch's first-parent history, read from the
//! base branch's tip.
//!
//! A merge base reached through a merge's second parent is a commit the
//! approved head carried that reached the base by another route (a sibling or
//! stacked pull request landing by a merge commit). The comparison against
//! the base then starts at that commit, so anything the pull request did to
//! it, such as reverting it, drops out of every listing the carry reads, and
//! the head would land a change no reviewer was shown. The history is read
//! from the base tip, never from a merged parent: the head's author picks the
//! merged parents, and a sibling's tip carries its own first-parent history.
//!
//! The commits are read from a bare blob-less partial clone per repository
//! under [`MIRROR_DIR_ENV`] (default `~/.cache/shipyard/carry-mirror`),
//! fetched from [`MIRROR_REMOTE_ENV`] (a URL or path with `{repo}` replaced;
//! default [`MIRROR_REMOTE_DEFAULT`]). A check that cannot run refuses the
//! carry, so `off` in either stops every merge-only carry on this host. The
//! Python guard's `carry_merge_base_refusal` is the same. Both can also prove
//! the new head tree under the same mirror lock.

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
const FETCH_TIMEOUT: Duration = Duration::from_mins(10);
const MERGE_TREE_TIMEOUT: Duration = Duration::from_mins(5);
const QUICK_TIMEOUT: Duration = Duration::from_mins(1);
/// Longer than a fetch another check may be running under the lock.
const LOCK_WAIT: Duration = Duration::from_mins(11);

/// Configuration pinned on every git command the check runs, so nothing but
/// the commits themselves decides what it reads: the empty tree as the only
/// attribute source, no replace refs, no commit-graph read or written, and no
/// hooks.
const PINS: [&str; 14] = [
    "-c",
    "attr.tree=4b825dc642cb6eb9a060e54bf8d69288fbee4904",
    "-c",
    "core.attributesFile=/dev/null",
    "-c",
    "core.useReplaceRefs=false",
    "-c",
    "core.commitGraph=false",
    "-c",
    "fetch.writeCommitGraph=false",
    "-c",
    "gc.writeCommitGraph=false",
    "-c",
    "core.hooksPath=/dev/null",
];

const MERGE_TREE_PINS: [&str; 6] = [
    "-c",
    "merge.renames=true",
    "-c",
    "merge.directoryRenames=conflict",
    "-c",
    "merge.renormalize=false",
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
/// grafts, a shallow boundary, objects borrowed from another store, a
/// commit-graph standing in for the commits, or a `commondir` pointing the
/// repository elsewhere. Any of them, in any form, refuses the check.
const MIRROR_STEERING_FILES: [&str; 8] = [
    "info/attributes",
    "info/grafts",
    "shallow",
    "objects/info/alternates",
    "objects/info/http-alternates",
    "objects/info/commit-graph",
    "objects/info/commit-graphs",
    "commondir",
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
fn settings() -> Result<(PathBuf, String), String> {
    MIRROR_OVERRIDE
        .with(|cell| cell.borrow().clone())
        .ok_or_else(switched_off)
}

#[cfg(not(test))]
fn settings() -> Result<(PathBuf, String), String> {
    resolve(
        std::env::var(MIRROR_REMOTE_ENV).ok(),
        std::env::var(MIRROR_DIR_ENV).ok(),
        std::env::var_os("HOME"),
    )
}

fn switched_off() -> String {
    format!("{MIRROR_REMOTE_ENV} or {MIRROR_DIR_ENV} is off")
}

/// Where the mirrors live and what they fetch from, given [`MIRROR_REMOTE_ENV`],
/// [`MIRROR_DIR_ENV`] and `HOME`; or why the check cannot run.
fn resolve(
    remote: Option<String>,
    dir: Option<String>,
    home: Option<std::ffi::OsString>,
) -> Result<(PathBuf, String), String> {
    let remote = remote
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| MIRROR_REMOTE_DEFAULT.to_owned());
    let dir = dir.filter(|value| !value.is_empty());
    if remote.trim().eq_ignore_ascii_case("off")
        || dir
            .as_deref()
            .is_some_and(|dir| dir.trim().eq_ignore_ascii_case("off"))
    {
        return Err(switched_off());
    }
    let dir = match dir {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(home.filter(|home| !home.is_empty()).ok_or_else(|| {
            format!("the mirror directory is unknown: neither {MIRROR_DIR_ENV} nor HOME is set")
        })?)
        .join(".cache/shipyard/carry-mirror"),
    };
    Ok((dir, remote))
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

/// Whether `base` may be named in the fetch refspec: letters, digits and
/// `._/-`, starting with a letter or digit, with no `..` or `//`, and not
/// ending in `/` or `.lock` (in any case).
fn branch_name_ok(base: &str) -> bool {
    base.bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && base
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b'-'))
        && !base.contains("..")
        && !base.contains("//")
        && !base.ends_with('/')
        && !base
            .rsplit_once('.')
            .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case("lock"))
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

/// What the check reads: the base branch, the approved head, every merged
/// parent on the carried chain, the newest of them, the base the review was
/// shown, and the base tip the API reports.
struct Subject<'a> {
    base: &'a str,
    approved: String,
    merged: Vec<String>,
    newest: String,
    reviewed_base: String,
    api_tip: String,
}

/// The refusal when the deciding approval recorded no review base.
fn no_review_base() -> String {
    "the approval records no review base (a `review-base: <sha>` line in its verdict \
     trailer), so the carry cannot tell what the review was shown"
        .to_owned()
}

/// Why the approved head cannot carry across the merged parents on the
/// base's first-parent history, or `None` if the history and review base agree.
#[must_use]
pub fn merge_base_refusal(
    repo: &str,
    base: &str,
    approved: &str,
    merged: &[String],
    newest: &str,
    reviewed_base: Option<&str>,
    api_tip: &str,
) -> Option<String> {
    check_carry(
        repo,
        base,
        (approved, None),
        merged,
        newest,
        reviewed_base,
        api_tip,
    )
    .err()
}

/// Check the base's first-parent history against the recorded review base.
/// If a candidate head is supplied, also return the tree of its clean merge.
pub(super) fn check_carry(
    repo: &str,
    base: &str,
    (approved, head): (&str, Option<&str>),
    merged: &[String],
    newest: &str,
    reviewed_base: Option<&str>,
    api_tip: &str,
) -> Result<Option<String>, String> {
    let unchecked = |why: &str| format!("its merge base cannot be checked ({why})");
    let (root, template) = settings().map_err(|why| unchecked(&why))?;
    if !repo_name_ok(repo) {
        return Err(unchecked(&format!("{repo:?} is not a repository name")));
    }
    if !branch_name_ok(base) {
        return Err(unchecked(&format!("{base:?} is not a branch name")));
    }
    let reviewed_base = reviewed_base.ok_or_else(no_review_base)?;
    let subject = Subject {
        base,
        approved: approved.to_ascii_lowercase(),
        merged: merged.iter().map(|sha| sha.to_ascii_lowercase()).collect(),
        newest: newest.to_ascii_lowercase(),
        reviewed_base: reviewed_base.to_ascii_lowercase(),
        api_tip: api_tip.trim().to_ascii_lowercase(),
    };
    let head = head.map(str::to_ascii_lowercase);
    if !full_sha(&subject.api_tip) {
        return Err(unchecked(&format!("cannot read the tip of {base}")));
    }
    if ![&subject.approved, &subject.newest, &subject.reviewed_base]
        .into_iter()
        .chain(&subject.merged)
        .chain(&head)
        .all(|sha| full_sha(sha))
    {
        return Err(unchecked("a commit is not a full SHA"));
    }
    let (mirror, _lock) = open(&root, &template, repo).map_err(|why| unchecked(&why))?;
    let mut wanted: Vec<&str> = vec![&subject.approved, &subject.newest];
    for sha in subject
        .merged
        .iter()
        .chain([&subject.reviewed_base])
        .chain(&head)
    {
        if !wanted.contains(&sha.as_str()) {
            wanted.push(sha);
        }
    }
    fetch(&mirror, base, &wanted).map_err(|why| unchecked(&why))?;
    if let Some(why) = off_first_parent(&mirror, &subject).map_err(|why| unchecked(&why))? {
        return Err(why);
    }
    head.map(|head| merge_tree(&mirror, &subject.approved, &subject.newest, &head))
        .transpose()
}

/// The repository's mirror, created and configured, and the lock that holds
/// it for this check. Nothing is written until the root, the owner directory
/// and any existing mirror are known to be this user's alone.
fn open(root: &Path, template: &str, repo: &str) -> Result<(PathBuf, std::fs::File), String> {
    let lower = repo.to_ascii_lowercase();
    let (owner, name) = lower.split_once('/').unwrap_or((&lower, ""));
    let parent = root.join(owner);
    let mirror = parent.join(format!("{name}.git"));
    let remote = template.replace("{repo}", repo);
    for dir in [root, parent.as_path()] {
        if std::fs::symlink_metadata(dir).is_err() {
            make_private_dir(dir)?;
        }
        private_dir(dir)?;
    }
    if std::fs::symlink_metadata(&mirror).is_ok() {
        private_dir(&mirror)?;
    }
    let lock = open_lock(&parent.join(format!("{name}.lock")))?;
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
        private_dir(&mirror)?;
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

/// Create `dir`, and any missing directory above it, readable only by this
/// user.
fn make_private_dir(dir: &Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .map_err(|error| format!("cannot create the mirror: {error}"))
}

/// Refuses unless `dir` is a directory, not a symlink, owned by this user
/// and writable by no one else.
fn private_dir(dir: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|error| format!("cannot read {}: {error}", dir.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("{} is a symlink", dir.display()));
    }
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.uid() != nix::unistd::geteuid().as_raw() || meta.mode() & 0o022 != 0 {
            return Err(format!("{} is writable by another user", dir.display()));
        }
    }
    Ok(())
}

/// The lock file, opened without following a symlink, created readable only
/// by this user, and never truncated.
fn open_lock(path: &Path) -> Result<std::fs::File, String> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options
            .mode(0o600)
            .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
    }
    options
        .open(path)
        .map_err(|error| format!("cannot lock the mirror: {error}"))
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
    for path in [mirror.parent().unwrap_or(mirror), mirror] {
        if let Err(why) = private_dir(path) {
            return Ok(Some(why));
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
        &["config", "--local", "--name-only", "--list", "-z"],
        QUICK_TIMEOUT,
        true,
    )?;
    if keys.code != Some(0) {
        return Ok(Some("the mirror's config is unreadable".to_owned()));
    }
    // Whole keys, split on NUL: a subsection may hold whitespace.
    let mut foreign: Vec<&str> = keys
        .stdout
        .split('\0')
        .filter(|key| !key.is_empty() && !MIRROR_CONFIG_KEYS.contains(key))
        .collect();
    foreign.sort_unstable();
    if let Some(key) = foreign.first() {
        return Ok(Some(format!(
            "the mirror's config holds {key:?}, which the carry check never writes"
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

/// Fetch the tip of `base` into `refs/carry/tip`, with any of `shas` the
/// mirror does not hold. The tip is fetched every time: it is what the check
/// reads first-parent history from.
fn fetch(mirror: &Path, base: &str, shas: &[&str]) -> Result<(), String> {
    let tip = format!("+refs/heads/{base}:refs/carry/tip");
    let mut args = vec![
        "fetch",
        "-q",
        "--filter=blob:none",
        "--no-tags",
        "--no-write-fetch-head",
        "origin",
        tip.as_str(),
    ];
    for sha in shas {
        let spec = format!("{sha}^{{commit}}");
        let held = git(
            Some(mirror),
            &["cat-file", "-e", &spec],
            QUICK_TIMEOUT,
            true,
        )?;
        if held.code != Some(0) {
            args.push(sha);
        }
    }
    let fetched = git(Some(mirror), &args, FETCH_TIMEOUT, false)?;
    if fetched.code != Some(0) {
        return Err(format!(
            "cannot fetch the commits: {}",
            tail(&fetched.stderr)
        ));
    }
    Ok(())
}

/// Why the subject is off its base's first-parent history, or `None`. The
/// history is read from the fetched base tip `T`.
fn off_first_parent(mirror: &Path, subject: &Subject<'_>) -> Result<Option<String>, String> {
    let read = git(
        Some(mirror),
        &["rev-parse", "--verify", "refs/carry/tip^{commit}"],
        QUICK_TIMEOUT,
        true,
    )?;
    let tip = read.stdout.trim();
    if read.code != Some(0) || !full_sha(tip) {
        return Err(format!("cannot read the tip of {}", subject.base));
    }
    let base = subject.base;
    if tip != subject.api_tip {
        return Err(format!(
            "the fetched tip of {base}, {}, is not the {} GitHub reports",
            &tip[..12],
            &subject.api_tip[..12]
        ));
    }
    for merged in &subject.merged {
        if !on_first_parent(mirror, tip, merged)? {
            return Ok(Some(format!(
                "merged parent {} is not on {base}'s first-parent history: the merge brought \
                 in a commit that did not reach {base} as one of its own updates",
                &merged[..12]
            )));
        }
    }
    let (approved, newest) = (&subject.approved, &subject.newest);
    let bases = git(
        Some(mirror),
        &["merge-base", "--all", approved, newest],
        QUICK_TIMEOUT,
        true,
    )?;
    let found: Vec<&str> = bases.stdout.split_whitespace().collect();
    if bases.code != Some(0) || found.is_empty() || !found.iter().all(|sha| full_sha(sha)) {
        return Ok(Some(format!(
            "{} and {} have no merge base",
            &approved[..12],
            &newest[..12]
        )));
    }
    for found in &found {
        if !on_first_parent(mirror, tip, found)? {
            return Ok(Some(format!(
                "the merge base {} of {} and {} is not on {base}'s first-parent history: the \
                 base absorbed a commit the approved head carried, so the comparison the \
                 approval was given against no longer shows what the head changes",
                &found[..12],
                &approved[..12],
                &newest[..12]
            )));
        }
    }
    let reviewed = &subject.reviewed_base;
    if !on_first_parent(mirror, tip, reviewed)? {
        return Ok(Some(format!(
            "the review base {} the approval recorded is not on {base}'s first-parent history",
            &reviewed[..12]
        )));
    }
    if !is_ancestor(mirror, reviewed, approved)? {
        return Ok(Some(format!(
            "the review base {} the approval recorded is not an ancestor of the approved \
             head {}: the merge base of a comparison against the head always is, so the \
             line does not name the comparison the reviewer read",
            &reviewed[..12],
            &approved[..12]
        )));
    }
    for found in found {
        if !is_ancestor(mirror, found, reviewed)? {
            return Ok(Some(format!(
                "the merge base {} of {} and {} is newer than the review base {} the \
                 approval recorded: {base} took in a commit the approved head carried after \
                 the review (a merge-queue commit it was built on), so the comparison the \
                 reviewer read no longer shows what the head changes",
                &found[..12],
                &approved[..12],
                &newest[..12],
                &reviewed[..12]
            )));
        }
    }
    Ok(None)
}

pub(super) fn merge_tree(
    mirror: &Path,
    approved: &str,
    newest: &str,
    head: &str,
) -> Result<String, String> {
    let bases = git(
        Some(mirror),
        &["merge-base", "--all", approved, newest],
        QUICK_TIMEOUT,
        true,
    )?;
    if bases.code != Some(0) {
        return Err(format!(
            "cannot read the merge bases of {}",
            &approved[..12]
        ));
    }
    let count = bases.stdout.split_whitespace().count();
    if count != 1 {
        return Err(format!(
            "{} and {} have {count} merge bases, not one, so git's merge is not one the review can stand for",
            &approved[..12],
            &newest[..12]
        ));
    }
    let read = git(
        Some(mirror),
        &["rev-parse", "--verify", &format!("{head}^{{tree}}")],
        QUICK_TIMEOUT,
        true,
    )?;
    let tree = read.stdout.trim();
    if read.code != Some(0) || !full_sha(tree) {
        return Err(format!("cannot read {}'s tree", &head[..12]));
    }
    // The partial clone fetches merge inputs on demand. PINS supplies empty attributes.
    let mut args = MERGE_TREE_PINS.to_vec();
    args.extend([
        "merge-tree",
        "--write-tree",
        "--no-messages",
        approved,
        newest,
    ]);
    let merge = git(Some(mirror), &args, MERGE_TREE_TIMEOUT, false)?;
    if merge.code == Some(1) {
        return Err(format!(
            "merging {} into {} conflicts, so the head resolved a conflict no reviewer was shown",
            &newest[..12],
            &approved[..12]
        ));
    }
    let written = merge.stdout.lines().next().unwrap_or_default().trim();
    if merge.code != Some(0) || !full_sha(written) {
        return Err(format!("git merge-tree failed: {}", tail(&merge.stderr)));
    }
    if written != tree {
        return Err(format!(
            "{}'s tree is not git's merge of {} and {} ({}): the merge was edited",
            &head[..12],
            &approved[..12],
            &newest[..12],
            &written[..12]
        ));
    }
    Ok(written.to_owned())
}

/// Whether `commit` is an ancestor of (or is) `descendant`.
fn is_ancestor(mirror: &Path, commit: &str, descendant: &str) -> Result<bool, String> {
    let done = git(
        Some(mirror),
        &["merge-base", "--is-ancestor", commit, descendant],
        QUICK_TIMEOUT,
        true,
    )?;
    match done.code {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!("cannot read {}'s history", &commit[..12])),
    }
}

/// Whether `commit` is on `tip`'s first-parent history: `tip~n` is `commit`,
/// for the `n` first-parent commits of `tip` that `commit` does not reach.
fn on_first_parent(mirror: &Path, tip: &str, commit: &str) -> Result<bool, String> {
    let exclude = format!("^{commit}");
    let count = git(
        Some(mirror),
        &["rev-list", "--first-parent", "--count", tip, &exclude],
        QUICK_TIMEOUT,
        true,
    )?;
    let steps = count.stdout.trim();
    if count.code != Some(0) || steps.is_empty() || !steps.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("cannot read {}'s history", &commit[..12]));
    }
    // Past the root there is no `tip~n`, and `commit` is not on the history.
    let spec = format!("{tip}~{steps}");
    let at = git(
        Some(mirror),
        &["rev-parse", "--verify", "--quiet", &spec],
        QUICK_TIMEOUT,
        true,
    )?;
    Ok(at.code == Some(0) && at.stdout.trim() == commit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_tree_pins_override_git_defaults() {
        let repo = tempfile::tempdir().expect("tempdir");
        let path = repo.path().to_str().expect("path");
        let init =
            git(None, &["init", "-q", "--bare", path], QUICK_TIMEOUT, true).expect("git init");
        assert_eq!(init.code, Some(0));
        for (key, expected) in [
            ("attr.tree", "4b825dc642cb6eb9a060e54bf8d69288fbee4904"),
            ("merge.renames", "true"),
            ("merge.directoryRenames", "conflict"),
            ("merge.renormalize", "false"),
        ] {
            let mut args = MERGE_TREE_PINS.to_vec();
            args.extend(["config", "--get", key]);
            let read = git(Some(repo.path()), &args, QUICK_TIMEOUT, true).expect("git config");
            assert_eq!(read.stdout.trim(), expected, "{key}");
        }
    }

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

    #[test]
    fn without_home_the_mirror_directory_is_unknown_not_off() {
        let why = resolve(None, None, None).expect_err("refused");
        assert!(
            why.contains("the mirror directory is unknown") && why.contains(MIRROR_DIR_ENV),
            "{why}"
        );
        assert!(!why.contains("is off"), "{why}");
        assert_eq!(resolve(None, None, Some("".into())), Err(why));
        // Controls: off still reads as off, and HOME or the setting names it.
        assert_eq!(
            resolve(Some("off".to_owned()), None, None),
            Err(switched_off())
        );
        assert_eq!(
            resolve(None, None, Some("/h".into())).map(|(dir, _)| dir),
            Ok(PathBuf::from("/h/.cache/shipyard/carry-mirror"))
        );
        assert_eq!(
            resolve(None, Some("/m".to_owned()), None).map(|(dir, _)| dir),
            Ok(PathBuf::from("/m"))
        );
    }

    #[test]
    fn only_a_plain_branch_name_is_fetched() {
        for (name, ok) in [
            ("main", true),
            ("release/1.2", true),
            ("feature/x-y_z", true),
            ("", false),
            ("-main", false),
            (".main", false),
            ("/main", false),
            ("+main", false),
            ("a..b", false),
            ("a//b", false),
            ("main/", false),
            ("main.lock", false),
            ("ma in", false),
            ("ma:in", false),
            ("refs/heads/*", false),
        ] {
            assert_eq!(branch_name_ok(name), ok, "{name:?}");
        }
        let sha = "0".repeat(40);
        let mirrors = tempfile::tempdir().expect("tempdir");
        let refused = with_mirror(mirrors.path(), "/nonexistent", || {
            merge_base_refusal(
                "a/b",
                "-main",
                &sha,
                std::slice::from_ref(&sha),
                &sha,
                Some(&sha),
                &sha,
            )
        })
        .expect("refused");
        assert!(
            refused.contains("cannot be checked") && refused.contains("is not a branch name"),
            "{refused}"
        );
    }
}
