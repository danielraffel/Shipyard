//! Local crash-report watcher and relay.

use std::collections::BTreeMap;
use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use chrono::{DateTime, Duration, Local, NaiveDateTime, TimeZone, Timelike, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::CliFailure;
use super::cli::HostSignalsCommand;
use super::owner_cmd::{local_host, machine_relay_config};
use crate::identity::RuntimeMode;
use crate::paths::RuntimePaths;
use crate::relay::config::Address;
use crate::relay::transport::{ProcessRunner, send};

const LABEL: &str = "com.danielraffel.shipyard.host-signals";
const FINGERPRINTS: &str = include_str!("../host_signals_fingerprints.txt");

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
struct State {
    processed: Vec<String>,
    dedup: BTreeMap<String, String>,
    #[serde(default)]
    pending: BTreeMap<String, PendingDelivery>,
    fingerprinted: u64,
    routed: u64,
    unattributed: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct PendingDelivery {
    owner: Attribution,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Report {
    path: PathBuf,
    process: String,
    parent_pid: Option<u32>,
    pid: Option<u32>,
    proc_launch: Option<String>,
    responsible: Option<String>,
    top_frame: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum Attribution {
    Session(String),
    Unattributed,
}

fn state_path(root: &Path) -> PathBuf {
    root.join("host-signals/state.json")
}
fn plist_path() -> PathBuf {
    crate::paths::home_dir()
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"))
}
fn reports_path() -> PathBuf {
    crate::paths::home_dir().join("Library/Logs/DiagnosticReports")
}

fn load_state(root: &Path) -> Result<State, CliFailure> {
    match fs::read_to_string(state_path(root)) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| CliFailure::new(1, e.to_string())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(e) => Err(CliFailure::new(1, e.to_string())),
    }
}
fn save_state(root: &Path, state: &State) -> Result<(), CliFailure> {
    let path = state_path(root);
    crate::durable_file::replace_json(&path, state, true)
        .map_err(|e| CliFailure::new(1, e.to_string()))
}

fn string(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn top_frame(value: &Value) -> String {
    let frames = value
        .pointer("/faultingThread/frames")
        .and_then(Value::as_array)
        .or_else(|| {
            let thread = value.get("faultingThread")?.as_u64()?;
            let thread = usize::try_from(thread).ok()?;
            value
                .get("threads")?
                .as_array()?
                .get(thread)?
                .get("frames")?
                .as_array()
        });
    frames
        .into_iter()
        .flatten()
        .find_map(|frame| {
            let image = frame
                .get("imagePath")
                .or_else(|| frame.get("imageName"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    let image = frame.get("imageIndex")?.as_u64()?;
                    let image = usize::try_from(image).ok()?;
                    value
                        .get("usedImages")?
                        .as_array()?
                        .get(image)?
                        .get("path")
                        .or_else(|| value.get("usedImages")?.as_array()?.get(image)?.get("name"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            let system = image.starts_with("/System/")
                || image.starts_with("/usr/lib/")
                || image.starts_with("libsystem")
                || image.starts_with("dyld");
            (!system).then(|| {
                frame
                    .get("symbol")
                    .and_then(Value::as_str)
                    .map_or_else(|| image.clone(), str::to_owned)
            })
        })
        .unwrap_or_else(|| "<unknown>".to_owned())
}

fn parse_report(path: PathBuf) -> Result<Report, String> {
    let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let mut value = None;
    for document in serde_json::Deserializer::from_str(&text).into_iter::<Value>() {
        let document = document.map_err(|e| e.to_string())?;
        if document.get("procName").is_some() {
            value = Some(document);
        }
    }
    let value = value.ok_or_else(|| "missing crash report payload".to_owned())?;
    let process = string(&value, "procName").ok_or_else(|| "missing procName".to_owned())?;
    Ok(Report {
        path,
        process,
        parent_pid: value
            .get("parentPid")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok()),
        pid: value
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok()),
        proc_launch: string(&value, "procLaunch"),
        responsible: string(&value, "responsibleProc"),
        top_frame: top_frame(&value),
    })
}

fn fingerprints() -> Vec<(String, String)> {
    FINGERPRINTS
        .lines()
        .filter_map(|line| {
            let (process, frame) = line.split_once('\t')?;
            Some((process.to_owned(), frame.to_owned()))
        })
        .collect()
}
fn is_fingerprinted(report: &Report) -> bool {
    report.responsible.as_deref() == Some("SimulatorTrampoline")
        || fingerprints().iter().any(|(process, frame)| {
            (process == &report.process
                || (process == "exe_*" && report.process.starts_with("exe_")))
                && frame == &report.top_frame
        })
}

#[derive(Clone, Debug)]
struct ProcessInfo {
    parent: u32,
    command: String,
    started_at: DateTime<Utc>,
}

fn ps_parent(pid: u32) -> Option<ProcessInfo> {
    let output = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "ppid=,command="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut parts = text.trim().splitn(2, char::is_whitespace);
    let parent = parts.next()?.trim().parse().ok()?;
    let started = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .output()
        .ok()?;
    if !started.status.success() {
        return None;
    }
    let started_at = NaiveDateTime::parse_from_str(
        String::from_utf8_lossy(&started.stdout).trim(),
        "%a %b %e %H:%M:%S %Y",
    )
    .ok()
    .and_then(|time| Local.from_local_datetime(&time).single())?
    .with_timezone(&Utc);
    Some(ProcessInfo {
        parent,
        command: parts.next().unwrap_or("").trim().to_owned(),
        started_at,
    })
}

fn report_time(report: &Report) -> Option<DateTime<Utc>> {
    DateTime::parse_from_str(report.proc_launch.as_deref()?, "%Y-%m-%d %H:%M:%S%.f %z")
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

fn attribution_with_lookup<F>(report: &Report, session_ids: &[String], lookup: &F) -> Attribution
where
    F: Fn(u32) -> Option<ProcessInfo>,
{
    let walk = |start: u32| {
        let mut pid = Some(start);
        let mut live = false;
        for _ in 0..32 {
            let Some(current) = pid else { break };
            let Some(info) = lookup(current) else {
                break;
            };
            let Some(crash_time) = report_time(report) else {
                break;
            };
            if info.started_at > crash_time + Duration::minutes(5) {
                break;
            }
            live = true;
            let ProcessInfo {
                parent, command, ..
            } = info;
            if command.contains("codex-lane")
                && let Some(name) = command
                    .split("--name")
                    .nth(1)
                    .and_then(|s| s.split_whitespace().next())
            {
                return Some(Attribution::Session(name.to_owned()));
            }
            if let Some(id) = session_ids.iter().find(|id| command.contains(id.as_str())) {
                return Some(Attribution::Session(id.clone()));
            }
            if parent == 0 || parent == current {
                break;
            }
            pid = Some(parent);
        }
        live.then_some(Attribution::Unattributed)
    };

    // Crash reports outlive the crashed process. Start with the recorded live
    // parent and only fall back to the report PID when that parent is gone.
    if let Some(parent) = report.parent_pid
        && let Some(result) = walk(parent)
    {
        return result;
    }
    if let Some(pid) = report.pid
        && let Some(result) = walk(pid)
    {
        return result;
    }
    Attribution::Unattributed
}

fn attribution(report: &Report, session_ids: &[String]) -> Attribution {
    attribution_with_lookup(report, session_ids, &ps_parent)
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn render_plist(binary: &Path) -> String {
    let binary = xml_escape(&binary.to_string_lossy());
    let reports = xml_escape(&reports_path().to_string_lossy());
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>{LABEL}</string><key>ProgramArguments</key><array><string>{binary}</string><string>host-signals</string><string>scan</string></array><key>WatchPaths</key><array><string>{reports}</string></array><key>RunAtLoad</key><true/><key>StartInterval</key><integer>60</integer></dict></plist>\n"
    )
}

fn address_for(attribution: &Attribution, root: &Path) -> Option<Address> {
    address_for_with_fallback(
        attribution,
        root,
        std::env::var("SHIPYARD_HOST_SIGNALS_FALLBACK")
            .ok()
            .as_deref(),
    )
}

fn address_for_with_fallback(
    attribution: &Attribution,
    root: &Path,
    fallback: Option<&str>,
) -> Option<Address> {
    if let Attribution::Session(id) = attribution {
        let mut records = crate::owner_registry::load_all(root)
            .into_iter()
            .filter(|r| {
                !r.released
                    && (r.session.as_deref() == Some(id.as_str())
                        || r.agent.as_deref() == Some(id.as_str()))
            })
            .collect::<Vec<_>>();
        records.sort_by_key(|r| r.registered_at);
        if let Some(record) = records.pop() {
            return record.surface.map(|surface| Address {
                host: record.host,
                surface,
                socket: record.cmux_socket,
            });
        }
    }
    if matches!(attribution, Attribution::Unattributed) {
        return fallback.and_then(|value| Address::parse(value.trim()).ok());
    }
    None
}

#[allow(clippy::too_many_lines)]
fn scan(
    root: &Path,
    global: &Path,
    directory: &Path,
    json_output: bool,
    out: &mut impl Write,
) -> Result<ExitCode, CliFailure> {
    let lock_path = root.join("host-signals/scan.lock");
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|e| CliFailure::new(1, e.to_string()))?;
    }
    let scan_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|e| CliFailure::new(1, e.to_string()))?;
    scan_lock
        .lock_exclusive()
        .map_err(|e| CliFailure::new(1, format!("host-signals scan lock: {e}")))?;
    let _scan_lock = scan_lock;
    let mut state = load_state(root)?;
    let runtime = RuntimePaths::current_with_overrides(
        RuntimeMode::Shipyard,
        Some(global.to_owned()),
        Some(root.to_owned()),
    );
    let relay = machine_relay_config(&runtime).unwrap_or_default();
    let sessions = super::session_cmd::read(root)
        .into_iter()
        .map(|s| s.id)
        .collect::<Vec<_>>();
    let local = local_host(&relay);
    let runner = ProcessRunner {
        timeout: std::time::Duration::from_secs(10),
    };
    let mut routes = BTreeMap::new();
    let mut count = 0;
    let mut sent = 0;
    let mut entries = fs::read_dir(directory)
        .map_err(|e| CliFailure::new(1, e.to_string()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("ips"))
        .collect::<Vec<_>>();
    entries.sort();
    for path in entries {
        let key = path.to_string_lossy().to_string();
        if state.processed.contains(&key) {
            continue;
        }
        let Ok(report) = parse_report(path) else {
            continue;
        };
        count += 1;
        if is_fingerprinted(&report) {
            state.fingerprinted += 1;
            state.processed.push(key.clone());
            state.pending.remove(&key);
            continue;
        }
        let owner = state.pending.get(&key).map_or_else(
            || attribution(&report, &sessions),
            |pending| pending.owner.clone(),
        );
        let first_attempt = !state.pending.contains_key(&key);
        if owner == Attribution::Unattributed && first_attempt {
            state.unattributed += 1;
        }
        let hour = Utc::now()
            .with_minute(0)
            .and_then(|d| d.with_second(0))
            .and_then(|d| d.with_nanosecond(0))
            .unwrap_or_else(Utc::now);
        let owner_key = format!("{owner:?}");
        let dedup = format!("{}|{}|{}", report.process, report.top_frame, owner_key);
        if state
            .dedup
            .get(&dedup)
            .is_some_and(|value| value == &hour.to_rfc3339())
        {
            state.processed.push(key.clone());
            state.pending.remove(&key);
            continue;
        }
        let dedup_hour = hour.to_rfc3339();
        let Some(address) = address_for(&owner, root) else {
            state.pending.insert(key, PendingDelivery { owner });
            continue;
        };
        let message = format!(
            "host crash: {} ({}) top frame {}{}",
            report.process,
            owner_key,
            report.top_frame,
            report
                .proc_launch
                .as_deref()
                .map(|s| format!(" launched {s}"))
                .unwrap_or_default()
        );
        if send(&runner, &relay, &local, &address, &message, &mut routes).is_ok() {
            state.processed.push(key.clone());
            state.pending.remove(&key);
            state.dedup.insert(dedup, dedup_hour);
            sent += 1;
            state.routed += 1;
        } else {
            state.pending.insert(key, PendingDelivery { owner });
        }
    }
    save_state(root, &state)?;
    if json_output {
        writeln!(out, "{}", serde_json::to_string(&json!({"processed": count, "sent": sent, "fingerprinted": state.fingerprinted, "unattributed": state.unattributed})).unwrap()).unwrap();
    } else {
        writeln!(
            out,
            "processed {count}, sent {sent}, fingerprinted {}, unattributed {}",
            state.fingerprinted, state.unattributed
        )
        .unwrap();
    }
    Ok(ExitCode::SUCCESS)
}

fn launchctl_domain() -> String {
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map_or_else(
            || "gui/0".to_owned(),
            |output| format!("gui/{}", String::from_utf8_lossy(&output.stdout).trim()),
        )
}

pub(super) fn run<W: Write>(
    command: HostSignalsCommand,
    root: &Path,
    global: &Path,
    json_output: bool,
    out: &mut W,
) -> Result<ExitCode, CliFailure> {
    match command {
        HostSignalsCommand::Scan { path } => scan(
            root,
            global,
            path.as_deref().unwrap_or(&reports_path()),
            json_output,
            out,
        ),
        HostSignalsCommand::Status => {
            let state = load_state(root)?;
            if json_output {
                let mut value = serde_json::to_value(&state).unwrap();
                value["installed"] = json!(plist_path().is_file());
                writeln!(out, "{value}").unwrap();
            } else {
                writeln!(
                    out,
                    "{}",
                    if plist_path().is_file() {
                        "installed"
                    } else {
                        "not installed"
                    }
                )
                .unwrap();
            }
            Ok(ExitCode::SUCCESS)
        }
        HostSignalsCommand::Install => {
            #[cfg(target_os = "macos")]
            {
                let path = plist_path();
                fs::create_dir_all(path.parent().unwrap())
                    .map_err(|e| CliFailure::new(1, e.to_string()))?;
                fs::write(
                    &path,
                    render_plist(
                        &std::env::current_exe().map_err(|e| CliFailure::new(1, e.to_string()))?,
                    ),
                )
                .map_err(|e| CliFailure::new(1, e.to_string()))?;
                // Replace an existing registration so install remains safe to
                // repeat after editing the plist.
                let _ = Command::new("launchctl")
                    .args(["bootout", &launchctl_domain(), &path.to_string_lossy()])
                    .status();
                let status = Command::new("launchctl")
                    .args(["bootstrap", &launchctl_domain(), &path.to_string_lossy()])
                    .status()
                    .map_err(|error| CliFailure::new(1, format!("launchctl bootstrap: {error}")))?;
                if !status.success() {
                    return Err(CliFailure::new(
                        1,
                        format!("launchctl bootstrap failed: {status}"),
                    ));
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                return Err(CliFailure::new(3, "host-signals install requires macOS"));
            }
            Ok(ExitCode::SUCCESS)
        }
        HostSignalsCommand::Uninstall => {
            #[cfg(target_os = "macos")]
            {
                let path = plist_path();
                if !path.is_file() {
                    return Ok(ExitCode::SUCCESS);
                }
                let status = Command::new("launchctl")
                    .args(["bootout", &launchctl_domain(), &path.to_string_lossy()])
                    .status()
                    .map_err(|error| CliFailure::new(1, format!("launchctl bootout: {error}")))?;
                if !status.success() {
                    return Err(CliFailure::new(
                        1,
                        format!("launchctl bootout failed: {status}"),
                    ));
                }
                let _ = fs::remove_file(path);
            }
            #[cfg(not(target_os = "macos"))]
            {
                return Err(CliFailure::new(3, "host-signals uninstall requires macOS"));
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_fixture_and_matches_only_checked_in_fingerprints() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unknown.ips");
        fs::write(&path, r#"{"procName":"unknown","pid":1,"parentPid":2,"faultingThread":{"frames":[{"imagePath":"/Users/redacted/unknown","symbol":"crash"}]}}"#).unwrap();
        let report = parse_report(path).unwrap();
        assert_eq!(report.top_frame, "crash");
        assert!(!is_fingerprinted(&report));
    }

    #[test]
    fn fixture_crash_is_suppressed_and_unknown_is_not() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let fixture =
            parse_report(root.join("tests/fixtures/host_signals/fixture-crash.ips")).unwrap();
        let unknown = parse_report(root.join("tests/fixtures/host_signals/unknown.ips")).unwrap();
        assert!(is_fingerprinted(&fixture));
        assert!(!is_fingerprinted(&unknown));
        assert!(address_for(&Attribution::Unattributed, root).is_none());
    }

    #[test]
    fn parses_standard_two_document_ips_and_resolves_faulting_thread_indices() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let report = parse_report(root.join("tests/fixtures/host_signals/standard.ips")).unwrap();
        assert_eq!(report.process, "standard-worker");
        assert_eq!(report.parent_pid, Some(456));
        assert_eq!(report.top_frame, "worker_main");
    }

    #[test]
    fn render_plist_escapes_xml_path_text() {
        let plist = render_plist(Path::new("/tmp/worker&<debug>\"'"));
        assert!(plist.contains("/tmp/worker&amp;&lt;debug&gt;&quot;&apos;"));
        assert!(!plist.contains("/tmp/worker&<debug>\"'"));
    }

    #[test]
    fn simulator_daemon_fixture_is_suppressed() {
        let report = parse_report(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/host_signals/simulator.ips"),
        )
        .unwrap();
        assert!(is_fingerprinted(&report));
    }

    #[test]
    fn attribution_starts_at_live_parent_of_crashed_process() {
        let report = Report {
            path: PathBuf::new(),
            process: "worker".to_owned(),
            parent_pid: Some(200),
            pid: Some(100),
            proc_launch: Some("2026-12-18 10:00:00.0000 -0800".to_owned()),
            responsible: None,
            top_frame: "crash".to_owned(),
        };
        let lookup = |pid| match pid {
            200 => Some(ProcessInfo {
                parent: 300,
                command: "codex-lane --name session-parent".to_owned(),
                started_at: DateTime::parse_from_str(
                    "2026-12-18 09:59:00 -0800",
                    "%Y-%m-%d %H:%M:%S %z",
                )
                .unwrap()
                .with_timezone(&Utc),
            }),
            _ => None,
        };

        assert_eq!(
            attribution_with_lookup(&report, &[], &lookup),
            Attribution::Session("session-parent".to_owned())
        );
    }

    #[test]
    fn attribution_falls_back_to_live_pid_when_parent_is_gone() {
        let report = Report {
            path: PathBuf::new(),
            process: "worker".to_owned(),
            parent_pid: Some(200),
            pid: Some(100),
            proc_launch: Some("2026-12-18 10:00:00.0000 -0800".to_owned()),
            responsible: None,
            top_frame: "crash".to_owned(),
        };
        let lookup = |pid| match pid {
            100 => Some(ProcessInfo {
                parent: 1,
                command: "codex-lane --name session-fallback".to_owned(),
                started_at: DateTime::parse_from_str(
                    "2026-12-18 09:59:00 -0800",
                    "%Y-%m-%d %H:%M:%S %z",
                )
                .unwrap()
                .with_timezone(&Utc),
            }),
            _ => None,
        };

        assert_eq!(
            attribution_with_lookup(&report, &[], &lookup),
            Attribution::Session("session-fallback".to_owned())
        );
    }

    #[test]
    fn rejects_pid_started_after_the_crash_timestamp() {
        let report = Report {
            path: PathBuf::new(),
            process: "worker".to_owned(),
            parent_pid: Some(200),
            pid: Some(100),
            proc_launch: Some("2026-12-18 10:00:00.0000 -0800".to_owned()),
            responsible: None,
            top_frame: "crash".to_owned(),
        };
        let lookup = |_pid| {
            Some(ProcessInfo {
                parent: 1,
                command: "codex-lane --name reused-session".to_owned(),
                started_at: DateTime::parse_from_str(
                    "2026-12-18 10:10:00 -0800",
                    "%Y-%m-%d %H:%M:%S %z",
                )
                .unwrap()
                .with_timezone(&Utc),
            })
        };

        assert_eq!(
            attribution_with_lookup(&report, &[], &lookup),
            Attribution::Unattributed
        );
    }

    #[test]
    fn unattributed_reports_use_explicit_host_fallback() {
        assert_eq!(
            address_for_with_fallback(
                &Attribution::Unattributed,
                Path::new("/tmp"),
                Some("m3/surface:42"),
            ),
            Some(Address {
                host: "m3".to_owned(),
                surface: "surface:42".to_owned(),
                socket: None,
            })
        );
    }
}
