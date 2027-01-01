//! `shipyard security`: print open security findings. Reads only; see
//! [`crate::security`].

use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use super::CliFailure;
use crate::cloud::GitHubActions;
use crate::config::LoadedConfig;
use crate::identity::RuntimeMode;
use crate::landability::gate;
use crate::security::gather::{self, Options};
use crate::security::transport::GhReader;
use crate::security::{Report, render};

/// Parsed command line.
pub(super) struct SecurityArgs {
    pub repos: Vec<String>,
    pub max_alert_pages: usize,
    pub json: bool,
}

/// `--repo` values; else the checkout.
fn repositories(
    args: &SecurityArgs,
    current: impl FnOnce() -> Option<String>,
) -> Result<Vec<String>, CliFailure> {
    let mut repos = args.repos.clone();
    if repos.is_empty() {
        repos.push(current().ok_or_else(|| {
            CliFailure::new(
                1,
                "No repo detected. Pass --repo OWNER/REPO or run inside a git clone with a \
                 GitHub origin.",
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

/// Run `shipyard security`.
pub(super) fn security_command<W: Write>(
    mode: RuntimeMode,
    cwd: &Path,
    args: &SecurityArgs,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let config = LoadedConfig::load_from_cwd(mode, cwd)
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let repos = repositories(args, || gate::resolve_repo(&config, cwd))?;
    let options = Options {
        now: chrono::Utc::now(),
        max_alert_pages: args.max_alert_pages,
    };
    let reports = repos
        .iter()
        .map(|repo| {
            let reader = GhReader {
                actions: GitHubActions::from_loaded_config(cwd, &config).with_repo_override(repo),
            };
            gather::repository(&reader, repo, &options)
        })
        .collect();
    let report = Report::new(options.now, reports);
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
    use super::{SecurityArgs, repositories};

    #[test]
    fn repeated_repositories_are_read_once_and_a_bad_slug_is_an_error() {
        let mut args = SecurityArgs {
            repos: vec!["a/b".to_owned(), "A/B".to_owned()],
            max_alert_pages: 1,
            json: false,
        };
        assert_eq!(repositories(&args, || None).expect("repos"), ["a/b"]);
        args.repos = vec!["a/b?x=1".to_owned()];
        assert!(repositories(&args, || None).is_err());
        args.repos.clear();
        assert!(repositories(&args, || None).is_err());
    }
}
