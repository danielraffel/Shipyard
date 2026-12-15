use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    CliFailure,
    auto_merge_cmd::{
        AutoMergeOutcome, AutoMergeRequest, execute_auto_merge, target_requires_merge_queue,
    },
    branch_cmd::detect_repo_from_remote,
    cli::{MergeMethod, ReleaseBotCommand, ReleaseBotHookCommand},
};
use crate::config::LoadedConfig;
use crate::evidence::canonical_repository;
use crate::gh::{GhAuthPolicy, GhClient, GhSupervision};
use crate::identity::RuntimeMode;
use crate::merge_queue_control::preflight_mutation_authority;
use crate::output::write_json_envelope;
use crate::ship_state::{ShipState, ShipStateStore};

const POST_TAG_WORKFLOW: &str = "post-tag-sync.yml";
const CHECKOUT_SHIPYARD_VERSION: &str = "checkout";
const SHIPYARD_INSTALLER_BASE: &str = "https://raw.githubusercontent.com/danielraffel/Shipyard";

pub(super) fn release_bot_command<W: Write>(
    command: ReleaseBotCommand,
    mode: RuntimeMode,
    cwd: &Path,
    state_root: &Path,
    json_mode: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let config = LoadedConfig::load_from_cwd(mode, cwd)
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let route = ReleaseBotGh::configured(&config)?;
    release_bot_command_with(
        command, mode, &config, cwd, state_root, json_mode, stdout, &route,
    )
}

#[allow(clippy::too_many_arguments)]
fn release_bot_command_with<W: Write>(
    command: ReleaseBotCommand,
    mode: RuntimeMode,
    config: &LoadedConfig,
    cwd: &Path,
    state_root: &Path,
    json_mode: bool,
    stdout: &mut W,
    gh_command: &ReleaseBotGh<'_>,
) -> Result<ExitCode, CliFailure> {
    match command {
        ReleaseBotCommand::Status { siblings } => {
            let repo = repo_slug(cwd)?;
            let state = detect_state(&repo, &siblings, gh_command);
            render_status(stdout, &state, json_mode)?;
            Ok(ExitCode::SUCCESS)
        }
        ReleaseBotCommand::Setup {
            shared_name,
            paste,
            siblings,
            verify,
            no_verify,
            reconfigure,
        } => {
            let repo = repo_slug(cwd)?;
            setup(
                stdout,
                &repo,
                &SetupOptions {
                    shared_name: shared_name.as_deref(),
                    paste,
                    siblings: &siblings,
                    verify: verify && !no_verify,
                    reconfigure,
                },
                gh_command,
            )
        }
        ReleaseBotCommand::Hook { command } => match command {
            ReleaseBotHookCommand::Install {
                tag_pattern,
                shipyard_version,
            } => hook_install(
                stdout,
                config,
                cwd,
                tag_pattern.as_deref().unwrap_or("v*"),
                shipyard_version.as_deref(),
                json_mode,
                gh_command,
            ),
            ReleaseBotHookCommand::Run { tag } => hook_run(
                stdout,
                config,
                cwd,
                state_root,
                mode,
                tag.as_deref(),
                json_mode,
                gh_command,
            ),
        },
    }
}

fn repo_slug(cwd: &Path) -> Result<String, CliFailure> {
    detect_repo_from_remote(cwd, None)
        .ok_or_else(|| CliFailure::new(1, "Can't detect owner/repo from git remote."))
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ReleaseBotState {
    repo_slug: String,
    secret_present: bool,
    secret_updated_at: Option<DateTime<Utc>>,
    last_auto_release_conclusion: Option<String>,
    last_auto_release_error_signature: Option<String>,
    other_repos_with_secret: Vec<String>,
}

fn detect_state(
    repo_slug: &str,
    siblings: &[String],
    gh_command: &ReleaseBotGh<'_>,
) -> ReleaseBotState {
    let secrets = list_secrets(repo_slug, gh_command);
    let (secret_present, secret_updated_at) = secrets
        .as_ref()
        .and_then(|items| {
            items.iter().find(|secret| {
                secret.get("name").and_then(Value::as_str) == Some("RELEASE_BOT_TOKEN")
            })
        })
        .map_or((false, None), |secret| {
            (
                true,
                secret
                    .get("updated_at")
                    .and_then(Value::as_str)
                    .and_then(parse_time),
            )
        });
    let last_run = last_workflow_run(repo_slug, "auto-release.yml", gh_command);
    let last_auto_release_conclusion = last_run
        .as_ref()
        .and_then(|run| run.get("conclusion"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let last_auto_release_error_signature =
        if last_auto_release_conclusion.as_deref() == Some("failure") {
            last_run
                .as_ref()
                .and_then(|run| run.get("databaseId"))
                .and_then(Value::as_u64)
                .and_then(|run_id| detect_checkout_auth_failure(repo_slug, run_id, gh_command))
        } else {
            None
        };
    let mut other_repos_with_secret = Vec::new();
    for sibling in siblings {
        if sibling == repo_slug {
            continue;
        }
        if list_secrets(sibling, gh_command).is_some_and(|items| {
            items.iter().any(|secret| {
                secret.get("name").and_then(Value::as_str) == Some("RELEASE_BOT_TOKEN")
            })
        }) {
            other_repos_with_secret.push(sibling.clone());
        }
    }

    ReleaseBotState {
        repo_slug: repo_slug.to_owned(),
        secret_present,
        secret_updated_at,
        last_auto_release_conclusion,
        last_auto_release_error_signature,
        other_repos_with_secret,
    }
}

fn render_status<W: Write>(
    stdout: &mut W,
    state: &ReleaseBotState,
    json_mode: bool,
) -> Result<(), CliFailure> {
    if json_mode {
        let mut data = BTreeMap::new();
        data.insert("repo".to_owned(), Value::from(state.repo_slug.clone()));
        data.insert(
            "secret_present".to_owned(),
            Value::from(state.secret_present),
        );
        data.insert(
            "secret_updated_at".to_owned(),
            state
                .secret_updated_at
                .map_or(Value::Null, |time| Value::from(time.to_rfc3339())),
        );
        data.insert(
            "last_auto_release_conclusion".to_owned(),
            optional_string(state.last_auto_release_conclusion.as_deref()),
        );
        data.insert(
            "last_auto_release_error_signature".to_owned(),
            optional_string(state.last_auto_release_error_signature.as_deref()),
        );
        data.insert(
            "other_repos_with_secret".to_owned(),
            Value::Array(
                state
                    .other_repos_with_secret
                    .iter()
                    .cloned()
                    .map(Value::from)
                    .collect(),
            ),
        );
        write_json_envelope(stdout, "release-bot:status", data)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        return Ok(());
    }
    for line in describe_state(state) {
        writeln!(stdout, "{line}").map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    if state.last_auto_release_error_signature.as_deref() == Some("auth") && state.secret_present {
        writeln!(stdout).map_err(|error| CliFailure::new(1, error.to_string()))?;
        writeln!(
            stdout,
            "Diagnosis: the stored token is being rejected by actions/checkout."
        )
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
        writeln!(
            stdout,
            "Either the PAT does not list this repo, or the stored secret value is stale. Run `shipyard release-bot setup --reconfigure` to fix."
        )
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    Ok(())
}

struct SetupOptions<'a> {
    shared_name: Option<&'a str>,
    paste: bool,
    siblings: &'a [String],
    verify: bool,
    reconfigure: bool,
}

fn setup<W: Write>(
    stdout: &mut W,
    repo_slug: &str,
    options: &SetupOptions<'_>,
    gh_command: &ReleaseBotGh<'_>,
) -> Result<ExitCode, CliFailure> {
    let state = detect_state(repo_slug, options.siblings, gh_command);
    for line in describe_state(&state) {
        writeln!(stdout, "{line}").map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    writeln!(stdout).map_err(|error| CliFailure::new(1, error.to_string()))?;
    if state.secret_present && !options.reconfigure && !options.paste {
        writeln!(
            stdout,
            "RELEASE_BOT_TOKEN is already set. Pass --reconfigure to replace it, or run `shipyard doctor --release-chain`."
        )
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
        return Ok(ExitCode::SUCCESS);
    }

    let plan = plan_setup(&state, options.shared_name);
    if !options.paste {
        let (owner, repo) = repo_slug
            .split_once('/')
            .ok_or_else(|| CliFailure::new(1, "repo slug must be OWNER/REPO"))?;
        let pat_url = render_pat_creation_url(owner, repo, &plan.suggested_pat_name);
        writeln!(stdout, "Recommended PAT name: {}", plan.suggested_pat_name)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        writeln!(stdout, "Rationale: {}", plan.reasoning)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        writeln!(
            stdout,
            "\nOpen this URL to create or edit the PAT:\n  {pat_url}"
        )
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
        writeln!(
            stdout,
            "\nRequired repository permissions:\n  - Contents: Read and write\n  - Metadata: Read-only\n  - Pull requests: Read and write (version-at-land opens the bump pull request)\n  - Commit statuses: Read and write (version-at-land hands the bump head to the steward)\n  - Workflows: Read and write when the bot touches workflows"
        )
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    }

    writeln!(stdout, "\nPaste the token, then press Enter:")
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let mut token = String::new();
    std::io::stdin()
        .read_line(&mut token)
        .map_err(|error| CliFailure::new(1, format!("failed to read token: {error}")))?;
    let token = token.trim();
    if token.is_empty() {
        return Err(CliFailure::new(1, "Empty token. Aborting."));
    }
    set_secret(repo_slug, token, gh_command)?;
    writeln!(stdout, "Stored RELEASE_BOT_TOKEN on {repo_slug}.")
        .map_err(|error| CliFailure::new(1, error.to_string()))?;

    if options.verify {
        writeln!(stdout, "Dispatching auto-release.yml to verify checkout...")
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        match verify_token(repo_slug, gh_command) {
            Ok(conclusion) if conclusion == "success" => {
                writeln!(stdout, "actions/checkout accepted the token.")
                    .map_err(|error| CliFailure::new(1, error.to_string()))?;
            }
            Ok(conclusion) => {
                writeln!(stdout, "Verification workflow concluded: {conclusion}.")
                    .map_err(|error| CliFailure::new(1, error.to_string()))?;
            }
            Err(error) => {
                writeln!(stdout, "Verification dispatch failed: {error}")
                    .map_err(|io_error| CliFailure::new(1, io_error.to_string()))?;
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[allow(clippy::too_many_lines)]
fn hook_install<W: Write>(
    stdout: &mut W,
    config: &LoadedConfig,
    cwd: &Path,
    tag_pattern: &str,
    shipyard_version: Option<&str>,
    json_mode: bool,
    gh_command: &ReleaseBotGh<'_>,
) -> Result<ExitCode, CliFailure> {
    let hook_config = load_hook_config(config);
    let shipyard_version = if let Some(shipyard_version) = shipyard_version {
        shipyard_version
    } else {
        hook_config
            .workflow_shipyard_version
            .as_ref()
            .map_err(|error| CliFailure::new(1, error.clone()))?
            .as_deref()
            .unwrap_or(env!("CARGO_PKG_VERSION"))
    };
    validate_workflow_shipyard_version(shipyard_version)
        .map_err(|error| CliFailure::new(1, error))?;
    if shipyard_version == CHECKOUT_SHIPYARD_VERSION {
        ensure_checkout_builds_shipyard(cwd).map_err(|error| CliFailure::new(1, error))?;
    }
    let workflows_dir = cwd.join(".github").join("workflows");
    fs::create_dir_all(&workflows_dir).map_err(|error| {
        CliFailure::new(
            1,
            format!("failed to create {}: {error}", workflows_dir.display()),
        )
    })?;
    let target = workflows_dir.join(POST_TAG_WORKFLOW);
    let overwrote = target.exists();
    let signing_setup_script = hook_config
        .ssh_signing_setup_script
        .as_deref()
        .map(validate_workflow_script_path)
        .transpose()
        .map_err(|error| CliFailure::new(1, error))?;
    let app_client_id = hook_config
        .app_client_id
        .as_deref()
        .filter(|_| hook_config.push_mode == "handoff");
    if hook_config.push_mode == "handoff" {
        validate_handoff_branch(&hook_config.handoff_branch, &hook_config.branch)
            .map_err(|error| CliFailure::new(1, error))?;
    }
    if hook_config.push_mode == "handoff" && app_client_id.is_none() {
        return Err(CliFailure::new(
            1,
            "release.post_tag_hook.push_mode = \"handoff\" requires release.post_tag_hook.app_client_id (the release App's public client ID)",
        ));
    }
    let release_app = app_client_id
        .map(|client_id| {
            let tag_workflow = hook_config.tag_workflow.as_deref().ok_or_else(|| {
                CliFailure::new(
                    1,
                    "release.post_tag_hook.push_mode = \"handoff\" requires release.post_tag_hook.tag_workflow (the `name:` of the workflow that pushes the release tag from the base branch)",
                )
            })?;
            validate_tag_workflow_name(tag_workflow).map_err(|error| CliFailure::new(1, error))?;
            validate_base_branch_name(&hook_config.branch)
                .map_err(|error| CliFailure::new(1, error))?;
            Ok::<_, CliFailure>(ReleaseApp {
                client_id,
                tag_workflow,
                branch: &hook_config.branch,
            })
        })
        .transpose()?;
    let trusted_config = LoadedConfig::load_machine_global_from_dir(config.global_dir.clone())
        .map_err(|error| {
            CliFailure::new(
                1,
                format!("failed to load trusted queue authority policy: {error}"),
            )
        })?;
    let runner = if let Some(machine) = trusted_config.get_str("merge_queue.mutation_machine") {
        crate::runner_provision::validate_machine_tag(machine)
            .map_err(|error| CliFailure::new(1, error))?;
        let repo_slug = detect_repo_from_remote(cwd, None).ok_or_else(|| {
            CliFailure::new(
                1,
                "can't detect repository name for queue-authority runner label",
            )
        })?;
        let repo = repo_slug.rsplit('/').next().unwrap_or(&repo_slug);
        let label = format!("{repo}-queue-authority-{machine}");
        ensure_runner_label(&repo_slug, &label, gh_command)?;
        format!("[self-hosted, {label}]")
    } else {
        "ubuntu-latest".to_owned()
    };
    fs::write(
        &target,
        render_workflow(
            tag_pattern,
            shipyard_version,
            &runner,
            signing_setup_script,
            release_app,
        ),
    )
    .map_err(|error| {
        CliFailure::new(1, format!("failed to write {}: {error}", target.display()))
    })?;
    if json_mode {
        let mut data = BTreeMap::new();
        data.insert("path".to_owned(), Value::from(target.display().to_string()));
        data.insert("overwrote".to_owned(), Value::from(overwrote));
        data.insert(
            "shipyard_version".to_owned(),
            Value::from(shipyard_version.to_owned()),
        );
        data.insert(
            "tag_pattern".to_owned(),
            Value::from(tag_pattern.to_owned()),
        );
        write_json_envelope(stdout, "release-bot:hook:install", data)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    } else {
        let verb = if overwrote { "Overwrote" } else { "Wrote" };
        writeln!(stdout, "{verb} {}", target.display())
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        if let Some(app) = release_app {
            writeln!(
                stdout,
                "  - fires when {:?} finishes on {}, for the {tag_pattern:?} tag on its commit; the sync job reads SHIPYARD_APP_PRIVATE_KEY from the `{APP_KEY_ENVIRONMENT}` environment",
                app.tag_workflow, app.branch
            )
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        } else {
            writeln!(stdout, "  - fires on tag push matching {tag_pattern:?}")
                .map_err(|error| CliFailure::new(1, error.to_string()))?;
        }
        writeln!(
            stdout,
            "  - installs shipyard {shipyard_version} before running the hook"
        )
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    Ok(ExitCode::SUCCESS)
}

fn ensure_runner_label(
    repo_slug: &str,
    label: &str,
    gh_command: &ReleaseBotGh<'_>,
) -> Result<(), CliFailure> {
    let output = gh(gh_command, repo_slug)
        .map_err(|error| CliFailure::new(1, error))?
        .args([
            "api",
            &format!("repos/{repo_slug}/actions/runners"),
            "--paginate",
            "--jq",
            ".runners[].labels[].name",
        ])
        .output()
        .map_err(|error| CliFailure::new(1, format!("failed to inspect runner labels: {error}")))?;
    if !output.status.success() {
        return Err(CliFailure::new(
            1,
            format!(
                "failed to inspect runner label `{label}`: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    if String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|candidate| candidate.trim() == label)
    {
        return Ok(());
    }
    Err(CliFailure::new(
        1,
        format!(
            "dedicated queue-authority runner label `{label}` is not registered; run `shipyard runner register --count 1 --labels {label}` on the authority machine, ensuring that controller does not also carry the generic build label"
        ),
    ))
}

#[allow(clippy::too_many_arguments)]
fn hook_run<W: Write>(
    stdout: &mut W,
    config: &LoadedConfig,
    cwd: &Path,
    state_root: &Path,
    mode: RuntimeMode,
    tag: Option<&str>,
    json_mode: bool,
    gh_command: &ReleaseBotGh<'_>,
) -> Result<ExitCode, CliFailure> {
    let hook_config = load_hook_config(config);
    if !hook_config.enabled {
        let result = HookResult {
            skipped_reason: Some(String::from("hook disabled in config")),
            ..HookResult::default()
        };
        render_hook_run(stdout, tag.unwrap_or(""), &result, json_mode)?;
        return Ok(ExitCode::SUCCESS);
    }
    let resolved_tag = tag.map(str::to_owned).or_else(|| {
        std::env::var("GITHUB_REF")
            .ok()
            .and_then(|value| value.strip_prefix("refs/tags/").map(str::to_owned))
    });
    let Some(resolved_tag) = resolved_tag else {
        return Err(CliFailure::new(
            2,
            "--tag is required (or set GITHUB_REF=refs/tags/<tag>).",
        ));
    };
    let result = run_hook_with_api(
        &hook_config,
        &resolved_tag,
        cwd,
        state_root,
        mode,
        &config.global_dir,
        &|cwd, args| gh_api_json_with_route(gh_command, cwd, args),
    );
    render_hook_run(stdout, &resolved_tag, &result, json_mode)?;
    Ok(if result.error.is_some() {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

fn render_hook_run<W: Write>(
    stdout: &mut W,
    tag: &str,
    result: &HookResult,
    json_mode: bool,
) -> Result<(), CliFailure> {
    if json_mode {
        let mut data = BTreeMap::new();
        data.insert("tag".to_owned(), Value::from(tag.to_owned()));
        data.insert("ran_command".to_owned(), Value::from(result.ran_command));
        data.insert("command_exit".to_owned(), Value::from(result.command_exit));
        data.insert(
            "watched_diffed".to_owned(),
            Value::Array(
                result
                    .watched_diffed
                    .iter()
                    .cloned()
                    .map(Value::from)
                    .collect(),
            ),
        );
        data.insert("committed".to_owned(), Value::from(result.committed));
        data.insert("pushed".to_owned(), Value::from(result.pushed));
        data.insert(
            "attempts".to_owned(),
            Value::from(u64::from(result.attempts)),
        );
        data.insert(
            "skipped_reason".to_owned(),
            optional_string(result.skipped_reason.as_deref()),
        );
        data.insert("error".to_owned(), optional_string(result.error.as_deref()));
        write_json_envelope(stdout, "release-bot:hook:run", data)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        return Ok(());
    }
    if let Some(reason) = &result.skipped_reason {
        writeln!(stdout, "skipped: {reason}")
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    } else if let Some(error) = &result.error {
        writeln!(stdout, "error: {error}")
            .map_err(|io_error| CliFailure::new(1, io_error.to_string()))?;
    } else if result.pushed {
        writeln!(stdout, "pushed docs sync for {tag}")
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    } else if result.committed {
        writeln!(stdout, "committed docs sync for {tag}; push not needed")
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    } else {
        writeln!(stdout, "no watched diffs for {tag}")
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    Ok(())
}

fn describe_state(state: &ReleaseBotState) -> Vec<String> {
    let mut lines = vec![format!("repo: {}", state.repo_slug)];
    if state.secret_present {
        let when = state.secret_updated_at.map_or_else(
            || String::from("unknown"),
            |time| time.format("%Y-%m-%d").to_string(),
        );
        lines.push(format!("RELEASE_BOT_TOKEN: configured (set {when})"));
    } else {
        lines.push(String::from("RELEASE_BOT_TOKEN: missing"));
    }
    if let Some(conclusion) = &state.last_auto_release_conclusion {
        if state.last_auto_release_error_signature.as_deref() == Some("auth") {
            lines.push(format!(
                "last auto-release: {conclusion} (rejected at actions/checkout - PAT scope or secret value drift)"
            ));
        } else {
            lines.push(format!("last auto-release: {conclusion}"));
        }
    }
    if !state.other_repos_with_secret.is_empty() {
        lines.push(format!(
            "other repos with RELEASE_BOT_TOKEN: {}",
            state.other_repos_with_secret.join(", ")
        ));
    }
    lines
}

struct SetupPlan {
    suggested_pat_name: String,
    reasoning: String,
}

fn plan_setup(state: &ReleaseBotState, shared_name: Option<&str>) -> SetupPlan {
    if let Some(name) = shared_name {
        return SetupPlan {
            suggested_pat_name: name.to_owned(),
            reasoning: format!(
                "Using shared PAT name '{name}' as requested. Include every Shipyard consumer repo in its Selected repositories list."
            ),
        };
    }
    let repo_name = state
        .repo_slug
        .split_once('/')
        .map_or(state.repo_slug.as_str(), |(_, repo)| repo)
        .to_lowercase();
    let suggested_pat_name = format!("{repo_name}-release-bot");
    let reasoning = if state.other_repos_with_secret.is_empty() || state.secret_present {
        String::from(
            "A fresh per-project PAT is the least-privilege default - one compromised token affects one repo.",
        )
    } else {
        format!(
            "You already have RELEASE_BOT_TOKEN on another repo ({}). Reusing that PAT avoids a second rotation point.",
            state.other_repos_with_secret[0]
        )
    };
    SetupPlan {
        suggested_pat_name,
        reasoning,
    }
}

fn render_pat_creation_url(owner: &str, repo: &str, pat_name: &str) -> String {
    format!(
        "https://github.com/settings/personal-access-tokens/new?type=beta&name={}&description={}&expires_in=365&target_name={}",
        url_component(pat_name),
        url_component(&format!("Shipyard release bot for {owner}/{repo}")),
        url_component(owner),
    )
}

fn validate_workflow_script_path(path: &str) -> Result<&str, String> {
    let valid = !path.is_empty()
        && !path.starts_with('-')
        && path.split('/').all(|component| {
            !component.is_empty()
                && component != "."
                && component != ".."
                && component
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        });
    if !valid {
        return Err(format!(
            "release.post_tag_hook.ssh_signing_setup_script must be a safe repository-relative path, got {path:?}"
        ));
    }
    Ok(path)
}

fn validate_workflow_shipyard_version(value: &str) -> Result<&str, String> {
    let stable = value.strip_prefix('v').unwrap_or(value);
    let mut components = stable.split('.');
    let valid_component = |component: Option<&str>| {
        component.is_some_and(|component| {
            !component.is_empty()
                && component.bytes().all(|byte| byte.is_ascii_digit())
                && (component == "0" || !component.starts_with('0'))
        })
    };
    if value == "latest"
        || value == CHECKOUT_SHIPYARD_VERSION
        || (value == value.trim()
            && valid_component(components.next())
            && valid_component(components.next())
            && valid_component(components.next())
            && components.next().is_none())
    {
        return Ok(value);
    }
    Err(format!(
        "release.post_tag_hook workflow shipyard version must be `latest`, `{CHECKOUT_SHIPYARD_VERSION}`, or an exact stable semantic version, got {value:?}"
    ))
}

// `checkout` builds the CLI from the tagged checkout itself. Only the Shipyard
// repository can do that, and it must: its own release is still a draft when
// the tag fires, so neither the tag's installer nor `latest` can serve it
// without racing or trusting a different build.
fn ensure_checkout_builds_shipyard(cwd: &Path) -> Result<(), String> {
    let manifest = cwd.join("Cargo.toml");
    let package = fs::read_to_string(&manifest)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|table| {
            table
                .get("package")
                .and_then(|package| package.get("name"))
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
        });
    if package.as_deref() == Some("shipyard") {
        Ok(())
    } else {
        Err(format!(
            "release.post_tag_hook workflow shipyard version `{CHECKOUT_SHIPYARD_VERSION}` builds the tagged checkout and is only valid in the Shipyard repository ({} has no `shipyard` package)",
            manifest.display()
        ))
    }
}

/// The release App the generated workflow mints its push token from, in
/// `handoff` mode. Its key is an `app-key` environment secret.
#[derive(Clone, Copy, Debug)]
struct ReleaseApp<'a> {
    client_id: &'a str,
    // `name:` of the workflow that pushes the release tag from `branch`.
    tag_workflow: &'a str,
    branch: &'a str,
}

/// The environment that holds `SHIPYARD_APP_PRIVATE_KEY`. Its deployment
/// policy admits only the base branch, so a tag-triggered run cannot use it.
const APP_KEY_ENVIRONMENT: &str = "app-key";

fn validate_tag_workflow_name(name: &str) -> Result<(), String> {
    let safe = !name.is_empty()
        && name == name.trim()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " -_.()/:+,".contains(c));
    if safe {
        Ok(())
    } else {
        Err(format!(
            "release.post_tag_hook.tag_workflow must be a workflow `name:` of letters, digits, spaces and -_.()/:+, only, got {name:?}"
        ))
    }
}

fn validate_base_branch_name(branch: &str) -> Result<(), String> {
    let safe = !branch.is_empty()
        && !branch.starts_with(['-', '/'])
        && !branch.ends_with(['/', '.'])
        && !branch.contains("..")
        && branch
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c));
    if safe {
        Ok(())
    } else {
        Err(format!(
            "release.post_tag_hook.branch must be a plain branch name, got {branch:?}"
        ))
    }
}

#[allow(clippy::too_many_lines)]
fn render_workflow(
    tag_pattern: &str,
    shipyard_version: &str,
    runner: &str,
    ssh_signing_setup_script: Option<&str>,
    app: Option<ReleaseApp<'_>>,
) -> String {
    // `handoff` mode: a GitHub App installation token pushes the coalesced
    // branch and opens its pull request. Without an App the legacy token
    // fallback applies.
    let gh_token_env = if app.is_some() {
        "\n          GH_TOKEN: ${{ steps.app-token.outputs.token }}"
    } else {
        ""
    };
    let (mint_app_token, push_token, contents_permission) = app.map_or_else(
        || {
            (
                String::new(),
                "${{ secrets.RELEASE_BOT_TOKEN || secrets.GITHUB_TOKEN }}".to_owned(),
                "write",
            )
        },
        |app| {
            let client_id = app.client_id;
            (
                format!(
                    r"      - name: Mint release App token
        id: app-token
        uses: actions/create-github-app-token@64ab729a6294000f5aa4a4bc0b73d1f32bc45510 # v3.3.0
        with:
          # Public client ID of the repository's release App. With no owner or
          # repositories input the token is scoped to this repository only.
          client-id: {client_id}
          private-key: ${{{{ secrets.SHIPYARD_APP_PRIVATE_KEY }}}}
          permission-contents: write
          permission-pull-requests: write
          permission-statuses: write
          permission-workflows: write

"
                ),
                "${{ steps.app-token.outputs.token }}".to_owned(),
                "read",
            )
        },
    );
    let signing_setup = ssh_signing_setup_script.map_or_else(String::new, |script| {
        format!(
            r"      - name: Configure release bot SSH signing
        shell: bash
        env:
          RELEASE_BOT_SSH_SIGNING_KEY: ${{{{ secrets.RELEASE_BOT_SSH_SIGNING_KEY }}}}
        run: bash -- {script}

"
        )
    });
    // The installer always comes from this repository on GitHub: the exact
    // tag for a pinned version, `main` only for an explicit `latest`.
    let (env_version, install) = if shipyard_version == CHECKOUT_SHIPYARD_VERSION {
        (
            if app.is_some() {
                "${{ needs.resolve.outputs.tag }}"
            } else {
                "${{ github.ref_name }}"
            }
            .to_owned(),
            r#"      - name: Install Rust
        uses: dtolnay/rust-toolchain@e2a55d2ffb04f378e9626c28d38b36d230d1e12f # master, 2026-10-13
        with:
          toolchain: stable

      - name: Build shipyard from the release tag
        shell: bash
        run: |
          set -euo pipefail
          cargo build --release --locked --bin shipyard
          echo "$GITHUB_WORKSPACE/target/release" >> "$GITHUB_PATH"
          target/release/shipyard --version
"#
            .to_owned(),
        )
    } else {
        let (name, installer_ref) = if shipyard_version == "latest" {
            ("latest", "main".to_owned())
        } else if shipyard_version.starts_with('v') {
            ("pinned", shipyard_version.to_owned())
        } else {
            ("pinned", format!("v{shipyard_version}"))
        };
        (
            shipyard_version.to_owned(),
            format!(
                r#"      - name: Install shipyard ({name})
        shell: bash
        run: |
          set -euo pipefail
          curl -fsSL "{SHIPYARD_INSTALLER_BASE}/{installer_ref}/install.sh" | SHIPYARD_VERSION="$SHIPYARD_VERSION" bash
          shipyard --version
"#
            ),
        )
    };
    let Some(app) = app else {
        return format!(
            r#"name: Post-tag docs sync

# Installed by `shipyard release-bot hook install`. Shipyard-owned file:
# re-running the install command overwrites this file in place.

on:
  push:
    tags: ["{tag_pattern}"]

concurrency:
  group: shipyard-post-tag-sync
  cancel-in-progress: false

permissions:
  contents: {contents_permission}
  pull-requests: write

env:
  SHIPYARD_VERSION: "{env_version}"

jobs:
  sync:
    name: Regenerate docs for ${{{{ github.ref_name }}}}
    runs-on: {runner}
    steps:
      - name: Checkout release tag with full history
        uses: actions/checkout@fbc6f3992d24b796d5a048ff273f7fcc4a7b6c09 # v5.1.0
        with:
          ref: ${{{{ github.ref }}}}
          fetch-depth: 0
          fetch-tags: true
          # Only the docs-sync step below receives the push token.
          persist-credentials: false

{install}
{signing_setup}{mint_app_token}      - name: Run post-tag docs sync
        shell: bash
        env:
          GITHUB_TOKEN: {push_token}{gh_token_env}
        run: |
          set -euo pipefail
          # Git credentials for this step only; nothing is written to .git/config.
          auth="$(printf 'x-access-token:%s' "$GITHUB_TOKEN" | base64 | tr -d '\n')"
          echo "::add-mask::$auth"
          export GIT_CONFIG_COUNT=1
          export GIT_CONFIG_KEY_0="http.https://github.com/.extraheader"
          export GIT_CONFIG_VALUE_0="AUTHORIZATION: basic $auth"
          tag="${{GITHUB_REF#refs/tags/}}"
          shipyard release-bot hook run --tag "$tag"
"#
        );
    };
    let ReleaseApp {
        tag_workflow,
        branch,
        ..
    } = app;
    format!(
        r#"name: Post-tag docs sync

# Installed by `shipyard release-bot hook install`. Shipyard-owned file:
# re-running the install command overwrites this file in place.
#
# The release App key is a secret of the `{APP_KEY_ENVIRONMENT}` environment, which
# admits only runs whose ref is `refs/heads/{branch}`. A tag push runs with the
# tag as its ref, so this workflow starts when "{tag_workflow}"
# finishes on {branch} instead, and syncs the release tag that run left on its
# commit. The `resolve` job holds no secret; it checks that the commit is on
# {branch} and finds the tag.

on:
  workflow_run:
    workflows: ["{tag_workflow}"]
    types: [completed]
    branches: [{branch}]

permissions:
  contents: {contents_permission}
  pull-requests: write

jobs:
  resolve:
    name: Resolve the release tag
    if: >-
      github.event.workflow_run.conclusion == 'success' &&
      github.event.workflow_run.head_repository.full_name == github.repository &&
      (github.event.workflow_run.event == 'push' ||
        github.event.workflow_run.event == 'workflow_dispatch')
    runs-on: {runner}
    outputs:
      tag: ${{{{ steps.tag.outputs.tag }}}}
      sha: ${{{{ steps.tag.outputs.sha }}}}
    steps:
      - name: Checkout {branch} with tags
        uses: actions/checkout@fbc6f3992d24b796d5a048ff273f7fcc4a7b6c09 # v5.1.0
        with:
          ref: {branch}
          fetch-depth: 0
          fetch-tags: true
          persist-credentials: false

      - name: Find the release tag on the run's commit
        id: tag
        shell: bash
        env:
          HEAD_SHA: ${{{{ github.event.workflow_run.head_sha }}}}
          TAG_PATTERN: "{tag_pattern}"
        run: |
          set -euo pipefail
          if ! [[ "$HEAD_SHA" =~ ^([0-9a-f]{{64}}|[0-9a-f]{{40}})$ ]]; then
            echo "::error::run head $HEAD_SHA is not a commit SHA" >&2
            exit 1
          fi
          if ! git merge-base --is-ancestor "$HEAD_SHA" HEAD; then
            echo "::error::run head $HEAD_SHA is not on {branch}" >&2
            exit 1
          fi
          tags="$(git tag --points-at "$HEAD_SHA" --list "$TAG_PATTERN")"
          if [ -z "$tags" ]; then
            echo "No $TAG_PATTERN tag at $HEAD_SHA; nothing to sync."
            exit 0
          fi
          if [ "$(printf '%s\n' "$tags" | grep -c .)" -ne 1 ]; then
            echo "::error::more than one $TAG_PATTERN tag at $HEAD_SHA" >&2
            exit 1
          fi
          test "$(git rev-parse "refs/tags/$tags^{{commit}}")" = "$HEAD_SHA"
          echo "tag=$tags" >> "$GITHUB_OUTPUT"
          echo "sha=$HEAD_SHA" >> "$GITHUB_OUTPUT"

  sync:
    name: Regenerate docs for ${{{{ needs.resolve.outputs.tag }}}}
    needs: resolve
    if: needs.resolve.outputs.tag != ''
    environment: {APP_KEY_ENVIRONMENT}
    runs-on: {runner}
    concurrency:
      group: shipyard-post-tag-sync
      cancel-in-progress: false
    env:
      SHIPYARD_VERSION: "{env_version}"
    steps:
      - name: Checkout the release tag's commit with full history
        uses: actions/checkout@fbc6f3992d24b796d5a048ff273f7fcc4a7b6c09 # v5.1.0
        with:
          ref: ${{{{ needs.resolve.outputs.sha }}}}
          fetch-depth: 0
          fetch-tags: true
          # Only the docs-sync step below receives the push token.
          persist-credentials: false

{install}
{signing_setup}{mint_app_token}      - name: Run post-tag docs sync
        shell: bash
        env:
          GITHUB_TOKEN: {push_token}{gh_token_env}
          RELEASE_TAG: ${{{{ needs.resolve.outputs.tag }}}}
        run: |
          set -euo pipefail
          # Git credentials for this step only; nothing is written to .git/config.
          auth="$(printf 'x-access-token:%s' "$GITHUB_TOKEN" | base64 | tr -d '\n')"
          echo "::add-mask::$auth"
          export GIT_CONFIG_COUNT=1
          export GIT_CONFIG_KEY_0="http.https://github.com/.extraheader"
          export GIT_CONFIG_VALUE_0="AUTHORIZATION: basic $auth"
          shipyard release-bot hook run --tag "$RELEASE_TAG"
"#
    )
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct HookConfig {
    enabled: bool,
    command: String,
    watch: Vec<String>,
    trailers: Vec<String>,
    only_for_tag_pattern: String,
    max_push_attempts: u32,
    bot_name: String,
    bot_email: String,
    remote: String,
    branch: String,
    ssh_signing_setup_script: Option<String>,
    workflow_shipyard_version: Result<Option<String>, String>,
    // How the bot commit lands on `branch`:
    //   "direct" (default) — push --ff-only straight to `branch` (today's
    //     behavior). Incompatible with a GitHub "Require merge queue" rule,
    //     which rejects ALL direct pushes to the protected branch.
    //   "pr" — create or resume one immutable branch per tag, wait for required
    //     checks, then enqueue its exact head. Required when `branch` enforces
    //     a merge queue.
    //   "handoff" — push the bot commit to ONE bot-owned branch (`handoff_branch`),
    //     open or update its single pull request, label it for the merge
    //     steward and post the exact-head handoff status. It never waits and
    //     never admits: required checks and a reviewer's approval land it.
    push_mode: String,
    // PR-route branch prefix; the stable release tag is appended.
    pr_branch_prefix: String,
    // Coalesced branch used by `push_mode = "handoff"`.
    handoff_branch: String,
    // Public client ID of the GitHub App whose installation token the
    // generated workflow mints for `push_mode = "handoff"`. Its private key is
    // the `SHIPYARD_APP_PRIVATE_KEY` secret, held by the `app-key` environment.
    app_client_id: Option<String>,
    // `name:` of the workflow that pushes the release tag from `branch`. In
    // `handoff` mode the generated workflow starts when that workflow finishes,
    // so its ref is `branch` and the main-only `app-key` environment admits it.
    tag_workflow: Option<String>,
}

impl Default for HookConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            command: String::from("shipyard changelog regenerate"),
            watch: vec![String::from("CHANGELOG.md")],
            trailers: default_hook_trailers(),
            only_for_tag_pattern: String::from("v*"),
            max_push_attempts: 5,
            bot_name: String::from("shipyard-release-bot"),
            bot_email: String::from("shipyard-release-bot@users.noreply.github.com"),
            remote: String::from("origin"),
            branch: String::from("main"),
            ssh_signing_setup_script: None,
            workflow_shipyard_version: Ok(None),
            push_mode: String::from("direct"),
            pr_branch_prefix: String::from("release/post-tag-sync"),
            handoff_branch: String::from("release/changelog-sync"),
            app_client_id: None,
            tag_workflow: None,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct HookResult {
    ran_command: bool,
    command_exit: i32,
    watched_diffed: Vec<String>,
    committed: bool,
    pushed: bool,
    attempts: u32,
    skipped_reason: Option<String>,
    error: Option<String>,
}

fn load_hook_config(config: &LoadedConfig) -> HookConfig {
    let Some(section) = config
        .get("release.post_tag_hook")
        .and_then(toml::Value::as_table)
    else {
        return HookConfig::default();
    };
    let mut cfg = HookConfig {
        enabled: section
            .get("enabled")
            .and_then(toml::Value::as_bool)
            .unwrap_or(false),
        command: section
            .get("command")
            .and_then(toml::Value::as_str)
            .unwrap_or("shipyard changelog regenerate")
            .to_owned(),
        watch: string_array(section, "watch").unwrap_or_else(|| vec![String::from("CHANGELOG.md")]),
        trailers: string_array(section, "trailers").unwrap_or_else(default_hook_trailers),
        only_for_tag_pattern: section
            .get("only_for_tag_pattern")
            .and_then(toml::Value::as_str)
            .unwrap_or("v*")
            .to_owned(),
        max_push_attempts: section
            .get("max_push_attempts")
            .and_then(toml::Value::as_integer)
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(5),
        remote: section
            .get("remote")
            .and_then(toml::Value::as_str)
            .unwrap_or("origin")
            .to_owned(),
        branch: section
            .get("branch")
            .and_then(toml::Value::as_str)
            .unwrap_or("main")
            .to_owned(),
        ssh_signing_setup_script: section
            .get("ssh_signing_setup_script")
            .and_then(toml::Value::as_str)
            .map(str::to_owned),
        workflow_shipyard_version: match section.get("workflow_shipyard_version") {
            None => Ok(None),
            Some(value) => value
                .as_str()
                .map(|value| Some(value.to_owned()))
                .ok_or_else(|| {
                    "release.post_tag_hook.workflow_shipyard_version must be a string".to_owned()
                }),
        },
        push_mode: section
            .get("push_mode")
            .and_then(toml::Value::as_str)
            .unwrap_or("direct")
            .to_owned(),
        pr_branch_prefix: section
            .get("pr_branch_prefix")
            .and_then(toml::Value::as_str)
            .unwrap_or("release/post-tag-sync")
            .to_owned(),
        handoff_branch: section
            .get("handoff_branch")
            .and_then(toml::Value::as_str)
            .unwrap_or("release/changelog-sync")
            .to_owned(),
        app_client_id: section
            .get("app_client_id")
            .and_then(toml::Value::as_str)
            .map(str::to_owned),
        tag_workflow: section
            .get("tag_workflow")
            .and_then(toml::Value::as_str)
            .map(str::to_owned),
        ..HookConfig::default()
    };
    if let Some(identity) = section.get("bot_identity").and_then(toml::Value::as_table) {
        if let Some(name) = identity.get("name").and_then(toml::Value::as_str) {
            name.clone_into(&mut cfg.bot_name);
        }
        if let Some(email) = identity.get("email").and_then(toml::Value::as_str) {
            email.clone_into(&mut cfg.bot_email);
        }
    }
    cfg
}

#[cfg(test)]
fn run_hook(
    config: &HookConfig,
    tag: &str,
    cwd: &Path,
    state_root: &Path,
    mode: RuntimeMode,
    global_dir: &Path,
) -> HookResult {
    run_hook_with_api(
        config,
        tag,
        cwd,
        state_root,
        mode,
        global_dir,
        &|cwd, args| gh_api_json(cwd, args),
    )
}

fn run_hook_with_api(
    config: &HookConfig,
    tag: &str,
    cwd: &Path,
    state_root: &Path,
    mode: RuntimeMode,
    global_dir: &Path,
    api: &GhApi<'_>,
) -> HookResult {
    let mut result = HookResult::default();
    if !config.enabled {
        result.skipped_reason = Some(String::from("hook disabled in config"));
        return result;
    }
    if !glob_matches(&config.only_for_tag_pattern, tag) {
        result.skipped_reason = Some(format!(
            "tag {tag:?} does not match {:?}",
            config.only_for_tag_pattern
        ));
        return result;
    }
    let mut hook = Command::new("sh");
    crate::queue_arm_gate::strip_queue_authority(&mut hook);
    let command = hook
        .arg("-c")
        .arg(&config.command)
        .current_dir(cwd)
        .output();
    result.ran_command = true;
    let output = match command {
        Ok(output) => output,
        Err(error) => {
            result.command_exit = 127;
            result.error = Some(format!(
                "command {:?} failed to spawn: {error}",
                config.command
            ));
            return result;
        }
    };
    result.command_exit = output.status.code().unwrap_or(1);
    if !output.status.success() {
        result.error = Some(format!(
            "command {:?} exited {}\nstdout: {}\nstderr: {}",
            config.command,
            result.command_exit,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
        return result;
    }

    result.watched_diffed = watched_diffs(cwd, &config.watch);
    if result.watched_diffed.is_empty() {
        return result;
    }
    let diffed = result.watched_diffed.clone();
    if let Err(error) = commit_and_push_docs(
        cwd,
        state_root,
        mode,
        global_dir,
        config,
        tag,
        &diffed,
        &mut result,
        api,
    ) {
        result.error = Some(error);
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn commit_and_push_docs(
    cwd: &Path,
    state_root: &Path,
    mode: RuntimeMode,
    global_dir: &Path,
    config: &HookConfig,
    tag: &str,
    diffed: &[String],
    result: &mut HookResult,
    api: &GhApi<'_>,
) -> Result<(), String> {
    validate_hook_push_mode(&config.push_mode)?;
    if config.push_mode == "handoff" {
        validate_handoff_branch(&config.handoff_branch, &config.branch)?;
    }
    let mut add_args = vec![String::from("add"), String::from("--")];
    add_args.extend(diffed.iter().cloned());
    run_git_owned(cwd, &add_args)?;
    run_git(cwd, &["config", "user.name", &config.bot_name])?;
    run_git(cwd, &["config", "user.email", &config.bot_email])?;
    let subject = release_bot_commit_subject(&config.push_mode, tag);
    let mut commit_args = vec![
        "commit".to_owned(),
        "-m".to_owned(),
        subject,
        "-m".to_owned(),
        String::from(
            "Automated by shipyard release-bot hook run after tag push, so CHANGELOG.md and the GitHub Release page stay in sync.",
        ),
        "-m".to_owned(),
        String::new(),
    ];
    for trailer in &config.trailers {
        commit_args.push("-m".to_owned());
        commit_args.push(trailer.clone());
    }
    if config.push_mode == "direct" {
        run_git_owned(cwd, &commit_args)?;
    } else {
        let commit_date = run_git_capture(cwd, &["log", "-1", "--format=%cI", tag])?;
        run_git_owned_with_date(cwd, &commit_args, &commit_date)?;
    }
    result.committed = true;
    match config.push_mode.as_str() {
        "pr" => push_via_pr(cwd, state_root, mode, global_dir, config, tag, result),
        "handoff" => {
            let repo = detect_repo_from_remote(cwd, None)
                .ok_or_else(|| "can't detect owner/repo from git remote".to_owned())?;
            push_via_handoff(cwd, config, tag, result, api, &repo)
        }
        "direct" => push_direct(cwd, config, result),
        other => Err(format!(
            "invalid release.post_tag_hook.push_mode {other:?}; expected `direct`, `pr` or `handoff`"
        )),
    }
}

fn validate_hook_push_mode(push_mode: &str) -> Result<(), String> {
    match push_mode {
        "direct" | "pr" | "handoff" => Ok(()),
        other => Err(format!(
            "invalid release.post_tag_hook.push_mode {other:?}; expected `direct`, `pr` or `handoff`"
        )),
    }
}

// push_mode = "direct" (default): --ff-only push straight to `branch`, with a
// fetch+rebase retry on a lost race. A GitHub "Require merge queue" rule rejects
// this (it blocks ALL direct pushes to the protected branch) — use "pr" there.
fn push_direct(cwd: &Path, config: &HookConfig, result: &mut HookResult) -> Result<(), String> {
    for attempt in 1..=config.max_push_attempts.max(1) {
        result.attempts = attempt;
        if run_git(
            cwd,
            &["push", &config.remote, &branch_push_refspec(&config.branch)],
        )
        .is_ok()
        {
            result.pushed = true;
            return Ok(());
        }
        let _ = run_git(cwd, &["rebase", "--abort"]);
        run_git(cwd, &["fetch", &config.remote, &config.branch])?;
        run_git(
            cwd,
            &["rebase", &format!("{}/{}", config.remote, config.branch)],
        )?;
    }
    Err(format!(
        "git push failed after {} attempt(s)",
        config.max_push_attempts.max(1)
    ))
}

fn branch_push_refspec(branch: &str) -> String {
    format!("HEAD:refs/heads/{branch}")
}

// push_mode = "pr": push the bot commit to an immutable branch, open a PR,
// wait for required checks, and enqueue exactly that SHA (a direct push would
// violate "Require merge queue"). `gh` authenticates via the ambient client.
#[allow(clippy::too_many_lines)]
fn push_via_pr(
    cwd: &Path,
    state_root: &Path,
    mode: RuntimeMode,
    global_dir: &Path,
    config: &HookConfig,
    tag: &str,
    result: &mut HookResult,
) -> Result<(), String> {
    let repo = detect_repo_from_remote(cwd, None)
        .ok_or_else(|| "can't detect owner/repo from git remote".to_owned())?;
    let preflight = if target_requires_merge_queue(cwd, &repo, &config.branch)? {
        Some(
            preflight_mutation_authority(
                state_root,
                cwd,
                mode,
                global_dir,
                &repo,
                &config.branch,
            )
            .map_err(|error| {
                format!(
                    "{error}; merge-queue PR mode now requires a dedicated authority host. Configure machine-global [merge_queue].mutation_machine, set its runner tag, and rerun `shipyard release-bot hook install` so the workflow no longer targets a GitHub-hosted runner"
                )
            })?,
        )
    } else {
        None
    };
    let local_commit = run_git_capture(cwd, &["rev-parse", "HEAD"])?;
    ensure_release_commit_is_based_on_target(cwd, config)?;
    let pr_branch = release_bot_branch(&config.pr_branch_prefix, tag);
    let existing = find_open_release_bot_pr(cwd, &pr_branch, &repo)?;
    let (target, commit) = if let Some(target) = existing {
        let commit = target["headRefOid"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "existing release-bot PR omitted headRefOid".to_owned())?
            .to_owned();
        if commit != local_commit {
            return Err(format!(
                "existing release-bot PR head {commit} does not match deterministic generated commit {local_commit} for tag `{tag}`"
            ));
        }
        validate_release_bot_repository(&target, &repo)?;
        validated_release_bot_pr(&target, &commit, &config.branch)?;
        match target["state"].as_str() {
            Some("MERGED") => return Ok(()),
            Some("OPEN") => {}
            Some(state) => {
                return Err(format!(
                    "release-bot PR for deterministic head {commit} is {state}; refusing to replace it"
                ));
            }
            None => return Err("existing release-bot PR omitted state".to_owned()),
        }
        (target, commit)
    } else {
        record_pr_push_attempt(result);
        attach_and_push_release_bot_branch(cwd, &config.remote, &pr_branch)?;
        result.pushed = true;
        create_release_bot_pr(cwd, config, tag, &pr_branch)?;
        let target = run_gh_json(
            cwd,
            &[
                "pr",
                "view",
                &pr_branch,
                "--json",
                "number,id,state,headRefOid,baseRefName,headRepository,headRepositoryOwner,isCrossRepository",
            ],
        )?;
        validate_release_bot_repository(&target, &repo)?;
        (target, local_commit)
    };
    // Verify the immutable ref before waiting and again immediately before the
    // server-side exact-head enqueue mutation.
    let (pr, _, _, _) = validated_release_bot_pr(&target, &commit, &config.branch)?;
    // The immutable PR now exists without any auto-merge authority. Release
    // process-wide serialization while required checks run; admission below
    // reacquires authority and revalidates the exact head and base.
    drop(preflight);
    let pr_text = pr.to_string();
    let target = run_gh_json(
        cwd,
        &[
            "pr",
            "view",
            &pr_text,
            "--json",
            "number,id,state,headRefOid,baseRefName,headRepository,headRepositoryOwner,isCrossRepository",
        ],
    )?;
    validate_release_bot_repository(&target, &repo)?;
    let (revalidated_pr, _, head, base) =
        validated_release_bot_pr(&target, &commit, &config.branch)?;
    if revalidated_pr != pr {
        return Err(format!(
            "release-bot PR identity changed from #{pr} to #{revalidated_pr}; refusing queue admission"
        ));
    }
    wait_for_required_pr_checks(cwd, pr)?;
    let store = ShipStateStore::new(state_root.join("ship"))
        .map_err(|error| format!("failed to open ship-state store: {error}"))?;
    seed_release_bot_ship_state(&store, pr, &repo, &pr_branch, &base, &head)?;
    let request = AutoMergeRequest {
        mode,
        global_dir: global_dir.to_path_buf(),
        pr,
        merge_method: MergeMethod::Merge,
        delete_branch: false,
        admin: false,
        pr_snapshot_file: None,
        merge_command: None,
        merge_result: None,
        expected_validation: None,
    };
    supervise_release_bot_admission(&store, cwd, &request)
}

const HANDOFF_LABEL: &str = "shipyard:managed";
const HANDOFF_CONTEXT: &str = "shipyard/steward-handoff";
const HANDOFF_DESCRIPTION: &str = "Managed handoff changelog-sync";

/// `gh api <args>` through the ambient client, parsed as JSON (null when the
/// response is empty).
#[cfg(test)]
fn gh_api_json(cwd: &Path, args: &[&str]) -> Result<Value, String> {
    let mut full = vec!["api"];
    full.extend_from_slice(args);
    let output = ambient_gh()
        .args(&full)
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("failed to run gh {}: {error}", full.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "gh {} failed: {}",
            full.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if output.stdout.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("gh {} returned malformed JSON: {error}", full.join(" ")))
}

fn gh_api_json_with_route(
    route: &ReleaseBotGh<'_>,
    cwd: &Path,
    args: &[&str],
) -> Result<Value, String> {
    let repo = detect_repo_from_remote(cwd, None)
        .ok_or_else(|| "can't detect owner/repo from git remote".to_owned())?;
    let mut full = vec!["api"];
    full.extend_from_slice(args);
    let output = gh(route, &repo)?
        .args(&full)
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("failed to run gh {}: {error}", full.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "gh {} failed: {}",
            full.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if output.stdout.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("gh {} returned malformed JSON: {error}", full.join(" ")))
}

/// The handoff branch is force-pushed, so it must be a bot-owned branch and
/// never the protected base: a valid name under `release/`, not the base.
fn validate_handoff_branch(branch: &str, base: &str) -> Result<(), String> {
    let valid_chars = branch
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'));
    let valid = valid_chars
        && branch.starts_with("release/")
        && branch.len() > "release/".len()
        && !branch.contains("..")
        && !branch.contains("//")
        && !branch.ends_with('/')
        && !branch.to_ascii_lowercase().ends_with(".lock")
        && branch.split('/').all(|part| !part.starts_with('.'));
    if !valid {
        return Err(format!(
            "release.post_tag_hook.handoff_branch {branch:?} must be a valid branch name under `release/`; it is force-pushed"
        ));
    }
    if branch == base {
        return Err(format!(
            "release.post_tag_hook.handoff_branch {branch:?} is the base branch; refusing to force-push it"
        ));
    }
    Ok(())
}

/// The open pull request to reuse for the handoff branch, if any. Only a pull
/// request opened by a bot account that already carries the managed label is
/// ours; any other open pull request on this head refuses the run, before
/// anything is pushed.
fn bot_owned_handoff_pull(
    listing: &Value,
    branch: &str,
    repo: &str,
    base: &str,
) -> Result<Option<u64>, String> {
    let mut owned = Vec::new();
    for pull in listing.as_array().into_iter().flatten() {
        if pull["head"]["ref"] != branch || pull["head"]["repo"]["full_name"] != repo {
            continue;
        }
        let number = pull["number"].as_u64().unwrap_or_default();
        let by_bot = pull["user"]["type"] == "Bot";
        let managed = pull["labels"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|label| label["name"] == HANDOFF_LABEL);
        if !(by_bot && managed) {
            return Err(format!(
                "open pull request #{number} on `{branch}` was not opened by the release bot with the `{HANDOFF_LABEL}` label; refusing to update, label or push over it"
            ));
        }
        if pull["base"]["ref"] != base {
            return Err(format!(
                "open pull request #{number} on `{branch}` targets a base other than `{base}`; refusing to update, label or push over it"
            ));
        }
        owned.push(number);
    }
    if owned.len() > 1 {
        let names = owned
            .iter()
            .map(|number| format!("#{number}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "several open pull requests use `{branch}` ({names}); refusing to choose one, close the extras"
        ));
    }
    Ok(owned.into_iter().next())
}

/// Injectable `gh api` caller so tests can record the calls.
type GhApi<'a> = dyn Fn(&Path, &[&str]) -> Result<Value, String> + 'a;

fn handoff_pull_title(tag: &str) -> String {
    format!("docs: regenerate changelog for {tag}")
}

fn handoff_pull_body(tag: &str, base: &str) -> String {
    format!(
        "Automated by `shipyard release-bot hook run` after tag `{tag}`. CHANGELOG.md is \
         regenerated from the full tag graph, so this one bot-owned pull request always carries \
         the cumulative result and later tags replace its head. `{base}` is protected and takes \
         no direct push; this pull request lands only with green required checks and a \
         reviewer's exact-head approval. The hook does not wait for checks and does not \
         enqueue or merge.\n"
    )
}

// push_mode = "handoff": one coalesced bot-owned branch and pull request,
// handed to the merge steward. The commit is the one the hook just made on the
// release tag; its parent is verified to be on `branch`. The token that pushes
// and calls the API must come from a GitHub App (events from the default
// workflow token start no workflows, so required checks would never run).
#[allow(clippy::too_many_lines)]
fn push_via_handoff(
    cwd: &Path,
    config: &HookConfig,
    tag: &str,
    result: &mut HookResult,
    api: &GhApi<'_>,
    repo: &str,
) -> Result<(), String> {
    validate_handoff_branch(&config.handoff_branch, &config.branch)?;
    ensure_release_commit_is_based_on_target(cwd, config)?;
    let head = run_git_capture(cwd, &["rev-parse", "HEAD"])?;
    let pr_branch = config.handoff_branch.as_str();
    let owner = repo.split('/').next().unwrap_or_default();
    let listing = api(
        cwd,
        &[&format!(
            "repos/{repo}/pulls?state=open&head={owner}:{pr_branch}&per_page=100"
        )],
    )?;
    let number = bot_owned_handoff_pull(&listing, pr_branch, repo, &config.branch)?;
    let existing = run_git_capture(
        cwd,
        &[
            "ls-remote",
            "--heads",
            &config.remote,
            &format!("refs/heads/{pr_branch}"),
        ],
    )?
    .split_whitespace()
    .next()
    .map(str::to_owned);
    result.attempts = 1;
    if let (Some(tip), None) = (existing.as_deref(), number) {
        // A branch with no managed PR is only ours when it is a leftover of a
        // merged handoff, i.e. its tip is already on the base. Anything else
        // may be someone's work and is never overwritten.
        let merged = run_git(
            cwd,
            &[
                "fetch",
                "--quiet",
                &config.remote,
                &format!("refs/heads/{pr_branch}"),
            ],
        )
        .is_ok()
            && Command::new("git")
                .args([
                    "merge-base",
                    "--is-ancestor",
                    tip,
                    &format!("{}/{}", config.remote, config.branch),
                ])
                .current_dir(cwd)
                .status()
                .is_ok_and(|status| status.success());
        if !merged {
            return Err(format!(
                "branch `{pr_branch}` already exists on `{}` with no matching `{HANDOFF_LABEL}` bot pull request and unmerged commits; refusing to overwrite it",
                config.remote
            ));
        }
    }
    if existing.as_deref() != Some(head.as_str()) {
        // The bot owns this branch; replacing it is how the changelog
        // coalesces. The lease refuses to clobber a head this run did not
        // observe.
        run_git(cwd, &["switch", "-C", pr_branch])?;
        let lease = format!(
            "--force-with-lease=refs/heads/{pr_branch}:{}",
            existing.as_deref().unwrap_or("")
        );
        run_git_supervised(
            cwd,
            &[
                "push",
                &lease,
                &config.remote,
                &branch_push_refspec(pr_branch),
            ],
        )?;
        result.pushed = true;
    }
    let title = handoff_pull_title(tag);
    let body = handoff_pull_body(tag, &config.branch);
    let number = if let Some(number) = number {
        api(
            cwd,
            &[
                "-X",
                "PATCH",
                &format!("repos/{repo}/pulls/{number}"),
                "-f",
                &format!("title={title}"),
                "-f",
                &format!("body={body}"),
            ],
        )?;
        number
    } else {
        let created = api(
            cwd,
            &[
                "-X",
                "POST",
                &format!("repos/{repo}/pulls"),
                "-f",
                &format!("title={title}"),
                "-f",
                &format!("head={pr_branch}"),
                "-f",
                &format!("base={}", config.branch),
                "-f",
                &format!("body={body}"),
            ],
        )?;
        created["number"]
            .as_u64()
            .ok_or_else(|| "created changelog pull request omitted its number".to_owned())?
    };
    // Hand the exact head to the merge steward. A later push by anyone else
    // carries no handoff status, so it is not admitted.
    api(
        cwd,
        &[
            "-X",
            "POST",
            &format!("repos/{repo}/issues/{number}/labels"),
            "-f",
            &format!("labels[]={HANDOFF_LABEL}"),
        ],
    )?;
    api(
        cwd,
        &[
            "-X",
            "POST",
            &format!("repos/{repo}/statuses/{head}"),
            "-f",
            "state=success",
            "-f",
            &format!("context={HANDOFF_CONTEXT}"),
            "-f",
            &format!("description={HANDOFF_DESCRIPTION}"),
        ],
    )?;
    Ok(())
}

fn record_pr_push_attempt(result: &mut HookResult) {
    result.attempts = 1;
}

fn attach_and_push_release_bot_branch(
    cwd: &Path,
    remote: &str,
    branch: &str,
) -> Result<(), String> {
    // Tag-triggered Actions checkouts are detached. Attach the deterministic
    // PR branch before pushing so repository pre-push hooks can validate the
    // branch state instead of rejecting an otherwise explicit refspec.
    run_git(cwd, &["switch", "-C", branch])?;
    run_git_supervised(cwd, &["push", remote, &branch_push_refspec(branch)])
}

fn ensure_release_commit_is_based_on_target(cwd: &Path, config: &HookConfig) -> Result<(), String> {
    run_git(cwd, &["fetch", &config.remote, &config.branch])?;
    let generated_parent = run_git_capture(cwd, &["rev-parse", "HEAD^"])?;
    let target = format!("{}/{}", config.remote, config.branch);
    let status = Command::new("git")
        .args(["merge-base", "--is-ancestor", &generated_parent, &target])
        .current_dir(cwd)
        .status()
        .map_err(|error| format!("failed to verify release tag ancestry: {error}"))?;
    if status.success() {
        return Ok(());
    }
    Err(format!(
        "release tag commit {generated_parent} is not an ancestor of configured target {target}; refusing to open a PR that could contain unrelated divergent commits"
    ))
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum RequiredCheckState {
    Passed,
    NoChecks,
    Pending,
    Failed(Vec<String>),
}

fn wait_for_required_pr_checks(cwd: &Path, pr: u64) -> Result<(), String> {
    let deadline = std::time::Instant::now() + Duration::from_hours(2);
    let mut no_checks_since = None;
    loop {
        match required_pr_check_state(cwd, pr)? {
            RequiredCheckState::Passed => return Ok(()),
            RequiredCheckState::NoChecks => {
                let observed_at = no_checks_since.get_or_insert_with(std::time::Instant::now);
                if observed_at.elapsed() >= Duration::from_secs(30) {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_secs(5));
            }
            RequiredCheckState::Failed(checks) => {
                return Err(format!(
                    "release-bot PR #{pr} has failed required checks: {}",
                    checks.join(", ")
                ));
            }
            RequiredCheckState::Pending if std::time::Instant::now() >= deadline => {
                return Err(format!(
                    "timed out waiting for required checks on release-bot PR #{pr}"
                ));
            }
            RequiredCheckState::Pending => {
                no_checks_since = None;
                std::thread::sleep(Duration::from_secs(15));
            }
        }
    }
}

fn required_pr_check_state(cwd: &Path, pr: u64) -> Result<RequiredCheckState, String> {
    let output = ambient_gh()
        .args([
            "pr",
            "checks",
            &pr.to_string(),
            "--required",
            "--json",
            "bucket,name,state",
        ])
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("failed to inspect required checks for PR #{pr}: {error}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    interpret_required_check_output(output.status.success(), &output.stdout, &stderr)
        .map_err(|error| format!("failed to inspect required checks for PR #{pr}: {error}"))
}

fn interpret_required_check_output(
    success: bool,
    stdout: &[u8],
    stderr: &str,
) -> Result<RequiredCheckState, String> {
    if success && let Ok(rows) = serde_json::from_slice::<Vec<Value>>(stdout) {
        return classify_required_check_rows(&rows);
    }
    if no_required_checks_reported(stderr) {
        return Ok(RequiredCheckState::NoChecks);
    }
    Err(stderr.to_owned())
}

fn no_required_checks_reported(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("no required checks reported on the") && lower.contains("branch")
}

fn classify_required_check_rows(rows: &[Value]) -> Result<RequiredCheckState, String> {
    if rows.is_empty() {
        return Ok(RequiredCheckState::NoChecks);
    }
    let mut pending = false;
    let mut failed = Vec::new();
    for row in rows {
        let name = row["name"].as_str().unwrap_or("<unnamed>").to_owned();
        match row["bucket"].as_str().unwrap_or("") {
            "pass" | "skipping" => {}
            "pending" => pending = true,
            "fail" | "cancel" => failed.push(name),
            bucket => {
                return Err(format!(
                    "required check {name} returned unknown bucket {bucket:?}"
                ));
            }
        }
    }
    if !failed.is_empty() {
        Ok(RequiredCheckState::Failed(failed))
    } else if pending {
        Ok(RequiredCheckState::Pending)
    } else {
        Ok(RequiredCheckState::Passed)
    }
}

fn seed_release_bot_ship_state(
    store: &ShipStateStore,
    pr: u64,
    repo: &str,
    head_branch: &str,
    base: &str,
    head: &str,
) -> Result<(), String> {
    let lock = store
        .lock_pr_scoped(repo, pr)
        .map_err(|error| format!("failed to lock release-bot ship-state: {error}"))?;
    let mut state = if let Some(existing) = store.get_locked_scoped(repo, pr, &lock) {
        if canonical_repository(&existing.repo) != canonical_repository(repo)
            || existing.base_branch != base
            || existing.head_sha != head
        {
            return Err(format!(
                "existing ship-state for release-bot PR #{pr} does not match {repo} {base} {head}"
            ));
        }
        existing
    } else {
        ShipState::new(pr, repo, head_branch.to_owned(), base, head, "release-bot")
    };
    state
        .evidence_snapshot
        .insert("release-bot-required-checks".to_owned(), "pass".to_owned());
    state.touch();
    store
        .save_scoped_locked(&state, &lock)
        .map_err(|error| format!("failed to persist release-bot ship-state: {error}"))
}

fn supervise_release_bot_admission(
    store: &ShipStateStore,
    cwd: &Path,
    request: &AutoMergeRequest,
) -> Result<(), String> {
    let deadline = std::time::Instant::now() + Duration::from_hours(2);
    loop {
        let outcome = execute_auto_merge(store, cwd, request)
            .map_err(|error| format!("release-bot queue supervision failed: {error}"))?;
        match outcome {
            AutoMergeOutcome::AlreadyMerged | AutoMergeOutcome::Merged { .. } => return Ok(()),
            AutoMergeOutcome::Enqueued => {
                let repository = super::branch_cmd::detect_repo_from_remote(cwd, None);
                let state = repository
                    .as_ref()
                    .and_then(|repo| store.get_scoped(repo, request.pr))
                    .or_else(|| store.get(request.pr))
                    .ok_or_else(|| {
                        format!("release-bot ship-state disappeared for PR #{}", request.pr)
                    })?;
                if state.merge_queue_enqueue_succeeded_at.is_some()
                    || state.merge_queue_observed_at.is_some()
                {
                    return Ok(());
                }
            }
            AutoMergeOutcome::MergeFailed { error } if merge_queue_lock_contended(&error) => {}
            outcome => {
                return Err(format!(
                    "release-bot exact-head queue supervision did not admit PR #{}: {outcome:?}",
                    request.pr
                ));
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for authoritative queue admission of release-bot PR #{}",
                request.pr
            ));
        }
        std::thread::sleep(Duration::from_secs(15));
    }
}

fn merge_queue_lock_contended(error: &str) -> bool {
    error.contains("another Shipyard process is performing a merge-queue mutation")
        || error.contains("another Shipyard process owns merge-queue mutation authority")
}

fn find_open_release_bot_pr(
    cwd: &Path,
    branch: &str,
    expected_repo: &str,
) -> Result<Option<Value>, String> {
    let result = run_gh_json(
        cwd,
        &[
            "pr",
            "list",
            "--head",
            branch,
            "--state",
            "all",
            "--limit",
            "1",
            "--json",
            "number,id,state,headRefOid,baseRefName,headRepository,headRepositoryOwner,isCrossRepository",
        ],
    )?;
    let target = result.as_array().and_then(|items| items.first()).cloned();
    if let Some(target) = target.as_ref() {
        validate_release_bot_repository(target, expected_repo)?;
    }
    Ok(target)
}

fn create_release_bot_pr(
    cwd: &Path,
    config: &HookConfig,
    tag: &str,
    branch: &str,
) -> Result<(), String> {
    let title = format!("docs: regenerate changelog for {tag}");
    let body = format!(
        "Automated by shipyard release-bot hook run after tag `{tag}` — routes the CHANGELOG.md regeneration through a PR so it lands via the merge queue instead of a direct push to `{}`.",
        config.branch
    );
    run_gh(
        cwd,
        &[
            "pr",
            "create",
            "--base",
            &config.branch,
            "--head",
            branch,
            "--title",
            &title,
            "--body",
            &body,
        ],
    )
    .map_err(|error| format!("gh pr create failed: {error}"))
}

fn release_bot_branch(prefix: &str, tag: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(tag.as_bytes()));
    format!("{prefix}-{}-{}", sanitize_ref_component(tag), &digest[..12])
}

fn release_bot_commit_subject(push_mode: &str, tag: &str) -> String {
    if push_mode == "direct" {
        format!("docs: regenerate changelog for {tag} [skip ci]")
    } else {
        format!("docs: regenerate changelog for {tag}")
    }
}

fn validate_release_bot_base(actual: &str, expected: &str) -> Result<(), String> {
    if actual == expected {
        Ok(())
    } else {
        Err(format!(
            "release-bot PR targets `{actual}`, expected configured base `{expected}`; refusing queue admission"
        ))
    }
}

fn validate_release_bot_repository(target: &Value, expected_repo: &str) -> Result<(), String> {
    let (expected_owner, expected_name) = expected_repo
        .split_once('/')
        .ok_or_else(|| format!("invalid expected repository `{expected_repo}`"))?;
    let owner = target["headRepositoryOwner"]["login"]
        .as_str()
        .ok_or_else(|| "gh pr view omitted headRepositoryOwner.login".to_owned())?;
    let name = target["headRepository"]["name"]
        .as_str()
        .ok_or_else(|| "gh pr view omitted headRepository.name".to_owned())?;
    let cross_repo = target["isCrossRepository"]
        .as_bool()
        .ok_or_else(|| "gh pr view omitted isCrossRepository".to_owned())?;
    if cross_repo || owner != expected_owner || name != expected_name {
        return Err(format!(
            "release-bot PR head belongs to {owner}/{name}, expected same-repository head in {expected_repo}"
        ));
    }
    Ok(())
}

fn validated_release_bot_pr(
    target: &Value,
    expected_head: &str,
    expected_base: &str,
) -> Result<(u64, String, String, String), String> {
    let pr = target["number"]
        .as_u64()
        .ok_or_else(|| "gh pr view omitted PR number".to_owned())?;
    let id = target["id"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "gh pr view omitted GraphQL id".to_owned())?;
    let head = target["headRefOid"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "gh pr view omitted headRefOid".to_owned())?;
    let base = target["baseRefName"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "gh pr view omitted baseRefName".to_owned())?;
    validate_release_bot_head(head, expected_head)?;
    validate_release_bot_base(base, expected_base)?;
    Ok((pr, id.to_owned(), head.to_owned(), base.to_owned()))
}

fn validate_release_bot_head(actual: &str, expected: &str) -> Result<(), String> {
    if actual == expected {
        Ok(())
    } else {
        Err(format!(
            "release-bot PR head changed to `{actual}`, expected immutable head `{expected}`; refusing queue admission"
        ))
    }
}

// Make a tag safe as a git ref component (tags like `v1.2.3` are already safe;
// this guards odd characters so `pr_branch` is always a valid ref).
fn sanitize_ref_component(tag: &str) -> String {
    tag.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn watched_diffs(cwd: &Path, paths: &[String]) -> Vec<String> {
    let mut diffed = Vec::new();
    for path in paths {
        let status = Command::new("git")
            .args(["status", "--porcelain", "--", path])
            .current_dir(cwd)
            .output()
            .is_ok_and(|output| !output.stdout.is_empty());
        if status {
            diffed.push(path.clone());
            continue;
        }
        let changed = Command::new("git")
            .args(["diff", "--quiet", "HEAD", "--", path])
            .current_dir(cwd)
            .status()
            .is_ok_and(|status| !status.success());
        if changed {
            diffed.push(path.clone());
        }
    }
    diffed
}

fn list_secrets(repo_slug: &str, gh_command: &ReleaseBotGh<'_>) -> Option<Vec<Value>> {
    let output = gh(gh_command, repo_slug)
        .ok()?
        .args([
            "api",
            &format!("repos/{repo_slug}/actions/secrets"),
            "--paginate",
        ])
        .output()
        .ok()?;
    if !output.status.success() || output.stdout.is_empty() {
        return None;
    }
    let data = serde_json::from_slice::<Value>(&output.stdout).ok()?;
    data.get("secrets")?.as_array().cloned()
}

fn last_workflow_run(
    repo_slug: &str,
    workflow: &str,
    gh_command: &ReleaseBotGh<'_>,
) -> Option<Value> {
    let output = gh(gh_command, repo_slug)
        .ok()?
        .args([
            "run",
            "list",
            "--workflow",
            workflow,
            "--repo",
            repo_slug,
            "--limit",
            "1",
            "--json",
            "databaseId,status,conclusion,createdAt",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice::<Vec<Value>>(&output.stdout)
        .ok()?
        .into_iter()
        .next()
}

fn detect_checkout_auth_failure(
    repo_slug: &str,
    run_id: u64,
    gh_command: &ReleaseBotGh<'_>,
) -> Option<String> {
    let output = gh(gh_command, repo_slug)
        .ok()?
        .args([
            "run",
            "view",
            &run_id.to_string(),
            "--repo",
            repo_slug,
            "--log-failed",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let log = String::from_utf8_lossy(&output.stdout).to_lowercase();
    (log.contains("could not read username") || log.contains("authentication failed"))
        .then(|| String::from("auth"))
}

fn set_secret(
    repo_slug: &str,
    token: &str,
    gh_command: &ReleaseBotGh<'_>,
) -> Result<(), CliFailure> {
    let mut command = gh(gh_command, repo_slug).map_err(|error| CliFailure::new(1, error))?;
    command.args([
        "secret",
        "set",
        "RELEASE_BOT_TOKEN",
        "--repo",
        repo_slug,
        "--body",
        "-",
    ]);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| CliFailure::new(1, format!("couldn't run `gh secret set`: {error}")))?;
    child
        .stdin
        .as_mut()
        .ok_or_else(|| CliFailure::new(1, "failed to open gh stdin"))?
        .write_all(token.as_bytes())
        .map_err(|error| CliFailure::new(1, format!("failed to write token to gh: {error}")))?;
    let output = child.wait_with_output().map_err(|error| {
        CliFailure::new(1, format!("failed waiting for gh secret set: {error}"))
    })?;
    if output.status.success() {
        Ok(())
    } else {
        Err(CliFailure::new(
            1,
            format!(
                "gh secret set failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ))
    }
}

fn verify_token(repo_slug: &str, gh_command: &ReleaseBotGh<'_>) -> Result<String, String> {
    let baseline = last_workflow_run(repo_slug, "auto-release.yml", gh_command)
        .and_then(|run| run.get("databaseId").and_then(Value::as_u64));
    let dispatch = gh(gh_command, repo_slug)?
        .args([
            "workflow",
            "run",
            "auto-release.yml",
            "--repo",
            repo_slug,
            "--ref",
            "main",
        ])
        .output()
        .map_err(|error| format!("couldn't dispatch verification workflow: {error}"))?;
    if !dispatch.status.success() {
        return Err(format!(
            "gh workflow run failed: {}",
            String::from_utf8_lossy(&dispatch.stderr).trim()
        ));
    }
    for _ in 0..30 {
        if let Some(run) = last_workflow_run(repo_slug, "auto-release.yml", gh_command)
            && run.get("status").and_then(Value::as_str) == Some("completed")
        {
            let run_id = run.get("databaseId").and_then(Value::as_u64);
            if baseline.is_none() || run_id > baseline {
                return Ok(run
                    .get("conclusion")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned());
            }
        }
        std::thread::sleep(Duration::from_secs(10));
    }
    Err(String::from(
        "verification workflow didn't complete in 5 min",
    ))
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<(), String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("failed to run git {}: {error}", args.join(" ")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn run_git_supervised(cwd: &Path, args: &[&str]) -> Result<(), String> {
    let output = crate::supervised::git_push_supervised(cwd)
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("failed to run git {}: {error}", args.join(" ")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn run_git_capture(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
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

fn run_git_owned(cwd: &Path, args: &[String]) -> Result<(), String> {
    let arg_refs = args.iter().map(String::as_str).collect::<Vec<_>>();
    run_git(cwd, &arg_refs)
}

fn run_git_owned_with_date(cwd: &Path, args: &[String], date: &str) -> Result<(), String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .output()
        .map_err(|error| format!("failed to run git {}: {error}", args.join(" ")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

// Run `gh` in `cwd` via shipyard's ambient GhClient (same auth path as
// src/pr.rs). Used by push_via_pr to open, watch, and enqueue the changelog PR.
fn run_gh(cwd: &Path, args: &[&str]) -> Result<(), String> {
    let output = ambient_gh()
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("failed to run gh {}: {error}", args.join(" ")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "gh {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn run_gh_json(cwd: &Path, args: &[&str]) -> Result<Value, String> {
    let output = ambient_gh()
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|error| format!("failed to run gh {}: {error}", args.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "gh {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("gh {} returned malformed JSON: {error}", args.join(" ")))
}

/// How the release-bot status, setup and install commands reach GitHub. On a
/// host this is the configured client (the Shipyard App token on the fleet),
/// routed to the repository each call names, so none of them needs the
/// owner's `gh` login. Tests pass a fake `gh` and no token.
pub(super) struct ReleaseBotGh<'a> {
    client: Option<GhClient>,
    binary: Option<&'a Path>,
    test_token: Option<String>,
}

impl ReleaseBotGh<'_> {
    fn configured(config: &LoadedConfig) -> Result<Self, CliFailure> {
        let client = GhClient::from_loaded_config(config)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        Ok(Self {
            client: Some(client),
            binary: None,
            test_token: None,
        })
    }
}

#[cfg(test)]
impl<'a> ReleaseBotGh<'a> {
    /// No token and the ambient `gh`, for tests that never reach GitHub.
    fn fake_none() -> Self {
        Self {
            client: None,
            binary: None,
            test_token: None,
        }
    }

    fn fake(binary: &'a Path) -> Self {
        Self {
            client: Some(GhClient::ambient()),
            binary: Some(binary),
            test_token: Some(String::from("test-release-app-token")),
        }
    }
}

/// `gh` for a call against `repo_slug`, carrying that repository's token.
fn gh(route: &ReleaseBotGh<'_>, repo_slug: &str) -> Result<Command, String> {
    let mut command = if let Some(client) = &route.client {
        client
            .clone()
            .with_repo_override(repo_slug)
            .and_then(|client| {
                client.prepare_command(
                    Path::new("."),
                    route.binary,
                    GhSupervision::Unsupervised,
                    GhAuthPolicy::Default,
                )
            })
            .map_err(|error| format!("GitHub auth for {repo_slug}: {error}"))?
    } else {
        GhClient::ambient()
            .prepare_command(
                Path::new("."),
                route.binary,
                GhSupervision::Unsupervised,
                GhAuthPolicy::AmbientOnly,
            )
            .expect("ambient gh command preparation should not fail")
    };
    if let Some(token) = &route.test_token {
        command.env("GH_TOKEN", token);
    }
    Ok(command)
}

// The post-tag hook's PR route runs in the release workflow, where `gh`
// authenticates from the workflow's own environment.
fn ambient_gh() -> Command {
    GhClient::ambient()
        .prepare_command(
            Path::new("."),
            None,
            GhSupervision::Unsupervised,
            GhAuthPolicy::AmbientOnly,
        )
        .expect("ambient gh command preparation should not fail")
}

fn parse_time(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

fn optional_string(value: Option<&str>) -> Value {
    value.map_or(Value::Null, Value::from)
}

fn string_array(table: &toml::Table, key: &str) -> Option<Vec<String>> {
    table.get(key)?.as_array().map(|items| {
        items
            .iter()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect()
    })
}

fn default_hook_trailers() -> Vec<String> {
    vec![
        String::from("Version-Bump: sdk=skip reason=\"docs-only automated regeneration\""),
        String::from("Skill-Update: skip skill=ci reason=\"no workflow shape change\""),
        String::from("Release: skip reason=\"bot commit; prevent recursive auto-release\""),
    ]
}

fn glob_matches(pattern: &str, text: &str) -> bool {
    glob_matches_bytes(pattern.as_bytes(), text.as_bytes())
}

fn glob_matches_bytes(pattern: &[u8], text: &[u8]) -> bool {
    match (pattern.first(), text.first()) {
        (None, None) => true,
        (Some(b'*'), _) => {
            glob_matches_bytes(&pattern[1..], text)
                || (!text.is_empty() && glob_matches_bytes(pattern, &text[1..]))
        }
        (Some(pattern_byte), Some(text_byte)) if pattern_byte == text_byte => {
            glob_matches_bytes(&pattern[1..], &text[1..])
        }
        _ => false,
    }
}

fn url_component(value: &str) -> String {
    value
        .bytes()
        .flat_map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                vec![char::from(byte)]
            }
            b' ' => vec!['+'],
            other => format!("%{other:02X}").chars().collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::path::Path;
    use std::path::PathBuf;
    use std::process::ExitCode;

    use chrono::{TimeZone, Utc};
    use serde_json::Value;

    use super::*;
    use crate::config::LocalOverlaySource;

    fn config_from_toml(contents: &str) -> LoadedConfig {
        LoadedConfig {
            data: contents.parse::<toml::Table>().expect("config TOML"),
            global_dir: PathBuf::from("/tmp/global"),
            project_dir: None,
            local_dir: None,
            local_overlay_source: LocalOverlaySource::None,
        }
    }

    fn empty_config() -> LoadedConfig {
        config_from_toml("")
    }

    fn decode_envelope(output: &[u8]) -> Value {
        let text = std::str::from_utf8(output).expect("utf8");
        serde_json::from_str(text).expect("json")
    }

    #[test]
    fn release_bot_state_seed_is_atomic_with_concurrent_provenance_update() {
        let temp = tempfile::tempdir().expect("temp");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let pr = 42;
        let mut initial = ShipState::new(
            pr,
            "owner/repo",
            "release/post-tag-sync/v0.79.0",
            "main",
            "a".repeat(40),
            "policy",
        );
        initial
            .evidence_snapshot
            .insert("initial".to_owned(), "pass".to_owned());
        store.save(&initial).expect("initial state");

        let lock = store.lock_pr_scoped("owner/repo", pr).expect("writer lock");
        let worker_store = store.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).expect("started");
            done_tx
                .send(seed_release_bot_ship_state(
                    &worker_store,
                    pr,
                    "owner/repo",
                    "release/post-tag-sync/v0.79.0",
                    "main",
                    &"a".repeat(40),
                ))
                .expect("result");
        });
        started_rx.recv().expect("worker started");
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err(),
            "release-bot seed bypassed the existing PR-state lock"
        );

        let mut concurrent = store
            .get_locked_scoped("owner/repo", pr, &lock)
            .expect("state");
        concurrent
            .evidence_snapshot
            .insert("concurrent-provenance".to_owned(), "pass".to_owned());
        store
            .save_scoped_locked(&concurrent, &lock)
            .expect("concurrent update");
        drop(lock);
        // Atomicity is proven by the blocked check above and the merged state
        // below, not by how fast the seed finishes. After the lock is released
        // it still does several synced file replaces, which can take seconds on
        // a loaded Windows runner, so this bound only guards against a hang.
        done_rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("seed completed")
            .expect("seed succeeded");
        worker.join().expect("worker");

        let saved = store.get_scoped("owner/repo", pr).expect("saved state");
        assert_eq!(saved.evidence_snapshot["initial"], "pass");
        assert_eq!(saved.evidence_snapshot["concurrent-provenance"], "pass");
        assert_eq!(
            saved.evidence_snapshot["release-bot-required-checks"],
            "pass"
        );
    }

    #[test]
    fn release_bot_state_seed_accepts_repository_case_alias() {
        let temp = tempfile::tempdir().expect("temp");
        let store = ShipStateStore::new(temp.path().join("ship")).expect("store");
        let pr = 42;
        let head = "a".repeat(40);
        let initial = ShipState::new(
            pr,
            "Owner/Repo",
            "release/post-tag-sync/v0.79.0",
            "main",
            &head,
            "policy",
        );
        store.save(&initial).expect("initial state");

        seed_release_bot_ship_state(
            &store,
            pr,
            "owner/repo",
            "release/post-tag-sync/v0.79.0",
            "main",
            &head,
        )
        .expect("case-only repository alias should resume existing state");

        let saved = store.get_scoped("owner/repo", pr).expect("saved state");
        assert_eq!(saved.repo, "Owner/Repo");
        assert_eq!(
            saved.evidence_snapshot["release-bot-required-checks"],
            "pass"
        );
    }

    #[cfg(unix)]
    fn write_executable(path: &Path, contents: &str) {
        crate::test_support::write_executable_script(path, contents);
    }

    #[cfg(unix)]
    fn fake_gh(root: &Path) -> PathBuf {
        crate::test_support::compile_native_test_program(
            root,
            "gh",
            r#"
fn main() {
    let args = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    let output = if args.starts_with("api repos/owner/repo/actions/runners") {
        "self-hosted\nmacos\narm64\nrepo-queue-authority-studio\n"
    } else if args.starts_with("api repos/owner/repo/actions/secrets") {
        "{\"secrets\":[{\"name\":\"RELEASE_BOT_TOKEN\",\"updated_at\":\"2026-04-25T09:30:00Z\"}]}\n"
    } else if args.starts_with("api repos/owner/other/actions/secrets") {
        "{\"secrets\":[{\"name\":\"RELEASE_BOT_TOKEN\",\"updated_at\":\"2026-04-25T08:00:00Z\"}]}\n"
    } else if args.starts_with("run list --workflow auto-release.yml --repo owner/repo") {
        "[{\"databaseId\":123,\"status\":\"completed\",\"conclusion\":\"failure\",\"createdAt\":\"2026-04-25T10:00:00Z\"}]\n"
    } else if args.starts_with("run view 123 --repo owner/repo --log-failed") {
        "fatal: Authentication failed\n"
    } else {
        eprintln!("unexpected gh args: {args}");
        std::process::exit(2);
    };
    print!("{output}");
}
"#,
        )
    }

    #[cfg(unix)]
    fn git(cwd: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git spawn");
        assert!(
            output.status.success(),
            "git {} failed\nstdout: {}\nstderr: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn status_json_matches_release_bot_contract() {
        let state = ReleaseBotState {
            repo_slug: String::from("owner/repo"),
            secret_present: true,
            secret_updated_at: Some(Utc.with_ymd_and_hms(2026, 4, 25, 9, 30, 0).unwrap()),
            last_auto_release_conclusion: Some(String::from("failure")),
            last_auto_release_error_signature: Some(String::from("auth")),
            other_repos_with_secret: vec![String::from("owner/other")],
        };
        let mut output = Vec::new();

        render_status(&mut output, &state, true).expect("status");

        let envelope = decode_envelope(&output);
        assert_eq!(envelope["command"], "release-bot:status");
        assert_eq!(envelope["repo"], "owner/repo");
        assert_eq!(envelope["secret_present"], true);
        assert_eq!(envelope["secret_updated_at"], "2026-04-25T09:30:00+00:00");
        assert_eq!(envelope["last_auto_release_conclusion"], "failure");
        assert_eq!(envelope["last_auto_release_error_signature"], "auth");
        assert_eq!(envelope["other_repos_with_secret"][0], "owner/other");
    }

    #[test]
    fn human_status_adds_auth_failure_diagnosis() {
        let state = ReleaseBotState {
            repo_slug: String::from("owner/repo"),
            secret_present: true,
            secret_updated_at: None,
            last_auto_release_conclusion: Some(String::from("failure")),
            last_auto_release_error_signature: Some(String::from("auth")),
            other_repos_with_secret: Vec::new(),
        };
        let mut output = Vec::new();

        render_status(&mut output, &state, false).expect("status");

        let text = String::from_utf8(output).expect("utf8");
        assert!(text.contains("RELEASE_BOT_TOKEN: configured"));
        assert!(text.contains("stored token is being rejected by actions/checkout"));
        assert!(text.contains("shipyard release-bot setup --reconfigure"));
    }

    #[test]
    fn hook_install_writes_workflow_and_json_envelope() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut output = Vec::new();

        let exit = hook_install(
            &mut output,
            &empty_config(),
            temp.path(),
            "shipyard-v*",
            Some("v0.50.0"),
            true,
            &ReleaseBotGh::fake_none(),
        )
        .expect("hook install");

        assert_eq!(exit, ExitCode::SUCCESS);
        let workflow = temp
            .path()
            .join(".github")
            .join("workflows")
            .join(POST_TAG_WORKFLOW);
        let contents = fs::read_to_string(&workflow).expect("workflow");
        assert!(contents.contains(r#"tags: ["shipyard-v*"]"#));
        assert!(contents.contains(r#"SHIPYARD_VERSION: "v0.50.0""#));
        assert!(contents.contains("shipyard release-bot hook run --tag"));
        let envelope = decode_envelope(&output);
        assert_eq!(envelope["command"], "release-bot:hook:install");
        assert_eq!(envelope["overwrote"], false);
        assert_eq!(envelope["shipyard_version"], "v0.50.0");
        assert_eq!(envelope["tag_pattern"], "shipyard-v*");
    }

    #[test]
    fn hook_install_version_precedence_preserves_the_consumer_default() {
        let temp = tempfile::tempdir().expect("tempdir");
        let workflow = temp
            .path()
            .join(".github")
            .join("workflows")
            .join(POST_TAG_WORKFLOW);
        let configured = config_from_toml(
            r#"
[release.post_tag_hook]
workflow_shipyard_version = "latest"
"#,
        );

        hook_install(
            &mut Vec::new(),
            &empty_config(),
            temp.path(),
            "v*",
            None,
            false,
            &ReleaseBotGh::fake_none(),
        )
        .expect("default install");
        assert!(
            fs::read_to_string(&workflow)
                .expect("default workflow")
                .contains(&format!(
                    r#"SHIPYARD_VERSION: "{}""#,
                    env!("CARGO_PKG_VERSION")
                ))
        );

        hook_install(
            &mut Vec::new(),
            &configured,
            temp.path(),
            "v*",
            None,
            false,
            &ReleaseBotGh::fake_none(),
        )
        .expect("configured install");
        assert!(
            fs::read_to_string(&workflow)
                .expect("configured workflow")
                .contains(r#"SHIPYARD_VERSION: "latest""#)
        );

        hook_install(
            &mut Vec::new(),
            &configured,
            temp.path(),
            "v*",
            Some("v1.2.3"),
            false,
            &ReleaseBotGh::fake_none(),
        )
        .expect("explicit install");
        assert!(
            fs::read_to_string(&workflow)
                .expect("explicit workflow")
                .contains(r#"SHIPYARD_VERSION: "v1.2.3""#)
        );

        let invalid_lower_precedence =
            config_from_toml("[release.post_tag_hook]\nworkflow_shipyard_version = 'invalid'\n");
        hook_install(
            &mut Vec::new(),
            &invalid_lower_precedence,
            temp.path(),
            "v*",
            Some("2.3.4"),
            false,
            &ReleaseBotGh::fake_none(),
        )
        .expect("explicit version overrides invalid lower-precedence config");
        assert!(
            fs::read_to_string(&workflow)
                .expect("override workflow")
                .contains(r#"SHIPYARD_VERSION: "2.3.4""#)
        );
    }

    #[test]
    fn hook_install_refuses_invalid_versions_before_writing() {
        for invalid in [
            "",
            " latest",
            "v1.2",
            "v1.2.3-rc.1",
            "v01.2.3",
            "v1.2.3\nrun: arbitrary",
            r#"v1.2.3\""#,
        ] {
            let temp = tempfile::tempdir().expect("tempdir");
            let error = hook_install(
                &mut Vec::new(),
                &empty_config(),
                temp.path(),
                "v*",
                Some(invalid),
                false,
                &ReleaseBotGh::fake_none(),
            )
            .expect_err("invalid version");
            assert!(error.message().contains("exact stable semantic version"));
            assert!(!temp.path().join(".github").exists());
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let configured = config_from_toml(
            "[release.post_tag_hook]\nworkflow_shipyard_version = 'v1.2.3-rc.1'\n",
        );
        hook_install(
            &mut Vec::new(),
            &configured,
            temp.path(),
            "v*",
            None,
            false,
            &ReleaseBotGh::fake_none(),
        )
        .expect_err("invalid configured version");
        assert!(!temp.path().join(".github").exists());

        let temp = tempfile::tempdir().expect("tempdir");
        let wrong_type =
            config_from_toml("[release.post_tag_hook]\nworkflow_shipyard_version = 123\n");
        let error = hook_install(
            &mut Vec::new(),
            &wrong_type,
            temp.path(),
            "v*",
            None,
            false,
            &ReleaseBotGh::fake_none(),
        )
        .expect_err("non-string configured version");
        assert!(error.message().contains("must be a string"));
        assert!(!temp.path().join(".github").exists());
    }

    #[test]
    fn dogfood_workflow_is_the_exact_checkout_renderer() {
        let config = config_from_toml(include_str!("../../.shipyard/config.toml"));
        let hook = load_hook_config(&config);
        let configured = hook
            .workflow_shipyard_version
            .as_ref()
            .expect("valid dogfood workflow version")
            .as_deref()
            .expect("dogfood workflow version");
        assert_eq!(configured, CHECKOUT_SHIPYARD_VERSION);
        assert_eq!(
            include_str!("../../.github/workflows/post-tag-sync.yml").replace("\r\n", "\n"),
            render_workflow(
                &hook.only_for_tag_pattern,
                configured,
                "ubuntu-latest",
                hook.ssh_signing_setup_script.as_deref(),
                hook.app_client_id
                    .as_deref()
                    .filter(|_| hook.push_mode == "handoff")
                    .map(|client_id| ReleaseApp {
                        client_id,
                        tag_workflow: hook.tag_workflow.as_deref().expect("dogfood tag_workflow"),
                        branch: &hook.branch,
                    }),
            )
        );
    }

    // The dogfood workflow starts when the tagging workflow finishes; a renamed
    // auto-release.yml would otherwise stop every docs sync without an error.
    #[test]
    fn dogfood_tag_workflow_names_auto_release() {
        let config = config_from_toml(include_str!("../../.shipyard/config.toml"));
        let hook = load_hook_config(&config);
        let auto_release = include_str!("../../.github/workflows/auto-release.yml");
        let name = auto_release
            .lines()
            .find_map(|line| line.strip_prefix("name: "))
            .expect("auto-release.yml name");
        assert_eq!(hook.tag_workflow.as_deref(), Some(name));
        assert!(
            include_str!("../../.github/workflows/auto-release.yml")
                .contains("    environment: app-key\n")
        );
    }

    #[test]
    fn render_workflow_uses_release_bot_token_fallback() {
        let workflow = render_workflow("v*", "v0.51.0", "ubuntu-latest", None, None);

        assert!(workflow.contains("secrets.RELEASE_BOT_TOKEN || secrets.GITHUB_TOKEN"));
        assert!(workflow.contains(r#"SHIPYARD_VERSION: "v0.51.0""#));
        assert!(workflow.contains(r#"tags: ["v*"]"#));
        assert!(workflow.contains(
            "curl -fsSL \"https://raw.githubusercontent.com/danielraffel/Shipyard/v0.51.0/install.sh\""
        ));
        assert!(workflow.contains(r#"tag="${GITHUB_REF#refs/tags/}""#));
        assert!(!workflow.contains(r#"tag="${{GITHUB_REF#refs/tags/}}""#));
        assert!(workflow.contains("pull-requests: write"));
    }

    // Every rendered variant: no other installer origin, no persisted push
    // credentials, and the token reaches exactly one step, the push.
    #[test]
    fn render_workflow_scopes_the_push_token_to_the_sync_step() {
        for version in ["v0.51.0", "0.51.0", "latest", CHECKOUT_SHIPYARD_VERSION] {
            let workflow = render_workflow("v*", version, "ubuntu-latest", None, None);
            assert!(!workflow.contains("generouscorp.com"), "{version}");
            assert!(!workflow.contains("persist-credentials: true"), "{version}");
            assert!(workflow.contains("persist-credentials: false"), "{version}");
            assert!(
                workflow.contains(
                    "uses: actions/checkout@fbc6f3992d24b796d5a048ff273f7fcc4a7b6c09 # v5.1.0"
                ),
                "{version}"
            );
            assert_eq!(
                workflow.matches("secrets.RELEASE_BOT_TOKEN").count(),
                1,
                "{version}"
            );
            let steps: Vec<&str> = workflow.split("\n      - name: ").skip(1).collect();
            let with_token: Vec<&str> = steps
                .iter()
                .filter(|step| step.contains("secrets.RELEASE_BOT_TOKEN"))
                .map(|step| step.lines().next().unwrap_or_default())
                .collect();
            assert_eq!(with_token, ["Run post-tag docs sync"], "{version}");
            let sync = steps.last().expect("sync step");
            assert!(
                sync.contains("export GIT_CONFIG_KEY_0=\"http.https://github.com/.extraheader\"")
            );
            assert!(sync.contains("echo \"::add-mask::$auth\""));
            assert!(!workflow.contains("git config"), "{version}");
        }
    }

    #[test]
    fn render_workflow_fetches_the_installer_for_the_pinned_tag() {
        for (version, installer) in [
            ("v0.51.0", "Shipyard/v0.51.0/install.sh"),
            ("0.51.0", "Shipyard/v0.51.0/install.sh"),
            ("latest", "Shipyard/main/install.sh"),
        ] {
            let workflow = render_workflow("v*", version, "ubuntu-latest", None, None);
            assert!(
                workflow.contains(&format!(
                    "curl -fsSL \"https://raw.githubusercontent.com/danielraffel/{installer}\""
                )),
                "{version}"
            );
            assert!(workflow.contains(&format!(r#"SHIPYARD_VERSION: "{version}""#)));
            assert!(!workflow.contains("cargo build"), "{version}");
        }
    }

    #[test]
    fn render_workflow_checkout_builds_the_release_tag_itself() {
        let workflow =
            render_workflow("v*", CHECKOUT_SHIPYARD_VERSION, "ubuntu-latest", None, None);
        assert!(workflow.contains(r#"SHIPYARD_VERSION: "${{ github.ref_name }}""#));
        assert!(workflow.contains("cargo build --release --locked --bin shipyard"));
        assert!(workflow.contains("ref: ${{ github.ref }}"));
        assert!(!workflow.contains("curl"));
        assert!(!workflow.contains("install.sh"));
        assert!(!workflow.contains("latest\""));
    }

    #[test]
    fn hook_install_refuses_checkout_outside_the_shipyard_repository() {
        let temp = tempfile::tempdir().expect("tempdir");
        let error = hook_install(
            &mut Vec::new(),
            &empty_config(),
            temp.path(),
            "v*",
            Some(CHECKOUT_SHIPYARD_VERSION),
            false,
            &ReleaseBotGh::fake_none(),
        )
        .expect_err("no Cargo.toml");
        assert!(
            error
                .message()
                .contains("only valid in the Shipyard repository")
        );
        assert!(!temp.path().join(".github").exists());

        fs::write(
            temp.path().join("Cargo.toml"),
            "[package]\nname = \"not-shipyard\"\nversion = \"0.1.0\"\n",
        )
        .expect("manifest");
        hook_install(
            &mut Vec::new(),
            &empty_config(),
            temp.path(),
            "v*",
            Some(CHECKOUT_SHIPYARD_VERSION),
            false,
            &ReleaseBotGh::fake_none(),
        )
        .expect_err("another package");
        assert!(!temp.path().join(".github").exists());

        fs::write(
            temp.path().join("Cargo.toml"),
            "[package]\nname = \"shipyard\"\nversion = \"0.1.0\"\n",
        )
        .expect("manifest");
        hook_install(
            &mut Vec::new(),
            &empty_config(),
            temp.path(),
            "v*",
            Some(CHECKOUT_SHIPYARD_VERSION),
            false,
            &ReleaseBotGh::fake_none(),
        )
        .expect("shipyard checkout");
        let workflow = fs::read_to_string(
            temp.path()
                .join(".github")
                .join("workflows")
                .join(POST_TAG_WORKFLOW),
        )
        .expect("workflow");
        assert!(workflow.contains("cargo build --release --locked --bin shipyard"));
    }

    #[test]
    fn render_workflow_configures_repository_ssh_signing() {
        let script =
            validate_workflow_script_path("tools/scripts/configure_release_bot_ssh_signing.sh")
                .expect("safe script path");
        let workflow = render_workflow("v*", "v0.52.0", "ubuntu-latest", Some(script), None);

        assert!(workflow.contains("name: Configure release bot SSH signing"));
        assert!(
            workflow.contains(
                "RELEASE_BOT_SSH_SIGNING_KEY: ${{ secrets.RELEASE_BOT_SSH_SIGNING_KEY }}"
            )
        );
        assert!(
            workflow.contains("run: bash -- tools/scripts/configure_release_bot_ssh_signing.sh")
        );
        for unsafe_path in [
            "../sign.sh",
            "/tmp/sign.sh",
            "-x",
            "sign script.sh",
            "sign.sh\nrun: bad",
        ] {
            assert!(validate_workflow_script_path(unsafe_path).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn hook_install_routes_queue_authority_to_its_host_runner() {
        let temp = tempfile::tempdir().expect("tempdir");
        git(temp.path(), &["init"]);
        git(
            temp.path(),
            &["remote", "add", "origin", "git@github.com:owner/repo.git"],
        );
        let global_dir = temp.path().join("global");
        fs::create_dir_all(&global_dir).expect("global config dir");
        fs::create_dir_all(temp.path().join(".shipyard")).expect("project config dir");
        fs::write(
            temp.path().join(".shipyard/config.toml"),
            "[merge_queue]\nmutation_machine = \"m1\"\n",
        )
        .expect("untrusted project config");
        fs::write(
            global_dir.join("config.toml"),
            "[merge_queue]\nmutation_machine = \"studio\"\n",
        )
        .expect("global config");
        let config = LoadedConfig::load(
            Some(global_dir),
            Some(temp.path().join(".shipyard")),
            None,
            LocalOverlaySource::None,
        )
        .expect("config");
        let mut output = Vec::new();

        let gh = fake_gh(temp.path());
        hook_install(
            &mut output,
            &config,
            temp.path(),
            "v*",
            Some("v0.79.0"),
            true,
            &ReleaseBotGh::fake(&gh),
        )
        .expect("install");
        let workflow = fs::read_to_string(
            temp.path()
                .join(".github/workflows")
                .join(POST_TAG_WORKFLOW),
        )
        .expect("workflow");
        assert!(workflow.contains("runs-on: [self-hosted, repo-queue-authority-studio]"));
    }

    #[test]
    fn hook_config_parses_release_post_tag_hook_section() {
        let config = config_from_toml(
            r#"
[release.post_tag_hook]
enabled = true
command = "make docs"
watch = ["CHANGELOG.md", "docs/release.md"]
trailers = ["Release: skip reason=\"bot\""]
only_for_tag_pattern = "shipyard-v*"
max_push_attempts = 2
remote = "upstream"
branch = "stable"
ssh_signing_setup_script = "tools/configure-signing.sh"
workflow_shipyard_version = "latest"

[release.post_tag_hook.bot_identity]
name = "release bot"
email = "bot@example.com"
"#,
        );

        let parsed = load_hook_config(&config);

        assert!(parsed.enabled);
        assert_eq!(parsed.command, "make docs");
        assert_eq!(
            parsed.watch,
            vec![
                String::from("CHANGELOG.md"),
                String::from("docs/release.md")
            ]
        );
        assert_eq!(
            parsed.trailers,
            vec![String::from("Release: skip reason=\"bot\"")]
        );
        assert_eq!(parsed.only_for_tag_pattern, "shipyard-v*");
        assert_eq!(parsed.max_push_attempts, 2);
        assert_eq!(parsed.remote, "upstream");
        assert_eq!(parsed.branch, "stable");
        assert_eq!(
            parsed.ssh_signing_setup_script.as_deref(),
            Some("tools/configure-signing.sh")
        );
        assert_eq!(
            parsed
                .workflow_shipyard_version
                .as_ref()
                .expect("valid configured workflow version")
                .as_deref(),
            Some("latest")
        );
        assert_eq!(parsed.bot_name, "release bot");
        assert_eq!(parsed.bot_email, "bot@example.com");
        // push_mode is unset in this section → defaults to the direct push.
        assert_eq!(parsed.push_mode, "direct");
        assert_eq!(parsed.pr_branch_prefix, "release/post-tag-sync");
    }

    #[test]
    fn hook_config_parses_pr_push_mode() {
        let config = config_from_toml(
            r#"
[release.post_tag_hook]
enabled = true
push_mode = "pr"
pr_branch_prefix = "bot/changelog"
"#,
        );

        let parsed = load_hook_config(&config);

        assert!(parsed.enabled);
        assert_eq!(parsed.push_mode, "pr");
        assert_eq!(parsed.pr_branch_prefix, "bot/changelog");
    }

    #[test]
    fn hook_push_mode_rejects_typos_instead_of_falling_back_to_direct() {
        assert!(validate_hook_push_mode("direct").is_ok());
        assert!(validate_hook_push_mode("pr").is_ok());
        let error = validate_hook_push_mode("pull-request").expect_err("typo rejected");
        assert!(error.contains("expected `direct`, `pr` or `handoff`"));
    }

    #[test]
    fn pr_push_records_one_attempt() {
        let mut result = HookResult::default();
        record_pr_push_attempt(&mut result);
        assert_eq!(result.attempts, 1);
    }

    #[test]
    fn release_bot_pr_must_still_target_configured_base() {
        validate_release_bot_base("main", "main").expect("matching base");
        let error =
            validate_release_bot_base("release", "main").expect_err("retargeted PR rejected");
        assert!(error.contains("targets `release`"));
        assert!(error.contains("expected configured base `main`"));
    }

    #[test]
    fn release_bot_pr_must_keep_immutable_head() {
        let head = "a".repeat(40);
        validate_release_bot_head(&head, &head).expect("matching head");
        let error =
            validate_release_bot_head(&"b".repeat(40), &head).expect_err("changed head rejected");
        assert!(error.contains("expected immutable head"));
    }

    #[test]
    fn release_bot_pr_must_use_same_repository_head() {
        let same_repo = serde_json::json!({
            "headRepositoryOwner": {"login": "owner"},
            "headRepository": {"name": "repo"},
            "isCrossRepository": false,
        });
        validate_release_bot_repository(&same_repo, "owner/repo").expect("same repo");
        let fork = serde_json::json!({
            "headRepositoryOwner": {"login": "attacker"},
            "headRepository": {"name": "repo"},
            "isCrossRepository": true,
        });
        let error =
            validate_release_bot_repository(&fork, "owner/repo").expect_err("fork rejected");
        assert!(error.contains("expected same-repository head"));
    }

    #[test]
    fn release_bot_branch_is_stable_for_workflow_retries() {
        let first = release_bot_branch("release/post-tag-sync", "v0.79.0");
        assert_eq!(
            first,
            release_bot_branch("release/post-tag-sync", "v0.79.0")
        );
        assert!(first.starts_with("release/post-tag-sync-v0.79.0-"));
        assert_ne!(
            release_bot_branch("release/post-tag-sync", "v1/foo"),
            release_bot_branch("release/post-tag-sync", "v1-foo")
        );
    }

    #[cfg(unix)]
    #[test]
    fn release_bot_pr_push_attaches_detached_head_and_marks_push_supervised() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        let remote = temp.path().join("remote.git");
        fs::create_dir(&repo).expect("repo");
        git(
            temp.path(),
            &["init", "--bare", remote.to_str().expect("remote")],
        );
        git(&repo, &["init"]);
        git(&repo, &["config", "user.name", "release bot"]);
        git(&repo, &["config", "user.email", "release@example.com"]);
        fs::write(repo.join("CHANGELOG.md"), "release\n").expect("changelog");
        git(&repo, &["add", "CHANGELOG.md"]);
        git(&repo, &["commit", "-m", "release docs"]);
        git(
            &repo,
            &["remote", "add", "origin", remote.to_str().expect("remote")],
        );
        git(&repo, &["checkout", "--detach"]);

        let hook = repo.join(".git/hooks/pre-push");
        write_executable(
            &hook,
            r#"#!/bin/sh
test "$SHIPYARD_PR_RUNNING" = 1 || exit 41
test "$(git symbolic-ref --short HEAD)" = "release/post-tag-sync-v1.2.3-test" || exit 42
"#,
        );

        let branch = "release/post-tag-sync-v1.2.3-test";
        attach_and_push_release_bot_branch(&repo, "origin", branch).expect("push");
        let attached =
            run_git_capture(&repo, &["symbolic-ref", "--short", "HEAD"]).expect("attached branch");
        assert_eq!(attached, branch);
        let remote_head = run_git_capture(&remote, &["rev-parse", &format!("refs/heads/{branch}")])
            .expect("remote branch");
        let local_head = run_git_capture(&repo, &["rev-parse", "HEAD"]).expect("local head");
        assert_eq!(remote_head, local_head);
    }

    #[test]
    fn pr_mode_does_not_suppress_required_ci() {
        assert_eq!(
            release_bot_commit_subject("pr", "v0.79.0"),
            "docs: regenerate changelog for v0.79.0"
        );
        assert!(release_bot_commit_subject("direct", "v0.79.0").contains("[skip ci]"));
    }

    #[test]
    fn required_check_rows_use_structured_buckets() {
        assert_eq!(
            classify_required_check_rows(&[]).expect("empty"),
            RequiredCheckState::NoChecks
        );
        assert_eq!(
            classify_required_check_rows(&[serde_json::json!({
                "name": "macos",
                "bucket": "pending"
            })])
            .expect("pending"),
            RequiredCheckState::Pending
        );
        assert_eq!(
            classify_required_check_rows(&[serde_json::json!({
                "name": "windows",
                "bucket": "fail"
            })])
            .expect("failed"),
            RequiredCheckState::Failed(vec!["windows".to_owned()])
        );
        assert!(
            classify_required_check_rows(&[serde_json::json!({
                "name": "mystery",
                "bucket": "unknown"
            })])
            .expect_err("unknown rejected")
            .contains("unknown bucket")
        );
    }

    #[test]
    fn failed_required_check_query_cannot_turn_empty_json_into_no_checks() {
        let error = interpret_required_check_output(false, b"[]", "authentication failed")
            .expect_err("failed gh command must fail closed");
        assert_eq!(error, "authentication failed");
        assert_eq!(
            interpret_required_check_output(
                false,
                b"[]",
                "no required checks reported on the main branch"
            )
            .expect("known zero-check response"),
            RequiredCheckState::NoChecks
        );
    }

    #[test]
    fn no_required_checks_wording_is_recognized_without_text_status_parsing() {
        assert!(no_required_checks_reported(
            "no required checks reported on the main branch"
        ));
        assert!(!no_required_checks_reported(
            "required check macos is pending"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn annotated_tag_commit_date_resolves_to_one_rfc3339_line() {
        let temp = tempfile::tempdir().expect("temp");
        git(temp.path(), &["init"]);
        git(temp.path(), &["config", "user.name", "test user"]);
        git(temp.path(), &["config", "user.email", "test@example.com"]);
        fs::write(temp.path().join("README.md"), "seed\n").expect("readme");
        git(temp.path(), &["add", "README.md"]);
        git(temp.path(), &["commit", "-m", "seed"]);
        git(temp.path(), &["tag", "-a", "v0.79.0", "-m", "release"]);

        let commit_date =
            run_git_capture(temp.path(), &["log", "-1", "--format=%cI", "v0.79.0"]).expect("date");
        assert!(!commit_date.contains('\n'));
        assert!(chrono::DateTime::parse_from_rfc3339(&commit_date).is_ok());
    }

    #[test]
    fn release_bot_retries_only_merge_queue_lock_contention() {
        assert!(merge_queue_lock_contended(
            "another Shipyard process is performing a merge-queue mutation"
        ));
        assert!(merge_queue_lock_contended(
            "another Shipyard process owns merge-queue mutation authority for owner/repo"
        ));
        assert!(!merge_queue_lock_contended(
            "merge-queue mutation authority is studio; this machine is m1"
        ));
    }

    #[test]
    fn handoff_push_mode_is_accepted_and_needs_no_checks_wait() {
        assert!(validate_hook_push_mode("handoff").is_ok());
        let error = validate_hook_push_mode("queue").expect_err("typo rejected");
        assert!(error.contains("`handoff`"));
        assert_eq!(
            release_bot_commit_subject("handoff", "v1.2.3"),
            "docs: regenerate changelog for v1.2.3"
        );
    }

    #[test]
    fn handoff_config_reads_branch_and_app_client_id() {
        let parsed = load_hook_config(&config_from_toml(
            r#"
[release.post_tag_hook]
enabled = true
push_mode = "handoff"
app_client_id = "Iv1.abc"
"#,
        ));
        assert_eq!(parsed.push_mode, "handoff");
        assert_eq!(parsed.handoff_branch, "release/changelog-sync");
        assert_eq!(parsed.app_client_id.as_deref(), Some("Iv1.abc"));
    }

    const TEST_APP: ReleaseApp<'static> = ReleaseApp {
        client_id: "Iv1.abc",
        tag_workflow: "Auto-Release on CLI Version Bump",
        branch: "main",
    };

    // The App key is an `app-key` environment secret, admitted only on
    // `refs/heads/main`. A tag-triggered run would be refused, so the App
    // workflow starts from the tagging workflow's run on main, resolves the
    // tag in a job with no secret, and only the sync job names the
    // environment.
    #[test]
    fn handoff_workflow_runs_from_main_and_only_sync_names_app_key() {
        for version in ["v0.51.0", CHECKOUT_SHIPYARD_VERSION] {
            let workflow = render_workflow("v*", version, "ubuntu-latest", None, Some(TEST_APP));
            assert!(workflow.contains(
                "on:\n  workflow_run:\n    workflows: [\"Auto-Release on CLI Version Bump\"]\n    types: [completed]\n    branches: [main]\n\n"
            ));
            assert!(!workflow.contains("push:"), "{version}");
            assert!(!workflow.contains("tags: ["), "{version}");
            let (head, sync) = workflow.split_once("\n  sync:\n").expect("sync job");
            let resolve = head.split_once("\n  resolve:\n").expect("resolve job").1;
            assert!(!resolve.contains("environment:"), "{version}");
            assert!(!resolve.contains("secrets."), "{version}");
            assert!(!head.contains("secrets."), "{version}");
            assert_eq!(workflow.matches("environment:").count(), 1, "{version}");
            assert!(sync.contains("\n    environment: app-key\n"), "{version}");
            assert!(
                sync.contains("secrets.SHIPYARD_APP_PRIVATE_KEY"),
                "{version}"
            );
            assert!(resolve.contains(r#"git merge-base --is-ancestor "$HEAD_SHA" HEAD"#));
            assert!(sync.contains("ref: ${{ needs.resolve.outputs.sha }}"));
            assert!(sync.contains(r#"hook run --tag "$RELEASE_TAG""#));
            assert!(!workflow.contains("github.ref"), "{version}");
            assert!(!workflow.contains("GITHUB_REF"), "{version}");
            // The workflow_run payload reaches the shell only through env.
            for line in workflow
                .lines()
                .filter(|line| line.contains("github.event.workflow_run.head_sha"))
            {
                assert!(line.trim_start().starts_with("HEAD_SHA: "), "{line}");
            }
        }
        let checkout = render_workflow(
            "v*",
            CHECKOUT_SHIPYARD_VERSION,
            "ubuntu-latest",
            None,
            Some(TEST_APP),
        );
        assert!(checkout.contains(r#"SHIPYARD_VERSION: "${{ needs.resolve.outputs.tag }}""#));
    }

    #[test]
    fn handoff_tag_resolution_finds_exactly_one_tag_on_main() {
        // Run the rendered resolve script against a real repository.
        let workflow = render_workflow("v*", "v0.51.0", "ubuntu-latest", None, Some(TEST_APP));
        let script = workflow
            .split_once("        run: |\n")
            .and_then(|(_, rest)| rest.split_once("\n\n  sync:\n"))
            .expect("resolve script")
            .0
            .lines()
            .map(|line| line.strip_prefix("          ").unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "tag.gpgSign=false",
                    "-c",
                    "commit.gpgSign=false",
                ])
                .args(args)
                .current_dir(repo)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        let tagged = git(&["rev-parse", "HEAD"]);
        git(&["tag", "-a", "v1.2.3", "-m", "Release v1.2.3"]);
        git(&["commit", "-q", "--allow-empty", "-m", "two"]);
        let untagged = git(&["rev-parse", "HEAD"]);
        git(&["checkout", "-q", "-b", "side", &tagged]);
        git(&["commit", "-q", "--allow-empty", "-m", "side"]);
        let side = git(&["rev-parse", "HEAD"]);
        git(&["tag", "v9.9.9"]);
        git(&["checkout", "-q", "main"]);
        let run = |sha: &str| {
            let output = temp.path().join(format!("out-{sha}"));
            fs::write(&output, "").expect("output");
            let status = std::process::Command::new("bash")
                .args(["-c", &script])
                .current_dir(repo)
                .env("HEAD_SHA", sha)
                .env("TAG_PATTERN", "v*")
                .env("GITHUB_OUTPUT", &output)
                .output()
                .expect("bash");
            (
                status.status.success(),
                fs::read_to_string(&output).expect("read"),
            )
        };
        assert_eq!(run(&tagged), (true, format!("tag=v1.2.3\nsha={tagged}\n")));
        assert_eq!(run(&untagged), (true, String::new()));
        // A tag on a commit that is not on main is refused.
        assert!(!run(&side).0);
        assert!(!run("not-a-sha").0);
        git(&["tag", "v1.2.4", &tagged]);
        assert!(!run(&tagged).0, "two tags on one commit");
    }

    #[test]
    fn handoff_install_requires_a_safe_tag_workflow() {
        for bad in ["", " x", "a\"b", "x${{ y }}", "a\nb", "it's"] {
            assert!(validate_tag_workflow_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_tag_workflow_name("Auto-Release on CLI Version Bump").is_ok());
        for bad in ["", "-x", "a..b", "a b", "a/", "x]"] {
            assert!(validate_base_branch_name(bad).is_err(), "{bad:?}");
        }
        assert!(validate_base_branch_name("main").is_ok());
    }

    #[test]
    fn handoff_workflow_mints_an_app_token_and_never_uses_the_default_token() {
        let workflow = render_workflow("v*", "v0.51.0", "ubuntu-latest", None, Some(TEST_APP));
        assert!(workflow.contains("actions/create-github-app-token@"));
        assert!(workflow.contains("client-id: Iv1.abc"));
        assert!(workflow.contains("secrets.SHIPYARD_APP_PRIVATE_KEY"));
        assert!(workflow.contains("GITHUB_TOKEN: ${{ steps.app-token.outputs.token }}"));
        assert!(workflow.contains("GH_TOKEN: ${{ steps.app-token.outputs.token }}"));
        assert!(!workflow.contains("secrets.GITHUB_TOKEN"));
        assert!(!workflow.contains("RELEASE_BOT_TOKEN"));
        assert!(workflow.contains("permissions:\n  contents: read\n"));
        let legacy = render_workflow("v*", "v0.51.0", "ubuntu-latest", None, None);
        assert!(legacy.contains("permissions:\n  contents: write\n"));
        assert!(!legacy.contains("create-github-app-token"));
    }

    #[cfg(unix)]
    fn handoff_fixture(temp: &Path) -> (PathBuf, PathBuf) {
        let remote = temp.join("origin.git");
        let repo = temp.join("repo");
        std::process::Command::new("git")
            .args(["init", "--bare", remote.to_str().expect("remote path")])
            .output()
            .expect("git init bare");
        fs::create_dir(&repo).expect("repo");
        git(&repo, &["init"]);
        git(&repo, &["config", "user.name", "test user"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        fs::write(repo.join("CHANGELOG.md"), "# Changelog\n").expect("changelog");
        git(&repo, &["add", "CHANGELOG.md"]);
        git(&repo, &["commit", "-m", "initial"]);
        git(&repo, &["branch", "-M", "main"]);
        git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                remote.to_str().expect("remote path"),
            ],
        );
        git(&repo, &["push", "origin", "main"]);
        git(&repo, &["checkout", "--detach"]);
        (repo, remote)
    }

    #[cfg(unix)]
    fn remote_ref(remote: &Path, name: &str) -> Option<String> {
        let out = std::process::Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", name])
            .current_dir(remote)
            .output()
            .expect("rev-parse");
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    #[cfg(unix)]
    #[test]
    fn handoff_pushes_the_coalesced_branch_opens_one_pr_and_never_touches_main() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (repo, remote) = handoff_fixture(temp.path());
        let main_before = remote_ref(&remote, "refs/heads/main").expect("main");
        let calls = std::cell::RefCell::new(Vec::<String>::new());
        let api = |_: &Path, args: &[&str]| -> Result<Value, String> {
            calls.borrow_mut().push(args.join(" "));
            if args[0].contains("/pulls?state=open") {
                return Ok(serde_json::json!([]));
            }
            Ok(serde_json::json!({ "number": 77 }))
        };
        let config = HookConfig {
            push_mode: String::from("handoff"),
            ..HookConfig::default()
        };
        let mut result = HookResult::default();
        fs::write(repo.join("CHANGELOG.md"), "# Changelog\n\nentry\n").expect("write");
        git(&repo, &["add", "CHANGELOG.md"]);
        git(
            &repo,
            &["commit", "-m", "docs: regenerate changelog for v1.0.0"],
        );
        let outcome = push_via_handoff(&repo, &config, "v1.0.0", &mut result, &api, "owner/repo");
        assert_eq!(outcome, Ok(()));
        assert!(result.pushed);
        assert_eq!(
            remote_ref(&remote, "refs/heads/main").expect("main"),
            main_before,
            "the handoff must never move the protected branch"
        );
        let head = run_git_capture(&repo, &["rev-parse", "HEAD"]).expect("head");
        assert_eq!(
            remote_ref(&remote, "refs/heads/release/changelog-sync").as_deref(),
            Some(head.as_str())
        );
        let calls = calls.borrow();
        assert!(
            calls
                .iter()
                .any(|c| c.contains("-X POST repos/owner/repo/pulls "))
        );
        assert!(
            calls
                .iter()
                .any(|c| c.contains("labels[]=shipyard:managed"))
        );
        assert!(calls.iter().any(|c| {
            c.contains(&format!("repos/owner/repo/statuses/{head}"))
                && c.contains("context=shipyard/steward-handoff")
        }));
        assert!(
            !calls
                .iter()
                .any(|c| c.contains("merge") && c.contains("PUT"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn handoff_second_tag_replaces_the_branch_and_updates_the_same_pr() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (repo, remote) = handoff_fixture(temp.path());
        let config = HookConfig {
            push_mode: String::from("handoff"),
            ..HookConfig::default()
        };
        let open_pr = std::cell::Cell::new(false);
        let calls = std::cell::RefCell::new(Vec::<String>::new());
        let api = |_: &Path, args: &[&str]| -> Result<Value, String> {
            calls.borrow_mut().push(args.join(" "));
            if args[0].contains("/pulls?state=open") {
                return Ok(if open_pr.get() {
                    serde_json::json!([{
                        "number": 77,
                        "user": { "type": "Bot" },
                        "labels": [{ "name": "shipyard:managed" }],
                        "base": { "ref": "main" },
                        "head": { "ref": "release/changelog-sync",
                                  "repo": { "full_name": "owner/repo" } }
                    }])
                } else {
                    serde_json::json!([])
                });
            }
            open_pr.set(true);
            Ok(serde_json::json!({ "number": 77 }))
        };
        for (tag, body) in [("v1.0.0", "one"), ("v1.0.1", "two")] {
            fs::write(repo.join("CHANGELOG.md"), format!("# Changelog\n{body}\n")).expect("write");
            git(&repo, &["add", "CHANGELOG.md"]);
            git(&repo, &["commit", "-m", &format!("docs: {tag}")]);
            let mut result = HookResult::default();
            push_via_handoff(&repo, &config, tag, &mut result, &api, "owner/repo")
                .expect("handoff");
            git(&repo, &["checkout", "--detach", "origin/main"]);
        }
        let calls = calls.borrow();
        assert_eq!(
            calls
                .iter()
                .filter(|c| c.contains("-X POST repos/owner/repo/pulls "))
                .count(),
            1,
            "one pull request is opened"
        );
        assert!(
            calls
                .iter()
                .any(|c| c.contains("-X PATCH repos/owner/repo/pulls/77"))
        );
        let on_branch = std::process::Command::new("git")
            .args(["show", "refs/heads/release/changelog-sync:CHANGELOG.md"])
            .current_dir(&remote)
            .output()
            .expect("show");
        assert!(String::from_utf8_lossy(&on_branch.stdout).contains("two"));
    }

    #[test]
    fn handoff_branch_is_validated_before_any_force_push() {
        assert!(validate_handoff_branch("release/changelog-sync", "main").is_ok());
        for bad in [
            "main",
            "master",
            "feature/x",
            "release/",
            "release/a..b",
            "release/x.lock",
            "release/a b",
            "release//x",
        ] {
            assert!(validate_handoff_branch(bad, "main").is_err(), "{bad}");
        }
        let error = validate_handoff_branch("release/base", "release/base").expect_err("base");
        assert!(error.contains("base branch"));
    }

    #[cfg(unix)]
    #[test]
    fn handoff_with_main_as_branch_refuses_without_pushing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (repo, remote) = handoff_fixture(temp.path());
        let main_before = remote_ref(&remote, "refs/heads/main").expect("main");
        let config = HookConfig {
            push_mode: String::from("handoff"),
            handoff_branch: String::from("main"),
            ..HookConfig::default()
        };
        let api = |_: &Path, _: &[&str]| -> Result<Value, String> { panic!("no API call") };
        let error = push_via_handoff(
            &repo,
            &config,
            "v1",
            &mut HookResult::default(),
            &api,
            "o/r",
        )
        .expect_err("refused");
        assert!(error.contains("handoff_branch"));
        assert_eq!(
            remote_ref(&remote, "refs/heads/main").expect("main"),
            main_before
        );
    }

    #[test]
    fn handoff_reuses_only_the_bots_own_managed_pull_request() {
        let pull = |user: &str, label: Option<&str>| {
            serde_json::json!([{
                "number": 9,
                "user": { "type": user },
                "labels": label.map(|l| vec![serde_json::json!({ "name": l })]).unwrap_or_default(),
                "base": { "ref": "main" },
                "head": { "ref": "release/changelog-sync", "repo": { "full_name": "o/r" } }
            }])
        };
        let ours = bot_owned_handoff_pull(
            &pull("Bot", Some("shipyard:managed")),
            "release/changelog-sync",
            "o/r",
            "main",
        );
        assert_eq!(ours, Ok(Some(9)));
        for unrelated in [
            pull("User", Some("shipyard:managed")),
            pull("Bot", None),
            pull("User", None),
        ] {
            let error = bot_owned_handoff_pull(&unrelated, "release/changelog-sync", "o/r", "main")
                .expect_err("refused");
            assert!(error.contains("#9"));
        }
        assert_eq!(
            bot_owned_handoff_pull(
                &serde_json::json!([]),
                "release/changelog-sync",
                "o/r",
                "main"
            ),
            Ok(None)
        );
    }

    #[test]
    fn handoff_refuses_a_different_base_and_ambiguous_candidates() {
        let pull = |number: u64, base: &str| {
            serde_json::json!({
                "number": number,
                "user": { "type": "Bot" },
                "labels": [{ "name": "shipyard:managed" }],
                "base": { "ref": base },
                "head": { "ref": "release/changelog-sync", "repo": { "full_name": "o/r" } }
            })
        };
        let branch = "release/changelog-sync";
        let other_base = serde_json::json!([pull(4, "develop")]);
        let error = bot_owned_handoff_pull(&other_base, branch, "o/r", "main").expect_err("base");
        assert!(error.contains("#4") && error.contains("base"));
        let two = serde_json::json!([pull(8, "main"), pull(3, "main")]);
        let error = bot_owned_handoff_pull(&two, branch, "o/r", "main").expect_err("two");
        assert!(error.contains("#8") && error.contains("#3"));
        let one = serde_json::json!([pull(8, "main")]);
        assert_eq!(
            bot_owned_handoff_pull(&one, branch, "o/r", "main"),
            Ok(Some(8))
        );
    }

    #[cfg(unix)]
    #[test]
    fn handoff_never_overwrites_an_existing_branch_without_a_managed_pr() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (repo, remote) = handoff_fixture(temp.path());
        let config = HookConfig {
            push_mode: String::from("handoff"),
            ..HookConfig::default()
        };
        // Someone's branch with unmerged work.
        git(&repo, &["switch", "-c", "release/changelog-sync"]);
        fs::write(repo.join("mine.txt"), "work\n").expect("write");
        git(&repo, &["add", "mine.txt"]);
        git(&repo, &["commit", "-m", "user work"]);
        git(&repo, &["push", "origin", "release/changelog-sync"]);
        let theirs = remote_ref(&remote, "refs/heads/release/changelog-sync").expect("branch");
        git(&repo, &["checkout", "--detach", "origin/main"]);
        fs::write(repo.join("CHANGELOG.md"), "new\n").expect("write");
        git(&repo, &["add", "CHANGELOG.md"]);
        git(&repo, &["commit", "-m", "docs"]);
        let api = |_: &Path, args: &[&str]| -> Result<Value, String> {
            assert!(args[0].contains("/pulls?state=open"), "listing only");
            Ok(serde_json::json!([]))
        };
        let mut result = HookResult::default();
        let error =
            push_via_handoff(&repo, &config, "v1", &mut result, &api, "o/r").expect_err("refused");
        assert!(error.contains("release/changelog-sync"));
        assert!(!result.pushed);
        assert_eq!(
            remote_ref(&remote, "refs/heads/release/changelog-sync").as_deref(),
            Some(theirs.as_str())
        );
    }

    #[cfg(unix)]
    #[test]
    fn handoff_refuses_an_unmerged_branch_even_when_its_tip_is_the_generated_head() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (repo, remote) = handoff_fixture(temp.path());
        let config = HookConfig {
            push_mode: String::from("handoff"),
            ..HookConfig::default()
        };
        fs::write(repo.join("CHANGELOG.md"), "new\n").expect("write");
        git(&repo, &["add", "CHANGELOG.md"]);
        git(&repo, &["commit", "-m", "docs"]);
        git(
            &repo,
            &["push", "origin", "HEAD:refs/heads/release/changelog-sync"],
        );
        let tip = remote_ref(&remote, "refs/heads/release/changelog-sync").expect("branch");
        let api = |_: &Path, args: &[&str]| -> Result<Value, String> {
            assert!(args[0].contains("/pulls?state=open"), "listing only");
            Ok(serde_json::json!([]))
        };
        let mut result = HookResult::default();
        let error =
            push_via_handoff(&repo, &config, "v1", &mut result, &api, "o/r").expect_err("refused");
        assert!(error.contains("release/changelog-sync"));
        assert!(!result.pushed);
        assert_eq!(
            remote_ref(&remote, "refs/heads/release/changelog-sync").as_deref(),
            Some(tip.as_str())
        );
    }

    #[cfg(unix)]
    #[test]
    fn handoff_reuses_a_branch_left_over_from_a_merged_handoff() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (repo, remote) = handoff_fixture(temp.path());
        let config = HookConfig {
            push_mode: String::from("handoff"),
            ..HookConfig::default()
        };
        // The branch tip is already on main (its PR merged, branch kept).
        git(
            &repo,
            &[
                "push",
                "origin",
                "origin/main:refs/heads/release/changelog-sync",
            ],
        );
        fs::write(repo.join("CHANGELOG.md"), "new\n").expect("write");
        git(&repo, &["add", "CHANGELOG.md"]);
        git(&repo, &["commit", "-m", "docs"]);
        let api = |_: &Path, args: &[&str]| -> Result<Value, String> {
            Ok(if args[0].contains("/pulls?state=open") {
                serde_json::json!([])
            } else {
                serde_json::json!({ "number": 2 })
            })
        };
        let mut result = HookResult::default();
        push_via_handoff(&repo, &config, "v2", &mut result, &api, "o/r").expect("handoff");
        let head = run_git_capture(&repo, &["rev-parse", "HEAD"]).expect("head");
        assert_eq!(
            remote_ref(&remote, "refs/heads/release/changelog-sync").as_deref(),
            Some(head.as_str())
        );
    }

    #[cfg(unix)]
    #[test]
    fn handoff_refuses_an_unrelated_pr_before_pushing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (repo, remote) = handoff_fixture(temp.path());
        fs::write(repo.join("CHANGELOG.md"), "x\n").expect("write");
        git(&repo, &["add", "CHANGELOG.md"]);
        git(&repo, &["commit", "-m", "docs"]);
        let config = HookConfig {
            push_mode: String::from("handoff"),
            ..HookConfig::default()
        };
        let api = |_: &Path, args: &[&str]| -> Result<Value, String> {
            assert!(
                args[0].contains("/pulls?state=open"),
                "only the listing is allowed"
            );
            Ok(serde_json::json!([{
                "number": 5, "user": { "type": "User" }, "labels": [],
                "head": { "ref": "release/changelog-sync", "repo": { "full_name": "o/r" } }
            }]))
        };
        let mut result = HookResult::default();
        push_via_handoff(&repo, &config, "v1", &mut result, &api, "o/r").expect_err("refused");
        assert!(!result.pushed);
        assert_eq!(
            remote_ref(&remote, "refs/heads/release/changelog-sync"),
            None
        );
    }

    #[test]
    fn hook_config_defaults_push_mode_to_direct() {
        // An empty hook section (or none) keeps today's behavior — no surprise
        // switch to the PR route.
        assert_eq!(HookConfig::default().push_mode, "direct");
    }

    #[test]
    fn sanitize_ref_component_keeps_semver_tags_and_scrubs_odd_chars() {
        assert_eq!(sanitize_ref_component("v1.2.3"), "v1.2.3");
        assert_eq!(sanitize_ref_component("plugin-v0.4.0"), "plugin-v0.4.0");
        // spaces / slashes / other ref-hostile chars become '-'.
        assert_eq!(sanitize_ref_component("v1.0 rc/1"), "v1.0-rc-1");
    }

    #[test]
    fn hook_run_disabled_json_does_not_require_tag() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = empty_config();
        let mut output = Vec::new();

        let exit = hook_run(
            &mut output,
            &config,
            temp.path(),
            &temp.path().join("state"),
            RuntimeMode::Shipyard,
            None,
            true,
            &ReleaseBotGh::fake_none(),
        )
        .expect("hook run");

        assert_eq!(exit, ExitCode::SUCCESS);
        let envelope = decode_envelope(&output);
        assert_eq!(envelope["command"], "release-bot:hook:run");
        assert_eq!(envelope["tag"], "");
        assert_eq!(envelope["ran_command"], false);
        assert_eq!(envelope["skipped_reason"], "hook disabled in config");
    }

    #[test]
    fn hook_run_enabled_requires_tag_or_github_ref() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = config_from_toml(
            r"
[release.post_tag_hook]
enabled = true
",
        );
        let mut output = Vec::new();

        let error = hook_run(
            &mut output,
            &config,
            temp.path(),
            &temp.path().join("state"),
            RuntimeMode::Shipyard,
            None,
            true,
            &ReleaseBotGh::fake_none(),
        )
        .expect_err("tag error");

        assert_eq!(error.code, 2);
        assert!(error.message.contains("--tag is required"));
    }

    #[cfg(unix)]
    #[test]
    fn configured_route_uses_the_app_token_for_each_named_repository() {
        let temp = tempfile::tempdir().expect("tempdir");
        let helper = temp.path().join("token-helper");
        write_executable(
            &helper,
            "#!/bin/sh\nprintf '{\"token\":\"ghs_for_%s\",\"expires_at\":\"2099-01-01T00:00:00Z\"}' \"$(printf '%s' \"$1\" | tr / _)\"\n",
        );
        let log = temp.path().join("gh.log");
        let gh_binary = temp.path().join("gh");
        write_executable(
            &gh_binary,
            &format!(
                "#!/bin/sh\nprintf '%s %s\\n' \"$GH_TOKEN\" \"$*\" >> '{}'\nprintf '{{\"secrets\":[]}}'\n",
                log.display()
            ),
        );
        let config = config_from_toml(&format!(
            "[github.auth]\nsource = \"command\"\ntoken_command = [\"{}\", \"{{repo_slug}}\"]\n",
            helper.display()
        ));
        let route = ReleaseBotGh {
            client: Some(GhClient::from_loaded_config(&config).expect("client")),
            binary: Some(&gh_binary),
            test_token: None,
        };

        list_secrets("owner/repo", &route);
        list_secrets("owner/other", &route);

        assert_eq!(
            fs::read_to_string(log).expect("log"),
            "ghs_for_owner_repo api repos/owner/repo/actions/secrets --paginate\n\
             ghs_for_owner_other api repos/owner/other/actions/secrets --paginate\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn post_tag_docs_sync_api_keeps_token_for_open_and_missing_pr_paths() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        fs::create_dir(&repo).expect("repo");
        git(&repo, &["init"]);
        git(
            &repo,
            &["remote", "add", "origin", "git@github.com:owner/repo.git"],
        );
        let log = temp.path().join("gh.log");
        let gh_binary = temp.path().join("gh");
        write_executable(
            &gh_binary,
            &format!(
                "#!/bin/sh\nprintf '%s|%s\\n' \"${{GH_TOKEN:-missing}}\" \"$*\" >> '{}'\nif [ \"$(wc -l < '{}')\" -eq 1 ]; then printf '[{{\"number\":2171}}]'; else printf '[]'; fi\n",
                log.display(),
                log.display()
            ),
        );
        let route = ReleaseBotGh::fake(&gh_binary);

        for expected in [Some(2171), None] {
            let value = gh_api_json_with_route(
                &route,
                &repo,
                &["repos/owner/repo/pulls?state=open&head=owner:release/changelog-sync"],
            )
            .expect("fake gh response");
            assert_eq!(
                value
                    .as_array()
                    .and_then(|items| items.first())
                    .and_then(|item| item["number"].as_u64()),
                expected
            );
        }

        let calls = fs::read_to_string(log).expect("gh log");
        assert_eq!(calls.lines().count(), 2);
        assert!(
            calls
                .lines()
                .all(|line| line.starts_with("test-release-app-token|"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn detect_state_reads_secret_siblings_and_auth_failures_from_gh() {
        let temp = tempfile::tempdir().expect("tempdir");
        let gh = fake_gh(temp.path());

        let state = detect_state(
            "owner/repo",
            &[String::from("owner/other")],
            &ReleaseBotGh::fake(&gh),
        );

        assert!(state.secret_present);
        assert_eq!(
            state.secret_updated_at.expect("updated").to_rfc3339(),
            "2026-04-25T09:30:00+00:00"
        );
        assert_eq!(
            state.last_auto_release_conclusion.as_deref(),
            Some("failure")
        );
        assert_eq!(
            state.last_auto_release_error_signature.as_deref(),
            Some("auth")
        );
        assert_eq!(
            state.other_repos_with_secret,
            vec![String::from("owner/other")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn setup_existing_secret_without_reconfigure_exits_before_prompt() {
        let temp = tempfile::tempdir().expect("tempdir");
        let gh = fake_gh(temp.path());
        let siblings = [String::from("owner/other")];
        let mut output = Vec::new();

        let exit = setup(
            &mut output,
            "owner/repo",
            &SetupOptions {
                shared_name: None,
                paste: false,
                siblings: &siblings,
                verify: false,
                reconfigure: false,
            },
            &ReleaseBotGh::fake(&gh),
        )
        .expect("setup");

        assert_eq!(exit, ExitCode::SUCCESS);
        let text = String::from_utf8(output).expect("utf8");
        assert!(text.contains("RELEASE_BOT_TOKEN: configured"));
        assert!(text.contains("Pass --reconfigure to replace it"));
        assert!(text.contains("owner/other"));
    }

    #[test]
    fn setup_plan_honors_shared_pat_name() {
        let state = ReleaseBotState {
            repo_slug: String::from("owner/repo"),
            secret_present: false,
            secret_updated_at: None,
            last_auto_release_conclusion: None,
            last_auto_release_error_signature: None,
            other_repos_with_secret: vec![String::from("owner/other")],
        };

        let plan = plan_setup(&state, Some("shared-release-token"));

        assert_eq!(plan.suggested_pat_name, "shared-release-token");
        assert!(plan.reasoning.contains("shared PAT name"));
    }

    #[cfg(unix)]
    #[test]
    fn release_bot_status_command_uses_detected_repo_slug() {
        let temp = tempfile::tempdir().expect("tempdir");
        let repo = temp.path().join("repo");
        fs::create_dir(&repo).expect("repo");
        git(&repo, &["init"]);
        git(
            &repo,
            &["remote", "add", "origin", "git@github.com:owner/repo.git"],
        );
        let gh = fake_gh(temp.path());
        let config = empty_config();
        let mut output = Vec::new();

        let exit = release_bot_command_with(
            ReleaseBotCommand::Status {
                siblings: vec![String::from("owner/other")],
            },
            RuntimeMode::Shipyard,
            &config,
            &repo,
            &temp.path().join("state"),
            true,
            &mut output,
            &ReleaseBotGh::fake(&gh),
        )
        .expect("status");

        assert_eq!(exit, ExitCode::SUCCESS);
        let envelope = decode_envelope(&output);
        assert_eq!(envelope["command"], "release-bot:status");
        assert_eq!(envelope["repo"], "owner/repo");
        assert_eq!(envelope["last_auto_release_error_signature"], "auth");
    }

    #[cfg(unix)]
    #[test]
    fn run_hook_reports_command_failures() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = HookConfig {
            enabled: true,
            command: String::from("exit 7"),
            only_for_tag_pattern: String::from("v*"),
            ..HookConfig::default()
        };

        let result = run_hook(
            &config,
            "v0.50.0",
            temp.path(),
            &temp.path().join("state"),
            RuntimeMode::Shipyard,
            &temp.path().join("global"),
        );

        assert!(result.ran_command);
        assert_eq!(result.command_exit, 7);
        assert!(result.error.expect("error").contains("exited 7"));
    }

    #[cfg(unix)]
    #[test]
    fn run_hook_from_detached_head_commits_and_pushes_watched_docs_diff() {
        let temp = tempfile::tempdir().expect("tempdir");
        let remote = temp.path().join("origin.git");
        let repo = temp.path().join("repo");
        std::process::Command::new("git")
            .args(["init", "--bare", remote.to_str().expect("remote path")])
            .output()
            .expect("git init bare");
        fs::create_dir(&repo).expect("repo");
        git(&repo, &["init"]);
        git(&repo, &["config", "user.name", "test user"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        fs::write(repo.join("CHANGELOG.md"), "# Changelog\n").expect("changelog");
        git(&repo, &["add", "CHANGELOG.md"]);
        git(&repo, &["commit", "-m", "initial"]);
        git(&repo, &["branch", "-M", "main"]);
        git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                remote.to_str().expect("remote path"),
            ],
        );
        git(&repo, &["push", "origin", "main"]);
        git(&repo, &["checkout", "--detach"]);
        let config = HookConfig {
            enabled: true,
            command: String::from("printf '\\nentry\\n' >> CHANGELOG.md"),
            max_push_attempts: 1,
            ..HookConfig::default()
        };

        let result = run_hook(
            &config,
            "v0.50.0",
            &repo,
            &temp.path().join("state"),
            RuntimeMode::Shipyard,
            &temp.path().join("global"),
        );

        assert_eq!(result.error, None);
        assert!(result.ran_command);
        assert_eq!(result.command_exit, 0);
        assert_eq!(result.watched_diffed, vec![String::from("CHANGELOG.md")]);
        assert!(result.committed);
        assert!(result.pushed);
        assert_eq!(result.attempts, 1);
        let log = std::process::Command::new("git")
            .args(["log", "--oneline", "-1"])
            .current_dir(&repo)
            .output()
            .expect("git log");
        assert!(String::from_utf8_lossy(&log.stdout).contains("docs: regenerate changelog"));
    }

    #[test]
    fn run_hook_skips_nonmatching_tags_before_command() {
        let temp = tempfile::tempdir().expect("tempdir");
        let config = HookConfig {
            enabled: true,
            command: String::from("exit 99"),
            only_for_tag_pattern: String::from("v*"),
            ..HookConfig::default()
        };

        let result = run_hook(
            &config,
            "nightly-2026-04-25",
            temp.path(),
            &temp.path().join("state"),
            RuntimeMode::Shipyard,
            &temp.path().join("global"),
        );

        assert!(!result.ran_command);
        assert_eq!(
            result.skipped_reason.as_deref(),
            Some("tag \"nightly-2026-04-25\" does not match \"v*\"")
        );
    }

    #[test]
    fn glob_matching_covers_release_tag_patterns() {
        assert!(glob_matches("v*", "v0.50.0"));
        assert!(glob_matches("shipyard-v*", "shipyard-v0.50.0"));
        assert!(glob_matches("*-stable", "shipyard-stable"));
        assert!(!glob_matches("shipyard-v*", "gui-v0.50.0"));
    }

    #[test]
    fn pat_url_escapes_generated_fields() {
        let url = render_pat_creation_url("owner name", "repo", "shipyard release bot");

        assert!(url.contains("name=shipyard+release+bot"));
        assert!(url.contains("description=Shipyard+release+bot+for+owner+name%2Frepo"));
        assert!(url.contains("target_name=owner+name"));
    }
}
