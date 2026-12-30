//! PR event relay: tell the session that owns a pull request when something
//! it is waiting on changed, and what to do next. Model-free.
//!
//! One pass, per repository:
//!
//! 1. Learn the owners: this host's [`crate::owner_registry`] store, and the
//!    `shipyard-owner:` body marker of every open pull request that carries
//!    one (read in the same GraphQL query, so a record written on another
//!    host is seen).
//! 2. Read every owned pull request in **one** batched GraphQL query
//!    ([`fetch`]): state, merge state, merge-queue membership, head and base,
//!    the newest comments (verdicts, repair claims), and the required checks.
//!    No REST: the shared App's REST budget is the fleet's scarcest resource.
//!    The pass counts its reads with the steward's [`crate::gh_pass::GhPass`]
//!    and, when the steward's tick report for the repository is fresh, reuses
//!    its per-PR `next_action` as the next step instead of deriving one.
//! 3. Fold each answer into a [`PrDigest`] and compare it with the last one
//!    ([`derive_events`]): `merged`, `closed`, `ejected`, `enqueued`,
//!    `verdict`, `required_check`, `dirty_after_base_move`, `claim_taken`,
//!    `stacked_base_merged`.
//! 4. Deliver each new event once ([`RelayEvent::key`] is the idempotency
//!    key), batched at most one message per pull request per rate-limit window
//!    (terminal events skip the wait), over [`transport`]: the owner's cmux
//!    surface, else the repository's lead, else its repair lane, else one PR
//!    comment. Every delivery, and the owner's next action after it, is
//!    appended to the delivery log.
//!
//! A message is refused, never sent, if it contains anything a guard could
//! read as a verdict ([`refuses_verdict_text`]): the relay never approves.

use std::collections::{BTreeMap, BTreeSet};

use crate::merge_steward::dwell::PendingLeadPage;
use chrono::{DateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) mod config;
pub(crate) mod dwell_delivery;
mod legacy;
pub(crate) mod pass;
pub(crate) mod sentinel;
pub(crate) mod transport;
pub(crate) mod waits;

#[cfg(test)]
mod tests;

/// Prefix of every relayed line, and of the fallback PR comment.
pub(crate) const MESSAGE_PREFIX: &str = "shipyard-relay:";

/// Checks whose red means "no verdict yet", not something the author fixes.
pub(crate) const DEFAULT_REVIEW_GATES: [&str; 3] = [
    "review-verdict",
    "post-review-verdict",
    "release-path-review",
];

/// Aggregate of the required checks at a head.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub(crate) enum Checks {
    /// Every required check passed.
    Success,
    /// At least one required check failed.
    Failure,
    /// Some are still running, or none reported yet.
    Pending,
}

/// A repair lane's claim on a pull request (`repair-claim: <lane> until <t>`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Claim {
    pub(crate) by: String,
    pub(crate) until: String,
}

/// The facts the relay compares between passes for one pull request.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct PrDigest {
    /// `OPEN`, `MERGED`, `CLOSED`, or `MISSING`.
    pub(crate) state: String,
    /// GitHub `mergeStateStatus` (`CLEAN`, `DIRTY`, `BEHIND`, ...).
    pub(crate) merge: String,
    pub(crate) head: String,
    pub(crate) base: String,
    #[serde(default)]
    pub(crate) base_oid: String,
    #[serde(default)]
    pub(crate) default_branch: String,
    #[serde(default)]
    pub(crate) in_queue: bool,
    pub(crate) checks: Checks,
    #[serde(default)]
    pub(crate) red: Vec<String>,
    /// `APPROVE` or `HOLD`, only when the verdict names the current head.
    #[serde(default)]
    pub(crate) verdict: Option<String>,
    #[serde(default)]
    pub(crate) claim: Option<Claim>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pending_head: Option<crate::work_claim::PendingHead>,
    /// The merged pull request whose head was this one's base.
    #[serde(default)]
    pub(crate) stacked_base_merged: Option<u64>,
    /// Newest comment not written by the relay, for "did the owner act".
    #[serde(default)]
    pub(crate) last_comment_at: Option<String>,
    /// GraphQL node id, for the comment fallback.
    #[serde(default)]
    pub(crate) node_id: String,
}

impl PrDigest {
    pub(crate) fn terminal(&self) -> bool {
        self.state == "MERGED" || self.state == "CLOSED"
    }

    pub(crate) fn short_head(&self) -> &str {
        self.head.get(..10).unwrap_or(&self.head)
    }
}

/// One thing that happened to a pull request.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(crate) enum RelayEvent {
    Merged {
        head: String,
    },
    Closed {
        head: String,
    },
    Ejected {
        head: String,
        reason: String,
        #[serde(default)]
        seq: u64,
    },
    Enqueued {
        head: String,
        #[serde(default)]
        seq: u64,
    },
    Verdict {
        verdict: String,
        head: String,
    },
    RequiredCheck {
        result: String,
        names: Vec<String>,
        head: String,
        #[serde(default)]
        seq: u64,
    },
    DirtyAfterBaseMove {
        head: String,
        base: String,
        base_oid: String,
    },
    ClaimTaken {
        by: String,
        until: String,
        head: String,
    },
    StackedBaseMerged {
        base_pr: Option<u64>,
        head: String,
    },
    /// The steward's dwell limit for the pull request's state passed
    /// (`shipyard overdue`). One per state, head and escalation level.
    Overdue {
        state: String,
        head: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_head: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_ref: Option<String>,
        level: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entered_at: Option<DateTime<Utc>>,
        /// The steward exhausted lead routing before any send attempt.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        fallback: bool,
        #[serde(default)]
        age_minutes: i64,
        #[serde(default)]
        limit_minutes: u32,
        /// Why the steward has not merged it (its `blocked_on`), when the
        /// row names it. Told, never part of the key: the same alert is not
        /// repeated because the reason changed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocked_on: Option<String>,
    },
}

impl RelayEvent {
    /// The per-PR sequence number of a repeatable event (one that can
    /// recur at the same head: enqueued, ejected, required checks).
    pub(crate) fn seq_mut(&mut self) -> Option<&mut u64> {
        match self {
            Self::Ejected { seq, .. }
            | Self::Enqueued { seq, .. }
            | Self::RequiredCheck { seq, .. } => Some(seq),
            _ => None,
        }
    }

    /// The event's name, as `relay.events` lists it.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Merged { .. } => "merged",
            Self::Closed { .. } => "closed",
            Self::Ejected { .. } => "ejected",
            Self::Enqueued { .. } => "enqueued",
            Self::Verdict { .. } => "verdict",
            Self::RequiredCheck { .. } => "required_check",
            Self::DirtyAfterBaseMove { .. } => "dirty_after_base_move",
            Self::ClaimTaken { .. } => "claim_taken",
            Self::StackedBaseMerged { .. } => "stacked_base_merged",
            Self::Overdue { .. } => "overdue",
        }
    }

    /// Merged or closed: delivered without waiting out the rate limit.
    pub(crate) fn terminal(&self) -> bool {
        matches!(self, Self::Merged { .. } | Self::Closed { .. })
    }

    /// Idempotency key: the same fact about the same head is delivered once.
    pub(crate) fn key(&self, repo: &str, pr: u64) -> String {
        let detail = match self {
            Self::Merged { head } | Self::Closed { head } => head.clone(),
            Self::Enqueued { head, seq } | Self::Ejected { head, seq, .. } => {
                format!("{head}:{seq}")
            }
            Self::Verdict { verdict, head } => format!("{head}:{verdict}"),
            Self::RequiredCheck {
                result,
                names,
                head,
                seq,
            } => format!("{head}:{result}:{}:{seq}", names.join(",")),
            Self::DirtyAfterBaseMove { head, base_oid, .. } => format!("{head}:{base_oid}"),
            Self::ClaimTaken { by, until, .. } => format!("{by}:{until}"),
            Self::StackedBaseMerged { base_pr, head } => {
                format!(
                    "{head}:{}",
                    base_pr.map_or("?".to_owned(), |n| n.to_string())
                )
            }
            Self::Overdue { state, head, .. } if state == "handoff_missing" => {
                head.to_ascii_lowercase()
            }
            Self::Overdue {
                state,
                head,
                base_head,
                base_ref,
                level,
                ..
            } => format!(
                "{}:{}:{state}:{level}",
                base_head.as_ref().unwrap_or(head),
                base_ref.as_deref().unwrap_or_default()
            ),
        };
        format!("{repo}#{pr}:{}:{detail}", self.name())
    }

    fn is_current_overdue(&self, digest: &PrDigest) -> bool {
        matches!(self, Self::Overdue {
            head, base_ref, base_head, ..
        } if digest.state == "OPEN"
            && *head == digest.head
            && base_ref.as_deref().is_none_or(|base| {
                !base.is_empty() && base == digest.base
            })
            && base_head.as_ref().is_none_or(|sha| *sha == digest.base_oid))
    }

    fn permits_unowned_fallback(&self) -> bool {
        matches!(self, Self::Overdue { fallback: true, .. })
    }

    fn dwell_delivery_key(&self, repo: &str, pr: u64) -> Option<String> {
        let Self::Overdue {
            state,
            head,
            base_head,
            base_ref,
            level,
            entered_at: Some(entered_at),
            ..
        } = self
        else {
            return None;
        };
        Some(
            PendingLeadPage {
                number: if base_head.is_some() { 0 } else { pr },
                state: crate::merge_steward::dwell::DwellState::from_key(state)?,
                head: base_head.as_ref().unwrap_or(head).clone(),
                base_ref: base_ref.clone(),
                entered_at: *entered_at,
                level: *level,
            }
            .delivery_key(repo),
        )
    }

    /// What changed, in a few words.
    pub(crate) fn describe(&self) -> String {
        let short = |head: &str| head.get(..10).unwrap_or(head).to_owned();
        match self {
            Self::Merged { .. } => "merged".to_owned(),
            Self::Closed { .. } => "closed without merging".to_owned(),
            Self::Ejected { head, reason, .. } => {
                format!("ejected from the merge queue at {} ({reason})", short(head))
            }
            Self::Enqueued { head, .. } => format!("entered the merge queue at {}", short(head)),
            Self::Verdict { verdict, head } => {
                format!("review {verdict} at your head {}", short(head))
            }
            Self::RequiredCheck {
                result,
                names,
                head,
                ..
            } => {
                if result == "red" {
                    format!(
                        "required check(s) red at {}: {}",
                        short(head),
                        names.join(", ")
                    )
                } else {
                    format!("required checks green at {}", short(head))
                }
            }
            Self::DirtyAfterBaseMove { base, .. } => {
                format!("now conflicts with {base} after {base} moved (your head did not change)")
            }
            Self::ClaimTaken { by, until, .. } => format!("repair-claim by {by} until {until}"),
            Self::StackedBaseMerged { base_pr, .. } => match base_pr {
                Some(n) => format!("its stacked base #{n} merged"),
                None => "its stacked base merged (retargeted)".to_owned(),
            },
            Self::Overdue {
                state,
                age_minutes,
                limit_minutes,
                blocked_on,
                ..
            } => {
                let reason = blocked_on
                    .as_deref()
                    .map_or_else(String::new, |token| format!("; blocked on {token}"));
                format!(
                    "overdue: {state} for {age_minutes} min (limit {limit_minutes} min){reason}"
                )
            }
        }
    }
}

/// The events between the last digest and this one. A first sighting has
/// none: it is the baseline the next pass compares against.
pub(crate) fn derive_events(old: Option<&PrDigest>, new: &PrDigest) -> Vec<RelayEvent> {
    let Some(old) = old else {
        return Vec::new();
    };
    if old.terminal() || new.state == "MISSING" {
        return Vec::new();
    }
    let head = new.head.clone();
    if new.state == "MERGED" {
        return vec![RelayEvent::Merged { head }];
    }
    if new.state == "CLOSED" {
        return vec![RelayEvent::Closed { head }];
    }
    let mut events = Vec::new();
    if old.in_queue && !new.in_queue {
        let reason = if new.checks == Checks::Failure && !new.red.is_empty() {
            format!("red: {}", new.red.join(", "))
        } else if new.merge == "DIRTY" {
            "conflicts with the base".to_owned()
        } else {
            format!("merge state {}", new.merge)
        };
        events.push(RelayEvent::Ejected {
            head: head.clone(),
            reason,
            seq: 0,
        });
    } else if !old.in_queue && new.in_queue {
        events.push(RelayEvent::Enqueued {
            head: head.clone(),
            seq: 0,
        });
    }
    if let Some(verdict) = &new.verdict
        && (old.verdict.as_ref() != Some(verdict) || old.head != new.head)
    {
        events.push(RelayEvent::Verdict {
            verdict: verdict.clone(),
            head: head.clone(),
        });
    }
    let head_moved = old.head != new.head;
    match new.checks {
        // A pull request in the merge queue is never red to its owner: its
        // group is the queue's to judge, and a check on its head (a stale or
        // non-required one) is not the author's to fix (vellum#412). If the
        // queue ejects it, the `ejected` event above names the red.
        Checks::Failure if new.in_queue => {}
        Checks::Failure if old.checks != Checks::Failure || old.red != new.red || head_moved => {
            events.push(RelayEvent::RequiredCheck {
                result: "red".to_owned(),
                names: new.red.clone(),
                head: head.clone(),
                seq: 0,
            });
        }
        Checks::Success if old.checks != Checks::Success || head_moved => {
            events.push(RelayEvent::RequiredCheck {
                result: "green".to_owned(),
                names: Vec::new(),
                head: head.clone(),
                seq: 0,
            });
        }
        _ => {}
    }
    let base_moved = old.base_oid.is_empty() || old.base_oid != new.base_oid;
    if new.merge == "DIRTY" && old.merge != "DIRTY" && !head_moved && base_moved {
        events.push(RelayEvent::DirtyAfterBaseMove {
            head: head.clone(),
            base: new.base.clone(),
            base_oid: new.base_oid.clone(),
        });
    }
    if let Some(claim) = &new.claim
        && (old.claim.as_ref() != Some(claim) || old.pending_head != new.pending_head)
    {
        events.push(RelayEvent::ClaimTaken {
            by: claim.by.clone(),
            until: claim.until.clone(),
            head: head.clone(),
        });
    }
    let retargeted_to_default = old.base != old.default_branch
        && !old.default_branch.is_empty()
        && new.base == new.default_branch;
    if let Some(base_pr) = new.stacked_base_merged
        && old.stacked_base_merged != Some(base_pr)
    {
        events.push(RelayEvent::StackedBaseMerged {
            base_pr: Some(base_pr),
            head,
        });
    } else if retargeted_to_default && new.stacked_base_merged.is_none() {
        events.push(RelayEvent::StackedBaseMerged {
            base_pr: old.stacked_base_merged,
            head,
        });
    }
    events
}

/// The events an unowned pull request needs someone to act on, from its
/// state now: a HOLD at the current head, red required checks, a conflict.
/// An owned pull request's owner is told these as they change; an unowned one
/// has no history to compare with, so its first sighting is judged by its
/// state, or a HOLD that landed before the relay looked would reach nobody.
pub(crate) fn actionable_now(digest: &PrDigest) -> Vec<RelayEvent> {
    if digest.state != "OPEN"
        || digest
            .pending_head
            .as_ref()
            .is_some_and(|pending| pending.live)
    {
        return Vec::new();
    }
    let head = digest.head.clone();
    let mut events = Vec::new();
    if digest.verdict.as_deref() == Some("HOLD") {
        events.push(RelayEvent::Verdict {
            verdict: "HOLD".to_owned(),
            head: head.clone(),
        });
    }
    if digest.checks == Checks::Failure && !digest.in_queue {
        events.push(RelayEvent::RequiredCheck {
            result: "red".to_owned(),
            names: digest.red.clone(),
            head: head.clone(),
            seq: 0,
        });
    }
    if digest.merge == "DIRTY" {
        events.push(RelayEvent::DirtyAfterBaseMove {
            head,
            base: digest.base.clone(),
            base_oid: digest.base_oid.clone(),
        });
    }
    events
}

/// Whether `event` is one the lead hears about for a pull request with no
/// owner: what needs an author's action at the head it is on now, never a
/// merge, a green check, a claim, or a fact about a head that has moved.
pub(crate) fn needs_an_owner(event: &RelayEvent, digest: &PrDigest) -> bool {
    if digest
        .pending_head
        .as_ref()
        .is_some_and(|pending| pending.live)
    {
        return false;
    }
    let at_head = |head: &String| digest.state == "OPEN" && *head == digest.head;
    match event {
        RelayEvent::Verdict { verdict, head } => verdict == "HOLD" && at_head(head),
        RelayEvent::RequiredCheck { result, head, .. } => result == "red" && at_head(head),
        RelayEvent::Ejected { head, .. } => at_head(head),
        RelayEvent::DirtyAfterBaseMove { head, .. } | RelayEvent::Overdue { head, .. } => {
            at_head(head)
        }
        _ => false,
    }
}

fn verdict_regex() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?mi)^\s*verdict:\s*(APPROVE|HOLD)\s+head:((?:[0-9a-f]{64}|[0-9a-f]{40}))(?:\s|$)",
        )
        .expect("regex")
    })
}

/// Whether `text` holds anything a merge or arm guard reads as a verdict: a
/// `verdict:` or `reviewed:` marker line, a session stamp, or the inline
/// spelling of either. The relay never sends such text.
pub(crate) fn refuses_verdict_text(text: &str) -> bool {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)verdict:\s*(APPROVE|HOLD)|reviewed:\s*[0-9a-f]{7,}|<!--\s*session:|post-merge:\s*OK")
            .expect("regex")
    });
    re.is_match(text)
}

/// `text` when it is short and plain enough to quote in a message typed at an
/// agent, else `None`. A pull request names its own jobs, workflows and
/// branches, so such a name could carry an instruction, or a verdict that
/// makes [`refuses_verdict_text`] drop the whole message.
pub(crate) fn quotable(text: &str) -> Option<&str> {
    let plain = |c: char| c.is_ascii_alphanumeric() || " _-.:/#@()".contains(c);
    (!text.is_empty() && text.len() <= 80 && text.chars().all(plain) && !refuses_verdict_text(text))
        .then_some(text)
}

static RELAY_MARKER: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
static RELAY_SESSION: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();

/// Keep contributor-controlled text readable in a relay message without
/// letting it look like a verdict or carry terminal control characters.
pub(crate) fn safe_relay_text(text: &str) -> String {
    let mut safe: String = crate::diagnostics::strip_ansi_and_groups(text)
        .chars()
        .map(|character| {
            let code = character as u32;
            if code <= 0x1f
                || (0x7f..=0x9f).contains(&code)
                || (0x202a..=0x202e).contains(&code)
                || (0x2066..=0x2069).contains(&code)
            {
                ' '
            } else {
                character
            }
        })
        .collect();
    let marker = RELAY_MARKER.get_or_init(|| {
        Regex::new(r"(?i)(verdict|reviewed|post-merge)\s*:").expect("relay marker regex")
    });
    safe = marker.replace_all(&safe, "$1 -").into_owned();
    let session = RELAY_SESSION
        .get_or_init(|| Regex::new(r"(?i)<!--\s*session\s*:").expect("relay session regex"));
    session.replace_all(&safe, "session -").into_owned()
}

/// A comment author whose verdict or claim the relay repeats: a repository
/// owner, member or collaborator, or a GitHub App (the fleet's reviewers and
/// lanes post through one). Outside contributors are not.
pub(crate) fn trusted_author(comment: &Value) -> bool {
    let association = comment
        .get("authorAssociation")
        .and_then(Value::as_str)
        .unwrap_or("");
    // Only the fleet App among bots: every workflow's `GITHUB_TOKEN` posts as
    // the `github-actions` Bot, so "any Bot" let a pull request's own job
    // relay a verdict it wrote.
    crate::head_approval::TRUSTED_ASSOCIATIONS.contains(&association)
        || (comment
            .pointer("/author/__typename")
            .and_then(Value::as_str)
            == Some("Bot")
            && comment
                .pointer("/author/login")
                .and_then(Value::as_str)
                .is_some_and(crate::head_approval::is_fleet_author))
}

fn required_name(node: &Value) -> Option<String> {
    node.get("name")
        .or_else(|| node.get("context"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn check_result(node: &Value) -> &'static str {
    if node.get("name").is_none() {
        return match node.get("state").and_then(Value::as_str) {
            Some("SUCCESS") => "ok",
            Some("PENDING" | "EXPECTED") | None => "pending",
            Some(_) => "red",
        };
    }
    if node.get("status").and_then(Value::as_str) != Some("COMPLETED") {
        return "pending";
    }
    match node.get("conclusion").and_then(Value::as_str) {
        Some("SUCCESS" | "SKIPPED" | "NEUTRAL") => "ok",
        _ => "red",
    }
}

/// Whether `body` is a relay fallback comment: its first line is
/// [`MESSAGE_PREFIX`]. ghapp stamps every comment with an identity marker
/// line (`<!-- shipyard-identity: ... -->`); a marker line, and blank lines,
/// ahead of that first line do not make it someone else's comment.
fn is_relay_message(body: &str) -> bool {
    body.lines()
        .map(str::trim)
        .find(|line| {
            !(line.is_empty()
                || line.starts_with("<!-- shipyard-identity:") && line.ends_with("-->"))
        })
        .is_some_and(|line| line.starts_with(MESSAGE_PREFIX))
}

/// Verdict at `head`, newest trusted repair claim, and newest comment time
/// not written by the relay.
fn scan_comments(
    pr: &Value,
    head: &str,
) -> (
    Option<String>,
    Vec<crate::work_claim::HeldClaim>,
    Option<String>,
) {
    let comments = pr
        .pointer("/comments/nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut verdict = None;
    let mut claim_comments = Vec::new();
    let mut last_comment_at = None;
    for comment in &comments {
        let body = comment.get("body").and_then(Value::as_str).unwrap_or("");
        if !is_relay_message(body)
            && let Some(at) = comment.get("createdAt").and_then(Value::as_str)
        {
            last_comment_at = Some(at.to_owned());
        }
        // Anyone can comment. Only a trusted author's verdict or claim is
        // relayed, so a forged "verdict: APPROVE" cannot stand the owner down
        // and an outsider's text never reaches an agent's prompt.
        if !trusted_author(comment) {
            continue;
        }
        // Any token with `pull-requests: write` can edit a comment and keep
        // its author, so an edited APPROVE is not the author's word. An
        // edited HOLD still counts: it can only hold.
        let edited = comment
            .get("lastEditedAt")
            .is_some_and(|value| !value.is_null());
        for found in verdict_regex().captures_iter(body) {
            if edited && found[1].eq_ignore_ascii_case("APPROVE") {
                continue;
            }
            if &found[2] == head {
                verdict = Some(found[1].to_ascii_uppercase());
            }
        }
        claim_comments.push(crate::work_claim::ClaimComment {
            id: 0,
            at: comment
                .get("createdAt")
                .and_then(Value::as_str)
                .unwrap_or(""),
            body,
            edited: comment
                .get("lastEditedAt")
                .is_some_and(|value| !value.is_null()),
            fleet_bot: false,
        });
    }
    (
        verdict,
        crate::work_claim::held_claims(&claim_comments),
        last_comment_at,
    )
}

fn relay_claim(held: crate::work_claim::HeldClaim) -> Option<Claim> {
    let until = if crate::owner_registry::safe_value(&held.until) {
        held.until
    } else {
        crate::work_claim::claim_expiry(&held.until)?.to_rfc3339()
    };
    (crate::owner_registry::safe_value(&held.owner) && held.owner.len() <= 64 && until.len() <= 64)
        .then_some(Claim {
            by: held.owner,
            until,
        })
}

/// Fold one `pullRequest` GraphQL node into a digest. `None` for a missing
/// node (deleted, or a number that never existed).
pub(crate) fn summarize(
    node: Option<&Value>,
    default_branch: &str,
    review_gates: &BTreeSet<String>,
    now: DateTime<Utc>,
) -> PrDigest {
    let Some(pr) = node.filter(|v| !v.is_null()) else {
        return PrDigest {
            state: "MISSING".to_owned(),
            merge: String::new(),
            head: String::new(),
            base: String::new(),
            base_oid: String::new(),
            default_branch: default_branch.to_owned(),
            in_queue: false,
            checks: Checks::Pending,
            red: Vec::new(),
            verdict: None,
            claim: None,
            pending_head: None,
            stacked_base_merged: None,
            last_comment_at: None,
            node_id: String::new(),
        };
    };
    let text = |key: &str| pr.get(key).and_then(Value::as_str).unwrap_or("").to_owned();
    let head = text("headRefOid");
    let (verdict, claims, last_comment_at) = scan_comments(pr, &head);
    let pending_head = crate::work_claim::pending_head(&claims, &head, now);
    let claim = if let Some(pending) = pending_head.as_ref().filter(|pending| pending.live) {
        Some(Claim {
            by: pending.owner.clone(),
            until: pending.until.clone(),
        })
    } else {
        claims
            .into_iter()
            .rfind(|claim| claim.pending_head.is_none())
            .and_then(relay_claim)
    };
    let contexts = pr
        .pointer("/commits/nodes/0/commit/statusCheckRollup/contexts/nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let required: Vec<&Value> = contexts
        .iter()
        .filter(|node| node.get("isRequired").and_then(Value::as_bool) == Some(true))
        .filter(|node| required_name(node).is_some_and(|name| !review_gates.contains(&name)))
        .collect();
    let mut red: Vec<String> = required
        .iter()
        .filter(|node| check_result(node) == "red")
        .filter_map(|node| required_name(node))
        .collect();
    red.sort();
    red.dedup();
    // More contexts than one page holds: an unread one may be a required
    // check still running, so never call it green.
    let truncated = pr
        .pointer("/commits/nodes/0/commit/statusCheckRollup/contexts/totalCount")
        .and_then(Value::as_u64)
        .is_some_and(|total| total > contexts.len() as u64);
    let checks = if !red.is_empty() {
        Checks::Failure
    } else if truncated
        || required.is_empty()
        || required.iter().any(|node| check_result(node) == "pending")
    {
        Checks::Pending
    } else {
        Checks::Success
    };
    let state = if pr.get("merged").and_then(Value::as_bool) == Some(true) {
        "MERGED".to_owned()
    } else {
        text("state")
    };
    // `associatedPullRequests` on the base ref lists pull requests whose
    // HEAD is that ref; it only means "stacked base" when the base is not the
    // default branch (a main-to-release sync PR has head main).
    let stacked_base_merged = (!default_branch.is_empty() && text("baseRefName") != default_branch)
        .then(|| {
            pr.pointer("/baseRef/associatedPullRequests/nodes/0/number")
                .and_then(Value::as_u64)
        })
        .flatten();
    PrDigest {
        state,
        merge: text("mergeStateStatus"),
        head,
        base: text("baseRefName"),
        base_oid: text("baseRefOid"),
        default_branch: default_branch.to_owned(),
        in_queue: pr.get("isInMergeQueue").and_then(Value::as_bool) == Some(true),
        checks,
        red,
        verdict,
        claim,
        pending_head,
        stacked_base_merged,
        last_comment_at,
        node_id: text("id"),
    }
}

/// The next step for the owner, in the register `pr_relay.py` established.
pub(crate) fn next_step(digest: &PrDigest, pr: u64) -> String {
    if digest.state == "MERGED" {
        return "merged; drop it from your waits and move to your next item".to_owned();
    }
    if digest.state == "CLOSED" {
        return "closed without merging; check whether it was superseded".to_owned();
    }
    if let Some(next) = pending_step(digest) {
        return next;
    }
    // The live blocker matters while queued, but GitHub still locks the head.
    // Recheck after removal before suggesting a repair or a push.
    if digest.in_queue {
        let reason = match (digest.verdict.as_deref(), digest.merge.as_str()) {
            (Some("HOLD"), "DIRTY") => {
                format!("HOLD at your head and conflicts with {}", digest.base)
            }
            (Some("HOLD"), _) => "HOLD at your head".to_owned(),
            (_, "DIRTY") => format!("conflicts with {}", digest.base),
            // The queue judges the group. A red head check matters only after ejection.
            _ => return "already in the merge queue. The relay will report any change.".to_owned(),
        };
        return format!(
            "{reason}. Still in the merge queue. Do not push or merge the base while queued. \
             Recheck the head and blocker after queue exit."
        );
    }
    if digest.merge == "DIRTY" {
        return format!(
            "conflicts with {base}: merge origin/{base} (never rebase), regenerate generated files \
             with their generator, run gates, push once, comment 'repaired: ... at <sha>'. Check \
             for a fresh 'repair-claim:' first",
            base = digest.base
        );
    }
    if digest.verdict.as_deref() == Some("HOLD") {
        return "HOLD at your head: fix what it names with a test, push once, comment \
                'repaired: ... at <sha>'"
            .to_owned();
    }
    if digest.checks == Checks::Failure {
        return format!(
            "required check(s) red at your head ({}): run shipyard diagnose --pr {pr}; fix with a \
             test if this PR caused it, else re-run the failed job once",
            if digest.red.is_empty() {
                "?".to_owned()
            } else {
                digest.red.join(",")
            }
        );
    }
    if digest.verdict.as_deref() == Some("APPROVE") && digest.checks == Checks::Success {
        return "Approved and green. The steward may still hold this PR if it carries commits \
                from an unapproved PR. Nothing to do yet."
            .to_owned();
    }
    if digest.verdict.is_none() && digest.checks == Checks::Success {
        return "green, waiting for the standing reviewer; nothing to do unless it stays \
                unreviewed past 30 min"
            .to_owned();
    }
    "checks running; this relay will message you when it changes, so work on something else \
     meanwhile (do not poll)"
        .to_owned()
}

fn pending_step(digest: &PrDigest) -> Option<String> {
    let pending = digest
        .pending_head
        .as_ref()
        .filter(|_| digest.state == "OPEN")?;
    if pending.live {
        return Some(pending.waiting(Utc::now()));
    }
    (!actionable_now(digest).is_empty()).then(|| pending.recovery())
}

/// The one line delivered for a batch of `events`. `steward_next` is the
/// steward tick's `next_action` for this head, when fresh and still applicable.
pub(crate) fn render_message(
    repo: &str,
    pr: u64,
    digest: &PrDigest,
    events: &[RelayEvent],
    steward_next: Option<&str>,
) -> String {
    let what = events
        .iter()
        .map(RelayEvent::describe)
        .collect::<Vec<_>>()
        .join("; ");
    let next = pending_step(digest).unwrap_or_else(|| {
        steward_next.map_or_else(
            || next_step(digest, pr),
            |text| format!("(steward) {}", text.trim()),
        )
    });
    let verdict = digest.verdict.as_deref().unwrap_or("none");
    let text = format!(
        "{MESSAGE_PREFIX} {repo}#{pr} {what}. Now: state={} merge={} checks={:?} review={verdict} \
         head={}. Next: {next}",
        digest.state,
        digest.merge,
        digest.checks,
        digest.short_head(),
    );
    // One line: a newline could start a line a guard reads.
    text.replace(['\r', '\n'], " ")
}

/// The GraphQL fields read for one owned pull request, as alias `pr<N>`.
pub(crate) fn pr_fields(number: u64) -> String {
    format!(
        "pr{number}: pullRequest(number:{number}){{id number state merged isDraft isInMergeQueue \
         mergeStateStatus headRefOid baseRefName baseRefOid body headRepository{{nameWithOwner}} \
         baseRef{{associatedPullRequests(states:[MERGED],last:1){{nodes{{number}}}}}} \
         comments(last:30){{nodes{{body createdAt lastEditedAt authorAssociation author{{__typename login}}}}}} \
         commits(last:1){{nodes{{commit{{statusCheckRollup{{contexts(first:100){{totalCount nodes{{\
         ... on CheckRun{{name status conclusion isRequired(pullRequestNumber:{number})}} \
         ... on StatusContext{{context state isRequired(pullRequestNumber:{number})}}}}}}}}}}}}}}}}"
    )
}

/// Owned pull requests per batched query: bounds the query cost.
// Keep the response small enough that the read-only App does not truncate a
// repository response when a busy repo has many owned pull requests.
pub(crate) const MAX_PRS_PER_QUERY: usize = 10;

/// One repository's query: the default branch, every number in `numbers`
/// and, with `discover`, the bodies of the open pull requests (newest
/// first), whose owner markers name owners registered on other hosts.
pub(crate) fn repo_query(numbers: &[u64], discover: bool, watches: &str) -> String {
    let fields = numbers
        .iter()
        .map(|n| pr_fields(*n))
        .collect::<Vec<_>>()
        .join(" ");
    let open = if discover {
        "open: pullRequests(states:OPEN,first:100,orderBy:{field:UPDATED_AT,direction:DESC}){nodes{number body isDraft}}"
    } else {
        ""
    };
    format!(
        "query($owner:String!,$name:String!){{repository(owner:$owner,name:$name){{\
         defaultBranchRef{{name}} {open} {fields} {watches}}}}}"
    )
}

/// What one repository's read returned.
#[derive(Debug, Default)]
pub(crate) struct RepoRead {
    pub(crate) default_branch: String,
    pub(crate) prs: BTreeMap<u64, Option<Value>>,
    pub(crate) waits: BTreeMap<String, Value>,
    /// Open pull-request bodies that carry an owner marker, by number.
    pub(crate) markers: BTreeMap<u64, String>,
    /// Open, non-draft pull requests with no owner marker (newest first):
    /// the lead is told about the ones that need an owner's action.
    pub(crate) unmarked: Vec<u64>,
}

/// Read `numbers` (and, with `discover`, the marked open pull requests) of
/// `repo` with as few GraphQL queries as [`MAX_PRS_PER_QUERY`] allows.
pub(crate) fn fetch(
    gh: crate::owner_registry::Gh<'_>,
    repo: &str,
    numbers: &[u64],
    discover: bool,
    watches: &str,
) -> Result<RepoRead, String> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| format!("invalid repository {repo:?}"))?;
    let mut read = RepoRead::default();
    let mut chunks: Vec<&[u64]> = numbers.chunks(MAX_PRS_PER_QUERY).collect();
    if chunks.is_empty() {
        chunks.push(&[]);
    }
    for (index, chunk) in chunks.iter().enumerate() {
        let with_discovery = discover && index == 0;
        let args = vec![
            "api".to_owned(),
            "graphql".to_owned(),
            "-f".to_owned(),
            format!(
                "query={}",
                repo_query(chunk, with_discovery, if index == 0 { watches } else { "" })
            ),
            "-f".to_owned(),
            format!("owner={owner}"),
            "-f".to_owned(),
            format!("name={name}"),
        ];
        // A truncated read is safe to retry because this query has no side
        // effects. Retry the individual chunk so a transport problem does not
        // discard the other chunks from the same repository pass.
        let raw = gh(&args)?;
        let value: Value = match serde_json::from_str(&raw) {
            Ok(value) => value,
            Err(first_error) => {
                let retry_raw = gh(&args).map_err(|error| {
                    format!("unparseable GraphQL answer ({first_error}); retry failed: {error}")
                })?;
                serde_json::from_str(&retry_raw).map_err(|retry_error| {
                    format!(
                        "unparseable GraphQL answer ({first_error}); retry failed: {retry_error}"
                    )
                })?
            }
        };
        if let Some(errors) = value.get("errors").and_then(Value::as_array)
            && value.pointer("/data/repository").is_none_or(Value::is_null)
        {
            return Err(format!("GraphQL errors: {}", Value::Array(errors.clone())));
        }
        let repository = value
            .pointer("/data/repository")
            .ok_or_else(|| "GraphQL answer has no repository".to_owned())?;
        if let Some(branch) = repository
            .pointer("/defaultBranchRef/name")
            .and_then(Value::as_str)
        {
            branch.clone_into(&mut read.default_branch);
        }
        // Under partial GraphQL errors a null alias may be a failed field,
        // not a missing pull request: leave it out of this pass.
        let partial = value.get("errors").is_some_and(|e| !e.is_null());
        for number in *chunk {
            let node = repository
                .get(format!("pr{number}"))
                .filter(|v| !v.is_null())
                .cloned();
            if node.is_none() && partial {
                continue;
            }
            read.prs.insert(*number, node);
        }
        if index == 0
            && !watches.is_empty()
            && let Some(fields) = repository.as_object()
        {
            for (alias, node) in fields {
                if wait_alias(alias)
                    && !value["errors"].as_array().is_some_and(|errors| {
                        errors.iter().any(|error| {
                            error.pointer("/path/1").and_then(Value::as_str) == Some(alias)
                        })
                    })
                {
                    read.waits.insert(alias.clone(), node.clone());
                }
            }
        }
        if with_discovery {
            for node in repository
                .pointer("/open/nodes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                // GitHub returns a null body for a pull request with none:
                // that is an unmarked, unowned pull request, not a skipped one.
                if let Some(number) = node.get("number").and_then(Value::as_u64) {
                    let body = node.get("body").and_then(Value::as_str).unwrap_or("");
                    // Marked only when the marker parses: a malformed one
                    // names no owner, so the pull request is unowned.
                    if body.contains(crate::owner_registry::MARKER_PREFIX)
                        && crate::owner_registry::parse_marker(repo, number, body).is_some()
                    {
                        read.markers.insert(number, body.to_owned());
                    } else if node.get("isDraft").and_then(Value::as_bool) != Some(true) {
                        read.unmarked.push(number);
                    }
                }
            }
        }
    }
    Ok(read)
}

pub(crate) fn wait_alias(field: &str) -> bool {
    ["waitItem", "waitRelease", "waitQueue", "waitChecks"]
        .iter()
        .any(|prefix| {
            field.strip_prefix(prefix).is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
            })
        })
}

/// A cached instruction and the state the steward observed at that head.
#[derive(Clone, Debug)]
pub(crate) struct StewardAction {
    head: String,
    pub(crate) text: String,
    actionable: bool,
    blocked_on: Option<String>,
}

impl StewardAction {
    /// Queue entry can invalidate admission and repair advice without changing
    /// the head. Only reuse instructions about the queue itself or a hold.
    fn guidance_for(&self, digest: &PrDigest) -> Option<&str> {
        if self.head != digest.head {
            return None;
        }
        if !digest.in_queue {
            return Some(&self.text);
        }
        // Preserve the live conditions that outrank queue status in next_step.
        if digest.terminal() || digest.merge == "DIRTY" || digest.verdict.as_deref() == Some("HOLD")
        {
            return None;
        }
        let token = self.blocked_on.as_deref()?;
        let kind = token.split_once(':').map_or(token, |(kind, _)| kind);
        matches!(
            kind,
            "queued"
                | "admitted"
                | "owner_decision"
                | "excluded_label"
                | "provenance_blocked"
                | "defect_fix_removal_pending"
                | "merge_group_stalled"
                | "merge_group_failed"
                | "merge_group_never_started"
        )
        .then_some(self.text.as_str())
    }
}

/// The steward's per-pass report, reduced to what the relay reuses: for each
/// pull request, the head it judged and its `next_action`.
pub(crate) fn steward_next_actions(report: &Value) -> BTreeMap<u64, StewardAction> {
    let mut out = BTreeMap::new();
    for repo in report
        .get("repos")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for pr in repo
            .get("prs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let (Some(number), Some(head), Some(action)) = (
                pr.get("number").and_then(Value::as_u64),
                pr.get("head_sha").and_then(Value::as_str),
                pr.pointer("/next_action/action").and_then(Value::as_str),
            ) {
                let actor = pr.pointer("/next_action/actor").and_then(Value::as_str);
                let actionable = pr["error"].is_null()
                    && (matches!(actor, Some("author" | "repair" | "owner"))
                        || pr.pointer("/next_action/stop").and_then(Value::as_bool) == Some(true));
                out.insert(
                    number,
                    StewardAction {
                        head: head.to_owned(),
                        text: action.to_owned(),
                        actionable,
                        blocked_on: pr["blocked_on"].as_str().map(str::to_owned),
                    },
                );
            }
        }
    }
    out
}

/// The steward's overdue rows per pull request, from its tick report
/// (`repos[].dwell.overdue[]`), as relay events: the author's own states
/// (failed checks, conflicts, HOLDs, stacks), at levels the steward has
/// emitted. A row the steward is acting on this pass is left out: the act
/// gets its chance before anyone is told.
pub(crate) fn steward_overdue(report: &Value) -> OverdueNotices {
    let mut out = OverdueNotices::default();
    let repos = report
        .get("repos")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    for repo in repos.clone() {
        for (field, pages) in [
            ("pending_lead_pages", &mut out.pending),
            ("attempted_lead_pages", &mut out.attempted),
        ] {
            for page in repo
                .pointer(&format!("/dwell/{field}"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|page| serde_json::from_value::<PendingLeadPage>(page.clone()).ok())
            {
                pages.entry(page.number).or_default().push(page);
            }
        }
    }
    let rows = repos
        .filter_map(|repo| repo.pointer("/dwell/overdue").and_then(Value::as_array))
        .flatten();
    for row in rows {
        out.ingest(row);
    }
    out.restore_pending_pages();
    out
}

#[derive(Clone, Default)]
pub(crate) struct OverdueNotices {
    pub(crate) events: BTreeMap<u64, Vec<RelayEvent>>,
    pending: BTreeMap<u64, Vec<PendingLeadPage>>,
    attempted: BTreeMap<u64, Vec<PendingLeadPage>>,
    fallbacks: BTreeSet<String>,
    reconciled: Vec<PendingLeadPage>,
    delivered_pages: Vec<PendingLeadPage>,
}

fn event_page(event: &RelayEvent, pr: u64) -> PendingLeadPage {
    let RelayEvent::Overdue {
        state,
        head,
        base_head,
        base_ref,
        level,
        entered_at,
        ..
    } = event
    else {
        unreachable!("only overdue events are reconciled")
    };
    PendingLeadPage {
        number: if base_head.is_some() { 0 } else { pr },
        state: crate::merge_steward::dwell::DwellState::from_key(state)
            .expect("validated dwell state"),
        head: base_head.as_ref().unwrap_or(head).clone(),
        base_ref: base_ref.clone(),
        entered_at: entered_at.unwrap_or_else(|| DateTime::from_timestamp(0, 0).unwrap()),
        level: *level,
    }
}

fn compatible_base(previous: Option<&str>, current: Option<&str>) -> bool {
    previous
        .zip(current)
        .is_none_or(|(previous, current)| previous == current)
}

fn report_page(row: &Value) -> Option<PendingLeadPage> {
    let state = crate::merge_steward::dwell::DwellState::from_key(row.get("state")?.as_str()?)?;
    Some(PendingLeadPage {
        number: row.get("pr")?.as_u64()?,
        state,
        head: row.get("head")?.as_str()?.to_owned(),
        base_ref: row
            .get("base_ref")
            .and_then(Value::as_str)
            .map(str::to_owned),
        entered_at: row
            .get("entered_at")
            .and_then(Value::as_str)
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .map_or_else(|| DateTime::UNIX_EPOCH, |at| at.with_timezone(&Utc)),
        level: u32::try_from(row.get("level")?.as_u64()?).unwrap_or(u32::MAX),
    })
}

impl OverdueNotices {
    fn ingest(&mut self, row: &Value) {
        // Only the author's own states go to the owning session, and only a
        // level the steward has emitted (its per-pass cap holds; a level
        // emitted in a tick this relay missed is still delivered).
        let emitted = row
            .get("escalated_level")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let level = row.get("level").and_then(Value::as_u64).unwrap_or(u64::MAX);
        if row.pointer("/act/disposition").and_then(Value::as_str) == Some("act")
            || row.pointer("/owner/role").and_then(Value::as_str) != Some("author")
        {
            self.reconciled.extend(report_page(row));
            return;
        }
        if row.get("page_lead").and_then(Value::as_bool) == Some(true)
            && row.get("page_delivered").is_some()
        {
            self.delivered_pages.extend(report_page(row));
            return;
        }
        if emitted < level {
            return;
        }
        let (Some(pr), Some(state), Some(head), Some(level)) = (
            row.get("pr").and_then(Value::as_u64),
            row.get("state").and_then(Value::as_str),
            row.get("head").and_then(Value::as_str),
            row.get("level").and_then(Value::as_u64),
        ) else {
            return;
        };
        let (head, base_head) = if state == "base_stalled" {
            let Some(waiting_head) = row
                .get("observed_pr_head")
                .and_then(Value::as_str)
                .filter(|head| crate::object_id::is_full_object_id(head))
            else {
                return;
            };
            (waiting_head, Some(head.to_owned()))
        } else {
            (head, None)
        };
        let event = RelayEvent::Overdue {
            state: state.to_owned(),
            head: head.to_owned(),
            base_head,
            base_ref: row
                .get("base_ref")
                .and_then(Value::as_str)
                .map(str::to_owned),
            level: u32::try_from(level).unwrap_or(u32::MAX),
            entered_at: row.get("entered_at").and_then(|at| {
                DateTime::parse_from_rfc3339(at.as_str()?)
                    .ok()
                    .map(|at| at.with_timezone(&Utc))
            }),
            fallback: row.get("page_state").and_then(Value::as_str) == Some("fallback"),
            age_minutes: row.get("age_minutes").and_then(Value::as_i64).unwrap_or(0),
            limit_minutes: row
                .get("limit_minutes")
                .and_then(Value::as_u64)
                .and_then(|minutes| u32::try_from(minutes).ok())
                .unwrap_or(0),
            blocked_on: row
                .get("blocked_on")
                .and_then(Value::as_str)
                .filter(|token| !token.is_empty())
                .map(str::to_owned),
        };
        if row.get("page_state").and_then(Value::as_str) == Some("fallback")
            && let Some(key) = event.dwell_delivery_key("", pr)
        {
            self.fallbacks.insert(key);
        }
        if self.is_managed(pr, &event) {
            self.reconciled.push(event_page(&event, pr));
        } else {
            self.events.entry(pr).or_default().push(event);
        }
    }

    fn restore_pending_pages(&mut self) {
        // Reports written before base_ref and entered_at were released can still
        // carry a queued page. Keep that page as a notice until a current report
        // reconciles it, instead of dropping it during the format upgrade.
        for pages in self.pending.values() {
            for page in pages {
                let ambiguous_attempt = self.attempted.get(&page.number).is_some_and(|attempts| {
                    attempts.iter().any(|attempt| {
                        attempt.state == page.state
                            && attempt.head == page.head
                            && attempt.level == page.level
                            && (attempt.entered_at == page.entered_at
                                || attempt.entered_at == DateTime::UNIX_EPOCH)
                            && compatible_base(
                                attempt.base_ref.as_deref(),
                                page.base_ref.as_deref(),
                            )
                    })
                });
                if page.number == 0
                    || page.state.escalation_role() != "author"
                    || ambiguous_attempt
                    || self.reconciled.iter().any(|known| {
                        known.number == page.number
                            && known.state == page.state
                            && known.head == page.head
                            && known.level == page.level
                            && known.entered_at == page.entered_at
                            && compatible_base(known.base_ref.as_deref(), page.base_ref.as_deref())
                    })
                    || self.delivered_pages.iter().any(|known| {
                        known.number == page.number
                            && known.state == page.state
                            && known.head == page.head
                            && known.level == page.level
                            && known.entered_at == page.entered_at
                            && compatible_base(known.base_ref.as_deref(), page.base_ref.as_deref())
                    })
                    || self.events.get(&page.number).is_some_and(|events| {
                        events.iter().any(|event| {
                            event.dwell_delivery_key("", page.number).as_deref()
                                == Some(page.delivery_key("").as_str())
                        })
                    })
                {
                    continue;
                }
                self.events
                    .entry(page.number)
                    .or_default()
                    .push(RelayEvent::Overdue {
                        state: page.state.key().to_owned(),
                        head: page.head.clone(),
                        base_head: None,
                        base_ref: page.base_ref.clone(),
                        level: page.level,
                        entered_at: Some(page.entered_at),
                        fallback: false,
                        age_minutes: 0,
                        limit_minutes: 0,
                        blocked_on: None,
                    });
            }
        }
    }

    fn is_managed(&self, pr: u64, event: &RelayEvent) -> bool {
        let RelayEvent::Overdue {
            state,
            head,
            base_head,
            base_ref,
            level,
            entered_at,
            ..
        } = event
        else {
            return false;
        };
        let (number, incident_head) = base_head.as_ref().map_or((pr, head), |base| (0, base));
        let has_page = |pages: &[PendingLeadPage], attempted: bool| {
            pages.iter().any(|page| {
                page.state.key() == state
                    && page.head == *incident_head
                    && page.level == *level
                    && compatible_base(page.base_ref.as_deref(), base_ref.as_deref())
                    // Reports and queues from before dwell timestamps used this shorter key.
                    && (entered_at.is_none_or(|at| page.entered_at == at)
                        || attempted && page.entered_at == DateTime::UNIX_EPOCH)
            })
        };
        self.attempted
            .get(&number)
            .is_some_and(|pages| has_page(pages, true))
            || (self
                .pending
                .get(&number)
                .is_some_and(|pages| has_page(pages, false))
                && event
                    .dwell_delivery_key("", pr)
                    .is_none_or(|key| !self.fallbacks.contains(&key)))
    }
}

/// One delivery, as appended to the delivery log.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct DeliveryRecord {
    /// Always `delivery`.
    pub(crate) kind: String,
    pub(crate) at: DateTime<Utc>,
    pub(crate) mode: String,
    pub(crate) repo: String,
    pub(crate) pr: u64,
    pub(crate) head: String,
    pub(crate) events: Vec<RelayEvent>,
    pub(crate) keys: Vec<String>,
    /// `owner`, `lead`, `repair_lane`, `comment`, or `none`.
    pub(crate) tier: String,
    pub(crate) transport: Option<String>,
    pub(crate) delivered: bool,
    #[serde(default)]
    pub(crate) attempts: Vec<String>,
    #[serde(default)]
    pub(crate) refused: Option<String>,
    pub(crate) message: String,
}

/// The owner's first action after a delivery, appended to the delivery log.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ActedRecord {
    /// Always `acted`.
    pub(crate) kind: String,
    pub(crate) repo: String,
    pub(crate) pr: u64,
    pub(crate) delivered_at: DateTime<Utc>,
    /// When the relay observed the action (the pass after it happened).
    pub(crate) acted_at: Option<DateTime<Utc>>,
    /// `push`, `comment`, `merged`, `closed`, or `none` (gave up).
    pub(crate) action: String,
    /// The pull request's state when the action was seen.
    pub(crate) outcome: String,
    pub(crate) keys: Vec<String>,
}
