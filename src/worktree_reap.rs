//! Classify and retire agent worktrees whose work has landed.
//!
//! Every checkout under a set of roots lands in exactly one class:
//!
//! * `Safe`: clean, idle, no process inside, and its work is provably elsewhere
//!   (HEAD is in the remote default branch, or its PR is merged or closed and
//!   every local commit is on that PR). Only this class is ever removed.
//! * `Orphaned`: unpushed commits or dirty paths with no open PR. Never removed.
//! * `Active`: an open PR, a recent change, a live process, a lock, a keep
//!   marker, or anything this module could not read. Kept.
//! * `NonGit`: a directory that is not a checkout. Listed only.
//!
//! A root holding thousands of trees costs a few git calls per tree. A fact that
//! cannot be read keeps the tree.
//!
//! Removal never uses `rm -rf`: a registered worktree goes through
//! `git worktree remove` (no `--force`), then `git worktree prune` and
//! `git branch -d`; a clone, or an untracked build directory that blocks git,
//! goes through `trash` when one is installed and otherwise stays.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use serde::Serialize;

const DAY: f64 = 86_400.0;

/// Class a tree is put in.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Class {
    /// Landed and idle: removed by `--apply`.
    Safe,
    /// Unpushed or dirty work with no open PR: never removed.
    Orphaned,
    /// In use, recent, or unreadable: kept.
    Active,
    /// Not a git checkout: listed only.
    NonGit,
}

/// How a directory is stored.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// Linked worktree of another repository.
    Worktree,
    /// A repository with its own `.git` directory.
    Clone,
    /// Not a checkout.
    NonGit,
}

/// What GitHub says about a branch's pull requests.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrState {
    /// At least one open PR.
    Open,
    /// Merged; carries the PR head SHA when known.
    Merged(Option<String>),
    /// Closed unmerged; carries the PR head SHA when known.
    Closed(Option<String>),
    /// No PR for this branch.
    NoPr,
    /// The lookup failed.
    Unknown,
}

/// Source of pull-request facts. Tests use a fake; production uses `GitHub`.
pub trait PrOracle: Sync {
    /// Head branch names with an open PR, or `None` when the listing failed.
    fn open_heads(&self, slug: &str) -> Option<HashSet<String>>;
    /// State of the newest PRs whose head is `branch`.
    fn branch_state(&self, slug: &str, branch: &str) -> PrState;
}

/// Tunables for one pass.
#[derive(Clone, Debug)]
pub struct Options {
    /// Trees changed more recently than this many days stay `Active`.
    pub min_age_days: f64,
    /// Live process working directories; `None` keeps every tree.
    pub cwds: Option<HashSet<PathBuf>>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            min_age_days: 2.0,
            cwds: None,
        }
    }
}

/// One directory under a root.
#[derive(Clone, Debug, Serialize)]
#[allow(missing_docs, reason = "fields are named for what they hold")]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub kind: Kind,
    pub class: Class,
    pub reason: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub slug: Option<String>,
    pub age_days: Option<f64>,
    pub unpushed: Option<u64>,
    pub dirty: Option<usize>,
    pub size_kb: Option<u64>,
    #[serde(skip)]
    common: Option<PathBuf>,
    #[serde(skip)]
    gitdir: Option<PathBuf>,
    #[serde(skip)]
    is_clone: bool,
    #[serde(skip)]
    untracked_build: Vec<String>,
}

impl Entry {
    /// An entry for one explicit checkout path.
    #[must_use]
    pub fn standalone(path: PathBuf) -> Self {
        let name = path.display().to_string();
        Self::new(path, name, Kind::Worktree)
    }

    fn new(path: PathBuf, name: String, kind: Kind) -> Self {
        Self {
            path,
            name,
            kind,
            class: Class::Active,
            reason: String::new(),
            branch: None,
            head: None,
            slug: None,
            age_days: None,
            unpushed: None,
            dirty: None,
            size_kb: None,
            common: None,
            gitdir: None,
            is_clone: false,
            untracked_build: Vec::new(),
        }
    }

    fn done(&mut self, class: Class, reason: impl Into<String>) {
        self.class = class;
        self.reason = reason.into();
    }
}

// --------------------------------------------------------------------------- process helpers
fn run(mut cmd: Command) -> Option<(bool, String)> {
    cmd.env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0");
    let out = cmd.output().ok()?;
    Some((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    ))
}

/// A `git` command that cannot run helpers named by the repository it inspects.
///
/// Candidate checkouts are other people's repositories: their config can name a
/// filesystem monitor, hooks or filters that `git status` would execute. The
/// command-line overrides below win over repository config, the environment
/// overrides are dropped, and [`config_untrusted`] keeps any tree whose own
/// config could still reach a helper.
fn git_command() -> Command {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.pager=cat",
        "-c",
        "core.untrackedCache=false",
    ])
    .env_remove("GIT_EXTERNAL_DIFF")
    .env_remove("GIT_PAGER")
    .env_remove("GIT_SSH_COMMAND")
    .env_remove("GIT_ASKPASS");
    cmd
}

fn git(path: &Path, args: &[&str]) -> Option<(bool, String)> {
    let mut cmd = git_command();
    cmd.arg("-C").arg(path).args(args);
    run(cmd)
}

/// Exit code of a git command, or `None` when it could not run.
fn git_code(path: &Path, args: &[&str]) -> Option<i32> {
    let mut cmd = git_command();
    cmd.arg("-C").arg(path).args(args);
    cmd.env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?
        .status
        .code()
}

/// Whether `a` is an ancestor of (or equal to) `b`: `None` when git could not tell.
fn is_ancestor(path: &Path, a: &str, b: &str) -> Option<bool> {
    match git_code(path, &["merge-base", "--is-ancestor", a, b])? {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

/// Whether the repository's own config can make git run a program.
enum ConfigTrust {
    /// Config could not be read.
    Unreadable,
    /// This setting can run a program.
    Risky(String),
    /// Nothing in the repository's config names a helper.
    Clean,
}

/// Scan the repository's own config for settings that can make git run a program.
fn config_untrusted(path: &Path) -> ConfigTrust {
    for scope in ["--local", "--worktree"] {
        let Some((ok, out)) = git(path, &["config", scope, "--list", "--name-only", "-z"]) else {
            return ConfigTrust::Unreadable;
        };
        if !ok {
            if scope == "--worktree" {
                continue;
            }
            return ConfigTrust::Unreadable;
        }
        for name in out.split('\0').filter(|n| !n.is_empty()) {
            let lower = name.to_ascii_lowercase();
            let parts: Vec<&str> = lower.split('.').collect();
            let last = parts.last().copied().unwrap_or("");
            let risky = lower.starts_with("filter.")
                || lower.starts_with("include.")
                || lower.starts_with("includeif.")
                || matches!(
                    lower.as_str(),
                    "core.fsmonitor" | "core.hookspath" | "core.sshcommand" | "core.pager"
                )
                || (lower.starts_with("diff.")
                    && parts.len() >= 3
                    && matches!(last, "command" | "textconv"))
                || (lower.starts_with("merge.") && parts.len() >= 3 && last == "driver");
            if risky {
                return ConfigTrust::Risky(name.to_owned());
            }
        }
    }
    ConfigTrust::Clean
}

fn git_ok(path: &Path, args: &[&str]) -> bool {
    git(path, args).is_some_and(|(ok, _)| ok)
}

fn sorted_children(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| rd.filter_map(Result::ok).map(|e| e.path()).collect())
        .unwrap_or_default();
    out.sort();
    out
}

// --------------------------------------------------------------------------- facts
/// `owner/repo` from a GitHub remote URL (ssh or https).
#[must_use]
pub fn slug_of(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    let rest = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.strip_prefix("https://github.com/"))?;
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let mut parts = rest.split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    let ok = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    (parts.next().is_none() && ok(owner) && ok(repo)).then(|| format!("{owner}/{repo}"))
}

fn is_build_dir(top: &str) -> bool {
    top == "_build"
        || top == ".build"
        || top == "target"
        || top == "node_modules"
        || top == "DerivedData"
        || top == ".cache"
        || top == "build"
        || top == "cmake-build-debug"
        || top == "cmake-build-release"
}

/// Split `status --porcelain=v1 -z` output into dirty paths and untracked
/// top-level build directories (which are not work).
#[must_use]
pub fn parse_status(out: &str) -> (Vec<String>, Vec<String>) {
    let mut dirty = Vec::new();
    let mut builds: Vec<String> = Vec::new();
    let mut toks = out.split('\0');
    while let Some(t) = toks.next() {
        if t.len() < 4 {
            continue;
        }
        let (code, path) = (&t[..2], &t[3..]);
        if code.starts_with(['R', 'C']) {
            toks.next();
        }
        if code == "??" {
            let top = path.split('/').next().unwrap_or(path);
            if is_build_dir(top) {
                if !builds.iter().any(|b| b == top) {
                    builds.push(top.to_owned());
                }
                continue;
            }
        }
        dirty.push(path.to_owned());
    }
    (dirty, builds)
}

fn newest_mtime(entry: &Entry) -> Option<SystemTime> {
    let mut newest: Option<SystemTime> = None;
    let mut see = |p: &Path| {
        if let Ok(t) = fs::symlink_metadata(p).and_then(|m| m.modified()) {
            newest = Some(newest.map_or(t, |n| n.max(t)));
        }
    };
    let scan = |dir: &Path, see: &mut dyn FnMut(&Path)| {
        see(dir);
        for c in sorted_children(dir) {
            see(&c);
        }
    };
    scan(&entry.path, &mut see);
    if let Some(gd) = &entry.gitdir {
        for f in ["HEAD", "index", "logs/HEAD"] {
            see(&gd.join(f));
        }
    }
    newest
}

fn gather(entry: &mut Entry) -> bool {
    let Some((true, out)) = git(
        &entry.path,
        &["rev-parse", "--git-dir", "--git-common-dir", "HEAD"],
    ) else {
        return false;
    };
    let parts: Vec<&str> = out.split_whitespace().collect();
    if parts.len() < 3 {
        return false;
    }
    let base = entry.path.clone();
    let abs = |p: &str| {
        let pb = PathBuf::from(p);
        if pb.is_absolute() { pb } else { base.join(pb) }
    };
    let (gd, common) = (abs(parts[0]), abs(parts[1]));
    entry.is_clone = fs::canonicalize(&gd).ok() == fs::canonicalize(&common).ok();
    entry.gitdir = Some(gd);
    entry.common = Some(common);
    entry.head = Some(parts[2].to_owned());
    entry.branch = git(&entry.path, &["symbolic-ref", "-q", "--short", "HEAD"])
        .filter(|(ok, o)| *ok && !o.trim().is_empty())
        .map(|(_, o)| o.trim().to_owned());
    entry.slug = git(&entry.path, &["config", "--get", "remote.origin.url"])
        .filter(|(ok, _)| *ok)
        .and_then(|(_, o)| slug_of(&o));
    true
}

fn default_ref(path: &Path) -> Option<&'static str> {
    // origin/HEAD is not trusted: some clones point it at a feature branch.
    ["refs/remotes/origin/main", "refs/remotes/origin/master"]
        .into_iter()
        .find(|r| git_ok(path, &["rev-parse", "-q", "--verify", r]))
}

/// Primary-repo argv prefix for a common git dir.
fn git_for_common(common: &Path) -> Vec<String> {
    if common.file_name().is_some_and(|n| n == ".git") {
        vec![
            "-C".into(),
            common.parent().unwrap_or(common).display().to_string(),
        ]
    } else {
        vec!["--git-dir".into(), common.display().to_string()]
    }
}

/// `realpath -> locked` for every worktree of the repo owning `common`.
fn worktree_table(common: &Path) -> BTreeMap<PathBuf, bool> {
    let mut cmd = git_command();
    cmd.args(git_for_common(common))
        .args(["worktree", "list", "--porcelain"]);
    let mut table = BTreeMap::new();
    let Some((_, out)) = run(cmd) else {
        return table;
    };
    let mut cur: Option<PathBuf> = None;
    for line in out.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            let rp = fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
            table.insert(rp.clone(), false);
            cur = Some(rp);
        } else if line.split(' ').next() == Some("locked")
            && let Some(c) = &cur
        {
            table.insert(c.clone(), true);
        }
    }
    table
}

fn under_live_cwd(path: &Path, cwds: &HashSet<PathBuf>) -> bool {
    let rp = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    cwds.iter().any(|c| c.starts_with(&rp))
}

// --------------------------------------------------------------------------- classification
/// Put `entry` in a class. Cheap protections run first, API calls last.
pub fn classify(entry: &mut Entry, opts: &Options, prs: &dyn PrOracle) {
    if entry.kind == Kind::NonGit {
        if entry.reason.is_empty() {
            entry.reason = "not a git checkout".into();
        }
        entry.class = Class::NonGit;
        entry.age_days = age_days(entry);
        return;
    }
    if !gather(entry) {
        entry.class = Class::NonGit;
        entry.reason = "broken git link (worktree metadata gone); not removed".into();
        entry.age_days = age_days(entry);
        return;
    }
    entry.age_days = age_days(entry);
    if entry.age_days.unwrap_or(0.0) < opts.min_age_days {
        return entry.done(
            Class::Active,
            format!("changed less than {} days ago", opts.min_age_days),
        );
    }
    let Some(cwds) = &opts.cwds else {
        return entry.done(Class::Active, "process list unavailable");
    };
    if under_live_cwd(&entry.path, cwds) {
        return entry.done(Class::Active, "live process cwd inside");
    }
    if entry.is_clone {
        // Clones are judged whole (every branch, stash, borrowed objects); that
        // lands in a follow-up, so until then none is ever SAFE.
        return entry.done(Class::Active, "clone: not classified yet");
    }
    match config_untrusted(&entry.path) {
        ConfigTrust::Unreadable => {
            return entry.done(Class::Active, "repository config unreadable");
        }
        ConfigTrust::Risky(name) => {
            return entry.done(
                Class::Active,
                format!("repository config {name} can run a program; not inspected further"),
            );
        }
        ConfigTrust::Clean => {}
    }
    let common = entry.common.clone().unwrap_or_default();
    let table = worktree_table(&common);
    let me = fs::canonicalize(&entry.path).unwrap_or_else(|_| entry.path.clone());
    if !entry.is_clone && table.get(&me).copied().unwrap_or(false) {
        return entry.done(Class::Active, "worktree locked");
    }
    classify_work(entry, prs);
}

fn age_days(entry: &Entry) -> Option<f64> {
    let t = newest_mtime(entry)?;
    Some(
        SystemTime::now()
            .duration_since(t)
            .unwrap_or_default()
            .as_secs_f64()
            / DAY,
    )
}

#[allow(clippy::too_many_lines)]
fn classify_work(entry: &mut Entry, prs: &dyn PrOracle) {
    let path = entry.path.clone();
    let Some((true, status)) = git(
        &path,
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
    ) else {
        return entry.done(Class::Active, "git status failed");
    };
    let (dirty, builds) = parse_status(&status);
    entry.untracked_build = builds;
    let unpushed = git(
        &path,
        &["rev-list", "--count", "HEAD", "--not", "--remotes"],
    )
    .filter(|(ok, _)| *ok)
    .and_then(|(_, o)| o.trim().parse::<u64>().ok());
    let Some(unpushed) = unpushed else {
        return entry.done(Class::Active, "cannot count unpushed commits");
    };
    let dref = default_ref(&path);
    let in_default = dref.is_some_and(|r| is_ancestor(&path, "HEAD", r) == Some(true));
    entry.dirty = Some(dirty.len());
    entry.unpushed = Some(unpushed);

    let checkable = entry.slug.is_some() && entry.branch.is_some();
    if checkable {
        let (slug, branch) = (
            entry.slug.clone().unwrap_or_default(),
            entry.branch.clone().unwrap_or_default(),
        );
        match prs.open_heads(&slug) {
            None => return entry.done(Class::Active, "PR list unreadable"),
            Some(heads) if heads.contains(&branch) => return entry.done(Class::Active, "open PR"),
            Some(_) => {}
        }
    }
    let mut state = PrState::NoPr;
    if checkable && (unpushed > 0 || !in_default) {
        state = prs.branch_state(
            entry.slug.as_deref().unwrap_or_default(),
            entry.branch.as_deref().unwrap_or_default(),
        );
        if state == PrState::Open {
            return entry.done(Class::Active, "open PR");
        }
    } else if !checkable {
        state = PrState::NoPr;
    }

    let orphan = |entry: &mut Entry, dirty: usize| {
        let mut what = Vec::new();
        if dirty > 0 {
            what.push(format!("{dirty} dirty path(s)"));
        }
        if unpushed > 0 {
            what.push(format!("{unpushed} unpushed commit(s)"));
        }
        let tail = if checkable {
            "no open PR"
        } else {
            "no PR to check"
        };
        entry.done(Class::Orphaned, format!("{}, {tail}", what.join(", ")));
    };
    if !dirty.is_empty() {
        return orphan(entry, dirty.len());
    }
    if in_default && unpushed == 0 {
        let r = dref
            .unwrap_or("origin/main")
            .trim_start_matches("refs/remotes/");
        return entry.done(Class::Safe, format!("HEAD in {r}"));
    }
    // Everything below needs a merged or closed PR to vouch for HEAD. It does so
    // only for the commits it holds: HEAD must equal or descend from nothing
    // beyond the PR head, and any doubt (no head, git failed) keeps the tree.
    let unvouched = |entry: &mut Entry, why: &str| {
        if unpushed > 0 {
            orphan(entry, 0);
        } else {
            entry.done(Class::Active, why.to_owned());
        }
    };
    match &state {
        PrState::Unknown => entry.done(Class::Active, "PR state unreadable"),
        PrState::Merged(None) | PrState::Closed(None) => {
            entry.done(Class::Active, "PR head unknown");
        }
        PrState::Merged(Some(pr_head)) | PrState::Closed(Some(pr_head)) => {
            let head = entry.head.clone().unwrap_or_default();
            let anc = if head == *pr_head {
                Some(true)
            } else {
                is_ancestor(&path, &head, pr_head)
            };
            match anc {
                None => entry.done(
                    Class::Active,
                    "ancestry of HEAD on the PR head could not be checked",
                ),
                Some(false) => unvouched(entry, "HEAD is not on the merged or closed PR"),
                Some(true) => entry.done(
                    Class::Safe,
                    if matches!(state, PrState::Merged(_)) {
                        "PR merged"
                    } else {
                        "PR closed"
                    },
                ),
            }
        }
        PrState::NoPr | PrState::Open => {
            unvouched(entry, "pushed, not in default branch, no merged PR");
        }
    }
}

#[cfg(test)]
mod tests;
