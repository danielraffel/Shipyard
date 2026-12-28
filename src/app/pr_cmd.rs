use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use serde_json::Value;

use super::{
    CliFailure,
    branch_cmd::detect_repo_from_remote,
    ship_cmd::{ShipCommandArgs, ShipInvocation, ship_command},
};
use crate::config::LoadedConfig;
use crate::gate_scripts::{
    GateScript, GateScriptNotFound, SKILL_SYNC, VERSION_BUMP, VERSIONING_CONFIG, resolve,
};
use crate::gh::{GhAuthPolicy, GhClient, GhSupervision};
use crate::paths::RuntimePaths;
use crate::pr_fold;
use crate::pr_next_steps::NextSteps;
use crate::writer_domain_lease::LeasedStderr;

mod fold;
mod implicit_stack;
pub(super) use implicit_stack::refuse_implicit_stack;

// A CLI argument bag: one bool per user-facing flag is the shape the
// command line already has, and grouping them into sub-structs would
// only move the flags further from the flags they mirror.
#[allow(clippy::struct_excessive_bools)]
pub(super) struct PrCommandArgs {
    pub(super) base: String,
    pub(super) allow_unreachable_targets: bool,
    /// Proceed even when this host has not converged to the declared fleet epoch.
    pub(super) allow_fleet_epoch_drift: bool,
    /// Runner labels whose unserved verdict the operator waived.
    pub(super) allow_unserved_lanes: Vec<String>,
    /// Workflow paths whose trigger fault the operator waived.
    pub(super) allow_unreachable_triggers: Vec<String>,
    /// Skip the landability gate for this invocation.
    pub(super) skip_landability: bool,
    /// The retired `--stacked` flag, which named no parent; it now refuses.
    pub(super) stacked: bool,
    /// `--stacked-on <n>`: the author intends a pull request stacked on open
    /// pull request `n`, whose head branch is the non-default base.
    pub(super) stacked_on: Option<u64>,
    /// `--not-stacked`: this branch deliberately carries another open pull
    /// request's commits while targeting the configured base.
    pub(super) not_stacked: bool,
    pub(super) refuse_no_patch: bool,
    pub(super) refuse_oversize: bool,
    pub(super) skip_targets: Vec<String>,
    /// Opt-in targets to validate in addition to the default set.
    pub(super) targets: Vec<String>,
    pub(super) skip_bump: Vec<String>,
    pub(super) bump_reason: Option<String>,
    pub(super) skip_skill_update: Vec<String>,
    pub(super) skill_reason: Option<String>,
    /// Forwarded to `ship`: adopt the current head SHA on recorded-state drift
    /// (amend / force-push) instead of failing. See Shipyard #346.
    pub(super) adopt_head: bool,
    pub(super) workstream_id: Option<String>,
    pub(super) context_url: Option<String>,
    pub(super) steward_handoff_preference: StewardHandoffPreference,
    pub(super) python_command: Option<PathBuf>,
    /// Arm GitHub-native auto-merge on the pull request once `ship` knows it.
    /// Cleared by `--no-arm`.
    pub(super) arm_auto_merge: super::cli::ArmRequest,
    /// `--arm` was passed explicitly (arming is also the default).
    pub(super) explicit_arm: bool,
    /// Sibling branches whose own commits are carried onto this branch first.
    pub(super) fold: Vec<String>,
    /// Forwarded to `ship`: the whole body of a newly opened pull request.
    pub(super) body: Option<String>,
    /// Forwarded to `ship`: text appended to the pull request body once.
    pub(super) body_append: Option<String>,
    /// Advisory pre-review, run after folding and trailer amends so its
    /// footer names the head that is actually submitted.
    pub(super) pre_review: Option<super::pre_review::PreReviewRun>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StewardHandoffPreference {
    ProjectDefault,
    Disabled,
}

struct PrGates {
    skill_sync: PathBuf,
    version_bump: PathBuf,
    versioning_config: PathBuf,
}

/// Issue #301 (1/3): strip a leading `origin/` from `--base` so both
/// `--base main` and `--base origin/main` work. Without this, the two
/// `format!("origin/{base}")` sites below double-prefix the value into
/// `origin/origin/main`, which fails the skill-sync `git diff origin/
/// origin/main..HEAD` call with a Python traceback. Multi-remote setups
/// should still pass the bare branch name; arbitrary prefixes are NOT
/// stripped (we only special-case the `origin` remote because that's
/// what Shipyard appends internally).
fn normalize_base(input: &str) -> &str {
    input.strip_prefix("origin/").unwrap_or(input)
}

/// Refuse a pull request opened against a base the configured base branch is
/// not, unless the author says they meant it.
///
/// The cheapest detector in this design, and on its own it catches the shape
/// of the 2026-09-14 incident **at open time**: the base is an argument, the
/// workflow is in the checkout, and nothing about the question needs the pull
/// request to exist. Every input is local, so this costs zero API calls.
///
/// No stacking by default: a non-default base proceeds only with
/// `--stacked-on <n>`, naming the parent pull request. With it the guard still
/// prints the verdict, because the author needs to know at open time that the
/// gate fires only after a retarget **and** a push, not after the retarget
/// alone.
fn stacked_base_guard<W: Write>(
    args: &PrCommandArgs,
    config: &LoadedConfig,
    cwd: &Path,
    stdout: &mut W,
) -> Result<(), CliFailure> {
    let configured = crate::landability::gate::resolve_base(config);
    if args.base == configured {
        if let Some(parent) = args.stacked_on {
            return Err(CliFailure::new(
                2,
                format!(
                    "--stacked-on {parent} needs --base set to #{parent}'s head branch; \
                     `{configured}` is the configured base branch, so this pull request would \
                     not be stacked. No pull request was created."
                ),
            ));
        }
        return Ok(());
    }

    if args.stacked_on.is_none() && release_base_notice(args, config, &configured, stdout)? {
        return Ok(());
    }
    let contexts = shipyard_and_config_contexts(config, cwd, &args.base);
    let verdict = describe_stacked_base(config, cwd, &args.base, &configured, &contexts);
    writeln!(stdout, "{verdict}").map_err(|error| CliFailure::new(1, error.to_string()))?;

    if args.stacked_on.is_some() {
        return Ok(());
    }
    let integration = integration_bases(config);
    if let Some(pattern) = integration
        .iter()
        .find(|pattern| crate::head_approval::glob_match(pattern, &args.base))
    {
        writeln!(
            stdout,
            "▸ `{}` is an integration base (`{pattern}` in [ship] {INTEGRATION_BASES_KEY}); \
             proceeding unstacked",
            args.base
        )
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
        return Ok(());
    }
    let retired = if args.stacked {
        " --stacked no longer suffices: a stacked pull request must name its parent."
    } else {
        ""
    };
    Err(CliFailure::new(
        crate::landability::EXIT_TRIGGER_UNREACHABLE,
        format!(
            "--base `{}` is not the configured base branch `{configured}`. No pull request was \
             created.{retired} Open it against `{configured}` once its parent lands, or pass \
             --stacked-on <n> (the open pull request whose head branch is `{}`) if you intend a \
             stacked pull request that stays unchecked until it is retargeted; the verdict above \
             says what its gate will do.",
            args.base, args.base
        ),
    ))
}

/// Print the release-base classification `shipyard wait pr --state
/// actionable` will give this pull request, when `--base` matches
/// `[merge_steward] release_bases`; true when it did. Patterns only: the
/// guard makes no API call, so a base only a ruleset marks as a release base
/// is classified once the pull request exists.
fn release_base_notice<W: Write>(
    args: &PrCommandArgs,
    config: &LoadedConfig,
    configured: &str,
    stdout: &mut W,
) -> Result<bool, CliFailure> {
    let policy = crate::release_base::ReleaseBasePolicy::from_config(config)
        .map_err(|error| CliFailure::new(2, format!("{error}. No pull request was created.")))?;
    let Some(pattern) = policy.matching_pattern(&args.base) else {
        return Ok(false);
    };
    let next =
        super::merge_steward_cmd::next_action::NextAction::release_base(&args.base, configured);
    writeln!(
        stdout,
        "▸ release base: `{base}` matches {source}; it is not a stack. `shipyard wait pr \
         <n> --state actionable` will read `blocked_on: release_base:{base}`, next_action \
         ({actor}, stop={stop}): {action}",
        base = args.base,
        source = crate::release_base::ReleaseSource::Pattern(pattern.to_owned()).describe(),
        actor = next.actor.as_str(),
        stop = next.stop,
        action = next.action,
    )
    .map_err(|error| CliFailure::new(1, error.to_string()))?;
    Ok(true)
}

/// The `[ship]` key listing long-lived integration bases (`develop/*`,
/// `release/*`) a pull request may target without being a stack.
const INTEGRATION_BASES_KEY: &str = "integration_bases";

/// Integration bases when `[ship] integration_bases` is not set.
const DEFAULT_INTEGRATION_BASES: [&str; 2] = ["develop/*", "release/*"];

/// The configured integration-base patterns (`*` within one path segment,
/// `**` across segments); the defaults when the key is absent, none when it
/// is an empty list. Non-string entries are ignored.
fn integration_bases(config: &LoadedConfig) -> Vec<String> {
    match config
        .get(&format!("ship.{INTEGRATION_BASES_KEY}"))
        .and_then(toml::Value::as_array)
    {
        Some(patterns) => patterns
            .iter()
            .filter_map(toml::Value::as_str)
            .map(str::to_owned)
            .collect(),
        None => DEFAULT_INTEGRATION_BASES
            .iter()
            .map(|pattern| (*pattern).to_owned())
            .collect(),
    }
}

/// The text `--stacked-on <n>` adds to the pull request body, so a reader
/// sees at open time that this head cannot be reviewed or gated yet.
fn stacked_body_note(parent: u64, base: &str, configured: &str) -> String {
    format!(
        "**Stacked on #{parent}** (`{base}`), labelled `{prefix}{parent}`. Required checks \
         do not run on a stacked head, so this pull request cannot be reviewed or admitted \
         yet. Once #{parent} merges, \
         it is retargeted onto `{configured}`, `{configured}` is merged in and pushed once; \
         review starts from that head.",
        prefix = super::merge_steward_cmd::STACKED_LABEL_PREFIX,
    )
}

/// Check, from the parent's REST pull request, that `--stacked-on <n>` names
/// an open same-repository pull request whose head branch is `--base`. Pure.
pub(super) fn check_stacked_parent(
    parent_json: &str,
    repo: &str,
    parent: u64,
    base: &str,
) -> Result<(), String> {
    let value: Value = serde_json::from_str(parent_json)
        .map_err(|error| format!("#{parent} is unreadable: {error}"))?;
    let state = value.get("state").and_then(Value::as_str).unwrap_or("");
    if state != "open" {
        return Err(format!(
            "#{parent} is not open ({}); open this pull request against the configured base \
             instead",
            if state.is_empty() {
                "state unknown"
            } else {
                state
            }
        ));
    }
    let head = value
        .pointer("/head/ref")
        .and_then(Value::as_str)
        .unwrap_or("");
    let head_repo = value
        .pointer("/head/repo/full_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !head_repo.eq_ignore_ascii_case(repo) {
        return Err(format!(
            "#{parent}'s head is in `{head_repo}`, not `{repo}`; a stack needs a same-repository \
             parent"
        ));
    }
    if head != base {
        return Err(format!(
            "#{parent}'s head branch is `{head}`, not --base `{base}`"
        ));
    }
    Ok(())
}

/// Read the parent pull request and run [`check_stacked_parent`]; before any
/// side effect, so a wrong `--stacked-on` creates nothing.
fn verify_stacked_parent(
    config: &LoadedConfig,
    cwd: &Path,
    parent: u64,
    base: &str,
) -> Result<(), CliFailure> {
    let refuse = |detail: String| {
        CliFailure::new(
            2,
            format!("--stacked-on {parent}: {detail}. No pull request was created."),
        )
    };
    let repo = detect_repo_from_remote(cwd, None)
        .ok_or_else(|| refuse("no GitHub origin remote to read the parent from".to_owned()))?;
    let actions = crate::cloud::GitHubActions::from_loaded_config(cwd, config);
    let raw = actions
        .run_gh(&["api".to_owned(), format!("repos/{repo}/pulls/{parent}")])
        .map_err(|error| refuse(format!("#{parent} is unreadable: {error}")))?;
    check_stacked_parent(&raw, &repo, parent, base).map_err(refuse)
}

/// Required contexts from config alone, for the open-time verdict.
fn shipyard_and_config_contexts(
    config: &LoadedConfig,
    cwd: &Path,
    base: &str,
) -> Vec<crate::landability::reach::RequiredContext> {
    let mut out: Vec<crate::landability::reach::RequiredContext> = Vec::new();
    let mut push = |name: String, source: &str| {
        if out.iter().any(|entry| entry.name == name) {
            return;
        }
        out.push(crate::landability::reach::RequiredContext {
            name,
            // Nothing was read from GitHub here; protection is unknown, and
            // `protection_readable: false` below keeps that from being
            // rendered as an R0 finding.
            protected: true,
            shipyard_source: Some(source.to_owned()),
        });
    };
    for context in crate::landability::gate::configured_contexts(config) {
        push(context, "[governance] required_status_checks");
    }
    for (context, _) in crate::landability::gate::shipyard_required_contexts(config, cwd, base) {
        push(context, "[merge] require_platforms");
    }
    out
}

/// Render what each required context's trigger will do on this base.
fn describe_stacked_base(
    config: &LoadedConfig,
    cwd: &Path,
    base: &str,
    configured: &str,
    contexts: &[crate::landability::reach::RequiredContext],
) -> String {
    use std::fmt::Write as _;

    let mut out = format!(
        "▸ stacked base: --base `{base}` is not the configured base branch `{configured}`\n"
    );
    if contexts.is_empty() {
        out.push_str(
            "    no required contexts are configured, so nothing can be said about what will \
             run — which is not the same as nothing being wrong\n",
        );
        return out;
    }

    let mut warnings = Vec::new();
    let mut extra: Vec<String> =
        crate::landability::gate::shipyard_required_contexts(config, cwd, base)
            .into_iter()
            .map(|(_, path)| path)
            .collect();
    extra.sort_unstable();
    extra.dedup();
    let workflows = crate::landability::gate::read_workflows_under_test_public(
        config,
        cwd,
        base,
        &extra,
        &mut warnings,
    );
    let changed = crate::landability::gate::changed_paths(cwd, base).unwrap_or_default();
    let input = crate::landability::reach::ReachInput {
        contexts,
        workflows: &workflows,
        base,
        changed_paths: &changed,
        // No protection read happened, so R0 must not be inferred.
        protection_readable: false,
        evidence: None,
        allow_unreachable: &[],
    };
    for assessment in crate::landability::reach::assess_reachability(&input) {
        let _ = writeln!(
            out,
            "    [{}] {} <- {}",
            assessment.verdict.as_str(),
            assessment.context,
            assessment.workflow.as_deref().unwrap_or("(no producer)")
        );
        if let Some(clause) = &assessment.clause {
            let _ = writeln!(out, "        {clause}");
        }
        for remedy in &assessment.remedies {
            let _ = writeln!(out, "        - {remedy}");
        }
    }
    out
}

#[allow(clippy::too_many_lines)]
pub(super) fn pr_command<W: Write>(
    mut args: PrCommandArgs,
    config: &LoadedConfig,
    cwd: &Path,
    runtime_paths: &RuntimePaths,
    json_mode: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    // Keep PR preparation messages out of the JSON envelope from ship.
    let mut progress = LeasedStderr;
    let mut messages: &mut dyn Write = if json_mode { &mut progress } else { stdout };
    // `clone_into(&mut args.base)` would alias-violate because the source
    // slice points INTO args.base; introduce a temporary to decouple.
    let normalized = normalize_base(&args.base).to_owned();
    args.base = normalized;

    // Before ANY side effect — no trailer, no bump, no push, no pull request.
    stacked_base_guard(&args, config, cwd, &mut messages)?;
    if let Some(parent) = args.stacked_on {
        verify_stacked_parent(config, cwd, parent, &args.base)?;
        let note = stacked_body_note(
            parent,
            &args.base,
            &crate::landability::gate::resolve_base(config),
        );
        args.body_append = Some(match args.body_append.take() {
            Some(text) => format!("{note}\n\n{text}"),
            None => note,
        });
    }

    if !args.skip_bump.is_empty() && args.bump_reason.is_none() {
        return Err(CliFailure::new(
            2,
            "--skip-bump requires --bump-reason \"...\".",
        ));
    }
    if !args.skip_skill_update.is_empty() && args.skill_reason.is_none() {
        return Err(CliFailure::new(
            2,
            "--skip-skill-update requires --skill-reason \"...\".",
        ));
    }
    if args.steward_handoff_preference == StewardHandoffPreference::Disabled
        && (args.workstream_id.is_some() || args.context_url.is_some())
    {
        return Err(CliFailure::new(
            2,
            "--no-steward-handoff conflicts with --workstream-id/--context-url.",
        ));
    }

    let fold_start = if args.fold.is_empty() {
        None
    } else {
        Some(git_output(cwd, &["rev-parse", "HEAD"]).map_err(|error| CliFailure::new(2, error))?)
    };
    if !args.fold.is_empty() {
        let folded = fold::fold_branches(cwd, &args.base, &args.fold)
            .map_err(|error| CliFailure::new(2, format!("--fold: {error}")))?;
        for branch in folded {
            record_followed_advice(cwd, runtime_paths, &branch.branch);
            writeln!(
                messages,
                "▸ Folded {}: {} commit(s) picked, {} already here, {} version bump(s) left behind",
                branch.branch, branch.picked, branch.skipped_present, branch.skipped_bumps
            )
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        }
        writeln!(
            messages,
            "▸ Close the folded branches' pull requests once this one merges; their commits ride here."
        )
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    }

    let counted_lines = enforce_size_after_fold(
        config,
        cwd,
        &args.base,
        args.stacked_on,
        fold_start.as_deref(),
    )?;

    let trailers = shortcut_trailers(&args);
    if !trailers.is_empty() {
        let added = append_trailers_to_tip(cwd, &trailers)
            .map_err(|error| CliFailure::new(2, error.to_string()))?;
        for trailer in added {
            writeln!(messages, "▸ Added trailer: {trailer}")
                .map_err(|error| CliFailure::new(1, error.to_string()))?;
        }
    }

    // The head is final here: folding and tip-trailer amends are done, and no
    // push, bump, pull request or body edit has happened yet.
    if let Some(run) = args.pre_review.take() {
        let result =
            super::pre_review::run(&run.options, &run.config, cwd, &args.base, &mut messages)
                .map_err(|error| CliFailure::new(1, error))?;
        if run.options.enforce && !result.blocking().is_empty() {
            return Err(CliFailure::new(
                1,
                format!(
                    "pre-review predicts {} blocking finding(s); refusing (--pre-review-enforce)",
                    result.blocking().len()
                ),
            ));
        }
        let footer = super::pre_review::footer(&result);
        args.body_append = Some(match args.body_append.take() {
            Some(existing) => format!("{footer}\n\n{existing}"),
            None => footer,
        });
    }

    let repo_root = git_output(cwd, &["rev-parse", "--show-toplevel"])
        .map(PathBuf::from)
        .map_err(|error| CliFailure::new(2, error))?;
    let gates = if pr_gates_opt_out(config, &repo_root)? {
        None
    } else {
        Some(resolve_pr_gates(&repo_root, config)?)
    };
    let python = args
        .python_command
        .as_deref()
        .map_or_else(|| PathBuf::from("python3"), Path::to_path_buf);

    warn_missing_release_bot_token(&mut messages, cwd, config);
    print_open_pr_advice(
        &mut messages,
        cwd,
        config,
        &args.base,
        counted_lines,
        runtime_paths,
    );
    if let Some(gates) = &gates {
        run_pr_gates(&mut messages, &python, gates, &repo_root, &args.base)?;
    } else {
        writeln!(
            messages,
            "▸ Skill-sync and version-bump gates skipped: this repository sets validation.pr_gates = false"
        )
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    }

    let steward_handoff =
        resolve_steward_handoff(&args, protected_base_auto_handoff(cwd, &args.base));
    let next_steps = observe_next_steps(config, cwd, &args.base);
    if args.explicit_arm
        && let Some(warning) = next_steps.arm_warning()
    {
        writeln!(messages, "{warning}").map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    writeln!(messages, "▸ Handing off to `shipyard ship`")
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    ship_command(
        ship_command_args(args, steward_handoff, next_steps),
        config,
        cwd,
        runtime_paths,
        json_mode,
        stdout,
    )
}

/// The `gh` binary override `shipyard pr` hands to `shipyard ship`: always none
/// in production, so `gh` resolves from the configured auth. Tests that drive
/// the whole `shipyard pr` command through the CLI dispatcher set a fake `gh`
/// per thread (a configured ambient `gh` must be a native executable, which a
/// scripted stub is not).
#[cfg(not(test))]
fn handoff_gh_command() -> Option<PathBuf> {
    None
}

#[cfg(test)]
thread_local! {
    pub(super) static TEST_HANDOFF_GH: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn handoff_gh_command() -> Option<PathBuf> {
    TEST_HANDOFF_GH.with(|gh| gh.borrow().clone())
}

/// The `shipyard ship` arguments `shipyard pr` hands off with. Kept separate so a
/// test can prove every CLI flag reaches the production ship invocation.
fn ship_command_args(
    args: PrCommandArgs,
    steward_handoff: Option<super::ship_cmd::ShipStewardHandoff>,
    next_steps: NextSteps,
) -> ShipCommandArgs {
    ShipCommandArgs {
        pr: None,
        base: args.base,
        auto_create_base: None,
        no_warm: false,
        resume_from: None,
        merge_command: None,
        merge_result: None,
        gh_command: handoff_gh_command(),
        pr_snapshot_file: None,
        allow_unreachable_targets: args.allow_unreachable_targets,
        allow_fleet_epoch_drift: args.allow_fleet_epoch_drift,
        allow_unserved_lanes: args.allow_unserved_lanes,
        allow_unreachable_triggers: args.allow_unreachable_triggers,
        skip_landability: args.skip_landability,
        skip_targets: args.skip_targets,
        targets: args.targets,
        adopt_head: args.adopt_head,
        steward_handoff,
        invocation: ship_invocation(args.refuse_no_patch, args.refuse_oversize),
        foreground: false,
        arm_auto_merge: args.arm_auto_merge,
        leave_unarmed: args.arm_auto_merge.leaves_unarmed(),
        body: args.body,
        body_append: args.body_append,
        stacked_on: args.stacked_on,
        not_stacked: args.not_stacked,
        next_steps: Some(next_steps),
    }
}

/// Read-only: how the base admits an approved head, for the next-steps block.
fn observe_next_steps(config: &LoadedConfig, cwd: &Path, base: &str) -> NextSteps {
    let Some(repo) = super::ship_cmd::git_repo_slug(cwd) else {
        return NextSteps::unavailable("no GitHub origin remote");
    };
    let actions = crate::cloud::GitHubActions::from_loaded_config(cwd, config);
    super::merge_steward_cmd::observe_next_steps(&actions, &repo, base)
}

/// The steward receipt `shipyard pr` writes, if any. `--no-arm` writes none:
/// a receipt hands the steward authority to enqueue the head.
fn resolve_steward_handoff(
    args: &PrCommandArgs,
    protected_default: bool,
) -> Option<super::ship_cmd::ShipStewardHandoff> {
    (args.steward_handoff_preference != StewardHandoffPreference::Disabled
        && args.arm_auto_merge != super::cli::ArmRequest::Off
        && (protected_default || args.workstream_id.is_some() || args.context_url.is_some()))
    .then(|| super::ship_cmd::ShipStewardHandoff {
        workstream_id: args.workstream_id.clone(),
        context_url: args.context_url.clone(),
    })
}

fn protected_base_auto_handoff(cwd: &Path, base: &str) -> bool {
    // Security policy must come from the protected base, never the PR branch:
    // otherwise an untrusted contribution could opt its own head into mutation.
    let spec = format!("origin/{base}:.shipyard/config.toml");
    git_output(cwd, &["show", &spec])
        .ok()
        .and_then(|contents| contents.parse::<toml::Table>().ok())
        .and_then(|table| table.get("merge_steward")?.get("auto_handoff")?.as_bool())
        .unwrap_or(false)
}

/// Whether this repository opted out of the skill-sync and version-bump gates.
///
/// A repository with none declares so with `[validation] pr_gates = false` in
/// its own config. Only an explicit boolean `false` counts, and only from a
/// layer the repository controls: the machine-global file applies to every
/// repository on the host and the local overlay is unreviewed, so either one
/// could switch a gated repository's gates off unseen. A setting there is
/// refused (exit 2). So is an opt-out in a repository whose gate scripts
/// resolve, since "no gates" and "gate scripts present" contradict each other.
/// Everywhere else a missing gate script stays a hard error, because it
/// usually means a moved path rather than a repository without gates.
fn pr_gates_opt_out(config: &LoadedConfig, repo_root: &Path) -> Result<bool, CliFailure> {
    let layers = config
        .layers_setting("validation.pr_gates")
        .map_err(|error| CliFailure::new(2, error.to_string()))?;
    if let Some(outside) = layers.iter().find(|layer| !layer.repository_controlled) {
        return Err(CliFailure::new(
            2,
            format!(
                "validation.pr_gates is set in {}, which this repository does not control. \
                 Only the repository's own .shipyard/config.toml may opt it out of its \
                 skill-sync and version-bump gates; remove the key there.",
                outside.path.display()
            ),
        ));
    }
    let Some(setting) = layers
        .last()
        .filter(|layer| layer.value.as_bool().is_some_and(|enabled| !enabled))
    else {
        return Ok(false);
    };
    for script in [SKILL_SYNC, VERSION_BUMP] {
        if let Ok(path) = resolve(script, repo_root, config) {
            return Err(CliFailure::new(
                2,
                format!(
                    "{} sets validation.pr_gates = false, but this repository has the gate \
                     script {}. A repository with gates must run them; remove the opt-out.",
                    setting.path.display(),
                    path.display()
                ),
            ));
        }
    }
    Ok(true)
}

fn resolve_pr_gates(repo_root: &Path, config: &LoadedConfig) -> Result<PrGates, CliFailure> {
    let missing = |script: GateScript, error: GateScriptNotFound| {
        let other = if script == SKILL_SYNC {
            VERSION_BUMP
        } else {
            SKILL_SYNC
        };
        let message = if resolve(other, repo_root, config).is_ok() {
            error.to_string()
        } else {
            format!(
                "{error}\n\n  A repository with no skill-sync or version-bump gates declares that \
                 instead, in its tracked .shipyard/config.toml:\n    [validation]\n    \
                 pr_gates = false\n  See docs/gate-scripts.md."
            )
        };
        CliFailure::new(2, message)
    };
    Ok(PrGates {
        skill_sync: resolve(SKILL_SYNC, repo_root, config)
            .map_err(|error| missing(SKILL_SYNC, error))?,
        version_bump: resolve(VERSION_BUMP, repo_root, config)
            .map_err(|error| missing(VERSION_BUMP, error))?,
        // `versioning.json` is required by both gates, but it is not itself a
        // gate. Do not suggest `pr_gates = false` when only this configuration
        // file is missing: that opt-out is rejected whenever either gate
        // resolves.
        versioning_config: resolve(VERSIONING_CONFIG, repo_root, config)
            .map_err(|error| CliFailure::new(2, error.to_string()))?,
    })
}

/// Resolve one unambiguous baseline before either gate runs. Failure must not
/// fall back to a moving branch tip or allow either gate to report success.
fn gate_base(repo_root: &Path, base: &str) -> Result<String, CliFailure> {
    let base_ref = format!("refs/remotes/origin/{base}");
    let sha = git_output(repo_root, &["merge-base", &base_ref, "HEAD"])
        .map_err(|error| CliFailure::new(2, format!("cannot resolve gate merge base: {error}")))?;
    if sha.is_empty() {
        return Err(CliFailure::new(
            2,
            "cannot resolve gate merge base: empty result",
        ));
    }
    Ok(sha)
}

fn run_pr_gates<W: Write>(
    stdout: &mut W,
    python: &Path,
    gates: &PrGates,
    repo_root: &Path,
    base: &str,
) -> Result<(), CliFailure> {
    let baseline = gate_base(repo_root, base)?;
    run_skill_sync(stdout, python, gates, repo_root, &baseline)?;
    run_version_bump(stdout, python, gates, repo_root, &baseline)
}

fn run_skill_sync<W: Write>(
    stdout: &mut W,
    python: &Path,
    gates: &PrGates,
    repo_root: &Path,
    base: &str,
) -> Result<(), CliFailure> {
    writeln!(stdout, "▸ Skill-sync check")
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let skill_output = Command::new(python)
        .arg(&gates.skill_sync)
        .args(["--base", base])
        .arg("--config")
        .arg(&gates.versioning_config)
        .arg("--mode=report")
        .current_dir(repo_root)
        .output()
        .map_err(|error| CliFailure::new(1, format!("failed to run skill-sync gate: {error}")))?;
    stdout
        .write_all(&skill_output.stdout)
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let _ = LeasedStderr.write_all(&skill_output.stderr);
    if !skill_output.status.success() {
        return Err(CliFailure::new(
            status_code(skill_output.status.code()),
            "skill-sync gate failed. Update the listed SKILL.md(s) or add a `Skill-Update: skip skill=<name> reason=\"...\"` trailer on the tip commit, then retry.",
        ));
    }
    Ok(())
}

fn run_version_bump<W: Write>(
    stdout: &mut W,
    python: &Path,
    gates: &PrGates,
    repo_root: &Path,
    base: &str,
) -> Result<(), CliFailure> {
    writeln!(stdout, "▸ Version-bump report")
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let version_output = Command::new(python)
        .arg(&gates.version_bump)
        .args(["--base", base])
        .arg("--config")
        .arg(&gates.versioning_config)
        .arg("--mode=report")
        .current_dir(repo_root)
        .output()
        .map_err(|error| CliFailure::new(1, format!("failed to run version-bump gate: {error}")))?;
    if !version_output.stdout.is_empty() {
        stdout
            .write_all(&version_output.stdout)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    let _ = LeasedStderr.write_all(&version_output.stderr);
    if !version_output.status.success() {
        return Err(CliFailure::new(
            status_code(version_output.status.code()),
            "version-bump gate failed; fix the bump and retry.",
        ));
    }
    Ok(())
}

fn status_code(code: Option<i32>) -> u8 {
    code.and_then(|value| u8::try_from(value).ok())
        .filter(|value| *value != 0)
        .unwrap_or(1)
}

fn shortcut_trailers(args: &PrCommandArgs) -> Vec<String> {
    let mut trailers = Vec::new();
    if let Some(reason) = &args.bump_reason {
        for surface in &args.skip_bump {
            trailers.push(format!("Version-Bump: {surface}=skip reason=\"{reason}\""));
        }
    }
    if let Some(reason) = &args.skill_reason {
        for skill in &args.skip_skill_update {
            trailers.push(format!(
                "Skill-Update: skip skill={skill} reason=\"{reason}\""
            ));
        }
    }
    trailers
}

#[derive(Debug)]
struct TrailerAmendError(String);

impl std::fmt::Display for TrailerAmendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for TrailerAmendError {}

fn append_trailers_to_tip(
    cwd: &Path,
    trailers: &[String],
) -> Result<Vec<String>, TrailerAmendError> {
    let index = crate::supervised::git_supervised()
        .args(["diff", "--cached", "--quiet"])
        .current_dir(cwd)
        .output()
        .map_err(|error| {
            TrailerAmendError(format!(
                "Couldn't probe git index - is this a git repo? {error}"
            ))
        })?;
    if !index.status.success() {
        return Err(TrailerAmendError(
            "Refusing to amend: staged changes would be folded into the tip commit. Commit, unstage (git reset), or stash them first, then re-run `shipyard pr` with the shortcut flags.".to_owned(),
        ));
    }

    let mut message = git_output(cwd, &["log", "-1", "--format=%B"]).map_err(|_| {
        TrailerAmendError(
            "Couldn't read tip commit message (is this a git repo with at least one commit?)."
                .to_owned(),
        )
    })?;
    let mut added = Vec::new();
    for trailer in trailers {
        if message.contains(trailer) {
            continue;
        }
        message = strip_conflicting_trailer(&message, trailer);
        message = interpret_trailer(cwd, &message, trailer)?;
        added.push(trailer.clone());
    }

    if added.is_empty() {
        return Ok(added);
    }

    let amend = crate::supervised::git_supervised()
        .args(["commit", "--amend", "--allow-empty", "-m", &message])
        .current_dir(cwd)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| TrailerAmendError(format!("git commit --amend failed: {error}")))?;
    if !amend.status.success() {
        return Err(TrailerAmendError(
            "git commit --amend failed. Commit manually or re-run without the trailer shortcut flags."
                .to_owned(),
        ));
    }
    Ok(added)
}

fn strip_conflicting_trailer(message: &str, new_trailer: &str) -> String {
    let Some((key, payload)) = new_trailer.split_once(':') else {
        return message.to_owned();
    };
    let key = key.trim();
    let payload = payload.trim();
    let target = if key == "Version-Bump" {
        payload
            .split_once('=')
            .map(|(surface, _)| surface.trim().to_owned())
    } else if key == "Skill-Update" {
        payload.split_once("skill=").and_then(|(_, after)| {
            after
                .split_whitespace()
                .next()
                .map(|name| name.trim_end_matches(',').trim_end_matches(';').to_owned())
        })
    } else {
        None
    };
    let Some(target) = target.filter(|target| !target.is_empty()) else {
        return message.to_owned();
    };

    let mut kept = Vec::new();
    for line in message.lines() {
        if trailer_line_conflicts(line, key, &target) {
            continue;
        }
        kept.push(line);
    }
    let mut stripped = kept.join("\n");
    if message.ends_with('\n') && !stripped.ends_with('\n') {
        stripped.push('\n');
    }
    stripped
}

fn trailer_line_conflicts(line: &str, key: &str, target: &str) -> bool {
    let Some((line_key, line_payload)) = line.split_once(':') else {
        return false;
    };
    if line_key.trim() != key {
        return false;
    }
    let payload = line_payload.trim();
    if key == "Version-Bump" {
        return payload
            .split_once('=')
            .is_some_and(|(surface, _)| surface.trim() == target);
    }
    if key == "Skill-Update"
        && let Some((_, after)) = payload.split_once("skill=")
        && let Some(skill) = after.split_whitespace().next()
    {
        return skill.trim_end_matches(',').trim_end_matches(';') == target;
    }
    false
}

fn interpret_trailer(
    cwd: &Path,
    message: &str,
    trailer: &str,
) -> Result<String, TrailerAmendError> {
    let mut child = crate::supervised::git_supervised()
        .args([
            "interpret-trailers",
            "--if-exists",
            "addIfDifferent",
            "--trailer",
            trailer,
        ])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            TrailerAmendError(format!(
                "git interpret-trailers rejected trailer '{trailer}': {error}"
            ))
        })?;
    child
        .stdin
        .as_mut()
        .ok_or_else(|| TrailerAmendError("failed to open git stdin".to_owned()))?
        .write_all(message.as_bytes())
        .map_err(|error| TrailerAmendError(format!("failed to write trailer input: {error}")))?;
    let output = child.wait_with_output().map_err(|error| {
        TrailerAmendError(format!("git interpret-trailers failed to finish: {error}"))
    })?;
    if !output.status.success() {
        return Err(TrailerAmendError(format!(
            "git interpret-trailers rejected trailer '{trailer}'. Check the trailer format."
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn warn_missing_release_bot_token<W: Write>(stdout: &mut W, cwd: &Path, config: &LoadedConfig) {
    let Some(repo) = detect_repo_from_remote(cwd, None) else {
        return;
    };
    let Ok(client) = GhClient::from_loaded_config(config) else {
        return;
    };
    let Ok(mut command) =
        client.prepare_command(cwd, None, GhSupervision::Supervised, GhAuthPolicy::Default)
    else {
        return;
    };
    let Ok(output) = command
        .args([
            "api",
            &format!("repos/{repo}/actions/secrets"),
            "--paginate",
        ])
        .output()
    else {
        return;
    };
    if !output.status.success() {
        return;
    }
    let Ok(data) = serde_json::from_slice::<Value>(&output.stdout) else {
        return;
    };
    let has_token = data
        .get("secrets")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|secret| {
                secret.get("name").and_then(Value::as_str) == Some("RELEASE_BOT_TOKEN")
            })
        });
    if !has_token {
        let _ = writeln!(
            stdout,
            "▸ Heads-up: RELEASE_BOT_TOKEN secret is missing on this repo.\n         Auto-release will tag but the binary release workflow won't fire.\n         See `shipyard doctor` for the one-time setup steps."
        );
    }
}

/// Diagnose the current agent's open pull requests before opening another.
fn print_open_pr_advice<W: Write>(
    messages: &mut W,
    cwd: &Path,
    config: &LoadedConfig,
    base: &str,
    counted_lines: usize,
    paths: &RuntimePaths,
) {
    let Some(session) = pr_fold::current_session(|name| std::env::var(name).ok()) else {
        return;
    };
    let mut warn = |line: &str| {
        let _ = writeln!(messages, "{line}");
    };
    let actions = crate::cloud::GitHubActions::from_loaded_config(cwd, config);
    if let Err(error) = open_pr_advice(
        actions,
        cwd,
        config,
        base,
        counted_lines,
        paths,
        &session,
        &mut warn,
    ) {
        warn(&format!("▸ Open PR check skipped: {error}"));
    }
}

/// Record that this branch took in `fold`, when an earlier run advised it.
/// The count is a measurement, so a failure to write it stops nothing.
fn record_followed_advice(cwd: &Path, paths: &RuntimePaths, fold: &str) {
    if let Some(repo) = detect_repo_from_remote(cwd, None)
        && let Ok(branch) = git_output(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
    {
        let _ = pr_fold::Ledger::at(&paths.state_dir).followed(&repo, &branch, fold);
    }
}

#[allow(clippy::too_many_arguments)] // The branch, its size and the places to read and write.
pub(super) fn open_pr_advice(
    actions: crate::cloud::GitHubActions,
    cwd: &Path,
    config: &LoadedConfig,
    base: &str,
    counted_lines: usize,
    paths: &RuntimePaths,
    session: &str,
    warn: &mut impl FnMut(&str),
) -> Result<(), String> {
    let repo = detect_repo_from_remote(cwd, None).ok_or("no GitHub origin remote")?;
    let branch = git_output(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    let deadline = std::time::Instant::now() + PR_ADVICE_TIME_LIMIT;
    let actions = actions.with_absolute_deadline(deadline);
    let raw = actions
        .run_gh(&[
            "api".to_owned(),
            open_prs_endpoint(&repo, base),
            "--paginate".to_owned(),
            "--slurp".to_owned(),
        ])
        .map_err(|error| error.to_string())?;
    let pages: Vec<Value> = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
    if pages.iter().any(|page| !page.is_array()) {
        return Err("open PR list is not an array of pages".to_owned());
    }
    let open: Vec<_> = pages.iter().flat_map(pr_fold::parse_open_prs).collect();
    let overdue = repair_deadline_candidates(&open, session, chrono::Utc::now());
    let default_base = pages
        .iter()
        .filter_map(Value::as_array)
        .flatten()
        .find_map(|pr| {
            pr.pointer("/base/repo/default_branch")
                .and_then(Value::as_str)
        });
    if default_base == Some(base) {
        warn_overdue_repairs(
            &repo,
            &overdue,
            || std::time::Instant::now() >= deadline,
            |number| {
                super::merge_steward_cmd::pr_next_action_snapshot_for_base(
                    &actions,
                    &paths.state_dir,
                    &paths.global_dir,
                    &repo,
                    number,
                    Some(base),
                )
            },
            warn,
        );
    } else if default_base.is_none() && !overdue.is_empty() {
        warn("▸ Repair deadline scan incomplete. The repository default branch is unavailable.");
    }
    let noise = fold_noise(config);
    let diff = git_output(
        cwd,
        &["diff", "--name-only", &format!("origin/{base}...HEAD")],
    )?;
    let here = pr_fold::Here {
        branch,
        families: pr_fold::families(diff.lines(), &noise),
        files: diff.lines().count(),
        lines: counted_lines,
    };
    if here.families.is_empty() {
        return Ok(());
    }
    let now = chrono::Utc::now();
    let candidates: Vec<_> = pages
        .iter()
        .flat_map(|page| pr_fold::siblings(page, &repo, session, &here.branch, now))
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    let policy = crate::pr::PrSizePolicy::from_base_ref(config, cwd, base)
        .map_err(|error| error.to_string())?;
    let read = |number: u64| -> Result<Value, String> {
        let raw = actions
            .run_gh(&sibling_query(&repo, number))
            .map_err(|error| error.to_string())?;
        serde_json::from_str(&raw).map_err(|error| error.to_string())
    };
    let ledger = pr_fold::Ledger::at(&paths.state_dir);
    print_fold_advice(
        &here,
        &candidates,
        &repo,
        &noise,
        &policy,
        &ledger,
        &read,
        warn,
    );
    Ok(())
}

/// Paths that say nothing about which changes belong together.
fn fold_noise(config: &LoadedConfig) -> Vec<String> {
    config
        .get(pr_fold::NOISE_CONFIG_KEY)
        .and_then(toml::Value::as_array)
        .map_or_else(
            || {
                pr_fold::DEFAULT_NOISE_PATHS
                    .iter()
                    .map(|path| (*path).to_owned())
                    .collect()
            },
            |items| {
                items
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .map(str::to_owned)
                    .collect()
            },
        )
}

fn sibling_query(repo: &str, number: u64) -> Vec<String> {
    let (owner, name) = repo.split_once('/').unwrap_or((repo, ""));
    [
        "api",
        "graphql",
        "-f",
        &format!("query={}", pr_fold::SIBLING_QUERY),
        "-f",
        &format!("owner={owner}"),
        "-f",
        &format!("name={name}"),
        "-F",
        &format!("number={number}"),
    ]
    .map(str::to_owned)
    .to_vec()
}

#[allow(clippy::too_many_arguments)] // The two sides, the policy, the ledger and the reader.
fn print_fold_advice(
    here: &pr_fold::Here,
    candidates: &[pr_fold::OpenPr],
    repo: &str,
    noise: &[String],
    policy: &crate::pr::PrSizePolicy,
    ledger: &pr_fold::Ledger,
    read: &impl Fn(u64) -> Result<Value, String>,
    warn: &mut impl FnMut(&str),
) {
    let counted = |path: &str| !crate::pr::excluded_by_name(path, policy);
    let mut siblings = Vec::new();
    let mut unread = candidates.len().saturating_sub(PR_ADVICE_PR_LIMIT);
    for pr in candidates.iter().take(PR_ADVICE_PR_LIMIT) {
        match read(pr.number) {
            Ok(answer) => siblings.extend(pr_fold::Sibling::read(pr, &answer, noise, &counted)),
            Err(_) => unread += 1,
        }
    }
    let limit = policy.refuse_threshold;
    if let Some(sibling) = pr_fold::best(here, &siblings, limit, crate::pr::REVIEW_FILE_LIMIT) {
        warn(&pr_fold::advice(here, sibling, limit, ledger.tally(repo)));
        if let Err(error) = ledger.given(repo, &here.branch, &sibling.branch) {
            warn(&format!("▸ Fold advice not counted: {error}"));
        }
    }
    if unread > 0 {
        warn(&format!(
            "▸ Fold scan incomplete. {unread} other matching PR(s) were not checked."
        ));
    }
}

fn open_prs_endpoint(repo: &str, base: &str) -> String {
    let base = crate::pr::url_encode(base);
    format!("repos/{repo}/pulls?state=open&base={base}&per_page=100")
}

fn repair_deadline_candidates<'a>(
    open: &'a [pr_fold::OpenPr],
    session: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<&'a pr_fold::OpenPr> {
    let mut older: Vec<_> = open
        .iter()
        .filter(|pr| pr.session.as_deref() == Some(session))
        .filter(|pr| now - pr.created_at > chrono::Duration::hours(1))
        .collect();
    older.sort_by_key(|pr| (pr.created_at, pr.number));
    older.dedup_by_key(|pr| pr.number);
    older
}

const PR_ADVICE_PR_LIMIT: usize = 8;
const PR_ADVICE_TIME_LIMIT: std::time::Duration = std::time::Duration::from_secs(15);

fn warn_overdue_repairs(
    repo: &str,
    candidates: &[&pr_fold::OpenPr],
    expired: impl Fn() -> bool,
    snapshot: impl Fn(u64) -> Result<Value, String>,
    warn: &mut impl FnMut(&str),
) {
    for pr in candidates.iter().take(PR_ADVICE_PR_LIMIT) {
        if expired() {
            warn("▸ Repair deadline scan incomplete. GitHub read time limit reached.");
            return;
        }
        let snapshot = snapshot(pr.number);
        if expired() {
            warn("▸ Repair deadline scan incomplete. GitHub read time limit reached.");
            return;
        }
        match snapshot {
            Ok(snapshot) => {
                if let Some(warning) = repair_deadline_warning(repo, pr.number, &snapshot) {
                    warn(&warning);
                }
            }
            Err(_) => warn(&format!(
                "▸ Repair deadline unavailable for https://github.com/{repo}/pull/{}.",
                pr.number
            )),
        }
    }
    if candidates.len() > PR_ADVICE_PR_LIMIT {
        warn(&format!(
            "▸ Repair deadline scan incomplete. Checked the oldest {PR_ADVICE_PR_LIMIT} matching PRs."
        ));
    }
}

pub(super) fn repair_deadline_warning(repo: &str, number: u64, snapshot: &Value) -> Option<String> {
    use super::merge_steward_cmd::next_action::REPAIR_DEADLINE_EXCEEDED;

    let action = snapshot.pointer("/next_action/action")?.as_str()?;
    if snapshot.get("state")?.as_str()? != "OPEN"
        || !snapshot.get("blocked_on")?.as_str()?.starts_with("held:")
        || snapshot.pointer("/next_action/actor")?.as_str()? != "repair"
        || !action.starts_with(REPAIR_DEADLINE_EXCEEDED)
    {
        return None;
    }
    Some(format!(
        "▸ https://github.com/{repo}/pull/{number} {action}"
    ))
}

#[derive(Debug, serde::Serialize)]
struct NoPatchFile<'a> {
    filename: &'a str,
    additions: u64,
    deletions: u64,
}

/// Flag a missing or null patch only when GitHub supplies a status and all
/// three line counts. Removed files are exempt. Zero changes, additions, and
/// deletions on an added or modified file are treated as binary.
fn no_patch_file(file: &Value) -> Result<Option<NoPatchFile<'_>>, ()> {
    match file.get("patch") {
        Some(Value::String(_)) => return Ok(None),
        None | Some(Value::Null) => {}
        Some(_) => return Err(()),
    }
    let status = file.get("status").and_then(Value::as_str).ok_or(())?;
    let changes = file.get("changes").and_then(Value::as_u64).ok_or(())?;
    let additions = file.get("additions").and_then(Value::as_u64).ok_or(())?;
    let deletions = file.get("deletions").and_then(Value::as_u64).ok_or(())?;
    if status == "removed"
        || (matches!(status, "added" | "modified") && (changes, additions, deletions) == (0, 0, 0))
    {
        return Ok(None);
    }
    Ok(Some(NoPatchFile {
        filename: file.get("filename").and_then(Value::as_str).ok_or(())?,
        additions,
        deletions,
    }))
}

// The fleet-handbook scripts/pass-runner/review-workspace.py sets these limits.
// Additions and deletions exclude diff headers and context.
const REVIEW_LINE_LIMIT: u64 = 4_000;
const REVIEW_FILE_LIMIT: u64 = crate::pr::REVIEW_FILE_LIMIT as u64;

#[derive(Default)]
pub(super) struct PrCompareCheck {
    pub(super) no_patch_files: Vec<Value>,
    pub(super) no_patch_check_complete: bool,
    /// True only when every changed file was returned with both line counts,
    /// so the limits are established rather than merely not seen exceeded.
    pub(super) size_check_complete: bool,
    pub(super) oversize: Vec<ReviewLimitExceeded>,
}

#[derive(serde::Serialize)]
pub(super) struct ReviewLimitExceeded {
    unit: &'static str,
    actual: u64,
    limit: u64,
}

fn ship_invocation(refuse_no_patch: bool, refuse_oversize: bool) -> ShipInvocation {
    ShipInvocation::PrCommand {
        refuse_no_patch,
        refuse_oversize,
    }
}

pub(super) fn check_pr_patches(
    repo: &str,
    base: &str,
    head: &str,
    read: impl FnOnce(&[String]) -> Result<String, String>,
    mut warn: impl FnMut(&str),
) -> PrCompareCheck {
    // GitHub includes files only on the first compare page. Request a single
    // commit on that page since paging retrieves commits, not more files.
    let base = crate::required_check_policy::encode_path_segment(base);
    let path = format!("repos/{repo}/compare/{base}...{head}?per_page=1&page=1");
    let response = read(&["api".to_owned(), path])
        .and_then(|raw| serde_json::from_str::<Value>(&raw).map_err(|error| error.to_string()));
    let files = match response
        .as_ref()
        .map(|value| value.get("files").and_then(Value::as_array))
    {
        Ok(Some(files)) => files,
        result => {
            let detail = result
                .err()
                .map_or("response omitted the files array", String::as_str);
            warn(&format!(
                "warning: could not check GitHub per-file patches: {detail}"
            ));
            return PrCompareCheck::default();
        }
    };

    let complete = files.len() < 300;
    if !complete {
        warn(
            "warning: GitHub compare returned the 300-file cap; the per-file patch check could not see all changed files.",
        );
    }
    let mut unclassified = 0;
    let mut missing = Vec::new();
    let mut changed_lines = 0_u64;
    let mut unknown_counts = 0;
    for file in files {
        for key in ["additions", "deletions"] {
            if let Some(count) = file.get(key).and_then(Value::as_u64) {
                changed_lines = changed_lines.saturating_add(count);
            } else {
                unknown_counts += 1;
            }
        }
        match no_patch_file(file) {
            Ok(Some(finding)) => missing.push(finding),
            Ok(None) => {}
            Err(()) => unclassified += 1,
        }
    }
    if unclassified != 0 {
        warn(&format!(
            "warning: GitHub compare returned {unclassified} file row(s) with malformed or missing patch metadata; the per-file patch check has partial coverage."
        ));
    }
    for file in &missing {
        warn(&format!(
            "warning: {:?} (+{}/-{}): GitHub returns no per-file patch for this file, which usually blocks the fleet reviewer from verifying the diff and issuing a verdict. Generate the file at build time or split it.",
            file.filename, file.additions, file.deletions
        ));
    }
    if unknown_counts != 0 {
        warn(
            "warning: GitHub compare omitted valid line counts for some changes. The PR size check has partial coverage.",
        );
    }
    let mut oversize = Vec::new();
    for (unit, actual, limit) in [
        ("changed lines", changed_lines, REVIEW_LINE_LIMIT),
        ("changed files", files.len() as u64, REVIEW_FILE_LIMIT),
    ] {
        if actual > limit {
            warn(&format!(
                "warning: GitHub compare reports at least {actual} {unit}, above the fleet reviewer limit of {limit}. Split the PR into changes under about 2,500 changed lines each and within the file limit."
            ));
            oversize.push(ReviewLimitExceeded {
                unit,
                actual,
                limit,
            });
        }
    }
    PrCompareCheck {
        no_patch_files: missing
            .into_iter()
            .map(|file| serde_json::json!(file))
            .collect(),
        no_patch_check_complete: complete && unclassified == 0,
        size_check_complete: complete && unknown_counts == 0,
        oversize,
    }
}

/// Check the size policy on the branch as it will be opened, folds included.
/// An oversize refusal puts the branch back at `fold_start`, so a refused
/// `shipyard pr --fold` leaves no commits behind.
fn enforce_size_after_fold(
    config: &LoadedConfig,
    cwd: &Path,
    base: &str,
    stacked_on: Option<u64>,
    fold_start: Option<&str>,
) -> Result<usize, CliFailure> {
    match crate::pr::check_pr_size(config, cwd, base, stacked_on) {
        Ok(count) => Ok(count),
        Err(error) => {
            let mut message = error.to_string();
            if let Some(start) = fold_start {
                match git_output(cwd, &["reset", "--hard", "--quiet", start]) {
                    Ok(_) => message.push_str(" The folded commits were removed again."),
                    Err(reset) => {
                        message = format!(
                            "{message} Restoring the pre-fold commit {start} ALSO failed: {reset}"
                        );
                    }
                }
            }
            Err(CliFailure::new(2, message))
        }
    }
}

fn git_output(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = crate::supervised::git_supervised()
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("failed to run git {}: {error}", args.join(" ")))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::config::{LoadedConfig, LocalOverlaySource};
    #[cfg(unix)]
    use crate::identity::RuntimeMode;

    use super::*;

    #[test]
    fn open_pr_advice_encodes_the_base_query() {
        assert_eq!(
            open_prs_endpoint("o/r", "releases/dev&test%2Fstable"),
            "repos/o/r/pulls?state=open&base=releases%2Fdev%26test%252Fstable&per_page=100"
        );
    }

    #[test]
    fn repair_deadline_warning_checks_all_older_matching_prs() {
        let now = "2026-11-01T10:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let open: Vec<_> = (1..=6)
            .rev()
            .map(|number| pr_fold::OpenPr {
                number,
                branch: format!("branch-{number}"),
                created_at: now - chrono::Duration::minutes(if number == 5 { 30 } else { 120 }),
                session: Some(if number == 6 { "other" } else { "session" }.to_owned()),
            })
            .collect();
        let candidates = repair_deadline_candidates(&open, "session", now);
        assert_eq!(
            candidates.iter().map(|pr| pr.number).collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
    }

    #[test]
    fn repair_advice_reports_when_the_pr_read_limit_is_reached() {
        let open: Vec<_> = (1..=20)
            .map(|number| pr_fold::OpenPr {
                number,
                branch: format!("branch-{number}"),
                created_at: chrono::Utc::now() - chrono::Duration::hours(2),
                session: Some("session".to_owned()),
            })
            .collect();
        let mut lines = Vec::new();
        warn_overdue_repairs(
            "owner/repo",
            &repair_deadline_candidates(&open, "session", chrono::Utc::now()),
            || false,
            |_| Err("unavailable".to_owned()),
            &mut |line| lines.push(line.to_owned()),
        );
        assert_eq!(lines.len(), 9, "{lines:?}");
        assert!(
            lines.last().unwrap().contains("scan incomplete"),
            "{lines:?}"
        );
    }

    #[test]
    fn repair_advice_reports_a_timeout_inside_the_last_snapshot() {
        let pr = pr_fold::OpenPr {
            number: 42,
            branch: "hold".to_owned(),
            created_at: chrono::Utc::now() - chrono::Duration::hours(2),
            session: Some("session".to_owned()),
        };
        let expired = std::cell::Cell::new(false);
        let mut lines = Vec::new();
        warn_overdue_repairs(
            "owner/repo",
            &[&pr],
            || expired.get(),
            |_| {
                // A timed-out record read leaves the HOLD actionable with no deadline.
                expired.set(true);
                Ok(serde_json::json!({
                    "state": "OPEN",
                    "blocked_on": "held:release-path-review",
                    "next_action": {"actor": "repair", "action": "Fix the HOLD."}
                }))
            },
            &mut |line| lines.push(line.to_owned()),
        );
        assert!(
            lines.iter().any(|line| line.contains("scan incomplete")),
            "{lines:?}"
        );
    }

    #[test]
    fn fold_advice_reads_eight_siblings_and_counts_what_it_says() {
        let open: Vec<_> = (1..=20)
            .map(|number| pr_fold::OpenPr {
                number,
                branch: format!("branch-{number}"),
                created_at: chrono::Utc::now(),
                session: Some("session".to_owned()),
            })
            .collect();
        let read = |number: u64| {
            if number == 3 {
                return Err("timeout".to_owned());
            }
            Ok(serde_json::json!({"data": {"repository": {"pullRequest": {
                "state": "OPEN", "isInMergeQueue": number == 8, "reviewDecision": null,
                "comments": {"totalCount": 0, "nodes": []},
                "files": {"totalCount": 1, "nodes": [{"path": "src/app/a.rs", "additions": 9, "deletions": 1}]},
            }}}}))
        };
        let here = pr_fold::Here {
            branch: "here".to_owned(),
            families: pr_fold::families(["src/app/mod.rs"], &[]),
            files: 1,
            lines: 5,
        };
        let state = tempfile::tempdir().unwrap();
        let ledger = pr_fold::Ledger::at(state.path());
        let mut lines = Vec::new();
        print_fold_advice(
            &here,
            &open,
            "owner/repo",
            &[],
            &crate::pr::PrSizePolicy::default(),
            &ledger,
            &read,
            &mut |line| lines.push(line.to_owned()),
        );
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("#7 (branch-7)"), "{lines:?}");
        assert!(lines[0].contains("15 counted lines"), "{lines:?}");
        assert!(lines[1].contains("incomplete. 13 other"), "{lines:?}");
        assert_eq!(ledger.tally("owner/repo"), (1, 0));
    }

    #[cfg(unix)]
    #[test]
    fn folding_an_advised_branch_counts_as_followed() {
        let dir = tempfile::tempdir().expect("tempdir");
        git(dir.path(), &["init", "--quiet", "-b", "here"]);
        let url = "https://github.com/owner/repo.git";
        git(dir.path(), &["remote", "add", "origin", url]);
        for (key, value) in [("user.email", "t@example.test"), ("user.name", "t")] {
            git(dir.path(), &["config", key, value]);
        }
        let commit = [
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            "a",
        ];
        git(dir.path(), &commit);
        let paths = RuntimePaths::for_platform(
            crate::platform::Platform::current(),
            dir.path(),
            RuntimeMode::Shipyard,
        );
        fs::create_dir_all(&paths.state_dir).expect("state");
        let ledger = pr_fold::Ledger::at(&paths.state_dir);
        ledger
            .given("owner/repo", "here", "sibling")
            .expect("write");
        record_followed_advice(dir.path(), &paths, "another");
        assert_eq!(ledger.tally("owner/repo"), (1, 0));
        record_followed_advice(dir.path(), &paths, "sibling");
        assert_eq!(ledger.tally("owner/repo"), (1, 1));
    }

    #[test]
    fn repair_deadline_warning_only_names_an_overdue_open_pr() {
        let overdue = serde_json::json!({
            "state": "OPEN",
            "blocked_on": "held:review-verdict",
            "next_action": {"actor": "repair", "action": "repair-deadline-exceeded (due 2026-11-01T11:00:00Z). Fix it."}
        });
        let warning = repair_deadline_warning("owner/repo", 42, &overdue).expect("warning");
        assert!(warning.contains("https://github.com/owner/repo/pull/42"));
        assert!(warning.contains("Fix it."));
        let mut ci = overdue.clone();
        ci["blocked_on"] = Value::from("required_failed:macos");
        assert!(repair_deadline_warning("owner/repo", 42, &ci).is_none());
        for (state, action) in [
            ("MERGED", "repair-deadline-exceeded"),
            ("OPEN", "Repair due 2026-11-01T11:00:00Z."),
            ("OPEN", "CI is running."),
        ] {
            let row = serde_json::json!({
                "state": state,
                "blocked_on": "held:review-verdict",
                "next_action": {"actor": "repair", "action": action}
            });
            assert!(repair_deadline_warning("owner/repo", 42, &row).is_none());
        }
    }

    #[test]
    fn normalize_base_strips_origin_prefix() {
        // Both forms a CLAUDE.md-following user would type must resolve
        // to the same internal base. See issue #301 (1/3).
        assert_eq!(normalize_base("main"), "main");
        assert_eq!(normalize_base("origin/main"), "main");
        assert_eq!(normalize_base("origin/develop/foo"), "develop/foo");
        // Other remotes are NOT special-cased — pass the bare name.
        assert_eq!(normalize_base("upstream/main"), "upstream/main");
        // Defensive: empty / weird shapes pass through unchanged.
        assert_eq!(normalize_base(""), "");
        assert_eq!(normalize_base("origin/"), "");
    }

    #[test]
    fn no_patch_file_requires_known_counts_and_accepts_null_patch() {
        let mut file = serde_json::json!({
            "filename":"text.txt", "status":"modified", "changes":1,
            "additions":0, "deletions":1, "patch":null
        });
        let flagged = no_patch_file(&file)
            .expect("known fields")
            .expect("null text patch");
        assert_eq!(
            (flagged.filename, flagged.additions, flagged.deletions),
            ("text.txt", 0, 1)
        );
        file.as_object_mut().expect("file object").remove("changes");
        assert!(no_patch_file(&file).is_err());
        file["changes"] = Value::from(0);
        assert!(
            no_patch_file(&file).expect("known fields").is_some(),
            "all three counts must be zero"
        );
        file["deletions"] = Value::from(0);
        assert!(no_patch_file(&file).expect("known fields").is_none());
    }

    #[test]
    fn pr_patch_check_reports_a_non_string_patch_as_partial_coverage() {
        let mut warnings = Vec::new();
        let check = check_pr_patches(
            "o/r",
            "main",
            "head",
            |_| {
                Ok(serde_json::json!({
                "files": [
                    {"filename":"malformed.txt","status":"modified","changes":1,"additions":1,"deletions":0,"patch":7},
                    {"filename":"normal.txt","status":"modified","changes":1,"additions":1,"deletions":0,"patch":"+new"}
                ]
            }).to_string())
            },
            |warning| warnings.push(warning.to_owned()),
        );
        assert!(
            !check.no_patch_check_complete,
            "non-string patches must make coverage partial"
        );
        assert!(check.no_patch_files.is_empty());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("1 file row(s)"), "{warnings:?}");
        assert!(warnings[0].contains("partial coverage"), "{warnings:?}");
    }

    #[test]
    fn pr_command_forwards_each_refusal_flag_to_the_ship_invocation() {
        assert_eq!(
            ship_invocation(false, true),
            ShipInvocation::PrCommand {
                refuse_no_patch: false,
                refuse_oversize: true,
            }
        );
        assert_eq!(
            ship_invocation(true, false),
            ShipInvocation::PrCommand {
                refuse_no_patch: true,
                refuse_oversize: false,
            }
        );
    }

    #[test]
    fn pr_command_hands_each_refusal_flag_to_ship_command_args() {
        for (no_patch, oversize) in [(false, true), (true, false), (true, true), (false, false)] {
            let args = PrCommandArgs {
                refuse_no_patch: no_patch,
                refuse_oversize: oversize,
                ..pr_args()
            };
            let ship = ship_command_args(args, None, NextSteps::unavailable("test"));
            assert_eq!(
                ship.invocation,
                ShipInvocation::PrCommand {
                    refuse_no_patch: no_patch,
                    refuse_oversize: oversize,
                }
            );
        }
    }

    fn pr_args() -> PrCommandArgs {
        PrCommandArgs {
            base: String::from("main"),
            allow_unreachable_targets: false,
            allow_fleet_epoch_drift: false,
            allow_unserved_lanes: Vec::new(),
            allow_unreachable_triggers: Vec::new(),
            skip_landability: false,
            stacked: false,
            stacked_on: None,
            not_stacked: false,
            refuse_no_patch: false,
            refuse_oversize: false,
            skip_targets: Vec::new(),
            targets: Vec::new(),
            skip_bump: Vec::new(),
            bump_reason: None,
            skip_skill_update: Vec::new(),
            skill_reason: None,
            adopt_head: false,
            workstream_id: None,
            context_url: None,
            steward_handoff_preference: StewardHandoffPreference::ProjectDefault,
            python_command: None,
            arm_auto_merge: crate::app::cli::ArmRequest::Off,
            explicit_arm: false,
            fold: Vec::new(),
            body: None,
            body_append: None,
            pre_review: None,
        }
    }

    #[cfg(unix)]
    fn empty_config() -> LoadedConfig {
        LoadedConfig {
            data: toml::Table::new(),
            global_dir: PathBuf::from("/tmp/global"),
            project_dir: None,
            local_dir: None,
            local_overlay_source: LocalOverlaySource::None,
        }
    }

    fn config_from_toml(contents: &str, root: &Path) -> LoadedConfig {
        LoadedConfig {
            data: contents.parse::<toml::Table>().expect("config TOML"),
            global_dir: root.join("global"),
            project_dir: None,
            local_dir: None,
            local_overlay_source: LocalOverlaySource::None,
        }
    }

    #[cfg(unix)]
    fn git(cwd: &Path, args: &[&str]) {
        let output = crate::supervised::git_supervised()
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git spawn");
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn strips_conflicting_version_bump_trailer_only() {
        let message = "Title\n\nVersion-Bump: sdk=patch\nVersion-Bump: docs=skip reason=\"x\"\n";

        let stripped =
            strip_conflicting_trailer(message, "Version-Bump: sdk=skip reason=\"manual\"");

        assert!(!stripped.contains("Version-Bump: sdk=patch"));
        assert!(stripped.contains("Version-Bump: docs=skip"));
    }

    #[test]
    fn strips_conflicting_skill_trailer_on_token_boundary() {
        let message = "Title\n\nSkill-Update: skip skill=ci reason=\"x\"\nSkill-Update: skip skill=ci-tools reason=\"y\"\n";

        let stripped =
            strip_conflicting_trailer(message, "Skill-Update: skip skill=ci reason=\"new\"");

        assert!(!stripped.contains("skill=ci reason=\"x\""));
        assert!(stripped.contains("skill=ci-tools reason=\"y\""));
    }

    #[test]
    fn shortcut_trailers_require_reason_upstream_and_preserve_shape() {
        let args = PrCommandArgs {
            skip_bump: vec![String::from("sdk")],
            bump_reason: Some(String::from("manual bump later")),
            skip_skill_update: vec![String::from("ci")],
            skill_reason: Some(String::from("docs-only")),
            ..pr_args()
        };

        let trailers = shortcut_trailers(&args);

        assert_eq!(
            trailers,
            vec![
                String::from("Version-Bump: sdk=skip reason=\"manual bump later\""),
                String::from("Skill-Update: skip skill=ci reason=\"docs-only\"")
            ]
        );
    }

    /// A repository at `root` with the given config layers: machine-global,
    /// tracked project and an untracked local overlay.
    fn layered(
        root: &Path,
        global: Option<&str>,
        project: Option<&str>,
        local: Option<&str>,
    ) -> LoadedConfig {
        let write = |dir: PathBuf, contents: Option<&str>| {
            let contents = contents?;
            fs::create_dir_all(&dir).expect("layer dir");
            fs::write(dir.join("config.toml"), contents).expect("layer file");
            Some(dir)
        };
        let global_dir = root.join("global");
        fs::create_dir_all(&global_dir).expect("global dir");
        write(global_dir.clone(), global);
        LoadedConfig::load(
            Some(global_dir),
            write(root.join(".shipyard"), project),
            write(root.join(".shipyard.local"), local),
            LocalOverlaySource::Direct,
        )
        .expect("layered config")
    }

    const OPT_OUT: &str = "[validation]\npr_gates = false\n";

    #[test]
    fn only_an_explicit_false_in_the_repository_config_opts_out() {
        let root = tempfile::tempdir().expect("tempdir");
        let config = layered(root.path(), None, Some(OPT_OUT), None);
        assert!(pr_gates_opt_out(&config, root.path()).expect("opt-out"));
        for contents in [
            "",
            "[validation]\npr_gates = true\n",
            // A string is not the boolean: a typo must not turn the gates off.
            "[validation]\npr_gates = \"false\"\n",
            "[validation]\nskill_sync_script = \"scripts/sync.py\"\n",
        ] {
            let root = tempfile::tempdir().expect("tempdir");
            let config = layered(root.path(), None, Some(contents), None);
            assert!(
                !pr_gates_opt_out(&config, root.path()).expect("no opt-out"),
                "{contents:?} disabled the gates"
            );
        }
    }

    #[test]
    fn a_machine_global_opt_out_is_refused() {
        // It would switch off the gates of every repository on the host.
        let root = tempfile::tempdir().expect("tempdir");
        let config = layered(root.path(), Some(OPT_OUT), None, None);
        let error =
            pr_gates_opt_out(&config, root.path()).expect_err("global opt-out must be refused");
        assert_eq!(error.code, 2);
        assert!(error.message.contains("global"), "{}", error.message);
    }

    #[test]
    fn an_untracked_local_overlay_opt_out_is_refused() {
        let root = tempfile::tempdir().expect("tempdir");
        let config = layered(root.path(), None, None, Some(OPT_OUT));
        let error =
            pr_gates_opt_out(&config, root.path()).expect_err("local opt-out must be refused");
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains(".shipyard.local"),
            "{}",
            error.message
        );
    }

    #[test]
    fn an_opt_out_beside_gate_scripts_is_refused() {
        let root = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(root.path().join("tools/scripts")).expect("scripts dir");
        fs::write(root.path().join("tools/scripts/skill_sync_check.py"), "").expect("script");
        let config = layered(root.path(), None, Some(OPT_OUT), None);
        let error = pr_gates_opt_out(&config, root.path())
            .expect_err("an opt-out beside gate scripts must be refused");
        assert_eq!(error.code, 2);
        assert!(
            error.message.contains("skill_sync_check.py"),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_repository_without_gate_scripts_still_fails_unless_it_opts_out() {
        // The opt-out is a declaration, not a fallback: a repository that
        // keeps its gates and has lost a script still gets the hard error.
        let root = tempfile::tempdir().expect("tempdir");
        let error = resolve_pr_gates(root.path(), &config_from_toml("", root.path()))
            .err()
            .expect("missing scripts must fail");
        assert!(
            error.message.contains("skill_sync_check.py"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("pr_gates = false"),
            "the error must name the opt-out: {}",
            error.message
        );
    }

    #[test]
    fn a_missing_gate_does_not_suggest_opt_out_when_the_other_gate_exists() {
        for (present, missing) in [
            ("version_bump_check.py", "skill_sync_check.py"),
            ("skill_sync_check.py", "version_bump_check.py"),
        ] {
            let root = tempfile::tempdir().expect("tempdir");
            let scripts = root.path().join("tools/scripts");
            fs::create_dir_all(&scripts).expect("scripts dir");
            fs::write(scripts.join(present), "# gate\n").expect("gate script");

            let Err(error) = resolve_pr_gates(root.path(), &config_from_toml("", root.path()))
            else {
                panic!("one missing gate must fail");
            };
            assert!(error.message.contains(missing), "{}", error.message);
            assert!(
                !error.message.contains("pr_gates = false"),
                "{}",
                error.message
            );
        }
    }

    #[test]
    fn steward_handoff_is_project_default_or_cli_opt_in_with_opt_out() {
        let armed = || PrCommandArgs {
            arm_auto_merge: crate::app::cli::ArmRequest::Default,
            ..pr_args()
        };
        let automatic = resolve_steward_handoff(&armed(), true).expect("default");
        assert!(automatic.workstream_id.is_none());

        let explicit = PrCommandArgs {
            workstream_id: Some(String::from("GEN-7")),
            context_url: Some(String::from("https://linear.example/GEN-7")),
            ..armed()
        };
        let resolved = resolve_steward_handoff(&explicit, false).expect("explicit");
        assert_eq!(resolved.workstream_id.as_deref(), Some("GEN-7"));

        let contextual = PrCommandArgs {
            context_url: Some(String::from("https://linear.example/GEN-9")),
            ..armed()
        };
        let resolved =
            resolve_steward_handoff(&contextual, false).expect("context URL enables handoff");
        assert_eq!(
            resolved.context_url.as_deref(),
            Some("https://linear.example/GEN-9")
        );

        let disabled = PrCommandArgs {
            steward_handoff_preference: StewardHandoffPreference::Disabled,
            ..armed()
        };
        assert!(resolve_steward_handoff(&disabled, true).is_none());
    }

    /// `shipyard pr --no-arm` must not hand the head to a steward, which
    /// would enqueue it, whatever the project default says.
    #[test]
    fn no_arm_writes_no_steward_handoff() {
        let no_arm = PrCommandArgs {
            arm_auto_merge: crate::app::cli::ArmRequest::Off,
            ..pr_args()
        };
        assert!(resolve_steward_handoff(&no_arm, true).is_none());
        let explicit = PrCommandArgs {
            workstream_id: Some(String::from("GEN-7")),
            ..no_arm
        };
        assert!(resolve_steward_handoff(&explicit, true).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn auto_handoff_default_is_read_from_protected_origin_base() {
        let temp = tempfile::tempdir().expect("tempdir");
        let remote = temp.path().join("remote.git");
        let repo = temp.path().join("repo");
        git(temp.path(), &["init", "--bare", remote.to_str().unwrap()]);
        std::fs::create_dir_all(repo.join(".shipyard")).expect("config dir");
        git(&repo, &["init", "--initial-branch=main"]);
        git(&repo, &["config", "user.name", "test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        std::fs::write(
            repo.join(".shipyard/config.toml"),
            "[merge_steward]\nauto_handoff = true\n",
        )
        .expect("config");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "base"]);
        git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&repo, &["push", "-u", "origin", "main"]);
        git(&repo, &["checkout", "-b", "feature"]);
        std::fs::write(
            repo.join(".shipyard/config.toml"),
            "[merge_steward]\nauto_handoff = false\n",
        )
        .expect("untrusted branch config");

        assert!(protected_base_auto_handoff(&repo, "main"));
    }

    #[cfg(unix)]
    #[test]
    fn untrusted_branch_cannot_enable_auto_handoff() {
        let temp = tempfile::tempdir().expect("tempdir");
        let remote = temp.path().join("remote.git");
        let repo = temp.path().join("repo");
        git(temp.path(), &["init", "--bare", remote.to_str().unwrap()]);
        std::fs::create_dir_all(repo.join(".shipyard")).expect("config dir");
        git(&repo, &["init", "--initial-branch=main"]);
        git(&repo, &["config", "user.name", "test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        std::fs::write(
            repo.join(".shipyard/config.toml"),
            "[merge_steward]\nauto_handoff = false\n",
        )
        .expect("config");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "base"]);
        git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&repo, &["push", "-u", "origin", "main"]);
        git(&repo, &["checkout", "-b", "feature"]);
        std::fs::write(
            repo.join(".shipyard/config.toml"),
            "[merge_steward]\nauto_handoff = true\n",
        )
        .expect("untrusted branch config");

        assert!(!protected_base_auto_handoff(&repo, "main"));
    }

    /// Build a repository whose gate admits only `main`, with the real spectr
    /// `on:` block and a job whose rendered name is the required context.
    #[cfg(unix)]
    fn repo_with_main_only_gate(temp: &Path) -> PathBuf {
        let remote = temp.join("remote.git");
        let repo = temp.join("repo");
        git(temp, &["init", "--bare", remote.to_str().unwrap()]);
        fs::create_dir_all(repo.join(".github/workflows")).expect("workflow dir");
        fs::create_dir_all(repo.join(".shipyard")).expect("config dir");
        git(&repo, &["init", "--initial-branch=main"]);
        git(&repo, &["config", "user.name", "test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(
            repo.join(".github/workflows/gate.yml"),
            "on:\n  pull_request:\n    branches: [main]\n\njobs:\n  gate:\n    name: The \
             Gate\n    runs-on: ubuntu-latest\n",
        )
        .expect("workflow");
        fs::write(
            repo.join(".shipyard/config.toml"),
            "[ship]\nbase_branch = \"main\"\n\n[governance]\nrequired_status_checks = \
             [\"The Gate\"]\n\n[landability]\nworkflows = [\".github/workflows/gate.yml\"]\n",
        )
        .expect("config");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "base"]);
        git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&repo, &["push", "-u", "origin", "main"]);
        git(&repo, &["checkout", "-b", "feature/child"]);
        repo
    }

    #[cfg(unix)]
    fn config_at(repo: &Path) -> LoadedConfig {
        LoadedConfig::load_from_cwd(RuntimeMode::Isolated, repo).expect("config loads")
    }

    /// T9 — the stacked-base guard. The cheapest detector in the design: the
    /// base is an argument and the workflow is in the checkout, so this
    /// catches the 2026-09-14 shape at open time with zero API calls and
    /// before any side effect.
    #[cfg(unix)]
    #[test]
    fn t9_a_non_default_base_refuses_with_exit_8_and_creates_nothing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = repo_with_main_only_gate(temp.path());
        let config = config_at(&repo);
        let args = PrCommandArgs {
            base: String::from("feature/parent"),
            ..pr_args()
        };
        let mut out = Vec::new();

        let failure = stacked_base_guard(&args, &config, &repo, &mut out)
            .expect_err("a non-default base must refuse");

        assert_eq!(
            failure.code,
            crate::landability::EXIT_TRIGGER_UNREACHABLE,
            "exit 8, not 7: the remedy is on the pull request, not the fleet"
        );
        assert!(
            failure.message.contains("No pull request was created"),
            "{}",
            failure.message
        );
        let printed = String::from_utf8(out).expect("utf8");
        assert!(printed.contains("base_excluded"), "{printed}");
        assert!(printed.contains("branches: [main]"), "{printed}");
    }

    /// The control. Same instrument, same repository, the configured base.
    #[cfg(unix)]
    #[test]
    fn t9_control_the_configured_base_passes_the_guard_silently() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = repo_with_main_only_gate(temp.path());
        let config = config_at(&repo);
        let args = PrCommandArgs {
            base: String::from("main"),
            ..pr_args()
        };
        let mut out = Vec::new();

        stacked_base_guard(&args, &config, &repo, &mut out).expect("the control must pass");

        assert!(
            out.is_empty(),
            "the guard must say nothing on the configured base: {}",
            String::from_utf8_lossy(&out)
        );
    }

    /// `--stacked-on <n>` prints the same verdict and proceeds — the author
    /// needs to know at open time that the gate fires only after a retarget
    /// AND a push.
    #[cfg(unix)]
    #[test]
    fn t9_stacked_on_proceeds_but_still_prints_the_verdict() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = repo_with_main_only_gate(temp.path());
        let config = config_at(&repo);
        let args = PrCommandArgs {
            base: String::from("feature/parent"),
            stacked_on: Some(41),
            ..pr_args()
        };
        let mut out = Vec::new();

        stacked_base_guard(&args, &config, &repo, &mut out).expect("--stacked-on proceeds");

        let printed = String::from_utf8(out).expect("utf8");
        assert!(printed.contains("base_excluded"), "{printed}");
        assert!(
            printed.contains("edited"),
            "the permanent fix must be named: {printed}"
        );
    }

    /// The break line for T9: comparing against a literal instead of the
    /// configured base branch. With this, a repository whose base is not
    /// `main` stops being guarded at all.
    /// No stacking by default: the retired `--stacked` flag names no parent,
    /// so it no longer lets a non-default base through.
    #[cfg(unix)]
    #[test]
    fn the_retired_stacked_flag_alone_refuses_and_names_stacked_on() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = repo_with_main_only_gate(temp.path());
        let config = config_at(&repo);
        let args = PrCommandArgs {
            base: String::from("feature/parent"),
            stacked: true,
            ..pr_args()
        };
        let failure = stacked_base_guard(&args, &config, &repo, &mut Vec::new())
            .expect_err("--stacked without a parent must refuse");
        assert_eq!(failure.code, crate::landability::EXIT_TRIGGER_UNREACHABLE);
        assert!(
            failure.message.contains("--stacked-on <n>"),
            "{}",
            failure.message
        );
        assert!(
            failure.message.contains("--stacked no longer suffices"),
            "{}",
            failure.message
        );
    }

    /// `--stacked-on` on the configured base would label a pull request the
    /// steward then skips although nothing is stacked; refuse it.
    #[cfg(unix)]
    #[test]
    fn stacked_on_with_the_configured_base_refuses() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = repo_with_main_only_gate(temp.path());
        let config = config_at(&repo);
        let args = PrCommandArgs {
            base: String::from("main"),
            stacked_on: Some(41),
            ..pr_args()
        };
        let failure = stacked_base_guard(&args, &config, &repo, &mut Vec::new())
            .expect_err("--stacked-on main must refuse");
        assert_eq!(failure.code, 2);
        assert!(failure.message.contains("No pull request was created"));
    }

    /// Long-lived integration bases are not stacks: `develop/*` passes by
    /// default (`release/*` is a release base, announced as one), a configured list replaces the defaults,
    /// and an ordinary branch still refuses.
    #[cfg(unix)]
    #[test]
    fn integration_bases_pass_unstacked_by_default_and_are_configurable() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = repo_with_main_only_gate(temp.path());
        let config = config_at(&repo);
        let args = PrCommandArgs {
            base: "develop/next".to_owned(),
            ..pr_args()
        };
        let mut out = Vec::new();
        stacked_base_guard(&args, &config, &repo, &mut out)
            .unwrap_or_else(|failure| panic!("develop/next: {}", failure.message));
        let printed = String::from_utf8(out).expect("utf8");
        assert!(printed.contains("is an integration base"), "{printed}");
        // Control: an ordinary branch on the same instrument still refuses.
        let feature = PrCommandArgs {
            base: String::from("feature/parent"),
            ..pr_args()
        };
        assert!(stacked_base_guard(&feature, &config, &repo, &mut Vec::new()).is_err());

        fs::write(
            repo.join(".shipyard/config.toml"),
            "[ship]\nbase_branch = \"main\"\nintegration_bases = [\"train/**\"]\n",
        )
        .expect("config");
        let config = config_at(&repo);
        let train = PrCommandArgs {
            base: String::from("train/a/b"),
            ..pr_args()
        };
        stacked_base_guard(&train, &config, &repo, &mut Vec::new()).expect("configured pattern");
        let develop = PrCommandArgs {
            base: String::from("develop/next"),
            ..pr_args()
        };
        assert!(
            stacked_base_guard(&develop, &config, &repo, &mut Vec::new()).is_err(),
            "a configured list replaces the defaults"
        );
    }

    /// A release base is not a stack: `shipyard pr` says so before opening,
    /// with the same next action `shipyard wait pr --state actionable` gives,
    /// and never the stacked-base verdict or the retarget advice.
    #[cfg(unix)]
    #[test]
    fn a_release_base_is_announced_at_open_time_and_is_not_a_stack() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = repo_with_main_only_gate(temp.path());
        let config = config_at(&repo);
        let args = PrCommandArgs {
            base: "release/v1.0.10".to_owned(),
            ..pr_args()
        };
        let mut out = Vec::new();
        stacked_base_guard(&args, &config, &repo, &mut out)
            .unwrap_or_else(|failure| panic!("release base: {}", failure.message));
        let printed = String::from_utf8(out).expect("utf8");
        assert!(
            printed.contains("▸ release base: `release/v1.0.10`"),
            "{printed}"
        );
        assert!(
            printed.contains("blocked_on: release_base:release/v1.0.10"),
            "{printed}"
        );
        assert!(
            printed.contains("next_action (owner, stop=true)"),
            "{printed}"
        );
        assert!(!printed.contains("reviewer"), "{printed}");
        assert!(printed.contains("Don't retarget to `main`"), "{printed}");
        assert!(!printed.contains("stacked base"), "{printed}");

        // Control: a configured list replaces the default, and an unmatched
        // non-default base is still refused as a stack.
        fs::write(
            repo.join(".shipyard/config.toml"),
            "[ship]\nbase_branch = \"main\"\nintegration_bases = []\n[merge_steward]\nrelease_bases = [\"rel-*\"]\n",
        )
        .expect("config");
        assert!(
            stacked_base_guard(&args, &config_at(&repo), &repo, &mut Vec::new()).is_err(),
            "release/* is no longer a release base"
        );
    }

    fn parent_json(state: &str, head: &str, head_repo: &str) -> String {
        serde_json::json!({
            "state": state,
            "head": {"ref": head, "repo": {"full_name": head_repo}},
        })
        .to_string()
    }

    #[test]
    fn stacked_on_must_name_the_open_same_repo_pr_whose_head_is_the_base() {
        let ok = parent_json("open", "feature/parent", "Generous-Corp/pulp");
        assert_eq!(
            check_stacked_parent(&ok, "Generous-Corp/pulp", 41, "feature/parent"),
            Ok(())
        );
        let merged = parent_json("closed", "feature/parent", "Generous-Corp/pulp");
        assert!(
            check_stacked_parent(&merged, "Generous-Corp/pulp", 41, "feature/parent")
                .expect_err("closed parent")
                .contains("not open (closed)")
        );
        let other = parent_json("open", "feature/other", "Generous-Corp/pulp");
        assert!(
            check_stacked_parent(&other, "Generous-Corp/pulp", 41, "feature/parent")
                .expect_err("wrong head")
                .contains("`feature/other`, not --base `feature/parent`")
        );
        let fork = parent_json("open", "feature/parent", "someone/pulp");
        assert!(
            check_stacked_parent(&fork, "Generous-Corp/pulp", 41, "feature/parent")
                .expect_err("fork parent")
                .contains("same-repository")
        );
    }

    #[test]
    fn implicit_stack_refusal_names_count_parent_and_next_action() {
        let refusal = crate::app::merge_steward_cmd::Refusal {
            token: "carries_unapproved_commits:#13573".to_owned(),
            detail:
                "carries 3 commit(s) of #13573 not on main (abc); #13573's head is not approved"
                    .to_owned(),
        };
        assert_eq!(
            super::implicit_stack::implicit_stack_next_action(&refusal),
            "next_action: this branch carries 3 commits of #13573; target #13573's branch, wait for #13573 to land, or drop those commits"
        );
    }

    #[test]
    fn the_stacked_body_note_says_the_head_cannot_be_reviewed_yet() {
        let note = stacked_body_note(41, "feature/parent", "main");
        assert!(note.contains("Stacked on #41"), "{note}");
        assert!(note.contains("`stacked:41`"), "{note}");
        assert!(note.contains("cannot be reviewed"), "{note}");
        assert!(note.contains("retargeted onto `main`"), "{note}");
        assert!(!note.contains("never holds other pull requests"), "{note}");
    }

    #[cfg(unix)]
    #[test]
    fn t9_the_guard_reads_the_configured_base_not_a_literal_main() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = repo_with_main_only_gate(temp.path());
        fs::write(
            repo.join(".shipyard/config.toml"),
            "[ship]\nbase_branch = \"release\"\n",
        )
        .expect("config");
        let config = config_at(&repo);
        let args = PrCommandArgs {
            base: String::from("main"),
            ..pr_args()
        };
        let mut out = Vec::new();

        let failure = stacked_base_guard(&args, &config, &repo, &mut out)
            .expect_err("`main` is NOT the configured base here, so it must refuse");
        assert_eq!(failure.code, crate::landability::EXIT_TRIGGER_UNREACHABLE);
    }

    #[cfg(unix)]
    #[test]
    fn resolves_pr_gates_from_default_tools_scripts() {
        let temp = tempfile::tempdir().expect("tempdir");
        let scripts = temp.path().join("tools/scripts");
        fs::create_dir_all(&scripts).expect("scripts dir");
        fs::write(scripts.join("skill_sync_check.py"), "# skill\n").expect("skill script");
        fs::write(scripts.join("version_bump_check.py"), "# bump\n").expect("bump script");
        fs::write(scripts.join("versioning.json"), "{}\n").expect("versioning config");

        let gates = resolve_pr_gates(temp.path(), &empty_config()).expect("gates");

        assert_eq!(gates.skill_sync, scripts.join("skill_sync_check.py"));
        assert_eq!(gates.version_bump, scripts.join("version_bump_check.py"));
        assert_eq!(gates.versioning_config, scripts.join("versioning.json"));
    }

    #[cfg(unix)]
    #[test]
    fn missing_versioning_config_does_not_suggest_disabling_gates() {
        let temp = tempfile::tempdir().expect("tempdir");
        let scripts = temp.path().join("tools/scripts");
        fs::create_dir_all(&scripts).expect("scripts dir");
        fs::write(scripts.join("skill_sync_check.py"), "# skill\n").expect("skill script");
        fs::write(scripts.join("version_bump_check.py"), "# bump\n").expect("bump script");

        let Err(error) = resolve_pr_gates(temp.path(), &empty_config()) else {
            panic!("missing versioning config must fail");
        };
        assert!(
            error.message.contains("versioning.json"),
            "{}",
            error.message
        );
        assert!(
            !error.message.contains("pr_gates = false"),
            "{}",
            error.message
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_skill_sync_invokes_gate_in_report_mode() {
        let temp = tempfile::tempdir().expect("tempdir");
        let log = temp.path().join("python.log");
        let skill_sync = temp.path().join("skill_sync_check.py");
        fs::write(
            &skill_sync,
            format!(
                r#"#!/bin/sh
printf '%s\n' "$0 $*" > '{}'
exit 0
"#,
                log.display()
            ),
        )
        .expect("write skill-sync script");
        let gates = PrGates {
            skill_sync,
            version_bump: temp.path().join("version_bump_check.py"),
            versioning_config: temp.path().join("versioning.json"),
        };
        let mut stdout = Vec::new();

        run_skill_sync(
            &mut stdout,
            Path::new("/bin/sh"),
            &gates,
            temp.path(),
            "develop/next",
        )
        .expect("skill sync");

        let output = String::from_utf8(stdout).expect("stdout");
        assert!(output.contains("Skill-sync check"));
        let command_line = fs::read_to_string(log).expect("python log");
        assert!(command_line.contains("skill_sync_check.py --base develop/next"));
        assert!(command_line.contains("--mode=report"));
    }

    #[cfg(unix)]
    #[test]
    fn both_gates_diff_from_where_the_branch_left_a_base_that_moved_on() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        git(root, &["init", "-b", "work"]);
        for (key, value) in [
            ("user.name", "test"),
            ("user.email", "test@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            git(root, &["config", key, value]);
        }
        let commit = |message| git(root, &["commit", "--allow-empty", "-m", message]);
        commit("left here");
        let left = git_output(root, &["rev-parse", "HEAD"]).expect("fork point");
        commit("a version assigned at land");
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(root, &["reset", "--hard", &left]);
        commit("the change");

        let log = root.join("gates.log");
        let script = root.join("gate.py");
        fs::write(
            &script,
            format!("printf '%s\\n' \"$2\" >> '{}'\n", log.display()),
        )
        .expect("write gate");
        let gates = PrGates {
            skill_sync: script.clone(),
            version_bump: script.clone(),
            versioning_config: root.join("versioning.json"),
        };
        // A local branch with the abbreviated remote spelling points at HEAD.
        // The remote-tracking ref still points at the divergent base.
        git(root, &["update-ref", "refs/heads/origin/main", "HEAD"]);
        assert_eq!(gate_base(root, "main").expect("qualified baseline"), left);

        // Move the remote tracking ref after the first gate. The second must
        // retain the already resolved commit, even if a fetch advanced it.
        fs::write(
            &script,
            format!(
                "printf '%s\\n' \"$2\" >> '{}'\ngit update-ref refs/remotes/origin/main HEAD\n",
                log.display()
            ),
        )
        .expect("write moving gate");
        run_pr_gates(&mut Vec::new(), Path::new("/bin/sh"), &gates, root, "main")
            .expect("both gates");
        let bases = fs::read_to_string(&log).expect("gate log");
        assert_eq!(bases.lines().collect::<Vec<_>>(), [&left, &left]);
    }

    #[cfg(unix)]
    #[test]
    fn gate_resolution_failure_stops_both_checks() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        git(root, &["init", "-b", "work"]);
        git(root, &["config", "user.name", "test"]);
        git(root, &["config", "user.email", "test@example.com"]);
        git(root, &["config", "commit.gpgsign", "false"]);
        git(root, &["commit", "--allow-empty", "-m", "work"]);
        let log = root.join("gates.log");
        let script = root.join("gate.sh");
        fs::write(&script, format!("touch '{}'\n", log.display())).expect("script");
        let gates = PrGates {
            skill_sync: script.clone(),
            version_bump: script,
            versioning_config: root.join("config"),
        };
        let run = |base| run_pr_gates(&mut Vec::new(), Path::new("/bin/sh"), &gates, root, base);
        assert!(run("missing").is_err());
        assert!(!log.exists(), "a gate ran with a missing ref");
        git(root, &["checkout", "--orphan", "unrelated"]);
        git(root, &["commit", "--allow-empty", "-m", "unrelated"]);
        git(
            root,
            &["update-ref", "refs/remotes/origin/unrelated", "HEAD"],
        );
        git(root, &["checkout", "work"]);
        assert!(run("unrelated").is_err());
        assert!(!log.exists(), "a gate ran without a common ancestor");
    }

    #[cfg(unix)]
    #[test]
    fn append_trailers_refuses_staged_changes() {
        let temp = tempfile::tempdir().expect("tempdir");
        git(temp.path(), &["init"]);
        git(temp.path(), &["config", "user.name", "test"]);
        git(temp.path(), &["config", "user.email", "test@example.com"]);
        git(temp.path(), &["config", "commit.gpgsign", "false"]);
        fs::write(temp.path().join("file.txt"), "one\n").expect("write");
        git(temp.path(), &["add", "file.txt"]);
        git(temp.path(), &["commit", "-m", "initial"]);
        fs::write(temp.path().join("file.txt"), "two\n").expect("write");
        git(temp.path(), &["add", "file.txt"]);

        let error = append_trailers_to_tip(
            temp.path(),
            &[String::from("Version-Bump: sdk=skip reason=\"manual\"")],
        )
        .expect_err("staged change");

        assert!(error.to_string().contains("Refusing to amend"));
    }

    #[cfg(unix)]
    #[test]
    fn append_trailers_amends_tip_and_replaces_conflict() {
        let temp = tempfile::tempdir().expect("tempdir");
        git(temp.path(), &["init"]);
        git(temp.path(), &["config", "user.name", "test"]);
        git(temp.path(), &["config", "user.email", "test@example.com"]);
        git(temp.path(), &["config", "commit.gpgsign", "false"]);
        fs::write(temp.path().join("file.txt"), "one\n").expect("write");
        git(temp.path(), &["add", "file.txt"]);
        git(
            temp.path(),
            &["commit", "-m", "initial", "-m", "Version-Bump: sdk=patch"],
        );

        let added = append_trailers_to_tip(
            temp.path(),
            &[String::from("Version-Bump: sdk=skip reason=\"manual\"")],
        )
        .expect("append");

        assert_eq!(
            added,
            vec![String::from("Version-Bump: sdk=skip reason=\"manual\"")]
        );
        let message = git_output(temp.path(), &["log", "-1", "--format=%B"]).expect("message");
        assert!(message.contains("Version-Bump: sdk=skip reason=\"manual\""));
        assert!(!message.contains("Version-Bump: sdk=patch"));
    }

    #[cfg(unix)]
    #[test]
    fn pre_review_runs_on_the_folded_head() {
        let root = tempfile::tempdir().expect("tempdir");
        let origin = root.path().join("origin.git");
        let work = root.path().join("work");
        git(
            root.path(),
            &["init", "--quiet", "--bare", origin.to_str().expect("utf8")],
        );
        git(
            root.path(),
            &[
                "clone",
                "--quiet",
                origin.to_str().expect("utf8"),
                work.to_str().expect("utf8"),
            ],
        );
        for (key, value) in [
            ("user.email", "t@example.test"),
            ("user.name", "t"),
            ("commit.gpgsign", "false"),
        ] {
            git(&work, &["config", key, value]);
        }
        let commit = |file: &str, subject: &str| {
            fs::write(work.join(file), "x\n").expect("write");
            git(&work, &["add", file]);
            git(&work, &["commit", "--quiet", "-m", subject]);
        };
        git(&work, &["checkout", "--quiet", "-b", "main"]);
        commit("base.txt", "base");
        git(&work, &["push", "--quiet", "origin", "main"]);
        git(&work, &["checkout", "--quiet", "-b", "sibling"]);
        commit("sibling.txt", "sibling feature");
        git(&work, &["push", "--quiet", "origin", "sibling"]);
        git(&work, &["checkout", "--quiet", "-b", "here", "main"]);
        commit("here.txt", "here feature");
        let before = git_output(&work, &["rev-parse", "HEAD"]).expect("head");

        let seen = root.path().join("head-seen-by-agent");
        let prompt = root.path().join("prompt.txt");
        fs::write(&prompt, "review prompt\n").expect("prompt");
        let args = PrCommandArgs {
            fold: vec![String::from("sibling")],
            pre_review: Some(crate::app::pre_review::PreReviewRun {
                options: crate::app::pre_review::PreReviewOptions {
                    prompt_path: Some(prompt),
                    agent: Some(format!(
                        "cat >/dev/null; git rev-parse HEAD > '{}'; echo 'verdict: APPROVE'",
                        seen.display()
                    )),
                    timeout_secs: 10,
                    ..Default::default()
                },
                config: empty_config(),
            }),
            ..pr_args()
        };
        let mut output = Vec::new();
        // Later gates fail in this bare fixture; only the order matters here.
        let _ = pr_command(
            args,
            &empty_config(),
            &work,
            &RuntimePaths::current(crate::identity::RuntimeMode::Isolated),
            false,
            &mut output,
        );
        let folded = git_output(&work, &["rev-parse", "HEAD"]).expect("head");
        assert_ne!(folded, before, "folding must change the head");
        assert_eq!(
            fs::read_to_string(&seen).expect("agent ran").trim(),
            folded,
            "pre-review must see the head the pull request will carry"
        );
    }

    #[cfg(unix)]
    #[test]
    fn enforce_refuses_on_blocking_findings_before_anything_is_pushed() {
        let root = tempfile::tempdir().expect("tempdir");
        let origin = root.path().join("origin.git");
        let work = root.path().join("work");
        git(
            root.path(),
            &["init", "--quiet", "--bare", origin.to_str().expect("utf8")],
        );
        git(
            root.path(),
            &[
                "clone",
                "--quiet",
                origin.to_str().expect("utf8"),
                work.to_str().expect("utf8"),
            ],
        );
        for (key, value) in [
            ("user.email", "t@example.test"),
            ("user.name", "t"),
            ("commit.gpgsign", "false"),
        ] {
            git(&work, &["config", key, value]);
        }
        git(&work, &["checkout", "--quiet", "-b", "main"]);
        fs::write(work.join("base.txt"), "x\n").expect("write");
        git(&work, &["add", "base.txt"]);
        git(&work, &["commit", "--quiet", "-m", "base"]);
        git(&work, &["push", "--quiet", "origin", "main"]);
        git(&work, &["checkout", "--quiet", "-b", "here"]);
        fs::write(work.join("here.txt"), "x\n").expect("write");
        git(&work, &["add", "here.txt"]);
        git(&work, &["commit", "--quiet", "-m", "here feature"]);
        let prompt = root.path().join("prompt.txt");
        fs::write(&prompt, "review prompt\n").expect("prompt");
        let run_with = |enforce: bool| {
            let args = PrCommandArgs {
                pre_review: Some(crate::app::pre_review::PreReviewRun {
                    options: crate::app::pre_review::PreReviewOptions {
                        prompt_path: Some(prompt.clone()),
                        agent: Some(String::from(
                            "cat >/dev/null; echo 'verdict: HOLD'; echo '- [blocking] a:1 bad'",
                        )),
                        timeout_secs: 10,
                        enforce,
                        ..Default::default()
                    },
                    config: empty_config(),
                }),
                ..pr_args()
            };
            let mut output = Vec::new();
            let result = pr_command(
                args,
                &empty_config(),
                &work,
                &RuntimePaths::current(crate::identity::RuntimeMode::Isolated),
                false,
                &mut output,
            );
            (result, String::from_utf8_lossy(&output).into_owned())
        };
        let (refused, _) = run_with(true);
        let error = refused.expect_err("enforce must refuse");
        assert!(error.message.contains("refusing"), "{error:?}");
        // Report mode gets past the pre-review and on to the later gates.
        let (_, report_output) = run_with(false);
        assert!(
            report_output.contains("pre-review blocking"),
            "{report_output}"
        );
        assert!(
            report_output.contains("Handing off")
                || report_output.contains("gate")
                || !report_output.contains("refusing")
        );
    }

    #[cfg(unix)]
    #[test]
    fn missing_skip_reason_returns_exit_two() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut output = Vec::new();
        let args = PrCommandArgs {
            skip_bump: vec![String::from("sdk")],
            bump_reason: None,
            ..pr_args()
        };

        let error = pr_command(
            args,
            &empty_config(),
            temp.path(),
            &RuntimePaths::current(crate::identity::RuntimeMode::Isolated),
            false,
            &mut output,
        )
        .expect_err("missing reason");

        assert_eq!(error.code, 2);
        assert!(error.message.contains("--skip-bump requires"));
    }

    #[test]
    fn missing_skill_reason_returns_exit_two() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut output = Vec::new();
        let args = PrCommandArgs {
            skip_skill_update: vec![String::from("ci")],
            skill_reason: None,
            ..pr_args()
        };

        let error = pr_command(
            args,
            &config_from_toml("", temp.path()),
            temp.path(),
            &RuntimePaths::current(crate::identity::RuntimeMode::Isolated),
            false,
            &mut output,
        )
        .expect_err("missing skill reason");

        assert_eq!(error.code, 2);
        assert!(error.message.contains("--skip-skill-update requires"));
    }
}
