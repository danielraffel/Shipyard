use super::CliFailure;
use crate::work_item_supervisor::WorkItemStore;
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
