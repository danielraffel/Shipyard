//! Arm native auto-merge only on a head a reviewer approved.
//!
//! ## Why arming belongs to approval
//!
//! Arming is the decision to land. Shipyard arms from three places — when a
//! pull request is opened or re-shipped, after its own validation, and in the
//! merge steward's backstop — and each of them used to arm whatever head was
//! current. A pull request whose branch is rebased and force-pushed therefore
//! came back armed seconds after every push, so the queue spent a full gate on
//! each head before anyone had looked at it, and a pull request opened unarmed
//! was armed by the next re-ship. Approval is a fact about one exact head, so
//! the check lives at the arming boundary rather than in any one caller.
//!
//! ## The setting
//!
//! `[auto_merge] arm_requires_head_approval = true` in the repository's
//! `.shipyard/config.toml` turns the check on. It is off by default, so a
//! repository that wants arming as a durability backstop keeps it. The setting
//! and the reviewer allowlist are read from the protected base branch through
//! the GitHub API, never from the head being armed: a branch must not be able
//! to switch off its own gate or list itself as a reviewer.
//!
//! ## What counts as approval
//!
//! * A pull-request review in state `APPROVED` whose `commit_id` is the head,
//!   from a configured reviewer identity.
//! * A final-line `verdict: APPROVE head:<sha>` or `reviewed:<sha>` comment
//!   from a configured reviewer identity. The sha is always the full head.
//!   `verdict: HOLD head:<sha>` and a matching `REQUEST_CHANGES` review block,
//!   and a counting HOLD is final for its head: no APPROVE naming that head,
//!   from any reviewer, posted before or after it, counts (reported as
//!   `excluded_approval:head held by <signer> at <id>`). Only a new head (a
//!   push) can be approved, and an approval does not carry from a held head.
//!
//! Bot status alone is not a rejection: the dedicated review App is configured
//! as a reviewer. The fleet author App and the PR author cannot approve their
//! own head.
//!
//! ## Repositories that require review by default
//!
//! Unless the host opted out ([`host_review_default`]: a
//! `review-before-arm.opt-out` file in the guards directory, the only way
//! off), [`REVIEW_REQUIRED_REPOS`] require a verdict naming the exact head
//! even when their base config is silent. A config that sets
//! `arm_requires_head_approval` itself still decides.
//!
//! An approval does not count for the agent that posted it: `ghapp` stamps
//! verdict comments with `<!-- session: <host>/<session> -->`, plus
//! `agent: <id>` when [`AGENT_ENV`] is set, and a marker approval stamped
//! with this process's agent id is [`HeadGate::SelfApproved`]. The session
//! alone never refuses: every agent of one Claude Code team shares
//! `CLAUDE_CODE_SESSION_ID`, so it cannot tell the reviewer from the agent
//! that arms. Unstamped verdicts, and either side without an agent id,
//! count as before.
//!
//! A base that lists `[auto_merge] reviewer_stamp_sessions` (globs such as
//! `fleet-pass-reviewer-*`) counts an App APPROVE only when its stamped
//! session matches one: a reviewer run's session id is minted for that run,
//! while a `reviewer:` line or an agent id is text any lane can write
//! (pulp#11407). A HOLD never needs a listed session.
//!
//! With no reviewer listed, such a repository counts an approval only from
//! the fleet App (`shipyard-local`, which every agent posts as through
//! `ghapp`), or from a human account the base lists in `[auto_merge]
//! human_reviewers` (empty by default) whose `author_association` is `OWNER`,
//! `MEMBER` or `COLLABORATOR`. A human approval outside that list does not
//! count, because any agent holding the owner's own `gh` login could post one;
//! each one excluded is reported (`excluded_human_approval:<login>`). A HOLD
//! from such an account still counts: it can only stop a landing. Never from
//! other accounts, because the repositories are public, and never from a
//! distinguishable pull-request author. Listing `reviewer_identities` restores
//! the strict rule above. The queue-arm guard
//! (`scripts/ghapp_queue_arm_guard.py`) applies the same rule to every arm
//! and direct merge that goes through `ghapp`.
//!
//! ## Merge-only updates
//!
//! Updating an approved head with its base makes a new head no verdict names.
//! The approval carries to it ([`Approval::Carried`]) only when every commit
//! on the first-parent chain back to the approved head is a two-parent merge
//! whose merged parent is on the base, the PR diffs have the same
//! `git patch-id --stable`, and the blob or clean merge-tree proof passes.
//! Binary changes require a new verdict. The carry receipt records the SHA-256
//! digest of each PR diff for audit.
//!
//! ## Ejections
//!
//! The merge queue records why it removed each entry. After
//! [`EJECTION_CAP`] removals of the same head, the head is not armed again
//! until it carries an approval newer than the last removal. A new head starts
//! its own count. Removals are read from the merge-queue query's
//! `timelineItems(last:100)` window, so a head with more than 100 later events
//! can be under-counted; that errs lenient, because an approval is still
//! required.
//!
//! ## Base changes
//!
//! An approval counts only for the base it was given against
//! ([`base_change`]). An APPROVE posted at or before the pull request's
//! latest base change is left out of the decision, so a child retargeted from
//! its closed parent to the default branch cannot land the parent's commits
//! on its old approval; the steward reports `approval_void:base_changed`.

use chrono::{DateTime, Utc};
use regex::Regex;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

pub mod base_change;
mod blocker;
pub mod guard;
pub mod mirror;
mod rebase;
pub mod review_base;
pub mod trusted_signal;

pub use base_change::BaseChange;
pub use blocker::ApprovalBlocker;
pub(crate) use blocker::HoldEvidence;
pub use rebase::{
    CarryRecord, REBASE_CARRY_ENV, REBASE_CARRY_FILE, REBASE_CARRY_LOG, patch_id, rebase_carry,
    rebase_carry_enabled,
};

/// Config table holding the settings this module reads.
pub const CONFIG_TABLE: &str = "auto_merge";
/// Key turning the check on.
pub const REQUIRED_KEY: &str = "arm_requires_head_approval";
/// `[auto_merge]` key enabling approval carry across clean base merges.
pub const MERGE_CARRY_KEY: &str = "merge_carry";
/// Key listing logins whose `reviewed:<sha>` comments count as approval.
pub const REVIEWERS_KEY: &str = "reviewer_logins";
/// Base-branch data switch that enables fleet review for this repository.
/// Unlike the compiled compatibility floor, this is read from the protected
/// base and therefore cannot be granted by the pull request being evaluated.
pub const FLEET_REVIEW_REQUIRED_KEY: &str = "fleet_review_required";
/// New spelling for the configured reviewer identities.
pub const REVIEWER_IDENTITIES_KEY: &str = "reviewer_identities";
/// Human accounts whose approvals count when no reviewer is listed. Empty by
/// default: then only the fleet App's verdicts approve.
pub const HUMAN_REVIEWERS_KEY: &str = "human_reviewers";
/// Who may sign the fleet App's APPROVE, set by the protected base; it takes
/// precedence over a host's [`SIGNERS_FILE`].
pub const SIGNERS_KEY: &str = "reviewer_signers";
/// Base-config binding from a signer name to stamped `host agent:id` values.
pub const SIGNER_IDENTITIES_KEY: &str = "reviewer_signer_identities";
/// Base-config globs the `<session>` in an App APPROVE's `ghapp` stamp must
/// match, e.g. `["fleet-pass-reviewer-*"]`: only a reviewer run's own
/// session approves, never an author lane's (pulp#11407, where the authoring
/// session signed `reviewer: pulp-review` and the status counted it).
pub const STAMP_SESSIONS_KEY: &str = "reviewer_stamp_sessions";
/// `[auto_merge]` key replacing [`DEFAULT_CARRY_EXCLUDED_PATHS`].
pub const CARRY_EXCLUDED_KEY: &str = "carry_excluded_paths";
/// `[auto_merge]` key adding globs to the carry exclusions (the defaults, or
/// [`CARRY_EXCLUDED_KEY`]'s list when set).
pub const CARRY_EXCLUDED_EXTRA_KEY: &str = "carry_excluded_paths_extra";
/// `[auto_merge]` key re-including paths a default exclusion covers; never a
/// [`PROTECTED_CARRY_PATHS`] path ([`carry_allow_error`]).
pub const CARRY_EXCLUDED_ALLOW_KEY: &str = "carry_excluded_paths_allow";
/// Paths whose change means an approval never carries to a new head: a carry
/// must never be the way a workflow, the CI contract, the guards or
/// Shipyard's own arm code, or signing and release automation lands
/// unreviewed. The Python guard (`DEFAULT_CARRY_EXCLUDED_PATHS` in
/// `scripts/ghapp_queue_arm_guard.py`) holds the same list.
pub const DEFAULT_CARRY_EXCLUDED_PATHS: &[&str] = &[
    ".github/workflows/**",
    ".agents/contract.toml",
    ".shipyard/**",
    "tools/ci/**",
    "scripts/ghapp*",
    "src/head_approval*",
    "src/head_approval/**",
    "src/queue_arm_gate*",
    "src/auto_arm*",
    "src/auto_arm/**",
    "src/ghapp_guards*",
    "src/app/ship_cmd/auto_arm*",
    "src/app/merge_steward_cmd/native_arm*",
    "release-please-config.json",
    ".release-please-manifest.json",
    "**/*codesign*",
    "**/*notariz*",
    "**/*signing*",
];
/// Default exclusions that no [`CARRY_EXCLUDED_ALLOW_KEY`] entry re-includes:
/// workflows, the CI contract, the carry policy itself, the guards and
/// Shipyard's arm code, and signing. A `**/` name glob is enforced on every
/// match ([`carry_excluded`]) rather than when the allow list is read. The
/// Python guard's `PROTECTED_CARRY_PATHS` is the same.
pub const PROTECTED_CARRY_PATHS: &[&str] = &[
    ".github/workflows/**",
    ".agents/contract.toml",
    ".shipyard/config.toml",
    "tools/ci/**",
    "scripts/ghapp*",
    "src/head_approval*",
    "src/head_approval/**",
    "src/queue_arm_gate*",
    "src/auto_arm*",
    "src/auto_arm/**",
    "src/ghapp_guards*",
    "src/app/ship_cmd/auto_arm*",
    "src/app/merge_steward_cmd/native_arm*",
    "**/*codesign*",
    "**/*notariz*",
    "**/*signing*",
];
/// An approval carries across at most this many base merges.
pub const MAX_CARRY_MERGES: usize = 3;
/// An approval carries for at most this long after its verdict.
pub const MAX_CARRY_AGE_HOURS: i64 = 48;
/// Tracked config file the setting is read from on the protected base.
pub const CONFIG_PATH: &str = ".shipyard/config.toml";
/// Repositories that require an approval of the exact head when their base
/// config does not say. Kept equal to `REVIEW_REQUIRED_REPOS` in
/// `scripts/ghapp_queue_arm_guard.py` (a test reads both).
pub const REVIEW_REQUIRED_REPOS: [&str; 8] = [
    "Generous-Corp/pulp",
    "Generous-Corp/vellum",
    "danielraffel/fleet-handbook",
    "danielraffel/tartci",
    "danielraffel/Shipyard",
    "danielraffel/cmux-capacity-watchdog",
    "danielraffel/fleet-ssh",
    "danielraffel/spectr",
];

/// Whether `repo` is one of [`REVIEW_REQUIRED_REPOS`].
#[must_use]
pub fn requires_review_by_default(repo: &str) -> bool {
    REVIEW_REQUIRED_REPOS
        .iter()
        .any(|required| required.eq_ignore_ascii_case(repo))
}

/// Environment switch for [`host_review_default`]: `1` forces it on for one
/// process. Nothing in the environment turns it off.
pub const HOST_ENABLE_ENV: &str = "SHIPYARD_REVIEW_BEFORE_ARM";
/// File in the guards directory that turns [`host_review_default`] off.
pub const HOST_OPT_OUT_FILE: &str = "review-before-arm.opt-out";
/// Per-agent identity the orchestrator sets for each agent. Only it can
/// refuse a self-approval; see [`HeadGate::SelfApproved`].
pub const AGENT_ENV: &str = "SHIPYARD_AGENT_ID";
/// Where an agent session's id is read from, in order. Shared by every agent
/// of one team, so it attributes but never refuses.
pub const SESSION_ENVS: [&str; 2] = ["CLAUDE_CODE_SESSION_ID", "CODEX_COMPANION_SESSION_ID"];
/// `author_association` values whose verdicts count when no reviewer is
/// listed (besides the fleet App's).
pub const TRUSTED_ASSOCIATIONS: [&str; 3] = ["OWNER", "MEMBER", "COLLABORATOR"];
/// Every `author_association` GitHub documents. A record outside it is
/// unreadable: read as untrusted, a trusted account's HOLD would be dropped.
const AUTHOR_ASSOCIATIONS: [&str; 8] = [
    "COLLABORATOR",
    "CONTRIBUTOR",
    "FIRST_TIMER",
    "FIRST_TIME_CONTRIBUTOR",
    "MANNEQUIN",
    "MEMBER",
    "NONE",
    "OWNER",
];
/// Every `user.type` GitHub documents. A missing type would read the fleet
/// App as a user account and drop its HOLD.
const USER_TYPES: [&str; 3] = ["Bot", "Organization", "User"];
/// Every pull request review state the REST API documents, as it spells them.
const REVIEW_STATES: [&str; 5] = [
    "APPROVED",
    "CHANGES_REQUESTED",
    "COMMENTED",
    "DISMISSED",
    "PENDING",
];

/// A canonical GitHub login: alphanumerics and hyphens, at most 39
/// characters, starting with an alphanumeric, an App's bot user adding
/// `[bot]`, and GraphQL naming an App `app/<slug>`. Never empty, padded or
/// carrying any other character. Same rule as `LOGIN` in
/// `scripts/ghapp_queue_arm_guard.py`.
#[must_use]
pub(crate) fn is_login(value: &str) -> bool {
    let value = value.strip_prefix("app/").unwrap_or(value);
    let name = value.strip_suffix("[bot]").unwrap_or(value);
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && name.len() <= 39
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// A commit sha as GitHub's REST API answers it: 40 lowercase hex.
#[must_use]
pub(crate) fn is_api_sha(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64)
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Why a review or comment record carrying a verdict cannot be judged under
/// `policy`, or `Ok` when every one can.
///
/// The gate judges a verdict by who posted it, so every field that judgment
/// reads must be canonical on a record that carries one, or a HOLD would be
/// dropped as untrusted or naming nothing: the login (always read), the user
/// type (read for the fleet App's login, which counts only as a Bot), the
/// author association (read under the default rule, for any other login), a
/// review's state (an enum GitHub documents, exactly), and a review's sha
/// (40 lowercase hex). A record with no verdict is never judged, so it is
/// not checked; a field the policy never reads is not either.
///
/// # Errors
///
/// Naming the first record that cannot be judged.
pub(crate) fn verdict_records_checked(
    reviews: &[Value],
    comments: &[Value],
    policy: &ApprovalPolicy,
) -> Result<(), String> {
    let default_rule = policy.any_reviewer_but_author && policy.reviewer_logins.is_empty();
    let identity = |record: &Value, what: &str| -> Result<(), String> {
        let Some(login) = record
            .get("login")
            .and_then(Value::as_str)
            .filter(|login| is_login(login))
        else {
            return Err(format!("{what} carries no canonical author login"));
        };
        if is_fleet_author(login)
            && !record
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| USER_TYPES.contains(&kind))
        {
            return Err(format!("{what} carries an unknown user type"));
        }
        if default_rule
            && !is_fleet_author(login)
            && !record
                .get("association")
                .and_then(Value::as_str)
                .is_some_and(|association| AUTHOR_ASSOCIATIONS.contains(&association))
        {
            return Err(format!("{what} carries an unknown author association"));
        }
        Ok(())
    };
    for comment in comments {
        let what = format!("comment {}", comment.get("id").unwrap_or(&Value::Null));
        let Some(body) = comment.get("body").and_then(Value::as_str) else {
            return Err(format!("{what} carries no readable body"));
        };
        if marker_verdict(body).is_some() {
            identity(comment, &what)?;
        }
    }
    for review in reviews {
        let what = format!("review {}", review.get("id").unwrap_or(&Value::Null));
        let Some(state) = review
            .get("state")
            .and_then(Value::as_str)
            .filter(|state| REVIEW_STATES.contains(state))
        else {
            return Err(format!("{what} carries an unknown state"));
        };
        if matches!(state, "APPROVED" | "CHANGES_REQUESTED") {
            identity(review, &what)?;
            if !review
                .get("commit_id")
                .and_then(Value::as_str)
                .is_some_and(is_api_sha)
            {
                return Err(format!("{what} names no canonical commit sha"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static HOST_DEFAULT_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    static AGENT_PINNED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static AGENT_OVERRIDE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    static HOST_SIGNERS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    static HOST_SESSIONS: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
    static HOST_SESSION_HOSTS: std::cell::RefCell<SessionHosts> = const { std::cell::RefCell::new(SessionHosts::new()) };
    static GUARDS_DIR_OVERRIDE: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Run `body` with [`guards_dir`] at `dir`, on this thread.
#[cfg(test)]
pub(crate) fn with_guards_dir<T>(dir: &std::path::Path, body: impl FnOnce() -> T) -> T {
    GUARDS_DIR_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(dir.to_path_buf()));
    let result = body();
    GUARDS_DIR_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
    result
}

/// Run `body` as if this host's signers file mapped each short host name in
/// `hosts` to its stamp hostnames, on this thread.
#[cfg(test)]
pub(crate) fn with_host_session_hosts<T>(hosts: &[(&str, &[&str])], body: impl FnOnce() -> T) -> T {
    HOST_SESSION_HOSTS.with(|cell| {
        *cell.borrow_mut() = hosts
            .iter()
            .map(|(short, names)| {
                (
                    short.to_ascii_lowercase(),
                    names.iter().map(|name| name.to_ascii_lowercase()).collect(),
                )
            })
            .collect();
    });
    let result = body();
    HOST_SESSION_HOSTS.with(|cell| cell.borrow_mut().clear());
    result
}

/// Run `body` as if this host's signers file listed `sessions` (`None`: no
/// list), on this thread.
#[cfg(test)]
pub(crate) fn with_host_sessions<T>(sessions: Option<&[&str]>, body: impl FnOnce() -> T) -> T {
    HOST_SESSIONS.with(|cell| {
        *cell.borrow_mut() =
            sessions.map(|lines| lines.iter().map(|line| session_value(line)).collect());
    });
    let result = body();
    HOST_SESSIONS.with(|cell| *cell.borrow_mut() = None);
    result
}

/// Run `body` as if this host's signers file allowed `signers`, on this thread.
#[cfg(test)]
pub(crate) fn with_host_signers<T>(signers: &[&str], body: impl FnOnce() -> T) -> T {
    HOST_SIGNERS.with(|cell| {
        *cell.borrow_mut() = signers.iter().map(|name| (*name).to_owned()).collect();
    });
    let result = body();
    HOST_SIGNERS.with(|cell| cell.borrow_mut().clear());
    result
}

/// Run `body` with [`arming_agent`] pinned, on this thread.
#[cfg(test)]
pub(crate) fn with_arming_agent<T>(agent: Option<&str>, body: impl FnOnce() -> T) -> T {
    AGENT_PINNED.with(|cell| cell.set(true));
    AGENT_OVERRIDE.with(|cell| *cell.borrow_mut() = agent.map(str::to_owned));
    let result = body();
    AGENT_PINNED.with(|cell| cell.set(false));
    AGENT_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
    result
}

#[cfg(test)]
fn arming_agent_pinned() -> bool {
    AGENT_PINNED.with(std::cell::Cell::get)
}

#[cfg(not(test))]
const fn arming_agent_pinned() -> bool {
    false
}

#[cfg(test)]
fn pinned_arming_agent() -> Option<String> {
    AGENT_OVERRIDE.with(|cell| cell.borrow().clone())
}

#[cfg(not(test))]
const fn pinned_arming_agent() -> Option<String> {
    None
}

/// This process's agent id ([`AGENT_ENV`]), when the orchestrator set one.
#[must_use]
pub fn arming_agent() -> Option<String> {
    if arming_agent_pinned() {
        return pinned_arming_agent();
    }
    std::env::var(AGENT_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// `<!-- session: <host>/<session>[ agent: <id>] -->`, exactly the ASCII form
/// `ghapp`'s stamper writes: single spaces, printable ASCII only. Same
/// pattern as the queue-arm guard's `_SESSION_STAMP`.
fn stamp_pattern() -> Regex {
    Regex::new(r"<!-- session: ([!-.0-~]+)/([!-~]+?)(?: agent: ([!-~]+?))? -->")
        .expect("stamp pattern compiles")
}

/// Whether `body` has stamp-like text that is not an exact stamp: other
/// spacing or case, or Unicode whitespace (`<!--` + U+00A0 + `session:` once
/// passed `ghapp`'s byte check and counted as a stamp). An App APPROVE
/// carrying one is refused, never read as stamped.
fn noncanonical_stamp(body: &str) -> bool {
    let variant = Regex::new(r"(?i)<!--\s*session\s*:").expect("variant pattern compiles");
    variant.is_match(&stamp_pattern().replace_all(body, ""))
}

/// The session a verdict comment was stamped with by `ghapp`, if any.
#[must_use]
pub fn stamped_session(body: &str) -> Option<String> {
    stamp_pattern()
        .captures_iter(body)
        .last()
        .and_then(|capture| capture.get(2))
        .map(|session| session.as_str().to_owned())
}

/// The agent id a verdict comment was stamped with by `ghapp`, if any.
#[must_use]
pub fn stamped_agent(body: &str) -> Option<String> {
    stamp_pattern()
        .captures_iter(body)
        .last()
        .and_then(|capture| capture.get(3))
        .map(|agent| agent.as_str().to_owned())
}

/// The provider-neutral `host agent:id` identity in a ghapp stamp.
fn stamped_identity(body: &str) -> Option<String> {
    stamp_pattern()
        .captures_iter(body)
        .last()
        .and_then(|capture| {
            Some(format!(
                "{} agent:{}",
                capture.get(1)?.as_str(),
                capture.get(3)?.as_str()
            ))
        })
        .map(|identity| identity.to_ascii_lowercase())
}

/// Run `body` with [`host_review_default`] pinned, on this thread.
#[cfg(test)]
pub(crate) fn with_host_review_default<T>(enabled: bool, body: impl FnOnce() -> T) -> T {
    HOST_DEFAULT_OVERRIDE.with(|cell| cell.set(Some(enabled)));
    let result = body();
    HOST_DEFAULT_OVERRIDE.with(|cell| cell.set(None));
    result
}

#[cfg(test)]
fn host_review_override() -> Option<bool> {
    HOST_DEFAULT_OVERRIDE.with(std::cell::Cell::get)
}

#[cfg(not(test))]
const fn host_review_override() -> Option<bool> {
    None
}

/// What sits at a [`HOST_OPT_OUT_FILE`] path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OptOut {
    /// Nothing (a dangling symlink included): review before arm is on.
    Absent,
    /// A regular file holding the JSON `shipyard guards install
    /// --opt-out-review-before-arm` writes, with a non-empty `reason`, `at`
    /// and `by`: the only thing that turns review before arm off.
    Valid {
        /// The recorded reason.
        reason: String,
        /// The record as written.
        record: String,
    },
    /// Anything else: a directory, an empty or hand-made file, garbage.
    /// Review before arm stays on, and `guards status` fails until it is
    /// fixed or removed.
    Invalid {
        /// Why it does not count.
        detail: String,
    },
}

/// Classify the opt-out at `path`. The Python twin
/// (`ghapp_queue_arm_guard.valid_opt_out`) applies the same rules.
#[must_use]
pub fn read_opt_out(path: &std::path::Path) -> OptOut {
    match std::fs::metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return OptOut::Absent,
        Err(error) => {
            return OptOut::Invalid {
                detail: error.to_string(),
            };
        }
        Ok(meta) if !meta.is_file() => {
            return OptOut::Invalid {
                detail: "not a regular file".to_owned(),
            };
        }
        Ok(_) => {}
    }
    let record = match std::fs::read_to_string(path) {
        Ok(record) => record.trim().to_owned(),
        Err(error) => {
            return OptOut::Invalid {
                detail: error.to_string(),
            };
        }
    };
    let parsed = serde_json::from_str::<Value>(&record).ok();
    let field = |key: &str| {
        parsed
            .as_ref()
            .and_then(|value| value.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    match (field("reason"), field("at"), field("by")) {
        (Some(reason), Some(_), Some(_)) => OptOut::Valid { reason, record },
        _ => OptOut::Invalid {
            detail: "not an opt-out record (needs JSON with reason, at and by)".to_owned(),
        },
    }
}

/// Whether this host applies [`REVIEW_REQUIRED_REPOS`]: on, unless the
/// guards directory (`$SHIPYARD_GHAPP_GUARDS_DIR`, else
/// `~/.config/shipyard/guards`) holds a valid [`HOST_OPT_OUT_FILE`] (see
/// [`read_opt_out`]). `SHIPYARD_REVIEW_BEFORE_ARM=1` forces it on.
#[must_use]
pub fn host_review_default() -> bool {
    if let Some(enabled) = host_review_override() {
        return enabled;
    }
    if std::env::var(HOST_ENABLE_ENV).as_deref() == Ok("1") {
        return true;
    }
    !guards_dir().is_some_and(|dir| {
        matches!(
            read_opt_out(&dir.join(HOST_OPT_OUT_FILE)),
            OptOut::Valid { .. }
        )
    })
}

/// `session` (and `agent` when set) for every row a guard log gets, so a row
/// says which process wrote it: [`SESSION_ENVS`], else `unattributed`, and
/// [`AGENT_ENV`]. The Python guards record the same fields.
#[must_use]
pub fn writer_identity() -> serde_json::Map<String, Value> {
    let env = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let mut identity = serde_json::Map::new();
    identity.insert(
        "session".to_owned(),
        Value::String(
            SESSION_ENVS
                .iter()
                .find_map(|name| env(name))
                .unwrap_or_else(|| "unattributed".to_owned()),
        ),
    );
    if let Some(agent) = env(AGENT_ENV) {
        identity.insert("agent".to_owned(), Value::String(agent));
    }
    identity
}

/// The guards directory: `$SHIPYARD_GHAPP_GUARDS_DIR`, else
/// `~/.config/shipyard/guards`. None inside [`without_host_guards`].
pub(crate) fn guards_dir() -> Option<std::path::PathBuf> {
    if host_guards_suppressed() {
        return None;
    }
    guards_dir_override().or_else(guards_dir_from_env)
}

thread_local! {
    static WITHOUT_HOST_GUARDS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether this thread runs inside [`without_host_guards`].
pub(crate) fn host_guards_suppressed() -> bool {
    WITHOUT_HOST_GUARDS.with(std::cell::Cell::get)
}

/// Run `body` on this thread as if the host had no guards directory: no
/// `require-guard-admission`, opt-out, signers, sessions or `session_hosts`
/// file reaches it. The repository-side rule ([`crate::review_verdict`])
/// runs this way, as the hosted `review-verdict` job does with an empty
/// guards directory, so its answer does not depend on which host computes it.
pub fn without_host_guards<T>(body: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            WITHOUT_HOST_GUARDS.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(WITHOUT_HOST_GUARDS.with(|cell| cell.replace(true)));
    body()
}

/// [`with_guards_dir`]'s directory on this thread. Tests read no host state.
#[cfg(test)]
fn guards_dir_override() -> Option<std::path::PathBuf> {
    GUARDS_DIR_OVERRIDE.with(|cell| cell.borrow().clone())
}

#[cfg(not(test))]
const fn guards_dir_override() -> Option<std::path::PathBuf> {
    None
}

fn guards_dir_from_env() -> Option<std::path::PathBuf> {
    std::env::var_os("SHIPYARD_GHAPP_GUARDS_DIR")
        .filter(|dir| !dir.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| Some(crate::paths::home_dir().join(".config/shipyard/guards")))
}

/// Guards-directory file naming who may sign the fleet App's APPROVE:
/// `{"default": ["pulp-review", ...], "repos": {"OWNER/REPO": [...]}}`. The
/// queue-arm guard reads the same file.
pub const SIGNERS_FILE: &str = "reviewer-signers.json";

/// The reviewer names that may sign an App APPROVE in `repo` on this host,
/// or `None` when the host has no signers file (the rule is off). A file
/// that cannot be read admits nobody.
#[must_use]
pub fn reviewer_signers(repo: &str) -> Option<Vec<String>> {
    signers_at(&guards_dir()?.join(SIGNERS_FILE), repo)
}

/// [`reviewer_signers`] read from `path`: `None` when there is no file,
/// nobody when it cannot be read or parsed.
fn signers_at(path: &std::path::Path, repo: &str) -> Option<Vec<String>> {
    if !path.exists() {
        return None;
    }
    Some(
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .map_or_else(Vec::new, |data| signers_from(&data, repo)),
    )
}

/// The signers a [`SIGNERS_FILE`]'s contents name for `repo`: its own entry,
/// else `default`; nobody when neither is a list.
fn signers_from(data: &Value, repo: &str) -> Vec<String> {
    data.get("repos")
        .and_then(Value::as_object)
        .and_then(|repos| {
            repos
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(repo))
                .map(|(_, names)| names)
        })
        .or_else(|| data.get("default"))
        .and_then(Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_ascii_lowercase)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a config's `[auto_merge] reviewer_signers`, when set, is a list of
/// names. Anything else is an error, never a silent fall back to the host's
/// signers file.
///
/// # Errors
///
/// When the key is set to something other than a list of strings.
pub fn signers_shape(table: &toml::Table) -> Result<(), String> {
    let Some(value) = table
        .get(CONFIG_TABLE)
        .and_then(toml::Value::as_table)
        .and_then(|section| section.get(SIGNERS_KEY))
    else {
        return Ok(());
    };
    match value.as_array() {
        Some(names) if names.iter().all(toml::Value::is_str) => Ok(()),
        _ => Err(format!(
            "[{CONFIG_TABLE}] {SIGNERS_KEY} must be a list of reviewer names, not {value}"
        )),
    }
}

/// Whether a base-config signer identity map has the expected shape.
pub fn signer_identities_shape(table: &toml::Table) -> Result<(), String> {
    let Some(value) = table
        .get(CONFIG_TABLE)
        .and_then(toml::Value::as_table)
        .and_then(|section| section.get(SIGNER_IDENTITIES_KEY))
    else {
        return Ok(());
    };
    let Some(bindings) = value.as_table() else {
        return Err(format!(
            "[{CONFIG_TABLE}] {SIGNER_IDENTITIES_KEY} must map reviewer names to identity lists, not {value}"
        ));
    };
    if bindings.iter().all(|(name, values)| {
        !name.trim().is_empty()
            && values.as_array().is_some_and(|values| {
                !values.is_empty()
                    && values
                        .iter()
                        .all(|value| value.as_str().is_some_and(|value| !value.trim().is_empty()))
            })
    }) {
        Ok(())
    } else {
        Err(format!(
            "[{CONFIG_TABLE}] {SIGNER_IDENTITIES_KEY} must map reviewer names to non-empty identity lists"
        ))
    }
}

/// Whether a base-config [`STAMP_SESSIONS_KEY`] list has the expected shape:
/// a non-empty list of non-empty globs. An empty list would admit no App
/// APPROVE at all, which is never what a base means; it is refused loudly.
pub fn stamp_sessions_shape(table: &toml::Table) -> Result<(), String> {
    let Some(value) = table
        .get(CONFIG_TABLE)
        .and_then(toml::Value::as_table)
        .and_then(|section| section.get(STAMP_SESSIONS_KEY))
    else {
        return Ok(());
    };
    let well_formed = value.as_array().is_some_and(|patterns| {
        !patterns.is_empty()
            && patterns.iter().all(|pattern| {
                pattern
                    .as_str()
                    .is_some_and(|pattern| !pattern.trim().is_empty())
            })
    });
    if well_formed {
        Ok(())
    } else {
        Err(format!(
            "[{CONFIG_TABLE}] {STAMP_SESSIONS_KEY} must be a non-empty list of session globs, not {value}"
        ))
    }
}

/// Validate the base-branch fleet review switch.
pub fn fleet_review_required_shape(table: &toml::Table) -> Result<(), String> {
    let Some(value) = table
        .get(CONFIG_TABLE)
        .and_then(toml::Value::as_table)
        .and_then(|section| section.get(FLEET_REVIEW_REQUIRED_KEY))
    else {
        return Ok(());
    };
    if value.is_bool() {
        Ok(())
    } else {
        Err(format!(
            "[{CONFIG_TABLE}] {FLEET_REVIEW_REQUIRED_KEY} must be a boolean, not {value}"
        ))
    }
}

/// The `sessions` key of [`SIGNERS_FILE`]: the exact `session:` lines a
/// reviewer writes on its verdicts. The queue-arm guard reads the same key.
pub const SESSIONS_KEY: &str = "sessions";

/// `line` without a leading `session:`, so an allowlist entry may be written
/// either way.
fn session_value(line: &str) -> String {
    let text = line.trim();
    text.get(..8)
        .filter(|prefix| prefix.eq_ignore_ascii_case("session:"))
        .map_or(text, |_| text[8..].trim())
        .to_owned()
}

/// The `session:` lines this host's signers file accepts on an App APPROVE,
/// or `None` when the file is absent or has no `sessions` key (the rule is
/// off, with a warning). A file that cannot be read, or a `sessions` value
/// that is not a list of strings, admits nobody.
#[must_use]
pub fn reviewer_sessions() -> Option<Vec<String>> {
    sessions_at(&guards_dir()?.join(SIGNERS_FILE))
}

/// [`reviewer_sessions`] read from `path`.
fn sessions_at(path: &std::path::Path) -> Option<Vec<String>> {
    if !path.exists() {
        return None;
    }
    let Some(data) = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return Some(Vec::new());
    };
    let Some(object) = data.as_object() else {
        return Some(Vec::new());
    };
    let lines = object.get(SESSIONS_KEY)?;
    let Some(lines) = lines
        .as_array()
        .filter(|lines| lines.iter().all(Value::is_string))
    else {
        return Some(Vec::new());
    };
    Some(
        lines
            .iter()
            .filter_map(Value::as_str)
            .map(session_value)
            .filter(|value| !value.is_empty())
            .collect(),
    )
}

/// For each short host name a `session:` line names (`host m3`), the
/// hostnames `ghapp` stamps from that machine, both lowercased.
pub type SessionHosts = std::collections::BTreeMap<String, Vec<String>>;

/// The `session_hosts` key of [`SIGNERS_FILE`], e.g.
/// `{"m3": ["Daniels-Mac-Studio-m3"]}`. A hostname is not predictable from
/// the short name (macOS appends `-2`, `-4` on a clash), so the map is
/// written out rather than derived. The queue-arm guard reads the same key.
pub const SESSION_HOSTS_KEY: &str = "session_hosts";

/// This host's `session_hosts` map. A missing file or key, or a value that is
/// not an object of string lists, maps nothing, so with a session allowlist
/// no App APPROVE is admitted.
#[must_use]
pub fn reviewer_session_hosts() -> SessionHosts {
    guards_dir().map_or_else(SessionHosts::new, |dir| {
        session_hosts_at(&dir.join(SIGNERS_FILE))
    })
}

/// [`reviewer_session_hosts`] read from `path`.
fn session_hosts_at(path: &std::path::Path) -> SessionHosts {
    let data = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let Some(hosts) = data
        .as_ref()
        .and_then(|data| data.get(SESSION_HOSTS_KEY))
        .and_then(Value::as_object)
    else {
        return SessionHosts::new();
    };
    let mut out = SessionHosts::new();
    for (short, names) in hosts {
        let Some(names) = names
            .as_array()
            .filter(|names| names.iter().all(Value::is_string))
        else {
            return SessionHosts::new();
        };
        out.insert(
            short.trim().to_ascii_lowercase(),
            names
                .iter()
                .filter_map(Value::as_str)
                .map(|name| name.trim().to_ascii_lowercase())
                .filter(|name| !name.is_empty())
                .collect(),
        );
    }
    out
}

#[cfg(not(test))]
fn host_session_hosts() -> SessionHosts {
    reviewer_session_hosts()
}

#[cfg(test)]
fn host_session_hosts() -> SessionHosts {
    if host_guards_suppressed() {
        return SessionHosts::new();
    }
    HOST_SESSION_HOSTS.with(|cell| cell.borrow().clone())
}

/// Why `body`'s `ghapp` stamp does not match the host its `session:` lines
/// `found` name, or `None`. There must be exactly one stamp, and every line
/// must name a host that `hosts` maps to the stamp's hostname: a copied
/// `session:` line keeps the reviewer's host, while the stamp names the
/// machine that actually posted (tartci#623).
fn stamp_refusal(body: &str, found: &[String], hosts: &SessionHosts) -> Option<String> {
    let stamps: Vec<String> = stamp_pattern()
        .captures_iter(body)
        .filter_map(|capture| capture.get(1))
        .map(|host| host.as_str().to_owned())
        .collect();
    let stamp_host = match stamps.as_slice() {
        [] => return Some("it has no `ghapp` session stamp".to_owned()),
        [host] => host,
        many => return Some(format!("it carries {} `ghapp` session stamps", many.len())),
    };
    let host_pattern = Regex::new(r"\bhost[ \t]+([^\s,()]+)[ \t]*\)?[ \t]*$")
        .expect("session host pattern compiles");
    for line in found {
        let Some(short) = host_pattern
            .captures(line)
            .and_then(|capture| capture.get(1))
        else {
            return Some(format!("its session line `session: {line}` names no host"));
        };
        let short = short.as_str().to_ascii_lowercase();
        let Some(names) = hosts.get(&short) else {
            return Some(format!(
                "host {short} has no `{SESSION_HOSTS_KEY}` entry on this host"
            ));
        };
        if !names.contains(&stamp_host.to_ascii_lowercase()) {
            let listed = if names.is_empty() {
                "no hostnames".to_owned()
            } else {
                names.join(", ")
            };
            return Some(format!(
                "its stamp host {stamp_host} is not host {short} ({listed})"
            ));
        }
    }
    None
}

/// This host's [`reviewer_sessions`]. Tests read `with_host_sessions`.
#[cfg(not(test))]
fn host_sessions() -> Option<Vec<String>> {
    reviewer_sessions()
}

#[cfg(test)]
fn host_sessions() -> Option<Vec<String>> {
    if host_guards_suppressed() {
        return None;
    }
    HOST_SESSIONS.with(|cell| cell.borrow().clone())
}

/// Why `body`'s `session:` lines do not admit an App APPROVE under
/// `sessions`, or `None`. Every such line must be listed, and there must be
/// at least one. The `<!-- session: ... -->` stamp `ghapp` adds is not one,
/// and it must come from the host they name (see [`stamp_refusal`]).
fn session_refusal(
    body: &str,
    sessions: Option<&[String]>,
    hosts: &SessionHosts,
) -> Option<String> {
    let Some(sessions) = sessions else {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            eprintln!(
                "warning: no `{SESSIONS_KEY}` list in the guards directory's {SIGNERS_FILE}; \
                 an App APPROVE is judged without its `session:` line, so a copied \
                 `reviewer:` line passes"
            );
        });
        return None;
    };
    let pattern =
        Regex::new(r"(?m)^[ \t]*session:[ \t]*(.*?)[ \t]*$").expect("session pattern compiles");
    let found: Vec<String> = pattern
        .captures_iter(body)
        .filter_map(|capture| capture.get(1))
        .map(|value| session_value(value.as_str()))
        .collect();
    if found.is_empty() {
        return Some("it has no `session:` line".to_owned());
    }
    if let Some(line) = found.iter().find(|line| !sessions.contains(*line)) {
        return Some(format!(
            "its session line `session: {line}` is not on this host's allowlist"
        ));
    }
    stamp_refusal(body, &found, hosts)
}

/// This host's [`reviewer_signers`] for `repo`. Tests read `with_host_signers`.
#[cfg(not(test))]
fn host_signers(repo: &str) -> Option<Vec<String>> {
    reviewer_signers(repo)
}

#[cfg(test)]
fn host_signers(_repo: &str) -> Option<Vec<String>> {
    HOST_SIGNERS.with(|cell| {
        let signers = cell.borrow();
        (!signers.is_empty()).then(|| signers.clone())
    })
}

/// Whether this evaluation may try the rebase carry: the host switch
/// ([`rebase_carry_enabled`]). Tests read no host state.
#[cfg(not(test))]
fn host_rebase_carry() -> bool {
    rebase_carry_enabled()
}

#[cfg(test)]
const fn host_rebase_carry() -> bool {
    false
}

/// Removals of one head after which it needs a fresh approval to re-arm.
pub const EJECTION_CAP: usize = 2;

/// A `gh` transport. Returns stdout, or a message that includes stderr.
pub type RunGh<'a> = &'a dyn Fn(&[String]) -> Result<String, String>;

/// The repository's approval policy.
// Each flag is an independent switch read in a different place; an enum would
// only rename them.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ApprovalPolicy {
    /// Whether arming requires an approval of the exact head.
    pub required: bool,
    /// Identities whose exact-head approvals count, lower-cased.
    pub reviewer_logins: Vec<String>,
    /// Required by [`REVIEW_REQUIRED_REPOS`] rather than the repository's own
    /// setting: with no reviewer listed, the fleet App or a trusted
    /// association counts, never a distinguishable pull-request author.
    #[serde(default)]
    pub any_reviewer_but_author: bool,
    /// Human logins whose approvals count under `any_reviewer_but_author`
    /// ([`HUMAN_REVIEWERS_KEY`]), lower-cased. Empty by default.
    #[serde(default)]
    pub human_reviewer_logins: Vec<String>,
    /// Who may sign the fleet App's APPROVE ([`reviewer_signers`]), lower-cased;
    /// `None` when this host has no signers file.
    #[serde(default)]
    pub signers: Option<Vec<String>>,
    /// Stamped `host agent:id` identities allowed for each signer name.
    #[serde(default)]
    pub signer_identities: std::collections::BTreeMap<String, Vec<String>>,
    /// Globs the stamped session of an App APPROVE must match
    /// ([`STAMP_SESSIONS_KEY`]), lower-cased; `None` when the base sets none
    /// (any stamped session approves, as before).
    #[serde(default)]
    pub stamp_sessions: Option<Vec<String>>,
    /// Try the rebase carry for this evaluation whatever the host switch
    /// says (`shipyard review-verdict` sets it; a config never does).
    #[serde(default)]
    pub rebase_carry: bool,
    /// Carry an approval when the PR's own diff is unchanged by a base merge.
    #[serde(default)]
    pub merge_carry: bool,
    /// Where [`Self::signers`] came from. [`SignerSource::Base`] is the
    /// repository-side rule ([`read_policy_repository_side`]): only the
    /// base's `[auto_merge] reviewer_signers`, never a host, and with none
    /// listed an App APPROVE does not count.
    #[serde(default)]
    pub signer_source: SignerSource,
    /// The carry exclusions the base's `[auto_merge]` sets ([`carry_paths`]);
    /// `None` is [`DEFAULT_CARRY_EXCLUDED_PATHS`]. A configuration
    /// [`carry_paths`] refuses is `["**"]`: no carry at all.
    #[serde(default)]
    pub carry_excluded: Option<Vec<String>>,
    /// Evaluate without side effects: a carry is judged but never appended to
    /// the carry log. Read-only callers (`shipyard review-verdict`'s status,
    /// `shipyard train status`) set it, so only a landing ever logs a carry;
    /// it is never read from a config.
    #[serde(skip)]
    pub dry_run: bool,
    /// Inspect an optional verdict for the wait report using one comment page.
    #[serde(skip)]
    pub inspect_optional_review: bool,
    /// What authorizes a head ([`guard`]): comments and reviews, or the
    /// fleet's admission check run.
    #[serde(default)]
    pub source: guard::ApprovalSource,
    /// Signals the base adds to [`trusted_signal::TRUSTED_SIGNAL_REPOS`]
    /// (`[auto_merge] trusted_signals`): each must come from its own workflow's
    /// run on the exact head before a head is admitted.
    #[serde(default)]
    pub trusted_signals: Vec<trusted_signal::TrustedSignal>,
}

impl Default for ApprovalPolicy {
    fn default() -> Self {
        Self {
            required: false,
            reviewer_logins: Vec::new(),
            any_reviewer_but_author: false,
            human_reviewer_logins: Vec::new(),
            signers: None,
            signer_identities: std::collections::BTreeMap::new(),
            stamp_sessions: None,
            rebase_carry: false,
            merge_carry: true,
            signer_source: SignerSource::Host,
            carry_excluded: None,
            dry_run: false,
            inspect_optional_review: false,
            source: guard::ApprovalSource::default(),
            trusted_signals: Vec::new(),
        }
    }
}

/// Where an [`ApprovalPolicy`]'s signers came from.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SignerSource {
    /// The base's list, else this host's signers file; neither leaves the
    /// signer rule off.
    #[default]
    Host,
    /// The base's list only; none listed refuses every App APPROVE.
    Base,
}

impl ApprovalPolicy {
    /// Read the policy from a parsed `.shipyard/config.toml`.
    ///
    /// An absent table or key is the default: not required, no reviewers.
    #[must_use]
    pub fn from_table(table: &toml::Table) -> Self {
        let Some(section) = table.get(CONFIG_TABLE).and_then(toml::Value::as_table) else {
            return Self::default();
        };
        Self {
            required: section
                .get(REQUIRED_KEY)
                .and_then(toml::Value::as_bool)
                .unwrap_or(false),
            reviewer_logins: section
                .get(REVIEWER_IDENTITIES_KEY)
                .or_else(|| section.get(REVIEWERS_KEY))
                .and_then(toml::Value::as_array)
                .map(|logins| {
                    logins
                        .iter()
                        .filter_map(toml::Value::as_str)
                        .map(str::to_ascii_lowercase)
                        .collect()
                })
                .unwrap_or_default(),
            any_reviewer_but_author: false,
            human_reviewer_logins: section
                .get(HUMAN_REVIEWERS_KEY)
                .and_then(toml::Value::as_array)
                .map(|logins| {
                    logins
                        .iter()
                        .filter_map(toml::Value::as_str)
                        .map(normalized_login)
                        .collect()
                })
                .unwrap_or_default(),
            signers: section
                .get(SIGNERS_KEY)
                .and_then(toml::Value::as_array)
                .map(|names| {
                    names
                        .iter()
                        .filter_map(toml::Value::as_str)
                        .map(str::to_ascii_lowercase)
                        .collect()
                }),
            signer_identities: section
                .get(SIGNER_IDENTITIES_KEY)
                .and_then(toml::Value::as_table)
                .map(|bindings| {
                    bindings
                        .iter()
                        .filter_map(|(name, values)| {
                            let values = values
                                .as_array()?
                                .iter()
                                .filter_map(toml::Value::as_str)
                                .map(|value| value.trim().to_ascii_lowercase())
                                .collect::<Vec<_>>();
                            (!values.is_empty()).then(|| (name.to_ascii_lowercase(), values))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            stamp_sessions: section
                .get(STAMP_SESSIONS_KEY)
                .and_then(toml::Value::as_array)
                .map(|patterns| {
                    patterns
                        .iter()
                        .filter_map(toml::Value::as_str)
                        .map(|pattern| pattern.trim().to_ascii_lowercase())
                        .filter(|pattern| !pattern.is_empty())
                        .collect()
                }),
            rebase_carry: false,
            merge_carry: section
                .get(MERGE_CARRY_KEY)
                .and_then(toml::Value::as_bool)
                .unwrap_or(true),
            signer_source: SignerSource::Host,
            dry_run: false,
            inspect_optional_review: false,
            carry_excluded: carry_paths(section).unwrap_or_else(|_| Some(vec!["**".to_owned()])),
            source: guard::source_from_section(Some(section))
                .unwrap_or_else(|detail| guard::ApprovalSource::Misconfigured { detail }),
            trusted_signals: trusted_signal::signals_from_section(Some(section)),
        }
        .with_source_required()
    }

    /// A policy whose source is not comments always requires authorization:
    /// guard mode cannot be switched off by leaving
    /// `arm_requires_head_approval` unset.
    #[must_use]
    fn with_source_required(mut self) -> Self {
        if !self.source.is_comments() {
            self.required = true;
        }
        self
    }

    /// The globs whose change keeps an approval from carrying.
    #[must_use]
    pub fn carry_excluded_paths(&self) -> Vec<String> {
        self.carry_excluded.clone().unwrap_or_else(|| {
            DEFAULT_CARRY_EXCLUDED_PATHS
                .iter()
                .map(|path| (*path).to_owned())
                .collect()
        })
    }

    /// [`Self::from_table`] for `repo`: on a host that turns the default on,
    /// a repository in [`REVIEW_REQUIRED_REPOS`] whose table does not set
    /// `arm_requires_head_approval` requires review.
    #[must_use]
    pub fn from_table_for_repo(table: &toml::Table, repo: &str, host_default: bool) -> Self {
        let mut policy = Self::from_table(table);
        let set = table
            .get(CONFIG_TABLE)
            .and_then(toml::Value::as_table)
            .is_some_and(|section| section.contains_key(REQUIRED_KEY));
        if !set && host_default && requires_review_by_default(repo) {
            policy.required = true;
            policy.any_reviewer_but_author = true;
        }
        let base_required = table
            .get(CONFIG_TABLE)
            .and_then(toml::Value::as_table)
            .and_then(|section| section.get(FLEET_REVIEW_REQUIRED_KEY))
            .and_then(toml::Value::as_bool)
            .unwrap_or(false);
        if base_required {
            policy.required = true;
            // An explicit `arm_requires_head_approval = true` selects the
            // strict reviewer_identities rule.  The fleet switch is the
            // looser default rule and must not widen that policy when both
            // keys are present.
            let strict = table
                .get(CONFIG_TABLE)
                .and_then(toml::Value::as_table)
                .and_then(|section| section.get(REQUIRED_KEY))
                .and_then(toml::Value::as_bool)
                == Some(true);
            if !strict {
                policy.any_reviewer_but_author = true;
            }
        }
        policy
    }

    /// The policy of a repository whose base has no config file.
    #[must_use]
    pub fn without_config(repo: &str, host_default: bool) -> Self {
        Self::from_table_for_repo(&toml::Table::new(), repo, host_default)
    }

    /// Reject a policy that would let Shipyard approve its own PR.
    pub fn validate(&self) -> Result<(), String> {
        if self
            .reviewer_logins
            .iter()
            .any(|login| is_fleet_author(login))
        {
            return Err("reviewer_identities must not include shipyard-local[bot]".to_owned());
        }
        Ok(())
    }
}

/// How an approval was given.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "via", rename_all = "snake_case")]
pub enum Approval {
    /// A review in state `APPROVED` on the head.
    Review {
        /// Reviewer login.
        login: String,
        /// GitHub App database id that performed this review, when present.
        #[serde(default)]
        performed_via_github_app_id: Option<u64>,
    },
    /// An approval of an earlier head, carried to this one by merge-only
    /// updates, or across a rebase ([`rebase_carry`]), that left every file
    /// the pull request changes at its approved blob and mode.
    Carried {
        /// The head the approval names.
        from_head: String,
        /// The approval of that head.
        approval: Box<Approval>,
        /// Carried across a rebase rather than by merge-only updates.
        #[serde(default)]
        rebase: bool,
    },
    /// A rollup ([`crate::rollup`]): every merge on its first-parent chain
    /// merges a member's exact approved head, and nothing else changed.
    Rollup {
        /// The members, oldest first.
        members: Vec<crate::rollup::Member>,
    },
    /// A `reviewed:<sha>` comment from an allowlisted reviewer.
    Marker {
        /// Commenter login.
        login: String,
        /// GitHub comment id used as durable approval evidence.
        #[serde(default)]
        comment_id: Option<u64>,
        /// GitHub App database id that authored the comment, when present.
        #[serde(default)]
        performed_via_github_app_id: Option<u64>,
    },
    /// A successful fleet admission check run on the head ([`guard`]).
    Admission {
        /// Check-run name.
        check: String,
        /// The App that posted it.
        app_id: u64,
        /// Check-run id.
        check_run_id: u64,
        /// Policy the trust root judged under.
        policy_sha: String,
        /// `routine` or `enforcement`.
        classification: String,
    },
}

impl Approval {
    /// The comment that carries the approval, when it is a marker.
    #[must_use]
    pub fn comment_id(&self) -> Option<u64> {
        match self {
            Self::Marker { comment_id, .. } => *comment_id,
            Self::Review { .. } | Self::Rollup { .. } | Self::Admission { .. } => None,
            Self::Carried { approval, .. } => approval.comment_id(),
        }
    }

    /// The GitHub App that posted the approval, when one did.
    #[must_use]
    pub fn app_id(&self) -> Option<u64> {
        match self {
            Self::Review {
                performed_via_github_app_id,
                ..
            }
            | Self::Marker {
                performed_via_github_app_id,
                ..
            } => *performed_via_github_app_id,
            Self::Admission { app_id, .. } => Some(*app_id),
            Self::Rollup { .. } => None,
            Self::Carried { approval, .. } => approval.app_id(),
        }
    }

    /// One phrase naming who approved and how.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Review { login, .. } => format!("an approving review by {login}"),
            Self::Marker { login, .. } => format!("a reviewed:<sha> marker by {login}"),
            Self::Admission {
                check,
                check_run_id,
                classification,
                ..
            } => format!("`{check}` admission (run {check_run_id}, {classification})"),
            Self::Rollup { members } => format!(
                "a rollup of {}, each merged at the exact head its own approval names",
                members
                    .iter()
                    .map(|member| format!("#{}@{}", member.pr, short(&member.head)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Carried {
                from_head,
                approval,
                rebase,
            } => format!(
                "{} of {}, carried {} with byte-identical own lines",
                approval.describe(),
                short(from_head),
                if *rebase {
                    "across a rebase (same patch-id, the base touched none of its files)"
                } else {
                    "by merge-only updates"
                }
            ),
        }
    }
}

/// One merge-queue removal of the head being armed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Ejection {
    /// GitHub's removal reason, as GitHub spells it.
    pub reason: String,
    /// What the reason means for the head, in plain words.
    pub cause: &'static str,
    /// When the removal happened.
    pub at: Option<String>,
}

/// What a removal reason says about the head.
///
/// GitHub does not say whether `failed_checks` was this head's own failure or
/// a batch-mate's under `ALLGREEN` grouping, so that reason is named as either.
#[must_use]
pub fn ejection_cause(reason: &str) -> &'static str {
    match reason.to_ascii_lowercase().as_str() {
        "manual" => "removed by hand",
        "failed_checks" => "checks failed, its own or a batch neighbour's",
        "merge_conflict" | "invalid_merge_commit" => "main moved under it",
        "branch_protection" | "branch_protections" => "branch protection changed",
        "rollback" => "the queue rolled back",
        _ => "another reason",
    }
}

/// Every non-merge queue removal of `head` in a [`crate::pr_queue_state`]
/// timeline response, oldest first.
///
/// A removal is `head`'s when [`crate::pr_queue_state::removal_charges_head`]
/// says so: GitHub's `beforeCommit` is the merge-group commit, so the head is
/// one of its parents, not `beforeCommit` itself.
///
/// A removal the response cannot attribute (no `beforeCommit`, as for every
/// `merge_conflict` removal, or parents missing or unreadable) is counted
/// against `head` unless a later force-push in a complete timeline, or a
/// repository activity push row attached under
/// [`crate::pr_queue_state::PUSH_ACTIVITY_KEY`], proves `head` arrived after
/// it. This is the approval gate's ejection cap: dropping such a removal could
/// let a head that keeps failing in the queue be re-armed without a fresh
/// review, while counting it costs at most one approval newer than the
/// removal. When in doubt the gate refuses, never admits.
///
/// A `manual` removal while `shipyard:hold` was on the pull request
/// ([`crate::pr_queue_state::removal_was_a_hold`]) is not an ejection: it says
/// nothing against the head, which is readmitted once the hold is lifted.
#[must_use]
pub fn head_ejections(queue: &Value, head: &str) -> Vec<Ejection> {
    let nodes = queue
        .pointer("/data/repository/pullRequest/timelineItems/nodes")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    // `None` (pageInfo missing) is treated like a truncated window: an
    // unattributable removal then stays charged.
    let timeline_complete = queue
        .pointer("/data/repository/pullRequest/timelineItems/pageInfo/hasPreviousPage")
        .and_then(Value::as_bool)
        .map(|has_previous| !has_previous);
    // A normal push after an unattributable removal clears it only on the
    // repository activity rows the caller attached (`pushActivity`).
    let evidence = crate::pr_queue_state::PushEvidence::of(queue);
    nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| {
            node.get("__typename").and_then(Value::as_str) == Some("RemovedFromMergeQueueEvent")
        })
        .filter(|(index, _)| {
            crate::pr_queue_state::removal_charges_head(
                nodes,
                *index,
                head,
                timeline_complete,
                evidence,
            )
        })
        .filter(|(index, _)| !crate::pr_queue_state::removal_was_a_hold(nodes, *index))
        .filter_map(|(_, node)| {
            // A removal without a readable reason is not proven a merge, so
            // it counts too.
            let reason = node
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            (!reason.eq_ignore_ascii_case("merged")).then(|| Ejection {
                reason: reason.to_owned(),
                cause: ejection_cause(reason),
                at: node
                    .get("createdAt")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        })
        .collect()
}

fn login(record: &Value) -> Option<&str> {
    record.get("login").and_then(Value::as_str)
}

fn at(record: &Value) -> Option<DateTime<Utc>> {
    record
        .get("at")
        .and_then(Value::as_str)
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Verdict {
    Approve,
    Hold,
}

/// `body` split at every line boundary Python's `str.splitlines` knows, so
/// this reads the same last line as the queue-arm guard and the verdict
/// stamper. `str::lines` splits only at `\n`, so a body ending in a lone
/// `\r` or U+2028 was a verdict to one reader and not to another.
fn python_lines(body: &str) -> impl DoubleEndedIterator<Item = &str> {
    body.split([
        '\n', '\r', '\u{0b}', '\u{0c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}',
        '\u{2029}',
    ])
}

fn marker_verdict(body: &str) -> Option<(Verdict, String)> {
    let pattern = Regex::new(
        r"^[ \t]*(?:reviewed:[ \t]*((?:[0-9a-f]{64}|[0-9a-f]{40}))|verdict:[ \t]*(APPROVE|HOLD)[ \t]+head:[ \t]*((?:[0-9a-f]{64}|[0-9a-f]{40})))[ \t]*$",
    )
    .expect("marker pattern compiles");
    let line = python_lines(body)
        .rev()
        .find(|line| !line.trim().is_empty())?;
    pattern.captures(line).and_then(|capture| {
        if let Some(head) = capture.get(1) {
            return Some((Verdict::Approve, head.as_str().to_ascii_lowercase()));
        }
        let verdict = match capture.get(2)?.as_str().to_ascii_uppercase().as_str() {
            "APPROVE" => Verdict::Approve,
            "HOLD" => Verdict::Hold,
            _ => return None,
        };
        Some((verdict, capture.get(3)?.as_str().to_ascii_lowercase()))
    })
}

fn marker_names_head(body: &str, head: &str) -> bool {
    marker_verdict(body).is_some_and(|(verdict, marker_head)| {
        verdict == Verdict::Approve && marker_head.eq_ignore_ascii_case(head)
    })
}

/// `(approve, head)` from a comment body's verdict line: the same marker the
/// approval gate reads, for observers that only need to see verdicts.
pub(crate) fn verdict_line(body: &str) -> Option<(bool, String)> {
    marker_verdict(body).map(|(verdict, head)| (verdict == Verdict::Approve, head))
}

fn normalized_login(value: &str) -> String {
    let value = value.strip_prefix("app/").unwrap_or(value);
    value
        .strip_suffix("[bot]")
        .unwrap_or(value)
        .to_ascii_lowercase()
}

pub(crate) fn is_fleet_author(login: &str) -> bool {
    normalized_login(login) == "shipyard-local"
}

/// Whether a verdict by `login` (with its `author_association` when read)
/// counts when no reviewer is listed: the fleet App or a trusted association,
/// and never the distinguishable author of the pull request.
#[must_use]
pub(crate) fn trusted_reviewer(
    login: &str,
    association: Option<&str>,
    author: Option<&str>,
) -> bool {
    let trusted = is_fleet_author(login)
        || association.is_some_and(|association| TRUSTED_ASSOCIATIONS.contains(&association));
    trusted
        && author.is_none_or(|author| {
            normalized_login(author) != normalized_login(login) || is_fleet_author(author)
        })
}

/// Whether the verdict in `record` (`login`, and `association` when read)
/// counts under `policy` for a pull request by `author`.
fn reviewer_allowed(record: &Value, policy: &ApprovalPolicy, author: Option<&str>) -> bool {
    let Some(login) = login(record) else {
        return false;
    };
    if is_fleet_author(login) && record.get("type").and_then(Value::as_str) != Some("Bot") {
        // Only the App itself is a Bot; a user account named like it is
        // anyone at all.
        return false;
    }
    let reviewer = normalized_login(login);
    if policy.any_reviewer_but_author && policy.reviewer_logins.is_empty() {
        // The repositories are public: only the fleet App and accounts the
        // repository trusts count. The fleet App is every agent's identity,
        // so its own pull request is not distinguishable from its reviewer's
        // comment.
        return trusted_reviewer(
            login,
            record.get("association").and_then(Value::as_str),
            author,
        );
    }
    !is_fleet_author(login)
        && policy
            .reviewer_logins
            .iter()
            .any(|identity| normalized_login(identity) == reviewer)
        && author.is_none_or(|author| normalized_login(author) != reviewer)
}

/// Why an approval counts for nothing once its comment was edited.
pub(crate) const EDITED_REFUSAL: &str = "it was edited after it was posted";

/// Whether a comment record's text changed after it was posted: its
/// `updated_at` differs from its `at` (`created_at`).
///
/// Any token with `pull-requests: write`, a pull request's own workflow
/// included, can edit any comment in the repository, and the author stays
/// who posted it (merge-queue-rehearsal#47 proved it on an App comment). An
/// edited body says nothing about what its author wrote, so an edited APPROVE
/// never counts; an edited HOLD still holds, since it can only refuse more.
/// GitHub moves `updated_at` on an edit, not on a reaction. A record with no
/// `updated_at` key is a review (reviews have none); every comment reader's
/// jq carries it ([`COMMENT_RECORD_JQ`]), so a comment whose `updated_at`
/// is null, or any other non-string, cannot show it was not edited and counts
/// as edited. Times that cannot be compared count as edited, identical
/// malformed strings included ([`comment_edit_stamps`]).
pub(crate) fn comment_edited(record: &Value) -> bool {
    match comment_edit_stamps(record) {
        Ok(None) => false,
        Ok(Some((created, updated))) => created != updated,
        Err(_) => true,
    }
}

/// A comment's posted and last-updated times.
pub(crate) type EditStamps = (DateTime<Utc>, DateTime<Utc>);

/// A comment record's two edit stamps, validated: the only reader of `at`
/// and `updated_at` for the edit rule.
///
/// `Ok(None)` for a record with no `updated_at` key (a review);
/// `Ok(Some((posted, updated)))` only when both are strings that parse as
/// RFC 3339. Both are parsed before they are compared, so two identical
/// malformed strings are an error, never "not edited".
///
/// # Errors
///
/// When either time is missing, not a string, or not an RFC 3339 time.
pub(crate) fn comment_edit_stamps(record: &Value) -> Result<Option<EditStamps>, String> {
    let Some(updated) = record.get("updated_at") else {
        return Ok(None);
    };
    let parse = |field: &str, value: Option<&Value>| {
        let text = value
            .and_then(Value::as_str)
            .ok_or_else(|| format!("comment `{field}` is not a string"))?;
        DateTime::parse_from_rfc3339(text)
            .map(|at| at.with_timezone(&Utc))
            .map_err(|_| format!("comment `{field}` is not an RFC 3339 time"))
    };
    Ok(Some((
        parse("at", record.get("at"))?,
        parse("updated_at", Some(updated))?,
    )))
}

/// Whether an approval by `record`'s login counts, beyond
/// [`reviewer_allowed`]: an edited comment never approves
/// ([`comment_edited`]); under the default rule (no reviewer listed) only the
/// fleet App or a listed human reviewer approves. A repository that lists
/// `reviewer_identities` decides by that list alone.
fn approver_allowed(record: &Value, policy: &ApprovalPolicy) -> bool {
    if comment_edited(record) {
        return false;
    }
    if !(policy.any_reviewer_but_author && policy.reviewer_logins.is_empty()) {
        return true;
    }
    login(record).is_some_and(|login| {
        if is_fleet_author(login) {
            return app_approval_refusal(record, policy).is_none();
        }
        policy
            .human_reviewer_logins
            .iter()
            .any(|human| *human == normalized_login(login))
    })
}

/// Why a stamped `session` does not admit an App APPROVE under the base's
/// [`STAMP_SESSIONS_KEY`] `patterns` (lower-cased globs), or `None`: no
/// stamp at all, or a session no pattern matches (case-blind).
fn stamp_session_refusal(
    session: Option<&str>,
    patterns: &[String],
) -> Option<(&'static str, String)> {
    let Some(session) = session else {
        return Some(("no_stamp", "it has no `ghapp` session stamp".to_owned()));
    };
    let lowered = session.to_ascii_lowercase();
    if patterns.iter().any(|pattern| glob_match(pattern, &lowered)) {
        return None;
    }
    Some((
        "unlisted_stamp_session",
        format!(
            "its stamp session {session} is not one of the base's `{STAMP_SESSIONS_KEY}` ({})",
            patterns.join(", ")
        ),
    ))
}

/// Why the fleet App's APPROVE in `record` does not count, or `None`.
///
/// Every agent posts as the same App, so the App's identity says nothing
/// about who reviewed: an APPROVE `ghapp` stamped with an `unattributed`
/// session never counts, nor, under the repository-side rule, one with no
/// stamp at all; on a host with a session allowlist every `session:` line
/// must be listed (and one must be present) and the single `ghapp` stamp must
/// come from the host those lines name; and on a host with a
/// signers file the body must carry a `reviewer: <name>` line naming an
/// allowed signer.
fn app_approval_refusal(record: &Value, policy: &ApprovalPolicy) -> Option<String> {
    app_approval_refusal_reason(record, policy).map(|(_, message)| message)
}

/// [`app_approval_refusal`] with a stable machine token for the reason, so a
/// report can name the exclusion without parsing the sentence.
fn app_approval_refusal_reason(
    record: &Value,
    policy: &ApprovalPolicy,
) -> Option<(&'static str, String)> {
    let body = record
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if noncanonical_stamp(body) {
        return Some((
            "noncanonical_stamp",
            "it carries a non-canonical session stamp".to_owned(),
        ));
    }
    let session = stamped_session(body);
    if session.as_deref() == Some("unattributed") {
        return Some((
            "unattributed",
            "its session stamp is unattributed".to_owned(),
        ));
    }
    // The repository-side rule: an APPROVE posted around ghapp's stamper
    // (stdin, a raw API call) names no session at all (tartci#623's copy,
    // stamp removed, still passed the review-verdict status).
    if policy.signer_source == SignerSource::Base && session.is_none() {
        return Some(("no_stamp", "it has no `ghapp` session stamp".to_owned()));
    }
    // The base's reviewer sessions, read by both rules: a `reviewer:` line
    // and an agent id are text any lane can write (pulp#11407's authoring
    // session signed `reviewer: pulp-review` under its own session), but a
    // reviewer run's session id is minted for that run.
    if let Some(patterns) = &policy.stamp_sessions
        && let Some(refusal) = stamp_session_refusal(session.as_deref(), patterns)
    {
        return Some(refusal);
    }
    // Host-local: the repository-side rule has no host to read.
    if policy.signer_source == SignerSource::Host
        && let Some(refusal) =
            session_refusal(body, host_sessions().as_deref(), &host_session_hosts())
    {
        return Some(("session_not_allowed", refusal));
    }
    if policy.signer_source == SignerSource::Base && policy.signers.is_none() {
        return Some((
            "no_signer_list",
            format!(
                "no signer list is configured on the base branch (`[{CONFIG_TABLE}] {SIGNERS_KEY}`)"
            ),
        ));
    }
    let signers = policy.signers.as_ref()?;
    let pattern = Regex::new(r"(?m)^[ \t]*reviewer:[ \t]*([A-Za-z0-9._-]+)[ \t]*$")
        .expect("signer pattern compiles");
    let signed: Vec<String> = pattern
        .captures_iter(body)
        .filter_map(|capture| capture.get(1))
        .map(|name| name.as_str().to_ascii_lowercase())
        .collect();
    if signed.is_empty() {
        return Some((
            "no_signer_line",
            "it has no `reviewer: <name>` line".to_owned(),
        ));
    }
    let matching: Vec<&String> = signed
        .iter()
        .filter(|name| signers.contains(name))
        .collect();
    if matching.is_empty() {
        return Some((
            "uncounted_signer",
            format!(
                "its signer {} is not one of {}",
                signed.last().map_or("", String::as_str),
                if signers.is_empty() {
                    "nobody".to_owned()
                } else {
                    signers.join(", ")
                }
            ),
        ));
    }
    if !policy.signer_identities.is_empty() {
        let Some(identity) = stamped_identity(body) else {
            return Some((
                "unbound_identity",
                "its ghapp stamp has no reviewer agent identity".to_owned(),
            ));
        };
        let bound = matching.iter().any(|name| {
            policy
                .signer_identities
                .get(*name)
                .is_some_and(|allowed| allowed.iter().any(|value| value == &identity))
        });
        if !bound {
            let name = matching.last().map_or("", |value| value.as_str());
            if !policy.signer_identities.contains_key(name) {
                return Some((
                    "unbound_identity",
                    format!("its signer {name} has no base identity binding"),
                ));
            }
            return Some((
                "unbound_identity",
                format!("its signer {name} is not bound to stamped identity {identity}"),
            ));
        }
    }
    None
}

/// Whether `record`'s `verdict` counts under `policy`: a HOLD from any
/// counting reviewer, an approval only from an allowed approver.
fn verdict_counts(
    record: &Value,
    verdict: Verdict,
    policy: &ApprovalPolicy,
    author: Option<&str>,
) -> bool {
    reviewer_allowed(record, policy, author)
        && (verdict == Verdict::Hold || approver_allowed(record, policy))
}

/// Return audit labels for reviewer text that was deliberately ignored.
///
/// These labels are kept separate from the gate decision so a stale HOLD or
/// an unstructured prose mention cannot accidentally block a newer head while
/// remaining visible in the enqueue receipt's evidence trail.
pub fn verdict_audit_events(
    head: &str,
    reviews: &[Value],
    comments: &[Value],
    policy: &ApprovalPolicy,
    author: Option<&str>,
) -> Vec<String> {
    let mut events = Vec::new();
    for record in reviews.iter().chain(comments) {
        let approves = record
            .get("state")
            .and_then(Value::as_str)
            .is_some_and(|state| state.eq_ignore_ascii_case("APPROVED"))
            || record
                .get("body")
                .and_then(Value::as_str)
                .and_then(marker_verdict)
                .is_some_and(|(verdict, _)| verdict == Verdict::Approve);
        if approves
            && reviewer_allowed(record, policy, author)
            && !approver_allowed(record, policy)
            && let Some(login) = login(record)
        {
            events.push(if comment_edited(record) {
                format!("excluded_edited_approval:{login}")
            } else if is_fleet_author(login) {
                format!(
                    "excluded_app_approval:{}",
                    app_approval_refusal(record, policy).unwrap_or_default()
                )
            } else {
                format!("excluded_human_approval:{login}")
            });
        }
    }
    if let Some(hold) = head_hold(head, reviews, comments, policy, author) {
        // An APPROVE that would have counted, on a head a HOLD names: say
        // why the pass ignores it.
        let approves_head = |record: &Value| {
            let names_head = record
                .get("state")
                .and_then(Value::as_str)
                .is_some_and(|state| state.eq_ignore_ascii_case("APPROVED"))
                && record
                    .get("commit_id")
                    .and_then(Value::as_str)
                    .is_some_and(|commit| commit.eq_ignore_ascii_case(head))
                || record
                    .get("body")
                    .and_then(Value::as_str)
                    .is_some_and(|body| marker_names_head(body, head));
            names_head && verdict_counts(record, Verdict::Approve, policy, author)
        };
        let holder = describe_hold(hold);
        if reviews.iter().chain(comments).any(approves_head) {
            events.push(format!("excluded_approval:head {holder}"));
        }
        events.push(format!("head_held:{holder}"));
    }
    for comment in comments {
        if !reviewer_allowed(comment, policy, author) {
            continue;
        }
        let Some(body) = comment.get("body").and_then(Value::as_str) else {
            continue;
        };
        if let Some((Verdict::Hold, marker_head)) = marker_verdict(body)
            && !marker_head.eq_ignore_ascii_case(head)
        {
            events.push("stale_hold".to_owned());
        } else if marker_verdict(body).is_none()
            && body.lines().any(|line| {
                let upper = line.to_ascii_uppercase();
                upper.contains("HOLD") || upper.contains("CHANGES REQUESTED")
            })
        {
            events.push("unstructured_hold_mention".to_owned());
        }
    }
    for review in reviews {
        if !reviewer_allowed(review, policy, author) {
            continue;
        }
        let Some(state) = review.get("state").and_then(Value::as_str) else {
            continue;
        };
        if state.eq_ignore_ascii_case("CHANGES_REQUESTED")
            && review
                .get("commit_id")
                .and_then(Value::as_str)
                .is_some_and(|commit| !commit.eq_ignore_ascii_case(head))
        {
            events.push("stale_hold".to_owned());
        }
    }
    events
}

/// The newest approval of `head`, given reviews and comments flattened to
/// `{login, type, at, state, commit_id}` / `{login, type, at, body}` records.
///
/// `newer_than` drops approvals given at or before that instant; an approval
/// whose time is unreadable cannot prove it is newer and is dropped too.
#[must_use]
pub fn find_approval(
    head: &str,
    reviews: &[Value],
    comments: &[Value],
    policy: &ApprovalPolicy,
    newer_than: Option<DateTime<Utc>>,
) -> Option<Approval> {
    find_approval_for_author(head, reviews, comments, policy, newer_than, None)
}

fn find_approval_for_author(
    head: &str,
    reviews: &[Value],
    comments: &[Value],
    policy: &ApprovalPolicy,
    newer_than: Option<DateTime<Utc>>,
    author: Option<&str>,
) -> Option<Approval> {
    let fresh =
        |record: &Value| newer_than.is_none_or(|floor| at(record).is_some_and(|at| at > floor));
    let review = reviews.iter().rev().find(|review| {
        fresh(review)
            && verdict_counts(review, Verdict::Approve, policy, author)
            && review
                .get("state")
                .and_then(Value::as_str)
                .is_some_and(|state| state.eq_ignore_ascii_case("APPROVED"))
            && review
                .get("commit_id")
                .and_then(Value::as_str)
                .is_some_and(|commit| commit.eq_ignore_ascii_case(head))
    });
    if let Some(login) = review.and_then(login) {
        return Some(Approval::Review {
            login: login.to_owned(),
            performed_via_github_app_id: review
                .and_then(|review| review.get("performed_via_github_app_id"))
                .and_then(Value::as_u64),
        });
    }
    comments
        .iter()
        .rev()
        .find(|comment| {
            fresh(comment)
                && verdict_counts(comment, Verdict::Approve, policy, author)
                && comment
                    .get("body")
                    .and_then(Value::as_str)
                    .is_some_and(|body| marker_names_head(body, head))
        })
        .and_then(|comment| {
            Some(Approval::Marker {
                login: login(comment)?.to_owned(),
                comment_id: comment.get("id").and_then(Value::as_u64),
                performed_via_github_app_id: comment
                    .get("performed_via_github_app_id")
                    .and_then(Value::as_u64),
            })
        })
}

/// Whether the head may be armed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "gate", rename_all = "snake_case")]
pub enum HeadGate {
    /// The repository does not require approval.
    NotRequired,
    /// Approved; arm it.
    Approved {
        /// Who approved, and how.
        approval: Approval,
    },
    /// No approval names this head.
    NotApproved {
        /// The head that needs one.
        head: String,
    },
    /// The approval deciding this head was posted by the agent now arming
    /// it (both stamped with the same [`AGENT_ENV`] id): an agent cannot
    /// approve its own landing.
    SelfApproved {
        /// The head.
        head: String,
        /// The agent that both approved and armed.
        agent: String,
    },
    /// The queue removed this head [`EJECTION_CAP`] or more times and no
    /// approval followed the last removal.
    EjectionCap {
        /// The head.
        head: String,
        /// Every removal of it, oldest first.
        ejections: Vec<Ejection>,
    },
    /// The base takes authorization from the fleet's admission check
    /// ([`guard`]) and that check does not admit this head.
    NotAdmitted {
        /// The head.
        head: String,
        /// Why: no run yet, a refusing run, or an unusable policy.
        detail: String,
    },
    /// Every approval that would decide this head was posted at or before
    /// the pull request's latest base change ([`base_change`]): it was given
    /// against another base, so it is void.
    BaseChanged {
        /// The head.
        head: String,
        /// The latest base change.
        change: BaseChange,
    },
    /// A required trusted signal ([`trusted_signal`]) on this head does not
    /// come from its own workflow's successful run on this exact head.
    UntrustedSignal {
        /// The head.
        head: String,
        /// Which signal, and why it does not count.
        detail: String,
    },
}

impl HeadGate {
    /// Whether arming may proceed.
    #[must_use]
    pub const fn allows(&self) -> bool {
        matches!(self, Self::NotRequired | Self::Approved { .. })
    }

    /// One line for the ship transcript or the steward report.
    #[must_use]
    pub fn explain(&self) -> String {
        match self {
            Self::NotRequired => "this repository does not require head approval".to_owned(),
            Self::Approved { approval } => format!("the head carries {}", approval.describe()),
            Self::NotApproved { head } => format!(
                "head {} carries no approval: it needs a comment whose last line is \
                 `verdict: APPROVE head:{head}` or `reviewed: {head}`, or an APPROVED review \
                 on that commit, from a listed reviewer, or where none is listed from the \
                 fleet App (a `ghapp` verdict comment) or a human the base lists in \
                 `[auto_merge] human_reviewers`, never the PR author, and no HOLD naming \
                 it: a HOLD makes its head un-approvable, so a held head needs a new \
                 push. This repository arms only approved heads; left disarmed until a \
                 reviewer posts that verdict",
                short(head)
            ),
            Self::SelfApproved { head, agent } => format!(
                "the approval of head {} was posted by this same agent ({agent}); an agent \
                 cannot approve its own landing. Left disarmed until another agent approves \
                 it",
                short(head)
            ),
            Self::BaseChanged { head, change } => format!(
                "the approval of head {} is void (approval_void:base_changed): {} after it \
                 was approved, and an approval counts only for the base it was given \
                 against. Re-review against the new base: a reviewer posts a new verdict \
                 naming this head",
                short(head),
                change.describe()
            ),
            Self::UntrustedSignal { head, detail } => format!(
                "head {} is not admitted: {detail}. This repository requires that signal from \
                 its own workflow's successful run on this exact head",
                short(head)
            ),
            Self::NotAdmitted { head, detail } => format!(
                "head {} is not admitted: {detail}. This base takes authorization from the \
                 fleet's admission check only; reviewer comments do not count",
                short(head)
            ),
            Self::EjectionCap { head, ejections } => format!(
                "the merge queue removed head {} {} times ({}), and no approval followed the \
                 last removal; left disarmed until a reviewer approves it again or a new head \
                 is pushed",
                short(head),
                ejections.len(),
                ejections
                    .iter()
                    .map(|ejection| format!("{}: {}", ejection.reason, ejection.cause))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        }
    }
}

fn short(head: &str) -> &str {
    head.get(..12).unwrap_or(head)
}

/// Decide from already-read facts.
#[must_use]
pub fn decide(
    policy: &ApprovalPolicy,
    head: &str,
    reviews: &[Value],
    comments: &[Value],
    queue: &Value,
) -> HeadGate {
    decide_excusing(policy, head, reviews, comments, queue, false)
}

/// [`decide`], leaving the latest removal out of [`EJECTION_CAP`] when
/// `latest_was_interruption`: a removal the classifier proved was an
/// interruption ([`crate::environment_requeue::RequeueClass::Interruption`])
/// says nothing against the head, so it must not cost the head its approval.
/// The interruption allowance is bounded on its own
/// ([`crate::environment_requeue::INTERRUPTION_REARM_LIMIT`]).
#[must_use]
pub fn decide_excusing(
    policy: &ApprovalPolicy,
    head: &str,
    reviews: &[Value],
    comments: &[Value],
    queue: &Value,
    latest_was_interruption: bool,
) -> HeadGate {
    decide_for_author(
        policy,
        head,
        reviews,
        comments,
        queue,
        latest_was_interruption,
        None,
    )
}

/// The first counting HOLD naming `head`, review or comment, if any.
///
/// A HOLD makes its head un-approvable: no APPROVE naming the same head, from
/// any reviewer, earlier or later, counts against it. Only a new head (a
/// push) can be approved. The queue-arm guard's `_latest_on` is the same.
pub(crate) fn head_hold<'a>(
    head: &str,
    reviews: &'a [Value],
    comments: &'a [Value],
    policy: &ApprovalPolicy,
    author: Option<&str>,
) -> Option<&'a Value> {
    let review = reviews.iter().find(|review| {
        review
            .get("commit_id")
            .and_then(Value::as_str)
            .is_some_and(|commit| commit.eq_ignore_ascii_case(head))
            && review
                .get("state")
                .and_then(Value::as_str)
                .is_some_and(|state| state.eq_ignore_ascii_case("CHANGES_REQUESTED"))
            && verdict_counts(review, Verdict::Hold, policy, author)
    });
    review.or_else(|| {
        comments.iter().find(|comment| {
            comment
                .get("body")
                .and_then(Value::as_str)
                .and_then(marker_verdict)
                .is_some_and(|(verdict, marker_head)| {
                    verdict == Verdict::Hold && marker_head.eq_ignore_ascii_case(head)
                })
                && verdict_counts(comment, Verdict::Hold, policy, author)
        })
    })
}

/// `held by <signer> at <comment|review> <id>` for a HOLD record: the `reviewer:` signer line
/// when the body carries one, else the login; the comment or review id.
fn describe_hold(record: &Value) -> String {
    let signer = hold_signer(record);
    let place = match record.get("id").and_then(Value::as_u64) {
        Some(id) if record.get("state").is_some() => format!("review {id}"),
        Some(id) => format!("comment {id}"),
        None => record
            .get("at")
            .and_then(Value::as_str)
            .map_or_else(|| "an unrecorded time".to_owned(), str::to_owned),
    };
    format!("held by {signer} at {place}")
}

/// Who holds a HOLD record: its `reviewer:` signer line when the body carries
/// one, else the login.
fn hold_signer(record: &Value) -> String {
    record
        .get("body")
        .and_then(Value::as_str)
        .and_then(|body| {
            Regex::new(r"(?m)^[ \t]*reviewer:[ \t]*([A-Za-z0-9._-]+)[ \t]*$")
                .expect("signer pattern compiles")
                .captures_iter(body)
                .filter_map(|capture| capture.get(1))
                .last()
                .map(|name| name.as_str().to_ascii_lowercase())
        })
        .or_else(|| login(record).map(str::to_owned))
        .unwrap_or_else(|| "an unknown reviewer".to_owned())
}

fn latest_verdict(
    head: &str,
    reviews: &[Value],
    comments: &[Value],
    policy: &ApprovalPolicy,
    author: Option<&str>,
) -> Option<Verdict> {
    // A HOLD is final for its head: no approval, earlier or later, outranks it.
    if head_hold(head, reviews, comments, policy, author).is_some() {
        return Some(Verdict::Hold);
    }
    let review_events = reviews.iter().filter_map(|review| {
        if !review
            .get("commit_id")
            .and_then(Value::as_str)
            .is_some_and(|commit| commit.eq_ignore_ascii_case(head))
        {
            return None;
        }
        let state = review.get("state")?.as_str()?;
        if !state.eq_ignore_ascii_case("APPROVED") {
            return None;
        }
        verdict_counts(review, Verdict::Approve, policy, author).then_some(Verdict::Approve)
    });
    let comment_events = comments.iter().filter_map(|comment| {
        let (verdict, marker_head) = marker_verdict(comment.get("body")?.as_str()?)?;
        if marker_head != head.to_ascii_lowercase()
            || !verdict_counts(comment, verdict, policy, author)
        {
            return None;
        }
        Some(verdict)
    });
    review_events.chain(comment_events).next()
}

pub(crate) fn decide_for_author(
    policy: &ApprovalPolicy,
    head: &str,
    reviews: &[Value],
    comments: &[Value],
    queue: &Value,
    latest_was_interruption: bool,
    author: Option<&str>,
) -> HeadGate {
    if !policy.source.is_comments() {
        // Comments never authorize a guard-mode head; only
        // [`guard::evaluate`], which reads the admission check, can.
        return HeadGate::NotAdmitted {
            head: head.to_owned(),
            detail: "judged from comments under a guard-mode policy".to_owned(),
        };
    }
    if !policy.required {
        return HeadGate::NotRequired;
    }
    if latest_verdict(head, reviews, comments, policy, author) == Some(Verdict::Hold) {
        return HeadGate::NotApproved {
            head: head.to_owned(),
        };
    }
    let mut ejections = head_ejections(queue, head);
    if latest_was_interruption {
        ejections.pop();
    }
    if ejections.len() >= EJECTION_CAP {
        // An unreadable removal time leaves no floor an approval can be
        // proven newer than, so nothing passes it.
        let floor = ejections
            .last()
            .and_then(|ejection| ejection.at.as_deref())
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .map_or(DateTime::<Utc>::MAX_UTC, |at| at.with_timezone(&Utc));
        return match find_approval_for_author(head, reviews, comments, policy, Some(floor), author)
        {
            Some(approval) => HeadGate::Approved { approval },
            None => HeadGate::EjectionCap {
                head: head.to_owned(),
                ejections,
            },
        };
    }
    let gate = match find_approval_for_author(head, reviews, comments, policy, None, author) {
        Some(approval) => HeadGate::Approved { approval },
        None => HeadGate::NotApproved {
            head: head.to_owned(),
        },
    };
    refuse_self_approval(gate, head, comments)
}

/// `gate`, or [`HeadGate::SelfApproved`] when its approval is a marker
/// comment stamped with this process's agent id. Reviews, markers without an
/// agent stamp, and an arming process without an agent id pass unchanged; a
/// shared session id never refuses.
fn refuse_self_approval(gate: HeadGate, head: &str, comments: &[Value]) -> HeadGate {
    let HeadGate::Approved { approval } = &gate else {
        return gate;
    };
    let mut approval = approval;
    while let Approval::Carried {
        approval: inner, ..
    } = approval
    {
        approval = inner;
    }
    let Approval::Marker {
        comment_id: Some(id),
        ..
    } = approval
    else {
        return gate;
    };
    let Some(mine) = arming_agent() else {
        return gate;
    };
    let stamped = comments
        .iter()
        .find(|comment| comment.get("id").and_then(Value::as_u64) == Some(*id))
        .and_then(|comment| comment.get("body").and_then(Value::as_str))
        .and_then(stamped_agent);
    if stamped.as_deref() == Some(mine.as_str()) {
        return HeadGate::SelfApproved {
            head: head.to_owned(),
            agent: mine,
        };
    }
    gate
}

/// Read the policy from `base` on GitHub. A missing file is the default.
///
/// # Errors
///
/// When the file exists but cannot be read or parsed: an unreadable policy is
/// not an absent one.
fn read_policy_inner(
    run_gh: RunGh<'_>,
    repo: &str,
    base: &str,
    missing_is_error: bool,
    host_default: bool,
) -> Result<ApprovalPolicy, PolicyReadError> {
    let raw = match run_gh(&[
        "api".to_owned(),
        "-H".to_owned(),
        "Accept: application/vnd.github.raw+json".to_owned(),
        format!("repos/{repo}/contents/{CONFIG_PATH}?ref={base}"),
    ]) {
        Ok(raw) => raw,
        Err(detail) if is_clean_not_found(&detail) => {
            if host_default && requires_review_by_default(repo) {
                let mut policy = ApprovalPolicy::without_config(repo, host_default);
                policy.signers = policy.signers.or_else(|| host_signers(repo));
                return Ok(policy);
            }
            if missing_is_error {
                // Absence is acted on (the steward dequeues on it), so one
                // 404 is not enough: a second, independent read must agree.
                return Err(match confirm_config_absent(run_gh, repo, base) {
                    Ok(()) => PolicyReadError::Absent(format!(
                        "{CONFIG_PATH} on {base} is absent; approval policy is required"
                    )),
                    Err(why) => PolicyReadError::Unreadable(format!(
                        "{CONFIG_PATH} on {base} read as absent, but the absence is \
                         unconfirmed ({why}); approval policy is required"
                    )),
                });
            }
            return Ok(ApprovalPolicy::default());
        }
        Err(detail) => {
            return Err(PolicyReadError::Unreadable(format!(
                "{CONFIG_PATH} on {base} unreadable: {detail}"
            )));
        }
    };
    let table = raw.parse::<toml::Table>().map_err(|error| {
        PolicyReadError::Unreadable(format!("{CONFIG_PATH} on {base} does not parse: {error}"))
    })?;
    signers_shape(&table).map_err(|error| {
        PolicyReadError::Unreadable(format!("{CONFIG_PATH} on {base}: {error}"))
    })?;
    signer_identities_shape(&table).map_err(|error| {
        PolicyReadError::Unreadable(format!("{CONFIG_PATH} on {base}: {error}"))
    })?;
    stamp_sessions_shape(&table).map_err(|error| {
        PolicyReadError::Unreadable(format!("{CONFIG_PATH} on {base}: {error}"))
    })?;
    fleet_review_required_shape(&table).map_err(|error| {
        PolicyReadError::Unreadable(format!("{CONFIG_PATH} on {base}: {error}"))
    })?;
    guard::source_from_section(table.get(CONFIG_TABLE).and_then(toml::Value::as_table)).map_err(
        |error| PolicyReadError::Unreadable(format!("{CONFIG_PATH} on {base}: {error}")),
    )?;
    let mut policy = ApprovalPolicy::from_table_for_repo(&table, repo, host_default);
    policy.signers = policy.signers.or_else(|| host_signers(repo));
    policy
        .validate()
        .map(|()| policy)
        .map_err(PolicyReadError::Unreadable)
}

/// The `stderr` part of a `gh` failure message, which
/// [`crate::cloud::GitHubError`] formats as `gh <args> failed with status
/// <code>: <stderr>`; the whole message when it has no such prefix. The args
/// name the repository, path and ref, so nothing about the HTTP outcome may be
/// read from them.
#[must_use]
pub fn gh_error_stderr(detail: &str) -> &str {
    const MARK: &str = " failed with status ";
    detail
        .find(MARK)
        .and_then(|index| detail[index + MARK.len()..].split_once(": "))
        .map_or(detail, |(_, stderr)| stderr)
}

/// The HTTP status `gh` reported in the stderr part of `detail`
/// (`(HTTP 404)` or `HTTP 502:`), never one appearing in the command's own
/// arguments.
#[must_use]
pub fn gh_error_http_status(detail: &str) -> Option<u16> {
    // `gh` prints both `gh: Not Found (HTTP 404)` and `HTTP 502: Bad Gateway`.
    let pattern = Regex::new(r"\(HTTP (\d{3})\)|\bHTTP (\d{3}):").expect("status pattern compiles");
    pattern
        .captures_iter(gh_error_stderr(detail))
        .last()
        .and_then(|capture| capture.get(1).or_else(|| capture.get(2)))
        .and_then(|status| status.as_str().parse().ok())
}

/// Words that mark a 404 as a credential failure (an App installation or
/// token that could not be minted) rather than a missing resource.
const CREDENTIAL_FAILURE_MARKERS: &[&str] = &[
    "installation",
    "access_token",
    "token",
    "credential",
    "ghapp",
    "bad credentials",
];

/// Whether `detail` is `gh api`'s own plain not-found answer for the
/// requested resource: `gh: Not Found (HTTP 404)` in stderr, and nothing that
/// marks it as a credential or installation failure.
#[must_use]
pub fn is_clean_not_found(detail: &str) -> bool {
    let stderr = gh_error_stderr(detail);
    let lowered = stderr.to_ascii_lowercase();
    gh_error_http_status(detail) == Some(404)
        && stderr
            .lines()
            .any(|line| line.trim() == "gh: Not Found (HTTP 404)")
        && !CREDENTIAL_FAILURE_MARKERS
            .iter()
            .any(|marker| lowered.contains(marker))
}

/// Confirm a config 404 with a second, independent read: the base branch must
/// be readable with the same credentials, and the `.shipyard` directory on it
/// must either be absent too or list no `config.toml`.
fn confirm_config_absent(run_gh: RunGh<'_>, repo: &str, base: &str) -> Result<(), String> {
    let branch = run_gh(&[
        "api".to_owned(),
        format!("repos/{repo}/branches/{base}"),
        "--jq".to_owned(),
        ".name".to_owned(),
    ])
    .map_err(|detail| format!("base branch unreadable: {}", gh_error_stderr(&detail)))?;
    if branch.trim() != base {
        return Err(format!("base branch read back as {:?}", branch.trim()));
    }
    let (directory, file) = CONFIG_PATH
        .rsplit_once('/')
        .unwrap_or((".shipyard", "config.toml"));
    match run_gh(&[
        "api".to_owned(),
        format!("repos/{repo}/contents/{directory}?ref={base}"),
        "--jq".to_owned(),
        ".[].name".to_owned(),
    ]) {
        Ok(names) if names.lines().any(|name| name.trim() == file) => {
            Err(format!("{directory} on {base} lists {file}"))
        }
        Ok(_) => Ok(()),
        Err(detail) if is_clean_not_found(&detail) => Ok(()),
        Err(detail) => Err(format!(
            "{directory} on {base} unreadable: {}",
            gh_error_stderr(&detail)
        )),
    }
}

/// Why [`read_policy_required`] produced no policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PolicyReadError {
    /// A successful read found no config on the base: positive evidence that
    /// no approval policy admits anything there.
    Absent(String),
    /// The config could not be read, or does not parse or validate.
    Unreadable(String),
}

impl std::fmt::Display for PolicyReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent(message) | Self::Unreadable(message) => formatter.write_str(message),
        }
    }
}

impl From<PolicyReadError> for String {
    fn from(error: PolicyReadError) -> Self {
        error.to_string()
    }
}

/// Read the policy from `base` on GitHub, treating a missing file as default.
pub fn read_policy(run_gh: RunGh<'_>, repo: &str, base: &str) -> Result<ApprovalPolicy, String> {
    read_policy_inner(run_gh, repo, base, false, host_review_default()).map_err(String::from)
}

/// Read the policy as the repository-side rule, with no host in it: review
/// is on for [`REVIEW_REQUIRED_REPOS`] whatever this host's opt-out says
/// (`shipyard review-verdict`).
///
/// # Errors
///
/// When the config exists but cannot be read or parsed.
pub fn read_policy_repository_side(
    run_gh: RunGh<'_>,
    repo: &str,
    base: &str,
) -> Result<ApprovalPolicy, String> {
    let mut policy = read_policy_inner(run_gh, repo, base, false, true).map_err(String::from)?;
    // No host's signers file reaches the repository-side rule: only the base
    // config's list, and with none listed no App APPROVE counts.
    policy.signers = read_base_signers(run_gh, repo, base)?;
    policy.signer_source = SignerSource::Base;
    Ok(policy)
}

/// The base config's own `[auto_merge] reviewer_signers`, ignoring any host.
fn read_base_signers(
    run_gh: RunGh<'_>,
    repo: &str,
    base: &str,
) -> Result<Option<Vec<String>>, String> {
    match run_gh(&[
        "api".to_owned(),
        "-H".to_owned(),
        "Accept: application/vnd.github.raw+json".to_owned(),
        format!("repos/{repo}/contents/{CONFIG_PATH}?ref={base}"),
    ]) {
        Ok(raw) => Ok(ApprovalPolicy::from_table(
            &raw.parse::<toml::Table>()
                .map_err(|error| format!("{CONFIG_PATH} on {base} does not parse: {error}"))?,
        )
        .signers),
        Err(detail) if detail.contains("404") || detail.contains("Not Found") => Ok(None),
        Err(detail) => Err(format!("{CONFIG_PATH} on {base} unreadable: {detail}")),
    }
}

/// Read the policy for the steward enqueue gate, where absence is unsafe.
///
/// # Errors
///
/// [`PolicyReadError::Absent`] when a successful read found no config (and the
/// repository has no built-in default); [`PolicyReadError::Unreadable`] for
/// any other failure.
pub fn read_policy_required(
    run_gh: RunGh<'_>,
    repo: &str,
    base: &str,
) -> Result<ApprovalPolicy, PolicyReadError> {
    read_policy_inner(run_gh, repo, base, true, host_review_default())
}

/// A review as the gate reads it.
const REVIEW_RECORD_JQ: &str = ".[] | {id: .id, login: .user.login, type: .user.type, association: .author_association, at: .submitted_at, state: .state, commit_id: .commit_id, body: .body, performed_via_github_app_id: .performed_via_github_app.id}";
/// A comment as the gate reads it.
/// `updated_at` is load-bearing: without it [`comment_edited`] cannot see an
/// edit.
pub(crate) const COMMENT_RECORD_JQ: &str = ".[] | {id: .id, node_id: .node_id, login: .user.login, type: .user.type, association: .author_association, at: .created_at, updated_at: .updated_at, body: .body, performed_via_github_app_id: .performed_via_github_app.id}";

fn read_records(run_gh: RunGh<'_>, path: &str, jq: &str) -> Result<Vec<Value>, String> {
    let raw = run_gh(&[
        "api".to_owned(),
        "--paginate".to_owned(),
        path.to_owned(),
        "--jq".to_owned(),
        jq.to_owned(),
    ])?;
    raw.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line).map_err(|error| format!("malformed {path} record: {error}"))
        })
        .collect()
}

/// Read one page with edit history so the wait can judge the same records
/// without a follow-up comment read. A truncated history may hide a HOLD.
fn read_wait_comments(
    run_gh: RunGh<'_>,
    repo: &str,
    pr: u64,
    head: &str,
) -> Result<Vec<Value>, String> {
    const QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){headRefOid comments(last:100){pageInfo{hasPreviousPage} nodes{id fullDatabaseId author{__typename login} authorAssociation createdAt updatedAt lastEditedAt body}}}}}";
    let (owner, name) = repo.split_once('/').ok_or("invalid repository slug")?;
    let raw = run_gh(&[
        "api".to_owned(),
        "graphql".to_owned(),
        "-f".to_owned(),
        format!("query={QUERY}"),
        "-f".to_owned(),
        format!("owner={owner}"),
        "-f".to_owned(),
        format!("name={name}"),
        "-F".to_owned(),
        format!("number={pr}"),
    ])?;
    let answer: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
    let pull = answer
        .pointer("/data/repository/pullRequest")
        .filter(|_| answer.get("errors").is_none_or(Value::is_null))
        .filter(|pull| pull.get("headRefOid").and_then(Value::as_str) == Some(head))
        .ok_or("comment read did not confirm the pull request head")?;
    if pull.pointer("/comments/pageInfo/hasPreviousPage") != Some(&Value::Bool(false)) {
        return Err("comment history is incomplete".to_owned());
    }
    pull.pointer("/comments/nodes")
        .and_then(Value::as_array)
        .filter(|nodes| nodes.len() <= 100)
        .ok_or("comment records are unreadable")?
        .iter()
        .map(|record| {
            let id = record
                .get("fullDatabaseId")
                .and_then(Value::as_str)
                .and_then(|id| id.parse::<u64>().ok())
                .filter(|id| *id > 0)
                .ok_or("comment id is unreadable")?;
            let edited_at = record
                .get("lastEditedAt")
                .ok_or("comment edit history is unreadable")?;
            let comment = serde_json::json!({
                "id": id,
                "node_id": record["id"],
                "login": record["author"]["login"],
                "type": record["author"]["__typename"],
                "association": record["authorAssociation"],
                "at": record["createdAt"],
                "updated_at": record["updatedAt"],
                "last_edited_at": edited_at,
                "body": record["body"],
            });
            comment_edit_stamps(&comment)?;
            Ok(comment)
        })
        .collect()
}

/// Decide for one pull request, reading what the decision needs.
///
/// A repository that does not require approval costs one read.
///
/// # Errors
///
/// When a needed fact cannot be read. Callers must not arm on an error.
pub fn evaluate(
    run_gh: RunGh<'_>,
    repo: &str,
    pr: u64,
    head: &str,
    base: &str,
    queue: &Value,
) -> Result<HeadGate, String> {
    evaluate_excusing(run_gh, repo, pr, head, base, queue, false)
}

/// [`evaluate`] through [`decide_excusing`].
///
/// # Errors
///
/// When a needed fact cannot be read. Callers must not arm on an error.
pub fn evaluate_excusing(
    run_gh: RunGh<'_>,
    repo: &str,
    pr: u64,
    head: &str,
    base: &str,
    queue: &Value,
    latest_was_interruption: bool,
) -> Result<HeadGate, String> {
    let policy = read_policy(run_gh, repo, base)?;
    evaluate_excusing_with_policy(
        run_gh,
        repo,
        pr,
        head,
        &policy,
        queue,
        latest_was_interruption,
    )
}

/// [`evaluate_excusing`] under an already-read `policy`, so a caller can
/// choose how strictly the policy is read (for example
/// [`read_policy_required`], where an absent config is an error).
///
/// # Errors
///
/// When a needed fact cannot be read. Callers must not arm on an error.
pub fn evaluate_excusing_with_policy(
    run_gh: RunGh<'_>,
    repo: &str,
    pr: u64,
    head: &str,
    policy: &ApprovalPolicy,
    queue: &Value,
    latest_was_interruption: bool,
) -> Result<HeadGate, String> {
    if let Some((gate, _, _)) = guard::evaluate(
        run_gh,
        repo,
        head,
        &policy.source,
        queue,
        latest_was_interruption,
    )? {
        return trusted_signal::apply(run_gh, repo, pr, head, &policy.trusted_signals, gate);
    }
    if !policy.required {
        return trusted_signal::apply(
            run_gh,
            repo,
            pr,
            head,
            &policy.trusted_signals,
            HeadGate::NotRequired,
        );
    }
    let author = pr_author(run_gh, repo, pr, policy, None)?;
    let reviews = read_records(
        run_gh,
        &format!("repos/{repo}/pulls/{pr}/reviews"),
        REVIEW_RECORD_JQ,
    )?;
    let comments = read_records(
        run_gh,
        &format!("repos/{repo}/issues/{pr}/comments"),
        COMMENT_RECORD_JQ,
    )?;
    verdict_records_checked(&reviews, &comments, policy)
        .map_err(|error| format!("PR #{pr}'s verdicts are unreadable: {error}"))?;
    // An approval counts only for the base it was given against.
    let (reviews, comments, voided) = base_change::void_approvals(
        run_gh,
        repo,
        pr,
        head,
        reviews,
        comments,
        policy,
        author.as_deref(),
    )?;
    let gate = decide_for_author(
        policy,
        head,
        &reviews,
        &comments,
        queue,
        latest_was_interruption,
        author.as_deref(),
    );
    let input = CarryInput {
        repo,
        pr,
        head,
        reviews: &reviews,
        comments: &comments,
        policy,
        author: author.as_deref(),
    };
    let gate = with_carry(run_gh, &input, gate);
    let gate = with_rollup(run_gh, &input, gate);
    let allowed_by_comments = gate.allows();
    let gate = edit_checked(run_gh, head, &comments, gate)?;
    let edited_away = allowed_by_comments && !gate.allows();
    let gate = match (gate, voided) {
        (HeadGate::NotApproved { head }, Some(change))
            if !edited_away
                && head_hold(&head, &reviews, &comments, policy, author.as_deref()).is_none() =>
        {
            HeadGate::BaseChanged { head, change }
        }
        (gate, _) => gate,
    };
    trusted_signal::apply(run_gh, repo, pr, head, &policy.trusted_signals, gate)
}

/// The GraphQL query for one comment's edit history.
const COMMENT_EDIT_QUERY: &str =
    "query($id: ID!) { node(id: $id) { ... on IssueComment { lastEditedAt } } }";

/// `gate`, refused when the comment whose APPROVE decides it (directly or
/// carried) was ever edited by GraphQL's `lastEditedAt`.
///
/// REST times have one-second resolution, so an edit in the second the
/// comment was posted leaves `updated_at == created_at` ([`comment_edited`]);
/// `lastEditedAt` is set by any edit. The deciding record is a comment, read
/// through [`COMMENT_RECORD_JQ`], so it must carry a string `updated_at` and a
/// `node_id`: a record without either, or an unreadable answer, is an error,
/// never an approval.
fn edit_checked(
    run_gh: RunGh<'_>,
    head: &str,
    comments: &[Value],
    gate: HeadGate,
) -> Result<HeadGate, String> {
    let HeadGate::Approved { approval } = &gate else {
        return Ok(gate);
    };
    let mut deciding = approval;
    while let Approval::Carried {
        approval: inner, ..
    } = deciding
    {
        deciding = inner;
    }
    let Approval::Marker {
        comment_id: Some(id),
        ..
    } = deciding
    else {
        return Ok(gate);
    };
    let Some(record) = comments
        .iter()
        .find(|comment| comment.get("id").and_then(Value::as_u64) == Some(*id))
    else {
        return Err(format!(
            "approval comment {id} is not among the comments read"
        ));
    };
    if !matches!(comment_edit_stamps(record), Ok(Some(_))) {
        return Err(format!(
            "approval comment {id} carries no readable edit metadata (at, updated_at)"
        ));
    }
    if comment_was_edited(run_gh, record).map_err(|error| format!("approval {error}"))? {
        Ok(HeadGate::NotApproved {
            head: head.to_owned(),
        })
    } else {
        Ok(gate)
    }
}

/// Read edit history for the REST record's GraphQL node.
pub(crate) fn comment_was_edited(run_gh: RunGh<'_>, record: &Value) -> Result<bool, String> {
    if let Some(edited_at) = record.get("last_edited_at") {
        return match edited_at {
            Value::Null => Ok(false),
            Value::String(at) if DateTime::parse_from_rfc3339(at).is_ok() => Ok(true),
            _ => Err("issue comment edit history unreadable".to_owned()),
        };
    }
    let id = record
        .get("id")
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
        .ok_or("issue comment has no readable ID")?;
    let node_id = record
        .get("node_id")
        .and_then(Value::as_str)
        .filter(|node| !node.trim().is_empty())
        .ok_or_else(|| format!("issue comment {id} carries no node ID"))?;
    let answer = gh_json(
        run_gh,
        &[
            "api".to_owned(),
            "graphql".to_owned(),
            "-f".to_owned(),
            format!("query={COMMENT_EDIT_QUERY}"),
            "-f".to_owned(),
            format!("id={node_id}"),
        ],
    )
    .map_err(|error| format!("issue comment {id} edit history unreadable: {error}"))?;
    // Partial data next to errors is not an answer.
    if answer.get("errors").is_some_and(|errors| !errors.is_null()) {
        return Err(format!(
            "issue comment {id} edit history unreadable: {}",
            answer["errors"]
        ));
    }
    match answer.pointer("/data/node/lastEditedAt") {
        Some(Value::Null) => Ok(false),
        Some(Value::String(_)) => Ok(true),
        _ => Err(format!("issue comment {id} edit history unreadable")),
    }
}

/// The pull request's author, read when the policy turns on it: with no
/// reviewer listed, a verdict counts only from someone other than the author.
fn pr_author(
    run_gh: RunGh<'_>,
    repo: &str,
    pr: u64,
    policy: &ApprovalPolicy,
    known: Option<&str>,
) -> Result<Option<String>, String> {
    if let Some(known) = known
        && !is_login(known)
    {
        return Err(format!("PR #{pr} carried no canonical author login"));
    }
    if known.is_some() || !policy.any_reviewer_but_author || !policy.reviewer_logins.is_empty() {
        return Ok(known.map(str::to_owned));
    }
    let login = run_gh(&[
        "api".to_owned(),
        format!("repos/{repo}/pulls/{pr}"),
        "--jq".to_owned(),
        ".user.login".to_owned(),
    ])?;
    // `gh --jq` ends its answer with a newline; anything else is not a login.
    let login = login.strip_suffix('\n').unwrap_or(&login);
    if !is_login(login) {
        return Err(format!("PR #{pr} carried no canonical author login"));
    }
    Ok(Some(login.to_owned()))
}

/// [`evaluate`] with the policy already read, for a caller that reads the
/// queue state only when the policy needs it.
///
/// # Errors
///
/// When a needed fact cannot be read. Callers must not arm on an error.
pub fn evaluate_with_policy(
    run_gh: RunGh<'_>,
    repo: &str,
    pr: u64,
    head: &str,
    policy: &ApprovalPolicy,
    queue: &Value,
) -> Result<HeadGate, String> {
    evaluate_with_policy_for_author(run_gh, repo, pr, head, policy, queue, None)
}

/// Evaluate with the observed PR author available for self-review rejection.
pub fn evaluate_with_policy_for_author(
    run_gh: RunGh<'_>,
    repo: &str,
    pr: u64,
    head: &str,
    policy: &ApprovalPolicy,
    queue: &Value,
    author: Option<&str>,
) -> Result<HeadGate, String> {
    evaluate_with_policy_for_author_with_events(run_gh, repo, pr, head, policy, queue, author)
        .map(|(gate, _)| gate)
}

/// Evaluate and return ignored verdict evidence for the mutation receipt.
pub fn evaluate_with_policy_for_author_with_events(
    run_gh: RunGh<'_>,
    repo: &str,
    pr: u64,
    head: &str,
    policy: &ApprovalPolicy,
    queue: &Value,
    author: Option<&str>,
) -> Result<(HeadGate, Vec<String>), String> {
    evaluate_events(run_gh, repo, pr, head, policy, queue, author, true)
        .map(|(gate, events, _, _)| (gate, events))
}

/// [`evaluate_with_policy_for_author_with_events`], also naming why a refused
/// head is refused ([`ApprovalBlocker`]); `None` when the gate allows it. The
/// diagnosis reads nothing the gate did not already read.
pub fn evaluate_with_policy_for_author_with_diagnosis(
    run_gh: RunGh<'_>,
    repo: &str,
    pr: u64,
    head: &str,
    policy: &ApprovalPolicy,
    queue: &Value,
    author: Option<&str>,
) -> Result<(HeadGate, Vec<String>, Option<ApprovalBlocker>), String> {
    evaluate_with_hold_evidence(run_gh, repo, pr, head, policy, queue, author)
        .map(|(gate, events, blocker, _)| (gate, events, blocker))
}

pub(crate) type GateEvaluation = (
    HeadGate,
    Vec<String>,
    Option<ApprovalBlocker>,
    Option<HoldEvidence>,
);

pub(crate) fn evaluate_with_hold_evidence(
    run_gh: RunGh<'_>,
    repo: &str,
    pr: u64,
    head: &str,
    policy: &ApprovalPolicy,
    queue: &Value,
    author: Option<&str>,
) -> Result<GateEvaluation, String> {
    evaluate_events(run_gh, repo, pr, head, policy, queue, author, true)
}

/// [`evaluate_with_policy_for_author_with_events`]; `rollups` is false for a
/// rollup's own member, which is never itself a rollup.
#[allow(clippy::too_many_arguments)]
fn evaluate_events(
    run_gh: RunGh<'_>,
    repo: &str,
    pr: u64,
    head: &str,
    policy: &ApprovalPolicy,
    queue: &Value,
    author: Option<&str>,
    rollups: bool,
) -> Result<GateEvaluation, String> {
    let (gate, events, blocker, mut hold) =
        evaluate_events_by_source(run_gh, repo, pr, head, policy, queue, author, rollups)?;
    let gate = trusted_signal::apply(run_gh, repo, pr, head, &policy.trusted_signals, gate)?;
    let blocker = match &gate {
        HeadGate::UntrustedSignal { detail, .. } => {
            hold = None;
            Some(ApprovalBlocker::AdmissionMissing {
                detail: detail.clone(),
            })
        }
        _ => blocker,
    };
    Ok((gate, events, blocker, hold))
}

/// [`evaluate_events`] before the trusted signals are required.
#[allow(clippy::too_many_arguments)]
fn evaluate_events_by_source(
    run_gh: RunGh<'_>,
    repo: &str,
    pr: u64,
    head: &str,
    policy: &ApprovalPolicy,
    queue: &Value,
    author: Option<&str>,
    rollups: bool,
) -> Result<GateEvaluation, String> {
    if let Some(outcome) = guard::evaluate(run_gh, repo, head, &policy.source, queue, false)? {
        let (gate, events, blocker) = outcome;
        return Ok((gate, events, blocker, None));
    }
    if !policy.required {
        return Ok((HeadGate::NotRequired, Vec::new(), None, None));
    }
    let author = pr_author(run_gh, repo, pr, policy, author)?;
    let author = author.as_deref();
    let reviews = read_records(
        run_gh,
        &format!("repos/{repo}/pulls/{pr}/reviews"),
        REVIEW_RECORD_JQ,
    )?;
    let comments = if policy.inspect_optional_review {
        read_wait_comments(run_gh, repo, pr, head)?
    } else {
        read_records(
            run_gh,
            &format!("repos/{repo}/issues/{pr}/comments"),
            COMMENT_RECORD_JQ,
        )?
    };
    verdict_records_checked(&reviews, &comments, policy)
        .map_err(|error| format!("PR #{pr}'s verdicts are unreadable: {error}"))?;
    let all_comments = comments.clone();
    let comments = comments_after_head(run_gh, repo, head, comments)?;
    let events = verdict_audit_events(head, &reviews, &comments, policy, author);
    // The diagnosis of a refusal judges every record, voided ones included.
    let (judged_reviews, judged_comments) = (reviews.clone(), comments.clone());
    // An approval counts only for the base it was given against.
    let (reviews, comments, voided) =
        base_change::void_approvals(run_gh, repo, pr, head, reviews, comments, policy, author)?;
    let gate = decide_for_author(policy, head, &reviews, &comments, queue, false, author);
    let carry = CarryInput {
        repo,
        pr,
        head,
        reviews: &reviews,
        comments: &comments,
        policy,
        author,
    };
    let gate = if policy.inspect_optional_review {
        refuse_self_approval(gate, head, &comments)
    } else {
        let gate = refuse_self_approval(with_carry(run_gh, &carry, gate), head, &comments);
        if rollups {
            with_rollup(run_gh, &carry, gate)
        } else {
            gate
        }
    };
    let (allowed, gate) = (gate.allows(), edit_checked(run_gh, head, &comments, gate)?);
    let edited_away = allowed && !gate.allows();
    let gate = match (gate, voided) {
        // A HOLD is reported as a HOLD: only a new head moves it.
        (HeadGate::NotApproved { head }, Some(change))
            if !edited_away && head_hold(&head, &reviews, &comments, policy, author).is_none() =>
        {
            HeadGate::BaseChanged { head, change }
        }
        (gate, _) => gate,
    };
    let mut hold = None;
    let blocker = blocker::diagnose(
        &gate,
        &blocker::Records {
            head,
            reviews: &judged_reviews,
            comments: &judged_comments,
            all_comments: &all_comments,
            run_gh,
        },
        policy,
        author,
        &mut hold,
    );
    let blocker = if edited_away {
        hold = None;
        Some(ApprovalBlocker::Excluded {
            reason: "edited",
            detail: format!("{EDITED_REFUSAL} (GraphQL `lastEditedAt`)"),
            id: None,
            at: None,
        })
    } else {
        blocker
    };
    Ok((gate, events, blocker, hold))
}

fn comments_after_head(
    run_gh: RunGh<'_>,
    repo: &str,
    head: &str,
    comments: Vec<Value>,
) -> Result<Vec<Value>, String> {
    if comments.iter().any(|comment| {
        comment
            .get("body")
            .and_then(Value::as_str)
            .and_then(marker_verdict)
            .is_some_and(|(_, marker_head)| marker_head.eq_ignore_ascii_case(head))
    }) {
        let created_at = run_gh(&[
            "api".to_owned(),
            format!("repos/{repo}/commits/{head}"),
            "--jq".to_owned(),
            ".commit.committer.date".to_owned(),
        ])?
        .trim()
        .parse::<DateTime<Utc>>()
        .map_err(|error| format!("head commit timestamp unreadable: {error}"))?;
        Ok(comments
            .into_iter()
            .filter(|comment| at(comment).is_some_and(|comment_at| comment_at > created_at))
            .collect())
    } else {
        Ok(comments)
    }
}

/// One rollup member's gate ([`crate::rollup`]): this rule at its own exact
/// head, never as a rollup itself, and without logging a carry.
///
/// # Errors
///
/// When a needed fact cannot be read.
pub(crate) fn evaluate_member(
    run_gh: RunGh<'_>,
    repo: &str,
    pr: u64,
    head: &str,
    policy: &ApprovalPolicy,
) -> Result<HeadGate, String> {
    let mut policy = policy.clone();
    policy.dry_run = true;
    evaluate_events(run_gh, repo, pr, head, &policy, &Value::Null, None, false)
        .map(|(gate, _, _, _)| gate)
}

/// `gate`, or the acceptance of a rollup ([`crate::rollup::guard_accept`])
/// when no verdict names this head at all (so no HOLD either). Each member
/// is judged by this same rule at its own exact head, without logging a
/// carry. A refusal, or anything unreadable, leaves `gate`.
fn with_rollup(run_gh: RunGh<'_>, input: &CarryInput<'_>, gate: HeadGate) -> HeadGate {
    if !matches!(gate, HeadGate::NotApproved { .. })
        || latest_verdict(
            input.head,
            input.reviews,
            input.comments,
            input.policy,
            input.author,
        )
        .is_some()
    {
        return gate;
    }
    let member_gate = |number: u64, member_head: &str| {
        evaluate_member(run_gh, input.repo, number, member_head, input.policy)
    };
    match crate::rollup::guard_accept(
        run_gh,
        input.repo,
        input.pr,
        input.head,
        input.policy,
        &member_gate,
    ) {
        Ok(Some(rollup)) => HeadGate::Approved {
            approval: Approval::Rollup {
                members: rollup.members,
            },
        },
        _ => gate,
    }
}

/// What [`with_carry`] reads about one pull request.
struct CarryInput<'a> {
    repo: &'a str,
    pr: u64,
    head: &'a str,
    reviews: &'a [Value],
    comments: &'a [Value],
    policy: &'a ApprovalPolicy,
    author: Option<&'a str>,
}

/// Heads a counting verdict names, newest verdict first.
fn verdict_heads(input: &CarryInput<'_>) -> Vec<String> {
    let mut named: Vec<(Option<DateTime<Utc>>, String)> = Vec::new();
    for review in input.reviews {
        let verdict = if review
            .get("state")
            .and_then(Value::as_str)
            .is_some_and(|state| state.eq_ignore_ascii_case("APPROVED"))
        {
            Verdict::Approve
        } else {
            Verdict::Hold
        };
        if verdict_counts(review, verdict, input.policy, input.author)
            && let Some(commit) = review.get("commit_id").and_then(Value::as_str)
        {
            named.push((at(review), commit.to_ascii_lowercase()));
        }
    }
    for comment in input.comments {
        if let Some((verdict, head)) = comment
            .get("body")
            .and_then(Value::as_str)
            .and_then(marker_verdict)
            && verdict_counts(comment, verdict, input.policy, input.author)
        {
            named.push((at(comment), head));
        }
    }
    named.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let mut heads: Vec<String> = Vec::new();
    for (_, head) in named {
        if !heads.contains(&head) {
            heads.push(head);
        }
    }
    heads
}

/// `gate`, or an approval carried from an earlier head when no verdict names
/// this one and the newest approved earlier head reaches it by merge-only
/// updates with byte-identical own lines. Anything unreadable leaves `gate`.
fn with_carry(run_gh: RunGh<'_>, input: &CarryInput<'_>, gate: HeadGate) -> HeadGate {
    if !matches!(gate, HeadGate::NotApproved { .. }) {
        return gate;
    }
    let verdict = |head: &str| {
        latest_verdict(
            head,
            input.reviews,
            input.comments,
            input.policy,
            input.author,
        )
    };
    if verdict(input.head).is_some() {
        // A verdict names this head; only a newer verdict can change it.
        return gate;
    }
    let Some(from) = verdict_heads(input)
        .into_iter()
        .find(|head| !head.eq_ignore_ascii_case(input.head))
        .filter(|head| verdict(head) == Some(Verdict::Approve))
    else {
        return gate;
    };
    let Some(approval) = find_approval_for_author(
        &from,
        input.reviews,
        input.comments,
        input.policy,
        None,
        input.author,
    ) else {
        return gate;
    };
    if carry_limits(&from, input, Utc::now()).is_some() {
        return gate;
    }
    let excluded = input.policy.carry_excluded_paths();
    // The base the deciding approval's review was shown; a review object
    // records none, and then nothing carries.
    let reviewed_base = review_base::comment_review_base(input.comments, approval.comment_id());
    let try_rebase = || {
        rebase_carry(
            run_gh,
            input.repo,
            input.pr,
            &from,
            input.head,
            &excluded,
            reviewed_base.as_deref(),
        )
        .map(|record| {
            if !input.policy.dry_run {
                rebase::log_carry(input.repo, input.pr, &from, input.head, &record);
            }
            true
        })
    };
    let rebase = match input.policy.merge_carry.then(|| {
        merge_only_carry_record(
            run_gh,
            input.repo,
            input.pr,
            &from,
            input.head,
            &excluded,
            reviewed_base.as_deref(),
        )
    }) {
        Some(Ok(carry)) => {
            if !input.policy.dry_run {
                rebase::log_merge_carry(
                    input.repo,
                    input.pr,
                    &from,
                    input.head,
                    &carry,
                    approval.comment_id(),
                );
            }
            false
        }
        Some(Err(_)) | None if input.policy.rebase_carry || host_rebase_carry() => {
            match try_rebase() {
                Ok(carried) => carried,
                Err(_) => return gate,
            }
        }
        Some(Err(_)) | None => return gate,
    };
    HeadGate::Approved {
        approval: Approval::Carried {
            from_head: from,
            approval: Box::new(approval),
            rebase,
        },
    }
}

/// Why the approval of `from` may not carry at all, or `None`: its deciding
/// verdict says `carry: no`, or is older than [`MAX_CARRY_AGE_HOURS`]. The
/// Python guard's `carry_limits` is the same.
fn carry_limits(from: &str, input: &CarryInput<'_>, now: DateTime<Utc>) -> Option<String> {
    let deciding = input
        .reviews
        .iter()
        .filter(|review| {
            review
                .get("state")
                .and_then(Value::as_str)
                .is_some_and(|state| state.eq_ignore_ascii_case("APPROVED"))
                && review
                    .get("commit_id")
                    .and_then(Value::as_str)
                    .is_some_and(|commit| commit.eq_ignore_ascii_case(from))
        })
        .chain(input.comments.iter().filter(|comment| {
            comment
                .get("body")
                .and_then(Value::as_str)
                .and_then(marker_verdict)
                .is_some_and(|(verdict, head)| {
                    verdict == Verdict::Approve && head.eq_ignore_ascii_case(from)
                })
        }))
        .filter(|record| reviewer_allowed(record, input.policy, input.author))
        .max_by_key(|record| at(record));
    let Some(record) = deciding else {
        return Some("its verdict cannot be found".to_owned());
    };
    let Some(when) = at(record) else {
        return Some("the time of its verdict is unknown".to_owned());
    };
    if now - when > chrono::Duration::hours(MAX_CARRY_AGE_HOURS) {
        return Some(format!(
            "its verdict is older than {MAX_CARRY_AGE_HOURS}h ({})",
            when.format("%Y-%m-%dT%H:%M:%SZ")
        ));
    }
    let body = record.get("body").and_then(Value::as_str).unwrap_or("");
    body.lines()
        .any(|line| {
            line.split_once(':').is_some_and(|(key, value)| {
                key.trim().eq_ignore_ascii_case("carry") && value.trim().eq_ignore_ascii_case("no")
            })
        })
        .then(|| "its verdict says `carry: no`".to_owned())
}

fn gh_json(run_gh: RunGh<'_>, args: &[String]) -> Result<Value, String> {
    serde_json::from_str(run_gh(args)?.trim()).map_err(|error| format!("invalid JSON: {error}"))
}

/// Git calls a file binary when a NUL byte appears in its first 8000 bytes.
const BINARY_PROBE_BYTES: usize = 8000;

/// Whether blob `sha` is binary by git's rule. GitHub omits a comparison's
/// `patch` for a binary file but also for a text file too large to show (a
/// one-line JSON fixture of hundreds of KB), so a missing patch alone does not
/// say binary. An unreadable blob is an error: unknown refuses, but is never
/// reported as binary.
///
/// It reads the whole blob, even for a public repository where the Python
/// guard reads only the first 8000 bytes from raw.githubusercontent.com: the
/// `gh` transport here returns text, which cannot carry a byte-exact ranged
/// body (issue #831). For a private repository both twins read the whole
/// blob, since gh sends no credentials to the raw host.
fn blob_is_binary(run_gh: RunGh<'_>, repo: &str, sha: &str) -> Result<bool, String> {
    let blob = gh_json(
        run_gh,
        &[
            "api".to_owned(),
            format!("repos/{repo}/git/blobs/{sha}"),
            "--jq".to_owned(),
            "{encoding, content, size}".to_owned(),
        ],
    )
    .map_err(|error| format!("cannot tell whether blob {} is binary: {error}", short(sha)))?;
    binary_blob(&blob)
        .map_err(|error| format!("cannot tell whether blob {} is binary: {error}", short(sha)))
}

/// Whether a `git/blobs` answer is binary by git's rule. Its decoded content
/// must be exactly its reported `size`: truncated or empty content is
/// unknown, never text.
fn binary_blob(blob: &Value) -> Result<bool, String> {
    use base64::Engine as _;
    let (Some("base64"), Some(content), Some(size)) = (
        blob.get("encoding").and_then(Value::as_str),
        blob.get("content").and_then(Value::as_str),
        blob.get("size").and_then(Value::as_u64),
    ) else {
        return Err("it is unreadable".to_owned());
    };
    let compact: String = content.chars().filter(|ch| !ch.is_whitespace()).collect();
    let data = base64::engine::general_purpose::STANDARD
        .decode(compact)
        .map_err(|error| error.to_string())?;
    if data.len() as u64 != size {
        return Err(format!("{} bytes read of {size}", data.len()));
    }
    Ok(data.iter().take(BINARY_PROBE_BYTES).any(|byte| *byte == 0))
}

/// GitHub's compare lists at most this many files; a longer list is partial.
const COMPARE_FILE_CAP: usize = 300;

/// `filename -> (status, blob sha, has a text patch)` of one comparison, its
/// merge base, and `filename -> previous_filename` for every rename in it.
pub(crate) type PrFiles = (
    std::collections::BTreeMap<String, (String, String, bool)>,
    String,
    std::collections::BTreeMap<String, String>,
);

pub(crate) fn compare_files(run_gh: RunGh<'_>, repo: &str, range: &str) -> Result<PrFiles, String> {
    let value = gh_json(
        run_gh,
        &[
            "api".to_owned(),
            format!("repos/{repo}/compare/{range}"),
            "--jq".to_owned(),
            "{merge_base: .merge_base_commit.sha, files: [.files[] | {filename, status, sha, \
             previous_filename, patch: (.patch != null)}]}"
                .to_owned(),
        ],
    )?;
    let files = value
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("compare/{range} lists no files"))?;
    if files.len() >= COMPARE_FILE_CAP {
        return Err(format!(
            "compare/{range} lists {} files, GitHub's cap; it may be partial",
            files.len()
        ));
    }
    let mut out = std::collections::BTreeMap::new();
    let mut sources = std::collections::BTreeMap::new();
    for file in files {
        let text = |key: &str| file.get(key).and_then(Value::as_str).map(str::to_owned);
        let name =
            text("filename").ok_or_else(|| format!("compare/{range}: a file has no name"))?;
        if let Some(previous) = text("previous_filename") {
            sources.insert(name.clone(), previous);
        }
        out.insert(
            name,
            (
                text("status").unwrap_or_default(),
                text("sha").unwrap_or_default(),
                file.get("patch").and_then(Value::as_bool) == Some(true),
            ),
        );
    }
    let base = value
        .get("merge_base")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("compare/{range}: no merge base"))?
        .to_owned();
    Ok((out, base, sources))
}

/// The first of the pull request's files the base touched between two merge
/// bases, a rename counting under both names on either side: a base edit to a
/// file the pull request renames from would be dropped by a merge that keeps
/// the approved destination.
fn touched_by_base(
    before: &std::collections::BTreeMap<String, (String, String, bool)>,
    pr_sources: &[&std::collections::BTreeMap<String, String>],
    moved: &std::collections::BTreeMap<String, (String, String, bool)>,
    moved_sources: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    let touched: std::collections::BTreeSet<&str> = moved
        .keys()
        .map(String::as_str)
        .chain(moved_sources.values().map(String::as_str))
        .collect();
    before
        .keys()
        .map(String::as_str)
        .chain(
            pr_sources
                .iter()
                .flat_map(|sources| sources.values().map(String::as_str)),
        )
        .filter(|name| touched.contains(name))
        .min()
        .map(str::to_owned)
}

/// The first file whose rename source differs between two comparisons.
fn rename_source_moved(
    before: &std::collections::BTreeMap<String, String>,
    after: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    before
        .keys()
        .chain(after.keys())
        .find(|name| before.get(*name) != after.get(*name))
        .cloned()
}

/// Whether the approval of `from` carries to `to`.
///
/// It carries only when every commit on the first-parent chain from `to`
/// back to `from` is a two-parent merge whose merged parent is on the base,
/// and either the reviewed files keep their blobs and modes without base edits,
/// or git reproduces the head tree with a clean merge and the reviewed paths,
/// statuses and rename sources still match. Binary changes refuse both rules.
/// Every merged parent, and every merge base of `from` and the newest merged
/// parent, must also lie on the base branch's first-parent history, read from
/// the base branch's tip in a local git mirror
/// ([`mirror::check_carry`]), and no merge base may be newer than
/// `reviewed_base`, the base the approval's review was shown; a check that
/// cannot run, or an approval that recorded no review base, refuses.
///
/// # Errors
///
/// Why the approval of `from` does not carry to `to`.
pub fn merge_only_carry(
    run_gh: RunGh<'_>,
    repo: &str,
    pr: u64,
    from: &str,
    to: &str,
    reviewed_base: Option<&str>,
) -> Result<(), String> {
    let excluded: Vec<String> = DEFAULT_CARRY_EXCLUDED_PATHS
        .iter()
        .map(|path| (*path).to_owned())
        .collect();
    merge_only_carry_record(run_gh, repo, pr, from, to, &excluded, reviewed_base).map(|_| ())
}

/// Proof and audit data for a successful merge-only carry.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MergeCarry {
    /// Base merges between the approved head and the new one.
    pub merges: usize,
    /// The approved head's merge base.
    pub old_base: String,
    /// The new head's merge base.
    pub new_base: String,
    /// Files the pull request changes.
    pub files: usize,
    /// Audit digest (SHA-256) of the approved head's PR diff against its merge base.
    pub old_diff_sha256: String,
    /// Audit digest (SHA-256) of the new head's PR diff against its merge base.
    pub new_diff_sha256: String,
    #[serde(flatten)]
    proof: MergeProof,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "rule", rename_all = "kebab-case")]
enum MergeProof {
    Blob,
    MergeTree { tree: String, blob_refusal: String },
}

/// [`merge_only_carry`] with the pull request's excluded paths, returning
/// what it checked. It also refuses a pull request that changes a path
/// `excluded` matches ([`carry_excluded`]), and a chain of more than
/// [`MAX_CARRY_MERGES`] base merges.
///
/// # Errors
///
/// Why the approval does not carry.
pub fn merge_only_carry_record(
    run_gh: RunGh<'_>,
    repo: &str,
    pr: u64,
    from: &str,
    to: &str,
    excluded: &[String],
    reviewed_base: Option<&str>,
) -> Result<MergeCarry, String> {
    let base = run_gh(&[
        "api".to_owned(),
        format!("repos/{repo}/pulls/{pr}"),
        "--jq".to_owned(),
        ".base.ref".to_owned(),
    ])?
    .trim()
    .to_owned();
    if base.is_empty() {
        return Err("the pull request has no base branch".to_owned());
    }
    let (merges, merged_parents) = first_parent_merges(run_gh, repo, &base, from, to)?;
    let newest_merged = merged_parents.first().cloned();
    // Both listings are taken against the base commit the newest update merged,
    // not the live base branch. The carry is a fact about the two heads, and
    // must not change while they do not: once the base later absorbs a commit
    // the pull request also carries (a stacked or sibling pull request
    // landing), the live branch has two merge bases with the head, the
    // three-dot listing can pick the other one, and an approval that carried
    // stops carrying with no new push, so the head is reviewed again.
    let pin = newest_merged.as_deref().unwrap_or(base.as_str());
    let before = compare_files(run_gh, repo, &format!("{pin}...{from}"))?;
    let after = compare_files(run_gh, repo, &format!("{pin}...{to}"))?;
    let changed = before
        .0
        .keys()
        .chain(after.0.keys())
        .chain(before.2.values())
        .chain(after.2.values())
        .map(String::as_str);
    if let Some(why) = carry_excluded(changed, excluded) {
        return Err(why);
    }
    let changed_blobs = after.0.iter().filter(|(name, (status, sha, _))| {
        before
            .0
            .get(*name)
            .is_none_or(|(old_status, old_sha, _)| (old_status, old_sha) != (status, sha))
    });
    for (name, (_, sha, patch)) in before.0.iter().chain(changed_blobs) {
        if !patch && blob_is_binary(run_gh, repo, sha)? {
            return Err(format!("the pull request changes a binary file ({name})"));
        }
    }
    let (old_digest, new_digest, old_patch, new_patch) =
        merge_carry_diff_data(run_gh, repo, pin, from, to)?;
    let blob_refusal = blob_rule_refusal(run_gh, repo, from, to, &before, &after)?;
    let proof = if let Some(blob_refusal) = blob_refusal {
        let Some(newest) = newest_merged.as_deref() else {
            return Err(blob_refusal);
        };
        let refused = |why: &str| format!("{blob_refusal}; the merge-tree rule: {why}");
        if let Some(why) = merge_tree_paths_moved(&before, &after) {
            return Err(refused(&why));
        }
        let tree = mirror_carry(
            run_gh,
            repo,
            &base,
            (from, Some(to)),
            &merged_parents,
            newest,
            reviewed_base,
        )
        .map_err(|why| refused(&why))?
        .ok_or_else(|| refused("no tree was proved"))?;
        MergeProof::MergeTree { tree, blob_refusal }
    } else {
        if let Some(newest) = newest_merged.as_deref() {
            mirror_carry(
                run_gh,
                repo,
                &base,
                (from, None),
                &merged_parents,
                newest,
                reviewed_base,
            )?;
        }
        MergeProof::Blob
    };
    if old_patch != new_patch {
        return Err(format!(
            "the PR diff patch-id changed ({old_patch} -> {new_patch})"
        ));
    }
    Ok(MergeCarry {
        merges,
        files: before.0.len(),
        old_diff_sha256: old_digest,
        new_diff_sha256: new_digest,
        old_base: before.1,
        new_base: after.1,
        proof,
    })
}

fn merge_carry_diff_data(
    run_gh: RunGh<'_>,
    repo: &str,
    pin: &str,
    from: &str,
    to: &str,
) -> Result<(String, String, String, String), String> {
    let diff = |head: &str| {
        run_gh(&[
            "api".to_owned(),
            "-H".to_owned(),
            "Accept: application/vnd.github.diff".to_owned(),
            format!("repos/{repo}/compare/{pin}...{head}"),
        ])
    };
    let old_diff = diff(from)?;
    let new_diff = diff(to)?;
    let old_patch = patch_id(&old_diff)?
        .ok_or_else(|| "the approved PR diff has no stable patch-id".to_owned())?;
    let new_patch =
        patch_id(&new_diff)?.ok_or_else(|| "the new PR diff has no stable patch-id".to_owned())?;
    let old_digest = format!("{:x}", Sha256::digest(old_diff.as_bytes()));
    let new_digest = format!("{:x}", Sha256::digest(new_diff.as_bytes()));
    Ok((old_digest, new_digest, old_patch, new_patch))
}

fn merge_tree_paths_moved(before: &PrFiles, after: &PrFiles) -> Option<String> {
    if let Some(name) = changed_path(&before.0, &after.0) {
        return Some(format!(
            "the head changes other files than the approved head did ({name}), so a reviewed \
             change would land in a file the review did not show"
        ));
    }
    for (name, (status, _, _)) in &before.0 {
        let (after_status, _, _) = &after.0[name];
        if status != after_status {
            return Some(format!(
                "{name} is {after_status} at the head, {status} when approved"
            ));
        }
    }
    (before.2 != after.2).then(|| "the head's renames are not the approved head's".to_owned())
}

fn blob_rule_refusal(
    run_gh: RunGh<'_>,
    repo: &str,
    from: &str,
    to: &str,
    (before, base_before, before_sources): &PrFiles,
    (after, base_after, after_sources): &PrFiles,
) -> Result<Option<String>, String> {
    if let Some(why) = blobs_moved(before, after, from, to) {
        return Ok(Some(why));
    }
    if let Some(name) = rename_source_moved(before_sources, after_sources) {
        return Ok(Some(format!(
            "{name} is renamed from {} at {}, from {} when approved",
            after_sources.get(&name).map_or("nothing", String::as_str),
            short(to),
            before_sources.get(&name).map_or("nothing", String::as_str),
        )));
    }
    // The comparison carries no file mode, so a merge that only flips a
    // file's executable bit keeps its blob: read the modes themselves.
    let present: Vec<&str> = before
        .iter()
        .filter(|(_, (status, _, _))| status != "removed")
        .map(|(name, _)| name.as_str())
        .collect();
    if !present.is_empty() {
        let approved_modes = tree_modes(run_gh, repo, from, &present)?;
        let head_modes = tree_modes(run_gh, repo, to, &present)?;
        if let Some(name) = present
            .iter()
            .find(|name| approved_modes.get(**name) != head_modes.get(**name))
        {
            return Ok(Some(format!(
                "{name} at {} does not keep the mode approved at {}",
                short(to),
                short(from)
            )));
        }
    }
    if base_before != base_after {
        let (moved, _, moved_sources) =
            compare_files(run_gh, repo, &format!("{base_before}...{base_after}"))?;
        if let Some(name) = touched_by_base(
            before,
            &[before_sources, after_sources],
            &moved,
            &moved_sources,
        ) {
            return Ok(Some(format!(
                "{name} was changed by both the pull request and the base"
            )));
        }
    }
    Ok(None)
}

fn mirror_carry(
    run_gh: RunGh<'_>,
    repo: &str,
    base: &str,
    heads: (&str, Option<&str>),
    merged_parents: &[String],
    newest: &str,
    reviewed_base: Option<&str>,
) -> Result<Option<String>, String> {
    // The fetched base tip must be the one GitHub reports.
    let api_tip = run_gh(&[
        "api".to_owned(),
        format!("repos/{repo}/git/ref/heads/{base}"),
        "--jq".to_owned(),
        ".object.sha".to_owned(),
    ])
    .map_err(|why| {
        format!("its merge base cannot be checked (cannot read the tip of {base}: {why})")
    })?;
    mirror::check_carry(
        repo,
        base,
        heads,
        merged_parents,
        newest,
        reviewed_base,
        &api_tip,
    )
}

fn changed_path<'a>(
    before: &'a std::collections::BTreeMap<String, (String, String, bool)>,
    after: &'a std::collections::BTreeMap<String, (String, String, bool)>,
) -> Option<&'a str> {
    before
        .keys()
        .filter(|name| !after.contains_key(*name))
        .chain(after.keys().filter(|name| !before.contains_key(*name)))
        .min()
        .map(String::as_str)
}

fn blobs_moved(
    before: &std::collections::BTreeMap<String, (String, String, bool)>,
    after: &std::collections::BTreeMap<String, (String, String, bool)>,
    from: &str,
    to: &str,
) -> Option<String> {
    if let Some(name) = changed_path(before, after) {
        return Some(format!(
            "the set of files the pull request changes moved ({name})"
        ));
    }
    before.iter().find_map(|(name, (status, sha, _))| {
        after
            .get(name)
            .is_none_or(|(after_status, after_sha, _)| after_status != status || after_sha != sha)
            .then(|| {
                format!(
                    "{name} at {} is not the blob approved at {}",
                    short(to),
                    short(from)
                )
            })
    })
}

/// Whether `path` matches `pattern`: `**` is any number of whole path
/// segments, `*` any run of characters within one segment, `?` one. The
/// Python guard's `glob_match` is the same.
#[must_use]
pub fn glob_match(pattern: &str, path: &str) -> bool {
    fn segments(patterns: &[&str], parts: &[&str]) -> bool {
        match patterns.split_first() {
            None => parts.is_empty(),
            Some((&"**", rest)) => (0..=parts.len()).any(|index| segments(rest, &parts[index..])),
            Some((first, rest)) => parts.split_first().is_some_and(|(part, others)| {
                segment_match(first.as_bytes(), part.as_bytes()) && segments(rest, others)
            }),
        }
    }
    fn segment_match(pattern: &[u8], text: &[u8]) -> bool {
        match pattern.split_first() {
            None => text.is_empty(),
            Some((b'*', rest)) => (0..=text.len()).any(|index| segment_match(rest, &text[index..])),
            Some((first, rest)) => text.split_first().is_some_and(|(byte, others)| {
                (*first == b'?' || first == byte) && segment_match(rest, others)
            }),
        }
    }
    let patterns: Vec<&str> = pattern.split('/').collect();
    let parts: Vec<&str> = path.split('/').collect();
    segments(&patterns, &parts)
}

/// Why a pull request changing `paths` never carries an approval, or `None`.
///
/// An `excluded` entry starting with `!` is an allow ([`carry_paths`]): a
/// path it matches carries unless a [`PROTECTED_CARRY_PATHS`] glob matches it.
#[must_use]
pub fn carry_excluded<'a>(
    paths: impl IntoIterator<Item = &'a str>,
    excluded: &[String],
) -> Option<String> {
    let (allowed, blocked): (Vec<&String>, Vec<&String>) = excluded
        .iter()
        .partition(|pattern| pattern.starts_with('!'));
    let mut sorted: Vec<&str> = paths.into_iter().collect();
    sorted.sort_unstable();
    sorted.into_iter().find_map(|path| {
        let pattern = blocked.iter().find(|pattern| glob_match(pattern, path))?;
        let protected = PROTECTED_CARRY_PATHS
            .iter()
            .any(|protected| glob_match(protected, path));
        if !protected
            && allowed
                .iter()
                .any(|allow| glob_match(allow.strip_prefix('!').unwrap_or(allow), path))
        {
            return None;
        }
        Some(format!(
            "it changes {path} ({pattern}), and a change there always needs a verdict \
             naming its exact head"
        ))
    })
}

/// The carry exclusions an `[auto_merge]` table sets, for
/// [`ApprovalPolicy::carry_excluded`]: `None` when it sets none of
/// [`CARRY_EXCLUDED_KEY`], [`CARRY_EXCLUDED_EXTRA_KEY`] and
/// [`CARRY_EXCLUDED_ALLOW_KEY`]. The list is [`CARRY_EXCLUDED_KEY`]'s (which
/// replaces the defaults) or [`DEFAULT_CARRY_EXCLUDED_PATHS`], then the extra
/// globs, then each allow as a `!` entry ([`carry_excluded`]). The Python
/// guard's `carry_paths` is the same.
///
/// # Errors
///
/// Why the table is refused: a value that is not a list of strings, a `!`
/// outside the allow list, or an allow [`carry_allow_error`] refuses.
pub fn carry_paths(section: &toml::Table) -> Result<Option<Vec<String>>, String> {
    let list = |key: &str| -> Result<Option<Vec<String>>, String> {
        section
            .get(key)
            .map(|value| {
                value
                    .as_array()
                    .and_then(|paths| {
                        paths
                            .iter()
                            .map(|path| path.as_str().map(str::to_owned))
                            .collect::<Option<Vec<_>>>()
                    })
                    .ok_or_else(|| format!("[auto_merge] {key} must be a list of globs"))
            })
            .transpose()
    };
    let replace = list(CARRY_EXCLUDED_KEY)?;
    let extra = list(CARRY_EXCLUDED_EXTRA_KEY)?;
    let allow = list(CARRY_EXCLUDED_ALLOW_KEY)?;
    if replace.is_none() && extra.is_none() && allow.is_none() {
        return Ok(None);
    }
    for (key, paths) in [
        (CARRY_EXCLUDED_KEY, &replace),
        (CARRY_EXCLUDED_EXTRA_KEY, &extra),
    ] {
        if let Some(path) = paths.iter().flatten().find(|path| path.starts_with('!')) {
            return Err(format!(
                "[auto_merge] {key} entry {path} may not start with !"
            ));
        }
    }
    let mut paths = replace.unwrap_or_else(|| {
        DEFAULT_CARRY_EXCLUDED_PATHS
            .iter()
            .map(|path| (*path).to_owned())
            .collect()
    });
    paths.extend(extra.unwrap_or_default());
    for entry in allow.unwrap_or_default() {
        if let Some(why) = carry_allow_error(&entry) {
            return Err(format!(
                "[auto_merge] {CARRY_EXCLUDED_ALLOW_KEY} entry {entry} {why}"
            ));
        }
        paths.push(format!("!{entry}"));
    }
    Ok(Some(paths))
}

/// Why `entry` may not be a [`CARRY_EXCLUDED_ALLOW_KEY`] entry, or `None`. An
/// entry is a repository path or `<directory>/**`, under a
/// [`DEFAULT_CARRY_EXCLUDED_PATHS`] glob, and overlapping no
/// [`PROTECTED_CARRY_PATHS`] glob. A directory is not checked against a `**/`
/// name glob, which [`carry_excluded`] enforces under it.
#[must_use]
pub fn carry_allow_error(entry: &str) -> Option<String> {
    let (path, tree) = entry
        .strip_suffix("/**")
        .map_or((entry, false), |directory| (directory, true));
    let segments: Vec<&str> = path.split('/').collect();
    if segments
        .iter()
        .any(|segment| matches!(*segment, "" | "." | ".."))
        || path.contains(['*', '?', '[', '\\', '!'])
    {
        return Some("is not a repository path or <directory>/**".to_owned());
    }
    let ancestors: Vec<String> = (1..=segments.len())
        .map(|count| segments[..count].join("/"))
        .collect();
    let covered = DEFAULT_CARRY_EXCLUDED_PATHS.iter().any(|default| {
        if tree {
            default.strip_suffix("/**").is_some_and(|prefix| {
                ancestors
                    .iter()
                    .any(|ancestor| glob_match(prefix, ancestor))
            })
        } else {
            glob_match(default, path)
        }
    });
    if !covered {
        return Some(
            "is not under a default carry exclusion; the allow list only re-includes defaults"
                .to_owned(),
        );
    }
    PROTECTED_CARRY_PATHS
        .iter()
        .filter(|protected| !tree || !protected.starts_with("**/"))
        .find(|protected| {
            let parts: Vec<&str> = protected.split('/').collect();
            ancestors
                .iter()
                .any(|ancestor| glob_match(protected, ancestor))
                || (tree
                    && parts.len() > segments.len()
                    && !parts[..segments.len()].contains(&"**")
                    && glob_match(&parts[..segments.len()].join("/"), path))
        })
        .map(|protected| {
            format!("overlaps {protected}, which always needs a verdict naming its exact head")
        })
}

/// Directories read per GraphQL query by [`tree_modes`].
const TREE_BATCH: usize = 50;

/// Each of `names`' git mode at `commit` (absent when the file is), read from
/// its directory's tree.
pub(crate) fn tree_modes(
    run_gh: RunGh<'_>,
    repo: &str,
    commit: &str,
    names: &[&str],
) -> Result<std::collections::BTreeMap<String, u64>, String> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| format!("invalid repository {repo:?}"))?;
    let mut by_dir: std::collections::BTreeMap<&str, Vec<&str>> = std::collections::BTreeMap::new();
    for path in names {
        let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
        by_dir.entry(directory).or_default().push(path);
    }
    let directories: Vec<&str> = by_dir.keys().copied().collect();
    let quote = |text: &str| Value::String(text.to_owned()).to_string();
    let mut modes = std::collections::BTreeMap::new();
    for batch in directories.chunks(TREE_BATCH) {
        let mut fields = String::new();
        for (index, directory) in batch.iter().enumerate() {
            let _ = std::fmt::Write::write_fmt(
                &mut fields,
                format_args!(
                    "d{index}:object(expression:{}){{...on Tree{{entries{{name mode}}}}}}",
                    quote(&format!("{commit}:{directory}"))
                ),
            );
        }
        let query = format!(
            "query{{repository(owner:{},name:{}){{{fields}}}}}",
            quote(owner),
            quote(name)
        );
        let value = gh_json(
            run_gh,
            &[
                "api".to_owned(),
                "graphql".to_owned(),
                "-f".to_owned(),
                format!("query={query}"),
            ],
        )?;
        if value.get("errors").is_some() {
            return Err(format!("the trees at {} are unreadable", short(commit)));
        }
        let repository = value
            .pointer("/data/repository")
            .and_then(Value::as_object)
            .ok_or_else(|| format!("the trees at {} are unreadable", short(commit)))?;
        for (index, directory) in batch.iter().enumerate() {
            let entries = repository
                .get(&format!("d{index}"))
                .and_then(|tree| tree.get("entries"))
                .and_then(Value::as_array);
            for path in &by_dir[directory] {
                let base = path.rsplit_once('/').map_or(*path, |(_, base)| base);
                let mode = entries.into_iter().flatten().find_map(|entry| {
                    (entry.get("name").and_then(Value::as_str) == Some(base))
                        .then(|| entry.get("mode").and_then(Value::as_u64))
                        .flatten()
                });
                if let Some(mode) = mode {
                    modes.insert((*path).to_owned(), mode);
                }
            }
        }
    }
    Ok(modes)
}

/// Every commit on the first-parent chain from `to` back to `from` is a
/// two-parent merge whose merged parent is on `base`. The other commits in
/// the range arrived through those merged parents. Returns the number of
/// merges and their merged parents, newest first.
fn first_parent_merges(
    run_gh: RunGh<'_>,
    repo: &str,
    base: &str,
    from: &str,
    to: &str,
) -> Result<(usize, Vec<String>), String> {
    let range = gh_json(
        run_gh,
        &[
            "api".to_owned(),
            format!("repos/{repo}/compare/{from}...{to}"),
            "--jq".to_owned(),
            "{status, behind_by, total_commits, commits: [.commits[] | {sha, parents: [.parents[].sha]}]}"
                .to_owned(),
        ],
    )?;
    if range.get("status").and_then(Value::as_str) != Some("ahead")
        || range.get("behind_by").and_then(Value::as_u64) != Some(0)
    {
        return Err(format!(
            "{} does not descend from {}",
            short(to),
            short(from)
        ));
    }
    let commits = range
        .get("commits")
        .and_then(Value::as_array)
        .ok_or("the comparison lists no commits")?;
    if Some(commits.len() as u64) != range.get("total_commits").and_then(Value::as_u64) {
        return Err("the comparison lists only some of its commits".to_owned());
    }
    let parents_of: std::collections::BTreeMap<String, Vec<String>> = commits
        .iter()
        .filter_map(|commit| {
            let sha = commit.get("sha")?.as_str()?.to_ascii_lowercase();
            let parents = commit
                .get("parents")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_ascii_lowercase)
                .collect();
            Some((sha, parents))
        })
        .collect();
    let mut sha = to.to_ascii_lowercase();
    let mut walked = 0;
    let mut newest_merged: Option<String> = None;
    let mut merged_parents = Vec::new();
    while sha != from.to_ascii_lowercase() {
        walked += 1;
        if walked > MAX_CARRY_MERGES {
            return Err(format!(
                "it would carry across more than {MAX_CARRY_MERGES} base merges; the head needs \
                 a new verdict"
            ));
        }
        let parents = parents_of
            .get(&sha)
            .ok_or_else(|| format!("commit {} is outside the comparison", short(&sha)))?;
        let [first, merged] = parents.as_slice() else {
            return Err(format!("commit {} is not a merge", short(&sha)));
        };
        let on_base = run_gh(&[
            "api".to_owned(),
            format!("repos/{repo}/compare/{merged}...{base}"),
            "--jq".to_owned(),
            ".status".to_owned(),
        ])?;
        if !matches!(on_base.trim(), "ahead" | "identical") {
            return Err(format!("merged parent {} is not on {base}", short(merged)));
        }
        if let Some(pin) = &newest_merged {
            // The listings are pinned to the newest merged parent, so every
            // older one must already be inside it. A newest merge of an older
            // base commit would otherwise pin both listings to that old commit,
            // and a head that dropped newer base content would list the same
            // files as the approved one.
            let covered = run_gh(&[
                "api".to_owned(),
                format!("repos/{repo}/compare/{merged}...{pin}"),
                "--jq".to_owned(),
                ".status".to_owned(),
            ])?;
            if !matches!(covered.trim(), "ahead" | "identical") {
                return Err(format!(
                    "merged parent {} is not an ancestor of {}, the base commit the newest \
                     merge brought in; the head needs a new verdict",
                    short(merged),
                    short(pin)
                ));
            }
        } else {
            newest_merged = Some(merged.clone());
        }
        merged_parents.push(merged.clone());
        sha.clone_from(first);
    }
    Ok((walked, merged_parents))
}

#[cfg(test)]
pub(crate) mod tests;
