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
    /// The origin URL; `None` means it could not be read (a tree with no
    /// GitHub remote has a URL that `slug_of` does not recognise).
    pub remote_url: Option<String>,
    /// Commits on any local branch that no remote holds (clones only).
    pub branches_unpushed: Option<u64>,
    /// A stash exists (clones only).
    pub has_stash: Option<bool>,
    /// Another checkout borrows this one's objects or links to it.
    pub borrowed: Option<bool>,
    /// Checked-out branch, when on one.
    pub branch: Option<String>,
}

/// Idle days before a tree that is not provably landed can leave `Active`.
pub const MIN_AGE_DAYS: f64 = 2.0;
/// Idle days before a provably landed tree can be `Safe`.
pub const LANDED_IDLE_DAYS: f64 = 0.25;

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
/// a plain file called `build` is work, and a Finder `.DS_Store` is neither.
/// Any malformed row makes the whole status unreadable (`None`).
#[must_use]
pub fn parse_status(out: &str) -> Option<(Vec<String>, Vec<String>)> {
    let (mut dirty, mut builds) = (Vec::new(), Vec::new());
    let mut toks = out.split('\0').filter(|t| !t.is_empty());
    while let Some(t) = toks.next() {
        let b = t.as_bytes();
        if b.len() < 4 || b[2] != b' ' || !t.is_char_boundary(3) {
            return None;
        }
        let (code, path) = (&t[..2], &t[3..]);
        if code.starts_with(['R', 'C']) && toks.next().is_none() {
            return None;
        }
        if code == "??" {
            if path == ".DS_Store" {
                continue;
            }
            if let Some((top, _)) = path.split_once('/')
                && BUILD_NAMES.split(' ').any(|n| n == top)
            {
                if !builds.iter().any(|x| x == top) {
                    builds.push(top.to_owned());
                }
                continue;
            }
        }
        dirty.push(path.to_owned());
    }
    Some((dirty, builds))
}

/// Parse `git worktree list --porcelain` into `directory -> locked`. A record
/// counts only when it is complete: one `worktree` line, one `HEAD` line and
/// at most one `locked` line. A truncated, repeated or duplicated record makes
/// the whole listing unusable (`None`), so a failed listing can never register
/// a directory as unlocked.
#[must_use]
pub fn parse_worktree_list(out: &str) -> Option<BTreeMap<String, bool>> {
    let mut table = BTreeMap::new();
    for record in out.split("\n\n").filter(|r| !r.trim().is_empty()) {
        let (mut dir, mut heads, mut locks) = (None, 0, 0);
        for line in record.lines() {
            match line.split_once(' ').unwrap_or((line, "")) {
                ("worktree", p) if !p.is_empty() && dir.is_none() => dir = Some(p),
                ("worktree", _) => return None,
                ("HEAD", h) if !h.is_empty() => heads += 1,
                ("locked", _) => locks += 1,
                _ => {}
            }
        }
        if heads != 1 || locks > 1 || table.insert(dir?.to_owned(), locks == 1).is_some() {
            return None;
        }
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
    let (class, why) = judge(f, prs, on_pr_head);
    match f.age_days {
        Some(a) if class == Class::Orphaned && a < MIN_AGE_DAYS => (
            Class::Active,
            format!("changed less than {MIN_AGE_DAYS} days ago"),
        ),
        _ => (class, why),
    }
}

fn judge(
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
        Some(a) if !a.is_finite() || a < 0.0 => return keep("age unreadable"),
        Some(a) if a < LANDED_IDLE_DAYS => {
            return keep(&format!("changed less than {LANDED_IDLE_DAYS} days ago"));
        }
        Some(_) => {}
    }
    match f.live_cwd {
        None => return keep("process list unavailable"),
        Some(true) => return keep("live process cwd inside"),
        Some(false) => {}
    }
    if f.is_root != Some(true) {
        return keep("not the root of a checkout");
    }
    if f.is_clone {
        let whole = (f.branches_unpushed, f.has_stash, f.borrowed);
        if whole != (Some(0), Some(false), Some(false)) {
            return keep("clone has other branches, a stash, or borrowers (or unreadable)");
        }
    } else {
        match f.registered {
            None => return keep("worktree not in the repository's list"),
            Some(true) => return keep("worktree locked"),
            Some(false) => {}
        }
    }
    let (Some(status), Some(unpushed)) = (&f.status, f.unpushed) else {
        return keep("status or unpushed count unreadable");
    };
    let Some((dirty, _)) = parse_status(status) else {
        return keep("status unreadable");
    };
    let Some(url) = &f.remote_url else {
        return keep("remote unreadable");
    };
    let slug_owned = slug_of(url);
    let checkable = slug_owned.is_some() && f.branch.is_some();
    let (slug, branch) = (
        slug_owned.as_deref().unwrap_or_default(),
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
        if checkable && prs.branch_state(slug, branch) == PrState::Unknown {
            return keep("PR state unreadable");
        }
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
