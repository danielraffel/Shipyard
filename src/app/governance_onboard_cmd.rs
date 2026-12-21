use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use super::CliFailure;
use crate::config::LoadedConfig;
use crate::governance::GovernanceGh;
use crate::governance_onboard::{OnboardRequest, build_plan, is_owned_repo, validate_repo};
use crate::identity::RuntimeMode;
use crate::output::write_json_envelope;

mod apply;

#[allow(clippy::too_many_arguments)]
pub(super) fn governance_onboard<W: Write>(
    request: &OnboardRequest,
    gh_binary: Option<&PathBuf>,
    apply: bool,
    mode: RuntimeMode,
    cwd: &Path,
    state_dir: &Path,
    json_mode: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let failed = |error: crate::governance_onboard::OnboardError| {
        CliFailure::new(error.exit_code(), error.message().to_owned())
    };
    if apply {
        let Some(stop @ ("preflight" | "pr" | "approved" | "green" | "merged")) =
            request.through.as_deref()
        else {
            return Err(CliFailure::new(
                1,
                "--apply requires --through preflight, pr, approved, green, or merged",
            ));
        };
        validate_repo(&request.repo).map_err(|error| CliFailure::new(1, error))?;
        if !is_owned_repo(&request.repo) || request.profile != "fleet" || gh_binary.is_some() {
            return Err(CliFailure::new(
                1,
                "apply requires an owned fleet repository and uses ghapp",
            ));
        }
        let _lock = super::merge_steward_cmd::try_acquire_ledger_lock(
            &state_dir.join("merge-steward.json"),
        )?
        .ok_or_else(|| CliFailure::new(75, "the steward lock is held"))?;
        let deadline = Instant::now() + Duration::from_mins(30);
        let gh = GovernanceGh::ambient(cwd, Some(Path::new("ghapp")))
            .for_onboarding(&request.repo, deadline);
        let reader = GovernanceGh::ambient(cwd, Some(Path::new("ghread")))
            .for_onboarding(&request.repo, deadline);
        return print(
            apply::run(&gh, &reader, request, stop, deadline).map_err(failed)?,
            json_mode,
            stdout,
        );
    }
    // An explicit --gh-binary names the identity. Otherwise the identity comes
    // from the config, and a config that cannot be read stops the plan: falling
    // back to ambient gh would silently change who the governance reads run as.
    let gh = if let Some(binary) = gh_binary {
        GovernanceGh::ambient(cwd, Some(binary))
    } else {
        let config = LoadedConfig::load_from_cwd(mode, cwd).map_err(|error| {
            CliFailure::new(
                1,
                format!(
                    "governance onboard: cannot read the Shipyard config ({error}); fix it \
                     or pass --gh-binary. Nothing was read from GitHub."
                ),
            )
        })?;
        GovernanceGh::from_loaded_config(cwd, &config, None)
            .map_err(|error| CliFailure::new(9, error))?
    };
    print(build_plan(&gh, request).map_err(failed)?, json_mode, stdout)
}

fn print<W: Write>(
    plan: serde_json::Value,
    json_mode: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    if json_mode {
        let serde_json::Value::Object(fields) = plan else {
            return Err(CliFailure::new(1, "onboarding result must be an object"));
        };
        let data = fields.into_iter().collect();
        write_json_envelope(stdout, "governance.onboard", data)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    } else {
        serde_json::to_writer_pretty(&mut *stdout, &plan)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        writeln!(stdout).map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    Ok(ExitCode::SUCCESS)
}
