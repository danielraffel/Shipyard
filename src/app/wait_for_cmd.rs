use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use chrono::Utc;
use serde_json::json;

use super::{
    CliFailure,
    cli::{AgentCommand, Command},
};
use crate::relay::{sentinel::Agent, waits};

pub(super) fn run(
    command: Command,
    dir: &Path,
    json: bool,
    mut stdout: impl Write,
) -> Result<ExitCode, CliFailure> {
    let storage = |e: String| CliFailure::new(1, e);
    let invalid = |e: String| CliFailure::new(2, e);
    match command {
        Command::WaitFor(args) => {
            let (kind, reference) = [
                ("pr", args.pr),
                ("issue", args.issue),
                ("release", args.release),
                ("checks", args.checks),
                ("run", args.run),
            ]
            .into_iter()
            .find_map(|(kind, value)| value.map(|value| (kind, value)))
            .ok_or_else(|| invalid("a dependency is required".into()))?;
            // A wait nothing checks would be a promise nobody keeps.
            if let Some(why) = waits::unwatched(dir, Utc::now()) {
                return Err(storage(format!(
                    "{why}, so this wait would never fire. Start or restart the Shipyard daemon here, or register it on a host that runs one"
                )));
            }
            let wait = waits::Wait::new(
                &reference,
                kind,
                args.state,
                args.notify,
                args.resume,
                args.budget_hours,
            )
            .map_err(invalid)?;
            let wait = wait.at(None, session_socket());
            if wait.needs_relay() {
                let _ = crate::writer_domain_lease::write_stderr(format_args!(
                    "warning: only `shipyard relay` can tell when an open PR is actionable; the daemon fires this wait once the PR merges or closes\n"
                ));
            }
            let id = format!("wait-{}", waits::register(dir, wait).map_err(storage)?);
            let line = if json {
                json!({"id":id}).to_string()
            } else {
                id
            };
            writeln!(stdout, "{line}").map_err(|e| storage(e.to_string()))?;
        }
        Command::Waits { surface } => {
            let rows = waits::list(dir, surface.as_deref(), Utc::now()).map_err(storage)?;
            if json {
                writeln!(stdout, "{}", json!(rows)).map_err(|e| storage(e.to_string()))?;
            } else {
                for row in rows {
                    writeln!(
                        stdout,
                        "{} {} {} on {} ({} min)",
                        row.id,
                        row.repo,
                        json!(row.target),
                        row.surface,
                        row.age_minutes
                    )
                    .map_err(|e| storage(e.to_string()))?;
                }
            }
        }
        Command::Agent {
            command:
                AgentCommand::Register {
                    surface,
                    goal,
                    host,
                },
        } => {
            waits::validate_surface(&surface).map_err(invalid)?;
            if let Some(host) = &host {
                crate::owner_registry::safe_value(host)
                    .then_some(())
                    .ok_or_else(|| invalid("host must be a safe fleet host name".into()))?;
            }
            if goal.trim().is_empty() {
                return Err(invalid("goal must not be empty".into()));
            }
            let socket = session_socket();
            let agent = Agent {
                goal,
                socket,
                host: host.clone(),
                notified: None,
            };
            let key = host
                .as_deref()
                .map_or_else(|| surface.clone(), |host| format!("{host}/{surface}"));
            waits::set_agent(dir, key, agent).map_err(storage)?;
            writeln!(stdout, "{}", json!({"surface":surface}))
                .map_err(|e| storage(e.to_string()))?;
        }
        _ => unreachable!("wait registry command"),
    }
    Ok(ExitCode::SUCCESS)
}

/// The cmux socket of the session this runs in, if it runs in one.
fn session_socket() -> Option<String> {
    std::env::var("CMUX_SOCKET_PATH")
        .or_else(|_| std::env::var("CMUX_SOCKET"))
        .ok()
        .filter(|socket| !socket.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_nothing_checks_is_refused() {
        let temp = tempfile::tempdir().expect("temp");
        let call = [
            "shipyard", "wait-for", "--pr", "o/r#7", "--state", "merged", "--resume", "Go on",
            "--notify", "S1",
        ];
        let register = || {
            let cli = super::super::cli::Cli::try_parse_from(call).expect("parses");
            run(cli.command, temp.path(), true, Vec::new())
        };
        let error = format!("{:?}", register().expect_err("refused"));
        assert!(error.contains("never fire"), "{error}");
        let report = waits::WatchReport {
            at: Some(Utc::now()),
            ..waits::WatchReport::default()
        };
        std::fs::write(
            temp.path().join("wait-watch.json"),
            json!(report).to_string(),
        )
        .expect("write");
        assert!(register().is_ok());
        let open = waits::list(temp.path(), None, Utc::now()).expect("list");
        assert_eq!(open.len(), 1);
    }
}
