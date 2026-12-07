//! The per-repository autonomy mode: one base-branch key that says how much
//! the steward may do on its own, and the one table that says what each
//! autonomy knob is.
//!
//! ```toml
//! # .shipyard/config.toml on the base branch
//! [autonomy]
//! mode  = "shadow"   # "off" (the default when absent), "shadow" or "full"
//! epoch = 1          # raised by one each time the mode is turned on again
//! ```
//!
//! The steward reads the key from the base config it already fetches each
//! pass (never from a head), and [`expand`] turns it into per-knob values
//! before the existing policy parsers run:
//!
//! * `off` (or no `[autonomy]` table, or a table that does not parse) changes
//!   nothing: the parsers see the base config exactly as written.
//! * `shadow` moves each knob in [`KNOBS`] that has a [`Preset`] to its
//!   recording value (`shadow` or `dry-run`) when the base config does not
//!   set that key itself. It adds no GitHub write.
//! * `full` moves each **graduated** knob ([`GRADUATED`]) to its acting value.
//!   Graduation is a code change with its own evidence, never a config
//!   value, so a repository cannot switch on an act by choosing `full`. The
//!   set is empty today, so `full` behaves exactly like `shadow`.
//!
//! An explicit per-knob key in the base config always wins over the mode.
//! The mode never sets a key outside its presets; in particular it never
//! touches an approval, reviewer, governance or machine-only key (pinned by
//! tests over the expansion's output).
//!
//! [`KNOBS`] classifies every autonomy knob Shipyard and its fleet have into
//! three groups ([`Group`]): the safety net that nothing here may weaken, the
//! landing path (exact-head merge, arm and enqueue of approved green heads),
//! and the autonomous acts beyond landing. It also records where each knob
//! lives ([`Reach`]), so `shipyard autonomy status` can say which ones a
//! per-repository switch cannot reach at all.
//!
//! Pure apart from the snapshot file helpers: no GitHub reads.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::merge_steward::EjectionGuards;
use crate::merge_steward::dwell::{ActMode, DwellPolicy};
use crate::merge_steward::flake_requeue::FlakeMode;

pub mod clamp;

/// The base config table the key lives in.
pub const CONFIG_TABLE: &str = "autonomy";

/// How much a repository lets the steward do on its own.
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// No preset: every knob keeps its explicit or compiled value.
    #[default]
    Off,
    /// Every preset knob records what it would do.
    Shadow,
    /// Graduated knobs act; every other preset knob records.
    Full,
}

impl Mode {
    /// Parse `off`, `shadow` or `full`; anything else is `None`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "off" => Some(Self::Off),
            "shadow" => Some(Self::Shadow),
            "full" => Some(Self::Full),
            _ => None,
        }
    }

    /// The config value.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shadow => "shadow",
            Self::Full => "full",
        }
    }
}

/// `[autonomy]` as the base config sets it.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BaseKey {
    /// The mode; `off` when absent or malformed.
    pub mode: Mode,
    /// The epoch; 0 when absent or malformed.
    pub epoch: u64,
    /// Why the table did not parse, when it did not. The mode is then `off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl BaseKey {
    /// Read `[autonomy]` from a parsed base config. An absent table is `off`
    /// at epoch 0. Any malformed part (a table of the wrong type, an unknown
    /// mode, an epoch that is not a non-negative integer) makes the whole key
    /// `off`, so a typo can never turn anything on.
    #[must_use]
    pub fn from_table(table: &toml::Table) -> Self {
        let Some(raw) = table.get(CONFIG_TABLE) else {
            return Self::default();
        };
        let off = |error: String| Self {
            mode: Mode::Off,
            epoch: 0,
            error: Some(error),
        };
        let Some(section) = raw.as_table() else {
            return off(format!("[{CONFIG_TABLE}] must be a table; read as off"));
        };
        let mode = match section.get("mode") {
            None => Mode::Off,
            Some(value) => match value.as_str().and_then(Mode::parse) {
                Some(mode) => mode,
                None => {
                    return off(format!(
                        "{CONFIG_TABLE}.mode must be \"off\", \"shadow\" or \"full\", not {value}; \
                         read as off"
                    ));
                }
            },
        };
        let epoch = match section.get("epoch") {
            None => 0,
            Some(value) => match value.as_integer().and_then(|n| u64::try_from(n).ok()) {
                Some(epoch) => epoch,
                None => {
                    return off(format!(
                        "{CONFIG_TABLE}.epoch must be a non-negative integer, not {value}; \
                         read as off"
                    ));
                }
            },
        };
        Self {
            mode,
            epoch,
            error: None,
        }
    }
}

/// What a knob is for, which decides what a host clamp may do with it. A
/// clamp lowers actions, never restrictions.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Group {
    /// A. Safety and restrictions: anything that refuses, holds, disarms or
    /// reviews. Never set by the mode and never lowered by a clamp (`off` or
    /// `halt`): lowering a hold lets more through, not less.
    Safety,
    /// B. Landing: merge or enqueue of the exact approved green head, the
    /// arm backstop, solo entry and the base-fix jump. Runs under `off`;
    /// only `halt` stops it.
    Landing,
    /// C. Autonomous acts beyond landing: anything that re-runs, re-enqueues,
    /// cancels, dequeues, retargets, closes or dispatches. A clamp forces each
    /// to shadow, report, dry-run or off, whatever the base config says.
    Autonomous,
    /// D. Signals: escalations, routing and notifications. They decide
    /// nothing about a pull request, so they run under `off` and `halt`.
    Signal,
}

impl Group {
    /// The letter `status` prints.
    #[must_use]
    pub const fn letter(self) -> &'static str {
        match self {
            Self::Safety => "A",
            Self::Landing => "B",
            Self::Autonomous => "C",
            Self::Signal => "D",
        }
    }
}

/// Where a knob is set, which decides whether a per-repository switch on the
/// steward can reach it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    /// A key in the base branch's `.shipyard/config.toml`, read by the steward.
    BaseConfig,
    /// A flag the steward tick passes to `shipyard runner steward`.
    StewardFlag,
    /// A key in the steward host's machine-global config.
    HostConfig,
    /// Outside the steward pass: another host or command, a host script or
    /// launchd job, a GitHub workflow or repository variable, an agent-side
    /// command, or something not built. Outside the clamp.
    Outside,
}

/// The knobs the steward reads per repository pass, and so can report and a
/// clamp can reach. Each has one reader of its effective value
/// ([`lever_value`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Lever {
    /// `[auto_merge] generated_path_batch_guard`.
    BatchGuard,
    /// `[auto_merge] red_check_outranks_pending`.
    RedOutranksPending,
    /// `[auto_merge] infra_only_same_head_retry`.
    InfraOnlyRetry,
    /// `[auto_merge] red_everywhere`.
    RedEverywhere,
    /// `[base_health] merge_group_hold`.
    MergeGroupHold,
    /// `[merge_steward] unapproved_dequeue` (machine-global).
    UnapprovedDequeue,
    /// `[base_health] auto_jump`.
    AutoJump,
    /// `[merge_steward.solo_entry."<repo>"]` (machine-global).
    SoloEntry,
    /// `[auto_merge.dwell] act`.
    DwellAct,
    /// `[auto_merge] flake_requeue`.
    FlakeRequeue,
    /// `[queue.environment_requeue] enabled`.
    EnvironmentRequeue,
    /// `[merge_queue] dequeue_doomed_groups`.
    DequeueDoomedGroups,
    /// `[base_health] merge_group_pause`.
    MergeGroupPause,
    /// `[base_health] reorder_fix`.
    ReorderFix,
    /// `[base_health] cancel_orphaned_groups`.
    CancelOrphanedGroups,
    /// `[base_health] reenqueue_red_base_ejections`.
    ReenqueueRedBaseEjections,
    /// `[auto_merge] mq_stall_recover`.
    MqStallRecover,
    /// `[auto_merge] pr_stall_recover`.
    PrStallRecover,
    /// `[auto_merge] adopt_bot_authors`.
    AdoptBotAuthors,
    /// `[auto_merge] structured_holds`.
    StructuredHolds,
    /// `--infra-rerun`.
    InfraRerun,
    /// `--max-transient-reruns`.
    TransientReruns,
    /// Capacity preemption (`--no-preempt-capacity` turns it off).
    PreemptCapacity,
    /// Run coalescing (`--no-coalesce` turns it off).
    Coalesce,
    /// `--recover-hosted-setup-eviction-priority`.
    HostedSetupEviction,
    /// `[auto_merge] repair_unstable_reds`.
    RepairUnstableReds,
    /// `[base_health] notify_fix_pr`.
    NotifyFixPr,
    /// `--wake-owner`.
    WakeOwner,
}

/// Which bases a lever applies to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Scope {
    All,
    MergeQueue,
    NoQueue,
}

impl Lever {
    /// The base-config path of a [`Reach::BaseConfig`] lever.
    #[must_use]
    pub const fn path(self) -> Option<&'static [&'static str]> {
        Some(match self {
            Self::BatchGuard => &["auto_merge", "generated_path_batch_guard"],
            Self::RedOutranksPending => &["auto_merge", "red_check_outranks_pending"],
            Self::InfraOnlyRetry => &["auto_merge", "infra_only_same_head_retry"],
            Self::RedEverywhere => &["auto_merge", "red_everywhere"],
            Self::MergeGroupHold => &["base_health", "merge_group_hold"],
            Self::AutoJump => &["base_health", "auto_jump"],
            Self::DwellAct => &["auto_merge", "dwell", "act"],
            Self::FlakeRequeue => &["auto_merge", "flake_requeue"],
            Self::EnvironmentRequeue => &["queue", "environment_requeue", "enabled"],
            Self::DequeueDoomedGroups => &["merge_queue", "dequeue_doomed_groups"],
            Self::MergeGroupPause => &["base_health", "merge_group_pause"],
            Self::ReorderFix => &["base_health", "reorder_fix"],
            Self::CancelOrphanedGroups => &["base_health", "cancel_orphaned_groups"],
            Self::ReenqueueRedBaseEjections => &["base_health", "reenqueue_red_base_ejections"],
            Self::MqStallRecover => &["auto_merge", "mq_stall_recover"],
            Self::PrStallRecover => &["auto_merge", "pr_stall_recover"],
            Self::AdoptBotAuthors => &["auto_merge", "adopt_bot_authors"],
            Self::StructuredHolds => &["auto_merge", "structured_holds"],
            Self::RepairUnstableReds => &["auto_merge", "repair_unstable_reds"],
            Self::NotifyFixPr => &["base_health", "notify_fix_pr"],
            Self::UnapprovedDequeue
            | Self::SoloEntry
            | Self::InfraRerun
            | Self::TransientReruns
            | Self::PreemptCapacity
            | Self::Coalesce
            | Self::HostedSetupEviction
            | Self::WakeOwner => return None,
        })
    }

    const fn scope(self) -> Scope {
        match self {
            Self::MqStallRecover
            | Self::PrStallRecover
            | Self::DequeueDoomedGroups
            | Self::MergeGroupHold
            | Self::MergeGroupPause
            | Self::ReorderFix
            | Self::CancelOrphanedGroups
            | Self::ReenqueueRedBaseEjections
            | Self::NotifyFixPr => Scope::MergeQueue,
            Self::RepairUnstableReds => Scope::NoQueue,
            _ => Scope::All,
        }
    }

    /// Whether the lever means anything on a base of this shape.
    #[must_use]
    pub const fn applies(self, merge_queue: bool) -> bool {
        match self.scope() {
            Scope::All => true,
            Scope::MergeQueue => merge_queue,
            Scope::NoQueue => !merge_queue,
        }
    }
}

/// A preset value the mode writes into the base config when the key is
/// absent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Raw {
    /// A string value.
    Str(&'static str),
    /// A boolean value.
    Bool(bool),
}

impl Raw {
    fn value(self) -> toml::Value {
        match self {
            Self::Str(text) => toml::Value::String(text.to_owned()),
            Self::Bool(flag) => toml::Value::Boolean(flag),
        }
    }
}

/// What the mode sets for one knob when the base config leaves it unset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Preset {
    /// The recording value `shadow` (and an ungraduated `full`) sets.
    pub shadow: Raw,
    /// The acting value a graduated knob takes under `full`.
    pub acting: Raw,
}

/// One autonomy knob: what it is, where it lives and what the mode does
/// with it.
#[derive(Clone, Copy, Debug)]
pub struct Knob {
    /// Short name, as `status` prints it.
    pub name: &'static str,
    /// Its group.
    pub group: Group,
    /// Where it is set.
    pub reach: Reach,
    /// The key, flag, file or workflow.
    pub location: &'static str,
    /// The steward's reader of its value, when the steward reads it per
    /// repository.
    pub lever: Option<Lever>,
    /// What the mode sets when the base config leaves it unset.
    pub preset: Option<Preset>,
}

/// A knob the steward reads per repository.
const fn read(
    name: &'static str,
    group: Group,
    reach: Reach,
    location: &'static str,
    lever: Lever,
) -> Knob {
    Knob {
        name,
        group,
        reach,
        location,
        lever: Some(lever),
        preset: None,
    }
}

/// A knob outside the steward pass, listed so `status` can say what a
/// repository switch does not reach.
const fn elsewhere(name: &'static str, group: Group, reach: Reach, location: &'static str) -> Knob {
    Knob {
        name,
        group,
        reach,
        location,
        lever: None,
        preset: None,
    }
}

const fn with_preset(knob: Knob, shadow: Raw, acting: Raw) -> Knob {
    Knob {
        preset: Some(Preset { shadow, acting }),
        ..knob
    }
}

use Group::{Autonomous, Landing, Safety, Signal};
use Reach::{BaseConfig, HostConfig, Outside, StewardFlag};

/// Every autonomy knob in the fleet (the knob inventory of 2026-12-01),
/// classified. The one source for what the mode presets, what a clamp
/// lowers ([`Group::Autonomous`] levers only) and what `status` prints.
#[rustfmt::skip]
pub const KNOBS: &[Knob] = &[
    // A. Safety and restrictions.
    read("generated_path_batch_guard", Safety, BaseConfig, "[auto_merge] generated_path_batch_guard", Lever::BatchGuard),
    read("red_check_outranks_pending", Safety, BaseConfig, "[auto_merge] red_check_outranks_pending", Lever::RedOutranksPending),
    read("infra_only_same_head_retry", Safety, BaseConfig, "[auto_merge] infra_only_same_head_retry", Lever::InfraOnlyRetry),
    read("red_everywhere", Safety, BaseConfig, "[auto_merge] red_everywhere", Lever::RedEverywhere),
    read("merge_group_hold", Safety, BaseConfig, "[base_health] merge_group_hold", Lever::MergeGroupHold),
    read("unapproved_dequeue", Safety, HostConfig, "[merge_steward] unapproved_dequeue", Lever::UnapprovedDequeue),
    elsewhere("unapproved_admission_sweep", Safety, Outside, "every steward pass: stale-arm disarm and unapproved dequeue (built in)"),
    elsewhere("fleet_repos", Safety, Outside, "m3 ~/.local/share/shipyard-steward/fleet-repos.txt (enrolls the sweep and the reviewer)"),
    elsewhere("standing_reviewer", Safety, Outside, "fleet-pass-reviewer sessions"),
    elsewhere("approval_policy", Safety, BaseConfig, "[auto_merge] arm_requires_head_approval, fleet_review_required, reviewer_signers, reviewer_stamp_sessions, human_reviewers, reviewer_logins, carry_excluded_paths*"),
    elsewhere("reviewer_claims", Safety, BaseConfig, "reviewer_claim_receipt, reviewer_claim_app"),
    elsewhere("hold_labels", Safety, Outside, "owner-decision, superseded, PARKED/*, shipyard:hold, shipyard:no-auto-merge"),
    elsewhere("hold_label_withdrawal", Safety, Outside, "every steward pass: a held PR still queued or armed is dequeued and disarmed (built in)"),
    elsewhere("refresh_branch", Safety, BaseConfig, "[merge] refresh_branch (branch-refresh guard)"),
    elsewhere("merge_queue_hold", Safety, HostConfig, "<state>/merge_queue/HOLD (shipyard merge-queue hold)"),
    elsewhere("mutation_machine", Safety, HostConfig, "[merge_queue] mutation_machine"),
    elsewhere("merge_guard", Safety, HostConfig, "~/.config/shipyard/merge-guard.json"),
    elsewhere("ghapp_guards", Safety, Outside, "ghapp grammar and guards; GHAPP_ALLOW_* is never set"),
    elsewhere("claim_fence", Safety, HostConfig, "SHIPYARD_CLAIM_FENCE"),
    elsewhere("governance", Safety, BaseConfig, "[governance], rulesets, required checks"),
    elsewhere("runner_breaker", Safety, Outside, "tartci runner breaker (each host)"),
    // B. Landing.
    elsewhere("steward_apply", Landing, Outside, "m3 tick: runner steward --apply (merge or enqueue the exact approved head)"),
    elsewhere("arm_unqueued", Landing, Outside, "m3 tick: runner steward --arm-unqueued"),
    read("solo_entry", Landing, HostConfig, "[merge_steward.solo_entry.\"<repo>\"]", Lever::SoloEntry),
    read("auto_jump", Landing, BaseConfig, "[base_health] auto_jump", Lever::AutoJump),
    elsewhere("unstable_advisory_checks", Landing, BaseConfig, "[auto_merge] unstable_advisory_checks (never set by the mode)"),
    elsewhere("queue_attribution", Landing, BaseConfig, "[queue.attribution] command"),
    elsewhere("auto_handoff", Landing, Outside, "[merge_steward] auto_handoff (read by shipyard pr)"),
    elsewhere("pr_arm", Landing, Outside, "shipyard pr --arm / --no-arm"),
    elsewhere("validation_selection", Landing, HostConfig, "reuse_if_paths_unchanged, changed_surface_execution, metadata_authority"),
    elsewhere("github_reads", Landing, HostConfig, "[github.reads], [github.admission_auth]"),
    elsewhere("tartci_capacity", Landing, Outside, "tartci pool, governor, claim delay (each host)"),
    // C. Autonomous acts.
    read("dwell_acts", Autonomous, BaseConfig, "[auto_merge.dwell] act (rerun verdict, dispatch never-ran, retarget stacked, retrigger stale ref)", Lever::DwellAct),
    read("flake_requeue", Autonomous, BaseConfig, "[auto_merge] flake_requeue", Lever::FlakeRequeue),
    read("environment_requeue", Autonomous, BaseConfig, "[queue.environment_requeue] enabled", Lever::EnvironmentRequeue),
    read("dequeue_doomed_groups", Autonomous, BaseConfig, "[merge_queue] dequeue_doomed_groups", Lever::DequeueDoomedGroups),
    read("merge_group_pause", Autonomous, BaseConfig, "[base_health] merge_group_pause", Lever::MergeGroupPause),
    read("reorder_fix", Autonomous, BaseConfig, "[base_health] reorder_fix", Lever::ReorderFix),
    read("cancel_orphaned_groups", Autonomous, BaseConfig, "[base_health] cancel_orphaned_groups", Lever::CancelOrphanedGroups),
    read("reenqueue_red_base_ejections", Autonomous, BaseConfig, "[base_health] reenqueue_red_base_ejections", Lever::ReenqueueRedBaseEjections),
    with_preset(
        read("mq_stall_recover", Autonomous, BaseConfig, "[auto_merge] mq_stall_recover", Lever::MqStallRecover),
        Raw::Str("shadow"),
        Raw::Str("shadow"),
    ),
    read("pr_stall_recover", Autonomous, BaseConfig, "[auto_merge] pr_stall_recover", Lever::PrStallRecover),
    read("adopt_bot_authors", Autonomous, BaseConfig, "[auto_merge] adopt_bot_authors", Lever::AdoptBotAuthors),
    read("structured_holds", Autonomous, BaseConfig, "[auto_merge] structured_holds (lift or close a shipyard:hold whose marker condition is met)", Lever::StructuredHolds),
    read("infra_rerun", Autonomous, StewardFlag, "runner steward --infra-rerun", Lever::InfraRerun),
    read("transient_reruns", Autonomous, StewardFlag, "runner steward --max-transient-reruns", Lever::TransientReruns),
    read("preempt_capacity", Autonomous, StewardFlag, "runner steward --no-preempt-capacity", Lever::PreemptCapacity),
    read("coalesce", Autonomous, StewardFlag, "runner steward --no-coalesce", Lever::Coalesce),
    read("hosted_setup_eviction", Autonomous, StewardFlag, "runner steward --recover-hosted-setup-eviction-priority", Lever::HostedSetupEviction),
    elsewhere("stale_run_wedge_cancel", Autonomous, StewardFlag, "stale PR concurrency-wedge cancel (rides --no-coalesce, so the clamp lowers it)"),
    elsewhere("recovery_worker", Autonomous, HostConfig, "[merge_steward.recovery_worker] (its own command; disabled on m3)"),
    elsewhere("runner_carrier", Autonomous, Outside, "tartci shipyard_steward_scheduler.py live, runner carrier --apply (not installed)"),
    elsewhere("boot_requeue", Autonomous, HostConfig, "queue.boot_requeue.enabled (host job queue)"),
    elsewhere("fleet_deploy", Autonomous, Outside, "m3 tick: SHIPYARD_FLEET_DEPLOY"),
    elsewhere("release_workflows", Autonomous, Outside, "version-at-land, auto-release, release-heal, cadence check, post-tag hook (GitHub workflows and variables)"),
    elsewhere("tartci_host_agents", Autonomous, Outside, "tartci self-update, tart pin, tool freshness, queue tick, superseded-group reaper (each host)"),
    elsewhere("not_built", Autonomous, Outside, "stacked_pr_mode = apply, [train] mode = rollup, parallel-proof canary"),
    elsewhere("manual_recovery", Autonomous, Outside, "shipyard rescue, cloud retarget/add-lane --apply (operator commands)"),
    // D. Signals.
    read("repair_unstable_reds", Signal, BaseConfig, "[auto_merge] repair_unstable_reds", Lever::RepairUnstableReds),
    read("notify_fix_pr", Signal, BaseConfig, "[base_health] notify_fix_pr", Lever::NotifyFixPr),
    read("wake_owner", Signal, StewardFlag, "runner steward --wake-owner", Lever::WakeOwner),
    elsewhere("escalations", Signal, Outside, "dwell escalations and the overdue feed (built in)"),
    elsewhere("relay", Signal, HostConfig, "[relay] enabled, mode"),
    elsewhere("invariants", Signal, Outside, "tick invariants and [merge_steward.invariants] followup_issues"),
    elsewhere("fix_review_kick", Signal, HostConfig, "base_health.fix_review_kick, fix_review_priority_file"),
    elsewhere("tick_reports", Signal, Outside, "m3 tick: drain-watch, release canary, loss report, PR metrics"),
    elsewhere("pr_watch", Signal, Outside, "[pr_watch] and the daemon"),
    elsewhere("stacked_label_clear", Signal, Outside, "steward clears a stale stacked:<n> label (built in)"),
];

/// Knobs `full` may move to their acting value. Each entry is added by its
/// own graduation change with evidence (judged would-act records, wire
/// tests, an integrated receipt). Empty: `full` behaves like `shadow`.
pub const GRADUATED: &[&str] = &[];

/// The base config the policy parsers should read under the base's own
/// `[autonomy]` key.
#[must_use]
pub fn expand(table: &toml::Table, merge_queue: bool) -> toml::Table {
    expand_at(
        table,
        merge_queue,
        BaseKey::from_table(table).mode,
        GRADUATED,
    )
}

/// [`expand`] under a host clamp when `clamped`: a clamp lowers the
/// effective mode to `off`, so no preset applies.
#[must_use]
pub fn expand_capped(table: &toml::Table, merge_queue: bool, clamped: bool) -> toml::Table {
    if clamped {
        table.clone()
    } else {
        expand(table, merge_queue)
    }
}

/// Force every group C knob in `guards` (and `dwell`, when given) down, as a
/// host clamp does: whatever the base config or the mode set, each act ends
/// at shadow, dry-run or off. Only [`Group::Autonomous`] knobs are touched;
/// which knobs those are is [`KNOBS`]'s decision, not this function's.
pub fn clamp_policies(guards: &mut EjectionGuards, mut dwell: Option<&mut DwellPolicy>) {
    for lever in KNOBS
        .iter()
        .filter(|knob| knob.group == Group::Autonomous)
        .filter_map(|knob| knob.lever)
    {
        lower(lever, guards, dwell.as_deref_mut());
    }
}

/// [`clamp_policies`] for the dwell policy alone.
pub fn clamp_dwell(dwell: &mut DwellPolicy) {
    let mut guards = EjectionGuards::default();
    clamp_policies(&mut guards, Some(dwell));
}

/// How a clamp lowers one lever. Only called for group C levers.
fn lower(lever: Lever, guards: &mut EjectionGuards, dwell: Option<&mut DwellPolicy>) {
    let poison = &mut guards.base_poison;
    match lever {
        Lever::DwellAct => {
            if let Some(dwell) = dwell
                && dwell.act == ActMode::Apply
            {
                dwell.act = ActMode::Shadow;
            }
        }
        Lever::FlakeRequeue => {
            if guards.flake_requeue.mode == FlakeMode::Apply {
                guards.flake_requeue.mode = FlakeMode::Shadow;
            }
        }
        Lever::EnvironmentRequeue => guards.environment_requeue_clamped = true,
        Lever::DequeueDoomedGroups => {
            guards.dequeue_doomed_groups = guards.dequeue_doomed_groups.min_dry_run();
        }
        Lever::MergeGroupPause => poison.pause = poison.pause.min_dry_run(),
        Lever::ReorderFix => poison.acts.reorder_fix = poison.acts.reorder_fix.min_dry_run(),
        Lever::CancelOrphanedGroups => {
            poison.acts.cancel_orphaned_groups = poison.acts.cancel_orphaned_groups.min_dry_run();
        }
        Lever::ReenqueueRedBaseEjections => {
            poison.acts.reenqueue_red_base_ejections =
                poison.acts.reenqueue_red_base_ejections.min_dry_run();
        }
        Lever::AdoptBotAuthors => guards.adopt_bot_authors.clear(),
        Lever::StructuredHolds => {
            if guards.structured_holds == crate::structured_hold::Mode::Enforce {
                guards.structured_holds = crate::structured_hold::Mode::Shadow;
            }
        }
        // Report only already (`apply` is read as shadow); steward flags,
        // which the steward lowers on its own arguments; and restrictions,
        // landing and signals, which a clamp never lowers.
        Lever::MqStallRecover
        | Lever::PrStallRecover
        | Lever::InfraRerun
        | Lever::TransientReruns
        | Lever::PreemptCapacity
        | Lever::Coalesce
        | Lever::HostedSetupEviction
        | Lever::BatchGuard
        | Lever::RedOutranksPending
        | Lever::InfraOnlyRetry
        | Lever::RedEverywhere
        | Lever::MergeGroupHold
        | Lever::UnapprovedDequeue
        | Lever::AutoJump
        | Lever::SoloEntry
        | Lever::RepairUnstableReds
        | Lever::NotifyFixPr
        | Lever::WakeOwner => {}
    }
}

/// [`StewardFlags`] under a clamp: each group C flag at its lowest value.
#[must_use]
pub fn clamp_flags(flags: &StewardFlags) -> StewardFlags {
    let mut lowered = flags.clone();
    for lever in KNOBS
        .iter()
        .filter(|knob| knob.group == Group::Autonomous)
        .filter_map(|knob| knob.lever)
    {
        match lever {
            Lever::InfraRerun if lowered.infra_rerun == "enforce" => {
                "shadow".clone_into(&mut lowered.infra_rerun);
            }
            Lever::TransientReruns => lowered.max_transient_reruns = 0,
            Lever::PreemptCapacity => lowered.preempt_capacity = false,
            Lever::Coalesce => lowered.coalesce = false,
            Lever::HostedSetupEviction => lowered.recover_hosted_setup_eviction_priority = false,
            _ => {}
        }
    }
    lowered
}

/// The base config under `mode`, with `graduated` knobs acting under `full`.
/// Inserts a preset value only where the base config leaves the key unset
/// (an explicit key wins) and only on a base the knob applies to. `off`
/// returns the table unchanged.
#[must_use]
pub fn expand_at(
    table: &toml::Table,
    merge_queue: bool,
    mode: Mode,
    graduated: &[&str],
) -> toml::Table {
    let mut expanded = table.clone();
    if mode == Mode::Off {
        return expanded;
    }
    for knob in KNOBS {
        let (Some(preset), Some(lever)) = (knob.preset, knob.lever) else {
            continue;
        };
        let Some(path) = lever.path() else {
            continue;
        };
        if !lever.applies(merge_queue) {
            continue;
        }
        let value = if mode == Mode::Full && graduated.contains(&knob.name) {
            preset.acting
        } else {
            preset.shadow
        };
        insert_absent(&mut expanded, path, value.value());
    }
    expanded
}

/// Set `path` to `value` unless it is already set. A parent that exists but
/// is not a table is left alone: the parser reports it, and the mode never
/// overwrites what a repository wrote.
fn insert_absent(table: &mut toml::Table, path: &[&str], value: toml::Value) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut cursor = table;
    for parent in parents {
        let entry = cursor
            .entry((*parent).to_owned())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let Some(next) = entry.as_table_mut() else {
            return;
        };
        cursor = next;
    }
    cursor.entry((*last).to_owned()).or_insert(value);
}

/// The value at `path`, when set.
fn lookup<'a>(table: &'a toml::Table, path: &[&str]) -> Option<&'a toml::Value> {
    let (last, parents) = path.split_last()?;
    let mut cursor = table;
    for parent in parents {
        cursor = cursor.get(*parent)?.as_table()?;
    }
    cursor.get(*last)
}

/// The steward flags of one pass that are autonomy knobs, as plain values.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each bool mirrors one independent steward flag"
)]
pub struct StewardFlags {
    /// `--infra-rerun`: `off`, `shadow` or `enforce`.
    pub infra_rerun: String,
    /// `--max-transient-reruns`.
    pub max_transient_reruns: u32,
    /// `--wake-owner`.
    pub wake_owner: bool,
    /// Capacity preemption (`--no-preempt-capacity` turns it off).
    pub preempt_capacity: bool,
    /// Run coalescing (`--no-coalesce` turns it off).
    pub coalesce: bool,
    /// `--recover-hosted-setup-eviction-priority`.
    pub recover_hosted_setup_eviction_priority: bool,
    /// Whether the machine-global config gives the repository a solo-entry
    /// setting.
    pub solo_entry: bool,
    /// `[merge_steward] unapproved_dequeue`: `report` or `apply`.
    pub unapproved_dequeue: String,
}

/// The policy tables one base runs under, as the steward parses them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policies {
    /// `[auto_merge]`, `[merge_queue]` and `[base_health]`.
    pub guards: EjectionGuards,
    /// `[auto_merge.dwell]`.
    pub dwell: DwellPolicy,
    /// `[queue.environment_requeue] enabled`.
    pub environment_requeue: bool,
}

impl Policies {
    /// Lower every group C knob, as a host clamp does.
    pub fn clamp(&mut self) {
        clamp_policies(&mut self.guards, Some(&mut self.dwell));
    }

    /// Parse `table` as written, with no expansion.
    #[must_use]
    pub fn parse(table: &toml::Table, merge_queue: bool) -> Self {
        Self {
            guards: EjectionGuards::from_table(table, merge_queue),
            dwell: DwellPolicy::from_table(table),
            environment_requeue: lookup(table, &["queue", "environment_requeue", "enabled"])
                .and_then(toml::Value::as_bool)
                == Some(true),
        }
    }
}

fn label<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(text)) => text.replace('_', "-"),
        Ok(other) => other.to_string(),
        Err(_) => "?".to_owned(),
    }
}

/// A lever's effective value under `policies` (and `flags`, for the steward
/// flags). `None` when it does not apply to the base, or it is a flag and no
/// flags are known.
#[must_use]
pub fn lever_value(
    lever: Lever,
    policies: &Policies,
    flags: Option<&StewardFlags>,
    merge_queue: bool,
) -> Option<String> {
    if !lever.applies(merge_queue) {
        return None;
    }
    let guards = &policies.guards;
    let poison = &guards.base_poison;
    Some(match lever {
        Lever::DwellAct => label(&policies.dwell.act),
        Lever::FlakeRequeue => guards.flake_requeue.mode.label().to_owned(),
        Lever::MqStallRecover => guards.mq_stall.mode.label().to_owned(),
        Lever::PrStallRecover => guards.mq_stall.pr_mode.label().to_owned(),
        Lever::DequeueDoomedGroups => label(&guards.dequeue_doomed_groups),
        Lever::RedEverywhere => guards.red_everywhere.label().to_owned(),
        Lever::RepairUnstableReds => guards.repair_unstable_reds.to_string(),
        Lever::MergeGroupHold => label(&poison.hold),
        Lever::AutoJump => label(&poison.auto_jump),
        Lever::MergeGroupPause => label(&poison.pause),
        Lever::ReorderFix => label(&poison.acts.reorder_fix),
        Lever::CancelOrphanedGroups => label(&poison.acts.cancel_orphaned_groups),
        Lever::ReenqueueRedBaseEjections => label(&poison.acts.reenqueue_red_base_ejections),
        Lever::NotifyFixPr => label(&poison.acts.notify_fix_pr),
        Lever::EnvironmentRequeue => {
            (policies.environment_requeue && !guards.environment_requeue_clamped).to_string()
        }
        Lever::InfraRerun => flags?.infra_rerun.clone(),
        Lever::TransientReruns => flags?.max_transient_reruns.to_string(),
        Lever::WakeOwner => flags?.wake_owner.to_string(),
        Lever::PreemptCapacity => flags?.preempt_capacity.to_string(),
        Lever::Coalesce => flags?.coalesce.to_string(),
        Lever::HostedSetupEviction => flags?.recover_hosted_setup_eviction_priority.to_string(),
        Lever::SoloEntry => flags?.solo_entry.to_string(),
        Lever::UnapprovedDequeue => flags?.unapproved_dequeue.clone(),
        Lever::BatchGuard => guards.batch_guard.to_string(),
        Lever::RedOutranksPending => guards.red_outranks_pending.to_string(),
        Lever::InfraOnlyRetry => guards.infra_only_retry.to_string(),
        Lever::StructuredHolds => guards.structured_holds.label().to_owned(),
        Lever::AdoptBotAuthors => {
            if guards.adopt_bot_authors.is_empty() {
                "none".to_owned()
            } else {
                guards.adopt_bot_authors.join(",")
            }
        }
    })
}

/// Where an effective value came from.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The compiled default for the base's shape.
    Baseline,
    /// The mode's preset.
    Mode,
    /// A key the base config sets.
    Explicit,
    /// A steward flag or machine-global key on the steward host.
    Host,
    /// The knob does not apply to this base.
    NotApplicable,
    /// A host clamp forced it down.
    Clamp,
}

/// One knob's row in `status`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Row {
    /// Knob name.
    pub knob: String,
    /// Its group: `A` safety, `B` landing, `C` autonomous act, `D` signal.
    pub group: String,
    /// Key, flag or file.
    pub location: String,
    /// The value the base config sets, when it sets one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit: Option<String>,
    /// The value the mode would set, when it has a preset for this knob.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// What a host clamp does to it: the value it forces (group C), `never`
    /// (groups A and D) or `runs` (group B under `off`). `None` with no
    /// clamp in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clamp: Option<String>,
    /// The value the steward runs under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective: Option<String>,
    /// The value a host clamp would force, whether or not one is in force,
    /// so `shipyard autonomy off` can say what it changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_clamped: Option<String>,
    /// Where `effective` came from.
    pub source: Source,
    /// Why.
    pub why: String,
}

/// One repository's autonomy, as one steward pass resolved it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Resolution {
    /// `owner/name`.
    pub repo: String,
    /// The base branch.
    pub base: String,
    /// Whether the base has a merge queue.
    pub merge_queue: bool,
    /// `[autonomy]` on the base.
    pub base_key: BaseKey,
    /// The mode the presets were expanded under.
    pub effective_mode: Mode,
    /// Graduated knobs at the time.
    pub graduated: Vec<String>,
    /// One row per knob the steward reads per repository, in table order.
    pub rows: Vec<Row>,
    /// Why the base config could not be read, when it could not; the mode
    /// is then `off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_error: Option<String>,
    /// The host clamp this pass ran under.
    #[serde(default)]
    pub clamp: clamp::PassClamp,
}

fn raw_label(value: &toml::Value) -> String {
    match value {
        toml::Value::String(text) => text.replace('_', "-"),
        other => other.to_string(),
    }
}

/// Resolve every autonomous knob the steward reads for one base: the
/// explicit value, the mode's value, the effective value and where it came
/// from. `table` is the base config as written; `None` when it could not be
/// read (`config_error` says why, and the mode is `off`).
#[must_use]
#[allow(clippy::too_many_lines, reason = "one row per knob, in one place")]
pub fn resolve(
    repo: &str,
    base: &str,
    table: Option<&toml::Table>,
    config_error: Option<String>,
    merge_queue: bool,
    flags: Option<&StewardFlags>,
    pass_clamp: &clamp::PassClamp,
) -> Resolution {
    let empty = toml::Table::new();
    let table = table.unwrap_or(&empty);
    let base_key = BaseKey::from_table(table);
    let clamped = pass_clamp.clamped();
    let effective_mode = if clamped { Mode::Off } else { base_key.mode };
    let unclamped = Policies::parse(
        &expand_at(table, merge_queue, base_key.mode, GRADUATED),
        merge_queue,
    );
    let baseline = Policies::parse(table, merge_queue);
    let mut effective = Policies::parse(
        &expand_at(table, merge_queue, effective_mode, GRADUATED),
        merge_queue,
    );
    let clamped_flags = flags.map(clamp_flags);
    if clamped {
        effective.clamp();
    }
    let mut under_clamp = baseline.clone();
    under_clamp.clamp();
    let effective_flags = if clamped {
        clamped_flags.as_ref()
    } else {
        flags
    };
    let shape = if merge_queue {
        "a merge-queue base"
    } else {
        "a base with no merge queue"
    };
    let rows = KNOBS
        .iter()
        .filter_map(|knob| knob.lever.map(|lever| (knob, lever)))
        .map(|(knob, lever)| {
            let explicit = lever
                .path()
                .and_then(|path| lookup(table, path))
                .map(raw_label);
            let mode_value = knob
                .preset
                .filter(|_| lever.applies(merge_queue))
                .map(|preset| {
                    let graduated = effective_mode == Mode::Full && GRADUATED.contains(&knob.name);
                    raw_label(
                        &if graduated {
                            preset.acting
                        } else {
                            preset.shadow
                        }
                        .value(),
                    )
                });
            let value = lever_value(lever, &effective, effective_flags, merge_queue);
            let before = lever_value(lever, &baseline, flags, merge_queue);
            let unclamped_value = lever_value(lever, &unclamped, flags, merge_queue);
            let clamp_column = clamped.then(|| match knob.group {
                Group::Autonomous => value.clone().unwrap_or_else(|| "-".to_owned()),
                Group::Landing => "runs".to_owned(),
                Group::Safety | Group::Signal => "never".to_owned(),
            });
            let (source, why) = if !lever.applies(merge_queue) {
                (Source::NotApplicable, format!("does not apply to {shape}"))
            } else if clamped && value != unclamped_value {
                (
                    Source::Clamp,
                    format!(
                        "host clamp: {} -> {}",
                        unclamped_value.as_deref().unwrap_or("?"),
                        value.as_deref().unwrap_or("?")
                    ),
                )
            } else if lever.path().is_none() {
                (
                    Source::Host,
                    if flags.is_some() {
                        "set on the steward host".to_owned()
                    } else {
                        "set on the steward host; unknown without a steward snapshot".to_owned()
                    },
                )
            } else if let Some(explicit) = &explicit {
                (
                    Source::Explicit,
                    format!(
                        "{} = {explicit} on the base; an explicit key wins over the mode",
                        knob.location
                    ),
                )
            } else if value != before {
                (
                    Source::Mode,
                    format!("autonomy {} preset", effective_mode.label()),
                )
            } else if knob.preset.is_some() && effective_mode == Mode::Full {
                (
                    Source::Baseline,
                    "full: not graduated, so it stays at its recording value".to_owned(),
                )
            } else {
                (Source::Baseline, format!("compiled default for {shape}"))
            };
            Row {
                knob: knob.name.to_owned(),
                group: knob.group.letter().to_owned(),
                location: knob.location.to_owned(),
                explicit,
                mode: mode_value.filter(|_| base_key.mode != Mode::Off),
                clamp: clamp_column,
                if_clamped: lever_value(lever, &under_clamp, clamped_flags.as_ref(), merge_queue),
                effective: value,
                source,
                why,
            }
        })
        .collect();
    Resolution {
        repo: repo.to_owned(),
        base: base.to_owned(),
        merge_queue,
        base_key,
        effective_mode,
        graduated: GRADUATED.iter().map(|name| (*name).to_owned()).collect(),
        rows,
        config_error,
        clamp: pass_clamp.clone(),
    }
}

/// The names of the knobs in `group` that a per-repository switch on the
/// steward cannot reach.
#[must_use]
pub fn outside(group: Group) -> Vec<&'static Knob> {
    KNOBS
        .iter()
        .filter(|knob| {
            knob.group == group && knob.lever.is_none() && knob.reach != Reach::StewardFlag
        })
        .collect()
}

/// `owner__name`, lowercase: the file stem of a repository's autonomy files.
#[must_use]
pub fn repo_slug(repo: &str) -> String {
    repo.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|character| match character {
            '/' => "__".to_owned(),
            character if character.is_ascii_alphanumeric() || matches!(character, '-' | '.') => {
                character.to_string()
            }
            _ => "_".to_owned(),
        })
        .collect()
}

/// The directory under the state root that holds the autonomy files.
#[must_use]
pub fn state_subdir(state_dir: &Path) -> PathBuf {
    state_dir.join("autonomy")
}

/// Where the steward writes `repo`'s last resolution.
#[must_use]
pub fn status_path(state_dir: &Path, repo: &str) -> PathBuf {
    state_subdir(state_dir).join(format!("{}.status.json", repo_slug(repo)))
}

/// A resolution as the steward recorded it, with when.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Snapshot {
    /// Schema version.
    pub schema: u32,
    /// When the steward wrote it.
    pub at: DateTime<Utc>,
    /// The resolution.
    pub resolution: Resolution,
}

/// Write `resolution` as the repository's snapshot.
///
/// # Errors
///
/// When the directory or file cannot be written.
pub fn write_status(
    state_dir: &Path,
    resolution: &Resolution,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let path = status_path(state_dir, &resolution.repo);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("autonomy status: {error}"))?;
    }
    let snapshot = Snapshot {
        schema: 1,
        at: now,
        resolution: resolution.clone(),
    };
    crate::durable_file::replace_json(&path, &snapshot, true)
        .map_err(|error| format!("autonomy status {}: {error}", path.display()))
}

/// Read `repo`'s snapshot; `Ok(None)` when there is none.
///
/// # Errors
///
/// When the file exists but cannot be read or parsed.
pub fn read_status(state_dir: &Path, repo: &str) -> Result<Option<Snapshot>, String> {
    let path = status_path(state_dir, repo);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|error| format!("{}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

#[cfg(test)]
mod tests;
