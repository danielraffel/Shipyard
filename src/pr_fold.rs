//! Same-session sibling pull requests that could ship as one.
//!
//! Each pull request pays its own PR-head gate run and its own merge-group
//! run. When one agent session opens several pull requests within a few hours
//! over the same part of the tree, those runs are mostly redundant: over one
//! week of Generous-Corp/pulp, 85 of 177 session-stamped pull requests had an
//! open sibling from the same session, opened within six hours, touching a
//! shared directory family.
//!
//! The session comes from the `whence` provenance block that stamps a pull
//! request body (`<!-- whence {"prov": {"session": ...}} -->`), or from the
//! owner marker `shipyard pr` writes there. For the pull request about to be
//! opened it comes from the environment. Everything here is advisory: it names
//! one sibling, it never folds anything by itself. An approved, queued or held
//! pull request is never named, since folding it would throw that away.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How far back a sibling may have been opened.
pub const SIBLING_WINDOW: Duration = Duration::hours(6);

/// Paths every change touches because a gate forces it (version files, skill
/// files, the planning pointer). Sharing them says nothing about relatedness.
pub const DEFAULT_NOISE_PATHS: &[&str] =
    &[".claude-plugin", ".agents/skills", "skills", "planning"];

/// Config key overriding [`DEFAULT_NOISE_PATHS`].
pub const NOISE_CONFIG_KEY: &str = "pr.fold.noise_paths";

/// Environment variables naming the current agent session, in the order
/// `whence` consults them, with the thread id the owner marker carries.
pub const SESSION_ENV: &[&str] = &[
    "WHENCE_SESSION_ID",
    "CLAUDE_CODE_SESSION_ID",
    "CODEX_THREAD_ID",
    "CODEX_SESSION_ID",
    "CODEX_ROLLOUT_ID",
];

/// The current session id, from the first non-empty [`SESSION_ENV`] variable.
#[must_use]
pub fn current_session(lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    SESSION_ENV
        .iter()
        .filter_map(|name| lookup(name))
        .map(|value| value.trim().to_owned())
        .find(|value| !value.is_empty())
}

/// `prov.session` from a pull request body's `whence` block.
#[must_use]
pub fn whence_session(body: &str) -> Option<String> {
    let start = body.find("<!-- whence ")? + "<!-- whence ".len();
    let end = body[start..].find(" -->")? + start;
    let value: Value = serde_json::from_str(&body[start..end]).ok()?;
    value
        .pointer("/prov/session")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|session| !session.is_empty())
        .map(str::to_owned)
}

/// Directory families a change touches: the first two path components of each
/// file, skipping root files and `noise` prefixes.
#[must_use]
pub fn families<'a>(
    files: impl IntoIterator<Item = &'a str>,
    noise: &[String],
) -> BTreeSet<String> {
    files
        .into_iter()
        .filter(|file| file.contains('/'))
        .filter(|file| {
            !noise
                .iter()
                .any(|prefix| *file == prefix.as_str() || file.starts_with(&format!("{prefix}/")))
        })
        .map(|file| file.split('/').take(2).collect::<Vec<_>>().join("/"))
        .collect()
}

/// One open pull request, as read from `repos/{repo}/pulls?state=open`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenPr {
    /// Number.
    pub number: u64,
    /// Head branch.
    pub branch: String,
    /// When it was opened.
    pub created_at: DateTime<Utc>,
    /// Its `whence` session, when stamped.
    pub session: Option<String>,
}

/// Parse one page of `repos/{repo}/pulls` into [`OpenPr`]s.
#[must_use]
pub fn parse_open_prs(value: &Value) -> Vec<OpenPr> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|pr| {
            Some(OpenPr {
                number: pr.get("number")?.as_u64()?,
                branch: pr.pointer("/head/ref")?.as_str()?.to_owned(),
                created_at: DateTime::parse_from_rfc3339(pr.get("created_at")?.as_str()?)
                    .ok()?
                    .with_timezone(&Utc),
                session: pr
                    .get("body")
                    .and_then(Value::as_str)
                    .and_then(whence_session),
            })
        })
        .collect()
}

/// The session that opened a pull request: its `whence` stamp, else the owner
/// marker `shipyard pr` writes into the body.
fn opened_by(repo: &str, number: u64, body: &str) -> Option<String> {
    whence_session(body)
        .or_else(|| crate::owner_registry::parse_marker(repo, number, body)?.session)
}

/// Pull requests of one page of `repos/{repo}/pulls` that `session` opened
/// within [`SIBLING_WINDOW`] of `now`, newest first. The current branch, a
/// draft, an armed pull request and one with a hold label are left out. What
/// the list does not say is read by [`Sibling::read`].
#[must_use]
pub fn siblings(
    page: &Value,
    repo: &str,
    session: &str,
    current_branch: &str,
    now: DateTime<Utc>,
) -> Vec<OpenPr> {
    let mine = |pr: &Value| {
        let number = pr.get("number")?.as_u64()?;
        let owner = opened_by(repo, number, pr.get("body")?.as_str()?)?;
        let free = pr.get("draft") == Some(&Value::Bool(false))
            && pr.get("auto_merge") == Some(&Value::Null)
            && !pr.get("labels")?.as_array()?.iter().any(held);
        (free && owner == session).then_some(number)
    };
    let numbers: BTreeSet<u64> = page
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(mine)
        .collect();
    let mut found = parse_open_prs(page);
    found.retain(|pr| {
        numbers.contains(&pr.number)
            && pr.branch != current_branch
            && now - pr.created_at <= SIBLING_WINDOW
    });
    found.sort_by_key(|pr| std::cmp::Reverse((pr.created_at, pr.number)));
    found
}

/// A label that keeps a pull request out of any advice. One without a readable
/// name counts too.
fn held(label: &Value) -> bool {
    use crate::merge_steward::{OWNER_DECISION_LABEL, PARKED_LABEL_PREFIX, SUPERSEDED_LABEL};
    label
        .get("name")
        .and_then(Value::as_str)
        .is_none_or(|name| {
            let name = name.to_ascii_lowercase();
            [
                crate::structured_hold::HOLD_LABEL,
                crate::advance::HOLD_LABEL,
                OWNER_DECISION_LABEL,
                SUPERSEDED_LABEL,
            ]
            .contains(&name.as_str())
                || name.starts_with(PARKED_LABEL_PREFIX)
        })
}

/// Everything [`Sibling::read`] needs of one pull request, in one read.
pub const SIBLING_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){state isInMergeQueue reviewDecision comments(last:100){totalCount nodes{body}} files(first:100){totalCount nodes{path additions deletions}}}}}";

/// A pull request that this branch's commits could join.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sibling {
    /// Pull request number.
    pub number: u64,
    /// Head branch, the argument `--fold` takes.
    pub branch: String,
    /// Directory families it touches.
    pub families: BTreeSet<String>,
    /// Changed files.
    pub files: usize,
    /// Counted lines, by the repository's size policy.
    pub lines: usize,
}

impl Sibling {
    /// `None` when it was approved at any head, is queued or closed, or when a
    /// fact is missing or cut off: advice never rests on an unread fact.
    #[must_use]
    pub fn read(
        pr: &OpenPr,
        answer: &Value,
        noise: &[String],
        counted: &dyn Fn(&str) -> bool,
    ) -> Option<Self> {
        let row = answer.pointer("/data/repository/pullRequest")?;
        if row.get("state")?.as_str()? != "OPEN"
            || row.get("isInMergeQueue")?.as_bool()?
            || row.get("reviewDecision")?.as_str() == Some("APPROVED")
        {
            return None;
        }
        let whole = |key: &str| {
            let list = row.get(key)?;
            let nodes = list.get("nodes")?.as_array()?;
            (list.get("totalCount")?.as_u64()? == nodes.len() as u64).then_some(nodes)
        };
        for comment in whole("comments")? {
            if comment.get("body")?.as_str()?.contains("verdict: APPROVE") {
                return None;
            }
        }
        let files = whole("files")?;
        let mut names = Vec::new();
        let mut lines = 0;
        for file in files {
            let path = file.get("path")?.as_str()?;
            let changed = file.get("additions")?.as_u64()? + file.get("deletions")?.as_u64()?;
            names.push(path);
            if counted(path) {
                lines += usize::try_from(changed).ok()?;
            }
        }
        Some(Self {
            number: pr.number,
            branch: pr.branch.clone(),
            families: families(names, noise),
            files: files.len(),
            lines,
        })
    }
}

/// This branch, measured as it will be opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Here {
    /// Head branch.
    pub branch: String,
    /// Directory families it touches.
    pub families: BTreeSet<String>,
    /// Changed files.
    pub files: usize,
    /// Counted lines.
    pub lines: usize,
}

/// The sibling to join, when one shares a family and both fit into one pull
/// request: the one sharing most, then the newest.
#[must_use]
pub fn best<'a>(
    here: &Here,
    siblings: &'a [Sibling],
    line_limit: usize,
    file_limit: usize,
) -> Option<&'a Sibling> {
    let shared = |sibling: &Sibling| here.families.intersection(&sibling.families).count();
    siblings
        .iter()
        .filter(|sibling| {
            shared(sibling) > 0
                && here.lines + sibling.lines <= line_limit
                && here.files + sibling.files <= file_limit
        })
        .max_by_key(|sibling| (shared(sibling), sibling.number))
}

/// The one line of advice. `tally` is what [`Ledger::tally`] says before it.
#[must_use]
pub fn advice(here: &Here, sibling: &Sibling, line_limit: usize, tally: (usize, usize)) -> String {
    let shared: Vec<&str> = here
        .families
        .intersection(&sibling.families)
        .map(String::as_str)
        .collect();
    let followed = match tally {
        (0, _) => String::new(),
        (given, followed) => format!(" {followed} of {given} such advices were followed so far."),
    };
    format!(
        "▸ Could ship as one with #{number} ({branch}): same session, both change {}, {} counted lines together (limit {line_limit}). \
         That saves a review and a merge-queue run. To combine: `shipyard pr --fold {branch}`, make #{number} a draft and close it once this one merged. \
         Keep them apart if one is urgent, unfinished or may need reverting alone. Advice only.{followed}",
        shared.join(", "),
        here.lines + sibling.lines,
        number = sibling.number,
        branch = sibling.branch,
    )
}

/// The advice given in `state_dir`, one JSON line each, and what became of it.
/// Only `--fold` counts as following: a merge by hand is not seen.
pub struct Ledger(PathBuf);

#[derive(Debug, Deserialize, Serialize)]
struct Entry {
    at: DateTime<Utc>,
    repo: String,
    branch: String,
    fold: String,
    followed: bool,
}

impl Ledger {
    /// The ledger of this machine.
    #[must_use]
    pub fn at(state_dir: &Path) -> Self {
        Self(state_dir.join("fold-advice.jsonl"))
    }

    fn entries(&self, repo: &str) -> Vec<Entry> {
        std::fs::read_to_string(&self.0)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Entry>(line).ok())
            .filter(|entry| entry.repo == repo)
            .collect()
    }

    /// (given, followed) for `repo`.
    #[must_use]
    pub fn tally(&self, repo: &str) -> (usize, usize) {
        let entries = self.entries(repo);
        let followed = entries.iter().filter(|entry| entry.followed).count();
        (entries.len() - followed, followed)
    }

    /// Record that `branch` was told to take in `fold`; once per pair.
    ///
    /// # Errors
    /// When the ledger cannot be written.
    pub fn given(&self, repo: &str, branch: &str, fold: &str) -> std::io::Result<()> {
        if self.has(repo, branch, fold, false) {
            return Ok(());
        }
        self.append(repo, branch, fold, false)
    }

    /// Record that `branch` took in `fold`, if that was advised; once.
    ///
    /// # Errors
    /// When the ledger cannot be written.
    pub fn followed(&self, repo: &str, branch: &str, fold: &str) -> std::io::Result<()> {
        if !self.has(repo, branch, fold, false) || self.has(repo, branch, fold, true) {
            return Ok(());
        }
        self.append(repo, branch, fold, true)
    }

    fn has(&self, repo: &str, branch: &str, fold: &str, followed: bool) -> bool {
        self.entries(repo)
            .iter()
            .any(|entry| entry.branch == branch && entry.fold == fold && entry.followed == followed)
    }

    fn append(&self, repo: &str, branch: &str, fold: &str, followed: bool) -> std::io::Result<()> {
        let entry = Entry {
            at: Utc::now(),
            repo: repo.to_owned(),
            branch: branch.to_owned(),
            fold: fold.to_owned(),
            followed,
        };
        let line = format!("{}\n", serde_json::to_string(&entry)?);
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.0)?;
        file.write_all(line.as_bytes())
    }
}

#[cfg(test)]
mod tests;
