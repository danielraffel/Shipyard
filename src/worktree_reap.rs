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
//! Enumeration is one `read_dir` per root plus one per container directory. It
//! never walks a root, so a root holding thousands of trees costs a few git
//! calls per tree. A fact that cannot be read keeps the tree.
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

/// Marker file that keeps a checkout out of every pass.
pub const KEEP_MARKER: &str = ".reaper-keep";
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

impl Class {
    /// Upper-case label used in reports.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Class::Safe => "SAFE",
            Class::Orphaned => "ORPHANED-WORK",
            Class::Active => "ACTIVE",
            Class::NonGit => "NON-GIT",
        }
    }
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
    /// Entry names never touched (also matched as a path suffix).
    pub keep: Vec<String>,
    /// Trees changed more recently than this many days stay `Active`.
    pub min_age_days: f64,
    /// Live process working directories; `None` keeps every tree.
    pub cwds: Option<HashSet<PathBuf>>,
    /// Real paths of clones another clone lists in `objects/info/alternates`.
    pub borrowed: HashSet<PathBuf>,
    /// Inside a container directory a checkout needs this file next to it, or it
    /// stays `Active` (for example `exit` for finished agent lanes).
    pub require_marker: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            keep: Vec::new(),
            min_age_days: 2.0,
            cwds: None,
            borrowed: HashSet::new(),
            require_marker: None,
        }
    }
}

/// One directory under a root.
#[derive(Clone, Debug, Serialize)]
pub struct Entry {
    /// Directory that would be removed.
    pub path: PathBuf,
    /// Display name relative to its root.
    pub name: String,
    /// Storage kind.
    pub kind: Kind,
    /// Container directory (holds the completion marker) for nested checkouts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<PathBuf>,
    /// Assigned class.
    pub class: Class,
    /// Why.
    pub reason: String,
    /// Checked-out branch, if any.
    pub branch: Option<String>,
    /// HEAD commit.
    pub head: Option<String>,
    /// `owner/repo` of `origin`.
    pub slug: Option<String>,
    /// Days since the newest top-level change.
    pub age_days: Option<f64>,
    /// Commits on no remote ref.
    pub unpushed: Option<u64>,
    /// Dirty path count.
    pub dirty: Option<usize>,
    /// Last commit summary.
    pub last_commit: Option<String>,
    /// Size in KiB, when measured.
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
        Self::new(path, name, Kind::Worktree, None)
    }

    fn new(path: PathBuf, name: String, kind: Kind, container: Option<PathBuf>) -> Self {
        Self {
            path,
            name,
            kind,
            container,
            class: Class::Active,
            reason: String::new(),
            branch: None,
            head: None,
            slug: None,
            age_days: None,
            unpushed: None,
            dirty: None,
            last_commit: None,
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

fn git(path: &Path, args: &[&str]) -> Option<(bool, String)> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(path).args(args);
    run(cmd)
}

fn git_ok(path: &Path, args: &[&str]) -> bool {
    git(path, args).is_some_and(|(ok, _)| ok)
}

fn has_git(path: &Path) -> bool {
    fs::symlink_metadata(path.join(".git")).is_ok()
}

fn is_plain_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn sorted_children(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| rd.filter_map(Result::ok).map(|e| e.path()).collect())
        .unwrap_or_default();
    out.sort();
    out
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

// --------------------------------------------------------------------------- enumeration
/// List the checkouts and plain directories directly under `root`, one level of
/// nesting into non-git directories and a `repo` checkout one level below that.
#[must_use]
pub fn enumerate(root: &Path) -> Vec<Entry> {
    let mut entries = Vec::new();
    for p in sorted_children(root) {
        let name = file_name(&p);
        let meta = fs::symlink_metadata(&p);
        if meta.as_ref().is_ok_and(|m| m.file_type().is_symlink()) {
            let mut e = Entry::new(p, name, Kind::NonGit, None);
            e.reason = "symlink (never followed)".into();
            entries.push(e);
            continue;
        }
        if !meta.is_ok_and(|m| m.is_dir()) {
            continue;
        }
        if has_git(&p) {
            entries.push(Entry::new(p, name, Kind::Worktree, None));
            continue;
        }
        let mut nested = Vec::new();
        for sub in sorted_children(&p) {
            if !is_plain_dir(&sub) {
                continue;
            }
            let sub_name = format!("{name}/{}", file_name(&sub));
            if has_git(&sub) {
                nested.push(Entry::new(sub, sub_name, Kind::Worktree, Some(p.clone())));
                continue;
            }
            let repo = sub.join("repo");
            if is_plain_dir(&repo) && has_git(&repo) {
                nested.push(Entry::new(
                    repo,
                    sub_name,
                    Kind::Worktree,
                    Some(sub.clone()),
                ));
            }
        }
        if nested.is_empty() {
            entries.push(Entry::new(p, name, Kind::NonGit, None));
        } else {
            entries.extend(nested);
        }
    }
    entries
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
    if let Some(c) = &entry.container {
        scan(c, &mut see);
    }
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
    let mut cmd = Command::new("git");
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

/// Clones that another entry borrows objects from (`objects/info/alternates`).
#[must_use]
pub fn borrowed_clones(entries: &[Entry]) -> HashSet<PathBuf> {
    let mut set = HashSet::new();
    for e in entries.iter().filter(|e| e.kind != Kind::NonGit) {
        let alt = e.path.join(".git/objects/info/alternates");
        if let Ok(text) = fs::read_to_string(alt) {
            for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
                if let Ok(real) = fs::canonicalize(line)
                    && let Some(clone) = real.parent().and_then(Path::parent)
                {
                    set.insert(clone.to_path_buf());
                }
            }
        }
    }
    set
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
    if let (Some(marker), Some(container)) = (&opts.require_marker, &entry.container)
        && !container.join(marker).exists()
    {
        return entry.done(Class::Active, format!("container has no {marker} file"));
    }
    if opts
        .keep
        .iter()
        .any(|k| entry.name == *k || entry.name.ends_with(&format!("/{k}")))
    {
        return entry.done(Class::Active, "named live worktree");
    }
    if entry.path.join(KEEP_MARKER).exists() {
        return entry.done(Class::Active, ".reaper-keep marker");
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
    let common = entry.common.clone().unwrap_or_default();
    let table = worktree_table(&common);
    let me = fs::canonicalize(&entry.path).unwrap_or_else(|_| entry.path.clone());
    if !entry.is_clone && table.get(&me).copied().unwrap_or(false) {
        return entry.done(Class::Active, "worktree locked");
    }
    if entry.is_clone {
        let others = table.keys().filter(|p| **p != me).count();
        if others > 0 {
            return entry.done(
                Class::Active,
                format!("primary of {others} linked worktree(s)"),
            );
        }
        if opts.borrowed.contains(&me) {
            return entry.done(Class::Active, "objects borrowed by another clone");
        }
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
    let (mut dirty, builds) = parse_status(&status);
    entry.untracked_build = builds;
    if entry.is_clone
        && git(&path, &["stash", "list"]).is_some_and(|(ok, o)| ok && !o.trim().is_empty())
    {
        dirty.push("(stash entries)".into());
    }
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
    let in_default =
        dref.is_some_and(|r| git_ok(&path, &["merge-base", "--is-ancestor", "HEAD", r]));
    entry.dirty = Some(dirty.len());
    entry.unpushed = Some(unpushed);
    entry.last_commit = git(&path, &["log", "-1", "--format=%h %cs %s"])
        .filter(|(ok, _)| *ok)
        .map(|(_, o)| o.trim().to_owned());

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
    // A merged or closed PR vouches only for the commits it holds. Work pushed
    // after the PR ended (so `unpushed` is zero) is not covered by it.
    let pr_head = match &state {
        PrState::Merged(Some(s)) | PrState::Closed(Some(s)) => Some(s.clone()),
        _ => None,
    };
    let head = entry.head.clone().unwrap_or_default();
    let covered = pr_head
        .as_deref()
        .is_some_and(|s| head == s || git_ok(&path, &["merge-base", "--is-ancestor", &head, s]));
    if unpushed > 0 && !covered {
        if checkable && state == PrState::Unknown {
            return entry.done(Class::Active, "PR state unreadable");
        }
        return orphan(entry, 0);
    }
    if in_default {
        let r = dref
            .unwrap_or("origin/main")
            .trim_start_matches("refs/remotes/");
        return entry.done(Class::Safe, format!("HEAD in {r}"));
    }
    match state {
        PrState::Merged(_) | PrState::Closed(_) if !covered => entry.done(
            Class::Active,
            "PR head unknown or HEAD is not on the merged or closed PR",
        ),
        PrState::Merged(_) => entry.done(Class::Safe, "PR merged"),
        PrState::Closed(_) => entry.done(Class::Safe, "PR closed"),
        PrState::Unknown => entry.done(Class::Active, "PR state unreadable"),
        _ => entry.done(Class::Active, "pushed, not in default branch, no merged PR"),
    }
}

#[cfg(test)]
mod tests;
