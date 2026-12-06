//! Lift a `shipyard:hold` whose structured marker says it is done.
//!
//! The grammar and the judge live in [`crate::structured_hold`]; this module
//! reads, decides and (under `enforce`) acts, once per held pull request per
//! pass.
//!
//! For every open pull request on the base labelled `shipyard:hold`, the
//! pass makes one uncached GraphQL read of that pull request: its state,
//! head, labels, last 100 comments and last 100 label events. A marker counts
//! only when a trusted author posted it no earlier than
//! [`crate::structured_hold::MARKER_WINDOW`] before the label was last
//! added, so a marker written for an earlier hold never lifts a later one.
//! The newest valid marker wins; malformed and ignored ones are named on the
//! row. A `merged:` or `superseded-by:` condition reads its target once per
//! pass (cached across rows), through a client scoped to the target's own
//! repository; only `merged` counts, never `closed`.
//!
//! `[auto_merge] structured_holds` picks the mode:
//!
//! * `off` reads nothing;
//! * `shadow` (the default) records `would_lift:<cond>` or
//!   `would_close:<cond>` and writes nothing;
//! * `enforce`, on an `--apply` pass with no autonomy clamp, takes the PR
//!   mutation guard and acts. A lift posts one audit comment and then
//!   removes the label; a `superseded-by` close posts one audit comment,
//!   adds `superseded` and closes the pull request (`pr-close-guard` may
//!   refuse; that is reported, never routed around), and is refused while
//!   `owner-decision` is on it. Each audit comment carries a hidden tag
//!   naming the act and the marker, so a comment already posted is never
//!   posted again: a write that failed is retried by the next pass after a
//!   fresh read, never within this one.
//!
//! A lift does not admit anything this pass: the row keeps its census
//! decision, and the next pass judges the pull request from a fresh read
//! like any other.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use super::{GitHubActions, MutationApplyContext, ObservedPr, PrReport, acquire_pr_mutation_guard};
use crate::advance::Target;
use crate::auto_arm::first_graphql_error;
use crate::merge_steward::StewardPolicy;
use crate::structured_hold::{
    self as hold, Comment, HOLD_LABEL, Kind, Marker, Mode, SUPERSEDED_LABEL, TargetState, Verdict,
};

/// Held pull requests read per repository per pass.
pub(super) const MAX_PER_PASS: usize = 30;
/// The label that keeps a pull request open for its owner; a close never
/// overrides it.
const OWNER_DECISION_LABEL: &str = "owner-decision";

/// One read of a held pull request.
pub(super) const HOLD_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){number state headRefOid labels(first:100){pageInfo{hasNextPage} nodes{name}} comments(last:100){pageInfo{hasPreviousPage} nodes{databaseId createdAt body authorAssociation author{__typename login}}} timelineItems(itemTypes:[LABELED_EVENT],last:100){nodes{... on LabeledEvent{createdAt label{name}}}}}}}";
/// One read of a condition's target.
const TARGET_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){state merged}}}";

/// What the row says about a hold.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub(super) struct Row {
    /// `manual`, `structured`, or `unknown` when the hold could not be read.
    pub kind: &'static str,
    /// The structured hold's condition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    /// The structured hold's reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Who placed the structured hold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placer: Option<String>,
    /// The comment that carries the marker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub marker_comment: Option<u64>,
    /// `manual`, `holding`, `unread`, `label_gone`, `not_open`,
    /// `would_lift:<cond>`, `would_close:<cond>`, `lifted:<cond>`,
    /// `closed:<cond>`, `lift_failed:<cond>`, `close_failed:<cond>` or
    /// `close_refused:<cond>`.
    pub outcome: String,
    /// The facts behind the outcome.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    /// Marker lines that did not parse.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub malformed: Vec<String>,
    /// Marker lines that do not count.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<String>,
    /// The mode the pass ran under: `shadow` or `enforce`.
    pub mode: &'static str,
}

/// A held pull request as one read found it.
#[derive(Clone, Debug, Default)]
pub(super) struct LiveHold {
    pub open: bool,
    pub head: String,
    pub labels: Vec<String>,
    pub comments: Vec<Comment>,
    /// When the hold label was last added, if a label event was read.
    pub labeled_at: Option<DateTime<Utc>>,
    /// Older comments exist that were not read.
    pub comments_truncated: bool,
}

impl LiveHold {
    fn has_label(&self, name: &str) -> bool {
        self.labels
            .iter()
            .any(|label| label.eq_ignore_ascii_case(name))
    }
}

/// The reads and writes the pass makes; a fake in tests.
pub(super) trait HoldIo {
    fn read_hold(&self, number: u64) -> Result<LiveHold, String>;
    fn read_target(&self, target: &Target) -> Result<TargetState, String>;
    fn post_comment(&self, number: u64, body: &str) -> Result<(), String>;
    fn remove_label(&self, number: u64, label: &str) -> Result<(), String>;
    fn add_label(&self, number: u64, label: &str) -> Result<(), String>;
    fn close(&self, number: u64) -> Result<(), String>;
}

/// An act a met condition asks for.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Act {
    Lift,
    Close,
}

impl Act {
    const fn tag(&self) -> &'static str {
        match self {
            Self::Lift => "lift",
            Self::Close => "close",
        }
    }
}

/// What [`assess`] found: the row, and the act owed when a condition is met.
#[derive(Clone, Debug)]
pub(super) struct Assessment {
    pub row: Row,
    pub plan: Option<Plan>,
}

/// An act and what it needs.
#[derive(Clone, Debug)]
pub(super) struct Plan {
    pub act: Act,
    pub marker: Marker,
    pub marker_comment: u64,
    pub evidence: String,
    /// The audit comment for this act and marker is already posted.
    pub audited: bool,
    /// `owner-decision` is on the pull request.
    pub owner_decision: bool,
}

/// The cache of target reads for one pass, keyed `owner/repo#n` (lowercase).
pub(super) type Targets = BTreeMap<String, Result<TargetState, String>>;

/// Read pull request `number` and judge its hold. Writes nothing.
pub(super) fn assess(
    io: &dyn HoldIo,
    number: u64,
    mode: Mode,
    targets: &mut Targets,
) -> Assessment {
    let mut row = Row {
        kind: "unknown",
        mode: mode.label(),
        ..Row::default()
    };
    let unread = |mut row: Row, why: String| {
        "unread".clone_into(&mut row.outcome);
        row.evidence = Some(why);
        Assessment { row, plan: None }
    };
    let live = match io.read_hold(number) {
        Ok(live) => live,
        Err(why) => return unread(row, why),
    };
    if !live.open {
        "not_open".clone_into(&mut row.outcome);
        return Assessment { row, plan: None };
    }
    if !live.has_label(HOLD_LABEL) {
        "label_gone".clone_into(&mut row.outcome);
        return Assessment { row, plan: None };
    }
    let Some(labeled_at) = live.labeled_at else {
        return unread(
            row,
            format!("no event adding `{HOLD_LABEL}` was read, so no marker can be bound to it"),
        );
    };
    let selection = hold::select(&live.comments, labeled_at);
    row.malformed = selection.malformed;
    row.ignored = selection.ignored;
    let Kind::Structured { marker, comment_id } = selection.kind else {
        row.kind = "manual";
        "manual".clone_into(&mut row.outcome);
        if live.comments_truncated {
            row.evidence =
                Some("only the last 100 comments were read; no marker among them".to_owned());
        }
        return Assessment { row, plan: None };
    };
    row.kind = "structured";
    row.condition = Some(marker.condition.to_string());
    row.reason = Some(marker.reason.clone());
    row.placer = Some(marker.placer.clone());
    row.marker_comment = Some(comment_id);
    let target = marker.condition.target().map(|target| {
        let key = target.label().to_ascii_lowercase();
        &*targets.entry(key).or_insert_with(|| io.read_target(target))
    });
    let condition = marker.condition.to_string();
    let (act, evidence) = match hold::evaluate(&marker.condition, &live.head, target) {
        Verdict::Holding(why) => {
            "holding".clone_into(&mut row.outcome);
            row.evidence = Some(why);
            return Assessment { row, plan: None };
        }
        Verdict::Unread(why) => return unread(row, why),
        Verdict::Lift(evidence) => (Act::Lift, evidence),
        Verdict::Close(evidence) => (Act::Close, evidence),
    };
    row.outcome = match act {
        Act::Lift => format!("would_lift:{condition}"),
        Act::Close => format!("would_close:{condition}"),
    };
    row.evidence = Some(evidence.clone());
    let audited = hold::audited(&live.comments, act.tag(), comment_id);
    Assessment {
        row,
        plan: Some(Plan {
            act,
            marker,
            marker_comment: comment_id,
            evidence,
            audited,
            owner_decision: live.has_label(OWNER_DECISION_LABEL),
        }),
    }
}

/// Carry out `plan` on pull request `number`, each write at most once.
/// Returns the outcome token and the error, if a write failed. The first
/// failed write stops the act; the next pass reads again and resumes it.
pub(super) fn perform(io: &dyn HoldIo, number: u64, plan: &Plan) -> (String, Option<String>) {
    let condition = plan.marker.condition.to_string();
    if plan.act == Act::Close && plan.owner_decision {
        return (
            format!("close_refused:{condition}"),
            Some(format!(
                "structured hold: `{OWNER_DECISION_LABEL}` is on #{number}; the owner closes it"
            )),
        );
    }
    let (done, failed) = match plan.act {
        Act::Lift => ("lifted", "lift_failed"),
        Act::Close => ("closed", "close_failed"),
    };
    let fail = |step: &str, error: String| {
        (
            format!("{failed}:{condition}"),
            Some(format!(
                "structured hold {step} failed on #{number}: {error}"
            )),
        )
    };
    if !plan.audited {
        let body = hold::audit_body(
            plan.act.tag(),
            plan.marker_comment,
            &plan.marker,
            &plan.evidence,
        );
        if let Err(error) = io.post_comment(number, &body) {
            return fail("audit comment", error);
        }
    }
    let result = match plan.act {
        Act::Lift => io
            .remove_label(number, HOLD_LABEL)
            .map_err(|error| ("label removal", error)),
        Act::Close => io
            .add_label(number, SUPERSEDED_LABEL)
            .map_err(|error| ("superseded label", error))
            .and_then(|()| io.close(number).map_err(|error| ("close", error))),
    };
    match result {
        Ok(()) => (format!("{done}:{condition}"), None),
        Err((step, error)) => fail(step, error),
    }
}

/// Why this pass may not act: a dry run, no mutation control, or an
/// autonomy clamp read just now. `Ok` when it may. Pure.
pub(super) fn may_act(apply: bool, has_control: bool, clamp: Option<String>) -> Result<(), String> {
    if !apply {
        return Err("a dry run writes nothing".to_owned());
    }
    if !has_control {
        return Err("no mutation control".to_owned());
    }
    if let Some(why) = clamp {
        return Err(format!("autonomy clamp: {why}"));
    }
    Ok(())
}

/// One held pull request: assess it and, only in enforce mode on a pass
/// that may act, carry out the plan through `act`. The steward's `act`
/// takes the mutation guard around [`perform`].
pub(super) fn evaluate_one(
    io: &dyn HoldIo,
    number: u64,
    mode: Mode,
    may_act: &dyn Fn() -> Result<(), String>,
    targets: &mut Targets,
    act: &dyn Fn(&Plan) -> (String, Option<String>),
) -> (Row, Option<String>) {
    let Assessment { mut row, plan } = assess(io, number, mode, targets);
    let Some(plan) = plan.filter(|_| mode == Mode::Enforce) else {
        return (row, None);
    };
    if let Err(why) = may_act() {
        row.evidence = Some(format!(
            "{}; not acted on: {why}",
            row.evidence.unwrap_or_default()
        ));
        return (row, None);
    }
    let (outcome, error) = act(&plan);
    row.outcome = outcome;
    (row, error)
}

/// What one repository's pass found, by pull request.
#[derive(Debug, Default)]
pub(super) struct Pass {
    pub rows: BTreeMap<u64, Row>,
    pub errors: BTreeMap<u64, String>,
}

/// Run the pass over every held pull request in the census.
pub(super) fn run(
    actions: &GitHubActions,
    repo: &str,
    prs: &[ObservedPr],
    policy: &StewardPolicy,
    apply: bool,
    context: Option<&MutationApplyContext<'_>>,
    stop: &dyn Fn() -> bool,
) -> Pass {
    let mode = policy.ejection_guards.structured_holds;
    let mut pass = Pass::default();
    if mode == Mode::Off {
        return pass;
    }
    let io = GitHubHoldIo { actions, repo };
    let mut targets = Targets::new();
    let held = prs.iter().filter(|pr| {
        pr.fact
            .labels
            .iter()
            .any(|label| label.eq_ignore_ascii_case(HOLD_LABEL))
    });
    for pr in held.take(MAX_PER_PASS) {
        if stop() {
            break;
        }
        let number = pr.fact.number;
        let clamp = || {
            context
                .and_then(|context| context.autonomy)
                .and_then(super::autonomy_pass::Control::clamped_now)
        };
        let gate = || may_act(apply, context.is_some(), clamp());
        let act = |plan: &Plan| match context {
            Some(context) => guarded_perform(context, &io, pr, plan),
            None => (
                "unread".to_owned(),
                Some("structured hold: no mutation control".to_owned()),
            ),
        };
        let (row, error) = evaluate_one(&io, number, mode, &gate, &mut targets, &act);
        if let Some(error) = error {
            pass.errors.insert(number, error);
        }
        let rate_limited = row.outcome == "unread"
            && row
                .evidence
                .as_deref()
                .is_some_and(super::pass_budget::is_rate_limited);
        pass.rows.insert(number, row);
        if rate_limited {
            break;
        }
    }
    pass
}

fn guarded_perform(
    context: &MutationApplyContext<'_>,
    io: &dyn HoldIo,
    pr: &ObservedPr,
    plan: &Plan,
) -> (String, Option<String>) {
    let condition = plan.marker.condition.to_string();
    let guard = match acquire_pr_mutation_guard(
        context.mutation_control,
        context.observation,
        pr,
        "runner steward act on a structured hold",
    ) {
        Ok(guard) => guard,
        Err(error) => {
            let failed = match plan.act {
                Act::Lift => "lift_failed",
                Act::Close => "close_failed",
            };
            return (
                format!("{failed}:{condition}"),
                Some(format!("structured hold mutation guard refused: {error}")),
            );
        }
    };
    let (outcome, error) = perform(io, pr.fact.number, plan);
    let audit = guard.finish(&format!("structured_hold_{outcome}")).err();
    let error = match (error, audit) {
        (Some(error), Some(audit)) => Some(format!("{error}; mutation audit also failed: {audit}")),
        (None, Some(audit)) => Some(format!("structured hold mutation audit failed: {audit}")),
        (error, None) => error,
    };
    (outcome, error)
}

/// Put each row's hold on its report, and each failed act in its error.
pub(super) fn attach(pass: &Pass, reports: &mut [PrReport]) -> bool {
    let mut unhealthy = false;
    for report in reports.iter_mut() {
        if let Some(row) = pass.rows.get(&report.number) {
            report.blocked.structured_hold = Some(row.clone());
        }
        if let Some(error) = pass.errors.get(&report.number) {
            unhealthy = true;
            report.error = Some(match report.error.take() {
                Some(prior) => format!("{prior}; {error}"),
                None => error.clone(),
            });
        }
    }
    unhealthy
}

/// [`HoldIo`] over the steward's GitHub client.
struct GitHubHoldIo<'a> {
    actions: &'a GitHubActions,
    repo: &'a str,
}

fn graphql(actions: &GitHubActions, query: &str, repo: &str, number: u64) -> Result<Value, String> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| format!("invalid repository slug {repo:?}"))?;
    let raw = actions
        .run_gh(&[
            "api".to_owned(),
            "graphql".to_owned(),
            "-f".to_owned(),
            format!("query={query}"),
            "-F".to_owned(),
            format!("owner={owner}"),
            "-F".to_owned(),
            format!("name={name}"),
            "-F".to_owned(),
            format!("number={number}"),
        ])
        .map_err(|error| error.to_string())?;
    let value = serde_json::from_str::<Value>(&raw).map_err(|error| error.to_string())?;
    if value.get("errors").is_some_and(|errors| !errors.is_null()) {
        return Err(first_graphql_error(&raw).unwrap_or_else(|| "GraphQL errors".to_owned()));
    }
    value
        .pointer("/data/repository/pullRequest")
        .filter(|pull| pull.is_object())
        .cloned()
        .ok_or_else(|| format!("{repo}#{number}: no pull request in the answer"))
}

/// Parse [`HOLD_QUERY`]'s pull request. Any field the decision needs that is
/// missing is an error, never a default.
pub(super) fn parse_hold(pull: &Value, number: u64) -> Result<LiveHold, String> {
    if pull.get("number").and_then(Value::as_u64) != Some(number) {
        return Err(format!(
            "the answer names another pull request than #{number}"
        ));
    }
    let state = pull
        .get("state")
        .and_then(Value::as_str)
        .ok_or("no state")?;
    let head = pull
        .get("headRefOid")
        .and_then(Value::as_str)
        .ok_or("no head")?
        .to_owned();
    if pull
        .pointer("/labels/pageInfo/hasNextPage")
        .and_then(Value::as_bool)
        != Some(false)
    {
        return Err("labels not read in full".to_owned());
    }
    let labels = pull
        .pointer("/labels/nodes")
        .and_then(Value::as_array)
        .ok_or("no labels")?
        .iter()
        .filter_map(|node| node.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let comments = pull
        .pointer("/comments/nodes")
        .and_then(Value::as_array)
        .ok_or("no comments")?
        .iter()
        .filter_map(parse_comment)
        .collect();
    let comments_truncated = pull
        .pointer("/comments/pageInfo/hasPreviousPage")
        .and_then(Value::as_bool)
        .ok_or("no comment page info")?;
    let labeled_at = pull
        .pointer("/timelineItems/nodes")
        .and_then(Value::as_array)
        .ok_or("no label events")?
        .iter()
        .filter(|node| {
            node.pointer("/label/name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.eq_ignore_ascii_case(HOLD_LABEL))
        })
        .filter_map(|node| {
            node.get("createdAt")
                .and_then(Value::as_str)
                .and_then(parse_time)
        })
        .max();
    Ok(LiveHold {
        open: state == "OPEN",
        head,
        labels,
        comments,
        labeled_at,
        comments_truncated,
    })
}

fn parse_comment(node: &Value) -> Option<Comment> {
    let trusted = node
        .get("authorAssociation")
        .and_then(Value::as_str)
        .is_some_and(|association| {
            crate::head_approval::TRUSTED_ASSOCIATIONS.contains(&association)
        })
        || fleet_bot(node);
    Some(Comment {
        id: node.get("databaseId").and_then(Value::as_u64)?,
        at: node
            .get("createdAt")
            .and_then(Value::as_str)
            .and_then(parse_time)?,
        body: node.get("body").and_then(Value::as_str)?.to_owned(),
        trusted,
    })
}

/// Posted by the fleet's own App ([`super::superseded::FLEET_APP_LOGINS`]),
/// which `shipyard hold` posts through. Any other bot is not trusted: a
/// marker lifts an admission hold.
fn fleet_bot(node: &Value) -> bool {
    node.pointer("/author/__typename").and_then(Value::as_str) == Some("Bot")
        && node
            .pointer("/author/login")
            .and_then(Value::as_str)
            .is_some_and(|login| {
                let login = login.strip_suffix("[bot]").unwrap_or(login);
                super::superseded::FLEET_APP_LOGINS.contains(&login.to_ascii_lowercase().as_str())
            })
}

/// Parse [`TARGET_QUERY`]'s pull request.
pub(super) fn parse_target(pull: &Value) -> Result<TargetState, String> {
    let merged = pull
        .get("merged")
        .and_then(Value::as_bool)
        .ok_or("no merged field")?;
    let state = pull
        .get("state")
        .and_then(Value::as_str)
        .ok_or("no state")?;
    Ok(match (merged, state) {
        (true, _) => TargetState::Merged,
        (false, "OPEN") => TargetState::Open,
        (false, _) => TargetState::Closed,
    })
}

fn parse_time(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

impl HoldIo for GitHubHoldIo<'_> {
    fn read_hold(&self, number: u64) -> Result<LiveHold, String> {
        graphql(self.actions, HOLD_QUERY, self.repo, number)
            .and_then(|pull| parse_hold(&pull, number))
            .map_err(|error| format!("held pull request unreadable: {error}"))
    }

    fn read_target(&self, target: &Target) -> Result<TargetState, String> {
        // A client scoped to the target's own repository: one repository's
        // token never reads another's.
        let scoped = self.actions.clone().with_repo_override(&target.repo);
        graphql(&scoped, TARGET_QUERY, &target.repo, target.pr).and_then(|pull| parse_target(&pull))
    }

    fn post_comment(&self, number: u64, body: &str) -> Result<(), String> {
        super::merge_group_stall::post_comment(self.actions, self.repo, number, body)
    }

    fn remove_label(&self, number: u64, label: &str) -> Result<(), String> {
        super::handoff::remove_label(self.actions, self.repo, number, label)
            .map_err(|error| error.message().to_owned())
    }

    fn add_label(&self, number: u64, label: &str) -> Result<(), String> {
        super::handoff::run_steward_write(
            self.actions,
            &[
                "api".to_owned(),
                "-X".to_owned(),
                "POST".to_owned(),
                format!("repos/{}/issues/{number}/labels", self.repo),
                "-f".to_owned(),
                format!("labels[]={label}"),
            ],
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    fn close(&self, number: u64) -> Result<(), String> {
        super::handoff::run_steward_write(
            self.actions,
            &[
                "api".to_owned(),
                "-X".to_owned(),
                "PATCH".to_owned(),
                format!("repos/{}/pulls/{number}", self.repo),
                "-f".to_owned(),
                "state=closed".to_owned(),
            ],
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests;
