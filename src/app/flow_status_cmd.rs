use super::CliFailure;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

pub(super) fn status_command<W: Write>(
    state_dir: &Path,
    json_mode: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let path = state_dir.join("flow-monitor.json");
    let ledger = crate::flow_monitor::load(&path)
        .map_err(|e| CliFailure::new(1, format!("flow monitor state: {e}")))?;
    if json_mode {
        serde_json::to_writer_pretty(&mut *stdout, &ledger)
            .map_err(|e| CliFailure::new(1, e.to_string()))?;
        writeln!(stdout).map_err(|e| CliFailure::new(1, e.to_string()))?;
    } else {
        writeln!(
            stdout,
            "state\trepo\tpr\thead\tentered_at\tlast_alert\treason\tnext_action"
        )
        .map_err(|e| CliFailure::new(1, e.to_string()))?;
        for item in ledger.items.values() {
            writeln!(
                stdout,
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                item.state,
                item.repo,
                item.pr,
                item.head,
                item.entered_at,
                item.last_alert_at
                    .map(|v| v.to_rfc3339())
                    .unwrap_or_default(),
                item.reason,
                item.next_action
            )
            .map_err(|e| CliFailure::new(1, e.to_string()))?;
        }
        writeln!(
            stdout,
            "\nalarm\trepo\tpr\towner\tfirst_seen\tlead_told\treason\tnext_action"
        )
        .map_err(|e| CliFailure::new(1, e.to_string()))?;
        for alarm in ledger.conditions.values().filter(|alarm| alarm.open) {
            let told = alarm.alerted_at.map_or_else(
                || format!("no ({} failed attempts)", alarm.undelivered_passes),
                |at| at.to_rfc3339(),
            );
            writeln!(
                stdout,
                "{}\t{}\t{}\t{}\t{}\t{told}\t{}\t{}",
                alarm.state,
                alarm.repo,
                alarm.pr.map(|pr| pr.to_string()).unwrap_or_default(),
                alarm.owner,
                alarm.first_seen,
                alarm.reason,
                alarm.next_action
            )
            .map_err(|e| CliFailure::new(1, e.to_string()))?;
        }
    }
    Ok(ExitCode::SUCCESS)
}
