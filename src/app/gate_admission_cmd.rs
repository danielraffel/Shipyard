//! Opt-in admission and failure classification for remote gate hosts.
#![allow(
    clippy::struct_field_names,
    clippy::cast_precision_loss,
    clippy::suspicious_open_options,
    clippy::too_many_arguments,
    clippy::needless_pass_by_value
)]
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use toml::Value as TomlValue;
use wait_timeout::ChildExt;

use super::CliFailure;
use crate::config::LoadedConfig;
use crate::output::write_json_envelope;

#[derive(Clone, Debug)]
struct HostPolicy {
    name: String,
    max_concurrent: u32,
    refuses_compiles: bool,
    repos: Vec<String>,
    max_load: Option<f64>,
    load5: Option<f64>,
    tartci_host: Option<String>,
    gate_cores: u32,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct Slot {
    slot_id: String,
    pid: u32,
    repo: String,
    lane: String,
    created_at: u64,
}

static SLOT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn policy(config: &LoadedConfig) -> Result<(bool, Vec<HostPolicy>), String> {
    let Some(section) = config.data.get("gate_admission") else {
        return Ok((false, Vec::new()));
    };
    let table = section.as_table().ok_or("gate_admission must be a table")?;
    let enabled = table
        .get("enabled")
        .and_then(TomlValue::as_bool)
        .unwrap_or(false);
    let Some(hosts) = table.get("hosts") else {
        return Ok((enabled, Vec::new()));
    };
    let mut out = Vec::new();
    if let Some(map) = hosts.as_table() {
        for (name, value) in map {
            out.push(parse_host(name, value)?);
        }
    } else if let Some(items) = hosts.as_array() {
        for value in items {
            let table = value
                .as_table()
                .ok_or("gate_admission.hosts entries must be tables")?;
            let name = table
                .get("name")
                .and_then(TomlValue::as_str)
                .ok_or("gate_admission host needs name")?;
            out.push(parse_host(name, value)?);
        }
    } else {
        return Err("gate_admission.hosts must be a table or array".into());
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((enabled, out))
}

fn parse_host(name: &str, value: &TomlValue) -> Result<HostPolicy, String> {
    let t = value
        .as_table()
        .ok_or_else(|| format!("gate_admission.hosts.{name} must be a table"))?;
    let max_concurrent = t
        .get("max_concurrent")
        .and_then(TomlValue::as_integer)
        .unwrap_or(1);
    if max_concurrent < 1 {
        return Err(format!(
            "gate_admission host {name} max_concurrent must be positive"
        ));
    }
    let repos = t
        .get("repos")
        .and_then(TomlValue::as_array)
        .map(|a| {
            a.iter()
                .filter_map(TomlValue::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let gate_cores = t
        .get("gate_cores")
        .and_then(TomlValue::as_integer)
        .unwrap_or(7);
    if gate_cores < 1 {
        return Err(format!("host {name} gate_cores must be positive"));
    }
    let gate_cores = u32::try_from(gate_cores)
        .map_err(|_| format!("host {name} gate_cores must be positive"))?;
    Ok(HostPolicy {
        name: name.to_owned(),
        max_concurrent: u32::try_from(max_concurrent)
            .map_err(|_| format!("host {name} max_concurrent is too large"))?,
        refuses_compiles: t
            .get("refuses_compiles")
            .and_then(TomlValue::as_bool)
            .unwrap_or(false),
        repos,
        max_load: t.get("max_load").and_then(TomlValue::as_float).or_else(|| {
            t.get("max_load")
                .and_then(TomlValue::as_integer)
                .map(|v| v as f64)
        }),
        load5: t.get("load5").and_then(TomlValue::as_float).or_else(|| {
            t.get("load5")
                .and_then(TomlValue::as_integer)
                .map(|v| v as f64)
        }),
        tartci_host: t
            .get("tartci_host")
            .and_then(TomlValue::as_str)
            .or_else(|| t.get("tartci").and_then(TomlValue::as_str))
            .map(str::to_owned),
        gate_cores,
    })
}

#[derive(Debug, PartialEq, Eq)]
struct GovernorCapacity {
    leased: u32,
    total: u32,
    asking: u32,
    granted: u32,
}

fn number_after(text: &str, prefix: &str) -> Option<u32> {
    let rest = text.strip_prefix(prefix)?.trim_start();
    rest.split(|c: char| !c.is_ascii_digit())
        .next()
        .filter(|part| !part.is_empty())
        .and_then(|part| part.parse().ok())
}

fn parse_governor_explain(text: &str) -> Result<GovernorCapacity, String> {
    let now = text
        .lines()
        .find_map(|line| line.strip_prefix("now: "))
        .and_then(|line| {
            let mut values = line.split('/');
            let leased = values.next()?.trim().parse().ok()?;
            let total = values.next()?.split_whitespace().next()?.parse().ok()?;
            Some((leased, total))
        })
        .ok_or_else(|| "missing or malformed now cores leased line".to_owned())?;
    let gate = text
        .lines()
        .find_map(|line| line.strip_prefix("a gate VM asking "))
        .and_then(|line| {
            let asking = number_after(line, "")?;
            let granted = line
                .split(" would get ")
                .nth(1)?
                .split_whitespace()
                .next()?
                .parse()
                .ok()?;
            Some((asking, granted))
        })
        .ok_or_else(|| "missing or malformed gate VM capacity line".to_owned())?;
    if gate.0 == 0 || now.1 == 0 || now.0 > now.1 {
        return Err("governor capacity values are invalid".to_owned());
    }
    Ok(GovernorCapacity {
        leased: now.0,
        total: now.1,
        asking: gate.0,
        granted: gate.1,
    })
}

fn tartci_capacity(host: &HostPolicy) -> Result<GovernorCapacity, String> {
    let target = host
        .tartci_host
        .as_deref()
        .ok_or_else(|| "TartCI host is not configured".to_owned())?;
    let mut child = Command::new("ssh")
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=5",
            target,
            "tartci",
            "governor",
            "explain",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("SSH probe failed to start: {error}"))?;
    let status = child
        .wait_timeout(Duration::from_secs(8))
        .map_err(|error| format!("SSH probe wait failed: {error}"))?;
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
        return Err("SSH governor probe timed out".to_owned());
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("SSH probe output failed: {error}"))?;
    if !output.status.success() {
        return Err(format!("SSH governor probe exited {}", output.status));
    }
    let capacity = parse_governor_explain(&String::from_utf8_lossy(&output.stdout))?;
    validate_governor_capacity(host, capacity)
}

fn validate_governor_capacity(
    host: &HostPolicy,
    capacity: GovernorCapacity,
) -> Result<GovernorCapacity, String> {
    if capacity.granted != 0 && capacity.asking != host.gate_cores {
        return Err(format!(
            "governor gate size {} differs from configured {}",
            capacity.asking, host.gate_cores
        ));
    }
    Ok(capacity)
}

fn tartci_slot_cap(
    host: &HostPolicy,
    probe: Result<GovernorCapacity, String>,
) -> Result<(u32, String), String> {
    match probe {
        Ok(capacity) if capacity.granted == 0 => Err(format!(
            "tartci_no_gate_cores now={}/{} asking={} granted=0",
            capacity.leased, capacity.total, capacity.asking
        )),
        Ok(capacity) => {
            let dynamic_cap = capacity.granted / capacity.asking;
            if dynamic_cap == 0 {
                return Err(format!(
                    "tartci_no_gate_cores now={}/{} asking={} granted={}",
                    capacity.leased, capacity.total, capacity.asking, capacity.granted
                ));
            }
            Ok((
                host.max_concurrent.min(dynamic_cap),
                format!(
                    "tartci now={}/{} asking={} granted={}",
                    capacity.leased, capacity.total, capacity.asking, capacity.granted
                ),
            ))
        }
        Err(error) => Ok((
            host.max_concurrent,
            format!("tartci probe fallback to static cap: {error}"),
        )),
    }
}

fn slots_dir(state: &Path) -> PathBuf {
    state.join("gate-admission")
}
fn host_path(state: &Path, host: &str) -> PathBuf {
    slots_dir(state).join(format!("{host}.json"))
}
fn lock_path(state: &Path, host: &str) -> PathBuf {
    slots_dir(state).join(format!("{host}.lock"))
}

fn read_slots(path: &Path) -> Result<Vec<Slot>, String> {
    let mut text = String::new();
    match File::open(path) {
        Ok(mut file) => {
            file.read_to_string(&mut text)
                .map_err(|error| error.to_string())?;
            serde_json::from_str(&text).map_err(|error| error.to_string())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.to_string()),
    }
}
fn pid_alive(pid: u32) -> bool {
    if pid == 0 || pid == u32::MAX {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(raw) = i32::try_from(pid) else {
            return true;
        };
        !matches!(
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), None),
            Err(nix::errno::Errno::ESRCH)
        )
    }
    #[cfg(not(unix))]
    {
        #[cfg(windows)]
        {
            let pid_text = pid.to_string();
            return Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid_text}"), "/NH"])
                .output()
                .map_or(true, |output| {
                    !output.status.success()
                        || String::from_utf8_lossy(&output.stdout)
                            .lines()
                            .any(|line| line.split_whitespace().nth(1) == Some(pid_text.as_str()))
                });
        }
        #[cfg(not(windows))]
        {
            Command::new("ps")
                .args(["-p", &pid.to_string()])
                .status()
                .map_or(true, |status| status.success())
        }
    }
}

fn update_slots(
    state: &Path,
    host: &HostPolicy,
    mut f: impl FnMut(&mut Vec<Slot>) -> Result<(), String>,
) -> Result<Vec<Slot>, String> {
    fs::create_dir_all(slots_dir(state)).map_err(|e| e.to_string())?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path(state, &host.name))
        .map_err(|e| e.to_string())?;
    lock.lock_exclusive().map_err(|e| e.to_string())?;
    let path = host_path(state, &host.name);
    let mut slots = read_slots(&path)?
        .into_iter()
        .filter(pid_slot_alive)
        .collect::<Vec<_>>();
    f(&mut slots)?;
    let temp = path.with_extension("json.tmp");
    fs::write(
        &temp,
        serde_json::to_vec_pretty(&slots).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    fs::rename(temp, path).map_err(|e| e.to_string())?;
    lock.unlock().ok();
    Ok(slots)
}
fn pid_slot_alive(slot: &Slot) -> bool {
    pid_alive(slot.pid)
}

fn new_slot_id(host: &str, owner_pid: u32) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = SLOT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("{host}-{owner_pid}-{}-{now}-{sequence}", std::process::id())
}

pub(super) fn gate_admit_command<W: Write>(
    config: &LoadedConfig,
    state: &Path,
    repo: String,
    lane: String,
    owner_pid: Option<u32>,
    avoid: Vec<String>,
    touches_compiled: bool,
    json_out: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let (enabled, hosts) = policy(config).map_err(|e| CliFailure::new(2, e))?;
    if !enabled {
        return emit(
            stdout,
            json_out,
            "runner.gate-admit",
            json!({"deferred":true,"reasons":["disabled"]}),
        );
    }
    let owner_pid = owner_pid
        .ok_or_else(|| CliFailure::new(2, "gate admission requires --owner-pid"))?;
    if !pid_alive(owner_pid) {
        return Err(CliFailure::new(
            2,
            format!("gate admission owner process {owner_pid} is not alive"),
        ));
    }
    let mut reasons = Vec::new();
    for host in hosts {
        if avoid.iter().any(|h| h == &host.name) {
            reasons.push(format!("{}:avoided", host.name));
            continue;
        }
        if !host.repos.is_empty() && !host.repos.iter().any(|r| r == &repo) {
            reasons.push(format!("{}:repo_ineligible", host.name));
            continue;
        }
        if touches_compiled && host.refuses_compiles {
            reasons.push(format!("{}:refuses_compiles", host.name));
            continue;
        }
        if let (Some(load), Some(max)) = (host.load5, host.max_load)
            && load > 3.0 * max
        {
            reasons.push(format!(
                "{}:over_budget load5={load} max_load={max}",
                host.name
            ));
            continue;
        }
        let (slot_cap, capacity_reason) = if host.tartci_host.is_some() {
            match tartci_slot_cap(&host, tartci_capacity(&host)) {
                Ok(value) => value,
                Err(reason) => {
                    reasons.push(format!("{}:{reason}", host.name));
                    continue;
                }
            }
        } else {
            (host.max_concurrent, "static max_concurrent".to_owned())
        };
        let mut granted = None;
        let result = update_slots(state, &host, |slots| {
            if slots.len() < slot_cap as usize {
                let slot = Slot {
                    slot_id: new_slot_id(&host.name, owner_pid),
                    pid: owner_pid,
                    repo: repo.clone(),
                    lane: lane.clone(),
                    created_at: SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                };
                granted = Some(slot.clone());
                slots.push(slot);
            }
            Ok(())
        })
        .map_err(|e| CliFailure::new(1, e))?;
        if let Some(slot) = granted {
            let release_cmd = format!("shipyard runner gate-release --slot {}", slot.slot_id);
            return emit(
                stdout,
                json_out,
                "runner.gate-admit",
                json!({"host":host.name,"slot_id":slot.slot_id,"release_cmd":release_cmd,"active":result.len(),"reasons":[capacity_reason]}),
            );
        }
        reasons.push(format!("{}:capacity ({capacity_reason})", host.name));
    }
    let no_eligible = reasons.iter().all(|r| {
        r.contains("avoided") || r.contains("repo_ineligible") || r.contains("refuses_compiles")
    });
    let mut object = json!({"deferred":true,"reasons":reasons});
    if no_eligible {
        object["reason"] = json!("no_eligible_host");
    }
    emit(stdout, json_out, "runner.gate-admit", object)
}

pub(super) fn gate_release_command<W: Write>(
    state: &Path,
    slot_id: String,
    json_out: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let dir = slots_dir(state);
    let mut released = false;
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return emit(
                stdout,
                json_out,
                "runner.gate-release",
                json!({"released":false,"slot_id":slot_id}),
            );
        }
        Err(error) => return Err(CliFailure::new(1, error.to_string())),
    };
    for entry in entries {
        let entry = entry.map_err(|error| CliFailure::new(1, error.to_string()))?;
        if !entry.path().extension().is_some_and(|x| x == "json") {
            continue;
        }
        let host = entry
            .path()
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_owned();
        let h = HostPolicy {
            name: host,
            max_concurrent: 1,
            refuses_compiles: false,
            repos: Vec::new(),
            max_load: None,
            load5: None,
            tartci_host: None,
            gate_cores: 7,
        };
        let mut did_release = false;
        update_slots(state, &h, |slots| {
            let before = slots.len();
            slots.retain(|s| s.slot_id != slot_id);
            did_release = before != slots.len();
            Ok(())
        })
        .map_err(|error| CliFailure::new(1, error))?;
        released |= did_release;
    }
    emit(
        stdout,
        json_out,
        "runner.gate-release",
        json!({"released":released,"slot_id":slot_id}),
    )
}

pub(super) fn gate_classify_command<W: Write>(
    log: &Path,
    host: String,
    host_load: Option<f64>,
    max_load: Option<f64>,
    json_out: bool,
    stdout: &mut W,
) -> Result<ExitCode, CliFailure> {
    let text = fs::read_to_string(log).map_err(|e| CliFailure::new(2, e.to_string()))?;
    let (classification, rule) = classify(&text, host_load, max_load);
    emit(
        stdout,
        json_out,
        "runner.gate-classify",
        json!({"classification":classification,"rule":rule,"host":host}),
    )
}

fn classify(
    text: &str,
    host_load: Option<f64>,
    max_load: Option<f64>,
) -> (&'static str, &'static str) {
    let lower = text.to_ascii_lowercase();
    if lower.contains("working tree is dirty") {
        return ("code", "dirty_worktree");
    }
    let timeout = lower.contains("***timeout")
        || lower.contains("timed out")
        || lower.contains("timeout after")
        || lower.contains("timeout expired");
    if timeout
        && host_load
            .zip(max_load)
            .is_some_and(|(load, max)| load > 2.0 * max)
    {
        return ("host_caused", "timeout_over_2x_max_load");
    }
    let missing = [
        "missing sdk",
        "sdk not found",
        "toolchain not found",
        "command not found",
        "no such file or directory",
        "cannot find binary",
    ];
    if missing.iter().any(|needle| lower.contains(needle))
        && has_subsecond_elapsed(&lower)
    {
        return ("code", "missing_toolchain_or_binary");
    }
    if lower.lines().any(|line| {
        let has_ssh = line.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| word == "ssh");
        has_ssh
            && (line.contains("ssh exited rc 255")
                || line.contains("ssh exit status 255")
                || line.contains("ssh session lost")
                || line.contains("ssh connection reset"))
    })
    {
        return ("host_caused", "ssh_session_loss");
    }
    ("code", "unknown")
}

fn has_subsecond_elapsed(text: &str) -> bool {
    text.split_whitespace().any(|token| {
        let Some(value) = token.strip_prefix("elapsed:") else {
            return false;
        };
        let value = value.trim_end_matches('s');
        value.parse::<f64>().is_ok_and(|seconds| seconds < 1.0)
    })
}

fn emit<W: Write>(
    stdout: &mut W,
    json_out: bool,
    event: &str,
    object: serde_json::Value,
) -> Result<ExitCode, CliFailure> {
    if json_out {
        let data = object
            .as_object()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        write_json_envelope(stdout, event, data).map_err(|e| CliFailure::new(1, e.to_string()))?;
    } else {
        writeln!(stdout, "{}", serde_json::to_string_pretty(&object).unwrap())
            .map_err(|e| CliFailure::new(1, e.to_string()))?;
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timeout_host_rule() {
        assert_eq!(
            classify(
                "CTest ***Failed: timeout after 120.01 sec",
                Some(9.0),
                Some(4.0)
            )
            .0,
            "host_caused"
        );
    }
    #[test]
    fn dirty_worktree_overrides_timeout_evidence() {
        assert_eq!(
            classify(
                "timeout after 120 sec\nworking tree is dirty",
                Some(9.0),
                Some(4.0)
            )
            .0,
            "code"
        );
    }
    #[test]
    fn ordinary_failure_is_not_host_timeout() {
        assert_eq!(
            classify("CTest ***Failed 0.02 sec", Some(9.0), Some(4.0)).0,
            "code"
        );
    }
    #[test]
    fn missing_binary_rule() {
        assert_eq!(
            classify("elapsed: 0.2s command not found", None, None).0,
            "code"
        );
    }
    #[test]
    fn missing_binary_without_subsecond_elapsed_is_unknown_code() {
        assert_eq!(
            classify("elapsed: 10.2s command not found", None, None).1,
            "unknown"
        );
    }
    #[test]
    fn ssh_rule() {
        assert_eq!(classify("ssh exited rc 255", None, None).0, "host_caused");
    }
    #[test]
    fn unrelated_ssh_and_255_text_is_code() {
        assert_eq!(classify("ssh retry budget is 255", None, None).0, "code");
    }
    #[test]
    fn dirty_is_code() {
        assert_eq!(
            classify("working tree is dirty ssh rc 255", Some(9.0), Some(4.0)).0,
            "code"
        );
    }
    #[test]
    fn unknown_is_code() {
        assert_eq!(classify("failure", None, None).0, "code");
    }
    #[test]
    fn parses_real_tartci_governor_text() {
        let text = "now: 26/26 cores leased (gate 7, non-gate 19, lent 7, interactive 19, background 0)\n\
prompt reserve for the next gate job: 0 (configured)\n\
interactive builds may grow non-gate use to 19\n\
a gate VM asking 7 would get 7\n";
        assert_eq!(
            parse_governor_explain(text),
            Ok(GovernorCapacity {
                leased: 26,
                total: 26,
                asking: 7,
                granted: 7
            })
        );
    }
    #[test]
    fn rejects_zero_gate_cores() {
        let value = TomlValue::Table(toml::toml! { gate_cores = 0 });
        assert!(parse_host("m1", &value).is_err());
    }
    #[test]
    fn tartci_probe_failure_falls_back_to_static_cap() {
        let host = HostPolicy {
            name: "m3".into(),
            max_concurrent: 2,
            refuses_compiles: false,
            repos: vec![],
            max_load: None,
            load5: None,
            tartci_host: Some("m3".into()),
            gate_cores: 7,
        };
        let (cap, reason) =
            tartci_slot_cap(&host, Err("SSH governor probe timed out".into())).unwrap();
        assert_eq!(cap, 2);
        assert!(reason.contains("fallback to static cap"));
    }
    #[test]
    fn zero_governor_grant_refuses_host() {
        let host = HostPolicy {
            name: "m3".into(),
            max_concurrent: 2,
            refuses_compiles: false,
            repos: vec![],
            max_load: None,
            load5: None,
            tartci_host: Some("m3".into()),
            gate_cores: 7,
        };
        let reason = tartci_slot_cap(
            &host,
            Ok(GovernorCapacity {
                leased: 26,
                total: 26,
                asking: 7,
                granted: 0,
            }),
        )
        .unwrap_err();
        assert!(reason.contains("tartci_no_gate_cores"));
    }
    #[test]
    fn zero_governor_grant_refuses_even_when_gate_size_differs() {
        let host = HostPolicy {
            name: "m3".into(),
            max_concurrent: 2,
            refuses_compiles: false,
            repos: vec![],
            max_load: None,
            load5: None,
            tartci_host: Some("m3".into()),
            gate_cores: 8,
        };
        let capacity = GovernorCapacity {
            leased: 26,
            total: 26,
            asking: 7,
            granted: 0,
        };
        assert_eq!(
            validate_governor_capacity(&host, capacity).unwrap().granted,
            0
        );
        let reason = tartci_slot_cap(
            &host,
            Ok(GovernorCapacity {
                leased: 26,
                total: 26,
                asking: 7,
                granted: 0,
            }),
        )
        .unwrap_err();
        assert!(reason.contains("tartci_no_gate_cores"));
    }
    #[test]
    fn concurrent_admits_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        let host = HostPolicy {
            name: "m1".into(),
            max_concurrent: 2,
            refuses_compiles: false,
            repos: vec![],
            max_load: None,
            load5: None,
            tartci_host: None,
            gate_cores: 7,
        };
        let granted = std::sync::Arc::new(std::sync::Mutex::new(0usize));
        let mut joins = Vec::new();
        for i in 0..10 {
            let d = dir.path().to_owned();
            let h = host.clone();
            let g = granted.clone();
            joins.push(std::thread::spawn(move || {
                let mut got = false;
                update_slots(&d, &h, |slots| {
                    if slots.len() < h.max_concurrent as usize {
                        slots.push(Slot {
                            slot_id: i.to_string(),
                            pid: std::process::id(),
                            repo: "r".into(),
                            lane: "l".into(),
                            created_at: 0,
                        });
                        got = true;
                    }
                    Ok(())
                })
                .unwrap();
                if got {
                    *g.lock().unwrap() += 1;
                }
            }));
        }
        for join in joins {
            join.join().unwrap();
        }
        assert_eq!(*granted.lock().unwrap(), 2);
    }
    #[test]
    fn dead_pid_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let host = HostPolicy {
            name: "m1".into(),
            max_concurrent: 1,
            refuses_compiles: false,
            repos: vec![],
            max_load: None,
            load5: None,
            tartci_host: None,
            gate_cores: 7,
        };
        update_slots(dir.path(), &host, |slots| {
            slots.push(Slot {
                slot_id: "dead".into(),
                pid: u32::MAX,
                repo: "r".into(),
                lane: "l".into(),
                created_at: 0,
            });
            Ok(())
        })
        .unwrap();
        let mut got = false;
        update_slots(dir.path(), &host, |slots| {
            if slots.is_empty() {
                got = true;
            }
            Ok(())
        })
        .unwrap();
        assert!(got);
    }

    #[test]
    fn malformed_slot_state_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let host = HostPolicy {
            name: "m1".into(),
            max_concurrent: 1,
            refuses_compiles: false,
            repos: vec![],
            max_load: None,
            load5: None,
            tartci_host: None,
            gate_cores: 7,
        };
        fs::create_dir_all(slots_dir(dir.path())).unwrap();
        fs::write(host_path(dir.path(), &host.name), b"not-json").unwrap();
        assert!(update_slots(dir.path(), &host, |_| Ok(())).is_err());
    }

    #[test]
    fn slot_ids_are_unique_for_one_owner() {
        let first = new_slot_id("m1", std::process::id());
        let second = new_slot_id("m1", std::process::id());
        assert_ne!(first, second);
    }

    #[test]
    fn release_removes_only_the_requested_slot() {
        let dir = tempfile::tempdir().unwrap();
        let host = HostPolicy {
            name: "m1".into(),
            max_concurrent: 2,
            refuses_compiles: false,
            repos: vec![],
            max_load: None,
            load5: None,
            tartci_host: None,
            gate_cores: 7,
        };
        update_slots(dir.path(), &host, |slots| {
            slots.extend([
                Slot {
                    slot_id: "one".into(),
                    pid: std::process::id(),
                    repo: "r".into(),
                    lane: "l".into(),
                    created_at: 0,
                },
                Slot {
                    slot_id: "two".into(),
                    pid: std::process::id(),
                    repo: "r".into(),
                    lane: "l".into(),
                    created_at: 0,
                },
            ]);
            Ok(())
        })
        .unwrap();
        let mut output = Vec::new();
        gate_release_command(dir.path(), "one".into(), false, &mut output).unwrap();
        let remaining = read_slots(&host_path(dir.path(), &host.name)).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].slot_id, "two");
    }

    #[cfg(unix)]
    #[test]
    fn long_lived_owner_survives_refresh_then_is_reclaimed_after_exit() {
        let dir = tempfile::tempdir().unwrap();
        let host = HostPolicy {
            name: "m1".into(),
            max_concurrent: 1,
            refuses_compiles: false,
            repos: vec![],
            max_load: None,
            load5: None,
            tartci_host: None,
            gate_cores: 7,
        };
        let mut owner = Command::new("sleep").arg("30").spawn().unwrap();
        let owner_pid = owner.id();
        update_slots(dir.path(), &host, |slots| {
            slots.push(Slot {
                slot_id: "live-owner".into(),
                pid: owner_pid,
                repo: "r".into(),
                lane: "l".into(),
                created_at: 0,
            });
            Ok(())
        })
        .unwrap();

        let refreshed = update_slots(dir.path(), &host, |_| Ok(())).unwrap();
        assert_eq!(refreshed.len(), 1);

        owner.kill().unwrap();
        owner.wait().unwrap();
        let reclaimed = update_slots(dir.path(), &host, |_| Ok(())).unwrap();
        assert!(reclaimed.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn admission_uses_long_lived_owner_across_process_invocations() {
        let dir = tempfile::tempdir().unwrap();
        let config = LoadedConfig {
            data: r#"
                [gate_admission]
                enabled = true
                [gate_admission.hosts.m1]
                max_concurrent = 1
            "#
            .parse()
            .unwrap(),
            global_dir: PathBuf::new(),
            project_dir: None,
            local_dir: None,
            local_overlay_source: crate::config::LocalOverlaySource::None,
        };
        let mut owner = Command::new("sleep").arg("30").spawn().unwrap();
        let owner_pid = owner.id();
        let admit = |owner_pid, output: &mut Vec<u8>| {
            gate_admit_command(
                &config,
                dir.path(),
                "owner/repo".into(),
                "macos".into(),
                Some(owner_pid),
                Vec::new(),
                false,
                false,
                output,
            )
            .unwrap();
        };

        let mut first = Vec::new();
        admit(owner_pid, &mut first);
        assert!(String::from_utf8_lossy(&first).contains("slot_id"));
        let mut second = Vec::new();
        admit(owner_pid, &mut second);
        assert!(String::from_utf8_lossy(&second).contains("deferred"));

        owner.kill().unwrap();
        owner.wait().unwrap();
        let mut third = Vec::new();
        admit(std::process::id(), &mut third);
        assert!(String::from_utf8_lossy(&third).contains("slot_id"));
    }

    #[test]
    fn admission_requires_explicit_owner_pid() {
        let dir = tempfile::tempdir().unwrap();
        let config = LoadedConfig {
            data: r#"
                [gate_admission]
                enabled = true
                [gate_admission.hosts.m1]
                max_concurrent = 1
            "#
            .parse()
            .unwrap(),
            global_dir: PathBuf::new(),
            project_dir: None,
            local_dir: None,
            local_overlay_source: crate::config::LocalOverlaySource::None,
        };
        let mut output = Vec::new();
        let error = gate_admit_command(
            &config,
            dir.path(),
            "owner/repo".into(),
            "macos".into(),
            None,
            Vec::new(),
            false,
            false,
            &mut output,
        )
        .unwrap_err();
        assert_eq!(error.code, 2);
        assert!(error.message.contains("requires --owner-pid"));
    }
}
