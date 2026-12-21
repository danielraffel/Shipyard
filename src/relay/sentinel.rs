use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::config::{Address, RelayConfig};
use super::pass::RelayState;
use super::transport::{CmuxRunner, message_args, resolve_before, screen_args};
use super::waits;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Agent {
    pub(crate) goal: String,
    pub(crate) socket: Option<String>,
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
        Regex::new(
        r"\b(blocked|cannot complete|can't complete|waiting (on|for)|stalled|until\b[^.!?]*\blands?)\b",
    ).expect("blocker pattern")
    });
    static TRACKED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"\b(wait-[1-9][0-9]*|gate-[1-9][0-9]*|gate ticket [A-Za-z0-9_-]*[0-9][A-Za-z0-9_-]*|owner-decision (ask|issue) #?[1-9][0-9]*|owner-decision (ask|issue) https://github\.com/[^ ]+/issues/[1-9][0-9]*)\b",
    ).expect("tracked pattern")
    });
    let text = turn.to_ascii_lowercase();
    let text = text
        .replace("not blocked", "")
        .replace("no longer blocked", "");
    if !BLOCKER.is_match(&text) || TRACKED.is_match(&text) {
        return None;
    }
    Some(HANDLERS.iter()
        .find(|(_, patterns, _)| patterns.split('|').any(|pattern| text.contains(pattern)))
        .map_or(("unknown", "Name the exact blocker and the next action. Record a wait ID, gate ticket or owner-decision ask if you need to pause."), |(kind, _, action)| (*kind, *action)))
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

pub(crate) fn pass(
    dir: &std::path::Path,
    runner: &dyn CmuxRunner,
    config: &RelayConfig,
    host: &str,
    state: &mut RelayState,
    log: &mut Vec<Value>,
) {
    let agents = match waits::agents(dir) {
        Ok(agents) => agents,
        Err(error) => {
            log.push(json!({"kind":"wait_registry_error","error":error}));
            return;
        }
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    for (surface, agent) in agents {
        if Instant::now() >= deadline {
            break;
        }
        let address = Address {
            host: host.to_owned(),
            surface,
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
            &config.route(host, host),
            &screen_args(&socket, &address.surface, "35"),
            None,
            Some(deadline),
        );
        let Some(turn) = screen.ok.then(|| last_turn(&screen.output)).flatten() else {
            continue;
        };
        let fingerprint = format!("{:x}", Sha256::digest(turn.as_bytes()));
        let Some((kind, action)) =
            classify(&turn).filter(|_| agent.notified.as_deref() != Some(&fingerprint))
        else {
            continue;
        };
        if Instant::now() < deadline
            && waits::reserve_stall(dir, &address.surface, agent, fingerprint).is_ok()
        {
            let message = format!("Shipyard stall sentinel ({kind}). {action}");
            let sent = runner
                .run(
                    &config.route(host, host),
                    &message_args(&socket, &address.surface),
                    Some(&message),
                    Some(deadline),
                )
                .ok;
            log.push(json!({"kind":"agent_stall","handler":kind,"surface":address.surface,"delivered":sent}));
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
    assert!(
        last_turn(
            "• Blocked by CI
› New task"
        )
        .is_none()
    );
    assert_eq!(
        last_turn(
            "• Blocked by CI
› Do the next item
• Finished
›"
        )
        .as_deref(),
        Some("Finished")
    );
}
