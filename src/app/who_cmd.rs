//! `shipyard who --pr N`: attribute a pull request's queue and merge events to
//! the host and agent session that caused them. See [`crate::who`].

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::CliFailure;
use crate::capacity::parse_host_classes;
use crate::config::LoadedConfig;
use crate::identity::RuntimeMode;
use crate::landability::gate;
use crate::output::write_json_envelope;
use crate::paths::RuntimePaths;
use crate::who::{
    Attribution, LedgerEntry, TIMELINE_QUERY, attribute, parse_ledgers_with_receipts,
    timeline_events,
};

/// Each GitHub read may take this long.
const GITHUB_READ_TIMEOUT: Duration = Duration::from_mins(1);
/// Each host's ledgers must arrive within this.
const HOST_READ_TIMEOUT_SECS: u64 = 20;
/// Separates the ledgers in a host's answer.
const MARK: &str = "@@shipyard-who-ledger ";
/// The marker name that closes a complete answer.
const END: &str = "end";

/// What the caller asked for.
pub(super) struct WhoArgs {
    pub pr: u64,
    pub repo: Option<String>,
    pub json: bool,
}

/// One host's read.
struct HostRead {
    class: String,
    result: Result<HostLedgers, String>,
}

pub(super) struct HostLedgers {
    pub(super) arms: String,
    pub(super) removals: String,
    pub(super) steward: String,
}

/// The shell that prints the ledgers on a host, each after a marker line,
/// then an end marker. Each path is the one its guard writes:
/// `$SHIPYARD_QUEUE_ARMS_LOG` (`scripts/ghapp_queue_arm_guard.py`) and
/// `$GHAPP_QUEUE_REMOVAL_LOG` (`scripts/ghapp_queue_removal_guard.py`) when
/// set and non-empty, else `${XDG_STATE_HOME:-$HOME/.local/state}/shipyard/`.
/// With a `steward_state` stem, the merge steward's own ledger follows (its
/// confirmed-dequeue receipts); a host without one contributes nothing.
/// An answer without every marker is an error, never an empty ledger.
fn read_script(steward_state: Option<&str>) -> String {
    let steward = steward_state.map_or_else(String::new, |state| {
        format!(
            "printf '{MARK}%s\\n' merge-steward; \
             case $(uname -s) in \
               Darwin) s=\"$HOME/Library/Application Support/{state}\" ;; \
               Linux) s=\"${{XDG_STATE_HOME:-$HOME/.local/state}}/{state}\" ;; \
               *) s= ;; \
             esac; \
             if [ -n \"$s\" ] && {{ [ -e \"$s/merge-steward.json\" ] || [ -L \"$s/merge-steward.json\" ]; }}; \
             then cat \"$s/merge-steward.json\" || exit 1; fi; "
        )
    });
    format!(
        "d=\"${{XDG_STATE_HOME:-$HOME/.local/state}}/shipyard\"; \
         printf '{MARK}%s\\n' queue-arms; f=\"${{SHIPYARD_QUEUE_ARMS_LOG:-$d/queue-arms.jsonl}}\"; \
         if [ -e \"$f\" ] || [ -L \"$f\" ]; then cat \"$f\" || exit 1; fi; \
         printf '{MARK}%s\\n' queue-removals; f=\"${{GHAPP_QUEUE_REMOVAL_LOG:-$d/queue-removals.jsonl}}\"; \
         if [ -e \"$f\" ] || [ -L \"$f\" ]; then cat \"$f\" || exit 1; fi; \
         {steward}printf '{MARK}%s\\n' {END}"
    )
}

fn split_ledgers(text: &str) -> Result<HostLedgers, String> {
    let mut arms = None;
    let mut removals = None;
    let mut steward = None;
    let mut ended = false;
    let mut current: Option<&mut Option<String>> = None;
    for line in text.lines() {
        if let Some(name) = line.strip_prefix(MARK) {
            ended = name.trim() == END;
            current = match name.trim() {
                "queue-arms" => Some(&mut arms),
                "queue-removals" => Some(&mut removals),
                "merge-steward" => Some(&mut steward),
                _ => None,
            };
            if let Some(slot) = current.as_deref_mut() {
                *slot = Some(String::new());
            }
            continue;
        }
        if let Some(Some(buffer)) = current.as_deref_mut() {
            buffer.push_str(line);
            buffer.push('\n');
        }
    }
    match (arms, removals, ended) {
        (Some(arms), Some(removals), true) => Ok(HostLedgers {
            arms,
            removals,
            steward: steward.unwrap_or_default(),
        }),
        _ => Err("the host answered without both ledgers and the end marker".to_owned()),
    }
}

fn ssh_binary() -> std::path::PathBuf {
    ["/usr/bin/ssh", "/bin/ssh"]
        .into_iter()
        .map(std::path::PathBuf::from)
        .find(|path| path.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from("ssh"))
}

fn read_host(class: String, ssh: Option<&str>, mode: RuntimeMode) -> HostRead {
    let label = format!("ledger read on host class {class}");
    let state = crate::identity::ProductIdentity::for_mode(mode).state_stem;
    HostRead {
        result: read_ledgers(ssh, &label, Some(state)),
        class,
    }
}

/// Read a host's queue-arms and queue-removals ledgers (and, given a
/// `steward_state` stem, the merge steward's): over `ssh` (`BatchMode`, 8 s
/// connect, 20 s in all) when given, else on this host. Shared with the merge
/// steward's defect-fix removal read, which passes no stem.
pub(super) fn read_ledgers(
    ssh: Option<&str>,
    label: &str,
    steward_state: Option<&str>,
) -> Result<HostLedgers, String> {
    let mut command = if let Some(host) = ssh {
        let mut command = Command::new(ssh_binary());
        command
            .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=8"])
            .arg(host)
            .arg(read_script(steward_state));
        command
    } else {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", &read_script(steward_state)]);
        command
    };
    command.stdin(Stdio::null());
    let deadline = Instant::now() + Duration::from_secs(HOST_READ_TIMEOUT_SECS);
    crate::process::run_output_until(&mut command, deadline, label)
        .map_err(|error| error.to_string())
        .and_then(|output| {
            if output.status.success() {
                split_ledgers(&String::from_utf8_lossy(&output.stdout))
            } else {
                Err(format!(
                    "exited {}: {}",
                    output.status.code().unwrap_or(-1),
                    String::from_utf8_lossy(&output.stderr).trim()
                ))
            }
        })
}

/// Run `shipyard who`.
pub(super) fn who_command<W: Write>(
    mode: RuntimeMode,
    cwd: &Path,
    runtime_paths: &RuntimePaths,
    args: WhoArgs,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let started = Instant::now();
    let config = LoadedConfig::load_from_cwd(mode, cwd)
        .map_err(|error| CliFailure::new(2, format!("config error: {error}")))?;
    let repo = args
        .repo
        .filter(|value| !value.trim().is_empty())
        .or_else(|| gate::resolve_repo(&config, cwd))
        .ok_or_else(|| CliFailure::new(2, "No repo detected. Pass --repo OWNER/REPO."))?;
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| CliFailure::new(2, format!("invalid repository {repo:?}")))?;
    // Hosts are machine policy, as for fleet-update: never a repository's.
    let machine = LoadedConfig::load_machine_global_from_dir(runtime_paths.global_dir.clone())
        .map_err(|error| CliFailure::new(2, format!("config error: {error}")))?;
    let mut hosts: Vec<(String, Option<String>)> = parse_host_classes(&machine.data)
        .map_err(|error| CliFailure::new(2, error))?
        .into_iter()
        .map(|class| (class.class, class.ssh))
        .collect();
    if !hosts.iter().any(|(_, ssh)| ssh.is_none()) {
        hosts.push(("local".to_owned(), None));
    }
    let readers: Vec<_> = hosts
        .into_iter()
        .map(|(class, ssh)| std::thread::spawn(move || read_host(class, ssh.as_deref(), mode)))
        .collect();

    let actions = crate::cloud::GitHubActions::from_loaded_config(cwd, &config);
    let timeline = actions
        .run_gh_with_timeout(
            &[
                "api".to_owned(),
                "graphql".to_owned(),
                "-f".to_owned(),
                format!("query={TIMELINE_QUERY}"),
                "-F".to_owned(),
                format!("owner={owner}"),
                "-F".to_owned(),
                format!("name={name}"),
                "-F".to_owned(),
                format!("number={}", args.pr),
            ],
            GITHUB_READ_TIMEOUT,
        )
        .map_err(|error| CliFailure::new(1, format!("timeline read failed: {error}")))?;
    let timeline: Value = serde_json::from_str(&timeline)
        .map_err(|error| CliFailure::new(1, format!("timeline answer is not JSON: {error}")))?;
    let events = timeline_events(&timeline).map_err(|error| CliFailure::new(1, error))?;

    let ledgers = collect(readers)?;
    let found = attribute(&repo, args.pr, &events, &ledgers.entries);
    let elapsed = started.elapsed();
    let report = Report {
        repo: &repo,
        pr: args.pr,
        found: &found,
        ledgers: &ledgers,
        elapsed,
    };
    if args.json {
        render_json(&report, stdout)
    } else {
        render_text(&report, stdout)
    }
}

/// Every host's ledgers, merged.
struct Ledgers {
    entries: Vec<LedgerEntry>,
    read_hosts: Vec<String>,
    unreachable: BTreeMap<String, String>,
    skipped: usize,
}

fn collect(readers: Vec<std::thread::JoinHandle<HostRead>>) -> Result<Ledgers, CliFailure> {
    let mut ledgers = Ledgers {
        entries: Vec::new(),
        read_hosts: Vec::new(),
        unreachable: BTreeMap::new(),
        skipped: 0,
    };
    for reader in readers {
        let read = reader
            .join()
            .map_err(|_| CliFailure::new(1, "a host reader panicked"))?;
        match read.result {
            Ok(HostLedgers {
                arms,
                removals,
                steward,
            }) => {
                let (found, bad) =
                    parse_ledgers_with_receipts(&read.class, &arms, &removals, &steward);
                ledgers.entries.extend(found);
                ledgers.skipped += bad;
                ledgers.read_hosts.push(read.class);
            }
            Err(error) => {
                ledgers.unreachable.insert(read.class, error);
            }
        }
    }
    Ok(ledgers)
}

struct Report<'a> {
    repo: &'a str,
    pr: u64,
    found: &'a [Attribution],
    ledgers: &'a Ledgers,
    elapsed: Duration,
}

fn render_json<W: Write>(report: &Report<'_>, stdout: &mut W) -> Result<ExitCode, CliFailure> {
    let (repo, found, ledgers, elapsed) =
        (report.repo, report.found, report.ledgers, report.elapsed);
    let (read_hosts, unreachable, skipped) =
        (&ledgers.read_hosts, &ledgers.unreachable, ledgers.skipped);
    let args_pr = report.pr;

    {
        let mut data = BTreeMap::new();
        data.insert("repo".to_owned(), serde_json::json!(repo));
        data.insert("pr".to_owned(), serde_json::json!(args_pr));
        data.insert(
            "events".to_owned(),
            serde_json::json!(
                found
                    .iter()
                    .map(|row| serde_json::json!({
                        "event": row.event,
                        "who": row.who(),
                        "entry": row.entry,
                        "head_match": row.head_match,
                    }))
                    .collect::<Vec<_>>()
            ),
        );
        data.insert("hosts_read".to_owned(), serde_json::json!(read_hosts));
        data.insert(
            "hosts_unreachable".to_owned(),
            serde_json::json!(unreachable),
        );
        data.insert(
            "malformed_ledger_lines".to_owned(),
            serde_json::json!(skipped),
        );
        data.insert(
            "time_to_answer_ms".to_owned(),
            serde_json::json!(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)),
        );
        write_json_envelope(stdout, "who", data)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    Ok(ExitCode::SUCCESS)
}

fn render_text<W: Write>(report: &Report<'_>, stdout: &mut W) -> Result<ExitCode, CliFailure> {
    let (repo, found, ledgers, elapsed) =
        (report.repo, report.found, report.ledgers, report.elapsed);
    let (read_hosts, unreachable, skipped) =
        (&ledgers.read_hosts, &ledgers.unreachable, ledgers.skipped);
    let io = |error: std::io::Error| CliFailure::new(1, error.to_string());
    writeln!(stdout, "{repo}#{}", report.pr).map_err(io)?;
    if found.is_empty() {
        writeln!(stdout, "  no queue or merge events on the timeline").map_err(io)?;
    }
    for row in found {
        let head = row
            .event
            .head
            .as_deref()
            .map_or("?", |head| head.get(..12).unwrap_or(head));
        let detail = row.entry.as_ref().map_or_else(
            || "no ledger entry on any host read".to_owned(),
            |entry| {
                format!(
                    "ledger {} {}{}",
                    entry.at.format("%H:%M:%SZ"),
                    entry.verdict,
                    match row.head_match {
                        Some(false) => ", HEAD DIFFERS",
                        None => ", head unverified",
                        Some(true) => "",
                    }
                )
            },
        );
        writeln!(
            stdout,
            "  {} {:<27} head {head}  {}  ({detail})",
            row.event.at.format("%Y-%m-%dT%H:%M:%SZ"),
            row.event.kind,
            row.who()
        )
        .map_err(io)?;
    }
    writeln!(stdout, "hosts read: {}", read_hosts.join(", ")).map_err(io)?;
    for (class, error) in unreachable {
        writeln!(stdout, "host unreachable: {class}: {error}").map_err(io)?;
    }
    if skipped > 0 {
        writeln!(stdout, "malformed ledger lines skipped: {skipped}").map_err(io)?;
    }
    writeln!(stdout, "answered in {:.1}s", elapsed.as_secs_f64()).map_err(io)?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::{END, MARK, read_script, split_ledgers};

    #[test]
    fn a_hosts_answer_splits_into_its_ledgers() {
        let text = format!(
            "{MARK}queue-arms\n{{\"a\":1}}\n{{\"a\":2}}\n{MARK}queue-removals\n{MARK}merge-steward\n{{\"doomed_dequeues\":{{}}}}\n{MARK}{END}\n"
        );
        let ledgers = split_ledgers(&text).expect("split");
        assert_eq!(ledgers.arms.lines().count(), 2);
        assert!(ledgers.removals.is_empty());
        assert_eq!(ledgers.steward.trim(), r#"{"doomed_dequeues":{}}"#);
        assert!(
            split_ledgers("{\"a\":1}\n").is_err(),
            "no markers is not two empty ledgers"
        );
        // A cut-off answer (no end marker) is an error, not an empty or
        // partial removals ledger.
        let cut = format!("{MARK}queue-arms\n{MARK}queue-removals\n{{\"a\":1}}\n");
        assert!(split_ledgers(&cut).is_err());
    }

    #[test]
    fn the_read_script_reads_both_ledgers_from_the_guards_state_dir() {
        // The script runs on remote hosts; its execution is proven live, and
        // here its text is pinned to the paths queue-arm-guard writes.
        let script = read_script(Some("shipyard"));
        assert!(script.contains("${XDG_STATE_HOME:-$HOME/.local/state}/shipyard"));
        assert!(script.contains("${SHIPYARD_QUEUE_ARMS_LOG:-$d/queue-arms.jsonl}"));
        assert!(script.contains("${GHAPP_QUEUE_REMOVAL_LOG:-$d/queue-removals.jsonl}"));
        assert!(script.contains(&format!("printf '{MARK}%s\\n' {END}")));
        assert!(script.contains("cat \"$f\""));
        assert!(script.contains("cat \"$s/merge-steward.json\""));
        assert!(
            !read_script(None).contains("merge-steward"),
            "the steward's read asks for no steward ledger"
        );
    }

    /// The script itself, run by a POSIX shell as the remote login shell
    /// runs it: it honours each guard's log variable and prints every
    /// marker. A missing file is an empty ledger.
    #[cfg(unix)]
    #[test]
    fn the_read_script_honours_the_guards_log_variables() {
        let temp = tempfile::tempdir().expect("temp");
        let removals = temp.path().join("custom-removals.jsonl");
        std::fs::write(&removals, "{\"r\":1}\n").expect("removals");
        let script = temp.path().join("read-ledgers");
        crate::test_support::write_executable_script(
            &script,
            &format!("#!/bin/sh\n{}\n", read_script(Some("shipyard"))),
        );
        let output = std::process::Command::new(&script)
            .env("HOME", temp.path())
            .env("XDG_STATE_HOME", temp.path().join("state"))
            .env("GHAPP_QUEUE_REMOVAL_LOG", &removals)
            .env_remove("SHIPYARD_QUEUE_ARMS_LOG")
            .output()
            .expect("sh");
        assert!(output.status.success());
        let ledgers =
            split_ledgers(&String::from_utf8_lossy(&output.stdout)).expect("every marker");
        assert!(ledgers.arms.is_empty(), "no arms ledger is an empty one");
        assert_eq!(ledgers.removals, "{\"r\":1}\n");
        assert!(
            ledgers.steward.is_empty(),
            "no steward ledger is an empty one"
        );
    }
    /// On Linux the steward's ledger lives under `${XDG_STATE_HOME:-$HOME/.local/state}`;
    /// a fake `uname` makes the script take its Linux branch on any host.
    #[cfg(unix)]
    #[test]
    fn the_linux_steward_ledger_follows_xdg_state_home() {
        let temp = tempfile::tempdir().expect("temp");
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).expect("bin");
        crate::test_support::write_executable_script(&bin.join("uname"), "#!/bin/sh\necho Linux\n");
        let custom = temp.path().join("custom-state");
        std::fs::create_dir_all(custom.join("shipyard")).expect("state dir");
        std::fs::write(custom.join("shipyard/merge-steward.json"), "{\"x\":1}\n").expect("ledger");
        let script = temp.path().join("read-ledgers");
        crate::test_support::write_executable_script(
            &script,
            &format!("#!/bin/sh\n{}\n", read_script(Some("shipyard"))),
        );
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let output = std::process::Command::new(&script)
            .env("HOME", temp.path())
            .env("PATH", path)
            .env("XDG_STATE_HOME", &custom)
            .env_remove("GHAPP_QUEUE_REMOVAL_LOG")
            .env_remove("SHIPYARD_QUEUE_ARMS_LOG")
            .output()
            .expect("sh");
        assert!(output.status.success());
        let ledgers =
            split_ledgers(&String::from_utf8_lossy(&output.stdout)).expect("every marker");
        assert_eq!(ledgers.steward, "{\"x\":1}\n");
    }

    #[cfg(unix)]
    #[test]
    fn present_unreadable_ledger_paths_never_return_complete_empty_answers() {
        let temp = tempfile::tempdir().expect("temp");
        let directory = temp.path().join("directory");
        std::fs::create_dir(&directory).expect("directory");
        let dangling = temp.path().join("dangling");
        std::os::unix::fs::symlink(temp.path().join("absent"), &dangling).expect("symlink");
        let script = temp.path().join("read-ledgers");
        crate::test_support::write_executable_script(
            &script,
            &format!("#!/bin/sh\n{}\n", read_script(Some("shipyard"))),
        );
        for path in [&directory, &dangling] {
            for variable in ["GHAPP_QUEUE_REMOVAL_LOG", "SHIPYARD_QUEUE_ARMS_LOG"] {
                let output = std::process::Command::new(&script)
                    .env("HOME", temp.path())
                    .env("XDG_STATE_HOME", temp.path().join("state"))
                    .env_remove("GHAPP_QUEUE_REMOVAL_LOG")
                    .env_remove("SHIPYARD_QUEUE_ARMS_LOG")
                    .env(variable, path)
                    .output()
                    .expect("script");
                assert!(!output.status.success(), "{variable}: {}", path.display());
                assert!(split_ledgers(&String::from_utf8_lossy(&output.stdout)).is_err());
            }
        }
    }
}
