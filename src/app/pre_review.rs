//! Author-side pre-review: deterministic checks plus at most one advisory
//! model pass over a small local diff.
//!
//! The result is information for the author. It never blocks `shipyard pr`,
//! never posts a verdict and never touches `review-verdict`. The only hard
//! failure is a missing prompt source, because the check cannot say anything
//! without one.

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::LoadedConfig;

/// Largest diff, in added plus deleted lines, that gets a model pass.
pub(super) const MODEL_PASS_MAX_LINES: usize = 400;
const MAX_RECORDED_FINDINGS: usize = 20;
const MAX_FINDING_CHARS: usize = 300;
const MAX_AGENT_OUTPUT_BYTES: u64 = 1 << 20;
/// Strings that only appear when an agent's tool markup leaks into a file.
const MARKUP_LEAKS: [&str; 4] = ["</invoke>", "</content>", "<parameter name=", "antml:"];

#[derive(Clone, Debug, Default)]
pub(super) struct PreReviewOptions {
    pub prompt_path: Option<PathBuf>,
    pub agent: Option<String>,
    pub timeout_secs: u64,
}

#[derive(Clone, Debug)]
pub(super) struct PreReviewResult {
    pub head: String,
    pub provider: String,
    /// Counted lines in the diff (added plus deleted, binary files excluded).
    pub lines: usize,
    pub deterministic: Vec<String>,
    pub model: Vec<String>,
    /// Why no model pass ran, when none did.
    pub model_skipped: Option<String>,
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

/// Added plus deleted lines from `git diff --numstat`; binary files count 0.
fn counted_lines(numstat: &str) -> usize {
    numstat
        .lines()
        .filter_map(|line| {
            let mut cols = line.split('\t');
            let added = cols.next()?.parse::<usize>().ok()?;
            let deleted = cols.next()?.parse::<usize>().ok()?;
            Some(added + deleted)
        })
        .sum()
}

/// Findings from added lines that carry leaked agent tool markup.
fn markup_leaks(patch: &str) -> Vec<String> {
    let mut file = String::new();
    let mut found = Vec::new();
    for line in patch.lines() {
        if let Some(name) = line.strip_prefix("+++ b/") {
            name.clone_into(&mut file);
        } else if let Some(added) = line.strip_prefix('+') {
            if line.starts_with("+++") {
                continue;
            }
            if let Some(marker) = MARKUP_LEAKS.iter().find(|m| added.contains(**m)) {
                found.push(format!("{file}: leaked agent markup `{marker}`"));
            }
        }
    }
    found
}

fn model_findings(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| {
            let l = line.trim_start();
            l.starts_with("verdict: HOLD")
                || l.starts_with("HOLD")
                || l.to_ascii_lowercase().contains("[blocking]")
        })
        .map(|line| line.trim().to_owned())
        .collect()
}

enum ModelOutcome {
    Findings(Vec<String>),
    Skipped(String),
}

/// Runs the agent once. Every failure is a skip, never an error.
fn model_pass(command: &str, input: String, cwd: &Path, timeout: Duration) -> ModelOutcome {
    let mut child = match Command::new("sh")
        .args(["-c", command])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => return ModelOutcome::Skipped(format!("could not start `{command}`: {e}")),
    };
    // Feed stdin and drain stdout on their own threads so a large prompt or
    // answer cannot fill a pipe and stall the agent.
    let stdin = child.stdin.take();
    let writer = std::thread::spawn(move || {
        if let Some(mut stdin) = stdin {
            let _ = stdin.write_all(input.as_bytes());
        }
    });
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(stdout) = stdout {
            let _ = stdout
                .take(MAX_AGENT_OUTPUT_BYTES)
                .read_to_string(&mut text);
        }
        text
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => return ModelOutcome::Skipped(format!("agent wait failed: {e}")),
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return ModelOutcome::Skipped(format!("timed out after {}s", timeout.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = writer.join();
    let text = reader.join().unwrap_or_default();
    let findings = model_findings(&text);
    if !status.success() && findings.is_empty() {
        return ModelOutcome::Skipped(format!("agent exited with {status}"));
    }
    ModelOutcome::Findings(findings)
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
    let range = format!("origin/{base}...HEAD");
    let lines = counted_lines(&git(cwd, &["diff", "--numstat", &range])?);
    let patch = git(cwd, &["diff", "--binary", &range])?;
    let command = options
        .agent
        .clone()
        .or_else(|| config.get_str("pre_review.agent").map(str::to_owned))
        .unwrap_or_else(|| "claude -p".to_owned());

    let deterministic = markup_leaks(&patch);
    for finding in &deterministic {
        writeln!(out, "pre-review check: {finding}").ok();
    }

    let (model, model_skipped) = if lines > MODEL_PASS_MAX_LINES {
        (
            Vec::new(),
            Some(format!(
                "diff is {lines} counted lines, over the {MODEL_PASS_MAX_LINES}-line limit"
            )),
        )
    } else {
        let input = format!(
            "{prompt}\n\n=== LOCAL DIFF ({range}) ===\n{patch}\n\nReview this diff and emit the standing review format. Do not post, edit, push, arm, enqueue, merge, or change review-verdict."
        );
        let timeout = Duration::from_secs(options.timeout_secs.max(1));
        match model_pass(&command, input, cwd, timeout) {
            ModelOutcome::Findings(findings) => (findings, None),
            ModelOutcome::Skipped(why) => (Vec::new(), Some(why)),
        }
    };
    for finding in &model {
        writeln!(out, "pre-review advisory: {finding}").ok();
    }
    if let Some(why) = &model_skipped {
        writeln!(out, "pre-review: model pass skipped: {why}").ok();
    }
    Ok(PreReviewResult {
        head,
        provider: provider(&command),
        lines,
        deterministic,
        model,
        model_skipped,
    })
}

fn one_line(finding: &str) -> String {
    let flat: String = finding
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_FINDING_CHARS)
        .collect();
    flat.replace('`', "'").replace('<', "&lt;")
}

/// Footer for the PR body. Findings are recorded, never enforced.
pub(super) fn footer(result: &PreReviewResult) -> String {
    let mut text = format!(
        "<!-- shipyard pre-review: head={} lines={} deterministic={} model={} provider={} -->\n",
        result.head,
        result.lines,
        result.deterministic.len(),
        result.model.len(),
        result.provider
    );
    let all: Vec<&String> = result.deterministic.iter().chain(&result.model).collect();
    if all.is_empty() && result.model_skipped.is_none() {
        return text;
    }
    text.push_str("<details><summary>Author-side pre-review (advisory)</summary>\n\n");
    for finding in all.iter().take(MAX_RECORDED_FINDINGS) {
        let _ = writeln!(text, "- {}", one_line(finding));
    }
    if all.len() > MAX_RECORDED_FINDINGS {
        let _ = writeln!(text, "- and {} more", all.len() - MAX_RECORDED_FINDINGS);
    }
    if let Some(why) = &result.model_skipped {
        let _ = writeln!(text, "- model pass skipped: {}", one_line(why));
    }
    text.push_str("\n</details>");
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LocalOverlaySource;

    fn git_in(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?} failed");
    }

    /// A repo whose `origin/main` is one commit behind HEAD, with `file_body`
    /// added on HEAD.
    fn repo_with_change(file_body: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        git_in(p, &["init", "-q", "-b", "main"]);
        git_in(p, &["config", "user.email", "t@example.com"]);
        git_in(p, &["config", "user.name", "t"]);
        git_in(p, &["config", "commit.gpgsign", "false"]);
        std::fs::write(p.join("base.txt"), "base\n").unwrap();
        git_in(p, &["add", "base.txt"]);
        git_in(p, &["commit", "-q", "-m", "base"]);
        git_in(p, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        std::fs::write(p.join("change.txt"), file_body).unwrap();
        git_in(p, &["add", "change.txt"]);
        git_in(p, &["commit", "-q", "-m", "change"]);
        dir
    }

    fn prompt_file(dir: &Path) -> PathBuf {
        let path = dir.join("prompt.txt");
        std::fs::write(&path, "review prompt\n").unwrap();
        path
    }

    fn options(prompt: PathBuf, agent: &str) -> PreReviewOptions {
        PreReviewOptions {
            prompt_path: Some(prompt),
            agent: Some(agent.to_owned()),
            timeout_secs: 5,
        }
    }

    fn config() -> LoadedConfig {
        LoadedConfig::load(None, None, None, LocalOverlaySource::None).unwrap()
    }

    fn run_in(repo: &Path, opts: &PreReviewOptions) -> Result<PreReviewResult, String> {
        run(opts, &config(), repo, "main", &mut Vec::new())
    }

    #[test]
    fn parses_standing_hold_and_blocking_formats() {
        let got = model_findings(
            "verdict: HOLD head:abc\n- [blocking] missing test\nverdict: APPROVE head:def",
        );
        assert_eq!(got.len(), 2);
    }

    #[test]
    fn clean_approval_has_no_findings() {
        assert!(model_findings("verdict: APPROVE head:abc\nlooks good").is_empty());
    }

    #[test]
    fn counts_added_plus_deleted_and_ignores_binary() {
        assert_eq!(
            counted_lines("3\t4\ta.rs\n-\t-\timg.png\n10\t0\tb.rs\n"),
            17
        );
    }

    #[test]
    fn leaked_markup_is_found_on_added_lines_only() {
        let patch = "+++ b/docs/a.md\n+text\n+</invoke>\n-</content>\n context </invoke>\n";
        let got = markup_leaks(patch);
        assert_eq!(got, vec!["docs/a.md: leaked agent markup `</invoke>`"]);
    }

    #[test]
    fn model_findings_never_refuse_the_pr() {
        let repo = repo_with_change("one\n");
        let prompt = prompt_file(repo.path());
        let result = run_in(
            repo.path(),
            &options(
                prompt,
                "cat >/dev/null; echo 'verdict: HOLD [blocking] bad'",
            ),
        )
        .expect("a HOLD from the model is advisory");
        assert_eq!(result.model.len(), 1);
        assert!(footer(&result).contains("model=1"));
    }

    #[test]
    fn clean_review_records_no_findings() {
        let repo = repo_with_change("one\n");
        let prompt = prompt_file(repo.path());
        let result = run_in(
            repo.path(),
            &options(prompt, "cat >/dev/null; echo 'verdict: APPROVE'"),
        )
        .unwrap();
        assert!(result.model.is_empty() && result.model_skipped.is_none());
    }

    #[test]
    fn missing_prompt_fails_closed() {
        let repo = repo_with_change("one\n");
        let missing = repo.path().join("absent.txt");
        let err = run_in(repo.path(), &options(missing, "true")).unwrap_err();
        assert!(err.contains("prompt is unavailable"), "{err}");
    }

    #[test]
    fn agent_timeout_and_crash_are_skips_not_failures() {
        let repo = repo_with_change("one\n");
        let prompt = prompt_file(repo.path());
        let mut slow = options(prompt.clone(), "sleep 30");
        slow.timeout_secs = 1;
        let timed_out = run_in(repo.path(), &slow).unwrap();
        assert!(timed_out.model_skipped.unwrap().contains("timed out"));
        let crashed = run_in(repo.path(), &options(prompt, "cat >/dev/null; exit 3")).unwrap();
        assert!(crashed.model_skipped.unwrap().contains("exited"));
    }

    #[test]
    fn large_diff_skips_the_model_but_keeps_deterministic_checks() {
        let mut body = "x\n".repeat(MODEL_PASS_MAX_LINES + 1);
        body.push_str("</invoke>\n");
        let repo = repo_with_change(&body);
        let prompt = prompt_file(repo.path());
        // The agent would fail the test by leaving a marker file if it ran.
        let marker = repo.path().join("agent-ran");
        let agent = format!("touch {}", marker.display());
        let result = run_in(repo.path(), &options(prompt, &agent)).unwrap();
        assert!(!marker.exists(), "the model pass must not run");
        assert!(result.model_skipped.unwrap().contains("over the 400-line"));
        assert_eq!(result.deterministic.len(), 1);
    }

    #[test]
    fn footer_records_findings_without_markup_injection() {
        let result = PreReviewResult {
            head: "abc".into(),
            provider: "claude".into(),
            lines: 5,
            deterministic: vec![],
            model: vec!["HOLD <script> `x`".into()],
            model_skipped: None,
        };
        let text = footer(&result);
        assert!(text.starts_with("<!-- shipyard pre-review: head=abc lines=5"));
        assert!(text.contains("&lt;script>") && !text.contains("`x`"));
    }
}
