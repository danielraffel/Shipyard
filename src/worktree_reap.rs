//! Decide which agent worktrees have landed and can be retired.
//!
//! This module is the decision core only. It runs no subprocess and reads no
//! repository: a caller hands it the facts it gathered ([`Facts`]) and gets
//! back one [`Class`] with a reason. Gathering facts from foreign repositories
//! (git probes, process lists, GitHub) is deliberately kept out so that nothing
//! here can execute repository-controlled code.
//!
//! * `Safe`: clean, idle, no process inside, and its work is provably elsewhere
//!   (HEAD is in the remote default branch, or its PR is merged or closed and
//!   HEAD is on that PR). Only this class may ever be removed.
//! * `Orphaned`: unpushed commits or dirty paths with no open PR.
//! * `Active`: an open PR, a recent change, a live process, a lock, or any fact
//!   that is missing or could not be read. Kept.
//! * `NonGit`: a directory that is not a checkout.

use std::collections::{BTreeMap, HashSet};

/// Outcome for one directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Class {
    /// Landed and idle: safe to remove.
    Safe,
    /// Unpushed or dirty work with no open PR: never removed.
    Orphaned,
    /// In use, recent, or unreadable: kept.
    Active,
    /// Not a git checkout: listed only.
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

/// Source of pull-request facts.
pub trait PrOracle: Sync {
    /// Head branch names with an open PR, or `None` when the listing failed.
    fn open_heads(&self, slug: &str) -> Option<HashSet<String>>;
    /// State of the newest PRs whose head is `branch`.
    fn branch_state(&self, slug: &str, branch: &str) -> PrState;
}

/// Facts about one checkout. `None` always means "could not be established".
#[derive(Clone, Debug, Default)]
pub struct Facts {
    /// The directory is a git checkout at all.
    pub is_checkout: bool,
    /// It is a standalone clone rather than a linked worktree.
    pub is_clone: bool,
    /// The directory is exactly the checkout's top level.
    pub is_root: Option<bool>,
    /// `Some(locked)` when the owning repository's worktree list has a complete
    /// record for this directory.
    pub registered: Option<bool>,
    /// Days since the newest change, when every age input was readable.
    pub age_days: Option<f64>,
    /// A live process has its working directory inside; `None` if unknown.
    pub live_cwd: Option<bool>,
    /// Raw `status --porcelain=v1 -z` output, when it was read safely.
    pub status: Option<String>,
    /// Commits not on any remote, when counted.
    pub unpushed: Option<u64>,
    /// HEAD is in the remote default branch, when checked.
    pub in_default: Option<bool>,
    /// `owner/repo` of the origin, when recognised.
    pub slug: Option<String>,
    /// Checked-out branch, when on one.
    pub branch: Option<String>,
}

/// Idle days required before a tree can be anything but `Active`.
pub const MIN_AGE_DAYS: f64 = 2.0;

const BUILD_NAMES: &str = "_build .build target node_modules DerivedData .cache build cmake-build-debug cmake-build-release";

/// `owner/repo` from a GitHub remote URL (ssh, ssh:// or https).
#[must_use]
pub fn slug_of(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    let rest = [
        "git@github.com:",
        "ssh://git@github.com/",
        "https://github.com/",
    ]
    .iter()
    .find_map(|p| url.strip_prefix(p))?;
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

/// Split `status --porcelain=v1 -z` output into dirty paths and the names of
/// untracked build directories. Only an untracked directory entry (trailing
/// slash) whose name is exactly a known build name counts as generated output;
/// a plain file called `build` is work.
#[must_use]
pub fn parse_status(out: &str) -> (Vec<String>, Vec<String>) {
    let (mut dirty, mut builds) = (Vec::new(), Vec::new());
    let mut toks = out.split('\0').filter(|t| !t.is_empty());
    while let Some(t) = toks.next() {
        if t.len() < 4 {
            continue;
        }
        let (code, path) = (&t[..2], &t[3..]);
        if code.starts_with(['R', 'C']) {
            toks.next();
        }
        if code == "??"
            && let Some((top, _)) = path.split_once('/')
            && BUILD_NAMES.split(' ').any(|n| n == top)
        {
            if !builds.iter().any(|b| b == top) {
                builds.push(top.to_owned());
            }
            continue;
        }
        dirty.push(path.to_owned());
    }
    (dirty, builds)
}

/// Parse `git worktree list --porcelain` into `directory -> locked`. A record
/// is accepted only when it is complete (a `worktree` line and a `HEAD` line);
/// any malformed or truncated listing yields `None`, so a failed listing can
/// never register a directory as unlocked.
#[must_use]
pub fn parse_worktree_list(out: &str) -> Option<BTreeMap<String, bool>> {
    let mut table = BTreeMap::new();
    for record in out.split("\n\n").filter(|r| !r.trim().is_empty()) {
        let (mut dir, mut head, mut locked) = (None, false, false);
        for line in record.lines() {
            match line.split_once(' ').unwrap_or((line, "")) {
                ("worktree", p) if !p.is_empty() => dir = Some(p),
                ("HEAD", h) if !h.is_empty() => head = true,
                ("locked", _) => locked = true,
                _ => {}
            }
        }
        table.insert(dir.filter(|_| head)?.to_owned(), locked);
    }
    (!table.is_empty()).then_some(table)
}

/// Classify one directory from its facts. `on_pr_head` answers whether HEAD is
/// an ancestor of (or equal to) the given PR head: `None` when it could not be
/// checked. Every missing fact keeps the tree `Active`.
#[must_use]
pub fn decide(
    f: &Facts,
    prs: &dyn PrOracle,
    on_pr_head: &dyn Fn(&str) -> Option<bool>,
) -> (Class, String) {
    let keep = |why: &str| (Class::Active, why.to_owned());
    if !f.is_checkout {
        return (Class::NonGit, "not a git checkout".into());
    }
    match f.age_days {
        None => return keep("age unreadable"),
        Some(a) if a < MIN_AGE_DAYS => {
            return keep(&format!("changed less than {MIN_AGE_DAYS} days ago"));
        }
        Some(_) => {}
    }
    match f.live_cwd {
        None => return keep("process list unavailable"),
        Some(true) => return keep("live process cwd inside"),
        Some(false) => {}
    }
    if f.is_clone {
        return keep("clone: not classified yet");
    }
    if f.is_root != Some(true) {
        return keep("not the root of a checkout");
    }
    match f.registered {
        None => return keep("worktree not in the repository's list"),
        Some(true) => return keep("worktree locked"),
        Some(false) => {}
    }
    let (Some(status), Some(unpushed)) = (&f.status, f.unpushed) else {
        return keep("status or unpushed count unreadable");
    };
    let (dirty, _) = parse_status(status);
    let checkable = f.slug.is_some() && f.branch.is_some();
    let (slug, branch) = (
        f.slug.as_deref().unwrap_or_default(),
        f.branch.as_deref().unwrap_or_default(),
    );
    if checkable {
        match prs.open_heads(slug) {
            None => return keep("PR list unreadable"),
            Some(h) if h.contains(branch) => return keep("open PR"),
            Some(_) => {}
        }
    }
    let orphan = |dirty: usize| {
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
        (Class::Orphaned, format!("{}, {tail}", what.join(", ")))
    };
    if !dirty.is_empty() {
        return orphan(dirty.len());
    }
    if f.in_default.is_none() {
        return keep("default-branch ancestry unreadable");
    }
    if f.in_default == Some(true) && unpushed == 0 {
        return (Class::Safe, "HEAD in the default branch".into());
    }
    let state = if checkable {
        prs.branch_state(slug, branch)
    } else {
        PrState::NoPr
    };
    let unvouched = |why: &str| if unpushed > 0 { orphan(0) } else { keep(why) };
    match state {
        PrState::Unknown => keep("PR state unreadable"),
        PrState::Open => keep("open PR"),
        PrState::Merged(None) | PrState::Closed(None) => keep("PR head unknown"),
        PrState::Merged(Some(h)) | PrState::Closed(Some(h)) => match on_pr_head(&h) {
            None => keep("ancestry of HEAD on the PR head could not be checked"),
            Some(false) => unvouched("HEAD is not on the merged or closed PR"),
            Some(true) => (Class::Safe, "PR merged or closed, HEAD on its head".into()),
        },
        PrState::NoPr => unvouched("pushed, not in default branch, no merged PR"),
    }
}

#[cfg(test)]
mod tests;
