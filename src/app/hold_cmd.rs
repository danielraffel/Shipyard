//! `shipyard hold <owner/repo>#<n> --until <cond> --reason "<text>"`: place
//! a structured hold and stop the pull request landing. It adds the
//! `shipyard:hold` label, disarms auto-merge, takes the pull request out of
//! the merge queue, confirms both, and posts one `shipyard-hold:` marker
//! comment, all through the GitHub client the merge steward uses; the steward
//! lifts the hold once the condition is met ([`crate::structured_hold`],
//! `docs/structured-holds.md`).
//!
//! The label alone does not stop a queued pull request, and neither does
//! converting it to a draft: Generous-Corp/vellum#1534 was drafted while
//! queued and merged seven minutes later. GitHub also emits
//! `removed_from_merge_queue` when it merges, so the event alone proves
//! nothing: the stop is confirmed only by a new removal that is not a merge,
//! with the pull request open and out of the queue.

use std::io::Write;

use serde::Serialize;
use serde_json::Value;

use super::CliFailure;
use crate::advance::Target;
use crate::cloud::GitHubActions;
use crate::config::LoadedConfig;
use crate::identity::RuntimeMode;
use crate::structured_hold::{
    Condition, HOLD_LABEL, Marker, Mode, other_targets, placing_notes, validate_placer,
    validate_reason,
};

/// The pull request's live state the hold is placed on.
const PR_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){id number state headRefOid baseRefName isInMergeQueue mergeQueueEntry{state} autoMergeRequest{enabledAt} labels(first:100){nodes{name}} timelineItems(last:20,itemTypes:[REMOVED_FROM_MERGE_QUEUE_EVENT]){nodes{... on RemovedFromMergeQueueEvent{id createdAt reason}}}}}}";

const DISARM_MUTATION: &str = "mutation($id:ID!){disablePullRequestAutoMerge(input:{pullRequestId:$id}){pullRequest{number}}}";

/// How many times the state is read while stopping the pull request, and the
/// pause between reads: about 40 seconds in all.
const STOP_READS: u32 = 9;
const STOP_PAUSE: std::time::Duration = std::time::Duration::from_secs(5);

/// The arguments of `shipyard hold`.
#[derive(Clone, Debug)]
pub(super) struct HoldArgs {
    pub target: String,
    pub until: String,
    pub reason: String,
    pub placer: Option<String>,
    /// The placer has confirmed that the condition alone ends the hold.
    pub only_this_condition: bool,
    pub dry_run: bool,
    pub json: bool,
}

/// What the pull request looks like before the hold.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[allow(clippy::struct_excessive_bools)] // Independent GitHub facts.
pub(super) struct PrState {
    /// The GraphQL node id the queue mutations take.
    pub id: String,
    pub open: bool,
    pub merged: bool,
    pub head: String,
    /// The base branch, whose config the steward follows.
    pub base: String,
    pub labelled: bool,
    pub armed: bool,
    pub queued: bool,
    /// The queue entry's state (`LOCKED` while GitHub merges it).
    pub entry_state: Option<String>,
    /// The latest removals from the merge queue, oldest first.
    pub removals: Vec<Removal>,
}

/// One `RemovedFromMergeQueueEvent`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub(super) struct Removal {
    pub id: String,
    pub at: String,
    pub reason: String,
}

/// How stopping the pull request ended.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(super) enum Stop {
    /// A dry run: nothing was changed.
    DryRun,
    /// It was in the merge queue, and GitHub recorded this removal.
    Dequeued { removal: Removal },
    /// It was not in the queue; its auto-merge was turned off.
    Disarmed,
    /// It was neither queued nor armed.
    NotQueued,
    /// It could not be shown to be stopped: it may still merge, or did.
    NotStopped { detail: String },
}

/// What `shipyard hold` did, or would do.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct Report {
    pub pr: String,
    pub label: &'static str,
    /// The label was already on the pull request.
    pub already_labelled: bool,
    pub marker: String,
    pub dry_run: bool,
    /// Whether the pull request is confirmed out of the queue and unmerged.
    pub stopped: bool,
    #[serde(flatten)]
    pub stop: Stop,
    /// What was done (or, in a dry run, would be), in order.
    pub steps: Vec<String>,
    /// What the placer should know about how the hold ends.
    pub notes: Vec<String>,
    /// What failed. The command exits nonzero when there is any.
    pub failures: Vec<String>,
}

/// The reads and writes `shipyard hold` makes.
pub(super) trait HoldGitHub {
    fn read(&self, target: &Target) -> Result<PrState, String>;
    fn add_label(&self, target: &Target) -> Result<(), String>;
    fn post_comment(&self, target: &Target, body: &str) -> Result<(), String>;
    fn disarm(&self, target: &Target, id: &str) -> Result<(), String>;
    fn dequeue(&self, target: &Target, id: &str) -> Result<(), String>;
    /// `[auto_merge] structured_holds` on the pull request's base branch.
    fn mode(&self, target: &Target, base: &str) -> Result<Mode, String>;
    /// Wait before the next read.
    fn pause(&self);
}

/// The condition `--until` names, with `head-changed` (no SHA) filled in
/// from the live head.
fn condition(until: &str, head: &str) -> Result<Condition, String> {
    let until = until.trim();
    if until == "head-changed" || until == "head-changed:" {
        return Condition::parse(&format!("head-changed:{head}"));
    }
    let condition = Condition::parse(until)?;
    // A SHA that is not the live head would read as already changed and
    // lift on the steward's next pass.
    if let Condition::HeadChanged(sha) = &condition
        && !head.to_ascii_lowercase().starts_with(sha.as_str())
    {
        return Err(format!(
            "head-changed:{sha} is not the live head {head}; omit the SHA to use the live head"
        ));
    }
    Ok(condition)
}

/// The placer id: `--placer`, else `$SHIPYARD_CLAIM_OWNER`, else
/// `<user>@<host>` with any character the grammar refuses replaced by `-`.
pub(super) fn placer(
    given: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<String, String> {
    if let Some(given) = given {
        validate_placer(given)?;
        return Ok(given.to_owned());
    }
    if let Some(owner) = env("SHIPYARD_CLAIM_OWNER").filter(|owner| !owner.trim().is_empty()) {
        validate_placer(owner.trim())?;
        return Ok(owner.trim().to_owned());
    }
    let user = env("USER").unwrap_or_else(|| "unknown".to_owned());
    let host = env("HOSTNAME")
        .or_else(|| {
            std::process::Command::new("hostname")
                .arg("-s")
                .output()
                .ok()
                .and_then(|out| String::from_utf8(out.stdout).ok())
        })
        .unwrap_or_else(|| "host".to_owned());
    let host = host.trim().split('.').next().unwrap_or("host").to_owned();
    let id: String = format!("{user}@{host}")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-/@".contains(c) {
                c
            } else {
                '-'
            }
        })
        .take(100)
        .collect();
    validate_placer(&id)?;
    Ok(id)
}

/// Take the pull request out of the landing path and confirm it.
///
/// `before` is the state read before anything was written: a removal it
/// already lists is an earlier queue episode, never proof of this one. Each
/// round acts on a fresh read, so an entry that appears between two reads is
/// removed too, and the result needs two quiet reads in a row, because an
/// enqueue that passed its own checks just before the label landed can still
/// arrive.
fn stop(
    github: &dyn HoldGitHub,
    target: &Target,
    before: &PrState,
    steps: &mut Vec<String>,
) -> Stop {
    let mut was_queued = before.queued;
    let mut was_armed = before.armed;
    let mut quiet = 0;
    let mut last = String::new();
    for round in 0..STOP_READS {
        if round > 0 {
            github.pause();
        }
        let state = match github.read(target) {
            Ok(state) => state,
            Err(error) => {
                quiet = 0;
                last = format!("its state could not be read: {error}");
                continue;
            }
        };
        if state.merged {
            return Stop::NotStopped {
                detail: "it has already merged".to_owned(),
            };
        }
        was_queued |= state.queued;
        was_armed |= state.armed;
        if state.armed || state.queued {
            quiet = 0;
            "it is still armed or queued".clone_into(&mut last);
            // Disarm first: an armed pull request that is only dequeued is
            // put straight back.
            if state.armed {
                match github.disarm(target, &state.id) {
                    Ok(()) => steps.push("disarm auto-merge".to_owned()),
                    Err(error) => last = format!("disarm failed: {error}"),
                }
            }
            if state.queued {
                match github.dequeue(target, &state.id) {
                    Ok(()) => steps.push("remove from the merge queue".to_owned()),
                    Err(error) => {
                        last = format!(
                            "removal from the queue failed (entry {}): {error}",
                            state.entry_state.as_deref().unwrap_or("unknown")
                        );
                    }
                }
            }
            continue;
        }
        let removal = state
            .removals
            .iter()
            .rev()
            .find(|removal| !before.removals.iter().any(|old| old.id == removal.id));
        // A `merged` removal means GitHub is landing it; the state follows.
        let landing = removal.is_some_and(|r| r.reason.eq_ignore_ascii_case("merged"));
        if landing || (was_queued && removal.is_none()) {
            quiet = 0;
            last = if landing {
                "GitHub removed it from the queue as merged".to_owned()
            } else {
                "it left the queue, but GitHub shows no removal event for it".to_owned()
            };
            continue;
        }
        quiet += 1;
        if quiet < 2 {
            "it was out of the queue on only one read".clone_into(&mut last);
            continue;
        }
        return match removal {
            Some(removal) => Stop::Dequeued {
                removal: removal.clone(),
            },
            None if was_armed => Stop::Disarmed,
            None => Stop::NotQueued,
        };
    }
    Stop::NotStopped { detail: last }
}

/// Refuse a reason that names another pull request than the condition does.
/// It reads nothing: which head `head-changed` means does not matter here.
fn check_reason(reason: &str, target: &Target, until: &str) -> Result<(), String> {
    let condition =
        condition(until, &"0".repeat(40)).or_else(|_| Condition::parse(until.trim()))?;
    let others = other_targets(reason, target, &condition);
    if others.is_empty() {
        return Ok(());
    }
    Err(format!(
        "the reason names {}, but only `--until {until}` is checked: the hold ends when that \
         is met, whatever happens to the rest. Name the pull request that must land last in \
         `--until`, or use `superseded-by:` if another one replaces this one. If the condition \
         is right as it is, add --only-this-condition. Nothing was changed",
        others.join(", ")
    ))
}

/// Place the hold: read the pull request, add the label (unless it is there),
/// stop the pull request ([`stop`]) and post the marker. The label goes first
/// so the steward does not admit the pull request again, and a failed comment
/// leaves a manual hold, the safe side. The comment never comes before the
/// stop: a queue entry can merge while a comment is being posted. A dry run
/// writes nothing.
pub(super) fn place(
    github: &dyn HoldGitHub,
    target: &Target,
    until: &str,
    reason: &str,
    placer: &str,
    dry_run: bool,
) -> Result<Report, String> {
    validate_reason(reason)?;
    validate_placer(placer)?;
    let state = github.read(target)?;
    if state.merged {
        return Err(format!("{} has already merged", target.label()));
    }
    if !state.open {
        return Err(format!("{} is not open", target.label()));
    }
    let mut marker = Marker {
        condition: condition(until, &state.head)?,
        reason: reason.to_owned(),
        placer: placer.to_owned(),
        only: false,
    };
    // `hold_command` lets such a reason through only with
    // `--only-this-condition`; the marker says so, for the steward.
    marker.only = !other_targets(reason, target, &marker.condition).is_empty();
    let line = marker.render();
    let notes = placing_notes(&github.mode(target, &state.base), &marker.condition);
    let mut report = Report {
        pr: target.label(),
        label: HOLD_LABEL,
        already_labelled: state.labelled,
        marker: line.clone(),
        dry_run,
        stopped: false,
        stop: Stop::DryRun,
        steps: Vec::new(),
        notes,
        failures: Vec::new(),
    };
    if state.labelled {
        report.steps.push(format!(
            "`{HOLD_LABEL}` already on it: the marker describes that hold"
        ));
    }
    if dry_run {
        if !state.labelled {
            report.steps.push(format!("would add label `{HOLD_LABEL}`"));
        }
        if state.armed {
            report.steps.push("would disarm auto-merge".to_owned());
        }
        if state.queued {
            report
                .steps
                .push("would remove from the merge queue".to_owned());
        }
        report.steps.push(format!("would post marker: {line}"));
        return Ok(report);
    }
    if !state.labelled {
        github.add_label(target)?;
        report.steps.push(format!("add label `{HOLD_LABEL}`"));
    }
    report.stop = stop(github, target, &state, &mut report.steps);
    report.stopped = !matches!(report.stop, Stop::NotStopped { .. });
    if let Stop::NotStopped { detail } = &report.stop {
        report.failures.push(format!(
            "NOT stopped: {detail}. `{HOLD_LABEL}` is on it; read the pull request before \
             relying on this hold"
        ));
    }
    let body = format!(
        "Structured hold (docs/structured-holds.md): {}.\n\n{line}",
        report.notes.join(". Also: ")
    );
    match github.post_comment(target, &body) {
        Ok(()) => report.steps.push(format!("post marker: {line}")),
        Err(error) => report.failures.push(format!(
            "the label is on, but the marker comment failed ({error}): it is a manual hold \
             until a marker is posted"
        )),
    }
    Ok(report)
}

struct LiveGitHub {
    actions: GitHubActions,
}

impl HoldGitHub for LiveGitHub {
    fn read(&self, target: &Target) -> Result<PrState, String> {
        let (owner, name) = target
            .repo
            .split_once('/')
            .ok_or_else(|| format!("invalid repository {:?}", target.repo))?;
        let raw = self
            .actions
            .run_gh(&[
                "api".to_owned(),
                "graphql".to_owned(),
                "-f".to_owned(),
                format!("query={PR_QUERY}"),
                "-F".to_owned(),
                format!("owner={owner}"),
                "-F".to_owned(),
                format!("name={name}"),
                "-F".to_owned(),
                format!("number={}", target.pr),
            ])
            .map_err(|error| format!("{} unreadable: {error}", target.label()))?;
        parse_state(&raw, target.pr)
    }

    fn add_label(&self, target: &Target) -> Result<(), String> {
        self.actions
            .run_gh(&[
                "api".to_owned(),
                "-X".to_owned(),
                "POST".to_owned(),
                format!("repos/{}/issues/{}/labels", target.repo, target.pr),
                "-f".to_owned(),
                format!("labels[]={HOLD_LABEL}"),
            ])
            .map(|_| ())
            .map_err(|error| format!("could not add `{HOLD_LABEL}`: {error}"))
    }

    fn post_comment(&self, target: &Target, body: &str) -> Result<(), String> {
        self.actions
            .run_gh(&[
                "api".to_owned(),
                "-X".to_owned(),
                "POST".to_owned(),
                format!("repos/{}/issues/{}/comments", target.repo, target.pr),
                "-f".to_owned(),
                format!("body={body}"),
            ])
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn disarm(&self, _: &Target, id: &str) -> Result<(), String> {
        self.queue_mutation(DISARM_MUTATION, id).map(|_| ())
    }

    fn dequeue(&self, target: &Target, id: &str) -> Result<(), String> {
        let raw = self.queue_mutation(crate::base_health::DEQUEUE_MUTATION, id)?;
        super::merge_steward_cmd::check_dequeue_response(&raw, target.pr, None)
    }

    fn mode(&self, target: &Target, base: &str) -> Result<Mode, String> {
        if base.is_empty() {
            return Err("GitHub named no base branch".to_owned());
        }
        let run = |args: &[String]| self.actions.run_gh(args).map_err(|error| error.to_string());
        let config = crate::rollup::base_config_text(&run, &target.repo, base)?;
        let table = config
            .unwrap_or_default()
            .parse::<toml::Table>()
            .map_err(|error| error.to_string())?;
        Ok(
            crate::merge_steward::ejection_guards::EjectionGuards::from_table(&table, true)
                .structured_holds,
        )
    }

    fn pause(&self) {
        std::thread::sleep(STOP_PAUSE);
    }
}

impl LiveGitHub {
    /// Run one queue mutation. It is deliberately outside the merge-queue
    /// mutation lease: a hold must work from any host, and while a steward
    /// pass holds the lease. It can only take a pull request out of the
    /// landing path.
    fn queue_mutation(&self, mutation: &str, id: &str) -> Result<String, String> {
        let raw = self
            .actions
            .run_gh_internal_queue_mutation(&[
                "api".to_owned(),
                "graphql".to_owned(),
                "-f".to_owned(),
                format!("query={mutation}"),
                "-F".to_owned(),
                format!("id={id}"),
            ])
            .map_err(|error| error.to_string())?;
        match crate::auto_arm::first_graphql_error(&raw) {
            Some(error) => Err(error),
            None => Ok(raw),
        }
    }
}

fn parse_state(raw: &str, number: u64) -> Result<PrState, String> {
    let value: Value =
        serde_json::from_str(raw).map_err(|error| format!("unreadable answer: {error}"))?;
    let pull = value
        .pointer("/data/repository/pullRequest")
        .filter(|pull| pull.is_object())
        .ok_or("no pull request in the answer")?;
    if pull.get("number").and_then(Value::as_u64) != Some(number) {
        return Err(format!(
            "the answer names another pull request than #{number}"
        ));
    }
    let state = pull
        .get("state")
        .and_then(Value::as_str)
        .ok_or("no state in the answer")?;
    let text = |node: &Value, key: &str| {
        node.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    Ok(PrState {
        id: pull
            .get("id")
            .and_then(Value::as_str)
            .ok_or("no node id in the answer")?
            .to_owned(),
        open: state == "OPEN",
        merged: state == "MERGED",
        // A missing field must not read as "not queued" or "not armed".
        queued: pull
            .get("isInMergeQueue")
            .and_then(Value::as_bool)
            .ok_or("no merge-queue membership in the answer")?,
        armed: !pull
            .get("autoMergeRequest")
            .ok_or("no auto-merge state in the answer")?
            .is_null(),
        entry_state: pull
            .pointer("/mergeQueueEntry/state")
            .and_then(Value::as_str)
            .map(str::to_owned),
        removals: pull
            .pointer("/timelineItems/nodes")
            .and_then(Value::as_array)
            .ok_or("no queue removals in the answer")?
            .iter()
            .map(|node| Removal {
                id: text(node, "id"),
                at: text(node, "createdAt"),
                reason: text(node, "reason"),
            })
            .collect(),
        head: pull
            .get("headRefOid")
            .and_then(Value::as_str)
            .ok_or("no head in the answer")?
            .to_owned(),
        base: text(pull, "baseRefName"),
        labelled: pull
            .pointer("/labels/nodes")
            .and_then(Value::as_array)
            .is_some_and(|nodes| {
                nodes.iter().any(|node| {
                    node.get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| name.eq_ignore_ascii_case(HOLD_LABEL))
                })
            }),
    })
}

/// `shipyard hold`.
pub(super) fn hold_command<W: Write>(
    args: &HoldArgs,
    mode: RuntimeMode,
    stdout: &mut W,
) -> Result<std::process::ExitCode, CliFailure> {
    let target = Target::parse(&args.target)
        .map_err(|error| CliFailure::new(2, format!("hold refused: {error}")))?;
    let placer = placer(args.placer.as_deref(), &|name| std::env::var(name).ok())
        .map_err(|error| CliFailure::new(2, format!("hold refused: {error}")))?;
    if !args.only_this_condition {
        check_reason(&args.reason, &target, &args.until)
            .map_err(|error| CliFailure::new(2, format!("hold refused: {error}")))?;
    }
    // Machine-global config only, as the steward reads it: a checkout's own
    // `.shipyard/` must not choose the `gh` binary or token helper.
    let config = LoadedConfig::load_machine_global(mode)
        .map_err(|error| CliFailure::new(2, format!("config error: {error}")))?;
    let actions = GitHubActions::from_loaded_config(std::env::temp_dir(), &config)
        .with_repo_override(&target.repo);
    let report = place(
        &LiveGitHub { actions },
        &target,
        &args.until,
        &args.reason,
        &placer,
        args.dry_run,
    )
    .map_err(|error| CliFailure::new(1, format!("hold refused: {error}")))?;
    render(&report, args.json, stdout).map_err(|error| CliFailure::new(1, error.to_string()))?;
    if report.failures.is_empty() {
        Ok(std::process::ExitCode::SUCCESS)
    } else {
        Ok(std::process::ExitCode::FAILURE)
    }
}

fn render<W: Write>(report: &Report, json: bool, stdout: &mut W) -> std::io::Result<()> {
    if json {
        let text = serde_json::to_string_pretty(report).map_err(std::io::Error::other)?;
        return writeln!(stdout, "{text}");
    }
    let mode = if report.dry_run { " (dry run)" } else { "" };
    writeln!(stdout, "hold {}{mode}", report.pr)?;
    for step in &report.steps {
        writeln!(stdout, "  {step}")?;
    }
    match &report.stop {
        Stop::DryRun | Stop::NotStopped { .. } => {}
        Stop::Dequeued { removal } => writeln!(
            stdout,
            "  stopped: removed from the merge queue at {} ({}), not merged",
            removal.at, removal.reason
        )?,
        Stop::Disarmed => writeln!(stdout, "  stopped: auto-merge is off, it was not queued")?,
        Stop::NotQueued => writeln!(stdout, "  it was not armed or in the merge queue")?,
    }
    for note in &report.notes {
        writeln!(stdout, "  note: {note}")?;
    }
    for failure in &report.failures {
        writeln!(stdout, "  FAILED: {failure}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    const HEAD: &str = "abcdef1234567890abcdef1234567890abcdef12";

    struct Fake {
        /// The state each read returns, in turn; the last one repeats.
        reads: RefCell<Vec<Result<PrState, String>>>,
        fail_comment: bool,
        fail_dequeue: bool,
        mode: Result<Mode, String>,
        writes: RefCell<Vec<String>>,
    }

    fn state(open: bool, labelled: bool) -> PrState {
        PrState {
            id: "PR_7".to_owned(),
            open,
            head: HEAD.to_owned(),
            base: "release".to_owned(),
            labelled,
            ..PrState::default()
        }
    }

    fn queued() -> PrState {
        PrState {
            queued: true,
            entry_state: Some("AWAITING_CHECKS".to_owned()),
            ..state(true, false)
        }
    }

    fn removed(ids: &[(&str, &str)]) -> PrState {
        PrState {
            removals: ids
                .iter()
                .map(|(id, reason)| Removal {
                    id: (*id).to_owned(),
                    at: "2026-12-24T05:37:00Z".to_owned(),
                    reason: (*reason).to_owned(),
                })
                .collect(),
            ..state(true, true)
        }
    }

    impl Fake {
        fn new(open: bool, labelled: bool) -> Self {
            Self::reading(vec![Ok(state(open, labelled))])
        }

        fn reading(reads: Vec<Result<PrState, String>>) -> Self {
            Self {
                reads: RefCell::new(reads),
                fail_comment: false,
                fail_dequeue: false,
                mode: Ok(Mode::Shadow),
                writes: RefCell::default(),
            }
        }

        fn wrote(&self, what: &str) -> usize {
            let writes = self.writes.borrow();
            writes.iter().filter(|w| w.starts_with(what)).count()
        }
    }

    impl HoldGitHub for Fake {
        fn read(&self, _: &Target) -> Result<PrState, String> {
            let mut reads = self.reads.borrow_mut();
            if reads.len() > 1 {
                reads.remove(0)
            } else {
                reads[0].clone()
            }
        }

        fn disarm(&self, _: &Target, id: &str) -> Result<(), String> {
            self.writes.borrow_mut().push(format!("disarm {id}"));
            Ok(())
        }

        fn dequeue(&self, _: &Target, id: &str) -> Result<(), String> {
            self.writes.borrow_mut().push(format!("dequeue {id}"));
            if self.fail_dequeue {
                Err("entry is locked".to_owned())
            } else {
                Ok(())
            }
        }

        fn mode(&self, _: &Target, base: &str) -> Result<Mode, String> {
            assert_eq!(base, "release");
            self.mode.clone()
        }

        fn pause(&self) {}

        fn add_label(&self, target: &Target) -> Result<(), String> {
            self.writes
                .borrow_mut()
                .push(format!("label {}", target.label()));
            Ok(())
        }

        fn post_comment(&self, target: &Target, body: &str) -> Result<(), String> {
            self.writes
                .borrow_mut()
                .push(format!("comment {}: {body}", target.label()));
            if self.fail_comment {
                Err("HTTP 500".to_owned())
            } else {
                Ok(())
            }
        }
    }

    fn target() -> Target {
        Target::parse("o/r#7").expect("target")
    }

    #[test]
    fn places_the_label_then_the_marker() {
        let fake = Fake::new(true, false);
        let report =
            place(&fake, &target(), "merged:o/r#5", "base fix", "lead", false).expect("placed");
        let writes = fake.writes.borrow();
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0], "label o/r#7");
        assert!(
            writes[1]
                .ends_with("\nshipyard-hold: until=merged:o/r#5 reason=\"base fix\" placer=lead")
        );
        // The comment parses back to the marker it placed.
        let parsed = writes[1]
            .lines()
            .find_map(crate::structured_hold::parse_line)
            .expect("marker")
            .expect("valid");
        assert_eq!(parsed.render(), report.marker);
    }

    #[test]
    fn says_whether_anything_lifts_the_hold() {
        for (mode, until, said) in [
            (
                Ok(Mode::Shadow),
                "merged:o/r#5",
                "NOTHING LIFTS IT BY ITSELF: its base branch has structured_holds = \"shadow\"",
            ),
            (Ok(Mode::Off), "head-changed", "NOTHING LIFTS IT BY ITSELF"),
            (
                Ok(Mode::Enforce),
                "merged:o/r#5",
                "the merge steward removes `shipyard:hold`",
            ),
            (
                Ok(Mode::Enforce),
                "superseded-by:o/r#5",
                "nothing closes it by itself",
            ),
            (
                Err("HTTP 500".to_owned()),
                "closed:o/r#5",
                "could not read whether",
            ),
        ] {
            let mut fake = Fake::new(true, false);
            fake.mode = mode;
            let report = place(&fake, &target(), until, "why", "lead", false).expect("placed");
            assert!(report.notes[0].contains(said), "{:?}", report.notes);
            // The comment says all that the terminal says, and still carries
            // the one marker.
            let mut out = Vec::new();
            render(&report, false, &mut out).expect("rendered");
            let shown = String::from_utf8(out).expect("text");
            let writes = fake.writes.borrow();
            for note in &report.notes {
                assert!(writes[1].contains(note), "{note:?} not in {}", writes[1]);
                assert!(shown.contains(note), "{note:?} not in {shown}");
            }
            let markers: Vec<_> = writes[1]
                .lines()
                .filter_map(crate::structured_hold::parse_line)
                .collect();
            assert_eq!(markers.len(), 1);
            assert!(markers[0].is_ok());
        }
    }

    #[test]
    fn a_closed_hold_s_comment_says_whose_close_counts() {
        let mut fake = Fake::new(true, false);
        fake.mode = Ok(Mode::Enforce);
        place(&fake, &target(), "closed:o/r#5", "why", "lead", false).expect("placed");
        let comment = &fake.writes.borrow()[1];
        assert!(comment.contains("the merge steward removes `shipyard:hold`"));
        assert!(comment.contains("only an issue that the fleet App closes counts"));
    }

    #[test]
    fn a_release_hold_s_comment_says_what_counts_as_published() {
        let fake = Fake::new(true, false);
        let until = "released:acme/app@v1.2.0";
        place(&fake, &target(), until, "after the release", "lead", false).expect("placed");
        let comment = &fake.writes.borrow()[1];
        assert!(comment.contains("not the tag alone and not a draft"));
        assert!(comment.contains("until=released:acme/app@v1.2.0 "));
        assert!(!comment.contains("only=yes"));
    }

    /// `hold_command` refuses this reason without `--only-this-condition`.
    #[test]
    fn a_confirmed_reason_is_marked_for_the_steward() {
        let fake = Fake::new(true, false);
        place(
            &fake,
            &target(),
            "merged:o/r#5",
            "also acme/engine#9",
            "lead",
            false,
        )
        .expect("placed");
        assert!(fake.writes.borrow()[1].ends_with(" placer=lead only=yes"));
    }

    #[test]
    fn a_reason_that_names_another_pull_request_is_refused() {
        let target = Target::parse("acme/app#7").expect("target");
        let check = |until: &str, reason: &str| check_reason(reason, &target, until);
        for (until, reason, named) in [
            // The two holds this rule is for.
            (
                "merged:acme/base#5",
                "must not merge before base#5 and acme/engine#1055; both have to land",
                "acme/engine#1055",
            ),
            (
                "head-changed",
                "the pin pull request #14416 carries the same fix",
                "#14416",
            ),
            (
                "merged:acme/app#5",
                "after PR 14416, 14417 and 14418",
                "#14416, #14417, #14418",
            ),
            (
                "merged:acme/app#5",
                "see https://github.com/acme/engine/pull/9",
                "acme/engine#9",
            ),
            // The right number in another repository.
            ("merged:acme/app#5", "waits for engine#5", "engine#5"),
        ] {
            let error = check(until, reason).expect_err(reason);
            assert!(error.contains(&format!("names {named}, but")), "{error}");
            assert!(error.contains("--only-this-condition"), "{error}");
        }
        for (until, reason) in [
            ("merged:acme/app#5", "#5 is the base fix, #7 builds on it"),
            (
                "merged:acme/app#5",
                "acme/app#5, app#5, https://github.com/acme/app/pull/5",
            ),
            (
                "merged:acme/app#14416",
                "pull request 14416 carries the same rule",
            ),
            (
                "head-changed",
                "v0.2.15 on 2026-12-28 at d01aea3e, 14:30Z, 2026 plan, 120 minutes",
            ),
            (
                "head-changed",
                "waits for CI run 12345; the service uses port 8080, build 14416",
            ),
            ("head-changed", "wait for the fix push"),
        ] {
            assert_eq!(check(until, reason), Ok(()), "{reason}");
        }
    }

    #[test]
    fn head_changed_without_a_sha_fills_in_the_live_head() {
        let fake = Fake::new(true, false);
        let report = place(
            &fake,
            &target(),
            "head-changed",
            "wait for a push",
            "lead",
            false,
        )
        .expect("ok");
        assert!(
            report
                .marker
                .contains(&format!("until=head-changed:{HEAD} "))
        );
    }

    #[test]
    fn head_changed_with_a_sha_must_name_the_live_head() {
        let fake = Fake::new(true, false);
        assert!(place(&fake, &target(), "head-changed:abcdef1", "x", "lead", false).is_ok());
        let fake = Fake::new(true, false);
        let error = place(&fake, &target(), "head-changed:1234567", "x", "lead", false)
            .expect_err("not the live head");
        assert!(error.contains("not the live head"), "{error}");
        assert!(fake.writes.borrow().is_empty());
    }

    #[test]
    fn a_dry_run_writes_nothing() {
        let fake = Fake::new(true, false);
        let report = place(&fake, &target(), "merged:o/r#5", "base fix", "lead", true).expect("ok");
        assert!(fake.writes.borrow().is_empty());
        assert!(report.dry_run);
        assert!(report.steps.iter().all(|step| step.starts_with("would ")));
    }

    #[test]
    fn an_already_labelled_pull_request_gets_only_the_marker() {
        let fake = Fake::new(true, true);
        let report =
            place(&fake, &target(), "merged:o/r#5", "base fix", "lead", false).expect("ok");
        assert!(report.already_labelled);
        let writes = fake.writes.borrow();
        assert_eq!(writes.len(), 1);
        assert!(writes[0].starts_with("comment "));
    }

    #[test]
    fn refuses_a_closed_pull_request_a_bad_condition_or_reason() {
        let closed = Fake::new(false, false);
        assert!(place(&closed, &target(), "merged:o/r#5", "x", "lead", false).is_err());
        let open = Fake::new(true, false);
        assert!(place(&open, &target(), "after:tomorrow", "x", "lead", false).is_err());
        assert!(
            place(
                &open,
                &target(),
                "merged:o/r#5",
                "a \"quote\"",
                "lead",
                false
            )
            .is_err()
        );
        assert!(place(&open, &target(), "merged:o/r#5", "x", "bad placer", false).is_err());
        assert!(open.writes.borrow().is_empty());
    }

    #[test]
    fn a_failed_marker_comment_says_the_hold_is_manual() {
        let mut fake = Fake::new(true, false);
        fake.fail_comment = true;
        let report = place(&fake, &target(), "merged:o/r#5", "x", "lead", false).expect("ran");
        assert!(report.stopped);
        assert!(report.failures[0].contains("manual hold"), "{report:?}");
    }

    fn hold(fake: &Fake) -> Report {
        place(fake, &target(), "head-changed", "stop it", "lead", false).expect("ran")
    }

    #[test]
    fn a_queued_pull_request_is_labelled_dequeued_and_confirmed_before_the_comment() {
        let before = PrState {
            removals: removed(&[("R0", "failed_checks")]).removals,
            ..queued()
        };
        let fake = Fake::reading(vec![
            Ok(before.clone()),
            Ok(before),
            Ok(removed(&[("R0", "failed_checks"), ("R1", "manual")])),
        ]);
        let report = hold(&fake);
        assert!(report.stopped && report.failures.is_empty(), "{report:?}");
        assert!(
            matches!(&report.stop, Stop::Dequeued { removal } if removal.id == "R1"),
            "{report:?}"
        );
        let writes = fake.writes.borrow();
        assert_eq!(writes[..2], ["label o/r#7", "dequeue PR_7"]);
        assert!(writes[2].starts_with("comment "));
    }

    /// A removal from an earlier queue episode is not proof of this one.
    #[test]
    fn an_older_removal_event_is_not_a_confirmation() {
        let old = removed(&[("R0", "manual")]);
        let fake = Fake::reading(vec![
            Ok(PrState {
                removals: old.removals.clone(),
                ..queued()
            }),
            Ok(old),
        ]);
        let report = hold(&fake);
        assert!(!report.stopped);
        assert!(report.failures[0].contains("NOT stopped"), "{report:?}");
    }

    /// GitHub emits the removal event when it merges too.
    #[test]
    fn a_pull_request_that_merged_is_never_reported_stopped() {
        let lagging = removed(&[("R1", "merged")]);
        let merged = PrState {
            merged: true,
            open: false,
            ..lagging.clone()
        };
        let report = hold(&Fake::reading(vec![Ok(queued()), Ok(queued()), Ok(merged)]));
        assert!(!report.stopped);
        assert!(report.failures[0].contains("already merged"), "{report:?}");
        // Removed as merged, with the state not caught up yet.
        let report = hold(&Fake::reading(vec![Ok(queued()), Ok(lagging)]));
        assert!(!report.stopped);
    }

    #[test]
    fn a_locked_entry_that_never_leaves_the_queue_fails_with_the_label_left_on() {
        let mut fake = Fake::reading(vec![Ok(queued())]);
        fake.fail_dequeue = true;
        let report = hold(&fake);
        assert!(!report.stopped);
        assert!(report.failures[0].contains("entry is locked"), "{report:?}");
        assert_eq!(fake.wrote("dequeue"), STOP_READS as usize);
        assert_eq!((fake.wrote("label"), fake.wrote("comment")), (1, 1));
    }

    #[test]
    fn an_unreadable_confirmation_is_not_a_success() {
        let report = hold(&Fake::reading(vec![
            Ok(queued()),
            Err("HTTP 502".to_owned()),
        ]));
        assert!(!report.stopped);
        assert!(report.failures[0].contains("HTTP 502"), "{report:?}");
    }

    #[test]
    fn an_already_labelled_queued_pull_request_is_still_dequeued() {
        let labelled = PrState {
            labelled: true,
            ..queued()
        };
        let fake = Fake::reading(vec![
            Ok(labelled.clone()),
            Ok(labelled),
            Ok(removed(&[("R1", "manual")])),
        ]);
        assert!(hold(&fake).stopped);
        assert_eq!((fake.wrote("label"), fake.wrote("dequeue")), (0, 1));
    }

    #[test]
    fn an_armed_pull_request_is_disarmed() {
        let armed = PrState {
            armed: true,
            ..state(true, false)
        };
        let fake = Fake::reading(vec![Ok(armed.clone()), Ok(armed), Ok(state(true, true))]);
        assert_eq!(hold(&fake).stop, Stop::Disarmed);
        assert_eq!((fake.wrote("disarm"), fake.wrote("dequeue")), (1, 0));
    }

    /// An enqueue that passed its checks just before the label landed shows
    /// up on the second read.
    #[test]
    fn an_entry_that_arrives_after_the_first_quiet_read_is_removed() {
        let fake = Fake::reading(vec![
            Ok(state(true, false)),
            Ok(state(true, true)),
            Ok(queued()),
            Ok(removed(&[("R1", "manual")])),
        ]);
        assert!(matches!(hold(&fake).stop, Stop::Dequeued { .. }));
    }

    #[test]
    fn a_pull_request_that_was_never_queued_says_so() {
        let report = hold(&Fake::new(true, false));
        assert_eq!(report.stop, Stop::NotQueued);
        let json = serde_json::to_value(&report).expect("json");
        assert_eq!(json["outcome"], "not_queued");
        assert_eq!(json["stopped"], true);
    }

    #[test]
    fn a_dry_run_names_the_dequeue_and_does_not_claim_a_stop() {
        let fake = Fake::reading(vec![Ok(queued())]);
        let report = place(&fake, &target(), "head-changed", "x", "lead", true).expect("ok");
        assert!(!report.stopped && fake.writes.borrow().is_empty());
        assert!(report.steps.iter().any(|s| s.contains("merge queue")));
    }

    #[test]
    fn the_placer_defaults_to_the_claim_owner_then_user_at_host() {
        let env = |name: &str| match name {
            "SHIPYARD_CLAIM_OWNER" => Some("lane-a".to_owned()),
            _ => None,
        };
        assert_eq!(placer(None, &env).as_deref(), Ok("lane-a"));
        let env = |name: &str| match name {
            "USER" => Some("dan iel".to_owned()),
            "HOSTNAME" => Some("m5s.local".to_owned()),
            _ => None,
        };
        assert_eq!(placer(None, &env).as_deref(), Ok("dan-iel@m5s"));
        assert!(placer(Some("no spaces"), &env).is_err());
    }

    #[test]
    fn parses_the_live_state() {
        let raw = r#"{"data":{"repository":{"pullRequest":{"id":"PR_7","number":7,"state":"OPEN","headRefOid":"abc","isInMergeQueue":true,"mergeQueueEntry":{"state":"LOCKED"},"autoMergeRequest":null,"labels":{"nodes":[{"name":"Shipyard:Hold"}]},"timelineItems":{"nodes":[{"id":"R1","createdAt":"2026-12-24T05:43:34Z","reason":"manual"}]}}}}}"#;
        let parsed = parse_state(raw, 7).expect("parsed");
        assert!(parsed.open && parsed.labelled && parsed.queued && !parsed.armed);
        assert_eq!(parsed.entry_state.as_deref(), Some("LOCKED"));
        assert_eq!(parsed.removals[0].reason, "manual");
        assert!(parse_state(raw, 8).is_err());
        // Missing queue facts are unreadable, never "not queued".
        for field in ["\"isInMergeQueue\":true,", "\"autoMergeRequest\":null,"] {
            assert!(parse_state(&raw.replace(field, ""), 7).is_err(), "{field}");
        }
    }
}
