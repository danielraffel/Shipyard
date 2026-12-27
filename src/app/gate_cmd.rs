use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use super::CliFailure;
use super::cli::GateCommand;

pub(super) fn gate_command<W: Write>(
    command: GateCommand,
    cwd: &Path,
    state_dir: &Path,
    json: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    match command {
        GateCommand::SizeRatchet { base } => crate::size_ratchet::run(cwd, &base, json, stdout)
            .map(ExitCode::from)
            .map_err(|error| CliFailure::new(2, error)),
        command @ (GateCommand::Submit { .. }
        | GateCommand::Status { .. }
        | GateCommand::Wait { .. }
        | GateCommand::Cancel { .. }) => {
            crate::app::gate_queue::run(command, cwd, state_dir, json, stdout)
                .map_err(|error| CliFailure::new(2, error))
        }
    }
}
