//! Lease decisions for fleet work claims.
//!
//! The registry backend is deliberately separate from the decision core. The
//! fleet will persist these records through the existing PR owner registry
//! (the GitHub-visible marker plus its steward/relay projection), rather than
//! creating another host-local claim directory. Keeping the transition rules
//! pure makes expiry, duplicate ownership, and push preconditions testable
//! without spending GitHub API budget.

use std::collections::BTreeMap;
use std::fmt::{self, Display, Formatter};

use chrono::{DateTime, Duration, Utc};

/// A claim is unique for one repository, PR head, and work kind.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct ClaimKey {
    pub(crate) repo: String,
    pub(crate) pr: u64,
    pub(crate) head_sha: String,
    pub(crate) kind: String,
}

/// The current holder and expiry of a claim.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WorkLease {
    pub(crate) key: ClaimKey,
    pub(crate) holder: String,
    pub(crate) token: String,
    pub(crate) heartbeat_at: DateTime<Utc>,
    pub(crate) expires_at: DateTime<Utc>,
}

/// Why a claim or push precondition was refused.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ClaimError {
    AlreadyClaimed {
        holder: String,
        expires_at: DateTime<Utc>,
    },
    Missing,
    Expired,
    TokenMismatch,
    HeadMismatch,
    GatesMissing,
}

impl Display for ClaimError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyClaimed { holder, expires_at } => write!(
                formatter,
                "claim is held by {holder} until {}",
                expires_at.to_rfc3339()
            ),
            Self::Missing => formatter.write_str("claim is missing"),
            Self::Expired => formatter.write_str("claim lease expired"),
            Self::TokenMismatch => formatter.write_str("claim token does not match holder"),
            Self::HeadMismatch => formatter.write_str("claim head does not match push head"),
            Self::GatesMissing => formatter.write_str("push gates did not pass"),
        }
    }
}

/// In-memory claim decision core. A durable adapter must serialize the same
/// key and perform an atomic compare-and-swap before publishing a lease.
#[derive(Debug)]
pub(crate) struct ClaimRegistry {
    ttl: Duration,
    leases: BTreeMap<ClaimKey, WorkLease>,
}

#[allow(dead_code)]
impl ClaimRegistry {
    pub(crate) fn new(ttl: Duration) -> Self {
        assert!(ttl > Duration::zero(), "claim TTL must be positive");
        Self {
            ttl,
            leases: BTreeMap::new(),
        }
    }

    /// Claim a key, or renew an existing claim held by this holder.
    pub(crate) fn acquire(
        &mut self,
        key: ClaimKey,
        holder: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<WorkLease, ClaimError> {
        let holder = holder.into();
        if let Some(current) = self.leases.get(&key) {
            if current.expires_at > now && current.holder != holder {
                return Err(ClaimError::AlreadyClaimed {
                    holder: current.holder.clone(),
                    expires_at: current.expires_at,
                });
            }
            if current.expires_at > now && current.holder == holder {
                return self.renew(&key, current.token.clone(), now);
            }
        }
        let lease = WorkLease {
            key: key.clone(),
            token: format!("{holder}:{}", now.timestamp_nanos_opt().unwrap_or_default()),
            holder,
            heartbeat_at: now,
            expires_at: now + self.ttl,
        };
        self.leases.insert(key, lease.clone());
        Ok(lease)
    }

    /// Renew a live lease. A silent holder cannot revive an expired claim.
    pub(crate) fn heartbeat(
        &mut self,
        key: &ClaimKey,
        token: &str,
        now: DateTime<Utc>,
    ) -> Result<WorkLease, ClaimError> {
        let current = self.leases.get(key).ok_or(ClaimError::Missing)?;
        if current.expires_at <= now {
            return Err(ClaimError::Expired);
        }
        if current.token != token {
            return Err(ClaimError::TokenMismatch);
        }
        self.renew(key, token.to_owned(), now)
    }

    /// Release a live lease held by `token`.
    pub(crate) fn release(
        &mut self,
        key: &ClaimKey,
        token: &str,
        now: DateTime<Utc>,
    ) -> Result<(), ClaimError> {
        let current = self.leases.get(key).ok_or(ClaimError::Missing)?;
        if current.expires_at <= now {
            return Err(ClaimError::Expired);
        }
        if current.token != token {
            return Err(ClaimError::TokenMismatch);
        }
        self.leases.remove(key);
        Ok(())
    }

    /// Validate the final pre-push facts against the exact lease.
    pub(crate) fn verify_push(
        &self,
        key: &ClaimKey,
        token: &str,
        actual_head_sha: &str,
        gates_passed: bool,
        now: DateTime<Utc>,
    ) -> Result<(), ClaimError> {
        let current = self.leases.get(key).ok_or(ClaimError::Missing)?;
        if current.expires_at <= now {
            return Err(ClaimError::Expired);
        }
        if current.token != token {
            return Err(ClaimError::TokenMismatch);
        }
        if key.head_sha != actual_head_sha {
            return Err(ClaimError::HeadMismatch);
        }
        if !gates_passed {
            return Err(ClaimError::GatesMissing);
        }
        Ok(())
    }

    fn renew(
        &mut self,
        key: &ClaimKey,
        token: String,
        now: DateTime<Utc>,
    ) -> Result<WorkLease, ClaimError> {
        let current = self.leases.get_mut(key).ok_or(ClaimError::Missing)?;
        current.heartbeat_at = now;
        current.expires_at = now + self.ttl;
        current.token = token;
        Ok(current.clone())
    }
}

/// One `repair-claim: <owner> [(<note>)] until <time>` line as written.
///
/// This is the only parser of the claim grammar: the relay, `shipyard
/// advance` and the push fence all read claims through it. The optional
/// parenthetical note is what people actually write
/// (`repair-claim: team-lead (repair-462-allowlist) until 2026-11-16T22:00Z`).
#[cfg(test)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ClaimLine {
    pub(crate) owner: String,
    pub(crate) until: String,
}

/// Every claim line in `body`, in order.
#[cfg(test)]
pub(crate) fn claim_lines(body: &str) -> Vec<ClaimLine> {
    claim_acts(body)
        .into_iter()
        .filter_map(|act| match act {
            ClaimAct::Claim { owner, until, .. } | ClaimAct::Pending { owner, until, .. } => {
                Some(ClaimLine { owner, until })
            }
            ClaimAct::Release { .. } | ClaimAct::Take { .. } => None,
        })
        .collect()
}

/// A claim's expiry, in every spelling fleet-handbook's `repair_preclaim.py`
/// reads plus a few it does not: `2026-11-16T22:00Z`, a space for the `T`,
/// optional seconds (and fraction), a `Z`, ` UTC` or `+HH:MM` suffix or none
/// (read as UTC), and a trailing period. `None` when it is none of these.
pub(crate) fn claim_expiry(until: &str) -> Option<DateTime<Utc>> {
    let text = until.trim().trim_end_matches('.').trim_end();
    let (text, zoned) = if let Some(rest) = text.strip_suffix("UTC") {
        (rest.trim_end(), false)
    } else if let Some(rest) = text.strip_suffix('Z') {
        (rest, false)
    } else {
        (text, true)
    };
    let text = text.replacen(' ', "T", 1);
    if zoned {
        for format in ["%Y-%m-%dT%H:%M%:z", "%Y-%m-%dT%H:%M:%S%.f%:z"] {
            if let Ok(time) = DateTime::parse_from_str(&text, format) {
                return Some(time.with_timezone(&Utc));
            }
        }
    }
    ["%Y-%m-%dT%H:%M", "%Y-%m-%dT%H:%M:%S%.f"]
        .iter()
        .find_map(|format| chrono::NaiveDateTime::parse_from_str(&text, format).ok())
        .map(|time| time.and_utc())
}

/// What one comment line does to the claims on a pull request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ClaimAct {
    Claim {
        owner: String,
        until: String,
        complete: bool,
        proof: ClaimProof,
    },
    Pending {
        owner: String,
        head: String,
        until: String,
        reason: String,
        gate: String,
        complete: bool,
        proof: ClaimProof,
    },
    /// `None`: a bare `repair-claim-released:`, which ends every earlier claim
    /// (as `repair_preclaim.py` reads it).
    Release { owner: Option<String> },
    Take {
        owner: String,
        from: String,
        proof: ClaimProof,
    },
}

/// The proof marker carried by a claim comment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ClaimProof {
    Missing,
    Digest(String),
    Invalid,
}

const PROOF_PREFIX: &str = "<!-- repair-claim-proof:";

/// Read the one proof marker belonging to a claim comment.
pub(crate) fn claim_proof(body: &str) -> ClaimProof {
    let markers: Vec<&str> = body
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("<!--") && line.contains("repair-claim-proof"))
        .collect();
    let [marker] = markers.as_slice() else {
        return if markers.is_empty() {
            ClaimProof::Missing
        } else {
            ClaimProof::Invalid
        };
    };
    let Some(digest) = marker
        .strip_prefix(PROOF_PREFIX)
        .and_then(|text| text.strip_suffix(" -->"))
        .and_then(|text| text.trim().strip_prefix("sha256:"))
    else {
        return ClaimProof::Invalid;
    };
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        ClaimProof::Invalid
    } else {
        ClaimProof::Digest(digest.to_ascii_lowercase())
    }
}

/// The claim acts in `body`, one per line at most, in line order.
pub(crate) fn claim_acts(body: &str) -> Vec<ClaimAct> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(concat!(
            r"^[ \t]*(?:",
            r"repair-claim:[ \t]*(\S+)(?:[ \t]+\([^)]*\))?[ \t]+until[ \t]+",
            r"(\d{4}-\d\d-\d\d[T ]\d\d:\d\d(?::\d\d(?:\.\d+)?)?(?:[ \t]*(?:Z|UTC|[+-]\d\d:\d\d))?\.?|\S+)",
            r"|repair-claim-released:[ \t]*(\S+)?",
            r"|repair-claim-taken:[ \t]*(\S+)[ \t]+from[ \t]+(\S+)",
            r"|pending-head:[ \t]*(\S+)[ \t]+([0-9a-fA-F]{40})[ \t]+until[ \t]+",
            r"(\d{4}-\d\d-\d\dT\d\d:\d\d(?::\d\d(?:\.\d+)?)?Z)[ \t]+",
            r"reason=(needs-host|needs-receipt)[ \t]+gate=(\S(?:.*\S)?)$",
            r")",
        ))
        .expect("regex")
    });
    body.lines()
        .filter_map(|line| {
            let found = re.captures(line)?;
            let group = |index: usize| found.get(index).map(|m| m.as_str().to_owned());
            if let Some(owner) = group(6) {
                let until = group(8)?;
                if !crate::claim_fence::claim_owner_ok(&owner) || claim_expiry(&until).is_none() {
                    return None;
                }
                return Some(ClaimAct::Pending {
                    owner,
                    head: group(7)?,
                    until,
                    reason: group(9)?,
                    gate: group(10)?,
                    complete: true,
                    proof: claim_proof(body),
                });
            }
            if let (Some(owner), Some(until)) = (group(1), group(2)) {
                let complete = found
                    .get(0)
                    .is_some_and(|matched| line[matched.end()..].trim().is_empty());
                Some(ClaimAct::Claim {
                    owner,
                    until,
                    complete,
                    proof: claim_proof(body),
                })
            } else if let Some(owner) = group(4) {
                Some(ClaimAct::Take {
                    owner,
                    from: group(5)?,
                    proof: claim_proof(body),
                })
            } else {
                Some(ClaimAct::Release { owner: group(3) })
            }
        })
        .collect()
}

/// A claim someone holds: posted, and neither released nor taken since.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct HeldClaim {
    pub(crate) owner: String,
    pub(crate) until: String,
    pub(crate) pending_head: Option<String>,
    pub(crate) pending_reason: Option<String>,
    pub(crate) pending_gate: Option<String>,
    /// The pull request head the pending commit was made on, when the comment says so.
    pub(crate) pending_base: Option<String>,
    /// The comment that put the claim in this owner's hands.
    pub(crate) comment_id: u64,
    /// Whether the current holder posted a whole claim line with no trailing text.
    pub(crate) direct: bool,
    /// When the claim itself was posted (a take keeps the original time).
    pub(crate) claimed_at: String,
    /// Order of the act that put it in these hands, oldest first.
    pub(crate) seq: usize,
    /// Identity marker written by ghapp on the comment, when present.
    pub(crate) identity: Option<ClaimIdentity>,
    pub(crate) proof: ClaimProof,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ClaimIdentity {
    pub(crate) agent: String,
    pub(crate) session: String,
    pub(crate) host: String,
    pub(crate) provider: String,
}

/// A value in an identity marker: the characters ghapp's stamper writes.
fn identity_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:@/-".contains(&b))
}

/// `agent=<a> session=<s> host=<h> provider=<p>`, exactly those four keys in
/// that order, each a plain token. Anything else (a repeated, missing,
/// reordered or extra key, or a value with other characters) names no one.
pub(crate) fn parse_identity_fields(fields: &str) -> Option<ClaimIdentity> {
    let mut parts = fields.split(' ');
    let mut take = |key: &str| -> Option<String> {
        let value = parts.next()?.strip_prefix(key)?.strip_prefix('=')?;
        identity_token(value).then(|| value.to_owned())
    };
    let identity = ClaimIdentity {
        agent: take("agent")?,
        session: take("session")?,
        host: take("host")?,
        provider: take("provider")?,
    };
    parts.next().is_none().then_some(identity)
}

/// The Apps the fleet posts claim comments as. Another App with access to
/// the repository can post a marker naming any session, so only these count.
const FLEET_APP_LOGINS: [&str; 2] = ["shipyard-local[bot]", "shipyard-review[bot]"];

const IDENTITY_OPEN: &str = "<!-- shipyard-identity: ";

/// The identity ghapp stamped on a comment. Only the canonical marker on a
/// line of its own counts, exactly once, and never on an edited comment: an
/// edit keeps the author, so the marker may be anyone's text. Everything else
/// is unknown (`None`).
fn claim_identity(comment: &ClaimComment<'_>) -> Option<ClaimIdentity> {
    // REST timestamps have one-second resolution, so an unedited-looking
    // comment may still have been edited in the second it was posted: the
    // marker is the comment's own text, never proof, and the caller labels
    // it so. A comment whose poster is not a known bot names no one.
    if comment.edited || !comment.fleet_bot {
        return None;
    }
    let mut markers = comment.body.lines().filter(|line| {
        line.trim_start().strip_prefix("<!--").is_some_and(|text| {
            text.trim_start()
                .to_ascii_lowercase()
                .starts_with("shipyard-identity:")
        })
    });
    let line = markers.next()?;
    if markers.next().is_some() {
        return None;
    }
    let fields = line.strip_prefix(IDENTITY_OPEN)?.strip_suffix(" -->")?;
    parse_identity_fields(fields)
}

/// A held claim that is live at the time asked about.
pub(crate) type LiveClaim = HeldClaim;

impl HeldClaim {
    /// When the claim ends. An unreadable time ends `unreadable` after the
    /// claim was posted, or never (`None`).
    pub(crate) fn expires(&self, unreadable: Option<Duration>) -> Option<DateTime<Utc>> {
        claim_expiry(&self.until).or_else(|| {
            let posted = DateTime::parse_from_rfc3339(&self.claimed_at).ok()?;
            Some(posted.with_timezone(&Utc) + unreadable?)
        })
    }

    pub(crate) fn live_at(&self, now: DateTime<Utc>, unreadable: Option<Duration>) -> bool {
        self.expires(unreadable).is_none_or(|until| until > now)
    }
}

/// What `shipyard claim keep` writes before the head a kept repair was made on.
pub(crate) const MADE_ON: &str = "It was made on head ";

fn made_on(body: &str) -> Option<String> {
    let (_, rest) = body.rsplit_once(MADE_ON)?;
    let head = rest.get(..40)?;
    head.bytes()
        .all(|byte| byte.is_ascii_hexdigit())
        .then(|| head.to_ascii_lowercase())
}

/// The pending commit to report at the current PR head.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub(crate) struct PendingHead {
    pub(crate) owner: String,
    pub(crate) head: String,
    pub(crate) until: String,
    claimed_at: String,
    pub(crate) live: bool,
    #[serde(default)]
    pub(crate) reason: String,
    #[serde(default)]
    pub(crate) gate: String,
    /// The head it was made on, when that is no longer the PR head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) overtaken_base: Option<String>,
}

impl PendingHead {
    pub(crate) fn waiting(&self, now: DateTime<Utc>) -> String {
        let age = DateTime::parse_from_rfc3339(&self.claimed_at).map_or_else(
            |_| "age unknown".to_owned(),
            |at| {
                format!(
                    "age {}m",
                    (now - at.with_timezone(&Utc)).num_minutes().max(0)
                )
            },
        );
        format!(
            "Waiting for capacity. {} owns pending head {} until {} ({age}).",
            self.owner, self.head, self.until
        )
    }

    /// What the next repairer does with a commit nobody holds any more.
    pub(crate) fn recovery(&self, pr: u64) -> String {
        let head = &self.head;
        if let Some(base) = &self.overtaken_base {
            return format!(
                "Kept repair {head} was made on {base}, which is no longer the PR head. \
                 Claim the PR and start from the current head; do not push the kept commit as it is."
            );
        }
        let blocker = if self.reason.is_empty() {
            String::new()
        } else {
            format!(" Blocker: {} ({}).", self.reason, self.gate)
        };
        if self.owner == crate::kept_repair::OWNER {
            return format!(
                "Finished repair {head} is kept and not pushed.{blocker} Claim the PR, then run \
                 `shipyard claim resume --pr {pr}` in its worktree, on the host where \
                 `shipyard claim kept --pr {pr}` lists it, before starting a new repair."
            );
        }
        format!(
            "The claim on pending head {head} expired.{blocker} Claim the PR and recover that commit before starting a new repair."
        )
    }
}

pub(crate) fn pending_head(
    claims: &[HeldClaim],
    head: &str,
    now: DateTime<Utc>,
) -> Option<PendingHead> {
    let mut candidates = claims.iter().rev().filter(|claim| {
        claim
            .pending_head
            .as_ref()
            .is_some_and(|pending| !pending.eq_ignore_ascii_case(head))
    });
    let live = candidates.clone().find(|claim| claim.live_at(now, None));
    if live.is_none()
        && claims
            .iter()
            .any(|claim| claim.pending_head.is_none() && claim.live_at(now, None))
    {
        return None;
    }
    let claim = live.or_else(|| candidates.next())?;
    Some(PendingHead {
        owner: claim.owner.clone(),
        head: claim.pending_head.clone()?,
        until: claim.until.clone(),
        claimed_at: claim.claimed_at.clone(),
        live: live.is_some(),
        reason: claim.pending_reason.clone().unwrap_or_default(),
        gate: claim.pending_gate.clone().unwrap_or_default(),
        overtaken_base: claim
            .pending_base
            .clone()
            .filter(|base| !base.eq_ignore_ascii_case(head)),
    })
}

/// One trusted comment, as the claim fold reads it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ClaimComment<'a> {
    pub(crate) id: u64,
    /// GitHub's `created_at` (RFC 3339, UTC), which orders the comments.
    pub(crate) at: &'a str,
    pub(crate) body: &'a str,
    /// The comment was edited after it was posted. A token with
    /// `pull-requests: write` can edit a comment and keep its author, so an
    /// edited comment's identity marker is not the original author's word.
    pub(crate) edited: bool,
    /// The record names the posting principal and it is a bot account
    /// (`type` Bot and one of [`FLEET_APP_LOGINS`]). A marker on a comment whose
    /// poster is unknown, or is a user, is only text.
    pub(crate) fleet_bot: bool,
}

/// The claims held after trusted comments in any order, expired or not.
///
/// Comments are read oldest first (stable for equal times). A
/// `repair-claim-released: <owner>` ends that owner's earlier claim, and a
/// bare `repair-claim-released:` every earlier claim; a
/// `repair-claim-taken: <new> from <old>` moves the old owner's earlier claim,
/// with its expiry, to the new owner. A claim posted after either is held
/// again.
pub(crate) fn held_claims(comments: &[ClaimComment<'_>]) -> Vec<HeldClaim> {
    let mut ordered: Vec<&ClaimComment<'_>> = comments.iter().collect();
    ordered.sort_by(|left, right| left.at.cmp(right.at));
    let mut held: BTreeMap<String, HeldClaim> = BTreeMap::new();
    let mut seq = 0;
    for comment in ordered {
        let at = DateTime::parse_from_rfc3339(comment.at)
            .ok()
            .map(|time| time.with_timezone(&Utc));
        for act in claim_acts(comment.body) {
            seq += 1;
            match act {
                ClaimAct::Claim {
                    owner,
                    until,
                    complete,
                    proof,
                } => {
                    let proof = successor_proof(&held, &owner, at, proof);
                    held.insert(
                        owner.clone(),
                        HeldClaim {
                            owner,
                            until,
                            pending_head: None,
                            pending_reason: None,
                            pending_gate: None,
                            pending_base: None,
                            comment_id: comment.id,
                            direct: complete,
                            claimed_at: comment.at.to_owned(),
                            seq,
                            identity: claim_identity(comment),
                            proof,
                        },
                    );
                }
                ClaimAct::Pending {
                    owner,
                    head,
                    until,
                    reason,
                    gate,
                    complete,
                    proof,
                } => {
                    let proof = successor_proof(&held, &owner, at, proof);
                    held.insert(
                        owner.clone(),
                        HeldClaim {
                            owner,
                            until,
                            pending_head: Some(head),
                            pending_reason: Some(reason),
                            pending_gate: Some(gate),
                            pending_base: made_on(comment.body),
                            comment_id: comment.id,
                            direct: complete,
                            claimed_at: comment.at.to_owned(),
                            seq,
                            identity: claim_identity(comment),
                            proof,
                        },
                    );
                }
                ClaimAct::Release { owner: Some(owner) } => {
                    held.remove(&owner);
                }
                ClaimAct::Release { owner: None } => held.clear(),
                ClaimAct::Take { owner, from, proof } => {
                    let proof = successor_proof(&held, &owner, at, proof);
                    if let Some(taken) = held.remove(&from) {
                        held.insert(
                            owner.clone(),
                            HeldClaim {
                                owner,
                                comment_id: comment.id,
                                direct: false,
                                seq,
                                identity: claim_identity(comment),
                                proof,
                                ..taken
                            },
                        );
                    }
                }
            }
        }
    }
    let mut held: Vec<HeldClaim> = held.into_values().collect();
    held.sort_by_key(|claim| claim.seq);
    held
}

fn successor_proof(
    held: &BTreeMap<String, HeldClaim>,
    owner: &str,
    at: Option<DateTime<Utc>>,
    proof: ClaimProof,
) -> ClaimProof {
    if proof != ClaimProof::Missing {
        return proof;
    }
    held.get(owner)
        .filter(|earlier| {
            at.is_some_and(|time| {
                earlier.live_at(
                    time,
                    Some(Duration::hours(
                        crate::claim_fence::UNREADABLE_TIME_LIFETIME_HOURS,
                    )),
                )
            })
        })
        .map_or(ClaimProof::Missing, |earlier| earlier.proof.clone())
}

/// The claims held in comment records shaped as `shipyard advance` reads
/// them (`id`, `type`, `association`, `at`, `body`). Only a trusted author's
/// comment counts: a repository owner, member or collaborator, or a bot (the
/// fleet's lanes post through its App).
pub(crate) fn held_claims_in_records(comments: &[serde_json::Value]) -> Vec<HeldClaim> {
    let trusted: Vec<ClaimComment<'_>> = comments
        .iter()
        .filter(|comment| trusted_record(comment))
        .map(|comment| ClaimComment {
            id: comment
                .get("id")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
            at: comment
                .get("at")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(""),
            body: comment
                .get("body")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(""),
            edited: comment
                .get("edited")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true),
            fleet_bot: comment.get("type").and_then(serde_json::Value::as_str) == Some("Bot")
                && comment
                    .get("login")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|login| FLEET_APP_LOGINS.contains(&login)),
        })
        .collect();
    held_claims(&trusted)
}

/// [`held_claims_in_records`] live at `now`, an unreadable time live.
pub(crate) fn live_claims_in_records(
    comments: &[serde_json::Value],
    now: DateTime<Utc>,
) -> Vec<LiveClaim> {
    held_claims_in_records(comments)
        .into_iter()
        .filter(|claim| claim.live_at(now, None))
        .collect()
}

fn trusted_record(comment: &serde_json::Value) -> bool {
    comment
        .get("association")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|association| {
            crate::head_approval::TRUSTED_ASSOCIATIONS.contains(&association)
        })
        || comment.get("type").and_then(serde_json::Value::as_str) == Some("Bot")
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn at(minutes: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 11, 12, minutes, 0)
            .single()
            .expect("timestamp")
    }

    fn key() -> ClaimKey {
        ClaimKey {
            repo: "danielraffel/Shipyard".to_owned(),
            pr: 1234,
            head_sha: "a".repeat(40),
            kind: "repair".to_owned(),
        }
    }

    #[test]
    fn a_duplicate_live_claim_is_refused() {
        let mut registry = ClaimRegistry::new(Duration::minutes(10));
        let first = registry
            .acquire(key(), "m5s-lead", at(0))
            .expect("first claim");
        let duplicate = registry.acquire(key(), "orchestrator-job", at(1));
        assert_eq!(
            duplicate,
            Err(ClaimError::AlreadyClaimed {
                holder: first.holder,
                expires_at: at(10),
            })
        );
    }

    #[test]
    fn an_expired_claim_can_be_reclaimed() {
        let mut registry = ClaimRegistry::new(Duration::minutes(10));
        let first = registry
            .acquire(key(), "m5s-lead", at(0))
            .expect("first claim");
        let reclaimed = registry
            .acquire(key(), "orchestrator-job", at(10))
            .expect("expired claim is reclaimable");
        assert_ne!(reclaimed.token, first.token);
        assert_eq!(reclaimed.holder, "orchestrator-job");
    }

    #[test]
    fn final_push_requires_live_token_exact_head_and_gates() {
        let mut registry = ClaimRegistry::new(Duration::minutes(10));
        let key = key();
        let lease = registry.acquire(key.clone(), "lead", at(0)).expect("claim");
        assert_eq!(
            registry.verify_push(&key, "other-token", &key.head_sha, true, at(1)),
            Err(ClaimError::TokenMismatch)
        );
        assert_eq!(
            registry.verify_push(&key, &lease.token, &"b".repeat(40), true, at(1)),
            Err(ClaimError::HeadMismatch)
        );
        assert_eq!(
            registry.verify_push(&key, &lease.token, &key.head_sha, false, at(1)),
            Err(ClaimError::GatesMissing)
        );
        registry
            .verify_push(&key, &lease.token, &key.head_sha, true, at(1))
            .expect("all push preconditions hold");
    }

    #[test]
    fn the_claim_grammar_reads_a_note_and_a_minute_time() {
        let body =
            "context\nrepair-claim: team-lead (repair-462-allowlist) until 2026-11-16T22:00Z\n";
        assert_eq!(
            claim_lines(body),
            vec![ClaimLine {
                owner: "team-lead".to_owned(),
                until: "2026-11-16T22:00Z".to_owned(),
            }]
        );
        assert_eq!(
            claim_expiry("2026-11-16T22:00Z"),
            Utc.with_ymd_and_hms(2026, 11, 16, 22, 0, 0).single()
        );
        assert_eq!(claim_expiry("tonight"), None);
        assert!(claim_lines("repair-claim-released: team-lead").is_empty());
        assert!(
            claim_lines("see repair-claim: x until y").is_empty(),
            "line start only"
        );
    }

    /// Each real spelling, with the owner and expiry fleet-handbook's
    /// `repair_preclaim.py` (origin/main) reads from it, computed by running
    /// its `CLAIM` and `epoch`. `None` where preclaim does not match.
    #[test]
    fn every_spelling_reads_as_repair_preclaim_reads_it() {
        let cases: [(&str, Option<&str>, &str, Option<&str>); 8] = [
            // Generous-Corp/vellum#462 verbatim; preclaim misses the note.
            (
                "repair-claim: team-lead (repair-462-allowlist) until 2026-11-16T22:00Z",
                None,
                "team-lead",
                Some("2026-11-16T22:00:00+00:00"),
            ),
            // fleet-pass.sh's own form, and preclaim's test FAR.
            (
                "repair-claim: repair-lane/repair-2 until 2099-01-01T00:00Z",
                Some("2099-01-01T00:00:00+00:00"),
                "repair-lane/repair-2",
                Some("2099-01-01T00:00:00+00:00"),
            ),
            (
                "repair-claim: repair-lane/repair-2 until 2026-11-16 22:00Z",
                Some("2026-11-16T22:00:00+00:00"),
                "repair-lane/repair-2",
                Some("2026-11-16T22:00:00+00:00"),
            ),
            (
                "repair-claim: repair-lane/repair-2 until 2026-11-16T22:00 UTC",
                Some("2026-11-16T22:00:00+00:00"),
                "repair-lane/repair-2",
                Some("2026-11-16T22:00:00+00:00"),
            ),
            (
                "repair-claim: repair-lane/repair-2 until 2026-11-16T22:00UTC",
                Some("2026-11-16T22:00:00+00:00"),
                "repair-lane/repair-2",
                Some("2026-11-16T22:00:00+00:00"),
            ),
            (
                "repair-claim: repair-lane/repair-2 until 2026-11-16T22:00:30Z",
                Some("2026-11-16T22:00:30+00:00"),
                "repair-lane/repair-2",
                Some("2026-11-16T22:00:30+00:00"),
            ),
            (
                "repair-claim: repair-lane/repair-2 until 2026-11-16T22:00Z.",
                Some("2026-11-16T22:00:00+00:00"),
                "repair-lane/repair-2",
                Some("2026-11-16T22:00:00+00:00"),
            ),
            // No zone: read as UTC here; preclaim does not match it.
            (
                "repair-claim: repair-lane/repair-2 until 2026-11-16T22:00",
                None,
                "repair-lane/repair-2",
                Some("2026-11-16T22:00:00+00:00"),
            ),
        ];
        for (line, preclaim, owner, ours) in cases {
            let found = claim_lines(line);
            assert_eq!(found.len(), 1, "{line}");
            assert_eq!(found[0].owner, owner, "{line}");
            let expiry = claim_expiry(&found[0].until).map(|time| time.to_rfc3339());
            assert_eq!(expiry.as_deref(), ours, "{line}");
            if let Some(preclaim) = preclaim {
                assert_eq!(
                    expiry.as_deref(),
                    Some(preclaim),
                    "differs from preclaim: {line}"
                );
            }
        }
    }

    #[test]
    fn a_claim_keeps_the_ghapp_identity_marker() {
        let comments = [ClaimComment {
            id: 17,
            at: "2026-12-05T20:00:00Z",
            body: "<!-- shipyard-identity: agent=lane-a session=s-1 host=m5 provider=codex -->\nrepair-claim: lane-a until 2099-01-01T00:00Z",
            edited: false,
            fleet_bot: true,
        }];
        let claims = held_claims(&comments);
        assert_eq!(
            claims[0].identity,
            Some(ClaimIdentity {
                agent: "lane-a".to_owned(),
                session: "s-1".to_owned(),
                host: "m5".to_owned(),
                provider: "codex".to_owned(),
            })
        );
    }

    #[test]
    fn ordinary_prose_does_not_count_as_an_identity_marker() {
        let comment = ClaimComment {
            id: 17,
            at: "2026-12-05T20:00:00Z",
            body: "<!-- shipyard-identity: agent=a session=s host=h provider=p -->\nrepair-claim: a until 2099-01-01T00:00Z\nThe shipyard-identity marker belongs above the claim.",
            edited: false,
            fleet_bot: true,
        };
        assert!(claim_identity(&comment).is_some());
    }

    #[test]
    fn identity_accepts_long_tokens_supported_by_the_stamper() {
        let session = "s".repeat(129);
        let fields = format!("agent=a session={session} host=h provider=p");
        assert_eq!(parse_identity_fields(&fields).unwrap().session, session);
    }

    #[test]
    fn a_marker_with_a_repeated_key_names_no_identity() {
        for marker in [
            "<!-- shipyard-identity: agent=a session=s host=h provider=p provider=victim -->",
            "<!-- shipyard-identity: agent=a agent=victim session=s host=h provider=p -->",
        ] {
            let body = format!("{marker}\nrepair-claim: a until 2099-01-01T00:00Z");
            let comments = [ClaimComment {
                id: 18,
                at: "2026-12-05T20:00:00Z",
                body: &body,
                edited: false,
                fleet_bot: true,
            }];
            assert_eq!(held_claims(&comments)[0].identity, None, "{marker}");
        }
    }

    #[test]
    fn identity_is_unknown_for_malformed_edited_or_repeated_markers() {
        let good = "<!-- shipyard-identity: agent=a session=s host=h provider=p -->";
        let claim = "repair-claim: a until 2099-01-01T00:00Z";
        let cases = [
            // Malformed: a missing key, a reordered key, an extra key, a bad value.
            (
                "<!-- shipyard-identity: agent=a session=s host=h -->".to_owned(),
                false,
            ),
            (
                "<!-- shipyard-identity: session=s agent=a host=h provider=p -->".to_owned(),
                false,
            ),
            (
                "<!-- shipyard-identity: agent=a session=s host=h provider=p x=y -->".to_owned(),
                false,
            ),
            (
                "<!-- shipyard-identity: agent=a b session=s host=h provider=p -->".to_owned(),
                false,
            ),
            (
                "<!-- shipyard-identity: agent=a session=s host=h provider=p>x -->".to_owned(),
                false,
            ),
            // Edited: the author is not necessarily who wrote the marker.
            (good.to_owned(), true),
            // Two markers, even when one is canonical.
            (
                format!("{good}\n<!-- shipyard-identity: agent=v session=s host=h provider=p -->"),
                false,
            ),
            // Not on a line of its own.
            (format!("quoted: {good}"), false),
        ];
        for (marker, edited) in cases {
            let body = format!("{marker}\n{claim}");
            let comments = [ClaimComment {
                id: 19,
                at: "2026-12-05T20:00:00Z",
                body: &body,
                edited,
                fleet_bot: true,
            }];
            assert_eq!(
                held_claims(&comments)[0].identity,
                None,
                "{marker} edited={edited}"
            );
        }
        let body = format!("{good}\n{claim}");
        let comments = [ClaimComment {
            id: 20,
            at: "2026-12-05T20:00:00Z",
            body: &body,
            edited: false,
            fleet_bot: true,
        }];
        assert!(held_claims(&comments)[0].identity.is_some());
    }

    #[test]
    fn identity_needs_a_known_bot_poster() {
        let marker = "<!-- shipyard-identity: agent=a session=s host=h provider=p -->";
        let body = format!("{marker}\nrepair-claim: a until 2099-01-01T00:00Z");
        let record = |kind: Option<&str>, login: Option<&str>| {
            let mut value = serde_json::json!({
                "id": 1, "association": "NONE", "at": "2026-12-05T20:00:00Z",
                "edited": false, "body": body,
            });
            if let Some(kind) = kind {
                value["type"] = kind.into();
            }
            if let Some(login) = login {
                value["login"] = login.into();
            }
            value
        };
        // Missing metadata, a user, and a bot-shaped login on a user all
        // name no one; so does a record with no login at all.
        for value in [
            record(Some("Bot"), None),
            record(Some("User"), Some("fleet[bot]")),
            record(Some("Bot"), Some("[bot]")),
            record(Some("Bot"), Some("mallory")),
            record(Some("Bot"), Some("another-app[bot]")),
        ] {
            let mut value = value;
            // Trusted by association so the claim itself still counts.
            value["association"] = "OWNER".into();
            assert_eq!(
                held_claims_in_records(&[value.clone()])[0].identity,
                None,
                "{value}"
            );
        }
        // Same-second timestamps (edited=false) from a fleet bot still read
        // as unverified marker text: the identity is returned for the
        // caller to label, never presented as proof.
        assert!(
            held_claims_in_records(&[record(Some("Bot"), Some("shipyard-local[bot]"))])[0]
                .identity
                .is_some()
        );
    }

    #[test]
    fn pending_head_parses_and_expires() {
        let body = "pending-head: lane-a 0123456789abcdef0123456789abcdef01234567 until 2099-01-01T00:00Z reason=needs-host gate=macos host";
        let acts = claim_acts(body);
        assert_eq!(acts.len(), 1);
        match &acts[0] {
            ClaimAct::Pending {
                owner,
                head,
                reason,
                gate,
                ..
            } => {
                assert_eq!(owner, "lane-a");
                assert_eq!(head.len(), 40);
                assert_eq!(reason, "needs-host");
                assert_eq!(gate, "macos host");
            }
            _ => panic!("pending"),
        }
        assert!(
            claim_acts(
                "pending-head: lane-a badsha until 2099-01-01T00:00Z reason=needs-host gate=x"
            )
            .is_empty()
        );
        for malformed in [
            body.replace("2099-01-01", "2099-02-30"),
            body.replace("lane-a", "lane;a"),
            body.replace("needs-host", "other"),
            body.replace("macos host", ""),
        ] {
            assert!(claim_acts(&malformed).is_empty(), "{malformed}");
        }
        let comments = vec![ClaimComment {
            id: 1,
            at: "2026-01-01T00:00:00Z",
            body: "pending-head: lane-a 0123456789abcdef0123456789abcdef01234567 until 2020-01-01T00:00Z reason=needs-host gate=x",
            edited: false,
            fleet_bot: true,
        }];
        assert!(!held_claims(&comments)[0].live_at(Utc::now(), None));
    }

    #[test]
    fn a_later_unproved_act_keeps_only_a_still_live_same_owner_proof() {
        let digest = "a".repeat(64);
        let first = format!(
            "repair-claim: lane-a until 2026-11-11T12:10:00Z\n<!-- repair-claim-proof: sha256:{digest} -->"
        );
        let pending = "pending-head: lane-a 0123456789abcdef0123456789abcdef01234567 until 2026-11-11T12:20:00Z reason=needs-host gate=macos";
        let comment = |id, at, body| ClaimComment {
            id,
            at,
            body,
            edited: false,
            fleet_bot: true,
        };
        for later in ["repair-claim: lane-a until 2026-11-11T12:20:00Z", pending] {
            let comments = [
                comment(1, "2026-11-11T12:00:00Z", &first),
                comment(2, "2026-11-11T12:05:00Z", later),
            ];
            assert_eq!(
                held_claims(&comments)[0].proof,
                ClaimProof::Digest(digest.clone())
            );
            let expired = [
                comment(1, "2026-11-11T12:00:00Z", &first),
                comment(2, "2026-11-11T12:10:00Z", later),
            ];
            assert_eq!(held_claims(&expired)[0].proof, ClaimProof::Missing);
        }
        for interruption in [
            "repair-claim-released: lane-a",
            "repair-claim-taken: lane-b from lane-a reason=gone",
        ] {
            let comments = [
                comment(1, "2026-11-11T12:00:00Z", &first),
                comment(2, "2026-11-11T12:03:00Z", interruption),
                comment(
                    3,
                    "2026-11-11T12:05:00Z",
                    "repair-claim: lane-a until 2026-11-11T12:20:00Z",
                ),
            ];
            assert_eq!(
                held_claims(&comments)
                    .iter()
                    .find(|c| c.owner == "lane-a")
                    .unwrap()
                    .proof,
                ClaimProof::Missing
            );
        }
        let comments = [
            comment(1, "2026-11-11T12:00:00Z", &first),
            comment(
                2,
                "2026-11-11T12:01:00Z",
                "repair-claim: lane-b until 2026-11-11T12:20:00Z",
            ),
            comment(
                3,
                "2026-11-11T12:05:00Z",
                "repair-claim-taken: lane-a from lane-b reason=gone",
            ),
        ];
        assert_eq!(held_claims(&comments)[0].proof, ClaimProof::Digest(digest));
        let unreadable = format!(
            "repair-claim: lane-a until someday\n<!-- repair-claim-proof: sha256:{} -->",
            "a".repeat(64)
        );
        let comments = [
            comment(1, "2026-11-11T12:00:00Z", &unreadable),
            comment(
                2,
                "2026-11-11T16:00:00Z",
                "repair-claim: lane-a until 2026-11-11T20:00:00Z",
            ),
        ];
        assert_eq!(held_claims(&comments)[0].proof, ClaimProof::Missing);
    }
}
