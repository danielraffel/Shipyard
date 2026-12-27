//! Conservative cross-repository merge stewardship.
//!
//! This module is transport-free. It classifies current-head pull-request
//! observations and plans safe queued-run coalescing; the CLI adapter owns
//! GitHub reads and mutations. The separation keeps every safety boundary
//! unit-testable without credentials.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

pub use crate::stale_pr_wedge::{StalePrRunWedgeCandidate, plan_stale_pr_run_wedges};

pub mod dwell;
pub mod ejection_guards;
pub mod flake_requeue;
pub mod mq_stall;
pub mod must_not_be_red;
pub mod next_admit;
pub mod stale_merge_ref;
pub use ejection_guards::EjectionGuards;

/// One current-head check observed on a pull request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StewardCheck {
    /// Check/status context.
    pub name: String,
    /// GitHub surface that produced the observation.
    pub source: StewardCheckSource,
    /// GitHub App database ID that produced this check. A commit status
    /// carries one only when its creator was read and is a known app bot
    /// (see [`status_creator_app_id`]); a status read without its creator,
    /// and any observation whose producer is unavailable, has no ID.
    pub app_id: Option<u64>,
    /// GitHub state (`QUEUED`, `IN_PROGRESS`, or `COMPLETED`).
    pub status: String,
    /// Terminal conclusion, when any.
    pub conclusion: Option<String>,
    /// Workflow run ID parsed from the details URL, when available.
    pub run_id: Option<u64>,
    /// GitHub observation timestamp used when duplicate IDs are unavailable or
    /// tied; same-surface IDs otherwise provide the monotonic ordering.
    pub observed_at: Option<String>,
    /// Monotonic GitHub identifier of this observation: the check-run id (the
    /// Actions job id) for a check run, the status id for a commit status.
    /// A rerun is a new check run, so a later attempt always has a larger id.
    pub check_id: Option<u64>,
    /// Description from a commit status, when this is a status context.
    /// Check runs and GraphQL rollup copies do not carry one.
    pub description: Option<String>,
}

/// GitHub check-rollup surface that produced a check observation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StewardCheckSource {
    /// A GitHub Actions/App check run.
    CheckRun,
    /// A commit status context.
    StatusContext,
}

/// One required status-check rule from repository governance.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct RequiredCheck {
    /// Required check/status context.
    pub context: String,
    /// GitHub App database ID required to produce the check, when pinned.
    pub app_id: Option<u64>,
}

impl RequiredCheck {
    pub(crate) fn label(&self) -> String {
        self.app_id.map_or_else(
            || self.context.clone(),
            |app_id| format!("{} (app_id={app_id})", self.context),
        )
    }
}

/// GitHub App database ID of GitHub Actions.
pub const GITHUB_ACTIONS_APP_ID: u64 = 15_368;
/// User database ID of `github-actions[bot]`, the creator GitHub records on a
/// commit status posted with a workflow's `GITHUB_TOKEN`.
pub const GITHUB_ACTIONS_BOT_USER_ID: u64 = 41_898_282;
const GITHUB_ACTIONS_BOT_LOGIN: &str = "github-actions[bot]";

/// The GitHub App that a commit status's creator acts for, if it is one this
/// steward can identify.
///
/// Branch protection satisfies a required context bound to an app with a
/// commit status that app created, not only with its check run. A status
/// posted by a workflow's `GITHUB_TOKEN` is created by `github-actions[bot]`,
/// which acts for GitHub Actions. Login and user ID must both match: any
/// other creator, including a user or another app's bot that posts a status
/// of the same name, does not act for the bound app.
///
/// A second app is recognized only when this host configures it
/// ([`STATUS_APP_KEY`], [`set_status_app`]): the dedicated `review-verdict`
/// App posts its status as its own bot user, and a rule bound to that app
/// must find that status. Unset, nothing changes.
#[must_use]
pub fn status_creator_app_id(login: Option<&str>, user_id: Option<u64>) -> Option<u64> {
    if login == Some(GITHUB_ACTIONS_BOT_LOGIN) && user_id == Some(GITHUB_ACTIONS_BOT_USER_ID) {
        return Some(GITHUB_ACTIONS_APP_ID);
    }
    let app = configured_status_app()?;
    (login == Some(app.bot_login.as_str()) && user_id == Some(app.bot_user_id)).then_some(app.id)
}

/// Machine-global config key naming the dedicated `review-verdict` App:
/// `[merge_steward.review_verdict_app]` with `id`, `bot_login` and
/// `bot_user_id`. Default unset.
pub const STATUS_APP_KEY: &str = "merge_steward.review_verdict_app";

/// An app whose bot user's commit statuses act for it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusApp {
    /// The App's database id, as a ruleset binds it.
    pub id: u64,
    /// The App's bot login, `<slug>[bot]`.
    pub bot_login: String,
    /// The bot user's database id.
    pub bot_user_id: u64,
}

impl StatusApp {
    /// The setting `value` names, `Ok(None)` when unset.
    ///
    /// # Errors
    ///
    /// When it is not a table of exactly a positive `id`, a `<slug>[bot]`
    /// `bot_login` and a positive `bot_user_id`, or names GitHub Actions or
    /// its bot: those already map, and a second mapping could only confuse.
    pub fn from_value(value: Option<&toml::Value>) -> Result<Option<Self>, String> {
        let Some(value) = value else {
            return Ok(None);
        };
        let shape = || {
            format!(
                "{STATUS_APP_KEY} must be a table {{ id = <app id>, bot_login = \"<slug>[bot]\", \
                 bot_user_id = <user id> }}"
            )
        };
        let table = value.as_table().ok_or_else(shape)?;
        if table
            .keys()
            .any(|key| !matches!(key.as_str(), "id" | "bot_login" | "bot_user_id"))
        {
            return Err(shape());
        }
        let positive = |key: &str| {
            table
                .get(key)
                .and_then(toml::Value::as_integer)
                .and_then(|value| u64::try_from(value).ok())
                .filter(|value| *value > 0)
                .ok_or_else(shape)
        };
        let id = positive("id")?;
        let bot_user_id = positive("bot_user_id")?;
        let bot_login = table
            .get("bot_login")
            .and_then(toml::Value::as_str)
            .filter(|login| login.len() > "[bot]".len() && login.ends_with("[bot]"))
            .ok_or_else(shape)?
            .to_owned();
        if id == GITHUB_ACTIONS_APP_ID
            || bot_user_id == GITHUB_ACTIONS_BOT_USER_ID
            || bot_login.eq_ignore_ascii_case(GITHUB_ACTIONS_BOT_LOGIN)
        {
            return Err(format!(
                "{STATUS_APP_KEY} names GitHub Actions; it must name the dedicated verdict App"
            ));
        }
        Ok(Some(Self {
            id,
            bot_login,
            bot_user_id,
        }))
    }

    /// The setting in this host's machine-global config.
    ///
    /// # Errors
    ///
    /// When the config cannot be read or the setting is malformed.
    pub fn from_machine_global(global_dir: &std::path::Path) -> Result<Option<Self>, String> {
        let config =
            crate::config::LoadedConfig::load_machine_global_from_dir(global_dir.to_path_buf())
                .map_err(|error| format!("{STATUS_APP_KEY} unreadable: {error}"))?;
        Self::from_value(config.get(STATUS_APP_KEY))
    }
}

static STATUS_APP: std::sync::RwLock<Option<StatusApp>> = std::sync::RwLock::new(None);

#[cfg(test)]
thread_local! {
    static STATUS_APP_PINNED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static STATUS_APP_OVERRIDE: std::cell::RefCell<Option<StatusApp>> =
        const { std::cell::RefCell::new(None) };
}

/// Recognize `app`'s statuses for the rest of this process (the steward's
/// entrypoints call it once with [`StatusApp::from_machine_global`]).
pub fn set_status_app(app: Option<StatusApp>) {
    *STATUS_APP
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = app;
}

/// Load this host's [`STATUS_APP_KEY`] and recognize it.
///
/// # Errors
///
/// When the setting is malformed: an entrypoint refuses to run rather than
/// silently not recognizing an App a ruleset may already require.
pub fn load_status_app(global_dir: &std::path::Path) -> Result<(), String> {
    set_status_app(StatusApp::from_machine_global(global_dir)?);
    Ok(())
}

fn process_status_app() -> Option<StatusApp> {
    STATUS_APP
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

#[cfg(not(test))]
fn configured_status_app() -> Option<StatusApp> {
    process_status_app()
}

/// This thread's pinned app ([`with_status_app`]), else the process's.
#[cfg(test)]
fn configured_status_app() -> Option<StatusApp> {
    if STATUS_APP_PINNED.with(std::cell::Cell::get) {
        STATUS_APP_OVERRIDE.with(|cell| cell.borrow().clone())
    } else {
        process_status_app()
    }
}

/// Run `body` with `app` as this thread's configured status app.
#[cfg(test)]
pub(crate) fn with_status_app<T>(app: Option<StatusApp>, body: impl FnOnce() -> T) -> T {
    STATUS_APP_PINNED.with(|cell| cell.set(true));
    STATUS_APP_OVERRIDE.with(|cell| *cell.borrow_mut() = app);
    let result = body();
    STATUS_APP_PINNED.with(|cell| cell.set(false));
    STATUS_APP_OVERRIDE.with(|cell| *cell.borrow_mut() = None);
    result
}

/// One open pull request observed at an immutable head.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StewardPullRequest {
    /// Pull-request number.
    pub number: u64,
    /// Files changed against the current base, when observed.
    pub changed_files: Option<u64>,
    /// Number of commits on the PR, when observed.
    pub commit_count: Option<u64>,
    /// Full current head SHA.
    pub head_sha: String,
    /// Current head branch.
    pub head_branch: String,
    /// GitHub author login, when observed. Used for fleet ownership policy.
    pub author: Option<String>,
    /// Whether the PR is a draft.
    pub draft: bool,
    /// GitHub merge-state status.
    pub merge_state: String,
    /// Whether native auto-merge is currently armed.
    pub auto_merge_active: bool,
    /// Current merge-queue position, when already enqueued.
    pub queue_position: Option<u64>,
    /// Labels attached to the PR.
    pub labels: Vec<String>,
    /// Current-head checks.
    pub checks: Vec<StewardCheck>,
    /// When the pull request was opened (`createdAt`), when observed.
    pub created_at: Option<String>,
    /// Whether the head branch is in a fork, when observed.
    pub cross_repository: Option<bool>,
}

/// Repository merge-governance facts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StewardPolicy {
    /// Repository has a native merge queue for the target branch.
    pub merge_queue: bool,
    /// Repository allows native auto-merge.
    pub native_auto_merge: bool,
    /// Required check that reports exact-head approval on every PR head (for
    /// example `review-verdict`). A repository without a merge queue is
    /// admitted by an exact-head merge only when GitHub itself requires this
    /// context from a bound app; see [`Self::server_enforced_exact_head_merge`].
    pub approval_context: String,
    /// Authoritative required check rules. Empty means mutation is refused
    /// because the observed check set cannot prove complete materialization.
    pub required_checks: Vec<RequiredCheck>,
    /// Label that opts a PR out of stewardship.
    pub opt_out_label: String,
    /// Labels that denote unresolved or otherwise non-authoritative PR
    /// provenance. A matching label denies all steward queue, rerun, and
    /// cancellation authority until a later live observation proves it was
    /// removed.
    pub provenance_blocking_labels: Vec<String>,
    /// Label that explicitly hands a PR to the steward. `None` preserves the
    /// legacy classify-all behavior for library callers; the CLI always sets
    /// this to a concrete label.
    pub managed_label: Option<String>,
    /// Successful commit-status context required on the current immutable
    /// head when `managed_label` is configured.
    pub handoff_context: String,
    /// Transient reruns allowed per immutable head and required check. Values
    /// above [`crate::transient_interruption::RERUN_BUDGET`] are clamped to it.
    pub max_transient_reruns: u32,
    /// The merge-queue ejection guards the base config switches
    /// ([`ejection_guards`]). [`EjectionGuards::default`] is all off.
    pub ejection_guards: EjectionGuards,
}

/// Default required approval context for the server-enforced exact-head merge.
pub const DEFAULT_APPROVAL_CONTEXT: &str = "review-verdict";

impl StewardPolicy {
    /// Whether this base admits a pull request by a server-enforced
    /// exact-head merge instead of a merge queue.
    ///
    /// Only when there is no merge queue and GitHub itself enforces a
    /// required-check set that includes the approval context, with that rule
    /// bound to an app (`integration_id`): an unbound rule is satisfied by any
    /// actor that can post a status of that name. The steward then merges
    /// with `mergePullRequest` bound by `expectedHeadOid`, only an approved
    /// head whose required checks are all green and whose merge state
    /// [`merge_state_wait`] admits (`CLEAN`, or `UNSTABLE` with every other
    /// non-green check listed advisory by the base), and GitHub refuses the merge of any head whose
    /// approval context or CI has not passed. It never arms auto-merge here:
    /// an armed request survives a later push by anyone with write access.
    /// Anything less stays refused, with no merge at all.
    #[must_use]
    pub fn server_enforced_exact_head_merge(&self) -> bool {
        let context = self.approval_context.trim();
        !self.merge_queue
            && !context.is_empty()
            && self
                .required_checks
                .iter()
                .any(|check| check.context == context && check.app_id.is_some())
    }

    /// Report label for how this base admits a pull request.
    #[must_use]
    pub fn merge_path(&self) -> &'static str {
        if self.merge_queue {
            "native_queue_exact_head"
        } else if self.server_enforced_exact_head_merge() {
            "server_enforced_exact_head_merge"
        } else {
            "direct_merge_refused_server_enforcement_required"
        }
    }
}

/// Repository-specific routing vocabulary for bounded capacity preemption.
///
/// Merge-on-green and queued-run coalescing are repository-neutral. Capacity
/// preemption is not: it must know which workflows and runner labels represent
/// cheap shared preamble work versus an expensive build. Unknown repositories
/// therefore receive [`Self::disabled`] rather than inheriting Pulp names.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapacityPreemptionPolicy {
    advisory_workflows: Vec<String>,
    preamble_labels: Vec<String>,
    expensive_label_prefixes: Vec<String>,
    known_hosted_labels: Vec<String>,
}

impl CapacityPreemptionPolicy {
    /// No capacity-preemption authority.
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            advisory_workflows: Vec::new(),
            preamble_labels: Vec::new(),
            expensive_label_prefixes: Vec::new(),
            known_hosted_labels: Vec::new(),
        }
    }

    /// Exact workflow and routing vocabulary used by the Pulp CI fleet.
    #[must_use]
    pub fn pulp() -> Self {
        Self {
            advisory_workflows: vec![
                "Example validation".to_owned(),
                "GPU Web Plugins".to_owned(),
                "Intel portability (advisory)".to_owned(),
                "IWYU advisory".to_owned(),
                "macOS Cross (advisory)".to_owned(),
            ],
            preamble_labels: vec!["pulp-preamble".to_owned()],
            expensive_label_prefixes: vec!["pulp-build".to_owned()],
            known_hosted_labels: vec![
                "ubuntu-latest".to_owned(),
                "ubuntu-24.04".to_owned(),
                "ubuntu-22.04".to_owned(),
                "windows-latest".to_owned(),
                "windows-2025".to_owned(),
                "windows-2022".to_owned(),
                "macos-latest".to_owned(),
                "macos-15".to_owned(),
                "macos-14".to_owned(),
                "macos-13".to_owned(),
            ],
        }
    }

    /// Select the compatibility policy from the repository profile.
    #[must_use]
    pub fn for_repository(repo: &str) -> Self {
        if crate::repo_profile::RepoProfile::for_repository(repo)
            .stale_wedge_workflow
            .is_some()
        {
            Self::pulp()
        } else {
            Self::disabled()
        }
    }

    /// Whether this policy authorizes any capacity-preemption observation or mutation.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        !self.preamble_labels.is_empty() && !self.advisory_workflows.is_empty()
    }

    fn workflow_is_advisory(&self, workflow: &str) -> bool {
        self.advisory_workflows
            .iter()
            .any(|candidate| candidate == workflow)
    }

    fn job_uses_preamble(&self, job: &StewardJob) -> bool {
        self.preamble_labels
            .iter()
            .any(|label| has_label(job, label))
    }

    fn job_is_expensive(&self, job: &StewardJob) -> bool {
        job.labels.iter().any(|label| {
            self.expensive_label_prefixes.iter().any(|prefix| {
                label.eq_ignore_ascii_case(prefix)
                    || label
                        .to_ascii_lowercase()
                        .starts_with(&format!("{}-", prefix.to_ascii_lowercase()))
            })
        })
    }

    fn job_is_known_hosted(&self, job: &StewardJob) -> bool {
        job.labels.len() == 1
            && job
                .labels
                .iter()
                .any(|label| self.known_hosted_labels.iter().any(|known| known == label))
    }
}

/// Safe action selected for a pull request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum StewardDecision {
    /// PR has not been explicitly handed to the steward.
    Unmanaged,
    /// PR carries the management label but the current immutable head has no
    /// successful handoff receipt.
    HandoffMissing,
    /// PR is already in the merge queue. Queue order is preserved.
    Queued {
        /// Current zero-based queue position.
        position: u64,
    },
    /// PR explicitly opted out.
    OptedOut,
    /// PR carries a fleet hold label ([`excluded_admission_label`]): the
    /// owner has to act before it may be admitted.
    ExcludedLabel {
        /// The label as it appears on the PR.
        label: String,
    },
    /// Current PR metadata says its provenance is unresolved. The steward may
    /// observe the PR, but it receives no mutation authority.
    ProvenanceBlocked {
        /// Configured blocker labels observed on the current PR, normalized to
        /// the configured spelling for deterministic reports.
        labels: Vec<String>,
    },
    /// Draft PRs are never armed.
    Draft,
    /// Commits exist, but the diff against the base has no changed files.
    EmptyDiff,
    /// Head SHA was malformed; mutation is forbidden.
    InvalidHead,
    /// Conflict or unsafe behind state blocks admission.
    NeedsUpdate {
        /// GitHub merge-state status that requires a new validated head.
        merge_state: String,
    },
    /// Required checks have not all materialized or completed.
    WaitingRequired {
        /// Required contexts that are missing or non-terminal.
        contexts: Vec<String>,
    },
    /// A genuine required failure blocks admission and is not rerun.
    RequiredFailed {
        /// Required contexts with genuine or exhausted failures.
        contexts: Vec<String>,
    },
    /// A bounded set of transient workflow runs may be rerun.
    RerunTransient {
        /// Unique workflow run IDs eligible for one bounded rerun.
        run_ids: Vec<u64>,
    },
    /// Arm native merge-queue admission for this exact head.
    ArmMergeQueue,
    /// Refuse client-side direct merge because GitHub cannot atomically enforce
    /// all admission facts used by the steward.
    DirectMergeRefused {
        /// Server guarantees missing from the direct-merge path.
        reasons: Vec<DirectMergeRefusal>,
    },
}

/// Atomic server guarantees required before the steward may merge directly.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectMergeRefusal {
    /// The observed check set does not prove every intended check materialized.
    RequiredCheckMaterializationNotAuthoritative,
    /// GitHub's REST merge guard binds the head SHA but not the validated base.
    ValidatedBaseRevisionNotAtomic,
}

/// Classify one PR without performing a mutation.
#[must_use]
pub fn classify_pr(
    pr: &StewardPullRequest,
    policy: &StewardPolicy,
    transient_attempts: &BTreeMap<u64, u32>,
) -> StewardDecision {
    if let Some(decision) = classify_provenance(pr, policy) {
        return decision;
    }
    if let Some(decision) = classify_label_exclusion(pr, policy) {
        return decision;
    }
    if let Some(decision) = classify_management(pr, policy) {
        if decision == StewardDecision::Unmanaged
            && let Some(adopted) = classify_bot_adoption(pr, policy, transient_attempts)
        {
            return adopted;
        }
        return decision;
    }
    classify_admission(pr, policy, transient_attempts)
}

/// The admission decision for a pull request the steward manages: every
/// check after provenance, exclusion labels and management.
fn classify_admission(
    pr: &StewardPullRequest,
    policy: &StewardPolicy,
    transient_attempts: &BTreeMap<u64, u32>,
) -> StewardDecision {
    if pr.draft {
        return StewardDecision::Draft;
    }
    if pr.changed_files == Some(0) && pr.commit_count.is_some_and(|count| count > 0) {
        return StewardDecision::EmptyDiff;
    }
    if let Some(position) = pr.queue_position {
        return StewardDecision::Queued { position };
    }
    if !is_full_sha(&pr.head_sha) {
        return StewardDecision::InvalidHead;
    }
    let merge_state = pr.merge_state.to_ascii_uppercase();
    if matches!(merge_state.as_str(), "DIRTY" | "CONFLICTING")
        || (!policy.merge_queue && merge_state == "BEHIND")
    {
        return StewardDecision::NeedsUpdate {
            merge_state: pr.merge_state.clone(),
        };
    }
    if policy.required_checks.is_empty() {
        return if policy.merge_queue {
            StewardDecision::WaitingRequired {
                contexts: vec!["authoritative-required-check-policy".to_owned()],
            }
        } else {
            StewardDecision::DirectMergeRefused {
                reasons: vec![
                    DirectMergeRefusal::RequiredCheckMaterializationNotAuthoritative,
                    DirectMergeRefusal::ValidatedBaseRevisionNotAtomic,
                ],
            }
        };
    }

    let (mut waiting, mut failed, transient_runs) =
        bucket_required_checks(pr, policy, transient_attempts);
    if !waiting.is_empty() {
        waiting.sort();
        waiting.dedup();
        return StewardDecision::WaitingRequired { contexts: waiting };
    }
    if !failed.is_empty() {
        failed.sort();
        failed.dedup();
        return StewardDecision::RequiredFailed { contexts: failed };
    }
    if !transient_runs.is_empty() {
        return StewardDecision::RerunTransient {
            run_ids: transient_runs.into_iter().collect(),
        };
    }
    if !policy.merge_queue
        && let Some(contexts) = merge_state_wait(pr, policy)
    {
        return StewardDecision::WaitingRequired { contexts };
    }
    if policy.merge_queue || policy.server_enforced_exact_head_merge() {
        // The exact-head enqueue mutation is idempotent from the steward's
        // perspective and is stronger evidence than autoMergeRequest: GitHub
        // clears that field once a PR is in the queue, while a stranded native
        // request can remain armed without ever materializing a queue entry.
        approval_status_refusal(pr, policy).unwrap_or(StewardDecision::ArmMergeQueue)
    } else {
        StewardDecision::DirectMergeRefused {
            reasons: vec![DirectMergeRefusal::ValidatedBaseRevisionNotAtomic],
        }
    }
}

/// The status context the steward posts on a head it hands to a recovery
/// agent: `failure` while the head needs an agent, `success` once cleared.
pub const STEWARD_RECOVERY_CONTEXT: &str = "shipyard/steward-recovery";

/// The wait every non-`CLEAN` merge state reports first; `blocked_on` reads it
/// as `merge_state:<STATE>`.
fn merge_state_context(state: &str) -> String {
    format!("github-merge-state:CLEAN (current={state})")
}

/// Suffix of a wait context naming a check that is not required, not green,
/// and not in the base's `[auto_merge] unstable_advisory_checks`.
pub const NOT_ADVISORY_SUFFIX: &str = " (not in unstable_advisory_checks)";
/// Wait context when GitHub says `UNSTABLE` but every check the steward sees
/// that is not required is green, so nothing it can name explains the state.
pub const UNEXPLAINED_UNSTABLE: &str = "unstable-without-a-visible-non-green-check";
/// Prefix of a note naming an `unstable_advisory_checks` entry that matches no
/// check on the head (likely a typo or a renamed job). Informational: it never
/// admits anything.
pub const ADVISORY_UNMATCHED_PREFIX: &str = "unstable_advisory_checks entry matches no check: ";

/// Whether GitHub's merge state lets a base with no merge queue merge `pr`:
/// `None` when it does, else the contexts the head waits on.
///
/// `CLEAN` admits. `UNSTABLE` (GitHub's word for "every required rule is met,
/// some other check is red or pending"; an unmet required rule is `BLOCKED`)
/// admits only when the base's `[auto_merge] unstable_advisory_checks` is
/// known and names (exactly) every check on the head that no required rule
/// selects and that is not green ([`non_required_not_green`]), and at least
/// one such check exists to explain the state. The
/// steward's own recovery status ([`STEWARD_RECOVERY_CONTEXT`]) can never be
/// advisory. Every other state, and an unknown list, waits: unknown, renamed
/// or new checks hold the head. This decides nothing about required checks
/// or approval: the caller checks those against the live ruleset, before
/// this and again on the final live read.
///
/// The first context is always `github-merge-state:CLEAN (current=<STATE>)`.
/// Checks that hold an `UNSTABLE` head follow it (each ending in
/// [`NOT_ADVISORY_SUFFIX`], or [`UNEXPLAINED_UNSTABLE`]), then a note for each
/// list entry that matches no check ([`ADVISORY_UNMATCHED_PREFIX`]).
#[must_use]
pub fn merge_state_wait(pr: &StewardPullRequest, policy: &StewardPolicy) -> Option<Vec<String>> {
    let merge_state = pr.merge_state.to_ascii_uppercase();
    if merge_state == "CLEAN" {
        return None;
    }
    let mut wait = vec![merge_state_context(&merge_state)];
    if merge_state != "UNSTABLE" {
        return Some(wait);
    }
    let Some(advisory) = policy.ejection_guards.unstable_advisory_checks.as_ref() else {
        return Some(wait);
    };
    let is_advisory = |name: &str| {
        !name.trim().eq_ignore_ascii_case(STEWARD_RECOVERY_CONTEXT)
            && advisory.iter().any(|entry| entry.trim() == name.trim())
    };
    let not_green = non_required_not_green(pr, policy);
    let unmatched = advisory_unmatched(pr, policy);
    let mut holding = not_green
        .iter()
        .filter(|name| !is_advisory(name))
        .map(|name| format!("{name}{NOT_ADVISORY_SUFFIX}"))
        .collect::<Vec<_>>();
    if not_green.is_empty() {
        holding.push(UNEXPLAINED_UNSTABLE.to_owned());
    }
    if holding.is_empty() && unmatched.is_empty() {
        return None;
    }
    wait.extend(holding);
    wait.extend(
        unmatched
            .into_iter()
            .map(|entry| format!("{ADVISORY_UNMATCHED_PREFIX}{entry}")),
    );
    Some(wait)
}

/// Whether `contexts` (a `WaitingRequired` decision) waits on an `UNSTABLE`
/// merge state that only the steward's own recovery status, or an unknown
/// advisory list, holds: the state its recovery clear can resolve.
#[must_use]
pub fn waits_only_on_recovery_status(contexts: &[String]) -> bool {
    let recovery = format!("{STEWARD_RECOVERY_CONTEXT}{NOT_ADVISORY_SUFFIX}");
    contexts.first().map(String::as_str) == Some(merge_state_context("UNSTABLE").as_str())
        && contexts[1..]
            .iter()
            .all(|context| *context == recovery || context.starts_with(ADVISORY_UNMATCHED_PREFIX))
}

/// `unstable_advisory_checks` entries that match no check on this head,
/// sorted. A typo or a renamed job shows here; it never admits anything.
#[must_use]
pub fn advisory_unmatched(pr: &StewardPullRequest, policy: &StewardPolicy) -> Vec<String> {
    let Some(advisory) = policy.ejection_guards.unstable_advisory_checks.as_ref() else {
        return Vec::new();
    };
    let mut unmatched = advisory
        .iter()
        .filter(|entry| {
            if entry.trim().eq_ignore_ascii_case(STEWARD_RECOVERY_CONTEXT) {
                return false;
            }
            !pr.checks
                .iter()
                .any(|check| check.name.trim() == entry.trim())
        })
        .cloned()
        .collect::<Vec<_>>();
    unmatched.sort();
    unmatched.dedup();
    unmatched
}

fn check_is_green(check: &StewardCheck) -> bool {
    check.status.eq_ignore_ascii_case("COMPLETED")
        && matches!(
            check
                .conclusion
                .as_deref()
                .unwrap_or_default()
                .to_ascii_uppercase()
                .as_str(),
            "SUCCESS" | "NEUTRAL" | "SKIPPED"
        )
}

/// Names of checks on this head that are not green (red or pending) and that
/// no required rule selects, sorted. Names compare exactly, as GitHub's
/// contexts do. Both reads the steward makes of check runs (the rollup and
/// the REST `check-runs` list) return only the latest run per check, so every
/// check-run observation is judged on its own: no green row can stand in for
/// a red one, whether it is a matrix sibling, another workflow's job of the
/// same name, or a copy read moments apart (that last case holds the head for
/// a pass, which is the safe direction). Commit statuses are read with their
/// history, so each context is judged on its newest status, as GitHub's
/// combined status is. The observation a required rule selects is judged by
/// the required path instead.
#[must_use]
pub fn non_required_not_green(pr: &StewardPullRequest, policy: &StewardPolicy) -> Vec<String> {
    let selected = policy
        .required_checks
        .iter()
        .filter_map(|rule| selected_required_check(&pr.checks, rule))
        .collect::<Vec<_>>();
    let is_selected = |check: &StewardCheck| {
        selected.iter().any(|required| {
            std::ptr::eq(*required, check)
                || (required.source == check.source
                    && required.check_id.is_some()
                    && required.check_id == check.check_id)
        })
    };
    let mut names = pr
        .checks
        .iter()
        .filter(|check| {
            let judged = check.source != StewardCheckSource::StatusContext
                || pr
                    .checks
                    .iter()
                    .filter(|other| {
                        other.source == StewardCheckSource::StatusContext
                            && other.name.trim() == check.name.trim()
                    })
                    .max_by(|left, right| cmp_recency(left, right))
                    .is_some_and(|newest| std::ptr::eq(newest, *check));
            judged && !check_is_green(check) && !is_selected(check)
        })
        .map(|check| check.name.trim().to_owned())
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();
    names
}

/// One red check that holds an `UNSTABLE` head: its name and the GitHub id
/// of the failing observation (a rerun is a new id).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnstableRed {
    /// The check or status context name.
    pub name: String,
    /// The failing observation's [`StewardCheck::check_id`], when known.
    pub check_id: Option<u64>,
}

/// The checks that hold an `UNSTABLE` head red for the repair lane
/// (`[auto_merge] repair_unstable_reds`): checks no required rule selects
/// whose newest observation on the head is a terminal failure, minus the
/// advisory list and the steward's own recovery status. Sorted by name; empty
/// when the flag is off, the base has a merge queue, or GitHub does not say
/// `UNSTABLE`. A check that is only pending is not red: the head may still
/// turn `CLEAN` on its own.
#[must_use]
pub fn unstable_reds(pr: &StewardPullRequest, policy: &StewardPolicy) -> Vec<UnstableRed> {
    if !policy.ejection_guards.repair_unstable_reds
        || !pr.merge_state.eq_ignore_ascii_case("UNSTABLE")
    {
        return Vec::new();
    }
    let advisory = policy
        .ejection_guards
        .unstable_advisory_checks
        .as_deref()
        .unwrap_or_default();
    let mut reds = non_required_not_green(pr, policy)
        .into_iter()
        .filter(|name| !name.eq_ignore_ascii_case(STEWARD_RECOVERY_CONTEXT))
        .filter(|name| !advisory.iter().any(|entry| entry.trim() == name))
        .filter_map(|name| {
            let newest =
                latest_observation(pr.checks.iter().filter(|check| check.name.trim() == name))?;
            let red = newest.status.eq_ignore_ascii_case("COMPLETED")
                && matches!(
                    newest
                        .conclusion
                        .as_deref()
                        .unwrap_or_default()
                        .to_ascii_uppercase()
                        .as_str(),
                    "FAILURE" | "TIMED_OUT" | "ERROR" | "ACTION_REQUIRED" | "STARTUP_FAILURE"
                );
            red.then_some(UnstableRed {
                check_id: newest.check_id,
                name,
            })
        })
        .collect::<Vec<_>>();
    reds.sort_by(|left, right| left.name.cmp(&right.name));
    reds
}

/// Required contexts whose newest observation on this head is a terminal
/// failure, sorted, whatever else is still running. A cancelled check the
/// rerun budget still covers is not counted. [`classify_pr`] reports
/// `WaitingRequired` while any required check runs, so recovery waits for a
/// settled head; the `blocked_on` report reads this instead so a red head
/// never reads as merely pending
/// ([`ejection_guards::EjectionGuards::red_outranks_pending`]).
#[must_use]
pub fn failed_required_contexts(pr: &StewardPullRequest, policy: &StewardPolicy) -> Vec<String> {
    let (_, mut failed, _) = bucket_required_checks(pr, policy, &BTreeMap::new());
    failed.sort();
    failed.dedup();
    failed
}

/// Sort every required rule into waiting, failed and transient-interrupted.
fn bucket_required_checks(
    pr: &StewardPullRequest,
    policy: &StewardPolicy,
    transient_attempts: &BTreeMap<u64, u32>,
) -> (Vec<String>, Vec<String>, BTreeSet<u64>) {
    let selected = selected_checks(pr, policy);
    let mut waiting = Vec::new();
    let mut failed = Vec::new();
    let mut transient_runs = BTreeSet::new();
    // The approval job fails its check run while a head only awaits a verdict,
    // after posting a `pending` commit status. Waiting for the reviewer is not
    // a failed check, so the pending status decides: it is never a pass.
    let approval_pending = approval_status_pending(pr, policy);
    let approval_context = policy.approval_context.trim();
    let mut approval_waiting = Vec::new();
    let deliberate = crate::deliberate_cancel::markers(&pr.checks);
    let mut cancelled_on_purpose = Vec::new();
    for (context, check) in selected {
        let waits = check.is_none_or(|check| !check.status.eq_ignore_ascii_case("COMPLETED"));
        if waits {
            waiting.push(context);
            continue;
        }
        if approval_pending
            && check.is_some_and(|check| check.name.eq_ignore_ascii_case(approval_context))
        {
            approval_waiting.push(context);
            continue;
        }
        let Some(check) = check else { continue };
        let conclusion = check
            .conclusion
            .as_deref()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if matches!(conclusion.as_str(), "SUCCESS" | "NEUTRAL" | "SKIPPED") {
            continue;
        }
        // Cancelled on purpose: neither red nor re-run until the marker is
        // lifted, and never a pass.
        if conclusion == "CANCELLED" && crate::deliberate_cancel::holds(&deliberate, check.run_id) {
            cancelled_on_purpose.push(context);
            continue;
        }
        if is_transient_conclusion(&conclusion)
            && let Some(run_id) = check.run_id
            && transient_attempts.get(&run_id).copied().unwrap_or(0)
                < crate::transient_interruption::clamp_rerun_budget(policy.max_transient_reruns)
        {
            transient_runs.insert(run_id);
        } else {
            failed.push(context);
        }
    }
    // Neither wait may mask a genuine terminal failure in another required
    // check: the failure stays actionable for the author and recovery.
    if failed.is_empty() {
        waiting.extend(approval_waiting);
        waiting.extend(cancelled_on_purpose);
    }
    (waiting, failed, transient_runs)
}

/// Whether a steward `ArmMergeQueue` decision survives the head-scoped queue
/// verdict.
///
/// [`classify_pr`] reads only the pull request's own head checks, and a
/// `failed_checks` ejection leaves those green: the merge group failed, not
/// the head's own run. So on its own it re-enqueues a head the queue just
/// ejected. The steward's enqueue sets `SHIPYARD_INTERNAL_QUEUE_MUTATION`, so
/// the `ghapp` arm guard does not judge it; this is the same verdict applied
/// in its place. An unreadable queue state is never permission.
#[must_use]
pub fn arm_survives_queue_state(
    decision: &StewardDecision,
    verdict: &crate::pr_queue_state::InternalEnqueueVerdict,
) -> bool {
    matches!(decision, StewardDecision::ArmMergeQueue)
        && matches!(
            verdict,
            crate::pr_queue_state::InternalEnqueueVerdict::Admit
        )
}

/// Fleet hold labels that deny admission: `owner-decision` (needs the owner),
/// `superseded`, any `PARKED/<platform>`, and the deliberate holds in
/// [`crate::pr_watch::flags::HOLD_LABELS`] (`shipyard:hold`,
/// `shipyard:no-auto-merge`). This is the one place they are evaluated;
/// classification, the exact-head merge, native arming, the backstop
/// pre-selection, and the `blocked_on` report all read it. A held pull request
/// reads `excluded_label:<label>`, so the steward never routes it to the repair
/// lane (no `required_failed`, `merge_state` or loop escalation for it).
pub const OWNER_DECISION_LABEL: &str = "owner-decision";
/// The `superseded` hold label.
pub const SUPERSEDED_LABEL: &str = "superseded";
/// Prefix of a `PARKED/<platform>` hold label, lower-cased.
pub const PARKED_LABEL_PREFIX: &str = "parked/";

/// The first fleet hold label in `labels`, in the PR's own spelling.
#[must_use]
pub fn excluded_admission_label(labels: &[String]) -> Option<String> {
    labels
        .iter()
        .find(|label| {
            label.eq_ignore_ascii_case(OWNER_DECISION_LABEL)
                || label.eq_ignore_ascii_case(SUPERSEDED_LABEL)
                || label.to_ascii_lowercase().starts_with(PARKED_LABEL_PREFIX)
                || crate::pr_watch::flags::is_hold_label(label)
        })
        .cloned()
}

fn has_pr_label(pr: &StewardPullRequest, expected: &str) -> bool {
    pr.labels
        .iter()
        .any(|label| label.eq_ignore_ascii_case(expected))
}

fn classify_provenance(pr: &StewardPullRequest, policy: &StewardPolicy) -> Option<StewardDecision> {
    let labels = matching_provenance_blockers(pr, policy);
    (!labels.is_empty()).then_some(StewardDecision::ProvenanceBlocked { labels })
}

/// Configured provenance blockers currently attached to a PR.
///
/// GitHub label names are case-insensitive. Returning configured spellings
/// keeps JSON decisions stable even if a hostile or legacy client varies case.
#[must_use]
pub fn matching_provenance_blockers(
    pr: &StewardPullRequest,
    policy: &StewardPolicy,
) -> Vec<String> {
    policy
        .provenance_blocking_labels
        .iter()
        .filter(|blocker| {
            pr.labels
                .iter()
                .any(|label| label.eq_ignore_ascii_case(blocker))
        })
        .cloned()
        .collect()
}

fn classify_label_exclusion(
    pr: &StewardPullRequest,
    policy: &StewardPolicy,
) -> Option<StewardDecision> {
    if has_pr_label(pr, &policy.opt_out_label) {
        return Some(StewardDecision::OptedOut);
    }
    excluded_admission_label(&pr.labels).map(|label| StewardDecision::ExcludedLabel { label })
}

fn classify_management(pr: &StewardPullRequest, policy: &StewardPolicy) -> Option<StewardDecision> {
    let managed_label = policy.managed_label.as_deref()?;
    let labelled = pr
        .labels
        .iter()
        .any(|label| label.eq_ignore_ascii_case(managed_label));
    // Fleet-authored branches are managed by default. The opt-out label is
    // checked by `classify_pr` before this function, so a fleet PR cannot sit
    // unmanaged merely because a handoff label was not copied yet.
    if is_implicitly_managed(pr) && !labelled {
        return None;
    }
    if !labelled {
        return Some(StewardDecision::Unmanaged);
    }
    (!has_successful_status(pr, &policy.handoff_context)).then_some(StewardDecision::HandoffMissing)
}

/// The decision for an unlabeled pull request from a bot the base config
/// adopts ([`is_adoptable_bot_author`]), or `None` to leave it `Unmanaged`.
///
/// Adoption happens only at a head that is admissible right now, so it never
/// buys a bot's pull request a rerun, a repair agent or a wake: the approval
/// context must be a required check bound to an app (on any merge path, not
/// only the no-queue one), no newer approval status may disagree, and the
/// head must classify `ArmMergeQueue` with its queue position set aside,
/// which means every required check, the approval among them, is green from
/// its bound producer at this exact head. A queued adopted head reports
/// `Queued`, so it is not relabelled while it waits in the queue. Every
/// other state, including any transient rerun, stays `Unmanaged`.
fn classify_bot_adoption(
    pr: &StewardPullRequest,
    policy: &StewardPolicy,
    transient_attempts: &BTreeMap<u64, u32>,
) -> Option<StewardDecision> {
    if !is_adoptable_bot_author(pr, policy)
        || !approval_rule_is_app_bound(policy)
        || !approval_status_agrees(pr, policy)
    {
        return None;
    }
    let unqueued = StewardPullRequest {
        queue_position: None,
        ..pr.clone()
    };
    (classify_admission(&unqueued, policy, transient_attempts) == StewardDecision::ArmMergeQueue)
        .then(|| classify_admission(pr, policy, transient_attempts))
}

/// Whether the approval context is a required check bound to an app, so no
/// other actor can post a status that satisfies it.
fn approval_rule_is_app_bound(policy: &StewardPolicy) -> bool {
    let context = policy.approval_context.trim();
    !context.is_empty()
        && policy
            .required_checks
            .iter()
            .any(|check| check.context == context && check.app_id.is_some())
}

/// Whether `pr` was opened by a GitHub App bot the base config adopts
/// (`[auto_merge] adopt_bot_authors`).
///
/// Only the bot form `gh` (and the in-process reader) give an App author,
/// `app/<login>`, matches: a user account cannot have a `/` in its login, so
/// a person named like a configured bot is never adopted. The author is
/// GitHub's record of who opened the pull request, not anything its content
/// controls.
#[must_use]
pub fn is_adoptable_bot_author(pr: &StewardPullRequest, policy: &StewardPolicy) -> bool {
    pr.author
        .as_deref()
        .and_then(|author| author.strip_prefix("app/"))
        .is_some_and(|login| {
            !login.is_empty()
                && policy
                    .ejection_guards
                    .adopt_bot_authors
                    .iter()
                    .any(|bot| bot.eq_ignore_ascii_case(login))
        })
}

/// Whether `pr` is a bot's pull request the steward would hold only by
/// adoption: its author is listed ([`is_adoptable_bot_author`]) and it was
/// never handed off with the managed label.
///
/// Such a head is admitted only on an `Approved` exact-head gate, never on
/// `NotRequired`: with no handoff, the reviewer's verdict for that head is
/// the only authority, and a required check bound to GitHub Actions can be
/// produced by a job the head's own workflow defines.
#[must_use]
pub fn is_adopted_bot_pull_request(pr: &StewardPullRequest, policy: &StewardPolicy) -> bool {
    is_adoptable_bot_author(pr, policy)
        && !policy
            .managed_label
            .as_deref()
            .is_some_and(|managed| has_pr_label(pr, managed))
}

/// Whether this pull request is implicitly managed by the local fleet.
///
/// Fleet-authored pull requests are managed even before the explicit handoff
/// label is copied. Keep this predicate shared with observation hydration so
/// an unlabeled fleet pull request receives the same complete check set that
/// classification will consult. Other bot or App authors must carry the
/// explicit handoff label, except that a base may adopt named bots at an
/// admissible head ([`is_adoptable_bot_author`]); a branch prefix is not an
/// authority signal.
#[must_use]
pub fn is_implicitly_managed(pr: &StewardPullRequest) -> bool {
    pr.author.as_deref().is_some_and(is_fleet_app)
}

fn normalized_app_login(author: &str) -> &str {
    author.strip_prefix("app/").unwrap_or(author)
}

fn is_fleet_app(author: &str) -> bool {
    normalized_app_login(author).eq_ignore_ascii_case("shipyard-local")
}

/// Whether the current immutable head carries a successful status context.
#[must_use]
pub fn has_successful_status(pr: &StewardPullRequest, context: &str) -> bool {
    pr.checks.iter().any(|check| {
        check.name.eq_ignore_ascii_case(context)
            && check.source == StewardCheckSource::StatusContext
            && check.status.eq_ignore_ascii_case("COMPLETED")
            && check
                .conclusion
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case("SUCCESS"))
    })
}

/// Whether every required check has a successful terminal conclusion on the
/// observed head. Missing, pending, failed and transient checks all answer
/// `false`.
#[must_use]
pub fn required_checks_all_succeeded(pr: &StewardPullRequest, policy: &StewardPolicy) -> bool {
    required_checks_green(&pr.checks, &policy.required_checks)
}

/// [`required_checks_all_succeeded`] over a bare rule set: every required rule
/// is satisfied on `checks` by a `SUCCESS`, `NEUTRAL` or `SKIPPED` conclusion,
/// selected exactly as admission selects it. Checks no rule names are never
/// consulted, so a cancelled advisory check cannot make a head red. An empty
/// rule set is never green.
#[must_use]
pub fn required_checks_green(checks: &[StewardCheck], required: &[RequiredCheck]) -> bool {
    !required.is_empty()
        && required.iter().all(|rule| {
            selected_required_check(checks, rule).is_some_and(|check| {
                check.status.eq_ignore_ascii_case("COMPLETED")
                    && matches!(
                        check
                            .conclusion
                            .as_deref()
                            .unwrap_or_default()
                            .to_ascii_uppercase()
                            .as_str(),
                        "SUCCESS" | "NEUTRAL" | "SKIPPED"
                    )
            })
        })
}

/// On a server-enforced base, the decision when the approval context's commit
/// status refuses the head; see [`approval_status_agrees`].
fn approval_status_refusal(
    pr: &StewardPullRequest,
    policy: &StewardPolicy,
) -> Option<StewardDecision> {
    if !policy.server_enforced_exact_head_merge() || approval_status_agrees(pr, policy) {
        return None;
    }
    let contexts = vec![format!(
        "{} (commit status)",
        policy.approval_context.trim()
    )];
    // A head awaiting its reviewer's verdict is waiting, not failed; it is
    // refused all the same.
    Some(if approval_status_pending(pr, policy) {
        StewardDecision::WaitingRequired { contexts }
    } else {
        StewardDecision::RequiredFailed { contexts }
    })
}

/// Whether the newest commit status named after the approval context is
/// `pending`: the head awaits its reviewer's verdict. Pending never satisfies
/// the rule (see [`approval_status_agrees`]); it only reads as waiting.
#[must_use]
pub fn approval_status_pending(pr: &StewardPullRequest, policy: &StewardPolicy) -> bool {
    let context = policy.approval_context.trim();
    let app_id = policy
        .required_checks
        .iter()
        .find(|rule| rule.context.eq_ignore_ascii_case(context))
        .and_then(|rule| rule.app_id);
    approval_awaiting(&pr.checks, context, app_id)
}

/// Whether the newest commit status named `approval_context` on these checks
/// is `pending`: the head awaits a reviewer's verdict and nothing failed.
/// The steward's census and queue triage share this one reading, so a head
/// that has not been reviewed yet is waiting everywhere, never red.
///
/// When the rule is bound to an app (`app_id`), only that app's statuses
/// count, so another creator's status cannot mask a refusal. When the REST
/// history was read (rows carry an id), only those rows count: a rollup copy
/// of the same status has no description, so it cannot tell a legacy
/// "no verdict yet" refusal from a HOLD and must not outrank the REST row.
#[must_use]
pub fn approval_awaiting(
    checks: &[StewardCheck],
    approval_context: &str,
    app_id: Option<u64>,
) -> bool {
    let context = approval_context.trim();
    if context.is_empty() {
        return false;
    }
    let statuses: Vec<&StewardCheck> = checks
        .iter()
        .filter(|check| {
            check.source == StewardCheckSource::StatusContext
                && check.name.eq_ignore_ascii_case(context)
                && app_id.is_none_or(|app_id| check.app_id == Some(app_id))
        })
        .collect();
    let rest_read = statuses.iter().any(|status| status.check_id.is_some());
    statuses
        .into_iter()
        .filter(|status| !rest_read || status.check_id.is_some())
        .max_by(|left, right| cmp_recency(left, right))
        .is_some_and(|status| !status.status.eq_ignore_ascii_case("COMPLETED"))
}

/// The newest app-bound approval status description for this head, when the
/// status was read from REST. GraphQL rollup copies do not carry descriptions,
/// so a REST row always wins over a description-less copy of the same status.
#[must_use]
pub fn approval_status_description<'a>(
    checks: &'a [StewardCheck],
    approval_context: &str,
    app_id: Option<u64>,
) -> Option<&'a str> {
    let context = approval_context.trim();
    if context.is_empty() {
        return None;
    }
    let statuses: Vec<&StewardCheck> = checks
        .iter()
        .filter(|check| {
            check.source == StewardCheckSource::StatusContext
                && check.name.eq_ignore_ascii_case(context)
                && app_id.is_none_or(|app_id| check.app_id == Some(app_id))
        })
        .collect();
    let rest_read = statuses.iter().any(|status| status.check_id.is_some());
    statuses
        .into_iter()
        .filter(|status| !rest_read || status.check_id.is_some())
        .max_by(|left, right| cmp_recency(left, right))
        .and_then(|status| status.description.as_deref())
}

/// The description the approval status script gave a head with no verdict
/// yet, before it learned to post `pending` for that case. Consumers that pin
/// such a script still post `failure` with this text; it means "awaiting the
/// reviewer", exactly what the newer script says with `pending`.
pub const AWAITING_VERDICT_FAILURE_PREFIX: &str = "no reviewer verdict names head ";

/// Required statuses that judge review, not the code: their red is per pull
/// request (no verdict yet, approvals missing, a HOLD), never a sign the base
/// is broken.
pub const REVIEW_GATES: [&str; 3] = [
    "review-verdict",
    "post-review-verdict",
    "release-path-review",
];

/// Whether `name` is a review status: one of [`REVIEW_GATES`] or the
/// configured approval context.
#[must_use]
pub fn is_review_gate(name: &str, approval_context: &str) -> bool {
    let name = name.trim();
    REVIEW_GATES
        .iter()
        .any(|gate| name.eq_ignore_ascii_case(gate))
        || (!approval_context.trim().is_empty()
            && name.eq_ignore_ascii_case(approval_context.trim()))
}

/// The text after a HOLD naming `head` in a review status description, when
/// the status says a HOLD names this head: the approval status posts
/// `a HOLD naming head <sha> ...`, and a path-scoped review status such as
/// `release-path-review` posts `<paths>: a HOLD names head <sha> (comment
/// <id>)`. `None` when no HOLD is named or it names another head.
#[must_use]
pub fn review_hold<'a>(description: &'a str, head: &str) -> Option<&'a str> {
    let text = description.trim();
    ["a HOLD names head ", "a HOLD naming head "]
        .into_iter()
        .find_map(|marker| text.split_once(marker))
        .map(|(_, rest)| rest)
        .filter(|rest| {
            let short = rest
                .split(|ch: char| !ch.is_ascii_hexdigit())
                .next()
                .unwrap_or("");
            short.len() >= 7
                && head
                    .to_ascii_lowercase()
                    .starts_with(&short.to_ascii_lowercase())
        })
}

/// Why a red review status only waits on reviewers, read from its own
/// description and bound to `head`: `approvals_missing` for "needs N counted
/// APPROVEs of head <head> ...", `no_verdict` for "no reviewer verdict
/// names head <head>" or "awaiting reviewer verdict for head <head>". Any
/// other text, a description that names another head, or one that mentions a
/// HOLD in any case (`hold`, `held by`) returns `None`, so the status stays
/// red (fail closed).
#[must_use]
pub fn review_waiting(description: &str, head: &str) -> Option<&'static str> {
    let text = description.trim();
    // Any HOLD, in any case ("HOLD", "hold", "held by ..."), is never a wait.
    let lower = text.to_ascii_lowercase();
    if lower.contains("held by")
        || lower
            .split(|ch: char| !ch.is_ascii_alphanumeric())
            .any(|word| word == "hold" || word == "holds")
    {
        return None;
    }
    let names_head = |rest: &str| {
        let short = rest
            .split(|ch: char| !ch.is_ascii_hexdigit())
            .next()
            .unwrap_or("");
        short.len() >= 7
            && head
                .to_ascii_lowercase()
                .starts_with(&short.to_ascii_lowercase())
    };
    // GitHub cuts a status description at 140 characters, so the trailing
    // "; has M (...)" is often gone; "needs N counted APPROVEs of head <head>"
    // is what identifies it.
    if let Some((_, rest)) = text.split_once(" counted APPROVEs of head ")
        && text.contains(": needs ")
        && names_head(rest)
    {
        return Some("approvals_missing");
    }
    for prefix in [
        AWAITING_VERDICT_FAILURE_PREFIX,
        "awaiting reviewer verdict for head ",
    ] {
        if let Some(rest) = text.strip_prefix(prefix)
            && names_head(rest)
        {
            return Some("no_verdict");
        }
    }
    None
}

/// Whether a commit status is the approval script's "no verdict yet" refusal
/// (see [`AWAITING_VERDICT_FAILURE_PREFIX`]): read it as pending. A pending
/// status never satisfies a rule, so this can only turn red into waiting,
/// never into green.
#[must_use]
pub fn is_awaiting_verdict_failure(state: &str, description: Option<&str>) -> bool {
    state.eq_ignore_ascii_case("failure")
        && description.is_some_and(|text| text.starts_with(AWAITING_VERDICT_FAILURE_PREFIX))
}

/// Whether the newest commit status named after the approval context, if
/// there is one, agrees with the app-bound check run that satisfies the rule.
///
/// The bound rule is satisfied by a check run carrying the app id, or by a
/// commit status that app created; a status from any other creator never
/// satisfies it. But the canonical
/// `review-verdict` job succeeds whenever it posts a verdict and carries the
/// verdict itself in a status of the same name, so a check run can be green
/// while that status says the head is refused. A refusing status therefore
/// refuses; an absent one leaves the check run to decide.
#[must_use]
pub fn approval_status_agrees(pr: &StewardPullRequest, policy: &StewardPolicy) -> bool {
    let context = policy.approval_context.trim();
    latest_observation(pr.checks.iter().filter(|check| {
        check.source == StewardCheckSource::StatusContext
            && check.name.eq_ignore_ascii_case(context)
    }))
    .is_none_or(|status| {
        status.status.eq_ignore_ascii_case("COMPLETED")
            && status
                .conclusion
                .as_deref()
                .is_some_and(|conclusion| conclusion.eq_ignore_ascii_case("SUCCESS"))
    })
}

fn selected_checks<'a>(
    pr: &'a StewardPullRequest,
    policy: &'a StewardPolicy,
) -> Vec<(String, Option<&'a StewardCheck>)> {
    policy
        .required_checks
        .iter()
        .map(|required| {
            (
                required.label(),
                selected_required_check(&pr.checks, required),
            )
        })
        .collect()
}

/// Which observation the steward selects for one required rule on a head:
/// the rule, and the selected check's surface and producing app. The
/// verdict-App rollout reads it before each ruleset bind, to prove this
/// host picks the App's status for a rule bound to the App.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct RequiredSelection {
    /// The rule's context.
    pub context: String,
    /// The app the rule is bound to, when it is.
    pub required_app_id: Option<u64>,
    /// `check_run` or `status`; absent when nothing satisfies the rule's binding.
    pub selected_source: Option<&'static str>,
    /// The selected observation's producing app, when known.
    pub selected_app_id: Option<u64>,
    /// The selected observation's conclusion, else its status.
    pub selected_state: Option<String>,
}

/// [`RequiredSelection`] for every required rule of `policy` on `pr`.
#[must_use]
pub fn required_selections(
    pr: &StewardPullRequest,
    policy: &StewardPolicy,
) -> Vec<RequiredSelection> {
    policy
        .required_checks
        .iter()
        .map(|required| {
            let selected = selected_required_check(&pr.checks, required);
            RequiredSelection {
                context: required.context.clone(),
                required_app_id: required.app_id,
                selected_source: selected.map(|check| match check.source {
                    StewardCheckSource::CheckRun => "check_run",
                    StewardCheckSource::StatusContext => "status",
                }),
                selected_app_id: selected.and_then(|check| check.app_id),
                selected_state: selected.map(|check| {
                    check
                        .conclusion
                        .clone()
                        .unwrap_or_else(|| check.status.clone())
                }),
            }
        })
        .collect()
}

/// The observation that decides one required rule on this head: the newest
/// check run or commit status with the rule's context, restricted to the
/// rule's app when it is bound. A commit status counts for a bound rule only
/// when its creator acts for that app ([`status_creator_app_id`]), as GitHub's
/// own branch protection counts it. Admission, `blocked_on`, recovery and the
/// carrier all select through here so they agree on what satisfies a rule.
pub(crate) fn selected_required_check<'a>(
    checks: &'a [StewardCheck],
    required: &RequiredCheck,
) -> Option<&'a StewardCheck> {
    latest_observation(checks.iter().filter(|check| {
        check.name.eq_ignore_ascii_case(&required.context)
            && required
                .app_id
                .is_none_or(|app_id| check.app_id == Some(app_id))
    }))
}

/// Order two observations of the same context, newest last.
///
/// Monotonic IDs order same-surface terminal observations whenever both are
/// present; timestamps are only a fallback for mixed or incomplete rows. A
/// cancelled run is an interruption rather than a result, so it sorts below
/// every same-surface terminal result and cannot hide a failure or success.
pub(crate) fn cmp_recency(left: &StewardCheck, right: &StewardCheck) -> std::cmp::Ordering {
    if left.source == right.source
        && let (Some(left_id), Some(right_id)) = (left.check_id, right.check_id)
    {
        if is_cancelled(left) != is_cancelled(right) {
            if check_is_green(left) || check_is_green(right) {
                let recency = check_recency(left).cmp(&check_recency(right));
                if recency != std::cmp::Ordering::Equal {
                    return recency;
                }
            } else if is_terminal_failure(left) != is_terminal_failure(right) {
                return is_terminal_failure(left)
                    .then_some(std::cmp::Ordering::Greater)
                    .or_else(|| is_terminal_failure(right).then_some(std::cmp::Ordering::Less))
                    .expect("terminal-failure mismatch has one failing side");
            }
        }
        return left_id
            .cmp(&right_id)
            .then_with(|| check_is_green(right).cmp(&check_is_green(left)));
    }
    let recency = check_recency(left).cmp(&check_recency(right));
    if recency != std::cmp::Ordering::Equal {
        return recency;
    }
    // A status without an id can tie another status at timestamp precision.
    // Keep any tied non-green observation as the selected one so a green row
    // can never hide evidence that the context still holds the head.
    check_is_green(right).cmp(&check_is_green(left))
}

fn cmp_mixed_recency(left: &StewardCheck, right: &StewardCheck) -> std::cmp::Ordering {
    if left.source == right.source {
        return cmp_recency(left, right);
    }
    let left_cancelled = is_cancelled(left);
    let right_cancelled = is_cancelled(right);
    if left_cancelled != right_cancelled {
        if is_terminal_failure(left) != is_terminal_failure(right) {
            return is_terminal_failure(left)
                .then_some(std::cmp::Ordering::Greater)
                .or_else(|| is_terminal_failure(right).then_some(std::cmp::Ordering::Less))
                .expect("terminal-failure mismatch has one failing side");
        }
        return left_cancelled
            .then_some(std::cmp::Ordering::Greater)
            .or_else(|| right_cancelled.then_some(std::cmp::Ordering::Less))
            .expect("cancellation mismatch has one cancelled side");
    }
    let left_green = check_is_green(left);
    let right_green = check_is_green(right);
    if left_green != right_green {
        return left_green
            .then_some(std::cmp::Ordering::Less)
            .or_else(|| right_green.then_some(std::cmp::Ordering::Greater))
            .expect("outcome mismatch has one green side");
    }
    let recency = check_recency(left).cmp(&check_recency(right));
    if recency != std::cmp::Ordering::Equal {
        return recency;
    }
    check_is_green(right).cmp(&check_is_green(left))
}

fn latest_observation<'a, I>(checks: I) -> Option<&'a StewardCheck>
where
    I: IntoIterator<Item = &'a StewardCheck>,
{
    let mut by_source: [Vec<&StewardCheck>; 2] = [Vec::new(), Vec::new()];
    for check in checks {
        let index = match check.source {
            StewardCheckSource::CheckRun => 0,
            StewardCheckSource::StatusContext => 1,
        };
        by_source[index].push(check);
    }
    by_source
        .into_iter()
        .filter_map(latest_surface_observation)
        .max_by(|left, right| cmp_mixed_recency(left, right))
}

fn latest_surface_observation<'a, I>(checks: I) -> Option<&'a StewardCheck>
where
    I: IntoIterator<Item = &'a StewardCheck>,
{
    let mut pending = Vec::new();
    let mut terminal = Vec::new();
    let mut cancelled = Vec::new();
    for check in checks {
        if is_cancelled(check) {
            cancelled.push(check);
        } else if !check.status.eq_ignore_ascii_case("COMPLETED") {
            pending.push(check);
        } else {
            terminal.push(check);
        }
    }
    let pending_winner = pick_identified_or_timestamp(pending);
    let terminal_winner = pick_terminal(terminal);
    if let (Some(pending), Some(terminal)) = (pending_winner, terminal_winner) {
        return Some(if cmp_recency(pending, terminal).is_gt() {
            pending
        } else {
            terminal
        });
    }
    if let Some(pending) = pending_winner {
        return Some(pending);
    }
    if let Some(winner) = terminal_winner {
        if is_terminal_failure(winner) {
            return Some(winner);
        }
        let identified_cancelled: Vec<_> = cancelled
            .iter()
            .copied()
            .filter(|check| check.check_id.is_some())
            .collect();
        let cancellation_candidates = identified_cancelled;
        if check_is_green(winner) && cancellation_candidates.is_empty() {
            return Some(winner);
        }
        let mut candidates = vec![winner];
        candidates.extend(cancellation_candidates);
        return candidates
            .into_iter()
            .max_by(|left, right| cmp_recency(left, right));
    }
    pick_identified_or_timestamp(cancelled)
}

fn pick_terminal(checks: Vec<&StewardCheck>) -> Option<&StewardCheck> {
    let identified: Vec<_> = checks
        .iter()
        .copied()
        .filter(|check| check.check_id.is_some())
        .collect();
    let identified_winner = identified.into_iter().max_by(|left, right| {
        left.check_id
            .cmp(&right.check_id)
            .then_with(|| check_is_green(right).cmp(&check_is_green(left)))
    });
    let unidentified_winner = checks
        .into_iter()
        .filter(|check| check.check_id.is_none())
        .max_by(|left, right| cmp_recency(left, right));
    match (identified_winner, unidentified_winner) {
        (Some(with_id), Some(without_id))
            if check_is_green(with_id) && !check_is_green(without_id) =>
        {
            Some(without_id)
        }
        (Some(with_id), Some(without_id))
            if !check_is_green(with_id) && check_is_green(without_id) =>
        {
            Some(with_id)
        }
        (Some(with_id), _) => Some(with_id),
        (None, Some(without_id)) => Some(without_id),
        (None, None) => None,
    }
}

fn pick_identified_or_timestamp(checks: Vec<&StewardCheck>) -> Option<&StewardCheck> {
    let identified: Vec<_> = checks
        .iter()
        .copied()
        .filter(|check| check.check_id.is_some())
        .collect();
    if !identified.is_empty() {
        return identified.into_iter().max_by(|left, right| {
            left.check_id
                .cmp(&right.check_id)
                .then_with(|| check_is_green(right).cmp(&check_is_green(left)))
        });
    }
    checks
        .into_iter()
        .max_by(|left, right| cmp_recency(left, right))
}

fn is_cancelled(check: &StewardCheck) -> bool {
    check
        .conclusion
        .as_deref()
        .is_some_and(|conclusion| conclusion.eq_ignore_ascii_case("CANCELLED"))
}

fn is_terminal_failure(check: &StewardCheck) -> bool {
    check.status.eq_ignore_ascii_case("COMPLETED") && !check_is_green(check) && !is_cancelled(check)
}

/// Compare IDs when both are available and otherwise compare the supplied
/// timestamps. Callers that combine multiple observations must apply their
/// own fail-closed policy before using this primitive.
pub(crate) fn cmp_id_then_time<T: Ord>(
    left_id: Option<u64>,
    right_id: Option<u64>,
    left_time: &T,
    right_time: &T,
) -> std::cmp::Ordering {
    match (left_id, right_id) {
        (Some(left), Some(right)) => left.cmp(&right),
        _ => left_time.cmp(right_time),
    }
}

/// The Actions job id (the check-run id) in a check's details URL
/// (`.../actions/runs/<run>/job/<id>`).
pub(crate) fn job_id_from_url(url: &str) -> Option<u64> {
    let tail = url.split("/job/").nth(1)?;
    tail.split(['/', '?', '#']).next()?.parse().ok()
}

fn check_recency(check: &StewardCheck) -> (bool, &str, bool) {
    (
        check.observed_at.is_none() && !check.status.eq_ignore_ascii_case("COMPLETED"),
        check.observed_at.as_deref().unwrap_or_default(),
        check.status.eq_ignore_ascii_case("COMPLETED"),
    )
}

/// Whether a required check's conclusion makes its run a rerun candidate.
///
/// Only a cancellation can be an interruption; the live path then requires
/// the run's jobs to match [`crate::transient_interruption::classify_jobs`]
/// before any rerun. A timeout, a startup failure, or a stale check is a
/// result and is never rerun.
pub(crate) fn is_transient_conclusion(conclusion: &str) -> bool {
    conclusion == "CANCELLED"
}

/// True only for a complete hexadecimal SHA-1.
#[must_use]
pub fn is_full_sha(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// One queued/in-progress workflow-run observation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StewardRun {
    /// Workflow run ID.
    pub id: u64,
    /// Stable workflow ID.
    pub workflow_id: u64,
    /// GitHub workflow attempt number for this run ID.
    pub run_attempt: u64,
    /// Workflow display name.
    pub workflow: String,
    /// Immutable run head SHA.
    pub head_sha: String,
    /// Head branch, including merge-group branches.
    pub head_branch: String,
    /// GitHub run state.
    pub status: String,
    /// GitHub event (`pull_request`, `merge_group`, etc.).
    pub event: String,
    /// Pull request identity from the workflow-run payload, when present.
    pub pull_request_number: Option<u64>,
    /// Creation timestamp, used only for deterministic retention.
    pub created_at: String,
    /// Jobs fetched for queue-front pressure or preemption candidates.
    pub jobs: Vec<StewardJob>,
}

/// One workflow job used by conservative capacity-preemption policy.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StewardJob {
    /// Workflow job database ID.
    pub id: u64,
    /// Job display name.
    pub name: String,
    /// GitHub job status.
    pub status: String,
    /// Terminal conclusion, when GitHub has completed the job.
    pub conclusion: Option<String>,
    /// Runner labels requested by the job.
    pub labels: Vec<String>,
    /// Assigned runner name, when any.
    pub runner_name: Option<String>,
}

/// Why a queued workflow run is safe to cancel.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunCancellationReason {
    /// Legacy non-authorizing value retained for backwards-compatible reports.
    ///
    /// Same-head runs can differ in inputs that GitHub's run observation does
    /// not expose, so this reason must never authorize cancellation.
    DuplicateImmutableHead,
    /// Pull-request branch has advanced to a different immutable head.
    SupersededPullRequestHead,
    /// Merge queue has materialized a newer speculative head for the same PR.
    SupersededMergeGroupHead,
    /// An advisory PR workflow owns shared preamble capacity.
    AdvisoryPreambleCapacityTheft,
    /// Legacy ledger value retained so interrupted pre-release state can be
    /// read and safely rejected; this reason never authorizes a cancellation.
    LowerPriorityBranchPreamble,
}

/// One conservative queued-run cancellation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RunCancellation {
    /// Workflow run ID.
    pub run_id: u64,
    /// Cancellation reason.
    pub reason: RunCancellationReason,
}

/// Inputs that prove a queue front is old enough to justify bounded preemption.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueueFrontPressure {
    /// Exact speculative merge-group SHA at the queue front.
    pub head_sha: String,
    /// Whether the front has exceeded the configured wait threshold.
    pub old_enough: bool,
}

/// Plan at most `max_preemptions` incident-safe in-progress cancellations.
///
/// Only explicitly advisory PR workflows with a running shared-preamble job
/// are eligible. Required workflows, pushes, merge groups, unknown
/// workflows/jobs, and any run whose expensive `pulp-build` leg was already
/// observed as started are never selected.
#[must_use]
pub fn plan_capacity_preemptions(
    runs: &[StewardRun],
    opted_out_pull_requests: &BTreeSet<u64>,
    policy: &CapacityPreemptionPolicy,
    pressure: &QueueFrontPressure,
    attempted_heads: &BTreeSet<String>,
    max_preemptions: usize,
) -> Vec<RunCancellation> {
    if !policy.is_enabled()
        || max_preemptions == 0
        || !pressure.old_enough
        || !is_full_sha(&pressure.head_sha)
    {
        return Vec::new();
    }
    if !queue_front_waits_for_pool(runs, &pressure.head_sha, policy) {
        return Vec::new();
    }

    let mut candidates = runs
        .iter()
        .filter_map(|run| {
            let reason = preemption_reason(run, opted_out_pull_requests, policy)?;
            if attempted_heads.contains(&preemption_key(run)) {
                return None;
            }
            Some((run, reason))
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|(left, left_reason), (right, right_reason)| {
        preemption_rank(*left_reason)
            .cmp(&preemption_rank(*right_reason))
            .then_with(|| left.created_at.cmp(&right.created_at))
            .then_with(|| left.id.cmp(&right.id))
    });
    candidates
        .into_iter()
        .take(max_preemptions.min(1))
        .map(|(run, reason)| RunCancellation {
            run_id: run.id,
            reason,
        })
        .collect()
}

/// Prove that the exact merge-group front still has recognized pool work waiting.
#[must_use]
pub fn queue_front_waits_for_pool(
    runs: &[StewardRun],
    head_sha: &str,
    policy: &CapacityPreemptionPolicy,
) -> bool {
    is_full_sha(head_sha)
        && runs.iter().any(|run| {
            run.event == "merge_group"
                && run.head_sha.eq_ignore_ascii_case(head_sha)
                && run.jobs.iter().any(|job| {
                    is_waiting(&job.status)
                        && (policy.job_uses_preamble(job) || policy.job_is_expensive(job))
                })
        })
}

fn preemption_reason(
    run: &StewardRun,
    opted_out_pull_requests: &BTreeSet<u64>,
    policy: &CapacityPreemptionPolicy,
) -> Option<RunCancellationReason> {
    if run.event != "pull_request"
        || !run.status.eq_ignore_ascii_case("in_progress")
        || !is_full_sha(&run.head_sha)
    {
        return None;
    }
    let pull_request_number = run.pull_request_number?;
    if opted_out_pull_requests.contains(&pull_request_number) {
        return None;
    }
    let running_preamble = run
        .jobs
        .iter()
        .any(|job| job.status.eq_ignore_ascii_case("in_progress") && policy.job_uses_preamble(job));
    if !running_preamble
        || run
            .jobs
            .iter()
            .any(|job| expensive_leg_started(job, policy) || unknown_active_job(job, policy))
    {
        return None;
    }
    if policy.workflow_is_advisory(&run.workflow) {
        Some(RunCancellationReason::AdvisoryPreambleCapacityTheft)
    } else {
        None
    }
}

/// Return whether a workflow name is explicitly allowed for capacity preemption.
///
/// This list is intentionally exact and fail-closed. A workflow merely containing
/// the word "advisory" must not gain cancellation authority.
#[must_use]
pub fn is_capacity_preemption_workflow(workflow: &str, policy: &CapacityPreemptionPolicy) -> bool {
    policy.workflow_is_advisory(workflow)
}

/// Revalidate that a live run still satisfies the exact planned preemption.
#[must_use]
pub fn is_safe_capacity_preemption(
    run: &StewardRun,
    opted_out_pull_requests: &BTreeSet<u64>,
    policy: &CapacityPreemptionPolicy,
    expected_reason: RunCancellationReason,
) -> bool {
    preemption_reason(run, opted_out_pull_requests, policy) == Some(expected_reason)
}

fn expensive_leg_started(job: &StewardJob, policy: &CapacityPreemptionPolicy) -> bool {
    policy.job_is_expensive(job)
        && !is_waiting(&job.status)
        && !(job.status == "completed" && job.conclusion.as_deref() == Some("skipped"))
}

fn is_waiting(status: &str) -> bool {
    matches!(
        status.to_ascii_lowercase().as_str(),
        "queued" | "waiting" | "pending" | "requested"
    )
}

fn unknown_active_job(job: &StewardJob, policy: &CapacityPreemptionPolicy) -> bool {
    if !is_nonterminal(&job.status)
        || policy.job_uses_preamble(job)
        || policy.job_is_expensive(job)
        || policy.job_is_known_hosted(job)
    {
        return false;
    }
    true
}

fn is_nonterminal(status: &str) -> bool {
    matches!(
        status.to_ascii_lowercase().as_str(),
        "queued" | "waiting" | "pending" | "requested" | "in_progress"
    )
}

fn has_label(job: &StewardJob, expected: &str) -> bool {
    job.labels
        .iter()
        .any(|label| label.eq_ignore_ascii_case(expected))
}

/// Stable attempt key shared by the planner and durable adapter ledger.
#[must_use]
pub fn preemption_key(run: &StewardRun) -> String {
    format!(
        "{}:{}",
        run.workflow.to_ascii_lowercase(),
        run.head_sha.to_ascii_lowercase()
    )
}

fn preemption_rank(reason: RunCancellationReason) -> u8 {
    match reason {
        RunCancellationReason::AdvisoryPreambleCapacityTheft => 0,
        RunCancellationReason::LowerPriorityBranchPreamble => 1,
        _ => 2,
    }
}

/// Plan queued-run supersedence cleanup.
///
/// Runs observed in progress are never planned; a queued run that advances
/// before cancellation is re-read and left alone. GitHub may still reject a
/// cancellation when its run state changes after that final observation.
/// Push/schedule runs are never touched.
/// The planner only acts when a PR or merge-group run's immutable full SHA is
/// different from the corresponding current authoritative head. Same-head
/// duplicates are deliberately left to GitHub.
#[must_use]
pub fn plan_run_coalescing(
    runs: &[StewardRun],
    current_pr_heads: &BTreeMap<u64, String>,
    current_merge_group_heads: &BTreeMap<u64, String>,
    opted_out_pull_requests: &BTreeSet<u64>,
) -> Vec<RunCancellation> {
    let mut reasons = BTreeMap::<u64, RunCancellationReason>::new();
    for run in runs {
        if !run.status.eq_ignore_ascii_case("queued") || !is_full_sha(&run.head_sha) {
            continue;
        }
        let Some(pr_number) = run_pull_request_number(run) else {
            continue;
        };
        if opted_out_pull_requests.contains(&pr_number) {
            continue;
        }
        if run.event == "pull_request"
            && let Some(current) = current_pr_heads.get(&pr_number)
            && is_full_sha(current)
            && !current.eq_ignore_ascii_case(&run.head_sha)
        {
            reasons.insert(run.id, RunCancellationReason::SupersededPullRequestHead);
        } else if run.event == "merge_group"
            && let Some(current) = current_merge_group_heads.get(&pr_number)
            && is_full_sha(current)
            && !current.eq_ignore_ascii_case(&run.head_sha)
        {
            reasons.insert(run.id, RunCancellationReason::SupersededMergeGroupHead);
        }
    }

    reasons
        .into_iter()
        .map(|(run_id, reason)| RunCancellation { run_id, reason })
        .collect()
}

/// Whether a coalescing reason proves immutable-head supersedence strongly
/// enough to authorize GitHub cancellation.
#[must_use]
pub fn coalescing_reason_authorizes(reason: RunCancellationReason) -> bool {
    matches!(
        reason,
        RunCancellationReason::SupersededPullRequestHead
            | RunCancellationReason::SupersededMergeGroupHead
    )
}

fn run_pull_request_number(run: &StewardRun) -> Option<u64> {
    run.pull_request_number.or_else(|| {
        (run.event == "merge_group")
            .then(|| merge_group_pr(&run.head_branch))
            .flatten()
    })
}

/// Extract a PR number from GitHub's merge-group branch convention.
#[must_use]
pub fn merge_group_pr(branch: &str) -> Option<u64> {
    crate::merge_queue_liveness::merge_group_pr(branch)
}

#[cfg(test)]
mod tests;
