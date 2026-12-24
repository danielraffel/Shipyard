//! Delivery over cmux: `cmux agent message` on this host, or over ssh on
//! another, with the body always on stdin (never inside a quoted argument a
//! remote shell could expand).
//!
//! A host can run cmux NIGHTLY (`/tmp/cmux-nightly.sock`) and stable cmux
//! (its default socket) at once, and a surface belongs to exactly one of
//! them. Existence is proven with `read-screen --surface`, which fails with
//! "Surface not found" on a socket that does not own the surface;
//! `identify` cannot prove it (it reports the focused surface). The socket
//! that worked is remembered and tried first next time.

use std::collections::BTreeMap;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::config::{Address, HostRoute, RelayConfig};

/// Sender name cmux shows on a relayed message.
pub(crate) const FROM: &str = "shipyard-relay";

/// What one cmux invocation returned.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CmuxResult {
    pub(crate) ok: bool,
    pub(crate) deadline_before_launch: bool,
    pub(crate) failed_before_launch: bool,
    pub(crate) output: String,
}

/// Runs cmux on a host. The production runner spawns processes; tests
/// script the answers.
pub(crate) trait CmuxRunner {
    /// Run `cmux <args>` on `route`, with `stdin` when given.
    fn run(
        &self,
        route: &HostRoute,
        args: &[String],
        stdin: Option<&str>,
        deadline: Option<Instant>,
    ) -> CmuxResult;

    fn run_role_resolver(
        &self,
        _route: &HostRoute,
        _command: &str,
        _role: &str,
        _deadline: Option<Instant>,
    ) -> CmuxResult {
        CmuxResult {
            ok: false,
            deadline_before_launch: false,
            failed_before_launch: true,
            output: "role resolver is unavailable".to_owned(),
        }
    }
}

/// Quote `text` for a POSIX shell.
pub(crate) fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

fn ssh_binary() -> std::path::PathBuf {
    ["/usr/bin/ssh", "/bin/ssh"]
        .into_iter()
        .map(std::path::PathBuf::from)
        .find(|path| path.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from("ssh"))
}

/// The argv the production runner spawns for `args` on `route`.
pub(crate) fn command_line(route: &HostRoute, args: &[String]) -> Vec<String> {
    match &route.ssh {
        None => std::iter::once(route.cmux.clone())
            .chain(args.iter().cloned())
            .collect(),
        Some(destination) => {
            let remote = std::iter::once(route.cmux.as_str())
                .chain(args.iter().map(String::as_str))
                .map(sh_quote)
                .collect::<Vec<_>>()
                .join(" ");
            vec![
                ssh_binary().to_string_lossy().into_owned(),
                "-o".to_owned(),
                "BatchMode=yes".to_owned(),
                "-o".to_owned(),
                "ConnectTimeout=8".to_owned(),
                destination.clone(),
                remote,
            ]
        }
    }
}

/// Spawns cmux (locally or over ssh) under a deadline.
pub(crate) struct ProcessRunner {
    pub(crate) timeout: Duration,
}

impl CmuxRunner for ProcessRunner {
    fn run(
        &self,
        route: &HostRoute,
        args: &[String],
        stdin: Option<&str>,
        deadline: Option<Instant>,
    ) -> CmuxResult {
        let command_argv = command_line(route, args);
        let mut command = Command::new(&command_argv[0]);
        command.args(&command_argv[1..]);
        let timeout = Instant::now() + self.timeout;
        let deadline = deadline.map_or(timeout, |deadline| deadline.min(timeout));
        let label = format!("cmux on {}", route.name);
        let result = match stdin {
            #[cfg(unix)]
            Some(text) => crate::process::run_output_with_input_until(
                &mut command,
                text.as_bytes(),
                deadline,
                label,
            ),
            #[cfg(not(unix))]
            Some(_) => {
                return CmuxResult {
                    ok: false,
                    deadline_before_launch: false,
                    failed_before_launch: true,
                    output: "stdin delivery needs a unix host".to_owned(),
                };
            }
            None => {
                command.stdin(Stdio::null());
                crate::process::run_output_until(&mut command, deadline, label)
            }
        };
        match result {
            Ok(output) => CmuxResult {
                ok: output.status.success(),
                deadline_before_launch: false,
                failed_before_launch: false,
                output: format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                ),
            },
            Err(error) => CmuxResult {
                ok: false,
                deadline_before_launch: matches!(
                    error,
                    crate::process::BoundedOutputError::TimedOut {
                        launched: false,
                        ..
                    }
                ),
                failed_before_launch: matches!(
                    error,
                    crate::process::BoundedOutputError::Unreadable {
                        operation: "stdout capture"
                            | "stderr capture"
                            | "stdin capture"
                            | "stdin clone"
                            | "stdout clone"
                            | "stderr clone"
                            | "spawn",
                        ..
                    }
                ),
                output: error.to_string(),
            },
        }
    }

    fn run_role_resolver(
        &self,
        route: &HostRoute,
        command_name: &str,
        role: &str,
        deadline: Option<Instant>,
    ) -> CmuxResult {
        let command_argv = match &route.ssh {
            None => vec![command_name.to_owned(), role.to_owned()],
            Some(destination) => vec![
                ssh_binary().to_string_lossy().into_owned(),
                "-o".to_owned(),
                "BatchMode=yes".to_owned(),
                "-o".to_owned(),
                "ConnectTimeout=8".to_owned(),
                destination.clone(),
                format!("{} {}", sh_quote(command_name), sh_quote(role)),
            ],
        };
        let mut command = Command::new(&command_argv[0]);
        command.args(&command_argv[1..]).stdin(Stdio::null());
        let timeout = Instant::now() + self.timeout;
        let deadline = deadline.map_or(timeout, |end| end.min(timeout));
        match crate::process::run_output_until(
            &mut command,
            deadline,
            format!("role resolver on {}", route.name),
        ) {
            Ok(output) => {
                let ok = output.status.success();
                // A successful resolver's stdout is the target; its stderr is noise.
                let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
                if !ok {
                    text.push_str(&String::from_utf8_lossy(&output.stderr));
                }
                CmuxResult {
                    ok,
                    deadline_before_launch: false,
                    failed_before_launch: false,
                    output: text,
                }
            }
            Err(error) => CmuxResult {
                ok: false,
                deadline_before_launch: matches!(
                    error,
                    crate::process::BoundedOutputError::TimedOut {
                        launched: false,
                        ..
                    }
                ),
                failed_before_launch: matches!(
                    error,
                    crate::process::BoundedOutputError::Unreadable { .. }
                ),
                output: error.to_string(),
            },
        }
    }
}

fn socket_args(socket: &str) -> Vec<String> {
    if socket.is_empty() {
        Vec::new()
    } else {
        vec!["--socket".to_owned(), socket.to_owned()]
    }
}

/// `read-screen` for `surface` on `socket`: succeeds only where the surface
/// exists.
pub(crate) fn probe_args(socket: &str, surface: &str) -> Vec<String> {
    screen_args(socket, surface, "1")
}

pub(crate) fn tree_args(socket: &str) -> Vec<String> {
    let mut args = socket_args(socket);
    args.push("tree".to_owned());
    args
}

pub(super) fn screen_args(socket: &str, surface: &str, lines: &str) -> Vec<String> {
    let mut args = socket_args(socket);
    args.extend(
        ["read-screen", "--surface", surface, "--lines", lines]
            .iter()
            .map(|s| (*s).to_owned()),
    );
    args
}

/// `agent message` for `surface` on `socket`, body from stdin.
pub(crate) fn message_args(socket: &str, surface: &str) -> Vec<String> {
    let mut args = socket_args(socket);
    args.extend(
        ["agent", "message", surface, "--from", FROM, "--", "-"]
            .iter()
            .map(|s| (*s).to_owned()),
    );
    args
}

/// Remembered sockets, by `host surface`.
pub(crate) type Routes = BTreeMap<String, String>;

fn route_key(address: &Address) -> String {
    format!("{} {}", address.host, address.surface)
}

/// What looking for a surface found.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Located {
    /// On this socket.
    On(String),
    /// Every socket answered, and none has the surface: the session is over.
    Gone,
    /// No socket has it, but at least one could not answer (ssh down, cmux
    /// restarting, a timeout), so the session may still be there. Holds that
    /// failure.
    Unknown(String),
}

/// In the error for a surface every cmux socket on its host says is gone.
pub(crate) const NO_SOCKET: &str = "no cmux socket on";

/// cmux's own answer for a surface it does not have. A socket that is absent
/// prints `Socket not found`, which says nothing about the surface.
const SURFACE_NOT_FOUND: &str = "Surface not found";

/// The last 200 characters of a command's output.
fn tail(output: &str) -> String {
    let output = output.trim();
    let skip = output.chars().count().saturating_sub(200);
    output.chars().skip(skip).collect()
}

/// The socket on which `address`'s surface exists, trying the remembered
/// one, then the one its record named, then the configured order.
pub(crate) fn resolve(
    runner: &dyn CmuxRunner,
    config: &RelayConfig,
    local_host: &str,
    address: &Address,
    routes: &mut Routes,
) -> Option<String> {
    resolve_before(runner, config, local_host, address, routes, None)
}

pub(crate) fn resolve_before(
    runner: &dyn CmuxRunner,
    config: &RelayConfig,
    local_host: &str,
    address: &Address,
    routes: &mut Routes,
    deadline: Option<Instant>,
) -> Option<String> {
    match locate(runner, config, local_host, address, routes, deadline) {
        Located::On(socket) => Some(socket),
        Located::Gone | Located::Unknown(_) => None,
    }
}

fn locate(
    runner: &dyn CmuxRunner,
    config: &RelayConfig,
    local_host: &str,
    address: &Address,
    routes: &mut Routes,
    deadline: Option<Instant>,
) -> Located {
    if !config.knows_host(&address.host, local_host) {
        return Located::Unknown(format!("host {} is not in relay.hosts", address.host));
    }
    let route = config.route(&address.host, local_host);
    let key = route_key(address);
    let mut order: Vec<String> = Vec::new();
    for socket in routes
        .get(&key)
        .into_iter()
        .chain(address.socket.iter())
        .chain(config.sockets.iter())
    {
        if !order.contains(socket) {
            order.push(socket.clone());
        }
    }
    let mut unanswered = order.is_empty().then(|| "no cmux socket to ask".to_owned());
    for socket in order {
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return Located::Unknown(DEADLINE_SPENT.to_owned());
        }
        let probe = runner.run(
            &route,
            &probe_args(&socket, &address.surface),
            None,
            deadline,
        );
        if probe.ok {
            routes.insert(key, socket.clone());
            return Located::On(socket);
        }
        if !probe.output.contains(SURFACE_NOT_FOUND) {
            unanswered = Some(format!(
                "{}: {}",
                socket_label(&socket),
                tail(&probe.output)
            ));
        }
    }
    routes.remove(&key);
    unanswered.map_or(Located::Gone, Located::Unknown)
}

/// Human-readable name of a socket.
pub(crate) fn socket_label(socket: &str) -> String {
    if socket.is_empty() {
        "default socket".to_owned()
    } else {
        socket.to_owned()
    }
}

/// Send `text` to `address`. `Ok` names the transport that took it.
pub(crate) fn send(
    runner: &dyn CmuxRunner,
    config: &RelayConfig,
    local_host: &str,
    address: &Address,
    text: &str,
    routes: &mut Routes,
) -> Result<String, String> {
    send_before(
        runner,
        config,
        local_host,
        address,
        text,
        routes,
        SendGuard {
            deadline: None,
            before_send: &mut || Ok(()),
        },
    )
}

/// In the error for a message cmux ran and did not take.
pub(crate) const REFUSED: &str = "agent message failed";

pub(crate) const SEND_NOT_LAUNCHED: &str = "cmux message command could not start";

/// Returned only when the deadline prevents launching the send.
pub(crate) const DEADLINE_SPENT: &str = "steward pass time budget spent";

pub(crate) struct SendGuard<'a> {
    /// One deadline for resolution and delivery.
    pub(crate) deadline: Option<Instant>,
    /// Runs after socket resolution, before launching the message command.
    pub(crate) before_send: &'a mut dyn FnMut() -> Result<(), String>,
}

/// The delivery target the configured resolver names for `role`, resolved fresh on every send.
fn resolve_role(
    runner: &dyn CmuxRunner,
    config: &RelayConfig,
    local_host: &str,
    address: &Address,
    role: &str,
    deadline: Option<Instant>,
) -> Result<String, String> {
    if role.is_empty()
        || !role
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_-".contains(&byte))
    {
        return Err(format!(
            "{}/{}: unsafe role name",
            address.host, address.surface
        ));
    }
    let Some(command) = config.role_resolver.as_deref() else {
        return Err(format!(
            "{}/{}: no role_resolver configured",
            address.host, address.surface
        ));
    };
    let route = config.route(&address.host, local_host);
    let result = runner.run_role_resolver(&route, command, role, deadline);
    if result.deadline_before_launch {
        return Err(DEADLINE_SPENT.to_owned());
    }
    if !result.ok {
        let tail = tail(&result.output);
        return Err(format!(
            "{}/{}: {}",
            address.host,
            address.surface,
            if tail.is_empty() {
                "role resolver failed"
            } else {
                &tail
            }
        ));
    }
    let target = result.output.trim();
    if !crate::owner_registry::safe_value(target)
        || target.starts_with('-')
        || target.starts_with("role:")
    {
        return Err(format!(
            "{}/{}: role resolver returned unsafe target",
            address.host, address.surface
        ));
    }
    Ok(target.to_owned())
}

pub(crate) fn send_before(
    runner: &dyn CmuxRunner,
    config: &RelayConfig,
    local_host: &str,
    address: &Address,
    text: &str,
    routes: &mut Routes,
    guard: SendGuard<'_>,
) -> Result<String, String> {
    let SendGuard {
        deadline,
        before_send,
    } = guard;
    let deadline_spent = || deadline.is_some_and(|end| Instant::now() >= end);
    if deadline_spent() {
        return Err(DEADLINE_SPENT.to_owned());
    }
    if super::refuses_verdict_text(text) {
        return Err("refused: the message contains verdict text".to_owned());
    }
    if !crate::owner_registry::safe_value(&address.surface)
        || !crate::owner_registry::safe_value(&address.host)
    {
        return Err(format!(
            "unsafe address {}/{}",
            address.host, address.surface
        ));
    }
    if !config.knows_host(&address.host, local_host) {
        return Err(format!(
            "{}/{}: host {} is not this host and not in relay.hosts",
            address.host, address.surface, address.host
        ));
    }
    let mut resolved = address.clone();
    if let Some(role) = address.surface.strip_prefix("role:") {
        resolved.surface = resolve_role(runner, config, local_host, address, role, deadline)?;
    }
    let located = locate(runner, config, local_host, &resolved, routes, deadline);
    if deadline_spent() {
        return Err(DEADLINE_SPENT.to_owned());
    }
    let socket = match located {
        Located::On(socket) => socket,
        Located::Gone => {
            return Err(format!(
                "{}/{}: {NO_SOCKET} {} knows this surface (session closed or moved)",
                resolved.host, resolved.surface, resolved.host
            ));
        }
        Located::Unknown(why) => {
            return Err(format!(
                "{}/{}: could not check this surface, its session may still be running ({why})",
                resolved.host, resolved.surface
            ));
        }
    };
    let route = config.route(&resolved.host, local_host);
    let args = message_args(&socket, &resolved.surface);
    before_send()?;
    if deadline_spent() {
        return Err(DEADLINE_SPENT.to_owned());
    }
    let result = runner.run(&route, &args, Some(text), deadline);
    if result.deadline_before_launch {
        return Err(DEADLINE_SPENT.to_owned());
    }
    if result.failed_before_launch {
        return Err(SEND_NOT_LAUNCHED.to_owned());
    }
    if result.ok {
        Ok(format!(
            "cmux {} {} via {}{}",
            resolved.host,
            resolved.surface,
            socket_label(&socket),
            if route.ssh.is_some() { " over ssh" } else { "" }
        ))
    } else {
        routes.remove(&route_key(&resolved));
        let tail = tail(&result.output);
        Err(format!(
            "{}/{}: {REFUSED}: {tail}",
            address.host, address.surface
        ))
    }
}
