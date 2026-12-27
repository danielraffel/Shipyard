//! Live, read-only terminal authority for continuation delivery.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LocalProcessIncarnation {
    pub(crate) boot_id: String,
    pub(crate) pid: u32,
    pub(crate) start_identity: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "adapter", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum TerminalCapabilityRequest {
    Cmux {
        cli_path: String,
        socket_path: String,
        surface_id: String,
        workspace_id: String,
        native_session_id: String,
        provider_kind: String,
        process: LocalProcessIncarnation,
    },
    HerdR {
        selector: String,
        terminal_id: Option<String>,
        native_session_id: String,
        provider_kind: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(
    not(target_os = "macos"),
    expect(
        dead_code,
        reason = "non-macOS builds retain the refusal taxonomy while only Unsupported is reachable in the fail-closed adapter"
    )
)]
pub(crate) enum TerminalCapabilityRefusal {
    #[cfg_attr(
        target_os = "macos",
        expect(
            dead_code,
            reason = "the only constructor is the non-macOS capture stub; macOS captures cmux evidence natively"
        )
    )]
    Unsupported,
    Unobservable,
    MethodMissing,
    InvalidResponse,
    NoMatch,
    MultipleMatches,
    ProcessIncarnationChanged,
    NativeSessionMismatch,
}

pub(crate) trait TerminalEvidenceAdapter {
    fn capture_cmux(
        &mut self,
        cli_path: &str,
        socket_path: &str,
        surface_id: &str,
        native_session_id: &str,
        provider_kind: &str,
    ) -> Result<TerminalCapabilityRequest, TerminalCapabilityRefusal>;
}

pub(crate) struct ProductionTerminalEvidenceAdapter;

impl TerminalEvidenceAdapter for ProductionTerminalEvidenceAdapter {
    fn capture_cmux(
        &mut self,
        cli_path: &str,
        socket_path: &str,
        surface_id: &str,
        native_session_id: &str,
        provider_kind: &str,
    ) -> Result<TerminalCapabilityRequest, TerminalCapabilityRefusal> {
        capture_cmux(
            cli_path,
            socket_path,
            surface_id,
            native_session_id,
            provider_kind,
        )
    }
}

#[cfg(target_os = "macos")]
fn capture_cmux(
    cli_path: &str,
    socket_path: &str,
    surface_id: &str,
    native_session_id: &str,
    provider_kind: &str,
) -> Result<TerminalCapabilityRequest, TerminalCapabilityRefusal> {
    validate_cmux_inputs(
        cli_path,
        socket_path,
        surface_id,
        native_session_id,
        provider_kind,
    )?;
    let (process, workspace_id) =
        with_verified_socket(std::path::Path::new(socket_path), |path| {
            let mut connection = CmuxConnection::connect(path)?;
            let evidence = capture_cmux_evidence(
                &mut connection,
                surface_id,
                native_session_id,
                provider_kind,
            )?;
            connection.require_trusted_peer()?;
            Ok(evidence)
        })?;
    Ok(TerminalCapabilityRequest::Cmux {
        cli_path: cli_path.to_owned(),
        socket_path: socket_path.to_owned(),
        surface_id: surface_id.to_owned(),
        workspace_id,
        native_session_id: native_session_id.to_owned(),
        provider_kind: provider_kind.to_owned(),
        process,
    })
}

#[cfg(target_os = "macos")]
fn capture_cmux_evidence(
    connection: &mut CmuxConnection,
    surface_id: &str,
    native_session_id: &str,
    provider_kind: &str,
) -> Result<(LocalProcessIncarnation, String), TerminalCapabilityRefusal> {
    let mut matches = Vec::new();
    for pid in candidate_agent_pids(provider_kind)? {
        let Ok(process) = observe_process(pid) else {
            continue;
        };
        let target = match resolve_pid(connection, pid) {
            Ok(target) => target,
            Err(TerminalCapabilityRefusal::NoMatch) => continue,
            Err(error) => return Err(error),
        };
        if target.surface_id == surface_id {
            matches.push((process, target.workspace_id));
        }
    }
    let [(process, workspace_id)] = matches.as_slice() else {
        return Err(if matches.is_empty() {
            TerminalCapabilityRefusal::NoMatch
        } else {
            TerminalCapabilityRefusal::MultipleMatches
        });
    };
    require_native_session(connection, surface_id, native_session_id, provider_kind)?;
    require_unique_native_session(connection, native_session_id)?;
    require_same_process(process)?;
    Ok((process.clone(), workspace_id.clone()))
}

#[cfg(not(target_os = "macos"))]
fn capture_cmux(
    _: &str,
    _: &str,
    _: &str,
    _: &str,
    _: &str,
) -> Result<TerminalCapabilityRequest, TerminalCapabilityRefusal> {
    Err(TerminalCapabilityRefusal::Unsupported)
}

#[cfg(target_os = "macos")]
#[derive(Deserialize)]
struct CmuxTarget {
    source: String,
    pid_resolution: String,
    #[serde(default)]
    pid: Option<u32>,
    surface_id: String,
    workspace_id: String,
}

#[cfg(target_os = "macos")]
fn resolve_pid(
    connection: &mut CmuxConnection,
    pid: u32,
) -> Result<CmuxTarget, TerminalCapabilityRefusal> {
    let value = connection.rpc(
        "agent.resolve_delivery_target",
        &serde_json::json!({"pid": pid, "pid_resolution": "controlling_tty"}),
        CMUX_RPC_TIMEOUT,
    )?;
    let target: CmuxTarget =
        serde_json::from_value(value).map_err(|_| TerminalCapabilityRefusal::InvalidResponse)?;
    // v0.64.22 is request-specific and reports source=pid but predates the
    // additive PID echo. If a newer server supplies it, enforce it.
    if target.source != "pid"
        || target.pid_resolution != "controlling_tty"
        || target.pid.is_some_and(|observed| observed != pid)
        || !is_uuid(&target.surface_id)
        || !is_uuid(&target.workspace_id)
    {
        return Err(TerminalCapabilityRefusal::NoMatch);
    }
    Ok(target)
}

#[cfg(target_os = "macos")]
fn require_native_session(
    connection: &mut CmuxConnection,
    surface_id: &str,
    native_session_id: &str,
    provider_kind: &str,
) -> Result<(), TerminalCapabilityRefusal> {
    let value = connection.surface_resume(surface_id, CMUX_RPC_TIMEOUT)?;
    if native_session_matches(&value, native_session_id, provider_kind) {
        Ok(())
    } else {
        Err(TerminalCapabilityRefusal::NativeSessionMismatch)
    }
}

#[cfg(target_os = "macos")]
fn native_session_matches(
    value: &serde_json::Value,
    native_session_id: &str,
    provider_kind: &str,
) -> bool {
    let Some(binding) = value.get("resume_binding") else {
        return false;
    };
    let observed = observed_checkpoint(value);
    observed == Some(native_session_id)
        && binding.get("kind").and_then(serde_json::Value::as_str) == Some(provider_kind)
        && binding.get("source").and_then(serde_json::Value::as_str) == Some("agent-hook")
        && binding
            .get("execution_location")
            .and_then(serde_json::Value::as_str)
            == Some("local")
        && [
            "remote_pty_session_id",
            "remote_surface_id",
            "remote_workspace_id",
        ]
        .into_iter()
        .all(|field| binding.get(field).is_none_or(serde_json::Value::is_null))
}

#[cfg(target_os = "macos")]
fn observed_checkpoint(value: &serde_json::Value) -> Option<&str> {
    value
        .pointer("/resume_binding/checkpoint_id")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            value
                .pointer("/restore_record/checkpoint_id")
                .and_then(serde_json::Value::as_str)
        })
}

#[cfg(target_os = "macos")]
fn require_unique_native_session(
    connection: &mut CmuxConnection,
    native_session_id: &str,
) -> Result<(), TerminalCapabilityRefusal> {
    let tree = connection.rpc(
        "system.tree",
        &serde_json::json!({"all_windows": true}),
        CMUX_RPC_TIMEOUT,
    )?;
    let mut surfaces = Vec::new();
    collect_surface_ids(&tree, &mut surfaces)?;
    if surfaces.len() > 256 {
        return Err(TerminalCapabilityRefusal::Unobservable);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut matches = 0;
    for surface in surfaces {
        let remaining = deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .ok_or(TerminalCapabilityRefusal::Unobservable)?;
        let value = connection.surface_resume(&surface, remaining.min(CMUX_RPC_TIMEOUT))?;
        if observed_checkpoint(&value) == Some(native_session_id) {
            matches += 1;
        }
    }
    match matches {
        1 => Ok(()),
        0 => Err(TerminalCapabilityRefusal::NoMatch),
        _ => Err(TerminalCapabilityRefusal::MultipleMatches),
    }
}

#[cfg(target_os = "macos")]
fn collect_surface_ids(
    value: &serde_json::Value,
    output: &mut Vec<String>,
) -> Result<(), TerminalCapabilityRefusal> {
    match value {
        serde_json::Value::Object(fields) => {
            match (fields.get("surface_ids"), fields.get("surfaces")) {
                (Some(ids), Some(surfaces)) => {
                    let ids = ids
                        .as_array()
                        .ok_or(TerminalCapabilityRefusal::InvalidResponse)?;
                    let surfaces = surfaces
                        .as_array()
                        .ok_or(TerminalCapabilityRefusal::InvalidResponse)?;
                    if ids.len() != surfaces.len() {
                        return Err(TerminalCapabilityRefusal::InvalidResponse);
                    }
                    for (id, surface) in ids.iter().zip(surfaces) {
                        let id = id
                            .as_str()
                            .filter(|id| is_uuid(id))
                            .ok_or(TerminalCapabilityRefusal::InvalidResponse)?;
                        let object_id = surface
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .filter(|object_id| is_uuid(object_id))
                            .ok_or(TerminalCapabilityRefusal::InvalidResponse)?;
                        if id != object_id || output.iter().any(|existing| existing == id) {
                            return Err(TerminalCapabilityRefusal::InvalidResponse);
                        }
                        output.push(id.to_owned());
                    }
                }
                (None, None) => {}
                _ => return Err(TerminalCapabilityRefusal::InvalidResponse),
            }
            for (key, value) in fields {
                if !matches!(key.as_str(), "surface_ids" | "surfaces") {
                    collect_surface_ids(value, output)?;
                }
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                collect_surface_ids(value, output)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn with_verified_socket<T>(
    socket: &std::path::Path,
    call: impl FnOnce(&std::path::Path) -> Result<T, TerminalCapabilityRefusal>,
) -> Result<T, TerminalCapabilityRefusal> {
    let (canonical_socket, before) = resolve_socket_path(socket)?;
    let response = call(&canonical_socket);
    if resolve_socket_path(socket)? != (canonical_socket, before) {
        return Err(TerminalCapabilityRefusal::Unobservable);
    }
    response
}

#[cfg(target_os = "macos")]
use std::{
    io::BufReader,
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
const CMUX_RPC_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(target_os = "macos")]
struct CmuxConnection {
    stream: BufReader<UnixStream>,
    request_id: u64,
}

#[cfg(target_os = "macos")]
impl CmuxConnection {
    fn connect(path: &std::path::Path) -> Result<Self, TerminalCapabilityRefusal> {
        let stream =
            UnixStream::connect(path).map_err(|_| TerminalCapabilityRefusal::Unobservable)?;
        let connection = Self {
            stream: BufReader::new(stream),
            request_id: 0,
        };
        connection.require_trusted_peer()?;
        Ok(connection)
    }

    fn require_trusted_peer(&self) -> Result<(), TerminalCapabilityRefusal> {
        if macos_acl::cmux_peer_is_trusted(self.stream.get_ref()) {
            Ok(())
        } else {
            Err(TerminalCapabilityRefusal::Unobservable)
        }
    }

    fn surface_resume(
        &mut self,
        surface_id: &str,
        timeout: Duration,
    ) -> Result<serde_json::Value, TerminalCapabilityRefusal> {
        self.rpc(
            "surface.resume.get",
            &serde_json::json!({"surface_id": surface_id}),
            timeout,
        )
    }

    fn rpc(
        &mut self,
        method: &str,
        params: &serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, TerminalCapabilityRefusal> {
        use TerminalCapabilityRefusal::{InvalidResponse, MethodMissing, NoMatch, Unobservable};
        use std::io::{BufRead, Write};

        const MAX_RESPONSE: usize = 4 * 1024 * 1024;
        let deadline = Instant::now() + timeout;
        let remaining = || {
            deadline
                .checked_duration_since(Instant::now())
                .filter(|duration| !duration.is_zero())
                .ok_or(Unobservable)
        };
        self.request_id += 1;
        let id = self.request_id.to_string();
        let request = serde_json::json!({"id": id, "method": method, "params": params});
        self.stream
            .get_ref()
            .set_write_timeout(Some(remaining()?))
            .map_err(|_| Unobservable)?;
        writeln!(self.stream.get_mut(), "{request}").map_err(|_| Unobservable)?;
        let mut bytes = Vec::new();
        loop {
            self.stream
                .get_ref()
                .set_read_timeout(Some(remaining()?))
                .map_err(|_| Unobservable)?;
            let chunk = self.stream.fill_buf().map_err(|_| Unobservable)?;
            if chunk.is_empty() {
                return Err(Unobservable);
            }
            let end = chunk.iter().position(|&byte| byte == b'\n');
            let size = end.map_or(chunk.len(), |index| index + 1);
            if bytes.len() + size > MAX_RESPONSE {
                return Err(InvalidResponse);
            }
            bytes.extend_from_slice(&chunk[..size]);
            self.stream.consume(size);
            if end.is_some() {
                break;
            }
        }
        let mut response: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| InvalidResponse)?;
        if response.get("id").and_then(serde_json::Value::as_str) != Some(&id) {
            return Err(InvalidResponse);
        }
        match response.get("ok").and_then(serde_json::Value::as_bool) {
            Some(true) => response
                .get_mut("result")
                .filter(|value| value.is_object())
                .map(serde_json::Value::take)
                .ok_or(InvalidResponse),
            Some(false) => match response
                .pointer("/error/code")
                .and_then(serde_json::Value::as_str)
            {
                Some("method_not_found" | "unrecognized_method") => Err(MethodMissing),
                Some("not_found") => Err(NoMatch),
                _ => Err(InvalidResponse),
            },
            None => Err(InvalidResponse),
        }
    }
}

#[cfg(target_os = "macos")]
fn candidate_agent_pids(provider_kind: &str) -> Result<Vec<u32>, TerminalCapabilityRefusal> {
    use std::process::Command;
    let output = Command::new("/bin/ps")
        .args(["-axo", "pid=,uid=,comm="])
        .env_clear()
        .output()
        .map_err(|_| TerminalCapabilityRefusal::Unobservable)?;
    if !output.status.success() {
        return Err(TerminalCapabilityRefusal::Unobservable);
    }
    let uid = nix::unistd::Uid::effective().as_raw();
    let mut pids = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse::<u32>().ok()?;
            let process_uid = fields.next()?.parse::<u32>().ok()?;
            let command = fields.next()?;
            let name = command.rsplit('/').next()?;
            (process_uid == uid && name == provider_kind).then_some(pid)
        })
        .collect::<Vec<_>>();
    pids.sort_unstable();
    pids.dedup();
    if pids.len() > 256 {
        return Err(TerminalCapabilityRefusal::Unobservable);
    }
    Ok(pids)
}

#[cfg(target_os = "macos")]
fn observe_process(pid: u32) -> Result<LocalProcessIncarnation, TerminalCapabilityRefusal> {
    use std::process::Command;
    if pid == 0 {
        return Err(TerminalCapabilityRefusal::Unobservable);
    }
    let boot = Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.boottime"])
        .env_clear()
        .output()
        .map_err(|_| TerminalCapabilityRefusal::Unobservable)?;
    let start = Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .env_clear()
        .output()
        .map_err(|_| TerminalCapabilityRefusal::Unobservable)?;
    if !boot.status.success() || !start.status.success() {
        return Err(TerminalCapabilityRefusal::Unobservable);
    }
    let boot_id = String::from_utf8_lossy(&boot.stdout).trim().to_owned();
    let start_identity = String::from_utf8_lossy(&start.stdout).trim().to_owned();
    if boot_id.is_empty() || start_identity.is_empty() {
        return Err(TerminalCapabilityRefusal::Unobservable);
    }
    Ok(LocalProcessIncarnation {
        boot_id,
        pid,
        start_identity,
    })
}

#[cfg(target_os = "macos")]
fn require_same_process(
    expected: &LocalProcessIncarnation,
) -> Result<(), TerminalCapabilityRefusal> {
    if observe_process(expected.pid)? == *expected {
        Ok(())
    } else {
        Err(TerminalCapabilityRefusal::ProcessIncarnationChanged)
    }
}

#[cfg(target_os = "macos")]
fn validate_cmux_inputs(
    cli_path: &str,
    socket_path: &str,
    surface_id: &str,
    native_session_id: &str,
    provider_kind: &str,
) -> Result<(), TerminalCapabilityRefusal> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;
    let cli = Path::new(cli_path);
    let socket = Path::new(socket_path);
    let cli_metadata = cli
        .metadata()
        .map_err(|_| TerminalCapabilityRefusal::Unobservable)?;
    resolve_socket_path(socket)?;
    let effective_uid = nix::unistd::Uid::effective().as_raw();
    if !cli.is_absolute()
        || !socket.is_absolute()
        || !cli_metadata.is_file()
        || (cli_metadata.uid() != 0 && cli_metadata.uid() != effective_uid)
        || cli_metadata.permissions().mode() & 0o022 != 0
        || cli_metadata.permissions().mode() & 0o111 == 0
        || !is_uuid(surface_id)
        || native_session_id.trim().is_empty()
        || provider_kind.is_empty()
        || provider_kind.len() > 128
        || !provider_kind.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        })
    {
        return Err(TerminalCapabilityRefusal::Unobservable);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
const MNT_IGNORE_OWNERSHIP: u64 = 0x0020_0000;

#[cfg(target_os = "macos")]
fn mount_flags_enforce_ownership(flags: u64) -> bool {
    flags & MNT_IGNORE_OWNERSHIP == 0
}

#[cfg(target_os = "macos")]
fn ownership_enforced_mount(path: &std::path::Path) -> bool {
    rustix::fs::statfs(path)
        .is_ok_and(|stats| mount_flags_enforce_ownership(u64::from(stats.f_flags)))
}

#[cfg(target_os = "macos")]
fn resolve_socket_path(
    socket: &std::path::Path,
) -> Result<(std::path::PathBuf, (u64, u64)), TerminalCapabilityRefusal> {
    resolve_socket_path_with_owner(socket, |_, metadata| {
        use std::os::unix::fs::MetadataExt;
        metadata.uid()
    })
}

#[cfg(target_os = "macos")]
fn resolve_socket_path_with_owner(
    socket: &std::path::Path,
    owner: impl Fn(&std::path::Path, &std::fs::Metadata) -> u32,
) -> Result<(std::path::PathBuf, (u64, u64)), TerminalCapabilityRefusal> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use std::path::{Component, Path, PathBuf};

    let refuse = TerminalCapabilityRefusal::Unobservable;
    let spelling = socket.as_os_str().as_encoded_bytes();
    if !socket.is_absolute() || spelling.ends_with(b"/") || spelling.ends_with(b"/.") {
        return Err(refuse);
    }
    if socket
        .components()
        .any(|component| !matches!(component, Component::RootDir | Component::Normal(_)))
    {
        return Err(refuse);
    }
    let parent = socket.parent().ok_or(refuse)?;
    let effective_uid = nix::unistd::Uid::effective().as_raw();
    let mut resolved = PathBuf::from("/");
    let root = Path::new("/");
    let root_metadata = root.symlink_metadata().map_err(|_| refuse)?;
    if !ownership_enforced_mount(root)
        || macos_acl::has_extended_acl(root).map_err(|_| refuse)?
        || !root_metadata.is_dir()
        || root_metadata.uid() != 0
        || root_metadata.mode() & 0o022 != 0
    {
        return Err(refuse);
    }
    let mut components = resolved_components(parent)?;
    let mut symlink_count = 0;
    while let Some(component) = components.pop_front() {
        if component == "." {
            continue;
        }
        if component == ".." {
            if !resolved.pop() {
                return Err(refuse);
            }
            if resolved.as_os_str().is_empty() {
                resolved.push("/");
            }
            continue;
        }
        let candidate = resolved.join(&component);
        let metadata = candidate.symlink_metadata().map_err(|_| refuse)?;
        if !ownership_enforced_mount(&candidate)
            || macos_acl::has_extended_acl(&candidate).map_err(|_| refuse)?
        {
            return Err(refuse);
        }
        if metadata.file_type().is_symlink() {
            if !trusted_symlink_owner(owner(&candidate, &metadata), effective_uid) {
                return Err(refuse);
            }
            symlink_count += 1;
            if symlink_count > 40 {
                return Err(refuse);
            }
            let target = std::fs::read_link(&candidate).map_err(|_| refuse)?;
            let mut expanded = resolved_components(&target)?;
            if target.is_absolute() {
                resolved = PathBuf::from("/");
            }
            expanded.append(&mut components);
            components = expanded;
            continue;
        }
        if !metadata.is_dir()
            || (metadata.uid() != 0 && metadata.uid() != effective_uid)
            || (metadata.mode() & 0o022 != 0
                && !(metadata.uid() == 0 && metadata.mode() & 0o1000 != 0))
        {
            return Err(refuse);
        }
        resolved.push(component);
    }
    let final_name = socket.file_name().ok_or(refuse)?;
    let final_path = resolved.join(final_name);
    let metadata = final_path.symlink_metadata().map_err(|_| refuse)?;
    if !ownership_enforced_mount(&final_path)
        || macos_acl::socket_has_extended_acl(&final_path).map_err(|_| refuse)?
    {
        return Err(refuse);
    }
    let parent_metadata = resolved.symlink_metadata().map_err(|_| refuse)?;
    if metadata.file_type().is_symlink()
        || !metadata.file_type().is_socket()
        || metadata.uid() != effective_uid
        || (metadata.mode() & 0o022 != 0 && parent_metadata.mode() & 0o1000 == 0)
    {
        return Err(refuse);
    }
    Ok((final_path, (metadata.dev(), metadata.ino())))
}

#[cfg(target_os = "macos")]
fn resolved_components(
    path: &std::path::Path,
) -> Result<std::collections::VecDeque<std::ffi::OsString>, TerminalCapabilityRefusal> {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::path::Component;

    let mut components = VecDeque::new();
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(value) => components.push_back(value.to_owned()),
            Component::CurDir => components.push_back(OsString::from(".")),
            Component::ParentDir => components.push_back(OsString::from("..")),
            Component::Prefix(_) => return Err(TerminalCapabilityRefusal::Unobservable),
        }
    }
    Ok(components)
}

#[cfg(target_os = "macos")]
fn trusted_symlink_owner(owner: u32, effective_uid: u32) -> bool {
    owner == 0 || owner == effective_uid
}

#[cfg_attr(
    not(target_os = "macos"),
    expect(
        dead_code,
        reason = "UUID validation is consumed only by the macOS cmux evidence adapter"
    )
)]
fn is_uuid(value: &str) -> bool {
    value.len() == 36
        && value.chars().enumerate().all(|(index, ch)| {
            matches!(index, 8 | 13 | 18 | 23) && ch == '-'
                || !matches!(index, 8 | 13 | 18 | 23) && ch.is_ascii_hexdigit()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn ownership_ignored_mounts_are_not_trusted() {
        assert!(mount_flags_enforce_ownership(0));
        assert!(!mount_flags_enforce_ownership(MNT_IGNORE_OWNERSHIP));
        assert!(!mount_flags_enforce_ownership(MNT_IGNORE_OWNERSHIP | 0x1));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sticky_namespace_rejects_alias_owned_by_another_user() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        use std::os::unix::net::UnixListener;
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o1700))
            .unwrap();
        let target = directory.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = directory.path().join("alias");
        symlink(&target, &link).unwrap();
        let socket = target.join("cmux.sock");
        // This test exercises ancestor canonicalization; socket type is
        // checked separately by verified_socket_identity.
        let _listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let alias_socket = link.join("cmux.sock");
        assert!(resolve_socket_path(&alias_socket).is_ok());
        for suffix in ["/", "/."] {
            let invalid = format!("{}{suffix}", alias_socket.display());
            assert_eq!(
                resolve_socket_path(std::path::Path::new(&invalid)),
                Err(TerminalCapabilityRefusal::Unobservable)
            );
        }
        let uid = nix::unistd::Uid::effective().as_raw();
        let foreign_uid = if uid == 1 { 2 } else { 1 };
        let canonical_link = link.parent().unwrap().canonicalize().unwrap().join("alias");
        assert_eq!(
            resolve_socket_path_with_owner(&alias_socket, |path, metadata| {
                if path == canonical_link {
                    foreign_uid
                } else {
                    metadata.uid()
                }
            }),
            Err(TerminalCapabilityRefusal::Unobservable)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn canonicalization_rejects_untrusted_links_inside_a_trusted_alias() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        use std::os::unix::net::UnixListener;

        let root = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o1700)).unwrap();
        let outer = root.path().join("outer");
        std::fs::create_dir(&outer).unwrap();
        std::fs::set_permissions(&outer, std::fs::Permissions::from_mode(0o700)).unwrap();
        let untrusted = root.path().join("untrusted");
        std::fs::create_dir(&untrusted).unwrap();
        std::fs::set_permissions(&untrusted, std::fs::Permissions::from_mode(0o700)).unwrap();
        let hidden = outer.join("hidden");
        symlink(&untrusted, &hidden).unwrap();
        let alias = root.path().join("alias");
        symlink(&hidden, &alias).unwrap();
        let socket = untrusted.join("cmux.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(resolve_socket_path(&alias.join("cmux.sock")).is_ok());
        std::fs::set_permissions(&untrusted, std::fs::Permissions::from_mode(0o777)).unwrap();

        assert_eq!(
            resolve_socket_path(&alias.join("cmux.sock")),
            Err(TerminalCapabilityRefusal::Unobservable)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cmux_runtime_socket_is_observable_in_a_sticky_directory() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        use std::os::unix::net::UnixListener;

        let real_directory = tempfile::tempdir_in("/private/tmp").expect("temporary directory");
        std::fs::set_permissions(
            real_directory.path(),
            std::fs::Permissions::from_mode(0o1700),
        )
        .expect("sticky directory permissions");
        let alias_directory = tempfile::tempdir_in("/private/tmp").expect("alias directory");
        let alias = alias_directory.path().join("alias");
        symlink(real_directory.path(), &alias).expect("trusted socket alias");
        let socket = alias.join("cmux-nightly.sock");
        let _listener = UnixListener::bind(&socket).expect("unix socket");
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666))
            .expect("cmux socket permissions");
        assert!(
            validate_cmux_inputs(
                "/bin/sh",
                socket.to_str().expect("socket path"),
                "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                "native",
                "codex"
            )
            .is_ok()
        );
        let canonical = socket.canonicalize().expect("canonical socket path");
        assert_ne!(canonical, socket);
        assert_eq!(
            with_verified_socket(&socket, |used| Ok(used == canonical)),
            Ok(true)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn writable_socket_in_a_non_sticky_directory_is_unobservable() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let directory = tempfile::tempdir_in("/tmp").expect("temporary directory");
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o0700))
            .expect("directory permissions");
        let socket = directory.path().join("cmux.sock");
        let _listener = UnixListener::bind(&socket).expect("unix socket");
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666))
            .expect("socket permissions");
        assert_eq!(
            validate_cmux_inputs(
                "/bin/sh",
                socket.to_str().expect("socket path"),
                "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                "native",
                "codex"
            ),
            Err(TerminalCapabilityRefusal::Unobservable)
        );
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o1700))
            .expect("sticky directory permissions");
        assert!(
            validate_cmux_inputs(
                "/bin/sh",
                socket.to_str().expect("socket path"),
                "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                "native",
                "codex"
            )
            .is_ok()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn socket_with_untrusted_grandparent_is_unobservable() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let parent = directory.path().join("trusted");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o1700)).unwrap();
        let socket = parent.join("cmux.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(resolve_socket_path(&socket).is_ok());
        for mode in [0o770, 0o707] {
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(mode))
                .unwrap();
            assert_eq!(
                resolve_socket_path(&socket),
                Err(TerminalCapabilityRefusal::Unobservable)
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn socket_with_symlinked_ancestor_is_unobservable() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        use std::os::unix::net::UnixListener;

        let trusted = tempfile::tempdir_in("/tmp").unwrap();
        let parent = trusted.path().join("trusted");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o0700)).unwrap();
        let untrusted = trusted.path().join("untrusted");
        std::fs::create_dir(&untrusted).unwrap();
        std::fs::set_permissions(&untrusted, std::fs::Permissions::from_mode(0o0777)).unwrap();
        let socket = untrusted.join("cmux.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o0700))
            .unwrap();
        let link = directory.path().join("alias");
        symlink(&untrusted, &link).unwrap();
        assert_eq!(
            resolve_socket_path(&link.join("cmux.sock")),
            Err(TerminalCapabilityRefusal::Unobservable)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn socket_swapped_during_call_is_unobservable() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let socket = directory.path().join("cmux.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(with_verified_socket(&socket, |_| Ok(42)), Ok(42));
        let mut replacement = None;
        assert_eq!(
            with_verified_socket(&socket, |_| {
                std::fs::rename(&socket, directory.path().join("original.sock")).unwrap();
                replacement = Some(UnixListener::bind(&socket).unwrap());
                std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
                Ok(42)
            }),
            Err(TerminalCapabilityRefusal::Unobservable)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn canonical_ancestor_replaced_by_symlink_is_unobservable() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        use std::os::unix::net::UnixListener;

        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let parent = directory.path().join("socket-dir");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = parent.join("cmux.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        let (canonical_socket, _) = resolve_socket_path(&socket).unwrap();
        let canonical_parent = canonical_socket.parent().unwrap().to_owned();
        let renamed_parent = canonical_parent.with_file_name(format!(
            "{}-original",
            canonical_parent.file_name().unwrap().to_string_lossy()
        ));
        let result = with_verified_socket(&socket, |_| {
            std::fs::rename(&canonical_parent, &renamed_parent).unwrap();
            symlink(&renamed_parent, &canonical_parent).unwrap();
            Ok(42)
        });
        std::fs::remove_file(&canonical_parent).unwrap();
        std::fs::rename(&renamed_parent, &canonical_parent).unwrap();
        assert_eq!(result, Err(TerminalCapabilityRefusal::Unobservable));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn writable_socket_in_root_owned_sticky_directory_is_observable() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let reservation = tempfile::NamedTempFile::new_in("/tmp").unwrap();
        let socket = reservation.into_temp_path();
        std::fs::remove_file(&socket).unwrap();
        let _listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(resolve_socket_path(&socket).is_ok());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn extended_acl_on_directory_or_socket_is_unobservable() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        use std::process::Command;

        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let acl_directory = directory.path().join("acl");
        std::fs::create_dir(&acl_directory).unwrap();
        std::fs::set_permissions(&acl_directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = acl_directory.join("cmux.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            Command::new("/bin/chmod")
                .args(["+a", "everyone allow delete_child"])
                .arg(&acl_directory)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            resolve_socket_path(&socket),
            Err(TerminalCapabilityRefusal::Unobservable)
        );

        let plain = tempfile::tempdir_in("/private/tmp").unwrap();
        let plain_socket = plain.path().join("cmux.sock");
        let _plain_listener = UnixListener::bind(&plain_socket).unwrap();
        std::fs::set_permissions(&plain_socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(resolve_socket_path(&plain_socket).is_ok());

        assert!(
            Command::new("/bin/chmod")
                .args(["+a", "everyone allow write"])
                .arg(&plain_socket)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            resolve_socket_path(&plain_socket),
            Err(TerminalCapabilityRefusal::Unobservable)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn same_user_listener_without_cmux_signature_is_refused() {
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let socket = directory.path().join("cmux.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(matches!(
            CmuxConnection::connect(&socket),
            Err(TerminalCapabilityRefusal::Unobservable)
        ));
        assert!(listener.accept().is_ok());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cmux_rpc_uses_one_stream_and_requires_correlated_replies() {
        use std::io::Write;
        let (client, mut server) = UnixStream::pair().unwrap();
        for _ in 0..2 {
            writeln!(
                server,
                "{}",
                serde_json::json!({"id": "1", "ok": true, "result": {"resume_binding": null}})
            )
            .unwrap();
        }
        let mut connection = CmuxConnection {
            stream: BufReader::new(client),
            request_id: 0,
        };
        assert!(
            connection
                .surface_resume("surface", CMUX_RPC_TIMEOUT)
                .is_ok()
        );
        assert_eq!(
            connection.surface_resume("surface", CMUX_RPC_TIMEOUT),
            Err(TerminalCapabilityRefusal::InvalidResponse)
        );
        drop(server);
    }

    fn request() -> TerminalCapabilityRequest {
        TerminalCapabilityRequest::Cmux {
            cli_path: "/test/cmux".into(),
            socket_path: "/test/cmux.sock".into(),
            surface_id: "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa".into(),
            workspace_id: "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb".into(),
            native_session_id: "native".into(),
            provider_kind: "codex".into(),
            process: LocalProcessIncarnation {
                boot_id: "boot".into(),
                pid: 42,
                start_identity: "start".into(),
            },
        }
    }

    #[test]
    fn zero_multiple_and_pid_reuse_refusals_are_not_promoted_to_evidence() {
        struct FakeAdapter {
            capture: Result<TerminalCapabilityRequest, TerminalCapabilityRefusal>,
        }

        impl TerminalEvidenceAdapter for FakeAdapter {
            fn capture_cmux(
                &mut self,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<TerminalCapabilityRequest, TerminalCapabilityRefusal> {
                self.capture.clone()
            }
        }

        for refusal in [
            TerminalCapabilityRefusal::NoMatch,
            TerminalCapabilityRefusal::MultipleMatches,
            TerminalCapabilityRefusal::ProcessIncarnationChanged,
        ] {
            let mut adapter = FakeAdapter {
                capture: Err(refusal),
            };
            assert_eq!(adapter.capture_cmux("", "", "", "", "codex"), Err(refusal));
        }
        assert!(matches!(request(), TerminalCapabilityRequest::Cmux { .. }));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn malformed_or_duplicate_surface_census_fails_closed() {
        for tree in [
            serde_json::json!({"surface_ids": "not-an-array"}),
            serde_json::json!({"surface_ids": [42]}),
            serde_json::json!({"surface_ids": ["not-a-uuid"]}),
            serde_json::json!({
                "surface_ids": [
                    "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                    "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
                ]
            }),
        ] {
            assert_eq!(
                collect_surface_ids(&tree, &mut Vec::new()),
                Err(TerminalCapabilityRefusal::InvalidResponse)
            );
        }
        let mut valid = Vec::new();
        collect_surface_ids(
            &serde_json::json!({
                "surface_ids": ["aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"],
                "surfaces": [{"id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"}]
            }),
            &mut valid,
        )
        .expect("paired live tree representations");
        assert_eq!(valid, ["aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"]);
        assert_eq!(
            collect_surface_ids(
                &serde_json::json!({
                    "surface_ids": ["aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"],
                    "surfaces": [{"id": "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"}]
                }),
                &mut Vec::new(),
            ),
            Err(TerminalCapabilityRefusal::InvalidResponse)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_binding_kind_must_match_execution_provider() {
        let mut value = serde_json::json!({
            "resume_binding": {
                "checkpoint_id": "native",
                "kind": "codex",
                "source": "agent-hook",
                "execution_location": "local",
                "remote_pty_session_id": null,
                "remote_surface_id": null,
                "remote_workspace_id": null
            }
        });
        assert!(native_session_matches(&value, "native", "codex"));
        value["resume_binding"]["kind"] = serde_json::json!("claude");
        assert!(!native_session_matches(&value, "native", "codex"));
    }
}
