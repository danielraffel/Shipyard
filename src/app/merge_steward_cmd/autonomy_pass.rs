//! The steward's side of the autonomy mode ([`crate::autonomy`]): resolve
//! what each autonomous knob runs under for one repository pass, and record
//! it where `shipyard autonomy status` reads it without a GitHub call.
//!
//! The base config comes through the same argv every base-config read uses,
//! so the pass cache answers it and the resolution costs no extra read.

use std::path::Path;

use chrono::Utc;

use super::{GitHubActions, StewardCommandArgs};
use crate::autonomy::{Resolution, StewardFlags};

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
    crate::autonomy::resolve(
        repo,
        base,
        table.as_ref(),
        error,
        merge_queue,
        Some(&flags(args, repo)),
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
