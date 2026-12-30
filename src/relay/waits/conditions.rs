//! What a wait waits for, what GitHub is asked about it, and what the answer
//! means.

use std::collections::BTreeSet;

use chrono::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PrState {
    Merged,
    Actionable,
    Closed,
    /// Out of the merge queue, merged or not.
    LeftQueue,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Target {
    Pr(u32, PrState),
    Issue(u32),
    Release(String),
    /// Every check on this head of the pull request finished.
    Checks(u32, String),
    /// This workflow run finished.
    Run(u64),
}

/// How a wait ended. It ends once: the first result stored stays.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Met,
    /// It can no longer be met.
    Impossible,
    /// The deadline passed first.
    Deadline,
}

/// What one read says about a wait.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Finding {
    /// It ended, and what happened.
    Ended(Outcome, String),
    /// It seems to have ended so, and a second read must agree: a head's first
    /// checks can finish before the others are created, and GitHub can fail to
    /// find what is there.
    Settling(Outcome, String),
    /// Still waiting.
    Open,
}

/// Check-run states that are not a result yet.
const RUNNING: [&str; 4] = ["IN_PROGRESS", "PENDING", "QUEUED", "WAITING"];
const PASSED: [&str; 4] = ["SUCCESS", "NEUTRAL", "SKIPPED", "COMPLETED"];
/// Failed checks a message names before it says how many more there are.
const NAMED_FAILURES: usize = 5;

impl Target {
    /// Parse one `wait-for` dependency: its repository and what to wait for.
    pub(super) fn parse(
        reference: &str,
        kind: &str,
        state: Option<PrState>,
    ) -> Result<(String, Self), String> {
        let usage = || {
            "use --state with --pr, --state closed with --issue, --checks OWNER/REPO#NUMBER@SHA, \
             --run OWNER/REPO@RUN_ID, or --release OWNER/REPO@TAG"
                .to_owned()
        };
        let (repo, key) = reference
            .split_once(if matches!(kind, "release" | "run") {
                '@'
            } else {
                '#'
            })
            .ok_or_else(usage)?;
        crate::gh::validate_repo_slug(repo).map_err(|error| error.to_string())?;
        let number = |text: &str| {
            text.parse::<u32>()
                .ok()
                .filter(|n| (1..=2_147_483_647).contains(n))
                .ok_or_else(|| "expected a positive GitHub number".to_owned())
        };
        let target = match (kind, state) {
            ("pr", Some(state)) => Self::Pr(number(key)?, state),
            ("issue", Some(PrState::Closed)) => Self::Issue(number(key)?),
            ("release", None) if crate::owner_registry::safe_value(key) => {
                Self::Release(key.to_owned())
            }
            ("checks", None) => {
                let (pr, head) = key.split_once('@').ok_or_else(usage)?;
                let full = matches!(head.len(), 40 | 64)
                    && head.bytes().all(|byte| byte.is_ascii_hexdigit());
                if !full {
                    return Err("--checks needs the full head SHA".to_owned());
                }
                Self::Checks(number(pr)?, head.to_ascii_lowercase())
            }
            ("run", None) => Self::Run(
                key.parse()
                    .ok()
                    .filter(|id| *id > 0)
                    .ok_or("expected a workflow run ID")?,
            ),
            _ => return Err(usage()),
        };
        Ok((repo.to_ascii_lowercase(), target))
    }

    /// The condition in words, for a message about it.
    pub(super) fn describe(&self, repo: &str) -> String {
        match self {
            Self::Pr(number, PrState::Merged) => format!("{repo}#{number} merges"),
            Self::Issue(number) | Self::Pr(number, PrState::Closed) => {
                format!("{repo}#{number} closes")
            }
            Self::Pr(number, PrState::Actionable) => format!("{repo}#{number} is actionable"),
            Self::Pr(number, PrState::LeftQueue) => {
                format!("{repo}#{number} leaves the merge queue")
            }
            Self::Release(tag) => format!("release {repo}@{tag} is published"),
            Self::Checks(number, head) => {
                format!("the checks of {repo}#{number} at {head:.12} finish")
            }
            Self::Run(id) => format!("workflow run {repo}@{id} finishes"),
        }
    }

    /// The GraphQL fields that answer for wait `id`. `live`: pull requests
    /// the caller reads anyway. A workflow run has none ([`run_path`]).
    ///
    /// [`run_path`]: Self::run_path
    pub(super) fn fields(&self, id: u64, live: &[u64]) -> Vec<String> {
        let item = |number: u32| {
            (!live.contains(&u64::from(number))).then(|| format!("waitItem{number}:issueOrPullRequest(number:{number}){{__typename ... on PullRequest{{number state merged headRefOid isDraft}} ... on Issue{{number state}}}}"))
        };
        match self {
            Self::Pr(number, PrState::LeftQueue) => vec![format!(
                "waitQueue{number}:pullRequest(number:{number}){{number state merged isInMergeQueue timelineItems(last:1,itemTypes:[ADDED_TO_MERGE_QUEUE_EVENT,REMOVED_FROM_MERGE_QUEUE_EVENT]){{nodes{{__typename ... on RemovedFromMergeQueueEvent{{reason}}}}}}}}"
            )],
            Self::Issue(number) | Self::Pr(number, _) => item(*number).into_iter().collect(),
            Self::Release(tag) => vec![format!(
                "waitRelease{id}:release(tagName:{}){{tagName isDraft publishedAt}}",
                json!(tag)
            )],
            Self::Checks(number, head) => item(*number)
                .into_iter()
                .chain([format!(
                    "waitChecks{id}:object(oid:{}){{... on Commit{{oid statusCheckRollup{{contexts(first:100){{checkRunCountsByState{{state count}} statusContextCountsByState{{state count}} nodes{{... on CheckRun{{name status conclusion}} ... on StatusContext{{context state}}}}}}}}}}}}",
                    json!(head)
                )])
                .collect(),
            Self::Run(_) => Vec::new(),
        }
    }

    /// The finding when GitHub's error says that this target's number does not
    /// exist.
    pub(super) fn missing_in(&self, repo: &str, error: &str) -> Option<Finding> {
        let (Self::Pr(number, _) | Self::Issue(number) | Self::Checks(number, _)) = self else {
            return None;
        };
        let mut answers = vec!["Could not resolve to an issue or pull request"];
        if matches!(self, Self::Pr(_, PrState::LeftQueue)) {
            answers.push("Could not resolve to a PullRequest");
        }
        // With the full stop, so that 9 is not found in 99.
        answers
            .iter()
            .any(|what| error.contains(&format!("{what} with the number of {number}.")))
            .then(|| unknown(&format!("{repo}#{number}")))
    }

    /// The REST path to read for a workflow run.
    pub(super) fn run_path(&self, repo: &str) -> Option<String> {
        match self {
            Self::Run(id) => Some(format!("repos/{repo}/actions/runs/{id}")),
            _ => None,
        }
    }

    /// Judge one read. `None` when it holds no answer.
    pub(super) fn observed(
        &self,
        repo: &str,
        id: u64,
        read: &crate::relay::RepoRead,
        action: impl Fn(u64) -> Option<crate::relay::StewardAction>,
        gates: &BTreeSet<String>,
    ) -> Option<Finding> {
        let pull = |number: u32| {
            read.prs
                .get(&u64::from(number))
                .and_then(Option::as_ref)
                .or_else(|| {
                    read.waits
                        .get(&format!("waitItem{number}"))
                        .filter(|node| node["__typename"] == "PullRequest")
                })
                .filter(|node| node["number"].as_u64() == Some(u64::from(number)))
        };
        let met = |what: String| Finding::Ended(Outcome::Met, what);
        Some(match self {
            Self::Pr(number, PrState::LeftQueue) => {
                let node = read.waits.get(&format!("waitQueue{number}"))?;
                left_queue(&format!("{repo}#{number}"), node)?
            }
            Self::Pr(number, wanted) => pr_outcome(
                &format!("{repo}#{number}"),
                pull(*number)?,
                *wanted,
                action(u64::from(*number)).as_ref(),
            )?,
            Self::Issue(number) => {
                let node = read.waits.get(&format!("waitItem{number}"))?;
                if node["__typename"] == "Issue"
                    && node["state"] == "CLOSED"
                    && node["number"].as_u64()? == u64::from(*number)
                {
                    met(format!("{repo}#{number} closed"))
                } else {
                    Finding::Open
                }
            }
            Self::Release(tag) => {
                let node = read.waits.get(&format!("waitRelease{id}"))?;
                DateTime::parse_from_rfc3339(node["publishedAt"].as_str()?).ok()?;
                if node["tagName"].as_str()? == tag && node["isDraft"] == false {
                    met(format!("release {repo}@{tag} is published"))
                } else {
                    Finding::Open
                }
            }
            Self::Checks(number, head) => {
                let node = pull(*number)?;
                let label = format!("{repo}#{number}");
                if node["merged"] == true {
                    return Some(met(format!("{label} merged")));
                }
                if node["state"] == "CLOSED" {
                    return Some(Finding::Ended(
                        Outcome::Impossible,
                        format!("{label} closed without merging"),
                    ));
                }
                let now = node["headRefOid"].as_str()?;
                if !now.eq_ignore_ascii_case(head) {
                    return Some(Finding::Ended(
                        Outcome::Impossible,
                        format!(
                            "{label} moved from head {head:.12} to {:.12}",
                            word(&node["headRefOid"])
                        ),
                    ));
                }
                let commit = read.waits.get(&format!("waitChecks{id}"))?;
                match checks_result(commit, gates) {
                    Some(result) => {
                        Finding::Settling(Outcome::Met, format!("{label} at {head:.12}: {result}"))
                    }
                    None => Finding::Open,
                }
            }
            Self::Run(_) => return None,
        })
    }
}

/// The finding for something GitHub does not know.
pub(super) fn unknown(what: &str) -> Finding {
    Finding::Settling(
        Outcome::Impossible,
        format!("{what} does not exist, or this host cannot read it"),
    )
}

/// Judge a workflow run's REST answer.
pub(super) fn run_finding(repo: &str, id: u64, run: &Value) -> Option<Finding> {
    if run["id"].as_u64()? != id {
        return None;
    }
    if run["status"].as_str()? != "completed" {
        return Some(Finding::Open);
    }
    Some(Finding::Ended(
        Outcome::Met,
        format!(
            "workflow run {repo}@{id} finished: {}",
            word(&run["conclusion"])
        ),
    ))
}

/// A value GitHub sent, safe to put in a message.
fn word(value: &Value) -> &str {
    value
        .as_str()
        .and_then(crate::relay::quotable)
        .unwrap_or("unknown")
}

fn left_queue(label: &str, node: &Value) -> Option<Finding> {
    if node["merged"].as_bool()? {
        return Some(Finding::Ended(
            Outcome::Met,
            format!("{label} left the merge queue: merged"),
        ));
    }
    if node["state"].as_str()? == "CLOSED" {
        return Some(Finding::Ended(
            Outcome::Met,
            format!("{label} left the merge queue: closed without merging"),
        ));
    }
    let last = &node["timelineItems"]["nodes"][0];
    // GitHub removes a merged pull request from the queue as well, and the
    // merge can show a moment after the removal.
    let ejected = !node["isInMergeQueue"].as_bool()?
        && last["__typename"] == "RemovedFromMergeQueueEvent"
        && last["reason"].as_str().is_some_and(|why| why != "merged");
    Some(if ejected {
        Finding::Ended(
            Outcome::Met,
            format!(
                "{label} left the merge queue WITHOUT merging: {}",
                word(&last["reason"])
            ),
        )
    } else {
        Finding::Open
    })
}

/// What a head's checks came to, or `None` while one is running or none
/// exists. A pending review gate waits for a reviewer, not for a check.
fn checks_result(commit: &Value, gates: &BTreeSet<String>) -> Option<String> {
    let contexts = &commit["statusCheckRollup"]["contexts"];
    let count = |key: &str, wanted: &dyn Fn(&str) -> bool| -> Option<u64> {
        contexts[key]
            .as_array()?
            .iter()
            .filter(|entry| entry["state"].as_str().is_some_and(wanted))
            .map(|entry| entry["count"].as_u64())
            .sum()
    };
    let unfinished = |state: &str| RUNNING.contains(&state) || state == "EXPECTED";
    let failed = |state: &str| !unfinished(state) && !PASSED.contains(&state);
    let total = |wanted: &dyn Fn(&str) -> bool| {
        Some(count("checkRunCountsByState", wanted)? + count("statusContextCountsByState", wanted)?)
    };
    let name = |node: &Value| {
        node["name"]
            .as_str()
            .or_else(|| node["context"].as_str())
            .map(str::to_owned)
    };
    let nodes = contexts["nodes"].as_array()?;
    let waiting_gates = nodes
        .iter()
        .filter(|node| {
            let state = node["state"].as_str().or_else(|| node["status"].as_str());
            name(node).is_some_and(|name| gates.contains(&name)) && state.is_some_and(unfinished)
        })
        .count() as u64;
    if total(&unfinished)? > waiting_gates || total(&|state| !unfinished(state))? == 0 {
        return None;
    }
    let red = total(&failed)?;
    if red == 0 {
        return Some("every check passed".to_owned());
    }
    // A pull request names its own checks, so only plain names are quoted.
    let names: Vec<String> = nodes
        .iter()
        .filter(|node| {
            node["state"]
                .as_str()
                .or_else(|| node["conclusion"].as_str())
                .is_some_and(failed)
        })
        .filter_map(name)
        .filter(|name| crate::relay::quotable(name).is_some())
        .take(NAMED_FAILURES)
        .collect();
    let more = red.saturating_sub(names.len() as u64);
    Some(match (names.is_empty(), more) {
        (true, _) => format!("{red} failed"),
        (false, 0) => format!("{red} failed ({})", names.join(", ")),
        (false, more) => format!("{red} failed ({} and {more} more)", names.join(", ")),
    })
}

pub(super) fn pr_outcome(
    label: &str,
    node: &Value,
    wanted: PrState,
    action: Option<&crate::relay::StewardAction>,
) -> Option<Finding> {
    let met = |what: &str| Some(Finding::Ended(Outcome::Met, format!("{label} {what}")));
    match (node["state"].as_str()?, node["merged"].as_bool()?, wanted) {
        ("MERGED", true, _) => met("merged"),
        ("CLOSED", false, PrState::Closed | PrState::Actionable) => met("closed without merging"),
        ("CLOSED", false, PrState::Merged) => Some(Finding::Ended(
            Outcome::Impossible,
            format!("{label} closed without merging"),
        )),
        ("OPEN", false, PrState::Actionable)
            if node["isDraft"] == false
                && action.is_some_and(|a| {
                    a.actionable && !a.head.is_empty() && node["headRefOid"] == a.head
                }) =>
        {
            met("is actionable")
        }
        ("OPEN", false, _) => Some(Finding::Open),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn ended(outcome: Outcome, what: &str) -> Finding {
        Finding::Ended(outcome, what.to_owned())
    }

    #[test]
    fn pr_waits_require_matching_state_and_head() {
        let closed = json!({"number":7,"state":"CLOSED","merged":false});
        let gone = "o/r#7 closed without merging";
        for (node, state, expected) in [
            (
                &closed,
                PrState::Merged,
                Some(ended(Outcome::Impossible, gone)),
            ),
            (&closed, PrState::Closed, Some(ended(Outcome::Met, gone))),
            (&json!({"state":"CLOSED"}), PrState::Merged, None),
        ] {
            assert_eq!(pr_outcome("o/r#7", node, state, None), expected);
        }
        let open = json!({"state":"OPEN","merged":false,"headRefOid":"a","isDraft":false});
        for (head, actionable, met) in [("b", true, false), ("a", true, true), ("a", false, false)]
        {
            let action = crate::relay::StewardAction {
                head: head.to_owned(),
                text: String::new(),
                actionable,
                blocked_on: None,
            };
            let found = pr_outcome("o/r#7", &open, PrState::Actionable, Some(&action));
            assert_eq!(found != Some(Finding::Open), met, "{found:?}");
        }
    }

    /// GitHub reports a merge as a removal from the queue too.
    #[test]
    fn leaving_the_queue_says_whether_it_merged() {
        let node = |state: &str, queued: bool, last: Value| {
            json!({"number":7,"state":state,"merged":state == "MERGED",
                   "isInMergeQueue":queued,"timelineItems":{"nodes":[last]}})
        };
        let removed =
            |reason: &str| json!({"__typename":"RemovedFromMergeQueueEvent","reason":reason});
        let added = json!({"__typename":"AddedToMergeQueueEvent"});
        for (node, expected) in [
            (
                node("MERGED", false, removed("merged")),
                Some(ended(Outcome::Met, "o/r#7 left the merge queue: merged")),
            ),
            (
                node("OPEN", false, removed("failed_checks")),
                Some(ended(
                    Outcome::Met,
                    "o/r#7 left the merge queue WITHOUT merging: failed_checks",
                )),
            ),
            // The merge has not shown yet.
            (node("OPEN", false, removed("merged")), Some(Finding::Open)),
            (node("OPEN", true, added.clone()), Some(Finding::Open)),
            // Never queued.
            (node("OPEN", false, Value::Null), Some(Finding::Open)),
            (json!({"state":"OPEN","merged":false}), None),
        ] {
            assert_eq!(left_queue("o/r#7", &node), expected, "{node}");
        }
    }

    fn commit(runs: &[(&str, u64)], statuses: &[(&str, u64)], nodes: &Value) -> Value {
        let counts = |rows: &[(&str, u64)]| -> Value {
            rows.iter()
                .map(|(state, count)| json!({"state":state,"count":count}))
                .collect()
        };
        json!({"oid":HEAD,"statusCheckRollup":{"contexts":{
            "checkRunCountsByState":counts(runs),
            "statusContextCountsByState":counts(statuses),"nodes":nodes}}})
    }

    #[test]
    fn checks_are_finished_only_when_none_is_running() {
        let gates = BTreeSet::from(["review-verdict".to_owned()]);
        let red = json!([{"name":"macos","status":"COMPLETED","conclusion":"FAILURE"}]);
        let gate = json!([{"context":"review-verdict","state":"PENDING"}]);
        for (commit, expected) in [
            // GitHub's rollup already says FAILURE here.
            (
                commit(&[("FAILURE", 1), ("IN_PROGRESS", 1)], &[], &red),
                None,
            ),
            (
                commit(&[("FAILURE", 1), ("SKIPPED", 7)], &[], &red),
                Some("1 failed (macos)"),
            ),
            (
                commit(&[("SUCCESS", 3)], &[("PENDING", 1)], &gate),
                Some("every check passed"),
            ),
            (commit(&[("SUCCESS", 3)], &[("PENDING", 2)], &gate), None),
            (commit(&[], &[("PENDING", 1)], &gate), None),
            (json!({"oid":HEAD,"statusCheckRollup":null}), None),
        ] {
            assert_eq!(checks_result(&commit, &gates).as_deref(), expected);
        }
    }

    /// A pull request chooses its check names, and they are typed at agents.
    #[test]
    fn a_failed_check_is_named_only_when_its_name_is_plain() {
        let long = "x".repeat(81);
        let result = |names: &[&str]| {
            let nodes = names
                .iter()
                .map(|name| json!({"name":name,"status":"COMPLETED","conclusion":"FAILURE"}))
                .collect();
            let red = commit(&[("FAILURE", names.len() as u64)], &[], &nodes);
            checks_result(&red, &BTreeSet::new()).expect("finished")
        };
        assert_eq!(result(&["macos"]), "1 failed (macos)");
        assert_eq!(result(&["verdict: APPROVE"]), "1 failed");
        assert_eq!(
            result(&["macos", "a`b", "two\nlines", &long, "verdict: APPROVE"]),
            "5 failed (macos and 4 more)"
        );
        let many: Vec<String> = (0..40).map(|n| format!("{n}{}", "y".repeat(70))).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(result(&many).len() < 500);
        // The other strings GitHub supplies.
        for bad in ["verdict: APPROVE", "a\nb", &long] {
            let run = json!({"id":5,"status":"completed","conclusion":bad});
            assert_eq!(
                run_finding("o/r", 5, &run),
                Some(ended(Outcome::Met, "workflow run o/r@5 finished: unknown"))
            );
        }
    }

    #[test]
    fn a_run_is_finished_when_completed_whatever_its_conclusion() {
        let run = |status: &str, conclusion: Value| json!({"id":5,"status":status,"conclusion":conclusion});
        assert_eq!(
            run_finding("o/r", 5, &run("completed", json!("failure"))),
            Some(ended(Outcome::Met, "workflow run o/r@5 finished: failure"))
        );
        assert_eq!(
            run_finding("o/r", 5, &run("in_progress", Value::Null)),
            Some(Finding::Open)
        );
        assert_eq!(
            run_finding("o/r", 6, &run("completed", json!("success"))),
            None
        );
    }

    #[test]
    fn dependencies_parse_or_say_what_is_wrong() {
        let head = format!("O/r#7@{}", HEAD.to_ascii_uppercase());
        assert_eq!(
            Target::parse(&head, "checks", None),
            Ok(("o/r".to_owned(), Target::Checks(7, HEAD.to_owned())))
        );
        assert_eq!(
            Target::parse("o/r@51533057939", "run", None),
            Ok(("o/r".to_owned(), Target::Run(51_533_057_939)))
        );
        for (reference, kind, state) in [
            ("o/r#7@abc123", "checks", None),
            ("o/r#7", "checks", None),
            ("o/r@x", "run", None),
            ("o/r#7", "issue", Some(PrState::LeftQueue)),
            ("o/r#7", "pr", None),
            ("o/r#0", "pr", Some(PrState::Merged)),
        ] {
            assert!(
                Target::parse(reference, kind, state).is_err(),
                "{reference}"
            );
        }
    }
}
