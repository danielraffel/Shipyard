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
/// The label a `superseded-by` close adds.
pub const SUPERSEDED_LABEL: &str = "superseded";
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

/// What lifts a hold.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Condition {
    /// Lift once that pull request merged.
    Merged(Target),
    /// Once that pull request merged, close this one as superseded.
    SupersededBy(Target),
    /// Lift once the head is no longer this commit (a prefix of at least 7
    /// hex digits, or the full SHA).
    HeadChanged(String),
}

impl Condition {
    /// Parse `merged:<owner/repo>#<n>`, `superseded-by:<owner/repo>#<n>` or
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
                "unknown condition {other:?} (merged, superseded-by, head-changed)"
            )),
        }
    }

    /// The pull request the condition waits on, if it waits on one.
    #[must_use]
    pub const fn target(&self) -> Option<&Target> {
        match self {
            Self::Merged(target) | Self::SupersededBy(target) => Some(target),
            Self::HeadChanged(_) => None,
        }
    }
}

impl fmt::Display for Condition {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Merged(target) => write!(formatter, "merged:{}", target.label()),
            Self::SupersededBy(target) => write!(formatter, "superseded-by:{}", target.label()),
            Self::HeadChanged(sha) => write!(formatter, "head-changed:{sha}"),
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
}

impl Marker {
    /// The marker line, as `shipyard hold` posts it.
    #[must_use]
    pub fn render(&self) -> String {
        format!(
            "{MARKER_PREFIX} until={} reason=\"{}\" placer={}",
            self.condition, self.reason, self.placer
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
    Ok(Marker {
        condition: Condition::parse(&until)?,
        reason,
        placer,
    })
}

/// One pull-request comment as the selection reads it.
#[derive(Clone, Debug)]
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
}

/// What kind of hold the label is.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Kind {
    /// No valid marker describes it: it stays until someone lifts it.
    Manual,
    /// The newest valid marker describes it.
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
    /// Marker lines that do not count: an untrusted author, or posted before
    /// the label was last added.
    pub ignored: Vec<String>,
}

/// Pick the marker that describes the hold the label was last added for.
///
/// Only a trusted comment posted no earlier than [`MARKER_WINDOW`] before
/// `labeled_at` counts, and none the steward already acted on before
/// `labeled_at`, so a marker written for an earlier hold never lifts a later
/// one. Of those, the newest valid marker wins (by time, then
/// comment id, then line order). A malformed marker is reported and skipped.
#[must_use]
pub fn select(comments: &[Comment], labeled_at: DateTime<Utc>) -> Selection {
    let mut ordered: Vec<&Comment> = comments.iter().collect();
    ordered.sort_by(|left, right| left.at.cmp(&right.at).then(left.id.cmp(&right.id)));
    let mut kind = Kind::Manual;
    let mut malformed = Vec::new();
    let mut ignored = Vec::new();
    for comment in ordered {
        for parsed in comment.body.lines().filter_map(parse_line) {
            if !comment.trusted {
                ignored.push(format!("comment {}: untrusted author", comment.id));
                continue;
            }
            if comment.at < labeled_at - MARKER_WINDOW {
                ignored.push(format!(
                    "comment {}: posted before the label was last added",
                    comment.id
                ));
                continue;
            }
            match parsed {
                Ok(_) if spent(comments, comment.id, labeled_at) => ignored.push(format!(
                    "comment {}: already acted on before the label was last added",
                    comment.id
                )),
                Ok(marker) => {
                    kind = Kind::Structured {
                        marker,
                        comment_id: comment.id,
                    };
                }
                Err(why) => malformed.push(format!("comment {}: {why}", comment.id)),
            }
        }
    }
    Selection {
        kind,
        malformed,
        ignored,
    }
}

/// Whether the steward already acted on the marker in comment `marker`
/// before the label was last added: its audit comment (lift or close)
/// predates that label event, so the marker belongs to an earlier hold. An
/// audit comment posted after the label event (a lift whose label removal
/// failed) does not spend it, so the next pass can finish the act.
fn spent(comments: &[Comment], marker: u64, labeled_at: DateTime<Utc>) -> bool {
    let tags = [audit_tag("lift", marker), audit_tag("close", marker)];
    comments.iter().any(|comment| {
        comment.at < labeled_at && tags.iter().any(|tag| comment.body.contains(tag.as_str()))
    })
}

/// A target pull request's state, as one read found it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetState {
    /// Open.
    Open,
    /// Merged.
    Merged,
    /// Closed without merging.
    Closed,
}

impl TargetState {
    /// The state's name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Merged => "merged",
            Self::Closed => "closed",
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
    /// Met: close this pull request as superseded. The text is the evidence.
    Close(String),
    /// The facts could not be read: the hold stays. The text says what.
    Unread(String),
}

/// Judge `condition` against the live head and, when it names one, the
/// target's state. Only `merged` counts for a target: a target closed
/// without merging lifts nothing and closes nothing.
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
        Condition::Merged(name) | Condition::SupersededBy(name) => {
            let label = name.label();
            match target {
                None => Verdict::Unread(format!("{label} was not read")),
                Some(Err(why)) => Verdict::Unread(format!("{label} unreadable: {why}")),
                Some(Ok(TargetState::Merged)) => {
                    let evidence = format!("{label} merged");
                    if matches!(condition, Condition::SupersededBy(_)) {
                        Verdict::Close(evidence)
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

/// The hidden line that ties an audit comment to one act on one marker.
#[must_use]
pub fn audit_tag(act: &str, marker_comment: u64) -> String {
    format!("{AUDIT_PREFIX}act={act} marker={marker_comment} -->")
}

/// Whether a comment already records `act` for this marker.
#[must_use]
pub fn audited(comments: &[Comment], act: &str, marker_comment: u64) -> bool {
    let tag = audit_tag(act, marker_comment);
    comments.iter().any(|comment| comment.body.contains(&tag))
}

/// The audit comment for an act. No line starts with `shipyard:hold` (which
/// `pr_watch` reads as a new hold) or `shipyard-hold:` (a new marker).
#[must_use]
pub fn audit_body(act: &str, marker_comment: u64, marker: &Marker, evidence: &str) -> String {
    let what = match act {
        "close" => format!(
            "Closing as superseded: the structured hold's condition `{}` is met ({evidence}).",
            marker.condition
        ),
        _ => format!(
            "Lifting the `{HOLD_LABEL}` label: the structured hold's condition `{}` is met \
             ({evidence}).",
            marker.condition
        ),
    };
    format!(
        "{what}\n\nThe hold was placed by {} in comment {marker_comment} for: {}\n\n\
         Posted by the Shipyard merge steward (docs/structured-holds.md).\n{}",
        marker.placer,
        marker.reason,
        audit_tag(act, marker_comment)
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
        assert!(Condition::parse("closed:o/r#9").is_err());
        assert!(Condition::parse("head-changed:abc").is_err());
        assert!(Condition::parse("merged:o/r").is_err());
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
            comment(4, 40, "shipyard-hold: until=bogus reason=\"c\" placer=x"),
        ];
        let selection = select(&comments, at(10));
        assert_eq!(
            selection.kind,
            Kind::Structured {
                marker: Marker {
                    condition: Condition::Merged(target("o/r#7")),
                    reason: "b".to_owned(),
                    placer: "x".to_owned(),
                },
                comment_id: 3,
            }
        );
        assert_eq!(selection.malformed.len(), 1);
        assert!(selection.malformed[0].starts_with("comment 4: "));
    }

    #[test]
    fn a_malformed_marker_alone_leaves_a_manual_hold() {
        let comments = [comment(
            1,
            10,
            "shipyard-hold: until=soon reason=\"a\" placer=x",
        )];
        let selection = select(&comments, at(10));
        assert_eq!(selection.kind, Kind::Manual);
        assert_eq!(selection.malformed.len(), 1);
    }

    #[test]
    fn no_marker_is_a_manual_hold() {
        let comments = [comment(1, 10, "Holding this one, see chat.\nshipyard:hold")];
        let selection = select(&comments, at(10));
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
        let selection = select(&comments, at(50));
        assert_eq!(selection.kind, Kind::Manual);
        assert_eq!(selection.ignored.len(), 1);
        // Posted a little before the label (within the window) still counts.
        assert!(matches!(
            select(&comments, at(20)).kind,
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
        let selection = select(&[untrusted], at(10));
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
    fn superseded_by_closes_only_when_the_target_merged_not_when_it_closed() {
        let condition = Condition::SupersededBy(target("o/r#9"));
        assert_eq!(
            evaluate(&condition, "a", Some(&Ok(TargetState::Merged))),
            Verdict::Close("o/r#9 merged".to_owned())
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
        };
        let body = audit_body("lift", 42, &marker, "o/r#5 merged");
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
    }
}
