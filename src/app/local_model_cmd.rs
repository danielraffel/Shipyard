use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use serde_json::json;

use super::CliFailure;
use crate::config::LoadedConfig;
use crate::identity::RuntimeMode;
use crate::local_model::{ConsultProvider, OpenAiProvider, use_mode};

pub(super) struct ConsultArgs<'a> {
    pub use_name: &'a str,
    pub prompt: &'a str,
    pub schema: Option<&'a str>,
    pub json_output: bool,
}

pub(super) fn consult_command<W: Write>(
    args: &ConsultArgs<'_>,
    mode: RuntimeMode,
    cwd: &Path,
    state_dir: &Path,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let ConsultArgs {
        use_name,
        prompt,
        schema,
        json_output,
    } = *args;
    let config = LoadedConfig::load_from_cwd(mode, cwd)
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    let policy = use_mode(&config.data, use_name);
    let answer = if policy == "off" {
        crate::local_model::ConsultAnswer {
            answer: json!({"abstain": true, "reason": "disabled"}),
            reason: Some("disabled".to_owned()),
            latency_ms: 0,
        }
    } else {
        OpenAiProvider::from_config(&config.data).consult(prompt, schema)
    };
    std::fs::create_dir_all(state_dir).map_err(|error| CliFailure::new(1, error.to_string()))?;
    let log_path = state_dir.join("local-model.jsonl");
    let health = json!({"event": "health", "use": use_name, "mode": policy});
    let request = json!({"event": "request", "use": use_name, "mode": policy, "prompt": prompt});
    let record = json!({"event": "answer", "use": use_name, "mode": policy, "answer": answer.answer, "reason": answer.reason, "latency_ms": answer.latency_ms});
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(|error| CliFailure::new(1, error.to_string()))?;
    for event in [&health, &request, &record] {
        writeln!(log, "{event}").map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    if json_output {
        writeln!(stdout, "{record}").map_err(|error| CliFailure::new(1, error.to_string()))?;
    } else {
        writeln!(stdout, "{}", answer.answer)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    Ok(ExitCode::SUCCESS)
}
