//! `shipyard security`: print open security findings. Reads only; see
//! [`crate::security`].

use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use super::CliFailure;
use super::merge_steward_cmd::ready_event;
use crate::cloud::GitHubActions;
use crate::config::LoadedConfig;
use crate::identity::RuntimeMode;
use crate::landability::gate;
use crate::security::delivery::{self, Route};
use crate::security::gather::{self, Options};
use crate::security::schedule::{self, DeliveryConfig};
use crate::security::transport::{GhReader, OsvHttp};
use crate::security::{Report, last, render};

/// Parsed command line.
pub(super) struct SecurityArgs {
    pub repos: Vec<String>,
    pub fleet: bool,
    pub stale_days: u32,
    pub history_days: u32,
    pub max_alert_pages: usize,
    pub max_analysis_pages: usize,
    pub json: bool,
}

/// `--repo` values and, with `--fleet`, the steward's list; else the checkout.
fn repositories(
    args: &SecurityArgs,
    fleet: impl FnOnce() -> Result<Vec<String>, String>,
    current: impl FnOnce() -> Option<String>,
) -> Result<Vec<String>, CliFailure> {
    let mut repos = args.repos.clone();
    if args.fleet {
        let listed = fleet().map_err(|error| CliFailure::new(1, error))?;
        if listed.is_empty() {
            return Err(CliFailure::new(1, "the steward's fleet list is empty"));
        }
        repos.extend(listed);
    } else if repos.is_empty() {
        repos.push(current().ok_or_else(|| {
            CliFailure::new(
                1,
                "No repo detected. Pass --repo OWNER/REPO, --fleet, or run inside a git clone \
                 with a GitHub origin.",
            )
        })?);
    }
    let mut seen = std::collections::BTreeSet::new();
    repos.retain(|repo| seen.insert(repo.to_ascii_lowercase()));
    for repo in &repos {
        crate::gh::validate_repo_slug(repo)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    Ok(repos)
}

/// A window no longer than the stale age could never show a stale scan.
fn check_window(args: &SecurityArgs) -> Result<(), CliFailure> {
    if args.history_days > args.stale_days {
        return Ok(());
    }
    Err(CliFailure::new(
        1,
        format!(
            "--history-days ({}) must be greater than --stale-days ({})",
            args.history_days, args.stale_days
        ),
    ))
}

/// Run `shipyard security --last`.
pub(super) fn last_command<W: Write>(
    global_dir: &Path,
    state_dir: &Path,
    repos: &[String],
    json: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let failure = |error: String| CliFailure::new(1, error);
    let config = LoadedConfig::load_machine_global_from_dir(global_dir.to_path_buf())
        .map_err(|error| failure(error.to_string()))?;
    for repo in repos {
        crate::gh::validate_repo_slug(repo).map_err(|error| failure(error.to_string()))?;
    }
    let delivery = DeliveryConfig::from_config(&config);
    let answer = last::read(state_dir, &delivery, repos, chrono::Utc::now());
    if json {
        crate::output::write_pretty_json(stdout, &answer)
            .map_err(|error| failure(error.to_string()))?;
    } else {
        answer
            .write_human(stdout)
            .map_err(|error| failure(error.to_string()))?;
    }
    Ok(ExitCode::from(answer.exit_code()))
}

/// Run `shipyard security --deliver --dry-run`.
pub(super) fn deliver_dry_run<W: Write>(
    mode: RuntimeMode,
    cwd: &Path,
    global_dir: &Path,
    state_dir: &Path,
    args: &SecurityArgs,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let failure = |error: String| CliFailure::new(1, error);
    check_window(args)?;
    let config = LoadedConfig::load_from_cwd(mode, cwd).map_err(|e| failure(e.to_string()))?;
    let machine = LoadedConfig::load_machine_global_from_dir(global_dir.to_path_buf())
        .map_err(|e| failure(e.to_string()))?;
    let delivery = DeliveryConfig::from_config(&machine);
    let configured = args.repos.is_empty() && !args.fleet && !delivery.repos.is_empty();
    let repos = if configured {
        delivery.repos.clone()
    } else {
        repositories(args, ready_event::fleet_repos, || {
            gate::resolve_repo(&config, cwd)
        })?
    };
    let relay = crate::relay::config::parse(&machine.data).map_err(failure)?;
    let route = Route {
        relay: &relay,
        owner: schedule::is_owner(global_dir, state_dir),
        remind: delivery.remind,
    };
    let options = options(args);
    for repo in &repos {
        let reader = GhReader {
            actions: GitHubActions::from_loaded_config(cwd, &config).with_repo_override(repo),
        };
        let report = gather::repository(&reader, &OsvHttp, repo, &options);
        let text = delivery::preview(state_dir, &route, &report, options.now).map_err(failure)?;
        writeln!(stdout, "{text}").map_err(|e| failure(e.to_string()))?;
    }
    if !delivery.enabled {
        writeln!(
            stdout,
            "note: [security.delivery] enabled is not set on this host"
        )
        .map_err(|e| failure(e.to_string()))?;
    }
    Ok(ExitCode::SUCCESS)
}

fn options(args: &SecurityArgs) -> Options {
    Options {
        now: chrono::Utc::now(),
        stale_days: args.stale_days,
        history_days: args.history_days,
        max_alert_pages: args.max_alert_pages,
        max_analysis_pages: args.max_analysis_pages,
    }
}

/// Run `shipyard security`.
pub(super) fn security_command<W: Write>(
    mode: RuntimeMode,
    cwd: &Path,
    args: &SecurityArgs,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    check_window(args)?;
    let config = LoadedConfig::load_from_cwd(mode, cwd)
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let repos = repositories(args, ready_event::fleet_repos, || {
        gate::resolve_repo(&config, cwd)
    })?;
    let options = options(args);
    let reports = repos
        .iter()
        .map(|repo| {
            let reader = GhReader {
                actions: GitHubActions::from_loaded_config(cwd, &config).with_repo_override(repo),
            };
            gather::repository(&reader, &OsvHttp, repo, &options)
        })
        .collect();
    let report = Report::new(options.now, options.stale_days, reports);
    if args.json {
        crate::output::write_pretty_json(stdout, &report)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    } else {
        render::write_human(stdout, &report)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    Ok(ExitCode::from(report.exit_code()))
}

#[cfg(test)]
mod tests {
    use super::{SecurityArgs, check_window, repositories};

    fn args(repos: &[&str], fleet: bool) -> SecurityArgs {
        SecurityArgs {
            repos: repos.iter().map(|repo| (*repo).to_owned()).collect(),
            fleet,
            stale_days: 7,
            history_days: 14,
            max_alert_pages: 1,
            max_analysis_pages: 1,
            json: false,
        }
    }

    #[test]
    fn fleet_adds_to_the_named_repositories_once() {
        let repos = repositories(
            &args(&["a/b"], true),
            || Ok(vec!["A/B".to_owned(), "c/d".to_owned()]),
            || None,
        )
        .expect("repos");
        assert_eq!(repos, ["a/b", "c/d"]);
    }

    #[test]
    fn a_missing_fleet_list_or_bad_slug_is_an_error() {
        assert!(repositories(&args(&[], true), || Err("missing".to_owned()), || None).is_err());
        assert!(repositories(&args(&[], false), || Ok(Vec::new()), || None).is_err());
        assert!(repositories(&args(&["a/b?x=1"], false), || Ok(Vec::new()), || None).is_err());
    }

    #[test]
    fn a_page_limit_of_zero_is_refused() {
        for flag in ["--max-alert-pages", "--max-analysis-pages"] {
            let parse =
                |value| crate::app::cli::Cli::try_parse_from(["shipyard", "security", flag, value]);
            assert!(parse("0").is_err(), "{flag}");
            assert!(parse("1").is_ok(), "{flag}");
        }
    }

    #[test]
    fn last_takes_no_flag_that_belongs_to_a_live_read() {
        let parse = |more: &[&str]| {
            let args = [&["shipyard", "security", "--last"][..], more].concat();
            crate::app::cli::Cli::try_parse_from(args)
        };
        assert!(parse(&["--repo", "o/r"]).is_ok());
        assert!(parse(&["--fleet"]).is_err());
        assert!(parse(&["--stale-days", "9"]).is_err());
    }

    #[test]
    fn delivery_can_only_be_previewed_from_the_command_line() {
        let parse = |more: &[&str]| {
            let args = [&["shipyard", "security"][..], more].concat();
            crate::app::cli::Cli::try_parse_from(args)
        };
        assert!(parse(&["--deliver", "--dry-run"]).is_ok());
        assert!(parse(&["--deliver"]).is_err());
        assert!(parse(&["--dry-run"]).is_err());
        assert!(parse(&["--deliver", "--dry-run", "--last"]).is_err());
    }

    #[test]
    fn the_history_window_must_exceed_the_stale_age() {
        let mut args = args(&[], false);
        assert!(check_window(&args).is_ok());
        for days in [7, 3] {
            args.history_days = days;
            assert!(check_window(&args).is_err(), "{days}");
        }
    }
}
