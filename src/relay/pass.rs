//! One relay pass over the configured repositories, with every side effect
//! injected: GitHub through a `gh` closure, cmux through a
//! [`super::transport::CmuxRunner`], time as an argument. The caller persists
//! the returned state and appends the returned log records.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::config::{Address, Mode, RelayConfig};
use super::dwell_delivery::{Disposition as DeliveryDisposition, DwellDelivery};
use super::transport::{CmuxRunner, DEADLINE_SPENT, Routes, SEND_NOT_LAUNCHED, SendGuard};
use super::{ActedRecord, DeliveryRecord, PrDigest, RelayEvent, derive_events, render_message};
use crate::owner_registry::{self, Gh, OwnerRecord};

/// How long the relay waits for an owner to act on a delivery before logging
/// `none`.
const ACT_WINDOW_HOURS: i64 = 24;
/// How long a finished pull request stays in the state, so a stored owner
/// record does not bring it back as new.
const DONE_RETENTION_DAYS: i64 = 30;

/// GraphQL: post one comment on a pull request (the last fallback).
pub(crate) const ADD_COMMENT_MUTATION: &str = "mutation($id:ID!,$body:String!){addComment(input:{subjectId:$id,body:$body}){commentEdge{node{id}}}}";

/// A delivery the owner has not visibly acted on yet.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Awaiting {
    pub(crate) delivered_at: DateTime<Utc>,
    pub(crate) head: String,
    pub(crate) last_comment_at: Option<String>,
    pub(crate) keys: Vec<String>,
}

/// What the relay keeps about one owned pull request between passes.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Tracked {
    pub(crate) repo: String,
    pub(crate) pr: u64,
    #[serde(default)]
    pub(crate) digest: Option<PrDigest>,
    #[serde(default)]
    pub(crate) owner: Option<OwnerRecord>,
    #[serde(default)]
    pub(crate) last_sent_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub(crate) pending: Vec<RelayEvent>,
    #[serde(default)]
    pub(crate) sent: BTreeSet<String>,
    #[serde(default)]
    pub(crate) awaiting: Vec<Awaiting>,
    /// Merged or closed and delivered: no longer read.
    #[serde(default)]
    pub(crate) done_at: Option<DateTime<Utc>>,
    /// Heads that already got a fallback comment: at most one per head.
    #[serde(default)]
    pub(crate) commented_heads: BTreeSet<String>,
    /// Numbers the repeatable events (enqueued, ejected, required checks),
    /// so a second ejection or a re-run that fails again is a new fact.
    #[serde(default)]
    pub(crate) event_seq: u64,
    /// Consecutive passes whose batch nothing could take.
    #[serde(default)]
    pub(crate) failed_deliveries: u32,
    #[serde(default)]
    pub(crate) dwell_failed_deliveries: u32,
    /// The head whose required checks were last seen green.
    #[serde(default)]
    pub(crate) green_head: Option<String>,
    /// Consecutive passes GitHub had no such pull request.
    #[serde(default)]
    pub(crate) missing_passes: u32,
}

/// The relay's durable state.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct RelayState {
    #[serde(default)]
    pub(crate) prs: BTreeMap<String, Tracked>,
    #[serde(default)]
    pub(crate) routes: Routes,
    #[serde(default)]
    pub(crate) sentinel_unreachable_hosts: BTreeSet<String>,
}

/// The steward's `next_action` per pull request (head, text), for a repo.
pub(crate) type StewardActions<'a> = dyn Fn(&str) -> BTreeMap<u64, super::StewardAction> + 'a;

/// The steward's overdue rows per pull request, as relay events, for a repo.
pub(crate) type StewardOverdue<'a> = dyn Fn(&str) -> super::OverdueNotices + 'a;

/// Runs the steward's admission for one pull request an event made ready
/// (repository, number, head, base) and returns the log record of what it
/// did. The relay passes only what it saw; the admission reads everything
/// again and trusts none of it.
pub(crate) type ReadyAdmission<'a> = dyn Fn(&str, u64, &str, &str) -> Value + 'a;

/// Persists the state and one log record right after a delivery, so a
/// crash later in the pass cannot send it again.
pub(crate) type Persist<'a> = dyn Fn(&RelayState, &Value) -> Result<(), String> + 'a;

/// Batches nothing could take are dropped after this many passes.
const MAX_FAILED_DELIVERIES: u32 = 6;
/// A pull request GitHub does not know is dropped after this many passes.
const MAX_MISSING_PASSES: u32 = 3;

/// What a pass needs from its caller.
pub(crate) struct PassInput<'a> {
    pub(crate) config: &'a RelayConfig,
    pub(crate) repos: &'a [String],
    pub(crate) local_host: &'a str,
    pub(crate) mode: Mode,
    /// Where this host's owner records live.
    pub(crate) state_dir: &'a Path,
    pub(crate) now: DateTime<Utc>,
    pub(crate) gh: Gh<'a>,
    pub(crate) runner: &'a dyn CmuxRunner,
    /// The steward's `next_action` per pull request (head, text), by repo.
    pub(crate) steward: &'a StewardActions<'a>,
    /// The steward's overdue rows (dwell limits) per pull request, by repo.
    pub(crate) steward_overdue: &'a StewardOverdue<'a>,
    /// Durable write after each delivery; `None` keeps records in the report.
    pub(crate) persist: Option<&'a Persist<'a>>,
    /// The steward's admission, when `relay.admit_ready` is on.
    pub(crate) ready: Option<&'a ReadyAdmission<'a>>,
}

/// One repository's share of a pass.
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct RepoPass {
    pub(crate) repo: String,
    pub(crate) tracked: usize,
    pub(crate) events: usize,
    pub(crate) deliveries: usize,
    pub(crate) undelivered: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) errors: Vec<String>,
}

/// What a pass did; `log` is appended to the delivery log by the caller.
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct PassReport {
    pub(crate) mode: String,
    pub(crate) repos: Vec<RepoPass>,
    #[serde(skip)]
    pub(crate) log: Vec<Value>,
}

fn key(repo: &str, pr: u64) -> String {
    format!("{repo}#{pr}")
}

fn later(left: Option<&str>, right: Option<&str>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left > right,
        (Some(_), None) => true,
        _ => false,
    }
}

/// Run one pass, updating `state`.
pub(crate) fn run_pass(input: &PassInput<'_>, state: &mut RelayState) -> PassReport {
    let started = std::time::Instant::now();
    let mut report = PassReport {
        mode: input.mode.as_str().to_owned(),
        ..PassReport::default()
    };
    for repo in input.repos {
        let mut repo_pass = RepoPass {
            repo: repo.clone(),
            ..RepoPass::default()
        };
        let mut watch = super::waits::Watch::load(input.state_dir, repo).unwrap_or_else(|error| {
            report
                .log
                .push(serde_json::json!({"kind":"wait_registry_error","error":error}));
            super::waits::Watch::default()
        });
        if let Err(error) = run_repo(
            input,
            state,
            repo,
            &mut repo_pass,
            &mut report.log,
            &mut watch,
        ) {
            repo_pass.errors.push(error);
        }
        watch.deliver(input, started, repo, &mut state.routes, &mut report.log);
        report.repos.push(repo_pass);
    }
    let horizon = input.now - Duration::days(DONE_RETENTION_DAYS);
    state
        .prs
        .retain(|_, tracked| tracked.done_at.is_none_or(|at| at > horizon));
    report
}

fn adopt_owner(tracked: &mut Tracked, candidate: OwnerRecord) {
    // A cached body-marker owner never outranks a local record: the marker is
    // re-read from the live body each pass, and a state written before source
    // precedence can hold a newer one.
    let current = tracked
        .owner
        .take()
        .filter(|owner| owner.source != owner_registry::Source::BodyMarker);
    tracked.owner = Some(owner_registry::newest(current, candidate));
}

fn check_marker_socket(record: &mut OwnerRecord, config: &RelayConfig) {
    if record
        .cmux_socket
        .as_ref()
        .is_some_and(|socket| !config.sockets.contains(socket))
    {
        record.cmux_socket = None;
    }
}

/// Adopt the owner a body marker names. The marker is text anyone who can
/// edit the body wrote: its time is clamped to now, its socket kept only
/// when it is a configured one. An active local registration takes precedence.
/// A marker-sourced owner is re-read every pass, so fixing the body fixes it.
fn adopt_marker(
    tracked: &mut Tracked,
    mut record: OwnerRecord,
    config: &RelayConfig,
    now: DateTime<Utc>,
) {
    check_marker_socket(&mut record, config);
    tracked.owner = Some(owner_registry::reconcile_marker(
        tracked.owner.take(),
        record,
        now,
    ));
}

#[allow(clippy::too_many_lines)]
fn run_repo(
    input: &PassInput<'_>,
    state: &mut RelayState,
    repo: &str,
    repo_pass: &mut RepoPass,
    log: &mut Vec<Value>,
    watch: &mut super::waits::Watch,
) -> Result<(), String> {
    // Owners registered on this host.
    for record in owner_registry::load_repo(input.state_dir, repo) {
        if record.source == owner_registry::Source::BodyMarker {
            continue;
        }
        let entry = state
            .prs
            .entry(key(repo, record.pr))
            .or_insert_with(|| Tracked {
                repo: repo.to_owned(),
                pr: record.pr,
                ..Tracked::default()
            });
        adopt_owner(entry, record);
    }
    for tracked in state
        .prs
        .values_mut()
        .filter(|tracked| tracked.repo == repo)
    {
        if let Some(owner) = &mut tracked.owner
            && owner.source == owner_registry::Source::BodyMarker
        {
            check_marker_socket(owner, input.config);
        }
    }
    let live: Vec<u64> = state
        .prs
        .values()
        .filter(|t| t.repo == repo && t.done_at.is_none())
        .map(|t| t.pr)
        .collect();
    let mut read = super::fetch(input.gh, repo, &live, true, &watch.fields(&live))?;
    // A marker-sourced owner whose marker is gone from an open pull request's
    // body is forgotten. A pull request that merged or closed is no longer in
    // the open list, so its missing marker says nothing: its owner still gets
    // the `merged` or `closed` message.
    for tracked in state.prs.values_mut().filter(|t| t.repo == repo) {
        let still_open = read
            .prs
            .get(&tracked.pr)
            .and_then(Option::as_ref)
            .and_then(|node| node.get("state"))
            .and_then(Value::as_str)
            == Some("OPEN");
        if still_open
            && tracked
                .owner
                .as_ref()
                .is_some_and(|o| o.source == owner_registry::Source::BodyMarker)
            && !read.markers.contains_key(&tracked.pr)
        {
            tracked.owner = None;
        }
    }
    // Owners registered anywhere, from the body markers.
    let mut discovered = Vec::new();
    for (number, body) in &read.markers {
        let Some(record) = owner_registry::parse_marker(repo, *number, body) else {
            continue;
        };
        let entry = state
            .prs
            .entry(key(repo, *number))
            .or_insert_with(|| Tracked {
                repo: repo.to_owned(),
                pr: *number,
                ..Tracked::default()
            });
        if entry.done_at.is_some() {
            continue;
        }
        adopt_marker(entry, record, input.config, input.now);
        if !read.prs.contains_key(number) {
            discovered.push(*number);
        }
    }
    let overdue = (input.steward_overdue)(repo);
    // A steward-authorized fallback can use a repair lane or comment without a lead.
    // Fetch their PRs explicitly, including those outside the discovery page;
    // the current head, base and draft status are checked below.
    let mut unowned_candidates: BTreeSet<u64> = overdue
        .events
        .iter()
        .filter(|(_, events)| events.iter().any(RelayEvent::permits_unowned_fallback))
        .map(|(number, _)| *number)
        .collect();
    if input.config.fallbacks(repo).lead.is_some() {
        unowned_candidates.extend(&read.unmarked);
    }
    for number in &unowned_candidates {
        let entry = state
            .prs
            .entry(key(repo, *number))
            .or_insert_with(|| Tracked {
                repo: repo.to_owned(),
                pr: *number,
                ..Tracked::default()
            });
        if entry.done_at.is_none() && entry.owner.is_none() && !read.prs.contains_key(number) {
            discovered.push(*number);
        }
    }
    if !discovered.is_empty() {
        let extra = super::fetch(input.gh, repo, &discovered, false, "")?;
        read.prs.extend(extra.prs);
    }
    let steward = (input.steward)(repo);
    watch.observe(&read, &steward, &input.config.review_gates);
    let window = Duration::minutes(input.config.rate_limit_minutes);
    for (number, node) in &read.prs {
        let Some(tracked) = state.prs.get_mut(&key(repo, *number)) else {
            continue;
        };
        if tracked.done_at.is_some() {
            continue;
        }
        repo_pass.tracked += 1;
        let digest = super::summarize(
            node.as_ref(),
            &read.default_branch,
            &input.config.review_gates,
            input.now,
        );
        if digest.state == "MISSING" {
            tracked.missing_passes += 1;
            if tracked.missing_passes >= MAX_MISSING_PASSES {
                tracked.done_at = Some(input.now);
            }
            continue;
        }
        tracked.missing_passes = 0;
        // An unowned PR needs a lead or an authorized fallback. Read draft
        // status from the PR itself, including outside the discovery page.
        let is_draft = node
            .as_ref()
            .and_then(|n| n.get("isDraft"))
            .and_then(Value::as_bool)
            == Some(true);
        // A released registration, or one with no cmux surface, is not an owner: the
        // delivery chain skips its owner route.
        // Only an owner the dwell route accepts counts: a fork's body marker
        // is tracked but never receives a dwell notice.
        let unowned_without_lead = dwell_owner(input, tracked, node.as_ref())
            .is_none_or(|owner| owner.released || owner.surface.is_none())
            && input.config.fallbacks(repo).lead.is_none();
        let current_notices: Vec<_> = overdue
            .events
            .get(number)
            .into_iter()
            .flatten()
            .filter(|event| event.is_current_overdue(&digest))
            .filter(|event| !unowned_without_lead || event.permits_unowned_fallback())
            .cloned()
            .collect();
        let queued_notice = tracked.pending.iter().any(|event| {
            event.permits_unowned_fallback()
                && event.is_current_overdue(&digest)
                && !overdue.is_managed(*number, event)
        });
        if tracked.owner.is_none()
            && digest.state == "OPEN"
            && ((input.config.fallbacks(repo).lead.is_none()
                && current_notices.is_empty()
                && !queued_notice)
                || is_draft)
        {
            continue;
        }
        infer_actions(tracked, &digest, input.now, log);
        super::legacy::reconcile_overdue(tracked, &current_notices);
        // An old queue entry cannot supply the identity of a current dwell notice.
        tracked.pending.retain(|event| {
            !matches!(event, RelayEvent::Overdue { .. })
                || (event.is_current_overdue(&digest)
                    && !overdue.is_managed(*number, event)
                    && (!unowned_without_lead || event.permits_unowned_fallback()))
        });
        // Overdue rows are the steward's, at this exact head; the rest are
        // derived from the change since the last pass.
        let overdue_now = current_notices.into_iter();
        let derived = derive_events(tracked.digest.as_ref(), &digest);
        if let Some(admit) = input.ready
            && became_ready(&derived, &digest)
        {
            let mut record = admit(repo, *number, &digest.head, &digest.base);
            if let Some(object) = record.as_object_mut() {
                object.insert("kind".to_owned(), Value::from("ready_admission"));
                object.insert("at".to_owned(), Value::from(input.now.to_rfc3339()));
            }
            log.push(record);
        }
        let unowned = tracked.owner.is_none();
        // With no owner the lead hears only what needs an author, judged by
        // the state now, every pass: a history to compare with would miss a
        // HOLD that landed before the first look or a conflict that came with
        // a push. What is no longer true is dropped from the queue; a fact
        // already delivered is not delivered again (its key is stable, since
        // an unowned event carries no sequence number).
        if unowned {
            // A queued fact that no longer holds is dropped (overdue rows are
            // re-read from the steward every pass).
            let current: Vec<String> = super::actionable_now(&digest)
                .iter()
                .map(|event| event.key(repo, *number))
                .collect();
            tracked.pending.retain(|event| {
                super::needs_an_owner(event, &digest)
                    && (matches!(event, RelayEvent::Ejected { .. }) && !digest.in_queue
                        || matches!(event, RelayEvent::Overdue { .. })
                        || current.contains(&event.key(repo, *number)))
            });
        }
        let mut events: Vec<RelayEvent> = if unowned {
            super::actionable_now(&digest)
                .into_iter()
                // An ejection from the queue is an edge, not a state.
                .chain(
                    derived
                        .into_iter()
                        .filter(|event| matches!(event, RelayEvent::Ejected { .. })),
                )
                .chain(overdue_now)
                .filter(|event| super::needs_an_owner(event, &digest))
                .filter(|event| input.config.events.contains(event.name()))
                .collect()
        } else {
            derived
                .into_iter()
                .chain(overdue_now)
                .filter(|event| input.config.events.contains(event.name()))
                // Green, pending (a re-run), green again at one head is one fact.
                .filter(|event| match event {
                    RelayEvent::RequiredCheck { result, head, .. } if result == "green" => {
                        tracked.green_head.as_deref() != Some(head.as_str())
                    }
                    _ => true,
                })
                .collect()
        };
        if digest.checks == super::Checks::Success {
            tracked.green_head = Some(digest.head.clone());
        } else if digest.checks == super::Checks::Failure {
            tracked.green_head = None;
        }
        // An unowned event is a state, deduplicated by its stable key; only
        // an ejection is an edge that can recur, so it keeps a sequence.
        for event in events
            .iter_mut()
            .filter(|e| !unowned || matches!(e, RelayEvent::Ejected { .. }))
        {
            if let Some(seq) = event.seq_mut() {
                tracked.event_seq += 1;
                *seq = tracked.event_seq;
            }
        }
        repo_pass.events += events.len();
        for event in events {
            let event_key = event.key(repo, *number);
            // A check event delivered while the PR had an owner carries a
            // sequence number; the same fact must not reach the lead again
            // once the owner marker is gone.
            let sent_while_owned = unowned
                && matches!(event, RelayEvent::RequiredCheck { .. })
                && tracked
                    .sent
                    .iter()
                    .any(|key| same_fact_ignoring_seq(key, &event_key));
            if sent_while_owned
                || tracked.sent.contains(&event_key)
                || tracked
                    .pending
                    .iter()
                    .any(|p| p.key(repo, *number) == event_key)
            {
                continue;
            }
            tracked.pending.push(event);
        }
        let first_sighting = tracked.digest.is_none();
        tracked.digest = Some(digest.clone());
        if tracked.pending.is_empty() {
            if digest.terminal() && (first_sighting || tracked.awaiting.is_empty()) {
                tracked.done_at = Some(input.now);
            }
            continue;
        }
        let due = tracked.pending.iter().any(RelayEvent::terminal)
            || tracked
                .last_sent_at
                .is_none_or(|at| input.now - at >= window);
        if !due {
            continue;
        }
        let steward_next = steward
            .get(number)
            .filter(|action| action.0 == digest.head)
            .map(|action| action.1.as_str());
        let tracked_key = key(repo, *number);
        let tracked = state.prs.get_mut(&tracked_key).expect("tracked PR");
        let owner = dwell_owner(input, tracked, node.as_ref());
        let mut dwell_delivery = match lock_dwell(input, tracked) {
            Ok(delivery) => delivery,
            Err(error) => {
                repo_pass.errors.push(error);
                continue;
            }
        };
        deliver_pending(
            input,
            state,
            &tracked_key,
            &digest,
            steward_next,
            owner.as_ref(),
            dwell_delivery.as_mut(),
            repo_pass,
            log,
        )?;
    }
    Ok(())
}

fn dwell_owner(
    input: &PassInput<'_>,
    tracked: &Tracked,
    node: Option<&Value>,
) -> Option<OwnerRecord> {
    let local = tracked
        .owner
        .as_ref()
        .filter(|owner| owner.source != owner_registry::Source::BodyMarker);
    let same_repo_body = node
        .filter(|node| {
            node.pointer("/headRepository/nameWithOwner")
                .and_then(Value::as_str)
                .is_some_and(|repo| repo.eq_ignore_ascii_case(&tracked.repo))
        })
        .and_then(|node| node.get("body"))
        .and_then(Value::as_str);
    let marker = same_repo_body
        .and_then(|body| owner_registry::parse_marker(&tracked.repo, tracked.pr, body));
    match marker {
        Some(mut marker) => {
            check_marker_socket(&mut marker, input.config);
            Some(owner_registry::reconcile_marker(
                local.cloned(),
                marker,
                input.now,
            ))
        }
        None => local.cloned(),
    }
}

fn lock_dwell(
    input: &PassInput<'_>,
    tracked: &mut Tracked,
) -> Result<Option<DwellDelivery>, String> {
    let has_overdue = tracked
        .pending
        .iter()
        .any(|event| matches!(event, RelayEvent::Overdue { .. }));
    // Lock before either batch: a mixed delivery must keep its comment slot
    // available until both transport outcomes are known.
    if has_overdue && input.mode == Mode::Send {
        let delivery = DwellDelivery::lock(input.state_dir, &tracked.repo)
            .map_err(|error| format!("dwell delivery lock: {error}"))?;
        tracked.pending.retain(|event| {
            event
                .dwell_delivery_key(&tracked.repo, tracked.pr)
                .is_none_or(|key| !delivery.has_attempt(&key))
        });
        Ok(Some(delivery))
    } else {
        Ok(None)
    }
}

#[allow(clippy::too_many_arguments)]
fn deliver_pending(
    input: &PassInput<'_>,
    state: &mut RelayState,
    tracked_key: &str,
    digest: &PrDigest,
    steward_next: Option<&str>,
    dwell_owner: Option<&OwnerRecord>,
    mut dwell_delivery: Option<&mut DwellDelivery>,
    repo_pass: &mut RepoPass,
    log: &mut Vec<Value>,
) -> Result<(), String> {
    let mut comments = Vec::new();
    for dwell in [false, true] {
        let tracked = &state.prs[tracked_key];
        let events: Vec<_> = tracked
            .pending
            .iter()
            .filter(|event| matches!(event, RelayEvent::Overdue { .. }) == dwell)
            .cloned()
            .collect();
        if events.is_empty() {
            continue;
        }
        let owner = if dwell {
            dwell_owner
        } else {
            tracked.owner.as_ref()
        };
        let (record, needs_comment) = deliver(
            input,
            &mut state.routes,
            tracked,
            digest,
            steward_next,
            owner,
            events,
            dwell_delivery.as_deref_mut(),
        );
        if needs_comment && input.config.comment_fallback {
            comments.push(record);
        } else {
            record_delivery(input, state, tracked_key, digest, record, repo_pass, log)?;
        }
    }
    if !comments.is_empty() {
        let tracked = &state.prs[tracked_key];
        let owner = if comments
            .iter()
            .flat_map(|record| &record.events)
            .any(|event| matches!(event, RelayEvent::Overdue { .. }))
        {
            dwell_owner
        } else {
            tracked.owner.as_ref()
        };
        let mut record = delivery_record(
            input,
            tracked,
            digest,
            steward_next,
            owner,
            comments
                .iter()
                .flat_map(|record| record.events.clone())
                .collect(),
        );
        record.attempts = comments
            .into_iter()
            .flat_map(|record| record.attempts)
            .collect();
        let dwell_keys = dwell_keys(&record);
        deliver_comment(
            input,
            tracked,
            digest,
            &mut record,
            dwell_delivery,
            &dwell_keys,
        );
        record_delivery(input, state, tracked_key, digest, record, repo_pass, log)?;
    }
    Ok(())
}

fn record_delivery(
    input: &PassInput<'_>,
    state: &mut RelayState,
    tracked_key: &str,
    digest: &PrDigest,
    mut record: DeliveryRecord,
    repo_pass: &mut RepoPass,
    log: &mut Vec<Value>,
) -> Result<(), String> {
    finish_delivery(
        input,
        state.prs.get_mut(tracked_key).expect("tracked PR"),
        digest,
        &mut record,
    );
    if record.delivered {
        repo_pass.deliveries += 1;
    } else {
        repo_pass.undelivered += 1;
    }
    let value = serde_json::to_value(&record).unwrap_or(Value::Null);
    match input.persist {
        Some(persist) => persist(state, &value)?,
        None => log.push(value),
    }
    Ok(())
}

fn finish_delivery(
    input: &PassInput<'_>,
    tracked: &mut Tracked,
    digest: &PrDigest,
    record: &mut DeliveryRecord,
) {
    for (dwell, failures) in [
        (false, &mut tracked.failed_deliveries),
        (true, &mut tracked.dwell_failed_deliveries),
    ] {
        if !record
            .events
            .iter()
            .any(|event| matches!(event, RelayEvent::Overdue { .. }) == dwell)
        {
            continue;
        }
        if !record.delivered && record.refused.is_none() {
            *failures += 1;
            tracked.last_sent_at = Some(input.now);
            if *failures >= MAX_FAILED_DELIVERIES {
                record.refused = Some(format!(
                    "undeliverable after {MAX_FAILED_DELIVERIES} attempts; dropped"
                ));
            }
        }
        if record.delivered || record.refused.is_some() {
            *failures = 0;
        }
    }
    if record.delivered || record.refused.is_some() {
        tracked.sent.extend(record.keys.iter().cloned());
        tracked
            .pending
            .retain(|event| !record.keys.contains(&event.key(&tracked.repo, tracked.pr)));
        tracked.last_sent_at = Some(input.now);
        if record.tier == "comment" && input.mode == Mode::Send {
            tracked.commented_heads.insert(digest.head.clone());
        }
        if record.delivered && input.mode == Mode::Send {
            tracked.awaiting.push(Awaiting {
                delivered_at: input.now,
                head: digest.head.clone(),
                last_comment_at: digest.last_comment_at.clone(),
                keys: record.keys.clone(),
            });
        }
        if digest.terminal() {
            tracked.done_at = Some(input.now);
        }
    }
}

/// Whether this pass saw the event that made the pull request ready: its
/// approval at the current head, or its required checks turning green, while
/// it is open, approved at that head, green, and not in the merge queue.
pub(crate) fn became_ready(events: &[RelayEvent], digest: &PrDigest) -> bool {
    let ready = digest.state == "OPEN"
        && !digest.in_queue
        && digest.checks == super::Checks::Success
        && digest.verdict.as_deref() == Some("APPROVE");
    ready
        && events.iter().any(|event| match event {
            RelayEvent::Verdict { verdict, head } => verdict == "APPROVE" && *head == digest.head,
            RelayEvent::RequiredCheck { result, head, .. } => {
                result == "green" && *head == digest.head
            }
            _ => false,
        })
}

fn infer_actions(
    tracked: &mut Tracked,
    digest: &PrDigest,
    now: DateTime<Utc>,
    log: &mut Vec<Value>,
) {
    let mut still = Vec::new();
    for awaiting in tracked.awaiting.drain(..) {
        let action = if digest.state == "MERGED" {
            Some("merged")
        } else if digest.state == "CLOSED" {
            Some("closed")
        } else if !digest.head.is_empty() && digest.head != awaiting.head {
            Some("push")
        } else if later(
            digest.last_comment_at.as_deref(),
            awaiting.last_comment_at.as_deref(),
        ) {
            Some("comment")
        } else if now - awaiting.delivered_at > Duration::hours(ACT_WINDOW_HOURS) {
            Some("none")
        } else {
            None
        };
        let Some(action) = action else {
            still.push(awaiting);
            continue;
        };
        let record = ActedRecord {
            kind: "acted".to_owned(),
            repo: tracked.repo.clone(),
            pr: tracked.pr,
            delivered_at: awaiting.delivered_at,
            acted_at: (action != "none").then_some(now),
            action: action.to_owned(),
            outcome: format!(
                "state={} merge={} checks={:?} head={}",
                digest.state,
                digest.merge,
                digest.checks,
                digest.short_head()
            ),
            keys: awaiting.keys,
        };
        log.push(serde_json::to_value(&record).unwrap_or(Value::Null));
    }
    tracked.awaiting = still;
}

/// The addresses to try, in order, with the tier each one is.
pub(crate) fn chain(
    config: &RelayConfig,
    repo: &str,
    owner: Option<&OwnerRecord>,
) -> Vec<(&'static str, Address)> {
    let mut out = Vec::new();
    if let Some(owner) = owner.filter(|o| !o.released)
        && let Some(surface) = &owner.surface
    {
        out.push((
            "owner",
            Address {
                host: owner.host.clone(),
                surface: surface.clone(),
                socket: owner.cmux_socket.clone(),
            },
        ));
    }
    let fallbacks = config.fallbacks(repo);
    if let Some(lead) = fallbacks.lead {
        out.push(("lead", lead));
    }
    if let Some(lane) = fallbacks.repair_lane {
        out.push(("repair_lane", lane));
    }
    out
}

fn delivery_record(
    input: &PassInput<'_>,
    tracked: &Tracked,
    digest: &PrDigest,
    steward_next: Option<&str>,
    owner: Option<&OwnerRecord>,
    events: Vec<RelayEvent>,
) -> DeliveryRecord {
    let repo = tracked.repo.as_str();
    let pr = tracked.pr;
    let keys: Vec<String> = events.iter().map(|e| e.key(repo, pr)).collect();
    let mut message = render_message(repo, pr, digest, &events, steward_next);
    if owner.is_none() {
        let _ = write!(
            message,
            " (No owner is registered for this pull request; the owning \
             session runs `shipyard owner register --pr {pr} --repo {repo}`.)"
        );
    }
    DeliveryRecord {
        kind: "delivery".to_owned(),
        at: input.now,
        mode: input.mode.as_str().to_owned(),
        repo: repo.to_owned(),
        pr,
        head: digest.head.clone(),
        events,
        keys,
        tier: "none".to_owned(),
        transport: None,
        delivered: false,
        attempts: Vec::new(),
        refused: None,
        message,
    }
}

fn dwell_keys(record: &DeliveryRecord) -> Vec<String> {
    record
        .events
        .iter()
        .filter_map(|event| event.dwell_delivery_key(&record.repo, record.pr))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Resolve transport separately for each owner authorization. Only the
/// exhausted batches may be combined, and only by the comment sender.
#[allow(clippy::too_many_arguments)]
fn deliver(
    input: &PassInput<'_>,
    routes: &mut Routes,
    tracked: &Tracked,
    digest: &PrDigest,
    steward_next: Option<&str>,
    owner: Option<&OwnerRecord>,
    events: Vec<RelayEvent>,
    dwell_delivery: Option<&mut DwellDelivery>,
) -> (DeliveryRecord, bool) {
    let mut record = delivery_record(input, tracked, digest, steward_next, owner, events);
    if super::refuses_verdict_text(&record.message) {
        record.refused = Some("message contains verdict text; never sent".to_owned());
        return (record, false);
    }
    let chain = chain(input.config, &tracked.repo, owner);
    if input.mode == Mode::Shadow {
        match chain.first() {
            Some((tier, address)) => {
                (*tier).clone_into(&mut record.tier);
                record.transport = Some(format!("shadow {}/{}", address.host, address.surface));
            }
            None if input.config.comment_fallback => {
                "comment".clone_into(&mut record.tier);
                record.transport = Some("shadow pr comment".to_owned());
            }
            None => {}
        }
        record.delivered = record.transport.is_some();
        return (record, false);
    }
    let dwell_keys = dwell_keys(&record);
    let mut dwell_delivery = dwell_delivery.filter(|_| !dwell_keys.is_empty());
    if deliver_cmux(
        input,
        routes,
        &chain,
        &mut record,
        &mut dwell_delivery,
        &dwell_keys,
    ) {
        return (record, false);
    }
    (record, true)
}

fn deliver_cmux(
    input: &PassInput<'_>,
    routes: &mut Routes,
    chain: &[(&str, Address)],
    record: &mut DeliveryRecord,
    dwell_delivery: &mut Option<&mut DwellDelivery>,
    dwell_keys: &[String],
) -> bool {
    for (tier, address) in chain {
        let mut reserved = false;
        let mut reserve_failed = false;
        let result = if let Some(delivery) = dwell_delivery {
            super::transport::send_before(
                input.runner,
                input.config,
                input.local_host,
                address,
                &record.message,
                routes,
                SendGuard {
                    deadline: None,
                    before_send: &mut || {
                        delivery
                            .update(dwell_keys, Some(DeliveryDisposition::Attempted))
                            .map_err(|error| {
                                reserve_failed = true;
                                error.to_string()
                            })?;
                        reserved = true;
                        Ok(())
                    },
                },
            )
        } else {
            super::transport::send(
                input.runner,
                input.config,
                input.local_host,
                address,
                &record.message,
                routes,
            )
        };
        match result {
            Ok(transport) => {
                (*tier).clone_into(&mut record.tier);
                record.transport = Some(transport);
                record.delivered = true;
                mark_dwell_delivered(dwell_delivery.as_deref_mut(), dwell_keys, record);
                return true;
            }
            Err(error) => {
                let no_launch = matches!(error.as_str(), DEADLINE_SPENT | SEND_NOT_LAUNCHED);
                record.attempts.push(format!("{tier}: {error}"));
                if reserve_failed {
                    return true;
                }
                if reserved {
                    if !no_launch {
                        record.refused = Some("delivery outcome unknown".to_owned());
                        return true;
                    }
                    if let Some(delivery) = dwell_delivery
                        && let Err(error) = delivery.update(dwell_keys, None)
                    {
                        record
                            .attempts
                            .push(format!("dwell delivery receipt: {error}"));
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn deliver_comment(
    input: &PassInput<'_>,
    tracked: &Tracked,
    digest: &PrDigest,
    record: &mut DeliveryRecord,
    dwell_delivery: Option<&mut DwellDelivery>,
    dwell_keys: &[String],
) {
    // A merged fallback can contain ordinary events only when the dwell
    // transport already delivered; do not reserve an empty dwell receipt.
    let mut dwell_delivery = dwell_delivery.filter(|_| !dwell_keys.is_empty());
    if super::refuses_verdict_text(&record.message) {
        record.refused = Some("message contains verdict text; never sent".to_owned());
        return;
    }
    if input.config.comment_fallback
        && !digest.node_id.is_empty()
        && tracked.commented_heads.contains(&digest.head)
    {
        // One fallback comment per head; past that, drop rather than spam.
        record.refused = Some(
            "no session reachable and this head already has a relay comment; dropped".to_owned(),
        );
        return;
    }
    if input.config.comment_fallback && !digest.node_id.is_empty() {
        let body = format!(
            "{}\n\n(Relayed as a comment: the owning session could not be reached over cmux.)",
            record.message
        );
        let args = vec![
            "api".to_owned(),
            "graphql".to_owned(),
            "-f".to_owned(),
            format!("query={ADD_COMMENT_MUTATION}"),
            "-f".to_owned(),
            format!("id={}", digest.node_id),
            "-f".to_owned(),
            format!("body={body}"),
        ];
        if let Some(delivery) = &mut dwell_delivery
            && let Err(error) = delivery.update(dwell_keys, Some(DeliveryDisposition::Attempted))
        {
            record
                .attempts
                .push(format!("dwell delivery receipt: {error}"));
            return;
        }
        match (input.gh)(&args) {
            Ok(_) => {
                "comment".clone_into(&mut record.tier);
                record.transport = Some("pr comment".to_owned());
                record.delivered = true;
                mark_dwell_delivered(dwell_delivery.as_deref_mut(), dwell_keys, record);
            }
            Err(error) => {
                record.attempts.push(format!("comment: {error}"));
                if dwell_delivery.is_some() {
                    record.refused = Some("delivery outcome unknown".to_owned());
                }
            }
        }
    }
}

fn mark_dwell_delivered(
    delivery: Option<&mut DwellDelivery>,
    keys: &[String],
    record: &mut DeliveryRecord,
) {
    if let Some(delivery) = delivery
        && let Err(error) = delivery.update(keys, Some(DeliveryDisposition::Delivered))
    {
        record
            .attempts
            .push(format!("dwell delivery receipt: {error}"));
    }
}

/// Whether two event keys differ only in their trailing sequence number.
fn same_fact_ignoring_seq(sent: &str, candidate: &str) -> bool {
    match (sent.rsplit_once(':'), candidate.rsplit_once(':')) {
        (Some((a, _)), Some((b, _))) => a == b,
        _ => false,
    }
}
