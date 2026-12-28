use super::{
    CancellationReport, CapacityApplyContext, DateTime, GitHubActions, MergeQueueMutationGuard,
    MutationApplyContext, MutationControl, ObservedPr, PREEMPT_AFTER_SECS, Path, PrReport,
    QueueFrontPressure, RepoObservation, RepoReport, RequiredCheck, RunCancellation,
    RunCancellationReason, StewardCommandArgs, StewardDecision, StewardLedger, StewardPolicy,
    StewardRun, Utc, acquire_run_mutation_guard, apply_capacity_preemption, attempts_for,
    authoritative_head_still_superseded, classify_pr, coalescing_reason_authorizes,
    current_pull_request_heads, exact_run_still_queued, merge_group_pr_number,
    opted_out_pull_requests, plan_capacity_preemptions, plan_run_coalescing,
    pr_mutations::mutate_pr_with_recovery,
    pull_request_is_managed, pull_request_provenance_blocked,
    queue_priority_recovery::record_queue_witnesses,
    reconcile_management_label, reconcile_recovery_signal, record_audit,
    recovery::RecoveryClearReclassification,
    revalidate_coalescing_cancellation,
    terminal_handoff::{
        reconcile_queued_success_continuation, resolve_superseded_terminal_handoffs,
    },
};

pub(super) fn read_page_pr_before(
    actions: &GitHubActions,
    repo: &str,
    number: u64,
    deadline: Option<std::time::Instant>,
) -> Result<serde_json::Value, String> {
    super::observation::gh_json_before(
        actions,
        &["api".to_owned(), format!("repos/{repo}/pulls/{number}")],
        "page owner",
        deadline.unwrap_or_else(|| std::time::Instant::now() + std::time::Duration::from_secs(10)),
    )
}

/// The admission policy a pass applies to `observation`: the repository's
/// merge path and required checks, the pass's labels and approval context,
/// and the base's ejection guards. Shared by the tick and the ready-on-event
/// admission (`ready_event`), so both judge a head by the same rules.
pub(super) fn pass_policy(
    actions: &GitHubActions,
    args: &StewardCommandArgs,
    observation: &RepoObservation,
) -> StewardPolicy {
    StewardPolicy {
        merge_queue: observation.merge_queue,
        native_auto_merge: observation.allow_auto_merge,
        approval_context: args.approval_context.clone(),
        required_checks: observation.required_checks.clone(),
        opt_out_label: args.opt_out_label.clone(),
        provenance_blocking_labels: args.provenance_blocking_labels.clone(),
        managed_label: Some(args.managed_label.clone()),
        handoff_context: args.handoff_context.clone(),
        max_transient_reruns: args.max_transient_reruns,
        ejection_guards: super::generated_paths::read_ejection_guards_clamped(
            actions,
            observation,
            args.autonomy.clamped(),
        ),
    }
}

/// The fix reorder jump-enqueues a fix; while a solo pull request holds the
/// repository nothing else is admitted, so it waits. The one exemption is
/// the same as admission's: the fix the base-poison path fast-tracks for a
/// confirmed red base is still moved to the front. See `solo_entry`.
pub(super) fn fix_reorder_step(
    solo_gate: &super::solo_entry::Gate,
    actions: &GitHubActions,
    mutation_control: Option<&MutationControl>,
    apply: bool,
    observation: &RepoObservation,
    base_poison: Option<&super::base_poison::RepoPoison>,
    clamp_now: &dyn Fn() -> Option<String>,
) -> Vec<String> {
    match base_poison {
        None => Vec::new(),
        Some(poison)
            if !solo_gate.backstop_allowed()
                && !matches!(
                    super::fix_reorder::candidate(poison, observation),
                    Ok(Some(fix)) if super::solo_entry::poison_fix_exempt(Some(poison), fix.pr)
                ) =>
        {
            vec![format!(
                "fix_reorder: held: {}",
                solo_gate.line().unwrap_or_default()
            )]
        }
        Some(poison) => super::fix_reorder::run(
            actions,
            mutation_control,
            apply,
            observation,
            poison,
            clamp_now,
        ),
    }
}

/// The native-arm backstop's status while a solo pull request holds the
/// repository: nothing is armed. `None` when the backstop may run.
pub(super) fn native_arm_solo_hold(
    solo_gate: &super::solo_entry::Gate,
    arm_unqueued: bool,
) -> Option<super::native_arm::NativeArmRepoStatus> {
    (arm_unqueued && !solo_gate.backstop_allowed()).then(|| {
        super::native_arm::NativeArmRepoStatus {
            policy: format!(
                "held: {}; nothing armed this pass",
                solo_gate.line().unwrap_or_default()
            ),
            results: Vec::new(),
        }
    })
}

#[allow(clippy::too_many_lines)]
#[allow(clippy::too_many_arguments)]
/// Attribute the pass's following GitHub reads to a named phase of the pass.
fn mark_phase(actions: &GitHubActions, name: &'static str) {
    if let Some(pass) = actions.gh_pass() {
        pass.set_phase(name);
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) fn apply_repo_plan(
    actions: &GitHubActions,
    args: &StewardCommandArgs,
    observation: &RepoObservation,
    ledger_path: &Path,
    ledger: &mut StewardLedger,
    remaining_preemptions: usize,
    mutation_control: Option<&MutationControl>,
    global_dir: Option<&Path>,
) -> (RepoReport, bool, usize) {
    apply_repo_plan_with_review(
        actions,
        args,
        observation,
        ledger_path,
        ledger,
        remaining_preemptions,
        mutation_control,
        global_dir,
        false,
    )
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) fn apply_repo_plan_with_review(
    actions: &GitHubActions,
    args: &StewardCommandArgs,
    observation: &RepoObservation,
    ledger_path: &Path,
    ledger: &mut StewardLedger,
    remaining_preemptions: usize,
    mutation_control: Option<&MutationControl>,
    global_dir: Option<&Path>,
    inspect_optional_review: bool,
) -> (RepoReport, bool, usize) {
    let mut observation_owned = observation.clone();
    if args.apply
        && let Some(control) = mutation_control
    {
        super::handoff::carry_forward_missing_handoffs(
            actions,
            args,
            &control.state_dir,
            &mut observation_owned,
        );
    }
    let observation = &observation_owned;
    mark_phase(actions, "prelude");
    // Settle earlier uncertain admissions first, so a pull request whose
    // enqueue GitHub plainly took or refused is not held behind it.
    let (uncertain_mutations, uncertain_reconcile_error) = match mutation_control {
        Some(control) if args.apply => match super::mutation_outcome::reconcile(
            actions,
            control,
            &observation.repo,
            &observation.base,
            ledger,
        ) {
            Ok(results) => (results, None),
            Err(error) => (
                Vec::new(),
                Some(format!("uncertain mutation reconciliation: {error}")),
            ),
        },
        _ => (Vec::new(), None),
    };
    // Reconciling a wedge receipt is a read that settles an intent with an
    // unknown outcome, so it runs under a host autonomy clamp too (which
    // lowers `coalesce`); only the cancel itself is lowered.
    let wedge_reconcile_error = if args.apply {
        super::stale_pr_wedge::reconcile_receipts(
            actions,
            &observation.repo,
            ledger_path,
            ledger,
            mutation_control.expect("apply mode requires mutation control"),
        )
        .err()
    } else {
        None
    };
    let wedge_observation = if args.coalesce {
        super::stale_pr_wedge::observe_candidates(actions, observation)
    } else {
        Ok(Vec::new())
    };
    let wedge_observation_error = wedge_observation.as_ref().err().cloned();
    let observed_wedge_candidates = wedge_observation.unwrap_or_default();
    let reserved_wedge_run_ids = super::stale_pr_wedge::reserved_run_ids(
        &observation.repo,
        &observed_wedge_candidates,
        ledger,
    );
    let wedge_candidates =
        super::stale_pr_wedge::dedupe_candidates(observed_wedge_candidates, ledger);
    let terminal_handoff_reconcile_error = if args.apply {
        let current_heads = observation
            .prs
            .iter()
            .map(|pr| (pr.fact.number, pr.fact.head_sha.clone()))
            .collect();
        resolve_superseded_terminal_handoffs(
            ledger_path,
            ledger,
            &observation.repo,
            &observation.base,
            &current_heads,
        )
        .err()
        .map(|error| error.message)
    } else {
        None
    };
    // Retire recovery requests for pull requests that merged, closed or moved
    // to a new head, before this pass enqueues new ones into the capped store.
    let recovery_store = match mutation_control {
        Some(control) if args.apply => {
            let open_heads = observation
                .prs
                .iter()
                .map(|pr| (pr.fact.number, pr.fact.head_sha.clone()))
                .collect();
            super::recovery_worker::prune_recovery_store(
                &control.global_dir,
                &control.state_dir,
                &observation.repo,
                &observation.base,
                &open_heads,
            )
        }
        _ => None,
    };
    let recovery_witness_error = if args.apply && args.recover_hosted_setup_eviction_priority {
        record_queue_witnesses(actions, observation, args, ledger_path, ledger).err()
    } else {
        None
    };
    mark_phase(actions, "census_gates");
    let policy = pass_policy(actions, args, observation);
    // A bot the base adopts is read in full now that its list is known; see
    // `with_adoptable_bot_checks`.
    let (adopted_observation, bot_adoption_errors) = super::observation::with_adoptable_bot_checks(
        actions,
        observation,
        &policy,
        args.pass_deadline,
    );
    let observation = adopted_observation.as_ref().unwrap_or(observation);
    let bot_adoption_errors = bot_adoption_errors
        .into_iter()
        .chain(policy.ejection_guards.adopt_bot_authors_error.clone())
        .chain(policy.ejection_guards.must_not_be_red.error.clone())
        .collect::<Vec<_>>();
    // Solo entry, before any admission: while a ready solo pull request
    // holds the repository, nothing else is enqueued or armed. Reads nothing
    // for a repository with no setting. See `solo_entry`.
    let solo_gate = super::solo_entry::observe(
        &super::solo_entry::GitHubReads {
            actions,
            observation,
            control: mutation_control,
            ledger_path,
        },
        &super::solo_entry::ObserveInput {
            settings: &args.solo_entry,
            observation,
            policy: &policy,
            apply: args.apply,
            deadline: args.pass_deadline,
            now: Utc::now(),
        },
        ledger,
    );
    // Infra reruns and red everywhere skip the same labels.
    let mut infra_excluded = vec![args.opt_out_label.clone()];
    infra_excluded.extend(args.provenance_blocking_labels.iter().cloned());
    // Red everywhere: the same check failing the same test on many heads.
    // Reads nothing: the census's current-head checks and the ledger's infra
    // records. Computed before any PR mutation so the enqueue guard
    // (`red_everywhere::held`) sees this pass's episodes, never last pass's.
    let red_everywhere_reds =
        super::red_everywhere::reds(observation, ledger, &args.approval_context, &infra_excluded);
    let red_everywhere_pass = super::red_everywhere::observe(
        policy.ejection_guards.red_everywhere,
        observation,
        &red_everywhere_reds,
        ledger,
        Utc::now().timestamp(),
    );
    // Read after red everywhere: an episode on a check the merge groups
    // also fail is the second signal that the base is the cause.
    let base_poison = super::base_poison::observe(
        actions,
        observation,
        &policy,
        &red_everywhere_pass.checks_first_seen(),
        Utc::now(),
    );
    // Merge groups that can never finish: read before any pull request is
    // mutated, so the dequeue below acts on this pass's reading.
    let mut stall_pass = super::merge_group_stall::observe(
        &|argv: &[String]| actions.run_gh(argv).map_err(|error| error.to_string()),
        observation,
        policy.ejection_guards.dequeue_doomed_groups,
        &policy.ejection_guards.base_poison.control_workflows,
        Utc::now(),
    );
    // The flake breaker, before any admission: a re-enqueued head the queue
    // ejected again trips its signature (the approval gate stops that head
    // at the ejection cap, so admission never sees it). Reads only.
    super::flake_requeue::sweep(
        &policy.ejection_guards.flake_requeue,
        observation,
        ledger,
        &super::flake_requeue::SweepReads {
            queue: &|pr| super::native_arm::read_queue_state(actions, &observation.repo, pr),
            assess: &|report| {
                crate::environment_requeue::assess_with(
                    &|argv: &[String]| actions.run_gh(argv).map_err(|error| error.to_string()),
                    &observation.repo,
                    report,
                    true,
                    None,
                )
            },
        },
    );
    let mut stall_lines = stall_pass.lines();
    let removal_path = super::defect_fix_removals::ledger_path();
    stall_lines.extend(reconcile_stall_removals(
        &mut stall_pass,
        ledger,
        args.apply,
        global_dir,
        &removal_path,
        |ledger, removals| {
            let mut lines = super::defect_fix_removals::reconcile_confirmations(
                &removal_path,
                &observation.repo,
                ledger,
                removals,
                Utc::now(),
            );
            lines.extend(super::merge_group_stall::settle_intents(
                ledger,
                observation,
                &|pr| super::pr_mutations::read_pr_queue_state_strict(actions, observation, pr),
                removals,
                &|pr, head, intent| {
                    super::defect_fix_removals::append_void_intent(
                        &removal_path,
                        &observation.repo,
                        pr,
                        head,
                        "dequeue intent reconciled",
                        Utc::now(),
                        intent,
                    )
                },
                Utc::now(),
            ));
            lines
        },
        Utc::now(),
    ));
    if args.apply {
        stall_lines.extend(super::merge_group_stall::retry_comments(
            ledger,
            &observation.repo,
            &|pr, body| {
                super::merge_group_stall::post_comment(actions, &observation.repo, pr, body)
            },
        ));
    }
    mark_phase(actions, "pr_plans");
    let (mut reports, pr_mutation_failed, listing) = apply_pr_plans_with_review(
        actions,
        args,
        observation,
        &policy,
        ledger_path,
        ledger,
        mutation_control,
        base_poison.as_ref(),
        Some(&stall_pass),
        Some(&solo_gate),
        inspect_optional_review,
    );
    for report in &reports {
        if report.mutation.as_deref().is_some_and(|mutation| {
            mutation
                .split(',')
                .any(|part| part.starts_with("doomed_group_not_dequeued:"))
        }) {
            let prefix = format!("merge-group-stalled #{} ", report.number);
            stall_lines.retain(|line| !line.starts_with(prefix.as_str()));
            stall_lines.push(format!(
                "merge-group-stalled #{}: dequeue not confirmed: {}",
                report.number,
                report.error.as_deref().unwrap_or("intent unresolved")
            ));
        }
    }
    // The solo pull request's own outcome this pass: a head the gate
    // admitted and nothing enqueued is counted, and after three such passes
    // the hold lets go of it. See `solo_entry::settle`.
    let solo_line = super::solo_entry::settle(
        &solo_gate,
        observation,
        &reports,
        base_poison.as_ref(),
        args.apply,
        ledger,
    );
    let superseded_rate_limit = ledger
        .superseded_rate_limit
        .take()
        .map(|error| format!("superseded check stopped: {error}"));
    let structured_hold_rate_limit = ledger.structured_hold_rate_limit.take();
    mark_phase(actions, "base_triage");
    let base_poison_report = base_poison.as_ref().map(|poison| {
        // The fast-track mutates (it cancels other runs and starts a review),
        // so it runs only under `merge_group_hold = "on"`; dry-run reports.
        let fast_track = match mutation_control {
            Some(control)
                if args.apply && poison.policy.hold == crate::base_health::PoisonHold::On =>
            {
                super::base_poison::fast_track(actions, control, observation, &policy, poison)
            }
            _ => super::base_poison::would_fast_track(poison),
        };
        let mut value = super::base_poison::report(poison, &fast_track);
        // One comment on the fix per poison episode, so the people who can
        // clear the base are told. Only a pass that applies, under the hold
        // `on`, posts; every other pass reports what it would post.
        let notify = poison.policy.acts.notify_fix_pr;
        let mode = if args.apply
            && mutation_control.is_some()
            && poison.policy.hold == crate::base_health::PoisonHold::On
        {
            notify
        } else {
            notify.min_dry_run()
        };
        let held = reports
            .iter()
            .filter(|report| {
                report.mutation.as_deref().is_some_and(|mutation| {
                    mutation
                        .split(',')
                        .any(|part| part.starts_with("held_base_poisoned:"))
                })
            })
            .count();
        let notice = super::base_poison::fix_notice::notify(
            mode,
            &|pr, body| {
                super::merge_group_stall::post_comment(actions, &observation.repo, pr, body)
            },
            mutation_control
                .map_or_else(|| std::path::Path::new("."), |control| &control.state_dir),
            &observation.repo,
            &observation.base,
            poison,
            held,
            &|number| {
                observation
                    .prs
                    .iter()
                    .find(|pr| pr.fact.number == number)
                    .map(|pr| {
                        super::base_poison::fix_notice::red_required(
                            &pr.fact.checks,
                            &policy.required_checks,
                            &policy.approval_context,
                        )
                    })
            },
            Utc::now(),
        );
        if let Some(object) = value.as_object_mut() {
            object.insert("fix_notice".to_owned(), serde_json::json!(notice));
        }
        value
    });
    // The red-base triage acts, each under its own `[base_health]` key; one
    // `<act>: ...` line each when it has something to say.
    // Each act below re-reads the host clamp right before its own write, so
    // a clamp written since the pass started stops the writes after it.
    let clamp_now = || args.autonomy.clamped_now();
    let mut triage_lines = super::orphan_groups::run(
        policy
            .ejection_guards
            .base_poison
            .acts
            .cancel_orphaned_groups,
        actions,
        mutation_control,
        args.apply,
        observation,
        &clamp_now,
    );
    triage_lines.extend(fix_reorder_step(
        &solo_gate,
        actions,
        mutation_control,
        args.apply,
        observation,
        base_poison.as_ref(),
        &clamp_now,
    ));
    let pause_lines = if args.apply {
        super::poison_pause::reconcile(ledger, observation, base_poison.as_ref(), Utc::now())
    } else {
        Vec::new()
    };
    // Both modes report what the act does; only an applying pass keeps the
    // records. A report pass works on a scratch copy of the entries, so it
    // says `would re-enqueue` and persists nothing.
    let reenqueue_mode = policy
        .ejection_guards
        .base_poison
        .acts
        .reenqueue_red_base_ejections;
    triage_lines.extend(super::red_base_ejections::reconcile_for_pass(
        reenqueue_mode,
        args.apply,
        ledger,
        observation,
        base_poison.as_ref(),
        Utc::now(),
        &clamp_now,
    ));
    // Shadow ledger: every would-fire episode per rule, labelled when it
    // ends, and the promotion gate it feeds. Measurement only.
    let shadow = match (args.apply, mutation_control, base_poison.as_ref()) {
        (true, Some(control), Some(poison)) => {
            // Real holds and pauses, and would-be ones under dry-run, are
            // counted apart so the gate's cost side says which it measured.
            let marked = |prefix: &str| {
                reports
                    .iter()
                    .filter(|report| {
                        report.mutation.as_deref().is_some_and(|mutation| {
                            mutation.split(',').any(|part| {
                                part.starts_with(prefix) && part.contains("base_poisoned")
                            })
                        })
                    })
                    .map(|report| report.number)
                    .collect::<std::collections::BTreeSet<_>>()
            };
            let mut held = marked("held_");
            held.extend(marked("paused_"));
            let would = marked("would_");
            Some(super::shadow_ledger::record_pass(
                &control.state_dir,
                &observation.repo,
                &observation.base,
                Some(poison),
                &held,
                &would,
                &|argv: &[String]| actions.run_gh(argv).map_err(|error| error.to_string()),
                Utc::now(),
            ))
        }
        _ => None,
    };
    let base_poison_report = match base_poison_report {
        Some(mut value) => {
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    "pause".to_owned(),
                    super::poison_pause::report(observation, base_poison.as_ref(), &pause_lines),
                );
                object.insert("acts".to_owned(), serde_json::json!(triage_lines));
                if let Some(shadow) = shadow {
                    object.insert("shadow".to_owned(), shadow);
                }
            }
            Some(value)
        }
        None if !pause_lines.is_empty() || !triage_lines.is_empty() => Some(serde_json::json!({
            "pause": super::poison_pause::report(observation, None, &pause_lines),
            "acts": triage_lines,
        })),
        None => None,
    };
    let quarantine = super::scheduling_loop::read_quarantine(
        super::scheduling_loop::quarantine_path(
            global_dir.or_else(|| mutation_control.map(|control| control.global_dir.as_path())),
        )
        .as_deref(),
    );
    super::review_quarantine::annotate(actions, observation, &policy, &quarantine, &mut reports);
    let dwell_policy = super::dwell_pass::read_policy(
        actions,
        &observation.repo,
        &observation.base,
        observation.merge_queue,
        args.autonomy.clamped(),
    );
    // Read only on the tick a base-stalled alarm first escalates (once per
    // incident), never on every pass with a waiting PR.
    let completed_merge_group_runs = |since| {
        super::observation::completed_merge_group_runs(
            actions,
            &observation.repo,
            &observation.base,
            since,
            args.pass_deadline,
        )
        .unwrap_or_default()
    };
    let relay = std::cell::OnceCell::new();
    let runner = crate::relay::transport::ProcessRunner {
        timeout: crate::app::relay_cmd::CMUX_TIMEOUT,
    };
    let relay_config = || {
        relay
            .get_or_init(|| {
                let dir = global_dir
                    .or_else(|| mutation_control.map(|control| control.global_dir.as_path()))
                    .ok_or_else(|| "no machine config directory".to_owned())?;
                crate::app::owner_cmd::machine_relay_config_from_dir(dir)
                    .map_err(|error| error.message)
            })
            .as_ref()
            .map_err(Clone::clone)
    };
    let page_lead = |repo: &str,
                     message: &str,
                     routes: &mut crate::relay::transport::Routes,
                     guard: crate::relay::transport::SendGuard<'_>| {
        let config = relay_config()?;
        super::dwell_pass::page_lead(config, &runner, repo, message, routes, guard)
    };
    let dwell_input = super::dwell_pass::DwellInput {
        observation,
        policy: &policy,
        dwell_policy: &dwell_policy,
        listing: listing.as_deref(),
        apply: args.apply,
        ledger_path,
        state_dir: mutation_control.map(|control| control.state_dir.as_path()),
        relay_running: mutation_control.is_some_and(|control| {
            relay_config().is_ok_and(|config| {
                crate::app::relay_cmd::relay_delivers_overdue(
                    &control.state_dir,
                    config,
                    std::time::SystemTime::now(),
                )
            })
        }),
        page_lead: &page_lead,
        read_page_pr: &|number| {
            read_page_pr_before(actions, &observation.repo, number, args.pass_deadline)
        },
        marker_socket_allowed: &|socket| {
            Ok(relay_config()?
                .sockets
                .iter()
                .any(|allowed| allowed == socket))
        },
        marker_route_active: &|owner, routes| {
            let Some(surface) = &owner.surface else {
                return Ok(false);
            };
            let config = relay_config()?;
            if !config.enabled || config.mode != crate::relay::config::Mode::Send {
                return Ok(false);
            }
            let address = crate::relay::config::Address {
                host: owner.host.clone(),
                surface: surface.clone(),
                socket: owner.cmux_socket.clone(),
            };
            Ok(crate::relay::transport::resolve_before(
                &runner,
                config,
                &crate::app::owner_cmd::local_host(config),
                &address,
                routes,
                args.pass_deadline,
            )
            .is_some())
        },
        now: Utc::now(),
        deadline: args.pass_deadline,
        completed_merge_group_runs: Some(&completed_merge_group_runs),
        autonomy: &args.autonomy,
    };
    mark_phase(actions, "dwell");
    let mut dwell_report = super::dwell_pass::run(
        &dwell_input,
        &reports,
        ledger,
        &super::dwell_pass::GitHubDwellActs {
            actions,
            observation,
            control: mutation_control,
            approval: policy.required_checks.iter().find(|required| {
                required
                    .context
                    .eq_ignore_ascii_case(policy.approval_context.trim())
            }),
        },
    );
    // The scheduling loop: one state, act, deadline and level per covered
    // row, from what this pass already read. See `scheduling_loop`.
    {
        let dwell = ledger
            .dwell
            .get(&super::dwell_pass::dwell_key(
                &observation.repo,
                &observation.base,
            ))
            .cloned();
        super::scheduling_loop::annotate(
            &mut reports,
            observation,
            dwell.as_ref(),
            &mut ledger.loop_seen,
            &quarantine,
            args.apply,
            Utc::now(),
        );
    }
    // The backstop acts only on pull requests the steward declines to own, so
    // it can never contend with the enqueue path above. See `native_arm`.
    mark_phase(actions, "backstop");
    let mut record_notices = std::collections::BTreeMap::new();
    let (native_arm_status, native_arm_failed) =
        if let Some(held) = native_arm_solo_hold(&solo_gate, args.arm_unqueued) {
            (held, false)
        } else if args.arm_unqueued && super::pass_budget::deadline_passed(args.pass_deadline) {
            (
                super::native_arm::NativeArmRepoStatus {
                    policy: format!(
                        "deferred: the pass time budget is spent; nothing armed this pass ({})",
                        super::pass_budget::DEFERRED
                    ),
                    results: Vec::new(),
                },
                false,
            )
        } else if args.arm_unqueued {
            let replay_cache = mutation_control.and_then(|control| {
                let (dir, repo) = (&control.state_dir, &observation.repo);
                super::replay_cache::ReplayCache::new(dir, repo, args.pass_deadline).ok()
            });
            super::native_arm::apply_native_arm_backstop_under(
                actions,
                replay_cache.as_ref(),
                observation,
                // A head a defect-fix removal blocks is never offered to the
                // backstop: a pull request with no row is no candidate.
                // Nor a head the steward ledger holds.
                &super::held_ledger::backstop_candidates(
                    ledger,
                    &observation.repo,
                    reports
                        .iter()
                        .filter(|report| {
                            stall_pass
                                .defect_fix
                                .blocking(&observation.repo, report.number, &report.head_sha)
                                .is_none()
                        })
                        // Nor a head a named check holds.
                        .filter(|row| {
                            super::must_not_be_red::may_offer(observation, &policy, row.number)
                        })
                        .cloned()
                        .collect(),
                ),
                &args.opt_out_label,
                args.apply,
                || {
                    super::native_arm::arming_authority(
                        mutation_control.expect("apply mode requires mutation control"),
                        &observation.repo,
                        &observation.base,
                    )
                },
                Some(&args.autonomy),
                &mut |pr| {
                    let global_dir = global_dir?;
                    if super::solo_entry::poison_fix_exempt(base_poison.as_ref(), pr.fact.number) {
                        return None;
                    }
                    let outcome = super::record_hold::check(
                        actions,
                        observation,
                        pr,
                        ledger,
                        global_dir,
                        args.apply.then_some(ledger_path),
                        Utc::now(),
                    );
                    match outcome {
                        super::record_hold::Outcome::Hold(reason) => Some(reason),
                        super::record_hold::Outcome::Admit(notice) => {
                            record_notices.extend(notice.map(|text| (pr.fact.number, text)));
                            None
                        }
                    }
                },
            )
        } else {
            (
                super::native_arm::NativeArmRepoStatus {
                    policy: "disabled: pass --arm-unqueued to arm green, unqueued, unarmed pull \
                         requests the steward declines to own"
                        .to_owned(),
                    results: Vec::new(),
                },
                false,
            )
        };
    // Which auto-merge requests are the steward's own, for the solo hold.
    super::solo_entry::record_native_arms(
        &args.solo_entry,
        observation,
        &native_arm_status.results,
        args.apply,
        ledger,
    );
    super::native_arm::annotate_carried_refusals(&native_arm_status, &mut reports);
    for report in &mut reports {
        if let Some(notice) = record_notices.remove(&report.number) {
            let mutation = report.mutation.take();
            report.mutation = Some(super::record_hold::with_notice(mutation, notice));
        }
    }
    if args.apply {
        super::record_hold::prune(actions, observation, ledger, args.pass_deadline);
    }
    super::dwell_pass::deliver_pages(&dwell_input, ledger, &mut dwell_report);
    // Infra reruns act on every open pull request, owned or not. A dry run
    // never writes, so it reports what an enforcing pass would re-run.
    let infra_mode = match args.infra_rerun {
        super::infra_rerun::Mode::Enforce if !args.apply => super::infra_rerun::Mode::Shadow,
        mode => mode,
    };
    let (infra_rerun_status, infra_rerun_failed) = super::infra_rerun::sweep(
        &super::infra_rerun::Sweep {
            observation,
            mode: infra_mode,
            approval_context: &args.approval_context,
            excluded_labels: &infra_excluded,
            now_epoch: Utc::now().timestamp(),
            deadline: args.pass_deadline,
            ledger_path: args.apply.then_some(ledger_path),
        },
        ledger,
        &super::infra_rerun::GitHubActs {
            actions,
            repo: &observation.repo,
            required: observation
                .required_checks
                .iter()
                .map(|check| check.context.clone())
                .collect(),
            deadline: args.pass_deadline,
        },
    );
    // Mark the member rows of this pass's red-everywhere episodes, computed
    // before the PR mutations above.
    // One tip read per episode check that the base-poison pass did not read.
    let red_everywhere_base: std::collections::BTreeMap<String, super::red_everywhere::BaseCheck> =
        red_everywhere_pass
            .episode_checks()
            .into_iter()
            .map(|check| {
                let tip = base_poison
                    .as_ref()
                    .and_then(|poison| poison.tip.get(&check).cloned())
                    .unwrap_or_else(|| {
                        super::base_poison::read_tip(
                            &|argv: &[String]| {
                                actions.run_gh(argv).map_err(|error| error.to_string())
                            },
                            &observation.repo,
                            &observation.base,
                            &check,
                            observation
                                .required_checks
                                .iter()
                                .find(|rule| rule.context == check)
                                .and_then(|rule| rule.app_id),
                        )
                    });
                (check, super::red_everywhere::BaseCheck::from_tip(&tip))
            })
            .collect();
    let red_everywhere_status = red_everywhere_pass.annotate(&mut reports, &red_everywhere_base);
    // Flake-classified ejections decided by the enqueue path above, each
    // signature's root cause, and (under apply) its one issue.
    let flake_requeue_status = super::flake_requeue::finish(
        &|argv: &[String]| actions.run_gh(argv).map_err(|error| error.to_string()),
        &policy.ejection_guards.flake_requeue,
        &observation.repo,
        &observation.base,
        ledger,
        args.apply,
        Utc::now(),
    );
    // The queue head's merge-group job GitHub never gave a runner, and
    // approved pull request heads' required jobs: detection and reporting
    // only, nothing is cancelled. See `mq_stall`.
    let mq_stall_status = {
        let mq_policy = &policy.ejection_guards.mq_stall;
        let detection = super::mq_stall::detect(
            &|argv: &[String]| actions.run_gh(argv).map_err(|error| error.to_string()),
            observation,
            (mq_policy.pr_mode != crate::merge_steward::mq_stall::MqStallMode::Off)
                .then_some(policy.approval_context.as_str()),
            mq_policy.minutes,
            Utc::now(),
        );
        super::mq_stall::status(mq_policy, detection)
    };
    let mq_stall_errors = mq_stall_status.errors();
    let mut unhealthy = (args.preempt_capacity && observation.preemption_error.is_some())
        || !mq_stall_errors.is_empty()
        || !bot_adoption_errors.is_empty()
        || native_arm_failed
        || infra_rerun_failed
        || pr_mutation_failed
        || recovery_witness_error.is_some()
        || terminal_handoff_reconcile_error.is_some()
        || wedge_reconcile_error.is_some()
        || wedge_observation_error.is_some()
        // Another process holding the control lock is mid-mutation, not a
        // fault: the next pass reconciles.
        || uncertain_reconcile_error
            .as_deref()
            .is_some_and(|error| !error.contains("another Shipyard process is performing"))
        || uncertain_mutations
            .iter()
            .any(|result| result.outcome == "uncertain");
    let mut planned_cancellations = Vec::new();
    if args.coalesce {
        let current_heads = current_pull_request_heads(&observation.prs);
        let opted_out = excluded_pull_requests(
            observation,
            &args.opt_out_label,
            &args.managed_label,
            &args.handoff_context,
            &args.provenance_blocking_labels,
        );
        planned_cancellations.extend(plan_run_coalescing(
            &observation.runs,
            &current_heads,
            &observation.merge_group_heads,
            &opted_out,
        ));
        planned_cancellations
            .retain(|cancellation| !reserved_wedge_run_ids.contains(&cancellation.run_id));
    }
    planned_cancellations.extend(plan_repo_capacity_preemptions(
        args,
        observation,
        ledger,
        remaining_preemptions,
    ));
    let capacity_preemptions_planned = planned_cancellations
        .iter()
        .filter(|cancellation| {
            matches!(
                cancellation.reason,
                RunCancellationReason::AdvisoryPreambleCapacityTheft
                    | RunCancellationReason::LowerPriorityBranchPreamble
            )
        })
        .count();
    let mut cancellations = Vec::new();
    if args.apply
        && let Some(candidate) = wedge_candidates.first()
        && args.autonomy.clamped_now().is_none()
    {
        let report = super::stale_pr_wedge::apply_candidate(
            actions,
            observation,
            candidate,
            &args.opt_out_label,
            &args.managed_label,
            &args.handoff_context,
            &args.provenance_blocking_labels,
            ledger_path,
            ledger,
            mutation_control.expect("apply mode requires mutation control"),
        );
        unhealthy |= report.error.is_some();
        cancellations.push(report);
    }
    for cancellation in planned_cancellations {
        // A clamp written since the pass started stops the next cancel.
        let clamp_now = if args.apply {
            args.autonomy.clamped_now()
        } else {
            None
        };
        let (mutation, error) = if clamp_now.is_some() {
            (Some("skipped_autonomy_clamp".to_owned()), None)
        } else if args.apply {
            apply_run_cancellation(
                actions,
                observation,
                &cancellation,
                &args.opt_out_label,
                &args.managed_label,
                &args.handoff_context,
                &args.provenance_blocking_labels,
                ledger_path,
                ledger,
                mutation_control.expect("apply mode requires mutation control"),
            )
        } else {
            (None, None)
        };
        if error.is_some() {
            unhealthy = true;
        }
        cancellations.push(CancellationReport {
            run_id: cancellation.run_id,
            reason: cancellation_reason_label(cancellation.reason),
            mutation,
            error,
        });
    }
    // Last, so that its reads can only use time the work above left over.
    let suspects = stall_pass.headgreen.as_ref().map(|queue| {
        super::queue_culprit::find(
            &|argv: &[String]| actions.run_gh(argv).map_err(|error| error.to_string()),
            &|| super::pass_budget::deadline_passed(args.pass_deadline),
            observation,
            queue,
        )
    });
    stall_lines.extend(
        suspects
            .iter()
            .flat_map(super::queue_culprit::Report::lines),
    );
    (
        RepoReport {
            base_poison: base_poison_report,
            mq_stall: Some(mq_stall_status),
            merge_group_stalled: Some(serde_json::json!({
                "mode": stall_pass.mode,
                "config_error": policy.ejection_guards.dequeue_doomed_groups_error,
                "lines": stall_lines,
                "entries": stall_pass.entries,
                "reads": "three per queue entry whose group head has no active run; two (check runs, statuses) per entry whose group head has one, none under off; two more (job, log) per reported-failure candidate; when two neighbours in a HEADGREEN queue failed one context, one per group and the jobs and logs to compare",
                "possible_culprits": suspects,
            })),
            uncertain_mutations,
            api_calls: None,
            rate_limit_deferred: None,
            exit_reasons: Vec::new(),
            ci_health: Vec::new(),
            ci_health_diagnostics: Vec::new(),
            landing: None,
            dwell: Some(dwell_report),
            infra_rerun: Some(infra_rerun_status),
            red_everywhere: Some(red_everywhere_status),
            flake_requeue: Some(flake_requeue_status),
            invariants: Vec::new(),
            solo_entry: solo_line,
            must_not_be_red: Some(policy.ejection_guards.must_not_be_red.clone())
                .filter(|setting| !setting.checks.is_empty() || setting.error.is_some()),
            recovery_store,
            repo: observation.repo.clone(),
            base: args.base.clone(),
            allow_auto_merge: observation.allow_auto_merge,
            merge_queue: observation.merge_queue,
            merge_path: policy.merge_path().to_owned(),
            required_contexts: observation
                .required_checks
                .iter()
                .map(RequiredCheck::label)
                .collect(),
            blocked_summary: super::blocked_on::summarize(&reports, Utc::now()),
            prs: reports,
            cancellations,
            native_auto_merge_backstop: native_arm_status,
            stale_pr_run_wedge: super::stale_pr_wedge::repo_status(
                Some(observation),
                wedge_candidates,
                ledger,
                &observation.repo,
            ),
            errors: observation
                .preemption_error
                .iter()
                .filter(|_| args.preempt_capacity)
                .cloned()
                .chain(recovery_witness_error)
                .chain(uncertain_reconcile_error)
                .chain(terminal_handoff_reconcile_error)
                .chain(wedge_reconcile_error)
                .chain(wedge_observation_error)
                .chain(superseded_rate_limit)
                .chain(structured_hold_rate_limit)
                .chain(mq_stall_errors)
                .chain(bot_adoption_errors)
                .collect(),
        },
        unhealthy,
        capacity_preemptions_planned,
    )
}

/// [`apply_pr_plans_with_listing`] without the listing, for tests.
#[cfg(test)]
pub(super) fn apply_pr_plans(
    actions: &GitHubActions,
    args: &StewardCommandArgs,
    observation: &RepoObservation,
    policy: &StewardPolicy,
    ledger_path: &Path,
    ledger: &mut StewardLedger,
    mutation_control: Option<&MutationControl>,
) -> (Vec<PrReport>, bool) {
    let (reports, unhealthy, _) = apply_pr_plans_with_listing(
        actions,
        args,
        observation,
        policy,
        ledger_path,
        ledger,
        mutation_control,
    );
    (reports, unhealthy)
}

/// [`apply_pr_plans`], also handing back the open-pull-request listing the
/// carried-commit check read this pass, when it read one.
#[cfg(test)]
pub(super) fn apply_pr_plans_with_listing(
    actions: &GitHubActions,
    args: &StewardCommandArgs,
    observation: &RepoObservation,
    policy: &StewardPolicy,
    ledger_path: &Path,
    ledger: &mut StewardLedger,
    mutation_control: Option<&MutationControl>,
) -> (
    Vec<PrReport>,
    bool,
    Option<Vec<super::carried_commits::OpenPr>>,
) {
    apply_pr_plans_with_poison(
        actions,
        args,
        observation,
        policy,
        ledger_path,
        ledger,
        mutation_control,
        None,
        None,
        None,
    )
}

/// [`apply_pr_plans_with_listing`] under this pass's merge-group reading
/// ([`super::base_poison`]).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_pr_plans_with_poison(
    actions: &GitHubActions,
    args: &StewardCommandArgs,
    observation: &RepoObservation,
    policy: &StewardPolicy,
    ledger_path: &Path,
    ledger: &mut StewardLedger,
    mutation_control: Option<&MutationControl>,
    base_poison: Option<&super::base_poison::RepoPoison>,
    merge_group_stall: Option<&super::merge_group_stall::StallPass>,
    solo_entry: Option<&super::solo_entry::Gate>,
) -> (
    Vec<PrReport>,
    bool,
    Option<Vec<super::carried_commits::OpenPr>>,
) {
    apply_pr_plans_with_review(
        actions,
        args,
        observation,
        policy,
        ledger_path,
        ledger,
        mutation_control,
        base_poison,
        merge_group_stall,
        solo_entry,
        false,
    )
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn apply_pr_plans_with_review(
    actions: &GitHubActions,
    args: &StewardCommandArgs,
    observation: &RepoObservation,
    policy: &StewardPolicy,
    ledger_path: &Path,
    ledger: &mut StewardLedger,
    mutation_control: Option<&MutationControl>,
    base_poison: Option<&super::base_poison::RepoPoison>,
    merge_group_stall: Option<&super::merge_group_stall::StallPass>,
    solo_entry: Option<&super::solo_entry::Gate>,
    inspect_optional_review: bool,
) -> (
    Vec<PrReport>,
    bool,
    Option<Vec<super::carried_commits::OpenPr>>,
) {
    let mut unhealthy = false;
    let mutation_context = mutation_control.map(|mutation_control| MutationApplyContext {
        actions,
        observation,
        ledger_path,
        mutation_control,
        pass_deadline: args.pass_deadline,
        approval_blockers: std::cell::RefCell::default(),
        carried_commits: std::cell::RefCell::default(),
        changed_files: std::cell::RefCell::default(),
        unpark: std::cell::RefCell::default(),
        ejection_guards: policy.ejection_guards.clone(),
        autonomy: Some(&args.autonomy),
        base_poison,
        defect_fix: merge_group_stall.map(|stall| &stall.defect_fix),
        solo_entry,
    });
    let mut sweep_pass = super::unapproved_admission::SweepPass::new(args.unapproved_dequeue);
    let held_pass = super::held_withdrawal::pass_name(Utc::now());
    if args.apply {
        super::unapproved_admission::prune(ledger, observation);
        super::held_withdrawal::prune(ledger, observation);
        if let Some(context) = mutation_context.as_ref() {
            if let Err(error) = super::held_withdrawal::settle_all_uncertain(context) {
                eprintln!("runner steward: {error}");
                unhealthy = true;
            }
            // Comments a crash left owed. See `held_withdrawal`.
            for error in super::held_withdrawal::replay_pending(context, ledger) {
                eprintln!("runner steward: {error}");
                unhealthy = true;
            }
        }
    }
    // Rows are evaluated in `pass_budget` order, so that admission work comes
    // first and a row an earlier pass deferred is not deferred again, then
    // reported in census order.
    let census_decisions = observation
        .prs
        .iter()
        .map(|pr| {
            classify_pr(
                &pr.fact,
                policy,
                &attempts_for(ledger, &observation.repo, &pr.fact),
            )
        })
        .collect::<Vec<_>>();
    let mut order = super::pass_budget::processing_order(
        &observation.repo,
        &observation.base,
        &observation.prs,
        &census_decisions,
        ledger,
    );
    if let Some(solo) = solo_entry.and_then(super::solo_entry::Gate::admitted_solo)
        && let Some(end) = order
            .iter()
            .position(|&index| observation.prs[index].fact.number == solo)
        && let Some(start) = order[..end].iter().position(|&index| {
            let pr = &observation.prs[index];
            census_decisions[index] == StewardDecision::ArmMergeQueue
                && pr.fact.queue_position.is_none()
                && !pr.fact.auto_merge_active
                && !super::held_withdrawal::applies(pr)
        })
    {
        order[start..=end].rotate_right(1);
    }
    let mut budget = super::pass_budget::PassBudget::new(args.pass_deadline);
    let mut evaluate = |pr: &ObservedPr| {
        let attempts = attempts_for(ledger, &observation.repo, &pr.fact);
        let mut decision = classify_pr(&pr.fact, policy, &attempts);
        let mut reobserved: Option<Box<ObservedPr>> = None;
        // Every open PR on the base, owned or not, on every merge path:
        // an arm or queue entry whose current head the approval gate does
        // not admit is withdrawn before anything else acts on it. See
        // `unapproved_admission`.
        // A hold label withdraws admission already granted (queued or
        // armed), approved or not; it replaces the unapproved sweep for that
        // pull request. See `held_withdrawal`.
        let withdrawal = super::held_withdrawal::applies(pr).then(|| {
            super::held_withdrawal::withdraw(
                mutation_context.as_ref(),
                args.apply,
                pr,
                &held_pass,
                ledger,
            )
        });
        // A label removed since the census: judge the pull request as if it
        // had none, this pass.
        let held = withdrawal
            .as_ref()
            .is_some_and(|withdrawal| !withdrawal.label_removed);
        let (stale_mutation, stale_error) = match withdrawal {
            Some(withdrawal) if held => (withdrawal.mutation, withdrawal.error),
            skipped => {
                let (mutation, error) = if super::unapproved_admission::applies(pr, &decision) {
                    super::unapproved_admission::sweep(
                        actions,
                        observation,
                        mutation_context.as_ref(),
                        args.apply,
                        pr,
                        &decision,
                        &mut sweep_pass,
                        ledger,
                    )
                } else {
                    (None, None)
                };
                (
                    match (skipped.and_then(|withdrawal| withdrawal.mutation), mutation) {
                        (Some(skipped), Some(next)) => Some(format!("{skipped},{next}")),
                        (skipped, next) => skipped.or(next),
                    },
                    error,
                )
            }
        };
        unhealthy |= stale_error.is_some();
        let fold = |mutation: Option<String>, error: Option<String>| {
            (
                match (stale_mutation.clone(), mutation) {
                    (Some(stale), Some(next)) => Some(format!("{stale},{next}")),
                    (stale, next) => stale.or(next),
                },
                match (stale_error.clone(), error) {
                    (Some(stale), Some(next)) => Some(format!("{stale}; {next}")),
                    (stale, next) => stale.or(next),
                },
            )
        };
        if let Some(report) =
            super::poison_pause::waiting_report(ledger, observation, pr, &decision)
        {
            return report;
        }
        // While the base is poisoned a queued entry only burns a gate:
        // remove it and remember its place. See `poison_pause`.
        if !stale_mutation
            .as_deref()
            .is_some_and(|mutation| mutation.contains("dequeued_"))
            && let Some(mut report) = super::poison_pause::pause_pr(
                mutation_context.as_ref(),
                // A clamp written since the pass started stops the removal.
                args.apply && (base_poison.is_none() || args.autonomy.clamped_now().is_none()),
                observation,
                pr,
                &decision,
                base_poison,
                ledger,
            )
        {
            unhealthy |= report.error.is_some();
            (report.mutation, report.error) = fold(report.mutation, report.error);
            return report;
        }
        // A merge group that can never finish: dequeue the doomed entry
        // (or say it would). See `merge_group_stall`.
        if !stale_mutation
            .as_deref()
            .is_some_and(|mutation| mutation.contains("dequeued_"))
            && let Some(stall) = merge_group_stall
            && let Some(mut report) = match mutation_context.as_ref() {
                Some(context) => super::merge_group_stall::decide(
                    stall,
                    args.apply,
                    &observation.repo,
                    pr,
                    &decision,
                    ledger,
                    &super::merge_group_stall::GitHubActs { context },
                    Utc::now(),
                ),
                None => super::merge_group_stall::decide(
                    stall,
                    false,
                    &observation.repo,
                    pr,
                    &decision,
                    ledger,
                    &super::merge_group_stall::NoActs,
                    Utc::now(),
                ),
            }
        {
            unhealthy |= report.error.is_some();
            (report.mutation, report.error) = fold(report.mutation, report.error);
            return report;
        }
        if let Some(mut report) =
            provenance_blocked_report(mutation_context.as_ref(), pr, policy, &decision, ledger)
        {
            unhealthy |= report.error.is_some();
            (report.mutation, report.error) = fold(report.mutation, report.error);
            return report;
        }
        let (mut mutation, mut error) = (None, None);
        if args.apply && matches!(decision, StewardDecision::Queued { .. }) {
            match reconcile_queued_success_continuation(
                ledger_path,
                ledger,
                &observation.repo,
                &observation.base,
                pr.fact.number,
                &pr.fact.head_sha,
            ) {
                Ok(true) => mutation = Some("success_continuation_reconciled".to_owned()),
                Ok(false) => {}
                Err(failure) => error = Some(failure.message),
            }
        }
        if args.apply && error.is_none() {
            if let Some(context) = mutation_context.as_ref() {
                let (management_mutation, management_error) =
                    reconcile_management_label(context, pr, policy, &decision, ledger);
                if let Some(management_mutation) = management_mutation {
                    mutation = Some(mutation.map_or(management_mutation.clone(), |prior| {
                        format!("{prior},{management_mutation}")
                    }));
                }
                error = management_error;
            } else {
                error = Some("management mutation requires mutation control".to_owned());
            }
        }
        if args.apply
            && error.is_none()
            && let Some(context) = mutation_context.as_ref()
        {
            let (stacked_mutation, stacked_error) =
                super::stale_stacked_label::reconcile_stale_stacked_label(context, pr, ledger);
            if let Some(stacked_mutation) = stacked_mutation {
                mutation = Some(mutation.map_or(stacked_mutation.clone(), |prior| {
                    format!("{prior},{stacked_mutation}")
                }));
            }
            error = stacked_error;
        }
        if args.apply
            && error.is_none()
            && let Some(context) = mutation_context.as_ref()
        {
            let (unpark_mutation, unpark_error) =
                super::unpark::reconcile_unpark(context, pr, ledger);
            if let Some(unpark_mutation) = unpark_mutation {
                mutation = Some(mutation.map_or(unpark_mutation.clone(), |prior| {
                    format!("{prior},{unpark_mutation}")
                }));
            }
            error = unpark_error;
        }
        if args.apply && error.is_none() {
            if let Some(context) = mutation_context.as_ref() {
                let (recovery_mutation, recovery_error) =
                    reconcile_recovery_signal(context, pr, policy, &decision, ledger);
                // A clear can lift the only thing the decision waited on;
                // act on the live head now rather than a pass later.
                let reclassification = if recovery_error.is_none() {
                    super::recovery::reclassify_after_recovery_clear(
                        context,
                        pr,
                        policy,
                        &decision,
                        recovery_mutation.as_deref(),
                        ledger,
                    )
                } else {
                    RecoveryClearReclassification::Unchanged
                };
                if let Some(recovery_mutation) = recovery_mutation {
                    mutation = Some(mutation.map_or(recovery_mutation.clone(), |prior| {
                        format!("{prior},{recovery_mutation}")
                    }));
                }
                match reclassification {
                    RecoveryClearReclassification::Unchanged => {}
                    RecoveryClearReclassification::Reclassified(live, live_decision) => {
                        reobserved = Some(live);
                        decision = live_decision;
                    }
                    RecoveryClearReclassification::ReadFailed(read_error) => {
                        let note = format!("recovery_clear_reread_failed:{read_error}");
                        mutation =
                            Some(mutation.map_or(note.clone(), |prior| format!("{prior},{note}")));
                    }
                }
                error = recovery_error;
            } else {
                error = Some("recovery mutation requires mutation control".to_owned());
            }
            if args.wake_owner
                && error.is_none()
                && super::recovery::should_wake_owner(
                    &observation.repo,
                    pr,
                    &decision,
                    ledger,
                    chrono::Utc::now(),
                )
            {
                if let Some(context) = mutation_context.as_ref() {
                    match super::recovery::wake_owner_comment(context, pr, &decision, ledger) {
                        Ok(action) => {
                            mutation = Some(
                                mutation
                                    .map_or(action.clone(), |prior| format!("{prior},{action}")),
                            );
                        }
                        Err(wake_error) => error = Some(wake_error),
                    }
                } else {
                    error = Some("owner wake requires mutation control".to_owned());
                }
            }
        }
        let pr = reobserved.as_deref().unwrap_or(pr);
        if args.apply
            && error.is_none()
            && pr.fact.auto_merge_active
            && !held
            && super::exact_head_merge::owns_for_disarm(&decision, &pr.fact)
        {
            // An armed request survives a later push by anyone with
            // write access, and the steward admits an owned head itself,
            // so none is left armed on an owned PR on any base, approved
            // or not. See `exact_head_merge`.
            if let Some(context) = mutation_context.as_ref() {
                let (disarm_mutation, disarm_error) =
                    super::exact_head_merge::disarm_owned_auto_merge(context, pr, ledger);
                if let Some(disarm_mutation) = disarm_mutation {
                    mutation = Some(mutation.map_or(disarm_mutation.clone(), |prior| {
                        format!("{prior},{disarm_mutation}")
                    }));
                }
                error = disarm_error;
            } else {
                error = Some("auto-merge disarm requires mutation control".to_owned());
            }
        }
        if args.apply && error.is_none() {
            if let Some(context) = mutation_context.as_ref() {
                let (pr_mutation, pr_error) = mutate_pr_with_recovery(
                    context,
                    pr,
                    policy,
                    &decision,
                    ledger,
                    args.recover_hosted_setup_eviction_priority,
                );
                if let Some(pr_mutation) = pr_mutation {
                    mutation = Some(mutation.map_or(pr_mutation.clone(), |prior| {
                        format!("{prior},{pr_mutation}")
                    }));
                }
                error = pr_error;
            } else {
                error = Some("PR mutation requires mutation control".to_owned());
            }
        }
        unhealthy |= error.is_some();
        let (mutation, error) = fold(mutation, error);
        PrReport {
            number: pr.fact.number,
            head_sha: pr.fact.head_sha.clone(),
            decision,
            mutation,
            error,
            blocked: super::blocked_on::Stall::default(),
            required_checks: Vec::new(),
        }
    };
    let mut indexed = Vec::with_capacity(order.len());
    for index in order {
        let pr = &observation.prs[index];
        // Past the budget nothing more is read or written for any row: the
        // row keeps its census decision and is never admitted this pass.
        let report = match budget.exhausted() {
            Some(why) => {
                super::pass_budget::deferred_report(pr, census_decisions[index].clone(), why)
            }
            None => evaluate(pr),
        };
        if let Some(gate) = solo_entry {
            gate.forfeit_after_refusal(&report);
        }
        budget.observe(&report);
        indexed.push((index, report));
    }
    indexed.sort_by_key(|(index, _)| *index);
    let mut reports = indexed
        .into_iter()
        .map(|(_, report)| report)
        .collect::<Vec<_>>();
    super::pass_budget::record_deferred(ledger, &observation.repo, &reports);
    // Structured holds: one read per held pull request, and under enforce
    // the lift or close its met condition asks for. Attached after
    // `blocked_on` fills each row. See `structured_holds`.
    let structured_holds = {
        let stop = || budget.exhausted().is_some();
        super::structured_holds::run(
            actions,
            &observation.repo,
            &observation.prs,
            policy,
            args.apply,
            mutation_context.as_ref(),
            &mut ledger.structured_holds,
            &stop,
        )
    };
    ledger
        .structured_hold_rate_limit
        .clone_from(&structured_holds.rate_limit);
    let listing = mutation_context
        .as_ref()
        .and_then(|context| context.carried_commits.borrow_mut().take_open());
    let approval_blockers = mutation_context
        .map(|context| context.approval_blockers.take())
        .unwrap_or_default();
    // A head this pass found held stays held after its HOLD comment is
    // deleted or edited. See `held_ledger`.
    super::held_ledger::record(ledger, &observation.repo, &approval_blockers, Utc::now());
    // Which check or status each required rule selects, so a rollout can
    // prove this host picks the verdict App's status before a ruleset binds it.
    for report in &mut reports {
        if let Some(pr) = observation
            .prs
            .iter()
            .find(|pr| pr.fact.number == report.number)
        {
            report.required_checks = crate::merge_steward::required_selections(&pr.fact, policy);
        }
    }
    // Head commit dates never change, so they are cached beside the ledger.
    let commit_dates =
        ledger_path
            .parent()
            .map_or_else(crate::gate_cost::ReadCache::disabled, |state_dir| {
                crate::gate_cost::ReadCache::open(
                    &state_dir.join("steward-read-cache"),
                    std::time::SystemTime::now(),
                )
            });
    super::blocked_on::annotate_cached(
        actions,
        observation,
        policy,
        ledger,
        &approval_blockers,
        true,
        inspect_optional_review,
        &mut reports,
        &commit_dates,
    );
    unhealthy |= super::structured_holds::attach(&structured_holds, &mut reports);
    // A red row whose checks ran on a long-stale merge ref, on an approved
    // head, reads `stale_merge_ref`; the dwell pass retriggers it.
    super::stale_merge_ref::annotate(actions, observation, policy, ledger, &mut reports);
    // An approved head held UNSTABLE on a red non-advisory check goes to the
    // repair lane, within its route limit. See `unstable_repair`.
    super::unstable_repair::annotate(observation, policy, ledger, &mut reports, args.apply);
    if args.apply {
        super::must_not_be_red::prune(
            &mut ledger.must_not_be_red_waits,
            &observation.repo,
            &observation.prs.iter().map(|pr| pr.fact.number).collect(),
        );
    }
    if let Some(stall) = merge_group_stall {
        super::merge_group_stall::annotate(stall, &mut reports);
        super::merge_group_stall::annotate_defect_fix(
            &stall.defect_fix,
            &observation.repo,
            ledger,
            &mut reports,
        );
    }
    // Apply passes only: they persist the ledger, so the per-head cache holds
    // and a blocked backlog costs nothing between rechecks.
    if args.apply {
        let stop = || budget.exhausted().is_some();
        ledger.superseded_rate_limit = super::superseded::annotate(
            actions,
            observation,
            ledger,
            &mut reports,
            Utc::now(),
            &stop,
        );
    }
    (reports, unhealthy, listing)
}

fn provenance_blocked_report(
    mutation_context: Option<&MutationApplyContext<'_>>,
    pr: &ObservedPr,
    policy: &StewardPolicy,
    decision: &StewardDecision,
    ledger: &mut StewardLedger,
) -> Option<PrReport> {
    if !matches!(decision, StewardDecision::ProvenanceBlocked { .. }) {
        return None;
    }
    let (mutation, error) = mutation_context.map_or((None, None), |context| {
        reconcile_recovery_signal(context, pr, policy, decision, ledger)
    });
    Some(PrReport {
        number: pr.fact.number,
        head_sha: pr.fact.head_sha.clone(),
        decision: decision.clone(),
        mutation,
        error,
        blocked: super::blocked_on::Stall::default(),
        required_checks: Vec::new(),
    })
}

pub(super) fn plan_repo_capacity_preemptions(
    args: &StewardCommandArgs,
    observation: &RepoObservation,
    ledger: &StewardLedger,
    remaining_preemptions: usize,
) -> Vec<RunCancellation> {
    if !args.preempt_capacity
        || args.max_preemptions_per_head == 0
        || observation.preemption_error.is_some()
    {
        return Vec::new();
    }
    let Some(pressure) = queue_front_pressure(observation) else {
        return Vec::new();
    };
    let prefix = format!("{}:", observation.repo);
    let attempted = ledger
        .preemption_attempts
        .iter()
        .filter(|(_, count)| **count >= args.max_preemptions_per_head)
        .filter_map(|(key, _)| key.strip_prefix(&prefix).map(str::to_owned))
        .collect();
    let opted_out = excluded_pull_requests(
        observation,
        &args.opt_out_label,
        &args.managed_label,
        &args.handoff_context,
        &args.provenance_blocking_labels,
    );
    plan_capacity_preemptions(
        &observation.runs,
        &opted_out,
        &observation.capacity_preemption_policy,
        &pressure,
        &attempted,
        remaining_preemptions,
    )
}

fn excluded_pull_requests(
    observation: &RepoObservation,
    opt_out_label: &str,
    managed_label: &str,
    handoff_context: &str,
    provenance_blocking_labels: &[String],
) -> std::collections::BTreeSet<u64> {
    let mut excluded = opted_out_pull_requests(&observation.prs, opt_out_label);
    excluded.extend(
        observation
            .prs
            .iter()
            .filter(|pr| !pull_request_is_managed(pr, managed_label, handoff_context))
            .map(|pr| pr.fact.number),
    );
    excluded.extend(
        observation
            .prs
            .iter()
            .filter(|pr| pull_request_provenance_blocked(pr, provenance_blocking_labels))
            .map(|pr| pr.fact.number),
    );
    excluded
}

pub(super) fn cancellation_reason_label(reason: RunCancellationReason) -> String {
    serde_json::to_value(reason)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{reason:?}").to_ascii_lowercase())
}

pub(super) fn queue_front_pressure(observation: &RepoObservation) -> Option<QueueFrontPressure> {
    let front = queue_front_pr(observation)?;
    let head_sha = observation
        .merge_group_heads
        .get(&front.fact.number)?
        .to_owned();
    let enqueued_at = observation
        .merge_group_enqueued_at
        .get(&front.fact.number)?;
    Some(QueueFrontPressure {
        head_sha,
        old_enough: timestamp_old_enough(enqueued_at),
    })
}

pub(super) fn queue_front_head(observation: &RepoObservation) -> Option<&str> {
    let front = queue_front_pr(observation)?;
    observation
        .merge_group_heads
        .get(&front.fact.number)
        .map(String::as_str)
}

pub(super) fn queue_front_pr(observation: &RepoObservation) -> Option<&ObservedPr> {
    Some(
        observation
            .prs
            .iter()
            .filter_map(|pr| pr.fact.queue_position.map(|position| (position, pr)))
            .min_by_key(|(position, _)| *position)?
            .1,
    )
}

pub(super) fn timestamp_old_enough(timestamp: &str) -> bool {
    DateTime::parse_from_rfc3339(timestamp).is_ok_and(|created| {
        (Utc::now() - created.with_timezone(&Utc)).num_seconds() >= PREEMPT_AFTER_SECS
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_run_cancellation(
    actions: &GitHubActions,
    observation: &RepoObservation,
    cancellation: &RunCancellation,
    opt_out_label: &str,
    managed_label: &str,
    handoff_context: &str,
    provenance_blocking_labels: &[String],
    ledger_path: &Path,
    ledger: &mut StewardLedger,
    mutation_control: &MutationControl,
) -> (Option<String>, Option<String>) {
    if matches!(
        cancellation.reason,
        RunCancellationReason::AdvisoryPreambleCapacityTheft
            | RunCancellationReason::LowerPriorityBranchPreamble
    ) {
        return apply_capacity_preemption(
            &CapacityApplyContext {
                actions,
                observation,
                cancellation,
                ledger_path,
                mutation_control,
                managed_label,
                handoff_context,
                provenance_blocking_labels,
            },
            opt_out_label,
            ledger,
        );
    }
    if !coalescing_reason_authorizes(cancellation.reason) {
        return (
            Some("skipped_non_authorizing_cancellation_reason".to_owned()),
            None,
        );
    }
    let Some(observed) = observation
        .runs
        .iter()
        .find(|run| run.id == cancellation.run_id)
    else {
        return (None, Some("planned run observation disappeared".to_owned()));
    };
    apply_superseded_run_cancellation(
        actions,
        observation,
        observed,
        cancellation,
        opt_out_label,
        managed_label,
        handoff_context,
        provenance_blocking_labels,
        ledger,
        mutation_control,
    )
}

#[allow(clippy::too_many_arguments)]
fn apply_superseded_run_cancellation(
    actions: &GitHubActions,
    observation: &RepoObservation,
    observed: &StewardRun,
    cancellation: &RunCancellation,
    opt_out_label: &str,
    managed_label: &str,
    handoff_context: &str,
    provenance_blocking_labels: &[String],
    ledger: &mut StewardLedger,
    mutation_control: &MutationControl,
) -> (Option<String>, Option<String>) {
    match revalidate_coalescing_cancellation(
        actions,
        observation,
        observed,
        cancellation,
        opt_out_label,
        managed_label,
        handoff_context,
        provenance_blocking_labels,
    ) {
        Ok(false) => (Some("skipped_after_live_revalidation".to_owned()), None),
        Ok(true) => match acquire_final_cancellation_guard(
            actions,
            observation,
            observed,
            cancellation,
            opt_out_label,
            managed_label,
            handoff_context,
            provenance_blocking_labels,
            mutation_control,
        ) {
            Ok(guard) => {
                send_superseded_cancellation(actions, observation, cancellation, ledger, guard)
            }
            Err(result) => result,
        },
        Err(error) => (None, Some(error)),
    }
}

#[allow(clippy::too_many_arguments)]
fn acquire_final_cancellation_guard(
    actions: &GitHubActions,
    observation: &RepoObservation,
    observed: &StewardRun,
    cancellation: &RunCancellation,
    opt_out_label: &str,
    managed_label: &str,
    handoff_context: &str,
    provenance_blocking_labels: &[String],
    mutation_control: &MutationControl,
) -> Result<MergeQueueMutationGuard, (Option<String>, Option<String>)> {
    let guard = acquire_run_mutation_guard(
        mutation_control,
        observation,
        observed,
        &format!("runner steward cancel run {}", cancellation.run_id),
    )
    .map_err(|error| (None, Some(error)))?;
    match revalidate_coalescing_cancellation(
        actions,
        observation,
        observed,
        cancellation,
        opt_out_label,
        managed_label,
        handoff_context,
        provenance_blocking_labels,
    ) {
        Ok(false) => {
            return Err(finish_guard_skip(
                guard,
                "skipped_after_final_live_revalidation",
            ));
        }
        Err(error) => {
            return Err(finish_guard_error(
                guard,
                "final_revalidation_failed",
                &error,
            ));
        }
        Ok(true) => {}
    }
    match authoritative_head_still_superseded(
        actions,
        observation,
        observed,
        cancellation,
        opt_out_label,
        managed_label,
        handoff_context,
        provenance_blocking_labels,
    ) {
        Ok(false) => {
            return Err(finish_guard_skip(
                guard,
                "skipped_after_final_authority_check",
            ));
        }
        Err(error) => {
            return Err(finish_guard_error(
                guard,
                "final_authority_check_failed",
                &error,
            ));
        }
        Ok(true) => {}
    }
    let Some(pr_number) = observed
        .pull_request_number
        .or_else(|| merge_group_pr_number(observed))
    else {
        let error = format!("workflow run {} lost pull-request identity", observed.id);
        return Err(finish_guard_error(
            guard,
            "final_run_identity_missing",
            &error,
        ));
    };
    match exact_run_still_queued(actions, observation, observed, cancellation, pr_number) {
        Ok(true) => Ok(guard),
        Ok(false) => Err(finish_guard_skip(
            guard,
            "skipped_after_final_exact_run_check",
        )),
        Err(error) => Err(finish_guard_error(
            guard,
            "final_exact_run_check_failed",
            &error,
        )),
    }
}

fn finish_guard_skip(
    guard: MergeQueueMutationGuard,
    outcome: &str,
) -> (Option<String>, Option<String>) {
    match guard.finish(outcome) {
        Ok(()) => (Some(outcome.to_owned()), None),
        Err(error) => (None, Some(error)),
    }
}

fn finish_guard_error(
    guard: MergeQueueMutationGuard,
    outcome: &str,
    error: &str,
) -> (Option<String>, Option<String>) {
    let audit_error = guard.finish(outcome).err();
    (
        None,
        Some(format!(
            "{error}{}",
            audit_error.map_or_else(String::new, |audit_error| format!(
                "; mutation audit also failed: {audit_error}"
            ))
        )),
    )
}

fn send_superseded_cancellation(
    actions: &GitHubActions,
    observation: &RepoObservation,
    cancellation: &RunCancellation,
    ledger: &mut StewardLedger,
    guard: MergeQueueMutationGuard,
) -> (Option<String>, Option<String>) {
    match actions.cancel_workflow_run(&observation.repo, cancellation.run_id) {
        Ok(()) => {
            if let Err(error) = guard.finish("cancel_accepted") {
                return (
                    Some("cancelled".to_owned()),
                    Some(format!(
                        "cancel accepted but mutation audit failed: {error}"
                    )),
                );
            }
            record_audit(
                ledger,
                &observation.repo,
                &format!("run:{}", cancellation.run_id),
                "cancel_revalidated_queued_run",
            );
            (Some("cancelled".to_owned()), None)
        }
        Err(error) => {
            let message = error.to_string();
            if definitive_cancel_rejection(&message) {
                let audit_error = guard.finish("rejected").err();
                return (
                    Some("cancel_rejected".to_owned()),
                    Some(format!(
                        "{message}{}",
                        audit_error.map_or_else(String::new, |audit_error| format!(
                            "; mutation audit also failed: {audit_error}"
                        ))
                    )),
                );
            }
            (None, Some(message))
        }
    }
}

fn definitive_cancel_rejection(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("http 409")
        || lower.contains("http 422")
        || lower.contains("already completed")
        || lower.contains("cannot cancel")
        || lower.contains("can't cancel")
        || lower.contains("not in progress")
}

fn reconcile_stall_removals(
    pass: &mut super::merge_group_stall::StallPass,
    ledger: &mut StewardLedger,
    apply: bool,
    global_dir: Option<&std::path::Path>,
    path: &std::path::Path,
    settle: impl FnOnce(&mut StewardLedger, &super::defect_fix_removals::Reading) -> Vec<String>,
    now: DateTime<Utc>,
) -> Vec<String> {
    let mut cache = ledger.removal_ledger.clone();
    let mut lines = if apply {
        let removals = super::defect_fix_removals::read_fleet(global_dir, path, &mut cache, now);
        settle(ledger, &removals)
    } else {
        Vec::new()
    };
    pass.defect_fix = super::defect_fix_removals::read_fleet(global_dir, path, &mut cache, now);
    if apply {
        ledger.removal_ledger = cache;
    }
    lines.extend(pass.defect_fix.lines());
    lines
}

#[cfg(test)]
mod stall_removal_tests {
    use super::*;
    use crate::app::merge_steward_cmd::defect_fix_removals;

    #[test]
    fn current_pass_snapshot_excludes_removal_voided_during_reconciliation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("removals.jsonl");
        let now = Utc::now();
        let head = "1111111111111111111111111111111111111111";
        defect_fix_removals::append_intent(&path, "o/r", 1, head, "initial", now, "intent")
            .unwrap();
        let mut stall = super::super::merge_group_stall::StallPass::default();
        reconcile_stall_removals(
            &mut stall,
            &mut StewardLedger::default(),
            true,
            None,
            &path,
            |_, _| {
                defect_fix_removals::append_void_intent(
                    &path, "o/r", 1, head, "survived", now, "intent",
                )
                .unwrap();
                Vec::new()
            },
            now,
        );
        assert!(stall.defect_fix.blocking("o/r", 1, head).is_none());
    }
}
