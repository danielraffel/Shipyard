use super::{
    GitHubActions, MutationApplyContext, ObservedPr, Path, RepoObservation, StewardDecision,
    StewardLedger, StewardPolicy, Value, acquire_pr_mutation_guard, attempt_key, attempts_for,
    check_attempt_key, classify_pr, enqueue_requirements_pending, gh_json, merge_queue_snapshot,
    parse_run, pull_request_with_required_checks,
    queue_priority_recovery::{
        QueueRecoveryEvidence, final_mutable_authority_matches, receipt_key, recovery_evidence,
    },
    record_audit, save_ledger,
    terminal_handoff::{
        mark_success_continuation_applied, persist_success_continuation,
        resolve_success_continuation,
    },
};
use crate::transient_interruption::{
    InterruptionJob, clamp_rerun_budget, classify_jobs, job_from_api, mark_from_annotations,
};

#[cfg(test)]
pub(super) fn mutate_pr(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    policy: &StewardPolicy,
    decision: &StewardDecision,
    ledger: &mut StewardLedger,
) -> (Option<String>, Option<String>) {
    mutate_pr_with_recovery(context, pr, policy, decision, ledger, false)
}

#[allow(clippy::too_many_lines)]
pub(super) fn mutate_pr_with_recovery(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    policy: &StewardPolicy,
    decision: &StewardDecision,
    ledger: &mut StewardLedger,
    recover_hosted_setup_eviction_priority: bool,
) -> (Option<String>, Option<String>) {
    if !matches!(
        decision,
        StewardDecision::ArmMergeQueue | StewardDecision::RerunTransient { .. }
    ) {
        return (None, None);
    }
    // The solo gate reserves admission for a ready head and keeps a
    // waiting solo head out of the ordinary path.
    if matches!(decision, StewardDecision::ArmMergeQueue)
        && let Some(token) = super::solo_entry::admission_hold(
            context.solo_entry,
            context.base_poison,
            pr.fact.number,
        )
    {
        return (Some(token), None);
    }
    let solo_admission = context
        .solo_entry
        .and_then(super::solo_entry::Gate::admitted_solo)
        == Some(pr.fact.number);
    // A head removed from the queue for a defect is not put back until it
    // changes. Checked on the census head before any read, and again on the
    // live head below. See `defect_fix_removals`.
    if matches!(decision, StewardDecision::ArmMergeQueue)
        && let Some(token) = defect_fix_block(context, pr, ledger)
    {
        return (Some(token), None);
    }
    // Cheap, fail-open-to-the-full-path pre-filter: an arm candidate whose
    // census head has no exact-head approval is refused here, before the
    // merge-queue snapshot and the full PR/check re-read. Only a definitive
    // "not approved" short-circuits; any read error falls through, and
    // `enqueue_pull_request_with_recovery` re-evaluates the gate on the live
    // head, so a moved head or a late HOLD is still refused fail-closed.
    if matches!(decision, StewardDecision::ArmMergeQueue)
        && let Ok((gate, _, queue)) = read_head_gate_with_queue_state(context, pr, ledger)
    {
        if solo_admission
            && let Some(live) = queue.pointer("/data/repository/pullRequest")
            && live.get("isInMergeQueue") == Some(&Value::Bool(false))
            && let Some(head) = live.get("headRefOid").and_then(Value::as_str)
        {
            if head != pr.fact.head_sha {
                return (Some("solo_entry_waiting:head_moved".to_owned()), None);
            }
            if !gate_admits(&gate, pr, policy) {
                return (Some("solo_entry_waiting:not_ready".to_owned()), None);
            }
        }
        if !gate_admits(&gate, pr, policy) {
            return (
                Some("waiting_head_approval".to_owned()),
                Some(gate_refusal(&gate, pr, policy)),
            );
        }
    }
    let queue_positions = match merge_queue_snapshot(
        context.actions,
        &context.observation.repo,
        &context.observation.base,
    ) {
        Ok((enabled, positions, _, _)) if enabled == policy.merge_queue => positions,
        Ok(_) => {
            return (
                Some("skipped_after_queue_capability_change".to_owned()),
                None,
            );
        }
        Err(error) => return (None, Some(error)),
    };
    if matches!(decision, StewardDecision::ArmMergeQueue)
        && let Some(solo) = context
            .solo_entry
            .and_then(|gate| gate.queued_solo(pr.fact.number, &queue_positions))
        && !super::solo_entry::poison_fix_exempt(context.base_poison, pr.fact.number)
    {
        return (Some(format!("held_solo_entry:#{solo}")), None);
    }
    let live_pr = match pull_request_with_required_checks(
        context.actions,
        &context.observation.repo,
        pr.fact.number,
        &context.observation.base,
        &queue_positions,
        &policy.required_checks,
    ) {
        Ok(Some(live_pr)) => live_pr,
        Ok(None) => return (Some("skipped_after_live_revalidation".to_owned()), None),
        Err(error) => return (None, Some(error)),
    };
    let attempts = attempts_for(ledger, &context.observation.repo, &live_pr.fact);
    let live_decision = classify_pr(&live_pr.fact, policy, &attempts);
    if solo_admission && live_pr.fact.queue_position.is_none() {
        if live_pr.fact.head_sha != pr.fact.head_sha {
            return (Some("solo_entry_waiting:head_moved".to_owned()), None);
        }
        if live_decision != *decision {
            return (Some("solo_entry_waiting:not_ready".to_owned()), None);
        }
    }
    if live_decision != *decision {
        return (Some("skipped_after_live_revalidation".to_owned()), None);
    }
    let pr = &live_pr;
    if matches!(decision, StewardDecision::ArmMergeQueue)
        && let Some(refused) = defect_fix_refusal_live(context, pr, ledger)
    {
        return refused;
    }
    // A HOLD on another open pull request must not reach the base through
    // this one: refuse a head that carries its unapproved commits.
    if matches!(decision, StewardDecision::ArmMergeQueue)
        && let Some((token, detail)) =
            super::carried_commits::admission_refusal(context, pr, ledger)
    {
        return (Some(token), Some(detail));
    }
    // A base that requires a code-owner review refuses this head until an
    // owner approves it: wait, without asking GitHub (or recording a
    // mutation) for a refusal that is certain.
    if matches!(decision, StewardDecision::ArmMergeQueue)
        && let Some(waiting) = super::code_owner_wait::admission_wait(context, pr, ledger)
    {
        return (Some(waiting), None);
    }
    match decision {
        StewardDecision::ArmMergeQueue if policy.server_enforced_exact_head_merge() => {
            super::exact_head_merge::merge_exact_head(context, pr, policy, ledger)
        }
        StewardDecision::ArmMergeQueue => enqueue_pull_request_with_recovery(
            context,
            pr,
            policy,
            ledger,
            recover_hosted_setup_eviction_priority,
        ),
        StewardDecision::RerunTransient { run_ids } => {
            mutate_transient_reruns(context, pr, policy, run_ids, ledger)
        }
        _ => (None, None),
    }
}

/// The live-head check: a `defect-fix` removal of this head, or, for as long
/// as a removal ledger source is unreadable, a head that left the queue after
/// the last good read (one queue-state read). The hold has no time limit: it
/// lasts while the error does.
pub(super) fn defect_fix_refusal_live(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    ledger: &StewardLedger,
) -> Option<(Option<String>, Option<String>)> {
    if let Some(token) = defect_fix_block(context, pr, ledger) {
        return Some((Some(token), None));
    }
    let reading = context
        .defect_fix
        .filter(|reading| reading.error.is_some())?;
    match super::native_arm::read_queue_state(
        context.actions,
        &context.observation.repo,
        pr.fact.number,
    ) {
        Ok(queue)
            if super::defect_fix_removals::unjudgeable(reading, &queue, &pr.fact.head_sha) =>
        {
            Some((Some("defect_fix_ledger_unjudged".to_owned()), None))
        }
        Ok(_) => None,
        Err(error) => Some((
            Some("defect_fix_ledger_unjudged".to_owned()),
            Some(format!(
                "queue state unreadable while the removal ledger is unread: {error}"
            )),
        )),
    }
}

/// The admission refusal for a removal or unresolved intent at the PR's exact head.
fn defect_fix_block(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    ledger: &StewardLedger,
) -> Option<String> {
    let reading = context.defect_fix?;
    reading
        .refusal(
            &context.observation.repo,
            pr.fact.number,
            &pr.fact.head_sha,
            ledger,
        )
        .map(|(token, _)| token)
}

/// Read the exact-head approval gate for `pr`'s census head: reviewer policy,
/// live merge-queue observation, then the review/comment evaluation. Errors
/// carry the full operator-facing message.
fn read_head_gate(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    ledger: &StewardLedger,
) -> Result<(crate::head_approval::HeadGate, Vec<String>), String> {
    read_head_gate_with_queue_state(context, pr, ledger)
        .map(|(gate, events, _queue)| (gate, events))
}

/// [`read_head_gate`], also returning the live queue-state response it read
/// (`PR_QUEUE_STATE_QUERY`), so a caller can bind a mutation to the same
/// observation the gate was evaluated against.
pub(super) fn read_head_gate_with_queue_state(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    ledger: &StewardLedger,
) -> Result<(crate::head_approval::HeadGate, Vec<String>, Value), String> {
    let (gate, events, queue, blocker, hold) =
        read_head_gate_for(context.actions, context.observation, pr, ledger)?;
    context.approval_blockers.borrow_mut().insert(
        pr.fact.number,
        super::blocked_on::GateRecord::new(
            pr.fact.number,
            &pr.fact.head_sha,
            blocker,
            &queue,
            context.ejection_guards.infra_only_retry,
        )
        .with_hold(hold),
    );
    Ok((gate, events, queue))
}

type HeadGateEvaluation = (
    crate::head_approval::HeadGate,
    Vec<String>,
    Value,
    Option<crate::head_approval::ApprovalBlocker>,
    Option<crate::head_approval::HoldEvidence>,
);

/// [`read_head_gate_with_queue_state`] from read-only inputs, so an audit
/// (dry-run) pass can judge a head without mutation control.
pub(super) fn read_head_gate_for(
    actions: &GitHubActions,
    observation: &RepoObservation,
    pr: &ObservedPr,
    ledger: &StewardLedger,
) -> Result<HeadGateEvaluation, String> {
    let approval_policy = read_approval_policy(actions, observation)?;
    let queue = read_pr_queue_state(actions, observation, pr.fact.number)?;
    let (gate, events, blocker, hold) = evaluate_head_gate_diagnosed(
        actions,
        observation,
        pr,
        &pr.fact.head_sha,
        &approval_policy,
        &queue,
        ledger,
    )?;
    Ok((gate, events, queue, blocker, hold))
}

/// The base's reviewer policy, read strictly: an absent or unreadable config
/// is an error, never "approval not required".
fn read_approval_policy(
    actions: &GitHubActions,
    observation: &RepoObservation,
) -> Result<crate::head_approval::ApprovalPolicy, String> {
    let run_gh = |argv: &[String]| actions.run_gh(argv).map_err(|error| error.to_string());
    crate::head_approval::read_policy_required(&run_gh, &observation.repo, &observation.base)
        .map_err(|error| format!("head approval policy unreadable: {error}"))
}

/// The live `PR_QUEUE_STATE_QUERY` response for pull request `number`.
pub(super) fn read_pr_queue_state(
    actions: &GitHubActions,
    observation: &RepoObservation,
    number: u64,
) -> Result<Value, String> {
    let (owner, name) = observation
        .repo
        .split_once('/')
        .ok_or_else(|| "invalid repository slug".to_owned())?;
    let raw = actions
        .run_gh(&[
            "api".to_owned(),
            "graphql".to_owned(),
            "-f".to_owned(),
            format!("query={}", crate::pr_queue_state::PR_QUEUE_STATE_QUERY),
            "-F".to_owned(),
            format!("owner={owner}"),
            "-F".to_owned(),
            format!("name={name}"),
            "-F".to_owned(),
            format!("number={number}"),
        ])
        .map_err(|error| format!("merge-queue observation unreadable: {error}"))?;
    let mut queue = serde_json::from_str::<Value>(&raw)
        .map_err(|error| format!("merge-queue observation unreadable: {error}"))?;
    crate::pr_queue_state::attach_push_activity(&mut queue, &observation.repo, |path| {
        actions
            .run_gh(&["api".to_owned(), path.to_owned()])
            .map_err(|error| error.to_string())
    });
    Ok(queue)
}

/// [`read_pr_queue_state`], refusing a 200 answer that carries no pull
/// request: GraphQL `errors`, or `pullRequest: null`. That is an unread
/// state, never a moved or unqueued head, so a caller that would act on the
/// head's absence (the unapproved-admission sweep) must not see it as one.
pub(super) fn read_pr_queue_state_strict(
    actions: &GitHubActions,
    observation: &RepoObservation,
    number: u64,
) -> Result<Value, String> {
    let queue = read_pr_queue_state(actions, observation, number)?;
    if let Some(errors) = queue.get("errors").filter(|errors| !errors.is_null()) {
        return Err(format!("merge-queue observation unreadable: {errors}"));
    }
    if !queue
        .pointer("/data/repository/pullRequest")
        .is_some_and(Value::is_object)
    {
        return Err("merge-queue observation unreadable: no pull request in the answer".to_owned());
    }
    Ok(queue)
}

/// Evaluate `head` of `pr` against `approval_policy` and the live `queue`
/// state. Queue removals of `head` the steward made itself are not counted
/// toward [`crate::head_approval::EJECTION_CAP`]: withdrawing an entry it
/// could not judge says nothing against the head.
pub(super) fn evaluate_head_gate(
    actions: &GitHubActions,
    observation: &RepoObservation,
    pr: &ObservedPr,
    head: &str,
    approval_policy: &crate::head_approval::ApprovalPolicy,
    queue: &Value,
    ledger: &StewardLedger,
) -> Result<(crate::head_approval::HeadGate, Vec<String>), String> {
    evaluate_head_gate_diagnosed(
        actions,
        observation,
        pr,
        head,
        approval_policy,
        queue,
        ledger,
    )
    .map(|(gate, events, _, _)| (gate, events))
}

/// [`evaluate_head_gate`], also naming why a refused head is refused.
fn evaluate_head_gate_diagnosed(
    actions: &GitHubActions,
    observation: &RepoObservation,
    pr: &ObservedPr,
    head: &str,
    approval_policy: &crate::head_approval::ApprovalPolicy,
    queue: &Value,
    ledger: &StewardLedger,
) -> Result<crate::head_approval::GateEvaluation, String> {
    let run_gh = |argv: &[String]| actions.run_gh(argv).map_err(|error| error.to_string());
    evaluate_head_gate_with(
        &run_gh,
        observation,
        pr,
        head,
        approval_policy,
        queue,
        ledger,
    )
}

/// [`evaluate_head_gate_diagnosed`] over any `gh` runner.
pub(super) fn evaluate_head_gate_with(
    run_gh: crate::head_approval::RunGh<'_>,
    observation: &RepoObservation,
    pr: &ObservedPr,
    head: &str,
    approval_policy: &crate::head_approval::ApprovalPolicy,
    queue: &Value,
    ledger: &StewardLedger,
) -> Result<crate::head_approval::GateEvaluation, String> {
    let recorded = super::unapproved_admission::steward_removal_times(
        ledger,
        &observation.repo,
        pr.fact.number,
        head,
    );
    let queue = &super::unapproved_admission::without_steward_removals(queue, head, &recorded);
    // Ejections the red base caused do not count once the base is green.
    let queue = &super::red_base_ejections::excused_queue(
        ledger,
        &observation.repo,
        &observation.base,
        pr.fact.number,
        head,
        queue,
    );
    crate::head_approval::evaluate_with_hold_evidence(
        run_gh,
        &observation.repo,
        pr.fact.number,
        head,
        approval_policy,
        queue,
        pr.fact.author.as_deref(),
    )
    .and_then(|outcome| {
        super::held_ledger::apply(ledger, &observation.repo, pr.fact.number, head, outcome)
    })
    .map_err(|error| format!("head approval unreadable: {error}"))
}

/// The gate read a report makes: the same evaluation as admission, but the
/// policy is marked `dry_run`, so a carried approval is judged and never
/// appended to the carry log (`carries.jsonl` records only carries a landing
/// accepted). Returns the gate, the queue state it read, and the diagnosis.
pub(super) fn read_head_gate_for_report(
    actions: &GitHubActions,
    observation: &RepoObservation,
    pr: &ObservedPr,
    ledger: &StewardLedger,
) -> Result<
    (
        crate::head_approval::HeadGate,
        Value,
        Option<crate::head_approval::ApprovalBlocker>,
        Option<crate::head_approval::HoldEvidence>,
    ),
    String,
> {
    read_report_gate(actions, observation, pr, ledger, false)
}

pub(super) fn read_report_gate(
    actions: &GitHubActions,
    observation: &RepoObservation,
    pr: &ObservedPr,
    ledger: &StewardLedger,
    inspect_optional_review: bool,
) -> Result<
    (
        crate::head_approval::HeadGate,
        Value,
        Option<crate::head_approval::ApprovalBlocker>,
        Option<crate::head_approval::HoldEvidence>,
    ),
    String,
> {
    let mut approval_policy = read_approval_policy(actions, observation)?;
    if inspect_optional_review && !approval_policy.required {
        approval_policy.required = true;
        approval_policy.any_reviewer_but_author = true;
        approval_policy.inspect_optional_review = true;
    }
    let queue = read_pr_queue_state(actions, observation, pr.fact.number)?;
    let run_gh = |argv: &[String]| actions.run_gh(argv).map_err(|error| error.to_string());
    let (gate, blocker, hold) =
        report_gate_with(&run_gh, observation, pr, &approval_policy, &queue, ledger)?;
    Ok((gate, queue, blocker, hold))
}

/// [`read_head_gate_for_report`]'s evaluation over any `gh` runner.
pub(super) fn report_gate_with(
    run_gh: crate::head_approval::RunGh<'_>,
    observation: &RepoObservation,
    pr: &ObservedPr,
    approval_policy: &crate::head_approval::ApprovalPolicy,
    queue: &Value,
    ledger: &StewardLedger,
) -> Result<
    (
        crate::head_approval::HeadGate,
        Option<crate::head_approval::ApprovalBlocker>,
        Option<crate::head_approval::HoldEvidence>,
    ),
    String,
> {
    let mut report_policy = approval_policy.clone();
    report_policy.dry_run = true;
    evaluate_head_gate_with(
        run_gh,
        observation,
        pr,
        &pr.fact.head_sha,
        &report_policy,
        queue,
        ledger,
    )
    .map(|(gate, _events, blocker, hold)| (gate, blocker, hold))
}

#[cfg(all(test, unix))]
pub(super) fn enqueue_pull_request(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    policy: &StewardPolicy,
    ledger: &mut StewardLedger,
) -> (Option<String>, Option<String>) {
    enqueue_pull_request_with_recovery(context, pr, policy, ledger, false)
}

fn enqueue_pull_request_with_recovery(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    policy: &StewardPolicy,
    ledger: &mut StewardLedger,
    recover_hosted_setup_eviction_priority: bool,
) -> (Option<String>, Option<String>) {
    // While the merge groups show the base poisoned, only a named fix is
    // admitted; see `base_poison`. The fix still passes every gate below.
    let admission = super::base_poison::admission(context.base_poison, pr.fact.number);
    if matches!(admission, super::base_poison::Admission::Hold { .. }) {
        return (admission.token(), None);
    }
    // Under `red_everywhere = "enforce"`, a head still in a base-level episode
    // (unchanged since it failed the way the others do) waits for the base.
    if let Some(check) = super::red_everywhere::held(
        context.ejection_guards.red_everywhere,
        ledger,
        &context.observation.repo,
        pr.fact.number,
        &pr.fact.head_sha,
    ) {
        return (Some(format!("held_red_everywhere:{check}")), None);
    }
    let fast_track_jump = matches!(
        admission,
        super::base_poison::Admission::FastTrack { jump: true }
    );
    let cache = match replay_cache(context) {
        Ok(cache) => cache,
        Err(error) => return (None, Some(error)),
    };
    let mut notice = None;
    let (mutation, error) = cache.ask_with_repair(
        || {
            enqueue_admitted_pull_request(
                context,
                pr,
                policy,
                ledger,
                recover_hosted_setup_eviction_priority,
                fast_track_jump,
                &mut notice,
            )
        },
        |(_, error)| error.as_mut(),
    );
    // The solo pull request: read the queue again now that it is in, and
    // take its own entry back out when anything landed ahead of it.
    let (mutation, error) = if mutation
        .as_deref()
        .is_some_and(super::solo_entry::was_enqueued)
    {
        let (check, check_error) = super::solo_entry::verify_after_enqueue(context, pr, ledger);
        (
            match (mutation, check) {
                (Some(mutation), Some(check)) => Some(format!("{mutation},{check}")),
                (mutation, check) => mutation.or(check),
            },
            match (error, check_error) {
                (Some(error), Some(check)) => Some(format!("{error}; {check}")),
                (error, check) => error.or(check),
            },
        )
    } else {
        (mutation, error)
    };
    // A flake re-enqueue's `pending` receipt is `done` only once GitHub
    // accepted the enqueue; a deferral or refusal leaves it pending.
    super::flake_requeue::settle(
        ledger,
        Some(context.ledger_path),
        &context.observation.repo,
        pr.fact.number,
        &pr.fact.head_sha,
        mutation.as_deref(),
    );
    let mutation = match notice {
        Some(notice) => Some(super::record_hold::with_notice(mutation, notice)),
        None => mutation,
    };
    match admission.token() {
        Some(token) => (
            Some(mutation.map_or(token.clone(), |mutation| format!("{token},{mutation}"))),
            error,
        ),
        None => (mutation, error),
    }
}

fn replay_cache(
    context: &MutationApplyContext<'_>,
) -> Result<super::replay_cache::ReplayCache, String> {
    super::replay_cache::ReplayCache::new(
        &context.mutation_control.state_dir,
        &context.observation.repo,
        context.pass_deadline,
    )
}

/// Whether the exact-head gate lets this head be enqueued. An adopted bot's
/// pull request needs `Approved`; `NotRequired` is not enough for it (see
/// [`crate::merge_steward::is_adopted_bot_pull_request`]).
fn gate_admits(
    gate: &crate::head_approval::HeadGate,
    pr: &ObservedPr,
    policy: &StewardPolicy,
) -> bool {
    if crate::merge_steward::is_adopted_bot_pull_request(&pr.fact, policy) {
        matches!(gate, crate::head_approval::HeadGate::Approved { .. })
    } else {
        gate.allows()
    }
}

fn gate_refusal(
    gate: &crate::head_approval::HeadGate,
    pr: &ObservedPr,
    policy: &StewardPolicy,
) -> String {
    if gate.allows() && crate::merge_steward::is_adopted_bot_pull_request(&pr.fact, policy) {
        format!(
            "head {} is an adopted bot pull request and needs an exact-head approval; head \
             approval is not required on this base, so it was not enqueued",
            pr.fact.head_sha.get(..12).unwrap_or(&pr.fact.head_sha)
        )
    } else {
        gate.explain()
    }
}

#[allow(clippy::too_many_lines)] // The B1 approval re-read and the guarded enqueue stay together.
fn enqueue_admitted_pull_request(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    policy: &StewardPolicy,
    ledger: &mut StewardLedger,
    recover_hosted_setup_eviction_priority: bool,
    fast_track_jump: bool,
    record_notice: &mut Option<String>,
) -> (Option<String>, Option<String>) {
    if !super::solo_entry::poison_fix_exempt(context.base_poison, pr.fact.number) {
        match super::record_hold::check(
            context.actions,
            context.observation,
            pr,
            ledger,
            &context.mutation_control.global_dir,
            Some(context.ledger_path),
            chrono::Utc::now(),
        ) {
            super::record_hold::Outcome::Hold(reason) => return (Some(reason), None),
            super::record_hold::Outcome::Admit(notice) => *record_notice = notice,
        }
    }
    // B1: when the protected base requires head approval, re-read the
    // reviewer policy and the live review/comment records immediately before
    // the enqueue mutation. A stale local ship state or LGTM text is never
    // sufficient evidence.
    let run_gh = |argv: &[String]| {
        context
            .actions
            .run_gh(argv)
            .map_err(|error| error.to_string())
    };
    let mut approval_comment_id = None;
    let mut approval_app_id = None;
    let verdict_audit_events;
    {
        match read_head_gate(context, pr, ledger) {
            Ok((crate::head_approval::HeadGate::Approved { approval }, events)) => {
                verdict_audit_events = events;
                approval_comment_id = approval.comment_id();
                approval_app_id = approval.app_id();
            }
            Ok((gate, events)) if gate_admits(&gate, pr, policy) => {
                verdict_audit_events = events;
            }
            Ok((gate, _events)) => {
                return (
                    Some("waiting_head_approval".to_owned()),
                    Some(gate_refusal(&gate, pr, policy)),
                );
            }
            Err(error) => return (None, Some(error)),
        }
        match super::must_not_be_red::verdict(
            context,
            &policy.ejection_guards.must_not_be_red,
            pr,
            ledger,
            chrono::Utc::now(),
        ) {
            // Overdue is decided on the final read, which also reports it.
            Ok(
                super::must_not_be_red::Verdict::Clear
                | super::must_not_be_red::Verdict::Overdue(_),
            ) => {}
            Ok(super::must_not_be_red::Verdict::Hold(part)) => return (Some(part), None),
            Err(error) => return (None, Some(error)),
        }
        // The enqueue below goes past the `ghapp` arm guard, so the steward
        // applies the guard's deferred-tier rule itself.
        match crate::deferred_tier::deferred_tier_checks(
            &run_gh,
            &context.observation.repo,
            pr.fact.number,
            &context.observation.base,
            &pr.fact.head_sha,
        ) {
            Ok(checks) => {
                if let Some(detail) = crate::deferred_tier::explain_all(&checks) {
                    return (Some("waiting_full_test_tier".to_owned()), Some(detail));
                }
            }
            Err(error) => return (None, Some(format!("test tier unreadable: {error}"))),
        }
    }
    let recovery = if recover_hosted_setup_eviction_priority {
        recovery_evidence(context.actions, context.observation, pr, ledger).unwrap_or_else(|_| {
            record_audit(
                ledger,
                &context.observation.repo,
                &format!("pr:{}:{}", pr.fact.number, pr.fact.head_sha),
                "queue_priority_recovery_unreadable_fell_back",
            );
            None
        })
    } else {
        None
    };
    let guard = match acquire_pr_mutation_guard(
        context.mutation_control,
        context.observation,
        pr,
        if recovery.is_some() {
            "runner steward restore hosted setup eviction priority"
        } else {
            "runner steward enqueue pull request"
        },
    ) {
        Ok(guard) => guard,
        Err(error) => return (None, Some(error)),
    };
    match inspect_pull_request_stack(context, pr) {
        Ok(inspection) => {
            let message = crate::stacked_pr::ensure_unstacked(
                &context.observation.repo,
                pr.fact.number,
                &pr.fact.head_sha,
                &inspection,
            )
            .err();
            let Some(message) = message else {
                // The exact-head observation proved this is an ordinary PR.
                // Continue through the unchanged enqueue path below.
                return enqueue_unstacked_pull_request(
                    context,
                    pr,
                    policy,
                    ledger,
                    guard,
                    recovery.as_ref(),
                    Some((approval_comment_id, approval_app_id, verdict_audit_events)),
                    fast_track_jump,
                );
            };
            let audit_error = guard.finish("rejected_stacked_pull_request").err();
            (
                None,
                Some(audit_error.map_or(message.clone(), |error| {
                    format!("{message}; mutation audit also failed: {error}")
                })),
            )
        }
        Err(error) => {
            let audit_error = guard.finish("stack_inspection_failed").err();
            (
                None,
                Some(audit_error.map_or(error.clone(), |audit_error| {
                    format!("{error}; mutation audit also failed: {audit_error}")
                })),
            )
        }
    }
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)] // One guarded transaction keeps revalidation and its receipt adjacent.
fn enqueue_unstacked_pull_request(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    policy: &StewardPolicy,
    ledger: &mut StewardLedger,
    guard: crate::merge_queue_control::MergeQueueMutationGuard,
    recovery: Option<&QueueRecoveryEvidence>,
    approval_evidence: Option<(Option<u64>, Option<u64>, Vec<String>)>,
    fast_track_jump: bool,
) -> (Option<String>, Option<String>) {
    let mut guard = guard;
    let (approval_comment_id, approval_app_id, verdict_audit_events) =
        approval_evidence.unwrap_or((None, None, Vec::new()));
    if let Err(error) = guard.record_verdict_audit_events(verdict_audit_events) {
        let _ = guard.finish("verdict_evidence_persistence_failed");
        return (None, Some(error));
    }
    if let Err(error) = guard.record_approval_evidence(approval_comment_id, approval_app_id) {
        let _ = guard.finish("approval_evidence_persistence_failed");
        return (None, Some(error));
    }
    let pr = match final_enqueue_revalidation(context, pr, policy, ledger) {
        Ok(Some(pr)) => pr,
        Ok(None) => {
            return match guard.finish("skipped_after_final_live_revalidation") {
                Ok(()) => (
                    Some("skipped_after_final_live_revalidation".to_owned()),
                    None,
                ),
                Err(error) => (
                    Some("skipped_after_final_live_revalidation".to_owned()),
                    Some(format!("enqueue skip mutation audit failed: {error}")),
                ),
            };
        }
        Err(error) => {
            let audit_error = guard.finish("final_live_revalidation_failed").err();
            return (
                None,
                Some(audit_error.map_or(error.clone(), |audit_error| {
                    format!("{error}; mutation audit also failed: {audit_error}")
                })),
            );
        }
    };
    // Hosted-setup recovery deliberately re-enqueues the same head: its
    // evidence attributes the removal to infrastructure, not to the head.
    if recovery.is_none()
        && let Some(skip) = same_head_enqueue_refusal(context, &pr, ledger)
    {
        return match skip {
            Ok(outcome) => match guard.finish(&outcome) {
                Ok(()) => (Some(outcome), None),
                Err(error) => (
                    Some(outcome),
                    Some(format!("enqueue skip mutation audit failed: {error}")),
                ),
            },
            Err(error) => {
                let audit_error = guard.finish("queue_state_unreadable").err();
                (
                    None,
                    Some(audit_error.map_or(error.clone(), |audit_error| {
                        format!("{error}; mutation audit also failed: {audit_error}")
                    })),
                )
            }
        };
    }
    // The same question as before the guard, on the final live read.
    let unfinished = match super::must_not_be_red::verdict(
        context,
        &policy.ejection_guards.must_not_be_red,
        &pr,
        ledger,
        chrono::Utc::now(),
    ) {
        Ok(super::must_not_be_red::Verdict::Clear) => None,
        Ok(super::must_not_be_red::Verdict::Overdue(part)) => Some(part),
        Ok(super::must_not_be_red::Verdict::Hold(part)) => {
            let audit_error = guard.finish(&part).err();
            return (
                Some(part),
                audit_error.map(|error| format!("enqueue skip mutation audit failed: {error}")),
            );
        }
        Err(error) => {
            let audit_error = guard.finish("must_not_be_red_unreadable").err();
            return (
                None,
                Some(audit_error.map_or(error.clone(), |audit_error| {
                    format!("{error}; mutation audit also failed: {audit_error}")
                })),
            );
        }
    };
    // Two heads that change one generated path fail together in a batch;
    // a same-head retry fixes neither. Wait for the queued one to leave.
    if let Some(skip) = super::generated_paths::batch_refusal(context, &policy.ejection_guards, &pr)
    {
        return match skip {
            Ok(outcome) => match guard.finish(&outcome) {
                Ok(()) => (Some(outcome), None),
                Err(error) => (
                    Some(outcome),
                    Some(format!("enqueue skip mutation audit failed: {error}")),
                ),
            },
            Err(error) => {
                let audit_error = guard.finish("generated_paths_unreadable").err();
                (
                    None,
                    Some(audit_error.map_or(error.clone(), |audit_error| {
                        format!("{error}; mutation audit also failed: {audit_error}")
                    })),
                )
            }
        };
    }
    // The solo pull request is enqueued only into an empty queue, read again
    // under the guard just before the enqueue.
    if let Some(skip) = super::solo_entry::pre_enqueue_refusal(context, &pr) {
        return match skip {
            Ok(outcome) => match guard.finish(&outcome) {
                Ok(()) => (Some(outcome), None),
                Err(error) => (
                    Some(outcome),
                    Some(format!("enqueue skip mutation audit failed: {error}")),
                ),
            },
            Err(error) => {
                let audit_error = guard.finish("solo_entry_queue_unreadable").err();
                (
                    None,
                    Some(audit_error.map_or(error.clone(), |audit_error| {
                        format!("{error}; mutation audit also failed: {audit_error}")
                    })),
                )
            }
        };
    }
    if let Some(observed_recovery) = recovery {
        match recovery_evidence(context.actions, context.observation, &pr, ledger) {
            Ok(Some(live_recovery)) if live_recovery == *observed_recovery => {}
            Ok(_) => {
                return match guard.finish("skipped_after_final_recovery_revalidation") {
                    Ok(()) => (
                        Some("skipped_after_final_recovery_revalidation".to_owned()),
                        None,
                    ),
                    Err(error) => (
                        Some("skipped_after_final_recovery_revalidation".to_owned()),
                        Some(format!("recovery skip mutation audit failed: {error}")),
                    ),
                };
            }
            Err(error) => {
                let audit_error = guard.finish("final_recovery_revalidation_failed").err();
                return (
                    None,
                    Some(audit_error.map_or(error.clone(), |audit_error| {
                        format!("{error}; mutation audit also failed: {audit_error}")
                    })),
                );
            }
        }
        let pr = match final_enqueue_revalidation(context, &pr, policy, ledger) {
            Ok(Some(pr)) => pr,
            Ok(None) => {
                return match guard.finish("skipped_after_final_management_authority") {
                    Ok(()) => (
                        Some("skipped_after_final_management_authority".to_owned()),
                        None,
                    ),
                    Err(error) => (
                        Some("skipped_after_final_management_authority".to_owned()),
                        Some(format!("management skip mutation audit failed: {error}")),
                    ),
                };
            }
            Err(error) => {
                let audit_error = guard.finish("final_management_authority_failed").err();
                return (
                    None,
                    Some(audit_error.map_or(error.clone(), |audit_error| {
                        format!("{error}; mutation audit also failed: {audit_error}")
                    })),
                );
            }
        };
        match final_mutable_authority_matches(
            context.actions,
            context.observation,
            &pr,
            observed_recovery,
        ) {
            Ok(true) => {}
            Ok(false) => {
                return match guard.finish("skipped_after_final_mutable_authority") {
                    Ok(()) => (
                        Some("skipped_after_final_mutable_authority".to_owned()),
                        None,
                    ),
                    Err(error) => (
                        Some("skipped_after_final_mutable_authority".to_owned()),
                        Some(format!("authority skip mutation audit failed: {error}")),
                    ),
                };
            }
            Err(error) => {
                let audit_error = guard.finish("final_mutable_authority_failed").err();
                return (
                    None,
                    Some(audit_error.map_or(error.clone(), |audit_error| {
                        format!("{error}; mutation audit also failed: {audit_error}")
                    })),
                );
            }
        }
    }
    let base_check = replay_cache(context).and_then(|cache| {
        super::base_mergeability::read(
            context.actions,
            Some(&cache),
            &context.observation.repo,
            &context.observation.base,
            &pr,
        )
    });
    match base_check {
        Ok(check) => {
            if let Some(outcome) = check.deferral() {
                let finished = match check.detail() {
                    Some(detail) => guard.finish_with_reason(&outcome, &detail),
                    None => guard.finish(&outcome),
                };
                return (Some(outcome), finished.err());
            }
        }
        Err(error) => {
            let outcome = "waiting_base_mergeability";
            let audit_error = guard.finish(outcome).err();
            return (Some(outcome.to_owned()), audit_error.or(Some(error)));
        }
    }
    if let Some(recovery) = recovery {
        let key = receipt_key(recovery);
        ledger.queue_recovery_receipts.insert(
            key,
            super::QueueRecoveryReceipt {
                repo: context.observation.repo.clone(),
                base: context.observation.base.clone(),
                pr_number: pr.fact.number,
                pr_head: pr.fact.head_sha.clone(),
                base_sha: recovery.base_sha.clone(),
                merge_group_head: recovery.merge_group_head.clone(),
                removed_at: recovery.removed_at.clone(),
                run_id: recovery.run_id,
                job_id: recovery.job_id,
                attempted_at: chrono::Utc::now().to_rfc3339(),
                phase: super::QueueRecoveryPhase::Intent,
                approval_comment_id,
                performed_via_github_app_id: approval_app_id,
            },
        );
        if let Err(error) = save_ledger(context.ledger_path, ledger) {
            let message = format!(
                "could not persist queue-recovery receipt: {}",
                error.message
            );
            let audit_error = guard.finish("recovery_receipt_persistence_failed").err();
            return (
                None,
                Some(audit_error.map_or(message.clone(), |audit_error| {
                    format!("{message}; mutation audit also failed: {audit_error}")
                })),
            );
        }
        let post_receipt_pr = match final_enqueue_revalidation(context, &pr, policy, ledger) {
            Ok(Some(pr)) => pr,
            Ok(None) => {
                return match guard.finish("skipped_after_recovery_receipt_authority") {
                    Ok(()) => (
                        Some("skipped_after_recovery_receipt_authority".to_owned()),
                        None,
                    ),
                    Err(error) => (
                        Some("skipped_after_recovery_receipt_authority".to_owned()),
                        Some(format!("post-receipt skip mutation audit failed: {error}")),
                    ),
                };
            }
            Err(error) => {
                let audit_error = guard.finish("recovery_receipt_authority_failed").err();
                return (
                    None,
                    Some(audit_error.map_or(error.clone(), |audit_error| {
                        format!("{error}; mutation audit also failed: {audit_error}")
                    })),
                );
            }
        };
        match final_mutable_authority_matches(
            context.actions,
            context.observation,
            &post_receipt_pr,
            recovery,
        ) {
            Ok(true) => {}
            Ok(false) => {
                return match guard.finish("skipped_after_recovery_receipt_mutable_authority") {
                    Ok(()) => (
                        Some("skipped_after_recovery_receipt_mutable_authority".to_owned()),
                        None,
                    ),
                    Err(error) => (
                        Some("skipped_after_recovery_receipt_mutable_authority".to_owned()),
                        Some(format!("post-receipt authority audit failed: {error}")),
                    ),
                };
            }
            Err(error) => {
                let audit_error = guard
                    .finish("recovery_receipt_mutable_authority_failed")
                    .err();
                return (
                    None,
                    Some(audit_error.map_or(error.clone(), |audit_error| {
                        format!("{error}; mutation audit also failed: {audit_error}")
                    })),
                );
            }
        }
    }
    // Route metadata is advisory until a trusted wake consumer exists. Missing
    // or corrupt private route state must remain explicitly unresolved in the
    // outbox, never gain queue-mutation authority.
    let owner = super::handoff::terminal_owner_route_or_unresolved(
        &context.mutation_control.state_dir,
        &context.observation.repo,
        pr.fact.number,
        &pr.fact.head_sha,
    );
    if let Err(error) = persist_success_continuation(
        context.ledger_path,
        ledger,
        &context.observation.repo,
        &context.observation.base,
        pr.fact.number,
        &pr.fact.head_sha,
        owner,
    ) {
        let audit_error = guard.finish("continuation_persistence_failed").err();
        return (
            None,
            Some(audit_error.map_or(error.message.clone(), |audit_error| {
                format!(
                    "{}; mutation audit also failed: {audit_error}",
                    error.message
                )
            })),
        );
    }
    let jump_query = "mutation($id:ID!,$head:GitObjectID!){enqueuePullRequest(input:{pullRequestId:$id,expectedHeadOid:$head,jump:true}){mergeQueueEntry{position}}}";
    let plain_query = "mutation($id:ID!,$head:GitObjectID!){enqueuePullRequest(input:{pullRequestId:$id,expectedHeadOid:$head}){mergeQueueEntry{position}}}";
    let enqueue = |query: &str| {
        context.actions.run_gh_internal_queue_mutation(&[
            "api".to_owned(),
            "graphql".to_owned(),
            "-f".to_owned(),
            format!("query={query}"),
            "-F".to_owned(),
            format!("id={}", pr.node_id),
            "-F".to_owned(),
            format!("head={}", pr.fact.head_sha),
        ])
    };
    let mut result = enqueue(if recovery.is_some() || fast_track_jump {
        jump_query
    } else {
        plain_query
    });
    // A fast-tracked fix whose jump GitHub refuses (the jump needs a bypass
    // the token may lack) is still enqueued, at the back: losing the jump
    // must never cost the fix its admission. Only a refusal that names the
    // jump is retried; any other answer is handled as before.
    if recovery.is_none() && fast_track_jump && super::base_poison::jump_was_refused(&result) {
        record_audit(
            ledger,
            &context.observation.repo,
            &format!("pr:{}:{}", pr.fact.number, pr.fact.head_sha),
            "base_poison_jump_refused_enqueued_plain",
        );
        result = enqueue(plain_query);
    }
    // An enqueue over a named check that never finished says which.
    let enqueued = |token: &str| {
        Some(match &unfinished {
            Some(part) => format!("{token},{part}"),
            None => token.to_owned(),
        })
    };
    match result {
        Ok(raw)
            if serde_json::from_str::<Value>(&raw).is_ok_and(|value| {
                value
                    .pointer("/data/enqueuePullRequest/mergeQueueEntry")
                    .is_some_and(|entry| !entry.is_null())
                    && value.get("errors").is_none()
            }) =>
        {
            if let Err(error) = guard.finish("enqueued") {
                return (
                    enqueued("enqueued"),
                    Some(format!(
                        "enqueue succeeded but mutation audit failed: {error}"
                    )),
                );
            }
            if let Err(error) = mark_success_continuation_applied(
                context.ledger_path,
                ledger,
                &context.observation.repo,
                &context.observation.base,
                pr.fact.number,
                &pr.fact.head_sha,
            ) {
                return (
                    enqueued("enqueued"),
                    Some(format!(
                        "enqueue succeeded but terminal continuation persistence failed: {}",
                        error.message
                    )),
                );
            }
            let action = if let Some(recovery) = recovery {
                if let Some(receipt) = ledger
                    .queue_recovery_receipts
                    .get_mut(&receipt_key(recovery))
                {
                    receipt.phase = super::QueueRecoveryPhase::Accepted;
                }
                "enqueue_exact_head_jump_hosted_setup_eviction"
            } else {
                "enqueue_exact_head"
            };
            record_audit(
                ledger,
                &context.observation.repo,
                &format!("pr:{}:{}", pr.fact.number, pr.fact.head_sha),
                action,
            );
            if recovery.is_some() {
                if let Err(error) = save_ledger(context.ledger_path, ledger) {
                    return (
                        enqueued("enqueued_priority_restored"),
                        Some(format!(
                            "priority restoration succeeded but receipt persistence failed: {}",
                            error.message
                        )),
                    );
                }
                (enqueued("enqueued_priority_restored"), None)
            } else {
                (enqueued("enqueued"), None)
            }
        }
        Ok(raw) => {
            if let Some(refusal) = super::mutation_outcome::definitive_refusal(&raw) {
                return record_definitive_refusal(context, &pr, ledger, guard, &refusal);
            }
            let audit_error = guard
                .finish("rejected")
                .err()
                .map_or_else(String::new, |error| {
                    format!("; mutation audit also failed: {error}")
                });
            (
                None,
                Some(format!(
                    "GitHub enqueue returned no mergeQueueEntry: {raw}{audit_error}; terminal continuation retained pending exact-head reconciliation"
                )),
            )
        }
        Err(error) => {
            let message = error.to_string();
            if !crate::queue_arm_gate::is_refusal(&message)
                && let Some(refusal) = super::mutation_outcome::definitive_refusal(&message)
            {
                return record_definitive_refusal(context, &pr, ledger, guard, &refusal);
            }
            if crate::queue_arm_gate::is_refusal(&message) {
                // The queue-arm guard refused before anything reached GitHub.
                let audit_error = guard.finish("refused_by_queue_arm_guard").err();
                let continuation_error = resolve_success_continuation(
                    context.ledger_path,
                    ledger,
                    &context.observation.repo,
                    &context.observation.base,
                    pr.fact.number,
                    &pr.fact.head_sha,
                )
                .err();
                let mut details = vec![message];
                if let Some(error) = audit_error {
                    details.push(format!("mutation audit also failed: {error}"));
                }
                if let Some(error) = continuation_error {
                    details.push(format!(
                        "terminal continuation resolution failed: {}",
                        error.message
                    ));
                }
                return (
                    Some("waiting_head_approval".to_owned()),
                    Some(details.join("; ")),
                );
            }
            if enqueue_requirements_pending(&message) {
                let audit_error = guard.finish("rejected_requirements").err();
                let continuation_error = resolve_success_continuation(
                    context.ledger_path,
                    ledger,
                    &context.observation.repo,
                    &context.observation.base,
                    pr.fact.number,
                    &pr.fact.head_sha,
                )
                .err();
                match (audit_error, continuation_error) {
                    (None, None) => (Some("waiting_enqueue_requirements".to_owned()), None),
                    (audit_error, continuation_error) => {
                        let mut errors = Vec::new();
                        if let Some(error) = audit_error {
                            errors.push(format!("mutation audit failed: {error}"));
                        }
                        if let Some(error) = continuation_error {
                            errors.push(format!(
                                "terminal continuation resolution failed: {}",
                                error.message
                            ));
                        }
                        (
                            Some("waiting_enqueue_requirements".to_owned()),
                            Some(format!(
                                "enqueue requirements rejected but {}",
                                errors.join("; ")
                            )),
                        )
                    }
                }
            } else {
                (None, Some(message))
            }
        }
    }
}

/// GitHub definitively refused the enqueue: record it `rejected` with GitHub's
/// message, release the terminal continuation like any other refusal, and
/// report it under its own `blocked_on` token rather than as an error.
fn record_definitive_refusal(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    ledger: &mut StewardLedger,
    guard: crate::merge_queue_control::MergeQueueMutationGuard,
    refusal: &str,
) -> (Option<String>, Option<String>) {
    let token = super::mutation_outcome::refusal_token(refusal);
    let audit_error = guard.finish_with_reason("rejected", refusal).err();
    let continuation_error = resolve_success_continuation(
        context.ledger_path,
        ledger,
        &context.observation.repo,
        &context.observation.base,
        pr.fact.number,
        &pr.fact.head_sha,
    )
    .err();
    record_audit(
        ledger,
        &context.observation.repo,
        &format!("pr:{}:{}", pr.fact.number, pr.fact.head_sha),
        "enqueue_refused_by_github",
    );
    let mut errors = Vec::new();
    if let Some(error) = audit_error {
        errors.push(format!("mutation audit failed: {error}"));
    }
    if let Some(error) = continuation_error {
        errors.push(format!(
            "terminal continuation resolution failed: {}",
            error.message
        ));
    }
    (
        Some(token),
        (!errors.is_empty()).then(|| {
            format!(
                "GitHub refused the enqueue ({refusal}) but {}",
                errors.join("; ")
            )
        }),
    )
}

/// Suffix of a same-head ejection token under the retry discipline: the
/// head is not retried, and only a new head moves it.
pub(super) const NEEDS_NEW_HEAD: &str = "needs_new_head";

/// The head-scoped queue verdict for an ordinary steward enqueue.
///
/// `None` admits. `Some(Ok(outcome))` is a deliberate skip of a head the queue
/// already ejected; `Some(Err(_))` is a queue state that could not be read,
/// which never admits.
fn same_head_enqueue_refusal(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    ledger: &mut StewardLedger,
) -> Option<Result<String, String>> {
    let response = match super::native_arm::read_queue_state(
        context.actions,
        &context.observation.repo,
        pr.fact.number,
    ) {
        Ok(response) => response,
        Err(error) => {
            return Some(Err(format!(
                "could not read merge-queue timeline before enqueue: {error}"
            )));
        }
    };
    let report = crate::pr_queue_state::explain_pr_queue_state(&response);
    let discipline = context.ejection_guards.infra_only_retry;
    let verdict = crate::pr_queue_state::internal_enqueue_verdict_with(
        &report,
        &pr.fact.head_sha,
        discipline,
    );
    if crate::merge_steward::arm_survives_queue_state(&StewardDecision::ArmMergeQueue, &verdict) {
        return None;
    }
    Some(match verdict {
        crate::pr_queue_state::InternalEnqueueVerdict::RefuseEjectedSameHead { reason, at } => {
            // The one bounded retry of a head whose merge-group failure is
            // not its own fault: the same classifier the native-arm backstop
            // and `shipyard ship` consult, read live from this queue answer.
            // The approval gate was already read live for this head above.
            let verdict = same_head_retry_verdict(
                context.actions,
                context.observation,
                &report,
                &context.ejection_guards,
            );
            let mut retry = verdict
                .as_ref()
                .map(super::blocked_on::SameHeadRetry::from_verdict);
            // The flake class: the same failing test ejected another pull
            // request's head too. One re-enqueue of this head, outside the
            // classifier's retry. See `flake_requeue`.
            if let (Some(verdict), Some(retry)) = (verdict.as_ref(), retry.as_mut())
                && let Some(flake) =
                    flake_requeue_verdict(context, pr, ledger, at.as_deref(), verdict)
            {
                match flake {
                    super::flake_requeue::Verdict::Requeue(detail) => {
                        retry.allowed = true;
                        retry.detail = detail;
                    }
                    super::flake_requeue::Verdict::Keep(detail) => {
                        retry.detail = format!("{}; {detail}", retry.detail);
                    }
                }
            }
            // The failure breaker counts every same-head ejection under its
            // failure signature, after the flake class read its merge group. See
            // `flake_requeue::breaker`.
            let counted = super::flake_requeue::breaker::record_ejection(
                context.ejection_guards.flake_requeue.mode,
                &mut ledger.flake_requeue,
                &context.observation.repo,
                pr.fact.number,
                &pr.fact.head_sha,
                at.as_deref(),
                verdict.as_ref(),
                &|group: &str| group_members(context, pr.fact.number, group),
                chrono::Utc::now(),
            );
            if let Some(ejection) = context
                .approval_blockers
                .borrow_mut()
                .get_mut(&pr.fact.number)
                .filter(|record| record.head.eq_ignore_ascii_case(&pr.fact.head_sha))
                .and_then(|record| record.ejection.as_mut())
            {
                ejection.retry.clone_from(&retry);
            }
            if retry.as_ref().is_some_and(|retry| retry.allowed) {
                // Shadow: report a re-enqueue an open breaker would block.
                if let Some(counted) = &counted {
                    super::flake_requeue::breaker::shadow_requeue(
                        &mut ledger.flake_requeue,
                        &context.observation.repo,
                        pr.fact.number,
                        &pr.fact.head_sha,
                        counted,
                    );
                }
                // A clamp written since the pass started stops the re-enqueue.
                if context
                    .autonomy
                    .and_then(super::autonomy_pass::Control::clamped_now)
                    .is_some()
                {
                    return Some(Ok(format!(
                        "skipped_ejected_same_head:{reason}:autonomy_clamp"
                    )));
                }
                return None;
            }
            // Under the retry discipline the refusal names its one way out:
            // a new head. Without it the reason alone is reported, as before.
            Ok(if discipline {
                format!("skipped_ejected_same_head:{reason}:{NEEDS_NEW_HEAD}")
            } else {
                format!("skipped_ejected_same_head:{reason}")
            })
        }
        other => Err(other
            .refusal(pr.fact.number, &pr.fact.head_sha)
            .unwrap_or_else(|| "merge-queue state refused enqueue".to_owned())),
    })
}

/// The pull requests in the ejecting merge group's queue-merge chain: the
/// commits the group holds beyond the base branch, by their messages.
fn group_members(
    context: &MutationApplyContext<'_>,
    pr: u64,
    group: &str,
) -> Result<Vec<u64>, String> {
    let raw = context
        .actions
        .run_gh(&[
            "api".to_owned(),
            format!(
                "repos/{}/compare/{}...{group}?per_page=100",
                context.observation.repo, context.observation.base
            ),
        ])
        .map_err(|error| error.to_string())?;
    let value = serde_json::from_str::<Value>(&raw)
        .map_err(|error| format!("the merge group's commits were not JSON: {error}"))?;
    let commits = value
        .get("commits")
        .and_then(Value::as_array)
        .ok_or_else(|| "the merge group's commits were not listed".to_owned())?;
    let total = value.get("total_commits").and_then(Value::as_u64);
    if total != Some(commits.len() as u64) {
        return Err("the merge group's commit list was truncated".to_owned());
    }
    // Walk the queue-merge chain along first parents only: a merge
    // commit's second parent carries the pull request's own commits.
    let by_sha = commits
        .iter()
        .filter_map(|commit| Some((commit.get("sha")?.as_str()?, commit)))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut messages = Vec::new();
    let mut at = commits
        .last()
        .and_then(|commit| commit.get("sha")?.as_str());
    while let Some(commit) = at.and_then(|sha| by_sha.get(sha)) {
        messages.push(
            commit
                .pointer("/commit/message")
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        at = commit.pointer("/parents/0/sha").and_then(Value::as_str);
    }
    super::flake_requeue::members_from_messages(messages, pr)
        .ok_or_else(|| "the merge group's chain does not name this pull request".to_owned())
}

/// The flake class's reading of one refused same-head ejection
/// ([`super::flake_requeue::consider`]), with this pass's defect-fix and
/// base-poison readings. A base this pass did not read green refuses.
fn flake_requeue_verdict(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    ledger: &mut StewardLedger,
    at: Option<&str>,
    verdict: &crate::environment_requeue::EnvironmentRequeue,
) -> Option<super::flake_requeue::Verdict> {
    // The base tip's newest completed verdict for one check, read live, only
    // when every other condition already allows the re-enqueue.
    let tip = |check: &str| -> Result<Option<String>, String> {
        let app_id = context
            .observation
            .required_checks
            .iter()
            .find(|rule| rule.context == check)
            .and_then(|rule| rule.app_id);
        let raw = context
            .actions
            .run_gh(&[
                "api".to_owned(),
                crate::base_health::fix_first::tip_check_path(
                    &context.observation.repo,
                    &context.observation.base,
                    check,
                ),
            ])
            .map_err(|error| error.to_string())?;
        let value = serde_json::from_str::<Value>(&raw)
            .map_err(|error| format!("the base tip's check runs were not JSON: {error}"))?;
        Ok(super::flake_requeue::newest_tip_verdict(
            &value, check, app_id,
        ))
    };
    let members = |group: &str| group_members(context, pr.fact.number, group);
    super::flake_requeue::consider(
        &super::flake_requeue::Ejection {
            members: &members,
            policy: &context.ejection_guards.flake_requeue,
            repo: &context.observation.repo,
            pr: pr.fact.number,
            head: &pr.fact.head_sha,
            at,
            verdict,
            defect_fix_removed: defect_fix_block(context, pr, ledger).is_some(),
            poison: context.base_poison,
            tip: &tip,
        },
        ledger,
        Some(context.ledger_path),
        chrono::Utc::now(),
    )
}

/// The classifier's verdict on one same-head `failed_checks` ejection
/// ([`crate::environment_requeue::assess`]), under the base branch's own
/// opt-in. `None` when the report is not such an ejection. An unreadable
/// opt-in refuses, with its reason, rather than retrying blind.
pub(super) fn same_head_retry_verdict(
    actions: &GitHubActions,
    observation: &RepoObservation,
    report: &crate::pr_queue_state::PrQueueReport,
    guards: &crate::merge_steward::EjectionGuards,
) -> Option<crate::environment_requeue::EnvironmentRequeue> {
    if !crate::environment_requeue::applies(report) {
        return None;
    }
    let run_gh = |args: &[String]| actions.run_gh(args).map_err(|error| error.to_string());
    match crate::environment_requeue::read_opt_in(&run_gh, &observation.repo, &observation.base) {
        // A host autonomy clamp turns the opt-in off for this pass.
        Ok(opted_in) => crate::environment_requeue::assess_with(
            &run_gh,
            &observation.repo,
            report,
            opted_in && !guards.environment_requeue_clamped,
            guards
                .infra_only_retry
                .then_some(guards.known_flaky_tests.as_slice()),
        ),
        Err(detail) => Some(crate::environment_requeue::EnvironmentRequeue::refused(
            format!("the re-enqueue policy is unreadable, so the head is not retried: {detail}"),
            None,
        )),
    }
}

pub(super) fn final_enqueue_revalidation(
    context: &MutationApplyContext<'_>,
    observed: &ObservedPr,
    policy: &StewardPolicy,
    ledger: &StewardLedger,
) -> Result<Option<ObservedPr>, String> {
    let (enabled, queue_positions, _, _) = merge_queue_snapshot(
        context.actions,
        &context.observation.repo,
        &context.observation.base,
    )?;
    if enabled != policy.merge_queue {
        return Ok(None);
    }
    let Some(live) = pull_request_with_required_checks(
        context.actions,
        &context.observation.repo,
        observed.fact.number,
        &context.observation.base,
        &queue_positions,
        &policy.required_checks,
    )?
    else {
        return Ok(None);
    };
    if !live
        .fact
        .head_sha
        .eq_ignore_ascii_case(&observed.fact.head_sha)
    {
        return Ok(None);
    }
    let attempts = attempts_for(ledger, &context.observation.repo, &live.fact);
    if matches!(
        classify_pr(&live.fact, policy, &attempts),
        StewardDecision::ArmMergeQueue
    ) {
        Ok(Some(live))
    } else {
        Ok(None)
    }
}

fn inspect_pull_request_stack(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
) -> Result<crate::stacked_pr::StackInspection, String> {
    let membership_args =
        crate::stacked_pr::membership_query_args(&context.observation.repo, pr.fact.number)?;
    let membership_raw = context
        .actions
        .run_gh(&membership_args)
        .map_err(|error| format!("failed to discover pull request stack base: {error}"))?;
    let initial_stack = crate::stacked_pr::parse_membership_json(&membership_raw)?;
    let policy_ref =
        crate::stacked_pr::rollout_policy_ref(&context.observation.base, initial_stack.as_ref())?;
    let args = crate::stacked_pr::inspection_query_args(
        &context.observation.repo,
        &policy_ref,
        pr.fact.number,
    )?;
    let raw = context
        .actions
        .run_gh(&args)
        .map_err(|error| format!("failed to inspect pull request stack: {error}"))?;
    let mut inspection = crate::stacked_pr::parse_json(&raw)?;
    crate::stacked_pr::validate_policy_ref(&context.observation.base, &policy_ref, &inspection)?;
    crate::stacked_pr::apply_trusted_global_override(
        &mut inspection,
        &context.mutation_control.global_dir,
    )?;
    Ok(inspection)
}

#[allow(clippy::too_many_lines)]
pub(super) fn mutate_transient_reruns(
    context: &MutationApplyContext<'_>,
    pr: &ObservedPr,
    policy: &StewardPolicy,
    run_ids: &[u64],
    ledger: &mut StewardLedger,
) -> (Option<String>, Option<String>) {
    let mut errors = Vec::new();
    let mut rerun = Vec::new();
    let mut exhausted = Vec::new();
    let mut refused = Vec::new();
    for run_id in run_ids {
        let guard = match acquire_pr_mutation_guard(
            context.mutation_control,
            context.observation,
            pr,
            &format!("runner steward rerun failed run {run_id}"),
        ) {
            Ok(guard) => guard,
            Err(error) => {
                errors.push(error);
                continue;
            }
        };
        let key = attempt_key(
            &context.observation.repo,
            pr.fact.number,
            &pr.fact.head_sha,
            *run_id,
        );
        let check_keys = rerun_check_keys(context.observation, pr, *run_id);
        for budget_key in std::iter::once(&key).chain(&check_keys) {
            *ledger
                .transient_attempts
                .entry(budget_key.clone())
                .or_default() += 1;
        }
        record_audit(
            ledger,
            &context.observation.repo,
            &format!("run:{run_id}:{}", pr.fact.head_sha),
            "rerun_transient_intent",
        );
        if let Err(error) = save_ledger(context.ledger_path, ledger) {
            let audit_error = guard.finish("intent_persistence_failed").err();
            return (
                None,
                Some(format!(
                    "could not persist transient rerun intent: {}{}",
                    error.message,
                    audit_error.map_or_else(String::new, |error| format!(
                        "; mutation audit also failed: {error}"
                    ))
                )),
            );
        }
        match revalidate_transient_rerun(
            context.actions,
            context.observation,
            pr,
            policy,
            *run_id,
            ledger,
        ) {
            Ok(TransientRerunRevalidation::Stale) => {
                if let Err(error) = guard.finish("skipped_after_live_revalidation") {
                    errors.push(format!("rerun skip mutation audit failed: {error}"));
                    continue;
                }
                for budget_key in std::iter::once(&key).chain(&check_keys) {
                    if let Err(error) = rollback_transient_attempt(
                        ledger,
                        context.ledger_path,
                        budget_key,
                        &context.observation.repo,
                        *run_id,
                        &pr.fact.head_sha,
                        "rerun_transient_skipped_after_live_revalidation",
                    ) {
                        errors.push(error);
                    }
                }
                continue;
            }
            Ok(TransientRerunRevalidation::NotInterruption { reason }) => {
                if let Err(error) = guard.finish("refused_not_an_interruption") {
                    errors.push(format!("rerun refusal mutation audit failed: {error}"));
                    continue;
                }
                for budget_key in std::iter::once(&key).chain(&check_keys) {
                    if let Err(error) = rollback_transient_attempt(
                        ledger,
                        context.ledger_path,
                        budget_key,
                        &context.observation.repo,
                        *run_id,
                        &pr.fact.head_sha,
                        "rerun_transient_refused_not_an_interruption",
                    ) {
                        errors.push(error);
                    }
                }
                refused.push(format!("run {run_id}: {reason}"));
                continue;
            }
            Ok(TransientRerunRevalidation::Exhausted { accepted_attempts }) => {
                let synchronized =
                    accepted_attempts.max(clamp_rerun_budget(policy.max_transient_reruns));
                for budget_key in std::iter::once(&key).chain(&check_keys) {
                    ledger
                        .transient_attempts
                        .insert(budget_key.clone(), synchronized);
                }
                record_audit(
                    ledger,
                    &context.observation.repo,
                    &format!("run:{run_id}:{}", pr.fact.head_sha),
                    "rerun_transient_exhausted_from_github_attempt",
                );
                if let Err(error) = save_ledger(context.ledger_path, ledger) {
                    errors.push(format!(
                        "could not persist exhausted GitHub rerun attempt: {}",
                        error.message
                    ));
                }
                if let Err(error) = guard.finish("exhausted_github_run_attempt") {
                    errors.push(format!("rerun exhaustion audit failed: {error}"));
                }
                exhausted.push(*run_id);
                continue;
            }
            Err(error) => {
                let audit_error = guard.finish("revalidation_failed").err();
                let rollback_error = audit_error.is_none().then(|| {
                    std::iter::once(&key)
                        .chain(&check_keys)
                        .filter_map(|budget_key| {
                            rollback_transient_attempt(
                                ledger,
                                context.ledger_path,
                                budget_key,
                                &context.observation.repo,
                                *run_id,
                                &pr.fact.head_sha,
                                "rerun_transient_revalidation_failed",
                            )
                            .err()
                        })
                        .reduce(|first, next| format!("{first}; {next}"))
                });
                errors.push(format!(
                    "{error}{}{}",
                    audit_error.map_or_else(String::new, |error| format!(
                        "; mutation audit also failed: {error}"
                    )),
                    rollback_error
                        .flatten()
                        .map_or_else(String::new, |error| format!("; {error}"))
                ));
                continue;
            }
            Ok(TransientRerunRevalidation::Eligible) => {}
        }
        match context
            .actions
            .rerun_failed_run(&context.observation.repo, *run_id)
        {
            Ok(()) => {
                if let Err(error) = guard.finish("rerun_accepted") {
                    errors.push(format!(
                        "rerun accepted for run {run_id}, but mutation audit failed: {error}"
                    ));
                    continue;
                }
                rerun.push(*run_id);
                record_audit(
                    ledger,
                    &context.observation.repo,
                    &format!("run:{run_id}:{}", pr.fact.head_sha),
                    "rerun_transient",
                );
            }
            Err(error) => errors.push(error.to_string()),
        }
    }
    if errors.is_empty() {
        let mut parts = Vec::new();
        if !rerun.is_empty() {
            parts.push(format!("reran {rerun:?}"));
        }
        if !exhausted.is_empty() {
            parts.push(format!(
                "transient rerun budget exhausted for {exhausted:?}"
            ));
        }
        if !refused.is_empty() {
            parts.push(format!("not an interruption: {}", refused.join("; ")));
        }
        if parts.is_empty() {
            parts.push("no transient reruns remained eligible".to_owned());
        }
        (Some(parts.join("; ")), None)
    } else {
        (None, Some(errors.join("; ")))
    }
}

pub(super) fn rollback_transient_attempt(
    ledger: &mut StewardLedger,
    ledger_path: &Path,
    key: &str,
    repo: &str,
    run_id: u64,
    head_sha: &str,
    action: &str,
) -> Result<(), String> {
    let prior = ledger.transient_attempts.get(key).copied().unwrap_or(0);
    if prior <= 1 {
        ledger.transient_attempts.remove(key);
    } else {
        ledger
            .transient_attempts
            .insert(key.to_owned(), prior.saturating_sub(1));
    }
    record_audit(ledger, repo, &format!("run:{run_id}:{head_sha}"), action);
    if let Err(error) = save_ledger(ledger_path, ledger) {
        ledger.transient_attempts.insert(key.to_owned(), prior);
        return Err(format!(
            "could not persist transient rerun rollback: {}",
            error.message
        ));
    }
    Ok(())
}

/// Budget keys for every required check the run carries on this head.
fn rerun_check_keys(observation: &RepoObservation, pr: &ObservedPr, run_id: u64) -> Vec<String> {
    let mut keys: Vec<String> = pr
        .fact
        .checks
        .iter()
        .filter(|check| check.run_id == Some(run_id))
        .map(|check| {
            check_attempt_key(
                &observation.repo,
                pr.fact.number,
                &pr.fact.head_sha,
                &check.name,
            )
        })
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum TransientRerunRevalidation {
    Eligible,
    Exhausted {
        accepted_attempts: u32,
    },
    /// The run's jobs do not match the interruption signature.
    NotInterruption {
        reason: String,
    },
    Stale,
}

pub(super) fn revalidate_transient_rerun(
    actions: &GitHubActions,
    observation: &RepoObservation,
    observed_pr: &ObservedPr,
    policy: &StewardPolicy,
    run_id: u64,
    ledger: &StewardLedger,
) -> Result<TransientRerunRevalidation, String> {
    let (_, queue_positions, _, _) =
        merge_queue_snapshot(actions, &observation.repo, &observation.base)?;
    let Some(live_pr) = pull_request_with_required_checks(
        actions,
        &observation.repo,
        observed_pr.fact.number,
        &observation.base,
        &queue_positions,
        &policy.required_checks,
    )?
    else {
        return Ok(TransientRerunRevalidation::Stale);
    };
    if !live_pr
        .fact
        .head_sha
        .eq_ignore_ascii_case(&observed_pr.fact.head_sha)
    {
        return Ok(TransientRerunRevalidation::Stale);
    }
    let mut attempts = attempts_for(ledger, &observation.repo, &live_pr.fact);
    if let Some(count) = attempts.get_mut(&run_id) {
        *count = count.saturating_sub(1);
    }
    let eligible = matches!(
        classify_pr(&live_pr.fact, policy, &attempts),
        StewardDecision::RerunTransient { run_ids } if run_ids.contains(&run_id)
    );
    if !eligible {
        return Ok(TransientRerunRevalidation::Stale);
    }
    let value = gh_json(
        actions,
        &[
            "api".to_owned(),
            format!("repos/{}/actions/runs/{run_id}", observation.repo),
        ],
        "transient exact-run revalidation",
    )?;
    let Some(run) = parse_run(&value) else {
        return Ok(TransientRerunRevalidation::Stale);
    };
    let conclusion = value
        .get("conclusion")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_uppercase();
    if !run.status.eq_ignore_ascii_case("completed")
        || !run.head_sha.eq_ignore_ascii_case(&live_pr.fact.head_sha)
        || run.pull_request_number != Some(live_pr.fact.number)
        || conclusion != "CANCELLED"
    {
        return Ok(TransientRerunRevalidation::Stale);
    }
    if !run_attempt_allows_transient_rerun(run.run_attempt, policy.max_transient_reruns) {
        return Ok(TransientRerunRevalidation::Exhausted {
            accepted_attempts: u32::try_from(run.run_attempt.saturating_sub(1)).unwrap_or(u32::MAX),
        });
    }
    let jobs = attempt_jobs(actions, &observation.repo, run_id, run.run_attempt)?;
    match classify_jobs(&jobs) {
        Ok(_) => Ok(TransientRerunRevalidation::Eligible),
        Err(reason) => Ok(TransientRerunRevalidation::NotInterruption { reason }),
    }
}

/// Jobs of one run attempt, each runner-less cancellation checked against its
/// check run's annotations for a concurrency supersede. A partial read fails.
fn attempt_jobs(
    actions: &GitHubActions,
    repo: &str,
    run_id: u64,
    attempt: u64,
) -> Result<Vec<InterruptionJob>, String> {
    let value = gh_json(
        actions,
        &[
            "api".to_owned(),
            format!("repos/{repo}/actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100"),
        ],
        "transient rerun attempt jobs",
    )?;
    let rows = value
        .get("jobs")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("run {run_id} attempt {attempt} jobs response missing jobs"))?;
    if value
        .get("total_count")
        .and_then(Value::as_u64)
        .is_none_or(|total| total > 100 || total != rows.len() as u64)
    {
        return Err(format!(
            "run {run_id} attempt {attempt} jobs could not be read completely; refusing a \
             partial interruption read"
        ));
    }
    let mut jobs = Vec::with_capacity(rows.len());
    for row in rows {
        let mut job = job_from_api(row);
        if job.is_runnerless_cancel() {
            let job_id = row
                .get("id")
                .and_then(Value::as_u64)
                .ok_or_else(|| format!("run {run_id} has a job without an id"))?;
            let annotations = gh_json(
                actions,
                &[
                    "api".to_owned(),
                    format!("repos/{repo}/check-runs/{job_id}/annotations"),
                ],
                "transient rerun job annotations",
            )?;
            mark_from_annotations(&mut job, &annotations);
        }
        jobs.push(job);
    }
    Ok(jobs)
}

/// Fence the bounded retry budget with GitHub's durable workflow-attempt
/// identity, not only the local steward ledger. GitHub keeps one run ID and
/// increments `run_attempt` after each accepted rerun. If a controller dies
/// after GitHub accepts a rerun but before its external ledger cache is saved,
/// the next controller must still refuse another accepted retry.
pub(super) fn run_attempt_allows_transient_rerun(
    run_attempt: u64,
    max_transient_reruns: u32,
) -> bool {
    let already_accepted = run_attempt.saturating_sub(1);
    already_accepted < u64::from(clamp_rerun_budget(max_transient_reruns))
}
