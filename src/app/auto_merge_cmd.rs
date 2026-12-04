use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    CliFailure,
    cli::{MergeMethod, MergeResult},
};
use crate::config::LoadedConfig;
use crate::gh::{GhAuthPolicy, GhAuthSourceSummary, GhClient, GhSupervision};
use crate::identity::RuntimeMode;
use crate::merge_queue::{
    DEFAULT_ERROR_BUDGET, DEFAULT_SETTLE_WINDOW, PollContext, QueuePollClass, classify_poll,
    parse_pr_observation, parse_queue_snapshot,
};
use crate::merge_queue_control::MergeQueueMutationGuard;
use crate::metrics::MetricsStore;
use crate::metrics::merge_receipt::{MergeReceipt, SCHEMA as MERGE_RECEIPT_SCHEMA};
use crate::output::write_json_envelope;
use crate::ship_state::{ShipState, ShipStatePrLock, ShipStateStore};
use crate::watch::ship_terminal_verdict;
use crate::writer_domain_lease::ProductionWriterDomainLease;

pub(super) struct AutoMergeRequest {
    pub(super) mode: RuntimeMode,
    pub(super) global_dir: PathBuf,
    pub(super) pr: u64,
    pub(super) merge_method: MergeMethod,
    pub(super) delete_branch: bool,
    pub(super) admin: bool,
    pub(super) pr_snapshot_file: Option<PathBuf>,
    pub(super) merge_command: Option<PathBuf>,
    pub(super) merge_result: Option<MergeResult>,
    /// Exact validation identity whose completed proof authorized this merge
    /// phase. Standalone `auto-merge` calls intentionally leave this absent;
    /// `ship` always supplies its captured terminal state so a later same-PR
    /// submission cannot redirect the old job's merge authority.
    pub(super) expected_validation: Option<ValidatedShipIdentity>,
}

/// Immutable part of a ship-state that binds validation proof to merge
/// authority. Queue timestamps and evidence may advance during stewardship;
/// these fields may not change without a new validation request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ValidatedShipIdentity {
    repo: String,
    pr: u64,
    branch: String,
    base_branch: String,
    head_sha: String,
    policy_signature: String,
}

impl From<&ShipState> for ValidatedShipIdentity {
    fn from(state: &ShipState) -> Self {
        Self {
            repo: state.repo.clone(),
            pr: state.pr,
            branch: state.branch.clone(),
            base_branch: state.base_branch.clone(),
            head_sha: state.head_sha.clone(),
            policy_signature: state.policy_signature.clone(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum AutoMergeOutcome {
    AlreadyMerged,
    PrNotFound,
    InFlight {
        evidence: BTreeMap<String, String>,
    },
    TargetFailed {
        failing_targets: Vec<String>,
        evidence: BTreeMap<String, String>,
    },
    MergeFailed {
        error: String,
    },
    /// Automatic merge is mechanically unavailable and must not be retried.
    AutomaticMergeRefused {
        detail: String,
    },
    /// Native GitHub queue admission is pending or active for a governed base.
    /// The ship state remains active until GitHub's merge queue lands the PR.
    Enqueued,
    /// The live PR head SHA advanced past the validated merge-candidate SHA
    /// (someone pushed new commits to the branch after validation). Refuse
    /// to merge the stale validated SHA; leave the ship state active so the
    /// new head can be re-validated. See issue #321.
    SupersededSha {
        validated: String,
        current: String,
    },
    /// A newer same-PR submission replaced a completed validation identity
    /// without necessarily changing the head SHA. No merge mutation ran.
    ValidationIdentityMismatch {
        detail: String,
    },
    Merged {
        cleanup_warning: Option<String>,
    },
}

const QUEUE_POLL_INTERVAL: Duration = Duration::from_secs(15);
const QUEUE_WAIT_TIMEOUT: Duration = Duration::from_hours(2);

#[derive(Debug)]
pub(super) enum AutoMergeOperationError {
    Store(std::io::Error),
}

impl std::fmt::Display for AutoMergeOperationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for AutoMergeOperationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
        }
    }
}

#[allow(clippy::too_many_lines)]
pub(super) fn execute_auto_merge(
    store: &ShipStateStore,
    cwd: &Path,
    request: &AutoMergeRequest,
) -> Result<AutoMergeOutcome, AutoMergeOperationError> {
    if let Some(detail) = synthetic_merge_hooks_production_refusal(
        request.mode,
        request.merge_command.is_some(),
        request.merge_result.is_some(),
    ) {
        return Ok(AutoMergeOutcome::AutomaticMergeRefused { detail });
    }
    let repository = super::branch_cmd::detect_repo_from_remote(cwd, None);
    let discovered = repository.as_ref().map_or_else(
        || store.get(request.pr),
        |repository| store.get_scoped(repository, request.pr),
    );
    let Some(discovered) = discovered else {
        return Ok(
            if pr_is_merged(request.pr, cwd, request.pr_snapshot_file.as_deref()) {
                AutoMergeOutcome::AlreadyMerged
            } else {
                AutoMergeOutcome::PrNotFound
            },
        );
    };
    let lock = store
        .lock_pr_scoped(&discovered.repo, request.pr)
        .map_err(AutoMergeOperationError::Store)?;
    let Some(mut state) = store.get_locked_scoped(&discovered.repo, request.pr, &lock) else {
        return Ok(AutoMergeOutcome::PrNotFound);
    };
    if let Some(outcome) = request
        .expected_validation
        .as_ref()
        .and_then(|expected| validation_identity_mismatch(expected, &state))
    {
        return Ok(outcome);
    }

    match ship_terminal_verdict(&state) {
        None => Ok(AutoMergeOutcome::InFlight {
            evidence: state.evidence_snapshot,
        }),
        Some(false) => Ok(AutoMergeOutcome::TargetFailed {
            failing_targets: failing_required_targets(&state),
            evidence: state.evidence_snapshot,
        }),
        Some(true) => {
            if let Err(outcome) = validate_live_pr_before_merge(store, cwd, request, &state) {
                return Ok(outcome);
            }

            let merge_disposition = match merge_pr(
                store,
                &lock,
                cwd,
                &mut state,
                request.mode,
                &request.global_dir,
                request.merge_method,
                request.delete_branch,
                request.admin,
                request.merge_command.as_deref(),
                request.merge_result,
            ) {
                Ok(disposition) => disposition,
                Err(error) => {
                    if is_automatic_merge_refusal(&error) {
                        return Ok(AutoMergeOutcome::AutomaticMergeRefused { detail: error });
                    }
                    if merge_error_confirms_merged(&error)
                        || pr_is_merged(request.pr, cwd, request.pr_snapshot_file.as_deref())
                    {
                        let receipt_warning = if request.merge_result.is_none()
                            && request.merge_command.is_none()
                            && can_emit_confirmed_merge_receipt(&state)
                        {
                            emit_confirmed_merge_receipt(store, cwd, &state).err()
                        } else {
                            None
                        };
                        store
                            .archive_scoped_locked(&state.repo, request.pr, &lock)
                            .map_err(AutoMergeOperationError::Store)?;
                        return Ok(AutoMergeOutcome::Merged {
                            cleanup_warning: Some(join_warnings(Some(error), receipt_warning)),
                        });
                    }
                    return Ok(AutoMergeOutcome::MergeFailed { error });
                }
            };
            let cleanup_warning = match merge_disposition {
                MergeDisposition::Enqueued => {
                    if let Err(error) = store.save_scoped_locked(&state, &lock) {
                        return Ok(AutoMergeOutcome::MergeFailed {
                            error: format!("failed to persist merge-queue admission: {error}"),
                        });
                    }
                    return Ok(AutoMergeOutcome::Enqueued);
                }
                MergeDisposition::Merged { cleanup_warning } => {
                    let receipt_warning = if request.merge_result.is_none()
                        && request.merge_command.is_none()
                        && can_emit_confirmed_merge_receipt(&state)
                    {
                        emit_confirmed_merge_receipt(store, cwd, &state)
                    } else {
                        Ok(())
                    };
                    join_warning_options(cleanup_warning, receipt_warning.err())
                }
            };
            store
                .archive_scoped_locked(&state.repo, request.pr, &lock)
                .map_err(AutoMergeOperationError::Store)?;
            Ok(AutoMergeOutcome::Merged { cleanup_warning })
        }
    }
}

fn validation_identity_mismatch(
    expected: &ValidatedShipIdentity,
    current: &ShipState,
) -> Option<AutoMergeOutcome> {
    let mut changed = Vec::new();
    if !expected.repo.eq_ignore_ascii_case(&current.repo) {
        changed.push("repository");
    }
    if expected.pr != current.pr {
        changed.push("pull-request number");
    }
    if expected.branch != current.branch {
        changed.push("head branch");
    }
    if expected.base_branch != current.base_branch {
        changed.push("base branch");
    }
    if !shas_match(&expected.head_sha, &current.head_sha) {
        changed.push("head SHA");
    }
    if expected.policy_signature != current.policy_signature {
        changed.push("validation policy");
    }
    (!changed.is_empty()).then(|| AutoMergeOutcome::ValidationIdentityMismatch {
        detail: format!(
            "completed validation identity for PR #{} was replaced before merge ({changed}); refusing stale merge authority",
            expected.pr,
            changed = changed.join(", ")
        ),
    })
}

fn same_validation_identity(left: &ShipState, right: &ShipState) -> bool {
    validation_identity_mismatch(&ValidatedShipIdentity::from(left), right).is_none()
}

/// Bind validated evidence to the live PR head and target immediately before
/// selecting merge governance. Snapshot-backed tests have no authority to
/// revoke; production runs revoke any exact-head native merge authority on the
/// PR's current target before returning drift.
fn validate_live_pr_before_merge(
    store: &ShipStateStore,
    cwd: &Path,
    request: &AutoMergeRequest,
    state: &ShipState,
) -> Result<(), AutoMergeOutcome> {
    let Some(live_pr) = fetch_live_pr_target(
        request.pr,
        cwd,
        request.pr_snapshot_file.as_deref(),
        &state.base_branch,
    ) else {
        return Err(AutoMergeOutcome::MergeFailed {
            error: "failed to verify live PR head and base before merge".to_owned(),
        });
    };
    let revoke = || {
        if request.pr_snapshot_file.is_some() || !owns_native_merge_authority(state) {
            return Ok(());
        }
        revoke_drifted_native_merge(
            store,
            cwd,
            request.mode,
            &request.global_dir,
            &state_with_live_base(state, &live_pr.base_branch),
        )
    };
    if !shas_match(&live_pr.head_sha, &state.head_sha) {
        if let Err(error) = revoke() {
            return Err(AutoMergeOutcome::MergeFailed {
                error: format!(
                    "live PR head {} superseded validated SHA {}, but native merge revocation failed: {error}",
                    live_pr.head_sha, state.head_sha
                ),
            });
        }
        return Err(AutoMergeOutcome::SupersededSha {
            validated: state.head_sha.clone(),
            current: live_pr.head_sha,
        });
    }
    if live_pr.base_branch != state.base_branch {
        if let Err(error) = revoke() {
            return Err(AutoMergeOutcome::MergeFailed {
                error: format!(
                    "PR #{} was retargeted from validated base {} to {}, but native merge revocation failed: {error}",
                    state.pr, state.base_branch, live_pr.base_branch
                ),
            });
        }
        return Err(AutoMergeOutcome::MergeFailed {
            error: format!(
                "PR #{} was retargeted from validated base {} to {}; refusing merge",
                state.pr, state.base_branch, live_pr.base_branch
            ),
        });
    }
    Ok(())
}

fn state_with_live_base(state: &ShipState, live_base: &str) -> ShipState {
    let mut revocation_state = state.clone();
    live_base.clone_into(&mut revocation_state.base_branch);
    revocation_state
}

#[allow(clippy::too_many_arguments)]
pub(super) fn auto_merge<W: Write>(
    store: &ShipStateStore,
    cwd: &Path,
    mode: RuntimeMode,
    global_dir: &Path,
    pr: u64,
    merge_method: MergeMethod,
    delete_branch: bool,
    admin: bool,
    pr_snapshot_file: Option<PathBuf>,
    merge_command: Option<PathBuf>,
    merge_result: Option<MergeResult>,
    json: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let request = AutoMergeRequest {
        mode,
        global_dir: global_dir.to_path_buf(),
        pr,
        merge_method,
        delete_branch,
        admin,
        pr_snapshot_file,
        merge_command,
        merge_result,
        expected_validation: None,
    };
    let outcome = execute_auto_merge(store, cwd, &request)
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    render_auto_merge_outcome(outcome, pr, json, stdout)
}

/// Render an `AutoMergeOutcome` as a CLI event and map it to the
/// command's process exit code. Split out of `auto_merge` to keep that
/// function within the line budget.
fn render_auto_merge_outcome<W: Write>(
    outcome: AutoMergeOutcome,
    pr: u64,
    json: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    match outcome {
        AutoMergeOutcome::AlreadyMerged => {
            render_event(
                stdout,
                json,
                "already-merged",
                fields([("pr", Value::from(pr))]),
            )?;
            Ok(ExitCode::SUCCESS)
        }
        AutoMergeOutcome::PrNotFound => {
            render_event(
                stdout,
                json,
                "pr-not-found",
                fields([("pr", Value::from(pr))]),
            )?;
            Ok(ExitCode::from(2))
        }
        AutoMergeOutcome::InFlight { evidence } => {
            render_event(
                stdout,
                json,
                "in-flight",
                fields([("pr", Value::from(pr)), ("evidence", to_value(&evidence)?)]),
            )?;
            Ok(ExitCode::from(3))
        }
        AutoMergeOutcome::TargetFailed {
            failing_targets,
            evidence,
        } => {
            render_event(
                stdout,
                json,
                "target-failed",
                fields([
                    ("pr", Value::from(pr)),
                    ("failing_targets", to_value(&failing_targets)?),
                    ("evidence", to_value(&evidence)?),
                ]),
            )?;
            Ok(ExitCode::from(1))
        }
        AutoMergeOutcome::MergeFailed { error } => {
            render_event(
                stdout,
                json,
                "merge-failed",
                fields([("pr", Value::from(pr)), ("error", Value::from(error))]),
            )?;
            Ok(ExitCode::from(1))
        }
        AutoMergeOutcome::AutomaticMergeRefused { detail } => {
            render_event(
                stdout,
                json,
                "automatic-merge-refused",
                fields([("pr", Value::from(pr)), ("detail", Value::from(detail))]),
            )?;
            Ok(ExitCode::from(super::SHIP_EXIT_AUTOMATIC_MERGE_REFUSED))
        }
        AutoMergeOutcome::Enqueued => {
            render_event(stdout, json, "enqueued", fields([("pr", Value::from(pr))]))?;
            Ok(ExitCode::from(3))
        }
        AutoMergeOutcome::SupersededSha { validated, current } => {
            render_event(
                stdout,
                json,
                "superseded-sha",
                fields([
                    ("pr", Value::from(pr)),
                    ("validated", Value::from(validated)),
                    ("current", Value::from(current)),
                ]),
            )?;
            Ok(ExitCode::from(1))
        }
        AutoMergeOutcome::ValidationIdentityMismatch { detail } => {
            render_event(
                stdout,
                json,
                "validation-identity-mismatch",
                fields([("pr", Value::from(pr)), ("detail", Value::from(detail))]),
            )?;
            Ok(ExitCode::from(1))
        }
        AutoMergeOutcome::Merged { cleanup_warning } => {
            let mut data = fields([("pr", Value::from(pr))]);
            if let Some(warning) = cleanup_warning {
                data.insert("cleanup_warning".to_owned(), Value::from(warning));
            }
            render_event(stdout, json, "merged", data)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Serialize a value into a JSON `Value`, mapping serialization failures
/// to a `CliFailure` so render arms stay compact.
fn to_value<T: serde::Serialize>(value: &T) -> Result<Value, CliFailure> {
    serde_json::to_value(value).map_err(|error| CliFailure::new(1, error.to_string()))
}

fn pr_is_merged(pr: u64, cwd: &Path, snapshot_file: Option<&Path>) -> bool {
    let payload = if let Some(path) = snapshot_file {
        std::fs::read_to_string(path).ok()
    } else {
        let Ok(client) = gh_client(cwd) else {
            return false;
        };
        let Ok(mut command) = gh(&client, cwd) else {
            return false;
        };
        let output = command
            .args(["pr", "view", &pr.to_string(), "--json", "state"])
            .output()
            .ok();
        let Some(output) = output else {
            return false;
        };
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    };
    payload
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| {
            value
                .get("state")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .is_some_and(|state| state.eq_ignore_ascii_case("merged"))
}

struct LivePrTarget {
    head_sha: String,
    base_branch: String,
}

/// Fetch the live PR head SHA and base branch for the merge preflight.
///
/// Both values are authoritative: the head protects validated evidence and
/// the base selects the correct merge-governance path.
///
/// Reuses the same `--pr-snapshot-file` injection seam as `pr_is_merged`,
/// accepting either the GraphQL `gh pr view --json` shape (`headRefOid`)
/// or the REST `gh api repos/:r/pulls/:n` shape (`head.sha`, `base.ref`) so
/// tests can inject either. With no snapshot file it fetches the PR over REST.
fn fetch_live_pr_target(
    pr: u64,
    cwd: &Path,
    snapshot_file: Option<&Path>,
    snapshot_base_fallback: &str,
) -> Option<LivePrTarget> {
    let payload = if let Some(path) = snapshot_file {
        std::fs::read_to_string(path).ok()?
    } else {
        let client = gh_client(cwd).ok()?;
        let mut command = gh(&client, cwd).ok()?;
        let output = command
            .args(["api", &format!("repos/{{owner}}/{{repo}}/pulls/{pr}")])
            .current_dir(cwd)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let value = serde_json::from_str::<Value>(&payload).ok()?;
    let base_branch = base_branch_from_value(&value).or_else(|| {
        // Older deterministic fixtures only supplied the head. They do not
        // represent live GitHub authority, so retaining their seeded base is
        // safe while production REST responses remain fail-closed.
        snapshot_file
            .is_some()
            .then(|| snapshot_base_fallback.to_owned())
    })?;
    Some(LivePrTarget {
        head_sha: head_sha_from_value(&value)?,
        base_branch,
    })
}

/// Extract a head SHA from either the GraphQL (`headRefOid`) or the REST
/// (`head.sha`) PR payload shape.
fn head_sha_from_value(value: &Value) -> Option<String> {
    if let Some(sha) = value
        .get("headRefOid")
        .and_then(Value::as_str)
        .filter(|sha| !sha.is_empty())
    {
        return Some(sha.to_owned());
    }
    value
        .get("head")
        .and_then(|head| head.get("sha"))
        .and_then(Value::as_str)
        .filter(|sha| !sha.is_empty())
        .map(str::to_owned)
}

fn base_branch_from_value(value: &Value) -> Option<String> {
    value
        .get("baseRefName")
        .and_then(Value::as_str)
        .filter(|base| !base.is_empty())
        .or_else(|| {
            value
                .get("base")
                .and_then(|base| base.get("ref"))
                .and_then(Value::as_str)
                .filter(|base| !base.is_empty())
        })
        .map(str::to_owned)
}

/// Compare two head SHAs for full (not prefix) identity, case-insensitively
/// and tolerant of surrounding whitespace. Both sides must be non-empty, so an
/// empty or unreadable head never silently equals an empty validated SHA — the
/// preflight fails closed instead. Equality is full (never a prefix test), so a
/// short SHA can never satisfy a full one.
fn shas_match(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
    !a.is_empty() && !b.is_empty() && a.eq_ignore_ascii_case(b)
}

fn gh_client(cwd: &Path) -> Result<GhClient, String> {
    GhClient::from_cwd(RuntimeMode::Shipyard, cwd)
        .map_err(|error| format!("github auth config failed: {error}"))
}

fn gh(client: &GhClient, cwd: &Path) -> Result<Command, String> {
    client
        .prepare_command(cwd, None, GhSupervision::Supervised, GhAuthPolicy::Default)
        .map_err(|error| format!("gh command preparation failed: {error}"))
}

use crate::merge_queue_control::ARM_ACTION;

/// Mark a queue-mutating `gh` command as Shipyard's own, for this one call.
///
/// `gh` may resolve to the `ghapp` wrapper, whose queue-removal and queue-arm
/// guards refuse ad-hoc arm/enqueue/dequeue requests. Shipyard's calls are
/// already bound to a validated head and admitted by `queue_admission`, so
/// they carry the marker and a one-shot nonce
/// ([`crate::queue_arm_gate::mark_internal_queue_mutation`]) instead of being
/// re-judged by a second classifier.
fn mark_internal_queue_mutation(command: &mut Command) -> Result<&mut Command, String> {
    crate::queue_arm_gate::mark_internal_queue_mutation(command)?;
    Ok(command)
}

/// Run the queue-arm guard's review rule ([`crate::queue_arm_gate`]) on a
/// landing command Shipyard built, before it runs. The marker above makes a
/// `ghapp` on `PATH` step aside; this is what judges the head instead.
fn gate_landing(command: &Command) -> Result<(), String> {
    let args = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    crate::queue_arm_gate::check(command, &args, &crate::queue_arm_gate::process_caller())
}

/// Arm GitHub-native auto-merge on the validated head.
///
/// Shipyard never enqueues a pull request itself. On a merge-queue branch,
/// native auto-merge bound to `expectedHeadOid` is what puts the PR in the
/// queue once its required checks pass, so one mechanism does all queue
/// admission and the head binding Shipyard validated is kept. `MERGE` keeps
/// the version-bump marker commit intact (see `crate::auto_arm`).
fn native_arm_command(
    client: &GhClient,
    cwd: &Path,
    pr_id: &str,
    head_sha: &str,
) -> Result<Command, String> {
    let query = r"mutation($prId:ID!,$head:GitObjectID!){enablePullRequestAutoMerge(input:{pullRequestId:$prId,mergeMethod:MERGE,expectedHeadOid:$head}){pullRequest{id}}}";
    let mut command = gh(client, cwd)?;
    mark_internal_queue_mutation(&mut command)?.args([
        "api",
        "graphql",
        "-f",
        &format!("query={query}"),
        "-F",
        &format!("prId={pr_id}"),
        "-F",
        &format!("head={head_sha}"),
    ]);
    Ok(command)
}

fn prepare_classic_merge(
    command: &mut Command,
    state: &ShipState,
    merge_method: MergeMethod,
    delete_branch: bool,
    admin: bool,
) -> Result<(), String> {
    // On a queue-governed base a plain `gh pr merge` enqueues, so the arm
    // guard would otherwise re-read and re-judge Shipyard's own merge.
    mark_internal_queue_mutation(command)?.args(classic_merge_args(
        state,
        merge_method,
        delete_branch,
        admin,
    ));
    Ok(())
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn merge_pr(
    store: &ShipStateStore,
    lock: &ShipStatePrLock,
    cwd: &Path,
    state: &mut ShipState,
    mode: RuntimeMode,
    global_dir: &Path,
    merge_method: MergeMethod,
    delete_branch: bool,
    admin: bool,
    merge_command: Option<&Path>,
    merge_result: Option<MergeResult>,
) -> Result<MergeDisposition, String> {
    if let Some(error) = synthetic_merge_hooks_production_refusal(
        mode,
        merge_command.is_some(),
        merge_result.is_some(),
    ) {
        return Err(error);
    }
    match merge_result {
        Some(MergeResult::Success) => {
            return Ok(MergeDisposition::Merged {
                cleanup_warning: None,
            });
        }
        Some(MergeResult::Failure) => return Err("simulated merge failure".to_owned()),
        None => {}
    }

    let custom_command = merge_command.is_some();
    let mut client = if custom_command {
        None
    } else {
        Some(gh_client(cwd)?)
    };
    let isolated_branch_cleanup = false;
    let mut command = if let Some(merge_command) = merge_command {
        Command::new(merge_command)
    } else {
        gh(
            client
                .as_ref()
                .expect("built-in merge should have gh client"),
            cwd,
        )?
    };
    if let Some(client) = client.as_ref() {
        verify_live_merge_target(client, cwd, state, "before governance selection")?;
    }
    let queue_required = if custom_command {
        false
    } else {
        repository_requires_merge_queue(
            client
                .as_ref()
                .expect("built-in merge should have gh client"),
            cwd,
            &state.repo,
            &state.base_branch,
        )?
    };
    if queue_required {
        if let Some(client) = client.as_mut()
            && delete_branch
        {
            let _ = require_branch_cleanup_git(client, cwd, global_dir)?;
        }
        if admin {
            return Err(
                "`--admin` cannot be used on a merge-queue-governed branch because it bypasses the queue"
                    .to_owned(),
            );
        }
        let admission_started_at = chrono::Utc::now();
        match queue_admission(
            client
                .as_ref()
                .expect("built-in merge should have gh client"),
            cwd,
            state,
        )? {
            QueueAdmission::AlreadyMerged => {
                let cleanup_warning = if delete_branch {
                    delete_pr_head_branch(
                        client
                            .as_ref()
                            .expect("built-in merge should have gh client"),
                        cwd,
                        global_dir,
                        state,
                    )
                    .err()
                } else {
                    None
                };
                return Ok(MergeDisposition::Merged { cleanup_warning });
            }
            QueueAdmission::AlreadyQueued => {
                record_observed_queue_adoption(state, admission_started_at);
                return Ok(MergeDisposition::Enqueued);
            }
            QueueAdmission::AutoMergePending => {
                record_pending_auto_merge(state, admission_started_at);
                return Ok(MergeDisposition::Enqueued);
            }
            QueueAdmission::Arm { pr_id } => {
                require_head_approval(
                    client
                        .as_ref()
                        .expect("built-in merge should have gh client"),
                    cwd,
                    state,
                )?;
                ensure_unstacked(
                    client
                        .as_ref()
                        .expect("built-in merge should have gh client"),
                    cwd,
                    state,
                    global_dir,
                )?;
                let guard = MergeQueueMutationGuard::acquire_in_mode(
                    store, cwd, mode, global_dir, state, ARM_ACTION,
                )?;
                state.merge_queue_attempt_started_at = Some(admission_started_at);
                state.merge_queue_observed_at = None;
                state.merge_queue_enqueue_succeeded_at = None;
                state.merge_queue_enqueue_started_at = Some(admission_started_at);
                state.touch();
                if let Err(error) = store.save_scoped_locked(state, lock) {
                    guard.finish("rejected").map_err(|audit_error| {
                        format!(
                            "failed to persist uncertain queue admission: {error}; additionally failed to close pre-network mutation audit: {audit_error}"
                        )
                    })?;
                    return Err(format!(
                        "failed to persist uncertain queue admission: {error}"
                    ));
                }
                let arm_result = arm_native_queue(
                    client
                        .as_ref()
                        .expect("built-in merge should have gh client"),
                    cwd,
                    state,
                    &pr_id,
                    guard,
                );
                let success_guard = match arm_result {
                    Ok(guard) => {
                        state.merge_queue_enqueue_started_at = None;
                        state.merge_queue_enqueue_succeeded_at = Some(chrono::Utc::now());
                        guard
                    }
                    Err(QueueArmError::Rejected { error, guard }) => {
                        state.merge_queue_enqueue_started_at = None;
                        state.merge_queue_enqueue_succeeded_at = None;
                        state.touch();
                        store
                            .save_scoped_locked(state, lock)
                            .map_err(|persist_error| {
                                format!(
                                    "failed to persist rejected queue admission: {persist_error}"
                                )
                            })?;
                        (*guard).finish("rejected")?;
                        if terminal_github_error(&error)
                            || crate::queue_arm_gate::is_refusal(&error)
                        {
                            return Err(error);
                        }
                        return Ok(MergeDisposition::Enqueued);
                    }
                    Err(QueueArmError::Uncertain(error)) => {
                        return Err(format!(
                            "{error}; enqueue outcome is uncertain, so Shipyard retained its durable pre-mutation marker"
                        ));
                    }
                };
                state.touch();
                store.save_scoped_locked(state, lock).map_err(|error| {
                    format!("failed to persist successful queue admission: {error}")
                })?;
                success_guard.finish("success")?;
                return Ok(MergeDisposition::Enqueued);
            }
        }
    }
    if custom_command {
        command.arg(merge_method.gh_flag());
        if delete_branch {
            command.arg("--delete-branch");
        }
        if admin {
            command.arg("--admin");
        }
    } else {
        require_proven_constrained_classic_merge_identity(admin, state.pr)?;
        // A direct merge lands the head as surely as an arm does, and on a
        // queue-less repository it is the landing path.
        require_head_approval(
            client
                .as_ref()
                .expect("built-in merge should have gh client"),
            cwd,
            state,
        )?;
        verify_live_merge_target(
            client
                .as_ref()
                .expect("built-in merge should have gh client"),
            cwd,
            state,
            "at classic merge mutation boundary",
        )?;
        ensure_unstacked_for_classic_merge(
            client
                .as_ref()
                .expect("built-in merge should have gh client"),
            cwd,
            state,
            global_dir,
        )?;
        prepare_classic_merge(
            &mut command,
            state,
            merge_method,
            delete_branch && !isolated_branch_cleanup,
            admin,
        )?;
        gate_landing(&command)?;
    }
    let output = command
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("failed to run merge command: {error}"))?;
    if output.status.success() {
        if let Some(client) = client.as_ref() {
            let disposition = classify_builtin_merge_success(client, cwd, state)?;
            return Ok(cleanup_confirmed_merge(
                disposition,
                isolated_branch_cleanup,
                || delete_pr_head_branch(client, cwd, global_dir, state),
            ));
        }
        return Ok(MergeDisposition::Merged {
            cleanup_warning: None,
        });
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let message = if stderr.is_empty() { stdout } else { stderr };

    // GraphQL exhausted but REST still has budget? Or GraphQL rejected an App
    // installation token before the REST merge atom? `gh pr merge` uses
    // GraphQL for the merge state probe; the actual merge atom is REST
    // (PUT /repos/:r/pulls/:n/merge), so fall back to a direct REST call
    // rather than failing the ship. Matches src/pr.rs's pattern for
    // gh pr list / create / view.
    if !custom_command
        && !queue_required
        && (crate::pr::is_graphql_rate_limited(&message)
            || is_graphql_merge_integration_blocked(&message))
    {
        let client = client
            .as_ref()
            .expect("built-in merge should have gh client");
        if crate::pr::is_graphql_rate_limited(&message) {
            crate::pr::report_rate_limit_fallback_with_client(client, "gh pr merge", cwd);
        } else {
            let _ = crate::writer_domain_lease::write_stderr(format_args!(
                "shipyard: GraphQL PR merge is unavailable for this GitHub identity. Falling back to REST."
            ));
        }
        // Do not repeat stack discovery here: this path exists specifically
        // because GraphQL became unavailable after the earlier mutation-boundary
        // check. The REST merge still carries the exact validated head SHA, and
        // another GraphQL dependency would make the fallback unreachable.
        merge_pr_rest(
            client,
            state.pr,
            cwd,
            &state.head_sha,
            &state.base_branch,
            merge_method,
        )?;
        let disposition = classify_builtin_merge_success(client, cwd, state)?;
        return Ok(cleanup_confirmed_merge(disposition, delete_branch, || {
            delete_pr_head_branch(client, cwd, global_dir, state)
        }));
    }
    Err(message)
}

const AUTOMATIC_MERGE_REFUSAL_PREFIX: &str = "automatic_merge_refused:";

fn synthetic_merge_hooks_production_refusal(
    mode: RuntimeMode,
    has_merge_command: bool,
    has_merge_result: bool,
) -> Option<String> {
    ((has_merge_command || has_merge_result) && mode != RuntimeMode::Isolated).then(|| {
        format!(
            "{AUTOMATIC_MERGE_REFUSAL_PREFIX} synthetic --merge-command and --merge-result hooks are restricted to isolated test mode; production must use native merge-queue governance"
        )
    })
}

fn is_automatic_merge_refusal(error: &str) -> bool {
    error.starts_with(AUTOMATIC_MERGE_REFUSAL_PREFIX)
}

fn require_proven_constrained_classic_merge_identity(admin: bool, pr: u64) -> Result<(), String> {
    if admin {
        return Err(format!(
            "{AUTOMATIC_MERGE_REFUSAL_PREFIX} `--admin` cannot be used for classic direct merge of PR #{pr} because it bypasses server-enforced merge policy"
        ));
    }
    Err(format!(
        "{AUTOMATIC_MERGE_REFUSAL_PREFIX} automatic classic direct merge of PR #{pr} is disabled because Shipyard cannot prove that the authenticated mutation identity is excluded from every admin, custom-role, ruleset, and GitHub App bypass path; use the native merge queue or perform a manual maintainer exact-head merge"
    ))
}

fn ensure_unstacked(
    client: &GhClient,
    cwd: &Path,
    state: &ShipState,
    global_dir: &Path,
) -> Result<(), String> {
    inspect_unstacked(client, cwd, state, global_dir)
        .map_err(crate::stacked_pr::StackInspectionError::into_message)
}

fn inspect_unstacked(
    client: &GhClient,
    cwd: &Path,
    state: &ShipState,
    global_dir: &Path,
) -> Result<(), crate::stacked_pr::StackInspectionError> {
    let inspection = crate::stacked_pr::fetch_inspection(
        client,
        cwd,
        &state.repo,
        &state.base_branch,
        state.pr,
        global_dir,
    )?;
    crate::stacked_pr::ensure_unstacked(&state.repo, state.pr, &state.head_sha, &inspection)
        .map_err(crate::stacked_pr::StackInspectionError::validation)
}

fn ensure_unstacked_for_classic_merge(
    client: &GhClient,
    cwd: &Path,
    state: &ShipState,
    global_dir: &Path,
) -> Result<(), String> {
    allow_classic_rest_fallback(inspect_unstacked(client, cwd, state, global_dir))
}

fn allow_classic_rest_fallback(
    result: Result<(), crate::stacked_pr::StackInspectionError>,
) -> Result<(), String> {
    match result {
        Err(error) if error.is_graphql_rate_limited() => {
            // The classic REST merge endpoint cannot merge a formal stack; the
            // asynchronous endpoint is required for that. Preserve Shipyard's
            // independent REST quota fallback when this last read exhausts
            // GraphQL, while retaining the exact validated-head REST guard.
            let _ = crate::writer_domain_lease::write_stderr(format_args!(
                "shipyard: stack inspection exhausted GraphQL at the classic merge boundary; using read-only REST identity fallback before the automatic direct-merge refusal"
            ));
            Ok(())
        }
        Ok(()) => Ok(()),
        Err(error) => Err(error.into_message()),
    }
}

fn verify_live_merge_target(
    client: &GhClient,
    cwd: &Path,
    state: &ShipState,
    phase: &str,
) -> Result<PrHeadInfo, String> {
    let info = pr_head_info_rest(client, &state.repo, state.pr, cwd)?;
    validate_live_merge_target_info(&info, state, phase)?;
    Ok(info)
}

fn validate_live_merge_target_info(
    info: &PrHeadInfo,
    state: &ShipState,
    phase: &str,
) -> Result<(), String> {
    if !shas_match(&info.sha, &state.head_sha) {
        return Err(format!(
            "{phase}: live PR head {} superseded validated SHA {}",
            info.sha, state.head_sha
        ));
    }
    if info.base_ref != state.base_branch {
        return Err(format!(
            "{phase}: PR #{} was retargeted from validated base {} to {}; refusing merge",
            state.pr, state.base_branch, info.base_ref
        ));
    }
    Ok(())
}

fn classify_builtin_merge_success(
    client: &GhClient,
    cwd: &Path,
    state: &mut ShipState,
) -> Result<MergeDisposition, String> {
    let info = verify_live_merge_target(client, cwd, state, "after merge mutation")?;
    if info.merged {
        return Ok(MergeDisposition::Merged {
            cleanup_warning: None,
        });
    }
    if !repository_requires_merge_queue(client, cwd, &state.repo, &state.base_branch)? {
        return Err(format!(
            "GitHub reported merge success for PR #{} but the PR is not merged and its target branch has no merge queue",
            state.pr
        ));
    }
    let admitted_at = chrono::Utc::now();
    state.merge_queue_attempt_started_at = Some(admitted_at);
    state.merge_queue_observed_at = None;
    state.merge_queue_enqueue_succeeded_at = Some(admitted_at);
    state.merge_queue_enqueue_started_at = None;
    state.touch();
    Ok(MergeDisposition::Enqueued)
}

fn join_warnings(first: Option<String>, second: Option<String>) -> String {
    match (first, second) {
        (Some(first), Some(second)) => format!("{first}; {second}"),
        (Some(first), None) | (None, Some(first)) => first,
        (None, None) => String::new(),
    }
}

fn join_warning_options(first: Option<String>, second: Option<String>) -> Option<String> {
    match (first, second) {
        (None, None) => None,
        (first, second) => Some(join_warnings(first, second)),
    }
}

/// Emit a gate-bound merge receipt only after a direct merge has been
/// confirmed by GitHub. Metrics are observational: a store failure is surfaced
/// as a warning after the merge, never used to authorize or undo the merge.
fn emit_confirmed_merge_receipt(
    store: &ShipStateStore,
    cwd: &Path,
    state: &ShipState,
) -> Result<(), String> {
    let client = gh_client(cwd)?;
    let info = verify_live_merge_target(&client, cwd, state, "recording merge receipt")?;
    let receipt = confirmed_merge_receipt(state, &info)?;
    let state_dir = store
        .path()
        .parent()
        .ok_or_else(|| "merge receipt refused: state directory is unavailable".to_owned())?;
    MetricsStore::open(state_dir)
        .map_err(|error| format!("merge receipt store unavailable: {error}"))?
        .import_merge_receipts(&[receipt])
        .map_err(|error| format!("merge receipt import failed: {error}"))?;
    Ok(())
}

/// Build the receipt only from the authoritative post-merge REST observation
/// and the immutable gate evidence captured in ship-state. Keeping this
/// validation separate makes every emission path exercise the same guards.
fn confirmed_merge_receipt(state: &ShipState, info: &PrHeadInfo) -> Result<MergeReceipt, String> {
    if !info.merged {
        return Err("merge receipt refused: GitHub did not confirm the PR is merged".to_owned());
    }
    let merge_commit_sha = info
        .merge_commit_sha
        .as_deref()
        .filter(|sha| is_nonzero_sha(sha))
        .ok_or_else(|| "merge receipt refused: merge commit SHA is unavailable".to_owned())?;
    let merged_at = info
        .merged_at
        .ok_or_else(|| "merge receipt refused: merged timestamp is unavailable".to_owned())?;
    let required_checks = required_checks(state)?;
    let gate_sha = gate_receipt_sha256(state, &required_checks)?;
    let pr = i64::try_from(state.pr)
        .map_err(|_| "merge receipt refused: PR number exceeds signed storage range".to_owned())?;
    let receipt_id = sha256_hex(format!(
        "{}|{}|{}|{}|{}",
        state.repo,
        state.pr,
        state.head_sha,
        merge_commit_sha,
        merged_at.to_rfc3339()
    ));
    Ok(MergeReceipt {
        schema: MERGE_RECEIPT_SCHEMA.to_owned(),
        receipt_id,
        repo: state.repo.clone(),
        project: state
            .repo
            .rsplit('/')
            .next()
            .unwrap_or(&state.repo)
            .to_owned(),
        base_branch: state.base_branch.clone(),
        pr,
        head_sha: state.head_sha.clone(),
        validated_head_sha: state.head_sha.clone(),
        merge_commit_sha: merge_commit_sha.to_owned(),
        merged_at,
        safe_merge: true,
        source: "shipyard".to_owned(),
        required_checks,
        gate_receipt_sha256: gate_sha.clone(),
        evidence: format!("sha256:{gate_sha};merge:{merge_commit_sha}"),
    })
}

fn required_checks(state: &ShipState) -> Result<Vec<String>, String> {
    if ship_terminal_verdict(state) != Some(true) {
        return Err("merge receipt refused: required evidence is not terminal green".to_owned());
    }
    // Keep the receipt's required-check list identical to the verdict's
    // gating set: every evidence target gates unless it was explicitly
    // marked advisory. Evidence can be reused or supplied without a fresh
    // dispatched run, so deriving this from dispatched_runs understates what
    // actually decided the merge.
    let advisory_targets = state
        .dispatched_runs
        .iter()
        .filter(|run| !run.required)
        .map(|run| run.target.as_str())
        .collect::<BTreeSet<_>>();
    let mut checks = state
        .evidence_snapshot
        .keys()
        .filter(|target| !advisory_targets.contains(target.as_str()))
        .cloned()
        .collect::<BTreeSet<_>>();
    if checks.is_empty() {
        return Err("merge receipt refused: no required checks were recorded".to_owned());
    }
    if checks.iter().any(|target| {
        state
            .evidence_snapshot
            .get(target)
            .is_none_or(|status| status != "pass")
    }) {
        return Err("merge receipt refused: a required check lacks pass evidence".to_owned());
    }
    Ok(std::mem::take(&mut checks).into_iter().collect())
}

fn gate_receipt_sha256(state: &ShipState, required_checks: &[String]) -> Result<String, String> {
    let payload = serde_json::json!({
        "repo": state.repo,
        "pr": state.pr,
        "base_branch": state.base_branch,
        "head_sha": state.head_sha,
        "policy_signature": state.policy_signature,
        "attempt": state.attempt,
        "required_checks": required_checks,
        "evidence": state.evidence_snapshot,
        "runs": state.dispatched_runs,
    });
    let bytes = serde_json::to_vec(&payload)
        .map_err(|error| format!("merge gate receipt serialization failed: {error}"))?;
    Ok(sha256_hex(bytes))
}

fn sha256_hex(value: impl AsRef<[u8]>) -> String {
    let mut digest = Sha256::new();
    digest.update(value);
    format!("{:x}", digest.finalize())
}

fn is_nonzero_sha(value: &str) -> bool {
    crate::object_id::is_full_object_id(value) && !value.chars().all(|character| character == '0')
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum QueueAdmission {
    Arm { pr_id: String },
    AlreadyQueued,
    AutoMergePending,
    AlreadyMerged,
}

fn queue_admission(
    client: &GhClient,
    cwd: &Path,
    state: &ShipState,
) -> Result<QueueAdmission, String> {
    let pages = fetch_queue_poll_pages(client, cwd, state)?;
    let body = pages
        .first()
        .ok_or_else(|| "merge-queue admission returned no pages".to_owned())?;
    let observation = parse_pr_observation(body)
        .map_err(|error| format!("merge-queue admission observation was malformed: {error}"))?;
    if !shas_match(&observation.head_sha, &state.head_sha) {
        return Err(format!(
            "live PR head {} superseded validated SHA {}",
            observation.head_sha, state.head_sha
        ));
    }
    if observation.base_branch != state.base_branch {
        return Err(format!(
            "PR #{} was retargeted from validated base {} to {} before queue admission",
            state.pr, state.base_branch, observation.base_branch
        ));
    }
    if observation.merged {
        return Ok(QueueAdmission::AlreadyMerged);
    }
    match crate::merge_queue::parse_queue_pages(&pages, state.pr) {
        crate::merge_queue::QueuePollParse::Valid(snapshot) if snapshot.pr_found => {
            return Ok(QueueAdmission::AlreadyQueued);
        }
        crate::merge_queue::QueuePollParse::Errored(error) => {
            return Err(format!("merge-queue admission poll failed: {error}"));
        }
        crate::merge_queue::QueuePollParse::Valid(_) => {}
    }
    if observation.auto_merge_active {
        if auto_merge_has_exact_head_proof(state) {
            return Ok(QueueAdmission::AutoMergePending);
        }
        return Err(format!(
            "PR #{} has pre-existing auto-merge authority that Shipyard cannot prove was bound to validated SHA {}; refusing to adopt it",
            state.pr, state.head_sha
        ));
    }

    let queue_state = fetch_pr_queue_state(client, cwd, state)?;
    admission_after_removal(&observation, &queue_state, state)?;
    Ok(QueueAdmission::Arm {
        pr_id: observation.id,
    })
}

/// Every removal-history rule queue admission applies before arming.
///
/// The attempt-scoped rules ([`removal_blocks_rearm`],
/// [`queue_absence_allows_arm`]) judge removals that happened during this
/// ship-state's own attempt. They cannot see a removal that predates the
/// ship-state: a ship-state re-created for the same SHA (another host, an
/// archived or lost state) would otherwise re-enqueue a head the queue
/// already ejected. The head-scoped verdict closes that gap: it reads the
/// full queue timeline and refuses the unchanged head after a
/// `failed_checks` / `merge_conflict` removal no matter when this ship-state
/// was created.
fn admission_after_removal(
    observation: &crate::merge_queue::QueuePrObservation,
    queue_state: &crate::pr_queue_state::PrQueueReport,
    state: &ShipState,
) -> Result<(), String> {
    if removal_blocks_rearm(
        observation.removal_event_present,
        observation.removal_reason.as_deref(),
        observation.removal_at.as_deref(),
        state,
    ) {
        let reason = observation.removal_reason.as_deref().unwrap_or("UNKNOWN");
        return Err(format!(
            "merge queue already removed PR #{} with terminal reason {reason}; refusing to re-arm unchanged ship-state",
            state.pr
        ));
    }
    if !queue_absence_allows_arm(
        observation.removal_event_present,
        observation.removal_reason.as_deref(),
        observation.removal_at.as_deref(),
        state,
    ) {
        return Err(format!(
            "merge queue no longer contains PR #{} after Shipyard previously admitted it; refusing to re-arm without an observed recoverable eviction",
            state.pr
        ));
    }
    if let Some(refusal) =
        crate::pr_queue_state::internal_enqueue_verdict(queue_state, &state.head_sha)
            .refusal(state.pr, &state.head_sha)
    {
        return Err(refusal);
    }
    Ok(())
}

/// Read the head-scoped queue timeline ([`crate::pr_queue_state::PR_QUEUE_STATE_QUERY`]).
fn fetch_pr_queue_state(
    client: &GhClient,
    cwd: &Path,
    state: &ShipState,
) -> Result<crate::pr_queue_state::PrQueueReport, String> {
    let (owner, name) = state
        .repo
        .split_once('/')
        .ok_or_else(|| format!("invalid repository slug {:?}", state.repo))?;
    let output = gh(client, cwd)?
        .args([
            "api",
            "graphql",
            "-f",
            &format!("query={}", crate::pr_queue_state::PR_QUEUE_STATE_QUERY),
            "-F",
            &format!("owner={owner}"),
            "-F",
            &format!("name={name}"),
            "-F",
            &format!("number={}", state.pr),
        ])
        .output()
        .map_err(|error| format!("failed to read merge-queue timeline: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "failed to read merge-queue timeline: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let mut body: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("merge-queue timeline returned invalid JSON: {error}"))?;
    crate::pr_queue_state::attach_push_activity(&mut body, &state.repo, |path| {
        let output = gh(client, cwd)?
            .args(["api", path])
            .output()
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    });
    Ok(crate::pr_queue_state::explain_pr_queue_state(&body))
}

fn removal_blocks_rearm(
    event_present: bool,
    reason: Option<&str>,
    removed_at: Option<&str>,
    state: &ShipState,
) -> bool {
    if !event_present {
        return false;
    }
    let (Some(reason), Some(removed_at)) = (reason, removed_at) else {
        return true;
    };
    let Ok(removed) = chrono::DateTime::parse_from_rfc3339(removed_at) else {
        return true;
    };
    let removed = removed.with_timezone(&chrono::Utc);
    let attempt_started = state
        .merge_queue_attempt_started_at
        .unwrap_or(state.created_at);
    if removed < attempt_started {
        return false;
    }
    !removal_authorizes_rearm(event_present, Some(reason), Some(removed_at), state)
}

fn removal_authorizes_rearm(
    event_present: bool,
    reason: Option<&str>,
    removed_at: Option<&str>,
    state: &ShipState,
) -> bool {
    if !event_present {
        return false;
    }
    let (Some(reason), Some(removed_at)) = (reason, removed_at) else {
        return false;
    };
    let Ok(removed) = chrono::DateTime::parse_from_rfc3339(removed_at) else {
        return false;
    };
    let removed = removed.with_timezone(&chrono::Utc);
    let attempt_started = state
        .merge_queue_attempt_started_at
        .unwrap_or(state.created_at);
    reason.eq_ignore_ascii_case("invalid_merge_commit")
        && state
            .merge_queue_observed_at
            .is_some_and(|observed| observed >= attempt_started && removed >= observed)
}

fn queue_absence_allows_arm(
    event_present: bool,
    reason: Option<&str>,
    removed_at: Option<&str>,
    state: &ShipState,
) -> bool {
    if state.merge_queue_enqueue_started_at.is_some() {
        return false;
    }
    !owns_native_merge_authority(state)
        || removal_authorizes_rearm(event_present, reason, removed_at, state)
}

fn owns_native_merge_authority(state: &ShipState) -> bool {
    state.merge_queue_enqueue_started_at.is_some()
        || state.merge_queue_enqueue_succeeded_at.is_some()
        || state.merge_queue_observed_at.is_some()
}

/// A maintainer may merge a PR manually after Shipyard has completed its
/// exact-head validation. That merge has no native queue authority, but it
/// can still be measured safely when durable ship state records a live
/// validation attempt and terminal-green gate evidence. Every caller still
/// requires a post-merge GitHub observation before emitting a receipt.
fn can_emit_confirmed_merge_receipt(state: &ShipState) -> bool {
    owns_native_merge_authority(state)
        || (state.merge_queue_attempt_started_at.is_some()
            && state.abandoned.is_none()
            && ship_terminal_verdict(state) == Some(true)
            && !state.evidence_snapshot.is_empty())
}

fn auto_merge_has_exact_head_proof(state: &ShipState) -> bool {
    state.merge_queue_enqueue_succeeded_at.is_some()
}

fn record_observed_queue_adoption(
    state: &mut ShipState,
    admission_started_at: chrono::DateTime<chrono::Utc>,
) {
    state
        .merge_queue_attempt_started_at
        .get_or_insert(admission_started_at);
    state
        .merge_queue_observed_at
        .get_or_insert(admission_started_at);
    state.merge_queue_enqueue_started_at = None;
    state.touch();
}

fn record_pending_auto_merge(
    state: &mut ShipState,
    admission_started_at: chrono::DateTime<chrono::Utc>,
) {
    state
        .merge_queue_attempt_started_at
        .get_or_insert(admission_started_at);
    state.merge_queue_enqueue_started_at = None;
    // Preserve exact-head enqueue evidence from an earlier one-shot. A
    // pending auto-merge observation can be the eventual-consistency window
    // after that successful mutation.
    state.touch();
}

/// Wait for GitHub's merge queue to land a previously armed PR.
///
/// Only a PR observed in the queue can be considered evicted. Re-enqueue is
/// limited to GitHub's `INVALID_MERGE_COMMIT` reason; failed checks, manual
/// removal, unknown reasons, head drift, and HTTP 403/rate-limit responses are
/// terminal and leave ship-state active for diagnosis.
#[allow(clippy::too_many_lines)]
pub(super) fn supervise_merge_queue(
    store: &ShipStateStore,
    cwd: &Path,
    mode: RuntimeMode,
    global_dir: &Path,
    pr: u64,
    delete_branch: bool,
    expected_validation: Option<&ValidatedShipIdentity>,
) -> AutoMergeOutcome {
    let repository = super::branch_cmd::detect_repo_from_remote(cwd, None);
    let Some(mut state) = repository.as_ref().map_or_else(
        || store.get(pr),
        |repository| store.get_scoped(repository, pr),
    ) else {
        return AutoMergeOutcome::PrNotFound;
    };
    if let Some(outcome) =
        expected_validation.and_then(|expected| validation_identity_mismatch(expected, &state))
    {
        return outcome;
    }
    let Ok(mut client) = gh_client(cwd) else {
        return AutoMergeOutcome::MergeFailed {
            error: "github auth config failed while supervising merge queue".to_owned(),
        };
    };
    let started = Instant::now();
    let mut attempt_started = Instant::now();
    let mut attempt_started_at = state
        .merge_queue_attempt_started_at
        .unwrap_or(state.created_at);
    let mut seen_in_queue = state.merge_queue_observed_at.is_some();
    let mut consecutive_errors = 0_u32;

    while started.elapsed() < QUEUE_WAIT_TIMEOUT {
        if let Some(expected) = expected_validation {
            let current = repository.as_ref().map_or_else(
                || store.get(pr),
                |repository| store.get_scoped(repository, pr),
            );
            let Some(current) = current else {
                return AutoMergeOutcome::PrNotFound;
            };
            if let Some(outcome) = validation_identity_mismatch(expected, &current) {
                return outcome;
            }
        }
        match fetch_queue_poll_pages(&client, cwd, &state) {
            Ok(pages) => {
                let Some(body) = pages.first() else {
                    return AutoMergeOutcome::MergeFailed {
                        error: "merge-queue poll returned no pages".to_owned(),
                    };
                };
                let observation = match parse_pr_observation(body) {
                    Ok(observation) => observation,
                    Err(error) => {
                        return AutoMergeOutcome::MergeFailed {
                            error: format!("merge-queue PR observation was malformed: {error}"),
                        };
                    }
                };
                let parsed = crate::merge_queue::parse_queue_pages(&pages, pr);
                if matches!(&parsed, crate::merge_queue::QueuePollParse::Valid(_)) {
                    consecutive_errors = 0;
                }
                if !shas_match(&observation.head_sha, &state.head_sha) {
                    let queued = matches!(
                        &parsed,
                        crate::merge_queue::QueuePollParse::Valid(snapshot) if snapshot.pr_found
                    );
                    match with_current_queue_state_locked(
                        store,
                        &state,
                        state.merge_queue_attempt_started_at,
                        || {
                            revoke_native_queue(
                                store,
                                &client,
                                cwd,
                                mode,
                                global_dir,
                                &state,
                                &observation,
                                queued,
                            )
                        },
                    ) {
                        Ok(Some(())) => {}
                        Ok(None) => {
                            return AutoMergeOutcome::SupersededSha {
                                validated: state.head_sha,
                                current: observation.head_sha,
                            };
                        }
                        Err(error) => {
                            return AutoMergeOutcome::MergeFailed {
                                error: format!(
                                    "failed to verify ship-state before native merge revocation: {error}"
                                ),
                            };
                        }
                    }
                    return AutoMergeOutcome::SupersededSha {
                        validated: state.head_sha,
                        current: observation.head_sha,
                    };
                }
                if observation.base_branch != state.base_branch {
                    let revocation_state = state_with_live_base(&state, &observation.base_branch);
                    if let Err(error) = with_current_queue_state_locked(
                        store,
                        &state,
                        state.merge_queue_attempt_started_at,
                        || {
                            revoke_drifted_native_merge(
                                store,
                                cwd,
                                mode,
                                global_dir,
                                &revocation_state,
                            )
                        },
                    ) {
                        return AutoMergeOutcome::MergeFailed {
                            error: format!(
                                "PR #{pr} was retargeted from validated base {} to {}, but native merge revocation failed: {error}",
                                state.base_branch, observation.base_branch
                            ),
                        };
                    }
                    return AutoMergeOutcome::MergeFailed {
                        error: format!(
                            "PR #{pr} was retargeted from validated base {} to {}; refusing to accept queue outcome",
                            state.base_branch, observation.base_branch
                        ),
                    };
                }
                if observation.merged {
                    let receipt_warning = can_emit_confirmed_merge_receipt(&state)
                        .then(|| emit_confirmed_merge_receipt(store, cwd, &state).err())
                        .flatten();
                    let cleanup_warning = if delete_branch {
                        require_branch_cleanup_git(&mut client, cwd, global_dir)
                            .err()
                            .or_else(|| {
                                delete_pr_head_branch(&client, cwd, global_dir, &state).err()
                            })
                    } else {
                        None
                    };
                    let cleanup_warning = join_warning_options(cleanup_warning, receipt_warning);
                    if let Err(error) = archive_queue_state_if_current(
                        store,
                        &state,
                        state.merge_queue_attempt_started_at,
                    ) {
                        return AutoMergeOutcome::MergeFailed {
                            error: format!("PR merged but ship-state archive failed: {error}"),
                        };
                    }
                    return AutoMergeOutcome::Merged { cleanup_warning };
                }

                let class = classify_poll(
                    &parsed,
                    &PollContext {
                        attempt_elapsed: attempt_started.elapsed(),
                        settle_window: DEFAULT_SETTLE_WINDOW,
                        seen_in_queue,
                        consecutive_errors,
                        error_budget: DEFAULT_ERROR_BUDGET,
                    },
                );
                match class {
                    QueuePollClass::Enqueued { .. } => {
                        consecutive_errors = 0;
                        if let crate::merge_queue::QueuePollParse::Valid(snapshot) = parsed
                            && snapshot.pr_found
                        {
                            seen_in_queue = true;
                            if state.merge_queue_observed_at.is_none() {
                                let expected_attempt = state.merge_queue_attempt_started_at;
                                if let Err(error) = update_queue_state_if_current(
                                    store,
                                    &mut state,
                                    expected_attempt,
                                    |current| {
                                        current.merge_queue_observed_at = Some(chrono::Utc::now());
                                    },
                                ) {
                                    return AutoMergeOutcome::MergeFailed {
                                        error: format!(
                                            "failed to persist merge-queue observation: {error}"
                                        ),
                                    };
                                }
                            }
                        }
                    }
                    QueuePollClass::Evicted => {
                        consecutive_errors = 0;
                        let reason = observation.removal_reason.as_deref().unwrap_or("UNKNOWN");
                        let removal_is_current = removal_follows_queue_observation(
                            observation.removal_at.as_deref(),
                            attempt_started_at,
                            state.merge_queue_observed_at,
                        );
                        if !reason.eq_ignore_ascii_case("invalid_merge_commit")
                            || !removal_is_current
                        {
                            return AutoMergeOutcome::MergeFailed {
                                error: format!(
                                    "merge queue removed PR #{pr} with terminal or stale reason {reason}; refusing to re-enqueue"
                                ),
                            };
                        }
                        if let Err(error) = require_head_approval(&client, cwd, &state) {
                            return AutoMergeOutcome::MergeFailed { error };
                        }
                        if let Err(error) = ensure_unstacked(&client, cwd, &state, global_dir) {
                            return AutoMergeOutcome::MergeFailed { error };
                        }
                        let guard = match MergeQueueMutationGuard::acquire_in_mode(
                            store, cwd, mode, global_dir, &state, ARM_ACTION,
                        ) {
                            Ok(guard) => guard,
                            Err(error) => {
                                return AutoMergeOutcome::MergeFailed { error };
                            }
                        };
                        let expected_attempt = match mark_queue_enqueue_started(store, &mut state) {
                            Ok(expected) => expected,
                            Err(error) => {
                                if let Err(audit_error) = guard.finish("rejected") {
                                    return AutoMergeOutcome::MergeFailed {
                                        error: format!(
                                            "{error}; additionally failed to close pre-network mutation audit: {audit_error}"
                                        ),
                                    };
                                }
                                return AutoMergeOutcome::MergeFailed { error };
                            }
                        };
                        let success_guard = match arm_native_queue(
                            &client,
                            cwd,
                            &state,
                            &observation.id,
                            guard,
                        ) {
                            Ok(guard) => guard,
                            Err(QueueArmError::Rejected { error, guard }) => {
                                if let Err(persist_error) =
                                    finish_queue_enqueue(store, &mut state, expected_attempt, false)
                                {
                                    return AutoMergeOutcome::MergeFailed {
                                        error: format!(
                                            "{error}; additionally failed to persist definite rejection: {persist_error}"
                                        ),
                                    };
                                }
                                if let Err(audit_error) = (*guard).finish("rejected") {
                                    return AutoMergeOutcome::MergeFailed {
                                        error: format!(
                                            "{error}; additionally failed to close rejected mutation audit: {audit_error}"
                                        ),
                                    };
                                }
                                return AutoMergeOutcome::MergeFailed { error };
                            }
                            Err(QueueArmError::Uncertain(error)) => {
                                return AutoMergeOutcome::MergeFailed {
                                    error: format!(
                                        "{error}; enqueue outcome is uncertain, so Shipyard retained its durable pre-mutation marker"
                                    ),
                                };
                            }
                        };
                        seen_in_queue = false;
                        attempt_started = Instant::now();
                        if let Err(error) =
                            finish_queue_enqueue(store, &mut state, expected_attempt, true)
                        {
                            return AutoMergeOutcome::MergeFailed {
                                error: format!(
                                    "failed to persist merge-queue re-enqueue attempt: {error}"
                                ),
                            };
                        }
                        if let Err(error) = success_guard.finish("success") {
                            return AutoMergeOutcome::MergeFailed { error };
                        }
                        attempt_started_at = state
                            .merge_queue_attempt_started_at
                            .expect("successful enqueue persists attempt time");
                    }
                    QueuePollClass::PrNotFound => {
                        if observation.auto_merge_active {
                            if auto_merge_has_exact_head_proof(&state) {
                                thread::sleep(QUEUE_POLL_INTERVAL);
                                continue;
                            }
                            return AutoMergeOutcome::MergeFailed {
                                error: format!(
                                    "PR #{pr} has unowned auto-merge authority without durable exact-head enqueue proof; refusing to supervise it"
                                ),
                            };
                        }
                        if state.merge_queue_enqueue_succeeded_at.is_some() {
                            return AutoMergeOutcome::MergeFailed {
                                error: format!(
                                    "PR #{pr} disappeared after exact-head enqueue succeeded but before Shipyard observed queue membership; refusing to override a possible manual removal"
                                ),
                            };
                        }
                        if state.merge_queue_enqueue_started_at.is_some() {
                            return AutoMergeOutcome::MergeFailed {
                                error: format!(
                                    "PR #{pr} has an uncertain prior exact-head enqueue mutation; refusing to re-arm without queue observation"
                                ),
                            };
                        }
                        if let Err(error) = require_head_approval(&client, cwd, &state) {
                            return AutoMergeOutcome::MergeFailed { error };
                        }
                        if let Err(error) = ensure_unstacked(&client, cwd, &state, global_dir) {
                            return AutoMergeOutcome::MergeFailed { error };
                        }
                        let guard = match MergeQueueMutationGuard::acquire_in_mode(
                            store, cwd, mode, global_dir, &state, ARM_ACTION,
                        ) {
                            Ok(guard) => guard,
                            Err(error) => {
                                return AutoMergeOutcome::MergeFailed { error };
                            }
                        };
                        let expected_attempt = match mark_queue_enqueue_started(store, &mut state) {
                            Ok(expected) => expected,
                            Err(error) => {
                                if let Err(audit_error) = guard.finish("rejected") {
                                    return AutoMergeOutcome::MergeFailed {
                                        error: format!(
                                            "{error}; additionally failed to close pre-network mutation audit: {audit_error}"
                                        ),
                                    };
                                }
                                return AutoMergeOutcome::MergeFailed { error };
                            }
                        };
                        match arm_native_queue(&client, cwd, &state, &observation.id, guard) {
                            Ok(success_guard) => {
                                attempt_started = Instant::now();
                                if let Err(error) =
                                    finish_queue_enqueue(store, &mut state, expected_attempt, true)
                                {
                                    return AutoMergeOutcome::MergeFailed {
                                        error: format!(
                                            "failed to persist pending queue admission: {error}"
                                        ),
                                    };
                                }
                                if let Err(error) = success_guard.finish("success") {
                                    return AutoMergeOutcome::MergeFailed { error };
                                }
                                attempt_started_at = state
                                    .merge_queue_attempt_started_at
                                    .expect("successful enqueue persists attempt time");
                                thread::sleep(QUEUE_POLL_INTERVAL);
                                continue;
                            }
                            Err(QueueArmError::Rejected { error, guard }) => {
                                if let Err(persist_error) =
                                    finish_queue_enqueue(store, &mut state, expected_attempt, false)
                                {
                                    return AutoMergeOutcome::MergeFailed {
                                        error: format!(
                                            "{error}; additionally failed to clear uncertain admission: {persist_error}"
                                        ),
                                    };
                                }
                                if let Err(audit_error) = (*guard).finish("rejected") {
                                    return AutoMergeOutcome::MergeFailed {
                                        error: format!(
                                            "{error}; additionally failed to close rejected mutation audit: {audit_error}"
                                        ),
                                    };
                                }
                                if enqueue_requirements_pending(&error) {
                                    thread::sleep(QUEUE_POLL_INTERVAL);
                                    continue;
                                }
                                return AutoMergeOutcome::MergeFailed { error };
                            }
                            Err(QueueArmError::Uncertain(error)) => {
                                return AutoMergeOutcome::MergeFailed {
                                    error: format!(
                                        "{error}; enqueue outcome is uncertain, so Shipyard retained its durable pre-mutation marker"
                                    ),
                                };
                            }
                        }
                    }
                    QueuePollClass::PollError { reason } => {
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        if terminal_github_error(&reason) {
                            return AutoMergeOutcome::MergeFailed { error: reason };
                        }
                        if consecutive_errors >= DEFAULT_ERROR_BUDGET {
                            return AutoMergeOutcome::MergeFailed {
                                error: format!(
                                    "merge-queue polling exhausted its malformed-response budget: {reason}"
                                ),
                            };
                        }
                    }
                    QueuePollClass::TimedOut => {
                        return AutoMergeOutcome::MergeFailed {
                            error: "merge-queue polling exhausted its error budget".to_owned(),
                        };
                    }
                }
            }
            Err(error) => {
                if terminal_github_error(&error) {
                    return AutoMergeOutcome::MergeFailed { error };
                }
                consecutive_errors = consecutive_errors.saturating_add(1);
                if consecutive_errors >= DEFAULT_ERROR_BUDGET {
                    return AutoMergeOutcome::MergeFailed {
                        error: format!("merge-queue polling exhausted its error budget: {error}"),
                    };
                }
            }
        }
        thread::sleep(QUEUE_POLL_INTERVAL);
    }
    AutoMergeOutcome::MergeFailed {
        error: format!(
            "timed out after {}s waiting for GitHub's merge queue",
            QUEUE_WAIT_TIMEOUT.as_secs()
        ),
    }
}

fn update_queue_state_if_current(
    store: &ShipStateStore,
    local: &mut ShipState,
    expected_attempt: Option<chrono::DateTime<chrono::Utc>>,
    update: impl FnOnce(&mut ShipState),
) -> Result<(), String> {
    let lock = store
        .lock_pr_scoped(&local.repo, local.pr)
        .map_err(|error| format!("failed to lock ship-state: {error}"))?;
    let Some(mut current) = store.get_locked_scoped(&local.repo, local.pr, &lock) else {
        return Err("active ship-state disappeared".to_owned());
    };
    if !same_validation_identity(&current, local)
        || current.merge_queue_attempt_started_at != expected_attempt
    {
        return Err(format!(
            "ship-state changed concurrently (expected head {} and attempt {:?}, found head {} and attempt {:?}); refusing stale overwrite",
            local.head_sha,
            expected_attempt,
            current.head_sha,
            current.merge_queue_attempt_started_at
        ));
    }
    update(&mut current);
    current.touch();
    store
        .save_scoped_locked(&current, &lock)
        .map_err(|error| format!("failed to save ship-state: {error}"))?;
    *local = current;
    Ok(())
}

fn mark_queue_enqueue_started(
    store: &ShipStateStore,
    state: &mut ShipState,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, String> {
    let expected_attempt = state.merge_queue_attempt_started_at;
    let started_at = chrono::Utc::now();
    update_queue_state_if_current(store, state, expected_attempt, |current| {
        current.merge_queue_enqueue_started_at = Some(started_at);
    })?;
    Ok(expected_attempt)
}

fn finish_queue_enqueue(
    store: &ShipStateStore,
    state: &mut ShipState,
    expected_attempt: Option<chrono::DateTime<chrono::Utc>>,
    succeeded: bool,
) -> Result<(), String> {
    let finished_at = chrono::Utc::now();
    update_queue_state_if_current(store, state, expected_attempt, |current| {
        current.merge_queue_enqueue_started_at = None;
        if succeeded {
            current.merge_queue_attempt_started_at = Some(finished_at);
            current.merge_queue_observed_at = None;
            current.merge_queue_enqueue_succeeded_at = Some(finished_at);
        }
    })
}

fn archive_queue_state_if_current(
    store: &ShipStateStore,
    local: &ShipState,
    expected_attempt: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<(), String> {
    let lock = store
        .lock_pr_scoped(&local.repo, local.pr)
        .map_err(|error| format!("failed to lock ship-state: {error}"))?;
    let Some(current) = store.get_locked_scoped(&local.repo, local.pr, &lock) else {
        return Err("active ship-state disappeared".to_owned());
    };
    if !same_validation_identity(&current, local)
        || current.merge_queue_attempt_started_at != expected_attempt
    {
        return Err(format!(
            "ship-state changed concurrently (expected head {} and attempt {:?}, found head {} and attempt {:?}); refusing stale archive",
            local.head_sha,
            expected_attempt,
            current.head_sha,
            current.merge_queue_attempt_started_at
        ));
    }
    store
        .archive_scoped_locked(&local.repo, local.pr, &lock)
        .map_err(|error| format!("failed to archive ship-state: {error}"))?;
    Ok(())
}

fn with_current_queue_state_locked<T>(
    store: &ShipStateStore,
    local: &ShipState,
    expected_attempt: Option<chrono::DateTime<chrono::Utc>>,
    action: impl FnOnce() -> Result<T, String>,
) -> Result<Option<T>, String> {
    let lock = store
        .lock_pr_scoped(&local.repo, local.pr)
        .map_err(|error| format!("failed to lock ship-state: {error}"))?;
    let Some(current) = store.get_locked_scoped(&local.repo, local.pr, &lock) else {
        return Ok(None);
    };
    if !same_validation_identity(&current, local)
        || current.merge_queue_attempt_started_at != expected_attempt
    {
        return Ok(None);
    }
    action().map(Some)
}

/// Every field GitHub's GraphQL `AutoMergeRequest` type exposes. The type is a
/// plain OBJECT implementing no interfaces — notably not `Node` — so it has no
/// `id`, and selecting one makes GitHub reject the *whole* enclosing query with
/// `Field 'id' doesn't exist on type 'AutoMergeRequest'`.
///
/// Refresh with:
/// `gh api graphql -f query='{__type(name:"AutoMergeRequest"){fields{name}}}'`
///
/// Exists to be asserted against, not read at run time — the tests below check
/// the poll query's selection against it.
#[cfg_attr(not(test), allow(dead_code))]
const AUTO_MERGE_REQUEST_FIELDS: [&str; 7] = [
    "authorEmail",
    "commitBody",
    "commitHeadline",
    "enabledAt",
    "enabledBy",
    "mergeMethod",
    "pullRequest",
];

/// Presence probe for `pullRequest.autoMergeRequest`. The poll only needs to
/// know whether the node is null, but GraphQL forbids an empty selection set on
/// an object, so exactly one real field must be named. Keep this a member of
/// [`AUTO_MERGE_REQUEST_FIELDS`]; `queue_poll_query_selects_only_real_auto_merge_fields`
/// enforces that.
const AUTO_MERGE_REQUEST_PROBE: &str = "enabledAt";

/// The merge-queue poll query.
///
/// Built rather than inlined so the `autoMergeRequest` selection is a single
/// named constant a test can validate against the schema field list. An invalid
/// selection here is not cosmetic: [`queue_admission`] issues this query before
/// any mutation, so it takes down merge-queue admission for every
/// queue-governed repository.
fn queue_poll_query() -> String {
    format!(
        "query($owner:String!,$name:String!,$branch:String!,$pr:Int!,$after:String){{repository(owner:$owner,name:$name){{pullRequest(number:$pr){{id headRefOid baseRefName merged autoMergeRequest{{{AUTO_MERGE_REQUEST_PROBE}}} timelineItems(last:1,itemTypes:[REMOVED_FROM_MERGE_QUEUE_EVENT]){{nodes{{... on RemovedFromMergeQueueEvent{{reason createdAt}}}}}}}} mergeQueue(branch:$branch){{entries(first:100,after:$after){{nodes{{position pullRequest{{number}}}} pageInfo{{hasNextPage endCursor}}}}}}}}}}"
    )
}

fn fetch_queue_poll_pages(
    client: &GhClient,
    cwd: &Path,
    state: &ShipState,
) -> Result<Vec<Value>, String> {
    let (owner, name) = state
        .repo
        .split_once('/')
        .ok_or_else(|| format!("invalid repository slug {:?}", state.repo))?;
    let query = queue_poll_query();
    let mut pages = Vec::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors = BTreeSet::new();
    loop {
        let mut command = gh(client, cwd)?;
        command.args([
            "api",
            "graphql",
            "-f",
            &format!("query={query}"),
            "-F",
            &format!("owner={owner}"),
            "-F",
            &format!("name={name}"),
            "-F",
            &format!("branch={}", state.base_branch),
            "-F",
            &format!("pr={}", state.pr),
        ]);
        if let Some(after) = cursor.as_deref() {
            command.args(["-F", &format!("after={after}")]);
        }
        let output = command
            .output()
            .map_err(|error| format!("failed to poll merge queue: {error}"))?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
        }
        let page: Value = serde_json::from_slice(&output.stdout)
            .map_err(|error| format!("merge-queue poll returned invalid JSON: {error}"))?;
        let parsed = parse_queue_snapshot(&page, state.pr);
        pages.push(page);
        if matches!(parsed, crate::merge_queue::QueuePollParse::Errored(_)) {
            return Ok(pages);
        }
        let info = pages
            .last()
            .and_then(|page| page.pointer("/data/repository/mergeQueue/entries/pageInfo"))
            .ok_or_else(|| "merge-queue page missing pageInfo".to_owned())?;
        let Some(next_cursor) = advance_queue_cursor(info, &mut seen_cursors)? else {
            return Ok(pages);
        };
        cursor = Some(next_cursor);
    }
}

fn advance_queue_cursor(
    page_info: &Value,
    seen: &mut BTreeSet<String>,
) -> Result<Option<String>, String> {
    let has_next = page_info
        .get("hasNextPage")
        .and_then(Value::as_bool)
        .ok_or_else(|| "merge-queue page missing pageInfo.hasNextPage".to_owned())?;
    if !has_next {
        return Ok(None);
    }
    let next = page_info
        .get("endCursor")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "merge-queue page hasNextPage without a usable endCursor".to_owned())?
        .to_owned();
    if !seen.insert(next.clone()) {
        return Err(format!(
            "merge-queue pagination repeated cursor {next}; refusing an unbounded poll"
        ));
    }
    Ok(Some(next))
}

fn removal_follows_queue_observation(
    removed_at: Option<&str>,
    attempt_started_at: chrono::DateTime<chrono::Utc>,
    observed_at: Option<chrono::DateTime<chrono::Utc>>,
) -> bool {
    removed_at
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .is_some_and(|removed| {
            let removed = removed.with_timezone(&chrono::Utc);
            removed >= attempt_started_at && observed_at.is_some_and(|observed| removed >= observed)
        })
}

#[derive(Debug)]
enum QueueArmError {
    Rejected {
        error: String,
        guard: Box<MergeQueueMutationGuard>,
    },
    Uncertain(String),
}

/// Refuse to arm a validated head the repository has not seen approved.
///
/// Validation proves the head builds; it does not prove anyone chose to land
/// it. A repository that sets `[auto_merge] arm_requires_head_approval` arms
/// only a head carrying an approval ([`crate::head_approval`]), and that holds
/// here as on every other arming path. `--arm` at `ship` time arms before
/// this point, so an operator override never reaches this check.
fn require_head_approval(client: &GhClient, cwd: &Path, state: &ShipState) -> Result<(), String> {
    let run_gh = |args: &[String]| -> Result<String, String> {
        let output = gh(client, cwd)?
            .args(args)
            .output()
            .map_err(|error| format!("gh failed to start: {error}"))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    };
    head_approval_verdict(&run_gh, state)
}

/// [`require_head_approval`] over any `gh` transport: the approval gate, then
/// the tier rule ([`crate::deferred_tier`]), which holds whether or not the
/// repository requires approval.
fn head_approval_verdict(
    run_gh: crate::head_approval::RunGh<'_>,
    state: &ShipState,
) -> Result<(), String> {
    approval_verdict(run_gh, state)?;
    let checks = crate::deferred_tier::deferred_tier_checks(
        run_gh,
        &state.repo,
        state.pr,
        &state.base_branch,
        &state.head_sha,
    )
    .map_err(|detail| {
        format!(
            "PR #{}: the test tier of its tiered required checks could not be read ({detail}); \
             refusing to arm blind",
            state.pr
        )
    })?;
    crate::deferred_tier::explain_all(&checks)
        .map_or(Ok(()), |detail| Err(format!("PR #{}: {detail}", state.pr)))
}

fn approval_verdict(
    run_gh: crate::head_approval::RunGh<'_>,
    state: &ShipState,
) -> Result<(), String> {
    let policy = crate::head_approval::read_policy(run_gh, &state.repo, &state.base_branch)
        .map_err(|detail| {
            format!(
                "PR #{}: the head-approval policy could not be read ({detail}); refusing to arm blind",
                state.pr
            )
        })?;
    if !policy.required {
        return Ok(());
    }
    let (owner, name) = state
        .repo
        .split_once('/')
        .ok_or_else(|| format!("invalid repository slug {:?}", state.repo))?;
    let queue: Value = serde_json::from_str(&run_gh(&[
        "api".to_owned(),
        "graphql".to_owned(),
        "-f".to_owned(),
        format!("query={}", crate::pr_queue_state::PR_QUEUE_STATE_QUERY),
        "-F".to_owned(),
        format!("owner={owner}"),
        "-F".to_owned(),
        format!("name={name}"),
        "-F".to_owned(),
        format!("number={}", state.pr),
    ])?)
    .map_err(|error| format!("merge-queue timeline returned invalid JSON: {error}"))?;
    // The same normal-push evidence fetch_pr_queue_state attaches, so the
    // gate and the timeline read agree.
    let mut queue = queue;
    crate::pr_queue_state::attach_push_activity(&mut queue, &state.repo, |path| {
        run_gh(&["api".to_owned(), path.to_owned()])
    });
    let gate = crate::head_approval::evaluate_with_policy(
        run_gh,
        &state.repo,
        state.pr,
        &state.head_sha,
        &policy,
        &queue,
    )
    .map_err(|detail| {
        format!(
            "PR #{}: whether head {} is approved could not be read ({detail}); refusing to arm blind",
            state.pr, state.head_sha
        )
    })?;
    if gate.allows() {
        Ok(())
    } else {
        Err(format!("PR #{}: {}", state.pr, gate.explain()))
    }
}

fn arm_native_queue(
    client: &GhClient,
    cwd: &Path,
    state: &ShipState,
    pr_id: &str,
    guard: MergeQueueMutationGuard,
) -> Result<MergeQueueMutationGuard, QueueArmError> {
    let mut command = match native_arm_command(client, cwd, pr_id, &state.head_sha)
        .and_then(|command| gate_landing(&command).map(|()| command))
    {
        Ok(command) => command,
        Err(error) => {
            return Err(QueueArmError::Rejected {
                error,
                guard: Box::new(guard),
            });
        }
    };
    let output = command.output().map_err(|error| {
        QueueArmError::Uncertain(format!("failed to arm native auto-merge: {error}"))
    })?;
    if output.status.success() {
        return Ok(guard);
    }
    let message = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let error = format!("failed to arm native auto-merge: {message}");
    if definitive_enqueue_rejection(&error) {
        Err(QueueArmError::Rejected {
            error,
            guard: Box::new(guard),
        })
    } else {
        drop(guard);
        Err(QueueArmError::Uncertain(error))
    }
}

fn enqueue_requirements_pending(message: &str) -> bool {
    if terminal_github_error(message) {
        return false;
    }
    let lower = message.to_ascii_lowercase();
    lower.contains("required status check")
        || lower.contains("required check")
        || lower.contains("required approving review")
        || lower.contains("required review")
        || lower.contains("requirements are not met")
}

fn definitive_enqueue_rejection(message: &str) -> bool {
    terminal_github_error(message) || enqueue_requirements_pending(message)
}

#[allow(clippy::too_many_arguments)]
fn revoke_native_queue(
    store: &ShipStateStore,
    client: &GhClient,
    cwd: &Path,
    mode: RuntimeMode,
    global_dir: &Path,
    state: &ShipState,
    observation: &crate::merge_queue::QueuePrObservation,
    queued: bool,
) -> Result<(), String> {
    // A ship-state record owns only the exact head it validated. Once the PR
    // advances, a queue entry or auto-merge request belongs to the newer head
    // and may be carrying fresh required-check work. Revoking it from stale
    // state would discard that work without any red or authority transition.
    if !native_merge_authority_owned_by_ship_state(&state.head_sha, &observation.head_sha) {
        return Ok(());
    }
    // Disable the pending request first so dequeue cannot immediately admit a
    // replacement head again through the still-active auto-merge authority.
    if observation.auto_merge_active {
        let query = r"mutation($prId:ID!){disablePullRequestAutoMerge(input:{pullRequestId:$prId}){pullRequest{id}}}";
        run_queue_mutation(
            store,
            client,
            cwd,
            mode,
            global_dir,
            state,
            query,
            &observation.id,
            "disable native auto-merge",
        )?;
    }
    if queued {
        let query =
            r"mutation($prId:ID!){dequeuePullRequest(input:{id:$prId}){mergeQueueEntry{id}}}";
        run_queue_mutation(
            store,
            client,
            cwd,
            mode,
            global_dir,
            state,
            query,
            &observation.id,
            "dequeue drifted PR",
        )?;
    }
    Ok(())
}

fn native_merge_authority_owned_by_ship_state(validated_head: &str, live_head: &str) -> bool {
    shas_match(validated_head, live_head)
}

fn revoke_drifted_native_merge(
    store: &ShipStateStore,
    cwd: &Path,
    mode: RuntimeMode,
    global_dir: &Path,
    state: &ShipState,
) -> Result<(), String> {
    let client = gh_client(cwd)?;
    let pages = fetch_queue_poll_pages(&client, cwd, state)?;
    let body = pages
        .first()
        .ok_or_else(|| "drift revocation returned no queue pages".to_owned())?;
    let observation = parse_pr_observation(body)
        .map_err(|error| format!("drift revocation observation was malformed: {error}"))?;
    let queued = match crate::merge_queue::parse_queue_pages(&pages, state.pr) {
        crate::merge_queue::QueuePollParse::Valid(snapshot) => snapshot.pr_found,
        crate::merge_queue::QueuePollParse::Errored(error) => {
            return Err(format!(
                "drift revocation could not prove queue membership: {error}"
            ));
        }
    };
    revoke_native_queue(
        store,
        &client,
        cwd,
        mode,
        global_dir,
        state,
        &observation,
        queued,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_queue_mutation(
    store: &ShipStateStore,
    client: &GhClient,
    cwd: &Path,
    mode: RuntimeMode,
    global_dir: &Path,
    state: &ShipState,
    query: &str,
    pr_id: &str,
    action: &str,
) -> Result<(), String> {
    let mut command = gh(client, cwd)?;
    // The ghapp wrapper rejects raw queue-removal mutations. This marker is
    // limited to Shipyard's exact-head, machine-authorized, write-ahead-audited
    // path and lets that guard distinguish it from an ad-hoc GraphQL call.
    mark_internal_queue_mutation(&mut command)?;
    let guard =
        MergeQueueMutationGuard::acquire_in_mode(store, cwd, mode, global_dir, state, action)?;
    let output = command
        .args([
            "api",
            "graphql",
            "-f",
            &format!("query={query}"),
            "-F",
            &format!("prId={pr_id}"),
        ])
        .output()
        .map_err(|error| format!("failed to {action}: {error}"))?;
    if output.status.success() {
        guard.finish("success")?;
        return Ok(());
    }
    let message = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if definitive_mutation_rejection(&message) {
        guard.finish("rejected")?;
    }
    Err(format!("failed to {action}: {message}"))
}

fn definitive_mutation_rejection(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    terminal_github_error(message)
        || [
            "pull request is not in the merge queue",
            "pull request is not queued",
            "auto-merge is not enabled",
            "auto merge is not enabled",
            "could not resolve to a node",
        ]
        .iter()
        .any(|reason| lower.contains(reason))
        || ["400", "404", "405", "409", "410", "422"]
            .iter()
            .any(|status| lower.contains(&format!("(http {status})")))
}

fn terminal_github_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("http 401")
        || lower.contains("http 403")
        || lower.contains("bad credentials")
        || lower.contains("resource not accessible by integration")
        || lower.contains("api rate limit exceeded")
        || lower.contains("rate limit")
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum MergeDisposition {
    Merged { cleanup_warning: Option<String> },
    Enqueued,
}

fn cleanup_confirmed_merge(
    disposition: MergeDisposition,
    requested: bool,
    cleanup: impl FnOnce() -> Result<(), String>,
) -> MergeDisposition {
    match disposition {
        MergeDisposition::Merged { cleanup_warning } if requested => MergeDisposition::Merged {
            cleanup_warning: cleanup_warning.or_else(|| cleanup().err()),
        },
        other => other,
    }
}

fn repository_requires_merge_queue(
    client: &GhClient,
    cwd: &Path,
    repo: &str,
    base_branch: &str,
) -> Result<bool, String> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| format!("invalid repository slug {repo:?}"))?;
    let query = r"query($owner:String!,$name:String!,$branch:String!){repository(owner:$owner,name:$name){mergeQueue(branch:$branch){id}}}";
    let mut queue_command = gh(client, cwd)?;
    let queue_output = queue_command
        .args([
            "api",
            "graphql",
            "-f",
            &format!("query={query}"),
            "-F",
            &format!("owner={owner}"),
            "-F",
            &format!("name={name}"),
            "-F",
            &format!("branch={base_branch}"),
        ])
        .output()
        .map_err(|error| format!("failed to inspect branch merge queue: {error}"))?;
    if !queue_output.status.success() {
        let stderr = String::from_utf8_lossy(&queue_output.stderr)
            .trim()
            .to_owned();
        return Err(format!(
            "failed to inspect branch merge queue for {repo}:{base_branch}: {stderr}"
        ));
    }
    let queue_body: Value = serde_json::from_slice(&queue_output.stdout)
        .map_err(|error| format!("branch merge-queue query returned invalid JSON: {error}"))?;
    if live_merge_queue_present(&queue_body)? {
        return Ok(true);
    }

    // Retain evaluated-rules inspection as a fail-closed governance cross-check.
    // The mergeQueue object above is what covers both rulesets and classic
    // branch-protection queues; rules are still useful when GitHub has not yet
    // materialized that object.
    let mut command = gh(client, cwd)?;
    let branch = encode_path_segment(base_branch);
    let endpoint = format!("repos/{repo}/rules/branches/{branch}?per_page=100");
    let output = command
        .args(["api", "--paginate", "--slurp", &endpoint])
        .output()
        .map_err(|error| format!("failed to inspect evaluated branch rules: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let requirement = merge_queue_requirement_from_observations(&queue_body, Err(&stderr))
            .map_err(|error| {
                format!(
                    "failed to inspect evaluated branch rules for {repo}:{base_branch}: {error}"
                )
            })?;
        return merge_queue_requirement_for_merge(requirement, repo, base_branch);
    }
    let body: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("evaluated branch rules returned invalid JSON: {error}"))?;
    let requirement = merge_queue_requirement_from_observations(&queue_body, Ok(&body))?;
    merge_queue_requirement_for_merge(requirement, repo, base_branch)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MergeQueueRequirement {
    Required,
    Classic,
    PrivateFreeClassicFallback,
}

/// Decide whether the built-in merge may proceed with the observed governance.
///
/// A private-free entitlement error is not evidence that the branch is classic:
/// GitHub withheld the rules response, while the queue probe returned null. Treat
/// that ambiguity as a refusal so the caller cannot fall through to a direct
/// merge outside the queue.
fn merge_queue_requirement_for_merge(
    requirement: MergeQueueRequirement,
    repo: &str,
    base_branch: &str,
) -> Result<bool, String> {
    match requirement {
        MergeQueueRequirement::Required => Ok(true),
        MergeQueueRequirement::Classic => Ok(false),
        MergeQueueRequirement::PrivateFreeClassicFallback => Err(format!(
            "cannot determine whether {repo}:{base_branch} requires a merge queue: GitHub withheld evaluated branch rules on a private-free repository; refusing direct merge"
        )),
    }
}

fn merge_queue_requirement_from_observations(
    queue_body: &Value,
    evaluated_rules: Result<&Value, &str>,
) -> Result<MergeQueueRequirement, String> {
    if live_merge_queue_present(queue_body)? {
        return Ok(MergeQueueRequirement::Required);
    }
    let body = match evaluated_rules {
        Ok(body) => body,
        Err(stderr) if evaluated_rules_unavailable_on_private_free_plan(stderr) => {
            return Ok(MergeQueueRequirement::PrivateFreeClassicFallback);
        }
        Err(stderr) => return Err(stderr.to_owned()),
    };
    let pages = body
        .as_array()
        .ok_or_else(|| "paginated evaluated branch rules response is not an array".to_owned())?;
    let mut rules = Vec::new();
    for page in pages {
        let page = page
            .as_array()
            .ok_or_else(|| "evaluated branch rules page is not an array".to_owned())?;
        rules.extend(page.iter().cloned());
    }
    crate::merge_queue::rules_require_merge_queue(&Value::Array(rules)).map(|required| {
        if required {
            MergeQueueRequirement::Required
        } else {
            MergeQueueRequirement::Classic
        }
    })
}

fn live_merge_queue_present(body: &Value) -> Result<bool, String> {
    if let Some(errors) = body.get("errors") {
        let errors = errors.as_array().ok_or_else(|| {
            "branch merge-queue query returned malformed GraphQL errors".to_owned()
        })?;
        if !errors.is_empty() {
            return Err("branch merge-queue query returned GraphQL errors".to_owned());
        }
    }
    body.pointer("/data/repository/mergeQueue")
        .map(|queue| !queue.is_null())
        .ok_or_else(|| "branch merge-queue query omitted repository authority".to_owned())
}

/// Signature phrases GitHub uses when it rejects a GraphQL *document* — the
/// query Shipyard sent is invalid, independent of the PR, the repository, or
/// branch protection. Kept narrow and phrase-based because these arrive as
/// prose on `gh`'s stderr with no machine-readable code attached.
const GRAPHQL_MALFORMED_QUERY_SIGNATURES: [&str; 6] = [
    // Selecting a field the type does not expose (`undefinedField`).
    "doesn't exist on type",
    "does not exist on type",
    // Selecting an object without subfields, or a scalar with them.
    "must have a selection of subfields",
    "must not have a selection since type",
    // Bad argument name/value, or an undeclared/unused variable.
    "is not defined by operation",
    "parse error on",
];

/// Whether a `gh` failure means Shipyard sent a malformed GraphQL query.
///
/// This distinction matters for the hand-back: a malformed query is a *Shipyard
/// defect* the operator cannot fix by waiting or by adjusting branch protection,
/// so the merge diagnostic must not send them to investigate the PR. Fails
/// closed — an unrecognised message is treated as an ordinary merge rejection.
pub(super) fn is_graphql_malformed_query_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    GRAPHQL_MALFORMED_QUERY_SIGNATURES
        .iter()
        .any(|signature| lower.contains(signature))
}

const PRIVATE_FREE_RULES_ENTITLEMENT: &str =
    "Upgrade to GitHub Pro or make this repository public to enable this feature.";

fn evaluated_rules_unavailable_on_private_free_plan(stderr: &str) -> bool {
    let expected = format!("{PRIVATE_FREE_RULES_ENTITLEMENT} (HTTP 403)");
    stderr
        .trim()
        .strip_prefix("gh: ")
        .unwrap_or_else(|| stderr.trim())
        == expected
}

pub(super) fn target_requires_merge_queue(
    cwd: &Path,
    repo: &str,
    base_branch: &str,
) -> Result<bool, String> {
    let client = gh_client(cwd)?;
    repository_requires_merge_queue(&client, cwd, repo, base_branch)
}

fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn is_graphql_merge_integration_blocked(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("graphql")
        && lower.contains("resource not accessible by integration")
        && lower.contains("mergepullrequest")
}

/// REST fallback for `gh pr merge` when GraphQL is rate-limited or App-token
/// GraphQL merge probing is unavailable.
///
/// `gh pr merge` queries the PR's mergeable state via GraphQL before issuing
/// the actual merge POST. When GraphQL is at 0/5000 the call fails, but
/// REST is independent (`PUT /repos/:repo/pulls/:n/merge`) and usually has
/// budget left. This function bypasses the GraphQL probe and calls REST
/// directly through `gh api`. The caller confirms the merged state before
/// running optional branch cleanup and preserving any cleanup warning.
///
/// Race protection (issue #266 + #321): the validated head SHA
/// (`expected_head_sha`, the SHA Shipyard actually validated) is passed
/// to the merge PUT as `sha=<oid>`, so GitHub rejects the merge
/// server-side if the live head no longer matches what we validated.
/// The auto-merge preflight (issue #321) already refused the merge if it
/// detected drift, but this is defense in depth for the window between
/// the preflight and the PUT. On a "Base branch was modified" 405, we
/// re-fetch the head once and retry exactly once if and only if the live
/// head SHA still equals the validated SHA (i.e., the modification was
/// purely on the base branch — typical when a sibling PR lands during
/// our merge attempt).
fn merge_pr_rest(
    client: &GhClient,
    pr: u64,
    cwd: &Path,
    expected_head_sha: &str,
    expected_base: &str,
    merge_method: MergeMethod,
) -> Result<(), String> {
    let repo = repo_slug_for_rest(cwd)?;
    let info = pr_head_info_rest(client, &repo, pr, cwd)?;
    if info.base_ref != expected_base {
        return Err(format!(
            "REST fallback: PR #{pr} was retargeted from validated base {expected_base} to {}; refusing merge",
            info.base_ref
        ));
    }
    let endpoint = format!("repos/{repo}/pulls/{pr}/merge");

    let first = attempt_merge_put(client, &endpoint, expected_head_sha, merge_method, cwd);
    match first {
        Ok(()) => {}
        Err(error) if is_base_modified_405(&error) => {
            // Re-fetch head; only retry if the live head still equals the
            // validated SHA (i.e., a new commit did NOT land on the head
            // branch). Codex review on PR construction: head_sha invariance
            // is the load-bearing check; `mergeable` can be stale.
            let refreshed = pr_head_info_rest(client, &repo, pr, cwd)?;
            if !shas_match(&refreshed.sha, expected_head_sha) {
                return Err(format!(
                    "REST fallback: PR head moved from validated {} to {} between merge attempts; refusing to retry",
                    short_sha(expected_head_sha),
                    short_sha(&refreshed.sha)
                ));
            }
            if refreshed.base_ref != expected_base {
                return Err(format!(
                    "REST fallback: PR #{pr} was retargeted from validated base {expected_base} to {} between merge attempts; refusing to retry",
                    refreshed.base_ref
                ));
            }
            attempt_merge_put(client, &endpoint, expected_head_sha, merge_method, cwd)
                .map_err(|second| format!("{error} (retry: {second})"))?;
        }
        Err(error) => return Err(error),
    }

    Ok(())
}

fn delete_pr_head_branch(
    client: &GhClient,
    cwd: &Path,
    global_dir: &Path,
    state: &ShipState,
) -> Result<(), String> {
    let info = pr_head_info_rest(client, &state.repo, state.pr, cwd)?;
    let Some(head_repo) = info.head_repo.as_deref() else {
        return Ok(());
    };
    delete_head_branch(
        client,
        cwd,
        global_dir,
        head_repo,
        &info.head_ref,
        &state.head_sha,
    )
}

fn branch_cleanup_git_authority(
    client: &GhClient,
    cwd: &Path,
    global_dir: &Path,
) -> Result<Option<GhClient>, String> {
    let primary_auth = client
        .auth_summary(cwd, GhAuthPolicy::Default)
        .map_err(|error| format!("failed to inspect Git auth for branch cleanup: {error}"))?;
    if matches!(primary_auth.source, GhAuthSourceSummary::GhCli) {
        return Ok(None);
    }

    // A repository may configure the GitHub identity used for ordinary API
    // calls, but it may never choose the native Git executable that receives
    // that credential. Reload only the machine-global layer for the cleanup
    // Git binary; the primary client retains ownership of its credential.
    let config = LoadedConfig::load_machine_global_from_dir(global_dir.to_path_buf())
        .map_err(|error| format!("failed to load trusted branch-cleanup config: {error}"))?;
    GhClient::from_loaded_config(&config)
        .map(Some)
        .map_err(|error| format!("failed to load trusted branch-cleanup Git config: {error}"))
}

fn require_branch_cleanup_git(
    client: &mut GhClient,
    cwd: &Path,
    global_dir: &Path,
) -> Result<bool, String> {
    let auth = client
        .pin_command_auth(cwd)
        .map_err(|error| format!("failed to pin Git auth for branch cleanup: {error}"))?;
    if matches!(auth.source, GhAuthSourceSummary::GhCli) {
        return Ok(false);
    }
    if let Some(git_authority) = branch_cleanup_git_authority(client, cwd, global_dir)? {
        git_authority
            .prepare_privileged_git_command(cwd)
            .map_err(|error| {
                format!(
                    "--delete-branch requires trusted isolated Git cleanup before merge: {error}"
                )
            })?;
        return Ok(true);
    }
    Ok(false)
}

fn delete_head_branch(
    client: &GhClient,
    cwd: &Path,
    global_dir: &Path,
    repo: &str,
    head_ref: &str,
    expected_sha: &str,
) -> Result<(), String> {
    let git_authority = branch_cleanup_git_authority(client, cwd, global_dir)?;
    let isolated = if let Some(git_authority) = git_authority.as_ref() {
        let cleanup = isolated_branch_cleanup_repository(&std::env::temp_dir())?;
        let output = git_authority
            .prepare_privileged_git_command(cleanup.repository())
            .map_err(|error| format!("failed to prepare trusted Git cleanup: {error}"))?
            .args(["init", "--quiet", "--bare"])
            .output()
            .map_err(|error| format!("failed to initialize isolated Git cleanup: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "failed to initialize isolated Git cleanup: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Some(cleanup)
    } else {
        None
    };
    let git_cwd = isolated
        .as_ref()
        .map_or(cwd, IsolatedBranchCleanup::repository);
    let mut command = if let Some(git_authority) = git_authority.as_ref() {
        client.prepare_git_command_with_binary_authority(git_cwd, git_authority)
    } else {
        client.prepare_git_command(git_cwd)
    }
    .map_err(|error| format!("failed to prepare authenticated git cleanup: {error}"))?;
    let output = command
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "push",
            "--no-verify",
            &format!("--force-with-lease=refs/heads/{head_ref}:{expected_sha}"),
            &format!("https://github.com/{repo}.git"),
            &format!(":refs/heads/{head_ref}"),
        ])
        .output()
        .map_err(|error| format!("failed to delete merged PR branch {head_ref}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("remote ref does not exist") || lower.contains("couldn't find remote ref") {
        return Ok(());
    }
    Err(format!(
        "PR merged but failed to atomically delete branch {repo}:{head_ref} at validated SHA {}: {stderr}",
        short_sha(expected_sha)
    ))
}

struct IsolatedBranchCleanup {
    // Drop explicitly consumes this field before the writer-domain lease.
    parent: Option<tempfile::TempDir>,
    repository: PathBuf,
    _writer_domain: Option<ProductionWriterDomainLease>,
}

impl IsolatedBranchCleanup {
    fn repository(&self) -> &Path {
        &self.repository
    }
}

impl Drop for IsolatedBranchCleanup {
    fn drop(&mut self) {
        drop(self.parent.take());
    }
}

fn isolated_branch_cleanup_repository(temp_root: &Path) -> Result<IsolatedBranchCleanup, String> {
    // The daemon deliberately points TMPDIR into its protected state tree.
    // Acquire the production writer domain before tempfile creates anything,
    // and retain it until the TempDir has removed the isolated repository.
    let writer_domain = crate::writer_domain_lease::acquire_for_protected_path(temp_root)
        .map_err(|error| format!("failed to fence isolated Git cleanup root: {error}"))?;
    let parent = tempfile::Builder::new()
        .prefix("branch-cleanup-")
        .tempdir_in(temp_root)
        .map_err(|error| format!("failed to create isolated Git cleanup root: {error}"))?;
    let repository = parent.path().join("repository");
    std::fs::create_dir(&repository)
        .map_err(|error| format!("failed to create isolated Git cleanup repository: {error}"))?;
    Ok(IsolatedBranchCleanup {
        parent: Some(parent),
        repository,
        _writer_domain: writer_domain,
    })
}

/// Issue the PUT /repos/:r/pulls/:n/merge call with the merge method
/// and a server-side `sha` race guard. Returns Ok on 2xx, Err with
/// the gh stderr (or stdout when stderr empty) on any non-2xx.
fn attempt_merge_put(
    client: &GhClient,
    endpoint: &str,
    head_sha: &str,
    merge_method: MergeMethod,
    cwd: &Path,
) -> Result<(), String> {
    let mut command = gh(client, cwd)?;
    command.args(rest_merge_args(endpoint, head_sha, merge_method));
    gate_landing(&command)?;
    let output = command
        .output()
        .map_err(|error| format!("REST fallback: failed to invoke gh api: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Err(format!(
        "REST fallback: gh api PUT {endpoint} failed: {}",
        if stderr.is_empty() { stdout } else { stderr }
    ))
}

fn classic_merge_args(
    state: &ShipState,
    merge_method: MergeMethod,
    delete_branch: bool,
    admin: bool,
) -> Vec<String> {
    let mut args = vec![
        "pr".to_owned(),
        "merge".to_owned(),
        state.pr.to_string(),
        "--repo".to_owned(),
        state.repo.clone(),
        "--match-head-commit".to_owned(),
        state.head_sha.clone(),
        merge_method.gh_flag().to_owned(),
    ];
    if delete_branch {
        args.push("--delete-branch".to_owned());
    }
    if admin {
        args.push("--admin".to_owned());
    }
    args
}

fn rest_merge_args(endpoint: &str, head_sha: &str, merge_method: MergeMethod) -> Vec<String> {
    vec![
        "api".to_owned(),
        "-X".to_owned(),
        "PUT".to_owned(),
        endpoint.to_owned(),
        "-f".to_owned(),
        format!("merge_method={}", merge_method.rest_value()),
        "-f".to_owned(),
        format!("sha={head_sha}"),
    ]
}

/// Detect the canonical GitHub error body for "the base branch
/// advanced between the merge check and the merge call". GitHub
/// returns this as HTTP 405 with body
/// `{"message":"Base branch was modified. ..."}`. The 405 itself
/// surfaces in `gh api` stderr alongside the body text, so a
/// substring match on the message is the reliable detector.
pub(crate) fn is_base_modified_405(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("405") && lower.contains("base branch was modified")
}

fn short_sha(sha: &str) -> &str {
    if sha.len() > 7 { &sha[..7] } else { sha }
}

/// Subset of the PR REST payload that the REST merge path needs.
struct PrHeadInfo {
    head_ref: String,
    head_repo: Option<String>,
    sha: String,
    base_ref: String,
    merged: bool,
    merge_commit_sha: Option<String>,
    merged_at: Option<DateTime<Utc>>,
}

fn pr_head_info_rest(
    client: &GhClient,
    repo: &str,
    pr: u64,
    cwd: &Path,
) -> Result<PrHeadInfo, String> {
    let output = gh(client, cwd)?
        .args(["api", &format!("repos/{repo}/pulls/{pr}")])
        .output()
        .map_err(|error| format!("REST fallback: gh api PR fetch failed: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "REST fallback: gh api repos/{repo}/pulls/{pr} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let value: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("REST fallback: failed to parse PR JSON: {error}"))?;
    let head = value
        .get("head")
        .ok_or_else(|| "REST fallback: PR JSON missing head".to_owned())?;
    let head_ref = head
        .get("ref")
        .and_then(Value::as_str)
        .ok_or_else(|| "REST fallback: PR JSON missing head.ref".to_owned())?
        .to_owned();
    let head_repo = head
        .get("repo")
        .and_then(|repo| repo.get("full_name"))
        .and_then(Value::as_str)
        .filter(|repo| !repo.is_empty())
        .map(str::to_owned);
    let sha = head
        .get("sha")
        .and_then(Value::as_str)
        .ok_or_else(|| "REST fallback: PR JSON missing head.sha".to_owned())?
        .to_owned();
    let base_ref = value
        .pointer("/base/ref")
        .and_then(Value::as_str)
        .filter(|base| !base.is_empty())
        .ok_or_else(|| "REST fallback: PR JSON missing base.ref".to_owned())?
        .to_owned();
    let merged = value
        .get("merged")
        .and_then(Value::as_bool)
        .ok_or_else(|| "REST fallback: PR JSON missing merged state".to_owned())?;
    let merge_commit_sha = value
        .get("merge_commit_sha")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let merged_at = value
        .get("merged_at")
        .and_then(Value::as_str)
        .map(|value| {
            value
                .parse::<DateTime<Utc>>()
                .map_err(|error| format!("REST fallback: invalid merged_at: {error}"))
        })
        .transpose()?;
    Ok(PrHeadInfo {
        head_ref,
        head_repo,
        sha,
        base_ref,
        merged,
        merge_commit_sha,
        merged_at,
    })
}

fn repo_slug_for_rest(cwd: &Path) -> Result<String, String> {
    let output = crate::supervised::git_supervised()
        .args(["config", "--get", "remote.origin.url"])
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("REST fallback: git remote probe failed: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "REST fallback: git remote probe failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let remote = String::from_utf8_lossy(&output.stdout);
    parse_github_remote_slug(remote.trim()).ok_or_else(|| {
        format!(
            "REST fallback: remote.origin.url is not a supported GitHub remote: {}",
            remote.trim()
        )
    })
}

fn parse_github_remote_slug(remote: &str) -> Option<String> {
    crate::gh::parse_github_remote_slug(remote)
}

// (`pr_head_branch_rest` was superseded by `pr_head_info_rest` which
//  returns both the head ref and the head SHA so the merge PUT can
//  use the SHA as a race-guard. See issue #266.)

fn merge_error_confirms_merged(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("pull request") && lower.contains("already merged")
}

fn failing_required_targets(state: &ShipState) -> Vec<String> {
    let advisory_targets = state
        .dispatched_runs
        .iter()
        .filter(|run| !run.required)
        .map(|run| run.target.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    state
        .evidence_snapshot
        .iter()
        .filter(|(target, status)| *status != "pass" && !advisory_targets.contains(target.as_str()))
        .map(|(target, _)| target.clone())
        .collect()
}

fn render_event<W: Write>(
    stdout: &mut W,
    json: bool,
    event: &str,
    mut data: BTreeMap<String, Value>,
) -> Result<(), CliFailure> {
    if json {
        data.insert("event".to_owned(), Value::from(event.to_owned()));
        write_json_envelope(stdout, "auto-merge", data)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        return Ok(());
    }

    let pr = data.get("pr").and_then(Value::as_u64).unwrap_or_default();
    match event {
        "already-merged" => writeln!(stdout, "PR #{pr}: already merged - idempotent no-op."),
        "pr-not-found" => writeln!(
            stdout,
            "PR #{pr}: no ship state found (typo / never shipped)."
        ),
        "in-flight" => writeln!(
            stdout,
            "PR #{pr}: ship still in flight - evidence {}.",
            data.get("evidence").unwrap_or(&Value::Null)
        ),
        "target-failed" => {
            let targets = data
                .get("failing_targets")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            writeln!(
                stdout,
                "PR #{pr}: refusing to merge - targets failed: {targets}"
            )
        }
        "merge-failed" => writeln!(
            stdout,
            "PR #{pr}: merge attempt failed - {}",
            data.get("error").and_then(Value::as_str).unwrap_or("")
        ),
        "automatic-merge-refused" => writeln!(
            stdout,
            "PR #{pr}: automatic merge unavailable - {}",
            data.get("detail").and_then(Value::as_str).unwrap_or("")
        ),
        "enqueued" => writeln!(
            stdout,
            "PR #{pr}: validated green and enqueued in GitHub's merge queue."
        ),
        "superseded-sha" => {
            let validated = data.get("validated").and_then(Value::as_str).unwrap_or("");
            let current = data.get("current").and_then(Value::as_str).unwrap_or("");
            writeln!(
                stdout,
                "PR #{pr}: refusing to merge - validated {} but live head is {}. Re-run shipyard ship to validate the new head.",
                short_sha(validated),
                short_sha(current)
            )
        }
        "validation-identity-mismatch" => writeln!(
            stdout,
            "PR #{pr}: {}",
            data.get("detail").and_then(Value::as_str).unwrap_or("")
        ),
        "merged" => {
            if let Some(warning) = data.get("cleanup_warning").and_then(Value::as_str) {
                writeln!(stdout, "PR #{pr}: merged. Cleanup warning: {warning}")
            } else {
                writeln!(stdout, "PR #{pr}: merged.")
            }
        }
        _ => Ok(()),
    }
    .map_err(|error| CliFailure::new(1, error.to_string()))
}

fn fields(items: impl IntoIterator<Item = (&'static str, Value)>) -> BTreeMap<String, Value> {
    items
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonzero_sha_rejects_non_hex_sha1_and_zero_values() {
        assert!(!is_nonzero_sha(&"x".repeat(40)));
        assert!(!is_nonzero_sha(&"0".repeat(40)));
        assert!(is_nonzero_sha(&"a".repeat(40)));
        assert!(is_nonzero_sha(&"b".repeat(64)));
    }
    use crate::merge_queue::INTERNAL_QUEUE_MUTATION_ENV;
    use crate::ship_state::DispatchedRun;

    #[test]
    fn merge_receipt_gate_requires_all_required_targets_green() {
        let mut state = ShipState::new(
            42,
            "owner/repo",
            "feature/x",
            "main",
            "a".repeat(40),
            "policy",
        );
        state.append_run(DispatchedRun {
            target: "macos".to_owned(),
            provider: "github".to_owned(),
            run_id: "1".to_owned(),
            status: "completed".to_owned(),
            started_at: Utc::now(),
            updated_at: Utc::now(),
            attempt: 1,
            last_heartbeat_at: None,
            phase: None,
            required: true,
        });
        state.update_evidence("macos", "pass");
        let checks = required_checks(&state).expect("green required check");
        assert_eq!(checks, vec!["macos"]);
        let first = gate_receipt_sha256(&state, &checks).expect("hash");
        let second = gate_receipt_sha256(&state, &checks).expect("hash is deterministic");
        assert_eq!(first, second);
        state.update_evidence("macos", "fail");
        assert!(required_checks(&state).is_err());
    }

    #[test]
    fn merge_receipt_required_checks_match_evidence_gating_set() {
        let mut state = ShipState::new(
            43,
            "owner/repo",
            "feature/x",
            "main",
            "a".repeat(40),
            "policy",
        );
        // Reused evidence has no dispatched run, but it still gates the
        // terminal verdict and must appear in the receipt.
        state.update_evidence("reused-macos", "pass");
        assert_eq!(
            required_checks(&state).expect("evidence-only gate"),
            vec!["reused-macos"]
        );

        state.append_run(DispatchedRun {
            target: "advisory-linux".to_owned(),
            provider: "fixture".to_owned(),
            run_id: "2".to_owned(),
            status: "completed".to_owned(),
            started_at: Utc::now(),
            updated_at: Utc::now(),
            attempt: 1,
            last_heartbeat_at: None,
            phase: None,
            required: false,
        });
        state.update_evidence("advisory-linux", "pass");
        assert_eq!(
            required_checks(&state).expect("mixed gate"),
            vec!["reused-macos"]
        );
    }

    #[test]
    fn merge_receipt_warning_is_retained_alongside_cleanup_warning() {
        assert_eq!(
            join_warning_options(
                Some("branch cleanup failed".to_owned()),
                Some("merge receipt refused".to_owned()),
            )
            .as_deref(),
            Some("branch cleanup failed; merge receipt refused")
        );
        assert_eq!(
            join_warning_options(None, Some("merge receipt refused".to_owned())).as_deref(),
            Some("merge receipt refused")
        );
    }

    fn merge_receipt_fixture(name: &str) -> Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/github")
            .join(name);
        serde_json::from_str(&std::fs::read_to_string(path).expect("merge receipt fixture"))
            .expect("merge receipt JSON")
    }

    fn merge_receipt_fixture_info(name: &str) -> PrHeadInfo {
        let value = merge_receipt_fixture(name);
        PrHeadInfo {
            head_ref: value["head"]["ref"].as_str().expect("head ref").to_owned(),
            head_repo: Some("owner/repo".to_owned()),
            sha: value["head"]["sha"].as_str().expect("head sha").to_owned(),
            base_ref: value["base"]["ref"].as_str().expect("base ref").to_owned(),
            merged: value["merged"].as_bool().expect("merged"),
            merge_commit_sha: value["merge_commit_sha"].as_str().map(str::to_owned),
            merged_at: value["merged_at"]
                .as_str()
                .map(|value| value.parse().expect("merged_at")),
        }
    }

    fn receipt_test_state(pr: u64) -> ShipState {
        let mut state = ShipState::new(
            pr,
            "owner/repo",
            "feature/receipt",
            "main",
            "a".repeat(40),
            "receipt-test-policy",
        );
        state.append_run(DispatchedRun {
            target: "sandbox".to_owned(),
            provider: "fixture".to_owned(),
            run_id: "receipt-run".to_owned(),
            status: "completed".to_owned(),
            started_at: Utc::now(),
            updated_at: Utc::now(),
            attempt: 1,
            last_heartbeat_at: None,
            phase: None,
            required: true,
        });
        state.update_evidence("sandbox", "pass");
        state
    }

    #[test]
    fn merge_receipt_fixtures_require_confirmation_and_complete_merge_identity() {
        let state = receipt_test_state(601);
        let receipt = confirmed_merge_receipt(
            &state,
            &merge_receipt_fixture_info("merge_receipt_confirmed.json"),
        )
        .expect("confirmed fixture emits receipt");
        assert_eq!(receipt.pr, 601);
        assert_eq!(receipt.merge_commit_sha, "b".repeat(40));
        assert_eq!(receipt.required_checks, vec!["sandbox"]);

        for (fixture, expected) in [
            (
                "merge_receipt_missing_timestamp.json",
                "merged timestamp is unavailable",
            ),
            (
                "merge_receipt_zero_sha.json",
                "merge commit SHA is unavailable",
            ),
        ] {
            let error = confirmed_merge_receipt(&state, &merge_receipt_fixture_info(fixture))
                .expect_err("incomplete merge fixture must refuse receipt");
            assert!(error.contains(expected), "{fixture}: {error}");
        }
    }

    /// Exercise the real post-merge call sites with a deterministic `gh`
    /// fixture. The mode file lets one child process replay merged, enqueued,
    /// and incomplete-identity observations without mutating the host's
    /// ambient GitHub configuration.
    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn merge_receipt_emission_paths_are_fixture_driven() {
        const CHILD: &str = "SHIPYARD_MERGE_RECEIPT_FIXTURE_CHILD";
        let temp = tempfile::tempdir().expect("fixture root");
        let mode = temp.path().join("mode");
        std::fs::write(&mode, "merged\n").expect("mode");
        let fake_gh = temp.path().join("gh");
        let confirmed =
            serde_json::to_string(&merge_receipt_fixture("merge_receipt_confirmed.json"))
                .expect("confirmed fixture");
        let missing = serde_json::to_string(&merge_receipt_fixture(
            "merge_receipt_missing_timestamp.json",
        ))
        .expect("missing fixture");
        let zero = serde_json::to_string(&merge_receipt_fixture("merge_receipt_zero_sha.json"))
            .expect("zero fixture");
        let queue = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/github/merge_receipt_queue_merged.json");
        let script = format!(
            "#!/bin/sh\nmode=$(cat '{mode}')\ncase \"$*\" in\n  *\"api repos/owner/repo/pulls/\"*|*\"api repos/{{owner}}/{{repo}}/pulls/\"*)\n    case \"$mode\" in missing) echo '{missing}';; zero) echo '{zero}';; *) echo '{confirmed}';; esac ;;\n  *\"api graphql\"*)
    case \"$mode\" in
      enqueued) echo '{{\"data\":{{\"repository\":{{\"pullRequest\":{{\"id\":\"PR_receipt\",\"headRefOid\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"baseRefName\":\"main\",\"merged\":false,\"autoMergeRequest\":null,\"timelineItems\":{{\"nodes\":[]}}}},\"mergeQueue\":{{\"entries\":{{\"nodes\":[{{\"position\":1,\"pullRequest\":{{\"number\":42}}}}],\"pageInfo\":{{\"hasNextPage\":false,\"endCursor\":null}}}}}}}}}}}}';;
      *) cat '{queue}';;
    esac;;\n  *) echo \"unexpected gh fixture call: $*\" >&2; exit 91 ;;\nesac\n",
            mode = mode.display(),
            confirmed = confirmed,
            missing = missing,
            zero = zero,
            queue = queue.display(),
        );
        crate::test_support::write_executable_script(&fake_gh, &script);
        // Untracked local overlay: a tracked layer may not set github.auth.
        let project = temp.path().join(".shipyard.local");
        std::fs::create_dir_all(&project).expect("project config");
        std::fs::write(
            project.join("config.toml"),
            "[github.auth]\nsource = \"command\"\ntoken_command = [\"/bin/echo\", \"ghs_fixture\"]\n",
        )
        .expect("auth config");

        if std::env::var_os(CHILD).is_none() {
            let path = format!(
                "{}:{}",
                temp.path().display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "app::auto_merge_cmd::tests::merge_receipt_emission_paths_are_fixture_driven",
                    "--exact",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("PATH", path)
                .env("SHIPYARD_MERGE_RECEIPT_FIXTURE_ROOT", temp.path())
                .output()
                .expect("fixture child");
            assert!(
                output.status.success(),
                "fixture child failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let root = PathBuf::from(
            std::env::var_os("SHIPYARD_MERGE_RECEIPT_FIXTURE_ROOT").expect("fixture root env"),
        );
        let mode = root.join("mode");
        let live_snapshot = root.join("live_snapshot.json");
        std::fs::write(
            &live_snapshot,
            std::fs::read(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/github/merge_receipt_confirmed.json"),
            )
            .expect("live snapshot"),
        )
        .expect("write live snapshot");
        let enqueued_snapshot = root.join("enqueued_snapshot.json");
        std::fs::write(
            &enqueued_snapshot,
            r#"{"head":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"base":{"ref":"main"}}"#,
        )
        .expect("write enqueued snapshot");
        let run = |mode_name: &str, supervise: bool| -> (AutoMergeOutcome, usize) {
            std::fs::write(&mode, format!("{mode_name}\n")).expect("mode update");
            let store =
                ShipStateStore::new(root.join(mode_name).join("state")).expect("ship state store");
            let mut state = receipt_test_state(42);
            if supervise {
                state.merge_queue_attempt_started_at = Some(Utc::now());
                state.merge_queue_enqueue_succeeded_at = Some(Utc::now());
            }
            store.save(&state).expect("state");
            let outcome = crate::gh::allow_bare_gh_for_test(|| {
                if supervise {
                    supervise_merge_queue(
                        &store,
                        &root,
                        RuntimeMode::Isolated,
                        &root,
                        42,
                        false,
                        None,
                    )
                } else {
                    execute_auto_merge(
                        &store,
                        &root,
                        &AutoMergeRequest {
                            mode: RuntimeMode::Isolated,
                            global_dir: root.clone(),
                            pr: 42,
                            merge_method: MergeMethod::Squash,
                            delete_branch: false,
                            admin: false,
                            pr_snapshot_file: Some(if mode_name == "enqueued" {
                                enqueued_snapshot.clone()
                            } else {
                                live_snapshot.clone()
                            }),
                            merge_command: None,
                            merge_result: None,
                            expected_validation: Some(ValidatedShipIdentity::from(&state)),
                        },
                    )
                    .expect("auto merge")
                }
            });
            let metrics = MetricsStore::open(root.join(mode_name).as_path()).expect("metrics");
            let count = rusqlite::Connection::open(metrics.path())
                .expect("metrics db")
                .query_row("SELECT count(*) FROM merge_receipts", [], |row| {
                    row.get::<_, usize>(0)
                })
                .expect("receipt count");
            (outcome, count)
        };

        let (merged, merged_count) = run("merged", false);
        assert!(
            matches!(
                merged,
                AutoMergeOutcome::Merged {
                    cleanup_warning: None
                }
            ),
            "merged outcome: {merged:?}"
        );
        assert_eq!(
            merged_count, 0,
            "a merge Shipyard did not authorize must not emit a safe receipt"
        );

        let (queue_merged, queue_count) = run("queue_merged", true);
        assert!(
            matches!(
                queue_merged,
                AutoMergeOutcome::Merged {
                    cleanup_warning: None
                }
            ),
            "queue outcome: {queue_merged:?}"
        );
        assert_eq!(
            queue_count, 1,
            "queue merged observation must emit one receipt"
        );

        let (enqueued, enqueued_count) = run("enqueued", false);
        assert!(matches!(enqueued, AutoMergeOutcome::Enqueued));
        assert_eq!(enqueued_count, 0, "queue admission must not emit a receipt");

        for mode_name in ["missing", "zero"] {
            let (outcome, count) = run(mode_name, true);
            let warning = match outcome {
                AutoMergeOutcome::Merged { cleanup_warning } => {
                    cleanup_warning.expect("receipt refusal warning")
                }
                other => panic!("incomplete merge should remain merged with warning: {other:?}"),
            };
            assert!(warning.contains("merge receipt"), "{mode_name}: {warning}");
            assert_eq!(count, 0, "{mode_name} must not emit a receipt");
        }
    }

    #[cfg(unix)]
    #[test]
    fn app_branch_cleanup_uses_only_machine_global_trusted_git_before_merge() {
        let global = tempfile::tempdir().expect("global config");
        std::fs::write(
            global.path().join("config.toml"),
            r#"
                [github.auth]
                source = "command"
                token_command = ["/bin/echo", "ghs_app_token"]
                "#,
        )
        .expect("machine-global config without trusted Git");
        let native = std::env::current_exe().expect("native test executable");
        let config = crate::config::LoadedConfig {
            data: format!(
                r#"
                [github.auth]
                source = "command"
                token_command = ["/bin/echo", "ghs_app_token"]
                privileged_git_binary = {}
                "#,
                toml::Value::String(native.display().to_string())
            )
            .parse::<toml::Table>()
            .expect("config TOML"),
            global_dir: global.path().to_path_buf(),
            project_dir: None,
            local_dir: None,
            local_overlay_source: crate::config::LocalOverlaySource::None,
        };
        let mut client = GhClient::from_loaded_config(&config).expect("App client");
        let error = require_branch_cleanup_git(&mut client, Path::new("/tmp"), global.path())
            .expect_err("a layered privileged Git override must not authorize cleanup");
        assert!(error.contains("--delete-branch requires trusted isolated Git cleanup"));

        std::fs::write(
            global.path().join("config.toml"),
            format!(
                r#"
                [github.auth]
                source = "command"
                token_command = ["/bin/echo", "ghs_app_token"]
                privileged_git_binary = {}
                "#,
                toml::Value::String(native.display().to_string())
            ),
        )
        .expect("machine-global trusted Git config");
        assert!(
            require_branch_cleanup_git(&mut client, Path::new("/tmp"), global.path())
                .expect("machine-global trusted Git authorizes cleanup")
        );

        let mut ambient = GhClient::ambient();
        assert!(
            !require_branch_cleanup_git(&mut ambient, Path::new("/tmp"), global.path())
                .expect("ambient cleanup retains its existing Git authority")
        );
    }

    #[test]
    fn isolated_branch_cleanup_repository_stays_under_explicit_temp_root() {
        let temp = tempfile::tempdir().expect("temp root");
        let cleanup =
            isolated_branch_cleanup_repository(temp.path()).expect("isolated cleanup root");
        assert!(cleanup.repository().starts_with(temp.path()));
        assert_eq!(
            cleanup.repository(),
            cleanup
                .parent
                .as_ref()
                .expect("tempdir")
                .path()
                .join("repository")
        );
        assert!(cleanup.repository().is_dir());
    }

    #[test]
    fn completed_validation_cannot_merge_replacement_same_head_state() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let head = "a".repeat(40);
        let mut completed =
            ShipState::new(7751, "owner/repo", "feature/a", "main", &head, "policy-a");
        completed.update_evidence("local", "pass");

        // Job B reused the PR and exact head but changed its validation policy
        // after job A captured its terminal proof. Without the request-bound
        // identity guard, A's synthetic successful merge archives B's state.
        let mut replacement = completed.clone();
        replacement.policy_signature = "policy-b".to_owned();
        replacement.touch();
        store.save(&replacement).expect("replacement state");
        let request = AutoMergeRequest {
            mode: RuntimeMode::Isolated,
            global_dir: temp.path().join("global"),
            pr: 7751,
            merge_method: MergeMethod::Squash,
            delete_branch: true,
            admin: false,
            pr_snapshot_file: None,
            merge_command: None,
            merge_result: Some(MergeResult::Success),
            expected_validation: Some(ValidatedShipIdentity::from(&completed)),
        };

        let outcome = execute_auto_merge(&store, temp.path(), &request).expect("merge phase");
        assert!(matches!(
            outcome,
            AutoMergeOutcome::ValidationIdentityMismatch { ref detail }
                if detail.contains("validation policy")
        ));
        assert_eq!(
            store
                .get_scoped("owner/repo", 7751)
                .expect("replacement remains active")
                .policy_signature,
            "policy-b"
        );
        assert!(
            store.list_archived().is_empty(),
            "stale post-validation work must not archive the replacement state"
        );
    }

    // ── merge-queue poll query shape ────────────────────────────────────

    /// Extract the selection set of `autoMergeRequest{…}` from a query string.
    fn auto_merge_request_selection(query: &str) -> Vec<String> {
        let start = query
            .find("autoMergeRequest{")
            .map(|at| at + "autoMergeRequest{".len())
            .expect("poll query selects autoMergeRequest");
        let end = start
            + query[start..]
                .find('}')
                .expect("autoMergeRequest selection is closed");
        query[start..end]
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn queue_poll_query_selects_only_real_auto_merge_fields() {
        // A field GitHub's schema does not expose makes the whole poll query
        // fail, and `queue_admission` runs it before any mutation — so a stale
        // selection breaks merge-queue admission for every queue-governed repo.
        // Catch that here rather than at merge time.
        let selection = auto_merge_request_selection(&queue_poll_query());
        assert!(
            !selection.is_empty(),
            "GraphQL forbids an empty selection set on an object"
        );
        for field in &selection {
            assert!(
                AUTO_MERGE_REQUEST_FIELDS.contains(&field.as_str()),
                "autoMergeRequest{{{field}}} is not a field of GitHub's AutoMergeRequest type; \
                 valid fields: {AUTO_MERGE_REQUEST_FIELDS:?}"
            );
        }
    }

    #[test]
    fn queue_poll_query_never_selects_auto_merge_request_id() {
        // `AutoMergeRequest` is a plain OBJECT implementing no interfaces, so it
        // is not a `Node` and has never had an `id`. Selecting one produced
        // `gh: Field 'id' doesn't exist on type 'AutoMergeRequest'`.
        assert!(
            !queue_poll_query().contains("autoMergeRequest{id}"),
            "autoMergeRequest has no id field"
        );
        assert!(!AUTO_MERGE_REQUEST_FIELDS.contains(&"id"));
    }

    #[test]
    fn queue_poll_query_keeps_the_fields_the_parsers_read() {
        // The poll response feeds `parse_pr_observation` and
        // `parse_queue_pages`; dropping any of these silently degrades the
        // queue state machine rather than failing loudly.
        let query = queue_poll_query();
        for required in [
            "headRefOid",
            "baseRefName",
            "merged",
            "autoMergeRequest{",
            "REMOVED_FROM_MERGE_QUEUE_EVENT",
            "mergeQueue(branch:$branch)",
            "hasNextPage",
            "endCursor",
        ] {
            assert!(query.contains(required), "poll query lost {required}");
        }
    }

    // ── malformed-GraphQL-query detector ────────────────────────────────

    #[test]
    fn detects_the_auto_merge_request_id_schema_error_verbatim() {
        // Exactly what `gh` printed on stderr when the poll query selected
        // `autoMergeRequest{id}`.
        assert!(is_graphql_malformed_query_error(
            "gh: Field 'id' doesn't exist on type 'AutoMergeRequest'"
        ));
    }

    #[test]
    fn classic_stack_inspection_preserves_only_graphql_rate_limit_fallback() {
        assert_eq!(
            allow_classic_rest_fallback(Err(crate::stacked_pr::StackInspectionError::query(
                "GraphQL: API rate limit already exceeded for user ID 123".to_owned()
            ))),
            Ok(())
        );
        assert_eq!(
            allow_classic_rest_fallback(Err(crate::stacked_pr::StackInspectionError::validation(
                "stack metadata was malformed".to_owned(),
            ),)),
            Err("stack metadata was malformed".to_owned())
        );
        let poisoned_policy = "protected-base stacked_pr_mode must be one of off, observe, or apply; got \"graphql rate limit\"";
        assert_eq!(
            allow_classic_rest_fallback(Err(crate::stacked_pr::StackInspectionError::validation(
                poisoned_policy.to_owned()
            ),)),
            Err(poisoned_policy.to_owned())
        );
    }

    #[test]
    fn detects_other_malformed_query_shapes() {
        for message in [
            "gh: Field 'mergeQueue' must have a selection of subfields",
            "gh: Field 'merged' must not have a selection since type 'Boolean' has no subfields",
            "gh: Variable $after is not defined by operation 'poll'",
            "gh: Parse error on '}' (RCURLY)",
            "Field 'headRefOid' does not exist on type 'PullRequest'",
        ] {
            assert!(
                is_graphql_malformed_query_error(message),
                "should classify as malformed: {message}"
            );
        }
    }

    #[test]
    fn does_not_classify_genuine_merge_rejections_as_malformed() {
        // These are real, PR-side blocks. Misclassifying them would suppress the
        // branch-protection guidance that is correct for them.
        for message in [
            "gh: Pull request is not mergeable",
            "gh: Required status check \"macos\" is expected.",
            "gh: Changes must be approved by a reviewer",
            "! The merge strategy for main is set by the merge queue",
            "gh: Resource not accessible by integration (mergePullRequest)",
            "HTTP 405: Base branch was modified. Review and try the merge again.",
        ] {
            assert!(
                !is_graphql_malformed_query_error(message),
                "should NOT classify as malformed: {message}"
            );
        }
    }

    // ── 405 base-branch-modified detector (issue #266) ──────────────────

    #[test]
    fn is_base_modified_405_matches_canonical_github_error_body() {
        let msg = "HTTP 405: Base branch was modified. Review and try the merge again.";
        assert!(is_base_modified_405(msg));
    }

    #[test]
    fn is_base_modified_405_is_case_insensitive() {
        let msg = "http 405: BASE BRANCH WAS MODIFIED";
        assert!(is_base_modified_405(msg));
    }

    #[test]
    fn is_base_modified_405_rejects_unrelated_405_errors() {
        // 405 on a different endpoint or with a different message must not match —
        // we only retry the merge for the specific base-modified case.
        assert!(!is_base_modified_405(
            "HTTP 405: Method Not Allowed (Required status check is pending)"
        ));
    }

    #[test]
    fn is_base_modified_405_rejects_base_modified_without_405_code() {
        // Defense: only retry when GitHub returned the 405 status, not on
        // arbitrary text containing the phrase.
        assert!(!is_base_modified_405("Base branch was modified."));
    }

    #[test]
    fn detects_graphql_merge_app_integration_block() {
        assert!(is_graphql_merge_integration_blocked(
            "GraphQL: Resource not accessible by integration (mergePullRequest)"
        ));
        assert!(!is_graphql_merge_integration_blocked(
            "GraphQL: Resource not accessible by integration (createPullRequest)"
        ));
        assert!(!is_graphql_merge_integration_blocked(
            "REST: Resource not accessible by integration (mergePullRequest)"
        ));
    }

    #[test]
    fn detects_exact_private_free_rules_entitlement() {
        assert!(evaluated_rules_unavailable_on_private_free_plan(
            "gh: Upgrade to GitHub Pro or make this repository public to enable this feature. (HTTP 403)"
        ));
        assert!(evaluated_rules_unavailable_on_private_free_plan(
            "Upgrade to GitHub Pro or make this repository public to enable this feature. (HTTP 403)"
        ));
    }

    #[test]
    fn private_free_rules_detector_rejects_other_auth_and_entitlement_errors() {
        assert!(!evaluated_rules_unavailable_on_private_free_plan(
            "gh: Resource not accessible by integration (HTTP 403)"
        ));
        assert!(!evaluated_rules_unavailable_on_private_free_plan(
            "gh: Upgrade to GitHub Pro or make this repository public to enable this feature. (HTTP 401)"
        ));
        assert!(!evaluated_rules_unavailable_on_private_free_plan(
            "gh: upgrade to github pro or make this repository public to enable this feature. (HTTP 403)"
        ));
        assert!(!evaluated_rules_unavailable_on_private_free_plan(
            "gh: Upgrade to GitHub Pro or make this repository public. (HTTP 403)"
        ));
        assert!(!evaluated_rules_unavailable_on_private_free_plan(
            "gh: Upgrade to GitHub Pro or make this repository public to enable this feature. (HTTP 403)\ngh: Resource not accessible by integration (HTTP 403)"
        ));
    }

    #[test]
    fn live_merge_queue_requires_explicit_null_before_classic_fallback() {
        assert!(
            live_merge_queue_present(&serde_json::json!({
                "data": {"repository": {"mergeQueue": {"id": "MQ_kwDO"}}}
            }))
            .expect("non-null queue")
        );
        assert!(
            !live_merge_queue_present(&serde_json::json!({
                "data": {"repository": {"mergeQueue": null}}
            }))
            .expect("explicit null queue")
        );
        assert!(
            live_merge_queue_present(&serde_json::json!({
                "data": {"repository": {}}
            }))
            .expect_err("missing queue authority must fail closed")
            .contains("omitted repository authority")
        );
        assert!(
            live_merge_queue_present(&serde_json::json!({
                "errors": [{"message": "partial failure"}],
                "data": {"repository": {"mergeQueue": null}}
            }))
            .expect_err("GraphQL errors plus null queue must fail closed")
            .contains("GraphQL errors")
        );
    }

    #[test]
    fn private_free_fallback_requires_authoritative_null_and_exact_rules_error() {
        let queue_null = serde_json::json!({
            "data": {"repository": {"mergeQueue": null}}
        });
        let exact_error = format!("gh: {PRIVATE_FREE_RULES_ENTITLEMENT} (HTTP 403)");
        assert_eq!(
            merge_queue_requirement_from_observations(&queue_null, Err(&exact_error)),
            Ok(MergeQueueRequirement::PrivateFreeClassicFallback)
        );

        let errors_and_null = serde_json::json!({
            "errors": [{"message": "partial failure"}],
            "data": {"repository": {"mergeQueue": null}}
        });
        assert!(
            merge_queue_requirement_from_observations(&errors_and_null, Err(&exact_error)).is_err()
        );

        let mixed_error =
            format!("{exact_error}\ngh: Resource not accessible by integration (HTTP 403)");
        assert!(merge_queue_requirement_from_observations(&queue_null, Err(&mixed_error)).is_err());

        let malformed_rules = serde_json::json!([
            [{"type": "merge_queue"}, {"parameters": {}}]
        ]);
        assert!(
            merge_queue_requirement_from_observations(&queue_null, Ok(&malformed_rules)).is_err()
        );
    }

    #[test]
    fn private_free_fallback_refuses_direct_merge() {
        let error = merge_queue_requirement_for_merge(
            MergeQueueRequirement::PrivateFreeClassicFallback,
            "owner/repo",
            "main",
        )
        .expect_err("governance ambiguity must never select direct merge");
        assert!(error.contains("refusing direct merge"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn repository_probe_refuses_private_free_rules_ambiguity_before_direct_merge() {
        let temp = tempfile::tempdir().expect("tempdir");
        // The auth layer intentionally rejects scripts as configured binaries.
        // Use the native Python interpreter as the binary and place its script
        // at argv[1] (`api`) in the test cwd, so this exercises the real
        // repository probe without weakening that production guard.
        std::fs::write(
            temp.path().join("api"),
            r#"import json, sys
args = " ".join(sys.argv[1:])
if "graphql" in args:
    print(json.dumps({"data": {"repository": {"mergeQueue": None}}}))
elif "rules/branches/main" in args:
    print("gh: Upgrade to GitHub Pro or make this repository public to enable this feature. (HTTP 403)", file=sys.stderr)
    raise SystemExit(1)
else:
    print(f"unexpected gh call: {args}", file=sys.stderr)
    raise SystemExit(3)
"#,
        )
        .expect("fake gh script");
        let config = crate::config::LoadedConfig {
            data: format!(
                "[github.auth]\nambient_gh_binary = {}\n",
                toml::Value::String("/usr/bin/python3".to_owned())
            )
            .parse::<toml::Table>()
            .expect("config TOML"),
            global_dir: temp.path().to_path_buf(),
            project_dir: None,
            local_dir: None,
            local_overlay_source: crate::config::LocalOverlaySource::None,
        };
        let client = GhClient::from_loaded_config(&config).expect("configured fake gh");
        let error = crate::gh::allow_bare_gh_for_test(|| {
            repository_requires_merge_queue(&client, temp.path(), "owner/repo", "main")
        })
        .expect_err("rules ambiguity must refuse the direct path");
        assert!(error.contains("refusing direct merge"), "{error}");
    }

    #[test]
    fn classic_and_rest_merge_commands_keep_server_side_head_guards() {
        let state = ShipState::new(
            30,
            "Generous-Corp/forge",
            "feature/x",
            "main",
            "b07b9f1ac9069484e2fa8fdb2319b134c69c3c56",
            "policy",
        );
        let mut classic = Command::new("gh");
        classic.args(classic_merge_args(&state, MergeMethod::Squash, true, false));
        let classic_args = classic
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            classic_args,
            vec![
                "pr",
                "merge",
                "30",
                "--repo",
                "Generous-Corp/forge",
                "--match-head-commit",
                "b07b9f1ac9069484e2fa8fdb2319b134c69c3c56",
                "--squash",
                "--delete-branch",
            ]
        );

        let mut rest = Command::new("gh");
        rest.args(rest_merge_args(
            "repos/Generous-Corp/forge/pulls/30/merge",
            &state.head_sha,
            MergeMethod::Squash,
        ));
        let rest_args = rest
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            rest_args,
            vec![
                "api",
                "-X",
                "PUT",
                "repos/Generous-Corp/forge/pulls/30/merge",
                "-f",
                "merge_method=squash",
                "-f",
                "sha=b07b9f1ac9069484e2fa8fdb2319b134c69c3c56",
            ]
        );
    }

    fn command_env(command: &Command, key: &str) -> Option<String> {
        command.get_envs().find_map(|(name, value)| {
            (name == key).then(|| value.map(|value| value.to_string_lossy().into_owned()))?
        })
    }

    /// A fake `gh` that answers the queue-arm guard's reads for PR 42 at
    /// `GATE_HEAD`, with `comments` as its comment list, and logs each call.
    #[cfg(unix)]
    fn review_gate_gh(dir: &Path, comments: &serde_json::Value) -> PathBuf {
        let node = serde_json::json!({
            "number": 42, "state": "OPEN", "headRefOid": GATE_HEAD, "baseRefName": "main",
            "isInMergeQueue": false, "mergeQueueEntry": null, "autoMergeRequest": null,
            "repository": {"nameWithOwner": "Generous-Corp/pulp"},
            "labels": {"totalCount": 0, "nodes": []},
            "timelineItems": {"pageInfo": {"hasPreviousPage": false}, "nodes": []},
        });
        let answers = serde_json::json!([
                    ["contents/.shipyard/config.toml",
                     {"text": "[auto_merge]\nreviewer_signers = [\"pulp-review\", \"infra-review2\"]\n"}],
                    ["/reviews", {"pages": [[]]}],
                    ["/comments", {"pages": [comments]}],
                    ["mergeQueue(branch", {"json": {"data": {"repository": {"mergeQueue": {"id": "MQ_1"}}}}}],
        ["BASE_REF_CHANGED_EVENT", {"json": {"data":{"repository":{"pullRequest":{"baseRefName":"main","timelineItems":{"filteredCount":0,"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}}],
        ["lastEditedAt", {"json": {"data": {"node": {"lastEditedAt": null}}}}],
                                ["node(id:", {"json": {"data": {"node": node}}}],
                    ["pullRequest(number", {"json": {"data": {"repository": {"pullRequest": node}}}}],
                    ["/pulls/42", {"json": {"number": 42, "base": {"ref": "main", "repo": {"default_branch": "main"}},
                        "head": {"sha": GATE_HEAD}, "user": {"login": "shipyard-local[bot]", "type": "Bot"}}}],
                ]);
        let table = dir.join("answers.json");
        std::fs::write(&table, answers.to_string()).expect("answers");
        let gh = dir.join("gh");
        crate::test_support::write_executable_script(
            &gh,
            &format!(
                r"#!/usr/bin/env python3
import json, sys
argv = ' '.join(sys.argv[1:])
open({calls:?}, 'a').write(argv + '\n')
for needle, answer in json.load(open({table:?})):
    if needle not in argv:
        continue
    if 'pages' in answer:
        sys.stdout.write(json.dumps(answer['pages'] if '--slurp' in sys.argv else answer['pages'][0]))
    elif 'text' in answer:
        sys.stdout.write(answer['text'])
    else:
        sys.stdout.write(json.dumps(answer['json']))
    sys.exit(0)
sys.stderr.write('unexpected gh call: ' + argv + '\n')
sys.exit(3)
",
                calls = dir.join("calls").display().to_string(),
                table = table.display().to_string(),
            ),
        );
        gh
    }

    #[cfg(unix)]
    const GATE_HEAD: &str = "b07b9f1ac9069484e2fa8fdb2319b134c69c3c56";

    /// `command`'s arguments and environment, run by `gh` instead.
    #[cfg(unix)]
    fn rehomed(command: &Command, gh: &Path) -> Command {
        let mut rehomed = Command::new(gh);
        rehomed.args(command.get_args());
        for (key, value) in command.get_envs() {
            match value {
                Some(value) => rehomed.env(key, value),
                None => rehomed.env_remove(key),
            };
        }
        rehomed
    }

    /// Run `gate_landing` on auto-merge's validated-head arm and on its
    /// classic merge, built by their real builders, with the guard live.
    #[cfg(unix)]
    fn gate_auto_merge_landings(comments: &serde_json::Value) -> [Result<(), String>; 2] {
        let temp = tempfile::tempdir().expect("temp");
        let gh = review_gate_gh(temp.path(), comments);
        let guards = temp.path().join("guards");
        std::fs::create_dir_all(&guards).expect("guards");
        let ledger = temp
            .path()
            .join("state")
            .join(crate::queue_arm_gate::ARMS_LEDGER);
        let client = GhClient::ambient();
        let arm = crate::gh::allow_bare_gh_for_test(|| {
            native_arm_command(&client, temp.path(), "PR_kw42", GATE_HEAD)
        })
        .expect("arm command");
        let state = ShipState::new(
            42,
            "Generous-Corp/pulp",
            "feature/x",
            "main",
            GATE_HEAD,
            "policy",
        );
        let mut classic = Command::new("gh");
        prepare_classic_merge(&mut classic, &state, MergeMethod::Merge, false, false)
            .expect("marked");
        crate::queue_arm_gate::tests_support::with_real_guard(&ledger, &guards, || {
            [
                gate_landing(&rehomed(&arm, &gh)),
                gate_landing(&rehomed(&classic, &gh)),
            ]
        })
    }

    /// Both of auto-merge's landings reach the queue-arm guard's review
    /// rule: without a verdict on the head each is refused, and with a signed
    /// exact-head APPROVE each passes.
    #[cfg(unix)]
    #[test]
    fn auto_merge_arm_and_classic_merge_are_refused_without_a_verdict() {
        for (path, result) in ["validated-head arm", "classic merge"]
            .into_iter()
            .zip(gate_auto_merge_landings(&serde_json::json!([])))
        {
            let error = result.expect_err(path);
            assert!(
                error.contains("no reviewer verdict names head b07b9f1ac906"),
                "{path}: {error}"
            );
        }
        let approved = serde_json::json!([{
            "id": 7, "user": {"login": "shipyard-local[bot]", "type": "Bot"},
            "author_association": "CONTRIBUTOR", "created_at": "2026-10-24T22:53:36Z",
            "updated_at": "2026-10-24T22:53:36Z", "node_id": "IC_7",
            "body": format!(
                "Reviewed.\nreviewer: pulp-review\n<!-- session: Daniels-Mac-Studio-m3/08fb81d8 -->\nverdict: APPROVE head:{GATE_HEAD}"
            ),
        }]);
        for (path, result) in ["validated-head arm", "classic merge"]
            .into_iter()
            .zip(gate_auto_merge_landings(&approved))
        {
            result.unwrap_or_else(|error| panic!("{path}: {error}"));
        }
    }

    #[test]
    fn queue_admission_arms_native_auto_merge_on_the_validated_head() {
        let client = GhClient::ambient();
        // Only inspected, never run.
        let command = crate::gh::allow_bare_gh_for_test(|| {
            native_arm_command(
                &client,
                Path::new("/tmp"),
                "PR_kw",
                "b07b9f1ac9069484e2fa8fdb2319b134c69c3c56",
            )
        })
        .expect("arm command");
        assert_eq!(
            command_env(&command, INTERNAL_QUEUE_MUTATION_ENV).as_deref(),
            Some("1"),
            "ghapp's queue-arm guard must recognise Shipyard's own arm"
        );
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let query = args
            .iter()
            .find(|arg| arg.starts_with("query="))
            .expect("query");
        assert!(query.contains("enablePullRequestAutoMerge"), "{query}");
        assert!(query.contains("mergeMethod:MERGE"), "{query}");
        assert!(query.contains("expectedHeadOid:$head"), "{query}");
        assert!(args.iter().any(|arg| arg == "prId=PR_kw"));
        assert!(
            args.iter()
                .any(|arg| arg == "head=b07b9f1ac9069484e2fa8fdb2319b134c69c3c56")
        );
    }

    #[test]
    fn no_merge_path_enqueues_a_pull_request_directly() {
        // Native auto-merge is the only queue admission. A direct enqueue
        // mutation reappearing in the ship/merge path would bypass it.
        let needle = concat!("enqueue", "PullRequest");
        let app = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/app");
        let mut sources = vec![
            app.join("auto_merge_cmd.rs"),
            app.join("ship_cmd.rs"),
            app.join("pr_cmd.rs"),
        ];
        let mut dirs = vec![app.join("ship_cmd"), app.join("auto_merge_cmd")];
        while let Some(dir) = dirs.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    sources.push(path);
                }
            }
        }
        // Control: the scan must have read real merge-path sources.
        assert!(sources.len() > 3, "{sources:?}");
        for path in &sources {
            let source = std::fs::read_to_string(path).expect("source");
            assert!(
                !source.contains(needle),
                "{} enqueues a pull request directly",
                path.display()
            );
        }
    }

    #[test]
    fn classic_merge_carries_the_internal_queue_mutation_marker() {
        let state = ShipState::new(
            30,
            "Generous-Corp/forge",
            "feature/x",
            "main",
            "b07b9f1ac9069484e2fa8fdb2319b134c69c3c56",
            "policy",
        );
        let mut command = Command::new("gh");
        prepare_classic_merge(&mut command, &state, MergeMethod::Merge, false, false)
            .expect("marked");
        assert_eq!(
            command_env(&command, INTERNAL_QUEUE_MUTATION_ENV).as_deref(),
            Some("1")
        );
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            args,
            classic_merge_args(&state, MergeMethod::Merge, false, false)
        );
    }

    #[test]
    fn classic_merge_can_delegate_branch_cleanup_without_losing_head_guard() {
        let state = ShipState::new(
            30,
            "Generous-Corp/forge",
            "feature/x",
            "main",
            "b07b9f1ac9069484e2fa8fdb2319b134c69c3c56",
            "policy",
        );
        let args = classic_merge_args(&state, MergeMethod::Squash, false, false);

        assert!(!args.iter().any(|arg| arg == "--delete-branch"));
        assert!(args.iter().any(|arg| arg == "--match-head-commit"));
        assert!(args.iter().any(|arg| arg == &state.head_sha));
    }

    #[test]
    fn confirmed_merge_preserves_cleanup_failure_but_enqueued_state_never_cleans() {
        let merged = cleanup_confirmed_merge(
            MergeDisposition::Merged {
                cleanup_warning: None,
            },
            true,
            || Err("lease mismatch".to_owned()),
        );
        assert_eq!(
            merged,
            MergeDisposition::Merged {
                cleanup_warning: Some("lease mismatch".to_owned()),
            }
        );

        let called = std::cell::Cell::new(false);
        let enqueued = cleanup_confirmed_merge(MergeDisposition::Enqueued, true, || {
            called.set(true);
            Ok(())
        });
        assert_eq!(enqueued, MergeDisposition::Enqueued);
        assert!(!called.get());
    }

    // ── short_sha helper ────────────────────────────────────────────────

    #[test]
    fn short_sha_truncates_full_sha_to_seven_chars() {
        let full = "deadbeefcafef00d1234567890abcdef12345678";
        assert_eq!(short_sha(full), "deadbee");
    }

    #[test]
    fn short_sha_returns_input_when_already_short() {
        assert_eq!(short_sha("abc"), "abc");
        assert_eq!(short_sha(""), "");
    }

    // ── superseded-SHA preflight helpers (#321) ─────────────────────────

    #[test]
    fn head_sha_from_value_reads_graphql_head_ref_oid() {
        let v = serde_json::json!({ "headRefOid": "a".repeat(40) });
        assert_eq!(head_sha_from_value(&v), Some("a".repeat(40)));
    }

    #[test]
    fn head_sha_from_value_reads_rest_head_sha() {
        // The production snapshot-less path hits `gh api .../pulls/:n`, which
        // returns the REST `{ "head": { "sha": ... } }` shape — not headRefOid.
        let v = serde_json::json!({ "head": { "sha": "b".repeat(40) } });
        assert_eq!(head_sha_from_value(&v), Some("b".repeat(40)));
    }

    #[test]
    fn head_sha_from_value_prefers_head_ref_oid_when_both_present() {
        let v = serde_json::json!({
            "headRefOid": "a".repeat(40),
            "head": { "sha": "b".repeat(40) },
        });
        assert_eq!(head_sha_from_value(&v), Some("a".repeat(40)));
    }

    #[test]
    fn head_sha_from_value_returns_none_for_empty_or_missing() {
        assert_eq!(head_sha_from_value(&serde_json::json!({})), None);
        assert_eq!(
            head_sha_from_value(&serde_json::json!({ "headRefOid": "" })),
            None
        );
        assert_eq!(
            head_sha_from_value(&serde_json::json!({ "head": { "sha": "" } })),
            None
        );
    }

    #[test]
    fn base_branch_from_value_reads_graphql_and_rest_shapes() {
        assert_eq!(
            base_branch_from_value(&serde_json::json!({ "baseRefName": "release" })),
            Some("release".to_owned())
        );
        assert_eq!(
            base_branch_from_value(&serde_json::json!({ "base": { "ref": "main" } })),
            Some("main".to_owned())
        );
        assert_eq!(base_branch_from_value(&serde_json::json!({})), None);
    }

    #[test]
    fn shas_match_full_identity_case_insensitive() {
        let sha = "deadbeefcafef00d1234567890abcdef12345678";
        assert!(shas_match(sha, sha));
        assert!(shas_match(sha, &sha.to_uppercase()));
    }

    #[test]
    fn shas_match_tolerates_surrounding_whitespace() {
        // A SHA captured from `git rev-parse` carries a trailing newline; the
        // preflight must not read that as a superseded head and block a valid
        // merge.
        let sha = "deadbeefcafef00d1234567890abcdef12345678";
        assert!(shas_match(sha, &format!("{sha}\n")));
        assert!(shas_match(&format!("  {sha}  "), sha));
    }

    #[test]
    fn shas_match_rejects_mismatch_short_and_empty() {
        let full = "deadbeefcafef00d1234567890abcdef12345678";
        assert!(!shas_match(
            full,
            "deadbeef0000000000000000000000000000beef"
        ));
        // Full equality, never a prefix test — a short SHA never satisfies a full one.
        assert!(!shas_match(full, "deadbee"));
        // Empty never matches: an unreadable head fails closed, not silently equal.
        assert!(!shas_match("", ""));
        assert!(!shas_match(full, ""));
        assert!(!shas_match("   ", full));
    }

    #[test]
    fn terminal_github_errors_include_auth_and_rate_limits() {
        assert!(terminal_github_error("HTTP 401: bad credentials"));
        assert!(terminal_github_error("HTTP 403: forbidden"));
        assert!(terminal_github_error(
            "GraphQL: Resource not accessible by integration"
        ));
        assert!(terminal_github_error("API rate limit exceeded"));
        assert!(!terminal_github_error(
            "HTTP 502: transient upstream failure"
        ));
        assert!(definitive_mutation_rejection(
            "GraphQL: pull request is not in the merge queue"
        ));
        assert!(definitive_mutation_rejection("request rejected (HTTP 422)"));
        assert!(!definitive_mutation_rejection(
            "request timed out (HTTP 408)"
        ));
        assert!(!definitive_mutation_rejection(
            "too many requests (HTTP 429)"
        ));
        assert!(!definitive_mutation_rejection(
            "connection reset after request body was sent"
        ));
    }

    #[test]
    fn enqueue_requirements_pending_never_swallows_terminal_auth_errors() {
        assert!(enqueue_requirements_pending(
            "Pull request is not mergeable because a required status check is pending"
        ));
        assert!(enqueue_requirements_pending(
            "Required approving review has not been submitted"
        ));
        assert!(!enqueue_requirements_pending(
            "HTTP 403: a required permission is missing"
        ));
        assert!(!enqueue_requirements_pending(
            "Resource not accessible by integration: review permission required"
        ));
        assert!(!enqueue_requirements_pending(
            "Pull request is not mergeable because it has conflicts"
        ));
        assert!(definitive_enqueue_rejection(
            "Pull request is not mergeable because a required status check is pending"
        ));
        assert!(definitive_enqueue_rejection("HTTP 403: forbidden"));
        assert!(!definitive_enqueue_rejection(
            "failed to enqueue merge-queue PR: operation timed out"
        ));
    }

    #[test]
    fn enqueue_requirements_pending_recognizes_no_required_checks_wording() {
        assert!(enqueue_requirements_pending(
            "no required checks reported on the main branch"
        ));
    }

    #[test]
    fn live_merge_target_validation_binds_head_and_base() {
        let state = ShipState::new(3, "owner/repo", "feature/x", "main", "validated", "policy");
        let mut info = PrHeadInfo {
            head_ref: "feature/x".to_owned(),
            head_repo: Some("owner/repo".to_owned()),
            sha: "validated".to_owned(),
            base_ref: "main".to_owned(),
            merged: false,
            merge_commit_sha: None,
            merged_at: None,
        };
        assert!(validate_live_merge_target_info(&info, &state, "test").is_ok());
        info.base_ref = "release".to_owned();
        assert!(
            validate_live_merge_target_info(&info, &state, "test")
                .expect_err("retarget must fail")
                .contains("retargeted")
        );
        info.base_ref = "main".to_owned();
        info.sha = "different".to_owned();
        assert!(
            validate_live_merge_target_info(&info, &state, "test")
                .expect_err("head drift must fail")
                .contains("superseded")
        );
    }

    #[test]
    fn terminal_removal_blocks_same_ship_but_not_new_validation() {
        let ship_created = chrono::DateTime::parse_from_rfc3339("2026-07-23T12:00:00Z")
            .expect("time")
            .with_timezone(&chrono::Utc);
        let mut state = ShipState::new(1, "owner/repo", "feature/x", "main", "abc", "policy");
        state.created_at = ship_created;
        state.updated_at = ship_created;
        state.merge_queue_attempt_started_at = Some(ship_created);
        assert!(removal_blocks_rearm(
            true,
            Some("failed_checks"),
            Some("2026-07-23T12:01:00Z"),
            &state,
        ));
        assert!(removal_blocks_rearm(
            true,
            Some("invalid_merge_commit"),
            Some("2026-07-23T12:01:00Z"),
            &state,
        ));
        assert!(!removal_blocks_rearm(
            true,
            Some("failed_checks"),
            Some("2026-07-23T11:59:00Z"),
            &state,
        ));
        assert!(removal_blocks_rearm(
            true,
            None,
            Some("2026-07-23T12:01:00Z"),
            &state,
        ));
        assert!(removal_blocks_rearm(
            true,
            Some("invalid_merge_commit"),
            Some("not-a-timestamp"),
            &state,
        ));
        assert!(removal_blocks_rearm(
            true,
            Some("failed_checks"),
            Some("not-a-timestamp"),
            &state,
        ));
        assert!(!removal_blocks_rearm(false, None, None, &state));

        state.merge_queue_observed_at = Some(
            chrono::DateTime::parse_from_rfc3339("2026-07-23T12:00:30Z")
                .expect("time")
                .with_timezone(&chrono::Utc),
        );
        assert!(!removal_blocks_rearm(
            true,
            Some("invalid_merge_commit"),
            Some("2026-07-23T12:01:00Z"),
            &state,
        ));
    }

    fn queue_fixture(name: &str) -> Value {
        let path = format!(
            "{}/tests/fixtures/github/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        serde_json::from_str(&std::fs::read_to_string(path).expect("fixture")).expect("json")
    }

    /// #8811's live capture: ejected for `failed_checks` at 04:12:51Z with
    /// head `e147f2d…` and no new head since, `reason` optionally replaced.
    fn ejected_8811(reason: &str) -> Value {
        let mut response = queue_fixture("pr_real_8811_same_head_ejected.json");
        let nodes = response
            .pointer_mut("/data/repository/pullRequest/timelineItems/nodes")
            .and_then(Value::as_array_mut)
            .expect("nodes");
        nodes.last_mut().expect("removal")["reason"] = Value::from(reason);
        response
    }

    const HEAD_8811: &str = "e147f2d09972babcc9977e82a46470e17f9de538";

    /// The admission poll's view of the same removal (`timelineItems(last:1)`).
    fn poll_observation(head: &str, reason: &str) -> crate::merge_queue::QueuePrObservation {
        crate::merge_queue::parse_pr_observation(&serde_json::json!({"data":{"repository":{
            "pullRequest":{"id":"PR_node","headRefOid":head,"baseRefName":"main",
                "merged":false,"autoMergeRequest":null,
                "timelineItems":{"nodes":[{"reason":reason,"createdAt":"2026-09-25T04:12:51Z"}]}},
            "mergeQueue":{"entries":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}}))
        .expect("observation")
    }

    /// A ship-state created after the removal, as a re-ship from another host
    /// or after the original state was archived would create it.
    fn fresh_state(head: &str) -> ShipState {
        let created = chrono::DateTime::parse_from_rfc3339("2026-09-25T05:00:00Z")
            .expect("time")
            .with_timezone(&chrono::Utc);
        let mut state = ShipState::new(8811, "Generous-Corp/pulp", "fix/x", "main", head, "p");
        state.created_at = created;
        state.updated_at = created;
        state
    }

    #[test]
    fn fresh_ship_state_cannot_re_enqueue_a_head_the_queue_ejected_for_failed_checks() {
        let state = fresh_state(HEAD_8811);
        let queue_state =
            crate::pr_queue_state::explain_pr_queue_state(&ejected_8811("failed_checks"));
        let error = admission_after_removal(
            &poll_observation(HEAD_8811, "failed_checks"),
            &queue_state,
            &state,
        )
        .expect_err("same head after failed_checks must be refused");
        assert!(error.contains("failed_checks"), "{error}");
        assert!(error.contains(HEAD_8811), "{error}");
        assert!(error.contains("no new head"), "{error}");
    }

    #[test]
    fn fresh_ship_state_admits_a_new_head_after_failed_checks() {
        let response = queue_fixture("pr_ejected_new_head.json");
        let queue_state = crate::pr_queue_state::explain_pr_queue_state(&response);
        let head = queue_state.head_oid.clone().expect("head");
        admission_after_removal(
            &poll_observation(&head, "manual"),
            &queue_state,
            &fresh_state(&head),
        )
        .expect("a new head is a different head");
    }

    #[test]
    fn fresh_ship_state_admits_same_head_after_non_cascading_removal() {
        for reason in ["invalid_merge_commit", "manual"] {
            let queue_state = crate::pr_queue_state::explain_pr_queue_state(&ejected_8811(reason));
            admission_after_removal(
                &poll_observation(HEAD_8811, reason),
                &queue_state,
                &fresh_state(HEAD_8811),
            )
            .unwrap_or_else(|error| panic!("{reason} must admit: {error}"));
        }
    }

    #[test]
    fn queue_state_update_preserves_newer_same_head_fields() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let mut local = ShipState::new(7, "owner/repo", "feature/x", "main", "abc", "policy");
        let attempt = chrono::Utc::now();
        local.merge_queue_attempt_started_at = Some(attempt);
        store.save(&local).expect("seed state");

        let mut current = local.clone();
        current
            .evidence_snapshot
            .insert("macos".to_owned(), "pass".to_owned());
        store.save(&current).expect("save concurrent evidence");

        update_queue_state_if_current(&store, &mut local, Some(attempt), |state| {
            state.merge_queue_observed_at = Some(attempt);
        })
        .expect("same-head update");

        assert_eq!(
            with_current_queue_state_locked(&store, &local, Some(attempt), || Ok("ran"))
                .expect("current state"),
            Some("ran")
        );
        assert_eq!(
            local.evidence_snapshot.get("macos").map(String::as_str),
            Some("pass")
        );
        assert_eq!(local.merge_queue_observed_at, Some(attempt));
    }

    #[test]
    fn queue_state_update_and_archive_refuse_newer_head() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let mut local = ShipState::new(8, "owner/repo", "feature/x", "main", "old", "policy");
        let attempt = chrono::Utc::now();
        local.merge_queue_attempt_started_at = Some(attempt);
        store.save(&local).expect("seed state");

        let mut newer = local.clone();
        newer.head_sha = "new".to_owned();
        newer.merge_queue_attempt_started_at = None;
        store.save(&newer).expect("save adopted head");

        assert!(update_queue_state_if_current(&store, &mut local, Some(attempt), |_| {}).is_err());
        assert_eq!(
            with_current_queue_state_locked(&store, &local, Some(attempt), || Ok("must not run"))
                .expect("newer head"),
            None
        );
        assert!(archive_queue_state_if_current(&store, &local, Some(attempt)).is_err());
        assert_eq!(
            store.get(8).expect("newer state remains active").head_sha,
            "new"
        );
    }

    #[test]
    fn queue_removal_must_follow_persisted_observation() {
        let attempt = chrono::DateTime::parse_from_rfc3339("2026-07-23T12:00:00Z")
            .expect("attempt")
            .with_timezone(&chrono::Utc);
        let observed = chrono::DateTime::parse_from_rfc3339("2026-07-23T12:00:30Z")
            .expect("observed")
            .with_timezone(&chrono::Utc);
        assert!(!removal_follows_queue_observation(
            Some("2026-07-23T12:00:20Z"),
            attempt,
            Some(observed),
        ));
        assert!(removal_follows_queue_observation(
            Some("2026-07-23T12:01:00Z"),
            attempt,
            Some(observed),
        ));
        assert!(!removal_follows_queue_observation(
            Some("2026-07-23T12:01:00Z"),
            attempt,
            None,
        ));
    }

    #[test]
    fn native_merge_authority_requires_enqueue_or_observation() {
        let mut state = ShipState::new(9, "owner/repo", "feature/x", "main", "abc", "policy");
        assert!(!owns_native_merge_authority(&state));
        assert!(!auto_merge_has_exact_head_proof(&state));
        state.merge_queue_attempt_started_at = Some(chrono::Utc::now());
        assert!(!owns_native_merge_authority(&state));
        assert!(!auto_merge_has_exact_head_proof(&state));
        state.merge_queue_enqueue_started_at = Some(chrono::Utc::now());
        assert!(owns_native_merge_authority(&state));
        assert!(!auto_merge_has_exact_head_proof(&state));
        state.merge_queue_enqueue_started_at = None;
        state.merge_queue_enqueue_succeeded_at = Some(chrono::Utc::now());
        assert!(owns_native_merge_authority(&state));
        assert!(auto_merge_has_exact_head_proof(&state));
        state.merge_queue_enqueue_succeeded_at = None;
        state.merge_queue_observed_at = Some(chrono::Utc::now());
        assert!(owns_native_merge_authority(&state));
    }

    #[test]
    fn manual_maintainer_merge_receipts_require_live_green_validation() {
        let mut state = ShipState::new(10, "owner/repo", "feature/x", "main", "abc", "policy");
        assert!(!can_emit_confirmed_merge_receipt(&state));

        state.merge_queue_attempt_started_at = Some(chrono::Utc::now());
        state.update_evidence("mac", "pass");
        assert!(can_emit_confirmed_merge_receipt(&state));

        state.abandoned = Some(crate::ship_state::AbandonRecord {
            reason: "test".to_owned(),
            evidence: "test".to_owned(),
            stalled_minutes: 1,
            job_id: None,
            abandoned_at: chrono::Utc::now(),
        });
        assert!(!can_emit_confirmed_merge_receipt(&state));
    }

    #[test]
    fn prior_queue_authority_requires_observed_recoverable_eviction_to_rearm() {
        let attempt = chrono::DateTime::parse_from_rfc3339("2026-07-23T12:00:00Z")
            .expect("attempt")
            .with_timezone(&chrono::Utc);
        let observed = chrono::DateTime::parse_from_rfc3339("2026-07-23T12:00:30Z")
            .expect("observed")
            .with_timezone(&chrono::Utc);
        let mut state = ShipState::new(9, "owner/repo", "feature/x", "main", "abc", "policy");
        assert!(queue_absence_allows_arm(false, None, None, &state));

        state.merge_queue_attempt_started_at = Some(attempt);
        state.merge_queue_observed_at = Some(observed);
        assert!(!queue_absence_allows_arm(false, None, None, &state));
        assert!(!queue_absence_allows_arm(
            true,
            Some("MANUAL"),
            Some("2026-07-23T12:01:00Z"),
            &state,
        ));
        assert!(!queue_absence_allows_arm(
            true,
            Some("INVALID_MERGE_COMMIT"),
            Some("2026-07-23T12:00:20Z"),
            &state,
        ));
        assert!(queue_absence_allows_arm(
            true,
            Some("INVALID_MERGE_COMMIT"),
            Some("2026-07-23T12:01:00Z"),
            &state,
        ));

        state.merge_queue_enqueue_started_at = Some(observed);
        assert!(!queue_absence_allows_arm(
            true,
            Some("INVALID_MERGE_COMMIT"),
            Some("2026-07-23T12:01:00Z"),
            &state,
        ));
    }

    #[test]
    fn repeated_queue_adoption_preserves_original_authority_times() {
        let first = chrono::DateTime::parse_from_rfc3339("2026-07-23T12:00:00Z")
            .expect("first")
            .with_timezone(&chrono::Utc);
        let later = chrono::DateTime::parse_from_rfc3339("2026-07-23T12:05:00Z")
            .expect("later")
            .with_timezone(&chrono::Utc);
        let mut state = ShipState::new(10, "owner/repo", "feature/x", "main", "abc", "policy");
        record_observed_queue_adoption(&mut state, first);
        record_observed_queue_adoption(&mut state, later);
        assert_eq!(state.merge_queue_attempt_started_at, Some(first));
        assert_eq!(state.merge_queue_observed_at, Some(first));
        assert_eq!(state.merge_queue_enqueue_succeeded_at, None);
    }

    #[test]
    fn pending_auto_merge_preserves_successful_enqueue_evidence() {
        let first = chrono::DateTime::parse_from_rfc3339("2026-07-23T12:00:00Z")
            .expect("first")
            .with_timezone(&chrono::Utc);
        let later = chrono::DateTime::parse_from_rfc3339("2026-07-23T12:05:00Z")
            .expect("later")
            .with_timezone(&chrono::Utc);
        let mut state = ShipState::new(11, "owner/repo", "feature/x", "main", "abc", "policy");
        state.merge_queue_attempt_started_at = Some(first);
        state.merge_queue_enqueue_succeeded_at = Some(first);
        record_pending_auto_merge(&mut state, later);
        assert_eq!(state.merge_queue_attempt_started_at, Some(first));
        assert_eq!(state.merge_queue_enqueue_succeeded_at, Some(first));

        let mut external = ShipState::new(12, "owner/repo", "feature/y", "main", "def", "policy");
        record_pending_auto_merge(&mut external, later);
        assert_eq!(external.merge_queue_attempt_started_at, Some(later));
        assert_eq!(external.merge_queue_enqueue_succeeded_at, None);
    }

    #[test]
    fn queue_enqueue_marker_brackets_mutation_and_preserves_uncertainty() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let mut state = ShipState::new(13, "owner/repo", "feature/x", "main", "abc", "policy");
        store.save(&state).expect("save state");

        let expected_attempt =
            mark_queue_enqueue_started(&store, &mut state).expect("persist pre-mutation marker");
        assert!(state.merge_queue_enqueue_started_at.is_some());
        assert!(
            store
                .get(state.pr)
                .expect("persisted state")
                .merge_queue_enqueue_started_at
                .is_some()
        );

        finish_queue_enqueue(&store, &mut state, expected_attempt, true)
            .expect("persist successful mutation");
        assert!(state.merge_queue_enqueue_started_at.is_none());
        assert!(state.merge_queue_attempt_started_at.is_some());
        assert!(state.merge_queue_enqueue_succeeded_at.is_some());

        let expected_attempt =
            mark_queue_enqueue_started(&store, &mut state).expect("persist retry marker");
        finish_queue_enqueue(&store, &mut state, expected_attempt, false)
            .expect("persist rejected mutation");
        assert!(state.merge_queue_enqueue_started_at.is_none());
        assert!(state.merge_queue_enqueue_succeeded_at.is_some());
    }

    #[test]
    fn queue_cursor_repetition_fails_closed() {
        let mut seen = BTreeSet::new();
        let page = serde_json::json!({
            "hasNextPage": true,
            "endCursor": "cursor-1",
        });
        assert_eq!(
            advance_queue_cursor(&page, &mut seen).expect("first cursor"),
            Some("cursor-1".to_owned())
        );
        assert!(advance_queue_cursor(&page, &mut seen).is_err());
        assert_eq!(
            advance_queue_cursor(
                &serde_json::json!({ "hasNextPage": false, "endCursor": null }),
                &mut seen,
            )
            .expect("last page"),
            None
        );
    }

    #[test]
    fn stale_ship_state_cannot_own_native_merge_authority_for_a_newer_head() {
        assert!(!native_merge_authority_owned_by_ship_state(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        ));
        assert!(native_merge_authority_owned_by_ship_state(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ));
    }

    #[test]
    fn branch_rule_path_segments_are_percent_encoded() {
        assert_eq!(encode_path_segment("main"), "main");
        assert_eq!(encode_path_segment("release/1.2"), "release%2F1.2");
        assert_eq!(encode_path_segment("topic name"), "topic%20name");
    }

    #[test]
    fn classic_direct_merge_refuses_bypass_and_unproven_non_bypass_identity() {
        let no_proof = require_proven_constrained_classic_merge_identity(false, 533)
            .expect_err("admin=false does not prove the credential lacks bypass authority");
        assert!(no_proof.contains("cannot prove"));
        assert!(no_proof.contains("native merge queue"));

        let bypass = require_proven_constrained_classic_merge_identity(true, 533)
            .expect_err("admin bypass must remain unavailable");
        assert!(bypass.contains("--admin"));
        assert!(bypass.contains("server-enforced merge policy"));
    }

    #[test]
    fn automatic_merge_refusal_has_stable_json_status_and_exit() {
        let mut output = Vec::new();
        let exit = render_auto_merge_outcome(
            AutoMergeOutcome::AutomaticMergeRefused {
                detail: "native queue or manual exact-head required".to_owned(),
            },
            533,
            true,
            &mut output,
        )
        .expect("render");
        assert_eq!(
            exit,
            ExitCode::from(super::super::SHIP_EXIT_AUTOMATIC_MERGE_REFUSED)
        );
        let json: Value = serde_json::from_slice(&output).expect("JSON");
        assert_eq!(
            json.pointer("/event"),
            Some(&Value::from("automatic-merge-refused"))
        );
        assert_eq!(json.pointer("/pr"), Some(&Value::from(533)));
    }

    #[cfg(unix)]
    #[test]
    fn custom_merge_hook_is_production_refused_and_isolated_only() {
        let temp = tempfile::tempdir().expect("tempdir");
        let hook = temp.path().join("merge-hook");
        let marker = temp.path().join("executed");
        crate::test_support::write_executable_script(
            &hook,
            &format!("#!/bin/sh\n/usr/bin/touch {}\n", marker.display()),
        );
        let store = ShipStateStore::new(temp.path().join("state")).expect("store");
        let mut state = ShipState::new(534, "owner/repo", "feature/x", "main", "abc", "policy");
        store.save(&state).expect("state");
        let lock = store.lock_pr_scoped(&state.repo, state.pr).expect("lock");

        let error = merge_pr(
            &store,
            &lock,
            temp.path(),
            &mut state,
            RuntimeMode::Shipyard,
            temp.path(),
            MergeMethod::Squash,
            false,
            false,
            Some(&hook),
            None,
        )
        .expect_err("production custom hook must refuse");
        assert!(is_automatic_merge_refusal(&error));
        assert!(
            !marker.exists(),
            "production refusal must precede hook execution"
        );

        let disposition = merge_pr(
            &store,
            &lock,
            temp.path(),
            &mut state,
            RuntimeMode::Isolated,
            temp.path(),
            MergeMethod::Squash,
            false,
            false,
            Some(&hook),
            None,
        )
        .expect("isolated test hook");
        assert!(matches!(disposition, MergeDisposition::Merged { .. }));
        assert!(
            marker.exists(),
            "isolated positive control must execute hook"
        );
    }

    #[test]
    fn synthetic_merge_result_is_production_refused_without_archiving() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("state")).expect("store");
        let mut state = ShipState::new(535, "owner/repo", "feature/x", "main", "abc", "policy");
        state.update_evidence("local", "pass");
        store.save(&state).expect("state");
        let snapshot = temp.path().join("pr.json");
        std::fs::write(
            &snapshot,
            r#"{"state":"OPEN","headRefOid":"abc","baseRefName":"main"}"#,
        )
        .expect("snapshot");
        let request = AutoMergeRequest {
            mode: RuntimeMode::Shipyard,
            global_dir: temp.path().join("global"),
            pr: state.pr,
            merge_method: MergeMethod::Squash,
            delete_branch: true,
            admin: false,
            pr_snapshot_file: Some(snapshot),
            merge_command: None,
            merge_result: Some(MergeResult::Success),
            expected_validation: Some(ValidatedShipIdentity::from(&state)),
        };
        assert!(matches!(
            execute_auto_merge(&store, temp.path(), &request).expect("merge phase"),
            AutoMergeOutcome::AutomaticMergeRefused { .. }
        ));
        assert!(store.get_scoped(&state.repo, state.pr).is_some());
        assert!(store.list_archived().is_empty());

        let isolated = AutoMergeRequest {
            mode: RuntimeMode::Isolated,
            ..request
        };
        assert!(matches!(
            execute_auto_merge(&store, temp.path(), &isolated).expect("isolated synthetic result"),
            AutoMergeOutcome::Merged { .. }
        ));
    }

    #[test]
    fn synthetic_hooks_production_refusal_precedes_state_and_pr_reads() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = ShipStateStore::new(temp.path().join("state")).expect("store");
        let snapshot = temp.path().join("pr.json");
        std::fs::write(&snapshot, r#"{"state":"OPEN"}"#).expect("snapshot");
        let request = AutoMergeRequest {
            mode: RuntimeMode::Shipyard,
            global_dir: temp.path().join("global"),
            pr: 536,
            merge_method: MergeMethod::Squash,
            delete_branch: false,
            admin: false,
            pr_snapshot_file: Some(snapshot),
            merge_command: None,
            merge_result: Some(MergeResult::Success),
            expected_validation: None,
        };

        assert!(matches!(
            execute_auto_merge(&store, temp.path(), &request).expect("production refusal"),
            AutoMergeOutcome::AutomaticMergeRefused { ref detail }
                if detail.contains("isolated test mode")
        ));
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)] // The isolated child fixture proves the real command boundary.
    fn classic_merge_command_refuses_before_any_merge_mutation() {
        fn includes_merge_mutation(calls: &str) -> bool {
            calls
                .lines()
                .any(|line| line.starts_with("pr merge ") || line.contains("/merge"))
        }

        const CHILD: &str = "SHIPYARD_CLASSIC_REFUSAL_TEST_CHILD";
        const LOG: &str = "SHIPYARD_CLASSIC_REFUSAL_TEST_LOG";
        let temp = tempfile::tempdir().expect("tempdir");
        if std::env::var_os(CHILD).is_none() {
            let fake = temp.path().join("gh");
            let log = temp.path().join("gh.log");
            let script = format!(
                r#"
echo "$@" >> {log}
if [ "$1 $2" = "pr view" ]; then
  echo '{{"headRefOid":"{head}","baseRefName":"main"}}'
  exit 0
fi
if [ "$1 $2" = "api repos/owner/repo/pulls/533" ]; then
  echo '{{"merged":false,"state":"open","head":{{"sha":"{head}","ref":"feature/direct"}},"base":{{"ref":"main"}}}}'
  exit 0
fi
if [ "$1 $2" = "api graphql" ]; then
  echo '{{"data":{{"repository":{{"mergeQueue":null}}}}}}'
  exit 0
fi
if [ "$1 $2" = "api --paginate" ]; then
  echo '[[]]'
  exit 0
fi
echo "unexpected gh mutation: $@" >&2
exit 91
"#,
                log = log.display(),
                head = "a".repeat(40),
            );
            crate::test_support::write_executable_script(&fake, &format!("#!/bin/sh\n{script}\n"));
            let path = format!(
                "{}:{}",
                temp.path().display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "app::auto_merge_cmd::tests::classic_merge_command_refuses_before_any_merge_mutation",
                    "--exact",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env(LOG, &log)
                .env("PATH", path)
                .output()
                .expect("isolated child test");
            assert!(
                output.status.success(),
                "child failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let log = std::path::PathBuf::from(std::env::var_os(LOG).expect("child log path"));
        // Untracked local overlay: a tracked layer may not set github.auth.
        let project = temp.path().join(".shipyard.local");
        std::fs::create_dir_all(&project).expect("project config dir");
        std::fs::write(
            project.join("config.toml"),
            "[github.auth]\nsource = \"command\"\ntoken_command = [\"/bin/echo\", \"ghs_test\"]\n",
        )
        .expect("project auth config");

        let store = ShipStateStore::new(temp.path().join("state")).expect("store");
        let mut state = ShipState::new(
            533,
            "owner/repo",
            "feature/direct",
            "main",
            "a".repeat(40),
            "policy",
        );
        state.update_evidence("local", "pass");
        store.save(&state).expect("state");
        let snapshot = temp.path().join("pr.json");
        std::fs::write(
            &snapshot,
            format!(
                r#"{{"state":"OPEN","headRefOid":"{}","baseRefName":"main"}}"#,
                "a".repeat(40)
            ),
        )
        .expect("snapshot");
        let request = AutoMergeRequest {
            mode: RuntimeMode::Shipyard,
            global_dir: temp.path().join("global"),
            pr: state.pr,
            merge_method: MergeMethod::Squash,
            delete_branch: true,
            admin: false,
            pr_snapshot_file: Some(snapshot),
            merge_command: None,
            merge_result: None,
            expected_validation: Some(ValidatedShipIdentity::from(&state)),
        };
        for _ in 0..2 {
            // This child's PATH starts with the fixture directory, so the
            // `gh` it resolves is the fixture's.
            let outcome = crate::gh::allow_bare_gh_for_test(|| {
                execute_auto_merge(&store, temp.path(), &request)
            })
            .expect("merge phase");
            assert!(matches!(
                outcome,
                AutoMergeOutcome::AutomaticMergeRefused { ref detail }
                    if detail.contains("automatic classic direct merge")
            ));
            assert!(store.get_scoped(&state.repo, state.pr).is_some());
        }
        let calls = std::fs::read_to_string(log).expect("gh call log");
        assert!(
            calls
                .lines()
                .any(|line| line.starts_with("api repos/owner/repo/pulls/533")),
            "fixture did not complete exact PR identity reads:\n{calls}"
        );
        assert!(
            calls.lines().any(|line| line.starts_with("api graphql ")),
            "fixture did not inspect the live merge queue:\n{calls}"
        );
        assert!(
            calls
                .lines()
                .any(|line| line.starts_with("api --paginate ")),
            "fixture did not reach the classic/null-queue path:\n{calls}"
        );
        assert!(
            !includes_merge_mutation(&calls),
            "mutation observed:\n{calls}"
        );
        assert!(
            includes_merge_mutation("pr merge 533 --repo owner/repo\n"),
            "negative control must detect a classic merge mutation"
        );
        assert!(
            includes_merge_mutation("api -X PUT repos/owner/repo/pulls/533/merge\n"),
            "negative control must detect a REST merge mutation"
        );
    }

    /// A scripted `gh` for the validated-arm approval check: answers the policy
    /// read, the queue timeline, reviews and comments, and records every call.
    fn approval_gh<'a>(
        policy: Result<&'a str, &'a str>,
        reviews: &'a str,
        calls: &'a std::cell::RefCell<Vec<String>>,
    ) -> impl Fn(&[String]) -> Result<String, String> + 'a {
        move |args: &[String]| {
            let joined = args.join(" ");
            calls.borrow_mut().push(joined.clone());
            if joined.contains("contents/.shipyard/config.toml?ref=main") {
                return policy.map(str::to_owned).map_err(str::to_owned);
            }
            if joined.contains("BASE_REF_CHANGED_EVENT") {
                return Ok(crate::head_approval::base_change::NO_BASE_CHANGES.to_owned());
            }
            if joined.contains("isInMergeQueue") {
                return Ok(crate::head_approval::tests::pr_9438_queue(
                    crate::head_approval::tests::PR_9438_HEADS[6],
                )
                .to_string());
            }
            if joined.contains("pulls/9438/reviews") {
                return Ok(reviews.to_owned());
            }
            if joined.contains("issues/9438/comments") {
                return Ok(String::new());
            }
            if joined.contains("pulls/9438 --jq .user.login") {
                return Ok("shipyard-local[bot]\n".to_owned());
            }
            Err(format!("unscripted gh call: {joined}"))
        }
    }

    fn validated_9438() -> ShipState {
        ShipState::new(
            9438,
            "Generous-Corp/pulp",
            "feat/lane-reuse-record",
            "main",
            crate::head_approval::tests::PR_9438_HEADS[6],
            "policy",
        )
    }

    const REQUIRES_APPROVAL: &str =
        "[auto_merge]\narm_requires_head_approval = true\nreviewer_identities = [\"someone\"]\n";

    /// Validation proves a head builds, not that anyone chose to land it: with
    /// the policy on, a validated but unapproved head is not armed.
    #[test]
    fn a_validated_head_without_approval_is_not_armed() {
        let calls = std::cell::RefCell::new(Vec::new());
        let gh = approval_gh(Ok(REQUIRES_APPROVAL), "", &calls);
        let error = head_approval_verdict(&gh, &validated_9438()).expect_err("refused");
        assert!(error.contains("carries no approval"), "{error}");
    }

    /// Control on the same instrument: an approving review of the validated
    /// head lets the arm proceed.
    #[test]
    fn a_validated_head_with_an_approving_review_is_armed() {
        let calls = std::cell::RefCell::new(Vec::new());
        let review = format!(
            r#"{{"login":"someone","type":"User","at":"2026-10-04T04:50:00Z","state":"APPROVED","commit_id":"{}"}}"#,
            crate::head_approval::tests::PR_9438_HEADS[6]
        );
        let gh = approval_gh(Ok(REQUIRES_APPROVAL), &review, &calls);
        assert_eq!(head_approval_verdict(&gh, &validated_9438()), Ok(()));
    }

    /// A repository without the policy pays the config reads (approval, then
    /// tier) and is never refused.
    #[test]
    fn a_repository_without_the_policy_reads_nothing_else() {
        let calls = std::cell::RefCell::new(Vec::new());
        let gh = approval_gh(Err("gh: Not Found (HTTP 404)"), "", &calls);
        let mut state = validated_9438();
        state.repo = "someone/else".to_owned();
        assert_eq!(head_approval_verdict(&gh, &state), Ok(()));
        assert_eq!(calls.borrow().len(), 2, "{:?}", calls.borrow());
        assert!(
            calls
                .borrow()
                .iter()
                .all(|call| call.contains("contents/.shipyard/config.toml")),
            "{:?}",
            calls.borrow()
        );
    }

    /// Every validated arm and the classic merge go through
    /// [`head_approval_verdict`], so a tiered check that ran only its
    /// deferred lane refuses them all, even where approval is not required.
    #[test]
    fn a_validated_head_whose_tiered_check_is_deferred_is_not_armed() {
        let state = ShipState::new(
            42,
            "owner/repo",
            "feature",
            "main",
            "a".repeat(40),
            "policy",
        );
        let summary = serde_json::json!({
            "schema": "shipyard-test-tier/v1", "check": "macos", "tier": "deferred",
            "run_id": 700, "run_attempt": 1, "trigger": "pull_request", "actor": "author", "full_lane_workflow": "build.yml"})
        .to_string();
        let listing = serde_json::json!([{"total_count": 2, "check_runs": [
            {"id": 9, "name": "macos", "status": "completed", "app": {"slug": "github-actions"}},
            {"id": 750, "name": "shipyard-test-tier/macos", "status": "completed",
             "app": {"slug": "pulp-tier-records"}, "output": {"summary": summary}}]}])
        .to_string();
        let gh = |args: &[String]| -> Result<String, String> {
            let joined = args.join(" ");
            if joined.contains("contents/.shipyard/config.toml") {
                return Ok("[queue]\ntiered_required_checks = [\"macos\"]\ntier_record_app = \"pulp-tier-records\"\n".to_owned());
            }
            if joined.contains("/check-runs?per_page=100") {
                return Ok(listing.clone());
            }
            if joined.contains("actions/jobs/9") {
                return Ok(r#"{"id":9,"run_id":700,"run_attempt":1}"#.to_owned());
            }
            Err(format!("unscripted gh call: {joined}"))
        };
        let error = head_approval_verdict(&gh, &state).expect_err("refused");
        assert!(
            error.contains("dispatch `build.yml` with `pr_number=42` as the fleet App and wait for the full lane"),
            "{error}"
        );
    }

    /// A repository on the review-by-default list needs no config to refuse
    /// a validated head nobody approved, and says which marker it needs.
    #[test]
    fn a_listed_repository_without_a_config_refuses_an_unapproved_head() {
        let calls = std::cell::RefCell::new(Vec::new());
        let gh = approval_gh(Err("gh: Not Found (HTTP 404)"), "", &calls);
        let error = crate::head_approval::with_host_review_default(true, || {
            head_approval_verdict(&gh, &validated_9438())
        })
        .expect_err("refused");
        let head = crate::head_approval::tests::PR_9438_HEADS[6];
        assert!(
            error.contains(&format!("`verdict: APPROVE head:{head}`")),
            "{error}"
        );
        assert!(
            calls
                .borrow()
                .iter()
                .any(|call| call.contains("pulls/9438 --jq .user.login")),
            "{:?}",
            calls.borrow()
        );
    }

    #[test]
    fn an_unreadable_policy_refuses_the_validated_arm() {
        let calls = std::cell::RefCell::new(Vec::new());
        let gh = approval_gh(Err("HTTP 502: Bad Gateway"), "", &calls);
        let error = head_approval_verdict(&gh, &validated_9438()).expect_err("refused");
        assert!(error.contains("refusing to arm blind"), "{error}");
    }

    /// Every validated arm and the classic merge go through the approval
    /// check before the mutation: the initial admission, both re-enqueue
    /// paths, and the direct merge a queue-less repository lands with.
    #[test]
    fn every_validated_arm_checks_head_approval_first() {
        let source = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/app/auto_merge_cmd.rs"),
        )
        .expect("auto merge source");
        let body = &source[..source.find("\n#[cfg(test)]").expect("tests marker")];
        let checks = body.matches("require_head_approval(").count();
        let arms = body.matches("arm_native_queue(").count();
        // One definition of each; every remaining call site is paired.
        assert_eq!(
            arms - 1,
            3,
            "arm sites changed; pair each with an approval check"
        );
        let classic = body.matches("prepare_classic_merge(").count();
        assert_eq!(classic - 1, 1, "classic merge sites changed");
        assert_eq!(checks - 1, arms - 1 + classic - 1);
        let classic_branch = &body[body
            .find("require_proven_constrained_classic_merge_identity(admin, state.pr)?;")
            .expect("classic branch")..];
        assert!(
            classic_branch
                .find("require_head_approval(")
                .expect("check")
                < classic_branch
                    .find("prepare_classic_merge(")
                    .expect("merge")
        );
        let admission = &body[body
            .find("QueueAdmission::Arm { pr_id } => {")
            .expect("arm branch")..];
        assert!(
            admission.find("require_head_approval(").expect("check")
                < admission.find("arm_native_queue(").expect("arm")
        );
    }
}
