//! The steward's side of the autonomy mode ([`crate::autonomy`]): the host
//! clamp at the start of each repository pass, the re-read before each act,
//! and the per-repository resolution `shipyard autonomy status` reads
//! without a GitHub call.
//!
//! The base config comes through the same argv every base-config read uses,
//! so the pass cache answers it and the clamp costs no extra read. The
//! `autonomy:off` label fallback is one more read, made only for a
//! repository whose base mode is not `off`.
//!
//! Nothing here is consulted by the unapproved-admission sweep, the
//! stale-arm disarm, the reviewer, `MergeQueueMutationGuard` or the fleet
//! list: a clamp lowers acts, never the safety net.

use std::path::{Path, PathBuf};

use chrono::Utc;

use super::{GitHubActions, InfraRerunMode, StewardCommandArgs, StewardLedger};
use crate::autonomy::clamp::{self, LabelRead, PassClamp};
use crate::autonomy::{BaseKey, Mode, Resolution, StewardFlags};

/// The label whose presence on any open issue clamps the repository to off
/// for the pass (a fallback for an owner with only a phone).
pub(super) const OFF_LABEL: &str = "autonomy:off";

/// What one repository pass knows about its clamp.
#[derive(Clone, Debug, Default)]
pub(in crate::app) struct Control {
    /// The runtime state directory the clamp files live in. `None` reads no
    /// clamp: a library caller, a test, or the ready-on-event admission
    /// (landing only).
    pub(super) state_dir: Option<PathBuf>,
    /// The repository.
    pub(super) repo: String,
    /// The clamp in force at the start of the pass.
    pub(super) clamp: PassClamp,
    /// The base epoch read at the start of the pass.
    pub(super) base_epoch: Option<u64>,
    /// The steward's clamp memory after the pass-start read.
    pub(super) memory: clamp::Memory,
    /// The steward flags before the clamp lowered them.
    pub(super) flags_before: Option<StewardFlags>,
}

impl Control {
    /// Whether a clamp was in force at the start of the pass.
    pub(super) const fn clamped(&self) -> bool {
        self.clamp.clamped()
    }

    /// The re-read right before an act: why a clamp is in force now, if one
    /// is. A local file read; no GitHub call.
    pub(super) fn clamped_now(&self) -> Option<String> {
        let state_dir = self.state_dir.as_ref()?;
        if self.clamp.clamped() {
            return Some(self.clamp.why.join("; "));
        }
        let mut memory = self.memory.clone();
        let now = clamp::evaluate(
            state_dir,
            &self.repo,
            self.base_epoch,
            &mut memory,
            &LabelRead::NotRead,
        );
        now.clamped().then(|| now.why.join("; "))
    }
}

/// The base config as written: `Ok(None)` for a base with no
/// `.shipyard/config.toml`, `Err` when it cannot be read or parsed.
pub(super) fn base_config(
    actions: &GitHubActions,
    repo: &str,
    base: &str,
) -> Result<Option<toml::Table>, String> {
    let argv = [
        "api".to_owned(),
        "-H".to_owned(),
        "Accept: application/vnd.github.raw+json".to_owned(),
        format!("repos/{repo}/contents/.shipyard/config.toml?ref={base}"),
    ];
    match actions.run_gh(&argv) {
        Ok(raw) => raw
            .parse::<toml::Table>()
            .map(Some)
            .map_err(|error| format!(".shipyard/config.toml on {base} does not parse: {error}")),
        Err(error) => {
            let detail = error.to_string();
            if detail.contains("404") || detail.contains("Not Found") {
                Ok(None)
            } else {
                Err(format!(".shipyard/config.toml on {base}: {detail}"))
            }
        }
    }
}

/// One bounded read: is any open issue labelled [`OFF_LABEL`]?
fn read_label(actions: &GitHubActions, repo: &str) -> LabelRead {
    let argv = [
        "api".to_owned(),
        format!("repos/{repo}/issues?labels={OFF_LABEL}&state=open&per_page=1"),
    ];
    match actions.run_gh(&argv) {
        Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(serde_json::Value::Array(issues)) if issues.is_empty() => LabelRead::Clear,
            Ok(serde_json::Value::Array(_)) => LabelRead::Hit,
            Ok(other) => LabelRead::Failed(format!("unexpected answer: {other}")),
            Err(error) => LabelRead::Failed(error.to_string()),
        },
        Err(error) => LabelRead::Failed(error.to_string()),
    }
}

/// The steward flags of this pass that are autonomy knobs.
pub(super) fn flags(args: &StewardCommandArgs, repo: &str) -> StewardFlags {
    StewardFlags {
        infra_rerun: args.infra_rerun.label().to_owned(),
        max_transient_reruns: args.max_transient_reruns,
        wake_owner: args.wake_owner,
        preempt_capacity: args.preempt_capacity,
        coalesce: args.coalesce,
        recover_hosted_setup_eviction_priority: args.recover_hosted_setup_eviction_priority,
        solo_entry: args.solo_entry.configured(repo),
        unapproved_dequeue: args.unapproved_dequeue.label().to_owned(),
    }
}

/// Read the clamp at the start of `repo`'s pass, remember it in the ledger,
/// and lower this pass's group C flags when it is in force. A no-op when
/// `args` names no state directory.
pub(super) fn begin(
    actions: &GitHubActions,
    args: &mut StewardCommandArgs,
    repo: &str,
    base: &str,
    ledger: &mut StewardLedger,
) {
    let Some(state_dir) = args.autonomy.state_dir.clone() else {
        return;
    };
    let config = base_config(actions, repo, base);
    let base_key = match &config {
        Ok(table) => Some(BaseKey::from_table(&table.clone().unwrap_or_default())),
        Err(_) => None,
    };
    let label = match &base_key {
        Some(key) if key.mode != Mode::Off => read_label(actions, repo),
        _ => LabelRead::NotRead,
    };
    // An epoch counts only when one was read: a missing config (a 404 can
    // also be a misrouted read) or a malformed `[autonomy]` binds nothing.
    let base_epoch = match (&config, &base_key) {
        (Ok(Some(_)), Some(key)) if key.error.is_none() => Some(key.epoch),
        _ => None,
    };
    let key = repo.to_ascii_lowercase();
    let mut memory = ledger.autonomy_clamps.remove(&key).unwrap_or_default();
    let pass = clamp::evaluate(&state_dir, repo, base_epoch, &mut memory, &label);
    let before = flags(args, repo);
    if pass.clamped() {
        lower_flags(args, &before);
    }
    args.autonomy = Control {
        state_dir: Some(state_dir),
        repo: repo.to_owned(),
        clamp: pass,
        base_epoch,
        memory: memory.clone(),
        flags_before: Some(before),
    };
    if !memory.is_empty() {
        ledger.autonomy_clamps.insert(key, memory);
    }
}

/// Write the clamp's lowered group C flags back onto the pass arguments.
fn lower_flags(args: &mut StewardCommandArgs, before: &StewardFlags) {
    let lowered = crate::autonomy::clamp_flags(before);
    args.infra_rerun = InfraRerunMode::parse(&lowered.infra_rerun).unwrap_or(InfraRerunMode::Off);
    args.max_transient_reruns = lowered.max_transient_reruns;
    args.preempt_capacity = lowered.preempt_capacity;
    args.coalesce = lowered.coalesce;
    args.recover_hosted_setup_eviction_priority = lowered.recover_hosted_setup_eviction_priority;
}

/// Resolve `repo`'s autonomy for this pass.
pub(super) fn resolve(
    actions: &GitHubActions,
    args: &StewardCommandArgs,
    repo: &str,
    base: &str,
    merge_queue: bool,
) -> Resolution {
    let (table, error) = match base_config(actions, repo, base) {
        Ok(table) => (Some(table.unwrap_or_default()), None),
        Err(error) => (None, Some(error)),
    };
    let before = args
        .autonomy
        .flags_before
        .clone()
        .unwrap_or_else(|| flags(args, repo));
    crate::autonomy::resolve(
        repo,
        base,
        table.as_ref(),
        error,
        merge_queue,
        Some(&before),
        &args.autonomy.clamp,
    )
}

/// Resolve and record `repo`'s autonomy after an applying pass.
pub(super) fn record(
    actions: &GitHubActions,
    args: &StewardCommandArgs,
    state_dir: &Path,
    repo: &str,
    base: &str,
    merge_queue: bool,
) -> Result<(), String> {
    let resolution = resolve(actions, args, repo, base, merge_queue);
    crate::autonomy::write_status(state_dir, &resolution, Utc::now())
}
