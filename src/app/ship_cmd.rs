use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde_json::Value;

use super::daemon_cmd::ensure_execution_daemon;
#[cfg(not(test))]
use super::merge_steward_cmd::steward_handoff_command;
use super::{
    CliFailure, SHIP_EXIT_AUTOMATIC_MERGE_REFUSED, SHIP_EXIT_MERGE_CLIENT_DEFECT,
    SHIP_EXIT_VALIDATION_STATE_MISSING,
    auto_merge_cmd::{
        AutoMergeOutcome, AutoMergeRequest, execute_auto_merge, is_graphql_malformed_query_error,
        supervise_merge_queue,
    },
    cli::{MergeMethod, MergeResult},
    merge_steward_cmd::{StewardHandoffArgs, steward_handoff_transfer_report},
    wait_cmd::parse_github_repo_slug,
};
use crate::auto_rescue::{
    WedgeClass, WedgeInputs, classify_wedge, sha_matches, validated_green_contexts,
};
use crate::config::LoadedConfig;
use crate::diagnostics::{
    FailureDiagnostics, FailureKind, GhDiagnosticsFetcher, fetch_failed_job_diagnostics,
    select_parser,
};
use crate::evidence::EvidenceStore;
use crate::executor::dispatch::{
    ExecutorDispatcher, ResolvedTarget, opt_in_target_names, resolve_targets,
};
use crate::governance::{GovernanceGh, put_branch_protection, resolve_branch_rules};
use crate::identity::RuntimeMode;
use crate::job::{Job, Priority, TargetResult, TargetStatus, ValidationMode};
use crate::lane_policy::{LanePolicy, resolve_lane_policy};
use crate::output::write_json_envelope;
use crate::paths::RuntimePaths;
use crate::pr::{PrInfo, create_pr, find_pr_for_branch, get_pr_checkout_status};
use crate::pr_text::{compose_pr_body_with_policy, compose_pr_title};
use crate::preflight::{
    EXIT_BACKEND_UNREACHABLE, EXIT_FLEET_EPOCH_DRIFT, EXIT_HOST_UNHEALTHY, EXIT_LANE_UNSERVED,
    EXIT_TRIGGER_UNREACHABLE, ShipPreflightError, ShipPreflightOptions,
    collect_ship_preflight_with_options,
};
use crate::prepared_state::PreparedStateStore;
use crate::queue::Queue;
use crate::reconcile::fetch_head_and_status_check_rollup_with_cwd;
use crate::ship::{
    ShipExecutionRequest, ShipStores, drain_or_wait_ship, submit_ship, submit_ship_daemon,
    validate_ship_state_for_submission,
};
use crate::ship_state::{ShipState, ShipStateStore};
use crate::warm_pool::{WarmPool, default_pool_path};
use crate::writer_domain_lease::{LeasedStderr, acquire_for_protected_stdio};

// A CLI argument bag: one bool per user-facing flag is the shape the
// command line already has, and grouping them into sub-structs would
// only move the flags further from the flags they mirror.
#[allow(clippy::struct_excessive_bools)]
pub(super) struct ShipCommandArgs {
    pub(super) pr: Option<u64>,
    pub(super) base: String,
    pub(super) auto_create_base: Option<bool>,
    pub(super) no_warm: bool,
    pub(super) resume_from: Option<String>,
    pub(super) merge_command: Option<PathBuf>,
    pub(super) merge_result: Option<MergeResult>,
    pub(super) gh_command: Option<PathBuf>,
    /// Test hook: bypass `gh pr view` for archived-PR checks in the
    /// auto-merge handoff. Mirrors `auto-merge --pr-snapshot-file`. See
    /// Shipyard issue #296 for the failure mode this guards against.
    pub(super) pr_snapshot_file: Option<PathBuf>,
    pub(super) allow_unreachable_targets: bool,
    /// Proceed even when this host has not converged to the declared fleet epoch.
    pub(super) allow_fleet_epoch_drift: bool,
    /// Runner labels whose unserved verdict the operator waived.
    pub(super) allow_unserved_lanes: Vec<String>,
    /// Workflow paths whose trigger fault the operator waived.
    pub(super) allow_unreachable_triggers: Vec<String>,
    /// Skip the landability gate for this invocation.
    pub(super) skip_landability: bool,
    pub(super) skip_targets: Vec<String>,
    /// Opt-in targets (`default = false`) to validate in addition to the
    /// default set.
    pub(super) targets: Vec<String>,
    /// Adopt the current head SHA when recorded ship-state drifted (amend /
    /// force-push), clearing prior evidence so the new head re-validates
    /// instead of dead-ending on `ShaDrift`. See Shipyard #346.
    pub(super) adopt_head: bool,
    pub(super) steward_handoff: Option<ShipStewardHandoff>,
    /// Run configured PR provenance before any durable steward receipt or
    /// validation dispatch. Enabled by `shipyard pr`, never by an explicit
    /// `ship --pr` recovery that lacks the submitting session's context.
    pub(super) invocation: ShipInvocation,
    pub(super) foreground: bool,
    /// Arm GitHub-native auto-merge once the pull request is known, so a green
    /// pull request cannot sit unqueued because nothing armed it. `--no-arm`
    /// clears it. Every arm passes the queue-arm guard's review rule.
    pub(super) arm_auto_merge: super::cli::ArmRequest,
    /// Skip the post-validation merge phase, which arms or enqueues
    /// (`--no-arm`, via [`super::cli::ArmRequest::leaves_unarmed`]).
    pub(super) leave_unarmed: bool,
    /// The whole body of a pull request this command opens (`shipyard pr --body`).
    /// `None` composes it from the branch's commits.
    pub(super) body: Option<String>,
    /// Text (or `@file` contents) added to the pull request body once, after
    /// the attribution line and before the provenance block.
    pub(super) body_append: Option<String>,
    /// `shipyard pr --stacked-on <n>`: label the pull request `stacked:<n>`
    /// once it is known. `None` for every other path.
    pub(super) stacked_on: Option<u64>,
    /// `shipyard pr --not-stacked`: skip the explicit-stack declaration check
    /// once the carried-commit approval guard has passed.
    pub(super) not_stacked: bool,
    /// The "what happens next" block `shipyard pr` printed for this pull
    /// request, carried so every output path (queued, delegated, final) shows
    /// it. `None` for `ship`.
    pub(super) next_steps: Option<crate::pr_next_steps::NextSteps>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ShipInvocation {
    Direct,
    PrCommand {
        refuse_no_patch: bool,
        refuse_oversize: bool,
    },
}

pub(super) struct ShipStewardHandoff {
    pub(super) workstream_id: Option<String>,
    pub(super) context_url: Option<String>,
}

pub(super) mod changed_surface_execution;
pub(super) mod executable_reuse_plan;
mod fast_forward;
mod metadata_authority;
mod prepush_changed_surface;
mod provenance;
mod read_audit;
mod size_preflight;
#[cfg(all(test, unix))]
mod size_preflight_tests;
use changed_surface_execution::{ProductionCanaryEnvironment, apply_changed_surface_execution};
use provenance::{AppliedStewardHandoff, apply_requested_steward_handoff, run_pr_provenance_hook};

/// The command one same-base canary pass runs: the configured stage under
/// `/bin/sh`, told where to write its result, whether to compare the keyed
/// selection against a full run, and, for the full pass, where to write its
/// reuse record. A pass that is not comparing carries no comparison flag at
/// all, so an inherited value cannot turn it into a comparison.
fn changed_surface_stage_command(
    command: &str,
    cwd: &Path,
    result_dir: &Path,
    compare_full: bool,
    record_dir: Option<&Path>,
) -> std::process::Command {
    let mut child = std::process::Command::new("/bin/sh");
    child.arg("-c").arg(command).current_dir(cwd);
    crate::queue_arm_gate::strip_queue_authority(&mut child);
    child.env("SHIPYARD_CHANGED_SURFACE_RESULT_DIR", result_dir);
    if compare_full {
        child.env("SHIPYARD_CHANGED_SURFACE_COMPARE_FULL", "1");
    } else {
        child.env_remove("SHIPYARD_CHANGED_SURFACE_COMPARE_FULL");
    }
    match record_dir {
        Some(record_dir) => child.env(crate::reuse_record_store::RECORD_DIR_ENV, record_dir),
        None => child.env_remove(crate::reuse_record_store::RECORD_DIR_ENV),
    };
    child
}

#[allow(clippy::too_many_lines)]
pub(super) fn ship_command<W: Write>(
    args: ShipCommandArgs,
    config: &LoadedConfig,
    cwd: &Path,
    runtime_paths: &RuntimePaths,
    json_mode: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let daemon_owned = !args.foreground && cfg!(unix);
    let branch = git_required(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    // Capture the remote lease before local preflight and gates. The final
    // push must still name this exact head, otherwise a second repair lane can
    // spend the same merge work and race a first lane's push.
    let expected_remote_head = origin_branch_sha(cwd, &branch).unwrap_or_else(|_| "0".repeat(40));
    let sha = git_required(cwd, &["rev-parse", "HEAD"])?;
    let repo = git_repo_slug(cwd).unwrap_or_default();
    let checkout = CheckoutIdentity {
        repo: &repo,
        branch: &branch,
        head: &sha,
    };
    let size_preflight = size_preflight::check(&args, config, cwd, checkout, json_mode, stdout)?;
    let commit_subject = git_optional(cwd, &["log", "-1", "--format=%s", &sha]).unwrap_or_default();
    let defer_native_preflight = match crate::metadata_authority::trusted_policy(config, &repo) {
        Ok(policy) => policy.is_some(),
        Err(error) => {
            let _ = crate::writer_domain_lease::write_stderr(format_args!(
                "warning: metadata authority policy unavailable; preserving ordinary full validation: {error}"
            ));
            false
        }
    };
    let preflight_dispatcher = ExecutorDispatcher::new(None);
    let (mut targets, skipped_targets) = prepare_ship_targets(
        config,
        cwd,
        runtime_paths,
        &preflight_dispatcher,
        &args,
        json_mode,
        stdout,
        !defer_native_preflight,
    )?;
    let deferred = targets.is_empty() && !skipped_targets.is_empty();
    if !deferred {
        validate_daemon_ship_submission(
            daemon_owned,
            args.merge_command.is_some()
                || args.merge_result.is_some()
                || args.pr_snapshot_file.is_some(),
            config.get_str("github.auth.source"),
        )?;
    }
    if should_auto_create_base(&args.base, args.auto_create_base)
        && let Some(start) = size_preflight.prospective_start()
    {
        maybe_auto_create_base_branch(cwd, &args.base, start, config, args.gh_command.as_deref());
    }
    let lane_policy = resolve_lane_policy(config, cwd);
    let prepush_enabled = args.pr.is_none() && prepush_changed_surface::shadow_enabled(config)?;
    // The shadow plans and runs nothing, so it chooses its selector policy
    // from every declared target, opt-in ones included. Restricting it to the
    // selected set would silence the planner on a repository whose only
    // policy-bearing target is opt-in.
    let declared_targets = if prepush_enabled {
        prepush_policy_targets(config)?
    } else {
        Vec::new()
    };
    let prepush_base = prepush_enabled.then(|| size_preflight.base(&args));
    let mut prospective_push = if prepush_enabled {
        prepush_base.map_or(Ok(None), |base| {
            prepush_changed_surface::prepare(
                config,
                cwd,
                &runtime_paths.state_dir,
                &repo,
                base,
                &branch,
                &declared_targets,
            )
        })?
    } else {
        None
    };
    let mut prepush_shadow = match (&prospective_push, prepush_enabled) {
        (Some(push), _) => PrepushShadow::Planned {
            target: push.target().to_owned(),
            receipt_digest: push.receipt_digest().to_owned(),
        },
        (None, true) => PrepushShadow::Declined,
        (None, false) => PrepushShadow::Disabled,
    };
    let verified_context = size_preflight.verify(config, &args, cwd, checkout)?;
    let mut patch_check = None;
    let pr_context = resolve_pr_context(
        config,
        &args,
        cwd,
        CheckoutIdentity {
            repo: &repo,
            branch: &branch,
            head: &sha,
        },
        &expected_remote_head,
        (prospective_push.as_mut(), verified_context),
        || {
            // The head the carried-commit guard approved, when it ran.
            let mut guarded_head: Option<String> = None;
            if let ShipInvocation::PrCommand {
                refuse_no_patch,
                refuse_oversize,
            } = args.invocation
            {
                let actions = crate::cloud::GitHubActions::from_loaded_config(cwd, config);
                #[cfg(all(test, unix))]
                let actions = match args.gh_command.as_deref() {
                    Some(stub) => crate::cloud::GitHubActions::hermetic_for_tests(cwd, stub),
                    None => actions,
                };
                let pushed_head = origin_branch_sha(cwd, &branch).map_err(|error| {
                    CliFailure::new(
                        1,
                        format!("branch {branch} was already pushed, but could not confirm origin/{branch}: {error}"),
                    )
                })?;
                let mut warn = |warning: &str| {
                    if json_mode {
                        let _ = crate::writer_domain_lease::write_stderr(format_args!("{warning}"));
                    } else if let Ok(_lease) = acquire_for_protected_stdio() {
                        let _ = writeln!(stdout, "{warning}");
                    }
                };
                if pushed_head != sha {
                    warn(&format!(
                        "warning: origin/{branch} resolves to {pushed_head}; checking per-file patches at that head instead of the preflight head {sha}."
                    ));
                }
                let check = super::pr_cmd::check_pr_patches(
                    &repo,
                    &args.base,
                    &pushed_head,
                    |gh_args| actions.run_gh(gh_args).map_err(|error| error.to_string()),
                    warn,
                );
                let refusal = if refuse_oversize && !check.oversize.is_empty() {
                    Some((
                        "refused-oversize",
                        "--refuse-oversize: The PR exceeds a fleet reviewer limit. Split it into changes under about 2,500 changed lines each and within the file limit. No pull request was created.",
                    ))
                } else if refuse_oversize && !check.size_check_complete {
                    Some((
                        "refused-oversize-unverified",
                        "--refuse-oversize: GitHub Compare did not return complete line and file counts, so the reviewer limits could not be verified. No pull request was created.",
                    ))
                } else if refuse_no_patch && !check.no_patch_files.is_empty() {
                    Some((
                        "refused-no-patch",
                        "--refuse-no-patch: GitHub withheld required per-file patches. No pull request was created.",
                    ))
                } else {
                    None
                };
                patch_check = Some([
                    ("no_patch_files", Value::Array(check.no_patch_files)),
                    (
                        "no_patch_check_complete",
                        Value::Bool(check.no_patch_check_complete),
                    ),
                    (
                        "size_check_complete",
                        Value::Bool(check.size_check_complete),
                    ),
                    ("review_limits_exceeded", serde_json::json!(check.oversize)),
                ]);
                if let Some((status, message)) = refusal {
                    if json_mode {
                        let _lease = acquire_for_protected_stdio()
                            .map_err(|error| CliFailure::new(1, error.to_string()))?;
                        write_json_envelope(
                            stdout,
                            "ship",
                            fields(
                                [("status", Value::from(status))]
                                    .into_iter()
                                    .chain(patch_check.iter().flatten().cloned()),
                            ),
                        )
                        .map_err(|error| CliFailure::new(1, error.to_string()))?;
                        stdout
                            .flush()
                            .map_err(|error| CliFailure::new(1, error.to_string()))?;
                    }
                    return Err(CliFailure::new(2, message));
                }
                if pushed_head != sha {
                    return Err(CliFailure::new(
                        1,
                        "the pushed head changed after preflight; rerun from the pushed checkout before opening a PR",
                    ));
                }
                super::pr_cmd::refuse_implicit_stack(
                    &actions,
                    &repo,
                    &args.base,
                    &crate::landability::gate::resolve_base(config),
                    args.stacked_on,
                    args.not_stacked,
                    &branch,
                    &pushed_head,
                )?;
                guarded_head = Some(pushed_head);
            }
            // Creation names the branch, not a SHA, so the approved head is
            // pinned on both sides of it: re-read the remote immediately
            // before, and check the created PR's own head immediately after.
            if let Some(approved) = guarded_head.as_deref() {
                let current = origin_branch_sha(cwd, &branch).map_err(|error| {
                    CliFailure::new(
                        1,
                        format!("could not re-confirm origin/{branch} before creating the PR: {error}. No pull request was created."),
                    )
                })?;
                if current != approved {
                    return Err(CliFailure::new(
                        2,
                        format!(
                            "origin/{branch} moved from {approved} to {current} after the carried-commit check. No pull request was created; rerun `shipyard pr`."
                        ),
                    ));
                }
            }
            let created = create_current_branch_pr(
                config,
                cwd,
                args.gh_command.as_deref(),
                &branch,
                &args.base,
                &lane_policy,
                args.body.as_deref(),
            )?;
            if let Some(approved) = guarded_head.as_deref() {
                let live = crate::pr::get_pr_checkout_status(
                    config,
                    cwd,
                    args.gh_command.as_deref(),
                    &created.number.to_string(),
                )
                .map(|info| info.head_sha)
                .map_err(|error| error.to_string());
                if live.as_deref() != Ok(approved) {
                    let reason = match &live {
                        Ok(head) => format!("its head is {head}, not the checked {approved}"),
                        Err(error) => format!("its head could not be read: {error}"),
                    };
                    return Err(unchecked_created_pr_failure(
                        config,
                        cwd,
                        args.gh_command.as_deref(),
                        &created,
                        &reason,
                    ));
                }
            }
            Ok(created)
        },
    )?;
    let patch_fields = patch_check.as_ref().map_or(&[][..], |fields| &fields[..]);
    if let Some(prospective) = prospective_push.as_ref()
        && let Err(error) = prepush_changed_surface::verify_after_push(
            prospective,
            config,
            cwd,
            &runtime_paths.state_dir,
            &repo,
            pr_context.number,
            &branch,
        )
    {
        // A pre-push optimization can never prevent or weaken the ordinary
        // downstream full path. Identity/result ambiguity merely declines its
        // future dedupe hint.
        prepush_shadow = PrepushShadow::Declined;
        if json_mode {
            let _ = crate::writer_domain_lease::write_stderr(format_args!(
                "warning: pre-push changed-surface receipt not reusable: {}",
                error.message
            ));
        } else {
            writeln!(
                stdout,
                "warning: pre-push changed-surface receipt not reusable: {}",
                error.message
            )
            .map_err(|write_error| CliFailure::new(1, write_error.to_string()))?;
        }
    }
    // Record the pushing session as the pull request's owner, so the relay
    // can tell it when the pull request changes. Only when this run pushed
    // (`--pr N` attaches to an existing pull request without pushing, and is
    // how other sessions wait on it). Never fatal. Before the provenance hook:
    // a required hook that fails ends this run, and must not cost the owner.
    if !repo.is_empty()
        && super::owner_cmd::push_registers(args.pr, &|name| std::env::var(name).ok())
    {
        let line = super::owner_cmd::register_after_push(
            cwd,
            config,
            runtime_paths,
            &repo,
            pr_context.number,
        );
        if json_mode {
            let _ = crate::writer_domain_lease::write_stderr(format_args!("{line}"));
        } else {
            writeln!(stdout, "{line}").map_err(|error| CliFailure::new(1, error.to_string()))?;
        }
    }
    if matches!(args.invocation, ShipInvocation::PrCommand { .. }) {
        let mut progress = LeasedStderr;
        let mut messages: &mut dyn Write = if json_mode { &mut progress } else { stdout };
        run_pr_provenance_hook(
            config,
            cwd,
            &mut messages,
            &repo,
            &branch,
            &pr_context.base_branch,
            &sha,
            &pr_context,
        )?;
    }
    if let Some(text) = args.body_append.as_deref()
        && !repo.is_empty()
    {
        let append_actions = crate::cloud::GitHubActions::from_loaded_config(cwd, config);
        let line = match crate::pr_text::apply_body_append(
            &|gh_args: &[String]| {
                append_actions
                    .run_gh(gh_args)
                    .map_err(|error| error.to_string())
            },
            &repo,
            pr_context.number,
            text,
        ) {
            Ok(crate::pr_text::BodyAppend::Appended) => {
                format!("▸ Appended to the body of #{}", pr_context.number)
            }
            Ok(crate::pr_text::BodyAppend::AlreadyPresent) => format!(
                "▸ Body of #{} already carries the appended text",
                pr_context.number
            ),
            Err(error) => format!(
                "⚠︎ Could not append to the body of #{}: {error}",
                pr_context.number
            ),
        };
        if json_mode {
            let _ = crate::writer_domain_lease::write_stderr(format_args!("{line}"));
        } else {
            writeln!(stdout, "{line}").map_err(|error| CliFailure::new(1, error.to_string()))?;
        }
    }
    if let Some(parent) = args.stacked_on
        && !repo.is_empty()
    {
        let label_actions = crate::cloud::GitHubActions::from_loaded_config(cwd, config);
        let line = stacked_label_line(
            &|gh_args: &[String]| {
                label_actions
                    .run_gh(gh_args)
                    .map_err(|error| error.to_string())
            },
            &repo,
            pr_context.number,
            parent,
        );
        if json_mode {
            let _ = crate::writer_domain_lease::write_stderr(format_args!("{line}"));
        } else {
            writeln!(stdout, "{line}").map_err(|error| CliFailure::new(1, error.to_string()))?;
        }
    }
    if deferred {
        let live = get_pr_checkout_status(
            config,
            cwd,
            args.gh_command.as_deref(),
            &pr_context.number.to_string(),
        )
        .map_err(|error| CliFailure::new(1, format!("verify deferred PR: {error}")))?;
        let live_repo = pull_request_repo_slug(&live.info.url)
            .ok_or_else(|| CliFailure::new(1, "deferred PR has no repository in its URL"))?;
        validate_explicit_pr_checkout(
            pr_context.number,
            CheckoutIdentity {
                repo: &repo,
                branch: &branch,
                head: &sha,
            },
            Some(&live_repo),
            &live.info.branch,
            &live.head_sha,
        )?;
        if live.info.number != pr_context.number
            || live.info.state != "OPEN"
            || live.info.base != pr_context.base_branch
        {
            return Err(CliFailure::new(
                1,
                "PR identity or open state changed before recording deferred validation",
            ));
        }
        let mut state = ShipState::new(
            pr_context.number,
            repo,
            branch,
            pr_context.base_branch,
            sha,
            "",
        );
        state.pr_url = live.info.url;
        state.pr_title = live.info.title;
        state.commit_subject = commit_subject;
        state.deferred_targets = skipped_targets
            .into_iter()
            .map(|target| (target, "explicitly skipped with --skip-target".to_owned()))
            .collect();
        return record_deferred_ship(state, runtime_paths, patch_fields, json_mode, stdout);
    }

    // A delegated ship has no ordinary ShipState. Persist its exact identity
    // before touching GitHub, so a later merge observer can distinguish an
    // admitted delegated head from an unrelated native merge. If this write
    // fails, do not arm: an arm without a durable witness cannot produce a
    // gate-bound receipt safely.
    let mut delegated_witness = if delegated_witness_wanted(
        targets.is_empty(),
        !repo.is_empty(),
        args.stacked_on,
        args.arm_auto_merge,
    ) {
        let policy_snapshot =
            crate::wait_transport::fetch_pr_snapshot(&repo, pr_context.number, cwd)
                .map_err(|error| {
                    CliFailure::new(
                        1,
                        format!("read protected-branch policy before delegated arm: {error}"),
                    )
                })?
                .ok_or_else(|| {
                    CliFailure::new(
                        1,
                        "protected-branch policy snapshot unavailable; delegated arm withheld",
                    )
                })?;
        if policy_snapshot.get("_required_checks_known") != Some(&Value::Bool(true)) {
            return Err(CliFailure::new(
                1,
                "authoritative protected-branch policy unavailable; delegated arm withheld",
            ));
        }
        let policy_checks =
            crate::delegated_validation::policy_checks_from_snapshot(&policy_snapshot)
                .map_err(|error| CliFailure::new(1, error))?;
        let mut witness = crate::delegated_validation::DelegatedValidationWitness::new(
            repo.clone(),
            pr_context.number,
            sha.clone(),
            pr_context.base_branch.clone(),
            branch.clone(),
            None,
        );
        witness.policy_checks = policy_checks;
        witness.save(&runtime_paths.state_dir).map_err(|error| {
            CliFailure::new(1, format!("persist delegated validation witness: {error}"))
        })?;
        Some(witness)
    } else {
        if targets.is_empty() && !repo.is_empty() {
            let reason = if args.stacked_on.is_some() {
                "stacked"
            } else {
                "--no-arm"
            };
            let line = format!("delegated arm withheld: {reason}\n");
            if json_mode {
                let _ = crate::writer_domain_lease::write_stderr(format_args!("{line}"));
            } else {
                write!(stdout, "{line}").map_err(|error| CliFailure::new(1, error.to_string()))?;
            }
        }
        None
    };

    // Arm native auto-merge from the one chokepoint every route into `ship`
    // passes through, so `shipyard pr`, a bare `ship`, and `ship --pr` all get
    // it. Never fatal: a refusal is usually the arm guard agreeing there is
    // nothing to arm. See `auto_arm`'s module docs.
    if !repo.is_empty() {
        let arm_actions = crate::cloud::GitHubActions::from_loaded_config(cwd, config);
        let outcome = auto_arm::arm_for_request_with_head(
            &|gh_args: &[String]| {
                arm_actions
                    .run_gh(gh_args)
                    .map_err(|error| error.to_string())
            },
            &repo,
            pr_context.number,
            config
                .get(crate::environment_requeue::CONFIG_KEY)
                .and_then(toml::Value::as_bool)
                == Some(true),
            args.arm_auto_merge,
            delegated_witness
                .as_ref()
                .map(|witness| witness.head_sha.as_str()),
        );
        if let Some(outcome) = outcome {
            report_arm_outcome(&outcome, json_mode, stdout)?;
            if outcome.armed
                && let Some(witness) = delegated_witness.as_mut()
            {
                witness
                    .approval_identity
                    .clone_from(&outcome.approval_identity);
                witness
                    .mark_armed(&runtime_paths.state_dir)
                    .map_err(|error| {
                        CliFailure::new(1, format!("persist delegated arm witness: {error}"))
                    })?;
            }
        }
    }
    let steward_handoff = apply_requested_steward_handoff(
        args.steward_handoff.as_ref(),
        &repo,
        &sha,
        &pr_context,
        config,
        cwd,
        runtime_paths,
        json_mode,
        stdout,
    )?;

    if targets.is_empty() {
        return render_required_checks_delegation(
            config,
            pr_context.number,
            &prepush_shadow,
            args.next_steps.as_ref(),
            patch_fields,
            json_mode,
            stdout,
        );
    }

    let metadata_authority_receipt = metadata_authority::observe_and_authorize(
        config,
        cwd,
        &runtime_paths.state_dir,
        &repo,
        pr_context.number,
        &sha,
        &targets,
    )?;
    if metadata_authority_receipt.is_some() {
        targets.clear();
    } else {
        if defer_native_preflight {
            targets = prepare_ship_targets(
                config,
                cwd,
                runtime_paths,
                &preflight_dispatcher,
                &args,
                json_mode,
                stdout,
                true,
            )?
            .0;
        }
        let mut stage_runner =
            |command: &str,
             dir: &std::path::Path,
             compare_full: bool,
             record_dir: Option<&std::path::Path>| {
                changed_surface_stage_command(command, cwd, dir, compare_full, record_dir)
                    .status()
                    .map(|status| status.code().unwrap_or(1))
                    .map_err(|error| {
                        CliFailure::new(1, format!("run changed-surface stage: {error}"))
                    })
            };
        let mut canary_environment = ProductionCanaryEnvironment;
        apply_changed_surface_execution(
            config,
            cwd,
            &runtime_paths.state_dir,
            &repo,
            Some(pr_context.number),
            &sha,
            args.resume_from.as_deref(),
            &mut targets,
            &mut stage_runner,
            &mut canary_environment,
        )?;
    }

    let mut queue = Queue::new(runtime_paths.state_dir.clone())
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let evidence = EvidenceStore::new(runtime_paths.state_dir.join("evidence"))
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let ship_state = ShipStateStore::new(runtime_paths.state_dir.join("ship"))
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let prepared = PreparedStateStore::new(runtime_paths.state_dir.join("prepared"))
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let warm_pool = WarmPool::new(default_pool_path(&runtime_paths.state_dir));
    let dispatcher = ExecutorDispatcher::new_with_state_dir_and_log_retention(
        Some(prepared),
        &runtime_paths.state_dir,
        crate::log_retention::LogRetentionPolicy::from_config(config),
    );
    let mut request = ShipExecutionRequest {
        pr: pr_context.number,
        repo,
        branch,
        base_branch: pr_context.base_branch,
        sha,
        commit_subject,
        pr_url: pr_context.pr_url,
        pr_title: pr_context.pr_title,
        mode: ValidationMode::Full,
        priority: Priority::Normal,
        warm_disabled: args.no_warm,
        fail_fast: false,
        resume_from: args.resume_from,
        advisory_targets: lane_policy.advisory_targets.clone(),
        adopt_head: args.adopt_head,
        pr_snapshot_file: args.pr_snapshot_file.clone(),
        metadata_authority_receipt,
        leave_unarmed: args.leave_unarmed,
        targets,
    };

    // Fail a known stale validation identity synchronously. The worker repeats
    // this under the per-PR lock, but deferring the first check until execution
    // can waste minutes behind unrelated repositories before the request is
    // inevitably cancelled for missing explicit `--adopt-head` authority.
    //
    // A head that only moved forward from the recorded one (a follow-up commit,
    // or a merge of the base branch) is adopted without `--adopt-head`; see
    // `fast_forward` for why that is safe and rewritten history is not.
    if let Some(previous) = fast_forward::fast_forward_adoption(cwd, &ship_state, &request) {
        request.adopt_head = true;
        if !json_mode {
            writeln!(
                stdout,
                "Adopting fast-forwarded head {previous} -> {}; prior validation evidence is discarded and the new head is re-validated.",
                request.sha
            )
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        }
    }
    validate_ship_state_for_submission(&request, &ship_state)
        .map_err(|error| CliFailure::new(2, error.to_string()))?;

    if daemon_owned
        && crate::queue_request::ExecutionProvenance::capture_with_config(
            cwd,
            Some(&request.repo),
            &request.sha,
            config,
        )
        .is_none()
    {
        return Err(CliFailure::new(
            2,
            "could not capture exact repository, origin, HEAD, and tree provenance for daemon ownership",
        ));
    }

    if daemon_owned {
        ensure_execution_daemon(
            if runtime_paths.mode == RuntimeMode::Isolated.as_str() {
                RuntimeMode::Isolated
            } else {
                RuntimeMode::Shipyard
            },
            runtime_paths,
            vec![request.repo.clone()],
        )?;
    }
    let job = if daemon_owned {
        submit_ship_daemon(&request, &mut queue, cwd, &runtime_paths.state_dir, config)
    } else {
        submit_ship(&request, &mut queue, cwd, &runtime_paths.state_dir)
    }
    .map_err(|error| CliFailure::new(1, error.to_string()))?;
    if daemon_owned {
        if json_mode {
            write_json_envelope(
                stdout,
                "ship",
                fields_with(
                    patch_fields,
                    [
                        ("ship", job.to_json_value()),
                        ("pr", Value::from(pr_context.number)),
                        (
                            "next_steps",
                            args.next_steps
                                .as_ref()
                                .map_or(Value::Null, crate::pr_next_steps::NextSteps::to_json),
                        ),
                    ],
                ),
            )
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        } else {
            writeln!(
                stdout,
                "Queued {} for PR #{}. The Shipyard daemon owns execution.",
                job.id, pr_context.number
            )
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
            if let Some(steps) = args.next_steps.as_ref() {
                steps
                    .write_human(stdout)
                    .map_err(|error| CliFailure::new(1, error.to_string()))?;
            }
        }
        return Ok(ExitCode::SUCCESS);
    }
    let outcome = drain_or_wait_ship(
        &request,
        job.clone(),
        ShipStores {
            queue: &mut queue,
            evidence: &evidence,
            ship_state: &ship_state,
            warm_pool: &warm_pool,
            cwd,
            state_dir: &runtime_paths.state_dir,
            config,
        },
        &dispatcher,
    )
    .map_err(|error| CliFailure::new(1, error.to_string()))?;

    // Before merge readiness, so a later live run's merge can wait on it.
    rederive_keyed_runs(&request, config, cwd, &runtime_paths.state_dir);
    let render_state = post_run_merge_state(
        pr_context.number,
        cwd,
        &ship_state,
        config,
        if runtime_paths.mode == RuntimeMode::Isolated.as_str() {
            RuntimeMode::Isolated
        } else {
            RuntimeMode::Shipyard
        },
        &request.repo,
        outcome.job.passed(),
        &outcome.ship_state,
        args.merge_command,
        args.merge_result,
        args.pr_snapshot_file,
        request.leave_unarmed,
    )?;
    // Issue #303: when validation failed, resolve failing-job + log diagnostics
    // before we render so the human / JSON output points the user at the
    // failing test list, not just "Validation failed".
    let diagnostics = if render_state == ShipRenderState::ValidationFailed {
        collect_failure_diagnostics(&request.repo, &outcome.job, cwd, config)
    } else {
        Vec::new()
    };
    if json_mode {
        render_json(
            stdout,
            pr_context.number,
            &outcome,
            &render_state,
            &diagnostics,
            steward_handoff.as_ref(),
            args.next_steps.as_ref(),
            patch_fields,
        )?;
    } else {
        render_human(
            stdout,
            pr_context.number,
            &render_state,
            &diagnostics,
            args.next_steps.as_ref(),
        )?;
    }
    Ok(render_state.exit_code())
}

fn unchecked_created_pr_failure(
    config: &LoadedConfig,
    cwd: &Path,
    gh_command: Option<&Path>,
    created: &PrInfo,
    reason: &str,
) -> CliFailure {
    let fence = crate::pr::quarantine_unchecked_pr(
        config,
        cwd,
        gh_command,
        created,
        "Closed by shipyard pr: the branch moved after the carried-commit check, so this head was never checked.",
    );
    CliFailure::new(
        2,
        format!(
            "pull request {} was created but {reason}; {}. Rerun `shipyard pr`.",
            created.number,
            match fence {
                Ok(()) => "it has been closed".to_owned(),
                Err(error) => error.to_string(),
            }
        ),
    )
}

fn record_deferred_ship<W: Write>(
    state: ShipState,
    runtime_paths: &RuntimePaths,
    patch_fields: &[(&'static str, Value)],
    json_mode: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let store = ShipStateStore::new(runtime_paths.state_dir.join("ship"))
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let state_error = |error: &dyn std::fmt::Display| {
        CliFailure::new(
            1,
            format!("record deferred validation for {}: {error}", state.pr_url),
        )
    };
    let lock = store
        .lock_pr_scoped(&state.repo, state.pr)
        .map_err(|error| state_error(&error))?;
    let existing = store.get_locked_scoped(&state.repo, state.pr, &lock);
    let already_tracking = match existing {
        Some(current) if !current.is_deferred() => true,
        Some(mut current) => {
            let identity_changed = current.head_sha != state.head_sha
                || current.base_branch != state.base_branch
                || current.branch != state.branch;
            if identity_changed && !current.fence_reviewer_claim() {
                return Err(state_error(&"reviewer claim epoch exhausted"));
            }
            if identity_changed || current.deferred_targets != state.deferred_targets {
                current.head_sha.clone_from(&state.head_sha);
                current.base_branch.clone_from(&state.base_branch);
                current.branch.clone_from(&state.branch);
                current.commit_subject.clone_from(&state.commit_subject);
                current.pr_url.clone_from(&state.pr_url);
                current.pr_title.clone_from(&state.pr_title);
                current.deferred_targets.clone_from(&state.deferred_targets);
                current.touch();
                store
                    .save_scoped_locked(&current, &lock)
                    .map_err(|error| state_error(&error))?;
            }
            false
        }
        None => {
            store
                .save_scoped_locked(&state, &lock)
                .map_err(|error| state_error(&error))?;
            false
        }
    };
    drop(lock);

    let dispatch = format!("shipyard ship --pr {} --no-arm", state.pr);
    (|| -> Result<(), Box<dyn std::error::Error>> {
        if json_mode {
            return write_json_envelope(
                stdout,
                "ship",
                fields_with(
                    patch_fields,
                    [
                        ("pr", Value::from(state.pr)),
                        ("pr_url", Value::from(state.pr_url)),
                        (
                            "validation",
                            Value::from(if already_tracking {
                                "already-tracked"
                            } else {
                                "deferred"
                            }),
                        ),
                        (
                            "deferred_targets",
                            serde_json::json!(state.deferred_targets),
                        ),
                        ("dispatch", Value::from(dispatch)),
                    ],
                ),
            );
        }
        writeln!(stdout, "PR {}", state.pr_url)?;
        for (target, reason) in &state.deferred_targets {
            writeln!(stdout, "  {target}: {reason}")?;
        }
        if already_tracking {
            writeln!(
                stdout,
                "Existing ship state preserved. No new validation dispatched."
            )?;
        } else {
            writeln!(
                stdout,
                "Validation deferred. Run from this PR checkout when ready:"
            )?;
        }
        writeln!(stdout, "  {dispatch}")?;
        Ok(())
    })()
    .map_err(|error| CliFailure::new(1, error.to_string()))?;
    Ok(ExitCode::SUCCESS)
}

/// Targets the pre-push shadow may take its selector policy from: every
/// declared target, opt-in ones included, never only the selected set.
fn prepush_policy_targets(config: &LoadedConfig) -> Result<Vec<ResolvedTarget>, CliFailure> {
    resolve_targets(config, ValidationMode::Full)
        .map_err(|error| CliFailure::new(1, error.to_string()))
}

/// What the pre-push changed-surface shadow did for this ship.
///
/// Reported with a delegated ship so "planned, not run" is distinguishable
/// from "never planned": the shadow plans from the declared targets, opt-in
/// ones included, even when none of them runs.
#[derive(Clone, Debug, Eq, PartialEq)]
enum PrepushShadow {
    /// No trusted shadow mode, or an explicit `--pr` ship.
    Disabled,
    /// Enabled, but an observation or verification ambiguity declined it.
    Declined,
    /// A prospective selection receipt was written and verified.
    Planned {
        target: String,
        receipt_digest: String,
    },
}

impl PrepushShadow {
    fn line(&self) -> String {
        match self {
            Self::Disabled => "pre-push changed-surface shadow: not planned (disabled)".to_owned(),
            Self::Declined => "pre-push changed-surface shadow: not planned (declined)".to_owned(),
            Self::Planned {
                target,
                receipt_digest,
            } => format!(
                "pre-push changed-surface shadow: planned for {target}, not run (receipt {})",
                receipt_digest.get(..12).unwrap_or(receipt_digest)
            ),
        }
    }

    fn to_json(&self) -> Value {
        match self {
            Self::Disabled => serde_json::json!({"planned": false, "reason": "disabled"}),
            Self::Declined => serde_json::json!({"planned": false, "reason": "declined"}),
            Self::Planned {
                target,
                receipt_digest,
            } => serde_json::json!({
                "planned": true,
                "target": target,
                "receipt_digest": receipt_digest,
            }),
        }
    }
}

/// Report a ship that validates nothing locally because every configured
/// target is opt-in.
///
/// The pull request is already pushed, open and (unless `--no-arm`) armed for
/// native auto-merge, so the repository's required checks own the verdict. No
/// job is queued and no ship-state is written: an evidence-free ship-state
/// reads as in flight to `watch`, and as an orphan to the resume sweep, which
/// would report a failure that never happened.
fn render_required_checks_delegation<W: Write>(
    config: &LoadedConfig,
    pr: u64,
    prepush_shadow: &PrepushShadow,
    next_steps: Option<&crate::pr_next_steps::NextSteps>,
    patch_fields: &[(&'static str, Value)],
    json_mode: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let opt_in = crate::opt_in_targets::from_config(config);
    if json_mode {
        write_json_envelope(
            stdout,
            "ship",
            fields_with(
                patch_fields,
                [
                    ("pr", Value::from(pr)),
                    ("validation", Value::from("delegated")),
                    (
                        "verdict_owner",
                        Value::from(crate::opt_in_targets::VERDICT_OWNER),
                    ),
                    (
                        "opt_in_targets",
                        serde_json::to_value(&opt_in)
                            .map_err(|error| CliFailure::new(1, error.to_string()))?,
                    ),
                    ("prepush_shadow", prepush_shadow.to_json()),
                    (
                        "next_steps",
                        next_steps.map_or(Value::Null, crate::pr_next_steps::NextSteps::to_json),
                    ),
                ],
            ),
        )
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    } else {
        writeln!(
            stdout,
            "PR #{pr}: no Shipyard target runs by default; validate locally with --target <name>."
        )
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
        for target in &opt_in {
            writeln!(stdout, "  {}", target.line())
                .map_err(|error| CliFailure::new(1, error.to_string()))?;
        }
        writeln!(stdout, "  {}", prepush_shadow.line())
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        if let Some(steps) = next_steps {
            steps
                .write_human(stdout)
                .map_err(|error| CliFailure::new(1, error.to_string()))?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn validate_daemon_ship_submission(
    daemon_owned: bool,
    has_test_merge_override: bool,
    auth_source: Option<&str>,
) -> Result<(), CliFailure> {
    if !daemon_owned {
        return Ok(());
    }
    if has_test_merge_override {
        return Err(CliFailure::new(
            2,
            "test merge overrides require --foreground",
        ));
    }
    if auth_source != Some("command") {
        return Err(CliFailure::new(
            2,
            "daemon-owned ship requires github.auth.source = command so an existing daemon can refresh credentials; env and ambient gh auth are forbidden",
        ));
    }
    Ok(())
}

/// One element per failed target. Built by `collect_failure_diagnostics`.
#[derive(Clone, Debug)]
pub(super) struct RenderedDiagnostics {
    pub(super) target: TargetResult,
    pub(super) kind: FailureKind,
    pub(super) details: Option<FailureDiagnostics>,
}

fn collect_failure_diagnostics(
    repo: &str,
    job: &Job,
    cwd: &Path,
    config: &LoadedConfig,
) -> Vec<RenderedDiagnostics> {
    let fetcher = GhDiagnosticsFetcher::from_loaded_config(cwd, config);
    let mut out = Vec::new();
    for result in job.results.values() {
        if matches!(
            result.status,
            TargetStatus::Pass | TargetStatus::Pending | TargetStatus::Running
        ) {
            continue;
        }
        let kind = match result.status {
            TargetStatus::Cancelled => FailureKind::Cancelled,
            // FailureClass::Timeout maps to TargetStatus::Error today; the
            // executor sets the human error_message accordingly. We classify
            // by the failure_class string when present.
            TargetStatus::Error if result.failure_class.as_deref() == Some("timeout") => {
                FailureKind::TimedOut
            }
            _ => FailureKind::Failed,
        };
        let mut target = result.clone();
        let details = if let (Some(run_id), Some(slug)) =
            (result.cloud_run_id, (!repo.is_empty()).then_some(repo))
        {
            let parser = select_parser(result.failure_parser.as_deref());
            let resolved = fetch_failed_job_diagnostics(
                &fetcher,
                slug,
                run_id,
                &result.target_name,
                parser.as_ref(),
            );
            if let Some(job) = resolved.job.as_ref() {
                target.cloud_job_id = Some(job.job_id);
                target.cloud_job_name = Some(job.name.clone());
                target.cloud_job_url = Some(job.html_url.clone());
                target.cloud_failed_step.clone_from(&job.failed_step);
            }
            Some(resolved)
        } else {
            None
        };
        out.push(RenderedDiagnostics {
            target,
            kind,
            details,
        });
    }
    out
}

#[allow(clippy::too_many_arguments)] // Explicit CLI/preflight dependencies keep authority testable.
fn prepare_ship_targets<W: Write>(
    config: &LoadedConfig,
    cwd: &Path,
    runtime_paths: &RuntimePaths,
    preflight_dispatcher: &ExecutorDispatcher,
    args: &ShipCommandArgs,
    json_mode: bool,
    stdout: &mut W,
    perform_preflight: bool,
) -> Result<(Vec<ResolvedTarget>, Vec<String>), CliFailure> {
    let resolved = resolve_targets(config, ValidationMode::Full)
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let opt_in =
        opt_in_target_names(&config.data).map_err(|error| CliFailure::new(1, error.to_string()))?;
    let mut skipped_targets = skipped_present(&resolved, &args.skip_targets)?;
    // Skipping an opt-in target nobody requested changes nothing, so it is
    // not reported as a deliberate skip (a validation gap) either.
    skipped_targets.retain(|name| !opt_in.contains(name) || args.targets.contains(name));
    let targets = select_targets(
        resolved,
        &opt_in,
        &args.targets,
        &args.skip_targets,
        matches!(args.invocation, ShipInvocation::PrCommand { .. }),
    )?;
    if !perform_preflight {
        return Ok((targets, skipped_targets));
    }
    let mut preflight = collect_ship_preflight_with_options(
        config,
        cwd,
        &runtime_paths.state_dir,
        &targets,
        preflight_dispatcher,
        ShipPreflightOptions {
            allow_root_mismatch: false,
            allow_unreachable_targets: args.allow_unreachable_targets,
            allow_fleet_epoch_drift: args.allow_fleet_epoch_drift,
            allow_unserved_lanes: args.allow_unserved_lanes.clone(),
            allow_unreachable_triggers: args.allow_unreachable_triggers.clone(),
            skip_landability: args.skip_landability,
        },
    )
    .map_err(|error| preflight_failure(&error))?;
    for skipped in &skipped_targets {
        preflight.warnings.push(format!(
            "Target '{skipped}' deliberately skipped (--skip-target)."
        ));
    }
    if !json_mode {
        for warning in &preflight.warnings {
            writeln!(stdout, "warning: {warning}")
                .map_err(|error| CliFailure::new(1, error.to_string()))?;
        }
    }
    Ok((targets, skipped_targets))
}

fn preflight_failure(error: &ShipPreflightError) -> CliFailure {
    let code = match error {
        ShipPreflightError::RootMismatch { .. } => 1,
        ShipPreflightError::BackendUnreachable { .. } => EXIT_BACKEND_UNREACHABLE,
        ShipPreflightError::HostUnhealthy { .. } => EXIT_HOST_UNHEALTHY,
        ShipPreflightError::FleetEpochDrift { .. } => EXIT_FLEET_EPOCH_DRIFT,
        ShipPreflightError::TriggerUnreachable { .. } => EXIT_TRIGGER_UNREACHABLE,
        ShipPreflightError::LaneUnserved { .. } => EXIT_LANE_UNSERVED,
    };
    CliFailure::new(code, error.to_string())
}

/// Choose the targets a ship validates.
///
/// The default set is every resolved target except the opt-in ones
/// (`default = false`); `--target` adds opt-in targets back and `--skip-target`
/// removes targets after that. An empty selection delegates to required
/// checks when all targets were opt-in. PR creation also accepts an empty
/// selection produced by explicit skips and records deferred validation.
fn select_targets(
    resolved: Vec<ResolvedTarget>,
    opt_in: &BTreeSet<String>,
    requested: &[String],
    skip_targets: &[String],
    allow_all_skipped: bool,
) -> Result<Vec<ResolvedTarget>, CliFailure> {
    let known = resolved
        .iter()
        .map(|target| target.name.as_str())
        .collect::<BTreeSet<_>>();
    let requested = requested
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    if let Some(missing) = requested.iter().find(|name| !known.contains(*name)) {
        return Err(CliFailure::new(
            2,
            format!("--target names no configured target: {missing}"),
        ));
    }
    let skip = skip_targets
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    if let Some(both) = requested.intersection(&skip).next() {
        return Err(CliFailure::new(
            2,
            format!(
                "Target '{both}' is both requested with --target and skipped with --skip-target."
            ),
        ));
    }
    let base = resolved
        .into_iter()
        .filter(|target| {
            requested.contains(target.name.as_str()) || !opt_in.contains(target.name.as_str())
        })
        .collect::<Vec<_>>();
    let base_was_empty = base.is_empty();
    let selected = base
        .into_iter()
        .filter(|target| !skip.contains(target.name.as_str()))
        .collect::<Vec<_>>();
    if selected.is_empty() && !base_was_empty && !allow_all_skipped {
        return Err(CliFailure::new(
            2,
            "No targets remain after --skip-target filtering.",
        ));
    }
    Ok(selected)
}

fn skipped_present(
    resolved: &[ResolvedTarget],
    skip_targets: &[String],
) -> Result<Vec<String>, CliFailure> {
    let known_targets = resolved
        .iter()
        .map(|target| target.name.as_str())
        .collect::<BTreeSet<_>>();
    let mut skipped = Vec::new();
    let mut missing = Vec::new();
    for name in skip_targets {
        if known_targets.contains(name.as_str()) {
            skipped.push(name.clone());
        } else {
            missing.push(name.clone());
        }
    }
    if !missing.is_empty() {
        missing.sort();
        return Err(CliFailure::new(
            1,
            format!(
                "skip-target names no configured target: {}",
                missing.join(", ")
            ),
        ));
    }
    Ok(skipped)
}

fn should_auto_create_base(base: &str, flag: Option<bool>) -> bool {
    flag.unwrap_or_else(|| base.starts_with("develop/") || base.starts_with("release/"))
}

fn maybe_auto_create_base_branch(
    cwd: &Path,
    base: &str,
    base_sha: &str,
    config: &LoadedConfig,
    gh_command: Option<&Path>,
) {
    match origin_branch_exists(cwd, base) {
        Some(false) => {}
        Some(true) | None => return,
    }
    let refspec = format!("{base_sha}:refs/heads/{base}");
    let Ok(push) = crate::supervised::git_push_supervised(cwd)
        .args(["push", "origin", &refspec])
        .current_dir(cwd)
        .output()
    else {
        return;
    };
    if !push.status.success() {
        return;
    }
    let Some(repo) = git_repo_slug(cwd) else {
        return;
    };
    let Ok(rules) = resolve_branch_rules(&config.data, base) else {
        return;
    };
    let Ok(gh) = GovernanceGh::from_loaded_config(cwd, config, gh_command) else {
        return;
    };
    let _ = put_branch_protection(&repo, base, &rules, &gh);
}

fn origin_branch_exists(cwd: &Path, branch: &str) -> Option<bool> {
    let output = crate::supervised::git_supervised()
        .args(["ls-remote", "--exit-code", "--heads", "origin", branch])
        .current_dir(cwd)
        .output()
        .ok()?;
    match output.status.code() {
        Some(0) => Some(true),
        Some(2) => Some(false),
        _ => None,
    }
}

fn origin_branch_sha(cwd: &Path, branch: &str) -> Result<String, String> {
    let output = crate::supervised::git_supervised()
        .args([
            "ls-remote",
            "--exit-code",
            "origin",
            &format!("refs/heads/{branch}"),
        ])
        .current_dir(cwd)
        .output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "git ls-remote exited with {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .split_whitespace()
        .next()
        .map(str::to_owned)
        .ok_or_else(|| "git ls-remote returned no ref".to_owned())
}

#[derive(Debug, PartialEq)]
struct ResolvedPrContext {
    number: u64,
    base_branch: String,
    pr_url: Option<String>,
    pr_title: Option<String>,
}

#[derive(Clone, Copy)]
struct CheckoutIdentity<'a> {
    repo: &'a str,
    branch: &'a str,
    head: &'a str,
}

fn push_pr_branch(
    config: &LoadedConfig,
    cwd: &Path,
    branch: &str,
    expected_remote_head: &str,
    mut prospective_push: Option<&mut prepush_changed_surface::ProspectivePush>,
    fence_env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
) -> Result<(), CliFailure> {
    let mut environment = crate::pr::scoped_push_environment(&config.global_dir)
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    environment.extend(fence_env);
    environment.extend(
        prospective_push
            .as_deref_mut()
            .map_or_else(Vec::new, |push| {
                let environment = push.environment();
                push.handoff_writer_domain_to_child();
                environment
            }),
    );
    if let Some(push) = prospective_push {
        // Only a push that runs the hook produces the result this receipt is
        // verified against, so it is never skipped.
        crate::pr::push_branch_with_expected_head(cwd, branch, expected_remote_head, environment)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        // This private state transition is the pass authority. The hook result
        // is identity telemetry only; untrusted test descendants cannot turn a
        // nonzero/aborted git push into this parent-observed state.
        push.mark_supervised_push_succeeded();
        return Ok(());
    }
    let outcome =
        crate::pr::push_branch_unless_current(cwd, branch, expected_remote_head, environment)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    if outcome == crate::pr::PushOutcome::AlreadyCurrent {
        let _ = crate::writer_domain_lease::write_stderr(format_args!(
            "origin/{branch} already has this head; nothing to push"
        ));
    }
    Ok(())
}

fn read_pr_context(
    config: &LoadedConfig,
    args: &ShipCommandArgs,
    cwd: &Path,
    checkout: CheckoutIdentity<'_>,
) -> Result<Option<ResolvedPrContext>, CliFailure> {
    if let Some(number) = args.pr {
        if let Some(path) = args.pr_snapshot_file.as_deref() {
            let value: Value = std::fs::read_to_string(path)
                .map_err(|error| CliFailure::new(1, format!("failed to read PR snapshot: {error}")))
                .and_then(|payload| {
                    serde_json::from_str(&payload).map_err(|error| {
                        CliFailure::new(1, format!("failed to parse PR snapshot: {error}"))
                    })
                })?;
            let base_branch = value
                .get("baseRefName")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .or_else(|| value.pointer("/base/ref").and_then(Value::as_str))
                .unwrap_or(&args.base)
                .to_owned();
            let pr_branch = value
                .get("headRefName")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| CliFailure::new(2, "PR snapshot omitted the exact head branch"))?;
            let pr_head = value
                .get("headRefOid")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| CliFailure::new(2, "PR snapshot omitted the exact head SHA"))?;
            validate_explicit_pr_checkout(number, checkout, None, pr_branch, pr_head)?;
            return Ok(Some(ResolvedPrContext {
                number,
                base_branch,
                pr_url: None,
                pr_title: None,
            }));
        }
        let checkout_info =
            get_pr_checkout_status(config, cwd, args.gh_command.as_deref(), &number.to_string())
                .map_err(|error| CliFailure::new(1, error.to_string()))?;
        let info = checkout_info.info;
        let pr_repo = pull_request_repo_slug(&info.url).ok_or_else(|| {
            CliFailure::new(
                2,
                format!(
                    "refusing ship --pr {number}: live pull request URL does not identify an exact GitHub repository: {}",
                    info.url
                ),
            )
        })?;
        validate_explicit_pr_checkout(
            number,
            checkout,
            Some(&pr_repo),
            &info.branch,
            &checkout_info.head_sha,
        )?;
        return Ok(Some(ResolvedPrContext {
            number,
            base_branch: info.base,
            pr_url: Some(info.url),
            pr_title: Some(info.title),
        }));
    }

    let info = find_pr_for_branch(config, cwd, args.gh_command.as_deref(), checkout.branch)
        .map_err(|error| CliFailure::new(2, format!("unverified-size: {error}")))?;
    info.map(|info| {
        if info.branch != checkout.branch
            || pull_request_repo_slug(&info.url)
                .is_none_or(|repo| !repo.eq_ignore_ascii_case(checkout.repo))
            || info.base.is_empty()
        {
            return Err(CliFailure::new(
                2,
                "unverified-size: existing PR identity differs from checkout",
            ));
        }
        Ok(ResolvedPrContext {
            number: info.number,
            base_branch: info.base,
            pr_url: Some(info.url),
            pr_title: Some(info.title),
        })
    })
    .transpose()
}

fn resolve_pr_context(
    config: &LoadedConfig,
    args: &ShipCommandArgs,
    cwd: &Path,
    checkout: CheckoutIdentity<'_>,
    expected_remote_head: &str,
    preparation: (
        Option<&mut prepush_changed_surface::ProspectivePush>,
        Option<ResolvedPrContext>,
    ),
    create: impl FnOnce() -> Result<PrInfo, CliFailure>,
) -> Result<ResolvedPrContext, CliFailure> {
    let (prospective_push, context) = preparation;
    if args.pr.is_some() {
        return context.ok_or_else(|| CliFailure::new(2, "explicit PR disappeared"));
    }

    let fence_env =
        super::claim_cmd::fence_before_push(cwd, checkout.branch, args.gh_command.as_deref())?;
    push_pr_branch(
        config,
        cwd,
        checkout.branch,
        expected_remote_head,
        prospective_push,
        fence_env,
    )?;
    if read_pr_context(config, args, cwd, checkout)? != context {
        return Err(CliFailure::new(
            2,
            "unverified-size: PR selection changed during push",
        ));
    }
    if let Some(context) = context {
        return Ok(context);
    }
    let info = create()?;
    if info.branch != checkout.branch {
        return Err(CliFailure::new(
            1,
            "authenticated pull-request head ref differs from the supervised branch",
        ));
    }
    Ok(ResolvedPrContext {
        number: info.number,
        base_branch: info.base,
        pr_url: Some(info.url),
        pr_title: Some(info.title),
    })
}

fn validate_explicit_pr_checkout(
    number: u64,
    checkout: CheckoutIdentity<'_>,
    pr_repo: Option<&str>,
    pr_branch: &str,
    pr_head: &str,
) -> Result<(), CliFailure> {
    let repo_matches = pr_repo.is_none_or(|value| value.eq_ignore_ascii_case(checkout.repo));
    if !checkout.repo.is_empty()
        && repo_matches
        && checkout.branch == pr_branch
        && checkout.head.eq_ignore_ascii_case(pr_head)
    {
        return Ok(());
    }

    Err(CliFailure::new(
        2,
        format!(
            "refusing ship --pr {number}: current checkout does not match live pull request; local repo {local_repo}, local branch {local_branch}, local HEAD {local_head}; PR repo {}, PR head branch {pr_branch}, PR head {pr_head}. Run this command from the exact PR worktree.",
            pr_repo.unwrap_or("<snapshot-scoped>"),
            local_repo = checkout.repo,
            local_branch = checkout.branch,
            local_head = checkout.head,
        ),
    ))
}

fn pull_request_repo_slug(url: &str) -> Option<String> {
    let path = url
        .trim()
        .trim_end_matches('/')
        .strip_prefix("https://github.com/")?;
    let mut parts = path.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if owner.is_empty()
        || repo.is_empty()
        || parts.next()? != "pull"
        || parts.next()?.parse::<u64>().is_err()
        || parts.next().is_some()
    {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn create_current_branch_pr(
    config: &LoadedConfig,
    cwd: &Path,
    gh_command: Option<&Path>,
    branch: &str,
    base: &str,
    lane_policy: &LanePolicy,
    body: Option<&str>,
) -> Result<PrInfo, CliFailure> {
    let composed;
    let body = if let Some(text) = body {
        crate::pr::PrBody::Given(text)
    } else {
        composed = compose_pr_body_with_policy(
            cwd,
            branch,
            base,
            Some(lane_policy),
            config.get_str(crate::pr_text::ATTRIBUTION_CONFIG_KEY),
        );
        crate::pr::PrBody::Composed(&composed)
    };
    create_pr(
        config,
        cwd,
        gh_command,
        branch,
        base,
        &compose_pr_title(cwd, branch, base),
        body,
    )
    .map_err(|error| CliFailure::new(1, error.to_string()))
}

mod auto_arm;

/// Put one arm result where the caller's output mode can carry it.
///
/// In JSON mode stdout carries exactly one envelope, so a plain line there
/// corrupts the output for every consumer that parses this command. The result
/// is still worth saying, so it goes to stderr instead of being dropped.
fn report_arm_outcome<W: Write>(
    outcome: &auto_arm::ArmOutcome,
    json_mode: bool,
    stdout: &mut W,
) -> Result<(), CliFailure> {
    if json_mode {
        let _ = crate::writer_domain_lease::write_stderr(format_args!("{}", outcome.line));
        return Ok(());
    }
    writeln!(stdout, "{}", outcome.line).map_err(|error| CliFailure::new(1, error.to_string()))
}

mod post_validation;
use post_validation::{ShipRenderState, post_run_merge_state};

/// Complete the post-validation merge phase for a daemon-owned ship request.
pub(super) fn finish_background_ship(
    request: &ShipExecutionRequest,
    job: &Job,
    mode: RuntimeMode,
    global_dir: &Path,
    state_dir: &Path,
) -> Result<
    (
        ExitCode,
        Option<crate::ship_state::ShipState>,
        crate::queue_request::QueuedShipDisposition,
    ),
    CliFailure,
> {
    let request_store = crate::queue_request::QueueRequestStore::new(state_dir)
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let envelope = request_store
        .load(&job.id)
        .map_err(|error| CliFailure::new(1, error.to_string()))?
        .ok_or_else(|| CliFailure::new(1, "ship request disappeared before merge"))?;
    let config =
        LoadedConfig::load_from_cwd_with_global_dir(mode, &envelope.cwd, global_dir.to_path_buf())
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let provenance = envelope
        .provenance
        .as_ref()
        .ok_or_else(|| CliFailure::new(1, "ship request lacks unattended provenance"))?;
    provenance
        .validate_with_config(&envelope.cwd, &config)
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let ship_state = ShipStateStore::new(state_dir.join("ship"))
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    // Capture the validated state before merge supervision can archive it. A
    // missing state is itself a typed post-validation result, not a validation
    // failure: `post_run_merge_state` returns
    // `GreenValidationStateMissing`, while the queue worker preserves the
    // already-completed validation job through its state-independent outcome
    // fallback.
    let terminal_state = ship_state.get_scoped(&request.repo, request.pr);
    let validated_state = crate::ship::validation_proof_state(request, job, terminal_state.clone());
    // Before merge readiness, so a later live run's merge can wait on it.
    rederive_keyed_runs(request, &config, &envelope.cwd, state_dir);
    let state = post_run_merge_state(
        request.pr,
        &envelope.cwd,
        &ship_state,
        &config,
        mode,
        &request.repo,
        job.passed(),
        &validated_state,
        None,
        None,
        request.pr_snapshot_file.clone(),
        request.leave_unarmed,
    )?;
    Ok((
        state.exit_code(),
        terminal_state,
        state.queued_disposition(),
    ))
}

/// Re-derive every keyed shadow run this ship produced. Shadow verdicts
/// never change the ship's outcome; a failure to look is reported on stderr
/// and left for `shipyard reuse rederive-sweep`.
fn rederive_keyed_runs(
    request: &ShipExecutionRequest,
    config: &LoadedConfig,
    cwd: &Path,
    state_dir: &Path,
) {
    let actions = crate::cloud::GitHubActions::from_loaded_config(cwd, config);
    let gh = |args: &[String]| actions.run_gh(args).map_err(|error| error.to_string());
    for target in &request.targets {
        let identity = crate::changed_surface::trial::TrialIdentity {
            repository: request.repo.clone(),
            pull_request: request.pr,
            target: target.name.clone(),
            head_sha: request.sha.clone(),
        };
        for payload in super::reuse_rederive::rederive_trial(
            state_dir,
            &identity,
            super::reuse_rederive::ProducedBy::Completion,
            &|_: &Path, args: &[String]| gh(args),
        ) {
            if let Some(error) = payload.error {
                eprintln!(
                    "shipyard: host re-derivation for {} at {}{} was not recorded ({error}); \
                     `shipyard reuse rederive-sweep` retries it",
                    target.name,
                    request.sha,
                    payload
                        .payload_sha256
                        .map(|digest| format!(" (payload {digest})"))
                        .unwrap_or_default()
                );
            }
        }
    }
}

mod render;
use render::{render_human, render_json};

pub(super) fn git_repo_slug(cwd: &Path) -> Option<String> {
    parse_github_repo_slug(&git_origin_url(cwd)?)
}

/// `origin`'s URL, when there is one.
pub(super) fn git_origin_url(cwd: &Path) -> Option<String> {
    git_optional(cwd, &["remote", "get-url", "origin"])
}

fn git_required(cwd: &Path, args: &[&str]) -> Result<String, CliFailure> {
    git_optional(cwd, args).ok_or_else(|| CliFailure::new(1, "Not in a git repository"))
}

fn git_optional(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = crate::supervised::git_supervised()
        .args(args)
        .current_dir(cwd)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn fields(items: impl IntoIterator<Item = (&'static str, Value)>) -> BTreeMap<String, Value> {
    items
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

fn fields_with<const N: usize>(
    extra: &[(&'static str, Value)],
    items: [(&'static str, Value); N],
) -> BTreeMap<String, Value> {
    fields(items.into_iter().chain(extra.iter().cloned()))
}

/// Label pull request `number` `stacked:<parent>` and say what happened. A
/// failure is reported, never fatal: the pull request already exists, and an
/// unlabelled stack is only held to the ordinary carried-commit check.
fn stacked_label_line(
    gh: &dyn Fn(&[String]) -> Result<String, String>,
    repo: &str,
    number: u64,
    parent: u64,
) -> String {
    let label = format!("{}{parent}", super::merge_steward_cmd::STACKED_LABEL_PREFIX);
    match gh(&[
        "api".to_owned(),
        "-X".to_owned(),
        "POST".to_owned(),
        format!("repos/{repo}/issues/{number}/labels"),
        "-f".to_owned(),
        format!("labels[]={label}"),
    ]) {
        Ok(_) => format!(
            "▸ Labelled #{number} `{label}`: it stays out of review and admission until it is retargeted"
        ),
        Err(error) => format!(
            "⚠︎ Could not label #{number} `{label}`: {error}. Add it by hand; ordinary \
             carried-commit checks still apply"
        ),
    }
}

#[cfg(test)]
#[path = "ship_cmd/command_tests.rs"]
mod command_tests;
#[cfg(test)]
#[path = "ship_cmd/opt_in_target_tests.rs"]
mod opt_in_target_tests;
#[cfg(test)]
#[path = "ship_cmd/provenance_tests.rs"]
mod provenance_tests;
#[cfg(test)]
#[path = "ship_cmd/render_tests.rs"]
mod render_tests;
#[cfg(test)]
#[path = "ship_cmd/stacked_label_tests.rs"]
mod stacked_label_tests;
#[cfg(test)]
#[path = "ship_cmd/test_support.rs"]
mod test_support;

/// A delegated-validation witness exists only to bind a delegated arm. A
/// stacked PR stays out of admission until retargeted and `--no-arm` never
/// arms, so neither needs (or may fail on) the base's protected-branch policy.
pub(super) const fn delegated_witness_wanted(
    no_local_targets: bool,
    has_repo: bool,
    stacked_on: Option<u64>,
    arm: super::cli::ArmRequest,
) -> bool {
    no_local_targets && has_repo && stacked_on.is_none() && !arm.leaves_unarmed()
}

#[cfg(test)]
mod delegated_witness_tests {
    use super::delegated_witness_wanted;
    use crate::app::cli::ArmRequest;

    #[test]
    fn stacked_or_unarmed_ships_skip_the_witness() {
        assert!(!delegated_witness_wanted(
            true,
            true,
            Some(12137),
            ArmRequest::Off
        ));
        assert!(!delegated_witness_wanted(
            true,
            true,
            Some(12137),
            ArmRequest::Default
        ));
        assert!(!delegated_witness_wanted(true, true, None, ArmRequest::Off));
    }

    #[test]
    fn armed_unstacked_delegated_ship_still_builds_the_witness() {
        assert!(delegated_witness_wanted(
            true,
            true,
            None,
            ArmRequest::Default
        ));
        assert!(!delegated_witness_wanted(
            false,
            true,
            None,
            ArmRequest::Default
        ));
        assert!(!delegated_witness_wanted(
            true,
            false,
            None,
            ArmRequest::Default
        ));
    }
}
