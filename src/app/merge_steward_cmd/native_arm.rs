//! Periodic backstop: arm GitHub-native auto-merge on green, unqueued,
//! unarmed pull requests the steward will never enqueue itself.
//!
//! ## Why this lives in the steward
//!
//! The steward is already the repository's periodic merge-on-green reconciler:
//! it iterates every configured repo, is audit-only unless `--apply`, holds a
//! durable ledger, obeys the machine-global mutation HOLD, and already reads
//! every open pull request's draft flag, queue position, armed flag, labels and
//! `mergeStateStatus` in the pass it already makes. `shipyard landing` and
//! `shipyard queue-observe` both assert read-only invariants in code, so
//! neither may mutate; the daemon's GitHub-reading work is subscriber-gated,
//! which is precisely wrong for a backstop that must run when nobody is
//! watching. Extending the one existing mutating reconciler adds a pass, not a
//! surface.
//!
//! ## Why it does not overlap the steward's own enqueue
//!
//! The steward enqueues only pull requests explicitly handed to it (management
//! label plus a current-head handoff receipt). This pass acts *only* on the
//! complement — pull requests whose steward decision is `Unmanaged` or
//! `HandoffMissing`, which the steward will never touch — so the two can never
//! both act on one pull request.
//!
//! That split is also what makes the weaker mutation appropriate. The
//! steward's `enqueuePullRequest` asserts "this exact head is admissible now",
//! which is why it demands an ownership receipt. `enablePullRequestAutoMerge`
//! asserts only "merge this when GitHub says it is ready": GitHub re-checks
//! required checks itself, refuses drafts itself, and drops the request if the
//! head changes. Extending that to unmanaged pull requests grants no authority
//! the repository's own branch protection does not already hold.
//!
//! ## Cost
//!
//! Candidate selection is free: it reads facts the observation already
//! fetched. Only candidates cost a round trip, because a backlog row carries no
//! timeline and so cannot tell a never-armed pull request from one the queue
//! ejected on this exact head — and re-arming the latter re-enqueues it, which
//! under `ALLGREEN` grouping fails every batch-mate with it.

use std::collections::BTreeSet;

use serde::Serialize;

use super::{
    GitHubActions, MutationControl, ObservedPr, PrReport, RepoObservation, StewardDecision,
};
use crate::auto_arm::{
    ArmSkip, ArmVerdict, arm_mutation_args_at_head, arm_response_accepted,
    decide_from_queue_state_with_environment, first_graphql_error, is_arm_guard_refusal,
    preselect_backstop_candidate,
};
use crate::merge_queue_control::{
    MergeQueueMutationPreflight, preflight_mutation_authority_per_pr,
};
use crate::pr_queue_state::{PR_QUEUE_STATE_QUERY, explain_pr_queue_state};

/// What the backstop did for this repository on this pass.
#[derive(Clone, Debug, Serialize)]
pub(super) struct NativeArmRepoStatus {
    /// Why the pass acted, or why it did nothing.
    pub(super) policy: String,
    /// One entry per pull request the pass considered a candidate.
    pub(super) results: Vec<NativeArmResult>,
}

impl Default for NativeArmRepoStatus {
    /// The state for a repository the pass never reached, said as such.
    ///
    /// An empty policy string would read as "nothing to report", which is the
    /// one thing it must not mean: a repository whose settings could not be
    /// read was not evaluated, and that is not the same as having no
    /// candidates.
    fn default() -> Self {
        Self {
            policy: "not evaluated: the repository was not readable on this pass".to_owned(),
            results: Vec::new(),
        }
    }
}

/// One considered pull request.
#[derive(Clone, Debug, Serialize)]
pub(super) struct NativeArmResult {
    /// Pull-request number.
    pub(super) number: u64,
    /// Immutable head the decision was made against.
    pub(super) head_sha: String,
    /// `armed`, `would_arm` (audit mode), or `skipped`.
    pub(super) outcome: String,
    /// Why it was skipped, when it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) skip: Option<ArmSkip>,
    /// A real failure, as opposed to a refusal that is agreement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<String>,
}

/// Whether the steward itself will never act on this pull request, making it
/// the backstop's business rather than the enqueue path's.
///
/// Every other decision means the managed path owns the pull request — either
/// it is acting now or it is deliberately waiting — so the backstop stays out.
fn steward_declines_ownership(decision: &StewardDecision) -> bool {
    matches!(
        decision,
        StewardDecision::Unmanaged | StewardDecision::HandoffMissing
    )
}

/// Why arming may not proceed on this pass.
#[derive(Debug)]
pub(super) struct ArmAuthorityRefusal {
    /// Reported as the repository's backstop policy.
    pub(super) reason: String,
    /// A real failure, as opposed to a deliberate HOLD.
    pub(super) failed: bool,
}

/// What the backstop holds while it arms: the control lock, plus the pull
/// requests it must leave alone.
pub(super) trait ArmAuthority {
    /// Whether `pr` has an unresolved merge-queue mutation of its own.
    fn uncertain(&self, pr: u64) -> bool;
}

impl ArmAuthority for () {
    fn uncertain(&self, _pr: u64) -> bool {
        false
    }
}

/// [`ArmAuthority`] from the real control lock.
#[derive(Debug)]
pub(super) struct ArmingAuthority {
    _preflight: MergeQueueMutationPreflight,
    uncertain_prs: BTreeSet<u64>,
}

impl ArmAuthority for ArmingAuthority {
    fn uncertain(&self, pr: u64) -> bool {
        self.uncertain_prs.contains(&pr)
    }
}

/// Take the same central HOLD, machine authority and control lock every other
/// merge-queue mutation takes, and keep it for the arming that follows.
///
/// Arming changes what the queue will admit, so an operator's HOLD or a host
/// other than `[merge_queue].mutation_machine` stops it. An uncertain earlier
/// mutation stops only its own pull request: every arm is bound to one exact
/// head, so it cannot be consumed by another pull request's ambiguity.
pub(super) fn arming_authority(
    control: &MutationControl,
    repo: &str,
    base: &str,
) -> Result<ArmingAuthority, ArmAuthorityRefusal> {
    match crate::merge_queue_control::hold_status(&control.state_dir) {
        Ok(Some(_)) => {
            return Err(ArmAuthorityRefusal {
                reason: format!(
                    "held: merge-queue mutations are centrally held by {}, so nothing was armed",
                    control
                        .state_dir
                        .join(crate::merge_queue_control::HOLD_FILE)
                        .display()
                ),
                failed: false,
            });
        }
        Ok(None) => {}
        Err(reason) => {
            return Err(ArmAuthorityRefusal {
                reason,
                failed: true,
            });
        }
    }
    preflight_mutation_authority_per_pr(&control.state_dir, &control.global_dir, repo, base)
        .map(|(preflight, uncertain_prs)| ArmingAuthority {
            _preflight: preflight,
            uncertain_prs,
        })
        .map_err(|reason| ArmAuthorityRefusal {
            reason: format!("declined: no merge-queue mutation authority: {reason}"),
            failed: true,
        })
}

/// Run the backstop over one repository's observation.
///
/// Returns the status plus whether anything genuinely failed. A refusal is not
/// a failure: the pass reports it and moves on. With `apply`, `authorize` runs
/// once there is a candidate, and what it returns is held until the pass ends.
#[cfg(test)]
pub(super) fn apply_native_arm_backstop<A: ArmAuthority>(
    actions: &GitHubActions,
    observation: &RepoObservation,
    pr_reports: &[PrReport],
    opt_out_label: &str,
    apply: bool,
    authorize: impl FnOnce() -> Result<A, ArmAuthorityRefusal>,
) -> (NativeArmRepoStatus, bool) {
    apply_native_arm_backstop_under(
        actions,
        None,
        observation,
        pr_reports,
        opt_out_label,
        apply,
        authorize,
        None,
        &mut |_| None,
    )
}

/// [`apply_native_arm_backstop`] under the pass's host autonomy clamp.
/// Re-arming a head the queue ejected is the environment re-enqueue, a
/// group C act: a clamp turns the opt-in off, and a clamp written since the
/// pass started stops the re-arm write. Arming a green head that was never
/// queued is landing and is left alone.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)] // The pass's own values, one caller.
pub(super) fn apply_native_arm_backstop_under<A: ArmAuthority>(
    actions: &GitHubActions,
    replay_cache: Option<&super::replay_cache::ReplayCache>,
    observation: &RepoObservation,
    pr_reports: &[PrReport],
    opt_out_label: &str,
    apply: bool,
    authorize: impl FnOnce() -> Result<A, ArmAuthorityRefusal>,
    autonomy: Option<&super::autonomy_pass::Control>,
    record_hold: &mut dyn FnMut(&ObservedPr) -> Option<String>,
) -> (NativeArmRepoStatus, bool) {
    if !observation.merge_queue {
        // Without a merge queue an armed request is not consumed on enqueue:
        // it survives a later push by anyone with write access and then
        // merges a head nobody judged. A no-queue base is landed only by the
        // steward's own exact-head merge, if at all.
        return (
            NativeArmRepoStatus {
                policy: format!(
                    "not applicable: {} has no merge queue on {}, and native auto-merge is \
                     never armed on a no-queue base",
                    observation.repo, observation.base
                ),
                results: Vec::new(),
            },
            false,
        );
    }
    if !observation.allow_auto_merge {
        return (
            NativeArmRepoStatus {
                policy: format!(
                    "declined: {} does not allow native auto-merge, so nothing can be armed",
                    observation.repo
                ),
                results: Vec::new(),
            },
            false,
        );
    }

    let candidates = select_candidates(actions, observation, pr_reports, opt_out_label);
    if candidates.is_empty() {
        return (
            NativeArmRepoStatus {
                policy: format!(
                    "no candidates: of {} open pull request(s) on {}, none is a green, unarmed, \
                     unqueued pull request the steward declines to own",
                    observation.prs.len(),
                    observation.base
                ),
                results: Vec::new(),
            },
            false,
        );
    }

    let authority = if apply {
        match authorize() {
            Ok(authority) => Some(authority),
            Err(refusal) => {
                return (
                    NativeArmRepoStatus {
                        policy: refusal.reason,
                        results: Vec::new(),
                    },
                    refusal.failed,
                );
            }
        }
    } else {
        None
    };
    let (mut unhealthy, mut results) = (false, Vec::new());
    let mut carried = super::carried_commits::PassCache::default();
    for pr in &candidates {
        if authority
            .as_ref()
            .is_some_and(|authority| authority.uncertain(pr.fact.number))
        {
            results.push(held_by_uncertainty(pr));
            continue;
        }
        let mut consider = || {
            consider_candidate(
                actions,
                replay_cache,
                observation,
                pr,
                apply,
                &mut carried,
                autonomy,
                opt_out_label,
                record_hold,
            )
        };
        let result = match replay_cache {
            Some(cache) => cache.ask_with_repair(consider, |result| result.error.as_mut()),
            None => consider(),
        };
        unhealthy |= result.error.is_some();
        results.push(result);
    }
    (
        NativeArmRepoStatus {
            policy: format!(
                "{} candidate(s) confirmed against their merge-queue state before {}",
                results.len(),
                if apply {
                    "arming"
                } else {
                    "reporting (audit mode; pass --apply to arm)"
                }
            ),
            results,
        },
        unhealthy,
    )
}

/// The result for a pull request with an unresolved merge-queue mutation of
/// its own: it waits, and nothing else does.
fn held_by_uncertainty(pr: &ObservedPr) -> NativeArmResult {
    NativeArmResult {
        number: pr.fact.number,
        head_sha: pr.fact.head_sha.clone(),
        outcome: "skipped".to_owned(),
        skip: Some(ArmSkip::Unknown {
            detail: "an earlier merge-queue mutation for this pull request is still uncertain; \
                     only this pull request waits for it"
                .to_owned(),
        }),
        error: None,
    }
}

/// Give each pull request the backstop refused for carried commits the same
/// `blocked_on` token the steward's own admission reports.
pub(super) fn annotate_carried_refusals(status: &NativeArmRepoStatus, reports: &mut [PrReport]) {
    for result in &status.results {
        let Some(ArmSkip::CarriedCommits { blocked_on, detail }) = &result.skip else {
            continue;
        };
        if let Some(report) = reports
            .iter_mut()
            .find(|report| report.number == result.number && report.head_sha == result.head_sha)
        {
            report.blocked = super::blocked_on::Stall {
                blocked_on: blocked_on.clone(),
                blocked_detail: Some(detail.clone()),
                structured_hold: report.blocked.structured_hold.take(),
                ..super::blocked_on::Stall::default()
            };
        }
    }
}

/// Pull requests worth a confirming read, from facts already in hand.
///
/// GitHub's `mergeStateStatus` decides most rows. A `BLOCKED` row is the one
/// exception: GitHub also reports it when only an advisory check was
/// cancelled, skipped or neutral, so it is a candidate when every check the
/// base requires is green, judged the way admission judges it. Only those rows
/// cost a check read. A failed or missing required check still excludes it.
fn select_candidates(
    actions: &GitHubActions,
    observation: &RepoObservation,
    pr_reports: &[PrReport],
    opt_out_label: &str,
) -> Vec<ObservedPr> {
    observation
        .prs
        .iter()
        .filter(|pr| {
            pr_reports
                .iter()
                .find(|report| report.number == pr.fact.number)
                .is_some_and(|report| {
                    !super::pass_budget::is_deferred(report)
                        && steward_declines_ownership(&report.decision)
                })
        })
        .filter_map(|pr| {
            match preselect_backstop_candidate(
                &pr.fact,
                observation.allow_auto_merge,
                opt_out_label,
            ) {
                ArmVerdict::Arm => Some(pr.clone()),
                ArmVerdict::Skip(ArmSkip::NotArmReady { merge_state })
                    if merge_state.eq_ignore_ascii_case("BLOCKED") =>
                {
                    required_green_despite_blocked(actions, observation, pr)
                }
                ArmVerdict::Skip(_) => None,
            }
        })
        .collect()
}

/// `pr`, with its head's checks read in full, when every base-required check
/// on it is green. An unreadable check set is not green.
fn required_green_despite_blocked(
    actions: &GitHubActions,
    observation: &RepoObservation,
    pr: &ObservedPr,
) -> Option<ObservedPr> {
    let mut hydrated = pr.clone();
    super::observation::hydrate_required_check_identities(
        actions,
        &observation.repo,
        &observation.required_checks,
        std::slice::from_mut(&mut hydrated),
    )
    .ok()?;
    crate::merge_steward::required_checks_green(&hydrated.fact.checks, &observation.required_checks)
        .then_some(hydrated)
}

/// Confirm one candidate authoritatively, then arm it when `apply`.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)] // One candidate, in order; each check is a call.
fn consider_candidate(
    actions: &GitHubActions,
    replay_cache: Option<&super::replay_cache::ReplayCache>,
    observation: &RepoObservation,
    pr: &ObservedPr,
    apply: bool,
    carried: &mut super::carried_commits::PassCache,
    autonomy: Option<&super::autonomy_pass::Control>,
    opt_out_label: &str,
    record_hold: &mut dyn FnMut(&ObservedPr) -> Option<String>,
) -> NativeArmResult {
    let (repo, base) = (observation.repo.as_str(), observation.base.as_str());
    let clamped = autonomy.is_some_and(super::autonomy_pass::Control::clamped);
    let number = pr.fact.number;
    let head_sha = pr.fact.head_sha.clone();
    let queue = match read_queue_state(actions, repo, number) {
        Ok(value) => value,
        Err(detail) => {
            // An unreadable state is not an unarmed state. This is reported as
            // an error rather than a skip: the pass could not do its job.
            return NativeArmResult {
                number,
                head_sha,
                outcome: "skipped".to_owned(),
                skip: Some(ArmSkip::Unknown {
                    detail: detail.clone(),
                }),
                error: Some(format!(
                    "PR #{number} merge-queue state unreadable; refusing to arm blind: {detail}"
                )),
            };
        }
    };

    let report = explain_pr_queue_state(&queue);
    let run_gh = |args: &[String]| actions.run_gh(args).map_err(|error| error.to_string());
    // A same-head `failed_checks` ejection is re-armed only on a classified
    // interruption or environment failure, never a real red, and only at the
    // exact head the classification read.
    let environment = match same_head_verdict(
        &run_gh, repo, base, &report, &queue, number, &head_sha, clamped,
    ) {
        Ok(verdict) => verdict,
        Err(result) => return *result,
    };
    let same_head = environment.as_ref().is_some_and(|verdict| verdict.allowed);
    let excuse = environment
        .as_ref()
        .is_some_and(crate::environment_requeue::EnvironmentRequeue::is_allowed_interruption);
    let verdict = match decide_from_queue_state_with_environment(
        &report.state,
        pr.fact.draft,
        environment.as_ref(),
    ) {
        ArmVerdict::Arm => {
            // Slow reads come first: nothing may change unseen after the approval read.
            if let Some(reason) = record_hold(pr) {
                return NativeArmResult {
                    number,
                    head_sha,
                    outcome: "skipped".to_owned(),
                    skip: Some(ArmSkip::RecordHold { reason }),
                    error: None,
                };
            }
            // The same strict read the steward's enqueue and stale-arm sweep
            // use: an absent or unreadable base policy refuses the arm rather
            // than defaulting to "approval not required".
            match crate::head_approval::read_policy_required(&run_gh, repo, base)
                .map_err(String::from)
                .and_then(|policy| {
                    crate::head_approval::evaluate_excusing_with_policy(
                        &run_gh, repo, number, &head_sha, &policy, &queue, excuse,
                    )
                    .map(|gate| (gate, policy))
                }) {
                Ok((gate, policy)) if gate.allows() => {
                    match tier_verdict(&run_gh, repo, base, number, &head_sha) {
                        // The same carried-commit guard the steward's own
                        // admission runs: a HOLD on another pull request
                        // must not land through this arm either.
                        Ok(ArmVerdict::Arm) => super::carried_commits::refusal_for(
                            actions, repo, base, &policy, &pr.fact, None, carried,
                        )
                        .map_or(ArmVerdict::Arm, |refusal| {
                            ArmVerdict::Skip(ArmSkip::CarriedCommits {
                                blocked_on: refusal.token,
                                detail: refusal.detail,
                            })
                        }),
                        Ok(verdict) => verdict,
                        Err(result) => return *result,
                    }
                }
                Ok((gate, _)) => ArmVerdict::Skip(ArmSkip::HeadNotApproved {
                    detail: gate.explain(),
                }),
                Err(detail) => {
                    return NativeArmResult {
                        number,
                        head_sha,
                        outcome: "skipped".to_owned(),
                        skip: Some(ArmSkip::Unknown {
                            detail: detail.clone(),
                        }),
                        error: Some(format!(
                            "PR #{number} head approval unreadable; refusing to arm blind: {detail}"
                        )),
                    };
                }
            }
        }
        skip @ ArmVerdict::Skip(_) => skip,
    };
    let verdict = if verdict == ArmVerdict::Arm {
        use super::base_mergeability::BaseMergeability;
        match super::base_mergeability::read(actions, replay_cache, repo, base, pr) {
            Ok(BaseMergeability::Clean) => ArmVerdict::Arm,
            Ok(check) => ArmVerdict::Skip(match check.detail() {
                Some(detail) => ArmSkip::QueuedConflict { detail },
                None => ArmSkip::NotArmReady {
                    merge_state: match check {
                        BaseMergeability::Conflict => "CONFLICTING",
                        _ => "UNKNOWN",
                    }
                    .to_owned(),
                },
            }),
            Err(detail) => {
                return NativeArmResult {
                    number,
                    head_sha,
                    outcome: "skipped".to_owned(),
                    skip: Some(ArmSkip::Unknown {
                        detail: detail.clone(),
                    }),
                    error: Some(detail),
                };
            }
        }
    } else {
        verdict
    };
    match verdict {
        ArmVerdict::Skip(skip) => NativeArmResult {
            number,
            head_sha,
            outcome: "skipped".to_owned(),
            skip: Some(skip),
            error: None,
        },
        ArmVerdict::Arm if !apply => NativeArmResult {
            number,
            head_sha,
            outcome: if same_head {
                "would_rearm_same_head"
            } else {
                "would_arm"
            }
            .to_owned(),
            skip: None,
            error: None,
        },
        ArmVerdict::Arm => {
            // A clamp written since the pass started stops a re-enqueue.
            if same_head
                && let Some(why) = autonomy.and_then(super::autonomy_pass::Control::clamped_now)
            {
                return NativeArmResult {
                    number,
                    head_sha,
                    outcome: "skipped".to_owned(),
                    skip: Some(ArmSkip::Unknown {
                        detail: format!("autonomy clamp: {why}"),
                    }),
                    error: None,
                };
            }
            // The arm guard knows only the built-in labels, and this one may be new since the pass read.
            let (skip, error) = match live_opt_out(actions, repo, number, opt_out_label) {
                Ok(None) => return arm(actions, number, head_sha, &pr.node_id, same_head),
                Ok(Some(label)) => (ArmSkip::OptedOut { label }, None),
                Err(detail) => (
                    ArmSkip::Unknown {
                        detail: detail.clone(),
                    },
                    Some(detail),
                ),
            };
            NativeArmResult {
                number,
                head_sha,
                outcome: "skipped".to_owned(),
                skip: Some(skip),
                error,
            }
        }
    }
}

/// The opt-out label as the pull request carries it now, or `None`.
fn live_opt_out(
    actions: &GitHubActions,
    repo: &str,
    number: u64,
    opt_out_label: &str,
) -> Result<Option<String>, String> {
    let path = format!("repos/{repo}/issues/{number}/labels?per_page=100");
    let rows = super::gh_json(actions, &["api".to_owned(), path], "live labels")?;
    let rows = rows.as_array().ok_or("live labels: not a list")?;
    let mut names = rows.iter().map(|row| row["name"].as_str());
    names
        .find(|name| name.is_none_or(|name| name.eq_ignore_ascii_case(opt_out_label)))
        .map(|name| {
            name.map(str::to_owned)
                .ok_or("live labels: no name".to_owned())
        })
        .transpose()
}

/// [`ArmVerdict::Arm`] unless a required check ran only its deferred test
/// tier on `head_sha` ([`crate::deferred_tier`]); an unreadable tier ends the
/// candidate with its result.
fn tier_verdict(
    run_gh: crate::deferred_tier::RunGh<'_>,
    repo: &str,
    base: &str,
    number: u64,
    head_sha: &str,
) -> Result<ArmVerdict, Box<NativeArmResult>> {
    match crate::deferred_tier::deferred_tier_checks(run_gh, repo, number, base, head_sha) {
        Ok(checks) => Ok(crate::deferred_tier::explain_all(&checks)
            .map_or(ArmVerdict::Arm, |detail| {
                ArmVerdict::Skip(ArmSkip::DeferredTier { detail })
            })),
        Err(detail) => Err(Box::new(NativeArmResult {
            number,
            head_sha: head_sha.to_owned(),
            outcome: "skipped".to_owned(),
            skip: Some(ArmSkip::Unknown {
                detail: detail.clone(),
            }),
            error: Some(format!(
                "PR #{number} test tier unreadable; refusing to arm blind: {detail}"
            )),
        })),
    }
}

/// Issue the arm mutation for one confirmed candidate.
/// For a same-head `failed_checks` ejection, the classifier's verdict on
/// whether this exact head may re-enter the queue
/// ([`crate::environment_requeue::assess`]); `None` for any other state. A
/// moved head or an unreadable policy ends the candidate with its result.
#[allow(clippy::too_many_arguments)] // The queue reading, the head and the pass's clamp.
fn same_head_verdict(
    run_gh: crate::environment_requeue::RunGh<'_>,
    repo: &str,
    base: &str,
    report: &crate::pr_queue_state::PrQueueReport,
    queue: &serde_json::Value,
    number: u64,
    head_sha: &str,
    clamped: bool,
) -> Result<Option<crate::environment_requeue::EnvironmentRequeue>, Box<NativeArmResult>> {
    if !crate::environment_requeue::applies(report) {
        return Ok(None);
    }
    let skipped = |detail: String, error: Option<String>| {
        Box::new(NativeArmResult {
            number,
            head_sha: head_sha.to_owned(),
            outcome: "skipped".to_owned(),
            skip: Some(ArmSkip::Unknown { detail }),
            error,
        })
    };
    let queue_head = queue
        .pointer("/data/repository/pullRequest/headRefOid")
        .and_then(serde_json::Value::as_str);
    if queue_head != Some(head_sha) {
        return Err(skipped(
            "the head moved between observation and the queue read".to_owned(),
            None,
        ));
    }
    match crate::environment_requeue::read_opt_in(run_gh, repo, base) {
        Ok(opted_in) => Ok(
            // A host autonomy clamp turns the opt-in off for this pass.
            crate::environment_requeue::assess(run_gh, repo, report, opted_in && !clamped)
                .map(|verdict| armed_since_arrival(verdict, queue, head_sha)),
        ),
        Err(detail) => Err(skipped(
            detail.clone(),
            Some(format!(
                "PR #{number} re-enqueue policy unreadable; refusing to arm blind: {detail}"
            )),
        )),
    }
}

/// An allowed same-head verdict stands only when someone armed *this* head:
/// an `AutoMergeEnabledEvent` at or after the head's own arrival (its own
/// force-push, or its first check suite), read by the steward carrier's
/// [`crate::merge_carrier::head_arm_time`]. Otherwise a head pushed after an
/// earlier head was armed, auto-queued and then starved would be re-armed with
/// nobody having armed it. A window that cannot place the arrival refuses.
fn armed_since_arrival(
    mut verdict: crate::environment_requeue::EnvironmentRequeue,
    queue: &serde_json::Value,
    head_sha: &str,
) -> crate::environment_requeue::EnvironmentRequeue {
    if !verdict.allowed {
        return verdict;
    }
    let refusal = match crate::merge_carrier::head_arm_time(queue, head_sha) {
        Ok(Some(_)) => return verdict,
        Ok(None) => format!(
            "nobody armed head {} after it arrived, so the backstop will not re-arm it",
            head_sha.get(..12).unwrap_or(head_sha)
        ),
        Err(detail) => format!("whether this head was ever armed cannot be read: {detail}"),
    };
    verdict.allowed = false;
    verdict.class = None;
    verdict.reason = format!("{refusal} (the ejection itself was: {})", verdict.reason);
    verdict
}

/// Arm one pull request. The mutation is always bound to `head_sha` with
/// `expectedHeadOid`, so GitHub refuses it if the head moved since validation.
/// `same_head` (a classified same-head re-enqueue) only selects the outcome
/// label.
fn arm(
    actions: &GitHubActions,
    number: u64,
    head_sha: String,
    node_id: &str,
    same_head: bool,
) -> NativeArmResult {
    if node_id.is_empty() {
        return NativeArmResult {
            number,
            head_sha,
            outcome: "skipped".to_owned(),
            skip: Some(ArmSkip::Unknown {
                detail: "pull request node ID unavailable".to_owned(),
            }),
            error: None,
        };
    }
    // Always bound to the head this pass observed and validated: the `ghapp`
    // arm guard refuses any request that does not bind `expectedHeadOid`, so
    // an unbound first arm could never land. Deliberately the ordinary
    // `run_gh`, not the internal-queue-mutation path: the internal marker
    // makes the guard step aside, and its second opinion is wanted. Its
    // refusals are honoured, never overridden, and Shipyard never sets
    // `GHAPP_ALLOW_QUEUE_REARM`.
    if head_sha.len() != 40 && head_sha.len() != 64
        || !head_sha.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return NativeArmResult {
            number,
            outcome: "skipped".to_owned(),
            skip: Some(ArmSkip::Unknown {
                detail: format!(
                    "observed head {head_sha:?} is not a full 40-hex sha, so the arm cannot be bound to it"
                ),
            }),
            head_sha,
            error: None,
        };
    }
    let args = arm_mutation_args_at_head(node_id, &head_sha);
    match actions.run_gh(&args) {
        Ok(raw) if arm_response_accepted(&raw) => NativeArmResult {
            number,
            outcome: if same_head {
                "rearmed_same_head"
            } else {
                "armed"
            }
            .to_owned(),
            head_sha,
            skip: None,
            error: None,
        },
        Ok(raw) => NativeArmResult {
            number,
            head_sha,
            outcome: "skipped".to_owned(),
            skip: None,
            error: Some(format!(
                "PR #{number} arm request returned no armed pull request: {}",
                first_graphql_error(&raw).unwrap_or_else(|| "no errors reported".to_owned())
            )),
        },
        Err(error) => {
            let detail = error.to_string();
            if is_arm_guard_refusal(&detail) {
                // The guard refuses exactly the states this pass refuses, so a
                // refusal is agreement. Report it; never retry, never override.
                NativeArmResult {
                    number,
                    head_sha,
                    outcome: "skipped".to_owned(),
                    skip: Some(ArmSkip::Unknown {
                        detail: format!("queue-arm guard declined it: {detail}"),
                    }),
                    error: None,
                }
            } else {
                NativeArmResult {
                    number,
                    head_sha,
                    outcome: "skipped".to_owned(),
                    skip: None,
                    error: Some(format!("PR #{number} could not be armed: {detail}")),
                }
            }
        }
    }
}

pub(super) fn read_queue_state(
    actions: &GitHubActions,
    repo: &str,
    pr: u64,
) -> Result<serde_json::Value, String> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| format!("repo `{repo}` is not OWNER/REPO"))?;
    let raw = actions
        .run_gh(&[
            "api".to_owned(),
            "graphql".to_owned(),
            "-f".to_owned(),
            format!("query={PR_QUEUE_STATE_QUERY}"),
            "-F".to_owned(),
            format!("owner={owner}"),
            "-F".to_owned(),
            format!("name={name}"),
            "-F".to_owned(),
            format!("number={pr}"),
        ])
        .map_err(|error| error.to_string())?;
    let mut queue: serde_json::Value =
        serde_json::from_str(&raw).map_err(|error| format!("malformed GraphQL JSON: {error}"))?;
    crate::pr_queue_state::attach_push_activity(&mut queue, repo, |path| {
        actions
            .run_gh(&["api".to_owned(), path.to_owned()])
            .map_err(|error| error.to_string())
    });
    Ok(queue)
}

#[cfg(test)]
mod tests;
