//! Structured holds: a `shipyard:hold` label that names the condition that
//! lifts it.
//!
//! A hold placed by hand stays until someone remembers to lift it, and a
//! forgotten hold stalls a pull request with nothing on the row to say why.
//! A structured hold is the same label plus one marker line, in a comment
//! posted alongside it:
//!
//! ```text
//! shipyard-hold: until=merged:Generous-Corp/pulp#123 reason="needs the base fix first" placer=pulp-lead
//! ```
//!
//! The steward reads the marker on every pass and, once its condition is
//! true, lifts the hold (or closes the pull request, for `superseded-by`).
//! See `docs/structured-holds.md` for the grammar, the conditions and how
//! the steward acts on them.
//!
//! This module is the one parser of the grammar and the one judge of a
//! condition. It reads nothing: callers pass the comments, the label event
//! and the target state they read.

use std::fmt;

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

use crate::advance::Target;

/// The hold label a marker describes.
pub const HOLD_LABEL: &str = "shipyard:hold";
/// The opening of a marker line.
pub const MARKER_PREFIX: &str = "shipyard-hold:";
/// The hidden opening of every audit comment the steward posts for an act.
pub const AUDIT_PREFIX: &str = "<!-- shipyard:structured-hold ";
/// How long before the label was last added a marker may be posted and
/// still describe that hold. A marker posted after the label always does.
pub const MARKER_WINDOW: Duration = crate::advance::HOLD_COMMENT_WINDOW;
/// The longest `reason` accepted.
pub const MAX_REASON_CHARS: usize = 300;

/// `[auto_merge]` key selecting [`Mode`].
pub const MODE_KEY: &str = "structured_holds";

/// What the steward does with a structured hold whose condition is met
/// (`[auto_merge] structured_holds`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Read nothing, report nothing. What a library caller or a test that
    /// does not ask for it gets ([`Default`]).
    #[default]
    Off,
    /// Read each held pull request's markers and report `would_lift` or
    /// `would_close`; write nothing. The steward's default.
    Shadow,
    /// As shadow, and lift the hold or close the pull request.
    Enforce,
}

impl Mode {
    /// Parse `off`, `shadow` or `enforce`; anything else is `None`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "off" => Some(Self::Off),
            "shadow" => Some(Self::Shadow),
            "enforce" => Some(Self::Enforce),
            _ => None,
        }
    }

    /// The config value.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shadow => "shadow",
            Self::Enforce => "enforce",
        }
    }
}

/// The other pull requests or issues `reason` names. Only the marker's
/// condition is read, so a second one in the text is a condition nobody
/// checks, or a sign that the condition is the wrong one. Read are
/// `[owner/][repo]#N`, a github.com link, and the numbers after "pull
/// request", "PR" or "issue". A number alone may be a run, a port or a year.
#[must_use]
pub fn other_targets(reason: &str, held: &Target, condition: &Condition) -> Vec<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r"github\.com/([\w.-]+/[\w.-]+)/(?:pull|issues)/(\d+)|([\w.-]+(?:/[\w.-]+)?)?#(\d+)\b|\b(?i:pull requests?|prs?|issues?)\s+(\d+\b(?:(?:,\s*|\s+)(?:(?:and|or)\s+)?\d+\b)*)",
        )
        .expect("static regex")
    });
    let known = |repo: Option<&str>, number: u64| {
        let target = match condition {
            Condition::Merged(target)
            | Condition::SupersededBy(target)
            | Condition::Closed(target) => Some(target),
            Condition::HeadChanged(_) | Condition::Released(_) => None,
        };
        [Some(held), target].into_iter().flatten().any(|target| {
            target.pr == number
                && repo.is_none_or(|repo| {
                    let (_, name) = target.repo.split_once('/').unwrap_or(("", &target.repo));
                    repo.eq_ignore_ascii_case(&target.repo) || repo.eq_ignore_ascii_case(name)
                })
        })
    };
    let mut others = Vec::new();
    for found in re.captures_iter(reason) {
        let repo = found.get(1).or(found.get(3)).map(|text| text.as_str());
        let numbers = found.get(2).or(found.get(4)).or(found.get(5));
        let numbers = numbers.expect("a number").as_str();
        for digits in numbers.split(|c: char| !c.is_ascii_digit()) {
            let Ok(number) = digits.parse::<u64>() else {
                continue;
            };
            let name = format!("{}#{number}", repo.unwrap_or_default());
            if !known(repo, number) && !others.contains(&name) {
                others.push(name);
            }
        }
    }
    others
}

/// What the placer of a hold should know: whether anything lifts it, and
/// what the lift means. `mode` is the repository's own setting, or why it
/// could not be read.
#[must_use]
pub fn placing_notes(mode: &Result<Mode, String>, condition: &Condition) -> Vec<String> {
    let mut notes = vec![match (mode, condition) {
        (_, Condition::SupersededBy(_)) => {
            "nothing closes it by itself: close it by hand once the condition is met".to_owned()
        }
        (Ok(Mode::Enforce), _) => format!(
            "the merge steward removes `{HOLD_LABEL}` once the condition is met, unless its host \
             has reduced its autonomy; the pull request can then merge"
        ),
        (Ok(mode), _) => format!(
            "NOTHING LIFTS IT BY ITSELF: its base branch has {MODE_KEY} = \"{}\". Remove \
             `{HOLD_LABEL}` by hand once the condition is met; the pull request can then merge",
            mode.label()
        ),
        (Err(error), _) => format!(
            "could not read whether the merge steward lifts holds here ({error}): check it, or \
             remove `{HOLD_LABEL}` by hand once the condition is met"
        ),
    }];
    match condition {
        Condition::Merged(_) => notes.push(
            "if that pull request replaces this one, use `superseded-by:` instead".to_owned(),
        ),
        Condition::Closed(_) => {
            notes.push("only an issue that the fleet App closes counts, not a person's close and not a pull request".to_owned());
        }
        Condition::Released(release) => notes.push(format!(
            "only the published release for exactly the tag `{}` counts, not the tag alone and not a draft: check its spelling",
            release.tag
        )),
        _ => {}
    }
    notes
}

/// What lifts a hold.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Condition {
    /// Lift once that pull request merged.
    Merged(Target),
    /// Once that pull request merged, close this one as superseded.
    SupersededBy(Target),
    /// Lift once that issue is closed: for work that has no pull request yet.
    Closed(Target),
    /// Lift once the head is no longer this commit (a prefix of at least 7
    /// hex digits, or the full SHA).
    HeadChanged(String),
    /// Lift once the release for that tag is published.
    Released(Release),
}

/// A release, by its repository and exact tag.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Release {
    /// Exact `owner/repo`.
    pub repo: String,
    /// The release's tag.
    pub tag: String,
}

impl Release {
    /// Parse `owner/repo@tag`.
    ///
    /// # Errors
    ///
    /// When the text is not that shape, or the tag has a character that a
    /// marker line cannot carry.
    pub fn parse(text: &str) -> Result<Self, String> {
        let (repo, tag) = text
            .split_once('@')
            .ok_or_else(|| format!("{text:?} is not OWNER/REPO@TAG"))?;
        crate::gh::validate_repo_slug(repo)
            .map_err(|_| format!("{repo:?} is not an exact OWNER/REPO"))?;
        let ok = !tag.is_empty()
            && tag.len() <= 100
            && !tag.starts_with('-')
            && tag
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-/+".contains(&byte));
        if !ok {
            return Err(format!(
                "tag {tag:?} must be 1 to 100 letters, digits or `._-/+`"
            ));
        }
        Ok(Self {
            repo: repo.to_owned(),
            tag: tag.to_owned(),
        })
    }

    /// `owner/repo@tag`.
    #[must_use]
    pub fn label(&self) -> String {
        format!("{}@{}", self.repo, self.tag)
    }
}

impl Condition {
    /// Parse `merged:<owner/repo>#<n>`, `superseded-by:<owner/repo>#<n>`,
    /// `closed:<owner/repo>#<n>`, `released:<owner/repo>@<tag>` or
    /// `head-changed:<sha>`.
    ///
    /// # Errors
    ///
    /// When the text is none of these.
    pub fn parse(text: &str) -> Result<Self, String> {
        let (kind, value) = text
            .split_once(':')
            .ok_or_else(|| format!("condition {text:?} has no `kind:`"))?;
        match kind {
            "merged" => Target::parse(value).map(Self::Merged),
            "superseded-by" => Target::parse(value).map(Self::SupersededBy),
            "closed" => Target::parse(value).map(Self::Closed),
            "released" => Release::parse(value).map(Self::Released),
            "head-changed" => {
                let sha = value.to_ascii_lowercase();
                if (7..=40).contains(&sha.len()) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
                {
                    Ok(Self::HeadChanged(sha))
                } else {
                    Err(format!(
                        "head-changed needs a commit SHA (7 to 40 hex digits), not {value:?}"
                    ))
                }
            }
            other => Err(format!(
                "unknown condition {other:?} (merged, superseded-by, closed, released, head-changed)"
            )),
        }
    }

    /// The pull request or issue the condition waits on, if it waits on one.
    #[must_use]
    pub const fn target(&self) -> Option<&Target> {
        match self {
            Self::Merged(target) | Self::SupersededBy(target) | Self::Closed(target) => {
                Some(target)
            }
            Self::HeadChanged(_) | Self::Released(_) => None,
        }
    }
}

impl fmt::Display for Condition {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Merged(target) => write!(formatter, "merged:{}", target.label()),
            Self::SupersededBy(target) => write!(formatter, "superseded-by:{}", target.label()),
            Self::Closed(target) => write!(formatter, "closed:{}", target.label()),
            Self::HeadChanged(sha) => write!(formatter, "head-changed:{sha}"),
            Self::Released(release) => write!(formatter, "released:{}", release.label()),
        }
    }
}

/// One parsed marker line.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Marker {
    /// What lifts the hold.
    pub condition: Condition,
    /// Why the hold was placed.
    pub reason: String,
    /// Who placed it.
    pub placer: String,
    /// The placer confirmed that the condition alone ends the hold although
    /// the reason names another pull request or issue.
    pub only: bool,
}

impl Marker {
    /// The marker line, as `shipyard hold` posts it.
    #[must_use]
    pub fn render(&self) -> String {
        format!(
            "{MARKER_PREFIX} until={} reason=\"{}\" placer={}{}",
            self.condition,
            self.reason,
            self.placer,
            if self.only { " only=yes" } else { "" }
        )
    }
}

/// Why a `reason` cannot go in a marker, if it cannot.
///
/// # Errors
///
/// An empty reason, one with a `"` or a line break, or one over
/// [`MAX_REASON_CHARS`].
pub fn validate_reason(reason: &str) -> Result<(), String> {
    if reason.trim().is_empty() {
        return Err("the reason is empty".to_owned());
    }
    if reason.contains('"') || reason.contains('\n') || reason.contains('\r') {
        return Err("the reason may not contain `\"` or a line break".to_owned());
    }
    if reason.chars().count() > MAX_REASON_CHARS {
        return Err(format!(
            "the reason is longer than {MAX_REASON_CHARS} characters"
        ));
    }
    Ok(())
}

/// Why a `placer` cannot go in a marker, if it cannot: letters, digits and
/// `._-/@`, 1 to 100 characters.
///
/// # Errors
///
/// Any other character, or an empty or overlong id.
pub fn validate_placer(placer: &str) -> Result<(), String> {
    let ok = !placer.is_empty()
        && placer.len() <= 100
        && placer
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-/@".contains(&byte));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "placer {placer:?} must be 1 to 100 letters, digits or `._-/@`"
        ))
    }
}

/// Parse one line. `None` when it is not a marker line at all; `Some(Err)`
/// for a marker line that does not parse.
#[must_use]
pub fn parse_line(line: &str) -> Option<Result<Marker, String>> {
    let rest = line.trim().strip_prefix(MARKER_PREFIX)?;
    Some(parse_fields(rest))
}

fn parse_fields(text: &str) -> Result<Marker, String> {
    let mut until = None;
    let mut reason = None;
    let mut placer = None;
    let mut only = None;
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let (key, after) = rest
            .split_once('=')
            .ok_or_else(|| format!("expected key=value at {rest:?}"))?;
        if key.is_empty() || key.contains(char::is_whitespace) {
            return Err(format!("expected key=value at {rest:?}"));
        }
        let (value, after) = if let Some(quoted) = after.strip_prefix('"') {
            let end = quoted
                .find('"')
                .ok_or_else(|| format!("unterminated quote in {key}"))?;
            (&quoted[..end], &quoted[end + 1..])
        } else {
            let end = after.find(char::is_whitespace).unwrap_or(after.len());
            (&after[..end], &after[end..])
        };
        if !after.is_empty() && !after.starts_with(char::is_whitespace) {
            return Err(format!("expected a space after {key}"));
        }
        let slot = match key {
            "until" => &mut until,
            "reason" => &mut reason,
            "placer" => &mut placer,
            "only" => &mut only,
            other => return Err(format!("unknown field {other:?}")),
        };
        if slot.replace(value.to_owned()).is_some() {
            return Err(format!("{key} is given twice"));
        }
        rest = after.trim_start();
    }
    let until = until.ok_or("until= is missing")?;
    let reason = reason.ok_or("reason= is missing")?;
    let placer = placer.ok_or("placer= is missing")?;
    validate_reason(&reason)?;
    validate_placer(&placer)?;
    if only.as_deref().is_some_and(|only| only != "yes") {
        return Err("only= takes nothing but `yes`".to_owned());
    }
    Ok(Marker {
        condition: Condition::parse(&until)?,
        reason,
        placer,
        only: only.is_some(),
    })
}

/// One pull-request comment as the selection reads it.
#[derive(Clone, Debug, Default)]
pub struct Comment {
    /// GitHub's comment id.
    pub id: u64,
    /// When it was posted.
    pub at: DateTime<Utc>,
    /// Its text.
    pub body: String,
    /// Posted by a repository owner, member or collaborator, or the fleet's
    /// own App.
    pub trusted: bool,
    /// Posted by the fleet's own App: only its audit tags count.
    pub fleet_app: bool,
    /// Hidden (minimized) on GitHub: its markers do not count.
    pub minimized: bool,
}

/// What kind of hold the label is.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Kind {
    /// No valid marker describes it: it stays until someone lifts it.
    Manual,
    /// The newest marker describes it, and it is valid.
    Structured {
        /// The marker.
        marker: Marker,
        /// The comment that carries it.
        comment_id: u64,
    },
}

/// The marker that describes a hold, and what else was seen.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Selection {
    /// Manual or structured.
    pub kind: Kind,
    /// Marker lines that did not parse: `comment <id>: <why>`.
    pub malformed: Vec<String>,
    /// Marker lines that do not count: an untrusted author, a minimized
    /// comment, posted before the label was last added or after it was last
    /// removed, or already acted on.
    pub ignored: Vec<String>,
}

/// The label events that bound which markers describe the current hold.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LabelEvents {
    /// When the hold label was last added.
    pub added: DateTime<Utc>,
    /// When it was last removed, if it ever was.
    pub removed: Option<DateTime<Utc>>,
}

/// The lines of `body` outside fenced code blocks (```` ``` ```` or `~~~`):
/// a marker quoted in a code block is an example, not a hold.
pub fn unfenced_lines(body: &str) -> impl Iterator<Item = &str> {
    let mut fence: Option<&'static str> = None;
    body.lines().filter(move |line| {
        let trimmed = line.trim_start();
        let opener = if trimmed.starts_with("```") {
            Some("```")
        } else if trimmed.starts_with("~~~") {
            Some("~~~")
        } else {
            None
        };
        match (fence, opener) {
            (None, Some(open)) => {
                fence = Some(open);
                false
            }
            (Some(open), Some(close)) if open == close => {
                fence = None;
                false
            }
            (Some(_), _) => false,
            (None, None) => true,
        }
    })
}

/// Pick the marker that describes the hold the label was last added for.
///
/// A marker line counts only when it is outside a code block, in a comment
/// that is not minimized, by a trusted author, posted no earlier than
/// [`MARKER_WINDOW`] before the label was last added and not before it was
/// last removed, and not already acted on before the label was last added.
/// The newest counting line decides: a valid one makes the hold structured,
/// a malformed one makes it manual (an author who corrected a marker badly
/// must not get the older one back). Ordered by time, then comment id, then
/// line order.
#[must_use]
pub fn select(comments: &[Comment], events: LabelEvents) -> Selection {
    let mut ordered: Vec<&Comment> = comments.iter().collect();
    ordered.sort_by(|left, right| left.at.cmp(&right.at).then(left.id.cmp(&right.id)));
    let mut kind = Kind::Manual;
    let mut malformed = Vec::new();
    let mut ignored = Vec::new();
    for comment in ordered {
        for parsed in unfenced_lines(&comment.body).filter_map(parse_line) {
            let skip = if comment.minimized {
                Some("minimized")
            } else if !comment.trusted {
                Some("untrusted author")
            } else if comment.at < events.added - MARKER_WINDOW {
                Some("posted before the label was last added")
            } else if events.removed.is_some_and(|removed| comment.at < removed) {
                Some("posted before the label was last removed")
            } else if spent(comments, comment.id, events.added) {
                Some("already acted on before the label was last added")
            } else {
                None
            };
            if let Some(why) = skip {
                ignored.push(format!("comment {}: {why}", comment.id));
                continue;
            }
            match parsed {
                Ok(marker) => {
                    kind = Kind::Structured {
                        marker,
                        comment_id: comment.id,
                    };
                }
                Err(why) => {
                    malformed.push(format!("comment {}: {why}", comment.id));
                    kind = Kind::Manual;
                }
            }
        }
    }
    Selection {
        kind,
        malformed,
        ignored,
    }
}

/// Whether the steward already lifted the hold for the marker in comment
/// `marker` before the label was last added: its audit comment, from the
/// fleet App, predates that label event, so the marker belongs to an
/// earlier hold. An audit comment posted after the label event (a lift
/// whose label removal failed) does not spend it, so the next pass can
/// finish the act.
fn spent(comments: &[Comment], marker: u64, labeled_at: DateTime<Utc>) -> bool {
    let tag = audit_tag(LIFT, marker);
    comments
        .iter()
        .any(|comment| comment.fleet_app && comment.at < labeled_at && comment.body.contains(&tag))
}

/// The state of a target pull request, issue or release, as one read found it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetState {
    /// Open.
    Open,
    /// Merged into its repository's default branch.
    Merged,
    /// Merged into another branch (a stack parent): not landed yet.
    MergedElsewhere,
    /// Closed without merging.
    Closed,
    /// An issue that is open.
    IssueOpen,
    /// An issue that is closed.
    IssueClosed,
    /// The tag has no release (whether or not the tag exists).
    NoRelease,
    /// The release is a draft.
    ReleaseDraft,
    /// The release is published.
    ReleasePublished,
}

impl TargetState {
    /// The state's name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Merged => "merged",
            Self::MergedElsewhere => "merged into a branch that is not the default",
            Self::Closed => "closed",
            Self::IssueOpen => "an open issue",
            Self::IssueClosed => "a closed issue",
            Self::NoRelease => "without a release",
            Self::ReleaseDraft => "a draft release",
            Self::ReleasePublished => "a published release",
        }
    }
}

/// What a condition says now.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Verdict {
    /// Not met: the hold stays. The text says why.
    Holding(String),
    /// Met: lift the hold. The text is the evidence.
    Lift(String),
    /// Met: this pull request is superseded. Reported only: closing waits
    /// on the superseded-close policy (`docs/superseded-close.md`).
    Superseded(String),
    /// The facts could not be read: the hold stays. The text says what.
    Unread(String),
}

/// Judge `condition` against the live head and, when it names one, the
/// target's state. Only a merge into the default branch counts for a
/// target: a target closed without merging, or merged into a stack parent,
/// meets nothing. `closed:` is met by a closed issue only, `released:` by a
/// published release only.
#[must_use]
pub fn evaluate(
    condition: &Condition,
    head: &str,
    target: Option<&Result<TargetState, String>>,
) -> Verdict {
    match condition {
        Condition::HeadChanged(sha) => {
            let head = head.to_ascii_lowercase();
            if head.is_empty() {
                Verdict::Unread("the head was not read".to_owned())
            } else if head.starts_with(sha.as_str()) {
                Verdict::Holding(format!("the head is still {head}"))
            } else {
                Verdict::Lift(format!("the head moved from {sha} to {head}"))
            }
        }
        Condition::Released(release) => {
            let label = release.label();
            match target {
                None => Verdict::Unread(format!("{label} was not read")),
                Some(Err(why)) => Verdict::Unread(format!("{label} unreadable: {why}")),
                Some(Ok(TargetState::ReleasePublished)) => {
                    Verdict::Lift(format!("{label} was published"))
                }
                Some(Ok(state @ (TargetState::NoRelease | TargetState::ReleaseDraft))) => {
                    Verdict::Holding(format!("{label} is {}", state.as_str()))
                }
                Some(Ok(state)) => {
                    Verdict::Unread(format!("{label} was read as {}", state.as_str()))
                }
            }
        }
        Condition::Merged(name) | Condition::SupersededBy(name) | Condition::Closed(name) => {
            let label = name.label();
            let issue = matches!(condition, Condition::Closed(_));
            match target {
                None => Verdict::Unread(format!("{label} was not read")),
                Some(Err(why)) => Verdict::Unread(format!("{label} unreadable: {why}")),
                Some(Ok(TargetState::IssueClosed)) if issue => {
                    Verdict::Lift(format!("{label} was closed"))
                }
                Some(Ok(TargetState::IssueOpen)) if issue => {
                    Verdict::Holding(format!("{label} is open"))
                }
                Some(Ok(_)) if issue => Verdict::Unread(format!(
                    "{label} is a pull request, and `closed:` needs an issue"
                )),
                Some(Ok(TargetState::Merged)) => {
                    let evidence = format!("{label} merged");
                    if matches!(condition, Condition::SupersededBy(_)) {
                        Verdict::Superseded(evidence)
                    } else {
                        Verdict::Lift(evidence)
                    }
                }
                Some(Ok(state)) => {
                    Verdict::Holding(format!("{label} is {}, not merged", state.as_str()))
                }
            }
        }
    }
}

/// The one act this slice performs.
pub const LIFT: &str = "lift";

/// The hidden line that ties an audit comment to one act on one marker.
#[must_use]
pub fn audit_tag(act: &str, marker_comment: u64) -> String {
    format!("{AUDIT_PREFIX}act={act} marker={marker_comment} -->")
}

/// Whether the fleet App already posted the audit comment for `act` on this
/// marker. A tag in anyone else's comment proves nothing.
#[must_use]
pub fn audited(comments: &[Comment], act: &str, marker_comment: u64) -> bool {
    let tag = audit_tag(act, marker_comment);
    comments
        .iter()
        .any(|comment| comment.fleet_app && comment.body.contains(&tag))
}

/// The audit comment for a lift. No line starts with `shipyard:hold` (which
/// `pr_watch` reads as a new hold) or `shipyard-hold:` (a new marker).
#[must_use]
pub fn audit_body(marker_comment: u64, marker: &Marker, evidence: &str) -> String {
    format!(
        "Lifting the `{HOLD_LABEL}` label: the structured hold's condition `{}` is met \
         ({evidence}).\n\nThe hold was placed by {} in comment {marker_comment} for: {}\n\n\
         Posted by the Shipyard merge steward (docs/structured-holds.md).\n{}",
        marker.condition,
        marker.placer,
        marker.reason,
        audit_tag(LIFT, marker_comment)
    )
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn at(minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 6, 12, minute, 0)
            .single()
            .expect("time")
    }

    fn comment(id: u64, minute: u32, body: &str) -> Comment {
        Comment {
            id,
            at: at(minute),
            body: body.to_owned(),
            trusted: true,
            fleet_app: true,
            minimized: false,
        }
    }

    fn added(minute: u32) -> LabelEvents {
        LabelEvents {
            added: at(minute),
            removed: None,
        }
    }

    fn target(text: &str) -> Target {
        Target::parse(text).expect("target")
    }

    #[test]
    fn a_marker_line_round_trips() {
        let marker = Marker {
            condition: Condition::Merged(target("o/r#5")),
            reason: "needs the base fix".to_owned(),
            placer: "pulp-lead".to_owned(),
            only: false,
        };
        let line = marker.render();
        assert_eq!(
            line,
            "shipyard-hold: until=merged:o/r#5 reason=\"needs the base fix\" placer=pulp-lead"
        );
        assert_eq!(parse_line(&line), Some(Ok(marker)));
    }

    #[test]
    fn every_condition_parses() {
        assert_eq!(
            Condition::parse("superseded-by:o/r#9"),
            Ok(Condition::SupersededBy(target("o/r#9")))
        );
        assert_eq!(
            Condition::parse("head-changed:ABCDEF1"),
            Ok(Condition::HeadChanged("abcdef1".to_owned()))
        );
        assert_eq!(
            Condition::parse("closed:o/r#9").map(|condition| condition.to_string()),
            Ok("closed:o/r#9".to_owned())
        );
        assert!(Condition::parse("head-changed:abc").is_err());
        assert!(Condition::parse("merged:o/r").is_err());
    }

    #[test]
    fn a_release_condition_needs_an_exact_repository_and_tag() {
        for text in ["released:o/r@v1.2.0", "released:o/r@app/v2+mac"] {
            let condition = Condition::parse(text).expect(text);
            assert_eq!(condition.to_string(), text);
            assert!(matches!(condition, Condition::Released(_)));
        }
        for text in [
            "released:o/r",
            "released:o/r@",
            "released:r@v1",
            "released:o/r#5",
            "released:o/r@v1 0",
            "released:o/r@-v1",
            "released:o/r@v1@v2",
        ] {
            assert!(Condition::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_confirmed_reason_round_trips_and_takes_no_other_value() {
        let line = "shipyard-hold: until=merged:o/r#5 reason=\"also #9\" placer=x only=yes";
        let marker = parse_line(line).expect("marker").expect("valid");
        assert!(marker.only);
        assert_eq!(marker.render(), line);
        for bad in ["only=no", "only=", "only=yes only=yes"] {
            let line = format!("shipyard-hold: until=merged:o/r#5 reason=\"a\" placer=x {bad}");
            assert!(parse_line(&line).expect("marker").is_err(), "{bad}");
        }
    }

    #[test]
    fn malformed_markers_are_errors_and_other_lines_are_not_markers() {
        for bad in [
            "shipyard-hold: until=merged:o/r#5 placer=a",
            "shipyard-hold: until=merged:o/r#5 reason=\"x\"",
            "shipyard-hold: until=at:2026 reason=\"x\" placer=a",
            "shipyard-hold: until=merged:o/r#5 reason=\"x placer=a",
            "shipyard-hold: until=merged:o/r#5 reason=\"x\" placer=a extra=1",
            "shipyard-hold: until=merged:o/r#5 until=merged:o/r#6 reason=\"x\" placer=a",
            "shipyard-hold: until=merged:o/r#5 reason=\"\" placer=a",
            "shipyard-hold: until=merged:o/r#5 reason=\"x\" placer=a;b",
        ] {
            assert!(matches!(parse_line(bad), Some(Err(_))), "{bad}");
        }
        assert_eq!(parse_line("shipyard:hold"), None);
        assert_eq!(parse_line("see shipyard-hold: docs"), None);
    }

    #[test]
    fn the_newest_valid_marker_wins() {
        let comments = [
            comment(
                3,
                30,
                "shipyard-hold: until=merged:o/r#7 reason=\"b\" placer=x",
            ),
            comment(
                1,
                10,
                "shipyard-hold: until=merged:o/r#5 reason=\"a\" placer=x",
            ),
            comment(2, 5, "shipyard-hold: until=bogus reason=\"c\" placer=x"),
        ];
        let selection = select(&comments, added(10));
        assert_eq!(
            selection.kind,
            Kind::Structured {
                marker: Marker {
                    condition: Condition::Merged(target("o/r#7")),
                    reason: "b".to_owned(),
                    placer: "x".to_owned(),
                    only: false,
                },
                comment_id: 3,
            }
        );
        assert_eq!(selection.malformed.len(), 1);
        assert!(selection.malformed[0].starts_with("comment 2: "));
    }

    #[test]
    fn a_newer_malformed_marker_makes_the_hold_manual() {
        let comments = [
            comment(
                1,
                10,
                "shipyard-hold: until=merged:o/r#5 reason=\"a\" placer=x",
            ),
            comment(
                2,
                20,
                "shipyard-hold: until=merged:o/r reason=\"fixed\" placer=x",
            ),
        ];
        let selection = select(&comments, added(10));
        assert_eq!(selection.kind, Kind::Manual);
        assert_eq!(selection.malformed.len(), 1);
    }

    #[test]
    fn markers_in_code_blocks_or_minimized_comments_do_not_count() {
        let fenced = comment(
            1,
            10,
            "Example:\n```text\nshipyard-hold: until=merged:o/r#5 reason=\"a\" placer=x\n```",
        );
        let tilde = comment(
            2,
            11,
            "~~~\nshipyard-hold: until=merged:o/r#5 reason=\"a\" placer=x\n~~~",
        );
        let selection = select(&[fenced, tilde], added(10));
        assert_eq!(selection.kind, Kind::Manual);
        assert!(selection.ignored.is_empty() && selection.malformed.is_empty());
        let mut hidden = comment(
            3,
            12,
            "shipyard-hold: until=merged:o/r#5 reason=\"a\" placer=x",
        );
        hidden.minimized = true;
        let selection = select(&[hidden], added(10));
        assert_eq!(selection.kind, Kind::Manual);
        assert_eq!(selection.ignored, ["comment 3: minimized"]);
        let after = comment(
            4,
            12,
            "```\nx\n```\nshipyard-hold: until=merged:o/r#5 reason=\"a\" placer=x",
        );
        assert!(matches!(
            select(&[after], added(10)).kind,
            Kind::Structured { .. }
        ));
    }

    #[test]
    fn a_marker_from_before_the_label_was_last_removed_does_not_count() {
        // Marker at 10, label removed by hand at 12, added again at 14: the
        // marker is inside the window but belongs to the removed hold.
        let comments = [comment(
            1,
            10,
            "shipyard-hold: until=merged:o/r#5 reason=\"a\" placer=x",
        )];
        let events = LabelEvents {
            added: at(14),
            removed: Some(at(12)),
        };
        let selection = select(&comments, events);
        assert_eq!(selection.kind, Kind::Manual);
        assert_eq!(
            selection.ignored,
            ["comment 1: posted before the label was last removed"]
        );
    }

    #[test]
    fn a_malformed_marker_alone_leaves_a_manual_hold() {
        let comments = [comment(
            1,
            10,
            "shipyard-hold: until=soon reason=\"a\" placer=x",
        )];
        let selection = select(&comments, added(10));
        assert_eq!(selection.kind, Kind::Manual);
        assert_eq!(selection.malformed.len(), 1);
    }

    #[test]
    fn no_marker_is_a_manual_hold() {
        let comments = [comment(1, 10, "Holding this one, see chat.\nshipyard:hold")];
        let selection = select(&comments, added(10));
        assert_eq!(selection.kind, Kind::Manual);
        assert!(selection.malformed.is_empty());
        assert!(selection.ignored.is_empty());
    }

    #[test]
    fn a_marker_from_before_the_label_was_last_added_does_not_count() {
        // Lifted once, then held again by hand at minute 50: the old marker
        // must not lift the new hold.
        let comments = [comment(
            1,
            10,
            "shipyard-hold: until=head-changed:abcdef1 reason=\"a\" placer=x",
        )];
        let selection = select(&comments, added(50));
        assert_eq!(selection.kind, Kind::Manual);
        assert_eq!(selection.ignored.len(), 1);
        // Posted a little before the label (within the window) still counts.
        assert!(matches!(
            select(&comments, added(20)).kind,
            Kind::Structured { .. }
        ));
    }

    #[test]
    fn an_untrusted_marker_does_not_count() {
        let mut untrusted = comment(
            1,
            10,
            "shipyard-hold: until=merged:o/r#5 reason=\"a\" placer=x",
        );
        untrusted.trusted = false;
        let selection = select(&[untrusted], added(10));
        assert_eq!(selection.kind, Kind::Manual);
        assert_eq!(selection.ignored, ["comment 1: untrusted author"]);
    }

    #[test]
    fn merged_lifts_only_when_the_target_merged() {
        let condition = Condition::Merged(target("o/r#5"));
        assert_eq!(
            evaluate(&condition, "a", Some(&Ok(TargetState::Merged))),
            Verdict::Lift("o/r#5 merged".to_owned())
        );
        assert!(matches!(
            evaluate(&condition, "a", Some(&Ok(TargetState::Open))),
            Verdict::Holding(_)
        ));
        assert!(matches!(
            evaluate(&condition, "a", Some(&Ok(TargetState::Closed))),
            Verdict::Holding(_)
        ));
        assert!(matches!(
            evaluate(&condition, "a", Some(&Err("502".to_owned()))),
            Verdict::Unread(_)
        ));
        assert!(matches!(
            evaluate(&condition, "a", None),
            Verdict::Unread(_)
        ));
    }

    #[test]
    fn closed_lifts_when_the_issue_closes_and_for_nothing_else() {
        let judge = |condition: &str, state| {
            let condition = Condition::parse(condition).expect("condition");
            evaluate(&condition, "a", Some(&Ok(state)))
        };
        assert_eq!(
            judge("closed:o/r#5", TargetState::IssueClosed),
            Verdict::Lift("o/r#5 was closed".to_owned())
        );
        assert!(matches!(
            judge("closed:o/r#5", TargetState::IssueOpen),
            Verdict::Holding(_)
        ));
        for pull in [TargetState::Open, TargetState::Closed, TargetState::Merged] {
            assert!(matches!(judge("closed:o/r#5", pull), Verdict::Unread(_)));
        }
        assert!(matches!(
            judge("merged:o/r#5", TargetState::IssueClosed),
            Verdict::Holding(_)
        ));
    }

    #[test]
    fn superseded_by_closes_only_when_the_target_merged_not_when_it_closed() {
        let condition = Condition::SupersededBy(target("o/r#9"));
        assert_eq!(
            evaluate(&condition, "a", Some(&Ok(TargetState::Merged))),
            Verdict::Superseded("o/r#9 merged".to_owned())
        );
        assert_eq!(
            evaluate(&condition, "a", Some(&Ok(TargetState::Closed))),
            Verdict::Holding("o/r#9 is closed, not merged".to_owned())
        );
        assert!(matches!(
            evaluate(&condition, "a", Some(&Ok(TargetState::Open))),
            Verdict::Holding(_)
        ));
    }

    #[test]
    fn head_changed_lifts_only_when_the_head_moved() {
        let full = "abcdef1234567890abcdef1234567890abcdef12";
        let condition = Condition::HeadChanged(full.to_owned());
        assert!(matches!(
            evaluate(&condition, full, None),
            Verdict::Holding(_)
        ));
        assert!(matches!(
            evaluate(&condition, &full.to_ascii_uppercase(), None),
            Verdict::Holding(_)
        ));
        assert!(matches!(
            evaluate(&condition, "1234567890abcdef1234567890abcdef12345678", None),
            Verdict::Lift(_)
        ));
        let short = Condition::HeadChanged("abcdef1".to_owned());
        assert!(matches!(evaluate(&short, full, None), Verdict::Holding(_)));
        assert!(matches!(evaluate(&short, "", None), Verdict::Unread(_)));
    }

    #[test]
    fn the_audit_comment_carries_its_tag_and_starts_no_hold_line() {
        let marker = Marker {
            condition: Condition::Merged(target("o/r#5")),
            reason: "r".to_owned(),
            placer: "p".to_owned(),
            only: false,
        };
        let body = audit_body(42, &marker, "o/r#5 merged");
        assert!(body.contains(&audit_tag("lift", 42)));
        for line in body.lines() {
            let line = line.trim_start();
            assert!(!line.starts_with("shipyard:hold"), "{line}");
            assert!(!line.starts_with(MARKER_PREFIX), "{line}");
            assert!(!line.starts_with("verdict:"), "{line}");
        }
        let posted = [comment(9, 50, &body)];
        assert!(audited(&posted, "lift", 42));
        assert!(!audited(&posted, "lift", 43));
        assert!(!audited(&posted, "close", 42));
        // A tag copied into someone else's comment proves nothing.
        let mut copied = comment(9, 50, &body);
        copied.fleet_app = false;
        assert!(!audited(&[copied], "lift", 42));
    }

    #[test]
    fn a_target_merged_into_a_stack_parent_meets_nothing() {
        let condition = Condition::Merged(target("o/r#5"));
        assert!(matches!(
            evaluate(&condition, "a", Some(&Ok(TargetState::MergedElsewhere))),
            Verdict::Holding(_)
        ));
    }
}
