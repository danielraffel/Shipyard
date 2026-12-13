use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::LoadedConfig;

#[derive(Clone, Debug, Default)]
pub(super) struct PreReviewOptions {
    pub prompt_path: Option<PathBuf>,
    pub agent: Option<String>,
    pub timeout_secs: u64,
    pub advisory: bool,
}

#[derive(Clone, Debug)]
pub(super) struct PreReviewResult {
    pub head: String,
    pub provider: String,
    pub findings: Vec<String>,
}

fn prompt_source(options: &PreReviewOptions, config: &LoadedConfig) -> Option<PathBuf> {
    options
        .prompt_path
        .clone()
        .or_else(|| config.get_str("pre_review.prompt_path").map(PathBuf::from))
        .or_else(|| {
            let home = std::env::var_os("HOME").map(PathBuf::from)?;
            let installed = home.join(".local/share/shipyard-steward/pass-runner");
            if installed.join("fleet-pass.sh").is_file() {
                Some(installed)
            } else {
                Some(home.join("Code/fleet-handbook/scripts/pass-runner/fleet-pass.sh"))
            }
        })
}

fn read_prompt(path: &Path) -> Result<String, String> {
    let candidate = if path.is_dir() {
        path.join("fleet-pass.sh")
    } else {
        path.to_path_buf()
    };
    let text = std::fs::read_to_string(&candidate).map_err(|e| {
        format!(
            "pre-review prompt is unavailable at {}: {e}",
            candidate.display()
        )
    })?;
    if text.trim().is_empty() {
        return Err(format!(
            "pre-review prompt is empty at {}",
            candidate.display()
        ));
    }
    // fleet-pass.sh assembles this text inline. Keep the source authoritative,
    // while adding only the local review instructions below.
    Ok(text)
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let out = crate::supervised::git_supervised()
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn provider(agent: &str) -> String {
    agent.split_whitespace().next().unwrap_or(agent).to_owned()
}

fn findings(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| {
            let l = line.trim_start();
            l.starts_with("verdict: HOLD")
                || l.starts_with("HOLD")
                || l.to_ascii_lowercase().contains("[blocking]")
        })
        .map(str::to_owned)
        .collect()
}

pub(super) fn run<W: Write>(
    options: &PreReviewOptions,
    config: &LoadedConfig,
    cwd: &Path,
    base: &str,
    out: &mut W,
) -> Result<PreReviewResult, String> {
    let prompt = read_prompt(
        &prompt_source(options, config)
            .ok_or_else(|| "pre-review prompt path is not configured".to_owned())?,
    )?;
    let head = git(cwd, &["rev-parse", "HEAD"])?.trim().to_owned();
    let diff = git(cwd, &["diff", "--binary", &format!("origin/{base}...HEAD")])?;
    let command = options
        .agent
        .clone()
        .or_else(|| config.get_str("pre_review.agent").map(str::to_owned))
        .unwrap_or_else(|| "claude -p".to_owned());
    let timeout = Duration::from_secs(options.timeout_secs.max(1));
    let input = format!(
        "{prompt}\n\n=== LOCAL DIFF (origin/{base}...HEAD) ===\n{diff}\n\nReview this diff and emit the standing review format. Do not post, edit, push, arm, enqueue, merge, or change review-verdict."
    );
    let mut child = Command::new("sh")
        .args(["-c", &command])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to start pre-review agent `{command}`: {e}"))?;
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(input.as_bytes())
        .map_err(|e| format!("failed to send pre-review prompt: {e}"))?;
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|e| format!("pre-review agent failed: {e}"))?
        {
            break status;
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let message = format!("pre-review timed out after {}s", timeout.as_secs());
            if !options.advisory {
                return Err(message);
            }
            writeln!(
                out,
                "WARNING: {message}; proceeding because --pre-review-advisory"
            )
            .ok();
            return Ok(PreReviewResult {
                head,
                provider: provider(&command),
                findings: Vec::new(),
            });
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let output = child
        .wait_with_output()
        .map_err(|e| format!("failed to collect pre-review output: {e}"))?;
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    let findings = findings(&text);
    if !status.success() && findings.is_empty() {
        return Err(format!(
            "pre-review agent exited unsuccessfully: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    for finding in &findings {
        writeln!(out, "{finding}").ok();
    }
    if !findings.is_empty() && !options.advisory {
        return Err(format!(
            "pre-review found {} blocking finding(s); no pull request was created",
            findings.len()
        ));
    }
    Ok(PreReviewResult {
        head,
        provider: provider(&command),
        findings,
    })
}

pub(super) fn footer(result: &PreReviewResult) -> String {
    format!(
        "<!-- shipyard pre-review: head={} findings={} provider={} -->",
        result.head,
        result.findings.len(),
        result.provider
    )
}

#[cfg(test)]
mod tests {
    use super::findings;

    #[test]
    fn parses_standing_hold_and_blocking_formats() {
        let got = findings(
            "verdict: HOLD head:abc\n- [blocking] missing test\nverdict: APPROVE head:def",
        );
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn clean_approval_has_no_findings() {
        assert!(findings("verdict: APPROVE head:abc\nlooks good").is_empty());
    }
}
