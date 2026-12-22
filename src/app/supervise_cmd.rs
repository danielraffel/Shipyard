use super::CliFailure;
use super::cli::WorkCommand;
use crate::work_item_supervisor::{WorkItemStore, WorkRequest};
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

pub(super) fn status_command<W: Write>(
    state_dir: &Path,
    json: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let items = WorkItemStore::new(state_dir)
        .list()
        .map_err(|e| CliFailure::new(1, e.to_string()))?;
    if json {
        serde_json::to_writer_pretty(&mut *stdout, &items)
            .map_err(|e| CliFailure::new(1, e.to_string()))?;
        writeln!(stdout).map_err(|e| CliFailure::new(1, e.to_string()))?;
    } else {
        writeln!(stdout, "id\trepository\towner\tstate\tage\tnext_action")
            .map_err(|e| CliFailure::new(1, e.to_string()))?;
        let now = chrono::Utc::now();
        for item in items {
            let age = (now - item.created_at).num_seconds().max(0);
            writeln!(
                stdout,
                "{}\t{}\t{}\t{:?}\t{}s\t{}",
                item.id,
                item.repository,
                item.owner.as_deref().unwrap_or("-"),
                item.state,
                age,
                item.next_action
            )
            .map_err(|e| CliFailure::new(1, e.to_string()))?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub(super) fn work_command<W: Write>(
    command: WorkCommand,
    state_dir: &Path,
    json: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let store = WorkItemStore::new(state_dir);
    match command {
        WorkCommand::SubmitLane { lane } => {
            let item = store
                .submit_lane(&lane, chrono::Utc::now())
                .map_err(|error| CliFailure::new(1, error.to_string()))?;
            write_item(stdout, json, &item)?;
            Ok(ExitCode::SUCCESS)
        }
        WorkCommand::Add {
            id,
            requester,
            repo,
            acceptance,
            next_action,
            deadline,
        } => {
            let item = store
                .add(
                    &WorkRequest {
                        id: &id,
                        requester: &requester,
                        repository: &repo,
                        acceptance: &acceptance,
                        next_action: &next_action,
                        deadline,
                    },
                    chrono::Utc::now(),
                )
                .map_err(|error| CliFailure::new(1, error.to_string()))?;
            write_item(stdout, json, &item)?;
            Ok(ExitCode::SUCCESS)
        }
        WorkCommand::List => {
            let items = store
                .list()
                .map_err(|error| CliFailure::new(1, error.to_string()))?;
            if json {
                serde_json::to_writer_pretty(&mut *stdout, &items)
                    .map_err(|error| CliFailure::new(1, error.to_string()))?;
                writeln!(stdout).map_err(|error| CliFailure::new(1, error.to_string()))?;
            } else {
                writeln!(
                    stdout,
                    "id\trequester\trepo\tacceptance\towner\tnext_action\tdeadline"
                )
                .map_err(|error| CliFailure::new(1, error.to_string()))?;
                for item in items {
                    writeln!(
                        stdout,
                        "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                        item.id,
                        item.requester.as_deref().unwrap_or("-"),
                        item.repository,
                        item.acceptance.as_deref().unwrap_or("-"),
                        item.owner.as_deref().unwrap_or("-"),
                        item.next_action,
                        item.deadline
                            .map_or_else(|| "-".to_owned(), |value| value.to_rfc3339()),
                    )
                    .map_err(|error| CliFailure::new(1, error.to_string()))?;
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        WorkCommand::Claim { id, owner } => {
            let item = store
                .claim(&id, &owner, chrono::Utc::now())
                .map_err(|error| CliFailure::new(1, error.to_string()))?;
            write_item(stdout, json, &item)?;
            Ok(ExitCode::SUCCESS)
        }
        WorkCommand::Done { id, owner } => {
            let item = store
                .complete(&id, &owner, chrono::Utc::now())
                .map_err(|error| CliFailure::new(1, error.to_string()))?;
            write_item(stdout, json, &item)?;
            Ok(ExitCode::SUCCESS)
        }
        WorkCommand::Check => {
            let items = store
                .ownerless(chrono::Utc::now())
                .map_err(|error| CliFailure::new(1, error.to_string()))?;
            if json {
                serde_json::to_writer_pretty(&mut *stdout, &items)
                    .map_err(|error| CliFailure::new(1, error.to_string()))?;
                writeln!(stdout).map_err(|error| CliFailure::new(1, error.to_string()))?;
            } else {
                for item in &items {
                    writeln!(stdout, "OWNERLESS_30M\t{}\t{}", item.id, item.next_action)
                        .map_err(|error| CliFailure::new(1, error.to_string()))?;
                }
            }
            if items.is_empty() {
                Ok(ExitCode::SUCCESS)
            } else {
                Ok(ExitCode::from(1))
            }
        }
    }
}

fn write_item<W: Write>(
    stdout: &mut W,
    json: bool,
    item: &crate::work_item_supervisor::WorkItem,
) -> Result<(), CliFailure> {
    if json {
        serde_json::to_writer_pretty(&mut *stdout, item)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        writeln!(stdout).map_err(|error| CliFailure::new(1, error.to_string()))?;
    } else {
        writeln!(stdout, "{}", item.id).map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    Ok(())
}
