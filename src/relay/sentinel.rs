use std::collections::{BTreeSet, btree_map::Entry};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::config::{Address, RelayConfig};
use super::pass::RelayState;
use super::transport::{CmuxRunner, message_args, resolve_before, screen_args, tree_args};
use super::waits;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Agent {
    pub(crate) goal: String,
    pub(crate) socket: Option<String>,
    #[serde(default)]
    pub(crate) host: Option<String>,
    pub(crate) notified: Option<String>,
}

const HANDLERS: &[(&str, &str, &str)] = &[
    (
        "owner-only",
        "owner decision|owner approval|owner-only|third-party upstream|needs credentials|account login",
        "File one owner-decision ask with the exact action the owner needs to take. Continue independent work.",
    ),
    (
        "red/hold",
        "red check|red ci|failed check|merge conflict|is dirty|review hold|on hold",
        "Check the current head and repair claim. If unclaimed, claim the repair and verify the fix.",
    ),
    (
        "review/admission",
        "independent verdict|review verdict|reviewer approval|maintainer admission|merge queue|waiting on review|waiting for review",
        "Check the PR's next action. Continue independent work while review and admission proceed.",
    ),
    (
        "dependency",
        "no forge checkout|missing infrastructure|infrastructure paths|until|dependency|release publication",
        "Register the dependency with shipyard wait-for. File an issue for missing infrastructure and continue independent work.",
    ),
    (
        "capacity",
        "capacity|no runner|no gate host|no gate slot|lease timeout|host is full",
        "Commit the verified work and request a gate ticket for that head. Continue independent work.",
    ),
];

fn classify(turn: &str) -> Option<(&'static str, &'static str)> {
    static BLOCKER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(blocked|cannot complete|can't complete|waiting (on|for)|stalled|until\b[^.!?]*\blands?)\b").unwrap()
    });
    static TRACKED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(wait-[1-9][0-9]*|gate-[1-9][0-9]*|gate ticket [A-Za-z0-9_-]*[0-9][A-Za-z0-9_-]*|owner-decision (ask|issue) #?[1-9][0-9]*|owner-decision (ask|issue) https://github\.com/[^ ]+/issues/[1-9][0-9]*)\b").unwrap()
    });
    let text = turn
        .to_ascii_lowercase()
        .replace("not blocked", "")
        .replace("no longer blocked", "");
    if !BLOCKER.is_match(&text) || TRACKED.is_match(&text) {
        return None;
    }
    Some(HANDLERS.iter().find(|(_, patterns, _)| patterns.split('|').any(|pattern| text.contains(pattern))).map_or(("unknown", "Name the exact blocker and the next action. Record a wait ID, gate ticket or owner-decision ask if you need to pause."), |(kind, _, action)| (*kind, *action)))
}

fn last_turn(screen: &str) -> Option<String> {
    let mut lines = screen.lines().map(str::trim).rev();
    let prompt = lines.find(|line| line.starts_with(['›', '❯']))?;
    if prompt.chars().skip(1).any(|c| !c.is_whitespace()) {
        return None;
    }
    let mut body = Vec::new();
    for line in lines {
        if line.starts_with(['›', '❯']) {
            return None;
        }
        if let Some(first) = line.strip_prefix("• ").or_else(|| line.strip_prefix("● ")) {
            body.push(first);
            body.reverse();
            return Some(body.join(" "));
        }
        if !line.is_empty() && !line.starts_with(['─', '╭', '╰']) {
            body.push(line);
        }
    }
    None
}

fn tree_surfaces(tree: &str) -> Vec<String> {
    static SURFACE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"surface[:= ]([A-Za-z0-9_-]+)").unwrap());
    tree.lines()
        .filter_map(|line| SURFACE.captures(line).map(|capture| capture[1].to_owned()))
        .collect()
}

fn screen_is_stalled(screen: &str) -> bool {
    let tail = screen
        .lines()
        .filter(|line| !line.trim().is_empty())
        .rev()
        .take(5);
    tail.clone().any(|line| {
        let lower = line.to_ascii_lowercase();
        (lower.contains("goal stalled") || lower.contains("goal is blocked"))
            && lower.contains("/goal resume")
    }) || last_turn(screen).is_some_and(|turn| classify(&turn).is_some())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PrDisposition {
    Finished,
    Pending,
    NeedsRepair,
    Unknown,
}

fn pr_reference(turn: &str, configured_repos: &[String]) -> Option<(String, u32)> {
    static PR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)#([1-9][0-9]*)\b").unwrap()
    });
    static NUMBERED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\bPR\s+#?([1-9][0-9]*)\b").unwrap());
    if let Some(found) = PR.captures(turn) {
        return Some((found[1].to_owned(), found[2].parse().ok()?));
    }
    let number = NUMBERED.captures(turn)?.get(1)?.as_str().parse().ok()?;
    (configured_repos.len() == 1).then(|| (configured_repos[0].clone(), number))
}

fn pr_disposition(raw: &str) -> PrDisposition {
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return PrDisposition::Unknown;
    };
    if value.get("mergedAt").is_some_and(|v| !v.is_null())
        || value.get("merged").and_then(Value::as_bool) == Some(true)
    {
        return PrDisposition::Finished;
    }
    let Some(checks) = value.get("statusCheckRollup").and_then(Value::as_array) else {
        return PrDisposition::Unknown;
    };
    if checks.iter().any(|check| {
        check
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| matches!(s, "IN_PROGRESS" | "QUEUED" | "PENDING" | "WAITING"))
    }) {
        return PrDisposition::Pending;
    }
    if !checks.is_empty()
        && checks.iter().all(|check| {
            check
                .get("conclusion")
                .and_then(Value::as_str)
                .is_some_and(|s| matches!(s, "SUCCESS" | "NEUTRAL" | "SKIPPED"))
        })
    {
        return PrDisposition::Finished;
    }
    if checks.iter().any(|check| {
        check
            .get("conclusion")
            .and_then(Value::as_str)
            .is_some_and(|s| matches!(s, "FAILURE" | "CANCELLED" | "TIMED_OUT" | "ACTION_REQUIRED"))
    }) {
        return PrDisposition::NeedsRepair;
    }
    PrDisposition::Unknown
}

fn register_key(host: &str, surface: &str) -> String {
    format!("{host}/{surface}")
}

type GhReader<'a> = dyn Fn(&[String]) -> Result<String, String> + 'a;

#[allow(clippy::too_many_lines)]
pub(crate) fn pass(
    dir: &std::path::Path,
    runner: &dyn CmuxRunner,
    config: &RelayConfig,
    host: &str,
    state: &mut RelayState,
    log: &mut Vec<Value>,
    gh: Option<&GhReader<'_>>,
) {
    let mut agents = match waits::agents(dir) {
        Ok(agents) => agents,
        Err(error) => {
            log.push(json!({"kind":"wait_registry_error","error":error}));
            return;
        }
    };
    let hosts = std::iter::once(host.to_owned())
        .chain(config.hosts.keys().cloned())
        .collect::<BTreeSet<_>>();
    let deadline = Instant::now() + Duration::from_secs(5);

    for fleet_host in hosts {
        // Give every configured host its own slice. A slow SSH route must not
        // consume the pass budget before another host gets a screen read.
        let host_deadline = (Instant::now() + Duration::from_secs(1)).min(deadline);
        let route = config.route(&fleet_host, host);
        let mut attempted_tree_read = false;
        let mut tree_ok = false;
        for socket in &config.sockets {
            if Instant::now() >= host_deadline {
                break;
            }
            attempted_tree_read = true;
            let result = runner.run(&route, &tree_args(socket), None, Some(host_deadline));
            if result.ok {
                tree_ok = true;
                for surface in tree_surfaces(&result.output).into_iter().take(8) {
                    let screen = runner.run(
                        &route,
                        &screen_args(socket, &surface, "12"),
                        None,
                        Some(host_deadline),
                    );
                    if !screen.ok || !screen_is_stalled(&screen.output) {
                        continue;
                    }
                    let key = register_key(&fleet_host, &surface);
                    if let Entry::Vacant(entry) = agents.entry(key) {
                        let agent = Agent {
                            goal: "auto-discovered stalled goal".to_owned(),
                            socket: Some(socket.clone()),
                            host: Some(fleet_host.clone()),
                            notified: None,
                        };
                        if waits::set_agent(dir, entry.key().clone(), agent.clone()).is_ok() {
                            entry.insert(agent);
                        }
                    }
                }
            }
        }
        if tree_ok {
            state.sentinel_unreachable_hosts.remove(&fleet_host);
        } else if attempted_tree_read && !state.sentinel_unreachable_hosts.contains(&fleet_host) {
            state.sentinel_unreachable_hosts.insert(fleet_host.clone());
            log.push(json!({"kind":"agent_host_unreachable","host":fleet_host}));
        }
    }

    for (key, agent) in agents {
        if Instant::now() >= deadline {
            break;
        }
        let (fleet_host, surface) = key.split_once('/').map_or(
            (
                agent.host.as_deref().unwrap_or(host).to_owned(),
                key.as_str(),
            ),
            |(h, s)| (h.to_owned(), s),
        );
        let address = Address {
            host: fleet_host.clone(),
            surface: surface.to_owned(),
            socket: agent.socket.clone(),
        };
        let Some(socket) = resolve_before(
            runner,
            config,
            host,
            &address,
            &mut state.routes,
            Some(deadline),
        ) else {
            continue;
        };
        let screen = runner.run(
            &config.route(&fleet_host, host),
            &screen_args(&socket, surface, "35"),
            None,
            Some(deadline),
        );
        let Some(turn) = screen.ok.then(|| last_turn(&screen.output)).flatten() else {
            continue;
        };
        let fingerprint = format!("{:x}", Sha256::digest(turn.as_bytes()));
        let Some((kind, mut action)) =
            classify(&turn).filter(|_| agent.notified.as_deref() != Some(&fingerprint))
        else {
            continue;
        };
        if let (Some(gh), Some((repo, pr))) = (gh, pr_reference(&turn, &config.repos)) {
            let args = [
                "pr",
                "view",
                &pr.to_string(),
                "--repo",
                &repo,
                "--json",
                "mergedAt,headRefOid,statusCheckRollup,reviewDecision",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
            match gh(&args).map(|raw| pr_disposition(&raw)) {
                Ok(PrDisposition::Finished) => {
                    action = "Check the PR state before reporting a merge. Green checks alone do not confirm admission.";
                }
                Ok(PrDisposition::Pending) => {
                    let _ = waits::record_check_wait(
                        dir,
                        &repo,
                        pr,
                        &key,
                        "Resume when the pull request checks finish.",
                    );
                    log.push(json!({"kind":"agent_stall_wait","surface":surface,"host":fleet_host,"repo":repo,"pr":pr}));
                    continue;
                }
                _ => {}
            }
        }
        if Instant::now() < deadline && waits::reserve_stall(dir, &key, agent, fingerprint).is_ok()
        {
            let message = format!("Shipyard stall sentinel ({kind}). {action}");
            let sent = runner
                .run(
                    &config.route(&fleet_host, host),
                    &message_args(&socket, surface),
                    Some(&message),
                    Some(deadline),
                )
                .ok;
            log.push(json!({"kind":"agent_stall","handler":kind,"host":fleet_host,"surface":surface,"delivered":sent}));
        }
    }
}

#[cfg(test)]
#[test]
fn classifies_untracked_blockers_in_the_last_turn() {
    for (turn, kind) in [
        (
            "M1 has capacity but no Forge checkout. The goal is blocked.",
            Some("dependency"),
        ),
        (
            "Fleet enrollment and release publication cannot complete until those infrastructure paths land.",
            Some("dependency"),
        ),
        (
            "blocked on external gates: the workflow PR needs an independent verdict",
            Some("review/admission"),
        ),
        ("Blocked, no gate slot is available.", Some("capacity")),
        ("Blocked by a red check.", Some("red/hold")),
        ("Blocked on an owner decision.", Some("owner-only")),
        ("I cannot complete the task.", Some("unknown")),
        ("Blocked on the merge queue. Registered wait-42.", None),
        ("Not blocked by capacity.", None),
        ("The tests passed.", None),
    ] {
        assert_eq!(classify(turn).map(|(kind, _)| kind), kind, "{turn}");
    }
    assert_eq!(last_turn("• Blocked by CI\n› New task"), None);
    assert_eq!(
        last_turn("• Blocked by CI\n› Do the next item\n• Finished\n›").as_deref(),
        Some("Finished")
    );
    assert_eq!(
        pr_disposition(r#"{"statusCheckRollup":[{"status":"COMPLETED","conclusion":"SUCCESS"}]}"#),
        PrDisposition::Finished
    );
    assert_eq!(
        pr_disposition(r#"{"statusCheckRollup":[{"status":"IN_PROGRESS"}]}"#),
        PrDisposition::Pending
    );
    assert_eq!(
        pr_disposition(
            r#"{"reviewDecision":"APPROVED","statusCheckRollup":[{"status":"COMPLETED","conclusion":"FAILURE"}]}"#
        ),
        PrDisposition::NeedsRepair,
        "an approved review does not make a red required check finished"
    );
}

#[test]
fn remote_tree_discovery_finds_stalled_surface() {
    let tree = "m5 / surface:1000250002 — forge agent";
    assert_eq!(tree_surfaces(tree), vec!["1000250002"]);
}

#[test]
fn local_only_scan_has_no_remote_surface() {
    let local_tree = "m3 / surface:1000000001 — working";
    assert_eq!(tree_surfaces(local_tree), vec!["1000000001"]);
    assert!(!screen_is_stalled("old output: Goal stalled\n› working"));
}

#[test]
fn current_screen_status_is_stalled_but_old_scrollback_is_not() {
    assert!(screen_is_stalled("working\nGoal stalled (/goal resume)"));
    assert!(!screen_is_stalled(
        "Goal stalled hours ago\n\n\n\n\nCurrent status: running"
    ));
}

#[test]
fn pr_reference_resolves_numbered_pr_only_with_one_configured_repository() {
    assert_eq!(
        pr_reference(
            "blocked until PR 362 lands",
            &["Generous-Corp/forge".to_owned()]
        ),
        Some(("Generous-Corp/forge".to_owned(), 362))
    );
    assert_eq!(
        pr_reference(
            "blocked until PR 362 lands",
            &[
                "Generous-Corp/forge".to_owned(),
                "Generous-Corp/pulp".to_owned(),
            ]
        ),
        None
    );
    assert_eq!(
        pr_reference("blocked on Generous-Corp/forge#362", &[]),
        Some(("Generous-Corp/forge".to_owned(), 362))
    );
}

#[test]
fn finished_checks_produce_notice_disposition_and_pending_checks_record_wait_disposition() {
    assert_eq!(
        pr_disposition(
            r#"{"headRefOid":"abc","statusCheckRollup":[{"status":"COMPLETED","conclusion":"SUCCESS"}],"reviewDecision":"APPROVED"}"#
        ),
        PrDisposition::Finished
    );
    assert_eq!(
        pr_disposition(
            r#"{"headRefOid":"abc","statusCheckRollup":[{"status":"QUEUED","conclusion":null}]}"#
        ),
        PrDisposition::Pending
    );
}

#[cfg(test)]
type SentinelCall = (String, Vec<String>, Option<String>);

#[cfg(test)]
#[derive(Default)]
struct SentinelRunner {
    calls: std::cell::RefCell<Vec<SentinelCall>>,
    tree: std::collections::BTreeMap<String, (bool, String)>,
    screen: std::collections::BTreeMap<String, String>,
}

#[cfg(test)]
impl CmuxRunner for SentinelRunner {
    fn run(
        &self,
        route: &super::config::HostRoute,
        args: &[String],
        stdin: Option<&str>,
        _deadline: Option<Instant>,
    ) -> super::transport::CmuxResult {
        self.calls
            .borrow_mut()
            .push((route.name.clone(), args.to_vec(), stdin.map(str::to_owned)));
        let result = if args.contains(&"tree".to_owned()) {
            self.tree
                .get(&route.name)
                .cloned()
                .unwrap_or((false, String::new()))
        } else if args.contains(&"read-screen".to_owned()) {
            let surface = args
                .iter()
                .position(|arg| arg == "--surface")
                .and_then(|index| args.get(index + 1))
                .cloned()
                .unwrap_or_default();
            (true, self.screen.get(&surface).cloned().unwrap_or_default())
        } else {
            (true, String::new())
        };
        super::transport::CmuxResult {
            ok: result.0,
            deadline_before_launch: false,
            failed_before_launch: false,
            output: result.1,
        }
    }
}

#[test]
fn pass_discovers_and_notifies_a_stalled_surface_on_its_fleet_host() {
    let dir = tempfile::tempdir().expect("temp");
    let mut config = RelayConfig {
        sockets: vec![String::new()],
        ..RelayConfig::default()
    };
    config.hosts.insert(
        "m5".to_owned(),
        super::config::HostRoute {
            name: "m5".to_owned(),
            ssh: Some("m5".to_owned()),
            cmux: "cmux".to_owned(),
        },
    );
    let runner = SentinelRunner {
        tree: [
            ("m3".to_owned(), (true, String::new())),
            (
                "m5".to_owned(),
                (true, "surface:S1 — forge agent".to_owned()),
            ),
        ]
        .into_iter()
        .collect(),
        screen: [(
            "S1".to_owned(),
            "Goal stalled (/goal resume)\n• Blocked by a red check\n›".to_owned(),
        )]
        .into_iter()
        .collect(),
        ..SentinelRunner::default()
    };
    let mut state = RelayState::default();
    let mut log = Vec::new();
    pass(
        dir.path(),
        &runner,
        &config,
        "m3",
        &mut state,
        &mut log,
        None,
    );
    assert!(log.iter().any(|row| {
        row["kind"] == "agent_stall" && row["host"] == "m5" && row["surface"] == "S1"
    }));
    assert!(runner.calls.borrow().iter().any(|(host, args, stdin)| {
        host == "m5" && args.contains(&"message".to_owned()) && stdin.is_some()
    }));
}

#[test]
fn successful_tree_read_clears_a_previous_unreachable_host() {
    let dir = tempfile::tempdir().expect("temp");
    let config = RelayConfig {
        sockets: vec![String::new()],
        ..RelayConfig::default()
    };
    let runner = SentinelRunner {
        tree: [("m3".to_owned(), (true, String::new()))]
            .into_iter()
            .collect(),
        ..SentinelRunner::default()
    };
    let mut state = RelayState {
        sentinel_unreachable_hosts: ["m3".to_owned()].into_iter().collect(),
        ..RelayState::default()
    };
    pass(
        dir.path(),
        &runner,
        &config,
        "m3",
        &mut state,
        &mut Vec::new(),
        None,
    );
    assert!(!state.sentinel_unreachable_hosts.contains("m3"));
}

#[test]
fn an_empty_socket_configuration_does_not_mark_a_host_unreachable() {
    let dir = tempfile::tempdir().expect("temp");
    let mut config = RelayConfig::default();
    config.sockets.clear();
    let runner = SentinelRunner::default();
    let mut state = RelayState::default();
    let mut log = Vec::new();
    pass(
        dir.path(),
        &runner,
        &config,
        "m3",
        &mut state,
        &mut log,
        None,
    );
    assert!(state.sentinel_unreachable_hosts.is_empty());
    assert!(log.is_empty());
}
