//! Low-level OS process custody shared by daemon execution runtimes.
//!
//! This module deliberately owns no scheduler state, receipts, namespaces, or
//! lifecycle policy. Callers must prove their own typed authority before using
//! these primitives.

#[cfg(unix)]
use std::collections::BTreeMap;
#[cfg(unix)]
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Child, Command, Stdio};
#[cfg(unix)]
use std::thread;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

#[cfg(unix)]
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};

use wait_timeout::ChildExt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProcessLiveness {
    #[cfg_attr(
        windows,
        expect(
            dead_code,
            reason = "Windows process custody refuses before live observation"
        )
    )]
    Alive,
    Dead,
    Unknown,
}

/// Inventory worker processes associated with an exact job and checkout.
///
/// A missing receipt is not by itself proof that a worker tree is gone. This
/// bounded negative inventory is the final fence used before releasing a
/// receiptless cancellation whose external effect is already authenticated.
#[cfg(unix)]
pub(crate) fn related_process_inventory(job_id: &str, cwd: &Path) -> io::Result<Vec<String>> {
    related_process_inventory_since(job_id, cwd, None)
}

/// Inventory a checkout for one job, ignoring cwd-only processes that clearly
/// started before the job. A command line containing the job id always wins,
/// and so does any `shipyard` process: a command can run for a while before it
/// starts the job that it then carries out itself.
#[cfg(unix)]
pub(crate) fn related_process_inventory_since(
    job_id: &str,
    cwd: &Path,
    job_started_at: Option<DateTime<Utc>>,
) -> io::Result<Vec<String>> {
    let ps = Command::new("/bin/ps")
        .args(["-ww", "-axo", "pid=,ppid=,command="])
        .output()?;
    if !ps.status.success() {
        return Err(io::Error::other("process inventory ps failed"));
    }
    let (commands, mut related) =
        inventory_process_commands(job_id, &String::from_utf8_lossy(&ps.stdout));
    let lsof_path = ["/usr/sbin/lsof", "/usr/bin/lsof"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "lsof executable not found"))?;
    let lsof = Command::new(lsof_path)
        .args(["-a", "-d", "cwd", "-Fn"])
        .output()?;
    if !lsof.status.success() {
        return Err(io::Error::other("process cwd inventory lsof failed"));
    }
    let canonical = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if !canonical.is_absolute() {
        return Err(io::Error::other("durable worker cwd is not absolute"));
    }
    let canonical_text = canonical.to_string_lossy();
    let current_pid = std::process::id().to_string();
    let mut pid = None::<String>;
    for line in String::from_utf8_lossy(&lsof.stdout).lines() {
        if let Some(value) = line.strip_prefix('p') {
            pid = Some(value.to_owned());
        } else if let Some(value) = line.strip_prefix('n') {
            let path = Path::new(value);
            let deleted_or_descendant =
                value
                    .strip_prefix(canonical_text.as_ref())
                    .is_some_and(|suffix| {
                        suffix.is_empty() || suffix.starts_with('/') || suffix.starts_with(' ')
                    });
            if (path == canonical || path.starts_with(&canonical) || deleted_or_descendant)
                && pid.as_deref() != Some(current_pid.as_str())
            {
                if job_started_at.is_none() {
                    related.push(format!("pid={} cwd={value}", pid.as_deref().unwrap_or("?")));
                    continue;
                }
                let Some(pid_text) = pid.as_deref() else {
                    continue;
                };
                let pid_number = pid_text.parse::<u32>().ok();
                let command = pid_number
                    .and_then(|number| commands.get(&number))
                    .map_or("", String::as_str);
                let process_started = if job_started_at.is_some() && !command.contains(job_id) {
                    pid_number.and_then(process_started_at)
                } else {
                    None
                };
                if cwd_process_is_related_to_job(job_id, command, job_started_at, process_started) {
                    related.push(format!("pid={pid_text} cwd={value}"));
                }
            }
        }
    }
    related.sort();
    related.dedup();
    Ok(related)
}

#[cfg(unix)]
fn inventory_process_commands(job_id: &str, output: &str) -> (BTreeMap<u32, String>, Vec<String>) {
    let mut commands = BTreeMap::new();
    let mut related = Vec::new();
    for line in output.lines() {
        let mut fields = line.split_whitespace();
        let Some(pid) = fields.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        let _ppid = fields.next();
        let command = fields.collect::<Vec<_>>().join(" ");
        if command.contains(job_id) {
            related.push(line.trim().to_owned());
        }
        commands.insert(pid, command);
    }
    (commands, related)
}

#[cfg(unix)]
fn cwd_process_is_related_to_job(
    job_id: &str,
    command: &str,
    job_started_at: Option<DateTime<Utc>>,
    process_started_at: Option<DateTime<Utc>>,
) -> bool {
    let command = command.trim_start();
    let is_shipyard = command == "shipyard"
        || command.starts_with("shipyard ")
        || command.match_indices("/shipyard").any(|(index, _)| {
            command[index + "/shipyard".len()..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace)
        });
    if is_shipyard || command.contains(job_id) {
        return true;
    }
    let Some(job_started_at) = job_started_at else {
        return true;
    };
    process_started_at
        .is_none_or(|started| started >= job_started_at - chrono::Duration::seconds(2))
}

#[cfg(unix)]
fn process_started_at(pid: u32) -> Option<DateTime<Utc>> {
    let identity = process_start_identity(pid).ok()??;
    let text = std::str::from_utf8(&identity).ok()?.trim();
    let local = NaiveDateTime::parse_from_str(text, "%a %b %e %H:%M:%S %Y").ok()?;
    Local
        .from_local_datetime(&local)
        .single()
        .map(|time| time.with_timezone(&Utc))
}

#[cfg(not(unix))]
pub(crate) fn related_process_inventory(_job_id: &str, _cwd: &Path) -> io::Result<Vec<String>> {
    Err(io::Error::other(
        "receiptless orphan process inventory is unsupported on this platform",
    ))
}

#[cfg(not(unix))]
pub(crate) fn related_process_inventory_since(
    _job_id: &str,
    _cwd: &Path,
    _job_started_at: Option<chrono::DateTime<chrono::Utc>>,
) -> io::Result<Vec<String>> {
    Err(io::Error::other(
        "receiptless orphan process inventory is unsupported on this platform",
    ))
}

/// Capture the platform start identity for an exact live process.
#[cfg(unix)]
pub(crate) fn process_start_identity(pid: u32) -> io::Result<Option<Vec<u8>>> {
    let output = Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .stdin(Stdio::null())
        .output()?;
    let value = String::from_utf8_lossy(&output.stdout)
        .trim()
        .as_bytes()
        .to_vec();
    if output.status.success() && !value.is_empty() {
        Ok(Some(value))
    } else if !output.status.success() && output.stderr.is_empty() {
        Ok(None)
    } else {
        Err(io::Error::other("process OS start identity is unavailable"))
    }
}

pub(crate) fn terminate_child_tree(child: &mut Child) -> io::Result<bool> {
    if child.try_wait()?.is_some() {
        #[cfg(unix)]
        return verify_exited_worker_group_dead(child.id());
        #[cfg(windows)]
        return Ok(false);
    }
    #[cfg_attr(
        windows,
        expect(
            unused_variables,
            reason = "Windows taskkill confirms the tree without exposing descendant PIDs"
        )
    )]
    let Ok(descendants) = signal_process_tree(child.id()) else {
        return Ok(false);
    };
    if child.wait_timeout(Duration::from_secs(5))?.is_some() {
        #[cfg(unix)]
        return Ok(descendants
            .iter()
            .all(|pid| process_id_liveness(*pid) == ProcessLiveness::Dead));
        #[cfg(windows)]
        return Ok(true);
    }
    let _ = child.kill();
    let root_dead = child.wait_timeout(Duration::from_secs(1))?.is_some();
    #[cfg(unix)]
    return Ok(root_dead
        && descendants
            .iter()
            .all(|pid| process_id_liveness(*pid) == ProcessLiveness::Dead));
    #[cfg(windows)]
    Ok(root_dead)
}

/// Terminate a detached daemon-owned worker tree by exact root identity.
#[cfg(unix)]
pub(crate) fn terminate_detached_worker_tree(pid: u32) -> io::Result<bool> {
    let descendants = match signal_process_tree(pid) {
        Ok(descendants) => descendants,
        Err(_error) if process_id_liveness(pid) == ProcessLiveness::Dead => Vec::new(),
        Err(error) => return Err(error),
    };
    let group_dead = terminate_process_group(pid)?;
    Ok(group_dead
        && descendants
            .iter()
            .all(|descendant| process_id_liveness(*descendant) == ProcessLiveness::Dead))
}

/// Terminate a daemon-owned process group even when its original leader has
/// already exited. Callers must authenticate the group identity before using
/// this primitive; a live leader with a mismatched birth identity is not safe
/// to signal.
#[cfg(unix)]
pub(crate) fn terminate_process_group(process_group: u32) -> io::Result<bool> {
    let status = Command::new("/bin/kill")
        .args(["-KILL", "--", &format!("-{process_group}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !status.success() && process_group_liveness(process_group)? == ProcessLiveness::Alive {
        return Err(io::Error::other("worker process group could not be killed"));
    }
    wait_for_process_group_death(process_group)
}

/// Observe whether a process group still has any non-zombie members.
#[cfg(unix)]
pub(crate) fn process_group_liveness(process_group: u32) -> io::Result<ProcessLiveness> {
    let output = Command::new("/bin/ps")
        .args(["-axo", "pgid=,stat="])
        .output()?;
    if !output.status.success() {
        return Ok(ProcessLiveness::Unknown);
    }
    let live = String::from_utf8_lossy(&output.stdout).lines().any(|line| {
        let mut fields = line.split_whitespace();
        fields.next().and_then(|value| value.parse::<u32>().ok()) == Some(process_group)
            && !fields.next().is_some_and(|state| state.starts_with('Z'))
    });
    Ok(if live {
        ProcessLiveness::Alive
    } else {
        ProcessLiveness::Dead
    })
}

fn signal_process_tree(pid: u32) -> io::Result<Vec<u32>> {
    #[cfg(unix)]
    {
        let stopped = Command::new("/bin/kill")
            .args(["-STOP", "--", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !stopped.success() {
            return Err(io::Error::other("worker root could not be stopped"));
        }
        let descendants = descendant_processes(pid)?;
        for descendant in descendants.iter().rev() {
            let _ = Command::new("/bin/kill")
                .args(["-KILL", "--", &descendant.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let status = Command::new("/bin/kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !status?.success() {
            return Err(io::Error::other("worker process group could not be killed"));
        }
        Ok(descendants)
    }
    #[cfg(windows)]
    {
        let status = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(io::Error::other("worker process tree could not be killed"));
        }
        Ok(Vec::new())
    }
}

#[cfg(unix)]
fn verify_exited_worker_group_dead(process_group: u32) -> io::Result<bool> {
    terminate_process_group(process_group)
}

#[cfg(unix)]
fn wait_for_process_group_death(process_group: u32) -> io::Result<bool> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        if process_group_liveness(process_group)? == ProcessLiveness::Dead {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn descendant_processes(root: u32) -> io::Result<Vec<u32>> {
    let output = Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid="])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("process-tree observation failed"));
    }
    let relations = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((
                fields.next()?.parse::<u32>().ok()?,
                fields.next()?.parse::<u32>().ok()?,
            ))
        })
        .collect::<Vec<_>>();
    let mut descendants = Vec::new();
    let mut parents = vec![root];
    while let Some(parent) = parents.pop() {
        for &(pid, observed_parent) in &relations {
            if observed_parent == parent && !descendants.contains(&pid) {
                descendants.push(pid);
                parents.push(pid);
            }
        }
    }
    Ok(descendants)
}

/// Prove that `candidate` is currently in the exact owner's descendant tree.
///
/// Queue-hold verification runs in a short-lived child of the process that
/// owns the inherited lock descriptor. A fresh process with copied arguments
/// is not authority unless it is also in that live process tree.
#[cfg(unix)]
pub(crate) fn process_is_descendant(root: u32, candidate: u32) -> io::Result<bool> {
    descendant_processes(root).map(|descendants| descendants.contains(&candidate))
}

#[cfg(unix)]
pub(crate) fn process_id_liveness(pid: u32) -> ProcessLiveness {
    let Ok(output) = Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "stat="])
        .output()
    else {
        return ProcessLiveness::Unknown;
    };
    if output.status.success() {
        let state = String::from_utf8_lossy(&output.stdout);
        if state.trim_start().starts_with('Z') || state.trim().is_empty() {
            ProcessLiveness::Dead
        } else {
            ProcessLiveness::Alive
        }
    } else if output.stderr.is_empty() {
        ProcessLiveness::Dead
    } else {
        ProcessLiveness::Unknown
    }
}

/// Windows custody does not yet expose a PID birth-identity probe. Returning
/// `Unknown` keeps durable reconciliation fail-closed instead of treating a
/// possibly reused PID as either live or dead.
#[cfg(windows)]
pub(crate) fn process_id_liveness(_pid: u32) -> ProcessLiveness {
    ProcessLiveness::Unknown
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn pid_liveness_without_birth_identity_is_unknown() {
        assert_eq!(
            process_id_liveness(std::process::id()),
            ProcessLiveness::Unknown
        );
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;

    #[test]
    fn command_inventory_finds_job_processes_without_a_checkout_match() {
        let output = " 101  1 /outside/validator --job=job-42
 102  1 shipyard execution-worker job-42
 103  1 shipyard execution-worker job-43
 104  1 /outside/validator";
        let (_, related) = inventory_process_commands("job-42", output);
        assert_eq!(
            related,
            [
                "101  1 /outside/validator --job=job-42",
                "102  1 shipyard execution-worker job-42",
            ]
        );
        assert!(inventory_process_commands("job-42", "").1.is_empty());
    }

    #[test]
    fn cwd_process_cutoff_has_job_id_and_unreadable_start_controls() {
        let job_started_at = Utc::now();
        // Negative control: an old cwd-only process is not related to this job.
        assert!(!cwd_process_is_related_to_job(
            "job-42",
            "editor",
            Some(job_started_at),
            Some(job_started_at - chrono::Duration::seconds(3)),
        ));
        assert!(cwd_process_is_related_to_job(
            "job-42",
            "editor --job-42",
            Some(job_started_at),
            Some(job_started_at - chrono::Duration::seconds(3)),
        ));
        assert!(cwd_process_is_related_to_job(
            "job-42",
            "editor",
            Some(job_started_at),
            None,
        ));
        assert!(cwd_process_is_related_to_job(
            "job-42",
            "editor",
            Some(job_started_at),
            Some(job_started_at - chrono::Duration::seconds(1)),
        ));
        for (command, related) in [
            ("/usr/local/bin/shipyard ship --foreground", true),
            ("/Users/Shared/Build Tools/shipyard ship --foreground", true),
            ("/opt/shipyard-tools/bin/shipyard ship --foreground", true),
            ("shipyard run", true),
            ("vim shipyard", false),
            ("/bin/zsh -l", false),
        ] {
            assert_eq!(
                cwd_process_is_related_to_job(
                    "job-42",
                    command,
                    Some(job_started_at),
                    Some(job_started_at - chrono::Duration::hours(1)),
                ),
                related,
                "{command}"
            );
        }
    }
}
