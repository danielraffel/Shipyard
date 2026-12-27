//! The steward's dwell-time limits and next-to-admit ranking, for one
//! repository's pass ([`crate::merge_steward::dwell`],
//! [`crate::merge_steward::next_admit`]).
//!
//! Runs after every row is classified, on the rows and reads the pass already
//! has. The only extra GitHub traffic is an act's own revalidation and
//! mutation, at most once per pull request, state and head: no polling, and
//! nothing proportional to the number of open pull requests. Stacked pull
//! requests are seen through the open-pull-request listing the carried-commit
//! check already read this pass, when it read one.
//!
//! What it writes:
//!
//! * the dwell state, in the steward ledger (`dwell`), so ages survive ticks;
//! * each act's intent, saved to the ledger before the side effect, so a
//!   crash can never repeat it;
//! * each new escalation, appended to the overdue feed
//!   (`<state>/steward-dwell/overdue.jsonl`) for fleet-loop or a model pass,
//!   and named in the tick report so `shipyard relay` delivers it to the
//!   owning session when an owner record exists. Higher unowned escalations
//!   page the configured lead through the same relay transport;
//! * a per-repository snapshot (`<state>/steward-dwell/<repo>.json`) that
//!   `shipyard overdue` and `shipyard next` read without touching GitHub.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use super::carried_commits::OpenPr;
use super::next_action::NextAction;
use super::{
    GitHubActions, MutationControl, ObservedPr, PrReport, RepoObservation, StewardJob,
    StewardLedger, StewardPolicy, StewardPullRequest, StewardRun,
};
use crate::merge_steward::dwell::{
    self, ActKind, ActMode, ActRecord, Actable, Disposition, DwellPolicy, DwellRepoState,
    DwellState, PendingLeadPage, Planned, Sighting,
};
use crate::merge_steward::next_admit::{self, OthersState, RankInput, Ranked};
use crate::merge_steward::selected_required_check;
use crate::owner_registry::{self, Source};
use crate::relay::config::{Mode, RelayConfig};
use crate::relay::dwell_delivery::{Disposition as DeliveryDisposition, DwellDelivery};
use crate::relay::transport::{CmuxRunner, DEADLINE_SPENT, Routes, SEND_NOT_LAUNCHED, SendGuard};

/// The feed and snapshot directory under the state directory.
pub(crate) const DIR: &str = "steward-dwell";
/// The append-only overdue feed.
pub(crate) const FEED: &str = "overdue.jsonl";
/// Feed size past which it is rotated to `overdue.jsonl.1`.
const FEED_ROTATE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PAGES_PER_PASS: usize = 5;

/// The ledger key of one repository and base: a steward run for another
/// base never touches this one's dwell state.
pub(super) fn dwell_key(repo: &str, base: &str) -> String {
    format!("{}@{}", repo.to_ascii_lowercase(), base)
}

/// The dwell section of one repository's tick report.
#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct DwellRepoReport {
    /// Whether GitHub-writing acts run (`[auto_merge.dwell] act`).
    pub act_mode: ActMode,
    /// Pull requests with a tracked dwell.
    pub tracked: usize,
    /// Every pull request past its limit, worst first.
    pub overdue: Vec<OverdueRecord>,
    /// Pending escalations assigned to direct paging in this tick.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub pending_lead_pages: BTreeSet<PendingLeadPage>,
    /// Direct lead attempts that the ordinary relay must not repeat.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub attempted_lead_pages: BTreeSet<PendingLeadPage>,
    /// The closest to mergeable, with the single thing each needs.
    pub next_to_admit: Vec<Ranked>,
    /// Compact census for read-only fleet reporting, including rows outside the top five.
    pub fleet_rows: Vec<Value>,
    /// Oldest reviewer HOLD in this repository, formatted for the tick
    /// summary as `#<pr>:<minutes>`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold_age_max: Option<String>,
    /// Reviewer HOLDs older than 60 minutes with no repair push/comment seen.
    pub holds_over_60_no_push: usize,
    /// Pull requests whose reviewer HOLD has exceeded the 120-minute stale
    /// threshold.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stale_holds: Vec<u64>,
    /// Every ranked pull request, closest first: the order the next pass
    /// evaluates admission candidates in.
    pub ranking: Vec<u64>,
    /// `reused` when the pass's open-pull-request listing showed stacked
    /// pull requests; `not_read_this_pass` otherwise (stacked entries hold).
    pub stack_listing: &'static str,
    /// New escalations this pass emitted.
    pub escalations_new: usize,
    /// Escalations owed but deferred by the per-pass cap.
    pub escalations_deferred: usize,
    /// The base head this pass observed, when it read one. Absent means the
    /// base was not observed, which is no evidence a base alarm cleared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_observed: Option<String>,
    /// Pull requests eligible for the base-stall clock this pass; with
    /// `base_observed`, the proof that none is waiting on the base.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_eligible: Option<usize>,
    /// Whether the base-stalled detector was enabled for this fresh policy
    /// observation. `Some(false)` is affirmative evidence that a prior alarm
    /// should be cleared; `None` means an older report did not record it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_stalled_enabled: Option<bool>,
    /// Why the base config could not be read (the defaults applied).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_read_error: Option<String>,
    /// Dwell failures that did not stop the pass.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

/// One overdue pull request, as the tick report, the feed and `shipyard
/// overdue` show it.
#[derive(Clone, Debug, Serialize)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct OverdueRecord {
    /// Always `overdue`.
    pub kind: &'static str,
    /// `OWNER/REPO`.
    pub repo: String,
    /// Pull request number.
    pub pr: u64,
    /// The dwell state.
    pub state: DwellState,
    /// The `blocked_on` token behind it.
    pub blocked_on: String,
    /// The head.
    pub head: String,
    #[serde(default)]
    pub base_ref: Option<String>,
    /// Waiting PR head for a base incident; `head` remains the base key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_pr_head: Option<String>,
    /// When it entered the state.
    pub entered_at: DateTime<Utc>,
    /// Minutes in the state.
    pub age_minutes: i64,
    /// The configured limit.
    pub limit_minutes: u32,
    /// Minutes past the limit.
    pub over_minutes: i64,
    /// Escalation level (1 at the limit, doubling).
    pub level: u32,
    /// Highest level the steward has emitted for this state and head: the
    /// relay delivers a level once it is emitted, even from a later tick.
    pub escalated_level: u32,
    /// The steward's next action for the row, when the census classified it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<NextAction>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stale_hold: bool,
    /// Who should move it.
    pub owner: OwnerRef,
    /// The mechanical act, if any, and what became of it.
    pub act: Disposition,
    /// The act's outcome this pass, when it ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub act_outcome: Option<String>,
    /// Whether this pass emitted a new escalation for it.
    pub escalated: bool,
    /// An escalation owed but deferred by the per-pass cap.
    pub escalation_deferred: bool,
    /// The steward handles the lead page for this feed row.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub page_lead: bool,
    /// A session is registered for it, but no relay runs here to tell it.
    #[serde(skip)]
    pub relay_stopped: bool,
    /// The relay transport that accepted the page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_delivered: Option<String>,
    /// Why the page did not reach its target this pass.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_undelivered: Option<String>,
    /// Lead-page outcome for this pass.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_state: Option<&'static str>,
    /// When this record was written.
    pub at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_job: Option<String>,
}

/// Who an overdue record addresses.
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct OwnerRef {
    /// `relay` when an owner record names a session and a relay runs on this
    /// host to tell it, else `feed`.
    pub route: &'static str,
    /// The role that acts when no session is named (`author`, `reviewer`,
    /// `operator`, `steward`).
    pub role: &'static str,
    /// Owning session's host, from the owner registry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Its cmux surface.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    /// Its session id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// GitHub author of the pull request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

/// What an act did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ActOutcome {
    /// The side effect happened.
    Done(String),
    /// A live revalidation refused it; nothing was written.
    Refused(String),
    /// It was attempted and GitHub refused it.
    Failed(String),
    /// A precondition could not be read; nothing was attempted.
    Deferred(String),
    /// A guard refused the write, or the command it needs is not in this
    /// build; nothing changed. Retried only after a day.
    Blocked(String),
}

impl ActOutcome {
    fn status(&self) -> &'static str {
        match self {
            Self::Done(_) => "done",
            Self::Refused(_) => "refused",
            Self::Failed(_) => "failed",
            Self::Deferred(_) => "deferred",
            Self::Blocked(_) => "blocked",
        }
    }

    fn detail(&self) -> &str {
        match self {
            Self::Done(detail)
            | Self::Refused(detail)
            | Self::Failed(detail)
            | Self::Deferred(detail)
            | Self::Blocked(detail) => detail,
        }
    }
}

/// The GitHub side effects dwell acts may take. Deliberately has no arm,
/// enqueue, merge or branch-update method.
pub(super) trait DwellActs {
    /// Re-run the newest red approval-context run, after the approval gate,
    /// read live, admits the exact head.
    fn rerun_verdict(&self, pr: &ObservedPr, ledger: &StewardLedger) -> ActOutcome;
    /// Dispatch `workflows` on the pull request's head branch.
    fn dispatch(&self, pr: &ObservedPr, workflows: &[String]) -> ActOutcome;
    /// Retarget stacked `pr` to the steward's base once its parent merged.
    fn retarget(&self, pr: &OpenPr) -> ActOutcome;
    /// Close and reopen `pr` to rebuild its stale merge ref, through
    /// `shipyard advance --retrigger`, after the approval gate, read live,
    /// approves the exact head.
    fn retrigger(&self, pr: &ObservedPr, ledger: &StewardLedger) -> ActOutcome;
}

pub(super) type LeadPage<'a> =
    dyn Fn(&str, &str, &mut Routes, SendGuard<'_>) -> Result<String, String> + 'a;

/// Deliver through the same configured target and cmux transport as the relay.
pub(super) fn page_lead(
    config: &RelayConfig,
    runner: &dyn CmuxRunner,
    repo: &str,
    message: &str,
    routes: &mut Routes,
    guard: SendGuard<'_>,
) -> Result<String, String> {
    if !config.enabled {
        return Err("relay disabled".to_owned());
    }
    if config.mode == Mode::Shadow {
        return Err("relay mode is shadow".to_owned());
    }
    let lead = config
        .fallbacks(repo)
        .lead
        .ok_or_else(|| "no relay lead target configured".to_owned())?;
    crate::relay::transport::send_before(
        runner,
        config,
        &crate::app::owner_cmd::local_host(config),
        &lead,
        message,
        routes,
        guard,
    )
}

pub(super) type MarkerRouteActive<'a> =
    dyn Fn(&owner_registry::OwnerRecord, &mut Routes) -> Result<bool, String> + 'a;

pub(super) type MarkerSocketAllowed<'a> = dyn Fn(&str) -> Result<bool, String> + 'a;

/// Everything one repository's dwell step reads.
pub(super) struct DwellInput<'a> {
    pub observation: &'a RepoObservation,
    pub policy: &'a StewardPolicy,
    pub dwell_policy: &'a DwellPolicy,
    /// The pass's open-pull-request listing, when the carried-commit check
    /// read one.
    pub listing: Option<&'a [OpenPr]>,
    /// Steward `--apply`: persist and act.
    pub apply: bool,
    pub ledger_path: &'a Path,
    /// Where owner records and the feed live (`None` in a dry run without a
    /// state directory).
    pub state_dir: Option<&'a Path>,
    /// Whether a relay on this host delivers the rows routed to it. When none
    /// does, an owned row pages the lead like an unowned one.
    pub relay_running: bool,
    pub page_lead: &'a LeadPage<'a>,
    /// Live PR read for a capped direct page candidate, after native arming.
    pub read_page_pr: &'a dyn Fn(u64) -> Result<Value, String>,
    /// Apply the relay's configured socket allowlist to body markers.
    pub marker_socket_allowed: &'a MarkerSocketAllowed<'a>,
    pub marker_route_active: &'a MarkerRouteActive<'a>,
    pub now: DateTime<Utc>,
    /// Shared deadline for GitHub-writing acts and relay operations.
    pub deadline: Option<Instant>,
    /// Reads completed merge-group runs for the queue heads. Called only on
    /// the tick a base-stalled alarm first escalates with no failing job
    /// visible in the active runs.
    pub completed_merge_group_runs: Option<&'a dyn Fn(DateTime<Utc>) -> Vec<StewardRun>>,
    /// The host autonomy clamp, re-read before each act.
    pub autonomy: &'a super::autonomy_pass::Control,
}

/// Read `[auto_merge.dwell]` from the base's `.shipyard/config.toml`, through
/// the same argv every base-config read uses, so the pass cache answers it,
/// after the base's `[autonomy]` mode expands into its presets.
pub(super) fn read_policy(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
    merge_queue: bool,
    clamped: bool,
) -> DwellPolicy {
    let argv = [
        "api".to_owned(),
        "-H".to_owned(),
        "Accept: application/vnd.github.raw+json".to_owned(),
        format!("repos/{repo}/contents/.shipyard/config.toml?ref={base}"),
    ];
    match actions.run_gh(&argv) {
        Ok(raw) => match raw.parse::<toml::Table>() {
            Ok(table) => {
                let mut policy = DwellPolicy::from_table(&crate::autonomy::expand_capped(
                    &table,
                    merge_queue,
                    clamped,
                ));
                if clamped {
                    crate::autonomy::clamp_dwell(&mut policy);
                }
                policy
            }
            Err(error) => DwellPolicy {
                read_error: Some(format!(
                    ".shipyard/config.toml on {base} does not parse: {error}"
                )),
                ..DwellPolicy::default()
            },
        },
        Err(error) => {
            let detail = error.to_string();
            if detail.contains("404") || detail.contains("Not Found") {
                DwellPolicy::default()
            } else {
                DwellPolicy {
                    read_error: Some(format!(".shipyard/config.toml on {base}: {detail}")),
                    ..DwellPolicy::default()
                }
            }
        }
    }
}

/// Run the dwell step for one repository: track, rank, act, escalate.
#[allow(clippy::too_many_lines)] // One pass, in order; each step is a call.
pub(super) fn run(
    input: &DwellInput<'_>,
    reports: &[PrReport],
    ledger: &mut StewardLedger,
    acts: &dyn DwellActs,
) -> DwellRepoReport {
    let observation = input.observation;
    let repo_key = dwell_key(&observation.repo, &observation.base);
    let mut report = DwellRepoReport {
        act_mode: input.dwell_policy.act,
        stack_listing: if input.listing.is_some() {
            "reused"
        } else {
            "not_read_this_pass"
        },
        policy_read_error: input.dwell_policy.read_error.clone(),
        ..DwellRepoReport::default()
    };
    report.base_stalled_enabled = Some(input.dwell_policy.limit(DwellState::BaseStalled).is_some());
    let stacked = input
        .listing
        .map(|listing| stacked_on_merged_base(listing, observation))
        .unwrap_or_default();
    let (mut sightings, skipped) = sightings(reports, &stacked);
    let managed: BTreeSet<_> = observation
        .prs
        .iter()
        .filter(|pr| {
            pr.fact
                .labels
                .iter()
                .any(|label| label.eq_ignore_ascii_case(super::MANAGED_LABEL))
        })
        .map(|pr| pr.fact.number)
        .collect();
    sightings.retain(|row| row.token != "handoff_missing" || managed.contains(&row.number));
    let mut observed: BTreeSet<u64> = observation.prs.iter().map(|pr| pr.fact.number).collect();
    if let Some(listing) = input.listing {
        observed.extend(listing.iter().map(|pr| pr.number));
    }
    let mut state = ledger.dwell.remove(&repo_key).unwrap_or_default();
    dwell::track(
        &mut state,
        &sightings,
        &observed,
        &skipped,
        input.listing.is_some(),
        input.dwell_policy,
        &input.policy.approval_context,
        input.now,
    );
    report.tracked = state.entries.len();

    let rank_inputs = rank_inputs(input, reports, &state);
    let ranked = next_admit::rank(&rank_inputs);
    report.ranking = ranked.iter().map(|row| row.number).collect();
    report.next_to_admit = ranked
        .iter()
        .take(next_admit::NEXT_LISTED)
        .cloned()
        .collect();
    let ranked_by_number: BTreeMap<u64, &Ranked> =
        ranked.iter().map(|row| (row.number, row)).collect();
    let inputs_by_number: BTreeMap<u64, &RankInput> =
        rank_inputs.iter().map(|row| (row.number, row)).collect();
    let reports_by_number: BTreeMap<u64, &PrReport> =
        reports.iter().map(|row| (row.number, row)).collect();
    let mut hold_age_max: Option<(u64, i64)> = None;
    let mut holds_over_60_no_push = 0usize;
    let mut hold_routes = BTreeMap::new();
    report.fleet_rows = observation
        .prs
        .iter()
        .map(|pr| {
            let number = pr.fact.number;
            let report_row = reports_by_number.get(&number);
            let ranked_row = ranked_by_number.get(&number);
            let rank_input = inputs_by_number.get(&number);
            let blocked_on = report_row.map_or("unknown", |row| row.blocked.blocked_on.as_str());
            let next = report_row.and_then(|row| row.blocked.next_action.as_ref());
            let hold_age = report_row.and_then(|row| hold_age_minutes(&row.blocked, input.now));
            let push_since = hold_age
                .and(report_row)
                .and_then(|row| hold_push_since(&row.blocked));
            let stale_hold = hold_age.is_some_and(|minutes| minutes > 120);
            if let Some(minutes) = hold_age {
                if hold_age_max.is_none_or(|(_, oldest)| minutes > oldest) {
                    hold_age_max = Some((number, minutes));
                }
                if minutes > 60 && push_since == Some(false) {
                    holds_over_60_no_push += 1;
                }
            }
            let routed_next = report_row.and_then(|row| {
                hold_age.filter(|age| *age > 60).map(|_| {
                    hold_next_action(
                        observation.repo.as_str(),
                        number,
                        pr,
                        &row.blocked,
                    )
                })
            });
            if let Some(action) = &routed_next {
                hold_routes.insert(number, (stale_hold, action.clone()));
            }
            let next = routed_next.as_ref().or(next);
            let age_minutes = state
                .entries
                .get(&number)
                .map(|entry| entry.entered_at)
                .or_else(|| report_row.and_then(|row| row.blocked.since.as_deref())
                    .and_then(|since| DateTime::parse_from_rfc3339(since).ok())
                    .map(|since| since.with_timezone(&Utc)))
                .map(|since| (input.now - since).num_minutes().max(0));
            serde_json::json!({
                "number": number,
                "blocked_on": blocked_on,
                "owner": pr.owner.as_deref().or(pr.fact.author.as_deref()),
                "age_minutes": age_minutes,
                "hold_age_minutes": hold_age,
                "hold_push_since": push_since,
                "stale_hold": stale_hold,
                "state": state.entries.get(&number).map(|entry| entry.state),
                "next_action": next,
                "tier": ranked_row.map(|row| row.tier),
                "approved_green": rank_input.is_some_and(|row| row.approved && row.others == OthersState::Green && !row.blocked_hard),
                "red": rank_input.is_some_and(|row| row.others == OthersState::Red),
                "actor": next.map(|action| action.actor.as_str())
                    .or_else(|| ranked_row.map(|row| row.actor.as_str())),
            })
        })
        .collect();
    report.hold_age_max = hold_age_max.map(|(number, minutes)| format!("#{number}:{minutes}"));
    report.holds_over_60_no_push = holds_over_60_no_push;
    report.stale_holds = hold_routes
        .iter()
        .filter_map(|(&number, (stale, _))| stale.then_some(number))
        .collect();
    state.admission_rank.clone_from(&report.ranking);

    let rows = dwell::overdue(&state, input.dwell_policy, input.now);
    let stacked_now: BTreeSet<u64> = stacked.iter().map(|pr| pr.number).collect();
    let actable = |row: &dwell::Overdue, kind: ActKind| {
        if skipped.contains(&row.number) {
            return Actable::NotNow(
                "deferred by the pass budget; not classified this pass".to_owned(),
            );
        }
        if kind.writes_github() && super::pass_budget::deadline_passed(input.deadline) {
            return Actable::NotNow("the pass time budget is spent".to_owned());
        }
        match kind {
            ActKind::DispatchNeverRan
                if workflows_for(&row.token, &input.dwell_policy.dispatch).is_empty() =>
            {
                Actable::Never
            }
            ActKind::RetargetStacked if !stacked_now.contains(&row.number) => {
                Actable::NotNow("stacked pull requests were not listed this pass".to_owned())
            }
            // At most one retrigger succeeds per head, ever: the marks
            // outlive the act-record TTL, and a reopen keeps the head.
            ActKind::RetriggerStaleRef
                if state.retrigger_spent(row.number, &row.head).is_some() =>
            {
                Actable::Never
            }
            _ => Actable::Yes,
        }
    };
    let mut planned = dwell::plan(&state, rows, input.dwell_policy, input.now, &actable);
    let mut escalations_left = input
        .dwell_policy
        .max_escalations_per_pass
        .saturating_sub(planned.iter().filter(|row| row.escalate).count());
    state.readmit_first.clear();
    let mut outcomes: BTreeMap<u64, String> = BTreeMap::new();
    for row in &mut planned {
        let Disposition::Act { kind } = row.act else {
            continue;
        };
        match take_act(
            input, row, kind, &stacked, &mut state, ledger, acts, &repo_key,
        ) {
            Ok((text, done)) => {
                outcomes.insert(row.overdue.number, text);
                // An act that did not happen is escalated now, not a level
                // later.
                if !done && !row.escalate {
                    let already = state
                        .entries
                        .get(&row.overdue.number)
                        .map_or(0, |entry| entry.escalated_level);
                    let owed = row.overdue.level > already;
                    // Within the same per-pass cap as every other escalation.
                    if owed && escalations_left > 0 {
                        escalations_left -= 1;
                        row.escalate = true;
                    } else if owed {
                        row.escalation_deferred = true;
                    }
                }
            }
            Err(error) => report.errors.push(error),
        }
    }
    // A stacked page needs the base it was queued against. A tick with no
    // open-PR listing and no recorded base (an entry from an older ledger)
    // cannot name it, so the level stays unemitted until a tick can.
    let base_less = |row: &Planned| {
        row.overdue.state == DwellState::StackedBaseMerged
            && !stacked_base_known(input, &state, row)
    };
    for row in &mut planned {
        if row.escalate && base_less(row) {
            row.escalate = false;
            row.escalation_deferred = true;
            // The slot goes back to the next overdue row, not to the outage.
            escalations_left += 1;
        }
    }
    for row in &mut planned {
        if escalations_left == 0 {
            break;
        }
        if row.escalation_deferred && !row.escalate && !base_less(row) {
            row.escalate = true;
            row.escalation_deferred = false;
            escalations_left -= 1;
        }
    }
    if input.apply {
        dwell::mark_escalated(&mut state, &planned);
    }
    report.escalations_new = planned.iter().filter(|row| row.escalate).count();
    report.escalations_deferred = planned.iter().filter(|row| row.escalation_deferred).count();
    let by_number: BTreeMap<u64, &PrReport> = reports
        .iter()
        .map(|report| (report.number, report))
        .collect();
    report.overdue = planned
        .iter()
        .map(|row| {
            // A seeded level was never emitted, so the relay must not see it.
            let escalated_level = state.entries.get(&row.overdue.number).map_or(0, |entry| {
                if entry.escalated_level > entry.seeded_level {
                    entry.escalated_level
                } else {
                    0
                }
            });
            let mut record = overdue_record(
                input,
                by_number.get(&row.overdue.number).copied(),
                row,
                escalated_level,
                outcomes.get(&row.overdue.number).cloned(),
                state
                    .entries
                    .get(&row.overdue.number)
                    .filter(|entry| entry.head.eq_ignore_ascii_case(&row.overdue.head))
                    .and_then(|entry| entry.base_ref.as_deref()),
            );
            if record.state == DwellState::Held
                && let Some((stale, action)) = hold_routes.get(&record.pr)
            {
                record.stale_hold = *stale;
                record.next_action = Some(action.clone());
            }
            record
        })
        .collect();
    // Approved, required-green, still unmerged: alerted once per head past
    // its limit, whatever holds it.
    let open: BTreeMap<u64, String> = reports
        .iter()
        .map(|report| (report.number, report.head_sha.clone()))
        .collect();
    let mut stuck = dwell::track_stuck(
        &mut state,
        &stuck_candidates(input, reports),
        &open,
        input.dwell_policy,
        input.now,
    );
    // Within the same per-pass escalation cap as every other row.
    let queued: BTreeSet<u64> = input
        .observation
        .prs
        .iter()
        .filter(|pr| pr.fact.queue_position.is_some())
        .map(|pr| pr.fact.number)
        .collect();
    for row in stuck.iter_mut().filter(|row| row.escalate) {
        if waits_for_queued(&row.overdue.token, &queued) {
            // Not marked, so it still alerts once if that one leaves.
            row.escalate = false;
        } else if escalations_left > 0 {
            escalations_left -= 1;
        } else {
            row.escalate = false;
            row.escalation_deferred = true;
        }
    }
    if input.apply {
        dwell::mark_stuck_alerted(&mut state, &stuck);
    }
    report.escalations_new += stuck.iter().filter(|row| row.escalate).count();
    report.escalations_deferred += stuck.iter().filter(|row| row.escalation_deferred).count();
    report.overdue.extend(stuck.iter().map(|row| {
        // The relay delivers only an emitted level: one this pass escalated
        // or an earlier pass marked, never one the cap deferred.
        let emitted = (row.escalate && input.apply)
            || state
                .stuck_approved
                .get(&row.overdue.number)
                .is_some_and(|entry| entry.alerted);
        overdue_record(
            input,
            by_number.get(&row.overdue.number).copied(),
            row,
            u32::from(emitted) * row.overdue.level,
            None,
            None,
        )
    }));
    report.base_observed.clone_from(&input.observation.base_sha);
    let eligible = eligible_candidates(input, reports, true);
    let eligible: Vec<dwell::BaseStalledCandidate> = eligible
        .iter()
        .map(|candidate| dwell::BaseStalledCandidate {
            number: candidate.number,
            head: candidate.head.clone(),
        })
        .collect();
    report.base_eligible = Some(eligible.len());
    let failed_job = failed_merge_group_job(input.observation.runs.iter());
    let mut base_rows = dwell::track_base_stalled(
        &mut state,
        input.observation.base_sha.as_deref(),
        &eligible,
        failed_job.clone(),
        input.dwell_policy,
        input.now,
    );
    let census_since = base_rows
        .iter()
        .find(|row| row.overdue.state == DwellState::BaseStalled && row.escalate)
        .map(|row| row.overdue.entered_at - chrono::Duration::minutes(15));
    if let (Some(census), Some(since)) = (input.completed_merge_group_runs, census_since) {
        // Only an applying pass records the alert, which is what keeps the read
        // to once per incident; a shadow pass would repeat it every tick.
        if input.apply && escalations_left > 0 && failed_job.is_none() {
            let census_job = failed_merge_group_job(census(since).iter());
            if census_job.is_some() {
                base_rows = dwell::track_base_stalled(
                    &mut state,
                    input.observation.base_sha.as_deref(),
                    &eligible,
                    census_job,
                    input.dwell_policy,
                    input.now,
                );
            }
        }
    }
    for row in &mut base_rows {
        if row.escalate {
            if escalations_left > 0 {
                escalations_left -= 1;
            } else {
                row.escalate = false;
                row.escalation_deferred = true;
            }
        }
    }
    if input.apply {
        dwell::mark_base_stalled_alerted(&mut state, &base_rows);
    }
    report.escalations_new += base_rows.iter().filter(|row| row.escalate).count();
    report.escalations_deferred += base_rows
        .iter()
        .filter(|row| row.escalation_deferred)
        .count();
    report.overdue.extend(base_rows.iter().map(|row| {
        let emitted = (row.escalate && input.apply)
            || state
                .base_stalled
                .get(&row.overdue.head)
                .is_some_and(|entry| entry.alerted);
        overdue_record(
            input,
            by_number.get(&row.overdue.number).copied(),
            row,
            u32::from(emitted) * row.overdue.level,
            None,
            None,
        )
    }));
    if input.apply {
        let mut pending = std::mem::take(&mut state.pending_lead_pages);
        let attempted = std::mem::take(&mut state.attempted_lead_pages);
        state.attempted_lead_pages = attempted
            .into_iter()
            .filter(|page| {
                page.is_tracked(&state)
                    || by_number
                        .get(&page.number)
                        .is_some_and(|report| report.head_sha.eq_ignore_ascii_case(&page.head))
            })
            .collect();
        // An old ledger attempt is ambiguous. Keep its fence until a durable
        // receipt proves the send never launched. Reopening it here could
        // duplicate a page that reached the lead before the crash.
        if !state.attempted_lead_pages.is_empty()
            && let Some(dir) = input.state_dir
            && let Err(error) = DwellDelivery::lock(dir, &observation.repo)
        {
            report
                .errors
                .push(format!("dwell delivery receipt: {error}"));
        }
        pending
            .retain(|page| page.is_tracked(&state) && !state.attempted_lead_pages.contains(page));
        let mut owner_pages = std::mem::take(&mut state.owner_relay_pages);
        owner_pages.retain(|page| page.is_tracked(&state));
        let mut owner_notices = Vec::new();
        for row in &report.overdue {
            let key = page_key(row);
            if row.page_lead {
                // An alert already emitted to a session, and never sent, is
                // still owed to someone once the relay stops.
                let orphaned = row.relay_stopped && row.escalated_level >= row.level;
                if (row.escalated || orphaned)
                    && !state.attempted_lead_pages.contains(&key)
                    && !owner_pages.contains(&key)
                {
                    pending.insert(key);
                }
                continue;
            }
            if row.owner.role != "author" || matches!(row.act, Disposition::Act { .. }) {
                continue;
            }
            if row.owner.route != "relay" {
                if row.escalated_level >= row.level {
                    pending.remove(&key);
                }
                continue;
            }
            let emitted = row.escalated_level.min(row.level);
            if emitted == 0 {
                continue;
            }
            let range = page_levels(&key, emitted);
            let transferred: Vec<_> = pending.range(range.clone()).cloned().collect();
            for page in transferred {
                pending.remove(&page);
                owner_pages.insert(page);
            }
            // Keep reporting transferred notices if the relay misses a tick.
            for page in owner_pages
                .range(range)
                .take_while(|page| page.level < row.level)
            {
                owner_notices.push(retry_row(row, page.level));
            }
        }
        report.overdue.extend(owner_notices);
        state
            .probed_lead_pages
            .retain(|page| pending.contains(page) || owner_pages.contains(page));
        state.owner_relay_pages = owner_pages;
        state.pending_lead_pages = pending;
    }
    ledger.dwell.insert(repo_key.clone(), state);
    report
}

fn page_key(row: &OverdueRecord) -> PendingLeadPage {
    PendingLeadPage {
        // The oldest waiting PR can change during a base-stalled incident.
        number: if row.state == DwellState::BaseStalled {
            0
        } else {
            row.pr
        },
        state: row.state,
        head: row.head.clone(),
        base_ref: row.base_ref.clone(),
        entered_at: row.entered_at,
        level: row.level,
    }
}

fn page_levels(key: &PendingLeadPage, max: u32) -> std::ops::RangeInclusive<PendingLeadPage> {
    PendingLeadPage {
        level: 1,
        ..key.clone()
    }..=PendingLeadPage {
        level: max,
        ..key.clone()
    }
}

fn retry_row(row: &OverdueRecord, level: u32) -> OverdueRecord {
    let mut retry = row.clone();
    retry.level = level;
    retry.escalated = false;
    retry.escalation_deferred = false;
    retry
}

pub(super) fn deliver_pages(
    input: &DwellInput<'_>,
    ledger: &mut StewardLedger,
    report: &mut DwellRepoReport,
) {
    let repo_key = dwell_key(&input.observation.repo, &input.observation.base);
    if input.apply {
        if let Some(state_dir) = input.state_dir
            && let Err(error) =
                append_feed(state_dir, report.overdue.iter().filter(|row| row.escalated))
        {
            report.errors.push(error);
        }
        page_escalations(input, ledger, &repo_key, &mut report.overdue);
        if let Some(state_dir) = input.state_dir
            && let Err(error) = refresh_owner_feed(
                state_dir,
                &report.overdue,
                &ledger.dwell[&repo_key].owner_relay_pages,
            )
        {
            report.errors.push(error);
        }
    }
    let state = &ledger.dwell[&repo_key];
    if input.apply {
        report.pending_lead_pages = report
            .overdue
            .iter()
            .filter(|row| row.page_lead)
            .map(page_key)
            .filter(|page| state.pending_lead_pages.contains(page))
            .collect();
    }
    report
        .attempted_lead_pages
        .clone_from(&state.attempted_lead_pages);
}

fn page_candidates(
    state: &DwellRepoState,
    rows: &mut Vec<OverdueRecord>,
) -> Vec<(usize, PendingLeadPage, bool)> {
    let pending = &state.pending_lead_pages;
    let mut retries = Vec::new();
    let mut pages = Vec::new();
    let mut replays = Vec::new();
    for (index, row) in rows.iter().enumerate().filter(|(_, row)| row.page_lead) {
        let key = page_key(row);
        let range = page_levels(&key, u32::MAX);
        for page in state.owner_relay_pages.range(range.clone()) {
            let row_index = if page.level == row.level {
                index
            } else {
                let row_index = rows.len() + retries.len();
                retries.push(retry_row(row, page.level));
                row_index
            };
            replays.push((row_index, page.clone()));
        }
        for page in pending.range(range) {
            if page.level == row.level {
                pages.push((index, page.clone()));
            } else {
                pages.push((rows.len() + retries.len(), page.clone()));
                retries.push(retry_row(row, page.level));
            }
        }
    }
    rows.extend(retries);
    pages
        .into_iter()
        .map(|(row, page)| (row, page, false))
        .chain(replays.into_iter().map(|(row, page)| (row, page, true)))
        .collect()
}

fn page_escalations(
    input: &DwellInput<'_>,
    ledger: &mut StewardLedger,
    repo_key: &str,
    rows: &mut Vec<OverdueRecord>,
) {
    let mut candidates = page_candidates(&ledger.dwell[repo_key], rows);

    let probed = &mut ledger
        .dwell
        .get_mut(repo_key)
        .expect("dwell state inserted")
        .probed_lead_pages;
    // Keep the normal ranking within each group, but let every pending page
    // get a probe before another sweep starts.
    if candidates.iter().all(|(_, page, _)| probed.contains(page)) {
        probed.clear();
    }
    candidates.sort_by_key(|(_, page, replay)| (probed.contains(page), *replay));
    let mut routes = Routes::new();
    let mut owner_reads = BTreeMap::new();
    for (index, (row_index, page, replay)) in candidates.into_iter().enumerate() {
        if !rows[row_index].page_lead {
            continue;
        }
        if index >= MAX_PAGES_PER_PASS {
            rows[row_index].page_undelivered = Some("page_deferred".to_owned());
            rows[row_index].page_state = Some("deferred");
            continue;
        }
        if !replay && !ledger.dwell[repo_key].pending_lead_pages.contains(&page) {
            continue;
        }
        let can_probe = !super::pass_budget::deadline_passed(input.deadline);
        let number = rows[row_index].pr;
        let live = owner_reads.entry(number).or_insert_with(|| {
            if !can_probe {
                return Err(DEADLINE_SPENT.to_owned());
            }
            (input.read_page_pr)(number).map_err(|error| format!("page owner unreadable: {error}"))
        });
        let owner = match live {
            Ok(live) => read_page_owner(input, live, &rows[row_index], &mut routes),
            Err(reason) => Err(reason.clone()),
        };
        if can_probe {
            ledger
                .dwell
                .get_mut(repo_key)
                .expect("dwell state inserted")
                .probed_lead_pages
                .insert(page.clone());
        }
        match owner {
            Ok(Some(owner)) => {
                transfer_page_to_owner(ledger, repo_key, rows, row_index, &page, &owner);
                continue;
            }
            Err(reason) => {
                rows[row_index].page_state = Some("deferred");
                rows[row_index].page_undelivered = Some(reason.clone());
                continue;
            }
            Ok(None) => {}
        }
        let row = &mut rows[row_index];
        let result = page_escalation(input, ledger, repo_key, row, &page, &mut routes);
        match result {
            Ok(Some(transport)) => {
                row.page_delivered = Some(transport);
                row.page_state = Some("delivered");
            }
            Ok(None) => row.page_state = Some("already_attempted"),
            Err((state, reason)) => {
                row.page_state = Some(state);
                row.page_undelivered = Some(reason);
            }
        }
    }
}

fn read_page_owner(
    input: &DwellInput<'_>,
    live: &Value,
    row: &OverdueRecord,
    routes: &mut Routes,
) -> Result<Option<owner_registry::OwnerRecord>, String> {
    if super::pass_budget::deadline_passed(input.deadline) {
        return Err(DEADLINE_SPENT.to_owned());
    }
    let head = row.observed_pr_head.as_deref().unwrap_or(&row.head);
    live_pr_open_at_head(live, head).map_err(|error| format!("page no longer current: {error}"))?;
    if row.base_ref.is_none()
        || live.pointer("/base/ref").and_then(Value::as_str) != row.base_ref.as_deref()
    {
        return Err("page no longer current: base changed or unreadable".to_owned());
    }
    if row
        .base_head
        .as_deref()
        .is_some_and(|sha| live.pointer("/base/sha").and_then(Value::as_str) != Some(sha))
    {
        return Err("page no longer current: base head changed or unreadable".to_owned());
    }
    let body = match live.get("body") {
        Some(Value::String(body)) => body.as_str(),
        Some(Value::Null) => "",
        _ => return Err("page owner body unreadable".to_owned()),
    };
    if row.owner.role != "author" || !input.relay_running {
        return Ok(None);
    }
    let number = row.pr;
    let local = input
        .state_dir
        .and_then(|dir| owner_registry::load(dir, &input.observation.repo, number))
        .filter(|record| record.source != Source::BodyMarker);
    let marker = owner_registry::parse_marker(&input.observation.repo, number, body);
    let owner = marker
        .map(|marker| owner_registry::reconcile_marker(local.clone(), marker, input.now))
        .or(local)
        .filter(|record| !record.released);
    let Some(mut owner) = owner else {
        return Ok(None);
    };
    if owner.source == Source::BodyMarker {
        if !live
            .pointer("/head/repo/full_name")
            .and_then(Value::as_str)
            .is_some_and(|repo| repo.eq_ignore_ascii_case(&input.observation.repo))
        {
            return Ok(None);
        }
        if let Some(socket) = &owner.cmux_socket
            && !(input.marker_socket_allowed)(socket)?
        {
            owner.cmux_socket = None;
        }
        if !(input.marker_route_active)(&owner, routes)? {
            return Ok(None);
        }
    }
    Ok(owner.surface.is_some().then_some(owner))
}

fn transfer_page_to_owner(
    ledger: &mut StewardLedger,
    repo_key: &str,
    rows: &mut Vec<OverdueRecord>,
    row_index: usize,
    page: &PendingLeadPage,
    owner: &owner_registry::OwnerRecord,
) {
    let state = ledger
        .dwell
        .get_mut(repo_key)
        .expect("dwell state inserted");
    let transferred: Vec<_> = state
        .pending_lead_pages
        .range(page_levels(page, u32::MAX))
        .cloned()
        .collect();
    for pending in &transferred {
        state.pending_lead_pages.remove(pending);
        state.probed_lead_pages.remove(pending);
        state.owner_relay_pages.insert(pending.clone());
    }
    let number = rows[row_index].pr;
    let head = rows[row_index].head.clone();
    for row in rows
        .iter_mut()
        .filter(|row| row.pr == number && page_levels(&page_key(row), u32::MAX).contains(page))
    {
        row.owner.route = "relay";
        row.owner.host = Some(owner.host.clone());
        row.owner.surface.clone_from(&owner.surface);
        row.owner.session.clone_from(&owner.session);
        row.page_lead = false;
        row.page_state = None;
        row.page_undelivered = None;
    }
    let source = rows[row_index].clone();
    for notice in state
        .owner_relay_pages
        .range(page_levels(page, u32::MAX))
        .take_while(|notice| notice.level <= source.escalated_level)
    {
        if !rows.iter().any(|row| {
            row.pr == number
                && row.state == source.state
                && row.head == head
                && row.level == notice.level
        }) {
            rows.push(retry_row(&source, notice.level));
        }
    }
}

fn page_escalation(
    input: &DwellInput<'_>,
    ledger: &mut StewardLedger,
    repo_key: &str,
    row: &OverdueRecord,
    page: &PendingLeadPage,
    routes: &mut Routes,
) -> Result<Option<String>, (&'static str, String)> {
    if super::pass_budget::deadline_passed(input.deadline) {
        return Err(("deferred", DEADLINE_SPENT.to_owned()));
    }
    let set_pending = |ledger: &mut StewardLedger, pending| {
        let state = ledger
            .dwell
            .get_mut(repo_key)
            .expect("dwell state inserted");
        state.owner_relay_pages.remove(page);
        if pending {
            state.pending_lead_pages.insert(page.clone());
            state.attempted_lead_pages.remove(page);
        } else {
            state.pending_lead_pages.remove(page);
            state.attempted_lead_pages.insert(page.clone());
        }
    };
    let receipt_error = |error| ("deferred", format!("dwell delivery receipt: {error}"));
    let mut delivery = input
        .state_dir
        .map(|dir| DwellDelivery::lock(dir, &row.repo))
        .transpose()
        .map_err(receipt_error)?;
    let key = page.delivery_key(&row.repo);
    if delivery
        .as_ref()
        .is_some_and(|delivery| delivery.has_attempt(&key))
    {
        set_pending(ledger, false);
        return Ok(None);
    }
    let keys = std::slice::from_ref(&key);
    let persist = |ledger: &StewardLedger| {
        super::ledger::try_save_ledger(input.ledger_path, ledger)
            .map_err(|error| format!("could not persist dwell page: {}", error.message))
    };
    set_pending(ledger, true);
    let mut reserved = false;
    let mut guard_failed = false;
    let result = (input.page_lead)(
        &row.repo,
        &page_message(row, page.level),
        routes,
        SendGuard {
            deadline: input.deadline,
            before_send: &mut || {
                let reserve = (|| {
                    // Keep the intent replayable until a shared receipt fences the send.
                    if delivery.is_none() {
                        set_pending(ledger, false);
                    }
                    persist(ledger)?;
                    if let Some(delivery) = &mut delivery {
                        delivery
                            .update(keys, Some(DeliveryDisposition::Attempted))
                            .map_err(|error| error.to_string())?;
                    }
                    Ok(())
                })();
                guard_failed = reserve.is_err();
                reserved = reserve.is_ok();
                if guard_failed {
                    set_pending(ledger, true);
                }
                reserve
            },
        },
    );
    match result {
        Ok(transport) => {
            if let Some(delivery) = &mut delivery {
                delivery
                    .update(keys, Some(DeliveryDisposition::Delivered))
                    .map_err(receipt_error)?;
            }
            set_pending(ledger, false);
            persist(ledger).map_err(|error| ("deferred", error))?;
            Ok(Some(transport))
        }
        Err(reason) => {
            let no_launch = matches!(reason.as_str(), DEADLINE_SPENT | SEND_NOT_LAUNCHED);
            if reserved {
                if no_launch && let Some(delivery) = &mut delivery {
                    delivery.update(keys, None).map_err(receipt_error)?;
                }
                set_pending(ledger, no_launch);
                persist(ledger).map_err(|error| ("deferred", error))?;
            }
            let state = if reason == DEADLINE_SPENT || guard_failed {
                "deferred"
            } else if row.owner.role == "author" && (!reserved || no_launch) {
                "fallback"
            } else {
                "undelivered"
            };
            Err((state, reason))
        }
    }
}

fn page_message(row: &OverdueRecord, level: u32) -> String {
    let carried = carried_commit_move(&row.blocked_on, row.pr);
    let next = carried.as_deref().unwrap_or_else(|| {
        row.next_action
            .as_ref()
            .map_or("inspect the PR", |next| &next.action)
    });
    sanitize_page_message(&format!(
        "{}#{} state={} over_minutes={} level={} next_action={}",
        row.repo,
        row.pr,
        row.state.key(),
        row.over_minutes,
        level,
        next.split_whitespace().collect::<Vec<_>>().join(" "),
    ))
}

/// The move for a carried-commit refusal, which no admission pass can clear:
/// the blocking pull request and both ways past it. The row's own next action
/// lists the shared commits first, so a page would be cut before the move.
fn carried_commit_move(token: &str, number: u64) -> Option<String> {
    let other: u64 = token
        .strip_prefix("carries_unapproved_commits:#")?
        .parse()
        .ok()?;
    Some(format!(
        "get #{other} approved at its head; or, if #{number} contains and replaces #{other}, \
         label #{other} `superseded`, comment `superseded by #{number}` on it, then \
         `ghapp pr close {other}`"
    ))
}

pub(super) fn sanitize_page_message(message: &str) -> String {
    let mut sanitized = String::from(crate::relay::MESSAGE_PREFIX);
    sanitized.push(' ');
    sanitized.extend(message.chars().filter(|ch| {
        let code = *ch as u32;
        !(code <= 0x1f
            || (0x80..=0x9f).contains(&code)
            || (0x202a..=0x202e).contains(&code)
            || (0x2066..=0x2069).contains(&code))
    }));
    sanitized.chars().take(300).collect()
}

/// Pull requests stacked on a base whose pull request is no longer open: an
/// open pull request on another branch, labelled `stacked:<n>`, whose parent
/// `#n` is not open and whose base branch no open pull request heads.
fn stacked_on_merged_base(listing: &[OpenPr], observation: &RepoObservation) -> Vec<OpenPr> {
    let base = observation.base.as_str();
    let census = observation.prs.iter().map(|pr| &pr.fact);
    let open: BTreeSet<u64> = listing
        .iter()
        .map(|pr| pr.number)
        .chain(census.clone().map(|pr| pr.number))
        .collect();
    let heads: BTreeSet<&str> = listing
        .iter()
        .map(|pr| pr.head_ref.as_str())
        .chain(census.map(|pr| pr.head_branch.as_str()))
        .collect();
    listing
        .iter()
        .filter(|pr| !pr.base_ref.eq_ignore_ascii_case(base) && !pr.cross_repository)
        .filter(|pr| pr.stacked_on.is_some_and(|parent| !open.contains(&parent)))
        .filter(|pr| !heads.contains(pr.base_ref.as_str()))
        .cloned()
        .collect()
}

/// The pass's sightings, and the rows it saw but did not classify (deferred
/// by the pass budget), whose entries hold.
fn sightings(reports: &[PrReport], stacked: &[OpenPr]) -> (Vec<Sighting>, BTreeSet<u64>) {
    let mut skipped = BTreeSet::new();
    let mut out = Vec::new();
    for report in reports {
        if super::pass_budget::is_deferred(report) || report.blocked.blocked_on.is_empty() {
            skipped.insert(report.number);
            continue;
        }
        let quarantine = report.blocked.blocked_on == DwellState::ReviewQuarantined.key();
        let state_time = !quarantine
            || matches!(
                report.blocked.since_source,
                Some("review_quarantine" | "quarantine_comment")
            );
        out.push(Sighting {
            number: report.number,
            head: report.head_sha.clone(),
            base_ref: None,
            token: report.blocked.blocked_on.clone(),
            since: report
                .blocked
                .since
                .as_deref()
                .filter(|_| state_time)
                .and_then(|since| DateTime::parse_from_rfc3339(since).ok())
                .map(|since| since.with_timezone(&Utc)),
        });
    }
    out.extend(stacked.iter().map(|pr| Sighting {
        number: pr.number,
        head: pr.head_sha.clone(),
        base_ref: Some(pr.base_ref.clone()),
        token: dwell::STACKED_BASE_MERGED.to_owned(),
        since: None,
    }));
    (out, skipped)
}

/// Age of a reviewer HOLD, using the authoritative HOLD timestamp already
/// attached by `blocked_on`. Other blocked states must not enter this clock.
pub(super) fn hold_age_minutes(
    blocked: &super::blocked_on::Stall,
    now: DateTime<Utc>,
) -> Option<i64> {
    if blocked.blocked_on != "held:review-verdict" || blocked.since_source != Some("hold_posted") {
        return None;
    }
    blocked
        .since
        .as_deref()
        .and_then(|since| DateTime::parse_from_rfc3339(since).ok())
        .map(|since| (now - since.with_timezone(&Utc)).num_minutes().max(0))
}

pub(super) fn hold_push_since(blocked: &super::blocked_on::Stall) -> Option<bool> {
    let activity = blocked.hold_activity.as_ref()?;
    let live = verified_hold_head(activity);
    if activity.repair_commented == Some(true)
        || live.is_some_and(|head| !head.eq_ignore_ascii_case(&activity.head))
    {
        Some(true)
    } else {
        live.and(activity.repair_commented)
    }
}

fn verified_hold_head(activity: &super::blocked_on::HoldActivity) -> Option<&str> {
    activity.live_head.as_deref().filter(|head| {
        crate::object_id::is_full_object_id(head)
            && crate::object_id::is_full_object_id(&activity.head)
    })
}

fn hold_next_action(
    repo: &str,
    number: u64,
    pr: &ObservedPr,
    blocked: &super::blocked_on::Stall,
) -> NextAction {
    let owner = pr.owner.as_deref().unwrap_or("the PR owner");
    if blocked.hold_activity.as_ref().is_some_and(|activity| {
        verified_hold_head(activity).is_some_and(|head| !head.eq_ignore_ascii_case(&activity.head))
    }) {
        return NextAction {
            actor: super::next_action::Actor::Repair,
            action: format!(
                "{owner}, the live head moved since the HOLD on https://github.com/{repo}/pull/{number}. Inspect the current head and its review status before deciding what to repair."
            ),
            stop: false,
        };
    }
    let verified = blocked.hold_activity.as_ref().is_some_and(|activity| {
        verified_hold_head(activity).is_some_and(|head| {
            head.eq_ignore_ascii_case(&activity.head)
                && head.eq_ignore_ascii_case(&pr.fact.head_sha)
        })
    });
    if !verified {
        return NextAction {
            actor: super::next_action::Actor::Repair,
            action: format!(
                "{owner}, verify the current head and HOLD on https://github.com/{repo}/pull/{number} before deciding what to repair."
            ),
            stop: false,
        };
    }
    let Some(id) = blocked
        .hold_activity
        .as_ref()
        .and_then(|activity| activity.repair_check_comment)
    else {
        return NextAction {
            actor: super::next_action::Actor::Repair,
            action: format!(
                "{owner}, verify the original HOLD and its findings on https://github.com/{repo}/pull/{number} before deciding what to repair."
            ),
            stop: false,
        };
    };
    let link = format!("https://github.com/{repo}/pull/{number}#issuecomment-{id}");
    NextAction {
        actor: super::next_action::Actor::Repair,
        action: format!(
            "{owner}, see the HOLD at {link}. Fix the findings, run the gates, and push once. \
             After the push, run `shipyard repair-check --repo {repo} --pr {number} --expect-hold-comment {id}` to check the cited issue comment against the diff. \
             Verify each fix independently and check the pushed head for newer HOLDs, including formal reviews, before commenting. \
             If each fix is validated and all findings are addressed or answered, comment `repaired: <what> at <sha>`. \
             To contest a finding, comment `dispute: <reason>`."
        ),
        stop: false,
    }
}

pub(super) fn is_failed_merge_group_job(job: &StewardJob) -> bool {
    job.conclusion.as_deref().is_some_and(|conclusion| {
        ["failure", "timed_out", "startup_failure", "action_required"]
            .iter()
            .any(|failed| conclusion.eq_ignore_ascii_case(failed))
    })
}

pub(super) fn failed_merge_group_job<'a>(
    runs: impl Iterator<Item = &'a StewardRun>,
) -> Option<String> {
    runs.filter(|run| {
        run.event.eq_ignore_ascii_case("merge_group")
            && run.status.eq_ignore_ascii_case("completed")
            && run.jobs.iter().any(is_failed_merge_group_job)
    })
    .max_by_key(|run| run.created_at.clone())
    .and_then(|run| {
        run.jobs
            .iter()
            .find(|job| is_failed_merge_group_job(job))
            .map(|job| job.name.clone())
    })
}

/// Whether the row waits, correctly, for a pull request that is in the queue.
fn waits_for_queued(token: &str, queued: &BTreeSet<u64>) -> bool {
    token
        .strip_prefix("deferred_queued_conflict:#")
        .and_then(|number| number.parse().ok())
        .is_some_and(|number| queued.contains(&number))
}

/// Whether a stuck row pages the lead itself. Its one alert is at level 1,
/// below the paging level, so it would otherwise reach only the feed. A token
/// with a dwell state of its own is paged by that state, and an ejection is
/// reported when it happens.
fn stuck_pages_lead(token: &str, approval_context: &str) -> bool {
    dwell::state_for_token(token, approval_context).is_none()
        && !token.starts_with("ejected_same_head")
}

/// Whether the row is one the lead is paged for when no session takes it.
fn page_eligible(input: &DwellInput<'_>, row: &Planned) -> bool {
    let threshold = input.dwell_policy.page_lead_from_level;
    row.overdue.state == DwellState::HandoffMissing
        || (threshold > 0
            && (row.overdue.level >= threshold
                || (row.overdue.state == DwellState::ApprovedStuck
                    && stuck_pages_lead(&row.overdue.token, &input.policy.approval_context))))
}

/// Pull requests this pass saw approved at their exact head with every
/// required check green, and that it neither merged nor queued.
///
/// Approved is [`approved_at_head`]. Only pull requests the steward manages
/// are candidates: an unmanaged one (no managed label, no handoff) is not the
/// steward's to merge. Nor are a draft, a queued pull request (the queue owns
/// it), one carrying a hold label the pipeline skips (`owner-decision`,
/// `superseded`, `PARKED/<platform>`: deliberately parked), or one this pass
/// merged or enqueued. A row the
/// pass budget deferred is judged like any other, from the census facts it
/// carries, so a degraded steward that defers it every pass cannot keep the
/// alarm silent; its `deferred_pass_budget` token is a placeholder, so the
/// alert keeps the last real reason.
fn stuck_candidates(input: &DwellInput<'_>, reports: &[PrReport]) -> Vec<dwell::StuckCandidate> {
    eligible_candidates(input, reports, false)
}

// Base stalls include queued PRs, even when their report has no blocker.
fn eligible_candidates(
    input: &DwellInput<'_>,
    reports: &[PrReport],
    include_queued: bool,
) -> Vec<dwell::StuckCandidate> {
    let policy = input.policy;
    reports
        .iter()
        .filter(|report| include_queued || !report.blocked.blocked_on.is_empty())
        // The steward merges only what it manages; an unmanaged pull request
        // is not one it left unmerged, and the census does not read its
        // checks.
        .filter(|report| {
            !matches!(
                report.decision,
                crate::merge_steward::StewardDecision::Unmanaged
                    | crate::merge_steward::StewardDecision::HandoffMissing
            )
        })
        .filter(|report| {
            !report.mutation.as_deref().is_some_and(|mutation| {
                mutation.split([',', ';']).any(|part| {
                    (!include_queued && part.starts_with("enqueued"))
                        || part.starts_with("merged_exact_head")
                })
            })
        })
        .filter_map(|report| {
            let pr = &input
                .observation
                .prs
                .iter()
                .find(|pr| pr.fact.number == report.number)?
                .fact;
            (approved_at_head(pr, policy)
                && !pr.draft
                && (include_queued || pr.queue_position.is_none())
                && crate::merge_steward::excluded_admission_label(&pr.labels).is_none()
                && pr.head_sha.eq_ignore_ascii_case(&report.head_sha)
                && crate::merge_steward::required_checks_all_succeeded(pr, policy))
            .then(|| dwell::StuckCandidate {
                number: report.number,
                head: report.head_sha.clone(),
                token: report.blocked.blocked_on.clone(),
                placeholder_token: super::pass_budget::is_deferred(report),
            })
        })
        .collect()
}

/// Whether the head is approved: the newest observation of the approval
/// context (`review-verdict`, check run or commit status) is `SUCCESS`
/// (`NEUTRAL` or `SKIPPED` is no verdict) and no
/// newer approval status refuses it. The canonical workflow turns it green
/// only for an exact-head APPROVE. Judged on the newest observation, so an
/// older green attempt never stands in for a newer red one, whether or not
/// the approval context is a required check.
pub(super) fn approved_at_head(pr: &StewardPullRequest, policy: &StewardPolicy) -> bool {
    let approval = policy.approval_context.trim();
    !approval.is_empty()
        && crate::merge_steward::approval_status_agrees(pr, policy)
        && pr
            .checks
            .iter()
            .filter(|check| check.name.eq_ignore_ascii_case(approval))
            .max_by(|left, right| crate::merge_steward::cmp_recency(left, right))
            .is_some_and(|newest| {
                newest.status.eq_ignore_ascii_case("COMPLETED")
                    && newest
                        .conclusion
                        .as_deref()
                        .is_some_and(|conclusion| conclusion.eq_ignore_ascii_case("SUCCESS"))
            })
}

/// Required contexts a `required_never_ran:<a,b>` token names that have a
/// mapped workflow, as their distinct workflow files.
fn workflows_for(token: &str, dispatch: &BTreeMap<String, String>) -> Vec<String> {
    let Some(contexts) = token.strip_prefix("required_never_ran:") else {
        return Vec::new();
    };
    let mut workflows: Vec<String> = contexts
        .split(',')
        .filter_map(|context| dispatch.get(context.trim()).cloned())
        .collect();
    workflows.sort();
    workflows.dedup();
    workflows
}

/// Take one planned act: record the intent durably, then the side effect,
/// then the outcome. Returns the outcome text and whether the act happened,
/// or an error that left nothing done.
#[allow(clippy::too_many_arguments)]
fn take_act(
    input: &DwellInput<'_>,
    row: &Planned,
    kind: ActKind,
    stacked: &[OpenPr],
    state: &mut DwellRepoState,
    ledger: &mut StewardLedger,
    acts: &dyn DwellActs,
    repo_key: &str,
) -> Result<(String, bool), String> {
    let number = row.overdue.number;
    let record = |status: &str, detail: Option<String>| ActRecord {
        kind,
        state: row.overdue.state,
        head: row.overdue.head.clone(),
        status: status.to_owned(),
        at: input.now,
        detail,
        attempts: 1,
    };
    if kind == ActKind::Readmit {
        // Reordering the steward's own next pass: the admission path keeps
        // every gate it has, and nothing here arms or enqueues.
        state.readmit_first.push(number);
        state.record_act(
            number,
            record(
                "done",
                Some("evaluated first in the next admission pass".to_owned()),
            ),
        );
        return Ok(("readmit: evaluated first next pass".to_owned(), true));
    }
    if !input.apply {
        return Ok((format!("{}: not taken (dry run)", kind.key()), true));
    }
    // Each act re-checks the pass budget: a gate read and a live read each
    // can take a while.
    if super::pass_budget::deadline_passed(input.deadline) {
        return Ok((
            format!("{}: not taken (the pass time budget is spent)", kind.key()),
            true,
        ));
    }
    // A host autonomy clamp written since the pass started stops the act:
    // a local file read, right before the write-ahead intent.
    if let Some(why) = input.autonomy.clamped_now() {
        return Ok((
            format!("{}: not taken (autonomy clamp: {why})", kind.key()),
            true,
        ));
    }
    // Write-ahead: the intent is durable before the side effect, so a crash
    // after it can never take the act a second time. If it cannot be saved,
    // nothing is recorded and the act is retried next pass.
    let mut staged = state.clone();
    staged.record_act(number, record("intent", None));
    if kind == ActKind::RetriggerStaleRef {
        staged.mark_retrigger(number, &row.overdue.head, true, false, input.now);
    }
    ledger.dwell.insert(repo_key.to_owned(), staged.clone());
    let saved = super::save_ledger(input.ledger_path, ledger);
    ledger.dwell.remove(repo_key);
    saved.map_err(|error| {
        format!(
            "#{number} {}: intent not persisted, act skipped: {}",
            kind.key(),
            error.message
        )
    })?;
    *state = staged;
    let outcome = match kind {
        ActKind::RerunVerdictCheck | ActKind::DispatchNeverRan | ActKind::RetriggerStaleRef => {
            match input
                .observation
                .prs
                .iter()
                .find(|pr| pr.fact.number == number)
                .filter(|pr| pr.fact.head_sha.eq_ignore_ascii_case(&row.overdue.head))
            {
                None => ActOutcome::Refused("head moved since it was observed".to_owned()),
                Some(pr) if kind == ActKind::RerunVerdictCheck => acts.rerun_verdict(pr, ledger),
                Some(pr) if kind == ActKind::RetriggerStaleRef => acts.retrigger(pr, ledger),
                // The token the entry was tracked under, never this pass's
                // report row (a deferred row has none).
                Some(pr) => acts.dispatch(
                    pr,
                    &workflows_for(&row.overdue.token, &input.dwell_policy.dispatch),
                ),
            }
        }
        ActKind::RetargetStacked => match stacked.iter().find(|pr| pr.number == number) {
            Some(pr) if pr.head_sha.eq_ignore_ascii_case(&row.overdue.head) => acts.retarget(pr),
            _ => ActOutcome::Deferred("not seen stacked on a merged base this pass".to_owned()),
        },
        ActKind::Readmit => unreachable!("handled above"),
    };
    let text = format!(
        "{}: {} ({})",
        kind.key(),
        outcome.status(),
        outcome.detail()
    );
    // `done` is final at this head. Anything else is retried a bounded number
    // of times with backoff (`dwell::retry_due`) and escalates meanwhile.
    state.record_act(
        number,
        record(outcome.status(), Some(outcome.detail().to_owned())),
    );
    if kind == ActKind::RetriggerStaleRef && matches!(outcome, ActOutcome::Done(_)) {
        state.mark_retrigger(number, &row.overdue.head, false, true, input.now);
    }
    Ok((text, matches!(outcome, ActOutcome::Done(_))))
}

fn stacked_base_known(input: &DwellInput<'_>, state: &DwellRepoState, row: &Planned) -> bool {
    let number = row.overdue.number;
    input
        .listing
        .is_some_and(|listing| listing.iter().any(|pr| pr.number == number))
        || state.entries.get(&number).is_some_and(|entry| {
            entry.head.eq_ignore_ascii_case(&row.overdue.head) && entry.base_ref.is_some()
        })
}

fn overdue_record(
    input: &DwellInput<'_>,
    report: Option<&PrReport>,
    row: &Planned,
    escalated_level: u32,
    act_outcome: Option<String>,
    tracked_base: Option<&str>,
) -> OverdueRecord {
    let number = row.overdue.number;
    let role = row.overdue.state.escalation_role();
    let observed = input
        .observation
        .prs
        .iter()
        .find(|pr| pr.fact.number == number);
    let author = observed.and_then(|pr| pr.fact.author.clone());
    let registered = if role == "author" {
        let repo = &input.observation.repo;
        let local = input
            .state_dir
            .and_then(|dir| owner_registry::load(dir, repo, number));
        local.filter(|record| {
            record.source != Source::BodyMarker && !record.released && record.surface.is_some()
        })
    } else {
        None
    };
    let relay_stopped = registered.is_some() && !input.relay_running;
    let registered = registered.filter(|_| input.relay_running);
    let page_lead = page_eligible(input, row) && registered.is_none();
    let owner = OwnerRef {
        route: if registered.is_some() {
            "relay"
        } else {
            "feed"
        },
        role,
        host: registered.as_ref().map(|record| record.host.clone()),
        surface: registered
            .as_ref()
            .and_then(|record| record.surface.clone()),
        session: registered
            .as_ref()
            .and_then(|record| record.session.clone()),
        author,
    };
    OverdueRecord {
        kind: if row.overdue.state == DwellState::BaseStalled {
            "base_stalled"
        } else {
            "overdue"
        },
        repo: input.observation.repo.clone(),
        pr: number,
        state: row.overdue.state,
        blocked_on: row.overdue.token.clone(),
        head: row.overdue.head.clone(),
        base_ref: if row.overdue.state == DwellState::StackedBaseMerged {
            // A tick without the open-PR listing keeps the base the tracked
            // entry observed, so the page identity survives it.
            input
                .listing
                .and_then(|listing| {
                    listing
                        .iter()
                        .find(|pr| pr.number == number)
                        .map(|pr| pr.base_ref.clone())
                })
                .or_else(|| tracked_base.map(str::to_owned))
        } else {
            Some(input.observation.base.clone())
        },
        observed_pr_head: if row.overdue.state == DwellState::BaseStalled {
            observed.map(|pr| pr.fact.head_sha.clone())
        } else {
            None
        },
        entered_at: row.overdue.entered_at,
        age_minutes: row.overdue.age_minutes,
        limit_minutes: row.overdue.limit_minutes,
        over_minutes: row.overdue.over_minutes,
        level: row.overdue.level,
        escalated_level,
        next_action: report.and_then(|report| report.blocked.next_action.clone()),
        stale_hold: false,
        owner,
        act: row.act.clone(),
        act_outcome,
        escalated: row.escalate,
        escalation_deferred: row.escalation_deferred,
        page_lead,
        relay_stopped,
        page_delivered: None,
        page_undelivered: None,
        page_state: None,
        at: input.now,
        base_head: (row.overdue.state == DwellState::BaseStalled).then(|| row.overdue.head.clone()),
        failed_job: (row.overdue.state == DwellState::BaseStalled).then(|| {
            row.overdue
                .token
                .strip_prefix("base_stalled:")
                .unwrap_or("unknown")
                .to_owned()
        }),
    }
}

/// The ranking inputs: every census row, read from facts the pass has.
fn rank_inputs(
    input: &DwellInput<'_>,
    reports: &[PrReport],
    state: &DwellRepoState,
) -> Vec<RankInput> {
    let edges = dependency_edges(input, reports);
    let unblocks = next_admit::unblock_counts(&edges);
    let census: BTreeMap<u64, &ObservedPr> = input
        .observation
        .prs
        .iter()
        .map(|pr| (pr.fact.number, pr))
        .collect();
    reports
        .iter()
        .filter_map(|report| {
            let pr = *census.get(&report.number)?;
            let token = report.blocked.blocked_on.as_str();
            let age_minutes = state
                .entries
                .get(&report.number)
                .filter(|entry| entry.state != DwellState::ReviewQuarantined)
                .map(|entry| entry.entered_at)
                .or_else(|| {
                    report
                        .blocked
                        .since
                        .as_deref()
                        .and_then(|since| DateTime::parse_from_rfc3339(since).ok())
                        .map(|since| since.with_timezone(&Utc))
                })
                .map(|since| (input.now - since).num_minutes().max(0));
            let next = report.blocked.next_action.as_ref();
            Some(RankInput {
                number: report.number,
                token: token.to_owned(),
                others: others_state(&pr.fact, input.policy),
                // A green approval check is not an approval the guard accepts:
                // a head waiting on a verdict is never approved-green.
                approved: token == "ready"
                    || (token != "no_verdict" && approval_green(&pr.fact, input.policy)),
                blocked_hard: pr.fact.merge_state.eq_ignore_ascii_case("DIRTY")
                    || off_admission_path(token),
                excluded: excluded(token, &pr.fact),
                unblocks: unblocks.get(&report.number).copied().unwrap_or(0),
                age_minutes,
                actor: next.map_or_else(String::new, |next| {
                    serde_json::to_value(next.actor)
                        .ok()
                        .and_then(|value| value.as_str().map(str::to_owned))
                        .unwrap_or_default()
                }),
                action: next.map_or_else(String::new, |next| next.action.clone()),
            })
        })
        .collect()
}

/// A token that keeps a pull request out of tiers 1 to 3 however green and
/// approved it looks: a conflict, a HOLD, an ejected head, an approval that
/// does not count, or a row the steward does not admit at all.
fn off_admission_path(token: &str) -> bool {
    let kind = token.split_once(':').map_or(token, |(kind, _)| kind);
    match kind {
        "merge_state" => token.ends_with("DIRTY"),
        "approval_excluded" => !matches!(
            token,
            "approval_excluded:stale_head" | "approval_excluded:predates_head"
        ),
        _ => matches!(
            kind,
            "held"
                | "ejected_same_head"
                | "ejection_cap"
                | "must_not_be_red"
                | "unmanaged"
                | "handoff_missing"
                | "invalid_head"
                | "required_policy_unknown"
                | "direct_merge_refused"
                | "admission_refused"
                | "steward_error"
                | "carries_unapproved_commits"
                | "carried_commits_over_cap"
                | "carried_commits_unreadable"
        ),
    }
}

fn excluded(token: &str, pr: &StewardPullRequest) -> bool {
    pr.queue_position.is_some()
        || pr.draft
        || matches!(token, "queued" | "admitted" | "draft" | "owner_decision")
        || token.starts_with(super::record_hold::HELD_PREFIX)
        || token.starts_with("excluded_label:")
        || token.starts_with("provenance_blocked")
}

/// `(dependent, depends_on)` edges: `stacked:<n>` labels and carried
/// commits on the census, and base-branch chains from the listing.
fn dependency_edges(input: &DwellInput<'_>, reports: &[PrReport]) -> Vec<(u64, u64)> {
    let mut edges = Vec::new();
    for pr in &input.observation.prs {
        for label in &pr.fact.labels {
            if let Some(parent) = label
                .strip_prefix(super::STACKED_LABEL_PREFIX)
                .and_then(|n| n.trim().trim_start_matches('#').parse::<u64>().ok())
            {
                edges.push((pr.fact.number, parent));
            }
        }
    }
    for report in reports {
        if let Some(carried) = report
            .blocked
            .blocked_on
            .strip_prefix("carries_unapproved_commits:#")
            .and_then(|n| n.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|n| n.parse::<u64>().ok())
        {
            edges.push((report.number, carried));
        }
    }
    if let Some(listing) = input.listing {
        let by_head: BTreeMap<&str, u64> = listing
            .iter()
            .map(|pr| (pr.head_ref.as_str(), pr.number))
            .collect();
        for pr in listing {
            if let Some(parent) = pr.stacked_on {
                edges.push((pr.number, parent));
            }
            if let Some(parent) = by_head.get(pr.base_ref.as_str()) {
                edges.push((pr.number, *parent));
            }
        }
    }
    edges.sort_unstable();
    edges.dedup();
    edges
}

fn green(conclusion: Option<&str>) -> bool {
    conclusion.is_some_and(|conclusion| {
        ["SUCCESS", "NEUTRAL", "SKIPPED"]
            .iter()
            .any(|ok| conclusion.eq_ignore_ascii_case(ok))
    })
}

fn is_approval(policy: &StewardPolicy, context: &str) -> bool {
    let approval = policy.approval_context.trim();
    !approval.is_empty() && context.eq_ignore_ascii_case(approval)
}

/// The approval context is green at the head.
fn approval_green(pr: &StewardPullRequest, policy: &StewardPolicy) -> bool {
    policy
        .required_checks
        .iter()
        .filter(|required| is_approval(policy, &required.context))
        .filter_map(|required| selected_required_check(&pr.checks, required))
        .any(|check| {
            check.status.eq_ignore_ascii_case("COMPLETED") && green(check.conclusion.as_deref())
        })
}

/// The required checks other than the approval context, at the head.
fn others_state(pr: &StewardPullRequest, policy: &StewardPolicy) -> OthersState {
    let mut state = OthersState::Green;
    let mut any = false;
    for required in policy
        .required_checks
        .iter()
        .filter(|required| !is_approval(policy, &required.context))
    {
        any = true;
        match selected_required_check(&pr.checks, required) {
            None => state = OthersState::Pending,
            Some(check) if !check.status.eq_ignore_ascii_case("COMPLETED") => {
                if state == OthersState::Green {
                    state = OthersState::Pending;
                }
            }
            Some(check) if green(check.conclusion.as_deref()) => {}
            Some(_) => return OthersState::Red,
        }
    }
    if any { state } else { OthersState::Pending }
}

/// Append the new escalations to the overdue feed.
fn append_feed<'a>(
    state_dir: &Path,
    rows: impl Iterator<Item = &'a OverdueRecord>,
) -> Result<(), String> {
    use std::io::Write as _;
    let rows: Vec<(&OverdueRecord, String)> = rows
        .filter_map(|row| serde_json::to_string(row).ok().map(|line| (row, line)))
        .collect();
    // The feed is append-only, so a crash after the write and before the
    // ledger save must not append the same escalation on the next tick.
    // Keep the identity narrow: a new level, head, or dwell episode is a new
    // notification, while formatting changes are not.
    let key = |row: &OverdueRecord| {
        (
            row.repo.to_ascii_lowercase(),
            row.pr,
            row.state.key().to_owned(),
            row.head.to_ascii_lowercase(),
            row.entered_at.to_rfc3339(),
            row.level,
        )
    };
    let mut seen = BTreeSet::new();
    if let Ok(existing) = std::fs::read_to_string(state_dir.join(DIR).join(FEED)) {
        for line in existing.lines() {
            if let Ok(value) = serde_json::from_str::<Value>(line)
                && let (Some(repo), Some(pr), Some(state), Some(head), Some(entered), Some(level)) = (
                    value.get("repo").and_then(Value::as_str),
                    value.get("pr").and_then(Value::as_u64),
                    value.get("state").and_then(Value::as_str),
                    value.get("head").and_then(Value::as_str),
                    value.get("entered_at").and_then(Value::as_str),
                    value.get("level").and_then(Value::as_u64),
                )
            {
                seen.insert((
                    repo.to_ascii_lowercase(),
                    pr,
                    state.to_owned(),
                    head.to_ascii_lowercase(),
                    // The feed serializes `Z`; the live key uses `+00:00`.
                    chrono::DateTime::parse_from_rfc3339(entered)
                        .map_or_else(|_| entered.to_owned(), |at| at.to_rfc3339()),
                    u32::try_from(level).unwrap_or(u32::MAX),
                ));
            }
        }
    }
    let lines: Vec<String> = rows
        .into_iter()
        .filter_map(|(row, line)| seen.insert(key(row)).then_some(line))
        .collect();
    if lines.is_empty() {
        return Ok(());
    }
    let dir = state_dir.join(DIR);
    std::fs::create_dir_all(&dir).map_err(|error| format!("overdue feed: {error}"))?;
    let path = dir.join(FEED);
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > FEED_ROTATE_BYTES) {
        let _ = std::fs::rename(&path, dir.join(format!("{FEED}.1")));
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|error| format!("overdue feed {}: {error}", path.display()))?;
    let mut text = lines.join("\n");
    text.push('\n');
    file.write_all(text.as_bytes())
        .map_err(|error| format!("overdue feed {}: {error}", path.display()))
}

fn refresh_owner_feed(
    state_dir: &Path,
    rows: &[OverdueRecord],
    transferred: &BTreeSet<PendingLeadPage>,
) -> Result<(), String> {
    let feed_key = |value: &Value| {
        Some((
            value.get("repo")?.as_str()?.to_owned(),
            value.get("pr")?.as_u64()?,
            value.get("state")?.as_str()?.to_owned(),
            value.get("head")?.as_str()?.to_owned(),
            value.get("entered_at")?.as_str()?.to_owned(),
            u32::try_from(value.get("level")?.as_u64()?).ok()?,
        ))
    };
    let updates: BTreeMap<_, _> = rows
        .iter()
        .filter(|row| row.owner.route == "relay" && transferred.contains(&page_key(row)))
        .filter_map(|row| serde_json::to_value(row).ok())
        .filter_map(|value| feed_key(&value).map(|key| (key, value)))
        .collect();
    if updates.is_empty() {
        return Ok(());
    }
    let dir = state_dir.join(DIR);
    for path in [dir.join(FEED), dir.join(format!("{FEED}.1"))] {
        let source = match std::fs::read_to_string(&path) {
            Ok(source) => source,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("overdue feed {}: {error}", path.display())),
        };
        let mut changed = false;
        let mut output = String::new();
        for line in source.lines() {
            let mut parsed = serde_json::from_str::<Value>(line).ok();
            let key = parsed.as_ref().and_then(feed_key);
            if let Some(value) = key.and_then(|key| updates.get(&key))
                && let Some(record) = parsed.as_mut().and_then(Value::as_object_mut)
                && (record.get("page_lead") == Some(&Value::Bool(true))
                    || record.get("owner") != value.get("owner"))
            {
                record.insert("owner".to_owned(), value["owner"].clone());
                record.remove("page_lead");
                record.remove("page_state");
                record.remove("page_undelivered");
                output.push_str(&serde_json::to_string(record).map_err(|error| error.to_string())?);
                changed = true;
            } else {
                output.push_str(line);
            }
            output.push('\n');
        }
        if changed {
            crate::durable_file::replace(&path, output.as_bytes())
                .map_err(|error| format!("overdue feed {}: {error}", path.display()))?;
        }
    }
    Ok(())
}

/// Where `repo`'s snapshot for `base` lives.
pub(crate) fn snapshot_path(state_dir: &Path, repo: &str, base: &str) -> PathBuf {
    let slug: String = dwell_key(repo, base)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '@') {
                c
            } else {
                '_'
            }
        })
        .collect();
    state_dir.join(DIR).join(format!("{slug}.json"))
}

/// Write `repo`'s snapshot for `shipyard overdue` and `shipyard next`.
pub(super) fn write_snapshot(
    state_dir: &Path,
    repo: &str,
    base: &str,
    report: &DwellRepoReport,
    api_calls: Option<&crate::gh_pass::GhPassReport>,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let snapshot = serde_json::json!({
        "schema": 1,
        "at": now.to_rfc3339(),
        "repo": repo,
        "base": base,
        "act_mode": report.act_mode,
        "tracked": report.tracked,
        "overdue": report.overdue,
        "next_to_admit": report.next_to_admit,
        "fleet_rows": report.fleet_rows,
        "hold_age_max": report.hold_age_max,
        "holds_over_60_no_push": report.holds_over_60_no_push,
        "stale_holds": report.stale_holds,
        "ranking": report.ranking,
        "stack_listing": report.stack_listing,
        "api_calls": api_calls.map_or(Value::Null, |api| serde_json::json!({
            "rest": api.rest, "graphql": api.graphql, "cache_hits": api.cache_hits,
        })),
    });
    let path = snapshot_path(state_dir, repo, base);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("dwell snapshot: {error}"))?;
    }
    crate::durable_file::replace_json(&path, &snapshot, true)
        .map_err(|error| format!("dwell snapshot {}: {error}", path.display()))
}

/// The newest observation of the approval context on the head, when it is a
/// completed red run that a re-run could flip: the check the required rule
/// selects (app binding included), with no later or still-running check of
/// the same name. Pure.
pub(super) fn rerun_target(
    checks: &[crate::merge_steward::StewardCheck],
    required: &crate::merge_steward::RequiredCheck,
) -> Result<u64, String> {
    let selected = selected_required_check(checks, required)
        .ok_or_else(|| format!("no {} check on the head", required.context))?;
    if checks.iter().any(|check| {
        check.name.eq_ignore_ascii_case(&required.context)
            && !check.status.eq_ignore_ascii_case("COMPLETED")
    }) {
        return Err(format!("a {} run is still running", required.context));
    }
    if !selected.status.eq_ignore_ascii_case("COMPLETED") || green(selected.conclusion.as_deref()) {
        return Err(format!("the {} check is not red", required.context));
    }
    selected
        .run_id
        .ok_or_else(|| format!("the {} check names no workflow run", required.context))
}

/// Whether the approval gate's live answer allows re-running the verdict
/// check: only an exact-head approval does. `NotRequired` does not (the
/// ruleset may still require the context, and a re-run cannot make it
/// green), and any refusal (a HOLD above all) does not. Pure.
pub(super) fn gate_allows_rerun(
    gate: &crate::head_approval::HeadGate,
    blocker: Option<&crate::head_approval::ApprovalBlocker>,
) -> Result<(), String> {
    if let Some(blocker) = blocker {
        return Err(format!(
            "the approval gate refuses the head ({}); a re-run cannot change it",
            blocker.token()
        ));
    }
    match gate {
        crate::head_approval::HeadGate::Approved { .. } => Ok(()),
        _ => Err("the approval gate does not approve the exact head".to_owned()),
    }
}

/// What a live read of a pull request must show before an act on it: still
/// open, the head the act was planned for, and a head branch in the base
/// repository (a fork's branch name would dispatch on a base-repository
/// branch of the same name). Pure.
pub(super) fn live_pr_matches(live: &Value, repo: &str, head: &str) -> Result<(), String> {
    live_pr_open_at_head(live, head)?;
    if !live
        .pointer("/head/repo/full_name")
        .and_then(Value::as_str)
        .is_some_and(|name| name.eq_ignore_ascii_case(repo))
    {
        return Err("its head branch is in a fork".to_owned());
    }
    Ok(())
}

fn live_pr_open_at_head(live: &Value, head: &str) -> Result<(), String> {
    if live.get("state").and_then(Value::as_str) != Some("open") {
        return Err("no longer open".to_owned());
    }
    if !live
        .pointer("/head/sha")
        .and_then(Value::as_str)
        .is_some_and(|sha| sha.eq_ignore_ascii_case(head))
    {
        return Err("head moved since it was observed".to_owned());
    }
    Ok(())
}

/// What a retrigger needs at act time, read live: the pull request open at
/// the observed head, in the base repository, not a draft, not DIRTY (a
/// conflict needs a merge, never a retrigger), not in the merge queue and
/// not armed (a close would drop the entry or the arm). `advance` checks the
/// queue and the arm again itself; the steward does not rely on it.
pub(super) fn retrigger_preconditions(
    live: &Value,
    queue: &Value,
    repo: &str,
    head: &str,
) -> Result<(), String> {
    live_pr_matches(live, repo, head)?;
    if live.get("draft").and_then(Value::as_bool) != Some(false) {
        return Err("a draft, or its draft state unread".to_owned());
    }
    let mergeable = live
        .get("mergeable_state")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if mergeable.eq_ignore_ascii_case("dirty") {
        return Err("DIRTY: a conflict needs a merge of the base, not a retrigger".to_owned());
    }
    let node = queue
        .pointer("/data/repository/pullRequest")
        .filter(|node| node.is_object())
        .ok_or_else(|| "merge-queue state carried no pull request".to_owned())?;
    // Each field must be present and read as "not queued", "no entry" and
    // "not armed": an omitted field is an unread state, never a safe one.
    if node.get("isInMergeQueue").and_then(Value::as_bool) != Some(false)
        || !node.get("mergeQueueEntry").is_some_and(Value::is_null)
    {
        return Err("in the merge queue, or its queue state unread".to_owned());
    }
    if !node.get("autoMergeRequest").is_some_and(Value::is_null) {
        return Err("auto-merge is armed, or its auto-merge state unread".to_owned());
    }
    Ok(())
}

/// Every fact a retarget needs, read live. Pure: refuses unless the stacked
/// pull request is unchanged, its `stacked:<n>` parent merged into the
/// steward's base from the very branch it is based on, and that branch still
/// points at the parent's merged head (so it carries nothing the parent did
/// not land).
pub(super) fn retarget_allowed(
    stacked: &OpenPr,
    live: &Value,
    parent: &Value,
    base_tip: Option<&str>,
    repo: &str,
    base: &str,
) -> Result<(), String> {
    let text = |value: &Value, pointer: &str| {
        value
            .pointer(pointer)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    live_pr_matches(live, repo, &stacked.head_sha)?;
    if text(live, "/base/ref") != stacked.base_ref {
        return Err("its base changed since it was observed".to_owned());
    }
    let number = parent.get("number").and_then(Value::as_u64).unwrap_or(0);
    if parent.get("merged_at").is_none_or(Value::is_null) {
        return Err(format!(
            "#{number} closed without merging: retargeting would carry its commits"
        ));
    }
    if text(parent, "/head/ref") != stacked.base_ref
        || !text(parent, "/head/repo/full_name").eq_ignore_ascii_case(repo)
    {
        return Err(format!(
            "#{number} was not the pull request of `{}`",
            stacked.base_ref
        ));
    }
    if text(parent, "/base/ref") != base {
        return Err(format!(
            "#{number} merged into `{}`, not `{base}`",
            text(parent, "/base/ref")
        ));
    }
    match base_tip {
        None => Err(format!(
            "`{}` is gone; GitHub retargets on branch deletion",
            stacked.base_ref
        )),
        Some(tip) if tip.eq_ignore_ascii_case(&text(parent, "/head/sha")) => Ok(()),
        Some(_) => Err(format!(
            "`{}` moved after #{number} merged; retargeting would carry unlanded commits",
            stacked.base_ref
        )),
    }
}

/// [`DwellActs`] against GitHub, under the steward's mutation guard. Every
/// act re-reads the pull request live immediately before its side effect.
pub(super) struct GitHubDwellActs<'a> {
    pub actions: &'a GitHubActions,
    pub observation: &'a RepoObservation,
    pub control: Option<&'a MutationControl>,
    /// The policy's approval context and the required rule naming it.
    pub approval: Option<&'a crate::merge_steward::RequiredCheck>,
}

impl GitHubDwellActs<'_> {
    fn guarded(
        &self,
        pr: &ObservedPr,
        action: &str,
        effect: impl FnOnce() -> Result<String, String>,
    ) -> ActOutcome {
        self.guarded_outcome(pr, action, || match effect() {
            Ok(detail) => ActOutcome::Done(detail),
            Err(error) => ActOutcome::Failed(error),
        })
    }

    /// [`Self::guarded`] for an effect that names its own outcome.
    fn guarded_outcome(
        &self,
        pr: &ObservedPr,
        action: &str,
        effect: impl FnOnce() -> ActOutcome,
    ) -> ActOutcome {
        let Some(control) = self.control else {
            return ActOutcome::Deferred("no mutation control (dry run)".to_owned());
        };
        let guard = match super::acquire_pr_mutation_guard(control, self.observation, pr, action) {
            Ok(guard) => guard,
            Err(error) => return ActOutcome::Deferred(format!("mutation guard: {error}")),
        };
        match effect() {
            ActOutcome::Done(detail) => match guard.finish("dwell_act_accepted") {
                Ok(()) => ActOutcome::Done(detail),
                Err(error) => ActOutcome::Done(format!("{detail}; audit failed: {error}")),
            },
            other => {
                let _ = guard.finish("dwell_act_failed");
                other
            }
        }
    }

    fn gh_json(&self, argv: &[String]) -> Result<Value, String> {
        let raw = self
            .actions
            .run_gh(argv)
            .map_err(|error| error.to_string())?;
        serde_json::from_str(&raw).map_err(|error| error.to_string())
    }

    fn live_pr(&self, number: u64) -> Result<Value, String> {
        self.gh_json(&[
            "api".to_owned(),
            format!("repos/{}/pulls/{number}", self.observation.repo),
        ])
    }

    /// Live revalidation of a census pull request before an act on it.
    fn revalidate(&self, pr: &ObservedPr) -> Option<ActOutcome> {
        match self.live_pr(pr.fact.number) {
            Err(error) => Some(ActOutcome::Deferred(format!(
                "pull request unreadable: {error}"
            ))),
            Ok(live) => live_pr_matches(&live, &self.observation.repo, &pr.fact.head_sha)
                .err()
                .map(ActOutcome::Refused),
        }
    }
}

impl DwellActs for GitHubDwellActs<'_> {
    fn retrigger(&self, pr: &ObservedPr, ledger: &StewardLedger) -> ActOutcome {
        let live = match self.live_pr(pr.fact.number) {
            Ok(live) => live,
            Err(error) => {
                return ActOutcome::Deferred(format!("pull request unreadable: {error}"));
            }
        };
        let queue = match super::pr_mutations::read_pr_queue_state_strict(
            self.actions,
            self.observation,
            pr.fact.number,
        ) {
            Ok(queue) => queue,
            Err(error) => return ActOutcome::Deferred(error),
        };
        if let Err(why) =
            retrigger_preconditions(&live, &queue, &self.observation.repo, &pr.fact.head_sha)
        {
            return ActOutcome::Refused(why);
        }
        match super::pr_mutations::read_head_gate_for_report(
            self.actions,
            self.observation,
            pr,
            ledger,
        ) {
            Err(error) => {
                return ActOutcome::Deferred(format!("approval gate unreadable: {error}"));
            }
            Ok((crate::head_approval::HeadGate::Approved { .. }, _, None, ..)) => {}
            Ok((gate, ..)) => {
                return ActOutcome::Refused(format!(
                    "the head is no longer approved: {}",
                    gate.explain()
                ));
            }
        }
        self.guarded_outcome(pr, "runner steward dwell retrigger stale merge ref", || {
            super::stale_merge_ref::run_advance(&self.observation.repo, pr)
        })
    }

    fn rerun_verdict(&self, pr: &ObservedPr, ledger: &StewardLedger) -> ActOutcome {
        let Some(required) = self.approval else {
            return ActOutcome::Refused("no required approval context".to_owned());
        };
        let run_id = match rerun_target(&pr.fact.checks, required) {
            Ok(run_id) => run_id,
            Err(why) => return ActOutcome::Refused(why),
        };
        if let Some(outcome) = self.revalidate(pr) {
            return outcome;
        }
        match super::pr_mutations::read_head_gate_for_report(
            self.actions,
            self.observation,
            pr,
            ledger,
        ) {
            Err(error) => {
                return ActOutcome::Deferred(format!("approval gate unreadable: {error}"));
            }
            Ok((gate, _, blocker, ..)) => {
                if let Err(why) = gate_allows_rerun(&gate, blocker.as_ref()) {
                    return ActOutcome::Refused(why);
                }
            }
        }
        self.guarded(
            pr,
            &format!(
                "runner steward dwell rerun stale {} run {run_id}",
                required.context
            ),
            || {
                self.actions
                    .rerun_failed_run(&self.observation.repo, run_id)
                    .map(|()| format!("re-ran run {run_id}"))
                    .map_err(|error| error.to_string())
            },
        )
    }

    fn dispatch(&self, pr: &ObservedPr, workflows: &[String]) -> ActOutcome {
        if workflows.is_empty() {
            return ActOutcome::Refused("no mapped workflow for the missing context".to_owned());
        }
        if let Some(outcome) = self.revalidate(pr) {
            return outcome;
        }
        self.guarded(
            pr,
            &format!("runner steward dwell dispatch {}", workflows.join(",")),
            || {
                for workflow in workflows {
                    self.actions
                        .run_gh(&[
                            "workflow".to_owned(),
                            "run".to_owned(),
                            workflow.clone(),
                            "--ref".to_owned(),
                            pr.fact.head_branch.clone(),
                            "--repo".to_owned(),
                            self.observation.repo.clone(),
                        ])
                        .map_err(|error| format!("{workflow}: {error}"))?;
                }
                Ok(format!(
                    "dispatched {} on {}",
                    workflows.join(","),
                    pr.fact.head_branch
                ))
            },
        )
    }

    fn retarget(&self, stacked: &OpenPr) -> ActOutcome {
        let repo = &self.observation.repo;
        let base = &self.observation.base;
        let Some(parent_number) = stacked.stacked_on else {
            return ActOutcome::Refused("no stacked:<n> label".to_owned());
        };
        let live = match self.live_pr(stacked.number) {
            Ok(live) => live,
            Err(error) => {
                return ActOutcome::Deferred(format!("#{} unreadable: {error}", stacked.number));
            }
        };
        let parent = match self.live_pr(parent_number) {
            Ok(parent) => parent,
            Err(error) => {
                return ActOutcome::Deferred(format!("#{parent_number} unreadable: {error}"));
            }
        };
        let base_tip = match self.gh_json(&[
            "api".to_owned(),
            format!(
                "repos/{repo}/branches/{}",
                super::observation::encode_path_segment(&stacked.base_ref)
            ),
        ]) {
            Ok(branch) => branch
                .pointer("/commit/sha")
                .and_then(Value::as_str)
                .map(str::to_owned),
            Err(error) if error.contains("404") || error.contains("Not Found") => None,
            Err(error) => {
                return ActOutcome::Deferred(format!("`{}` unreadable: {error}", stacked.base_ref));
            }
        };
        if let Err(why) = retarget_allowed(stacked, &live, &parent, base_tip.as_deref(), repo, base)
        {
            return ActOutcome::Refused(why);
        }
        let observed = ObservedPr {
            node_id: String::new(),
            fact: StewardPullRequest {
                number: stacked.number,
                changed_files: None,
                commit_count: None,
                head_sha: stacked.head_sha.clone(),
                head_branch: stacked.head_ref.clone(),
                author: stacked.author.clone(),
                draft: false,
                merge_state: String::new(),
                auto_merge_active: false,
                queue_position: None,
                labels: Vec::new(),
                checks: Vec::new(),
                created_at: None,
                cross_repository: None,
            },
            owner: None,
            check_rollup_maybe_truncated: false,
        };
        self.guarded(
            &observed,
            &format!("runner steward dwell retarget to {base} after #{parent_number} merged"),
            || {
                let updated = self.gh_json(&[
                    "api".to_owned(),
                    "-X".to_owned(),
                    "PATCH".to_owned(),
                    format!("repos/{repo}/pulls/{}", stacked.number),
                    "-f".to_owned(),
                    format!("base={base}"),
                ])?;
                // Post-action proof: GitHub's answer names the new base.
                let now_base = updated
                    .pointer("/base/ref")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if now_base == base {
                    Ok(format!("retargeted to {base}; #{parent_number} merged"))
                } else {
                    Err(format!("readback base is {now_base:?}, not {base}"))
                }
            },
        )
    }
}
