//! Lift a `shipyard:hold` whose structured marker says it is done.
//!
//! The grammar and the judge live in [`crate::structured_hold`]; this module
//! reads, decides and (under `enforce`) acts, at most once per held pull
//! request per pass.
//!
//! Reads. One GraphQL read per pass lists the open pull requests labelled
//! `shipyard:hold` with their `updatedAt`. A held pull request whose last
//! outcome was `manual` or `holding` is not read again until its
//! `updatedAt` moves or [`RECHECK_AFTER`] passes; otherwise the pass makes
//! one uncached read of it: state, head, labels, the last 100 comments and
//! the last 100 label events (added and removed). A `merged:` or
//! `superseded-by:` condition reads its target once per pass, through a
//! client scoped to the target's own repository; only a merge into that
//! repository's default branch counts. A `released:` condition reads its
//! release the same way. A rate-limited read stops the pass
//! and goes into the repository's `errors`, so the cooldown starts.
//!
//! `[auto_merge] structured_holds` picks the mode:
//!
//! * `off` reads nothing;
//! * `shadow` (the default) records `would_lift:<cond>` and writes nothing;
//! * `enforce`, on an `--apply` pass with no autonomy clamp, takes the PR
//!   mutation guard, posts one audit comment and removes the label. At most
//!   [`MAX_ACTS_PER_PASS`] lifts per repository per pass. A failed lift is
//!   counted in the ledger per pull request, marker and act; after
//!   [`MAX_ATTEMPTS`] it is terminal (`lift_failed:<cond>`) and nothing is
//!   written for that marker again.
//!
//! `superseded-by` is report-only in this slice: `would_close:<cond>` in
//! every mode. Closing waits on the superseded-close policy
//! (`docs/superseded-close.md`).
//!
//! A lift does not admit anything this pass: the row keeps its census
//! decision, and the next pass judges the pull request from a fresh read
//! like any other.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{GitHubActions, MutationApplyContext, ObservedPr, PrReport, acquire_pr_mutation_guard};
use crate::advance::Target;
use crate::auto_arm::first_graphql_error;
use crate::merge_steward::StewardPolicy;
use crate::structured_hold::{
    self as hold, Comment, Condition, HOLD_LABEL, Kind, LIFT, LabelEvents, Marker, Mode, Release,
    TargetState, Verdict,
};

/// Held pull requests read per repository per pass.
pub(super) const MAX_PER_PASS: usize = 30;
/// Lifts per repository per pass.
pub(super) const MAX_ACTS_PER_PASS: usize = 5;
/// Failed attempts at one act on one marker before it is terminal.
pub(super) const MAX_ATTEMPTS: u32 = 3;
/// How long a `manual` or `holding` outcome is reused while the pull
/// request's `updatedAt` stays the same.
pub(super) const RECHECK_AFTER: Duration = Duration::minutes(30);

/// The open held pull requests and their `updatedAt`, in one read.
pub(super) const INDEX_QUERY: &str = "query($owner:String!,$name:String!){repository(owner:$owner,name:$name){pullRequests(states:OPEN,labels:[\"shipyard:hold\"],first:100){pageInfo{hasNextPage} nodes{number updatedAt}}}}";
/// One read of a held pull request.
pub(super) const HOLD_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){pullRequest(number:$number){number state headRefOid labels(first:100){pageInfo{hasNextPage} nodes{name}} comments(last:100){pageInfo{hasPreviousPage} nodes{databaseId createdAt body isMinimized authorAssociation author{__typename login}}} timelineItems(itemTypes:[LABELED_EVENT,UNLABELED_EVENT],last:100){nodes{__typename ... on LabeledEvent{createdAt label{name}} ... on UnlabeledEvent{createdAt label{name}}}}}}}";
/// One read of a condition's target and the metadata needed to validate it.
const TARGET_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){repository(owner:$owner,name:$name){defaultBranchRef{name} pullRequest:issueOrPullRequest(number:$number){__typename ... on Issue{number issueState:state timelineItems(last:1,itemTypes:[CLOSED_EVENT]){nodes{... on ClosedEvent{actor{__typename login}}}}} ... on PullRequest{number state merged baseRefName}}}}";

/// One read of the release a `released:` condition names.
pub(super) const RELEASE_QUERY: &str = "query($owner:String!,$name:String!,$tag:String!){repository(owner:$owner,name:$name){release(tagName:$tag){tagName isDraft publishedAt}}}";

/// What the row says about a hold.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Row {
    /// `manual`, `structured`, or `unknown` when the hold could not be read.
    pub kind: String,
    /// The structured hold's condition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    /// The structured hold's reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Who placed the structured hold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placer: Option<String>,
    /// The comment that carries the marker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker_comment: Option<u64>,
    /// `manual`, `holding`, `unread`, `label_gone`, `not_open`,
    /// `check_reason:<cond>`, `would_lift:<cond>`, `would_close:<cond>`, `lifted:<cond>` or
    /// `lift_failed:<cond>`.
    pub outcome: String,
    /// The facts behind the outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    /// Marker lines that did not parse.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub malformed: Vec<String>,
    /// Marker lines that do not count.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<String>,
    /// The mode the pass ran under: `shadow` or `enforce`.
    pub mode: String,
    /// The outcome is a cached one: the pull request was not read again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cached: bool,
}

/// What the ledger keeps between passes.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct State {
    /// The last `manual` or `holding` outcome, keyed `repo#pr` (lowercase
    /// repository).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cache: BTreeMap<String, Cached>,
    /// Failed attempts, keyed `repo#pr:<marker comment>:<act>`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attempts: BTreeMap<String, u32>,
}

impl State {
    pub(super) fn is_empty(&self) -> bool {
        self.cache.is_empty() && self.attempts.is_empty()
    }
}

/// One cached outcome.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Cached {
    pub updated_at: String,
    pub checked_at: DateTime<Utc>,
    pub row: Row,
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
    /// When the hold label was last removed, if it ever was.
    pub unlabeled_at: Option<DateTime<Utc>>,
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
    /// The open held pull requests and their `updatedAt`.
    fn read_index(&self) -> Result<BTreeMap<u64, String>, String>;
    fn read_hold(&self, number: u64) -> Result<LiveHold, String>;
    fn read_target(&self, target: &Target) -> Result<TargetState, String>;
    fn read_release(&self, release: &Release) -> Result<TargetState, String>;
    fn post_comment(&self, number: u64, body: &str) -> Result<(), String>;
    fn remove_label(&self, number: u64, label: &str) -> Result<(), String>;
}

/// What [`assess`] found: the row, and the lift owed when a condition is met.
#[derive(Clone, Debug)]
pub(super) struct Assessment {
    pub row: Row,
    pub plan: Option<Plan>,
}

/// A lift and what it needs.
#[derive(Clone, Debug)]
pub(super) struct Plan {
    pub marker: Marker,
    pub marker_comment: u64,
    pub evidence: String,
    /// The audit comment for this lift and marker is already posted.
    pub audited: bool,
}

/// The cache of target reads for one pass, keyed `owner/repo#n` (lowercase)
/// or `owner/repo@tag`.
pub(super) type Targets = BTreeMap<String, Result<TargetState, String>>;

/// The state `condition` waits on, read at most once per pass; `None` when
/// it waits on the head alone.
fn read_condition<'a>(
    io: &dyn HoldIo,
    condition: &Condition,
    targets: &'a mut Targets,
) -> Option<&'a Result<TargetState, String>> {
    if let Condition::Released(release) = condition {
        // A tag is case-sensitive, so its key is kept as written.
        return Some(
            targets
                .entry(release.label())
                .or_insert_with(|| io.read_release(release)),
        );
    }
    let target = condition.target()?;
    Some(
        targets
            .entry(target.label().to_ascii_lowercase())
            .or_insert_with(|| io.read_target(target)),
    )
}

/// Read pull request `number` and judge its hold. Writes nothing.
pub(super) fn assess(
    io: &dyn HoldIo,
    repo: &str,
    number: u64,
    mode: Mode,
    targets: &mut Targets,
) -> Assessment {
    let mut row = Row {
        kind: "unknown".to_owned(),
        mode: mode.label().to_owned(),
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
    let Some(added) = live.labeled_at else {
        return unread(
            row,
            format!("no event adding `{HOLD_LABEL}` was read, so no marker can be bound to it"),
        );
    };
    let selection = hold::select(
        &live.comments,
        LabelEvents {
            added,
            removed: live.unlabeled_at,
        },
    );
    row.malformed = selection.malformed;
    row.ignored = selection.ignored;
    let Kind::Structured { marker, comment_id } = selection.kind else {
        "manual".clone_into(&mut row.kind);
        "manual".clone_into(&mut row.outcome);
        if live.comments_truncated {
            row.evidence =
                Some("only the last 100 comments were read; no marker among them".to_owned());
        }
        return Assessment { row, plan: None };
    };
    "structured".clone_into(&mut row.kind);
    row.condition = Some(marker.condition.to_string());
    row.reason = Some(marker.reason.clone());
    row.placer = Some(marker.placer.clone());
    row.marker_comment = Some(comment_id);
    let target = read_condition(io, &marker.condition, targets);
    let condition = marker.condition.to_string();
    match hold::evaluate(&marker.condition, &live.head, target) {
        Verdict::Holding(why) => {
            "holding".clone_into(&mut row.outcome);
            row.evidence = Some(why);
            Assessment { row, plan: None }
        }
        Verdict::Unread(why) => unread(row, why),
        Verdict::Superseded(evidence) => {
            row.outcome = format!("would_close:{condition}");
            row.evidence = Some(format!(
                "{evidence}; report only: closing waits on the superseded-close policy"
            ));
            Assessment { row, plan: None }
        }
        Verdict::Lift(evidence) => {
            let held = Target {
                repo: repo.to_owned(),
                pr: number,
            };
            let others = hold::other_targets(&marker.reason, &held, &marker.condition);
            if !marker.only && !others.is_empty() {
                row.outcome = format!("check_reason:{condition}");
                row.evidence = Some(format!(
                    "{evidence}, but the reason also names {}, which nobody checks: remove the \
                     label by hand, or place the hold again with --only-this-condition",
                    others.join(", ")
                ));
                return Assessment { row, plan: None };
            }
            row.outcome = format!("would_lift:{condition}");
            row.evidence = Some(evidence.clone());
            let audited = hold::audited(&live.comments, LIFT, comment_id);
            Assessment {
                row,
                plan: Some(Plan {
                    marker,
                    marker_comment: comment_id,
                    evidence,
                    audited,
                }),
            }
        }
    }
}

/// Lift the hold on pull request `number`: post the audit comment (unless
/// the fleet App already did), then remove the label. Returns the outcome
/// token and the error, if a write failed. The first failed write stops it.
pub(super) fn perform(io: &dyn HoldIo, number: u64, plan: &Plan) -> (String, Option<String>) {
    let condition = plan.marker.condition.to_string();
    let fail = |step: &str, error: String| {
        (
            format!("lift_failed:{condition}"),
            Some(format!(
                "structured hold {step} failed on #{number}: {error}"
            )),
        )
    };
    if !plan.audited {
        let body = hold::audit_body(plan.marker_comment, &plan.marker, &plan.evidence);
        if let Err(error) = io.post_comment(number, &body) {
            return fail("audit comment", error);
        }
    }
    match io.remove_label(number, HOLD_LABEL) {
        Ok(()) => (format!("lifted:{condition}"), None),
        Err(error) => fail("label removal", error),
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

/// What one repository's pass found, by pull request.
#[derive(Debug, Default)]
pub(super) struct Pass {
    pub rows: BTreeMap<u64, Row>,
    pub errors: BTreeMap<u64, String>,
    /// The rate-limit error that stopped the pass, for the repository's
    /// `errors`.
    pub rate_limit: Option<String>,
}

/// What an act did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Acted {
    /// It wrote, or tried to: the outcome token, and the error if a write
    /// failed (which counts as an attempt).
    Done(String, Option<String>),
    /// Refused before any write; not an attempt.
    Refused(String),
}

/// What [`run_with`] needs besides the reads.
pub(super) struct PassInput<'a> {
    pub repo: &'a str,
    /// The held pull requests in the census, in census order.
    pub held: Vec<u64>,
    pub mode: Mode,
    /// Whether this pass may act, read right before each act.
    pub gate: &'a dyn Fn() -> Result<(), String>,
    /// The act: the steward's takes the mutation guard around [`perform`].
    pub act: &'a dyn Fn(u64, &Plan) -> Acted,
    pub stop: &'a dyn Fn() -> bool,
    pub now: DateTime<Utc>,
}

/// Run the pass over every held pull request in the census.
#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    actions: &GitHubActions,
    repo: &str,
    prs: &[ObservedPr],
    policy: &StewardPolicy,
    apply: bool,
    context: Option<&MutationApplyContext<'_>>,
    state: &mut State,
    stop: &dyn Fn() -> bool,
) -> Pass {
    let mode = policy.ejection_guards.structured_holds;
    if mode == Mode::Off {
        return Pass::default();
    }
    let io = GitHubHoldIo { actions, repo };
    let held: Vec<u64> = prs
        .iter()
        .filter(|pr| {
            pr.fact
                .labels
                .iter()
                .any(|label| label.eq_ignore_ascii_case(HOLD_LABEL))
        })
        .map(|pr| pr.fact.number)
        .collect();
    let clamp = || {
        context
            .and_then(|context| context.autonomy)
            .and_then(super::autonomy_pass::Control::clamped_now)
    };
    let gate = || may_act(apply, context.is_some(), clamp());
    let act = |number: u64, plan: &Plan| match (
        context,
        prs.iter().find(|pr| pr.fact.number == number),
    ) {
        (Some(context), Some(pr)) => guarded_perform(context, &io, pr, plan),
        _ => Acted::Refused("no mutation control".to_owned()),
    };
    run_with(
        &io,
        &PassInput {
            repo,
            held,
            mode,
            gate: &gate,
            act: &act,
            stop,
            now: Utc::now(),
        },
        state,
    )
}

/// [`run`] over any reads, gate and act.
pub(super) fn run_with(io: &dyn HoldIo, input: &PassInput<'_>, state: &mut State) -> Pass {
    let mut pass = Pass::default();
    let repo = input.repo.to_ascii_lowercase();
    let key = |number: u64| format!("{repo}#{number}");
    forget_unheld(state, &repo, &input.held);
    if input.held.is_empty() {
        return pass;
    }
    let index = match io.read_index() {
        Ok(index) => index,
        Err(error) if super::pass_budget::is_rate_limited(&error) => {
            pass.rate_limit = Some(format!("structured holds stopped: {error}"));
            return pass;
        }
        // Without the index nothing is reused: every held row is read.
        Err(_) => BTreeMap::new(),
    };
    let mut targets = Targets::new();
    let mut acts = 0;
    for &number in input.held.iter().take(MAX_PER_PASS) {
        if (input.stop)() {
            break;
        }
        let name = key(number);
        let updated_at = index.get(&number);
        if let Some(cached) = state.cache.get(&name)
            && updated_at == Some(&cached.updated_at)
            && input.now - cached.checked_at < RECHECK_AFTER
        {
            let mut row = cached.row.clone();
            row.cached = true;
            input.mode.label().clone_into(&mut row.mode);
            pass.rows.insert(number, row);
            continue;
        }
        let Assessment { mut row, plan } = assess(io, input.repo, number, input.mode, &mut targets);
        if row.outcome == "unread"
            && row
                .evidence
                .as_deref()
                .is_some_and(super::pass_budget::is_rate_limited)
        {
            pass.rate_limit = Some(format!(
                "structured holds stopped: {}",
                row.evidence.clone().unwrap_or_default()
            ));
            pass.rows.insert(number, row);
            break;
        }
        if let Some(plan) = plan.filter(|_| input.mode == Mode::Enforce) {
            let lifted = act_on(input, state, &name, number, &plan, acts, &mut row);
            if let Some(error) = lifted.error {
                pass.errors.insert(number, error);
            }
            acts += usize::from(lifted.acted);
        }
        match updated_at {
            Some(updated_at) if matches!(row.outcome.as_str(), "manual" | "holding") => {
                state.cache.insert(
                    name,
                    Cached {
                        updated_at: updated_at.clone(),
                        checked_at: input.now,
                        row: row.clone(),
                    },
                );
            }
            _ => {
                state.cache.remove(&name);
            }
        }
        pass.rows.insert(number, row);
    }
    pass
}

/// Drop cached outcomes and attempt counts of this repository's pull
/// requests that are no longer held.
fn forget_unheld(state: &mut State, repo: &str, held: &[u64]) {
    let held_keys: Vec<String> = held
        .iter()
        .map(|number| format!("{repo}#{number}"))
        .collect();
    let prefix = format!("{repo}#");
    state
        .cache
        .retain(|name, _| !name.starts_with(&prefix) || held_keys.contains(name));
    state.attempts.retain(|name, _| {
        !name.starts_with(&prefix)
            || held_keys.iter().any(|held| {
                name.strip_prefix(held.as_str())
                    .is_some_and(|rest| rest.starts_with(':'))
            })
    });
}

/// What [`act_on`] did.
struct Lifted {
    /// It called the act (which counts toward the per-pass cap).
    acted: bool,
    error: Option<String>,
}

/// Lift one met hold under enforce, unless it is terminal, the cap is
/// reached or the gate refuses; count a failed attempt.
fn act_on(
    input: &PassInput<'_>,
    state: &mut State,
    name: &str,
    number: u64,
    plan: &Plan,
    acts: usize,
    row: &mut Row,
) -> Lifted {
    let attempt_key = format!("{name}:{}:{LIFT}", plan.marker_comment);
    let attempts = state.attempts.get(&attempt_key).copied().unwrap_or(0);
    let note = |row: &mut Row, why: &str| {
        row.evidence = Some(format!(
            "{}; not acted on: {why}",
            row.evidence.clone().unwrap_or_default()
        ));
    };
    let idle = Lifted {
        acted: false,
        error: None,
    };
    if attempts >= MAX_ATTEMPTS {
        row.outcome = format!("lift_failed:{}", plan.marker.condition);
        note(
            row,
            &format!(
                "gave up after {attempts} failed attempts; remove the label by hand or post a \
                 new marker"
            ),
        );
        return idle;
    }
    if acts >= MAX_ACTS_PER_PASS {
        note(
            row,
            "the per-pass lift cap is reached; the next pass lifts it",
        );
        return idle;
    }
    if let Err(why) = (input.gate)() {
        note(row, &why);
        return idle;
    }
    match (input.act)(number, plan) {
        Acted::Refused(why) => {
            note(row, &why);
            Lifted {
                acted: true,
                error: None,
            }
        }
        Acted::Done(outcome, Some(error)) => {
            row.outcome = outcome;
            state.attempts.insert(attempt_key, attempts + 1);
            Lifted {
                acted: true,
                error: Some(error),
            }
        }
        Acted::Done(outcome, None) => {
            row.outcome = outcome;
            state.attempts.remove(&attempt_key);
            Lifted {
                acted: true,
                error: None,
            }
        }
    }
}

fn guarded_perform(
    context: &MutationApplyContext<'_>,
    io: &dyn HoldIo,
    pr: &ObservedPr,
    plan: &Plan,
) -> Acted {
    let guard = match acquire_pr_mutation_guard(
        context.mutation_control,
        context.observation,
        pr,
        "runner steward lift a structured hold",
    ) {
        Ok(guard) => guard,
        // Refused before any write (a central HOLD, an uncertain mutation,
        // another machine's authority): not an attempt.
        Err(error) => return Acted::Refused(format!("mutation guard refused: {error}")),
    };
    let plan = match revalidate_plan(io, &pr.fact.head_sha, plan) {
        Ok(plan) => plan,
        Err(reason) => return Acted::Refused(reason),
    };
    let (outcome, error) = perform(io, pr.fact.number, &plan);
    let audit = guard.finish(&format!("structured_hold_{outcome}")).err();
    let error = match (error, audit) {
        (Some(error), Some(audit)) => Some(format!("{error}; mutation audit also failed: {audit}")),
        (None, Some(audit)) => Some(format!("structured hold mutation audit failed: {audit}")),
        (error, None) => error,
    };
    Acted::Done(outcome, error)
}

/// Read again what can become untrue after the assessment: an issue can be
/// reopened, and a release deleted or turned back into a draft.
fn revalidate_plan(io: &dyn HoldIo, head: &str, plan: &Plan) -> Result<Plan, String> {
    let condition = &plan.marker.condition;
    if !matches!(condition, Condition::Closed(_) | Condition::Released(_)) {
        return Ok(plan.clone());
    }
    let mut fresh = Targets::new();
    let state = read_condition(io, condition, &mut fresh);
    match hold::evaluate(condition, head, state) {
        Verdict::Lift(evidence) => Ok(Plan {
            evidence,
            ..plan.clone()
        }),
        Verdict::Holding(reason) | Verdict::Unread(reason) => Err(format!(
            "{condition} no longer authorizes the lift: {reason}"
        )),
        Verdict::Superseded(reason) => Err(format!(
            "{condition} returned an unexpected superseded verdict: {reason}"
        )),
    }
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

/// Run `query` against `repo` and return its `repository` object.
fn graphql(
    actions: &GitHubActions,
    query: &str,
    repo: &str,
    number: Option<u64>,
) -> Result<Value, String> {
    let number = number.map(|number| ["-F".to_owned(), format!("number={number}")]);
    graphql_with(
        actions,
        query,
        repo,
        number.as_ref().map_or(&[], |args| args),
    )
}

/// [`graphql`] with any extra arguments.
fn graphql_with(
    actions: &GitHubActions,
    query: &str,
    repo: &str,
    extra: &[String],
) -> Result<Value, String> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| format!("invalid repository slug {repo:?}"))?;
    let mut args = vec![
        "api".to_owned(),
        "graphql".to_owned(),
        "-f".to_owned(),
        format!("query={query}"),
        "-F".to_owned(),
        format!("owner={owner}"),
        "-F".to_owned(),
        format!("name={name}"),
    ];
    args.extend_from_slice(extra);
    let raw = actions.run_gh(&args).map_err(|error| error.to_string())?;
    let value = serde_json::from_str::<Value>(&raw).map_err(|error| error.to_string())?;
    if value.get("errors").is_some_and(|errors| !errors.is_null()) {
        return Err(first_graphql_error(&raw).unwrap_or_else(|| "GraphQL errors".to_owned()));
    }
    value
        .pointer("/data/repository")
        .filter(|repository| repository.is_object())
        .cloned()
        .ok_or_else(|| format!("{repo}: no repository in the answer"))
}

fn pull_request(repository: &Value, label: &str) -> Result<Value, String> {
    repository
        .get("pullRequest")
        .filter(|pull| pull.is_object())
        .cloned()
        .ok_or_else(|| format!("{label}: no pull request in the answer"))
}

/// Parse [`INDEX_QUERY`]'s repository: held pull request number to
/// `updatedAt`. A truncated list or a malformed node is an error.
pub(super) fn parse_index(repository: &Value) -> Result<BTreeMap<u64, String>, String> {
    if repository
        .pointer("/pullRequests/pageInfo/hasNextPage")
        .and_then(Value::as_bool)
        != Some(false)
    {
        return Err("held pull requests not listed in full".to_owned());
    }
    repository
        .pointer("/pullRequests/nodes")
        .and_then(Value::as_array)
        .ok_or("no pull requests")?
        .iter()
        .map(|node| {
            Ok((
                node.get("number")
                    .and_then(Value::as_u64)
                    .ok_or("a pull request without a number")?,
                node.get("updatedAt")
                    .and_then(Value::as_str)
                    .ok_or("a pull request without updatedAt")?
                    .to_owned(),
            ))
        })
        .collect()
}

/// Parse [`HOLD_QUERY`]'s pull request. Any field the decision needs that is
/// missing, and any malformed node, is an error, never a default.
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
        .map(|node| {
            node.get("name")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| "a label without a name".to_owned())
        })
        .collect::<Result<Vec<_>, String>>()?;
    let comments = pull
        .pointer("/comments/nodes")
        .and_then(Value::as_array)
        .ok_or("no comments")?
        .iter()
        .map(parse_comment)
        .collect::<Result<Vec<_>, String>>()?;
    let comments_truncated = pull
        .pointer("/comments/pageInfo/hasPreviousPage")
        .and_then(Value::as_bool)
        .ok_or("no comment page info")?;
    let mut labeled_at = None;
    let mut unlabeled_at = None;
    for node in pull
        .pointer("/timelineItems/nodes")
        .and_then(Value::as_array)
        .ok_or("no label events")?
    {
        let kind = node
            .get("__typename")
            .and_then(Value::as_str)
            .ok_or("a label event without a type")?;
        let name = node
            .pointer("/label/name")
            .and_then(Value::as_str)
            .ok_or("a label event without a label")?;
        let at = node
            .get("createdAt")
            .and_then(Value::as_str)
            .and_then(parse_time)
            .ok_or("a label event without a time")?;
        if !name.eq_ignore_ascii_case(HOLD_LABEL) {
            continue;
        }
        let slot = match kind {
            "LabeledEvent" => &mut labeled_at,
            "UnlabeledEvent" => &mut unlabeled_at,
            other => return Err(format!("unexpected timeline item {other}")),
        };
        if slot.is_none_or(|seen| at > seen) {
            *slot = Some(at);
        }
    }
    Ok(LiveHold {
        open: state == "OPEN",
        head,
        labels,
        comments,
        labeled_at,
        unlabeled_at,
        comments_truncated,
    })
}

fn parse_comment(node: &Value) -> Result<Comment, String> {
    let id = node
        .get("databaseId")
        .and_then(Value::as_u64)
        .ok_or("a comment without an id")?;
    let fleet_app = fleet_bot(node);
    Ok(Comment {
        id,
        at: node
            .get("createdAt")
            .and_then(Value::as_str)
            .and_then(parse_time)
            .ok_or_else(|| format!("comment {id} without a time"))?,
        body: node
            .get("body")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("comment {id} without a body"))?
            .to_owned(),
        trusted: fleet_app
            || node
                .get("authorAssociation")
                .and_then(Value::as_str)
                .is_some_and(|association| {
                    crate::head_approval::TRUSTED_ASSOCIATIONS.contains(&association)
                }),
        fleet_app,
        minimized: node
            .get("isMinimized")
            .and_then(Value::as_bool)
            .ok_or_else(|| format!("comment {id} without isMinimized"))?,
    })
}

/// Posted by the fleet's own App ([`super::superseded::FLEET_APP_LOGINS`]),
/// which `shipyard hold` and the steward post through. Any other bot is not
/// trusted: a marker lifts an admission hold.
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

/// Parse [`TARGET_QUERY`]'s repository for pull request or issue `number`. Merged
/// counts only into the repository's default branch.
pub(super) fn parse_target(repository: &Value, number: u64) -> Result<TargetState, String> {
    let pull = pull_request(repository, &format!("#{number}"))?;
    let typename = pull
        .get("__typename")
        .and_then(Value::as_str)
        .ok_or("target has no GraphQL type discriminator")?;
    if pull.get("number").and_then(Value::as_u64) != Some(number) {
        return Err(format!("the answer names another target than #{number}"));
    }
    match typename {
        "Issue" => {
            if pull.get("merged").is_some() || pull.get("baseRefName").is_some() {
                return Err("issue response contains pull request fields".to_owned());
            }
            match pull.get("issueState").and_then(Value::as_str) {
                Some("OPEN") => Ok(TargetState::IssueOpen),
                Some("CLOSED") => {
                    let closed_by = pull
                        .pointer("/timelineItems/nodes/0/actor")
                        .ok_or("closed issue has no closer")?;
                    let typename = closed_by.get("__typename").and_then(Value::as_str);
                    let login = closed_by.get("login").and_then(Value::as_str);
                    let trusted = typename == Some("Bot")
                        && login.is_some_and(|login| {
                            let login = login.strip_suffix("[bot]").unwrap_or(login);
                            super::superseded::FLEET_APP_LOGINS
                                .contains(&login.to_ascii_lowercase().as_str())
                        });
                    if trusted {
                        Ok(TargetState::IssueClosed)
                    } else {
                        Err("closed issue was not closed by the fleet App".to_owned())
                    }
                }
                Some(other) => Err(format!("unknown issue state {other}")),
                None => Err("issue response has no state".to_owned()),
            }
        }
        "PullRequest" => {
            if pull.get("issueState").is_some() || pull.get("timelineItems").is_some() {
                return Err("pull request response contains issue fields".to_owned());
            }
            let default = repository
                .pointer("/defaultBranchRef/name")
                .and_then(Value::as_str)
                .ok_or("no default branch")?;
            let merged = pull
                .get("merged")
                .and_then(Value::as_bool)
                .ok_or("no merged field")?;
            let state = pull
                .get("state")
                .and_then(Value::as_str)
                .ok_or("no state")?;
            let base = pull
                .get("baseRefName")
                .and_then(Value::as_str)
                .ok_or("no base branch")?;
            Ok(match (merged, state) {
                (true, _) if base == default => TargetState::Merged,
                (true, _) => TargetState::MergedElsewhere,
                (false, "OPEN") => TargetState::Open,
                (false, _) => TargetState::Closed,
            })
        }
        other => Err(format!("unknown target GraphQL type {other}")),
    }
}

/// Parse [`RELEASE_QUERY`]'s repository for the release of `tag`. Only an
/// explicit `null` means that there is no release; anything missing or
/// contradictory is an error, never "published".
pub(super) fn parse_release(repository: &Value, tag: &str) -> Result<TargetState, String> {
    let release = repository
        .get("release")
        .ok_or("no release field in the answer")?;
    if release.is_null() {
        return Ok(TargetState::NoRelease);
    }
    if release.get("tagName").and_then(Value::as_str) != Some(tag) {
        return Err(format!("the answer names another release than {tag}"));
    }
    match release.get("isDraft").and_then(Value::as_bool) {
        Some(true) => Ok(TargetState::ReleaseDraft),
        Some(false) => release
            .get("publishedAt")
            .and_then(Value::as_str)
            .and_then(parse_time)
            .map(|_| TargetState::ReleasePublished)
            .ok_or_else(|| "a release that is no draft has no publication time".to_owned()),
        None => Err("the release does not say whether it is a draft".to_owned()),
    }
}

fn parse_time(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

impl HoldIo for GitHubHoldIo<'_> {
    fn read_index(&self) -> Result<BTreeMap<u64, String>, String> {
        graphql(self.actions, INDEX_QUERY, self.repo, None)
            .and_then(|repository| parse_index(&repository))
            .map_err(|error| format!("held pull requests unreadable: {error}"))
    }

    fn read_hold(&self, number: u64) -> Result<LiveHold, String> {
        graphql(self.actions, HOLD_QUERY, self.repo, Some(number))
            .and_then(|repository| pull_request(&repository, &format!("#{number}")))
            .and_then(|pull| parse_hold(&pull, number))
            .map_err(|error| format!("held pull request unreadable: {error}"))
    }

    fn read_target(&self, target: &Target) -> Result<TargetState, String> {
        // A client scoped to the target's own repository: one repository's
        // token never reads another's.
        let scoped = self.actions.clone().with_repo_override(&target.repo);
        graphql(&scoped, TARGET_QUERY, &target.repo, Some(target.pr))
            .and_then(|repository| parse_target(&repository, target.pr))
    }

    fn read_release(&self, release: &Release) -> Result<TargetState, String> {
        let scoped = self.actions.clone().with_repo_override(&release.repo);
        // `-f` keeps the tag a string: `-F` would turn a tag `2026` into a number.
        let tag = ["-f".to_owned(), format!("tag={}", release.tag)];
        graphql_with(&scoped, RELEASE_QUERY, &release.repo, &tag)
            .and_then(|repository| parse_release(&repository, &release.tag))
    }

    fn post_comment(&self, number: u64, body: &str) -> Result<(), String> {
        super::merge_group_stall::post_comment(self.actions, self.repo, number, body)
    }

    fn remove_label(&self, number: u64, label: &str) -> Result<(), String> {
        super::handoff::remove_label(self.actions, self.repo, number, label)
            .map_err(|error| error.message().to_owned())
    }
}

#[cfg(test)]
mod tests;
